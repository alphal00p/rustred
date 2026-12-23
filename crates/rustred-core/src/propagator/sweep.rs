//! The tangent-field sweep for the keys of a library's presentations: the
//! entry for keys that the tables do not cover, or cover at a high price.
//!
//! A request is several weighted sums of keys of one presentation. The sweep
//! ([`reduce_exact`]) reduces them in one go to independent terminals with exact
//! coefficients; the terminals, integrals of low rank, then go through the
//! library's tables to its masters. Terminals in the sectors of a node that the
//! library declares not closed stay residual, as under
//! [`PUncoveredPolicy::Retain`](super::library::PUncoveredPolicy::Retain).
//!
//! [`PLibrary::sweep_write`] writes the same request as files for the command
//! `rustred tangent-sweep`, which needs no library; [`PLibrary::sweep_read`]
//! reads its result and goes through the tables.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::algebra::{Coefficient, CoefficientContext, ExactAlgebraLimits, PlainText};
use crate::family::{IntegralFamily, IntegralKey};
use crate::reduction::{ReductionError, ReductionLimits};
use crate::solver::SolverError;
use crate::solver::tangent_sweep::{
    BoxRules, CertificateOptions, ExactOptions, ExactReduction, ExactReport, ExactRequest,
    ExactSeriesOptions, ExactSum, PointRange, TerminalChoice, estimate_exact, reduce_exact,
};

use super::basis::parse_coefficient;
use super::error::PError;
use super::library::{PBasis, PLibrary, PReduction, PStatistics, PTerm};
use super::presentation::{Presentation, PresentationKind, Slot, SlotIsp, SlotLine};
use super::sweep_data::{PSweepCacheLayout, PSweepData, Scratch};
pub use super::sweep_terminals::PTerminalOptions;
use super::tag::GammaTag;
use super::{PTerminalId, PresentationId};

/// Schemas of the files of the command `rustred tangent-sweep`.
pub const TANGENT_SWEEP_SPEC_SCHEMA: &str = "rustred.tangent-sweep-spec.v1";
pub const TANGENT_SWEEP_DEMAND_SCHEMA: &str = "rustred.tangent-sweep-demand.v1";
pub const TANGENT_SWEEP_REPORT_SCHEMA: &str = "rustred.tangent-sweep-report.v1";
/// Label of every result.
pub const TANGENT_SWEEP_LABEL: &str = "uncertified-tangent-sweep";
/// File names of a package.
pub const SPEC_FILE: &str = "spec.json";
pub const DEMAND_FILE: &str = "demand.json";
pub const RESULT_FILE: &str = "result.json";

/// How to run a sweep.
#[derive(Clone, Debug)]
pub struct PSweepOptions {
    /// Threads; 0 uses the caller's rayon pool, 1 runs on the calling thread.
    pub workers: usize,
    /// Certificate of every value.
    pub certificate: bool,
    /// Directory of the plans, structures, fields and points: every request has
    /// a subdirectory named by its digest, and resumes there.
    pub directory: Option<PathBuf>,
    /// A request whose estimate is above this is refused
    /// ([`PSweepFailureKind::Limit`]).
    pub core_hour_limit: Option<f64>,
    /// Memory of the step from the terminals to the masters
    /// ([`PTerminalOptions::memory_gb`]).
    pub terminal_memory_gb: Option<f64>,
    /// Threads of each terminal's request in that step
    /// ([`PTerminalOptions::threads`]; 1, the default: one thread).
    pub terminal_threads: usize,
    /// Bounds on the points in flight of each terminal's replay in that step
    /// ([`PTerminalOptions::replay_points`], [`PTerminalOptions::replay_memory_gb`];
    /// the defaults: none).
    pub terminal_replay_points: usize,
    pub terminal_replay_memory_gb: Option<f64>,
    /// Keep the terminals' results in the directory although the package has no
    /// content digest ([`PTerminalOptions::trust_identity`]). Otherwise they are
    /// computed again then.
    pub trust_identity: bool,
    /// Stored data of the sweep ([`PSweepData`]): a result of the request's
    /// demand is used instead of a sweep, the terminals of a stored basis whose
    /// box holds the keys are the terminals of the reduction, and stored rows
    /// take terminals to the masters before the tables do.
    pub data: Option<Arc<PSweepData>>,
    /// Use a stored result of [`Self::data`] that does not record every value as
    /// certified ([`SweepReportFile::uncertified`]); false, the default, refuses it.
    pub accept_uncertified: bool,
    /// A lasting directory of learned structures and plans
    /// ([`PSweepCacheLayout`]); the fields of a call are removed after it.
    pub cache: Option<PathBuf>,
    /// T6 batch 2 (opt-in): the exact reduction of a sweep takes one series sweep per
    /// prime ([`ExactOptions::series`]); `None`, the default, is the scalar reduction.
    pub series: Option<ExactSeriesOptions>,
}

impl Default for PSweepOptions {
    fn default() -> Self {
        Self {
            workers: 0,
            certificate: true,
            directory: None,
            core_hour_limit: None,
            terminal_memory_gb: None,
            terminal_threads: 1,
            terminal_replay_points: 0,
            terminal_replay_memory_gb: None,
            trust_identity: false,
            data: None,
            accept_uncertified: false,
            cache: None,
            series: None,
        }
    }
}

/// Weighted sums of keys of one presentation.
pub struct PSweepRequest<'a> {
    pub presentation: PresentationId,
    /// Right-hand sides: keys of the presentation, coefficients of the
    /// library's context.
    pub rhs: &'a [Vec<(IntegralKey, Coefficient)>],
    pub options: PSweepOptions,
}

/// A rough estimate (within a factor of 2.5 where it was measured:
/// [`estimate_exact`]).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PSweepEstimate {
    pub core_hours: f64,
    pub core_hours_per_value: f64,
    pub values: usize,
    pub sectors: usize,
}

