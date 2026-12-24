use super::*;
use serde_json::json;
use ProxyProtocol::{AnthropicMessages as AM, OpenAiChatCompletions as CC, OpenAiResponses as RS};
fn events(chunks: Vec<String>) -> Vec<Value> {
    chunks
        .iter()
        .flat_map(|s| s.lines())
        .filter_map(|s| s.strip_prefix("data: "))
        .filter_map(|s| serde_json::from_str(s).ok())
        .collect()
}

#[test]
fn converted_chat_stop_reason_matches_actual_tool_calls() {
    for calls in [
        json!(null),
        json!([]),
        json!([{"id":"call_fixture","type":"function","function":{"name":"lookup","arguments":"{}"}}]),
    ] {
        let has_calls = calls.as_array().is_some_and(|calls| !calls.is_empty());
        for finish in ["stop", "tool_calls", "length"] {
            let expected = if finish == "length" {
                "max_tokens"
            } else if has_calls {
                "tool_use"
            } else {
                "end_turn"
            };
            let message = json!({"role":"assistant","content":"answer","tool_calls":calls});
            let converted = BuiltinConversionPlugin
                .convert_response(
                    CC,
                    AM,
                    json!({"choices":[{"message":message,"finish_reason":finish}]}),
                )
                .unwrap();
            assert_eq!(
                converted["stop_reason"], expected,
                "buffered {finish} with {calls}"
            );
            let mut converter = StreamConverter::new(CC, AM).unwrap();
            let mut output = converter
                .push_event(&format!(
                    "data: {}\n\n",
                    json!({"choices":[{"delta":message}]})
                ))
                .unwrap();
            output.extend(
                converter
                    .push_event(&format!(
                        "data: {}\n\n",
                        json!({"choices":[{"delta":{},"finish_reason":finish}]})
                    ))
                    .unwrap(),
            );
            output.extend(converter.finish().unwrap());
            assert_eq!(
                events(output)
                    .iter()
                    .find(|e| e["type"] == "message_delta")
                    .unwrap()["delta"]["stop_reason"],
                expected,
                "stream {finish} with {calls}"
            );
        }
    }
}

#[test]
fn unsupported_legacy_call_output_cannot_disappear_into_text_success() {
    let message = json!({"role":"assistant","content":null,"function_call":{"name":"lookup","arguments":"{}"}});
    for to in [AM, RS] {
        assert!(matches!(
            BuiltinConversionPlugin.convert_response(
                CC,
                to,
                json!({"choices":[{"message":message,"finish_reason":"function_call"}]})
            ),
            Err(ConversionError::UnsupportedFeature { .. })
        ));
        let mut converter = StreamConverter::new(CC, to).unwrap();
        assert!(matches!(
            converter.push_event(&format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":message}]})
            )),
            Err(ConversionError::UnsupportedFeature { .. })
        ));
    }
}

#[test]
fn responses_final_snapshots_complete_partial_text_and_tool_arguments() {
    for to in [CC, AM] {
        let mut converter = StreamConverter::new(RS, to).unwrap();
        let mut out = Vec::new();
        for frame in [
            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"hello"}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"c","name":"lookup","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"q\":"}),
            json!({"type":"response.completed","response":{"id":"resp_fixture","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"hello world"}]},{"type":"function_call","call_id":"c","name":"lookup","arguments":"{\"q\":7}"}]}}),
        ] {
            out.extend(converter.push_event(&format!("data: {frame}\n\n")).unwrap());
        }
        out.extend(converter.finish().unwrap());
        let out = events(out);
        let (text, args) = if to == CC {
            (
                out.iter()
                    .filter_map(|v| v["choices"][0]["delta"]["content"].as_str())
                    .collect::<String>(),
                out.iter()
                    .filter_map(|v| {
                        v["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str()
                    })
                    .collect::<String>(),
            )
        } else {
            (
                out.iter()
                    .filter_map(|v| v["delta"]["text"].as_str())
                    .collect::<String>(),
                out.iter()
                    .filter_map(|v| v["delta"]["partial_json"].as_str())
                    .collect::<String>(),
            )
        };
        assert_eq!(text, "hello world");
        assert_eq!(args, "{\"q\":7}");
    }
}

