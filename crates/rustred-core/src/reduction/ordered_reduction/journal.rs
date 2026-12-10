//! par-merge: the forward pass of a recorded (modular) request with its
//! frontier merges on several threads and the sequential trace.
//!
//! The sequential scheduler pops the greatest pending key of the phase,
//! merges its children into the frontier and records every event in the
//! trace (`modular`): its slots come from a LIFO free list and its
//! coefficient references are numbered at their first occurrence, so the
//! trace is a function of the sequence of events. That sequence is fixed by
//! the request: within a phase the keys are popped in decreasing order (a
//! child always descends from its parent, so a key popped later is smaller),
//! the children of a step in their order, and every merge decision (a new
//! key, an addition, an exact cancellation) by the probe values of the sums
//! formed in that order.
//!
//! This mode computes the same sequence with the frontier split into hash
//! shards, one window of pops at a time:
//!
//! 1. A *window* is every pending key of the phase at or above a threshold
//!    `t` (about `window_keys` keys, taken from the shards in parallel),
//!    closed under same-phase descent above `t`: the steps of the closure are
//!    computed on the workers. Every key popped before the phase passes `t`
//!    is a window key, and every same-phase child at or above `t` of a window
//!    step is one.
//! 2. A serial pass over the window keys in decreasing order (A) decides
//!    which are popped (live at their turn) and merges the contributions into
//!    window keys (a small table). A contribution to any other key (below
//!    `t` or in a later phase) only joins the queue of its shard.
//! 3. The shards merge their queues in parallel (B), each in sequential
//!    order: the outcome of every contribution (new key, addition,
//!    cancellation) is decided on the same probe sums as sequentially.
//! 4. A serial pass (C) replays the events in sequential order with their
//!    outcomes: the recorder's ops, slots and interning, the step accounts
//!    and step-cache inserts of the adapter, the guards, every counter and
//!    observation, the terminal merges and the first error. The trace, the
//!    coefficient tables, the cache records and every counter are those of
//!    the sequential scheduler (and of the pipelined one, which records the
//!    same trace), for every thread count and window size.
//! 5. The shards store the slots of the keys this window admitted (D).
//!
//! Pass C of a window runs on the calling thread while a helper thread
//! prepares the next window of the phase (its roots and pass A), which reads
//! and pops only the shards. The closure of the window after it is computed
//! ahead by a speculation thread from its candidates: the first pending keys
//! of every shard below the threshold and the same-phase children of the
//! window steps below it, closed above the next threshold (the window size's
//! candidate, raised to every full shard's last one). Every key the shards
//! hold at or above that threshold when the window starts is then one of
//! them; a root that is not (never seen) is closed when its window starts.
//!
//! The decisions of A and B use the probe values of the shared coefficient
//! table, which the workers fill while computing the steps; the recorder
//! numbers the references in C. A coefficient that fails validation gets
//! zero probes there; C fails at its first occurrence, as the sequential
//! scheduler does, before any decision taken after it is used.
//!
//! Used for recorded arithmetics (`modular_polynomial`, `modular_sampled`,
//! `tadic`) on more than one thread with the pre-staged (p) tuning, without a
//! cross-checked arithmetic, adjoint tail or frontier statistics;
//! `RUSTRED_ORDERED_JOURNAL=off` keeps the pipelined path. With
//! `RUSTRED_RESUME_DIR` (memlow3, batch 3) the trace goes to the request
//! directory and the final state is saved when the walk has ended; a request
//! whose directory holds that final state is restored on the pipelined path
//! (the replay only). walk-resume-a: with a save setting
//! (`RUSTRED_RESUME_INPHASE_SECONDS`, `RUSTRED_RESUME_SECONDS`,
//! `RUSTRED_RESUME_STOP_FLAG`, see [`super::resume::JournalCadence`]) the
//! walk also saves the same state file at window boundaries inside a phase
//! (phase > 0) and at phase ends, and once, then stops, when the stop flag
//! exists; a state saved during the walk is restored by this pass (its
//! pending entries into the shards) and the walk continues from it, at any
//! thread count, window or shard count (the sequential scheduler continues
//! it too, and this pass continues the sequential scheduler's). Without a
//! save setting nothing changes. `RUSTRED_ORDERED_JOURNAL_WINDOW=n` sets the window size
//! (default: the scheduler's `window_keys`, 4,096, at every thread count;
//! see [`default_window_keys`]) and
//! `RUSTRED_ORDERED_JOURNAL_SHARDS=n` the shard count (default: the power of
//! two at or above 4 x threads, 16 to 256); neither changes a result. One
//! thread keeps the sequential scheduler (unchanged).
//!
//! Memory: the shards hold what one packed frontier holds (each interns its
//! own priorities); a window holds its steps (children with probe values and
//! coefficient ids), one outcome per contribution and the shard queues.
#![allow(clippy::type_complexity)]

use std::collections::BTreeMap;
use std::hash::BuildHasher;
use std::sync::OnceLock;
use std::time::Instant;

use hashbrown::HashTable;
use rayon::prelude::*;

use super::arithmetic::OrderedWeightArithmetic;
use super::frontier::{Child, ChildAction, FrontierKey, Packed};
use super::inspection::{
    OrderedFrontierEntry, OrderedPhaseBoundary, OrderedPhaseEvent, OrderedStateView,
};
use super::modular::{self, ModularRecorder, ModularWeight, Probe, ProbeField, SharedIntern};
use super::parallel::{
    ClosureBound, ClosureStep, OrderedStepper, Workers, at_or_above, layered_closure,
    layered_closure_bounded,
};
use super::{
    ConcurrentOrderedKernel, FrontierHash, Lifter, OrderedKernel, OrderedOutput, OrderedPosition,
    OrderedStep, OrderedWeights, Pending, RawOutput, Scheduled, TailOptions, check_descent,
    check_descent_parts, invariant, merge_terminal_contribution, modular_output,
    refuse_unaccepted_tadic, replace_monomials, tadic_targets,
};
use crate::algebra::Coefficient;
use crate::family::IntegralKey;
use crate::reduction::guard_union::GuardIndex;
use crate::reduction::{ReductionError, ReductionRequest, ReductionStatistics};
use crate::solver::CandidateOrderedReductionProgress;

/// `RUSTRED_ORDERED_JOURNAL=on|off` (par-merge; default on).
pub(crate) fn environment() -> Option<bool> {
    #[cfg(test)]
    if let Some(test) = TEST.with(std::cell::Cell::get) {
        return Some(test.0);
    }
    static ON: OnceLock<Option<bool>> = OnceLock::new();
    *ON.get_or_init(|| super::switch_environment("RUSTRED_ORDERED_JOURNAL"))
}

#[cfg(test)]
thread_local! {
    /// Tests: (on, window keys, shards) replace the environment on this
    /// thread (0: the default).
    pub(super) static TEST: std::cell::Cell<Option<(bool, usize, usize)>> =
        const { std::cell::Cell::new(None) };
}

/// Tests: window closures cut by their byte bound (this process).
#[cfg(test)]
pub(super) static TEST_CUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    /// Tests: the byte bound of the window closures on this thread
    /// (`Some(None)`: no bound; `None`: as the environment says).
    pub(super) static TEST_BOUND: std::cell::Cell<Option<Option<u64>>> =
        const { std::cell::Cell::new(None) };
    /// Tests: whether a bounded closure steps in priority order on this
    /// thread (`None`: as the environment says).
    pub(super) static TEST_ORDER: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// memlow2: a window closure's byte bound and its order.
#[derive(Clone, Copy, Debug)]
struct ClosureBudget {
    bytes: u64,
    /// The closure steps its keys greatest first (`close_window_ordered`).
    ordered: bool,
}

/// memlow2: the byte bound of a window's closure
/// (`RUSTRED_ORDERED_JOURNAL_WINDOW_BYTES=n`, 0 = none): a closure stops
/// growing when the records it holds (the children of its prepared steps,
/// their terminals and the window keys, by their sizes) reach it. Default:
/// an eighth of the job's memory (the smallest cgroup `memory.max` above this
/// process, else the host's memory). The window's key count
/// (`RUSTRED_ORDERED_JOURNAL_WINDOW`, 4,096) stays the upper cap of its
/// roots; the bound protects a job whose few roots close a huge window.
///
/// Under a bound set by `RUSTRED_ORDERED_JOURNAL_WINDOW_BYTES` the closure
/// steps its keys greatest first (each task steps the greatest key due when
/// it runs), so that a cut drops few prepared steps (L6d1 / d5 at 1 GiB:
/// +6 % / +1 % walk); under the default bound it keeps the work-stealing
/// closure, which costs nothing where it does not cut (the ordered one costs
/// ~9 % there) and drops the stepped keys below the cut where it does.
/// `RUSTRED_ORDERED_JOURNAL_CLOSURE_ORDER=ordered|steal` chooses either.
fn closure_budget() -> Option<ClosureBudget> {
    // The bound, and whether it was set explicitly.
    static BYTES: OnceLock<(Option<u64>, bool)> = OnceLock::new();
    let (bytes, explicit) =
        *BYTES.get_or_init(
            || match std::env::var("RUSTRED_ORDERED_JOURNAL_WINDOW_BYTES") {
                Ok(value) => (
                    value.trim().parse::<u64>().ok().filter(|&bytes| bytes > 0),
                    true,
                ),
                Err(_) => (job_memory().map(|bytes| bytes / 8), false),
            },
        );
    let ordered = {
        #[cfg(test)]
        let test = TEST_ORDER.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let test: Option<bool> = None;
        test.unwrap_or_else(|| {
            static ORDER: OnceLock<Option<bool>> = OnceLock::new();
            ORDER
                .get_or_init(|| {
                    match std::env::var("RUSTRED_ORDERED_JOURNAL_CLOSURE_ORDER").as_deref() {
                        Ok("steal") => Some(false),
                        Ok("ordered") => Some(true),
                        _ => None,
                    }
                })
                .unwrap_or(explicit)
        })
    };
    #[cfg(test)]
    if let Some(test) = TEST_BOUND.with(std::cell::Cell::get) {
        return test.map(|bytes| ClosureBudget { bytes, ordered });
    }
    bytes.map(|bytes| ClosureBudget { bytes, ordered })
}

/// The memory a job may use: the smallest `memory.max` of the cgroups above
/// this process (cgroup v2), else the host's `MemTotal`.
pub(crate) fn job_memory() -> Option<u64> {
    let host = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|line| line.starts_with("MemTotal:"))
                .and_then(|line| line.split_whitespace().nth(1)?.parse::<u64>().ok())
                .map(|kb| kb * 1024)
        });
    let mut limit = host;
    if let Some(path) = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("0::").map(str::to_owned))
        })
    {
        let mut dir = std::path::PathBuf::from(format!("/sys/fs/cgroup{path}"));
        loop {
            if let Some(bytes) = std::fs::read_to_string(dir.join("memory.max"))
                .ok()
                .and_then(|text| text.trim().parse::<u64>().ok())
            {
                limit = Some(limit.map_or(bytes, |limit| limit.min(bytes)));
            }
            if !dir.pop() || dir == std::path::Path::new("/sys/fs") {
                break;
            }
        }
    }
    limit
}

#[cfg(test)]
thread_local! {
    /// opcount1 (piece 8) tests: channel requests that ran the journaled
    /// pass on this thread.
    pub(super) static CHANNEL_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// memlow3 (batch 3) tests: requests that ran the journaled pass on this
    /// thread.
    pub(super) static RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn test_sizes() -> (usize, usize) {
    TEST.with(std::cell::Cell::get)
        .map_or((0, 0), |test| (test.1, test.2))
}

#[cfg(not(test))]
fn test_sizes() -> (usize, usize) {
    (0, 0)
}

fn usize_environment(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&value| value > 0)
}

/// Window keys per window: `RUSTRED_ORDERED_JOURNAL_WINDOW`, or
/// [`default_window_keys`] for the walk's thread count.
fn window_keys(fallback: usize, threads: usize) -> usize {
    if test_sizes().0 > 0 {
        return test_sizes().0;
    }
    static N: OnceLock<Option<usize>> = OnceLock::new();
    N.get_or_init(|| usize_environment("RUSTRED_ORDERED_JOURNAL_WINDOW"))
        .unwrap_or_else(|| default_window_keys(fallback, threads))
        .max(1)
}

/// The default window: the scheduler's `window_keys` (4,096) at every thread
/// count, chosen for memory. A window's closure (its steps, children and
/// coefficients) is held until the window is journaled, so the walk's peak
/// grows with the window while its time falls only a little: measured walk
/// only on the installed r4 tables (L6d1 / d5, 8 and 16 threads), 4,096
/// against 16,384 keys took the walk peak from 49-63 to 36-44 GiB for -1.4
/// to +5.4 % of walk time; 1,024 lowers it little more for +9 to +26 %. At
/// 32 threads the saving costs more time: 38.2 against 49.3 GiB for +11.3 %
/// (L6d1, 1,274 against 1,145 s).
/// Larger windows are for jobs with memory to spare
/// (`RUSTRED_ORDERED_JOURNAL_WINDOW`): 16,384 keys buy up to 5 % of walk
/// time at 8 or 16 threads and ~11 % at 32 threads for +11 to +19 GiB, and
/// 65,536 keys a further -8 % (L6d1) / -6.5 % (d5) at 16 threads for another
/// +9 / +12 GiB. The window size changes
/// neither the recorded program nor a result; the thread count is passed so
/// that a later per-thread choice stays here.
fn default_window_keys(fallback: usize, _threads: usize) -> usize {
    fallback
}

