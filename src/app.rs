// SPDX-License-Identifier: GPL-3.0-or-later

//! Multi-tab native GPU GUI for T2000 built on `eframe` / `egui`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use directories::UserDirs;
use eframe::egui::{
    self, Align2, Color32, Key, Pos2, Rect, RichText, Stroke, Vec2,
};

use crate::config::{
    ConnectionProfile, ProfileStore, WindowLayout, DEFAULT_FONT_SIZE, DEFAULT_HEX_HEIGHT,
    DEFAULT_TERM_COLS, DEFAULT_TERM_ROWS,
};
use crate::fonts::{
    apply_terminal_font, discover_monospace_fonts, inspect_monospace_font_file, terminal_font_id,
    SystemFont, BUILTIN_FONT_LABEL,
};
use crate::logging::{Direction, HexInspector, LogFormat, SessionLogger};
use crate::serial::ports::{list_serial_ports, DiscoveredPort};
use crate::serial::{
    ModemSignals, SerialConfig, SerialDataBits, SerialEvent, SerialFlowControl, SerialParity,
    SerialSession, SerialStopBits, STANDARD_BAUD_RATES,
};
use crate::terminal::cell::CellAttrs;
use crate::terminal::input::{
    encode_key, encode_paste, BackspaceMode, KeyModifiers, NewlineMode, TerminalKey,
};
use crate::terminal::TerminalEmulator;
use crate::transfer::ascii::{AsciiSendOptions, AsciiSender};
use crate::transfer::xmodem::{XmodemReceiver, XmodemSender, YmodemReceiver};
use crate::transfer::zmodem::{ZmodemDetector, ZmodemReceiver, ZmodemSender};
use crate::transfer::{TransferProgress, TransferProtocol, TransferStatus};

const DEFAULT_FG: (u8, u8, u8) = (220, 226, 232);
const DEFAULT_BG: (u8, u8, u8) = (18, 21, 26);
const TERMINAL_PADDING: Vec2 = Vec2::new(8.0, 6.0);
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/t2000-icon-256.png");

const VT_LAYOUT_PRESETS: &[(&str, usize, usize)] = &[
    ("80 × 25 (VT220 Default)", 80, 25),
    ("80 × 24 (VT100)", 80, 24),
    ("80 × 43", 80, 43),
    ("80 × 50", 80, 50),
    ("132 × 25 (VT220 Wide)", 132, 25),
    ("132 × 24 (VT100 Wide)", 132, 24),
    ("132 × 43", 132, 43),
];

const FONT_SIZE_PRESETS: &[f32] = &[10.0, 12.0, 14.0, 16.0, 18.0, 20.0, 24.0];

#[derive(Debug, Clone, Copy)]
struct PendingWindowResize {
    cols: usize,
    rows: usize,
    pos: Option<[f32; 2]>,
    pos_applied: bool,
    delay_frames: u8,
    attempts_left: u8,
}

enum ActiveTransfer {
    Ascii(AsciiSender),
    XmodemSend(XmodemSender),
    XmodemRecv {
        receiver: XmodemReceiver,
        dest_path: PathBuf,
    },
    YmodemRecv {
        receiver: YmodemReceiver,
        dest_dir: PathBuf,
        saved_files: Vec<String>,
    },
    ZmodemSend(ZmodemSender),
    ZmodemRecv {
        receiver: ZmodemReceiver,
        dest_dir: PathBuf,
        saved_files: Vec<String>,
    },
}

impl ActiveTransfer {
    fn progress(&self) -> &TransferProgress {
        match self {
            ActiveTransfer::Ascii(s) => &s.progress,
            ActiveTransfer::XmodemSend(s) => &s.progress,
            ActiveTransfer::XmodemRecv { receiver, .. } => &receiver.progress,
            ActiveTransfer::YmodemRecv { receiver, .. } => &receiver.progress,
            ActiveTransfer::ZmodemSend(s) => &s.progress,
            ActiveTransfer::ZmodemRecv { receiver, .. } => &receiver.progress,
        }
    }

    fn is_active(&self) -> bool {
        match self {
            ActiveTransfer::Ascii(s) => s.is_active(),
            ActiveTransfer::XmodemSend(s) => s.is_active(),
            ActiveTransfer::XmodemRecv { receiver, .. } => receiver.is_active(),
            ActiveTransfer::YmodemRecv { receiver, .. } => receiver.is_active(),
            ActiveTransfer::ZmodemSend(s) => s.is_active(),
            ActiveTransfer::ZmodemRecv { receiver, .. } => receiver.is_active(),
        }
    }

    fn cancel(&mut self) -> Vec<u8> {
        match self {
            ActiveTransfer::Ascii(s) => {
                s.cancel();
                Vec::new()
            }
            ActiveTransfer::XmodemSend(s) => s.cancel(),
            ActiveTransfer::XmodemRecv { receiver, .. } => receiver.cancel(),
            ActiveTransfer::YmodemRecv { receiver, .. } => receiver.cancel(),
            ActiveTransfer::ZmodemSend(s) => s.cancel(),
            ActiveTransfer::ZmodemRecv { receiver, .. } => receiver.cancel(),
        }
    }
}

struct SessionTab {
    id: usize,
    label: String,
    config: SerialConfig,
    use_loopback: bool,
    local_echo: bool,
    tx_newline: NewlineMode,
    backspace: BackspaceMode,
    terminal: TerminalEmulator,
    session: Option<SerialSession>,
    signals: ModemSignals,
    logger: Option<SessionLogger>,
    hex: HexInspector,
    show_hex: bool,
    hex_height: f32,
    scroll_offset: usize,
    status_message: Option<String>,
    transfer: Option<ActiveTransfer>,
    zmodem_detector: ZmodemDetector,
    zmodem_noticed: bool,
    font: Option<SystemFont>,
    font_size: f32,
}

impl SessionTab {
    fn new(id: usize, default_port: Option<String>) -> Self {
        let mut config = SerialConfig::default();
        if let Some(p) = default_port {
            config.port = p;
        }
        Self {
            id,
            label: format!("Session {}", id),
            config,
            use_loopback: false,
            local_echo: false,
            tx_newline: NewlineMode::Cr,
            backspace: BackspaceMode::Del,
            terminal: TerminalEmulator::new(DEFAULT_TERM_COLS, DEFAULT_TERM_ROWS, 10_000),
            session: None,
            signals: ModemSignals::default(),
            logger: None,
            hex: HexInspector::new(512),
            show_hex: false,
            hex_height: DEFAULT_HEX_HEIGHT,
            scroll_offset: 0,
            status_message: None,
            transfer: None,
            zmodem_detector: ZmodemDetector::default(),
            zmodem_noticed: false,
            font: None,
            font_size: DEFAULT_FONT_SIZE,
        }
    }

    fn font_display_name(&self) -> &str {
        self.font
            .as_ref()
            .map(|f| f.name.as_str())
            .unwrap_or(BUILTIN_FONT_LABEL)
    }

    fn tab_title(&self) -> String {
        if !self.terminal.state.title.is_empty() {
            return self.terminal.state.title.clone();
        }
        if self.use_loopback {
            return format!("Loopback #{}", self.id);
        }
        if !self.config.port.is_empty() {
            let short = if let Some(rest) = self.config.port.strip_prefix("usb://") {
                rest.rsplit('/').next().unwrap_or(rest)
            } else {
                self.config
                    .port
                    .rsplit('/')
                    .next()
                    .unwrap_or(&self.config.port)
            };
            return format!("{} ({})", short, self.config.baud_rate);
        }
        self.label.clone()
    }

    fn is_connected(&self) -> bool {
        self.session.is_some()
    }

    fn connect(&mut self) {
        self.disconnect();
        self.status_message = None;
        self.zmodem_noticed = false;
        self.zmodem_detector.reset();

        if self.use_loopback {
            self.session = Some(SerialSession::open_loopback());
            self.status_message = Some("Connected to local loopback".to_string());
            return;
        }

        match SerialSession::open(&self.config) {
            Ok(sess) => {
                self.signals.dtr = self.config.dtr_on_open;
                self.signals.rts = self.config.rts_on_open;
                self.session = Some(sess);
                self.status_message = Some(format!(
                    "Connected to {} ({})",
                    self.config.port,
                    self.config.framing_summary()
                ));
            }
            Err(err) => {
                self.status_message = Some(err);
            }
        }
    }

    fn disconnect(&mut self) {
        self.transfer = None;
        if let Some(mut sess) = self.session.take() {
            sess.disconnect();
        }
        self.signals = ModemSignals::default();
    }

    fn send_bytes(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.scroll_offset = 0;
        self.hex.record(Direction::Tx, &bytes);
        if self.local_echo {
            self.terminal.feed(&bytes);
        }
        if let Some(ref sess) = self.session {
            sess.send(bytes);
        }
    }

