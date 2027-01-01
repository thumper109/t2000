// SPDX-License-Identifier: GPL-3.0-or-later

//! Serial file transfer engines: ASCII paced send, XMODEM (Checksum / CRC-16 / 1K),
//! YMODEM batch, and ZMODEM header/auto-receive detection.

pub mod ascii;
pub mod xmodem;
pub mod zmodem;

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
