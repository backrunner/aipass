//! Model-family thinking configuration normalization for native Gemini requests.
use serde_json::{json, Map, Value};

#[derive(Clone, Copy, PartialEq, Eq)]
enum GeminiFamily {
    V2_5,
    V3Flash,
    V3Pro,
    V4,
    Other,
}

fn classify_family(model: &str) -> GeminiFamily {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("gemini-2.5") {
        return GeminiFamily::V2_5;
    }
    if lower.starts_with("gemini-3") {
        return if lower.contains("flash") {
            GeminiFamily::V3Flash
        } else {
            GeminiFamily::V3Pro
        };
    }
    if lower.starts_with("gemini-4")
        || [
            "gemini-helium",
            "gemini-hydrogen",
            "gemini-argon",
            "gemini-neon",
            "gemini-carbon",
        ]
        .iter()
        .any(|prefix| {
            lower == *prefix
                || lower
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with(['-', '.', '_']))
        })
    {
        return GeminiFamily::V4;
    }
    GeminiFamily::Other
}

fn clamp_level(family: GeminiFamily, raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match family {
        GeminiFamily::V3Pro => match lower.as_str() {
            "none" | "disabled" | "minimal" | "low" => "low".into(),
            _ => "high".into(),
        },
        GeminiFamily::V3Flash => match lower.as_str() {
            "none" | "disabled" | "minimal" => "minimal".into(),
            "low" => "low".into(),
            "medium" => "medium".into(),
            _ => "high".into(),
        },
        GeminiFamily::V4 => match lower.as_str() {
            "none" | "disabled" | "minimal" => "minimal".into(),
            "low" => "low".into(),
            "medium" => "medium".into(),
            "high" => "high".into(),
            "xhigh" | "max" | "ultra" => "xhigh".into(),
            _ => lower,
        },
        GeminiFamily::V2_5 | GeminiFamily::Other => match lower.as_str() {
            "none" | "disabled" | "minimal" => "minimal".into(),
            "max" | "ultra" => "high".into(),
            _ => lower,
        },
    }
}

fn budget_from_effort(raw: &str) -> i64 {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "disabled" => 0,
        "minimal" | "low" => 1024,
        "medium" => 8192,
        _ => 24576,
    }
}

fn level_from_budget(budget: i64) -> &'static str {
    match budget {
        0 => "minimal",
        ..=-1 => "high",
        1..=2048 => "low",
        2049..=8192 => "medium",
        8193..=24576 => "high",
        _ => "xhigh",
    }
}

pub(super) fn configure(
    model: &str,
    body: &Value,
    generation: &mut Map<String, Value>,
) -> Result<(), String> {
    let family = classify_family(model);
    if let Some(effort) = body.get("reasoning_effort").and_then(Value::as_str) {
        let config = if family == GeminiFamily::V2_5 {
            json!({
                "thinkingBudget": budget_from_effort(effort),
                "includeThoughts": true
            })
        } else {
            json!({
                "thinkingLevel": clamp_level(family, effort),
                "includeThoughts": true
            })
        };
        generation.insert("thinkingConfig".into(), config);
    }
    if let Some(raw_config) = body
        .pointer("/extra_body/google/thinking_config")
        .filter(|v| !v.is_null())
    {
        if generation.contains_key("thinkingConfig") {
            return Err("conflicting Gemini thinking controls".into());
        }
        let mut cfg = raw_config
            .as_object()
            .cloned()
            .ok_or_else(|| "invalid Gemini thinking_config".to_string())?;
        if let Some(inc) = cfg.remove("include_thoughts") {
            cfg.entry("includeThoughts").or_insert(inc);
        }
        if let Some(lvl) = cfg.remove("thinking_level") {
            cfg.entry("thinkingLevel").or_insert(lvl);
        }
        let camel_budget = cfg.remove("thinkingBudget");
        let snake_budget = cfg.remove("thinking_budget");
        let budget_val = camel_budget.or(snake_budget);

        if family == GeminiFamily::V2_5 {
            if let Some(b) = budget_val {
                cfg.insert("thinkingBudget".into(), b);
                cfg.remove("thinkingLevel");
            } else if let Some(lvl) = cfg
                .remove("thinkingLevel")
                .and_then(|v| v.as_str().map(str::to_owned))
            {
                cfg.insert("thinkingBudget".into(), json!(budget_from_effort(&lvl)));
            }
        } else {
            if cfg.get("thinkingLevel").is_none_or(Value::is_null) {
                if let Some(b) = budget_val.as_ref().and_then(Value::as_i64) {
                    let translated = clamp_level(family, level_from_budget(b));
                    cfg.insert("thinkingLevel".into(), json!(translated));
                } else if let Some(b) = budget_val {
                    if family == GeminiFamily::Other {
                        cfg.insert("thinkingBudget".into(), b);
                    } else {
                        return Err("invalid Gemini thinkingBudget".into());
                    }
                }
            }
            if let Some(lvl) = cfg
                .get("thinkingLevel")
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                cfg.insert("thinkingLevel".into(), json!(clamp_level(family, &lvl)));
            }
        }
        generation.insert("thinkingConfig".into(), Value::Object(cfg));
    }
    Ok(())
}
