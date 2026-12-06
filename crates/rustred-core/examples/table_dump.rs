//! Knock-out (rules study) table probe; built from rustred p_integral (rr-ko-tooling).
//!
//!   table_dump FAMILY MASK ORDER OUT.jsonl [--cert OUT.cert.jsonl] [--depth K] [--zero all|downset]
//!              [--workers W] [--charts M1,M2,..] [--cert-max-rows K] [--defer-unsupported]
//!              [--case-gsplit]
//!
//! Solves every chart of the sector MASK of FAMILY (one chart without two-sided axes, 2^j with j axes)
//! and writes the complete machine table as JSONL. rules_study/s5-tables/FORMAT.md is the format.
//! MASK = 0/1 string, or `top` = the prop(..,1) lines of the family file.
//! ORDER = auto | legacy | two_sided | eps_first | eps_third | plain_two_sided | one_sided
//!   auto = legacy without eps axes, two_sided with them.
//!
//! `--defer-unsupported` (opt-in S4, off by default; without it the output is unchanged): an
//! exceptional branch that the case intersection cannot resolve no longer fails the chart. It is
//! written as a `deferred_region` record (after the chart's rules and residuals) and counted in
//! `chart_end`/`end` (`deferred_regions`); the header schema is then `table_dump.v1-defer` and
//! carries `"defer_unsupported":true`. Contract: an integer point of the chart (its guards) at which
//! every polynomial of a region's `predicates` vanishes is NOT reduced by any rule of the chart;
//! it must come from a separate exact table, else fail closed. Certificates are unchanged.
//!
//! `--case-gsplit` (opt-in, requires `--defer-unsupported`; off by default): the exceptional-case
//! admission of every found rule uses the exact factor-first + saturation + G-split refinement of
//! the case intersection (`CaseRefinement::all()`). The header schema is then
//! `table_dump.v1-defer-gsplit` with `"case_gsplit":true`, and every `deferred_region` record also
//! carries `exclusions` (the region holds only points where EVERY exclusion is nonzero; points of
//! the predicates where an exclusion vanishes belong to ordinary cases/rules or to other regions)
//! and `dependents` (informational: `n_axis = numerator/denominator` on the region, triangular).
//!
//! `--exact-backend sparse|factorized|targetonly|targetonlyfactorized` (default sparse): the
//! symbolic exact backend of the lift (p5l-repair td_r9). With `--case-gsplit` every search event
//! but ExactProgress is logged on stderr (`[gsplit-progress]`).
//! `--exact-backend sampled:<min_rows>[:<threads>]` (feature `reconstruction`): the engine's
//! modular-sampled lift (solver/discovery/sampled.rs, p5l-lift-sampled) for traces of at least
//! `min_rows` source rows (default 0 = every trace; threads default 2, seed fixed): the normalized
//! target row is reconstructed from modular replays of the fixed trace and accepted only after the
//! fresh verification prime with its mutation control (`SAMPLED verify ... mutation_caught=` on
//! stderr). Shorter traces, and rows whose dense box exceeds the sampler's limit (recon::MAX_BOX,
//! `SAMPLED fallback` on stderr), are lifted by targetonlyfactorized (NOT the default sparse: the
//! same row, but the witness representation and so the table bytes may differ from a default run).
//! The value is checked before any output is written (`sampled`, `sampled:<min_rows>` or
//! `sampled:<min_rows>:<threads>`, threads >= 1; anything else exits 2), and a table made with a
//! non-default backend carries `"exact_backend":"<value>"` in its header (absent = sparse).
//!
//! Case-level re-entry of the engine queue (rr-5l-api, all require `--case-gsplit` and are off by
//! default; the solve is then `SectorSolver::solve_case_queue_deferring`, which with no option is
//! exactly the `--case-gsplit` solve):
//! - `--guard-route native|content|native-then-content:SECS`: how GuardExtraction computes each
//!   rule's exceptions (`solver::GuardRoute`): the native factorization, the exact content route,
//!   or the native one tried in a forked child for SECS seconds, then the content route. Every
//!   routed extraction is a line of OUT.guard.jsonl.
//! - `--initial-cases FILE` (one chart only): the queue starts from these cases instead of the
//!   chart's initial case. FILE is JSONL; a line with `fixed` (null = free) and `equations`
//!   (integer-linear polynomials in n0..) is one case (rule records qualify); a `spill` record
//!   (below) contributes its `pending` cases and its `numerical` points.
//! - `--cover-table PATH[:UPTO]` (repeatable): the `rule` records of the solved chart (by chart
//!   label) with index < UPTO (default all) prune queued cases as earlier rules in FirstValid
//!   order (`solver::CoverRule`). The table of this run must be assembled AFTER those rules.
//! - `--spill-after SECS`: every found rule is also streamed to OUT.stream.jsonl as a `rule`
//!   record (index = order found), and when one case has run SECS seconds a `spill` record
//!   {chart, case_seconds, rules_done, pending (the current case first), numerical} is written
//!   to OUT.spill.json (the run continues).
//! - `--numeric-endpoints shared|per-case` (default shared): `per-case` solves every fully fixed
//!   endpoint through the ordinary case search (`solver::NumericEndpoints::PerCase`), so it uses
//!   `--exact-backend` and `--source-order`; the shared numerical search uses neither.
//! - `--source-order input|reverse` (default input): the visit order of the preconditioned basis
//!   at every seed, for every case (`SectorSolver::with_source_visit_order`). Re-entry: `--initial-cases OUT.spill.json
//!   --cover-table OUT.stream.jsonl:<rules_done>` plus the cover tables of this run.
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::Arc;
use std::time::Instant;

use rustred::algebra::CoefficientPolynomial;
use rustred::family::IntegralFamily;
use rustred::input::{Compiler, Limits, LoweringLimits};
use rustred::order::{CompiledOrder, DegreeRow, OrderDescriptor};
use rustred::sector::{Mask, zero};
use rustred::solver::{
    Case, CaseQueue, CaseQueueEvent, CaseRefinement, CoordinateCase, CoverRule,
    DeferredSectorSolution, ExceptionalConditions, GuardRoute, Integral, NumericEndpoints,
    SectorConfig, SectorEvent, SectorExecutionError, SectorExecutor, SectorRule,
    SectorSolveOptions, SectorSolver, SourceSystem, SourceVisitOrder, deferred_exit_scan,
};
use symbolica::prelude::Integer;

/// Bump on any change of the record layout (FORMAT.md).
const SCHEMA: &str = "table_dump.v1";
/// Table schema with `--defer-unsupported` (v1 plus `deferred_region` records and the
/// `deferred_regions` counters). A v1-only reader refuses it instead of treating the deferred
/// points as covered. The certificate file keeps [`SCHEMA`]: its layout is unchanged.
const SCHEMA_DEFER: &str = "table_dump.v1-defer";
/// Table schema with `--defer-unsupported --case-gsplit`: v1-defer plus `exclusions` and
/// `dependents` in every `deferred_region`. A v1-defer reader refuses it (it would ignore the
/// exclusions).
const SCHEMA_DEFER_GSPLIT: &str = "table_dump.v1-defer-gsplit";
/// R* box authority carried by every `deferred_region` record. Informative only: table_dump applies
/// no box, no rank cap and no D cut (coefficients stay symbolic in n and d).
const BOX_AUTHORITY: &str = r#"{"ruling":"DECISIONS.md 2026-11-06 ~06:15Z (user ruling; R* scope of P_INTEGRAL_5L_plan section 5)","definition":"rules_study/s5-tables/direct-route/DIRECT_ROUTE_BOX.md","A":"sum of positive indices","R":"sum of absolute negative indices (ISP slots)","box_by_loops":{"1":[10,7],"2":[12,7],"3":[14,7],"4":[16,7],"5":[18,7]},"gauge":"Feynman (K=0)","d_cut":"none","applied_by_table_dump":false}"#;
/// The source line of the build. Was "94ec3300" for the rules-s5-tables study
/// builds (B3, B5: rustred 94ec3300 plus the example and solver/table_export.rs).
const SOURCE_BASE: &str = "p_integral";

