//! HTTP/REST and WebSocket handlers (axum).
//!
//! Route overview (all over TLS):
//!
//! | Method | Path | Auth | Purpose |
//! |--------|------|------|---------|
//! | GET    | `/api/v1/health` | – | device name + protocol version |
//! | POST   | `/api/v1/pair` | – | exchange OTP for a session token |
//! | POST   | `/api/v1/disconnect` | Bearer | revoke the current session |
//! | GET    | `/api/v1/files?path=` | Bearer | list a folder |
//! | GET    | `/api/v1/files/download?path=` | Bearer | stream a file |
//! | POST   | `/api/v1/files/upload?path=` | Bearer | stream a file into the shared folder |
//! | POST   | `/api/v1/files/mkdir` | Bearer | create a folder |
//! | POST   | `/api/v1/files/rename` | Bearer | rename / move |
//! | DELETE | `/api/v1/files?path=` | Bearer | delete file or folder |
//! | GET    | `/api/v1/events` | Bearer (WebSocket) | session events (`Disconnected`) |

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use axum::body::Body;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Extension, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::TryStreamExt;
use mvp_link_core::auth::PairingState;
use mvp_link_core::error::{AuthError, LinkError};
use mvp_link_core::fs;
use mvp_link_core::protocol::{
    disconnected_event, disconnect_reasons, error_codes, ErrorResponse, FileEntry, HealthResponse,
    MkdirRequest, OkResponse, PairRequest, PairResponse, PathQuery, RenameRequest, ServerEvent,
    UploadResponse, API_PREFIX, PROTOCOL_VERSION,
};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use tokio::io::AsyncRead;
use tokio::sync::broadcast;
use tokio_util::io::{ReaderStream, StreamReader};
use tracing::{debug, warn};

/// Shared server state used by every handler and by [`crate::ServerHandle`].
pub struct AppState {
    /// Canonical path of the folder that may be accessed remotely.
    pub shared_root: PathBuf,
    /// Name shown to clients (health response, pair response, mDNS TXT).
    pub device_name: String,
    /// OTP + session state machine (guarded by a short-lived std mutex).
    pub pairing: Mutex<PairingState>,
    /// Fan-out channel for session events (WebSocket subscribers).
    pub events: broadcast::Sender<SessionBroadcast>,
    /// When the server was started (diagnostics).
    pub started_at: Instant,
}

/// A session event tagged with the session token it belongs to.
///
/// Tagging guarantees that a WebSocket only receives `Disconnected` when its
/// *own* session ended, and never sees events of a session that replaced it.
#[derive(Debug, Clone)]
pub struct SessionBroadcast {
    pub token: String,
    pub event: ServerEvent,
}

/// The validated bearer token of the current request (inserted by
/// [`require_auth`] so WebSocket handlers can identify their session).
#[derive(Clone)]
struct AuthToken(String);

/// Lock the pairing state, recovering from a poisoned mutex (a panic in
/// another handler must not take the whole server down).
pub(crate) fn lock_pairing(state: &AppState) -> MutexGuard<'_, PairingState> {
    state
        .pairing
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Build the complete axum router. The returned router has no state left
/// (`Router<()>`) and can be served directly.
pub fn build_router(state: Arc<AppState>) -> Router {
    let protected = Router::new()
        .route("/disconnect", post(disconnect))
        .route("/files", get(list_files).delete(delete_entry))
        .route("/files/download", get(download_file))
        .route(
            "/files/upload",
            post(upload_file).layer(DefaultBodyLimit::disable()),
        )
        .route("/files/mkdir", post(make_dir))
        .route("/files/rename", post(rename_entry))
        .route("/events", get(events_ws))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));

    let public = Router::new()
        .route("/health", get(health))
        .route("/pair", post(pair));

    Router::new()
        .nest(API_PREFIX, public.merge(protected))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Error helpers
// ---------------------------------------------------------------------------

fn json_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (status, Json(ErrorResponse::new(code, message))).into_response()
}

fn unauthorized(message: &str) -> Response {
    let mut response = json_error(StatusCode::UNAUTHORIZED, error_codes::UNAUTHORIZED, message);
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"mvp-link\""),
    );
    response
}

fn bad_request(message: impl Into<String>) -> Response {
    json_error(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, message)
}

