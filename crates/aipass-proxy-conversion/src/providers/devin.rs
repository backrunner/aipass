use super::connect::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
pub mod models;
pub mod turn;

const SAFE_ID_MAX: usize = 64;
const HASHED_ID_CAPACITY: usize = 4096;

fn hashed_ids() -> &'static Mutex<BTreeMap<String, String>> {
    static IDS: OnceLock<Mutex<BTreeMap<String, String>>> = OnceLock::new();
    IDS.get_or_init(Default::default)
}

pub fn sanitize_tool_call_id(id: &str) -> String {
    if !id.is_empty()
        && id.len() <= SAFE_ID_MAX
        && !id.starts_with("dv_")
        && !id.starts_with("dh_")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return id.to_owned();
    }
    let b64 = URL_SAFE_NO_PAD.encode(id.as_bytes());
    if b64.len() + 3 <= SAFE_ID_MAX {
        return format!("dv_{b64}");
    }
    let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(id.as_bytes()));
    let key = format!("dh_{}", &digest[..24]);
    if let Ok(mut map) = hashed_ids().lock() {
        if !map.contains_key(&key) && map.len() >= HASHED_ID_CAPACITY {
            if let Some(first) = map.keys().next().cloned() {
                map.remove(&first);
            }
        }
        map.insert(key.clone(), id.to_owned());
    }
    key
}

pub fn restore_tool_call_id(id: &str) -> String {
    if let Some(b64) = id.strip_prefix("dv_") {
        if let Ok(bytes) = URL_SAFE_NO_PAD.decode(b64) {
            if let Ok(raw) = String::from_utf8(bytes) {
                if !raw.is_empty() && format!("dv_{}", URL_SAFE_NO_PAD.encode(raw.as_bytes())) == id
                {
                    return raw;
                }
            }
        }
        return id.to_owned();
    }
    if id.starts_with("dh_") {
        if let Ok(map) = hashed_ids().lock() {
            if let Some(raw) = map.get(id) {
                return raw.clone();
            }
        }
    }
    id.to_owned()
}

