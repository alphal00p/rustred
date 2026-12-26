//! The Scheme lane (M5 A1 schemes): Forcer's hand-chosen reduction schemes of
//! the custom nodes, ported into RustRed as data-driven template lanes. RustRed
//! stays the engine: Forcer supplies only the choice and the ORDER of the rules;
//! every rule is a combination of RustRed's own IBP rows, verified exactly.
//!
//! - A scheme is one JSON file (schema `rustred.p-scheme.v2`): the node's graph
//!   in Forcer's routing and ISP basis, an ORDERED rule list (the dispatch order:
//!   `first_valid` in the stored order, strictly followed, no re-sorting), the
//!   descent order key (`order`: lexicographic rows), per-rule metadata (`meta`:
//!   RHS terms, raised lines, rank change, eps-pivot flag, provenance) and the
//!   per-scheme provenance. The embedded schemes are [`EMBEDDED_SCHEMES`];
//!   `RUSTRED_P_SCHEME_DIR` (development) adds or replaces schemes from a
//!   directory of `*.json` files; `RUSTRED_P_SCHEMES` (`all`, `none` or a comma
//!   list) chooses which schemes the assembly uses (default: the files with
//!   `"default": true`). [`P_SCHEME_TEMPLATE_VERSION`] names the meaning of the
//!   embedded set.
//! - The node's presentation ([`PresentationKind::SchemeAdapted`]) has Forcer's
//!   momentum routing and Forcer's dot-product ISPs (with FORCERD's
//!   normalisation, e.g. `Z(n) 2^(n12+n13+n14)` for no1), the lines in canonical
//!   order (`check_on_graph`). The census transports every other presentation
//!   onto it, as Forcer's `DotRewrite` does: the ISP basis of the scheme is the
//!   owner's, whatever basis the inputs or the parent owners use.
//! - Each rule is a polynomial relation `Sum_s r_s(d, n) I(n + s) = 0` on a
//!   domain of `n` (Forcer's pattern). [`SchemeTemplate::extract`] rebuilds it
//!   from the generator's own rows (`RowId::OrdinaryIbp`), shifted and weighted
//!   by a stored certificate `Sum lambda_{k,t}(d, n) Row_k(n + t)`, possibly
//!   with rules verified before it as further generators, and compares it with
//!   the relation exactly in `Q(d)[n]` on the domain. A rule whose parametric
//!   certificate is too expensive may carry a `replay` record instead: the exact
//!   replay of the relation at numeric index points through an independent
//!   verified p library (examples/scheme_replay.rs), with mutation control. A
//!   rule with neither is unverified: the step refuses it unless
//!   `RUSTRED_P_SCHEME_UNVERIFIED=1`.
//! - Descent is proved statically at program build ([`SchemeTemplate::extract`]):
//!   on Apply keys (lines >= 1, ISPs <= 0) every order row is linear, so a
//!   same-owner child at shift `s` is lower iff the row differences at `s` are
//!   lexicographically negative; every term that can stay in the owner is
//!   checked once per rule (the witness), and the step re-checks every child.
//! - Trust rule (b7-schemeload): the stored certificates are verified ONCE, at
//!   the gate (`examples/scheme_check.rs`, which always verifies, and the test
//!   `trusted_scheme_programs_equal_the_verified_ones`), at assembly
//!   ([`SchemeTemplate::extract`]) and on every verified load. A library loaded
//!   WITHOUT the descent certificate from a package whose identity carries this
//!   binary's `P_SCHEME_TEMPLATE_VERSION` and a `P_PACKAGE_REVISION`
//!   ([`package_trusts_scheme_certificates`]) trusts them instead: for the
//!   embedded schemes only (never a `RUSTRED_P_SCHEME_DIR` file), a rule with a
//!   stored certificate counts as certified without rebuilding it from the IBP
//!   rows; the terms, symmetry maps and the descent witness are built exactly as
//!   verified ([`certificate_check`]). `RUSTRED_P_SCHEME_VERIFY=1` verifies
//!   always. Any other package (no revision, another template version, which
//!   the loader refuses anyway) is verified as before. The embedded set is
//!   named by `P_SCHEME_TEMPLATE_VERSION` alone: changing a scheme file means
//!   bumping it (and re-running the gate), as before.
//!
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, OnceLock};

use serde::Deserialize;

use crate::algebra::{
    Coefficient, CoefficientContext, ExactAlgebraLimits, IndexedAlgebraError, IndexedAlgebraLimits,
    IndexedCoefficient, IndexedCoefficientContext,
};
use crate::family::IntegralKey;
use crate::identity::{ParametricIbpGenerator, RowId};
use crate::reduction::{ReductionError, ReductionLimits};
use crate::sector::symmetry::integral_transport::{ExpansionLimits, Prepared};

use super::census::SignedAffineLoopMap;
use super::census_compact::CensusFate;
use super::custom::{PCustomFallback, PFallbackApplied, build_custom_fallback};
use super::error::PError;
use super::lane::{LaneDecision, LaneRoles, OwnerLane, SchemeRoles};
use super::library::{PLibrary, POwnerSpec};
use super::presentation::{NodeRef, Presentation, PresentationKind, Slot, SlotIsp, SlotLine};
use super::step::{PChild, PKeyView, PLaneStep, POrderKey, PStage, PStepContext, PStepOut};
use super::topology::{GraphKey, NodeInfo, PTopo, canonical};
use super::{NodeIndex, PresentationId};

/// scheme-certs: certificate search for replay-only rules (development tooling).
#[cfg(feature = "reconstruction")]
pub mod certify;

/// In a browser, load optional reductions from RUSTRED_P_SCHEME_DIR on demand.
#[cfg(target_arch = "wasm32")]
pub const EMBEDDED_SCHEMES: &[(&str, &str)] = &[];

#[cfg(not(target_arch = "wasm32"))]
/// The embedded schemes, `(name, json)`, generated by SCRATCHPAD/m5-a1-schemes/tools.
pub const EMBEDDED_SCHEMES: &[(&str, &str)] = &[
    ("no1", include_str!("schemes/no1.json")),
    ("haha", include_str!("schemes/haha.json")),
    ("bubu", include_str!("schemes/bubu.json")),
    ("no2", include_str!("schemes/no2.json")),
    // M5 no6: Forcer's no6 scheme with the shipped Custom no6 rules as the
    // fallback of the keys outside its reach; off by default
    // (`RUSTRED_P_SCHEMES=...,no6` puts it on the lane).
    ("no6", include_str!("schemes/no6.json")),
];

#[derive(Debug)]
pub enum SchemeError {
    Mismatch(String),
    Failure(PError),
}

impl fmt::Display for SchemeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mismatch(reason) => write!(f, "scheme template: {reason}"),
            Self::Failure(error) => error.fmt(f),
        }
    }
}

impl From<PError> for SchemeError {
    fn from(error: PError) -> Self {
        Self::Failure(error)
    }
}

impl From<SchemeError> for PError {
    fn from(error: SchemeError) -> Self {
        match error {
            SchemeError::Mismatch(reason) => PError::Contract(format!("scheme template: {reason}")),
            SchemeError::Failure(error) => error,
        }
    }
}

fn indexed(error: IndexedAlgebraError) -> PError {
    ReductionError::IndexedAlgebra(error).into()
}

fn exact(error: crate::algebra::ExactAlgebraError) -> PError {
    ReductionError::ExactAlgebra(error).into()
}

fn exact_error(error: crate::algebra::ExactAlgebraError) -> PError {
    exact(error)
}

type PolyRecord = Vec<(Vec<u32>, String)>;

#[derive(Deserialize)]
struct LineRecord {
    #[allow(dead_code)]
    forcer: u16,
    tail: u8,
    head: u8,
    momentum: Vec<i64>,
}

#[derive(Deserialize)]
struct IspRecord {
    #[allow(dead_code)]
    forcer: u16,
    left: Vec<i64>,
    right: Vec<i64>,
}

/// A stored certificate as the scheme file writes it.
type CertificateRecord = Vec<(String, serde_json::Value, Vec<i64>, PolyRecord)>;

/// A parsed certificate: per generator its seed shift and coefficient.
type Certificate = Vec<(Generator, Vec<i64>, Poly)>;

/// How a scheme file's certificates are read: in full ([`CertificateRecord`])
/// or only noted as present ([`serde::de::IgnoredAny`], the light registry
/// parse of the embedded schemes, b7-schemeload: certificates are parsed only
/// when they are verified).
trait CertificateField {
    fn parse(&self) -> Result<Option<Certificate>, String>;
}

impl CertificateField for CertificateRecord {
    fn parse(&self) -> Result<Option<Certificate>, String> {
        let mut out = Vec::with_capacity(self.len());
        for (kind, reference, shift, poly) in self {
            let generator = match kind.as_str() {
                "row" => {
                    let pair = reference.as_array().ok_or("row reference")?;
                    let i = pair.first().and_then(|v| v.as_u64()).ok_or("row i")? as usize;
                    let j = pair.get(1).and_then(|v| v.as_u64()).ok_or("row j")? as usize;
                    Generator::Row(i, j)
                }
                "rule" => Generator::Rule(reference.as_str().ok_or("rule reference")?.to_owned()),
                other => return Err(format!("generator kind {other}")),
            };
            out.push((generator, shift.clone(), Poly::parse(poly)?));
        }
        Ok(Some(out))
    }
}

impl CertificateField for serde::de::IgnoredAny {
    fn parse(&self) -> Result<Option<Certificate>, String> {
        Ok(None)
    }
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "C: Deserialize<'de>"))]
#[allow(clippy::type_complexity)]
struct RuleRecord<C> {
    name: String,
    pattern: Vec<serde_json::Value>,
    master: bool,
    #[serde(default)]
    relation: Option<Vec<(Vec<i64>, PolyRecord)>>,
    #[serde(default)]
    certificate: Option<C>,
    /// Forcer's own terms `Z(n) = Sum c_j Z(n + s_j)`, `c_j = num / Prod den^e`.
    #[serde(default)]
    terms: Option<Vec<(Vec<i64>, PolyRecord, Vec<(PolyRecord, u32)>)>>,
    /// The exact numeric-point replay of the rule through an independent p
    /// library (`result` must be `PASS`), for a rule without a certificate.
    #[serde(default)]
    replay: Option<ReplayRecord>,
    /// Precomputed per-rule metadata (terms, raised lines, rank change, eps
    /// pivot, provenance): carried verbatim, read by tools and reports.
    #[serde(default)]
    meta: serde_json::Value,
    /// `"permutation"`: a relabelling `I(n) = sign I(m)`, `m_b = n_{source[b]}`
    /// (Forcer's `id Z(n) = Z(sigma n)` rules), certified by `momentum_map`.
    #[serde(default)]
    kind: Option<String>,
    /// 1-based Forcer slots: child slot `b` takes the key's power of slot
    /// `source[b]`.
    #[serde(default)]
    source: Option<Vec<usize>>,
    /// The unimodular change of variables `v -> A v`, `v = (k_1..k_L, q)`,
    /// with `A^T Q_{source[b]} A = +-Q_b` for every slot form present.
    #[serde(default)]
    momentum_map: Option<Vec<Vec<i64>>>,
    /// Pairs of 1-based Forcer slots that must differ (FORM
    /// `if (match(Z(.., nK?!{nA?}, ..)))`).
    #[serde(default)]
    distinct: Option<Vec<(usize, usize)>>,
    /// `"terms"`: a rule with both a certified `relation` and Forcer's `terms`
    /// dispatches on the terms (cheaper per step); the program build checks
    /// that the terms are the relation divided by its pivot, exactly.
    #[serde(default)]
    dispatch: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ReplayRecord {
    pub oracle: String,
    pub points: u32,
    pub d_values: String,
    pub mutants_rejected: u32,
    pub result: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum OrderRow {
    /// `Sum max(0, -n)` over every slot: the numerator rank.
    Rank,
    /// `Sum max(0, n)` over the lines.
    LineSum,
    /// `Sum w_a n_a` in Forcer's slot order; with `when`, only in that numerator
    /// regime (`rank_positive` or `rank_zero`) and 0 in the other. Keys compared
    /// at such a row have equal rank (the first row must be `rank`), so they are
    /// in the same regime: Forcer's loop 1 (numerators left) and loop 2 (none).
    Linear {
        weights: Vec<i64>,
        #[serde(default)]
        when: Option<Regime>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Regime {
    RankPositive,
    RankZero,
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "C: Deserialize<'de>"))]
struct SchemeFile<C> {
    schema: String,
    scheme: String,
    loops: u8,
    vertices: u8,
    s: u8,
    t: u8,
    lines: Vec<LineRecord>,
    isps: Vec<IspRecord>,
    dispatch: String,
    order: Vec<OrderRow>,
    #[serde(default)]
    default: bool,
    verify_order: Vec<String>,
    rules: Vec<RuleRecord<C>>,
    /// 1-based Forcer slots: after the `order` rows, the rank, the line sum
    /// and `|n_a|` in this order decide between symmetric representatives
    /// (a scheme with permutation rules needs it).
    #[serde(default)]
    tiebreak: Vec<usize>,
    /// M5 no6: `"custom"` = keys no rule takes are closed by the node's
    /// Custom payload (the assembly attaches it to the Scheme owner).
    #[serde(default)]
    fallback: Option<String>,
}

/// One slot condition of a Forcer pattern, `lo <= n <= hi`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cond {
    lo: i64,
    hi: i64,
}

impl Cond {
    fn parse(value: &serde_json::Value) -> Result<Self, String> {
        if let Some(v) = value.as_i64() {
            return Ok(Self { lo: v, hi: v });
        }
        let (lo, hi) = match value.as_str() {
            Some("pos") => (1, i64::MAX),
            Some("gt1") => (2, i64::MAX),
            Some("neg") => (i64::MIN, -1),
            Some("neg0") => (i64::MIN, 0),
            Some("lt-1") => (i64::MIN, -2),
            // FORM `n?!{nK?}`: free here, the pair is a rule-level condition.
            Some("any") => (i64::MIN, i64::MAX),
            Some(text) if text.starts_with("ne:") => (i64::MIN, i64::MAX),
            // FORM repeated wildcard: the slot equals an earlier one.
            Some(text) if text.starts_with("eq:") => (i64::MIN, i64::MAX),
            // FORM `n?{>=K}`.
            Some(text) if text.starts_with("ge:") => {
                let k: i64 = text[3..]
                    .parse()
                    .map_err(|_| format!("pattern entry {value}"))?;
                (k, i64::MAX)
            }
            _ => return Err(format!("pattern entry {value}")),
        };
        Ok(Self { lo, hi })
    }

