//! egui user interface of the MVP Link desktop client.
//!
//! Two views:
//! * **Kapcsolat** – pick a phone discovered via mDNS (or type `IP:port`
//!   manually), enter the 6-digit one-time code shown on the phone and pair.
//! * **Fájlok** – browse the phone's shared folder, upload (button or
//!   drag & drop), download, rename, create folders and delete.
//!
//! All network work happens in the worker thread (`state.rs`); this module
//! only sends [`Command`]s and reacts to [`Event`]s, showing Hungarian
//! messages.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{Align, Color32, Layout, RichText, Stroke};
use mvp_link_core::protocol::{FileEntry, PROTOCOL_VERSION};
use tokio::sync::mpsc::UnboundedSender;

use crate::client::{
    Endpoint, format_bytes, format_unix_utc, join_remote, parent_of_remote, transfer_fraction,
    validate_entry_name,
};
use crate::discovery::{DiscoveredDevice, Discovery, DiscoveryEvent};
use crate::state::{self, Command, Event, TransferDirection};

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

const BG: Color32 = Color32::from_rgb(15, 17, 23);
const PANEL: Color32 = Color32::from_rgb(23, 26, 35);
const CARD: Color32 = Color32::from_rgb(31, 35, 47);
const CARD_HOVER: Color32 = Color32::from_rgb(40, 45, 60);
const BORDER: Color32 = Color32::from_rgb(52, 58, 76);
const ACCENT: Color32 = Color32::from_rgb(96, 165, 255);
const ACCENT_DARK: Color32 = Color32::from_rgb(45, 96, 184);
const SUCCESS: Color32 = Color32::from_rgb(86, 205, 144);
const DANGER: Color32 = Color32::from_rgb(255, 112, 112);
const DANGER_DARK: Color32 = Color32::from_rgb(140, 48, 48);
const WARN: Color32 = Color32::from_rgb(255, 196, 96);
const TEXT: Color32 = Color32::from_rgb(232, 236, 244);
const MUTED: Color32 = Color32::from_rgb(148, 157, 176);

/// How long a toast stays in the status bar.
const TOAST_DURATION: Duration = Duration::from_secs(6);
/// How long a finished transfer stays visible in the transfer panel.
const FINISHED_TRANSFER_LINGER: Duration = Duration::from_secs(8);
/// Maximum number of characters of a file name shown in the listing.
const MAX_NAME_CHARS: usize = 64;

// ---------------------------------------------------------------------------
// Small view models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Connect,
    Files,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeKind {
    Info,
    Success,
    Error,
}

impl NoticeKind {
    fn color(self) -> Color32 {
        match self {
            NoticeKind::Info => ACCENT,
            NoticeKind::Success => SUCCESS,
            NoticeKind::Error => DANGER,
        }
    }

    fn background(self) -> Color32 {
        match self {
            NoticeKind::Info => Color32::from_rgb(24, 38, 62),
            NoticeKind::Success => Color32::from_rgb(22, 46, 36),
            NoticeKind::Error => Color32::from_rgb(58, 26, 30),
        }
    }
}

#[derive(Debug, Clone)]
struct Banner {
    text: String,
    kind: NoticeKind,
    /// Raw event/reason code shown as hover detail (e.g. `server_stopped`).
    detail: Option<String>,
}

impl Banner {
    fn new(kind: NoticeKind, text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind,
            detail: None,
        }
    }

    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

struct SessionUi {
    device_name: String,
    address: String,
    client_name: String,
    expires_in_secs: u64,
}

struct TransferView {
    id: u64,
    name: String,
    direction: TransferDirection,
    done: u64,
    total: Option<u64>,
    /// `None` while running, `Some((success, message))` once finished.
    finished: Option<(bool, String, Instant)>,
}

// ---------------------------------------------------------------------------
// Application state
// ---------------------------------------------------------------------------

pub struct LinkApp {
    cmd_tx: UnboundedSender<Command>,
    event_rx: Receiver<Event>,

    // Discovery
    discovery: Discovery,
    restart_discovery: bool,
    discovered: BTreeMap<String, DiscoveredDevice>,
    discovery_error: Option<String>,

    // Connect view
    view: View,
    address_input: String,
    code_input: String,
    client_name: String,
    connecting: bool,
    connect_error: Option<String>,
    connect_banner: Option<Banner>,

    // Files view
    session: Option<SessionUi>,
    current_path: String,
    entries: Vec<FileEntry>,
    loading_entries: bool,
    new_folder_name: String,
    rename_target: Option<String>,
    rename_value: String,
    rename_focus_pending: bool,
    delete_target: Option<FileEntry>,
    transfers: Vec<TransferView>,
    next_transfer_id: u64,
    last_save_dir: Option<PathBuf>,
    last_upload_dir: Option<PathBuf>,

    // Status bar toast
    toast: Option<(Banner, Instant)>,
}

