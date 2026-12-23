//! The terminal window's text: a character grid the console writes into and the compositor
//! paints from (ALET-P2-021's text rung, ADR-083).
//!
//! ADR-080 gave the live desktop a window nobody could read: keystrokes reached its queue, the
//! queue was drained by nobody, and the window showed a border. This module is the text INSIDE
//! the window — the console's own byte stream, rendered as glyphs — kept deliberately small and
//! exact:
//!
//! * **The alphabet is the console's.** The grid accepts the bytes the console EMITS: printable
//!   ASCII lands in a cell, `\n` ends the line, `\r` returns to the column, backspace erases,
//!   and the editor's `ESC [ ... <final>` control sequences are consumed without painting (the
//!   grid is not a terminal emulator with cursor addressing; it shows the console's output
//!   stream the way a paper teletype would). Anything else is dropped and COUNTED — nothing
//!   unknown is ever drawn.
//! * **Scrolling is exact.** A newline on the last row moves every row up one and clears the
//!   last; a wrap at the right edge is a newline. Pixel-exact, so a proof can predict the grid.
//! * **Rendering is a pure function of the cells.** [`TextGrid::render_packed`] writes the
//!   1-bpp row-major buffer [`crate::compositor::Compositor::fill_packed`] expects (bit `i` is
//!   pixel `i`, LSB first, a cell is one 8x8 glyph of [`crate::font8x8`]) into a caller-owned
//!   buffer — no allocation per frame, on a heap that never frees (ADR-063).
//! * **A title band above the text** (`TITLE_H` pixels) belongs to the window: solid ink with
//!   the window's name knocked out, the strip a pointer drags the window by (ADR-083).

use crate::font8x8;
use alloc::vec::Vec;

/// Glyph cell size in pixels (the font is 8x8, single-struck here).
pub const CELL: u32 = 8;
/// Height of the title band above the text rows.
pub const TITLE_H: u32 = 10;
/// Width of the CLOSE BOX at the right end of the title band (ADR-084). The band is painted
/// here and hit-tested in [`crate::wm`] from this same constant, so a user can never click a
/// close box that is drawn somewhere else.
pub const CLOSE_W: u32 = 10;
/// Width of each title-bar lifecycle control (minimize, maximize, close).
pub const CONTROL_W: u32 = 10;
/// Size of the resize grips, painted and hit-tested from this same constant.
pub const RESIZE_W: u32 = 10;
/// What a logout prints (ADR-322): xterm's "erase scrollback". This grid forgets its screen too.
pub const FORGET: &str = "\x1b[3J";
/// Width of one kept history row (ADR-322): the widest grid a 1280-pixel logical desktop makes.
/// Fixed, so a resize never reflows or reallocates the history.
/// shortcut: a wider window's rows are cut here; raise it when a desktop needs more.
pub const HISTORY_COLS: u32 = 160;
/// Bytes the clipboard holds (ADR-323): one full line of the console's editor.
pub const CLIP_CAP: usize = crate::shell::MAX_LINE;

/// Small windows do not get a resize grip: the handle must not consume most of a tiny client
/// area. The manager uses this same predicate for hit-testing.
pub fn has_resize_grip(width: u32, height: u32) -> bool {
    width >= RESIZE_W * 2 && height >= TITLE_H + RESIZE_W * 2
}

/// Does a window this wide carry a close box? A band with no room for a name beside the box
/// carries none at all — the alternative is a chrome that is nearly all close box, where every
/// press near the top destroys the window. One predicate, used by the painter here and by the
/// hit test in [`crate::wm`], so painted and clickable can never disagree.
pub fn has_close_box(width: u32) -> bool {
    width >= CLOSE_W * 2
}

/// Does the title bar have room for the full minimize/maximize/close control set?
pub fn has_window_controls(width: u32) -> bool {
    width >= CONTROL_W * 3
}

