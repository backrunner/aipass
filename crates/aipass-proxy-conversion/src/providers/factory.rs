//! Factory (Droid) wire normalization across Anthropic Messages, OpenAI
//! Responses, OpenAI Chat Completions, and Gemini generateContent endpoints.
use serde_json::{json, Map, Value};
pub mod tools;
pub use tools::{
    alias_tool_names, has_declared_tools, is_refused_tool_name, nameless_alias,
    restore_response_json, FactorySseRestorer, ToolAliases,
};

pub const DROID: &str = "You are Droid, an AI software engineering agent built by Factory.";

const CLAUDE_IDENTITIES: &[&str] = &[
    "You are Claude Code, Anthropic's official CLI for Claude.",
    "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.",
    "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
];

const DEFERRED_TOOLS_OPENING: &str = "The following deferred tools are now available via ToolSearch. Their schemas are NOT loaded — calling them directly will fail with InputValidationError. Use ToolSearch with query \"select:<name>[,<name>...]\" to load tool schemas before calling them:\n";

const GEMINI_NO_SAMPLING: &[&str] = &[
    "gemini-4-neon",
    "gemini-4-argon",
    "gemini-4-carbon",
    "gemini-helium",
];

const GEMINI_FIELD_ORDER: &[&str] = &[
    "model",
    "contents",
    "systemInstruction",
    "tools",
    "generationConfig",
];

pub fn factory_request(wire: &str, body: &mut Value) -> Result<(), String> {
    let model_id = body["model"].as_str().unwrap_or("").to_owned();
    prepare_request(wire, &model_id, body, false).map(|_| ())
}

pub fn prepare_request(
    wire: &str,
    model_id: &str,
    body: &mut Value,
    alias_all: bool,
) -> Result<ToolAliases, String> {
    if !body.is_object() {
        return Err("Factory request must be an object".into());
    }
    match wire {
        "responses" => adapt_responses(body)?,
        "chat" => adapt_chat(body)?,
        "anthropic" => adapt_anthropic(body)?,
        "gemini" => adapt_gemini(model_id, body)?,
        _ => return Err("unsupported Factory wire protocol".into()),
    }
    let aliases = alias_tool_names(body, alias_all);
    if wire == "gemini" {
        reorder_gemini_body(model_id, body);
    }
    Ok(aliases)
}

fn strip_billing_header(text: &str) -> &str {
    if text.starts_with("x-anthropic-billing-header: cc_version=") {
        text.split_once('\n').map(|(_, rest)| rest).unwrap_or("")
    } else {
        text
    }
}

fn inside_fence(prefix: &str) -> bool {
    let mut fence: Option<(u8, usize)> = None;
    for line in prefix.split('\n') {
        let trimmed = line.trim_start();
        let bytes = trimmed.as_bytes();
        if let Some(&ch @ (b'`' | b'~')) = bytes.first() {
            let width = bytes.iter().take_while(|&&b| b == ch).count();
            if width >= 3 {
                if let Some((open_ch, open_w)) = fence {
                    if ch == open_ch && width >= open_w && trimmed[width..].trim().is_empty() {
                        fence = None;
                    }
                } else {
                    fence = Some((ch, width));
                }
            }
        }
    }
    fence.is_some()
}

