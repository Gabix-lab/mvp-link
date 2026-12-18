//! # mvp-link-server
//!
//! Embeddable, LAN-only HTTPS server for MVP Link.
//!
//! [`ServerHandle::start`] binds a TCP port, generates a fresh ephemeral TLS
//! certificate, creates the first one-time pairing code, advertises
//! `_mvplink._tcp.local.` via mDNS and starts serving the axum router over
//! TLS. Nothing is persisted: stopping the server wipes the code, the token
//! and the certificate.
//!
//! All state-changing methods take `&self`, so the handle can be shared
//! behind an `Arc` or a mutex (the Android FFI bridge does exactly that).

pub mod handlers;
pub mod mdns;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use mvp_link_core::auth::PairingState;
use mvp_link_core::crypto::{generate_ephemeral_cert, local_ip_addresses, server_config};
use mvp_link_core::fs;
use mvp_link_core::protocol::{disconnected_event, disconnect_reasons};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

pub use handlers::{AppState, SessionBroadcast};
pub use mdns::{MdnsAdvertisement, MdnsError};

/// How long the server waits after queueing a `Disconnected` event before it
/// closes the remaining connections during [`ServerHandle::stop`].
const STOP_GRACE_PERIOD: Duration = Duration::from_millis(150);

/// Errors returned by [`ServerHandle::start`].
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// The shared folder does not exist or is not a directory.
    #[error("shared folder is not usable: {0}")]
    SharedDir(String),

    /// Certificate generation or rustls configuration failed.
    #[error("TLS setup failed: {0}")]
    Tls(#[from] mvp_link_core::LinkError),

    /// The TCP port could not be bound.
    #[error("could not bind port {port}: {source}")]
    Bind {
        port: u16,
        #[source]
        source: std::io::Error,
    },
}

/// State shared between the handle and the running tasks.
struct ServerShared {
    state: Arc<AppState>,
    device_name: String,
    shared_root: PathBuf,
    port: u16,
}

struct ServerInner {
    shared: Arc<ServerShared>,
    mdns: Mutex<Option<MdnsAdvertisement>>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
    running: AtomicBool,
}

/// Handle to a running MVP Link server.
///
/// Cloning the handle is cheap and refers to the same server. Call
/// [`ServerHandle::stop`] (or simply drop it after stopping) to turn
/// availability off.
#[derive(Clone)]
pub struct ServerHandle {
    inner: Arc<ServerInner>,
}

impl ServerHandle {
    /// Start the server.
    ///
    /// * `shared_dir` – existing folder that will be exposed; nothing outside
    ///   it can ever be reached.
    /// * `device_name` – human readable phone name (defaults to
    ///   `MVP-Link Phone` when empty).
    /// * `port` – TCP port to bind; `0` picks a free ephemeral port (the
    ///   chosen port is available via [`Self::port`]).
    ///
    /// The returned handle owns the running server. When the last handle is
    /// dropped without calling `stop`, the listener is closed, but pending
    /// background tasks wind down on their own; always prefer `stop()` for a
    /// deterministic shutdown (clears mDNS, notifies clients, revokes token).
    pub async fn start(
        shared_dir: impl AsRef<Path>,
        device_name: impl Into<String>,
        port: u16,
    ) -> Result<Self, ServerError> {
        let shared_root = fs::canonical_root(shared_dir.as_ref())
            .map_err(|e| ServerError::SharedDir(e.to_string()))?;
        if !shared_root.is_dir() {
            return Err(ServerError::SharedDir(format!(
                "{} is not a directory",
                shared_root.display()
            )));
        }

        let device_name = {
            let raw = device_name.into();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                "MVP-Link Phone".to_string()
            } else {
                trimmed.chars().filter(|c| !c.is_control()).take(64).collect()
            }
        };

        // 1. Bind the listener first so the actual port is known for mDNS.
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
            .await
            .map_err(|source| ServerError::Bind { port, source })?;
        let local_port = listener
            .local_addr()
            .map_err(|source| ServerError::Bind { port, source })?
            .port();

        // 2. Fresh ephemeral certificate + TLS acceptor for this availability period.
        let certificate = generate_ephemeral_cert()?;
        let tls_config = server_config(certificate)?;
        let acceptor = TlsAcceptor::from(Arc::new(tls_config));

        // 3. Authentication state with the first one-time code.
        let pairing = {
            let mut pairing = PairingState::new();
            pairing.generate_code();
            Mutex::new(pairing)
        };
        let (events, _) = tokio::sync::broadcast::channel::<SessionBroadcast>(64);

        let state = Arc::new(AppState {
            shared_root: shared_root.clone(),
            device_name: device_name.clone(),
            pairing,
            events,
            started_at: std::time::Instant::now(),
        });

