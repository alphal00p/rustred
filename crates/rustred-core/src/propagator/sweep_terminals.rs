//! From the terminals of a sweep to the masters of a library.
//!
//! Every terminal is a request of its own: the memory is that of as many requests
//! as there are threads, whatever the number of terminals. With a directory, the
//! result of every terminal is kept there as soon as it is known, and is not
//! computed again: not after an interruption, and not for another sweep of the
//! same presentation.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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
    /// lines first. With a directory, every result is kept there when it is known.
    pub fn sweep_terminals(
        &self,
        presentation: PresentationId,
        keys: &[IntegralKey],
        workers: usize,
        directory: Option<&Path>,
    ) -> Result<Vec<PReduction>, PError> {
        let context = Context(self.sweep_presentation(presentation)?);
        let support = keys
            .iter()
            .flat_map(|key| key.powers().iter().enumerate())
            .filter(|(_, power)| **power > 0)
            .fold(0u64, |mask, (slot, _)| mask | 1 << slot);
        self.sweep_owners(
            presentation,
            Some(support),
            crate::compiled_runtime_arities(),
        )?;
        let names = Names {
            library: self,
            known: Mutex::default(),
        };
        let (store, known) = match directory {
            None => (None, HashMap::new()),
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
        let workers = match workers {
            0 => rayon::current_num_threads(),
            workers => workers,
        }
        .clamp(1, missing.len().max(1));
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let results: Mutex<Vec<(usize, Result<PReduction, PError>)>> = Mutex::default();
        let work = || {
            while !stop.load(Ordering::Relaxed) {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(key) = missing.get(index) else {
                    break;
                };
                let mut result = self.sweep_terminal(presentation, key);
                if let (Ok(reduction), Some(store)) = (&result, &store)
                    && let Some(row) = Row::of(&names, key.powers(), reduction)
                    && let Err(error) = store.keep(&row)
                {
                    result = Err(context.files(&store.path, error));
                }
                if result.is_err() {
                    stop.store(true, Ordering::Relaxed);
                }
                results.lock().expect("results").push((index, result));
            }
        };
        if workers == 1 {
            work();
        } else {
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(work);
                }
            });
        }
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

    fn sweep_terminal(
        &self,
        presentation: PresentationId,
        key: &IntegralKey,
    ) -> Result<PReduction, PError> {
        self.reduce(PReductionRequest {
            inputs: vec![(presentation, key.clone(), self.coefficient_context().one())],
            // One recording, replayed modulo primes: exact frontier weights cost
            // up to ten times as much.
            arithmetic: OrderedWeightArithmetic::ModularPolynomial(
                ModularCommon {
                    threads: 1,
                    ..ModularCommon::default()
                },
                PolynomialOptions::default(),
            ),
            scheduler: OrderedSchedulerOptions::default(),
            step_cache: None,
            uncovered: PUncoveredPolicy::Retain,
            onto_masters: true,
            limits: ReductionLimits::default(),
            inspector: None,
        })
    }
}
