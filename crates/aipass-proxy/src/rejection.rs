//! Classify upstream error envelopes before retrying on another credential.
//! Generated text and free-form error messages do not select a routing policy.
use super::*;
use serde_json::Value;

fn error_fields(body: &Value) -> &Value {
    body.pointer("/response/error")
        .filter(|e| !e.is_null())
        .or_else(|| body.get("error").filter(|e| !e.is_null()))
        .unwrap_or(body)
}

pub(super) fn rate_limited(body: &Value) -> bool {
    let error = error_fields(body);
    body["status"] == 429
        || error["status"] == 429
        || error["code"] == 429
        || [error["code"].as_str(), error["type"].as_str()]
            .into_iter()
            .flatten()
            .any(|tag| {
                matches!(
                    tag,
                    "rate_limit_exceeded" | "rate_limit_error" | "rate_limited"
                )
            })
}

pub(super) fn denied(status: StatusCode, bytes: &[u8]) -> bool {
    if matches!(
        status,
        StatusCode::NOT_ACCEPTABLE | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
    ) {
        return true;
    }
    let body: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
    let error = error_fields(&body);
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
                | "content_policy_violation"
                | "DataInspectionFailed"
                | "data_inspection_failed"
                | "moderation_blocked"
                | "safety_violation"
                | "policy_violation"
                | "ResponsibleAIPolicyViolation"
                | "account_deactivated"
                | "organization_deactivated"
                | "unsupported_country_region_territory"
                | "permission_error"
                | "permission_denied"
                | "PERMISSION_DENIED"
        )
    }) {
        return true;
    }
    // A forbidden request can also be a documented exhausted balance. Only
    // an explicit quota code distinguishes that from a permission denial.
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
    matches!(event_status, Some(406 | 451))
        || (status == StatusCode::FORBIDDEN || event_status == Some(403))
            && !tags.iter().flatten().any(|tag| {
                matches!(
                    *tag,
                    "balance_exhausted"
                        | "insufficient_balance"
                        | "insufficient_quota"
                        | "quota_exceeded"
                )
            })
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
