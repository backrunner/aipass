//! December 2026 Slice A proxy reliability, error classification, cooldown,
//! accounting, Gemini, and header regressions.
use super::*;
use serde_json::{json, Value};
use ProxyProtocol::{AnthropicMessages as AM, OpenAiChatCompletions as CC, OpenAiResponses as RS};

#[test]
fn multi_megabyte_responses_completed_and_oversized_event_drain_keep_stream_healthy() {
    // 1. >1 MiB single-line response.completed delivered in 8 KiB chunks succeeds cleanly
    let large_text = "A".repeat(2 * 1024 * 1024);
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_large_1",
            "model": "gpt-5.2-served",
            "status": "completed",
            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": large_text}]}],
            "usage": {"input_tokens": 120, "output_tokens": 80}
        }
    });
    let sse_payload = format!(
        "data: {}\n\ndata: {completed}\n\n",
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"ok"})
    );
    let mut buffer = crate::sse::SseUsageBuffer::default();
    let mut usage = aipass_proxy_conversion::UsageAccumulator::default();
    let mut completed_seen = false;
    let mut served = None;
    for chunk in sse_payload.as_bytes().chunks(8 * 1024) {
        let sig = crate::sse::observe_sse_usage(RS, &mut buffer, chunk, &mut usage);
        completed_seen |= sig.completed;
        served = sig.served_model.or(served);
    }
    assert!(completed_seen);
    assert_eq!(served.as_deref(), Some("gpt-5.2-served"));
    assert_eq!(usage.totals(RS).input_tokens, 120);
    assert_eq!(usage.totals(RS).output_tokens, 80);

    // 2. Event exceeding 32 MiB drains cleanly until \n\n without corrupting next response.completed
    let mut drain_buf = crate::sse::SseUsageBuffer::default();
    let mut drain_usage = aipass_proxy_conversion::UsageAccumulator::default();
    crate::sse::observe_sse_usage(RS, &mut drain_buf, b"data: \"", &mut drain_usage);
    let filler = vec![b'x'; 1024 * 1024];
    for _ in 0..33 {
        crate::sse::observe_sse_usage(RS, &mut drain_buf, &filler, &mut drain_usage);
    }
    assert!(drain_buf.oversized_event);
    let tail = format!(
        "\"\r\n\r\ndata: {}\r\n\r\n",
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_after_drain",
                "status": "completed",
                "usage": {"input_tokens": 42, "output_tokens": 7}
            }
        })
    );
    let sig = crate::sse::observe_sse_usage(RS, &mut drain_buf, tail.as_bytes(), &mut drain_usage);
    assert!(!drain_buf.oversized_event);
    assert!(sig.completed && sig.terminal);
    assert_eq!(sig.response_id.as_deref(), Some("resp_after_drain"));
    assert_eq!(drain_usage.totals(RS).input_tokens, 42);
}

