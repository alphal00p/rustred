//! From the terminals of a sweep to the masters of a library.
//!
//! Every terminal is a request of its own. Requests run side by side as far as the
//! memory that they are expected to need fits. With a directory, the result of every
//! terminal is kept there as soon as it is known, and is not computed again: not
//! after an interruption, and not for another sweep of the same presentation.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

use serde::{Deserialize, Serialize};

use crate::algebra::{Coefficient, CoefficientContext};
use crate::family::IntegralKey;
use crate::reduction::{
    ModularCommon, OrderedSchedulerOptions, OrderedWeightArithmetic, PolynomialOptions,
    ReductionLimits,
};

use super::basis::parse_coefficient;
use super::error::PError;
use super::library::{
    PBasis, PLibrary, POutsideKey, PReduction, PReductionRequest, PStatistics, PTerm,
    PUncoveredPolicy,
};
use super::sweep::{Context, PSweepFailureKind, file_limits, fraction};
use super::tag::GammaTag;
use super::{PTerminalId, PresentationId};

const SCHEMA: &str = "rustred.tangent-sweep-masters.v1";

/// How to run [`PLibrary::sweep_terminals_with`].
#[derive(Clone, Copy, Debug, Default)]
pub struct PTerminalOptions<'a> {
    /// Keys in work at a time (0: the caller's rayon pool threads shared out
    /// among requests of `threads` threads each, at least one key; 1: on the
    /// calling thread).
    pub workers: usize,
    /// Directory of the finished results.
    pub directory: Option<&'a Path>,
    /// Memory for the requests that run side by side, in gigabytes; `None` for four
    /// fifths of what the machine and the limits of the process leave. A request
    /// that is expected to need more runs alone.
    pub memory_gb: Option<f64>,
    /// Keep the results of a package without a content digest in the directory.
    /// They are then told from those of other tables by the identity of the library
    /// alone: the caller answers for an identity that changes with the tables.
    pub trust_identity: bool,
    /// Threads of each key's request: its forward walk (from 2 on the journaled
    /// pass) and its replay modulo primes. 0 and 1 (the default): one thread;
    /// at most [`Self::MAX_THREADS`] (a larger value is taken as that).
    /// Results are the same for every value; the memory of the requests that run
    /// side by side is budgeted as for one thread.
    pub threads: usize,
    /// memlow3: bound on the points that the replay batches of each key's request
    /// hold at the same time (`ModularCommon::replay_points`; 0, the default: no
    /// bound, the thread count decides, unless the process default
    /// `RUSTRED_REPLAY_POINTS` is set). Schedule only: results are the same.
    pub replay_points: usize,
    /// memlow3: the same bound as memory of the replay's per-point arrays, in
    /// gigabytes (GiB, `ModularCommon::replay_memory_mb`; `None`: no bound unless
    /// the process default `RUSTRED_REPLAY_MEMORY_GB` is set). The trace and the
    /// rest of the request come on top. With both, the smaller.
    pub replay_memory_gb: Option<f64>,
    /// opcount1 grouped rows: keys per request. 0 and 1 (the default): every
    /// key is a request of its own. From 2 on, the keys left to reduce are
    /// taken in their order (most lines first) in groups of this many, and
    /// each group is ONE request through [`PLibrary::reduce_channels_per_input`]:
    /// one forward walk over a random mix of the group's keys, one replay per
    /// key; every key's result, and so its row, is that of its own request
    /// (a group whose channel replay fails is reduced key by key). A group is
    /// budgeted at the largest expected memory of its keys.
    pub group: usize,
}

impl PTerminalOptions<'_> {
    /// The most threads of one key's request (`threads`): far above the cores
    /// of any node we run on; a value beyond it is a mistake, not a request.
    pub const MAX_THREADS: usize = 1024;

    /// The threads of each key's request: `threads` between 1 and
    /// [`Self::MAX_THREADS`].
    fn request_threads(&self) -> usize {
        self.threads.clamp(1, Self::MAX_THREADS)
    }
}

