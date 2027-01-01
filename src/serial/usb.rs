// SPDX-License-Identifier: GPL-3.0-or-later

//! Driverless userspace USB-to-Serial support via `nusb` (IOKit on macOS, usbfs on Linux).
//!
//! Allows T2000 to discover and communicate directly with USB-serial adapters even when
//! no OS kernel/DriverKit `/dev/cu.*` driver is installed (notably Prolific PL2303G-series
//! `067b:23a3` / `067b:23c3`, legacy PL2303, Silicon Labs CP210x, and FTDI chips on macOS).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use nusb::descriptors::TransferType;
use nusb::transfer::{
    Buffer, Bulk, ControlIn, ControlOut, ControlType, Direction, In, Out, Recipient,
};
use nusb::{DeviceInfo, Interface, MaybeFuture};

use super::ports::DiscoveredPort;
use super::{
    ModemSignals, SerialCommand, SerialConfig, SerialDataBits, SerialEvent, SerialFlowControl,
    SerialParity, SerialSession, SerialStopBits,
};

pub const USB_URI_PREFIX: &str = "usb://";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbChipFamily {
    ProlificLegacy, // PL2303 / HX / HXD (067b:2303)
    ProlificHxn,    // PL2303G series: GC/GB/GT/GL/GE/GS (067b:23a3..23f3)
    Cp210x,         // Silicon Labs CP2102/CP2104/CP2105/CP2108
    Ftdi,           // FTDI FT232R/FT232H/FT2232/FT4232/FT231X
}

impl UsbChipFamily {
    pub fn from_vid_pid(vid: u16, pid: u16) -> Option<(Self, &'static str)> {
        match (vid, pid) {
            // Prolific Technology Inc. (0x067b)
            (0x067b, 0x2303) => Some((Self::ProlificLegacy, "Prolific PL2303")),
            (0x067b, 0x23a3) => Some((Self::ProlificHxn, "Prolific PL2303GC")),
            (0x067b, 0x23b3) => Some((Self::ProlificHxn, "Prolific PL2303GB")),
            (0x067b, 0x23c3) => Some((Self::ProlificHxn, "Prolific PL2303GT")),
            (0x067b, 0x23d3) => Some((Self::ProlificHxn, "Prolific PL2303GL")),
            (0x067b, 0x23e3) => Some((Self::ProlificHxn, "Prolific PL2303GE")),
            (0x067b, 0x23f3) => Some((Self::ProlificHxn, "Prolific PL2303GS")),
            // Silicon Labs CP210x (0x10c4)
            (0x10c4, 0xea60) => Some((Self::Cp210x, "Silicon Labs CP210x")),
            (0x10c4, 0xea70) => Some((Self::Cp210x, "Silicon Labs CP2105")),
            (0x10c4, 0xea71) => Some((Self::Cp210x, "Silicon Labs CP2108")),
            // FTDI (0x0403)
            (0x0403, 0x6001) => Some((Self::Ftdi, "FTDI FT232R")),
            (0x0403, 0x6010) => Some((Self::Ftdi, "FTDI FT2232")),
            (0x0403, 0x6011) => Some((Self::Ftdi, "FTDI FT4232")),
            (0x0403, 0x6014) => Some((Self::Ftdi, "FTDI FT232H")),
            (0x0403, 0x6015) => Some((Self::Ftdi, "FTDI FT231X")),
            _ => None,
        }
    }
}

pub fn is_usb_port_uri(port: &str) -> bool {
    port.starts_with(USB_URI_PREFIX)
}

fn device_uri(info: &DeviceInfo) -> String {
    let vid = info.vendor_id();
    let pid = info.product_id();
    if let Some(sn) = info.serial_number().map(str::trim).filter(|s| !s.is_empty()) {
        format!("{}{:04x}:{:04x}/{}", USB_URI_PREFIX, vid, pid, sn)
    } else {
        format!(
            "{}{:04x}:{:04x}/bus{}-addr{}",
            USB_URI_PREFIX,
            vid,
            pid,
            info.bus_id(),
            info.device_address()
        )
    }
}