fn q(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => write!(out, "\\u{:04x}", c as u32).unwrap(),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn strings<T: std::fmt::Display>(items: impl IntoIterator<Item = T>) -> String {
    let parts: Vec<String> = items.into_iter().map(|x| q(&x.to_string())).collect();
    format!("[{}]", parts.join(","))
}

fn mask_string(bits: &[bool]) -> String {
    bits.iter().map(|&b| if b { '1' } else { '0' }).collect()
}

fn degree_row(row: &DegreeRow) -> String {
    format!(
        "{{\"active\":{:?},\"inactive\":{:?}}}",
        row.active, row.inactive
    )
}

fn descriptor_json(d: &OrderDescriptor) -> String {
    let rows = |r: &[DegreeRow]| r.iter().map(degree_row).collect::<Vec<_>>().join(",");
    format!(
        "{{\"pre_support_degree_rows\":[{}],\"support_weights\":{:?},\"support_priority\":{:?},\"degree_rows\":[{}],\"coordinate_priority\":{:?},\"coordinate_groups\":{},\"active_direction\":{},\"inactive_direction\":{},\"two_sided\":{:?}}}",
        rows(&d.pre_support_degree_rows),
        d.support_weights,
        d.support_priority,
        rows(&d.degree_rows),
        d.coordinate_priority,
        q(&format!("{:?}", d.coordinate_groups)),
        q(&format!("{:?}", d.active_direction)),
        q(&format!("{:?}", d.inactive_direction)),
        d.two_sided
    )
}

fn vmhwm_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM"))
                .and_then(|l| l.split_whitespace().nth(1).map(|v| v.parse().unwrap_or(0)))
        })
        .unwrap_or(0)
}

struct Cli {
    family_path: String,
    family_text: String,
    mask: Vec<bool>,
    order: String,
    out: String,
    cert: Option<String>,
    depth: u32,
    zero_scope: String,
    workers: usize,
    charts: Option<Vec<Vec<bool>>>,
    cert_max_rows: usize,
    defer_unsupported: bool,
    case_gsplit: bool,
    exact_backend: String,
    guard_route: GuardRoute,
    initial_cases: Option<String>,
    cover_tables: Vec<(String, usize)>,
    spill_after: Option<u64>,
    numeric_endpoints: NumericEndpoints,
    source_order: String,
}

impl Cli {
    fn queue_options(&self) -> bool {
        self.guard_route != GuardRoute::Native
            || self.initial_cases.is_some()
            || !self.cover_tables.is_empty()
            || self.spill_after.is_some()
            || self.numeric_endpoints != NumericEndpoints::Shared
            || self.source_order != "input"
    }
}

/// The symbolic exact backend named by `--exact-backend` (see the module docs), or why the value is refused.
fn exact_backend_of(value: &str) -> Result<rustred::solver::SymbolicExactBackend, String> {
    match value {
        "sparse" => Ok(rustred::solver::SymbolicExactBackend::Sparse),
        "factorized" => Ok(rustred::solver::SymbolicExactBackend::SparseFactorized),
        "targetonly" => Ok(rustred::solver::SymbolicExactBackend::SparseTargetOnly),
        "targetonlyfactorized" => {
            Ok(rustred::solver::SymbolicExactBackend::SparseTargetOnlyFactorized)
        }
        // The engine's modular-sampled lift behind `sampled[:<min_rows>[:<threads>]]` (see the module docs).
        #[cfg(feature = "reconstruction")]
        s if s == "sampled" || s.starts_with("sampled:") => {
            let fields: Vec<&str> = s.split(':').skip(1).collect();
            if fields.len() > 2 {
                return Err(format!(
                    "--exact-backend {s}: at most sampled:<min_rows>:<threads>"
                ));
            }
            let number = |i: usize, default: usize| -> Result<usize, String> {
                fields.get(i).map_or(Ok(default), |x| {
                    x.parse()
                        .map_err(|_| format!("--exact-backend {s}: {x:?} is not a number"))
                })
            };
            let min_rows = number(0, 0)?;
            let threads = number(1, 2)?;
            if threads == 0 {
                return Err(format!("--exact-backend {s}: threads must be at least 1"));
            }
            Ok(rustred::solver::SymbolicExactBackend::Sampled {
                threads,
                seed: 20261205,
                min_rows,
            })
        }
        other => Err(format!("unknown exact backend {other:?}")),
    }
}

/// The header's `exact_backend` field: absent for the default `sparse` (tables of the default backend keep their
/// bytes), the value as given otherwise.
fn backend_header_field(exact_backend: &str) -> String {
    if exact_backend == "sparse" {
        String::new()
    } else {
        format!(",\"exact_backend\":{}", q(exact_backend))
    }
}

fn cli() -> (Cli, IntegralFamily) {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        eprintln!(
            "usage: table_dump FAMILY MASK ORDER OUT.jsonl [--cert F] [--depth K] [--zero all|downset] [--workers W] [--charts M1,M2] [--cert-max-rows K] [--defer-unsupported] [--case-gsplit]"
        );
        std::process::exit(2);
    }
    let family_text = std::fs::read_to_string(&args[1]).expect("read family");
    let family = Compiler::new(Limits::default())
        .expect("compiler")
        .compile_compact(&family_text, None)
        .expect("compile compact family")
        .into_lowered(LoweringLimits::default())
        .expect("lower family")
        .into_family();
    let n = family.denominator_count();
    let mask: Vec<bool> = if args[2] == "top" {
        let lines: Vec<bool> = family_text
            .lines()
            .filter(|l| l.trim_start().starts_with("prop("))
            .map(|l| l.trim_end().trim_end_matches(',').ends_with(",1)"))
            .collect();
        assert_eq!(lines.len(), n, "prop lines of the family file");
        lines
    } else {
        args[2].chars().map(|c| c == '1').collect()
    };
    assert_eq!(mask.len(), n, "mask length");
    let mut c = Cli {
        family_path: args[1].clone(),
        family_text,
        mask,
        order: args[3].clone(),
        out: args[4].clone(),
        cert: None,
        depth: 2,
        zero_scope: if n <= 16 {
            "all".into()
        } else {
            "downset".into()
        },
        workers: 1,
        charts: None,
        cert_max_rows: usize::MAX,
        defer_unsupported: false,
        case_gsplit: false,
        exact_backend: "sparse".to_string(),
        guard_route: GuardRoute::Native,
        initial_cases: None,
        cover_tables: Vec::new(),
        spill_after: None,
        numeric_endpoints: NumericEndpoints::Shared,
        source_order: "input".to_string(),
    };
    let mut i = 5;
    while i < args.len() {
        if args[i] == "--defer-unsupported" {
            c.defer_unsupported = true;
            i += 1;
            continue;
        }
        if args[i] == "--exact-backend" {
            // [p5l-repair td_r9] R1: the symbolic exact backend of the lift (default sparse = B8 unchanged)
            c.exact_backend = args[i + 1].clone();
            // checked here, before any output file is written
            if let Err(why) = exact_backend_of(&c.exact_backend) {
                eprintln!("table_dump: {why}");
                std::process::exit(2);
            }
            i += 2;
            continue;
        }
        if args[i] == "--case-gsplit" {
            c.case_gsplit = true;
            i += 1;
            continue;
        }
        let value = args.get(i + 1).expect("flag value").clone();
        match args[i].as_str() {
            "--cert" => c.cert = Some(value),
            "--depth" => c.depth = value.parse().unwrap(),
            "--zero" => c.zero_scope = value,
            "--workers" => c.workers = value.parse().unwrap(),
            "--charts" => {
                c.charts = Some(
                    value
                        .split(',')
                        .map(|m| m.chars().map(|x| x == '1').collect())
                        .collect(),
                )
            }
            "--cert-max-rows" => c.cert_max_rows = value.parse().unwrap(),
            "--guard-route" => {
                c.guard_route = match value.split_once(':') {
                    _ if value == "native" => GuardRoute::Native,
                    _ if value == "content" => GuardRoute::Content,
                    Some(("native-then-content", secs)) => GuardRoute::NativeThenContent {
                        native_timeout: std::time::Duration::from_secs_f64(
                            secs.parse()
                                .expect("--guard-route native-then-content:SECS"),
                        ),
                    },
                    _ => panic!("--guard-route native|content|native-then-content:SECS"),
                }
            }
            "--initial-cases" => c.initial_cases = Some(value),
            "--cover-table" => {
                let (path, upto) = match value.rsplit_once(':') {
                    Some((path, upto)) if upto.chars().all(|x| x.is_ascii_digit()) => {
                        (path.to_string(), upto.parse().unwrap())
                    }
                    _ => (value.clone(), usize::MAX),
                };
                c.cover_tables.push((path, upto));
            }
            "--spill-after" => c.spill_after = Some(value.parse().unwrap()),
            "--numeric-endpoints" => {
                c.numeric_endpoints = match value.as_str() {
                    "shared" => NumericEndpoints::Shared,
                    "per-case" => NumericEndpoints::PerCase,
                    other => panic!("--numeric-endpoints shared|per-case, not {other}"),
                }
            }
            "--source-order" => {
                assert!(
                    value == "input" || value == "reverse",
                    "--source-order input|reverse"
                );
                c.source_order = value;
            }
            other => panic!("unknown flag {other}"),
        }
        i += 2;
    }
    assert!(
        !c.case_gsplit || c.defer_unsupported,
        "--case-gsplit requires --defer-unsupported"
    );
    assert!(
        !c.queue_options() || c.case_gsplit,
        "--guard-route/--initial-cases/--cover-table/--spill-after/--numeric-endpoints/--source-order require --case-gsplit"
    );
    assert!(
        c.initial_cases.is_none() || c.charts.as_ref().is_some_and(|v| v.len() == 1),
        "--initial-cases requires exactly one chart (--charts M)"
    );
    (c, family)
}

