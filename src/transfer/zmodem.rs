// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure-Rust, non-blocking ZMODEM (CRC-16 & CRC-32) file transfer engine:
//! - Streaming header & ZDLE subpacket parser (`ZHEX`, `ZBIN`, `ZBIN32`)
//! - `ZmodemDetector` for incoming auto-receive (`ZRQINIT`: `**\x18B00...`)
//! - `ZmodemSender` (single or multi-file batch, disk or memory backed, windowed streaming)
//! - `ZmodemReceiver` (single or multi-file batch, streams directly to disk or memory)

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use super::xmodem::crc16_xmodem;
use super::{sanitize_received_filename, TransferProgress, TransferProtocol, TransferStatus};

// --- Wire control bytes ---
pub const ZPAD: u8 = b'*';
pub const ZDLE: u8 = 0x18; // CAN
pub const ZBIN: u8 = b'A';
pub const ZHEX: u8 = b'B';
pub const ZBIN32: u8 = b'C';

const XON: u8 = 0x11;
const XOFF: u8 = 0x13;
const DLE: u8 = 0x10;

// --- Frame types ---
pub const ZRQINIT: u8 = 0;
pub const ZRINIT: u8 = 1;
pub const ZSINIT: u8 = 2;
pub const ZACK: u8 = 3;
pub const ZFILE: u8 = 4;
pub const ZSKIP: u8 = 5;
pub const ZNAK: u8 = 6;
pub const ZABORT: u8 = 7;
pub const ZFIN: u8 = 8;
pub const ZRPOS: u8 = 9;
pub const ZDATA: u8 = 10;
pub const ZEOF: u8 = 11;
pub const ZFERR: u8 = 12;
pub const ZCRC: u8 = 13;
pub const ZCHALLENGE: u8 = 14;
pub const ZCOMPL: u8 = 15;
pub const ZCAN: u8 = 16;
pub const ZFREECNT: u8 = 17;
pub const ZCOMMAND: u8 = 18;

// --- Subpacket terminators (following ZDLE) ---
pub const ZCRCE: u8 = b'h'; // CRC next, frame ends, header follows
pub const ZCRCG: u8 = b'i'; // CRC next, frame continues nonstop
pub const ZCRCQ: u8 = b'j'; // CRC next, frame continues, ZACK expected
pub const ZCRCW: u8 = b'k'; // CRC next, ZACK expected, end of frame
pub const ZRUB0: u8 = b'l'; // Translates to 0x7F
pub const ZRUB1: u8 = b'm'; // Translates to 0xFF

// --- ZRINIT capability flags (stored in header byte 3 = ZF0) ---
pub const CANFDX: u8 = 0x01; // Receiver can send and receive full duplex
pub const CANOVIO: u8 = 0x02; // Receiver can overlap disk and serial I/O
pub const CANBRK: u8 = 0x04; // Receiver can send break
pub const CANFC32: u8 = 0x20; // Receiver can use 32-bit Frame Check (CRC-32)
pub const ESCCTL: u8 = 0x40; // Receiver expects control chars to be escaped

/// Standard ZMODEM cancel sequence (8x CAN + 10x BS + NUL).
pub const ZMODEM_CANCEL_SEQ: &[u8] = &[
    ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08,
    0x08, 0x08, 0x00,
];

/// Standard ZMODEM ZRQINIT auto-start signature sent by `sz` (`**\x18B00`).
const ZRQINIT_SIG: &[u8] = b"**\x18B00";

const SUBPKT_SIZE: usize = 1024;
const STREAM_ACK_INTERVAL: u64 = 16 * 1024; // Send ZCRCQ every 16 KiB when streaming
const MAX_INFLIGHT_WINDOW: u64 = 32 * 1024; // Bound unacked bytes in serial TX queue
const MAX_BURST_PER_TICK: usize = 4 * 1024; // Emit at most 4 KiB per UI tick
const RETRY_INTERVAL: Duration = Duration::from_secs(3);
const OO_TIMEOUT: Duration = Duration::from_millis(400);
const MAX_RETRIES: usize = 15;
const MAX_SUBPKT_LEN: usize = 65536;

// --- CRC helpers ---

/// Standard IEEE 802.3 CRC-32 used by ZMODEM `ZBIN32` headers and 32-bit subpackets.
pub fn crc32_zmodem(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = crc32_update(crc, b);
    }
    !crc
}

#[inline]
fn crc32_update(mut crc: u32, byte: u8) -> u32 {
    crc ^= byte as u32;
    for _ in 0..8 {
        if (crc & 1) != 0 {
            crc = (crc >> 1) ^ 0xEDB8_8320;
        } else {
            crc >>= 1;
        }
    }
    crc
}

fn crc16_subpacket(payload: &[u8], frame_end: u8) -> u16 {
    let mut crc: u16 = 0;
    for &byte in payload.iter().chain(std::iter::once(&frame_end)) {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

fn crc32_subpacket(payload: &[u8], frame_end: u8) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in payload {
        crc = crc32_update(crc, b);
    }
    crc = crc32_update(crc, frame_end);
    !crc
}

// --- Auto-receive detector ---

/// Streaming detector for incoming ZMODEM auto-receive triggers (`sz` on the remote host).
#[derive(Debug, Default)]
pub struct ZmodemDetector {
    tail: Vec<u8>,
}

impl ZmodemDetector {
    pub fn feed(&mut self, bytes: &[u8]) -> bool {
        self.tail.extend_from_slice(bytes);
        let found = self
            .tail
            .windows(ZRQINIT_SIG.len())
            .any(|w| w == ZRQINIT_SIG);
        if self.tail.len() > 32 {
            let drain = self.tail.len() - 32;
            self.tail.drain(..drain);
        }
        found
    }

    pub fn reset(&mut self) {
        self.tail.clear();
    }
}

// --- Header & subpacket encoding ---

/// Encode a ZMODEM HEX header (e.g., `ZRQINIT`, `ZRINIT`, `ZRPOS`, `ZACK`, `ZFIN`) with CRC-16.
pub fn encode_zhex_header(frame_type: u8, flags: [u8; 4]) -> Vec<u8> {
    let raw = [frame_type, flags[0], flags[1], flags[2], flags[3]];
    let crc = crc16_xmodem(&raw);
    let mut out = Vec::with_capacity(21);
    out.extend_from_slice(&[ZPAD, ZPAD, ZDLE, ZHEX]);
    for b in raw {
        out.extend_from_slice(format!("{:02x}", b).as_bytes());
    }
    out.extend_from_slice(format!("{:04x}", crc).as_bytes());
    out.extend_from_slice(b"\r\n");
    if frame_type != ZFIN && frame_type != ZACK {
        out.push(XON);
    }
    out
}

/// Encode a ZMODEM binary header (`ZBIN` with CRC-16 or `ZBIN32` with CRC-32).
pub fn encode_zbin_header(
    frame_type: u8,
    data: [u8; 4],
    use_crc32: bool,
    escape_ctrl: bool,
) -> Vec<u8> {
    let raw = [frame_type, data[0], data[1], data[2], data[3]];
    let mut out = Vec::with_capacity(24);
    out.push(ZPAD);
    out.push(ZDLE);
    out.push(if use_crc32 { ZBIN32 } else { ZBIN });

    let mut last_sent = 0u8;
    for b in raw {
        zdle_push(&mut out, b, &mut last_sent, escape_ctrl);
    }
    if use_crc32 {
        let crc = crc32_zmodem(&raw);
        for b in crc.to_le_bytes() {
            zdle_push(&mut out, b, &mut last_sent, escape_ctrl);
        }
    } else {
        let crc = crc16_xmodem(&raw);
        for b in crc.to_be_bytes() {
            zdle_push(&mut out, b, &mut last_sent, escape_ctrl);
        }
    }
    out
}

/// Encode a ZMODEM data subpacket (`payload`, `ZDLE`, `frame_end`, ZDLE-encoded CRC-16 or CRC-32).
pub fn encode_subpacket(
    payload: &[u8],
    frame_end: u8,
    use_crc32: bool,
    escape_ctrl: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 16);
    let mut last_sent = 0u8;
    for &b in payload {
        zdle_push(&mut out, b, &mut last_sent, escape_ctrl);
    }
    out.push(ZDLE);
    out.push(frame_end);
    last_sent = frame_end;

    if use_crc32 {
        let crc = crc32_subpacket(payload, frame_end);
        for b in crc.to_le_bytes() {
            zdle_push(&mut out, b, &mut last_sent, escape_ctrl);
        }
    } else {
        let crc = crc16_subpacket(payload, frame_end);
        for b in crc.to_be_bytes() {
            zdle_push(&mut out, b, &mut last_sent, escape_ctrl);
        }
    }
    if frame_end == ZCRCW {
        out.push(XON);
    }
    out
}

