//! Stored data of the tangent-field sweep (`rustred::propagator::sweep_data`):
//! a result found by the digest of its demand, a new sum reduced onto the
//! terminals of a stored basis, stored rows to the masters, the lasting cache,
//! files of another library or damaged files, and the command
//! `rustred tangent-sweep-data`.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use rustred::algebra::{Coefficient, ExactAlgebraLimits};
use rustred::family::IntegralKey;
use rustred::propagator::PresentationId;
use rustred::propagator::library::{PLibrary, PReduction, PReductionRequest, PUncoveredPolicy};
use rustred::propagator::presentation::{PresentationKind, Slot};
use rustred::propagator::sweep::{
    PSweepOptions, PSweepRequest, SPEC_FILE, SweepReportFile, SweepSlots, SweepSpec,
    SweepTerminalsSpec,
};
use rustred::propagator::sweep_data::{
    PSweepCacheLayout, PSweepData, SWEEP_DATA_INDEX, SealedFile, SweepBasisBox, SweepBasisFile,
    SweepDataIndex, SweepMasterBasis, SweepMastersFile, SweepRelation, sweep_cache_versions,
    write_json,
};
use rustred::reduction::{OrderedSchedulerOptions, OrderedWeightArithmetic, ReductionLimits};
use rustred::solver::tangent_sweep::{
    ExactOptions, ExactRequest, ExactSeriesOptions, reduce_exact,
};

type Sum = Vec<(IntegralKey, Coefficient)>;

fn library() -> &'static PLibrary {
    super::basis::mapped_three()
}

/// A three-loop top that the sweep takes.
fn top() -> PresentationId {
    library()
        .presentations()
        .iter()
        .filter(|p| p.loops == 3 && library().sweep_supports(p.id).is_ok())
        .find(|p| matches!(&p.kind, PresentationKind::Top { name } if name.contains("LA")))
        .map(|p| p.id)
        .expect("a three-loop ladder top")
}

/// `(a d + b) / (c d + e)`.
fn rational(a: i64, b: i64, c: i64, e: i64) -> Coefficient {
    let context = library().coefficient_context();
    let limits = ExactAlgebraLimits::default();
    let d = context.parameter("d").unwrap();
    let linear = |a: i64, b: i64| {
        let product = context.try_mul(&context.integer(a), &d, limits).unwrap();
        context
            .try_add(&product, &context.integer(b), limits)
            .unwrap()
    };
    context
        .try_div(&linear(a, b), &linear(c, e), limits)
        .unwrap()
}

/// The lines of the top and its last ISP.
fn lines_and_isp(presentation: PresentationId) -> (Vec<usize>, usize) {
    let slots = &library().presentation(presentation).slots;
    let lines = (0..slots.len())
        .filter(|&slot| matches!(slots[slot], Slot::Line(_)))
        .collect();
    (lines, slots.len() - 1)
}

/// A key: all lines at one, `dots` and `missing` by position among the lines,
/// `numerators` by slot.
fn key(
    presentation: PresentationId,
    dots: &[(usize, i64)],
    missing: &[usize],
    numerators: &[(usize, i64)],
) -> IntegralKey {
    let (lines, _) = lines_and_isp(presentation);
    let mut powers = vec![0i64; library().presentation(presentation).slots.len()];
    for &line in &lines {
        powers[line] = 1;
    }
    for &(line, power) in dots {
        powers[lines[line]] = power;
    }
    for &line in missing {
        powers[lines[line]] = 0;
    }
    for &(slot, power) in numerators {
        powers[slot] = -power;
    }
    IntegralKey::try_new(powers).unwrap()
}

/// The keys of the stored sums.
fn keys(presentation: PresentationId) -> Vec<IntegralKey> {
    let (lines, isp) = lines_and_isp(presentation);
    vec![
        key(presentation, &[(0, 2)], &[], &[(isp, 1)]),
        key(presentation, &[], &[], &[(isp, 2)]),
        key(presentation, &[(2, 2)], &[1], &[(lines[1], 1)]),
        key(presentation, &[], &[], &[]),
    ]
}

/// The sums the data store a result of.
fn stored_sums(presentation: PresentationId) -> Vec<Sum> {
    let keys = keys(presentation);
    vec![
        vec![
            (keys[0].clone(), rational(1, -3, 2, -7)),
            (keys[1].clone(), rational(0, 1, 0, 1)),
            (keys[2].clone(), rational(2, 1, 1, -4)),
        ],
        vec![(keys[3].clone(), rational(1, 0, 0, 1))],
    ]
}

/// Other weights on the same keys, in one sum: another digest, the same raw
/// terminals.
fn new_sums(presentation: PresentationId) -> Vec<Sum> {
    let keys = keys(presentation);
    vec![vec![
        (keys[0].clone(), rational(3, 1, 1, -5)),
        (keys[1].clone(), rational(1, -2, 0, 7)),
        (keys[2].clone(), rational(0, -2, 1, 3)),
        (keys[3].clone(), rational(1, 1, 0, 1)),
    ]]
}