    fn poll_io(&mut self, download_dir: &Path, zmodem_auto_receive: bool) {
        let now = Instant::now();

        // Drive periodic transfer timers (ASCII pacing, X/YMODEM re-polling, ZMODEM streaming & timeouts).
        let mut tick_tx = Vec::new();
        let mut tick_status: Option<String> = None;
        if let Some(ref mut xfer) = self.transfer {
            let was_active = xfer.is_active();
            match xfer {
                ActiveTransfer::Ascii(sender) => {
                    tick_tx = sender.poll_tx(now);
                }
                ActiveTransfer::XmodemRecv { receiver, .. } => {
                    tick_tx = receiver.poll_tick(now);
                }
                ActiveTransfer::YmodemRecv { receiver, .. } => {
                    tick_tx = receiver.poll_tick(now);
                }
                ActiveTransfer::ZmodemSend(sender) => {
                    tick_tx = sender.poll_tx(now);
                }
                ActiveTransfer::ZmodemRecv {
                    receiver,
                    dest_dir,
                    saved_files,
                } => {
                    tick_tx = receiver.poll_tick(now);
                    if was_active && receiver.progress.status == TransferStatus::Completed {
                        tick_status = Some(format!(
                            "ZMODEM received {} file(s) -> {}",
                            saved_files.len(),
                            dest_dir.display()
                        ));
                    }
                }
                ActiveTransfer::XmodemSend(_) => {}
            }
        }
        if !tick_tx.is_empty() {
            self.hex.record(Direction::Tx, &tick_tx);
            if let Some(ref sess) = self.session {
                sess.send(tick_tx);
            }
        }
        if let Some(msg) = tick_status {
            self.status_message = Some(msg);
            self.zmodem_noticed = false;
            self.zmodem_detector.reset();
        }

        let events = match self.session {
            Some(ref sess) => sess.poll_events(),
            None => return,
        };

        let mut disconnected = false;
        for ev in events {
            match ev {
                SerialEvent::Data(data) => {
                    self.hex.record(Direction::Rx, &data);
                    if let Some(ref mut log) = self.logger {
                        log.write_rx(&data);
                    }

                    // If an XMODEM/YMODEM/ZMODEM transfer owns the wire, route RX there.
                    let mut consumed_by_transfer = false;
                    let mut tx_reply = Vec::new();
                    let mut finish_xmodem_recv: Option<(PathBuf, Vec<u8>)> = None;
                    let mut ymodem_new_files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
                    let mut transfer_status_msg: Option<String> = None;
                    let mut reset_zmodem_detector = false;

                    if let Some(ref mut xfer) = self.transfer {
                        match xfer {
                            ActiveTransfer::XmodemSend(sender) if sender.is_active() => {
                                tx_reply = sender.on_rx(&data);
                                consumed_by_transfer = true;
                                if sender.progress.status == TransferStatus::Completed {
                                    transfer_status_msg = Some(format!(
                                        "Sent {} ({} bytes)",
                                        sender.progress.filename, sender.progress.bytes_transferred
                                    ));
                                }
                            }
                            ActiveTransfer::XmodemRecv {
                                receiver,
                                dest_path,
                            } if receiver.is_active() => {
                                tx_reply = receiver.on_rx(&data);
                                consumed_by_transfer = true;
                                if receiver.progress.status == TransferStatus::Completed {
                                    finish_xmodem_recv =
                                        Some((dest_path.clone(), receiver.received.clone()));
                                }
                            }
                            ActiveTransfer::YmodemRecv {
                                receiver,
                                dest_dir,
                                saved_files,
                            } if receiver.is_active() => {
                                tx_reply = receiver.on_rx(&data);
                                consumed_by_transfer = true;
                                for f in receiver.take_completed_files() {
                                    let out_path = dest_dir.join(&f.filename);
                                    saved_files.push(f.filename);
                                    ymodem_new_files.push((out_path, f.data));
                                }
                                if receiver.progress.status == TransferStatus::Completed {
                                    transfer_status_msg = Some(format!(
                                        "YMODEM received {} file(s) -> {}",
                                        saved_files.len(),
                                        dest_dir.display()
                                    ));
                                }
                            }
                            ActiveTransfer::ZmodemSend(sender) if sender.is_active() => {
                                tx_reply = sender.on_rx(&data);
                                consumed_by_transfer = true;
                                if sender.progress.status == TransferStatus::Completed {
                                    transfer_status_msg = Some(format!(
                                        "ZMODEM sent {} file(s)",
                                        sender.files_total()
                                    ));
                                    reset_zmodem_detector = true;
                                }
                            }
                            ActiveTransfer::ZmodemRecv {
                                receiver,
                                dest_dir,
                                saved_files,
                            } if receiver.is_active() => {
                                tx_reply = receiver.on_rx(&data);
                                consumed_by_transfer = true;
                                for f in receiver.take_completed_files() {
                                    saved_files.push(f.filename.clone());
                                    transfer_status_msg = Some(format!(
                                        "ZMODEM saved {} ({} bytes)",
                                        f.filename, f.bytes_written
                                    ));
                                }
                                if receiver.progress.status == TransferStatus::Completed {
                                    transfer_status_msg = Some(format!(
                                        "ZMODEM received {} file(s) -> {}",
                                        saved_files.len(),
                                        dest_dir.display()
                                    ));
                                    reset_zmodem_detector = true;
                                }
                            }
                            _ => {}
                        }
                    }

                    if !tx_reply.is_empty() {
                        self.hex.record(Direction::Tx, &tx_reply);
                        if let Some(ref sess) = self.session {
                            sess.send(tx_reply);
                        }
                    }

                    if let Some((path, bytes)) = finish_xmodem_recv {
                        match fs::write(&path, &bytes) {
                            Ok(()) => {
                                self.status_message = Some(format!(
                                    "Received {} bytes -> {}",
                                    bytes.len(),
                                    path.display()
                                ));
                            }
                            Err(e) => {
                                self.status_message =
                                    Some(format!("Failed saving received file: {}", e));
                            }
                        }
                    }

                    for (path, bytes) in ymodem_new_files {
                        if let Some(parent) = path.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        match fs::write(&path, &bytes) {
                            Ok(()) => {
                                self.status_message = Some(format!(
                                    "YMODEM saved {} ({} bytes)",
                                    path.file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("file"),
                                    bytes.len()
                                ));
                            }
                            Err(e) => {
                                self.status_message =
                                    Some(format!("Failed saving {}: {}", path.display(), e));
                            }
                        }
                    }

                    if let Some(msg) = transfer_status_msg {
                        self.status_message = Some(msg);
                    }
                    if reset_zmodem_detector {
                        self.zmodem_noticed = false;
                        self.zmodem_detector.reset();
                    }

                    if !consumed_by_transfer {
                        if self.zmodem_detector.feed(&data) {
                            if zmodem_auto_receive {
                                self.zmodem_detector.reset();
                                self.zmodem_noticed = false;
                                let recv = ZmodemReceiver::to_directory(download_dir.to_path_buf());
                                let init = recv.start_bytes();
                                self.hex.record(Direction::Tx, &init);
                                if let Some(ref sess) = self.session {
                                    sess.send(init);
                                }
                                self.transfer = Some(ActiveTransfer::ZmodemRecv {
                                    receiver: recv,
                                    dest_dir: download_dir.to_path_buf(),
                                    saved_files: Vec::new(),
                                });
                                self.status_message = Some(format!(
                                    "Auto-receiving ZMODEM -> {}…",
                                    download_dir.display()
                                ));
                                continue;
                            } else if !self.zmodem_noticed {
                                self.zmodem_noticed = true;
                                self.status_message = Some(
                                    "ZMODEM ZRQINIT header detected (use Transfer → Receive ZMODEM…)"
                                        .into(),
                                );
                            }
                        }
                        self.terminal.feed(&data);
                        let replies = self.terminal.take_responses();
                        if !replies.is_empty() {
                            self.hex.record(Direction::Tx, &replies);
                            if let Some(ref sess) = self.session {
                                sess.send(replies);
                            }
                        }
                    }
                }
                SerialEvent::Signals(sig) => {
                    self.signals = sig;
                }
                SerialEvent::Error(msg) => {
                    self.status_message = Some(msg);
                }
                SerialEvent::Disconnected => {
                    disconnected = true;
                }
            }
        }

        if disconnected {
            self.session = None;
            self.signals = ModemSignals::default();
            if self.status_message.is_none() {
                self.status_message = Some("Disconnected".to_string());
            }
        }
    }

    fn apply_profile(
        &mut self,
        profile: &ConnectionProfile,
        available_fonts: &[SystemFont],
    ) -> WindowLayout {
        if self.is_connected() && self.config != profile.serial {
            self.disconnect();
        }
        let layout = profile.window_layout.sanitized();
        self.config = profile.serial.clone();
        self.use_loopback = profile.serial.port.is_empty();
        self.local_echo = profile.local_echo;
        self.terminal.state.rx_crlf = profile.rx_crlf;
        self.tx_newline = profile.tx_newline;
        self.backspace = profile.backspace;
        self.font_size = layout.font_size;
        self.show_hex = layout.show_hex;
        self.hex_height = layout.hex_height;
        self.terminal.resize(layout.cols, layout.rows);
        self.label = profile.name.clone();

        let (resolved_font, font_missing) = resolve_profile_font(&layout, available_fonts);
        self.font = resolved_font;

        if let Some(missing) = font_missing {
            self.status_message = Some(format!(
                "Loaded profile '{}' ({}×{}; font '{}' not found, using {})",
                profile.name, layout.cols, layout.rows, missing, BUILTIN_FONT_LABEL
            ));
        } else {
            self.status_message = Some(format!(
                "Loaded profile '{}' ({}×{})",
                profile.name, layout.cols, layout.rows
            ));
        }
        layout
    }

    fn current_window_layout(&self, window_pos: Option<[f32; 2]>) -> WindowLayout {
        WindowLayout {
            cols: self.terminal.state.grid.cols,
            rows: self.terminal.state.grid.rows,
            font_size: self.font_size,
            font_name: self.font.as_ref().map(|f| f.name.clone()),
            font_path: self
                .font
                .as_ref()
                .map(|f| f.path.to_string_lossy().into_owned()),
            font_face_index: self.font.as_ref().map(|f| f.face_index).unwrap_or(0),
            show_hex: self.show_hex,
            hex_height: self.hex_height,
            window_pos,
        }
        .sanitized()
    }

    fn to_profile(&self, name: String, window_pos: Option<[f32; 2]>) -> ConnectionProfile {
        let mut serial = self.config.clone();
        if self.use_loopback {
            serial.port.clear();
        }
        ConnectionProfile {
            name,
            serial,
            local_echo: self.local_echo,
            rx_crlf: self.terminal.state.rx_crlf,
            tx_newline: self.tx_newline,
            backspace: self.backspace,
            window_layout: self.current_window_layout(window_pos),
        }
    }
}

pub struct T2000App {
    tabs: Vec<SessionTab>,
    active_tab: usize,
    next_tab_id: usize,
    discovered_ports: Vec<DiscoveredPort>,
    available_fonts: Vec<SystemFont>,
    loaded_font_key: Option<(PathBuf, u32)>,
    profiles: ProfileStore,
    save_profile_open: bool,
    save_profile_name: String,
    save_profile_include_pos: bool,
    serial_setup_open: bool,
    font_picker_open: bool,
    about_open: bool,
    about_icon_tex: Option<egui::TextureHandle>,
    font_search: String,
    always_show_tab_bar: bool,
    hex_panel_gen: u64,
    pending_resize: Option<PendingWindowResize>,
    last_window_title: String,
    last_blink: Instant,
    download_dir: PathBuf,
    zmodem_auto_receive: bool,
}