/// Enumerate supported USB-serial adapters directly via USB (no kernel driver required).
pub fn list_usb_serial_ports(existing_serial_numbers: &[String]) -> Vec<DiscoveredPort> {
    let Ok(iter) = nusb::list_devices().wait() else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for info in iter {
        let Some((_family, chip_name)) =
            UsbChipFamily::from_vid_pid(info.vendor_id(), info.product_id())
        else {
            continue;
        };

        // If the OS already exposed a native /dev/cu.* or /dev/ttyUSB* port with the exact
        // same USB serial number, skip duplicating it as a raw USB entry.
        if let Some(sn) = info.serial_number().map(str::trim).filter(|s| !s.is_empty()) {
            if existing_serial_numbers
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(sn))
            {
                continue;
            }
        }

        let uri = device_uri(&info);
        let prod = info
            .product_string()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("USB-Serial");
        let label = match info.serial_number().map(str::trim).filter(|s| !s.is_empty()) {
            Some(sn) => format!("{} — {} — SN {} [USB]", prod, chip_name, sn),
            None => format!("{} — {} [USB]", prod, chip_name),
        };

        out.push(DiscoveredPort {
            path: uri,
            label,
            is_usb: true,
        });
    }
    out
}

/// Open a direct userspace USB-serial session identified by a `usb://...` URI.
pub fn open_usb_session(config: &SerialConfig) -> Result<SerialSession, String> {
    let target_uri = config.port.trim();
    let devices = nusb::list_devices()
        .wait()
        .map_err(|e| format!("Failed to enumerate USB devices: {}", e))?;

    let info = devices
        .into_iter()
        .find(|d| device_uri(d) == target_uri)
        .ok_or_else(|| format!("USB serial adapter not found: {}", target_uri))?;

    let (family, chip_name) = UsbChipFamily::from_vid_pid(info.vendor_id(), info.product_id())
        .ok_or_else(|| format!("Unsupported USB serial device: {}", target_uri))?;

    let device = info
        .open()
        .wait()
        .map_err(|e| format!("Failed to open {} ({}): {}", chip_name, target_uri, e))?;

    // Find interface 0 (or first interface containing both Bulk IN and Bulk OUT endpoints).
    let (iface_num, ep_in, ep_out, max_pkt_in) = find_bulk_endpoints(&device)?;

    let interface = device
        .detach_and_claim_interface(iface_num)
        .wait()
        .map_err(|e| {
            format!(
                "Failed to claim USB interface {} on {}: {} (close any other app using this adapter)",
                iface_num, chip_name, e
            )
        })?;

    // Initialize chip, baud rate, framing, flow control, and DTR/RTS lines.
    configure_chip(&interface, family, config)?;

    let mut bulk_in = interface
        .endpoint::<Bulk, In>(ep_in)
        .map_err(|e| format!("Failed to open Bulk IN endpoint 0x{:02x}: {}", ep_in, e))?;
    let mut bulk_out = interface
        .endpoint::<Bulk, Out>(ep_out)
        .map_err(|e| format!("Failed to open Bulk OUT endpoint 0x{:02x}: {}", ep_out, e))?;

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
    let read_size = (max_pkt_in.max(64) * 8).min(4096);

    let worker = thread::Builder::new()
        .name(format!("t2000-usb-{}", target_uri))
        .spawn(move || {
            // Keep `device` alive for the lifetime of `interface`.
            let _device_guard = device;
            let mut last_sig_poll = Instant::now() - Duration::from_secs(1);

            // Queue initial Bulk IN transfer
            bulk_in.submit(Buffer::new(read_size));

            while !stop_clone.load(Ordering::Relaxed) {
                // 1. Drain outgoing commands
                loop {
                    match cmd_rx.try_recv() {
                        Ok(SerialCommand::Write(data)) => {
                            let len = data.len();
                            bulk_out.submit(Buffer::from(data));
                            match bulk_out.wait_next_complete(Duration::from_millis(1000)) {
                                Some(comp) => {
                                    if let Err(e) = comp.status {
                                        let _ = event_tx.send(SerialEvent::Error(format!(
                                            "USB write error: {}",
                                            e
                                        )));
                                        let _ = event_tx.send(SerialEvent::Disconnected);
                                        return;
                                    }
                                    tx_counter.fetch_add(len as u64, Ordering::Relaxed);
                                }
                                None => {
                                    bulk_out.cancel_all();
                                    let _ = event_tx
                                        .send(SerialEvent::Error("USB write timed out".into()));
                                }
                            }
                        }
                        Ok(SerialCommand::SetDtr(val)) => {
                            dtr = val;
                            if let Err(e) = set_modem_lines(&interface, family, dtr, rts) {
                                let _ = event_tx.send(SerialEvent::Error(e));
                            }
                        }
                        Ok(SerialCommand::SetRts(val)) => {
                            rts = val;
                            if let Err(e) = set_modem_lines(&interface, family, dtr, rts) {
                                let _ = event_tx.send(SerialEvent::Error(e));
                            }
                        }
                        Ok(SerialCommand::SetFlowControl(flow)) => {
                            if let Err(e) = set_flow_control(&interface, family, flow) {
                                let _ = event_tx.send(SerialEvent::Error(e));
                            }
                        }
                        Ok(SerialCommand::SendBreak(dur)) => {
                            let _ = set_break(&interface, family, true);
                            thread::sleep(dur);
                            let _ = set_break(&interface, family, false);
                        }
                        Ok(SerialCommand::Disconnect) => {
                            bulk_in.cancel_all();
                            let _ = set_modem_lines(&interface, family, false, false);
                            let _ = event_tx.send(SerialEvent::Disconnected);
                            return;
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            bulk_in.cancel_all();
                            return;
                        }
                    }
                }

                // 2. Poll Bulk IN completion with short timeout so TX/commands stay responsive
                if let Some(comp) = bulk_in.wait_next_complete(Duration::from_millis(15)) {
                    match comp.status {
                        Ok(()) => {
                            let raw: &[u8] = comp.buffer.as_ref();
                            let payload: &[u8] = if family == UsbChipFamily::Ftdi {
                                // FTDI prepends 2 modem-status bytes to each USB packet
                                if raw.len() > 2 { &raw[2..] } else { &[] }
                            } else {
                                raw
                            };
                            if !payload.is_empty() {
                                rx_counter.fetch_add(payload.len() as u64, Ordering::Relaxed);
                                if event_tx.send(SerialEvent::Data(payload.to_vec())).is_err() {
                                    return;
                                }
                            }
                            let mut buf = comp.buffer;
                            buf.clear();
                            buf.set_requested_len(read_size);
                            bulk_in.submit(buf);
                        }
                        Err(e) => {
                            let _ = event_tx
                                .send(SerialEvent::Error(format!("USB read error: {}", e)));
                            let _ = event_tx.send(SerialEvent::Disconnected);
                            return;
                        }
                    }
                }

                // 3. Emit modem signal updates every 250ms
                if last_sig_poll.elapsed() >= Duration::from_millis(250) {
                    last_sig_poll = Instant::now();
                    let signals = poll_modem_signals(&interface, family, dtr, rts);
                    let _ = event_tx.send(SerialEvent::Signals(signals));
                }
            }

            bulk_in.cancel_all();
            let _ = event_tx.send(SerialEvent::Disconnected);
        })
        .map_err(|e| format!("Failed to spawn USB serial worker: {}", e))?;

    Ok(SerialSession::from_parts(
        cmd_tx,
        event_rx,
        stop_flag,
        rx_bytes,
        tx_bytes,
        worker,
        false,
    ))
}

