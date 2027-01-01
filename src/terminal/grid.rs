// SPDX-License-Identifier: GPL-3.0-or-later

//! Terminal screen grid with bounded scrollback ring buffer, DECSTBM scrolling
//! regions, and alternate screen buffer support.

use std::collections::VecDeque;

use super::cell::Cell;

#[derive(Debug, Clone)]
pub struct SavedGrid {
    pub lines: Vec<Vec<Cell>>,
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub pending_wrap: bool,
    pub scroll_top: usize,
    pub scroll_bottom: usize,
}

#[derive(Debug, Clone)]
pub struct TerminalGrid {
    pub cols: usize,
    pub rows: usize,
    pub lines: Vec<Vec<Cell>>,
    pub scrollback: VecDeque<Vec<Cell>>,
    pub max_scrollback: usize,
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub pending_wrap: bool,
    pub scroll_top: usize,
    pub scroll_bottom: usize,
    alt_saved: Option<SavedGrid>,
}

impl TerminalGrid {
    pub fn new(cols: usize, rows: usize, max_scrollback: usize) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(2);
        let lines = vec![vec![Cell::default(); cols]; rows];
        Self {
            cols,
            rows,
            lines,
            scrollback: VecDeque::with_capacity(max_scrollback.min(1024)),
            max_scrollback,
            cursor_row: 0,
            cursor_col: 0,
            pending_wrap: false,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            alt_saved: None,
        }
    }

    pub fn in_alt_screen(&self) -> bool {
        self.alt_saved.is_some()
    }

    pub fn enter_alt_screen(&mut self, blank: Cell) {
        if self.alt_saved.is_some() {
            return;
        }
        self.alt_saved = Some(SavedGrid {
            lines: self.lines.clone(),
            cursor_row: self.cursor_row,
            cursor_col: self.cursor_col,
            pending_wrap: self.pending_wrap,
            scroll_top: self.scroll_top,
            scroll_bottom: self.scroll_bottom,
        });
        self.lines = vec![vec![blank; self.cols]; self.rows];
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.pending_wrap = false;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
    }

    pub fn leave_alt_screen(&mut self) {
        if let Some(saved) = self.alt_saved.take() {
            self.lines = saved.lines;
            self.cursor_row = saved.cursor_row.min(self.rows - 1);
            self.cursor_col = saved.cursor_col.min(self.cols - 1);
            self.pending_wrap = saved.pending_wrap;
            self.scroll_top = saved.scroll_top.min(self.rows - 1);
            self.scroll_bottom = saved.scroll_bottom.min(self.rows - 1);
            self.resize_lines_to_viewport();
        }
    }

    pub fn clear_all(&mut self, blank: Cell) {
        for row in &mut self.lines {
            row.fill(blank);
        }
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.pending_wrap = false;
    }

    pub fn clear_scrollback(&mut self) {
        self.scrollback.clear();
    }

    pub fn set_scroll_region(&mut self, top: usize, bottom: usize) {
        let top = top.min(self.rows - 1);
        let bottom = bottom.min(self.rows - 1);
        if top < bottom {
            self.scroll_top = top;
            self.scroll_bottom = bottom;
        } else {
            self.scroll_top = 0;
            self.scroll_bottom = self.rows - 1;
        }
    }

    pub fn scroll_up_region(&mut self, count: usize, blank: Cell) {
        let top = self.scroll_top;
        let bottom = self.scroll_bottom;
        if top > bottom || bottom >= self.rows {
            return;
        }
        let region_len = bottom - top + 1;
        let n = count.min(region_len);
        let save_to_scrollback = !self.in_alt_screen() && top == 0 && bottom == self.rows - 1;

        for _ in 0..n {
            let removed = self.lines.remove(top);
            if save_to_scrollback && self.max_scrollback > 0 {
                if self.scrollback.len() >= self.max_scrollback {
                    self.scrollback.pop_front();
                }
                self.scrollback.push_back(removed);
            }
            self.lines.insert(bottom, vec![blank; self.cols]);
        }
    }

    pub fn scroll_down_region(&mut self, count: usize, blank: Cell) {
        let top = self.scroll_top;
        let bottom = self.scroll_bottom;
        if top > bottom || bottom >= self.rows {
            return;
        }
        let region_len = bottom - top + 1;
        let n = count.min(region_len);
        for _ in 0..n {
            self.lines.remove(bottom);
            self.lines.insert(top, vec![blank; self.cols]);
        }
    }

    pub fn insert_lines(&mut self, count: usize, blank: Cell) {
        if self.cursor_row < self.scroll_top || self.cursor_row > self.scroll_bottom {
            return;
        }
        let saved_top = self.scroll_top;
        self.scroll_top = self.cursor_row;
        self.scroll_down_region(count, blank);
        self.scroll_top = saved_top;
    }

    pub fn delete_lines(&mut self, count: usize, blank: Cell) {
        if self.cursor_row < self.scroll_top || self.cursor_row > self.scroll_bottom {
            return;
        }
        let saved_top = self.scroll_top;
        self.scroll_top = self.cursor_row;
        self.scroll_up_region(count, blank);
        self.scroll_top = saved_top;
    }

    pub fn insert_chars(&mut self, count: usize, blank: Cell) {
        let row = &mut self.lines[self.cursor_row];
        let col = self.cursor_col.min(self.cols - 1);
        let n = count.min(self.cols - col);
        for _ in 0..n {
            row.pop();
            row.insert(col, blank);
        }
    }

    pub fn delete_chars(&mut self, count: usize, blank: Cell) {
        let row = &mut self.lines[self.cursor_row];
        let col = self.cursor_col.min(self.cols - 1);
        let n = count.min(self.cols - col);
        for _ in 0..n {
            row.remove(col);
            row.push(blank);
        }
    }

    pub fn erase_chars(&mut self, count: usize, blank: Cell) {
        let row = &mut self.lines[self.cursor_row];
        let start = self.cursor_col.min(self.cols - 1);
        let end = (start + count).min(self.cols);
        for cell in &mut row[start..end] {
            *cell = blank;
        }
    }

    pub fn erase_in_line(&mut self, mode: u16, blank: Cell) {
        let row = &mut self.lines[self.cursor_row];
        let col = self.cursor_col.min(self.cols - 1);
        match mode {
            0 => {
                for cell in &mut row[col..] {
                    *cell = blank;
                }
            }
            1 => {
                for cell in &mut row[..=col] {
                    *cell = blank;
                }
            }
            2 => {
                row.fill(blank);
            }
            _ => {}
        }
    }

    pub fn erase_in_display(&mut self, mode: u16, blank: Cell) {
        match mode {
            0 => {
                self.erase_in_line(0, blank);
                for r in (self.cursor_row + 1)..self.rows {
                    self.lines[r].fill(blank);
                }
            }
            1 => {
                for r in 0..self.cursor_row {
                    self.lines[r].fill(blank);
                }
                self.erase_in_line(1, blank);
            }
            2 => {
                for row in &mut self.lines {
                    row.fill(blank);
                }
            }
            3 => {
                for row in &mut self.lines {
                    row.fill(blank);
                }
                self.scrollback.clear();
            }
            _ => {}
        }
    }

    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(2);
        let new_rows = new_rows.max(2);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }
        self.cols = new_cols;
        self.rows = new_rows;
        self.resize_lines_to_viewport();
        self.cursor_row = self.cursor_row.min(self.rows - 1);
        self.cursor_col = self.cursor_col.min(self.cols - 1);
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.pending_wrap = false;
    }

    fn resize_lines_to_viewport(&mut self) {
        for row in &mut self.lines {
            row.resize(self.cols, Cell::default());
        }
        while self.lines.len() < self.rows {
            self.lines.push(vec![Cell::default(); self.cols]);
        }
        while self.lines.len() > self.rows {
            let extra = self.lines.remove(0);
            if !self.in_alt_screen() && self.max_scrollback > 0 {
                if self.scrollback.len() >= self.max_scrollback {
                    self.scrollback.pop_front();
                }
                self.scrollback.push_back(extra);
            }
        }
    }

    /// Total rows including scrollback history.
    pub fn total_rows(&self) -> usize {
        if self.in_alt_screen() {
            self.rows
        } else {
            self.scrollback.len() + self.rows
        }
    }

    /// Return a slice for viewport row `row_idx` when scrolled up by `scroll_offset` lines.
    pub fn visible_row(&self, row_idx: usize, scroll_offset: usize) -> Option<&[Cell]> {
        if self.in_alt_screen() || scroll_offset == 0 {
            return self.lines.get(row_idx).map(|r| r.as_slice());
        }
        let sb_len = self.scrollback.len();
        let clamped_offset = scroll_offset.min(sb_len);
        let abs_idx = sb_len - clamped_offset + row_idx;
        if abs_idx < sb_len {
            self.scrollback.get(abs_idx).map(|r| r.as_slice())
        } else {
            self.lines.get(abs_idx - sb_len).map(|r| r.as_slice())
        }
    }

    /// Extract visible screen text trimmed per line (useful for copy and tests).
    pub fn visible_text(&self) -> String {
        let mut out = String::new();
        for (i, row) in self.lines.iter().enumerate() {
            let line: String = row.iter().map(|c| c.ch).collect();
            out.push_str(line.trim_end());
            if i + 1 < self.lines.len() {
                out.push('\n');
            }
        }
        out
    }
}
