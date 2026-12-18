//! Network worker of the desktop client.
//!
//! The egui UI runs on the main thread and never blocks on the network. It
//! sends [`Command`]s over a Tokio unbounded channel and receives [`Event`]s
//! over a standard channel, drained once per frame. A dedicated thread owns a
//! Tokio runtime; inside it:
//!
//! * commands are handled one after another (so a "list" queued after a
//!   "mkdir" runs after the mutation finished),
//! * uploads and downloads run as separate Tokio tasks so the UI stays
//!   responsive and transfers can run in parallel,
//! * a WebSocket task (`/api/v1/events`) listens for `Disconnected` events and
//!   ends the session as soon as the phone disconnects, turns availability off
//!   or another client pairs.
//!
//! The session token lives only in memory inside this worker.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use bytes::Bytes;
use eframe::egui;
use futures_util::{StreamExt, stream};
use mvp_link_core::crypto::insecure_client_config;
use mvp_link_core::protocol::{
    FileEntry, HealthResponse, MkdirRequest, PairRequest, PairResponse, PROTOCOL_VERSION,
    RenameRequest, ServerEvent, UploadResponse,
};
use reqwest::{Client, Response, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header;

use crate::client::{
    Endpoint, file_name_of, format_bytes, translate_disconnect_reason, translate_error_body,
};

/// Timeout for establishing TCP/TLS connections.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// Timeout for small JSON requests (health, pair, list, mkdir, rename, delete).
const API_TIMEOUT: Duration = Duration::from_secs(20);
/// Minimum interval between two progress events of the same transfer.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(80);
/// Size of the chunks streamed during upload and download.
const CHUNK_SIZE: usize = 64 * 1024;

/// Direction of a file transfer (used for labels and icons in the UI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    Upload,
    Download,
}

/// Commands sent from the UI to the network worker.
#[derive(Debug, Clone)]
pub enum Command {
    /// Health check, OTP pairing and opening the event WebSocket.
    Pair {
        address: String,
        code: String,
        client_name: String,
    },
    /// List a folder of the phone's shared root (`""` = root).
    List {
        path: String,
    },
    /// Create a folder at `path` (relative to the shared root).
    Mkdir {
        path: String,
    },
    /// Rename/move `from` to `to` (both relative to the shared root).
    Rename {
        from: String,
        to: String,
    },
    /// Delete a file or folder (recursively) at `path`.
    Delete {
        path: String,
    },
    /// Stream a local file to the phone.
    Upload {
        id: u64,
        local_path: PathBuf,
        remote_path: String,
        size: u64,
    },
    /// Stream a remote file from the phone to a local path.
    Download {
        id: u64,
        remote_path: String,
        local_path: PathBuf,
    },
    /// Revoke the session on the phone and close the event WebSocket.
    Disconnect,
}

/// Events sent from the network worker to the UI.
#[derive(Debug, Clone)]
pub enum Event {
    /// Pairing succeeded; the session is established.
    Paired {
        device_name: String,
        address: String,
        expires_in_secs: u64,
    },
    /// Pairing failed; carries a Hungarian, user-facing message.
    PairFailed {
        message: String,
    },
    /// Folder listing result (for `path`).
    Entries {
        path: String,
        entries: Vec<FileEntry>,
    },
    /// A small operation (mkdir/rename/delete/disconnect) succeeded.
    OperationDone {
        message: String,
    },
    /// A small operation or a listing failed.
    OperationFailed {
        message: String,
    },
    /// Progress update of a running transfer.
    TransferProgress {
        id: u64,
        name: String,
        direction: TransferDirection,
        done: u64,
        total: Option<u64>,
    },
    /// A transfer finished (successfully or with an error).
    TransferFinished {
        id: u64,
        name: String,
        direction: TransferDirection,
        success: bool,
        message: String,
    },
    /// The phone ended the session (host disconnect, availability off,
    /// replaced by another client) or the connection was lost.
    Disconnected {
        reason: String,
        message: String,
    },
    /// A request was refused with 401: the session token is no longer valid.
    SessionExpired {
        message: String,
    },
}