#[test]
fn empty_or_wrongly_typed_assistant_messages_do_not_turn_into_successes() {
    for to in [AM, RS] {
        for message in [
            json!({}),
            json!({"role":"assistant","content":42}),
            json!({"role":"assistant","content":[{"type":"text"}]}),
        ] {
            assert!(
                BuiltinConversionPlugin
                    .convert_response(
                        CC,
                        to,
                        json!({"choices":[{"message":message,"finish_reason":"stop"}]})
                    )
                    .is_err(),
                "{to:?}: {message}"
            );
            if message.get("content").is_some() {
                let mut converter = StreamConverter::new(CC, to).unwrap();
                assert!(converter
                    .push_event(&format!(
                        "data: {}\n\n",
                        json!({"choices":[{"index":0,"delta":message}]})
                    ))
                    .is_err());
            }
        }
    }
}

#[test]
fn final_tool_identity_preserves_delayed_and_fragmented_ids() {
    for to in [AM, RS] {
        for first_id in [Value::Null, json!("call-")] {
            let mut converter = StreamConverter::new(CC, to).unwrap();
            let mut out = Vec::new();
            for call in [
                json!({"index":0,"id":first_id,"type":"function","function":{"name":"look","arguments":"{"}}),
                json!({"index":0,"id":"call-complete","function":{"name":"lookup","arguments":"}"}}),
                json!({"index":0,"id":"call-complete","function":{"name":"lookup"}}),
            ] {
                out.extend(
                    converter
                        .push_event(&format!(
                            "data: {}\n\n",
                            json!({"choices":[{"index":0,"delta":{"tool_calls":[call]}}]})
                        ))
                        .unwrap(),
                );
            }
            out.extend(converter.push_event("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n").unwrap());
            out.extend(converter.finish().unwrap());
            let out = events(out);
            let call = if to == AM {
                &out.iter()
                    .find(|v| v["content_block"]["type"] == "tool_use")
                    .unwrap()["content_block"]
            } else {
                &out.last().unwrap()["response"]["output"][0]
            };
            assert_eq!(
                call[if to == AM { "id" } else { "call_id" }],
                "call-complete"
            );
            assert_eq!(call["name"], "lookup");
        }
    }
}

#[test]
fn parallel_chat_tool_indices_do_not_collapse_or_mix_arguments() {
    for to in [AM, RS] {
        let mut converter = StreamConverter::new(CC, to).unwrap();
        let mut out = Vec::new();
        for calls in [
            json!([{"index":"0","id":"call-a","function":{"name":"first","arguments":"{\"n\":"}},{"index":"1","id":"call-b","function":{"name":"second","arguments":"{\"n\":"}}]),
            json!([{"index":1.0,"id":"call-b","function":{"name":"second","arguments":"2}"}}]),
            json!([{"index":0.0,"id":"call-a","function":{"name":"first","arguments":"1}"}}]),
        ] {
            out.extend(
                converter
                    .push_event(&format!(
                        "data: {}\n\n",
                        json!({"choices":[{"index":0,"delta":{"tool_calls":calls}}]})
                    ))
                    .unwrap(),
            );
        }
        out.extend(converter.push_event("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n").unwrap());
        out.extend(converter.finish().unwrap());
        let events = events(out);
        let mut calls = std::collections::BTreeMap::new();
        if to == RS {
            for item in events.last().unwrap()["response"]["output"]
                .as_array()
                .unwrap()
            {
                calls.insert(
                    item["call_id"].as_str().unwrap().to_owned(),
                    (
                        item["name"].as_str().unwrap().to_owned(),
                        item["arguments"].as_str().unwrap().to_owned(),
                    ),
                );
            }
        } else {
            let mut ids = std::collections::HashMap::new();
            for item in &events {
                if item["type"] == "content_block_start"
                    && item["content_block"]["type"] == "tool_use"
                {
                    let id = item["content_block"]["id"].as_str().unwrap().to_owned();
                    ids.insert(item["index"].as_u64().unwrap(), id.clone());
                    calls.insert(
                        id,
                        (
                            item["content_block"]["name"].as_str().unwrap().to_owned(),
                            String::new(),
                        ),
                    );
                }
                if let Some(partial) = item["delta"]["partial_json"].as_str() {
                    calls
                        .get_mut(&ids[&item["index"].as_u64().unwrap()])
                        .unwrap()
                        .1
                        .push_str(partial);
                }
            }
        }
        assert_eq!(calls.len(), 2);
        assert_eq!(calls["call-a"], ("first".into(), "{\"n\":1}".into()));
        assert_eq!(calls["call-b"], ("second".into(), "{\"n\":2}".into()));
    }
}

