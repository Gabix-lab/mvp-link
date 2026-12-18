//! Smoke test against the **real Android app** running the embedded server
//! (normally in an emulator), reached through `adb forward`.
//!
//! Unlike `pairing_and_transfer.rs` (which starts an in-process
//! [`mvp_link_server::ServerHandle`]), this test talks to the phone's
//! `mobile-ffi` binary through the app's `LinkService`: the one-time code is
//! the one displayed on the phone, and the "host actions" (disconnect client,
//! turn availability off) are performed by tapping the phone's UI.
//!
//! The test is ignored by default because it needs a running device:
//!
//! ```powershell
//! adb forward tcp:47123 tcp:47123
//! $env:MVP_LINK_ANDROID_OTP = "123456"        # the code shown on the phone
//! cargo test --test android_emulator_smoke -- --ignored --nocapture
//! ```
//!
//! Environment variables:
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `MVP_LINK_ANDROID_ADDR` | `127.0.0.1:47123` | forwarded address of the phone's server |
//! | `MVP_LINK_ANDROID_OTP` | – (required) | the 6-digit code currently shown on the phone |
//! | `MVP_LINK_ANDROID_PHASE` | `files` | `files` = pairing + file operations; `ws` = wait for a host-initiated `Disconnected` |
//! | `MVP_LINK_ANDROID_EXPECT_REASON` | `disconnected_by_host` | expected reason in the `ws` phase (`server_stopped` when turning availability off) |
//! | `MVP_LINK_ANDROID_WS_WAIT_SECS` | `90` | how long the `ws` phase waits for the host action |
//!
//! The `ws` phase prints `WS_READY` on stdout right after pairing and then
//! blocks until the phone sends the `Disconnected` event, so the operator (or
//! a script) can tap „Kliens bontása” / „Elérhetőség kikapcsolása” on the
//! phone in the meantime. After the event it checks that the old token is
//! rejected with 401.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use mvp_link_core::crypto::insecure_client_config;
use mvp_link_core::protocol::{
    ErrorResponse, FileEntry, HealthResponse, MkdirRequest, PairRequest, PairResponse, RenameRequest,
    ServerEvent, UploadResponse, PROTOCOL_VERSION,
};
use reqwest::{Body, Client, Response, StatusCode};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_tungstenite::client_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header;
use tokio_tungstenite::WebSocketStream;
use tokio_util::io::ReaderStream;

type Ws = WebSocketStream<TlsStream<TcpStream>>;

const CLIENT_NAME: &str = "MVP-Android-Smoke";

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn addr() -> SocketAddr {
    env_or("MVP_LINK_ANDROID_ADDR", "127.0.0.1:47123")
        .parse()
        .expect("MVP_LINK_ANDROID_ADDR must be host:port")
}

fn otp() -> String {
    std::env::var("MVP_LINK_ANDROID_OTP").expect(
        "MVP_LINK_ANDROID_OTP must contain the 6-digit code currently shown on the phone",
    )
}

fn make_http_client() -> Client {
    let tls = insecure_client_config().expect("client TLS config");
    Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()
        .expect("HTTP client")
}

async fn error_body(response: Response) -> ErrorResponse {
    response.json().await.expect("error JSON body")
}

fn make_payload(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 8);
    let mut state: u64 = 0x0f1e_2d3c_4b5a_6978;
    while out.len() < len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Open the authenticated event WebSocket on the phone's server.
async fn connect_ws(addr: SocketAddr, token: &str) -> Ws {
    let tls = insecure_client_config().expect("client TLS config");
    let connector = TlsConnector::from(Arc::new(tls));
    let tcp = TcpStream::connect(addr).await.expect("TCP connect");
    let domain = ServerName::try_from("localhost").expect("server name").to_owned();
    let tls_stream = connector.connect(domain, tcp).await.expect("TLS handshake");

    let mut request = format!("wss://127.0.0.1:{}/api/v1/events", addr.port())
        .into_client_request()
        .expect("WS request");
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().expect("auth header"),
    );
    let (ws, _response) = client_async(request, tls_stream).await.expect("WS handshake");
    ws
}

/// Wait for the next `Disconnected` event on the WebSocket.
async fn next_disconnected(ws: &mut Ws, timeout: Duration) -> (String, String) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let frame = tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("timed out waiting for the phone's Disconnected event")
            .expect("WebSocket stream ended unexpectedly")
            .expect("WebSocket error");
        match frame {
            Message::Text(text) => match serde_json::from_str::<ServerEvent>(text.as_str())
                .expect("valid ServerEvent JSON")
            {
                ServerEvent::Disconnected { reason, message } => return (reason, message),
            },
            Message::Close(frame) => panic!("WebSocket closed without an event: {frame:?}"),
            _ => continue,
        }
    }
}

