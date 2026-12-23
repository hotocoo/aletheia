//! ONE desktop, three CPUs (ALET-P2-021's portability rung, ADR-085).
//!
//! ADR-080 put a live desktop on x86-64 and ADR-084 gave it a managed set of windows — but the
//! machine that RAN them was one target's module: the compositor, the session, the window
//! manager, the terminal grid, the monitor panel and the pump all lived in `kernel-x86_64`.
//! Every contract underneath was arch-neutral and proved on all three CPUs; only the thing that
//! ran them was not. This module is that thing, moved to where the contracts already live:
//! generic over the same [`VirtioHal`] + [`Transport`] seams the drivers use, so aarch64,
//! RISC-V and x86-64 install and pump the SAME desktop, and a difference between targets can
//! only come from the platform's own plumbing (which timer wakes the pump, who owns the
//! statics) rather than from a second implementation drifting from the first.
//!
//! What stays with the target, deliberately:
//!
//! * **Ownership and the concurrency posture.** Each kernel keeps its own static and its own
//!   door into it (interrupts masked, or whatever that CPU's rule is). This module is a plain
//!   value with `&mut self` methods: it takes no lock and knows no interrupt flag.
//! * **The frame allocator's reading.** [`Desktop::pump`] is handed free/total frames rather
//!   than calling an allocator: the machine's memory ledger is the platform's to report.
//! * **The wake-up.** A pump that never runs is a dead desktop, but WHEN it runs is a timer
//!   question every CPU answers differently (PIT, the ARM generic timer PPI, the RISC-V timer),
//!   with the x86 interactive backend currently using a 1 kHz / 1 ms cadence.
//!
//! The pump is BOUNDED exactly as ADR-080 left it: at most one queue depth of events per tick
//! per device, a compose only when something owes a repaint, and a device command only when the
//! model reports it wrote pixels. An idle tick is two used-ring reads and one damage check.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::compositor::{Compositor, CursorShape, EventKind, Rect};
use crate::fbcon::{ComposeSink, Surface};
use crate::filepanel::{FilePanel, FileRow, PanelAction};
use crate::persona::{self, ChromeHit, ChromeLayout, ShellPersona};
use crate::shell::InputFacts;
use crate::textgrid::TextGrid;
use crate::vinput::{self, Button, ConfigWrite, KeyDecoder, PointerDecoder, VirtioInput};
use crate::virtioblk::{Transport, VirtioHal};
use crate::virtiogpu::{self, Rect as GpuRect, VirtioGpu};
use crate::wm::{
    NudgeDirection, Press, ResizeDirection, SnapDirection, WindowManager, MAX_WORKSPACES,
};
use crate::Hal;

/// Linux keycode constants used by the desktop-level keyboard shortcuts. Plain Tab remains a
/// terminal/editor byte; Ctrl+Tab is consumed here before it can reach the focused application.
use crate::vinput::KEY_TAB;

/// Attempts [`Desktop::recovery_check`] allows: a loaded emulator host can stall one device command
/// past [`crate::virtiogpu::RECOVERY_BUDGET_NS`], and the live pump would try again too.
const RECOVERY_CHECK_TRIES: usize = 3;
/// Linux keycode for `a`, the key [`Desktop::recovery_check`] types.
const KEY_A: u16 = 30;
/// Linux keycode for Enter, reserved with Ctrl+Alt as the desktop maximize toggle.
const KEY_ENTER: u16 = 28;
/// Linux keycode for Backspace, reserved with Ctrl+Alt as the focused-window close shortcut.
const KEY_BACKSPACE: u16 = 14;
/// Linux keycode for `m`, reserved with Ctrl+Alt as the focused-window minimize/restore shortcut.
const KEY_M: u16 = 50;
/// Linux keycode for `w`, reserved with Ctrl as the conventional focused-window close shortcut.
const KEY_W: u16 = 17;
/// Linux keycode for `t`, reserved with Ctrl+Alt as the visible-window tiling shortcut.
const KEY_T: u16 = 20;
/// Linux keycode for `c`, reserved with Ctrl+Alt as the visible-window cascade shortcut.
const KEY_C: u16 = 46;
/// Linux keycode for `d`, reserved with Ctrl+Alt as the Show Desktop toggle.
const KEY_D: u16 = 32;
const KEY_R: u16 = 19;
const KEY_ESC: u16 = 1;
/// Linux keycode for F4, reserved with Alt as the conventional focused-window close shortcut.
const KEY_F4: u16 = 62;
/// Linux keycode for F9, reserved with Alt as the conventional focused-window minimize shortcut.
const KEY_F9: u16 = 67;
/// Linux keycode for F10, reserved with Alt as the conventional focused-window maximize toggle.
const KEY_F10: u16 = 68;
/// Linux keycodes for the number row, reserved with Alt as direct taskbar/window launchers.
const KEY_1: u16 = 2;
const KEY_2: u16 = 3;
const KEY_3: u16 = 4;
const KEY_4: u16 = 5;
const KEY_5: u16 = 6;
const KEY_6: u16 = 7;
const KEY_7: u16 = 8;
const KEY_8: u16 = 9;
const KEY_9: u16 = 10;
/// Linux keycodes for the four cursor directions, reserved with Ctrl+Alt for focused-window snap.
const KEY_UP: u16 = 103;
const KEY_LEFT: u16 = 105;
const KEY_RIGHT: u16 = 106;
const KEY_DOWN: u16 = 108;
/// Linux keycodes for Home/End, reserved by taskbar keyboard navigation to jump directly to
/// the first/last taskbar affordance without making the user traverse the whole strip.
const KEY_HOME: u16 = 102;
const KEY_END: u16 = 107;
/// Linux keycode for F1, reserved as the desktop shortcut reference toggle.
const KEY_F1: u16 = 59;
const KEY_F6: u16 = 64;
/// Linux keycode for Space, reserved as the taskbar's accessible activation key while its
/// keyboard navigation mode is active. Plain Space remains application input everywhere else.
const KEY_SPACE: u16 = 57;

/// The desktop's resource id on the GPU device — distinct from the suites' ids, because the
/// suites' resources are torn down and this one lives as long as the machine does.
pub const DESKTOP_RID: u32 = 11;

/// The scanout: the framebuffer console's geometry, the same one `compose_suite` proves.
pub const W: u32 = virtiogpu::CONSOLE_FB_WIDTH;
pub const H: u32 = virtiogpu::CONSOLE_FB_HEIGHT;

/// The UI scale for a `w` x `h` display (ADR-194): the console font is 8x8, so one integer step
/// per 540 lines keeps text between 16 and 24 device pixels tall on common displays (1080p and
/// 1440p are 2x, 2160p is 4x), never so large that the logical desktop falls below the 640x240
/// layout.
pub const fn ui_scale(w: u32, h: u32) -> u32 {
    let mut s = h / 540;
    if s == 0 {
        s = 1;
    }
    while s > 1 && (w / s < W || h / s < H) {
        s -= 1;
    }
    s
}

/// Where a window's historic 640x240 position lands on a `w` x `h` logical desktop (ADR-195): the
/// same fraction of the screen, so the layout spreads over a large display instead of clustering
/// in its top-left corner, and is EXACTLY the historic coordinate at 640x240.
pub const fn place(x: i32, y: i32, w: u32, h: u32) -> (i32, i32) {
    (
        (x as i64 * w as i64 / W as i64) as i32,
        (y as i64 * h as i64 / H as i64) as i32,
    )
}

/// [`place`], then kept inside the work area — the screen above the taskbar — for a window of
/// `win_w` x `win_h`. At 640x240 the historic coordinate is returned untouched (the recorded
/// layout, and every gate that clicks it, predate the rule).
pub const fn place_window(x: i32, y: i32, win: (u32, u32), w: u32, h: u32) -> (i32, i32) {
    if w == W && h == H {
        return (x, y);
    }
    let (px, py) = place(x, y, w, h);
    let max_x = w as i32 - win.0 as i32;
    let max_y = h as i32 - TASKBAR_H as i32 - win.1 as i32;
    let cx = if px > max_x { max_x } else { px };
    let cy = if py > max_y { max_y } else { py };
    (if cx < 0 { 0 } else { cx }, if cy < 0 { 0 } else { cy })
}

/// Heap a mode switch must leave free (ADR-196). The kernel heap never frees (ADR-063) and a switch
/// rebuilds the desktop's compositor, surfaces and grids — measured 0.6-1.1 MiB per switch at
/// 1080p-1440p — so a switch that would leave less than this is refused rather than risking the
/// machine; the boot's own choice costs nothing extra.
pub const MODE_SWITCH_HEAP_FLOOR: usize = 4 << 20;
/// The most one switch has been measured to cost, with margin.
pub const MODE_SWITCH_HEAP_COST: usize = 3 << 19;

/// Why a mode switch is refused while the display device is not answering (ADR-299): the switch
/// frees the backing pages and builds on a device that would refuse every command.
pub const DISPLAY_DOWN: &str = "the display is not answering; try again once it has recovered";

/// May the desktop switch to `req` now (ADR-196)? Only a mode the display lists (or the fixed
/// 640x240 desktop), and only one `choose_geometry` would pick with `free_frames` available — the
/// same bounds the boot applies.
pub fn mode_allowed(
    req: (u32, u32),
    modes: &[crate::edid::Mode],
    free_frames: usize,
) -> Result<(u32, u32), &'static str> {
    if req != (W, H)
        && !modes
            .iter()
            .any(|m| (m.width, m.height) == req && !m.interlaced)
    {
        return Err("the display does not list that mode (see `display`)");
    }
    if choose_geometry(Some(req), free_frames) != req {
        return Err(
            "that mode is outside what this machine can back (size, driver bound or memory)",
        );
    }
    Ok(req)
}

/// Backing pages a desktop of `w` x `h` BGRA pixels needs (ADR-192).
pub const fn pages_for(w: u32, h: u32) -> usize {
    (w as usize * h as usize * 4).div_ceil(crate::dma::PAGE)
}

/// The desktop's size, chosen at boot (ADR-192): the display's best EDID mode when there is one,
/// no smaller than the historic 640x240 layout needs, no larger than the GPU resource and the
/// compositor allow, and only if the machine can back it with at most a quarter of its free
/// frames. Anything else is the fixed 640x240 desktop, and the caller can say why.
pub fn choose_geometry(best: Option<(u32, u32)>, free_frames: usize) -> (u32, u32) {
    match best {
        Some((w, h))
            if w >= W
                && h >= H
                && w <= virtiogpu::MAX_RESOURCE_EXTENT_PX
                && h <= virtiogpu::MAX_RESOURCE_EXTENT_PX
                && (w as u64 * h as u64) <= virtiogpu::MAX_RESOURCE_AREA_PX
                && (w as usize * h as usize) <= crate::compositor::MAX_SURFACE_PIXELS
                && pages_for(w, h) <= free_frames / 4 =>
        {
            (w, h)
        }
        _ => (W, H),
    }
}
/// Backing pages the caller must hand over (identity-mapped frames it owns).
pub const PAGES: usize = virtiogpu::CONSOLE_FB_PAGES;

/// Surface ids: the wallpaper panel (the desktop's own, not a window) and the two WINDOWS the
/// manager holds — the terminal and the system monitor (ADR-084).
const PANEL: u32 = 1;
/// The photograph behind the wallpaper panel's paper pixels: NASA ISS007-E-17719, sunrise over
/// the Earth's limb from the International Space Station (public domain, NASA). Cropped to 8:3,
/// scaled to the scanout, packed BGR, every channel capped at 0xFE so no photo pixel reads back
/// as ink. It lives in the image, not the heap (ADR-063: the boot heap never frees).
const WALLPAPER: &[u8] = include_bytes!("../assets/wallpaper-640x240.bgr");
const _: () = assert!(WALLPAPER.len() == W as usize * H as usize * 3);
pub const WINDOW: u32 = 2;
pub const MONITOR: u32 = 3;
const TASKBAR: u32 = 4;
const HELP: u32 = 5;
const MENU: u32 = 6;
const SWITCHER: u32 = 7;
/// The file manager window: the desktop's view of the namespace. It is a managed window like the
/// terminal and the monitor, and it owns no block device — the platform feeds it a listing
/// (`Desktop::set_file_listing`) from wherever it already holds the filesystem, for the same
/// reason `pump` is handed the frame allocator's reading rather than calling the allocator.
const FILES: u32 = 8;

/// The terminal grid: 40 columns x 12 rows of the console's alphabet, placed so a gap of empty
/// scanout remains for an "empty space" click.
const TERM_COLS: u32 = 40;
const TERM_ROWS: u32 = 12;
/// Rows the terminal keeps after they scroll off (ADR-322): 256 x `HISTORY_COLS` = 40 KiB, once
/// per desktop, under 3% of what a mode switch already budgets and far inside the 2 MiB margin.
const TERM_HISTORY_LINES: u32 = 256;
/// Rows one wheel notch scrolls the terminal.
const WHEEL_ROWS: i32 = 3;
const KEY_PAGEUP: u16 = 104;
const KEY_PAGEDOWN: u16 = 109;
/// Shift+Insert pastes at the terminal (ADR-323). The key decodes to no byte of its own.
const KEY_INSERT: u16 = 110;
const WINDOW_X: i32 = 300;
const WINDOW_Y: i32 = 60;
const TITLE: &[u8] = b"aletheia";
/// The system monitor: a second application on the same contract.
const MON_COLS: u32 = 30;
const MON_ROWS: u32 = 6;
const MON_X: i32 = 20;
const MON_Y: i32 = 140;
const MON_TITLE: &[u8] = b"monitor";
/// The file manager's grid. Thirty-two columns fit the widest stored name plus its size, and
/// eight visible rows leave the footer on screen inside a 240px-tall scanout.
const FILES_COLS: u32 = 32;
const FILES_ROWS: u32 = 9;
const FILES_VISIBLE: usize = 8;
const FILES_X: i32 = 40;
const FILES_Y: i32 = 40;
const FILES_TITLE: &[u8] = b"files";
/// The browser window (ADR-157): a URL line the person types into, and the page the platform
/// fetched for it, rendered by the navigation model (ADR-156). The desktop owns no network and no
/// trust: it latches what was typed and shows what came back.
const BROWSER: u32 = 9;
const BROWSER_COLS: u32 = 32;
const BROWSER_ROWS: u32 = 10;
const BROWSER_TITLE: &[u8] = b"browser";
/// Placed below the monitor (which ends at y 198) and left of the terminal, so no click a live
/// gate already makes lands on it: the desktop gate's centre click (320, 120) still lands on the
/// terminal, the input gate's (100, 170) on the monitor's client area, its (254, 144) on the
/// monitor's close box and its (150, 44) on the file panel's title band. A new window must not
/// move an existing test's focus - the first placement, (20, 100), covered the monitor and went
/// red on the runner.
const BROWSER_X: i32 = 20;
/// The program window's surface id (ADR-215).
const APP_ID: u32 = crate::appwin::APP;
/// Where a program's window opens (ADR-215), before the scanout scales it.
const APP_X: i32 = 160;
const APP_Y: i32 = 40;
const BROWSER_Y: i32 = 210;
/// The longest URL the window's line holds.
pub const URL_LINE_CAP: usize = 128;

/// What the browser window asks the platform to do (ADR-157, ADR-164). The desktop never dials:
/// it latches ONE request at a time and the console session performs it through its own
/// navigator - the same `go`, `follow`, `back` and `forward` a person types at the console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserRequest {
    /// Enter on the URL line: navigate to what was typed.
    Go([u8; URL_LINE_CAP], usize),
    /// `Ctrl+1..9`: follow link `[n]` of the page the window shows.
    Follow(usize),
    /// `Ctrl+B`.
    Back,
    /// `Ctrl+F`.
    Forward,
}

/// The browser window's own keys (ADR-164), recognised only while it holds focus and only on a
/// press with Ctrl held and Alt not: `Ctrl+1..9` follow a numbered link, `Ctrl+B` goes back,
/// `Ctrl+F` forward. Pure, so the policy is testable without a device.
fn browser_shortcut(code: u16, value: u32, ctrl: bool, alt: bool) -> Option<BrowserRequest> {
    if value != 1 || !ctrl || alt {
        return None;
    }
    match code {
        KEY_1..=KEY_9 => Some(BrowserRequest::Follow((code - KEY_1 + 1) as usize)),
        KEY_B => Some(BrowserRequest::Back),
        KEY_F => Some(BrowserRequest::Forward),
        _ => None,
    }
}
/// The most page text the window keeps.
const PAGE_CAP: usize = 1024;
const HELP_COLS: u32 = 54;
const HELP_ROWS: u32 = 20;
const HELP_X: i32 = 95;
const HELP_Y: i32 = 30;
const HELP_TITLE: &[u8] = b"shortcuts";
const TASKBAR_COLS: u32 = 100;
/// Two rows keep the taskbar's actionable strip and diagnostics/status text from competing for
/// the same horizontal budget. The desktop is only 640px wide, so a single 100-cell row was
/// silently clipping workspace affordances and the right-side status as more GUI features were
/// added.
const TASKBAR_ROWS: u32 = 2;
const TASKBAR_X: i32 = 0;
/// One application button. Fourteen cells is the widest button for which the launcher, the three
/// application buttons and all four workspace buttons still END inside the 640px scanout. At the
/// previous eighteen cells the strip needed 720px, so workspaces 3 and 4 were painted past the
/// right edge and could not be reached with the pointer at all.
/// Nine cells per button: five managed windows, the launcher and four workspace buttons must
/// share a 640-pixel panel (ADR-157 added the browser; twelve cells fit four buttons).
const TASKBAR_BUTTON_W: u32 = 9 * crate::textgrid::CELL;
/// The first taskbar button is the desktop launcher. It deliberately occupies the same fixed
/// cell band used by the keyboard launcher layout, so pointer and keyboard navigation describe
/// one stable affordance instead of two subtly different hit maps.
const TASKBAR_MENU_W: u32 = 8 * crate::textgrid::CELL;
/// Four fixed workspace buttons occupy the taskbar immediately after the application buttons.
/// Seven cells per button leave room for a visible `[n]` label and a separator while keeping
/// the hit map independent from the taskbar's status text.
const TASKBAR_WS_W: u32 = 6 * crate::textgrid::CELL;
/// The panel's total height, including the title band the compositor paints above its rows.
const TASKBAR_H: u32 = TASKBAR_ROWS * crate::textgrid::CELL + crate::textgrid::TITLE_H;
/// How many managed application buttons the panel carries: terminal, monitor, files, shortcuts.
/// Four twelve-cell buttons, a 64px launcher and four six-cell workspace buttons come to exactly
/// 640px — the full scanout, with every affordance reachable (ADR-136's invariant 2).
const TASKBAR_BUTTONS: u32 = 5;
/// The chrome's fixed measurements, handed to the persona policy. These are the SAME numbers the
/// pre-persona constants encode, so `ShellPersona::Aletheia` reproduces the historic layout and
/// every GUI proof recorded before personas existed keeps its meaning.
#[cfg(test)]
const CHROME: persona::ChromeMetrics = chrome_for(W, H);

