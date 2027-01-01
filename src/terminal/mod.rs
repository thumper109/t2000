// SPDX-License-Identifier: GPL-3.0-or-later

//! VT100 / VT220 / XTerm terminal state machine built on the `vte` ANSI parser.

pub mod cell;
pub mod grid;
pub mod input;

use vte::{Params, Parser, Perform};

use self::cell::{map_dec_special_graphics, Cell, CellAttrs, Charset, Color};
use self::grid::TerminalGrid;
use self::input::{InputOptions, NewlineMode};

#[derive(Debug, Clone)]
struct SavedCursor {
    row: usize,
    col: usize,
    fg: Color,
    bg: Color,
    attrs: CellAttrs,
    g0: Charset,
    g1: Charset,
    use_g1: bool,
    origin_mode: bool,
}

#[derive(Debug, Clone)]
pub struct TerminalState {
    pub grid: TerminalGrid,
    pub fg: Color,
    pub bg: Color,
    pub attrs: CellAttrs,
    pub g0: Charset,
    pub g1: Charset,
    pub use_g1: bool,

    // Terminal modes
    pub autowrap: bool,        // DECAWM (?7)
    pub origin_mode: bool,     // DECOM (?6)
    pub cursor_visible: bool,  // DECTCEM (?25)
    pub app_cursor_keys: bool, // DECCKM (?1)
    pub app_keypad: bool,      // DECKPAM / DECKPNM
    pub bracketed_paste: bool, // ?2004
    pub newline_mode: bool,    // LNM (20): LF implies CR+LF
    pub rx_crlf: bool,         // User override: map incoming LF -> CR+LF

    pub title: String,
    pub bell_count: u64,
    pub tab_stops: Vec<bool>,
    saved_cursor: Option<SavedCursor>,
    pending_responses: Vec<u8>,
}