async fn health_and_pair(client: &Client, base: &str, code: &str) -> PairResponse {
    // Public health endpoint.
    let health_response = client
        .get(format!("{base}/api/v1/health"))
        .send()
        .await
        .expect("health request");
    assert_eq!(health_response.status(), StatusCode::OK, "health must be public");
    let health: HealthResponse = health_response.json().await.expect("health body");
    assert_eq!(health.protocol_version, PROTOCOL_VERSION);
    assert!(!health.device_name.trim().is_empty(), "device name must not be empty");
    println!("health: device_name={:?}", health.device_name);

    // A wrong code is rejected and burns one attempt, without breaking pairing.
    let wrong = if code == "000000" { "111111" } else { "000000" };
    let wrong_response = client
        .post(format!("{base}/api/v1/pair"))
        .json(&PairRequest {
            code: wrong.to_string(),
            client_name: CLIENT_NAME.to_string(),
        })
        .send()
        .await
        .expect("wrong pair request");
    assert_eq!(wrong_response.status(), StatusCode::FORBIDDEN);
    let wrong_body = error_body(wrong_response).await;
    assert_eq!(wrong_body.error, mvp_link_core::protocol::error_codes::INVALID_CODE);
    assert_eq!(wrong_body.remaining_attempts, Some(4));

    // The real code pairs once.
    let pair_response = client
        .post(format!("{base}/api/v1/pair"))
        .json(&PairRequest {
            code: code.to_string(),
            client_name: CLIENT_NAME.to_string(),
        })
        .send()
        .await
        .expect("pair request");
    assert_eq!(
        pair_response.status(),
        StatusCode::OK,
        "pairing with the code shown on the phone must succeed"
    );
    let pair: PairResponse = pair_response.json().await.expect("pair body");
    assert_eq!(pair.device_name, health.device_name);
    assert_eq!(pair.session_token.len(), 64);

    // The one-time code can never be reused.
    let reuse = client
        .post(format!("{base}/api/v1/pair"))
        .json(&PairRequest {
            code: code.to_string(),
            client_name: "Reuse-Attempt".to_string(),
        })
        .send()
        .await
        .expect("reuse pair request");
    assert_eq!(reuse.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        error_body(reuse).await.error,
        mvp_link_core::protocol::error_codes::NO_ACTIVE_CODE
    );

    pair
}

