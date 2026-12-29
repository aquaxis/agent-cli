use super::*;
use reqwest::header::{HeaderMap, HeaderValue};

#[test]
fn stream_mid_body_keeps_the_raw_error_verbatim() {
    let m = stream_mid_body(
        "ollama",
        "glm-5.3-flash:cloud",
        "error decoding response body",
    );
    assert!(
        m.starts_with(
            "provider stream ended mid-body (provider ollama, model glm-5.3-flash:cloud): "
        ),
        "context prefix missing: {m}"
    );
    assert!(
        m.ends_with(": error decoding response body"),
        "raw error not kept verbatim: {m}"
    );
}

#[test]
fn hint_for_credit_balance_too_low() {
    let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}"#;
    let hint = derive_hint(Some(400), body).expect("hint");
    assert!(hint.contains("credit balance"));
    assert!(hint.contains("billing"));
}

#[test]
fn hint_for_authentication_error() {
    let body = r#"{"error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
    let hint = derive_hint(Some(401), body).expect("hint");
    assert!(hint.contains("API key"));
}

#[test]
fn hint_for_missing_opencode_session() {
    // The real body OpenCode Go returns when `x-opencode-session` is absent.
    let body = r#"{"type":"error","error":{"type":"MissingSessionID","message":"Error from provider (Console Go): Request is missing x-opencode-session and cannot be routed efficiently."}}"#;
    let hint = derive_hint(Some(400), body).expect("hint");
    assert!(hint.contains("x-opencode-session"));
    assert!(hint.contains("session_id"));
}

#[test]
fn hint_for_unsupported_model_does_not_blame_the_api_key() {
    // OpenCode Go returns this with HTTP 401, which would otherwise hit the
    // key rule and send the user off to reissue a perfectly good key.
    let body = r#"{"type":"error","error":{"type":"ModelError","message":"Model claude-sonnet-4-5 is not supported"}}"#;
    let hint = derive_hint(Some(401), body).expect("hint");
    assert!(
        hint.contains("/models"),
        "hint should point at the catalogue: {hint}"
    );
    assert!(
        !hint.contains("revoked"),
        "a model error must not be reported as a key problem: {hint}"
    );
}

#[test]
fn hint_for_rate_limit() {
    let hint = derive_hint(Some(429), "rate_limit_exceeded").expect("hint");
    assert!(hint.contains("Rate limit"));
}

#[test]
fn hint_for_used_up_credit_does_not_say_to_wait() {
    let body = r#"{"error":{"code":"insufficient_credits","message":"rate limit"}}"#;
    let hint = derive_hint(Some(429), body).expect("hint");
    assert!(hint.contains("credit"), "{hint}");
    assert!(!hint.contains("Rate limit"), "{hint}");
    for code in ["rate_limit_exceeded", "concurrency_limit"] {
        let body = format!(r#"{{"error":{{"code":"{code}"}}}}"#);
        let hint = derive_hint(Some(429), &body).expect("hint");
        assert!(hint.contains("Rate limit"), "{code}: {hint}");
    }
}

#[test]
fn hint_for_server_error() {
    let hint = derive_hint(Some(503), "service unavailable").expect("hint");
    assert!(hint.contains("temporary"));
}

#[test]
fn hint_none_for_unknown_400() {
    // A 400 that matches neither "credit balance too low" nor "authentication error" yields no hint.
    assert!(derive_hint(Some(400), "something else").is_none());
}

#[test]
fn extract_request_id_from_header() {
    let mut h = HeaderMap::new();
    h.insert("request-id", HeaderValue::from_static("req_abc123"));
    let rid = extract_request_id(&h, "{}").expect("rid");
    assert_eq!(rid, "req_abc123");
}

#[test]
fn extract_request_id_from_x_header_when_no_request_id() {
    let mut h = HeaderMap::new();
    h.insert("x-request-id", HeaderValue::from_static("x_xyz_999"));
    let rid = extract_request_id(&h, "{}").expect("rid");
    assert_eq!(rid, "x_xyz_999");
}

#[test]
fn extract_request_id_from_body_when_no_header() {
    let h = HeaderMap::new();
    let body = r#"{"type":"error","error":{},"request_id":"req_011Caej"}"#;
    let rid = extract_request_id(&h, body).expect("rid");
    assert_eq!(rid, "req_011Caej");
}

#[test]
fn extract_request_id_returns_none_when_missing() {
    let h = HeaderMap::new();
    assert!(extract_request_id(&h, "not-json").is_none());
    assert!(extract_request_id(&h, "{}").is_none());
}

#[test]
fn provider_error_display_contains_all_fields() {
    let pe = ProviderError::new("claude")
        .with_http(400, "Bad Request")
        .with_body(r#"{"error":{"message":"Your credit balance is too low to access the Anthropic API."}}"#)
        .with_request_id(Some("req_abc".to_string()))
        .with_context(&ProviderContext {
            config_path: PathBuf::from("/home/u/.config/agent-cli/config.toml"),
            api_key_env: Some("ANTHROPIC_API_KEY".to_string()),
            api_key_mask: Some("sk-a...nQAA".to_string()),
        })
        .detect_hint();
    let s = pe.to_string();
    assert!(s.contains("HTTP 400"));
    assert!(s.contains("req_abc"));
    assert!(s.contains("/home/u/.config/agent-cli/config.toml"));
    assert!(s.contains("ANTHROPIC_API_KEY"));
    assert!(s.contains("sk-a...nQAA"));
    assert!(s.contains("credit balance"));
    // Prevent credential leakage: unmasked key value must not be included
    assert!(!s.contains("sk-ant-fullkey"));
}

#[test]
fn provider_error_display_marks_unset_key() {
    let pe = ProviderError::new("claude")
        .with_http(401, "Unauthorized")
        .with_context(&ProviderContext {
            config_path: PathBuf::from("/c/agent-cli/config.toml"),
            api_key_env: Some("ANTHROPIC_API_KEY".to_string()),
            api_key_mask: None,
        });
    let s = pe.to_string();
    assert!(s.contains("ANTHROPIC_API_KEY (not set)"));
}
