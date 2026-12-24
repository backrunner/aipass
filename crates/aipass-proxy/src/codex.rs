//! ChatGPT's Codex subscription backend is Responses-only and stream-only.
//! These adaptations are selected by the agent's trusted credential metadata.

use super::*;
mod request;
use serde_json::{json, Value};

// Minimum catalog contract implemented by this adapter. A newer genuine client
// can request its own catalog without downgrading to this compatibility floor.
const CLIENT_VERSION: &str = "0.177.4";

fn version_tuple(value: &str) -> Option<[u32; 3]> {
    let core = value.split(['-', '+']).next()?;
    let parts = core
        .split('.')
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    parts.try_into().ok()
}

fn genuine_codex_user_agent(ua: &str) -> Option<(&'static str, &str)> {
    let (product, rest) = ua.trim().split_once('/')?;
    let kind = match product {
        "Codex Desktop" => "Codex Desktop",
        "codex_cli_rs" => "codex_cli_rs",
        _ => return None,
    };
    let ver = rest.split_whitespace().next().unwrap_or("");
    (!ver.is_empty() && ver.len() <= 24 && version_tuple(ver) >= version_tuple(CLIENT_VERSION))
        .then_some((kind, ver))
}

pub(crate) fn client_version(headers: &HeaderMap) -> String {
    let requested = headers
        .get("version")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .filter(|v| v.to_ascii_lowercase().starts_with("codex"))
                .and_then(|v| {
                    v.split_once('/')
                        .map(|(_, v)| v.split_whitespace().next().unwrap_or(""))
                })
        });
    requested
        .filter(|v| v.len() <= 24 && version_tuple(v) >= version_tuple(CLIENT_VERSION))
        .unwrap_or(CLIENT_VERSION)
        .to_owned()
}

pub fn models_url(base: &str, headers: &HeaderMap) -> Result<String, String> {
    let mut url = reqwest::Url::parse(&format!("{}/models", base.trim_end_matches('/')))
        .map_err(|_| "invalid Codex model endpoint".to_string())?;
    url.query_pairs_mut()
        .append_pair("client_version", &client_version(headers));
    Ok(url.into())
}

pub(crate) fn normalize_models(payload: Bytes) -> Result<Bytes, String> {
    let mut root: Value =
        serde_json::from_slice(&payload).map_err(|_| "invalid Codex model catalog")?;
    let models = root
        .get("models")
        .and_then(Value::as_array)
        .ok_or("missing Codex models")?;
    let mut models = models
        .iter()
        .filter(|m| m["visibility"] != "hide" && m["slug"].as_str().is_some_and(|s| !s.is_empty()))
        .collect::<Vec<_>>();
    models.sort_by_key(|m| m["priority"].as_i64().unwrap_or(i64::MAX));
    let data = models.into_iter().map(|m| json!({
        "id":m["slug"], "object":"model", "owned_by":"openai", "display_name":m["display_name"],
        "context_window":m["context_window"], "max_context_window":m["max_context_window"],
        "supported_reasoning_levels":m["supported_reasoning_levels"],
        "capabilities":{"input_modalities":m["input_modalities"], "output_modalities":["text"], "supports_tool_use":true},
        "api_types":["responses"]
    })).collect::<Vec<_>>();
    if data.is_empty() {
        return Err("Codex returned no visible models".into());
    }
    root["data"] = json!(data);
    root["object"] = json!("list");
    serde_json::to_vec(&root)
        .map(Bytes::from)
        .map_err(|_| "could not encode Codex catalog".into())
}

fn valid_codex_item_id(item: &serde_json::Map<String, Value>) -> bool {
    let Some(id) = item.get("id").and_then(Value::as_str) else {
        return false;
    };
    let valid_suffix = |rest: &str| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    };
    if let Some(rest) = id
        .strip_prefix("msg_")
        .or_else(|| id.strip_prefix("fc_"))
        .or_else(|| id.strip_prefix("at_"))
    {
        return valid_suffix(rest);
    }
    if let Some(rest) = id.strip_prefix("rs_") {
        let has_encrypted = item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        return valid_suffix(rest) && has_encrypted;
    }
    false
}

fn update_turn_metadata_object(map: &mut serde_json::Map<String, Value>, model: &str) -> bool {
    let mut changed = false;
    if map.contains_key("model") {
        map.insert("model".into(), json!(model));
        changed = true;
    }
    if let Some(turn) = map.get_mut("turn").and_then(Value::as_object_mut) {
        if turn.contains_key("model") {
            turn.insert("model".into(), json!(model));
            changed = true;
        }
    }
    changed
}

