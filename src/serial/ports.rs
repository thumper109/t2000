// SPDX-License-Identifier: GPL-3.0-or-later

//! Cross-platform serial port enumeration for macOS and Linux, combining native
//! OS serial devices (`/dev/cu.*`, `/dev/ttyUSB*`, `/dev/ttyACM*`) with direct
//! userspace USB-serial adapters (Prolific PL2303/PL2303G, CP210x, FTDI).

use serialport::{SerialPortInfo, SerialPortType};

use super::usb;

#[derive(Debug, Clone)]
pub struct DiscoveredPort {
    pub path: String,
    pub label: String,
    pub is_usb: bool,
}

/// Enumerate available serial ports on macOS and Linux.
///
/// - On macOS, `/dev/cu.*` (callout) devices are preferred over `/dev/tty.*`.
/// - Also scans USB directly via `nusb` so USB-serial adapters without a kernel/DriverKit
///   driver (e.g. Prolific PL2303GC/GT `067b:23a3` / `067b:23c3` on macOS) appear and work
///   out of the box.
pub fn list_serial_ports() -> Vec<DiscoveredPort> {
    let raw = serialport::available_ports().unwrap_or_default();
    let mut existing_usb_serials: Vec<String> = Vec::new();

    let mut ports: Vec<DiscoveredPort> = raw
        .into_iter()
        .filter(|p| {
            #[cfg(target_os = "macos")]
            {
                !p.port_name.starts_with("/dev/tty.")
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = p;
                true
            }
        })
        .map(|info| {
            if let SerialPortType::UsbPort(ref usb_info) = info.port_type {
                if let Some(ref sn) = usb_info.serial_number {
                    let trimmed = sn.trim();
                    if !trimmed.is_empty() {
                        existing_usb_serials.push(trimmed.to_string());
                    }
                }
            }
            format_port(info)
        })
        .collect();

    // Append driverless USB-serial adapters (Prolific PL2303/G, CP210x, FTDI)
    ports.extend(usb::list_usb_serial_ports(&existing_usb_serials));

    // Sort USB serial adapters first, then alphabetically by label/path.
    ports.sort_by(|a, b| b.is_usb.cmp(&a.is_usb).then_with(|| a.label.cmp(&b.label)));
    ports
}

fn format_port(info: SerialPortInfo) -> DiscoveredPort {
    let path = info.port_name;
    match info.port_type {
        SerialPortType::UsbPort(usb_info) => {
            let mut desc = Vec::new();
            if let Some(m) = usb_info.manufacturer.filter(|s| !s.trim().is_empty()) {
                desc.push(m);
            }
            if let Some(p) = usb_info.product.filter(|s| !s.trim().is_empty()) {
                desc.push(p);
            }
            let suffix = if desc.is_empty() {
                format!("USB {:04x}:{:04x}", usb_info.vid, usb_info.pid)
            } else {
                desc.join(" ")
            };
            DiscoveredPort {
                label: format!("{} ({})", path, suffix),
                path,
                is_usb: true,
            }
        }
        SerialPortType::PciPort => DiscoveredPort {
            label: format!("{} (PCI)", path),
            path,
            is_usb: false,
        },
        SerialPortType::BluetoothPort => DiscoveredPort {
            label: format!("{} (Bluetooth)", path),
            path,
            is_usb: false,
        },
        SerialPortType::Unknown => DiscoveredPort {
            label: path.clone(),
            path,
            is_usb: false,
        },
    }
}
