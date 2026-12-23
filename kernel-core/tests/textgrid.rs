//! Host proofs for the terminal window's text grid (ALET-P2-021's text rung, ADR-083).
use kernel_core::font8x8;
use kernel_core::textgrid::{textgrid_suite, TextGrid, CELL, TITLE_H};

#[test]
fn the_boot_suite_passes_on_the_host() {
    let mut seen = 0;
    let n = textgrid_suite(
        || 0,
        |k, ok, name| {
            seen += 1;
            assert_eq!(k, seen);
            assert!(ok, "{name}");
        },
    )
    .unwrap();
    assert_eq!(n, 11);
}

#[test]
fn scrolling_is_exact_over_many_rows() {
    let mut g = TextGrid::new(3, 3);
    for i in 0..10u8 {
        g.write(&[b'0' + i, b'\n']);
    }
    // Ten lines through a three-row grid: the last newline scrolled once more, so the bottom
    // row is blank and the two above hold the last two completed lines.
    assert_eq!(
        (g.line(0), g.line(1), g.line(2)),
        (&b"8"[..], &b"9"[..], &b""[..])
    );
    assert_eq!(g.lines(), 10);
    assert_eq!(g.cursor(), (0, 2));
}

#[test]
fn the_editors_sequences_never_paint_and_a_bare_escape_swallows_one_byte() {
    let mut g = TextGrid::new(16, 1);
    g.write(b"x\x1b[2J\x1bz\x1b[Ay");
    assert_eq!(g.line(0), b"xy");
    assert_eq!(g.refused(), 0);
}

#[test]
fn backspace_at_column_zero_changes_nothing() {
    let mut g = TextGrid::new(4, 2);
    g.write(b"ab\n");
    g.put(0x08);
    assert_eq!(g.line(0), b"ab");
    assert_eq!(g.cursor(), (0, 1));
}

#[test]
fn the_rendered_title_knocks_the_name_out_of_solid_ink() {
    let g = TextGrid::new(6, 1);
    let mut out = Vec::new();
    assert!(g.render_packed(b"A", &mut out));
    let (w, _) = g.pixel_size();
    let px = |x: u32, y: u32| out[((y * w + x) / 8) as usize] & (1 << ((y * w + x) % 8)) != 0;
    let glyph = font8x8::glyph(b'A').unwrap();
    // Row 1..=8 of the band carries the glyph inverted at x offset 4.
    for (r, bits) in glyph.iter().enumerate() {
        for bit in 0..8u32 {
            let ink_expected = bits & (1 << bit) == 0; // knocked out where the glyph has ink
            assert_eq!(px(4 + bit, 1 + r as u32), ink_expected, "r={r} bit={bit}");
        }
    }
    // Outside the name the band is solid; the separator row below is blank.
    assert!(px(w - 1, 0) && px(w - 1, TITLE_H - 2));
    assert!((0..w).all(|x| !px(x, TITLE_H - 1)));
    // A byte the font cannot serve is reported.
    let mut out2 = Vec::new();
    assert!(!g.render_packed(&[0x80], &mut out2));
}

#[test]
fn terminal_cursor_rendering_marks_the_write_position_without_changing_geometry() {
    let mut g = TextGrid::new(4, 2);
    g.write(b"ab");
    let mut plain = Vec::new();
    let mut caret = Vec::new();
    g.render_packed(b"term", &mut plain);
    g.render_packed_with_cursor(b"term", &mut caret);
    assert_eq!(plain.len(), caret.len());
    let (w, _) = g.pixel_size();
    let x = g.cursor().0 * CELL;
    let y = TITLE_H + g.cursor().1 * CELL;
    for row in y..y + CELL {
        let i = (row * w + x) as usize;
        assert_ne!(caret[i / 8] & (1 << (i % 8)), 0);
    }
    assert_ne!(plain, caret);
}