#[test]
fn populated_parts_and_done_snapshots_preserve_text_refusal_and_reasoning_once() {
    for (part, delta, done, field, key) in [
        (
            "output_text",
            "response.output_text.delta",
            "response.output_text.done",
            "content",
            "text",
        ),
        (
            "refusal",
            "response.refusal.delta",
            "response.refusal.done",
            "refusal",
            "refusal",
        ),
        (
            "summary_text",
            "response.reasoning_summary_text.delta",
            "response.reasoning_summary_text.done",
            "reasoning_content",
            "text",
        ),
    ] {
        let mut c = StreamConverter::new(RS, CC).unwrap();
        let mut out = Vec::new();
        let added = if part == "summary_text" {
            "response.reasoning_summary_part.added"
        } else {
            "response.content_part.added"
        };
        for frame in [
            json!({"type":added,"output_index":0,"content_index":0,"summary_index":0,"part":{"type":part,key:"prefix"}}),
            json!({"type":delta,"output_index":0,"content_index":0,"summary_index":0,"delta":" middle"}),
            json!({"type":done,"output_index":0,"content_index":0,"summary_index":0,key:"prefix middle tail"}),
            json!({"type":done,"output_index":0,"content_index":0,"summary_index":0,key:"prefix middle tail"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
        ] {
            out.extend(c.push_event(&format!("data: {frame}\n\n")).unwrap());
        }
        out.extend(c.finish().unwrap());
        let text = events(out)
            .iter()
            .filter_map(|v| v["choices"][0]["delta"][field].as_str())
            .collect::<String>();
        assert_eq!(text, "prefix middle tail");
    }
}

#[test]
fn conflicting_snapshots_and_unowned_tool_deltas_fail_explicitly() {
    for to in [CC, AM] {
        let mut c = StreamConverter::new(RS, to).unwrap();
        c.push_event("data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"delivered\"}\n\n").unwrap();
        assert!(c.push_event("data: {\"type\":\"response.output_text.done\",\"output_index\":0,\"content_index\":0,\"text\":\"different\"}\n\n").is_err());
        let mut c = StreamConverter::new(RS, to).unwrap();
        assert!(c.push_event("data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":9,\"delta\":\"{}\"}\n\n").is_err());
    }
}

#[test]
fn refusal_history_survives_each_openai_handoff_path() {
    let cc = json!({"messages":[{"role":"user","content":"old request"},{"role":"assistant","content":null,"refusal":"Previous refusal must remain context"},{"role":"user","content":"new request"}]});
    for to in [AM, RS] {
        let converted = BuiltinConversionPlugin
            .convert_request(CC, to, cc.clone())
            .unwrap();
        assert!(
            converted
                .to_string()
                .contains("Previous refusal must remain context"),
            "{to:?}: {converted}"
        );
    }
    let rs = json!({"input":[{"role":"assistant","type":"message","content":[{"type":"refusal","refusal":"Previous refusal must remain context"}]},{"role":"user","content":"new request"}]});
    for to in [AM, CC] {
        let converted = BuiltinConversionPlugin
            .convert_request(RS, to, rs.clone())
            .unwrap();
        assert!(converted
            .to_string()
            .contains("Previous refusal must remain context"));
    }
}

#[test]
fn tool_selection_restrictions_are_preserved_or_rejected() {
    for (from, to, body) in [
        (
            RS,
            AM,
            json!({"input":"hello","tool_choice":{"type":"allowed_tools","mode":"required","tools":[{"type":"function","name":"read"}]}}),
        ),
        (
            AM,
            CC,
            json!({"messages":[],"tool_choice":{"type":"unknown_restriction"}}),
        ),
        (
            CC,
            AM,
            json!({"messages":[],"tool_choice":"unknown_restriction"}),
        ),
    ] {
        assert!(matches!(
            BuiltinConversionPlugin.convert_request(from, to, body),
            Err(ConversionError::UnsupportedFeature { .. })
        ));
    }
    let converted=BuiltinConversionPlugin.convert_request(CC,AM,json!({"messages":[],"tools":[{"type":"custom","custom":{"name":"patch"}}],"tool_choice":{"type":"custom","custom":{"name":"patch"}}})).unwrap();
    assert_eq!(
        converted["tool_choice"],
        json!({"type":"tool","name":"patch"})
    );
}

#[test]
fn sse_control_frames_are_harmless_in_every_conversion_direction() {
    for from in [AM, CC, RS] {
        for to in [AM, CC, RS] {
            let mut converter = StreamConverter::new(from, to).unwrap();
            for frame in [
                ": keep-alive\r\n\r\n",
                "id: fixture\nretry: 1000\n\n",
                "event: ping\n\n",
                "unknown: ignored\n\n",
            ] {
                assert!(
                    converter.push_event(frame).is_ok(),
                    "{from:?}->{to:?}: {frame}"
                );
            }
            let terminal = match from {
                AM => json!({"type":"message_stop"}),
                CC => {
                    json!({"id":"chatcmpl_fixture","choices":[{"index":0,"delta":{"content":"answer"},"finish_reason":"stop"}]})
                }
                RS => {
                    json!({"type":"response.completed","response":{"id":"resp_fixture","status":"completed","output":[]}})
                }
            };
            converter
                .push_event(&format!("data: {terminal}\n\n"))
                .unwrap();
            assert!(converter.finish().is_ok(), "{from:?}->{to:?}");
        }
    }
}

#[test]
fn streams_ignore_null_errors_but_reject_failed_envelopes() {
    for from in [AM, CC, RS] {
        let terminal = match from {
            AM => json!({"type":"message_stop","error":null}),
            CC => {
                json!({"id":"chatcmpl_fixture","choices":[{"index":0,"delta":{"content":"answer"},"finish_reason":"stop"}],"error":null})
            }
            RS => {
                json!({"type":"response.completed","response":{"status":"completed"},"error":null})
            }
        };
        for to in [AM, CC, RS] {
            for prefix in [
                "",
                "event: message\n",
                "event: error\nevent:\n",
                "event: error\nevent\n",
            ] {
                let mut converter = StreamConverter::new(from, to).unwrap();
                let mut output = converter
                    .push_event(&format!("{prefix}data: {terminal}\n\n"))
                    .unwrap();
                output.extend(converter.finish().unwrap());
                assert!(
                    !events(output).iter().any(|v| v["type"] == "error"
                        || v["type"] == "response.failed"
                        || v.get("error").is_some_and(|e| !e.is_null())),
                    "{from:?}->{to:?}"
                );
            }
        }
    }
}

#[test]
fn explicit_failures_with_missing_details_still_deliver_non_null_errors() {
    for from in [AM, CC, RS] {
        for to in [AM, CC, RS] {
            for frame in [
                "event: error\ndata: {\"message\":\"upstream failed\"}\n\n",
                "event: message\ndata: {\"type\":\"error\",\"error\":null}\n\n",
                "data: {\"type\":\"error\",\"error\":null}\n\n",
                "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":null}}\n\n",
            ] {
                let mut converter = StreamConverter::new(from, to).unwrap();
                if let Ok(output) = converter.push_event(frame) {
                    let values = events(output);
                    assert!(values.iter().any(|v| v.get("error").is_some_and(|e| !e.is_null()) || v.pointer("/response/error").is_some_and(|e| !e.is_null())), "{from:?}->{to:?}: {values:?}");
                    assert!(!values.iter().any(|v| v["type"] == "response.completed" || v["type"] == "message_stop"));
                }
            }
        }
    }
}

