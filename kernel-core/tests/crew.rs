//! The crew of processors (ADR-283), with host threads standing in for processors.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use kernel_core::crew::{Crew, Hooks, MAX_PARTS};

fn now_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

fn hooks() -> Hooks {
    Hooks {
        wake: || {},
        sleep: |_| std::thread::yield_now(),
        now_ns,
        stuck: || panic!("a member never finished its part"),
    }
}

/// Run `body` with `members` threads serving `crew`, and let them go afterwards.
fn with_members(crew: &Crew, members: usize, body: impl FnOnce()) {
    let stay = AtomicBool::new(true);
    /// Lets the members go even if the body panics, so a failure is a failure and not a hang.
    struct Dismiss<'a>(&'a AtomicBool);
    impl Drop for Dismiss<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    std::thread::scope(|s| {
        let _dismiss = Dismiss(&stay);
        for _ in 0..members {
            s.spawn(|| crew.serve(|| stay.load(Ordering::SeqCst)));
        }
        while crew.processors() < members + 1 {
            std::thread::yield_now();
        }
        body();
    });
    assert_eq!(crew.processors(), 1);
}

#[test]
fn every_part_is_done_exactly_once_and_before_run_returns() {
    for members in [0, 1, 3, 7] {
        let crew = Crew::new(hooks());
        with_members(&crew, members, || {
            for round in 0..2_000 {
                let parts = round % (MAX_PARTS + 1);
                // On this frame, which is gone after the round: a member still inside a finished
                // job would write into the next one's counts.
                let done: [AtomicUsize; MAX_PARTS] = Default::default();
                crew.run(parts, &|p| {
                    done[p].fetch_add(1, Ordering::Relaxed);
                });
                for (p, d) in done.iter().enumerate() {
                    assert_eq!(d.load(Ordering::Relaxed), usize::from(p < parts));
                }
            }
        });
    }
}

#[test]
fn the_whole_crew_stands_in_one_job_at_once() {
    for members in [0, 1, 3] {
        let crew = Crew::new(hooks());
        with_members(&crew, members, || {
            assert!(crew.muster());
            assert!(crew.helped() >= members, "each member had to take a part");
        });
    }
}

/// A member that never wakes costs the answer nothing: the caller takes every part.
#[test]
fn a_crew_that_never_comes_leaves_the_work_to_the_caller() {
    static LET_GO: AtomicBool = AtomicBool::new(false);
    static ASLEEP: AtomicBool = AtomicBool::new(false);
    let crew = Crew::new(Hooks {
        sleep: |_| {
            ASLEEP.store(true, Ordering::SeqCst);
            while !LET_GO.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
        },
        ..hooks()
    });
    std::thread::scope(|s| {
        s.spawn(|| crew.serve(|| !LET_GO.load(Ordering::SeqCst)));
        while !ASLEEP.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        let done = AtomicUsize::new(0);
        crew.run(MAX_PARTS, &|_| {
            done.fetch_add(1, Ordering::Relaxed);
        });
        let helped = crew.helped();
        LET_GO.store(true, Ordering::SeqCst);
        assert_eq!((done.into_inner(), helped), (MAX_PARTS, 0));
    });
}

/// A sleeper is woken by the job that needs it: with real sleep, a lost wake would leave the
/// muster waiting for its deadline.
#[test]
fn a_sleeping_crew_is_woken_for_a_job() {
    use std::sync::{Condvar, Mutex};
    static BELL: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());
    static STAY: AtomicBool = AtomicBool::new(true);
    fn ring() {
        *BELL.0.lock().unwrap() += 1;
        BELL.1.notify_all();
    }
    let crew = Crew::new(Hooks {
        wake: ring,
        sleep: |ready| {
            let rung = BELL.0.lock().unwrap();
            if !ready() && STAY.load(Ordering::SeqCst) {
                drop(BELL.1.wait(rung).unwrap());
            }
        },
        ..hooks()
    });
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| crew.serve(|| STAY.load(Ordering::SeqCst)));
        }
        while crew.processors() < 4 {
            std::thread::yield_now();
        }
        let mut met = true;
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            met &= crew.muster();
        }
        STAY.store(false, Ordering::SeqCst);
        ring();
        assert!(met);
    });
}

/// A job begun inside a job is its caller's alone, and does not wait for itself.
#[test]
fn a_job_inside_a_job_is_run_by_its_caller() {
    let crew = Crew::new(hooks());
    with_members(&crew, 3, || {
        let done = AtomicUsize::new(0);
        crew.run(4, &|_| {
            crew.run(5, &|_| {
                done.fetch_add(1, Ordering::Relaxed);
            })
        });
        assert_eq!(done.into_inner(), 20);
    });
}

/// Unwinding out of the caller's own part still waits for the members inside the job.
#[test]
fn a_job_left_by_a_panic_is_left_by_everyone_first() {
    let crew = Crew::new(hooks());
    with_members(&crew, 3, || {
        let caller = std::thread::current().id();
        for _ in 0..50 {
            let inside = AtomicUsize::new(0);
            let left = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crew.run(MAX_PARTS, &|_| {
                    if std::thread::current().id() == caller {
                        std::panic::resume_unwind(Box::new(()));
                    }
                    inside.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_micros(200));
                    inside.fetch_sub(1, Ordering::SeqCst);
                });
            }));
            // The members may have taken every part before the caller got one.
            let _ = left;
            assert_eq!(inside.load(Ordering::SeqCst), 0);
        }
        assert!(crew.muster(), "the crew still works after it");
    });
}
