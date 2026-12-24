use super::*;
use serde_json::{json, Value};

#[test]
fn claude_family_exhaustion_only_blocks_the_affected_model() {
    let now = now_unix() as u64;
    let mut target = test_target("http://127.0.0.1:1".into(), 0);
    target.quota = vec![QuotaWindow {
        span_seconds: None,
        model_family: Some("sonnet".into()),
        models: None,
        not_models: vec![],
        used_basis_points: 10_000,
        observed_at: now,
        resets_at: Some(now + 300),
    }];
    for model in ["claude-sonnet-4-6", "claude-3-5-sonnet-20241022", "sonnet"] {
        assert_eq!(target.quota_usage(now, Some(model)), Some(10_000));
    }
    for model in ["claude-opus-4-6", "other-sonnet-model"] {
        assert_eq!(target.quota_usage(now, Some(model)), None);
    }
    assert_eq!(target.quota_usage(now, None), None);
    assert_eq!(target.quota_usage(now + 301, Some("sonnet")), None);
}

#[test]
fn gemini_native_generation_uses_native_path_auth_and_normalizes_response() {
    let (address,upstream)=mock_upstream("200 OK","application/json",json!({"modelVersion":"gemini-3","candidates":[{"content":{"parts":[{"text":"answer"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":2,"thoughtsTokenCount":3}}).to_string());
    let mut target = conversion_target(
        format!("http://{address}"),
        0,
        ProxyProtocol::OpenAiChatCompletions,
    );
    target.upstream_kind = UpstreamKind::GeminiNative;
    target.config.auth_scheme = "google_api_key".into();
    let bind = available_addr();
    let token = "gemini-route";
    let mut route = conversion_route(
        token,
        ProxyProtocol::OpenAiChatCompletions,
        ProxyProtocol::OpenAiChatCompletions,
        vec![target],
        1,
    );
    route.config.conversion_enabled = false;
    let _proxy = start_proxy(bind, route);
    let response=reqwest::blocking::Client::builder().no_proxy().build().unwrap().post(format!("http://{bind}/v1/chat/completions")).bearer_auth(token).json(&json!({"model":"gemini-3","messages":[{"role":"system","content":"rules"},{"role":"user","content":"question"}],"reasoning_effort":"low"})).send().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = response.json().unwrap();
    assert_eq!(value["choices"][0]["message"]["content"], "answer");
    assert_eq!(value["usage"]["completion_tokens"], 5);
    let (headers, body) = upstream.join().unwrap();
    let headers = headers.to_ascii_lowercase();
    assert!(headers.starts_with("post /v1beta/models/gemini-3:generatecontent "));
    assert!(headers.contains("x-goog-api-key: upstream-secret"));
    assert!(!headers.contains(token));
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["systemInstruction"]["parts"][0]["text"], "rules");
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "low"
    );
}

#[test]
fn gemini_account_restriction_stops_both_transports_and_silent_retry() {
    let protocol = ProxyProtocol::OpenAiChatCompletions;
    let value = json!({"candidates":[{"finishReason":"PUP_LIMITED_DISABLED"}]});
    for stream in [false, true] {
        for silent in [false, true] {
            let (content_type, body) = if stream {
                ("text/event-stream", format!("data: {value}\n\n"))
            } else {
                ("application/json", value.to_string())
            };
            let (address, primary) = mock_upstream("200 OK", content_type, body);
            let spare = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut target = conversion_target(format!("http://{address}"), 0, protocol);
            target.upstream_kind = UpstreamKind::GeminiNative;
            target.config.auth_scheme = "google_api_key".into();
            let mut route = conversion_route(
                "fixture",
                protocol,
                protocol,
                vec![
                    target,
                    conversion_target(
                        format!("http://{}", spare.local_addr().unwrap()),
                        1,
                        protocol,
                    ),
                ],
                2,
            );
            route.config.retry.silent_retry = silent;
            let proxy = super::local_proxy_review::direct_proxy(route);
            let response = reqwest::blocking::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build().unwrap().post(format!("http://{}/v1/chat/completions",proxy.bind_addr)).bearer_auth("fixture")
                .json(&json!({"model":"gemini","messages":[{"role":"user","content":"fixture"}],"stream":stream})).send().unwrap();
            assert_eq!(response.status(), 403, "stream={stream} silent={silent}");
            primary.join().unwrap();
            mock_upstream::assert_no_api_request(&spare);
        }
    }
}

#[test]
fn quota_order_excludes_only_fresh_exhaustion_and_affinity_stays_eligible() {
    let now = now_unix() as u64;
    let mut a = test_target("http://127.0.0.1:1".into(), 0);
    let mut b = test_target("http://127.0.0.1:2".into(), 1);
    let mut c = test_target("http://127.0.0.1:3".into(), 2);
    a.quota = vec![QuotaWindow {
        span_seconds: None,
        model_family: None,
        models: None,
        not_models: Vec::new(),
        used_basis_points: 10_000,
        observed_at: now,
        resets_at: Some(now + 100),
    }];
    b.quota = vec![QuotaWindow {
        span_seconds: None,
        model_family: None,
        models: None,
        not_models: Vec::new(),
        used_basis_points: 9_000,
        observed_at: now,
        resets_at: None,
    }];
    c.quota = vec![QuotaWindow {
        span_seconds: None,
        model_family: None,
        models: None,
        not_models: Vec::new(),
        used_basis_points: 1_000,
        observed_at: now,
        resets_at: None,
    }];
    let mut route = conversion_route(
        "quota",
        ProxyProtocol::OpenAiChatCompletions,
        ProxyProtocol::OpenAiChatCompletions,
        vec![a.clone(), b.clone(), c.clone()],
        3,
    );
    route.config.strategy = RouteStrategy::QuotaAware;
    let proxy = start_proxy(available_addr(), route.clone());
    remember_affinity_target(&proxy.state, route.config.id, Some("s"), a.config.id);
    assert_eq!(
        ordered_route_targets(&proxy.state, &route, Some("s"))
            .iter()
            .map(|t| t.config.id)
            .collect::<Vec<_>>(),
        vec![c.config.id, b.config.id]
    );
    remember_affinity_target(&proxy.state, route.config.id, Some("s"), b.config.id);
    assert_eq!(
        ordered_route_targets(&proxy.state, &route, Some("s"))[0]
            .config
            .id,
        b.config.id
    );
    route.targets[0].quota[0].observed_at = now - 301;
    assert!(ordered_route_targets(&proxy.state, &route, None)
        .iter()
        .any(|t| t.config.id == a.config.id));
    route.targets[0].quota[0].observed_at = now;
    route.targets[0].quota[0].resets_at = Some(now);
    assert!(ordered_route_targets(&proxy.state, &route, None)
        .iter()
        .any(|t| t.config.id == a.config.id));
}

#[test]
fn quota_scope_follows_the_effective_model_and_preserves_unrelated_models() {
    let now = now_unix() as u64;
    let mut target = test_target("http://127.0.0.1:1".into(), 0);
    target.quota = vec![
        QuotaWindow {
            span_seconds: None,
            model_family: None,
            models: Some(vec!["premium".into()]),
            not_models: vec![],
            used_basis_points: 10_000,
            observed_at: now,
            resets_at: None,
        },
        QuotaWindow {
            span_seconds: None,
            model_family: None,
            models: None,
            not_models: vec!["premium".into()],
            used_basis_points: 2_000,
            observed_at: now,
            resets_at: None,
        },
    ];
    assert_eq!(target.quota_usage(now, Some("PREMIUM")), Some(10_000));
    assert_eq!(target.quota_usage(now, Some("standard")), Some(2_000));
    assert_eq!(target.quota_usage(now, None), None);
    target.model_override = Some("premium".into());
    assert_eq!(target.quota_usage(now, Some("standard")), Some(10_000));
    target.model_override = None;
    let mut route = conversion_route(
        "quota-scope",
        ProxyProtocol::OpenAiChatCompletions,
        ProxyProtocol::OpenAiChatCompletions,
        vec![target],
        1,
    );
    route.config.strategy = RouteStrategy::QuotaAware;
    let proxy = start_proxy(available_addr(), route.clone());
    assert!(crate::selection::ordered_route_targets_for_model(
        &proxy.state,
        &route,
        None,
        Some("premium")
    )
    .is_empty());
    assert_eq!(
        crate::selection::ordered_route_targets_for_model(
            &proxy.state,
            &route,
            None,
            Some("standard")
        )
        .len(),
        1
    );
}

#[test]
fn rate_limit_retry_after_is_temporary_and_does_not_change_quota() {
    let route = single_target_route("rate", "http://127.0.0.1:1".into(), RetryPolicy::default());
    let proxy = start_proxy(available_addr(), route.clone());
    let mut alias = route.targets[0].clone();
    alias.config.id = Uuid::new_v4();
    let mut other = alias.clone();
    other.config.secret_id = "other".into();
    let mut headers = HeaderMap::new();
    headers.insert(header::RETRY_AFTER, HeaderValue::from_static("172800"));
    mark_rate_limited(
        &proxy.state,
        &route.targets[0],
        retry_after(&headers),
        &route.config.retry,
    );
    mark_rate_limited(
        &proxy.state,
        &alias,
        Some(Duration::from_secs(2)),
        &route.config.retry,
    );
    assert!(proxy.state.rate_limits.lock().unwrap().remaining(&alias) > Duration::from_secs(86400));
    assert!(RecoveryPermit::acquire(&proxy.state, &alias).is_none());
    assert!(RecoveryPermit::acquire(&proxy.state, &other).is_some());
    assert!(ordered_route_targets(&proxy.state, &route, None).is_empty());
    assert!(proxy.state.config.read().unwrap().routes[0].targets[0]
        .quota
        .is_empty());
    headers.insert(
        header::RETRY_AFTER,
        httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(60))
            .parse()
            .unwrap(),
    );
    assert!(retry_after(&headers).unwrap() > Duration::from_secs(58));
    headers.insert(header::RETRY_AFTER, HeaderValue::from_static("invalid"));
    assert!(retry_after(&headers).is_none());
}

#[test]
fn reset_and_pace_strategies_use_current_model_scopes_and_keep_session_affinity() {
    let now = now_unix() as u64;
    let mut a = test_target("http://127.0.0.1:1".into(), 0);
    let mut b = test_target("http://127.0.0.1:2".into(), 1);
    let mut unknown = test_target("http://127.0.0.1:3".into(), 2);
    let window = |used, reset, span| QuotaWindow {
        model_family: None,
        models: Some(vec!["paid".into()]),
        not_models: vec![],
        used_basis_points: used,
        observed_at: now,
        resets_at: Some(now + reset),
        span_seconds: Some(span),
    };
    a.quota = vec![window(1000, 86400, 604800), window(1000, 1800, 18000)];
    b.quota = vec![window(5000, 7200, 604800), window(1000, 3600, 18000)];
    unknown.quota = vec![window(1000, 86400, 604800)];
    unknown.quota[0].observed_at = now - 301;
    let mut route = conversion_route(
        "pace",
        ProxyProtocol::OpenAiChatCompletions,
        ProxyProtocol::OpenAiChatCompletions,
        vec![a.clone(), b.clone(), unknown.clone()],
        3,
    );
    let proxy = start_proxy(available_addr(), route.clone());
    route.config.strategy = RouteStrategy::ResetSoonest;
    let ordered = ordered_route_targets_for_model(&proxy.state, &route, None, Some("paid"));
    assert_eq!(ordered[0].config.id, a.config.id);
    route.config.strategy = RouteStrategy::QuotaPace;
    let ordered = ordered_route_targets_for_model(&proxy.state, &route, None, Some("paid"));
    assert_eq!(ordered[0].config.id, b.config.id);
    assert_eq!(ordered[2].config.id, unknown.config.id);
    let ordered = ordered_route_targets_for_model(&proxy.state, &route, None, Some("free"));
    assert_eq!(ordered[0].config.id, a.config.id);
    remember_affinity_target(&proxy.state, route.config.id, Some("existing"), a.config.id);
    assert_eq!(
        ordered_route_targets_for_model(&proxy.state, &route, Some("existing"), Some("paid"))[0]
            .config
            .id,
        a.config.id
    );
    route.targets[0].quota[0].used_basis_points = 10000;
    assert!(
        !ordered_route_targets_for_model(&proxy.state, &route, Some("existing"), Some("paid"))
            .iter()
            .any(|t| t.config.id == a.config.id)
    );
}