#[test]
fn policy_stop_survives_all_buffered_and_streaming_protocol_pairs() {
    let messages =
        json!({"type":"message","role":"assistant","content":[],"stop_reason":"refusal"});
    let chat = json!({"choices":[{"index":0,"message":{"role":"assistant","content":null},"finish_reason":"content_filter"}]});
    let responses = json!({"id":"resp_filtered","object":"response","status":"incomplete","output":[],"incomplete_details":{"reason":"content_filter"}});
    for (from, body, frames) in [
        (
            AM,
            messages,
            vec![
                json!({"type":"message_start","message":{"id":"msg_filtered","content":[]}}),
                json!({"type":"message_delta","delta":{"stop_reason":"refusal"}}),
                json!({"type":"message_stop"}),
            ],
        ),
        (
            CC,
            chat,
            vec![json!({"choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]})],
        ),
        (
            RS,
            responses.clone(),
            vec![json!({"type":"response.incomplete","response":responses})],
        ),
    ] {
        for to in [AM, CC, RS].into_iter().filter(|to| *to != from) {
            let buffered = BuiltinConversionPlugin
                .convert_response(from, to, body.clone())
                .unwrap();
            let mut converter = StreamConverter::new(from, to).unwrap();
            let mut output = Vec::new();
            for frame in &frames {
                output.extend(converter.push_event(&format!("data: {frame}\n\n")).unwrap());
            }
            output.extend(converter.finish().unwrap());
            let output = events(output);
            let (field, stream_field, expected) = match to {
                AM => ("/stop_reason", "/delta/stop_reason", "refusal"),
                CC => (
                    "/choices/0/finish_reason",
                    "/choices/0/finish_reason",
                    "content_filter",
                ),
                RS => (
                    "/incomplete_details/reason",
                    "/response/incomplete_details/reason",
                    "content_filter",
                ),
            };
            assert_eq!(
                buffered.pointer(field),
                Some(&json!(expected)),
                "{from:?} -> {to:?}"
            );
            assert!(
                output
                    .iter()
                    .any(|event| event.pointer(stream_field) == Some(&json!(expected))),
                "{from:?} -> {to:?}: {output:?}"
            );
            if to == RS {
                assert_eq!(buffered["status"], "incomplete");
                assert_eq!(output.last().unwrap()["type"], "response.incomplete");
            }
        }
    }
}
#[test]
fn steering_between_parallel_tool_results_stays_on_a_native_responses_route() {
    use crate::{BuiltinConversionPlugin, ConversionError, ConversionPlugin, ProxyProtocol::*};
    use serde_json::json;
    let mut input = vec![
        json!({"type":"function_call","call_id":"a","name":"read","arguments":"{}"}),
        json!({"type":"function_call","call_id":"b","name":"read","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"b","output":"result b"}),
        json!({"role":"user","content":"cancel the remaining operation"}),
        json!({"type":"function_call_output","call_id":"a","output":"result a"}),
    ];
    let payload = json!({"model":"model","input":input});
    let convert = |to, input| BuiltinConversionPlugin.convert_request(OpenAiResponses, to, input);
    assert_eq!(convert(OpenAiResponses, payload.clone()).unwrap(), payload);
    input.swap(3, 4);
    for to in [OpenAiChatCompletions, AnthropicMessages] {
        assert!(matches!(
            convert(to, payload.clone()),
            Err(ConversionError::UnsupportedFeature { .. })
        ));
        assert!(convert(to, json!({"model":"model","input":input})).is_ok());
    }
}

#[test]
fn reasoning_text_fallback_and_multi_part_joining_work_across_buffered_and_streaming() {
    let rs_response = json!({
        "id": "resp_rt",
        "status": "completed",
        "model": "gpt-5",
        "output": [
            {
                "type": "reasoning",
                "summary": [],
                "content": [
                    {"type": "reasoning_text", "text": "Step one"},
                    {"type": "reasoning_text", "text": "Step two"}
                ]
            },
            {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "Answer"}]
            }
        ],
        "usage": {"input_tokens": 10, "output_tokens": 5}
    });
    let cc = BuiltinConversionPlugin
        .convert_response(RS, CC, rs_response.clone())
        .unwrap();
    assert_eq!(
        cc["choices"][0]["message"]["reasoning_content"],
        "Step one\n\nStep two"
    );
    let am = BuiltinConversionPlugin
        .convert_response(RS, AM, rs_response)
        .unwrap();
    assert_eq!(am["content"][0]["thinking"], "Step one\n\nStep two");

    let rs_req = json!({
        "model": "gpt-5",
        "input": [
            {
                "type": "reasoning",
                "summary": [],
                "content": [
                    {"type": "reasoning_text", "text": "First"},
                    {"type": "reasoning_text", "text": "Second"}
                ]
            },
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Hi"}]},
            {"type": "message", "role": "user", "content": "Next"}
        ]
    });
    let cc_req = BuiltinConversionPlugin
        .convert_request(RS, CC, rs_req.clone())
        .unwrap();
    assert_eq!(
        cc_req["messages"][0]["reasoning_content"],
        "First\n\nSecond"
    );
    let am_req = BuiltinConversionPlugin
        .convert_request(RS, AM, rs_req)
        .unwrap();
    assert_eq!(
        am_req["messages"][0]["content"][0]["text"],
        "<reasoning>First\n\nSecond</reasoning>"
    );

    // Streaming: reasoning_text at content_index=0 alongside output_text at content_index=0
    for to in [CC, AM] {
        let mut conv = StreamConverter::new(RS, to).unwrap();
        let mut out = Vec::new();
        for frame in [
            json!({"type":"response.created","response":{"id":"resp_s","model":"gpt-5"}}),
            json!({"type":"response.content_part.added","output_index":0,"content_index":0,"part":{"type":"reasoning_text","text":""}}),
            json!({"type":"response.reasoning_text.delta","output_index":0,"content_index":0,"delta":"Alpha"}),
            json!({"type":"response.reasoning.delta","output_index":0,"content_index":1,"delta":"Beta"}),
            json!({"type":"response.reasoning_text.done","output_index":0,"content_index":0,"text":"Alpha"}),
            json!({"type":"response.reasoning.done","output_index":0,"content_index":1,"text":"Beta"}),
            json!({"type":"response.content_part.added","output_index":0,"content_index":0,"part":{"type":"output_text","text":""}}),
            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"Final"}),
            json!({"type":"response.completed","response":{"id":"resp_s","status":"completed","output":[]}}),
        ] {
            out.extend(conv.push_event(&format!("data: {frame}\n\n")).unwrap());
        }
        out.extend(conv.finish().unwrap());
        let parsed = events(out);
        if to == CC {
            let reasoning: String = parsed
                .iter()
                .filter_map(|v| v["choices"][0]["delta"]["reasoning_content"].as_str())
                .collect();
            let text: String = parsed
                .iter()
                .filter_map(|v| v["choices"][0]["delta"]["content"].as_str())
                .collect();
            assert_eq!(reasoning, "Alpha\n\nBeta");
            assert_eq!(text, "Final");
        } else {
            let thinking: String = parsed
                .iter()
                .filter_map(|v| v["delta"]["thinking"].as_str())
                .collect();
            let text: String = parsed
                .iter()
                .filter_map(|v| v["delta"]["text"].as_str())
                .collect();
            assert_eq!(thinking, "Alpha\n\nBeta");
            assert_eq!(text, "Final");
        }
    }
}

#[test]
fn deferred_tool_names_stream_cleanly_in_both_directions() {
    // RS -> CC and RS -> AM when output_item.added omits name and id
    for to in [CC, AM] {
        let mut conv = StreamConverter::new(RS, to).unwrap();
        let mut out = Vec::new();
        for frame in [
            json!({"type":"response.created","response":{"id":"resp_t","model":"gpt-5"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","name":"","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"x\":1}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"call_deferred","name":"lookup","arguments":"{\"x\":1}"}}),
            json!({"type":"response.completed","response":{"id":"resp_t","status":"completed","output":[]}}),
        ] {
            out.extend(conv.push_event(&format!("data: {frame}\n\n")).unwrap());
        }
        out.extend(conv.finish().unwrap());
        let parsed = events(out);
        if to == CC {
            let names: String = parsed
                .iter()
                .filter_map(|v| {
                    v["choices"][0]["delta"]["tool_calls"][0]["function"]["name"].as_str()
                })
                .collect();
            let ids: Vec<&str> = parsed
                .iter()
                .filter_map(|v| v["choices"][0]["delta"]["tool_calls"][0]["id"].as_str())
                .collect();
            assert_eq!(names, "lookup");
            assert_eq!(ids, vec!["call_deferred"]);
        } else {
            let start = parsed
                .iter()
                .find(|v| {
                    v["type"] == "content_block_start" && v["content_block"]["type"] == "tool_use"
                })
                .unwrap();
            assert_eq!(start["content_block"]["id"], "call_deferred");
            assert_eq!(start["content_block"]["name"], "lookup");
        }
    }

    // CC -> RS holds output_item.added until function.name is non-empty, and errors if never provided
    let mut conv = StreamConverter::new(CC, RS).unwrap();
    let early = conv
        .push_event(&format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl-1","model":"gpt-5","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"","arguments":"{\"a\":"}}]}}]})
        ))
        .unwrap();
    assert!(!events(early)
        .iter()
        .any(|v| v["type"] == "response.output_item.added"));
    let named = conv
        .push_event(&format!(
            "data: {}\n\n",
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"run_tool","arguments":"2}"}}]},"finish_reason":"tool_calls"}]})
        ))
        .unwrap();
    let named_events = events(named);
    assert_eq!(named_events[0]["type"], "response.output_item.added");
    assert_eq!(named_events[0]["item"]["name"], "run_tool");
    assert_eq!(
        named_events[1]["type"],
        "response.function_call_arguments.delta"
    );
    assert_eq!(named_events[1]["delta"], "{\"a\":2}");
    let finished = events(conv.finish().unwrap());
    assert_eq!(
        finished.last().unwrap()["response"]["output"][0]["arguments"],
        "{\"a\":2}"
    );

    let mut nameless = StreamConverter::new(CC, RS).unwrap();
    nameless
        .push_event(&format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl-2","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"arguments":"{}"}}]},"finish_reason":"tool_calls"}]})
        ))
        .unwrap();
    assert!(nameless.finish().is_err());
}

