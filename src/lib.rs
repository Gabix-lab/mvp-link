//! # MVP Link
//!
//! LAN-only, one-time-code based wireless data carrier that is part of the
//! *Most Valuable Person* ecosystem.
//!
//! This root package contains the end-to-end integration tests
//! (`tests/pairing_and_transfer.rs`) and re-exports the workspace crates for
//! convenience:
//!
//! * [`core`] – shared protocol, authentication, TLS and filesystem primitives
//! * [`server`] – embeddable TLS server (used by the Android app and tests)
//!
//! The desktop client lives in `crates/desktop` (`mvp-link-desktop`), the
//! Android bridge in `crates/mobile-ffi` (`mvp-link-mobile-ffi`).

pub use mvp_link_core as core;
pub use mvp_link_server as server;