    fn holds(self, n: i64) -> bool {
        self.lo <= n && n <= self.hi
    }

    fn fixed(self) -> Option<i64> {
        (self.lo == self.hi).then_some(self.lo)
    }

    /// `self + t` lies inside `outer` (infinite bounds stay infinite).
    fn shifted_inside(self, t: i64, outer: Self) -> bool {
        let move_bound = |b: i64| {
            if b == i64::MIN || b == i64::MAX {
                b
            } else {
                b.saturating_add(t)
            }
        };
        outer.lo <= move_bound(self.lo) && move_bound(self.hi) <= outer.hi
    }
}

/// A Forcer-convention polynomial in `(d, n_1..n_14)`.
struct Poly(Vec<(Vec<u32>, i64, i64)>);

impl Poly {
    fn parse(record: &PolyRecord) -> Result<Self, String> {
        let mut terms = Vec::with_capacity(record.len());
        for (exponents, value) in record {
            let (num, den) = match value.split_once('/') {
                Some((n, d)) => (n.parse::<i64>(), d.parse::<i64>()),
                None => (value.parse::<i64>(), Ok(1)),
            };
            let (num, den) = (
                num.map_err(|e| e.to_string())?,
                den.map_err(|e| e.to_string())?,
            );
            terms.push((exponents.clone(), num, den));
        }
        Ok(Self(terms))
    }
}

#[allow(clippy::type_complexity)]
struct ParsedRule {
    name: String,
    /// Forcer slot order.
    pattern: Vec<Cond>,
    /// Pairs of Forcer slots that must differ (FORM `n?!{nK?}`).
    distinct: Vec<(usize, usize)>,
    /// Pairs of Forcer slots that must be equal (FORM `n?,..,n?`).
    equal: Vec<(usize, usize)>,
    /// A permutation rule: `(source, momentum map)`, Forcer slots, 0-based.
    permutation: Option<(Vec<usize>, Vec<Vec<i64>>)>,
    /// Dispatch on Forcer's terms although a relation is given (`"dispatch": "terms"`).
    dispatch_terms: bool,
    master: bool,
    relation: Vec<(Vec<i64>, Poly)>,
    certificate: Option<Vec<(Generator, Vec<i64>, Poly)>>,
    /// The file stores a certificate (parsed in `certificate` unless the
    /// scheme was read light).
    has_certificate: bool,
    raw: Vec<(Vec<i64>, Poly, Vec<(Poly, u32)>)>,
    replay: Option<ReplayRecord>,
    meta: serde_json::Value,
}

enum Generator {
    /// `(differentiated loop, contraction momentum)`.
    Row(usize, usize),
    Rule(String),
}

struct Scheme {
    name: String,
    loops: u8,
    topo: PTopo,
    key: GraphKey,
    lines: Vec<LineRecord>,
    isps: Vec<IspRecord>,
    order: Vec<OrderRow>,
    default: bool,
    verify_order: Vec<String>,
    rules: Vec<ParsedRule>,
    /// 0-based Forcer slots of the tie-break rows.
    tiebreak: Vec<usize>,
    /// M5 no6: the owner carries the node's Custom payload as its fallback.
    fallback: bool,
    /// One of [`EMBEDDED_SCHEMES`] (not replaced by `RUSTRED_P_SCHEME_DIR`):
    /// only these may be trusted ([`certificate_check`]).
    embedded: bool,
    /// Read light (certificates noted, not parsed): verification re-reads
    /// `source` in full.
    light: bool,
    source: &'static str,
}

fn parse_scheme(json: &str) -> Result<Scheme, String> {
    let file: SchemeFile<CertificateRecord> =
        serde_json::from_str(json).map_err(|e| e.to_string())?;
    scheme_of_file(file, false)
}

/// An embedded scheme read light: its certificates are noted, not parsed.
fn parse_scheme_light(json: &'static str) -> Result<Scheme, String> {
    let file: SchemeFile<serde::de::IgnoredAny> =
        serde_json::from_str(json).map_err(|e| e.to_string())?;
    let mut scheme = scheme_of_file(file, true)?;
    scheme.source = json;
    Ok(scheme)
}

fn scheme_of_file<C: CertificateField>(file: SchemeFile<C>, light: bool) -> Result<Scheme, String> {
    if file.schema != "rustred.p-scheme.v2" {
        return Err(format!("schema {}", file.schema));
    }
    if file.dispatch != "first_valid" {
        return Err(format!("dispatch {}", file.dispatch));
    }
    let slots = file.lines.len() + file.isps.len();
    for row in &file.order {
        if let OrderRow::Linear { weights, when } = row {
            if weights.len() != slots {
                return Err(format!(
                    "an order row with {} weights for {slots} slots",
                    weights.len()
                ));
            }
            if when.is_some() && !matches!(file.order.first(), Some(OrderRow::Rank)) {
                return Err("a regime row needs the rank as the first order row".to_owned());
            }
        }
    }
    let topo = PTopo::new(
        file.vertices,
        file.s,
        file.t,
        file.lines.iter().map(|line| (line.tail, line.head, 0)),
    );
    let (key, _) = canonical(&topo);
    let mut rules = Vec::with_capacity(file.rules.len());
    for record in &file.rules {
        let pattern = (record.pattern.iter())
            .map(Cond::parse)
            .collect::<Result<Vec<_>, _>>()?;
        let mut distinct = Vec::new();
        let mut equal = Vec::new();
        for (a, value) in record.pattern.iter().enumerate() {
            for (prefix, out) in [("ne:", &mut distinct), ("eq:", &mut equal)] {
                if let Some(other) = value.as_str().and_then(|text| text.strip_prefix(prefix)) {
                    let k: usize = other
                        .parse()
                        .map_err(|_| format!("pattern entry {value}"))?;
                    if k == 0 || k > slots || k - 1 == a {
                        return Err(format!("pattern entry {value}"));
                    }
                    out.push((a, k - 1));
                }
            }
        }
        for &(a, b) in record.distinct.iter().flatten() {
            if a == 0 || b == 0 || a > slots || b > slots || a == b {
                return Err(format!("rule {}: distinct pair ({a}, {b})", record.name));
            }
            distinct.push((a - 1, b - 1));
        }
        let permutation = match record.kind.as_deref() {
            None => None,
            Some("permutation") => {
                let source = record
                    .source
                    .as_ref()
                    .ok_or("a permutation rule without a source")?;
                let map = record
                    .momentum_map
                    .clone()
                    .ok_or("a permutation rule without a momentum map")?;
                let lines = file.lines.len();
                let mut seen = vec![false; slots];
                if source.len() != slots {
                    return Err(format!(
                        "rule {}: {} source entries for {slots} slots",
                        record.name,
                        source.len()
                    ));
                }
                let mut zero_based = Vec::with_capacity(slots);
                for (b, &a) in source.iter().enumerate() {
                    if a == 0 || a > slots || seen[a - 1] || ((a - 1) < lines) != (b < lines) {
                        return Err(format!(
                            "rule {}: source {source:?} is not a permutation of lines and ISPs",
                            record.name
                        ));
                    }
                    seen[a - 1] = true;
                    zero_based.push(a - 1);
                }
                let width = usize::from(file.loops) + 1;
                if map.len() != width || map.iter().any(|row| row.len() != width) {
                    return Err(format!(
                        "rule {}: a momentum map that is not {width} x {width}",
                        record.name
                    ));
                }
                if record.master
                    || record.relation.is_some()
                    || record.terms.is_some()
                    || record.certificate.is_some()
                {
                    return Err(format!(
                        "rule {}: a permutation rule with terms",
                        record.name
                    ));
                }
                Some((zero_based, map))
            }
            Some(other) => return Err(format!("rule {}: kind {other}", record.name)),
        };
        let mut relation = Vec::new();
        for (shift, poly) in record.relation.iter().flatten() {
            relation.push((shift.clone(), Poly::parse(poly)?));
        }
        let certificate = match &record.certificate {
            None => None,
            Some(field) => field.parse()?,
        };
        let mut raw = Vec::new();
        for (shift, num, dens) in record.terms.iter().flatten() {
            let mut factors = Vec::with_capacity(dens.len());
            for (den, power) in dens {
                factors.push((Poly::parse(den)?, *power));
            }
            raw.push((shift.clone(), Poly::parse(num)?, factors));
        }
        if pattern.len() != slots {
            return Err(format!(
                "rule {}: {} pattern entries for {slots} slots",
                record.name,
                pattern.len()
            ));
        }
        if rules
            .iter()
            .any(|rule: &ParsedRule| rule.name == record.name)
        {
            return Err(format!("rule {} twice", record.name));
        }
        rules.push(ParsedRule {
            name: record.name.clone(),
            pattern,
            distinct,
            equal,
            permutation,
            dispatch_terms: match record.dispatch.as_deref() {
                None => false,
                Some("terms") => true,
                Some(other) => return Err(format!("rule {}: dispatch {other}", record.name)),
            },
            master: record.master,
            relation,
            certificate,
            has_certificate: record.certificate.is_some(),
            raw,
            replay: record.replay.clone(),
            meta: record.meta.clone(),
        });
    }
    let mut tiebreak = Vec::with_capacity(file.tiebreak.len());
    for &a in &file.tiebreak {
        if a == 0 || a > slots || tiebreak.contains(&(a - 1)) {
            return Err(format!("tiebreak slot {a}"));
        }
        tiebreak.push(a - 1);
    }
    if tiebreak.is_empty() && rules.iter().any(|rule| rule.permutation.is_some()) {
        return Err("permutation rules without tiebreak rows".to_owned());
    }
    let fallback = match file.fallback.as_deref() {
        None => false,
        Some("custom") => true,
        Some(other) => return Err(format!("fallback {other:?}")),
    };
    Ok(Scheme {
        name: file.scheme,
        loops: file.loops,
        topo,
        key,
        lines: file.lines,
        isps: file.isps,
        order: file.order,
        default: file.default,
        verify_order: file.verify_order,
        rules,
        tiebreak,
        fallback,
        embedded: false,
        light,
        source: "",
    })
}

/// Every known scheme: the embedded ones, then `RUSTRED_P_SCHEME_DIR` (a file
/// replaces the embedded scheme of the same name).
fn registry() -> Result<&'static [Scheme], PError> {
    static SCHEMES: OnceLock<Result<Vec<Scheme>, String>> = OnceLock::new();
    SCHEMES
        .get_or_init(|| {
            let mut schemes: Vec<Scheme> = Vec::new();
            for (name, json) in EMBEDDED_SCHEMES {
                let mut scheme =
                    parse_scheme_light(json).map_err(|e| format!("embedded scheme {name}: {e}"))?;
                scheme.embedded = true;
                if scheme.name != *name {
                    return Err(format!("embedded scheme {name} is named {}", scheme.name));
                }
                schemes.push(scheme);
            }
            if let Ok(dir) = std::env::var("RUSTRED_P_SCHEME_DIR") {
                let mut paths: Vec<_> = std::fs::read_dir(&dir)
                    .map_err(|e| format!("{dir}: {e}"))?
                    .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                    .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
                    .collect();
                paths.sort();
                for path in paths {
                    let json = std::fs::read_to_string(&path)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                    let scheme =
                        parse_scheme(&json).map_err(|e| format!("{}: {e}", path.display()))?;
                    schemes.retain(|other| other.name != scheme.name);
                    schemes.push(scheme);
                }
            }
            for (i, a) in schemes.iter().enumerate() {
                if schemes[i + 1..]
                    .iter()
                    .any(|b| b.loops == a.loops && b.key == a.key)
                {
                    return Err(format!("two schemes for the graph of {}", a.name));
                }
            }
            Ok(schemes)
        })
        .as_ref()
        .map(Vec::as_slice)
        .map_err(|error| PError::MalformedLibrary(format!("p schemes: {error}")))
}