fn scratch(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("p-sweep-data-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn rows(
    library: &PLibrary,
    presentation: PresentationId,
    terminals: &[IntegralKey],
) -> Vec<(IntegralKey, PReduction)> {
    terminals
        .iter()
        .map(|terminal| {
            let reduction = library
                .reduce(PReductionRequest {
                    inputs: vec![(
                        presentation,
                        terminal.clone(),
                        library.coefficient_context().one(),
                    )],
                    arithmetic: OrderedWeightArithmetic::Exact,
                    scheduler: OrderedSchedulerOptions::default(),
                    step_cache: None,
                    uncovered: PUncoveredPolicy::Retain,
                    onto_masters: true,
                    limits: ReductionLimits::default(),
                    inspector: None,
                })
                .unwrap();
            (terminal.clone(), reduction)
        })
        .collect()
}

struct Made {
    directory: PathBuf,
    presentation: PresentationId,
    family: String,
    digest: String,
    /// The lines of the top of the stored sums.
    top: Vec<usize>,
    terminals: Vec<IntegralKey>,
    /// The sweep of the stored sums without data.
    inline: Vec<PReduction>,
}

/// A directory of data made from an exact reduction of the stored sums: its
/// terminals as the basis, their rows through the tables, the result.
fn made() -> &'static Made {
    static MADE: OnceLock<Made> = OnceLock::new();
    MADE.get_or_init(|| {
        let presentation = top();
        let p = library().presentation(presentation);
        let family = p.family.name().to_owned();
        let sums = stored_sums(presentation);
        let options = PSweepOptions {
            workers: 4,
            ..PSweepOptions::default()
        };
        let request = PSweepRequest {
            presentation,
            rhs: &sums,
            options,
        };
        let inline = library().sweep_reduce(&request).unwrap();
        let digest = library().sweep_digest(&request).unwrap();
        let top: Vec<usize> = {
            let mut lines: Vec<usize> = sums
                .iter()
                .flatten()
                .flat_map(|(key, _)| {
                    key.powers()
                        .iter()
                        .enumerate()
                        .filter(|(_, power)| **power > 0)
                        .map(|(slot, _)| slot)
                        .collect::<Vec<_>>()
                })
                .collect();
            lines.sort();
            lines.dedup();
            lines
        };
        let exact = ExactRequest::new(p.family.clone(), top.clone(), sums.clone());
        assert_eq!(exact.digest().unwrap(), digest);
        let reduction = reduce_exact(
            &exact,
            &ExactOptions {
                workers: 4,
                ..ExactOptions::default()
            },
        )
        .unwrap();
        let directory = scratch("made");
        let own = directory.join(&family);
        std::fs::create_dir_all(own.join("results")).unwrap();
        let (lines, _) = lines_and_isp(presentation);
        let basis = SweepBasisFile::new(
            SweepSlots::of(p),
            lines.clone(),
            SweepBasisBox {
                dotted: vec![(lines[0], 2), (lines[2], 2)],
                rank_and_pinched: 3,
            },
            reduction
                .terminals
                .iter()
                .map(|key| key.powers().to_vec())
                .collect(),
            Vec::new(),
        )
        .unwrap();
        write_json(&own.join("basis.json"), &basis).unwrap();
        let masters = SweepMastersFile::of(
            library(),
            &family,
            &rows(library(), presentation, &reduction.terminals),
        )
        .unwrap();
        write_json(&own.join("masters.json"), &masters).unwrap();
        let labels: Vec<String> = (0..sums.len()).map(|index| index.to_string()).collect();
        let report = SweepReportFile::done(&reduction, "stored", &labels);
        // Every value of the fixture's result is certified.
        assert_eq!(report.uncertified(), Some(0));
        write_json(
            &own.join("results").join(format!("{}.json", &digest[..16])),
            &report,
        )
        .unwrap();
        let index = SweepDataIndex::build(&directory, &library().identity()).unwrap();
        assert_eq!(index.families.len(), 1);
        assert_eq!(index.results.len(), 1);
        write_json(&directory.join(SWEEP_DATA_INDEX), &index).unwrap();
        Made {
            directory,
            presentation,
            family,
            digest,
            top,
            terminals: reduction.terminals,
            inline,
        }
    })
}

fn terms(list: &[PReduction]) -> Vec<Vec<rustred::propagator::library::PTerm>> {
    list.iter()
        .map(|reduction| reduction.terms.clone())
        .collect()
}

fn with_data(data: &Arc<PSweepData>) -> PSweepOptions {
    PSweepOptions {
        workers: 4,
        data: Some(data.clone()),
        ..PSweepOptions::default()
    }
}

#[test]
fn a_stored_result_is_used_and_equals_the_sweep() {
    let made = made();
    let data = Arc::new(PSweepData::open(&made.directory).unwrap());
    assert!(data.verify(Some(library())).unwrap() >= 3);
    let sums = stored_sums(made.presentation);
    let request = PSweepRequest {
        presentation: made.presentation,
        rhs: &sums,
        options: with_data(&data),
    };
    let started = std::time::Instant::now();
    let stored = library().sweep_reduce(&request).unwrap();
    // A stored result costs nothing: a limit does not refuse it.
    let limited = library()
        .sweep_reduce(&PSweepRequest {
            options: PSweepOptions {
                core_hour_limit: Some(0.0),
                ..with_data(&data)
            },
            ..request
        })
        .unwrap();
    assert_eq!(terms(&limited), terms(&made.inline));
    assert_eq!(terms(&stored), terms(&made.inline));
    let statistics = data.statistics();
    assert_eq!(statistics.results, 2);
    assert_eq!(statistics.rows, 2 * made.terminals.len());
    println!(
        "stored result of {}: {} terminals, {:.3} s",
        made.digest,
        made.terminals.len(),
        started.elapsed().as_secs_f64()
    );
}

