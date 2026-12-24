//! Non-streaming response conversion between Anthropic Messages (AM) and
//! the OpenAI wire formats (CC = Chat Completions, RS = Responses).

use serde_json::{json, Map, Value};

use crate::{invalid, number, parse_tool_arguments, unsupported, ConversionError, ProxyProtocol};

use ProxyProtocol::{AnthropicMessages as AM, OpenAiChatCompletions as CC, OpenAiResponses as RS};

pub(crate) fn convert(
    from: ProxyProtocol,
    to: ProxyProtocol,
    payload: Value,
) -> Result<Value, ConversionError> {
    let source = object(&payload, from)?;
    match from {
        AM if !source.get("content").is_some_and(Value::is_array) => {
            return Err(invalid(AM, "response has no content array"))
        }
        CC if !payload
            .pointer("/choices/0/message")
            .is_some_and(Value::is_object) =>
        {
            return Err(invalid(CC, "response has no assistant message"))
        }
        _ => {}
    }
    if from == AM {
        for block in payload["content"].as_array().unwrap() {
            validate_am_block(block, to)?;
        }
    }
    if from == CC {
        let message = &payload["choices"][0]["message"];
        if ![
            "content",
            "refusal",
            "reasoning",
            "reasoning_content",
            "tool_calls",
            "function_call",
        ]
        .iter()
        .any(|k| message.get(*k).is_some())
        {
            return Err(invalid(CC, "assistant message has no content or calls"));
        }
        validate_chat_content(message, to)?;
    }
    match (from, to) {
        (AM, CC) => am_to_cc(payload),
        (AM, RS) => am_to_rs(payload),
        (CC, AM) => cc_to_am(payload),
        (RS, AM) => rs_to_am(payload),
        (CC, RS) | (RS, CC) => crate::openai::response(from, payload),
        _ => Err(ConversionError::Unsupported(from, to)),
    }
}

// Provider-owned opaque thinking is deliberately not transplanted. Unknown
// executable/output blocks must not disappear into a fabricated text success.
pub(crate) fn validate_am_block(block: &Value, to: ProxyProtocol) -> Result<(), ConversionError> {
    match block["type"].as_str() {
        Some("text" | "tool_use" | "thinking" | "redacted_thinking") => Ok(()),
        Some(kind) => Err(unsupported(AM, to, format!("output block {kind}"))),
        None => Err(invalid(AM, "output block has no type")),
    }
}
pub(crate) fn validate_chat_content(
    message: &Value,
    to: ProxyProtocol,
) -> Result<(), ConversionError> {
    if message.get("function_call").is_some_and(|v| !v.is_null()) {
        return Err(unsupported(CC, to, "legacy function_call output"));
    }
    if message.get("audio").is_some_and(|v| !v.is_null()) {
        return Err(unsupported(CC, to, "audio output"));
    }
    if message
        .get("content")
        .is_some_and(|v| !(v.is_null() || v.is_string() || v.is_array()))
    {
        return Err(invalid(CC, "assistant content must be text or an array"));
    }
    if let Some(parts) = message["content"].as_array() {
        for part in parts {
            if part["type"] == "text" && !part["text"].is_string() {
                return Err(invalid(CC, "text part must contain text"));
            }
            if !matches!(part["type"].as_str(), Some("text" | "thinking")) {
                return Err(unsupported(CC, to, "output content part"));
            }
        }
    }
    Ok(())
}

fn object(
    payload: &Value,
    protocol: ProxyProtocol,
) -> Result<&Map<String, Value>, ConversionError> {
    payload
        .as_object()
        .ok_or_else(|| invalid(protocol, "response must be a JSON object"))
}