/// The memory that the tables are expected to need for a key, in gigabytes, beyond
/// the library itself: measured on the terminals of a five-loop top without a
/// triangle (one dot at 12 lines 20, at 13 lines more than 60; a numerator or two
/// dots at 14 lines more than 80).
fn expected_gb(loops: u8, powers: &[i64]) -> f64 {
    let lines = powers.iter().filter(|&&power| power > 0).count();
    let dots: i64 = powers.iter().map(|&power| (power - 1).max(0)).sum();
    let rank: i64 = powers.iter().map(|&power| (-power).max(0)).sum();
    if loops < 5 {
        return 2.0;
    }
    let missing = (3 * usize::from(loops) - 1).saturating_sub(lines);
    match (missing, dots + 2 * rank) {
        (0, 2..) => 150.0,
        (1, 1..) => 100.0,
        (2, 1..) => 20.0,
        (0 | 1, _) => 10.0,
        _ => 5.0,
    }
}

/// Four fifths of the memory that the machine, and the control groups of the
/// process, leave, in gigabytes.
fn free_gb() -> Option<f64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))?;
    let kilobytes: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    let mut free = kilobytes * 1024.0;
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let own = own.lines().find_map(|line| line.strip_prefix("0::"));
    let mut group = own.map(|own| PathBuf::from(format!("/sys/fs/cgroup{own}")));
    while let Some(path) = group {
        let number = |name: &str| -> Option<f64> {
            let text = std::fs::read_to_string(path.join(name)).ok()?;
            text.trim().parse().ok()
        };
        if let (Some(most), Some(used)) = (number("memory.max"), number("memory.current")) {
            free = free.min(most - used);
        }
        group = path
            .parent()
            .filter(|parent| parent.starts_with("/sys/fs/cgroup"))
            .map(Path::to_path_buf);
    }
    Some(0.8 * free.max(0.0) / 1e9)
}

/// The tasks that are left and those that run.
struct Queue {
    pending: Vec<usize>,
    running: usize,
    gigabytes: f64,
    stop: bool,
}

/// A task that runs; a task that panics stops the others like one that fails.
struct Running<'a> {
    queue: &'a Mutex<Queue>,
    changed: &'a Condvar,
    gigabytes: f64,
    good: bool,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let mut state = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.running -= 1;
        state.gigabytes -= self.gigabytes;
        state.stop |= !self.good;
        drop(state);
        self.changed.notify_all();
    }
}

/// Run the tasks `0 .. count` on some threads (the calling one when it is one). A
/// task starts when the sum of the expected memory of those that run stays within
/// the limit, or when none runs; the first in the order that fits is the next.
/// After a task that returns `false` no other starts.
fn side_by_side(
    count: usize,
    workers: usize,
    limit: f64,
    expected: impl Fn(usize) -> f64 + Sync,
    task: impl Fn(usize) -> bool + Sync,
) {
    let queue = Mutex::new(Queue {
        pending: (0..count).collect(),
        running: 0,
        gigabytes: 0.0,
        stop: false,
    });
    let changed = Condvar::new();
    let next = || -> Option<usize> {
        let mut state = queue.lock().expect("queue");
        loop {
            if state.stop || state.pending.is_empty() {
                return None;
            }
            let fits = state.pending.iter().position(|&index| {
                state.running == 0 || state.gigabytes + expected(index) <= limit
            });
            if let Some(position) = fits {
                let index = state.pending.remove(position);
                state.running += 1;
                state.gigabytes += expected(index);
                return Some(index);
            }
            state = changed.wait(state).expect("queue");
        }
    };
    let work = || {
        while let Some(index) = next() {
            let mut running = Running {
                queue: &queue,
                changed: &changed,
                gigabytes: expected(index),
                good: false,
            };
            running.good = task(index);
        }
        changed.notify_all();
    };
    if workers <= 1 {
        work();
        return;
    }
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(work);
        }
    });
}

/// What the rows of a file are of; another library has another file.
#[derive(Serialize)]
struct Header<'a> {
    schema: &'static str,
    library: String,
    content: Option<&'a str>,
    presentation: &'a str,
}

/// The reduction of one key.
#[derive(Serialize, Deserialize)]
struct Row {
    terminal: Vec<i64>,
    dimension: i64,
    terms: Vec<RowTerm>,
    /// Nonzero conditions.
    conditions: Vec<String>,
    /// Keys outside a certified set: node, presentation, powers.
    outside: Vec<(String, u32, Vec<i64>)>,
}

