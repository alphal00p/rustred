//! chunk1: memory-bounded table calls. A request of [`super::library::PLibrary`]
//! (`reduce`, `reduce_channels`, `reduce_channels_per_input`,
//! `try_reduce_channels`) is split into
//! chunks of keys that each run under a bound on the process's ANONYMOUS
//! memory; their results are added exactly (the reduction is linear in its
//! inputs). Off by default: [`PChunking`] is set on the library
//! ([`super::library::PLibrary::set_chunking`]) or taken from the environment
//! ([`PChunking::from_environment`]).
//!
//! - Plan: keys grouped by the owner class of their sector (routes followed:
//!   the library node), whole groups packed up to [`PChunking::max_keys`]; a
//!   group above it is cut below the node by complexity (dots + rank), so the
//!   hardest keys of a node share the smallest slices.
//! - Bound: each chunk runs inside a Symbolica [`ResourceBudget`] whose memory
//!   monitor reads `RssAnon` (a spilled trace and the library's file pages are
//!   not counted). The walk checks it every [`WALK_CHECK_KEYS`] popped keys,
//!   the replay at its own checkpoints, and the replay's point bound is cut to
//!   the headroom left under the bound. A chunk stopped by the bound is dropped
//!   and replaced by two halves; a chunk of one key fails the call with
//!   [`super::error::PError::ChunkOverBound`] naming the key.
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use symbolica::utils::resources::{ResourceBudget, ResourceLimits};

use crate::algebra::Coefficient;
use crate::family::IntegralKey;

use super::PresentationId;

/// The walk checks the bound every this many popped keys.
pub(crate) const WALK_CHECK_KEYS: usize = 1024;

/// The memory monitor re-reads `/proc/self/status` at most this often.
const MONITOR_INTERVAL_NS: u64 = 50_000_000;

/// Batch 6 (item 2): the period of an armed chunk's monitor clock ([`Ticker`])
/// and the ticks between two readings of `/proc/self/status` (the same ~50 ms
/// as [`MONITOR_INTERVAL_NS`]).
const TICK_MS: u64 = 10;
const MONITOR_TICKS: u64 = 5;

/// The replay's points may use this share of the headroom left under the
/// bound when its replay starts.
const REPLAY_HEADROOM_SHARE: f64 = 0.8;

/// The order of the united nonzero conditions of a chunked call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PChunkGuards {
    /// Chunk after chunk, each guard where it first occurs (duplicates
    /// dropped): depends on the plan, which depends on measured memory.
    #[default]
    ChunkOrder,
    /// The united set in a canonical order (numerator, then denominator:
    /// exponents, then integer coefficients): independent of the plan's order.
    /// Only a result summed from SEVERAL chunks is sorted; a result of one
    /// chunk keeps its single run's order in both modes
    /// ([`PChunkReport::split`]).
    Sorted,
}

/// The split of a request into memory-bounded chunks (module documentation).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PChunking {
    /// Bound on the process's anonymous memory (`RssAnon`) while a chunk runs.
    pub memory_bound_bytes: u64,
    /// First plan: at most this many keys per chunk (whole groups packed).
    pub max_keys: usize,
    /// First plan: at most this summed weight per chunk (0: no cap). A key
    /// weighs `2^(lines + dots + rank - 14)`: a 14-line key without dots or
    /// numerators weighs 1.
    pub max_weight: f64,
    pub guards: PChunkGuards,
    /// Every chunk in a forked child process ([`run_forked`]); default
    /// [`isolate_default`].
    pub isolate: bool,
    /// Tests only: a chunk of more than this many keys reads as above the
    /// bound at its first check (`None`: the real anonymous memory).
    #[doc(hidden)]
    pub test_trip_above_keys: Option<usize>,
}

/// How a chunk ran ([`PChunkReport::ways`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PChunkWay {
    /// In a forked child process (isolation).
    Forked,
    /// In the calling process: isolation off (`RUSTRED_P_CHUNK_ISOLATE=off`,
    /// a `Retain` request, no watchdog thread).
    InProcess,
    /// In the calling process although isolation is on: another RustRed call
    /// was in progress in this process when the chunk started (CH-4).
    InProcessBesideOtherCalls,
    /// In the calling process after its child ended without a result
    /// (stopped by the stall watchdog, lost, failed, or the fork failed).
    InProcessAfterChild,
}

static CALLS_IN_PROGRESS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static CALLS_HERE: Cell<usize> = const { Cell::new(0) };
}

/// One RustRed call in progress (CH-4): the entries of the p library
/// (`reduce`, `reduce_channels*`, `try_reduce_channels`, the chunked forms)
/// and every engine run hold one while they run. A chunk is forked only
/// when no OTHER thread holds one ([`other_calls_in_progress`]). RustRed
/// sees only its own calls: work a host does elsewhere (or calls outside
/// these entries) is not counted; a child stuck on such a lock is ended by
/// the stall watchdog.
#[doc(hidden)]
pub struct PCallGuard(());

impl PCallGuard {
    #[doc(hidden)]
    pub fn enter() -> Self {
        CALLS_IN_PROGRESS.fetch_add(1, Ordering::SeqCst);
        CALLS_HERE.with(|here| here.set(here.get() + 1));
        Self(())
    }
}

impl Drop for PCallGuard {
    fn drop(&mut self) {
        CALLS_HERE.with(|here| here.set(here.get().saturating_sub(1)));
        CALLS_IN_PROGRESS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Calls in progress on OTHER threads of this process ([`PCallGuard`]).
pub fn other_calls_in_progress() -> usize {
    CALLS_IN_PROGRESS
        .load(Ordering::SeqCst)
        .saturating_sub(CALLS_HERE.with(Cell::get))
}

/// What the last chunked call on this thread did ([`last_report`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PChunkReport {
    pub keys: usize,
    pub groups: usize,
    /// Chunks of the first plan.
    pub planned: usize,
    /// Chunks run (stopped ones included).
    pub ran: usize,
    /// Chunks stopped by the bound and halved.
    pub stopped: usize,
    /// Chunks split before running (a slice of a node known to fail).
    pub presplit: usize,
    /// Largest anonymous memory sampled (every 200 ms and at every check)
    /// over the call.
    pub anon_peak_bytes: u64,
    /// Largest excess of a chunk's sampled peak over the bound (0: none).
    pub over_bound_bytes: u64,
    /// Wall milliseconds spent in chunks stopped by the bound (lost work).
    pub lost_millis: u64,
    /// Times the kept state (programs, caches) was evicted between chunks.
    pub evictions: usize,
    /// Single keys retried after an eviction.
    pub retries: usize,
    /// Most complex keys run alone after the first stop of their node
    /// (`RUSTRED_P_CHUNK_PROBE_HARDEST`).
    pub probes: usize,
    /// How each chunk ran, in run order (one entry per chunk run, stopped
    /// ones included; a chunk rerun in the process after its child counts
    /// once, as [`PChunkWay::InProcessAfterChild`]).
    pub ways: Vec<PChunkWay>,
    /// Chunks whose results were added (stopped ones excluded).
    pub finished: usize,
    /// The results that are SUMS of more than one chunk: positions of the
    /// call's channels (`[0]` for [`super::library::PLibrary::reduce`]), in
    /// increasing order. A result not listed came from ONE chunk: it is that
    /// of the unsplit call of its keys (terms, and its nonzero conditions in
    /// the single run's order); a listed one has the united conditions of its
    /// chunks (a superset of the unsplit call's, ordered by
    /// [`PChunking::guards`]).
    pub split: Vec<usize>,
    /// For each split result, its CUT: `(position, blake3 hex)` over its
    /// input positions grouped by finished chunk (library.rs `cut_digest`);
    /// in a mixed channel call (not per input) every channel carries the cut
    /// of the whole call's union. Two split results with the same cut had
    /// the same chunk key sets, so the same terms and the same guard SET
    /// (byte-identical with `Sorted`; with `ChunkOrder` the order also follows
    /// the order the chunks ran in); different cuts give the same terms and
    /// guard sets that contain each other only when one cut refines the
    /// other.
    pub cuts: Vec<(usize, String)>,
}

impl PChunkReport {
    /// Whether result `position` (a channel's position; 0 for `reduce`) is a
    /// sum of more than one chunk.
    pub fn is_split(&self, position: usize) -> bool {
        self.split.binary_search(&position).is_ok()
    }

    /// The cut of split result `position` ([`Self::cuts`]); `None` for a
    /// result of one chunk.
    pub fn cut(&self, position: usize) -> Option<&str> {
        self.cuts
            .iter()
            .find(|(at, _)| *at == position)
            .map(|(_, cut)| cut.as_str())
    }
}

thread_local! {
    static LAST_REPORT: std::cell::RefCell<Option<PChunkReport>> = const { std::cell::RefCell::new(None) };
}

/// The report of the chunked call last made on the calling thread: `None`
/// before the first and after a call of `reduce` / `reduce_channels*` /
/// `try_reduce_channels` that was not chunked (every such call clears it at
/// its start); a failed chunked call leaves its report too.
pub fn last_report() -> Option<PChunkReport> {
    LAST_REPORT.with(|last| last.borrow().clone())
}

pub(crate) fn set_last_report(report: &PChunkReport) {
    LAST_REPORT.with(|last| *last.borrow_mut() = Some(report.clone()));
}

pub(crate) fn clear_last_report() {
    LAST_REPORT.with(|last| *last.borrow_mut() = None);
}

/// Records which results of the call just made are sums of several chunks,
/// with their cuts ([`PChunkReport::split`], [`PChunkReport::cuts`]).
pub(crate) fn set_last_split(mut cuts: Vec<(usize, String)>) {
    cuts.sort();
    cuts.dedup_by(|a, b| a.0 == b.0);
    LAST_REPORT.with(|last| {
        if let Some(report) = last.borrow_mut().as_mut() {
            report.split = cuts.iter().map(|(position, _)| *position).collect();
            report.cuts = cuts;
        }
    });
}

impl PChunking {
    /// FIT-FIRST (batch 5): no key cap by default. The first plan is the
    /// whole call (one chunk); if it fits the bound it IS the unsplit call,
    /// and only a stop by the bound splits it (halving: DAG clusters, then
    /// nodes, then one node's keys by weight). A caller that wants the split
    /// from the start sets a cap (p-batch `--chunk-keys`, vakint
    /// `RustRedPMemoryBound::with_max_keys`, `RUSTRED_P_CHUNK_MAX_KEYS`);
    /// the cap of batches 3-4 was 4,096. Measured on a 140,138-key call that
    /// fits: 35 chunks of 4,096 keys cost 2.2 x the unsplit CPU.
    pub const DEFAULT_MAX_KEYS: usize = usize::MAX;

