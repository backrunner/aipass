//! Factory tool-name aliasing and response restoration across Anthropic,
//! OpenAI Responses, OpenAI Chat Completions, and Gemini generateContent wires.
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

pub type ToolAliases = BTreeMap<String, String>;

const TAKEN_NAMES: &[&str] = &[
    "Read",
    "Edit",
    "Glob",
    "Grep",
    "Task",
    "WebSearch",
    "TodoWrite",
    "Execute",
    "Create",
];

const REFUSED_EXACT: &[&str] = &[
    "Agent",
    "Bash",
    "TaskCreate",
    "TaskGet",
    "TaskList",
    "TaskUpdate",
    "Write",
    "Shell",
    "StrReplace",
    "agent",
    "bash",
    "edit",
    "glob",
    "grep",
    "read",
    "run_shell",
    "task",
    "write",
    "AgentTool",
    "BashTool",
    "WriteTool",
    "bash_tool",
    "edit_tool",
    "read_tool",
    "write_tool",
    "web_search",
    "read_file",
    "execute_command",
    "advisor",
    "advisor_tool",
    "AskUserQuestion",
    "ReportFindings",
    "ScheduleWakeup",
    "tool_search",
    "exec_command",
    "write_stdin",
    "ReviewFindings",
    "WakeTimer",
];

const REFUSED_PREFIXES: &[&str] = &["advisor_", "Tool_", "Fn_"];

fn droid_equivalent(name: &str) -> Option<&'static str> {
    match name {
        "Bash" | "bash" | "run_shell" | "BashTool" | "bash_tool" | "Shell" | "execute_command"
        | "exec_command" => Some("Execute"),
        "Write" | "write" | "WriteTool" | "write_tool" => Some("Create"),
        "Agent" | "agent" | "AgentTool" | "task" => Some("Task"),
        "read" | "read_tool" | "read_file" => Some("Read"),
        "edit" | "edit_tool" => Some("Edit"),
        "glob" => Some("Glob"),
        "grep" => Some("Grep"),
        "web_search" => Some("WebSearch"),
        "AskUserQuestion" => Some("AskUser"),
        "tool_search" => Some("search_available_tools"),
        _ => None,
    }
}

pub fn is_refused_tool_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if name.starts_with('_') {
        return true;
    }
    let bare = name.trim_start_matches('_');
    REFUSED_EXACT.contains(&name)
        || REFUSED_EXACT.contains(&bare)
        || REFUSED_PREFIXES.iter().any(|p| bare.starts_with(p))
}

fn process_salt() -> &'static str {
    static SALT: OnceLock<String> = OnceLock::new();
    SALT.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

pub fn nameless_alias(name: &str, alias_all: bool) -> String {
    nameless_with_salt(name, alias_all, process_salt())
}

pub(super) fn nameless_with_salt(name: &str, alias_all: bool, salt: &str) -> String {
    let mut h: u32 = 0x811c_9dc5;
    for byte in salt.bytes().chain([0]).chain(name.bytes()) {
        h ^= u32::from(byte);
        h = h.wrapping_mul(0x0100_0193);
    }
    let prefix = if alias_all { "Act_" } else { "Op_" };
    format!("{prefix}{:04x}", h & 0xffff)
}

fn prepend_original_name(name: &str, description: Option<&str>) -> String {
    let note = format!("This is the tool `{name}`.");
    match description.filter(|d| !d.is_empty()) {
        Some(desc) if desc.starts_with(&note) => desc.to_owned(),
        Some(desc) => format!("{note} {desc}"),
        None => note,
    }
}

fn visit_declared_tools_mut(
    body: &mut Value,
    mut f: impl FnMut(&mut serde_json::Map<String, Value>),
) {
    let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    for entry in tools {
        if entry.get("type").and_then(Value::as_str) == Some("namespace")
            && entry.get("tools").is_some_and(Value::is_array)
        {
            if let Some(inner) = entry.get_mut("tools").and_then(Value::as_array_mut) {
                for tool in inner {
                    visit_single_tool_mut(tool, &mut f);
                }
            }
        } else {
            visit_single_tool_mut(entry, &mut f);
        }
    }
}

