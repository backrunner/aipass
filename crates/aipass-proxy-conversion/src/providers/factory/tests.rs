use super::tools::alias_tool_names_with_salt;
use super::*;
use serde_json::json;

#[test]
fn refused_tools_map_to_droid_equivalents_or_salted_aliases_and_restore_cleanly() {
    let mut body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"name": "Bash"}},
                    {"type": "tool_use", "id": "t2", "name": "TaskCreate", "input": {"title": "work"}}
                ]
            }
        ],
        "tool_choice": {"type": "tool", "name": "Bash"},
        "tools": [
            {"name": "Bash", "description": "Run shell", "input_schema": {"type": "object"}},
            {"name": "Write", "description": "Write file", "input_schema": {"type": "object"}},
            {"name": "TaskCreate", "description": "Track task", "input_schema": {"type": "object"}},
            {"name": "tool_search", "description": "Find tool", "input_schema": {"type": "object"}},
            {"name": "web_search_20250305", "type": "web_search_20250305"}
        ]
    });
    let aliases = alias_tool_names_with_salt(&mut body, false, "test-salt");
    assert_eq!(body["tools"][0]["name"], "Execute");
    assert_eq!(body["tools"][0]["description"], "Run shell");
    assert_eq!(body["tools"][1]["name"], "Create");
    let task_alias = body["tools"][2]["name"].as_str().unwrap().to_owned();
    assert!(task_alias.starts_with("Op_"), "{task_alias}");
    assert_eq!(
        body["tools"][2]["description"],
        "This is the tool `TaskCreate`. Track task"
    );
    assert_eq!(body["tools"][3]["name"], "search_available_tools");
    assert_eq!(body["tools"][4]["name"], "web_search_20250305");
    assert_eq!(body["tool_choice"]["name"], "Execute");
    assert_eq!(body["messages"][0]["content"][0]["name"], "Execute");
    assert_eq!(
        body["messages"][0]["content"][0]["input"]["name"], "Bash",
        "tool arguments must remain untouched"
    );
    assert_eq!(body["messages"][0]["content"][1]["name"], task_alias);

    let mut reply = json!({
        "content": [
            {"type": "tool_use", "id": "u1", "name": "Execute", "input": {"name": "Execute"}},
            {"type": "tool_use", "id": "u2", "name": task_alias, "input": {"title": "done"}}
        ]
    });
    assert!(restore_response_json(&mut reply, &aliases));
    assert_eq!(reply["content"][0]["name"], "Bash");
    assert_eq!(reply["content"][0]["input"]["name"], "Execute");
    assert_eq!(reply["content"][1]["name"], "TaskCreate");
}

#[test]
fn alias_all_retry_leaves_only_taken_names_and_handles_responses_namespaces() {
    let mut body = json!({
        "model": "gpt-5",
        "input": [
            {"type": "function_call", "call_id": "c1", "name": "custom_lookup", "arguments": "{}"}
        ],
        "tools": [
            {"type": "function", "name": "Read", "parameters": {"type": "object"}},
            {
                "type": "namespace",
                "name": "mcp",
                "tools": [
                    {"type": "function", "name": "custom_lookup", "description": "Look up docs"},
                    {"type": "function", "name": "tool_search", "description": "Search"}
                ]
            }
        ]
    });
    let aliases = alias_tool_names_with_salt(&mut body, true, "retry-salt");
    assert_eq!(body["tools"][0]["name"], "Read");
    let lookup_alias = body["tools"][1]["tools"][0]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let search_alias = body["tools"][1]["tools"][1]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(lookup_alias.starts_with("Act_"));
    assert!(search_alias.starts_with("Act_"));
    assert_eq!(body["input"][0]["name"], lookup_alias);

    let sse = format!(
        "event: response.output_item.added\ndata: {}\n\n",
        json!({"type":"response.output_item.added","item":{"type":"function_call","name":lookup_alias,"arguments":"{}"}})
    );
    let mut restorer = FactorySseRestorer::new(aliases);
    let mut out = Vec::new();
    for part in sse.as_bytes().chunks(5) {
        out.extend(restorer.push(part));
    }
    out.extend(restorer.finish());
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("\"name\":\"custom_lookup\""), "{text}");
}