#[test]
fn a_new_sum_is_reduced_onto_the_stored_basis() {
    let made = made();
    let data = Arc::new(PSweepData::open(&made.directory).unwrap());
    let sums = new_sums(made.presentation);
    let plain = library()
        .sweep_reduce(&PSweepRequest {
            presentation: made.presentation,
            rhs: &sums,
            options: PSweepOptions {
                workers: 4,
                ..PSweepOptions::default()
            },
        })
        .unwrap();
    let work = scratch("fixed");
    let request = PSweepRequest {
        presentation: made.presentation,
        rhs: &sums,
        options: PSweepOptions {
            directory: Some(work.clone()),
            ..with_data(&data)
        },
    };
    let digest = library().sweep_digest(&request).unwrap();
    assert_ne!(digest, made.digest);
    let swept = library().sweep_reduce(&request).unwrap();
    assert_eq!(terms(&swept), terms(&plain));
    let statistics = data.statistics();
    assert_eq!(
        (statistics.results, statistics.bases, statistics.fallbacks),
        (0, 1, 0)
    );
    assert_eq!(statistics.rows, made.terminals.len());
    // The plan was made on the stored terminals, not by the driver's choice.
    let plan = work.join(&digest[..16]).join("plan.json");
    assert!(plan.is_file(), "{}", plan.display());
    assert!(!work.join(format!("{}-automatic", &digest[..16])).exists());
}

#[test]
fn keys_outside_the_box_of_a_basis_take_the_drivers_choice() {
    let made = made();
    let data = PSweepData::open(&made.directory).unwrap();
    let p = library().presentation(made.presentation);
    let outside = vec![vec![(
        key(made.presentation, &[(0, 3)], &[], &[]),
        rational(0, 1, 0, 1),
    )]];
    let (lines, _) = lines_and_isp(made.presentation);
    let request = ExactRequest::new(p.family.clone(), lines.clone(), outside);
    assert!(
        data.fixed_terminals(library(), made.presentation, &request)
            .unwrap()
            .is_none()
    );
    let inside = ExactRequest::new(p.family.clone(), lines, new_sums(made.presentation));
    assert_eq!(
        data.fixed_terminals(library(), made.presentation, &inside)
            .unwrap(),
        Some(made.terminals.clone())
    );
}

/// Of two bases whose box holds a request, the one with fewer terminals is
/// used (a later basis that writes a terminal through a relation supersedes
/// the earlier one); the result stays on the basis it names.
#[test]
fn the_basis_with_the_fewest_terminals_is_used() {
    let made = made();
    let directory = scratch("two-bases");
    copy_tree(&made.directory, &directory);
    let first: SweepBasisFile = read(&directory.join(&made.family).join("basis.json"));
    let mut terminals = first.terminals.clone();
    let dropped = terminals.pop().unwrap();
    let smaller = SweepBasisFile::new(
        first.family.clone(),
        first.top.clone(),
        first.bounds.clone(),
        terminals,
        first
            .relations
            .iter()
            .cloned()
            .chain([SweepRelation {
                dropped,
                terms: vec![(0, "1".into(), "1".into())],
            }])
            .collect(),
    )
    .unwrap();
    write_json(&directory.join(&made.family).join("basis-2.json"), &smaller).unwrap();
    let index = SweepDataIndex::build(&directory, &library().identity()).unwrap();
    write_json(&directory.join(SWEEP_DATA_INDEX), &index).unwrap();
    let data = PSweepData::open(&directory).unwrap();
    assert_eq!(data.bases(library(), made.presentation).unwrap().len(), 2);
    let p = library().presentation(made.presentation);
    let (lines, _) = lines_and_isp(made.presentation);
    let inside = ExactRequest::new(p.family.clone(), lines, new_sums(made.presentation));
    assert_eq!(
        data.fixed_terminals(library(), made.presentation, &inside)
            .unwrap(),
        Some(made.terminals[..made.terminals.len() - 1].to_vec())
    );
    // The stored result is still found, on the first basis.
    let (terminals, _) = data
        .result(library(), made.presentation, &made.digest, false)
        .unwrap()
        .unwrap();
    assert_eq!(terminals, made.terminals);
}