impl LinkApp {
    /// Called once by eframe when the window is created.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_style(&cc.egui_ctx);
        let (cmd_tx, event_rx) = state::spawn_worker(cc.egui_ctx.clone());
        let discovery = Discovery::start(cc.egui_ctx.clone());
        Self {
            cmd_tx,
            event_rx,
            discovery,
            restart_discovery: false,
            discovered: BTreeMap::new(),
            discovery_error: None,
            view: View::Connect,
            address_input: String::new(),
            code_input: String::new(),
            client_name: default_client_name(),
            connecting: false,
            connect_error: None,
            connect_banner: None,
            session: None,
            current_path: String::new(),
            entries: Vec::new(),
            loading_entries: false,
            new_folder_name: String::new(),
            rename_target: None,
            rename_value: String::new(),
            rename_focus_pending: false,
            delete_target: None,
            transfers: Vec::new(),
            next_transfer_id: 0,
            last_save_dir: None,
            last_upload_dir: None,
            toast: None,
        }
    }

    // -----------------------------------------------------------------------
    // Event handling
    // -----------------------------------------------------------------------

    fn poll_events(&mut self, ctx: &egui::Context) {
        if self.restart_discovery {
            self.restart_discovery = false;
            self.discovery = Discovery::start(ctx.clone());
            self.discovered.clear();
            self.discovery_error = None;
        }

        loop {
            let Some(event) = self.discovery.try_recv() else {
                break;
            };
            match event {
                DiscoveryEvent::Found(device) => {
                    self.discovery_error = None;
                    self.discovered.insert(device.fullname.clone(), device);
                }
                DiscoveryEvent::Removed(fullname) => {
                    self.discovered.remove(&fullname);
                }
                DiscoveryEvent::Error(message) => {
                    self.discovery_error = Some(message);
                }
            }
        }

        loop {
            match self.event_rx.try_recv() {
                Ok(event) => self.apply_event(event),
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    fn apply_event(&mut self, event: Event) {
        match event {
            Event::Paired {
                device_name,
                address,
                expires_in_secs,
            } => {
                self.session = Some(SessionUi {
                    device_name,
                    address: address.clone(),
                    client_name: self.client_name.trim().to_string(),
                    expires_in_secs,
                });
                self.address_input = address;
                self.view = View::Files;
                self.connecting = false;
                self.connect_error = None;
                self.connect_banner = None;
                self.code_input.clear();
                self.current_path.clear();
                self.entries.clear();
                self.loading_entries = true;
                self.new_folder_name.clear();
                self.rename_target = None;
                self.delete_target = None;
                self.transfers.clear();
            }
            Event::PairFailed { message } => {
                self.connecting = false;
                self.connect_error = Some(message);
            }
            Event::Entries { path, entries } => {
                // Ignore listings for a folder the user already left.
                if self.view == View::Files && path == self.current_path {
                    self.entries = entries;
                    self.loading_entries = false;
                }
            }
            Event::OperationDone { message } => {
                self.set_toast(NoticeKind::Success, message);
            }
            Event::OperationFailed { message } => {
                self.loading_entries = false;
                self.set_toast(NoticeKind::Error, message);
            }
            Event::TransferProgress {
                id,
                name,
                direction,
                done,
                total,
            } => {
                if let Some(transfer) = self.transfers.iter_mut().find(|t| t.id == id) {
                    if transfer.finished.is_none() {
                        transfer.done = done;
                        transfer.total = total.or(transfer.total);
                    }
                } else {
                    self.transfers.push(TransferView {
                        id,
                        name,
                        direction,
                        done,
                        total,
                        finished: None,
                    });
                }
            }
            Event::TransferFinished {
                id,
                name,
                direction,
                success,
                message,
            } => {
                let refresh = success && direction == TransferDirection::Upload;
                if let Some(transfer) = self.transfers.iter_mut().find(|t| t.id == id) {
                    if success
                        && let Some(total) = transfer.total
                    {
                        transfer.done = total;
                    }
                    transfer.finished = Some((success, message.clone(), Instant::now()));
                } else {
                    self.transfers.push(TransferView {
                        id,
                        name,
                        direction,
                        done: 0,
                        total: None,
                        finished: Some((success, message.clone(), Instant::now())),
                    });
                }
                self.set_toast(
                    if success {
                        NoticeKind::Success
                    } else {
                        NoticeKind::Error
                    },
                    message,
                );
                if refresh && self.view == View::Files && self.session.is_some() {
                    self.send_list();
                }
            }
            Event::Disconnected { reason, message } => {
                // Only react if a session is still shown; events arriving
                // after a local disconnect are stale.
                if self.session.is_some() {
                    self.reset_to_connect();
                    let kind = if reason == "connection_lost" {
                        NoticeKind::Error
                    } else {
                        NoticeKind::Info
                    };
                    self.connect_banner = Some(Banner::new(kind, message).with_detail(reason));
                }
            }
            Event::SessionExpired { message } => {
                if self.session.is_some() {
                    self.reset_to_connect();
                    self.connect_banner = Some(
                        Banner::new(NoticeKind::Error, message).with_detail("session_expired"),
                    );
                }
            }
        }
    }

    fn reset_to_connect(&mut self) {
        self.session = None;
        self.view = View::Connect;
        self.entries.clear();
        self.current_path.clear();
        self.loading_entries = false;
        self.connecting = false;
        self.connect_error = None;
        self.transfers.clear();
        self.rename_target = None;
        self.rename_value.clear();
        self.delete_target = None;
        self.new_folder_name.clear();
    }

    fn send(&self, command: Command) {
        let _ = self.cmd_tx.send(command);
    }

    fn send_list(&mut self) {
        self.loading_entries = true;
        self.send(Command::List {
            path: self.current_path.clone(),
        });
    }

    fn set_toast(&mut self, kind: NoticeKind, text: impl Into<String>) {
        self.toast = Some((Banner::new(kind, text), Instant::now()));
    }

    fn expire_transient_state(&mut self) {
        if let Some((_, at)) = &self.toast
            && at.elapsed() >= TOAST_DURATION
        {
            self.toast = None;
        }
        self.transfers.retain(|transfer| match &transfer.finished {
            Some((_, _, at)) => at.elapsed() < FINISHED_TRANSFER_LINGER,
            None => true,
        });
    }

    fn schedule_repaint(&self, ctx: &egui::Context) {
        let mut delay: Option<Duration> = None;
        let mut shorten = |candidate: Duration| {
            delay = Some(match delay {
                Some(current) => current.min(candidate),
                None => candidate,
            });
        };
        if self.connecting || self.transfers.iter().any(|t| t.finished.is_none()) {
            shorten(Duration::from_millis(100));
        }
        if self.toast.is_some() {
            shorten(Duration::from_millis(400));
        }
        if self.transfers.iter().any(|t| t.finished.is_some()) {
            shorten(Duration::from_millis(500));
        }
        if let Some(delay) = delay {
            ctx.request_repaint_after(delay);
        }
    }

    // -----------------------------------------------------------------------
    // Actions
    // -----------------------------------------------------------------------

    fn start_pair(&mut self) {
        if self.connecting {
            return;
        }
        let endpoint = match Endpoint::parse(&self.address_input) {
            Ok(endpoint) => endpoint,
            Err(message) => {
                self.connect_error = Some(message);
                return;
            }
        };
        let code = self.code_input.trim().to_string();
        if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
            self.connect_error = Some("A párosító kód pontosan 6 számjegyből áll.".to_string());
            return;
        }
        let client_name = self.client_name.trim().to_string();
        if client_name.is_empty() {
            self.connect_error = Some("Add meg a gép nevét.".to_string());
            return;
        }
        self.address_input = endpoint.display();
        self.connecting = true;
        self.connect_error = None;
        self.connect_banner = None;
        self.send(Command::Pair {
            address: self.address_input.clone(),
            code,
            client_name,
        });
    }

    fn disconnect(&mut self) {
        self.send(Command::Disconnect);
        self.reset_to_connect();
        self.set_toast(NoticeKind::Success, "A kapcsolat bontva.");
    }

    fn navigate_to(&mut self, path: String) {
        if path == self.current_path && !self.entries.is_empty() {
            self.send_list();
            return;
        }
        self.current_path = path;
        self.entries.clear();
        self.rename_target = None;
        self.delete_target = None;
        self.send_list();
    }

    fn alloc_transfer_id(&mut self) -> u64 {
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1);
        self.next_transfer_id
    }

    fn start_upload(&mut self, local_path: PathBuf) {
        if self.session.is_none() || self.view != View::Files {
            return;
        }
        let metadata = match std::fs::metadata(&local_path) {
            Ok(metadata) => metadata,
            Err(err) => {
                self.set_toast(
                    NoticeKind::Error,
                    format!("A fájl nem olvasható: {err}"),
                );
                return;
            }
        };
        if !metadata.is_file() {
            self.set_toast(
                NoticeKind::Error,
                "Csak fájlok tölthetők fel, mappák nem. (Egy mappát előbb tömöríts.)",
            );
            return;
        }
        let Some(local_name) = local_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
        else {
            self.set_toast(NoticeKind::Error, "A fájlnév nem értelmezhető.");
            return;
        };
        if validate_entry_name(&local_name).is_err() {
            self.set_toast(
                NoticeKind::Error,
                format!("A fájlnév nem küldhető el: {local_name}"),
            );
            return;
        }
        let remote_path = join_remote(&self.current_path, &local_name);
        let size = metadata.len();
        let id = self.alloc_transfer_id();
        self.transfers.push(TransferView {
            id,
            name: local_name,
            direction: TransferDirection::Upload,
            done: 0,
            total: Some(size),
            finished: None,
        });
        self.send(Command::Upload {
            id,
            local_path,
            remote_path,
            size,
        });
    }

    fn pick_and_upload(&mut self) {
        let mut dialog = rfd::FileDialog::new().set_title("Fájlok kiválasztása feltöltéshez");
        if let Some(dir) = self.last_upload_dir.clone().filter(|dir| dir.is_dir()) {
            dialog = dialog.set_directory(dir);
        }
        let Some(files) = dialog.pick_files() else {
            return;
        };
        if let Some(parent) = files.first().and_then(|path| path.parent()) {
            self.last_upload_dir = Some(parent.to_path_buf());
        }
        for file in files {
            self.start_upload(file);
        }
    }

    fn start_download(&mut self, entry: &FileEntry) {
        if self.session.is_none() {
            return;
        }
        let mut dialog = rfd::FileDialog::new()
            .set_title("Mentés másként")
            .set_file_name(&entry.name);
        if let Some(dir) = self
            .last_save_dir
            .clone()
            .filter(|dir| dir.is_dir())
            .or_else(home_directory)
        {
            dialog = dialog.set_directory(dir);
        }
        let Some(local_path) = dialog.save_file() else {
            return;
        };
        if let Some(parent) = local_path.parent() {
            self.last_save_dir = Some(parent.to_path_buf());
        }
        let id = self.alloc_transfer_id();
        self.transfers.push(TransferView {
            id,
            name: entry.name.clone(),
            direction: TransferDirection::Download,
            done: 0,
            total: None,
            finished: None,
        });
        self.send(Command::Download {
            id,
            remote_path: entry.path.clone(),
            local_path,
        });
    }

    fn create_folder(&mut self) {
        let name = self.new_folder_name.trim().to_string();
        if let Err(message) = validate_entry_name(&name) {
            self.set_toast(NoticeKind::Error, message);
            return;
        }
        let path = join_remote(&self.current_path, &name);
        self.new_folder_name.clear();
        self.send(Command::Mkdir { path });
        // Queued after the mkdir; the worker handles commands in order.
        self.send_list();
    }

    fn confirm_rename(&mut self) {
        let Some(target) = self.rename_target.clone() else {
            return;
        };
        let new_name = self.rename_value.trim().to_string();
        if let Err(message) = validate_entry_name(&new_name) {
            self.set_toast(NoticeKind::Error, message);
            return;
        }
        let parent = parent_of_remote(&target);
        let to = join_remote(&parent, &new_name);
        if to == target {
            self.rename_target = None;
            return;
        }
        self.rename_target = None;
        self.rename_value.clear();
        self.send(Command::Rename { from: target, to });
        self.send_list();
    }

    fn confirm_delete(&mut self) {
        let Some(target) = self.delete_target.take() else {
            return;
        };
        self.send(Command::Delete { path: target.path });
        self.send_list();
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .map(|file| file.path().to_path_buf())
                .collect()
        });
        if dropped.is_empty() {
            return;
        }
        if self.view != View::Files || self.session.is_none() {
            self.set_toast(
                NoticeKind::Info,
                "Először párosíts egy telefonnal, utána húzhatsz ide fájlokat.",
            );
            return;
        }
        for path in dropped {
            self.start_upload(path);
        }
    }

    // -----------------------------------------------------------------------
    // Widgets
    // -----------------------------------------------------------------------

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let connected = self
            .session
            .as_ref()
            .filter(|_| self.view == View::Files)
            .map(|session| (session.device_name.clone(), session.address.clone()));
        let mut disconnect_clicked = false;

        ui.horizontal(|ui| {
            ui.label(RichText::new("MVP Link").strong().size(22.0).color(ACCENT));
            ui.label(RichText::new("LAN fájlküldő").size(13.0).color(MUTED));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                match &connected {
                    Some((device, address)) => {
                        let button = egui::Button::new(
                            RichText::new("Kapcsolat bontása").strong().color(Color32::WHITE),
                        )
                        .fill(DANGER_DARK);
                        if ui.add(button).clicked() {
                            disconnect_clicked = true;
                        }
                        ui.add_space(6.0);
                        ui.label(RichText::new(format!("{device} · {address}")).color(TEXT));
                        ui.label(RichText::new("Kapcsolódva:").color(MUTED));
                    }
                    None => {
                        ui.label(RichText::new("Nincs kapcsolat").color(MUTED));
                    }
                }
            });
        });

        if disconnect_clicked {
            self.disconnect();
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let toast = self.toast.clone();
        ui.horizontal(|ui| {
            match toast {
                Some((banner, _)) => {
                    ui.label(
                        RichText::new(&banner.text)
                            .color(banner.kind.color())
                            .strong()
                            .size(13.0),
                    );
                }
                None => {
                    ui.label(
                        RichText::new(
                            "Minden adat a helyi hálózaton, TLS-sel titkosítva halad. A párosító kód egyszer használatos.",
                        )
                        .color(MUTED)
                        .size(12.0),
                    );
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new("MVP Link 0.1.0 · LAN-only · TLS")
                        .color(MUTED)
                        .size(11.5),
                );
            });
        });
    }

    fn transfers_panel(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Átvitelék")
                .strong()
                .size(13.0)
                .color(MUTED),
        );
        for transfer in &self.transfers {
            ui.horizontal(|ui| {
                let direction = match transfer.direction {
                    TransferDirection::Upload => "Feltöltés",
                    TransferDirection::Download => "Letöltés",
                };
                ui.label(
                    RichText::new(format!("{direction}: {}", truncate_name(&transfer.name, 48)))
                        .strong()
                        .color(TEXT),
                );
                match &transfer.finished {
                    None => {
                        let fraction = transfer_fraction(transfer.done, transfer.total);
                        let text = match transfer.total {
                            Some(total) => format!(
                                "{} / {}",
                                format_bytes(transfer.done.min(total)),
                                format_bytes(total)
                            ),
                            None => format!("{} / ?", format_bytes(transfer.done)),
                        };
                        ui.add(
                            egui::ProgressBar::new(fraction)
                                .desired_width(280.0)
                                .text(text)
                                .animate(true),
                        );
                    }
                    Some((true, message, _)) => {
                        ui.label(RichText::new(message).color(SUCCESS).size(13.0));
                    }
                    Some((false, message, _)) => {
                        ui.label(RichText::new(format!("Hiba: {message}")).color(DANGER).size(13.0));
                    }
                }
            });
        }
    }

    // -----------------------------------------------------------------------
    // Connect view
    // -----------------------------------------------------------------------

    fn connect_view(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                let available = ui.available_width();
                let width = (available - 8.0).clamp(320.0, 760.0);
                let left_pad = ((available - width) / 2.0).max(0.0);
                ui.horizontal(|ui| {
                    ui.add_space(left_pad);
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_max_width(width);
                            self.connect_banner(ui);
                            ui.add_space(4.0);
                            self.device_picker(ui);
                            ui.add_space(12.0);
                            self.pair_form(ui);
                            ui.add_space(12.0);
                            ui.label(
                                RichText::new(
                                    "Csak helyi hálózat: nincs felhő, nincs regisztráció, nincs internetezés. A párosító kód 90 másodpercig érvényes, és csak egyszer használható fel. Ha a telefon kikapcsolja az elérhetőséget vagy bontja a kapcsolatot, a munkamenet azonnal érvénytelenné válik.",
                                )
                                .size(12.0)
                                .color(MUTED),
                            );
                            ui.add_space(8.0);
                        },
                    );
                });
            });
    }

    fn connect_banner(&self, ui: &mut egui::Ui) {
        let Some(banner) = &self.connect_banner else {
            return;
        };
        card_frame(banner.kind.background(), banner.kind.color()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let response = ui.label(RichText::new(&banner.text).color(TEXT).size(14.0));
            if let Some(detail) = &banner.detail {
                response.on_hover_text(format!("Esemény: {detail}"));
            }
        });
    }

    fn device_picker(&mut self, ui: &mut egui::Ui) {
        let devices: Vec<DiscoveredDevice> = self.discovered.values().cloned().collect();
        let discovery_error = self.discovery_error.clone();
        let selected_address = self.address_input.trim().to_string();
        let mut restart_clicked = false;

        card_frame(CARD, BORDER).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("1. lépés – Válassz telefont")
                        .strong()
                        .size(16.0)
                        .color(TEXT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Újrakeresés").clicked() {
                        restart_clicked = true;
                    }
                });
            });
            ui.label(
                RichText::new(
                    "Azok a telefonok jelennek meg, amelyeken az MVP Link elérhetőség be van kapcsolva, és ugyanazon a Wi-Fi hálózaton vannak.",
                )
                .size(12.5)
                .color(MUTED),
            );
            ui.add_space(6.0);

            if let Some(error) = &discovery_error {
                ui.label(
                    RichText::new(format!(
                        "Az automatikus keresés nem érhető el ezen a gépen ({error}). Add meg a telefont kézzel alább."
                    ))
                    .color(WARN)
                    .size(12.5),
                );
                ui.add_space(4.0);
            }

            if devices.is_empty() {
                ui.label(
                    RichText::new("Nem található telefon a helyi hálózaton.").color(WARN),
                );
                ui.label(
                    RichText::new(
                        "Indítsd el az MVP Linket a telefonon, kapcsold be az elérhetőséget, és ellenőrizd, hogy ugyanazon a Wi-Fi-n vagytok. A címet kézzel is megadhatod.",
                    )
                    .size(12.5)
                    .color(MUTED),
                );
            } else {
                for device in &devices {
                    let address = device.display_address();
                    let is_selected = selected_address == address;
                    let version_ok =
                        device.protocol_version.as_deref() == Some(PROTOCOL_VERSION);
                    let fill = if is_selected { ACCENT_DARK } else { CARD_HOVER };
                    let stroke = if is_selected { ACCENT } else { BORDER };

                    let clicked = egui::Frame::new()
                        .fill(fill)
                        .stroke(Stroke::new(1.0, stroke))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(&device.name).strong().size(14.5).color(TEXT),
                                );
                                ui.label(
                                    RichText::new(format!("mDNS · {address}"))
                                        .size(12.0)
                                        .color(MUTED),
                                )
                                .on_hover_text(format!(
                                    "Elérhető címek: {}",
                                    device.addresses_text()
                                ));
                                if !version_ok {
                                    ui.label(
                                        RichText::new("eltérő protokollverzió").size(12.0).color(WARN),
                                    );
                                }
                            })
                            .response
                            .interact(egui::Sense::click())
                            .clicked()
                        })
                        .inner;

                    if clicked {
                        self.address_input = address;
                    }
                }
            }

            ui.add_space(8.0);
            ui.label(RichText::new("Telefon címe (IP:port)").strong().size(13.0).color(TEXT));
            ui.add(
                egui::TextEdit::singleline(&mut self.address_input)
                    .hint_text("pl. 192.168.1.25:47123")
                    .desired_width(280.0),
            );
            ui.label(
                RichText::new("Ha nem adsz meg portot, a program a 47123-as alapértelmezett portot használja.")
                    .size(11.5)
                    .color(MUTED),
            );
        });

        if restart_clicked {
            self.restart_discovery = true;
            self.discovered.clear();
            self.discovery_error = None;
            self.set_toast(NoticeKind::Info, "Új mDNS keresés indítva…");
        }
    }

    fn pair_form(&mut self, ui: &mut egui::Ui) {
        let mut start_clicked = false;
        let mut enter_pressed = false;

        card_frame(CARD, BORDER).show(ui, |ui| {
            ui.label(
                RichText::new("2. lépés – Párosító kód")
                    .strong()
                    .size(16.0)
                    .color(TEXT),
            );
            ui.label(
                RichText::new(
                    "Írd be a telefonon látható 6 jegyű, egyszer használatos kódot. A kód 90 másodpercig érvényes.",
                )
                .size(12.5)
                .color(MUTED),
            );
            ui.add_space(8.0);

            ui.label(RichText::new("Párosító kód").strong().size(13.0).color(TEXT));
            let code_edit = ui.add(
                egui::TextEdit::singleline(&mut self.code_input)
                    .hint_text("000000")
                    .font(egui::FontId::monospace(30.0))
                    .char_limit(6)
                    .align(egui::Align2::CENTER_CENTER)
                    .desired_width(200.0),
            );
            // Only digits may be typed or pasted; keep the field tidy.
            let digits: String = self
                .code_input
                .chars()
                .filter(|c| c.is_ascii_digit())
                .take(6)
                .collect();
            if digits != self.code_input {
                self.code_input = digits;
            }
            if code_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                enter_pressed = true;
            }
            ui.add_space(8.0);

            ui.label(RichText::new("Gép neve (ez jelenik meg a telefonon)").strong().size(13.0).color(TEXT));
            ui.add(
                egui::TextEdit::singleline(&mut self.client_name)
                    .hint_text("pl. MVP-PC (iroda)")
                    .char_limit(64)
                    .desired_width(300.0),
            );
            ui.add_space(10.0);

            if let Some(error) = &self.connect_error {
                let text = error.clone();
                egui::Frame::new()
                    .fill(Color32::from_rgb(58, 26, 30))
                    .stroke(Stroke::new(1.0, DANGER))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(text).color(TEXT).size(13.5));
                    });
                ui.add_space(8.0);
            }

            let can_pair = !self.connecting
                && self.code_input.len() == 6
                && !self.address_input.trim().is_empty()
                && !self.client_name.trim().is_empty();

            ui.horizontal(|ui| {
                let label = if self.connecting {
                    "Kapcsolódás…"
                } else {
                    "Párosítás"
                };
                let button = egui::Button::new(
                    RichText::new(label).strong().size(15.0).color(Color32::WHITE),
                )
                .fill(if can_pair { ACCENT_DARK } else { CARD_HOVER })
                .min_size(egui::vec2(170.0, 40.0));
                if ui.add_enabled(can_pair, button).clicked() {
                    start_clicked = true;
                }
                if self.connecting {
                    ui.spinner();
                    ui.label(RichText::new("Kapcsolódás a telefonhoz…").color(MUTED));
                } else if self.code_input.len() == 6 {
                    ui.label(
                        RichText::new("Az Enter lenyomásával is indíthatod.")
                            .size(12.0)
                            .color(MUTED),
                    );
                }
            });
        });

        if start_clicked || enter_pressed {
            self.start_pair();
        }
    }

    // -----------------------------------------------------------------------
    // Files view
    // -----------------------------------------------------------------------

    fn files_view(&mut self, ui: &mut egui::Ui) {
        let Some(session) = self.session.as_ref() else {
            self.reset_to_connect();
            return;
        };
        let header = format!(
            "{} · {} · kliens: {} · a munkamenet legfeljebb {} percig él",
            session.device_name,
            session.address,
            session.client_name,
            (session.expires_in_secs / 60).max(1)
        );
        let hovered_count = ui.ctx().input(|input| input.raw.hovered_files.len());

        ui.label(RichText::new(header).size(12.5).color(MUTED));
        ui.add_space(6.0);

        self.path_toolbar(ui);
        ui.add_space(8.0);

        // Drag & drop hint / target highlight.
        if hovered_count > 0 {
            let where_to = if self.current_path.is_empty() {
                "a megosztott gyökérbe".to_string()
            } else {
                format!("a(z) „{}” mappába", self.current_path)
            };
            egui::Frame::new()
                .fill(Color32::from_rgb(24, 38, 62))
                .stroke(Stroke::new(1.5, ACCENT))
                .corner_radius(10)
                .inner_margin(egui::Margin::symmetric(14, 12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(format!(
                            "Engedd el a feltöltéshez {where_to} ({hovered_count} fájl)"
                        ))
                        .strong()
                        .color(TEXT),
                    );
                });
            ui.add_space(8.0);
        }

        self.entries_area(ui);
    }

    fn path_toolbar(&mut self, ui: &mut egui::Ui) {
        let path = self.current_path.clone();
        let segments: Vec<String> = if path.is_empty() {
            Vec::new()
        } else {
            path.split('/').map(str::to_string).collect()
        };
        let mut navigate_target: Option<String> = None;
        let mut upload_clicked = false;
        let mut create_clicked = false;
        let mut refresh_clicked = false;

        card_frame(CARD, BORDER).show(ui, |ui| {
            // Breadcrumbs.
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Hely:").color(MUTED).size(12.5));
                if ui
                    .selectable_label(path.is_empty(), RichText::new("Gyökér").strong())
                    .clicked()
                    && !path.is_empty()
                {
                    navigate_target = Some(String::new());
                }
                let mut prefix = String::new();
                for segment in &segments {
                    if !prefix.is_empty() {
                        prefix.push('/');
                    }
                    prefix.push_str(segment);
                    ui.label(RichText::new("/").color(MUTED));
                    let is_current = prefix == path;
                    if ui
                        .selectable_label(is_current, RichText::new(segment).strong())
                        .clicked()
                        && !is_current
                    {
                        navigate_target = Some(prefix.clone());
                    }
                }
            });
            ui.add_space(4.0);

            // Actions.
            ui.horizontal_wrapped(|ui| {
                if ui.button("Fájl feltöltése…").clicked() {
                    upload_clicked = true;
                }
                ui.separator();
                let folder_edit = ui.add(
                    egui::TextEdit::singleline(&mut self.new_folder_name)
                        .hint_text("Új mappa neve")
                        .char_limit(200)
                        .desired_width(170.0),
                );
                let enter_in_folder = folder_edit.lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    && !self.new_folder_name.trim().is_empty();
                if ui.button("Mappa létrehozása").clicked() || enter_in_folder {
                    create_clicked = true;
                }
                ui.separator();
                if ui.button("Frissítés").clicked() {
                    refresh_clicked = true;
                }
                if self.loading_entries {
                    ui.spinner();
                }
            });
            ui.add_space(2.0);
            ui.label(
                RichText::new(
                    "Tipp: húzd ide a fájlokat az ablakba, és a rendszer az aktuális mappába tölti fel őket. Az azonos nevű fájl felülíródik.",
                )
                .size(11.5)
                .color(MUTED),
            );
        });

        if upload_clicked {
            self.pick_and_upload();
        }
        if create_clicked {
            self.create_folder();
        }
        if refresh_clicked {
            self.send_list();
        }
        if let Some(target) = navigate_target {
            self.navigate_to(target);
        }
    }

    fn entries_area(&mut self, ui: &mut egui::Ui) {
        let snapshot = self.entries.clone();
        let loading = self.loading_entries;
        let current_path = self.current_path.clone();

        egui::Frame::new()
            .fill(CARD)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(10)
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.set_min_height(220.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        if snapshot.is_empty() {
                            if loading {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(RichText::new("Mappa betöltése…").color(MUTED));
                                });
                            } else {
                                let where_text = if current_path.is_empty() {
                                    "A megosztott gyökérmappa üres.".to_string()
                                } else {
                                    format!("A(z) „{current_path}” mappa üres.")
                                };
                                ui.add_space(8.0);
                                ui.label(RichText::new(where_text).strong().color(TEXT));
                                ui.label(
                                    RichText::new(
                                        "Tölts fel fájlokat a „Fájl feltöltése…” gombbal, húzd ide őket, vagy hozz létre egy mappát.",
                                    )
                                    .size(12.5)
                                    .color(MUTED),
                                );
                                ui.add_space(8.0);
                            }
                            return;
                        }

                        let mut navigate_target: Option<String> = None;
                        let mut download_entry: Option<FileEntry> = None;
                        let mut rename_entry: Option<FileEntry> = None;
                        let mut delete_entry: Option<FileEntry> = None;

                        egui::Grid::new("files_grid")
                            .num_columns(4)
                            .spacing([18.0, 6.0])
                            .striped(true)
                            .show(ui, |ui| {
                                ui.label(RichText::new("Név").size(12.0).color(MUTED));
                                ui.label(RichText::new("Méret").size(12.0).color(MUTED));
                                ui.label(RichText::new("Módosítva (UTC)").size(12.0).color(MUTED));
                                ui.label(RichText::new("Műveletek").size(12.0).color(MUTED));
                                ui.end_row();

                                for entry in &snapshot {
                                    if entry.is_dir {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new("MAPPA")
                                                    .size(10.0)
                                                    .strong()
                                                    .color(ACCENT),
                                            );
                                            if ui
                                                .selectable_label(
                                                    false,
                                                    RichText::new(truncate_name(
                                                        &entry.name,
                                                        MAX_NAME_CHARS,
                                                    ))
                                                    .strong(),
                                                )
                                                .on_hover_text("Kattints a megnyitáshoz")
                                                .clicked()
                                            {
                                                navigate_target = Some(entry.path.clone());
                                            }
                                        });
                                        ui.label(RichText::new("–").color(MUTED));
                                    } else {
                                        ui.label(truncate_name(&entry.name, MAX_NAME_CHARS));
                                        ui.label(format_bytes(entry.size));
                                    }
                                    ui.label(
                                        RichText::new(format_unix_utc(entry.modified_at))
                                            .color(MUTED),
                                    );
                                    ui.horizontal(|ui| {
                                        if entry.is_dir {
                                            if ui.button("Megnyitás").clicked() {
                                                navigate_target = Some(entry.path.clone());
                                            }
                                        } else if ui.button("Letöltés").clicked() {
                                            download_entry = Some(entry.clone());
                                        }
                                        if ui.button("Átnevezés").clicked() {
                                            rename_entry = Some(entry.clone());
                                        }
                                        if ui.button("Törlés").clicked() {
                                            delete_entry = Some(entry.clone());
                                        }
                                    });
                                    ui.end_row();
                                }
                            });

                        if let Some(entry) = download_entry {
                            self.start_download(&entry);
                        }
                        if let Some(entry) = rename_entry {
                            self.rename_value = entry.name.clone();
                            self.rename_target = Some(entry.path);
                            self.rename_focus_pending = true;
                        }
                        if let Some(entry) = delete_entry {
                            self.delete_target = Some(entry);
                        }
                        if let Some(target) = navigate_target {
                            self.navigate_to(target);
                        }
                    });
            });
    }

    // -----------------------------------------------------------------------
    // Modal windows (rename / delete confirmation)
    // -----------------------------------------------------------------------

    fn windows(&mut self, ctx: &egui::Context) {
        if self.view != View::Files {
            return;
        }

        // Rename dialog.
        if let Some(target) = self.rename_target.clone() {
            let mut confirm = false;
            let mut cancel = false;
            egui::Window::new("Átnevezés")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.set_min_width(340.0);
                    ui.label(
                        RichText::new(format!("Új név ehhez: {target}"))
                            .size(13.0)
                            .color(MUTED),
                    );
                    ui.add_space(4.0);
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.rename_value)
                            .desired_width(f32::INFINITY)
                            .char_limit(200),
                    );
                    if self.rename_focus_pending {
                        response.request_focus();
                        self.rename_focus_pending = false;
                    }
                    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        confirm = true;
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let save = egui::Button::new(
                            RichText::new("Mentés").strong().color(Color32::WHITE),
                        )
                        .fill(ACCENT_DARK);
                        if ui.add(save).clicked() {
                            confirm = true;
                        }
                        if ui.button("Mégse").clicked() {
                            cancel = true;
                        }
                    });
                });
            if confirm {
                self.confirm_rename();
            } else if cancel {
                self.rename_target = None;
                self.rename_value.clear();
            }
        }

        // Delete confirmation dialog.
        if let Some(target) = self.delete_target.clone() {
            let mut confirm = false;
            let mut cancel = false;
            egui::Window::new("Törlés megerősítése")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.set_min_width(360.0);
                    let question = if target.is_dir {
                        format!(
                            "Biztosan törlöd a(z) „{}” mappát és a benne lévő összes fájlt?",
                            target.name
                        )
                    } else {
                        format!("Biztosan törlöd a(z) „{}” fájlt?", target.name)
                    };
                    ui.label(RichText::new(question).strong().color(TEXT));
                    ui.label(
                        RichText::new("A törlés a telefonon azonnal megtörténik, és nem vonható vissza.")
                            .size(12.5)
                            .color(MUTED),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        let delete = egui::Button::new(
                            RichText::new("Törlés").strong().color(Color32::WHITE),
                        )
                        .fill(DANGER_DARK);
                        if ui.add(delete).clicked() {
                            confirm = true;
                        }
                        if ui.button("Mégse").clicked() {
                            cancel = true;
                        }
                    });
                });
            if confirm {
                self.confirm_delete();
            } else if cancel {
                self.delete_target = None;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// eframe entry point
// ---------------------------------------------------------------------------

impl eframe::App for LinkApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_events(&ctx);
        self.handle_dropped_files(&ctx);
        self.expire_transient_state();

        egui::Panel::top("mvp_top_bar")
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(egui::Margin::symmetric(18, 10)),
            )
            .show(ui, |ui| self.top_bar(ui));

        egui::Panel::bottom("mvp_status_bar")
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(egui::Margin::symmetric(18, 6)),
            )
            .show(ui, |ui| self.status_bar(ui));

        if self.view == View::Files && !self.transfers.is_empty() {
            egui::Panel::bottom("mvp_transfers_panel")
                .frame(
                    egui::Frame::new()
                        .fill(Color32::from_rgb(19, 22, 30))
                        .inner_margin(egui::Margin::symmetric(18, 8)),
                )
                .show(ui, |ui| self.transfers_panel(ui));
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::same(18)),
            )
            .show(ui, |ui| match self.view {
                View::Connect => self.connect_view(ui),
                View::Files => self.files_view(ui),
            });

        self.windows(&ctx);
        self.schedule_repaint(&ctx);
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A rounded card frame used for the main sections; call `.show(ui, ...)` on it.
fn card_frame(fill: Color32, stroke: Color32) -> egui::Frame {
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(10)
        .inner_margin(egui::Margin::same(14))
}

