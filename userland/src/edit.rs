//! `edit NAME` (ADR-320): a text editor in its own desktop window. Type, move with the arrows,
//! Home, End, Page Up and Page Down, or click; Ctrl+S saves and Ctrl+Q quits (twice when there are
//! unsaved changes). The object is replaced whole (ADR-286) and only when saved. It sleeps while
//! nothing is typed, so at a live console neither `run` budget ends it (ADR-328); a `run` no
//! operator can Ctrl-C is still bounded.
#![no_std]
#![no_main]

mod edit_buf;
#[allow(dead_code)]
#[path = "../../kernel-core/src/font8x8.rs"]
mod font8x8;
mod mem;
mod sys;

use edit_buf::{Action, Editor, CAP, COLS, ROWS};

/// A glyph's side, the height of the window's title band drawn over its top (`textgrid::TITLE_H`),
/// and the status line under the text.
const CELL: usize = 8;
const TITLE_H: usize = 10;
const STATUS_Y: usize = TITLE_H + ROWS * CELL + 1;
const W: usize = COLS * CELL;
const H: usize = STATUS_Y + CELL + 1;
/// Pixel rows are this many bytes, one per text column.
const STRIDE: usize = W / 8;
/// How long it sleeps when nothing is typed.
const IDLE_NS: u64 = 20_000_000;
/// The status line shows this much of the name.
const NAME_SHOWN: usize = 12;

const USAGE: &[u8] = b"usage: edit NAME\n";
const TOO_LARGE: &[u8] = b"edit: larger than 4096 bytes, left as it was\n";
const NOT_TEXT: &[u8] = b"edit: not a text object, left as it was\n";
const UNREADABLE: &[u8] = b"edit: cannot read that object, left as it was\n";
const NO_WINDOW: &[u8] = b"edit: no desktop window to edit in\n";
const LOST: &[u8] = b"edit: window closed, unsaved changes are lost\n";
const CHANGED: &[u8] = b" changed";
const SAVED: &[u8] = b"saved";
const NEW: &[u8] = b"new";
const NOT_SAVED: &[u8] = b"NOT SAVED";
const CONFIRM: &[u8] = b"^Q again";

/// A read's buffer must lie in one page.
#[repr(align(4096))]
struct Page([u8; CAP]);
static mut IN: Page = Page([0; CAP]);
static mut EDITOR: Editor = Editor::new();
static mut FRAME: [u8; STRIDE * H] = [0; STRIDE * H];

fn say(text: &[u8], status: u64) -> ! {
    let _ = sys::write(text);
    sys::exit(status)
}

/// Whether the namespace lists `name`: a read that fails on a listed object is not a new file.
fn listed(name: &[u8]) -> Result<bool, ()> {
    let mut seen = [0; sys::MAX_NAME];
    let mut len = 0;
    while let Some((n, _)) = sys::next_object(&mut seen, len)? {
        if &seen[..n] == name {
            return Ok(true);
        }
        len = n;
    }
    Ok(false)
}

/// Draw `byte` in text cell `col` at pixel row `y`, inverted for the cursor and the status line.
fn glyph(frame: &mut [u8], col: usize, y: usize, byte: u8, invert: bool) {
    let rows = font8x8::FONT8X8[usize::from(byte & 0x7F)];
    let flip = if invert { 0xFF } else { 0 };
    for (dy, bits) in rows.iter().enumerate() {
        frame[(y + dy) * STRIDE + col] = bits ^ flip;
    }
}

/// Append `bytes` to the status line, cut at its end.
fn put(line: &mut [u8; COLS], at: &mut usize, bytes: &[u8]) {
    for &b in bytes {
        if let Some(c) = line.get_mut(*at) {
            *c = b;
            *at += 1;
        }
    }
}