/// Without the first basis, `add-result` writes the result through the
/// relation of the smaller basis: the dropped terminal's coefficient goes,
/// times the relation's, onto the terminal it names.
#[test]
fn a_result_is_written_onto_a_basis_that_drops_its_terminals() {
    let made = made();
    let directory = scratch("express-onto");
    copy_tree(&made.directory, &directory);
    let own = directory.join(&made.family);
    let first: SweepBasisFile = read(&own.join("basis.json"));
    let mut terminals = first.terminals.clone();
    let dropped = terminals.pop().unwrap();
    let smaller = SweepBasisFile::new(
        first.family.clone(),
        first.top.clone(),
        first.bounds.clone(),
        terminals.clone(),
        vec![SweepRelation {
            dropped,
            terms: vec![(0, "2*d".into(), "1".into())],
        }],
    )
    .unwrap();
    std::fs::remove_file(own.join("basis.json")).unwrap();
    write_json(&own.join("basis-2.json"), &smaller).unwrap();
    let results = own.join("results");
    let original = std::fs::read_dir(&results)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let report: SweepReportFile = read(&original);
    let copy = directory.join("result.json");
    std::fs::rename(&original, &copy).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rustred"))
        .args(["tangent-sweep-data", "add-result", "--data"])
        .arg(&directory)
        .arg("--result")
        .arg(&copy)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let filed: SweepReportFile = read(&original);
    assert_eq!(filed.terminals, terminals);
    assert_eq!(filed.statistics["expressed_onto"], smaller.digest.as_str());
    let context = library().coefficient_context();
    let limits = ExactAlgebraLimits::default();
    let value = |(numerator, denominator): &(String, String)| {
        let part = |text: &str| {
            rustred::propagator::basis::parse_coefficient(context, text, limits).unwrap()
        };
        context
            .try_div(&part(numerator), &part(denominator), limits)
            .unwrap()
    };
    let d = context.parameter("d").unwrap();
    let two_d = context.try_mul(&context.integer(2), &d, limits).unwrap();
    for (old, new) in report.sums.iter().zip(&filed.sums) {
        let last = value(old.coefficients.last().unwrap());
        let moved = context.try_mul(&last, &two_d, limits).unwrap();
        let expected = context
            .try_add(&value(&old.coefficients[0]), &moved, limits)
            .unwrap();
        let difference = context
            .try_sub(&value(&new.coefficients[0]), &expected, limits)
            .unwrap();
        assert!(difference.is_zero(), "{}", new.label);
        for (index, coefficient) in new.coefficients.iter().enumerate().skip(1) {
            let difference = context
                .try_sub(
                    &value(coefficient),
                    &value(&old.coefficients[index]),
                    limits,
                )
                .unwrap();
            assert!(difference.is_zero(), "{} {index}", new.label);
        }
    }
}

/// The digest does not see the order of the sums: a stored result whose sums
/// are not labelled in the order of the demand is refused, by the reader and
/// by `add-result`.
#[test]
fn a_stored_result_with_its_sums_out_of_order_is_refused() {
    let made = made();
    let directory = scratch("sum-order");
    copy_tree(&made.directory, &directory);
    let results = directory.join(&made.family).join("results");
    let path = std::fs::read_dir(&results)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut report: SweepReportFile = read(&path);
    assert!(report.sums.len() > 1, "the stored result needs two sums");
    report.sums.reverse();
    write_json(&path, &report).unwrap();
    let data = PSweepData::open(&directory).unwrap();
    let error = data
        .result(library(), made.presentation, &made.digest, false)
        .unwrap_err();
    assert!(error.to_string().contains("not in the order"), "{error}");
    let output = Command::new(env!("CARGO_BIN_EXE_rustred"))
        .args(["tangent-sweep-data", "add-result", "--data"])
        .arg(&directory)
        .arg("--result")
        .arg(&path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{output:?}");
}

/// A stored result that does not record every value as certified is refused (an error,
/// not a sweep in its place) unless the request accepts it; `verify` and the command,
/// which check integrity, not policy, are unchanged.
#[test]
fn an_uncertified_stored_result_is_refused_unless_accepted() {
    let made = made();
    let directory = scratch("uncertified");
    copy_tree(&made.directory, &directory);
    let results = directory.join(&made.family).join("results");
    let path = std::fs::read_dir(&results)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut report: SweepReportFile = read(&path);
    report.statistics["certified"] = 0.into();
    write_json(&path, &report).unwrap();
    let data = Arc::new(PSweepData::open(&directory).unwrap());
    let sums = stored_sums(made.presentation);
    let cache = scratch("uncertified-cache");
    let request = |options: PSweepOptions| PSweepRequest {
        presentation: made.presentation,
        rhs: &sums,
        options: PSweepOptions {
            cache: Some(cache.clone()),
            ..options
        },
    };
    let refused = library().sweep_reduce(&request(with_data(&data)));
    let error = refused.expect_err("an uncertified result is refused");
    assert!(
        error.to_string().contains("not every value certified"),
        "{error}"
    );
    // Refused, not swept: no request directory was made.
    let requests = walk(&cache)
        .into_iter()
        .filter(|path| path.ends_with("requests"));
    assert_eq!(requests.count(), 0);
    let accepted = PSweepOptions {
        accept_uncertified: true,
        ..with_data(&data)
    };
    let used = library().sweep_reduce(&request(accepted)).unwrap();
    assert_eq!(terms(&used), terms(&made.inline));
    // Unchanged: verify and the command.
    assert!(data.verify(Some(library())).is_ok());
    let output = Command::new(env!("CARGO_BIN_EXE_rustred"))
        .args(["tangent-sweep-data", "verify", "--data"])
        .arg(&directory)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

/// T6: a result of the series mode (`ExactOptions::series`) in place of the stored
/// one. With a certificate its series sweeps count as certified (through the certified
/// scalar values that check every image and the lifted functions), so stored data
/// takes it without `accept_uncertified`, and it is the scalar result; without a
/// certificate it is refused unless the request accepts uncertified values.
#[test]
fn a_series_result_is_used_only_when_certified() {
    let made = made();
    let p = library().presentation(made.presentation);
    let sums = stored_sums(made.presentation);
    let labels: Vec<String> = (0..sums.len()).map(|index| index.to_string()).collect();
    let exact = ExactRequest::new(p.family.clone(), made.top.clone(), sums.clone());
    let stored = PSweepData::open(&made.directory)
        .unwrap()
        .result(library(), made.presentation, &made.digest, false)
        .unwrap()
        .unwrap();
    for certificate in [true, false] {
        let defaults = ExactOptions::default();
        let options = ExactOptions {
            workers: 4,
            series: Some(ExactSeriesOptions::default()),
            certificate: if certificate {
                defaults.certificate
            } else {
                None
            },
            ..defaults
        };
        let reduction = reduce_exact(&exact, &options).unwrap();
        assert!(reduction.report.series.is_some());
        let report = SweepReportFile::done(&reduction, "stored", &labels);
        let directory = scratch(if certificate {
            "series-certified"
        } else {
            "series-uncertified"
        });
        copy_tree(&made.directory, &directory);
        let results = directory.join(&made.family).join("results");
        let path = std::fs::read_dir(&results)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        write_json(&path, &report).unwrap();
        let data = PSweepData::open(&directory).unwrap();
        let found = data.result(library(), made.presentation, &made.digest, false);
        if certificate {
            assert_eq!(report.uncertified(), Some(0));
            assert_eq!(found.unwrap().unwrap(), stored);
        } else {
            assert_eq!(report.uncertified(), Some(reduction.report.values));
            let error = found.expect_err("an uncertified series result is refused");
            assert!(
                error.to_string().contains("not every value certified"),
                "{error}"
            );
            let accepted = data
                .result(library(), made.presentation, &made.digest, true)
                .unwrap();
            assert_eq!(accepted.unwrap(), stored);
        }
    }
}

/// Every path below a directory.
fn walk(directory: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            paths.extend(walk(&path));
        }
        paths.push(path);
    }
    paths
}

