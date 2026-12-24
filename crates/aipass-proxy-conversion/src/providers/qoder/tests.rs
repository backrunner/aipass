use super::*;

#[test]
fn filtered_frame_seals_the_stream_even_after_partial_tool_text() {
    let frame = |status, body: &str| {
        format!(
            "data: {}\n\n",
            json!({"statusCodeValue":status,"body":body})
        )
    };
    for denied in [
        frame(406, "blocked"),
        frame(200, r#"{"code":"406"}"#),
        frame(200, r#"{"code":406}"#),
    ] {
        let mut stream = QoderStream::new("m", "id");
        stream
            .push(
                frame(
                    200,
                    r#"{"choices":[{"delta":{"content":"<tool_call>partial"}}]}"#,
                )
                .as_bytes(),
            )
            .unwrap();
        let frames = denied
            + &frame(
                200,
                r#"{"choices":[{"delta":{"content":"unexpected"},"finish_reason":"stop"}]}"#,
            );
        let data = String::from_utf8(stream.push(frames.as_bytes()).unwrap().concat()).unwrap();
        assert!(data.contains(r#""finish_reason":"content_filter""#));
        assert!(!data.contains("unexpected"));
        assert!(stream.finish().unwrap().is_empty());
    }
    let mut stream = QoderStream::new("m", "id");
    assert!(stream
        .push(frame(406, r#"{"code":"416"}"#).as_bytes())
        .is_err());
}

#[test]
fn cache_marks_app_chat_fields_and_enterprise_model_id_are_preserved() {
    let chat = json!({"messages":[{"role":"user","content":"first"},{"role":"assistant","content":"answer"},{"role":"user","content":[{"type":"text","text":"second"},{"type":"image_url","image_url":{"url":"data:image/png;base64,eA=="}}]}]});
    let cfg = json!({
        "key": "ent_flash",
        "display_name": "Enterprise Flash",
        "source": "organization",
        "enterprise_model_id": "enterprise-42",
        "max_input_tokens": 128000,
        "minimal_version": "9.9.9"
    });
    let body = request(&chat, &cfg, "session", 123).unwrap();
    assert_eq!(body["business"]["version"], "1.1.107-hotfix.5");
    assert_eq!(body["stream"], true);
    assert_eq!(body["chat_task"], "FREE_INPUT");
    assert_eq!(body["is_reply"], true);
    assert_eq!(body["is_retry"], false);
    assert_eq!(body["source"], 1);
    assert_eq!(body["version"], "3");
    assert_eq!(body["aliyun_user_type"], "");
    assert_eq!(body["model_config"]["enterprise_model_id"], "enterprise-42");
    assert!(body["model_config"].get("minimal_version").is_none());
    let last = body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["contents"], last["content"]);
    assert_eq!(last["content"][1]["cache_control"]["type"], "ephemeral");
}

#[test]
fn structured_output_injects_tool_and_unwraps_streamed_arguments_as_text() {
    let schema =
        json!({"type":"object","properties":{"topic":{"type":"string"}},"required":["topic"]});
    let chat = json!({
        "messages": [{"role":"user","content":"Classify"}],
        "response_format": {"type":"json_schema","json_schema":{"name":"cls","schema":schema}}
    });
    let req = request(&chat, &json!({}), "s", 1).unwrap();
    assert_eq!(req["tools"][0]["function"]["name"], STRUCTURED_OUTPUT_TOOL);
    assert!(req["system"][0]["text"]
        .as_str()
        .unwrap()
        .contains("You must call an available function in this response."));

    let mut stream = QoderStream::for_request("m", "id", &chat);
    for chunk in [
        json!({"choices":[{"delta":{"content":"Let me classify this."}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"StructuredOutput","arguments":"{\"topic\":"}}]},"finish_reason":null}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"science\"}"}}]},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4,"credits":0.25,"original_credits":0.5}}),
    ] {
        let line = format!(
            "data: {}\n\n",
            json!({"statusCodeValue":200,"body":chunk.to_string()})
        );
        stream.push(line.as_bytes()).unwrap();
    }
    // Verify end-to-end stream output on a fresh instance:
    let mut s2 = QoderStream::for_request("m", "id", &chat);
    let mut out = Vec::new();
    for chunk in [
        json!({"choices":[{"delta":{"content":"ignored prose"}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"StructuredOutput","arguments":"{\"topic\":\"science\"}"}}]},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4,"credits":0.25,"original_credits":0.5}}),
    ] {
        let line = format!(
            "data: {}\n\n",
            json!({"statusCodeValue":200,"body":chunk.to_string()})
        );
        out.extend(s2.push(line.as_bytes()).unwrap());
    }
    out.extend(s2.finish().unwrap());
    let text = String::from_utf8(out.concat()).unwrap();
    assert!(!text.contains("ignored prose"));
    assert!(!text.contains("tool_calls"));
    assert!(text.contains(r#"\"topic\":\"science\""#), "{text}");
    assert!(text.contains(r#""finish_reason":"stop""#), "{text}");
    assert!(text.contains(r#""credit":0.25"#), "{text}");
    assert!(!text.contains(r#""credits""#), "{text}");

    // Fallback to system prompt when caller tools are present:
    let with_tools = json!({
        "messages": [{"role":"user","content":"Classify"}],
        "tools": [{"type":"function","function":{"name":"read","parameters":{"type":"object"}}}],
        "response_format": {"type":"json_schema","json_schema":{"name":"cls","schema":schema}}
    });
    let req2 = request(&with_tools, &json!({}), "s", 1).unwrap();
    assert_eq!(req2["tools"][0]["function"]["name"], "read");
    assert!(req2["system"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Respond with a single JSON value and nothing else, matching this JSON schema:"));
}

#[test]
fn two_stage_illegal_ref_mending_caches_model_and_resolves_literal_before_pointers() {
    let mut cache = SchemaRefCache::default();
    let mut req = json!({
        "tools": [{
            "type": "function",
            "function": {
                "name": "inspect",
                "parameters": {
                    "$defs": {"Target": {"type": "string"}},
                    "type": "object",
                    "properties": {
                        "$ref": {"type": "string", "description": "reference id"},
                        "target": {"$ref": "#/$defs/Target"}
                    },
                    "required": ["$ref"]
                }
            }
        }]
    });
    assert!(cache.mend_on_error(
        "oa_qwen-plus-main",
        "Execution failed: illegal ref, {",
        &mut req
    ));
    assert_eq!(
        cache.stage("oa_qwen-plus-main"),
        Some(RefMendStage::LiteralProps)
    );
    // Pointer is still untouched after stage 1:
    assert_eq!(
        req["tools"][0]["function"]["parameters"]["properties"]["target"]["$ref"],
        "#/$defs/Target"
    );
    // Stage 2 resolves local $ref pointers:
    assert!(cache.mend_on_error(
        "oa_qwen-plus-main",
        "Execution failed: illegal ref, {",
        &mut req
    ));
    assert_eq!(
        cache.stage("oa_qwen-plus-main"),
        Some(RefMendStage::InlinePointers)
    );
    assert_eq!(
        req["tools"][0]["function"]["parameters"]["properties"]["target"]["type"],
        "string"
    );
}

#[test]
fn quota_codes_145_146_101400_and_allowance_phrases_classify_as_429() {
    for (http, body) in [
        (403, r#"{"code":145,"message":"Credits required"}"#),
        (
            403,
            r#"{"code":"146","message":"Daily allowance exhausted."}"#,
        ),
        (
            403,
            r#"{"code":"101400","upstream_code":"insufficient_quota","message":"throttled"}"#,
        ),
        (
            400,
            r#"{"code":999,"message":"Billing daily count exceeded"}"#,
        ),
        (400, r#"{"code":999,"message":"User quota exhausted"}"#),
    ] {
        assert_eq!(classify_error_status(http, body).0, 429, "{body}");
    }
    assert_eq!(
        classify_error_status(
            403,
            r#"{"code":"101400","upstream_code":"permission_denied","message":"denied"}"#
        )
        .0,
        403
    );
    assert_eq!(
        extract_paid_confirm_code(r#"{"code":146}"#).as_deref(),
        Some("146")
    );
}

#[test]
fn native_tool_calls_and_body_codec_remain_strict() {
    for value in ["", "a", "你好", "{\"model\":\"Qoder\"}"] {
        assert_eq!(
            decode_body(&encode_body(value.as_bytes())).unwrap(),
            value.as_bytes()
        );
    }
    assert!(decode_body("!!!!!!!?").is_err());

    let mut s = QoderStream::new("m", "id");
    assert!(s.text("<tool_").unwrap().is_empty());
    let parts = s
        .text("call><function=calc><parameter=n>3</parameter></function></tool_call>")
        .unwrap();
    let joined = String::from_utf8(parts.concat()).unwrap();
    assert!(joined.contains("calc"));
    assert!(joined.contains("\\\"n\\\":3"));
    assert!(s.finish().is_err());
}
