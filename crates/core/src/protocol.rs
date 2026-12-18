//! Wire protocol: JSON request/response bodies and WebSocket events.
//!
//! Everything lives under [`API_PREFIX`] and is only ever served over TLS.
//! Apart from `GET /health` and `POST /pair`, every endpoint requires an
//! `Authorization: Bearer <session_token>` header.

use serde::{Deserialize, Serialize};

/// Protocol version reported by `GET /api/v1/health`.
pub const PROTOCOL_VERSION: &str = "1.0";

/// URL prefix of every API endpoint.
pub const API_PREFIX: &str = "/api/v1";

/// DNS-SD service type advertised on the local network.
pub const SERVICE_TYPE: &str = "_mvplink._tcp.local.";

/// Default TCP port suggested to the user. Any free port can be used.
pub const DEFAULT_PORT: u16 = 47123;

/// Lifetime of a one-time pairing code (seconds).
pub const CODE_TTL_SECS: u64 = 90;

/// Maximum number of failed pairing attempts before the code is invalidated.
pub const MAX_PAIRING_ATTEMPTS: u32 = 5;

/// Lockout duration after too many failed attempts (seconds).
pub const PAIRING_LOCKOUT_SECS: u64 = 30;

/// Absolute lifetime of a session token (seconds).
pub const SESSION_TTL_SECS: u64 = 3600;

/// Session is revoked after this much inactivity (seconds).
pub const SESSION_IDLE_TIMEOUT_SECS: u64 = 900;

/// Machine-readable `error` codes used in [`ErrorResponse`].
pub mod error_codes {
    pub const NO_ACTIVE_CODE: &str = "no_active_code";
    pub const CODE_EXPIRED: &str = "code_expired";
    pub const INVALID_CODE: &str = "invalid_code";
    pub const CODE_LOCKED: &str = "code_locked";
    pub const INVALID_CLIENT_NAME: &str = "invalid_client_name";
    pub const UNAUTHORIZED: &str = "unauthorized";
    pub const BAD_REQUEST: &str = "bad_request";
    pub const INVALID_PATH: &str = "invalid_path";
    pub const PATH_FORBIDDEN: &str = "path_forbidden";
    pub const ROOT_NOT_ALLOWED: &str = "root_not_allowed";
    pub const NOT_FOUND: &str = "not_found";
    pub const ALREADY_EXISTS: &str = "already_exists";
    pub const NOT_A_DIRECTORY: &str = "not_a_directory";
    pub const IS_A_DIRECTORY: &str = "is_a_directory";
    pub const INTERNAL_ERROR: &str = "internal_error";
    pub const NOT_FOUND_ENDPOINT: &str = "not_found_endpoint";
    pub const METHOD_NOT_ALLOWED: &str = "method_not_allowed";
}

/// `GET /api/v1/health` – unauthenticated, carries no sensitive data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub device_name: String,
    pub protocol_version: String,
}

/// `POST /api/v1/pair` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairRequest {
    pub code: String,
    pub client_name: String,
}

/// `POST /api/v1/pair` success body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairResponse {
    /// 256-bit random session token, lowercase hex (64 characters).
    pub session_token: String,
    /// Absolute lifetime of the session in seconds.
    pub expires_in_secs: u64,
    pub device_name: String,
}

/// Error body returned by every endpoint on failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    /// Stable machine-readable code, see [`error_codes`].
    pub error: String,
    /// Human-readable English description (the desktop client maps `error`
    /// to localized messages).
    pub message: String,
    /// Present for `invalid_code`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_attempts: Option<u32>,
    /// Present for `code_locked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
}

impl ErrorResponse {
    pub fn new(error: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            message: message.into(),
            remaining_attempts: None,
            retry_after_secs: None,
        }
    }
}

/// Entry returned by `GET /api/v1/files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// File or folder name (single path segment).
    pub name: String,
    /// Path relative to the shared root, always using `/` separators.
    pub path: String,
    pub is_dir: bool,
    /// Size in bytes (0 for directories).
    pub size: u64,
    /// Last modification time as seconds since the Unix epoch (0 if unknown).
    pub modified_at: u64,
}

/// `POST /api/v1/files/mkdir` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MkdirRequest {
    pub path: String,
}

/// `POST /api/v1/files/rename` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameRequest {
    pub from: String,
    pub to: String,
}

/// Generic acknowledgement body for mkdir / rename / delete / disconnect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OkResponse {
    pub ok: bool,
}

impl OkResponse {
    pub fn yes() -> Self {
        Self { ok: true }
    }
}

/// `POST /api/v1/files/upload` success body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadResponse {
    pub ok: bool,
    /// Normalized path of the stored file relative to the shared root.
    pub path: String,
    /// Number of bytes written.
    pub size: u64,
}

/// Query string for `GET /api/v1/files` and `DELETE /api/v1/files`.
/// `path` is optional; an absent or empty path means the shared root.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathQuery {
    #[serde(default)]
    pub path: Option<String>,
}

/// Server-sent events on the authenticated `GET /api/v1/events` WebSocket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    /// The session has ended. Any of the following reasons may be sent:
    /// `disconnected_by_client`, `disconnected_by_host`, `availability_off`,
    /// `server_stopped`, `session_replaced`, `session_expired`.
    Disconnected {
        reason: String,
        message: String,
    },
}

/// Disconnect reason constants used in [`ServerEvent::Disconnected`].
pub mod disconnect_reasons {
    pub const BY_CLIENT: &str = "disconnected_by_client";
    pub const BY_HOST: &str = "disconnected_by_host";
    pub const AVAILABILITY_OFF: &str = "availability_off";
    pub const SERVER_STOPPED: &str = "server_stopped";
    pub const SESSION_REPLACED: &str = "session_replaced";
}

/// Convenience constructor for a `Disconnected` event with a static reason.
pub fn disconnected_event(reason: &str, message: impl Into<String>) -> ServerEvent {
    ServerEvent::Disconnected {
        reason: reason.to_string(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_serializes_with_type_tag() {
        let json = serde_json::to_string(&disconnected_event("availability_off", "bye")).unwrap();
        assert_eq!(
            json,
            r#"{"type":"disconnected","reason":"availability_off","message":"bye"}"#
        );
        let back: ServerEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back, disconnected_event("availability_off", "bye"));
    }

    #[test]
    fn error_response_omits_optional_fields() {
        let json = serde_json::to_string(&ErrorResponse::new("invalid_code", "nope")).unwrap();
        assert_eq!(json, r#"{"error":"invalid_code","message":"nope"}"#);
    }

    #[test]
    fn file_entry_roundtrip() {
        let entry = FileEntry {
            name: "a.txt".into(),
            path: "docs/a.txt".into(),
            is_dir: false,
            size: 12,
            modified_at: 1_700_000_000,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert_eq!(serde_json::from_str::<FileEntry>(&json).unwrap(), entry);
    }
}