/// Returns (descriptor to record, program for the solver, name).
fn order_for<const N: usize>(
    name: &str,
    axes: &[bool; N],
    n: usize,
) -> (OrderDescriptor, Option<CompiledOrder>, String) {
    let any = axes.iter().any(|&a| a);
    let resolved = match name {
        "auto" if any => "two_sided",
        "auto" => "legacy",
        other => other,
    };
    let eps_row = DegreeRow {
        active: axes[..n].iter().map(|&a| u64::from(a)).collect(),
        inactive: vec![0; n],
    };
    let descriptor = match resolved {
        "legacy" | "one_sided" => OrderDescriptor::spired_uncut(n),
        "two_sided" => OrderDescriptor::spired_uncut_two_sided(axes[..n].to_vec()),
        "eps_first" | "eps_third" => {
            let mut d = OrderDescriptor::spired_uncut(n);
            d.two_sided = axes[..n].to_vec();
            d.degree_rows
                .insert(if resolved == "eps_first" { 0 } else { 2 }, eps_row);
            d
        }
        "plain_two_sided" => {
            let mut d = OrderDescriptor::spired_uncut(n);
            d.two_sided = axes[..n].to_vec();
            d
        }
        other => panic!("unknown order {other}"),
    };
    let program = if resolved == "legacy" || resolved == "one_sided" {
        None
    } else {
        Some(CompiledOrder::compile(descriptor.clone(), Default::default()).expect("order"))
    };
    (descriptor, program, resolved.to_string())
}

fn write_rule<const N: usize>(
    f: &mut impl std::io::Write,
    chart: &str,
    index: usize,
    rule: &SectorRule<N>,
) -> usize {
    let c = &rule.candidate;
    let rhs: Vec<String> = c
        .rhs
        .iter()
        .map(|t| {
            format!(
                "[{},{}]",
                q(&t.integral.to_string()),
                q(&t.coefficient.to_string())
            )
        })
        .collect();
    let exceptions: Vec<String> = rule
        .exceptions
        .branches
        .iter()
        .map(|b| strings(b.iter()))
        .collect();
    let (fixed, equations) = case_fields(&c.case);
    let mut seeds: Vec<String> = c
        .sources
        .iter()
        .map(|s| s.seed.integral.to_string())
        .collect();
    seeds.sort();
    seeds.dedup();
    writeln!(
        f,
        "{{\"type\":\"rule\",\"chart\":{},\"index\":{},\"case\":{},\"fixed\":[{}],\"equations\":{},\"target\":{},\"rhs\":[{}],\"exceptions\":[{}],\"dispatch\":{},\"nsources\":{},\"seeds\":{},\"direct_hit\":{}{},\"seconds_search\":{:.6}}}",
        q(chart),
        index,
        q(&format!("{:?}", c.case)),
        fixed,
        equations,
        q(&c.target.to_string()),
        rhs.join(","),
        exceptions.join(","),
        q(&format!("{:?}", rule.dispatch_policy)),
        c.sources.len(),
        strings(seeds.iter()),
        c.stats.direct_hit,
        lift_field(c.stats.sampled_lift),
        c.stats.elapsed.as_secs_f64()
    )
    .unwrap();
    c.rhs.len()
}

/// The rule record's `lift` field: `"lift":"sampled"` for a row the modular-sampled backend reconstructed (a
/// probabilistic certificate: `--cert` must still certify it exactly), absent for an exact lift or a direct hit, so
/// the records of exact tables keep their bytes.
fn lift_field(sampled_lift: bool) -> &'static str {
    if sampled_lift {
        ",\"lift\":\"sampled\""
    } else {
        ""
    }
}

/// `fixed` (without brackets) and `equations` of a case, as in `rule` records.
fn case_fields<const N: usize>(case: &Case<N>) -> (String, String) {
    let fixed: Vec<String> = case
        .fixed()
        .iter()
        .map(|v| v.map_or("null".to_string(), |x| x.to_string()))
        .collect();
    let equations = match case {
        Case::Coordinate(_) => "[]".to_string(),
        Case::Affine(a) => strings(a.equations().iter()),
    };
    (fixed.join(","), equations)
}

/// Primitive integer rows `[a_0, .., a_{N-1}, b]` (`sum a_i n_i = b`) of every equality of an affine
/// case, fixed coordinates included; `[]` for a coordinate case (its `fixed` values are all of it).
fn case_rows<const N: usize>(case: &Case<N>) -> String {
    let Some(affine) = case.affine() else {
        return "[]".to_string();
    };
    let rows: Vec<String> = affine
        .primitive_matrix()
        .row_iter()
        .map(|row| {
            let values: Vec<String> = row.iter().map(ToString::to_string).collect();
            format!("[{}]", values.join(","))
        })
        .collect();
    format!("[{}]", rows.join(","))
}

/// One element of a region's parent chain: rule `rule`, its case and coefficient conditions, and
/// the exception branch `branch` whose locus holds further down the chain.
fn chain_link<const N: usize>(rules: &[SectorRule<N>], rule: usize, branch: usize) -> String {
    let r = &rules[rule];
    let (fixed, equations) = case_fields(&r.candidate.case);
    let exceptions: Vec<String> = r
        .exceptions
        .branches
        .iter()
        .map(|b| strings(b.iter()))
        .collect();
    let mut denominators: Vec<String> = r
        .candidate
        .rhs
        .iter()
        .map(|t| t.coefficient.denominator.to_string())
        .collect();
    denominators.sort();
    denominators.dedup();
    format!(
        "{{\"rule\":{rule},\"target\":{},\"case\":{},\"fixed\":[{}],\"equations\":{},\"rows\":{},\"exceptions\":[{}],\"branch\":{branch},\"rhs_denominators\":{}}}",
        q(&r.candidate.target.to_string()),
        q(&format!("{:?}", r.candidate.case)),
        fixed,
        equations,
        case_rows(&r.candidate.case),
        exceptions.join(","),
        strings(denominators.iter())
    )
}