fn find_bulk_endpoints(device: &nusb::Device) -> Result<(u8, u8, u8, usize), String> {
    let cfg = device
        .active_configuration()
        .map_err(|e| format!("Failed to read active USB configuration: {}", e))?;

    for iface in cfg.interfaces() {
        for alt in iface.alt_settings() {
            let mut ep_in: Option<(u8, usize)> = None;
            let mut ep_out: Option<u8> = None;
            for ep in alt.endpoints() {
                if ep.transfer_type() == TransferType::Bulk {
                    match ep.direction() {
                        Direction::In => ep_in = Some((ep.address(), ep.max_packet_size())),
                        Direction::Out => ep_out = Some(ep.address()),
                    }
                }
            }
            if let (Some((in_addr, max_pkt)), Some(out_addr)) = (ep_in, ep_out) {
                return Ok((iface.interface_number(), in_addr, out_addr, max_pkt));
            }
        }
    }
    Err("USB device has no Bulk IN/OUT serial endpoints".to_string())
}

// MARK: - Chip-Specific USB Control Requests

const CTRL_TIMEOUT: Duration = Duration::from_millis(500);

fn ctrl_out(
    iface: &Interface,
    control_type: ControlType,
    recipient: Recipient,
    request: u8,
    value: u16,
    index: u16,
    data: &[u8],
) -> Result<(), String> {
    iface
        .control_out(
            ControlOut {
                control_type,
                recipient,
                request,
                value,
                index,
                data,
            },
            CTRL_TIMEOUT,
        )
        .wait()
        .map_err(|e| format!("USB control OUT (req 0x{:02x}) failed: {}", request, e))
}