    /// A bound in GiB (fractional allowed), the default key cap, chunk-order guards.
    pub fn with_bound_gib(gib: f64) -> Self {
        Self {
            memory_bound_bytes: (gib * f64::from(1u32 << 30)).max(1.0) as u64,
            max_keys: Self::DEFAULT_MAX_KEYS,
            max_weight: 0.0,
            guards: PChunkGuards::ChunkOrder,
            isolate: isolate_default(),
            test_trip_above_keys: None,
        }
    }

    /// The environment default, read once (`None`: off, or a malformed
    /// value, which [`Self::environment_check`] refuses): see there.
    pub fn from_environment() -> Option<Self> {
        Self::environment_check().ok().flatten()
    }

    /// The environment setting, read and checked once (R-N12: a malformed
    /// value is REFUSED, never read as off or as a default):
    /// `RUSTRED_P_CHUNK_MEMORY_GB=<G>` (positive GiB; unset, empty, `0`,
    /// `off` or `false`: no chunking), `RUSTRED_P_CHUNK_MAX_KEYS=<N>`
    /// (positive; default [`Self::DEFAULT_MAX_KEYS`]),
    /// `RUSTRED_P_CHUNK_MAX_WEIGHT=<w>` (finite, >= 0; default 0 = no cap),
    /// `RUSTRED_P_CHUNK_GUARDS=chunk|sorted` (default `chunk`), and the five
    /// tuning variables of [`PChunkTuning`] (CH-5). Every set variable is
    /// checked, also with chunking off; a value that is not UTF-8 is
    /// refused; `0`, `0.0`, `off` or `false` for the bound mean off. The library's entries
    /// refuse a call while the environment is malformed and no setting was
    /// made with [`super::library::PLibrary::set_chunking`].
    pub fn environment_check() -> Result<Option<Self>, String> {
        static SETTING: OnceLock<Result<Option<PChunking>, String>> = OnceLock::new();
        SETTING
            .get_or_init(|| Self::parse_environment(environment_lookup))
            .clone()
    }

    /// [`Self::environment_check`] over a variable lookup (tests).
    pub fn parse_environment(
        read: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, String> {
        let read = |name: &str| {
            read(name)
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
        };
        // CH-5: the five tuning variables are checked as strictly.
        let tuning = PChunkTuning::parse(&read)?;
        let bound = match read("RUSTRED_P_CHUNK_MEMORY_GB") {
            None => None,
            Some(text) if matches!(text.to_ascii_lowercase().as_str(), "off" | "false") => None,
            Some(text) => match text.parse::<f64>() {
                Ok(0.0) => None,
                Ok(gib) if gib.is_finite() && gib > 0.0 => Some(gib),
                _ => {
                    return Err(format!(
                        "RUSTRED_P_CHUNK_MEMORY_GB={text:?} is not a positive number of GiB (or 0 / off)"
                    ));
                }
            },
        };
        let max_keys = match read("RUSTRED_P_CHUNK_MAX_KEYS") {
            None => Self::DEFAULT_MAX_KEYS,
            Some(text) => match text.parse::<usize>() {
                Ok(keys) if keys > 0 => keys,
                _ => {
                    return Err(format!(
                        "RUSTRED_P_CHUNK_MAX_KEYS={text:?} is not a positive number"
                    ));
                }
            },
        };
        let max_weight = match read("RUSTRED_P_CHUNK_MAX_WEIGHT") {
            None => 0.0,
            Some(text) => match text.parse::<f64>() {
                Ok(weight) if weight.is_finite() && weight >= 0.0 => weight,
                _ => {
                    return Err(format!(
                        "RUSTRED_P_CHUNK_MAX_WEIGHT={text:?} is not a weight (finite, >= 0)"
                    ));
                }
            },
        };
        let guards = match read("RUSTRED_P_CHUNK_GUARDS").as_deref() {
            None | Some("chunk") => PChunkGuards::ChunkOrder,
            Some("sorted") => PChunkGuards::Sorted,
            Some(text) => {
                return Err(format!(
                    "RUSTRED_P_CHUNK_GUARDS={text:?} is not chunk or sorted"
                ));
            }
        };
        Ok(bound.map(|gib| Self {
            max_keys,
            max_weight,
            guards,
            isolate: cfg!(target_os = "linux") && tuning.isolate,
            ..Self::with_bound_gib(gib)
        }))
    }
}

/// The environment's lookup for the chunk variables: a value that is not
/// UTF-8 reads with U+FFFD in it, so no check accepts it (CH-5).
fn environment_lookup(name: &str) -> Option<String> {
    std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
}

/// The five tuning variables of chunked calls (CH-5), read and checked once
/// like the four of [`PChunking::environment_check`] (a malformed value
/// refuses every call): `RUSTRED_P_CHUNK_ISOLATE` and
/// `RUSTRED_P_CHUNK_PROBE_HARDEST` (`on|off`, also `1|0`, `true|false`,
/// `yes|no`, any case; default on), `RUSTRED_P_CHUNK_WEIGHT_BASE` (finite
/// and at least 1; default 2), `RUSTRED_P_CHUNK_REPEAT_SPLIT` (2 or 4; default 2),
/// `RUSTRED_P_CHUNK_STALL_SECONDS` (positive whole seconds; default 1,800).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PChunkTuning {
    pub isolate: bool,
    pub probe_hardest: bool,
    pub weight_base: f64,
    pub repeat_split: usize,
    pub stall_seconds: u64,
}

impl Default for PChunkTuning {
    fn default() -> Self {
        Self {
            isolate: true,
            probe_hardest: true,
            weight_base: 2.0,
            repeat_split: 2,
            stall_seconds: 1800,
        }
    }
}

impl PChunkTuning {
    /// The tuning over a variable lookup (values already trimmed; empty =
    /// unset).
    pub fn parse(read: &impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let switch = |name: &str, default: bool| -> Result<bool, String> {
            match read(name) {
                None => Ok(default),
                Some(text) => match text.to_ascii_lowercase().as_str() {
                    "1" | "on" | "true" | "yes" => Ok(true),
                    "0" | "off" | "false" | "no" => Ok(false),
                    _ => Err(format!("{name}={text:?} is not on or off")),
                },
            }
        };
        let defaults = Self::default();
        let weight_base = match read("RUSTRED_P_CHUNK_WEIGHT_BASE") {
            None => defaults.weight_base,
            Some(text) => match text.parse::<f64>() {
                Ok(base) if base.is_finite() && base >= 1.0 => base,
                _ => {
                    return Err(format!(
                        "RUSTRED_P_CHUNK_WEIGHT_BASE={text:?} is not a number >= 1"
                    ));
                }
            },
        };
        let repeat_split = match read("RUSTRED_P_CHUNK_REPEAT_SPLIT").as_deref() {
            None | Some("2") => 2,
            Some("4") => 4,
            Some(text) => {
                return Err(format!(
                    "RUSTRED_P_CHUNK_REPEAT_SPLIT={text:?} is not 2 or 4"
                ));
            }
        };
        let stall_seconds = match read("RUSTRED_P_CHUNK_STALL_SECONDS") {
            None => defaults.stall_seconds,
            Some(text) => match text.parse::<u64>() {
                Ok(seconds) if seconds > 0 => seconds,
                _ => {
                    return Err(format!(
                        "RUSTRED_P_CHUNK_STALL_SECONDS={text:?} is not a positive number of seconds"
                    ));
                }
            },
        };
        Ok(Self {
            isolate: switch("RUSTRED_P_CHUNK_ISOLATE", defaults.isolate)?,
            probe_hardest: switch("RUSTRED_P_CHUNK_PROBE_HARDEST", defaults.probe_hardest)?,
            weight_base,
            repeat_split,
            stall_seconds,
        })
    }
}

/// The tuning of this process, read once ([`PChunkTuning`]); the defaults
/// when the environment is malformed (every call refuses it then:
/// [`PChunking::environment_check`]).
pub fn tuning() -> PChunkTuning {
    static TUNING: OnceLock<PChunkTuning> = OnceLock::new();
    *TUNING.get_or_init(|| {
        let read = |name: &str| {
            environment_lookup(name)
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
        };
        PChunkTuning::parse(&read).unwrap_or_default()
    })
}

/// [`super::error::PError::ChunkOverBound`]: one key whose own reduction
/// exceeds the bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PChunkRefusal {
    pub presentation: PresentationId,
    pub family: String,
    pub powers: Vec<i64>,
    pub bound_bytes: u64,
    /// Anonymous memory measured when the chunk was stopped.
    pub anon_bytes: u64,
    /// Anonymous memory when the chunk started.
    pub baseline_bytes: u64,
    pub detail: String,
}

/// Anonymous memory of this process (`RssAnon` of `/proc/self/status`).
pub fn anon_bytes() -> Result<u64, String> {
    anon_bytes_of(0)
}

/// Anonymous memory of process `pid` (0: this process).
fn anon_bytes_of(pid: i32) -> Result<u64, String> {
    let path = if pid > 0 {
        format!("/proc/{pid}/status")
    } else {
        "/proc/self/status".to_owned()
    };
    let status =
        std::fs::read_to_string(&path).map_err(|error| format!("cannot read {path}: {error}"))?;
    parse_anon(&status)
}

/// A chunk's child that is still alive this long after the stall watchdog's
/// SIGTERM is killed (SIGKILL): a host that handles or ignores SIGTERM
/// cannot keep a stuck child alive (CH-1).
pub(crate) const KILL_GRACE_SECONDS: u64 = 30;