/// The chrome's measurements for a desktop of `w` x `h` (ADR-192): the panel spans the real width
/// and sits on the real bottom edge; every other measurement is the historic one.
const fn chrome_for(w: u32, h: u32) -> persona::ChromeMetrics {
    persona::ChromeMetrics {
        surface_w: w,
        surface_h: h,
        panel_h: TASKBAR_H,
        launcher_w: TASKBAR_MENU_W,
        button_w: TASKBAR_BUTTON_W,
        button_count: TASKBAR_BUTTONS,
        workspace_w: TASKBAR_WS_W,
        workspace_count: MAX_WORKSPACES as u32,
    }
}
/// Cycle the desktop's shell persona. Alt+P is free on every persona and is deliberately NOT a
/// window or workspace accelerator, so changing the convention can never also move a window.
const KEY_P: u16 = 25;
/// `Ctrl+B` / `Ctrl+F`: back / forward in the browser window (ADR-164).
const KEY_B: u16 = 48;
const KEY_F: u16 = 33;
// The widest numbered command is `9 minimize focused` (18 cells); one extra cell leaves the
// selection marker visible without truncating the accelerator label.
const MENU_COLS: u32 = 20;
const MENU_ROWS: u32 = 10;
const MENU_MARGIN: i32 = 4;
const MENU_TITLE: &[u8] = b"menu";
const MENU_ITEMS: [&[u8]; 10] = [
    b"terminal",
    b"monitor",
    b"files",
    b"shortcuts",
    b"tile windows",
    b"cascade windows",
    b"show desktop",
    b"minimize focused",
    b"maximize focused",
    b"close focused",
];
const SWITCHER_COLS: u32 = 56;
const SWITCHER_ROWS: u32 = 3;
const SWITCHER_TITLE: &[u8] = b"window switcher";
const SWITCHER_MS: u64 = 900;
/// Keystrokes the main thread may hold between drains (the console pops one per loop turn).
const TERM_INPUT_CAP: usize = 64;
/// Events drained per device per pump — bounded, so one noisy device cannot own the tick.
const EVENTS_PER_TICK: usize = 32;
/// Native desktop double-click window: half a second, expressed in the platform timer's ticks.
const DOUBLE_CLICK_MS: u64 = 500;
/// Pointer movement tolerance for a title-bar double click. A second click that moved farther
/// than this is a new click, not an implicit maximize gesture.
const DOUBLE_CLICK_SLOP_PX: u32 = 8;

/// Map the desktop's Alt+number launchers to the same managed windows exposed by the taskbar.
/// Keeping this predicate pure makes the keyboard accessibility policy independently testable.
fn alt_window_launcher(code: u16, value: u32, alt: bool) -> Option<u32> {
    if !alt || value != 1 {
        return None;
    }
    match code {
        KEY_1 => Some(WINDOW),
        KEY_2 => Some(MONITOR),
        KEY_3 => Some(FILES),
        KEY_4 => Some(HELP),
        KEY_5 => Some(BROWSER),
        _ => None,
    }
}

/// Ctrl+Alt+number selects a workspace; adding Shift moves the focused window there. Plain
/// Alt+number remains the taskbar launcher, preserving the existing desktop shortcut contract.
fn workspace_shortcut(
    code: u16,
    value: u32,
    ctrl: bool,
    alt: bool,
    shift: bool,
) -> Option<(u8, bool)> {
    if !ctrl || !alt || value != 1 {
        return None;
    }
    let workspace = match code {
        KEY_1 => 1,
        KEY_2 => 2,
        KEY_3 => 3,
        KEY_4 => 4,
        _ => return None,
    };
    Some((workspace, shift))
}

/// Every number the monitor window prints. Compared whole, so "nothing changed" is a fact about
/// the panel's contents rather than about a hash of them (ADR-084).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MonitorFacts {
    free: u64,
    total: u64,
    kb_ev: u64,
    pt_ev: u64,
    posted: u64,
    dropped: u64,
    refused: u64,
    windows: u64,
    closes: u64,
    drags: u64,
    focus: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TaskbarFacts {
    terminal: u8,
    monitor: u8,
    help: u8,
    focus: u32,
    hover: u8,
    keyboard_resize: bool,
    uptime_s: u64,
    workspace: u8,
    workspace_counts: [u8; MAX_WORKSPACES as usize],
    keyboard_target: u8,
    /// The shell convention in force. It joins the repaint signature because a persona change
    /// moves every affordance: without it the panel would keep the previous layout's pixels until
    /// some unrelated fact happened to change.
    persona: ShellPersona,
}

/// The machine's live desktop: its devices, its decoders, its compositor and input session, its
/// managed windows, their grids, and the GPU resource it composes into.
pub struct Desktop<H: VirtioHal, T: Transport + ConfigWrite> {
    kb: VirtioInput<H, T>,
    tab: VirtioInput<H, T>,
    kb_dec: KeyDecoder,
    pt_dec: PointerDecoder,
    comp: Compositor,
    sess: u64,
    wm: WindowManager,
    gpu: VirtioGpu<H, T>,
    pages: Vec<usize>,
    /// The desktop's LOGICAL size (ADR-192, ADR-194): the framebuffer divided by `scale`.
    w: u32,
    h: u32,
    /// The framebuffer's device size and the UI scale.
    fb_w: u32,
    fb_h: u32,
    scale: u32,
    posted: u64,
    term: TextGrid,
    packed: Vec<u8>,
    mon: TextGrid,
    mon_packed: Vec<u8>,
    mon_sig: MonitorFacts,
    help: TextGrid,
    help_packed: Vec<u8>,
    help_token: u64,
    files: TextGrid,
    files_packed: Vec<u8>,
    files_token: u64,
    browser: TextGrid,
    browser_packed: Vec<u8>,
    browser_token: u64,
    /// The window a running program draws into (ADR-215).
    app: crate::appwin::AppWindow,
    /// Set when the URL line or the page changed and the browser window owes a repaint.
    browser_dirty: bool,
    /// The URL line as typed, and the last URL entered, latched until the platform collects it.
    url_line: [u8; URL_LINE_CAP],
    url_len: usize,
    navigation: Option<BrowserRequest>,
    /// Enter was pressed and the platform has not pushed a page back yet (ADR-160).
    browser_fetching: bool,
    /// The page text the platform pushed (the navigation model's rendering), bounded.
    page: [u8; PAGE_CAP],
    page_len: usize,
    /// The namespace view. It holds no device: the platform pushes listings into it.
    panel: FilePanel,
    /// Set when the panel's model changed and its window owes a repaint.
    files_dirty: bool,
    /// The last file-panel row pressed and when, for the double-click activation gesture.
    last_panel_click: Option<(usize, u64)>,
    /// The name the user activated, latched until the platform collects it.
    file_activation: Option<[u8; crate::filepanel::NAME_CAP]>,
    taskbar: TextGrid,
    taskbar_packed: Vec<u8>,
    taskbar_token: u64,
    taskbar_sig: TaskbarFacts,
    taskbar_keyboard_target: Option<u8>,
    menu: TextGrid,
    menu_packed: Vec<u8>,
    menu_token: u64,
    menu_selected: usize,
    switcher: TextGrid,
    switcher_packed: Vec<u8>,
    switcher_token: u64,
    switcher_until: u64,
    chrome_focus: u32,
    keyboard_resize: bool,
    /// Keystrokes drained from the terminal's queue, waiting for the console's `getc`.
    term_input: VecDeque<u8>,
    /// Where the pointer last was (mirrored from the cursor, so a press knows it).
    pointer: (u32, u32),
    /// Last title-bar click: window id, scanout position and timer tick. Kept as presentation
    /// input state only; it never becomes window-manager ownership state.
    last_title_click: Option<(u32, u32, u32, u64)>,
    /// The active shell convention. Presentation-only: it moves chrome, never authority.
    persona: ShellPersona,
    /// The persona's resolved geometry, recomputed once per persona change rather than per event
    /// so the pointer hot path stays a handful of comparisons.
    chrome: ChromeLayout,
}

/// Decide whether a title-bar press is the second click of a double click. This pure predicate
/// keeps timing policy separate from pointer routing and makes the gesture deterministic for a
/// given timer frequency and event stream.
fn is_title_double_click(
    previous: Option<(u32, u32, u32, u64)>,
    id: u32,
    x: u32,
    y: u32,
    now: u64,
    hz: u64,
) -> bool {
    let Some((prev_id, prev_x, prev_y, prev_tick)) = previous else {
        return false;
    };
    let window = hz.saturating_mul(DOUBLE_CLICK_MS) / 1000;
    let window = window.max(1);
    prev_id == id
        && now.wrapping_sub(prev_tick) <= window
        && prev_x.abs_diff(x) <= DOUBLE_CLICK_SLOP_PX
        && prev_y.abs_diff(y) <= DOUBLE_CLICK_SLOP_PX
}

/// Recognize the conventional Alt+F10 maximize/restore gesture without depending on the live
/// keyboard decoder. Keeping the predicate pure makes the desktop shortcut policy testable and
/// prevents F10 from leaking into the focused application's input queue.
fn is_maximize_shortcut(ty: u16, code: u16, value: u32, alt: bool) -> bool {
    ty == vinput::EV_KEY && code == KEY_F10 && value == 1 && alt
}

/// Recognize the conventional Alt+F9 minimize gesture without depending on the live keyboard
/// decoder. Keeping the predicate pure makes the desktop shortcut policy testable and prevents
/// F9 from leaking into the focused application's input queue.
fn is_minimize_shortcut(ty: u16, code: u16, value: u32, alt: bool) -> bool {
    ty == vinput::EV_KEY && code == KEY_F9 && value == 1 && alt
}

/// Recognize the conventional focused-window close gestures. Alt+F4 remains the desktop-wide
/// close shortcut; Ctrl+W adds the familiar application/window close gesture without requiring
/// a function-key row. Keeping both in one predicate makes the desktop policy explicit and
/// prevents either gesture from leaking into the focused application's input queue.
fn is_close_shortcut(ty: u16, code: u16, value: u32, ctrl: bool, alt: bool) -> bool {
    ty == vinput::EV_KEY
        && value == 1
        && ((code == KEY_F4 && alt) || (code == KEY_W && ctrl && !alt))
}

/// Recognize the standard keyboard context-menu gesture. Shift+F10 is useful when a pointer is
/// unavailable and opens the same compositor-owned menu at the desktop's last pointer position.
fn is_context_menu_shortcut(ty: u16, code: u16, value: u32, shift: bool) -> bool {
    ty == vinput::EV_KEY && code == KEY_F10 && value == 1 && shift
}

fn render_menu(grid: &mut TextGrid, selected: usize, out: &mut Vec<u8>) {
    // In place, not on a clone (ADR-182): this runs on every hover over the menu, and a cloned
    // grid per repaint was a leak on a heap that never frees.
    grid.clear();
    for (index, item) in MENU_ITEMS.iter().enumerate() {
        if index == selected {
            grid.write(b">");
        } else {
            grid.write(b" ");
        }
        // Keep the accelerator visible in the menu itself. This makes the existing 1-9 keyboard
        // contract discoverable instead of requiring users to infer it from the shortcut help.
        grid.put(b'1' + index as u8);
        grid.put(b' ');
        grid.write(item);
        if index + 1 < MENU_ITEMS.len() {
            grid.write(b"\n");
        }
    }
    grid.render_packed(MENU_TITLE, out);
}

fn next_menu_selection(selected: usize, down: bool) -> usize {
    if down {
        (selected + 1) % MENU_ITEMS.len()
    } else if selected == 0 {
        MENU_ITEMS.len() - 1
    } else {
        selected - 1
    }
}

/// Jump the start-menu selection to its first or last command. Home/End mirror the taskbar's
/// bounded keyboard traversal without adding another navigation authority.
fn menu_keyboard_jump(home: bool) -> usize {
    if home {
        0
    } else {
        MENU_ITEMS.len() - 1
    }
}

/// Map the number row to a menu item while the menu owns keyboard interaction. This is a
/// bounded accelerator map: there are exactly nine menu entries, so the key itself directly
/// selects one without adding another focus authority or a dynamic command registry.
fn menu_number_selection(code: u16) -> Option<usize> {
    match code {
        KEY_1 => Some(0),
        KEY_2 => Some(1),
        KEY_3 => Some(2),
        KEY_4 => Some(3),
        KEY_5 => Some(4),
        KEY_6 => Some(5),
        KEY_7 => Some(6),
        KEY_8 => Some(7),
        KEY_9 => Some(8),
        _ => None,
    }
}

/// Keyboard navigation accepts the Linux input repeat value as well as an initial press. Action
/// keys such as Enter remain press-only so holding an activation key cannot repeatedly launch or
/// mutate a window.
fn is_key_press_or_repeat(ty: u16, value: u32) -> bool {
    ty == vinput::EV_KEY && (value == 1 || value == 2)
}

/// Advance the panel's write cursor to the cell that starts at pixel `x`, padding with spaces.
///
/// The cursor only ever moves FORWARD: a cluster whose text already overran its slot keeps what it
/// painted rather than wrapping onto the next row, because a wrapped panel row would silently
/// shift every affordance below it away from the hit map.
fn pad_to_column(grid: &mut TextGrid, x: u32) {
    let target = x / crate::textgrid::CELL;
    while grid.cursor().0 < target {
        grid.put(b' ');
    }
}

/// Whether this press is the second half of a double click on the SAME file-panel row.
///
/// Pure and separate from the title bar's predicate because the gestures differ: a title-bar
/// double click tolerates pointer travel in pixels, while a row double click tolerates none —
/// the row index either matches or the user aimed at a different file.
fn is_panel_double_click(last: Option<(usize, u64)>, row: usize, now: u64, timer_hz: u64) -> bool {
    let Some((prev_row, then)) = last else {
        return false;
    };
    if prev_row != row || timer_hz == 0 {
        return false;
    }
    let elapsed_ms = now.saturating_sub(then).saturating_mul(1000) / timer_hz;
    elapsed_ms <= DOUBLE_CLICK_MS
}

/// Whether this event is the persona cycle accelerator: Alt+P, without Ctrl. Requiring Alt alone
/// keeps Ctrl+Alt free for the window accelerators, so the convention key can never be mistaken
/// for a command that moves or closes a window.
fn is_persona_shortcut(ty: u16, code: u16, value: u32, alt: bool, ctrl: bool) -> bool {
    ty == vinput::EV_KEY && code == KEY_P && value == 1 && alt && !ctrl
}

/// The managed application each panel button launches, in panel order. The persona decides WHERE
/// the cluster sits; this array decides what the cluster contains, so a convention change can
/// never silently reorder the applications.
const TASKBAR_APPS: [u32; TASKBAR_BUTTONS as usize] = [WINDOW, MONITOR, FILES, HELP, BROWSER];

/// Resolve a taskbar x-coordinate to either the desktop launcher or one managed application under
/// the active persona's chrome layout. Keeping the hit map pure makes the launcher boundary
/// testable without a live compositor, for every persona.
fn taskbar_target(chrome: &ChromeLayout, metrics: persona::ChromeMetrics, x: u32) -> Option<u32> {
    match chrome.hit(metrics, x) {
        ChromeHit::Launcher => Some(MENU),
        ChromeHit::Button(n) => TASKBAR_APPS.get(n as usize).copied(),
        _ => None,
    }
}

/// Resolve the taskbar's workspace strip to the user-facing workspace number. This is separate
/// from `taskbar_target` because workspaces are desktop state, not managed application windows.
fn taskbar_workspace_target(
    chrome: &ChromeLayout,
    metrics: persona::ChromeMetrics,
    x: u32,
) -> Option<u8> {
    match chrome.hit(metrics, x) {
        ChromeHit::Workspace(n) => Some(n),
        _ => None,
    }
}

/// Return a stable presentation id for the taskbar affordance under the pointer. Zero means
/// ordinary taskbar chrome; 1 is the launcher, 2..=4 are the managed application buttons and
/// 10..=13 are workspaces 1..=4. The id is presentation-only and never becomes WM authority, and
/// it is persona-independent: the same affordance keeps the same id wherever the persona puts it.
fn taskbar_hover_target(chrome: &ChromeLayout, metrics: persona::ChromeMetrics, x: u32) -> u8 {
    match chrome.hit(metrics, x) {
        ChromeHit::Launcher => 1,
        ChromeHit::Button(n) => 2 + n as u8,
        ChromeHit::Workspace(n) => 9 + n,
        ChromeHit::None => 0,
    }
}

fn next_taskbar_keyboard_target(current: u8, right: bool) -> u8 {
    let current = if current == 0 { 1 } else { current };
    let max = 9 + MAX_WORKSPACES;
    if right {
        if current >= max {
            1
        } else {
            current + 1
        }
    } else if current <= 1 {
        max
    } else {
        current - 1
    }
}

fn taskbar_keyboard_jump(home: bool) -> u8 {
    if home {
        1
    } else {
        9 + MAX_WORKSPACES
    }
}