fn json_string(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn block_type(block: &Value) -> &str {
    block.get("type").and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Rewrite a wire id prefix (`msg_`/`chatcmpl-`/`resp_`); unprefixed ids
/// gain the target prefix.
pub(crate) fn swap_id_prefix(id: &str, from_prefix: &str, to_prefix: &str) -> String {
    match id.strip_prefix(from_prefix) {
        Some(rest) => format!("{to_prefix}{rest}"),
        None => format!("{to_prefix}{id}"),
    }
}

/// AM stop_reason -> CC finish_reason.
pub(crate) fn am_stop_to_cc_finish(stop_reason: Option<&str>) -> &'static str {
    match stop_reason {
        Some("max_tokens" | "model_context_window_exceeded") => "length",
        Some("tool_use") => "tool_calls",
        Some("refusal") => "content_filter",
        _ => "stop",
    }
}

/// CC finish_reason -> AM stop_reason.
pub(crate) fn cc_finish_to_am_stop(finish_reason: Option<&str>, has_tools: bool) -> &'static str {
    match finish_reason {
        Some("length") => "max_tokens",
        Some("content_filter" | "content-filter") => "refusal",
        _ if has_tools => "tool_use",
        _ => "end_turn",
    }
}

pub(crate) fn am_incomplete_reason(stop_reason: Option<&str>) -> Option<&'static str> {
    match stop_reason {
        Some("max_tokens" | "model_context_window_exceeded") => Some("max_output_tokens"),
        Some("refusal") => Some("content_filter"),
        _ => None,
    }
}

/// Split AM content blocks into plain text and CC/RS-style tool calls.
fn am_content_parts(content: Option<&Value>) -> (String, Vec<Value>) {
    let mut texts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    if let Some(Value::Array(blocks)) = content {
        for block in blocks {
            match block_type(block) {
                "text" => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        texts.push(text.to_string());
                    }
                }
                "tool_use" => tool_calls.push(block.clone()),
                _ => {}
            }
        }
    }
    (texts.join("\n"), tool_calls)
}

/// AM usage counts cached tokens separately from `input_tokens`; OpenAI
/// usage folds them into the input total with detail breakdowns. The output
/// key differs per wire format (`completion_tokens` for CC).
pub(crate) fn am_usage_to_openai(
    usage: Option<&Value>,
    input_key: &str,
    output_key: &str,
    details_key: &str,
) -> Value {
    let usage = usage.cloned().unwrap_or(Value::Null);
    let input = number(usage.get("input_tokens"));
    let output = number(usage.get("output_tokens"));
    let cache_read = number(usage.get("cache_read_input_tokens"));
    let cache_creation = number(usage.get("cache_creation_input_tokens"));
    let total_input = input
        .saturating_add(cache_read)
        .saturating_add(cache_creation);
    let mut result = json!({
        input_key: total_input,
        output_key: output,
        "total_tokens": total_input.saturating_add(output),
        details_key: {"cached_tokens": cache_read, "cache_creation_tokens": cache_creation},
    });
    if let Some(thinking) = usage
        .pointer("/output_tokens_details/thinking_tokens")
        .and_then(Value::as_u64)
    {
        let key = if output_key == "completion_tokens" {
            "completion_tokens_details"
        } else {
            "output_tokens_details"
        };
        result[key] = json!({"reasoning_tokens": thinking});
    }
    if let Some(hour) = usage
        .pointer("/cache_creation/ephemeral_1h_input_tokens")
        .and_then(Value::as_u64)
    {
        result[details_key]["cache_creation_1h_tokens"] = json!(hour.min(cache_creation));
    }
    result
}

pub(crate) fn openai_usage_to_am(
    usage: Option<&Value>,
    input_key: &str,
    details_key: &str,
) -> Value {
    let usage = usage.cloned().unwrap_or(Value::Null);
    let total_input = number(usage.get(input_key));
    let cache_read = number(usage.pointer(&format!("/{details_key}/cached_tokens")));
    let cache_creation = number(usage.pointer(&format!("/{details_key}/cache_creation_tokens")));
    let mut result = json!({
        "input_tokens": total_input.saturating_sub(cache_read).saturating_sub(cache_creation),
        "output_tokens": number(usage.get("output_tokens")).max(number(usage.get("completion_tokens"))),
        "cache_read_input_tokens": cache_read,
        "cache_creation_input_tokens": cache_creation,
    });
    let output_details = if input_key == "prompt_tokens" {
        "completion_tokens_details"
    } else {
        "output_tokens_details"
    };
    if let Some(reasoning) = usage[output_details]["reasoning_tokens"].as_u64() {
        result["output_tokens_details"] = json!({"thinking_tokens": reasoning});
    }
    if let Some(hour) = usage
        .pointer(&format!("/{details_key}/cache_creation_1h_tokens"))
        .and_then(Value::as_u64)
    {
        let hour = hour.min(cache_creation);
        result["cache_creation"] = json!({"ephemeral_1h_input_tokens":hour,"ephemeral_5m_input_tokens":cache_creation-hour});
    }
    result
}