/// The grid: `cols` x `rows` cells of the console's alphabet, a write cursor, and counters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextGrid {
    cols: u32,
    rows: u32,
    cells: Vec<u8>,
    col: u32,
    row: u32,
    /// Inside an `ESC [` sequence: bytes are consumed until the final byte (0x40..=0x7E).
    csi: u8, // 0 = none, 1 = saw ESC, 2 = in CSI, 3 = the parameter is "3" so far, 4 = other
    /// Lines completed (newlines seen or wraps taken) since creation.
    lines: u64,
    /// Bytes refused: not printable, not a control this grid models.
    refused: u64,
    /// Something changed since the last `take_dirty`.
    dirty: bool,
    /// The other half of a double buffer for `resize` (ADR-182): a resize builds the new layout
    /// here and swaps, so a window dragged through a hundred sizes allocates at most its
    /// high-water size, not a fresh grid per motion event on a heap that never frees.
    spare: Vec<u8>,
    /// Rows that scrolled off the top (ADR-322): a ring of [`HISTORY_COLS`]-wide rows, empty for
    /// a grid that keeps none. Allocated once.
    history: Vec<u8>,
    /// The ring slot the next row goes into, and how many rows it holds.
    head: u32,
    kept: u32,
    /// How many rows above the live screen the view is; 0 shows the live screen.
    view: u32,
    /// The clipboard (ADR-323): [`CLIP_CAP`] bytes in a grid with history, empty in the others.
    clip: Vec<u8>,
    clip_len: usize,
    paste_wanted: bool,
    /// The cell a drag started on, while the button is down; and the first and last cell selected,
    /// in the order dragged. Both are cells of the VIEW, so whatever moves text drops them.
    anchor: Option<u32>,
    selection: Option<(u32, u32)>,
}