fn number(line: &mut [u8; COLS], at: &mut usize, mut n: usize) {
    let mut digits = [0; 20];
    let mut i = digits.len();
    loop {
        i -= 1;
        digits[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    put(line, at, &digits[i..]);
}

fn render(ed: &Editor, name: &[u8], note: &[u8], frame: &mut [u8]) {
    frame.fill(0);
    let (line, col) = ed.position();
    // The text from the first line shown, cell by cell.
    let (mut l, mut c) = (0usize, 0usize);
    for (i, &b) in ed.text().iter().chain(b"\n").enumerate() {
        let row = l.wrapping_sub(ed.top);
        let x = c.wrapping_sub(ed.left);
        if row < ROWS && x < COLS {
            // A tab and a newline look like a space.
            let shown = if b < b' ' { b' ' } else { b };
            glyph(frame, x, TITLE_H + row * CELL, shown, i == ed.cursor);
        }
        (l, c) = if b == b'\n' { (l + 1, 0) } else { (l, c + 1) };
    }
    let mut status = [b' '; COLS];
    let mut at = 0;
    put(&mut status, &mut at, &name[..name.len().min(NAME_SHOWN)]);
    put(&mut status, &mut at, b" ");
    number(&mut status, &mut at, line + 1);
    put(&mut status, &mut at, b":");
    number(&mut status, &mut at, col + 1);
    if ed.changed {
        put(&mut status, &mut at, CHANGED);
    }
    put(&mut status, &mut at, b" ");
    put(&mut status, &mut at, note);
    for (x, &b) in status.iter().enumerate() {
        glyph(frame, x, STATUS_Y, b, true);
    }
}

/// The entry point the kernel jumps to.
///
/// # Safety
/// Only the kernel calls this, with `args` pointing at `len` readable bytes (ADR-206).
#[no_mangle]
#[link_section = ".text._start"]
pub unsafe extern "C" fn _start(args: *const u8, len: usize) -> ! {
    // SAFETY: the kernel placed `len` argument bytes at `args`, on this program's stack page.
    let name = unsafe { core::slice::from_raw_parts(args, len) };
    // SAFETY: single-threaded program; nothing else touches these globals.
    let (input, ed, frame) = unsafe {
        (
            &mut (*core::ptr::addr_of_mut!(IN)).0,
            &mut *core::ptr::addr_of_mut!(EDITOR),
            &mut *core::ptr::addr_of_mut!(FRAME),
        )
    };
    if name.is_empty() || name.len() > sys::MAX_NAME || name.contains(&b' ') {
        say(USAGE, 1);
    }
    let mut note: &[u8] = b"";
    match sys::read(name, input) {
        Ok(n) if n > CAP => say(TOO_LARGE, 2),
        Ok(n) => {
            if !ed.load(&input[..n]) {
                say(NOT_TEXT, 3);
            }
        }
        Err(()) => match listed(name) {
            Ok(false) => note = NEW,
            _ => say(UNREADABLE, 4),
        },
    }
    render(ed, name, note, frame);
    if sys::present(frame, W as u32, H as u32).is_err() {
        say(NO_WINDOW, 5);
    }
    let mut confirming = false;
    loop {
        let mut redraw = false;
        loop {
            let action = match sys::poll_input() {
                Ok(Some(sys::Input::Key(b))) => ed.key(b),
                Ok(Some(sys::Input::Pointer {
                    x,
                    y,
                    click: true,
                    held: true,
                })) if (TITLE_H..TITLE_H + ROWS * CELL).contains(&(y as usize)) => {
                    ed.click((y as usize - TITLE_H) / CELL, x as usize / CELL);
                    Action::None
                }
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(()) if ed.changed => say(LOST, 6),
                Err(()) => sys::exit(0),
            };
            redraw = true;
            match action {
                Action::Quit if !ed.changed || confirming => sys::exit(ed.text().len() as u64),
                Action::Quit => {
                    confirming = true;
                    note = CONFIRM;
                    continue;
                }
                Action::Save => {
                    note = match sys::write_object(name, ed.text()) {
                        Ok(()) => {
                            ed.changed = false;
                            SAVED
                        }
                        Err(()) => NOT_SAVED,
                    };
                }
                // Anything else takes the question back.
                Action::None if confirming => note = b"",
                Action::None => {}
            }
            confirming = false;
        }
        if redraw {
            render(ed, name, note, frame);
            // A closed window shows up at the next poll.
            let _ = sys::present(frame, W as u32, H as u32);
        }
        sys::sleep_ns(IDLE_NS);
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    sys::exit(u64::MAX)
}