/// The scheme names the assembly uses: `RUSTRED_P_SCHEMES` (`all`, `none` or a
/// comma list; `RUSTRED_P_SCHEME=0` is `none`), else the default ones.
fn enabled(scheme: &Scheme) -> bool {
    if std::env::var("RUSTRED_P_SCHEME").is_ok_and(|value| value == "0") {
        return false;
    }
    match std::env::var("RUSTRED_P_SCHEMES") {
        Ok(list) => match list.as_str() {
            "all" => true,
            "none" | "" => false,
            list => list.split(',').any(|name| name.trim() == scheme.name),
        },
        Err(_) => scheme.default,
    }
}

/// The scheme of `node` in the registry, enabled or not.
fn scheme_of(node: &NodeInfo) -> Result<Option<(usize, &'static Scheme)>, PError> {
    if node.eps_lines != 0 {
        return Ok(None);
    }
    Ok(registry()?
        .iter()
        .enumerate()
        .find(|(_, scheme)| node.loops == scheme.loops && node.key == scheme.key))
}

/// The scheme the assembly uses for `node`, if one is embedded (or given in
/// `RUSTRED_P_SCHEME_DIR`) for its graph and enabled.
pub fn scheme_for(node: &NodeInfo) -> Option<SchemeRoles> {
    let (index, scheme) = scheme_of(node).ok().flatten()?;
    enabled(scheme).then(|| SchemeRoles {
        scheme: u8::try_from(index).unwrap_or(u8::MAX),
    })
}

/// The names of every known scheme, with whether the assembly uses it.
pub fn scheme_names() -> Result<Vec<(String, bool)>, PError> {
    Ok(registry()?
        .iter()
        .map(|s| (s.name.clone(), enabled(s)))
        .collect())
}

/// Whether the scheme of `node` closes the keys no rule takes with the node's
/// Custom payload (M5 no6, `"fallback": "custom"`).
pub fn scheme_fallback(node: &NodeInfo) -> Result<bool, PError> {
    Ok(scheme_at(node)?.fallback)
}

/// Whether the scheme of `node` ends in a master (the corner terminal).
pub fn scheme_has_corner(node: &NodeInfo) -> Result<bool, PError> {
    Ok(scheme_at(node)?.rules.iter().any(|rule| rule.master))
}

/// The scheme of `node` with its certificates parsed (the registry reads the
/// embedded files light), for the certificate tools.
#[cfg_attr(not(feature = "reconstruction"), allow(dead_code))]
enum FullScheme {
    Registry(&'static Scheme),
    Parsed(Box<Scheme>),
}

impl std::ops::Deref for FullScheme {
    type Target = Scheme;
    fn deref(&self) -> &Scheme {
        match self {
            Self::Registry(scheme) => scheme,
            Self::Parsed(scheme) => scheme,
        }
    }
}

#[cfg_attr(not(feature = "reconstruction"), allow(dead_code))]
fn full_scheme_at(node: &NodeInfo) -> Result<FullScheme, PError> {
    let scheme = scheme_at(node)?;
    if !scheme.light {
        return Ok(FullScheme::Registry(scheme));
    }
    let mut full = parse_scheme(scheme.source)
        .map_err(|e| PError::MalformedLibrary(format!("scheme {}: {e}", scheme.name)))?;
    full.embedded = scheme.embedded;
    Ok(FullScheme::Parsed(Box::new(full)))
}

fn scheme_at(node: &NodeInfo) -> Result<&'static Scheme, PError> {
    scheme_of(node)?.map(|(_, scheme)| scheme).ok_or_else(|| {
        PError::Contract(format!(
            "no scheme for node {} ({})",
            node.index,
            node.key.to_hex()
        ))
    })
}

/// Forcer slot `a` (0-based, `0..14`) -> presentation slot, and the slots.
struct Layout {
    perm: Vec<usize>,
    slots: Vec<Slot>,
}

fn layout(scheme: &Scheme, graph: &PTopo) -> Result<Layout, PError> {
    let fail = |detail: String| PError::Contract(format!("scheme {}: {detail}", scheme.name));
    let (key, canon) = canonical(&scheme.topo);
    let (graph_key, _) = canonical(graph);
    if key != graph_key {
        return Err(fail("the node is not the scheme's graph".to_owned()));
    }
    let mapped = canon.apply(&scheme.topo);
    if mapped.lines != graph.lines
        || (mapped.s, mapped.t) != (graph.s.min(graph.t), graph.s.max(graph.t))
    {
        return Err(fail(
            "the canonical labelling differs from the node's".to_owned(),
        ));
    }
    let vm = &canon.vertex_map;
    let eps = if vm[usize::from(scheme.topo.s)] == graph.s {
        1
    } else if vm[usize::from(scheme.topo.s)] == graph.t {
        -1
    } else {
        return Err(fail("q does not enter at an external vertex".to_owned()));
    };
    let width = usize::from(scheme.loops) + 1;
    let lines = scheme.lines.len();
    let mut perm = vec![usize::MAX; lines + scheme.isps.len()];
    let mut slots: Vec<Option<Slot>> = vec![None; lines];
    for (a, line) in scheme.lines.iter().enumerate() {
        let c = usize::from(canon.line_map[a]);
        let (u, v, _) = graph.lines[c];
        let (tail, head) = (vm[usize::from(line.tail)], vm[usize::from(line.head)]);
        let sign = if (tail, head) == (u, v) {
            1
        } else if (head, tail) == (u, v) {
            -1
        } else {
            return Err(fail(format!("line {a} does not map onto line {c}")));
        };
        if line.momentum.len() != width {
            return Err(fail(format!(
                "line {a} has {} momentum entries",
                line.momentum.len()
            )));
        }
        let mut momentum: Vec<i64> = line.momentum.iter().map(|x| sign * x).collect();
        momentum[width - 1] *= eps;
        perm[a] = c;
        slots[c] = Some(Slot::Line(SlotLine {
            momentum,
            eps_units: 0,
        }));
    }
    let mut out: Vec<Slot> = slots
        .into_iter()
        .map(|slot| slot.ok_or_else(|| fail("a canonical line has no scheme line".to_owned())))
        .collect::<Result<_, _>>()?;
    for (index, isp) in scheme.isps.iter().enumerate() {
        let external = |row: &[i64]| {
            let mut row = row.to_vec();
            row[width - 1] *= eps;
            row
        };
        perm[lines + index] = lines + index;
        out.push(Slot::Isp(SlotIsp {
            left: external(&isp.left),
            right: external(&isp.right),
        }));
    }
    Ok(Layout { perm, slots: out })
}

/// The scheme-adapted presentation of `node`.
pub fn scheme_presentation(
    node: &NodeInfo,
    roles: &SchemeRoles,
    id: PresentationId,
    context: &CoefficientContext,
) -> Result<Presentation, PError> {
    let _ = roles;
    let scheme = scheme_at(node)?;
    let layout = layout(scheme, &node.topo)?;
    Presentation::from_slots(
        id,
        PresentationKind::SchemeAdapted,
        &format!("p_node_{}", node.key.to_hex()),
        node.loops,
        layout.slots,
        context,
        Some(NodeRef {
            index: NodeIndex(node.index),
            graph_key: Arc::clone(&node.key.0),
        }),
    )
}

/// One rule in presentation coordinates.
#[derive(Clone, Debug)]
#[allow(clippy::type_complexity)]
pub struct SchemeRule {
    pub name: String,
    /// Presentation slot order.
    pattern: Vec<Cond>,
    /// Presentation slots that must differ.
    distinct: Vec<(usize, usize)>,
    /// Presentation slots that must be equal.
    equal: Vec<(usize, usize)>,
    /// A permutation rule (presentation slots): the child's slot `b` takes the
    /// key's power of slot `source[b]`; the sign is `(-1)^(m_b)` for every
    /// `b` in `flips` (`m` the child).
    permutation: Option<Permutation>,
    pub master: bool,
    /// `(shift, r_s)`, the zero shift first.
    terms: Vec<(Vec<i64>, IndexedCoefficient)>,
    /// A rule without a relation: Forcer's `c_j` as `(shift, num, dens)`, signed.
    raw: Vec<(Vec<i64>, IndexedCoefficient, Vec<(IndexedCoefficient, u32)>)>,
    pub verified: bool,
    pub verification: Verification,
    /// The precomputed metadata of the scheme file (verbatim).
    pub meta: serde_json::Value,
}

/// A relabelling rule in presentation slots.
#[derive(Clone, Debug)]
struct Permutation {
    source: Vec<usize>,
    flips: Vec<usize>,
}

/// How a rule is verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verification {
    /// The corner: no relation.
    Master,
    /// Its certificate rebuilds the relation exactly from RustRed's IBP rows.
    Certificate,
    /// Exact replay at numeric index points through an independent p library.
    Replay,
    /// A permutation rule whose momentum map is checked exactly: a unimodular
    /// change of loop momenta carrying every slot form onto +- its image.
    Symmetry,
    /// Neither: refused unless `RUSTRED_P_SCHEME_UNVERIFIED=1`.
    None,
}

/// One row of the descent order key in presentation coordinates.
#[derive(Clone, Debug)]
enum Row {
    Rank,
    LineSum,
    Linear(Vec<i64>, Option<Regime>),
    /// `|n_slot|` (a tie-break row between symmetric representatives).
    Abs(usize),
}

/// The rules of one scheme on its presentation, each checked against the
/// generator's rows.
#[derive(Clone, Debug)]
pub struct SchemeTemplate {
    name: String,
    presentation: PresentationId,
    context: IndexedCoefficientContext,
    /// The Forcer -> presentation slot map.
    perm: Vec<usize>,
    lines: usize,
    order: Vec<Row>,
    rules: Vec<SchemeRule>,
}

/// Whether [`SchemeTemplate::extract_with`] verifies the stored certificates
/// or trusts them (b7-schemeload).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertificateCheck {
    /// Rebuild every certificate from the IBP rows (the gate, assembly,
    /// verified loads, `RUSTRED_P_SCHEME_VERIFY=1`).
    Verify,
    /// Trust the certificates of the embedded set of this binary's
    /// `P_SCHEME_TEMPLATE_VERSION` (a loaded, revisioned package).
    Trust,
}

/// The package identity `identity` (as `library.json` records it) entitles
/// its loaded library to trust the Scheme certificates: it carries this
/// binary's `P_SCHEME_TEMPLATE_VERSION` and a `P_PACKAGE_REVISION` (a package
/// assembled by the gated procedure). Anything else is verified as before.
pub fn package_trusts_scheme_certificates(identity: &str) -> bool {
    let version = format!(
        "P_SCHEME_TEMPLATE_VERSION={}",
        super::P_SCHEME_TEMPLATE_VERSION
    );
    let revision = format!("{}=", super::library::P_PACKAGE_REVISION_KEY);
    let (mut has_version, mut has_revision) = (false, false);
    for entry in identity.split([',', ':']) {
        has_version |= entry == version;
        has_revision |= entry.strip_prefix(&revision).is_some_and(|n| !n.is_empty());
    }
    has_version && has_revision
}

/// The trust rule (b7-schemeload): the Scheme program of `node` in `library`
/// trusts its stored certificates iff the library was loaded from a package
/// that [`package_trusts_scheme_certificates`] (the loader sets
/// [`PLibrary::scheme_certificates_trusted`], never on a verified load), the
/// node's scheme is the embedded one (no `RUSTRED_P_SCHEME_DIR` replacement)
/// and `RUSTRED_P_SCHEME_VERIFY=1` is not set. Otherwise it verifies.
pub fn certificate_check(library: &PLibrary, node: &NodeInfo) -> CertificateCheck {
    let forced = std::env::var("RUSTRED_P_SCHEME_VERIFY").is_ok_and(|value| value == "1");
    let embedded = scheme_of(node)
        .ok()
        .flatten()
        .is_some_and(|(_, scheme)| scheme.embedded);
    if !forced && embedded && library.scheme_certificates_trusted() {
        CertificateCheck::Trust
    } else {
        CertificateCheck::Verify
    }
}

/// `(-1)^(Sum s)`.
fn parity(shift: &[i64]) -> i64 {
    if shift.iter().sum::<i64>().rem_euclid(2) == 0 {
        1
    } else {
        -1
    }
}

struct Builder<'a> {
    context: &'a IndexedCoefficientContext,
    base: &'a CoefficientContext,
    perm: &'a [usize],
    d: Coefficient,
}