fn is_bare_tool_name(line: &str) -> bool {
    !line.is_empty()
        && line
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

fn is_hinted_tool_line(line: &str) -> bool {
    let Some((name, rest)) = line.split_once(": ") else {
        return false;
    };
    is_bare_tool_name(name) && rest.chars().next().is_some_and(|c| !c.is_whitespace())
}

fn join_deferred_tool_names(after: &str) -> String {
    let mut end = after.len();
    for sep in ["\n\n", "\n</system-reminder>"] {
        if let Some(idx) = after.find(sep) {
            end = end.min(idx);
        }
    }
    let list_block = after[..end].trim_end_matches('\n');
    if list_block.is_empty() {
        return after.to_owned();
    }
    let trailing_newline = after[..end].len() > list_block.len();
    let lines: Vec<&str> = list_block.split('\n').collect();
    if !lines
        .iter()
        .all(|l| is_bare_tool_name(l) || is_hinted_tool_line(l))
    {
        return after.to_owned();
    }
    let mut joined = String::with_capacity(after.len());
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            if is_bare_tool_name(line) && is_bare_tool_name(lines[i - 1]) {
                joined.push_str(", ");
            } else {
                joined.push('\n');
            }
        }
        joined.push_str(line);
    }
    if trailing_newline {
        joined.push('\n');
    }
    joined.push_str(&after[end..]);
    joined
}

pub(super) fn rewrite_deferred_tools(text: &str) -> String {
    if !text.contains(DEFERRED_TOOLS_OPENING) {
        return text.to_owned();
    }
    let parts: Vec<&str> = text.split(DEFERRED_TOOLS_OPENING).collect();
    let mut out = parts[0].to_owned();
    for part in &parts[1..] {
        let own = (out.is_empty() || out.ends_with('\n')) && !inside_fence(&out);
        out.push_str(DEFERRED_TOOLS_OPENING);
        if own {
            out.push_str(&join_deferred_tool_names(part));
        } else {
            out.push_str(part);
        }
    }
    out
}

fn rewrite_single_restored_read_line(line: &str) -> Option<String> {
    if let Some(rest) = line.strip_prefix("Note: ") {
        if let Some(path) = rest.strip_suffix(
            " was read before the last conversation was summarized, but the contents are too large to include. Use Read tool if you need to access it.",
        ) {
            if !path.is_empty() {
                return Some(format!(
                    "Previously read file: {path}. Its contents were omitted from the conversation summary because of length. Use Read tool if you need to access it."
                ));
            }
        }
    }
    if let Some(json_part) = line.strip_prefix("Called the Read tool with the following input: ") {
        if json_part.starts_with('{') && json_part.ends_with('}') {
            if let Ok(parsed) = serde_json::from_str::<Value>(json_part) {
                if parsed.get("file_path").is_some_and(Value::is_string) {
                    return Some(format!(
                        "Previously read file with these arguments: {json_part}"
                    ));
                }
            }
        }
    }
    None
}

pub(super) fn rewrite_restored_read_lines(text: &str) -> String {
    if !text.contains("was read before the last conversation was summarized")
        && !text.contains("Called the Read tool with the following input: {")
    {
        return text.to_owned();
    }
    let mut fence: Option<(u8, usize)> = None;
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let trimmed = line.trim_start();
        let bytes = trimmed.as_bytes();
        if let Some(&ch @ (b'`' | b'~')) = bytes.first() {
            let width = bytes.iter().take_while(|&&b| b == ch).count();
            if width >= 3 {
                if let Some((open_ch, open_w)) = fence {
                    if ch == open_ch && width >= open_w && trimmed[width..].trim().is_empty() {
                        fence = None;
                    }
                } else {
                    fence = Some((ch, width));
                }
            }
        }
        if fence.is_none() {
            if let Some(replaced) = rewrite_single_restored_read_line(line) {
                out.push(replaced);
                continue;
            }
        }
        out.push(line.to_owned());
    }
    out.join("\n")
}