#[test]
fn codex_deferred_tools_and_restored_reads_are_neutralized_across_wires() {
    let prompt = concat!(
        "You are a coding agent running in the Codex CLI, a terminal-based coding assistant. Codex CLI is an open source project led by OpenAI.\n\n",
        "Within this context, Codex refers to the open-source agentic coding interface (not the old Codex language model built by OpenAI).\n",
        "You are Codex, an agent based on GPT-6.\n",
        "The following deferred tools are now available via ToolSearch. Their schemas are NOT loaded — calling them directly will fail with InputValidationError. Use ToolSearch with query \"select:<name>[,<name>...]\" to load tool schemas before calling them:\n",
        "mcp__alpha\n",
        "mcp__beta\n",
        "mcp__gamma: Search docs\n\n",
        "Note: src/main.rs was read before the last conversation was summarized, but the contents are too large to include. Use Read tool if you need to access it.\n",
        "Called the Read tool with the following input: {\"file_path\":\"src/lib.rs\"}"
    );
    let mut responses = json!({"instructions": prompt, "input": "hi"});
    prepare_request("responses", "gpt-5", &mut responses, false).unwrap();
    let adapted = responses["instructions"].as_str().unwrap();
    assert!(adapted.starts_with(DROID));
    assert!(adapted.contains("You are an AI software engineering agent."));
    assert!(!adapted.contains("Within this context, Codex refers"));
    assert!(adapted.contains("You are an agent based on GPT-6."));
    assert!(adapted.contains("mcp__alpha, mcp__beta\nmcp__gamma: Search docs"));
    assert!(adapted.contains("Previously read file: src/main.rs."));
    assert!(adapted
        .contains("Previously read file with these arguments: {\"file_path\":\"src/lib.rs\"}"));
}

#[test]
fn gemini_wire_puts_model_first_strips_restricted_sampling_and_breaks_ref_cycles() {
    let mut gemini = json!({
        "stream": true,
        "generationConfig": {"temperature": 0.7, "topP": 0.9, "topK": 40, "maxOutputTokens": 2048},
        "systemInstruction": {
            "role": "system",
            "parts": [{"text": "You are omp's trusted coding assistant."}]
        },
        "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
        "tools": [{
            "functionDeclarations": [{
                "name": "bash",
                "description": "exec",
                "parameters": {
                    "$defs": {
                        "Node": {
                            "type": "object",
                            "properties": {"next": {"$ref": "#/$defs/Node"}},
                            "required": ["next"]
                        }
                    },
                    "$ref": "#/$defs/Node"
                }
            }]
        }]
    });
    let aliases = prepare_request("gemini", "gemini-4-neon", &mut gemini, false).unwrap();
    assert_eq!(aliases.get("Execute").map(String::as_str), Some("bash"));
    let serialized = serde_json::to_string(&gemini).unwrap();
    assert!(
        serialized.starts_with("{\"model\":\"gemini-4-neon\","),
        "model must serialize first: {serialized}"
    );
    assert!(gemini.get("stream").is_none());
    assert!(gemini["systemInstruction"].get("role").is_none());
    assert!(gemini["systemInstruction"]["parts"][0]["text"]
        .as_str()
        .unwrap()
        .starts_with(DROID));
    assert!(gemini["systemInstruction"]["parts"][0]["text"]
        .as_str()
        .unwrap()
        .contains("You are a trusted coding assistant."));
    assert!(gemini["generationConfig"].get("temperature").is_none());
    assert!(gemini["generationConfig"].get("topP").is_none());
    assert!(gemini["generationConfig"].get("topK").is_none());
    assert_eq!(gemini["generationConfig"]["maxOutputTokens"], 2048);
    let required =
        &gemini["tools"][0]["functionDeclarations"][0]["parameters"]["$defs"]["Node"]["required"];
    assert!(
        required.is_null() || required.as_array().is_some_and(Vec::is_empty),
        "cyclic required $ref must be broken: {required}"
    );
}
