//! Live ClientModelConfig parsing from Devin's `GetCliModelConfigs` RPC.
use super::super::connect::{bytes, field_int, field_text, fields, string, Field};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientModelConfig {
    pub uid: String,
    pub label: String,
    pub disabled: bool,
    pub supports_images: bool,
    pub context_tokens: u64,
    pub output_tokens: u64,
    pub family_uid: String,
    pub family_label: String,
    pub family_order: u64,
    pub family_options: Vec<Vec<u8>>,
    pub cost_tier: u64,
    pub is_default: bool,
}

pub fn request(key: &str, os: &str) -> Vec<u8> {
    bytes(
        1,
        &[
            string(1, "devin-cli"),
            string(2, "3000.11.3"),
            string(3, key),
            string(4, "en"),
            string(5, os),
            string(7, "3000.11.3"),
            string(12, "chisel"),
            string(28, "chisel"),
        ]
        .concat(),
    )
}

pub fn parse_configs(data: &[u8]) -> Result<Vec<ClientModelConfig>, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (number, value) in fields(data)? {
        let (1, Field::Bytes(raw)) = (number, value) else {
            continue;
        };
        let cfg = fields(raw)?;
        let uid = field_text(&cfg, 22);
        if uid.is_empty() {
            continue;
        }
        if !seen.insert(uid.clone()) {
            return Err("Devin returned duplicate model configs".into());
        }
        let label = {
            let l = field_text(&cfg, 1);
            if l.is_empty() {
                uid.clone()
            } else {
                l
            }
        };
        let disabled = field_int(&cfg, 4) != 0;
        let supports_images = field_int(&cfg, 5) != 0;
        let top_context = field_int(&cfg, 18);
        let cost_tier = field_int(&cfg, 24);
        let is_default = field_int(&cfg, 31) != 0;

        let mut info_window = 0u64;
        let mut output_tokens = 0u64;
        let mut family_uid = String::new();
        for (n, f) in &cfg {
            if let (23, Field::Bytes(info_bytes)) = (*n, f) {
                let info = fields(info_bytes)?;
                let w4 = field_int(&info, 4);
                let w1 = field_int(&info, 1);
                info_window = if w4 > 0 { w4 } else { w1 };
                let o13 = field_int(&info, 13);
                let o2 = field_int(&info, 2);
                output_tokens = if o13 > 0 { o13 } else { o2 };
                let f23 = field_text(&info, 23);
                if !f23.is_empty() {
                    family_uid = f23;
                } else {
                    for (sub_n, sub_f) in &info {
                        if let (3, Field::Bytes(b)) = (*sub_n, sub_f) {
                            if let Ok(s) = std::str::from_utf8(b) {
                                if !s.is_empty() {
                                    family_uid = s.to_owned();
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut family_label = String::new();
        let mut family_order = 0u64;
        let mut family_options = Vec::new();
        for (n, f) in &cfg {
            if let (30, Field::Bytes(meta_bytes)) = (*n, f) {
                let meta = fields(meta_bytes)?;
                family_label = field_text(&meta, 1);
                family_order = field_int(&meta, 3);
                for (mn, mf) in meta {
                    if let (2, Field::Bytes(opt)) = (mn, mf) {
                        family_options.push(opt.to_vec());
                    }
                }
            }
        }

        let context_tokens = if top_context > 0 {
            top_context
        } else {
            info_window
        };
        out.push(ClientModelConfig {
            uid,
            label,
            disabled,
            supports_images,
            context_tokens,
            output_tokens,
            family_uid,
            family_label,
            family_order,
            family_options,
            cost_tier,
            is_default,
        });
    }
    if out.is_empty() {
        return Err("Devin returned no model configs".into());
    }
    Ok(out)
}

pub fn cost_tiers(data: &[u8]) -> Result<BTreeMap<String, u64>, String> {
    let configs = parse_configs(data)?;
    let mut tiers = BTreeMap::new();
    for cfg in configs {
        if !cfg.disabled {
            tiers.insert(cfg.uid, cfg.cost_tier);
        }
    }
    Ok(tiers)
}

pub fn variant_effort(id: &str) -> Option<&'static str> {
    let mut low = id.to_ascii_lowercase().replace('_', "-");
    for tier in ["-fast", "-priority", "-lightning"] {
        if let Some(stripped) = low.strip_suffix(tier) {
            low = stripped.to_owned();
            break;
        }
    }
    for (suffix, effort) in [
        ("-none", "none"),
        ("-xhigh", "xhigh"),
        ("-minimal", "minimal"),
        ("-min", "minimal"),
        ("-low", "low"),
        ("-medium", "medium"),
        ("-high", "high"),
        ("-max", "max"),
    ] {
        if low.ends_with(suffix) {
            return Some(effort);
        }
    }
    None
}

pub fn usable_families(configs: &[ClientModelConfig], fallback_families: &Value) -> Value {
    let mut fallback_limits: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut fallback_aliases: BTreeMap<String, Value> = BTreeMap::new();
    for fam in fallback_families.as_array().into_iter().flatten() {
        if let Some(fuid) = fam["uid"].as_str() {
            if fam["aliases"].is_array() {
                fallback_aliases.insert(fuid.to_owned(), fam["aliases"].clone());
            }
        }
        for m in fam["models"].as_array().into_iter().flatten() {
            if let Some(mid) = m["id"].as_str() {
                fallback_limits.insert(
                    mid.to_owned(),
                    (
                        m["context"].as_u64().unwrap_or(0),
                        m["output"].as_u64().unwrap_or(0),
                    ),
                );
            }
        }
    }

    let mut order: Vec<String> = Vec::new();
    let mut grouped: BTreeMap<String, (String, Vec<Value>)> = BTreeMap::new();
    for cfg in configs {
        if cfg.disabled {
            continue;
        }
        let fam_id = if !cfg.family_uid.is_empty() {
            cfg.family_uid.as_str()
        } else if !cfg.family_label.is_empty() {
            cfg.family_label.as_str()
        } else {
            cfg.label.as_str()
        };
        if matches!(
            fam_id.to_ascii_lowercase().as_str(),
            "" | "adaptive" | "fusion"
        ) {
            continue;
        }
        let fam_label = if !cfg.family_label.is_empty() {
            cfg.family_label.clone()
        } else {
            cfg.label.clone()
        };
        let (fb_ctx, fb_out) = fallback_limits.get(&cfg.uid).copied().unwrap_or((0, 0));
        let ctx = if cfg.context_tokens > 0 {
            cfg.context_tokens
        } else {
            fb_ctx
        };
        let out_tok = if cfg.output_tokens > 0 {
            cfg.output_tokens
        } else {
            fb_out
        };
        let entry_val = json!({
            "id": cfg.uid,
            "name": cfg.label,
            "context": ctx,
            "output": out_tok,
            "images": cfg.supports_images,
            "free": cfg.cost_tier == 4,
            "default": cfg.is_default
        });
        if !grouped.contains_key(fam_id) {
            order.push(fam_id.to_owned());
        }
        let (_, variants) = grouped
            .entry(fam_id.to_owned())
            .or_insert_with(|| (fam_label, Vec::new()));
        if cfg.is_default && variants.first().is_some_and(|v| v["default"] != true) {
            variants.insert(0, entry_val);
        } else {
            variants.push(entry_val);
        }
    }

    let families: Vec<Value> = order
        .into_iter()
        .filter_map(|uid| {
            let (label, models) = grouped.remove(&uid)?;
            if models.is_empty() {
                return None;
            }
            let aliases = fallback_aliases.remove(&uid).unwrap_or_else(|| json!([]));
            Some(json!({
                "uid": uid,
                "label": label,
                "aliases": aliases,
                "models": models
            }))
        })
        .collect();
    Value::Array(families)
}

#[cfg(test)]
mod tests {
    use super::super::super::connect::uint;
    use super::*;
    #[test]
    fn only_the_explicit_free_cost_tier_exempts_a_variant() {
        let config = |id: &str, tier: Option<u64>| {
            bytes(
                1,
                &[
                    string(22, id),
                    tier.map(|n| uint(24, n)).unwrap_or_default(),
                ]
                .concat(),
            )
        };
        let out = cost_tiers(
            &[
                config("free", Some(4)),
                config("paid", Some(1)),
                config("unknown", None),
            ]
            .concat(),
        )
        .unwrap();
        assert_eq!(out["free"], 4);
        assert_eq!(out["paid"], 1);
        assert_eq!(out["unknown"], 0);
        assert!(cost_tiers(&[]).is_err());
        assert!(cost_tiers(&[config("same", Some(4)), config("same", Some(1))].concat()).is_err());
        assert!(cost_tiers(&[10, 255]).is_err());
    }

    #[test]
    fn full_client_model_configs_exclude_disabled_variants_and_honor_default_order() {
        let make =
            |uid: &str, label: &str, disabled: u64, fam: &str, fam_lbl: &str, is_def: u64| {
                bytes(
                    1,
                    &[
                        string(1, label),
                        uint(4, disabled),
                        uint(5, 1),
                        uint(18, 262144),
                        string(22, uid),
                        bytes(
                            23,
                            &[uint(4, 262144), uint(13, 65536), string(23, fam)].concat(),
                        ),
                        uint(24, 1),
                        bytes(30, &[string(1, fam_lbl), uint(3, 1)].concat()),
                        uint(31, is_def),
                    ]
                    .concat(),
                )
            };
        let payload = [
            make("swe-2-low", "SWE-2 Low", 0, "swe-2", "SWE-2", 0),
            make("swe-2-high", "SWE-2 High", 0, "swe-2", "SWE-2", 1),
            make("swe-2-max", "SWE-2 Max", 1, "swe-2", "SWE-2", 0),
            make("pro-only", "Pro Only", 1, "pro-fam", "Pro Fam", 1),
        ]
        .concat();
        let parsed = parse_configs(&payload).unwrap();
        assert_eq!(parsed.len(), 4);
        let families = usable_families(&parsed, &json!([]));
        let arr = families.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["uid"], "swe-2");
        assert_eq!(arr[0]["label"], "SWE-2");
        let models = arr[0]["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], "swe-2-high");
        assert_eq!(models[1]["id"], "swe-2-low");
    }
}
