//! Host proof of the interactive console (REQ-CON-001, ADR-044).
//!
//! The live per-target suite (`shell::console_suite`) proves the console behaves on each CPU. These
//! tests attack it instead: the editor is the boundary a human — or anything pretending to be one —
//! reaches first, so the whole byte space is swept rather than sampled, and the dispatcher is fed
//! the inputs a careless user actually produces (a bare verb, a missing argument, a name that is all
//! whitespace, a paste far past the line bound).
use kernel_core::fs::{Filesystem, MAX_FILE_BYTES};
use kernel_core::shell::{
    self, Edit, LineEditor, Outcome, Session, ShellAction, ShellHost, COMMANDS, MAX_LINE,
};
use kernel_core::spine::{CapEngine, Constraints, Scope};
use kernel_core::storage::{BlockDevice, MemBlockDevice};

/// A host stand-in for a target's facts. Fixed values, so an assertion about output is about the
/// dispatcher's formatting rather than about the machine it ran on.
struct TestHost;

impl ShellHost for TestHost {
    fn arch(&self) -> &str {
        "test-host"
    }
    fn uptime_ns(&self) -> u64 {
        1_234_567
    }
    fn free_frames(&self) -> usize {
        900
    }
    fn total_frames(&self) -> usize {
        1024
    }
    fn privilege(&self) -> u64 {
        1
    }
    fn supervisor_terminated(&self) -> usize {
        3
    }
    fn supervisor_escalations(&self) -> usize {
        2
    }
    fn authorize(&self, _action: ShellAction) -> bool {
        true
    }
}

/// A host with a live input session whose browser window shows a page (ADR-160).
struct BrowserFactsHost {
    fetching: bool,
    page: &'static [u8],
}

impl ShellHost for BrowserFactsHost {
    fn arch(&self) -> &str {
        "test-host"
    }
    fn uptime_ns(&self) -> u64 {
        1
    }
    fn free_frames(&self) -> usize {
        1
    }
    fn total_frames(&self) -> usize {
        1
    }
    fn privilege(&self) -> u64 {
        1
    }
    fn authorize(&self, _action: ShellAction) -> bool {
        true
    }
    fn input_facts(&self) -> Option<shell::InputFacts> {
        let url = b"https://aletheia.test:8443/plain.txt";
        let mut browser_url = [0u8; 64];
        browser_url[..url.len()].copy_from_slice(url);
        let first = self.page.split(|&b| b == b'\n').next().unwrap_or(&[]);
        let mut browser_first = [0u8; 48];
        let fl = first.len().min(48);
        browser_first[..fl].copy_from_slice(&first[..fl]);
        Some(shell::InputFacts {
            events_posted: 0,
            dropped: 0,
            refusals: 0,
            queued: 0,
            cursor: None,
            focus: Some(9),
            kb_events: 0,
            pt_events: 0,
            kb_doorbells: 0,
            pt_doorbells: 0,
            window: None,
            term_lines: 0,
            term_last: [0; 48],
            term_last_len: 0,
            windows: 5,
            closes: 0,
            drags: 0,
            panel_rows: 0,
            panel_listings: 0,
            panel_dropped: 0,
            browser_url,
            browser_url_len: url.len() as u8,
            browser_fetching: self.fetching,
            browser_page_len: self.page.len(),
            browser_first,
            browser_first_len: fl as u8,
            display_down: false,
            display_recoveries: 0,
        })
    }
}

#[test]
fn the_input_readout_says_what_the_browser_window_shows() {
    // The window's own state answers, in three shapes: a page (with its first line), a fetch
    // in flight, and no page at all. This is the line the live gate reads (ADR-160).
    let cases: [(BrowserFactsHost, &str); 3] = [
        (
            BrowserFactsHost {
                fetching: false,
                page: b"https://aletheia.test:8443/pl\nHTTP 200 OK\nhello",
            },
            "browser: url \"https://aletheia.test:8443/plain.txt\", page 47 bytes, first \"https://aletheia.test:8443/pl\"",
        ),
        (
            BrowserFactsHost {
                fetching: true,
                page: b"(fetching...)",
            },
            "browser: url \"https://aletheia.test:8443/plain.txt\", fetching",
        ),
        (
            BrowserFactsHost {
                fetching: false,
                page: b"",
            },
            "browser: url \"https://aletheia.test:8443/plain.txt\", no page",
        ),
    ];
    for (host, want) in cases {
        let mut dev = device();
        Filesystem::format(&mut dev).unwrap();
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        let mut log = String::new();
        shell::execute(
            "input",
            &host,
            &mut fs,
            &mut dev,
            &[],
            &mut kernel_core::browser::Navigator::new(),
            &mut |s| log.push_str(s),
        );
        assert!(log.contains(want), "readout lacked {want:?}:\n{log}");
        assert!(log.contains("focus: surface 9"));
    }
}

struct DenyWritesHost;

impl ShellHost for DenyWritesHost {
    fn arch(&self) -> &str {
        "test-host"
    }
    fn uptime_ns(&self) -> u64 {
        0
    }
    fn free_frames(&self) -> usize {
        1
    }
    fn total_frames(&self) -> usize {
        1
    }
    fn privilege(&self) -> u64 {
        1
    }
    fn authorize(&self, action: ShellAction) -> bool {
        !matches!(action, ShellAction::Write | ShellAction::Halt)
    }
}

fn device() -> MemBlockDevice {
    MemBlockDevice::new(kernel_core::fs::FILE_DATA_START + 64)
}

/// Run one command line against a freshly formatted namespace and return everything printed.
fn run(input: &str) -> String {
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    drive(input, &mut fs, &mut dev)
}

fn drive(input: &str, fs: &mut Filesystem, dev: &mut MemBlockDevice) -> String {
    let host = TestHost;
    let mut session = Session::new();
    let mut log = String::new();
    for b in input.bytes() {
        if session.feed(b, &host, fs, dev, &mut |s| log.push_str(s)) == Outcome::Halt {
            break;
        }
    }
    log
}

// ---------------------------------------------------------------------------------------------
// The editor: what may become part of a command
// ---------------------------------------------------------------------------------------------

#[test]
fn every_byte_outside_printable_ascii_is_refused_entry_to_the_line() {
    // The whole space, not a sample: the only bytes that may end up in a command are the printable
    // ones, and the only bytes that may END a line are CR and LF.
    for byte in 0u8..=255 {
        let mut ed = LineEditor::new();
        let edit = ed.feed(byte, &mut |_| {});
        match byte {
            b'\r' | b'\n' => {
                assert_eq!(edit, Edit::Line(String::new()), "byte {byte:#04x}");
                assert!(ed.is_empty());
            }
            0x03 => assert_eq!(edit, Edit::Cancelled),
            // Tab asks the SESSION to complete: the editor owns the line, the session owns the
            // namespace. Nothing enters the line here either.
            shell::TAB => {
                assert_eq!(edit, Edit::Complete);
                assert!(ed.is_empty());
            }
            0x20..=0x7e => {
                assert_eq!(edit, Edit::Pending);
                assert_eq!(ed.len(), 1, "printable byte {byte:#04x} must be admitted");
            }
            _ => {
                assert_eq!(edit, Edit::Pending);
                assert!(ed.is_empty(), "byte {byte:#04x} must not enter the line");
            }
        }
    }
}

#[test]
fn a_refused_byte_is_never_echoed_so_the_screen_matches_the_buffer() {
    for byte in 0u8..=255 {
        if matches!(
            byte,
            b'\r' | b'\n' | 0x03 | 0x08 | 0x15 | 0x7f | 0x20..=0x7e
        ) {
            continue;
        }
        let mut ed = LineEditor::new();
        let mut echoed = String::new();
        ed.feed(byte, &mut |s| echoed.push_str(s));
        assert!(echoed.is_empty(), "byte {byte:#04x} echoed {echoed:?}");
    }
}

#[test]
fn the_line_is_bounded_and_the_bound_holds_under_a_paste_far_past_it() {
    let mut ed = LineEditor::new();
    for _ in 0..(MAX_LINE * 100) {
        ed.feed(b'x', &mut |_| {});
    }
    assert_eq!(ed.len(), MAX_LINE);

    // And the truncated line is still a valid, runnable line — dropping the tail must not corrupt
    // what was already typed.
    let mut completed = None;
    if let Edit::Line(l) = ed.feed(b'\r', &mut |_| {}) {
        completed = Some(l);
    }
    let line = completed.expect("return completes even a truncated line");
    assert_eq!(line.len(), MAX_LINE);
    assert!(line.bytes().all(|b| b == b'x'));
}

#[test]
fn backspace_cannot_walk_past_the_start_of_the_line() {
    let mut ed = LineEditor::new();
    for _ in 0..50 {
        ed.feed(0x7f, &mut |_| {});
    }
    assert!(ed.is_empty());
    ed.feed(b'a', &mut |_| {});
    ed.feed(0x08, &mut |_| {});
    ed.feed(0x08, &mut |_| {});
    assert!(ed.is_empty());
}

#[test]
fn ctrl_u_kills_the_line_without_ending_it() {
    let mut ed = LineEditor::new();
    for b in b"halt" {
        ed.feed(*b, &mut |_| {});
    }
    assert_eq!(ed.feed(0x15, &mut |_| {}), Edit::Pending);
    assert!(ed.is_empty());
}

#[test]
fn ctrl_c_discards_whatever_was_typed_and_runs_nothing() {
    let log = run("write doomed contents\x03\r");
    assert!(log.contains("^C"));
    assert!(!log.contains("wrote"));
}

// ---------------------------------------------------------------------------------------------
// The dispatcher: every refusal is a printed reason, never a panic and never a silent no-op
// ---------------------------------------------------------------------------------------------

#[test]
fn an_unknown_command_is_refused_by_name_and_the_session_continues() {
    let log = run("nope\rhelp\r");
    assert!(log.contains("unknown command 'nope'"));
    assert!(log.contains("commands:"), "the session kept going");
}

#[test]
fn faults_reports_supervisor_counters_through_inspect_authority() {
    let log = run("faults\r");
    assert!(log.contains("3 user task(s) contained, 2 fault(s) escalated"));
}

#[test]
fn denied_write_is_refused_before_filesystem_io() {
    let host = DenyWritesHost;
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let mut log = String::new();
    assert_eq!(
        shell::execute(
            "write secret value",
            &host,
            &mut fs,
            &mut dev,
            &[],
            &mut kernel_core::browser::Navigator::new(),
            &mut |s| log.push_str(s),
        ),
        Outcome::Continue
    );
    assert!(log.contains("permission denied: console.write"));
    assert_eq!(fs.list(&dev).unwrap().len(), 0);
}

#[test]
fn denied_halt_cannot_stop_session() {
    let host = DenyWritesHost;
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let mut log = String::new();
    let outcome = shell::execute(
        "halt",
        &host,
        &mut fs,
        &mut dev,
        &[],
        &mut kernel_core::browser::Navigator::new(),
        &mut |s| log.push_str(s),
    );
    assert_eq!(outcome, Outcome::Continue);
    assert!(log.contains("permission denied: system.halt"));
    assert!(!log.contains("halting."));
}

#[test]
fn console_actions_use_real_capabilities_and_revoke_fails_closed() {
    let mut engine = CapEngine::new(0xCAFE, 0);
    let console = engine.mint(
        "human:console",
        "console.*",
        Scope::All,
        Constraints::none(),
    );
    let system = engine.mint("human:console", "system.*", Scope::All, Constraints::none());
    let offered = [console, system];

    assert!(shell::authorize_with_capabilities(
        &engine,
        &offered,
        ShellAction::Inspect
    ));
    assert!(shell::authorize_with_capabilities(
        &engine,
        &offered,
        ShellAction::Write
    ));
    assert!(shell::authorize_with_capabilities(
        &engine,
        &offered,
        ShellAction::Halt
    ));

    engine.revoke(console);
    assert!(!shell::authorize_with_capabilities(
        &engine,
        &offered,
        ShellAction::Inspect
    ));
    assert!(!shell::authorize_with_capabilities(
        &engine,
        &offered,
        ShellAction::Write
    ));
    assert!(shell::authorize_with_capabilities(
        &engine,
        &offered,
        ShellAction::Halt
    ));

    engine.revoke(system);
    assert!(!shell::authorize_with_capabilities(
        &engine,
        &offered,
        ShellAction::Halt
    ));
}

#[test]
fn a_command_that_needs_an_argument_says_so_rather_than_guessing() {
    for (verb, usage) in [
        ("cat", "usage: cat NAME"),
        ("stat", "usage: stat NAME"),
        ("rm", "usage: rm NAME"),
        ("write", "usage: write NAME TEXT"),
    ] {
        let log = run(&format!("{verb}\r"));
        assert!(log.contains(usage), "{verb} printed: {log}");
    }
}

#[test]
fn a_line_of_only_whitespace_does_nothing_at_all() {
    let log = run("    \r");
    assert!(!log.contains("unknown command"));
    // Two prompts: the first, and the one after the empty line.
    assert_eq!(log.matches(shell::PROMPT).count(), 2);
}