/// Start the network worker thread and return the command sender together
/// with the receiver the UI polls for events.
pub fn spawn_worker(egui_ctx: egui::Context) -> (UnboundedSender<Command>, Receiver<Event>) {
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let (evt_tx, evt_rx) = mpsc::channel();

    let spawn_result = std::thread::Builder::new()
        .name("mvp-link-worker".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("mvp-link-net")
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    emit(
                        &evt_tx,
                        &egui_ctx,
                        Event::OperationFailed {
                            message: format!("Nem sikerült elindítani a hálózati motort: {err}"),
                        },
                    );
                    return;
                }
            };
            runtime.block_on(worker_main(cmd_rx, evt_tx, egui_ctx));
        });

    if let Err(err) = spawn_result {
        // Report the failure lazily: the channel is dropped, so the UI sees
        // no events; log it for diagnostics.
        tracing::error!("failed to spawn network worker thread: {err}");
    }

    (cmd_tx, evt_rx)
}

/// Send an event to the UI and wake it up so the change is painted promptly.
fn emit(tx: &Sender<Event>, repaint: &egui::Context, event: Event) {
    if tx.send(event).is_ok() {
        repaint.request_repaint();
    }
}

// ---------------------------------------------------------------------------
// Worker state
// ---------------------------------------------------------------------------

/// Everything needed to talk to the paired phone. Never leaves this module.
struct Session {
    endpoint: Endpoint,
    token: String,
    client: Client,
}

/// Error of a session-bound command.
enum CmdError {
    /// HTTP 401 – the session is dead and the UI must return to pairing.
    Unauthorized(String),
    /// Any other failure, shown as an error message.
    Message(String),
}

async fn build_http_client() -> Result<Client, String> {
    let tls = insecure_client_config().map_err(|err| format!("TLS konfigurációs hiba: {err}"))?;
    Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|err| format!("A HTTP kliens nem hozható létre: {err}"))
}

