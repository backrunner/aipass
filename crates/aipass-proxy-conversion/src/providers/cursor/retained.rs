use super::*;
use std::collections::HashMap;
use std::time::Instant;

const ALLOWED_TOOL_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

#[derive(Clone, Debug)]
pub struct PendingCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    pub(super) request_id: u64,
    pub(super) exec: String,
    pub(super) received_at: Instant,
}

pub fn arguments_match(given: &Value, sent: &Value, schema: Option<&Value>) -> bool {
    arguments_match_depth(given, sent, schema, 0)
}

fn arguments_match_depth(
    given: &Value,
    sent: &Value,
    schema: Option<&Value>,
    depth: usize,
) -> bool {
    if given == sent {
        return true;
    }
    if depth > 64 {
        return false;
    }
    if let (Value::Object(_), Value::String(raw)) = (given, sent) {
        if schema.and_then(|s| s["type"].as_str()) == Some("string") {
            return serde_json::from_str::<Value>(raw)
                .ok()
                .is_some_and(|parsed| parsed.is_object() && &parsed == given);
        }
        return false;
    }
    match (given, sent) {
        (Value::Array(ga), Value::Array(sa)) => {
            let item_schema = schema.and_then(|s| s.get("items"));
            ga.len() == sa.len()
                && ga
                    .iter()
                    .zip(sa)
                    .all(|(g, s)| arguments_match_depth(g, s, item_schema, depth + 1))
        }
        (Value::Object(go), Value::Object(so)) => {
            if so.keys().any(|k| !go.contains_key(k)) {
                return false;
            }
            let props = schema
                .and_then(|s| s.get("properties"))
                .and_then(Value::as_object);
            for (k, gv) in go {
                let prop = props.and_then(|p| p.get(k));
                if let Some(sv) = so.get(k) {
                    if !arguments_match_depth(gv, sv, prop, depth + 1) {
                        return false;
                    }
                } else if prop.and_then(|p| p.get("default")) != Some(gv) {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

fn is_pure_reminder_str(s: &str) -> bool {
    let mut rest = s.trim();
    if rest.is_empty() {
        return false;
    }
    while !rest.is_empty() {
        let Some(after_open) = rest.strip_prefix("<system-reminder>") else {
            return false;
        };
        let Some(close_idx) = after_open.find("</system-reminder>") else {
            return false;
        };
        let inner = &after_open[..close_idx];
        if inner.contains("<system-reminder>") {
            return false;
        }
        rest = after_open[close_idx + "</system-reminder>".len()..].trim_start();
    }
    true
}

pub fn is_pure_system_reminders(m: &Value) -> bool {
    let Some(obj) = m.as_object() else {
        return false;
    };
    if obj.get("role").and_then(Value::as_str) != Some("user")
        || obj.keys().any(|k| k != "role" && k != "content")
    {
        return false;
    }
    match obj.get("content") {
        Some(Value::String(s)) => is_pure_reminder_str(s),
        Some(Value::Array(parts)) if !parts.is_empty() => {
            let mut joined = String::new();
            for p in parts {
                let Some(po) = p.as_object() else {
                    return false;
                };
                if po.len() != 2
                    || po.get("type").and_then(Value::as_str) != Some("text")
                    || !po.get("text").is_some_and(Value::is_string)
                {
                    return false;
                }
                joined.push_str(po["text"].as_str().unwrap_or(""));
            }
            is_pure_reminder_str(&joined)
        }
        _ => false,
    }
}

fn reminder_text_blocks(m: &Value) -> Vec<Value> {
    match &m["content"] {
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| {
                p["text"]
                    .as_str()
                    .map(|t| json!({"type": "text", "text": t}))
            })
            .collect(),
        _ => vec![],
    }
}

fn append_blocks_to_tool_result(tool_msg: &mut Value, extra: Vec<Value>) {
    if extra.is_empty() {
        return;
    }
    let mut blocks = match &tool_msg["content"] {
        Value::String(s) if !s.is_empty() => vec![json!({"type": "text", "text": s})],
        Value::String(_) | Value::Null => vec![],
        Value::Array(arr) => arr.clone(),
        other => vec![other.clone()],
    };
    blocks.extend(extra);
    tool_msg["content"] = Value::Array(blocks);
}

fn strip_announced_image_note(text: &str) -> Option<(&str, Option<usize>)> {
    if let Some(base) =
        text.strip_suffix("[The tool returned an image; it follows in the next message.]")
    {
        return Some((
            base.strip_suffix("\n\n")
                .or_else(|| base.strip_suffix('\n'))
                .unwrap_or(base),
            Some(1),
        ));
    }
    if let Some(base) = text.strip_suffix("[Tool images follow in the next user message.]") {
        return Some((
            base.strip_suffix("\n\n")
                .or_else(|| base.strip_suffix('\n'))
                .unwrap_or(base),
            None,
        ));
    }
    let marker = " images; they follow in the next message.]";
    let without_end = text.strip_suffix(marker)?;
    let open = without_end.rfind("[The tool returned ")?;
    let count_str = &without_end[open + "[The tool returned ".len()..];
    let count: usize = count_str.parse().ok()?;
    if count == 0 {
        return None;
    }
    let base = &without_end[..open];
    Some((
        base.strip_suffix("\n\n")
            .or_else(|| base.strip_suffix('\n'))
            .unwrap_or(base),
        Some(count),
    ))
}

fn is_plain_image_part(p: &Value) -> bool {
    p.as_object().is_some_and(|o| {
        o.get("type").and_then(Value::as_str) == Some("image_url")
            && o.keys().all(|k| k == "type" || k == "image_url")
    })
}

fn match_lifted_header_id<'a>(head: &str, candidates: &[&'a str]) -> Option<&'a str> {
    for &id in candidates {
        if head == format!("[From the result of tool call {id}:]")
            || head == format!("[From tool call {id}:]")
            || (head.starts_with("[From the result of ")
                && head.ends_with(&format!(" (tool call {id}):]")))
        {
            return Some(id);
        }
    }
    None
}

fn fold_lifted_tool_images(tool_msgs: &[Value], user_msg: &Value) -> Option<Vec<Value>> {
    let user_obj = user_msg.as_object()?;
    if user_obj.get("role").and_then(Value::as_str) != Some("user")
        || user_obj.keys().any(|k| k != "role" && k != "content")
    {
        return None;
    }
    let parts = user_obj.get("content")?.as_array()?;
    if parts.is_empty() {
        return None;
    }

    let mut owed: HashMap<String, (String, Option<usize>)> = HashMap::new();
    for r in tool_msgs {
        if r["role"] != "tool" {
            return None;
        }
        let id = r["tool_call_id"].as_str()?;
        if let Some(content_str) = r["content"].as_str() {
            if let Some((clean_text, expected_n)) = strip_announced_image_note(content_str) {
                owed.insert(id.to_owned(), (clean_text.to_owned(), expected_n));
            }
        }
    }
    if owed.is_empty() {
        return None;
    }

    let candidate_ids: Vec<&str> = owed.keys().map(String::as_str).collect();
    let mut collected: HashMap<String, Vec<Value>> = HashMap::new();
    let mut i = 0usize;
    while i < parts.len() {
        let Some(head) = parts[i]
            .as_object()
            .filter(|o| o.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|o| o.get("text"))
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("[From "))
        else {
            break;
        };
        let id = match_lifted_header_id(head, &candidate_ids)?;
        let (_, expected_n) = owed.get(id)?;
        i += 1;
        let mut imgs = Vec::new();
        match expected_n {
            Some(n) => {
                if collected.contains_key(id) || i + *n > parts.len() {
                    return None;
                }
                for p in &parts[i..i + *n] {
                    if !is_plain_image_part(p) {
                        return None;
                    }
                    imgs.push(p.clone());
                }
                i += *n;
            }
            None => {
                while i < parts.len() && is_plain_image_part(&parts[i]) {
                    imgs.push(parts[i].clone());
                    i += 1;
                }
                if imgs.is_empty() {
                    return None;
                }
            }
        }
        collected.entry(id.to_owned()).or_default().extend(imgs);
    }
    if collected.len() != owed.len() {
        return None;
    }
    let rest = &parts[i..];
    if !rest.is_empty() && !is_pure_system_reminders(&json!({"role": "user", "content": rest})) {
        return None;
    }

    let mut folded: Vec<Value> = tool_msgs.to_vec();
    for msg in &mut folded {
        let id = msg["tool_call_id"].as_str().unwrap_or("");
        if let (Some((clean_text, _)), Some(imgs)) = (owed.get(id), collected.remove(id)) {
            let mut blocks = Vec::new();
            if !clean_text.is_empty() {
                blocks.push(json!({"type": "text", "text": clean_text}));
            }
            blocks.extend(imgs);
            msg["content"] = Value::Array(blocks);
        }
    }
    if !rest.is_empty() {
        if let Some(last) = folded.last_mut() {
            append_blocks_to_tool_result(last, rest.to_vec());
        }
    }
    Some(folded)
}