#[test]
fn every_listed_command_is_reachable_and_every_reachable_command_is_listed() {
    let help = run("help\r");
    for (name, doc) in COMMANDS {
        let verb = name.split_whitespace().next().unwrap();
        assert!(help.contains(verb), "help omits {verb}");
        assert!(help.contains(doc), "help omits the doc for {verb}");
        // Reachable: running it must not produce the unknown-command refusal.
        let log = run(&format!("{verb}\r"));
        assert!(
            !log.contains("unknown command"),
            "{verb} is listed but not accepted"
        );
    }
}

#[test]
fn a_verb_is_matched_exactly_not_by_prefix() {
    // `hel` is not `help`, and `catx` is not `cat` — a prefix match would make typos destructive.
    for verb in ["hel", "helpp", "catx", "rmm", "writeX"] {
        let log = run(&format!("{verb} something\r"));
        assert!(log.contains("unknown command"), "{verb} was matched");
    }
}

// ---------------------------------------------------------------------------------------------
// The namespace: the console drives the real filesystem, and its refusals are the fs's own
// ---------------------------------------------------------------------------------------------

#[test]
fn write_then_cat_returns_the_bytes_that_were_typed_including_interior_spaces() {
    // The separator between the name and the body is consumed; INTERIOR spacing is not.
    let log = run("write note  two  spaces\rcat note\r");
    assert!(log.contains("wrote 11 bytes to note"), "{log}");
    assert!(log.contains("two  spaces"));
}

#[test]
fn a_second_write_replaces_rather_than_duplicating_the_name() {
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    drive("write k first\r", &mut fs, &mut dev);
    drive("write k second\r", &mut fs, &mut dev);
    let listing = drive("ls\r", &mut fs, &mut dev);
    assert_eq!(listing.matches(" k").count(), 1, "duplicated: {listing}");
    assert_eq!(fs.read(&dev, "k").unwrap(), b"second");
}

#[test]
fn a_console_write_is_durable_across_a_remount_of_the_same_device() {
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    {
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        drive("write persisted still here\r", &mut fs, &mut dev);
    }

    // A fresh mount is the closest a host test gets to a reboot: only committed state survives it.
    let fresh = Filesystem::mount(&mut dev).unwrap();
    assert_eq!(fresh.read(&dev, "persisted").unwrap(), b"still here");
}

#[test]
fn removing_an_object_erases_it_and_a_later_read_is_refused() {
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    drive("write gone secret\r", &mut fs, &mut dev);
    let start = fs.stat(&dev, "gone").unwrap().start;
    drive("rm gone\r", &mut fs, &mut dev);

    let log = drive("cat gone\r", &mut fs, &mut dev);
    assert!(log.contains("no such object"));

    // Erase on delete (ADR-033's storage twin) reaches the block the console released.
    let mut block = [0xffu8; kernel_core::storage::BLOCK_SIZE];
    kernel_core::storage::BlockDevice::read_block(&dev, start, &mut block).unwrap();
    assert!(
        block.iter().all(|&b| b == 0),
        "released block still holds data"
    );
}

#[test]
fn an_invalid_name_is_refused_with_the_reason_and_writes_nothing() {
    for name in ["bad/name", &"n".repeat(64)] {
        let mut dev = device();
        Filesystem::format(&mut dev).unwrap();
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        let log = drive(&format!("write {name} x\r"), &mut fs, &mut dev);
        assert!(log.contains("bad name"), "{name} printed: {log}");
        assert!(
            fs.list(&dev).unwrap().is_empty(),
            "{name} created something"
        );
    }
}

#[test]
fn an_object_too_large_for_one_transaction_is_refused_not_truncated() {
    // The console cannot type this much, but the dispatcher is the thing under test, not the
    // keyboard: an oversized body must surface the fs's refusal rather than a partial write.
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let body = "z".repeat(MAX_FILE_BYTES + 1);
    let mut log = String::new();
    let host = TestHost;
    shell::execute(
        &format!("write big {body}"),
        &host,
        &mut fs,
        &mut dev,
        &[],
        &mut kernel_core::browser::Navigator::new(),
        &mut |s| log.push_str(s),
    );
    assert!(
        log.contains("too large") || log.contains("no space"),
        "{log}"
    );
    assert!(
        fs.stat(&dev, "big").is_err(),
        "a refused write created the name"
    );
}

#[test]
fn cat_of_non_text_contents_reports_a_byte_count_instead_of_spraying_the_terminal() {
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, "binary", &[0xff, 0xfe, 0x00, 0x01])
        .unwrap();
    let log = drive("cat binary\r", &mut fs, &mut dev);
    assert!(log.contains("<4 bytes, not text>"), "{log}");
}

#[test]
fn halt_is_the_only_command_that_ends_the_session() {
    let host = TestHost;
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    for (name, _) in COMMANDS {
        let verb = name.split_whitespace().next().unwrap();
        let outcome = shell::execute(
            verb,
            &host,
            &mut fs,
            &mut dev,
            &[],
            &mut kernel_core::browser::Navigator::new(),
            &mut |_| {},
        );
        let expected = if verb == "halt" {
            Outcome::Halt
        } else {
            Outcome::Continue
        };
        assert_eq!(outcome, expected, "{verb}");
    }
}

// ---------------------------------------------------------------------------------------------
// The live suite the targets run must also pass on the host, so a per-target failure means the
// TARGET differs — not that the suite was never true anywhere.
// ---------------------------------------------------------------------------------------------

// An idle turn is the only moment a live machine has to notice something that happened OUTSIDE
// the keyboard — a click in the desktop's file panel (ADR-137). The hook runs there, and when it
// printed, the typist gets their prompt back rather than a line of output with no prompt under it.
#[test]
fn the_serviced_loop_offers_idle_turns_and_reprompts_after_the_hook_printed() {
    let host = TestHost;
    let mut dev = device();
    Filesystem::format(&mut dev).expect("format");
    let mut fs = Filesystem::mount(&mut dev).expect("mount");

    // Nothing typed on the first two turns, then `halt`.
    let mut turns = 0u32;
    let mut typed = b"halt\r".iter().copied();
    let mut getc = move || {
        turns += 1;
        if turns <= 2 {
            return None;
        }
        typed.next()
    };

    let mut log = String::new();
    let mut idles = 0u32;
    shell::run_loop_serviced(
        &host,
        &mut fs,
        &mut dev,
        &mut getc,
        &mut |s| log.push_str(s),
        &mut |phase, _, _, out| {
            if phase != shell::ServicePhase::Idle {
                return false;
            }
            idles += 1;
            // Print on the FIRST idle turn only, so the test can tell a re-prompt caused by the
            // hook from the prompts the session issues on its own.
            if idles == 1 {
                out("files: opened\r\n");
                return true;
            }
            false
        },
        &mut shell::BrowserHooks {
            take_navigation: &mut || None,
            show_page: &mut |_| {},
            take_paste: &mut |_| 0,
        },
    );

    assert_eq!(idles, 2, "every idle turn must offer the hook a chance");
    let opened = log
        .find("files: opened")
        .expect("the hook's output reached the console");
    assert!(
        log[opened..].contains(shell::PROMPT),
        "a hook that printed must get the prompt re-issued under it"
    );
    assert!(log.contains("halting."), "the session still halts normally");
}

#[test]
fn the_live_console_suite_passes_on_the_host_too() {
    let host = TestHost;
    let mut dev = device();
    let mut names = Vec::new();
    let n = shell::console_suite(&host, &mut dev, &mut |_, passed, name| {
        assert!(passed, "live invariant failed on the host: {name}");
        names.push(name.to_string());
    })
    .expect("the live console suite holds on the host");
    assert_eq!(n as usize, names.len());
    assert!(n >= 15, "the suite lost invariants: {n}");
}

/// ADR-178: `trust NAME PIN` asks the nameserver - but never for a blocked host, and a refusal
/// pins nothing. The host counts every question it is asked.
#[test]
fn trust_by_name_asks_the_nameserver_but_never_for_a_blocked_host() {
    use core::cell::Cell;
    struct Dns {
        asked: Cell<usize>,
        server: Cell<([u8; 4], u16)>,
    }
    impl ShellHost for Dns {
        fn arch(&self) -> &str {
            "dns-host"
        }
        fn uptime_ns(&self) -> u64 {
            1
        }
        fn free_frames(&self) -> usize {
            1
        }
        fn total_frames(&self) -> usize {
            1
        }
        fn privilege(&self) -> u64 {
            1
        }
        fn authorize(&self, _action: ShellAction) -> bool {
            true
        }
        fn dns_resolve(
            &self,
            server: [u8; 4],
            port: u16,
            name: &[u8],
        ) -> Result<kernel_core::dns::Resolved, &'static str> {
            self.asked.set(self.asked.get() + 1);
            self.server.set((server, port));
            if name == b"nowhere.test" {
                return Err("the server says that name does not exist");
            }
            Ok(kernel_core::dns::Resolved {
                addrs: [[10, 0, 2, 9], [0; 4], [0; 4], [0; 4]],
                count: 1,
                dropped: 0,
                ttl: 60,
                cnames: 0,
            })
        }
    }
    let host = Dns {
        asked: Cell::new(0),
        server: Cell::new(([0; 4], 0)),
    };
    let pin = "ab".repeat(32);
    let script = format!(
        "block evil.test\rtrust evil.test {pin}\rtrust nowhere.test {pin}\rnameserver 10.0.2.2 5353\rtrust good.test {pin}\rnameserver\rgo https://good.test/\rtrust plain.test 10.0.2.4 {pin}\r"
    );
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let mut session = Session::new();
    let mut log = String::new();
    for b in script.bytes() {
        session.feed(b, &host, &mut fs, &mut dev, &mut |s| log.push_str(s));
    }
    assert!(
        log.contains("trust: evil.test is blocked; its address was not asked for"),
        "{log}"
    );
    assert!(
        log.contains("trust: nowhere.test was not resolved"),
        "{log}"
    );
    assert!(log.contains("trust: good.test at 10.0.2.9"), "{log}");
    assert!(log.contains("nameserver: 10.0.2.2:5353"), "{log}");
    assert!(log.contains("trust: plain.test at 10.0.2.4"), "{log}");
    // evil.test was never asked; nowhere.test and good.test were; plain.test named its own address.
    assert_eq!(host.asked.get(), 2);
    assert_eq!(host.server.get(), ([10, 0, 2, 2], 5353));
    assert!(
        !log.contains("nowhere.test at"),
        "a failed lookup pinned nothing: {log}"
    );
}

/// ADR-313: a typed name is looked up before the program starts, once, and only for `run` by an
/// operator who may write; a name that does not resolve starts nothing.
#[test]
fn a_typed_name_is_resolved_before_the_program_starts() {
    struct Host {
        asked: std::cell::RefCell<Vec<String>>,
        writes: bool,
    }
    impl ShellHost for Host {
        fn arch(&self) -> &str {
            "name-host"
        }
        fn uptime_ns(&self) -> u64 {
            1
        }
        fn free_frames(&self) -> usize {
            1
        }
        fn total_frames(&self) -> usize {
            1
        }
        fn privilege(&self) -> u64 {
            1
        }
        fn authorize(&self, action: ShellAction) -> bool {
            self.writes || action != ShellAction::Write
        }
        fn dns_resolve(
            &self,
            _server: [u8; 4],
            _port: u16,
            name: &[u8],
        ) -> Result<kernel_core::dns::Resolved, &'static str> {
            self.asked
                .borrow_mut()
                .push(String::from_utf8_lossy(name).into_owned());
            if name == b"nowhere.test" {
                return Err("the server says that name does not exist");
            }
            Ok(kernel_core::dns::Resolved {
                addrs: [[10, 0, 2, 9], [0; 4], [0; 4], [0; 4]],
                count: 1,
                dropped: 0,
                ttl: 60,
                cnames: 0,
            })
        }
    }
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, "p", b"not a program").unwrap();
    let mut say = |line: &str, writes: bool| {
        let host = Host {
            asked: Default::default(),
            writes,
        };
        let mut log = String::new();
        shell::execute(
            line,
            &host,
            &mut fs,
            &mut dev,
            &[],
            &mut kernel_core::browser::Navigator::new(),
            &mut |s| log.push_str(s),
        );
        (host.asked.into_inner(), log)
    };
    let started = "cannot start a program";
    let (asked, log) = say("run p hi good.test:80 other.test:81", true);
    assert_eq!(asked, ["good.test"]);
    assert!(log.contains("run: good.test is 10.0.2.9"), "{log}");
    assert!(log.contains(started), "{log}");
    let (asked, log) = say("run p nowhere.test:80", true);
    assert_eq!(asked, ["nowhere.test"]);
    assert!(
        log.contains("run refused: nowhere.test: the server says"),
        "{log}"
    );
    assert!(!log.contains(started), "{log}");
    // A line that fits with the name is refused when the longer address no longer does.
    let long = format!("run p a.b:1 {}", "x".repeat(250));
    let (_, log) = say(&long, true);
    assert!(log.contains("run refused: with a.b's address"), "{log}");
    assert!(!log.contains(started), "{log}");
    // Nothing is asked: an address or a port first, a mistyped address, a word with no dot or no
    // port, a `start`.
    for line in [
        "run p 10.0.2.2:80 good.test:80",
        "run p :80 good.test:80",
        "run p 10.0.2.999:80",
        "run p notes:1 good.test good.test:0",
        "start p good.test:80",
    ] {
        assert_eq!(say(line, true).0, Vec::<String>::new(), "{line}");
    }
    assert!(say("run p good.test:80", false).0.is_empty());
}

