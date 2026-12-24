use super::connect::{text, ChatStream, Lines, ToolArguments, MAX_FRAME};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
pub mod schema;
pub use schema::{
    build_model_config, classify_error_status, extract_paid_confirm_code,
    mend_illegal_ref_on_error, mend_tool_schemas_proactively, RefMendStage, SchemaRefCache,
};

const ALPHABET: &[u8] = b"_doRTgHZBKcGVjlvpC,@aFSx#DPuNJme&i*MzLOEn)sUrthbf%Y^w.(kIQyXqWA!";
const NORMAL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
pub const CLIENT_VERSION: &str = "1.1.107-hotfix.5";
pub const STRUCTURED_OUTPUT_TOOL: &str = "StructuredOutput";

pub fn encode_body(bytes: &[u8]) -> String {
    let s: Vec<u8> = STANDARD
        .encode(bytes)
        .bytes()
        .map(|b| {
            if b == b'=' {
                b'$'
            } else {
                ALPHABET[NORMAL.iter().position(|x| *x == b).unwrap()]
            }
        })
        .collect();
    let n = s.len() / 3;
    String::from_utf8([&s[s.len() - n..], &s[n..s.len() - n], &s[..n]].concat()).unwrap()
}

pub fn decode_body(s: &str) -> Result<Vec<u8>, String> {
    let s = s.as_bytes();
    if s.len() > MAX_FRAME || !s.len().is_multiple_of(4) {
        return Err("invalid Qoder body length".into());
    }
    let n = s.len() / 3;
    let s = [&s[s.len() - n..], &s[n..s.len() - n], &s[..n]].concat();
    let mapped = s
        .into_iter()
        .map(|b| {
            if b == b'$' {
                Ok(b'=')
            } else {
                ALPHABET
                    .iter()
                    .position(|x| *x == b)
                    .map(|n| NORMAL[n])
                    .ok_or("invalid Qoder body alphabet")
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    STANDARD
        .decode(mapped)
        .map_err(|_| "invalid Qoder body encoding".into())
}

fn format_schema(rf: &Value) -> Option<&Value> {
    rf.get("json_schema")
        .and_then(|js| js.get("schema"))
        .or_else(|| rf.get("schema"))
        .filter(|s| s.is_object())
}

pub fn uses_structured_output_tool(chat: &Value) -> bool {
    let rf = &chat["response_format"];
    if rf["type"] != "json_schema" {
        return false;
    }
    let Some(schema) = format_schema(rf) else {
        return false;
    };
    if schema["type"] != "object" {
        return false;
    }
    if chat["tool_choice"] == "none" {
        return true;
    }
    !chat["tools"]
        .as_array()
        .is_some_and(|tools| tools.iter().any(|t| t["type"] == "function"))
}

fn response_format_instruction(chat: &Value, injected_tool: bool) -> Option<String> {
    if injected_tool {
        return None;
    }
    let rf = &chat["response_format"];
    match rf["type"].as_str() {
        Some("json_schema") => {
            if let Some(schema) = format_schema(rf) {
                Some(format!(
                    "Respond with a single JSON value and nothing else, matching this JSON schema:\n{schema}."
                ))
            } else {
                Some("Respond with a single JSON object and nothing else.".into())
            }
        }
        Some("json_object") => Some("Respond with a single JSON object and nothing else.".into()),
        _ => None,
    }
}

pub fn request(chat: &Value, config: &Value, session: &str, now: u64) -> Result<Value, String> {
    let messages = chat["messages"]
        .as_array()
        .ok_or("Qoder messages must be an array")?;
    let system = messages
        .iter()
        .filter(|m| m["role"] == "system" || m["role"] == "developer")
        .map(|m| text(&m["content"]))
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut system = format!(
        "You are a Qoder agent. Use the instructions below and the tools available to you to assist the user.\n\n{system}"
    );
    let mut tools = vec![];
    let structured_tool = uses_structured_output_tool(chat);
    if structured_tool {
        let rf = &chat["response_format"];
        let schema = format_schema(rf)
            .cloned()
            .unwrap_or_else(|| json!({"type":"object"}));
        let said = rf["json_schema"]["description"]
            .as_str()
            .or_else(|| rf["description"].as_str())
            .map(str::trim)
            .unwrap_or("");
        let description = if said.is_empty() {
            "Return the answer as this tool's arguments. You MUST call this tool exactly once."
                .to_owned()
        } else {
            format!(
                "Return the answer as this tool's arguments. You MUST call this tool exactly once. {said}"
            )
        };
        tools.push(json!({
            "type": "function",
            "function": {
                "name": STRUCTURED_OUTPUT_TOOL,
                "description": description,
                "parameters": schema
            }
        }));
        system.push_str("\nYou must call an available function in this response.");
    } else {
        if chat["tool_choice"] != "none" {
            for t in chat["tools"].as_array().into_iter().flatten() {
                if t["type"] != "function" {
                    return Err("Qoder only supports function tools".into());
                }
                tools.push(t.clone());
            }
        }
        if chat["tool_choice"] == "required" && !tools.is_empty() {
            system.push_str("\nYou must call an available function in this response.");
        }
        if chat["tool_choice"].is_object() {
            return Err("Qoder cannot force a named function".into());
        }
        if let Some(instruction) = response_format_instruction(chat, false) {
            system.push_str("\n\n");
            system.push_str(&instruction);
        }
    }

    let sys = json!({"type":"text","text":system});
    let mut turns = vec![json!({"role":"system","content":[sys.clone()]})];
    let mut pending_images = vec![];
    for m in messages {
        let role = m["role"].as_str().unwrap_or("");
        if matches!(role, "system" | "developer") {
            continue;
        }
        let mut m = m.clone();
        if role == "tool" {
            let mut t = text(&m["content"]);
            for p in m["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p["type"] == "image_url")
            {
                pending_images.push(json!({"type":"text","text":format!("[From tool call {}:]",m["tool_call_id"].as_str().unwrap_or(""))}));
                pending_images.push(p.clone());
            }
            if !pending_images.is_empty() {
                t.push_str("\n[Tool images follow in the next user message.]");
            }
            m["content"] = json!(t);
            turns.push(m);
            continue;
        }
        if role != "user" && !pending_images.is_empty() {
            turns.push(json!({"role":"user","content":std::mem::take(&mut pending_images)}));
        }
        if role == "assistant" && m["tool_calls"].is_array() {
            m["content"] = json!(text(&m["content"]));
            turns.push(m);
            continue;
        }
        let mut blocks = m["content"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| vec![json!({"type":"text","text":m["content"]})]);
        for p in &blocks {
            if !matches!(p["type"].as_str(), Some("text" | "image_url")) {
                return Err("unsupported Qoder content block".into());
            }
        }
        if role == "assistant" && blocks.iter().any(|p| p["type"] != "text") {
            return Err("Qoder assistant history cannot contain images".into());
        }
        if role == "user" && !pending_images.is_empty() {
            let mut images = std::mem::take(&mut pending_images);
            images.append(&mut blocks);
            blocks = images;
        }
        m["content"] = json!(blocks);
        turns.push(m);
    }
    if !pending_images.is_empty() {
        turns.push(json!({"role":"user","content":pending_images}));
    }
    let tc = &config["thinking_config"];
    let thinks = if tc.is_object() {
        !tc["enabled"].is_null()
    } else {
        config["is_reasoning"] == true
    };
    let always = tc.is_object() && !tc["enabled"].is_null() && tc["disabled"].is_null();
    let asked = chat["reasoning_effort"].as_str().unwrap_or("");
    let on = thinks && (asked != "none" || always);
    let mut params = json!({
        "enable_thinking": on,
        "max_tokens": chat["max_completion_tokens"]
            .as_u64()
            .or(chat["max_tokens"].as_u64())
            .unwrap_or(32000)
    });
    let levels: Vec<_> = tc["enabled"]["efforts"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, _)| k.as_str())
        .collect();
    if on && !levels.is_empty() {
        let rank = [
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ];
        let effort = if asked.is_empty() {
            tc["enabled"]["efforts"]
                .as_object()
                .into_iter()
                .flatten()
                .find(|(_, v)| v["is_default"] == true)
                .map(|(k, _)| k.as_str())
                .unwrap_or("")
        } else if levels.contains(&asked) {
            asked
        } else {
            let at = rank.iter().position(|e| *e == asked).unwrap_or(3) as i32;
            levels
                .iter()
                .copied()
                .min_by_key(|l| {
                    let n = rank.iter().position(|e| e == l).unwrap_or(3) as i32;
                    ((n - at).abs(), -n)
                })
                .unwrap_or("")
        };
        if !effort.is_empty() {
            params["reasoning_effort"] = json!(effort);
        }
    }
    if let Some(n) = config["max_input_tokens"].as_u64().filter(|n| *n > 0) {
        params["context_length"] = json!(n);
    }
    for turn in &mut turns {
        if turn["role"] == "user" {
            turn["contents"] = turn["content"].clone();
        }
    }
    if let Some(last) = turns.last_mut().filter(|m| m["role"] == "user") {
        if let Some(block) = last["content"].as_array_mut().and_then(|blocks| {
            blocks
                .iter_mut()
                .rev()
                .find(|b| matches!(b["type"].as_str(), Some("text" | "image_url")))
        }) {
            block["cache_control"] = json!({"type":"ephemeral"});
        }
        last["contents"] = last["content"].clone();
    }
    let request_id = uuid::Uuid::new_v4().to_string();
    let model_cfg = build_model_config(config, on);
    let mut body = json!({
        "request_id": request_id,
        "chat_record_id": request_id,
        "session_id": session,
        "stream": true,
        "chat_task": "FREE_INPUT",
        "is_reply": true,
        "is_retry": false,
        "source": 1,
        "version": "3",
        "aliyun_user_type": "",
        "parameters": params,
        "business": {
            "product": "app",
            "version": CLIENT_VERSION,
            "type": "agent",
            "id": session,
            "name": "AIPass session",
            "begin_at": now,
            "stage": "start"
        },
        "agent_id": "agent_common",
        "task_id": "common",
        "session_type": "app",
        "model_config": model_cfg,
        "system": [sys],
        "messages": turns
    });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    Ok(body)
}

fn parse_call(raw: &str) -> Result<(String, Value), String> {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        if let Some(name) = v["name"].as_str().filter(|s| !s.trim().is_empty()) {
            if v["arguments"].is_object() {
                return Ok((name.trim().into(), v["arguments"].clone()));
            }
        }
    }
    let start = raw
        .find("<function=")
        .ok_or("invalid Qoder XML tool call")?
        + 10;
    let end = start + raw[start..].find('>').ok_or("invalid Qoder XML function")?;
    let name = raw[start..end].trim();
    if name.is_empty() {
        return Err("Qoder tool name missing".into());
    }
    let close = raw[end + 1..]
        .find("</function>")
        .ok_or("unterminated Qoder function")?
        + end
        + 1;
    let mut rest = &raw[end + 1..close];
    let mut args = json!({});
    while let Some(i) = rest.find("<parameter=") {
        rest = &rest[i + 11..];
        let end = rest.find('>').ok_or("invalid Qoder parameter")?;
        let key = rest[..end].trim();
        rest = &rest[end + 1..];
        let end = rest
            .find("</parameter>")
            .ok_or("unterminated Qoder parameter")?;
        let value = rest[..end].trim();
        args[key] = serde_json::from_str(value).unwrap_or_else(|_| json!(value));
        rest = &rest[end + 12..];
    }
    Ok((name.into(), args))
}

#[derive(Default)]
struct NativeTool {
    index: usize,
    id: String,
    name: String,
    arguments: ToolArguments,
}

pub struct QoderStream {
    status: Option<u16>,
    last_error: String,
    lines: Lines,
    chat: ChatStream,
    buffer: String,
    in_call: bool,
    finish: String,
    usage: Option<Value>,
    charged_credit: Option<f64>,
    native: std::collections::HashMap<u64, NativeTool>,
    structured_output: bool,
    structured_call_index: Option<usize>,
    held_text: String,
}

impl QoderStream {
    pub fn new(model: &str, id: &str) -> Self {
        Self {
            status: None,
            last_error: String::new(),
            lines: Lines::default(),
            chat: ChatStream::new(model, id),
            buffer: String::new(),
            in_call: false,
            finish: String::new(),
            usage: None,
            charged_credit: None,
            native: std::collections::HashMap::new(),
            structured_output: false,
            structured_call_index: None,
            held_text: String::new(),
        }
    }

    pub fn for_request(model: &str, id: &str, chat: &Value) -> Self {
        let mut s = Self::new(model, id);
        s.structured_output = uses_structured_output_tool(chat);
        s
    }

    pub fn last_error(&self) -> &str {
        &self.last_error
    }

    fn emit_content(&mut self, part: &str) -> Result<Vec<Vec<u8>>, String> {
        if part.is_empty() {
            return Ok(vec![]);
        }
        if self.structured_output {
            if self.structured_call_index.is_none() {
                if self.held_text.len().saturating_add(part.len()) > MAX_FRAME {
                    return Err("Qoder structured output buffer exceeds limit".into());
                }
                self.held_text.push_str(part);
            }
            Ok(vec![])
        } else {
            Ok(self.chat.delta(json!({"content": part})))
        }
    }

    fn text(&mut self, text: &str) -> Result<Vec<Vec<u8>>, String> {
        self.buffer.push_str(text);
        if self.buffer.len() > MAX_FRAME {
            return Err("Qoder tool buffer exceeds limit".into());
        }
        let mut out = vec![];
        loop {
            let tag = if self.in_call {
                "</tool_call>"
            } else {
                "<tool_call>"
            };
            if let Some(i) = self.buffer.find(tag) {
                let part = self.buffer[..i].to_owned();
                self.buffer = self.buffer[i + tag.len()..].into();
                if self.in_call {
                    let (name, args) = parse_call(&part)?;
                    if self.structured_output {
                        if self.structured_call_index.is_none() {
                            self.structured_call_index = Some(0);
                            self.held_text.clear();
                            out.extend(self.chat.delta(json!({"content": args.to_string()})));
                        }
                    } else {
                        let index = self.chat.tools;
                        self.chat.tools += 1;
                        out.extend(self.chat.delta(json!({"tool_calls":[{"index":index,"id":format!("{}_tool_{index}",self.chat.id),"type":"function","function":{"name":name,"arguments":args.to_string()}}]})));
                    }
                } else if !part.is_empty() {
                    out.extend(self.emit_content(&part)?);
                }
                self.in_call = !self.in_call;
                continue;
            }
            if !self.in_call {
                let keep = (1..tag.len())
                    .rev()
                    .find(|n| self.buffer.ends_with(&tag[..*n]))
                    .unwrap_or(0);
                let n = self.buffer.len() - keep;
                if n > 0 {
                    let chunk = self.buffer[..n].to_owned();
                    self.buffer = self.buffer[n..].into();
                    out.extend(self.emit_content(&chunk)?);
                }
            }
            break;
        }
        Ok(out)
    }

    fn take_final_usage(&mut self) -> Option<Value> {
        let mut usage = self.usage.take()?;
        if let Some(obj) = usage.as_object_mut() {
            obj.remove("credits");
            obj.remove("original_credits");
            if let Some(credit) = self.charged_credit.take() {
                obj.insert("credit".into(), json!(credit));
            }
        }
        Some(usage)
    }

    pub fn push(&mut self, data: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        if self.chat.done {
            return Ok(vec![]);
        }
        let lines = self.lines.push(data)?;
        self.decode(lines)
    }

    fn decode(&mut self, lines: Vec<Vec<u8>>) -> Result<Vec<Vec<u8>>, String> {
        let mut out = vec![];
        for line in lines {
            let line = std::str::from_utf8(&line)
                .map_err(|_| "invalid Qoder stream UTF-8")?
                .trim();
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            if data.trim() == "[DONE]" {
                continue;
            }
            let env: Value =
                serde_json::from_str(data).map_err(|_| "invalid Qoder stream envelope")?;
            let parsed = env["body"].as_str().map(serde_json::from_str::<Value>);
            let code = parsed
                .as_ref()
                .and_then(|body| body.as_ref().ok())
                .and_then(|body| body.get("code"));
            if code.is_some_and(|v| v == 406 || v == "406")
                || (env["statusCodeValue"] == 406 && code.is_none())
            {
                let usage = self.take_final_usage();
                out.extend(self.chat.stop("content_filter", usage)?);
                break;
            }
            if env["statusCodeValue"].as_u64().is_some_and(|n| n != 200) {
                let raw_code = env["statusCodeValue"].as_u64().unwrap_or(502);
                let http_status = u16::try_from(raw_code).unwrap_or(502);
                let raw_env = env.to_string();
                let (classified, msg) = classify_error_status(http_status, &raw_env);
                self.status = Some(classified);
                self.last_error = raw_env;
                return Err(msg);
            }
            let chunk = parsed
                .ok_or("Qoder stream body missing")?
                .map_err(|_| "invalid Qoder stream chunk")?;
            let d = &chunk["choices"][0]["delta"];
            if let Some(s) = d["reasoning_content"].as_str() {
                out.extend(self.chat.delta(json!({"reasoning_content":s})));
            }
            if let Some(s) = d["content"].as_str() {
                out.extend(self.text(s)?);
            }
            for t in d["tool_calls"].as_array().into_iter().flatten() {
                if !t.is_object() || t.get("function").is_some_and(|v| !v.is_object()) {
                    return Err("invalid Qoder tool call".into());
                }
                let index = t["index"].as_u64().unwrap_or(0);
                if !self.native.contains_key(&index) && self.native.len() >= 1024 {
                    return Err("Qoder tool count exceeds limit".into());
                }
                let next = if self.structured_output {
                    self.native.len()
                } else {
                    self.chat.tools
                };
                let tool = self.native.entry(index).or_insert_with(|| {
                    if !self.structured_output {
                        self.chat.tools += 1;
                    }
                    NativeTool {
                        index: next,
                        ..Default::default()
                    }
                });
                for (value, field) in [
                    (t.get("id"), &mut tool.id),
                    (t["function"].get("name"), &mut tool.name),
                ] {
                    if let Some(value) = value {
                        let value = value.as_str().ok_or("invalid Qoder tool identity")?;
                        if field.len().saturating_add(value.len()) > 4096 {
                            return Err("Qoder tool identity exceeds limit".into());
                        }
                        field.push_str(value);
                    }
                }
                let mut args_piece = None;
                if let Some(args) = t["function"].get("arguments") {
                    let s = args.as_str().ok_or("invalid Qoder tool arguments")?;
                    tool.arguments.push(s)?;
                    args_piece = Some(s.to_owned());
                }
                let tool_index = tool.index;
                if self.structured_output {
                    if self.structured_call_index.is_none() {
                        self.structured_call_index = Some(tool_index);
                        self.held_text.clear();
                    }
                    if self.structured_call_index == Some(tool_index) {
                        if let Some(piece) = args_piece.filter(|p| !p.is_empty()) {
                            out.extend(self.chat.delta(json!({"content": piece})));
                        }
                    }
                } else {
                    let mut t = t.clone();
                    t["index"] = json!(tool_index);
                    out.extend(self.chat.delta(json!({"tool_calls":[t]})));
                }
            }
            if let Some(reason) = chunk["choices"][0]["finish_reason"].as_str() {
                self.finish = reason.into();
            }
            if chunk["usage"].is_object() {
                if chunk["usage"]["credits"].is_number() {
                    if let Some(c) = chunk["usage"]["credits"]
                        .as_f64()
                        .filter(|n| n.is_finite() && *n >= 0.0)
                    {
                        self.charged_credit = Some(c);
                    }
                }
                self.usage = Some(chunk["usage"].clone());
            }
        }
        Ok(out)
    }

    pub fn finish(&mut self) -> Result<Vec<Vec<u8>>, String> {
        if self.chat.done {
            return Ok(vec![]);
        }
        let lines = self.lines.finish();
        let mut out = self.decode(lines)?;
        if self.chat.done {
            return Ok(out);
        }
        if self.in_call || self.finish.is_empty() {
            return Err("Qoder reply ended before completion".into());
        }
        for tool in self.native.values() {
            if tool.id.is_empty() || tool.name.is_empty() {
                return Err("incomplete Qoder tool identity".into());
            }
            tool.arguments.finish()?;
        }
        if !self.buffer.is_empty() {
            let tail = std::mem::take(&mut self.buffer);
            out.extend(self.emit_content(&tail)?);
        }
        if self.structured_output
            && self.structured_call_index.is_none()
            && !self.held_text.is_empty()
        {
            let held = std::mem::take(&mut self.held_text);
            out.extend(self.chat.delta(json!({"content": held})));
        }
        let stop_reason = if self.structured_output && self.finish == "tool_calls" {
            "stop".to_owned()
        } else {
            self.finish.clone()
        };
        let usage = self.take_final_usage();
        out.extend(self.chat.stop(&stop_reason, usage)?);
        Ok(out)
    }
}

impl super::ProviderStream for QoderStream {
    fn has_output(&self) -> bool {
        self.chat.begun
            || self.chat.done
            || self.in_call
            || !self.buffer.is_empty()
            || !self.held_text.is_empty()
    }
    fn push(&mut self, b: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        QoderStream::push(self, b)
    }
    fn finish(&mut self) -> Result<Vec<Vec<u8>>, String> {
        QoderStream::finish(self)
    }
    fn failure_status(&self) -> Option<u16> {
        self.status
    }
}

#[cfg(test)]
mod tests;