impl Builder<'_> {
    fn rational(&self, num: i64, den: i64) -> Result<Coefficient, PError> {
        self.base
            .try_div(
                &self.base.integer(num),
                &self.base.integer(den),
                ExactAlgebraLimits::default(),
            )
            .map_err(exact)
    }

    /// `sign * poly` in presentation coordinates.
    fn poly(&self, poly: &Poly, sign: i64) -> Result<IndexedCoefficient, PError> {
        let limits = ExactAlgebraLimits::default();
        let mut total = self.context.zero();
        for (exponents, num, den) in &poly.0 {
            let mut constant = self.rational(sign * num, *den)?;
            for _ in 0..exponents[0] {
                constant = self
                    .base
                    .try_mul(&constant, &self.d, limits)
                    .map_err(exact)?;
            }
            let mut term = self.context.lift(&constant).map_err(indexed)?;
            for (variable, &power) in exponents.iter().enumerate().skip(1) {
                if power == 0 {
                    continue;
                }
                let index = self
                    .context
                    .index(self.perm[variable - 1])
                    .map_err(indexed)?;
                for _ in 0..power {
                    term = self.context.mul(&term, &index).map_err(indexed)?;
                }
            }
            total = self.context.add(&total, &term).map_err(indexed)?;
        }
        Ok(total)
    }

    fn shift(&self, forcer: &[i64]) -> Vec<i64> {
        let mut out = vec![0; forcer.len()];
        for (a, &s) in forcer.iter().enumerate() {
            out[self.perm[a]] = s;
        }
        out
    }
}

impl SchemeTemplate {
    /// The rules of the scheme on `p` (the scheme-adapted presentation of
    /// `node`), each relation checked against its certificate.
    pub fn extract(p: &Presentation, node: &NodeInfo) -> Result<Self, SchemeError> {
        Self::extract_with(p, node, CertificateCheck::Verify)
    }

    /// [`Self::extract`] with the certificates verified or trusted (`check`).
    /// Trusted, a rule with a stored certificate counts as certified without
    /// rebuilding it from the IBP rows, and the `"dispatch": "terms"` check is
    /// skipped; everything else (layout, terms, symmetry maps, descent witness)
    /// is built as verified, so the program is the same. Use
    /// [`certificate_check`] to choose; trusting a scheme whose certificates
    /// were not verified at the gate is a contract violation.
    pub fn extract_with(
        p: &Presentation,
        node: &NodeInfo,
        check: CertificateCheck,
    ) -> Result<Self, SchemeError> {
        Self::extract_scheme(scheme_at(node)?, p, node, check)
    }

    /// [`Self::extract_with`] for a scheme file given as JSON instead of the
    /// registry's scheme of `node` (tests: a corrupted certificate).
    #[doc(hidden)]
    pub fn extract_from_json(
        json: &str,
        p: &Presentation,
        node: &NodeInfo,
        check: CertificateCheck,
    ) -> Result<Self, SchemeError> {
        let scheme = parse_scheme(json).map_err(SchemeError::Mismatch)?;
        if node.loops != scheme.loops || node.key != scheme.key {
            return Err(SchemeError::Mismatch(format!(
                "scheme {} is not the scheme of node {}",
                scheme.name, node.index
            )));
        }
        Self::extract_scheme(&scheme, p, node, check)
    }

    fn extract_scheme(
        scheme: &Scheme,
        p: &Presentation,
        node: &NodeInfo,
        check: CertificateCheck,
    ) -> Result<Self, SchemeError> {
        let verify = check == CertificateCheck::Verify;
        if verify && scheme.light {
            // The registry read the embedded file light: verify from the
            // full file (same rules, certificates parsed).
            let mut full = parse_scheme(scheme.source).map_err(SchemeError::Mismatch)?;
            full.embedded = scheme.embedded;
            return Self::extract_scheme(&full, p, node, check);
        }
        let layout =
            layout(scheme, &node.topo).map_err(|e| SchemeError::Mismatch(e.to_string()))?;
        if layout.slots != p.slots {
            return Err(SchemeError::Mismatch(format!(
                "presentation {} is not the scheme's layout",
                p.id.0
            )));
        }
        let generation = |error: &dyn fmt::Display| {
            PError::Generation(format!("the IBP rows of presentation {}: {error}", p.id.0))
        };
        let generator = ParametricIbpGenerator::try_new(&p.family).map_err(|e| generation(&e))?;
        // The IBP rows are needed only to verify the certificates.
        let relations = if verify {
            let batch = generator
                .prepare_ordinary_ibp()
                .map_err(|e| generation(&e))?;
            let rows = (0..batch.len()).map(|row| batch.generate(row)).collect();
            batch
                .complete(rows)
                .map_err(|e| generation(&e))?
                .into_relations()
        } else {
            Vec::new()
        };
        let context = generator.context().clone();
        let base = p.family.coefficient_context().clone();
        let d = base.parameter("d").ok_or(PError::ContextMismatch)?;
        let builder = Builder {
            context: &context,
            base: &base,
            perm: &layout.perm,
            d,
        };
        let limits = IndexedAlgebraLimits::default();
        // Relations in presentation coordinates and RustRed's sign.
        let mut converted: BTreeMap<String, BTreeMap<Vec<i64>, IndexedCoefficient>> =
            BTreeMap::new();
        // Trusted, a rule dispatching on Forcer's terms needs its relation only
        // for the checks that are skipped (certificate, terms == relation).
        let on_terms = |rule: &ParsedRule| {
            rule.dispatch_terms && !rule.raw.is_empty() && !rule.relation.is_empty()
        };
        for rule in (scheme.rules.iter())
            .filter(|rule| !rule.master && !rule.relation.is_empty())
            .filter(|rule| verify || !on_terms(rule))
        {
            let mut map = BTreeMap::new();
            for (shift, poly) in &rule.relation {
                map.insert(builder.shift(shift), builder.poly(poly, parity(shift))?);
            }
            converted.insert(rule.name.clone(), map);
        }
        let row_of = |i: usize, j: usize| {
            let wanted = RowId::OrdinaryIbp {
                contraction_momentum: j,
                differentiated_loop: i,
            };
            relations
                .iter()
                .find(|relation| *relation.row_id() == wanted)
        };
        let mut verified: BTreeMap<String, bool> = BTreeMap::new();
        for name in &scheme.verify_order {
            let rule = (scheme.rules.iter())
                .find(|rule| &rule.name == name)
                .ok_or_else(|| PError::MalformedLibrary(format!("scheme rule {name}")))?;
            if !rule.has_certificate {
                continue;
            }
            if !verify {
                // Trusted: verified once at the gate (scheme_check, the
                // embedded-scheme test), for this P_SCHEME_TEMPLATE_VERSION.
                verified.insert(name.clone(), true);
                continue;
            }
            let Some(certificate) = &rule.certificate else {
                return Err(SchemeError::Mismatch(format!(
                    "rule {name}: a certificate that was not read"
                )));
            };
            let fixed: Vec<(usize, i64)> = (rule.pattern.iter().enumerate())
                .filter_map(|(a, cond)| cond.fixed().map(|v| (layout.perm[a], v)))
                .collect();
            let restrict = |value: &IndexedCoefficient| -> Result<IndexedCoefficient, PError> {
                if fixed.is_empty() {
                    return Ok(value.clone());
                }
                Ok(context
                    .specialize_fixed_indices(value, &fixed, limits)
                    .map_err(indexed)?
                    .0)
            };
            let mut sum: BTreeMap<Vec<i64>, IndexedCoefficient> = BTreeMap::new();
            let mut ok = true;
            for (generator, offset, weight) in certificate {
                let t = builder.shift(offset);
                let lambda = builder.poly(weight, parity(offset))?;
                let entries: Vec<(Vec<i64>, IndexedCoefficient)> = match generator {
                    Generator::Row(i, j) => match row_of(*i, *j) {
                        Some(relation) => (relation.terms().iter())
                            .map(|(shift, value)| (shift.values().to_vec(), value.clone()))
                            .collect(),
                        None => {
                            ok = false;
                            break;
                        }
                    },
                    Generator::Rule(other) => {
                        // A verified rule, used only where its own domain holds:
                        // the rule's domain shifted by `t` lies inside it.
                        let inside = (scheme.rules.iter())
                            .find(|g| &g.name == other)
                            .is_some_and(|g| {
                                (rule.pattern.iter().zip(&g.pattern).zip(offset))
                                    .all(|((&mine, &theirs), &t)| mine.shifted_inside(t, theirs))
                            });
                        if verified.get(other) != Some(&true) || !inside {
                            ok = false;
                            break;
                        }
                        (converted[other].iter())
                            .map(|(shift, value)| (shift.clone(), value.clone()))
                            .collect()
                    }
                };
                for (sigma, value) in entries {
                    let moved = context.translate(&value, &t, limits).map_err(indexed)?;
                    let product = context.mul(&lambda, &moved).map_err(indexed)?;
                    let product = restrict(&product)?;
                    let at: Vec<i64> = sigma.iter().zip(&t).map(|(a, b)| a + b).collect();
                    let entry = sum.entry(at).or_insert_with(|| context.zero());
                    *entry = context.add(entry, &product).map_err(indexed)?;
                }
            }
            if ok {
                sum.retain(|_, value| !value.is_zero());
                let mut target = BTreeMap::new();
                for (shift, value) in &converted[name] {
                    let value = restrict(value)?;
                    if !value.is_zero() {
                        target.insert(shift.clone(), value);
                    }
                }
                ok = sum.len() == target.len()
                    && sum.iter().all(|(shift, value)| {
                        target.get(shift).is_some_and(|other| {
                            context.sub(value, other).is_ok_and(|diff| diff.is_zero())
                        })
                    });
            }
            verified.insert(name.clone(), ok);
        }
        let mut rules = Vec::with_capacity(scheme.rules.len());
        for rule in &scheme.rules {
            let mut pattern = vec![
                Cond {
                    lo: i64::MIN,
                    hi: i64::MAX
                };
                layout.perm.len()
            ];
            for (a, &cond) in rule.pattern.iter().enumerate() {
                pattern[layout.perm[a]] = cond;
            }
            let mut terms = Vec::new();
            let mut raw = Vec::new();
            let on_terms = on_terms(rule);
            if !rule.master && (rule.relation.is_empty() || on_terms) {
                for (shift, num, dens) in &rule.raw {
                    let mut factors = Vec::with_capacity(dens.len());
                    for (den, power) in dens {
                        factors.push((builder.poly(den, 1)?, *power));
                    }
                    raw.push((
                        builder.shift(shift),
                        builder.poly(num, parity(shift))?,
                        factors,
                    ));
                }
                if verify
                    && on_terms
                    && !terms_match_relation(
                        &context,
                        &raw,
                        &converted[&rule.name],
                        layout.perm.len(),
                    )?
                {
                    // The certificate proves the relation, not these terms.
                    verified.insert(rule.name.clone(), false);
                }
            } else if !rule.master {
                let map = &converted[&rule.name];
                let zero = vec![0_i64; layout.perm.len()];
                let pivot = map.get(&zero).ok_or_else(|| {
                    SchemeError::Mismatch(format!("rule {} has no zero-shift entry", rule.name))
                })?;
                terms.push((zero.clone(), pivot.clone()));
                terms.extend(
                    (map.iter())
                        .filter(|(shift, _)| **shift != zero)
                        .map(|(shift, value)| (shift.clone(), value.clone())),
                );
            }
            let permutation = match &rule.permutation {
                None => None,
                Some((source, map)) => match symmetry_flips(scheme, rule, source, map) {
                    Ok(flips) => Some((
                        Permutation {
                            source: {
                                let mut out = vec![0; layout.perm.len()];
                                for (b, &a) in source.iter().enumerate() {
                                    out[layout.perm[b]] = layout.perm[a];
                                }
                                out
                            },
                            flips: flips.iter().map(|&b| layout.perm[b]).collect(),
                        },
                        true,
                    )),
                    Err(reason) => {
                        return Err(SchemeError::Mismatch(format!(
                            "rule {}: {reason}",
                            rule.name
                        )));
                    }
                },
            };
            let verification = if rule.master {
                Verification::Master
            } else if permutation.as_ref().is_some_and(|(_, ok)| *ok) {
                Verification::Symmetry
            } else if verified.get(&rule.name) == Some(&true) {
                Verification::Certificate
            } else if rule
                .replay
                .as_ref()
                .is_some_and(|r| r.result == "PASS" && r.mutants_rejected > 0)
            {
                Verification::Replay
            } else {
                Verification::None
            };
            rules.push(SchemeRule {
                name: rule.name.clone(),
                pattern,
                distinct: (rule.distinct.iter())
                    .map(|&(a, b)| (layout.perm[a], layout.perm[b]))
                    .collect(),
                equal: (rule.equal.iter())
                    .map(|&(a, b)| (layout.perm[a], layout.perm[b]))
                    .collect(),
                permutation: permutation.map(|(p, _)| p),
                master: rule.master,
                terms,
                raw,
                verified: verification != Verification::None,
                verification,
                meta: rule.meta.clone(),
            });
        }
        let lines = scheme.lines.len();
        let mut order: Vec<Row> = (scheme.order.iter())
            .map(|row| match row {
                OrderRow::Rank => Row::Rank,
                OrderRow::LineSum => Row::LineSum,
                OrderRow::Linear { weights, when } => {
                    let mut out = vec![0; layout.perm.len()];
                    for (a, &w) in weights.iter().enumerate() {
                        out[layout.perm[a]] = w;
                    }
                    Row::Linear(out, *when)
                }
            })
            .collect();
        if !scheme.tiebreak.is_empty() {
            // Rank and line sum first: each class is finite, so the |n| rows
            // keep the order well founded.
            order.push(Row::Rank);
            order.push(Row::LineSum);
            order.extend(scheme.tiebreak.iter().map(|&a| Row::Abs(layout.perm[a])));
        }
        let template = Self {
            name: scheme.name.clone(),
            presentation: p.id,
            context,
            perm: layout.perm,
            lines,
            order,
            rules,
        };
        template.descent_witness().map_err(SchemeError::Mismatch)?;
        Ok(template)
    }