async fn worker_main(
    mut cmd_rx: UnboundedReceiver<Command>,
    tx: Sender<Event>,
    repaint: egui::Context,
) {
    let mut session: Option<Session> = None;
    let mut ws_task: Option<JoinHandle<()>> = None;
    let mut ws_generation: u64 = 0;
    let (ws_tx, mut ws_rx) = unbounded_channel::<(u64, ServerEvent)>();

    loop {
        tokio::select! {
            command = cmd_rx.recv() => {
                let Some(command) = command else { break };
                match command {
                    Command::Pair { address, code, client_name } => {
                        // A new pairing attempt always replaces the previous session.
                        abort_ws(&mut ws_task);
                        ws_generation = ws_generation.wrapping_add(1);
                        let ws_tx_for_pair = ws_tx.clone();
                        session = handle_pair(
                            &address,
                            &code,
                            &client_name,
                            &mut ws_generation,
                            &mut ws_task,
                            &ws_tx_for_pair,
                            &tx,
                            &repaint,
                        )
                        .await;
                    }
                    Command::List { path } => {
                        if let Some(current) = session.as_ref() {
                            let result = handle_list(current, &path, &tx, &repaint).await;
                            apply_result(
                                result,
                                &mut session,
                                &mut ws_task,
                                &mut ws_generation,
                                &tx,
                                &repaint,
                            );
                        }
                    }
                    Command::Mkdir { path } => {
                        let result = match session.as_ref() {
                            Some(current) => handle_mkdir(current, &path, &tx, &repaint).await,
                            None => Ok(()),
                        };
                        apply_result(result, &mut session, &mut ws_task, &mut ws_generation, &tx, &repaint);
                    }
                    Command::Rename { from, to } => {
                        let result = match session.as_ref() {
                            Some(current) => handle_rename(current, &from, &to, &tx, &repaint).await,
                            None => Ok(()),
                        };
                        apply_result(result, &mut session, &mut ws_task, &mut ws_generation, &tx, &repaint);
                    }
                    Command::Delete { path } => {
                        let result = match session.as_ref() {
                            Some(current) => handle_delete(current, &path, &tx, &repaint).await,
                            None => Ok(()),
                        };
                        apply_result(result, &mut session, &mut ws_task, &mut ws_generation, &tx, &repaint);
                    }
                    Command::Upload { id, local_path, remote_path, size } => {
                        let name = file_name_of(&remote_path);
                        match session.as_ref() {
                            Some(current) => {
                                let transfer = TransferCtx {
                                    client: current.client.clone(),
                                    endpoint: current.endpoint.clone(),
                                    token: current.token.clone(),
                                    tx: tx.clone(),
                                    repaint: repaint.clone(),
                                };
                                tokio::spawn(async move {
                                    upload_task(transfer, id, name, local_path, remote_path, size).await;
                                });
                            }
                            None => emit(
                                &tx,
                                &repaint,
                                Event::TransferFinished {
                                    id,
                                    name,
                                    direction: TransferDirection::Upload,
                                    success: false,
                                    message: "Nincs aktív kapcsolat.".to_string(),
                                },
                            ),
                        }
                    }
                    Command::Download { id, remote_path, local_path } => {
                        let name = file_name_of(&remote_path);
                        match session.as_ref() {
                            Some(current) => {
                                let transfer = TransferCtx {
                                    client: current.client.clone(),
                                    endpoint: current.endpoint.clone(),
                                    token: current.token.clone(),
                                    tx: tx.clone(),
                                    repaint: repaint.clone(),
                                };
                                tokio::spawn(async move {
                                    download_task(transfer, id, name, remote_path, local_path).await;
                                });
                            }
                            None => emit(
                                &tx,
                                &repaint,
                                Event::TransferFinished {
                                    id,
                                    name,
                                    direction: TransferDirection::Download,
                                    success: false,
                                    message: "Nincs aktív kapcsolat.".to_string(),
                                },
                            ),
                        }
                    }
                    Command::Disconnect => {
                        abort_ws(&mut ws_task);
                        ws_generation = ws_generation.wrapping_add(1);
                        if let Some(current) = session.take() {
                            let response = current
                                .client
                                .post(format!("{}/api/v1/disconnect", current.endpoint.base_url()))
                                .bearer_auth(&current.token)
                                .timeout(API_TIMEOUT)
                                .send()
                                .await;
                            let ok = matches!(&response, Ok(resp) if resp.status().is_success());
                            let message = if ok {
                                "A kapcsolat bontva."
                            } else {
                                "A kapcsolat bontva ezen a gépen (a telefon értesítése nem sikerült)."
                            };
                            emit(&tx, &repaint, Event::OperationDone { message: message.to_string() });
                        }
                    }
                }
            }
            ws_event = ws_rx.recv() => {
                match ws_event {
                    Some((generation, ServerEvent::Disconnected { reason, message }))
                        if generation == ws_generation && session.is_some() =>
                    {
                        // The phone ended the session (or the socket died):
                        // forget the token and tell the UI.
                        abort_ws(&mut ws_task);
                        ws_generation = ws_generation.wrapping_add(1);
                        session = None;
                        let localized = translate_disconnect_reason(&reason, &message);
                        emit(&tx, &repaint, Event::Disconnected { reason, message: localized });
                    }
                    // Stale events from an aborted/old WebSocket are ignored.
                    _ => {}
                }
            }
        }
    }

    abort_ws(&mut ws_task);
}

fn abort_ws(ws_task: &mut Option<JoinHandle<()>>) {
    if let Some(task) = ws_task.take() {
        task.abort();
    }
}

/// Apply the outcome of a session-bound command: a 401 ends the session
/// locally (token dropped, WebSocket aborted) and tells the UI to re-pair.
fn apply_result(
    result: Result<(), CmdError>,
    session: &mut Option<Session>,
    ws_task: &mut Option<JoinHandle<()>>,
    ws_generation: &mut u64,
    tx: &Sender<Event>,
    repaint: &egui::Context,
) {
    match result {
        Ok(()) => {}
        Err(CmdError::Unauthorized(message)) => {
            abort_ws(ws_task);
            *ws_generation = ws_generation.wrapping_add(1);
            *session = None;
            emit(tx, repaint, Event::SessionExpired { message });
        }
        Err(CmdError::Message(message)) => emit(tx, repaint, Event::OperationFailed { message }),
    }
}