/// Apply the dark palette and spacing.
fn configure_style(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = PANEL;
    visuals.window_stroke = Stroke::new(1.0, BORDER);
    visuals.extreme_bg_color = Color32::from_rgb(12, 14, 19);
    visuals.faint_bg_color = Color32::from_rgb(27, 30, 40);
    visuals.override_text_color = Some(TEXT);
    visuals.selection.bg_fill = ACCENT_DARK;
    visuals.selection.stroke = Stroke::new(1.0, ACCENT);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.inactive.bg_fill = CARD;
    visuals.widgets.inactive.weak_bg_fill = CARD;
    visuals.widgets.hovered.bg_fill = CARD_HOVER;
    visuals.widgets.hovered.weak_bg_fill = CARD_HOVER;
    visuals.widgets.active.bg_fill = ACCENT_DARK;
    visuals.widgets.active.weak_bg_fill = ACCENT_DARK;
    visuals.hyperlink_color = ACCENT;
    ctx.set_visuals(visuals);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.interact_size.y = 30.0;
    });
}

/// Default client name shown on the phone: `MVP-PC (HOSTNAME)`.
fn default_client_name() -> String {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    let host = host.trim();
    let host: String = host.chars().filter(|c| !c.is_control()).take(40).collect();
    if host.is_empty() {
        "MVP-PC".to_string()
    } else {
        format!("MVP-PC ({host})")
    }
}

