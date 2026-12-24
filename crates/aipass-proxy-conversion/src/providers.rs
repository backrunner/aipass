//! Provider-specific wire normalization. Pure Rust, with no account access or IO.
//! Wire contracts are maintained in this crate, with no external plugin loader.
use serde_json::{json, Value};
pub mod commandcode;
pub mod connect;
pub mod cursor;
pub mod devin;
pub mod factory;
pub mod grok;
pub mod kimi;
pub mod kiro;
pub mod qoder;
pub mod trae;
pub mod zcode;
pub use factory::{factory_request, DROID};

/// Common incremental boundary for provider envelopes normalized to SSE.
/// HTTP status is emitted only after the first useful event, allowing a quota
/// refusal in a successful HTTP response to participate in account failover.
pub trait ProviderStream {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, String>;
    fn finish(&mut self) -> Result<Vec<Vec<u8>>, String>;
    /// Whether generation produced content, even if a later event in the same
    /// network chunk made `push` fail. Such attempts must never be replayed.
    fn has_output(&self) -> bool;
    /// A status only for an explicit upstream refusal or a completed reply
    /// with no content. Malformed/truncated replies leave the submitted
    /// generation's outcome unknown.
    fn failure_status(&self) -> Option<u16> {
        None
    }
}
pub fn failure_status(message: &str) -> u16 {
    let text = message.to_lowercase();
    if [
        "quota",
        "rate_limit",
        "rate limit",
        "too many requests",
        "throttl",
        "resource_exhausted",
        "credit",
        "balance",
        "额度",
        "限流",
        "余额",
    ]
    .iter()
    .any(|word| text.contains(word))
    {
        429
    } else if ["unauthenticated", "expired token", "invalid token"]
        .iter()
        .any(|word| text.contains(word))
    {
        401
    } else if ["permission_denied", "access denied"]
        .iter()
        .any(|word| text.contains(word))
    {
        403
    } else if [
        "invalid_argument",
        "context length",
        "too many tokens",
        "too long",
    ]
    .iter()
    .any(|word| text.contains(word))
    {
        400
    } else {
        502
    }
}
pub mod zed;
/// Validate shapes before provider-specific mutation. Opaque native fields are
/// preserved, while malformed arrays/blocks return an error rather than panic.
pub fn validate_request(body: &Value) -> Result<(), String> {
    if !body.is_object() {
        return Err("subscription request must be an object".into());
    }
    for field in ["metadata", "reasoning", "thinking"] {
        if body
            .get(field)
            .is_some_and(|v| !v.is_null() && !v.is_object())
        {
            return Err(format!("subscription {field} must be an object"));
        }
    }
    for field in ["messages", "tools", "contents"] {
        if let Some(v) = body.get(field) {
            let list = v
                .as_array()
                .ok_or_else(|| format!("subscription {field} must be an array"))?;
            if list.len() > 65536 || list.iter().any(|v| !v.is_object()) {
                return Err(format!("invalid subscription {field}"));
            }
        }
    }
    for turn in body["messages"].as_array().into_iter().flatten() {
        if !matches!(
            turn["role"].as_str(),
            Some("system" | "developer" | "user" | "assistant" | "tool")
        ) {
            return Err("invalid subscription message role".into());
        }
        if let Some(v) = turn.get("content") {
            if !(v.is_null()
                || v.is_string()
                || v.as_array().is_some_and(|a| a.iter().all(Value::is_object)))
            {
                return Err("invalid subscription message content".into());
            }
        }
        if let Some(calls) = turn.get("tool_calls") {
            if !calls
                .as_array()
                .is_some_and(|a| a.iter().all(|v| v.is_object() && v["function"].is_object()))
            {
                return Err("invalid subscription tool calls".into());
            }
        }
    }
    if let Some(system) = body.get("system") {
        if !(system.is_null()
            || system.is_string()
            || system
                .as_array()
                .is_some_and(|a| a.iter().all(Value::is_object)))
        {
            return Err("invalid subscription system prompt".into());
        }
    }
    Ok(())
}
const WORKBUDDY_FILE_TEXT_MAX: usize = 64 * 1024;