#[test]
fn object_input_image_inline_files_tool_id_dedup_thinking_and_hyphen_filter_work() {
    // Object-shaped input_image.image_url & inline data: input_file / file
    let rs_media = json!({
        "model": "claude-sonnet-4-5",
        "max_output_tokens": 4096,
        "reasoning": {"effort": "high"},
        "input": [{
            "role": "user",
            "content": [
                {"type": "input_image", "image_url": {"url": "data:image/png;base64,AA==", "detail": "high"}},
                {"type": "input_file", "file_data": "data:application/pdf;base64,JVBERi0=", "filename": "doc.pdf"},
                {"type": "input_file", "file_data": "data:image/jpeg;base64,/9j/"}
            ]
        }]
    });
    let cc_from_rs = BuiltinConversionPlugin
        .convert_request(RS, CC, rs_media.clone())
        .unwrap();
    assert_eq!(
        cc_from_rs["messages"][0]["content"][0]["image_url"],
        json!({"url": "data:image/png;base64,AA==", "detail": "high"})
    );
    assert_eq!(cc_from_rs["messages"][0]["content"][1]["type"], "file");

    let am_from_rs = BuiltinConversionPlugin
        .convert_request(RS, AM, rs_media)
        .unwrap();
    assert_eq!(am_from_rs["messages"][0]["content"][0]["type"], "image");
    assert_eq!(am_from_rs["messages"][0]["content"][1]["type"], "document");
    assert_eq!(
        am_from_rs["messages"][0]["content"][1]["source"]["media_type"],
        "application/pdf"
    );
    assert_eq!(am_from_rs["messages"][0]["content"][2]["type"], "image");
    // claude-sonnet-4-5 uses enabled budget_tokens without output_config.effort
    assert_eq!(am_from_rs["thinking"]["type"], "enabled");
    assert!(am_from_rs["thinking"]["budget_tokens"].as_u64().unwrap() < 4096);
    assert!(am_from_rs.get("output_config").is_none());

    // claude-opus-4-6 clamps xhigh -> max
    let am_46 = BuiltinConversionPlugin
        .convert_request(
            CC,
            AM,
            json!({"model": "claude-opus-4-6", "reasoning_effort": "xhigh", "messages": [{"role": "user", "content": "hi"}]}),
        )
        .unwrap();
    assert_eq!(am_46["thinking"]["type"], "adaptive");
    assert_eq!(am_46["output_config"]["effort"], "max");

    // Colliding tool call IDs are deduplicated and remapped to matching tool outputs
    let colliding = json!({
        "model": "gpt-5",
        "messages": [
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "dup_id", "type": "function", "function": {"name": "a", "arguments": "{}"}},
                {"id": "dup_id", "type": "function", "function": {"name": "b", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "dup_id", "content": "res1"},
            {"role": "tool", "tool_call_id": "dup_id", "content": "res2"}
        ]
    });
    let rs_dedup = BuiltinConversionPlugin
        .convert_request(CC, RS, colliding.clone())
        .unwrap();
    assert_eq!(rs_dedup["input"][0]["call_id"], "dup_id");
    assert_eq!(rs_dedup["input"][1]["call_id"], "dup_id_2");
    assert_eq!(rs_dedup["input"][2]["call_id"], "dup_id");
    assert_eq!(rs_dedup["input"][3]["call_id"], "dup_id_2");

    // Hyphenated content-filter maps consistently
    let cc_filtered = json!({"choices":[{"index":0,"message":{"role":"assistant","content":null},"finish_reason":"content-filter"}]});
    assert_eq!(
        BuiltinConversionPlugin
            .convert_response(CC, AM, cc_filtered.clone())
            .unwrap()["stop_reason"],
        "refusal"
    );
    assert_eq!(
        BuiltinConversionPlugin
            .convert_response(CC, RS, cc_filtered)
            .unwrap()["incomplete_details"]["reason"],
        "content_filter"
    );
}
