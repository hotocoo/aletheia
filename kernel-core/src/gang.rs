//! Running several user programs at once, one per processor (ADR-315, REQ-SMP-006).
//!
//! A round is: the processor that owns the scheduler picks up to one program per processor, each
//! processor runs its program in user mode until the first trap, and the owner then serves the
//! traps one at a time. Only user instructions run in parallel, so the kernel's "current program"
//! state keeps its single owner. The processors are the crew's (ADR-283): parts are taken, not
//! assigned, and [`Crew::run`] returns only when every part is finished, so a program's frames are
//! never freed while a processor is still in its address space.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::crew::{Crew, MAX_PARTS};
use crate::priosched::PriorityScheduler;
use crate::sched::TaskId;
use crate::sync::SpinLock;

/// How long a processor holding a program waits for the rest of the round to be taken, so that the
/// programs start together. A processor that does not answer costs this wait and not the run: the
/// others take what it left.
pub const ROUND_WAIT_NS: u64 = 100_000_000;

/// The programs of one round: `first`, already dispatched by `policy`, and up to `width - 1` more
/// that are ready. Each is suspended, so no program is picked twice; the caller resumes those
/// that are neither finished nor asleep.
pub fn pick(
    policy: &mut PriorityScheduler,
    first: TaskId,
    width: usize,
) -> ([TaskId; MAX_PARTS], usize) {
    let mut ids = [first; MAX_PARTS];
    let mut n = 1;
    if width <= 1 {
        return (ids, n);
    }
    policy.suspend(first);
    while n < width.min(MAX_PARTS) {
        let Some(id) = policy.schedule_next() else {
            break;
        };
        policy.suspend(id);
        ids[n] = id;
        n += 1;
    }
    (ids, n)
}

/// Run `each` once on every item of one round, across the crew. `true` if every item had been
/// taken before any began, which with more than one item means distinct processors. A crew smaller
/// than the round waits only for the processors it has.
pub fn run<T: Send>(
    crew: &Crew,
    now_ns: fn() -> u64,
    items: &[Option<SpinLock<T>>],
    each: &(dyn Fn(&mut T) + Sync),
) -> bool {
    let parts = items.len();
    let want = parts.min(crew.processors());
    let taken = AtomicUsize::new(0);
    let gave_up = AtomicUsize::new(0);
    let started = now_ns();
    crew.run(parts, &|i| {
        taken.fetch_add(1, Ordering::SeqCst);
        while taken.load(Ordering::SeqCst) < want {
            if now_ns().saturating_sub(started) > ROUND_WAIT_NS {
                gave_up.store(1, Ordering::SeqCst);
                break;
            }
            core::hint::spin_loop();
        }
        if let Some(item) = &items[i] {
            // Part `i` is taken once, so the lock is never contended: it is what lets a shared
            // job hand out `&mut`, and its acquire and release order the item between processors.
            each(&mut item.lock());
        }
    });
    want == parts && gave_up.load(Ordering::SeqCst) == 0
}