/// Return the taskbar affordance immediately after `current` in the forward direction, treating
/// the launcher as the first stop. Keeping this separate from the wrapping helper lets callers
/// implement a one-way traversal without duplicating the taskbar order.
fn taskbar_keyboard_next(current: u8) -> u8 {
    next_taskbar_keyboard_target(current, true)
}

/// Return the taskbar affordance immediately before `current` in the reverse direction. Keeping
/// reverse F6 traversal on the same canonical order makes Shift+F6 symmetric with F6 without
/// introducing a second taskbar layout.
fn taskbar_keyboard_previous(current: u8) -> u8 {
    next_taskbar_keyboard_target(current, false)
}

/// Return a compact second-row hint for the currently highlighted taskbar affordance. The hint
/// is presentation-only: it describes the same fixed ids used by pointer and keyboard activation
/// and never introduces another command or focus authority.
fn taskbar_hint(target: u8) -> &'static str {
    match target {
        1 => "open desktop menu",
        2 => "focus terminal",
        3 => "focus system monitor",
        4 => "open shortcut reference",
        10 => "switch to workspace 1",
        11 => "switch to workspace 2",
        12 => "switch to workspace 3",
        13 => "switch to workspace 4",
        _ => "",
    }
}

/// Return the switcher's compact label for a managed window. Closed/minimized windows are
/// omitted by the caller because `WindowManager::cycle_focus` can only select visible windows;
/// keeping the presentation list aligned with that authority prevents Alt+Tab from advertising
/// targets that the next focus operation cannot actually reach.
fn switcher_entry(id: u32, focus: u32) -> Option<&'static str> {
    match id {
        WINDOW => Some(if focus == WINDOW {
            ">aletheia"
        } else {
            " aletheia"
        }),
        MONITOR => Some(if focus == MONITOR {
            ">monitor"
        } else {
            " monitor"
        }),
        HELP => Some(if focus == HELP {
            ">shortcuts"
        } else {
            " shortcuts"
        }),
        _ => None,
    }
}

/// Render a bounded empty-state label when no managed window can currently receive focus. The
/// switcher remains useful feedback after Show Desktop, minimization, or closing the final
/// application instead of presenting an apparently blank overlay.
fn switcher_empty_state(has_entries: bool) -> &'static str {
    if has_entries {
        ""
    } else {
        " no reachable windows"
    }
}

/// What a desktop taken apart hands back (ADR-196): the GPU, the keyboard, the tablet, and the
/// backing pages.
pub type DesktopDevices<H, T> = (
    VirtioGpu<H, T>,
    VirtioInput<H, T>,
    VirtioInput<H, T>,
    Vec<usize>,
);

impl<H: VirtioHal + Hal, T: Transport + ConfigWrite> Desktop<H, T> {
    /// Bring the desktop up on a live GPU and a live keyboard/tablet pair: create the resource
    /// over the caller's backing pages, bind the scanout, mint the input session, open the two
    /// managed windows, focus the terminal, place the cursor, and hand the first frame to the
    /// device. Every failure is NAMED and the caller decides what to do about it — on all three
    /// targets a desktop that will not come up leaves the machine running on its serial console.
    ///
    /// # Safety
    /// The GPU and input devices must be live and exclusively the caller's, and `pages` must be
    /// [`PAGES`] identity-mapped frames the kernel owns for as long as the desktop lives.
    pub unsafe fn install(
        mut gpu: VirtioGpu<H, T>,
        kb: VirtioInput<H, T>,
        mut tab: VirtioInput<H, T>,
        pages: Vec<usize>,
        (w, h): (u32, u32),
    ) -> Result<Self, &'static str> {
        if w < W || h < H {
            return Err("the desktop is smaller than its layout needs");
        }
        if pages.len() != pages_for(w, h) {
            return Err("the desktop's backing store is not the scanout's page count");
        }
        gpu.create_resource_2d(DESKTOP_RID, w, h)
            .map_err(|_| "the desktop's GPU resource was refused")?;
        gpu.attach_backing(DESKTOP_RID, &pages)
            .map_err(|_| "the desktop's backing pages were refused")?;
        gpu.set_scanout(0, DESKTOP_RID)
            .map_err(|_| "the desktop's scanout bind was refused")?;
        // From here on the desktop is LOGICAL (ADR-194): layout, compositor, pointer and chrome
        // work in w/scale x h/scale, and the sink writes each logical pixel as a scale-sided block.
        let (fb_w, fb_h) = (w, h);
        let scale = ui_scale(w, h);
        let (w, h) = (w / scale, h / scale);
        let chrome_m = chrome_for(w, h);

        let term = TextGrid::with_history(TERM_COLS, TERM_ROWS, TERM_HISTORY_LINES);
        let (tw, th) = term.pixel_size();
        let mon = TextGrid::new(MON_COLS, MON_ROWS);
        let (mw, mh) = mon.pixel_size();
        let mut comp = Compositor::new(0x0D3A_1D05, w, h);
        let sess = comp
            .open_input_session()
            .map_err(|_| "the desktop's input session was refused")?;
        // The desktop surface is the full scanout, not a small decorative panel.  Keeping the
        // background as a real compositor surface gives the GUI an actual desktop plane behind
        // managed windows: every uncovered pixel is owned by the desktop rather than relying on
        // whatever the previous framebuffer contents happened to be.  The geometry stays within
        // the compositor's per-surface ceiling (the scanout is 640x240 = 153,600 pixels).
        let tok_panel = comp
            .mint_surface(PANEL, w, h)
            .map_err(|_| "the desktop's panel surface was refused")?;
        let _ = comp.fill_rect(PANEL, tok_panel, Rect { x: 0, y: 0, w, h }, true);
        let _ = comp.fill_rect(
            PANEL,
            tok_panel,
            Rect {
                x: 8,
                y: 8,
                w: w.saturating_sub(16),
                h: h.saturating_sub(16),
            },
            false,
        );
        comp.attach(PANEL, tok_panel, 0, 0)
            .map_err(|_| "the panel placement was refused")?;

        let mut wm = WindowManager::new();
        let tok_win = wm
            .open(
                &mut comp,
                WINDOW,
                tw,
                th,
                place_window(WINDOW_X, WINDOW_Y, (tw, th), w, h).0,
                place_window(WINDOW_X, WINDOW_Y, (tw, th), w, h).1,
            )
            .map_err(|_| "the terminal window was refused")?;
        let tok_mon = wm
            .open(
                &mut comp,
                MONITOR,
                mw,
                mh,
                place_window(MON_X, MON_Y, (mw, mh), w, h).0,
                place_window(MON_X, MON_Y, (mw, mh), w, h).1,
            )
            .map_err(|_| "the monitor window was refused")?;
        let mut packed = Vec::new();
        term.render_packed_with_cursor(TITLE, &mut packed);
        comp.fill_packed(WINDOW, tok_win, &packed)
            .map_err(|_| "the terminal window's first paint was refused")?;
        let mut mon_packed = Vec::new();
        mon.render_packed(MON_TITLE, &mut mon_packed);
        comp.fill_packed(MONITOR, tok_mon, &mon_packed)
            .map_err(|_| "the monitor window's first paint was refused")?;
        let mut help = TextGrid::new(HELP_COLS, HELP_ROWS);
        let (hw, hh) = help.pixel_size();
        let tok_help = wm
            .open(
                &mut comp,
                HELP,
                hw,
                hh,
                place_window(HELP_X, HELP_Y, (hw, hh), w, h).0,
                place_window(HELP_X, HELP_Y, (hw, hh), w, h).1,
            )
            .map_err(|_| "the shortcuts window was refused")?;
        // Keep the reference as explicit rows so the help surface cannot silently clip newly
        // added shortcuts. The grid is sized to fit this complete reference on the 640x240
        // desktop while leaving the taskbar unobstructed.
        const HELP_LINES: [&[u8]; HELP_ROWS as usize] = [
            b"F1        toggle this help",
            b"Alt+Tab   cycle focus",
            b"Alt+F4    close focused window",
            b"Alt+F9    minimize focused window",
            b"Alt+F10   maximize/restore focused",
            b"Alt+1..5 term/monitor/files/help/browser",
            b"Ctrl+Tab  cycle focus",
            b"Ctrl+Alt+Arrows  snap focused window",
            b"Ctrl+Alt+Shift+Arrows  nudge window",
            b"Ctrl+Alt+T/C  tile/cascade windows",
            b"Ctrl+Alt+R  keyboard resize mode",
            b"Ctrl+Alt+Enter/M/Backspace  max/min/close",
            b"Shift+F10  context menu",
            b"Shift+PgUp/PgDn history; drag copies, Shift+Ins paste",
            b"F6/Arrows/Tab  keyboard taskbar navigation",
            b"Space/Enter  activate taskbar selection",
            b"1-9  select a start-menu command",
            b"Alt+P  cycle the shell persona",
            b"Arrows/Enter browse and open in files",
            b"Ctrl+1..9/B/F  follow link/back/fwd in browser",
        ];
        for line in HELP_LINES {
            help.write(line);
            help.put(b'\n');
        }
        let mut help_packed = Vec::new();
        help.render_packed(HELP_TITLE, &mut help_packed);
        comp.fill_packed(HELP, tok_help, &help_packed)
            .map_err(|_| "the shortcuts window's first paint was refused")?;
        let mut browser = TextGrid::new(BROWSER_COLS, BROWSER_ROWS);
        let (bw, bh) = browser.pixel_size();
        let tok_browser = wm
            .open(
                &mut comp,
                BROWSER,
                bw,
                bh,
                place_window(BROWSER_X, BROWSER_Y, (bw, bh), w, h).0,
                place_window(BROWSER_X, BROWSER_Y, (bw, bh), w, h).1,
            )
            .map_err(|_| "the browser window was refused")?;
        browser.write(b"url> \n(type an https:// URL and press Enter; trust hosts at the console)");
        let mut browser_packed = Vec::new();
        browser.render_packed(BROWSER_TITLE, &mut browser_packed);
        comp.fill_packed(BROWSER, tok_browser, &browser_packed)
            .map_err(|_| "the browser window's first paint was refused")?;
        let mut files = TextGrid::new(FILES_COLS, FILES_ROWS);
        let (fw, fh) = files.pixel_size();
        let tok_files = wm
            .open(
                &mut comp,
                FILES,
                fw,
                fh,
                place_window(FILES_X, FILES_Y, (fw, fh), w, h).0,
                place_window(FILES_X, FILES_Y, (fw, fh), w, h).1,
            )
            .map_err(|_| "the files window was refused")?;
        let panel = FilePanel::new(FILES_VISIBLE);
        panel.render(&mut files);
        let mut files_packed = Vec::new();
        files.render_packed(FILES_TITLE, &mut files_packed);
        comp.fill_packed(FILES, tok_files, &files_packed)
            .map_err(|_| "the files window's first paint was refused")?;
        // The panel spans the real (logical) width once the screen is wider than its 100 cells.
        let taskbar = TextGrid::new((w / crate::textgrid::CELL).max(TASKBAR_COLS), TASKBAR_ROWS);
        let (tbw, tbh) = taskbar.pixel_size();
        let tok_taskbar = comp
            .mint_surface(TASKBAR, tbw, tbh)
            .map_err(|_| "the taskbar surface was refused")?;
        comp.attach(
            TASKBAR,
            tok_taskbar,
            TASKBAR_X,
            ShellPersona::default().layout(chrome_m).panel_y,
        )
        .map_err(|_| "the taskbar placement was refused")?;
        let mut taskbar_packed = Vec::new();
        taskbar.render_packed(b"desktop", &mut taskbar_packed);
        comp.fill_packed(TASKBAR, tok_taskbar, &taskbar_packed)
            .map_err(|_| "the taskbar's first paint was refused")?;
        let mut menu = TextGrid::new(MENU_COLS, MENU_ROWS);
        let (menu_w, menu_h) = menu.pixel_size();
        let tok_menu = comp
            .mint_surface(MENU, menu_w, menu_h)
            .map_err(|_| "the desktop menu surface was refused")?;
        comp.attach(MENU, tok_menu, MENU_MARGIN, MENU_MARGIN)
            .map_err(|_| "the desktop menu placement was refused")?;
        let mut menu_packed = Vec::new();
        render_menu(&mut menu, 0, &mut menu_packed);
        comp.fill_packed(MENU, tok_menu, &menu_packed)
            .map_err(|_| "the desktop menu's first paint was refused")?;
        comp.set_visible(MENU, tok_menu, false)
            .map_err(|_| "hiding the desktop menu was refused")?;
        let switcher = TextGrid::new(SWITCHER_COLS, SWITCHER_ROWS);
        let (switcher_w, switcher_h) = switcher.pixel_size();
        let tok_switcher = comp
            .mint_surface(SWITCHER, switcher_w, switcher_h)
            .map_err(|_| "the window switcher surface was refused")?;
        let switcher_x = ((w.saturating_sub(switcher_w)) / 2) as i32;
        let switcher_y = ((h.saturating_sub(switcher_h)) / 2) as i32;
        comp.attach(SWITCHER, tok_switcher, switcher_x, switcher_y)
            .map_err(|_| "the window switcher placement was refused")?;
        let mut switcher_packed = Vec::new();
        switcher.render_packed(SWITCHER_TITLE, &mut switcher_packed);
        comp.fill_packed(SWITCHER, tok_switcher, &switcher_packed)
            .map_err(|_| "the window switcher's first paint was refused")?;
        comp.set_visible(SWITCHER, tok_switcher, false)
            .map_err(|_| "hiding the window switcher was refused")?;
        comp.set_focus(sess, WINDOW)
            .map_err(|_| "focusing the terminal window was refused")?;
        let _ = wm.toggle_minimize(&mut comp, sess, HELP);
        comp.move_cursor(sess, w / 2, h / 2)
            .map_err(|_| "placing the cursor was refused")?;
        comp.set_cursor_shape(sess, CursorShape::Arrow)
            .map_err(|_| "setting the desktop cursor shape was refused")?;

        // The pointer's declared range, qualified exactly as `vinput_suite` qualifies it: a
        // device that will not say what its axes are cannot steer a cursor.
        let axis = tab.abs_info(vinput::ABS_X).zip(tab.abs_info(vinput::ABS_Y));
        let Some(((x_min, x_max), (y_min, y_max))) = axis else {
            return Err("the desktop's pointer device did not declare both absolute axes");
        };
        if x_min != 0 || y_min != 0 || x_max != y_max {
            return Err("the desktop's pointer axes do not match the qualified range");
        }
        let mut pt_dec = PointerDecoder::new(w, h);
        pt_dec.set_axis(x_max, y_max);