/// `RUSTRED_P_CHUNK_STALL_SECONDS` (default 1800): a chunk's child process
/// whose CPU time does not move for this long is stopped (SIGTERM, then
/// SIGKILL after [`KILL_GRACE_SECONDS`]) and the chunk runs in the calling
/// process instead.
fn stall_seconds() -> u64 {
    tuning().stall_seconds
}

/// User + system CPU ticks of process `pid` (fields 14 and 15 of
/// `/proc/<pid>/stat`, after the command name).
fn cpu_ticks_of(pid: i32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // after ')': state is field 3, utime 14, stime 15 (1-based in proc(5))
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

/// `RUSTRED_P_CHUNK_ISOLATE` (default on, Linux): every chunk runs in a
/// forked child process ([`run_forked`]) and returns its result through a
/// pipe; `0|off|false`: in the calling process. Measured: a chunk stopped
/// by the bound leaves most of its peak resident in the process (pages
/// pinned by long-lived caches made during the walk, which the allocator
/// cannot return), and the halves that follow then had 2-3 GiB of room
/// and were cut down to single keys; in a child every chunk starts from
/// the calling process's memory and gives all of its own back at exit.
pub fn isolate_default() -> bool {
    cfg!(target_os = "linux") && tuning().isolate
}

/// What a chunk's child process ended with.
pub(crate) enum ChildOutcome {
    /// The encoded result.
    Done(Vec<u8>),
    /// Stopped by the bound.
    Stopped,
    /// Another error (its text; the caller reproduces the typed error).
    Failed(String),
    /// No result: the process ended without one (`signal`: the signal that
    /// ended it; SIGKILL is the kernel's memory killer unless `stalled`:
    /// the stall watchdog signalled it).
    Lost {
        signal: Option<i32>,
        stalled: bool,
        detail: String,
    },
}

/// Whether `error` is a memory refusal of a budget with this bound (a check
/// of an allocation ahead refuses before the memory is read above it).
pub(crate) fn stopped_by_bound(error: &super::error::PError, bound: u64) -> bool {
    matches!(
        crate::reduction::resource_limit_error(error),
        Some(symbolica::utils::resources::ResourceLimitError::Memory { limit_bytes, .. })
            if *limit_bytes == bound
    )
}

fn write_all_fd(fd: i32, mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        // SAFETY: a valid pipe descriptor and a live buffer of that length.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        bytes = &bytes[written as usize..];
    }
    true
}

/// Runs `work` (a chunk, encoded) in a forked child under the bound and
/// returns its outcome; `sampler` follows the child's memory meanwhile. The
/// child has only the calling thread; it writes `[tag][u64 length][body]`
/// to a pipe and leaves with `_exit` (no destructor, no atexit handler, no
/// buffered output of the parent flushed twice). A panic in the child is
/// caught and reported as a failure.
/// In a chunk's child process: close the inherited descriptors that carry a
/// file lock (`flock` or open-file-description locks: `lock:` lines of
/// `/proc/self/fdinfo/<fd>`), except `keep`. Such a lock belongs to the open
/// file description the child shares with its parent, so while the child
/// holds its copy the lock outlives the parent's release (measured in the
/// full test run: another thread's checkpoint directory stayed "owned" for
/// the child's life). Closing the child's copy takes nothing from the
/// parent; descriptors without locks (payload stores read on demand) stay
/// open. Locks of other threads' mutexes are not files: a child stuck on one
/// is stopped by the stall watchdog ([`stall_seconds`]) and its chunk runs in
/// the parent. Returns how many descriptors were closed.
pub(crate) fn close_inherited_locks(keep: i32) -> usize {
    let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
        return 0;
    };
    let fds: Vec<i32> = entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    let mut closed = 0;
    for fd in fds {
        if fd <= 2 || fd == keep {
            continue;
        }
        let Ok(info) = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")) else {
            continue;
        };
        if info.lines().any(|line| line.starts_with("lock:")) {
            // SAFETY: closing a descriptor of this (child) process.
            unsafe { libc::close(fd) };
            closed += 1;
        }
    }
    closed
}

pub(crate) fn run_forked(
    bound: u64,
    simulated: Option<u64>,
    sampler: &AnonSampler,
    work: impl FnOnce() -> Result<Vec<u8>, super::error::PError>,
) -> std::io::Result<ChildOutcome> {
    let mut fds = [0i32; 2];
    // CH-2: close-on-exec, so a program the host spawns does not keep the
    // write end open (the parent's read would wait for its EOF).
    #[cfg(target_os = "linux")]
    // SAFETY: plain system calls on a local array.
    let made = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0;
    #[cfg(not(target_os = "linux"))]
    // SAFETY: plain system calls on a local array and the two new descriptors.
    let made = unsafe {
        libc::pipe(fds.as_mut_ptr()) == 0
            && libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC) == 0
            && libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC) == 0
    };
    if !made {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: getpid has no preconditions (read before the fork for CH-3).
    let parent = unsafe { libc::getpid() };
    // SAFETY: the child runs only the chunk on this thread and leaves with _exit.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: closing the two descriptors made above.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return Err(error);
    }
    if pid == 0 {
        // SAFETY: async-signal-safe calls on this (child) process only.
        unsafe {
            // CH-3: the child dies with the thread that forked it (also on
            // SIGKILL or the memory killer), and leaves at once when the
            // parent is already gone (the race between fork and prctl).
            #[cfg(target_os = "linux")]
            libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                0,
                0,
                0,
            );
            if libc::getppid() != parent {
                libc::_exit(4);
            }
            // CH-1: the watchdog's SIGTERM ends the child whatever the host
            // installed for it (handler or ignore) or blocked on its thread.
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            // The child's copy of the read end.
            libc::close(fds[0]);
        }
        close_inherited_locks(fds[1]);
        let probe = ChunkProbe::new(bound, simulated);
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_armed(&probe, work)));
        let (tag, body): (u8, Vec<u8>) = match result {
            Ok(Ok(bytes)) => (0, bytes),
            Ok(Err(error)) if probe.tripped() || stopped_by_bound(&error, bound) => (1, Vec::new()),
            Ok(Err(error)) => (2, error.to_string().into_bytes()),
            Err(_) => (2, b"the chunk's process panicked".to_vec()),
        };
        let ok = write_all_fd(fds[1], &[tag])
            && write_all_fd(fds[1], &(body.len() as u64).to_le_bytes())
            && write_all_fd(fds[1], &body);
        // SAFETY: leave the child without running the parent's destructors.
        unsafe {
            libc::close(fds[1]);
            libc::_exit(if ok { 0 } else { 3 });
        }
    }
    // SAFETY: the parent's copy of the write end.
    unsafe { libc::close(fds[1]) };
    sampler.watch(pid);
    let mut bytes = Vec::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        // SAFETY: reading into a live buffer of its length.
        let read = unsafe { libc::read(fds[0], buffer.as_mut_ptr().cast(), buffer.len()) };
        if read < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read as usize]);
    }
    let mut status = 0i32;
    // CH-1: stop watching BEFORE the child is reaped, so the watchdog never
    // signals a pid that may already belong to another process.
    sampler.watch(0);
    // SAFETY: closing our read end and reaping our own child.
    unsafe {
        libc::close(fds[0]);
        while libc::waitpid(pid, &mut status, 0) < 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {}
    }
    let stalled = sampler.take_stalled();
    let lost = || {
        if libc::WIFSIGNALED(status) {
            ChildOutcome::Lost {
                signal: Some(libc::WTERMSIG(status)),
                stalled,
                detail: format!(
                    "the chunk's process was killed by signal {}{}",
                    libc::WTERMSIG(status),
                    if stalled {
                        " from the stall watchdog"
                    } else {
                        ""
                    }
                ),
            }
        } else {
            ChildOutcome::Lost {
                signal: None,
                stalled,
                detail: format!("the chunk's process ended (status {status}) without a result"),
            }
        }
    };
    if bytes.len() < 9 {
        return Ok(lost());
    }
    let length = u64::from_le_bytes(bytes[1..9].try_into().unwrap_or([0; 8])) as usize;
    if bytes.len() != 9 + length {
        return Ok(lost());
    }
    let body = bytes.split_off(9);
    Ok(match bytes[0] {
        0 => ChildOutcome::Done(body),
        1 => ChildOutcome::Stopped,
        _ => ChildOutcome::Failed(String::from_utf8_lossy(&body).into_owned()),
    })
}

fn parse_anon(status: &str) -> Result<u64, String> {
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"))
        .ok_or_else(|| "RssAnon is absent from /proc/self/status".to_owned())?;
    let mut parts = value.split_whitespace();
    let number: u64 = parts
        .next()
        .ok_or_else(|| "RssAnon has no value".to_owned())?
        .parse()
        .map_err(|error| format!("invalid RssAnon value: {error}"))?;
    if parts.next() != Some("kB") || parts.next().is_some() {
        return Err("unexpected RssAnon unit".to_owned());
    }
    number
        .checked_mul(1024)
        .ok_or_else(|| "RssAnon does not fit u64".to_owned())
}

fn clock_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// The memory reading of one chunk: shared by the Symbolica budget's monitor
/// (any thread that checks it) and the driver.
pub(crate) struct ChunkProbe {
    bound: u64,
    tripped: AtomicBool,
    peak: AtomicU64,
    last: AtomicU64,
    cached: AtomicU64,
    /// Tests: a fixed reading instead of `RssAnon`.
    simulated: Option<u64>,
    /// Batch 6 (item 2): the monitor clock advanced by the chunk's [`Ticker`]
    /// (one atomic load per reading instead of a clock read), the tick of the
    /// last reading, and the tickers running on this probe (0: the clock path).
    tick: AtomicU64,
    read_tick: AtomicU64,
    ticking: AtomicUsize,
    /// The process generation ([`FORK_GENERATION`]) its ticker started in: a
    /// process forked while the chunk runs inherits `ticking` but not the
    /// thread, and takes the clock path.
    generation: AtomicU64,
    /// Tests: a reading that the test changes (taken through the same cache).
    #[cfg(test)]
    source: Option<Arc<AtomicU64>>,
}