fn ctrl_in(
    iface: &Interface,
    control_type: ControlType,
    recipient: Recipient,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
) -> Result<Vec<u8>, String> {
    iface
        .control_in(
            ControlIn {
                control_type,
                recipient,
                request,
                value,
                index,
                length,
            },
            CTRL_TIMEOUT,
        )
        .wait()
        .map_err(|e| format!("USB control IN (req 0x{:02x}) failed: {}", request, e))
}

fn configure_chip(
    iface: &Interface,
    family: UsbChipFamily,
    config: &SerialConfig,
) -> Result<(), String> {
    match family {
        UsbChipFamily::ProlificHxn => configure_pl2303_hxn(iface, config),
        UsbChipFamily::ProlificLegacy => configure_pl2303_legacy(iface, config),
        UsbChipFamily::Cp210x => configure_cp210x(iface, config),
        UsbChipFamily::Ftdi => configure_ftdi(iface, config),
    }
}

/// Prolific PL2303G / HXN series (`067b:23a3` GC, `23c3` GT, `23b3` GB, `23d3` GL, `23e3` GE, `23f3` GS).
fn configure_pl2303_hxn(iface: &Interface, config: &SerialConfig) -> Result<(), String> {
    const VENDOR_WRITE_N: u8 = 0x80;
    const RESET_REG: u16 = 0x07;

    // Flush downstream + upstream pipes
    let _ = ctrl_out(
        iface,
        ControlType::Vendor,
        Recipient::Device,
        VENDOR_WRITE_N,
        RESET_REG,
        0x03,
        &[],
    );

    // CDC-ACM SET_LINE_CODING (7 bytes: baud_le32, stop_bits, parity, data_bits)
    let line_coding = build_cdc_line_coding(config);
    ctrl_out(
        iface,
        ControlType::Class,
        Recipient::Interface,
        0x20,
        0,
        0,
        &line_coding,
    )?;

    let _ = set_flow_control(iface, UsbChipFamily::ProlificHxn, config.flow_control);

    set_modem_lines(
        iface,
        UsbChipFamily::ProlificHxn,
        config.dtr_on_open,
        config.rts_on_open,
    )?;
    Ok(())
}