/// ADR-180: a line that ends in a lone ESC (or an unfinished `ESC [`) still ends at its Enter, and
/// the next line runs. The live console fuzz found the first case eating the CR.
#[test]
fn an_unfinished_escape_never_eats_the_enter() {
    for tail in [&b"\x1b"[..], b"\x1b[", b"\x1b[1;", b"\x1bO", b"\x1b\x1b"] {
        let mut ed = LineEditor::new();
        for b in b"ec" {
            ed.feed(*b, &mut |_| {});
        }
        for b in tail {
            ed.feed(*b, &mut |_| {});
        }
        assert!(
            matches!(ed.feed(b'\r', &mut |_| {}), Edit::Line(_)),
            "the Enter after {tail:?} was eaten"
        );
        for b in b"ho" {
            ed.feed(*b, &mut |_| {});
        }
        match ed.feed(b'\r', &mut |_| {}) {
            Edit::Line(l) => assert_eq!(l, "ho", "after {tail:?}"),
            other => panic!("the next line did not arrive after {tail:?}: {other:?}"),
        }
    }
}

struct TasksHost(Option<kernel_core::shell::TaskRun>);

impl ShellHost for TasksHost {
    fn arch(&self) -> &str {
        "test-host"
    }
    fn uptime_ns(&self) -> u64 {
        0
    }
    fn free_frames(&self) -> usize {
        1
    }
    fn total_frames(&self) -> usize {
        1
    }
    fn privilege(&self) -> u64 {
        1
    }
    fn authorize(&self, _: ShellAction) -> bool {
        true
    }
    fn run_tasks(&self) -> Option<kernel_core::shell::TaskRun> {
        self.0
    }
}

fn run_on<H: ShellHost>(host: &H, input: &str) -> String {
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let mut session = Session::new();
    let mut log = String::new();
    for b in input.bytes() {
        session.feed(b, host, &mut fs, &mut dev, &mut |s| log.push_str(s));
    }
    log
}

/// `tasks` (ADR-199) names a machine that cannot start one, reports a clean run, and names each
/// way a run can fail rather than printing success for it.
#[test]
fn tasks_reports_what_the_run_did_and_names_every_failure() {
    let none = run_on(&TasksHost(None), "tasks\r");
    assert!(none.contains("tasks: this machine cannot start a user-mode task from the console"));

    let good = kernel_core::shell::TaskRun {
        tasks: 2,
        all_exited: true,
        own_magic: true,
        advised: true,
    };
    let log = run_on(&TasksHost(Some(good)), "tasks\r");
    assert!(
        log.contains("tasks: 2 user-mode task(s) admitted: advisor said"),
        "{log}"
    );
    assert!(
        log.contains("every task ran in its own address space and exited"),
        "{log}"
    );

    for (run, want) in [
        (
            kernel_core::shell::TaskRun {
                advised: false,
                ..good
            },
            "FAILED: a task was admitted without advice",
        ),
        (
            kernel_core::shell::TaskRun {
                own_magic: false,
                ..good
            },
            "FAILED: a slice ran outside its own address space",
        ),
        (
            kernel_core::shell::TaskRun {
                all_exited: false,
                ..good
            },
            "FAILED: a task did not run to its exit",
        ),
    ] {
        let log = run_on(&TasksHost(Some(run)), "tasks\r");
        assert!(log.contains(want), "{want}: {log}");
    }
}

/// A console without `system.schedule` starts nothing (ADR-199).
#[test]
fn tasks_needs_the_schedule_capability() {
    struct NoSchedule;
    impl ShellHost for NoSchedule {
        fn arch(&self) -> &str {
            "test-host"
        }
        fn uptime_ns(&self) -> u64 {
            0
        }
        fn free_frames(&self) -> usize {
            1
        }
        fn total_frames(&self) -> usize {
            1
        }
        fn privilege(&self) -> u64 {
            1
        }
        fn authorize(&self, action: ShellAction) -> bool {
            action != ShellAction::Schedule
        }
        fn run_tasks(&self) -> Option<kernel_core::shell::TaskRun> {
            panic!("tasks ran without system.schedule")
        }
    }
    let log = run_on(&NoSchedule, "tasks\r");
    assert!(log.contains("system.schedule"), "{log}");
    assert!(!log.contains("admitted"), "{log}");
}

const PROGRAM_TARGET: kernel_core::elf::Target = kernel_core::elf::Target {
    machine: kernel_core::elf::Machine::Aarch64,
    code_va: 0x5000_0000,
    code_pages: 16,
    data_pages: 16,
    data_va: 0x5000_2000,
};

/// A host that places programs for aarch64 and "runs" them by recording what it was given.
struct ProgramHost(
    std::cell::Cell<Option<(u64, u64, usize)>>,
    std::cell::RefCell<Vec<Vec<u8>>>,
);

impl ShellHost for ProgramHost {
    fn arch(&self) -> &str {
        "test-host"
    }
    fn uptime_ns(&self) -> u64 {
        0
    }
    fn free_frames(&self) -> usize {
        1
    }
    fn total_frames(&self) -> usize {
        1
    }
    fn privilege(&self) -> u64 {
        1
    }
    fn authorize(&self, _: ShellAction) -> bool {
        true
    }
    fn program_target(&self) -> Option<kernel_core::elf::Target> {
        Some(PROGRAM_TARGET)
    }
    fn run_programs(
        &self,
        programs: &[(&kernel_core::elf::Placement, &[u8])],
        services: &mut dyn kernel_core::progout::ProgramServices,
    ) -> Option<Vec<kernel_core::shell::ProgramRun>> {
        let mut runs = Vec::new();
        for (p, args) in programs {
            self.0.set(Some((p.vaddr, p.entry, p.code.len())));
            // The run can read the console's namespace (ADR-207): the object `note` is there.
            let mut buf = [0u8; 16];
            assert_eq!(services.read_object("note", &mut buf), Ok(10));
            assert_eq!(&buf[..10], b"just words");
            self.1.borrow_mut().push(args.to_vec());
            runs.push(kernel_core::shell::ProgramRun {
                slices: 1,
                preempted: 0,
                exited: true,
                status: kernel_core::elf::HELLO_STATUS,
                terminated: None,
                output: b"hi\x1b[2J\n".to_vec(),
                dropped: 3,
                ended_at: 0,
            });
        }
        Some(runs)
    }
}

fn run_with_objects(host: &ProgramHost, objects: &[(&str, Vec<u8>)], input: &str) -> String {
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    for (name, bytes) in objects {
        fs.create(&mut dev, name, bytes).unwrap();
    }
    let mut session = Session::new();
    let mut log = String::new();
    for b in input.bytes() {
        session.feed(b, host, &mut fs, &mut dev, &mut |s| log.push_str(s));
    }
    log
}

/// `run NAME` (ADR-201) hands the target exactly the judged placement, reports the exit status,
/// and refuses by name an object that is not a program for this CPU, before anything runs.
#[test]
fn run_places_a_judged_program_and_refuses_everything_else_by_name() {
    use kernel_core::elf::{build, hello_code, Machine, Target};
    let hello = build(PROGRAM_TARGET, hello_code(Machine::Aarch64));
    let riscv = build(
        Target {
            machine: Machine::Riscv64,
            code_va: 0x5000_0000,
            code_pages: 16,
            data_pages: 16,
            data_va: 0x5000_2000,
        },
        hello_code(Machine::Riscv64),
    );
    let host = ProgramHost(std::cell::Cell::new(None), Default::default());
    let log = run_with_objects(
        &host,
        &[
            ("hello", hello.clone()),
            ("other", riscv),
            ("note", b"just words".to_vec()),
        ],
        "run hello\rrun other\rrun note\rrun nosuch\rrun hello to the  world\r",
    );
    // Arguments are handed over as typed after the name (ADR-206), and none when there are none.
    assert_eq!(host.1.borrow().first().map(Vec::as_slice), Some(&b""[..]));
    assert_eq!(
        host.1.borrow().last().map(Vec::as_slice),
        Some(&b"to the  world"[..])
    );
    assert_eq!(
        host.0.get(),
        Some((0x5000_0000, 0x5000_0000 + 120, hello.len()))
    );
    assert!(log.contains("run: hello admitted: advisor said"), "{log}");
    assert!(
        log.contains("run: hello exited with status 55 after 1 slice(s)"),
        "{log}"
    );
    // What the program wrote is shown, with its escape byte rendered as a dot, never executed.
    assert!(log.contains("run: hello said:\r\nhi.[2J\r\n"), "{log:?}");
    assert!(!log.contains('\x1b'), "{log:?}");
    assert!(
        log.contains("run: hello wrote 3 more byte(s) than the console keeps (not shown)"),
        "{log}"
    );
    assert!(
        log.contains("run refused: other is built for another CPU (e_machine 243)"),
        "{log}"
    );
    assert!(log.contains("run refused: note: not an ELF image"), "{log}");
    assert!(!log.contains("run: nosuch admitted"), "{log}");
}

/// `together` (ADR-212) judges every object before anything runs, refuses the whole set by name
/// when one cannot be placed, and otherwise hands the target every placement in one call and
/// reports each program as `run` would.
#[test]
fn together_runs_a_set_or_refuses_it_whole() {
    use kernel_core::elf::{build, hello_code, Machine};
    let hello = build(PROGRAM_TARGET, hello_code(Machine::Aarch64));
    let host = ProgramHost(std::cell::Cell::new(None), Default::default());
    let log = run_with_objects(
        &host,
        &[
            ("hello", hello.clone()),
            ("again", hello),
            ("note", b"just words".to_vec()),
        ],
        "together hello\rtogether hello note\rtogether hello again nosuch\rtogether a b c d e\rtogether hello again\r",
    );
    assert_eq!(
        log.matches("usage: together NAME1 NAME2 [NAME3] [NAME4] (2 to 4 programs)")
            .count(),
        2,
        "{log}"
    );
    assert!(
        log.contains("together refused: note: not an ELF image"),
        "{log}"
    );
    // Only the last line ran anything: two programs, no arguments, one report each.
    assert_eq!(host.1.borrow().len(), 2, "{log}");
    assert!(host.1.borrow().iter().all(Vec::is_empty));
    assert!(
        log.contains("together: 2 programs admitted: advisor said"),
        "{log}"
    );
    assert!(log.contains("run: hello exited with status 55"), "{log}");
    assert!(log.contains("run: again exited with status 55"), "{log}");
    assert!(
        log.contains("together: finished in order: hello again"),
        "{log}"
    );
}

/// A host whose background programs each end after a set number of turns (ADR-213).
struct JobHost(std::cell::RefCell<kernel_core::jobs::Jobs<u32>>);

impl ShellHost for JobHost {
    fn arch(&self) -> &str {
        "test-host"
    }
    fn uptime_ns(&self) -> u64 {
        0
    }
    fn free_frames(&self) -> usize {
        1
    }
    fn total_frames(&self) -> usize {
        1
    }
    fn privilege(&self) -> u64 {
        1
    }
    fn authorize(&self, _: ShellAction) -> bool {
        true
    }
    fn program_target(&self) -> Option<kernel_core::elf::Target> {
        Some(PROGRAM_TARGET)
    }
    fn start_program(
        &self,
        name: &str,
        _p: &kernel_core::elf::Placement,
        args: &[u8],
    ) -> Result<u32, &'static str> {
        // The arguments say how many turns the job lasts.
        let turns = core::str::from_utf8(args)
            .ok()
            .and_then(|a| a.split_whitespace().next()?.parse().ok());
        self.0
            .borrow_mut()
            .add(
                name,
                turns.unwrap_or(u32::MAX),
                kernel_core::jobs::Admission::NONE,
            )
            .map_err(|_| "every background place is taken")
    }
    fn hand_job_writes(&self, id: u32, writes: kernel_core::progout::JobWrites) {
        self.0.borrow_mut().hand_writes(id, writes);
    }
    fn jobs_live(&self) -> bool {
        !self.0.borrow().is_empty()
    }
    fn tick_jobs(
        &self,
        services: &mut dyn kernel_core::progout::ProgramServices,
        ended: &mut dyn FnMut(u32, &kernel_core::jobs::JobName, &kernel_core::shell::ProgramRun),
    ) {
        let mut jobs = self.0.borrow_mut();
        let Some(job) = jobs.next_turn(0) else { return };
        job.slot -= 1;
        if job.slot == 0 {
            // As a program's last act: replace `note`, if it was handed that (ADR-300).
            use kernel_core::progout::{JobTurn, ProgramServices};
            let writes = job.writes.as_mut();
            JobTurn { services, writes }.write_object("note", b"by the job");
            let id = job.id;
            let job = jobs.take(id).unwrap();
            let run = kernel_core::shell::ProgramRun {
                slices: 2,
                exited: true,
                status: 55,
                output: b"done\n".to_vec(),
                ..Default::default()
            };
            ended(id, &job.name, &run);
        }
    }
    fn jobs(&self, each: &mut dyn FnMut(&kernel_core::jobs::JobFacts)) {
        for j in self.0.borrow().iter() {
            each(&kernel_core::jobs::JobFacts {
                id: j.id,
                name: j.name,
                slices: 7,
                weight: j.weight,
            });
        }
    }
    fn kill_job(
        &self,
        id: u32,
    ) -> Option<(kernel_core::jobs::JobName, kernel_core::shell::ProgramRun)> {
        let job = self.0.borrow_mut().take(id)?;
        Some((
            job.name,
            kernel_core::shell::ProgramRun {
                slices: 9,
                ..Default::default()
            },
        ))
    }
    fn set_job_weight(&self, id: u32, weight: u32) -> Result<u32, Option<u32>> {
        self.0.borrow_mut().set_weight(id, weight)
    }
}