/// order1: the next window's threshold by selection (default) or, with
/// `RUSTRED_ORDERED_JOURNAL_SELECT=off`, by a full sort of the candidates.
/// Both give the same threshold and the same set of roots.
fn select_candidates() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("RUSTRED_ORDERED_JOURNAL_SELECT").as_deref(),
            Ok("off" | "0" | "false")
        )
    })
}

/// The next window's last key: the `window`-th distinct candidate in pop
/// order (decreasing (priority, key)), `None` without candidates; the
/// duplicates are removed from `candidates`. order1: by selection (`select`;
/// duplicates (one key from several parents: equal keys have equal
/// positions) dropped by hash, then the `window`-th selected in O(n)) or by
/// the full sort, which also leaves `candidates` in pop order. Both give the
/// same key and the same set of candidates; the roots' order is free (the
/// closure is a set and its keys are sorted).
fn window_threshold<K, P>(
    candidates: &mut Vec<(K, OrderedPosition<P>)>,
    window: usize,
    select: bool,
) -> Option<(K, OrderedPosition<P>)>
where
    K: Ord + std::hash::Hash + Clone + Send + Sync,
    P: Ord + Clone + Send + Sync,
{
    if select {
        dedup_by_hash(candidates);
        let last = window.min(candidates.len()).checked_sub(1)?;
        Some(
            candidates
                .select_nth_unstable_by(last, |a, b| {
                    (&b.1.priority, &b.0).cmp(&(&a.1.priority, &a.0))
                })
                .1
                .clone(),
        )
    } else {
        candidates
            .par_sort_unstable_by(|a, b| (&b.1.priority, &b.0).cmp(&(&a.1.priority, &a.0)));
        candidates.dedup_by(|a, b| a.0 == b.0);
        candidates
            .get(window.min(candidates.len()).checked_sub(1)?)
            .cloned()
    }
}

/// A window-local index as `u32`, checked (batch-2 review): the indices
/// count the candidates, keys, pops and child outcomes of one window, which
/// the frontier's slot limit (2^32 - 1 live slots) and the default closure
/// byte bound keep far below 2^32; past it the walk stops here, loudly,
/// instead of wrapping into another entry.
#[inline]
fn index32(at: usize, what: &str) -> u32 {
    u32::try_from(at)
        .unwrap_or_else(|_| panic!("journal: more than {} {what} in one window", u32::MAX))
}

/// order1: drop the later occurrences of every key (by frontier hash and
/// key equality), keeping the first; the order of the rest is kept.
fn dedup_by_hash<K: std::hash::Hash + Eq + Sync, V: Sync>(items: &mut Vec<(K, V)>) {
    let hashes: Vec<u64> = items
        .par_iter()
        .map(|(key, _)| FrontierHash::Fx.hash_one(key))
        .collect();
    let mut table: HashTable<u32> = HashTable::with_capacity(items.len());
    let mut keep = vec![false; items.len()];
    for (at, &hash) in hashes.iter().enumerate() {
        if table
            .find(hash, |&other| items[other as usize].0 == items[at].0)
            .is_none()
        {
            table.insert_unique(hash, index32(at, "candidates"), |&other| {
                hashes[other as usize]
            });
            keep[at] = true;
        }
    }
    let mut at = 0;
    items.retain(|_| {
        at += 1;
        keep[at - 1]
    });
}

/// Shard count: `RUSTRED_ORDERED_JOURNAL_SHARDS` (rounded up to a power of
/// two) or the power of two at or above `4 * threads`, within 16..=256.
fn shard_count(threads: usize) -> usize {
    if test_sizes().1 > 0 {
        return test_sizes().1.next_power_of_two();
    }
    static N: OnceLock<Option<usize>> = OnceLock::new();
    let wanted = N
        .get_or_init(|| usize_environment("RUSTRED_ORDERED_JOURNAL_SHARDS"))
        .unwrap_or_else(|| (4 * threads).clamp(16, 256));
    wanted.clamp(1, 1 << 12).next_power_of_two()
}

/// Whether this request runs the journaled forward pass.
/// `resume_saved`: the request's resume directory holds a state that only
/// the sequential and pipelined schedulers restore (memlow3, batch 3: a
/// resume directory without a state no longer keeps the journaled pass off;
/// walk-resume-a: a state saved during the walk is restored by this pass, so
/// only a final state, the replay's start, sets it).
pub(super) fn eligible<K: ConcurrentOrderedKernel>(
    kernel: &K,
    arithmetic: &OrderedWeightArithmetic,
    tail: &TailOptions,
    threads: usize,
    resume_saved: bool,
) -> bool {
    if threads < 2 || environment() == Some(false) {
        return false;
    }
    let Some((common, _)) = Lifter::of(*arithmetic) else {
        return false;
    };
    !common.cross_check_exact
        && !tail.enabled
        && tail.pipeline
        && tail.prestage
        && tail.hollow
        && tail.frontier.fx_hash
        && tail.frontier.mode != super::frontier::FrontierMode::Classic
        && !kernel.limits().diagnostics_enabled
        // opcount1 (piece 8): a channel request (grouped rows, channel
        // replay) records through the journaled pass too: `run` sets its
        // multi-input recorder up and logs every step's guards as the
        // sequential scheduler does, then replays the channels after the
        // pass has joined.
        && !resume_saved
        && std::env::var_os("RUSTRED_ORDERED_FRONTIER_MEMSTATS").is_none()
        && kernel.detached_stepper().is_some()
}

/// walk-resume-a: the stderr line of a journaled walk that saves its state
/// while it runs (`cadence`), printed once per process; `restored_default`:
/// the cadence of a restored walk without save settings (gate point 1).
fn cadence_note(cadence: &super::resume::JournalCadence, restored_default: bool) -> String {
    let every = |seconds: Option<f64>| {
        seconds.map_or_else(|| "never".to_owned(), |seconds| format!("every {seconds} s"))
    };
    let mut parts = vec![
        format!("inside a phase (phase > 0) {}", every(cadence.inphase_seconds)),
        format!("at phase ends {}", every(cadence.phase_end_seconds)),
    ];
    if let Some(keys) = cadence.inphase_keys {
        parts.push(format!("after every {keys} keys"));
    }
    if let Some(phase) = cadence.stop_after_phase {
        parts.push(format!("after phase {phase}, then stops"));
    }
    if let Some(flag) = &cadence.stop_flag {
        parts.push(format!("and once, then stops, when {} exists", flag.display()));
    }
    format!(
        "rustred resume: the journaled walk saves its state at window boundaries: {} (the final state as before){}",
        parts.join(", "),
        if restored_default {
            "; a walk restored from a state saved during the walk, without save settings, saves at phase ends \
             every RUSTRED_RESUME_SECONDS (default 1800 s), as the pipelined walk did"
        } else {
            ""
        }
    )
}

/// walk-resume-a: the saves of a journaled walk with a resume directory
/// (see [`super::resume::JournalCadence`]). A save inside a phase is made at
/// a window boundary: that window's pass C runs alone (no next window
/// prepared alongside), its step D stores the slots, the speculated closure
/// of the next window is joined and dropped; the shards then hold exactly
/// the sequential frontier after the window's last pop, every slot assigned
/// (checked), and the state is today's file, written as after phase - 1
/// through a sharded view of the pending entries. The next window is then
/// prepared from the shards (the path of a phase's first window): its
/// partition differs, the trace does not (see [`close_keys`]).
struct Saves {
    dir: std::path::PathBuf,
    cadence: super::resume::JournalCadence,
    last: Instant,
    /// Keys processed at the last save (`inphase_keys`).
    last_keys: usize,
    /// The last phase whose in-phase saves the kernel refused (said once).
    refused_phase: Option<usize>,
    /// The last phase in which a raised stop flag waits for the phase end
    /// (said once).
    flag_deferred: Option<usize>,
    #[cfg(test)]
    windows: usize,
}

/// What a window boundary does.
enum SaveAction {
    /// Save after this window; `stop: Some(why)`: then stop (a storage
    /// stop), even when no state was written unless `only_if_written`.
    Save {
        stop: Option<String>,
        only_if_written: bool,
    },
    /// Stop now without a state (none can be written in this phase; test
    /// stops only: the stop flag waits for the phase end).
    Stop(String),
}

impl Saves {
    /// The action at the start of a window of `phase` (`processed`: keys
    /// processed so far), or `None` (the usual window).
    fn at_window<K: OrderedKernel>(
        &mut self,
        kernel: &K,
        phase: usize,
        processed: usize,
    ) -> Option<SaveAction> {
        #[cfg(test)]
        {
            self.windows += 1;
            if let Some(flag) = &self.cadence.stop_flag
                && TEST_RAISE_FLAG_AT_WINDOW.with(std::cell::Cell::get) == Some(self.windows)
            {
                std::fs::write(flag, b"").expect("the test raises the stop flag");
            }
        }
        let flag = self.cadence.stop_flag.as_ref().filter(|flag| flag.exists());
        #[allow(unused_mut)]
        let mut test_stop: Option<String> = None;
        #[cfg(test)]
        if TEST_STOP_WINDOW.with(std::cell::Cell::get) == Some(self.windows) {
            test_stop = Some("stopped at a window boundary (test)".to_owned());
        }
        let due = flag.is_some()
            || test_stop.is_some()
            || self
                .cadence
                .inphase_seconds
                .is_some_and(|seconds| self.last.elapsed().as_secs_f64() >= seconds)
            || self.cadence.inphase_keys.is_some_and(|every| {
                processed / every > self.last_keys / every
            });
        if !due {
            return None;
        }
        let refusal = if phase == 0 {
            Some("a state records the last completed phase".to_owned())
        } else {
            kernel.inphase_save_refusal(phase)
        };
        match refusal {
            None => Some(
                match test_stop.or_else(|| flag.map(|flag| format!("stopped by the stop flag {}", flag.display()))) {
                    Some(stop) => SaveAction::Save {
                        stop: Some(stop),
                        only_if_written: false,
                    },
                    None => SaveAction::Save {
                        stop: self.cadence.stop_inphase.then(|| {
                            "stopped after a save inside a phase (RUSTRED_RESUME_STOP_INPHASE)".to_owned()
                        }),
                        only_if_written: true,
                    },
                },
            ),
            Some(reason) => {
                if self.refused_phase != Some(phase) {
                    eprintln!("rustred resume: no state inside phase {phase} ({reason})");
                    self.refused_phase = Some(phase);
                }
                if let Some(stop) = test_stop {
                    return Some(SaveAction::Stop(format!(
                        "{stop} under {} (no state inside phase {phase}: {reason}; the last state, if any, stays; \
                         restart to continue)",
                        self.dir.display()
                    )));
                }
                // Gate point 4: the stop flag waits for the end of this
                // phase, where the walk saves its state and stops.
                if let Some(flag) = flag
                    && self.flag_deferred != Some(phase)
                {
                    self.flag_deferred = Some(phase);
                    let end = if phase + 1 < kernel.phase_count() {
                        format!("stops at the end of phase {phase}, after saving its state there")
                    } else {
                        "ends with this last phase and saves its final state".to_owned()
                    };
                    eprintln!(
                        "rustred resume: the stop flag {} is raised inside phase {phase}, where no state can be \
                         written ({reason}): the walk {end}",
                        flag.display()
                    );
                }
                None
            }
        }
    }

    /// Whether to save after `phase` (not the last: the final state follows
    /// the walk), and `Some(why)` to stop then.
    fn at_phase_end(&self, phase: usize) -> Option<Option<String>> {
        if self.cadence.stop_after_phase == Some(phase) {
            return Some(Some("RUSTRED_RESUME_STOP_AFTER_PHASE".to_owned()));
        }
        if let Some(flag) = self.cadence.stop_flag.as_ref().filter(|flag| flag.exists()) {
            return Some(Some(format!("stopped by the stop flag {}", flag.display())));
        }
        self.cadence
            .phase_end_seconds
            .is_some_and(|seconds| self.last.elapsed().as_secs_f64() >= seconds)
            .then_some(None)
    }