        let mut d = Desktop {
            kb,
            tab,
            kb_dec: KeyDecoder::new(),
            pt_dec,
            comp,
            sess,
            wm,
            gpu,
            pages,
            w,
            h,
            fb_w,
            fb_h,
            scale,
            posted: 0,
            term,
            packed,
            mon,
            mon_packed,
            mon_sig: MonitorFacts::default(),
            help,
            help_packed,
            help_token: tok_help,
            files,
            files_packed,
            files_token: tok_files,
            browser,
            browser_packed,
            browser_token: tok_browser,
            app: crate::appwin::AppWindow::new(),
            browser_dirty: false,
            url_line: [0u8; URL_LINE_CAP],
            url_len: 0,
            navigation: None,
            browser_fetching: false,
            page: [0u8; PAGE_CAP],
            page_len: 0,
            panel,
            files_dirty: false,
            last_panel_click: None,
            file_activation: None,
            taskbar,
            taskbar_packed,
            taskbar_token: tok_taskbar,
            taskbar_sig: TaskbarFacts::default(),
            taskbar_keyboard_target: None,
            menu,
            menu_packed,
            menu_token: tok_menu,
            menu_selected: 0,
            switcher,
            switcher_packed,
            switcher_token: tok_switcher,
            switcher_until: 0,
            chrome_focus: WINDOW,
            keyboard_resize: false,
            term_input: VecDeque::with_capacity(TERM_INPUT_CAP),
            pointer: (w / 2, h / 2),
            last_title_click: None,
            persona: ShellPersona::default(),
            chrome: ShellPersona::default().layout(chrome_m),
        };
        d.show_frame()?;
        Ok(d)
    }

    /// The GPU function's FULL grant list — captured after the backing attach, so a platform
    /// that builds an IOMMU window from it covers every page the desktop's frames will write.
    pub fn gpu_grants(&self) -> Vec<crate::dma::Grant> {
        self.gpu.dma_grants()
    }

    /// Raw events each device has delivered since boot.
    pub fn device_events(&self) -> (u64, u64) {
        (self.kb.events_seen(), self.tab.events_seen())
    }

    /// Take the desktop apart for a mode switch (ADR-196): turn the scanout off, destroy the
    /// desktop's GPU resource and hand back the devices and the backing pages, which the caller
    /// frees or reuses. Window contents are the desktop's and end with it.
    ///
    /// # Safety
    /// The devices must be live and this must be the only reference to the desktop.
    pub unsafe fn into_devices(mut self) -> DesktopDevices<H, T> {
        let _ = self.gpu.disable_scanout(0);
        let _ = self.gpu.detach_backing(DESKTOP_RID);
        let _ = self.gpu.unref_resource(DESKTOP_RID);
        // A device that stopped answering meanwhile still vouches for the pages the caller is
        // about to free: a reset revokes them (ADR-299).
        if self.gpu.is_wedged() {
            let _ = self.gpu.reset();
        }
        (self.gpu, self.kb, self.tab, self.pages)
    }

    /// The desktop's device size.
    pub fn framebuffer_size(&self) -> (u32, u32) {
        (self.fb_w, self.fb_h)
    }

    /// Whether the display device has stopped answering and is awaiting recovery (ADR-299).
    pub fn display_down(&self) -> bool {
        self.gpu.is_wedged()
    }

    /// Windows the manager holds open right now.
    pub fn window_count(&self) -> usize {
        self.wm.count()
    }

    /// Compose one frame through the real raster; hand it to the device ONLY if it changed.
    fn show_frame(&mut self) -> Result<u64, &'static str> {
        let mut surf = Surface::new(&self.pages, self.fb_w, self.fb_h)
            .map_err(|_| "the backing pages did not form a raster")?;
        let mut sink = ComposeSink::new(&mut surf)
            .with_wallpaper(PANEL, WALLPAPER)
            .with_scale(self.scale);
        // A program's colour frame paints its window's pixels (ADR-218).
        if let (Some((w, h, plane)), Some(at)) =
            (self.app.colour_plane(), self.comp.placement(APP_ID))
        {
            sink = sink.with_colour(APP_ID, at, (w, h), plane);
        }
        let st = self.comp.compose_frame(&mut sink);
        if sink.refusals() != 0 {
            return Err("the real raster refused a put the model's bounds allowed");
        }
        if st.pixels_blitted == 0 {
            return Ok(0); // a quiet frame moves nothing — no device traffic at all
        }
        // A wedged device is told nothing (ADR-299). The frame is composed into the backing all
        // the same, so the recovery's full transfer shows the desktop as it is by then.
        if self.gpu.is_wedged() {
            return Ok(st.pixels_blitted);
        }
        // Only what changed crosses to the device (ADR-197): the frame's damaged bounding box, not
        // the whole framebuffer - a cursor move is a few hundred bytes, not 8 MB at 1080p.
        let mut rects = [GpuRect::covering(0, 0); crate::fbcon::MAX_DIRTY];
        let mut n = 0;
        for (x, y, w, h) in sink.dirty_rects() {
            rects[n] = GpuRect {
                x,
                y,
                width: w,
                height: h,
            };
            n += 1;
        }
        // SAFETY: the device is live and ours; every rect lies inside the resource.
        unsafe {
            for rect in &rects[..n] {
                self.gpu
                    .transfer_to_host_2d(DESKTOP_RID, *rect)
                    .map_err(|_| "the desktop frame's TRANSFER was refused")?;
                self.gpu
                    .resource_flush(DESKTOP_RID, *rect)
                    .map_err(|_| "the desktop frame's FLUSH was refused")?;
            }
        }
        Ok(st.pixels_blitted)
    }

    /// Repaint any window whose grid changed, then show a frame if anything owes a repaint.
    pub fn repaint(&mut self) {
        self.refresh_window_chrome();
        if self.term.take_dirty() {
            if let Some(tok) = self.wm.token(WINDOW) {
                self.term.render_packed_with_cursor(TITLE, &mut self.packed);
                let _ = self.comp.fill_packed(WINDOW, tok, &self.packed);
            }
        }
        if self.mon.take_dirty() {
            if let Some(tok) = self.wm.token(MONITOR) {
                self.mon.render_packed(MON_TITLE, &mut self.mon_packed);
                let _ = self.comp.fill_packed(MONITOR, tok, &self.mon_packed);
            }
        }
        if self.help.take_dirty() {
            self.help.render_packed(HELP_TITLE, &mut self.help_packed);
            let _ = self
                .comp
                .fill_packed(HELP, self.help_token, &self.help_packed);
        }
        // The file panel repaints only when its MODEL changed. A listing arrives whenever the
        // platform has one; re-rendering an unchanged listing would turn a quiet desktop into a
        // per-refresh compose, which is exactly what ADR-080 bought and ADR-084 kept.
        if self.files_dirty {
            self.files_dirty = false;
            self.panel.render(&mut self.files);
        }
        if self.files.take_dirty() {
            self.files
                .render_packed(FILES_TITLE, &mut self.files_packed);
            let _ = self
                .comp
                .fill_packed(FILES, self.files_token, &self.files_packed);
        }
        if self.browser_dirty {
            self.browser_dirty = false;
            self.render_browser();
        }
        if self.browser.take_dirty() {
            self.browser
                .render_packed(BROWSER_TITLE, &mut self.browser_packed);
            let _ = self
                .comp
                .fill_packed(BROWSER, self.browser_token, &self.browser_packed);
        }
        self.refresh_taskbar();
        if self.comp.has_pending_damage() {
            let _ = self.show_frame();
        }
    }

    /// The title band is the desktop's focus indicator. Repaint all managed titles only when
    /// focus actually changes; the focused title gets a leading `>` while the other title keeps
    /// its plain name. This makes keyboard focus visible without adding a second authority or a
    /// timer-driven repaint path.
    fn refresh_window_chrome(&mut self) {
        let focus = self.comp.focus().unwrap_or(0);
        if focus == self.chrome_focus {
            return;
        }
        self.chrome_focus = focus;
        if let Some(tok) = self.wm.token(WINDOW) {
            self.term.render_packed_with_cursor(
                if focus == WINDOW { b">aletheia" } else { TITLE },
                &mut self.packed,
            );
            let _ = self.comp.fill_packed(WINDOW, tok, &self.packed);
        }
        if let Some(tok) = self.wm.token(MONITOR) {
            self.mon.render_packed(
                if focus == MONITOR {
                    b">monitor"
                } else {
                    MON_TITLE
                },
                &mut self.mon_packed,
            );
            let _ = self.comp.fill_packed(MONITOR, tok, &self.mon_packed);
        }
        if let Some(tok) = self.wm.token(HELP) {
            self.help.render_packed(
                if focus == HELP {
                    b">shortcuts"
                } else {
                    HELP_TITLE
                },
                &mut self.help_packed,
            );
            let _ = self.comp.fill_packed(HELP, tok, &self.help_packed);
        }
    }

    /// Keep the taskbar labels/state aligned with the live window set. The taskbar is a
    /// compositor surface, not a managed application window, so it never participates in WM
    /// focus or ownership routing. Its buttons are handled by `taskbar_press` below.
    fn refresh_taskbar(&mut self) {
        let state = |id| match self.wm.is_open(id) {
            false => 0,
            true if self.wm.is_minimized(&self.comp, id) == Some(true) => 1,
            true => 2,
        };
        let sig = TaskbarFacts {
            persona: self.persona,
            terminal: state(WINDOW),
            monitor: state(MONITOR),
            help: state(HELP),
            focus: self.comp.focus().unwrap_or(0),
            hover: match (
                self.comp.placement(TASKBAR),
                self.comp.surface_size(TASKBAR),
            ) {
                (Some((tx, ty)), Some((tw, th))) => {
                    let lx = self.pointer.0 as i32 - tx;
                    let ly = self.pointer.1 as i32 - ty;
                    if lx >= 0
                        && ly >= crate::textgrid::TITLE_H as i32
                        && (lx as u32) < tw
                        && (ly as u32) < th
                    {
                        taskbar_hover_target(&self.chrome, chrome_for(self.w, self.h), lx as u32)
                    } else {
                        0
                    }
                }
                _ => 0,
            },
            keyboard_resize: self.keyboard_resize,
            uptime_s: {
                let hz = H::timer_freq_hz();
                H::timer_ticks().checked_div(hz).unwrap_or(0)
            },
            workspace: self.wm.current_workspace(),
            workspace_counts: core::array::from_fn(|i| {
                self.wm.workspace_count(i as u8 + 1).min(9) as u8
            }),
            keyboard_target: self.taskbar_keyboard_target.unwrap_or(0),
        };
        if sig == self.taskbar_sig {
            return;
        }
        self.taskbar_sig = sig;
        self.taskbar.clear();
        // The painter walks to the SAME origins the hit map reads out of `self.chrome`. Writing
        // the strip contiguously would paint the packed layout no matter which persona is in
        // force, and the pointer would then activate a button the user cannot see.
        pad_to_column(&mut self.taskbar, self.chrome.launcher_x);
        let _ = write!(
            self.taskbar,
            "{}[menu]",
            if sig.hover == 1 || sig.keyboard_target == 1 {
                ">"
            } else {
                " "
            },
        );
        for (n, id) in TASKBAR_APPS.iter().enumerate() {
            pad_to_column(
                &mut self.taskbar,
                self.chrome.buttons_x + n as u32 * TASKBAR_BUTTON_W,
            );
            let marked =
                sig.focus == *id || sig.hover == 2 + n as u8 || sig.keyboard_target == 2 + n as u8;
            let state = if self.wm.is_open(*id) {
                if self.wm.is_minimized(&self.comp, *id) == Some(true) {
                    "[hidden]"
                } else {
                    "[open]"
                }
            } else {
                "[closed]"
            };
            let name = match *id {
                WINDOW => "term",
                MONITOR => "mon",
                FILES => "files",
                BROWSER => "web",
                _ => "help",
            };
            let _ = write!(
                self.taskbar,
                "{}{name} {state}",
                if marked { ">" } else { " " }
            );
        }
        for workspace in 1..=MAX_WORKSPACES {
            pad_to_column(
                &mut self.taskbar,
                self.chrome.workspaces_x + (workspace as u32 - 1) * TASKBAR_WS_W,
            );
            if sig.hover == 9 + workspace || sig.keyboard_target == 9 + workspace {
                taskbar_put_hovered_workspace(
                    &mut self.taskbar,
                    workspace,
                    sig.workspace,
                    sig.workspace_counts[workspace as usize - 1],
                );
            } else {
                let marker = if workspace == sig.workspace {
                    b'*'
                } else {
                    b'0' + workspace
                };
                self.taskbar.put(b'[');
                self.taskbar.put(marker);
                self.taskbar.put(b':');
                self.taskbar
                    .put(b'0' + sig.workspace_counts[workspace as usize - 1]);
                self.taskbar.put(b']');
            }
        }
        // Keep diagnostics on the second row so the actionable application/workspace strip
        // remains visible on the 640px scanout instead of silently clipping its right edge.
        self.taskbar.put(b'\n');
        let target = if sig.hover != 0 {
            sig.hover
        } else {
            sig.keyboard_target
        };
        let hint = taskbar_hint(target);
        if hint.is_empty() {
            let _ = write!(
                self.taskbar,
                "status [{}] {}s  shell:{}  Alt+P persona  F6 navigate",
                if sig.keyboard_resize { "R" } else { "N" },
                sig.uptime_s.min(999_999_999),
                sig.persona.label(),
            );
        } else {
            let _ = write!(
                self.taskbar,
                "{}  |  status [{}] {}s  shell:{}",
                hint,
                if sig.keyboard_resize { "R" } else { "N" },
                sig.uptime_s.min(999_999_999),
                sig.persona.label(),
            );
        }
        self.taskbar
            .render_packed(b"desktop", &mut self.taskbar_packed);
        let _ = self
            .comp
            .fill_packed(TASKBAR, self.taskbar_token, &self.taskbar_packed);
    }

    fn taskbar_press(&mut self, x: u32, y: u32) -> bool {
        let Some((tx, ty)) = self.comp.placement(TASKBAR) else {
            return false;
        };
        let Some((tw, th)) = self.comp.surface_size(TASKBAR) else {
            return false;
        };
        let lx = x as i32 - tx;
        let ly = y as i32 - ty;
        if lx < 0
            || ly < 0
            || lx as u32 >= tw
            || ly as u32 >= th
            || (ly as u32) < crate::textgrid::TITLE_H
        {
            return false;
        }
        let lx = lx as u32;
        if let Some(workspace) =
            taskbar_workspace_target(&self.chrome, chrome_for(self.w, self.h), lx)
        {
            self.switch_workspace(workspace);
            return true;
        }
        let Some(target) = taskbar_target(&self.chrome, chrome_for(self.w, self.h), lx) else {
            return false;
        };
        if target == MENU {
            self.open_start_menu();
            return true;
        }
        if !self.wm.is_open(target) {
            self.reopen_taskbar_window(target);
            return true;
        }
        if let Some(workspace) = self.wm.workspace_of(target) {
            if workspace != self.wm.current_workspace() {
                self.switch_workspace(workspace);
            }
        }
        match self.wm.is_minimized(&self.comp, target) {
            Some(true) => {
                let _ = self.wm.toggle_minimize(&mut self.comp, self.sess, target);
            }
            Some(false) if self.comp.focus() == Some(target) => {
                let _ = self.wm.toggle_minimize(&mut self.comp, self.sess, target);
            }
            Some(false) => {
                if let Some(tok) = self.wm.token(target) {
                    let _ = self.comp.raise(target, tok);
                    let _ = self.comp.set_focus(self.sess, target);
                }
            }
            None => {}
        }
        if target == WINDOW {
            self.sync_terminal_geometry();
        }
        true
    }

    fn activate_taskbar_target(&mut self, target: u8) -> bool {
        if target == 1 {
            self.open_start_menu();
            return true;
        }
        if (2..=4).contains(&target) {
            let id = match target {
                2 => WINDOW,
                3 => MONITOR,
                4 => HELP,
                _ => unreachable!(),
            };
            self.focus_or_restore_window(id);
            self.refresh_cursor_shape();
            return true;
        }
        if (10..10 + MAX_WORKSPACES).contains(&target) {
            let workspace = target - 9;
            self.switch_workspace(workspace);
            self.sync_terminal_geometry();
            self.refresh_cursor_shape();
            return true;
        }
        false
    }

    fn enter_taskbar_keyboard_mode(&mut self) {
        if self.taskbar_keyboard_target.is_none() {
            self.taskbar_keyboard_target = Some(1);
            self.close_menu();
            self.close_switcher();
        }
    }

    fn move_taskbar_keyboard_target(&mut self, right: bool) {
        let current = self.taskbar_keyboard_target.unwrap_or(1);
        self.taskbar_keyboard_target = Some(next_taskbar_keyboard_target(current, right));
    }

    /// Open the desktop menu from the taskbar launcher above the taskbar rather than under the
    /// pointer. This gives the launcher conventional desktop behavior while retaining the same
    /// compositor-owned menu used by right-click and Shift+F10.
    fn open_start_menu(&mut self) {
        let Some((mw, mh)) = self.comp.surface_size(MENU) else {
            return;
        };
        // The launcher is wherever the persona put it, and the menu unfolds AWAY from the panel's
        // edge: above a bottom panel, below a top one. Anchoring to the constant would have put
        // the menu off-screen the moment a persona moved the panel to the top.
        let launcher_centre = TASKBAR_X
            .saturating_add(self.chrome.launcher_x as i32)
            .saturating_add(TASKBAR_MENU_W as i32 / 2);
        let x = launcher_centre - mw as i32 / 2;
        let y = match self.chrome.edge {
            persona::PanelEdge::Bottom => self.chrome.panel_y - mh as i32 - MENU_MARGIN,
            persona::PanelEdge::Top => self.chrome.panel_y + TASKBAR_H as i32 + MENU_MARGIN,
        };
        let max_x = W.saturating_sub(mw) as i32;
        let max_y = H.saturating_sub(mh) as i32;
        self.menu_selected = 0;
        self.repaint_menu();
        let _ = self
            .comp
            .move_surface(MENU, self.menu_token, x.clamp(0, max_x), y.clamp(0, max_y));
        let _ = self.comp.raise(MENU, self.menu_token);
        let _ = self.comp.set_visible(MENU, self.menu_token, true);
    }

    /// Open the desktop context menu at the pointer. It is compositor chrome rather than a
    /// managed application window: selecting an item still delegates the actual window change
    /// to the window manager, so the menu cannot become a second focus authority.
    fn open_menu(&mut self, x: u32, y: u32) {
        let Some((mw, mh)) = self.comp.surface_size(MENU) else {
            return;
        };
        let max_x = W.saturating_sub(mw) as i32;
        let max_y = H.saturating_sub(mh) as i32;
        let px = (x as i32 - MENU_MARGIN).clamp(0, max_x);
        let py = (y as i32 - MENU_MARGIN).clamp(0, max_y);
        self.menu_selected = 0;
        self.repaint_menu();
        let _ = self.comp.move_surface(MENU, self.menu_token, px, py);
        let _ = self.comp.raise(MENU, self.menu_token);
        let _ = self.comp.set_visible(MENU, self.menu_token, true);
    }

    fn close_menu(&mut self) {
        let _ = self.comp.set_visible(MENU, self.menu_token, false);
    }

    fn close_switcher(&mut self) {
        self.switcher_until = 0;
        let _ = self.comp.set_visible(SWITCHER, self.switcher_token, false);
    }

    /// Show transient feedback for a workspace switch. Workspace changes are otherwise easy to
    /// miss when the selected workspace has no visible windows: the taskbar marker changes, but
    /// the rest of the scanout can look almost identical. Reusing the presentation-only switcher
    /// surface keeps the desktop's surface budget fixed and gives workspace navigation the same
    /// bounded 900ms feedback lifetime as the existing Alt+Tab overview.
    fn show_workspace_notice(&mut self, workspace: u8) {
        self.switcher.clear();
        let _ = write!(self.switcher, "workspace {}", workspace);
        self.switcher
            .write(b"\n\nAlt+Tab window switcher  |  F6 taskbar");
        self.switcher
            .render_packed(b"workspace", &mut self.switcher_packed);
        let _ = self
            .comp
            .fill_packed(SWITCHER, self.switcher_token, &self.switcher_packed);
        let hz = H::timer_freq_hz();
        let duration = hz.saturating_mul(SWITCHER_MS) / 1000;
        self.switcher_until = H::timer_ticks().wrapping_add(duration.max(1));
        let _ = self.comp.raise(SWITCHER, self.switcher_token);
        let _ = self.comp.set_visible(SWITCHER, self.switcher_token, true);
    }

    /// Switch workspace through one desktop-owned path so every pointer/keyboard route gets the
    /// same transient feedback. Invalid requests remain fail-closed in the window manager.
    fn switch_workspace(&mut self, workspace: u8) -> bool {
        if workspace == self.wm.current_workspace() {
            return false;
        }
        if self
            .wm
            .switch_workspace(&mut self.comp, self.sess, workspace)
            .is_ok()
        {
            self.show_workspace_notice(workspace);
            true
        } else {
            false
        }
    }

    /// Paint a transient Alt+Tab overview above the managed windows. Focus still belongs to the
    /// window manager; this surface is presentation-only and automatically disappears after the
    /// key gesture settles, so it cannot become a second focus authority.
    fn show_switcher(&mut self) {
        let focus = self.comp.focus().unwrap_or(0);
        self.switcher.clear();
        let mut first = true;
        for id in [WINDOW, MONITOR, HELP] {
            if self.wm.is_open(id) && self.comp.is_visible(id) == Some(true) {
                if !first {
                    self.switcher.write(b"    ");
                }
                if let Some(label) = switcher_entry(id, focus) {
                    self.switcher.write(label.as_bytes());
                }
                first = false;
            }
        }
        self.switcher.write(switcher_empty_state(!first).as_bytes());
        self.switcher
            .write(b"\n\nAlt+Tab next  Shift+Alt+Tab previous  Esc/Enter close");
        self.switcher
            .render_packed(SWITCHER_TITLE, &mut self.switcher_packed);
        let _ = self
            .comp
            .fill_packed(SWITCHER, self.switcher_token, &self.switcher_packed);
        let hz = H::timer_freq_hz();
        let duration = hz.saturating_mul(SWITCHER_MS) / 1000;
        self.switcher_until = H::timer_ticks().wrapping_add(duration.max(1));
        let _ = self.comp.raise(SWITCHER, self.switcher_token);
        let _ = self.comp.set_visible(SWITCHER, self.switcher_token, true);
    }

    fn repaint_menu(&mut self) {
        render_menu(&mut self.menu, self.menu_selected, &mut self.menu_packed);
        let _ = self
            .comp
            .fill_packed(MENU, self.menu_token, &self.menu_packed);
    }

    /// Move the retained menu selection with the pointer without activating anything. Keeping
    /// hover selection in the same state as keyboard selection gives mouse users the same visible
    /// affordance and leaves activation exclusively to a press/Enter gesture.
    fn menu_hover(&mut self, x: u32, y: u32) {
        let Some((mx, my)) = self.comp.placement(MENU) else {
            return;
        };
        let Some((mw, mh)) = self.comp.surface_size(MENU) else {
            return;
        };
        let lx = x as i32 - mx;
        let ly = y as i32 - my;
        if lx < 0 || ly < crate::textgrid::TITLE_H as i32 || lx as u32 >= mw || ly as u32 >= mh {
            return;
        }
        let row = ((ly as u32 - crate::textgrid::TITLE_H) / crate::textgrid::CELL) as usize;
        if row < MENU_ITEMS.len() && row != self.menu_selected {
            self.menu_selected = row;
            self.repaint_menu();
        }
    }

    fn activate_menu_selection(&mut self) {
        match self.menu_selected {
            0 => self.focus_or_restore_window(WINDOW),
            1 => self.focus_or_restore_window(MONITOR),
            2 => self.focus_or_restore_window(FILES),
            3 => self.focus_or_restore_window(HELP),
            4 => {
                let _ = self.wm.tile_visible(&mut self.comp, self.sess);
                self.sync_terminal_geometry();
            }
            5 => {
                let _ = self.wm.cascade_visible(&mut self.comp, self.sess);
                self.sync_terminal_geometry();
            }
            6 => {
                let _ = self.wm.toggle_show_desktop(&mut self.comp, self.sess);
                self.sync_terminal_geometry();
            }
            7 => {
                if let Some(id) = self.comp.focus() {
                    let _ = self.wm.toggle_minimize(&mut self.comp, self.sess, id);
                    if id == WINDOW {
                        self.sync_terminal_geometry();
                    }
                }
            }
            8 => {
                if let Some(id) = self.comp.focus() {
                    if self.wm.is_maximized(id).is_some() {
                        let _ = self.wm.toggle_maximize(&mut self.comp, self.sess, id);
                        if id == WINDOW {
                            self.sync_terminal_geometry();
                        }
                    }
                }
            }
            9 => {
                if let Some(id) = self.comp.focus() {
                    let _ = self.wm.close(&mut self.comp, self.sess, id);
                    if id == WINDOW {
                        self.term_input.clear();
                    }
                }
            }
            _ => return,
        }
        self.close_menu();
        self.refresh_cursor_shape();
    }

    /// Handle a menu click using fixed text-row geometry. The menu never focuses an application
    /// itself; actions are translated into the same launch/layout operations as keyboard and
    /// taskbar controls.
    fn menu_press(&mut self, x: u32, y: u32) -> bool {
        let Some((mx, my)) = self.comp.placement(MENU) else {
            return false;
        };
        let Some((mw, mh)) = self.comp.surface_size(MENU) else {
            return false;
        };
        let lx = x as i32 - mx;
        let ly = y as i32 - my;
        if lx < 0 || ly < 0 || lx as u32 >= mw || ly as u32 >= mh {
            self.close_menu();
            return true;
        }
        if ly < crate::textgrid::TITLE_H as i32 {
            return true;
        }
        let row = ((ly as u32 - crate::textgrid::TITLE_H) / crate::textgrid::CELL) as usize;
        if row >= MENU_ITEMS.len() {
            return true;
        }
        self.menu_selected = row;
        self.activate_menu_selection();
        true
    }

    fn focus_or_restore_window(&mut self, id: u32) {
        if !self.wm.is_open(id) {
            self.reopen_taskbar_window(id);
        } else if let Some(workspace) = self.wm.workspace_of(id) {
            if workspace != self.wm.current_workspace() {
                self.switch_workspace(workspace);
            }
            if self.wm.is_minimized(&self.comp, id) == Some(true) {
                let _ = self.wm.toggle_minimize(&mut self.comp, self.sess, id);
            } else if let Some(tok) = self.wm.token(id) {
                let _ = self.comp.raise(id, tok);
                let _ = self.comp.set_focus(self.sess, id);
            }
        } else if self.wm.is_minimized(&self.comp, id) == Some(true) {
            let _ = self.wm.toggle_minimize(&mut self.comp, self.sess, id);
        } else if let Some(tok) = self.wm.token(id) {
            let _ = self.comp.raise(id, tok);
            let _ = self.comp.set_focus(self.sess, id);
        }
        if id == WINDOW {
            self.sync_terminal_geometry();
        }
    }

    /// Taskbar buttons are launchers as well as window switches. Closing a managed window must
    /// not strand its taskbar entry: a later click creates a fresh compositor surface and manager
    /// token, repaints the retained grid, and gives the new window normal focus/z-order authority.
    fn reopen_taskbar_window(&mut self, id: u32) {
        let (w, h, x, y) = match id {
            WINDOW => {
                let (w, h) = self.term.pixel_size();
                (w, h, WINDOW_X, WINDOW_Y)
            }
            MONITOR => {
                let (w, h) = self.mon.pixel_size();
                (w, h, MON_X, MON_Y)
            }
            HELP => {
                let (w, h) = self.help.pixel_size();
                (w, h, HELP_X, HELP_Y)
            }
            _ => return,
        };
        let (x, y) = place_window(x, y, (w, h), self.w, self.h);
        let Ok(token) = self.wm.open(&mut self.comp, id, w, h, x, y) else {
            return;
        };
        match id {
            WINDOW => {
                self.term.render_packed_with_cursor(TITLE, &mut self.packed);
                let _ = self.comp.fill_packed(WINDOW, token, &self.packed);
                self.term_input.clear();
            }
            MONITOR => {
                self.mon.render_packed(MON_TITLE, &mut self.mon_packed);
                let _ = self.comp.fill_packed(MONITOR, token, &self.mon_packed);
                self.mon_sig = MonitorFacts::default();
            }
            HELP => {
                self.help_token = token;
                self.help.render_packed(
                    if self.comp.focus() == Some(HELP) {
                        b">shortcuts"
                    } else {
                        HELP_TITLE
                    },
                    &mut self.help_packed,
                );
                let _ = self.comp.fill_packed(HELP, token, &self.help_packed);
            }
            _ => unreachable!(),
        }
        let _ = self.comp.raise(id, token);
        let _ = self.comp.set_focus(self.sess, id);
        if id == WINDOW {
            self.sync_terminal_geometry();
        }
    }

    /// Toggle the keyboard reference window through the same manager used by every application
    /// surface. Showing help therefore changes focus and z-order normally instead of bypassing
    /// the desktop's ownership boundary.
    /// Advance to the next shell persona and move the chrome to match.
    ///
    /// A persona change is a MOVE, never a rebuild: the panel surface, its token, its grid and
    /// every managed window survive untouched, and only the panel's origin and the cached hit-map
    /// geometry change. That is what keeps the switch allocation-free on a heap that never frees
    /// (ADR-063) and what keeps it from being a back door into window authority — no window is
    /// created, destroyed, focused or reordered here.
    pub fn cycle_persona(&mut self) -> ShellPersona {
        self.set_persona(self.persona.next())
    }

    /// Adopt `persona` and reposition the panel. Returns the persona now in force.
    pub fn set_persona(&mut self, persona: ShellPersona) -> ShellPersona {
        self.persona = persona;
        self.chrome = persona.layout(chrome_for(self.w, self.h));
        let _ = self
            .comp
            .move_surface(TASKBAR, self.taskbar_token, TASKBAR_X, self.chrome.panel_y);
        // The hover id is geometry-derived, so a moved panel invalidates it: recompute from the
        // pointer's CURRENT position rather than leaving a button lit under nothing.
        self.refresh_cursor_shape();
        self.persona
    }

    /// Hand the file panel a fresh listing of the namespace.
    ///
    /// The desktop owns no block device on purpose: the platform already holds the filesystem
    /// and the device, and threading a fourth generic parameter through three kernels to put
    /// disk I/O on the compositor's tick would make a slow device a frozen cursor. The panel
    /// reuses its row storage, so calling this on every change does not grow the heap.
    pub fn set_file_listing<I: Iterator<Item = FileRow>>(
        &mut self,
        entries: I,
        free_blocks: u32,
        total_blocks: u32,
    ) {
        self.panel
            .replace_listing(entries, free_blocks, total_blocks);
        self.files_dirty = true;
    }

    /// The name the user last activated in the file panel, if any, and clear it.
    ///
    /// Activation is REPORTED rather than performed: the panel says which row, the desktop says
    /// nothing about what opening it means, and the platform — which is the only part that holds
    /// the device — decides. Returning the name (not an index) means a listing that changed
    /// between the click and the read cannot open a different file than the one that was clicked.
    pub fn take_file_activation(&mut self) -> Option<[u8; crate::filepanel::NAME_CAP]> {
        self.file_activation.take()
    }

    /// Turn a scanout-space press into a file-panel row selection.
    ///
    /// The double click is the ACTIVATION, matching the title bar's maximize gesture and every
    /// other desktop in the world; a single click only selects, so a mis-aimed click cannot open
    /// a file.
    fn file_panel_press(&mut self, px: u32, py: u32) {
        let Some((x, y)) = self.comp.placement(FILES) else {
            return;
        };
        let local_y = py as i32 - y - crate::textgrid::TITLE_H as i32;
        if local_y < 0 || px < x as u32 {
            return;
        }
        let row = local_y as usize / crate::textgrid::CELL as usize;
        let action = self.panel.select_at_row(row);
        self.apply_panel_action(action);
        if let PanelAction::Selected(index) = action {
            let now = H::timer_ticks();
            if is_panel_double_click(self.last_panel_click, index, now, H::timer_freq_hz()) {
                self.last_panel_click = None;
                let activated = self.panel.activate();
                self.apply_panel_action(activated);
            } else {
                self.last_panel_click = Some((index, now));
            }
        }
    }

    /// Route a key to the file panel when it holds focus. Returns whether the panel consumed it.
    fn file_panel_key(&mut self, code: u16) -> bool {
        if self.comp.focus() != Some(FILES) {
            return false;
        }
        let action = match code {
            KEY_UP => self.panel.step(false),
            KEY_DOWN => self.panel.step(true),
            KEY_HOME => self.panel.jump(false),
            KEY_END => self.panel.jump(true),
            KEY_ENTER => self.panel.activate(),
            _ => return false,
        };
        self.apply_panel_action(action);
        true
    }

    /// Turn a panel action into desktop state. A selection owes a repaint; an activation also
    /// latches the NAME for the platform to collect.
    fn apply_panel_action(&mut self, action: PanelAction) {
        match action {
            PanelAction::Selected(_) => self.files_dirty = true,
            PanelAction::Activated(_) => {
                self.files_dirty = true;
                if let Some(row) = self.panel.selected_row() {
                    let mut name = [0u8; crate::filepanel::NAME_CAP];
                    let bytes = row.name();
                    name[..bytes.len()].copy_from_slice(bytes);
                    self.file_activation = Some(name);
                }
            }
            PanelAction::Refused(_) => {}
        }
    }

    /// The file panel's live counters, for the boot log and the `input` readout.
    pub fn file_panel_facts(&self) -> (usize, u64, u64) {
        (
            self.panel.len(),
            self.panel.listings,
            self.panel.entries_dropped,
        )
    }

    /// The persona in force. Presentation state, exposed for the boot proof and the panel text.
    pub fn persona(&self) -> ShellPersona {
        self.persona
    }

    /// The persona's resolved chrome geometry, exposed so the boot proof can assert the SAME
    /// value the hit map and the painter use rather than a recomputed copy of it.
    pub fn chrome(&self) -> ChromeLayout {
        self.chrome
    }

    fn toggle_help(&mut self) {
        if self.wm.is_open(HELP) {
            let _ = self.wm.toggle_minimize(&mut self.comp, self.sess, HELP);
        }
    }

    /// Select a compositor-owned cursor shape from the same hit geometry the window manager
    /// uses for clicks. Hover is presentation state only: it never changes focus, z-order, or
    /// ownership. The taskbar's actionable regions use the hand cursor; window resize grips use
    /// the matching directional glyph; ordinary content keeps the arrow.
    fn refresh_cursor_shape(&mut self) {
        let (x, y) = self.pointer;
        if self.keyboard_resize && self.comp.focus().is_some() {
            let _ = self
                .comp
                .set_cursor_shape(self.sess, CursorShape::Crosshair);
            return;
        }
        let shape = if let Some((tx, ty)) = self.comp.placement(TASKBAR) {
            let Some((tw, th)) = self.comp.surface_size(TASKBAR) else {
                return;
            };
            let lx = x as i32 - tx;
            let ly = y as i32 - ty;
            // The hand appears over an AFFORDANCE, and the persona decides where those are. This
            // asks the same layout the hit map and the painter ask, so the cursor cannot promise
            // a button that is not there.
            let over_affordance = lx >= 0
                && self.chrome.hit(chrome_for(self.w, self.h), lx as u32) != ChromeHit::None;
            if over_affordance
                && ly >= crate::textgrid::TITLE_H as i32
                && lx < tw as i32
                && ly < th as i32
            {
                CursorShape::Hand
            } else {
                self.window_cursor_shape(x, y)
            }
        } else {
            self.window_cursor_shape(x, y)
        };
        let _ = self.comp.set_cursor_shape(self.sess, shape);
    }

    fn window_cursor_shape(&self, x: u32, y: u32) -> CursorShape {
        let Some((id, lx, ly)) = self.wm.window_at(&self.comp, x, y) else {
            return CursorShape::Arrow;
        };
        let Some((w, h)) = self.wm.size(id) else {
            return CursorShape::Arrow;
        };
        match crate::wm::hit_at(w, h, lx, ly) {
            Some(crate::wm::Hit::Resize(
                crate::wm::ResizeEdge::Left | crate::wm::ResizeEdge::Right,
            )) => CursorShape::ResizeHorizontal,
            Some(crate::wm::Hit::Resize(
                crate::wm::ResizeEdge::Top | crate::wm::ResizeEdge::Bottom,
            )) => CursorShape::ResizeVertical,
            Some(crate::wm::Hit::Resize(
                crate::wm::ResizeEdge::TopLeft | crate::wm::ResizeEdge::BottomRight,
            )) => CursorShape::ResizeDiagonal,
            Some(crate::wm::Hit::Resize(
                crate::wm::ResizeEdge::TopRight | crate::wm::ResizeEdge::BottomLeft,
            )) => CursorShape::ResizeAntiDiagonal,
            Some(crate::wm::Hit::Minimize | crate::wm::Hit::Maximize | crate::wm::Hit::Close) => {
                CursorShape::Hand
            }
            _ => CursorShape::Arrow,
        }
    }

    /// Repaint the monitor from what the machine knows about itself — but ONLY when one of
    /// those facts CHANGED (ADR-084). A panel on a timer would end the quiet desktop.
    fn refresh_monitor(&mut self, frames_free: usize, frames_total: usize) {
        if !self.wm.is_open(MONITOR) {
            return;
        }
        let (dropped, refused) = self.comp.input_counters();
        let (_, closes, drags, wm_refusals) = self.wm.counters();
        let sig = MonitorFacts {
            free: frames_free as u64,
            total: frames_total as u64,
            kb_ev: self.kb.events_seen(),
            pt_ev: self.tab.events_seen(),
            posted: self.posted,
            dropped,
            refused: refused + wm_refusals,
            windows: self.wm.count() as u64,
            closes,
            drags,
            focus: self.comp.focus().unwrap_or(0) as u64,
        };
        if sig == self.mon_sig {
            return;
        }
        self.mon_sig = sig;
        self.mon.clear();
        let _ = write!(
            self.mon,
            "frames  {} of {} free\ninput   kb {} pt {} posted {}\nlost    {} dropped, {} refused\nwindows {} open, {} closed\ndrags   {}\nfocus   {}\n",
            sig.free, sig.total, sig.kb_ev, sig.pt_ev, sig.posted, sig.dropped, sig.refused,
            sig.windows, sig.closes, sig.drags, sig.focus
        );
    }

    /// A pointer batch, decided by the WINDOW MANAGER (ADR-084): the cursor already moved (the
    /// session's own plane); the press is the manager's call.
    fn pointer_batch(&mut self, batch: vinput::PointerBatch) {
        if let Some(p) = batch.move_to {
            self.pointer = p;
            self.refresh_cursor_shape();
            if self.comp.is_visible(MENU) == Some(true) {
                self.menu_hover(p.0, p.1);
            }
        }
        let (px, py) = self.pointer;
        // A program's window hears the pointer over its client area (ADR-217); the desktop's own
        // handling below (focus, drag, resize) is unchanged.
        if let Some((APP_ID, lx, ly)) = self.wm.window_at(&self.comp, px, py) {
            if ly >= crate::textgrid::TITLE_H as i32 {
                let button = match batch.button {
                    Some((Button::Left, down)) => Some(down),
                    _ => None,
                };
                if batch.move_to.is_some() || button.is_some() {
                    self.app.pointer(lx as u32, ly as u32, button);
                }
            }
        }
        if batch.wheel != 0 && matches!(self.wm.window_at(&self.comp, px, py), Some((WINDOW, ..))) {
            self.term
                .scroll_view(batch.wheel.saturating_mul(WHEEL_ROWS));
        }
        if batch.move_to.is_some() && self.term.selecting() {
            if let Some((x, y)) = self.comp.placement(WINDOW) {
                self.term.select_to(px as i32 - x, py as i32 - y);
            }
        }
        if let Some((Button::Left, down)) = batch.button {
            if down {
                if self.comp.is_visible(SWITCHER) == Some(true) {
                    self.close_switcher();
                }
                if self.comp.is_visible(MENU) == Some(true) && self.menu_press(px, py) {
                    self.last_title_click = None;
                    self.taskbar_keyboard_target = None;
                    return;
                }
                if self.taskbar_press(px, py) {
                    self.last_title_click = None;
                    self.taskbar_keyboard_target = None;
                    return;
                }
                let title_hit = self
                    .wm
                    .window_at(&self.comp, px, py)
                    .and_then(|(id, lx, ly)| {
                        self.wm.size(id).and_then(|(w, h)| {
                            if crate::wm::hit_at(w, h, lx, ly) == Some(crate::wm::Hit::Title) {
                                Some(id)
                            } else {
                                None
                            }
                        })
                    });
                if let Some(id) = title_hit {
                    let now = H::timer_ticks();
                    if is_title_double_click(
                        self.last_title_click,
                        id,
                        px,
                        py,
                        now,
                        H::timer_freq_hz(),
                    ) {
                        self.last_title_click = None;
                        let _ = self.wm.toggle_maximize(&mut self.comp, self.sess, id);
                        self.sync_terminal_geometry();
                        self.refresh_cursor_shape();
                        return;
                    }
                    self.last_title_click = Some((id, px, py, now));
                } else {
                    self.last_title_click = None;
                }
                // A closed terminal takes its unread keystrokes with it: bytes the console had
                // not read belonged to a window that no longer exists.
                let at = self.wm.window_at(&self.comp, px, py);
                match self.wm.press(&mut self.comp, self.sess, px, py) {
                    // A press on the terminal's text may become a selection (ADR-323).
                    Press::Focused(WINDOW) => {
                        if let Some((_, lx, ly)) = at {
                            self.term.select_start(lx, ly);
                        }
                    }
                    // A closed terminal takes its unread keystrokes with it.
                    Press::Closed(WINDOW) => self.term_input.clear(),
                    // A press in the file panel's CLIENT area picks a row. The window manager
                    // has already decided the press belongs to this window and raised it; the
                    // panel only turns a y coordinate into a row, and even that is refused by
                    // name when it lands below the last file.
                    Press::Focused(FILES) | Press::Dragging(FILES) => self.file_panel_press(px, py),
                    _ => {}
                }
            } else {
                self.term.select_end();
                let _ = self.wm.release_at(&mut self.comp, self.sess, px, py);
            }
        }
        if batch.button == Some((Button::Right, true)) {
            self.open_menu(px, py);
            self.last_title_click = None;
        }
        if batch.move_to.is_some() {
            let resized = self.wm.motion(&mut self.comp, px, py);
            if resized == Some(WINDOW) {
                self.sync_terminal_geometry();
            }
        }
        if batch.button == Some((Button::Left, true)) {
            // Title-bar maximize/restore can change terminal geometry without a drag.
            self.sync_terminal_geometry();
        }
    }

    /// Keep the terminal text grid aligned with its compositor surface after a resize.
    fn sync_terminal_geometry(&mut self) {
        let Some((w, h)) = self.wm.size(WINDOW) else {
            return;
        };
        let cols = (w / crate::textgrid::CELL).max(1);
        let rows = (h.saturating_sub(crate::textgrid::TITLE_H) / crate::textgrid::CELL).max(1);
        if self.term.cols() != cols || self.term.rows() != rows {
            self.term.resize(cols, rows);
            self.term.render_packed_with_cursor(TITLE, &mut self.packed);
            let Some(tok) = self.wm.token(WINDOW) else {
                return;
            };
            let _ = self.comp.fill_packed(WINDOW, tok, &self.packed);
        }
    }

    /// Drain the terminal window's queue into the console's input line (owner token only).
    pub fn drain_window(&mut self) {
        self.drain_browser();
        if self.term_input.len() >= TERM_INPUT_CAP {
            return;
        }
        let Some(tok) = self.wm.token(WINDOW) else {
            return; // the terminal window was closed: there is no queue to drain
        };
        // Allocation-free (ADR-086): the pump drains every tick, and a `Vec` per tick on a heap
        // that never frees is a leak with a nicer name. The storm suite holds this claim.
        while let Ok(Some(e)) = self.comp.pop_input(WINDOW, tok) {
            if let EventKind::Key(b) = e.kind {
                // Typing returns the view to the live screen, echoed or not (ADR-322).
                self.term.scroll_to_bottom();
                if self.term_input.len() < TERM_INPUT_CAP {
                    self.term_input.push_back(b);
                } else {
                    break;
                }
            }
            if self.term_input.len() >= TERM_INPUT_CAP {
                break;
            }
        }
    }

    /// ONE tick of the desktop: drain both devices through the session, let the manager decide
    /// what the pointer did, hand the terminal's keystrokes to the console's line, refresh the
    /// monitor if a fact changed, and show a frame if anything owes a repaint. The frame
    /// allocator's reading is the platform's to report; everything else is this module's.
    ///
    /// # Safety
    /// The devices must still be live (they were at `install`), and the caller must guarantee
    /// no other reference to this desktop exists for the duration (its own interrupt posture).
    pub unsafe fn pump(&mut self, frames_free: usize, frames_total: usize) {
        if self.comp.is_visible(SWITCHER) == Some(true)
            && self.switcher_until != 0
            && H::timer_ticks() >= self.switcher_until
        {
            self.close_switcher();
        }

        // Pointer input gets a one-event fast lane before the keyboard burst. A noisy keyboard
        // must not make cursor motion/click-to-focus wait behind the full keyboard budget. The
        // follow-up loop below still drains the bounded pointer budget, so this changes only
        // latency/fairness, not the total amount of work a pump may perform.
        if let Some(ev) = self.tab.next_event() {
            self.handle_pointer_event(ev);
        }

        for _ in 0..EVENTS_PER_TICK {
            match self.kb.next_event() {
                Some(ev) => self.key_event(ev),
                None => break,
            }
        }

        for _ in 0..EVENTS_PER_TICK {
            match self.tab.next_event() {
                Some(ev) => self.handle_pointer_event(ev),
                None => break,
            }
        }
        self.drain_window();
        self.refresh_monitor(frames_free, frames_total);
        self.repaint();
        // Last, so this tick's input and drawing are done before an attempt spends its budget.
        self.gpu.recover_tick(0, DESKTOP_RID);
    }

    /// The boot's proof that THIS desktop survives losing its display (ADR-299). The wedge is
    /// forced, since QEMU always answers, and the back-off is skipped, so the check costs one
    /// attempt (up to [`RECOVERY_CHECK_TRIES`] on a stalled host) and no wait. Run it before anyone is typing: it types an `a` and a `?` and takes
    /// both back.
    ///
    /// # Safety
    /// As [`Desktop::pump`].
    pub unsafe fn recovery_check(
        &mut self,
        frames_free: usize,
        frames_total: usize,
    ) -> Result<(), &'static str> {
        let posted = self.posted;
        let sent = self.gpu.cmds_sent();
        let refused = self.gpu.local_refusals();
        self.gpu.force_wedge();
        self.pump(frames_free, frames_total);
        let down = self.display_down();
        for value in [1, 0] {
            self.key_event(vinput::RawEvent {
                ty: vinput::EV_KEY,
                code: KEY_A,
                value,
            });
        }
        self.drain_window();
        let typed = self.term_getc() == Some(b'a');
        self.posted = posted;
        self.term_write(b"?");
        let written = self.term.last_nonblank_line().ends_with(b"?");
        self.term_write(b"\x08");
        // A frame command tried while down would be refused by the driver and counted.
        let quiet = self.gpu.cmds_sent() == sent && self.gpu.local_refusals() == refused;
        let mut back = false;
        for _ in 0..RECOVERY_CHECK_TRIES {
            let sent = self.gpu.cmds_sent();
            self.gpu.retry_now();
            self.pump(frames_free, frames_total);
            if !self.display_down() {
                // Create, attach, scanout, then the whole frame's transfer and flush.
                back = self.gpu.recoveries() == 1 && self.gpu.cmds_sent() == sent + 5;
                break;
            }
        }
        self.gpu.forget_outage();
        match (down, typed, written, quiet, back) {
            (false, ..) => Err("the desktop did not report the display down"),
            (_, false, ..) => Err("a key typed while down did not reach the terminal"),
            (_, _, false, ..) => Err("a terminal write while down was lost"),
            (_, _, _, false, _) => Err("a frame command was tried while the display was down"),
            (.., false) => Err("the pump did not recover the display"),
            _ => Ok(()),
        }
    }

    /// One key event from a keyboard: the virtio one the pump drains, or a USB one the platform
    /// hands in (ADR-290). Desktop shortcuts first, then the focused window.
    pub fn key_event(&mut self, ev: vinput::RawEvent) {
        let (shift, ctrl, _) = self.kb_dec.modifiers();
        let focus_cycle = ev.ty == vinput::EV_KEY
            && ev.code == KEY_TAB
            && (ev.value == 1 || ev.value == 2)
            && ctrl;
        let (_, _, alt) = self.kb_dec.modifiers();
        let alt_focus_cycle = ev.ty == vinput::EV_KEY
            && ev.code == KEY_TAB
            && (ev.value == 1 || ev.value == 2)
            && alt;
        let alt_close = ev.ty == vinput::EV_KEY && ev.code == KEY_F4 && ev.value == 1 && alt;
        let alt_minimize = is_minimize_shortcut(ev.ty, ev.code, ev.value, alt);
        let alt_maximize = is_maximize_shortcut(ev.ty, ev.code, ev.value, alt);
        let context_menu = is_context_menu_shortcut(ev.ty, ev.code, ev.value, shift);
        let persona_cycle = is_persona_shortcut(ev.ty, ev.code, ev.value, alt, ctrl);
        let alt_launcher = if ev.ty == vinput::EV_KEY {
            alt_window_launcher(ev.code, ev.value, alt)
        } else {
            None
        };
        // The browser window's own keys (ADR-164), only while it holds focus.
        let browser_key = if ev.ty == vinput::EV_KEY && self.comp.focus() == Some(BROWSER) {
            browser_shortcut(ev.code, ev.value, ctrl, alt)
        } else {
            None
        };
        let workspace_key = if ev.ty == vinput::EV_KEY {
            workspace_shortcut(ev.code, ev.value, ctrl, alt, shift)
        } else {
            None
        };
        let resize_toggle =
            ev.ty == vinput::EV_KEY && ev.code == KEY_R && ev.value == 1 && ctrl && alt;
        let resize_direction = if self.keyboard_resize && ev.ty == vinput::EV_KEY && ev.value == 1 {
            match ev.code {
                KEY_LEFT => Some(ResizeDirection::Left),
                KEY_RIGHT => Some(ResizeDirection::Right),
                KEY_UP => Some(ResizeDirection::Up),
                KEY_DOWN => Some(ResizeDirection::Down),
                _ => None,
            }
        } else {
            None
        };
        let resize_exit = self.keyboard_resize
            && ev.ty == vinput::EV_KEY
            && ev.value == 1
            && (ev.code == KEY_ESC || ev.code == KEY_ENTER);
        let cancel_pointer_drag = ev.ty == vinput::EV_KEY
            && ev.code == KEY_ESC
            && ev.value == 1
            && self.wm.dragging().is_some();
        let help_toggle = ev.ty == vinput::EV_KEY && ev.code == KEY_F1 && ev.value == 1;
        let taskbar_enter =
            ev.ty == vinput::EV_KEY && ev.code == KEY_F6 && ev.value == 1 && !ctrl && !alt;
        let taskbar_home = self.taskbar_keyboard_target.is_some()
            && is_key_press_or_repeat(ev.ty, ev.value)
            && ev.code == KEY_HOME
            && !shift
            && !ctrl
            && !alt;
        let taskbar_end = self.taskbar_keyboard_target.is_some()
            && is_key_press_or_repeat(ev.ty, ev.value)
            && ev.code == KEY_END
            && !shift
            && !ctrl
            && !alt;
        let taskbar_left = self.taskbar_keyboard_target.is_some()
            && is_key_press_or_repeat(ev.ty, ev.value)
            && ev.code == KEY_LEFT
            && !ctrl
            && !alt;
        let taskbar_right = self.taskbar_keyboard_target.is_some()
            && is_key_press_or_repeat(ev.ty, ev.value)
            && ev.code == KEY_RIGHT
            && !ctrl
            && !alt;
        let taskbar_escape = self.taskbar_keyboard_target.is_some()
            && ev.ty == vinput::EV_KEY
            && ev.code == KEY_ESC
            && ev.value == 1;
        let taskbar_activate = self.taskbar_keyboard_target.is_some()
            && ev.ty == vinput::EV_KEY
            && ev.code == KEY_ENTER
            && ev.value == 1
            && !ctrl
            && !alt;
        let taskbar_space_activate = self.taskbar_keyboard_target.is_some()
            && ev.ty == vinput::EV_KEY
            && ev.code == KEY_SPACE
            && ev.value == 1
            && !ctrl
            && !alt;
        let taskbar_tab = self.taskbar_keyboard_target.is_some()
            && ev.ty == vinput::EV_KEY
            && ev.code == KEY_TAB
            && (ev.value == 1 || ev.value == 2)
            && !ctrl
            && !alt;
        let menu_escape = self.comp.is_visible(MENU) == Some(true)
            && ev.ty == vinput::EV_KEY
            && ev.code == KEY_ESC
            && ev.value == 1;
        let menu_up = self.comp.is_visible(MENU) == Some(true)
            && is_key_press_or_repeat(ev.ty, ev.value)
            && ev.code == KEY_UP
            && !ctrl
            && !alt;
        let menu_down = self.comp.is_visible(MENU) == Some(true)
            && is_key_press_or_repeat(ev.ty, ev.value)
            && ev.code == KEY_DOWN
            && !ctrl
            && !alt;
        let menu_home = self.comp.is_visible(MENU) == Some(true)
            && is_key_press_or_repeat(ev.ty, ev.value)
            && ev.code == KEY_HOME
            && !shift
            && !ctrl
            && !alt;
        let menu_end = self.comp.is_visible(MENU) == Some(true)
            && is_key_press_or_repeat(ev.ty, ev.value)
            && ev.code == KEY_END
            && !shift
            && !ctrl
            && !alt;
        let menu_number = if self.comp.is_visible(MENU) == Some(true)
            && is_key_press_or_repeat(ev.ty, ev.value)
            && !ctrl
            && !alt
        {
            menu_number_selection(ev.code)
        } else {
            None
        };
        let menu_activate = self.comp.is_visible(MENU) == Some(true)
            && ev.ty == vinput::EV_KEY
            && ev.code == KEY_ENTER
            && ev.value == 1
            && !ctrl
            && !alt;
        let switcher_escape = self.comp.is_visible(SWITCHER) == Some(true)
            && ev.ty == vinput::EV_KEY
            && ev.code == KEY_ESC
            && ev.value == 1;
        let switcher_accept = self.comp.is_visible(SWITCHER) == Some(true)
            && ev.ty == vinput::EV_KEY
            && ev.code == KEY_ENTER
            && ev.value == 1
            && !ctrl
            && !alt;
        let keyboard_nudge = if ev.ty == vinput::EV_KEY && ev.value == 1 && ctrl && alt && shift {
            match ev.code {
                KEY_LEFT => Some(NudgeDirection::Left),
                KEY_RIGHT => Some(NudgeDirection::Right),
                KEY_UP => Some(NudgeDirection::Up),
                KEY_DOWN => Some(NudgeDirection::Down),
                _ => None,
            }
        } else {
            None
        };
        let maximize =
            ev.ty == vinput::EV_KEY && ev.code == KEY_ENTER && ev.value == 1 && ctrl && alt;
        let close = is_close_shortcut(ev.ty, ev.code, ev.value, ctrl, alt)
            || (ev.ty == vinput::EV_KEY
                && ev.code == KEY_BACKSPACE
                && ev.value == 1
                && ctrl
                && alt);
        let minimize = ev.ty == vinput::EV_KEY && ev.code == KEY_M && ev.value == 1 && ctrl && alt;
        let tile = ev.ty == vinput::EV_KEY && ev.code == KEY_T && ev.value == 1 && ctrl && alt;
        let cascade = ev.ty == vinput::EV_KEY && ev.code == KEY_C && ev.value == 1 && ctrl && alt;
        let show_desktop =
            ev.ty == vinput::EV_KEY && ev.code == KEY_D && ev.value == 1 && ctrl && alt;
        let snap = if ev.ty == vinput::EV_KEY && ev.value == 1 && ctrl && alt {
            match ev.code {
                KEY_LEFT => Some(SnapDirection::Left),
                KEY_RIGHT => Some(SnapDirection::Right),
                KEY_UP => Some(SnapDirection::Up),
                KEY_DOWN => Some(SnapDirection::Down),
                _ => None,
            }
        } else {
            None
        };
        // Shift+PageUp/PageDown walk the terminal's history while it holds focus (ADR-322).
        let history_page = if ev.ty == vinput::EV_KEY
            && matches!(ev.value, 1 | 2)
            && shift
            && !ctrl
            && !alt
            && self.comp.focus() == Some(WINDOW)
        {
            match ev.code {
                KEY_PAGEUP => Some(1),
                KEY_PAGEDOWN => Some(-1),
                _ => None,
            }
        } else {
            None
        };
        let paste = ev.ty == vinput::EV_KEY
            && ev.code == KEY_INSERT
            && ev.value == 1
            && shift
            && !ctrl
            && !alt
            && self.comp.focus() == Some(WINDOW);
        if paste {
            self.term.request_paste();
            let _ = self.kb_dec.feed(ev);
        } else if let Some(way) = history_page {
            let page = self.term.rows().saturating_sub(1).max(1) as i32;
            self.term.scroll_view(way * page);
            let _ = self.kb_dec.feed(ev);
        } else if taskbar_enter {
            if self.taskbar_keyboard_target.is_some() {
                let current = self.taskbar_keyboard_target.unwrap_or(1);
                self.taskbar_keyboard_target = Some(if shift {
                    taskbar_keyboard_previous(current)
                } else {
                    taskbar_keyboard_next(current)
                });
            } else {
                self.enter_taskbar_keyboard_mode();
            }
            self.refresh_cursor_shape();
            let _ = self.kb_dec.feed(ev);
        } else if taskbar_home || taskbar_end {
            self.taskbar_keyboard_target = Some(taskbar_keyboard_jump(taskbar_home));
            let _ = self.kb_dec.feed(ev);
        } else if taskbar_escape {
            self.taskbar_keyboard_target = None;
            self.refresh_cursor_shape();
            let _ = self.kb_dec.feed(ev);
        } else if taskbar_left || taskbar_right {
            self.move_taskbar_keyboard_target(taskbar_right);
            let _ = self.kb_dec.feed(ev);
        } else if taskbar_tab {
            self.move_taskbar_keyboard_target(!shift);
            let _ = self.kb_dec.feed(ev);
        } else if taskbar_activate || taskbar_space_activate {
            if let Some(target) = self.taskbar_keyboard_target {
                let _ = self.activate_taskbar_target(target);
            }
            self.taskbar_keyboard_target = None;
            let _ = self.kb_dec.feed(ev);
        } else if persona_cycle {
            // Changing the convention closes transient chrome first: a menu anchored
            // to the old launcher position would otherwise be left floating beside a
            // launcher that has moved.
            self.close_menu();
            self.close_switcher();
            self.cycle_persona();
            let _ = self.kb_dec.feed(ev);
        } else if help_toggle {
            self.close_menu();
            self.close_switcher();
            self.toggle_help();
            let _ = self.kb_dec.feed(ev);
        } else if context_menu {
            self.close_switcher();
            if self.comp.is_visible(MENU) == Some(true) {
                self.close_menu();
            } else {
                self.open_menu(self.pointer.0, self.pointer.1);
            }
            let _ = self.kb_dec.feed(ev);
        } else if switcher_escape || switcher_accept {
            self.close_switcher();
            let _ = self.kb_dec.feed(ev);
        } else if menu_escape {
            self.close_menu();
            let _ = self.kb_dec.feed(ev);
        } else if menu_up || menu_down {
            self.menu_selected = next_menu_selection(self.menu_selected, menu_down);
            self.repaint_menu();
            let _ = self.kb_dec.feed(ev);
        } else if menu_home || menu_end {
            self.menu_selected = menu_keyboard_jump(menu_home);
            self.repaint_menu();
            let _ = self.kb_dec.feed(ev);
        } else if let Some(selected) = menu_number {
            self.menu_selected = selected;
            self.repaint_menu();
            let _ = self.kb_dec.feed(ev);
        } else if menu_activate {
            self.activate_menu_selection();
            let _ = self.kb_dec.feed(ev);
        } else if ev.ty == vinput::EV_KEY && ev.value == 1 && self.file_panel_key(ev.code) {
            // The file panel owns the arrows, Home/End and Enter WHILE IT HOLDS
            // FOCUS, and nowhere else — these are the terminal's keys the rest of
            // the time, so the test is focus, not the keycode.
            let _ = self.kb_dec.feed(ev);
        } else if let Some((workspace, move_focused)) = workspace_key {
            if move_focused {
                let _ = self
                    .wm
                    .move_focused_to_workspace(&mut self.comp, self.sess, workspace);
            } else {
                self.switch_workspace(workspace);
            }
            self.sync_terminal_geometry();
            self.refresh_cursor_shape();
            // Workspace shortcuts are desktop commands, never application input.
            let _ = self.kb_dec.feed(ev);
        } else if let Some(req) = browser_key {
            self.request_browser(req);
            // A browser key is a desktop command, never a byte in the URL line.
            let _ = self.kb_dec.feed(ev);
        } else if let Some(id) = alt_launcher {
            if !self.wm.is_open(id) {
                self.reopen_taskbar_window(id);
            } else {
                if let Some(workspace) = self.wm.workspace_of(id) {
                    if workspace != self.wm.current_workspace() {
                        self.switch_workspace(workspace);
                    }
                }
                match self.wm.is_minimized(&self.comp, id) {
                    Some(true) => {
                        let _ = self.wm.toggle_minimize(&mut self.comp, self.sess, id);
                    }
                    Some(false) => {
                        if let Some(tok) = self.wm.token(id) {
                            let _ = self.comp.raise(id, tok);
                            let _ = self.comp.set_focus(self.sess, id);
                        }
                    }
                    None => {}
                }
            }
            if id == WINDOW {
                self.sync_terminal_geometry();
            }
            // Preserve modifier state, but the launcher must never become application input.
            let _ = self.kb_dec.feed(ev);
        } else if alt_close {
            if let Some(id) = self.comp.focus() {
                let _ = self.wm.close(&mut self.comp, self.sess, id);
                if id == WINDOW {
                    self.term_input.clear();
                }
            }
            let _ = self.kb_dec.feed(ev);
        } else if alt_minimize {
            if let Some(id) = self.comp.focus() {
                let _ = self.wm.toggle_minimize(&mut self.comp, self.sess, id);
                if id == WINDOW {
                    self.sync_terminal_geometry();
                }
            }
            let _ = self.kb_dec.feed(ev);
        } else if resize_toggle {
            self.keyboard_resize = !self.keyboard_resize;
            self.refresh_cursor_shape();
            let _ = self.kb_dec.feed(ev);
        } else if cancel_pointer_drag {
            let cancelled = self.wm.cancel_drag(&mut self.comp);
            if cancelled == Some(WINDOW) {
                self.sync_terminal_geometry();
            }
            self.refresh_cursor_shape();
            let _ = self.kb_dec.feed(ev);
        } else if let Some(direction) = resize_direction {
            let _ = self.wm.resize_focused(&mut self.comp, direction);
            self.sync_terminal_geometry();
            let _ = self.kb_dec.feed(ev);
        } else if resize_exit {
            self.keyboard_resize = false;
            self.refresh_cursor_shape();
            let _ = self.kb_dec.feed(ev);
        } else if let Some(direction) = keyboard_nudge {
            let _ = self.wm.nudge_focused(&mut self.comp, direction);
            let _ = self.kb_dec.feed(ev);
        } else if maximize || alt_maximize {
            if let Some(id) = self.comp.focus() {
                if self.wm.is_maximized(id).is_some() {
                    let _ = self.wm.toggle_maximize(&mut self.comp, self.sess, id);
                    if id == WINDOW {
                        self.sync_terminal_geometry();
                    }
                }
            }
            // Feed the event so Ctrl/Alt state remains faithful, but never route
            // the desktop shortcut into the focused application's queue.
            let _ = self.kb_dec.feed(ev);
        } else if close {
            if let Some(id) = self.comp.focus() {
                let _ = self.wm.close(&mut self.comp, self.sess, id);
                if id == WINDOW {
                    self.term_input.clear();
                }
            }
            let _ = self.kb_dec.feed(ev);
        } else if minimize {
            if let Some(id) = self.comp.focus() {
                let _ = self.wm.toggle_minimize(&mut self.comp, self.sess, id);
                if id == WINDOW {
                    self.sync_terminal_geometry();
                }
            }
            // Keep modifier state faithful but consume the desktop shortcut.
            let _ = self.kb_dec.feed(ev);
        } else if tile {
            let _ = self.wm.tile_visible(&mut self.comp, self.sess);
            self.sync_terminal_geometry();
            let _ = self.kb_dec.feed(ev);
        } else if cascade {
            let _ = self.wm.cascade_visible(&mut self.comp, self.sess);
            self.sync_terminal_geometry();
            let _ = self.kb_dec.feed(ev);
        } else if show_desktop {
            let _ = self.wm.toggle_show_desktop(&mut self.comp, self.sess);
            self.sync_terminal_geometry();
            self.refresh_cursor_shape();
            let _ = self.kb_dec.feed(ev);
        } else if let Some(direction) = snap {
            let _ = self.wm.snap_focused(&mut self.comp, self.sess, direction);
            self.sync_terminal_geometry();
            let _ = self.kb_dec.feed(ev);
        } else if focus_cycle {
            let _ = self.wm.cycle_focus(&mut self.comp, self.sess, !shift);
            // Feed the event to the decoder too so its held modifier state remains
            // faithful. The Tab itself is deliberately not routed to the shell.
            let _ = self.kb_dec.feed(ev);
        } else if alt_focus_cycle {
            self.close_menu();
            let _ = self.wm.cycle_focus(&mut self.comp, self.sess, !shift);
            self.show_switcher();
            // Alt+Tab is a desktop-level focus gesture; never leak the Tab byte into
            // the focused application's input queue.
            let _ = self.kb_dec.feed(ev);
        } else if let Some(byte) = crate::appwin::window_key(ev.code, ev.value, ctrl, alt)
            .filter(|_| ev.ty == vinput::EV_KEY && self.comp.focus() == Some(APP_ID))
        {
            // Keys only a program's window understands (ADR-320), queued in order with its text.
            if self.comp.post_key(self.sess, byte).is_ok() {
                self.posted += 1;
            }
            let _ = self.kb_dec.feed(ev);
        } else if let Ok(nb) = vinput::route_key(&mut self.kb_dec, &mut self.comp, self.sess, ev) {
            self.posted += nb as u64;
        }
    }

    /// One event from a pointer that is not the tablet (the USB mouse, ADR-306).
    pub fn pointer_event(&mut self, ev: vinput::RawEvent) {
        self.handle_pointer_event(ev);
    }

    /// Route one pointer event through the same decoder/session path used by the bounded pump.
    /// Keeping this as a small method makes the latency fast lane share exactly the normal
    /// authority and mapping path rather than introducing a second pointer implementation.
    #[inline]
    fn handle_pointer_event(&mut self, ev: vinput::RawEvent) {
        if let Ok(batch) =
            vinput::route_pointer_motion(&mut self.pt_dec, &mut self.comp, self.sess, ev)
        {
            self.pointer_batch(batch);
        }
    }

    /// The console's output reaches the terminal window (ADR-083). A window a user closed is
    /// not a place the console still writes.
    /// Draw the browser window: the URL line as typed, then the page the platform pushed.
    fn render_browser(&mut self) {
        self.browser.clear();
        self.browser.write(b"url> ");
        let n = self.url_len;
        self.browser.write(&self.url_line[..n]);
        self.browser.put(b'\n');
        let m = self.page_len;
        let rows = self.browser.rows();
        for i in 0..m {
            let (_, row) = self.browser.cursor();
            if row + 1 >= rows && self.page[i] == b'\n' {
                break;
            }
            self.browser.put(self.page[i]);
        }
    }

    /// Drain the browser window's queue into its URL line (owner token only): printable bytes
    /// extend it, Backspace shortens it, Enter latches it for the platform to navigate to. The
    /// desktop never dials: it hands the person's text to whoever holds the network and the
    /// trust table (ADR-156), which is the console session.
    pub fn drain_browser(&mut self) {
        let Some(tok) = self.wm.token(BROWSER) else {
            return;
        };
        while let Ok(Some(e)) = self.comp.pop_input(BROWSER, tok) {
            let EventKind::Key(b) = e.kind else {
                continue;
            };
            match b {
                b'\r' | b'\n' if self.url_len > 0 => {
                    self.navigation = Some(BrowserRequest::Go(self.url_line, self.url_len));
                    self.browser_fetching = true;
                    let note = b"(fetching...)";
                    self.page[..note.len()].copy_from_slice(note);
                    self.page_len = note.len();
                }
                0x08 | 0x7f => {
                    self.url_len = self.url_len.saturating_sub(1);
                }
                0x20..=0x7e if self.url_len < URL_LINE_CAP => {
                    self.url_line[self.url_len] = b;
                    self.url_len += 1;
                }
                _ => {}
            }
            self.browser_dirty = true;
        }
    }

    /// The URL the person last entered in the browser window, if any, and clear it. Reported,
    /// not performed: the platform navigates (ADR-156) and pushes the page back.
    pub fn take_navigation(&mut self) -> Option<BrowserRequest> {
        self.navigation.take()
    }

    /// A browser key was pressed while the window held focus (ADR-164): latch the request and
    /// show that something is on its way, exactly as Enter on the URL line does.
    fn request_browser(&mut self, req: BrowserRequest) {
        self.navigation = Some(req);
        self.browser_fetching = true;
        let note = b"(fetching...)";
        self.page[..note.len()].copy_from_slice(note);
        self.page_len = note.len();
        self.browser_dirty = true;
    }

    /// Show program `owner`'s next frame in its window (ADR-215); `fill` writes the packed bitmap.
    pub fn present_app(
        &mut self,
        owner: u64,
        spec: crate::appwin::FrameSpec,
        fill: &mut dyn FnMut(&mut [u8]) -> bool,
    ) -> Result<(), crate::appwin::Refusal> {
        let at = place_window(APP_X, APP_Y, (spec.width, spec.height), self.w, self.h);
        self.app.present(
            &mut self.wm,
            &mut self.comp,
            self.sess,
            owner,
            spec,
            at,
            fill,
        )
    }

    /// The next input event for program `owner`'s window (ADR-216), encoded as `SYS_POLL_INPUT`
    /// returns it.
    pub fn poll_app(&mut self, owner: u64) -> Result<u64, crate::appwin::Refusal> {
        self.app.poll(&self.wm, &mut self.comp, owner)
    }

    /// Program `owner` has ended: its window closes (ADR-215).
    pub fn close_app(&mut self, owner: u64) {
        self.app
            .close(&mut self.wm, &mut self.comp, self.sess, owner);
    }

    /// The page the platform fetched, as the navigation model rendered it, bounded to what the
    /// window keeps.
    pub fn set_browser_page(&mut self, text: &[u8]) {
        let n = text.len().min(PAGE_CAP);
        self.page[..n].copy_from_slice(&text[..n]);
        self.page_len = n;
        self.browser_fetching = false;
        self.browser_dirty = true;
    }

    pub fn term_write(&mut self, bytes: &[u8]) {
        // A closed window can be reopened with its text, so a logout reaches it too (ADR-322).
        if !self.wm.is_open(WINDOW) && bytes != crate::textgrid::FORGET.as_bytes() {
            return;
        }
        self.term.write(bytes);
        self.repaint();
    }

    /// The text a paste chord asked for, if any (ADR-323); the console decides what happens to it.
    pub fn take_paste(&mut self, out: &mut [u8]) -> usize {
        self.term.take_paste(out)
    }

    /// One keystroke the input session routed into the terminal window, if any.
    pub fn term_getc(&mut self) -> Option<u8> {
        self.drain_window();
        if self.term_input.is_empty() {
            None
        } else {
            self.term_input.pop_front()
        }
    }

    /// Everything the console's `input` command reports, read from the live model.
    pub fn facts(&self) -> InputFacts {
        let (dropped, refusals) = self.comp.input_counters();
        let (_, closes, drags, wm_refusals) = self.wm.counters();
        let queued = match self.comp.focus() {
            Some(id) => self.comp.queued_len(id),
            None => 0,
        };
        let mut term_last = [0u8; 48];
        let line = self.term.last_nonblank_line();
        let n = line.len().min(term_last.len());
        term_last[..n].copy_from_slice(&line[..n]);
        let mut browser_url = [0u8; 64];
        let un = self.url_len.min(browser_url.len());
        browser_url[..un].copy_from_slice(&self.url_line[..un]);
        let mut browser_first = [0u8; 48];
        let first_line = self.page[..self.page_len]
            .split(|&b| b == b'\n')
            .next()
            .unwrap_or(&[]);
        let fl = first_line.len().min(browser_first.len());
        browser_first[..fl].copy_from_slice(&first_line[..fl]);
        InputFacts {
            events_posted: self.posted,
            dropped,
            refusals: refusals + wm_refusals,
            queued,
            cursor: self.comp.cursor(),
            focus: self.comp.focus(),
            kb_events: self.kb.events_seen(),
            pt_events: self.tab.events_seen(),
            kb_doorbells: self.kb.doorbells(),
            pt_doorbells: self.tab.doorbells(),
            window: self.comp.placement(WINDOW),
            term_lines: self.term.lines(),
            term_last,
            term_last_len: n as u8,
            windows: self.wm.count(),
            closes,
            drags,
            panel_rows: self.panel.len(),
            panel_listings: self.panel.listings,
            panel_dropped: self.panel.entries_dropped,
            browser_url,
            browser_url_len: un as u8,
            browser_fetching: self.browser_fetching,
            browser_page_len: self.page_len,
            browser_first,
            browser_first_len: fl as u8,
            display_down: self.gpu.is_wedged(),
            display_recoveries: self.gpu.recoveries(),
        }
    }
}