// --- AM -> CC -------------------------------------------------------------

fn am_to_cc(payload: Value) -> Result<Value, ConversionError> {
    let src = object(&payload, AM)?;
    let (text, tool_uses) = am_content_parts(src.get("content"));
    let mut used_ids = std::collections::HashSet::new();
    let tool_calls: Vec<Value> = tool_uses
        .iter()
        .enumerate()
        .map(|(index, block)| {
            let id = crate::claim_unique_tool_id(
                &mut used_ids,
                block.get("id").and_then(Value::as_str),
                "call_conv_",
                index,
            );
            json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": block.get("name").cloned().unwrap_or(Value::Null),
                    "arguments": json_string(block.get("input").unwrap_or(&Value::Null)),
                }
            })
        })
        .collect();

    let mut message = Map::new();
    message.insert("role".into(), json!("assistant"));
    let reasoning = crate::reasoning::anthropic_reasoning(src.get("content"));
    if !reasoning.is_empty() {
        message.insert("reasoning_content".into(), json!(reasoning));
    }
    message.insert(
        "content".into(),
        if text.is_empty() && !tool_calls.is_empty() {
            Value::Null
        } else {
            json!(text)
        },
    );
    if !tool_calls.is_empty() {
        message.insert("tool_calls".into(), Value::Array(tool_calls));
    }

    let id = src.get("id").and_then(Value::as_str).unwrap_or("msg_conv");
    Ok(json!({
        "id": swap_id_prefix(id, "msg_", "chatcmpl_"),
        "object": "chat.completion",
        "created": unix_now(),
        "model": src.get("model").cloned().unwrap_or(Value::Null),
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": am_stop_to_cc_finish(src.get("stop_reason").and_then(Value::as_str)),
        }],
        "usage": am_usage_to_openai(src.get("usage"), "prompt_tokens", "completion_tokens", "prompt_tokens_details"),
    }))
}

// --- AM -> RS -------------------------------------------------------------

fn am_to_rs(payload: Value) -> Result<Value, ConversionError> {
    let src = object(&payload, AM)?;
    let (text, tool_uses) = am_content_parts(src.get("content"));
    let mut output: Vec<Value> = Vec::new();
    let reasoning = crate::reasoning::anthropic_reasoning(src.get("content"));
    if !reasoning.is_empty() {
        output
            .push(json!({"type":"reasoning","summary":[{"type":"summary_text","text":reasoning}]}));
    }
    if !text.is_empty() {
        output.push(json!({
            "type": "message",
            "id": src.get("id").cloned().unwrap_or_else(|| json!("msg_conv")),
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": text}],
        }));
    }
    let mut used_ids = std::collections::HashSet::new();
    for (index, block) in tool_uses.iter().enumerate() {
        let call_id = crate::claim_unique_tool_id(
            &mut used_ids,
            block.get("id").and_then(Value::as_str),
            "call_conv_",
            index,
        );
        output.push(json!({
            "type": "function_call",
            "id": swap_id_prefix(&call_id, "toolu_", "fc_"),
            "call_id": call_id,
            "name": block.get("name").cloned().unwrap_or(Value::Null),
            "arguments": json_string(block.get("input").unwrap_or(&Value::Null)),
        }));
    }

    let incomplete = am_incomplete_reason(src.get("stop_reason").and_then(Value::as_str));
    let id = src.get("id").and_then(Value::as_str).unwrap_or("msg_conv");
    let mut response = Map::new();
    response.insert("id".into(), json!(swap_id_prefix(id, "msg_", "resp_")));
    response.insert("object".into(), json!("response"));
    response.insert("created_at".into(), json!(unix_now()));
    response.insert(
        "status".into(),
        json!(if incomplete.is_some() {
            "incomplete"
        } else {
            "completed"
        }),
    );
    if let Some(reason) = incomplete {
        response.insert("incomplete_details".into(), json!({"reason": reason}));
    }
    response.insert(
        "model".into(),
        src.get("model").cloned().unwrap_or(Value::Null),
    );
    response.insert("output".into(), Value::Array(output));
    response.insert(
        "usage".into(),
        am_usage_to_openai(
            src.get("usage"),
            "input_tokens",
            "output_tokens",
            "input_tokens_details",
        ),
    );
    Ok(Value::Object(response))
}

