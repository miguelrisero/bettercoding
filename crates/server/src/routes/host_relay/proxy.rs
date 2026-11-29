use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{
        OriginalUri, Path, Request, State,
        ws::{WebSocketUpgrade, rejection::WebSocketUpgradeRejection},
    },
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::any,
};
use deployment::Deployment;
use relay_hosts::ProxiedResponse;
use utils::http_headers::is_hop_by_hop_header;
use uuid::Uuid;

use crate::{DeploymentImpl, error::ApiError};

type MaybeWsUpgrade = Result<WebSocketUpgrade, WebSocketUpgradeRejection>;

pub(super) fn router() -> Router<DeploymentImpl> {
    Router::new().route("/host/{host_id}/{*tail}", any(proxy_host_request))
}

async fn proxy_host_request(
    State(deployment): State<DeploymentImpl>,
    Path((host_id, _)): Path<(Uuid, String)>,
    OriginalUri(original_uri): OriginalUri,
    ws_upgrade: MaybeWsUpgrade,
    mut request: Request,
) -> Result<Response, ApiError> {
    // The nested request URI has already lost its /api prefix.
    let upstream_uri = upstream_api_uri(&original_uri)?;
    *request.uri_mut() = upstream_uri;

    match ws_upgrade {
        Ok(ws_upgrade) => forward_ws(&deployment, host_id, request, ws_upgrade).await,
        Err(_) => forward_http(&deployment, host_id, request).await,
    }
}

async fn forward_http(
    deployment: &DeploymentImpl,
    host_id: Uuid,
    request: Request,
) -> Result<Response, ApiError> {
    let relay_hosts = deployment.relay_hosts()?;
    let (parts, body) = request.into_parts();
    let method = parts.method;
    let headers = parts.headers;
    let target_path = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .to_string();
    let body_bytes = to_bytes(body, usize::MAX).await.map_err(|error| {
        tracing::warn!(?error, "Failed to read relay proxy request body");
        ApiError::BadRequest("Invalid request body".to_string())
    })?;
    let relay_host = relay_hosts.host(host_id).await?;
    let response = relay_host
        .proxy_http(&method, &target_path, &headers, &body_bytes)
        .await?;

    Ok(relay_http_response(response))
}

async fn forward_ws(
    deployment: &DeploymentImpl,
    host_id: Uuid,
    request: Request,
    ws_upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let relay_hosts = deployment.relay_hosts()?;
    let target_path = request
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .to_string();
    let protocols = request
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let relay_host = relay_hosts.host(host_id).await?;

    let connection = relay_host
        .proxy_ws(&target_path, protocols.as_deref())
        .await?;
    let selected_protocol = connection.selected_protocol.clone();

    let mut ws = ws_upgrade;
    if let Some(protocol) = &selected_protocol {
        ws = ws.protocols([protocol.clone()]);
    }
    Ok(ws
        .on_upgrade(|socket| async move {
            if let Err(error) = connection.bridge(socket).await {
                tracing::debug!(?error, "WS bridge closed with error");
            }
        })
        .into_response())
}

#[allow(clippy::result_large_err)]
fn upstream_api_uri(original_uri: &Uri) -> Result<Uri, ApiError> {
    let (_, tail) = original_uri
        .path()
        .strip_prefix("/api/host/")
        .and_then(|path| path.split_once('/'))
        .ok_or_else(|| ApiError::BadRequest("Invalid rewritten relay path".to_string()))?;
    // The upstream HTTP client normalizes backslashes and dot segments.
    if original_uri.path().contains('\\')
        || tail.split('/').any(|segment| {
            [".", "..", "%2e", ".%2e", "%2e.", "%2e%2e"]
                .iter()
                .any(|dot| segment.eq_ignore_ascii_case(dot))
        })
    {
        return Err(ApiError::BadRequest(
            "Invalid rewritten relay path".to_string(),
        ));
    }
    let mut uri = format!("/api/{tail}");

    if let Some(query) = original_uri.query() {
        uri.push('?');
        uri.push_str(query);
    }

    uri.parse()
        .map_err(|_| ApiError::BadRequest("Invalid rewritten relay path".to_string()))
}

fn relay_http_response(response: ProxiedResponse) -> Response {
    let mut builder = Response::builder().status(response.status);
    for (name, value) in &response.headers {
        if !is_hop_by_hop_header(name.as_str()) {
            builder = builder.header(name, value);
        }
    }

    builder
        .body(Body::from_stream(response.body))
        .unwrap_or_else(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to build relay proxy response",
            )
                .into_response()
        })
}

#[cfg(test)]
mod tests {
    use super::{ApiError, upstream_api_uri};

    const HOST_ROUTE: &str = "/api/host/00000000-0000-4000-8000-000000000001";
    const WORKSPACE_ROUTE: &str = "/workspaces/00000000-0000-4000-8000-000000000002";

    #[test]
    fn upstream_uri_preserves_encoded_file_names_and_query() {
        for file in [
            "a%20report.html",
            "Q1%23draft.html",
            "a%2eb.html",
            "a%5Cb.html",
            "%252e",
        ] {
            let tail = format!("{WORKSPACE_ROUTE}/files/preview/{file}?view=a%23b&other=%2e");
            let uri = format!("{HOST_ROUTE}{tail}").parse().unwrap();
            assert_eq!(
                upstream_api_uri(&uri).unwrap().to_string(),
                format!("/api{tail}")
            );
        }
    }

    #[test]
    fn upstream_uri_rejects_literal_and_encoded_dot_segments_and_raw_backslashes() {
        for segment in [
            ".", "..", "%2e%2e", ".%2E", "%2e", "%2E%2e", "%2e.", r"x\..\y", r"..\y",
        ] {
            let uri = format!("{HOST_ROUTE}{WORKSPACE_ROUTE}/{segment}/files/preview/report.html")
                .parse()
                .unwrap();
            assert!(
                matches!(upstream_api_uri(&uri), Err(ApiError::BadRequest(_))),
                "expected BadRequest for {segment}"
            );
        }
    }
}