    /// The order key of an Apply key (lines >= 1, ISPs <= 0).
    fn order(&self, powers: &[i64]) -> super::step::OrderEntries {
        let rank: i64 = powers.iter().filter(|&&p| p < 0).map(|&p| -p).sum();
        let regime = if rank > 0 {
            Regime::RankPositive
        } else {
            Regime::RankZero
        };
        (self.order.iter())
            .map(|row| match row {
                Row::Rank => rank,
                Row::LineSum => powers[..self.lines].iter().filter(|&&p| p > 0).sum(),
                Row::Linear(w, when) if when.is_none_or(|when| when == regime) => {
                    w.iter().zip(powers).map(|(w, p)| w * p).sum()
                }
                Row::Linear(..) => 0,
                Row::Abs(slot) => powers[*slot].abs(),
            })
            .collect()
    }

    /// The static descent witness: for every rule and every RHS shift that can
    /// stay in the owner on the rule's domain (each line `n + s >= 1` possible),
    /// the order key decreases strictly in every numerator regime the rule fires
    /// in; and no shift can make an ISP positive where its coefficient does not
    /// vanish. Holds for every key of the domain at once (the rows are linear on
    /// Apply keys). Returns the number of (shift, regime) pairs checked.
    pub fn descent_witness(&self) -> Result<usize, String> {
        let limits = IndexedAlgebraLimits::default();
        let rules: Vec<WitnessRule<'_>> = (self.rules.iter())
            .map(|rule| WitnessRule {
                name: &rule.name,
                pattern: &rule.pattern,
                shifts: if rule.terms.is_empty() {
                    rule.raw.iter().map(|(s, _, _)| s.as_slice()).collect()
                } else {
                    rule.terms[1..].iter().map(|(s, _)| s.as_slice()).collect()
                },
            })
            .collect();
        static_descent(
            &self.name,
            self.lines,
            &self.order,
            &rules,
            |r, t, slot, v| {
                let rule = &self.rules[r];
                let value = if rule.terms.is_empty() {
                    &rule.raw[t].1
                } else {
                    &rule.terms[t + 1].1
                };
                Ok(self
                    .context
                    .specialize_fixed_indices(value, &[(slot, v)], limits)
                    .map_err(|e| e.to_string())?
                    .0
                    .is_zero())
            },
        )
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Forcer slot `a` (0-based) -> presentation slot.
    pub fn forcer_slots(&self) -> &[usize] {
        &self.perm
    }

    pub fn rules(&self) -> &[SchemeRule] {
        &self.rules
    }

    pub fn presentation(&self) -> PresentationId {
        self.presentation
    }
}

/// Forcer's terms `c_s = num_s / Prod den^e` (RustRed sign) are the relation
/// divided by its pivot: `rel_s Prod den^e + num_s rel_0 = 0` for every shift,
/// exactly in `Q(d)[n]` (a shift missing on one side counts as zero there).
#[allow(clippy::type_complexity)] // (shift, numerator, denominator powers) rows of the scheme file
fn terms_match_relation(
    context: &IndexedCoefficientContext,
    raw: &[(Vec<i64>, IndexedCoefficient, Vec<(IndexedCoefficient, u32)>)],
    relation: &BTreeMap<Vec<i64>, IndexedCoefficient>,
    slots: usize,
) -> Result<bool, PError> {
    let zero = vec![0_i64; slots];
    let Some(pivot) = relation.get(&zero) else {
        return Ok(false);
    };
    for (shift, value) in relation {
        if *shift != zero && !value.is_zero() && !raw.iter().any(|(s, _, _)| s == shift) {
            return Ok(false);
        }
    }
    for (shift, num, dens) in raw {
        let mut product = context.one();
        for (den, power) in dens {
            for _ in 0..*power {
                product = context.mul(&product, den).map_err(indexed)?;
            }
        }
        let mut total = context.mul(num, pivot).map_err(indexed)?;
        if let Some(value) = relation.get(shift) {
            let term = context.mul(value, &product).map_err(indexed)?;
            total = context.add(&total, &term).map_err(indexed)?;
        }
        if !total.is_zero() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The determinant of a small integer matrix (fraction-free elimination).
fn integer_det(matrix: &[Vec<i128>]) -> i128 {
    let n = matrix.len();
    let mut m = matrix.to_vec();
    let (mut sign, mut previous) = (1_i128, 1_i128);
    for k in 0..n {
        if m[k][k] == 0 {
            let Some(p) = (k + 1..n).find(|&r| m[r][k] != 0) else {
                return 0;
            };
            m.swap(k, p);
            sign = -sign;
        }
        for i in k + 1..n {
            for j in k + 1..n {
                m[i][j] = (m[i][j] * m[k][k] - m[i][k] * m[k][j]) / previous;
            }
        }
        previous = m[k][k];
    }
    sign * m[n - 1][n - 1]
}

/// Checks a permutation rule's momentum map in Forcer coordinates: `A`'s
/// last row is `(0, .., 0, +-1)` (q -> +-q), its loop block is unimodular,
/// and `A^T Q_{source[b]} A = s_b Q_b` for every child slot `b` whose source
/// slot is not fixed at 0 on the rule's domain (`2Q = 2 m m^T` for a line,
/// `2Q = l r^T + r l^T` for an ISP; `s_b = -1` only on ISPs). Returns the
/// flipped child slots (0-based Forcer slots).
fn symmetry_flips(
    scheme: &Scheme,
    rule: &ParsedRule,
    source: &[usize],
    map: &[Vec<i64>],
) -> Result<Vec<usize>, String> {
    let width = map.len();
    let last = &map[width - 1];
    if last[..width - 1].iter().any(|&x| x != 0) || last[width - 1].abs() != 1 {
        return Err("the momentum map does not send q to +-q".to_owned());
    }
    let block: Vec<Vec<i128>> = (map[..width - 1].iter())
        .map(|row| row[..width - 1].iter().map(|&x| i128::from(x)).collect())
        .collect();
    if integer_det(&block).abs() != 1 {
        return Err("the momentum map is not unimodular".to_owned());
    }
    let lines = scheme.lines.len();
    let form = |slot: usize| -> Vec<Vec<i128>> {
        let (l, r): (Vec<i128>, Vec<i128>) = if slot < lines {
            let m: Vec<i128> = scheme.lines[slot]
                .momentum
                .iter()
                .map(|&x| i128::from(x))
                .collect();
            (m.clone(), m)
        } else {
            let isp = &scheme.isps[slot - lines];
            (
                isp.left.iter().map(|&x| i128::from(x)).collect(),
                isp.right.iter().map(|&x| i128::from(x)).collect(),
            )
        };
        (0..width)
            .map(|i| (0..width).map(|j| l[i] * r[j] + r[i] * l[j]).collect())
            .collect()
    };
    let a: Vec<Vec<i128>> = map
        .iter()
        .map(|row| row.iter().map(|&x| i128::from(x)).collect())
        .collect();
    let transform = |q: &[Vec<i128>]| -> Vec<Vec<i128>> {
        // A^T Q A
        (0..width)
            .map(|i| {
                (0..width)
                    .map(|j| {
                        let mut total = 0;
                        for k in 0..width {
                            for l in 0..width {
                                total += a[k][i] * q[k][l] * a[l][j];
                            }
                        }
                        total
                    })
                    .collect()
            })
            .collect()
    };
    let mut flips = Vec::new();
    for (b, &src) in source.iter().enumerate() {
        if rule.pattern[src].fixed() == Some(0) {
            continue;
        }
        let image = transform(&form(src));
        let target = form(b);
        if image == target {
            continue;
        }
        let negated: Vec<Vec<i128>> = target
            .iter()
            .map(|row| row.iter().map(|x| -x).collect())
            .collect();
        if b >= lines && image == negated {
            flips.push(b);
            continue;
        }
        return Err(format!(
            "the momentum map does not carry slot {} onto slot {}",
            src + 1,
            b + 1
        ));
    }
    Ok(flips)
}

/// One rule as the static descent witness sees it.
struct WitnessRule<'a> {
    name: &'a str,
    pattern: &'a [Cond],
    /// The RHS shifts other than the zero shift.
    shifts: Vec<&'a [i64]>,
}

/// The order rows' differences at a shift between two Apply keys of the same
/// numerator regime (every row is linear there: lines stay >= 1, ISPs <= 0).
fn order_delta(order: &[Row], lines: usize, shift: &[i64], regime: Regime) -> Vec<i64> {
    (order.iter())
        .map(|row| match row {
            Row::Rank => -shift[lines..].iter().sum::<i64>(),
            Row::LineSum => shift[..lines].iter().sum(),
            Row::Linear(w, when) if when.is_none_or(|when| when == regime) => {
                w.iter().zip(shift).map(|(w, s)| w * s).sum()
            }
            Row::Linear(..) => 0,
            // On Apply keys lines are >= 1 and ISPs <= 0.
            Row::Abs(slot) if *slot < lines => shift[*slot],
            Row::Abs(slot) => -shift[*slot],
        })
        .collect()
}

/// See [`SchemeTemplate::descent_witness`]. `vanishes(rule, term, slot, v)`:
/// the coefficient of that term is zero at `n_slot = v` (on the whole domain).
fn static_descent(
    scheme: &str,
    lines: usize,
    order: &[Row],
    rules: &[WitnessRule<'_>],
    mut vanishes: impl FnMut(usize, usize, usize, i64) -> Result<bool, String>,
) -> Result<usize, String> {
    let mut checked = 0;
    for (r, rule) in rules.iter().enumerate() {
        // The numerator regimes the rule fires in.
        let isp = &rule.pattern[lines..];
        let positive_forced = isp.iter().any(|c| c.hi <= -1);
        let zero_possible = !positive_forced && isp.iter().all(|c| c.lo <= 0 && c.hi >= 0);
        let positive_possible = isp.iter().any(|c| c.lo <= -1);
        let regimes: Vec<Regime> = [
            (positive_possible, Regime::RankPositive),
            (zero_possible, Regime::RankZero),
        ]
        .into_iter()
        .filter_map(|(on, regime)| on.then_some(regime))
        .collect();
        for (t, shift) in rule.shifts.iter().enumerate() {
            for (slot, (&s, cond)) in shift.iter().zip(rule.pattern).enumerate().skip(lines) {
                // ISP powers v + s > 0 only where the coefficient vanishes
                // (Forcer's `n` prefactors).
                let top = cond.hi.min(0);
                if top.saturating_add(s) <= 0 {
                    continue;
                }
                for v in cond.lo.max(1 - s)..=top {
                    if !vanishes(r, t, slot, v)
                        .map_err(|e| format!("scheme {scheme} rule {}: {e}", rule.name))?
                    {
                        return Err(format!(
                            "scheme {scheme} rule {}: ISP slot {slot} reaches the positive power {} ({s:+} at {v})",
                            rule.name,
                            v + s
                        ));
                    }
                }
            }
            let stays = (shift[..lines].iter().zip(rule.pattern))
                .all(|(&s, cond)| cond.hi == i64::MAX || cond.hi.saturating_add(s) >= 1);
            if !stays {
                continue;
            }
            for &regime in &regimes {
                let delta = order_delta(order, lines, shift, regime);
                if delta.iter().find(|&&x| x != 0).is_none_or(|&x| x > 0) {
                    return Err(format!(
                        "scheme {scheme} rule {}: the same-owner shift {shift:?} does not descend ({delta:?}, {regime:?})",
                        rule.name
                    ));
                }
                checked += 1;
            }
        }
    }
    Ok(checked)
}

/// The Scheme program of one owner.
#[derive(Debug)]
pub struct SchemeStep {
    presentation: Arc<Presentation>,
    template: SchemeTemplate,
    lines: usize,
    allow_unverified: bool,
    fallback: Option<SchemeFallback>,
}

/// M5 no6: the node's Custom program closing the keys no scheme rule takes.
///
/// The payload was generated on the Custom presentation of the node, an
/// induced presentation whose slots are those of a top (`target`): its keys
/// are keys of that top. A key of the scheme presentation is transported onto
/// `(target, support)` by the inverse of the census map of that sector (onto
/// this owner, verified exactly), then closed by the Custom rules INSIDE the
/// step: same-sector children stay in the closure (each strictly lower in the
/// Custom order), subsector children leave as Route keys of `target`, the
/// residual (the node corner, checked at build to be the scheme's corner) is
/// the owner's corner terminal. The step never hands a same-sector key back,
/// so no cycle between the two rule sets can form.
#[derive(Debug)]
pub struct SchemeFallback {
    program: Arc<dyn PCustomFallback>,
    target: PresentationId,
    support: u64,
    into: Prepared,
}

impl SchemeFallback {
    /// The Custom program, its presentation and its owner support.
    pub fn program(&self) -> (&Arc<dyn PCustomFallback>, PresentationId, u64) {
        (&self.program, self.target, self.support)
    }
}

/// `A^-1` of a unimodular integer matrix (`n x n`, row major), by cofactors.
fn unimodular_inverse(matrix: &[i64], n: usize) -> Option<Vec<i64>> {
    fn det(m: &[i64], n: usize) -> i128 {
        if n == 1 {
            return i128::from(m[0]);
        }
        let mut total = 0_i128;
        for column in 0..n {
            let minor: Vec<i64> = (1..n)
                .flat_map(|r| (0..n).filter(move |&c| c != column).map(move |c| (r, c)))
                .map(|(r, c)| m[r * n + c])
                .collect();
            let sign = if column % 2 == 0 { 1 } else { -1 };
            total += sign * i128::from(m[column]) * det(&minor, n - 1);
        }
        total
    }
    if matrix.len() != n * n || n == 0 {
        return None;
    }
    let d = det(matrix, n);
    if d != 1 && d != -1 {
        return None;
    }
    let mut inverse = vec![0_i64; n * n];
    for i in 0..n {
        for j in 0..n {
            // inverse[i][j] = d * (-1)^(i+j) * det(minor without row j, column i)
            let minor: Vec<i64> = (0..n)
                .filter(|&r| r != j)
                .flat_map(|r| (0..n).filter(move |&c| c != i).map(move |c| (r, c)))
                .map(|(r, c)| matrix[r * n + c])
                .collect();
            let cofactor = if n == 1 { 1 } else { det(&minor, n - 1) };
            let sign = if (i + j) % 2 == 0 { 1 } else { -1 };
            inverse[i * n + j] = i64::try_from(d * sign * cofactor).ok()?;
        }
    }
    Some(inverse)
}

/// The inverse of a census map: `k_in = A k_out + b q_out`, `q_in = s q_out`
/// gives `k_out = A^-1 k_in - s A^-1 b q_in`, `q_out = s q_in`.
fn inverse_map(map: &SignedAffineLoopMap) -> Result<SignedAffineLoopMap, PError> {
    let n = usize::from(map.loops_in);
    if map.loops_out != map.loops_in {
        return Err(PError::Contract(format!(
            "a {}->{} loop map has no inverse",
            map.loops_in, map.loops_out
        )));
    }
    let a = unimodular_inverse(&map.loop_linear, n).ok_or_else(|| {
        PError::Contract(format!(
            "the loop map {:?} is not unimodular",
            map.loop_linear
        ))
    })?;
    let s = i64::from(map.external_sign);
    let b: Vec<i64> = (0..n)
        .map(|i| {
            -s * (0..n)
                .map(|j| a[i * n + j] * map.loop_external[j])
                .sum::<i64>()
        })
        .collect();
    Ok(SignedAffineLoopMap {
        loops_in: map.loops_out,
        loops_out: map.loops_in,
        loop_linear: a.into(),
        loop_external: b.into(),
        external_sign: map.external_sign,
    })
}

const CUSTOM_DECISION: LaneDecision = LaneDecision {
    lane: OwnerLane::Custom,
    roles: LaneRoles::None,
    trivial: false,
};

/// The top presentation whose slots are those of `node`'s Custom (induced)
/// presentation, and the induced mask.
fn fallback_top(library: &PLibrary, node: &NodeInfo) -> Result<(PresentationId, u64), PError> {
    let tops: Vec<Arc<Presentation>> = (library.presentations().iter())
        .take_while(|p| matches!(p.kind, PresentationKind::Top { .. }))
        .cloned()
        .collect();
    let induced = super::present::present(
        node,
        &CUSTOM_DECISION,
        &tops,
        PresentationId(u32::MAX),
        library.coefficient_context(),
    )?;
    let PresentationKind::Induced { top, mask } = induced.kind else {
        return Err(PError::Contract(format!(
            "the Custom presentation of node {} is not induced",
            node.index
        )));
    };
    let held = library
        .presentations()
        .get(top.0 as usize)
        .ok_or_else(|| PError::Contract(format!("the fallback top {} is unknown", top.0)))?;
    if held.slots != induced.slots || held.loops != induced.loops {
        return Err(PError::Contract(format!(
            "the Custom presentation of node {} is not top {}'s slots",
            node.index, top.0
        )));
    }
    Ok((top, mask))
}

/// The Custom fallback of a Scheme owner that carries a payload (M5 no6).
fn build_fallback(
    library: &PLibrary,
    owner: &POwnerSpec,
    node: &NodeInfo,
    own: &Presentation,
) -> Result<Option<SchemeFallback>, PError> {
    let (payload, meta) = match (&owner.payload, &owner.custom) {
        (None, None) => return Ok(None),
        (Some(payload), Some(meta)) => (payload, meta),
        _ => {
            return Err(PError::MalformedLibrary(format!(
                "the Scheme owner {:016x} has a payload without meta or meta without payload",
                owner.class.0
            )));
        }
    };
    if !scheme_fallback(node)? {
        return Err(PError::MalformedLibrary(format!(
            "the Scheme owner {:016x} carries a Custom payload, its scheme has no fallback",
            owner.class.0
        )));
    }
    let (target, mask) = fallback_top(library, node)?;
    let presentation = library.presentation(target);
    let bytes = payload.bytes()?;
    let program =
        build_custom_fallback(presentation, &bytes, meta, library.rule_order(owner.class))?;
    let support = program.support();
    if support != mask {
        return Err(PError::MalformedLibrary(format!(
            "the fallback payload of {:016x} is on support {support:#x}, the node's Custom sector is {mask:#x}",
            owner.class.0
        )));
    }
    let map = match library.census_compact().fate(target, support) {
        Some(CensusFate::Owner { class, map, .. }) if class == owner.class => map,
        _ => {
            return Err(PError::MalformedLibrary(format!(
                "sector ({}, {support:#x}) is not routed onto the Scheme owner {:016x}",
                target.0, owner.class.0
            )));
        }
    };
    let own_support = own.lines().fold(0_u64, |m, (slot, _)| m | 1 << slot);
    let inverse = inverse_map(map)?;
    let verified = super::engine::verify_route(own, presentation, &inverse, own_support)?;
    let into = super::engine::transport_of(own, presentation, verified, own_support, support)?;
    // The residuals: exactly one, the node corner, equal to this owner's corner.
    let residuals = program.residual_keys();
    let corner = IntegralKey::try_new(super::basis::node_corner(own))
        .map_err(|error| PError::Contract(error.to_string()))?;
    let mapped = into.transport(&corner, ExpansionLimits::default())?;
    let one = own.family.coefficient_context().one();
    let exact = matches!(mapped.terms(), [endpoint]
        if residuals.len() == 1
            && endpoint.key() == &residuals[0]
            && endpoint.coefficient() == &one);
    if !exact {
        return Err(PError::MalformedLibrary(format!(
            "the fallback residuals {:?} of {:016x} are not this owner's corner {:?}",
            residuals
                .iter()
                .map(IntegralKey::powers)
                .collect::<Vec<_>>(),
            owner.class.0,
            corner.powers()
        )));
    }
    Ok(Some(SchemeFallback {
        program,
        target,
        support,
        into,
    }))
}

/// The Custom fallback program of a Scheme `owner` (M5 no6), for the descent
/// certificate: `None` for an owner without a payload.
pub fn scheme_fallback_program(
    library: &PLibrary,
    owner: &POwnerSpec,
) -> Result<Option<SchemeFallback>, PError> {
    let index = owner
        .node
        .ok_or_else(|| PError::Contract("a scheme owner without a node".to_owned()))?;
    let dag = library
        .topology()
        .ok_or_else(|| PError::Contract("a scheme owner without a topology".to_owned()))?;
    let node = dag
        .nodes
        .get(index.0 as usize)
        .ok_or_else(|| PError::Contract(format!("scheme node {}", index.0)))?;
    build_fallback(
        library,
        owner,
        node,
        library.presentation(owner.presentation),
    )
}

/// Distinct keys the fallback closed in this process (diagnostics,
/// `RUSTRED_P_SCHEME_FALLBACK_LOG=1`: one stderr line per distinct key).
fn log_fallback(scheme: &str, powers: &[i64], states: usize, routes: usize) {
    use std::collections::HashSet;
    use std::sync::Mutex;
    static ON: OnceLock<bool> = OnceLock::new();
    static SEEN: OnceLock<Mutex<HashSet<Vec<i64>>>> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("RUSTRED_P_SCHEME_FALLBACK_LOG").is_ok_and(|v| v == "1")) {
        return;
    }
    let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    if seen
        .lock()
        .is_ok_and(|mut seen| seen.insert(powers.to_vec()))
    {
        eprintln!("[scheme-fallback] {scheme} {powers:?} states={states} routes={routes}");
    }
}

thread_local! {
    /// The rule the last Scheme step of this thread applied (its position in
    /// the stored rule list, `u32::MAX` for the Custom fallback): the p path
    /// census reads and clears it right after the step (scheme-certs).
    static LAST_SCHEME_RULE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

fn record_scheme_rule_hit(position: u32) {
    LAST_SCHEME_RULE.with(|cell| cell.set(Some(position)));
}

/// The rule the last Scheme step of this thread applied, cleared. `None` after
/// any other step.
pub(crate) fn take_scheme_rule_hit() -> Option<u32> {
    LAST_SCHEME_RULE.with(std::cell::Cell::take)
}

impl SchemeStep {
    pub fn new(presentation: Arc<Presentation>, node: &NodeInfo) -> Result<Self, SchemeError> {
        Self::new_with(presentation, node, CertificateCheck::Verify)
    }

    /// [`Self::new`] with the certificates verified or trusted.
    pub fn new_with(
        presentation: Arc<Presentation>,
        node: &NodeInfo,
        check: CertificateCheck,
    ) -> Result<Self, SchemeError> {
        let template = SchemeTemplate::extract_with(&presentation, node, check)?;
        let lines = presentation.lines().count();
        let allow_unverified =
            std::env::var("RUSTRED_P_SCHEME_UNVERIFIED").is_ok_and(|value| value == "1");
        Ok(Self {
            presentation,
            template,
            lines,
            allow_unverified,
            fallback: None,
        })
    }

    /// The program of a Scheme owner; its certificates are verified or
    /// trusted by [`certificate_check`].
    pub fn from_owner(library: &PLibrary, owner: &POwnerSpec) -> Result<Self, PError> {
        Self::from_owner_with(library, owner, None)
    }

    /// [`Self::from_owner`]; `check` overrides [`certificate_check`]
    /// (scheme_check verifies always).
    pub fn from_owner_with(
        library: &PLibrary,
        owner: &POwnerSpec,
        check: Option<CertificateCheck>,
    ) -> Result<Self, PError> {
        let LaneRoles::Scheme(_) = owner.roles else {
            return Err(PError::Contract(format!(
                "a scheme step with roles {:?}",
                owner.roles
            )));
        };
        if owner.lane != OwnerLane::Scheme
            || !owner.edge_maps.is_empty()
            || owner.terminals.len() > 1
        {
            return Err(PError::Contract(format!(
                "a scheme step on lane {:?} with {} edge maps and {} terminals",
                owner.lane,
                owner.edge_maps.len(),
                owner.terminals.len()
            )));
        }
        let index = owner
            .node
            .ok_or_else(|| PError::Contract("a scheme owner without a node".to_owned()))?;
        let dag = library
            .topology()
            .ok_or_else(|| PError::Contract("a scheme owner without a topology".to_owned()))?;
        let node = dag
            .nodes
            .get(index.0 as usize)
            .ok_or_else(|| PError::Contract(format!("scheme node {}", index.0)))?;
        let presentation = Arc::clone(library.presentation(owner.presentation));
        let fallback = build_fallback(library, owner, node, &presentation)?;
        let check = check.unwrap_or_else(|| certificate_check(library, node));
        let mut step = Self::new_with(presentation, node, check)?;
        step.fallback = fallback;
        Ok(step)
    }

    /// The Custom fallback, if the owner carries one (M5 no6).
    pub fn fallback(&self) -> Option<&SchemeFallback> {
        self.fallback.as_ref()
    }

    /// Close `key` (no scheme rule takes it) with the Custom fallback.
    fn close(
        &self,
        fallback: &SchemeFallback,
        cx: Option<&PStepContext<'_>>,
        key: &PKeyView<'_>,
        limits: &ReductionLimits,
    ) -> Result<PStepOut, PError> {
        let base = self.presentation.family.coefficient_context();
        let exact = limits.exact_algebra;
        let class = cx.map_or(super::OwnerClassId(0), |cx| cx.owner.spec.class);
        let support_of = |powers: &[i64]| {
            (powers.iter().enumerate())
                .filter(|&(_, &p)| p > 0)
                .fold(0_u64, |m, (slot, _)| m | 1 << slot)
        };
        fn add<K: Ord>(
            base: &CoefficientContext,
            exact: ExactAlgebraLimits,
            map: &mut BTreeMap<K, Coefficient>,
            at: K,
            value: Coefficient,
        ) -> Result<(), PError> {
            match map.entry(at) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(value);
                }
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    let sum = base
                        .try_add(entry.get(), &value, exact)
                        .map_err(exact_error)?;
                    *entry.get_mut() = sum;
                }
            }
            Ok(())
        }
        let source = IntegralKey::try_new(key.powers.iter().copied())
            .map_err(|error| PError::Contract(error.to_string()))?;
        let expansion = ExpansionLimits {
            diagnostics_enabled: limits.diagnostics_enabled,
            exact_algebra: limits.exact_algebra,
            ..Default::default()
        };
        let mapped = fallback.into.transport(&source, expansion)?;
        let mut routes: BTreeMap<Vec<i64>, Coefficient> = BTreeMap::new();
        let mut frontier: BTreeMap<(POrderKey, Vec<i64>), Coefficient> = BTreeMap::new();
        for endpoint in mapped.terms() {
            let powers = endpoint.key().powers().to_vec();
            let value = endpoint.coefficient().clone();
            if support_of(&powers) == fallback.support {
                add(
                    base,
                    exact,
                    &mut frontier,
                    (fallback.program.order(&powers)?, powers),
                    value,
                )?;
            } else {
                add(base, exact, &mut routes, powers, value)?;
            }
        }
        let mut residual = base.zero();
        let mut conditions: Vec<Coefficient> = Vec::new();
        let mut states = 0_usize;
        while let Some(((order, powers), value)) = frontier.pop_last() {
            if value.is_zero() {
                continue;
            }
            states += 1;
            match fallback.program.apply(class, &powers, limits)? {
                PFallbackApplied::Residual => {
                    residual = base
                        .try_add(&residual, &value, exact)
                        .map_err(exact_error)?;
                }
                PFallbackApplied::Children {
                    children,
                    conditions: met,
                } => {
                    for condition in met {
                        if !conditions.contains(&condition) {
                            conditions.push(condition);
                        }
                    }
                    for (child, weight) in children {
                        let weight = base.try_mul(&value, &weight, exact).map_err(exact_error)?;
                        if support_of(&child) == fallback.support {
                            let below = fallback.program.order(&child)?;
                            if below >= order {
                                return Err(PError::Contract(format!(
                                    "the Custom fallback of scheme {} does not descend: {powers:?} -> {child:?}",
                                    self.template.name
                                )));
                            }
                            add(base, exact, &mut frontier, (below, child), weight)?;
                        } else {
                            add(base, exact, &mut routes, child, weight)?;
                        }
                    }
                }
            }
        }
        // A Custom step inside the closure records its rule hit on this thread;
        // the path census must not read it as the Scheme owner's.
        let _ = super::custom::take_rule_hit();
        log_fallback(&self.template.name, key.powers, states, routes.len());
        let mut out = PStepOut {
            conditions,
            ..PStepOut::default()
        };
        for (powers, coefficient) in routes {
            if coefficient.is_zero() {
                continue;
            }
            out.children.push(PChild {
                stage: PStage::Route,
                presentation: fallback.target,
                powers,
                tag: key.tag.clone(),
                coefficient,
            });
        }
        if !residual.is_zero() {
            let terminal = cx
                .and_then(|cx| cx.owner.spec.terminals.first().copied())
                .ok_or_else(|| {
                    PError::Contract("the scheme corner without a terminal".to_owned())
                })?;
            out.terminals.push((terminal, key.tag.clone(), residual));
        }
        Ok(out)
    }

