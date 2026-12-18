//! End-to-end integration tests for MVP Link over real TLS on localhost.
//!
//! Everything runs against a real [`ServerHandle`] bound to an ephemeral
//! port: real TCP, real rustls handshakes with the server's ephemeral
//! self-signed certificate, real files on disk and a real WebSocket.
//!
//! Covered flow (see `full_lifecycle_pairing_files_and_disconnect`):
//! code generation → wrong codes → correct pairing → reuse of the code is
//! rejected → path traversal attempts are rejected → mkdir → streaming
//! upload → download content comparison → rename → delete → WebSocket
//! disconnect events → disconnect/stop → old token rejected.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use mvp_link_core::crypto::insecure_client_config;
use mvp_link_core::protocol::{
    disconnect_reasons, error_codes, ErrorResponse, FileEntry, HealthResponse, PairRequest,
    PairResponse, UploadResponse, PROTOCOL_VERSION,
};
use mvp_link_server::ServerHandle;
use reqwest::{Client, Response, StatusCode};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::client_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tokio_util::io::ReaderStream;

type Ws = WebSocketStream<TlsStream<TcpStream>>;

const CLIENT_NAME: &str = "MVP-Test-PC";

struct TestCtx {
    /// Keeps the temporary directory alive for the whole test.
    dir: TempDir,
    /// Shared root folder (`<dir>/share`), canonicalized by the server.
    root: PathBuf,
    handle: ServerHandle,
    base: String,
    client: Client,
}

impl TestCtx {
    async fn start() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("share");
        std::fs::create_dir_all(&root).expect("create shared root");
        let handle = ServerHandle::start(&root, "MVP-Test-Phone", 0)
            .await
            .expect("start server");
        let base = format!("https://127.0.0.1:{}", handle.port());
        let client = make_http_client();
        Self {
            dir,
            root,
            handle,
            base,
            client,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    async fn pair(&self, code: &str) -> PairResponse {
        let response = self
            .client
            .post(self.url("/api/v1/pair"))
            .json(&PairRequest {
                code: code.to_string(),
                client_name: CLIENT_NAME.to_string(),
            })
            .send()
            .await
            .expect("pair request");
        assert_eq!(response.status(), StatusCode::OK);
        response.json().await.expect("pair response body")
    }

    /// Generate a fresh code on the "phone" and pair successfully.
    async fn pair_fresh(&self) -> PairResponse {
        let code = self.handle.regenerate_code();
        self.pair(&code).await
    }

    async fn get_files(&self, token: &str, path: &str) -> Response {
        self.client
            .get(self.url("/api/v1/files"))
            .query(&[("path", path)])
            .bearer_auth(token)
            .send()
            .await
            .expect("list request")
    }

    fn ws_address(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.handle.port()))
    }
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

fn wrong_code_for(code: &str) -> String {
    if code == "000000" {
        "111111".to_string()
    } else {
        "000000".to_string()
    }
}

async fn error_body(response: Response) -> ErrorResponse {
    response.json().await.expect("error JSON body")
}

/// Deterministic, non-trivial payload used for streaming transfer tests.
fn make_payload(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 8);
    let mut state: u64 = 0x1234_5678_9abc_def0;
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

/// Open a TLS connection to the server and perform the WebSocket handshake
/// with `Authorization: Bearer <token>`.
async fn connect_ws(
    addr: SocketAddr,
    token: &str,
) -> Result<Ws, tokio_tungstenite::tungstenite::Error> {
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

    let (ws, _response) = client_async(request, tls_stream).await?;
    Ok(ws)
}

/// Wait for the next `Disconnected` event on the WebSocket (ignoring other
/// frames such as ping/pong).
async fn next_event(ws: &mut Ws, timeout: Duration) -> mvp_link_core::protocol::ServerEvent {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let frame = tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("timed out waiting for WebSocket event")
            .expect("WebSocket stream ended unexpectedly")
            .expect("WebSocket error");
        match frame {
            Message::Text(text) => {
                return serde_json::from_str(text.as_str()).expect("valid ServerEvent JSON");
            }
            Message::Close(frame) => panic!("WebSocket closed without an event: {frame:?}"),
            _ => continue,
        }
    }
}

