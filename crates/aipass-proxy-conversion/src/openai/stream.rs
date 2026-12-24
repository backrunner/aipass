use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

fn data(raw: &str) -> Result<Option<Value>, ConversionError> {
    let text = raw
        .strip_prefix('\u{feff}')
        .unwrap_or(raw)
        .split(['\r', '\n'])
        .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        return Ok(None);
    }
    if text.trim() == "[DONE]" {
        return Ok(Some(json!("[DONE]")));
    }
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|_| invalid(CC, "invalid stream JSON"))
}

fn event(mut value: Value, sequence: &mut u64) -> String {
    value["sequence_number"] = json!(*sequence);
    *sequence += 1;
    format!("event: {}\ndata: {value}\n\n", string(value.get("type")))
}

fn chunk(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn unique_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "conv_{}_{}",
        crate::response::unix_now(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

#[derive(Default)]
struct PendingChatTool {
    output_index: Option<usize>,
    custom: bool,
    raw_id: String,
    claimed_id: Option<String>,
    name: String,
    buffered_args: String,
}

#[derive(Default)]
pub(crate) struct ChatToResponses {
    id: String,
    model: Value,
    created: Value,
    output: Vec<Value>,
    tools: BTreeMap<u64, PendingChatTool>,
    used_call_ids: HashSet<String>,
    text: Option<usize>,
    reasoning: Option<usize>,
    refusal: Option<usize>,
    usage: crate::UsageAccumulator,
    finish_reason: Option<String>,
    choice: crate::chat::Choice,
    sequence: u64,
    done: bool,
}

impl ChatToResponses {
    fn emit(&mut self, value: Value, out: &mut Vec<String>) {
        out.push(event(value, &mut self.sequence));
    }

    fn start(&mut self, payload: &Value, out: &mut Vec<String>) {
        if !self.id.is_empty() {
            return;
        }
        let source = payload
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(unique_id);
        self.id = crate::response::swap_id_prefix(&source, "chatcmpl-", "resp_");
        self.model = payload["model"].clone();
        self.created = payload
            .get("created")
            .cloned()
            .unwrap_or_else(|| json!(crate::response::unix_now()));
        for kind in ["response.created", "response.in_progress"] {
            self.emit(json!({"type":kind, "response":{"id":self.id, "object":"response", "model":self.model, "created_at":self.created, "status":"in_progress", "output":[]}}), out);
        }
    }

    fn add(&mut self, item: Value, out: &mut Vec<String>) -> usize {
        let index = self.output.len();
        self.emit(
            json!({"type":"response.output_item.added", "output_index":index, "item":item}),
            out,
        );
        self.output.push(item);
        index
    }

    fn text(&mut self, text: &str, thinking: bool, refusal: bool, out: &mut Vec<String>) {
        if text.is_empty() {
            return;
        }
        let slot = if thinking {
            self.reasoning
        } else if refusal {
            self.refusal
        } else {
            self.text
        };
        let index = slot.unwrap_or_else(|| {
            let id = format!("{}_item_{}", self.id, self.output.len());
            let item = if thinking {
                json!({"id":id, "type":"reasoning", "summary":[]})
            } else {
                json!({"id":id, "type":"message", "role":"assistant", "status":"in_progress", "content":[]})
            };
            let index = self.add(item, out);
            let part = if thinking {
                json!({"type":"summary_text", "text":""})
            } else if refusal {
                json!({"type":"refusal", "refusal":""})
            } else {
                json!({"type":"output_text", "text":"", "annotations":[]})
            };
            let kind = if thinking {
                "response.reasoning_summary_part.added"
            } else {
                "response.content_part.added"
            };
            let mut added = json!({"type":kind, "item_id":id, "output_index":index, "part":part});
            added[if thinking { "summary_index" } else { "content_index" }] = json!(0);
            self.emit(added, out);
            self.output[index][if thinking { "summary" } else { "content" }] = json!([part]);
            if thinking {
                self.reasoning = Some(index);
            } else if refusal {
                self.refusal = Some(index);
            } else {
                self.text = Some(index);
            }
            index
        });
        let list = if thinking { "summary" } else { "content" };
        let field = if refusal { "refusal" } else { "text" };
        let previous = string(self.output[index][list][0].get(field));
        self.output[index][list][0][field] = json!(format!("{previous}{text}"));
        let kind = if thinking {
            "response.reasoning_summary_text.delta"
        } else if refusal {
            "response.refusal.delta"
        } else {
            "response.output_text.delta"
        };
        let mut delta = json!({"type":kind, "item_id":self.output[index]["id"], "output_index":index, "delta":text});
        delta[if thinking {
            "summary_index"
        } else {
            "content_index"
        }] = json!(0);
        self.emit(delta, out);
    }

    pub(crate) fn push(&mut self, raw: &str) -> Result<Vec<String>, ConversionError> {
        if self.done {
            return Ok(Vec::new());
        }
        let Some(payload) = data(raw)? else {
            return Ok(Vec::new());
        };
        if payload == "[DONE]" {
            if self.id.is_empty() {
                return Err(invalid(CC, "empty upstream stream"));
            }
            self.finish_reason.get_or_insert_with(|| {
                if self.tools.is_empty() {
                    "stop".into()
                } else {
                    "tool_calls".into()
                }
            });
            return self.finish();
        }
        let mut out = Vec::new();
        self.start(&payload, &mut out);
        if let Some(error) = crate::stream::stream_error(raw, &payload) {
            self.emit(
                json!({"type":"error", "error":error, "message":error["message"]}),
                &mut out,
            );
            self.emit(json!({"type":"response.failed", "response":{"id":self.id, "object":"response", "status":"failed", "error":error, "output":self.output}}), &mut out);
            self.done = true;
            return Ok(out);
        }
        if let Some(usage) = payload.get("usage").filter(|v| !v.is_null()) {
            self.usage.update(usage);
        }
        let Some(choices) = payload.get("choices").and_then(Value::as_array) else {
            return Ok(out);
        };
        if let Some(choice) = self.choice.select(choices) {
            let delta = &choice["delta"];
            crate::response::validate_chat_content(delta, RS)?;
            self.text(
                string(
                    delta
                        .get("reasoning_content")
                        .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                        .or_else(|| delta.get("reasoning")),
                ),
                true,
                false,
                &mut out,
            );
            match delta.get("content") {
                Some(Value::String(text)) => self.text(text, false, false, &mut out),
                Some(Value::Array(parts)) => {
                    for part in parts {
                        match string(part.get("type")) {
                            "text" => self.text(string(part.get("text")), false, false, &mut out),
                            "thinking" => {
                                if let Some(parts) = part.get("thinking").and_then(Value::as_array)
                                {
                                    for part in parts {
                                        self.text(string(part.get("text")), true, false, &mut out);
                                    }
                                } else {
                                    self.text(string(part.get("thinking")), true, false, &mut out);
                                }
                            }
                            _ => return Err(invalid(CC, "unsupported streamed content part")),
                        }
                    }
                }
                _ => {}
            }
            self.text(string(delta.get("refusal")), false, true, &mut out);
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for (position, call) in calls.iter().enumerate() {
                    let key = crate::chat::tool_index(call, position)?;
                    let fallback_prefix = format!("call_{}_", self.id);
                    let mut emit_added = None;
                    let mut updated_output_id = None;
                    let mut updated_output_name = None;
                    let mut emit_arg_delta = None;
                    {
                        let tool = self.tools.entry(key).or_default();
                        tool.custom |= call["type"] == "custom" || call.get("custom").is_some();
                        let field = if tool.custom { "custom" } else { "function" };
                        let arg = if tool.custom { "input" } else { "arguments" };

                        let prev_raw_id = tool.raw_id.clone();
                        if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
                            crate::chat::identity(&mut tool.raw_id, id);
                        }
                        if let Some(name) = call[field]
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            crate::chat::identity(&mut tool.name, name);
                            if let Some(idx) = tool.output_index {
                                updated_output_name = Some((idx, tool.name.clone()));
                            }
                        }

                        if let Some(idx) = tool.output_index {
                            if tool.raw_id != prev_raw_id && !tool.raw_id.is_empty() {
                                if let Some(old) = tool.claimed_id.take() {
                                    self.used_call_ids.remove(&old);
                                }
                                let claimed = crate::claim_unique_tool_id(
                                    &mut self.used_call_ids,
                                    Some(tool.raw_id.as_str()),
                                    &fallback_prefix,
                                    key as usize,
                                );
                                tool.claimed_id = Some(claimed.clone());
                                updated_output_id = Some((idx, claimed));
                            }
                        }

                        let incoming_arg = call[field].get(arg).filter(|v| !v.is_null()).map(|v| {
                            v.as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| v.to_string())
                        });

                        if let Some(output_index) = tool.output_index {
                            if let Some(text) = incoming_arg.filter(|s| !s.is_empty()) {
                                emit_arg_delta = Some((output_index, tool.custom, text));
                            }
                        } else {
                            if let Some(text) = incoming_arg {
                                if tool.buffered_args.len().saturating_add(text.len())
                                    > 4 * 1024 * 1024
                                {
                                    return Err(invalid(
                                        CC,
                                        "tool arguments exceed conversion limit",
                                    ));
                                }
                                tool.buffered_args.push_str(&text);
                            }
                            if !tool.name.is_empty() {
                                let claimed = crate::claim_unique_tool_id(
                                    &mut self.used_call_ids,
                                    (!tool.raw_id.is_empty()).then_some(tool.raw_id.as_str()),
                                    &fallback_prefix,
                                    key as usize,
                                );
                                tool.claimed_id = Some(claimed.clone());
                                let mut item = json!({
                                    "id": format!("{}_call_{key}", self.id),
                                    "type": if tool.custom { "custom_tool_call" } else { "function_call" },
                                    "call_id": claimed,
                                    "name": tool.name,
                                    "status": "in_progress",
                                });
                                item[arg] = json!("");
                                let flushed = std::mem::take(&mut tool.buffered_args);
                                emit_added = Some((key, item, tool.custom, flushed));
                            }
                        }
                    }

                    if let Some((idx, claimed)) = updated_output_id {
                        self.output[idx]["call_id"] = json!(claimed);
                    }
                    if let Some((idx, name)) = updated_output_name {
                        self.output[idx]["name"] = json!(name);
                    }
                    if let Some((tool_key, item, custom, flushed)) = emit_added {
                        let idx = self.add(item, &mut out);
                        if let Some(tool) = self.tools.get_mut(&tool_key) {
                            tool.output_index = Some(idx);
                        }
                        if !flushed.is_empty() {
                            emit_arg_delta = Some((idx, custom, flushed));
                        }
                    }
                    if let Some((idx, custom, text)) = emit_arg_delta {
                        let arg = if custom { "input" } else { "arguments" };
                        let previous = string(self.output[idx].get(arg));
                        self.output[idx][arg] = json!(format!("{previous}{text}"));
                        let kind = if custom {
                            "response.custom_tool_call_input.delta"
                        } else {
                            "response.function_call_arguments.delta"
                        };
                        self.emit(
                            json!({"type":kind, "output_index":idx, "item_id":self.output[idx]["id"], "delta":text}),
                            &mut out,
                        );
                    }
                }
            }
            if let Some(finish) = choice.get("finish_reason").and_then(Value::as_str) {
                self.finish_reason = Some(finish.into());
            }
        }
        Ok(out)
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<String>, ConversionError> {
        if self.done {
            return Ok(Vec::new());
        }
        let Some(reason) = self.finish_reason.clone() else {
            return Err(invalid(CC, "stream ended before completion"));
        };
        if self
            .tools
            .values()
            .any(|tool| tool.name.is_empty() || tool.output_index.is_none())
        {
            return Err(invalid(CC, "incomplete tool identity"));
        }
        let mut out = Vec::new();
        for index in 0..self.output.len() {
            let mut item = self.output[index].clone();
            let kind = string(item.get("type")).to_owned();
            if matches!(kind.as_str(), "function_call" | "custom_tool_call") {
                let field = if kind == "function_call" {
                    "arguments"
                } else {
                    "input"
                };
                if field == "arguments" && item[field] == "" {
                    item[field] = json!("{}");
                }
                let mut done = json!({"type":if field == "arguments" { "response.function_call_arguments.done" } else { "response.custom_tool_call_input.done" }, "output_index":index, "item_id":item["id"]});
                done[field] = item[field].clone();
                self.emit(done, &mut out);
            } else {
                let thinking = kind == "reasoning";
                let part = &item[if thinking { "summary" } else { "content" }][0];
                let refusal = part["type"] == "refusal";
                let field = if refusal { "refusal" } else { "text" };
                let mut done = json!({"type":if thinking { "response.reasoning_summary_text.done" } else if refusal { "response.refusal.done" } else { "response.output_text.done" }, "item_id":item["id"], "output_index":index});
                done[if thinking {
                    "summary_index"
                } else {
                    "content_index"
                }] = json!(0);
                done[field] = part[field].clone();
                self.emit(done, &mut out);
                let mut done = json!({"type":if thinking { "response.reasoning_summary_part.done" } else { "response.content_part.done" }, "item_id":item["id"], "output_index":index, "part":part});
                done[if thinking {
                    "summary_index"
                } else {
                    "content_index"
                }] = json!(0);
                self.emit(done, &mut out);
            }
            item["status"] = json!("completed");
            self.output[index] = item.clone();
            self.emit(
                json!({"type":"response.output_item.done", "output_index":index, "item":item}),
                &mut out,
            );
        }
        let incomplete = matches!(
            reason.as_str(),
            "length" | "content_filter" | "content-filter"
        );
        let mut response = json!({"id":self.id, "object":"response", "model":self.model, "created_at":self.created, "status":if incomplete { "incomplete" } else { "completed" }, "output":self.output, "usage":usage(self.usage.wire(), RS)});
        if incomplete {
            response["incomplete_details"] = json!({"reason":if reason == "length" { "max_output_tokens" } else { "content_filter" }});
        }
        self.emit(
            json!({"type":if incomplete { "response.incomplete" } else { "response.completed" }, "response":response}),
            &mut out,
        );
        self.done = true;
        Ok(out)
    }
}