fn taskbar_put_hovered_workspace(taskbar: &mut TextGrid, workspace: u8, current: u8, count: u8) {
    taskbar.put(b'>');
    taskbar.put(b'[');
    taskbar.put(if workspace == current {
        b'*'
    } else {
        b'0' + workspace
    });
    taskbar.put(b':');
    taskbar.put(b'0' + count);
    taskbar.put(b']');
}

#[cfg(test)]
mod tests {
    use super::{
        alt_window_launcher, is_close_shortcut, is_context_menu_shortcut, is_key_press_or_repeat,
        is_maximize_shortcut, is_minimize_shortcut, is_title_double_click, menu_keyboard_jump,
        menu_number_selection, next_menu_selection, next_taskbar_keyboard_target,
        switcher_empty_state, switcher_entry, taskbar_hint, taskbar_hover_target,
        taskbar_keyboard_jump, taskbar_keyboard_next, taskbar_keyboard_previous, taskbar_target,
        taskbar_workspace_target, workspace_shortcut,
    };

    #[test]
    fn help_reference_has_one_row_per_documented_shortcut_and_fits_surface() {
        const HELP_LINES: [&[u8]; super::HELP_ROWS as usize] = [
            b"F1        toggle this help",
            b"Alt+Tab   cycle focus",
            b"Alt+F4    close focused window",
            b"Alt+F9    minimize focused window",
            b"Alt+F10   maximize/restore focused",
            b"Alt+1..5 term/monitor/files/help/browser",
            b"Ctrl+Tab  cycle focus",
            b"Ctrl+Alt+Arrows  snap focused window",
            b"Ctrl+Alt+Shift+Arrows  nudge window",
            b"Ctrl+Alt+T/C  tile/cascade windows",
            b"Ctrl+Alt+R  keyboard resize mode",
            b"Ctrl+Alt+Enter/M/Backspace  max/min/close",
            b"Shift+F10  context menu",
            b"Shift+PgUp/PgDn history; drag copies, Shift+Ins paste",
            b"F6/Arrows/Tab  keyboard taskbar navigation",
            b"Space/Enter  activate taskbar selection",
            b"1-9  select a start-menu command",
            b"Alt+P  cycle the shell persona",
            b"Arrows/Enter browse and open in files",
            b"Ctrl+1..9/B/F  follow link/back/fwd in browser",
        ];
        assert_eq!(HELP_LINES.len(), super::HELP_ROWS as usize);
        assert!(HELP_LINES
            .iter()
            .all(|line| line.len() <= super::HELP_COLS as usize));
        let (w, h) =
            crate::textgrid::TextGrid::new(super::HELP_COLS, super::HELP_ROWS).pixel_size();
        assert!(super::HELP_X + w as i32 <= super::W as i32);
        assert!(super::HELP_Y + (h as i32) < super::H as i32);
    }

