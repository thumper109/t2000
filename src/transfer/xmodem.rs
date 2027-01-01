// SPDX-License-Identifier: GPL-3.0-or-later

//! Non-blocking XMODEM (Checksum, CRC-16, 1K) and YMODEM batch send/receive
//! state machines designed to plug directly into T2000's serial session loop.

use std::time::{Duration, Instant};

use super::{sanitize_received_filename, TransferProgress, TransferProtocol, TransferStatus};

pub const SOH: u8 = 0x01; // 128-byte packet
pub const STX: u8 = 0x02; // 1024-byte packet (XMODEM-1K / YMODEM)
pub const EOT: u8 = 0x04; // End of transmission
pub const ACK: u8 = 0x06; // Acknowledge
pub const NAK: u8 = 0x15; // Negative acknowledge / Checksum mode initiation
pub const CAN: u8 = 0x18; // Cancel transfer
pub const CRC_REQ: u8 = b'C'; // CRC-16 mode initiation
pub const PAD: u8 = 0x1A; // CP/M EOF padding byte

const POLL_RETRY_INTERVAL: Duration = Duration::from_secs(3);
const MAX_WAIT_POLLS: usize = 20;
const MAX_DATA_RETRIES: usize = 10;

/// Standard XMODEM / YMODEM CRC-16-CCITT (polynomial 0x1021, init 0x0000).
pub fn crc16_xmodem(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &byte in data {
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

pub fn checksum8(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendPhase {
    WaitStart,
    YmodemHeaderSent,
    WaitYmodemDataStart,
    SendingData,
    EotSent,
    WaitYmodemEndStart,
    YmodemEndSent,
    Done,
}

/// Non-blocking XMODEM / YMODEM sender driven by incoming peer bytes (`ACK`/`NAK`/`C`/`CAN`).
pub struct XmodemSender {
    data: Vec<u8>,
    filename: String,
    use_1k: bool,
    use_crc: bool,
    ymodem: bool,
    block_num: u8,
    offset: usize,
    last_packet: Vec<u8>,
    phase: SendPhase,
    can_streak: usize,
    max_retries: usize,
    pub progress: TransferProgress,
}

impl XmodemSender {
    pub fn new(filename: String, data: Vec<u8>, protocol: TransferProtocol) -> Self {
        let (use_1k, use_crc, ymodem) = match protocol {
            TransferProtocol::XmodemChecksum => (false, false, false),
            TransferProtocol::XmodemCrc => (false, true, false),
            TransferProtocol::Xmodem1k => (true, true, false),
            TransferProtocol::Ymodem => (true, true, true),
            _ => (false, true, false),
        };
        let total_bytes = data.len();
        Self {
            data,
            filename: filename.clone(),
            use_1k,
            use_crc,
            ymodem,
            block_num: 1,
            offset: 0,
            last_packet: Vec::new(),
            phase: SendPhase::WaitStart,
            can_streak: 0,
            max_retries: MAX_DATA_RETRIES,
            progress: TransferProgress {
                protocol,
                filename,
                bytes_transferred: 0,
                total_bytes,
                blocks: 0,
                retries: 0,
                status: TransferStatus::WaitingForPeer,
            },
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.progress.status,
            TransferStatus::WaitingForPeer | TransferStatus::Running
        )
    }

    pub fn cancel(&mut self) -> Vec<u8> {
        self.progress.status = TransferStatus::Cancelled;
        self.phase = SendPhase::Done;
        vec![CAN, CAN, CAN, CAN, CAN]
    }

    /// Feed bytes received from the remote receiver; returns bytes to transmit back.
    pub fn on_rx(&mut self, rx: &[u8]) -> Vec<u8> {
        let mut tx = Vec::new();
        for &b in rx {
            if !self.is_active() {
                break;
            }
            if b == CAN {
                self.can_streak += 1;
                if self.can_streak >= 2 {
                    self.progress.status = TransferStatus::Cancelled;
                    self.phase = SendPhase::Done;
                    break;
                }
                continue;
            } else {
                self.can_streak = 0;
            }

            match self.phase {
                SendPhase::WaitStart => {
                    if b == CRC_REQ || b == NAK {
                        if b == CRC_REQ {
                            self.use_crc = true;
                        } else if !self.ymodem {
                            self.use_crc = false;
                        }
                        self.progress.status = TransferStatus::Running;
                        if self.ymodem {
                            let pkt = self.build_ymodem_header_packet();
                            self.last_packet = pkt.clone();
                            tx.extend_from_slice(&pkt);
                            self.phase = SendPhase::YmodemHeaderSent;
                        } else {
                            self.send_next_data_packet(&mut tx);
                        }
                    }
                }
                SendPhase::YmodemHeaderSent => match b {
                    ACK => {
                        self.phase = SendPhase::WaitYmodemDataStart;
                    }
                    NAK | CRC_REQ => self.retry_last(&mut tx),
                    _ => {}
                },
                SendPhase::WaitYmodemDataStart => {
                    if b == CRC_REQ || b == NAK {
                        self.send_next_data_packet(&mut tx);
                    }
                }
                SendPhase::SendingData => match b {
                    ACK => {
                        let pkt_payload = self.current_payload_len();
                        self.offset = (self.offset + pkt_payload).min(self.data.len());
                        self.progress.bytes_transferred = self.offset;
                        self.progress.blocks += 1;
                        self.block_num = self.block_num.wrapping_add(1);
                        if self.offset >= self.data.len() {
                            tx.push(EOT);
                            self.phase = SendPhase::EotSent;
                        } else {
                            self.send_next_data_packet(&mut tx);
                        }
                    }
                    NAK => self.retry_last(&mut tx),
                    _ => {}
                },
                SendPhase::EotSent => match b {
                    ACK => {
                        if self.ymodem {
                            // Standard YMODEM: wait for receiver's 'C' before sending empty batch terminator.
                            self.phase = SendPhase::WaitYmodemEndStart;
                        } else {
                            self.progress.status = TransferStatus::Completed;
                            self.phase = SendPhase::Done;
                        }
                    }
                    NAK => tx.push(EOT),
                    _ => {}
                },
                SendPhase::WaitYmodemEndStart => {
                    if b == CRC_REQ || b == NAK {
                        let end_pkt = build_packet(0, &[0u8; 128], false, true);
                        self.last_packet = end_pkt.clone();
                        tx.extend_from_slice(&end_pkt);
                        self.phase = SendPhase::YmodemEndSent;
                    }
                }
                SendPhase::YmodemEndSent => match b {
                    ACK => {
                        self.progress.status = TransferStatus::Completed;
                        self.phase = SendPhase::Done;
                    }
                    NAK | CRC_REQ => self.retry_last(&mut tx),
                    _ => {}
                },
                SendPhase::Done => {}
            }
        }
        tx
    }

    fn current_payload_len(&self) -> usize {
        if self.use_1k && (self.data.len() - self.offset) > 128 {
            1024
        } else {
            128
        }
    }

    fn send_next_data_packet(&mut self, tx: &mut Vec<u8>) {
        if self.offset >= self.data.len() {
            tx.push(EOT);
            self.phase = SendPhase::EotSent;
            return;
        }
        let use_1k_now = self.use_1k && (self.data.len() - self.offset) > 128;
        let block_size = if use_1k_now { 1024 } else { 128 };
        let mut payload = vec![PAD; block_size];
        let avail = (self.data.len() - self.offset).min(block_size);
        payload[..avail].copy_from_slice(&self.data[self.offset..self.offset + avail]);

        let pkt = build_packet(self.block_num, &payload, use_1k_now, self.use_crc);
        self.last_packet = pkt.clone();
        tx.extend_from_slice(&pkt);
        self.phase = SendPhase::SendingData;
    }

    fn build_ymodem_header_packet(&self) -> Vec<u8> {
        let mut payload = vec![0u8; 128];
        let mut meta = Vec::new();
        meta.extend_from_slice(self.filename.as_bytes());
        meta.push(0);
        meta.extend_from_slice(self.data.len().to_string().as_bytes());
        meta.push(0);
        let n = meta.len().min(payload.len());
        payload[..n].copy_from_slice(&meta[..n]);
        build_packet(0, &payload, false, true)
    }

    fn retry_last(&mut self, tx: &mut Vec<u8>) {
        self.progress.retries += 1;
        if self.progress.retries > self.max_retries {
            self.progress.status = TransferStatus::Failed("Too many retries".to_string());
            self.phase = SendPhase::Done;
            tx.extend_from_slice(&[CAN, CAN, CAN, CAN, CAN]);
        } else {
            tx.extend_from_slice(&self.last_packet);
        }
    }
}

/// Non-blocking XMODEM (Checksum / CRC-16 / 1K) receiver with periodic start re-polling.
pub struct XmodemReceiver {
    use_crc: bool,
    expected_block: u8,
    buf: Vec<u8>,
    last_activity: Instant,
    wait_polls: usize,
    can_streak: usize,
    pub received: Vec<u8>,
    pub progress: TransferProgress,
}

impl XmodemReceiver {
    pub fn new(filename: String, use_crc: bool) -> Self {
        Self {
            use_crc,
            expected_block: 1,
            buf: Vec::new(),
            last_activity: Instant::now(),
            wait_polls: 0,
            can_streak: 0,
            received: Vec::new(),
            progress: TransferProgress {
                protocol: if use_crc {
                    TransferProtocol::XmodemCrc
                } else {
                    TransferProtocol::XmodemChecksum
                },
                filename,
                bytes_transferred: 0,
                total_bytes: 0,
                blocks: 0,
                retries: 0,
                status: TransferStatus::WaitingForPeer,
            },
        }
    }

    /// Initial byte to kick off the sender (`'C'` for CRC-16 or `NAK` for checksum).
    pub fn start_bytes(&self) -> Vec<u8> {
        vec![if self.use_crc { CRC_REQ } else { NAK }]
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.progress.status,
            TransferStatus::WaitingForPeer | TransferStatus::Running
        )
    }

    pub fn cancel(&mut self) -> Vec<u8> {
        self.progress.status = TransferStatus::Cancelled;
        vec![CAN, CAN, CAN, CAN, CAN]
    }

    /// Periodic timer tick: re-polls `'C'`/`NAK` while waiting for the first block.
    pub fn poll_tick(&mut self, now: Instant) -> Vec<u8> {
        if !self.is_active() {
            return Vec::new();
        }
        if self.progress.status == TransferStatus::WaitingForPeer
            && now.duration_since(self.last_activity) >= POLL_RETRY_INTERVAL
        {
            self.last_activity = now;
            self.wait_polls += 1;
            if self.wait_polls > MAX_WAIT_POLLS {
                self.progress.status =
                    TransferStatus::Failed("Timed out waiting for XMODEM sender".to_string());
                return vec![CAN, CAN, CAN];
            }
            return self.start_bytes();
        }
        Vec::new()
    }

    pub fn on_rx(&mut self, rx: &[u8]) -> Vec<u8> {
        let mut tx = Vec::new();
        if !rx.is_empty() {
            self.last_activity = Instant::now();
        }
        self.buf.extend_from_slice(rx);

        while self.is_active() && !self.buf.is_empty() {
            match self.buf[0] {
                EOT => {
                    self.can_streak = 0;
                    self.buf.remove(0);
                    tx.push(ACK);
                    self.progress.status = TransferStatus::Completed;
                    break;
                }
                CAN => {
                    self.buf.remove(0);
                    self.can_streak += 1;
                    if self.can_streak >= 2 {
                        self.progress.status = TransferStatus::Cancelled;
                        break;
                    }
                }
                SOH | STX => {
                    self.can_streak = 0;
                    let payload_len = if self.buf[0] == STX { 1024 } else { 128 };
                    let check_len = if self.use_crc { 2 } else { 1 };
                    let frame_len = 3 + payload_len + check_len;
                    if self.buf.len() < frame_len {
                        break; // Wait for more bytes
                    }
                    let frame: Vec<u8> = self.buf.drain(..frame_len).collect();
                    let blk = frame[1];
                    let blk_inv = frame[2];
                    let payload = &frame[3..3 + payload_len];
                    let valid_check = if self.use_crc {
                        let expected = u16::from_be_bytes([
                            frame[3 + payload_len],
                            frame[3 + payload_len + 1],
                        ]);
                        crc16_xmodem(payload) == expected
                    } else {
                        checksum8(payload) == frame[3 + payload_len]
                    };

                    if blk.wrapping_add(blk_inv) == 0xFF && valid_check {
                        if blk == self.expected_block {
                            self.received.extend_from_slice(payload);
                            self.expected_block = self.expected_block.wrapping_add(1);
                            self.progress.blocks += 1;
                            self.progress.bytes_transferred = self.received.len();
                            self.progress.status = TransferStatus::Running;
                            tx.push(ACK);
                        } else if blk == self.expected_block.wrapping_sub(1) {
                            // Duplicate block; acknowledge cleanly
                            tx.push(ACK);
                        } else {
                            self.progress.status =
                                TransferStatus::Failed("Out-of-sequence XMODEM block".to_string());
                            tx.extend_from_slice(&[CAN, CAN, CAN, CAN, CAN]);
                        }
                    } else {
                        self.progress.retries += 1;
                        if self.progress.retries > MAX_DATA_RETRIES {
                            self.progress.status =
                                TransferStatus::Failed("Too many XMODEM checksum errors".into());
                            tx.extend_from_slice(&[CAN, CAN, CAN, CAN, CAN]);
                        } else {
                            tx.push(NAK);
                        }
                    }
                }
                _ => {
                    self.can_streak = 0;
                    // Discard framing noise byte
                    self.buf.remove(0);
                }
            }
        }
        tx
    }
}

/// A single file received during a YMODEM batch session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YmodemReceivedFile {
    pub filename: String,
    pub data: Vec<u8>,
    pub mtime: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum YmodemRecvPhase {
    WaitBatchHeader,
    ReceivingData,
    Done,
}

/// Non-blocking YMODEM batch receiver (CRC-16, 128B & 1024B blocks, exact file
/// size trimming from block 0, double-EOT handshake, multi-file batch support).
pub struct YmodemReceiver {
    phase: YmodemRecvPhase,
    buf: Vec<u8>,
    expected_block: u8,
    current_filename: String,
    current_expected_size: Option<usize>,
    current_mtime: Option<u64>,
    current_data: Vec<u8>,
    saw_first_eot: bool,
    completed_files: Vec<YmodemReceivedFile>,
    files_received: usize,
    last_activity: Instant,
    wait_polls: usize,
    can_streak: usize,
    pub progress: TransferProgress,
}

impl YmodemReceiver {
    pub fn new() -> Self {
        Self {
            phase: YmodemRecvPhase::WaitBatchHeader,
            buf: Vec::new(),
            expected_block: 1,
            current_filename: String::new(),
            current_expected_size: None,
            current_mtime: None,
            current_data: Vec::new(),
            saw_first_eot: false,
            completed_files: Vec::new(),
            files_received: 0,
            last_activity: Instant::now(),
            wait_polls: 0,
            can_streak: 0,
            progress: TransferProgress {
                protocol: TransferProtocol::Ymodem,
                filename: "Waiting for YMODEM sender…".to_string(),
                bytes_transferred: 0,
                total_bytes: 0,
                blocks: 0,
                retries: 0,
                status: TransferStatus::WaitingForPeer,
            },
        }
    }

    /// Initial `'C'` byte to kick off the remote YMODEM sender (`sb`).
    pub fn start_bytes(&self) -> Vec<u8> {
        vec![CRC_REQ]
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

    /// Drain files that have completed since the last call.
    pub fn take_completed_files(&mut self) -> Vec<YmodemReceivedFile> {
        std::mem::take(&mut self.completed_files)
    }

    pub fn cancel(&mut self) -> Vec<u8> {
        self.progress.status = TransferStatus::Cancelled;
        self.phase = YmodemRecvPhase::Done;
        vec![CAN, CAN, CAN, CAN, CAN]
    }

    /// Periodic timer tick: re-polls `'C'` while waiting for block 0 or re-requests on stall.
    pub fn poll_tick(&mut self, now: Instant) -> Vec<u8> {
        if !self.is_active() {
            return Vec::new();
        }
        match self.phase {
            YmodemRecvPhase::WaitBatchHeader => {
                if now.duration_since(self.last_activity) >= POLL_RETRY_INTERVAL {
                    self.last_activity = now;
                    self.wait_polls += 1;
                    if self.wait_polls > MAX_WAIT_POLLS {
                        self.progress.status = TransferStatus::Failed(
                            "Timed out waiting for YMODEM sender".to_string(),
                        );
                        self.phase = YmodemRecvPhase::Done;
                        return vec![CAN, CAN, CAN, CAN, CAN];
                    }
                    return vec![CRC_REQ];
                }
            }
            YmodemRecvPhase::ReceivingData => {
                if now.duration_since(self.last_activity) >= Duration::from_secs(10) {
                    self.last_activity = now;
                    self.progress.retries += 1;
                    if self.progress.retries > MAX_DATA_RETRIES {
                        self.progress.status =
                            TransferStatus::Failed("Timed out during YMODEM data phase".into());
                        self.phase = YmodemRecvPhase::Done;
                        return vec![CAN, CAN, CAN, CAN, CAN];
                    }
                    // If no data blocks received yet, re-send 'C'; otherwise NAK.
                    return vec![if self.current_data.is_empty() && self.expected_block == 1 {
                        CRC_REQ
                    } else {
                        NAK
                    }];
                }
            }
            YmodemRecvPhase::Done => {}
        }
        Vec::new()
    }

    pub fn on_rx(&mut self, rx: &[u8]) -> Vec<u8> {
        let mut tx = Vec::new();
        if !rx.is_empty() {
            self.last_activity = Instant::now();
        }
        self.buf.extend_from_slice(rx);

        while self.is_active() && !self.buf.is_empty() {
            match self.buf[0] {
                CAN => {
                    self.buf.remove(0);
                    self.can_streak += 1;
                    if self.can_streak >= 2 {
                        self.progress.status = TransferStatus::Cancelled;
                        self.phase = YmodemRecvPhase::Done;
                        break;
                    }
                }
                EOT => {
                    self.can_streak = 0;
                    self.buf.remove(0);
                    if self.phase == YmodemRecvPhase::ReceivingData {
                        if !self.saw_first_eot {
                            // Standard YMODEM double-EOT handshake: NAK first EOT, ACK second.
                            self.saw_first_eot = true;
                            tx.push(NAK);
                        } else {
                            self.finish_current_file();
                            tx.push(ACK);
                            tx.push(CRC_REQ);
                            self.phase = YmodemRecvPhase::WaitBatchHeader;
                            self.wait_polls = 0;
                        }
                    } else {
                        // Stray EOT while waiting for header
                        tx.push(ACK);
                    }
                }
                SOH | STX => {
                    self.can_streak = 0;
                    let payload_len = if self.buf[0] == STX { 1024 } else { 128 };
                    let frame_len = 3 + payload_len + 2; // YMODEM always uses 16-bit CRC
                    if self.buf.len() < frame_len {
                        break; // Wait for full packet
                    }
                    let frame: Vec<u8> = self.buf.drain(..frame_len).collect();
                    let blk = frame[1];
                    let blk_inv = frame[2];
                    let payload = &frame[3..3 + payload_len];
                    let expected_crc =
                        u16::from_be_bytes([frame[3 + payload_len], frame[3 + payload_len + 1]]);

                    if blk.wrapping_add(blk_inv) != 0xFF || crc16_xmodem(payload) != expected_crc {
                        self.progress.retries += 1;
                        if self.progress.retries > MAX_DATA_RETRIES {
                            self.progress.status =
                                TransferStatus::Failed("Too many YMODEM CRC errors".into());
                            self.phase = YmodemRecvPhase::Done;
                            tx.extend_from_slice(&[CAN, CAN, CAN, CAN, CAN]);
                            break;
                        }
                        tx.push(NAK);
                        continue;
                    }

                    match self.phase {
                        YmodemRecvPhase::WaitBatchHeader => {
                            if blk != 0 {
                                tx.push(NAK);
                                continue;
                            }
                            if payload[0] == 0 {
                                // Empty block 0 terminates the YMODEM batch cleanly.
                                tx.push(ACK);
                                self.progress.status = TransferStatus::Completed;
                                self.phase = YmodemRecvPhase::Done;
                                break;
                            }
                            let (name, size, mtime) = parse_ymodem_header_block(payload);
                            self.current_filename = name.clone();
                            self.current_expected_size = size;
                            self.current_mtime = mtime;
                            self.current_data = Vec::with_capacity(size.unwrap_or(0));
                            self.expected_block = 1;
                            self.saw_first_eot = false;
                            self.wait_polls = 0;

                            self.progress.filename = name;
                            self.progress.bytes_transferred = 0;
                            self.progress.total_bytes = size.unwrap_or(0);
                            self.progress.status = TransferStatus::Running;

                            tx.push(ACK);
                            tx.push(CRC_REQ);
                            self.phase = YmodemRecvPhase::ReceivingData;
                        }
                        YmodemRecvPhase::ReceivingData => {
                            if blk == 0 && self.expected_block == 1 && self.current_data.is_empty()
                            {
                                // Sender resent block 0 (missed our ACK+'C')
                                tx.push(ACK);
                                tx.push(CRC_REQ);
                            } else if blk == self.expected_block {
                                self.saw_first_eot = false;
                                if let Some(expected_sz) = self.current_expected_size {
                                    let rem = expected_sz.saturating_sub(self.current_data.len());
                                    let take = payload.len().min(rem);
                                    self.current_data.extend_from_slice(&payload[..take]);
                                } else {
                                    self.current_data.extend_from_slice(payload);
                                }
                                self.expected_block = self.expected_block.wrapping_add(1);
                                self.progress.blocks += 1;
                                self.progress.bytes_transferred = self.current_data.len();
                                tx.push(ACK);
                            } else if blk == self.expected_block.wrapping_sub(1) {
                                // Duplicate block
                                tx.push(ACK);
                            } else {
                                self.progress.status = TransferStatus::Failed(
                                    "Out-of-sequence YMODEM block".to_string(),
                                );
                                self.phase = YmodemRecvPhase::Done;
                                tx.extend_from_slice(&[CAN, CAN, CAN, CAN, CAN]);
                                break;
                            }
                        }
                        YmodemRecvPhase::Done => {}
                    }
                }
                _ => {
                    self.can_streak = 0;
                    self.buf.remove(0);
                }
            }
        }
        tx
    }

    fn finish_current_file(&mut self) {
        let mut data = std::mem::take(&mut self.current_data);
        if let Some(sz) = self.current_expected_size {
            data.truncate(sz);
        }
        let filename = std::mem::take(&mut self.current_filename);
        let mtime = self.current_mtime.take();
        self.current_expected_size = None;
        self.saw_first_eot = false;
        self.files_received += 1;
        self.completed_files.push(YmodemReceivedFile {
            filename,
            data,
            mtime,
        });
    }
}

impl Default for YmodemReceiver {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse YMODEM block 0 metadata: `"filename\0size mtime mode ..."`
pub fn parse_ymodem_header_block(payload: &[u8]) -> (String, Option<usize>, Option<u64>) {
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
    let size = parts.next().and_then(|s| s.parse::<usize>().ok());
    let mtime = parts.next().and_then(|s| u64::from_str_radix(s, 8).ok());

    (filename, size, mtime)
}

pub fn build_packet(block_num: u8, payload: &[u8], use_1k: bool, use_crc: bool) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(payload.len() + 5);
    pkt.push(if use_1k { STX } else { SOH });
    pkt.push(block_num);
    pkt.push(255u8.wrapping_sub(block_num));
    pkt.extend_from_slice(payload);
    if use_crc {
        let crc = crc16_xmodem(payload);
        pkt.extend_from_slice(&crc.to_be_bytes());
    } else {
        pkt.push(checksum8(payload));
    }
    pkt
}