#[test]
fn rows_of_another_library_are_not_used() {
    let made = made();
    let directory = scratch("foreign");
    let own = directory.join(&made.family);
    copy_tree(&made.directory.join(&made.family), &own);
    let path = own.join("masters.json");
    let mut masters: SweepMastersFile = read(&path);
    masters.library = "p-library:scope=1-3:another".into();
    write_json(&path, &masters.seal().unwrap()).unwrap();
    // The index of the other library: its rows are ignored, the result and the
    // basis do not depend on the library.
    let index = SweepDataIndex::build(&directory, "p-library:scope=1-3:another").unwrap();
    write_json(&directory.join(SWEEP_DATA_INDEX), &index).unwrap();
    let data = Arc::new(PSweepData::open(&directory).unwrap());
    assert!(
        data.masters(library(), made.presentation)
            .unwrap()
            .is_none()
    );
    let sums = stored_sums(made.presentation);
    let stored = library()
        .sweep_reduce(&PSweepRequest {
            presentation: made.presentation,
            rhs: &sums,
            options: with_data(&data),
        })
        .unwrap();
    assert_eq!(terms(&stored), terms(&made.inline));
    let statistics = data.statistics();
    assert_eq!((statistics.results, statistics.rows), (1, 0));
    assert!(data.verify(Some(library())).is_err());
}

