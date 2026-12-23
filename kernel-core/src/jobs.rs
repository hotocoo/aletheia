//! Programs left running in the background (ADR-213): the table every target keeps them in.
//!
//! A target places a program in its own address space (ADR-201..212) and hands the result - its
//! `S`, whatever that target needs to resume it - to this table under a name. The console's idle
//! loop then asks for the next job's turn, runs one slice of it, and takes it out when it ends.
//! Fixed slots: starting a job is the only thing here that can fail, and taking a turn allocates
//! nothing, because a turn is taken on every idle pass of the console.
//!
//! Turns are shared by weight (ADR-239), stride scheduling: every job carries a pass, the job with
//! the lowest pass runs, and running adds `STRIDE / weight` to it, so over any window a job's
//! turns are proportional to its weight and no job with a weight ever starves. Equal passes are
//! broken by what the risk advisor said at admission (a decisive Low first, as ADR-056 orders
//! equals in the priority scheduler), then by id. Equal weights give plain round-robin.
//!
//! Under memory pressure the table is also what a running machine reclaims from (ADR-238): each
//! job keeps the vector it was admitted with, and [`Jobs::reclaim`] hands the eviction forest's
//! ranking (`reclaim.rs`, ADR-082) the jobs as candidates and takes out the ones it chooses.

use alloc::vec::Vec;

use crate::frameown::Owner;
use crate::mlrisk::Verdict;
use crate::mlrisk_contract::N_FEATURES;
use crate::mlsched::MemoryMeter;
use crate::priosched::{Priority, PriorityScheduler};
use crate::reclaim::{Candidate, ReclaimOps, ReclaimOutcome, ReclaimRefusal, Reclaimer};
use crate::sched::{TaskId, TaskState};
use crate::syscall::MAX_SLEEP_NS;

/// Most programs left running at once.
pub const MAX_JOBS: usize = 4;

/// The most one program may sleep, all told, in a blocking `run` or `together` (ADR-287): the
/// console waits for it, so a request that would pass this abandons the program instead.
pub const RUN_SLEEP_BUDGET_NS: u64 = 60_000_000_000;

/// How a program of a blocking run the operator ended with Ctrl-C is reported (ADR-293).
pub const INTERRUPTED: &str = "interrupted by the operator";

/// What the live console says once a blocking run is watching for Ctrl-C (ADR-293): a byte typed
/// after this line is the run's.
pub const RUNNING_NOTICE: &str = "console: a blocking run is on; Ctrl-C ends it";

/// Give `end` every program of a blocking run that `policy` has not finished (program `i` is
/// `TaskId(i)`), asleep ones included.
pub fn end_unfinished<S>(policy: &PriorityScheduler, slots: &mut [S], mut end: impl FnMut(&mut S)) {
    for (i, slot) in slots.iter_mut().enumerate() {
        if policy.state(TaskId(i as u64)) != Some(TaskState::Finished) {
            end(slot);
        }
    }
}

/// One program's sleep (ADR-287), kept in the target's slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Nap {
    /// The clock reading it wants its next turn at; 0 while it is not asking for one.
    pub wake_ns: u64,
    slept_ns: u64,
}

impl Nap {
    /// Ask to sleep `ns` from `now_ns`, cut to [`MAX_SLEEP_NS`].
    pub fn sleep(&mut self, now_ns: u64, ns: u64) {
        let ns = ns.min(MAX_SLEEP_NS);
        self.slept_ns = self.slept_ns.saturating_add(ns);
        self.wake_ns = now_ns.saturating_add(ns);
    }

    /// Whether it has asked for more sleep than a blocking run allows.
    pub fn over_run_budget(&self) -> bool {
        self.slept_ns > RUN_SLEEP_BUDGET_NS
    }

    /// Whether a blocking run gives this program up (ADR-328); `out_of_turns` is the target's
    /// verdict on its slice and return budgets. A program that has slept waits on someone, so
    /// where an operator was told Ctrl-C ends the run (`attended`) it is theirs to end. One that
    /// never sleeps is a runaway, and every program of an unattended run stays bounded.
    pub fn abandoned(&self, attended: bool, out_of_turns: bool) -> bool {
        !(attended && self.slept_ns > 0) && (out_of_turns || self.over_run_budget())
    }
}