    /// Write the state: after `completed` (`inside`: a save inside phase
    /// `completed + 1`), the pending entries those of `shards`. `Ok(true)`:
    /// the state was written; `Ok(false)`: none could be (said on stderr; the
    /// last state, if any, stays, and the next save waits a full interval).
    fn save<K: ConcurrentOrderedKernel>(
        &mut self,
        journal: &mut Journal<'_, K>,
        shards: &[Packed<K::Key, K::Priority, JWeight>],
        completed: usize,
        inside: bool,
    ) -> Result<bool, K::Error> {
        let started = Instant::now();
        // The clean instant: no pending weight still waits for its slot.
        let waiting = shards
            .iter()
            .flat_map(Packed::live)
            .filter(|(_, weight)| !matches!(weight.slot(), SlotRef::Slot(_)))
            .count();
        if waiting > 0 {
            return Err(invariant("a journaled save found a pending weight without its slot").into());
        }
        let table = super::frontier::PendingTable::sharded(shards);
        let Journal {
            kernel,
            weights,
            nonzero_conditions,
            output,
            frontier_keys,
            progress,
            ..
        } = journal;
        let kernel = &**kernel;
        // Tests: a refused save writes nothing ([`TEST_SAVE_FAILS`]).
        let saved = if save_refused_by_test() {
            Err("a refused save (test)".to_owned())
        } else {
            super::resume_save_with(
                kernel,
                &mut **weights,
                nonzero_conditions,
                |weights, w| {
                    let table = table.ok_or_else(|| {
                        "the shards hold more than u32::MAX slots (no state handles)".to_owned()
                    })?;
                    super::write_pending(
                        &table,
                        *frontier_keys,
                        K::tail_encode_stored,
                        |encoded| kernel.tail_key(encoded).is_some(),
                        |weight: &JWeight, w| {
                            let SlotRef::Slot(slot) = weight.slot() else {
                                unreachable!("every slot was checked above")
                            };
                            weights.resume_put_weight(&ModularWeight::layered(slot, weight.probe), w)
                        },
                        super::save_batch_keys(),
                        w,
                    )
                },
                output,
                completed,
                &self.dir.join("state.bin"),
            )
            .map_err(|failure| super::save_failed(&self.dir, completed + usize::from(inside), failure))?
        };
        let seconds = started.elapsed().as_secs_f64();
        // Gate point 3: a refused save backs off a full interval, as a
        // written one (it is not retried at every window).
        self.last = Instant::now();
        self.last_keys = progress.processed_keys;
        let wrote = saved.is_ok();
        #[cfg(test)]
        TEST_SAVES.with(|saves| saves.borrow_mut().push((completed, inside, wrote)));
        match saved {
            Ok(size) => {
                let place = if inside {
                    format!("INSIDE phase {} at a window boundary", completed + 1)
                } else {
                    format!("after phase {completed}")
                };
                eprintln!(
                    "rustred resume: state saved {place} of the journaled walk ({size} bytes, {} keys processed, {} \
                     pending keys, {seconds:.1} s)",
                    progress.processed_keys, frontier_keys
                );
            }
            Err(reason) => eprintln!(
                "rustred resume: NO state written {} phase {} ({reason}; the last state, if any, stays)",
                if inside { "inside" } else { "after" },
                completed + usize::from(inside)
            ),
        }
        Ok(wrote)
    }
}

/// walk-resume-a tests: every save on this thread is refused
/// ([`TEST_SAVE_FAILS`]); always `false` outside the tests.
fn save_refused_by_test() -> bool {
    #[cfg(test)]
    return TEST_SAVE_FAILS.with(std::cell::Cell::get);
    #[cfg(not(test))]
    false
}

#[cfg(test)]
thread_local! {
    /// walk-resume-a tests: stop after the n-th window of the next journaled
    /// walk with saves on this thread (counted from 1 in that process run,
    /// saving first when a state can be written).
    pub(super) static TEST_STOP_WINDOW: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    /// walk-resume-a tests: the phase of every window of the last journaled
    /// walk on this thread, in order.
    pub(super) static TEST_WINDOW_PHASES: std::cell::RefCell<Vec<usize>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// walk-resume-a tests (gate point 5): create the cadence's stop flag
    /// file at the start of the n-th window (counted as
    /// [`TEST_STOP_WINDOW`]), so the walk finds it raised by `exists`.
    pub(super) static TEST_RAISE_FLAG_AT_WINDOW: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    /// walk-resume-a tests (gate point 3): every save on this thread is
    /// refused (no state written).
    pub(super) static TEST_SAVE_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// walk-resume-a tests: every save of the journaled walks on this
    /// thread: (completed phase, inside the next phase, written).
    pub(super) static TEST_SAVES: std::cell::RefCell<Vec<(usize, bool, bool)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// walk-resume-a tests (gate point 1): the cadence of the last journaled
    /// walk with a resume directory on this thread (`None`: no saves).
    pub(super) static TEST_CADENCE_USED: std::cell::RefCell<Option<super::resume::JournalCadence>> =
        const { std::cell::RefCell::new(None) };
}

/// The trace slot of a pending weight: assigned, or still to be assigned by
/// the `New` event `index` of window `window` (the current or the previous
/// one, until step 5 of that window stored it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotRef {
    Slot(u32),
    Event { window: u32, index: u32 },
}

/// A pending weight: its probe values (merge decisions) and its slot.
/// walk1 W1 (c): the slot reference packed into one nonzero word, so the
/// weight is 24 bytes (and `Option<JWeight>` too) instead of 32.
#[derive(Clone, Copy)]
struct JWeight {
    probe: Probe,
    slot: PackedSlotRef,
}

impl JWeight {
    fn new(probe: Probe, slot: SlotRef) -> Self {
        Self {
            probe,
            slot: PackedSlotRef::new(slot),
        }
    }
    fn slot(&self) -> SlotRef {
        self.slot.get()
    }
    fn set_slot(&mut self, slot: SlotRef) {
        self.slot = PackedSlotRef::new(slot);
    }
}

/// walk1 W1 (c): a [`SlotRef`] in 8 bytes: bit 63 set for `Slot(slot)` (the
/// slot in bits 0-31), clear for `Event` (`window + 1` in bits 32-62, the
/// index in bits 0-31). Never zero, so `Option<JWeight>` needs no tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PackedSlotRef(std::num::NonZeroU64);

impl PackedSlotRef {
    const SLOT: u64 = 1 << 63;

    fn new(slot: SlotRef) -> Self {
        let word = match slot {
            SlotRef::Slot(slot) => Self::SLOT | u64::from(slot),
            SlotRef::Event { window, index } => {
                assert!(
                    window < (1 << 31) - 1,
                    "journal window number {window} beyond 31 bits"
                );
                ((u64::from(window) + 1) << 32) | u64::from(index)
            }
        };
        Self(std::num::NonZeroU64::new(word).expect("a packed slot reference is nonzero"))
    }

    fn get(self) -> SlotRef {
        let word = self.0.get();
        if word & Self::SLOT != 0 {
            SlotRef::Slot(word as u32)
        } else {
            SlotRef::Event {
                window: ((word >> 32) - 1) as u32,
                index: word as u32,
            }
        }
    }
}

/// One nonzero child of a prepared step. memlow2: its key is held packed
/// only (unpacked where needed: a tie with the threshold's priority, a
/// vacant frontier slot, the error path).
struct JChild<K: FrontierKey, P> {
    packed: K::Packed,
    hash: u64,
    position: Option<OrderedPosition<P>>,
    /// Shared-table id and probe values of its coefficient.
    id: u32,
    probe: Probe,
}

/// One terminal of a prepared step (zero coefficients included: the
/// sequential scheduler interns them before it skips them).
struct JTerminal {
    key: IntegralKey,
    id: u32,
    zero: bool,
}

/// A step prepared on its worker.
struct JStep<K: FrontierKey, P> {
    children: Vec<JChild<K, P>>,
    terminals: Vec<JTerminal>,
    conditions: Vec<Coefficient>,
}

/// What one contribution did, in sequential order.
#[derive(Debug)]
enum Outcome {
    New,
    Add(SlotRef),
    Cancel(SlotRef),
    /// The sequential scheduler fails at this contribution.
    Fail(ReductionError),
    /// A vacant key whose position the worker could not compute: the
    /// scheduler asks the kernel (and fails as the sequential one does).
    NeedsPosition,
}

/// The outcome of a child contribution: decided by the serial pass (window
/// keys), or the next result of a shard.
enum ChildOutcome {
    Inside(Outcome),
    Outside(u32),
}

/// One window key.
struct WinKey<K: FrontierKey, P, E, A> {
    key: K,
    packed: K::Packed,
    hash: u64,
    priority: P,
    /// Its pending weight during the serial pass (a root's comes from its
    /// shard).
    weight: Option<JWeight>,
    step: Option<Result<JStep<K, P>, E>>,
    account: Option<A>,
}

/// A popped window key: its index, its weight at its turn, the range of its
/// child outcomes, and whether the serial pass stopped in its step.
struct PopRecord {
    key: u32,
    weight: JWeight,
    outcomes: std::ops::Range<u32>,
}

/// A contribution queued for a shard.
struct Queued {
    event: u32,
    pop: u32,
    child: u32,
    probe: Probe,
}

/// A shard's result for one queued contribution.
struct ShardResult {
    event: u32,
    outcome: Outcome,
}

fn shard_of(hash: u64, shards: usize) -> usize {
    (hash.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as usize & (shards - 1)
}

/// Process-wide clocks of the journaled forward pass (`RUSTRED_PAR_STATS`).
#[derive(Default)]
struct Clocks {
    on: bool,
    select: f64,
    closure: f64,
    sort: f64,
    serial_a: f64,
    shards_b: f64,
    serial_c: f64,
    patch_d: f64,
    windows: u64,
    window_keys: u64,
    pops: u64,
    inside: u64,
    outside: u64,
    admit: f64,
    /// Wall seconds of pass C overlapped with the next window's preparation.
    overlap: f64,
    /// Pass C's sampled split (see `Journal::split`).
    c_split: [f64; 4],
}

impl Clocks {
    fn add_prepared<K: FrontierKey, P, E, A>(&mut self, prepared: &Prepared<K, P, E, A>) {
        self.select += prepared.seconds[0];
        self.closure += prepared.seconds[1];
        self.sort += prepared.seconds[2];
        self.serial_a += prepared.seconds[3];
        self.inside += prepared.inside;
        self.outside += prepared.outside;
    }

    fn lap(&self, started: &mut Option<Instant>) -> f64 {
        match started {
            Some(at) => {
                let now = Instant::now();
                let seconds = (now - *at).as_secs_f64();
                *at = now;
                seconds
            }
            None => 0.0,
        }
    }
}

/// The scheduler's view at a phase boundary (inspection): pending keys in
/// pop order, terminals, guards.
struct ShardedState<'a, K: OrderedKernel> {
    shards: &'a [Packed<K::Key, K::Priority, JWeight>],
    terminals: &'a BTreeMap<IntegralKey, ModularWeight>,
    nonzero_conditions: &'a [Coefficient],
    unpacked: std::cell::OnceCell<Vec<Scheduled<K::Key, K::Priority>>>,
}

impl<K: OrderedKernel> OrderedStateView for ShardedState<'_, K> {
    fn frontier(&self) -> Box<dyn Iterator<Item = OrderedFrontierEntry<'_>> + '_> {
        let unpacked = self.unpacked.get_or_init(|| {
            let mut all: Vec<Scheduled<K::Key, K::Priority>> = self
                .shards
                .iter()
                .flat_map(|shard| {
                    shard
                        .shard_iter()
                        .map(|(scheduled, _)| scheduled.into_owned())
                })
                .collect();
            // Pop order: earlier phases first, then the greatest key.
            all.sort_unstable_by(|a, b| b.cmp(a));
            all
        });
        Box::new(unpacked.iter().filter_map(|scheduled| {
            let (stage, integral) = K::key_view(&scheduled.key)?;
            Some(OrderedFrontierEntry {
                phase: scheduled.phase.0,
                stage,
                integral,
                weight: None,
            })
        }))
    }
    fn terminals(
        &self,
    ) -> Box<dyn ExactSizeIterator<Item = (&IntegralKey, Option<&Coefficient>)> + '_> {
        Box::new(self.terminals.keys().map(|key| (key, None)))
    }
    fn nonzero_conditions(&self) -> &[Coefficient] {
        self.nonzero_conditions
    }
}

fn inspect<K: OrderedKernel>(
    kernel: &mut K,
    boundary: OrderedPhaseBoundary,
    phase: usize,
    progress: &CandidateOrderedReductionProgress,
    shards: &[Packed<K::Key, K::Priority, JWeight>],
    terminals: &BTreeMap<IntegralKey, ModularWeight>,
    nonzero_conditions: &[Coefficient],
) -> Result<(), K::Error> {
    let state = ShardedState::<K> {
        shards,
        terminals,
        nonzero_conditions,
        unpacked: std::cell::OnceCell::new(),
    };
    kernel.inspect_phase(OrderedPhaseEvent::new(boundary, phase, *progress, &state))
}