#[inline]
fn zdle_push(out: &mut Vec<u8>, b: u8, last_sent: &mut u8, escape_ctrl: bool) {
    let must_escape = match b {
        ZDLE | DLE | XON | XOFF => true,
        0x90 | 0x91 | 0x93 => true, // High-bit DLE / XON / XOFF
        b'\r' | 0x8D if (*last_sent & 0x7F) == b'@' => true, // Prevent @-CR telnet escape
        _ if escape_ctrl && ((b & 0x7F) < 0x20 || b == 0x7F || b == 0xFF) => true,
        _ => false,
    };

    if must_escape {
        out.push(ZDLE);
        let enc = match b {
            0x7F => ZRUB0,
            0xFF => ZRUB1,
            _ => b ^ 0x40,
        };
        out.push(enc);
        *last_sent = enc;
    } else {
        out.push(b);
        *last_sent = b;
    }
}

#[inline]
fn is_ignored_flow_byte(b: u8) -> bool {
    matches!(b, XON | XOFF | 0x91 | 0x93)
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// --- Incremental wire parser ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderEncoding {
    Hex,
    Bin16,
    Bin32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZHeader {
    pub frame_type: u8,
    pub data: [u8; 4],
    pub encoding: HeaderEncoding,
}

impl ZHeader {
    pub fn position(&self) -> u32 {
        u32::from_le_bytes(self.data)
    }

    pub fn is_crc32(&self) -> bool {
        self.encoding == HeaderEncoding::Bin32
    }
}

#[derive(Debug)]
enum ParseEvent {
    Header(ZHeader),
    Subpacket { data: Vec<u8>, frame_end: u8 },
    BadHeader,
    BadSubpacket,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParserMode {
    HeaderIdle,
    HeaderSawPad,
    HeaderSawDle,
    HeaderHex,
    HeaderBin { crc32: bool },
    Subpacket { crc32: bool },
    SubpacketCrc { crc32: bool, frame_end: u8 },
}

#[derive(Debug)]
struct ZmodemParser {
    mode: ParserMode,
    can_count: usize,
    zdle_pending: bool,
    hex_digits: Vec<u8>,
    bin_bytes: Vec<u8>,
    subpkt_buf: Vec<u8>,
    crc_bytes: Vec<u8>,
}

impl Default for ZmodemParser {
    fn default() -> Self {
        Self {
            mode: ParserMode::HeaderIdle,
            can_count: 0,
            zdle_pending: false,
            hex_digits: Vec::with_capacity(14),
            bin_bytes: Vec::with_capacity(9),
            subpkt_buf: Vec::with_capacity(SUBPKT_SIZE + 16),
            crc_bytes: Vec::with_capacity(4),
        }
    }
}

impl ZmodemParser {
    fn expect_header(&mut self) {
        self.mode = ParserMode::HeaderIdle;
        self.zdle_pending = false;
        self.hex_digits.clear();
        self.bin_bytes.clear();
        self.subpkt_buf.clear();
        self.crc_bytes.clear();
    }

    fn expect_subpacket(&mut self, crc32: bool) {
        self.mode = ParserMode::Subpacket { crc32 };
        self.zdle_pending = false;
        self.subpkt_buf.clear();
        self.crc_bytes.clear();
    }

    /// Feed a single byte into the parser; returns an event when a header,
    /// subpacket, CRC error, or 5x CAN cancel completes.
    fn feed_byte(&mut self, b: u8) -> Option<ParseEvent> {
        // Track consecutive CAN/ZDLE anywhere on the wire (5x CAN = ZMODEM abort).
        if b == ZDLE {
            self.can_count += 1;
            if self.can_count >= 5 {
                self.can_count = 0;
                self.expect_header();
                return Some(ParseEvent::Cancel);
            }
        } else {
            self.can_count = 0;
        }

        match self.mode {
            ParserMode::HeaderIdle => {
                if b == ZPAD {
                    self.mode = ParserMode::HeaderSawPad;
                }
                None
            }
            ParserMode::HeaderSawPad => {
                if b == ZPAD {
                    None
                } else if b == ZDLE {
                    self.mode = ParserMode::HeaderSawDle;
                    None
                } else {
                    self.mode = ParserMode::HeaderIdle;
                    None
                }
            }
            ParserMode::HeaderSawDle => {
                if is_ignored_flow_byte(b) {
                    return None;
                }
                match b {
                    ZHEX => {
                        self.hex_digits.clear();
                        self.mode = ParserMode::HeaderHex;
                    }
                    ZBIN => {
                        self.bin_bytes.clear();
                        self.zdle_pending = false;
                        self.mode = ParserMode::HeaderBin { crc32: false };
                    }
                    ZBIN32 => {
                        self.bin_bytes.clear();
                        self.zdle_pending = false;
                        self.mode = ParserMode::HeaderBin { crc32: true };
                    }
                    ZPAD => {
                        self.mode = ParserMode::HeaderSawPad;
                    }
                    _ => {
                        self.mode = ParserMode::HeaderIdle;
                    }
                }
                None
            }
            ParserMode::HeaderHex => {
                if is_ignored_flow_byte(b) {
                    return None;
                }
                if let Some(nib) = hex_nibble(b) {
                    self.hex_digits.push(nib);
                    if self.hex_digits.len() == 14 {
                        let mut decoded = [0u8; 7];
                        for i in 0..7 {
                            decoded[i] = (self.hex_digits[i * 2] << 4) | self.hex_digits[i * 2 + 1];
                        }
                        self.hex_digits.clear();
                        self.mode = ParserMode::HeaderIdle;

                        let expected_crc = u16::from_be_bytes([decoded[5], decoded[6]]);
                        if crc16_xmodem(&decoded[..5]) == expected_crc {
                            return Some(ParseEvent::Header(ZHeader {
                                frame_type: decoded[0],
                                data: [decoded[1], decoded[2], decoded[3], decoded[4]],
                                encoding: HeaderEncoding::Hex,
                            }));
                        } else {
                            return Some(ParseEvent::BadHeader);
                        }
                    }
                    None
                } else {
                    self.hex_digits.clear();
                    self.mode = if b == ZPAD {
                        ParserMode::HeaderSawPad
                    } else {
                        ParserMode::HeaderIdle
                    };
                    Some(ParseEvent::BadHeader)
                }
            }
            ParserMode::HeaderBin { crc32 } => {
                if is_ignored_flow_byte(b) {
                    return None;
                }
                let val = if self.zdle_pending {
                    self.zdle_pending = false;
                    match decode_zdle_escaped(b) {
                        Some(v) => v,
                        None => {
                            self.expect_header();
                            return Some(ParseEvent::BadHeader);
                        }
                    }
                } else if b == ZDLE {
                    self.zdle_pending = true;
                    return None;
                } else {
                    b
                };

                self.bin_bytes.push(val);
                let needed = if crc32 { 9 } else { 7 };
                if self.bin_bytes.len() == needed {
                    let raw = [
                        self.bin_bytes[0],
                        self.bin_bytes[1],
                        self.bin_bytes[2],
                        self.bin_bytes[3],
                        self.bin_bytes[4],
                    ];
                    let ok = if crc32 {
                        let expected = u32::from_le_bytes([
                            self.bin_bytes[5],
                            self.bin_bytes[6],
                            self.bin_bytes[7],
                            self.bin_bytes[8],
                        ]);
                        crc32_zmodem(&raw) == expected
                    } else {
                        let expected = u16::from_be_bytes([self.bin_bytes[5], self.bin_bytes[6]]);
                        crc16_xmodem(&raw) == expected
                    };
                    self.bin_bytes.clear();
                    self.mode = ParserMode::HeaderIdle;

                    if ok {
                        return Some(ParseEvent::Header(ZHeader {
                            frame_type: raw[0],
                            data: [raw[1], raw[2], raw[3], raw[4]],
                            encoding: if crc32 {
                                HeaderEncoding::Bin32
                            } else {
                                HeaderEncoding::Bin16
                            },
                        }));
                    } else {
                        return Some(ParseEvent::BadHeader);
                    }
                }
                None
            }
            ParserMode::Subpacket { crc32 } => {
                if is_ignored_flow_byte(b) {
                    return None;
                }
                if self.zdle_pending {
                    self.zdle_pending = false;
                    match b {
                        ZCRCE | ZCRCG | ZCRCQ | ZCRCW => {
                            self.crc_bytes.clear();
                            self.mode = ParserMode::SubpacketCrc {
                                crc32,
                                frame_end: b,
                            };
                            return None;
                        }
                        _ => match decode_zdle_escaped(b) {
                            Some(v) => {
                                if self.subpkt_buf.len() >= MAX_SUBPKT_LEN {
                                    self.expect_header();
                                    return Some(ParseEvent::BadSubpacket);
                                }
                                self.subpkt_buf.push(v);
                            }
                            None => {
                                self.expect_header();
                                return Some(ParseEvent::BadSubpacket);
                            }
                        },
                    }
                } else if b == ZDLE {
                    self.zdle_pending = true;
                } else {
                    if self.subpkt_buf.len() >= MAX_SUBPKT_LEN {
                        self.expect_header();
                        return Some(ParseEvent::BadSubpacket);
                    }
                    self.subpkt_buf.push(b);
                }
                None
            }
            ParserMode::SubpacketCrc { crc32, frame_end } => {
                if is_ignored_flow_byte(b) {
                    return None;
                }
                let val = if self.zdle_pending {
                    self.zdle_pending = false;
                    match decode_zdle_escaped(b) {
                        Some(v) => v,
                        None => {
                            self.expect_header();
                            return Some(ParseEvent::BadSubpacket);
                        }
                    }
                } else if b == ZDLE {
                    self.zdle_pending = true;
                    return None;
                } else {
                    b
                };

                self.crc_bytes.push(val);
                let needed = if crc32 { 4 } else { 2 };
                if self.crc_bytes.len() == needed {
                    let ok = if crc32 {
                        let expected = u32::from_le_bytes([
                            self.crc_bytes[0],
                            self.crc_bytes[1],
                            self.crc_bytes[2],
                            self.crc_bytes[3],
                        ]);
                        crc32_subpacket(&self.subpkt_buf, frame_end) == expected
                    } else {
                        let expected = u16::from_be_bytes([self.crc_bytes[0], self.crc_bytes[1]]);
                        crc16_subpacket(&self.subpkt_buf, frame_end) == expected
                    };
                    self.crc_bytes.clear();
                    let data = std::mem::take(&mut self.subpkt_buf);

                    if ok {
                        // Next subpacket follows immediately for ZCRCG / ZCRCQ; otherwise expect header.
                        if matches!(frame_end, ZCRCG | ZCRCQ) {
                            self.mode = ParserMode::Subpacket { crc32 };
                        } else {
                            self.mode = ParserMode::HeaderIdle;
                        }
                        return Some(ParseEvent::Subpacket { data, frame_end });
                    } else {
                        self.mode = ParserMode::HeaderIdle;
                        return Some(ParseEvent::BadSubpacket);
                    }
                }
                None
            }
        }
    }
}

#[inline]
fn decode_zdle_escaped(b: u8) -> Option<u8> {
    match b {
        ZRUB0 => Some(0x7F),
        ZRUB1 => Some(0xFF),
        _ if (b & 0x60) == 0x40 => Some(b ^ 0x40),
        _ => None,
    }
}

// --- ZMODEM Sender ---

enum SendSource {
    Memory(Vec<u8>),
    Disk { path: PathBuf, file: Option<File> },
}

/// A file queued for transmission by `ZmodemSender` (either in-memory or streamed from disk).
pub struct ZmodemSendItem {
    pub filename: String,
    pub size: u64,
    pub mtime: Option<u64>,
    source: SendSource,
}

impl ZmodemSendItem {
    pub fn from_bytes(filename: impl Into<String>, data: Vec<u8>) -> Self {
        let size = data.len() as u64;
        Self {
            filename: filename.into(),
            size,
            mtime: None,
            source: SendSource::Memory(data),
        }
    }

    pub fn from_path(path: &Path) -> Result<Self, String> {
        let meta = fs::metadata(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file.bin")
            .to_string();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        Ok(Self {
            filename,
            size: meta.len(),
            mtime,
            source: SendSource::Disk {
                path: path.to_path_buf(),
                file: None,
            },
        })
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.size {
            return Ok(0);
        }
        match &mut self.source {
            SendSource::Memory(data) => {
                let start = offset as usize;
                if start >= data.len() {
                    return Ok(0);
                }
                let avail = (data.len() - start).min(buf.len());
                buf[..avail].copy_from_slice(&data[start..start + avail]);
                Ok(avail)
            }
            SendSource::Disk { path, file } => {
                if file.is_none() {
                    *file = Some(File::open(path)?);
                }
                let f = file.as_mut().unwrap();
                f.seek(SeekFrom::Start(offset))?;
                f.read(buf)
            }
        }
    }

    fn close_handle(&mut self) {
        if let SendSource::Disk { file, .. } = &mut self.source {
            *file = None;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZSendPhase {
    WaitRinit,
    WaitFilePos,
    SendingData,
    WaitWindowAck,
    WaitEofAck,
    WaitFin,
    Done,
}

/// Non-blocking ZMODEM sender (supports single and multi-file batches, CRC-16/CRC-32,
/// `ZRPOS` resume/retransmission, receiver buffer windowing, and paced streaming).
pub struct ZmodemSender {
    items: Vec<ZmodemSendItem>,
    current_idx: usize,
    phase: ZSendPhase,
    parser: ZmodemParser,
    use_crc32: bool,
    escape_ctrl: bool,
    peer_buflen: u16,
    offset: u64,
    acked_offset: u64,
    bytes_since_ack_req: u64,
    window_bytes_sent: u64,
    last_activity: Instant,
    wait_retries: usize,
    pub progress: TransferProgress,
}

impl ZmodemSender {
    pub fn new(items: Vec<ZmodemSendItem>) -> Self {
        let first_name = items
            .first()
            .map(|i| i.filename.clone())
            .unwrap_or_else(|| "empty".to_string());
        let first_size = items.first().map(|i| i.size as usize).unwrap_or(0);
        let status = if items.is_empty() {
            TransferStatus::Completed
        } else {
            TransferStatus::WaitingForPeer
        };
        let phase = if items.is_empty() {
            ZSendPhase::Done
        } else {
            ZSendPhase::WaitRinit
        };
        Self {
            items,
            current_idx: 0,
            phase,
            parser: ZmodemParser::default(),
            use_crc32: false,
            escape_ctrl: false,
            peer_buflen: 0,
            offset: 0,
            acked_offset: 0,
            bytes_since_ack_req: 0,
            window_bytes_sent: 0,
            last_activity: Instant::now(),
            wait_retries: 0,
            progress: TransferProgress {
                protocol: TransferProtocol::Zmodem,
                filename: first_name,
                bytes_transferred: 0,
                total_bytes: first_size,
                blocks: 0,
                retries: 0,
                status,
            },
        }
    }

    pub fn from_bytes(filename: String, data: Vec<u8>) -> Self {
        Self::new(vec![ZmodemSendItem::from_bytes(filename, data)])
    }

    pub fn from_paths(paths: &[PathBuf]) -> Result<Self, String> {
        let mut items = Vec::with_capacity(paths.len());
        for p in paths {
            items.push(ZmodemSendItem::from_path(p)?);
        }
        Ok(Self::new(items))
    }

    /// Initial bytes to trigger the remote receiver (`rz\r` + `ZRQINIT`).
    pub fn start_bytes(&self) -> Vec<u8> {
        if !self.is_active() {
            return Vec::new();
        }
        let mut out = b"rz\r".to_vec();
        out.extend_from_slice(&encode_zhex_header(ZRQINIT, [0, 0, 0, 0]));
        out
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.progress.status,
            TransferStatus::WaitingForPeer | TransferStatus::Running
        )
    }

    pub fn files_total(&self) -> usize {
        self.items.len()
    }

    pub fn cancel(&mut self) -> Vec<u8> {
        self.progress.status = TransferStatus::Cancelled;
        self.phase = ZSendPhase::Done;
        for item in &mut self.items {
            item.close_handle();
        }
        ZMODEM_CANCEL_SEQ.to_vec()
    }

    /// Periodic timer & paced-streaming hook: emits the next burst of data subpackets
    /// when streaming, or retries headers on timeout.
    pub fn poll_tx(&mut self, now: Instant) -> Vec<u8> {
        if !self.is_active() {
            return Vec::new();
        }
        let mut tx = Vec::new();

        if self.phase == ZSendPhase::SendingData {
            self.emit_data_burst(&mut tx);
            if !tx.is_empty() {
                self.last_activity = now;
                return tx;
            }
        }

        if now.duration_since(self.last_activity) >= RETRY_INTERVAL {
            self.last_activity = now;
            self.wait_retries += 1;
            self.progress.retries += 1;
            if self.wait_retries > MAX_RETRIES {
                self.progress.status =
                    TransferStatus::Failed("ZMODEM sender timed out".to_string());
                self.phase = ZSendPhase::Done;
                return ZMODEM_CANCEL_SEQ.to_vec();
            }
            match self.phase {
                ZSendPhase::WaitRinit => {
                    tx.extend_from_slice(&encode_zhex_header(ZRQINIT, [0, 0, 0, 0]));
                }
                ZSendPhase::WaitFilePos => {
                    self.send_zfile(&mut tx);
                }
                ZSendPhase::SendingData | ZSendPhase::WaitWindowAck => {
                    // Re-sync from last acknowledged position if peer stalled on an ACK.
                    self.offset = self.acked_offset;
                    self.window_bytes_sent = 0;
                    self.bytes_since_ack_req = 0;
                    self.send_zdata_header(&mut tx);
                    self.phase = ZSendPhase::SendingData;
                }
                ZSendPhase::WaitEofAck => {
                    let size = self.current_file_size() as u32;
                    tx.extend_from_slice(&encode_zbin_header(
                        ZEOF,
                        size.to_le_bytes(),
                        self.use_crc32,
                        self.escape_ctrl,
                    ));
                }
                ZSendPhase::WaitFin => {
                    tx.extend_from_slice(&encode_zhex_header(ZFIN, [0, 0, 0, 0]));
                }
                ZSendPhase::Done => {}
            }
        }

        tx
    }

    /// Feed bytes received from the remote ZMODEM receiver (`rz`).
    pub fn on_rx(&mut self, rx: &[u8]) -> Vec<u8> {
        let mut tx = Vec::new();
        if !rx.is_empty() {
            self.last_activity = Instant::now();
        }

        for &b in rx {
            if !self.is_active() {
                break;
            }
            let Some(ev) = self.parser.feed_byte(b) else {
                continue;
            };
            match ev {
                ParseEvent::Cancel => {
                    self.progress.status = TransferStatus::Cancelled;
                    self.phase = ZSendPhase::Done;
                    break;
                }
                ParseEvent::BadHeader | ParseEvent::BadSubpacket => {
                    // Wait for clean header or timeout retry
                }
                ParseEvent::Subpacket { .. } => {
                    self.parser.expect_header();
                }
                ParseEvent::Header(hdr) => {
                    self.wait_retries = 0;
                    self.handle_header(hdr, &mut tx);
                }
            }
        }

        tx
    }

    fn current_file_size(&self) -> u64 {
        self.items
            .get(self.current_idx)
            .map(|i| i.size)
            .unwrap_or(0)
    }

    fn handle_header(&mut self, hdr: ZHeader, tx: &mut Vec<u8>) {
        if matches!(hdr.frame_type, ZABORT | ZCAN | ZFERR) {
            self.progress.status = if hdr.frame_type == ZFERR {
                TransferStatus::Failed("Remote reported fatal file error (ZFERR)".into())
            } else {
                TransferStatus::Cancelled
            };
            self.phase = ZSendPhase::Done;
            return;
        }

        match self.phase {
            ZSendPhase::WaitRinit => match hdr.frame_type {
                ZRINIT => {
                    self.peer_buflen = u16::from_le_bytes([hdr.data[0], hdr.data[1]]);
                    let flags = hdr.data[3];
                    self.use_crc32 = (flags & CANFC32) != 0;
                    self.escape_ctrl = (flags & ESCCTL) != 0;
                    self.progress.status = TransferStatus::Running;
                    self.send_zfile(tx);
                    self.phase = ZSendPhase::WaitFilePos;
                }
                ZCHALLENGE => {
                    tx.extend_from_slice(&encode_zhex_header(ZACK, hdr.data));
                }
                ZNAK | ZRQINIT => {
                    tx.extend_from_slice(&encode_zhex_header(ZRQINIT, [0, 0, 0, 0]));
                }
                _ => {}
            },
            ZSendPhase::WaitFilePos => match hdr.frame_type {
                ZRPOS => {
                    let pos = hdr.position() as u64;
                    let size = self.current_file_size();
                    self.offset = pos.min(size);
                    self.acked_offset = self.offset;
                    self.bytes_since_ack_req = 0;
                    self.window_bytes_sent = 0;
                    self.progress.bytes_transferred = self.offset as usize;
                    if self.offset >= size {
                        tx.extend_from_slice(&encode_zbin_header(
                            ZEOF,
                            (size as u32).to_le_bytes(),
                            self.use_crc32,
                            self.escape_ctrl,
                        ));
                        self.phase = ZSendPhase::WaitEofAck;
                    } else {
                        self.send_zdata_header(tx);
                        self.phase = ZSendPhase::SendingData;
                        self.emit_data_burst(tx);
                    }
                }
                ZSKIP => {
                    self.advance_to_next_file(tx);
                }
                ZCRC => {
                    // Peer asked for file CRC; compute CRC-32 over file.
                    let crc = self.compute_current_file_crc32();
                    tx.extend_from_slice(&encode_zhex_header(ZCRC, crc.to_le_bytes()));
                }
                ZNAK | ZRINIT => {
                    self.progress.retries += 1;
                    self.send_zfile(tx);
                }
                _ => {}
            },
            ZSendPhase::SendingData | ZSendPhase::WaitWindowAck => match hdr.frame_type {
                ZACK => {
                    let pos = hdr.position() as u64;
                    if pos > self.acked_offset {
                        self.acked_offset = pos;
                    }
                    if self.phase == ZSendPhase::WaitWindowAck {
                        let size = self.current_file_size();
                        if self.offset >= size {
                            tx.extend_from_slice(&encode_zbin_header(
                                ZEOF,
                                (size as u32).to_le_bytes(),
                                self.use_crc32,
                                self.escape_ctrl,
                            ));
                            self.phase = ZSendPhase::WaitEofAck;
                        } else {
                            self.window_bytes_sent = 0;
                            self.send_zdata_header(tx);
                            self.phase = ZSendPhase::SendingData;
                            self.emit_data_burst(tx);
                        }
                    } else {
                        self.emit_data_burst(tx);
                    }
                }
                ZRPOS => {
                    let pos = (hdr.position() as u64).min(self.current_file_size());
                    self.progress.retries += 1;
                    self.offset = pos;
                    self.acked_offset = pos;
                    self.bytes_since_ack_req = 0;
                    self.window_bytes_sent = 0;
                    self.progress.bytes_transferred = pos as usize;
                    self.send_zdata_header(tx);
                    self.phase = ZSendPhase::SendingData;
                    self.emit_data_burst(tx);
                }
                ZSKIP => {
                    self.advance_to_next_file(tx);
                }
                _ => {}
            },
            ZSendPhase::WaitEofAck => match hdr.frame_type {
                ZRINIT => {
                    self.advance_to_next_file(tx);
                }
                ZRPOS => {
                    let pos = (hdr.position() as u64).min(self.current_file_size());
                    self.progress.retries += 1;
                    self.offset = pos;
                    self.acked_offset = pos;
                    self.bytes_since_ack_req = 0;
                    self.window_bytes_sent = 0;
                    self.send_zdata_header(tx);
                    self.phase = ZSendPhase::SendingData;
                    self.emit_data_burst(tx);
                }
                ZSKIP => {
                    self.advance_to_next_file(tx);
                }
                ZACK => {
                    // Late ZACK from trailing ZCRCQ; keep waiting for ZRINIT.
                }
                _ => {}
            },
            ZSendPhase::WaitFin => match hdr.frame_type {
                ZFIN => {
                    tx.extend_from_slice(b"OO");
                    self.progress.status = TransferStatus::Completed;
                    self.phase = ZSendPhase::Done;
                }
                ZRINIT => {
                    tx.extend_from_slice(&encode_zhex_header(ZFIN, [0, 0, 0, 0]));
                }
                _ => {}
            },
            ZSendPhase::Done => {}
        }
    }

    fn advance_to_next_file(&mut self, tx: &mut Vec<u8>) {
        if let Some(item) = self.items.get_mut(self.current_idx) {
            item.close_handle();
        }
        self.current_idx += 1;
        if self.current_idx < self.items.len() {
            let item = &self.items[self.current_idx];
            self.progress.filename = item.filename.clone();
            self.progress.bytes_transferred = 0;
            self.progress.total_bytes = item.size as usize;
            self.offset = 0;
            self.acked_offset = 0;
            self.bytes_since_ack_req = 0;
            self.window_bytes_sent = 0;
            self.send_zfile(tx);
            self.phase = ZSendPhase::WaitFilePos;
        } else {
            tx.extend_from_slice(&encode_zhex_header(ZFIN, [0, 0, 0, 0]));
            self.phase = ZSendPhase::WaitFin;
        }
    }

    fn send_zfile(&mut self, tx: &mut Vec<u8>) {
        let Some(item) = self.items.get(self.current_idx) else {
            return;
        };
        let files_left = self.items.len() - self.current_idx;
        let bytes_left: u64 = self.items[self.current_idx..].iter().map(|i| i.size).sum();
        let mtime = item.mtime.unwrap_or(0);

        // ZFILE header (ZF0 = 0 default conversion, ZF1..ZF3 = 0)
        tx.extend_from_slice(&encode_zbin_header(
            ZFILE,
            [0, 0, 0, 0],
            self.use_crc32,
            self.escape_ctrl,
        ));

        let mut payload = Vec::new();
        payload.extend_from_slice(item.filename.as_bytes());
        payload.push(0);
        let meta = format!(
            "{} {:o} 100644 0 {} {}",
            item.size, mtime, files_left, bytes_left
        );
        payload.extend_from_slice(meta.as_bytes());
        payload.push(0);

        tx.extend_from_slice(&encode_subpacket(
            &payload,
            ZCRCW,
            self.use_crc32,
            self.escape_ctrl,
        ));
    }

    fn send_zdata_header(&self, tx: &mut Vec<u8>) {
        tx.extend_from_slice(&encode_zbin_header(
            ZDATA,
            (self.offset as u32).to_le_bytes(),
            self.use_crc32,
            self.escape_ctrl,
        ));
    }

    fn emit_data_burst(&mut self, tx: &mut Vec<u8>) {
        if self.phase != ZSendPhase::SendingData {
            return;
        }
        let mut emitted = 0usize;
        let mut chunk_buf = [0u8; SUBPKT_SIZE];

        while emitted < MAX_BURST_PER_TICK && self.phase == ZSendPhase::SendingData {
            let size = self.current_file_size();
            if self.offset >= size {
                tx.extend_from_slice(&encode_zbin_header(
                    ZEOF,
                    (size as u32).to_le_bytes(),
                    self.use_crc32,
                    self.escape_ctrl,
                ));
                self.phase = ZSendPhase::WaitEofAck;
                break;
            }

            // Respect unbounded-channel backpressure in streaming mode.
            if self.peer_buflen == 0
                && self.offset.saturating_sub(self.acked_offset) >= MAX_INFLIGHT_WINDOW
            {
                break;
            }

            let mut max_chunk = SUBPKT_SIZE;
            if self.peer_buflen > 0 {
                let win_rem = (self.peer_buflen as u64).saturating_sub(self.window_bytes_sent);
                if win_rem == 0 {
                    self.phase = ZSendPhase::WaitWindowAck;
                    break;
                }
                max_chunk = max_chunk.min(win_rem as usize);
            }

            let read_res = self.items[self.current_idx]
                .read_at(self.offset, &mut chunk_buf[..max_chunk]);
            let n = match read_res {
                Ok(n) => n,
                Err(e) => {
                    self.progress.status = TransferStatus::Failed(format!("Read error: {}", e));
                    self.phase = ZSendPhase::Done;
                    tx.extend_from_slice(ZMODEM_CANCEL_SEQ);
                    break;
                }
            };
            if n == 0 {
                tx.extend_from_slice(&encode_zbin_header(
                    ZEOF,
                    (self.offset as u32).to_le_bytes(),
                    self.use_crc32,
                    self.escape_ctrl,
                ));
                self.phase = ZSendPhase::WaitEofAck;
                break;
            }

            self.offset += n as u64;
            self.window_bytes_sent += n as u64;
            self.bytes_since_ack_req += n as u64;
            emitted += n;
            self.progress.blocks += 1;
            self.progress.bytes_transferred = self.offset as usize;

            let is_eof = self.offset >= size;
            let hit_peer_win =
                self.peer_buflen > 0 && self.window_bytes_sent >= self.peer_buflen as u64;
            let need_stream_ack =
                self.peer_buflen == 0 && self.bytes_since_ack_req >= STREAM_ACK_INTERVAL;

            let frame_end = if is_eof {
                ZCRCE
            } else if hit_peer_win {
                ZCRCW
            } else if need_stream_ack {
                self.bytes_since_ack_req = 0;
                ZCRCQ
            } else {
                ZCRCG
            };

            tx.extend_from_slice(&encode_subpacket(
                &chunk_buf[..n],
                frame_end,
                self.use_crc32,
                self.escape_ctrl,
            ));

            if is_eof {
                tx.extend_from_slice(&encode_zbin_header(
                    ZEOF,
                    (size as u32).to_le_bytes(),
                    self.use_crc32,
                    self.escape_ctrl,
                ));
                self.phase = ZSendPhase::WaitEofAck;
            } else if hit_peer_win {
                self.phase = ZSendPhase::WaitWindowAck;
            }
        }
    }

    fn compute_current_file_crc32(&mut self) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        let mut pos = 0u64;
        let mut buf = [0u8; 4096];
        let size = self.current_file_size();
        while pos < size {
            match self.items[self.current_idx].read_at(pos, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    for &b in &buf[..n] {
                        crc = crc32_update(crc, b);
                    }
                    pos += n as u64;
                }
            }
        }
        !crc
    }
}

// --- ZMODEM Receiver ---

/// Metadata (and optional in-memory bytes) for a file received by `ZmodemReceiver`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZmodemReceivedFile {
    pub filename: String,
    pub path: Option<PathBuf>,
    pub bytes_written: u64,
    pub data: Vec<u8>,
    pub mtime: Option<u64>,
}

enum RecvSink {
    InMemory,
    Directory(PathBuf),
}

enum ActiveRecvFile {
    Memory(Vec<u8>),
    Disk { path: PathBuf, file: File },
}

impl ActiveRecvFile {
    fn write_at(&mut self, pos: u64, bytes: &[u8]) -> io::Result<()> {
        match self {
            ActiveRecvFile::Memory(buf) => {
                let p = pos as usize;
                if p == buf.len() {
                    buf.extend_from_slice(bytes);
                } else {
                    if p > buf.len() {
                        buf.resize(p, 0);
                    }
                    let end = p + bytes.len();
                    if end > buf.len() {
                        buf.resize(end, 0);
                    }
                    buf[p..end].copy_from_slice(bytes);
                }
                Ok(())
            }
            ActiveRecvFile::Disk { file, .. } => {
                file.seek(SeekFrom::Start(pos))?;
                file.write_all(bytes)
            }
        }
    }

    fn finish(self, final_len: u64) -> io::Result<(Option<PathBuf>, Vec<u8>)> {
        match self {
            ActiveRecvFile::Memory(mut buf) => {
                buf.truncate(final_len as usize);
                Ok((None, buf))
            }
            ActiveRecvFile::Disk { path, mut file } => {
                file.set_len(final_len)?;
                file.flush()?;
                Ok((Some(path), Vec::new()))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZRecvPhase {
    WaitHeader,
    WaitZsinitData,
    WaitZfileData,
    ReadingData { crc32: bool },
    WaitOverAndOut,
    Done,
}

/// Non-blocking ZMODEM receiver (supports CRC-16 & CRC-32, multi-file batches,
/// `ZRPOS` error recovery, and direct streaming to disk or memory).
pub struct ZmodemReceiver {
    sink: RecvSink,
    phase: ZRecvPhase,
    parser: ZmodemParser,
    current_filename: String,
    current_expected_size: Option<u64>,
    current_mtime: Option<u64>,
    current_file: Option<ActiveRecvFile>,
    current_pos: u64,
    completed_files: Vec<ZmodemReceivedFile>,
    files_received: usize,
    last_sent_header: Vec<u8>,
    last_activity: Instant,
    fin_sent_at: Option<Instant>,
    oo_count: usize,
    wait_retries: usize,
    pub progress: TransferProgress,
}

impl ZmodemReceiver {
    pub fn to_directory(dir: PathBuf) -> Self {
        Self::with_sink(RecvSink::Directory(dir))
    }

    pub fn in_memory() -> Self {
        Self::with_sink(RecvSink::InMemory)
    }

    fn with_sink(sink: RecvSink) -> Self {
        let init_hdr = Self::zrinit_header();
        Self {
            sink,
            phase: ZRecvPhase::WaitHeader,
            parser: ZmodemParser::default(),
            current_filename: String::new(),
            current_expected_size: None,
            current_mtime: None,
            current_file: None,
            current_pos: 0,
            completed_files: Vec::new(),
            files_received: 0,
            last_sent_header: init_hdr,
            last_activity: Instant::now(),
            fin_sent_at: None,
            oo_count: 0,
            wait_retries: 0,
            progress: TransferProgress {
                protocol: TransferProtocol::Zmodem,
                filename: "Waiting for ZMODEM sender…".to_string(),
                bytes_transferred: 0,
                total_bytes: 0,
                blocks: 0,
                retries: 0,
                status: TransferStatus::WaitingForPeer,
            },
        }
    }

    fn zrinit_header() -> Vec<u8> {
        // buflen = 0 (full streaming), ZF0 = CANFDX | CANOVIO | CANFC32
        encode_zhex_header(ZRINIT, [0, 0, 0, CANFDX | CANOVIO | CANFC32])
    }

    /// Initial `ZRINIT` header to kick off or answer a remote `sz` sender.
    pub fn start_bytes(&self) -> Vec<u8> {
        Self::zrinit_header()
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.progress.status,
            TransferStatus::WaitingForPeer | TransferStatus::Running
        )
    }

    pub fn files_received(&self) -> usize {
        self.files_received
    }

    /// Drain files that completed since the last call.
    pub fn take_completed_files(&mut self) -> Vec<ZmodemReceivedFile> {
        std::mem::take(&mut self.completed_files)
    }

    pub fn cancel(&mut self) -> Vec<u8> {
        self.current_file = None;
        self.progress.status = TransferStatus::Cancelled;
        self.phase = ZRecvPhase::Done;
        ZMODEM_CANCEL_SEQ.to_vec()
    }

    /// Periodic timer tick: completes `"OO"` grace window after `ZFIN`, or resends
    /// `ZRINIT` / `ZRPOS` on stall.
    pub fn poll_tick(&mut self, now: Instant) -> Vec<u8> {
        if !self.is_active() {
            return Vec::new();
        }
        if self.phase == ZRecvPhase::WaitOverAndOut {
            if let Some(t) = self.fin_sent_at {
                if now.duration_since(t) >= OO_TIMEOUT {
                    self.progress.status = TransferStatus::Completed;
                    self.phase = ZRecvPhase::Done;
                }
            }
            return Vec::new();
        }

        if now.duration_since(self.last_activity) >= RETRY_INTERVAL {
            self.last_activity = now;
            self.wait_retries += 1;
            self.progress.retries += 1;
            if self.wait_retries > MAX_RETRIES {
                self.current_file = None;
                self.progress.status =
                    TransferStatus::Failed("ZMODEM receiver timed out".to_string());
                self.phase = ZRecvPhase::Done;
                return ZMODEM_CANCEL_SEQ.to_vec();
            }
            if self.current_file.is_some() {
                let hdr = encode_zhex_header(ZRPOS, (self.current_pos as u32).to_le_bytes());
                self.last_sent_header = hdr.clone();
                self.parser.expect_header();
                self.phase = ZRecvPhase::WaitHeader;
                return hdr;
            } else {
                let hdr = Self::zrinit_header();
                self.last_sent_header = hdr.clone();
                self.parser.expect_header();
                self.phase = ZRecvPhase::WaitHeader;
                return hdr;
            }
        }
        Vec::new()
    }

    /// Feed bytes received from the remote ZMODEM sender (`sz`).
    pub fn on_rx(&mut self, rx: &[u8]) -> Vec<u8> {
        let mut tx = Vec::new();
        if !rx.is_empty() {
            self.last_activity = Instant::now();
        }

        for &b in rx {
            if !self.is_active() {
                break;
            }
            if self.phase == ZRecvPhase::WaitOverAndOut {
                if b == b'O' {
                    self.oo_count += 1;
                    if self.oo_count >= 2 {
                        self.progress.status = TransferStatus::Completed;
                        self.phase = ZRecvPhase::Done;
                        break;
                    }
                }
                continue;
            }

            let Some(ev) = self.parser.feed_byte(b) else {
                continue;
            };
            match ev {
                ParseEvent::Cancel => {
                    self.current_file = None;
                    self.progress.status = TransferStatus::Cancelled;
                    self.phase = ZRecvPhase::Done;
                    break;
                }
                ParseEvent::BadHeader => {
                    self.progress.retries += 1;
                    let hdr = if self.current_file.is_some() {
                        encode_zhex_header(ZRPOS, (self.current_pos as u32).to_le_bytes())
                    } else {
                        encode_zhex_header(ZNAK, [0, 0, 0, 0])
                    };
                    self.last_sent_header = hdr.clone();
                    tx.extend_from_slice(&hdr);
                }
                ParseEvent::BadSubpacket => {
                    self.progress.retries += 1;
                    self.phase = ZRecvPhase::WaitHeader;
                    self.parser.expect_header();
                    let hdr = if self.current_file.is_some() {
                        encode_zhex_header(ZRPOS, (self.current_pos as u32).to_le_bytes())
                    } else {
                        encode_zhex_header(ZNAK, [0, 0, 0, 0])
                    };
                    self.last_sent_header = hdr.clone();
                    tx.extend_from_slice(&hdr);
                }
                ParseEvent::Header(hdr) => {
                    self.wait_retries = 0;
                    self.handle_header(hdr, &mut tx);
                }
                ParseEvent::Subpacket { data, frame_end } => {
                    self.wait_retries = 0;
                    self.handle_subpacket(data, frame_end, &mut tx);
                }
            }
        }

        tx
    }

    fn handle_header(&mut self, hdr: ZHeader, tx: &mut Vec<u8>) {
        match hdr.frame_type {
            ZRQINIT => {
                let resp = Self::zrinit_header();
                self.last_sent_header = resp.clone();
                tx.extend_from_slice(&resp);
                self.phase = ZRecvPhase::WaitHeader;
            }
            ZSINIT => {
                self.parser.expect_subpacket(hdr.is_crc32());
                self.phase = ZRecvPhase::WaitZsinitData;
            }
            ZFILE => {
                self.parser.expect_subpacket(hdr.is_crc32());
                self.phase = ZRecvPhase::WaitZfileData;
            }
            ZDATA => {
                let pos = hdr.position() as u64;
                if self.current_file.is_none() {
                    let resp = Self::zrinit_header();
                    self.last_sent_header = resp.clone();
                    tx.extend_from_slice(&resp);
                    self.parser.expect_header();
                    self.phase = ZRecvPhase::WaitHeader;
                } else if pos != self.current_pos {
                    self.progress.retries += 1;
                    let resp =
                        encode_zhex_header(ZRPOS, (self.current_pos as u32).to_le_bytes());
                    self.last_sent_header = resp.clone();
                    tx.extend_from_slice(&resp);
                    self.parser.expect_header();
                    self.phase = ZRecvPhase::WaitHeader;
                } else {
                    self.parser.expect_subpacket(hdr.is_crc32());
                    self.phase = ZRecvPhase::ReadingData {
                        crc32: hdr.is_crc32(),
                    };
                }
            }
            ZEOF => {
                let eof_pos = hdr.position() as u64;
                if self.current_file.is_some() && eof_pos == self.current_pos {
                    self.finalize_current_file(tx);
                } else if self.current_file.is_some() {
                    // Out-of-sync ZEOF: request missing tail
                    let resp =
                        encode_zhex_header(ZRPOS, (self.current_pos as u32).to_le_bytes());
                    self.last_sent_header = resp.clone();
                    tx.extend_from_slice(&resp);
                } else {
                    let resp = Self::zrinit_header();
                    self.last_sent_header = resp.clone();
                    tx.extend_from_slice(&resp);
                }
                self.phase = ZRecvPhase::WaitHeader;
            }
            ZFIN => {
                let resp = encode_zhex_header(ZFIN, [0, 0, 0, 0]);
                self.last_sent_header = resp.clone();
                tx.extend_from_slice(&resp);
                self.fin_sent_at = Some(Instant::now());
                self.oo_count = 0;
                self.phase = ZRecvPhase::WaitOverAndOut;
            }
            ZABORT | ZCAN => {
                self.current_file = None;
                self.progress.status = TransferStatus::Cancelled;
                self.phase = ZRecvPhase::Done;
            }
            ZFREECNT => {
                let resp = encode_zhex_header(ZACK, 0u32.to_le_bytes());
                self.last_sent_header = resp.clone();
                tx.extend_from_slice(&resp);
            }
            ZNAK => {
                tx.extend_from_slice(&self.last_sent_header);
            }
            _ => {}
        }
    }

    fn handle_subpacket(&mut self, data: Vec<u8>, frame_end: u8, tx: &mut Vec<u8>) {
        match self.phase {
            ZRecvPhase::WaitZsinitData => {
                // Attention string ignored; ACK ZSINIT.
                let resp = encode_zhex_header(ZACK, [0, 0, 0, 0]);
                self.last_sent_header = resp.clone();
                tx.extend_from_slice(&resp);
                self.parser.expect_header();
                self.phase = ZRecvPhase::WaitHeader;
            }
            ZRecvPhase::WaitZfileData => {
                let (filename, size, mtime) = parse_zfile_info(&data);
                match self.open_recv_file(&filename) {
                    Ok(active) => {
                        self.current_filename = filename.clone();
                        self.current_expected_size = size;
                        self.current_mtime = mtime;
                        self.current_file = Some(active);
                        self.current_pos = 0;

                        self.progress.filename = filename;
                        self.progress.bytes_transferred = 0;
                        self.progress.total_bytes = size.unwrap_or(0) as usize;
                        self.progress.status = TransferStatus::Running;

                        let resp = encode_zhex_header(ZRPOS, 0u32.to_le_bytes());
                        self.last_sent_header = resp.clone();
                        tx.extend_from_slice(&resp);
                    }
                    Err(e) => {
                        self.progress.status =
                            TransferStatus::Failed(format!("Cannot create {}: {}", filename, e));
                        let resp = encode_zhex_header(ZFERR, [0, 0, 0, 0]);
                        tx.extend_from_slice(&resp);
                        self.phase = ZRecvPhase::Done;
                        return;
                    }
                }
                self.parser.expect_header();
                self.phase = ZRecvPhase::WaitHeader;
            }
            ZRecvPhase::ReadingData { .. } => {
                if let Some(ref mut active) = self.current_file {
                    if let Err(e) = active.write_at(self.current_pos, &data) {
                        self.current_file = None;
                        self.progress.status =
                            TransferStatus::Failed(format!("Disk write error: {}", e));
                        tx.extend_from_slice(&encode_zhex_header(ZFERR, [0, 0, 0, 0]));
                        self.phase = ZRecvPhase::Done;
                        return;
                    }
                    self.current_pos += data.len() as u64;
                    self.progress.blocks += 1;
                    self.progress.bytes_transferred = self.current_pos as usize;
                }

                match frame_end {
                    ZCRCG => {
                        // Stream continues nonstop; parser already stayed in Subpacket mode.
                    }
                    ZCRCQ => {
                        let resp =
                            encode_zhex_header(ZACK, (self.current_pos as u32).to_le_bytes());
                        self.last_sent_header = resp.clone();
                        tx.extend_from_slice(&resp);
                    }
                    ZCRCW => {
                        let resp =
                            encode_zhex_header(ZACK, (self.current_pos as u32).to_le_bytes());
                        self.last_sent_header = resp.clone();
                        tx.extend_from_slice(&resp);
                        self.phase = ZRecvPhase::WaitHeader;
                    }
                    ZCRCE => {
                        self.phase = ZRecvPhase::WaitHeader;
                    }
                    _ => {
                        self.phase = ZRecvPhase::WaitHeader;
                    }
                }
            }
            _ => {
                self.parser.expect_header();
                self.phase = ZRecvPhase::WaitHeader;
            }
        }
    }

    fn open_recv_file(&self, filename: &str) -> io::Result<ActiveRecvFile> {
        match &self.sink {
            RecvSink::InMemory => Ok(ActiveRecvFile::Memory(Vec::new())),
            RecvSink::Directory(dir) => {
                fs::create_dir_all(dir)?;
                let path = dir.join(filename);
                let file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&path)?;
                Ok(ActiveRecvFile::Disk { path, file })
            }
        }
    }

    fn finalize_current_file(&mut self, tx: &mut Vec<u8>) {
        if let Some(active) = self.current_file.take() {
            let final_len = self
                .current_expected_size
                .map(|sz| sz.min(self.current_pos))
                .unwrap_or(self.current_pos);
            match active.finish(final_len) {
                Ok((path, data)) => {
                    self.files_received += 1;
                    self.completed_files.push(ZmodemReceivedFile {
                        filename: std::mem::take(&mut self.current_filename),
                        path,
                        bytes_written: final_len,
                        data,
                        mtime: self.current_mtime.take(),
                    });
                    self.current_expected_size = None;
                    self.current_pos = 0;

                    let resp = Self::zrinit_header();
                    self.last_sent_header = resp.clone();
                    tx.extend_from_slice(&resp);
                }
                Err(e) => {
                    self.progress.status =
                        TransferStatus::Failed(format!("Failed finalizing file: {}", e));
                    tx.extend_from_slice(&encode_zhex_header(ZFERR, [0, 0, 0, 0]));
                    self.phase = ZRecvPhase::Done;
                }
            }
        }
    }
}

/// Parse ZMODEM `ZFILE` info subpacket: `"filename\0length mtime mode serial files bytes"`.
pub fn parse_zfile_info(payload: &[u8]) -> (String, Option<u64>, Option<u64>) {
    let nul1 = payload.iter().position(|&b| b == 0).unwrap_or(payload.len());
    let raw_name = String::from_utf8_lossy(&payload[..nul1]);
    let filename = sanitize_received_filename(&raw_name);

    if nul1 + 1 >= payload.len() {
        return (filename, None, None);
    }

    let rest = &payload[nul1 + 1..];
    let nul2 = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    let meta_str = String::from_utf8_lossy(&rest[..nul2]);
    let mut parts = meta_str.split_whitespace();
    let size = parts.next().and_then(|s| s.parse::<u64>().ok());
    let mtime = parts.next().and_then(|s| u64::from_str_radix(s, 8).ok());

    (filename, size, mtime)
}
