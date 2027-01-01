// SPDX-License-Identifier: GPL-3.0-or-later

//! Serial file transfer engines: ASCII paced send, XMODEM (Checksum / CRC-16 / 1K),
//! YMODEM batch send & receive, and ZMODEM send & receive (with auto-receive detection).

pub mod ascii;
pub mod xmodem;
pub mod zmodem;

use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferProtocol {
    AsciiSend,
    XmodemChecksum,
    XmodemCrc,
    Xmodem1k,
    Ymodem,
    Zmodem,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferStatus {
    Idle,
    WaitingForPeer,
    Running,
    Completed,
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct TransferProgress {
    pub protocol: TransferProtocol,
    pub filename: String,
    pub bytes_transferred: usize,
    pub total_bytes: usize,
    pub blocks: usize,
    pub retries: usize,
    pub status: TransferStatus,
}

impl TransferProgress {
    pub fn fraction(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            (self.bytes_transferred as f32 / self.total_bytes as f32).clamp(0.0, 1.0)
        }
    }
}

/// Sanitize a remote-supplied filename (from YMODEM block 0 or ZMODEM `ZFILE`)
/// so it cannot escape the target download directory or contain control bytes.
pub fn sanitize_received_filename(raw: &str) -> String {
    let trimmed = raw.trim_matches(|c: char| c == '\0' || c.is_control() || c.is_whitespace());
    // Strip both POSIX and Windows directory prefixes.
    let base = trimmed
        .rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|&c| c != '\0' && !c.is_control())
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return "received.bin".to_string();
    }
    // Also double-check with std::path::Path::file_name
    Path::new(cleaned)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .unwrap_or("received.bin")
        .to_string()
}