/// Record the request with the journaled forward pass, then evaluate and
/// lift its terminals (as `run_modular` does for one recording).
#[allow(clippy::too_many_arguments)]
pub(super) fn run<K: ConcurrentOrderedKernel>(
    kernel: &mut K,
    request: &mut ReductionRequest,
    initial: BTreeMap<K::Key, Coefficient>,
    nonzero_conditions: Vec<Coefficient>,
    arithmetic: OrderedWeightArithmetic,
    work: &mut ReductionStatistics,
    workers: &Workers,
    window: usize,
    tail: TailOptions,
) -> Result<OrderedOutput, K::Error> {
    let (common, lifter) = Lifter::of(arithmetic).expect("modular arithmetic");
    refuse_unaccepted_tadic(&*kernel, &arithmetic)?;
    // A sampled shard (`RUSTRED_SAMPLED_SHARD`) continues only a final saved
    // state, which this pass never restores (walk-resume-a: it restores a
    // state saved during the walk, which a shard refuses): refused here,
    // before any walk.
    super::modular::sampled_shard_start(true, kernel.phase_count(), || {
        super::resume_request_dir(&*kernel, &initial, &nonzero_conditions)
    })?;
    let mut recorder = ModularRecorder::try_new(kernel.context(), kernel.limits(), common, lifter)?;
    recorder.set_modular_round(tail.modular_round);
    recorder.set_par_replay(tail.par_replay);
    recorder.set_prestage(true);
    // opcount1 (piece 8): a channel request (several inputs mixed into
    // `initial`) records once here and replays per channel at the end, as in
    // `run_modular`.
    let channels = match modular::channels::take::<K::Key>() {
        Some((channels, lambdas)) => Some(super::channel_plan(
            &mut recorder,
            &initial,
            &nonzero_conditions,
            channels,
            lambdas,
            tail.enabled,
        )?),
        None => None,
    };
    #[cfg(test)]
    if channels.is_some() {
        CHANNEL_RUNS.with(|runs| runs.set(runs.get() + 1));
    }
    #[cfg(test)]
    RUNS.with(|runs| runs.set(runs.get() + 1));
    // memlow3 (batch 3): with a resume directory the trace (and the
    // dictionary) go to the request directory as on the other schedulers
    // (bound before admission records anything); its final state is saved
    // when the walk has ended (below). A channel request is not resumable
    // (`resume_bind` declines it, as in `run_inner`; walk-resume-a: said on
    // stderr). walk-resume-a: a state saved during the walk (in the
    // directory) is restored here, its pending entries into the shards, and
    // the walk continues from it; with save settings the walk saves its
    // state while it runs ([`Saves`]).
    let shards = shard_count(workers.threads());
    let mut restored = None;
    let resume_dir = match super::resume_request_dir(&*kernel, &initial, &nonzero_conditions) {
        Some(dir) if channels.is_some() => {
            static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "rustred resume: a channel request is not resumable: its walk saves and restores no state ({})",
                    dir.display()
                );
            }
            None
        }
        Some(dir) if dir.join("state.bin").exists() => {
            let started = Instant::now();
            let mut sharded: Vec<Packed<K::Key, K::Priority, JWeight>> =
                (0..shards).map(|_| Packed::shard()).collect();
            let parts = super::resume_restore_with(
                kernel,
                &mut recorder,
                request,
                &dir,
                |entry| {
                    let super::PendingEntry::Entry(key, pending) = entry else {
                        return;
                    };
                    let packed = key.pack();
                    let hash = FrontierHash::Fx.hash_one(&packed);
                    sharded[shard_of(hash, shards)].shard_insert(
                        hash,
                        packed,
                        Pending {
                            position: pending.position,
                            weight: JWeight::new(
                                *pending.weight.probe(),
                                SlotRef::Slot(pending.weight.slot()),
                            ),
                        },
                    );
                },
            );
            match parts {
                Ok(parts) => {
                    eprintln!(
                        "rustred resume: continuing {} at phase {} on the journaled walk ({} pending keys, restored \
                         in {:.1} s)",
                        dir.display(),
                        parts.next_phase,
                        parts.progress.frontier_keys,
                        started.elapsed().as_secs_f64()
                    );
                    restored = Some((parts, sharded));
                    Some(dir)
                }
                // As in `run_inner`: a hard error that keeps the directory.
                Err(error) => {
                    let message = format!(
                        "resume refused for {}: {error} (state and trace kept; remove the directory to start this \
                         request afresh)",
                        dir.display()
                    );
                    eprintln!("rustred resume: {message}");
                    super::resume::storage_stop(&message);
                    return Err(modular::error(message).into());
                }
            }
        }
        Some(dir) => recorder
            .resume_bind(&dir, None)
            .map_err(|error| {
                super::resume::storage_stop(&format!(
                    "resume refused for {}: {error}",
                    dir.display()
                ));
                error
            })?
            .then_some(dir),
        None => None,
    };
    if resume_dir.is_none() {
        super::resume::stop_flag_inert(if channels.is_some() {
            "a channel request (not resumable: its walk saves no state)"
        } else {
            "a walk without a resume directory (no RUSTRED_RESUME_DIR, a tail, or a channel request)"
        });
    }
    // Gate point 1: a walk restored from a state saved during the walk,
    // without save settings, saves at phase ends every
    // RUSTRED_RESUME_SECONDS (default 1800 s), as the pipelined walk that
    // continued such a state before; an uninterrupted walk without settings
    // saves nothing while it runs, as before.
    let saves = resume_dir.as_ref().and_then(|dir| {
        let (cadence, restored_default) = match super::resume::JournalCadence::environment() {
            Some(cadence) => (cadence, false),
            None if restored.is_some() => (
                super::resume::JournalCadence {
                    phase_end_seconds: Some(super::resume::interval()),
                    ..Default::default()
                },
                true,
            ),
            None => return None,
        };
        static SAID: [std::sync::atomic::AtomicBool; 2] =
            [const { std::sync::atomic::AtomicBool::new(false) }; 2];
        if !SAID[usize::from(restored_default)].swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!("{}", cadence_note(&cadence, restored_default));
        }
        Some(Saves {
            dir: dir.clone(),
            cadence,
            last: Instant::now(),
            // The restored state is the last save (`inphase_keys`).
            last_keys: restored
                .as_ref()
                .map_or(0, |(parts, _)| parts.progress.processed_keys),
            refused_phase: None,
            flag_deferred: None,
            #[cfg(test)]
            windows: 0,
        })
    });
    #[cfg(test)]
    TEST_CADENCE_USED.with(|used| {
        *used.borrow_mut() = saves.as_ref().map(|saves| saves.cadence.clone());
    });
    // A final state is never sent here (`eligible`); if one were, the walk
    // has nothing left and its state is not written again.
    let restored_final = restored
        .as_ref()
        .is_some_and(|(parts, _)| parts.next_phase >= kernel.phase_count());
    let table = recorder
        .shared_intern()
        .ok_or_else(|| invariant("journaled forward pass without its coefficient table"))?;
    let composer = kernel.terminal_composer();
    let stepper = kernel
        .detached_stepper()
        .ok_or_else(|| invariant("journaled forward pass without a detached stepper"))?;
    // The stepper's one-time setup tasks run ahead on part of the workers,
    // as with the pipelined source (`warm_ahead`).
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let output = workers.in_place_scope(|scope| {
        super::parallel::warm_ahead(scope, workers, &stepper, &stop);
        let output = forward(
            kernel,
            &stepper,
            &mut recorder,
            &table,
            request,
            initial,
            nonzero_conditions,
            work,
            workers,
            window_keys(window, workers.threads()),
            shards,
            restored,
            saves,
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        output
    });
    // memlow1: what the workers hold for the steps (caches, handles on the
    // shared step memo, front caches of the shared table) is not read by the
    // replay; each worker drops its part now.
    workers.broadcast(|| {
        stepper.release_worker();
        super::modular::release_front();
    });
    drop(stepper);
    // memlow1: the shared coefficient table serves the forward pass only;
    // the recorder drops its own handle when it finishes (before the replay).
    drop(table);
    kernel.set_light(false);
    let output = output?;
    kernel.forward_finished();
    // memlow1 (review fix 1): every step task of this pass has joined (the
    // scope above has ended and the workers were released).
    kernel.forward_joined();
    // memlow3 (batch 3): the walk has ended: its final state is saved (after
    // the releases above: the save streams the dictionary while the walk's
    // shards and step memos are gone), so that a replay that stops restarts
    // as a replay only. The restart finds the state and restores it on the
    // pipelined path (`eligible`), which skips the walk; `modular_output`
    // keeps the replay's point store beside it and removes both at the end.
    if let Some(dir) = &resume_dir
        && !restored_final
        && let Some(last) = output.progress.total_phases.checked_sub(1)
    {
        match super::resume_save_final(
            &*kernel,
            &mut recorder,
            &output.nonzero_conditions,
            &output.terms,
            last,
            &dir.join("state.bin"),
        )
        .map_err(|failure| super::save_failed(dir, last, failure))?
        {
            Ok(size) => eprintln!(
                "rustred resume: final state of the journaled walk saved after phase {last} ({size} bytes): kept until \
                 the replay ends"
            ),
            // not a correctness issue: only the replay is then not resumable
            Err(reason) => eprintln!("rustred resume: no final state ({reason})"),
        }
    }
    // opcount1 (piece 8): a channel request replays its channels only now,
    // after the releases of `forward_finished` and `forward_joined` (shared
    // step memo, kernel memos where requested): the channel replays read the
    // recorder alone.
    if let Some(plan) = channels {
        let zero = kernel.context().zero();
        return super::channel_output(recorder, output, plan, &zero).map_err(Into::into);
    }
    let targets = tadic_targets(&*kernel, &arithmetic, &output)?;
    recorder.set_tadic_variants(kernel.tadic_variants());
    modular_output(recorder, output, composer.as_deref(), targets).map_err(Into::into)
}

/// One window prepared for its shard merges: its keys in pop order, the pops
/// and child outcomes of the serial pass A, and the shard queues.
struct Prepared<K: FrontierKey, P, E, A> {
    /// Window number (slot references of its `New` events carry it).
    window: u32,
    keys: Vec<WinKey<K, P, E, A>>,
    pops: Vec<PopRecord>,
    outcomes: Vec<ChildOutcome>,
    queues: Vec<Vec<Queued>>,
    /// Pass A stopped at a failure (pass C returns it).
    stopped: bool,
    /// Seconds of selection, closure, sort and pass A (`RUSTRED_PAR_STATS`).
    seconds: [f64; 4],
    inside: u64,
    outside: u64,
}

/// What the helper thread needs to prepare a window.
struct Preparer<'a, S: OrderedStepper> {
    workers: &'a Workers,
    stepper: &'a S,
    table: &'a SharedIntern,
    field: &'a ProbeField,
    phase: usize,
    total_phases: usize,
    per_shard: usize,
    /// Keys per window (the speculated next window's size).
    window_keys: usize,
    shard_count: usize,
    timed: bool,
    /// memlow2: the byte bound of a window's closure ([`closure_budget`]).
    closure_budget: Option<ClosureBudget>,
}

/// The keys of a window closure: the steps prepared, in pop order, without
/// weights, and the threshold they were closed above.
struct Closed<K: FrontierKey, P, E, A> {
    threshold: Scheduled<K, P>,
    keys: Vec<WinKey<K, P, E, A>>,
}

/// The candidates of the next window (keys below this window's threshold,
/// in pop order) and its threshold.
struct Speculation<K, P> {
    roots: Vec<(K, OrderedPosition<P>)>,
    threshold: Scheduled<K, P>,
}

/// The steps of `roots` and of their same-phase descendants at or above
/// `threshold`, prepared on the workers, as window keys in pop order
/// (weights unset).
///
/// memlow2: with a byte `budget` the closure stops growing when the records
/// its prepared steps hold reach it. The window is then cut: its threshold
/// becomes the greatest key that was due but not stepped (roots included),
/// which is stepped now, and the keys stepped below it are dropped. That
/// window is closed above its new threshold: a same-phase key above it
/// descends from a key above it (children are popped after their parent),
/// which was stepped, so the key was found, and as it is above every key
/// not stepped, it was stepped. Returns the keys and the new threshold
/// (`None`: not cut). A step's records do not depend on the threshold, so
/// the window's keys are those of any other partition: the trace is the same.
fn close_keys<S: OrderedStepper>(
    workers: &Workers,
    stepper: &S,
    table: &SharedIntern,
    roots: Vec<(S::Key, OrderedPosition<S::Priority>)>,
    threshold: &Scheduled<S::Key, S::Priority>,
    budget: Option<ClosureBudget>,
) -> (
    Vec<WinKey<S::Key, S::Priority, S::Error, S::Account>>,
    Option<Scheduled<S::Key, S::Priority>>,
)
where
    S::Key: FrontierKey,
{
    let bound = budget.map(|budget| ClosureBound::new(budget.ordered));
    let held = std::sync::atomic::AtomicU64::new(0);
    let child_bytes = std::mem::size_of::<JChild<S::Key, S::Priority>>() as u64;
    let terminal_bytes = std::mem::size_of::<JTerminal>() as u64;
    let key_bytes = std::mem::size_of::<WinKey<S::Key, S::Priority, S::Error, S::Account>>() as u64;
    let mut closure: Vec<
        ClosureStep<S::Key, S::Priority, JStep<S::Key, S::Priority>, S::Error, S::Account>,
    > = layered_closure_bounded(
        workers,
        stepper,
        roots,
        bound.as_ref(),
        |parent, _, step, found| {
            let prepared = prepare(stepper, table, parent, step, found, threshold);
            if let (Some(budget), Some(bound)) = (budget, &bound) {
                let bytes = prepared.children.len() as u64 * child_bytes
                    + prepared.terminals.len() as u64 * terminal_bytes
                    + key_bytes;
                if held.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed) + bytes
                    >= budget.bytes
                {
                    bound.stop();
                }
            }
            prepared
        },
    );
    let mut cut = None;
    if let Some(bound) = bound
        && bound.stopped()
        && let Some((key, position)) = bound
            .into_unstepped()
            .into_iter()
            .max_by(|a, b| (&a.1.priority, &a.0).cmp(&(&b.1.priority, &b.0)))
    {
        let new_threshold = Scheduled {
            phase: threshold.phase,
            priority: position.priority.clone(),
            key: key.clone(),
        };
        closure.retain(|step| at_or_above(&step.position, &step.key, &new_threshold));
        closure.extend(layered_closure(
            workers,
            stepper,
            vec![(key, position)],
            |parent, _, step, found| prepare(stepper, table, parent, step, found, &new_threshold),
        ));
        cut = Some(new_threshold);
        #[cfg(test)]
        TEST_CUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let keys = workers.install(|| {
        let mut keys: Vec<WinKey<S::Key, S::Priority, S::Error, S::Account>> = closure
            .into_par_iter()
            .map(|step| {
                let packed = step.key.pack();
                let hash = FrontierHash::Fx.hash_one(&packed);
                WinKey {
                    key: step.key,
                    packed,
                    hash,
                    priority: step.position.priority,
                    weight: None,
                    step: Some(step.result),
                    account: step.account,
                }
            })
            .collect();
        keys.par_sort_unstable_by(|a, b| (&b.priority, &b.key).cmp(&(&a.priority, &a.key)));
        keys
    });
    (keys, cut)
}

