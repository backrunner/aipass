//! ZCode dynamic model catalog discovery and inputFormat modality rules.
use super::*;

pub(super) fn parse_model_catalog(cfg: &Value, plan_id: &str, site: &str) -> Value {
    let mut ids = std::collections::BTreeSet::new();
    for rule in cfg["providerConfigRules"]["providerRules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["providerId"] == plan_id)
    {
        for id in rule["builtinModelIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            ids.insert(id.to_owned());
        }
    }
    for rule in cfg["modelConfigRules"]["builtinProviderModelRules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["providerId"] == plan_id)
    {
        let id = s(rule, "modelId");
        if rule["config"]["enabled"] == false {
            ids.retain(|k| !k.eq_ignore_ascii_case(id));
        } else if !id.is_empty() {
            ids.insert(id.into());
        }
    }
    let mut out = json!({});
    for id in ids {
        let mut m = model(&id, &id, "anthropic", base(site), 0, 0);
        let (mut image, mut audio, mut video, mut pdf) = (false, false, false, false);
        for rule in cfg["modelConfigRules"]["modelRules"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if regex::RegexBuilder::new(&format!("^(?:{})$", s(rule, "modelMatch")))
                .case_insensitive(true)
                .size_limit(1024 * 1024)
                .build()
                .is_ok_and(|r| r.is_match(&id))
            {
                let x = &rule["config"];
                if x["properties"]["contextWindow"].is_number() {
                    m["limit"]["context"] = x["properties"]["contextWindow"].clone();
                }
                if x["optionSpecs"]["maxOutputTokens"]["max"].is_number() {
                    m["limit"]["output"] = x["optionSpecs"]["maxOutputTokens"]["max"].clone();
                }
                let fmt = &x["properties"]["inputFormat"];
                if let Some(b) = fmt.get("supportsImage").and_then(Value::as_bool) {
                    image = b;
                }
                if let Some(b) = fmt.get("supportsAudio").and_then(Value::as_bool) {
                    audio = b;
                }
                if let Some(b) = fmt.get("supportsVideo").and_then(Value::as_bool) {
                    video = b;
                }
                if let Some(b) = fmt.get("supportsPdf").and_then(Value::as_bool) {
                    pdf = b;
                }
                if let Some(values) = x["optionSpecs"]["reasoningLevel"]["values"].as_array() {
                    m["variants"] = json!({});
                    for effort in values.iter().filter_map(Value::as_str) {
                        let e = match effort {
                            "disabled" => "none",
                            "enabled" => "high",
                            _ => effort,
                        };
                        m["variants"][e] = json!({"reasoningEffort":e});
                    }
                }
            }
        }
        let mut inputs = vec!["text"];
        if image {
            inputs.push("image");
        }
        if audio {
            inputs.push("audio");
        }
        if video {
            inputs.push("video");
        }
        if pdf {
            inputs.push("pdf");
        }
        m["attachment"] = json!(image || audio || video || pdf);
        m["modalities"] = json!({"input": inputs, "output": ["text"]});
        out[&id] = m;
    }
    out
}

pub(super) async fn list(c: &mut Context) -> Result<Value> {
    let st = state(c)?;
    let is_start = start(c, &st).await?;
    let v = data(
        request(
            c,
            reqwest::Method::GET,
            &format!("{ZCODE}/api/v1/client/configs"),
            "",
            s(&st, "device"),
        )
        .query(&[("app_version", APP_VERSION), ("platform", &platform())]),
    )
    .await?;
    let url = s(&v["configs"], "builtin_provider_config_json");
    let u = url::Url::parse(url).map_err(|_| "ZCode gave no model config")?;
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return Err("invalid ZCode config URL".into());
    }
    let cfg = json_request(c.client.get(u)).await?;
    let plan_id = if is_start {
        if st["site"] == "bigmodel" {
            "account:bigmodel-start-plan"
        } else {
            "account:zai-start-plan"
        }
    } else if st["site"] == "bigmodel" {
        "account:bigmodel-individual-coding-plan"
    } else {
        "account:zai-individual-coding-plan"
    };
    Ok(parse_model_catalog(&cfg["config"], plan_id, s(&st, "site")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_rules_inherit_and_override_video_audio_pdf_modalities() {
        let cfg = json!({
            "providerConfigRules": {
                "providerRules": [{
                    "providerId": "account:zai-individual-coding-plan",
                    "builtinModelIds": ["GLM-5.4", "GLM-5.3", "GLM-5.3-Flash", "GLM-Omni"]
                }]
            },
            "modelConfigRules": {
                "modelRules": [
                    {
                        "modelMatch": "(?:.*/)?glm[^/]*",
                        "config": {
                            "properties": {
                                "contextWindow": 1_000_000,
                                "inputFormat": {"supportsImage": true, "supportsVideo": true, "supportsPdf": true}
                            },
                            "optionSpecs": {"maxOutputTokens": {"max": 128_000}}
                        }
                    },
                    {
                        "modelMatch": ".*glm-5\\.3.*",
                        "config": {
                            "properties": {
                                "inputFormat": {"supportsImage": false, "supportsVideo": false, "supportsPdf": false}
                            }
                        }
                    },
                    {
                        "modelMatch": ".*glm-5\\.3-flash.*",
                        "config": {
                            "properties": {
                                "inputFormat": {"supportsImage": true, "supportsVideo": true, "supportsPdf": true}
                            }
                        }
                    },
                    {
                        "modelMatch": ".*glm-5\\.4.*",
                        "config": {
                            "properties": {"contextWindow": 500_000}
                        }
                    },
                    {
                        "modelMatch": ".*omni.*",
                        "config": {
                            "properties": {
                                "inputFormat": {"supportsImage": false, "supportsAudio": true, "supportsVideo": false, "supportsPdf": false}
                            }
                        }
                    }
                ]
            }
        });
        let out = parse_model_catalog(&cfg, "account:zai-individual-coding-plan", "zai");
        assert_eq!(out["GLM-5.4"]["limit"]["context"], 500_000);
        assert_eq!(out["GLM-5.4"]["attachment"], true);
        assert_eq!(
            out["GLM-5.4"]["modalities"]["input"],
            json!(["text", "image", "video", "pdf"])
        );
        assert_eq!(out["GLM-5.3"]["attachment"], false);
        assert_eq!(out["GLM-5.3"]["modalities"]["input"], json!(["text"]));
        assert_eq!(
            out["GLM-5.3-Flash"]["modalities"]["input"],
            json!(["text", "image", "video", "pdf"])
        );
        assert_eq!(
            out["GLM-Omni"]["modalities"]["input"],
            json!(["text", "audio"])
        );
    }
}