        // 4. Router + accept loop.
        let router: Router = handlers::build_router(state.clone());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let accept_task = tokio::spawn(accept_loop(
            listener,
            acceptor,
            router,
            shutdown_rx,
            state.clone(),
        ));

        // 5. mDNS advertisement (best effort: manual IP:Port still works without it).
        let lan_v4: Vec<IpAddr> = local_ip_addresses()
            .into_iter()
            .filter(|ip| ip.is_ipv4())
            .collect();
        let mdns = match MdnsAdvertisement::register(&device_name, local_port, &lan_v4) {
            Ok(advertisement) => {
                info!(service = advertisement.fullname(), "mDNS service registered");
                Some(advertisement)
            }
            Err(err) => {
                warn!("mDNS advertisement unavailable (manual IP:Port still works): {err}");
                None
            }
        };

        info!(port = local_port, device = %device_name, "MVP Link server started");

        Ok(Self {
            inner: Arc::new(ServerInner {
                shared: Arc::new(ServerShared {
                    state,
                    device_name,
                    shared_root,
                    port: local_port,
                }),
                mdns: Mutex::new(mdns),
                shutdown_tx,
                accept_task: Mutex::new(Some(accept_task)),
                running: AtomicBool::new(true),
            }),
        })
    }

    /// Turn availability off: unregister mDNS, send `Disconnected` to the
    /// connected client, revoke the session token, discard the pairing code
    /// and close all connections. Safe to call multiple times.
    pub async fn stop(&self) {
        if !self.inner.running.swap(false, Ordering::SeqCst) {
            return;
        }
        let state = &self.inner.shared.state;

        // Notify the active session's WebSocket subscribers, then revoke.
        let notified = {
            let mut pairing = handlers::lock_pairing(state);
            let token = pairing.live_session().map(|session| session.token.clone());
            pairing.revoke_session();
            pairing.clear_code();
            if let Some(token) = &token {
                let _ = state.events.send(SessionBroadcast {
                    token: token.clone(),
                    event: disconnected_event(
                        disconnect_reasons::SERVER_STOPPED,
                        "The phone turned off availability. The session has ended.",
                    ),
                });
            }
            token.is_some()
        };

        // Stop advertising before closing the listener.
        let mdns = self
            .inner
            .mdns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mdns) = mdns {
            mdns.shutdown();
        }

        // Give the WebSocket task a moment to flush the Disconnected frame.
        if notified {
            tokio::time::sleep(STOP_GRACE_PERIOD).await;
        }

        let _ = self.inner.shutdown_tx.send(true);
        let accept_task = self
            .inner
            .accept_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(task) = accept_task {
            let _ = task.await;
        }
        info!("MVP Link server stopped");
    }

    /// The currently valid one-time code, or `None` if it expired, was used
    /// or pairing is locked out.
    pub fn current_code(&self) -> Option<String> {
        handlers::lock_pairing(&self.inner.shared.state)
            .current_code()
            .map(str::to_string)
    }

    /// Seconds until the current code expires.
    pub fn code_expires_in_secs(&self) -> Option<u64> {
        handlers::lock_pairing(&self.inner.shared.state).code_expires_in_secs()
    }

    /// Whether pairing is temporarily locked because of too many wrong codes.
    pub fn is_locked(&self) -> bool {
        handlers::lock_pairing(&self.inner.shared.state).is_locked()
    }

    /// Generate a fresh one-time code (clears any lockout) and return it.
    pub fn regenerate_code(&self) -> String {
        handlers::lock_pairing(&self.inner.shared.state).generate_code()
    }

    /// Disconnect the active client (if any): revoke its token and push a
    /// `Disconnected` event with reason `disconnected_by_host`. Returns the
    /// name of the disconnected client.
    pub fn disconnect(&self) -> Option<String> {
        let state = &self.inner.shared.state;
        let mut pairing = handlers::lock_pairing(state);
        let session = pairing.revoke_session()?;
        let _ = state.events.send(SessionBroadcast {
            token: session.token.clone(),
            event: disconnected_event(
                disconnect_reasons::BY_HOST,
                "The phone disconnected this client. The session has ended.",
            ),
        });
        Some(session.client_name)
    }

    /// Whether the server is still running (availability switched on).
    pub fn is_running(&self) -> bool {
        self.inner.running.load(Ordering::SeqCst)
    }

    /// Name of the currently connected (and not yet expired) client.
    pub fn connected_client(&self) -> Option<String> {
        handlers::lock_pairing(&self.inner.shared.state)
            .live_session()
            .map(|session| session.client_name.clone())
    }

    /// Device name announced to clients.
    pub fn device_name(&self) -> &str {
        &self.inner.shared.device_name
    }

    /// Canonical path of the shared folder.
    pub fn shared_dir(&self) -> &Path {
        &self.inner.shared.shared_root
    }

    /// TCP port the HTTPS API listens on.
    pub fn port(&self) -> u16 {
        self.inner.shared.port
    }

    /// Loopback address for local clients (`127.0.0.1:<port>`).
    pub fn local_addr(&self) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, self.inner.shared.port))
    }

    /// LAN IPv4 addresses of this machine, or `127.0.0.1` if none exist.
    pub fn ip_addresses(&self) -> Vec<IpAddr> {
        let v4: Vec<IpAddr> = local_ip_addresses()
            .into_iter()
            .filter(|ip| ip.is_ipv4())
            .collect();
        if v4.is_empty() {
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]
        } else {
            v4
        }
    }

    /// Full mDNS service instance name, if mDNS is active.
    pub fn mdns_fullname(&self) -> Option<String> {
        self.inner
            .mdns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|advertisement| advertisement.fullname().to_string())
    }
}

