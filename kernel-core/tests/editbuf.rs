//! The editor's text buffer (ADR-320, `userland/src/edit_buf.rs`) against a plain `Vec<u8>` model.

#[path = "../../userland/src/edit_buf.rs"]
mod edit_buf;

use edit_buf::{Action, Editor, CAP, COLS, ROWS};
use kernel_core::appwin;

fn type_in(ed: &mut Editor, keys: &[u8]) {
    for &b in keys {
        ed.key(b);
    }
}

#[test]
fn the_window_keys_are_the_ones_the_desktop_sends() {
    assert_eq!(edit_buf::SAVE, appwin::APP_SAVE);
    assert_eq!(edit_buf::QUIT, appwin::APP_QUIT);
    assert_eq!(edit_buf::PAGE_UP, appwin::APP_PAGE_UP);
    assert_eq!(edit_buf::PAGE_DOWN, appwin::APP_PAGE_DOWN);
}

#[test]
fn what_is_not_text_or_does_not_fit_is_refused_whole() {
    let mut ed = Editor::new();
    assert!(ed.load(b"a\tb\n"));
    for bad in [&b"a\r\n"[..], b"\0", b"\xc3\xa9", &[b'x'; CAP + 1]] {
        assert!(!ed.load(bad));
        assert_eq!(ed.text(), b"a\tb\n");
    }
    assert!(ed.load(&[b'x'; CAP]));
    assert!(!ed.insert(b'y'));
    assert_eq!(ed.text().len(), CAP);
    assert!(!ed.changed);
}

#[test]
fn keys_move_edit_and_scroll() {
    let mut ed = Editor::new();
    type_in(&mut ed, b"hello\rhi\rworld");
    assert_eq!(ed.position(), (2, 5));
    type_in(&mut ed, b"\x1b[A");
    assert_eq!(ed.position(), (1, 2));
    // The goal column survives the short line.
    type_in(&mut ed, b"\x1b[A");
    assert_eq!(ed.position(), (0, 5));
    type_in(&mut ed, b"\x1b[H\x1b[3~J\x1b[F!\x1b[D\x08\x1b[C.");
    assert_eq!(ed.text(), b"Jell!.\nhi\nworld");
    assert_eq!(ed.key(edit_buf::SAVE), Action::Save);
    assert_eq!(ed.key(edit_buf::QUIT), Action::Quit);
    // A torn sequence inserts no control byte.
    type_in(&mut ed, b"\x1b");
    ed.key(edit_buf::SAVE);
    assert_eq!(ed.text(), b"Jell!.\nhi\nworld");

    let mut ed = Editor::new();
    for _ in 0..3 * ROWS {
        type_in(&mut ed, b"\r");
    }
    assert_eq!(ed.top, 2 * ROWS + 1);
    ed.key(edit_buf::PAGE_UP);
    assert_eq!((ed.position().0, ed.top), (2 * ROWS, 2 * ROWS));
    ed.key(edit_buf::PAGE_DOWN);
    ed.key(edit_buf::PAGE_DOWN);
    assert_eq!(ed.position().0, 3 * ROWS);
    for _ in 0..COLS + 3 {
        ed.insert(b'z');
    }
    assert_eq!(ed.left, 4);
    type_in(&mut ed, b"\x1b[H");
    assert_eq!(ed.left, 0);
}

#[test]
fn a_click_lands_on_the_cell_or_the_nearest_end() {
    let mut ed = Editor::new();
    assert!(ed.load(b"abc\nde"));
    ed.click(0, 1);
    assert_eq!(ed.position(), (0, 1));
    ed.click(1, 30);
    assert_eq!(ed.position(), (1, 2));
    ed.click(15, 0);
    assert_eq!(ed.position(), (1, 0));
}

#[test]
fn random_edits_match_a_plain_vector() {
    let mut ed = Editor::new();
    let mut model: Vec<u8> = Vec::new();
    let mut at = 0usize;
    let mut seed = 0x5EEDu64;
    let mut next = |n: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) % n
    };
    for _ in 0..60_000 {
        match next(10) {
            0..=4 => {
                let b = b"ab \n\t"[next(5) as usize];
                assert_eq!(ed.insert(b), model.len() < CAP);
                if model.len() < CAP {
                    model.insert(at, b);
                    at += 1;
                }
            }
            5 => {
                ed.backspace();
                if at > 0 {
                    at -= 1;
                    model.remove(at);
                }
            }
            6 => {
                ed.delete();
                if at < model.len() {
                    model.remove(at);
                }
            }
            7 => {
                type_in(&mut ed, [b"\x1b[C", b"\x1b[D"][next(2) as usize]);
                at = ed.cursor;
            }
            _ => {
                match next(5) {
                    0 => type_in(&mut ed, b"\x1b[A"),
                    1 => type_in(&mut ed, b"\x1b[B"),
                    2 => type_in(&mut ed, &[edit_buf::PAGE_UP]),
                    3 => type_in(&mut ed, &[edit_buf::PAGE_DOWN]),
                    _ => ed.click(next(ROWS as u64) as usize, next(COLS as u64) as usize),
                }
                at = ed.cursor;
            }
        }
        assert_eq!(ed.text(), model);
        assert_eq!(ed.cursor, at);
        let (line, col) = ed.position();
        assert_eq!(line, model[..at].iter().filter(|&&b| b == b'\n').count());
        assert!((ed.top..ed.top + ROWS).contains(&line));
        assert!((ed.left..ed.left + COLS).contains(&col));
    }
}

/// What `scripts/desktop-e2e-dt.sh` types, byte for byte as the window delivers it.
#[test]
fn the_live_gates_keys_give_the_bytes_it_expects() {
    let mut ed = Editor::new();
    type_in(&mut ed, b"helo\x1b[Dl\x1b[F\rwrld\x1b[H\x1b[Co");
    ed.key(edit_buf::PAGE_UP);
    type_in(&mut ed, b"\x1b[Fs");
    ed.key(edit_buf::PAGE_DOWN);
    type_in(&mut ed, b"sz\x1b[D\x1b[3~q\x08");
    ed.click(0, 1);
    type_in(&mut ed, b"y");
    assert_eq!(ed.text(), b"hyellos\nworlds");
    type_in(&mut ed, b"k");
    assert_eq!(ed.text().len(), 15);
}