#[derive(Clone, Copy)]
struct PartSpec<'a> {
    namespace: &'a str,
    part: u64,
    wire_field: &'a str,
    separate: bool,
}

struct ToolState {
    tool_index: usize,
    custom: bool,
    emitted_id: bool,
    emitted_name: bool,
    fallback_id: Option<String>,
}

#[derive(Default)]
pub(crate) struct ResponsesToChat {
    id: String,
    model: Value,
    created: Value,
    tools: BTreeMap<u64, ToolState>,
    used_tool_ids: HashSet<String>,
    emitted: HashMap<(u64, String), String>,
    done: bool,
}

impl ResponsesToChat {
    fn chunk(&self, delta: Value, finish: Value, usage: Option<Value>) -> String {
        let mut value = json!({"id":self.id, "object":"chat.completion.chunk", "created":self.created, "model":self.model, "choices":[{"index":0, "delta":delta, "finish_reason":finish}]});
        if let Some(usage) = usage {
            value["usage"] = usage;
        }
        chunk(value)
    }

    fn tail(&self, key: &(u64, String), snapshot: &str) -> Result<String, ConversionError> {
        let previous = self.emitted.get(key).map(String::as_str).unwrap_or("");
        if let Some(tail) = snapshot.strip_prefix(previous) {
            return Ok(tail.to_owned());
        }
        if previous.starts_with(snapshot) {
            return Ok(String::new());
        }
        Err(invalid(
            RS,
            "output snapshot conflicts with delivered deltas",
        ))
    }