impl TerminalState {
    pub fn new(cols: usize, rows: usize, max_scrollback: usize) -> Self {
        let grid = TerminalGrid::new(cols, rows, max_scrollback);
        let tab_stops = default_tab_stops(grid.cols);
        Self {
            grid,
            fg: Color::DefaultFg,
            bg: Color::DefaultBg,
            attrs: CellAttrs::default(),
            g0: Charset::Ascii,
            g1: Charset::Ascii,
            use_g1: false,
            autowrap: true,
            origin_mode: false,
            cursor_visible: true,
            app_cursor_keys: false,
            app_keypad: false,
            bracketed_paste: false,
            newline_mode: false,
            rx_crlf: false,
            title: String::new(),
            bell_count: 0,
            tab_stops,
            saved_cursor: None,
            pending_responses: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        let cols = self.grid.cols;
        let rows = self.grid.rows;
        let sb = self.grid.max_scrollback;
        let rx_crlf = self.rx_crlf;
        *self = Self::new(cols, rows, sb);
        self.rx_crlf = rx_crlf;
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.grid.resize(cols, rows);
        self.tab_stops = default_tab_stops(self.grid.cols);
    }

    pub fn input_options(&self, tx_newline: NewlineMode, backspace: input::BackspaceMode) -> InputOptions {
        InputOptions {
            app_cursor_keys: self.app_cursor_keys,
            tx_newline,
            backspace,
            bracketed_paste: self.bracketed_paste,
        }
    }

    pub fn take_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending_responses)
    }

    fn blank_cell(&self) -> Cell {
        Cell::blank(self.fg, self.bg)
    }

    fn active_charset(&self) -> Charset {
        if self.use_g1 { self.g1 } else { self.g0 }
    }

    fn line_feed(&mut self) {
        self.grid.pending_wrap = false;
        if self.grid.cursor_row == self.grid.scroll_bottom {
            let blank = self.blank_cell();
            self.grid.scroll_up_region(1, blank);
        } else if self.grid.cursor_row + 1 < self.grid.rows {
            self.grid.cursor_row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.grid.pending_wrap = false;
        if self.grid.cursor_row == self.grid.scroll_top {
            let blank = self.blank_cell();
            self.grid.scroll_down_region(1, blank);
        } else if self.grid.cursor_row > 0 {
            self.grid.cursor_row -= 1;
        }
    }

    fn carriage_return(&mut self) {
        self.grid.cursor_col = 0;
        self.grid.pending_wrap = false;
    }

    fn save_cursor(&mut self) {
        self.saved_cursor = Some(SavedCursor {
            row: self.grid.cursor_row,
            col: self.grid.cursor_col,
            fg: self.fg,
            bg: self.bg,
            attrs: self.attrs,
            g0: self.g0,
            g1: self.g1,
            use_g1: self.use_g1,
            origin_mode: self.origin_mode,
        });
    }

    fn restore_cursor(&mut self) {
        if let Some(sc) = self.saved_cursor.clone() {
            self.grid.cursor_row = sc.row.min(self.grid.rows - 1);
            self.grid.cursor_col = sc.col.min(self.grid.cols - 1);
            self.grid.pending_wrap = false;
            self.fg = sc.fg;
            self.bg = sc.bg;
            self.attrs = sc.attrs;
            self.g0 = sc.g0;
            self.g1 = sc.g1;
            self.use_g1 = sc.use_g1;
            self.origin_mode = sc.origin_mode;
        }
    }

    fn apply_sgr(&mut self, params: &Params) {
        let mut iter = params.iter().peekable();
        if iter.peek().is_none() {
            self.reset_sgr();
            return;
        }

        while let Some(slice) = iter.next() {
            let code = slice.first().copied().unwrap_or(0);
            match code {
                0 => self.reset_sgr(),
                1 => self.attrs.insert(CellAttrs::BOLD),
                2 => self.attrs.insert(CellAttrs::DIM),
                3 => self.attrs.insert(CellAttrs::ITALIC),
                4 => self.attrs.insert(CellAttrs::UNDERLINE),
                5 | 6 => self.attrs.insert(CellAttrs::BLINK),
                7 => self.attrs.insert(CellAttrs::INVERSE),
                8 => self.attrs.insert(CellAttrs::HIDDEN),
                9 => self.attrs.insert(CellAttrs::STRIKETHROUGH),
                21 | 22 => {
                    self.attrs.remove(CellAttrs::BOLD);
                    self.attrs.remove(CellAttrs::DIM);
                }
                23 => self.attrs.remove(CellAttrs::ITALIC),
                24 => self.attrs.remove(CellAttrs::UNDERLINE),
                25 => self.attrs.remove(CellAttrs::BLINK),
                27 => self.attrs.remove(CellAttrs::INVERSE),
                28 => self.attrs.remove(CellAttrs::HIDDEN),
                29 => self.attrs.remove(CellAttrs::STRIKETHROUGH),
                30..=37 => self.fg = Color::Indexed((code - 30) as u8),
                38 => {
                    if let Some(c) = parse_extended_color(slice, &mut iter) {
                        self.fg = c;
                    }
                }
                39 => self.fg = Color::DefaultFg,
                40..=47 => self.bg = Color::Indexed((code - 40) as u8),
                48 => {
                    if let Some(c) = parse_extended_color(slice, &mut iter) {
                        self.bg = c;
                    }
                }
                49 => self.bg = Color::DefaultBg,
                90..=97 => self.fg = Color::Indexed((code - 90 + 8) as u8),
                100..=107 => self.bg = Color::Indexed((code - 100 + 8) as u8),
                _ => {}
            }
        }
    }

    fn reset_sgr(&mut self) {
        self.fg = Color::DefaultFg;
        self.bg = Color::DefaultBg;
        self.attrs = CellAttrs::default();
    }

    fn set_private_mode(&mut self, mode: u16, enable: bool) {
        let blank = self.blank_cell();
        match mode {
            1 => self.app_cursor_keys = enable,
            6 => {
                self.origin_mode = enable;
                self.grid.cursor_row = if enable { self.grid.scroll_top } else { 0 };
                self.grid.cursor_col = 0;
                self.grid.pending_wrap = false;
            }
            7 => self.autowrap = enable,
            25 => self.cursor_visible = enable,
            47 | 1047 => {
                if enable {
                    self.grid.enter_alt_screen(blank);
                } else {
                    self.grid.leave_alt_screen();
                }
            }
            1048 => {
                if enable {
                    self.save_cursor();
                } else {
                    self.restore_cursor();
                }
            }
            1049 => {
                if enable {
                    self.save_cursor();
                    self.grid.enter_alt_screen(blank);
                } else {
                    self.grid.leave_alt_screen();
                    self.restore_cursor();
                }
            }
            2004 => self.bracketed_paste = enable,
            _ => {}
        }
    }
}

