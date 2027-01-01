# T2000

A fast, cross-platform (**macOS** and **Linux**) **VT100 / VT220 / XTerm** terminal emulator written in **Rust**, purpose-built for **serial communications** (embedded hardware, network switches/routers, retro computers, and microcontroller consoles).

Licensed under the **GNU General Public License v3.0 or later** (`GPL-3.0-or-later`).

---

## Key Features

- **VT100 / VT220 / XTerm Emulation** (`src/terminal/`)
  - Full `vte` ANSI/DEC escape sequence parser (`CSI`, `OSC`, `ESC`, `DCS`).
  - 16 standard ANSI colors, 256-color indexed palette, and 24-bit TrueColor (`SGR 38;2`/`48;2`), bold, dim, italic, underline, blink, inverse, strikethrough.
  - DEC Special Graphics line-drawing character set (`ESC ( 0` / `ESC ( B`, `SO`/`SI`), DEC scrolling regions (`DECSTBM`), origin mode (`DECOM`), autowrap (`DECAWM`), cursor save/restore (`DECSC`/`DECRC`), alternate screen buffer (`?1049h`/`?1049l`), and VT220 function/editing/application cursor keys (`DECCKM`).
  - Configurable scrollback ring buffer, copy/paste, and crisp GPU-accelerated rendering via `eframe`/`egui`.
- **Serial-First Controls & Multi-Session Tabs** (`src/serial/`, `src/app.rs`)
  - Multiple simultaneous tabs — connect to several serial ports (or a built-in loopback test session) side-by-side.
  - Auto-discovery of macOS (`/dev/cu.*`) and Linux (`/dev/ttyUSB*`, `/dev/ttyACM*`, `/dev/ttyS*`) serial ports, **plus built-in driverless userspace USB-Serial support** via `nusb` (Prolific PL2303 / PL2303G-series `067b:23a3`/`23c3`/etc., Silicon Labs CP210x, and FTDI) so adapters work on macOS without installing DriverKit/kext drivers.
  - Full port configuration: standard and custom baud rates (`300`–`921600+`), data bits (`5`–`8`), parity (`None`/`Odd`/`Even`), stop bits (`1`/`2`), hardware (`RTS/CTS`) and software (`XON/XOFF`) flow control.
  - Live modem control line toggles (**DTR**, **RTS**), live input signal indicators (**CTS**, **DSR**, **DCD**, **RI**), **Send Break**, local echo, and independent RX/TX CR/LF translation.
  - Standard compact menu bar (**File**, **Connection**, **Terminal**, **Transfer**, **View**) designed to fit cleanly inside a default **80×25 VT220** window, plus VT size presets (`80×25`, `80×24`, `132×25`, etc.), a dedicated **Serial Setup** dialog, and a **View → Font** selector with Nerd Font support that automatically filters out proportional fonts.
  - Saved connection profiles persisted in the standard OS config directory (`~/Library/Application Support/org.t2000.t2000/profiles.json` on macOS, `~/.config/t2000/profiles.json` on Linux), including saved window layout (columns, rows, terminal font & size, Hex inspector state/height, and optional window position).
- **Session Logging & Hex / Raw Byte View** (`src/logging/`)
  - Capture session traffic to disk in Raw, Plain Text, or Timestamped format.
  - Toggleable live **Hex + ASCII** inspector showing RX/TX direction and exact wire bytes.
- **Classic Serial File Transfers** (`src/transfer/`)
  - **ASCII Send** with configurable per-line and per-character pacing delays and CR/LF translation (great for pasting configs into routers or classic machines without overflowing UART FIFOs).
  - **XMODEM** (Checksum, CRC-16, and 1K blocks) & **YMODEM** batch transfer engine.
  - **ZMODEM** auto-detection (`rz\r**B00...`) and frame/CRC-16/32 protocol module.

---

## Project Layout

```text
t2000/
├── Cargo.toml
├── LICENSE                    # GNU General Public License v3.0
├── README.md
├── src/
│   ├── main.rs                # Native GPU application entry point
│   ├── lib.rs                 # Library root for modular architecture & tests
│   ├── app.rs                 # Multi-tab GUI, standard menu bar, serial setup, font picker, hex pane, transfer & profile dialogs
│   ├── fonts.rs               # System monospace & Nerd Font discovery (filtering out proportional fonts)
│   ├── terminal/
│   │   ├── mod.rs             # VT100/VT220/XTerm state machine (vte Perform)
│   │   ├── cell.rs            # Cell, attributes, 16/256/RGB palette, DEC line-drawing
│   │   ├── grid.rs            # Scrollback ring buffer, alt screen, scroll regions
│   │   └── input.rs           # Keyboard & VT220/XTerm escape encoder
│   ├── serial/
│   │   ├── mod.rs             # SerialConfig, SerialSession, Loopback transport, Break/DTR/RTS
│   │   └── ports.rs           # Cross-platform macOS & Linux serial port enumeration
│   ├── config/
│   │   └── mod.rs             # Saved serial connection profiles
│   ├── logging/
│   │   └── mod.rs             # Session file capture & RX/TX hex ring buffer
│   └── transfer/
│       ├── mod.rs             # Transfer protocol abstractions & progress state
│       ├── ascii.rs           # Paced ASCII file sender
│       ├── xmodem.rs          # XMODEM (Checksum / CRC-16 / 1K) & YMODEM engine
│       └── zmodem.rs          # ZMODEM auto-receive detector & frame codec
└── tests/
    └── integration.rs         # VT100/VT220/XTerm, XMODEM, ASCII & profile tests
```

---

## Building & Running

Requires Rust 1.80+ (`cargo`).

### macOS

```bash
cargo build --release
cargo run --release
```

### Linux

Install system OpenGL/X11/Wayland development headers if not already present (e.g., on Debian/Ubuntu: `sudo apt install libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libgtk-3-dev`; on Fedora: `sudo dnf install libxkbcommon-devel gtk3-devel`). Make sure your user is in the `dialout` (Debian/Ubuntu/Fedora) or `uucp` (Arch) group to access `/dev/ttyUSB*` and `/dev/ttyACM*`.

```bash
cargo build --release
cargo run --release
```

### Running Tests

```bash
cargo test
```

---

## License

This program is free software: you can redistribute it and/or modify it under the terms of the **GNU General Public License** as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. See [LICENSE](LICENSE) for details.