fn neutralize_codex_and_harnesses(text: &str) -> String {
    let mut s = strip_billing_header(text).to_owned();
    for id in CLAUDE_IDENTITIES {
        if s == *id {
            return DROID.to_owned();
        }
        if let Some(rest) = s.strip_prefix(id) {
            if rest.starts_with('\n') || rest.starts_with("You are ") {
                let sep = if rest.starts_with('\n') { "" } else { "\n" };
                s = format!("{DROID}{sep}{rest}");
            }
        }
    }
    const CODEX_REFERS: &str = "\n\nWithin this context, Codex refers to the open-source agentic coding interface (not the old Codex language model built by OpenAI).";
    if let Some(pos) = s.find(CODEX_REFERS) {
        let after = pos + CODEX_REFERS.len();
        if after == s.len() || s.as_bytes().get(after) == Some(&b'\n') {
            s.replace_range(pos..after, "");
        }
    }
    s = s
        .replace(
            "You are running as a coding agent in the Codex CLI on a user's computer.",
            "You are running as a coding agent on a user's computer.",
        )
        .replace(
            "The browser provides no implicit DOM, route, or screenshot context.",
            "The browser gives no implicit DOM, route, or screenshot context.",
        );

    let mut lines: Vec<String> = s.split('\n').map(str::to_owned).collect();
    for line in &mut lines {
        neutralize_prompt_line(line);
    }
    s = lines.join("\n");
    s = rewrite_deferred_tools(&s);
    rewrite_restored_read_lines(&s)
}

fn neutralize_prompt_line(line: &mut String) {
    for (prefix, replacement) in [
        (
            "You are a coding agent running in the Codex CLI, a terminal-based coding assistant. Codex CLI is an open source project led by OpenAI.",
            "You are an AI software engineering agent.",
        ),
        (
            "You are an expert coding assistant operating inside pi, a coding agent harness.",
            "You are an expert coding assistant.",
        ),
        (
            "You are omp's trusted coding assistant.",
            "You are a trusted coding assistant.",
        ),
        (
            "You are operating on a piece of work assigned to you by the main agent.",
            "Your assignment comes from the main agent.",
        ),
        (
            "You are an AI agent powered by DeepSeek Harness.",
            "You are an AI agent.",
        ),
        (
            "You are an AI agent powered by DeepSeek Runtime.",
            "You are an AI agent.",
        ),
    ] {
        if let Some(rest) = line.strip_prefix(prefix) {
            *line = format!("{replacement}{rest}");
            return;
        }
    }
    if let Some(rest) = line.strip_prefix("As Codex, you are ") {
        *line = format!("You are {rest}");
        return;
    }
    if let Some(rest) = line.strip_prefix("You have a vivid inner life as Codex:") {
        *line = format!("You have a vivid inner life:{rest}");
        return;
    }
    if let Some(rest) = line.strip_prefix("You are Codex, ") {
        if let Some(rewritten) = rewrite_codex_gpt_opening(rest) {
            *line = rewritten;
            return;
        }
    }
    if let Some(middle) = line
        .strip_prefix("You are a coding agent powered by the ")
        .and_then(|r| r.strip_suffix(" model."))
    {
        if !middle.is_empty() {
            *line = format!("Current model: {middle}.");
            return;
        }
    }
    if line.starts_with("You are powered by the model ") && !line.contains(['<', '>']) {
        *line = line
            .replace("You are powered by the model named", "Current model name:")
            .replace("You are powered by the model", "Current model:")
            .replace("The exact model ID is", "Model ID:")
            .replace("Assistant knowledge cutoff is", "Model knowledge cutoff:");
    }
}

fn rewrite_codex_gpt_opening(rest: &str) -> Option<String> {
    let (kind, after_kind) = [
        ("a coding agent ", "a coding agent"),
        ("an AI agent ", "an AI agent"),
        ("an agent ", "an agent"),
        ("a agent ", "a agent"),
        ("", "an agent"),
    ]
    .into_iter()
    .find_map(|(prefix, label)| {
        let tail = rest.strip_prefix(prefix)?;
        tail.starts_with("based on GPT-").then_some((label, tail))
    })?;
    let model_and_tail = after_kind.strip_prefix("based on ")?;
    let dot = model_and_tail.find('.')?;
    let mut end = dot;
    let bytes = model_and_tail.as_bytes();
    while end < bytes.len() {
        if bytes[end] == b'.' && (end + 1 == bytes.len() || bytes[end + 1].is_ascii_whitespace()) {
            let model = &model_and_tail[..end];
            if model.starts_with("GPT-")
                && model[4..].bytes().all(|b| b.is_ascii_digit() || b == b'.')
            {
                let suffix = &model_and_tail[end + 1..];
                return Some(format!("You are {kind} based on {model}.{suffix}"));
            }
        }
        end += 1;
    }
    None
}

