// SPDX-License-Identifier: GPL-3.0-or-later

//! Saved serial connection profiles stored in the platform config directory.

use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::serial::SerialConfig;
use crate::terminal::input::{BackspaceMode, NewlineMode};

/// Standard VT220 default terminal width in columns.
pub const DEFAULT_TERM_COLS: usize = 80;
/// Standard VT220 default terminal height in rows.
pub const DEFAULT_TERM_ROWS: usize = 25;
/// Default monospace terminal font size in points.
pub const DEFAULT_FONT_SIZE: f32 = 14.0;
/// Default height of the optional hex inspector drawer in logical pixels.
pub const DEFAULT_HEX_HEIGHT: f32 = 160.0;

fn default_cols() -> usize {
    DEFAULT_TERM_COLS
}

fn default_rows() -> usize {
    DEFAULT_TERM_ROWS
}

fn default_font_size() -> f32 {
    DEFAULT_FONT_SIZE
}

fn default_hex_height() -> f32 {
    DEFAULT_HEX_HEIGHT
}

/// Saved terminal and window geometry associated with a connection profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowLayout {
    #[serde(default = "default_cols")]
    pub cols: usize,
    #[serde(default = "default_rows")]
    pub rows: usize,
    #[serde(default = "default_font_size")]
    pub font_size: f32,
    #[serde(default)]
    pub font_name: Option<String>,
    #[serde(default)]
    pub font_path: Option<String>,
    #[serde(default)]
    pub font_face_index: u32,
    #[serde(default)]
    pub show_hex: bool,
    #[serde(default = "default_hex_height")]
    pub hex_height: f32,
    #[serde(default)]
    pub window_pos: Option<[f32; 2]>,
}

impl Default for WindowLayout {
    fn default() -> Self {
        Self {
            cols: DEFAULT_TERM_COLS,
            rows: DEFAULT_TERM_ROWS,
            font_size: DEFAULT_FONT_SIZE,
            font_name: None,
            font_path: None,
            font_face_index: 0,
            show_hex: false,
            hex_height: DEFAULT_HEX_HEIGHT,
            window_pos: None,
        }
    }
}

impl WindowLayout {
    /// Return a sanitized copy with clamped dimensions and font size.
    pub fn sanitized(&self) -> Self {
        Self {
            cols: self.cols.clamp(20, 320),
            rows: self.rows.clamp(5, 160),
            font_size: if self.font_size.is_finite() {
                self.font_size.clamp(9.0, 28.0)
            } else {
                DEFAULT_FONT_SIZE
            },
            font_name: self
                .font_name
                .as_ref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            font_path: self
                .font_path
                .as_ref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            font_face_index: self.font_face_index,
            show_hex: self.show_hex,
            hex_height: if self.hex_height.is_finite() {
                self.hex_height.clamp(80.0, 600.0)
            } else {
                DEFAULT_HEX_HEIGHT
            },
            window_pos: self
                .window_pos
                .filter(|[x, y]| x.is_finite() && y.is_finite()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectionProfile {
    pub name: String,
    pub serial: SerialConfig,
    pub local_echo: bool,
    pub rx_crlf: bool,
    pub tx_newline: NewlineMode,
    pub backspace: BackspaceMode,
    #[serde(default)]
    pub window_layout: WindowLayout,
}

impl Default for ConnectionProfile {
    fn default() -> Self {
        Self {
            name: "Default 115200 8N1".to_string(),
            serial: SerialConfig::default(),
            local_echo: false,
            rx_crlf: false,
            tx_newline: NewlineMode::Cr,
            backspace: BackspaceMode::Del,
            window_layout: WindowLayout::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProfileStore {
    pub profiles: Vec<ConnectionProfile>,
}

impl ProfileStore {
    pub fn default_path() -> Option<PathBuf> {
        ProjectDirs::from("org", "t2000", "t2000")
            .map(|dirs| dirs.config_dir().join("profiles.json"))
    }

    pub fn load_default() -> Self {
        if let Some(path) = Self::default_path() {
            Self::load_from(&path).unwrap_or_default()
        } else {
            Self::default()
        }
    }

    pub fn save_default(&self) -> Result<(), String> {
        let path = Self::default_path()
            .ok_or_else(|| "Unable to determine OS config directory".to_string())?;
        self.save_to(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
        serde_json::from_str(&raw).map_err(|e| e.to_string())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(path, json).map_err(|e| e.to_string())
    }

    pub fn upsert(&mut self, profile: ConnectionProfile) {
        if let Some(slot) = self
            .profiles
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(&profile.name))
        {
            *slot = profile;
        } else {
            self.profiles.push(profile);
        }
    }

    pub fn remove_by_name(&mut self, name: &str) {
        self.profiles
            .retain(|p| !p.name.eq_ignore_ascii_case(name));
    }
}