#[test]
fn array_errors_quota_tags_policy_denials_suspended_403_and_invalid_key_400_classify_accurately() {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();

    // 1. Factory content_policy_rejected and hyphenated content-filter never hit spare account
    for code in ["content_policy_rejected", "content-filter"] {
        let body = json!([{"error":{"code":code,"message":"blocked"}}]).to_string();
        let (addr, primary) = mock_upstream("400 Bad Request", "application/json", body);
        let spare = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = super::local_proxy_review::direct_proxy(conversion_route(
            "fixture",
            CC,
            CC,
            vec![
                conversion_target(format!("http://{addr}"), 0, CC),
                conversion_target(format!("http://{}", spare.local_addr().unwrap()), 1, CC),
            ],
            2,
        ));
        let resp = client
            .post(format!("http://{}/v1/chat/completions", proxy.bind_addr))
            .bearer_auth("fixture")
            .json(&json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 400, "{code}");
        primary.join().unwrap();
        mock_upstream::assert_no_api_request(&spare);
    }

    // 2. Account-suspended 403 (*-blocked:suspended and "Access to the chat endpoint is denied")
    // fails over to healthy spare account instead of aborting as prompt denial
    for payload in [
        json!({"error":{"type":"permission_error","code":"user-blocked:suspended","message":"suspended"}}),
        json!({"error":{"message":"Access to the chat endpoint is denied"}}),
    ] {
        let (bad_addr, bad) =
            mock_upstream("403 Forbidden", "application/json", payload.to_string());
        let (ok_addr, ok) = mock_upstream(
            "200 OK",
            "application/json",
            json!({"choices":[{"message":{"role":"assistant","content":"recovered"},"finish_reason":"stop"}]}).to_string(),
        );
        let proxy = super::local_proxy_review::direct_proxy(conversion_route(
            "fixture",
            CC,
            CC,
            vec![
                conversion_target(format!("http://{bad_addr}"), 0, CC),
                conversion_target(format!("http://{ok_addr}"), 1, CC),
            ],
            2,
        ));
        let resp = client
            .post(format!("http://{}/v1/chat/completions", proxy.bind_addr))
            .bearer_auth("fixture")
            .json(&json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(resp.text().unwrap().contains("recovered"));
        bad.join().unwrap();
        ok.join().unwrap();
    }

    // 3. Single-element array 403 RESOURCE_EXHAUSTED cools credential via mark_rate_limited
    let exhausted =
        json!([{"error":{"code":403,"status":"RESOURCE_EXHAUSTED","message":"quota"}}]).to_string();
    let (addr, primary) = mock_upstream("403 Forbidden", "application/json", exhausted);
    let target = conversion_target(format!("http://{addr}"), 0, CC);
    let proxy = super::local_proxy_review::direct_proxy(conversion_route(
        "fixture",
        CC,
        CC,
        vec![target.clone()],
        1,
    ));
    let resp = client
        .post(format!("http://{}/v1/chat/completions", proxy.bind_addr))
        .bearer_auth("fixture")
        .json(&json!({"model":"m","messages":[]}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 429);
    primary.join().unwrap();
    assert!(!proxy
        .state
        .rate_limits
        .lock()
        .unwrap()
        .remaining(&target)
        .is_zero());

    // 4. HTTP 400 with API_KEY_INVALID marks failure on the dead key
    let dead_key_body = json!([{
        "error": {
            "code": 400,
            "status": "INVALID_ARGUMENT",
            "details": [{"reason": "API_KEY_INVALID"}]
        }
    }])
    .to_string();
    let (addr, primary) = mock_upstream("400 Bad Request", "application/json", dead_key_body);
    let dead_target = conversion_target(format!("http://{addr}"), 0, CC);
    let dead_id = dead_target.config.id;
    let proxy = super::local_proxy_review::direct_proxy(conversion_route(
        "fixture",
        CC,
        CC,
        vec![dead_target],
        1,
    ));
    let _ = client
        .post(format!("http://{}/v1/chat/completions", proxy.bind_addr))
        .bearer_auth("fixture")
        .json(&json!({"model":"m","messages":[]}))
        .send()
        .unwrap();
    primary.join().unwrap();
    assert!(proxy
        .state
        .health
        .lock()
        .unwrap()
        .get(&dead_id)
        .is_some_and(|h| h.consecutive_failures > 0));
}

#[test]
fn retry_after_ms_and_carried_error_headers_apply_on_429_529_and_sse() {
    let mut headers = HeaderMap::new();
    headers.insert("retry-after-ms", HeaderValue::from_static("2500"));
    headers.insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    assert_eq!(
        crate::rate_limit::retry_after(&headers),
        Some(Duration::from_millis(2500))
    );

    let carried = json!({
        "type": "response.failed",
        "response": {
            "error": {
                "code": "server_is_overloaded",
                "headers": {"Retry-After-Ms": "45000"}
            }
        }
    });
    assert_eq!(
        crate::rate_limit::carried_retry_after(&carried),
        Some(Duration::from_secs(45))
    );
    // Clamped <= 7 days
    let huge = json!({"error":{"headers":{"retry-after":"999999999"}}});
    assert_eq!(
        crate::rate_limit::carried_retry_after(&huge),
        Some(Duration::from_secs(7 * 24 * 60 * 60))
    );

    // HTTP 529 with JSON-carried error.headers cools the credential
    let body_529 = json!({"error":{"code":"server_is_overloaded","headers":{"retry-after":"120"}}})
        .to_string();
    let (addr, upstream) = mock_upstream("529 Overloaded", "application/json", body_529);
    let target = conversion_target(format!("http://{addr}"), 0, CC);
    let proxy = super::local_proxy_review::direct_proxy(conversion_route(
        "fixture",
        CC,
        CC,
        vec![target.clone()],
        1,
    ));
    let resp = reqwest::blocking::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("http://{}/v1/chat/completions", proxy.bind_addr))
        .bearer_auth("fixture")
        .json(&json!({"model":"m","messages":[]}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 429);
    upstream.join().unwrap();
    assert!(proxy.state.rate_limits.lock().unwrap().remaining(&target) > Duration::from_secs(60));
}

#[test]
fn whitespace_sse_chunks_empty_reasoning_text_and_empty_anthropic_deltas_do_not_commit_early() {
    for (protocol, empty_frame) in [
        (
            CC,
            "data: {\"choices\":[{\"delta\":{\"content\":\"  \\n\\t \"}}]}\n\n",
        ),
        (
            RS,
            "data: {\"type\":\"response.content_part.added\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"reasoning_text\",\"text\":\"\"}}\n\n",
        ),
        (
            RS,
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\" \\n \"}\n\n",
        ),
        (
            AM,
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"   \"}}\n\n",
        ),
    ] {
        assert!(
            !crate::sse::sse_event_reports_output(protocol, empty_frame.as_bytes()),
            "{protocol:?}: {empty_frame}"
        );
    }
    assert!(crate::sse::sse_event_reports_output(
        AM,
        b"data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_1\"}}\n\n"
    ));

    // Loopback failover: whitespace CC delta followed by error fails over to healthy backup
    let bad_sse = "data: {\"choices\":[{\"delta\":{\"content\":\"  \\n\"}}]}\n\ndata: {\"error\":{\"message\":\"failed before real token\"}}\n\n";
    let (bad_addr, bad) = mock_upstream("200 OK", "text/event-stream", bad_sse.into());
    let (ok_addr, ok) = mock_upstream(
        "200 OK",
        "text/event-stream",
        format!("{}{}", super::CHAT_FIRST, super::CHAT_END),
    );
    let proxy = super::local_proxy_review::direct_proxy(conversion_route(
        "fixture",
        CC,
        CC,
        vec![
            conversion_target(format!("http://{bad_addr}"), 0, CC),
            conversion_target(format!("http://{ok_addr}"), 1, CC),
        ],
        2,
    ));
    let resp = super::streaming_request(&proxy, CC);
    assert_eq!(resp.status(), 200);
    assert!(resp.text().unwrap().contains("streamed answer"));
    bad.join().unwrap();
    ok.join().unwrap();
}

#[test]
fn served_model_is_recorded_and_priced_when_request_model_is_auto_or_unpriced() {
    let reply = json!({
        "id": "chatcmpl-1",
        "model": "gpt-5.2-2026-12-01",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1_000_000, "completion_tokens": 500_000}
    })
    .to_string();
    let (addr, upstream) = mock_upstream("200 OK", "application/json", reply);
    let route = conversion_route(
        "fixture",
        CC,
        CC,
        vec![conversion_target(format!("http://{addr}"), 0, CC)],
        1,
    );
    let proxy = super::local_proxy_review::direct_proxy(route);
    let mut cfg = proxy.state.config.read().unwrap().clone();
    cfg.pricing.push(ModelPricing {
        model: "gpt-5.2".into(),
        input_micros_per_million: 2_000_000,
        output_micros_per_million: 8_000_000,
        cache_read_micros_per_million: 0,
        cache_creation_micros_per_million: 0,
        cache_creation_1h_micros_per_million: None,
    });
    proxy.update_config(cfg).unwrap();

    let resp = reqwest::blocking::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("http://{}/v1/chat/completions", proxy.bind_addr))
        .bearer_auth("fixture")
        .json(&json!({"model": "auto", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let _ = resp.text().unwrap();
    upstream.join().unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while proxy.state.usage.count().unwrap() == 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    let conn = proxy.state.usage.connection.lock().unwrap();
    let (recorded_model, cost): (Option<String>, i64) = conn
        .query_row(
            "SELECT model, estimated_cost_micros FROM proxy_usage LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(recorded_model.as_deref(), Some("gpt-5.2-2026-12-01"));
    assert_eq!(cost, 6_000_000);
}

#[test]
fn gemini_thinking_levels_tool_cycles_zero_arg_tools_inline_files_and_wildcard_accept_work() {
    let ledger = crate::gemini::SignatureLedger::default();
    let owner = Uuid::new_v4();

    // Gemini 4 codename maps "max" -> "xhigh", breaks required $ref cycles, omits null zero-arg schema, and accepts data: PDF
    let req = json!({
        "model": "gemini-neon-high",
        "reasoning_effort": "max",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "Read PDF"},
                {"type": "file", "file": {"file_data": "data:application/pdf;base64,JVBERi0="}}
            ]
        }],
        "tools": [
            {"type": "function", "function": {"name": "ping", "description": null, "parameters": null}},
            {
                "type": "function",
                "function": {
                    "name": "request_environment_input",
                    "parameters": {
                        "type": "object",
                        "properties": {"node": {"$ref": "#/$defs/Node"}},
                        "required": ["node"],
                        "$defs": {
                            "Node": {
                                "type": "object",
                                "properties": {"self": {"$ref": "#/$defs/Node"}},
                                "required": ["self"]
                            }
                        }
                    }
                }
            }
        ]
    });
    let (_, prepared) = crate::gemini::prepare(
        "https://generativelanguage.googleapis.com",
        Bytes::from(req.to_string()),
        owner,
        &ledger,
    )
    .unwrap();
    let prepared: Value = serde_json::from_slice(&prepared).unwrap();
    assert_eq!(
        prepared["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "xhigh"
    );
    assert_eq!(
        prepared["contents"][0]["parts"][1]["inlineData"]["mimeType"],
        "application/pdf"
    );
    let decls = prepared["tools"][0]["functionDeclarations"]
        .as_array()
        .unwrap();
    assert!(decls[0].get("description").is_none());
    assert!(decls[0].get("parametersJsonSchema").is_none());
    assert!(decls[1]["parametersJsonSchema"]["$defs"]["Node"]
        .get("required")
        .is_none());

    // Gemini 4 translates extra_body.google.thinking_config.thinking_budget instead of passing thinkingBudget
    let budget_req = json!({
        "model": "gemini-4-pro",
        "messages": [{"role": "user", "content": "hi"}],
        "extra_body": {"google": {"thinking_config": {"thinking_budget": 32768, "include_thoughts": true}}}
    });
    let (_, prepared_b) = crate::gemini::prepare(
        "https://generativelanguage.googleapis.com",
        Bytes::from(budget_req.to_string()),
        owner,
        &ledger,
    )
    .unwrap();
    let prepared_b: Value = serde_json::from_slice(&prepared_b).unwrap();
    assert_eq!(
        prepared_b["generationConfig"]["thinkingConfig"],
        json!({"thinkingLevel": "xhigh", "includeThoughts": true})
    );

    // Gemini 3 Pro clamps minimal -> low, medium -> high; empty tool name is rejected
    let g3_pro = json!({"model": "gemini-3-pro", "reasoning_effort": "minimal", "messages": [{"role": "user", "content": "hi"}]});
    let (_, prepared_3p) = crate::gemini::prepare(
        "https://generativelanguage.googleapis.com",
        Bytes::from(g3_pro.to_string()),
        owner,
        &ledger,
    )
    .unwrap();
    let prepared_3p: Value = serde_json::from_slice(&prepared_3p).unwrap();
    assert_eq!(
        prepared_3p["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "low"
    );
    assert!(crate::gemini::prepare(
        "https://generativelanguage.googleapis.com",
        Bytes::from(json!({"model":"gemini-3-flash","messages":[{"role":"user","content":"hi"}],"tools":[{"type":"function","function":{"name":"  "}}]}).to_string()),
        owner,
        &ledger,
    ).is_err());

    // Wildcard Accept: */* is stripped in build_upstream_headers, explicit Accept kept
    let target = test_target("https://api.example.test".into(), 0);
    let mut incoming = HeaderMap::new();
    incoming.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
    let built = crate::upstream::build_upstream_headers(&incoming, &target, CC).unwrap();
    assert!(!built.contains_key(header::ACCEPT));
    incoming.insert(
        header::ACCEPT,
        HeaderValue::from_static("text/event-stream"),
    );
    let built2 = crate::upstream::build_upstream_headers(&incoming, &target, CC).unwrap();
    assert_eq!(built2[header::ACCEPT], "text/event-stream");
}

#[test]
fn payment_required_402_cooldowns_and_anthropic_provider_thinking_normalization_work() {
    assert!(crate::selection::status_affects_circuit(
        StatusCode::PAYMENT_REQUIRED
    ));
    let mut copilot_target = test_target("https://api.githubcopilot.com".into(), 0);
    copilot_target.upstream_kind = UpstreamKind::Copilot;
    let default_wait =
        crate::rate_limit::copilot_quota_cooldown(&copilot_target, &RetryPolicy::default());
    assert!((Duration::from_secs(60)..=Duration::from_secs(3600)).contains(&default_wait));
    copilot_target.quota.push(QuotaWindow {
        span_seconds: None,
        model_family: None,
        models: None,
        not_models: vec![],
        used_basis_points: 10_000,
        observed_at: now_unix() as u64,
        resets_at: Some(now_unix() as u64 + 180),
    });
    let reset_wait =
        crate::rate_limit::copilot_quota_cooldown(&copilot_target, &RetryPolicy::default());
    assert!((Duration::from_secs(60)..=Duration::from_secs(185)).contains(&reset_wait));

    // HTTP 402 with structured quota tag cools credential and returns 429 limited_response
    let (addr, primary) = mock_upstream(
        "402 Payment Required",
        "application/json",
        json!({"error":{"code":"insufficient_balance","message":"no credit"}}).to_string(),
    );
    let target = conversion_target(format!("http://{addr}"), 0, CC);
    let proxy = super::local_proxy_review::direct_proxy(conversion_route(
        "fixture",
        CC,
        CC,
        vec![target.clone()],
        1,
    ));
    let resp = reqwest::blocking::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("http://{}/v1/chat/completions", proxy.bind_addr))
        .bearer_auth("fixture")
        .json(&json!({"model":"m","messages":[]}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 429);
    primary.join().unwrap();
    assert!(!proxy
        .state
        .rate_limits
        .lock()
        .unwrap()
        .remaining(&target)
        .is_zero());

    // Anthropic thinking normalization in provider::prepare
    let claude_45: Value = serde_json::from_slice(
        &crate::provider::prepare(
            ProviderProfile::Anthropic,
            AM,
            Bytes::from(
                json!({
                    "model": "claude-sonnet-4-5-20250929",
                    "max_tokens": 4096,
                    "thinking": {"type": "adaptive"},
                    "output_config": {"effort": "high"},
                    "messages": []
                })
                .to_string(),
            ),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(claude_45["thinking"]["type"], "enabled");
    assert_eq!(claude_45["thinking"]["budget_tokens"], 3072);
    assert!(claude_45.get("output_config").is_none());

    let claude_46: Value = serde_json::from_slice(
        &crate::provider::prepare(
            ProviderProfile::Anthropic,
            AM,
            Bytes::from(
                json!({
                    "model": "claude-opus-4-6",
                    "max_tokens": 8192,
                    "thinking": {"type": "adaptive"},
                    "output_config": {"effort": "xhigh"},
                    "messages": []
                })
                .to_string(),
            ),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(claude_46["output_config"]["effort"], "max");

    let missing_budget: Value = serde_json::from_slice(
        &crate::provider::prepare(
            ProviderProfile::Generic,
            AM,
            Bytes::from(
                json!({
                    "model": "sonnet-alias",
                    "max_tokens": 2048,
                    "thinking": {"type": "enabled"},
                    "messages": []
                })
                .to_string(),
            ),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(missing_budget["thinking"]["budget_tokens"], 1024);
}