fn decode_workbuddy_file_part(part: &Value) -> Value {
    let kind = part["type"].as_str().unwrap_or("");
    if kind == "document" {
        let title = part["title"].as_str().unwrap_or("document").trim();
        let label = if title.is_empty() { "document" } else { title };
        let body = match part["source"]["type"].as_str() {
            Some("text") => part["source"]["data"].as_str().map(str::to_owned),
            Some("content") => Some(
                part["source"]["content"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        part["source"]["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|p| p["type"] == "text")
                            .filter_map(|p| p["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    }),
            ),
            _ => None,
        };
        return match body.filter(|s| !s.contains('\0')) {
            Some(text) => json!({"type":"text","text":format_workbuddy_file_text(label, &text)}),
            None => {
                json!({"type":"text","text":format!("[file: {label} omitted: binary or unsupported document]")})
            }
        };
    }
    let container = if kind == "file" && part["file"].is_object() {
        &part["file"]
    } else {
        part
    };
    let name = container["filename"]
        .as_str()
        .or(part["filename"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("attachment");
    let raw_data = container["file_data"]
        .as_str()
        .or(part["file_data"].as_str())
        .unwrap_or("");
    if raw_data.is_empty() {
        return json!({"type":"text","text":format!("[file: {name} omitted: external file reference]")});
    }
    let (mime, b64) = if let Some(rest) = raw_data.strip_prefix("data:") {
        match rest.split_once(";base64,") {
            Some((m, data)) => (m.to_ascii_lowercase(), data),
            None => {
                return json!({"type":"text","text":format!("[file: {name} omitted: unsupported data URI]")})
            }
        }
    } else {
        (String::new(), raw_data)
    };
    if is_binary_workbuddy_mime(&mime, name) {
        return json!({"type":"text","text":format!("[file: {name} omitted: binary attachment]")});
    }
    use base64::{engine::general_purpose::STANDARD, Engine};
    let Ok(bytes) = STANDARD.decode(b64.trim()) else {
        return json!({"type":"text","text":format!("[file: {name} omitted: invalid base64]")});
    };
    if bytes.contains(&0) {
        return json!({"type":"text","text":format!("[file: {name} omitted: binary attachment]")});
    }
    match std::str::from_utf8(&bytes) {
        Ok(text) => json!({"type":"text","text":format_workbuddy_file_text(name, text)}),
        Err(_) => {
            json!({"type":"text","text":format!("[file: {name} omitted: binary attachment]")})
        }
    }
}

fn is_binary_workbuddy_mime(mime: &str, filename: &str) -> bool {
    let lower_name = filename.to_ascii_lowercase();
    mime.starts_with("application/pdf")
        || mime.starts_with("application/zip")
        || mime.starts_with("application/octet-stream")
        || mime.contains("officedocument")
        || mime.starts_with("audio/")
        || mime.starts_with("video/")
        || [
            ".pdf", ".docx", ".xlsx", ".pptx", ".zip", ".tar", ".gz", ".png", ".jpg", ".jpeg",
            ".webp",
        ]
        .iter()
        .any(|ext| lower_name.ends_with(ext))
}

fn format_workbuddy_file_text(name: &str, text: &str) -> String {
    if text.len() <= WORKBUDDY_FILE_TEXT_MAX {
        format!("[file: {name}]\n{text}")
    } else {
        let mut cut = WORKBUDDY_FILE_TEXT_MAX;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        format!(
            "[file: {name}]\n{}\n...[truncated {} bytes]",
            &text[..cut],
            text.len() - cut
        )
    }
}

pub fn workbuddy_request(body: &mut Value) -> Result<(), String> {
    let messages = body["messages"]
        .as_array_mut()
        .ok_or("WorkBuddy messages must be an array")?;
    for message in messages.iter_mut() {
        let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut normalized = Vec::with_capacity(parts.len());
        let mut saw_audio = false;
        for part in parts.drain(..) {
            let Some(kind) = part.get("type").and_then(Value::as_str) else {
                return Err("WorkBuddy content part is missing type".into());
            };
            match kind {
                "text" | "image_url" => normalized.push(part),
                "file" | "input_file" | "document" => {
                    normalized.push(decode_workbuddy_file_part(&part));
                }
                "input_audio" => {
                    saw_audio = true;
                }
                other => return Err(format!("unsupported WorkBuddy content part: {other}")),
            }
        }
        if normalized.is_empty() && saw_audio {
            normalized.push(json!({"type":"text","text":"[audio attachment omitted]"}));
        }
        *parts = normalized;
    }
    if !messages.is_empty() && messages[0]["role"] != "system" {
        messages.insert(
            0,
            json!({"role":"system","content":"You are a helpful assistant."}),
        );
    }
    body["stream"] = json!(true);
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decoded_content_is_remembered_when_later_events_in_the_same_chunk_fail() {
        use connect::{frame, string};
        let qoder_line = |v: Value| {
            format!(
                "data: {}\n\n",
                json!({"statusCodeValue":200,"body":v.to_string()})
            )
        };
        let cases: Vec<(Box<dyn ProviderStream>, Vec<u8>)> = vec![
            (Box::new(devin::DevinStream::new("m", "id")), [
                frame(0, &string(3, "content")),
                frame(2, br#"{"error":{"code":"resource_exhausted"}}"#)
            ].concat()),
            (Box::new(commandcode::GoStream::new("m", "id")), b"{\"type\":\"text-delta\",\"text\":\"content\"}\n{\"type\":\"error\",\"error\":\"quota\"}\n".to_vec()),
            (Box::new(qoder::QoderStream::new("m", "id")), (qoder_line(json!({"choices":[{"delta":{"content":"content"}}]})) + "data: {\"statusCodeValue\":429}\n\n").into_bytes()),
            (Box::new(zed::ZedStream::new("anthropic", true)), b"{\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"content\"}}}\n{\"status\":{\"failed\":{\"code\":\"upstream_http_429\"}}}\n".to_vec()),
        ];
        for (mut decoder, body) in cases {
            assert!(!decoder.has_output());
            assert!(decoder.push(&body).is_err());
            assert!(
                decoder.has_output(),
                "decoded generation must prevent replay"
            );
            assert_eq!(decoder.failure_status(), Some(429));
        }
    }
    #[test]
    fn malformed_request_shapes_fail_before_provider_mutation() {
        for body in [
            json!([]),
            json!({"messages":[1]}),
            json!({"messages":[{"role":"user","content":["bad"]}]}),
            json!({"metadata":"bad"}),
            json!({"tools":[false]}),
        ] {
            assert!(validate_request(&body).is_err());
        }
        validate_request(&json!({"messages":[{"role":"assistant","content":null,"tool_calls":[{"function":{"name":"calc","arguments":"{}"}}]}]})).unwrap();
    }
    #[test]
    fn factory_preserves_user_prompt_tools_and_large_integers() {
        let mut v = json!({"system":[{"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."},{"type":"text","text":"Keep my rules."}],"messages":[{"role":"user","content":[{"type":"text","text":"<system-reminder>\nYou are powered by the model Foo.\n</system-reminder>\nIs this true?"}]}],"tools":[{"name":"calc","input_schema":{"const":9007199254740993u64}}]});
        let before = v.clone();
        factory_request("anthropic", &mut v).unwrap();
        assert_eq!(v["system"][0]["text"], DROID);
        assert_eq!(v["system"][1], before["system"][1]);
        assert_eq!(v["messages"], before["messages"]);
        assert_eq!(v["tools"], before["tools"]);
        let normalized = v.clone();
        factory_request("anthropic", &mut v).unwrap();
        assert_eq!(v, normalized);
    }
    #[test]
    fn factory_billing_header_removal_keeps_instructions_in_the_same_block() {
        for system in [
            json!("x-anthropic-billing-header: cc_version=2.1; cc_entrypoint=cli\nFollow the project instructions.\nKeep this second line."),
            json!([{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1; cc_entrypoint=cli\nFollow the project instructions.\nKeep this second line.","cache_control":{"type":"ephemeral"}}]),
        ] {
            let mut body=json!({"system":system,"messages":[{"role":"user","content":"hi"}]});
            factory_request("anthropic",&mut body).unwrap();
            assert_eq!(body["system"][1]["text"],"Follow the project instructions.\nKeep this second line.");
            assert!(!body["system"].to_string().contains("billing-header"));
            if system.is_array() { assert_eq!(body["system"][1]["cache_control"],system[0]["cache_control"]); }
        }
    }
    #[test]
    fn workbuddy_forces_wire_stream_without_replacing_instructions() {
        let mut v = json!({"messages":[{"role":"system","content":"My rules"}],"stream":false});
        workbuddy_request(&mut v).unwrap();
        assert_eq!(v["messages"][0]["content"], "My rules");
        assert_eq!(v["stream"], true);
    }
    #[test]
    fn workbuddy_converts_or_strips_unsupported_attachment_content_parts() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let md = STANDARD.encode("# Title\nhello");
        let pdf = STANDARD.encode(b"%PDF-1.4\0binary");
        let mut v = json!({
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "Review:"},
                        {"type": "file", "file": {"filename": "notes.md", "file_data": format!("data:text/markdown;base64,{md}")}},
                        {"type": "input_file", "filename": "report.pdf", "file_data": format!("data:application/pdf;base64,{pdf}")},
                        {"type": "document", "title": "spec.txt", "source": {"type": "text", "data": "spec body"}},
                        {"type": "input_audio", "input_audio": {"data": "AAAA", "format": "wav"}}
                    ]
                }
            ]
        });
        workbuddy_request(&mut v).unwrap();
        let parts = v["messages"][1]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 4);
        assert!(parts.iter().all(|p| p["type"] == "text"));
        assert_eq!(parts[1]["text"], "[file: notes.md]\n# Title\nhello");
        assert!(parts[2]["text"]
            .as_str()
            .unwrap()
            .contains("report.pdf omitted"));
        assert_eq!(parts[3]["text"], "[file: spec.txt]\nspec body");

        let mut unknown = json!({"messages":[{"role":"user","content":[{"type":"video_url"}]}]});
        assert!(workbuddy_request(&mut unknown).is_err());
    }
}