    fn has_prior_part(&self, index: u64, namespace: &str, current_key: &str) -> bool {
        let prefix = format!("{namespace}:");
        self.emitted.iter().any(|((idx, k), v)| {
            *idx == index && k != current_key && k.starts_with(&prefix) && !v.is_empty()
        })
    }

    fn emit_delta_for_part(
        &mut self,
        index: u64,
        spec: PartSpec<'_>,
        delta_text: &str,
        out: &mut Vec<String>,
    ) {
        if delta_text.is_empty() {
            return;
        }
        let track_key = format!("{}:{}", spec.namespace, spec.part);
        let is_first_for_part = self
            .emitted
            .get(&(index, track_key.clone()))
            .is_none_or(String::is_empty);
        let prepend_sep = spec.separate
            && is_first_for_part
            && self.has_prior_part(index, spec.namespace, &track_key);
        self.emitted
            .entry((index, track_key))
            .or_default()
            .push_str(delta_text);
        let wire_text = if prepend_sep {
            format!("\n\n{delta_text}")
        } else {
            delta_text.to_owned()
        };
        out.push(self.chunk(json!({spec.wire_field: wire_text}), Value::Null, None));
    }

    fn emit_snapshot_for_part(
        &mut self,
        index: u64,
        spec: PartSpec<'_>,
        text: &str,
        out: &mut Vec<String>,
    ) -> Result<(), ConversionError> {
        let track_key = format!("{}:{}", spec.namespace, spec.part);
        let tail = self.tail(&(index, track_key), text)?;
        if !tail.is_empty() {
            self.emit_delta_for_part(index, spec, &tail, out);
        }
        Ok(())
    }