/// One `deferred_region` record (S4, `--defer-unsupported`) for `solved.deferred[index]`.
#[allow(clippy::too_many_arguments)]
fn write_deferred<const N: usize>(
    f: &mut impl std::io::Write,
    chart: &str,
    guards: &[String],
    index: usize,
    solved: &DeferredSectorSolution<N>,
    indices: &[usize; N],
    loops: usize,
    case_gsplit: bool,
) {
    let rules = &solved.solution.rules;
    let deferred = &solved.deferred[index];
    let region = &deferred.region;
    let (fixed, equations) = case_fields(&region.chart);
    let (parent_fixed, parent_equations) = case_fields(&region.parent);
    let rule = &rules[deferred.rule];
    let branch = &rule.exceptions.branches[deferred.branch];
    let predicates = region
        .predicates(indices)
        .expect("an engine-deferred region has a nonempty conjunction");
    let gsplit_fields = if case_gsplit {
        let dependents = region
            .dependents
            .iter()
            .map(|dependent| {
                format!(
                    "{{\"axis\":{},\"numerator\":{},\"denominator\":{}}}",
                    dependent.axis,
                    q(&dependent.numerator.to_string()),
                    q(&dependent.denominator.to_string())
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        format!(
            ",\"exclusions\":{},\"dependents\":[{dependents}]",
            strings(region.exclusions.iter())
        )
    } else {
        String::new()
    };
    let (chain, complete) = solved.parent_chain(index);
    let chain: Vec<String> = chain
        .iter()
        .map(|link| chain_link(rules, link.rule, link.branch))
        .collect();
    let names: Vec<String> = region.conjunction[0]
        .get_vars_ref()
        .iter()
        .map(ToString::to_string)
        .collect();
    let axes: Vec<String> = indices.iter().map(|&i| names[i].clone()).collect();
    let checks = &region.checks;
    let s2: Vec<String> = checks
        .modular
        .iter()
        .map(|(prime, outcome)| {
            format!(
                "{{\"prime\":{prime},\"outcome\":{}}}",
                q(&format!("{outcome:?}"))
            )
        })
        .collect();
    // S1 as recomputed by the engine: null if it was not established.
    let s1_zero = checks
        .original_restricts_to_zero
        .map_or("null".to_string(), |zero| zero.to_string());
    let failure = checks
        .failure
        .as_ref()
        .map_or("null".to_string(), |e| q(&format!("{e:?}")));
    let scan = deferred_exit_scan(&predicates, rules, indices, solved.solution.order.sector());
    let exits: Vec<String> = scan
        .candidates
        .iter()
        .map(|&(r, t)| {
            format!(
                "[{r},{t},{}]",
                q(&rules[r].candidate.rhs[t].integral.to_string())
            )
        })
        .collect();
    let (pairs, excluded) = (scan.pairs, scan.excluded);
    let box_this = match loops {
        1..=5 => format!("[{},7]", 8 + 2 * loops),
        _ => "null".to_string(),
    };
    writeln!(
        f,
        "{{\"type\":\"deferred_region\",\"chart\":{},\"index\":{index},\"rule\":{},\"branch\":{},\"reason\":{},\"variables\":{},\"index_variables\":{},\"chart_guards\":{},\"parent_is_rule_case\":{},\"parent_case\":{},\"parent_fixed\":[{}],\"parent_equations\":{},\"branch_conjunction\":{},\"parent_chain_complete\":{complete},\"parent_chain\":[{}],\"case\":{},\"fixed\":[{}],\"equations\":{},\"rows\":{},\"conjunction\":{},\"predicates\":{}{gsplit_fields},\"s1\":{{\"chart_in_original_parent\":{},\"original_restricts_to_zero\":{s1_zero},\"lifted\":false}},\"s2\":[{}],\"check_failure\":{},\"box_authority\":{},\"box_this_family\":{},\"exit_scan\":{{\"scope\":\"rules of this chart\",\"pairs\":{pairs},\"excluded\":{excluded},\"candidates\":{}}},\"exits\":[{}]}}",
        q(chart),
        deferred.rule,
        deferred.branch,
        q(&format!("{:?}", region.reason)),
        strings(names.iter()),
        strings(axes.iter()),
        strings(guards.iter()),
        region.parent == rule.candidate.case,
        q(&format!("{:?}", region.parent)),
        parent_fixed,
        parent_equations,
        strings(branch.iter()),
        chain.join(","),
        q(&format!("{:?}", region.chart)),
        fixed,
        equations,
        case_rows(&region.chart),
        strings(region.conjunction.iter()),
        strings(predicates.iter()),
        checks.chart_in_original_parent,
        s2.join(","),
        failure,
        BOX_AUTHORITY,
        box_this,
        exits.len(),
        exits.join(",")
    )
    .unwrap();
}

fn write_cert_header<const N: usize>(
    f: &mut impl std::io::Write,
    fam: &IntegralFamily,
    sources: &SourceSystem<N>,
) {
    let (loops, externals) = (fam.loop_count(), fam.external_count());
    writeln!(
        f,
        "{{\"type\":\"cert_header\",\"schema\":{},\"family\":{},\"loops\":{loops},\"externals\":{externals},\"source_rows\":{},\"conditions\":{}}}",
        q(SCHEMA),
        q(fam.name()),
        sources.rows().len(),
        strings(sources.conditions().iter())
    )
    .unwrap();
    let contraction: Vec<usize> = (loops..loops + externals).rev().chain(0..loops).collect();
    for (m, row) in sources.rows().iter().enumerate() {
        // SourceSystem order: differentiated-loop major, reversed externals then loops. Momentum j: k_{j+1}, j >= loops: the external.
        let (loop_id, momentum) = (m / contraction.len(), contraction[m % contraction.len()]);
        let terms: Vec<String> = row
            .iter()
            .map(|t| {
                format!(
                    "[{},{}]",
                    q(&t.integral.to_string()),
                    q(&t.coefficient.to_string())
                )
            })
            .collect();
        writeln!(
            f,
            "{{\"type\":\"source_row\",\"m\":{m},\"differentiated_loop\":{loop_id},\"contraction_momentum\":{momentum},\"terms\":[{}]}}",
            terms.join(",")
        )
        .unwrap();
    }
}

#[derive(Default)]
struct CertTotals {
    ok: usize,
    failed: usize,
    skipped: usize,
    seconds: f64,
    weights: usize,
    rules_with_weight_poles: usize,
}

fn write_chart_cert<const N: usize>(
    f: &mut impl std::io::Write,
    sources: &SourceSystem<N>,
    chart: [bool; N],
    label: &str,
    config: &SectorConfig<N>,
    rules: &[SectorRule<N>],
    max_rows: usize,
    totals: &mut CertTotals,
) {
    let t0 = Instant::now();
    let (solver, derivation) =
        match SectorSolver::with_basis_derivation(sources, chart, config.clone()) {
            Ok(x) => x,
            Err(e) => {
                writeln!(
                    f,
                    "{{\"type\":\"cert_chart_error\",\"chart\":{},\"error\":{}}}",
                    q(label),
                    q(&format!("{e:?}"))
                )
                .unwrap();
                totals.failed += rules.len();
                return;
            }
        };
    for (k, row) in derivation.rows.iter().enumerate() {
        let entries: Vec<String> = row
            .iter()
            .map(|(m, p)| format!("[{m},{}]", q(&p.to_string())))
            .collect();
        writeln!(
            f,
            "{{\"type\":\"basis_row\",\"chart\":{},\"k\":{k},\"sources\":[{}]}}",
            q(label),
            entries.join(",")
        )
        .unwrap();
    }
    f.flush().unwrap();
    for (index, rule) in rules.iter().enumerate() {
        let rows = rule.candidate.sources.len();
        if rows > max_rows {
            writeln!(
                f,
                "{{\"type\":\"cert_skip\",\"chart\":{},\"rule\":{index},\"trace_rows\":{rows}}}",
                q(label)
            )
            .unwrap();
            totals.skipped += 1;
            continue;
        }
        let t1 = Instant::now();
        match solver.rule_frame(rule) {
            Ok(frame) => {
                let entries: Vec<String> = frame
                    .entries
                    .iter()
                    .map(|e| {
                        format!(
                            "[{},{},{}]",
                            e.basis_row,
                            q(&e.at.to_string()),
                            q(&e.weight.to_string())
                        )
                    })
                    .collect();
                let poles: Vec<String> = frame
                    .weight_poles
                    .iter()
                    .map(|b| strings(b.iter()))
                    .collect();
                writeln!(
                    f,
                    "{{\"type\":\"cert_rule\",\"chart\":{},\"rule\":{index},\"via\":{},\"recenter\":{:?},\"trace_rows\":{rows},\"zero_weights\":{},\"seconds\":{:.6},\"weight_poles\":[{}],\"frame\":[{}]}}",
                    q(label),
                    q(frame.via),
                    frame.recenter,
                    frame.zero_weights,
                    t1.elapsed().as_secs_f64(),
                    poles.join(","),
                    entries.join(",")
                )
                .unwrap();
                totals.ok += 1;
                totals.weights += frame.entries.len();
                totals.rules_with_weight_poles += usize::from(!frame.weight_poles.is_empty());
            }
            Err(e) => {
                writeln!(
                    f,
                    "{{\"type\":\"cert_error\",\"chart\":{},\"rule\":{index},\"error\":{}}}",
                    q(label),
                    q(&format!("{e:?}").chars().take(800).collect::<String>())
                )
                .unwrap();
                totals.failed += 1;
            }
        }
        f.flush().unwrap();
    }
    totals.seconds += t0.elapsed().as_secs_f64();
}

// ---- rr-5l-api: case records (fixed + equations), cover tables, spills ----

/// `{"fixed":[..],"equations":[..]}` of a case (the fields of `rule` records).
fn case_json<const N: usize>(case: &Case<N>) -> String {
    let (fixed, equations) = case_fields(case);
    format!("{{\"fixed\":[{fixed}],\"equations\":{equations}}}")
}

/// Integer polynomial in the index variables n<i> (sums of c*n_i^e*.. monomials, as Symbolica
/// prints exception and case equations) in the variable map of `template`.
fn parse_index_polynomial<const N: usize>(
    text: &str,
    template: &CoefficientPolynomial,
    indices: &[usize; N],
) -> Result<CoefficientPolynomial, String> {
    let variables = template.variables();
    let s: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let mut monomials: Vec<(bool, String)> = Vec::new();
    let mut current = String::new();
    let mut negative = false;
    for (k, ch) in s.chars().enumerate() {
        if (ch == '+' || ch == '-') && k > 0 && !current.ends_with('^') {
            monomials.push((negative, std::mem::take(&mut current)));
            negative = ch == '-';
        } else if (ch == '+' || ch == '-') && k == 0 {
            negative = ch == '-';
        } else {
            current.push(ch);
        }
    }
    monomials.push((negative, current));
    let mut sum = template.zero();
    for (negative, body) in monomials {
        let mut coefficient = Integer::from(1);
        let mut monomial = template.one();
        for factor in body.split('*') {
            if !factor.is_empty() && factor.chars().all(|x| x.is_ascii_digit()) {
                let value: i64 = factor.parse().map_err(|e| format!("{text}: {e}"))?;
                coefficient = &coefficient * &Integer::from(value);
                continue;
            }
            let (name, exponent) = match factor.split_once('^') {
                Some((a, b)) => (a, b.parse::<u32>().map_err(|e| format!("{text}: {e}"))?),
                None => (factor, 1),
            };
            let axis: usize = name
                .strip_prefix('n')
                .and_then(|i| i.parse().ok())
                .filter(|&i: &usize| i < N)
                .ok_or_else(|| {
                    format!("{text}: '{factor}' is not an index variable n0..n{}", N - 1)
                })?;
            let variable = template
                .variable(&variables[indices[axis]])
                .map_err(|e| format!("{e:?}"))?;
            for _ in 0..exponent {
                monomial = &monomial * &variable;
            }
        }
        if negative {
            coefficient = -coefficient;
        }
        sum = &sum + &monomial.mul_coeff(coefficient);
    }
    Ok(sum)
}

/// A case from its `fixed` (null = free) and `equations` fields: the coordinate face intersected
/// with the equations in `sector`. `Ok(None)` if the intersection is empty.
fn case_from_value<const N: usize>(
    value: &serde_json::Value,
    template: &CoefficientPolynomial,
    indices: &[usize; N],
    sector: &[bool; N],
) -> Result<Option<Case<N>>, String> {
    let fixed = value["fixed"].as_array().ok_or("case without 'fixed'")?;
    if fixed.len() != N {
        return Err(format!("case arity {} != {N}", fixed.len()));
    }
    let face: [Option<i16>; N] = std::array::from_fn(|i| fixed[i].as_i64().map(|v| v as i16));
    let face = CoordinateCase::new(face).map_err(|e| format!("{e:?}"))?;
    let mut equations = Vec::new();
    for equation in value["equations"].as_array().map_or(&[][..], Vec::as_slice) {
        let text = equation.as_str().ok_or("equation is not a string")?;
        equations.push(parse_index_polynomial(text, template, indices)?);
    }
    if equations.is_empty() {
        return Ok(Some(Case::from(face)));
    }
    Case::from(face)
        .intersect(&equations, indices, sector)
        .map_err(|e| format!("{e:?}"))
}

/// Initial cases of `--initial-cases`.
fn read_initial_cases<const N: usize>(
    path: &str,
    template: &CoefficientPolynomial,
    indices: &[usize; N],
    sector: &[bool; N],
) -> Vec<Case<N>> {
    let text = std::fs::read_to_string(path).expect("--initial-cases file");
    let mut cases = Vec::new();
    let mut empty = 0usize;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let value: serde_json::Value = serde_json::from_str(line).expect("initial-cases JSON line");
        let mut items: Vec<serde_json::Value> = Vec::new();
        if value["type"] == "spill" {
            items.extend(value["pending"].as_array().cloned().unwrap_or_default());
            for point in value["numerical"].as_array().cloned().unwrap_or_default() {
                items.push(serde_json::json!({"fixed": point, "equations": []}));
            }
        } else {
            items.push(value);
        }
        for item in items {
            match case_from_value::<N>(&item, template, indices, sector).expect("initial case") {
                Some(case) => cases.push(case),
                None => empty += 1,
            }
        }
    }
    eprintln!(
        "[r10] INITIAL_CASES {path}: {} cases, {empty} empty",
        cases.len()
    );
    cases
}

/// Cover rules of `--cover-table`: `rule` records of `chart` with index < upto.
fn read_cover_rules<const N: usize>(
    tables: &[(String, usize)],
    chart: &str,
    template: &CoefficientPolynomial,
    indices: &[usize; N],
    sector: &[bool; N],
) -> Vec<CoverRule<N>> {
    let mut cover = Vec::new();
    for (path, upto) in tables {
        let text = std::fs::read_to_string(path).expect("--cover-table file");
        let (mut loaded, mut other_chart) = (0usize, 0usize);
        for line in text.lines().filter(|l| l.starts_with("{\"type\":\"rule\"")) {
            let value: serde_json::Value = serde_json::from_str(line).expect("cover rule JSON");
            if value["chart"].as_str() != Some(chart) {
                other_chart += 1;
                continue;
            }
            if value["index"].as_u64().expect("rule index") as usize >= *upto {
                continue;
            }
            let case = case_from_value::<N>(&value, template, indices, sector)
                .expect("cover rule case")
                .expect("a cover rule's case is nonempty");
            let mut branches = Vec::new();
            for branch in value["exceptions"].as_array().expect("exceptions") {
                let mut equations = Vec::new();
                for equation in branch.as_array().expect("exception branch") {
                    equations.push(
                        parse_index_polynomial(
                            equation.as_str().expect("equation"),
                            template,
                            indices,
                        )
                        .expect("cover rule exception"),
                    );
                }
                branches.push(equations);
            }
            cover.push(CoverRule {
                case,
                exceptions: ExceptionalConditions { branches },
            });
            loaded += 1;
        }
        eprintln!(
            "[r10] COVER_TABLE {path} upto {upto}: {loaded} rules loaded ({other_chart} of other charts)"
        );
    }
    cover
}

/// The queue snapshot of `--spill-after`, shared with its watchdog thread.
#[derive(Default)]
struct SpillState {
    chart: String,
    case_started: Option<Instant>,
    spilled: bool,
    rules_done: usize,
    pending: Vec<String>,
    numerical: Vec<String>,
}

fn spill_watchdog(state: Arc<std::sync::Mutex<SpillState>>, after: u64, path: String) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let mut s = state.lock().unwrap();
            let Some(started) = s.case_started else {
                continue;
            };
            let seconds = started.elapsed().as_secs_f64();
            if s.spilled || seconds < after as f64 {
                continue;
            }
            let body = format!(
                "{{\"type\":\"spill\",\"chart\":{},\"after\":{after},\"case_seconds\":{seconds:.3},\"rules_done\":{},\"pending\":[{}],\"numerical\":[{}]}}\n",
                q(&s.chart),
                s.rules_done,
                s.pending.join(","),
                s.numerical.join(",")
            );
            let tmp = format!("{path}.part");
            std::fs::write(&tmp, body).expect("spill write");
            std::fs::rename(&tmp, &path).expect("spill rename");
            eprintln!(
                "[r10] SPILL after {seconds:.1} s: {} pending, {} rules done -> {path}",
                s.pending.len(),
                s.rules_done
            );
            s.spilled = true;
        }
    });
}