#[test]
fn pixel_size_and_packed_len_agree_with_fill_packed() {
    use kernel_core::compositor::Compositor;
    let g = TextGrid::new(40, 12);
    let (w, h) = g.pixel_size();
    assert_eq!((w, h), (40 * CELL, 12 * CELL + TITLE_H));
    let mut comp = Compositor::new(7, 640, 240);
    let tok = comp.mint_surface(1, w, h).unwrap();
    let mut out = Vec::new();
    g.render_packed(b"aletheia", &mut out);
    assert_eq!(out.len(), g.packed_len());
    comp.fill_packed(1, tok, &out).unwrap();
}

#[test]
fn rendering_is_deterministic() {
    let mut a = TextGrid::new(10, 3);
    let mut b = TextGrid::new(10, 3);
    for g in [&mut a, &mut b] {
        g.write(b"aletheia> help\ncommands:\n  ls\n");
    }
    let (mut oa, mut ob) = (Vec::new(), Vec::new());
    a.render_packed(b"term", &mut oa);
    b.render_packed(b"term", &mut ob);
    assert_eq!(oa, ob);
    assert_eq!(a, b);
}

#[test]
fn output_and_scrolling_over_a_full_history_allocate_nothing() {
    let mut g = TextGrid::with_history(8, 3, 16);
    let mut out = Vec::new();
    g.render_packed_with_cursor(b"t", &mut out);
    let before = allocations();
    for _ in 0..1000 {
        g.write(b"0123456789\n");
        g.scroll_view(5);
        g.render_packed_with_cursor(b"t", &mut out);
        g.scroll_to_bottom();
    }
    assert_eq!(allocations(), before);
    assert_eq!(g.history_len(), 16);
}

/// ADR-323: whatever moves text drops the highlight, and a drag over a scrolled view copies what
/// the view shows; none of it allocates.
#[test]
fn a_selection_is_of_the_view_and_moving_text_drops_it() {
    let mut g = TextGrid::with_history(8, 2, 4);
    let mut got = [0u8; 64];
    let mut out = Vec::new();
    g.write(b"old\nmid\nnew");
    g.render_packed(b"t", &mut out);
    // A first resize builds its second buffer once (ADR-182); it is not what is measured.
    g.resize(8, 2);
    let before = allocations();
    let top = TITLE_H as i32;
    let drag = |g: &mut TextGrid| {
        g.select_start(0, top);
        g.select_to(1000, top);
        g.select_end();
        g.request_paste();
    };
    g.scroll_view(1);
    drag(&mut g);
    assert_eq!(g.take_paste(&mut got), 3);
    // request_paste went back to the bottom; the clipboard is still what the view showed.
    assert_eq!(&got[..3], b"old");
    // A drag that output, a scroll or a resize interrupts copies nothing: the old text stays.
    for interrupt in [0, 1, 2] {
        g.select_start(0, top);
        g.select_to(1000, top);
        match interrupt {
            0 => g.put(b'x'),
            1 => g.scroll_view(1),
            _ => g.resize(8, 2),
        }
        assert!(!g.selecting());
        g.select_end();
        g.request_paste();
        assert_eq!(g.take_paste(&mut got), 3);
        assert_eq!(&got[..3], b"old");
    }
    // Backwards, from past the window's edge, is the same selection.
    g.select_start(1000, 1000);
    g.select_to(-5, -5);
    g.render_packed(b"t", &mut out);
    g.select_end();
    g.request_paste();
    let n = g.take_paste(&mut got);
    assert_eq!(&got[..n], b"mid newx");
    assert_eq!(allocations(), before);
}

/// Allocations this thread has made: what a heap that never frees would have spent.
fn allocations() -> usize {
    COUNT.with(|c| c.get())
}

thread_local!(static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

struct Counting;

// SAFETY: every call is handed to the system allocator unchanged.
unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
        let _ = COUNT.try_with(|c| c.set(c.get() + 1));
        // SAFETY: the caller's contract, passed through.
        unsafe { std::alloc::System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
        // SAFETY: the caller's contract, passed through.
        unsafe { std::alloc::System.dealloc(p, l) }
    }
}

#[global_allocator]
static A: Counting = Counting;
