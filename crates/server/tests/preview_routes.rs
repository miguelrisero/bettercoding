use std::fs;

use axum::{
    Router,
    extract::ws::{Message, WebSocketUpgrade, rejection::WebSocketUpgradeRejection},
    http::{HeaderMap, HeaderValue},
    response::IntoResponse,
};
use deployment::Deployment;
use futures_util::StreamExt;
use local_deployment::LocalDeployment;
use relay_webrtc::WEBRTC_RELAY_HEADER;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};
use tokio_util::sync::CancellationToken;

/// Answer every HTTP request and WebSocket with the WebRTC relay marker value
/// it arrived with, or `none`.
async fn marker_server() -> u16 {
    let app = Router::new().fallback(
        |headers: HeaderMap, ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>| async move {
            let marker = headers
                .get(WEBRTC_RELAY_HEADER)
                .map_or("none", |value| value.to_str().unwrap())
                .to_string();
            match ws {
                Ok(ws) => ws
                    .on_upgrade(|mut socket| async move {
                        let _ = socket.send(Message::Text(marker.into())).await;
                    })
                    .into_response(),
                Err(_) => marker.into_response(),
            }
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

/// Open a WebSocket at `url`. Return its first text message, or the HTTP
/// status of a refused handshake.
async fn ws_first_message(url: &str, relayed: bool) -> Result<String, u16> {
    let mut request = url.into_client_request().unwrap();
    if relayed {
        request
            .headers_mut()
            .insert(WEBRTC_RELAY_HEADER, HeaderValue::from_static("1"));
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok((mut socket, _)) => {
            let message = socket.next().await.unwrap().unwrap();
            Ok(message.into_text().unwrap().as_str().to_owned())
        }
        Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
        Err(error) => panic!("{url}: {error}"),
    }
}

#[tokio::test]
async fn preview_routes_refuse_own_listeners_at_runtime_ports() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let home = root.join("home");
    fs::create_dir_all(root.join("data")).unwrap();
    fs::create_dir_all(root.join("worktrees")).unwrap();
    fs::create_dir_all(home.join("config")).unwrap();
    // This integration target owns its environment before deployment caches initialise.
    unsafe {
        std::env::set_var("BC_DATA_DIR", root.join("data"));
        std::env::set_var("BC_WORKTREE_BASE", root.join("worktrees"));
        std::env::set_var("HOME", &home);
        std::env::set_var("XDG_CONFIG_HOME", home.join("config"));
        std::env::set_var("DISABLE_WORKTREE_CLEANUP", "1");
        std::env::set_var("DISABLE_CLI_SESSION_REAP", "1");
        std::env::set_var("DISABLE_CLI_TRANSCRIPT_INGEST", "1");
        std::env::remove_var("BC_SHARED_API_BASE");
        std::env::remove_var("BC_SHARED_RELAY_API_BASE");
    }
    let shutdown = CancellationToken::new();
    let deployment = LocalDeployment::new(shutdown.child_token()).await.unwrap();

    // Serve the app as startup does, on runtime ports.
    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    let backend = backend_addr.port();
    let proxy = proxy_listener.local_addr().unwrap().port();
    deployment
        .client_info()
        .set_server_addr(backend_addr)
        .unwrap();
    deployment
        .client_info()
        .set_preview_proxy_port(proxy)
        .unwrap();
    let app = server::routes::router(deployment.clone());
    let proxy_app = server::routes::preview::subdomain_router(deployment.clone());
    tokio::spawn(async move { axum::serve(backend_listener, app).await.unwrap() });
    tokio::spawn(async move { axum::serve(proxy_listener, proxy_app).await.unwrap() });
    let dev = marker_server().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // Both mounted routes: `/api/preview/{port}` and `/api/preview/{port}/{*tail}`.
    for relayed in [false, true] {
        for tail in ["", "/api/health"] {
            for port in [backend, proxy] {
                let path = format!("127.0.0.1:{backend}/api/preview/{port}{tail}");
                let mut request = client.get(format!("http://{path}"));
                if relayed {
                    request = request.header(WEBRTC_RELAY_HEADER, "1");
                }
                let response = request.send().await.unwrap();
                assert_eq!(response.status().as_u16(), 403, "{path} relayed={relayed}");
                assert_eq!(
                    response.text().await.unwrap(),
                    "Preview cannot target this app",
                    "{path} relayed={relayed}"
                );
                assert_eq!(
                    ws_first_message(&format!("ws://{path}"), relayed).await,
                    Err(403),
                    "{path} relayed={relayed}"
                );
            }

            let marker = if relayed { "1" } else { "none" };
            let path = format!("127.0.0.1:{backend}/api/preview/{dev}{tail}");
            let mut request = client.get(format!("http://{path}"));
            if relayed {
                request = request.header(WEBRTC_RELAY_HEADER, "1");
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status().as_u16(), 200, "{path} relayed={relayed}");
            assert_eq!(response.text().await.unwrap(), marker, "{path}");
            assert_eq!(
                ws_first_message(&format!("ws://{path}"), relayed).await,
                Ok(marker.to_owned()),
                "{path}"
            );
        }
    }
    shutdown.cancel();
}