/// A package for the command `rustred tangent-sweep`.
#[derive(Clone, Debug)]
pub struct PSweepPackage {
    pub digest: String,
    pub directory: PathBuf,
    pub estimate: PSweepEstimate,
}

/// Why a sweep gave no result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PSweepFailureKind {
    /// The presentation or a key is not of the kind that the sweep takes.
    Unsupported,
    /// The estimate is above the limit of the request.
    Limit,
    /// A package or a result of another demand.
    Digest,
    /// Terminals that the tables refuse for another reason than a node that is
    /// not closed.
    Unresolved,
    /// The solver refused the request, or one of its checks failed.
    Solver,
    /// A file cannot be read or written.
    Files,
}

/// A sweep without a result ([`PError::Sweep`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PSweepFailure {
    pub kind: PSweepFailureKind,
    pub presentation: String,
    pub message: String,
}

impl fmt::Display for PSweepFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            PSweepFailureKind::Unsupported => "not supported",
            PSweepFailureKind::Limit => "above the limit",
            PSweepFailureKind::Digest => "of another demand",
            PSweepFailureKind::Unresolved => "terminals not resolved",
            PSweepFailureKind::Solver => "solver",
            PSweepFailureKind::Files => "files",
        };
        write!(
            formatter,
            "tangent sweep of presentation {} ({kind}): {}",
            self.presentation, self.message
        )
    }
}

/// The failures of one presentation.
pub(super) struct Context<'a>(pub(super) &'a Presentation);

impl Context<'_> {
    pub(super) fn failure(&self, kind: PSweepFailureKind, message: impl fmt::Display) -> PError {
        PError::Sweep(Box::new(PSweepFailure {
            kind,
            presentation: self.0.family.name().to_owned(),
            message: message.to_string(),
        }))
    }

    fn solver(&self, error: SolverError) -> PError {
        self.failure(PSweepFailureKind::Solver, error)
    }

    pub(super) fn files(&self, path: &Path, error: impl fmt::Display) -> PError {
        self.failure(
            PSweepFailureKind::Files,
            format!("{}: {error}", path.display()),
        )
    }
}

// ------------------------------------------------------------------- files

/// The family of a spec.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum SweepFamilySpec {
    /// A presentation: lines `D = momentum^2`, ISPs `left.right`, `q.q = -1`.
    Slots(SweepSlots),
    /// A `rustred.project.toml.v1` file.
    Project(PathBuf),
}

/// The slots of a presentation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepSlots {
    pub name: String,
    pub loops: u8,
    pub slots: Vec<SweepSlot>,
}

/// One slot, over `(k_1, .., k_L, q)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum SweepSlot {
    Line(Vec<i64>),
    Isp(Vec<i64>, Vec<i64>),
}

impl SweepSlots {
    /// The slots of a presentation.
    pub fn of(presentation: &Presentation) -> Self {
        Self {
            name: presentation.family.name().to_owned(),
            loops: presentation.loops,
            slots: presentation
                .slots
                .iter()
                .map(|slot| match slot {
                    Slot::Line(line) => SweepSlot::Line(line.momentum.clone()),
                    Slot::Isp(isp) => SweepSlot::Isp(isp.left.clone(), isp.right.clone()),
                })
                .collect(),
        }
    }

    /// The family of the slots.
    pub fn family(&self) -> Result<Arc<IntegralFamily>, PError> {
        let context = CoefficientContext::try_new(["d"])
            .map_err(|error| PError::Contract(error.to_string()))?;
        let slots = self
            .slots
            .iter()
            .map(|slot| match slot {
                SweepSlot::Line(momentum) => Slot::Line(SlotLine {
                    momentum: momentum.clone(),
                    eps_units: 0,
                }),
                SweepSlot::Isp(left, right) => Slot::Isp(SlotIsp {
                    left: left.clone(),
                    right: right.clone(),
                }),
            })
            .collect();
        Presentation::from_slots(
            PresentationId(0),
            PresentationKind::Caller,
            &self.name,
            self.loops,
            slots,
            &context,
            None,
        )
        .map(|presentation| presentation.family)
    }
}

/// Terminals of a spec.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SweepTerminalsSpec {
    #[default]
    #[serde(with = "automatic")]
    Automatic,
    Fixed(Vec<Vec<i64>>),
    /// An independent set without these.
    Avoiding {
        avoiding: Vec<Vec<i64>>,
    },
}

/// The word `automatic`.
mod automatic {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("automatic")
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "automatic" => Ok(()),
            other => Err(serde::de::Error::custom(format!(
                "terminals are \"automatic\" or a list of powers, not {other:?}"
            ))),
        }
    }
}

/// Overrides of the box rules, by number of lines.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SweepRulesSpec {
    pub rank_margin: BTreeMap<String, usize>,
    pub dot_margin: BTreeMap<String, usize>,
}

impl SweepRulesSpec {
    /// The rules with the overrides.
    pub fn apply(&self, mut rules: BoxRules) -> Result<BoxRules, String> {
        let lines = |text: &str| {
            text.parse::<usize>()
                .map_err(|_| format!("a number of lines is expected, not {text:?}"))
        };
        for (key, &margin) in &self.rank_margin {
            rules = rules.with_rank_margin(lines(key)?, margin);
        }
        for (key, &margin) in &self.dot_margin {
            rules = rules.with_dot_margin(lines(key)?, margin);
        }
        Ok(rules)
    }
}

