//! ADR-315: which program goes to which processor, and what a silent processor costs.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use kernel_core::crew::{Crew, Hooks};
use kernel_core::gang;
use kernel_core::priosched::{Priority, PriorityScheduler};
use kernel_core::sched::TaskId;
use kernel_core::sync::SpinLock;

fn now_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

fn crew() -> Crew {
    Crew::new(Hooks {
        wake: || {},
        sleep: |_| thread::yield_now(),
        now_ns,
        stuck: || panic!("stuck"),
    })
}

#[test]
fn a_round_never_holds_a_program_twice_and_the_rest_wait_their_turn() {
    let mut policy = PriorityScheduler::default();
    for i in 0..5 {
        policy.admit(TaskId(i), Priority(5));
    }
    let mut turns = [0u32; 5];
    for _ in 0..10 {
        let first = policy.schedule_next().expect("five ready");
        let (ids, n) = gang::pick(&mut policy, first, 3);
        assert_eq!(n, 3);
        for (k, id) in ids[..n].iter().enumerate() {
            assert!(!ids[..k].contains(id), "picked twice");
            turns[id.0 as usize] += 1;
        }
        ids[..n].iter().for_each(|&id| policy.resume(id));
    }
    assert_eq!(turns, [6; 5], "a narrow round must still rotate fairly");
}

#[test]
fn a_finished_program_is_not_picked_and_one_processor_picks_one() {
    let mut policy = PriorityScheduler::default();
    for i in 0..3 {
        policy.admit(TaskId(i), Priority(5));
    }
    policy.finish(TaskId(1));
    let first = policy.schedule_next().unwrap();
    assert_eq!(gang::pick(&mut policy, first, 4).1, 2);

    let mut alone = PriorityScheduler::default();
    alone.admit(TaskId(0), Priority(5));
    alone.admit(TaskId(1), Priority(5));
    let first = alone.schedule_next().unwrap();
    assert_eq!(gang::pick(&mut alone, first, 1).1, 1);
}

static WOKEN: AtomicBool = AtomicBool::new(false);

/// Lets the member threads go however the test ends, so that a failed assert fails the test
/// instead of leaving `thread::scope` waiting for them.
struct Release<'a>(&'a AtomicBool);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn a_processor_that_never_answers_costs_the_wait_and_not_the_programs() {
    // A member that fell asleep and is not woken until the test ends.
    let crew = Crew::new(Hooks {
        wake: || {},
        sleep: |_| {
            while !WOKEN.load(Ordering::SeqCst) {
                thread::yield_now();
            }
        },
        now_ns,
        stuck: || panic!("stuck"),
    });
    thread::scope(|s| {
        s.spawn(|| crew.serve(|| !WOKEN.load(Ordering::SeqCst)));
        let _release = Release(&WOKEN);
        // Long enough for the member to have given up looking and gone to sleep.
        thread::sleep(Duration::from_millis(300));
        let items = [Some(SpinLock::new(0u32)), Some(SpinLock::new(0u32))];
        let started = now_ns();
        let together = gang::run(&crew, now_ns, &items, &|n| *n += 1);
        assert!(!together, "nobody else took a program");
        assert!(now_ns() - started >= gang::ROUND_WAIT_NS);
        assert!(items.iter().all(|i| *i.as_ref().unwrap().lock() == 1));
    });
}

/// Members join, dawdle and leave while rounds are offered. Every program runs exactly once a
/// round, none on two processors at once, and `run` does not return while any is still inside.
#[test]
fn adversarial_members_come_and_go_during_rounds() {
    let crew = crew();
    let stop = AtomicBool::new(false);
    let inside: [AtomicUsize; 4] = Default::default();
    thread::scope(|s| {
        for m in 0..3u64 {
            let (crew, stop) = (&crew, &stop);
            s.spawn(move || {
                let mut life = 0u64;
                while !stop.load(Ordering::SeqCst) {
                    life += 1;
                    let until = Instant::now() + Duration::from_micros((life * 37 + m * 91) % 400);
                    crew.serve(|| Instant::now() < until && !stop.load(Ordering::SeqCst));
                    thread::sleep(Duration::from_micros((life * 53 + m * 17) % 200));
                }
            });
        }
        let _release = Release(&stop);
        for round in 0..300usize {
            let width = 2 + round % 3;
            let items: Vec<_> = (0..4)
                .map(|i| (i < width).then(|| SpinLock::new((i, 0u32))))
                .collect();
            gang::run(&crew, now_ns, &items[..width], &|item: &mut (
                usize,
                u32,
            )| {
                assert_eq!(inside[item.0].fetch_add(1, Ordering::SeqCst), 0);
                if (item.0 + round).is_multiple_of(3) {
                    thread::sleep(Duration::from_micros(50));
                }
                item.1 += 1;
                inside[item.0].fetch_sub(1, Ordering::SeqCst);
            });
            for item in items[..width].iter().flatten() {
                assert_eq!(
                    item.lock().1,
                    1,
                    "round {round}: a program ran not exactly once"
                );
            }
            assert!(inside.iter().all(|c| c.load(Ordering::SeqCst) == 0));
        }
    });
}