/// The window index of `keys` (by frontier hash and packed key).
fn window_index<K: FrontierKey, P, E, A>(keys: &[WinKey<K, P, E, A>]) -> HashTable<u32> {
    let mut index: HashTable<u32> = HashTable::with_capacity(keys.len());
    for (at, key) in keys.iter().enumerate() {
        index.insert_unique(key.hash, index32(at, "window keys"), |&i| {
            keys[i as usize].hash
        });
    }
    index
}

/// A window whose keys are known, before pass A.
struct Head<K: FrontierKey, P, E, A> {
    threshold: Scheduled<K, P>,
    keys: Vec<WinKey<K, P, E, A>>,
    index: HashTable<u32>,
    seconds: [f64; 4],
}

impl<S: OrderedStepper> Preparer<'_, S>
where
    S::Key: FrontierKey,
    S::Priority: std::hash::Hash,
{
    /// Steps 1 of the module docs for the next window of the phase: its
    /// threshold (the speculated one when `closed` is given, else the
    /// greatest of the shards' `per_shard`-th keys), its roots popped from the
    /// shards, its keys (the speculated closure, completed if a root is
    /// missing), and the candidates of the window after it; `None` when the
    /// phase has no live key left (its tombstones are then dropped).
    fn head(
        &self,
        shards: &mut [Packed<S::Key, S::Priority, JWeight>],
        closed: Option<Closed<S::Key, S::Priority, S::Error, S::Account>>,
    ) -> Option<(
        Head<S::Key, S::Priority, S::Error, S::Account>,
        Option<Speculation<S::Key, S::Priority>>,
    )> {
        let (phase, workers) = (self.phase, self.workers);
        let mut lap = self.timed.then(Instant::now);
        let mut seconds = [0.0; 4];
        let mut tick = |index: usize, lap: &mut Option<Instant>| {
            if let Some(at) = lap {
                let now = Instant::now();
                seconds[index] += (now - *at).as_secs_f64();
                *at = now;
            }
        };
        let (threshold, mut keys) = match closed {
            Some(closed) => (closed.threshold, Some(closed.keys)),
            None => {
                let per_shard = self.per_shard;
                let tops: Vec<Option<(usize, S::Priority, <S::Key as FrontierKey>::Packed)>> =
                    workers.install(|| {
                        shards
                            .par_iter()
                            .map(|shard| shard.kth_in_phase(phase, per_shard))
                            .collect()
                    });
                let Some((priority, packed)) = tops
                    .into_iter()
                    .flatten()
                    .map(|(_, priority, packed)| (priority, packed))
                    .max_by(|a, b| {
                        a.0.cmp(&b.0)
                            .then_with(|| <S::Key as FrontierKey>::cmp_packed(&a.1, &b.1))
                    })
                else {
                    // No live key left in the phase: drop its tombstones.
                    workers.install(|| {
                        shards
                            .par_iter_mut()
                            .for_each(|shard| shard.drain_phase(phase))
                    });
                    return None;
                };
                let threshold = Scheduled {
                    phase: std::cmp::Reverse(phase),
                    priority,
                    key: <S::Key as FrontierKey>::unpack(&packed),
                };
                match self.closure_budget {
                    None => (threshold, None),
                    // memlow2: under a byte bound the roots are closed before
                    // they are popped: a cut raises the threshold, and only the
                    // keys at or above it are popped below.
                    Some(budget) => {
                        let peeked: Vec<Vec<(S::Key, S::Priority)>> = workers.install(|| {
                            shards
                                .par_iter()
                                .map(|shard| shard.top_in_phase(phase, per_shard).0)
                                .collect()
                        });
                        let roots: Vec<(S::Key, OrderedPosition<S::Priority>)> = peeked
                            .into_iter()
                            .flatten()
                            .map(|(key, priority)| (key, OrderedPosition { phase, priority }))
                            .filter(|(key, position)| at_or_above(position, key, &threshold))
                            .collect();
                        let (keys, cut) = close_keys(
                            workers,
                            self.stepper,
                            self.table,
                            roots,
                            &threshold,
                            Some(budget),
                        );
                        (cut.unwrap_or(threshold), Some(keys))
                    }
                }
            }
        };
        let threshold_packed = threshold.key.pack();
        let threshold_priority = &threshold.priority;
        let roots: Vec<
            Vec<(
                Scheduled<S::Key, S::Priority>,
                <S::Key as FrontierKey>::Packed,
                JWeight,
            )>,
        > = workers.install(|| {
            shards
                .par_iter_mut()
                .map(|shard| shard.pop_at_or_above(phase, threshold_priority, &threshold_packed))
                .collect()
        });
        let roots: Vec<(
            Scheduled<S::Key, S::Priority>,
            <S::Key as FrontierKey>::Packed,
            JWeight,
        )> = roots.into_iter().flatten().collect();
        if roots.is_empty() && keys.is_some() {
            // The speculated window holds no pending key (its candidates
            // cancelled or were never admitted): take the exact threshold.
            let keys = keys.take();
            workers.install(move || drop(keys));
            return self.head(shards, None);
        }
        tick(0, &mut lap);
        let (stepper, table) = (self.stepper, self.table);
        let mut keys = match keys.take() {
            Some(keys) => keys,
            None => {
                close_keys(
                    workers,
                    stepper,
                    table,
                    roots
                        .iter()
                        .map(|(scheduled, _, _)| {
                            (
                                scheduled.key.clone(),
                                OrderedPosition {
                                    phase,
                                    priority: scheduled.priority.clone(),
                                },
                            )
                        })
                        .collect(),
                    &threshold,
                    None,
                )
                .0
            }
        };
        tick(1, &mut lap);
        // The roots' weights; a root the speculation did not close (never,
        // when its candidates covered the shards) is closed now.
        let mut index = window_index(&keys);
        let mut missing = Vec::new();
        for (scheduled, packed, weight) in roots {
            let hash = FrontierHash::Fx.hash_one(&packed);
            match index.find(hash, |&i| keys[i as usize].packed == packed) {
                Some(&at) => keys[at as usize].weight = Some(weight),
                None => missing.push((scheduled, weight)),
            }
        }
        if !missing.is_empty() {
            let extra = close_keys(
                workers,
                stepper,
                table,
                missing
                    .iter()
                    .map(|(scheduled, _)| {
                        (
                            scheduled.key.clone(),
                            OrderedPosition {
                                phase,
                                priority: scheduled.priority.clone(),
                            },
                        )
                    })
                    .collect(),
                &threshold,
                None,
            )
            .0;
            for key in extra {
                if index
                    .find(key.hash, |&i| keys[i as usize].packed == key.packed)
                    .is_none()
                {
                    keys.push(key);
                }
            }
            workers.install(|| {
                keys.par_sort_unstable_by(|a, b| (&b.priority, &b.key).cmp(&(&a.priority, &a.key)))
            });
            index = window_index(&keys);
            for (scheduled, weight) in missing {
                let packed = scheduled.key.pack();
                let hash = FrontierHash::Fx.hash_one(&packed);
                let at = *index
                    .find(hash, |&i| keys[i as usize].packed == packed)
                    .expect("a closed root is a window key");
                keys[at as usize].weight = Some(weight);
            }
        }
        // The candidates of the next window: the first `per_shard` pending
        // keys of every shard and the same-phase children below the
        // threshold of the window steps. The next threshold is the
        // `window`-th of them, raised to every full shard's last candidate:
        // every key the shards hold at or above it is then a candidate, and
        // every key the window inserts is a child.
        let per_shard = self.per_shard;
        let tops: Vec<(Vec<(S::Key, S::Priority)>, bool)> = workers.install(|| {
            shards
                .par_iter()
                .map(|shard| shard.top_in_phase(phase, per_shard))
                .collect()
        });
        let threshold_ref = &threshold;
        let threshold_packed = &threshold.key.pack();
        let steps: Vec<&JStep<S::Key, S::Priority>> = keys
            .iter()
            .filter_map(|key| match &key.step {
                Some(Ok(step)) => Some(step),
                _ => None,
            })
            .collect();
        let steps = &steps;
        let speculation = workers.install(|| {
            let mut candidates: Vec<(S::Key, OrderedPosition<S::Priority>)> = steps
                .par_iter()
                .flat_map_iter(|step| {
                    step.children.iter().filter_map(|child| {
                        let position = child.position.as_ref()?;
                        (position.phase == phase
                            && !packed_at_or_above(
                                position,
                                &child.packed,
                                threshold_ref,
                                threshold_packed,
                            ))
                        .then(|| (S::Key::unpack(&child.packed), position.clone()))
                    })
                })
                .collect();
            let mut bound: Option<(S::Priority, S::Key)> = None;
            for (top, full) in tops {
                if full && let Some((key, priority)) = top.last() {
                    if bound.as_ref().is_none_or(|(p, k)| (priority, key) > (p, k)) {
                        bound = Some((priority.clone(), key.clone()));
                    }
                }
                candidates.extend(
                    top.into_iter()
                        .map(|(key, priority)| (key, OrderedPosition { phase, priority })),
                );
            }
            let (last_key, last_position) =
                window_threshold(&mut candidates, self.window_keys, select_candidates())?;
            let mut next = (last_position.priority, last_key);
            if let Some(bound) = bound
                && (&bound.0, &bound.1) > (&next.0, &next.1)
            {
                next = bound;
            }
            candidates.retain(|(key, position)| (&position.priority, key) >= (&next.0, &next.1));
            Some(Speculation {
                roots: candidates,
                threshold: Scheduled {
                    phase: std::cmp::Reverse(phase),
                    priority: next.0,
                    key: next.1,
                },
            })
        });
        tick(2, &mut lap);
        Some((
            Head {
                threshold,
                keys,
                index,
                seconds,
            },
            speculation,
        ))
    }

    /// Pass A of a window (step 2 of the module docs).
    fn tail(
        &self,
        window: u32,
        head: Head<S::Key, S::Priority, S::Error, S::Account>,
    ) -> Prepared<S::Key, S::Priority, S::Error, S::Account> {
        let Head {
            threshold,
            mut keys,
            index,
            mut seconds,
        } = head;
        let started = self.timed.then(Instant::now);
        let phase = self.phase;
        let field = self.field;
        let total_phases = self.total_phases;
        let threshold_packed = threshold.key.pack();
        let mut pops: Vec<PopRecord> = Vec::new();
        let mut outcomes: Vec<ChildOutcome> = Vec::new();
        let mut queues: Vec<Vec<Queued>> = (0..self.shard_count).map(|_| Vec::new()).collect();
        let (mut stopped, mut inside_count, mut outside_count) = (false, 0u64, 0u64);
        for at in 0..keys.len() {
            let Some(weight) = keys[at].weight.take() else {
                continue;
            };
            let first = index32(outcomes.len(), "child outcomes");
            let pop = index32(pops.len(), "pops");
            let parent_probe = weight.probe;
            let step = match &keys[at].step {
                Some(Ok(step)) => step,
                // C fails at this step's absorb.
                _ => {
                    pops.push(PopRecord {
                        key: index32(at, "window keys"),
                        weight,
                        outcomes: first..first,
                    });
                    stopped = true;
                    break;
                }
            };
            // The decisions into window keys, applied after the step (it
            // borrows `keys`). The children of a step are distinct keys,
            // none of them the parent.
            let mut inside: Vec<(u32, Option<JWeight>)> = Vec::new();
            for (child_at, child) in step.children.iter().enumerate() {
                let event = index32(outcomes.len(), "child outcomes");
                let contribution = field.scale(&parent_probe, &child.probe);
                let in_window = child.position.as_ref().is_some_and(|position| {
                    packed_at_or_above(position, &child.packed, &threshold, &threshold_packed)
                });
                if !in_window {
                    let shard = shard_of(child.hash, self.shard_count);
                    queues[shard].push(Queued {
                        event,
                        pop,
                        child: index32(child_at, "children of one step"),
                        probe: contribution,
                    });
                    outcomes.push(ChildOutcome::Outside(shard as u32));
                    outside_count += 1;
                    continue;
                }
                inside_count += 1;
                let Some(&target) =
                    index.find(child.hash, |&i| keys[i as usize].packed == child.packed)
                else {
                    outcomes.push(ChildOutcome::Inside(Outcome::Fail(invariant(
                        "a journaled window child was not closed",
                    ))));
                    stopped = true;
                    break;
                };
                let destination = &keys[target as usize];
                let (outcome, after) = match destination.weight {
                    Some(mut existing) => {
                        // A pending key keeps the position certified at entry.
                        match check_descent_parts(
                            phase,
                            &destination.priority,
                            phase,
                            &keys[at].priority,
                            total_phases,
                        ) {
                            Err(error) => (Outcome::Fail(error), destination.weight),
                            Ok(()) => {
                                if field.add_is_zero(&mut existing.probe, &contribution) {
                                    (Outcome::Cancel(existing.slot()), None)
                                } else {
                                    (Outcome::Add(existing.slot()), Some(existing))
                                }
                            }
                        }
                    }
                    None => {
                        let position = child
                            .position
                            .as_ref()
                            .expect("in-window children have a position");
                        match check_descent(position, phase, &keys[at].priority, total_phases) {
                            Err(error) => (Outcome::Fail(error), None),
                            Ok(()) => (
                                Outcome::New,
                                Some(JWeight::new(
                                    contribution,
                                    SlotRef::Event {
                                        window,
                                        index: event,
                                    },
                                )),
                            ),
                        }
                    }
                };
                let failed = matches!(outcome, Outcome::Fail(_));
                outcomes.push(ChildOutcome::Inside(outcome));
                inside.push((target, after));
                if failed {
                    stopped = true;
                    break;
                }
            }
            pops.push(PopRecord {
                key: index32(at, "window keys"),
                weight,
                outcomes: first..index32(outcomes.len(), "child outcomes"),
            });
            for (target, after) in inside {
                keys[target as usize].weight = after;
            }
            if stopped {
                break;
            }
        }
        if let Some(started) = started {
            seconds[3] += started.elapsed().as_secs_f64();
        }
        Prepared {
            window,
            keys,
            pops,
            outcomes,
            queues,
            stopped,
            seconds,
            inside: inside_count,
            outside: outside_count,
        }
    }
}