// ---------------------------------------------------------------------------
// Pairing
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn handle_pair(
    address: &str,
    code: &str,
    client_name: &str,
    ws_generation: &mut u64,
    ws_task: &mut Option<JoinHandle<()>>,
    ws_tx: &UnboundedSender<(u64, ServerEvent)>,
    tx: &Sender<Event>,
    repaint: &egui::Context,
) -> Option<Session> {
    let fail = |message: String| {
        emit(tx, repaint, Event::PairFailed { message });
    };

    let endpoint = match Endpoint::parse(address) {
        Ok(endpoint) => endpoint,
        Err(message) => {
            fail(message);
            return None;
        }
    };
    let code = code.trim();
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        fail("A párosító kód pontosan 6 számjegyből áll.".to_string());
        return None;
    }
    let client_name = client_name.trim();
    if client_name.is_empty() {
        fail("Add meg a gép nevét, ahogy a telefonon megjelenjen.".to_string());
        return None;
    }
    let client = match build_http_client().await {
        Ok(client) => client,
        Err(message) => {
            fail(message);
            return None;
        }
    };
    let base = endpoint.base_url();

    // 1. Health check: is there really an MVP Link phone at this address?
    let health_response = match client
        .get(format!("{base}/api/v1/health"))
        .timeout(API_TIMEOUT)
        .send()
        .await
    {
        Ok(response) => response,
        Err(err) => {
            fail(format!(
                "Nem sikerült elérni a telefont a(z) {} címen. Ellenőrizd, hogy ugyanazon a Wi-Fi hálózaton vagytok-e, és hogy a telefonon be van-e kapcsolva az elérhetőség.\n\nRészletek: {err}",
                endpoint.display()
            ));
            return None;
        }
    };
    if !health_response.status().is_success() {
        fail(format!(
            "A megadott címen nem MVP Link szolgáltatás fut (HTTP {}).",
            health_response.status().as_u16()
        ));
        return None;
    }
    let health: HealthResponse = match health_response.json().await {
        Ok(health) => health,
        Err(err) => {
            fail(format!("Érvénytelen válasz a telefontól: {err}"));
            return None;
        }
    };
    if health.protocol_version != PROTOCOL_VERSION {
        fail(format!(
            "Nem kompatibilis protokollverzió: a telefon {}-t használ, ez a kliens {PROTOCOL_VERSION}-t.",
            health.protocol_version
        ));
        return None;
    }

    // 2. Exchange the one-time code for a session token.
    let pair_response = match client
        .post(format!("{base}/api/v1/pair"))
        .timeout(API_TIMEOUT)
        .json(&PairRequest {
            code: code.to_string(),
            client_name: client_name.to_string(),
        })
        .send()
        .await
    {
        Ok(response) => response,
        Err(err) => {
            fail(format!("Kapcsolódási hiba párosítás közben: {err}"));
            return None;
        }
    };
    let status = pair_response.status();
    if status != StatusCode::OK {
        let body = pair_response.text().await.unwrap_or_default();
        fail(translate_error_body(status.as_u16(), &body));
        return None;
    }
    let pair: PairResponse = match pair_response.json().await {
        Ok(pair) => pair,
        Err(err) => {
            fail(format!("Érvénytelen válasz a telefontól: {err}"));
            return None;
        }
    };

    // 3. Start listening for `Disconnected` events of this new session.
    abort_ws(ws_task);
    *ws_generation = ws_generation.wrapping_add(1);
    let generation = *ws_generation;
    *ws_task = Some(tokio::spawn(ws_task_fn(
        generation,
        endpoint.clone(),
        pair.session_token.clone(),
        ws_tx.clone(),
    )));

    let session = Session {
        endpoint,
        token: pair.session_token,
        client,
    };

    emit(
        tx,
        repaint,
        Event::Paired {
            device_name: pair.device_name,
            address: session.endpoint.display(),
            expires_in_secs: pair.expires_in_secs,
        },
    );

    // 4. Immediately list the shared root so the file browser has content.
    if let Err(err) = handle_list(&session, "", tx, repaint).await {
        match err {
            CmdError::Unauthorized(message) => {
                abort_ws(ws_task);
                *ws_generation = ws_generation.wrapping_add(1);
                emit(tx, repaint, Event::SessionExpired { message });
                return None;
            }
            CmdError::Message(message) => {
                emit(tx, repaint, Event::OperationFailed { message });
            }
        }
    }

    Some(session)
}