impl T2000App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let _ = apply_terminal_font(&cc.egui_ctx, None);
        let discovered_ports = list_serial_ports();
        let available_fonts = discover_monospace_fonts();
        let default_port = discovered_ports.first().map(|p| p.path.clone());
        let profiles = ProfileStore::load_default();
        let mut first_tab = SessionTab::new(1, default_port);
        if first_tab.config.port.is_empty() {
            first_tab.use_loopback = true;
        }
        let download_dir = UserDirs::new()
            .and_then(|u| {
                u.download_dir()
                    .map(PathBuf::from)
                    .or_else(|| Some(u.home_dir().to_path_buf()))
            })
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        Self {
            tabs: vec![first_tab],
            active_tab: 0,
            next_tab_id: 2,
            discovered_ports,
            available_fonts,
            loaded_font_key: None,
            profiles,
            save_profile_open: false,
            save_profile_name: String::new(),
            save_profile_include_pos: true,
            serial_setup_open: false,
            font_picker_open: false,
            about_open: false,
            about_icon_tex: None,
            font_search: String::new(),
            always_show_tab_bar: false,
            hex_panel_gen: 0,
            pending_resize: Some(PendingWindowResize {
                cols: DEFAULT_TERM_COLS,
                rows: DEFAULT_TERM_ROWS,
                pos: None,
                pos_applied: false,
                delay_frames: 0,
                attempts_left: 6,
            }),
            last_window_title: String::new(),
            last_blink: Instant::now(),
            download_dir,
            zmodem_auto_receive: true,
        }
    }

    fn refresh_ports(&mut self) {
        self.discovered_ports = list_serial_ports();
    }

    fn refresh_fonts(&mut self) {
        self.available_fonts = discover_monospace_fonts();
    }

    fn request_grid_size(
        &mut self,
        cols: usize,
        rows: usize,
        pos: Option<[f32; 2]>,
        delay_frames: u8,
    ) {
        self.pending_resize = Some(PendingWindowResize {
            cols: cols.clamp(20, 320),
            rows: rows.clamp(5, 160),
            pos,
            pos_applied: false,
            delay_frames,
            attempts_left: 6,
        });
    }

    fn preserve_active_grid(&mut self) {
        self.preserve_active_grid_delayed(0);
    }

    fn preserve_active_grid_delayed(&mut self, delay_frames: u8) {
        let grid = &self.tabs[self.active_tab].terminal.state.grid;
        let (cols, rows) = (grid.cols, grid.rows);
        self.request_grid_size(cols, rows, None, delay_frames);
    }

    fn sync_active_font(&mut self, ctx: &egui::Context) {
        let desired_key = self.tabs[self.active_tab].font.as_ref().map(SystemFont::key);
        if desired_key == self.loaded_font_key {
            return;
        }
        let desired_font = self.tabs[self.active_tab].font.clone();
        match apply_terminal_font(ctx, desired_font.as_ref()) {
            Ok(()) => {
                self.loaded_font_key = desired_key;
            }
            Err(e) => {
                self.tabs[self.active_tab].font = None;
                self.tabs[self.active_tab].status_message = Some(e);
                let _ = apply_terminal_font(ctx, None);
                self.loaded_font_key = None;
            }
        }
    }

    fn browse_font_file(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Monospace Fonts", &["ttf", "otf", "ttc"])
            .pick_file()
        else {
            return;
        };
        match inspect_monospace_font_file(&path) {
            Ok(font) => {
                let name = font.name.clone();
                self.tabs[self.active_tab].font = Some(font);
                self.tabs[self.active_tab].status_message = Some(format!("Terminal font: {}", name));
                self.preserve_active_grid_delayed(1);
            }
            Err(err) => {
                self.tabs[self.active_tab].status_message = Some(err);
            }
        }
    }

    fn add_tab(&mut self) {
        let had_tab_bar = self.tabs.len() > 1 || self.always_show_tab_bar;
        let default_port = self.discovered_ports.first().map(|p| p.path.clone());
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let mut new_tab = SessionTab::new(id, default_port);
        if new_tab.config.port.is_empty() {
            new_tab.use_loopback = true;
        }
        let active_grid = &self.tabs[self.active_tab].terminal.state.grid;
        new_tab.terminal.resize(active_grid.cols, active_grid.rows);
        new_tab.font_size = self.tabs[self.active_tab].font_size;
        new_tab.font = self.tabs[self.active_tab].font.clone();
        self.tabs.push(new_tab);
        self.active_tab = self.tabs.len() - 1;
        let has_tab_bar = self.tabs.len() > 1 || self.always_show_tab_bar;
        if had_tab_bar != has_tab_bar {
            self.preserve_active_grid();
        }
    }

    fn close_tab(&mut self, idx: usize) {
        if self.tabs.len() <= 1 {
            self.tabs[0].disconnect();
            return;
        }
        let had_tab_bar = self.tabs.len() > 1 || self.always_show_tab_bar;
        self.tabs[idx].disconnect();
        self.tabs.remove(idx);
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
        let has_tab_bar = self.tabs.len() > 1 || self.always_show_tab_bar;
        if had_tab_bar != has_tab_bar {
            self.preserve_active_grid();
        }
    }

    fn start_log_dialog(tab: &mut SessionTab, format: LogFormat) {
        if let Some(path) = rfd::FileDialog::new()
            .set_file_name("t2000-session.log")
            .save_file()
        {
            match SessionLogger::start(&path, format) {
                Ok(l) => {
                    let kind = match format {
                        LogFormat::Raw => "raw",
                        LogFormat::Timestamped => "timestamped",
                    };
                    tab.status_message = Some(format!("Logging {} -> {}", kind, l.path().display()));
                    tab.logger = Some(l);
                }
                Err(e) => tab.status_message = Some(e),
            }
        }
    }

    fn apply_flow_control_change(tab: &mut SessionTab, prev_flow: SerialFlowControl) {
        if tab.config.flow_control != prev_flow {
            let next_flow = tab.config.flow_control;
            if let Some(ref sess) = tab.session {
                sess.set_flow_control(next_flow);
                tab.status_message = Some(format!("Flow control: {}", next_flow.display_label()));
            }
        }
    }
}