/// The next program of a blocking run (ADR-287): every sleeper that is due goes back to `policy`
/// (program `i` is `TaskId(i)`), and while all that remain sleep, `wait` is called. `wait` must
/// return for the clock to be read again. `stop` is asked before every turn and every wait
/// (ADR-293). `None` when nothing is left, or `stop` said so.
pub fn next_awake<S>(
    policy: &mut PriorityScheduler,
    slots: &mut [S],
    nap: impl Fn(&mut S) -> &mut Nap,
    now_ns: impl Fn() -> u64,
    mut wait: impl FnMut(),
    mut stop: impl FnMut() -> bool,
) -> Option<TaskId> {
    loop {
        if stop() {
            return None;
        }
        let now = now_ns();
        let mut sleeping = false;
        for (i, slot) in slots.iter_mut().enumerate() {
            let nap = nap(slot);
            if nap.wake_ns == 0 {
                continue;
            }
            if nap.wake_ns <= now {
                nap.wake_ns = 0;
                policy.resume(TaskId(i as u64));
            } else {
                sleeping = true;
            }
        }
        if let Some(id) = policy.schedule_next() {
            return Some(id);
        }
        if !sleeping {
            return None;
        }
        wait();
    }
}

/// A job's name, kept by value so a job outlives the line that started it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobName {
    bytes: [u8; crate::fs::MAX_NAME],
    len: usize,
}

impl JobName {
    /// The name, cut at [`crate::fs::MAX_NAME`] bytes (a namespace name is never longer) and at a
    /// character boundary.
    pub fn new(name: &str) -> Self {
        let mut len = name.len().min(crate::fs::MAX_NAME);
        while !name.is_char_boundary(len) {
            len -= 1;
        }
        let mut bytes = [0u8; crate::fs::MAX_NAME];
        bytes[..len].copy_from_slice(&name.as_bytes()[..len]);
        JobName { bytes, len }
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

/// One program left running.
pub struct Job<S> {
    /// What the console calls it: `kill ID`. Never reused while the machine runs.
    pub id: u32,
    pub name: JobName,
    /// The target's own state for it (address space, saved registers, output).
    pub slot: S,
    /// What it was admitted with (ADR-238).
    pub admission: Admission,
    /// Its share of turns relative to the others (ADR-239), `1..=MAX_WEIGHT`.
    pub weight: u32,
    /// It gets no turn before the clock reads this (ADR-287); 0 when it is not sleeping.
    pub wake_ns: u64,
    /// What `start` handed it to write with (ADR-300); `None` writes nothing.
    pub writes: Option<crate::progout::JobWrites>,
    /// Virtual time it has used: the lowest runs next.
    pass: u64,
}

/// A job's weight when the operator has not set one.
pub const DEFAULT_WEIGHT: u32 = 4;
/// The largest weight: one job gets at most this many turns per turn of a weight-1 job.
pub const MAX_WEIGHT: u32 = 16;
/// Virtual time one turn costs a weight-1 job; divisible by every weight up to `MAX_WEIGHT`, so a
/// pass is exact and two schedules over the same weights are identical.
const STRIDE: u64 = 720_720;

/// What the resident advisor was told when a job was admitted: the vector the eviction forest is
/// asked about if the machine later runs short, and when.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Admission {
    pub features: [i32; N_FEATURES],
    pub submitted_secs: u64,
    /// The risk advisor's verdict at admission, if it gave one: orders jobs whose passes are equal.
    pub verdict: Option<Verdict>,
}

impl Admission {
    /// No vector was recorded (no advisor installed): the forest abstains about a constant row.
    pub const NONE: Admission = Admission {
        features: [0; N_FEATURES],
        submitted_secs: 0,
        verdict: None,
    };

    /// Equal passes: a decisive Low first, then no opinion, then Elevated.
    fn tie(&self) -> u8 {
        match self.verdict {
            Some(Verdict::Low) => 0,
            Some(Verdict::Elevated) => 2,
            _ => 1,
        }
    }
}

/// What `jobs` shows of a job, copied out of the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobFacts {
    pub id: u32,
    pub name: JobName,
    /// Slices it has been given so far.
    pub slices: u32,
    pub weight: u32,
}

/// The table.
pub struct Jobs<S> {
    jobs: [Option<Job<S>>; MAX_JOBS],
    /// The id the next job gets.
    next_id: u32,
    /// The pass of the turn last given: where a new job starts, so it neither waits behind nor
    /// leaps ahead of the jobs already running.
    now: u64,
}

impl<S> Default for Jobs<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> Jobs<S> {
    pub const fn new() -> Self {
        Jobs {
            jobs: [const { None }; MAX_JOBS],
            next_id: 1,
            now: 0,
        }
    }

