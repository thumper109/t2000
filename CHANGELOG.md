# Changelog

All notable changes to T2000 are documented in this file.

## [0.1.0-alpha.1] - 2027-01-01

First public alpha preview for community testing and feedback!

### Added
- **VT100 / VT220 / XTerm Emulation**: `vte`-based ANSI/DEC parser supporting 16/256/TrueColor SGR attributes, DEC Special Graphics line drawing, scrolling regions (`DECSTBM`), origin/autowrap modes, cursor save/restore, alternate screen buffer, VT220 function/editing/application cursor keys, and configurable scrollback.
- **Cross-Platform Serial & Driverless USB-Serial**:
  - Native serial port discovery on macOS (`/dev/cu.*`) and Linux (`/dev/ttyUSB*`, `/dev/ttyACM*`, `/dev/ttyS*`), plus a built-in Loopback test mode.
  - Built-in userspace USB-Serial driver via `nusb` (Prolific PL2303/PL2303G, Silicon Labs CP210x, FTDI) for macOS without DriverKit/kext drivers.
  - Full framing controls (standard & custom baud rates, 5–8 data bits, parity, stop bits, RTS/CTS & XON/XOFF flow control), live DTR/RTS toggles, CTS/DSR/DCD/RI indicators, and Send Break.
- **File Transfers**:
  - Paced **ASCII Send** (per-line and per-character delays + CR/LF translation).
  - **XMODEM** (Checksum, CRC-16, 1K) send & receive with retry re-polling.
  - **YMODEM** batch send & receive (block-0 filename/size metadata, exact length trimming, double-EOT handshake).
  - **ZMODEM** send & receive (pure Rust, CRC-16 & CRC-32, multi-file batches, disk streaming, `ZRPOS` recovery, and automatic `ZRQINIT` auto-receive into a configurable download folder).
- **Diagnostics & Ergonomics**:
  - Multi-tab sessions, saved connection profiles with window layout & font persistence, monospace/Nerd Font picker (filtering out proportional fonts), session logging (Raw / Timestamped), live Hex + ASCII RX/TX inspector, and **Help → About T2000** dialog with one-click build info copy.

### What We'd Love Tested (Alpha Feedback)
- Real retro computers, single-board computers (Z80/6502/68000/RC2014/Amiga/etc.), serial consoles, and dial-up/Wi-Fi modems / BBSes.
- USB-to-serial adapters (PL2303, CP210x, FTDI, CH340) across macOS and Linux, especially flow control (RTS/CTS and XON/XOFF) and custom baud rates.
- XMODEM, YMODEM, and ZMODEM transfers (including auto-receive) against `lrzsz`, retro terminal software, and embedded bootloaders.
- VT100/VT220 screen formatting, line-drawing characters, and keyboard mapping (Backspace/Delete, function keys, arrow keys).

### Reporting Issues
Open an issue at <https://github.com/thumper109/t2000/issues> and include:
- The output of **Help → About T2000 → Copy Build Info**
- Your OS, serial adapter chipset, baud/framing settings, and target retro machine/software
- Steps to reproduce (and a Raw session log or Hex inspector snippet if helpful)
