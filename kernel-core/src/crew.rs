//! A crew of processors sharing one computation (ADR-283).
//!
//! The SMP suites prove the other processors exist and then parked them for good. This module is
//! what they do instead: each waits here for a job, and a job is a function run once for every
//! part `0..parts`, on whichever processors are free, the caller among them.
//!
//! The caller never NEEDS the crew. Parts are taken, not assigned, so a processor that is asleep,
//! slow to wake or gone before it took anything costs speed and not the answer: the caller takes
//! what nobody else took. Only a processor that dies inside a part it took can stop a job, and
//! that is reported ([`Hooks::stuck`]), because the part's result would be missing.
//!
//! The job is borrowed from the caller's stack, which is what makes sharing it allocate nothing.
//! That borrow is the one unsafe thing here and it has one rule: [`Crew::run`] does not return,
//! not even by unwinding, until no processor is inside the job and none can enter it.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::sync::SpinLock;

/// Most parts one job is cut into, so a caller can keep its per-part state in a fixed array.
pub const MAX_PARTS: usize = 16;
/// Looks an idle member takes at the crew before it sleeps. The products of one token follow each
/// other within microseconds; the wait between two prompts is an operator's.
const IDLE_LOOKS: usize = 20_000;
/// How long the caller waits for a part somebody took before it calls the crew stuck. Generous:
/// under an emulator a processor can lose its host thread for seconds.
const STUCK_NS: u64 = 60_000_000_000;
/// How long [`Crew::muster`] waits for every member to stand in one job at once.
const MUSTER_NS: u64 = 10_000_000_000;

/// What the crew needs from the machine.
pub struct Hooks {
    /// Wake every sleeping member. Waking one that is awake is harmless.
    pub wake: fn(),
    /// Sleep until woken, unless the condition already holds. A wake sent after the condition was
    /// looked at must still end the sleep. Returning early is harmless.
    pub sleep: fn(&dyn Fn() -> bool),
    pub now_ns: fn() -> u64,
    /// A member took a part and has not finished it in [`STUCK_NS`]. A kernel stops the machine
    /// here; if this returns, the caller goes on waiting, because the part still borrows its job.
    pub stuck: fn(),
}

type Job<'a> = dyn Fn(usize) + Sync + 'a;

struct Task {
    job: Option<&'static Job<'static>>,
    next: usize,
    parts: usize,
}

pub struct Crew {
    hooks: Hooks,
    /// Processors in [`Crew::serve`].
    members: AtomicUsize,
    asleep: AtomicUsize,
    /// Parts of the present job nobody has taken: what an idle member looks at, without the lock.
    open: AtomicUsize,
    /// Parts of the present job not finished.
    left: AtomicUsize,
    /// Parts members, not callers, have finished since the machine started.
    helped: AtomicUsize,
    task: SpinLock<Task>,
}

/// Counts a part finished however the job was left.
struct Finished<'a>(&'a Crew);

impl Drop for Finished<'_> {
    fn drop(&mut self) {
        self.0.left.fetch_sub(1, Ordering::Release);
    }
}

/// Ends the job however [`Crew::run`] is left: nothing more is taken, and what was taken is
/// waited for.
struct Ended<'a>(&'a Crew);

impl Drop for Ended<'_> {
    fn drop(&mut self) {
        let crew = self.0;
        {
            let mut task = crew.task.lock();
            let untaken = task.parts - task.next;
            task.next = task.parts;
            crew.open.store(0, Ordering::SeqCst);
            crew.left.fetch_sub(untaken, Ordering::Release);
        }
        let mut since = (crew.hooks.now_ns)();
        while crew.left.load(Ordering::Acquire) > 0 {
            let now = (crew.hooks.now_ns)();
            if now.saturating_sub(since) > STUCK_NS {
                (crew.hooks.stuck)();
                since = now;
            }
            core::hint::spin_loop();
        }
        crew.task.lock().job = None;
    }
}