/// `start` leaves a program running and gives the console back; `jobs` lists it; the idle loop
/// gives it turns and reports it when it ends; `kill` ends one at once (ADR-213).
#[test]
fn a_started_program_runs_in_the_background_and_is_reported_when_it_ends() {
    use kernel_core::elf::{build, hello_code, Machine};
    let host = JobHost(Default::default());
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(
        &mut dev,
        "hello",
        &build(PROGRAM_TARGET, hello_code(Machine::Aarch64)),
    )
    .unwrap();
    fs.create(&mut dev, "note", b"words").unwrap();
    // Two jobs: `hello 2` ends after two turns, `hello` never does until it is killed. Idle turns
    // (None) come after `jobs`, then `kill`, `jobs` and `halt`.
    let script: Vec<Option<u8>> = b"start hello 2\rstart hello\rstart note\rjobs\rweight 2 8\rweight hello\rweight 2 0\rweight 9 3\rweight 2 x\rweight\r"
        .iter()
        .map(|&b| Some(b))
        .chain([None; 5])
        .chain(
            b"kill hello\rkill 2\rkill x\rkill\rjobs\rhalt\r"
                .iter()
                .map(|&b| Some(b)),
        )
        .collect();
    let mut feed = script.into_iter();
    let mut getc = move || feed.next().flatten();
    let mut log = String::new();
    shell::run_loop_serviced(
        &host,
        &mut fs,
        &mut dev,
        &mut getc,
        &mut |s| log.push_str(s),
        &mut |_, _, _, _| false,
        &mut shell::BrowserHooks {
            take_navigation: &mut || None,
            show_page: &mut |_| {},
            take_paste: &mut |_| 0,
        },
    );
    assert!(
        log.contains("start: hello is job 1, running in the background: advisor said"),
        "{log}"
    );
    assert!(
        log.contains("start: hello is job 2, running in the background"),
        "{log}"
    );
    assert!(
        log.contains("start refused: note: not an ELF image"),
        "{log}"
    );
    assert!(
        log.contains("  job 1  hello  7 slice(s) so far, weight 4"),
        "{log}"
    );
    assert!(
        log.contains("  job 2  hello  7 slice(s) so far, weight 4"),
        "{log}"
    );
    // ADR-239: a weight is set by id, read by name, and refused out of range or for no job.
    assert!(log.contains("weight: job 2 now 8 (was 4)"), "{log}");
    assert!(log.contains("weight: job 1 has weight 4"), "{log}");
    assert!(
        log.contains("weight refused: 0 is outside 1..=16; job 2 keeps 8"),
        "{log}"
    );
    assert!(log.contains("weight: there is no job 9"), "{log}");
    assert!(log.contains("weight refused: x is not a number"), "{log}");
    assert!(log.contains("usage: weight ID|NAME [N]"), "{log}");
    // Job 1 ended on an idle turn, in run's words, and only once.
    assert_eq!(log.matches("job 1 (hello) ended:").count(), 1, "{log}");
    assert!(log.contains("run: hello said:\r\ndone"), "{log:?}");
    assert!(
        log.contains("run: hello exited with status 55 after 2 slice(s)"),
        "{log}"
    );
    assert!(
        log.contains("kill: job 2 (hello) ended by the operator after 9 slice(s)"),
        "{log}"
    );
    assert!(log.contains("kill: there is no job 2"), "{log}");
    assert!(log.contains("kill: no job is running as x"), "{log}");
    assert!(log.contains("usage: kill ID|NAME"), "{log}");
    assert!(
        log.contains("jobs: no program is running in the background"),
        "{log}"
    );
}

/// A host whose desktop refresh can be set (ADR-219).
struct RefreshHost;

impl ShellHost for RefreshHost {
    fn arch(&self) -> &str {
        "test-host"
    }
    fn uptime_ns(&self) -> u64 {
        0
    }
    fn free_frames(&self) -> usize {
        1
    }
    fn total_frames(&self) -> usize {
        1
    }
    fn privilege(&self) -> u64 {
        1
    }
    fn authorize(&self, _: ShellAction) -> bool {
        true
    }
    fn set_refresh(&self, hz: u32) -> Result<u32, &'static str> {
        Ok(kernel_core::settings::set_pump_hz(hz))
    }
}

/// `refresh HZ` takes effect, is refused out of range, and is kept in the `settings` object; the
/// next console start puts it back before the first prompt (ADR-219).
#[test]
fn a_refresh_rate_is_set_kept_and_put_back_at_the_next_start() {
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let session = |fs: &mut Filesystem, dev: &mut MemBlockDevice, input: &[u8]| {
        let mut feed = input.iter().copied();
        let mut log = String::new();
        shell::run_loop_serviced(
            &RefreshHost,
            fs,
            dev,
            &mut || feed.next(),
            &mut |s| log.push_str(s),
            &mut |_, _, _, _| false,
            &mut shell::BrowserHooks {
                take_navigation: &mut || None,
                show_page: &mut |_| {},
                take_paste: &mut |_| 0,
            },
        );
        log
    };
    let log = session(
        &mut fs,
        &mut dev,
        b"refresh 120\rrefresh 5\rrefresh\rhalt\r",
    );
    assert!(
        log.contains("refresh: the desktop now redraws at 120 Hz"),
        "{log}"
    );
    assert!(log.contains("usage: refresh [HZ] (30 to 1000)"), "{log}");
    assert!(
        log.contains("refresh: the desktop redraws at 120 Hz"),
        "{log}"
    );
    assert_eq!(fs.read(&dev, "settings").unwrap(), b"refresh=120\n");
    kernel_core::settings::set_pump_hz(1000);
    let log = session(&mut fs, &mut dev, b"refresh\rhalt\r");
    let applied = log.find("settings: refresh 120 Hz").expect(&log);
    assert!(applied < log.find("aletheia>").unwrap(), "{log}");
    assert!(
        log.contains("refresh: the desktop redraws at 120 Hz"),
        "{log}"
    );
    kernel_core::settings::set_pump_hz(1000);
}

/// `autostart add` keeps a program in the settings object, and the next console start leaves it
/// running as a background job before the first prompt; `autostart remove` takes it off (ADR-221).
#[test]
fn an_autostart_program_is_started_in_the_background_at_the_next_start() {
    use kernel_core::elf::{build, hello_code, Machine};
    let host = JobHost(Default::default());
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(
        &mut dev,
        "hello",
        &build(PROGRAM_TARGET, hello_code(Machine::Aarch64)),
    )
    .unwrap();
    let session = |fs: &mut Filesystem, dev: &mut MemBlockDevice, input: &[u8]| {
        let mut feed = input.iter().copied();
        let mut log = String::new();
        shell::run_loop_serviced(
            &host,
            fs,
            dev,
            &mut || feed.next(),
            &mut |s| log.push_str(s),
            &mut |_, _, _, _| false,
            &mut shell::BrowserHooks {
                take_navigation: &mut || None,
                show_page: &mut |_| {},
                take_paste: &mut |_| 0,
            },
        );
        log
    };
    let log = session(
        &mut fs,
        &mut dev,
        b"autostart add hello\rautostart add nosuch\rautostart add hello\rautostart\rhalt\r",
    );
    assert!(
        log.contains("autostart: hello starts at boot from now on"),
        "{log}"
    );
    assert!(
        log.contains("autostart refused: there is no object named nosuch"),
        "{log}"
    );
    assert!(
        log.contains("autostart refused: hello is already listed"),
        "{log}"
    );
    assert!(log.contains("  autostart hello"), "{log}");
    assert!(
        host.0.borrow().is_empty(),
        "nothing runs until the next start"
    );
    let log = session(
        &mut fs,
        &mut dev,
        b"jobs\rautostart remove hello\rautostart\rhalt\r",
    );
    let started = log.find("settings: start: hello is job").expect(&log);
    assert!(started < log.find("aletheia>").unwrap(), "{log}");
    assert!(log.contains("  job 1  hello"), "{log}");
    assert!(
        log.contains("autostart: hello no longer starts at boot"),
        "{log}"
    );
    assert!(
        log.contains("autostart: nothing is started at boot"),
        "{log}"
    );
}

/// A host with an entropy device, so accounts can be made (ADR-244).
struct AccountHost {
    clock_secs: std::cell::Cell<u64>,
}

impl ShellHost for AccountHost {
    fn arch(&self) -> &str {
        "test-host"
    }
    fn uptime_ns(&self) -> u64 {
        self.clock_secs.get() * 1_000_000_000
    }
    fn free_frames(&self) -> usize {
        1
    }
    fn total_frames(&self) -> usize {
        1
    }
    fn privilege(&self) -> u64 {
        1
    }
    fn authorize(&self, _: ShellAction) -> bool {
        true
    }
    fn random(&self, out: &mut [u8]) -> Result<(), &'static str> {
        for (i, b) in out.iter_mut().enumerate() {
            *b = 0x5A ^ i as u8;
        }
        Ok(())
    }
}

fn feed_as(
    host: &AccountHost,
    session: &mut Session,
    input: &str,
    fs: &mut Filesystem,
    dev: &mut impl kernel_core::storage::BlockDevice,
) -> String {
    let mut log = String::new();
    for b in input.bytes() {
        session.feed(b, host, fs, dev, &mut |s| log.push_str(s));
    }
    log
}

/// ADR-244: a machine with no account runs open; the first `passwd` makes every later session
/// start locked; a password is never echoed nor remembered; a wrong one is refused and failures
/// back off; the record is readable by no command.
#[test]
fn accounts_lock_the_console_and_never_show_a_password() {
    let host = AccountHost {
        clock_secs: std::cell::Cell::new(100),
    };
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();

    // Open machine: commands run; `whoami` says nobody; the account is created.
    let mut s1 = Session::new();
    let log = feed_as(
        &host,
        &mut s1,
        "whoami\rpasswd ada\rhunter2 is long\rhunter2 is long\rhistory\r",
        &mut fs,
        &mut dev,
    );
    assert!(
        log.contains("nobody: this machine has no accounts"),
        "{log}"
    );
    assert!(log.contains("passwd: ada set"), "{log}");
    assert!(
        !log.contains("hunter2"),
        "a password was echoed or remembered: {log}"
    );

    // A mismatch changes nothing.
    let log = feed_as(&host, &mut s1, "passwd bob\rone\rtwo\r", &mut fs, &mut dev);
    assert!(
        log.contains("the two passwords differ; nothing changed"),
        "{log}"
    );

    // A new session on the same machine starts locked and answers only `login`.
    let mut s2 = Session::new();
    let log = feed_as(&host, &mut s2, "ls\rcat .users\r", &mut fs, &mut dev);
    assert!(log.contains("this console is locked"), "{log}");
    assert!(!log.contains(".users") || !log.contains(":20000:"), "{log}");
    assert_eq!(log.matches("this console is locked").count(), 3, "{log}");

    // Wrong passwords: refused, and after three the next attempt must wait.
    let log = feed_as(
        &host,
        &mut s2,
        "login ada\rnope\rlogin ada\rnope\rlogin ada\rnope\rlogin ada\rnope\rlogin ada\r",
        &mut fs,
        &mut dev,
    );
    assert_eq!(
        log.matches("login refused: that name and password do not match")
            .count(),
        4,
        "{log}"
    );
    assert!(log.contains("too many failures; try again in 2 s"), "{log}");
    assert!(!log.contains("nope"), "{log}");

    // An unknown name is refused the same way.
    host.clock_secs.set(200);
    let log = feed_as(
        &host,
        &mut s2,
        "login eve\rhunter2 is long\r",
        &mut fs,
        &mut dev,
    );
    assert!(
        log.contains("login refused: that name and password do not match"),
        "{log}"
    );

    // The right password opens it; the record is still refused to every command; logout locks.
    host.clock_secs.set(400);
    let log = feed_as(
        &host,
        &mut s2,
        "login ada\rhunter2 is long\rwhoami\rcat .users\rcp .users x\rls > .users\rlogout\rls\r",
        &mut fs,
        &mut dev,
    );
    assert!(log.contains("welcome, ada"), "{log}");
    assert!(log.contains("\r\nada (admin)\r\n"), "{log}");
    assert_eq!(
        log.matches("refused: .users holds this machine's console accounts")
            .count(),
        3,
        "{log}"
    );
    // The logout tells the terminal to forget before it says so (ADR-322).
    assert!(
        log.contains("\x1b[3Jlogged out; this console is locked"),
        "{log:?}"
    );
    assert!(
        log.ends_with("this console is locked: `login NAME`\r\naletheia> "),
        "{log:?}"
    );
    assert!(!log.contains("hunter2"), "{log}");
    assert!(!s2.history().iter().any(|l| l.contains("hunter2")));
}