fn rewrite_turn_metadata_value(meta: &mut Value, model: &str) {
    match meta {
        Value::Object(map) => {
            update_turn_metadata_object(map, model);
        }
        Value::String(raw) => {
            if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(raw) {
                if update_turn_metadata_object(&mut map, model) {
                    if let Ok(encoded) = serde_json::to_string(&Value::Object(map)) {
                        *meta = Value::String(encoded);
                    }
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn prepare(payload: Bytes) -> Result<Bytes, String> {
    let mut payload: Value = serde_json::from_slice(&payload)
        .map_err(|_| "Codex subscription requires a JSON request".to_string())?;
    let object = payload
        .as_object_mut()
        .ok_or_else(|| "Codex subscription requires a JSON object".to_string())?;
    for field in ["previous_response_id", "conversation"] {
        if object
            .get(field)
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        {
            return Err(format!(
                "Codex subscription requires full input history instead of {field}"
            ));
        }
        object.remove(field);
    }
    for field in [
        "max_output_tokens",
        "max_completion_tokens",
        "temperature",
        "top_p",
        "user",
        "safety_identifier",
        "prompt_cache_options",
    ] {
        object.remove(field);
    }
    if !matches!(
        object.get("service_tier").and_then(Value::as_str),
        Some("priority" | "ultrafast")
    ) {
        object.remove("service_tier");
    }
    if let Some(model) = object
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    {
        if let Some(client_meta) = object
            .get_mut("client_metadata")
            .and_then(Value::as_object_mut)
        {
            for (k, v) in client_meta.iter_mut() {
                if k.eq_ignore_ascii_case("x-codex-turn-metadata") {
                    rewrite_turn_metadata_value(v, &model);
                }
            }
        }
    }
    object.insert("store".into(), json!(false));
    object.insert("stream".into(), json!(true));
    object.entry("instructions").or_insert_with(|| json!(""));
    if let Some(Value::String(text)) = object.get("input") {
        object.insert(
            "input".into(),
            json!([{"type":"message", "role":"user", "content":[{"type":"input_text", "text":text}]}]),
        );
    }
    if let Some(items) = object.get_mut("input").and_then(Value::as_array_mut) {
        for item in items {
            if item["type"] == "item_reference" {
                return Err("Codex subscription cannot resolve stored input references".into());
            }
            if let Some(item) = item.as_object_mut() {
                item.remove("status");
                if !valid_codex_item_id(item) {
                    item.remove("id");
                }
                if item.get("role").and_then(Value::as_str) == Some("system") {
                    item.insert("role".into(), json!("developer"));
                }
            }
        }
    }
    request::adapt(object)?;
    serde_json::to_vec(&payload)
        .map(Bytes::from)
        .map_err(|_| "could not encode Codex request".into())
}

pub fn headers(headers: &mut HeaderMap, payload: &[u8]) {
    let version = client_version(headers);
    let incoming_originator = headers
        .get("originator")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let genuine = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .and_then(genuine_codex_user_agent);

    match genuine {
        Some((product, _)) => {
            let matches_originator = incoming_originator.as_deref().is_none_or(|orig| {
                (product == "Codex Desktop" && orig == "Codex Desktop")
                    || (product == "codex_cli_rs" && orig != "Codex Desktop")
            });
            if matches_originator {
                if incoming_originator.is_none() {
                    headers.insert("originator", HeaderValue::from_static(product));
                }
            } else {
                let target_product = if incoming_originator.as_deref() == Some("Codex Desktop") {
                    "Codex Desktop"
                } else {
                    "codex_cli_rs"
                };
                if let Ok(value) = HeaderValue::from_str(&format!("{target_product}/{version}")) {
                    headers.insert(header::USER_AGENT, value);
                }
            }
        }
        None => {
            let target_product = if incoming_originator.as_deref() == Some("Codex Desktop") {
                "Codex Desktop"
            } else {
                if incoming_originator.is_none() {
                    headers.insert("originator", HeaderValue::from_static("codex_cli_rs"));
                }
                "codex_cli_rs"
            };
            if let Ok(value) = HeaderValue::from_str(&format!("{target_product}/{version}")) {
                headers.insert(header::USER_AGENT, value);
            }
        }
    }
    if let Ok(value) = HeaderValue::from_str(&version) {
        headers.insert("version", value);
    }
    headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.remove("session_id");
    headers.remove("conversation_id");
    if let Ok(payload) = serde_json::from_slice::<Value>(payload) {
        if let Some(key) = payload.get("prompt_cache_key").and_then(Value::as_str) {
            if let Ok(value) = HeaderValue::from_str(key) {
                let has_nonempty = |map: &HeaderMap, name: &str| {
                    map.get(name)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|s| !s.trim().is_empty())
                };
                if !has_nonempty(headers, "session-id") {
                    headers.insert("session-id", value.clone());
                }
                if !has_nonempty(headers, "thread-id") {
                    headers.insert("thread-id", value);
                }
            }
        }
        if let Some(model) = payload
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if let Some(raw_meta) = headers
                .get("x-codex-turn-metadata")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
            {
                let mut val = Value::String(raw_meta);
                rewrite_turn_metadata_value(&mut val, model);
                if let Value::String(updated) = val {
                    if let Ok(hv) = HeaderValue::from_str(&updated) {
                        headers.insert("x-codex-turn-metadata", hv);
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct AccumulatedItem {
    added: Option<Value>,
    done: Option<Value>,
}

impl AccumulatedItem {
    fn ensure_mut(&mut self, default_type: &str) -> &mut Value {
        self.added.get_or_insert_with(|| match default_type {
            "reasoning" => json!({"type": "reasoning", "summary": []}),
            "function_call" => json!({"type": "function_call", "arguments": ""}),
            "custom_tool_call" => json!({"type": "custom_tool_call", "input": ""}),
            _ => json!({"type": "message", "role": "assistant", "content": []}),
        })
    }

    fn ensure_part<'a>(
        list: &'a mut Vec<Value>,
        part_index: usize,
        part_type: &str,
    ) -> &'a mut Value {
        while list.len() <= part_index {
            let placeholder = match part_type {
                "refusal" => json!({"type": "refusal", "refusal": ""}),
                "summary_text" => json!({"type": "summary_text", "text": ""}),
                "reasoning_text" => json!({"type": "reasoning_text", "text": ""}),
                _ => json!({"type": "output_text", "text": "", "annotations": []}),
            };
            list.push(placeholder);
        }
        &mut list[part_index]
    }

    fn into_final(self, terminal_completed: bool) -> Option<Value> {
        if let Some(done) = self.done {
            return Some(done);
        }
        let mut item = self.added?;
        if let Some(obj) = item.as_object_mut() {
            if terminal_completed
                && obj.get("status").and_then(Value::as_str) == Some("in_progress")
            {
                obj.insert("status".into(), json!("completed"));
            }
            if obj.get("type").and_then(Value::as_str) == Some("function_call")
                && obj.get("arguments").and_then(Value::as_str) == Some("")
            {
                obj.insert("arguments".into(), json!("{}"));
            }
        }
        Some(item)
    }
}

/// Preserve the terminal response's usage/status and its completed output
/// items, even when `response.output_item.done` is omitted and
/// `response.completed.output` is empty.
pub(crate) fn collect_response(bytes: &[u8]) -> Result<Bytes, (bool, &'static str)> {
    let mut output: std::collections::BTreeMap<u64, AccumulatedItem> =
        std::collections::BTreeMap::new();
    let mut terminal = None;
    let mut offset = 0;
    let mut committed = false;
    while offset < bytes.len() {
        let end = sse_event_boundary_end(&bytes[offset..]).map_or(bytes.len(), |end| offset + end);
        let event = &bytes[offset..end];
        offset = end;
        committed |= sse_event_reports_output(ProxyProtocol::OpenAiResponses, event)
            || sse_event_reports_completion(ProxyProtocol::OpenAiResponses, event);
        if sse_event_reports_error(event) {
            return Err((!committed, "Codex upstream returned an error"));
        }
        let Some(data) = sse_event_data(event) else {
            continue;
        };
        if trim_ascii(&data) == b"[DONE]" {
            continue;
        }
        let value: Value =
            serde_json::from_slice(&data).map_err(|_| (false, "invalid Codex stream event"))?;
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "response.output_item.added" => {
                if let (Some(index), Some(item)) = (
                    value.get("output_index").and_then(Value::as_u64),
                    value.get("item").filter(|v| v.is_object()),
                ) {
                    output.entry(index).or_default().added = Some(item.clone());
                }
            }
            "response.output_item.done" => {
                let index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .ok_or((false, "Codex output item is missing its index"))?;
                let item = value
                    .get("item")
                    .filter(|v| v.is_object())
                    .ok_or((false, "Codex output item is missing its payload"))?;
                output.entry(index).or_default().done = Some(item.clone());
            }
            "response.content_part.added" | "response.content_part.done" => {
                if let (Some(index), Some(part)) = (
                    value.get("output_index").and_then(Value::as_u64),
                    value.get("part").filter(|v| v.is_object()),
                ) {
                    let cidx = value
                        .get("content_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let ptype = part
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("output_text");
                    let default_item = if ptype == "reasoning_text" {
                        "reasoning"
                    } else {
                        "message"
                    };
                    let item = output.entry(index).or_default().ensure_mut(default_item);
                    let arr = item
                        .as_object_mut()
                        .unwrap()
                        .entry("content")
                        .or_insert_with(|| json!([]))
                        .as_array_mut();
                    if let Some(arr) = arr {
                        let slot = AccumulatedItem::ensure_part(arr, cidx, ptype);
                        if kind == "response.content_part.done"
                            || slot
                                .get(if ptype == "refusal" {
                                    "refusal"
                                } else {
                                    "text"
                                })
                                .and_then(Value::as_str)
                                .is_none_or(str::is_empty)
                        {
                            *slot = part.clone();
                        }
                    }
                }
            }
            "response.reasoning_summary_part.added" | "response.reasoning_summary_part.done" => {
                if let (Some(index), Some(part)) = (
                    value.get("output_index").and_then(Value::as_u64),
                    value.get("part").filter(|v| v.is_object()),
                ) {
                    let sidx = value
                        .get("summary_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let item = output.entry(index).or_default().ensure_mut("reasoning");
                    let arr = item
                        .as_object_mut()
                        .unwrap()
                        .entry("summary")
                        .or_insert_with(|| json!([]))
                        .as_array_mut();
                    if let Some(arr) = arr {
                        let slot = AccumulatedItem::ensure_part(arr, sidx, "summary_text");
                        if kind == "response.reasoning_summary_part.done"
                            || slot
                                .get("text")
                                .and_then(Value::as_str)
                                .is_none_or(str::is_empty)
                        {
                            *slot = part.clone();
                        }
                    }
                }
            }
            "response.output_text.delta"
            | "response.output_text.done"
            | "response.refusal.delta"
            | "response.refusal.done" => {
                if let Some(index) = value.get("output_index").and_then(Value::as_u64) {
                    let cidx = value
                        .get("content_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let is_refusal = kind.starts_with("response.refusal.");
                    let ptype = if is_refusal { "refusal" } else { "output_text" };
                    let field = if is_refusal { "refusal" } else { "text" };
                    let item = output.entry(index).or_default().ensure_mut("message");
                    if let Some(arr) = item
                        .as_object_mut()
                        .unwrap()
                        .entry("content")
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                    {
                        let slot = AccumulatedItem::ensure_part(arr, cidx, ptype);
                        if kind.ends_with(".delta") {
                            if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                                let prev = slot.get(field).and_then(Value::as_str).unwrap_or("");
                                slot[field] = json!(format!("{prev}{delta}"));
                            }
                        } else if let Some(full) = value.get(field).and_then(Value::as_str) {
                            slot[field] = json!(full);
                        }
                    }
                }
            }
            "response.reasoning_summary_text.delta"
            | "response.reasoning_summary.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_summary.done" => {
                if let Some(index) = value.get("output_index").and_then(Value::as_u64) {
                    let sidx = value
                        .get("summary_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let item = output.entry(index).or_default().ensure_mut("reasoning");
                    if let Some(arr) = item
                        .as_object_mut()
                        .unwrap()
                        .entry("summary")
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                    {
                        let slot = AccumulatedItem::ensure_part(arr, sidx, "summary_text");
                        if kind.ends_with(".delta") {
                            if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                                let prev = slot.get("text").and_then(Value::as_str).unwrap_or("");
                                slot["text"] = json!(format!("{prev}{delta}"));
                            }
                        } else if let Some(full) = value.get("text").and_then(Value::as_str) {
                            slot["text"] = json!(full);
                        }
                    }
                }
            }
            "response.reasoning_text.delta"
            | "response.reasoning.delta"
            | "response.reasoning_text.done"
            | "response.reasoning.done" => {
                if let Some(index) = value.get("output_index").and_then(Value::as_u64) {
                    let cidx = value
                        .get("content_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let item = output.entry(index).or_default().ensure_mut("reasoning");
                    if let Some(arr) = item
                        .as_object_mut()
                        .unwrap()
                        .entry("content")
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                    {
                        let slot = AccumulatedItem::ensure_part(arr, cidx, "reasoning_text");
                        if kind.ends_with(".delta") {
                            if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                                let prev = slot.get("text").and_then(Value::as_str).unwrap_or("");
                                slot["text"] = json!(format!("{prev}{delta}"));
                            }
                        } else if let Some(full) = value.get("text").and_then(Value::as_str) {
                            slot["text"] = json!(full);
                        }
                    }
                }
            }
            "response.function_call_arguments.delta"
            | "response.function_call_arguments.done"
            | "response.custom_tool_call_input.delta"
            | "response.custom_tool_call_input.done" => {
                if let Some(index) = value.get("output_index").and_then(Value::as_u64) {
                    let custom = kind.starts_with("response.custom_tool_call_input.");
                    let default_type = if custom {
                        "custom_tool_call"
                    } else {
                        "function_call"
                    };
                    let field = if custom { "input" } else { "arguments" };
                    let item = output.entry(index).or_default().ensure_mut(default_type);
                    if kind.ends_with(".delta") {
                        if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                            let prev = item.get(field).and_then(Value::as_str).unwrap_or("");
                            item[field] = json!(format!("{prev}{delta}"));
                        }
                    } else if let Some(full) = value.get(field).and_then(Value::as_str) {
                        item[field] = json!(full);
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                let response = value
                    .get("response")
                    .filter(|v| v.is_object())
                    .ok_or((false, "Codex completion is missing its response"))?;
                terminal = Some(response.clone());
            }
            _ => {}
        }
    }
    let mut response = terminal.ok_or((false, "Codex stream ended before completion"))?;
    let terminal_completed = response.get("status").and_then(Value::as_str) == Some("completed");
    if response
        .get("output")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        response["output"] = json!(output
            .into_values()
            .filter_map(|acc| acc.into_final(terminal_completed))
            .collect::<Vec<_>>());
    }
    serde_json::to_vec(&response)
        .map(Bytes::from)
        .map_err(|_| (false, "could not encode Codex response"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_codex_headers_use_current_session_names_and_client_identity() {
        let mut h = HeaderMap::new();
        h.insert("user-agent", HeaderValue::from_static("another-client/1"));
        h.insert("session_id", HeaderValue::from_static("old"));
        headers(&mut h, br#"{"prompt_cache_key":"conversation-a"}"#);
        assert_eq!(h.get("session-id").unwrap(), "conversation-a");
        assert_eq!(h.get("thread-id").unwrap(), "conversation-a");
        assert!(!h.contains_key("session_id"));
        assert!(!h.contains_key("openai-beta"));
        assert_eq!(h["user-agent"], "codex_cli_rs/0.177.4");

        // Subagent turn preserves caller's thread-id independently of session-id,
        // preserves genuine Codex Desktop >= 0.177.4 UA + originator, and rewrites turn metadata model.
        let mut sub = HeaderMap::new();
        sub.insert(
            "user-agent",
            HeaderValue::from_static("Codex Desktop/0.180.2 (Mac OS 15.4; arm64)"),
        );
        sub.insert("originator", HeaderValue::from_static("Codex Desktop"));
        sub.insert("thread-id", HeaderValue::from_static("subagent-thread-9"));
        sub.insert(
            "x-codex-turn-metadata",
            HeaderValue::from_static(r#"{"turn_id":"t1","model":"group-alias"}"#),
        );
        headers(
            &mut sub,
            br#"{"model":"gpt-5.3-codex","prompt_cache_key":"parent-session-1"}"#,
        );
        assert_eq!(sub["session-id"], "parent-session-1");
        assert_eq!(sub["thread-id"], "subagent-thread-9");
        assert_eq!(
            sub["user-agent"],
            "Codex Desktop/0.180.2 (Mac OS 15.4; arm64)"
        );
        assert_eq!(sub["originator"], "Codex Desktop");
        assert_eq!(sub["version"], "0.180.2");
        let meta: Value =
            serde_json::from_str(sub["x-codex-turn-metadata"].to_str().unwrap()).unwrap();
        assert_eq!(meta["model"], "gpt-5.3-codex");
        assert_eq!(meta["turn_id"], "t1");
    }

    #[test]
    fn account_catalog_preserves_capabilities_and_negotiates_version() {
        let bytes = Bytes::from(json!({"models":[
            {"slug":"hidden","visibility":"hide"},
            {"slug":"second","priority":2,"input_modalities":["text"]},
            {"slug":"first","priority":1,"context_window":200000,"supported_reasoning_levels":[{"effort":"high"}],"input_modalities":["text","image"]}
        ]}).to_string());
        let catalog: Value = serde_json::from_slice(&normalize_models(bytes).unwrap()).unwrap();
        assert_eq!(catalog["data"].as_array().unwrap().len(), 2);
        assert_eq!(catalog["data"][0]["id"], "first");
        assert_eq!(catalog["data"][0]["context_window"], 200000);
        let mut headers = HeaderMap::new();
        headers.insert("version", HeaderValue::from_static("0.180.1"));
        assert!(
            models_url("https://chatgpt.com/backend-api/codex", &headers)
                .unwrap()
                .ends_with("/models?client_version=0.180.1")
        );
        headers.insert("version", HeaderValue::from_static("0.160.1"));
        assert_eq!(client_version(&headers), CLIENT_VERSION);
        headers.insert("version", HeaderValue::from_static("not-a-version"));
        assert_eq!(client_version(&headers), CLIENT_VERSION);
    }

    #[test]
    fn preparation_keeps_user_intent_codex_ids_and_strips_status_and_foreign_ids() {
        let body = prepare(Bytes::from(json!({
            "model":"gpt-5.3-codex",
            "stream":false,
            "store":true,
            "temperature":0.3,
            "max_output_tokens":10,
            "instructions":"Keep this",
            "client_metadata":{"x-codex-turn-metadata":"{\"turn_id\":\"t1\",\"model\":\"alias\"}"},
            "tool_choice":{"type":"function","name":"lookup"},
            "parallel_tool_calls":false,
            "input":[
                {"id":"msg_keep1","status":"completed","role":"system","content":"policy"},
                {"id":"fc_keep2","status":"completed","type":"function_call","call_id":"call_1","name":"lookup","arguments":"{}"},
                {"id":"item_foreign","status":"completed","type":"function_call_output","call_id":"call_1","output":"answer"},
                {"id":"rs_plain","type":"reasoning","summary":[]},
                {"id":"rs_enc","type":"reasoning","encrypted_content":"ciphertext","summary":[]}
            ]
        }).to_string())).unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["instructions"], "Keep this");
        assert_eq!(body["input"][0]["role"], "developer");
        assert_eq!(body["input"][0]["id"], "msg_keep1");
        assert!(body["input"][0].get("status").is_none());
        assert_eq!(body["input"][1]["id"], "fc_keep2");
        assert_eq!(body["input"][1]["call_id"], "call_1");
        assert!(body["input"][1].get("status").is_none());
        assert!(body["input"][2].get("id").is_none());
        assert!(body["input"][2].get("status").is_none());
        assert!(body["input"][3].get("id").is_none());
        assert_eq!(body["input"][4]["id"], "rs_enc");
        let turn_meta: Value = serde_json::from_str(
            body["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(turn_meta["model"], "gpt-5.3-codex");
        assert!(body.get("temperature").is_none());
        assert_eq!(body["tool_choice"]["name"], "lookup");
        assert_eq!(body["parallel_tool_calls"], false);
        assert!(prepare(Bytes::from_static(
            br#"{"input":[],"previous_response_id":"resp_old"}"#
        ))
        .is_err());
    }

    #[test]
    fn collection_accumulates_deltas_when_output_item_done_is_omitted() {
        let events = [
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[]}}),
            json!({"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"delta":"think"}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg_1","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"hello "}),
            json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"world"}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"lookup","status":"in_progress","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"{\"q\":1}"}),
            json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[],"usage":{"input_tokens":10,"output_tokens":5}}}),
        ];
        let bytes = events
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect::<String>();
        let value: Value =
            serde_json::from_slice(&collect_response(bytes.as_bytes()).unwrap()).unwrap();
        assert_eq!(value["output"][0]["summary"][0]["text"], "think");
        assert_eq!(value["output"][1]["content"][0]["text"], "hello world");
        assert_eq!(value["output"][1]["status"], "completed");
        assert_eq!(value["output"][2]["call_id"], "call_1");
        assert_eq!(value["output"][2]["arguments"], "{\"q\":1}");
        assert_eq!(value["usage"]["input_tokens"], 10);
        assert!(!collect_response(b"data: [DONE]\n\n").unwrap_err().0);
        assert!(
            collect_response(b"data: {\"type\":\"response.failed\"}\n\n")
                .unwrap_err()
                .0
        );
    }
}