    pub fn template(&self) -> &SchemeTemplate {
        &self.template
    }

    fn check_key(&self, key: &PKeyView<'_>) -> Result<(), PError> {
        if key.presentation != self.presentation.id
            || key.powers.len() != self.presentation.slots.len()
        {
            return Err(PError::Contract(format!(
                "key of presentation {} with {} powers on scheme step {}",
                key.presentation.0,
                key.powers.len(),
                self.presentation.id.0
            )));
        }
        for (slot, &power) in key.powers.iter().enumerate() {
            if slot >= self.lines {
                if power > 0 {
                    return Err(PError::Unsupported(format!(
                        "ISP slot {slot} at the positive power {power}"
                    )));
                }
            } else if power < 1 {
                return Err(PError::Contract(format!(
                    "line {slot} at power {power} in an Apply key of scheme step {}",
                    self.presentation.id.0
                )));
            }
        }
        Ok(())
    }

    /// The scheme's stored order key (its `order` rows).
    fn order(&self, powers: &[i64]) -> super::step::OrderEntries {
        self.template.order(powers)
    }

    /// FirstValid in the stored order: the first rule whose pattern holds
    /// and whose pivot (or Forcer denominators) does not vanish at `powers`;
    /// a permutation rule where its image is strictly lower in the order.
    fn choose(
        &self,
        powers: &[i64],
        ilimits: IndexedAlgebraLimits,
    ) -> Result<Option<&SchemeRule>, PError> {
        let mine = self.order(powers);
        for rule in &self.template.rules {
            if rule.pattern.iter().zip(powers).all(|(c, &n)| c.holds(n))
                && rule.distinct.iter().all(|&(a, b)| powers[a] != powers[b])
                && rule.equal.iter().all(|&(a, b)| powers[a] == powers[b])
            {
                if let Some(permutation) = &rule.permutation {
                    let image: Vec<i64> = permutation.source.iter().map(|&a| powers[a]).collect();
                    if self.order(&image) < mine {
                        return Ok(Some(rule));
                    }
                } else if self.regular(rule, powers, ilimits)? {
                    return Ok(Some(rule));
                }
            }
        }
        Ok(None)
    }