// ---------------------------------------------------------------------------
// Small session commands
// ---------------------------------------------------------------------------

/// Convert a non-success HTTP response into a [`CmdError`].
async fn api_error(response: Response) -> CmdError {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let message = translate_error_body(status.as_u16(), &body);
    if status == StatusCode::UNAUTHORIZED {
        CmdError::Unauthorized(message)
    } else {
        CmdError::Message(message)
    }
}

fn transport_error(err: reqwest::Error) -> CmdError {
    CmdError::Message(format!(
        "Nem sikerült kapcsolódni a telefonhoz. Lehet, hogy kikapcsoltad a Wi-Fi-t vagy a telefonon az elérhetőséget.\n\nRészletek: {err}"
    ))
}

async fn handle_list(
    session: &Session,
    path: &str,
    tx: &Sender<Event>,
    repaint: &egui::Context,
) -> Result<(), CmdError> {
    let response = session
        .client
        .get(format!("{}/api/v1/files", session.endpoint.base_url()))
        .query(&[("path", path)])
        .bearer_auth(&session.token)
        .timeout(API_TIMEOUT)
        .send()
        .await
        .map_err(transport_error)?;
    if response.status() == StatusCode::OK {
        let entries: Vec<FileEntry> = response
            .json()
            .await
            .map_err(|err| CmdError::Message(format!("Érvénytelen válasz a telefontól: {err}")))?;
        emit(
            tx,
            repaint,
            Event::Entries {
                path: path.to_string(),
                entries,
            },
        );
        Ok(())
    } else {
        Err(api_error(response).await)
    }
}

async fn handle_mkdir(
    session: &Session,
    path: &str,
    tx: &Sender<Event>,
    repaint: &egui::Context,
) -> Result<(), CmdError> {
    let response = session
        .client
        .post(format!("{}/api/v1/files/mkdir", session.endpoint.base_url()))
        .bearer_auth(&session.token)
        .timeout(API_TIMEOUT)
        .json(&MkdirRequest {
            path: path.to_string(),
        })
        .send()
        .await
        .map_err(transport_error)?;
    if response.status() == StatusCode::OK {
        emit(
            tx,
            repaint,
            Event::OperationDone {
                message: format!("Mappa létrehozva: {path}"),
            },
        );
        Ok(())
    } else {
        Err(api_error(response).await)
    }
}

async fn handle_rename(
    session: &Session,
    from: &str,
    to: &str,
    tx: &Sender<Event>,
    repaint: &egui::Context,
) -> Result<(), CmdError> {
    let response = session
        .client
        .post(format!("{}/api/v1/files/rename", session.endpoint.base_url()))
        .bearer_auth(&session.token)
        .timeout(API_TIMEOUT)
        .json(&RenameRequest {
            from: from.to_string(),
            to: to.to_string(),
        })
        .send()
        .await
        .map_err(transport_error)?;
    if response.status() == StatusCode::OK {
        emit(
            tx,
            repaint,
            Event::OperationDone {
                message: format!("Átnevezve: {to}"),
            },
        );
        Ok(())
    } else {
        Err(api_error(response).await)
    }
}