#[test]
fn damaged_files_are_refused() {
    let made = made();
    // A changed coefficient without a new digest.
    let directory = scratch("damaged");
    copy_tree(&made.directory, &directory);
    let path = directory.join(&made.family).join("masters.json");
    let mut masters: SweepMastersFile = read(&path);
    let term = masters
        .rows
        .iter_mut()
        .flat_map(|row| row.terms.iter_mut())
        .next()
        .unwrap();
    term.coefficient = format!("({})+1", term.coefficient);
    write_json(&path, &masters).unwrap();
    let data = PSweepData::open(&directory).unwrap();
    let error = data.masters(library(), made.presentation).unwrap_err();
    assert!(error.to_string().contains("digest"), "{error}");
    // The same change with a new digest is not the file the index names.
    write_json(&path, &masters.clone().seal().unwrap()).unwrap();
    let data = PSweepData::open(&directory).unwrap();
    assert!(data.masters(library(), made.presentation).is_err());
    // A result of another demand under the stored digest.
    let result = std::fs::read_dir(directory.join(&made.family).join("results"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut report: SweepReportFile = read(&result);
    report.digest = "0".repeat(64);
    write_json(&result, &report).unwrap();
    let data = PSweepData::open(&directory).unwrap();
    assert!(
        data.result(library(), made.presentation, &made.digest, false)
            .is_err()
    );
    // A file the index lists is missing.
    std::fs::remove_file(&result).unwrap();
    assert!(PSweepData::open(&directory).is_err());
}

#[test]
fn the_cache_keeps_structures_and_plans() {
    let made = made();
    let cache = scratch("cache");
    let sums = new_sums(made.presentation);
    let options = PSweepOptions {
        workers: 4,
        cache: Some(cache.clone()),
        ..PSweepOptions::default()
    };
    let request = PSweepRequest {
        presentation: made.presentation,
        rhs: &sums,
        options: options.clone(),
    };
    let first = library().sweep_reduce(&request).unwrap();
    let layout = PSweepCacheLayout::new(
        &cache,
        &SweepSlots::of(library().presentation(made.presentation)),
    )
    .unwrap();
    assert!(
        layout
            .family
            .starts_with(cache.join(sweep_cache_versions()))
    );
    let structures = std::fs::read_dir(&layout.structures).unwrap().count();
    assert!(structures > 0);
    let digest = library().sweep_digest(&request).unwrap();
    let own = layout.request(&digest, false);
    assert!(own.join("plan.json").is_file());
    // The fields of the call are gone.
    let left: Vec<_> = std::fs::read_dir(&own)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("fields-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    // Another request of the family replays the structures; the same request
    // reads its plan and points.
    let stored = stored_sums(made.presentation);
    let other = library()
        .sweep_reduce(&PSweepRequest {
            presentation: made.presentation,
            rhs: &stored,
            options: options.clone(),
        })
        .unwrap();
    assert_eq!(terms(&other), terms(&made.inline));
    let again = library().sweep_reduce(&request).unwrap();
    assert_eq!(terms(&again), terms(&first));
    // The directories of earlier layouts (of other versions in the name, or of another
    // format) are read and not written: the structures moved there are replayed, and
    // nothing is learned again.
    let name = layout.family.file_name().unwrap().to_owned();
    let earlier = cache.join("v4.1.1.1").join(&name);
    std::fs::create_dir_all(earlier.parent().unwrap()).unwrap();
    std::fs::rename(&layout.family, &earlier).unwrap();
    // (This library has no content digest, so the terminal step kept no rows: a file
    // of rows of the earlier layout is planted.)
    let rows_file = "masters-0123456789abcdef.jsonl";
    let rows_text = "rows of an earlier layout\n";
    std::fs::create_dir_all(earlier.join("masters")).unwrap();
    std::fs::write(earlier.join("masters").join(rows_file), rows_text).unwrap();
    let other_format = cache.join("f1").join(&name).join("structures");
    std::fs::create_dir_all(&other_format).unwrap();
    let moved = PSweepCacheLayout::new(
        &cache,
        &SweepSlots::of(library().presentation(made.presentation)),
    )
    .unwrap();
    assert_eq!(moved.older, vec![earlier.join("structures"), other_format]);
    let read = library().sweep_reduce(&request).unwrap();
    assert_eq!(terms(&read), terms(&first));
    let count = |dir: &Path| std::fs::read_dir(dir).map_or(0, |dir| dir.count());
    assert_eq!(count(&moved.structures), 0);
    // The rows of the terminal step and the plan and points of the request were
    // taken over from the earlier layout, not made again; it is left as it was.
    let copied = std::fs::read_to_string(moved.masters.join(rows_file)).unwrap();
    assert_eq!(copied, rows_text);
    assert_eq!(count(&moved.masters), count(&earlier.join("masters")));
    let earlier_request = earlier.join("requests").join(&digest[..16]);
    let plan = |dir: &Path| std::fs::read(dir.join("plan.json")).unwrap();
    assert_eq!(plan(&moved.request(&digest, false)), plan(&earlier_request));
    // (Files of points only: a writer leaves the lock file beside its file.)
    let points = |dir: &Path| {
        let entries = std::fs::read_dir(dir.join("points")).unwrap();
        let paths = entries.filter_map(|entry| Some(entry.ok()?.path()));
        paths
            .filter(|path| path.extension().is_some_and(|ext| ext == "points"))
            .count()
    };
    assert!(points(&earlier_request) > 0);
    assert_eq!(
        points(&moved.request(&digest, false)),
        points(&earlier_request)
    );
}

#[test]
fn packages_carry_the_stored_terminals() {
    let made = made();
    let data = Arc::new(PSweepData::open(&made.directory).unwrap());
    let sums = new_sums(made.presentation);
    let directory = scratch("package");
    library()
        .sweep_write(
            &PSweepRequest {
                presentation: made.presentation,
                rhs: &sums,
                options: with_data(&data),
            },
            &directory,
            "with data",
        )
        .unwrap();
    let spec: SweepSpec = read(&directory.join(SPEC_FILE));
    let expected: Vec<Vec<i64>> = made
        .terminals
        .iter()
        .map(|key| key.powers().to_vec())
        .collect();
    assert_eq!(spec.terminals, SweepTerminalsSpec::Fixed(expected));
}

#[test]
fn a_basis_expresses_its_dropped_terminals() {
    let context = library().coefficient_context();
    let p = library().presentation(top());
    let t = |last: i64| {
        let mut powers = vec![0i64; p.slots.len()];
        powers[0] = 1;
        powers[1] = 1;
        powers[p.slots.len() - 1] = last;
        powers
    };
    let basis = SweepBasisFile::new(
        SweepSlots::of(p),
        vec![0, 1],
        SweepBasisBox {
            dotted: Vec::new(),
            rank_and_pinched: 4,
        },
        vec![t(0), t(-1)],
        vec![SweepRelation {
            dropped: t(-2),
            terms: vec![(0, "2".into(), "1".into()), (1, "d-3".into(), "1".into())],
        }],
    )
    .unwrap();
    let one = context.one();
    let sums = basis
        .express(context, &[t(-2), t(0)], &[vec![one.clone(), one.clone()]])
        .unwrap();
    assert_eq!(sums[0][0], context.integer(3));
    assert_eq!(sums[0][1], rational(1, -3, 0, 1));
    assert!(
        basis
            .express(context, &[t(-3)], &[vec![one.clone()]])
            .is_err()
    );
    // A changed relation is not the sealed content.
    let mut changed = basis.clone();
    changed.relations[0].terms[0].1 = "3".into();
    assert!(changed.check().is_err());
    // The basis elements of a masters row as they are written.
    let text = serde_json::to_string(&vec![
        SweepMasterBasis::Unit,
        SweepMasterBasis::Master("no".into()),
        SweepMasterBasis::Residual {
            id: 3,
            node: "T1".into(),
            key: vec![1, 0],
        },
    ])
    .unwrap();
    assert_eq!(
        text,
        r#"["unit",{"master":"no"},{"residual":{"id":3,"node":"T1","key":[1,0]}}]"#
    );
}

#[test]
fn the_command_writes_and_checks_the_files() {
    let made = made();
    let directory = scratch("command");
    copy_tree(&made.directory, &directory);
    let rustred = |arguments: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_rustred"))
            .arg("tangent-sweep-data")
            .args(arguments)
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let data = directory.to_str().unwrap();
    let (code, out, err) = rustred(&["index", "--data", data, "--identity", &library().identity()]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(
        read::<SweepDataIndex>(&directory.join(SWEEP_DATA_INDEX)),
        read::<SweepDataIndex>(&made.directory.join(SWEEP_DATA_INDEX))
    );
    let (code, out, err) = rustred(&["verify", "--data", data]);
    assert_eq!(code, Some(0), "{out}{err}");
    // seal: an unsealed basis gets its digest; a bad coefficient is refused.
    let basis_path = directory.join(&made.family).join("basis.json");
    let mut basis: SweepBasisFile = read(&basis_path);
    let sealed = basis.digest.clone();
    basis.digest = "anything".into();
    let unsealed = directory.join("unsealed.json");
    write_json(&unsealed, &basis).unwrap();
    let resealed = directory.join("resealed.json");
    let (code, out, err) = rustred(&[
        "seal",
        "--input",
        unsealed.to_str().unwrap(),
        "--output",
        resealed.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(read::<SweepBasisFile>(&resealed).digest, sealed);
    basis.relations.push(SweepRelation {
        dropped: vec![9; basis.family.slots.len()],
        terms: vec![(0, "d/".into(), "1".into())],
    });
    write_json(&unsealed, &basis).unwrap();
    let (code, ..) = rustred(&[
        "seal",
        "--input",
        unsealed.to_str().unwrap(),
        "--output",
        resealed.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(4));
    // add-result: a result whose terminals are not those of a basis.
    let mut report: SweepReportFile = read(
        &std::fs::read_dir(directory.join(&made.family).join("results"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path(),
    );
    report.terminals.pop();
    let foreign = directory.join("foreign-result.json");
    write_json(&foreign, &report).unwrap();
    let (code, ..) = rustred(&[
        "add-result",
        "--data",
        data,
        "--result",
        foreign.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(4));
}

/// A data directory of the fixture without its stored result, the basis in its order or
/// reversed.
fn data_with_basis(name: &str, reversed: bool) -> Arc<PSweepData> {
    let made = made();
    let directory = scratch(name);
    copy_tree(&made.directory, &directory);
    let own = directory.join(&made.family);
    std::fs::remove_dir_all(own.join("results")).unwrap();
    if reversed {
        let first: SweepBasisFile = read(&own.join("basis.json"));
        let mut terminals = first.terminals.clone();
        assert!(terminals.len() > 1, "the basis needs two terminals");
        terminals.reverse();
        let basis = SweepBasisFile::new(
            first.family.clone(),
            first.top.clone(),
            first.bounds.clone(),
            terminals,
            first.relations.clone(),
        )
        .unwrap();
        write_json(&own.join("basis.json"), &basis).unwrap();
    }
    let index = SweepDataIndex::build(&directory, &library().identity()).unwrap();
    write_json(&directory.join(SWEEP_DATA_INDEX), &index).unwrap();
    Arc::new(PSweepData::open(&directory).unwrap())
}

/// The plan and the names in the directory of a request.
fn request_state(directory: &Path) -> (Vec<u8>, Vec<String>) {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    (std::fs::read(directory.join("plan.json")).unwrap(), names)
}

/// A request already planned in its directory on other terminals than a stored basis
/// asks for (planned before the data arrived, or on an earlier basis) keeps that plan
/// and its points, counted as a fallback, instead of being refused; nothing in the
/// directory is moved. Limit: the fixture changes only the ORDER of the terminals; a
/// production case has another SET (the same code path: the plan's check compares the
/// lists of powers).
#[test]
fn a_request_planned_on_other_terminals_keeps_its_plan() {
    let made = made();
    let sums = stored_sums(made.presentation);
    let slots = SweepSlots::of(library().presentation(made.presentation));
    let reduce = |options: PSweepOptions| {
        library().sweep_reduce(&PSweepRequest {
            presentation: made.presentation,
            rhs: &sums,
            options,
        })
    };
    let plain = |where_: PSweepOptions| {
        reduce(PSweepOptions {
            workers: 4,
            ..where_
        })
        .unwrap()
    };
    // T1, through the lasting cache: planned without data, then a basis in another order.
    let root = scratch("other-terminals-cache");
    let cache = |options: PSweepOptions| PSweepOptions {
        cache: Some(root.clone()),
        ..options
    };
    let first = plain(cache(PSweepOptions::default()));
    let layout = PSweepCacheLayout::new(&root, &slots).unwrap();
    let own = layout.request(&made.digest, false);
    let before = request_state(&own);
    let reversed = data_with_basis("other-terminals-reversed", true);
    let kept = reduce(cache(with_data(&reversed))).unwrap();
    assert_eq!(terms(&kept), terms(&first));
    let statistics = reversed.statistics();
    assert_eq!(
        (statistics.results, statistics.bases, statistics.fallbacks),
        (0, 1, 1)
    );
    assert_eq!(request_state(&own), before);
    assert!(!layout.request(&made.digest, true).exists());
    // T1-dir, the same in a directory of the request instead of the cache.
    let work = scratch("other-terminals-dir");
    let in_dir = |options: PSweepOptions| PSweepOptions {
        directory: Some(work.clone()),
        ..options
    };
    let first = plain(in_dir(PSweepOptions::default()));
    let own = work.join(&made.digest[..16]);
    let before = request_state(&own);
    let reversed = data_with_basis("other-terminals-reversed-dir", true);
    let kept = reduce(in_dir(with_data(&reversed))).unwrap();
    assert_eq!(terms(&kept), terms(&first));
    assert_eq!(reversed.statistics().fallbacks, 1);
    assert_eq!(request_state(&own), before);
    // T2, basis A, then basis B, on one cache.
    let root = scratch("other-terminals-two-bases");
    let cache = |options: PSweepOptions| PSweepOptions {
        cache: Some(root.clone()),
        ..options
    };
    let in_order = data_with_basis("other-terminals-a", false);
    let first = reduce(cache(with_data(&in_order))).unwrap();
    assert_eq!(in_order.statistics().fallbacks, 0);
    let layout = PSweepCacheLayout::new(&root, &slots).unwrap();
    let own = layout.request(&made.digest, false);
    let before = request_state(&own);
    let reversed = data_with_basis("other-terminals-b", true);
    let kept = reduce(cache(with_data(&reversed))).unwrap();
    assert_eq!(terms(&kept), terms(&first));
    assert_eq!(reversed.statistics().fallbacks, 1);
    assert_eq!(request_state(&own), before);
}

/// REGRESSION ONLY (it holds without the fix as well): a request without data twice, and
/// on the matching basis twice, takes the same path: no fallback, the same plan and files.
#[test]
fn requests_on_their_own_terminals_are_unchanged() {
    let made = made();
    let sums = stored_sums(made.presentation);
    let slots = SweepSlots::of(library().presentation(made.presentation));
    let root = scratch("own-terminals");
    let run = |data: Option<&Arc<PSweepData>>| {
        let options = match data {
            Some(data) => with_data(data),
            None => PSweepOptions {
                workers: 4,
                ..PSweepOptions::default()
            },
        };
        library()
            .sweep_reduce(&PSweepRequest {
                presentation: made.presentation,
                rhs: &sums,
                options: PSweepOptions {
                    cache: Some(root.clone()),
                    ..options
                },
            })
            .unwrap()
    };
    let own = PSweepCacheLayout::new(&root, &slots)
        .unwrap()
        .request(&made.digest, false);
    let first = run(None);
    let state = request_state(&own);
    assert_eq!(terms(&run(None)), terms(&first));
    assert_eq!(request_state(&own), state);
    let root_basis = scratch("own-terminals-basis");
    let in_order = data_with_basis("own-terminals-a", false);
    let on_basis = |data: &Arc<PSweepData>| {
        library()
            .sweep_reduce(&PSweepRequest {
                presentation: made.presentation,
                rhs: &sums,
                options: PSweepOptions {
                    cache: Some(root_basis.clone()),
                    ..with_data(data)
                },
            })
            .unwrap()
    };
    let first = on_basis(&in_order);
    let own = PSweepCacheLayout::new(&root_basis, &slots)
        .unwrap()
        .request(&made.digest, false);
    let state = request_state(&own);
    assert_eq!(terms(&on_basis(&in_order)), terms(&first));
    assert_eq!(in_order.statistics().fallbacks, 0);
    assert_eq!(request_state(&own), state);
}

fn read<T: for<'de> serde::Deserialize<'de>>(path: &Path) -> T {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}