fn run<const N: usize>(cli: &Cli, fam: &IntegralFamily) -> i32 {
    let n = fam.denominator_count();
    let t_total = Instant::now();
    let mut sources = SourceSystem::<N>::from_family_with_capacity(fam, true).expect("sources");
    let requested = cli.order.as_str();
    let one_sided = matches!(requested, "legacy" | "one_sided");
    let axes: [bool; N] = if one_sided {
        [false; N]
    } else {
        sources.set_two_sided_eps_axes(fam).expect("eps axes")
    };
    let (descriptor, program, order_name) = order_for::<N>(requested, &axes, n);

    let eps: Vec<usize> = (0..n).filter(|&i| axes[i]).collect();
    let base: [bool; N] = std::array::from_fn(|i| cli.mask[i] || axes[i]);
    let charts: Vec<[bool; N]> = match &cli.charts {
        Some(list) => list.iter().map(|m| std::array::from_fn(|i| m[i])).collect(),
        None => (0..(1u64 << eps.len()))
            .map(|bits| {
                let mut c = base;
                for (j, &i) in eps.iter().enumerate() {
                    c[i] = bits >> j & 1 == 0;
                }
                c
            })
            .collect(),
    };

    let analyzer = zero::Analyzer::try_unrestricted(fam).expect("analyzer");
    let scope: Vec<usize> = match cli.zero_scope.as_str() {
        "all" => (0..n).collect(),
        "downset" => (0..n).filter(|&i| base[i]).collect(),
        other => panic!("unknown zero scope {other}"),
    };
    let t0 = Instant::now();
    let mut zeros: Vec<[bool; N]> = Vec::new();
    for bits in 0u64..(1u64 << scope.len()) {
        let mut active = [false; N];
        for (j, &i) in scope.iter().enumerate() {
            active[i] = bits >> j & 1 == 1;
        }
        let m = Mask::try_new(active.iter().copied()).unwrap();
        if let zero::Decision::ProvedZero(_) = analyzer.analyze(&m).expect("analyze") {
            zeros.push(active);
        }
    }
    let zero_seconds = t0.elapsed().as_secs_f64();

    let mut out = std::io::BufWriter::new(std::fs::File::create(&cli.out).expect("output file"));
    let bytes = program.as_ref().map_or(String::new(), |p| {
        p.canonical_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    });
    let backend_field = backend_header_field(&cli.exact_backend);
    let defer_field = if cli.case_gsplit {
        ",\"defer_unsupported\":true,\"case_gsplit\":true"
    } else if cli.defer_unsupported {
        ",\"defer_unsupported\":true"
    } else {
        ""
    };
    writeln!(
        out,
        "{{\"type\":\"header\",\"schema\":{},\"source_base\":{},\"family\":{},\"family_file\":{},\"family_source\":{},\"loops\":{},\"externals\":{},\"denominators\":{n},\"parameters\":{},\"power_shifts\":{},\"mask\":{},\"order_name\":{},\"order_is_program\":{},\"order\":{},\"order_bytes\":{},\"two_sided_axes\":{:?},\"charts\":{},\"numerical_depth\":{},\"max_numerator_rank\":null,\"source_conditions\":{},\"zero_scope\":{},\"zero_seconds\":{zero_seconds:.3}{defer_field}{backend_field}}}",
        q(if cli.case_gsplit {
            SCHEMA_DEFER_GSPLIT
        } else if cli.defer_unsupported {
            SCHEMA_DEFER
        } else {
            SCHEMA
        }),
        q(SOURCE_BASE),
        q(fam.name()),
        q(&cli.family_path),
        q(&cli.family_text),
        fam.loop_count(),
        fam.external_count(),
        strings(fam.coefficient_context().parameter_names().iter()),
        strings(fam.power_shifts().iter()),
        q(&mask_string(&cli.mask)),
        q(&order_name),
        program.is_some(),
        descriptor_json(&descriptor),
        q(&bytes),
        &axes[..n],
        strings(charts.iter().map(|c| mask_string(&c[..n]))),
        cli.depth,
        strings(sources.conditions().iter()),
        q(&cli.zero_scope)
    )
    .unwrap();
    writeln!(
        out,
        "{{\"type\":\"zero_sectors\",\"scope\":{},\"count\":{},\"masks\":{}}}",
        q(&cli.zero_scope),
        zeros.len(),
        strings(zeros.iter().map(|z| mask_string(&z[..n])))
    )
    .unwrap();
    out.flush().unwrap();

    let mut cert = cli.cert.as_ref().map(|p| {
        let mut w = std::io::BufWriter::new(std::fs::File::create(p).expect("cert file"));
        write_cert_header(&mut w, fam, &sources);
        w.flush().unwrap();
        w
    });

    // checked in cli() before any output was written
    let exact_backend =
        exact_backend_of(&cli.exact_backend).expect("exact backend checked in cli()");
    eprintln!("EXACT_BACKEND {exact_backend:?}");
    let config = SectorConfig {
        zero_sectors: Arc::from(zeros.clone()),
        integral_order: program.clone(),
        symbolic_exact_backend: exact_backend,
        ..Default::default()
    };
    let executor = SectorExecutor::new(cli.workers).expect("executor");
    let template = sources
        .rows()
        .iter()
        .flat_map(|r| r.iter())
        .next()
        .expect("a source term")
        .coefficient
        .clone();
    let indices: [usize; N] = *sources.index_variables();
    let guard_log = (cli.queue_options()).then(|| {
        std::sync::Mutex::new(std::io::BufWriter::new(
            std::fs::File::create(format!(
                "{}.guard.jsonl",
                cli.out.trim_end_matches(".jsonl")
            ))
            .expect("guard log"),
        ))
    });
    let stream_path = format!("{}.stream.jsonl", cli.out.trim_end_matches(".jsonl"));
    let mut stream = cli.spill_after.map(|_| {
        std::io::BufWriter::new(std::fs::File::create(&stream_path).expect("stream file"))
    });
    let spill = Arc::new(std::sync::Mutex::new(SpillState::default()));
    if let Some(after) = cli.spill_after {
        spill_watchdog(
            spill.clone(),
            after,
            format!("{}.spill.json", cli.out.trim_end_matches(".jsonl")),
        );
    }
    let mut queue_totals = rustred::solver::CaseQueueStats::default();
    let options = SectorSolveOptions {
        numerical_depth: cli.depth,
        ..Default::default()
    };
    let (mut total_rules, mut total_terms, mut total_residuals, mut errors) =
        (0usize, 0usize, 0usize, 0usize);
    let mut total_deferred = 0usize;
    let mut totals = CertTotals::default();
    for chart in &charts {
        let label = mask_string(&chart[..n]);
        let guards: Vec<String> = (0..n)
            .map(|i| match (axes[i], chart[i]) {
                (true, true) => "two_sided:n>=1".to_string(),
                (true, false) => "two_sided:n<=0".to_string(),
                (false, true) => "n>=1".to_string(),
                (false, false) => "n<=0".to_string(),
            })
            .collect();
        if zeros.contains(chart) {
            writeln!(
                out,
                "{{\"type\":\"chart\",\"chart\":{},\"guards\":{},\"zero\":true}}",
                q(&label),
                strings(guards.iter())
            )
            .unwrap();
            println!("{{\"chart\":\"{label}\",\"zero\":true}}");
            continue;
        }
        writeln!(
            out,
            "{{\"type\":\"chart\",\"chart\":{},\"guards\":{},\"zero\":false}}",
            q(&label),
            strings(guards.iter())
        )
        .unwrap();
        out.flush().unwrap();
        let t1 = Instant::now();
        let result = if cli.defer_unsupported {
            // The executor's single-chart job (SectorSolver::new + solve on its pool), with the
            // opt-in S4 solve instead of solve_sector; errors keep the executor's shape.
            let sector = *chart;
            executor.install(|| {
                let solver =
                    SectorSolver::new(&sources, sector, config.clone()).map_err(|source| {
                        SectorExecutionError::<N, String>::Prepare {
                            ordinal: 0,
                            sector,
                            source,
                        }
                    })?;
                let solver = if cli.source_order == "reverse" {
                    let rows = solver.basis().len();
                    solver
                        .with_source_visit_order(
                            SourceVisitOrder::new((0..rows).rev().collect(), rows)
                                .expect("reversed visit order"),
                        )
                        .expect("install the reversed visit order")
                } else {
                    solver
                };
                let solved = if cli.case_gsplit {
                    // Progress on stderr only (the table bytes are unaffected): one line per
                    // started case, exceptional-geometry phase and found rule.
                    let started = Instant::now();
                    let mut found = 0usize;
                    let queue = CaseQueue {
                        initial: cli
                            .initial_cases
                            .as_ref()
                            .map(|p| read_initial_cases::<N>(p, &template, &indices, &sector)),
                        cover: read_cover_rules::<N>(&cli.cover_tables, &label, &template, &indices, &sector),
                        guard_route: cli.guard_route,
                        refinement: CaseRefinement::all(),
                        numeric_endpoints: cli.numeric_endpoints,
                    };
                    spill.lock().unwrap().chart = label.clone();
                    let stream = &mut stream;
                    let found_stream = &mut 0usize;
                    let spill_queue = spill.clone();
                    let guard_log = &guard_log;
                    let label_queue = label.clone();
                    let queue_observer = |event: CaseQueueEvent<'_, N>| match event {
                        CaseQueueEvent::QueueState { pending, numerical, rules } => {
                            if cli.spill_after.is_some() {
                                let mut s = spill_queue.lock().unwrap();
                                s.case_started = Some(Instant::now());
                                s.spilled = false;
                                s.rules_done = rules;
                                s.pending = pending.iter().map(case_json).collect();
                                s.numerical = numerical
                                    .iter()
                                    .map(|p| {
                                        let v: Vec<String> = p
                                            .fixed()
                                            .iter()
                                            .map(|x| x.map_or("null".to_string(), |x| x.to_string()))
                                            .collect();
                                        format!("[{}]", v.join(","))
                                    })
                                    .collect();
                            }
                        }
                        CaseQueueEvent::Guard { case, report } => {
                            eprintln!(
                                "[r10] guard {:?} native_try={:?} try={:.1}s extract={:.1}s",
                                report.route, report.native_try, report.try_seconds, report.seconds
                            );
                            if let Some(log) = guard_log {
                                let mut log = log.lock().unwrap();
                                writeln!(
                                    log,
                                    "{{\"type\":\"guard\",\"chart\":{},\"case\":{},\"route\":{},\"native_try\":{},\"try_seconds\":{:.3},\"seconds\":{:.3}}}",
                                    q(&label_queue),
                                    case_json(case),
                                    q(&format!("{:?}", report.route)),
                                    q(&format!("{:?}", report.native_try)),
                                    report.try_seconds,
                                    report.seconds
                                )
                                .unwrap();
                                log.flush().unwrap();
                            }
                        }
                    };
                    solver.solve_case_queue_deferring(
                        options,
                        &queue,
                        |event| match event {
                            SectorEvent::CaseStarted { case, pending } => eprintln!(
                                "[gsplit-progress] {:.1}s case_started pending={pending} fixed={:?} affine={}",
                                started.elapsed().as_secs_f64(),
                                case.fixed(),
                                case.affine().is_some()
                            ),
                            SectorEvent::PhaseStarted { phase, .. } => eprintln!(
                                "[gsplit-progress] {:.1}s phase {phase:?}",
                                started.elapsed().as_secs_f64()
                            ),
                            // [p5l-repair td_r9] R0: the search events of the current case (discovery / exact lift /
                            // canonicalisation), so a stall names its phase; ExactProgress is too chatty.
                            SectorEvent::Search { event, .. } => {
                                let s = format!("{event:?}");
                                if !s.starts_with("ExactProgress") {
                                    eprintln!(
                                        "[gsplit-progress] {:.1}s search {}",
                                        started.elapsed().as_secs_f64(),
                                        s.chars().take(300).collect::<String>()
                                    );
                                }
                            }
                            SectorEvent::RuleFound { rule, pending } => {
                                found += 1;
                                if let Some(w) = stream.as_mut() {
                                    write_rule(w, &label, *found_stream, rule);
                                    w.flush().unwrap();
                                    *found_stream += 1;
                                }
                                eprintln!(
                                    "[gsplit-progress] {:.1}s rule_found {found} pending={pending} exception_branches={}",
                                    started.elapsed().as_secs_f64(),
                                    rule.exceptions.branches.len()
                                );
                            }
                            _ => {}
                        },
                        queue_observer,
                    )
                    .map(|solved| {
                        eprintln!("[r10] QUEUE {:?}", solved.queue);
                        queue_totals.initial_queued += solved.queue.initial_queued;
                        queue_totals.initial_dropped += solved.queue.initial_dropped;
                        queue_totals.cover_pruned += solved.queue.cover_pruned;
                        queue_totals.content_routes += solved.queue.content_routes;
                        queue_totals.native_timeouts += solved.queue.native_timeouts;
                        solved.solved
                    })
                } else {
                    solver.solve_sector_deferring(options)
                };
                solved
                    .map(|done| vec![done])
                    .map_err(|source| SectorExecutionError::Solve {
                        ordinal: 0,
                        sector,
                        source,
                    })
            })
        } else {
            executor
                .map(&sources, &[*chart], &config, options, |done| {
                    Ok::<_, String>(done.solution)
                })
                .map(|v| {
                    v.into_iter()
                        .map(|solution| DeferredSectorSolution {
                            solution,
                            deferred: Vec::new(),
                            rule_parents: Vec::new(),
                        })
                        .collect::<Vec<_>>()
                })
        };
        let seconds = t1.elapsed().as_secs_f64();
        let done = match result {
            Ok(mut v) => v.pop().unwrap(),
            Err(e) => {
                let full = format!("{e:?}");
                let text = full.chars().take(2000).collect::<String>();
                // The complete exact payload (unresolved branch, original conjunction,
                // stats) in a side file: Display first, then the whole Debug.
                let full_path = format!("{}.chart_error.{label}.txt", cli.out);
                let full_bytes = full.len();
                std::fs::write(
                    &full_path,
                    format!("DISPLAY_ERROR {e}\nFULL_ERROR {full}\n"),
                )
                .expect("full chart error file");
                writeln!(out, "{{\"type\":\"chart_error\",\"chart\":{},\"seconds\":{seconds:.3},\"error\":{},\"full_error_file\":{},\"full_error_bytes\":{full_bytes}}}", q(&label), q(&text), q(&full_path)).unwrap();
                out.flush().unwrap();
                println!(
                    "{{\"chart\":\"{label}\",\"seconds\":{seconds:.3},\"error\":{}}}",
                    q(&text)
                );
                errors += 1;
                continue;
            }
        };
        let solution = &done.solution;
        let mut terms = 0;
        let mut branches = 0;
        for (index, rule) in solution.rules.iter().enumerate() {
            terms += write_rule(&mut out, &label, index, rule);
            branches += rule.exceptions.branches.len();
        }
        for key in &solution.finite_residuals {
            let key: &Integral<N> = key;
            writeln!(
                out,
                "{{\"type\":\"residual\",\"chart\":{},\"key\":{}}}",
                q(&label),
                q(&key.to_string())
            )
            .unwrap();
        }
        for index in 0..done.deferred.len() {
            write_deferred(
                &mut out,
                &label,
                &guards,
                index,
                &done,
                sources.index_variables(),
                fam.loop_count(),
                cli.case_gsplit,
            );
        }
        let deferred_field = if cli.defer_unsupported {
            format!(",\"deferred_regions\":{}", done.deferred.len())
        } else {
            String::new()
        };
        let s = &solution.stats;
        writeln!(
            out,
            "{{\"type\":\"chart_end\",\"chart\":{},\"seconds\":{seconds:.3},\"rules\":{},\"rhs_terms\":{terms},\"branches\":{branches},\"residuals\":{},\"symbolic_cases\":{},\"numerical_cases\":{},\"discarded_cases\":{},\"case_lifts\":{},\"case_modular_empty\":{},\"finite_points_visited\":{},\"max_numerator_rank\":{},\"finite_case_policy\":{}{deferred_field}}}",
            q(&label),
            solution.rules.len(),
            solution.finite_residuals.len(),
            s.symbolic_cases,
            s.numerical_cases,
            s.discarded_cases,
            s.case_lifts,
            s.case_modular_empty,
            s.finite_points_visited,
            solution.max_numerator_rank.map_or("null".to_string(), |r| r.to_string()),
            q(&format!("{:?}", solution.finite_case_policy))
        )
        .unwrap();
        out.flush().unwrap();
        println!(
            "{{\"chart\":\"{label}\",\"seconds\":{seconds:.3},\"rules\":{},\"rhs_terms\":{terms},\"branches\":{branches},\"residuals\":{}{deferred_field}}}",
            solution.rules.len(),
            solution.finite_residuals.len()
        );
        total_deferred += done.deferred.len();
        total_rules += solution.rules.len();
        total_terms += terms;
        total_residuals += solution.finite_residuals.len();
        if let Some(c) = cert.as_mut() {
            write_chart_cert(
                c,
                &sources,
                *chart,
                &label,
                &config,
                &solution.rules,
                cli.cert_max_rows,
                &mut totals,
            );
            c.flush().unwrap();
        }
    }
    if let Some(c) = cert.as_mut() {
        writeln!(
            c,
            "{{\"type\":\"cert_end\",\"ok\":{},\"failed\":{},\"skipped\":{},\"weights\":{},\"rules_with_weight_poles\":{},\"seconds\":{:.3},\"vmhwm_kb\":{}}}",
            totals.ok,
            totals.failed,
            totals.skipped,
            totals.weights,
            totals.rules_with_weight_poles,
            totals.seconds,
            vmhwm_kb()
        )
        .unwrap();
        c.flush().unwrap();
        println!(
            "{{\"cert_ok\":{},\"cert_failed\":{},\"cert_skipped\":{},\"cert_rules_with_weight_poles\":{},\"cert_seconds\":{:.3}}}",
            totals.ok,
            totals.failed,
            totals.skipped,
            totals.rules_with_weight_poles,
            totals.seconds
        );
    }
    if cli.queue_options() {
        println!(
            "{{\"r10_queue\":{{\"initial_queued\":{},\"initial_dropped\":{},\"cover_pruned\":{},\"content_routes\":{},\"native_timeouts\":{}}}}}",
            queue_totals.initial_queued,
            queue_totals.initial_dropped,
            queue_totals.cover_pruned,
            queue_totals.content_routes,
            queue_totals.native_timeouts
        );
    }
    let deferred_total_field = if cli.defer_unsupported {
        format!(",\"deferred_regions\":{total_deferred}")
    } else {
        String::new()
    };
    writeln!(
        out,
        "{{\"type\":\"end\",\"charts\":{},\"rules\":{total_rules},\"rhs_terms\":{total_terms},\"residuals\":{total_residuals},\"chart_errors\":{errors},\"seconds\":{:.3},\"vmhwm_kb\":{}{deferred_total_field}}}",
        charts.len(),
        t_total.elapsed().as_secs_f64(),
        vmhwm_kb()
    )
    .unwrap();
    out.flush().unwrap();
    println!(
        "{{\"rules\":{total_rules},\"rhs_terms\":{total_terms},\"residuals\":{total_residuals},\"chart_errors\":{errors},\"seconds\":{:.3},\"vmhwm_kb\":{}{deferred_total_field}}}",
        t_total.elapsed().as_secs_f64(),
        vmhwm_kb()
    );
    i32::from(errors != 0)
}

