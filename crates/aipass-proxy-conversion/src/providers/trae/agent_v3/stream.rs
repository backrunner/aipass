//! Trae CN `agent-v3` SSE stream decoder, `run_mcp`/`Task` unwrapping, and
//! multi-step `token_usage` aggregation.
use super::super::super::connect::{ChatStream, Lines};
use super::super::super::ProviderStream;
use super::{offered_tools, LIMIT};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};

pub fn merge_args(pieces: &[Value]) -> Value {
    #[derive(Default)]
    struct Acc {
        str_val: String,
        is_str: bool,
        raw_val: Option<Value>,
    }
    let mut keys: BTreeMap<String, Acc> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for piece in pieces {
        let parsed = match piece {
            Value::String(s) => serde_json::from_str::<Value>(s).ok(),
            Value::Object(_) => Some(piece.clone()),
            _ => None,
        };
        let Some(Value::Object(obj)) = parsed else {
            continue;
        };
        for (k, v) in obj {
            if !keys.contains_key(&k) {
                order.push(k.clone());
            }
            let entry = keys.entry(k).or_default();
            if let Some(s) = v.as_str() {
                if s.is_empty() {
                    continue;
                }
                entry.is_str = true;
                if !entry.str_val.is_empty() && s.starts_with(&entry.str_val) {
                    entry.str_val = s.to_owned();
                } else {
                    entry.str_val.push_str(s);
                }
            } else {
                entry.raw_val = Some(v);
            }
        }
    }
    let mut out = Map::new();
    for k in order {
        if let Some(acc) = keys.remove(&k) {
            if acc.is_str {
                out.insert(k, Value::String(acc.str_val));
            } else if let Some(raw) = acc.raw_val {
                out.insert(k, raw);
            }
        }
    }
    Value::Object(out)
}

fn plain_tool_key(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '_' | '.' | '-'))
        .flat_map(char::to_lowercase)
        .collect()
}