    /// Leave `slot` running as `name`; its id, or the slot handed back when every place is taken
    /// (the caller then gives back what the slot holds).
    pub fn add(&mut self, name: &str, slot: S, admission: Admission) -> Result<u32, S> {
        let Some(free) = self.jobs.iter().position(Option::is_none) else {
            return Err(slot);
        };
        // A newcomer starts at the lowest pass already running (the present), never at zero.
        // A sleeper's pass is behind the present, so it is not taken below it.
        let pass = self
            .iter()
            .map(|j| j.pass.max(self.now))
            .min()
            .unwrap_or(self.now);
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.jobs[free] = Some(Job {
            id,
            name: JobName::new(name),
            slot,
            admission,
            weight: DEFAULT_WEIGHT,
            wake_ns: 0,
            writes: None,
            pass,
        });
        Ok(id)
    }

    /// The job whose turn it is at `now_ns`: of those not sleeping, the lowest pass, then the
    /// advisor's tie order, then the lowest id. A pass counts as no less than the present, so time
    /// slept is not saved up as turns (ADR-287).
    pub fn next_turn(&mut self, now_ns: u64) -> Option<&mut Job<S>> {
        let now = self.now;
        let job = self
            .jobs
            .iter_mut()
            .flatten()
            .filter(|j| j.wake_ns <= now_ns)
            .min_by_key(|j| (j.pass.max(now), j.admission.tie(), j.id))?;
        self.now = job.pass.max(now);
        job.pass = self.now + STRIDE / u64::from(job.weight);
        job.wake_ns = 0;
        Some(job)
    }

    /// When the first job wakes, if every job is asleep at `now_ns`; `None` when one can run now
    /// or there is none (ADR-287).
    pub fn earliest_wake(&self, now_ns: u64) -> Option<u64> {
        let first = self.iter().map(|j| j.wake_ns).min()?;
        (first > now_ns).then_some(first)
    }

    /// Set a job's weight (ADR-239); the weight it had, or `None` for no such job. A weight outside
    /// `1..=MAX_WEIGHT` is refused with the job unchanged.
    pub fn set_weight(&mut self, id: u32, weight: u32) -> Result<u32, Option<u32>> {
        let job = self
            .jobs
            .iter_mut()
            .flatten()
            .find(|j| j.id == id)
            .ok_or(None)?;
        if !(1..=MAX_WEIGHT).contains(&weight) {
            return Err(Some(job.weight));
        }
        Ok(core::mem::replace(&mut job.weight, weight))
    }

    /// Hand job `id` what it may write with (ADR-300); nothing happens for no such job.
    pub fn hand_writes(&mut self, id: u32, writes: crate::progout::JobWrites) {
        if let Some(job) = self.jobs.iter_mut().flatten().find(|j| j.id == id) {
            job.writes = Some(writes);
        }
    }

    /// Take a job out (it ended, or the operator killed it).
    pub fn take(&mut self, id: u32) -> Option<Job<S>> {
        self.jobs
            .iter_mut()
            .find(|j| j.as_ref().is_some_and(|j| j.id == id))
            .and_then(Option::take)
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.iter().all(Option::is_none)
    }

    /// Every live job, in place order.
    pub fn iter(&self) -> impl Iterator<Item = &Job<S>> {
        self.jobs.iter().flatten()
    }

    /// One reclaim round over the running jobs (ADR-238). `meter` is the allocator's reading;
    /// `pages` says how many frames a job's slot holds. Refused by name, with the table untouched
    /// and nothing allocated, when the meter is not under pressure; otherwise the reclaimer ranks
    /// the jobs (forest tier, then largest footprint, then oldest) and the chosen ones are taken
    /// out of the table and handed back, for the caller to give their frames back and report.
    pub fn reclaim(
        &mut self,
        reclaimer: &mut Reclaimer,
        meter: MemoryMeter,
        pages: impl Fn(&S) -> u64,
    ) -> Result<(ReclaimOutcome, Vec<Job<S>>), ReclaimRefusal> {
        // Asked after every slice: a machine that is not short is answered here, before anything
        // is built or counted, so the idle loop's common case costs one comparison.
        if !meter.under_pressure() {
            return Err(ReclaimRefusal::NotUnderPressure {
                free_pages: meter.free_pages,
                total_pages: meter.total_pages,
            });
        }
        let candidates: Vec<Candidate> = self
            .iter()
            .map(|j| Candidate {
                task: TaskId(j.id as u64),
                // A tag naming the job; the jobs are taken out by id, never by owner.
                owner: Owner::address_space(j.id % 64).unwrap_or(Owner::KERNEL),
                footprint_pages: pages(&j.slot),
                // Every background program is admitted at the console's one priority.
                priority: Priority(5),
                submitted_secs: j.admission.submitted_secs,
                protected: false,
                features: j.admission.features,
            })
            .collect();
        let mut ops = TakeOps {
            jobs: self,
            pages: &pages,
            taken: Vec::new(),
        };
        let outcome = reclaimer.reclaim(meter, &candidates, &mut ops)?;
        Ok((outcome, ops.taken))
    }
}