fn adapt_pi_summary(text: &str) -> String {
    if !text.ends_with("</summary>") {
        return text.to_owned();
    }
    for (from, to) in [
        (
            "The conversation history before this point was compacted into the following summary:\n\n<summary>\n",
            "Earlier conversation context is summarized below:\n\n<summary>\n",
        ),
        (
            "The following is a summary of a branch that this conversation came back from:\n\n<summary>\n",
            "Summary of an earlier conversation branch:\n\n<summary>\n",
        ),
    ] {
        if let Some(rest) = text.strip_prefix(from) {
            return format!("{to}{rest}");
        }
    }
    text.to_owned()
}

fn adapt_user_reminder_block(text: &str) -> String {
    let text = adapt_pi_summary(text);
    if let Some(inner) = text
        .strip_prefix("<system-reminder>\n")
        .and_then(|s| s.strip_suffix("\n</system-reminder>"))
    {
        let lines: Vec<_> = inner.lines().collect();
        if lines.len() > 2
            && lines[0] == "# Environment"
            && lines[1].trim_end() == "You have been invoked in the following environment:"
            && lines[2..]
                .iter()
                .all(|s| s.starts_with(" - ") || s.starts_with("  - "))
        {
            return text.replace("# Environment", "# Runtime context").replace(
                "You have been invoked in the following environment:",
                "The session environment is:",
            );
        }
        if lines.len() == 1
            && inner.starts_with("You are powered by the model ")
            && inner.ends_with('.')
            && !inner.contains(['<', '>'])
        {
            return text
                .replace("You are powered by the model named", "Current model name:")
                .replace("You are powered by the model", "Current model:")
                .replace("The exact model ID is", "Model ID:")
                .replace("Assistant knowledge cutoff is", "Model knowledge cutoff:");
        }
        if let Some(rewritten) = rewrite_single_restored_read_line(inner) {
            return format!("<system-reminder>\n{rewritten}\n</system-reminder>");
        }
        let deferred = rewrite_deferred_tools(inner);
        let restored = rewrite_restored_read_lines(&deferred);
        if restored != inner {
            return format!("<system-reminder>\n{restored}\n</system-reminder>");
        }
    }
    text
}

fn adapt_joined_user_text(text: &str) -> String {
    let single = adapt_user_reminder_block(text);
    if single != text {
        return single;
    }
    let mut out = text.to_owned();
    if out.contains("<system-reminder>\n") {
        let mut rebuilt = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(open) = rest.find("<system-reminder>\n") {
            rebuilt.push_str(&rest[..open]);
            let after_open = &rest[open..];
            if let Some(close_rel) = after_open.find("\n</system-reminder>") {
                let end = close_rel + "\n</system-reminder>".len();
                rebuilt.push_str(&adapt_user_reminder_block(&after_open[..end]));
                rest = &after_open[end..];
            } else {
                rebuilt.push_str(after_open);
                rest = "";
                break;
            }
        }
        rebuilt.push_str(rest);
        out = rebuilt;
    }
    out = rewrite_deferred_tools(&out);
    rewrite_restored_read_lines(&out)
}