async fn handle_delete(
    session: &Session,
    path: &str,
    tx: &Sender<Event>,
    repaint: &egui::Context,
) -> Result<(), CmdError> {
    let response = session
        .client
        .delete(format!("{}/api/v1/files", session.endpoint.base_url()))
        .query(&[("path", path)])
        .bearer_auth(&session.token)
        .timeout(API_TIMEOUT)
        .send()
        .await
        .map_err(transport_error)?;
    if response.status() == StatusCode::OK {
        emit(
            tx,
            repaint,
            Event::OperationDone {
                message: format!("Törölve: {path}"),
            },
        );
        Ok(())
    } else {
        Err(api_error(response).await)
    }
}

// ---------------------------------------------------------------------------
// Transfers
// ---------------------------------------------------------------------------

/// Shared context of one spawned transfer task.
#[derive(Clone)]
struct TransferCtx {
    client: Client,
    endpoint: Endpoint,
    token: String,
    tx: Sender<Event>,
    repaint: egui::Context,
}

impl TransferCtx {
    fn progress(&self, event: Event) {
        emit(&self.tx, &self.repaint, event);
    }
}

type TransferResult = Result<u64, (bool, String)>;

fn finish_transfer(
    tx: &Sender<Event>,
    repaint: &egui::Context,
    id: u64,
    name: String,
    direction: TransferDirection,
    result: TransferResult,
) {
    match result {
        Ok(size) => {
            let verb = match direction {
                TransferDirection::Upload => "Feltöltve",
                TransferDirection::Download => "Letöltve",
            };
            emit(
                tx,
                repaint,
                Event::TransferFinished {
                    id,
                    message: format!("{verb}: {name} ({})", format_bytes(size)),
                    name,
                    direction,
                    success: true,
                },
            );
        }
        Err((unauthorized, message)) => {
            if unauthorized {
                // The worker receives this as a normal event and resets the
                // UI to the pairing view; other transfers will fail the same way.
                emit(tx, repaint, Event::SessionExpired { message });
            } else {
                emit(
                    tx,
                    repaint,
                    Event::TransferFinished {
                        id,
                        name,
                        direction,
                        success: false,
                        message,
                    },
                );
            }
        }
    }
}

async fn upload_task(
    transfer: TransferCtx,
    id: u64,
    name: String,
    local_path: PathBuf,
    remote_path: String,
    size: u64,
) {
    transfer.progress(Event::TransferProgress {
        id,
        name: name.clone(),
        direction: TransferDirection::Upload,
        done: 0,
        total: Some(size),
    });
    let result = run_upload(&transfer, id, &name, &local_path, &remote_path, size).await;
    finish_transfer(
        &transfer.tx,
        &transfer.repaint,
        id,
        name,
        TransferDirection::Upload,
        result,
    );
}

async fn download_task(
    transfer: TransferCtx,
    id: u64,
    name: String,
    remote_path: String,
    local_path: PathBuf,
) {
    transfer.progress(Event::TransferProgress {
        id,
        name: name.clone(),
        direction: TransferDirection::Download,
        done: 0,
        total: None,
    });
    let result = run_download(&transfer, id, &name, &remote_path, &local_path).await;
    finish_transfer(
        &transfer.tx,
        &transfer.repaint,
        id,
        name,
        TransferDirection::Download,
        result,
    );
}

