//! Trae CN `solo_agent` v3 (`/api/agent/v3/create_agent_task`) request
//! formatting and SSE stream decoding (no IO or credentials).
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
pub mod stream;
pub use stream::{aggregate_turn_usage, merge_args, unwrap_and_resolve_call, AgentV3Stream};

pub const V3_PATH: &str = "/api/agent/v3/create_agent_task";
pub const V3_CLIENT_VERSION: &str = "3.4.38";
pub const V3_CLIENT_CODE: &str = "20261124";

const OLD_IMAGE_NOTE: &str = "[历史图片（早前轮次已发过，本轮未重新附上）]";
const UNSEEN_IMAGE_NOTE: &str = "[an image, which this model can't see]";
pub(super) const LIMIT: usize = 8 * 1024 * 1024;

pub fn crc32_hex(data: &[u8]) -> String {
    format!("{:08x}", crc32fast::hash(data))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineImage {
    pub data: Vec<u8>,
    pub mime: &'static str,
    pub ext: &'static str,
}

#[derive(Clone, Debug)]
pub struct FlattenedConversation {
    pub prompt: String,
    pub system: String,
    pub images: Vec<InlineImage>,
}

fn is_image_part(p: &Value) -> bool {
    p.is_object()
        && (matches!(
            p["type"].as_str(),
            Some("image_url" | "image" | "input_image")
        ) || !p["image_url"].is_null())
}

fn part_text(p: &Value) -> &str {
    if let Some(s) = p.as_str() {
        return s;
    }
    if !p.is_object() {
        return "";
    }
    if matches!(
        p["type"].as_str(),
        Some("text" | "input_text" | "output_text") | None
    ) {
        return p["text"]
            .as_str()
            .or_else(|| p["content"].as_str())
            .unwrap_or("");
    }
    ""
}

fn parse_inline_image(p: &Value) -> Option<InlineImage> {
    let url = p["image_url"]
        .as_str()
        .or_else(|| p["image_url"]["url"].as_str())
        .or_else(|| p["url"].as_str())?;
    let rest = url.strip_prefix("data:")?;
    let (meta, b64) = rest.split_once(";base64,")?;
    let raw_mime = meta.split(';').next()?.trim().to_ascii_lowercase();
    let (mime, ext) = match raw_mime.as_str() {
        "image/png" => ("image/png", "png"),
        "image/jpeg" | "image/jpg" => ("image/jpeg", "jpg"),
        "image/webp" => ("image/webp", "webp"),
        "image/gif" => ("image/gif", "gif"),
        _ => return None,
    };
    let data = STANDARD.decode(b64.trim()).ok()?;
    if data.is_empty() || data.len() > LIMIT {
        return None;
    }
    Some(InlineImage { data, mime, ext })
}

pub fn flatten_conversation(
    messages: &[Value],
    sees_images: bool,
) -> Option<FlattenedConversation> {
    if messages.is_empty() {
        return None;
    }
    let back = |mut i: usize, pred: &dyn Fn(&str) -> bool| -> usize {
        while i > 0 {
            let role = messages[i - 1]["role"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase();
            if !pred(&role) {
                break;
            }
            i -= 1;
        }
        i
    };
    let end = back(messages.len(), &|r| r == "assistant");
    let asked = back(end, &|r| r != "assistant");
    let user_end = back(end, &|r| r != "user");
    let user_from = back(user_end, &|r| r == "user");

    let mut call_names: HashMap<String, String> = HashMap::new();
    for m in messages {
        for c in m["tool_calls"].as_array().into_iter().flatten() {
            if let (Some(id), Some(name)) = (c["id"].as_str(), c["function"]["name"].as_str()) {
                if !id.is_empty() && !name.is_empty() {
                    call_names.insert(id.to_owned(), name.to_owned());
                }
            }
        }
    }

    let mut images = Vec::new();
    let mut lost = false;
    let mut blocks = Vec::new();
    let mut system = Vec::new();

    for (at, m) in messages.iter().enumerate() {
        if !m.is_object() {
            continue;
        }
        let role = m["role"].as_str().unwrap_or("user").to_ascii_lowercase();
        let parts: Vec<Value> = match &m["content"] {
            Value::Null => vec![],
            Value::String(s) => vec![Value::String(s.clone())],
            Value::Array(arr) => arr.clone(),
            other => vec![other.clone()],
        };
        let mut pieces = Vec::new();
        for p in &parts {
            if is_image_part(p) {
                if !sees_images {
                    pieces.push(UNSEEN_IMAGE_NOTE.to_owned());
                } else if at >= asked || (at >= user_from && at < user_end) {
                    if let Some(img) = parse_inline_image(p) {
                        images.push(img);
                        pieces.push(format!("[Image #{}]", images.len()));
                    } else if at >= asked {
                        lost = true;
                    } else {
                        pieces.push(OLD_IMAGE_NOTE.to_owned());
                    }
                } else {
                    pieces.push(OLD_IMAGE_NOTE.to_owned());
                }
            } else {
                let t = part_text(p);
                if !t.is_empty() {
                    pieces.push(t.to_owned());
                }
            }
        }
        let said = pieces.join("\n").trim().to_owned();

        match role.as_str() {
            "system" | "developer" => {
                if !said.is_empty() {
                    system.push(said);
                }
            }
            "user" => blocks.push(format!("User: {said}")),
            "assistant" => {
                let mut out = if said.is_empty() {
                    "Assistant:".to_owned()
                } else {
                    format!("Assistant: {said}")
                };
                for c in m["tool_calls"].as_array().into_iter().flatten() {
                    let name = c["function"]["name"]
                        .as_str()
                        .or_else(|| c["name"].as_str())
                        .unwrap_or("")
                        .trim();
                    let args_str = match &c["function"]["arguments"] {
                        Value::String(s) => s.clone(),
                        Value::Object(_) | Value::Array(_) => {
                            c["function"]["arguments"].to_string()
                        }
                        _ => String::new(),
                    };
                    let cid = c["id"].as_str().unwrap_or("");
                    out.push_str(&format!(
                        "\n[Assistant called tool {name} (call_id={cid}) with arguments: {args_str}]"
                    ));
                }
                blocks.push(out);
            }
            "tool" | "function" => {
                let cid = m["tool_call_id"].as_str().unwrap_or("");
                let name = m["name"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::trim)
                    .or_else(|| call_names.get(cid).map(String::as_str))
                    .unwrap_or("");
                let name_suffix = if name.is_empty() {
                    String::new()
                } else {
                    format!(", name={name}")
                };
                blocks.push(format!("Tool result (call_id={cid}{name_suffix}):\n{said}"));
            }
            other => blocks.push(format!("{other}: {said}")),
        }
    }
    if blocks.is_empty() || lost {
        return None;
    }
    Some(FlattenedConversation {
        prompt: blocks.join("\n\n"),
        system: system.join("\n\n"),
        images,
    })
}

pub(super) fn offered_tools(req: &Value) -> Vec<Value> {
    if req["tool_choice"] == "none" {
        return vec![];
    }
    let Some(tools) = req["tools"].as_array() else {
        return vec![];
    };
    let only = if req["tool_choice"].is_object() {
        req["tool_choice"]["function"]["name"]
            .as_str()
            .or_else(|| req["tool_choice"]["name"].as_str())
            .unwrap_or("")
    } else if let Some(s) = req["tool_choice"].as_str() {
        if matches!(s, "auto" | "required" | "any" | "") {
            ""
        } else {
            s
        }
    } else {
        ""
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for t in tools {
        let fn_obj = if t["function"].is_object() {
            &t["function"]
        } else {
            t
        };
        let name = fn_obj["name"].as_str().unwrap_or("").trim();
        if name.is_empty() || (!only.is_empty() && name != only) || !seen.insert(name.to_owned()) {
            continue;
        }
        let mut copy = fn_obj.clone();
        copy["name"] = json!(name);
        out.push(copy);
    }
    out
}

pub fn tool_note(names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    format!(
        "Available tools: {}.\nOnly these can be run in this conversation. Call one through run_mcp, with server_name \"client\" and tool_name exactly as written here. A call to any other name fails, even if an earlier turn made one.",
        names.join(", ")
    )
}

fn shanghai_day(now_ms: u64) -> (String, String) {
    let shanghai_secs = (now_ms / 1000) as i64 + 8 * 3600;
    let days = shanghai_secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    const WEEKDAYS: [&str; 7] = [
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
    ];
    let weekday = WEEKDAYS[days.rem_euclid(7) as usize];
    (
        format!("{year:04}-{month:02}-{day:02}"),
        format!("{year:04}{month:02}{day:02} 00:00:00, {weekday}"),
    )
}

pub fn base_v3_model(model: &str) -> String {
    let stripped = model.strip_suffix("__dev").unwrap_or(model);
    stripped
        .strip_suffix("-max")
        .filter(|s| !s.is_empty())
        .unwrap_or(stripped)
        .to_owned()
}

#[allow(clippy::too_many_arguments)]
pub fn build_v3_payload(
    req: &Value,
    flat: &FlattenedConversation,
    image_ids: &[String],
    uid: &str,
    device_id: &str,
    token: &str,
    model: &str,
    conversation_id: &str,
    session_hex_24: &str,
    input_hex_24: &str,
    effort: &str,
    now_ms: u64,
) -> Result<Value, String> {
    if flat.images.len() != image_ids.len() {
        return Err("Trae agent-v3 image upload count mismatch".into());
    }
    let model = base_v3_model(model);
    let offered = offered_tools(req);
    let mut mcp_tools = Vec::with_capacity(offered.len());
    let mut names = Vec::with_capacity(offered.len());
    for fn_obj in &offered {
        let name = fn_obj["name"].as_str().unwrap_or("");
        names.push(name.to_owned());
        let schema_str = match fn_obj.get("parameters") {
            Some(Value::String(s)) => s.clone(),
            Some(v) if !v.is_null() => v.to_string(),
            _ => "{\"type\":\"object\",\"properties\":{}}".into(),
        };
        mcp_tools.push(json!({
            "name": name,
            "full_label": format!("client_{name}"),
            "description": fn_obj["description"].as_str().unwrap_or(""),
            "input_schema": schema_str
        }));
    }
    let (mcp_list, mcp_names) = if mcp_tools.is_empty() {
        (json!([]), json!({}))
    } else {
        (
            json!([{"server_name": "client", "defer_loading_server_name": "client", "tools": mcp_tools}]),
            json!({"client": names}),
        )
    };
    let note = tool_note(&names);
    let prompt = if note.is_empty() {
        flat.prompt.clone()
    } else {
        format!("{}\n\n{note}", flat.prompt)
    };

    let mut query_items = vec![json!({"type": "text", "data": {"content": prompt}})];
    let mut user_messages = vec![json!({"type": "text", "text_content": prompt})];
    for id in image_ids {
        query_items.push(json!({"type": "image", "data": {"image_id": id}}));
        user_messages.push(json!({"type": "image", "image_id": id}));
    }
    let query = Value::Array(query_items).to_string();
    let (date, current_time) = shanghai_day(now_ms);
    let custom_prompt = if flat.system.is_empty() {
        Value::Null
    } else {
        json!(flat.system)
    };
    let unique_uid = if !device_id.is_empty() {
        device_id
    } else {
        uid
    };
    let mut variables = json!({
        "agent_name": "Agent",
        "agent_type": "solo_agent",
        "is_solo_mode": true,
        "is_in_chat_mode": false,
        "is_in_plan_v2": true,
        "finish_tool_name": "finish",
        "response_can_be_text": true,
        "native_function_call": true,
        "is_auto_mode": false,
        "powered_by": model,
        "date": date,
        "current_time": current_time,
        "user_timezone": "Asia/Shanghai",
        "workspace_folder": "",
        "workspace_folders": "",
        "workspace_rule": "",
        "global_rule": "",
        "left_turns": Value::Null,
        "enable_multi_agent_reader": false,
        "sub_agents": Value::Null,
        "parent_agent_instruction": Value::Null,
        "user_auto_run_prompt": Value::Null,
        "custom_agent_prompt": custom_prompt,
        "system_type": "Windows",
        "locale": "zh-cn",
        "language_settings": "zh-cn",
        "environment_context": "",
        "os_version": "Windows 11 Pro",
        "available_commands": Value::Null,
        "actived_environments": "",
        "supported_environments": "",
        "init_env_enabled": "true",
        "has_terminal_info": true,
        "max_terminals_count": 5,
        "available_terminals_count": 0,
        "available_terminals": "<available_terminal>\nNo available terminals. Running command will automatically create a new terminal.\n</available_terminal>",
        "terminal_shell_type": "powershell7+"
    });
    let extra_variables = json!({
        "memory_info": Value::Null,
        "project_chat_memory_folder": "",
        "chat_memory_folder": "",
        "project_id_for_chat_memory": "",
        "enable_chat_memory_with_history": false,
        "enable_todo_list": true,
        "empty_todo_list": true,
        "current_filename": "",
        "brand": "Trae",
        "hash_workspace": false,
        "hash_code": 0,
        "hash_file": 0,
        "hash_folder": 0,
        "is_command": false,
        "identifier": "",
        "is_inline_chat": false,
        "badge_clickable": true,
        "workspace_path": "",
        "file_path": Value::Null,
        "is_workspace_folder_changed": false,
        "is_worktree": false,
        "home_dir": "",
        "unique_user_id": unique_uid,
        "workspace_id": "",
        "user_data_dir": "",
        "skills_dir": Value::Null,
        "vm_session_base_dir": Value::Null,
        "work_dir": Value::Null,
        "upload_dir": Value::Null,
        "design_libraries_dir": Value::Null,
        "enable_terminal_tool": Value::Null,
        "enable_plan_mode": Value::Null,
        "language": "",
        "raw_input": prompt,
        "input": prompt,
        "doc_type": "",
        "sandbox_mode_enabled": "true",
        "sandbox_filesystem_config": "",
        "sandbox_network_config": Value::Null,
        "ralph_loop_context": Value::Null,
        "is_scheduled_task": Value::Null
    });
    if let (Some(dst), Value::Object(src)) = (variables.as_object_mut(), extra_variables) {
        dst.extend(src);
    }

    let conv = if conversation_id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        conversation_id.to_owned()
    };
    let raw_rules = if flat.system.is_empty() {
        json!([])
    } else {
        json!([{"file_path": "SYSTEM_INSTRUCTIONS.md", "content": flat.system, "rule_type": "always_apply"}])
    };
    let mut body = json!({
        "agent_id": Value::Null,
        "tunnel_id": Value::Null,
        "is_custom_model": false,
        "provider": "",
        "conversation_id": conv,
        "session_id": session_hex_24,
        "user_id": uid,
        "device_id": device_id,
        "ide_version": V3_CLIENT_VERSION,
        "plugin_channel": "stable_cn",
        "agent_type": "solo_agent",
        "function": "solo_agent",
        "config_name": model,
        "model_name": model,
        "config_source": 1,
        "agent_version": "v3",
        "mode_type": 2,
        "is_solo_mode": true,
        "session_type": "side_chat",
        "permission_profile_id": "auto_approval",
        "extra": {"auth_token": token, "user_scope": "marscode"},
        "query": query,
        "user_input": {"id": input_hex_24, "messages": user_messages, "query": query}
    });
    let extra_body = json!({
        "history_id_list": [],
        "missing_history": Value::Null,
        "available_tool_list": [],
        "mcp_tool_list": mcp_list,
        "mcp_tool_name": mcp_names,
        "render_context": {"variables": variables.to_string(), "references": {}},
        "request_seq": 1,
        "queue_id": Value::Null,
        "custom_agent_list": [],
        "custom_subagent_info": {},
        "extra_config": {
            "disable_parallel_agent": true,
            "enable_todo_list": true,
            "enable_core_memory": false,
            "enable_ask_user_question_tool_user_config": true,
            "enable_init_command_user_config": false,
            "enable_chat_memory_user_config": false,
            "enable_cloud_memory_client_config": false,
            "disable_exit_plan_mode_tool": true,
            "visible_session_ids": Value::Null,
            "hooks_configured": false
        },
        "skill_list": [],
        "skill_list_changed": false,
        "access_type": 0,
        "is_remote_req": false,
        "mcp_folder_base_path": "",
        "enable_decouple_model_extra_config": true,
        "history_message_limit": 600,
        "raw_rules": raw_rules
    });
    if let (Some(dst), Value::Object(src)) = (body.as_object_mut(), extra_body) {
        dst.extend(src);
    }
    if !effort.is_empty() {
        body["reasoning_effort_level"] = json!(effort);
    }
    Ok(body)
}