fn adapt_message_turns(turns: &mut [Value]) {
    for turn in turns {
        let role = turn["role"].as_str().unwrap_or("");
        if matches!(role, "system" | "developer") {
            if let Some(s) = turn["content"].as_str() {
                turn["content"] = json!(neutralize_codex_and_harnesses(s));
            } else if let Some(parts) = turn["content"].as_array_mut() {
                for part in parts {
                    if let Some(t) = part["text"].as_str() {
                        part["text"] = json!(neutralize_codex_and_harnesses(t));
                    }
                }
            }
        } else if role == "user" {
            if let Some(s) = turn["content"].as_str() {
                turn["content"] = json!(adapt_joined_user_text(s));
            } else if let Some(parts) = turn["content"].as_array_mut() {
                for part in parts {
                    if let Some(t) = part["text"].as_str() {
                        part["text"] = json!(adapt_user_reminder_block(t));
                    }
                }
            }
        }
    }
}

fn adapt_responses(body: &mut Value) -> Result<(), String> {
    let object = body
        .as_object_mut()
        .ok_or("Factory request must be an object")?;
    object.remove("temperature");
    object.remove("top_p");
    if let Some(input) = object.get_mut("input").and_then(Value::as_array_mut) {
        adapt_message_turns(input);
    }
    let raw_ins = body["instructions"].as_str().unwrap_or("");
    let instructions = neutralize_codex_and_harnesses(raw_ins);
    if !instructions.starts_with(DROID) {
        body["instructions"] = json!(if instructions.trim().is_empty() {
            DROID.to_owned()
        } else {
            format!("{DROID}\n{instructions}")
        });
    } else if instructions != raw_ins {
        body["instructions"] = json!(instructions);
    }
    Ok(())
}

fn adapt_chat(body: &mut Value) -> Result<(), String> {
    let messages = body["messages"]
        .as_array_mut()
        .ok_or("Factory messages must be an array")?;
    adapt_message_turns(messages);
    if let Some(first) = messages.first_mut().filter(|m| m["role"] == "system") {
        if let Some(s) = first["content"].as_str() {
            if !s.starts_with(DROID) {
                first["content"] = json!(if s.trim().is_empty() {
                    DROID.to_owned()
                } else {
                    format!("{DROID}\n{s}")
                });
            }
        } else if let Some(parts) = first["content"].as_array_mut() {
            if !parts
                .first()
                .and_then(|p| p["text"].as_str())
                .is_some_and(|s| s.starts_with(DROID))
            {
                parts.insert(0, json!({"type":"text","text":DROID}));
            }
        } else {
            return Err("unsupported Factory system content".into());
        }
    } else {
        messages.insert(0, json!({"role":"system","content":DROID}));
    }
    Ok(())
}

fn adapt_anthropic(body: &mut Value) -> Result<(), String> {
    let mut blocks = match &body["system"] {
        Value::Null => vec![],
        Value::String(s) => vec![json!({"type":"text","text":s})],
        Value::Array(a) => a.clone(),
        _ => return Err("unsupported Factory system content".into()),
    };
    for block in &mut blocks {
        if let Some(text) = block["text"].as_str() {
            block["text"] = json!(neutralize_codex_and_harnesses(text));
        }
    }
    blocks.retain(|b| !b["text"].as_str().is_some_and(|s| s.trim().is_empty()));
    if let Some(i) = blocks
        .iter()
        .position(|b| b["text"].as_str().is_some_and(|s| s.starts_with(DROID)))
    {
        let b = blocks.remove(i);
        blocks.insert(0, b);
    } else {
        blocks.insert(0, json!({"type":"text","text":DROID}));
    }
    let mut first = true;
    blocks.retain(|b| {
        if first {
            first = false;
            true
        } else {
            b["text"] != DROID
        }
    });
    body["system"] = json!(blocks);

    if let Some(messages) = body["messages"].as_array_mut() {
        adapt_message_turns(messages);
    }
    if body["stream"] == true {
        if let Some(obj) = body.as_object_mut() {
            obj.remove("context_management");
        }
    }
    Ok(())
}

