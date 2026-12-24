use super::*;

pub(super) async fn connect_upstream(
    client: &reqwest::Client,
    incoming_headers: &HeaderMap,
    query: Option<&str>,
    target: &ResolvedTarget,
    diagnostic: Option<&WsDiagnostic<'_>>,
) -> Result<(reqwest::Upgraded, HeaderMap), HandshakeError> {
    let path = if target.config.auth_scheme == "azure_api_key" {
        "/responses"
    } else {
        "/v1/responses"
    };
    let url = upstream_url_with_query(&target.config.base_url, path, query)
        .map_err(|_| HandshakeError::Transport(StatusCode::BAD_GATEWAY))?;
    let mut headers =
        upstream_headers(incoming_headers, target).map_err(HandshakeError::Rejected)?;
    let key = tokio_tungstenite::tungstenite::handshake::client::generate_key();
    headers.insert(
        header::SEC_WEBSOCKET_KEY,
        HeaderValue::from_str(&key).unwrap(),
    );
    headers.insert(
        header::SEC_WEBSOCKET_VERSION,
        HeaderValue::from_static("13"),
    );
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    connect_with_headers(client, url, headers, &key, diagnostic, target).await
}

pub(super) fn upstream_headers(
    incoming_headers: &HeaderMap,
    target: &ResolvedTarget,
) -> Result<HeaderMap, StatusCode> {
    let mut headers =
        build_upstream_headers(incoming_headers, target, ProxyProtocol::OpenAiResponses)
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
    // Never allow local credentials hidden in browser subprotocols to escape.
    // Native OpenAI clients authenticate using the existing local token headers.
    headers.remove(header::SEC_WEBSOCKET_PROTOCOL);
    headers.remove(header::SEC_WEBSOCKET_EXTENSIONS);
    headers.remove(header::SEC_WEBSOCKET_ACCEPT);
    headers.remove(header::SEC_WEBSOCKET_KEY);
    headers.remove(header::SEC_WEBSOCKET_VERSION);
    headers.remove(header::CONTENT_TYPE);
    headers.remove(header::CONTENT_LENGTH);
    headers
        .entry("openai-beta")
        .or_insert(HeaderValue::from_static("responses_websockets=2026-02-06"));
    Ok(headers)
}

async fn connect_with_headers(
    client: &reqwest::Client,
    url: String,
    headers: HeaderMap,
    key: &str,
    diagnostic: Option<&WsDiagnostic<'_>>,
    target: &ResolvedTarget,
) -> Result<(reqwest::Upgraded, HeaderMap), HandshakeError> {
    let response = client
        .get(url)
        .headers(headers)
        .send()
        .await
        .map_err(|err| {
            if let Some(diagnostic) = diagnostic {
                diagnostic.log("connect_failed", None, Some(&err));
            }
            HandshakeError::Transport(StatusCode::BAD_GATEWAY)
        })?;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        let status = response.status();
        if let Some(diagnostic) = diagnostic {
            diagnostic.log("http_rejected", Some(status), None);
        }
        let header_retry = retry_after(response.headers());
        let copilot_402 = status == StatusCode::PAYMENT_REQUIRED
            && matches!(
                target.upstream_kind,
                UpstreamKind::Copilot | UpstreamKind::CopilotCli
            );
        // Preserve the issuer's status even when it never completes the error body.
        if status == StatusCode::TOO_MANY_REQUESTS && header_retry.is_some() {
            return Err(HandshakeError::RateLimited(header_retry));
        }
        if matches!(status.as_u16(), 406 | 451) {
            return Err(HandshakeError::Denied(status));
        }
        let detail = diagnostics::upstream::read_error(response, target, &[]).await;
        if let Some(diagnostic) = diagnostic {
            diagnostic.store.log_upstream_error(
                diagnostic.request_id,
                diagnostic.route_id,
                &target.config,
                status,
                "websocket",
                &detail.detail,
            );
        }
        let retry_delay = header_retry.or(detail.retry_after);
        if copilot_402 {
            let cooldown = retry_delay.unwrap_or_else(|| {
                rate_limit::copilot_quota_cooldown(target, &RetryPolicy::default())
            });
            return Err(HandshakeError::RateLimited(Some(cooldown)));
        }
        if status == StatusCode::TOO_MANY_REQUESTS
            || (matches!(status, StatusCode::PAYMENT_REQUIRED | StatusCode::FORBIDDEN)
                && detail.rate_limited)
            || (retry_delay.is_some() && (status.as_u16() == 529 || detail.overloaded))
        {
            return Err(HandshakeError::RateLimited(retry_delay));
        }
        if detail.denied {
            return Err(HandshakeError::Denied(if status.is_client_error() {
                status
            } else {
                StatusCode::FORBIDDEN
            }));
        }
        return Err(if status.is_client_error() || status.is_server_error() {
            HandshakeError::from_status(status)
        } else {
            HandshakeError::Transport(StatusCode::BAD_GATEWAY)
        });
    }
    let headers = response.headers();
    if !connection_header_names(headers).contains(&header::UPGRADE)
        || !headers
            .get(header::UPGRADE)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
        || !headers
            .get(header::SEC_WEBSOCKET_ACCEPT)
            .is_some_and(|v| v.as_bytes() == derive_accept_key(key.as_bytes()).as_bytes())
        || headers.contains_key(header::SEC_WEBSOCKET_EXTENSIONS)
        || headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL)
    {
        if let Some(diagnostic) = diagnostic {
            diagnostic.log("invalid_upgrade", Some(response.status()), None);
        }
        return Err(HandshakeError::Transport(StatusCode::BAD_GATEWAY));
    }
    let headers = headers.clone();
    let upgraded = response.upgrade().await.map_err(|err| {
        if let Some(diagnostic) = diagnostic {
            diagnostic.log("upgrade_failed", None, Some(&err));
        }
        HandshakeError::Transport(StatusCode::BAD_GATEWAY)
    })?;
    if let Some(diagnostic) = diagnostic {
        diagnostic.log("connected", Some(StatusCode::SWITCHING_PROTOCOLS), None);
    }
    Ok((upgraded, headers))
}