impl TextGrid {
    /// A blank grid. `cols`/`rows` are clamped to at least 1 so a degenerate window still works.
    pub fn new(cols: u32, rows: u32) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        TextGrid {
            cols,
            rows,
            cells: alloc::vec![b' '; (cols * rows) as usize],
            col: 0,
            row: 0,
            csi: 0,
            lines: 0,
            refused: 0,
            dirty: true,
            spare: Vec::new(),
            history: Vec::new(),
            head: 0,
            kept: 0,
            view: 0,
            clip: Vec::new(),
            clip_len: 0,
            paste_wanted: false,
            anchor: None,
            selection: None,
        }
    }

    /// A grid that keeps the last `lines` rows that scroll off its top (ADR-322).
    pub fn with_history(cols: u32, rows: u32, lines: u32) -> Self {
        let mut g = Self::new(cols, rows);
        g.history = alloc::vec![b' '; (lines * HISTORY_COLS) as usize];
        g.clip = alloc::vec![0; CLIP_CAP];
        g
    }

    /// Rows the ring can hold.
    fn capacity(&self) -> u32 {
        self.history.len() as u32 / HISTORY_COLS
    }

    /// Rows of history held now.
    pub fn history_len(&self) -> u32 {
        self.kept
    }

    /// How far back the view is, in rows.
    pub fn view(&self) -> u32 {
        self.view
    }

    /// Move the view `rows` back into history (negative: towards the live screen), clamped.
    pub fn scroll_view(&mut self, rows: i32) {
        let to = (self.view as i64 + rows as i64).clamp(0, self.kept as i64) as u32;
        if to != self.view {
            self.drop_selection();
            self.dirty = true;
        }
        self.view = to;
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll_view(i32::MIN);
    }

    /// The byte the view shows at (`col`, `row`): history above, the live screen below it.
    fn shown(&self, col: u32, row: u32) -> u8 {
        if row >= self.view {
            return self.cells[((row - self.view) * self.cols + col) as usize];
        }
        if col >= HISTORY_COLS {
            return b' ';
        }
        let cap = self.capacity();
        let slot = (self.head + cap - self.view + row) % cap;
        self.history[(slot * HISTORY_COLS + col) as usize]
    }

    /// One row as the view shows it, copied into `out`; returns the length without trailing
    /// blanks.
    pub fn shown_line(&self, row: u32, out: &mut [u8]) -> usize {
        let mut end = 0;
        if row < self.rows {
            for (col, slot) in (0..self.cols).zip(out.iter_mut()) {
                *slot = self.shown(col, row);
                if *slot != b' ' {
                    end = col as usize + 1;
                }
            }
        }
        end
    }

    /// The cell under a window-local pixel, clamped into the grid: a drag may leave the window.
    fn cell_at(&self, lx: i32, ly: i32) -> u32 {
        let col = (lx.max(0) as u32 / CELL).min(self.cols - 1);
        let row = ((ly - TITLE_H as i32).max(0) as u32 / CELL).min(self.rows - 1);
        row * self.cols + col
    }

    /// The button went down on the text (ADR-323). Nothing is selected until the pointer moves to
    /// another cell, so a plain click highlights and copies nothing.
    pub fn select_start(&mut self, lx: i32, ly: i32) {
        self.drop_selection();
        self.anchor = Some(self.cell_at(lx, ly));
    }

    pub fn selecting(&self) -> bool {
        self.anchor.is_some()
    }

    pub fn select_to(&mut self, lx: i32, ly: i32) {
        let Some(from) = self.anchor else { return };
        let to = self.cell_at(lx, ly);
        if to != from || self.selection.is_some() {
            self.dirty |= self.selection != Some((from, to));
            self.selection = Some((from, to));
        }
    }

    /// The button came up: what is highlighted is copied. A selection of blanks keeps the old
    /// clipboard. Each row break becomes one space, so the clipboard never holds a line ending.
    pub fn select_end(&mut self) {
        self.anchor = None;
        let Some((a, b)) = self.selection else { return };
        let (lo, hi) = (a.min(b), a.max(b));
        if (lo..=hi).all(|i| self.shown(i % self.cols, i / self.cols) == b' ') {
            return;
        }
        let (mut n, mut end) = (0, 0);
        for i in lo..=hi {
            let (col, row) = (i % self.cols, i / self.cols);
            if col == 0 && i > lo {
                // The row above ends at its last ink, then one space.
                n = end;
                if n < self.clip.len() {
                    self.clip[n] = b' ';
                    n += 1;
                    end = n;
                }
            }
            let ch = self.shown(col, row);
            if n < self.clip.len() {
                self.clip[n] = ch;
                n += 1;
                if ch != b' ' {
                    end = n;
                }
            }
        }
        self.clip_len = end;
    }

    fn drop_selection(&mut self) {
        self.anchor = None;
        self.dirty |= self.selection.take().is_some();
    }

    /// The paste chord was pressed (ADR-323). Latched: only the console knows whether it may.
    pub fn request_paste(&mut self) {
        self.scroll_to_bottom();
        self.paste_wanted = true;
    }

    /// The clipboard, once per request, printable bytes only; returns how many.
    pub fn take_paste(&mut self, out: &mut [u8]) -> usize {
        if !core::mem::take(&mut self.paste_wanted) {
            return 0;
        }
        let text = self.clip[..self.clip_len]
            .iter()
            .filter(|b| (0x20..=0x7E).contains(*b));
        out.iter_mut().zip(text).map(|(to, &b)| *to = b).count()
    }

    /// Keep live row `row` in the history ring, the oldest row giving way.
    fn keep(&mut self, row: u32) {
        let cap = self.capacity();
        if cap == 0 {
            return;
        }
        let w = self.cols.min(HISTORY_COLS) as usize;
        let from = (row * self.cols) as usize;
        let to = (self.head * HISTORY_COLS) as usize;
        let slot = &mut self.history[to..to + HISTORY_COLS as usize];
        slot.fill(b' ');
        slot[..w].copy_from_slice(&self.cells[from..from + w]);
        self.head = (self.head + 1) % cap;
        self.kept = (self.kept + 1).min(cap);
    }

    pub fn cols(&self) -> u32 {
        self.cols
    }
    pub fn rows(&self) -> u32 {
        self.rows
    }
    /// Pixel size of the surface this grid paints: text rows plus the title band.
    pub fn pixel_size(&self) -> (u32, u32) {
        (self.cols * CELL, self.rows * CELL + TITLE_H)
    }

    /// Resize while preserving the top-left intersection of the existing cell grid. New cells
    /// are blank and the cursor is clamped into the new grid.
    pub fn resize(&mut self, cols: u32, rows: u32) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let mut cells = core::mem::take(&mut self.spare);
        cells.clear();
        cells.resize((cols * rows) as usize, b' ');
        let copy_cols = self.cols.min(cols);
        // A grid with history keeps the cursor's row on a shorter screen: the rows above it that
        // no longer fit go into history (ADR-322). Without history the top rows stay, as before.
        let shift = if self.history.is_empty() {
            0
        } else {
            (self.row + 1).saturating_sub(rows)
        };
        for row in 0..shift {
            self.keep(row);
        }
        self.row -= shift;
        self.drop_selection();
        self.view = 0;
        let copy_rows = (self.rows - shift).min(rows);
        for row in 0..copy_rows {
            let old_start = ((row + shift) * self.cols) as usize;
            let new_start = (row * cols) as usize;
            cells[new_start..new_start + copy_cols as usize]
                .copy_from_slice(&self.cells[old_start..old_start + copy_cols as usize]);
        }
        self.cols = cols;
        self.rows = rows;
        self.spare = core::mem::replace(&mut self.cells, cells);
        self.col = self.col.min(cols - 1);
        self.row = self.row.min(rows - 1);
        self.dirty = true;
    }
    pub fn lines(&self) -> u64 {
        self.lines
    }
    pub fn refused(&self) -> u64 {
        self.refused
    }
    pub fn cursor(&self) -> (u32, u32) {
        (self.col, self.row)
    }
    /// Whether anything changed since the last call; clears the flag.
    pub fn take_dirty(&mut self) -> bool {
        core::mem::replace(&mut self.dirty, false)
    }

    /// One row's text, trailing blanks trimmed.
    pub fn line(&self, row: u32) -> &[u8] {
        if row >= self.rows {
            return &[];
        }
        let start = (row * self.cols) as usize;
        let s = &self.cells[start..start + self.cols as usize];
        let end = s
            .iter()
            .rposition(|&b| b != b' ')
            .map(|p| p + 1)
            .unwrap_or(0);
        &s[..end]
    }
    /// The row the cursor is on.
    pub fn current_line(&self) -> &[u8] {
        self.line(self.row)
    }
    /// The last row with any text on it, searching up from the cursor — what a reader sees as
    /// "the last thing the console said" even while the console is mid-line.
    pub fn last_nonblank_line(&self) -> &[u8] {
        let mut r = self.row;
        loop {
            let l = self.line(r);
            if !l.is_empty() || r == 0 {
                return l;
            }
            r -= 1;
        }
    }

    /// Accept one byte of the console's output stream.
    pub fn put(&mut self, b: u8) {
        // New output returns the view to the live screen (ADR-322) and moves text, so what was
        // highlighted is no longer what would be copied.
        self.scroll_to_bottom();
        self.drop_selection();
        match self.csi {
            1 => {
                // After ESC: `[` opens a CSI; anything else ends the escape unpainted.
                self.csi = if b == b'[' { 2 } else { 0 };
                return;
            }
            2..=4 => {
                if (0x40..=0x7E).contains(&b) {
                    if self.csi == 3 && b == b'J' {
                        self.forget();
                    }
                    self.csi = 0;
                } else {
                    self.csi = if self.csi == 2 && b == b'3' { 3 } else { 4 };
                }
                return;
            }
            _ => {}
        }
        match b {
            0x1B => self.csi = 1,
            b'\n' => self.newline(),
            b'\r' => {
                self.col = 0;
            }
            0x08 | 0x7F => {
                if self.col > 0 {
                    self.col -= 1;
                    let i = (self.row * self.cols + self.col) as usize;
                    self.cells[i] = b' ';
                    self.dirty = true;
                }
            }
            0x20..=0x7E => {
                if self.col >= self.cols {
                    self.newline();
                }
                let i = (self.row * self.cols + self.col) as usize;
                self.cells[i] = b;
                self.col += 1;
                self.dirty = true;
            }
            _ => self.refused += 1,
        }
    }

    /// Blank every cell and put the write cursor home. A panel that REPAINTS itself (the
    /// desktop's monitor window, ADR-084) is not a teletype: it says what is true now, rather
    /// than scrolling a history of what was true.
    pub fn clear(&mut self) {
        for c in self.cells.iter_mut() {
            *c = b' ';
        }
        self.col = 0;
        self.row = 0;
        self.csi = 0;
        self.view = 0;
        self.drop_selection();
        self.dirty = true;
    }

    /// Overwrite everything this grid has shown (ADR-322): the next person at a locked console
    /// reads none of it.
    fn forget(&mut self) {
        self.clear();
        self.history.fill(b' ');
        self.spare.fill(b' ');
        self.clip.fill(0);
        self.clip_len = 0;
        self.paste_wanted = false;
        self.head = 0;
        self.kept = 0;
    }

    /// Accept a whole string of the console's output.
    pub fn write(&mut self, s: &[u8]) {
        for &b in s {
            self.put(b);
        }
    }

    fn newline(&mut self) {
        self.col = 0;
        self.lines += 1;
        if self.row + 1 < self.rows {
            self.row += 1;
        } else {
            let w = self.cols as usize;
            self.keep(0);
            self.cells.copy_within(w.., 0);
            let last = (self.rows as usize - 1) * w;
            for c in &mut self.cells[last..] {
                *c = b' ';
            }
        }
        self.dirty = true;
    }

    /// Bytes `render_packed` needs for this grid's surface.
    pub fn packed_len(&self) -> usize {
        let (w, h) = self.pixel_size();
        (w as usize * h as usize).div_ceil(8)
    }

    /// Paint the title band and every cell into `out` (row-major 1-bpp, LSB first — exactly
    /// what `Compositor::fill_packed` consumes). `out` is resized to `packed_len` once and
    /// then reused; nothing else is allocated. Returns false if `title` had a byte the font
    /// cannot serve (it is painted with what it can).
    pub fn render_packed(&self, title: &[u8], out: &mut Vec<u8>) -> bool {
        let (w, h) = self.pixel_size();
        let need = self.packed_len();
        if out.len() != need {
            out.resize(need, 0);
        }
        for b in out.iter_mut() {
            *b = 0;
        }
        let mut set = |x: u32, y: u32, ink: bool| {
            if x < w && y < h {
                let i = (y * w + x) as usize;
                if ink {
                    out[i / 8] |= 1 << (i % 8);
                } else {
                    out[i / 8] &= !(1 << (i % 8));
                }
            }
        };
        // Title band: solid ink, one blank line below it, the name knocked out in the middle.
        for y in 0..TITLE_H - 1 {
            for x in 0..w {
                set(x, y, true);
            }
        }
        let mut all_served = true;
        for (k, &ch) in title.iter().enumerate() {
            let x0 = 4 + k as u32 * CELL;
            let title_limit = if has_window_controls(w) {
                w - CONTROL_W * 3
            } else if has_close_box(w) {
                w - CLOSE_W
            } else {
                w
            };
            if x0 + CELL > title_limit {
                break;
            }
            let g = match font8x8::glyph(ch) {
                Some(g) => *g,
                None => {
                    all_served = false;
                    continue;
                }
            };
            for (r, bits) in g.iter().enumerate() {
                for bit in 0..8u32 {
                    if bits & (1 << bit) != 0 {
                        set(x0 + bit, 1 + r as u32, false);
                    }
                }
            }
        }
        // Window controls: '-', '+', and 'x' knocked out of the right end of the band. The
        // manager hit-tests these same fixed-width regions.
        if has_window_controls(w) {
            for (slot, ch) in b"-+x".iter().enumerate() {
                let x0 = w - CONTROL_W * (3 - slot as u32);
                for y in 0..TITLE_H - 1 {
                    set(x0, y, false);
                }
                if let Some(g) = font8x8::glyph(*ch) {
                    for (r, bits) in g.iter().enumerate() {
                        for bit in 0..8u32 {
                            if bits & (1 << bit) != 0 {
                                set(x0 + 1 + bit, 1 + r as u32, false);
                            }
                        }
                    }
                }
            }
        }
        // Resize grips: small stepped marks on every edge/corner. The manager hit-tests the
        // same 10-pixel bands, so every resize affordance is painted where it is clickable.
        if has_resize_grip(w, h) {
            let x0 = w - RESIZE_W;
            let y0 = h - RESIZE_W;
            for i in 2..RESIZE_W {
                set(x0 + i, y0 + RESIZE_W - 2, true);
                if i >= 4 {
                    set(x0 + i, y0 + RESIZE_W - 4, true);
                }
                if i >= 6 {
                    set(x0 + i, y0 + RESIZE_W - 6, true);
                }
            }
            for i in 2..RESIZE_W {
                set(x0 + i, TITLE_H + 1, true);
                set(x0 + i, TITLE_H + 3, true);
                set(x0 + i, TITLE_H + 5, true);
                set(i, TITLE_H + 1, true);
                set(i, TITLE_H + 3, true);
                set(i, TITLE_H + 5, true);
                set(1, y0 + i, true);
                set(3, y0 + i, true);
                set(5, y0 + i, true);
            }
        }
        // Cells: glyphs in ink on the blank text area.
        for row in 0..self.rows {
            for col in 0..self.cols {
                let ch = self.shown(col, row);
                if ch == b' ' {
                    continue;
                }
                let g = match font8x8::glyph(ch) {
                    Some(g) => *g,
                    None => continue,
                };
                let x0 = col * CELL;
                let y0 = TITLE_H + row * CELL;
                for (r, bits) in g.iter().enumerate() {
                    for bit in 0..8u32 {
                        if bits & (1 << bit) != 0 {
                            set(x0 + bit, y0 + r as u32, true);
                        }
                    }
                }
            }
        }
        // The selection is its cells with ink and paper swapped.
        if let Some((a, b)) = self.selection {
            for i in a.min(b)..=a.max(b) {
                let (x0, y0) = ((i % self.cols) * CELL, TITLE_H + (i / self.cols) * CELL);
                for y in y0..y0 + CELL {
                    for x in x0..x0 + CELL {
                        let p = (y * w + x) as usize;
                        out[p / 8] ^= 1 << (p % 8);
                    }
                }
            }
        }
        all_served
    }

    /// Render the grid and add a small solid caret at the write cursor. The base renderer remains
    /// unchanged for panels and chrome; the terminal window opts into the caret so its live input
    /// position is visible without introducing a second cursor authority.
    pub fn render_packed_with_cursor(&self, title: &[u8], out: &mut Vec<u8>) -> bool {
        let served = self.render_packed(title, out);
        let (w, h) = self.pixel_size();
        let x0 = self.col * CELL;
        // A scrolled view moves the live screen down, the caret with it, possibly off the window.
        let y0 = TITLE_H + (self.row + self.view) * CELL;
        if x0 < w && y0 < h {
            for y in y0..(y0 + CELL).min(h) {
                let i = (y * w + x0) as usize;
                out[i / 8] |= 1 << (i % 8);
            }
        }
        served
    }

    /// Is a window-local point inside the title band (the strip a pointer drags by)?
    pub fn in_title(&self, local_x: i32, local_y: i32) -> bool {
        let (w, _) = self.pixel_size();
        local_x >= 0 && (local_x as u32) < w && local_y >= 0 && (local_y as u32) < TITLE_H
    }
}

