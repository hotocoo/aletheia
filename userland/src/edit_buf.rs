//! The editor's text, cursor, scrolling and key parser (ADR-320). No syscalls, so the host tests
//! it (`kernel-core/tests/editbuf.rs`).

/// The largest text it holds: one page, because a read's buffer must lie in one (ADR-214).
pub const CAP: usize = 4096;
/// Text cells on screen.
pub const COLS: usize = 40;
pub const ROWS: usize = 19;

/// The keys the desktop sends only a program's window (`kernel_core::appwin`).
pub const SAVE: u8 = 0x80;
pub const QUIT: u8 = 0x81;
pub const PAGE_UP: u8 = 0x82;
pub const PAGE_DOWN: u8 = 0x83;

const ESC: u8 = 0x1B;

/// What text is: printable ASCII, tabs and newlines. Anything else is never opened, so a save
/// cannot alter it.
pub fn is_text(b: u8) -> bool {
    matches!(b, 0x20..=0x7E | b'\t' | b'\n')
}

/// What a key asks of the program around the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Save,
    Quit,
}

pub struct Editor {
    buf: [u8; CAP],
    len: usize,
    /// Byte offset of the cursor, `0..=len`.
    pub cursor: usize,
    /// First line and column shown.
    pub top: usize,
    pub left: usize,
    /// The column vertical moves aim for.
    goal: usize,
    /// Changed since it was loaded or saved.
    pub changed: bool,
    /// Where an escape sequence stands: 0 none, 1 after ESC, else after `ESC [`.
    esc: u8,
    param: u8,
}

impl Editor {
    pub const fn new() -> Self {
        Editor {
            buf: [0; CAP],
            len: 0,
            cursor: 0,
            top: 0,
            left: 0,
            goal: 0,
            changed: false,
            esc: 0,
            param: 0,
        }
    }

    /// Take an object's bytes. `false`, taking nothing, when it is too large or not text.
    pub fn load(&mut self, text: &[u8]) -> bool {
        if text.len() > CAP || !text.iter().all(|&b| is_text(b)) {
            return false;
        }
        self.buf[..text.len()].copy_from_slice(text);
        self.len = text.len();
        true
    }

    pub fn text(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// `false` when the buffer is full.
    pub fn insert(&mut self, b: u8) -> bool {
        if self.len == CAP || !is_text(b) {
            return false;
        }
        self.buf.copy_within(self.cursor..self.len, self.cursor + 1);
        self.buf[self.cursor] = b;
        self.len += 1;
        self.cursor += 1;
        self.changed = true;
        self.settle();
        true
    }

    pub fn delete(&mut self) {
        if self.cursor < self.len {
            self.buf.copy_within(self.cursor + 1..self.len, self.cursor);
            self.len -= 1;
            self.changed = true;
        }
        self.settle();
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.delete();
        }
    }

    fn line_start(&self, at: usize) -> usize {
        let before = &self.buf[..at];
        before
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1)
    }

    fn line_end(&self, at: usize) -> usize {
        let after = &self.buf[at..self.len];
        after
            .iter()
            .position(|&b| b == b'\n')
            .map_or(self.len, |i| at + i)
    }

    /// The cursor's line and column, from 0.
    pub fn position(&self) -> (usize, usize) {
        let line = self.buf[..self.cursor]
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        (line, self.cursor - self.line_start(self.cursor))
    }

    /// Put the cursor on `line` (the last one when past it), as near `col` as the line reaches.
    fn go(&mut self, line: usize, col: usize) {
        let mut start = 0;
        for _ in 0..line {
            let end = self.line_end(start);
            if end == self.len {
                break;
            }
            start = end + 1;
        }
        self.cursor = (start + col).min(self.line_end(start));
        self.scroll();
    }

    /// After an edit or a horizontal move: this column is the one to aim for.
    fn settle(&mut self) {
        self.goal = self.position().1;
        self.scroll();
    }

    /// Keep the cursor on screen.
    fn scroll(&mut self) {
        let (line, col) = self.position();
        self.top = self.top.clamp((line + 1).saturating_sub(ROWS), line);
        self.left = self.left.clamp((col + 1).saturating_sub(COLS), col);
    }

    /// A click on screen cell (`row`, `col`).
    pub fn click(&mut self, row: usize, col: usize) {
        self.go(self.top + row, self.left + col);
        self.goal = self.position().1;
    }

    /// One byte from the window. Escape sequences arrive a byte at a time (`ESC [ A`, `ESC [ 3 ~`).
    pub fn key(&mut self, b: u8) -> Action {
        match (self.esc, b) {
            (0, ESC) => self.esc = 1,
            (1, b'[') => (self.esc, self.param) = (2, 0),
            (2, b'0'..=b'9') => self.param = b - b'0',
            (2, _) => {
                self.esc = 0;
                self.escape(b);
            }
            _ => {
                self.esc = 0;
                match b {
                    SAVE => return Action::Save,
                    QUIT => return Action::Quit,
                    PAGE_UP | PAGE_DOWN => {
                        let line = self.position().0;
                        let to = if b == PAGE_UP {
                            line.saturating_sub(ROWS)
                        } else {
                            line + ROWS
                        };
                        self.go(to, self.goal);
                    }
                    b'\r' => {
                        self.insert(b'\n');
                    }
                    0x08 | 0x7F => self.backspace(),
                    _ => {
                        self.insert(b);
                    }
                }
            }
        }
        Action::None
    }

    fn escape(&mut self, last: u8) {
        let line = self.position().0;
        match last {
            b'A' if line > 0 => self.go(line - 1, self.goal),
            b'B' => self.go(line + 1, self.goal),
            b'C' => {
                self.cursor = (self.cursor + 1).min(self.len);
                self.settle();
            }
            b'D' => {
                self.cursor = self.cursor.saturating_sub(1);
                self.settle();
            }
            b'H' => {
                self.cursor = self.line_start(self.cursor);
                self.settle();
            }
            b'F' => {
                self.cursor = self.line_end(self.cursor);
                self.settle();
            }
            b'~' if self.param == 3 => self.delete(),
            _ => {}
        }
    }
}