impl ChunkProbe {
    pub(crate) fn new(bound: u64, simulated: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            bound,
            tripped: AtomicBool::new(false),
            peak: AtomicU64::new(0),
            last: AtomicU64::new(0),
            cached: AtomicU64::new(0),
            simulated,
            tick: AtomicU64::new(0),
            read_tick: AtomicU64::new(0),
            ticking: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
            #[cfg(test)]
            source: None,
        })
    }

    /// Tests: a probe whose reading is `source` (changed by the test), taken
    /// through the monitor's cache as `RssAnon` is.
    #[cfg(test)]
    pub(crate) fn with_source(bound: u64, source: Arc<AtomicU64>) -> Arc<Self> {
        let mut probe = Self::new(bound, None);
        Arc::get_mut(&mut probe).expect("a new probe").source = Some(source);
        probe
    }

    /// The anonymous memory now (`RssAnon`; a test's source).
    fn measure(&self) -> Result<u64, String> {
        #[cfg(test)]
        if let Some(source) = &self.source {
            return Ok(source.load(Ordering::Relaxed));
        }
        anon_bytes()
    }

    /// The current anonymous memory (re-read at most every 50 ms); marks the
    /// probe tripped when it exceeds the bound. Symbolica calls this on every
    /// check of the chunk's budget (on its allocations): batch 6 (item 2) takes
    /// the time from the chunk's [`Ticker`] (an atomic) instead of a clock read
    /// per call, which was ~8 % of a bounded call's CPU. Every caller keeps the
    /// same ~50 ms: no call is skipped by count.
    pub(crate) fn read(&self) -> Result<u64, String> {
        let value = match self.simulated {
            Some(value) => value,
            None if self.ticking.load(Ordering::Relaxed) > 0
                && self.generation.load(Ordering::Relaxed)
                    == FORK_GENERATION.load(Ordering::Relaxed) =>
            {
                let tick = self.tick.load(Ordering::Relaxed);
                let cached = self.cached.load(Ordering::Relaxed);
                if cached != 0
                    && tick.wrapping_sub(self.read_tick.load(Ordering::Relaxed)) < MONITOR_TICKS
                {
                    // The peak and the trip were updated when it was read.
                    return Ok(cached);
                }
                let value = self.measure()?;
                self.cached.store(value, Ordering::Relaxed);
                self.read_tick.store(tick, Ordering::Relaxed);
                value
            }
            None => {
                let now = clock_ns();
                let last = self.last.load(Ordering::Relaxed);
                let cached = self.cached.load(Ordering::Relaxed);
                if cached != 0 && now.saturating_sub(last) < MONITOR_INTERVAL_NS {
                    cached
                } else {
                    let value = self.measure()?;
                    self.cached.store(value, Ordering::Relaxed);
                    self.last.store(now, Ordering::Relaxed);
                    value
                }
            }
        };
        self.peak.fetch_max(value, Ordering::Relaxed);
        if value > self.bound {
            self.tripped.store(true, Ordering::Relaxed);
        }
        Ok(value)
    }

    pub(crate) fn tripped(&self) -> bool {
        self.tripped.load(Ordering::Relaxed)
    }

    pub(crate) fn peak(&self) -> u64 {
        self.peak.load(Ordering::Relaxed)
    }

    pub(crate) fn budget(self: &Arc<Self>) -> ResourceBudget {
        let probe = Arc::clone(self);
        ResourceBudget::with_memory_monitor(
            ResourceLimits {
                max_process_rss_bytes: Some(self.bound),
                max_elapsed: None,
            },
            move || probe.read(),
        )
    }
}

thread_local! {
    /// The probe of the chunk running on this thread (the walk's checks and
    /// the replay's headroom read it).
    static ARMED: Cell<Option<*const ChunkProbe>> = const { Cell::new(None) };
}

/// Chunks armed in the process: the window closures check the bound only
/// while one is (no cost and no change otherwise).
static ARMED_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Arms `probe` on this thread while `operation` runs (and its budget).
pub(crate) fn run_armed<R>(probe: &Arc<ChunkProbe>, operation: impl FnOnce() -> R) -> R {
    struct Disarm(Option<*const ChunkProbe>);
    impl Drop for Disarm {
        fn drop(&mut self) {
            ARMED.with(|armed| armed.set(self.0));
            ARMED_CALLS.fetch_sub(1, Ordering::Relaxed);
        }
    }
    ARMED_CALLS.fetch_add(1, Ordering::Relaxed);
    let previous = ARMED.with(|armed| armed.replace(Some(Arc::as_ptr(probe))));
    let _disarm = Disarm(previous);
    let _ticker = Ticker::start(probe);
    probe.budget().run(operation)
}

/// Batch 6 (item 2): the monitor clock of an armed chunk: a thread that
/// advances the probe's `tick` every [`TICK_MS`] while the chunk runs. Only an
/// armed (bounded) chunk starts one: an unbounded call never reaches
/// [`run_armed`], starts no thread and pays nothing. A forked chunk's child
/// starts its own after the fork (threads are never inherited); a process
/// forked while a chunk runs has none and reads with the clock
/// ([`FORK_GENERATION`]). It is stopped
/// and joined when [`run_armed`] ends, on every path (a result, an error, a
/// panic's unwinding); a child ended by the watchdog takes it with its
/// process. If the thread cannot start, `read` keeps its clock path and one
/// stderr line per process says so.
/// Batch 6 (item 2): advanced in every child forked by this process (a
/// `pthread_atfork` child handler, registered by the first [`Ticker`]): a
/// process forked inside a running chunk (a native guard's child, ...) has
/// no ticker thread, so its inherited probes take the clock path.
static FORK_GENERATION: AtomicU64 = AtomicU64::new(0);

extern "C" fn forked_child() {
    FORK_GENERATION.fetch_add(1, Ordering::Relaxed);
}

struct Ticker {
    stop: Arc<AtomicBool>,
    probe: Arc<ChunkProbe>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Ticker {
    fn start(probe: &Arc<ChunkProbe>) -> Self {
        static AT_FORK: std::sync::Once = std::sync::Once::new();
        // SAFETY: the child handler only increments an atomic.
        AT_FORK.call_once(|| unsafe {
            libc::pthread_atfork(None, None, Some(forked_child));
        });
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stop, probe) = (Arc::clone(&stop), Arc::clone(probe));
            std::thread::Builder::new()
                .name("rustred-p-chunk-tick".to_owned())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(std::time::Duration::from_millis(TICK_MS));
                        probe.tick.fetch_add(1, Ordering::Relaxed);
                    }
                })
                .map_err(|error| {
                    static SAID: std::sync::Once = std::sync::Once::new();
                    SAID.call_once(|| {
                        eprintln!(
                            "rustred p-chunk: the memory monitor's clock thread could not start ({error}); \
                             the chunk bound is read with a clock call on every check (slower, same bound)"
                        );
                    });
                })
                .ok()
        };
        if thread.is_some() {
            probe
                .generation
                .store(FORK_GENERATION.load(Ordering::Relaxed), Ordering::Relaxed);
            probe.ticking.fetch_add(1, Ordering::Relaxed);
        }
        Self {
            stop,
            probe: Arc::clone(probe),
            thread,
        }
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.probe.ticking.fetch_sub(1, Ordering::Relaxed);
            self.stop.store(true, Ordering::Relaxed);
            let _ = thread.join();
        }
    }
}

/// Whether a chunk bound is armed on this thread (one thread-local read).
#[inline]
pub(crate) fn armed_here() -> bool {
    ARMED.with(|armed| armed.get().is_some())
}

/// The bound's check inside a window closure (the steps run on the workers
/// under the budgets captured from the calling thread): the resource error
/// when a chunk is armed and its bound is exceeded.
#[inline]
pub(crate) fn closure_check() -> Option<symbolica::utils::resources::ResourceLimitError> {
    if ARMED_CALLS.load(Ordering::Relaxed) == 0 {
        return None;
    }
    symbolica::utils::resources::checkpoint().err()
}

