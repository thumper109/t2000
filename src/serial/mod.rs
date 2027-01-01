// SPDX-License-Identifier: GPL-3.0-or-later

//! Cross-platform serial port session management (background I/O thread,
//! DTR/RTS control, Break signaling, live CTS/DSR/DCD/RI polling, and a
//! built-in local loopback mode for testing without hardware).

pub mod ports;
pub mod usb;

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serialport::{DataBits, FlowControl, Parity, StopBits};

pub const STANDARD_BAUD_RATES: &[u32] = &[
    300, 1200, 2400, 4800, 9600, 19200, 38400, 57600, 115200, 230400, 460800, 921600,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerialDataBits {
    Five,
    Six,
    Seven,
    Eight,
}

impl Default for SerialDataBits {
    fn default() -> Self {
        Self::Eight
    }
}

impl From<SerialDataBits> for DataBits {
    fn from(v: SerialDataBits) -> Self {
        match v {
            SerialDataBits::Five => DataBits::Five,
            SerialDataBits::Six => DataBits::Six,
            SerialDataBits::Seven => DataBits::Seven,
            SerialDataBits::Eight => DataBits::Eight,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerialParity {
    None,
    Odd,
    Even,
}

impl Default for SerialParity {
    fn default() -> Self {
        Self::None
    }
}

impl From<SerialParity> for Parity {
    fn from(v: SerialParity) -> Self {
        match v {
            SerialParity::None => Parity::None,
            SerialParity::Odd => Parity::Odd,
            SerialParity::Even => Parity::Even,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerialStopBits {
    One,
    Two,
}

impl Default for SerialStopBits {
    fn default() -> Self {
        Self::One
    }
}

impl From<SerialStopBits> for StopBits {
    fn from(v: SerialStopBits) -> Self {
        match v {
            SerialStopBits::One => StopBits::One,
            SerialStopBits::Two => StopBits::Two,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerialFlowControl {
    None,
    Software, // XON/XOFF
    Hardware, // RTS/CTS
}

impl Default for SerialFlowControl {
    fn default() -> Self {
        Self::None
    }
}

impl SerialFlowControl {
    pub fn short_label(self) -> &'static str {
        match self {
            SerialFlowControl::None => "None",
            SerialFlowControl::Hardware => "RTS/CTS",
            SerialFlowControl::Software => "XON/XOFF",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            SerialFlowControl::None => "No Flow Control",
            SerialFlowControl::Hardware => "Hardware (RTS/CTS)",
            SerialFlowControl::Software => "Software (XON/XOFF)",
        }
    }
}

impl From<SerialFlowControl> for FlowControl {
    fn from(v: SerialFlowControl) -> Self {
        match v {
            SerialFlowControl::None => FlowControl::None,
            SerialFlowControl::Software => FlowControl::Software,
            SerialFlowControl::Hardware => FlowControl::Hardware,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerialConfig {
    pub port: String,
    pub baud_rate: u32,
    pub data_bits: SerialDataBits,
    pub parity: SerialParity,
    pub stop_bits: SerialStopBits,
    pub flow_control: SerialFlowControl,
    pub dtr_on_open: bool,
    pub rts_on_open: bool,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            port: String::new(),
            baud_rate: 115200,
            data_bits: SerialDataBits::Eight,
            parity: SerialParity::None,
            stop_bits: SerialStopBits::One,
            flow_control: SerialFlowControl::None,
            dtr_on_open: true,
            rts_on_open: true,
        }
    }
}

impl SerialConfig {
    pub fn framing_summary(&self) -> String {
        let db = match self.data_bits {
            SerialDataBits::Five => '5',
            SerialDataBits::Six => '6',
            SerialDataBits::Seven => '7',
            SerialDataBits::Eight => '8',
        };
        let p = match self.parity {
            SerialParity::None => 'N',
            SerialParity::Odd => 'O',
            SerialParity::Even => 'E',
        };
        let sb = match self.stop_bits {
            SerialStopBits::One => '1',
            SerialStopBits::Two => '2',
        };
        format!("{} {}{}{}", self.baud_rate, db, p, sb)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModemSignals {
    pub dtr: bool,
    pub rts: bool,
    pub cts: bool,
    pub dsr: bool,
    pub dcd: bool,
    pub ri: bool,
}

#[derive(Debug)]
pub enum SerialEvent {
    Data(Vec<u8>),
    Signals(ModemSignals),
    Error(String),
    Disconnected,
}

pub(crate) enum SerialCommand {
    Write(Vec<u8>),
    SetDtr(bool),
    SetRts(bool),
    SetFlowControl(SerialFlowControl),
    SendBreak(Duration),
    Disconnect,
}

/// Active serial connection (real OS serial port or in-memory loopback).
pub struct SerialSession {
    cmd_tx: Sender<SerialCommand>,
    event_rx: Receiver<SerialEvent>,
    stop_flag: Arc<AtomicBool>,
    rx_bytes: Arc<AtomicU64>,
    tx_bytes: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
    pub is_loopback: bool,
}

impl SerialSession {
    pub(crate) fn from_parts(
        cmd_tx: Sender<SerialCommand>,
        event_rx: Receiver<SerialEvent>,
        stop_flag: Arc<AtomicBool>,
        rx_bytes: Arc<AtomicU64>,
        tx_bytes: Arc<AtomicU64>,
        worker: JoinHandle<()>,
        is_loopback: bool,
    ) -> Self {
        Self {
            cmd_tx,
            event_rx,
            stop_flag,
            rx_bytes,
            tx_bytes,
            worker: Some(worker),
            is_loopback,
        }
    }

    /// Open a serial port (native OS `/dev/*` or direct userspace `usb://...`) with background I/O thread.
    pub fn open(config: &SerialConfig) -> Result<Self, String> {
        if config.port.trim().is_empty() {
            return Err("No serial port selected".to_string());
        }
        if usb::is_usb_port_uri(&config.port) {
            return usb::open_usb_session(config);
        }
        let mut port = serialport::new(&config.port, config.baud_rate)
            .data_bits(config.data_bits.into())
            .parity(config.parity.into())
            .stop_bits(config.stop_bits.into())
            .flow_control(config.flow_control.into())
            .timeout(Duration::from_millis(20))
            .open()
            .map_err(|e| format!("Failed to open {}: {}", config.port, e))?;

        let _ = port.write_data_terminal_ready(config.dtr_on_open);
        let _ = port.write_request_to_send(config.rts_on_open);

        let (cmd_tx, cmd_rx) = mpsc::channel::<SerialCommand>();
        let (event_tx, event_rx) = mpsc::channel::<SerialEvent>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let rx_bytes = Arc::new(AtomicU64::new(0));
        let tx_bytes = Arc::new(AtomicU64::new(0));

        let stop_clone = Arc::clone(&stop_flag);
        let rx_counter = Arc::clone(&rx_bytes);
        let tx_counter = Arc::clone(&tx_bytes);
        let mut dtr = config.dtr_on_open;
        let mut rts = config.rts_on_open;

        let worker = thread::Builder::new()
            .name(format!("t2000-serial-{}", config.port))
            .spawn(move || {
                let mut buf = [0u8; 4096];
                let mut last_sig_poll = Instant::now() - Duration::from_secs(1);

                while !stop_clone.load(Ordering::Relaxed) {
                    // Drain outgoing commands
                    loop {
                        match cmd_rx.try_recv() {
                            Ok(SerialCommand::Write(data)) => {
                                if let Err(e) = port.write_all(&data) {
                                    let _ = event_tx.send(SerialEvent::Error(format!(
                                        "Write error: {}",
                                        e
                                    )));
                                    let _ = event_tx.send(SerialEvent::Disconnected);
                                    return;
                                }
                                let _ = port.flush();
                                tx_counter.fetch_add(data.len() as u64, Ordering::Relaxed);
                            }
                            Ok(SerialCommand::SetDtr(val)) => {
                                dtr = val;
                                if let Err(e) = port.write_data_terminal_ready(val) {
                                    let _ = event_tx.send(SerialEvent::Error(format!(
                                        "DTR error: {}",
                                        e
                                    )));
                                }
                            }
                            Ok(SerialCommand::SetRts(val)) => {
                                rts = val;
                                if let Err(e) = port.write_request_to_send(val) {
                                    let _ = event_tx.send(SerialEvent::Error(format!(
                                        "RTS error: {}",
                                        e
                                    )));
                                }
                            }
                            Ok(SerialCommand::SetFlowControl(flow)) => {
                                if let Err(e) = port.set_flow_control(flow.into()) {
                                    let _ = event_tx.send(SerialEvent::Error(format!(
                                        "Flow control error: {}",
                                        e
                                    )));
                                }
                            }
                            Ok(SerialCommand::SendBreak(dur)) => {
                                if port.set_break().is_ok() {
                                    thread::sleep(dur);
                                    let _ = port.clear_break();
                                }
                            }
                            Ok(SerialCommand::Disconnect) => {
                                let _ = event_tx.send(SerialEvent::Disconnected);
                                return;
                            }
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => return,
                        }
                    }

                    // Read incoming serial data (short timeout so commands stay responsive)
                    match port.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            rx_counter.fetch_add(n as u64, Ordering::Relaxed);
                            if event_tx.send(SerialEvent::Data(buf[..n].to_vec())).is_err() {
                                return;
                            }
                        }
                        Ok(_) => {}
                        Err(ref e) if e.kind() == io::ErrorKind::TimedOut => {}
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(e) => {
                            let _ = event_tx.send(SerialEvent::Error(format!("Read error: {}", e)));
                            let _ = event_tx.send(SerialEvent::Disconnected);
                            return;
                        }
                    }

                    // Poll modem status lines every 250ms
                    if last_sig_poll.elapsed() >= Duration::from_millis(250) {
                        last_sig_poll = Instant::now();
                        let signals = ModemSignals {
                            dtr,
                            rts,
                            cts: port.read_clear_to_send().unwrap_or(false),
                            dsr: port.read_data_set_ready().unwrap_or(false),
                            dcd: port.read_carrier_detect().unwrap_or(false),
                            ri: port.read_ring_indicator().unwrap_or(false),
                        };
                        let _ = event_tx.send(SerialEvent::Signals(signals));
                    }
                }
                let _ = event_tx.send(SerialEvent::Disconnected);
            })
            .map_err(|e| format!("Failed to spawn serial worker: {}", e))?;

        Ok(Self {
            cmd_tx,
            event_rx,
            stop_flag,
            rx_bytes,
            tx_bytes,
            worker: Some(worker),
            is_loopback: false,
        })
    }

    /// Open a local in-memory loopback session (echoes TX back as RX, useful for testing
    /// VT100/VT220/XTerm rendering, ANSI tests, and Hex view without a physical serial cable).
    pub fn open_loopback() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<SerialCommand>();
        let (event_tx, event_rx) = mpsc::channel::<SerialEvent>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let rx_bytes = Arc::new(AtomicU64::new(0));
        let tx_bytes = Arc::new(AtomicU64::new(0));

        let stop_clone = Arc::clone(&stop_flag);
        let rx_counter = Arc::clone(&rx_bytes);
        let tx_counter = Arc::clone(&tx_bytes);

        let worker = thread::spawn(move || {
            let banner = concat!(
                "\x1b[1;36mT2000 Local Loopback Session\x1b[0m\r\n",
                "DEC Box Drawing: \x1b(0lqqqqqqqqqqqqqqqqqqk\x1b(B\r\n",
                "                 \x1b(0x\x1b(B \x1b[32mVT100/VT220/XTerm\x1b[0m \x1b(0x\x1b(B\r\n",
                "                 \x1b(0mqqqqqqqqqqqqqqqqqqj\x1b(B\r\n",
                "Type to echo bytes locally, or select a real serial port above.\r\n\r\n"
            )
            .as_bytes()
            .to_vec();
            rx_counter.fetch_add(banner.len() as u64, Ordering::Relaxed);
            let _ = event_tx.send(SerialEvent::Data(banner));

            let mut signals = ModemSignals {
                dtr: true,
                rts: true,
                cts: true,
                dsr: true,
                dcd: true,
                ri: false,
            };
            let _ = event_tx.send(SerialEvent::Signals(signals));

            while !stop_clone.load(Ordering::Relaxed) {
                match cmd_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(SerialCommand::Write(data)) => {
                        let len = data.len() as u64;
                        tx_counter.fetch_add(len, Ordering::Relaxed);
                        rx_counter.fetch_add(len, Ordering::Relaxed);
                        if event_tx.send(SerialEvent::Data(data)).is_err() {
                            return;
                        }
                    }
                    Ok(SerialCommand::SetDtr(v)) => {
                        signals.dtr = v;
                        signals.dsr = v;
                        let _ = event_tx.send(SerialEvent::Signals(signals));
                    }
                    Ok(SerialCommand::SetRts(v)) => {
                        signals.rts = v;
                        signals.cts = v;
                        let _ = event_tx.send(SerialEvent::Signals(signals));
                    }
                    Ok(SerialCommand::SetFlowControl(_)) => {}
                    Ok(SerialCommand::SendBreak(_)) => {
                        let msg = b"\r\n\x1b[33m[BREAK]\x1b[0m\r\n".to_vec();
                        rx_counter.fetch_add(msg.len() as u64, Ordering::Relaxed);
                        let _ = event_tx.send(SerialEvent::Data(msg));
                    }
                    Ok(SerialCommand::Disconnect) => {
                        let _ = event_tx.send(SerialEvent::Disconnected);
                        return;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        });

        Self {
            cmd_tx,
            event_rx,
            stop_flag,
            rx_bytes,
            tx_bytes,
            worker: Some(worker),
            is_loopback: true,
        }
    }

    pub fn send(&self, data: Vec<u8>) {
        if !data.is_empty() {
            let _ = self.cmd_tx.send(SerialCommand::Write(data));
        }
    }

    pub fn set_dtr(&self, high: bool) {
        let _ = self.cmd_tx.send(SerialCommand::SetDtr(high));
    }

    pub fn set_rts(&self, high: bool) {
        let _ = self.cmd_tx.send(SerialCommand::SetRts(high));
    }

    pub fn set_flow_control(&self, flow: SerialFlowControl) {
        let _ = self.cmd_tx.send(SerialCommand::SetFlowControl(flow));
    }

    pub fn send_break(&self, duration: Duration) {
        let _ = self.cmd_tx.send(SerialCommand::SendBreak(duration));
    }

    pub fn poll_events(&self) -> Vec<SerialEvent> {
        let mut events = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            events.push(ev);
        }
        events
    }

    pub fn rx_bytes(&self) -> u64 {
        self.rx_bytes.load(Ordering::Relaxed)
    }

    pub fn tx_bytes(&self) -> u64 {
        self.tx_bytes.load(Ordering::Relaxed)
    }

    pub fn disconnect(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(SerialCommand::Disconnect);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SerialSession {
    fn drop(&mut self) {
        self.disconnect();
    }
}