#[derive(Serialize, Deserialize)]
struct RowTerm {
    basis: RowBasis,
    tag: Vec<(i8, i16)>,
    /// `(numerator)/(denominator)`.
    coefficient: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RowBasis {
    Unit,
    Master(String),
    /// A terminal of the library, by its id and by what the id names.
    Residual {
        id: u32,
        node: String,
        key: Vec<i64>,
    },
}

fn parsed(context: &CoefficientContext, text: &str) -> Result<Coefficient, String> {
    parse_coefficient(context, text, file_limits()).map_err(|error| error.to_string())
}

/// The node and the key of a terminal.
type Name = (String, Vec<i64>);

/// What the ids of the library's terminals name (a lookup may read a payload).
struct Names<'a> {
    library: &'a PLibrary,
    known: Mutex<HashMap<u32, Option<Name>>>,
}

impl Names<'_> {
    /// The node and the key of a terminal of the library; `None` for a key that
    /// this process retained.
    fn of(&self, id: PTerminalId) -> Result<Option<Name>, String> {
        if id.0 as usize >= self.library.terminals().len() {
            return Ok(None);
        }
        if let Some(known) = self.known.lock().expect("names").get(&id.0) {
            return Ok(known.clone());
        }
        let name = self
            .library
            .residual_terminal(id)
            .map_err(|error| error.to_string())?
            .filter(|terminal| terminal.retained.is_none())
            .map(|terminal| (terminal.node, terminal.key.powers().to_vec()));
        self.known.lock().expect("names").insert(id.0, name.clone());
        Ok(name)
    }
}

impl Row {
    /// `None` for a result with a key that this process retained: its id means
    /// nothing elsewhere.
    fn of(names: &Names<'_>, powers: &[i64], reduction: &PReduction) -> Option<Self> {
        let terms = reduction
            .terms
            .iter()
            .map(|term| {
                let basis = match &term.basis {
                    PBasis::Unit => RowBasis::Unit,
                    PBasis::Master(name) => RowBasis::Master(name.clone()),
                    PBasis::Residual(id) => {
                        let (node, key) = names.of(*id).ok()??;
                        RowBasis::Residual {
                            id: id.0,
                            node,
                            key,
                        }
                    }
                };
                Some(RowTerm {
                    basis,
                    tag: term.tag.exponents().to_vec(),
                    coefficient: fraction(&term.coefficient),
                })
            })
            .collect::<Option<_>>()?;
        Some(Self {
            terminal: powers.to_vec(),
            dimension: reduction.dimension,
            terms,
            conditions: reduction.nonzero_conditions.iter().map(fraction).collect(),
            outside: reduction
                .outside_certified
                .iter()
                .map(|key| (key.node.clone(), key.presentation.0, key.powers.clone()))
                .collect(),
        })
    }