impl eframe::App for T2000App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Poll all tabs so background serial sessions stay live and logged.
        for tab in &mut self.tabs {
            tab.poll_io(&self.download_dir, self.zmodem_auto_receive);
        }
        // Keep serial RX/modem LEDs responsive.
        ctx.request_repaint_after(Duration::from_millis(16));

        // Keep native window title synced with active tab and connection state.
        {
            let tab = &self.tabs[self.active_tab];
            let title = if tab.is_connected() {
                format!("T2000 — {}", tab.tab_title())
            } else {
                format!("T2000 — {} (Disconnected)", tab.tab_title())
            };
            if title != self.last_window_title {
                self.last_window_title = title.clone();
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
            }
        }

        // Deferred actions triggered from menus so we avoid conflicting borrows on `self`.
        let mut add_tab_clicked = false;
        let mut close_active_tab_clicked = false;
        let mut refresh_clicked = false;
        let mut refresh_fonts_clicked = false;
        let mut browse_font_clicked = false;
        let mut open_font_picker = false;
        let mut open_about = false;
        let mut open_save_profile = false;
        let mut open_serial_setup = false;
        let mut load_profile: Option<ConnectionProfile> = None;
        let mut delete_profile: Option<String> = None;
        let mut requested_layout: Option<(usize, usize)> = None;
        let mut preserve_grid_after_change = false;
        let mut font_changed = false;
        let mut toggle_always_show_tabs = false;
        let mut quit_clicked = false;

        // --- Standard Top Menu Bar ---
        egui::TopBottomPanel::top("t2000_menu").show(ctx, |ui| {
            let discovered = self.discovered_ports.clone();
            let available_fonts = self.available_fonts.clone();
            let saved_profiles = self.profiles.profiles.clone();
            let tab_count = self.tabs.len();
            let always_show_tabs = self.always_show_tab_bar;
            let tab = &mut self.tabs[self.active_tab];
            let locked = tab.is_connected();

            egui::menu::bar(ui, |ui| {
                // File Menu
                ui.menu_button("File", |ui| {
                    if ui.button("New Tab").clicked() {
                        add_tab_clicked = true;
                        ui.close_menu();
                    }
                    let close_label = if tab_count > 1 {
                        "Close Tab"
                    } else {
                        "Disconnect Session"
                    };
                    if ui.button(close_label).clicked() {
                        close_active_tab_clicked = true;
                        ui.close_menu();
                    }

                    ui.separator();

                    ui.menu_button("Profiles", |ui| {
                        if saved_profiles.is_empty() {
                            ui.label(RichText::new("No saved profiles").weak());
                        } else {
                            for prof in &saved_profiles {
                                ui.horizontal(|ui| {
                                    let l = prof.window_layout.sanitized();
                                    let label = format!(
                                        "{} ({} · {}×{})",
                                        prof.name,
                                        prof.serial.framing_summary(),
                                        l.cols,
                                        l.rows
                                    );
                                    if ui.button(label).clicked() {
                                        load_profile = Some(prof.clone());
                                        ui.close_menu();
                                    }
                                    if ui
                                        .small_button("×")
                                        .on_hover_text("Delete profile")
                                        .clicked()
                                    {
                                        delete_profile = Some(prof.name.clone());
                                    }
                                });
                            }
                        }
                        ui.separator();
                        if ui.button("Save Current Profile…").clicked() {
                            open_save_profile = true;
                            ui.close_menu();
                        }
                    });

                    ui.separator();

                    if tab.logger.is_some() {
                        if ui
                            .button(
                                RichText::new("● Stop Session Log")
                                    .color(Color32::from_rgb(245, 95, 95)),
                            )
                            .clicked()
                        {
                            tab.logger = None;
                            tab.status_message = Some("Stopped session log".to_string());
                            ui.close_menu();
                        }
                    } else {
                        if ui.button("Start Raw Log…").clicked() {
                            Self::start_log_dialog(tab, LogFormat::Raw);
                            ui.close_menu();
                        }
                        if ui.button("Start Timestamped Log…").clicked() {
                            Self::start_log_dialog(tab, LogFormat::Timestamped);
                            ui.close_menu();
                        }
                    }

                    ui.separator();

                    if ui.button("Quit").clicked() {
                        quit_clicked = true;
                        ui.close_menu();
                    }
                });

                // Connection Menu
                ui.menu_button("Connection", |ui| {
                    if locked {
                        if ui
                            .button(
                                RichText::new("Disconnect")
                                    .color(Color32::from_rgb(245, 115, 115)),
                            )
                            .clicked()
                        {
                            tab.disconnect();
                            ui.close_menu();
                        }
                    } else if ui
                        .button(RichText::new("Connect").color(Color32::from_rgb(100, 220, 130)))
                        .clicked()
                    {
                        tab.connect();
                        ui.close_menu();
                    }

                    if ui.button("Serial Setup…").clicked() {
                        open_serial_setup = true;
                        ui.close_menu();
                    }

                    ui.separator();

                    ui.add_enabled_ui(!locked, |ui| {
                        ui.menu_button("Port", |ui| {
                            if ui
                                .selectable_label(tab.use_loopback, "Loopback (Local Test)")
                                .clicked()
                            {
                                tab.use_loopback = true;
                                ui.close_menu();
                            }
                            ui.separator();
                            if discovered.is_empty() {
                                ui.label(RichText::new("No serial ports detected").weak());
                            }
                            for p in &discovered {
                                let is_sel = !tab.use_loopback && tab.config.port == p.path;
                                if ui.selectable_label(is_sel, &p.label).clicked() {
                                    tab.use_loopback = false;
                                    tab.config.port = p.path.clone();
                                    ui.close_menu();
                                }
                            }
                            ui.separator();
                            if ui.button("↻ Refresh Serial Ports").clicked() {
                                refresh_clicked = true;
                            }
                        });

                        ui.menu_button(format!("Baud Rate ({})", tab.config.baud_rate), |ui| {
                            for &b in STANDARD_BAUD_RATES {
                                if ui
                                    .selectable_value(
                                        &mut tab.config.baud_rate,
                                        b,
                                        format!("{}", b),
                                    )
                                    .clicked()
                                {
                                    ui.close_menu();
                                }
                            }
                        });

                        ui.menu_button(
                            format!("Framing ({})", tab.config.framing_summary()),
                            |ui| {
                                ui.label("Data Bits");
                                ui.horizontal(|ui| {
                                    ui.selectable_value(
                                        &mut tab.config.data_bits,
                                        SerialDataBits::Five,
                                        "5",
                                    );
                                    ui.selectable_value(
                                        &mut tab.config.data_bits,
                                        SerialDataBits::Six,
                                        "6",
                                    );
                                    ui.selectable_value(
                                        &mut tab.config.data_bits,
                                        SerialDataBits::Seven,
                                        "7",
                                    );
                                    ui.selectable_value(
                                        &mut tab.config.data_bits,
                                        SerialDataBits::Eight,
                                        "8",
                                    );
                                });
                                ui.label("Parity");
                                ui.horizontal(|ui| {
                                    ui.selectable_value(
                                        &mut tab.config.parity,
                                        SerialParity::None,
                                        "None",
                                    );
                                    ui.selectable_value(
                                        &mut tab.config.parity,
                                        SerialParity::Even,
                                        "Even",
                                    );
                                    ui.selectable_value(
                                        &mut tab.config.parity,
                                        SerialParity::Odd,
                                        "Odd",
                                    );
                                });
                                ui.label("Stop Bits");
                                ui.horizontal(|ui| {
                                    ui.selectable_value(
                                        &mut tab.config.stop_bits,
                                        SerialStopBits::One,
                                        "1",
                                    );
                                    ui.selectable_value(
                                        &mut tab.config.stop_bits,
                                        SerialStopBits::Two,
                                        "2",
                                    );
                                });
                                ui.separator();
                                ui.checkbox(&mut tab.config.dtr_on_open, "Assert DTR on Open");
                                ui.checkbox(&mut tab.config.rts_on_open, "Assert RTS on Open");
                            },
                        );
                    });

                    // Flow Control is switchable both before connecting and live while connected.
                    ui.menu_button(
                        format!("Flow Control ({})", tab.config.flow_control.short_label()),
                        |ui| {
                            let prev_flow = tab.config.flow_control;
                            for mode in [
                                SerialFlowControl::None,
                                SerialFlowControl::Hardware,
                                SerialFlowControl::Software,
                            ] {
                                if ui
                                    .selectable_value(
                                        &mut tab.config.flow_control,
                                        mode,
                                        mode.display_label(),
                                    )
                                    .clicked()
                                {
                                    ui.close_menu();
                                }
                            }
                            Self::apply_flow_control_change(tab, prev_flow);
                        },
                    );

                    ui.separator();

                    if ui
                        .add_enabled(locked, egui::Button::new("Send Break (250ms)"))
                        .on_hover_text("Send 250ms RS-232 Break signal")
                        .clicked()
                    {
                        if let Some(ref sess) = tab.session {
                            sess.send_break(Duration::from_millis(250));
                        }
                        ui.close_menu();
                    }
                });

                // Terminal Menu
                ui.menu_button("Terminal", |ui| {
                    ui.checkbox(&mut tab.local_echo, "Local Echo");
                    ui.checkbox(&mut tab.terminal.state.rx_crlf, "RX: LF -> CR+LF");

                    ui.separator();

                    ui.menu_button("TX Newline (Enter)", |ui| {
                        if ui
                            .selectable_value(&mut tab.tx_newline, NewlineMode::Cr, "CR (\\r)")
                            .clicked()
                        {
                            ui.close_menu();
                        }
                        if ui
                            .selectable_value(&mut tab.tx_newline, NewlineMode::Lf, "LF (\\n)")
                            .clicked()
                        {
                            ui.close_menu();
                        }
                        if ui
                            .selectable_value(
                                &mut tab.tx_newline,
                                NewlineMode::CrLf,
                                "CR+LF (\\r\\n)",
                            )
                            .clicked()
                        {
                            ui.close_menu();
                        }
                    });

                    ui.menu_button("Backspace Key", |ui| {
                        if ui
                            .selectable_value(&mut tab.backspace, BackspaceMode::Del, "DEL (0x7F)")
                            .clicked()
                        {
                            ui.close_menu();
                        }
                        if ui
                            .selectable_value(&mut tab.backspace, BackspaceMode::Bs, "BS (0x08)")
                            .clicked()
                        {
                            ui.close_menu();
                        }
                    });

                    ui.separator();

                    if ui.button("Copy Visible Screen").clicked() {
                        let text = tab.terminal.state.grid.visible_text();
                        ctx.copy_text(text);
                        tab.status_message = Some("Copied visible screen to clipboard".into());
                        ui.close_menu();
                    }
                    if ui.button("Clear Screen & Scrollback").clicked() {
                        tab.terminal
                            .state
                            .grid
                            .clear_all(crate::terminal::cell::Cell::default());
                        tab.terminal.state.grid.clear_scrollback();
                        tab.hex.clear();
                        tab.scroll_offset = 0;
                        ui.close_menu();
                    }
                    if ui.button("Reset Terminal").clicked() {
                        tab.terminal.reset();
                        tab.scroll_offset = 0;
                        ui.close_menu();
                    }
                });

                // Transfer Menu
                ui.menu_button("Transfer", |ui| {
                    ui.add_enabled_ui(locked, |ui| {
                        if ui.button("Send ASCII File (paced)…").clicked() {
                            if let Some(path) = rfd::FileDialog::new().pick_file() {
                                if let Ok(raw) = fs::read(&path) {
                                    let fname = path
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("file")
                                        .to_string();
                                    let opts = AsciiSendOptions {
                                        newline_mode: tab.tx_newline,
                                        ..Default::default()
                                    };
                                    tab.transfer = Some(ActiveTransfer::Ascii(AsciiSender::new(
                                        fname, &raw, opts,
                                    )));
                                }
                            }
                            ui.close_menu();
                        }
                        ui.separator();
                        for (label, proto) in [
                            ("Send XMODEM (CRC-16)…", TransferProtocol::XmodemCrc),
                            ("Send XMODEM-1K…", TransferProtocol::Xmodem1k),
                            ("Send XMODEM (Checksum)…", TransferProtocol::XmodemChecksum),
                            ("Send YMODEM…", TransferProtocol::Ymodem),
                        ] {
                            if ui.button(label).clicked() {
                                if let Some(path) = rfd::FileDialog::new().pick_file() {
                                    if let Ok(raw) = fs::read(&path) {
                                        let fname = path
                                            .file_name()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or("file")
                                            .to_string();
                                        tab.transfer = Some(ActiveTransfer::XmodemSend(
                                            XmodemSender::new(fname, raw, proto),
                                        ));
                                        tab.status_message = Some(
                                            "Waiting for remote receiver ('C' or NAK)…".into(),
                                        );
                                    }
                                }
                                ui.close_menu();
                            }
                        }
                        if ui.button("Send ZMODEM…").clicked() {
                            if let Some(paths) = rfd::FileDialog::new().pick_files() {
                                if !paths.is_empty() {
                                    match ZmodemSender::from_paths(&paths) {
                                        Ok(sender) => {
                                            let start = sender.start_bytes();
                                            let count = sender.files_total();
                                            tab.hex.record(Direction::Tx, &start);
                                            if let Some(ref sess) = tab.session {
                                                sess.send(start);
                                            }
                                            tab.transfer =
                                                Some(ActiveTransfer::ZmodemSend(sender));
                                            tab.status_message = Some(format!(
                                                "ZMODEM sending {} file(s) (waiting for ZRINIT)…",
                                                count
                                            ));
                                        }
                                        Err(e) => {
                                            tab.status_message =
                                                Some(format!("ZMODEM open error: {}", e));
                                        }
                                    }
                                }
                            }
                            ui.close_menu();
                        }
                        ui.separator();
                        if ui.button("Receive XMODEM (CRC-16)…").clicked() {
                            if let Some(path) = rfd::FileDialog::new()
                                .set_file_name("received.bin")
                                .save_file()
                            {
                                let fname = path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("received.bin")
                                    .to_string();
                                let recv = XmodemReceiver::new(fname, true);
                                let start = recv.start_bytes();
                                tab.hex.record(Direction::Tx, &start);
                                tab.transfer = Some(ActiveTransfer::XmodemRecv {
                                    receiver: recv,
                                    dest_path: path,
                                });
                                if let Some(ref sess) = tab.session {
                                    sess.send(start);
                                }
                                tab.status_message =
                                    Some("Waiting for remote XMODEM sender…".into());
                            }
                            ui.close_menu();
                        }
                        if ui.button("Receive YMODEM…").clicked() {
                            if let Some(dir) = rfd::FileDialog::new()
                                .set_directory(&self.download_dir)
                                .pick_folder()
                            {
                                self.download_dir = dir.clone();
                                let recv = YmodemReceiver::new();
                                let start = recv.start_bytes();
                                tab.hex.record(Direction::Tx, &start);
                                tab.transfer = Some(ActiveTransfer::YmodemRecv {
                                    receiver: recv,
                                    dest_dir: dir.clone(),
                                    saved_files: Vec::new(),
                                });
                                if let Some(ref sess) = tab.session {
                                    sess.send(start);
                                }
                                tab.status_message = Some(format!(
                                    "Waiting for remote YMODEM sender -> {}…",
                                    dir.display()
                                ));
                            }
                            ui.close_menu();
                        }
                        if ui.button("Receive ZMODEM…").clicked() {
                            if let Some(dir) = rfd::FileDialog::new()
                                .set_directory(&self.download_dir)
                                .pick_folder()
                            {
                                self.download_dir = dir.clone();
                                tab.zmodem_detector.reset();
                                tab.zmodem_noticed = false;
                                let recv = ZmodemReceiver::to_directory(dir.clone());
                                let start = recv.start_bytes();
                                tab.hex.record(Direction::Tx, &start);
                                tab.transfer = Some(ActiveTransfer::ZmodemRecv {
                                    receiver: recv,
                                    dest_dir: dir.clone(),
                                    saved_files: Vec::new(),
                                });
                                if let Some(ref sess) = tab.session {
                                    sess.send(start);
                                }
                                tab.status_message = Some(format!(
                                    "Waiting for remote ZMODEM sender -> {}…",
                                    dir.display()
                                ));
                            }
                            ui.close_menu();
                        }
                    });
                    ui.separator();
                    ui.checkbox(&mut self.zmodem_auto_receive, "Auto-Receive ZMODEM")
                        .on_hover_text(
                            "Automatically start ZMODEM receive when remote sends ZRQINIT (**\\x18B00)",
                        );
                    if ui
                        .button("Download Folder…")
                        .on_hover_text(format!("Current: {}", self.download_dir.display()))
                        .clicked()
                    {
                        if let Some(dir) = rfd::FileDialog::new()
                            .set_directory(&self.download_dir)
                            .pick_folder()
                        {
                            self.download_dir = dir.clone();
                            tab.status_message =
                                Some(format!("Download folder: {}", dir.display()));
                        }
                        ui.close_menu();
                    }
                    if !locked {
                        ui.separator();
                        ui.label(RichText::new("Connect to a port to transfer files").weak());
                    }
                });

                // View Menu
                ui.menu_button("View", |ui| {
                    let cur_cols = tab.terminal.state.grid.cols;
                    let cur_rows = tab.terminal.state.grid.rows;

                    ui.menu_button(format!("Window Size ({}×{})", cur_cols, cur_rows), |ui| {
                        for &(label, cols, rows) in VT_LAYOUT_PRESETS {
                            let selected = cur_cols == cols && cur_rows == rows;
                            if ui.selectable_label(selected, label).clicked() {
                                requested_layout = Some((cols, rows));
                                ui.close_menu();
                            }
                        }
                        ui.separator();
                        if ui.button("Fit Window to Current Grid").clicked() {
                            requested_layout = Some((cur_cols, cur_rows));
                            ui.close_menu();
                        }
                    });

                    ui.menu_button(format!("Font ({})", tab.font_display_name()), |ui| {
                        if ui.button("Choose Font / Search…").clicked() {
                            open_font_picker = true;
                            ui.close_menu();
                        }
                        if ui.button("Browse Font File…").clicked() {
                            browse_font_clicked = true;
                            ui.close_menu();
                        }
                        if ui.button("↻ Rescan Monospace Fonts").clicked() {
                            refresh_fonts_clicked = true;
                        }
                        ui.separator();
                        if ui
                            .selectable_label(tab.font.is_none(), BUILTIN_FONT_LABEL)
                            .clicked()
                        {
                            tab.font = None;
                            tab.status_message =
                                Some(format!("Terminal font: {}", BUILTIN_FONT_LABEL));
                            font_changed = true;
                            ui.close_menu();
                        }
                        if available_fonts.is_empty() {
                            ui.label(RichText::new("No system monospace fonts found").weak());
                        } else {
                            ui.separator();
                            egui::ScrollArea::vertical()
                                .id_salt("view_font_menu_scroll")
                                .max_height(260.0)
                                .show(ui, |ui| {
                                    for font in &available_fonts {
                                        let is_sel = tab.font.as_ref().is_some_and(|cur| {
                                            cur.path == font.path
                                                && cur.face_index == font.face_index
                                        });
                                        if ui.selectable_label(is_sel, &font.name).clicked() {
                                            tab.font = Some(font.clone());
                                            tab.status_message =
                                                Some(format!("Terminal font: {}", font.name));
                                            font_changed = true;
                                            ui.close_menu();
                                        }
                                    }
                                });
                        }
                    });

                    ui.menu_button(format!("Font Size ({:.0} pt)", tab.font_size), |ui| {
                        if ui.button("Increase (+1 pt)").clicked() {
                            tab.font_size = (tab.font_size + 1.0).min(28.0);
                            preserve_grid_after_change = true;
                        }
                        if ui.button("Decrease (-1 pt)").clicked() {
                            tab.font_size = (tab.font_size - 1.0).max(9.0);
                            preserve_grid_after_change = true;
                        }
                        if ui
                            .button(format!("Reset ({:.0} pt)", DEFAULT_FONT_SIZE))
                            .clicked()
                        {
                            tab.font_size = DEFAULT_FONT_SIZE;
                            preserve_grid_after_change = true;
                            ui.close_menu();
                        }
                        ui.separator();
                        for &sz in FONT_SIZE_PRESETS {
                            if ui
                                .selectable_label(
                                    (tab.font_size - sz).abs() < 0.1,
                                    format!("{:.0} pt", sz),
                                )
                                .clicked()
                            {
                                tab.font_size = sz;
                                preserve_grid_after_change = true;
                                ui.close_menu();
                            }
                        }
                    });

                    ui.separator();

                    if ui
                        .checkbox(&mut tab.show_hex, "Hex / Raw Byte Inspector")
                        .changed()
                    {
                        preserve_grid_after_change = true;
                    }

                    let mut show_tabs_flag = always_show_tabs;
                    if ui
                        .checkbox(&mut show_tabs_flag, "Always Show Tab Bar")
                        .changed()
                    {
                        toggle_always_show_tabs = true;
                    }
                });

                // Help Menu
                ui.menu_button("Help", |ui| {
                    if ui.button("About T2000…").clicked() {
                        open_about = true;
                        ui.close_menu();
                    }
                });

                // Compact right-aligned connection toggle & logging indicator
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if locked {
                        if ui
                            .small_button(
                                RichText::new("● Disconnect")
                                    .color(Color32::from_rgb(245, 115, 115)),
                            )
                            .clicked()
                        {
                            tab.disconnect();
                        }
                    } else if ui
                        .small_button(
                            RichText::new("○ Connect").color(Color32::from_rgb(100, 220, 130)),
                        )
                        .clicked()
                    {
                        tab.connect();
                    }

                    if tab.logger.is_some()
                        && ui
                            .small_button(
                                RichText::new("● LOG").color(Color32::from_rgb(245, 95, 95)),
                            )
                            .on_hover_text("Click to stop session logging")
                            .clicked()
                    {
                        tab.logger = None;
                        tab.status_message = Some("Stopped session log".to_string());
                    }
                });
            });
        });

        // Apply deferred menu actions
        if quit_clicked {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if refresh_clicked {
            self.refresh_ports();
        }
        if refresh_fonts_clicked {
            self.refresh_fonts();
        }
        if browse_font_clicked {
            self.browse_font_file();
        }
        if open_font_picker {
            self.font_picker_open = true;
        }
        if open_about {
            self.about_open = true;
        }
        if add_tab_clicked {
            self.add_tab();
        }
        if close_active_tab_clicked {
            self.close_tab(self.active_tab);
        }
        if toggle_always_show_tabs {
            let had_tab_bar = self.tabs.len() > 1 || self.always_show_tab_bar;
            self.always_show_tab_bar = !self.always_show_tab_bar;
            let has_tab_bar = self.tabs.len() > 1 || self.always_show_tab_bar;
            if had_tab_bar != has_tab_bar {
                self.preserve_active_grid();
            }
        }
        if let Some((cols, rows)) = requested_layout {
            self.request_grid_size(cols, rows, None, 0);
        } else if font_changed {
            self.preserve_active_grid_delayed(1);
        } else if preserve_grid_after_change {
            self.preserve_active_grid();
        }
        if let Some(prof) = load_profile {
            let available = self.available_fonts.clone();
            let prev_font = self.tabs[self.active_tab].font.as_ref().map(SystemFont::key);
            let layout = self.tabs[self.active_tab].apply_profile(&prof, &available);
            let next_font = self.tabs[self.active_tab].font.as_ref().map(SystemFont::key);
            self.hex_panel_gen = self.hex_panel_gen.wrapping_add(1);
            let delay = if prev_font != next_font { 1 } else { 0 };
            self.request_grid_size(layout.cols, layout.rows, layout.window_pos, delay);
        }
        if let Some(name) = delete_profile {
            self.profiles.remove_by_name(&name);
            let _ = self.profiles.save_default();
        }
        if open_save_profile {
            self.save_profile_name = self.tabs[self.active_tab].tab_title();
            self.save_profile_open = true;
        }
        if open_serial_setup {
            self.refresh_ports();
            self.serial_setup_open = true;
        }

        // --- Optional Slim Tab Strip (shown when multiple tabs exist or explicitly enabled) ---
        if self.tabs.len() > 1 || self.always_show_tab_bar {
            egui::TopBottomPanel::top("t2000_tabs").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let mut to_close: Option<usize> = None;
                    for i in 0..self.tabs.len() {
                        let selected = i == self.active_tab;
                        let connected = self.tabs[i].is_connected();
                        let dot = if connected { "● " } else { "○ " };
                        let dot_color = if connected {
                            Color32::from_rgb(92, 208, 120)
                        } else {
                            Color32::GRAY
                        };
                        let title = self.tabs[i].tab_title();

                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            ui.label(RichText::new(dot).color(dot_color).size(11.0));
                            if ui.selectable_label(selected, title).clicked() {
                                self.active_tab = i;
                            }
                            if self.tabs.len() > 1 && ui.small_button("×").clicked() {
                                to_close = Some(i);
                            }
                        });
                        ui.separator();
                    }
                    if let Some(idx) = to_close {
                        self.close_tab(idx);
                    }
                    if ui
                        .small_button("+")
                        .on_hover_text("Open a new terminal tab")
                        .clicked()
                    {
                        self.add_tab();
                    }
                });
            });
        }

        // --- Bottom Status Bar (Modem Lines, RX/TX counters, Grid/Framing, Transfer progress) ---
        let mut status_open_serial_setup = false;
        egui::TopBottomPanel::bottom("t2000_status").show(ctx, |ui| {
            let tab = &mut self.tabs[self.active_tab];
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;

                // Interactive DTR / RTS controls
                let dtr_color = if tab.signals.dtr {
                    Color32::from_rgb(90, 210, 120)
                } else {
                    Color32::DARK_GRAY
                };
                if ui
                    .add_enabled(
                        tab.is_connected(),
                        egui::Button::new(
                            RichText::new("DTR").monospace().size(11.0).color(dtr_color),
                        )
                        .small(),
                    )
                    .on_hover_text("Toggle DTR (Data Terminal Ready)")
                    .clicked()
                {
                    let next = !tab.signals.dtr;
                    tab.signals.dtr = next;
                    if let Some(ref sess) = tab.session {
                        sess.set_dtr(next);
                    }
                }

                let rts_color = if tab.signals.rts {
                    Color32::from_rgb(90, 210, 120)
                } else {
                    Color32::DARK_GRAY
                };
                if ui
                    .add_enabled(
                        tab.is_connected(),
                        egui::Button::new(
                            RichText::new("RTS").monospace().size(11.0).color(rts_color),
                        )
                        .small(),
                    )
                    .on_hover_text("Toggle RTS (Request To Send)")
                    .clicked()
                {
                    let next = !tab.signals.rts;
                    tab.signals.rts = next;
                    if let Some(ref sess) = tab.session {
                        sess.set_rts(next);
                    }
                }

                // Read-only modem input indicators
                for (name, on) in [
                    ("CTS", tab.signals.cts),
                    ("DSR", tab.signals.dsr),
                    ("DCD", tab.signals.dcd),
                    ("RI", tab.signals.ri),
                ] {
                    let color = if on {
                        Color32::from_rgb(90, 200, 245)
                    } else {
                        Color32::from_gray(95)
                    };
                    ui.label(RichText::new(name).monospace().size(11.0).color(color));
                }

                ui.separator();

                let (rx, tx) = match tab.session {
                    Some(ref s) => (s.rx_bytes(), s.tx_bytes()),
                    None => (0, 0),
                };
                ui.label(
                    RichText::new(format!("RX:{} TX:{}", rx, tx))
                        .monospace()
                        .size(11.0),
                );

                ui.separator();

                let summary = format!(
                    "{} · {} · {}×{}",
                    tab.config.framing_summary(),
                    tab.config.flow_control.short_label(),
                    tab.terminal.state.grid.cols,
                    tab.terminal.state.grid.rows
                );
                if ui
                    .add(
                        egui::Button::new(RichText::new(summary).monospace().size(11.0))
                            .frame(false),
                    )
                    .on_hover_text("Click to open Serial Setup")
                    .clicked()
                {
                    status_open_serial_setup = true;
                }

                if tab.scroll_offset > 0
                    && ui
                        .small_button(format!("↑{}", tab.scroll_offset))
                        .on_hover_text("Jump to bottom")
                        .clicked()
                {
                    tab.scroll_offset = 0;
                }

                // Active transfer progress bar
                let mut cancel_xfer = false;
                if let Some(ref xfer) = tab.transfer {
                    let p = xfer.progress();
                    ui.separator();
                    ui.label(
                        RichText::new(format!("{:?}: {}", p.protocol, p.filename)).size(11.0),
                    );
                    ui.add(
                        egui::ProgressBar::new(p.fraction())
                            .desired_width(90.0)
                            .show_percentage(),
                    );
                    if xfer.is_active() && ui.small_button("Cancel").clicked() {
                        cancel_xfer = true;
                    } else if !xfer.is_active() {
                        ui.label(RichText::new(format!("{:?}", p.status)).size(11.0));
                        if ui.small_button("×").clicked() {
                            cancel_xfer = true;
                        }
                    }
                }
                if cancel_xfer {
                    if let Some(ref mut xfer) = tab.transfer {
                        if xfer.is_active() {
                            let can = xfer.cancel();
                            if !can.is_empty() {
                                tab.hex.record(Direction::Tx, &can);
                                if let Some(ref sess) = tab.session {
                                    sess.send(can);
                                }
                            }
                            tab.status_message = Some("Transfer cancelled".into());
                        }
                    }
                    tab.transfer = None;
                }

                if let Some(ref msg) = tab.status_message {
                    ui.separator();
                    ui.add(
                        egui::Label::new(RichText::new(msg).weak().size(11.0)).truncate(),
                    );
                }
            });
        });

        if status_open_serial_setup {
            self.refresh_ports();
            self.serial_setup_open = true;
        }

        // --- Optional Bottom Hex / Raw Byte Inspector ---
        if self.tabs[self.active_tab].show_hex {
            let panel_id = format!("t2000_hex_{}", self.hex_panel_gen);
            let default_h = self.tabs[self.active_tab].hex_height;
            let resp = egui::TopBottomPanel::bottom(panel_id)
                .resizable(true)
                .default_height(default_h)
                .height_range(80.0..=600.0)
                .show(ctx, |ui| {
                    let tab = &mut self.tabs[self.active_tab];
                    ui.horizontal(|ui| {
                        ui.strong("Hex / Raw Byte Inspector");
                        if ui.small_button("Clear Hex").clicked() {
                            tab.hex.clear();
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for chunk in tab.hex.chunks() {
                                let line = HexInspector::format_chunk(chunk);
                                let color = match chunk.direction {
                                    Direction::Rx => Color32::from_rgb(130, 220, 150),
                                    Direction::Tx => Color32::from_rgb(240, 190, 110),
                                };
                                ui.label(RichText::new(line).monospace().size(12.0).color(color));
                            }
                        });
                });
            self.tabs[self.active_tab].hex_height = resp.response.rect.height();
        }

        // --- Serial Setup Modal ---
        if self.serial_setup_open {
            let mut open = self.serial_setup_open;
            let mut close_modal = false;
            let mut refresh_in_modal = false;
            let discovered = self.discovered_ports.clone();
            let tab = &mut self.tabs[self.active_tab];
            let locked = tab.is_connected();

            egui::Window::new("Serial Port Setup")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    egui::Grid::new("t2000_serial_setup_grid")
                        .num_columns(2)
                        .spacing([12.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("Port:");
                            ui.add_enabled_ui(!locked, |ui| {
                                ui.horizontal(|ui| {
                                    let selected_text = if tab.use_loopback {
                                        "Loopback (Local Test)".to_string()
                                    } else if tab.config.port.is_empty() {
                                        "(Select Port)".to_string()
                                    } else if let Some(found) =
                                        discovered.iter().find(|p| p.path == tab.config.port)
                                    {
                                        found.label.clone()
                                    } else {
                                        tab.config.port.clone()
                                    };

                                    egui::ComboBox::from_id_salt("modal_port_select")
                                        .selected_text(selected_text)
                                        .width(260.0)
                                        .show_ui(ui, |ui| {
                                            if ui
                                                .selectable_label(
                                                    tab.use_loopback,
                                                    "Loopback (Local Test)",
                                                )
                                                .clicked()
                                            {
                                                tab.use_loopback = true;
                                            }
                                            ui.separator();
                                            if discovered.is_empty() {
                                                ui.label(
                                                    RichText::new("No serial ports detected")
                                                        .weak(),
                                                );
                                            }
                                            for p in &discovered {
                                                let is_sel =
                                                    !tab.use_loopback && tab.config.port == p.path;
                                                if ui.selectable_label(is_sel, &p.label).clicked() {
                                                    tab.use_loopback = false;
                                                    tab.config.port = p.path.clone();
                                                }
                                            }
                                        });

                                    if ui
                                        .button("↻")
                                        .on_hover_text("Refresh serial ports")
                                        .clicked()
                                    {
                                        refresh_in_modal = true;
                                    }
                                });
                            });
                            ui.end_row();

                            ui.label("Baud Rate:");
                            ui.add_enabled_ui(!locked, |ui| {
                                egui::ComboBox::from_id_salt("modal_baud_select")
                                    .selected_text(format!("{}", tab.config.baud_rate))
                                    .width(120.0)
                                    .show_ui(ui, |ui| {
                                        for &b in STANDARD_BAUD_RATES {
                                            ui.selectable_value(
                                                &mut tab.config.baud_rate,
                                                b,
                                                format!("{}", b),
                                            );
                                        }
                                    });
                            });
                            ui.end_row();

                            ui.label("Data Bits:");
                            ui.add_enabled_ui(!locked, |ui| {
                                ui.horizontal(|ui| {
                                    ui.selectable_value(
                                        &mut tab.config.data_bits,
                                        SerialDataBits::Five,
                                        "5",
                                    );
                                    ui.selectable_value(
                                        &mut tab.config.data_bits,
                                        SerialDataBits::Six,
                                        "6",
                                    );
                                    ui.selectable_value(
                                        &mut tab.config.data_bits,
                                        SerialDataBits::Seven,
                                        "7",
                                    );
                                    ui.selectable_value(
                                        &mut tab.config.data_bits,
                                        SerialDataBits::Eight,
                                        "8",
                                    );
                                });
                            });
                            ui.end_row();

                            ui.label("Parity:");
                            ui.add_enabled_ui(!locked, |ui| {
                                ui.horizontal(|ui| {
                                    ui.selectable_value(
                                        &mut tab.config.parity,
                                        SerialParity::None,
                                        "None",
                                    );
                                    ui.selectable_value(
                                        &mut tab.config.parity,
                                        SerialParity::Even,
                                        "Even",
                                    );
                                    ui.selectable_value(
                                        &mut tab.config.parity,
                                        SerialParity::Odd,
                                        "Odd",
                                    );
                                });
                            });
                            ui.end_row();

                            ui.label("Stop Bits:");
                            ui.add_enabled_ui(!locked, |ui| {
                                ui.horizontal(|ui| {
                                    ui.selectable_value(
                                        &mut tab.config.stop_bits,
                                        SerialStopBits::One,
                                        "1",
                                    );
                                    ui.selectable_value(
                                        &mut tab.config.stop_bits,
                                        SerialStopBits::Two,
                                        "2",
                                    );
                                });
                            });
                            ui.end_row();

                            ui.label("Flow Control:");
                            let prev_flow = tab.config.flow_control;
                            egui::ComboBox::from_id_salt("modal_flow_select")
                                .selected_text(tab.config.flow_control.display_label())
                                .width(180.0)
                                .show_ui(ui, |ui| {
                                    for mode in [
                                        SerialFlowControl::None,
                                        SerialFlowControl::Hardware,
                                        SerialFlowControl::Software,
                                    ] {
                                        ui.selectable_value(
                                            &mut tab.config.flow_control,
                                            mode,
                                            mode.display_label(),
                                        );
                                    }
                                });
                            Self::apply_flow_control_change(tab, prev_flow);
                            ui.end_row();

                            ui.label("Modem Lines:");
                            ui.add_enabled_ui(!locked, |ui| {
                                ui.horizontal(|ui| {
                                    ui.checkbox(&mut tab.config.dtr_on_open, "DTR on Open");
                                    ui.checkbox(&mut tab.config.rts_on_open, "RTS on Open");
                                });
                            });
                            ui.end_row();
                        });

                    if locked {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Disconnect to change port, baud rate, or framing (flow control updates live).",
                            )
                            .weak()
                            .size(11.0),
                        );
                    }

                    ui.separator();
                    ui.horizontal(|ui| {
                        if tab.is_connected() {
                            if ui
                                .button(
                                    RichText::new("Disconnect")
                                        .color(Color32::from_rgb(245, 115, 115)),
                                )
                                .clicked()
                            {
                                tab.disconnect();
                            }
                        } else if ui
                            .button(
                                RichText::new("Connect").color(Color32::from_rgb(100, 220, 130)),
                            )
                            .clicked()
                        {
                            tab.connect();
                            if tab.is_connected() {
                                close_modal = true;
                            }
                        }
                        if ui.button("Close").clicked() {
                            close_modal = true;
                        }
                    });
                });

            self.serial_setup_open = open && !close_modal;
            if refresh_in_modal {
                self.refresh_ports();
            }
        }

        // --- Save Profile Modal ---
        if self.save_profile_open {
            let current_pos = ctx
                .input(|i| i.viewport().outer_rect)
                .map(|r| [r.min.x, r.min.y]);
            let mut open = self.save_profile_open;
            let mut close_modal = false;

            egui::Window::new("Save Serial Profile")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    let mut submit = false;
                    ui.horizontal(|ui| {
                        ui.label("Profile Name:");
                        let resp = ui.text_edit_singleline(&mut self.save_profile_name);
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                            submit = true;
                        }
                    });

                    ui.checkbox(
                        &mut self.save_profile_include_pos,
                        "Include current window position",
                    );

                    {
                        let tab = &self.tabs[self.active_tab];
                        let grid = &tab.terminal.state.grid;
                        let hex_summary = if tab.show_hex {
                            format!("Hex On ({:.0} px)", tab.hex_height)
                        } else {
                            "Hex Off".to_string()
                        };
                        let pos_summary = if self.save_profile_include_pos {
                            match current_pos {
                                Some([x, y]) => format!(" · Pos ({:.0}, {:.0})", x, y),
                                None => String::new(),
                            }
                        } else {
                            String::new()
                        };
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!(
                                "Serial: {} · {}",
                                tab.config.framing_summary(),
                                tab.config.flow_control.short_label()
                            ))
                            .weak()
                            .size(11.5),
                        );
                        ui.label(
                            RichText::new(format!(
                                "Layout: {}×{} · {} @ {:.0} pt · {}{}",
                                grid.cols,
                                grid.rows,
                                tab.font_display_name(),
                                tab.font_size,
                                hex_summary,
                                pos_summary
                            ))
                            .weak()
                            .size(11.5),
                        );
                    }

                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("Save").clicked() {
                            submit = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close_modal = true;
                        }
                    });

                    if submit {
                        let name = self.save_profile_name.trim().to_string();
                        if !name.is_empty() {
                            let saved_pos = if self.save_profile_include_pos {
                                current_pos
                            } else {
                                None
                            };
                            let prof =
                                self.tabs[self.active_tab].to_profile(name.clone(), saved_pos);
                            let cols = prof.window_layout.cols;
                            let rows = prof.window_layout.rows;
                            self.profiles.upsert(prof);
                            let _ = self.profiles.save_default();
                            self.tabs[self.active_tab].status_message =
                                Some(format!("Saved profile '{}' ({}×{})", name, cols, rows));
                            close_modal = true;
                        }
                    }
                });

            self.save_profile_open = open && !close_modal;
        }

        // --- Terminal Font Picker Modal ---
        if self.font_picker_open {
            let mut open = self.font_picker_open;
            let mut close_modal = false;
            let mut rescan_fonts = false;
            let mut browse_font = false;
            let mut picked_new_font = false;
            let available_fonts = self.available_fonts.clone();

            egui::Window::new("Terminal Font (Monospace Only)")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(430.0)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Filter:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.font_search)
                                .hint_text("e.g. Nerd, JetBrains, Menlo, Hack…")
                                .desired_width(240.0),
                        );
                        if !self.font_search.is_empty() && ui.small_button("×").clicked() {
                            self.font_search.clear();
                        }
                    });

                    let query = self.font_search.trim().to_ascii_lowercase();
                    let filtered: Vec<&SystemFont> = available_fonts
                        .iter()
                        .filter(|f| query.is_empty() || f.name.to_ascii_lowercase().contains(&query))
                        .collect();

                    ui.label(
                        RichText::new(format!(
                            "{} monospace fonts detected (proportional fonts filtered out)",
                            available_fonts.len()
                        ))
                        .weak()
                        .size(11.0),
                    );
                    ui.separator();

                    {
                        let tab = &mut self.tabs[self.active_tab];
                        egui::ScrollArea::vertical()
                            .id_salt("font_picker_list")
                            .max_height(210.0)
                            .show(ui, |ui| {
                                if query.is_empty()
                                    || BUILTIN_FONT_LABEL.to_ascii_lowercase().contains(&query)
                                {
                                    if ui
                                        .selectable_label(tab.font.is_none(), BUILTIN_FONT_LABEL)
                                        .clicked()
                                    {
                                        tab.font = None;
                                        tab.status_message = Some(format!(
                                            "Terminal font: {}",
                                            BUILTIN_FONT_LABEL
                                        ));
                                        picked_new_font = true;
                                    }
                                }
                                for font in filtered {
                                    let is_sel = tab.font.as_ref().is_some_and(|cur| {
                                        cur.path == font.path && cur.face_index == font.face_index
                                    });
                                    if ui.selectable_label(is_sel, &font.name).clicked() {
                                        tab.font = Some(font.clone());
                                        tab.status_message =
                                            Some(format!("Terminal font: {}", font.name));
                                        picked_new_font = true;
                                    }
                                }
                            });

                        ui.separator();
                        ui.label(
                            RichText::new(format!(
                                "Preview ({} @ {:.0} pt):",
                                tab.font_display_name(),
                                tab.font_size
                            ))
                            .weak()
                            .size(11.0),
                        );
                        let preview_font = terminal_font_id(tab.font_size);
                        egui::Frame::NONE
                            .fill(Color32::from_rgb(DEFAULT_BG.0, DEFAULT_BG.1, DEFAULT_BG.2))
                            .inner_margin(egui::Margin::same(6))
                            .show(ui, |ui| {
                                let preview_color =
                                    Color32::from_rgb(DEFAULT_FG.0, DEFAULT_FG.1, DEFAULT_FG.2);
                                ui.label(
                                    RichText::new("0123456789  AaBbCc  Iil1  O0  mMWw")
                                        .font(preview_font.clone())
                                        .color(preview_color),
                                );
                                ui.label(
                                    RichText::new("┌──────────┐  VT220 80×25  └──────────┘")
                                        .font(preview_font.clone())
                                        .color(preview_color),
                                );
                                ui.label(
                                    RichText::new("Nerd: \u{e0b0} \u{e0a0} \u{f015} \u{f120} \u{f489} \u{f2db}")
                                        .font(preview_font)
                                        .color(Color32::from_rgb(130, 210, 255)),
                                );
                            });
                    }

                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("Browse Font File…").clicked() {
                            browse_font = true;
                        }
                        if ui.button("↻ Rescan").clicked() {
                            rescan_fonts = true;
                        }
                        if ui.button("Close").clicked() {
                            close_modal = true;
                        }
                    });
                });

            self.font_picker_open = open && !close_modal;
            if rescan_fonts {
                self.refresh_fonts();
            }
            if browse_font {
                self.browse_font_file();
            } else if picked_new_font {
                self.preserve_active_grid_delayed(1);
            }
        }

        // --- About T2000 Modal ---
        if self.about_open {
            if self.about_icon_tex.is_none() {
                if let Ok(icon) = eframe::icon_data::from_png_bytes(APP_ICON_PNG) {
                    let color_img = egui::ColorImage::from_rgba_unmultiplied(
                        [icon.width as usize, icon.height as usize],
                        &icon.rgba,
                    );
                    self.about_icon_tex = Some(ctx.load_texture(
                        "t2000_about_icon",
                        color_img,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }

            let mut open = self.about_open;
            let mut close_modal = false;
            let version = env!("CARGO_PKG_VERSION");
            let repo = env!("CARGO_PKG_REPOSITORY");
            let build_info = format!(
                "T2000 v{} ({}/{})",
                version,
                std::env::consts::OS,
                std::env::consts::ARCH
            );

            egui::Window::new("About T2000")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                .default_width(420.0)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(ref tex) = self.about_icon_tex {
                            ui.add(
                                egui::Image::new(tex)
                                    .fit_to_exact_size(Vec2::splat(64.0)),
                            );
                            ui.add_space(6.0);
                        }
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("T2000")
                                        .strong()
                                        .size(22.0)
                                        .color(Color32::from_rgb(120, 210, 255)),
                                );
                                ui.label(
                                    RichText::new(format!("v{}", version))
                                        .monospace()
                                        .size(13.0)
                                        .color(Color32::from_rgb(245, 200, 105)),
                                );
                            });
                            ui.label("VT100 / VT220 / XTerm Serial Terminal Emulator");
                            ui.label(
                                RichText::new(
                                    "Alpha release for community testing — feedback welcome!",
                                )
                                .weak()
                                .size(11.5),
                            );
                        });
                    });

                    ui.separator();

                    egui::Grid::new("t2000_about_credits_grid")
                        .num_columns(2)
                        .spacing([14.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(RichText::new("High-Level Design:").strong());
                            ui.label("Randall Crook");
                            ui.end_row();

                            ui.label(RichText::new("Author:").strong());
                            ui.label("Antigravity");
                            ui.end_row();

                            ui.label(RichText::new("License:").strong());
                            ui.label("GNU GPL v3.0 or later (GPL-3.0-or-later)");
                            ui.end_row();

                            ui.label(RichText::new("Platform:").strong());
                            ui.label(
                                RichText::new(format!(
                                    "{} / {}",
                                    std::env::consts::OS,
                                    std::env::consts::ARCH
                                ))
                                .monospace(),
                            );
                            ui.end_row();

                            if !repo.is_empty() {
                                ui.label(RichText::new("Repository:").strong());
                                ui.hyperlink_to(repo, repo);
                                ui.end_row();
                            }
                        });

                    ui.separator();
                    ui.label(
                        RichText::new(
                            "Features: VT100/VT220/XTerm • Native & Driverless USB-Serial \
                             (PL2303, CP210x, FTDI) • ASCII / XMODEM / YMODEM / ZMODEM",
                        )
                        .weak()
                        .size(11.0),
                    );
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        if ui.button("Copy Build Info").clicked() {
                            ctx.copy_text(build_info.clone());
                            self.tabs[self.active_tab].status_message =
                                Some(format!("Copied: {}", build_info));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Close").clicked() {
                                close_modal = true;
                            }
                        });
                    });
                });

            self.about_open = open && !close_modal;
        }

        // Ensure the active tab's chosen terminal font is installed in egui before rendering.
        self.sync_active_font(ctx);

        // --- Central Terminal Viewport ---
        let blink_on = (self.last_blink.elapsed().as_millis() / 530) % 2 == 0;
        let modal_open = self.save_profile_open
            || self.serial_setup_open
            || self.font_picker_open
            || self.about_open;
        let popup_open = ctx.memory(|m| m.any_popup_open());
        let pending_resize = self.pending_resize;
        let mut next_pending_resize = pending_resize;
        let tab = &mut self.tabs[self.active_tab];

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::from_rgb(
                DEFAULT_BG.0,
                DEFAULT_BG.1,
                DEFAULT_BG.2,
            )))
            .show(ctx, |ui| {
                let font_id = terminal_font_id(tab.font_size);
                let cell_w = ui.fonts(|f| f.glyph_width(&font_id, 'W')).max(6.0);
                let cell_h = ui.fonts(|f| f.row_height(&font_id)).max(10.0);

                let avail = ui.available_size();
                let screen = ctx.screen_rect();
                let chrome_w = (screen.width() - avail.x).max(0.0);
                let chrome_h = (screen.height() - avail.y).max(0.0);

                let computed_cols = ((avail.x - TERMINAL_PADDING.x * 2.0) / cell_w)
                    .floor()
                    .max(20.0) as usize;
                let computed_rows = ((avail.y - TERMINAL_PADDING.y * 2.0) / cell_h)
                    .floor()
                    .max(5.0) as usize;

                if let Some(mut pending) = pending_resize {
                    if pending.delay_frames > 0 {
                        pending.delay_frames -= 1;
                        next_pending_resize = Some(pending);
                        tab.terminal.resize(pending.cols, pending.rows);
                    } else {
                        let target_term_w =
                            (pending.cols as f32 * cell_w + TERMINAL_PADDING.x * 2.0).ceil() + 1.0;
                        let target_term_h =
                            (pending.rows as f32 * cell_h + TERMINAL_PADDING.y * 2.0).ceil() + 1.0;
                        let target_w = target_term_w + chrome_w;
                        let target_h = target_term_h + chrome_h;

                        if let Some([x, y]) = pending.pos {
                            if !pending.pos_applied {
                                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(
                                    Pos2::new(x, y),
                                ));
                                pending.pos_applied = true;
                            }
                        }

                        let size_matches = computed_cols == pending.cols
                            && computed_rows == pending.rows
                            && (screen.width() - target_w).abs() <= 2.0
                            && (screen.height() - target_h).abs() <= 2.0;

                        if size_matches || pending.attempts_left == 0 {
                            next_pending_resize = None;
                            tab.terminal.resize(computed_cols, computed_rows);
                        } else {
                            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(
                                target_w, target_h,
                            )));
                            pending.attempts_left -= 1;
                            next_pending_resize = Some(pending);
                            tab.terminal.resize(pending.cols, pending.rows);
                        }
                    }
                } else {
                    tab.terminal.resize(computed_cols, computed_rows);
                }

                let (rect, response) =
                    ui.allocate_exact_size(avail, egui::Sense::click_and_drag());

                // Mouse wheel scrollback
                if response.hovered() {
                    let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
                    if scroll_y.abs() > 1.0 {
                        let delta_lines = (scroll_y / cell_h).round() as isize;
                        let max_sb = tab.terminal.state.grid.scrollback.len();
                        let next = (tab.scroll_offset as isize + delta_lines)
                            .clamp(0, max_sb as isize) as usize;
                        tab.scroll_offset = next;
                    }
                }

                // Keyboard & clipboard handling (when no modal or menu popup owns focus)
                if !modal_open && !popup_open && !ctx.wants_keyboard_input() {
                    let opts = tab
                        .terminal
                        .state
                        .input_options(tab.tx_newline, tab.backspace);
                    let events = ui.input(|i| i.events.clone());
                    for ev in events {
                        match ev {
                            egui::Event::Copy => {
                                let text = tab.terminal.state.grid.visible_text();
                                ctx.copy_text(text);
                                tab.status_message =
                                    Some("Copied visible screen to clipboard".into());
                            }
                            egui::Event::Paste(text) => {
                                let bytes = encode_paste(&text, opts);
                                tab.send_bytes(bytes);
                            }
                            egui::Event::Text(text) => {
                                let bytes = encode_paste(&text, opts);
                                tab.send_bytes(bytes);
                            }
                            egui::Event::Key {
                                key,
                                pressed: true,
                                modifiers,
                                ..
                            } => {
                                // Ignore macOS Cmd shortcuts (handled by Copy/Paste/system)
                                if modifiers.mac_cmd {
                                    continue;
                                }
                                let km = KeyModifiers {
                                    shift: modifiers.shift,
                                    alt: modifiers.alt,
                                    ctrl: modifiers.ctrl,
                                };
                                if let Some(tkey) = map_egui_key(key, km) {
                                    let bytes = encode_key(tkey, km, opts);
                                    tab.send_bytes(bytes);
                                }
                            }
                            _ => {}
                        }
                    }
                }

                // GPU Paint Terminal Cells
                let painter = ui.painter_at(rect);
                let origin = rect.min + TERMINAL_PADDING;
                let grid = &tab.terminal.state.grid;

                for r in 0..grid.rows {
                    let Some(row) = grid.visible_row(r, tab.scroll_offset) else {
                        continue;
                    };
                    let y = origin.y + r as f32 * cell_h;

                    for (c, cell) in row.iter().enumerate() {
                        let x = origin.x + c as f32 * cell_w;
                        let mut fg_rgb = cell.fg.to_rgb(DEFAULT_FG, DEFAULT_BG);
                        let mut bg_rgb = cell.bg.to_rgb(DEFAULT_FG, DEFAULT_BG);

                        if cell.attrs.contains(CellAttrs::INVERSE) {
                            std::mem::swap(&mut fg_rgb, &mut bg_rgb);
                        }
                        if cell.attrs.contains(CellAttrs::DIM) {
                            fg_rgb = (
                                (fg_rgb.0 as u16 * 2 / 3) as u8,
                                (fg_rgb.1 as u16 * 2 / 3) as u8,
                                (fg_rgb.2 as u16 * 2 / 3) as u8,
                            );
                        } else if cell.attrs.contains(CellAttrs::BOLD) {
                            fg_rgb = (
                                fg_rgb.0.saturating_add(24),
                                fg_rgb.1.saturating_add(24),
                                fg_rgb.2.saturating_add(24),
                            );
                        }

                        if bg_rgb != DEFAULT_BG {
                            let cell_rect =
                                Rect::from_min_size(Pos2::new(x, y), Vec2::new(cell_w, cell_h));
                            painter.rect_filled(
                                cell_rect,
                                0.0,
                                Color32::from_rgb(bg_rgb.0, bg_rgb.1, bg_rgb.2),
                            );
                        }

                        let fg_color = Color32::from_rgb(fg_rgb.0, fg_rgb.1, fg_rgb.2);
                        if cell.ch != ' ' && !cell.attrs.contains(CellAttrs::HIDDEN) {
                            let mut buf = [0u8; 4];
                            let s = cell.ch.encode_utf8(&mut buf);
                            painter.text(
                                Pos2::new(x, y),
                                Align2::LEFT_TOP,
                                s,
                                font_id.clone(),
                                fg_color,
                            );
                        }

                        if cell.attrs.contains(CellAttrs::UNDERLINE) {
                            let uy = y + cell_h - 1.5;
                            painter.line_segment(
                                [Pos2::new(x, uy), Pos2::new(x + cell_w, uy)],
                                Stroke::new(1.0_f32, fg_color),
                            );
                        }
                        if cell.attrs.contains(CellAttrs::STRIKETHROUGH) {
                            let sy = y + cell_h * 0.52;
                            painter.line_segment(
                                [Pos2::new(x, sy), Pos2::new(x + cell_w, sy)],
                                Stroke::new(1.0_f32, fg_color),
                            );
                        }
                    }
                }

                // Render cursor when at live bottom and cursor is visible
                if tab.scroll_offset == 0 && tab.terminal.state.cursor_visible && blink_on {
                    let cx = origin.x + grid.cursor_col as f32 * cell_w;
                    let cy = origin.y + grid.cursor_row as f32 * cell_h;
                    let cur_rect =
                        Rect::from_min_size(Pos2::new(cx, cy), Vec2::new(cell_w, cell_h));
                    painter.rect_filled(
                        cur_rect,
                        0.0,
                        Color32::from_rgba_unmultiplied(120, 210, 255, 145),
                    );
                }
            });

        self.pending_resize = next_pending_resize;
    }
}

