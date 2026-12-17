use axum::http::{HeaderMap, header::HOST, uri::Authority};

/// Marker inserted only after both the TCP peer and request headers pass the
/// local-host checks. Batch orchestration tools require this marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedLocalRequest;

/// Fail closed unless the Host header names the local gateway and no proxy,
/// tunnel, or browser-origin forwarding metadata is present.
pub fn local_headers(headers: &HeaderMap) -> bool {
    // Presence is enough to reject, even when a header's value is empty.
    if headers.keys().any(|name| {
        let name = name.as_str();
        matches!(
            name,
            "cf-connecting-ip"
                | "x-forwarded-for"
                | "x-forwarded-host"
                | "x-real-ip"
                | "true-client-ip"
                | "via"
                | "forwarded"
                | "origin"
        ) || name.starts_with("x-forwarded-")
    }) {
        return false;
    }
    headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Authority>().ok())
        .is_some_and(|authority| {
            let host = authority.host();
            host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost")
        })
}
