// SPDX-License-Identifier: GPL-3.0-or-later

//! Paced ASCII file sender with configurable character/line delays and newline
//! translation so slow UARTs and retro computers do not drop characters.

use std::time::{Duration, Instant};

use crate::terminal::input::NewlineMode;

use super::{TransferProgress, TransferProtocol, TransferStatus};

#[derive(Debug, Clone)]
pub struct AsciiSendOptions {
    pub char_delay_ms: u64,
    pub line_delay_ms: u64,
    pub newline_mode: NewlineMode,
}

impl Default for AsciiSendOptions {
    fn default() -> Self {
        Self {
            char_delay_ms: 0,
            line_delay_ms: 10,
            newline_mode: NewlineMode::Cr,
        }
    }
}

pub struct AsciiSender {
    payload: Vec<u8>,
    cursor: usize,
    opts: AsciiSendOptions,
    next_send_at: Instant,
    pub progress: TransferProgress,
}

impl AsciiSender {
    pub fn new(filename: String, raw: &[u8], opts: AsciiSendOptions) -> Self {
        let payload = normalize_ascii_newlines(raw, opts.newline_mode);
        let total = payload.len();
        Self {
            payload,
            cursor: 0,
            opts,
            next_send_at: Instant::now(),
            progress: TransferProgress {
                protocol: TransferProtocol::AsciiSend,
                filename,
                bytes_transferred: 0,
                total_bytes: total,
                blocks: 0,
                retries: 0,
                status: TransferStatus::Running,
            },
        }
    }

    pub fn cancel(&mut self) {
        self.progress.status = TransferStatus::Cancelled;
    }

    pub fn is_active(&self) -> bool {
        matches!(self.progress.status, TransferStatus::Running)
    }

    /// Poll for the next chunk ready to transmit over the serial port.
    pub fn poll_tx(&mut self, now: Instant) -> Vec<u8> {
        if !self.is_active() || now < self.next_send_at {
            return Vec::new();
        }
        if self.cursor >= self.payload.len() {
            self.progress.status = TransferStatus::Completed;
            return Vec::new();
        }

        let mut chunk = Vec::new();
        if self.opts.char_delay_ms > 0 {
            let b = self.payload[self.cursor];
            self.cursor += 1;
            chunk.push(b);
            let extra = if b == b'\r' || b == b'\n' {
                self.opts.line_delay_ms
            } else {
                0
            };
            self.next_send_at = now + Duration::from_millis(self.opts.char_delay_ms + extra);
        } else {
            // Send up to end of line (or 256 bytes max) per tick
            let start = self.cursor;
            let limit = (start + 256).min(self.payload.len());
            while self.cursor < limit {
                let b = self.payload[self.cursor];
                self.cursor += 1;
                chunk.push(b);
                if b == b'\n' || b == b'\r' {
                    if self.opts.line_delay_ms > 0 {
                        self.next_send_at = now + Duration::from_millis(self.opts.line_delay_ms);
                        break;
                    }
                }
            }
        }

        self.progress.bytes_transferred = self.cursor;
        if self.cursor >= self.payload.len() {
            self.progress.status = TransferStatus::Completed;
        }
        chunk
    }
}

pub fn normalize_ascii_newlines(raw: &[u8], mode: NewlineMode) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b == b'\r' {
            if i + 1 < raw.len() && raw[i + 1] == b'\n' {
                i += 1;
            }
            push_nl(&mut out, mode);
        } else if b == b'\n' {
            push_nl(&mut out, mode);
        } else {
            out.push(b);
        }
        i += 1;
    }
    out
}

fn push_nl(out: &mut Vec<u8>, mode: NewlineMode) {
    match mode {
        NewlineMode::Cr => out.push(b'\r'),
        NewlineMode::Lf => out.push(b'\n'),
        NewlineMode::CrLf => out.extend_from_slice(b"\r\n"),
    }
}
