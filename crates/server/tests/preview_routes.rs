use std::{fs, future::Future, time::Duration};

use axum::{
    Router,
    extract::ws::{Message, WebSocketUpgrade, rejection::WebSocketUpgradeRejection},
    http::{HeaderMap, HeaderValue},
    response::IntoResponse,
};
use deployment::Deployment;
use futures_util::StreamExt;
use local_deployment::LocalDeployment;
use relay_control::signing::{
    NONCE_HEADER, REQUEST_SIGNATURE_HEADER, RelaySigningService, SIGNING_SESSION_HEADER,
    TIMESTAMP_HEADER,
};
use relay_webrtc::WEBRTC_RELAY_HEADER;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

async fn network_deadline<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("network operation timed out")
}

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
                        let _ = network_deadline(socket.send(Message::Text(marker.into()))).await;
                    })
                    .into_response(),
                Err(_) => marker.into_response(),
            }
        },
    );
    let listener = network_deadline(TcpListener::bind("127.0.0.1:0"))
        .await
        .unwrap();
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
    match network_deadline(tokio_tungstenite::connect_async(request)).await {
        Ok((mut socket, _)) => {
            let message = network_deadline(socket.next()).await.unwrap().unwrap();
            Ok(message.into_text().unwrap().as_str().to_owned())
        }
        Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
        Err(error) => panic!("{url}: {error}"),
    }
}

async fn tunnel_ws_first_message(
    url: &str,
    signing: &RelaySigningService,
    session: Uuid,
) -> String {
    let mut request = url.into_client_request().unwrap();
    let path = request.uri().path_and_query().unwrap().as_str();
    let signature = signing.sign_request(session, "GET", path, b"");
    let headers = request.headers_mut();
    headers.insert(relay_client::RELAY_HEADER, HeaderValue::from_static("1"));
    headers.insert(SIGNING_SESSION_HEADER, session.to_string().parse().unwrap());
    headers.insert(
        TIMESTAMP_HEADER,
        signature.timestamp.to_string().parse().unwrap(),
    );
    headers.insert(NONCE_HEADER, signature.nonce.to_string().parse().unwrap());
    headers.insert(
        REQUEST_SIGNATURE_HEADER,
        signature.signature_b64.parse().unwrap(),
    );
    let (socket, _) = network_deadline(tokio_tungstenite::connect_async(request))
        .await
        .unwrap();
    let mut socket = relay_ws::signed_tungstenite_websocket(signing, &signature, socket)
        .await
        .unwrap();
    let message = network_deadline(socket.recv()).await.unwrap().unwrap();
    message.into_text().unwrap().as_str().to_owned()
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
    let peer =
        RelaySigningService::new(ed25519_dalek::SigningKey::generate(&mut rand::thread_rng()));
    let relay = deployment.relay_signing();
    let session = relay.create_session(peer.server_public_key()).await;
    peer.register_session(session, relay.server_public_key())
        .await;

    // Serve the app as startup does, on runtime ports.
    let backend_listener = network_deadline(TcpListener::bind("127.0.0.1:0"))
        .await
        .unwrap();
    let proxy_listener = network_deadline(TcpListener::bind("127.0.0.1:0"))
        .await
        .unwrap();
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
                let response = network_deadline(request.send()).await.unwrap();
                assert_eq!(response.status().as_u16(), 403, "{path} relayed={relayed}");
                assert_eq!(
                    network_deadline(response.text()).await.unwrap(),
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
            let response = network_deadline(request.send()).await.unwrap();
            assert_eq!(response.status().as_u16(), 200, "{path} relayed={relayed}");
            assert_eq!(
                network_deadline(response.text()).await.unwrap(),
                marker,
                "{path}"
            );
            assert_eq!(
                ws_first_message(&format!("ws://{path}"), relayed).await,
                Ok(marker.to_owned()),
                "{path}"
            );
        }
    }
    for tail in ["", "/api/health"] {
        let url = format!("ws://127.0.0.1:{backend}/api/preview/{dev}{tail}");
        assert_eq!(
            tunnel_ws_first_message(&url, &peer, session).await,
            "1",
            "{url}"
        );
    }
    shutdown.cancel();
}
