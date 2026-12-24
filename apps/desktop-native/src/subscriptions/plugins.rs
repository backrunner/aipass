//! Typed models, conditional form evaluation and error mapping for local subscription plugins.
use super::Prompt;
use aipass_provider_registry::plugin_ui::UiText;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PromptCondition {
    pub field: String,
    pub equals: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginOrigin {
    pub repository: String,
    pub tag: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginSummary {
    pub id: String,
    pub name: String,
    pub version: String,
    pub digest: String,
    #[serde(default)]
    pub path: Option<String>,
    pub entry: String,
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default)]
    pub alternate: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub origins: Vec<String>,
    #[serde(default)]
    pub review: Option<Uuid>,
    #[serde(default)]
    pub origin: Option<PluginOrigin>,
    #[serde(default)]
    pub interpreter: Option<String>,
}

pub fn ui_text(text: &UiText, chinese: bool) -> &str {
    match text {
        UiText::Plain(value) => value.as_str(),
        UiText::Localized { en, zh_cn } => {
            if chinese {
                zh_cn.as_deref().unwrap_or(en.as_str())
            } else {
                en.as_str()
            }
        }
    }
}

/// Evaluate prompt conditions in manifest order and discard hidden values.
pub fn plugin_values(
    prompts: &[Prompt],
    inputs: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for prompt in prompts {
        if let Some(condition) = &prompt.when {
            if values.get(&condition.field).map(String::as_str) != Some(condition.equals.as_str()) {
                continue;
            }
        }
        let fallback = prompt
            .default
            .as_deref()
            .or_else(|| match prompt.kind.as_str() {
                "select" => prompt.options.first().map(|o| o.value.as_str()),
                "checkbox" => Some("false"),
                _ => Some(""),
            });
        let value = inputs
            .get(&prompt.key)
            .cloned()
            .unwrap_or_else(|| fallback.unwrap_or_default().to_owned());
        values.insert(prompt.key.clone(), value);
    }
    values
}

pub fn prompt_issue(prompt: &Prompt, value: &str) -> Option<&'static str> {
    if value.is_empty() {
        return None;
    }
    if prompt.required && value.trim().is_empty() {
        return Some("subscriptionPlugin.nonblank");
    }
    match prompt.kind.as_str() {
        "integer" => {
            let valid = value.parse::<i64>().is_ok_and(|n| {
                n.unsigned_abs() <= 9_007_199_254_740_991
                    && prompt.min.is_none_or(|min| n >= min)
                    && prompt.max.is_none_or(|max| n <= max)
            });
            (!valid).then_some("subscriptionPlugin.integer")
        }
        "url" => {
            let valid = url::Url::parse(value).is_ok_and(|u| {
                matches!(u.scheme(), "http" | "https")
                    && u.has_host()
                    && u.username().is_empty()
                    && u.password().is_none()
            });
            (!valid).then_some("subscriptionPlugin.httpUrl")
        }
        _ => None,
    }
}

pub fn prompt_satisfied(prompt: &Prompt, value: &str) -> bool {
    if let Some(max) = prompt.max_length {
        if value.encode_utf16().count() > max {
            return false;
        }
    }
    if value.is_empty() {
        return !prompt.required && !matches!(prompt.kind.as_str(), "checkbox" | "select");
    }
    if prompt_issue(prompt, value).is_some() {
        return false;
    }
    match prompt.kind.as_str() {
        "select" | "radio" => prompt.options.iter().any(|o| o.value == value),
        "checkbox" => value == "true" || (!prompt.required && value == "false"),
        _ => true,
    }
}

