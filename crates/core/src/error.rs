//! Shared error types for the whole MVP Link workspace.

use std::io;
use thiserror::Error;

/// Errors returned by the filesystem and TLS helpers of `mvp-link-core`.
#[derive(Debug, Error)]
pub enum LinkError {
    /// The supplied relative path is malformed (empty segments are fine,
    /// NUL bytes, drive prefixes, `:` or control characters are not).
    #[error("invalid path: {0}")]
    InvalidPath(String),

    /// The supplied path tries to leave the shared root folder (via `..`,
    /// an absolute path, a symlink or a Windows device name).
    #[error("path escapes the shared folder: {0}")]
    PathTraversal(String),

    /// The shared root folder itself cannot be renamed, deleted or overwritten.
    #[error("the shared root folder itself cannot be modified")]
    RootNotAllowed,

    /// The requested file or folder does not exist.
    #[error("not found: {0}")]
    NotFound(String),

    /// The target of a create/rename already exists.
    #[error("already exists: {0}")]
    AlreadyExists(String),

    /// A directory was expected but a non-directory was found.
    #[error("not a directory: {0}")]
    NotADirectory(String),

    /// A file was expected but a directory was found.
    #[error("is a directory: {0}")]
    IsADirectory(String),

    /// TLS certificate or configuration failure.
    #[error("TLS error: {0}")]
    Tls(String),

    /// Underlying operating-system I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Errors returned by the one-time-code / session authentication state machine.
///
/// The variants map one-to-one onto the error codes sent over the wire
/// (see [`crate::protocol::error_codes`]).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AuthError {
    /// The submitted code did not match; the code is still valid.
    #[error("invalid pairing code ({remaining_attempts} attempts remaining)")]
    InvalidCode {
        /// How many attempts are left before the code gets invalidated.
        remaining_attempts: u32,
    },

    /// The code existed but its TTL has elapsed. The code has been discarded.
    #[error("the pairing code has expired")]
    CodeExpired,

    /// Too many failed attempts: the code was invalidated and a new one must
    /// be generated on the phone before the lockout elapses.
    #[error("too many failed attempts; pairing is locked for {retry_after_secs} s")]
    CodeLocked {
        /// Seconds until the lockout expires (a fresh code also clears it).
        retry_after_secs: u64,
    },

    /// No code is active (never generated, already used, or invalidated).
    #[error("no active pairing code")]
    NoActiveCode,

    /// The client name is empty or too long.
    #[error("invalid client name")]
    InvalidClientName,

    /// The session token is unknown, revoked, expired or idle for too long.
    #[error("invalid or expired session token")]
    InvalidToken,
}
