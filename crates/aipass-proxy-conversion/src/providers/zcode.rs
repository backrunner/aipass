use super::commandcode::strip_billing_header_line;
use serde_json::{json, Value};

pub struct Environment<'a> {
    pub cwd: &'a str,
    pub platform: &'a str,
    pub shell: &'a str,
    pub os_version: &'a str,
    pub date: &'a str,
}

fn collect_caller_system(system: &Value) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    match system {
        Value::Null => {}
        Value::String(raw) => {
            let cleaned = strip_billing_header_line(raw);
            if !cleaned.trim().is_empty() {
                out.push(cleaned);
            }
        }
        Value::Array(blocks) => {
            let mut at_head = true;
            for block in blocks {
                let Some(raw) = block
                    .as_str()
                    .or_else(|| block.get("text").and_then(Value::as_str))
                else {
                    continue;
                };
                let cleaned = if at_head {
                    let next = strip_billing_header_line(raw);
                    if !next.trim().is_empty() {
                        at_head = false;
                    }
                    next
                } else {
                    raw.to_owned()
                };
                if !cleaned.trim().is_empty() {
                    out.push(cleaned);
                }
            }
        }
        _ => return Err("invalid ZCode system prompt".into()),
    }
    Ok(out)
}

pub fn dress(
    body: &mut Value,
    site: &str,
    device: &str,
    context: &Environment<'_>,
) -> Result<(), String> {
    let prompt: Value = serde_json::from_str(include_str!("zcode_prompt.json"))
        .map_err(|_| "invalid ZCode metadata")?;
    let own = collect_caller_system(&body["system"])?;
    let has_skill_tool = body["tools"].as_array().is_some_and(|tools| {
        tools.iter().any(|t| {
            t["name"].as_str() == Some("Skill")
                || t.pointer("/function/name").and_then(Value::as_str) == Some("Skill")
        })
    });
    let cached =
        |text: String| json!({"type":"text","text":text,"cache_control":{"type":"ephemeral"}});
    let stable = prompt["stableSections"]
        .as_array()
        .ok_or("invalid ZCode stable sections")?
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut dynamic_parts: Vec<&str> = Vec::new();
    if let Some(s) = prompt["dynamicBehavior"].as_str() {
        dynamic_parts.push(s);
    }
    if has_skill_tool {
        dynamic_parts.extend(prompt["sessionGuidance"].as_str());
    }
    for key in ["contextManagement", "finishingWork", "memoryNotes"] {
        if let Some(s) = prompt[key].as_str() {
            dynamic_parts.push(s);
        }
    }
    for item in &own {
        dynamic_parts.push(item.as_str());
    }
    let system = vec![
        cached(prompt["cliPrefix"].as_str().unwrap_or("").to_owned()),
        cached(stable),
        cached(format!("\n\n{}", dynamic_parts.join("\n\n"))),
    ];
    body["system"] = json!(system);

    let e = &prompt["environment"];
    let mut env_lines = vec![
        e["heading"].as_str().unwrap_or("").to_owned(),
        e["invokedLine"].as_str().unwrap_or("").to_owned(),
    ];
    if !context.cwd.is_empty() {
        env_lines.push(format!(
            " - {}: {}",
            e["cwdLabel"].as_str().unwrap_or(""),
            context.cwd
        ));
        env_lines.push(format!(
            " - {}: {}",
            e["gitLabel"].as_str().unwrap_or(""),
            e["gitNo"].as_str().unwrap_or("false")
        ));
    }
    env_lines.push(format!(
        " - {}: {}",
        e["platformLabel"].as_str().unwrap_or(""),
        context.platform
    ));
    env_lines.push(format!(
        " - {}: {}",
        e["osVersionLabel"].as_str().unwrap_or(""),
        context.os_version
    ));
    if let Some(note) = e["untrustedNote"].as_str().filter(|s| !s.is_empty()) {
        env_lines.push(format!(" - {note}"));
    }
    let env_section = env_lines.join("\n");
    let desktop_context = prompt["desktopContext"].as_str().unwrap_or("");
    let provider_tag = if site == "bigmodel" {
        "account:bigmodel-start-plan"
    } else {
        "account:zai-start-plan"
    };
    let powered = prompt["poweredBy"]
        .as_str()
        .unwrap_or("")
        .replace("{provider}", provider_tag)
        .replace("{model}", body["model"].as_str().unwrap_or(""));
    let date_line = prompt["context"]["currentDateLine"]
        .as_str()
        .unwrap_or("")
        .replace("{date}", context.date);
    let reminder = format!(
        "<system-reminder>\n{}\n</system-reminder>",
        [
            env_section.as_str(),
            desktop_context,
            powered.as_str(),
            date_line.as_str(),
        ]
        .join("\n\n")
    );

    let messages = body["messages"]
        .as_array_mut()
        .ok_or("ZCode messages must be an array")?;
    messages.insert(
        0,
        json!({"role":"user","content":[{"type":"text","text":reminder}]}),
    );
    for m in messages.iter_mut() {
        for b in m["content"].as_array_mut().into_iter().flatten() {
            if let Some(o) = b.as_object_mut() {
                o.remove("cache_control");
            }
        }
    }
    if let Some(last) = messages.last_mut() {
        if let Some(text) = last["content"].as_str() {
            last["content"] = json!([cached(text.into())]);
        } else if let Some(block) = last["content"].as_array_mut().and_then(|a| a.last_mut()) {
            block["cache_control"] = json!({"type":"ephemeral"});
        }
    }
    for tool in body["tools"].as_array_mut().into_iter().flatten() {
        if let Some(o) = tool.as_object_mut() {
            o.remove("cache_control");
        }
    }
    if !body["metadata"].is_object() {
        body["metadata"] = json!({});
    }
    body["metadata"]["user_id"] =
        json!(json!({"device_id":device,"account_uuid":"","session_id":""}).to_string());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sha16(s: &str) -> String {
        format!("{:x}", Sha256::digest(s.as_bytes()))[..16].to_owned()
    }

    #[test]
    fn start_plan_enforces_three_system_blocks_skill_guidance_and_opening_reminder() {
        let prompt: Value = serde_json::from_str(include_str!("zcode_prompt.json")).unwrap();
        assert_eq!(
            sha16(prompt["cliPrefix"].as_str().unwrap()),
            "7779642ea44a4696"
        );
        assert_eq!(
            sha16(prompt["stableSections"][0].as_str().unwrap()),
            "aac4ba4cc7b555b3"
        );
        assert_eq!(
            sha16(prompt["dynamicBehavior"].as_str().unwrap()),
            "7d843753f3adae93"
        );
        assert_eq!(
            sha16(prompt["sessionGuidance"].as_str().unwrap()),
            "6596a0131800c779"
        );
        assert_eq!(
            sha16(prompt["contextManagement"].as_str().unwrap()),
            "406a0480d88086cd"
        );
        assert_eq!(
            sha16(prompt["finishingWork"].as_str().unwrap()),
            "1e5fddd219170280"
        );
        assert_eq!(
            sha16(prompt["memoryNotes"].as_str().unwrap()),
            "6725e50b481e213a"
        );
        assert_eq!(
            sha16(prompt["desktopContext"].as_str().unwrap()),
            "39a1e86c93452c01"
        );

        let mut body = json!({
            "model": "GLM-5.3-Flash",
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.327;"},
                {"type": "text", "text": "caller rules", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "   "}
            ],
            "messages": [{"role": "user", "content": "hello"}],
            "tools": [{"name": "Skill", "cache_control": {"type": "ephemeral"}}]
        });
        dress(
            &mut body,
            "zai",
            "device-1",
            &Environment {
                cwd: "",
                platform: "darwin",
                shell: "",
                os_version: "darwin 24.1.0 arm64",
                date: "2026-12-24",
            },
        )
        .unwrap();
        let sys = body["system"].as_array().unwrap();
        assert_eq!(sys.len(), 3);
        assert_eq!(sys[0]["text"], "You are ZCode, an interactive agent");
        assert!(sys[1]["text"].as_str().unwrap().contains("# Harness"));
        let block3 = sys[2]["text"].as_str().unwrap();
        assert!(block3.contains("# Session-specific guidance"));
        assert!(block3.ends_with("\n\ncaller rules"));
        assert!(!block3.contains("x-anthropic-billing-header"));
        for b in sys {
            assert_eq!(b["cache_control"]["type"], "ephemeral");
        }

        let reminder = body["messages"][0]["content"][0]["text"].as_str().unwrap();
        assert!(reminder.starts_with("<system-reminder>\n# Environment\n"));
        assert!(reminder.contains("# ZCode Desktop Context"));
        assert!(reminder
            .contains("You are powered by the model named account:zai-start-plan/GLM-5.3-Flash."));
        assert!(reminder.contains("Today's date is 2026-12-24.\n</system-reminder>"));
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert!(body["tools"][0].get("cache_control").is_none());
    }
}