    /// Diagnostics (M5 no6 coverage census): the rule the dispatch takes at
    /// `powers` (an Apply key of this owner), with the image of a permutation
    /// rule; `None` where no rule applies (the fallback's keys).
    #[allow(clippy::type_complexity)] // (rule name, permutation image) of a diagnostic
    pub fn dispatch_rule(
        &self,
        powers: &[i64],
    ) -> Result<Option<(String, Option<Vec<i64>>)>, PError> {
        let ilimits = IndexedAlgebraLimits::default();
        Ok(self.choose(powers, ilimits)?.map(|rule| {
            let image = (rule.permutation.as_ref())
                .map(|permutation| permutation.source.iter().map(|&a| powers[a]).collect());
            (rule.name.clone(), image)
        }))
    }

    pub fn apply(
        &self,
        cx: Option<&PStepContext<'_>>,
        key: &PKeyView<'_>,
        limits: &ReductionLimits,
    ) -> Result<PStepOut, PError> {
        self.check_key(key)?;
        let ilimits = IndexedAlgebraLimits {
            exact_algebra: limits.exact_algebra,
            ..IndexedAlgebraLimits::default()
        };
        // FirstValid in the stored order: the first rule whose pattern holds
        // and whose pivot (or Forcer denominators) does not vanish at the key,
        // as RustRed's own FirstValid skips a rule with a vanishing denominator.
        // A permutation rule fires where its image is strictly lower in the
        // stored order (the tie-break rows decide between representatives).
        let mine = self.order(key.powers);
        let chosen = self.choose(key.powers, ilimits)?;
        let Some(rule) = chosen else {
            if let Some(fallback) = &self.fallback {
                let closed = self.close(fallback, cx, key, limits);
                record_scheme_rule_hit(u32::MAX);
                return closed;
            }
            return Err(PError::Unsupported(format!(
                "no scheme rule for {:?}",
                key.powers
            )));
        };
        if let Some(position) = (self.template.rules.iter()).position(|r| std::ptr::eq(r, rule)) {
            record_scheme_rule_hit(u32::try_from(position).unwrap_or(u32::MAX - 1));
        }
        if let Some(permutation) = &rule.permutation {
            let powers: Vec<i64> = permutation.source.iter().map(|&a| key.powers[a]).collect();
            let base = self.presentation.family.coefficient_context();
            let odd = (permutation.flips.iter())
                .filter(|&&b| powers[b].rem_euclid(2) == 1)
                .count()
                % 2
                == 1;
            let coefficient = if odd { base.integer(-1) } else { base.one() };
            return Ok(PStepOut {
                children: vec![PChild {
                    stage: PStage::Apply,
                    presentation: self.presentation.id,
                    powers,
                    tag: key.tag.clone(),
                    coefficient,
                }],
                ..PStepOut::default()
            });
        }
        if rule.master {
            let terminal = cx
                .and_then(|cx| cx.owner.spec.terminals.first().copied())
                .ok_or_else(|| {
                    PError::Contract("the scheme corner without a terminal".to_owned())
                })?;
            let one = self.presentation.family.coefficient_context().one();
            return Ok(PStepOut {
                terminals: vec![(terminal, key.tag.clone(), one)],
                ..PStepOut::default()
            });
        }
        if !rule.verified && !self.allow_unverified {
            return Err(PError::Unsupported(format!(
                "scheme rule {} has no verified certificate",
                rule.name
            )));
        }
        let context = &self.template.context;
        let base = self.presentation.family.coefficient_context();
        if rule.terms.is_empty() {
            return self.apply_raw(rule, key, limits, ilimits);
        }
        let (pivot, _) = context
            .specialize(&rule.terms[0].1, key.powers, ilimits)
            .map_err(indexed)?;
        if pivot.is_zero() {
            return Err(PError::Contract(format!(
                "scheme rule {} has a zero pivot at {:?}",
                rule.name, key.powers
            )));
        }
        let mut children = Vec::with_capacity(rule.terms.len());
        for (shift, value) in &rule.terms[1..] {
            let (value, _) = context
                .specialize(value, key.powers, ilimits)
                .map_err(indexed)?;
            if value.is_zero() {
                continue;
            }
            let weight = base
                .try_div(&value, &pivot, limits.exact_algebra)
                .and_then(|w| base.try_neg(&w, limits.exact_algebra))
                .map_err(exact)?;
            let powers: Vec<i64> = key.powers.iter().zip(shift).map(|(n, s)| n + s).collect();
            if powers[self.lines..].iter().any(|&p| p > 0) {
                return Err(PError::Contract(format!(
                    "scheme rule {} emits a positive ISP power {powers:?}",
                    rule.name
                )));
            }
            let stage = if powers[..self.lines].iter().any(|&p| p <= 0) {
                PStage::Route
            } else {
                if self.order(&powers) >= mine {
                    return Err(PError::Contract(format!(
                        "scheme rule {} does not descend: {:?} -> {powers:?}",
                        rule.name, key.powers
                    )));
                }
                PStage::Apply
            };
            children.push(PChild {
                stage,
                presentation: self.presentation.id,
                powers,
                tag: key.tag.clone(),
                coefficient: weight,
            });
        }
        Ok(PStepOut {
            children,
            ..PStepOut::default()
        })
    }
}