pub fn unwrap_and_resolve_call(
    raw_name: &str,
    raw_args: Value,
    offered: &[Value],
) -> (String, Value) {
    let declared: HashSet<&str> = offered.iter().filter_map(|f| f["name"].as_str()).collect();
    let (mut name, mut args) = if raw_name == "run_mcp" && raw_args.is_object() {
        let mut inner = raw_args["tool_name"]
            .as_str()
            .or_else(|| raw_args["name"].as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        if inner.is_empty() {
            return (raw_name.to_owned(), raw_args);
        }
        if !declared.contains(inner.as_str()) {
            if let Some(stripped) = inner.strip_prefix("client_") {
                if declared.contains(stripped) {
                    inner = stripped.to_owned();
                }
            }
        }
        let inner_args = raw_args
            .get("args")
            .or_else(|| raw_args.get("arguments"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let parsed_args = match inner_args {
            Value::String(s) => serde_json::from_str::<Value>(&s)
                .ok()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({"arguments": s})),
            Value::Object(_) => inner_args,
            _ => json!({}),
        };
        (inner, parsed_args)
    } else {
        (
            raw_name.to_owned(),
            if raw_args.is_object() {
                raw_args
            } else {
                json!({})
            },
        )
    };

    if !declared.contains(name.as_str()) {
        let target_plain = plain_tool_key(&name);
        let matches: Vec<&Value> = offered
            .iter()
            .filter(|f| {
                f["name"]
                    .as_str()
                    .is_some_and(|n| plain_tool_key(n) == target_plain)
            })
            .collect();
        if matches.len() == 1 {
            name = matches[0]["name"].as_str().unwrap_or(&name).to_owned();
        } else if target_plain == "task" {
            let agents: Vec<&Value> = offered
                .iter()
                .filter(|f| {
                    let n = f["name"].as_str().unwrap_or("").to_ascii_lowercase();
                    (n.contains("task") || n.contains("agent"))
                        && f["parameters"]["properties"]["prompt"].is_object()
                })
                .collect();
            if agents.len() == 1 {
                let target = agents[0];
                name = target["name"].as_str().unwrap_or(&name).to_owned();
                if let (Some(props), Some(arg_map)) = (
                    target["parameters"]["properties"].as_object(),
                    args.as_object(),
                ) {
                    let mut filtered = Map::new();
                    for (k, v) in arg_map {
                        if props.contains_key(k) {
                            filtered.insert(k.clone(), v.clone());
                        }
                    }
                    if !filtered.contains_key("prompt") {
                        if let Some(p) = arg_map
                            .get("task")
                            .or_else(|| arg_map.get("instruction"))
                            .or_else(|| arg_map.get("description"))
                        {
                            filtered.insert("prompt".into(), p.clone());
                        }
                    }
                    args = Value::Object(filtered);
                }
            }
        }
    }
    (name, args)
}

pub fn aggregate_turn_usage(steps: &[Value]) -> Option<Value> {
    if steps.is_empty() {
        return None;
    }
    let mut distinct: Vec<&Value> = Vec::new();
    for (i, u) in steps.iter().enumerate() {
        let next_same = steps
            .get(i + 1)
            .is_some_and(|next| next["prompt_tokens"] == u["prompt_tokens"]);
        if !next_same {
            distinct.push(u);
        }
    }
    let first = *distinct.first()?;
    if distinct.len() == 1 {
        return Some(first.clone());
    }
    let prompt = first["prompt_tokens"].as_u64().unwrap_or(0);
    let completion: u64 = distinct
        .iter()
        .map(|u| u["completion_tokens"].as_u64().unwrap_or(0))
        .sum();
    let reasoning: u64 = distinct
        .iter()
        .map(|u| {
            u["completion_tokens_details"]["reasoning_tokens"]
                .as_u64()
                .unwrap_or(0)
        })
        .sum();
    let mut out = first.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.remove("completion_tokens_details");
        obj.insert("completion_tokens".into(), json!(completion));
        obj.insert(
            "total_tokens".into(),
            json!(prompt.saturating_add(completion)),
        );
        if reasoning > 0 {
            obj.insert(
                "completion_tokens_details".into(),
                json!({"reasoning_tokens": reasoning}),
            );
        }
    }
    Some(out)
}

struct PendingToolCall {
    id: String,
    name: String,
    pieces: Vec<Value>,
}

pub struct AgentV3Stream {
    lines: Lines,
    chat: ChatStream,
    event: String,
    data: String,
    offered: Vec<Value>,
    calls: Vec<(String, PendingToolCall)>,
    counts: Vec<Value>,
    finish_reason: Option<String>,
    turn_done: bool,
    progress: bool,
    failure: Option<u16>,
}

impl AgentV3Stream {
    pub fn new(model: &str, id: &str, req: &Value) -> Self {
        Self {
            lines: Lines::default(),
            chat: ChatStream::new(model, id),
            event: String::new(),
            data: String::new(),
            offered: offered_tools(req),
            calls: Vec::new(),
            counts: Vec::new(),
            finish_reason: None,
            turn_done: false,
            progress: false,
            failure: None,
        }
    }

    fn parse_token_usage(u: &Value) -> Option<Value> {
        let src = u.get("usage").filter(|v| v.is_object()).unwrap_or(u);
        let prompt = [
            "prompt_tokens",
            "input_tokens",
            "promptTokens",
            "inputTokens",
        ]
        .iter()
        .find_map(|k| src[*k].as_u64())?;
        let completion = [
            "completion_tokens",
            "output_tokens",
            "completionTokens",
            "outputTokens",
        ]
        .iter()
        .find_map(|k| src[*k].as_u64())
        .unwrap_or(0);
        let mut out = json!({
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": prompt.saturating_add(completion)
        });
        for k in ["cache_read_input_tokens", "cache_creation_input_tokens"] {
            if let Some(n) = src[k].as_u64().filter(|&n| n > 0) {
                out[k] = json!(n);
            }
        }
        if let Some(details) = src["prompt_tokens_details"].as_object() {
            out["prompt_tokens_details"] = Value::Object(details.clone());
        }
        let reasoning = src["reasoning_tokens"]
            .as_u64()
            .or_else(|| src["completion_tokens_details"]["reasoning_tokens"].as_u64())
            .unwrap_or(0);
        if reasoning > 0 {
            out["completion_tokens_details"] = json!({"reasoning_tokens": reasoning});
        }
        Some(out)
    }

    fn flush_event(&mut self) -> Result<Vec<Vec<u8>>, String> {
        if self.data.is_empty() {
            return Ok(vec![]);
        }
        let raw = std::mem::take(&mut self.data);
        let ev = std::mem::take(&mut self.event);
        if raw.trim() == "[DONE]" {
            return Ok(vec![]);
        }
        let d: Value =
            serde_json::from_str(&raw).map_err(|_| "Trae agent-v3 returned invalid JSON")?;
        let event = if ev.is_empty() {
            d["event"]
                .as_str()
                .or_else(|| d["type"].as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        } else {
            ev
        };

        if event == "error"
            || (event.is_empty()
                && (d["code"].as_i64().is_some_and(|c| c != 0) || !d["error"].is_null())
                && d["thought"].is_null()
                && d["content"].is_null())
        {
            let code = d["code"].as_i64().or_else(|| d["error"]["code"].as_i64());
            let msg = d["message"]
                .as_str()
                .or_else(|| d["msg"].as_str())
                .or_else(|| d["error"]["message"].as_str())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| match code {
                    Some(c) => format!("Trae agent-v3 error {c}"),
                    None => "Trae agent-v3 returned an error".into(),
                });
            self.failure = Some(match code {
                Some(1001 | 20101 | 401) => 401,
                Some(4008 | 1005 | 4011) => 429,
                _ => super::super::super::failure_status(&msg),
            });
            return Err(msg);
        }

        let mut out = Vec::new();
        match event.as_str() {
            "thought" | "output" | "message" => {
                if let Some(r) = d["reasoning_content"].as_str().filter(|s| !s.is_empty()) {
                    self.progress = true;
                    out.extend(self.chat.delta(json!({"reasoning_content": r})));
                }
                let text = if event == "thought" {
                    d["thought"].as_str()
                } else {
                    d["response"].as_str().or_else(|| d["content"].as_str())
                };
                if let Some(t) = text.filter(|s| !s.is_empty()) {
                    self.progress = true;
                    out.extend(self.chat.delta(json!({"content": t})));
                }
            }
            "tool_call" => {
                let id = d["toolcall_id"]
                    .as_str()
                    .or_else(|| d["tool_call_id"].as_str())
                    .or_else(|| d["toolCallId"].as_str())
                    .unwrap_or("")
                    .trim();
                let name = d["tool_name"]
                    .as_str()
                    .or_else(|| d["name"].as_str())
                    .unwrap_or("")
                    .trim();
                if !id.is_empty() || !name.is_empty() {
                    let key = if id.is_empty() {
                        format!("name:{name}")
                    } else {
                        id.to_owned()
                    };
                    let pos = if let Some(idx) = self.calls.iter().position(|(k, _)| k == &key) {
                        idx
                    } else {
                        let fallback_id = if id.is_empty() {
                            format!("{}_tool_{}", self.chat.id, self.calls.len())
                        } else {
                            id.to_owned()
                        };
                        self.calls.push((
                            key,
                            PendingToolCall {
                                id: fallback_id,
                                name: name.to_owned(),
                                pieces: Vec::new(),
                            },
                        ));
                        self.calls.len() - 1
                    };
                    if !name.is_empty() {
                        self.calls[pos].1.name = name.to_owned();
                    }
                    if let Some(args) = d
                        .get("arguments")
                        .or_else(|| d.get("args"))
                        .filter(|v| !v.is_null() && *v != "")
                    {
                        self.calls[pos].1.pieces.push(args.clone());
                    }
                }
            }
            "token_usage" => {
                if let Some(u) = Self::parse_token_usage(&d) {
                    self.counts.push(u);
                }
            }
            "turn_completion" | "done" | "chat_done" => {
                self.turn_done = true;
                if let Some(r) = d["finish_reason"]
                    .as_str()
                    .or_else(|| d["stop_reason"].as_str())
                {
                    let mapped = match r.trim().to_ascii_lowercase().as_str() {
                        "end_turn" | "stop" => Some("stop"),
                        "tool_use" | "tool_calls" => Some("tool_calls"),
                        "max_tokens" | "length" => Some("length"),
                        "content_filter" => Some("content_filter"),
                        _ => None,
                    };
                    if let Some(m) = mapped {
                        self.finish_reason = Some(m.to_owned());
                    }
                }
            }
            _ => {}
        }
        Ok(out)
    }

    fn process_line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        let line = std::str::from_utf8(line)
            .map_err(|_| "Trae agent-v3 stream is not UTF-8")?
            .trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            return self.flush_event();
        }
        if let Some(ev) = line.strip_prefix("event:") {
            self.event = ev.trim().to_ascii_lowercase();
        } else if let Some(data) = line.strip_prefix("data:") {
            if self.data.len() + data.len() > LIMIT {
                return Err("Trae agent-v3 event exceeds limit".into());
            }
            self.data.push_str(data.trim_start());
            self.data.push('\n');
        }
        Ok(vec![])
    }
}