/// Samples the anonymous memory every 200 ms on a thread of its own while a
/// chunked call runs: the peak of the current chunk ([`Self::take_peak`]).
pub(crate) struct AnonSampler {
    peak: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    /// The process whose memory is sampled: 0 = this one, else a chunk's
    /// child process ([`run_forked`]). Changed and signalled under `signal`
    /// (no signal reaches a pid after [`Self::watch`] left it).
    target: Arc<std::sync::atomic::AtomicI32>,
    signal: Arc<std::sync::Mutex<()>>,
    /// Set when the watchdog signalled the watched child.
    stalled: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AnonSampler {
    pub(crate) fn start() -> Self {
        Self::start_with(stall_seconds(), KILL_GRACE_SECONDS)
    }

    /// [`Self::start`] with the stall and grace periods given (tests).
    pub(crate) fn start_with(stall: u64, grace: u64) -> Self {
        let peak = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let target = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let signal = Arc::new(std::sync::Mutex::new(()));
        let stalled = Arc::new(AtomicBool::new(false));
        let thread = {
            let (peak, stop, target, signal, stalled) = (
                Arc::clone(&peak),
                Arc::clone(&stop),
                Arc::clone(&target),
                Arc::clone(&signal),
                Arc::clone(&stalled),
            );
            std::thread::Builder::new()
                .name("rustred-p-chunk-anon".to_owned())
                .spawn(move || {
                    // Stall watchdog of a chunk's child process (CH-1): its CPU
                    // time unchanged for `stall` seconds (a lock inherited at
                    // the fork) -> SIGTERM; still there `grace` seconds later
                    // -> SIGKILL. The parent then runs the chunk itself.
                    let mut watched = (0i32, 0u64, Instant::now());
                    let mut terminated: Option<Instant> = None;
                    while !stop.load(Ordering::Relaxed) {
                        let pid = target.load(Ordering::Relaxed);
                        if let Ok(anon) = anon_bytes_of(pid) {
                            peak.fetch_max(anon, Ordering::Relaxed);
                        }
                        if pid > 0 {
                            let cpu = cpu_ticks_of(pid).unwrap_or(0);
                            if watched.0 != pid {
                                watched = (pid, cpu, Instant::now());
                                terminated = None;
                            } else if watched.1 != cpu && terminated.is_none() {
                                watched = (pid, cpu, Instant::now());
                            } else {
                                let action = match terminated {
                                    None if watched.2.elapsed().as_secs() >= stall => Some(libc::SIGTERM),
                                    Some(at) if at.elapsed().as_secs() >= grace => Some(libc::SIGKILL),
                                    _ => None,
                                };
                                if let Some(sig) = action {
                                    // Signal first, under the lock, and only the
                                    // pid still watched; print after (a print
                                    // that fails must not stop the kill).
                                    let sent = {
                                        let _held = signal.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                        // SAFETY: signalling our own, not yet reaped, child.
                                        target.load(Ordering::Relaxed) == pid && unsafe { libc::kill(pid, sig) } == 0
                                    };
                                    if sent {
                                        stalled.store(true, Ordering::Relaxed);
                                        use std::io::Write;
                                        let _ = writeln!(
                                            std::io::stderr(),
                                            "rustred p-chunk: the chunk's process {pid} used no CPU for {stall} s: {}",
                                            if sig == libc::SIGKILL { "killed (SIGKILL)" } else { "stopped (SIGTERM)" }
                                        );
                                    }
                                    if sig == libc::SIGTERM {
                                        terminated = Some(Instant::now());
                                    } else {
                                        terminated = Some(Instant::now() + std::time::Duration::from_secs(3600));
                                    }
                                }
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                })
                .ok()
        };
        Self {
            peak,
            stop,
            target,
            signal,
            stalled,
            thread,
        }
    }

    /// Whether the watchdog signalled the child watched last (and reset).
    pub(crate) fn take_stalled(&self) -> bool {
        self.stalled.swap(false, Ordering::Relaxed)
    }

    /// Whether the watchdog thread runs: no chunk is forked without one
    /// (CH-1).
    pub(crate) fn has_watchdog(&self) -> bool {
        self.thread.is_some()
    }

    /// The peak since the last call (and restart from the current value).
    pub(crate) fn take_peak(&self) -> u64 {
        let now = anon_bytes_of(self.target.load(Ordering::Relaxed)).unwrap_or(0);
        self.peak.swap(now, Ordering::Relaxed).max(now)
    }

    /// Sample process `pid` (0: this process) from now on. Under the signal
    /// lock: once this returns, no signal reaches the pid watched before.
    pub(crate) fn watch(&self, pid: i32) {
        let _held = self
            .signal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.target.store(pid, Ordering::Relaxed);
    }
}

impl Drop for AnonSampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

static RELEASE_HOOK: std::sync::RwLock<Option<fn()>> = std::sync::RwLock::new(None);

/// A binary that knows its allocator registers how to return free memory to
/// the system (e.g. mimalloc's `mi_collect(true)`); without one, glibc's
/// `malloc_trim(0)` is called (no effect under mimalloc, whose purges follow
/// its own delay).
pub fn set_release_hook(hook: Option<fn()>) {
    *RELEASE_HOOK
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
}

fn release_free_memory() {
    let hook = *RELEASE_HOOK
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match hook {
        Some(hook) => hook(),
        // CH-13: glibc only (musl and macOS have no malloc_trim).
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        // SAFETY: malloc_trim only returns free heap pages to the system.
        None => unsafe {
            libc::malloc_trim(0);
        },
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        None => {}
    }
}

/// After a chunk: release free memory and wait (at most 3 s) until the
/// anonymous memory is back within `slack` of `baseline`; the last reading.
pub(crate) fn settle(baseline: u64, slack: u64) -> u64 {
    release_free_memory();
    let started = Instant::now();
    loop {
        let now = anon_bytes().unwrap_or(0);
        if now <= baseline.saturating_add(slack) || started.elapsed().as_secs_f64() >= 3.0 {
            return now;
        }
        // Allocator activity lets a delayed purge run.
        drop(std::hint::black_box(vec![0u8; 1 << 16]));
        std::thread::sleep(std::time::Duration::from_millis(100));
        release_free_memory();
    }
}

/// Whether the chunk armed on this thread has exceeded its bound.
pub(crate) fn armed_tripped() -> bool {
    ARMED.with(Cell::get).is_some_and(|probe| {
        // SAFETY: the pointer is armed only while `run_armed` holds the Arc.
        unsafe { &*probe }.tripped()
    })
}

/// The replay's memory bound under an armed chunk bound, in MiB: the share
/// [`REPLAY_HEADROOM_SHARE`] of the headroom left now (at least 1 MiB);
/// `None` when no bound is armed on this thread.
pub(crate) fn replay_headroom_mb() -> Option<u64> {
    let probe = ARMED.with(Cell::get)?;
    // SAFETY: the pointer is armed only while `run_armed` holds the Arc.
    let probe = unsafe { &*probe };
    let now = probe.read().ok()?;
    let headroom = probe.bound.saturating_sub(now) as f64 * REPLAY_HEADROOM_SHARE;
    Some(((headroom / f64::from(1u32 << 20)) as u64).max(1))
}

/// Complexity of a key: (dots + rank, dots, rank, lines).
pub(crate) fn complexity(powers: &[i64]) -> (u32, u32, u32, u32) {
    let (mut dots, mut rank, mut lines) = (0u32, 0u32, 0u32);
    for &power in powers {
        if power > 0 {
            lines += 1;
            dots += u32::try_from(power - 1).unwrap_or(u32::MAX);
        } else if power < 0 {
            rank += u32::try_from(-power).unwrap_or(u32::MAX);
        }
    }
    (dots.saturating_add(rank), dots, rank, lines)
}

/// The weight of a key: `2^(lines - 14) * base^(dots + rank)` (a plain
/// 14-line key weighs 1; inside one node the lines are equal). `base`:
/// `RUSTRED_P_CHUNK_WEIGHT_BASE` (default 2; measured on node 24 of a
/// template top: 385 keys of low dots + rank (weight 1.66e4) exceeded
/// 48 GiB while 41 keys of high dots + rank (1.5e4) stayed near 27 GiB, so
/// a base nearer 1.5 balances memory better).
pub(crate) fn weight(powers: &[i64]) -> f64 {
    let base = tuning().weight_base;
    let (dots_rank, _, _, lines) = complexity(powers);
    let lines = i32::try_from(lines.min(1000)).unwrap_or(1000) - 14;
    let dots_rank = i32::try_from(dots_rank.min(1000)).unwrap_or(1000);
    2f64.powi(lines) * base.powi(dots_rank)
}

/// `RUSTRED_P_CHUNK_REPEAT_SPLIT=<n>` (default 2): a single-node chunk
/// stopped by the bound after another chunk of the same node was stopped
/// is cut into `n` parts (2 or 4) instead of two; the node's cap falls to
/// the stopped weight over `n`.
pub(crate) fn repeat_split() -> usize {
    tuning().repeat_split
}

/// `RUSTRED_P_CHUNK_PROBE_HARDEST` (default on; `0|off|false`: off): the
/// first time a chunk of one node is stopped by the bound, its most complex
/// key runs ALONE first, so that a key that alone exceeds the bound fails the
/// call at once instead of at the end of the halving (measured: the light
/// half runs first and each stopped attempt of a template top's node costs
/// about an hour at one core). A probe that fits counts as a finished chunk.
pub(crate) fn probe_hardest() -> bool {
    tuning().probe_hardest
}

/// One input of the plan.
#[derive(Clone, Debug)]
pub(crate) struct PlanKey {
    /// Index into the request's inputs.
    pub(crate) input: usize,
    /// The owner class of the key's sector (`u64::MAX`: none).
    pub(crate) group: u64,
    /// The plan's cluster of its group (a covering node and the nodes it
    /// covers in the library DAG; set by [`plan`]).
    pub(crate) cluster: u32,
    pub(crate) weight: f64,
    pub(crate) order: ((u32, u32, u32, u32), u32, Vec<i64>),
}

impl PlanKey {
    pub(crate) fn new(
        input: usize,
        group: u64,
        presentation: PresentationId,
        key: &IntegralKey,
    ) -> Self {
        let powers = key.powers();
        Self {
            input,
            group,
            cluster: 0,
            weight: weight(powers),
            order: (complexity(powers), presentation.0, powers.to_vec()),
        }
    }
}

/// One chunk: plan keys (inputs) grouped, in plan order.
#[derive(Clone, Debug)]
pub(crate) struct Chunk {
    pub(crate) keys: Vec<PlanKey>,
    /// How many times it was halved from a first-plan chunk.
    pub(crate) depth: u32,
}

impl Chunk {
    pub(crate) fn groups(&self) -> usize {
        let mut count = 0;
        let mut last = None;
        for key in &self.keys {
            if last != Some(key.group) {
                count += 1;
                last = Some(key.group);
            }
        }
        count
    }

    pub(crate) fn weight(&self) -> f64 {
        self.keys.iter().map(|key| key.weight).sum()
    }

    /// Two halves: whole DAG clusters when it holds several (fit-first: the
    /// first halving of a whole call keeps a covering node with the nodes it
    /// covers), else whole groups when it holds several, else its
    /// complexity-sorted keys cut at half the weight. `None` for one key.
    pub(crate) fn halves(&self) -> Option<(Chunk, Chunk)> {
        if self.keys.len() < 2 {
            return None;
        }
        let total = self.weight();
        // The boundary nearest half the weight among the positions where
        // `boundary(previous, next)` holds.
        let nearest = |boundary: &dyn Fn(&PlanKey, &PlanKey) -> bool| {
            let mut best: Option<(f64, usize)> = None;
            let mut prefix = 0.0;
            for at in 1..self.keys.len() {
                prefix += self.keys[at - 1].weight;
                if boundary(&self.keys[at - 1], &self.keys[at]) {
                    let distance = (prefix - total / 2.0).abs();
                    if best.is_none_or(|(d, _)| distance < d) {
                        best = Some((distance, at));
                    }
                }
            }
            best.map(|(_, at)| at)
        };
        // Whole DAG clusters first (a covering node keeps the nodes it
        // covers: its walk reaches their keys anyway), then whole groups,
        // then one group's complexity-sorted keys at half the weight.
        let cut = if let Some(at) = nearest(&|a, b| a.cluster != b.cluster) {
            at
        } else if let Some(at) = nearest(&|a, b| a.group != b.group) {
            at
        } else {
            let mut prefix = 0.0;
            let mut at = self.keys.len() - 1;
            for (index, key) in self.keys.iter().enumerate() {
                prefix += key.weight;
                if prefix >= total / 2.0 {
                    at = index + 1;
                    break;
                }
            }
            at.clamp(1, self.keys.len() - 1)
        };
        let (left, right) = self.keys.split_at(cut);
        Some((
            Chunk {
                keys: left.to_vec(),
                depth: self.depth + 1,
            },
            Chunk {
                keys: right.to_vec(),
                depth: self.depth + 1,
            },
        ))
    }
}

/// The first plan. Groups (owner classes) are taken by their largest key
/// (most lines first, then the group id); keys inside a group by complexity.
/// `covers[g]` holds the groups whose sectors lie below `g` in the library
/// DAG (its walk reaches them). CLUSTERS: a group joins the first cluster
/// whose cover holds it, else it opens one; a cluster's keys cost about the
/// walk of its first group (measured on a template top: its 90 keys recorded
/// as many operations as the whole call of 909). Clusters are packed whole,
/// first fit, up to `max_keys` (and `max_weight` when positive); a cluster
/// above the caps is packed group by group; a group above the caps is cut
/// into contiguous slices: near-equal ones of at most `max_keys`, or (with a
/// weight cap) slices filled up to both caps, so the heavy keys at the end of
/// a node share the smallest slices. A call within the caps is one chunk.
pub(crate) fn plan(
    mut keys: Vec<PlanKey>,
    max_keys: usize,
    max_weight: f64,
    covers: &BTreeMap<u64, std::collections::BTreeSet<u64>>,
) -> Vec<Chunk> {
    let max_keys = max_keys.max(1);
    let capped = max_weight > 0.0;
    let fits = |count: usize, weight: f64| count <= max_keys && (!capped || weight <= max_weight);
    keys.sort_by(|a, b| {
        a.group
            .cmp(&b.group)
            .then_with(|| a.order.cmp(&b.order))
            .then(a.input.cmp(&b.input))
    });
    let mut groups: BTreeMap<u64, Vec<PlanKey>> = BTreeMap::new();
    for key in keys {
        groups.entry(key.group).or_default().push(key);
    }
    let mut order: Vec<(u32, u64)> = groups
        .iter()
        .map(|(group, keys)| {
            (
                keys.iter().map(|key| key.order.0.3).max().unwrap_or(0),
                *group,
            )
        })
        .collect();
    order.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    // Clusters of groups (a cover and what it covers), in order.
    let mut clusters: Vec<(Vec<u64>, std::collections::BTreeSet<u64>)> = Vec::new();
    for (_, id) in order {
        match clusters.iter_mut().find(|(_, cover)| cover.contains(&id)) {
            Some((members, cover)) => {
                members.push(id);
                if let Some(more) = covers.get(&id) {
                    cover.extend(more.iter().copied());
                }
            }
            None => clusters.push((vec![id], covers.get(&id).cloned().unwrap_or_default())),
        }
    }
    struct Open {
        keys: Vec<PlanKey>,
        weight: f64,
    }
    let mut chunks: Vec<Open> = Vec::new();
    let mut sliced: Vec<(usize, Chunk)> = Vec::new();
    let place = |chunks: &mut Vec<Open>, part: Vec<PlanKey>, weight: f64| match chunks
        .iter_mut()
        .find(|chunk| fits(chunk.keys.len() + part.len(), chunk.weight + weight))
    {
        Some(chunk) => {
            chunk.weight += weight;
            chunk.keys.extend(part);
        }
        None => chunks.push(Open { keys: part, weight }),
    };
    for (cluster, (members, _)) in clusters.into_iter().enumerate() {
        let cluster = u32::try_from(cluster).unwrap_or(u32::MAX);
        let parts: Vec<(Vec<PlanKey>, f64)> = members
            .iter()
            .map(|id| {
                let mut keys = groups.remove(id).unwrap_or_default();
                for key in &mut keys {
                    key.cluster = cluster;
                }
                let weight = keys.iter().map(|key| key.weight).sum();
                (keys, weight)
            })
            .collect();
        let count: usize = parts.iter().map(|(keys, _)| keys.len()).sum();
        let weight: f64 = parts.iter().map(|(_, weight)| weight).sum();
        if fits(count, weight) {
            place(
                &mut chunks,
                parts.into_iter().flat_map(|(keys, _)| keys).collect(),
                weight,
            );
            continue;
        }
        for (group, group_weight) in parts {
            if fits(group.len(), group_weight) {
                place(&mut chunks, group, group_weight);
                continue;
            }
            // A group above the caps: slices, placed where the group stands.
            let at = chunks.len();
            if capped {
                let mut slice: Vec<PlanKey> = Vec::new();
                let mut slice_weight = 0.0;
                for key in group {
                    if !slice.is_empty() && !fits(slice.len() + 1, slice_weight + key.weight) {
                        sliced.push((
                            at,
                            Chunk {
                                keys: std::mem::take(&mut slice),
                                depth: 0,
                            },
                        ));
                        slice_weight = 0.0;
                    }
                    slice_weight += key.weight;
                    slice.push(key);
                }
                if !slice.is_empty() {
                    sliced.push((
                        at,
                        Chunk {
                            keys: slice,
                            depth: 0,
                        },
                    ));
                }
            } else {
                let slices = group.len().div_ceil(max_keys);
                let base = group.len() / slices;
                let extra = group.len() % slices;
                let mut keys = group.into_iter();
                for slice in 0..slices {
                    let size = base + usize::from(slice < extra);
                    sliced.push((
                        at,
                        Chunk {
                            keys: keys.by_ref().take(size).collect(),
                            depth: 0,
                        },
                    ));
                }
            }
        }
    }
    // Open chunks in creation order, each group's slices where it stood.
    let mut out = Vec::new();
    let mut sliced = sliced.into_iter().peekable();
    for (index, chunk) in chunks.into_iter().enumerate() {
        while let Some((_, slice)) = sliced.next_if(|(at, _)| *at <= index) {
            out.push(slice);
        }
        out.push(Chunk {
            keys: chunk.keys,
            depth: 0,
        });
    }
    out.extend(sliced.map(|(_, slice)| slice));
    out
}

/// Canonical order of two conditions ([`PChunkGuards::Sorted`]).
pub(crate) fn condition_order(a: &Coefficient, b: &Coefficient) -> std::cmp::Ordering {
    let key = |c: &Coefficient| {
        (
            c.numerator.exponents.clone(),
            c.numerator.coefficients.clone(),
            c.denominator.exponents.clone(),
            c.denominator.coefficients.clone(),
        )
    };
    key(a).cmp(&key(b))
}

/// Adds the work counters of one chunk's progress to `total`: counts are
/// summed, peaks and phase counts are the largest.
pub(crate) fn merge_progress(
    total: &mut crate::solver::CandidateOrderedReductionProgress,
    part: &crate::solver::CandidateOrderedReductionProgress,
) {
    let add = |a: &mut usize, b: usize| *a = a.saturating_add(b);
    add(&mut total.input_keys, part.input_keys);
    add(&mut total.terminal_keys, part.terminal_keys);
    add(&mut total.emitted_terms, part.emitted_terms);
    add(&mut total.merged_terms, part.merged_terms);
    add(&mut total.cancelled_terms, part.cancelled_terms);
    add(&mut total.terminal_merges, part.terminal_merges);
    add(
        &mut total.terminal_cancellations,
        part.terminal_cancellations,
    );
    add(&mut total.processed_keys, part.processed_keys);
    add(&mut total.step_cache_hits, part.step_cache_hits);
    add(&mut total.step_cache_misses, part.step_cache_misses);
    total.peak_frontier_keys = total.peak_frontier_keys.max(part.peak_frontier_keys);
    total.peak_frontier_coefficient_monomials = total
        .peak_frontier_coefficient_monomials
        .max(part.peak_frontier_coefficient_monomials);
    total.peak_terminal_coefficient_monomials = total
        .peak_terminal_coefficient_monomials
        .max(part.peak_terminal_coefficient_monomials);
    total.completed_phases = total.completed_phases.max(part.completed_phases);
    total.total_phases = total.total_phases.max(part.total_phases);
    total.phase_kind = part.phase_kind;
}

pub(crate) fn gib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1u32 << 30)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two forking tests of this module never run side by side: a
    /// child forked by one would inherit the other's descriptor between
    /// its open and its flock, a lock no scan in the child can see (the
    /// limit stated in the docs; measured once in the parallel run).
    static FORKING_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn key(input: usize, group: u64, powers: &[i64]) -> PlanKey {
        PlanKey::new(
            input,
            group,
            PresentationId(0),
            &IntegralKey::try_new(powers.iter().copied()).unwrap(),
        )
    }

    /// A child closes its copy of a locked descriptor; the parent's lock
    /// then goes with the parent's own release (a new open of the file can
    /// take the lock while the child still runs).
    ///
    /// In the default run since batch 5 (CH-10): its child only lists and
    /// closes descriptors (glibc's allocator is fork-safe) and the parent
    /// waits for it at most 30 s, then kills it and fails.
    #[test]
    fn a_forked_child_drops_inherited_locks() {
        let _alone = FORKING_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        use std::os::fd::AsRawFd;
        let dir = std::env::temp_dir().join(format!("rustred-chunk-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lock");
        let held = std::fs::File::create(&path).unwrap();
        // SAFETY: flock on a descriptor we own.
        assert_eq!(
            unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let mut fds = [0i32; 2];
        // SAFETY: a pipe into a local array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: the child only closes descriptors, writes one byte, sleeps and leaves with _exit.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            unsafe { libc::close(fds[0]) };
            let closed = close_inherited_locks(fds[1]) as u8;
            unsafe {
                libc::write(fds[1], (&closed as *const u8).cast(), 1);
                libc::sleep(10);
                libc::_exit(0);
            }
        }
        unsafe { libc::close(fds[1]) };
        // CH-10: a child that does not answer in 30 s is killed and the test
        // fails (it never waits for ever).
        let mut ready = libc::pollfd {
            fd: fds[0],
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll on one descriptor we own.
        if unsafe { libc::poll(&mut ready, 1, 30_000) } != 1 {
            // SAFETY: killing and reaping our own child.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
            panic!("the forked child did not answer within 30 s");
        }
        let mut closed = 0u8;
        // SAFETY: reading one byte into a local.
        assert_eq!(
            unsafe { libc::read(fds[0], (&mut closed as *mut u8).cast(), 1) },
            1
        );
        assert!(
            closed >= 1,
            "the child closed its copy of the locked descriptor"
        );
        drop(held);
        let again = std::fs::File::open(&path).unwrap();
        // The child still runs (it sleeps 10 s); the lock is free once the
        // parent released it. Up to 5 s: a sibling child forked by another
        // test between the open and the flock above holds a copy no scan can
        // see, until it ends.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let free = loop {
            // SAFETY: flock on a descriptor we own.
            if unsafe { libc::flock(again.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        // SAFETY: our own child: still alive (it sleeps), killed and reaped.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
            libc::close(fds[0]);
        }
        assert!(free, "the lock is free while the child runs");
        assert!(alive, "the child was still running when the lock was taken");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R-N12: malformed chunk variables are refused, not read as off.
    #[test]
    fn malformed_chunk_variables_are_refused() {
        let parse = |pairs: &[(&str, &str)]| {
            let map: BTreeMap<String, String> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            PChunking::parse_environment(|name| map.get(name).cloned())
        };
        assert_eq!(parse(&[]), Ok(None));
        assert_eq!(parse(&[("RUSTRED_P_CHUNK_MEMORY_GB", "off")]), Ok(None));
        assert_eq!(parse(&[("RUSTRED_P_CHUNK_MEMORY_GB", " 0 ")]), Ok(None));
        let on = parse(&[
            ("RUSTRED_P_CHUNK_MEMORY_GB", "48"),
            ("RUSTRED_P_CHUNK_MAX_KEYS", "100"),
            ("RUSTRED_P_CHUNK_MAX_WEIGHT", "1e4"),
            ("RUSTRED_P_CHUNK_GUARDS", "sorted"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(on.memory_bound_bytes, 48 << 30);
        assert_eq!(
            (on.max_keys, on.max_weight, on.guards),
            (100, 1e4, PChunkGuards::Sorted)
        );
        for (name, value) in [
            ("RUSTRED_P_CHUNK_MEMORY_GB", "48G"),
            ("RUSTRED_P_CHUNK_MEMORY_GB", "-1"),
            ("RUSTRED_P_CHUNK_MEMORY_GB", "inf"),
            ("RUSTRED_P_CHUNK_MAX_KEYS", "0"),
            ("RUSTRED_P_CHUNK_MAX_KEYS", "4k"),
            ("RUSTRED_P_CHUNK_MAX_WEIGHT", "-2"),
            ("RUSTRED_P_CHUNK_GUARDS", "sort"),
        ] {
            let error = parse(&[(name, value)]).unwrap_err();
            assert!(error.contains(name), "{error}");
        }
        // Checked also with chunking off.
        assert!(
            parse(&[
                ("RUSTRED_P_CHUNK_MEMORY_GB", "off"),
                ("RUSTRED_P_CHUNK_GUARDS", "x")
            ])
            .is_err()
        );
        // CH-5: 0.0 is off; the five tuning variables refused alike; their
        // words in any case; a value that is not UTF-8 (read with U+FFFD).
        assert_eq!(parse(&[("RUSTRED_P_CHUNK_MEMORY_GB", "0.0")]), Ok(None));
        // A negative zero is zero (an IEEE == test in the `Ok(0.0)` guard): off (batch 6, F8).
        assert_eq!(parse(&[("RUSTRED_P_CHUNK_MEMORY_GB", "-0")]), Ok(None));
        // Fit-first: no key cap by default, from the constructor and the environment.
        assert_eq!(PChunking::with_bound_gib(48.0).max_keys, usize::MAX);
        assert_eq!(
            parse(&[("RUSTRED_P_CHUNK_MEMORY_GB", "48")])
                .unwrap()
                .unwrap()
                .max_keys,
            usize::MAX
        );
        for (name, value) in [
            ("RUSTRED_P_CHUNK_ISOLATE", "maybe"),
            ("RUSTRED_P_CHUNK_PROBE_HARDEST", "2"),
            ("RUSTRED_P_CHUNK_WEIGHT_BASE", "0.5"),
            ("RUSTRED_P_CHUNK_REPEAT_SPLIT", "3"),
            ("RUSTRED_P_CHUNK_STALL_SECONDS", "0"),
        ] {
            let error = parse(&[("RUSTRED_P_CHUNK_MEMORY_GB", "48"), (name, value)]).unwrap_err();
            assert!(error.contains(name), "{error}");
        }
        assert!(parse(&[("RUSTRED_P_CHUNK_MEMORY_GB", "4\u{FFFD}8")]).is_err());
        let lookup = |pairs: &[(&str, &str)]| {
            let map: BTreeMap<String, String> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            PChunkTuning::parse(&move |name: &str| map.get(name).cloned())
        };
        let tuned = lookup(&[
            ("RUSTRED_P_CHUNK_ISOLATE", "OFF"),
            ("RUSTRED_P_CHUNK_PROBE_HARDEST", "no"),
            ("RUSTRED_P_CHUNK_WEIGHT_BASE", "1.5"),
            ("RUSTRED_P_CHUNK_REPEAT_SPLIT", "4"),
            ("RUSTRED_P_CHUNK_STALL_SECONDS", "60"),
        ])
        .unwrap();
        assert_eq!(
            tuned,
            PChunkTuning {
                isolate: false,
                probe_hardest: false,
                weight_base: 1.5,
                repeat_split: 4,
                stall_seconds: 60,
            }
        );
        assert_eq!(lookup(&[]).unwrap(), PChunkTuning::default());
        let off = parse(&[
            ("RUSTRED_P_CHUNK_MEMORY_GB", "48"),
            ("RUSTRED_P_CHUNK_ISOLATE", "Off"),
        ])
        .unwrap()
        .unwrap();
        assert!(!off.isolate);
    }

    /// CH-1..CH-3: a chunk's child stuck on a lock another thread held at the
    /// fork is ended by the watchdog: by SIGTERM in a host that ignores
    /// SIGTERM (the child resets it), by SIGKILL after the grace when the
    /// child ignores SIGTERM itself. Both within seconds (stall 1 s, grace 1 s).
    #[test]
    fn a_stuck_child_is_ended_by_the_watchdog() {
        let _alone = FORKING_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        static HELD: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let describe = |outcome: &ChildOutcome| match outcome {
            ChildOutcome::Done(_) => "done".to_owned(),
            ChildOutcome::Stopped => "stopped".to_owned(),
            ChildOutcome::Failed(text) => format!("failed: {text}"),
            ChildOutcome::Lost {
                signal,
                stalled,
                detail,
            } => format!("lost {signal:?} stalled {stalled}: {detail}"),
        };
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = HELD
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();
        let sampler = AnonSampler::start_with(1, 1);
        assert!(sampler.has_watchdog());
        let started = Instant::now();
        // (a) The host ignores SIGTERM.
        // SAFETY: setting and restoring this process's disposition.
        let previous = unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
        let outcome = run_forked(u64::MAX, None, &sampler, || {
            let _guard = HELD.lock();
            Ok(Vec::new())
        })
        .unwrap();
        // SAFETY: restoring the disposition saved above.
        unsafe { libc::signal(libc::SIGTERM, previous) };
        assert!(
            matches!(
                outcome,
                ChildOutcome::Lost {
                    signal: Some(libc::SIGTERM),
                    stalled: true,
                    ..
                }
            ),
            "{}",
            describe(&outcome)
        );
        // (b) The child ignores SIGTERM itself.
        let outcome = run_forked(u64::MAX, None, &sampler, || {
            // SAFETY: this child's own disposition.
            unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
            let _guard = HELD.lock();
            Ok(Vec::new())
        })
        .unwrap();
        assert!(
            matches!(
                outcome,
                ChildOutcome::Lost {
                    signal: Some(libc::SIGKILL),
                    stalled: true,
                    ..
                }
            ),
            "{}",
            describe(&outcome)
        );
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
        release_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    /// CH-4: a call held on another thread counts as another call; the calls
    /// of this thread never do.
    #[test]
    fn other_calls_are_those_of_other_threads() {
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            let _call = PCallGuard::enter();
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        held_rx.recv().unwrap();
        assert!(other_calls_in_progress() >= 1);
        let _mine = PCallGuard::enter();
        let _again = PCallGuard::enter();
        assert_eq!(CALLS_HERE.with(Cell::get), 2);
        release_tx.send(()).unwrap();
        other.join().unwrap();
    }

    #[test]
    fn this_process_has_cpu_ticks() {
        assert!(cpu_ticks_of(std::process::id() as i32).is_some());
    }

    #[test]
    fn rss_anon_is_parsed_in_bytes() {
        assert_eq!(parse_anon("Name:\tx\nRssAnon:\t  123 kB\n"), Ok(123 * 1024));
        assert!(parse_anon("RssAnon: 1 MB\n").is_err());
        assert!(parse_anon("VmRSS: 1 kB\n").is_err());
        assert!(anon_bytes().unwrap() > 0);
    }

    #[test]
    fn whole_groups_are_packed_and_a_large_group_is_cut_below_the_node() {
        let mut keys = Vec::new();
        // group 7: three keys; group 3: two; group 9: five (above the cap 4)
        for i in 0..3 {
            keys.push(key(keys.len(), 7, &[1, 1, -(i as i64)]));
        }
        for i in 0..2 {
            keys.push(key(keys.len(), 3, &[1, 2 + i as i64, 0]));
        }
        for i in 0..5 {
            keys.push(key(keys.len(), 9, &[1, 1 + (4 - i) as i64, 0]));
        }
        let chunks = plan(keys.clone(), 4, 0.0, &BTreeMap::new());
        let shape: Vec<Vec<u64>> = chunks
            .iter()
            .map(|c| c.keys.iter().map(|k| k.group).collect())
            .collect();
        // whole groups packed first fit; the large group sliced where it stands
        assert_eq!(
            shape,
            vec![vec![3, 3], vec![7, 7, 7], vec![9, 9, 9], vec![9, 9]]
        );
        // inside group 9, by complexity: the dottiest keys come last
        let dots: Vec<i64> = chunks[2..]
            .iter()
            .flat_map(|c| c.keys.iter().map(|k| k.order.2[1]))
            .collect();
        assert_eq!(dots, vec![1, 2, 3, 4, 5]);
        // a weight cap of 2^-9 (2-line keys weigh 2^(2 + dots + rank - 14)):
        // group 9 (dots 0..4: 1, 2, 4, 8, 16 x 2^-12) is sliced by weight,
        // its two heaviest keys alone at its end
        let chunks = plan(keys, 4, 2f64.powi(-9), &BTreeMap::new());
        let sizes: Vec<(u64, usize)> = chunks
            .iter()
            .map(|c| (c.keys[0].group, c.keys.len()))
            .collect();
        assert_eq!(sizes, vec![(3, 2), (7, 3), (9, 3), (9, 1), (9, 1)]);
    }

    #[test]
    fn a_covered_group_joins_the_chunk_of_its_cover() {
        // group 5: two 3-line keys whose walk covers group 8; groups 6 and 8:
        // two 2-line keys each; cap 4 keys.
        let keys = vec![
            key(0, 6, &[1, 1, 0]),
            key(1, 6, &[1, 1, 0]),
            key(2, 8, &[1, 1, 0]),
            key(3, 8, &[1, 1, 0]),
            key(4, 5, &[1, 1, 1]),
            key(5, 5, &[1, 1, 1]),
        ];
        let covers = BTreeMap::from([(5u64, std::collections::BTreeSet::from([8u64]))]);
        let chunks = plan(keys.clone(), 4, 0.0, &covers);
        let shape: Vec<Vec<u64>> = chunks
            .iter()
            .map(|c| c.keys.iter().map(|k| k.group).collect())
            .collect();
        assert_eq!(shape, vec![vec![5, 5, 8, 8], vec![6, 6]]);
        // with room, the uncovered group joins the covering chunk: one chunk
        let chunks = plan(keys.clone(), 6, 0.0, &covers);
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0].keys.iter().map(|k| k.group).collect::<Vec<_>>(),
            [5, 5, 8, 8, 6, 6]
        );
        // without the cover relation: by lines, then packed by count
        let chunks = plan(keys, 4, 0.0, &BTreeMap::new());
        let shape: Vec<Vec<u64>> = chunks
            .iter()
            .map(|c| c.keys.iter().map(|k| k.group).collect())
            .collect();
        assert_eq!(shape, vec![vec![5, 5, 6, 6], vec![8, 8]]);
    }

    #[test]
    fn halves_keep_clusters_whole_before_groups() {
        // Clusters 0 = {groups 1, 2} and 1 = {group 3}: the group boundary
        // 1|2 is nearer half the weight, the cut takes the cluster one.
        let mut keys = vec![
            key(0, 1, &[1, 1, 0]),
            key(1, 2, &[1, 1, 0]),
            key(2, 2, &[1, 1, 0]),
            key(3, 3, &[1, 1, 0]),
        ];
        for (key, cluster) in keys.iter_mut().zip([0, 0, 0, 1]) {
            key.cluster = cluster;
        }
        let (left, right) = Chunk { keys, depth: 0 }.halves().unwrap();
        assert_eq!(
            left.keys.iter().map(|k| k.group).collect::<Vec<_>>(),
            [1, 2, 2]
        );
        assert_eq!(right.keys.iter().map(|k| k.group).collect::<Vec<_>>(), [3]);
        // A whole-call plan (fit-first: max_keys usize::MAX) is one chunk
        // whose keys carry their clusters.
        let keys = vec![
            key(0, 1, &[1, 1, 0]),
            key(1, 2, &[1, 1, 0]),
            key(2, 3, &[1, 1, 0]),
        ];
        let mut covers = BTreeMap::new();
        covers.insert(
            1u64,
            [2u64]
                .into_iter()
                .collect::<std::collections::BTreeSet<u64>>(),
        );
        let chunks = plan(keys, usize::MAX, 0.0, &covers);
        assert_eq!(chunks.len(), 1);
        let clusters: Vec<u32> = chunks[0].keys.iter().map(|k| k.cluster).collect();
        assert_eq!(
            clusters
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            2,
            "{clusters:?}"
        );
    }

    #[test]
    fn halves_keep_groups_whole_then_cut_by_weight() {
        let keys = vec![
            key(0, 1, &[1, 1, 0]),
            key(1, 1, &[1, 1, 0]),
            key(2, 2, &[1, 1, -1]),
            key(3, 2, &[1, 1, -1]),
        ];
        let chunk = Chunk { keys, depth: 0 };
        let (left, right) = chunk.halves().unwrap();
        assert_eq!(
            left.keys.iter().map(|k| k.group).collect::<Vec<_>>(),
            [1, 1]
        );
        assert_eq!(
            right.keys.iter().map(|k| k.group).collect::<Vec<_>>(),
            [2, 2]
        );
        // one group: the heavy key alone on the right
        let keys = vec![
            key(0, 5, &[1, 1, 0]),
            key(1, 5, &[1, 1, 0]),
            key(2, 5, &[1, 1, 0]),
            key(3, 5, &[1, 6, -3]),
        ];
        let (left, right) = Chunk { keys, depth: 0 }.halves().unwrap();
        assert_eq!((left.keys.len(), right.keys.len()), (3, 1));
        assert_eq!(right.depth, 1);
        assert!(
            Chunk {
                keys: vec![key(0, 5, &[1, 1, 0])],
                depth: 0
            }
            .halves()
            .is_none()
        );
    }

    #[test]
    fn a_probe_trips_above_its_bound_only() {
        let probe = ChunkProbe::new(100, Some(50));
        assert_eq!(probe.read(), Ok(50));
        assert!(!probe.tripped());
        let probe = ChunkProbe::new(100, Some(150));
        assert!(run_armed(&probe, || {
            assert!(armed_here());
            symbolica::utils::resources::checkpoint().is_err()
        }));
        assert!(probe.tripped());
        assert!(!armed_here());
        assert_eq!(probe.peak(), 150);
    }

    /// Batch 6 (item 2): with the chunk's monitor clock (no clock read per
    /// call), a reading that grows fast is still seen within about one
    /// monitor interval of crossing the bound, while the chunk makes many
    /// checks (as Symbolica's per-allocation checks do); and between two
    /// ticks the cached reading is returned without a new reading.
    #[test]
    fn a_fast_growing_reading_is_stopped_within_one_monitor_interval() {
        use std::time::Duration;
        let start: u64 = 1 << 30;
        let bound = start + (256 << 20);
        let source = Arc::new(AtomicU64::new(start));
        let probe = ChunkProbe::with_source(bound, Arc::clone(&source));
        // 4 MiB per ms: the bound is crossed after ~64 ms.
        let per_ms: u64 = 4 << 20;
        let (crossed, stopped) = run_armed(&probe, || {
            assert!(probe.ticking.load(Ordering::Relaxed) > 0, "the ticker runs");
            let began = Instant::now();
            let mut crossed = None;
            loop {
                let ms = u64::try_from(began.elapsed().as_millis()).unwrap();
                let value = start + ms * per_ms;
                source.store(value, Ordering::Relaxed);
                if value > bound && crossed.is_none() {
                    crossed = Some(Instant::now());
                }
                for _ in 0..1000 {
                    if symbolica::utils::resources::checkpoint().is_err() {
                        return (crossed, Instant::now());
                    }
                }
                assert!(began.elapsed() < Duration::from_secs(10), "never stopped");
            }
        });
        let crossed = crossed.expect("stopped only after the crossing");
        let late = stopped.saturating_duration_since(crossed);
        println!("monitor: stopped {late:?} after the crossing");
        assert!(
            late < Duration::from_millis(250),
            "seen {late:?} after the crossing (monitor interval ~50 ms)"
        );
        assert!(probe.tripped());
        assert_eq!(
            probe.ticking.load(Ordering::Relaxed),
            0,
            "the ticker stopped"
        );
        // A chunk that panics: the ticker is still stopped and joined.
        let probe = ChunkProbe::with_source(u64::MAX, Arc::new(AtomicU64::new(1)));
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_armed(&probe, || {
                assert!(probe.ticking.load(Ordering::Relaxed) > 0);
                panic!("a chunk's panic (test)")
            })
        }));
        assert!(unwound.is_err());
        assert_eq!(
            probe.ticking.load(Ordering::Relaxed),
            0,
            "joined on unwinding"
        );
        // Between ticks: the cached reading, not a new one.
        let source = Arc::new(AtomicU64::new(7));
        let probe = ChunkProbe::with_source(u64::MAX, Arc::clone(&source));
        probe.ticking.fetch_add(1, Ordering::Relaxed);
        assert_eq!(probe.read(), Ok(7));
        source.store(9, Ordering::Relaxed);
        assert_eq!(probe.read(), Ok(7), "no tick: the cached reading");
        probe.tick.fetch_add(MONITOR_TICKS, Ordering::Relaxed);
        assert_eq!(probe.read(), Ok(9), "an interval of ticks: a new reading");
        // A process forked while the chunk runs (its child handler ran): no
        // ticker there, so the clock path, not the cached reading. Read once
        // the clock path's own 50 ms cache has run out (its clock starts at
        // its first call, and this probe has never used it).
        source.store(11, Ordering::Relaxed);
        forked_child();
        let _ = clock_ns();
        std::thread::sleep(Duration::from_nanos(MONITOR_INTERVAL_NS + 10_000_000));
        assert_eq!(probe.read(), Ok(11), "a forked child: the clock path");
    }
}