/// Accept TCP connections, perform the TLS handshake and serve HTTP/1.1
/// (including WebSocket upgrades) until the shutdown signal arrives.
async fn accept_loop(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    router: Router,
    mut shutdown_rx: watch::Receiver<bool>,
    _state: Arc<AppState>,
) {
    let service = TowerToHyperService::new(router);
    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                // A closed channel also means "stop".
                let _ = changed;
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer)) => {
                        let acceptor = acceptor.clone();
                        let service = service.clone();
                        let connection_shutdown = shutdown_rx.clone();
                        tokio::spawn(async move {
                            serve_connection(stream, peer, acceptor, service, connection_shutdown).await;
                        });
                    }
                    Err(err) => {
                        warn!("accept failed: {err}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
    debug!("accept loop stopped");
}

async fn serve_connection(
    stream: TcpStream,
    peer: SocketAddr,
    acceptor: TlsAcceptor,
    service: TowerToHyperService<Router>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let _ = stream.set_nodelay(true);

    // Bound the TLS handshake so a stalled client cannot pin a task forever.
    let tls_stream = match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await
    {
        Ok(Ok(tls_stream)) => tls_stream,
        Ok(Err(err)) => {
            debug!(%peer, "TLS handshake failed: {err}");
            return;
        }
        Err(_) => {
            debug!(%peer, "TLS handshake timed out");
            return;
        }
    };

    let connection = hyper::server::conn::http1::Builder::new()
        .keep_alive(true)
        .serve_connection(TokioIo::new(tls_stream), service)
        .with_upgrades();
    tokio::pin!(connection);

    tokio::select! {
        result = connection.as_mut() => {
            if let Err(err) = result {
                debug!(%peer, "connection error: {err}");
            }
        }
        _ = shutdown_rx.changed() => {
            // Let in-flight requests finish briefly, then drop the socket.
            connection.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(Duration::from_secs(1), connection.as_mut()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn start_generates_code_and_stop_clears_everything() {
        let dir = tempfile::tempdir().unwrap();
        let handle = ServerHandle::start(dir.path(), "Test Phone", 0).await.unwrap();

        assert!(handle.is_running());
        assert_ne!(handle.port(), 0);
        assert_eq!(handle.device_name(), "Test Phone");
        assert_eq!(handle.local_addr().port(), handle.port());

        let code = handle.current_code().expect("initial code");
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|b| b.is_ascii_digit()));
        assert!(handle.code_expires_in_secs().unwrap() <= 90);
        assert_eq!(handle.connected_client(), None);
        assert_eq!(handle.disconnect(), None);

        // Regenerating always produces a valid 6-digit code.
        let fresh = handle.regenerate_code();
        assert_eq!(fresh.len(), 6);
        assert_eq!(handle.current_code().as_deref(), Some(fresh.as_str()));

        // ip_addresses is never empty (falls back to loopback).
        assert!(!handle.ip_addresses().is_empty());

        handle.stop().await;
        assert!(!handle.is_running());
        assert_eq!(handle.current_code(), None);
        assert_eq!(handle.code_expires_in_secs(), None);
        assert_eq!(handle.mdns_fullname(), None);
        // Idempotent.
        handle.stop().await;
    }

    #[tokio::test]
    async fn start_rejects_missing_shared_dir() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let err = ServerHandle::start(&missing, "Phone", 0).await.err().unwrap();
        assert!(matches!(err, ServerError::SharedDir(_)));
    }

    #[tokio::test]
    async fn empty_device_name_gets_default() {
        let dir = tempfile::tempdir().unwrap();
        let handle = ServerHandle::start(dir.path(), "   ", 0).await.unwrap();
        assert_eq!(handle.device_name(), "MVP-Link Phone");
        handle.stop().await;
    }
}