fn main() {
    let (cli, fam) = cli();
    eprintln!(
        "family {} loops={} externals={} denominators={}",
        fam.name(),
        fam.loop_count(),
        fam.external_count(),
        fam.denominator_count()
    );
    let code = match fam.denominator_count() {
        2 => run::<2>(&cli, &fam),
        5 => run::<5>(&cli, &fam),
        9 => run::<9>(&cli, &fam),
        14 => run::<14>(&cli, &fam),
        20 => run::<20>(&cli, &fam),
        other => panic!("arity {other} is not compiled into table_dump (2, 5, 9, 14, 20)"),
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::{backend_header_field, exact_backend_of, lift_field};
    use rustred::solver::SymbolicExactBackend;

    #[test]
    fn exact_backend_names_and_refusals() {
        assert_eq!(exact_backend_of("sparse"), Ok(SymbolicExactBackend::Sparse));
        assert_eq!(
            exact_backend_of("factorized"),
            Ok(SymbolicExactBackend::SparseFactorized)
        );
        assert_eq!(
            exact_backend_of("targetonly"),
            Ok(SymbolicExactBackend::SparseTargetOnly)
        );
        assert_eq!(
            exact_backend_of("targetonlyfactorized"),
            Ok(SymbolicExactBackend::SparseTargetOnlyFactorized)
        );
        let refused = |value: &str, why: &str| {
            let error = exact_backend_of(value).expect_err(value);
            assert!(error.contains(why), "{value}: {error}");
        };
        refused("bogus", "unknown exact backend");
        refused("Sparse", "unknown exact backend");
        #[cfg(feature = "reconstruction")]
        {
            let sampled = |threads, min_rows| SymbolicExactBackend::Sampled {
                threads,
                seed: 20261205,
                min_rows,
            };
            assert_eq!(exact_backend_of("sampled"), Ok(sampled(2, 0)));
            assert_eq!(exact_backend_of("sampled:0"), Ok(sampled(2, 0)));
            assert_eq!(exact_backend_of("sampled:2000"), Ok(sampled(2, 2000)));
            assert_eq!(exact_backend_of("sampled:5:3"), Ok(sampled(3, 5)));
            refused("sampled:1:2:3", "at most sampled:<min_rows>:<threads>");
            refused("sampled:x", "\"x\" is not a number");
            refused("sampled:0:0", "threads must be at least 1");
            refused("sampled:", "\"\" is not a number");
        }
    }

    #[test]
    fn only_a_sampled_row_carries_the_lift_field() {
        assert_eq!(lift_field(true), ",\"lift\":\"sampled\"");
        assert_eq!(lift_field(false), "");
    }

    #[test]
    fn header_names_only_a_non_default_backend() {
        assert_eq!(backend_header_field("sparse"), "");
        assert_eq!(
            backend_header_field("sampled:0"),
            ",\"exact_backend\":\"sampled:0\""
        );
        assert_eq!(
            backend_header_field("targetonlyfactorized"),
            ",\"exact_backend\":\"targetonlyfactorized\""
        );
    }
}