/// Best-effort home directory for file dialogs (no extra dependency).
fn home_directory() -> Option<PathBuf> {
    let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(key)
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
}

/// Shorten a long file name for display, keeping the beginning and adding `…`.
fn truncate_name(name: &str, max_chars: usize) -> String {
    let count = name.chars().count();
    if count <= max_chars {
        return name.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = name.chars().take(keep).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::file_name_of;

    #[test]
    fn truncate_name_keeps_short_names_and_shortens_long_ones() {
        assert_eq!(truncate_name("foto.jpg", 20), "foto.jpg");
        // "árvíztűrő.txt" is exactly 13 characters long.
        assert_eq!(truncate_name("árvíztűrő.txt", 13), "árvíztűrő.txt");
        let shortened = truncate_name("árvíztűrő.txt", 12);
        assert_eq!(shortened.chars().count(), 12);
        assert!(shortened.ends_with('…'));
        let long = "a".repeat(100);
        let truncated = truncate_name(&long, 10);
        assert_eq!(truncated.chars().count(), 10);
        assert!(truncated.ends_with('…'));
        // Multi-byte characters must not be split.
        let long_unicode = "ő".repeat(30);
        let truncated = truncate_name(&long_unicode, 5);
        assert_eq!(truncated.chars().count(), 5);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn session_file_name_helper_agrees_with_client() {
        assert_eq!(file_name_of("docs/levél.txt"), "levél.txt");
    }

    #[test]
    fn default_client_name_is_never_empty() {
        let name = default_client_name();
        assert!(!name.trim().is_empty());
        assert!(name.chars().count() <= 64);
    }

    #[test]
    fn banner_kinds_have_distinct_colors() {
        assert_ne!(NoticeKind::Info.color(), NoticeKind::Error.color());
        assert_ne!(NoticeKind::Success.background(), NoticeKind::Error.background());
        let banner = Banner::new(NoticeKind::Info, "szöveg").with_detail("server_stopped");
        assert_eq!(banner.detail.as_deref(), Some("server_stopped"));
    }
}