/// Legacy Prolific PL2303 / HX / HXD (`067b:2303`).
fn configure_pl2303_legacy(iface: &Interface, config: &SerialConfig) -> Result<(), String> {
    const VENDOR_WRITE: u8 = 0x01;
    // Standard PL2303HX pipe reset
    let _ = ctrl_out(iface, ControlType::Vendor, Recipient::Device, VENDOR_WRITE, 8, 0, &[]);
    let _ = ctrl_out(iface, ControlType::Vendor, Recipient::Device, VENDOR_WRITE, 9, 0, &[]);

    let line_coding = build_cdc_line_coding(config);
    ctrl_out(
        iface,
        ControlType::Class,
        Recipient::Interface,
        0x20,
        0,
        0,
        &line_coding,
    )?;

    let _ = set_flow_control(iface, UsbChipFamily::ProlificLegacy, config.flow_control);

    set_modem_lines(
        iface,
        UsbChipFamily::ProlificLegacy,
        config.dtr_on_open,
        config.rts_on_open,
    )?;
    Ok(())
}

fn build_cdc_line_coding(config: &SerialConfig) -> [u8; 7] {
    let baud = config.baud_rate.to_le_bytes();
    let stop: u8 = match config.stop_bits {
        SerialStopBits::One => 0,
        SerialStopBits::Two => 2,
    };
    let parity: u8 = match config.parity {
        SerialParity::None => 0,
        SerialParity::Odd => 1,
        SerialParity::Even => 2,
    };
    let data_bits: u8 = match config.data_bits {
        SerialDataBits::Five => 5,
        SerialDataBits::Six => 6,
        SerialDataBits::Seven => 7,
        SerialDataBits::Eight => 8,
    };
    [baud[0], baud[1], baud[2], baud[3], stop, parity, data_bits]
}

/// Silicon Labs CP210x (`10c4:ea60` / `ea70` / `ea71`).
fn configure_cp210x(iface: &Interface, config: &SerialConfig) -> Result<(), String> {
    // IFC_ENABLE = 1
    ctrl_out(iface, ControlType::Vendor, Recipient::Interface, 0x00, 1, 0, &[])?;
    // SET_BAUDRATE (0x1e, 4-byte LE)
    ctrl_out(
        iface,
        ControlType::Vendor,
        Recipient::Interface,
        0x1e,
        0,
        0,
        &config.baud_rate.to_le_bytes(),
    )?;
    // SET_LINE_CTL (0x03)
    let bits: u16 = match config.data_bits {
        SerialDataBits::Five => 5,
        SerialDataBits::Six => 6,
        SerialDataBits::Seven => 7,
        SerialDataBits::Eight => 8,
    } << 8;
    let parity: u16 = match config.parity {
        SerialParity::None => 0x00,
        SerialParity::Odd => 0x10,
        SerialParity::Even => 0x20,
    };
    let stop: u16 = match config.stop_bits {
        SerialStopBits::One => 0x00,
        SerialStopBits::Two => 0x02,
    };
    ctrl_out(
        iface,
        ControlType::Vendor,
        Recipient::Interface,
        0x03,
        bits | parity | stop,
        0,
        &[],
    )?;
    let _ = set_flow_control(iface, UsbChipFamily::Cp210x, config.flow_control);
    set_modem_lines(
        iface,
        UsbChipFamily::Cp210x,
        config.dtr_on_open,
        config.rts_on_open,
    )?;
    Ok(())
}

