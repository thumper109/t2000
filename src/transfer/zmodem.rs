// SPDX-License-Identifier: GPL-3.0-or-later

//! ZMODEM frame constants, HEX header encoder, and incoming auto-download
//! (`ZRQINIT`: `**\x18B00...`) stream detector.

use super::xmodem::crc16_xmodem;

pub const ZPAD: u8 = b'*';
pub const ZDLE: u8 = 0x18;
pub const ZHEX: u8 = b'B';
pub const ZBIN: u8 = b'A';
pub const ZBIN32: u8 = b'C';

pub const ZRQINIT: u8 = 0;
pub const ZRINIT: u8 = 1;
pub const ZFIN: u8 = 8;

/// Standard ZMODEM ZRQINIT auto-start signature sent by `sz` (`**\x18B00`).
const ZRQINIT_SIG: &[u8] = b"**\x18B00";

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

/// Encode a ZMODEM HEX header (e.g., `ZRQINIT`, `ZRINIT`, `ZFIN`) with CRC-16.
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
    if frame_type != ZFIN {
        out.push(0x11); // XON
    }
    out
}