/// The scheduler state pass C updates (the sequential journal).
struct Journal<'a, K: OrderedKernel> {
    kernel: &'a mut K,
    weights: &'a mut ModularRecorder,
    request: &'a mut ReductionRequest,
    work: &'a mut ReductionStatistics,
    progress: CandidateOrderedReductionProgress,
    guards: GuardIndex,
    nonzero_conditions: Vec<Coefficient>,
    output: BTreeMap<IntegralKey, ModularWeight>,
    frontier_keys: usize,
    placeholder: Coefficient,
    limits: crate::reduction::ReductionLimits,
    /// `RUSTRED_PAR_STATS`: pass C's split, sampled every 16th pop
    /// (observe + absorb, guards, children, terminals + end), and the pops.
    split: Option<([f64; 4], u64)>,
}

impl<K: ConcurrentOrderedKernel> Journal<'_, K> {
    /// Pass C of one window: every sequential effect in order. Returns the
    /// slots its `New` events received (by event index).
    fn window(
        &mut self,
        prepared: &mut Prepared<K::Key, K::Priority, K::Error, K::Account>,
        results: &mut [(Vec<ShardResult>, Vec<(u32, u32)>)],
        previous: (u32, &[u32]),
    ) -> Result<Vec<u32>, K::Error> {
        let Prepared {
            window,
            keys,
            pops,
            outcomes,
            stopped,
            ..
        } = prepared;
        let window = *window;
        let coalescing_limit = self
            .limits
            .diagnostic_limit(self.limits.max_coalescing_additions);
        let frame_limit = self.limits.diagnostic_limit(self.limits.max_pending_frames);
        let mut new_slots: Vec<u32> = vec![u32::MAX; outcomes.len()];
        let mut cursors = vec![0usize; results.len()];
        let resolve = |slot: SlotRef, new_slots: &[u32]| -> Result<u32, ReductionError> {
            let found = match slot {
                SlotRef::Slot(slot) => Some(slot),
                SlotRef::Event {
                    window: from,
                    index,
                } if from == window => new_slots.get(index as usize).copied(),
                SlotRef::Event {
                    window: from,
                    index,
                } if from == previous.0 => previous.1.get(index as usize).copied(),
                SlotRef::Event { .. } => None,
            };
            found
                .filter(|&slot| slot != u32::MAX)
                .ok_or_else(|| invariant("a journaled weight names an unassigned slot"))
        };
        let Self {
            kernel,
            weights,
            request,
            work,
            progress,
            guards,
            nonzero_conditions,
            output,
            frontier_keys,
            placeholder,
            limits,
            split,
        } = self;
        for record in pops.iter() {
            let mut timer = split.as_mut().and_then(|(_, pops)| {
                *pops += 1;
                (*pops % 16 == 0).then(Instant::now)
            });
            let mut lap = |at: usize, split: &mut Option<([f64; 4], u64)>| {
                if let (Some(started), Some((seconds, _))) = (timer.as_mut(), split.as_mut()) {
                    let now = Instant::now();
                    seconds[at] += 16.0 * (now - *started).as_secs_f64();
                    *started = now;
                }
            };
            let window_key = &mut keys[record.key as usize];
            let node_key = window_key.key.clone();
            request.release_pending_frame()?;
            replace_monomials(&mut progress.frontier_coefficient_monomials, 1, 0)?;
            *frontier_keys = frontier_keys
                .checked_sub(1)
                .ok_or_else(|| invariant("journaled frontier census underflow"))?;
            progress.frontier_keys = *frontier_keys;
            kernel.observe(progress, Some(&node_key))?;
            let account = window_key
                .account
                .take()
                .ok_or_else(|| invariant("a journaled step account was consumed twice"))?;
            kernel.absorb(&node_key, account, &mut **request, &mut **work)?;
            // The step stays in the window (freed on the workers with it).
            if matches!(window_key.step, Some(Err(_)))
                && let Some(Err(error)) = window_key.step.take()
            {
                return Err(error);
            }
            let Some(Ok(step)) = &window_key.step else {
                return Err(invariant("a journaled step was consumed twice").into());
            };
            lap(0, split);
            if weights.logs_step_guards() {
                // opcount1 (piece 8): a channel recording with per-channel
                // conditions logs the step's guard indices, in pop order, as
                // `run_inner` does.
                let mut indices = Vec::with_capacity(step.conditions.len());
                for condition in &step.conditions {
                    indices.push(guards.intern(nonzero_conditions, condition, |_| Ok(()))?);
                }
                weights.note_step_guards(&indices);
            } else {
                for condition in &step.conditions {
                    guards.intern(nonzero_conditions, condition, |_| Ok(()))?;
                }
            }
            lap(1, split);
            let parent_slot = resolve(record.weight.slot(), &new_slots)?;
            let parent = ModularWeight::layered(parent_slot, record.weight.probe);
            weights.begin_step(&parent)?;
            let range = record.outcomes.start as usize..record.outcomes.end as usize;
            for (offset, event) in range.enumerate() {
                let child = &step.children[offset];
                progress.emitted_terms = progress.emitted_terms.saturating_add(1);
                let outcome = match &mut outcomes[event] {
                    ChildOutcome::Inside(outcome) => {
                        std::mem::replace(outcome, Outcome::NeedsPosition)
                    }
                    ChildOutcome::Outside(shard) => {
                        let shard = *shard as usize;
                        let result = results[shard].0.get_mut(cursors[shard]).ok_or_else(|| {
                            invariant("a journaled contribution has no shard result")
                        })?;
                        if u32::try_from(event).ok() != Some(result.event) {
                            return Err(invariant("journaled shard results out of order").into());
                        }
                        cursors[shard] += 1;
                        std::mem::replace(&mut result.outcome, Outcome::NeedsPosition)
                    }
                };
                match outcome {
                    Outcome::Fail(error) => return Err(error.into()),
                    Outcome::NeedsPosition => {
                        kernel.position(&K::Key::unpack(&child.packed))?;
                        return Err(
                            invariant("a journaled child position differs on the workers").into(),
                        );
                    }
                    Outcome::New => {
                        let reference = weights.journal_ref(child.id)?;
                        request.retain_pending_frame(frame_limit)?;
                        let slot = weights.journal_new(reference)?;
                        new_slots[event] = slot;
                        replace_monomials(&mut progress.frontier_coefficient_monomials, 0, 1)?;
                        *frontier_keys += 1;
                    }
                    Outcome::Add(slot) => {
                        let reference = weights.journal_ref(child.id)?;
                        work.record_coalescing_additions(1);
                        request.record_coalescing_additions(1, coalescing_limit)?;
                        weights.journal_add(resolve(slot, &new_slots)?, reference);
                        replace_monomials(&mut progress.frontier_coefficient_monomials, 1, 1)?;
                        progress.merged_terms = progress.merged_terms.saturating_add(1);
                    }
                    Outcome::Cancel(slot) => {
                        let reference = weights.journal_ref(child.id)?;
                        work.record_coalescing_additions(1);
                        request.record_coalescing_additions(1, coalescing_limit)?;
                        let slot = resolve(slot, &new_slots)?;
                        weights.journal_add(slot, reference);
                        replace_monomials(&mut progress.frontier_coefficient_monomials, 1, 0)?;
                        weights.journal_cancel(slot);
                        request.release_pending_frame()?;
                        progress.cancelled_terms = progress.cancelled_terms.saturating_add(1);
                        *frontier_keys = frontier_keys
                            .checked_sub(1)
                            .ok_or_else(|| invariant("journaled frontier census underflow"))?;
                    }
                }
                progress.peak_frontier_keys = progress.peak_frontier_keys.max(*frontier_keys);
                progress.peak_frontier_coefficient_monomials = progress
                    .peak_frontier_coefficient_monomials
                    .max(progress.frontier_coefficient_monomials);
            }
            if (record.outcomes.end - record.outcomes.start) as usize != step.children.len() {
                // A stopped pass ends at a failing outcome (returned above).
                return Err(invariant("a journaled step lost its outcomes").into());
            }
            lap(2, split);
            for terminal in &step.terminals {
                let contribution = weights.scale_interned(
                    &parent,
                    placeholder,
                    None,
                    Some((terminal.id, terminal.zero)),
                )?;
                if weights.contribution_is_zero(&contribution) {
                    continue;
                }
                progress.emitted_terms = progress.emitted_terms.saturating_add(1);
                merge_terminal_contribution(
                    &mut **weights,
                    output,
                    progress,
                    &mut **work,
                    &mut **request,
                    *limits,
                    terminal.key.clone(),
                    contribution,
                )?;
            }
            weights.end_step(parent);
            if crate::propagator::cache_budget::key_boundary(false) {
                weights.release_handles();
            }
            progress.processed_keys = progress.processed_keys.saturating_add(1);
            progress.frontier_keys = *frontier_keys;
            progress.peak_frontier_keys = progress.peak_frontier_keys.max(*frontier_keys);
            progress.terminal_keys = output.len();
            kernel.observe(progress, Some(&node_key))?;
            lap(3, split);
        }
        if *stopped {
            return Err(invariant("the journaled serial pass stopped without an error").into());
        }
        Ok(new_slots)
    }

    fn inspect(
        &mut self,
        boundary: OrderedPhaseBoundary,
        phase: usize,
        shards: &[Packed<K::Key, K::Priority, JWeight>],
    ) -> Result<(), K::Error> {
        inspect(
            self.kernel,
            boundary,
            phase,
            &self.progress,
            shards,
            &self.output,
            &self.nonzero_conditions,
        )
    }
}