/// FTDI SIO (`0403:6001` / `6010` / `6014` / `6015`).
fn configure_ftdi(iface: &Interface, config: &SerialConfig) -> Result<(), String> {
    // SIO_RESET (0x00)
    ctrl_out(iface, ControlType::Vendor, Recipient::Device, 0x00, 0, 0, &[])?;
    // SIO_SET_BAUDRATE (0x03): divisor = 3_000_000 / baud
    let divisor = (3_000_000u32 / config.baud_rate.max(300)).max(1) as u16;
    ctrl_out(iface, ControlType::Vendor, Recipient::Device, 0x03, divisor, 0, &[])?;
    // SIO_SET_DATA (0x04)
    let bits: u16 = match config.data_bits {
        SerialDataBits::Five => 5,
        SerialDataBits::Six => 6,
        SerialDataBits::Seven => 7,
        SerialDataBits::Eight => 8,
    };
    let parity: u16 = match config.parity {
        SerialParity::None => 0 << 8,
        SerialParity::Odd => 1 << 8,
        SerialParity::Even => 2 << 8,
    };
    let stop: u16 = match config.stop_bits {
        SerialStopBits::One => 0 << 11,
        SerialStopBits::Two => 2 << 11,
    };
    ctrl_out(
        iface,
        ControlType::Vendor,
        Recipient::Device,
        0x04,
        bits | parity | stop,
        0,
        &[],
    )?;
    set_flow_control(iface, UsbChipFamily::Ftdi, config.flow_control)?;
    set_modem_lines(
        iface,
        UsbChipFamily::Ftdi,
        config.dtr_on_open,
        config.rts_on_open,
    )?;
    Ok(())
}

fn set_flow_control(
    iface: &Interface,
    family: UsbChipFamily,
    flow: SerialFlowControl,
) -> Result<(), String> {
    match family {
        UsbChipFamily::ProlificHxn => {
            const VENDOR_WRITE_N: u8 = 0x80;
            const VENDOR_READ_N: u8 = 0x81;
            const FLOWCTRL_REG: u16 = 0x0a;
            let cur = ctrl_in(
                iface,
                ControlType::Vendor,
                Recipient::Device,
                VENDOR_READ_N,
                FLOWCTRL_REG,
                0,
                1,
            )
            .ok()
            .and_then(|b| b.first().copied())
            .unwrap_or(0x1c);
            let flow_bits: u8 = match flow {
                SerialFlowControl::None => 0x1c,
                SerialFlowControl::Hardware => 0x18,
                SerialFlowControl::Software => 0x0c,
            };
            let next_val = (cur & !0x1c) | flow_bits;
            ctrl_out(
                iface,
                ControlType::Vendor,
                Recipient::Device,
                VENDOR_WRITE_N,
                FLOWCTRL_REG,
                next_val as u16,
                &[],
            )
        }
        UsbChipFamily::ProlificLegacy => {
            let flow_val: u16 = match flow {
                SerialFlowControl::None => 0x00,
                SerialFlowControl::Hardware => 0x61,
                SerialFlowControl::Software => 0xc0,
            };
            ctrl_out(
                iface,
                ControlType::Vendor,
                Recipient::Device,
                0x01,
                0x00,
                flow_val,
                &[],
            )
        }
        UsbChipFamily::Ftdi => {
            let flow_idx: u16 = match flow {
                SerialFlowControl::None => 0x0000,
                SerialFlowControl::Hardware => 0x0100,
                SerialFlowControl::Software => 0x0400,
            };
            ctrl_out(
                iface,
                ControlType::Vendor,
                Recipient::Device,
                0x02,
                0x1311,
                flow_idx,
                &[],
            )
        }
        UsbChipFamily::Cp210x => {
            // CP210x SET_FLOW (0x13): 16-byte struct (ulControlHandshake, ulFlowReplace, ulXonLimit, ulXoffLimit)
            let (ctrl_hs, flow_rep): (u32, u32) = match flow {
                SerialFlowControl::None => (0x0000_0001, 0x0000_0040), // DTR active, RTS active
                SerialFlowControl::Hardware => (0x0000_0009, 0x0000_0080), // CTS handshake + RTS flow
                SerialFlowControl::Software => (0x0000_0001, 0x0000_0043), // TX/RX XON/XOFF auto
            };
            let mut buf = [0u8; 16];
            buf[0..4].copy_from_slice(&ctrl_hs.to_le_bytes());
            buf[4..8].copy_from_slice(&flow_rep.to_le_bytes());
            buf[8..12].copy_from_slice(&128u32.to_le_bytes());
            buf[12..16].copy_from_slice(&128u32.to_le_bytes());
            ctrl_out(
                iface,
                ControlType::Vendor,
                Recipient::Interface,
                0x13,
                0,
                0,
                &buf,
            )
        }
    }
}

