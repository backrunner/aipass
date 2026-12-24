use super::*;

/// Deliberately conservative: bare 404s, permissions, quota, safety failures,
/// invalid sizes and generic invalid_request errors are not capability evidence.
pub(super) fn unsupported(status: StatusCode, bytes: &[u8]) -> bool {
    if !matches!(status.as_u16(), 400 | 404 | 405 | 422 | 501) {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return false;
    };
    let Some(error) = value.get("error").filter(|e| e.is_object()) else {
        return false;
    };
    let code = error.get("code").and_then(|v| v.as_str()).unwrap_or("");
    if matches!(
        code,
        "unsupported_endpoint"
            | "endpoint_not_supported"
            | "unsupported_model"
            | "model_not_supported"
            | "image_generation_not_supported"
            | "image_edit_not_supported"
    ) {
        return true;
    }
    let message = error
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let names_image = [
        "image generation",
        "image editing",
        "images/generations",
        "images/edits",
        "image_generation",
        "image_edit",
    ]
    .iter()
    .any(|s| message.contains(s));
    names_image
        && [
            "not supported",
            "does not support",
            "unsupported endpoint",
            "not implemented",
        ]
        .iter()
        .any(|s| message.contains(s))
        && ![
            "size",
            "quality",
            "format",
            "background",
            "parameter",
            "stream",
            "permission",
            "quota",
            "balance",
            "policy",
        ]
        .iter()
        .any(|s| message.contains(s))
}
