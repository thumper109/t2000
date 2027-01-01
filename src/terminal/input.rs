// SPDX-License-Identifier: GPL-3.0-or-later

//! Keyboard input encoding for VT100, VT220, and XTerm escape sequences.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NewlineMode {
    Cr,
    Lf,
    CrLf,
}

impl Default for NewlineMode {
    fn default() -> Self {
        Self::Cr
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackspaceMode {
    Del, // 0x7F (standard VT220 / modern Unix)
    Bs,  // 0x08 (classic VT100 / some embedded & retro devices)
}

impl Default for BackspaceMode {
    fn default() -> Self {
        Self::Del
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyModifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

impl KeyModifiers {
    /// XTerm CSI modifier parameter (`1 + shift + 2*alt + 4*ctrl`), or `None` if unmodified.
    pub fn xterm_param(self) -> Option<u8> {
        let mut code = 1u8;
        if self.shift {
            code += 1;
        }
        if self.alt {
            code += 2;
        }
        if self.ctrl {
            code += 4;
        }
        if code == 1 {
            None
        } else {
            Some(code)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalKey {
    Char(char),
    Enter,
    Backspace,
    Tab,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Insert,
    Delete,
    PageUp,
    PageDown,
    F(u8),
}

#[derive(Debug, Clone, Copy)]
pub struct InputOptions {
    pub app_cursor_keys: bool, // DECCKM (?1)
    pub tx_newline: NewlineMode,
    pub backspace: BackspaceMode,
    pub bracketed_paste: bool, // ?2004
}

impl Default for InputOptions {
    fn default() -> Self {
        Self {
            app_cursor_keys: false,
            tx_newline: NewlineMode::Cr,
            backspace: BackspaceMode::Del,
            bracketed_paste: false,
        }
    }
}

/// Encode a key event into the exact byte sequence expected by a VT100/VT220/XTerm remote host.
pub fn encode_key(key: TerminalKey, mods: KeyModifiers, opts: InputOptions) -> Vec<u8> {
    let mut out = Vec::new();
    match key {
        TerminalKey::Enter => match opts.tx_newline {
            NewlineMode::Cr => out.push(b'\r'),
            NewlineMode::Lf => out.push(b'\n'),
            NewlineMode::CrLf => out.extend_from_slice(b"\r\n"),
        },
        TerminalKey::Backspace => {
            if mods.alt {
                out.push(0x1B);
            }
            match opts.backspace {
                BackspaceMode::Del => out.push(0x7F),
                BackspaceMode::Bs => out.push(0x08),
            }
        }
        TerminalKey::Tab => {
            if mods.shift {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                out.push(b'\t');
            }
        }
        TerminalKey::Escape => out.push(0x1B),
        TerminalKey::Up => encode_cursor(b'A', mods, opts.app_cursor_keys, &mut out),
        TerminalKey::Down => encode_cursor(b'B', mods, opts.app_cursor_keys, &mut out),
        TerminalKey::Right => encode_cursor(b'C', mods, opts.app_cursor_keys, &mut out),
        TerminalKey::Left => encode_cursor(b'D', mods, opts.app_cursor_keys, &mut out),
        TerminalKey::Home => encode_cursor(b'H', mods, opts.app_cursor_keys, &mut out),
        TerminalKey::End => encode_cursor(b'F', mods, opts.app_cursor_keys, &mut out),
        TerminalKey::Insert => encode_tilde(2, mods, &mut out),
        TerminalKey::Delete => encode_tilde(3, mods, &mut out),
        TerminalKey::PageUp => encode_tilde(5, mods, &mut out),
        TerminalKey::PageDown => encode_tilde(6, mods, &mut out),
        TerminalKey::F(n) => encode_fn_key(n, mods, &mut out),
        TerminalKey::Char(ch) => {
            if mods.ctrl {
                if let Some(ctrl_byte) = char_to_ctrl(ch) {
                    if mods.alt {
                        out.push(0x1B);
                    }
                    out.push(ctrl_byte);
                    return out;
                }
            }
            if mods.alt {
                out.push(0x1B);
            }
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
    }
    out
}

/// Encode pasted text, applying TX newline normalization and optional bracketed paste.
pub fn encode_paste(text: &str, opts: InputOptions) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 16);
    if opts.bracketed_paste {
        out.extend_from_slice(b"\x1b[200~");
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let nl: &[u8] = match opts.tx_newline {
        NewlineMode::Cr => b"\r",
        NewlineMode::Lf => b"\n",
        NewlineMode::CrLf => b"\r\n",
    };
    let mut first = true;
    for part in normalized.split('\n') {
        if !first {
            out.extend_from_slice(nl);
        }
        first = false;
        out.extend_from_slice(part.as_bytes());
    }
    if opts.bracketed_paste {
        out.extend_from_slice(b"\x1b[201~");
    }
    out
}

fn encode_cursor(final_byte: u8, mods: KeyModifiers, app_mode: bool, out: &mut Vec<u8>) {
    if let Some(m) = mods.xterm_param() {
        out.extend_from_slice(format!("\x1b[1;{}{}", m, final_byte as char).as_bytes());
    } else if app_mode {
        out.push(0x1B);
        out.push(b'O');
        out.push(final_byte);
    } else {
        out.push(0x1B);
        out.push(b'[');
        out.push(final_byte);
    }
}

fn encode_tilde(code: u8, mods: KeyModifiers, out: &mut Vec<u8>) {
    if let Some(m) = mods.xterm_param() {
        out.extend_from_slice(format!("\x1b[{};{}~", code, m).as_bytes());
    } else {
        out.extend_from_slice(format!("\x1b[{}~", code).as_bytes());
    }
}

fn encode_fn_key(n: u8, mods: KeyModifiers, out: &mut Vec<u8>) {
    // VT100/VT220 PF1-PF4 -> ESC O P..S; F5-F12 -> VT220/XTerm tilde sequences
    match n {
        1..=4 => {
            let suffix = match n {
                1 => 'P',
                2 => 'Q',
                3 => 'R',
                _ => 'S',
            };
            if let Some(m) = mods.xterm_param() {
                out.extend_from_slice(format!("\x1b[1;{}{}", m, suffix).as_bytes());
            } else {
                out.extend_from_slice(format!("\x1bO{}", suffix).as_bytes());
            }
        }
        5 => encode_tilde(15, mods, out),
        6 => encode_tilde(17, mods, out),
        7 => encode_tilde(18, mods, out),
        8 => encode_tilde(19, mods, out),
        9 => encode_tilde(20, mods, out),
        10 => encode_tilde(21, mods, out),
        11 => encode_tilde(23, mods, out),
        12 => encode_tilde(24, mods, out),
        _ => {}
    }
}

fn char_to_ctrl(ch: char) -> Option<u8> {
    match ch {
        '@' | ' ' => Some(0x00),
        'a'..='z' => Some((ch as u8) - b'a' + 1),
        'A'..='Z' => Some((ch as u8) - b'A' + 1),
        '[' => Some(0x1B),
        '\\' => Some(0x1C),
        ']' => Some(0x1D),
        '^' => Some(0x1E),
        '_' | '/' => Some(0x1F),
        '?' => Some(0x7F),
        _ => None,
    }
}