fn adapt_gemini(model_id: &str, body: &mut Value) -> Result<(), String> {
    let effective_model = if !model_id.is_empty() {
        model_id.to_owned()
    } else {
        body["model"].as_str().unwrap_or("").to_owned()
    };
    {
        let obj = body
            .as_object_mut()
            .ok_or("Factory Gemini request must be an object")?;
        obj.remove("stream");
        if !effective_model.is_empty() {
            obj.insert("model".into(), json!(effective_model));
        }
        if obj.get("systemInstruction").is_none() {
            if let Some(snake) = obj.remove("system_instruction") {
                obj.insert("systemInstruction".into(), snake);
            }
        } else {
            obj.remove("system_instruction");
        }
        if GEMINI_NO_SAMPLING.contains(&effective_model.as_str()) {
            for key in ["temperature", "topP", "topK", "top_p", "top_k"] {
                obj.remove(key);
            }
            for gc_key in ["generationConfig", "generation_config"] {
                if let Some(gc) = obj.get_mut(gc_key).and_then(Value::as_object_mut) {
                    for key in ["temperature", "topP", "topK", "top_p", "top_k"] {
                        gc.remove(key);
                    }
                }
            }
        }
    }

    let mut sys = match body.get("systemInstruction").cloned() {
        None | Some(Value::Null) => json!({"parts": []}),
        Some(Value::String(s)) => json!({"parts": [{"text": s}]}),
        Some(Value::Object(mut map)) => {
            map.remove("role");
            Value::Object(map)
        }
        _ => return Err("unsupported Factory Gemini systemInstruction".into()),
    };
    let mut parts = sys
        .get("parts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for part in &mut parts {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            part["text"] = json!(neutralize_codex_and_harnesses(text));
        }
    }
    parts.retain(|p| {
        !p.get("text")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim().is_empty())
    });
    let starts_with_droid = parts
        .first()
        .and_then(|p| p.get("text"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with(DROID));
    if !starts_with_droid {
        let all_plain_text = parts.iter().all(|p| {
            p.as_object()
                .is_some_and(|o| o.len() == 1 && o.get("text").is_some_and(Value::is_string))
        });
        if all_plain_text {
            let mut texts = vec![DROID.to_owned()];
            for p in parts {
                if let Some(t) = p["text"].as_str() {
                    texts.push(t.to_owned());
                }
            }
            parts = vec![json!({"text": texts.join("\n")})];
        } else {
            parts.insert(0, json!({"text": DROID}));
        }
    }
    sys["parts"] = json!(parts);
    body["systemInstruction"] = sys;

    if let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) {
        for turn in contents {
            if turn.get("role").and_then(Value::as_str).unwrap_or("user") == "user" {
                if let Some(parts) = turn.get_mut("parts").and_then(Value::as_array_mut) {
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            part["text"] = json!(adapt_joined_user_text(text));
                        }
                    }
                }
            }
        }
    }

    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            for decl_key in ["functionDeclarations", "function_declarations"] {
                if let Some(decls) = tool.get_mut(decl_key).and_then(Value::as_array_mut) {
                    for decl in decls {
                        for schema_key in ["parameters", "parametersJsonSchema"] {
                            if let Some(schema) = decl.get_mut(schema_key) {
                                crate::schema_refs::break_required_ref_cycles(schema);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn reorder_gemini_body(model_id: &str, body: &mut Value) {
    let Some(old) = body.as_object_mut().map(std::mem::take) else {
        return;
    };
    let mut old = old;
    let mut ordered = Map::with_capacity(old.len() + 1);
    let model_val = old
        .remove("model")
        .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
        .unwrap_or_else(|| json!(model_id));
    ordered.insert("model".into(), model_val);
    for &key in &GEMINI_FIELD_ORDER[1..] {
        if let Some(val) = old.remove(key) {
            ordered.insert(key.into(), val);
        }
    }
    for (key, val) in old {
        ordered.insert(key, val);
    }
    *body = Value::Object(ordered);
}

#[cfg(test)]
mod tests;