pub fn fold_continuation_results(tail: &[Value]) -> Result<Vec<Value>, String> {
    if tail.is_empty() {
        return Err("return exactly one result per Cursor call".into());
    }
    if tail.iter().all(|m| m["role"] == "tool") {
        return Ok(tail.to_vec());
    }
    if tail.len() >= 2 && tail[..tail.len() - 1].iter().all(|m| m["role"] == "tool") {
        let tool_msgs = &tail[..tail.len() - 1];
        let trailing = &tail[tail.len() - 1];
        if let Some(folded) = fold_lifted_tool_images(tool_msgs, trailing) {
            return Ok(folded);
        }
        if is_pure_system_reminders(trailing) {
            let mut folded = tool_msgs.to_vec();
            if let Some(last) = folded.last_mut() {
                append_blocks_to_tool_result(last, reminder_text_blocks(trailing));
            }
            return Ok(folded);
        }
    }
    Err("invalid Cursor tool continuation tail".into())
}

pub fn continuation_call_ids(messages: &[Value]) -> Vec<&str> {
    if messages.is_empty() {
        return vec![];
    }
    let end = if messages.last().is_some_and(|m| m["role"] == "user") {
        let user_idx = messages.len() - 1;
        let mut start = user_idx;
        while start > 0 && messages[start - 1]["role"] == "tool" {
            start -= 1;
        }
        if start == user_idx || fold_continuation_results(&messages[start..]).is_err() {
            return vec![];
        }
        user_idx
    } else {
        messages.len()
    };
    let mut start = end;
    while start > 0 && messages[start - 1]["role"] == "tool" {
        start -= 1;
    }
    messages[start..end]
        .iter()
        .filter_map(|m| m["tool_call_id"].as_str())
        .collect()
}