impl Crew {
    pub const fn new(hooks: Hooks) -> Crew {
        Crew {
            hooks,
            members: AtomicUsize::new(0),
            asleep: AtomicUsize::new(0),
            open: AtomicUsize::new(0),
            left: AtomicUsize::new(0),
            helped: AtomicUsize::new(0),
            task: SpinLock::new(Task {
                job: None,
                next: 0,
                parts: 0,
            }),
        }
    }

    /// Processors that can work on one job at once: the members and the caller.
    pub fn processors(&self) -> usize {
        self.members.load(Ordering::SeqCst) + 1
    }

    /// Parts finished by members rather than callers so far.
    pub fn helped(&self) -> usize {
        self.helped.load(Ordering::SeqCst)
    }

    /// Take one part of the present job and do it. `false` if there is none to take. A member's part
    /// is counted before it is finished, so a caller back from [`Crew::run`] sees every one.
    fn take(&self, member: bool) -> bool {
        let (job, part) = {
            let mut task = self.task.lock();
            let Some(job) = task.job else { return false };
            if task.next == task.parts {
                return false;
            }
            let part = task.next;
            task.next += 1;
            self.open.store(task.parts - task.next, Ordering::SeqCst);
            (job, part)
        };
        let _finished = Finished(self);
        job(part);
        if member {
            self.helped.fetch_add(1, Ordering::SeqCst);
        }
        true
    }

    /// Run `job` once for every part in `0..parts`, across the crew, and return when all are done.
    /// A job started inside another, or while another caller's runs, is run by its caller alone.
    pub fn run(&self, parts: usize, job: &Job<'_>) {
        if parts > 1 && self.members.load(Ordering::SeqCst) > 0 {
            // SAFETY: only the lifetime changes. A member reaches the job only through `task`,
            // under its lock, and only while a part is untaken; `Ended` closes the job to new
            // takers, waits until every part taken is finished and clears it, before `run` is
            // left by return or by unwinding. So no use of `job` outlives its borrow.
            let job = unsafe { core::mem::transmute::<&Job<'_>, &'static Job<'static>>(job) };
            let mut task = self.task.lock();
            if task.job.is_none() {
                self.left.store(parts, Ordering::SeqCst);
                *task = Task {
                    job: Some(job),
                    next: 0,
                    parts,
                };
                self.open.store(parts, Ordering::SeqCst);
                drop(task);
                let _ended = Ended(self);
                // SeqCst on both sides: either this sees the sleeper, or the sleeper sees `open`.
                if self.asleep.load(Ordering::SeqCst) > 0 {
                    (self.hooks.wake)();
                }
                while self.take(false) {}
                return;
            }
        }
        (0..parts).for_each(job);
    }

    /// Be a member for as long as `stay` holds: do parts as they come, sleep while none do.
    pub fn serve(&self, stay: impl Fn() -> bool) {
        self.members.fetch_add(1, Ordering::SeqCst);
        let mut looks = 0;
        while stay() {
            if self.open.load(Ordering::Relaxed) > 0 {
                self.take(true);
                looks = 0;
            } else if looks < IDLE_LOOKS {
                looks += 1;
                core::hint::spin_loop();
            } else {
                self.asleep.fetch_add(1, Ordering::SeqCst);
                (self.hooks.sleep)(&|| self.open.load(Ordering::SeqCst) > 0);
                self.asleep.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.members.fetch_sub(1, Ordering::SeqCst);
    }

    /// Whether every processor the crew counts can stand in one job at the same moment. Each part
    /// waits for all the others, so one processor cannot do two of them. True of a crew of one.
    pub fn muster(&self) -> bool {
        let want = self.processors().min(MAX_PARTS);
        let present = AtomicUsize::new(0);
        let started = (self.hooks.now_ns)();
        self.run(want, &|_| {
            present.fetch_add(1, Ordering::SeqCst);
            while present.load(Ordering::SeqCst) < want {
                if (self.hooks.now_ns)().saturating_sub(started) > MUSTER_NS {
                    // Withdrawn, so that a part taken after the deadline does not complete the count.
                    present.fetch_sub(1, Ordering::SeqCst);
                    return;
                }
                core::hint::spin_loop();
            }
        });
        present.load(Ordering::SeqCst) == want
    }
}