// --- CC -> AM -------------------------------------------------------------

fn cc_to_am(payload: Value) -> Result<Value, ConversionError> {
    let src = object(&payload, CC)?;
    let choice = src
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| invalid(CC, "response has no choices"))?;
    let message = choice.get("message").cloned().unwrap_or(Value::Null);

    let mut content: Vec<Value> = Vec::new();
    let refusal = message["refusal"].as_str().filter(|s| !s.is_empty());
    if let Some(text) = refusal {
        content.push(json!({"type":"text","text":text}));
    }
    let reasoning = crate::reasoning::chat_reasoning(&message);
    if !reasoning.is_empty() {
        content.push(json!({"type":"thinking","thinking":reasoning}));
    }
    match message.get("content") {
        Some(Value::String(text)) if !text.is_empty() => {
            content.push(json!({"type": "text", "text": text}));
        }
        Some(Value::Array(parts)) => {
            for part in parts {
                if part.get("type").and_then(Value::as_str) == Some("text") {
                    content.push(json!({"type": "text", "text": part.get("text").cloned().unwrap_or(Value::Null)}));
                }
            }
        }
        _ => {}
    }
    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
        let mut used_ids = std::collections::HashSet::new();
        for (index, call) in tool_calls.iter().enumerate() {
            let (name, input) = if call["type"] == "custom" {
                (
                    call["custom"]["name"].clone(),
                    json!({"input":call["custom"]["input"]}),
                )
            } else {
                (
                    call["function"]["name"].clone(),
                    parse_tool_arguments(call.pointer("/function/arguments"), CC)?,
                )
            };
            let id = crate::claim_unique_tool_id(
                &mut used_ids,
                call.get("id").and_then(Value::as_str),
                "toolu_conv_",
                index,
            );
            content.push(json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": input,
            }));
        }
    }

    let id = src
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("chatcmpl_conv");
    let has_tools = content.iter().any(|block| block["type"] == "tool_use");
    let finish = choice.get("finish_reason").and_then(Value::as_str);
    let stop = if refusal.is_some() && finish == Some("stop") {
        "refusal"
    } else {
        cc_finish_to_am_stop(finish, has_tools)
    };
    Ok(json!({
        "id": swap_id_prefix(id, "chatcmpl_", "msg_"),
        "type": "message",
        "role": "assistant",
        "model": src.get("model").cloned().unwrap_or(Value::Null),
        "content": content,
        "stop_reason": stop,
        "stop_sequence": Value::Null,
        "usage": openai_usage_to_am(src.get("usage"), "prompt_tokens", "prompt_tokens_details"),
    }))
}

// --- RS -> AM -------------------------------------------------------------

