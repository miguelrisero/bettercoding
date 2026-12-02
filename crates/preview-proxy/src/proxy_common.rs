use axum::http::{HeaderMap, HeaderValue};
use tokio_tungstenite::tungstenite::{
    self, client::IntoClientRequest, handshake::client::Request as ClientRequest,
};

/// Relay tunnel marker (`relay_client::RELAY_HEADER`).
const RELAY_TUNNEL_HEADER: &str = "x-vk-relayed";
/// WebRTC host relay marker (`relay_webrtc::WEBRTC_RELAY_HEADER`).
pub const WEBRTC_RELAY_HEADER: &str = "x-vk-webrtc-relayed";

/// True when the inbound request carries either relay marker. Every upstream
/// request the proxy makes for it then carries `x-vk-webrtc-relayed: 1`, so a
/// hop into a BetterCoding backend keeps the relay refusals. A local caller's
/// own marker counts too; a marker only adds refusals.
pub fn is_relayed(headers: &HeaderMap) -> bool {
    headers.contains_key(RELAY_TUNNEL_HEADER) || headers.contains_key(WEBRTC_RELAY_HEADER)
}

/// An upstream WebSocket URL whose handshake carries the WebRTC relay marker
/// when the inbound request was relayed (see [`is_relayed`]).
pub struct UpstreamWsUrl {
    pub url: String,
    pub relayed: bool,
}

impl IntoClientRequest for UpstreamWsUrl {
    fn into_client_request(self) -> tungstenite::Result<ClientRequest> {
        let mut request = self.url.into_client_request()?;
        if self.relayed {
            request
                .headers_mut()
                .insert(WEBRTC_RELAY_HEADER, HeaderValue::from_static("1"));
        }
        Ok(request)
    }
}

pub(crate) const SKIP_REQUEST_HEADERS: &[&str] = &[
    "host",
    "connection",
    "transfer-encoding",
    "upgrade",
    "proxy-connection",
    "keep-alive",
    "te",
    "trailer",
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-extensions",
    "accept-encoding",
    "origin",
    // Relay signing headers must not leak into preview dev servers. When a VK
    // instance is the preview target, forwarding these causes it to treat the
    // request as a relay request and reject it (the preview's signing service
    // has no knowledge of the session). A relayed request carries the proxy's
    // own `x-vk-webrtc-relayed: 1` (see `is_relayed`).
    RELAY_TUNNEL_HEADER,
    WEBRTC_RELAY_HEADER,
    "x-vk-sig-session",
    "x-vk-sig-ts",
    "x-vk-sig-nonce",
    "x-vk-sig-signature",
];

/// True when `path` has a backslash or a `.` or `..` segment, raw or
/// percent-encoded. The upstream HTTP client resolves such segments, so they
/// could leave the preview prefix of a relay-host target.
pub(crate) fn has_dot_segment(path: &str) -> bool {
    path.contains('\\')
        || path.split('/').any(|segment| {
            [".", "..", "%2e", ".%2e", "%2e.", "%2e%2e"]
                .iter()
                .any(|dot| segment.eq_ignore_ascii_case(dot))
        })
}

pub(crate) fn normalized_proxy_path(path: &str) -> &str {
    path.trim_start_matches('/')
}

pub(crate) fn should_forward_request_header(name: &str) -> bool {
    let name_lower = name.to_ascii_lowercase();
    !SKIP_REQUEST_HEADERS.contains(&name_lower.as_str())
}

pub(crate) fn build_local_upstream_url(
    scheme: &str,
    target_port: u16,
    path: &str,
    query: &str,
) -> String {
    let normalized_path = normalized_proxy_path(path);
    if normalized_path.is_empty() {
        if query.is_empty() {
            format!("{scheme}://localhost:{target_port}/")
        } else {
            format!("{scheme}://localhost:{target_port}/?{query}")
        }
    } else if query.is_empty() {
        format!("{scheme}://localhost:{target_port}/{normalized_path}")
    } else {
        format!("{scheme}://localhost:{target_port}/{normalized_path}?{query}")
    }
}

pub(crate) fn extract_ws_protocols(headers: &HeaderMap) -> Option<String> {
    headers
        .get("sec-websocket-protocol")
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
}