/// Stream `local_path` to the phone in 64 KiB chunks. The file is never
/// loaded into memory whole and request progress is reported while reading.
async fn run_upload(
    ctx: &TransferCtx,
    id: u64,
    name: &str,
    local_path: &Path,
    remote_path: &str,
    size: u64,
) -> TransferResult {
    let file = tokio::fs::File::open(local_path)
        .await
        .map_err(|err| (false, format!("A helyi fájl nem olvasható: {err}")))?;

    let stream_ctx = ctx.clone();
    let stream_name = name.to_string();
    let body_stream = stream::unfold(
        Some((file, 0u64, Instant::now())),
        move |state| {
            let ctx = stream_ctx.clone();
            let name = stream_name.clone();
            async move {
                let (mut file, sent, last_emit) = state?;
                let mut buffer = vec![0u8; CHUNK_SIZE];
                match file.read(&mut buffer).await {
                    Ok(0) => None, // EOF: the body stream ends here
                    Ok(read) => {
                        buffer.truncate(read);
                        let sent_now = sent + read as u64;
                        let now = Instant::now();
                        let next_emit = if sent_now >= size
                            || now.duration_since(last_emit) >= PROGRESS_INTERVAL
                        {
                            ctx.progress(Event::TransferProgress {
                                id,
                                name,
                                direction: TransferDirection::Upload,
                                done: sent_now.min(size),
                                total: Some(size),
                            });
                            now
                        } else {
                            last_emit
                        };
                        Some((
                            Ok::<Bytes, std::io::Error>(Bytes::from(buffer)),
                            Some((file, sent_now, next_emit)),
                        ))
                    }
                    Err(err) => Some((Err(err), None)),
                }
            }
        },
    );

    let response = ctx
        .client
        .post(format!("{}/api/v1/files/upload", ctx.endpoint.base_url()))
        .query(&[("path", remote_path)])
        .bearer_auth(&ctx.token)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(reqwest::Body::wrap_stream(body_stream))
        .send()
        .await
        .map_err(|err| (false, format!("Feltöltési hiba: {err}")))?;

    let status = response.status();
    if status == StatusCode::OK {
        let uploaded: UploadResponse = response
            .json()
            .await
            .map_err(|err| (false, format!("Érvénytelen válasz a telefontól: {err}")))?;
        Ok(uploaded.size)
    } else {
        let unauthorized = status == StatusCode::UNAUTHORIZED;
        let body = response.text().await.unwrap_or_default();
        Err((unauthorized, translate_error_body(status.as_u16(), &body)))
    }
}

/// Stream a remote file into `<local_path>.part`, then move it onto
/// `local_path`. On any error the partial file is removed.
async fn run_download(
    ctx: &TransferCtx,
    id: u64,
    name: &str,
    remote_path: &str,
    local_path: &Path,
) -> TransferResult {
    let response = ctx
        .client
        .get(format!("{}/api/v1/files/download", ctx.endpoint.base_url()))
        .query(&[("path", remote_path)])
        .bearer_auth(&ctx.token)
        .send()
        .await
        .map_err(|err| (false, format!("Letöltési hiba: {err}")))?;

    let status = response.status();
    if status != StatusCode::OK {
        let unauthorized = status == StatusCode::UNAUTHORIZED;
        let body = response.text().await.unwrap_or_default();
        return Err((unauthorized, translate_error_body(status.as_u16(), &body)));
    }

    let total = response.content_length();
    if let Some(parent) = local_path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| (false, format!("A célmappa nem hozható létre: {err}")))?;
    }

    let part_path = crate::client::part_path_for(local_path);
    let mut file = tokio::fs::File::create(&part_path)
        .await
        .map_err(|err| (false, format!("A célfájl nem írható: {err}")))?;

    ctx.progress(Event::TransferProgress {
        id,
        name: name.to_string(),
        direction: TransferDirection::Download,
        done: 0,
        total,
    });

    let mut response = response;
    let mut done = 0u64;
    let mut last_emit = Instant::now();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if let Err(err) = file.write_all(&chunk).await {
                    drop(file);
                    let _ = tokio::fs::remove_file(&part_path).await;
                    return Err((false, format!("Írási hiba a célfájlba: {err}")));
                }
                done += chunk.len() as u64;
                let now = Instant::now();
                if now.duration_since(last_emit) >= PROGRESS_INTERVAL || Some(done) >= total {
                    last_emit = now;
                    ctx.progress(Event::TransferProgress {
                        id,
                        name: name.to_string(),
                        direction: TransferDirection::Download,
                        done,
                        total: total.or(Some(done)),
                    });
                }
            }
            Ok(None) => break,
            Err(err) => {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err((false, format!("Letöltési hiba: {err}")));
            }
        }
    }

    if let Err(err) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err((false, format!("Írási hiba a célfájlba: {err}")));
    }
    drop(file);

    // `rename` cannot overwrite an existing file on Windows, so an existing
    // destination chosen in the save dialog is removed first.
    if tokio::fs::try_exists(local_path).await.unwrap_or(false)
        && let Err(err) = tokio::fs::remove_file(local_path).await
    {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err((
            false,
            format!("A meglévő célfájl nem cserélhető le: {err}"),
        ));
    }
    if let Err(err) = tokio::fs::rename(&part_path, local_path).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err((
            false,
            format!("A letöltött fájl nem helyezhető át a célhelyre: {err}"),
        ));
    }
    Ok(done)
}

