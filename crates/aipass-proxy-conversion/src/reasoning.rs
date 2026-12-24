//! Plain reasoning exposed by compatible APIs, including Mistral typed parts.
use serde_json::{json, Value};

const DEFAULT_THINKING_MAX_TOKENS: u64 = 4096;

pub(crate) fn claude_segment(model: &str) -> Option<String> {
    let lower = model.to_ascii_lowercase();
    lower
        .split(['/', ':', '@'])
        .find_map(|s| s.find("claude-").map(|idx| s[idx..].to_owned()))
}

pub(crate) fn is_claude_budget_only_model(model: &str) -> bool {
    let Some(seg) = claude_segment(model) else {
        return false;
    };
    let norm = seg.replace('.', "-");
    norm.starts_with("claude-3-7-")
        || norm == "claude-3-7"
        || norm.starts_with("claude-4-5-")
        || norm == "claude-4-5"
        || ["sonnet", "opus", "haiku"].iter().any(|tier| {
            let prefix = format!("claude-{tier}-4-5");
            norm == prefix || norm.starts_with(&format!("{prefix}-"))
        })
}

pub(crate) fn is_claude_4_6_model(model: &str) -> bool {
    let Some(seg) = claude_segment(model) else {
        return false;
    };
    let norm = seg.replace('.', "-");
    norm.starts_with("claude-4-6-")
        || norm == "claude-4-6"
        || ["sonnet", "opus", "haiku"].iter().any(|tier| {
            let prefix = format!("claude-{tier}-4-6");
            norm == prefix || norm.starts_with(&format!("{prefix}-"))
        })
}

pub(crate) fn effort_budget(effort: &str) -> u64 {
    match effort.to_ascii_lowercase().as_str() {
        "minimal" | "low" => 1024,
        "medium" => 4096,
        "high" => 16384,
        "xhigh" | "max" | "ultra" => 31999,
        _ => 4096,
    }
}

pub(crate) fn clamp_thinking_budget(desired: u64, max_tokens: u64) -> u64 {
    if max_tokens <= 1 {
        return 0;
    }
    if max_tokens > 1024 {
        let cap = (max_tokens - 1024).clamp(1024, max_tokens - 1);
        desired.clamp(1024, cap)
    } else {
        desired.clamp(1, max_tokens - 1)
    }
}

/// Fills missing `budget_tokens` (clamped `< max_tokens`) when
/// `thinking.type == "enabled"`.
pub fn ensure_enabled_thinking_budget(payload: &mut Value) -> bool {
    let max_tokens = payload
        .get("max_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_THINKING_MAX_TOKENS);
    let effort_hint = payload
        .pointer("/output_config/effort")
        .and_then(Value::as_str)
        .map(effort_budget)
        .unwrap_or(4096);
    let Some(thinking) = payload.get_mut("thinking").and_then(Value::as_object_mut) else {
        return false;
    };
    if thinking.get("type").and_then(Value::as_str) == Some("enabled")
        && thinking
            .get("budget_tokens")
            .and_then(Value::as_u64)
            .is_none()
    {
        thinking.insert(
            "budget_tokens".into(),
            json!(clamp_thinking_budget(effort_hint, max_tokens)),
        );
        return true;
    }
    false
}

fn normalize_claude_thinking_controls(payload: &mut Value) -> bool {
    let mut changed = false;
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let max_tokens = payload
        .get("max_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_THINKING_MAX_TOKENS);
    if is_claude_budget_only_model(&model) {
        let effort = payload
            .pointer("/output_config/effort")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(obj) = payload.as_object_mut() {
            if let Some(cfg) = obj.get_mut("output_config").and_then(Value::as_object_mut) {
                if cfg.remove("effort").is_some() {
                    changed = true;
                }
                if cfg.is_empty() {
                    obj.remove("output_config");
                    changed = true;
                }
            }
            let is_adaptive = obj
                .get("thinking")
                .and_then(|t| t.get("type"))
                .and_then(Value::as_str)
                == Some("adaptive");
            if is_adaptive || (obj.get("thinking").is_none() && effort.is_some()) {
                let eff = effort.as_deref().unwrap_or("high");
                if eff.eq_ignore_ascii_case("none") || eff.eq_ignore_ascii_case("disabled") {
                    obj.insert("thinking".into(), json!({"type": "disabled"}));
                } else {
                    let budget = clamp_thinking_budget(effort_budget(eff), max_tokens);
                    obj.insert(
                        "thinking".into(),
                        json!({"type": "enabled", "budget_tokens": budget}),
                    );
                }
                changed = true;
            }
        }
    } else if is_claude_4_6_model(&model) {
        if let Some(cfg) = payload
            .get_mut("output_config")
            .and_then(Value::as_object_mut)
        {
            if cfg
                .get("effort")
                .and_then(Value::as_str)
                .is_some_and(|e| e.eq_ignore_ascii_case("xhigh") || e.eq_ignore_ascii_case("ultra"))
            {
                cfg.insert("effort".into(), json!("max"));
                changed = true;
            }
        }
    }
    changed |= ensure_enabled_thinking_budget(payload);
    changed
}

/// Only nonblank signatures carry provider-owned state. Preserve malformed
/// non-string signatures as bound instead of interpreting them as portable.
pub fn thinking_is_bound(block: &Value) -> bool {
    block
        .get("signature")
        .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()))
}