/// The forward pass (see the module docs).
#[allow(clippy::too_many_arguments)]
fn forward<K: ConcurrentOrderedKernel>(
    kernel: &mut K,
    stepper: &K::Detached,
    weights: &mut ModularRecorder,
    table: &SharedIntern,
    request: &mut ReductionRequest,
    initial: BTreeMap<K::Key, Coefficient>,
    mut nonzero_conditions: Vec<Coefficient>,
    work: &mut ReductionStatistics,
    workers: &Workers,
    window_keys: usize,
    shard_count: usize,
    restored: Option<(
        super::RestoredParts<ModularWeight>,
        Vec<Packed<K::Key, K::Priority, JWeight>>,
    )>,
    mut saves: Option<Saves>,
) -> Result<RawOutput<ModularWeight>, K::Error> {
    let limits = kernel.limits();
    let total_phases = kernel.phase_count();
    if total_phases > super::frontier::PACKED_PHASE_LIMIT {
        return Err(invariant("a journaled walk of more than 65,536 phases (the packed frontier keeps a phase in two bytes)").into());
    }
    let mut clocks = Clocks {
        on: super::parstats::enabled(),
        ..Default::default()
    };
    let started = clocks.on.then(Instant::now);
    let mut lap = started;
    let field = weights.probe_field();
    // walk-resume-a: a restored walk starts from its state (guards,
    // conditions, terminals, the pending entries in the shards) at its saved
    // phase + 1; a new one admits its inputs.
    let (guards, nonzero_conditions, mut shards, frontier_keys, progress, output, start_phase) =
        match restored {
            Some((parts, shards)) => {
                drop(initial);
                if shards.len() != shard_count {
                    return Err(invariant("a restored journaled walk with another shard count").into());
                }
                let super::RestoredParts {
                    guards,
                    nonzero_conditions,
                    output,
                    progress,
                    next_phase,
                } = parts;
                let keys = shards.iter().map(Packed::live_len).sum::<usize>();
                if keys != progress.frontier_keys {
                    return Err(invariant("a restored journaled walk lost pending keys").into());
                }
                (guards, nonzero_conditions, shards, keys, progress, output, next_phase)
            }
            None => {
                // Admission, exactly as `admit`: guards, then the nonzero inputs in key
                // order (position, pending frame, the recorder's `admit`).
                let mut guards = GuardIndex::new();
                let initial_conditions = std::mem::take(&mut nonzero_conditions);
                for condition in &initial_conditions {
                    guards.intern(&mut nonzero_conditions, condition, |_| Ok(()))?;
                }
                let mut progress = CandidateOrderedReductionProgress {
                    total_phases,
                    input_keys: initial.len(),
                    ..Default::default()
                };
                let mut shards: Vec<Packed<K::Key, K::Priority, JWeight>> =
                    (0..shard_count).map(|_| Packed::shard()).collect();
                let mut frontier_keys = 0usize;
                {
                    let mut admitted: Vec<
                        Vec<(
                            u64,
                            <K::Key as FrontierKey>::Packed,
                            Pending<K::Priority, JWeight>,
                        )>,
                    > = (0..shard_count).map(|_| Vec::new()).collect();
                    for (key, coefficient) in initial {
                        if coefficient.is_zero() {
                            continue;
                        }
                        let position = kernel.position(&key)?;
                        if position.phase >= total_phases {
                            return Err(
                                invariant("ordered entry phase is outside the frozen phase plan").into(),
                            );
                        }
                        request.retain_pending_frame(limits.diagnostic_limit(limits.max_pending_frames))?;
                        let weight = weights.admit(coefficient)?;
                        replace_monomials(
                            &mut progress.frontier_coefficient_monomials,
                            0,
                            weights.monomials(&weight)?,
                        )?;
                        let packed = key.pack();
                        let hash = FrontierHash::Fx.hash_one(&packed);
                        admitted[shard_of(hash, shard_count)].push((
                            hash,
                            packed,
                            Pending {
                                position,
                                weight: JWeight::new(*weight.probe(), SlotRef::Slot(weight.slot())),
                            },
                        ));
                        frontier_keys += 1;
                    }
                    workers.install(|| {
                        shards
                            .par_iter_mut()
                            .zip(admitted.into_par_iter())
                            .for_each(|(shard, entries)| {
                                for (hash, packed, pending) in entries {
                                    shard.shard_insert(hash, packed, pending);
                                }
                            })
                    });
                }
                progress.frontier_keys = frontier_keys;
                progress.peak_frontier_keys = frontier_keys;
                progress.peak_frontier_coefficient_monomials = progress.frontier_coefficient_monomials;
                kernel.observe(&progress, None)?;
                clocks.admit = clocks.lap(&mut lap);
                (guards, nonzero_conditions, shards, frontier_keys, progress, BTreeMap::new(), 0)
            }
        };
    let mut journal = Journal {
        placeholder: kernel.context().zero(),
        kernel,
        weights,
        request,
        work,
        progress,
        guards,
        nonzero_conditions,
        output,
        frontier_keys,
        limits,
        split: clocks.on.then_some(([0.0; 4], 0)),
    };
    #[cfg(test)]
    TEST_WINDOW_PHASES.with(|phases| phases.borrow_mut().clear());
    let per_shard = window_keys.div_ceil(shard_count).max(1);
    let mut phase_lines: Vec<(usize, u64, f64)> = Vec::new();
    let mut window = 0u32;
    // The slots of the previous window's `New` events (keys a prepared
    // window took from the shards before they were stored there).
    let mut previous: (u32, Vec<u32>) = (u32::MAX, Vec::new());
    for phase in start_phase..total_phases {
        let phase_started = clocks.on.then(Instant::now);
        let pops_before = clocks.pops;
        journal.weights.phase_started(phase);
        journal.inspect(OrderedPhaseBoundary::Started, phase, &shards)?;
        workers.install(|| {
            shards
                .par_iter_mut()
                .for_each(|shard| shard.enter_phase(phase))
        });
        let preparer = Preparer {
            workers,
            stepper,
            table,
            field: &field,
            phase,
            total_phases,
            per_shard,
            window_keys,
            shard_count,
            timed: clocks.on,
            closure_budget: closure_budget(),
        };
        // The windows of the phase. The closure of the window after next is
        // computed by a speculation thread from its candidates while the
        // next window is merged and this one is journaled.
        std::thread::scope(|outer| -> Result<(), K::Error> {
            let budget = preparer.closure_budget;
            let speculate = |speculation: Speculation<K::Key, K::Priority>| {
                let Speculation { roots, threshold } = speculation;
                std::thread::Builder::new()
                    .name("rustred-journal-speculate".into())
                    .spawn_scoped(outer, move || {
                        // memlow2: a cut closure carries its raised threshold.
                        let (keys, cut) = workers.captured(|| {
                            close_keys(workers, stepper, table, roots, &threshold, budget)
                        });
                        Closed {
                            threshold: cut.unwrap_or(threshold),
                            keys,
                        }
                    })
                    .expect("a journal speculation thread")
            };
            window = window.wrapping_add(1);
            let (mut current, mut pending) =
                match workers.captured(|| preparer.head(&mut shards, None)) {
                    None => (None, None),
                    Some((head, speculation)) => {
                        let pending = speculation.map(speculate);
                        (
                            Some(workers.captured(|| preparer.tail(window, head))),
                            pending,
                        )
                    }
                };
            clocks.lap(&mut lap);
            while let Some(mut prepared) = current {
                clocks.add_prepared(&prepared);
                #[cfg(test)]
                TEST_WINDOW_PHASES.with(|phases| phases.borrow_mut().push(phase));
                // walk-resume-a: a save (or a stop) due after this window.
                let action = match saves.as_mut() {
                    Some(saves) => saves.at_window(
                        &*journal.kernel,
                        phase,
                        journal.progress.processed_keys,
                    ),
                    None => None,
                };
                let save = match action {
                    None => None,
                    Some(SaveAction::Save {
                        stop,
                        only_if_written,
                    }) => Some((stop, only_if_written)),
                    Some(SaveAction::Stop(message)) => {
                        eprintln!("rustred resume: {message}");
                        super::resume::storage_stop(&message);
                        return Err(modular::error(message).into());
                    }
                };
                // 3. Shard merges B (each shard in sequential order), reading
                //    the prepared steps and priorities of the popped keys.
                let mut results: Vec<(Vec<ShardResult>, Vec<(u32, u32)>)> = {
                    let views: Vec<Option<(&JStep<K::Key, K::Priority>, &K::Priority)>> = prepared
                        .pops
                        .iter()
                        .map(|record| {
                            let key = &prepared.keys[record.key as usize];
                            match &key.step {
                                Some(Ok(step)) => Some((step, &key.priority)),
                                _ => None,
                            }
                        })
                        .collect();
                    let (views, field, window) = (&views, &field, prepared.window);
                    let queues = std::mem::take(&mut prepared.queues);
                    workers.install(|| {
                        shards
                            .par_iter_mut()
                            .zip(queues.into_par_iter())
                            .map(|(shard, queue)| {
                                merge_shard(shard, window, queue, views, field, phase, total_phases)
                            })
                            .collect()
                    })
                };
                clocks.shards_b += clocks.lap(&mut lap);
                let next_window = window.wrapping_add(1);
                if let (Some((stop, only_if_written)), Some(saves)) = (save, saves.as_mut()) {
                    // walk-resume-a: the window boundary of a save. Pass C
                    // alone, step 5, the speculated next closure joined and
                    // dropped: the shards hold the sequential frontier after
                    // this window's last pop, every slot assigned.
                    let new_slots = journal.window(
                        &mut prepared,
                        &mut results,
                        (previous.0, previous.1.as_slice()),
                    )?;
                    store_slots(workers, &mut shards, &mut results, &new_slots, prepared.window);
                    clocks.windows += 1;
                    clocks.window_keys += prepared.keys.len() as u64;
                    clocks.pops += prepared.pops.len() as u64;
                    previous = (prepared.window, new_slots);
                    if let Some(handle) = pending.take() {
                        let closed = match handle.join() {
                            Ok(closed) => closed,
                            Err(panic) => std::panic::resume_unwind(panic),
                        };
                        workers.install(move || drop(closed));
                    }
                    workers.install(move || drop((prepared, results)));
                    let wrote = saves.save(&mut journal, &shards, phase - 1, true)?;
                    if let Some(stop) = stop
                        && (wrote || !only_if_written)
                    {
                        // Gate point 3: a stop after a refused save says so.
                        let message = if wrote {
                            format!(
                                "{stop} under {} (state saved inside phase {phase}; restart to continue)",
                                saves.dir.display()
                            )
                        } else {
                            format!(
                                "{stop} under {} (NO state written inside phase {phase}: the save was refused, see \
                                 above; the last state, if any, stays; restart to continue)",
                                saves.dir.display()
                            )
                        };
                        eprintln!("rustred resume: {message}");
                        super::resume::storage_stop(&message);
                        return Err(modular::error(message).into());
                    }
                    // The next window from the shards, as a phase's first.
                    window = next_window;
                    (current, pending) = match workers.captured(|| preparer.head(&mut shards, None)) {
                        None => (None, None),
                        Some((head, speculation)) => {
                            let pending = speculation.map(speculate);
                            (
                                Some(workers.captured(|| preparer.tail(window, head))),
                                pending,
                            )
                        }
                    };
                    clocks.patch_d += clocks.lap(&mut lap);
                    continue;
                }
                // 4. Pass C of this window on this thread, while a helper
                //    thread prepares the next window of the phase (its roots
                //    from the shards, its speculated or computed closure,
                //    the next speculation, pass A): it reads and pops only
                //    the shards, which pass C does not touch. Keys it takes
                //    before step 5 stored their slots carry this window's
                //    `New` events (`previous`).
                let speculate = &speculate;
                let (journaled, next, c_seconds) = std::thread::scope(|scope| {
                    let shards = &mut shards;
                    let preparer = &preparer;
                    let pending = pending.take();
                    let helper = std::thread::Builder::new()
                        .name("rustred-journal-prepare".into())
                        .spawn_scoped(scope, move || {
                            let closed = pending.map(|handle| match handle.join() {
                                Ok(closed) => closed,
                                Err(panic) => std::panic::resume_unwind(panic),
                            });
                            workers.captured(|| match preparer.head(shards, closed) {
                                None => (None, None),
                                Some((head, speculation)) => {
                                    let pending = speculation.map(speculate);
                                    (Some(preparer.tail(next_window, head)), pending)
                                }
                            })
                        })
                        .expect("a journal preparation thread");
                    let c_started = Instant::now();
                    let journaled = journal.window(
                        &mut prepared,
                        &mut results,
                        (previous.0, previous.1.as_slice()),
                    );
                    let c_seconds = c_started.elapsed().as_secs_f64();
                    let next = match helper.join() {
                        Ok(next) => next,
                        Err(panic) => std::panic::resume_unwind(panic),
                    };
                    (journaled, next, c_seconds)
                });
                let new_slots = journaled?;
                clocks.serial_c += c_seconds;
                clocks.overlap += clocks.lap(&mut lap);
                // 5. The shards store the slots of the keys they admitted.
                let this_window = prepared.window;
                store_slots(workers, &mut shards, &mut results, &new_slots, this_window);
                clocks.windows += 1;
                clocks.window_keys += prepared.keys.len() as u64;
                clocks.pops += prepared.pops.len() as u64;
                // The window's steps and outcomes are freed on a thread of
                // their own while the next window runs (the phase's scope
                // joins it).
                std::thread::Builder::new()
                    .name("rustred-journal-free".into())
                    .spawn_scoped(outer, move || drop((prepared, results)))
                    .expect("a journal free thread");
                previous = (this_window, new_slots);
                window = next_window;
                (current, pending) = next;
                clocks.patch_d += clocks.lap(&mut lap);
            }
            Ok(())
        })?;
        if journal.frontier_keys != shards.iter().map(Packed::live_len).sum::<usize>() {
            return Err(invariant("journaled phase diverged from its frontier census").into());
        }
        if let Some(started) = phase_started {
            phase_lines.push((
                phase,
                clocks.pops - pops_before,
                started.elapsed().as_secs_f64(),
            ));
        }
        // Phase end, as `Admitted::finish_phase`.
        if shards.iter().any(|shard| shard.shard_earlier_than(phase)) {
            return Err(invariant("ordered phase was regenerated after completion").into());
        }
        journal.progress.completed_phases = phase + 1;
        journal.kernel.observe(&journal.progress, None)?;
        journal.inspect(OrderedPhaseBoundary::Finished, phase, &shards)?;
        if crate::propagator::cache_budget::phase_end(false) {
            journal.weights.release_handles();
        }
        // walk-resume-a: a save at this phase end (every slot is assigned:
        // the phase's last window stored its slots); the last phase's is the
        // final state, written after the walk (`run`).
        if phase + 1 < total_phases
            && let Some(saves) = saves.as_mut()
            && let Some(stop) = saves.at_phase_end(phase)
        {
            let wrote = saves.save(&mut journal, &shards, phase, false)?;
            if let Some(why) = stop {
                // Gate point 3: a stop after a refused save says so (the
                // phrase "stopped after a saved phase" only after a write).
                let dir = saves.dir.display();
                let message = match (why == "RUSTRED_RESUME_STOP_AFTER_PHASE", wrote) {
                    (true, true) => format!(
                        "stopped after a saved phase (RUSTRED_RESUME_STOP_AFTER_PHASE) under {dir} (state saved \
                         after phase {phase})"
                    ),
                    (true, false) => format!(
                        "stopped after phase {phase} (RUSTRED_RESUME_STOP_AFTER_PHASE) under {dir} (NO state \
                         written after phase {phase}: the save was refused, see above; the last state, if any, \
                         stays)"
                    ),
                    (false, true) => format!(
                        "{why} after phase {phase} under {dir} (state saved after phase {phase}; restart to \
                         continue)"
                    ),
                    (false, false) => format!(
                        "{why} after phase {phase} under {dir} (NO state written after phase {phase}: the save \
                         was refused, see above; the last state, if any, stays; restart to continue)"
                    ),
                };
                eprintln!("rustred resume: {message}");
                super::resume::storage_stop(&message);
                return Err(modular::error(message).into());
            }
        }
    }
    if let Some((seconds, _)) = journal.split {
        clocks.c_split = seconds;
    }
    if let Some(started) = started {
        report(
            &clocks,
            started.elapsed().as_secs_f64(),
            workers.threads(),
            shard_count,
            window_keys,
            &phase_lines,
        );
    }
    if shards.iter().any(|shard| shard.live_len() != 0) {
        return Err(invariant("ordered frontier remains after the last phase").into());
    }
    let Journal {
        work,
        progress,
        nonzero_conditions,
        output,
        ..
    } = journal;
    Ok(RawOutput {
        terms: output,
        nonzero_conditions,
        work: *work,
        progress,
    })
}

