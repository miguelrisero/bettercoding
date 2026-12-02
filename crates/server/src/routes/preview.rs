use axum::{
    Router,
    extract::{Path, Request, State, ws::rejection::WebSocketUpgradeRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::any,
};
use deployment::Deployment;
use preview_proxy::{PreviewProxyService, UpstreamWsUrl};
use ws_bridge::{bridge_axum_ws, connect_upstream_ws};

use crate::{DeploymentImpl, middleware::signed_ws::SignedWsUpgrade};

pub(super) fn api_router() -> Router<DeploymentImpl> {
    Router::new()
        .route("/preview/{target_port}", any(proxy_preview_request_no_tail))
        .route("/preview/{target_port}/{*tail}", any(proxy_preview_request))
}

pub fn subdomain_router(deployment: DeploymentImpl) -> Router {
    Router::new()
        .fallback(subdomain_proxy_request)
        .with_state(deployment)
}

async fn proxy_preview_request_no_tail(
    State(deployment): State<DeploymentImpl>,
    Path(target_port): Path<u16>,
    ws_upgrade: Result<SignedWsUpgrade, WebSocketUpgradeRejection>,
    request: Request,
) -> Response {
    proxy_preview(
        own_listener_ports(&deployment),
        deployment.preview_proxy(),
        target_port,
        String::new(),
        ws_upgrade,
        request,
    )
    .await
}

async fn proxy_preview_request(
    State(deployment): State<DeploymentImpl>,
    Path((target_port, tail)): Path<(u16, String)>,
    ws_upgrade: Result<SignedWsUpgrade, WebSocketUpgradeRejection>,
    request: Request,
) -> Response {
    proxy_preview(
        own_listener_ports(&deployment),
        deployment.preview_proxy(),
        target_port,
        tail,
        ws_upgrade,
        request,
    )
    .await
}

/// The ports of this app's backend and preview proxy listeners.
fn own_listener_ports(deployment: &DeploymentImpl) -> [Option<u16>; 2] {
    let client_info = deployment.client_info();
    [
        client_info.get_server_addr().map(|addr| addr.port()),
        client_info.get_preview_proxy_port(),
    ]
}

async fn proxy_preview(
    own_ports: [Option<u16>; 2],
    service: &PreviewProxyService,
    target_port: u16,
    tail: String,
    ws_upgrade: Result<SignedWsUpgrade, WebSocketUpgradeRejection>,
    request: Request,
) -> Response {
    if let Some(refused) = preview_proxy::refuse_own_listener(target_port, own_ports) {
        return refused;
    }
    match ws_upgrade {
        Ok(ws) => forward_preview_ws(ws, target_port, tail, request).await,
        Err(rejection) => {
            preview_proxy::api::proxy_api_request(
                service,
                target_port,
                tail,
                Err(rejection),
                request,
            )
            .await
        }
    }
}

async fn forward_preview_ws(
    ws: SignedWsUpgrade,
    target_port: u16,
    tail: String,
    request: Request,
) -> Response {
    let query = request.uri().query().unwrap_or_default();
    let normalized = tail.trim_start_matches('/');
    let ws_url = UpstreamWsUrl {
        url: if normalized.is_empty() {
            format!("ws://localhost:{target_port}/?{query}")
        } else if query.is_empty() {
            format!("ws://localhost:{target_port}/{normalized}")
        } else {
            format!("ws://localhost:{target_port}/{normalized}?{query}")
        },
        relayed: preview_proxy::is_relayed(request.headers()),
    };

    let protocols = request
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);

    let (upstream_ws, selected_protocol) =
        match connect_upstream_ws(ws_url, protocols.as_deref()).await {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(?error, "Failed to connect preview upstream WebSocket");
                return (StatusCode::BAD_GATEWAY, "Preview WebSocket unavailable").into_response();
            }
        };

    let ws = if let Some(protocol) = selected_protocol {
        ws.protocols([protocol])
    } else {
        ws
    };

    ws.on_upgrade(move |client| async move {
        if let Err(error) = bridge_axum_ws(client, upstream_ws).await {
            tracing::debug!(?error, "Preview WS bridge closed with error");
        }
    })
    .into_response()
}

async fn subdomain_proxy_request(
    State(deployment): State<DeploymentImpl>,
    request: Request,
) -> Response {
    let Some(server_addr) = deployment.client_info().get_server_addr() else {
        return (
            StatusCode::BAD_REQUEST,
            "Local server address is not available",
        )
            .into_response();
    };

    let Some(proxy_port) = deployment.client_info().get_preview_proxy_port() else {
        return (
            StatusCode::BAD_REQUEST,
            "Preview proxy port is not available",
        )
            .into_response();
    };

    preview_proxy::proxy_subdomain_request(
        deployment.preview_proxy(),
        server_addr,
        proxy_port,
        request,
    )
    .await
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{Body, to_bytes},
        extract::{FromRequestParts, ws::WebSocketUpgrade},
    };

    use super::*;

    /// Serve `text` on a new loopback port.
    async fn text_server(text: &'static str) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new().fallback(move || async move { text });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    #[tokio::test]
    async fn preview_refuses_own_listeners_and_forwards_dev_servers() {
        let backend = text_server("backend").await;
        let proxy = text_server("proxy").await;
        let dev = text_server("dev").await;
        let service = PreviewProxyService::new();
        for (port, status, text) in [
            (
                backend,
                StatusCode::FORBIDDEN,
                "Preview cannot target this app",
            ),
            (
                proxy,
                StatusCode::FORBIDDEN,
                "Preview cannot target this app",
            ),
            (dev, StatusCode::OK, "dev"),
        ] {
            let tail = "api/workspaces/files/download";
            let (mut parts, body) = Request::builder()
                .uri(format!("/api/preview/{port}/{tail}?path=.env"))
                .body(Body::empty())
                .unwrap()
                .into_parts();
            let not_ws = WebSocketUpgrade::from_request_parts(&mut parts, &())
                .await
                .unwrap_err();
            let response = proxy_preview(
                [Some(backend), Some(proxy)],
                &service,
                port,
                tail.to_string(),
                Err(not_ws),
                Request::from_parts(parts, body),
            )
            .await;
            assert_eq!(response.status(), status, "{port}");
            assert_eq!(
                to_bytes(response.into_body(), 1024).await.unwrap(),
                text,
                "{port}"
            );
        }
    }
}