    fn content_snapshot(
        &mut self,
        index: u64,
        part_index: u64,
        part: &Value,
        out: &mut Vec<String>,
    ) -> Result<(), ConversionError> {
        let (namespace, wire_field, key, separate) = match string(part.get("type")) {
            "output_text" => ("output_text", "content", "text", false),
            "refusal" => ("refusal", "refusal", "refusal", false),
            "summary_text" => ("summary_text", "reasoning_content", "text", true),
            "reasoning_text" => ("reasoning_text", "reasoning_content", "text", true),
            _ => return Err(invalid(RS, "unsupported streamed content part")),
        };
        self.emit_snapshot_for_part(
            index,
            PartSpec {
                namespace,
                part: part_index,
                wire_field,
                separate,
            },
            string(part.get(key)),
            out,
        )
    }

    fn item(
        &mut self,
        index: u64,
        item: &Value,
        is_final: bool,
        out: &mut Vec<String>,
    ) -> Result<(), ConversionError> {
        match string(item.get("type")) {
            "function_call" | "custom_tool_call" => {
                let custom = item["type"] == "custom_tool_call";
                let field = if custom { "custom" } else { "function" };
                let arg_key = if custom { "input" } else { "arguments" };
                let explicit_call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let fallback_item_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let name = string(item.get("name"));

                if !self.tools.contains_key(&index) {
                    let tool_index = self.tools.len();
                    let resolved_id = if explicit_call_id.is_some() || is_final {
                        Some(crate::claim_unique_tool_id(
                            &mut self.used_tool_ids,
                            explicit_call_id.or(fallback_item_id),
                            "call_conv_",
                            tool_index,
                        ))
                    } else {
                        None
                    };
                    let mut call = json!({
                        "index": tool_index,
                        "type": if custom { "custom" } else { "function" },
                        field: { arg_key: "" },
                    });
                    if let Some(id) = &resolved_id {
                        call["id"] = json!(id);
                    }
                    if !name.is_empty() {
                        call[field]["name"] = json!(name);
                    }
                    self.tools.insert(
                        index,
                        ToolState {
                            tool_index,
                            custom,
                            emitted_id: resolved_id.is_some(),
                            emitted_name: !name.is_empty(),
                            fallback_id: fallback_item_id.map(str::to_owned),
                        },
                    );
                    out.push(self.chunk(json!({"tool_calls":[call]}), Value::Null, None));
                } else {
                    let mut update_chunk = None;
                    if let Some(state) = self.tools.get_mut(&index) {
                        if state.fallback_id.is_none() {
                            state.fallback_id = fallback_item_id.map(str::to_owned);
                        }
                        let new_id =
                            if !state.emitted_id && (explicit_call_id.is_some() || is_final) {
                                state.emitted_id = true;
                                Some(crate::claim_unique_tool_id(
                                    &mut self.used_tool_ids,
                                    explicit_call_id.or(state.fallback_id.as_deref()),
                                    "call_conv_",
                                    state.tool_index,
                                ))
                            } else {
                                None
                            };
                        let new_name = if !state.emitted_name && !name.is_empty() {
                            state.emitted_name = true;
                            Some(name.to_owned())
                        } else {
                            None
                        };
                        if new_id.is_some() || new_name.is_some() {
                            let mut delta_call = json!({"index": state.tool_index});
                            if let Some(id) = new_id {
                                delta_call["id"] = json!(id);
                            }
                            if let Some(n) = new_name {
                                delta_call[field] = json!({"name": n});
                            }
                            update_chunk = Some(delta_call);
                        }
                    }
                    if let Some(delta_call) = update_chunk {
                        out.push(self.chunk(
                            json!({"tool_calls": [delta_call]}),
                            Value::Null,
                            None,
                        ));
                    }
                }
                let tail = self.tail(&(index, arg_key.into()), string(item.get(arg_key)))?;
                self.tool_delta(index, &tail, out)?;
            }
            "message" => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for (part_index, part) in parts.iter().enumerate() {
                        self.content_snapshot(index, part_index as u64, part, out)?;
                    }
                }
            }
            "reasoning" => {
                let summary_parts = item.get("summary").and_then(Value::as_array);
                let has_summary_text = summary_parts
                    .is_some_and(|parts| parts.iter().any(|p| !string(p.get("text")).is_empty()));
                let emitted_summary = self.emitted.iter().any(|((idx, k), v)| {
                    *idx == index && k.starts_with("summary_text:") && !v.is_empty()
                });
                let emitted_reasoning = self.emitted.iter().any(|((idx, k), v)| {
                    *idx == index && k.starts_with("reasoning_text:") && !v.is_empty()
                });
                if has_summary_text {
                    if !emitted_reasoning || emitted_summary {
                        for (part_index, part) in summary_parts.unwrap().iter().enumerate() {
                            self.emit_snapshot_for_part(
                                index,
                                PartSpec {
                                    namespace: "summary_text",
                                    part: part_index as u64,
                                    wire_field: "reasoning_content",
                                    separate: true,
                                },
                                string(part.get("text")),
                                out,
                            )?;
                        }
                    }
                } else if !emitted_summary {
                    if let Some(parts) = item.get("content").and_then(Value::as_array) {
                        for (part_index, part) in parts.iter().enumerate() {
                            if string(part.get("type")) == "reasoning_text" {
                                self.emit_snapshot_for_part(
                                    index,
                                    PartSpec {
                                        namespace: "reasoning_text",
                                        part: part_index as u64,
                                        wire_field: "reasoning_content",
                                        separate: true,
                                    },
                                    string(part.get("text")),
                                    out,
                                )?;
                            }
                        }
                    }
                }
            }
            _ => return Err(invalid(RS, "unsupported streamed output item")),
        }
        Ok(())
    }

    fn tool_delta(
        &mut self,
        index: u64,
        text: &str,
        out: &mut Vec<String>,
    ) -> Result<(), ConversionError> {
        if text.is_empty() {
            return Ok(());
        }
        let (tool_index, custom) = self
            .tools
            .get(&index)
            .map(|s| (s.tool_index, s.custom))
            .ok_or_else(|| invalid(RS, "tool arguments arrived before the tool identity"))?;
        let field = if custom { "custom" } else { "function" };
        let arg = if custom { "input" } else { "arguments" };
        self.emitted
            .entry((index, arg.into()))
            .or_default()
            .push_str(text);
        out.push(self.chunk(
            json!({"tool_calls":[{"index":tool_index, field:{arg:text}}]}),
            Value::Null,
            None,
        ));
        Ok(())
    }

    fn flush_missing_tool_ids(&mut self, out: &mut Vec<String>) {
        let mut pending = Vec::new();
        for state in self.tools.values_mut() {
            if !state.emitted_id {
                state.emitted_id = true;
                let id = crate::claim_unique_tool_id(
                    &mut self.used_tool_ids,
                    state.fallback_id.as_deref(),
                    "call_conv_",
                    state.tool_index,
                );
                pending.push((state.tool_index, id));
            }
        }
        for (tool_index, id) in pending {
            out.push(self.chunk(
                json!({"tool_calls": [{"index": tool_index, "id": id}]}),
                Value::Null,
                None,
            ));
        }
    }

    pub(crate) fn push(&mut self, raw: &str) -> Result<Vec<String>, ConversionError> {
        if self.done {
            return Ok(Vec::new());
        }
        let Some(payload) = data(raw)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        if let Some(error) = crate::stream::stream_error(raw, &payload) {
            self.done = true;
            return Ok(vec![
                chunk(json!({"error":error})),
                "data: [DONE]\n\n".into(),
            ]);
        }
        if let Some(response) = payload.get("response") {
            if self.id.is_empty() {
                let source = response
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(unique_id);
                self.id = crate::response::swap_id_prefix(&source, "resp_", "chatcmpl-");
                self.model = response["model"].clone();
                self.created = response
                    .get("created_at")
                    .cloned()
                    .unwrap_or_else(|| json!(crate::response::unix_now()));
                out.push(self.chunk(json!({"role":"assistant", "content":""}), Value::Null, None));
            }
        }
        let index = crate::number(payload.get("output_index"));
        let kind = string(payload.get("type"));
        match kind {
            "response.output_item.added" => self.item(index, &payload["item"], false, &mut out)?,
            "response.output_item.done" => self.item(index, &payload["item"], true, &mut out)?,
            "response.output_text.delta"
            | "response.refusal.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning.delta" => {
                let delta = string(payload.get("delta"));
                if delta.is_empty() {
                    return Ok(out);
                }
                let (namespace, wire_field, part_field, separate) = match kind {
                    "response.output_text.delta" => {
                        ("output_text", "content", "content_index", false)
                    }
                    "response.refusal.delta" => ("refusal", "refusal", "content_index", false),
                    "response.reasoning_text.delta" | "response.reasoning.delta" => {
                        ("reasoning_text", "reasoning_content", "content_index", true)
                    }
                    _ => ("summary_text", "reasoning_content", "summary_index", true),
                };
                self.emit_delta_for_part(
                    index,
                    PartSpec {
                        namespace,
                        part: crate::number(payload.get(part_field)),
                        wire_field,
                        separate,
                    },
                    delta,
                    &mut out,
                );
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                self.tool_delta(index, string(payload.get("delta")), &mut out)?
            }
            "response.content_part.added"
            | "response.content_part.done"
            | "response.reasoning_part.added"
            | "response.reasoning_part.done" => {
                self.content_snapshot(
                    index,
                    crate::number(payload.get("content_index")),
                    &payload["part"],
                    &mut out,
                )?;
            }
            "response.reasoning_summary_part.added" | "response.reasoning_summary_part.done" => {
                self.emit_snapshot_for_part(
                    index,
                    PartSpec {
                        namespace: "summary_text",
                        part: crate::number(payload.get("summary_index")),
                        wire_field: "reasoning_content",
                        separate: true,
                    },
                    string(payload["part"].get("text")),
                    &mut out,
                )?;
            }
            "response.output_text.done"
            | "response.refusal.done"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_summary.done"
            | "response.reasoning_text.done"
            | "response.reasoning.done" => {
                let (namespace, wire_field, key, part_field, separate) = match kind {
                    "response.refusal.done" => {
                        ("refusal", "refusal", "refusal", "content_index", false)
                    }
                    "response.reasoning_summary_text.done" | "response.reasoning_summary.done" => (
                        "summary_text",
                        "reasoning_content",
                        "text",
                        "summary_index",
                        true,
                    ),
                    "response.reasoning_text.done" | "response.reasoning.done" => (
                        "reasoning_text",
                        "reasoning_content",
                        "text",
                        "content_index",
                        true,
                    ),
                    _ => ("output_text", "content", "text", "content_index", false),
                };
                self.emit_snapshot_for_part(
                    index,
                    PartSpec {
                        namespace,
                        part: crate::number(payload.get(part_field)),
                        wire_field,
                        separate,
                    },
                    string(payload.get(key)),
                    &mut out,
                )?;
            }
            "response.function_call_arguments.done" | "response.custom_tool_call_input.done" => {
                let field = if kind == "response.custom_tool_call_input.done" {
                    "input"
                } else {
                    "arguments"
                };
                let tail = self.tail(&(index, field.into()), string(payload.get(field)))?;
                self.tool_delta(index, &tail, &mut out)?;
            }
            "response.completed" | "response.incomplete" => {
                let response = &payload["response"];
                if let Some(items) = response.get("output").and_then(Value::as_array) {
                    for (idx, item) in items.iter().enumerate() {
                        self.item(idx as u64, item, true, &mut out)?;
                    }
                }
                self.flush_missing_tool_ids(&mut out);
                let finish = if response["status"] == "incomplete" || kind == "response.incomplete"
                {
                    if matches!(
                        response["incomplete_details"]["reason"].as_str(),
                        Some("content_filter" | "content-filter")
                    ) {
                        "content_filter"
                    } else {
                        "length"
                    }
                } else if self.tools.is_empty() {
                    "stop"
                } else {
                    "tool_calls"
                };
                out.push(self.chunk(
                    json!({}),
                    json!(finish),
                    Some(usage(&response["usage"], CC)),
                ));
                out.push("data: [DONE]\n\n".into());
                self.done = true;
            }
            _ => {}
        }
        Ok(out)
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<String>, ConversionError> {
        if self.done {
            Ok(Vec::new())
        } else {
            Err(invalid(RS, "stream ended before completion"))
        }
    }
}