fn map_egui_key(key: Key, mods: KeyModifiers) -> Option<TerminalKey> {
    match key {
        Key::Enter => Some(TerminalKey::Enter),
        Key::Backspace => Some(TerminalKey::Backspace),
        Key::Tab => Some(TerminalKey::Tab),
        Key::Escape => Some(TerminalKey::Escape),
        Key::ArrowUp => Some(TerminalKey::Up),
        Key::ArrowDown => Some(TerminalKey::Down),
        Key::ArrowLeft => Some(TerminalKey::Left),
        Key::ArrowRight => Some(TerminalKey::Right),
        Key::Home => Some(TerminalKey::Home),
        Key::End => Some(TerminalKey::End),
        Key::Insert => Some(TerminalKey::Insert),
        Key::Delete => Some(TerminalKey::Delete),
        Key::PageUp => Some(TerminalKey::PageUp),
        Key::PageDown => Some(TerminalKey::PageDown),
        Key::F1 => Some(TerminalKey::F(1)),
        Key::F2 => Some(TerminalKey::F(2)),
        Key::F3 => Some(TerminalKey::F(3)),
        Key::F4 => Some(TerminalKey::F(4)),
        Key::F5 => Some(TerminalKey::F(5)),
        Key::F6 => Some(TerminalKey::F(6)),
        Key::F7 => Some(TerminalKey::F(7)),
        Key::F8 => Some(TerminalKey::F(8)),
        Key::F9 => Some(TerminalKey::F(9)),
        Key::F10 => Some(TerminalKey::F(10)),
        Key::F11 => Some(TerminalKey::F(11)),
        Key::F12 => Some(TerminalKey::F(12)),
        _ if mods.ctrl || mods.alt => egui_key_to_ctrl_char(key).map(TerminalKey::Char),
        _ => None,
    }
}