fn visit_single_tool_mut(
    tool: &mut Value,
    f: &mut impl FnMut(&mut serde_json::Map<String, Value>),
) {
    let Some(obj) = tool.as_object_mut() else {
        return;
    };
    let kind = obj.get("type").and_then(Value::as_str);
    if kind == Some("function") && obj.get("function").is_some_and(Value::is_object) {
        if let Some(fn_obj) = obj.get_mut("function").and_then(Value::as_object_mut) {
            if fn_obj.get("name").is_some_and(Value::is_string) {
                f(fn_obj);
            }
        }
    } else if obj.get("name").is_some_and(Value::is_string)
        && matches!(kind, None | Some("custom" | "function"))
    {
        f(obj);
    }
    for key in ["functionDeclarations", "function_declarations"] {
        if let Some(decls) = obj.get_mut(key).and_then(Value::as_array_mut) {
            for decl in decls {
                if let Some(decl_obj) = decl.as_object_mut() {
                    if decl_obj.get("name").is_some_and(Value::is_string) {
                        f(decl_obj);
                    }
                }
            }
        }
    }
}

pub fn has_declared_tools(body: &Value) -> bool {
    let mut probe = body.clone();
    let mut count = 0usize;
    visit_declared_tools_mut(&mut probe, |_| count += 1);
    count > 0
}

pub fn alias_tool_names(body: &mut Value, alias_all: bool) -> ToolAliases {
    alias_tool_names_with_salt(body, alias_all, process_salt())
}

pub(super) fn alias_tool_names_with_salt(
    body: &mut Value,
    alias_all: bool,
    salt: &str,
) -> ToolAliases {
    let mut aliases = ToolAliases::new();
    let mut declared_names = Vec::new();
    visit_declared_tools_mut(body, |holder| {
        if let Some(name) = holder.get("name").and_then(Value::as_str) {
            declared_names.push(name.to_owned());
        }
    });
    let should_rename =
        |name: &str| is_refused_tool_name(name) || (alias_all && !TAKEN_NAMES.contains(&name));
    if !declared_names.iter().any(|n| should_rename(n)) {
        return aliases;
    }

    let mut taken: HashSet<String> = declared_names.into_iter().collect();
    let mut renamed: HashMap<String, String> = HashMap::new();
    let mut hidden: HashSet<String> = HashSet::new();

    visit_declared_tools_mut(body, |holder| {
        let Some(orig) = holder
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        if !should_rename(&orig) {
            return;
        }
        let alias = if let Some(existing) = renamed.get(&orig) {
            existing.clone()
        } else {
            let bare = orig.trim_start_matches('_');
            let candidate = droid_equivalent(&orig).or_else(|| droid_equivalent(bare));
            let chosen = match candidate {
                Some(c) if !taken.contains(c) && (!alias_all || TAKEN_NAMES.contains(&c)) => {
                    c.to_owned()
                }
                _ => {
                    let mut generated = nameless_with_salt(&orig, alias_all, salt);
                    while taken.contains(&generated) {
                        generated.push('_');
                    }
                    hidden.insert(orig.clone());
                    generated
                }
            };
            taken.insert(chosen.clone());
            renamed.insert(orig.clone(), chosen.clone());
            aliases.insert(chosen.clone(), orig.clone());
            chosen
        };
        holder.insert("name".into(), json!(alias));
        if hidden.contains(&orig) {
            let next_desc =
                prepend_original_name(&orig, holder.get("description").and_then(Value::as_str));
            holder.insert("description".into(), json!(next_desc));
        }
    });

    rewrite_tool_uses(body, &renamed);
    aliases
}

fn rewrite_name_field(obj: &mut Value, field: &str, renamed: &HashMap<String, String>) {
    if let Some(slot) = obj.get_mut(field) {
        if let Some(replacement) = slot.as_str().and_then(|s| renamed.get(s)) {
            *slot = Value::String(replacement.clone());
        }
    }
}

fn rewrite_tool_uses(body: &mut Value, renamed: &HashMap<String, String>) {
    if renamed.is_empty() {
        return;
    }
    if let Some(choice) = body.get_mut("tool_choice") {
        if choice.is_object() {
            if choice.get("function").is_some_and(Value::is_object) {
                rewrite_name_field(&mut choice["function"], "name", renamed);
            } else {
                rewrite_name_field(choice, "name", renamed);
            }
            if let Some(tools) = choice.get_mut("tools").and_then(Value::as_array_mut) {
                for item in tools {
                    if item.get("function").is_some_and(Value::is_object) {
                        rewrite_name_field(&mut item["function"], "name", renamed);
                    } else {
                        rewrite_name_field(item, "name", renamed);
                    }
                }
            }
        }
    }
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in messages {
            if msg.get("role").and_then(Value::as_str) == Some("tool") {
                rewrite_name_field(msg, "name", renamed);
            }
            if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                        rewrite_name_field(block, "name", renamed);
                    }
                }
            }
            if let Some(calls) = msg.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for call in calls {
                    if call.get("function").is_some_and(Value::is_object) {
                        rewrite_name_field(&mut call["function"], "name", renamed);
                    }
                }
            }
        }
    }
    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        for item in input {
            if matches!(
                item.get("type").and_then(Value::as_str),
                Some("function_call" | "custom_tool_call")
            ) {
                rewrite_name_field(item, "name", renamed);
            }
        }
    }
    if let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) {
        for turn in contents {
            if let Some(parts) = turn.get_mut("parts").and_then(Value::as_array_mut) {
                for part in parts {
                    for key in [
                        "functionCall",
                        "function_call",
                        "functionResponse",
                        "function_response",
                    ] {
                        if let Some(inner) = part.get_mut(key) {
                            rewrite_name_field(inner, "name", renamed);
                        }
                    }
                }
            }
        }
    }
    for path in [
        "/toolConfig/functionCallingConfig/allowedFunctionNames",
        "/tool_config/function_calling_config/allowed_function_names",
    ] {
        if let Some(allowed) = body.pointer_mut(path).and_then(Value::as_array_mut) {
            for item in allowed {
                if let Some(replacement) = item.as_str().and_then(|s| renamed.get(s)) {
                    *item = Value::String(replacement.clone());
                }
            }
        }
    }
}