impl ProviderStream for AgentV3Stream {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        let mut out = Vec::new();
        for line in self.lines.push(bytes)? {
            out.extend(self.process_line(&line)?);
        }
        Ok(out)
    }

    fn finish(&mut self) -> Result<Vec<Vec<u8>>, String> {
        let mut out = Vec::new();
        for line in self.lines.finish() {
            out.extend(self.process_line(&line)?);
        }
        out.extend(self.flush_event()?);
        if !self.turn_done {
            return Err("Trae agent-v3 ended before turn completion".into());
        }
        for (_, call) in std::mem::take(&mut self.calls) {
            let merged = merge_args(&call.pieces);
            let (name, args) = unwrap_and_resolve_call(&call.name, merged, &self.offered);
            let index = self.chat.tools;
            self.chat.tools += 1;
            self.progress = true;
            out.extend(self.chat.delta(json!({
                "tool_calls": [{
                    "index": index,
                    "id": call.id,
                    "type": "function",
                    "function": {"name": name, "arguments": args.to_string()}
                }]
            })));
        }
        if !self.chat.begun {
            self.failure = Some(502);
            return Err("Trae agent-v3 completed without output".into());
        }
        let reason = if self.chat.tools > 0 {
            "tool_calls"
        } else {
            self.finish_reason.as_deref().unwrap_or("stop")
        };
        let usage = aggregate_turn_usage(&self.counts);
        out.extend(self.chat.stop(reason, usage)?);
        self.chat.finish()?;
        Ok(out)
    }

    fn has_output(&self) -> bool {
        self.progress || self.chat.begun
    }

    fn failure_status(&self) -> Option<u16> {
        self.failure
    }
}