fn default_tab_stops(cols: usize) -> Vec<bool> {
    (0..cols).map(|c| c > 0 && c % 8 == 0).collect()
}

fn param_or(params: &Params, idx: usize, default: u16) -> u16 {
    params
        .iter()
        .nth(idx)
        .and_then(|s| s.first().copied())
        .filter(|&v| v != 0)
        .unwrap_or(default)
}

fn param_raw(params: &Params, idx: usize, default: u16) -> u16 {
    params
        .iter()
        .nth(idx)
        .and_then(|s| s.first().copied())
        .unwrap_or(default)
}

fn parse_extended_color<'a, I>(
    first_slice: &[u16],
    iter: &mut std::iter::Peekable<I>,
) -> Option<Color>
where
    I: Iterator<Item = &'a [u16]>,
{
    // Handle colon-separated subparams (e.g. 38:2:r:g:b or 38:5:idx)
    if first_slice.len() >= 3 && first_slice[1] == 5 {
        return Some(Color::Indexed(first_slice[2] as u8));
    }
    if first_slice.len() >= 5 && first_slice[1] == 2 {
        let offset = if first_slice.len() >= 6 { 3 } else { 2 };
        return Some(Color::Rgb(
            first_slice[offset] as u8,
            first_slice[offset + 1] as u8,
            first_slice[offset + 2] as u8,
        ));
    }
    // Semicolon-separated params (38;5;idx or 38;2;r;g;b)
    let mode = iter.next()?.first().copied()?;
    match mode {
        5 => {
            let idx = iter.next()?.first().copied()?;
            Some(Color::Indexed(idx as u8))
        }
        2 => {
            let r = iter.next()?.first().copied()? as u8;
            let g = iter.next()?.first().copied()? as u8;
            let b = iter.next()?.first().copied()? as u8;
            Some(Color::Rgb(r, g, b))
        }
        _ => None,
    }
}

