//! Classify upstream error envelopes before retrying on another credential.
//! Generated text and free-form error messages do not select a routing policy.
use super::*;
use serde_json::Value;

pub(crate) fn unwrap_single(body: &Value) -> &Value {
    if let Some([single]) = body.as_array().map(Vec::as_slice) {
        single
    } else {
        body
    }
}

fn error_fields(body: &Value) -> &Value {
    let body = unwrap_single(body);
    body.pointer("/response/error")
        .filter(|e| !e.is_null())
        .or_else(|| body.get("error").filter(|e| !e.is_null()))
        .unwrap_or(body)
}

fn is_quota_or_rate_tag(tag: &str) -> bool {
    matches!(
        tag,
        "rate_limit_exceeded"
            | "rate_limit_error"
            | "rate_limited"
            | "RESOURCE_EXHAUSTED"
            | "insufficient_quota"
            | "quota_exceeded"
            | "balance_exhausted"
            | "insufficient_balance"
            | "usage_limit_reached"
    )
}

pub(super) fn rate_limited(body: &Value) -> bool {
    let body = unwrap_single(body);
    let error = error_fields(body);
    let detail_match = error["details"].as_array().is_some_and(|details| {
        details
            .iter()
            .any(|detail| detail["reason"].as_str().is_some_and(is_quota_or_rate_tag))
    });
    body["status"] == 429
        || error["status"] == 429
        || error["code"] == 429
        || detail_match
        || [
            error["code"].as_str(),
            error["type"].as_str(),
            error["status"].as_str(),
            error.pointer("/innererror/code").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        .any(is_quota_or_rate_tag)
}

pub(crate) fn overloaded(body: &Value) -> bool {
    let body = unwrap_single(body);
    let error = error_fields(body);
    body["status"] == 529
        || error["status"] == 529
        || error["code"] == 529
        || [
            error["code"].as_str(),
            error["type"].as_str(),
            error["status"].as_str(),
            error.pointer("/innererror/code").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        .any(|tag| matches!(tag, "server_is_overloaded" | "overloaded_error"))
}

pub(crate) fn invalid_api_key(body: &Value) -> bool {
    let error = error_fields(body);
    let is_invalid = |tag: &str| {
        matches!(
            tag,
            "API_KEY_INVALID" | "API_KEY_EXPIRED" | "invalid_api_key"
        )
    };
    error["code"].as_str().is_some_and(is_invalid)
        || error["details"].as_array().is_some_and(|details| {
            details
                .iter()
                .any(|detail| detail["reason"].as_str().is_some_and(is_invalid))
        })
}

fn has_blocked_suspended_token(text: &str) -> bool {
    text.split(|c: char| {
        c.is_whitespace() || matches!(c, ',' | ';' | '"' | '\'' | '(' | ')' | '[' | ']')
    })
    .any(|token| {
        token
            .to_ascii_lowercase()
            .strip_suffix("-blocked:suspended")
            .is_some_and(|prefix| !prefix.is_empty())
    })
}

fn account_suspended(body: &Value, error: &Value, tags: &[Option<&str>]) -> bool {
    let tag_suspended = tags
        .iter()
        .copied()
        .flatten()
        .chain(error["reason"].as_str())
        .chain(error["subcode"].as_str())
        .any(has_blocked_suspended_token)
        || error["details"].as_array().is_some_and(|details| {
            details
                .iter()
                .filter_map(|d| d["reason"].as_str())
                .any(has_blocked_suspended_token)
        });
    if tag_suspended {
        return true;
    }
    [
        error["message"].as_str(),
        error["detail"].as_str(),
        body["message"].as_str(),
        body["detail"].as_str(),
        error.as_str(),
    ]
    .into_iter()
    .flatten()
    .any(|msg| {
        has_blocked_suspended_token(msg)
            || msg
                .to_ascii_lowercase()
                .contains("access to the chat endpoint is denied")
    })
}

pub(super) fn denied(status: StatusCode, bytes: &[u8]) -> bool {
    if matches!(
        status,
        StatusCode::NOT_ACCEPTABLE | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
    ) {
        return true;
    }
    let parsed: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
    let body = unwrap_single(&parsed);
    let error = error_fields(body);
    let tags = [
        error["code"].as_str(),
        error["type"].as_str(),
        error["status"].as_str(),
        error.pointer("/innererror/code").and_then(Value::as_str),
    ];
    if tags.iter().flatten().any(|tag| {
        matches!(
            *tag,
            "content_filter"
                | "content-filter"
                | "content_policy_violation"
                | "content_policy_rejected"
                | "DataInspectionFailed"
                | "data_inspection_failed"
                | "moderation_blocked"
                | "safety_violation"
                | "policy_violation"
                | "ResponsibleAIPolicyViolation"
        )
    }) {
        return true;
    }
    if rate_limited(body) {
        return false;
    }
    let event_status = if status.is_success()
        && (body["type"] == "error"
            || body["type"] == "response.failed"
            || !body["error"].is_null())
    {
        body["status"]
            .as_u64()
            .or_else(|| error["status"].as_u64())
            .or_else(|| error["code"].as_u64())
    } else {
        None
    };
    let is_forbidden = status == StatusCode::FORBIDDEN || event_status == Some(403);
    if is_forbidden && account_suspended(body, error, &tags) {
        return false;
    }
    if tags.iter().flatten().any(|tag| {
        matches!(
            *tag,
            "account_deactivated"
                | "organization_deactivated"
                | "unsupported_country_region_territory"
                | "permission_error"
                | "permission_denied"
                | "PERMISSION_DENIED"
        )
    }) {
        return true;
    }
    matches!(event_status, Some(406 | 451)) || is_forbidden
}

pub(super) fn event_denied(event: &[u8]) -> bool {
    sse_event_data(event).is_some_and(|data| denied(StatusCode::OK, &data))
}

pub(super) fn stream_denied(mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        let end = sse_event_boundary_end(bytes).unwrap_or(bytes.len());
        let (event, rest) = bytes.split_at(end);
        if sse_event_reports_error(event) && event_denied(event) {
            return true;
        }
        bytes = rest;
    }
    false
}