/// Claude's Messages wire cannot replay unsigned thinking from another model.
/// The caller may explicitly identify Anthropic; otherwise only an explicitly
/// named Claude model is normalized. Generic compatible models stay untouched.
pub fn normalize_claude_thinking(payload: &mut Value, anthropic: bool) -> bool {
    let model = payload["model"].as_str().unwrap_or("").to_ascii_lowercase();
    if !anthropic
        && !model
            .split(['/', '.', ':'])
            .any(|part| part.starts_with("claude-"))
    {
        return false;
    }
    let mut changed = normalize_claude_thinking_controls(payload);
    let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
        return changed;
    };
    messages.retain_mut(|message| {
        if message["role"] != "assistant" {
            return true;
        }
        let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = parts.len();
        parts.retain(|part| part["type"] != "thinking" || thinking_is_bound(part));
        let removed = parts.len() != before;
        changed |= removed;
        !removed || !parts.is_empty()
    });
    changed
}

/// Ciphertext in Responses wire items, never arbitrary JSON tool payloads.
/// Read both item-level state and explicitly typed encrypted content blocks.
pub fn response_item_ciphertexts(item: &Value) -> Vec<&str> {
    let mut values = Vec::new();
    if let Some(value) = item["encrypted_content"].as_str().filter(|s| !s.is_empty()) {
        values.push(value);
    }
    if item["type"] == "encrypted_content" {
        if let Some(value) = item["data"].as_str().filter(|s| !s.is_empty()) {
            values.push(value);
        }
    }
    let parts = match item["type"].as_str() {
        Some("message" | "agent_message") => item.get("content"),
        Some("function_call_output" | "custom_tool_call_output") => item.get("output"),
        None if item["role"].is_string() => item.get("content"),
        _ => None,
    };
    for part in parts.and_then(Value::as_array).into_iter().flatten() {
        if part["type"] == "encrypted_content" {
            for key in ["data", "encrypted_content"] {
                if let Some(value) = part[key].as_str().filter(|s| !s.is_empty()) {
                    values.push(value);
                }
            }
        }
    }
    values
}

pub(crate) fn chat_reasoning(message: &Value) -> String {
    let mut text = message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| message.get("reasoning").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    if let Some(parts) = message.get("content").and_then(Value::as_array) {
        for part in parts {
            if part["type"] == "thinking" {
                match part.get("thinking") {
                    Some(Value::String(value)) => text.push_str(value),
                    Some(Value::Array(values)) => {
                        for value in values {
                            if let Some(value) = value.get("text").and_then(Value::as_str) {
                                text.push_str(value);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    text
}

pub(crate) fn responses_reasoning(item: &Value) -> String {
    let summary: Vec<&str> = item
        .get("summary")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if !summary.is_empty() {
        return summary.join("\n\n");
    }
    item.get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("reasoning_text"))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default()
}

pub(crate) fn anthropic_reasoning(content: Option<&Value>) -> String {
    content
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|p| p["type"] == "thinking")
                .filter_map(|p| p.get("thinking").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_history_removes_only_unsigned_assistant_thinking() {
        let content = json!([
            {"type":"thinking","thinking":"no signature"},
            {"type":"thinking","thinking":"blank","signature":" \n"},
            {"type":"thinking","thinking":"signed","signature":"opaque"},
            {"type":"redacted_thinking","data":"opaque"},
            {"type":"tool_use","id":"call","name":"lookup","input":{"type":"thinking","signature":"","text":"user data"}}
        ]);
        for model in [
            "claude-fixture",
            "anthropic.claude-fixture-v1:0",
            "provider/claude-fixture",
        ] {
            let mut body = json!({"model":model,"messages":[
                {"role":"assistant","content":[{"type":"thinking","thinking":"only reasoning"}]},
                {"role":"assistant","content":content},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"call","content":"found"}]}
            ]});
            assert!(normalize_claude_thinking(&mut body, false));
            assert_eq!(body["messages"].as_array().unwrap().len(), 2);
            assert_eq!(
                body["messages"][0]["content"],
                json!(content.as_array().unwrap()[2..])
            );
            assert!(!normalize_claude_thinking(&mut body, false));
        }
        let mut other = json!({"model":"compatible-reasoner","messages":[{"role":"assistant","content":content}]});
        let original = other.clone();
        assert!(!normalize_claude_thinking(&mut other, false));
        assert_eq!(other, original);
        assert!(normalize_claude_thinking(&mut other, true));
        for signature in [json!(""), json!(" \t"), Value::Null] {
            assert!(!thinking_is_bound(&json!({"signature":signature})));
        }
        for signature in [json!("opaque"), json!(42)] {
            assert!(thinking_is_bound(&json!({"signature":signature})));
        }
    }
}