/// Map an [`AuthError`] to the documented HTTP status and JSON body.
fn auth_error_response(err: AuthError) -> Response {
    match err {
        AuthError::InvalidCode { remaining_attempts } => {
            let mut body = ErrorResponse::new(
                error_codes::INVALID_CODE,
                format!("Incorrect pairing code. {remaining_attempts} attempt(s) remaining."),
            );
            body.remaining_attempts = Some(remaining_attempts);
            (StatusCode::FORBIDDEN, Json(body)).into_response()
        }
        AuthError::CodeExpired => json_error(
            StatusCode::FORBIDDEN,
            error_codes::CODE_EXPIRED,
            "The pairing code has expired. Generate a new code on the phone.",
        ),
        AuthError::CodeLocked { retry_after_secs } => {
            let mut body = ErrorResponse::new(
                error_codes::CODE_LOCKED,
                format!(
                    "Too many failed attempts. Generate a new code on the phone (locked for {retry_after_secs} s)."
                ),
            );
            body.retry_after_secs = Some(retry_after_secs);
            let mut response = (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response();
            if let Ok(value) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
            response
        }
        AuthError::NoActiveCode => json_error(
            StatusCode::FORBIDDEN,
            error_codes::NO_ACTIVE_CODE,
            "No active pairing code. Generate a new code on the phone.",
        ),
        AuthError::InvalidClientName => json_error(
            StatusCode::BAD_REQUEST,
            error_codes::INVALID_CLIENT_NAME,
            "client_name must not be empty.",
        ),
        AuthError::InvalidToken => unauthorized("The session token is invalid, expired or revoked."),
    }
}

/// Map a [`LinkError`] to an HTTP response. Path traversal and root
/// protection attempts answer `403`, malformed paths `400`.
fn link_error_response(err: LinkError) -> Response {
    match err {
        LinkError::InvalidPath(message) => {
            json_error(StatusCode::BAD_REQUEST, error_codes::INVALID_PATH, message)
        }
        LinkError::PathTraversal(_) => json_error(
            StatusCode::FORBIDDEN,
            error_codes::PATH_FORBIDDEN,
            "Access outside the shared folder is not allowed.",
        ),
        LinkError::RootNotAllowed => json_error(
            StatusCode::FORBIDDEN,
            error_codes::ROOT_NOT_ALLOWED,
            "The shared root folder itself cannot be removed or renamed.",
        ),
        LinkError::NotFound(_) => json_error(
            StatusCode::NOT_FOUND,
            error_codes::NOT_FOUND,
            "The requested file or folder does not exist.",
        ),
        LinkError::AlreadyExists(_) => json_error(
            StatusCode::CONFLICT,
            error_codes::ALREADY_EXISTS,
            "A file or folder with that name already exists.",
        ),
        LinkError::NotADirectory(_) => json_error(
            StatusCode::BAD_REQUEST,
            error_codes::NOT_A_DIRECTORY,
            "The target is not a directory.",
        ),
        LinkError::IsADirectory(_) => json_error(
            StatusCode::BAD_REQUEST,
            error_codes::IS_A_DIRECTORY,
            "The target is a directory, not a file.",
        ),
        LinkError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => json_error(
            StatusCode::NOT_FOUND,
            error_codes::NOT_FOUND,
            "The requested file or folder does not exist.",
        ),
        other => {
            // Never leak absolute host paths in 500 responses.
            warn!("filesystem operation failed: {other}");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                error_codes::INTERNAL_ERROR,
                "Internal server error.",
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Authentication middleware
// ---------------------------------------------------------------------------

/// Validate `Authorization: Bearer <token>` for every protected endpoint.
/// Tokens are checked against the single in-memory session; validation also
/// refreshes the session's `last_activity`.
async fn require_auth(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string);

    let Some(token) = token else {
        return unauthorized("Missing Authorization: Bearer <session_token> header.");
    };

    let valid = lock_pairing(&state).validate_token(&token).is_ok();
    if !valid {
        return unauthorized("The session token is invalid, expired or revoked.");
    }

    request.extensions_mut().insert(AuthToken(token));
    next.run(request).await
}

// ---------------------------------------------------------------------------
// Public endpoints
// ---------------------------------------------------------------------------

/// `GET /api/v1/health`
async fn health(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        device_name: state.device_name.clone(),
        protocol_version: PROTOCOL_VERSION.to_string(),
    })
}

/// `POST /api/v1/pair`
async fn pair(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<PairRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match payload {
        Ok(payload) => payload,
        Err(rejection) => return bad_request(rejection.body_text()),
    };

    // Remember which session (if any) is about to be replaced.
    let previous_token = lock_pairing(&state)
        .session()
        .map(|session| session.token.clone());

    let result = lock_pairing(&state).verify_and_create_session(&request.code, &request.client_name);

    match result {
        Ok(session) => {
            if let Some(old_token) = previous_token {
                if old_token != session.token {
                    let _ = state.events.send(SessionBroadcast {
                        token: old_token,
                        event: disconnected_event(
                            disconnect_reasons::SESSION_REPLACED,
                            "Another client paired with the phone; this session was closed.",
                        ),
                    });
                }
            }
            let expires_in_secs = lock_pairing(&state).session_ttl().as_secs();
            let body = PairResponse {
                session_token: session.token,
                expires_in_secs,
                device_name: state.device_name.clone(),
            };
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(err) => auth_error_response(err),
    }
}

// ---------------------------------------------------------------------------
// Protected endpoints
// ---------------------------------------------------------------------------

/// `POST /api/v1/disconnect`
async fn disconnect(
    State(state): State<Arc<AppState>>,
    Extension(token): Extension<AuthToken>,
) -> Response {
    let removed = lock_pairing(&state).revoke_session();
    let reason = if removed.is_some() {
        disconnect_reasons::BY_CLIENT
    } else {
        // Session disappeared between the middleware check and here.
        disconnect_reasons::BY_HOST
    };
    let _ = state.events.send(SessionBroadcast {
        token: token.0,
        event: disconnected_event(reason, "The desktop client disconnected."),
    });
    Json(OkResponse::yes()).into_response()
}

/// `GET /api/v1/files?path=<relative>`
async fn list_files(
    State(state): State<Arc<AppState>>,
    query: Result<Query<PathQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    let rel = query.path.unwrap_or_default();
    match fs::list_dir(&state.shared_root, &rel).await {
        Ok(entries) => Json::<Vec<FileEntry>>(entries).into_response(),
        Err(err) => link_error_response(err),
    }
}

/// RFC 5987 `attr-char`-friendly set: unreserved characters stay readable,
/// everything else (including non-ASCII UTF-8 bytes) is percent-encoded.
const CONTENT_DISPOSITION_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'.')
    .remove(b'-')
    .remove(b'_');

/// Build a `Content-Disposition: attachment` header value that is safe for
/// arbitrary Unicode file names (ASCII fallback + RFC 5987 `filename*`).
pub(crate) fn content_disposition(file_name: &str) -> String {
    let fallback: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let fallback = fallback.trim();
    let fallback = if fallback.is_empty() { "download" } else { fallback };
    let encoded = utf8_percent_encode(file_name, CONTENT_DISPOSITION_ENCODE_SET);
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

/// `GET /api/v1/files/download?path=<relative>`
async fn download_file(
    State(state): State<Arc<AppState>>,
    query: Result<Query<PathQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    let rel = query.path.unwrap_or_default();

    let resolved: Result<(PathBuf, u64, String), LinkError> = (|| {
        let root = state.shared_root.as_path();
        let normalized = fs::normalize_relative(&rel)?;
        if normalized.is_empty() {
            return Err(LinkError::IsADirectory("/".to_string()));
        }
        let path = fs::resolve_under_canonical_root(root, &normalized)?;
        let meta = std::fs::metadata(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => LinkError::NotFound(normalized.clone()),
            _ => LinkError::Io(e),
        })?;
        if meta.is_dir() {
            return Err(LinkError::IsADirectory(normalized));
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "download".to_string());
        Ok((path, meta.len(), name))
    })();

    let (path, size, name) = match resolved {
        Ok(value) => value,
        Err(err) => return link_error_response(err),
    };

    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(err) => return link_error_response(LinkError::Io(err)),
    };

    // Stream in 64 KiB chunks; the file is never loaded into memory whole.
    let stream = ReaderStream::with_capacity(file, 64 * 1024);
    let mut response = Response::new(Body::from_stream(stream));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&content_disposition(&name))
            .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `POST /api/v1/files/upload?path=<relative>` – the request body is