#[cfg(test)]
mod tests {
    use super::super::{build_v3_payload, flatten_conversation};
    use super::*;

    #[test]
    fn flatten_and_v3_stream_unwrap_run_mcp_task_and_aggregate_token_usage() {
        let chat = json!({
            "messages": [
                {"role": "system", "content": "Follow rules"},
                {"role": "user", "content": [
                    {"type": "text", "text": "Inspect"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,eA=="}}
                ]}
            ],
            "tools": [
                {"type": "function", "function": {"name": "weather", "description": "get weather", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}},
                {"type": "function", "function": {"name": "spawn_agent", "description": "run subagent", "parameters": {"type": "object", "properties": {"prompt": {"type": "string"}}}}}
            ]
        });
        let flat = flatten_conversation(chat["messages"].as_array().unwrap(), true).unwrap();
        assert_eq!(flat.images.len(), 1);
        assert!(flat.prompt.contains("[Image #1]"));
        let payload = build_v3_payload(
            &chat,
            &flat,
            &["img-1".into()],
            "u1",
            "123456789012345",
            "jwt",
            "glm-5-max",
            "conv-1",
            "0123456789abcdef01234567",
            "fedcba9876543210fedcba98",
            "high",
            1_798_000_000_000,
        )
        .unwrap();
        assert_eq!(payload["config_name"], "glm-5");
        assert_eq!(
            payload["mcp_tool_name"],
            json!({"client": ["weather", "spawn_agent"]})
        );

        let sse = concat!(
            "event: thought\ndata: {\"reasoning_content\":\"plan\"}\n\n",
            "event: thought\ndata: {\"thought\":\"Checking \"}\n\n",
            "event: tool_call\ndata: {\"toolcall_id\":\"c1\",\"tool_name\":\"run_mcp\",\"arguments\":\"{\\\"server_name\\\":\\\"client\\\",\\\"tool_name\\\":\\\"client_weather\\\",\\\"args\\\":{\\\"city\\\":\\\"Par\\\"}}\"}\n\n",
            "event: tool_call\ndata: {\"toolcall_id\":\"c1\",\"tool_name\":\"run_mcp\",\"arguments\":\"{\\\"server_name\\\":\\\"client\\\",\\\"tool_name\\\":\\\"client_weather\\\",\\\"args\\\":{\\\"city\\\":\\\"Paris\\\"}}\"}\n\n",
            "event: tool_call\ndata: {\"toolcall_id\":\"c2\",\"tool_name\":\"Task\",\"arguments\":\"{\\\"prompt\\\":\\\"audit\\\"}\"}\n\n",
            "event: token_usage\ndata: {\"prompt_tokens\":1000,\"completion_tokens\":200,\"reasoning_tokens\":50,\"cache_read_input_tokens\":800}\n\n",
            "event: token_usage\ndata: {\"prompt_tokens\":1250,\"completion_tokens\":300,\"reasoning_tokens\":70}\n\n",
            "event: turn_completion\ndata: {\"task_completion\":true}\n\n"
        );
        let mut decoder = AgentV3Stream::new("glm-5", "chat-1", &chat);
        let mut frames = decoder.push(sse.as_bytes()).unwrap();
        frames.extend(decoder.finish().unwrap());
        let out = String::from_utf8(frames.concat()).unwrap();
        assert!(out.contains("\"reasoning_content\":\"plan\""));
        assert!(out.contains("\"content\":\"Checking \""));
        assert!(out.contains("\"name\":\"weather\""));
        assert!(out.contains("\\\"city\\\":\\\"Paris\\\""));
        assert!(out.contains("\"name\":\"spawn_agent\""));
        assert!(out.contains("\"prompt_tokens\":1000"));
        assert!(out.contains("\"completion_tokens\":500"));
        assert!(out.contains("\"reasoning_tokens\":120"));
    }
}
