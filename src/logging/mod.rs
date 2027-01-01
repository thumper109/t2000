// SPDX-License-Identifier: GPL-3.0-or-later

//! Session logging (raw, plain text, or timestamped) and a bounded RX/TX
//! byte ring buffer for the live Hex / ASCII inspector pane.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use chrono::Local;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Raw,
    Timestamped,
}

pub struct SessionLogger {
    path: PathBuf,
    format: LogFormat,
    writer: BufWriter<File>,
    at_line_start: bool,
}

impl SessionLogger {
    pub fn start(path: &Path, format: LogFormat) -> Result<Self, String> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("Failed to open log {}: {}", path.display(), e))?;
        Ok(Self {
            path: path.to_path_buf(),
            format,
            writer: BufWriter::new(file),
            at_line_start: true,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write_rx(&mut self, bytes: &[u8]) {
        match self.format {
            LogFormat::Raw => {
                let _ = self.writer.write_all(bytes);
            }
            LogFormat::Timestamped => {
                for &b in bytes {
                    if self.at_line_start {
                        let ts = Local::now().format("[%Y-%m-%d %H:%M:%S%.3f] ");
                        let _ = write!(self.writer, "{}", ts);
                        self.at_line_start = false;
                    }
                    let _ = self.writer.write_all(&[b]);
                    if b == b'\n' {
                        self.at_line_start = true;
                    }
                }
            }
        }
        let _ = self.writer.flush();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Rx,
    Tx,
}

#[derive(Debug, Clone)]
pub struct HexChunk {
    pub direction: Direction,
    pub timestamp: String,
    pub bytes: Vec<u8>,
}

/// Bounded history of recent RX/TX wire bytes for the Hex/ASCII inspector.
pub struct HexInspector {
    chunks: VecDeque<HexChunk>,
    max_chunks: usize,
}

impl HexInspector {
    pub fn new(max_chunks: usize) -> Self {
        Self {
            chunks: VecDeque::with_capacity(max_chunks.min(256)),
            max_chunks,
        }
    }

    pub fn record(&mut self, direction: Direction, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // Split large buffers into 16-byte display rows
        let ts = Local::now().format("%H:%M:%S%.3f").to_string();
        for slice in bytes.chunks(16) {
            if self.chunks.len() >= self.max_chunks {
                self.chunks.pop_front();
            }
            self.chunks.push_back(HexChunk {
                direction,
                timestamp: ts.clone(),
                bytes: slice.to_vec(),
            });
        }
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
    }

    pub fn chunks(&self) -> &VecDeque<HexChunk> {
        &self.chunks
    }

    /// Format a single `HexChunk` as a canonical `HH:MM:SS.mmm RX | 48 65 6C ... | Hel...` line.
    pub fn format_chunk(chunk: &HexChunk) -> String {
        let dir = match chunk.direction {
            Direction::Rx => "RX",
            Direction::Tx => "TX",
        };
        let mut hex = String::with_capacity(48);
        let mut ascii = String::with_capacity(16);
        for i in 0..16 {
            if i < chunk.bytes.len() {
                let b = chunk.bytes[i];
                hex.push_str(&format!("{:02X} ", b));
                ascii.push(if (0x20..=0x7E).contains(&b) {
                    b as char
                } else {
                    '.'
                });
            } else {
                hex.push_str("   ");
                ascii.push(' ');
            }
            if i == 7 {
                hex.push(' ');
            }
        }
        format!("{} {} | {}| {}", chunk.timestamp, dir, hex, ascii)
    }
}