/// ADR-246: a locked console serves the desktop nothing. The file panel's click and the browser's
/// request reach the hook only as `Locked` (consumed, nothing printed), and once someone logs in
/// the panel never lists or opens `.users`.
#[test]
fn a_locked_console_serves_the_desktop_nothing() {
    use kernel_core::filepanel::{service_panel, NAME_CAP};
    let host = AccountHost {
        clock_secs: std::cell::Cell::new(10),
    };
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let mut s1 = Session::new();
    feed_as(
        &host,
        &mut s1,
        "write secret classified\rpasswd ada\rpw\rpw\r",
        &mut fs,
        &mut dev,
    );

    // A new session: two idle turns (a panel click and a browser request pending), then `ls`.
    let mut turns = 0u32;
    let mut typed = b"ls\rlogin ada\rpw\rhalt\r".iter().copied();
    let mut getc = move || {
        turns += 1;
        if turns <= 2 {
            return None;
        }
        typed.next()
    };
    let mut phases = Vec::new();
    let mut navigations_taken = 0;
    let mut pages_shown = 0;
    let mut log = String::new();
    shell::run_loop_serviced(
        &host,
        &mut fs,
        &mut dev,
        &mut getc,
        &mut |s| log.push_str(s),
        &mut |phase, fs, dev, out| {
            phases.push(phase);
            // The panel's own service with a click on `secret` latched every time.
            service_panel(phase, fs, dev, out, &mut |_, _, _| {}, &mut || {
                let mut n = [0u8; NAME_CAP];
                n[..6].copy_from_slice(b"secret");
                Some(n)
            })
        },
        &mut shell::BrowserHooks {
            take_navigation: &mut || {
                navigations_taken += 1;
                Some(kernel_core::desktop::BrowserRequest::Back)
            },
            show_page: &mut |_| pages_shown += 1,
            take_paste: &mut |_| 0,
        },
    );
    // Everything before the login: nothing printed, every service turn Locked, no page shown.
    let before = &log[..log.find("welcome, ada").expect("logged in")];
    assert!(
        !before.contains("classified"),
        "a locked console printed an object: {log}"
    );
    let unlocked_at = phases
        .iter()
        .skip(1)
        .position(|p| *p != shell::ServicePhase::Locked)
        .map_or(phases.len(), |i| i + 1);
    assert!(unlocked_at >= 4, "{phases:?}");
    assert!(navigations_taken >= 2);
    assert_eq!(pages_shown + 2, navigations_taken.min(pages_shown + 2));

    // Logged in, the panel neither lists nor opens the account record.
    let mut listed: Vec<String> = Vec::new();
    let printed = service_panel(
        shell::ServicePhase::Settled,
        &fs,
        &mut dev,
        &mut |s| log.push_str(s),
        &mut |rows, _, _| {
            listed = rows
                .iter()
                .map(|r| String::from_utf8_lossy(r.name()).into_owned())
                .collect()
        },
        &mut || {
            let mut n = [0u8; NAME_CAP];
            n[..6].copy_from_slice(b".users");
            Some(n)
        },
    );
    assert!(printed);
    assert!(log.contains("files: refused: .users holds this machine's console accounts"));
    assert_eq!(listed, ["secret"]);
}

/// ADR-247: roles. The first account is an admin; an admin creates an operator and a viewer; a
/// viewer can only read; an operator can write but not halt; neither can touch another account.
#[test]
fn roles_limit_what_an_account_may_do() {
    let host = AccountHost {
        clock_secs: std::cell::Cell::new(10),
    };
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let mut admin = Session::new();
    let log = feed_as(
        &host,
        &mut admin,
        "passwd root viewer\rpasswd root\ra\ra\rpasswd op operator\rb\rb\rpasswd eye viewer\rc\rc\rpasswd x superuser\r",
        &mut fs,
        &mut dev,
    );
    assert!(
        log.contains("passwd refused: the first account on a machine is an admin"),
        "{log}"
    );
    assert!(log.contains("passwd: root set (admin)"), "{log}");
    assert!(log.contains("passwd: op set (operator)"), "{log}");
    assert!(log.contains("passwd: eye set (viewer)"), "{log}");
    assert!(
        log.contains("passwd refused: a role is admin, operator or viewer"),
        "{log}"
    );

    let mut viewer = Session::new();
    let log = feed_as(
        &host,
        &mut viewer,
        "login eye\rc\rwhoami\rls\rwrite note hi\rfsck-repair\rfsck-drop 1\rhalt\rpasswd op\rpasswd eye admin\rpasswd eye\rd\rd\r",
        &mut fs,
        &mut dev,
    );
    assert!(log.contains("welcome, eye (viewer)"), "{log}");
    assert!(log.contains("\r\neye (viewer)\r\n"), "{log}");
    // `write`, `fsck-repair` (ADR-294) and `fsck-drop` (ADR-304).
    assert_eq!(
        log.matches("permission denied: console.write (not for the viewer role)")
            .count(),
        3,
        "{log}"
    );
    assert!(
        log.contains("permission denied: system.halt (not for the viewer role)"),
        "{log}"
    );
    assert_eq!(
        log.matches("only an admin sets another account's password or any role")
            .count(),
        2,
        "{log}"
    );
    // Changing one's own password is allowed whatever the role, and keeps the role.
    assert!(log.contains("passwd: eye set (viewer)"), "{log}");
    // The account record is not listed.
    assert!(!log.contains(".users"), "{log}");

    let mut op = Session::new();
    let log = feed_as(
        &host,
        &mut op,
        "login op\rb\rwrite note hi\rcat note\rhalt\rpasswd op\rbb\rbb\r",
        &mut fs,
        &mut dev,
    );
    assert!(log.contains("welcome, op (operator)"), "{log}");
    assert!(log.contains("\r\nhi\r\n"), "{log}");
    assert!(
        log.contains("permission denied: system.halt (not for the operator role)"),
        "{log}"
    );
    assert!(log.contains("passwd: op set (operator)"), "{log}");
}

/// ADR-250: per-object ownership. An operator owns what it creates and may not change another
/// operator's objects; objects nobody owns stay shared; an admin changes anything; the ownership
/// record is as private as the account record.
#[test]
fn operators_own_what_they_create() {
    let host = AccountHost {
        clock_secs: std::cell::Cell::new(10),
    };
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let mut admin = Session::new();
    feed_as(
        &host,
        &mut admin,
        "write shared everyone\rpasswd root\ra\ra\rpasswd ada operator\rb\rb\rpasswd bob operator\rc\rc\r",
        &mut fs,
        &mut dev,
    );
    let mut ada = Session::new();
    let log = feed_as(
        &host,
        &mut ada,
        "login ada\rb\rwrite plan ada's plan\rappend shared ada was here\rtouch draft\rcat .owners\rls\r",
        &mut fs,
        &mut dev,
    );
    assert!(log.contains("wrote 10 bytes to plan"), "{log}");
    assert!(log.contains("shared is now"), "{log}");
    assert!(
        log.contains("refused: .owners records who owns each object"),
        "{log}"
    );
    assert!(
        !log.contains(".owners  ") && !log.contains("  .owners"),
        "{log}"
    );

    let mut bob = Session::new();
    let log = feed_as(
        &host,
        &mut bob,
        "login bob\rc\rwrite plan bob's now\rrm plan\rmv plan mine\rcp shared plan\rappend draft x\rcat plan\rwrite mine ok\rrm mine\r",
        &mut fs,
        &mut dev,
    );
    assert_eq!(
        log.matches("permission denied: plan belongs to ada")
            .count(),
        4,
        "{log}"
    );
    assert!(
        log.contains("permission denied: draft belongs to ada"),
        "{log}"
    );
    assert!(log.contains("ada's plan"), "reading is not owning: {log}");
    assert!(log.contains("removed mine"), "{log}");

    // An admin changes anything; after it removes ada's object, the name is free again.
    let mut root = Session::new();
    let log = feed_as(
        &host,
        &mut root,
        "login root\ra\rrm plan\r",
        &mut fs,
        &mut dev,
    );
    assert!(log.contains("removed plan"), "{log}");
    let log = feed_as(
        &host,
        &mut bob,
        "write plan bob's plan\r",
        &mut fs,
        &mut dev,
    );
    assert!(log.contains("wrote 10 bytes to plan"), "{log}");
}

/// A device whose reads can be made to fail: storage errors, not absence.
struct FailingReads {
    inner: MemBlockDevice,
    failing: std::cell::Cell<bool>,
    /// The next read alone fails.
    glitch: std::rc::Rc<std::cell::Cell<bool>>,
}

impl kernel_core::storage::BlockDevice for FailingReads {
    fn num_blocks(&self) -> usize {
        self.inner.num_blocks()
    }
    fn read_block(
        &self,
        idx: usize,
        buf: &mut [u8],
    ) -> Result<(), kernel_core::storage::StorageError> {
        if self.failing.get() || self.glitch.replace(false) {
            return Err(kernel_core::storage::StorageError::OutOfRange);
        }
        self.inner.read_block(idx, buf)
    }
    fn write_block(
        &mut self,
        idx: usize,
        buf: &[u8],
    ) -> Result<(), kernel_core::storage::StorageError> {
        self.inner.write_block(idx, buf)
    }
    fn flush(&mut self) -> Result<(), kernel_core::storage::StorageError> {
        self.inner.flush()
    }
}

/// An account record that exists but cannot be read is not "no accounts": the console stays
/// locked, and `passwd` refuses rather than rewriting the record as a lone admin.
#[test]
fn an_unreadable_account_record_keeps_the_console_locked() {
    let host = AccountHost {
        clock_secs: std::cell::Cell::new(100),
    };
    let mut dev = FailingReads {
        inner: device(),
        failing: std::cell::Cell::new(false),
        glitch: Default::default(),
    };
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let log = feed_as(
        &host,
        &mut Session::new(),
        "passwd ada\rlong enough\rlong enough\r",
        &mut fs,
        &mut dev,
    );
    assert!(log.contains("passwd: ada set"), "{log}");

    dev.failing.set(true);
    let log = feed_as(&host, &mut Session::new(), "whoami\r", &mut fs, &mut dev);
    assert!(log.contains("this console is locked"), "{log}");
    assert!(!log.contains("nobody"), "{log}");
}

/// A machine with a network on which one peer is already waiting to be served.
struct ListeningHost;

impl ShellHost for ListeningHost {
    fn arch(&self) -> &str {
        "test-host"
    }
    fn uptime_ns(&self) -> u64 {
        0
    }
    fn free_frames(&self) -> usize {
        1
    }
    fn total_frames(&self) -> usize {
        1
    }
    fn privilege(&self) -> u64 {
        1
    }
    fn authorize(&self, _action: ShellAction) -> bool {
        true
    }
    fn tcp_serve(
        &self,
        port: u16,
        peers: u32,
        reply: &[u8],
        request: &mut [u8],
        each: &mut dyn FnMut(&kernel_core::tcpnet::Served, &[u8]),
    ) -> Result<(), &'static str> {
        assert_eq!((port, reply), (7777, &b"two words"[..]));
        let sent = b"hello\n";
        request[..sent.len()].copy_from_slice(sent);
        for n in 0..peers {
            let served = kernel_core::tcpnet::Served {
                peer: [10, 0, 2, 2],
                peer_port: 51000 + n as u16,
                received: sent.len(),
                ..Default::default()
            };
            each(&served, &request[..sent.len()]);
        }
        Ok(())
    }
}

#[test]
fn listen_names_the_peer_and_prints_what_it_sent() {
    let out = run_on(&ListeningHost, "listen 7777 two words\n");
    assert!(
        out.contains("listen 7777: 10.0.2.2:51000 sent 6 byte(s), answered 9"),
        "{out}"
    );
    assert!(out.contains("hello"), "{out}");
}

#[test]
fn listen_with_a_count_names_every_peer() {
    let out = run_on(&ListeningHost, "listen 7777x2 two words\n");
    for port in [51000, 51001] {
        let line = format!("listen 7777: 10.0.2.2:{port} sent 6 byte(s), answered 9");
        assert!(out.contains(&line), "{out}");
    }
}

#[test]
fn listen_refuses_a_bad_port_by_usage_a_missing_network_by_name_and_a_viewer_by_role() {
    for bad in [
        "listen\n",
        "listen 0 x\n",
        "listen 70000 x\n",
        "listen seven x\n",
        "listen 7777\n",
        "listen 7777x0 x\n",
        "listen 7777x9 x\n",
        "listen 7777x x\n",
    ] {
        assert!(
            run_on(&ListeningHost, bad).contains("usage: listen PORT TEXT"),
            "{bad}"
        );
    }
    assert!(run("listen 7777 x\n").contains("listen: this machine has no network device"));
    let denied = run_on(&DenyWritesHost, "listen 7777 x\n");
    assert!(
        !denied.contains("listen 7777:") && !denied.contains("no network device"),
        "{denied}"
    );
}