/// streamed into `<target>.part` and renamed onto the target on completion.
async fn upload_file(
    State(state): State<Arc<AppState>>,
    query: Result<Query<PathQuery>, QueryRejection>,
    body: Body,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    let rel = query.path.unwrap_or_default();
    let root = state.shared_root.as_path();

    // Validate path and target before consuming the body so that traversal
    // attempts are rejected even if the client sends a huge payload.
    let prepared: Result<(String, PathBuf), LinkError> = (|| {
        let normalized = fs::normalize_relative(&rel)?;
        if normalized.is_empty() {
            return Err(LinkError::InvalidPath(
                "an upload needs a file name".to_string(),
            ));
        }
        let dest = fs::resolve_under_canonical_root(root, &normalized)?;
        if dest == root {
            return Err(LinkError::RootNotAllowed);
        }
        let parent = dest
            .parent()
            .ok_or_else(|| LinkError::InvalidPath(rel.clone()))?;
        match std::fs::metadata(parent) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(LinkError::NotADirectory("the parent is not a folder".into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(LinkError::NotFound("the parent folder does not exist".into()));
            }
            Err(e) => return Err(LinkError::Io(e)),
        }
        if let Ok(meta) = std::fs::symlink_metadata(&dest) {
            if meta.is_dir() {
                return Err(LinkError::IsADirectory(normalized));
            }
        }
        Ok((normalized, dest))
    })();

    let (normalized, dest) = match prepared {
        Ok(value) => value,
        Err(err) => return link_error_response(err),
    };

    // Bridge the hyper body stream into an AsyncRead without buffering it.
    let stream = body.into_data_stream().map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            format!("upload stream error: {err}"),
        )
    });
    let reader = StreamReader::new(stream);

    serve_upload(reader, &dest, normalized).await
}