    #[test]
    fn browser_keys_follow_links_and_walk_history_only_with_ctrl_on_a_press() {
        use super::BrowserRequest::*;
        assert_eq!(
            super::browser_shortcut(super::KEY_1, 1, true, false),
            Some(Follow(1))
        );
        assert_eq!(
            super::browser_shortcut(super::KEY_9, 1, true, false),
            Some(Follow(9))
        );
        assert_eq!(
            super::browser_shortcut(super::KEY_B, 1, true, false),
            Some(Back)
        );
        assert_eq!(
            super::browser_shortcut(super::KEY_F, 1, true, false),
            Some(Forward)
        );
        assert_eq!(
            super::browser_shortcut(super::KEY_1, 0, true, false),
            None,
            "a release is not a request"
        );
        assert_eq!(
            super::browser_shortcut(super::KEY_1, 1, false, false),
            None,
            "a bare digit is URL text"
        );
        assert_eq!(
            super::browser_shortcut(super::KEY_1, 1, true, true),
            None,
            "Ctrl+Alt+digit is a workspace"
        );
        assert_eq!(
            super::browser_shortcut(super::KEY_W, 1, true, false),
            None,
            "Ctrl+W stays the close gesture"
        );
    }

    #[test]
    fn alt_number_launchers_select_the_taskbar_windows() {
        assert_eq!(alt_window_launcher(2, 1, true), Some(super::WINDOW));
        assert_eq!(alt_window_launcher(3, 1, true), Some(super::MONITOR));
        assert_eq!(alt_window_launcher(4, 1, true), Some(super::FILES));
        assert_eq!(alt_window_launcher(5, 1, true), Some(super::HELP));
        assert_eq!(alt_window_launcher(6, 1, true), Some(super::BROWSER));
        assert_eq!(alt_window_launcher(2, 0, true), None);
        assert_eq!(alt_window_launcher(2, 1, false), None);
        assert_eq!(alt_window_launcher(7, 1, true), None);
    }