fn rs_to_am(payload: Value) -> Result<Value, ConversionError> {
    let src = object(&payload, RS)?;
    // A failed/cancelled upstream response must not masquerade as a normal
    // end_turn; surface it so the proxy can fail the attempt.
    if matches!(
        src.get("status").and_then(Value::as_str),
        Some("failed" | "cancelled")
    ) {
        let detail = src
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("upstream response did not complete");
        return Err(invalid(RS, format!("response {detail}")));
    }
    let output = src
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid(RS, "response has no output array"))?;

    let mut content: Vec<Value> = Vec::new();
    let mut saw_tool = false;
    let mut saw_refusal = false;
    let mut used_ids = std::collections::HashSet::new();
    for (index, item) in output.iter().enumerate() {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                let text = crate::reasoning::responses_reasoning(item);
                if !text.is_empty() {
                    content.push(json!({"type":"thinking","thinking":text}));
                }
            }
            Some("message") => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for part in parts {
                        if !matches!(part["type"].as_str(), Some("output_text" | "refusal")) {
                            return Err(unsupported(RS, AM, "output content part"));
                        }
                        if part.get("type").and_then(Value::as_str) == Some("output_text") {
                            content.push(json!({"type": "text", "text": part.get("text").cloned().unwrap_or(Value::Null)}));
                        }
                        if let Some(text) = part
                            .get("refusal")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            saw_refusal = true;
                            content.push(json!({"type":"text","text":text}));
                        }
                    }
                }
            }
            Some("function_call") => {
                saw_tool = true;
                let id = crate::claim_unique_tool_id(
                    &mut used_ids,
                    item.get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str),
                    "toolu_conv_",
                    index,
                );
                content.push(json!({
                    "type": "tool_use",
                    "id": id,
                    "name": item.get("name").cloned().unwrap_or(Value::Null),
                    "input": parse_tool_arguments(item.get("arguments"), RS)?,
                }));
            }
            _ => return Err(unsupported(RS, AM, "output item")),
        }
    }

    let incomplete = src.get("status").and_then(Value::as_str) == Some("incomplete");
    let stop_reason = if incomplete
        && matches!(
            payload
                .pointer("/incomplete_details/reason")
                .and_then(Value::as_str),
            Some("content_filter" | "content-filter")
        ) {
        "refusal"
    } else if incomplete {
        "max_tokens"
    } else if saw_tool {
        "tool_use"
    } else if saw_refusal {
        "refusal"
    } else {
        "end_turn"
    };
    let id = src.get("id").and_then(Value::as_str).unwrap_or("resp_conv");
    Ok(json!({
        "id": swap_id_prefix(id, "resp_", "msg_"),
        "type": "message",
        "role": "assistant",
        "model": src.get("model").cloned().unwrap_or(Value::Null),
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": Value::Null,
        "usage": openai_usage_to_am(src.get("usage"), "input_tokens", "input_tokens_details"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn am_to_cc_text_and_usage() {
        let out = am_to_cc(json!({
            "id": "msg_123", "type": "message", "role": "assistant", "model": "claude-sonnet-4-5",
            "content": [{"type": "text", "text": "Hello!"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 3, "cache_creation_input_tokens": 2}
        }))
        .unwrap();
        assert_eq!(out["id"], "chatcmpl_123");
        assert_eq!(out["object"], "chat.completion");
        assert_eq!(out["choices"][0]["message"]["role"], "assistant");
        assert_eq!(out["choices"][0]["message"]["content"], "Hello!");
        assert_eq!(out["choices"][0]["finish_reason"], "stop");
        assert_eq!(out["usage"]["prompt_tokens"], 15);
        assert_eq!(out["usage"]["completion_tokens"], 5);
        assert_eq!(out["usage"]["total_tokens"], 20);
        assert_eq!(out["usage"]["prompt_tokens_details"]["cached_tokens"], 3);
    }

    #[test]
    fn am_to_cc_tool_use_maps_to_tool_calls() {
        let out = am_to_cc(json!({
            "id": "msg_1", "model": "m",
            "content": [
                {"type": "text", "text": "Checking."},
                {"type": "tool_use", "id": "toolu_1", "name": "f", "input": {"a": 1}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 1, "output_tokens": 2}
        }))
        .unwrap();
        let message = &out["choices"][0]["message"];
        assert_eq!(message["content"], "Checking.");
        assert_eq!(
            message["tool_calls"][0],
            json!({"id": "toolu_1", "type": "function", "function": {"name": "f", "arguments": "{\"a\":1}"}})
        );
        assert_eq!(out["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn am_stop_reasons_map_to_finish_reasons() {
        for (stop, finish) in [
            ("end_turn", "stop"),
            ("stop_sequence", "stop"),
            ("max_tokens", "length"),
            ("tool_use", "tool_calls"),
        ] {
            let out = am_to_cc(json!({
                "id": "msg_1", "model": "m", "content": [{"type": "text", "text": "x"}],
                "stop_reason": stop, "usage": {"input_tokens": 0, "output_tokens": 0}
            }))
            .unwrap();
            assert_eq!(out["choices"][0]["finish_reason"], finish, "{stop}");
        }
    }

    #[test]
    fn cc_to_am_text_tool_calls_and_usage() {
        let out = cc_to_am(json!({
            "id": "chatcmpl_9", "object": "chat.completion", "model": "gpt-5",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "f", "arguments": "{\"a\":1}"}}
                ]},
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 20, "completion_tokens": 7, "total_tokens": 27, "prompt_tokens_details": {"cached_tokens": 5}}
        }))
        .unwrap();
        assert_eq!(out["id"], "msg_9");
        assert_eq!(out["type"], "message");
        assert_eq!(out["role"], "assistant");
        assert_eq!(
            out["content"][0],
            json!({"type": "tool_use", "id": "call_1", "name": "f", "input": {"a": 1}})
        );
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(out["usage"]["input_tokens"], 15);
        assert_eq!(out["usage"]["output_tokens"], 7);
        assert_eq!(out["usage"]["cache_read_input_tokens"], 5);
    }

    #[test]
    fn cc_finish_reasons_map_to_stop_reasons() {
        for (finish, stop) in [
            ("stop", "end_turn"),
            ("length", "max_tokens"),
            ("tool_calls", "tool_use"),
            ("content_filter", "refusal"),
        ] {
            let out = cc_to_am(json!({
                "id": "chatcmpl_1", "model": "m",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "x", "tool_calls": if finish == "tool_calls" {json!([{"id":"call_fixture","type":"function","function":{"name":"lookup","arguments":"{}"}}])}else{Value::Null}}, "finish_reason": finish}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1}
            }))
            .unwrap();
            assert_eq!(out["stop_reason"], stop, "{finish}");
        }
    }

    #[test]
    fn am_to_rs_output_and_incomplete_status() {
        let out = am_to_rs(json!({
            "id": "msg_1", "model": "claude-sonnet-4-5",
            "content": [
                {"type": "text", "text": "Partial."},
                {"type": "tool_use", "id": "toolu_1", "name": "f", "input": {"a": 1}}
            ],
            "stop_reason": "max_tokens",
            "usage": {"input_tokens": 4, "output_tokens": 6}
        }))
        .unwrap();
        assert_eq!(out["id"], "resp_1");
        assert_eq!(out["status"], "incomplete");
        assert_eq!(out["incomplete_details"]["reason"], "max_output_tokens");
        assert_eq!(out["output"][0]["type"], "message");
        assert_eq!(
            out["output"][0]["content"][0],
            json!({"type": "output_text", "text": "Partial."})
        );
        assert_eq!(
            out["output"][1],
            json!({"type": "function_call", "id": "fc_1", "call_id": "toolu_1", "name": "f", "arguments": "{\"a\":1}"})
        );
        assert_eq!(out["usage"]["input_tokens"], 4);
        assert_eq!(out["usage"]["output_tokens"], 6);
    }

    #[test]
    fn rs_to_am_output_items_and_usage() {
        let out = rs_to_am(json!({
            "id": "resp_1", "status": "completed", "model": "gpt-5",
            "output": [
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Done."}]},
                {"type": "function_call", "call_id": "call_1", "name": "f", "arguments": "{\"a\":1}"},
                {"type": "reasoning", "summary": []}
            ],
            "usage": {"input_tokens": 12, "output_tokens": 3, "input_tokens_details": {"cached_tokens": 2}}
        }))
        .unwrap();
        assert_eq!(out["id"], "msg_1");
        assert_eq!(out["content"][0], json!({"type": "text", "text": "Done."}));
        assert_eq!(
            out["content"][1],
            json!({"type": "tool_use", "id": "call_1", "name": "f", "input": {"a": 1}})
        );
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(out["usage"]["input_tokens"], 10);
        assert_eq!(out["usage"]["cache_read_input_tokens"], 2);
    }

    #[test]
    fn missing_tool_call_ids_are_synthesized() {
        // OpenAI-compatible upstreams may omit tool_call ids; the converted
        // items must still carry usable ids for tool_result round-trips.
        let out = cc_to_am(json!({
            "id": "chatcmpl_1", "model": "m",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": null, "tool_calls": [
                {"type": "function", "function": {"name": "f", "arguments": "{}"}},
                {"id": "call_kept", "type": "function", "function": {"name": "g", "arguments": "{}"}}
            ]}, "finish_reason": "tool_calls"}]
        }))
        .unwrap();
        assert_eq!(out["content"][0]["id"], "toolu_conv_0");
        assert_eq!(out["content"][1]["id"], "call_kept");

        let out = rs_to_am(json!({
            "id": "resp_1", "status": "completed", "model": "m",
            "output": [
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "x"}]},
                {"type": "function_call", "name": "f", "arguments": "{}"}
            ]
        }))
        .unwrap();
        assert_eq!(out["content"][1]["id"], "toolu_conv_1");

        let out = am_to_cc(json!({
            "id": "msg_1", "model": "m",
            "content": [{"type": "tool_use", "name": "f", "input": {}}],
            "stop_reason": "tool_use", "usage": {"input_tokens": 0, "output_tokens": 0}
        }))
        .unwrap();
        assert_eq!(
            out["choices"][0]["message"]["tool_calls"][0]["id"],
            "call_conv_0"
        );

        let out = am_to_rs(json!({
            "id": "msg_1", "model": "m",
            "content": [{"type": "tool_use", "name": "f", "input": {}}],
            "stop_reason": "tool_use", "usage": {"input_tokens": 0, "output_tokens": 0}
        }))
        .unwrap();
        assert_eq!(out["output"][0]["call_id"], "call_conv_0");
        assert_eq!(out["output"][0]["id"], "fc_call_conv_0");
    }

    #[test]
    fn object_arguments_and_failed_status_are_handled() {
        // Some upstreams return arguments as an object, not a JSON string.
        let out = cc_to_am(json!({
            "id": "chatcmpl_1", "model": "m",
            "choices": [{"index": 0, "message": {"role": "assistant", "tool_calls": [
                {"id": "c", "type": "function", "function": {"name": "f", "arguments": {"a": 1}}}
            ]}, "finish_reason": "tool_calls"}]
        }))
        .unwrap();
        assert_eq!(out["content"][0]["input"], json!({"a": 1}));

        let out = rs_to_am(json!({
            "id": "resp_1", "status": "completed", "model": "m",
            "output": [{"type": "function_call", "call_id": "c", "name": "f", "arguments": {"a": 1}}]
        }))
        .unwrap();
        assert_eq!(out["content"][0]["input"], json!({"a": 1}));

        // Failed/cancelled upstream responses must not look like end_turn.
        for status in ["failed", "cancelled"] {
            assert!(
                rs_to_am(json!({"id": "r", "status": status, "output": []})).is_err(),
                "{status} must surface as a conversion error"
            );
        }
    }

    #[test]
    fn rs_incomplete_maps_to_max_tokens() {
        let out = rs_to_am(json!({
            "id": "resp_1", "status": "incomplete", "model": "gpt-5",
            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "..."}]}],
            "usage": {"input_tokens": 1, "output_tokens": 100}
        }))
        .unwrap();
        assert_eq!(out["stop_reason"], "max_tokens");
    }

    #[test]
    fn am_response_round_trips_through_cc() {
        let response = json!({
            "id": "msg_1", "model": "claude-sonnet-4-5",
            "content": [
                {"type": "text", "text": "Hi"},
                {"type": "tool_use", "id": "toolu_1", "name": "f", "input": {"a": 1}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 3, "cache_creation_input_tokens": 2}
        });
        let back = cc_to_am(am_to_cc(response.clone()).unwrap()).unwrap();
        assert_eq!(back["content"][0], json!({"type": "text", "text": "Hi"}));
        assert_eq!(
            back["content"][1],
            json!({"type": "tool_use", "id": "toolu_1", "name": "f", "input": {"a": 1}})
        );
        assert_eq!(back["stop_reason"], "tool_use");
        assert_eq!(back["usage"], response["usage"]);
    }

    #[test]
    fn malformed_responses_are_invalid_payload() {
        assert!(matches!(
            am_to_cc(json!([])),
            Err(ConversionError::InvalidPayload { .. })
        ));
        assert!(matches!(
            cc_to_am(json!({"id": "x"})),
            Err(ConversionError::InvalidPayload { .. })
        ));
        assert!(matches!(
            rs_to_am(json!({"id": "x"})),
            Err(ConversionError::InvalidPayload { .. })
        ));
        assert!(matches!(
            cc_to_am(
                json!({"choices": [{"message": {"tool_calls": [{"id": "c", "function": {"name": "f", "arguments": "bad"}}]}, "finish_reason": "tool_calls"}]})
            ),
            Err(ConversionError::InvalidPayload { .. })
        ));
    }
}