/// A grid accepts formatted output like any writer, so a caller with `write!` needs no
/// intermediate buffer on a heap that never frees (ADR-063). Every byte still goes through
/// [`TextGrid::put`], so the alphabet and the refusal counter are exactly the same.
impl core::fmt::Write for TextGrid {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.write(s.as_bytes());
        Ok(())
    }
}

/// The boot suite for the grid (ADR-083): arch-neutral, allocation-bounded, pixel-exact.
pub fn textgrid_suite(
    used_bytes: impl Fn() -> usize,
    mut report: impl FnMut(u32, bool, &'static str),
) -> Result<u32, (u32, &'static str)> {
    let mut n: u32 = 0;
    macro_rules! check {
        ($cond:expr, $name:expr) => {{
            n += 1;
            let passed = $cond;
            report(n, passed, $name);
            if !passed {
                return Err((n, $name));
            }
        }};
    }

    // 1 — printable bytes land in cells in order; `\r` returns; backspace erases exactly one.
    {
        let mut g = TextGrid::new(8, 2);
        g.write(b"abc\x08d\r");
        check!(
            g.line(0) == b"abd" && g.cursor() == (0, 0) && g.refused() == 0,
            "textgrid: printable bytes land in cells, carriage return returns, backspace erases one"
        );
    }
    // 2 — newline moves down; on the last row it SCROLLS exactly one row and the last is blank.
    {
        let mut g = TextGrid::new(4, 2);
        g.write(b"one\ntwo\nthr");
        check!(
            g.line(0) == b"two" && g.line(1) == b"thr" && g.lines() == 2,
            "textgrid: a newline on the last row scrolls exactly one row"
        );
    }
    // 3 — a wrap at the right edge is a newline: the fifth byte of a 4-wide row starts row 1.
    {
        let mut g = TextGrid::new(4, 3);
        g.write(b"12345");
        check!(
            g.line(0) == b"1234" && g.line(1) == b"5" && g.cursor() == (1, 1),
            "textgrid: a wrap at the right edge is a newline"
        );
    }
    // 4 — the editor's control sequences are consumed unpainted; unknown bytes are refused and
    //     counted, never drawn.
    {
        let mut g = TextGrid::new(8, 1);
        g.write(b"a\x1b[Kb\x1b[3~c\x01\xff");
        check!(
            g.line(0) == b"abc" && g.refused() == 2,
            "textgrid: control sequences are consumed unpainted and unknown bytes are refused, counted"
        );
    }
    // 5 — rendering is exact: the packed buffer has the fill_packed length, the title band is
    //     solid ink on its rows, the text area is blank where no glyph sits, and glyph 'A''s
    //     bits land at the cell's pixels in the font's own row order.
    {
        let mut g = TextGrid::new(2, 1);
        g.put(b'A');
        let mut out = Vec::new();
        let served = g.render_packed(b"", &mut out);
        let (w, _) = g.pixel_size();
        let px = |x: u32, y: u32| out[((y * w + x) / 8) as usize] & (1 << ((y * w + x) % 8)) != 0;
        let glyph = font8x8::glyph(b'A').unwrap();
        let mut glyph_ok = true;
        for (r, bits) in glyph.iter().enumerate() {
            for bit in 0..8u32 {
                glyph_ok &= px(bit, TITLE_H + r as u32) == (bits & (1 << bit) != 0);
            }
        }
        check!(
            served
                && out.len() == g.packed_len()
                && (0..w).all(|x| px(x, 0) && px(x, TITLE_H - 2))
                && (0..w).all(|x| !px(x, TITLE_H - 1))
                && glyph_ok
                && (0..8u32).all(|r| !px(CELL + 3, TITLE_H + r)),
            "textgrid: rendering is pixel-exact - solid title band, glyph bits at the cell, blank elsewhere"
        );
    }
    // 6 — the render buffer is reused, not reallocated: a second render into the same buffer
    //     keeps its capacity, and the dirty flag is a one-shot.
    {
        let mut g = TextGrid::new(3, 1);
        let mut out = Vec::new();
        g.render_packed(b"t", &mut out);
        let cap = out.capacity();
        g.put(b'x');
        let d1 = g.take_dirty();
        let d2 = g.take_dirty();
        g.render_packed(b"t", &mut out);
        check!(
            out.capacity() == cap
                && d1
                && !d2
                && g.in_title(0, 0)
                && !g.in_title(0, TITLE_H as i32),
            "textgrid: the render buffer is reused and dirty is a one-shot"
        );
    }
    // 7 — the title-bar lifecycle controls are PAINTED where the window manager hit-tests them:
    //     three fixed slots carry '-', '+', and 'x', and the title stops before them.
    {
        let g = TextGrid::new(8, 1);
        let mut out = Vec::new();
        g.render_packed(b"abcdefgh", &mut out);
        let (w, _) = g.pixel_size();
        let px = |x: u32, y: u32| out[((y * w + x) / 8) as usize] & (1 << ((y * w + x) % 8)) != 0;
        let mut controls_ok = true;
        for (slot, ch) in b"-+x".iter().enumerate() {
            let x0 = w - CONTROL_W * (3 - slot as u32);
            let glyph = font8x8::glyph(*ch).unwrap();
            for (r, bits) in glyph.iter().enumerate() {
                for bit in 0..8u32 {
                    if bits & (1 << bit) != 0 {
                        controls_ok &= !px(x0 + 1 + bit, 1 + r as u32);
                    }
                }
            }
        }
        let control_start = w - CONTROL_W * 3;
        let title_clear = (0..TITLE_H - 1).all(|y| !px(control_start, y));
        check!(
            controls_ok && title_clear,
            "textgrid: title-bar lifecycle controls are painted in exact manager hit-test slots"
        );
    }
    // 8 - rows that scroll off the top are kept in a ring of fixed size, the oldest giving way;
    //     the view walks back over them without moving the live screen, output returns it, and
    //     neither output nor scrolling moves or grows the ring (ADR-322).
    {
        let mut g = TextGrid::with_history(4, 2, 3);
        let ring = (g.history.as_ptr(), g.history.capacity());
        g.write(b"a\nb\nc\nd\ne\nf\ng");
        let mut row = [0u8; 4];
        g.scroll_view(100);
        let oldest = g.view() == 3 && g.shown_line(0, &mut row) == 1 && row[0] == b'c';
        let live = g.line(0) == b"f" && g.current_line() == b"g";
        g.scroll_view(-1);
        let walked = g.shown_line(0, &mut row) == 1 && row[0] == b'd';
        g.put(b'h');
        check!(
            oldest
                && live
                && walked
                && g.view() == 0
                && g.history_len() == 3
                && ring == (g.history.as_ptr(), g.history.capacity()),
            "textgrid: scrolled-off rows are kept in a fixed ring, scrolled back to and left by output"
        );
    }
    // 9 - a shorter grid keeps the cursor's row and puts the rows above it into history.
    {
        let mut g = TextGrid::with_history(4, 3, 4);
        g.write(b"a\nb\nc");
        g.resize(4, 1);
        let kept = g.line(0) == b"c" && g.history_len() == 2;
        g.resize(8, 3);
        let mut row = [0u8; 8];
        g.scroll_view(2);
        check!(
            kept && g.shown_line(0, &mut row) == 1
                && row[0] == b'a'
                && g.shown_line(2, &mut row) == 1
                && row[0] == b'c',
            "textgrid: a resize loses no history and keeps the cursor's row"
        );
    }
    // 10 - what a logout prints leaves no byte of the screen or the history (ADR-322).
    {
        let mut g = TextGrid::with_history(4, 2, 3);
        g.write(b"a\nb\nc");
        g.resize(4, 2);
        g.write(b"\x1b[J");
        let kept = g.history_len() == 1;
        g.write(FORGET.as_bytes());
        check!(
            kept && g.history_len() == 0
                && g.line(0).is_empty()
                && g.line(1).is_empty()
                && g.history.iter().chain(g.spare.iter()).all(|&b| b == b' '),
            "textgrid: what a logout prints erases the screen and the history"
        );
    }
    // 11 - a drag highlights, its release copies with no line ending, a paste is latched once,
    //      text that moves drops the highlight, a logout erases the clipboard, and none of it
    //      allocates (ADR-323).
    {
        let mut g = TextGrid::with_history(4, 2, 3);
        g.write(b"ab\ncd");
        let mut out = Vec::new();
        g.render_packed(b"", &mut out);
        let mut got = [0u8; 8];
        let used = used_bytes();
        g.select_start(0, TITLE_H as i32);
        g.select_end();
        g.request_paste();
        let click = g.selection.is_none() && g.take_paste(&mut got) == 0;
        g.select_start(0, TITLE_H as i32);
        g.select_to(100, 100);
        g.select_end();
        g.render_packed(b"", &mut out);
        let w = g.pixel_size().0 as usize;
        let lit = out[(TITLE_H as usize * w + 3 * CELL as usize) / 8] == 0xFF;
        g.request_paste();
        let copied = g.take_paste(&mut got) == 5 && &got[..5] == b"ab cd";
        let once = g.take_paste(&mut got) == 0;
        g.put(b'e');
        let dropped = g.selection.is_none();
        g.request_paste();
        g.write(FORGET.as_bytes());
        g.request_paste();
        let erased = g.take_paste(&mut got) == 0 && g.clip.iter().all(|&b| b == 0);
        check!(
            click && lit && copied && once && dropped && erased && used_bytes() == used,
            "textgrid: a drag selects and copies one line of bytes, a logout erases it, nothing allocates"
        );
    }
    Ok(n)
}