/// Only classify stable Agent diagnostics; never expose raw vendor/transport text in trust UI.
pub fn plugin_issue(message: &str) -> Option<&'static str> {
    if message.contains("digest mismatch") {
        return Some("subscriptionPlugin.integrity");
    }
    if message.contains("Sandboxed plugin failed to start") {
        return Some("subscriptionPlugin.startFailed");
    }
    if message.contains("Plugin protocol verification failed") {
        return Some("subscriptionPlugin.protocolFailed");
    }
    if message.contains("System sandbox unavailable") {
        return Some("subscriptionPlugin.unavailable");
    }
    if message.contains("Plugin review expired") {
        return Some("subscriptionPlugin.expired");
    }
    if message.contains("GitHub rate limited") {
        return Some("subscriptionPlugin.rateLimited");
    }
    if (message.contains("GitHub ") && message.contains("missing"))
        || message.contains("native plugin target")
        || message.contains("requires a sandboxed")
        || message.contains("Invalid WASI")
        || message.contains("Invalid GitHub plugin")
    {
        return Some("subscriptionPlugin.assets");
    }
    if message.contains("Plugin login form changed") {
        return Some("subscriptionPlugin.formChanged");
    }
    if message.contains("Unsupported plugin manifest")
        || message.contains("Invalid plugin manifest")
        || message.contains("Invalid plugin entry")
    {
        return Some("subscriptionPlugin.inspectFailed");
    }
    if message.contains("Plugin changed") {
        return Some("subscriptionPlugin.changed");
    }
    if message.contains("Subscription plugin is disabled") {
        return Some("subscriptionPlugin.disabled");
    }
    if message.contains("Plugin file missing") || message.contains("Plugin manifest unavailable") {
        return Some("subscriptionPlugin.fileMissing");
    }
    if message.contains("Subscription plugins require system or direct proxy mode") {
        return Some("subscriptionPlugin.proxyMode");
    }
    None
}

pub fn needs_plugin_management(issue_key: Option<&str>) -> bool {
    matches!(
        issue_key,
        Some(
            "subscriptionPlugin.disabled"
                | "subscriptionPlugin.changed"
                | "subscriptionPlugin.fileMissing"
                | "subscriptionPlugin.integrity"
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditional_plugin_values_drop_hidden_fields_and_validate_inputs() {
        let prompts: Vec<Prompt> = serde_json::from_value(serde_json::json!([
            {"key": "team", "type": "checkbox", "message": "Team"},
            {"key": "code", "type": "secret", "message": {"en": "Code", "zh-CN": "验证码"}, "required": true, "when": {"field": "team", "equals": "true"}},
            {"key": "seats", "type": "integer", "message": "Seats", "default": "4", "min": 1, "max": 10},
            {"key": "endpoint", "type": "url", "message": "Endpoint", "required": true}
        ]))
        .unwrap();
        assert_eq!(ui_text(&prompts[1].message, false), "Code");
        assert_eq!(ui_text(&prompts[1].message, true), "验证码");

        let mut raw = BTreeMap::from([
            ("code".into(), "hidden-secret".into()),
            ("endpoint".into(), "https://example.test".into()),
        ]);
        let visible = plugin_values(&prompts, &raw);
        assert!(!visible.contains_key("code"));
        assert_eq!(visible["team"], "false");
        assert_eq!(visible["seats"], "4");
        assert!(prompt_satisfied(&prompts[2], &visible["seats"]));
        assert!(prompt_satisfied(&prompts[3], &visible["endpoint"]));

        raw.insert("team".into(), "true".into());
        let visible = plugin_values(&prompts, &raw);
        assert_eq!(visible["code"], "hidden-secret");
        assert_eq!(
            prompt_issue(&prompts[2], "99"),
            Some("subscriptionPlugin.integer")
        );
        assert_eq!(
            prompt_issue(&prompts[3], "ftp://example.test"),
            Some("subscriptionPlugin.httpUrl")
        );
    }

    #[test]
    fn stable_agent_plugin_errors_map_to_translation_keys() {
        assert_eq!(
            plugin_issue("Subscription plugin is disabled"),
            Some("subscriptionPlugin.disabled")
        );
        assert_eq!(
            plugin_issue("Plugin digest mismatch"),
            Some("subscriptionPlugin.integrity")
        );
        assert!(needs_plugin_management(Some("subscriptionPlugin.disabled")));
        assert!(!needs_plugin_management(Some(
            "subscriptionPlugin.proxyMode"
        )));
    }
}