async fn serve_upload<R>(reader: R, dest: &std::path::Path, normalized: String) -> Response
where
    R: AsyncRead + Unpin,
{
    match fs::write_stream_atomic(reader, dest).await {
        Ok(size) => (
            StatusCode::OK,
            Json(UploadResponse {
                ok: true,
                path: normalized,
                size,
            }),
        )
            .into_response(),
        Err(err) => link_error_response(err),
    }
}

/// `POST /api/v1/files/mkdir`
async fn make_dir(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<MkdirRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match payload {
        Ok(payload) => payload,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    match fs::create_dir(&state.shared_root, &request.path).await {
        Ok(path) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "path": path })),
        )
            .into_response(),
        Err(err) => link_error_response(err),
    }
}

/// `POST /api/v1/files/rename`
async fn rename_entry(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<RenameRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match payload {
        Ok(payload) => payload,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    match fs::rename_path(&state.shared_root, &request.from, &request.to).await {
        Ok(()) => Json(OkResponse::yes()).into_response(),
        Err(err) => link_error_response(err),
    }
}

/// `DELETE /api/v1/files?path=<relative>`
async fn delete_entry(
    State(state): State<Arc<AppState>>,
    query: Result<Query<PathQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    let rel = query.path.unwrap_or_default();
    match fs::delete_path(&state.shared_root, &rel).await {
        Ok(()) => Json(OkResponse::yes()).into_response(),
        Err(err) => link_error_response(err),
    }
}

// ---------------------------------------------------------------------------
// WebSocket event channel
// ---------------------------------------------------------------------------

/// `GET /api/v1/events` – authenticated WebSocket that pushes a single
/// `Disconnected` event as soon as the session ends for any reason.
async fn events_ws(
    State(state): State<Arc<AppState>>,
    Extension(token): Extension<AuthToken>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade.on_upgrade(move |socket| event_socket(socket, state, token.0))
}

async fn event_socket(mut socket: WebSocket, state: Arc<AppState>, token: String) {
    let mut receiver = state.events.subscribe();
    loop {
        tokio::select! {
            broadcast = receiver.recv() => {
                let item = match broadcast {
                    Ok(item) => item,
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!("event socket lagged, skipped {skipped} messages");
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                // Only forward events that belong to this very session.
                if item.token != token {
                    continue;
                }
                let Ok(text) = serde_json::to_string(&item.event) else {
                    break;
                };
                let is_disconnect = matches!(item.event, ServerEvent::Disconnected { .. });
                if socket.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
                if is_disconnect {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {
                        // Clients do not need to send anything; ping/pong and
                        // unsolicited messages are simply ignored.
                    }
                    Some(Err(_)) => break,
                }
            }
        }
    }
    debug!("event WebSocket closed");
}

// ---------------------------------------------------------------------------
// Fallbacks
// ---------------------------------------------------------------------------

async fn not_found() -> Response {
    json_error(
        StatusCode::NOT_FOUND,
        error_codes::NOT_FOUND_ENDPOINT,
        "Unknown endpoint.",
    )
}

async fn method_not_allowed() -> Response {
    json_error(
        StatusCode::METHOD_NOT_ALLOWED,
        error_codes::METHOD_NOT_ALLOWED,
        "Method not allowed for this endpoint.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition_ascii_name() {
        let value = content_disposition("report.txt");
        assert!(value.starts_with("attachment; filename=\"report.txt\"; filename*=UTF-8''"));
        assert!(value.is_ascii());
    }

    #[test]
    fn content_disposition_handles_unicode_and_quotes() {
        let value = content_disposition("árvíztűrő \"tükörfúrógép\".bin");
        assert!(value.is_ascii(), "header values must be ASCII");
        assert!(value.contains("filename=\""));
        assert!(value.contains("filename*=UTF-8''"));
        // The fallback must not contain quotes or control characters.
        let start = value.find("filename=\"").unwrap() + 10;
        let end = value[start..].find('"').unwrap() + start;
        let fallback = &value[start..end];
        assert!(!fallback.contains('"'));
        assert!(fallback.chars().all(|c| c.is_ascii_graphic() || c == ' '));
        // Percent-encoded form carries the original name.
        assert!(value.contains("%C3%A1rv%C3%ADzt%C5%B1r%C5%91"));
        // Must be accepted as a header value.
        assert!(HeaderValue::from_str(&value).is_ok());
    }

    #[test]
    fn content_disposition_empty_name_falls_back() {
        let value = content_disposition("");
        assert!(value.contains("filename=\"download\""));
    }
}
