//! # mvp-link-core
//!
//! Shared building blocks of the MVP Link system:
//!
//! * [`error`] – common error types (`LinkError`, `AuthError`)
//! * [`protocol`] – JSON request/response/event types and constants
//! * [`auth`] – one-time pairing code + single in-memory session state machine
//! * [`crypto`] – ephemeral self-signed TLS certificate and rustls configs
//! * [`fs`] – path-traversal-safe resolver and streaming filesystem I/O
//!
//! This crate is platform independent and has no knowledge of HTTP, UI or
//! Android. It is used by the server, the desktop client and the mobile FFI.

pub mod auth;
pub mod crypto;
pub mod error;
pub mod fs;
pub mod protocol;

pub use auth::{PairingCode, PairingState, Session};
pub use error::{AuthError, LinkError};
pub use protocol::{
    API_PREFIX, DEFAULT_PORT, ErrorResponse, FileEntry, HealthResponse, OkResponse, PairRequest,
    PairResponse, PROTOCOL_VERSION, SERVICE_TYPE, ServerEvent, UploadResponse,
};