/// The request file of `rustred tangent-sweep`. Paths are relative to its
/// directory.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepSpec {
    pub schema: String,
    pub family: SweepFamilySpec,
    /// A [`SweepDemand`] file.
    pub demand: PathBuf,
    /// Lines of the top sector (slots).
    pub top: Vec<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cut: Vec<usize>,
    #[serde(default)]
    pub terminals: SweepTerminalsSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub box_rules: Option<SweepRulesSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation_rules: Option<SweepRulesSpec>,
    /// Sets of terminals that are reduced again in larger boxes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raised: Vec<Vec<Vec<i64>>>,
    /// Plan, structures, fields and points.
    pub work: PathBuf,
    pub workers: usize,
    pub batch: usize,
    /// Points of the certificate of every value; 0 switches it off.
    pub certificate_points: usize,
    pub max_primes: usize,
    pub seed: u64,
}

/// The demand file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepDemand {
    pub schema: String,
    pub label: String,
    /// [`ExactRequest::digest`]: recomputed and compared.
    pub digest: String,
    pub sums: Vec<SweepDemandSum>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepDemandSum {
    pub label: String,
    /// `(powers, coefficient)`.
    pub terms: Vec<(Vec<i64>, String)>,
}

/// The report and result file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepReportFile {
    pub schema: String,
    pub label: String,
    /// `ok`, `missing-points`, `verification-failed`, `plan-only`, `points` or
    /// `estimate`.
    pub status: String,
    pub digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub demand_label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terminals: Vec<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sums: Vec<SweepReportSum>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<PointRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub statistics: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepReportSum {
    pub label: String,
    /// `(numerator, denominator)` per terminal.
    pub coefficients: Vec<(String, String)>,
}

impl SweepReportFile {
    /// A report without a result.
    pub fn new(status: &str, digest: &str, demand_label: &str) -> Self {
        Self {
            schema: TANGENT_SWEEP_REPORT_SCHEMA.into(),
            label: TANGENT_SWEEP_LABEL.into(),
            status: status.into(),
            digest: digest.into(),
            plan: None,
            demand_label: demand_label.into(),
            terminals: Vec::new(),
            sums: Vec::new(),
            missing: Vec::new(),
            message: None,
            statistics: serde_json::Value::Null,
        }
    }

    /// The report of a finished reduction; `labels` names the sums.
    pub fn done(reduction: &ExactReduction, demand_label: &str, labels: &[String]) -> Self {
        Self {
            terminals: reduction
                .terminals
                .iter()
                .map(|key| key.powers().to_vec())
                .collect(),
            sums: labels
                .iter()
                .zip(&reduction.coefficients)
                .map(|(label, row)| SweepReportSum {
                    label: label.clone(),
                    coefficients: row
                        .iter()
                        .map(|c| (c.numerator.plain_text(), c.denominator.plain_text()))
                        .collect(),
                })
                .collect(),
            statistics: statistics(&reduction.report),
            ..Self::new("ok", &reduction.digest, demand_label)
        }
    }