pub fn connect_error_status(error: &Value) -> u16 {
    let code = error["code"].as_str().unwrap_or("");
    let message = error["message"].as_str().unwrap_or("");
    let low = message.to_ascii_lowercase();
    let has_quota_word = [
        "quota",
        "rate_limit",
        "rate limit",
        "too many requests",
        "throttl",
        "credit",
        "balance",
        "usage limit",
    ]
    .iter()
    .any(|w| low.contains(w));
    if code == "resource_exhausted" && low.contains("internal error") && !has_quota_word {
        if ["too large", "payload", "body size", "entity too large"]
            .iter()
            .any(|w| low.contains(w))
        {
            return 413;
        }
        return 502;
    }
    super::failure_status(&error.to_string())
}
fn double(id: u32, value: f64) -> Vec<u8> {
    [varint((id as u64) << 3 | 1), value.to_le_bytes().to_vec()].concat()
}
fn message(
    role: u64,
    text: &str,
    calls: &[Value],
    call_id: &str,
    images: &[Value],
) -> Result<Vec<u8>, String> {
    let mut out = [string(1, &uuid::Uuid::new_v4().to_string()), uint(2, role)].concat();
    if !text.is_empty() {
        out.extend(string(3, text));
    }
    for call in calls {
        let args = call["function"]["arguments"].as_str().unwrap_or("{}");
        let _: Value = serde_json::from_str(args).map_err(|_| "invalid Devin tool arguments")?;
        out.extend(bytes(
            6,
            &[
                string(1, call["id"].as_str().ok_or("tool call id missing")?),
                string(
                    2,
                    call["function"]["name"]
                        .as_str()
                        .ok_or("tool name missing")?,
                ),
                string(3, args),
            ]
            .concat(),
        ));
    }
    if !call_id.is_empty() {
        out.extend(string(7, call_id));
    }
    for image in images {
        let url = image["image_url"]
            .as_str()
            .or(image["image_url"]["url"].as_str())
            .ok_or("Devin image URL missing")?;
        let (mime, data) = url
            .strip_prefix("data:")
            .and_then(|s| s.split_once(","))
            .ok_or("Devin requires inline base64 images")?;
        if !mime.ends_with(";base64") {
            return Err("Devin requires base64 images".into());
        }
        out.extend(bytes(
            10,
            &[string(1, data), string(2, mime.trim_end_matches(";base64"))].concat(),
        ));
    }
    Ok(out)
}
pub fn request(chat: &Value, uid: &str, key: &str, os: &str) -> Result<Vec<u8>, String> {
    request_with_history(chat, uid, key, os, &std::collections::BTreeMap::new())
}
pub fn request_with_history(
    chat: &Value,
    uid: &str,
    key: &str,
    os: &str,
    steps: &std::collections::BTreeMap<usize, turn::SignedStep>,
) -> Result<Vec<u8>, String> {
    let mut system = vec![];
    let mut tools = vec![];
    if chat["tool_choice"] != "none" {
        for t in chat["tools"].as_array().into_iter().flatten() {
            if t["type"] != "function" {
                return Err("Devin only supports function tools".into());
            }
            tools.push(t.clone());
        }
    }
    if chat["tool_choice"] == "required" || chat["tool_choice"].is_object() {
        return Err("Devin cannot enforce this tool choice".into());
    }
    for m in chat["messages"]
        .as_array()
        .ok_or("Devin messages must be an array")?
    {
        if m["role"] == "system" || m["role"] == "developer" {
            system.push(text(&m["content"]));
        }
    }
    let descriptions = tools
        .iter()
        .filter(|t| {
            t["function"]["description"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        })
        .map(|t| {
            format!(
                "<tool name=\"{}\">\n{}\n</tool>\n",
                t["function"]["name"].as_str().unwrap_or(""),
                t["function"]["description"].as_str().unwrap_or("")
            )
        })
        .collect::<String>();
    if !descriptions.is_empty() {
        system.push(format!(
            "<tool_descriptions>\n{descriptions}</tool_descriptions>"
        ));
    }
    let instructions = system.join("\n\n");
    let mut turns = vec![];
    let mut pending: Vec<Value> = vec![];
    let mut history_tools = std::collections::BTreeSet::new();
    let mut first_user = true;
    for (index, m) in chat["messages"].as_array().unwrap().iter().enumerate() {
        let role = m["role"].as_str().unwrap_or("");
        if matches!(role, "system" | "developer") {
            continue;
        }
        if role == "tool" {
            let id = m["tool_call_id"].as_str().unwrap_or("");
            let pos = pending
                .iter()
                .position(|c| c["id"] == id)
                .ok_or("Devin tool result has no unique matching call")?;
            let matched = pending.remove(pos);
            let native_id = matched["native_id"].as_str().unwrap_or(id);
            let tool_images: Vec<_> = m["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p["type"] == "image_url")
                .cloned()
                .collect();
            let mut tool_text = text(&m["content"]);
            if tool_text.is_empty() && !tool_images.is_empty() {
                tool_text = "(no output)".into();
            }
            turns.push(message(4, &tool_text, &[], native_id, &tool_images)?);
            continue;
        }
        for call in pending.drain(..) {
            let native_id = call["native_id"]
                .as_str()
                .or_else(|| call["id"].as_str())
                .unwrap_or("");
            turns.push(message(
                4,
                "Tool use was interrupted and did not produce a result.",
                &[],
                native_id,
                &[],
            )?);
        }
        let raw_calls = m["tool_calls"].as_array().cloned().unwrap_or_default();
        let captured_turn = steps.contains_key(&index);
        let mut wire_calls = Vec::with_capacity(raw_calls.len());
        let mut pending_calls = Vec::with_capacity(raw_calls.len());
        for call in raw_calls {
            let orig_id = call["id"].as_str().ok_or("tool call id missing")?;
            let native_id = if captured_turn || orig_id.starts_with(turn::PREFIX) {
                orig_id.to_owned()
            } else {
                restore_tool_call_id(orig_id)
            };
            let mut wire_call = call.clone();
            wire_call["id"] = json!(native_id);
            let mut tracked = call;
            tracked["native_id"] = json!(native_id);
            wire_calls.push(wire_call);
            pending_calls.push(tracked);
        }
        let mut content = text(&m["content"]);
        let images: Vec<_> = m["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["type"] == "image_url")
            .cloned()
            .collect();
        if role == "user" && first_user {
            first_user = false;
            if !instructions.is_empty() {
                content = format!("{instructions}\n\n{content}");
            }
        }
        if role == "assistant" && content.is_empty() && wire_calls.is_empty() {
            continue;
        }
        for call in &wire_calls {
            history_tools.insert(
                call["function"]["name"]
                    .as_str()
                    .ok_or("tool name missing")?
                    .to_owned(),
            );
        }
        let mut encoded = message(
            if role == "assistant" { 2 } else { 1 },
            &content,
            &wire_calls,
            "",
            &images,
        )?;
        if let Some(step) = steps.get(&index) {
            if role != "assistant" || wire_calls.is_empty() || uid != step.model {
                return Err("Devin signature belongs to another model or turn".into());
            }
            encoded.extend(string(12, &step.signature));
            encoded.extend(string(18, "gemini"));
            encoded.extend(string(22, &step.model));
        }
        turns.push(encoded);
        pending = pending_calls;
    }
    for call in pending.drain(..) {
        let native_id = call["native_id"]
            .as_str()
            .or_else(|| call["id"].as_str())
            .unwrap_or("");
        turns.push(message(
            4,
            "Tool use was interrupted and did not produce a result.",
            &[],
            native_id,
            &[],
        )?);
    }
    if first_user {
        turns.insert(
            0,
            message(
                1,
                &format!("{instructions}\n\nPlease proceed with the task."),
                &[],
                "",
                &[],
            )?,
        );
    }
    let meta = [
        string(1, "devin-cli"),
        string(2, "3000.11.3"),
        string(3, key),
        string(4, "en"),
        string(5, os),
        string(7, "3000.11.3"),
        string(12, "chisel"),
        string(28, "chisel"),
    ]
    .concat();
    let mut out = bytes(1, &meta);
    for msg in turns {
        out.extend(bytes(3, &msg));
    }
    out.extend(uint(7, 5));
    let params = [
        uint(1, 1),
        uint(
            2,
            chat["max_completion_tokens"]
                .as_u64()
                .or(chat["max_tokens"].as_u64())
                .unwrap_or(128000),
        ),
        uint(3, 400),
        double(5, chat["temperature"].as_f64().unwrap_or(1.0)),
        uint(7, 40),
        double(8, chat["top_p"].as_f64().unwrap_or(0.95)),
    ]
    .concat();
    out.extend(bytes(8, &params));
    let mut offered = std::collections::BTreeSet::new();
    for tool in tools {
        let f = &tool["function"];
        let name = f["name"].as_str().ok_or("tool name missing")?;
        offered.insert(name.to_owned());
        let desc = if f["description"].as_str().is_some_and(|s| !s.is_empty()) {
            format!("Described under <tool name=\"{name}\"> in <tool_descriptions>, in the instructions.")
        } else {
            name.into()
        };
        out.extend(bytes(
            10,
            &[
                string(1, name),
                string(2, &desc),
                string(3, &f["parameters"].to_string()),
            ]
            .concat(),
        ));
    }
    for name in history_tools.difference(&offered) {
        out.extend(bytes(
            10,
            &[
                string(1, name),
                string(2, "Tool"),
                string(3, "{\"type\":\"object\",\"properties\":{}}"),
            ]
            .concat(),
        ));
    }
    out.extend(string(21, uid));
    Ok(frame(0, &out))
}
pub fn variant(families: &Value, model: &str, effort: &str) -> String {
    let rank = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
    let effort = if effort == "ultra" { "max" } else { effort };
    for family in families.as_array().into_iter().flatten() {
        let uid = family["uid"].as_str().unwrap_or("");
        let named = |id: &str| {
            id == uid
                || family["aliases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|v| v == id)
        };
        let tier = if named(model) {
            ""
        } else if model.strip_suffix("-fast").is_some_and(named) {
            "fast"
        } else if model.strip_suffix("-priority").is_some_and(named) {
            "priority"
        } else {
            continue;
        };
        let models = family["models"].as_array().cloned().unwrap_or_default();
        if tier.is_empty() && effort.is_empty() {
            return models
                .first()
                .and_then(|v| v["id"].as_str())
                .unwrap_or(model)
                .into();
        }
        let at = rank.iter().position(|e| *e == effort).unwrap_or(3) as i32;
        let best = models
            .iter()
            .filter_map(|m| {
                let id = m["id"].as_str()?;
                let lower = id.to_lowercase().replace('_', "-");
                let stripped = if tier.is_empty() {
                    lower.as_str()
                } else {
                    lower.strip_suffix(&format!("-{tier}"))?
                };
                let level = stripped.rsplit('-').next()?;
                let n = rank.iter().position(|l| *l == level)? as i32;
                Some(((n - at).abs(), -n, id))
            })
            .min();
        if let Some((_, _, id)) = best {
            return id.into();
        }
    }
    model.into()
}
pub struct DevinStream {
    capture: Option<turn::Capture>,
    status: Option<u16>,
    frames: Frames,
    chat: ChatStream,
    ended: bool,
    counted: bool,
    stop: u64,
    usage: [u64; 4],
    tool: Option<usize>,
    arguments: ToolArguments,
}
impl DevinStream {
    pub fn new(model: &str, id: &str) -> Self {
        Self {
            capture: None,
            status: None,
            frames: Frames::default(),
            chat: ChatStream::new(model, id),
            ended: false,
            counted: false,
            stop: 0,
            usage: [0; 4],
            tool: None,
            arguments: ToolArguments::default(),
        }
    }
    pub fn capture_turn(
        &mut self,
        id: uuid::Uuid,
        save: impl FnOnce(turn::ToolTurn) -> Result<(), String> + Send + 'static,
    ) {
        self.capture = Some(turn::Capture {
            turn: turn::ToolTurn::new(id),
            save: Box::new(save),
        });
    }
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        let mut out = vec![];
        for (flags, data) in self.frames.push(data)? {
            if self.ended {
                return Err("Devin sent data after Connect completion".into());
            }
            let data = uncompress(flags, &data)?;
            if flags & 2 != 0 {
                let end: Value = serde_json::from_slice(&data)
                    .map_err(|_| "invalid Devin Connect completion")?;
                if !end["error"].is_null() {
                    self.status = Some(connect_error_status(&end["error"]));
                    return Err("Devin returned a Connect error".into());
                }
                self.ended = true;
                continue;
            }
            for (n, f) in fields(&data)? {
                match (n, f) {
                    (3 | 9, Field::Bytes(b)) => {
                        let text = std::str::from_utf8(b).map_err(|_| "invalid Devin text")?;
                        if !text.is_empty() {
                            if n == 3 {
                                if let Some(c) = &mut self.capture {
                                    c.turn.text(text);
                                }
                            }
                            out.extend(self.chat.delta(if n == 3 {
                                json!({"content":text})
                            } else {
                                json!({"reasoning_content":text})
                            }));
                        }
                    }
                    (6, Field::Bytes(b)) => {
                        let f = fields(b)?;
                        let name = field_text(&f, 2);
                        if !name.is_empty() {
                            if self.tool.is_some() {
                                self.arguments.finish()?;
                            }
                            if self.chat.tools >= 1024 {
                                return Err("Devin tool count exceeds limit".into());
                            }
                            let i = self.chat.tools;
                            self.chat.tools += 1;
                            self.tool = Some(i);
                            self.arguments = ToolArguments::default();
                            let mut id = field_text(&f, 1);
                            if id.is_empty() {
                                id = format!("{}_tool_{i}", self.chat.id);
                            }
                            if let Some(c) = &mut self.capture {
                                id = c.turn.open(id, &name)?;
                            } else {
                                id = sanitize_tool_call_id(&id);
                            }
                            out.extend(self.chat.delta(json!({"tool_calls":[{"index":i,"id":id,"type":"function","function":{"name":name,"arguments":""}}]})));
                        }
                        for (n, value) in f {
                            if let (3, Field::Bytes(b)) = (n, value) {
                                let args = std::str::from_utf8(b)
                                    .map_err(|_| "invalid Devin tool arguments")?;
                                if !args.is_empty() {
                                    let i = self.tool.ok_or("Devin tool arguments have no call")?;
                                    self.arguments.push(args)?;
                                    if let Some(c) = &mut self.capture {
                                        c.turn.arguments(args)?;
                                    }
                                    out.extend(self.chat.delta(json!({"tool_calls":[{"index":i,"function":{"arguments":args}}]})));
                                }
                            }
                        }
                    }
                    (10 | 21, Field::Bytes(b)) => {
                        if let Some(c) = &mut self.capture {
                            c.turn.signature(n, b)?;
                        }
                    }
                    (5, Field::Int(n)) => self.stop = n,
                    (7, Field::Bytes(b)) => {
                        let f = fields(b)?;
                        for (i, n) in [2, 3, 4, 5].into_iter().enumerate() {
                            let v = field_int(&f, n);
                            if v > 0 {
                                self.usage[i] = v;
                            }
                        }
                        self.counted |= self.usage.iter().any(|&v| v > 0);
                    }
                    _ => {}
                }
            }
        }
        Ok(out)
    }
    pub fn finish(&mut self) -> Result<Vec<Vec<u8>>, String> {
        self.frames.finish()?;
        if !self.ended {
            return Err("Devin reply ended without Connect completion".into());
        }
        if !self.chat.begun {
            self.status = Some(502);
            return Err("Devin completed without text, reasoning or tool calls".into());
        }
        if !self.counted {
            return Err("Devin ended the stream without token usage".into());
        }
        if self.tool.is_some() {
            self.arguments.finish()?;
        }
        let prompt = self.usage[0]
            .checked_add(self.usage[2])
            .and_then(|n| n.checked_add(self.usage[3]))
            .ok_or("Devin token usage overflow")?;
        let total = prompt
            .checked_add(self.usage[1])
            .ok_or("Devin token usage overflow")?;
        let usage = json!({"prompt_tokens":prompt,"completion_tokens":self.usage[1],"total_tokens":total,"prompt_tokens_details":{"cached_tokens":self.usage[3],"cache_write_tokens":self.usage[2]}});
        let terminal = self.chat.stop(
            if self.stop == 10 {
                "tool_calls"
            } else if self.stop == 3 {
                "length"
            } else {
                "stop"
            },
            Some(usage),
        )?;
        if let Some(capture) = self.capture.take() {
            if self.stop == 10 && self.tool.is_some() {
                capture.turn.validate_type()?;
                (capture.save)(capture.turn)?;
            }
        }
        Ok(terminal)
    }
}

impl super::ProviderStream for DevinStream {
    fn has_output(&self) -> bool {
        self.chat.begun || self.chat.done
    }
    fn push(&mut self, b: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        DevinStream::push(self, b)
    }
    fn finish(&mut self) -> Result<Vec<Vec<u8>>, String> {
        DevinStream::finish(self)
    }
    fn failure_status(&self) -> Option<u16> {
        self.status
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tool_json_must_be_complete_before_the_next_call_or_success() {
        let call = |args: &str| {
            frame(
                0,
                &bytes(
                    6,
                    &[string(1, "call"), string(2, "calc"), string(3, args)].concat(),
                ),
            )
        };
        let mut s = DevinStream::new("m", "id");
        s.push(&call("{\"n\":")).unwrap();
        s.push(&frame(2, b"{}")).unwrap();
        assert!(s.finish().is_err());
        let mut s = DevinStream::new("m", "id");
        s.push(&call("{\"n\":")).unwrap();
        assert!(s.push(&call("{}")).is_err());
        let mut s = DevinStream::new("m", "id");
        s.push(&call("{\"n\":")).unwrap();
        s.push(&frame(0, &bytes(6, &string(3, "3}")))).unwrap();
        s.push(&frame(0, &bytes(7, &uint(2, 5)))).unwrap();
        s.push(&frame(2, b"{}")).unwrap();
        assert!(String::from_utf8(s.finish().unwrap().concat())
            .unwrap()
            .contains("[DONE]"));
    }
    #[test]
    fn malformed_token_usage_returns_error_without_overflow() {
        let mut s = DevinStream::new("m", "id");
        s.push(&frame(0, &string(3, "hello"))).unwrap();
        s.push(&frame(
            0,
            &bytes(7, &[uint(2, u64::MAX), uint(3, 1)].concat()),
        ))
        .unwrap();
        s.push(&frame(2, b"{}")).unwrap();
        assert!(s.finish().is_err());
    }
    #[test]
    fn model_effort_ties_prefer_higher_and_keep_fast_tier() {
        let f = json!([{"uid":"claude","models":[{"id":"claude-low"},{"id":"claude-high"},{"id":"claude-high-fast"},{"id":"claude-low-fast"}]}]);
        assert_eq!(variant(&f, "claude", "medium"), "claude-high");
        assert_eq!(variant(&f, "claude-fast", "medium"), "claude-high-fast");
    }
    #[test]
    fn late_usage_survives_until_connect_end() {
        let mut s = DevinStream::new("model", "id");
        s.push(&frame(0, &string(3, "hello"))).unwrap();
        assert!(s.finish().is_err());
        s.push(&frame(
            0,
            &bytes(7, &[uint(2, 10), uint(3, 4), uint(5, 7)].concat()),
        ))
        .unwrap();
        s.push(&frame(2, b"{}")).unwrap();
        let out = String::from_utf8(s.finish().unwrap().concat()).unwrap();
        assert!(out.contains("\"prompt_tokens\":17"));
        assert!(out.contains("\"cached_tokens\":7"));
    }

    #[test]
    fn completed_usage_only_reply_is_not_an_empty_success() {
        use super::super::ProviderStream;
        for payload in [Vec::new(), bytes(7, &[uint(2, 120), uint(3, 0)].concat())] {
            let mut stream = DevinStream::new("model", "id");
            assert!(stream.push(&frame(0, &payload)).unwrap().is_empty());
            assert!(stream.push(&frame(2, b"{}")).unwrap().is_empty());
            assert!(stream.finish().is_err());
            assert!(!stream.has_output());
            assert_eq!(stream.failure_status(), Some(502));
        }
        // Interrupted generation is still an unknown outcome, never a replay signal.
        let mut stream = DevinStream::new("model", "id");
        stream.push(&frame(0, &bytes(7, &uint(2, 120)))).unwrap();
        assert!(stream.finish().is_err());
        assert_eq!(stream.failure_status(), None);

        // Truncated reply with content and Connect end but no field-7 usage count fails finish():
        let mut uncounted = DevinStream::new("model", "id");
        uncounted
            .push(&frame(0, &string(3, "cut off mid-sentence")))
            .unwrap();
        uncounted.push(&frame(2, b"{}")).unwrap();
        assert!(uncounted.finish().is_err());
    }

    #[test]
    fn internal_error_resource_exhausted_maps_away_from_429_and_tool_ids_and_images_roundtrip() {
        use super::super::ProviderStream;
        let mut s = DevinStream::new("m", "id");
        assert!(s
            .push(&frame(
                2,
                br#"{"error":{"code":"resource_exhausted","message":"an internal error occurred"}}"#
            ))
            .is_err());
        assert_eq!(s.failure_status(), Some(502));
        assert_eq!(
            connect_error_status(
                &json!({"code":"resource_exhausted","message":"an internal error occurred: payload too large"})
            ),
            413
        );
        assert_eq!(
            connect_error_status(
                &json!({"code":"resource_exhausted","message":"daily quota exhausted"})
            ),
            429
        );

        for raw_id in [
            "call:1/2#3",
            "call_0123456789abcdef#00112233445566778899aabbccddeeff",
            "dv_literal",
        ] {
            let safe = sanitize_tool_call_id(raw_id);
            assert!(safe.len() <= 64);
            assert!(safe
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
            assert_eq!(restore_tool_call_id(&safe), raw_id);

            let chat = json!({
                "messages": [
                    {"role": "user", "content": "check"},
                    {"role": "assistant", "tool_calls": [{"id": safe, "type": "function", "function": {"name": "shot", "arguments": "{}"}}]},
                    {"role": "tool", "tool_call_id": safe, "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,eA=="}}]}
                ]
            });
            let wire = request(&chat, "swe-2", "k", "macos").unwrap();
            let body = &wire[5..];
            let mut saw_call = false;
            let mut saw_tool_img = false;
            for (n, f) in fields(body).unwrap() {
                if let (3, Field::Bytes(msg_bytes)) = (n, f) {
                    let mf = fields(msg_bytes).unwrap();
                    let role = field_int(&mf, 2);
                    if role == 2 {
                        for (mn, mv) in &mf {
                            if let (6, Field::Bytes(cb)) = (*mn, mv) {
                                assert_eq!(field_text(&fields(cb).unwrap(), 1), raw_id);
                                saw_call = true;
                            }
                        }
                    } else if role == 4 {
                        assert_eq!(field_text(&mf, 7), raw_id);
                        assert_eq!(field_text(&mf, 3), "(no output)");
                        saw_tool_img = mf.iter().any(|(mn, _)| *mn == 10);
                    }
                }
            }
            assert!(saw_call && saw_tool_img);
        }
    }
}