/// ADR-286: a run writes only what its operator named, under that operator's ownership rules.
#[test]
fn a_program_writes_only_what_its_operator_named_and_may_change() {
    use kernel_core::login::Role;
    use kernel_core::progout::ProgramServices;
    use kernel_core::shell::{RunServices, MAX_RUN_WRITES};
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    for (name, bytes) in [("shared", &b"old"[..]), (".users", b"accounts")] {
        fs.create(&mut dev, name, bytes).unwrap();
    }
    let ada = Some("ada");
    let mut run = RunServices::new(&mut fs, &mut dev, Role::Operator, ada, "plan shared .users");
    assert!(run.write_object("plan", b"by ada's program"));
    assert!(run.write_object("shared", b"new"));
    assert!(!run.write_object("other", b"x"), "nobody named it");
    assert!(
        !run.write_object("pla", b"x"),
        "part of a name is not the name"
    );
    assert!(!run.write_object(".users", b"x"), "the account record");
    assert_eq!(run.wrote, 2);
    assert_eq!(fs.read(&dev, "plan").unwrap(), b"by ada's program");
    assert_eq!(fs.read(&dev, "shared").unwrap(), b"new");
    assert_eq!(fs.read(&dev, ".users").unwrap(), b"accounts");
    assert!(fs.stat(&dev, "other").is_err());

    // What ada's program created is ada's: bob's program may read it, not change it.
    let bob = Some("bob");
    let mut run = RunServices::new(&mut fs, &mut dev, Role::Operator, bob, "plan shared");
    assert!(!run.write_object("plan", b"bob"));
    assert_eq!(run.read_object("plan", &mut [0; 32]), Ok(16));
    // One run writes a bounded number of times, refused ones not counted.
    for _ in 0..MAX_RUN_WRITES {
        assert!(run.write_object("shared", b"bob"));
    }
    assert!(!run.write_object("shared", b"once more"));
    assert_eq!(fs.read(&dev, "shared").unwrap(), b"bob");
}

/// ADR-286: the largest write can be made again over itself, by an operator whose ownership record
/// changes too: the journal's transaction holds the old blocks and the new.
#[test]
fn an_object_written_at_the_bound_can_be_written_again() {
    use kernel_core::login::Role;
    use kernel_core::progout::{ProgramServices, MAX_WRITE};
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let ada = Some("ada");
    let mut run =
        kernel_core::shell::RunServices::new(&mut fs, &mut dev, Role::Operator, ada, "big");
    assert!(run.write_object("big", &vec![1; MAX_WRITE]));
    assert!(run.write_object("big", &vec![2; MAX_WRITE]));
    assert_eq!(fs.read(&dev, "big").unwrap(), vec![2; MAX_WRITE]);
}

/// A host whose programs write the object `note`, on a console that may or may not write.
struct WritingHost {
    may_write: bool,
    wrote: std::cell::Cell<Option<bool>>,
}

impl ShellHost for WritingHost {
    fn arch(&self) -> &str {
        "test-host"
    }
    fn uptime_ns(&self) -> u64 {
        0
    }
    fn free_frames(&self) -> usize {
        1
    }
    fn total_frames(&self) -> usize {
        1
    }
    fn privilege(&self) -> u64 {
        1
    }
    fn authorize(&self, action: ShellAction) -> bool {
        self.may_write || action != ShellAction::Write
    }
    fn program_target(&self) -> Option<kernel_core::elf::Target> {
        Some(PROGRAM_TARGET)
    }
    fn run_programs(
        &self,
        _: &[(&kernel_core::elf::Placement, &[u8])],
        services: &mut dyn kernel_core::progout::ProgramServices,
    ) -> Option<Vec<kernel_core::shell::ProgramRun>> {
        self.wrote.set(Some(services.write_object("note", b"new")));
        None
    }
    fn start_program(
        &self,
        _: &str,
        _: &kernel_core::elf::Placement,
        _: &[u8],
    ) -> Result<u32, &'static str> {
        Ok(1)
    }
    fn hand_job_writes(&self, _: u32, _: kernel_core::progout::JobWrites) {
        self.wrote.set(Some(true));
    }
}

/// ADR-300: `start` hands a job writing only on a console that may write itself.
#[test]
fn a_start_hands_out_writing_only_where_the_console_may_write() {
    use kernel_core::elf::{build, hello_code, Machine};
    let hello = build(PROGRAM_TARGET, hello_code(Machine::Aarch64));
    for may_write in [true, false] {
        let host = WritingHost {
            may_write,
            wrote: Default::default(),
        };
        let mut dev = device();
        Filesystem::format(&mut dev).unwrap();
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        fs.create(&mut dev, "hello", &hello).unwrap();
        let mut log = String::new();
        let mut session = Session::new();
        for b in "start hello note\r".bytes() {
            session.feed(b, &host, &mut fs, &mut dev, &mut |s| log.push_str(s));
        }
        assert!(log.contains("start: hello is job 1"), "{log}");
        assert_eq!(host.wrote.get().is_some(), may_write, "{log}");
    }
}

/// ADR-286: only `run`, naming the object, on a console that may write itself, lets it through.
#[test]
fn a_run_hands_out_writing_only_where_the_console_may_write() {
    use kernel_core::elf::{build, hello_code, Machine};
    let hello = build(PROGRAM_TARGET, hello_code(Machine::Aarch64));
    for (may_write, line, want) in [
        (true, "run hello note\r", true),
        (true, "run hello\r", false),
        (false, "run hello note\r", false),
        (true, "together hello hello\r", false),
    ] {
        let host = WritingHost {
            may_write,
            wrote: Default::default(),
        };
        let mut dev = device();
        Filesystem::format(&mut dev).unwrap();
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        fs.create(&mut dev, "hello", &hello).unwrap();
        fs.create(&mut dev, "note", b"old").unwrap();
        let mut log = String::new();
        let mut session = Session::new();
        for b in line.bytes() {
            session.feed(b, &host, &mut fs, &mut dev, &mut |s| log.push_str(s));
        }
        assert_eq!(host.wrote.get(), Some(want), "{line}: {log}");
        assert_eq!(log.contains("run: hello wrote 1 time(s)"), want, "{log}");
        let holds = if want { &b"new"[..] } else { b"old" };
        assert_eq!(fs.read(&dev, "note").unwrap(), holds, "{line}");
    }
}

/// `fsck` and every command that reads say which object is damaged (ADR-288).
#[test]
fn fsck_and_cat_name_a_damaged_object() {
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, "plan", b"ship it\n").unwrap();
    assert!(drive("fsck\r", &mut fs, &mut dev).contains("fsck: clean, 1 object(s), 0 unchecked"));
    let start = fs.stat(&dev, "plan").unwrap().start;
    let mut blk = [0u8; kernel_core::storage::BLOCK_SIZE];
    dev.read_block(start, &mut blk).unwrap();
    blk[0] ^= 0x20;
    dev.write_block(start, &blk).unwrap();
    let log = drive(
        "cat plan\rcp plan other\rrun plan\rfsck\r",
        &mut fs,
        &mut dev,
    );
    assert!(!log.contains("Ship it"), "{log}");
    assert_eq!(log.matches("plan: damaged (contents").count(), 3, "{log}");
    assert!(
        log.contains("fsck: plan: damaged (checksum mismatch)"),
        "{log}"
    );
    assert!(
        log.contains("fsck: 1 problem(s), 1 object(s), 0 unchecked"),
        "{log}"
    );
    assert!(fs.stat(&dev, "other").is_err());
}

/// `fsck-repair` returns a leaked block; a viewer is refused it, and plain `fsck` writes nothing
/// (ADR-294).
#[test]
fn fsck_repair_rebuilds_the_map_only_when_asked() {
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, "plan", b"ship it\n").unwrap();
    let mut map = [0u8; kernel_core::storage::BLOCK_SIZE];
    dev.read_block(kernel_core::fs::BITMAP_BLOCK, &mut map)
        .unwrap();
    map[1] ^= 1;
    dev.write_block(kernel_core::fs::BITMAP_BLOCK, &map)
        .unwrap();
    let log = drive("fsck\rfsck now\rfsck\r", &mut fs, &mut dev);
    assert!(log.contains("usage: fsck"), "{log}");
    assert_eq!(log.matches("fsck: 1 problem(s)").count(), 2, "{log}");
    let log = drive("fsck-repair\rfsck\rfsck-repair\r", &mut fs, &mut dev);
    assert!(
        log.contains("fsck: repaired, 1 block(s) returned to free, 0 marked used"),
        "{log}"
    );
    assert!(log.contains("fsck: clean, 1 object(s)"), "{log}");
    assert!(log.contains("fsck: nothing to repair"), "{log}");
}

use kernel_core::login::Role;

/// `fsck` names the damaged slot and `fsck-drop` takes it and no other; then the map repairs
/// (ADR-304).
#[test]
fn fsck_drop_removes_the_slot_fsck_names() {
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, "plan", b"ship it\n").unwrap();
    fs.create(&mut dev, "keep", b"safe\n").unwrap();
    damage_start(&mut dev, 1);
    let log = drive(
        "fsck\rfsck-repair\rfsck-drop\rfsck-drop 0\rfsck-drop 64\rfsck-drop 2\rfsck-drop 1\rfsck-repair\rfsck\r",
        &mut fs,
        &mut dev,
    );
    for line in [
        "fsck: slot 1 is damaged: `fsck-drop 1` removes its entry",
        "fsck: repair refused",
        "does not judge slot 2 damaged",
        "fsck-drop: slot 1 removed: plan, 8 byte(s)",
        "fsck: repaired, 1 block(s) returned to free",
        "fsck: clean, 1 object(s), 0 unchecked",
    ] {
        assert!(log.contains(line), "{line}: {log}");
    }
    assert_eq!(log.matches("usage: fsck-drop SLOT").count(), 3, "{log}");
    assert_eq!(fs.read(&dev, "keep").as_deref(), Ok(&b"safe\n"[..]));
}

/// The account and ownership records are never dropped, and an operator cannot drop another's
/// damaged object (ADR-304).
#[test]
fn fsck_drop_keeps_authority() {
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, ".users", b"x\n").unwrap();
    fs.create(&mut dev, ".owners", b"plan:bob\n").unwrap();
    fs.create(&mut dev, "plan", b"ship it\n").unwrap();
    // Each record takes two slots, itself and its copy (ADR-312): `plan` is in slot 5.
    for slot in [1, 5] {
        damage_start(&mut dev, slot);
    }
    // Run past the session's lock, as a logged-in admin and then as the operator `eve`.
    let mut out = String::new();
    let mut nav = kernel_core::browser::Navigator::new();
    for (line, role, user) in [
        ("fsck", Role::Admin, "ada"),
        ("fsck-drop 1", Role::Admin, "ada"),
        ("fsck-drop 3", Role::Operator, "eve"),
        ("fsck-drop 5", Role::Operator, "eve"),
    ] {
        shell::execute_as(
            line,
            &TestHost,
            &mut fs,
            &mut dev,
            &[],
            &mut nav,
            role,
            Some(user),
            &mut |s| out.push_str(s),
        );
    }
    assert!(
        out.contains("slot 1 is damaged: a machine record, kept"),
        "{out}"
    );
    assert!(
        out.contains("slot 1 holds .users, a machine record"),
        "{out}"
    );
    assert!(out.contains("slot 3 holds .owners"), "{out}");
    assert!(out.contains("plan belongs to bob"), "{out}");
    for name in [".users", ".owners", "plan"] {
        assert!(fs.stat(&dev, name).is_ok(), "{name}");
    }
}

/// The on-disk directory layout (`fs.rs`): bytes per slot, and the start block within one.
const DIR_SLOT_BYTES: usize = 64;
const E_START: usize = 40;

/// Put a directory slot's start block off the device, with no commit record left to replay.
fn damage_start(dev: &mut MemBlockDevice, slot: usize) {
    use kernel_core::storage::BLOCK_SIZE;
    dev.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
    let mut dir = [0u8; BLOCK_SIZE];
    dev.read_block(kernel_core::fs::DIR_BLOCK, &mut dir)
        .unwrap();
    dir[slot * DIR_SLOT_BYTES + E_START..][..8].fill(0xFF);
    dev.write_block(kernel_core::fs::DIR_BLOCK, &dir).unwrap();
}