    fn reduction(&self, names: &Names<'_>) -> Result<PReduction, String> {
        let context = names.library.coefficient_context();
        let terms = self
            .terms
            .iter()
            .map(|term| {
                let basis = match &term.basis {
                    RowBasis::Unit => PBasis::Unit,
                    RowBasis::Master(name) => PBasis::Master(name.clone()),
                    RowBasis::Residual { id, node, key } => {
                        let id = PTerminalId(*id);
                        match names.of(id)? {
                            Some((own, powers)) if own == *node && powers == *key => {
                                PBasis::Residual(id)
                            }
                            _ => return Err(format!("the terminal {} is another one", id.0)),
                        }
                    }
                };
                Ok(PTerm {
                    basis,
                    tag: GammaTag::from_pairs(term.tag.iter().copied())
                        .map_err(|error| error.to_string())?,
                    coefficient: parsed(context, &term.coefficient)?,
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(PReduction {
            dimension: self.dimension,
            terms,
            nonzero_conditions: self
                .conditions
                .iter()
                .map(|text| parsed(context, text))
                .collect::<Result<_, _>>()?,
            statistics: PStatistics::default(),
            outside_certified: self
                .outside
                .iter()
                .map(|(node, presentation, powers)| POutsideKey {
                    node: node.clone(),
                    presentation: PresentationId(*presentation),
                    powers: powers.clone(),
                })
                .collect(),
            relation_cache: Default::default(),
        })
    }
}

fn check(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex()[..16].to_string()
}

/// The rows of a library and presentation in a directory: a line per key, with a
/// checksum. A line that is not whole is as if it were not there.
struct Store {
    path: PathBuf,
    file: Mutex<File>,
}

impl Store {
    fn open(
        names: &Names<'_>,
        presentation: PresentationId,
        directory: &Path,
    ) -> std::io::Result<(Self, HashMap<Vec<i64>, PReduction>)> {
        let library = names.library;
        let header = Header {
            schema: SCHEMA,
            library: library.identity(),
            content: library.content_digest().map(|digest| &*digest.digest),
            presentation: library.presentation(presentation).family.fingerprint(),
        };
        let name = check(&serde_json::to_string(&header)?);
        std::fs::create_dir_all(directory)?;
        let path = directory.join(format!("masters-{name}.jsonl"));
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        let mut rows = HashMap::new();
        for line in text.lines() {
            let Some((row, sum)) = line.rsplit_once('\t') else {
                continue;
            };
            if check(row) != sum {
                continue;
            }
            if let Ok(row) = serde_json::from_str::<Row>(row)
                && let Ok(reduction) = row.reduction(names)
            {
                rows.insert(row.terminal, reduction);
            }
        }
        let mut file = File::options().create(true).append(true).open(&path)?;
        if !text.is_empty() && !text.ends_with('\n') {
            file.write_all(b"\n")?;
        }
        Ok((
            Self {
                path,
                file: Mutex::new(file),
            },
            rows,
        ))
    }

    fn keep(&self, row: &Row) -> std::io::Result<()> {
        let text = serde_json::to_string(row)?;
        let line = format!("{text}\t{}\n", check(&text));
        let mut file = self.file.lock().expect("rows");
        file.write_all(line.as_bytes())?;
        file.flush()
    }
}

impl PLibrary {
    /// Reduce keys of one presentation to the masters, every key on its own:
    /// results in the order of the keys, as [`PLibrary::reduce`] returns them with
    /// `onto_masters`; terminals in the sectors of a node that is not closed stay
    /// residual. `workers` keys are in work at a time (0: as many as the caller's
    /// rayon pool has threads; 1: on the calling thread), those with the most
    /// lines first. With a directory, every result is kept there when it is known
    /// (see [`PTerminalOptions`] for packages without a content digest).
    pub fn sweep_terminals(
        &self,
        presentation: PresentationId,
        keys: &[IntegralKey],
        workers: usize,
        directory: Option<&Path>,
    ) -> Result<Vec<PReduction>, PError> {
        let options = PTerminalOptions {
            workers,
            directory,
            ..PTerminalOptions::default()
        };
        self.sweep_terminals_with(presentation, keys, &options)
    }

    /// [`Self::sweep_terminals`] with a limit of the memory, and for packages
    /// without a content digest.
    pub fn sweep_terminals_with(
        &self,
        presentation: PresentationId,
        keys: &[IntegralKey],
        options: &PTerminalOptions<'_>,
    ) -> Result<Vec<PReduction>, PError> {
        let context = Context(self.sweep_presentation(presentation)?);
        self.sweep_supports_keys(presentation, keys)?;
        let names = Names {
            library: self,
            known: Mutex::default(),
        };
        let (store, known) = match options.directory {
            None => (None, HashMap::new()),
            Some(directory) if self.content_digest().is_none() && !options.trust_identity => {
                return Err(context.files(
                    directory,
                    "the package has no content digest, so rows in a directory cannot be told from those of other tables (PTerminalOptions::trust_identity)",
                ));
            }
            Some(directory) => {
                let (store, known) = Store::open(&names, presentation, directory)
                    .map_err(|error| context.files(directory, error))?;
                (Some(store), known)
            }
        };
        let mut found: BTreeMap<&[i64], Option<PReduction>> = keys
            .iter()
            .map(|key| (key.powers(), known.get(key.powers()).cloned()))
            .collect();
        let mut missing: Vec<&IntegralKey> = keys
            .iter()
            .filter(|key| found[key.powers()].is_none())
            .collect();
        missing.sort_by_key(|key| {
            let powers = key.powers();
            let lines = powers.iter().filter(|&&power| power > 0).count();
            let size: i64 = powers.iter().map(|&p| if p > 0 { p - 1 } else { -p }).sum();
            (std::cmp::Reverse((lines, size)), powers.to_vec())
        });
        missing.dedup();
        // opcount1 grouped rows: consecutive keys of the order above, `group`
        // at a time (one key per task without grouping, as before).
        let group = options.group.max(1);
        let tasks: Vec<std::ops::Range<usize>> = (0..missing.len())
            .step_by(group)
            .map(|start| start..(start + group).min(missing.len()))
            .collect();
        // With `workers` 0 the pool's threads are shared out among the keys'
        // requests, each of `threads` threads (not one key per pool thread,
        // which with `threads` above 1 ran threads x pool threads at once).
        let workers = match options.workers {
            0 => (rayon::current_num_threads() / options.request_threads()).max(1),
            workers => workers,
        }
        .clamp(1, tasks.len().max(1));
        let limit = match options.memory_gb {
            Some(limit) => limit,
            None => free_gb().unwrap_or(f64::INFINITY),
        };
        let loops = self.presentation(presentation).loops;
        let results: Mutex<Vec<(usize, Result<PReduction, PError>)>> = Mutex::default();
        side_by_side(
            tasks.len(),
            workers,
            limit,
            |task| {
                tasks[task]
                    .clone()
                    .map(|index| expected_gb(loops, missing[index].powers()))
                    .fold(0.0, f64::max)
            },
            |task| {
                let range = tasks[task].clone();
                let outcomes: Vec<(usize, Result<PReduction, PError>)> = if range.len() == 1 {
                    let key = missing[range.start];
                    vec![(range.start, self.sweep_terminal(presentation, key, options))]
                } else {
                    match self.sweep_group(presentation, &missing[range.clone()], options) {
                        Ok(reductions) if reductions.len() == range.len() => {
                            range.clone().zip(reductions.into_iter().map(Ok)).collect()
                        }
                        Ok(_) => vec![(
                            range.start,
                            Err(context.failure(
                                PSweepFailureKind::Unresolved,
                                "internal: a group returned another number of results",
                            )),
                        )],
                        Err(error) => vec![(range.start, Err(error))],
                    }
                };
                let mut good = true;
                for (index, mut result) in outcomes {
                    let key = missing[index];
                    if let (Ok(reduction), Some(store)) = (&result, &store)
                        && let Some(row) = Row::of(&names, key.powers(), reduction)
                        && let Err(error) = store.keep(&row)
                    {
                        result = Err(context.files(&store.path, error));
                    }
                    good &= result.is_ok();
                    results.lock().expect("results").push((index, result));
                }
                good
            },
        );
        let mut results = results.into_inner().expect("results");
        results.sort_by_key(|(index, _)| *index);
        for (index, result) in results {
            found.insert(missing[index].powers(), Some(result?));
        }
        keys.iter()
            .map(|key| {
                found[key.powers()].clone().ok_or_else(|| {
                    context.failure(
                        PSweepFailureKind::Unresolved,
                        "internal: a key was left out",
                    )
                })
            })
            .collect()
    }

    /// opcount1 grouped rows: the keys of one group as one channel request
    /// ([`PLibrary::reduce_channels_per_input`]) with the options of
    /// [`Self::sweep_terminal`]; each result is that of the key's own request.
    fn sweep_group(
        &self,
        presentation: PresentationId,
        keys: &[&IntegralKey],
        options: &PTerminalOptions<'_>,
    ) -> Result<Vec<PReduction>, PError> {
        let threads = options.request_threads();
        let one = self.coefficient_context().one();
        let channels = keys
            .iter()
            .map(|key| vec![(presentation, (*key).clone(), one.clone())])
            .collect();
        self.reduce_channels_per_input(
            channels,
            PReductionRequest {
                inputs: Vec::new(),
                arithmetic: OrderedWeightArithmetic::ModularPolynomial(
                    ModularCommon {
                        threads,
                        // memint1: the replay bound of the options holds for
                        // every channel's replay (each channel finishes as a
                        // request of its own), as in `sweep_terminal`.
                        replay_points: options.replay_points,
                        replay_memory_mb: options
                            .replay_memory_gb
                            .filter(|gb| gb.is_finite() && *gb > 0.0)
                            .map_or(0, |gb| ((gb * 1024.0) as u64).max(1)),
                        ..ModularCommon::default()
                    },
                    PolynomialOptions::default(),
                ),
                scheduler: OrderedSchedulerOptions {
                    threads,
                    ..OrderedSchedulerOptions::default()
                },
                step_cache: None,
                uncovered: PUncoveredPolicy::Retain,
                onto_masters: true,
                limits: ReductionLimits::default(),
                inspector: None,
            },
        )
    }

    fn sweep_terminal(
        &self,
        presentation: PresentationId,
        key: &IntegralKey,
        options: &PTerminalOptions<'_>,
    ) -> Result<PReduction, PError> {
        let threads = options.request_threads();
        self.reduce(PReductionRequest {
            inputs: vec![(presentation, key.clone(), self.coefficient_context().one())],
            // One recording, replayed modulo primes: exact frontier weights cost
            // up to ten times as much.
            arithmetic: OrderedWeightArithmetic::ModularPolynomial(
                ModularCommon {
                    threads,
                    replay_points: options.replay_points,
                    replay_memory_mb: options
                        .replay_memory_gb
                        .filter(|gb| gb.is_finite() && *gb > 0.0)
                        .map_or(0, |gb| ((gb * 1024.0) as u64).max(1)),
                    ..ModularCommon::default()
                },
                PolynomialOptions::default(),
            ),
            scheduler: OrderedSchedulerOptions {
                threads,
                ..OrderedSchedulerOptions::default()
            },
            step_cache: None,
            uncovered: PUncoveredPolicy::Retain,
            onto_masters: true,
            limits: ReductionLimits::default(),
            inspector: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_threads_are_between_one_and_the_bound() {
        let threads = |threads| {
            PTerminalOptions {
                threads,
                ..PTerminalOptions::default()
            }
            .request_threads()
        };
        assert_eq!(threads(0), 1);
        assert_eq!(threads(1), 1);
        assert_eq!(threads(8), 8);
        assert_eq!(
            threads(PTerminalOptions::MAX_THREADS),
            PTerminalOptions::MAX_THREADS
        );
        assert_eq!(threads(usize::MAX), PTerminalOptions::MAX_THREADS);
    }

    #[test]
    fn heavy_keys_are_expected_to_need_more() {
        let five = |dots: &[(usize, i64)]| {
            let mut powers = vec![1i64; 14];
            powers.extend([0; 6]);
            for &(slot, power) in dots {
                powers[slot] = power;
            }
            expected_gb(5, &powers)
        };
        assert!(five(&[]) == five(&[(3, 2)]));
        assert!(five(&[(16, -1)]) > five(&[(3, 2)]));
        assert!(five(&[(3, 2), (4, 2)]) == five(&[(16, -1)]));
        assert!(five(&[(0, 0), (3, 2)]) > five(&[(0, 0), (1, 0), (3, 2)]));
        assert!(five(&[(0, 0), (1, 0), (3, 2)]) > five(&[(0, 0), (1, 0), (2, 0), (3, 2)]));
        assert!(expected_gb(3, &[2, 2, 1, 1, 1, 1, 1, 1, -3]) <= 2.0);
        assert!(free_gb().is_some_and(|free| free > 0.0));
    }

    /// The tasks that run together, as `(number, gigabytes)`, after every start.
    fn record(count: usize, workers: usize, limit: f64, weights: &[f64]) -> Vec<(usize, f64)> {
        let state: Mutex<(usize, f64, Vec<(usize, f64)>)> = Mutex::new((0, 0.0, Vec::new()));
        side_by_side(
            count,
            workers,
            limit,
            |index| weights[index],
            |index| {
                {
                    let mut state = state.lock().unwrap();
                    state.0 += 1;
                    state.1 += weights[index];
                    let seen = (state.0, state.1);
                    state.2.push(seen);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
                let mut state = state.lock().unwrap();
                state.0 -= 1;
                state.1 -= weights[index];
                true
            },
        );
        state.into_inner().unwrap().2
    }

    #[test]
    fn tasks_run_side_by_side_within_the_limit() {
        let weights = [100.0, 60.0, 60.0, 5.0, 5.0, 5.0, 5.0, 5.0, 5.0];
        let seen = record(9, 4, 70.0, &weights);
        assert_eq!(seen.len(), 9);
        for &(running, gigabytes) in &seen {
            assert!(gigabytes <= 70.0 || running == 1, "{seen:?}");
        }
        // Light tasks go along with a heavy one.
        assert!(seen.iter().any(|&(running, _)| running > 1));
        // The calling thread alone, in the order of the list.
        let order = Mutex::new(Vec::new());
        let here = std::thread::current().id();
        side_by_side(
            4,
            1,
            0.0,
            |_| 1.0,
            |index| {
                assert_eq!(std::thread::current().id(), here);
                order.lock().unwrap().push(index);
                index < 2
            },
        );
        assert_eq!(*order.lock().unwrap(), [0, 1, 2]);
        // Nothing to do.
        side_by_side(0, 3, 1.0, |_| 1.0, |_| true);
    }

    #[test]
    fn a_panic_does_not_leave_the_others_waiting() {
        let result = std::panic::catch_unwind(|| {
            side_by_side(
                6,
                3,
                1.0,
                |_| 1.0,
                |index| {
                    assert!(index != 1, "the task fails");
                    true
                },
            );
        });
        assert!(result.is_err());
    }
}