/// The reclaimer's execution seam over the job table: evicting a job takes it out.
struct TakeOps<'j, S, F> {
    jobs: &'j mut Jobs<S>,
    pages: &'j F,
    taken: Vec<Job<S>>,
}

impl<S, F: Fn(&S) -> u64> ReclaimOps for TakeOps<'_, S, F> {
    fn evict(&mut self, task: TaskId, _owner: Owner) -> u64 {
        match self.jobs.take(task.0 as u32) {
            Some(job) => {
                let n = (self.pages)(&job.slot);
                self.taken.push(job);
                n
            }
            None => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[test]
    fn only_a_program_that_waits_in_an_attended_run_outlives_its_budgets() {
        let spinner = Nap::default();
        assert!(spinner.abandoned(true, true) && spinner.abandoned(false, true));
        assert!(!spinner.abandoned(true, false) && !spinner.abandoned(false, false));
        let mut waiter = Nap::default();
        waiter.sleep(0, 1);
        assert!(!waiter.abandoned(true, true), "slices or returns spent");
        assert!(waiter.abandoned(false, true), "no operator: bounded");
        waiter.sleep(0, RUN_SLEEP_BUDGET_NS);
        assert!(!waiter.abandoned(true, false), "sleep budget spent");
        assert!(waiter.abandoned(false, false));
    }

    #[test]
    fn jobs_take_turns_in_place_order_and_a_taken_one_leaves() {
        let mut t: Jobs<u8> = Jobs::new();
        let a = t.add("a", 10, Admission::NONE).unwrap();
        let b = t.add("b", 20, Admission::NONE).unwrap();
        let c = t.add("c", 30, Admission::NONE).unwrap();
        assert_eq!((a, b, c), (1, 2, 3));
        let turns: Vec<u32> = (0..6).map(|_| t.next_turn(0).unwrap().id).collect();
        assert_eq!(turns, [1, 2, 3, 1, 2, 3]);
        assert_eq!(t.take(b).map(|j| j.slot), Some(20));
        let turns: Vec<u32> = (0..4).map(|_| t.next_turn(0).unwrap().id).collect();
        assert_eq!(turns, [1, 3, 1, 3]);
        assert!(t.take(b).is_none());
    }

    #[test]
    fn turns_follow_weights_exactly_and_nobody_starves() {
        let mut t: Jobs<u8> = Jobs::new();
        let a = t.add("a", 0, Admission::NONE).unwrap();
        let b = t.add("b", 0, Admission::NONE).unwrap();
        let c = t.add("c", 0, Admission::NONE).unwrap();
        assert_eq!(t.set_weight(a, 1), Ok(DEFAULT_WEIGHT));
        t.set_weight(b, 2).unwrap();
        t.set_weight(c, 4).unwrap();
        let mut n = [0u32; 4];
        for _ in 0..700 {
            n[t.next_turn(0).unwrap().id as usize] += 1;
        }
        assert_eq!(&n[1..], [100, 200, 400]);
        assert_eq!(t.set_weight(a, 0), Err(Some(1)));
        assert_eq!(t.set_weight(a, MAX_WEIGHT + 1), Err(Some(1)));
        assert_eq!(t.set_weight(99, 2), Err(None));
    }

    #[test]
    fn a_late_job_starts_at_the_present_and_equal_passes_go_low_risk_first() {
        let mut t: Jobs<u8> = Jobs::new();
        let old = t.add("old", 0, Admission::NONE).unwrap();
        for _ in 0..50 {
            t.next_turn(0);
        }
        let elevated = Admission {
            verdict: Some(Verdict::Elevated),
            ..Admission::NONE
        };
        let low = Admission {
            verdict: Some(Verdict::Low),
            ..Admission::NONE
        };
        let e = t.add("e", 0, elevated).unwrap();
        let l = t.add("l", 0, low).unwrap();
        // The newcomers start where the old job is now, not at zero: they do not get 50 turns in
        // a row. Among the three equal passes the Low verdict goes first, Elevated last.
        let turns: Vec<u32> = (0..6).map(|_| t.next_turn(0).unwrap().id).collect();
        assert_eq!(turns, [l, old, e, l, old, e]);
    }

    #[test]
    fn a_sleeper_gets_no_turn_before_its_time_and_saves_none_up() {
        let mut t: Jobs<u8> = Jobs::new();
        let a = t.add("a", 0, Admission::NONE).unwrap();
        let b = t.add("b", 0, Admission::NONE).unwrap();
        t.next_turn(0).unwrap().wake_ns = 100;
        assert_eq!(t.earliest_wake(0), None);
        for _ in 0..50 {
            assert_eq!(t.next_turn(99).unwrap().id, b);
        }
        // A newcomer starts at the present, not at the sleeper's old pass.
        let c = t.add("c", 0, Admission::NONE).unwrap();
        // Awake again, `a` is at the present: one turn ahead at most, not 50 in a row.
        let turns: Vec<u32> = (0..6).map(|_| t.next_turn(100).unwrap().id).collect();
        assert_eq!(turns, [a, c, a, b, c, a]);
        t.take(b);
        t.take(c);
        t.next_turn(100).unwrap().wake_ns = 300;
        assert!(t.next_turn(299).is_none());
        // Weight and reclaim treat a sleeper like any job.
        assert_eq!(t.set_weight(a, 2), Ok(DEFAULT_WEIGHT));
        let mut r = Reclaimer::without_model();
        let mut asleep: Jobs<u64> = Jobs::new();
        asleep.add("z", 500, Admission::NONE).unwrap();
        asleep.next_turn(0).unwrap().wake_ns = u64::MAX;
        assert_eq!(asleep.reclaim(&mut r, meter(0), |s| *s).unwrap().1.len(), 1);
        assert_eq!(t.earliest_wake(299), Some(300));
        assert_eq!(t.earliest_wake(300), None);
        t.take(a);
        assert_eq!(t.earliest_wake(0), None);
    }

    #[test]
    fn a_nap_is_cut_to_the_maximum_and_counted_against_a_run() {
        let mut n = Nap::default();
        n.sleep(u64::MAX - 5, 10);
        assert_eq!(n.wake_ns, u64::MAX);
        n.sleep(7, RUN_SLEEP_BUDGET_NS - 10);
        assert!(!n.over_run_budget());
        n.sleep(7, 1);
        assert!(n.over_run_budget());
        n.sleep(7, u64::MAX);
        assert_eq!(n.wake_ns, 7 + MAX_SLEEP_NS);
    }

    #[test]
    fn a_blocking_run_waits_only_when_every_program_sleeps() {
        use core::cell::Cell;
        let mut policy = PriorityScheduler::default();
        let mut naps = [Nap::default(); 2];
        policy.admit(TaskId(0), Priority(5));
        policy.admit(TaskId(1), Priority(5));
        let clock = Cell::new(1);
        let mut waits = 0;
        let mut next = |p: &mut PriorityScheduler, naps: &mut [Nap; 2]| {
            next_awake(
                p,
                naps,
                |n| n,
                || clock.get(),
                || {
                    waits += 1;
                    clock.set(clock.get() + 1);
                },
                || false,
            )
        };
        assert_eq!(next(&mut policy, &mut naps), Some(TaskId(0)));
        naps[0].sleep(1, 10);
        policy.suspend(TaskId(0));
        assert_eq!(next(&mut policy, &mut naps), Some(TaskId(1)));
        assert_eq!(next(&mut policy, &mut naps), Some(TaskId(1)));
        policy.finish(TaskId(1));
        assert_eq!(next(&mut policy, &mut naps), Some(TaskId(0)));
        assert_eq!(clock.get(), 11);
        policy.finish(TaskId(0));
        assert_eq!(next(&mut policy, &mut naps), None);
        assert_eq!(waits, 10);
    }

    #[test]
    fn a_stopped_run_stops_while_asleep_and_names_only_the_unfinished() {
        let mut policy = PriorityScheduler::default();
        let mut slots = [(Nap::default(), 0u32); 3];
        for i in 0..3 {
            policy.admit(TaskId(i), Priority(5));
        }
        policy.finish(TaskId(0));
        slots[1].0.sleep(1, 10);
        policy.suspend(TaskId(1));
        policy.suspend(TaskId(2));
        slots[2].0.sleep(1, 10);
        // Everything sleeps and the clock never moves: only `stop` ends the wait.
        let waits = core::cell::Cell::new(0);
        let got = next_awake(
            &mut policy,
            &mut slots,
            |s| &mut s.0,
            || 1,
            || waits.set(waits.get() + 1),
            || waits.get() == 3,
        );
        assert_eq!((got, waits.get()), (None, 3));
        end_unfinished(&policy, &mut slots, |s| s.1 += 1);
        assert_eq!([slots[0].1, slots[1].1, slots[2].1], [0, 1, 1]);
    }

    #[test]
    fn a_full_table_hands_the_slot_back_and_ids_are_never_reused() {
        let mut t: Jobs<u8> = Jobs::new();
        for i in 0..MAX_JOBS as u8 {
            t.add("x", i, Admission::NONE).unwrap();
        }
        assert_eq!(t.add("y", 99, Admission::NONE), Err(99));
        t.take(2).unwrap();
        assert_eq!(t.add("y", 99, Admission::NONE), Ok(MAX_JOBS as u32 + 1));
        let ids: Vec<u32> = t.iter().map(|j| j.id).collect();
        for id in ids {
            t.take(id);
        }
        assert!(t.is_empty());
        assert!(t.next_turn(0).is_none());
    }

    fn meter(free: u64) -> MemoryMeter {
        MemoryMeter {
            total_pages: 1000,
            free_pages: free,
        }
    }

    #[test]
    fn no_pressure_no_round_and_the_table_is_untouched() {
        let mut t: Jobs<u64> = Jobs::new();
        t.add("a", 40, Admission::NONE).unwrap();
        let mut r = Reclaimer::without_model();
        let got = t.reclaim(&mut r, meter(500), |s| *s);
        assert!(matches!(got, Err(ReclaimRefusal::NotUnderPressure { .. })));
        assert_eq!(t.iter().count(), 1);
        assert_eq!(r.ledger().evictions, 0);
    }

    #[test]
    fn pressure_takes_the_largest_job_first_until_the_need_is_met() {
        let mut t: Jobs<u64> = Jobs::new();
        let small = t.add("small", 30, Admission::NONE).unwrap();
        let big = t.add("big", 150, Admission::NONE).unwrap();
        let mid = t.add("mid", 60, Admission::NONE).unwrap();
        let mut r = Reclaimer::without_model();
        // 50 free of 1000: the need is back to twice the 10 % watermark, 200 - 50 = 150 frames.
        let (out, gone) = t.reclaim(&mut r, meter(50), |s| *s).unwrap();
        assert_eq!(out.need, 150);
        assert_eq!(out.frames_reclaimed, 150);
        assert_eq!(out.shortfall, 0);
        assert_eq!(gone.iter().map(|j| j.id).collect::<Vec<_>>(), [big]);
        let left: Vec<u32> = t.iter().map(|j| j.id).collect();
        assert_eq!(left, [small, mid]);
        assert_eq!(r.ledger().evictions, 1);
    }

    #[test]
    fn pressure_with_too_little_to_take_takes_everything_and_names_the_shortfall() {
        let mut t: Jobs<u64> = Jobs::new();
        t.add("a", 10, Admission::NONE).unwrap();
        t.add("b", 20, Admission::NONE).unwrap();
        let mut r = Reclaimer::without_model();
        let (out, gone) = t.reclaim(&mut r, meter(0), |s| *s).unwrap();
        assert_eq!(gone.len(), 2);
        assert_eq!(out.frames_reclaimed, 30);
        assert_eq!(out.shortfall, 200 - 30);
        assert!(t.is_empty());
        let empty = t.reclaim(&mut r, meter(0), |s| *s);
        assert!(matches!(
            empty,
            Err(ReclaimRefusal::NothingEvictable { .. })
        ));
    }

    #[test]
    fn a_name_is_kept_whole_or_cut_at_a_character() {
        assert_eq!(JobName::new("spin").as_str(), "spin");
        let long = "é".repeat(30); // 60 bytes
        let kept = JobName::new(&long);
        assert!(kept.as_str().len() <= crate::fs::MAX_NAME);
        assert!(long.starts_with(kept.as_str()));
    }
}