    #[test]
    fn ctrl_alt_numbers_select_workspaces_and_shift_moves_the_focused_window() {
        assert_eq!(
            workspace_shortcut(3, 1, true, true, false),
            Some((2, false))
        );
        assert_eq!(
            workspace_shortcut(5, 1, true, true, false),
            Some((4, false))
        );
        assert_eq!(workspace_shortcut(4, 1, true, true, true), Some((3, true)));
        assert_eq!(workspace_shortcut(3, 1, false, true, false), None);
        assert_eq!(workspace_shortcut(3, 0, true, true, false), None);
    }

    #[test]
    fn alt_f10_is_the_conventional_maximize_toggle() {
        assert!(is_maximize_shortcut(super::vinput::EV_KEY, 68, 1, true));
        assert!(!is_maximize_shortcut(super::vinput::EV_KEY, 68, 1, false));
        assert!(!is_maximize_shortcut(super::vinput::EV_KEY, 68, 0, true));
        assert!(!is_maximize_shortcut(super::vinput::EV_KEY, 67, 1, true));
    }

    #[test]
    fn alt_f9_is_the_conventional_minimize_toggle() {
        assert!(is_minimize_shortcut(super::vinput::EV_KEY, 67, 1, true));
        assert!(!is_minimize_shortcut(super::vinput::EV_KEY, 67, 1, false));
        assert!(!is_minimize_shortcut(super::vinput::EV_KEY, 67, 0, true));
        assert!(!is_minimize_shortcut(super::vinput::EV_KEY, 68, 1, true));
    }

