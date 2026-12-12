//! The fields of the sectors below the top, made ahead by workers that would
//! otherwise wait at a level barrier (`barF`).
//!
//! A sweep goes down the levels of its sectors (by line count) with a barrier per
//! level. The fields of a sector depend only on the point's kinematics and the
//! sector, not on the solves above it, so they can be made at any time; at the top
//! level, a single sector makes its fields (mostly one serial elimination) while
//! every other worker waits.
//!
//! Scheduling: a worker of a rayon pool takes work from its own deque, then steals
//! from the deques of the other workers, and only then takes a job injected from
//! outside the pool. [`super::sweep`] installs the level loop first and then lets a
//! helper thread outside the pool inject one job per sector (most lines first): a
//! job runs only on a worker that has nothing else to do, and the tasks of the
//! levels always come first.
//!
//! A job makes the fields with the parallel loops of the fields unsplit
//! ([`super::fields::sequentially`]): it never waits for another job, so its worker
//! never runs a task of a level nested on top of it. A sector whose fields a job
//! is making waits for that job (on a condition variable), which runs on another
//! thread and makes progress; a sector whose job has not started takes it over.
//!
//! A job puts its fields where the sector finds them ([`super::SweepCache`]): in
//! memory with kept fields; else it hands the decoded fields to the sector while the
//! handed fields are below their budget (the sector takes them once, without a load
//! of its own), or writes the fields file when there is none yet. A job whose fields
//! are a file already, with no room to hand them over, is skipped. The fields are the
//! same whoever makes them, so the result of a sweep does not depend on the prefetch.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};

use super::fields::sequentially;

/// The state of the fields of one sector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    /// Its job has not started.
    Waiting,
    /// Its job is making the fields.
    Running,
    /// Its job is done, was skipped, or the sector took the fields over.
    Done,
}

/// The prefetch of one sweep: a slot per sector that a job may make the fields of.
pub(super) struct Prefetch {
    slots: Mutex<HashMap<u64, Slot>>,
    changed: Condvar,
    stop: AtomicBool,
}

impl Prefetch {
    /// Jobs for these sectors (masks of their lines).
    pub(super) fn new(masks: &[u64]) -> Self {
        Self {
            slots: Mutex::new(masks.iter().map(|&mask| (mask, Slot::Waiting)).collect()),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
        }
    }

    /// The job of one sector: `make` the fields (with the loops of the fields
    /// unsplit), unless the sector took them over, the sweep has ended, or `make`
    /// is not wanted. Whether it made them.
    pub(super) fn run(&self, mask: u64, make: impl FnOnce()) -> bool {
        {
            let mut slots = self.slots.lock().expect("prefetch");
            match slots.get_mut(&mask) {
                Some(slot) if *slot == Slot::Waiting => *slot = Slot::Running,
                _ => return false,
            }
        }
        let made = !self.stop.load(Ordering::Relaxed);
        if made {
            // An error is the sector's to see (it makes the fields again); a panic
            // must not take the helper thread down with it.
            let _ = catch_unwind(AssertUnwindSafe(|| sequentially(make)));
        }
        self.slots
            .lock()
            .expect("prefetch")
            .insert(mask, Slot::Done);
        self.changed.notify_all();
        made
    }

    /// Before a sector makes its fields: wait while its job makes them; a job that
    /// has not started will not run. Whether it waited.
    pub(super) fn claim(&self, mask: u64) -> bool {
        let mut slots = self.slots.lock().expect("prefetch");
        let mut waited = false;
        loop {
            match slots.get(&mask).copied() {
                Some(Slot::Running) => {
                    waited = true;
                    slots = self.changed.wait(slots).expect("prefetch");
                }
                Some(Slot::Waiting) => {
                    slots.insert(mask, Slot::Done);
                    return waited;
                }
                Some(Slot::Done) | None => return waited,
            }
        }
    }

    /// The sweep has ended: jobs that have not started return at once.
    pub(super) fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// A job runs once; a sector that claims first keeps the job from running, one
    /// that claims while the job runs waits for it; after the stop no job makes
    /// anything.
    #[test]
    fn jobs_run_once_and_sectors_wait_for_running_jobs() {
        let prefetch = Arc::new(Prefetch::new(&[1, 2, 3, 4]));
        let made = AtomicUsize::new(0);
        assert!(prefetch.run(1, || {
            made.fetch_add(1, Ordering::Relaxed);
        }));
        assert!(!prefetch.run(1, || unreachable!("twice")));
        assert!(!prefetch.claim(2));
        assert!(!prefetch.run(2, || unreachable!("claimed")));
        assert!(!prefetch.run(9, || unreachable!("no job")));
        // A sector that claims while the job of its fields runs waits for it.
        let (started, release) = (
            Arc::new(std::sync::Barrier::new(2)),
            Arc::new(Mutex::new(())),
        );
        let hold = release.lock().unwrap();
        let job = {
            let (prefetch, started, release) = (prefetch.clone(), started.clone(), release.clone());
            std::thread::spawn(move || {
                prefetch.run(3, || {
                    started.wait();
                    drop(release.lock().unwrap());
                })
            })
        };
        started.wait();
        let waiter = {
            let prefetch = prefetch.clone();
            std::thread::spawn(move || prefetch.claim(3))
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!waiter.is_finished());
        drop(hold);
        assert!(job.join().unwrap());
        assert!(waiter.join().unwrap());
        prefetch.stop();
        assert!(!prefetch.run(4, || unreachable!("stopped")));
        assert_eq!(made.load(Ordering::Relaxed), 1);
    }
}
