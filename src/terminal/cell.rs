// SPDX-License-Identifier: GPL-3.0-or-later

//! Terminal cell representation, ANSI/256/TrueColor palette, attributes, and
//! VT100 DEC Special Graphics line-drawing character mapping.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    DefaultFg,
    DefaultBg,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl Color {
    /// Resolve this terminal color to an sRGB `(r, g, b)` triple.
    pub fn to_rgb(self, default_fg: (u8, u8, u8), default_bg: (u8, u8, u8)) -> (u8, u8, u8) {
        match self {
            Color::DefaultFg => default_fg,
            Color::DefaultBg => default_bg,
            Color::Rgb(r, g, b) => (r, g, b),
            Color::Indexed(idx) => xterm_256_to_rgb(idx),
        }
    }
}

/// Classic dark terminal 16-color ANSI palette + XTerm 256-color cube & grayscale ramp.
pub fn xterm_256_to_rgb(idx: u8) -> (u8, u8, u8) {
    const ANSI16: [(u8, u8, u8); 16] = [
        (24, 26, 31),    // 0  Black
        (224, 82, 82),   // 1  Red
        (92, 196, 114),  // 2  Green
        (229, 192, 107), // 3  Yellow
        (97, 168, 238),  // 4  Blue
        (198, 120, 221), // 5  Magenta
        (86, 196, 206),  // 6  Cyan
        (206, 212, 218), // 7  White
        (92, 99, 112),   // 8  Bright Black
        (245, 110, 110), // 9  Bright Red
        (124, 224, 142), // 10 Bright Green
        (245, 215, 130), // 11 Bright Yellow
        (128, 192, 255), // 12 Bright Blue
        (220, 148, 242), // 13 Bright Magenta
        (114, 222, 232), // 14 Bright Cyan
        (244, 247, 250), // 15 Bright White
    ];

    match idx {
        0..=15 => ANSI16[idx as usize],
        16..=231 => {
            let n = idx - 16;
            let r = n / 36;
            let g = (n % 36) / 6;
            let b = n % 6;
            let lvl = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (lvl(r), lvl(g), lvl(b))
        }
        232..=255 => {
            let gray = 8 + (idx - 232) * 10;
            (gray, gray, gray)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellAttrs(pub u8);

impl CellAttrs {
    pub const BOLD: u8 = 1 << 0;
    pub const DIM: u8 = 1 << 1;
    pub const ITALIC: u8 = 1 << 2;
    pub const UNDERLINE: u8 = 1 << 3;
    pub const BLINK: u8 = 1 << 4;
    pub const INVERSE: u8 = 1 << 5;
    pub const HIDDEN: u8 = 1 << 6;
    pub const STRIKETHROUGH: u8 = 1 << 7;

    #[inline]
    pub fn contains(self, flag: u8) -> bool {
        (self.0 & flag) != 0
    }

    #[inline]
    pub fn insert(&mut self, flag: u8) {
        self.0 |= flag;
    }

    #[inline]
    pub fn remove(&mut self, flag: u8) {
        self.0 &= !flag;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: Color,
    pub bg: Color,
    pub attrs: CellAttrs,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: Color::DefaultFg,
            bg: Color::DefaultBg,
            attrs: CellAttrs::default(),
        }
    }
}

impl Cell {
    pub fn blank(fg: Color, bg: Color) -> Self {
        Self {
            ch: ' ',
            fg,
            bg,
            attrs: CellAttrs::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charset {
    Ascii,
    DecSpecialGraphics,
}

/// Map an ASCII byte in `0x60..=0x7E` through the VT100 DEC Special Graphics
/// line-drawing table (used by `ncurses`, `menuconfig`, routers, VMS, etc.).
pub fn map_dec_special_graphics(c: char) -> char {
    match c {
        '`' => '◆',
        'a' => '▒',
        'b' => '␉',
        'c' => '␌',
        'd' => '␍',
        'e' => '␊',
        'f' => '°',
        'g' => '±',
        'h' => '␤',
        'i' => '␋',
        'j' => '┘',
        'k' => '┐',
        'l' => '┌',
        'm' => '└',
        'n' => '┼',
        'o' => '⎺',
        'p' => '⎻',
        'q' => '─',
        'r' => '⎼',
        's' => '⎽',
        't' => '├',
        'u' => '┤',
        'v' => '┴',
        'w' => '┬',
        'x' => '│',
        'y' => '≤',
        'z' => '≥',
        '{' => 'π',
        '|' => '≠',
        '}' => '£',
        '~' => '·',
        other => other,
    }
}