/// ADR-301: a run connects only where its operator typed, and closes what it opened.
#[test]
fn a_run_reaches_only_the_destination_its_operator_typed() {
    use kernel_core::login::Role;
    use kernel_core::progout::ProgramServices;
    use kernel_core::progsock::{Destination, Port};
    use kernel_core::shell::RunServices;

    #[derive(Default)]
    struct Fake {
        dialled: Vec<Destination>,
        served: Vec<u16>,
        accepted: u32,
        closed: u32,
    }
    impl Port for Fake {
        fn connect(&mut self, to: Destination) -> u64 {
            self.dialled.push(to);
            0
        }
        fn send(&mut self, bytes: &[u8]) -> u64 {
            bytes.len() as u64
        }
        fn recv(&mut self, _: &mut [u8]) -> u64 {
            0
        }
        fn listen(&mut self, port: u16) -> u64 {
            self.served.push(port);
            0
        }
        fn accept(&mut self) -> u64 {
            self.accepted += 1;
            0
        }
        fn close(&mut self) {
            self.closed += 1;
        }
    }

    let mut dev = device();
    kernel_core::fs::Filesystem::format(&mut dev).unwrap();
    let mut fs = kernel_core::fs::Filesystem::mount(&mut dev).unwrap();
    let typed = Destination {
        ip: [10, 0, 2, 2],
        port: 80,
    };
    let mut port = Fake::default();
    {
        let mut run = RunServices::new(
            &mut fs,
            &mut dev,
            Role::Operator,
            None,
            "x:1 10.0.2.2:80 10.0.2.9:9",
        )
        .with_net(Some(&mut port));
        for other in [
            Destination { port: 81, ..typed },
            Destination {
                ip: [10, 0, 2, 9],
                port: 9,
            },
        ] {
            assert_eq!(run.net_connect(other), u64::MAX);
        }
        assert_eq!(run.net_connect(typed), 0);
        // A run that dials serves nothing, not even the dialled port (ADR-309).
        assert_eq!(run.net_listen(80), u64::MAX);
        assert_eq!(run.net_accept(), u64::MAX);
        assert_eq!(run.net_send(b"hi"), 2);
        run.hang_up();
    }
    assert_eq!((port.dialled.as_slice(), port.closed), (&[typed][..], 1));
    // No destination typed (or a run that may not write, handed an empty line): refused.
    for named in ["", "10.0.2.2", "10.0.2.2:0", "10.0.2.2:65536"] {
        let mut run = RunServices::new(&mut fs, &mut dev, Role::Operator, None, named)
            .with_net(Some(&mut port));
        assert_eq!(run.net_connect(typed), u64::MAX, "{named:?}");
        assert_eq!(run.net_send(b"hi"), u64::MAX);
        assert_eq!(run.net_recv(&mut [0; 4]), u64::MAX);
    }
    assert_eq!(port.dialled.len(), 1);
    // `:PORT` grants that port and no other, and no destination; it is never a name to write.
    {
        let mut run = RunServices::new(
            &mut fs,
            &mut dev,
            Role::Operator,
            None,
            "out :8080 :9090 10.0.2.2:80",
        )
        .with_net(Some(&mut port));
        assert_eq!(run.net_listen(9090), u64::MAX);
        assert_eq!(run.net_listen(8080), 0);
        assert_eq!(run.net_accept(), 0);
        assert_eq!(run.net_connect(typed), u64::MAX);
        assert!(!run.write_object(":8080", b"x"));
        assert!(!run.write_object("10.0.2.2:80", b"x"));
        assert!(run.write_object("out", b"x"));
    }
    assert_eq!((port.served.as_slice(), port.accepted), (&[8080][..], 1));
    for named in ["", ":0", ":65536", "8080"] {
        let mut run = RunServices::new(&mut fs, &mut dev, Role::Operator, None, named)
            .with_net(Some(&mut port));
        assert_eq!(run.net_listen(8080), u64::MAX, "{named:?}");
        assert_eq!(run.net_accept(), u64::MAX);
    }
    assert_eq!(port.served.len(), 1);
}

/// ADR-300: a background job writes what `start` named, as the operator who started it and only
/// while that operator is at the console.
#[test]
fn a_background_job_writes_only_what_it_was_handed_while_its_operator_is_there() {
    use kernel_core::login::Role;
    use kernel_core::progout::{JobTurn, JobWrites, ProgramServices};
    use kernel_core::shell::{JobServices, MAX_RUN_WRITES};
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, "other", b"old").unwrap();
    assert!(JobWrites::new("  ", None, Role::Admin).is_none());
    assert!(JobWrites::new(&"a".repeat(257), None, Role::Admin).is_none());
    let mut w = JobWrites::new("plan .users", Some("ada"), Role::Operator).unwrap();
    let write = |fs: &mut Filesystem,
                 dev: &mut MemBlockDevice,
                 (user, role, locked): (Option<&str>, Role, bool),
                 w: Option<&mut JobWrites>,
                 name: &str| {
        let mut services = JobServices {
            fs,
            dev,
            user,
            role,
            locked,
            wrote: None,
        };
        let ok = JobTurn {
            services: &mut services,
            writes: w,
        }
        .write_object(name, b"new");
        assert_eq!(ok, services.wrote.is_some());
        ok
    };
    let ada = (Some("ada"), Role::Operator, false);
    // Before `plan` exists nobody owns it, so only the console's own check can refuse these.
    for gone in [
        (Some("ada"), Role::Operator, true),
        (Some("bob"), Role::Operator, false),
        (None, Role::Admin, false),
        (Some("ada"), Role::Viewer, false),
    ] {
        assert!(!write(&mut fs, &mut dev, gone, Some(&mut w), "plan"));
    }
    assert!(write(&mut fs, &mut dev, ada, Some(&mut w), "plan"));
    assert!(!write(&mut fs, &mut dev, ada, Some(&mut w), "other"));
    assert!(!write(&mut fs, &mut dev, ada, Some(&mut w), ".users"));
    assert!(
        !write(&mut fs, &mut dev, ada, None, "plan"),
        "handed nothing"
    );
    // Even over services that would write, a job with no entry does not.
    let mut run = kernel_core::shell::RunServices::new(
        &mut fs,
        &mut dev,
        Role::Operator,
        Some("ada"),
        "plan",
    );
    let mut turn = JobTurn {
        services: &mut run,
        writes: None,
    };
    assert!(!turn.write_object("plan", b"new"));
    // Removed: the name was granted, so it is made again. Renamed: the new name was not.
    // (`mv` is a copy and a removal.)
    fs.create(&mut dev, "moved", b"new").unwrap();
    fs.remove(&mut dev, "plan").unwrap();
    assert!(write(&mut fs, &mut dev, ada, Some(&mut w), "plan"));
    assert!(!write(&mut fs, &mut dev, ada, Some(&mut w), "moved"));
    // The count lasts as long as the job, not one turn.
    for _ in 2..MAX_RUN_WRITES {
        assert!(write(&mut fs, &mut dev, ada, Some(&mut w), "plan"));
    }
    assert!(!write(&mut fs, &mut dev, ada, Some(&mut w), "plan"));
    assert_eq!(w.wrote, MAX_RUN_WRITES);
    assert_eq!(fs.read(&dev, "other").unwrap(), b"old");
}

/// ADR-300: the console hands a started job its line's words, the write is reported as it happens,
/// and a job that was not named `note` leaves it alone.
#[test]
fn start_hands_a_job_the_objects_on_its_line() {
    use kernel_core::elf::{build, hello_code, Machine};
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let image = build(PROGRAM_TARGET, hello_code(Machine::Aarch64));
    fs.create(&mut dev, "hello", &image).unwrap();
    for (line, wrote) in [
        ("start hello 1 other\r", false),
        ("start hello 1 note\r", true),
    ] {
        let host = JobHost(Default::default());
        let _ = fs.remove(&mut dev, "note");
        let mut feed = line.bytes();
        let mut log = String::new();
        let mut idle = 0;
        shell::run_loop_serviced(
            &host,
            &mut fs,
            &mut dev,
            &mut || {
                feed.next().or_else(|| {
                    // One idle pass for the job's turn, then end the session.
                    idle += 1;
                    if idle == 1 {
                        None
                    } else {
                        feed = "halt\r".bytes();
                        feed.next()
                    }
                })
            },
            &mut |s| log.push_str(s),
            &mut |_, _, _, _| false,
            &mut shell::BrowserHooks {
                take_navigation: &mut || None,
                show_page: &mut |_| {},
                take_paste: &mut |_| 0,
            },
        );
        assert_eq!(fs.read(&dev, "note").is_ok(), wrote, "{log}");
        assert_eq!(
            log.contains("jobs: a background program wrote note"),
            wrote,
            "{log}"
        );
    }
}

/// A host whose program writes nothing itself: it tries the object `out`, records what it was
/// handed, and ends however the test says.
#[derive(Default)]
struct RedirectHost {
    end: std::cell::RefCell<kernel_core::shell::ProgramRun>,
    handed: std::cell::RefCell<Vec<String>>,
    took: std::cell::Cell<bool>,
    /// Set while a program runs: the console's next device read fails.
    glitch: std::rc::Rc<std::cell::Cell<bool>>,
    glitch_after_run: std::cell::Cell<bool>,
}

impl ShellHost for RedirectHost {
    fn arch(&self) -> &str {
        "test-host"
    }
    fn uptime_ns(&self) -> u64 {
        0
    }
    fn free_frames(&self) -> usize {
        1
    }
    fn total_frames(&self) -> usize {
        1
    }
    fn privilege(&self) -> u64 {
        1
    }
    fn authorize(&self, _: ShellAction) -> bool {
        true
    }
    fn program_target(&self) -> Option<kernel_core::elf::Target> {
        Some(PROGRAM_TARGET)
    }
    fn run_programs(
        &self,
        set: &[(&kernel_core::elf::Placement, &[u8])],
        services: &mut dyn kernel_core::progout::ProgramServices,
    ) -> Option<Vec<kernel_core::shell::ProgramRun>> {
        for (_, args) in set {
            self.handed
                .borrow_mut()
                .push(String::from_utf8_lossy(args).into_owned());
        }
        self.took
            .set(self.took.get() | services.write_object("out", b"program"));
        self.glitch.set(self.glitch_after_run.get());
        Some(vec![self.end.borrow().clone()])
    }
}

fn said(output: &[u8]) -> kernel_core::shell::ProgramRun {
    kernel_core::shell::ProgramRun {
        exited: true,
        output: output.to_vec(),
        ..Default::default()
    }
}

/// ADR-310: the console, not the program, writes the object a `run` line redirects into.
#[test]
fn a_runs_output_is_redirected_by_the_console_alone() {
    use kernel_core::elf::{build, hello_code, Machine};
    use kernel_core::login::Role;
    let hello = build(PROGRAM_TARGET, hello_code(Machine::Aarch64));
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    for (name, bytes) in [
        ("hello", &hello[..]),
        ("hers", b"ada's"),
        (".owners", b"hers:ada\n"),
        ("settings", b""),
    ] {
        fs.create(&mut dev, name, bytes).unwrap();
    }
    let host = RedirectHost::default();
    let mut nav = kernel_core::browser::Navigator::new();
    let mut run = |line: &str, fs: &mut Filesystem, dev: &mut MemBlockDevice| {
        let mut log = String::new();
        kernel_core::shell::execute_as(
            line,
            &host,
            fs,
            dev,
            &[],
            &mut nav,
            Role::Operator,
            Some("bob"),
            &mut |s| log.push_str(s),
        );
        log
    };

    *host.end.borrow_mut() = said(b"one\n");
    let log = run("run hello a>b > out", &mut fs, &mut dev);
    assert!(
        log.contains("run: 4 byte(s) of output into out, now 4 byte(s)"),
        "{log}"
    );
    assert!(!log.contains("hello said"), "{log}");
    // The boundary: the program saw no redirection, and may not write its target.
    assert_eq!(*host.handed.borrow(), ["a>b"]);
    assert!(!host.took.get());
    assert_eq!(fs.read(&dev, "out").unwrap(), b"one\n");

    host.end.borrow_mut().dropped = 7;
    let log = run("run hello >> out", &mut fs, &mut dev);
    assert!(
        log.contains("7 more byte(s) did not fit and are not in out"),
        "{log}"
    );
    assert_eq!(fs.read(&dev, "out").unwrap(), b"one\none\n");
    assert_eq!(host.handed.borrow()[1], "");

    // A program that faulted, or never exited, leaves the object as it was.
    for end in [
        kernel_core::shell::ProgramRun {
            terminated: Some("user-permission"),
            output: b"half".to_vec(),
            ..Default::default()
        },
        kernel_core::shell::ProgramRun {
            output: b"half".to_vec(),
            ..Default::default()
        },
    ] {
        *host.end.borrow_mut() = end;
        let log = run("run hello > out", &mut fs, &mut dev);
        assert!(log.contains("run: out left as it was"), "{log}");
        assert_eq!(fs.read(&dev, "out").unwrap(), b"one\none\n");
    }

    // Refused before anything runs.
    let ran = host.handed.borrow().len();
    for (line, why) in [
        ("run hello > hers", "permission denied: hers belongs to ada"),
        ("run hello > .users", "refused: .users"),
        ("run hello >> .owners", "refused: .owners"),
        ("run hello > settings", "settings is a machine record"),
        ("run hello > a/b", "bad name"),
        ("run hello >", "usage: run"),
        ("run hello > a b", "usage: run"),
    ] {
        let log = run(line, &mut fs, &mut dev);
        assert!(log.contains(why), "{line}: {log}");
    }
    assert_eq!(host.handed.borrow().len(), ran);
    assert_eq!(fs.read(&dev, "hers").unwrap(), b"ada's");

    // A new object is its operator's; `write` keeps a `>` in its text.
    assert!(fs.read(&dev, ".owners").unwrap().ends_with(b"out:bob\n"));
    run("write note a > b", &mut fs, &mut dev);
    assert_eq!(fs.read(&dev, "note").unwrap(), b"a > b");
}

/// A host whose first program says `said` and whose second reads its input, eight bytes a call.
#[derive(Default)]
struct PipeHost {
    first: std::cell::RefCell<kernel_core::shell::ProgramRun>,
    runs: std::cell::RefCell<Vec<(String, Vec<u8>, bool)>>,
}

impl ShellHost for PipeHost {
    fn arch(&self) -> &str {
        "test-host"
    }
    fn uptime_ns(&self) -> u64 {
        0
    }
    fn free_frames(&self) -> usize {
        1
    }
    fn total_frames(&self) -> usize {
        1
    }
    fn privilege(&self) -> u64 {
        1
    }
    fn authorize(&self, _: ShellAction) -> bool {
        true
    }
    fn program_target(&self) -> Option<kernel_core::elf::Target> {
        Some(PROGRAM_TARGET)
    }
    fn run_programs(
        &self,
        set: &[(&kernel_core::elf::Placement, &[u8])],
        services: &mut dyn kernel_core::progout::ProgramServices,
    ) -> Option<Vec<kernel_core::shell::ProgramRun>> {
        let (mut input, mut chunk) = (Vec::new(), [0u8; 8]);
        let handed = loop {
            match services.read_input(&mut chunk) {
                u64::MAX => break false,
                0 => break true,
                n => input.extend_from_slice(&chunk[..n as usize]),
            }
        };
        let args = String::from_utf8_lossy(set[0].1).into_owned();
        let may_write_first = services.write_object("a", b"x");
        self.runs
            .borrow_mut()
            .push((args, input.clone(), may_write_first));
        Some(vec![if handed {
            said(&input.to_ascii_uppercase())
        } else {
            self.first.borrow().clone()
        }])
    }
}