// ---------------------------------------------------------------------------
// Event WebSocket
// ---------------------------------------------------------------------------

/// Task listening on the authenticated `/api/v1/events` WebSocket. It reports
/// exactly one `(generation, Disconnected)` message to the worker, either the
/// event sent by the phone or a synthetic `connection_lost` event when the
/// socket closes unexpectedly.
async fn ws_task_fn(
    generation: u64,
    endpoint: Endpoint,
    token: String,
    ws_tx: UnboundedSender<(u64, ServerEvent)>,
) {
    let message = match ws_connect_and_listen(&endpoint, &token, generation, &ws_tx).await {
        Ok(()) => return, // the phone's Disconnected event was forwarded
        Err(message) => message,
    };
    let _ = ws_tx.send((
        generation,
        ServerEvent::Disconnected {
            reason: "connection_lost".to_string(),
            message,
        },
    ));
}

async fn ws_connect_and_listen(
    endpoint: &Endpoint,
    token: &str,
    generation: u64,
    ws_tx: &UnboundedSender<(u64, ServerEvent)>,
) -> Result<(), String> {
    let tls = insecure_client_config().map_err(|err| format!("TLS hiba: {err}"))?;
    let connector = TlsConnector::from(Arc::new(tls));

    let tcp = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio::net::TcpStream::connect((endpoint.host.as_str(), endpoint.port)),
    )
    .await
    .map_err(|_| "A telefon nem válaszol (időtúllépés).".to_string())?
    .map_err(|err| format!("Nem sikerült csatlakozni a telefonhoz: {err}"))?;
    let _ = tcp.set_nodelay(true);

    let server_name = ServerName::try_from(endpoint.host.clone())
        .map_err(|err| format!("Érvénytelen kiszolgálónév: {err}"))?;
    let tls_stream = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
        .await
        .map_err(|_| "A TLS kézfogás nem fejeződött be időben.".to_string())?
        .map_err(|err| format!("TLS hiba: {err}"))?;

    let mut request = endpoint
        .ws_url()
        .into_client_request()
        .map_err(|err| format!("WebSocket kérés hiba: {err}"))?;
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {token}")
            .parse()
            .map_err(|_| "Érvénytelen token fejléc.".to_string())?,
    );

    let (mut socket, _response) = tokio_tungstenite::client_async(request, tls_stream)
        .await
        .map_err(|err| format!("Nem sikerült feliratkozni a kapcsolat-eseményekre: {err}"))?;

    while let Some(frame) = socket.next().await {
        let frame = frame.map_err(|err| format!("Megszakadt a kapcsolat a telefonnal: {err}"))?;
        match frame {
            Message::Text(text) => {
                if let Ok(event) = serde_json::from_str::<ServerEvent>(text.as_str()) {
                    let _ = ws_tx.send((generation, event));
                    return Ok(());
                }
            }
            Message::Close(_) => return Err("A telefon lezárta a kapcsolatot.".to_string()),
            _ => {}
        }
    }
    Err("A telefon lezárta a kapcsolatot.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_and_event_types_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Command>();
        assert_send::<Event>();
    }

    #[test]
    fn progress_interval_is_short_enough_for_smooth_ui() {
        assert!(PROGRESS_INTERVAL <= Duration::from_millis(100));
        assert!(CHUNK_SIZE >= 16 * 1024);
    }
}