fn assert_disconnected(event: mvp_link_core::protocol::ServerEvent, expected_reason: &str) {
    match event {
        mvp_link_core::protocol::ServerEvent::Disconnected { reason, message } => {
            assert_eq!(reason, expected_reason);
            assert!(!message.is_empty(), "event should carry a human-readable message");
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Full lifecycle
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_lifecycle_pairing_files_and_disconnect() {
    let ctx = TestCtx::start().await;

    // --- Health is public and carries no secrets -------------------------
    let health: HealthResponse = ctx
        .client
        .get(ctx.url("/api/v1/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health.device_name, "MVP-Test-Phone");
    assert_eq!(health.protocol_version, PROTOCOL_VERSION);
    let health_json = serde_json::to_string(&health).unwrap();
    assert!(!health_json.contains("token"));
    assert!(!health_json.contains("code"));

    // --- Protected endpoints reject missing or bogus tokens --------------
    let response = ctx.get_files("", "").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = error_body(response).await;
    assert_eq!(body.error, error_codes::UNAUTHORIZED);

    let response = ctx.get_files("not-a-real-token", "").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(error_body(response).await.error, error_codes::UNAUTHORIZED);

    // Malformed JSON on /pair -> 400, code survives.
    let response = ctx
        .client
        .post(ctx.url("/api/v1/pair"))
        .header("content-type", "application/json")
        .body("{ this is not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // Unknown endpoint -> 404 JSON.
    let response = ctx.client.get(ctx.url("/api/v1/nope")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(error_body(response).await.error, error_codes::NOT_FOUND_ENDPOINT);

    // --- Code generation -> wrong codes -> correct pairing ---------------
    let code = ctx.handle.current_code().expect("server generated a code");
    assert_eq!(code.len(), 6);
    assert!(code.bytes().all(|b| b.is_ascii_digit()));
    assert!(ctx.handle.code_expires_in_secs().unwrap() <= 90);
    let wrong = wrong_code_for(&code);

    let response = ctx
        .client
        .post(ctx.url("/api/v1/pair"))
        .json(&PairRequest {
            code: wrong.clone(),
            client_name: CLIENT_NAME.into(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = error_body(response).await;
    assert_eq!(body.error, error_codes::INVALID_CODE);
    assert_eq!(body.remaining_attempts, Some(4));

    let response = ctx
        .client
        .post(ctx.url("/api/v1/pair"))
        .json(&PairRequest {
            code: wrong.clone(),
            client_name: CLIENT_NAME.into(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(error_body(response).await.remaining_attempts, Some(3));

    let paired = ctx.pair(&code).await;
    assert_eq!(paired.session_token.len(), 64);
    assert!(paired
        .session_token
        .bytes()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    assert_eq!(paired.expires_in_secs, 3600);
    assert_eq!(paired.device_name, "MVP-Test-Phone");
    let token = paired.session_token.clone();
    assert_eq!(ctx.handle.connected_client().as_deref(), Some(CLIENT_NAME));

    // --- Reusing the consumed code is rejected ----------------------------
    let response = ctx
        .client
        .post(ctx.url("/api/v1/pair"))
        .json(&PairRequest {
            code: code.clone(),
            client_name: "Attacker".into(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(error_body(response).await.error, error_codes::NO_ACTIVE_CODE);
    assert!(ctx.handle.current_code().is_none());
    assert_eq!(ctx.handle.connected_client().as_deref(), Some(CLIENT_NAME));

    // --- Empty listing -----------------------------------------------------
    let response = ctx.get_files(&token, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let entries: Vec<FileEntry> = response.json().await.unwrap();
    assert!(entries.is_empty(), "fresh shared folder must be empty: {entries:?}");

    // --- Path traversal and invalid paths are rejected everywhere --------
    // A secret file lives outside the shared root and must never leak.
    let secret_path = ctx.dir.path().join("secret.txt");
    std::fs::write(&secret_path, b"top secret outside the root").unwrap();
    let secret_str = secret_path.to_string_lossy().into_owned();

    let forbidden_paths_4xx = |status: StatusCode, what: &str| {
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::FORBIDDEN,
            "{what}: expected 400/403, got {status}"
        );
    };

    // List.
    for bad in [
        "..",
        "../",
        "../..",
        "../../Windows",
        "a/../../",
        "..\\..\\",
        secret_str.as_str(),
        "/etc",
        "C:\\Windows",
    ] {
        let response = ctx.get_files(&token, bad).await;
        forbidden_paths_4xx(response.status(), &format!("list {bad:?}"));
        let body = error_body(response).await;
        assert!(
            body.error == error_codes::PATH_FORBIDDEN || body.error == error_codes::INVALID_PATH,
            "list {bad:?}: unexpected error code {}",
            body.error
        );
    }

    // Raw (already percent-encoded) query strings must be rejected as well.
    for raw in [
        "/api/v1/files?path=..%2F..",
        "/api/v1/files/download?path=..%2Fsecret.txt",
    ] {
        let response = ctx
            .client
            .get(format!("{}{raw}", ctx.base))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        forbidden_paths_4xx(response.status(), &format!("raw GET {raw}"));
        assert_eq!(error_body(response).await.error, error_codes::PATH_FORBIDDEN);
    }
    let response = ctx
        .client
        .post(format!("{}/api/v1/files/upload?path=..%2Fevil.txt", ctx.base))
        .bearer_auth(&token)
        .body("malicious")
        .send()
        .await
        .unwrap();
    forbidden_paths_4xx(response.status(), "raw upload ..%2Fevil.txt");
    assert!(!ctx.dir.path().join("evil.txt").exists());
    let response = ctx
        .client
        .delete(format!("{}/api/v1/files?path=..%2Fsecret.txt", ctx.base))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    forbidden_paths_4xx(response.status(), "raw delete ..%2Fsecret.txt");
    assert!(secret_path.exists(), "outside file must not be deleted");

    // Download.
    for bad in [
        "../secret.txt",
        "sub/../../secret.txt",
        secret_str.as_str(),
        "/etc/passwd",
    ] {
        let response = ctx
            .client
            .get(ctx.url("/api/v1/files/download"))
            .query(&[("path", bad)])
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        forbidden_paths_4xx(response.status(), &format!("download {bad:?}"));
        let text = response.text().await.unwrap();
        assert!(!text.contains("top secret"), "secret leaked via {bad:?}");
    }

    // Upload.
    for bad in [
        "../evil.txt",
        "..\\evil.txt",
        "sub/../../evil.txt",
        secret_str.as_str(),
        "C:\\evil.txt",
        "",
    ] {
        let response = ctx
            .client
            .post(ctx.url("/api/v1/files/upload"))
            .query(&[("path", bad)])
            .bearer_auth(&token)
            .body("malicious")
            .send()
            .await
            .unwrap();
        forbidden_paths_4xx(response.status(), &format!("upload {bad:?}"));
    }
    assert!(!ctx.dir.path().join("evil.txt").exists());
    assert!(!ctx.root.join("evil.txt").exists());
    assert!(!ctx.root.join("sub").exists());

    // mkdir.
    for bad in ["../evil_dir", "..\\evil_dir", secret_str.as_str(), ""] {
        let response = ctx
            .client
            .post(ctx.url("/api/v1/files/mkdir"))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "path": bad }))
            .send()
            .await
            .unwrap();
        forbidden_paths_4xx(response.status(), &format!("mkdir {bad:?}"));
    }
    assert!(!ctx.dir.path().join("evil_dir").exists());

    // Rename (both source and destination are checked).
    for (from, to) in [
        ("../secret.txt", "stolen.txt"),
        ("stolen.txt", "../planted.txt"),
        ("../secret.txt", "../planted.txt"),
    ] {
        let response = ctx
            .client
            .post(ctx.url("/api/v1/files/rename"))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "from": from, "to": to }))
            .send()
            .await
            .unwrap();
        forbidden_paths_4xx(response.status(), &format!("rename {from:?} -> {to:?}"));
    }
    assert!(secret_path.exists(), "outside file must be untouched");
    assert!(!ctx.dir.path().join("planted.txt").exists());
    assert!(!ctx.root.join("stolen.txt").exists());

    // Delete: the shared root itself cannot be deleted, traversal is refused.
    for bad in ["", ".", "/", "..", "../", "../secret.txt", "..\\secret.txt"] {
        let response = ctx
            .client
            .delete(ctx.url("/api/v1/files"))
            .query(&[("path", bad)])
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        forbidden_paths_4xx(response.status(), &format!("delete {bad:?}"));
    }
    assert!(secret_path.exists(), "outside file must not be deleted");
    assert!(ctx.root.is_dir(), "shared root must survive");

    // --- mkdir -------------------------------------------------------------
    let response = ctx
        .client
        .post(ctx.url("/api/v1/files/mkdir"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "path": "uj_mappa" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(ctx.root.join("uj_mappa").is_dir());

    let response = ctx
        .client
        .post(ctx.url("/api/v1/files/mkdir"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "path": "uj_mappa" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(error_body(response).await.error, error_codes::ALREADY_EXISTS);

    // --- Streaming upload (3 MiB from a file, chunked by the HTTP client) --
    let payload = make_payload(3 * 1024 * 1024 + 12_345);
    let payload_hash = sha256_hex(&payload);
    let upload_src = ctx.dir.path().join("upload-source.bin");
    std::fs::write(&upload_src, &payload).unwrap();

    let file = tokio::fs::File::open(&upload_src).await.unwrap();
    let body = reqwest::Body::wrap_stream(ReaderStream::with_capacity(file, 64 * 1024));
    let response = ctx
        .client
        .post(ctx.url("/api/v1/files/upload"))
        .query(&[("path", "uj_mappa/nagy.bin")])
        .bearer_auth(&token)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let uploaded: UploadResponse = response.json().await.unwrap();
    assert!(uploaded.ok);
    assert_eq!(uploaded.path, "uj_mappa/nagy.bin");
    assert_eq!(uploaded.size, payload.len() as u64);

    let on_disk = std::fs::read(ctx.root.join("uj_mappa").join("nagy.bin")).unwrap();
    assert_eq!(on_disk.len(), payload.len());
    assert_eq!(sha256_hex(&on_disk), payload_hash);
    assert!(
        !ctx.root.join("uj_mappa").join("nagy.bin.part").exists(),
        ".part file must be renamed away on success"
    );

    // A second, small file with a Hungarian name (UTF-8 + Content-Disposition).
    let unicode_name = "árvíztűrő.txt";
    let unicode_content = "Üdv a telefonról!\n".as_bytes();
    let response = ctx
        .client
        .post(ctx.url("/api/v1/files/upload"))
        .query(&[("path", &format!("uj_mappa/{unicode_name}"))])
        .bearer_auth(&token)
        .body(unicode_content.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let uploaded: UploadResponse = response.json().await.unwrap();
    assert_eq!(uploaded.path, format!("uj_mappa/{unicode_name}"));
    assert_eq!(uploaded.size, unicode_content.len() as u64);

    // --- Listing shows both files with metadata ---------------------------
    let response = ctx.get_files(&token, "uj_mappa").await;
    assert_eq!(response.status(), StatusCode::OK);
    let entries: Vec<FileEntry> = response.json().await.unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["nagy.bin", unicode_name]);
    let big = &entries[0];
    assert!(!big.is_dir);
    assert_eq!(big.path, "uj_mappa/nagy.bin");
    assert_eq!(big.size, payload.len() as u64);
    assert!(big.modified_at > 0, "mtime should be populated");

    let root_entries: Vec<FileEntry> = ctx.get_files(&token, "").await.json().await.unwrap();
    assert_eq!(root_entries.len(), 1);
    assert!(root_entries[0].is_dir);
    assert_eq!(root_entries[0].name, "uj_mappa");
    assert_eq!(root_entries[0].path, "uj_mappa");

    // --- Streaming download: headers + byte-for-byte content match ---------
    let response = ctx
        .client
        .get(ctx.url("/api/v1/files/download"))
        .query(&[("path", "uj_mappa/nagy.bin")])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-length").unwrap().to_str().unwrap(),
        payload.len().to_string()
    );
    assert_eq!(
        response.headers().get("content-type").unwrap().to_str().unwrap(),
        "application/octet-stream"
    );
    let disposition = response
        .headers()
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(disposition.starts_with("attachment;"));
    assert!(disposition.contains("filename=\"nagy.bin\""), "{disposition}");
    assert!(disposition.contains("filename*=UTF-8''nagy.bin"), "{disposition}");

    // Stream the response in chunks into a hasher instead of buffering it
    // as one `bytes()` blob – mirrors what the desktop client does.
    let mut hasher = Sha256::new();
    let mut downloaded_len: u64 = 0;
    let mut download_chunks = 0usize;
    let mut response = response;
    while let Some(chunk) = response.chunk().await.unwrap() {
        hasher.update(&chunk);
        downloaded_len += chunk.len() as u64;
        download_chunks += 1;
    }
    assert_eq!(downloaded_len, payload.len() as u64);
    assert!(download_chunks > 1, "download should arrive in multiple chunks");
    let downloaded_hash: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(downloaded_hash, payload_hash, "downloaded bytes differ from uploaded bytes");

    // Unicode file: Content-Disposition is ASCII and carries the encoded name.
    let response = ctx
        .client
        .get(ctx.url("/api/v1/files/download"))
        .query(&[("path", &format!("uj_mappa/{unicode_name}"))])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let disposition = response
        .headers()
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(disposition.is_ascii());
    assert!(disposition.contains("filename*=UTF-8''"), "{disposition}");
    assert!(
        disposition.contains("%C3%A1rv%C3%ADzt%C5%B1r%C5%91.txt"),
        "{disposition}"
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), unicode_content);

    // Directory download -> 400, missing file -> 404.
    let response = ctx
        .client
        .get(ctx.url("/api/v1/files/download"))
        .query(&[("path", "uj_mappa")])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error_body(response).await.error, error_codes::IS_A_DIRECTORY);

    let response = ctx
        .client
        .get(ctx.url("/api/v1/files/download"))
        .query(&[("path", "uj_mappa/nincs.txt")])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(error_body(response).await.error, error_codes::NOT_FOUND);

    // --- Overwriting an existing file via upload replaces it atomically ----
    let response = ctx
        .client
        .post(ctx.url("/api/v1/files/upload"))
        .query(&[("path", "uj_mappa/nagy.bin")])
        .bearer_auth(&token)
        .body("small replacement")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let uploaded: UploadResponse = response.json().await.unwrap();
    assert_eq!(uploaded.size, 17);
    assert_eq!(
        std::fs::read(ctx.root.join("uj_mappa").join("nagy.bin")).unwrap(),
        b"small replacement"
    );
    assert!(!ctx.root.join("uj_mappa").join("nagy.bin.part").exists());

    // --- Rename -------------------------------------------------------------
    let response = ctx
        .client
        .post(ctx.url("/api/v1/files/rename"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "from": "uj_mappa/nagy.bin",
            "to": "uj_mappa/atnevezve.bin"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!ctx.root.join("uj_mappa").join("nagy.bin").exists());
    assert_eq!(
        std::fs::read(ctx.root.join("uj_mappa").join("atnevezve.bin")).unwrap(),
        b"small replacement"
    );

    // Old name is gone, new name is listed.
    let response = ctx
        .client
        .get(ctx.url("/api/v1/files/download"))
        .query(&[("path", "uj_mappa/nagy.bin")])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let entries: Vec<FileEntry> = ctx.get_files(&token, "uj_mappa").await.json().await.unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["atnevezve.bin", unicode_name]);

    // Renaming a missing source -> 404, onto an existing name -> 409,
    // destination folder missing -> 404.
    for (payload, expected) in [
        (
            serde_json::json!({ "from": "uj_mappa/nincs.bin", "to": "uj_mappa/x.bin" }),
            StatusCode::NOT_FOUND,
        ),
        (
            serde_json::json!({ "from": "uj_mappa/atnevezve.bin", "to": "uj_mappa/árvíztűrő.txt" }),
            StatusCode::CONFLICT,
        ),
        (
            serde_json::json!({ "from": "uj_mappa/atnevezve.bin", "to": "nincs_ilyen/x.bin" }),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let response = ctx
            .client
            .post(ctx.url("/api/v1/files/rename"))
            .bearer_auth(&token)
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "payload {payload}");
    }

    // --- Delete file, then delete folder recursively -----------------------
    let response = ctx
        .client
        .delete(ctx.url("/api/v1/files"))
        .query(&[("path", "uj_mappa/atnevezve.bin")])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!ctx.root.join("uj_mappa").join("atnevezve.bin").exists());

    let response = ctx
        .client
        .delete(ctx.url("/api/v1/files"))
        .query(&[("path", "uj_mappa/atnevezve.bin")])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = ctx
        .client
        .delete(ctx.url("/api/v1/files"))
        .query(&[("path", "uj_mappa")])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!ctx.root.join("uj_mappa").exists(), "non-empty folder must be removed recursively");
    assert!(ctx.root.is_dir());
    let entries: Vec<FileEntry> = ctx.get_files(&token, "").await.json().await.unwrap();
    assert!(entries.is_empty());

    // --- WebSocket: bad token is refused at the handshake -----------------
    match connect_ws(ctx.ws_address(), "invalid-token").await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        Err(other) => panic!("expected HTTP 401 handshake error, got {other:?}"),
        Ok(_) => panic!("WebSocket handshake with a bad token must fail"),
    }

    // --- Host-side disconnect: WS gets Disconnected, token dies at once ----
    let mut ws = connect_ws(ctx.ws_address(), &token).await.expect("WS connect");
    assert_eq!(ctx.handle.disconnect().as_deref(), Some(CLIENT_NAME));
    assert_eq!(ctx.handle.disconnect(), None, "second disconnect is a no-op");

    let event = next_event(&mut ws, Duration::from_secs(3)).await;
    assert_disconnected(event, disconnect_reasons::BY_HOST);

    let response = ctx.get_files(&token, "").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(error_body(response).await.error, error_codes::UNAUTHORIZED);

    // --- Client-initiated disconnect via POST /api/v1/disconnect -----------
    let paired = ctx.pair_fresh().await;
    let token2 = paired.session_token;
    let mut ws2 = connect_ws(ctx.ws_address(), &token2).await.expect("WS connect 2");

    let response = ctx
        .client
        .post(ctx.url("/api/v1/disconnect"))
        .bearer_auth(&token2)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let event = next_event(&mut ws2, Duration::from_secs(3)).await;
    assert_disconnected(event, disconnect_reasons::BY_CLIENT);

    // Reusing the token after disconnect is immediately rejected.
    let response = ctx.get_files(&token2, "").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(error_body(response).await.error, error_codes::UNAUTHORIZED);
    assert_eq!(ctx.handle.connected_client(), None);

    // Calling disconnect again with the dead token -> 401.
    let response = ctx
        .client
        .post(ctx.url("/api/v1/disconnect"))
        .bearer_auth(&token2)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // --- Single-session model: a new pairing replaces the old session ------
    let first = ctx.pair_fresh().await;
    let mut ws_first = connect_ws(ctx.ws_address(), &first.session_token)
        .await
        .expect("WS connect first");
    let second = ctx.pair_fresh().await;
    assert_ne!(first.session_token, second.session_token);

    let event = next_event(&mut ws_first, Duration::from_secs(3)).await;
    assert_disconnected(event, disconnect_reasons::SESSION_REPLACED);
    let response = ctx.get_files(&first.session_token, "").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // The second session is fully usable.
    let response = ctx.get_files(&second.session_token, "").await;
    assert_eq!(response.status(), StatusCode::OK);

    // --- Server stop (availability off): WS notified, token dead ----------
    let mut ws_second = connect_ws(ctx.ws_address(), &second.session_token)
        .await
        .expect("WS connect second");
    let stop_handle = ctx.handle.clone();
    let stopper = tokio::spawn(async move { stop_handle.stop().await });
    let event = next_event(&mut ws_second, Duration::from_secs(3)).await;
    assert_disconnected(event, disconnect_reasons::SERVER_STOPPED);
    stopper.await.unwrap();

    assert!(!ctx.handle.is_running());
    assert_eq!(ctx.handle.current_code(), None);
    assert_eq!(ctx.handle.connected_client(), None);
    let err = ctx
        .client
        .get(ctx.url("/api/v1/files"))
        .bearer_auth(&second.session_token)
        .send()
        .await
        .expect_err("stopped server must not accept requests");
    assert!(err.is_connect() || err.is_request(), "unexpected error: {err}");

    // --- Restart on a new port: the old token is still rejected (401) ------
    let restarted = ServerHandle::start(&ctx.root, "MVP-Test-Phone", 0)
        .await
        .expect("restart server");
    let new_base = format!("https://127.0.0.1:{}", restarted.port());
    let response = ctx
        .client
        .get(format!("{new_base}/api/v1/files"))
        .bearer_auth(&second.session_token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(error_body(response).await.error, error_codes::UNAUTHORIZED);
    let new_code = restarted.current_code().expect("fresh code after restart");
    assert_eq!(new_code.len(), 6);
    restarted.stop().await;
    assert!(!restarted.is_running());
}

// ---------------------------------------------------------------------------
// 2. Brute-force protection
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn five_wrong_attempts_lock_pairing_until_a_new_code_is_generated() {
    let ctx = TestCtx::start().await;
    let code = ctx.handle.current_code().unwrap();
    let wrong = wrong_code_for(&code);

    let attempt = |candidate: String| {
        let client = ctx.client.clone();
        let url = ctx.url("/api/v1/pair");
        async move {
            client
                .post(url)
                .json(&PairRequest {
                    code: candidate,
                    client_name: "Brute-Force-Bot".into(),
                })
                .send()
                .await
                .unwrap()
        }
    };

    // Attempts 1..=4: 403 with a decreasing remaining-attempts counter.
    for expected_remaining in [4u32, 3, 2, 1] {
        let response = attempt(wrong.clone()).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = error_body(response).await;
        assert_eq!(body.error, error_codes::INVALID_CODE);
        assert_eq!(body.remaining_attempts, Some(expected_remaining));
    }
    // Fifth wrong attempt -> locked (429) with Retry-After.
    let response = attempt(wrong.clone()).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers().contains_key("retry-after"));
    let body = error_body(response).await;
    assert_eq!(body.error, error_codes::CODE_LOCKED);
    let retry_after = body.retry_after_secs.expect("retry_after_secs present");
    assert!((1..=30).contains(&retry_after), "retry_after_secs = {retry_after}");

    // Even the correct code is now refused: it was burned.
    let response = attempt(code.clone()).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error_body(response).await.error, error_codes::CODE_LOCKED);
    assert!(ctx.handle.is_locked());
    assert_eq!(ctx.handle.current_code(), None);
    assert_eq!(ctx.handle.code_expires_in_secs(), None);

    // The phone generates a new code -> lockout cleared, pairing works again.
    let fresh = ctx.handle.regenerate_code();
    assert!(!ctx.handle.is_locked());
    assert_eq!(fresh.len(), 6);
    let response = attempt(fresh).await;
    assert_eq!(response.status(), StatusCode::OK);
    let paired: PairResponse = response.json().await.unwrap();
    assert_eq!(paired.session_token.len(), 64);
    assert_eq!(ctx.handle.connected_client().as_deref(), Some("Brute-Force-Bot"));
    assert!(ctx.handle.current_code().is_none());
    ctx.handle.stop().await;
}

// ---------------------------------------------------------------------------
// 3. Aborted upload cleans up its .part file
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aborted_upload_removes_part_file_and_keeps_server_healthy() {
    let ctx = TestCtx::start().await;
    let token = ctx.pair_fresh().await.session_token;

    // Open a raw TLS connection and announce a large body, send only a few
    // kilobytes, then drop the connection mid-stream.
    let tls = insecure_client_config().unwrap();
    let connector = TlsConnector::from(Arc::new(tls));
    let tcp = TcpStream::connect(ctx.ws_address()).await.unwrap();
    let domain = ServerName::try_from("localhost").unwrap().to_owned();
    let mut stream = connector.connect(domain, tcp).await.unwrap();

    let head = format!(
        "POST /api/v1/files/upload?path=feltoltes.bin HTTP/1.1\r\n\
         Host: 127.0.0.1:{}\r\n\
         Authorization: Bearer {token}\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: 5000000\r\n\
         Connection: close\r\n\r\n",
        ctx.handle.port()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&vec![0x5Au8; 64 * 1024]).await.unwrap();
    stream.flush().await.unwrap();

    // Give the server a moment to start writing the .part file, then abort.
    tokio::time::sleep(Duration::from_millis(150)).await;
    drop(stream);

    // The .part file must disappear and the destination must not exist.
    let part = ctx.root.join("feltoltes.bin.part");
    let dest = ctx.root.join("feltoltes.bin");
    let mut cleaned = false;
    for _ in 0..80 {
        if !part.exists() && !dest.exists() {
            cleaned = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(cleaned, ".part file was not cleaned up after the aborted upload");
    assert!(!dest.exists());
    assert!(!Path::new(&part).exists());

    // The server and the session are still fully functional.
    let response = ctx.get_files(&token, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let entries: Vec<FileEntry> = response.json().await.unwrap();
    assert!(entries.is_empty(), "aborted upload must not leave entries: {entries:?}");

    // Uploading the same name afterwards works normally.
    let response = ctx
        .client
        .post(ctx.url("/api/v1/files/upload"))
        .query(&[("path", "feltoltes.bin")])
        .bearer_auth(&token)
        .body("complete content")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        std::fs::read(ctx.root.join("feltoltes.bin")).unwrap(),
        b"complete content"
    );

    ctx.handle.stop().await;
}