/// ADR-314: the second program of a `|` reads what the first wrote, each with its own write list.
#[test]
fn a_pipe_hands_the_first_programs_output_to_the_second() {
    use kernel_core::elf::{build, hello_code, Machine};
    let hello = build(PROGRAM_TARGET, hello_code(Machine::Aarch64));
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, "hello", &hello).unwrap();
    fs.create(&mut dev, "text", b"not a program").unwrap();
    let host = PipeHost::default();
    let mut nav = kernel_core::browser::Navigator::new();
    let mut run = |line: &str, fs: &mut Filesystem, dev: &mut MemBlockDevice| {
        let mut log = String::new();
        kernel_core::shell::execute(line, &host, fs, dev, &[], &mut nav, &mut |s| {
            log.push_str(s)
        });
        log
    };

    *host.first.borrow_mut() = said(b"pear\napple\n");
    let log = run("run hello a x|y | hello b > out", &mut fs, &mut dev);
    assert!(
        log.contains("run: 11 byte(s) of hello's output into hello"),
        "{log}"
    );
    assert!(!log.contains("hello said"), "{log}");
    assert_eq!(fs.read(&dev, "out").unwrap(), b"PEAR\nAPPLE\n");
    let runs = host.runs.borrow().clone();
    // The first is handed no input and may write its own `a`; the second may not.
    assert_eq!(runs[0], ("a x|y".into(), vec![], true));
    assert_eq!(runs[1], ("b".into(), b"pear\napple\n".to_vec(), false));

    let log = run("run hello | hello", &mut fs, &mut dev);
    assert!(log.contains("run: hello said:PEAR"), "{log}");

    host.first.borrow_mut().dropped = 3;
    let log = run("run hello | hello", &mut fs, &mut dev);
    assert!(
        log.contains("3 more byte(s) did not fit and do not reach hello"),
        "{log}"
    );

    // Refused before the first program runs.
    let ran = host.runs.borrow().len();
    for (line, why) in [
        ("run hello |", "usage: run"),
        ("run | hello", "usage: run"),
        ("run hello | hello | hello", "usage: run"),
        ("run hello > out | hello", "usage: run"),
        ("run hello | nothing", "no such object"),
        ("run hello | text", "run refused: text"),
    ] {
        let log = run(line, &mut fs, &mut dev);
        assert!(log.contains(why), "{line}: {log}");
    }
    assert_eq!(host.runs.borrow().len(), ran);

    // A first program that did not exit starts no second one and leaves the target.
    *host.first.borrow_mut() = Default::default();
    let log = run("run hello | hello > out", &mut fs, &mut dev);
    assert!(
        log.contains("run: hello not started: hello did not exit"),
        "{log}"
    );
    assert_eq!(host.runs.borrow().len(), ran + 1);
    assert_eq!(fs.read(&dev, "out").unwrap(), b"PEAR\nAPPLE\n");
}

/// ADR-310: only a missing object is a new one. A read error leaves the object and its owner.
#[test]
fn a_redirection_that_cannot_read_its_target_leaves_it_alone() {
    use kernel_core::elf::{build, hello_code, Machine};
    let hello = build(PROGRAM_TARGET, hello_code(Machine::Aarch64));
    let host = RedirectHost::default();
    let mut dev = FailingReads {
        inner: device(),
        failing: Default::default(),
        glitch: host.glitch.clone(),
    };
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, "hello", &hello).unwrap();
    fs.create(&mut dev, "log", b"kept\n").unwrap();
    *host.end.borrow_mut() = said(b"more\n");
    let mut nav = kernel_core::browser::Navigator::new();
    let mut run = |fs: &mut Filesystem, dev: &mut FailingReads| {
        let mut log = String::new();
        kernel_core::shell::execute(
            "run hello >> log",
            &host,
            fs,
            dev,
            &[],
            &mut nav,
            &mut |s| log.push_str(s),
        );
        log
    };

    // The read that looks the target up fails after the program has run.
    host.glitch_after_run.set(true);
    let log = run(&mut fs, &mut dev);
    assert!(log.contains("storage:"), "{log}");
    assert_eq!(fs.read(&dev, "log").unwrap(), b"kept\n");

    // And before it: nothing runs.
    host.glitch_after_run.set(false);
    let ran = host.handed.borrow().len();
    dev.glitch.set(true);
    let log = run(&mut fs, &mut dev);
    assert!(log.contains("storage:"), "{log}");
    assert_eq!(host.handed.borrow().len(), ran);
}

/// A device whose `n`th read from now fails, once.
struct FailsOneRead {
    inner: MemBlockDevice,
    reads_left: std::cell::Cell<Option<usize>>,
}

impl kernel_core::storage::BlockDevice for FailsOneRead {
    fn num_blocks(&self) -> usize {
        self.inner.num_blocks()
    }
    fn read_block(
        &self,
        idx: usize,
        buf: &mut [u8],
    ) -> Result<(), kernel_core::storage::StorageError> {
        match self.reads_left.get() {
            Some(0) => {
                self.reads_left.set(None);
                return Err(kernel_core::storage::StorageError::Device);
            }
            left => self.reads_left.set(left.map(|n| n - 1)),
        }
        self.inner.read_block(idx, buf)
    }
    fn write_block(
        &mut self,
        idx: usize,
        buf: &[u8],
    ) -> Result<(), kernel_core::storage::StorageError> {
        self.inner.write_block(idx, buf)
    }
    fn flush(&mut self) -> Result<(), kernel_core::storage::StorageError> {
        self.inner.flush()
    }
}

/// ADR-250: whichever single read fails, one operator never changes or takes another's object.
#[test]
fn a_read_error_never_hands_one_operators_object_to_another() {
    let host = TestHost;
    for line in ["write hers mine", "rm hers", "cp his hers", "mv his hers"] {
        for nth in 0.. {
            let mut dev = FailsOneRead {
                inner: device(),
                reads_left: Default::default(),
            };
            Filesystem::format(&mut dev).unwrap();
            let mut fs = Filesystem::mount(&mut dev).unwrap();
            fs.create(&mut dev, "hers", b"ada's").unwrap();
            fs.create(&mut dev, "his", b"bob's").unwrap();
            fs.create(&mut dev, ".owners", b"hers:ada\nhis:bob\n")
                .unwrap();
            dev.reads_left.set(Some(nth));
            kernel_core::shell::execute_as(
                line,
                &host,
                &mut fs,
                &mut dev,
                &[],
                &mut kernel_core::browser::Navigator::new(),
                kernel_core::login::Role::Operator,
                Some("bob"),
                &mut |_| {},
            );
            let failed = dev.reads_left.take().is_none();
            assert_eq!(
                fs.read(&dev, "hers").unwrap(),
                b"ada's",
                "{line}, read {nth}"
            );
            let owners = fs.read(&dev, ".owners").unwrap();
            assert!(owners.starts_with(b"hers:ada\n"), "{line}, read {nth}");
            if !failed {
                break;
            }
        }
    }
}

/// ADR-312: one bad copy of the account record is restored at mount; with both bad the console
/// stays locked, opens to no password and takes no new account.
#[test]
fn a_damaged_account_record_never_opens_the_console() {
    let host = AccountHost {
        clock_secs: std::cell::Cell::new(10),
    };
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let mut s1 = Session::new();
    feed_as(&host, &mut s1, "passwd ada\rpw\rpw\r", &mut fs, &mut dev);

    let script = "passwd eve\rx\rx\rls\rlogin ada\rpw\rwhoami\r";
    for both in [false, true] {
        for name in [".users", "/users"] {
            if name == ".users" || both {
                rot_record(&mut dev, name);
            }
        }
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        let mut session = Session::new();
        let log = feed_as(&host, &mut session, script, &mut fs, &mut dev);
        assert_eq!(session.locked(), both, "{log}");
        assert_eq!(log.contains("welcome, ada"), !both, "{log}");
        assert!(!log.contains("passwd: eve set"), "{log}");
    }
}

/// Flip a byte of the named record's data, with no commit record left to replay over it.
fn rot_record(dev: &mut MemBlockDevice, name: &str) {
    use kernel_core::storage::BLOCK_SIZE;
    dev.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
    let mut dir = [0u8; BLOCK_SIZE];
    dev.read_block(kernel_core::fs::DIR_BLOCK, &mut dir)
        .unwrap();
    let slot = dir
        .chunks(DIR_SLOT_BYTES)
        .position(|s| s.starts_with(name.as_bytes()) && s[name.len()] == 0)
        .unwrap();
    let start = u64::from_le_bytes(
        dir[slot * DIR_SLOT_BYTES + E_START..][..8]
            .try_into()
            .unwrap(),
    ) as usize;
    let mut data = [0u8; BLOCK_SIZE];
    dev.read_block(start, &mut data).unwrap();
    data[0] ^= 0x40;
    dev.write_block(start, &data).unwrap();
}

/// ADR-323: pasted text is untrusted. No byte of it submits, cancels or edits the line, the
/// editor's bound holds, and a password prompt and a locked console refuse it.
#[test]
fn a_paste_types_printable_bytes_only_and_is_refused_where_secrets_are() {
    let host = AccountHost {
        clock_secs: std::cell::Cell::new(100),
    };
    let mut dev = device();
    Filesystem::format(&mut dev).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let mut s = Session::new();
    let _ = feed_as(&host, &mut s, "abc", &mut fs, &mut dev);

    let all: Vec<u8> = (0..=255u8).collect();
    let mut log = String::new();
    s.paste(&all, &mut |x| log.push_str(x));
    let printable: String = (0x20..=0x7eu8).map(char::from).collect();
    assert_eq!(
        log, printable,
        "only printable bytes are echoed, nothing runs"
    );
    s.paste(&[b'z'; 1000], &mut |_| {});
    // Enter is still the typist's: exactly one bounded line is submitted.
    let log = feed_as(&host, &mut s, "\r", &mut fs, &mut dev);
    assert_eq!(s.history().len(), 1);
    assert_eq!(s.history()[0].len(), kernel_core::shell::MAX_LINE, "{log}");

    let _ = feed_as(&host, &mut s, "passwd ada\r", &mut fs, &mut dev);
    for again in ["pw\r", "pw\r"] {
        let mut log = String::new();
        s.paste(b"stolen", &mut |x| log.push_str(x));
        assert!(log.contains(kernel_core::shell::PASTE_SECRET), "{log}");
        assert!(!log.contains("stolen"));
        let _ = feed_as(&host, &mut s, again, &mut fs, &mut dev);
    }
    let _ = feed_as(&host, &mut s, "logout\r", &mut fs, &mut dev);
    assert!(s.locked());
    let mut log = String::new();
    s.paste(b"login ada", &mut |x| log.push_str(x));
    assert!(log.contains(kernel_core::shell::PASTE_LOCKED), "{log}");
    assert!(!log.contains("login ada"), "{log}");
    // The password was `pw` and no pasted byte joined it.
    let log = feed_as(&host, &mut s, "login ada\rpw\r", &mut fs, &mut dev);
    assert!(log.contains("welcome, ada"), "{log}");
}

struct StickHost(bool);

impl ShellHost for StickHost {
    fn arch(&self) -> &str {
        "test"
    }
    fn uptime_ns(&self) -> u64 {
        0
    }
    fn free_frames(&self) -> usize {
        0
    }
    fn total_frames(&self) -> usize {
        0
    }
    fn privilege(&self) -> u64 {
        0
    }
    fn authorize(&self, _: ShellAction) -> bool {
        self.0
    }
    fn usb_disk(
        &self,
        block: Option<u64>,
        out: &mut [u8],
    ) -> Result<kernel_core::xhci::StickFacts, &'static str> {
        if block.is_some() {
            out.fill(0x1b);
        }
        Ok(kernel_core::xhci::StickFacts {
            block_bytes: 512,
            blocks: 8,
            ..Default::default()
        })
    }
}

/// `usbdisk` shows a stranger's bytes as hex only, and refuses a bad argument (ADR-307).
#[test]
fn usbdisk_reports_and_shows_hex_only() {
    let log = run_on(
        &StickHost(true),
        "usbdisk\rusbdisk 0\rusbdisk x\rusbdisk 1 2\r",
    );
    assert!(
        log.contains("8 blocks of 512 bytes = 4 KiB; not mounted"),
        "{log}"
    );
    assert!(log.contains("block 0 +30: 1b 1b"), "{log}");
    assert!(!log.contains('\u{1b}'), "{log}");
    assert_eq!(log.matches("usage: usbdisk [BLOCK]").count(), 2, "{log}");
    assert!(run("usbdisk\r").contains("usbdisk: no USB disk"));
    let refused = run_on(&StickHost(false), "usbdisk 0\r");
    assert!(refused.contains("permission denied"), "{refused}");
    assert!(!refused.contains("block 0"), "{refused}");
}