fn set_modem_lines(
    iface: &Interface,
    family: UsbChipFamily,
    dtr: bool,
    rts: bool,
) -> Result<(), String> {
    match family {
        UsbChipFamily::ProlificHxn | UsbChipFamily::ProlificLegacy => {
            let val: u16 = (if dtr { 0x01 } else { 0 }) | (if rts { 0x02 } else { 0 });
            ctrl_out(
                iface,
                ControlType::Class,
                Recipient::Interface,
                0x22, // CDC SET_CONTROL_LINE_STATE
                val,
                0,
                &[],
            )
        }
        UsbChipFamily::Cp210x => {
            let val: u16 = 0x0300 | (if dtr { 0x01 } else { 0 }) | (if rts { 0x02 } else { 0 });
            ctrl_out(iface, ControlType::Vendor, Recipient::Interface, 0x07, val, 0, &[])
        }
        UsbChipFamily::Ftdi => {
            let val: u16 = 0x0300 | (if dtr { 0x01 } else { 0 }) | (if rts { 0x02 } else { 0 });
            ctrl_out(iface, ControlType::Vendor, Recipient::Device, 0x01, val, 0, &[])
        }
    }
}

fn set_break(iface: &Interface, family: UsbChipFamily, on: bool) -> Result<(), String> {
    match family {
        UsbChipFamily::ProlificHxn | UsbChipFamily::ProlificLegacy => {
            let val: u16 = if on { 0xffff } else { 0x0000 };
            ctrl_out(iface, ControlType::Class, Recipient::Interface, 0x23, val, 0, &[])
        }
        UsbChipFamily::Cp210x => {
            let val: u16 = if on { 1 } else { 0 };
            ctrl_out(iface, ControlType::Vendor, Recipient::Interface, 0x05, val, 0, &[])
        }
        UsbChipFamily::Ftdi => Ok(()),
    }
}

fn poll_modem_signals(
    iface: &Interface,
    family: UsbChipFamily,
    dtr: bool,
    rts: bool,
) -> ModemSignals {
    match family {
        UsbChipFamily::Cp210x => {
            let bits = ctrl_in(iface, ControlType::Vendor, Recipient::Interface, 0x08, 0, 0, 1)
                .ok()
                .and_then(|v| v.first().copied())
                .unwrap_or(0);
            ModemSignals {
                dtr,
                rts,
                cts: (bits & 0x10) != 0,
                dsr: (bits & 0x20) != 0,
                ri: (bits & 0x40) != 0,
                dcd: (bits & 0x80) != 0,
            }
        }
        UsbChipFamily::Ftdi => {
            let bits = ctrl_in(iface, ControlType::Vendor, Recipient::Device, 0x05, 0, 0, 2)
                .ok()
                .and_then(|v| v.first().copied())
                .unwrap_or(0);
            ModemSignals {
                dtr,
                rts,
                cts: (bits & 0x10) != 0,
                dsr: (bits & 0x20) != 0,
                ri: (bits & 0x40) != 0,
                dcd: (bits & 0x80) != 0,
            }
        }
        UsbChipFamily::ProlificHxn | UsbChipFamily::ProlificLegacy => ModemSignals {
            dtr,
            rts,
            cts: false,
            dsr: false,
            dcd: false,
            ri: false,
        },
    }
}