/// Step 5 of the module docs: the shards store the slots that window
/// `window`'s `New` events received (`new_slots`, by event index) for the
/// keys they admitted (`results`).
fn store_slots<K: FrontierKey, P: Clone + Ord + std::hash::Hash + Send>(
    workers: &Workers,
    shards: &mut [Packed<K, P, JWeight>],
    results: &mut [(Vec<ShardResult>, Vec<(u32, u32)>)],
    new_slots: &[u32],
    window: u32,
) {
    workers.install(|| {
        shards
            .par_iter_mut()
            .zip(results.par_iter_mut())
            .for_each(|(shard, (_, admitted))| {
                for &(id, event) in admitted.iter() {
                    if let Some(weight) = shard.weight_at_mut(id)
                        && weight.slot() == (SlotRef::Event { window, index: event })
                    {
                        weight.set_slot(SlotRef::Slot(new_slots[event as usize]));
                    }
                }
            })
    });
}

/// memlow2: [`at_or_above`] of a child held packed (`threshold_packed` is
/// `threshold.key` packed): the keys are compared, packed, only when the
/// priorities are equal; the same order as the unpacked comparison
/// ([`FrontierKey::cmp_packed`] is the key order).
fn packed_at_or_above<K: FrontierKey, P: Ord>(
    position: &OrderedPosition<P>,
    packed: &K::Packed,
    threshold: &Scheduled<K, P>,
    threshold_packed: &K::Packed,
) -> bool {
    position.phase == threshold.phase.0
        && match position.priority.cmp(&threshold.priority) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => {
                K::cmp_packed(packed, threshold_packed) != std::cmp::Ordering::Less
            }
        }
}

/// The step of `parent` prepared on its worker: nonzero children with their
/// packed keys, frontier hashes, positions, coefficient ids and probe values
/// (the coefficients are dropped here), the terminals with their ids, and
/// the same-phase children at or above the threshold for the closure.
fn prepare<S: OrderedStepper>(
    stepper: &S,
    table: &SharedIntern,
    parent: &S::Key,
    step: OrderedStep<S::Key>,
    found: &mut Vec<(S::Key, OrderedPosition<S::Priority>)>,
    threshold: &Scheduled<S::Key, S::Priority>,
) -> JStep<S::Key, S::Priority>
where
    S::Key: FrontierKey,
{
    crate::prof!(Prestage);
    let OrderedStep {
        terms,
        terminals,
        nonzero_conditions,
    } = step;
    let mut children = Vec::with_capacity(terms.len());
    for (child, coefficient) in terms {
        let later = stepper.later_phase(parent, &child);
        let position = crate::prof_wrap!(Position, stepper.position(&child)).ok();
        if !later
            && let Some(position) = &position
            && at_or_above(position, &child, threshold)
        {
            found.push((child.clone(), position.clone()));
        }
        if coefficient.is_zero() {
            continue;
        }
        let hash = modular::coefficient_hash(&coefficient);
        let (id, probe) = crate::prof_wrap_fine!(Intern, table.id_probe(&coefficient, hash));
        drop(coefficient);
        let packed = child.pack();
        let hash = FrontierHash::Fx.hash_one(&packed);
        children.push(JChild {
            packed,
            hash,
            position,
            id,
            probe,
        });
    }
    let terminals = terminals
        .into_iter()
        .map(|(key, coefficient)| {
            let hash = modular::coefficient_hash(&coefficient);
            JTerminal {
                key,
                id: crate::prof_wrap_fine!(Intern, table.id(&coefficient, hash)),
                zero: coefficient.is_zero(),
            }
        })
        .collect();
    JStep {
        children,
        terminals,
        conditions: nonzero_conditions,
    }
}

/// Merge one shard's queue in order (B): the outcome of every contribution,
/// and the slot ids of the keys it admitted with their `New` events.
fn merge_shard<Q: FrontierKey, P: Clone + Ord + std::hash::Hash>(
    shard: &mut Packed<Q, P, JWeight>,
    window: u32,
    queue: Vec<Queued>,
    pops: &[Option<(&JStep<Q, P>, &P)>],
    field: &ProbeField,
    phase: usize,
    total_phases: usize,
) -> (Vec<ShardResult>, Vec<(u32, u32)>) {
    let mut results = Vec::with_capacity(queue.len());
    let mut admitted = Vec::new();
    for item in queue {
        let Some((step, parent_priority)) = pops[item.pop as usize] else {
            unreachable!("only expanded parents contribute")
        };
        let child = &step.children[item.child as usize];
        let mut outcome = Outcome::NeedsPosition;
        let decided = shard.shard_child(child.hash, &child.packed, |found| {
            Ok::<_, std::convert::Infallible>(match found {
                Child::Occupied {
                    phase: entered,
                    priority,
                    weight,
                } => {
                    if let Err(error) =
                        check_descent_parts(entered, priority, phase, parent_priority, total_phases)
                    {
                        outcome = Outcome::Fail(error);
                        ChildAction::Keep
                    } else if field.add_is_zero(&mut weight.probe, &item.probe) {
                        outcome = Outcome::Cancel(weight.slot());
                        ChildAction::Remove
                    } else {
                        outcome = Outcome::Add(weight.slot());
                        ChildAction::Keep
                    }
                }
                Child::Vacant(_) => match &child.position {
                    None => ChildAction::Keep,
                    Some(position) => {
                        if let Err(error) =
                            check_descent(position, phase, parent_priority, total_phases)
                        {
                            outcome = Outcome::Fail(error);
                            ChildAction::Keep
                        } else {
                            outcome = Outcome::New;
                            ChildAction::Insert(Pending {
                                position: position.clone(),
                                weight: JWeight::new(
                                    item.probe,
                                    SlotRef::Event {
                                        window,
                                        index: item.event,
                                    },
                                ),
                            })
                        }
                    }
                },
            })
        });
        let Ok((_, inserted)) = decided;
        if let Some(id) = inserted {
            admitted.push((id, item.event));
        }
        let stop = matches!(outcome, Outcome::Fail(_) | Outcome::NeedsPosition);
        results.push(ShardResult {
            event: item.event,
            outcome,
        });
        if stop {
            // The request fails here or earlier; later merges are not used.
            break;
        }
    }
    (results, admitted)
}

fn report(
    clocks: &Clocks,
    total: f64,
    threads: usize,
    shards: usize,
    window: usize,
    phases: &[(usize, u64, f64)],
) {
    super::parstats::write(&format!(
        "{{\"stage\":\"journal\",\"threads\":{threads},\"shards\":{shards},\"window_keys\":{window},\
         \"total_seconds\":{total:.6},\"admit_seconds\":{:.6},\"select_seconds\":{:.6},\
         \"closure_seconds\":{:.6},\"sort_seconds\":{:.6},\"serial_a_seconds\":{:.6},\
         \"shards_b_seconds\":{:.6},\"serial_c_seconds\":{:.6},\"c_split_absorb_guards_children_terminals\":[{:.3},{:.3},{:.3},{:.3}],\"overlap_seconds\":{:.6},\"patch_d_seconds\":{:.6},\
         \"windows\":{},\"window_keys_total\":{},\"pops\":{},\"inside_contributions\":{},\
         \"outside_contributions\":{},\"phases_pops_wall\":[{}]}}",
        clocks.admit,
        clocks.select,
        clocks.closure,
        clocks.sort,
        clocks.serial_a,
        clocks.shards_b,
        clocks.serial_c,
        clocks.c_split[0],
        clocks.c_split[1],
        clocks.c_split[2],
        clocks.c_split[3],
        clocks.overlap,
        clocks.patch_d,
        clocks.windows,
        clocks.window_keys,
        clocks.pops,
        clocks.inside,
        clocks.outside,
        phases
            .iter()
            .map(|(phase, pops, wall)| format!("[{phase},{pops},{wall:.6}]"))
            .collect::<Vec<_>>()
            .join(","),
    ));
}

#[cfg(test)]
mod window_tests {
    use super::default_window_keys;

    /// The default window is the scheduler's window keys at every thread
    /// count (memory first).
    #[test]
    fn the_default_window_is_the_schedulers_at_every_thread_count() {
        for threads in [0, 1, 2, 8, 15, 16, 32, 64, 256] {
            assert_eq!(default_window_keys(4096, threads), 4096);
            assert_eq!(default_window_keys(3, threads), 3);
        }
    }
}

#[cfg(test)]
mod threshold_tests {
    use super::{OrderedPosition, window_threshold};

    /// order1: the next window's threshold and kept set by selection equal
    /// those of the full sort, with duplicates, ties of priority and every
    /// window size from 1 to past the candidate count.
    #[test]
    fn selection_gives_the_threshold_and_the_set_of_the_sort() {
        let mut state = 0x6f72_6465_7231_0003u64;
        let mut next = move || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            state >> 33
        };
        for round in 0..300 {
            let n = (next() % 400) as usize;
            let mut candidates: Vec<(u64, OrderedPosition<u32>)> = Vec::new();
            for _ in 0..n {
                let key = next() % (n as u64 / 2 + 1);
                // Equal keys have equal positions; priorities tie often.
                let priority = (key % 7) as u32;
                candidates.push((key, OrderedPosition { phase: 3, priority }));
            }
            let window = 1 + (next() % (n as u64 + 3)) as usize;
            let mut sorted = candidates.clone();
            let mut selected = candidates.clone();
            let by_sort = window_threshold(&mut sorted, window, false);
            let by_select = window_threshold(&mut selected, window, true);
            assert_eq!(
                by_sort.as_ref().map(|(k, p)| (*k, p.priority)),
                by_select.as_ref().map(|(k, p)| (*k, p.priority)),
                "round {round}"
            );
            let set = |v: &Vec<(u64, OrderedPosition<u32>)>| {
                let mut keys: Vec<u64> = v.iter().map(|(k, _)| *k).collect();
                keys.sort_unstable();
                keys
            };
            assert_eq!(set(&sorted), set(&selected), "round {round}");
            if let Some((key, position)) = by_sort {
                let above = |v: &Vec<(u64, OrderedPosition<u32>)>| {
                    let mut kept: Vec<u64> = v
                        .iter()
                        .filter(|(k, p)| (&p.priority, k) >= (&position.priority, &key))
                        .map(|(k, _)| *k)
                        .collect();
                    kept.sort_unstable();
                    kept
                };
                assert_eq!(above(&sorted), above(&selected), "round {round}");
                assert_eq!(above(&sorted).len(), window.min(sorted.len()));
            }
        }
    }
}

/// walk1 W1 (c): the packed slot reference.
#[cfg(test)]
mod packed_slot_ref_tests {
    use super::{JWeight, PackedSlotRef, SlotRef};

    #[test]
    fn a_packed_slot_reference_round_trips_and_keeps_the_weight_at_24_bytes() {
        for slot in [
            SlotRef::Slot(0),
            SlotRef::Slot(7),
            SlotRef::Slot(u32::MAX),
            SlotRef::Event {
                window: 0,
                index: 0,
            },
            SlotRef::Event {
                window: 5,
                index: u32::MAX,
            },
            SlotRef::Event {
                window: (1 << 31) - 2,
                index: 9,
            },
        ] {
            assert_eq!(PackedSlotRef::new(slot).get(), slot);
        }
        assert_ne!(
            PackedSlotRef::new(SlotRef::Slot(3)),
            PackedSlotRef::new(SlotRef::Event {
                window: 0,
                index: 3
            })
        );
        assert_eq!(std::mem::size_of::<JWeight>(), 24);
        assert_eq!(std::mem::size_of::<Option<JWeight>>(), 24);
    }

    #[test]
    #[should_panic(expected = "beyond 31 bits")]
    fn a_window_number_beyond_31_bits_is_refused() {
        let _ = PackedSlotRef::new(SlotRef::Event {
            window: (1 << 31) - 1,
            index: 0,
        });
    }
}