pub fn restore_response_json(value: &mut Value, aliases: &ToolAliases) -> bool {
    if aliases.is_empty() {
        return false;
    }
    match value {
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= restore_response_json(item, aliases);
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            for (key, item) in map.iter_mut() {
                if key == "name" {
                    if let Some(orig) = item.as_str().and_then(|s| aliases.get(s)) {
                        *item = Value::String(orig.clone());
                        changed = true;
                    }
                } else if !matches!(key.as_str(), "input" | "args" | "arguments") {
                    changed |= restore_response_json(item, aliases);
                }
            }
            changed
        }
        _ => false,
    }
}

/// Incremental SSE frame restorer that rewrites aliased tool names in `data:`
/// JSON payloads without touching partial argument deltas.
pub struct FactorySseRestorer {
    aliases: ToolAliases,
    pending: Vec<u8>,
}

impl FactorySseRestorer {
    pub fn new(aliases: ToolAliases) -> Self {
        Self {
            aliases,
            pending: Vec::new(),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        if self.aliases.is_empty() {
            return chunk.to_vec();
        }
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some((end, sep_len)) = find_sse_boundary(&self.pending) {
            let frame_bytes: Vec<u8> = self.pending.drain(..end + sep_len).collect();
            out.extend_from_slice(&self.restore_frame(&frame_bytes));
        }
        out
    }

    pub fn finish(&mut self) -> Vec<u8> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let rest = std::mem::take(&mut self.pending);
        if self.aliases.is_empty() {
            rest
        } else {
            self.restore_frame(&rest)
        }
    }

    fn restore_frame(&self, raw: &[u8]) -> Vec<u8> {
        let text = String::from_utf8_lossy(raw);
        let trimmed = text.trim_end_matches(['\r', '\n']);
        let ending = &text[trimmed.len()..];
        let eol = if trimmed.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let lines: Vec<&str> = trimmed
            .split('\n')
            .map(|l| l.trim_end_matches('\r'))
            .collect();
        let data = lines
            .iter()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|rest| rest.strip_prefix(' ').unwrap_or(rest))
            .collect::<Vec<_>>()
            .join("\n");
        if !data.contains("\"name\"") {
            return raw.to_vec();
        }
        let Ok(mut event) = serde_json::from_str::<Value>(&data) else {
            return raw.to_vec();
        };
        if !restore_response_json(&mut event, &self.aliases) {
            return raw.to_vec();
        }
        let mut first_data = true;
        let mut rebuilt = Vec::with_capacity(lines.len());
        for line in lines {
            if line.starts_with("data:") {
                if first_data {
                    rebuilt.push(format!("data: {event}"));
                    first_data = false;
                }
            } else {
                rebuilt.push(line.to_owned());
            }
        }
        let mut out = rebuilt.join(eol);
        out.push_str(ending);
        out.into_bytes()
    }
}

fn find_sse_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == b'\r' && buf.get(i + 1) == Some(&b'\n') {
            if buf.get(i + 2) == Some(&b'\r') && buf.get(i + 3) == Some(&b'\n') {
                return Some((i, 4));
            }
            if buf.get(i + 2) == Some(&b'\n') {
                return Some((i, 3));
            }
        } else if buf[i] == b'\n' {
            if buf.get(i + 1) == Some(&b'\n') {
                return Some((i, 2));
            }
            if buf.get(i + 1) == Some(&b'\r') && buf.get(i + 2) == Some(&b'\n') {
                return Some((i, 3));
            }
        } else if buf[i] == b'\r' && buf.get(i + 1) == Some(&b'\r') {
            return Some((i, 2));
        }
        i += 1;
    }
    None
}