/// Phase `files`: pairing + the complete file workflow on the phone's shared
/// folder, with a real streaming upload and download.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the MVP Link app running on an Android device/emulator (see module docs)"]
async fn android_emulator_files_and_pairing() {
    assert_eq!(
        env_or("MVP_LINK_ANDROID_PHASE", "files"),
        "files",
        "this test is the `files` phase; run the `ws` phase separately"
    );
    let addr = addr();
    let base = format!("https://{addr}");
    let client = make_http_client();
    let pair = health_and_pair(&client, &base, &otp()).await;
    let token = pair.session_token.clone();

    // Unauthenticated access is refused.
    let unauth = client
        .get(format!("{base}/api/v1/files"))
        .send()
        .await
        .expect("unauth list request");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Fresh folder for this run.
    let folder = format!("smoke-{}", std::process::id());
    let mkdir = client
        .post(format!("{base}/api/v1/files/mkdir"))
        .bearer_auth(&token)
        .json(&MkdirRequest { path: folder.clone() })
        .send()
        .await
        .expect("mkdir request");
    assert_eq!(mkdir.status(), StatusCode::OK, "mkdir must succeed");

    let duplicate = client
        .post(format!("{base}/api/v1/files/mkdir"))
        .bearer_auth(&token)
        .json(&MkdirRequest { path: folder.clone() })
        .send()
        .await
        .expect("duplicate mkdir request");
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);

    // Path traversal is refused even through the raw query string.
    for path in ["../", "..%2F..%2Fetc", "/etc/passwd", "a/../../b"] {
        let response = client
            .get(format!("{base}/api/v1/files?path={path}"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("traversal request");
        assert!(
            response.status() == StatusCode::BAD_REQUEST
                || response.status() == StatusCode::FORBIDDEN,
            "traversal path {path:?} must be rejected, got {}",
            response.status()
        );
    }

    // Streaming upload of 1.5 MiB.
    let payload = make_payload(1_572_864);
    let expected_hash = sha256_hex(&payload);
    let remote_file = format!("{folder}/payload.bin");
    let upload = client
        .post(format!("{base}/api/v1/files/upload"))
        .query(&[("path", remote_file.as_str())])
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::wrap_stream(ReaderStream::with_capacity(
            std::io::Cursor::new(payload.clone()),
            64 * 1024,
        )))
        .send()
        .await
        .expect("upload request");
    assert_eq!(upload.status(), StatusCode::OK, "upload must succeed");
    let uploaded: UploadResponse = upload.json().await.expect("upload body");
    assert_eq!(uploaded.path, remote_file);
    assert_eq!(uploaded.size, payload.len() as u64);

    // Listing shows the file with its size.
    let listing = client
        .get(format!("{base}/api/v1/files"))
        .query(&[("path", folder.as_str())])
        .bearer_auth(&token)
        .send()
        .await
        .expect("list request");
    assert_eq!(listing.status(), StatusCode::OK);
    let entries: Vec<FileEntry> = listing.json().await.expect("list body");
    let entry = entries
        .iter()
        .find(|entry| entry.name == "payload.bin")
        .expect("uploaded file must be listed");
    assert!(!entry.is_dir);
    assert_eq!(entry.size, payload.len() as u64);

    // Download and compare SHA-256.
    let download = client
        .get(format!("{base}/api/v1/files/download"))
        .query(&[("path", remote_file.as_str())])
        .bearer_auth(&token)
        .send()
        .await
        .expect("download request");
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(download.content_length(), Some(payload.len() as u64));
    let downloaded = download.bytes().await.expect("download body");
    assert_eq!(downloaded.len(), payload.len());
    assert_eq!(sha256_hex(&downloaded), expected_hash, "content must survive the round trip");

    // Rename, then the old name is gone.
    let renamed = format!("{folder}/renamed.bin");
    let rename = client
        .post(format!("{base}/api/v1/files/rename"))
        .bearer_auth(&token)
        .json(&RenameRequest {
            from: remote_file.clone(),
            to: renamed.clone(),
        })
        .send()
        .await
        .expect("rename request");
    assert_eq!(rename.status(), StatusCode::OK);
    let old = client
        .get(format!("{base}/api/v1/files/download"))
        .query(&[("path", remote_file.as_str())])
        .bearer_auth(&token)
        .send()
        .await
        .expect("old download request");
    assert_eq!(old.status(), StatusCode::NOT_FOUND);

    // Delete the folder recursively and verify it is gone.
    let delete = client
        .delete(format!("{base}/api/v1/files"))
        .query(&[("path", folder.as_str())])
        .bearer_auth(&token)
        .send()
        .await
        .expect("delete request");
    assert_eq!(delete.status(), StatusCode::OK);
    let gone = client
        .get(format!("{base}/api/v1/files"))
        .query(&[("path", folder.as_str())])
        .bearer_auth(&token)
        .send()
        .await
        .expect("list deleted request");
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);

    println!("SMOKE-FILES-OK");
}

/// Phase `ws`: pair, open the event WebSocket, then wait for the phone to send
/// `Disconnected` (the operator taps „Kliens bontása” or turns availability
/// off on the phone) and verify the old token is dead afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the MVP Link app running on an Android device/emulator (see module docs)"]
async fn android_emulator_host_disconnect_event() {
    assert_eq!(
        env_or("MVP_LINK_ANDROID_PHASE", "files"),
        "ws",
        "this test is the `ws` phase; set MVP_LINK_ANDROID_PHASE=ws"
    );
    let addr = addr();
    let base = format!("https://{addr}");
    let client = make_http_client();
    let pair = health_and_pair(&client, &base, &otp()).await;
    let token = pair.session_token.clone();

    let mut ws = connect_ws(addr, &token).await;
    println!("WS_READY – tap the host action on the phone now");

    let wait_secs: u64 = env_or("MVP_LINK_ANDROID_WS_WAIT_SECS", "90")
        .parse()
        .expect("MVP_LINK_ANDROID_WS_WAIT_SECS must be a number");
    let (reason, message) = next_disconnected(&mut ws, Duration::from_secs(wait_secs)).await;
    let expected = env_or("MVP_LINK_ANDROID_EXPECT_REASON", "disconnected_by_host");
    println!("received Disconnected: reason={reason} message={message:?}");
    assert_eq!(reason, expected, "unexpected disconnect reason");
    assert!(!message.is_empty());

    // The token must be useless immediately after the event.
    let after = client
        .get(format!("{base}/api/v1/files"))
        .bearer_auth(&token)
        .send()
        .await;
    if reason == "server_stopped" {
        // Availability was turned off: the listener is gone, so the request
        // must either fail at the transport level or be refused with 401.
        match after {
            Ok(response) => assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "after turning availability off, the old token must be rejected"
            ),
            Err(err) => println!("server closed the listener as expected: {err}"),
        }
    } else {
        let response = after.expect("post-disconnect list request");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "old token must be rejected after Disconnected"
        );
    }

    println!("SMOKE-WS-OK");
}
