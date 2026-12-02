//! VT screen model: cursor, SGR colours (16/256/truecolor), bold/dim/italic/underline/inverse,
//! scroll regions, alternate screen, line wrap, wide characters, tab stops, scrollback,
//! selection, and the modes the input side needs (application cursor, bracketed paste, mouse).

use std::collections::VecDeque;
use unicode_width::UnicodeWidthChar;
use vte::{Params, Parser, Perform};

pub const BOLD: u8 = 1;
pub const DIM: u8 = 2;
pub const ITALIC: u8 = 4;
pub const UNDERLINE: u8 = 8;
pub const BLINK: u8 = 16;
pub const INVERSE: u8 = 32;
pub const HIDDEN: u8 = 64;
pub const STRIKE: u8 = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Default,
    Idx(u8),
    Rgb(u8, u8, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub flags: u8,
}

/// One cell. `width` is 1, 2 (the first half of a wide character) or 0 (the spacer after it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub width: u8,
    pub style: Style,
}

impl Cell {
    pub fn blank(bg: Color) -> Cell {
        Cell {
            ch: ' ',
            width: 1,
            style: Style {
                fg: Color::Default,
                bg,
                flags: 0,
            },
        }
    }
}

impl Default for Cell {
    fn default() -> Self {
        Cell::blank(Color::Default)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Row {
    pub cells: Vec<Cell>,
    /// The line continues on the next one (soft wrap): no newline when copying.
    pub wrapped: bool,
}

impl Row {
    fn new(cols: usize, bg: Color) -> Row {
        Row {
            cells: vec![Cell::blank(bg); cols],
            wrapped: false,
        }
    }
    fn resize(&mut self, cols: usize) {
        self.cells.resize(cols, Cell::default());
        if let Some(last) = self.cells.last_mut()
            && last.width == 2
        {
            *last = Cell::default();
        }
    }
    /// The row's text (wide spacers skipped, trailing blanks trimmed).
    pub fn text(&self, from: usize, to: usize) -> String {
        let mut s: String = self.cells[from.min(self.cells.len())..to.min(self.cells.len())]
            .iter()
            .filter(|c| c.width != 0)
            .map(|c| c.ch)
            .collect();
        let t = s.trim_end_matches(' ').len();
        s.truncate(t);
        s
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mouse {
    Off,
    /// 9: presses only.
    X10,
    /// 1000: presses and releases.
    Normal,
    /// 1002: plus motion while a button is down.
    Button,
    /// 1003: all motion.
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Charset {
    #[default]
    Ascii,
    Graphics,
}

#[derive(Debug, Clone, Copy, Default)]
struct Cursor {
    x: usize,
    y: usize,
    style: Style,
    pending_wrap: bool,
    g: [Charset; 2],
    gl: usize,
    origin: bool,
}

/// DEC special graphics (line drawing), 0x5f..=0x7e.
fn graphics(c: char) -> char {
    const T: [char; 32] = [
        ' ', '◆', '▒', '␉', '␌', '␍', '␊', '°', '±', '␤', '␋', '┘', '┐', '┌', '└', '┼', '⎺', '⎻',
        '─', '⎼', '⎽', '├', '┤', '┴', '┬', '│', '≤', '≥', 'π', '≠', '£', '·',
    ];
    match c as u32 {
        0x5f..=0x7e => T[(c as u32 - 0x5f) as usize],
        _ => c,
    }
}

/// Absolute position: line index into scrollback + screen, and column.
pub type Pos = (usize, usize);

pub struct Screen {
    pub cols: usize,
    pub rows: usize,
    lines: Vec<Row>,
    pub scrollback: VecDeque<Row>,
    pub max_scrollback: usize,
    /// The primary screen while the alternate one shows.
    alt_saved: Option<Vec<Row>>,
    cur: Cursor,
    saved: Cursor,
    alt_saved_cursor: Cursor,
    top: usize,
    bottom: usize,
    tabs: Vec<bool>,
    pub app_cursor: bool,
    pub app_keypad: bool,
    pub bracketed_paste: bool,
    pub mouse: Mouse,
    pub sgr_mouse: bool,
    pub focus_events: bool,
    pub cursor_visible: bool,
    /// DECSCUSR: 0/1/2 block, 3/4 underline, 5/6 bar.
    pub cursor_shape: u16,
    autowrap: bool,
    insert: bool,
    newline_mode: bool,
    last_char: Option<char>,
    /// Replies for the host (DA, DSR); the caller sends and clears them.
    pub responses: String,
    pub title: String,
    pub bell: bool,
    dirty: Vec<bool>,
    all_dirty: bool,
    /// Lines scrolled back from the bottom (0: live view).
    pub view_offset: usize,
    /// Selection anchor and head in absolute positions.
    pub selection: Option<(Pos, Pos)>,
    parser: Option<Parser>,
}

impl Screen {
    pub fn new(cols: usize, rows: usize) -> Screen {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Screen {
            cols,
            rows,
            lines: (0..rows).map(|_| Row::new(cols, Color::Default)).collect(),
            scrollback: VecDeque::new(),
            max_scrollback: 2000,
            alt_saved: None,
            cur: Cursor::default(),
            saved: Cursor::default(),
            alt_saved_cursor: Cursor::default(),
            top: 0,
            bottom: rows - 1,
            tabs: (0..cols).map(|i| i % 8 == 0 && i > 0).collect(),
            app_cursor: false,
            app_keypad: false,
            bracketed_paste: false,
            mouse: Mouse::Off,
            sgr_mouse: false,
            focus_events: false,
            cursor_visible: true,
            cursor_shape: 0,
            autowrap: true,
            insert: false,
            newline_mode: false,
            last_char: None,
            responses: String::new(),
            title: String::new(),
            bell: false,
            dirty: vec![true; rows],
            all_dirty: true,
            view_offset: 0,
            selection: None,
            parser: Some(Parser::new()),
        }
    }

    /// Feed host output.
    pub fn write(&mut self, bytes: &[u8]) {
        let mut p = self.parser.take().unwrap_or_default();
        p.advance(self, bytes);
        self.parser = Some(p);
    }

    /// Full reset (xterm `term.reset()`), keeping the size.
    pub fn reset(&mut self) {
        let (c, r, max) = (self.cols, self.rows, self.max_scrollback);
        *self = Screen::new(c, r);
        self.max_scrollback = max;
    }

    pub fn alt_screen(&self) -> bool {
        self.alt_saved.is_some()
    }
    pub fn cursor(&self) -> (usize, usize) {
        (self.cur.x.min(self.cols - 1), self.cur.y)
    }
    pub fn line(&self, y: usize) -> &Row {
        &self.lines[y]
    }

    // ------------------------------------------------------------ dirty tracking

    fn touch(&mut self, y: usize) {
        if let Some(d) = self.dirty.get_mut(y) {
            *d = true;
        }
    }
    fn touch_all(&mut self) {
        self.all_dirty = true;
    }
    /// Rows of the viewport to redraw since the last call.
    pub fn take_dirty(&mut self) -> Vec<bool> {
        let all = std::mem::take(&mut self.all_dirty) || self.view_offset > 0;
        let d = std::mem::replace(&mut self.dirty, vec![false; self.rows]);
        if all { vec![true; self.rows] } else { d }
    }

    // ------------------------------------------------------------ viewport & scrollback

    /// The row shown at viewport line `y` (scrollback when scrolled back).
    pub fn view_row(&self, y: usize) -> &Row {
        let abs = self.scrollback.len() - self.view_offset.min(self.scrollback.len()) + y;
        self.abs_row(abs)
    }
    pub fn abs_row(&self, abs: usize) -> &Row {
        if abs < self.scrollback.len() {
            &self.scrollback[abs]
        } else {
            &self.lines[(abs - self.scrollback.len()).min(self.rows - 1)]
        }
    }
    pub fn total_lines(&self) -> usize {
        self.scrollback.len() + self.rows
    }
    /// Absolute line of viewport row 0.
    pub fn view_top(&self) -> usize {
        self.scrollback.len() - self.view_offset.min(self.scrollback.len())
    }
    /// Scroll the viewport; positive = towards newer lines (like xterm `scrollLines`).
    pub fn scroll_lines(&mut self, n: isize) {
        let max = self.scrollback.len() as isize;
        let off = (self.view_offset as isize - n).clamp(0, max) as usize;
        if off != self.view_offset {
            self.view_offset = off;
            self.touch_all();
        }
    }
    pub fn scroll_to_bottom(&mut self) {
        self.scroll_lines(isize::MAX / 2);
    }

    fn push_scrollback(&mut self, mut row: Row) {
        let t = row
            .cells
            .iter()
            .rposition(|c| *c != Cell::default())
            .map(|i| i + 1)
            .unwrap_or(0);
        row.cells.truncate(t);
        self.scrollback.push_back(row);
        if self.view_offset > 0 {
            self.view_offset += 1;
        }
        // Selections are absolute positions: they stay on their text until lines drop off the top.
        while self.scrollback.len() > self.max_scrollback {
            self.scrollback.pop_front();
            self.view_offset = self.view_offset.min(self.scrollback.len());
            if let Some((a, b)) = self.selection {
                self.selection = if a.0 == 0 || b.0 == 0 {
                    None
                } else {
                    Some(((a.0 - 1, a.1), (b.0 - 1, b.1)))
                };
            }
        }
    }

    // ------------------------------------------------------------ selection

    pub fn select(&mut self, anchor: Pos, head: Pos) {
        self.selection = Some((anchor, head));
        self.touch_all();
    }
    pub fn clear_selection(&mut self) {
        if self.selection.take().is_some() {
            self.touch_all();
        }
    }
    fn ordered(&self) -> Option<(Pos, Pos)> {
        let (a, b) = self.selection?;
        Some(if a <= b { (a, b) } else { (b, a) })
    }
    /// Whether the cell at absolute `pos` is selected (the end column is exclusive).
    pub fn is_selected(&self, abs: usize, col: usize) -> bool {
        match self.ordered() {
            Some((a, b)) => (abs, col) >= a && (abs, col) < b,
            None => false,
        }
    }
    pub fn selection_text(&self) -> String {
        let Some((a, b)) = self.ordered() else {
            return String::new();
        };
        let mut out = String::new();
        for abs in a.0..=b.0.min(self.total_lines() - 1) {
            let row = self.abs_row(abs);
            let from = if abs == a.0 { a.1 } else { 0 };
            let to = if abs == b.0 { b.1 } else { self.cols };
            out.push_str(&row.text(from, to));
            if abs != b.0 && !row.wrapped {
                out.push('\n');
            }
        }
        out
    }

    // ------------------------------------------------------------ resize

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        let alt = self.alt_screen();
        for r in self.lines.iter_mut() {
            r.resize(cols);
        }
        if let Some(saved) = self.alt_saved.as_mut() {
            for r in saved.iter_mut() {
                r.resize(cols);
            }
            saved.resize(rows, Row::new(cols, Color::Default));
        }
        if rows < self.rows {
            // Keep the cursor on screen: the top lines go to the scrollback.
            let over = (self.cur.y + 1).saturating_sub(rows);
            for _ in 0..over {
                let r = self.lines.remove(0);
                if !alt {
                    self.push_scrollback(r);
                }
            }
            self.cur.y -= over;
            self.lines.truncate(rows);
        } else {
            while self.lines.len() < rows {
                self.lines.push(Row::new(cols, Color::Default));
            }
        }
        self.cols = cols;
        self.rows = rows;
        self.top = 0;
        self.bottom = rows - 1;
        self.cur.x = self.cur.x.min(cols - 1);
        self.cur.y = self.cur.y.min(rows - 1);
        self.cur.pending_wrap = false;
        self.saved.x = self.saved.x.min(cols - 1);
        self.saved.y = self.saved.y.min(rows - 1);
        self.tabs = (0..cols).map(|i| i % 8 == 0 && i > 0).collect();
        self.dirty = vec![true; rows];
        self.view_offset = self.view_offset.min(self.scrollback.len());
        self.touch_all();
    }

    // ------------------------------------------------------------ primitives

    fn blank(&self) -> Cell {
        Cell::blank(self.cur.style.bg)
    }

    fn scroll_up_region(&mut self, top: usize, bottom: usize, n: usize) {
        let n = n.min(bottom + 1 - top);
        for _ in 0..n {
            let row = self.lines.remove(top);
            if top == 0 && !self.alt_screen() {
                self.push_scrollback(row);
            }
            self.lines
                .insert(bottom, Row::new(self.cols, self.cur.style.bg));
        }
        for y in top..=bottom {
            self.touch(y);
        }
    }
    fn scroll_down_region(&mut self, top: usize, bottom: usize, n: usize) {
        let n = n.min(bottom + 1 - top);
        for _ in 0..n {
            self.lines.remove(bottom);
            self.lines
                .insert(top, Row::new(self.cols, self.cur.style.bg));
        }
        for y in top..=bottom {
            self.touch(y);
        }
    }
    fn index(&mut self) {
        if self.cur.y == self.bottom {
            self.scroll_up_region(self.top, self.bottom, 1);
        } else if self.cur.y + 1 < self.rows {
            self.cur.y += 1;
        }
    }
    fn reverse_index(&mut self) {
        if self.cur.y == self.top {
            self.scroll_down_region(self.top, self.bottom, 1);
        } else if self.cur.y > 0 {
            self.cur.y -= 1;
        }
    }
    fn goto(&mut self, x: usize, y: usize) {
        let (lo, hi) = if self.cur.origin {
            (self.top, self.bottom)
        } else {
            (0, self.rows - 1)
        };
        self.cur.x = x.min(self.cols - 1);
        self.cur.y = (y + if self.cur.origin { self.top } else { 0 }).clamp(lo, hi);
        self.cur.pending_wrap = false;
    }
    /// Clear cells `[from, to)` of row `y` with the current background; wide halves too.
    fn erase(&mut self, y: usize, from: usize, to: usize) {
        let blank = self.blank();
        let cols = self.cols;
        let row = &mut self.lines[y];
        let to = to.min(cols);
        if from >= to {
            return;
        }
        if from > 0 && row.cells[from].width == 0 {
            row.cells[from - 1] = blank;
        }
        if to < cols && row.cells[to].width == 0 {
            row.cells[to] = blank;
        }
        for c in &mut row.cells[from..to] {
            *c = blank;
        }
        if to == cols {
            row.wrapped = false;
        }
        self.touch(y);
    }
    fn put_char(&mut self, c: char) {
        let c = if self.cur.g[self.cur.gl] == Charset::Graphics {
            graphics(c)
        } else {
            c
        };
        let w = match c.width() {
            Some(w) if w > 0 => w.min(2),
            _ => return, // combining marks and other zero-width characters are not drawn
        };
        if self.cur.pending_wrap && self.autowrap {
            self.lines[self.cur.y].wrapped = true;
            self.cur.x = 0;
            self.cur.pending_wrap = false;
            self.index();
        }
        if w == 2 && self.cur.x + 1 >= self.cols {
            if self.autowrap && self.cols > 1 {
                let (x, y) = (self.cur.x, self.cur.y);
                self.erase(y, x, x + 1);
                self.lines[self.cur.y].wrapped = true;
                self.cur.x = 0;
                self.index();
            } else {
                return;
            }
        }
        let (x, y, cols) = (self.cur.x, self.cur.y, self.cols);
        let style = self.cur.style;
        if self.insert {
            let row = &mut self.lines[y].cells;
            for _ in 0..w {
                row.insert(x, Cell::blank(style.bg));
            }
            row.truncate(cols);
            if row[cols - 1].width == 2 {
                row[cols - 1] = Cell::blank(style.bg);
            }
        }
        let blank = self.blank();
        let row = &mut self.lines[y].cells;
        // Overwriting half of a wide character clears its other half.
        if row[x].width == 0 && x > 0 {
            row[x - 1] = blank;
        }
        if x + w < cols && row[x + w].width == 0 {
            row[x + w] = blank;
        }
        if w == 1 && row[x].width == 2 && x + 1 < cols {
            row[x + 1] = blank;
        }
        row[x] = Cell {
            ch: c,
            width: w as u8,
            style,
        };
        if w == 2 {
            row[x + 1] = Cell {
                ch: ' ',
                width: 0,
                style,
            };
        }
        self.touch(y);
        self.last_char = Some(c);
        if x + w >= cols {
            self.cur.x = cols - 1;
            self.cur.pending_wrap = self.autowrap;
        } else {
            self.cur.x = x + w;
        }
    }

    fn tab(&mut self, n: usize) {
        for _ in 0..n {
            let mut x = self.cur.x + 1;
            while x < self.cols - 1 && !self.tabs[x] {
                x += 1;
            }
            self.cur.x = x.min(self.cols - 1);
        }
        self.cur.pending_wrap = false;
    }
    fn back_tab(&mut self, n: usize) {
        for _ in 0..n {
            let mut x = self.cur.x.saturating_sub(1);
            while x > 0 && !self.tabs[x] {
                x -= 1;
            }
            self.cur.x = x;
        }
        self.cur.pending_wrap = false;
    }

    fn save_cursor(&mut self) {
        self.saved = self.cur;
    }
    fn restore_cursor(&mut self) {
        self.cur = self.saved;
        self.cur.x = self.cur.x.min(self.cols - 1);
        self.cur.y = self.cur.y.min(self.rows - 1);
    }

    fn enter_alt(&mut self, save: bool, clear: bool) {
        if save {
            self.alt_saved_cursor = self.cur;
        }
        if self.alt_saved.is_none() {
            let blank = (0..self.rows)
                .map(|_| Row::new(self.cols, Color::Default))
                .collect();
            self.alt_saved = Some(std::mem::replace(&mut self.lines, blank));
        } else if clear {
            self.lines = (0..self.rows)
                .map(|_| Row::new(self.cols, Color::Default))
                .collect();
        }
        self.view_offset = 0;
        self.touch_all();
    }
    fn leave_alt(&mut self, restore: bool) {
        if let Some(p) = self.alt_saved.take() {
            self.lines = p;
            self.lines
                .resize(self.rows, Row::new(self.cols, Color::Default));
        }
        if restore {
            self.cur = self.alt_saved_cursor;
            self.cur.x = self.cur.x.min(self.cols - 1);
            self.cur.y = self.cur.y.min(self.rows - 1);
        }
        self.touch_all();
    }

    fn set_mode(&mut self, private: bool, mode: u16, on: bool) {
        if !private {
            match mode {
                4 => self.insert = on,
                20 => self.newline_mode = on,
                _ => {}
            }
            return;
        }
        match mode {
            1 => self.app_cursor = on,
            6 => {
                self.cur.origin = on;
                self.goto(0, 0);
            }
            7 => self.autowrap = on,
            9 => self.mouse = if on { Mouse::X10 } else { Mouse::Off },
            25 => {
                self.cursor_visible = on;
                let y = self.cur.y;
                self.touch(y);
            }
            47 | 1047 => {
                if on {
                    self.enter_alt(false, mode == 1047);
                } else {
                    self.leave_alt(false);
                }
            }
            1048 => {
                if on {
                    self.save_cursor()
                } else {
                    self.restore_cursor()
                }
            }
            1049 => {
                if on {
                    self.save_cursor();
                    self.enter_alt(true, true);
                    self.lines = (0..self.rows)
                        .map(|_| Row::new(self.cols, Color::Default))
                        .collect();
                } else {
                    self.leave_alt(true);
                }
            }
            1000 => self.mouse = if on { Mouse::Normal } else { Mouse::Off },
            1002 => self.mouse = if on { Mouse::Button } else { Mouse::Off },
            1003 => self.mouse = if on { Mouse::Any } else { Mouse::Off },
            1004 => self.focus_events = on,
            1006 => self.sgr_mouse = on,
            2004 => self.bracketed_paste = on,
            _ => {}
        }
    }

    fn sgr(&mut self, params: &Params) {
        let ps: Vec<&[u16]> = params.iter().collect();
        if ps.is_empty() {
            self.cur.style = Style::default();
            return;
        }
        let st = &mut self.cur.style;
        let mut i = 0;
        while i < ps.len() {
            let p = ps[i];
            let code = p[0];
            let ext = |i: &mut usize| -> Option<Color> {
                // 38;5;n / 38;2;r;g;b, or the colon forms 38:5:n / 38:2:[cs]:r:g:b
                if p.len() > 1 {
                    return match p[1] {
                        5 if p.len() > 2 => Some(Color::Idx(p[2] as u8)),
                        2 if p.len() >= 6 => Some(Color::Rgb(p[3] as u8, p[4] as u8, p[5] as u8)),
                        2 if p.len() == 5 => Some(Color::Rgb(p[2] as u8, p[3] as u8, p[4] as u8)),
                        _ => None,
                    };
                }
                match ps.get(*i + 1).map(|x| x[0]) {
                    Some(5) => {
                        let n = ps.get(*i + 2).map(|x| x[0]);
                        *i += 2;
                        n.map(|n| Color::Idx(n as u8))
                    }
                    Some(2) => {
                        let c = (ps.get(*i + 2), ps.get(*i + 3), ps.get(*i + 4));
                        *i += 4;
                        match c {
                            (Some(r), Some(g), Some(b)) => {
                                Some(Color::Rgb(r[0] as u8, g[0] as u8, b[0] as u8))
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                }
            };
            match code {
                0 => *st = Style::default(),
                1 => st.flags |= BOLD,
                2 => st.flags |= DIM,
                3 => st.flags |= ITALIC,
                4 => {
                    if p.get(1) == Some(&0) {
                        st.flags &= !UNDERLINE
                    } else {
                        st.flags |= UNDERLINE
                    }
                }
                5 | 6 => st.flags |= BLINK,
                7 => st.flags |= INVERSE,
                8 => st.flags |= HIDDEN,
                9 => st.flags |= STRIKE,
                21 => st.flags |= UNDERLINE,
                22 => st.flags &= !(BOLD | DIM),
                23 => st.flags &= !ITALIC,
                24 => st.flags &= !UNDERLINE,
                25 => st.flags &= !BLINK,
                27 => st.flags &= !INVERSE,
                28 => st.flags &= !HIDDEN,
                29 => st.flags &= !STRIKE,
                30..=37 => st.fg = Color::Idx((code - 30) as u8),
                38 => {
                    if let Some(c) = ext(&mut i) {
                        st.fg = c
                    }
                }
                39 => st.fg = Color::Default,
                40..=47 => st.bg = Color::Idx((code - 40) as u8),
                48 => {
                    if let Some(c) = ext(&mut i) {
                        st.bg = c
                    }
                }
                49 => st.bg = Color::Default,
                58 => {
                    let _ = ext(&mut i); // underline colour: not drawn
                }
                90..=97 => st.fg = Color::Idx((code - 90 + 8) as u8),
                100..=107 => st.bg = Color::Idx((code - 100 + 8) as u8),
                _ => {}
            }
            i += 1;
        }
    }
}

impl Perform for Screen {
    fn print(&mut self, c: char) {
        self.put_char(c);
    }

    fn execute(&mut self, b: u8) {
        match b {
            0x07 => self.bell = true,
            0x08 => {
                if self.cur.pending_wrap {
                    self.cur.pending_wrap = false;
                } else if self.cur.x > 0 {
                    self.cur.x -= 1;
                }
            }
            0x09 => self.tab(1),
            0x0a..=0x0c => {
                if self.newline_mode {
                    self.cur.x = 0;
                }
                self.cur.pending_wrap = false;
                self.index();
            }
            0x0d => {
                self.cur.x = 0;
                self.cur.pending_wrap = false;
            }
            0x0e => self.cur.gl = 1,
            0x0f => self.cur.gl = 0,
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, inter: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }
        let p: Vec<u16> = params.iter().map(|s| s[0]).collect();
        let arg = |i: usize, d: usize| -> usize {
            match p.get(i) {
                Some(&0) | None => d,
                Some(&v) => v as usize,
            }
        };
        let private = inter.first() == Some(&b'?');
        let (x, y) = (self.cur.x, self.cur.y);
        match (action, inter) {
            ('@', []) => {
                let n = arg(0, 1).min(self.cols - x);
                let blank = self.blank();
                let row = &mut self.lines[y].cells;
                for _ in 0..n {
                    row.insert(x, blank);
                }
                row.truncate(self.cols);
                self.touch(y);
            }
            ('A', []) => {
                let lo = if y >= self.top { self.top } else { 0 };
                self.cur.y = y.saturating_sub(arg(0, 1)).max(lo);
                self.cur.pending_wrap = false;
            }
            ('B', []) | ('e', []) => {
                let hi = if y <= self.bottom {
                    self.bottom
                } else {
                    self.rows - 1
                };
                self.cur.y = (y + arg(0, 1)).min(hi);
                self.cur.pending_wrap = false;
            }
            ('C', []) | ('a', []) => {
                self.cur.x = (x + arg(0, 1)).min(self.cols - 1);
                self.cur.pending_wrap = false;
            }
            ('D', []) => {
                self.cur.x = x.min(self.cols - 1).saturating_sub(arg(0, 1));
                self.cur.pending_wrap = false;
            }
            ('E', []) => {
                self.cur.y = (y + arg(0, 1)).min(self.bottom.max(y));
                self.cur.x = 0;
                self.cur.pending_wrap = false;
            }
            ('F', []) => {
                self.cur.y =
                    y.saturating_sub(arg(0, 1))
                        .max(if y >= self.top { self.top } else { 0 });
                self.cur.x = 0;
                self.cur.pending_wrap = false;
            }
            ('G', []) | ('`', []) => {
                self.cur.x = (arg(0, 1) - 1).min(self.cols - 1);
                self.cur.pending_wrap = false;
            }
            ('H', []) | ('f', []) => self.goto(arg(1, 1) - 1, arg(0, 1) - 1),
            ('I', []) => self.tab(arg(0, 1)),
            ('Z', []) => self.back_tab(arg(0, 1)),
            ('J', _) => {
                let (cols, rows) = (self.cols, self.rows);
                match p.first().copied().unwrap_or(0) {
                    0 => {
                        self.erase(y, x, cols);
                        for r in y + 1..rows {
                            self.erase(r, 0, cols);
                        }
                    }
                    1 => {
                        for r in 0..y {
                            self.erase(r, 0, cols);
                        }
                        self.erase(y, 0, x + 1);
                    }
                    2 => {
                        for r in 0..rows {
                            self.erase(r, 0, cols);
                        }
                    }
                    3 => {
                        self.scrollback.clear();
                        self.view_offset = 0;
                        self.selection = None;
                        self.touch_all();
                    }
                    _ => {}
                }
            }
            ('K', _) => {
                let cols = self.cols;
                match p.first().copied().unwrap_or(0) {
                    0 => self.erase(y, x, cols),
                    1 => self.erase(y, 0, x + 1),
                    2 => self.erase(y, 0, cols),
                    _ => {}
                }
            }
            ('L', []) => {
                if y >= self.top && y <= self.bottom {
                    self.scroll_down_region(y, self.bottom, arg(0, 1));
                    self.cur.x = 0;
                }
            }
            ('M', []) => {
                if y >= self.top && y <= self.bottom {
                    let n = arg(0, 1).min(self.bottom + 1 - y);
                    for _ in 0..n {
                        self.lines.remove(y);
                        self.lines
                            .insert(self.bottom, Row::new(self.cols, self.cur.style.bg));
                    }
                    for r in y..=self.bottom {
                        self.touch(r);
                    }
                    self.cur.x = 0;
                }
            }
            ('P', []) => {
                let n = arg(0, 1).min(self.cols - x);
                let blank = self.blank();
                let row = &mut self.lines[y].cells;
                for _ in 0..n {
                    row.remove(x);
                    row.push(blank);
                }
                self.touch(y);
            }
            ('S', []) => self.scroll_up_region(self.top, self.bottom, arg(0, 1)),
            ('T', []) => self.scroll_down_region(self.top, self.bottom, arg(0, 1)),
            ('X', []) => {
                let n = arg(0, 1);
                self.erase(y, x, x + n);
            }
            ('b', []) => {
                if let Some(c) = self.last_char {
                    for _ in 0..arg(0, 1).min(65535) {
                        self.put_char(c);
                    }
                }
            }
            ('c', []) => {
                if p.first().copied().unwrap_or(0) == 0 {
                    self.responses.push_str("\x1b[?1;2c");
                }
            }
            ('c', [b'>']) => self.responses.push_str("\x1b[>0;276;0c"),
            ('d', []) => {
                let row = arg(0, 1) - 1;
                let x = self.cur.x;
                self.goto(x, row);
            }
            ('g', []) => match p.first().copied().unwrap_or(0) {
                0 => {
                    if x < self.cols {
                        self.tabs[x] = false
                    }
                }
                3 => self.tabs.iter_mut().for_each(|t| *t = false),
                _ => {}
            },
            ('h', _) | ('l', _) => {
                for &m in &p {
                    self.set_mode(private, m, action == 'h');
                }
            }
            ('m', []) => self.sgr(params),
            ('n', []) => match p.first().copied().unwrap_or(0) {
                5 => self.responses.push_str("\x1b[0n"),
                6 => {
                    let row = if self.cur.origin { y - self.top } else { y };
                    self.responses.push_str(&format!(
                        "\x1b[{};{}R",
                        row + 1,
                        x.min(self.cols - 1) + 1
                    ));
                }
                _ => {}
            },
            ('r', []) => {
                let top = arg(0, 1) - 1;
                let bottom = arg(1, self.rows).min(self.rows) - 1;
                if top < bottom {
                    self.top = top;
                    self.bottom = bottom;
                    self.goto(0, 0);
                }
            }
            ('s', []) => self.save_cursor(),
            ('u', []) => self.restore_cursor(),
            ('q', [b' ']) => self.cursor_shape = p.first().copied().unwrap_or(0),
            ('p', [b'!']) => {
                // DECSTR soft reset
                self.cur.style = Style::default();
                self.cursor_visible = true;
                self.app_cursor = false;
                self.insert = false;
                self.cur.origin = false;
                self.autowrap = true;
                self.top = 0;
                self.bottom = self.rows - 1;
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, inter: &[u8], ignore: bool, b: u8) {
        if ignore {
            return;
        }
        match (inter, b) {
            ([], b'7') => self.save_cursor(),
            ([], b'8') => self.restore_cursor(),
            ([], b'D') => self.index(),
            ([], b'E') => {
                self.cur.x = 0;
                self.index();
            }
            ([], b'H') => {
                let x = self.cur.x;
                if x < self.cols {
                    self.tabs[x] = true;
                }
            }
            ([], b'M') => self.reverse_index(),
            ([], b'c') => self.reset(),
            ([], b'=') => self.app_keypad = true,
            ([], b'>') => self.app_keypad = false,
            ([b'('], c) => {
                self.cur.g[0] = if c == b'0' {
                    Charset::Graphics
                } else {
                    Charset::Ascii
                }
            }
            ([b')'], c) => {
                self.cur.g[1] = if c == b'0' {
                    Charset::Graphics
                } else {
                    Charset::Ascii
                }
            }
            ([b'#'], b'8') => {
                for y in 0..self.rows {
                    for c in self.lines[y].cells.iter_mut() {
                        *c = Cell {
                            ch: 'E',
                            width: 1,
                            style: Style::default(),
                        };
                    }
                    self.touch(y);
                }
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell: bool) {
        if let (Some(&k), Some(v)) = (params.first(), params.get(1))
            && (k == b"0" || k == b"2")
        {
            self.title = String::from_utf8_lossy(v).into_owned();
        }
    }
}

/// xterm's 256-colour palette entry for 16..=255 as RGB.
pub fn palette_256(i: u8) -> (u8, u8, u8) {
    match i {
        16..=231 => {
            let i = i - 16;
            let v = |n: u8| if n == 0 { 0 } else { 55 + n * 40 };
            (v(i / 36), v((i / 6) % 6), v(i % 6))
        }
        232..=255 => {
            let g = 8 + (i - 232) * 10;
            (g, g, g)
        }
        _ => (0, 0, 0),
    }
}

/// Mouse report for a cell (0-based `x`, `y`). `button`: 0 left, 1 middle, 2 right, 3 release
/// (legacy), 64/65 wheel up/down; `motion` adds 32. Modifiers: shift 4, alt 8, ctrl 16.
pub fn mouse_report(
    sgr: bool,
    button: u8,
    x: usize,
    y: usize,
    release: bool,
    motion: bool,
    mods: u8,
) -> String {
    let b = button + if motion { 32 } else { 0 } + mods;
    if sgr {
        format!(
            "\x1b[<{};{};{}{}",
            b,
            x + 1,
            y + 1,
            if release { 'm' } else { 'M' }
        )
    } else {
        let b = if release {
            3 + mods + if motion { 32 } else { 0 }
        } else {
            b
        };
        let enc = |v: usize| char::from_u32((v.min(222) + 33) as u32).unwrap_or(' ');
        format!(
            "\x1b[M{}{}{}",
            char::from_u32(b as u32 + 32).unwrap_or(' '),
            enc(x),
            enc(y)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &Screen, y: usize) -> String {
        s.line(y).text(0, s.cols)
    }

    #[test]
    fn print_wrap_and_cursor() {
        let mut s = Screen::new(5, 3);
        s.write(b"hello world");
        assert_eq!(text(&s, 0), "hello");
        assert_eq!(text(&s, 1), " worl");
        assert_eq!(text(&s, 2), "d");
        assert!(s.line(0).wrapped);
        assert_eq!(s.cursor(), (1, 2));
        s.write(b"\r\n\r\nx");
        assert_eq!(s.scrollback.len(), 2);
        assert_eq!(s.scrollback[0].text(0, 5), "hello");
        assert_eq!(text(&s, 2), "x");
    }

    #[test]
    fn pending_wrap_at_last_column() {
        let mut s = Screen::new(3, 2);
        s.write(b"abc");
        assert_eq!(s.cursor(), (2, 0));
        s.write(b"\rX");
        assert_eq!(text(&s, 0), "Xbc");
        s.write(b"\x1b[3Gz\x1b[6n");
        assert_eq!(s.responses, "\x1b[1;3R");
    }

    #[test]
    fn cursor_moves_and_erase() {
        let mut s = Screen::new(10, 4);
        s.write(b"0123456789\x1b[1;5H\x1b[K");
        assert_eq!(text(&s, 0), "0123");
        s.write(b"\x1b[2;1Habc\x1b[2D\x1b[1P");
        assert_eq!(text(&s, 1), "ac");
        s.write(b"\x1b[1@");
        assert_eq!(text(&s, 1), "a c");
        s.write(b"\x1b[2J");
        assert!((0..4).all(|y| text(&s, y).is_empty()));
        s.write(b"\x1b[3;3Hq\x1b[A\x1b[Cw");
        assert_eq!(text(&s, 1), "    w");
    }

    #[test]
    fn sgr_colours() {
        let mut s = Screen::new(10, 2);
        s.write(b"\x1b[1;31ma\x1b[38;5;200mb\x1b[48;2;1;2;3mc\x1b[38:2::9:8:7md\x1b[0;94;7me");
        let c = &s.line(0).cells;
        assert_eq!(c[0].style.fg, Color::Idx(1));
        assert!(c[0].style.flags & BOLD != 0);
        assert_eq!(c[1].style.fg, Color::Idx(200));
        assert_eq!(c[2].style.bg, Color::Rgb(1, 2, 3));
        assert_eq!(c[3].style.fg, Color::Rgb(9, 8, 7));
        assert_eq!(c[4].style.fg, Color::Idx(12));
        assert!(c[4].style.flags & INVERSE != 0 && c[4].style.flags & BOLD == 0);
        assert_eq!(palette_256(16), (0, 0, 0));
        assert_eq!(palette_256(231), (255, 255, 255));
        assert_eq!(palette_256(232), (8, 8, 8));
    }

    #[test]
    fn scroll_region_and_reverse_index() {
        let mut s = Screen::new(4, 4);
        s.write(b"a\r\nb\r\nc\r\nd");
        s.write(b"\x1b[2;3r\x1b[3;1H\n");
        assert_eq!(
            (0..4).map(|y| text(&s, y)).collect::<Vec<_>>(),
            ["a", "c", "", "d"]
        );
        assert!(
            s.scrollback.is_empty(),
            "a region scroll keeps the scrollback"
        );
        s.write(b"\x1b[2;1H\x1bM");
        assert_eq!(
            (0..4).map(|y| text(&s, y)).collect::<Vec<_>>(),
            ["a", "", "c", "d"]
        );
        s.write(b"\x1b[r\x1b[1;1H\x1b[2L");
        assert_eq!(
            (0..4).map(|y| text(&s, y)).collect::<Vec<_>>(),
            ["", "", "a", ""]
        );
    }

    #[test]
    fn alt_screen_restores_primary() {
        let mut s = Screen::new(6, 2);
        s.write(b"shell$ ");
        s.write(b"\x1b[?1049h\x1b[Hvim");
        assert!(s.alt_screen());
        assert_eq!(text(&s, 0), "vim");
        s.write(b"\x1b[?1049l");
        assert!(!s.alt_screen());
        assert_eq!(text(&s, 0), "shell$");
        assert_eq!(s.cursor(), (1, 1));
    }

    #[test]
    fn wide_chars_and_line_drawing() {
        let mut s = Screen::new(5, 2);
        s.write("a漢b".as_bytes());
        let c = &s.line(0).cells;
        assert_eq!(
            (c[1].ch, c[1].width, c[2].width, c[3].ch),
            ('漢', 2, 0, 'b')
        );
        assert_eq!(text(&s, 0), "a漢b");
        s.write("\r\x1b[2C x".as_bytes()); // overwrite the spacer half
        assert_eq!(s.line(0).cells[1].ch, ' ');
        s.write("\x1b(0\r\nlqk\x1b(B".as_bytes());
        assert_eq!(text(&s, 1), "┌─┐");
        let mut w = Screen::new(3, 2);
        w.write("ab漢".as_bytes());
        assert_eq!(text(&w, 0), "ab");
        assert_eq!(text(&w, 1), "漢");
    }

    #[test]
    fn modes_and_replies() {
        let mut s = Screen::new(10, 3);
        s.write(b"\x1b[?1h\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[c\x1b[>c\x1b[5n\x1b[?25l");
        assert!(s.app_cursor && s.bracketed_paste && s.sgr_mouse && !s.cursor_visible);
        assert_eq!(s.mouse, Mouse::Normal);
        assert_eq!(s.responses, "\x1b[?1;2c\x1b[>0;276;0c\x1b[0n");
        s.write(b"\x1b[?1l\x1b[?1000l");
        assert!(!s.app_cursor);
        assert_eq!(s.mouse, Mouse::Off);
        s.write(b"\x1b]2;my title\x07");
        assert_eq!(s.title, "my title");
    }

    #[test]
    fn scrollback_viewport_and_selection() {
        let mut s = Screen::new(6, 2);
        for i in 0..5 {
            s.write(format!("line{i}\r\n").as_bytes());
        }
        assert_eq!(s.scrollback.len(), 4);
        s.scroll_lines(-2);
        assert_eq!(s.view_row(0).text(0, 6), "line2");
        s.scroll_lines(-100);
        assert_eq!(s.view_offset, 4);
        s.scroll_to_bottom();
        assert_eq!(s.view_offset, 0);
        s.select((1, 2), (2, 3));
        assert_eq!(s.selection_text(), "ne1\nlin");
        assert!(s.is_selected(1, 2) && !s.is_selected(2, 3));
        let mut w = Screen::new(3, 3);
        w.write(b"abcdef");
        w.select((0, 0), (1, 3));
        assert_eq!(w.selection_text(), "abcdef", "soft-wrapped lines join");
    }

    #[test]
    fn resize_keeps_cursor_line() {
        let mut s = Screen::new(4, 4);
        s.write(b"a\r\nb\r\nc\r\nd");
        s.resize(3, 2);
        assert_eq!(text(&s, 0), "c");
        assert_eq!(text(&s, 1), "d");
        assert_eq!(s.scrollback.len(), 2);
        assert_eq!(s.cursor(), (1, 1));
        s.resize(5, 3);
        assert_eq!((s.cols, s.rows), (5, 3));
        s.write(b"\x1b[3;5Hz");
        assert_eq!(text(&s, 2), "    z");
    }

    #[test]
    fn mouse_reports() {
        assert_eq!(mouse_report(true, 0, 4, 2, false, false, 0), "\x1b[<0;5;3M");
        assert_eq!(mouse_report(true, 0, 4, 2, true, false, 0), "\x1b[<0;5;3m");
        assert_eq!(
            mouse_report(true, 65, 0, 0, false, false, 0),
            "\x1b[<65;1;1M"
        );
        assert_eq!(mouse_report(false, 0, 0, 0, false, false, 0), "\x1b[M !!");
        assert_eq!(mouse_report(false, 0, 0, 0, true, false, 0), "\x1b[M#!!");
    }

    #[test]
    fn tabs_rep_and_utf8_split() {
        let mut s = Screen::new(20, 2);
        s.write(b"a\tb\x1b[3b");
        assert_eq!(text(&s, 0), "a       bbbb");
        let mut u = Screen::new(5, 1);
        let bytes = "ü".as_bytes();
        u.write(&bytes[..1]);
        u.write(&bytes[1..]);
        assert_eq!(text(&u, 0), "ü");
    }
}