pub fn encode_mcp_result_block(block: &Value) -> Result<Vec<u8>, String> {
    match block["type"].as_str() {
        Some("text") => {
            let text = block["text"]
                .as_str()
                .ok_or("Cursor tool result text must be a string")?;
            Ok(bytes(1, &bytes(1, &string(1, text))))
        }
        Some("image_url") => {
            let url = block["image_url"]
                .as_str()
                .or_else(|| block["image_url"]["url"].as_str())
                .ok_or("Cursor tool image URL missing")?;
            let (meta, b64) = url
                .strip_prefix("data:")
                .and_then(|u| u.split_once(";base64,"))
                .ok_or("Cursor tool images require inline base64 data URLs")?;
            let raw_mime = meta
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let mime = if raw_mime == "image/jpg" {
                "image/jpeg"
            } else {
                raw_mime.as_str()
            };
            if !ALLOWED_TOOL_IMAGE_MIMES.contains(&mime) {
                return Err("unsupported Cursor tool image media type".into());
            }
            let raw = STANDARD
                .decode(b64.trim())
                .map_err(|_| "invalid Cursor tool image base64")?;
            if raw.is_empty() || raw.len() > MAX_FRAME {
                return Err("Cursor tool image size is invalid".into());
            }
            Ok(bytes(
                1,
                &bytes(2, &[bytes(1, &raw), string(2, mime)].concat()),
            ))
        }
        _ => {
            Err("Cursor native continuation only accepts text and inline image tool results".into())
        }
    }
}

pub fn validate_result_content(content: &Value) -> Result<(), String> {
    match content {
        Value::String(_) => Ok(()),
        Value::Array(blocks) => {
            for b in blocks {
                encode_mcp_result_block(b)?;
            }
            Ok(())
        }
        _ => Err("Cursor native continuation requires string or block tool results".into()),
    }
}

impl CursorStream {
    pub fn new_retained(model: &str, id: &str, run: Run) -> Self {
        Self {
            retained: true,
            ..Self::new(model, id, run)
        }
    }
    pub fn parked(&self) -> bool {
        self.parked
    }
    pub fn pending(&self) -> &[PendingCall] {
        &self.pending
    }
    /// Validate the complete batch before constructing upload frames.
    /// The caller still controls execution; only its results are serialized.
    pub fn resume(&mut self, results: &[Value], id: &str) -> Result<Vec<Vec<u8>>, String> {
        if !self.parked || self.ended {
            return Err("Cursor session is not waiting for tool results".into());
        }
        let folded = fold_continuation_results(results)?;
        if folded.len() != self.pending.len() {
            return Err("return exactly one result per Cursor call".into());
        }
        let mut seen = BTreeSet::new();
        let mut frames = Vec::new();
        for result in &folded {
            let call_id = result["tool_call_id"]
                .as_str()
                .ok_or("Cursor result id missing")?;
            if result["role"] != "tool" || !seen.insert(call_id) {
                return Err("invalid or duplicate Cursor tool result".into());
            }
            let call = self
                .pending
                .iter()
                .find(|call| call.id == call_id)
                .ok_or("unknown Cursor tool result")?;
            let content = match &result["content"] {
                Value::String(text) => vec![json!({"type": "text", "text": text})],
                Value::Array(blocks) => blocks.clone(),
                _ => {
                    return Err(
                        "Cursor native continuation requires string or block tool results".into(),
                    )
                }
            };
            let mut encoded = Vec::new();
            for block in &content {
                encoded.extend(encode_mcp_result_block(block)?);
            }
            if result["is_error"] == true {
                encoded.extend(uint(2, 1));
            }
            let elapsed_ms = call.received_at.elapsed().as_millis().min(0x7fff_ffff) as u64;
            // ExecClientMessage.mcpResult -> McpToolResult.success + local_execution_time_ms (39).
            let reply = bytes(
                2,
                &[
                    uint(1, call.request_id),
                    string(15, &call.exec),
                    uint(39, elapsed_ms),
                    bytes(11, &bytes(1, &encoded)),
                ]
                .concat(),
            );
            frames.push(frame(0, &reply));
            frames.push(frame(0, &bytes(5, &bytes(1, &uint(1, call.request_id)))));
        }
        self.chat = ChatStream::new(&self.chat.model, id);
        self.listed = 0;
        self.answered = 0;
        self.pending.clear();
        self.parked = false;
        Ok(frames)
    }
}
