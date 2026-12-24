//! Per-model Qoder tool-schema `$ref` mending and error classification.
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

const MAX_INLINE_NODES: usize = 20_000;
const CACHE_CAPACITY: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RefMendStage {
    LiteralProps = 1,
    InlinePointers = 2,
}

#[derive(Default)]
pub struct SchemaRefCache {
    entries: BTreeMap<String, RefMendStage>,
}

impl SchemaRefCache {
    pub fn stage(&self, model_key: &str) -> Option<RefMendStage> {
        self.entries.get(model_key).copied()
    }

    pub fn record(&mut self, model_key: &str, stage: RefMendStage) {
        if model_key.is_empty() {
            return;
        }
        if !self.entries.contains_key(model_key) && self.entries.len() >= CACHE_CAPACITY {
            if let Some(first) = self.entries.keys().next().cloned() {
                self.entries.remove(&first);
            }
        }
        let current = self.entries.get(model_key).copied();
        if current.is_none_or(|prev| stage > prev) {
            self.entries.insert(model_key.to_owned(), stage);
        }
    }

    pub fn apply_proactive(&self, model_key: &str, qoder_body: &mut Value) {
        let Some(stage) = self.stage(model_key) else {
            return;
        };
        let Some(tools) = qoder_body.get_mut("tools").and_then(Value::as_array_mut) else {
            return;
        };
        for tool in tools {
            let Some(params) = tool
                .get_mut("function")
                .and_then(|f| f.get_mut("parameters"))
            else {
                continue;
            };
            crate::schema_refs::mend_literal_ref_properties(params);
            if stage == RefMendStage::InlinePointers {
                crate::schema_refs::inline_local_ref_pointers(params, MAX_INLINE_NODES);
            }
        }
    }

    pub fn mend_on_error(
        &mut self,
        model_key: &str,
        error_text: &str,
        qoder_body: &mut Value,
    ) -> bool {
        if !error_text.to_ascii_lowercase().contains("illegal ref") {
            return false;
        }
        let Some(tools) = qoder_body.get_mut("tools").and_then(Value::as_array_mut) else {
            return false;
        };
        let mut mended_literal = false;
        for tool in tools.iter_mut() {
            if let Some(params) = tool
                .get_mut("function")
                .and_then(|f| f.get_mut("parameters"))
            {
                if crate::schema_refs::mend_literal_ref_properties(params) {
                    mended_literal = true;
                }
            }
        }
        if mended_literal {
            self.record(model_key, RefMendStage::LiteralProps);
            return true;
        }

        let mut inlined = false;
        for tool in tools.iter_mut() {
            if let Some(params) = tool
                .get_mut("function")
                .and_then(|f| f.get_mut("parameters"))
            {
                if crate::schema_refs::inline_local_ref_pointers(params, MAX_INLINE_NODES) {
                    inlined = true;
                }
            }
        }
        if inlined {
            self.record(model_key, RefMendStage::InlinePointers);
            return true;
        }
        false
    }
}

fn global_cache() -> &'static Mutex<SchemaRefCache> {
    static CACHE: OnceLock<Mutex<SchemaRefCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub fn mend_tool_schemas_proactively(model_key: &str, qoder_body: &mut Value) {
    if let Ok(cache) = global_cache().lock() {
        cache.apply_proactive(model_key, qoder_body);
    }
}

pub fn mend_illegal_ref_on_error(
    model_key: &str,
    error_text: &str,
    qoder_body: &mut Value,
) -> bool {
    global_cache()
        .lock()
        .is_ok_and(|mut cache| cache.mend_on_error(model_key, error_text, qoder_body))
}

fn code_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

pub fn extract_paid_confirm_code(raw: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let inner = v
        .get("body")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let target = inner.as_ref().unwrap_or(&v);
    let code = code_string(&target["code"]);
    matches!(code.as_str(), "145" | "146").then_some(code)
}

pub fn classify_error_status(http_status: u16, raw: &str) -> (u16, String) {
    let parsed: Option<Value> = serde_json::from_str(raw).ok();
    let inner = parsed
        .as_ref()
        .and_then(|v| v.get("body"))
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let target = inner.as_ref().or(parsed.as_ref());

    let code = target.map(|v| code_string(&v["code"])).unwrap_or_default();
    let upstream_code = target
        .and_then(|v| v["upstream_code"].as_str())
        .unwrap_or("");
    let mut message = target
        .and_then(|v| {
            v["message"]
                .as_str()
                .or_else(|| v["error"]["message"].as_str())
        })
        .unwrap_or_else(|| raw.trim())
        .to_owned();
    if code == "101400" && upstream_code == "insufficient_quota" {
        if let Some(data_line) = message.lines().find_map(|l| l.trim().strip_prefix("data:")) {
            if let Ok(sse_err) = serde_json::from_str::<Value>(data_line.trim()) {
                if let Some(inner_msg) = sse_err["error"]["message"].as_str() {
                    message = inner_msg.to_owned();
                }
            }
        }
        return (
            429,
            format!("usage limit reached: {message} (Qoder 101400: insufficient_quota)"),
        );
    }
    if matches!(code.as_str(), "145" | "146") {
        return (429, format!("usage limit reached: {message}"));
    }
    let low = message.to_ascii_lowercase();
    if [
        "daily allowance exhausted",
        "billing daily count exceeded",
        "user quota exhausted",
    ]
    .iter()
    .any(|phrase| low.contains(phrase))
    {
        return (429, message);
    }
    if code == "406" || (http_status == 406 && code.is_empty()) {
        return (400, message);
    }
    let status = if (400..600).contains(&http_status) {
        let inferred = super::super::failure_status(&low);
        if inferred == 429 {
            429
        } else {
            http_status
        }
    } else {
        super::super::failure_status(&format!("{code} {low}"))
    };
    if message.is_empty() {
        message = format!("Qoder returned HTTP {status}");
    }
    (status, message)
}

pub fn build_model_config(config: &Value, is_reasoning: bool) -> Value {
    let Some(key) = config
        .get("key")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return config.clone();
    };
    let mut mc = json!({
        "key": key,
        "display_name": config["display_name"].as_str().unwrap_or(key),
        "model": "",
        "format": config.get("format").cloned().unwrap_or(Value::Null),
        "is_vl": config["is_vl"] == true,
        "is_reasoning": is_reasoning,
        "api_key": "",
        "url": "",
        "source": config["source"].as_str().unwrap_or("system"),
        "max_input_tokens": config["max_input_tokens"].as_u64().filter(|n| *n > 0).unwrap_or(200_000),
    });
    if let Some(ent_id) = config.get("enterprise_model_id").filter(|v| !v.is_null()) {
        mc["enterprise_model_id"] = ent_id.clone();
    }
    mc
}