fn egui_key_to_ctrl_char(key: Key) -> Option<char> {
    match key {
        Key::A => Some('a'),
        Key::B => Some('b'),
        Key::C => Some('c'),
        Key::D => Some('d'),
        Key::E => Some('e'),
        Key::F => Some('f'),
        Key::G => Some('g'),
        Key::H => Some('h'),
        Key::I => Some('i'),
        Key::J => Some('j'),
        Key::K => Some('k'),
        Key::L => Some('l'),
        Key::M => Some('m'),
        Key::N => Some('n'),
        Key::O => Some('o'),
        Key::P => Some('p'),
        Key::Q => Some('q'),
        Key::R => Some('r'),
        Key::S => Some('s'),
        Key::T => Some('t'),
        Key::U => Some('u'),
        Key::V => Some('v'),
        Key::W => Some('w'),
        Key::X => Some('x'),
        Key::Y => Some('y'),
        Key::Z => Some('z'),
        Key::Space => Some(' '),
        Key::OpenBracket => Some('['),
        Key::Backslash => Some('\\'),
        Key::CloseBracket => Some(']'),
        _ => None,
    }
}

fn resolve_profile_font(
    layout: &WindowLayout,
    available_fonts: &[SystemFont],
) -> (Option<SystemFont>, Option<String>) {
    if layout.font_path.is_none() && layout.font_name.is_none() {
        return (None, None);
    }

    if let Some(ref path_str) = layout.font_path {
        let path = PathBuf::from(path_str);
        if path.is_file() {
            if let Some(found) = available_fonts
                .iter()
                .find(|f| f.path == path && f.face_index == layout.font_face_index)
            {
                return (Some(found.clone()), None);
            }
            if let Ok(mut inspected) = inspect_monospace_font_file(&path) {
                if let Some(ref saved_name) = layout.font_name {
                    inspected.name = saved_name.clone();
                }
                return (Some(inspected), None);
            }
        }
    }

    if let Some(ref name) = layout.font_name {
        if let Some(found) = available_fonts
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))
        {
            return (Some(found.clone()), None);
        }
        return (None, Some(name.clone()));
    }

    (None, layout.font_path.clone())
}