    #[test]
    fn ctrl_w_is_a_focused_window_close_gesture_alongside_alt_f4() {
        assert!(is_close_shortcut(super::vinput::EV_KEY, 17, 1, true, false));
        assert!(is_close_shortcut(super::vinput::EV_KEY, 62, 1, false, true));
        assert!(!is_close_shortcut(
            super::vinput::EV_KEY,
            17,
            1,
            false,
            false
        ));
        assert!(!is_close_shortcut(
            super::vinput::EV_KEY,
            17,
            0,
            true,
            false
        ));
        assert!(!is_close_shortcut(super::vinput::EV_KEY, 17, 1, true, true));
    }

    #[test]
    fn shift_f10_is_the_keyboard_context_menu_gesture() {
        assert!(is_context_menu_shortcut(super::vinput::EV_KEY, 68, 1, true));
        assert!(!is_context_menu_shortcut(
            super::vinput::EV_KEY,
            68,
            1,
            false
        ));
        assert!(!is_context_menu_shortcut(
            super::vinput::EV_KEY,
            68,
            0,
            true
        ));
        assert!(!is_context_menu_shortcut(
            super::vinput::EV_KEY,
            67,
            1,
            true
        ));
    }

    #[test]
    fn context_menu_selection_wraps_in_both_directions() {
        assert_eq!(next_menu_selection(0, false), 9);
        assert_eq!(next_menu_selection(9, true), 0);
        assert_eq!(next_menu_selection(2, false), 1);
        assert_eq!(next_menu_selection(2, true), 3);
    }

    #[test]
    fn start_menu_home_and_end_jump_to_bounded_commands() {
        assert_eq!(menu_keyboard_jump(true), 0);
        assert_eq!(menu_keyboard_jump(false), 9);
    }

    #[test]
    fn menu_number_accelerators_select_each_bounded_command() {
        for (code, expected) in (super::KEY_1..=super::KEY_9).zip(0..9) {
            assert_eq!(menu_number_selection(code), Some(expected));
        }
        assert_eq!(menu_number_selection(super::KEY_END), None);
    }

    #[test]
    fn navigation_accepts_initial_press_and_repeat_but_not_release() {
        assert!(is_key_press_or_repeat(super::vinput::EV_KEY, 1));
        assert!(is_key_press_or_repeat(super::vinput::EV_KEY, 2));
        assert!(!is_key_press_or_repeat(super::vinput::EV_KEY, 0));
        assert!(!is_key_press_or_repeat(2, 2));
    }

    #[test]
    fn menu_jump_and_number_navigation_accept_key_repeat() {
        assert!(is_key_press_or_repeat(super::vinput::EV_KEY, 2));
        assert_eq!(menu_keyboard_jump(true), 0);
        assert_eq!(menu_keyboard_jump(false), 9);
        assert_eq!(menu_number_selection(super::KEY_9), Some(8));
    }

    #[test]
    fn the_boot_suites_chrome_is_the_chrome_the_desktop_actually_paints() {
        // The boot proof is only evidence about THIS desktop if it measures this desktop. A
        // divergence here would let the suite pass on geometry the machine never paints.
        assert_eq!(super::CHROME, super::persona::LIVE_CHROME);
    }

    #[test]
    fn the_default_persona_reproduces_the_historic_packed_taskbar_constants() {
        let chrome = super::ShellPersona::default().layout(super::CHROME);
        assert_eq!(chrome.launcher_x, 0);
        assert_eq!(chrome.buttons_x, super::TASKBAR_MENU_W);
        assert_eq!(
            chrome.workspaces_x,
            super::TASKBAR_MENU_W + super::TASKBAR_BUTTON_W * super::TASKBAR_BUTTONS
        );
    }

    #[test]
    fn every_persona_keeps_all_four_workspace_buttons_inside_the_scanout() {
        for persona in super::ShellPersona::ALL {
            let chrome = persona.layout(super::CHROME);
            let end = chrome.workspaces_x + super::TASKBAR_WS_W * super::MAX_WORKSPACES as u32;
            assert!(
                end <= super::W,
                "{} paints workspace 4 past the right edge ({end} > {})",
                persona.label(),
                super::W
            );
        }
    }

    #[test]
    fn taskbar_launcher_has_a_dedicated_start_region_under_every_persona() {
        for persona in super::ShellPersona::ALL {
            let chrome = persona.layout(super::CHROME);
            let label = persona.label();
            assert_eq!(
                taskbar_target(&chrome, super::CHROME, chrome.launcher_x),
                Some(super::MENU),
                "{label}"
            );
            assert_eq!(
                taskbar_target(
                    &chrome,
                    super::CHROME,
                    chrome.launcher_x + super::TASKBAR_MENU_W - 1
                ),
                Some(super::MENU),
                "{label}"
            );
            for (n, expected) in super::TASKBAR_APPS.iter().enumerate() {
                let x = chrome.buttons_x + n as u32 * super::TASKBAR_BUTTON_W;
                assert_eq!(
                    taskbar_target(&chrome, super::CHROME, x),
                    Some(*expected),
                    "{label}"
                );
            }
            let past = chrome.buttons_x + super::TASKBAR_BUTTON_W * super::TASKBAR_BUTTONS;
            assert_eq!(
                taskbar_target(&chrome, super::CHROME, past),
                None,
                "{label}"
            );
        }
    }

    #[test]
    fn taskbar_workspace_strip_has_four_disjoint_targets_under_every_persona() {
        for persona in super::ShellPersona::ALL {
            let chrome = persona.layout(super::CHROME);
            let label = persona.label();
            for workspace in 1..=super::MAX_WORKSPACES {
                let start = chrome.workspaces_x + (workspace as u32 - 1) * super::TASKBAR_WS_W;
                assert_eq!(
                    taskbar_workspace_target(&chrome, super::CHROME, start),
                    Some(workspace),
                    "{label}"
                );
                assert_eq!(
                    taskbar_workspace_target(
                        &chrome,
                        super::CHROME,
                        start + super::TASKBAR_WS_W - 1
                    ),
                    Some(workspace),
                    "{label}"
                );
            }
            assert_eq!(
                taskbar_workspace_target(
                    &chrome,
                    super::CHROME,
                    chrome.workspaces_x + super::TASKBAR_WS_W * super::MAX_WORKSPACES as u32
                ),
                None,
                "{label}"
            );
        }
    }

    #[test]
    fn taskbar_hover_map_is_stable_across_personas_and_keeps_chrome_non_actionable() {
        for persona in super::ShellPersona::ALL {
            let chrome = persona.layout(super::CHROME);
            let label = persona.label();
            // The id belongs to the affordance, not to the pixel: moving the cluster must not
            // renumber it, or the keyboard strip and the pointer strip would disagree.
            assert_eq!(
                taskbar_hover_target(&chrome, super::CHROME, chrome.launcher_x),
                1,
                "{label}"
            );
            for n in 0..super::TASKBAR_BUTTONS {
                let x = chrome.buttons_x + n * super::TASKBAR_BUTTON_W;
                assert_eq!(
                    taskbar_hover_target(&chrome, super::CHROME, x),
                    2 + n as u8,
                    "{label}"
                );
            }
            for workspace in 1..=super::MAX_WORKSPACES {
                let start = chrome.workspaces_x + (workspace as u32 - 1) * super::TASKBAR_WS_W;
                assert_eq!(
                    taskbar_hover_target(&chrome, super::CHROME, start),
                    9 + workspace,
                    "{label}"
                );
            }
            // Chrome that belongs to no cluster is not actionable. At the live metrics the three
            // clusters fill the 640px scanout exactly under some personas, so the honest test is
            // "every pixel outside every cluster reports 0", not "the pixel after the workspaces
            // reports 0" — which would be asserting a gap that a persona is entitled not to have.
            for x in (0..super::W).step_by(8) {
                let in_launcher =
                    x >= chrome.launcher_x && x < chrome.launcher_x + super::TASKBAR_MENU_W;
                let in_buttons = x >= chrome.buttons_x
                    && x < chrome.buttons_x + super::TASKBAR_BUTTON_W * super::TASKBAR_BUTTONS;
                let in_workspaces = x >= chrome.workspaces_x
                    && x < chrome.workspaces_x + super::TASKBAR_WS_W * super::MAX_WORKSPACES as u32;
                if !in_launcher && !in_buttons && !in_workspaces {
                    assert_eq!(
                        taskbar_hover_target(&chrome, super::CHROME, x),
                        0,
                        "{label} at x={x}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_persona_accelerator_is_alt_p_and_never_fires_with_ctrl_held() {
        assert!(super::is_persona_shortcut(
            super::vinput::EV_KEY,
            super::KEY_P,
            1,
            true,
            false
        ));
        assert!(!super::is_persona_shortcut(
            super::vinput::EV_KEY,
            super::KEY_P,
            1,
            true,
            true
        ));
        assert!(!super::is_persona_shortcut(
            super::vinput::EV_KEY,
            super::KEY_P,
            1,
            false,
            false
        ));
        assert!(!super::is_persona_shortcut(
            super::vinput::EV_KEY,
            super::KEY_P,
            0,
            true,
            false
        ));
    }

    #[test]
    fn taskbar_keyboard_navigation_wraps_across_all_targets() {
        let max = 9 + super::MAX_WORKSPACES;
        assert_eq!(next_taskbar_keyboard_target(1, true), 2);
        assert_eq!(next_taskbar_keyboard_target(1, false), max);
        assert_eq!(next_taskbar_keyboard_target(max, true), 1);
        assert_eq!(next_taskbar_keyboard_target(max, false), max - 1);
        assert_eq!(next_taskbar_keyboard_target(0, true), 2);
    }

    #[test]
    fn taskbar_keyboard_home_and_end_jump_to_valid_affordances() {
        assert_eq!(taskbar_keyboard_jump(true), 1);
        assert_eq!(taskbar_keyboard_jump(false), 9 + super::MAX_WORKSPACES);
    }

    #[test]
    fn taskbar_f6_forward_traversal_wraps_to_the_launcher() {
        let max = 9 + super::MAX_WORKSPACES;
        assert_eq!(taskbar_keyboard_next(1), 2);
        assert_eq!(taskbar_keyboard_next(max - 1), max);
        assert_eq!(taskbar_keyboard_next(max), 1);
        assert_eq!(taskbar_keyboard_next(0), 2);
    }

    #[test]
    fn shift_f6_reverse_traversal_wraps_to_the_last_affordance() {
        let max = 9 + super::MAX_WORKSPACES;
        assert_eq!(taskbar_keyboard_previous(1), max);
        assert_eq!(taskbar_keyboard_previous(2), 1);
        assert_eq!(taskbar_keyboard_previous(max), max - 1);
        assert_eq!(taskbar_keyboard_previous(0), max);
    }

    #[test]
    fn taskbar_hints_cover_every_actionable_affordance() {
        for target in 1..=4 {
            assert!(!taskbar_hint(target).is_empty());
        }
        for target in 10..=13 {
            assert!(!taskbar_hint(target).is_empty());
        }
        assert_eq!(taskbar_hint(0), "");
        assert_eq!(taskbar_hint(99), "");
    }

    #[test]
    fn switcher_entries_only_describe_managed_targets() {
        assert_eq!(
            switcher_entry(super::WINDOW, super::WINDOW),
            Some(">aletheia")
        );
        assert_eq!(
            switcher_entry(super::MONITOR, super::WINDOW),
            Some(" monitor")
        );
        assert_eq!(switcher_entry(super::HELP, super::HELP), Some(">shortcuts"));
        assert_eq!(switcher_entry(super::TASKBAR, super::WINDOW), None);
    }

    #[test]
    fn switcher_shows_explicit_empty_state_when_no_window_is_reachable() {
        assert_eq!(switcher_empty_state(false), " no reachable windows");
        assert_eq!(switcher_empty_state(true), "");
    }

    #[test]
    fn title_double_click_requires_same_window_and_pointer_slop() {
        let previous = Some((7, 100, 40, 1_000));
        assert!(is_title_double_click(previous, 7, 104, 44, 1_450, 1_000));
        assert!(!is_title_double_click(previous, 8, 104, 44, 1_450, 1_000));
        assert!(!is_title_double_click(previous, 7, 109, 40, 1_450, 1_000));
    }

    #[test]
    fn title_double_click_has_a_half_second_deadline() {
        let previous = Some((7, 100, 40, 1_000));
        assert!(is_title_double_click(previous, 7, 100, 40, 1_499, 1_000));
        assert!(!is_title_double_click(previous, 7, 100, 40, 1_501, 1_000));
    }

    #[test]
    fn uncalibrated_timer_still_accepts_the_next_immediate_click() {
        let previous = Some((7, 100, 40, 1_000));
        assert!(is_title_double_click(previous, 7, 100, 40, 1_000, 0));
        assert!(!is_title_double_click(previous, 7, 100, 40, 1_002, 0));
    }
}