    /// The reduction of a finished report, in a coefficient context.
    pub fn reduction(
        &self,
        context: &CoefficientContext,
    ) -> Result<(Vec<IntegralKey>, Vec<Vec<Coefficient>>), String> {
        if self.schema != TANGENT_SWEEP_REPORT_SCHEMA || self.status != "ok" {
            return Err(format!(
                "status {:?}, schema {:?}",
                self.status, self.schema
            ));
        }
        let terminals = self
            .terminals
            .iter()
            .map(|powers| {
                IntegralKey::try_new(powers.iter().copied()).map_err(|error| error.to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let limits = file_limits();
        let coefficients = self
            .sums
            .iter()
            .map(|sum| {
                if sum.coefficients.len() != terminals.len() {
                    return Err(format!(
                        "{} coefficients for {} terminals",
                        sum.coefficients.len(),
                        terminals.len()
                    ));
                }
                sum.coefficients
                    .iter()
                    .map(|(numerator, denominator)| {
                        let part = |text: &str| {
                            parse_coefficient(context, text, limits)
                                .map_err(|error| error.to_string())
                        };
                        context
                            .try_div(&part(numerator)?, &part(denominator)?, limits)
                            .map_err(|error| error.to_string())
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((terminals, coefficients))
    }

    /// Values of the result whose sweeps were not certified, from its statistics:
    /// `uncertified`, else `values` minus `certified`; `None` when it records neither
    /// (not certified).
    pub fn uncertified(&self) -> Option<usize> {
        let count = |name: &str| {
            self.statistics
                .get(name)
                .and_then(serde_json::Value::as_u64)
                .map(|count| count as usize)
        };
        match (count("uncertified"), count("values"), count("certified")) {
            (Some(uncertified), _, _) => Some(uncertified),
            (None, Some(values), Some(certified)) => Some(values.saturating_sub(certified)),
            _ => None,
        }
    }
}

/// The numbers of an exact reduction.
pub fn statistics(report: &ExactReport) -> serde_json::Value {
    serde_json::to_value(report).unwrap_or(serde_json::Value::Null)
}

/// Limits for coefficients of files: large numerators are expected.
pub(super) fn file_limits() -> ExactAlgebraLimits {
    ExactAlgebraLimits::default()
}

impl SweepDemand {
    /// The demand of a request; `labels` names the sums.
    pub fn of(request: &ExactRequest, label: &str, labels: &[String]) -> Result<Self, SolverError> {
        Ok(Self {
            schema: TANGENT_SWEEP_DEMAND_SCHEMA.into(),
            label: label.into(),
            digest: request.digest()?,
            sums: labels
                .iter()
                .zip(&request.sums)
                .map(|(label, sum)| SweepDemandSum {
                    label: label.clone(),
                    terms: sum
                        .iter()
                        .map(|(key, coefficient)| (key.powers().to_vec(), fraction(coefficient)))
                        .collect(),
                })
                .collect(),
        })
    }

    /// The sums in a coefficient context.
    pub fn sums(&self, context: &CoefficientContext) -> Result<Vec<ExactSum>, String> {
        if self.schema != TANGENT_SWEEP_DEMAND_SCHEMA {
            return Err(format!("schema {:?}", self.schema));
        }
        self.sums
            .iter()
            .map(|sum| {
                sum.terms
                    .iter()
                    .map(|(powers, text)| {
                        let key = IntegralKey::try_new(powers.iter().copied())
                            .map_err(|error| error.to_string())?;
                        let coefficient = parse_coefficient(context, text, file_limits())
                            .map_err(|error| error.to_string())?;
                        Ok((key, coefficient))
                    })
                    .collect::<Result<Vec<_>, String>>()
            })
            .collect()
    }

    pub fn labels(&self) -> Vec<String> {
        self.sums.iter().map(|sum| sum.label.clone()).collect()
    }
}

/// A coefficient as one text.
pub(super) fn fraction(coefficient: &Coefficient) -> String {
    format!(
        "({})/({})",
        coefficient.numerator.plain_text(),
        coefficient.denominator.plain_text()
    )
}

/// Write a file of a package, or find the same one there.
fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let mut text = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    text.push(b'\n');
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, path)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("{}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

// ----------------------------------------------------------------- library

impl PLibrary {
    /// Whether the sweep takes keys of this presentation: no eps lines, few enough
    /// slots, and the owner programs that take the terminals of its smallest
    /// sectors to the masters are compiled into this build (their arities). Keys
    /// with more lines may need more owners: [`Self::sweep_supports_keys`].
    pub fn sweep_supports(&self, presentation: PresentationId) -> Result<(), PError> {
        self.sweep_supports_with(presentation, crate::compiled_runtime_arities())
    }

    pub(super) fn sweep_supports_with(
        &self,
        presentation: PresentationId,
        compiled: &[usize],
    ) -> Result<(), PError> {
        self.sweep_takes(presentation)?;
        let mut answer = Ok(());
        for support in self.smallest_sectors(presentation)? {
            answer = self.sweep_owners(presentation, Some(support), compiled);
            if answer.is_ok() {
                break;
            }
        }
        answer
    }

    /// Whether the sweep takes these keys, in one request: [`Self::sweep_reduce`],
    /// [`Self::sweep_write`] and [`Self::sweep_read`] refuse a request for the same
    /// reason before any work.
    pub fn sweep_supports_keys(
        &self,
        presentation: PresentationId,
        keys: &[IntegralKey],
    ) -> Result<(), PError> {
        self.sweep_takes(presentation)?;
        let lines = keys
            .iter()
            .flat_map(|key| key.powers().iter().enumerate())
            .filter(|(_, power)| **power > 0)
            .fold(0u64, |mask, (slot, _)| mask | 1 << slot);
        self.sweep_owners(presentation, Some(lines), crate::compiled_runtime_arities())
    }

    /// An error when the terminals of keys with the lines `support` (`None`: all
    /// lines) need an owner program of an arity that is not compiled.
    pub(super) fn sweep_owners(
        &self,
        presentation: PresentationId,
        support: Option<u64>,
        compiled: &[usize],
    ) -> Result<(), PError> {
        let missing: Vec<usize> = self
            .needed_arities(presentation, support)?
            .iter()
            .copied()
            .filter(|arity| !compiled.contains(arity))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(Context(self.sweep_presentation(presentation)?).failure(
            PSweepFailureKind::Unsupported,
            format!(
                "the terminals need table owners of arity {missing:?}, which this RustRed does not have (compiled: {compiled:?}); rebuild with RUSTRED_RUNTIME_ARITIES including them (feature runtime-arity-selection)"
            ),
        ))
    }

    /// [`Self::sweep_owners`] for the lines of a request.
    fn sweep_request_owners(
        &self,
        request: &PSweepRequest<'_>,
        exact: &ExactRequest,
    ) -> Result<(), PError> {
        let lines = exact.top.iter().fold(0u64, |mask, &line| mask | 1 << line);
        self.sweep_owners(
            request.presentation,
            Some(lines),
            crate::compiled_runtime_arities(),
        )
    }

    /// Whether the sweep itself takes keys of this presentation.
    fn sweep_takes(&self, presentation: PresentationId) -> Result<(), PError> {
        let presentation = self.sweep_presentation(presentation)?;
        let context = Context(presentation);
        let unsupported =
            |message: String| Err(context.failure(PSweepFailureKind::Unsupported, message));
        if presentation
            .slots
            .iter()
            .any(|slot| matches!(slot, Slot::Line(line) if line.eps_units > 0))
        {
            return unsupported("lines with a power shift".into());
        }
        if presentation.slots.len() > MAX_SLOTS {
            return unsupported(format!("more than {MAX_SLOTS} slots"));
        }
        Ok(())
    }

    pub(super) fn sweep_presentation(
        &self,
        id: PresentationId,
    ) -> Result<&Arc<Presentation>, PError> {
        self.presentations()
            .get(id.0 as usize)
            .ok_or_else(|| PError::Unsupported(format!("no presentation {}", id.0)))
    }

    /// The refusal that the tables are certain to give for one of the keys,
    /// without any table work: the owner of the key's own sector (routes
    /// followed) is a node that is not closed or has a program of an arity that
    /// is not compiled into this build, or the key violates the box of a boxed
    /// node. `None` does not promise that the tables reduce the keys.
    pub fn sweep_refusal(
        &self,
        presentation: PresentationId,
        keys: &[IntegralKey],
    ) -> Result<Option<PError>, PError> {
        self.sweep_presentation(presentation)?;
        for key in keys {
            if let Some((class, node)) = self.open_owner(presentation, key)? {
                return Ok(Some(PError::NodeNotClosed {
                    class,
                    node: node.node.clone(),
                    key: key.clone(),
                    status: node.status.clone(),
                    request: None,
                }));
            }
        }
        for key in keys {
            let compiled = crate::compiled_runtime_arities();
            if let Some(refusal) = self.uncompiled_owner(presentation, key, compiled)? {
                return Ok(Some(refusal));
            }
        }
        self.boxed_refusal(presentation, keys)
    }

    /// The request of the sweep: the lines of the top sector are those that some
    /// key has.
    fn sweep_exact_request(&self, request: &PSweepRequest<'_>) -> Result<ExactRequest, PError> {
        self.sweep_takes(request.presentation)?;
        let presentation = self.sweep_presentation(request.presentation)?;
        let context = Context(presentation);
        let mut top = BTreeSet::new();
        for (key, coefficient) in request.rhs.iter().flatten() {
            if key.powers().len() != presentation.slots.len() {
                return Err(context.failure(
                    PSweepFailureKind::Unsupported,
                    format!("the key {:?} has another arity", key.powers()),
                ));
            }
            if !self.coefficient_context().contains(coefficient) {
                return Err(PError::ContextMismatch);
            }
            for (slot, &power) in key.powers().iter().enumerate() {
                if power <= 0 {
                    continue;
                }
                if !matches!(presentation.slots[slot], Slot::Line(_)) {
                    return Err(context.failure(
                        PSweepFailureKind::Unsupported,
                        format!("the key {:?} has an ISP at a positive power", key.powers()),
                    ));
                }
                top.insert(slot);
            }
        }
        if request.rhs.is_empty() || top.is_empty() {
            return Err(context.failure(PSweepFailureKind::Unsupported, "an empty request"));
        }
        Ok(ExactRequest::new(
            presentation.family.clone(),
            top.into_iter().collect(),
            request.rhs.to_vec(),
        ))
    }

    /// A rough estimate of the cost ([`estimate_exact`]); the step from the
    /// terminals to the masters is not in it.
    pub fn sweep_estimate(&self, request: &PSweepRequest<'_>) -> Result<PSweepEstimate, PError> {
        let exact = self.sweep_exact_request(request)?;
        let context = Context(self.sweep_presentation(request.presentation)?);
        let estimate = estimate_exact(&exact).map_err(|error| context.solver(error))?;
        Ok(PSweepEstimate {
            core_hours: estimate.core_hours,
            core_hours_per_value: estimate.core_hours_per_value,
            values: estimate.values,
            sectors: estimate.sectors,
        })
    }

    /// The digest of a request: of its family, keys and coefficients, not of its
    /// options.
    pub fn sweep_digest(&self, request: &PSweepRequest<'_>) -> Result<String, PError> {
        let context = Context(self.sweep_presentation(request.presentation)?);
        self.sweep_exact_request(request)?
            .digest()
            .map_err(|error| context.solver(error))
    }

    /// Reduce the sums: one result per right-hand side, as
    /// [`PLibrary::reduce`] returns it with `onto_masters` (same normalisation,
    /// terms sorted by basis and tag). A request already planned in its directory on
    /// other terminals than a stored basis asks for keeps that plan and its points; its
    /// result is on the plan's terminals (counted as a fallback).
    pub fn sweep_reduce(&self, request: &PSweepRequest<'_>) -> Result<Vec<PReduction>, PError> {
        let exact = self.sweep_exact_request(request)?;
        self.sweep_request_owners(request, &exact)?;
        let context = Context(self.sweep_presentation(request.presentation)?);
        let digest = exact.digest().map_err(|error| context.solver(error))?;
        let layout = match &request.options.cache {
            Some(root) => Some(
                PSweepCacheLayout::new(root, &SweepSlots::of(context.0))
                    .map_err(|message| context.failure(PSweepFailureKind::Files, message))?,
            ),
            None => None,
        };
        // The rows of the terminal step: in the directory, else in the cache (with
        // those of the family's earlier layouts).
        if let (None, Some(layout)) = (&request.options.directory, &layout) {
            layout
                .adopt_rows()
                .map_err(|message| context.failure(PSweepFailureKind::Files, message))?;
        }
        let rows = request
            .options
            .directory
            .clone()
            .or_else(|| layout.as_ref().map(|layout| layout.masters.clone()));
        // A stored result of this demand needs no sweep, whatever the limit.
        if let Some(data) = &request.options.data
            && let Some((terminals, coefficients)) = data.result(
                self,
                request.presentation,
                &digest,
                request.options.accept_uncertified,
            )?
        {
            if coefficients.len() != request.rhs.len() {
                return Err(context.failure(
                    PSweepFailureKind::Files,
                    "a stored result with another number of sums",
                ));
            }
            return self.sweep_masters(request, &terminals, &coefficients, rows.as_deref());
        }
        if let Some(limit) = request.options.core_hour_limit {
            let estimate = self.sweep_estimate(request)?;
            if estimate.core_hours > limit {
                return Err(context.failure(
                    PSweepFailureKind::Limit,
                    format!(
                        "about {:.3} core-hours, the limit is {limit} core-hours",
                        estimate.core_hours
                    ),
                ));
            }
        }
        let fixed = match &request.options.data {
            Some(data) => data.fixed_terminals(self, request.presentation, &exact)?,
            None => None,
        };
        let run = |choice: TerminalChoice, apart: bool| {
            // apart: the driver's own choice after a stored basis that does not cover
            // the request has its own directory (a plan records the terminals it was
            // made with).
            let automatic = apart;
            let name = if automatic {
                format!("{}-automatic", &digest[..16])
            } else {
                digest[..16].to_owned()
            };
            let directory = match (&request.options.directory, &layout) {
                (Some(directory), _) => Some(directory.join(name)),
                // With the plan and points of an earlier layout, if it has them.
                (None, Some(layout)) => Some(
                    layout
                        .adopt_request(&digest, automatic)
                        .map_err(SolverError::InvalidInput)?,
                ),
                (None, None) => None,
            };
            let scratch = match (&layout, &directory) {
                (Some(_), Some(directory)) => Some(Scratch::under(directory)),
                _ => None,
            };
            let options = ExactOptions {
                workers: request.options.workers,
                certificate: request
                    .options
                    .certificate
                    .then(CertificateOptions::default),
                directory,
                structures: layout.as_ref().map(|layout| layout.structures.clone()),
                more_structures: layout
                    .as_ref()
                    .map_or_else(Vec::new, |layout| layout.older.clone()),
                fields: scratch.as_ref().map(|scratch| scratch.0.clone()),
                series: request.options.series.clone(),
                ..ExactOptions::default()
            };
            let mut exact = exact.clone();
            exact.terminals = choice;
            reduce_exact(&exact, &options)
        };
        let reduction = match fixed {
            Some(terminals) => match run(TerminalChoice::Fixed(terminals), false) {
                Ok(reduction) => reduction,
                // Terminals that the stored basis does not cover: the driver's
                // own choice (it costs time, never a value).
                Err(error) if error.to_string().contains("the basis") => {
                    if let Some(data) = &request.options.data {
                        data.count_fallback();
                    }
                    run(TerminalChoice::Automatic, true).map_err(|error| context.solver(error))?
                }
                // A plan of other terminals in the request's own directory (made before
                // stored data with this basis arrived, or on an earlier basis): that plan
                // and its points, on its own terminals; stored rows serve those it shares
                // with the basis.
                Err(error) if error.to_string().contains("the plan is of other terminals") => {
                    if let Some(data) = &request.options.data {
                        data.count_fallback();
                    }
                    run(TerminalChoice::Automatic, false).map_err(|error| context.solver(error))?
                }
                Err(error) => return Err(context.solver(error)),
            },
            None => run(TerminalChoice::Automatic, false).map_err(|error| context.solver(error))?,
        };
        self.sweep_masters(
            request,
            &reduction.terminals,
            &reduction.coefficients,
            rows.as_deref(),
        )
    }

    /// Sums of terminals through the tables onto the masters
    /// ([`Self::sweep_terminals`]).
    fn sweep_masters(
        &self,
        request: &PSweepRequest<'_>,
        terminals: &[IntegralKey],
        coefficients: &[Vec<Coefficient>],
        directory: Option<&Path>,
    ) -> Result<Vec<PReduction>, PError> {
        let presentation = self.sweep_presentation(request.presentation)?;
        let context = Context(presentation);
        let algebra = self.coefficient_context();
        let limits = ReductionLimits::default();
        let exact = |error| PError::Engine(ReductionError::ExactAlgebra(error));
        // Stored rows first, the others through the terminal step.
        let stored = match &request.options.data {
            Some(data) => data
                .masters(self, request.presentation)?
                .map(|rows| (data, rows)),
            None => None,
        };
        let stored_row = |terminal: &IntegralKey| {
            stored
                .as_ref()
                .and_then(|(data, rows)| Some((*data, rows.get(terminal.powers())?)))
        };
        let missing: Vec<IntegralKey> = terminals
            .iter()
            .filter(|terminal| stored_row(terminal).is_none())
            .cloned()
            .collect();
        let mut computed = if missing.is_empty() {
            Vec::new()
        } else {
            // Without a content digest the rows are kept only when the caller says so.
            let kept = self.content_digest().is_some() || request.options.trust_identity;
            self.sweep_terminals_with(
                request.presentation,
                &missing,
                &PTerminalOptions {
                    workers: request.options.workers,
                    directory: directory.filter(|_| kept),
                    memory_gb: request.options.terminal_memory_gb,
                    trust_identity: request.options.trust_identity,
                    threads: request.options.terminal_threads,
                    replay_points: request.options.terminal_replay_points,
                    replay_memory_gb: request.options.terminal_replay_memory_gb,
                    group: 1,
                },
            )?
        }
        .into_iter();
        let rows: Vec<PReduction> = terminals
            .iter()
            .map(|terminal| match stored_row(terminal) {
                Some((data, row)) => {
                    data.count_row();
                    row.clone()
                }
                None => computed.next().expect("one row per missing terminal"),
            })
            .collect();
        let mut unresolved = Vec::new();
        for (terminal, reduction) in terminals.iter().zip(&rows) {
            for term in &reduction.terms {
                if let Some(refusal) = self.sweep_unresolved(&term.basis)? {
                    unresolved.push(format!("{:?}: {refusal}", terminal.powers()));
                }
            }
        }
        if !unresolved.is_empty() {
            unresolved.sort();
            unresolved.dedup();
            return Err(context.failure(
                PSweepFailureKind::Unresolved,
                format!(
                    "{} terminals, for example {}",
                    unresolved.len(),
                    unresolved[..unresolved.len().min(3)].join("; ")
                ),
            ));
        }
        coefficients
            .iter()
            .map(|row| {
                let mut parts: BTreeMap<(BasisOrder, GammaTag), Vec<Coefficient>> = BTreeMap::new();
                let mut conditions: Vec<Coefficient> = Vec::new();
                let mut seen: HashSet<String> = HashSet::new();
                let mut outside = BTreeSet::new();
                for (weight, reduction) in row.iter().zip(&rows) {
                    if weight.is_zero() {
                        continue;
                    }
                    for term in &reduction.terms {
                        let product = algebra
                            .try_mul(weight, &term.coefficient, limits.exact_algebra)
                            .map_err(exact)?;
                        parts
                            .entry((BasisOrder::of(&term.basis), term.tag.clone()))
                            .or_default()
                            .push(product);
                    }
                    for condition in &reduction.nonzero_conditions {
                        if seen.insert(fraction(condition)) {
                            conditions.push(condition.clone());
                        }
                    }
                    outside.extend(reduction.outside_certified.iter().cloned());
                }
                let mut terms = Vec::with_capacity(parts.len());
                for ((basis, tag), values) in parts {
                    let coefficient = self.sweep_sum(values, limits.exact_algebra)?;
                    if !coefficient.is_zero() {
                        terms.push(PTerm {
                            basis: basis.into_basis(),
                            tag,
                            coefficient,
                        });
                    }
                }
                Ok(PReduction {
                    dimension: i64::from(presentation.loops),
                    terms,
                    nonzero_conditions: conditions,
                    statistics: PStatistics::default(),
                    outside_certified: outside.into_iter().collect(),
                    relation_cache: Default::default(),
                })
            })
            .collect()
    }

    /// The sum of coefficients, in pairs: the partial sums stay small.
    fn sweep_sum(
        &self,
        mut values: Vec<Coefficient>,
        limits: ExactAlgebraLimits,
    ) -> Result<Coefficient, PError> {
        let context = self.coefficient_context();
        while values.len() > 1 {
            values = values
                .chunks(2)
                .map(|pair| match pair {
                    [a, b] => context
                        .try_add(a, b, limits)
                        .map_err(|error| PError::Engine(ReductionError::ExactAlgebra(error))),
                    rest => Ok(rest[0].clone()),
                })
                .collect::<Result<_, _>>()?;
        }
        Ok(values.pop().unwrap_or_else(|| context.zero()))
    }

    /// The refusal of a retained terminal that is not one of a node that is not
    /// closed (readpath-12: only the refusal is asked for, so a terminal of
    /// the library, never retained, reads no payload).
    fn sweep_unresolved(&self, basis: &PBasis) -> Result<Option<PError>, PError> {
        let PBasis::Residual(id) = basis else {
            return Ok(None);
        };
        Ok(self
            .retained_refusal(*id)?
            .filter(|refusal| !matches!(refusal, PError::NodeNotClosed { .. })))
    }

    /// Write the package of a request for `rustred tangent-sweep`: the spec and
    /// the demand. A package of another demand in the directory is an error.
    pub fn sweep_write(
        &self,
        request: &PSweepRequest<'_>,
        directory: &Path,
        label: &str,
    ) -> Result<PSweepPackage, PError> {
        let exact = self.sweep_exact_request(request)?;
        self.sweep_request_owners(request, &exact)?;
        let presentation = self.sweep_presentation(request.presentation)?;
        let context = Context(presentation);
        let estimate = self.sweep_estimate(request)?;
        let labels = sum_labels(exact.sums.len());
        let demand =
            SweepDemand::of(&exact, label, &labels).map_err(|error| context.solver(error))?;
        std::fs::create_dir_all(directory).map_err(|error| context.files(directory, error))?;
        let path = directory.join(DEMAND_FILE);
        let old: Option<SweepDemand> = read_json(&path)
            .map_err(|message| context.failure(PSweepFailureKind::Files, message))?;
        if let Some(old) = old
            && old.digest != demand.digest
        {
            return Err(context.failure(
                PSweepFailureKind::Digest,
                format!("{} is a package of another demand", directory.display()),
            ));
        }
        // The terminals of a stored basis whose box holds the keys: results of
        // the package come out on them.
        let terminals = match &request.options.data {
            Some(data) => data
                .fixed_terminals(self, request.presentation, &exact)?
                .map(|keys| {
                    SweepTerminalsSpec::Fixed(
                        keys.iter().map(|key| key.powers().to_vec()).collect(),
                    )
                }),
            None => None,
        };
        let spec = SweepSpec {
            schema: TANGENT_SWEEP_SPEC_SCHEMA.into(),
            family: SweepFamilySpec::Slots(SweepSlots::of(presentation)),
            demand: DEMAND_FILE.into(),
            top: exact.top.clone(),
            cut: Vec::new(),
            terminals: terminals.unwrap_or_default(),
            box_rules: None,
            relation_rules: None,
            raised: Vec::new(),
            work: "work".into(),
            workers: request.options.workers,
            batch: ExactOptions::default().batch,
            certificate_points: if request.options.certificate {
                CertificateOptions::default().points
            } else {
                0
            },
            max_primes: ExactOptions::default().max_primes,
            seed: ExactOptions::default().seed,
        };
        write_json(&path, &demand).map_err(|error| context.files(&path, error))?;
        let path = directory.join(SPEC_FILE);
        write_json(&path, &spec).map_err(|error| context.files(&path, error))?;
        Ok(PSweepPackage {
            digest: demand.digest,
            directory: directory.to_owned(),
            estimate,
        })
    }

    /// The result of a package: `None` when it is not there yet; a result of
    /// another demand than the request's, or with its sums in another order, is an
    /// error.
    pub fn sweep_read(
        &self,
        request: &PSweepRequest<'_>,
        directory: &Path,
    ) -> Result<Option<Vec<PReduction>>, PError> {
        let context = Context(self.sweep_presentation(request.presentation)?);
        let path = directory.join(RESULT_FILE);
        let report: Option<SweepReportFile> = read_json(&path)
            .map_err(|message| context.failure(PSweepFailureKind::Files, message))?;
        let Some(report) = report else {
            return Ok(None);
        };
        self.sweep_request_owners(request, &self.sweep_exact_request(request)?)?;
        let digest = self.sweep_digest(request)?;
        if report.digest != digest {
            return Err(context.failure(
                PSweepFailureKind::Digest,
                format!(
                    "{} is of the demand {}, not {digest}",
                    path.display(),
                    report.digest
                ),
            ));
        }
        let labels: Vec<String> = report.sums.iter().map(|sum| sum.label.clone()).collect();
        let (terminals, coefficients) = report
            .reduction(self.coefficient_context())
            .map_err(|message| context.files(&path, message))?;
        if coefficients.len() != request.rhs.len() {
            return Err(context.files(&path, "another number of sums"));
        }
        // The digest does not see the order of the sums in the result.
        if labels != sum_labels(request.rhs.len()) {
            return Err(context.failure(
                PSweepFailureKind::Digest,
                format!(
                    "the sums of {} are labelled {labels:?}, not in the order of the demand",
                    path.display()
                ),
            ));
        }
        let kept = request.options.directory.as_deref().unwrap_or(directory);
        self.sweep_masters(request, &terminals, &coefficients, Some(kept))
            .map(Some)
    }
}

/// The labels of the sums of a request in its files: their numbers.
pub fn sum_labels(sums: usize) -> Vec<String> {
    (0..sums).map(|index| index.to_string()).collect()
}

/// Slots of a family at most.
const MAX_SLOTS: usize = 21;

/// [`PBasis`] in the order of the terms of a reduction.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum BasisOrder {
    Unit,
    Master(String),
    Residual(PTerminalId),
}

impl BasisOrder {
    fn of(basis: &PBasis) -> Self {
        match basis {
            PBasis::Unit => Self::Unit,
            PBasis::Master(name) => Self::Master(name.clone()),
            PBasis::Residual(id) => Self::Residual(*id),
        }
    }

    fn into_basis(self) -> PBasis {
        match self {
            Self::Unit => PBasis::Unit,
            Self::Master(name) => PBasis::Master(name),
            Self::Residual(id) => PBasis::Residual(id),
        }
    }
}

/// Keys of a spec.
pub fn keys_of(list: &[Vec<i64>]) -> Result<Vec<IntegralKey>, String> {
    list.iter()
        .map(|powers| {
            IntegralKey::try_new(powers.iter().copied()).map_err(|error| error.to_string())
        })
        .collect()
}

/// The terminals of a spec.
impl SweepTerminalsSpec {
    pub fn choice(&self) -> Result<TerminalChoice, String> {
        match self {
            Self::Automatic => Ok(TerminalChoice::Automatic),
            Self::Fixed(list) => keys_of(list).map(TerminalChoice::Fixed),
            Self::Avoiding { avoiding } => keys_of(avoiding).map(TerminalChoice::Avoiding),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::propagator::testing::boxed_kite_library;

    /// The values of a result that were not certified, from its statistics.
    #[test]
    fn uncertified_values_are_read_from_the_statistics() {
        let with = |statistics: serde_json::Value| SweepReportFile {
            statistics,
            ..SweepReportFile::new("ok", "digest", "demand")
        };
        use serde_json::json;
        assert_eq!(
            with(json!({"values": 5, "certified": 5})).uncertified(),
            Some(0)
        );
        assert_eq!(
            with(json!({"values": 5, "certified": 4})).uncertified(),
            Some(1)
        );
        assert_eq!(with(json!({"uncertified": 0})).uncertified(), Some(0));
        assert_eq!(with(serde_json::Value::Null).uncertified(), None);
        assert_eq!(with(json!({"values": 5})).uncertified(), None);
    }

    /// The terminals of a spec, in the forms of a spec file.
    #[test]
    fn the_terminals_of_a_spec_have_three_forms() {
        let read = |text: &str| -> TerminalChoice {
            let spec: SweepTerminalsSpec = serde_json::from_str(text).unwrap();
            let again: SweepTerminalsSpec =
                serde_json::from_str(&serde_json::to_string(&spec).unwrap()).unwrap();
            assert_eq!(spec, again);
            spec.choice().unwrap()
        };
        assert!(matches!(read("\"automatic\""), TerminalChoice::Automatic));
        match read("[[1, 2], [1, -1]]") {
            TerminalChoice::Fixed(keys) => assert_eq!(keys[1].powers(), [1, -1]),
            other => panic!("{other:?}"),
        }
        match read("{\"avoiding\": [[1, 1]]}") {
            TerminalChoice::Avoiding(keys) => assert_eq!(keys[0].powers(), [1, 1]),
            other => panic!("{other:?}"),
        }
        for bad in ["\"some\"", "{\"avoid\": [[1, 1]]}"] {
            assert!(serde_json::from_str::<SweepTerminalsSpec>(bad).is_err());
        }
    }

    /// The owner of the two-loop top has five slots: a build without that arity
    /// refuses before the sweep.
    #[test]
    fn missing_owner_arities_are_refused_up_front() {
        let library = boxed_kite_library().unwrap();
        let kite = PresentationId(1);
        let full = Some(0b11111);
        assert_eq!(
            *library.needed_arities(kite, full).unwrap(),
            BTreeSet::from([5])
        );
        assert_eq!(
            library.needed_arities(kite, None).unwrap(),
            library.needed_arities(kite, full).unwrap()
        );
        for compiled in [&[5][..], &[2, 5, 9]] {
            library.sweep_owners(kite, None, compiled).unwrap();
            library.sweep_owners(kite, full, compiled).unwrap();
        }
        for compiled in [&[][..], &[1, 2, 3, 4, 9]] {
            match library.sweep_owners(kite, full, compiled) {
                Err(PError::Sweep(failure)) => {
                    assert_eq!(failure.kind, PSweepFailureKind::Unsupported);
                    assert!(failure.message.contains("arity [5]"), "{failure}");
                }
                other => panic!("{other:?}"),
            }
            // Fewer lines need no such owner.
            library.sweep_owners(kite, Some(0b01111), compiled).unwrap();
        }
        assert!(library.sweep_supports(kite).is_ok());
        // The tables would refuse the key itself.
        let key = IntegralKey::try_new([1i64; 5]).unwrap();
        library
            .sweep_supports_keys(kite, std::slice::from_ref(&key))
            .unwrap();
        // The only sector of this library is that of the key.
        assert_eq!(library.smallest_sectors(kite).unwrap(), [0b11111]);
        assert!(library.sweep_supports_with(kite, &[2, 5]).is_ok());
        assert!(library.sweep_supports_with(kite, &[2, 4]).is_err());
        let refused = |compiled: &[usize]| {
            library
                .uncompiled_owner(kite, &key, compiled)
                .unwrap()
                .is_some()
        };
        assert!(refused(&[1, 2, 3, 4]) && !refused(&[5]));
    }
}