impl Perform for TerminalState {
    fn print(&mut self, c: char) {
        let ch = match self.active_charset() {
            Charset::Ascii => c,
            Charset::DecSpecialGraphics => map_dec_special_graphics(c),
        };

        if self.grid.pending_wrap {
            if self.autowrap {
                self.carriage_return();
                self.line_feed();
            } else {
                self.grid.pending_wrap = false;
            }
        }

        let row = self.grid.cursor_row;
        let col = self.grid.cursor_col;
        self.grid.lines[row][col] = Cell {
            ch,
            fg: self.fg,
            bg: self.bg,
            attrs: self.attrs,
        };

        if col + 1 >= self.grid.cols {
            if self.autowrap {
                self.grid.pending_wrap = true;
            }
        } else {
            self.grid.cursor_col += 1;
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x07 => self.bell_count = self.bell_count.saturating_add(1),
            0x08 => {
                self.grid.pending_wrap = false;
                if self.grid.cursor_col > 0 {
                    self.grid.cursor_col -= 1;
                }
            }
            0x09 => {
                self.grid.pending_wrap = false;
                let mut col = self.grid.cursor_col + 1;
                while col < self.grid.cols {
                    if self.tab_stops.get(col).copied().unwrap_or(false) {
                        break;
                    }
                    col += 1;
                }
                self.grid.cursor_col = col.min(self.grid.cols - 1);
            }
            0x0A | 0x0B | 0x0C => {
                self.line_feed();
                if self.newline_mode || self.rx_crlf {
                    self.carriage_return();
                }
            }
            0x0D => self.carriage_return(),
            0x0E => self.use_g1 = true,  // SO (Shift Out -> G1)
            0x0F => self.use_g1 = false, // SI (Shift In  -> G0)
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        match (intermediates, byte) {
            ([], b'7') => self.save_cursor(),
            ([], b'8') => self.restore_cursor(),
            ([], b'D') => self.line_feed(),
            ([], b'E') => {
                self.carriage_return();
                self.line_feed();
            }
            ([], b'H') => {
                if let Some(slot) = self.tab_stops.get_mut(self.grid.cursor_col) {
                    *slot = true;
                }
            }
            ([], b'M') => self.reverse_index(),
            ([], b'c') => self.reset(), // RIS
            ([], b'=') => self.app_keypad = true,
            ([], b'>') => self.app_keypad = false,
            ([b'('], b'0') => self.g0 = Charset::DecSpecialGraphics,
            ([b'('], b'B') => self.g0 = Charset::Ascii,
            ([b')'], b'0') => self.g1 = Charset::DecSpecialGraphics,
            ([b')'], b'B') => self.g1 = Charset::Ascii,
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        let is_private = intermediates == [b'?'];
        let blank = self.blank_cell();

        match (is_private, action) {
            (false, 'A') => {
                let n = param_or(params, 0, 1) as usize;
                let top = if self.origin_mode { self.grid.scroll_top } else { 0 };
                self.grid.cursor_row = self.grid.cursor_row.saturating_sub(n).max(top);
                self.grid.pending_wrap = false;
            }
            (false, 'B') | (false, 'e') => {
                let n = param_or(params, 0, 1) as usize;
                let bottom = if self.origin_mode {
                    self.grid.scroll_bottom
                } else {
                    self.grid.rows - 1
                };
                self.grid.cursor_row = (self.grid.cursor_row + n).min(bottom);
                self.grid.pending_wrap = false;
            }
            (false, 'C') | (false, 'a') => {
                let n = param_or(params, 0, 1) as usize;
                self.grid.cursor_col = (self.grid.cursor_col + n).min(self.grid.cols - 1);
                self.grid.pending_wrap = false;
            }
            (false, 'D') => {
                let n = param_or(params, 0, 1) as usize;
                self.grid.cursor_col = self.grid.cursor_col.saturating_sub(n);
                self.grid.pending_wrap = false;
            }
            (false, 'E') => {
                let n = param_or(params, 0, 1) as usize;
                self.grid.cursor_row = (self.grid.cursor_row + n).min(self.grid.rows - 1);
                self.carriage_return();
            }
            (false, 'F') => {
                let n = param_or(params, 0, 1) as usize;
                self.grid.cursor_row = self.grid.cursor_row.saturating_sub(n);
                self.carriage_return();
            }
            (false, 'G') | (false, '`') => {
                let col = param_or(params, 0, 1).saturating_sub(1) as usize;
                self.grid.cursor_col = col.min(self.grid.cols - 1);
                self.grid.pending_wrap = false;
            }
            (false, 'd') => {
                let row = param_or(params, 0, 1).saturating_sub(1) as usize;
                let base = if self.origin_mode { self.grid.scroll_top } else { 0 };
                let max_r = if self.origin_mode {
                    self.grid.scroll_bottom
                } else {
                    self.grid.rows - 1
                };
                self.grid.cursor_row = (base + row).min(max_r);
                self.grid.pending_wrap = false;
            }
            (false, 'H') | (false, 'f') => {
                let row = param_or(params, 0, 1).saturating_sub(1) as usize;
                let col = param_or(params, 1, 1).saturating_sub(1) as usize;
                let base = if self.origin_mode { self.grid.scroll_top } else { 0 };
                let max_r = if self.origin_mode {
                    self.grid.scroll_bottom
                } else {
                    self.grid.rows - 1
                };
                self.grid.cursor_row = (base + row).min(max_r);
                self.grid.cursor_col = col.min(self.grid.cols - 1);
                self.grid.pending_wrap = false;
            }
            (false, 'J') => {
                let mode = param_raw(params, 0, 0);
                self.grid.erase_in_display(mode, blank);
            }
            (false, 'K') => {
                let mode = param_raw(params, 0, 0);
                self.grid.erase_in_line(mode, blank);
            }
            (false, 'L') => {
                let n = param_or(params, 0, 1) as usize;
                self.grid.insert_lines(n, blank);
            }
            (false, 'M') => {
                let n = param_or(params, 0, 1) as usize;
                self.grid.delete_lines(n, blank);
            }
            (false, 'P') => {
                let n = param_or(params, 0, 1) as usize;
                self.grid.delete_chars(n, blank);
            }
            (false, '@') => {
                let n = param_or(params, 0, 1) as usize;
                self.grid.insert_chars(n, blank);
            }
            (false, 'X') => {
                let n = param_or(params, 0, 1) as usize;
                self.grid.erase_chars(n, blank);
            }
            (false, 'S') => {
                let n = param_or(params, 0, 1) as usize;
                self.grid.scroll_up_region(n, blank);
            }
            (false, 'T') => {
                let n = param_or(params, 0, 1) as usize;
                self.grid.scroll_down_region(n, blank);
            }
            (false, 'm') => self.apply_sgr(params),
            (false, 'r') => {
                let top = param_or(params, 0, 1).saturating_sub(1) as usize;
                let bottom = param_or(params, 1, self.grid.rows as u16).saturating_sub(1) as usize;
                self.grid.set_scroll_region(top, bottom);
                self.grid.cursor_row = if self.origin_mode { self.grid.scroll_top } else { 0 };
                self.grid.cursor_col = 0;
                self.grid.pending_wrap = false;
            }
            (false, 'g') => {
                match param_raw(params, 0, 0) {
                    0 => {
                        if let Some(slot) = self.tab_stops.get_mut(self.grid.cursor_col) {
                            *slot = false;
                        }
                    }
                    3 => {
                        self.tab_stops.fill(false);
                    }
                    _ => {}
                }
            }
            (false, 'h') => {
                for slice in params.iter() {
                    if slice.first().copied() == Some(20) {
                        self.newline_mode = true;
                    }
                }
            }
            (false, 'l') => {
                for slice in params.iter() {
                    if slice.first().copied() == Some(20) {
                        self.newline_mode = false;
                    }
                }
            }
            (true, 'h') => {
                for slice in params.iter() {
                    if let Some(&mode) = slice.first() {
                        self.set_private_mode(mode, true);
                    }
                }
            }
            (true, 'l') => {
                for slice in params.iter() {
                    if let Some(&mode) = slice.first() {
                        self.set_private_mode(mode, false);
                    }
                }
            }
            (false, 's') => self.save_cursor(),
            (false, 'u') => self.restore_cursor(),
            (false, 'n') => {
                // Device Status Report (DSR)
                match param_raw(params, 0, 0) {
                    5 => self.pending_responses.extend_from_slice(b"\x1b[0n"),
                    6 => {
                        let r = self.grid.cursor_row + 1;
                        let c = self.grid.cursor_col + 1;
                        self.pending_responses
                            .extend_from_slice(format!("\x1b[{};{}R", r, c).as_bytes());
                    }
                    _ => {}
                }
            }
            (false, 'c') => {
                // Primary Device Attributes (DA1): report VT220 with ANSI color
                if intermediates.is_empty() && param_raw(params, 0, 0) == 0 {
                    self.pending_responses
                        .extend_from_slice(b"\x1b[?62;1;2;6;22c");
                }
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        if params.len() >= 2 && (params[0] == b"0" || params[0] == b"2") {
            if let Ok(title) = std::str::from_utf8(params[1]) {
                self.title = title.to_string();
            }
        }
    }
}

/// High-level VT100/VT220/XTerm emulator combining the streaming `vte::Parser`
/// with `TerminalState`.
pub struct TerminalEmulator {
    parser: Parser,
    pub state: TerminalState,
}

impl TerminalEmulator {
    pub fn new(cols: usize, rows: usize, max_scrollback: usize) -> Self {
        Self {
            parser: Parser::new(),
            state: TerminalState::new(cols, rows, max_scrollback),
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.state, bytes);
    }

    pub fn take_responses(&mut self) -> Vec<u8> {
        self.state.take_responses()
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.state.resize(cols, rows);
    }

    pub fn reset(&mut self) {
        self.parser = Parser::new();
        self.state.reset();
    }
}