impl SchemeStep {
    /// The rule's pivot (relation) or every Forcer denominator (raw) is nonzero
    /// at `powers`; a master is always regular.
    fn regular(
        &self,
        rule: &SchemeRule,
        powers: &[i64],
        ilimits: IndexedAlgebraLimits,
    ) -> Result<bool, PError> {
        if rule.master {
            return Ok(true);
        }
        let context = &self.template.context;
        if let Some((_, pivot)) = rule.terms.first() {
            return Ok(!context
                .specialize(pivot, powers, ilimits)
                .map_err(indexed)?
                .0
                .is_zero());
        }
        for (_, _, dens) in &rule.raw {
            for (den, _) in dens {
                if context
                    .specialize(den, powers, ilimits)
                    .map_err(indexed)?
                    .0
                    .is_zero()
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// A rule without a relation: `c_j = num / Prod den^e` at the key.
    fn apply_raw(
        &self,
        rule: &SchemeRule,
        key: &PKeyView<'_>,
        limits: &ReductionLimits,
        ilimits: IndexedAlgebraLimits,
    ) -> Result<PStepOut, PError> {
        let context = &self.template.context;
        let base = self.presentation.family.coefficient_context();
        let mine = self.order(key.powers);
        let mut children = Vec::with_capacity(rule.raw.len());
        for (shift, num, dens) in &rule.raw {
            let (mut weight, _) = context
                .specialize(num, key.powers, ilimits)
                .map_err(indexed)?;
            if weight.is_zero() {
                continue;
            }
            for (den, power) in dens {
                let (value, _) = context
                    .specialize(den, key.powers, ilimits)
                    .map_err(indexed)?;
                if value.is_zero() {
                    return Err(PError::Contract(format!(
                        "scheme rule {} divides by zero at {:?}",
                        rule.name, key.powers
                    )));
                }
                for _ in 0..*power {
                    weight = base
                        .try_div(&weight, &value, limits.exact_algebra)
                        .map_err(exact)?;
                }
            }
            let powers: Vec<i64> = key.powers.iter().zip(shift).map(|(n, s)| n + s).collect();
            if powers[self.lines..].iter().any(|&p| p > 0) {
                return Err(PError::Contract(format!(
                    "scheme rule {} emits a positive ISP power {powers:?}",
                    rule.name
                )));
            }
            let stage = if powers[..self.lines].iter().any(|&p| p <= 0) {
                PStage::Route
            } else {
                if self.order(&powers) >= mine {
                    return Err(PError::Contract(format!(
                        "scheme rule {} does not descend: {:?} -> {powers:?}",
                        rule.name, key.powers
                    )));
                }
                PStage::Apply
            };
            children.push(PChild {
                stage,
                presentation: self.presentation.id,
                powers,
                tag: key.tag.clone(),
                coefficient: weight,
            });
        }
        Ok(PStepOut {
            children,
            ..PStepOut::default()
        })
    }
}

impl PLaneStep for SchemeStep {
    fn lane(&self) -> OwnerLane {
        OwnerLane::Scheme
    }

    fn step(&self, cx: &PStepContext<'_>, key: &PKeyView<'_>) -> Result<PStepOut, PError> {
        self.apply(Some(cx), key, cx.limits)
    }

    fn order_key(&self, _cx: &PStepContext<'_>, powers: &[i64]) -> Result<POrderKey, PError> {
        if powers.len() != self.presentation.slots.len() {
            return Err(PError::Contract("scheme order key arity".to_owned()));
        }
        Ok(POrderKey::Lexicographic(self.order(powers)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `poly` with `n_slot = v` is identically zero (Forcer coordinates).
    fn vanishes(poly: &Poly, slot: usize, v: i64) -> bool {
        let mut sum: BTreeMap<Vec<u32>, (i128, i128)> = BTreeMap::new();
        for (exponents, num, den) in &poly.0 {
            let mut e = exponents.clone();
            let power = std::mem::take(&mut e[slot + 1]);
            let factor = i128::from(v).pow(power);
            let (n0, d0) = sum.get(&e).copied().unwrap_or((0, 1));
            let (n1, d1) = (i128::from(*num) * factor, i128::from(*den));
            sum.insert(e, (n0 * d1 + n1 * d0, d0 * d1));
        }
        sum.values().all(|(n, _)| *n == 0)
    }

    fn rows(scheme: &Scheme) -> Vec<Row> {
        (scheme.order.iter())
            .map(|row| match row {
                OrderRow::Rank => Row::Rank,
                OrderRow::LineSum => Row::LineSum,
                OrderRow::Linear { weights, when } => Row::Linear(weights.clone(), *when),
            })
            .collect()
    }

    fn witness(scheme: &Scheme, order: &[Row]) -> Result<usize, String> {
        let rules: Vec<WitnessRule<'_>> = (scheme.rules.iter())
            .filter(|rule| !rule.master)
            .map(|rule| WitnessRule {
                name: &rule.name,
                pattern: &rule.pattern,
                shifts: if rule.relation.is_empty() {
                    rule.raw.iter().map(|(s, _, _)| s.as_slice()).collect()
                } else {
                    (rule.relation.iter())
                        .filter(|(s, _)| s.iter().any(|&x| x != 0))
                        .map(|(s, _)| s.as_slice())
                        .collect()
                },
            })
            .collect();
        let live: Vec<&ParsedRule> = scheme.rules.iter().filter(|rule| !rule.master).collect();
        static_descent(
            &scheme.name,
            scheme.lines.len(),
            order,
            &rules,
            |r, t, slot, v| {
                let rule = live[r];
                Ok(if rule.relation.is_empty() {
                    vanishes(&rule.raw[t].1, slot, v)
                } else {
                    let nonzero: Vec<&Poly> = (rule.relation.iter())
                        .filter(|(s, _)| s.iter().any(|&x| x != 0))
                        .map(|(_, p)| p)
                        .collect();
                    vanishes(nonzero[t], slot, v)
                })
            },
        )
    }

    /// b7-schemeload: the trust rule's identity test.
    #[test]
    fn only_a_revisioned_identity_of_this_template_version_trusts_certificates() {
        let v = crate::propagator::P_SCHEME_TEMPLATE_VERSION;
        let base = |version: u32| {
            format!(
                "p-library:scope=1-4:P_PRESENTATION_VERSION=4,P_SCHEME_TEMPLATE_VERSION={version},P_CUSTOM_OWNER_VERSION=2,P_ORDERING_VERSION=1:generation"
            )
        };
        let revised = |version: u32| format!("{},P_PACKAGE_REVISION=b6-guard-v2", base(version));
        assert!(package_trusts_scheme_certificates(&revised(v)));
        // No revision, an empty one, an older or a newer template version.
        assert!(!package_trusts_scheme_certificates(&base(v)));
        assert!(!package_trusts_scheme_certificates(&format!(
            "{},P_PACKAGE_REVISION=",
            base(v)
        )));
        assert!(!package_trusts_scheme_certificates(&revised(v - 1)));
        assert!(!package_trusts_scheme_certificates(&revised(v + 1)));
        // A prefix of the version is not the version.
        assert!(!package_trusts_scheme_certificates(&revised(v * 10 + v)));
        assert!(!package_trusts_scheme_certificates(""));
    }

    #[test]
    fn every_embedded_scheme_parses_with_a_valid_stored_order() {
        for (name, json) in EMBEDDED_SCHEMES {
            let scheme = parse_scheme(json).unwrap();
            assert_eq!(scheme.name, *name);
            assert!(!scheme.rules.is_empty() && !scheme.order.is_empty());
            let checked = witness(&scheme, &rows(&scheme)).unwrap();
            assert!(checked > 0, "{name}: no same-owner shift checked");
        }
    }

    #[test]
    fn a_reordered_order_key_fails_the_descent_witness() {
        let scheme = parse_scheme(EMBEDDED_SCHEMES[0].1).unwrap();
        let mut order = rows(&scheme);
        let first = order.remove(0);
        order.push(first);
        assert!(
            witness(&scheme, &order).is_err(),
            "the rank row moved last must break descent"
        );
        let mut order = rows(&scheme);
        order.truncate(1);
        assert!(
            witness(&scheme, &order).is_err(),
            "the rank row alone cannot order the scheme"
        );
    }

    #[test]
    fn pattern_conditions_parse() {
        let parse = |text: &str| Cond::parse(&serde_json::Value::String(text.to_owned())).unwrap();
        assert_eq!(
            parse("lt-1"),
            Cond {
                lo: i64::MIN,
                hi: -2
            }
        );
        assert_eq!(
            parse("ne:12"),
            Cond {
                lo: i64::MIN,
                hi: i64::MAX
            }
        );
        assert_eq!(
            parse("gt1"),
            Cond {
                lo: 2,
                hi: i64::MAX
            }
        );
        assert_eq!(
            parse("ge:3"),
            Cond {
                lo: 3,
                hi: i64::MAX
            }
        );
        assert!(Cond::parse(&serde_json::Value::String("ge7".to_owned())).is_err());
        assert_eq!(
            Cond::parse(&serde_json::json!(0)).unwrap(),
            Cond { lo: 0, hi: 0 }
        );
    }

    /// Schemes with permutation rules, shipped as files (not embedded, not
    /// default): Forcer's no2 (SchemeZ relabelling rules) and no6 (Prepare
    /// automorphisms).
    const PERMUTATION_SCHEMES: &[(&str, &str)] = &[
        ("no2", include_str!("schemes/no2.json")),
        ("no6", include_str!("schemes/no6.json")),
    ];

    #[test]
    fn integer_determinants() {
        assert_eq!(integer_det(&[vec![1, 2], vec![3, 4]]), -2);
        assert_eq!(
            integer_det(&[vec![0, 1, 0], vec![1, 0, 0], vec![0, 0, 1]]),
            -1
        );
        assert_eq!(
            integer_det(&[vec![2, 0, 1], vec![1, 1, 0], vec![0, 3, 1]]),
            5
        );
        assert_eq!(integer_det(&[vec![1, 2], vec![2, 4]]), 0);
    }

    #[test]
    fn permutation_rules_carry_exact_momentum_maps() {
        for (name, json) in PERMUTATION_SCHEMES {
            let scheme = parse_scheme(json).unwrap();
            assert_eq!(scheme.name, *name);
            assert!(!scheme.tiebreak.is_empty());
            let mut seen = 0;
            for rule in &scheme.rules {
                let Some((source, map)) = &rule.permutation else {
                    continue;
                };
                seen += 1;
                symmetry_flips(&scheme, rule, source, map)
                    .unwrap_or_else(|e| panic!("{name} {}: {e}", rule.name));
                // A wrong map (two loop momenta exchanged) or a wrong source fails.
                let mut wrong = map.clone();
                wrong.swap(0, 1);
                assert!(
                    symmetry_flips(&scheme, rule, source, &wrong).is_err(),
                    "{name} {}",
                    rule.name
                );
                let mut other = source.clone();
                other.swap(0, 1);
                assert!(
                    symmetry_flips(&scheme, rule, &other, map).is_err(),
                    "{name} {}",
                    rule.name
                );
            }
            assert!(seen > 0, "{name}: no permutation rule");
            // The ordinary rules still descend in the stored order.
            assert!(witness(&scheme, &rows(&scheme)).unwrap() > 0);
        }
    }

    #[test]
    fn no2_relabellings_move_to_a_lower_representative() {
        // Forcer coordinates; the order rows of the file, then rank, line sum
        // and the tie-break |n_a| rows (as SchemeTemplate::extract appends them).
        let scheme = parse_scheme(PERMUTATION_SCHEMES[0].1).unwrap();
        let lines = scheme.lines.len();
        let mut order = rows(&scheme);
        order.push(Row::Rank);
        order.push(Row::LineSum);
        order.extend(scheme.tiebreak.iter().map(|&a| Row::Abs(a)));
        let key = |powers: &[i64]| -> Vec<i64> {
            let rank: i64 = powers.iter().filter(|&&p| p < 0).map(|&p| -p).sum();
            (order.iter())
                .map(|row| match row {
                    Row::Rank => rank,
                    Row::LineSum => powers[..lines].iter().sum(),
                    Row::Linear(w, _) => w.iter().zip(powers).map(|(w, p)| w * p).sum(),
                    Row::Abs(slot) => powers[*slot].abs(),
                })
                .collect()
        };
        // Stage 1214: n12 = 0, n14 < 0 -> n14 = 0; stage 1458: n4 = n8 = 1 -> n1 = n5 = 1.
        let cases: [(&str, [i64; 14]); 3] = [
            ("S1214-80", [2, 1, 3, 1, 1, 2, 1, 1, 1, 2, 1, 0, -1, -2]),
            ("S1458-94", [3, 1, 1, 1, 2, 1, 2, 1, 1, 1, 2, 0, 0, 0]),
            ("S1458-95", [1, 2, 1, 1, 3, 1, 1, 1, 2, 1, 1, 0, 0, 0]),
        ];
        for (name, powers) in cases {
            let rule = scheme.rules.iter().find(|rule| rule.name == name).unwrap();
            assert!(
                rule.pattern.iter().zip(powers).all(|(c, n)| c.holds(n)),
                "{name} pattern"
            );
            let (source, _) = rule.permutation.as_ref().unwrap();
            let image: Vec<i64> = source.iter().map(|&a| powers[a]).collect();
            assert!(
                key(&image) < key(&powers),
                "{name}: {image:?} is not below {powers:?}"
            );
            assert!(
                !rule.pattern.iter().zip(&image).all(|(c, &n)| c.holds(n)),
                "{name} fires again on its image"
            );
        }
    }

    #[test]
    fn the_dispatch_order_is_the_stored_order() {
        // FirstValid in the stored order: the first rule of no1 whose pattern
        // holds is the one the step applies; the file order is never re-sorted.
        let scheme = parse_scheme(EMBEDDED_SCHEMES[0].1).unwrap();
        let names: Vec<&str> = scheme.rules.iter().map(|rule| rule.name.as_str()).collect();
        let json: serde_json::Value = serde_json::from_str(EMBEDDED_SCHEMES[0].1).unwrap();
        let stored: Vec<&str> = (json["rules"].as_array().unwrap().iter())
            .map(|rule| rule["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, stored);
        assert_eq!(json["dispatch"], "first_valid");
    }
}
