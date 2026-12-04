//! Keys through the tangent-field sweep (`rustred::propagator::sweep`): equal to
//! the tables where those cover the keys, and the round trip of a package
//! through `rustred tangent-sweep`.
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use rustred::algebra::{Coefficient, ExactAlgebraLimits};
use rustred::family::IntegralKey;
use rustred::propagator::PresentationId;
use rustred::propagator::error::PError;
use rustred::propagator::library::{PLibrary, PReduction, PReductionRequest, PUncoveredPolicy};
use rustred::propagator::presentation::{Presentation, PresentationKind, Slot};
use rustred::propagator::sweep::{
    PSweepFailureKind, PSweepOptions, PSweepRequest, PTerminalOptions, RESULT_FILE, SPEC_FILE,
    SweepReportFile,
};
use rustred::reduction::{OrderedSchedulerOptions, OrderedWeightArithmetic, ReductionLimits};
use rustred::solver::tangent_sweep::PointRange;
use rustred_app::{TangentSweepMode, tangent_sweep};

type Sum = Vec<(IntegralKey, Coefficient)>;

fn library() -> &'static PLibrary {
    super::basis::mapped_three()
}

/// The top presentations with three loops and integer powers.
fn tops() -> Vec<(String, PresentationId)> {
    library()
        .presentations()
        .iter()
        .filter(|p| p.loops == 3 && library().sweep_supports(p.id).is_ok())
        .filter_map(|p| match &p.kind {
            PresentationKind::Top { name } => Some((name.clone(), p.id)),
            _ => None,
        })
        .collect()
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

/// Two sums of keys of a presentation: dots, numerators, subsectors.
fn sums(presentation: PresentationId) -> Vec<Sum> {
    let slots = &library().presentation(presentation).slots;
    let lines: Vec<usize> = (0..slots.len())
        .filter(|&slot| matches!(slots[slot], Slot::Line(_)))
        .collect();
    let key = |dots: &[(usize, i64)], missing: &[usize], numerators: &[(usize, i64)]| {
        let mut powers = vec![0i64; slots.len()];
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
    };
    let isp = slots.len() - 1;
    vec![
        vec![
            (key(&[(0, 2)], &[], &[(isp, 1)]), rational(1, -3, 2, -7)),
            (key(&[], &[], &[(isp, 2)]), rational(0, 1, 0, 1)),
            (
                key(&[(2, 2)], &[1], &[(lines[1], 1)]),
                rational(2, 1, 1, -4),
            ),
        ],
        vec![
            (key(&[], &[], &[(isp, 1)]), rational(1, 0, 0, 1)),
            (key(&[(3, 2)], &[], &[]), rational(0, -5, 1, -6)),
        ],
    ]
}

fn by_tables(
    library: &PLibrary,
    presentation: PresentationId,
    sum: &Sum,
) -> Result<PReduction, PError> {
    library.reduce(PReductionRequest {
        inputs: sum
            .iter()
            .map(|(key, weight)| (presentation, key.clone(), weight.clone()))
            .collect(),
        arithmetic: OrderedWeightArithmetic::Exact,
        scheduler: OrderedSchedulerOptions::default(),
        step_cache: None,
        uncovered: PUncoveredPolicy::Reject,
        onto_masters: true,
        limits: ReductionLimits::default(),
        inspector: None,
    })
}

fn scratch(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("p-sweep-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    path
}

fn failure(result: Result<impl Sized, PError>) -> PSweepFailureKind {
    match result {
        Err(PError::Sweep(failure)) => failure.kind,
        Err(error) => panic!("{error}"),
        Ok(_) => panic!("no failure"),
    }
}

#[test]
fn sweeps_equal_the_tables_on_the_three_loop_tops() {
    let tops = tops();
    assert!(tops.len() >= 3, "{tops:?}");
    for (name, presentation) in tops {
        let rhs = sums(presentation);
        for workers in [4, 1] {
            if workers == 1 && !name.contains("NO") {
                continue;
            }
            let request = PSweepRequest {
                presentation,
                rhs: &rhs,
                options: PSweepOptions {
                    workers,
                    ..PSweepOptions::default()
                },
            };
            let swept = library().sweep_reduce(&request).unwrap();
            assert_eq!(swept.len(), rhs.len());
            for (sum, swept) in rhs.iter().zip(&swept) {
                let tables = by_tables(library(), presentation, sum).unwrap();
                assert_eq!(swept.terms, tables.terms, "{name}");
                assert_eq!(swept.dimension, tables.dimension);
                assert!(!swept.terms.is_empty());
            }
            println!("{name}, {workers} workers: {} terms", swept[0].terms.len());
        }
    }
}

/// Whether the sweep takes a presentation, and whether it then reduces what it
/// took: keys of a sector of at most `most` lines (a dot, a numerator), equal to
/// the tables. Keys whose owners this build does not have are refused at once,
/// without a sweep; keys of fewer lines may need fewer owners. `None` for refused
/// keys, else the number of terms.
fn check_presentation(library: &PLibrary, p: &Presentation, most: usize) -> Option<usize> {
    let context = library.coefficient_context();
    let key = |lines: &[usize], dotted: Option<usize>, numerator: Option<usize>| {
        let mut powers = vec![0i64; p.slots.len()];
        for &line in lines {
            powers[line] = 1;
        }
        if let Some(line) = dotted {
            powers[line] = 2;
        }
        if let Some(slot) = numerator {
            powers[slot] = -1;
        }
        IntegralKey::try_new(powers).unwrap()
    };
    let tables = |sum: &Sum| by_tables(library, p.id, sum);
    let mut own: Vec<usize> = (0..p.slots.len())
        .filter(|&slot| matches!(p.slots[slot], Slot::Line(_)))
        .collect();
    let sweep = |sum: &Sum| {
        library.sweep_reduce(&PSweepRequest {
            presentation: p.id,
            rhs: std::slice::from_ref(sum),
            options: PSweepOptions {
                workers: 1,
                ..PSweepOptions::default()
            },
        })
    };
    let takes = |keys: &[IntegralKey]| library.sweep_supports_keys(p.id, keys).is_ok();
    let shifted = p
        .slots
        .iter()
        .any(|slot| matches!(slot, Slot::Line(line) if line.eps_units > 0));
    let corner = key(&own, None, None);
    if !takes(std::slice::from_ref(&corner)) {
        let corner = vec![(corner, context.integer(1))];
        assert_eq!(
            failure(sweep(&corner)),
            PSweepFailureKind::Unsupported,
            "{p:?}"
        );
    }
    // Take lines out as long as the sector does not vanish.
    let mut position = own.len();
    while !shifted && own.len() > most && position > 0 {
        position -= 1;
        let mut fewer = own.clone();
        fewer.remove(position);
        let corner = vec![(key(&fewer, None, None), context.integer(1))];
        if tables(&corner).map_or(true, |reduced| !reduced.terms.is_empty()) {
            own = fewer;
        }
    }
    let free = (0..p.slots.len()).rfind(|slot| !own.contains(slot));
    let mut keys = vec![key(&own, None, None), key(&own, own.first().copied(), None)];
    keys.extend(free.map(|slot| key(&own, own.last().copied(), Some(slot))));
    let taken = takes(&keys);
    // What a presentation is refused for, every key of it is refused for.
    assert!(!taken || library.sweep_supports(p.id).is_ok(), "{p:?}");
    let sum: Sum = keys
        .into_iter()
        .zip(1..)
        .map(|(key, weight)| (key, context.integer(weight)))
        .collect();
    let swept = match sweep(&sum) {
        Ok(mut swept) => swept.pop().unwrap(),
        Err(PError::Sweep(failure)) if !taken && failure.kind == PSweepFailureKind::Unsupported => {
            return None;
        }
        Err(error) => panic!("{:?} ({:?}): {error}", p.id, p.kind),
    };
    let expected = tables(&sum).unwrap_or_else(|error| panic!("{:?}: {error}", p.id));
    assert_eq!(swept.terms, expected.terms, "{:?} {:?}", p.id, p.kind);
    Some(swept.terms.len())
}

/// [`check_presentation`] of all presentations, in parallel.
fn check_presentations(library: &PLibrary, loops: u8, most: usize) -> (usize, usize) {
    let list: Vec<&Presentation> = library
        .presentations()
        .iter()
        .map(|p| &**p)
        .filter(|p| p.loops >= loops)
        .collect();
    let next = AtomicUsize::new(0);
    let counts = Mutex::new((0, 0));
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(p) = list.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let found = check_presentation(library, p, most);
                    let mut counts = counts.lock().unwrap();
                    match found {
                        Some(_) => counts.0 += 1,
                        None => counts.1 += 1,
                    }
                    println!("{:?}, {} loops, {:?}: {found:?}", p.id, p.loops, p.kind);
                }
            });
        }
    });
    counts.into_inner().unwrap()
}

#[test]
fn supported_presentations_are_reduced() {
    let (taken, refused) = check_presentations(library(), 0, usize::MAX);
    println!("{taken} presentations taken, {refused} refused");
    assert!(taken > 5 && refused > 0);
}

/// The presentations of a shipped package with four and more loops, in sectors
/// of a few lines.
#[test]
#[ignore = "long; RUSTRED_P_LIBRARY names a package"]
fn shipped_presentations_are_reduced() {
    let directory = std::env::var_os("RUSTRED_P_LIBRARY").expect("RUSTRED_P_LIBRARY");
    let number = |name: &str, default: usize| {
        std::env::var(name).map_or(default, |value| value.parse().unwrap())
    };
    let library = rustred_app::propagator::load_p_library(
        rustred_app::propagator::PLibrarySource::Directory(directory.into()),
        &rustred_app::propagator::PLibraryOptions {
            verify_descent: false,
        },
    )
    .unwrap();
    let loops = number("RUSTRED_P_SWEEP_LOOPS", 4);
    let most = number("RUSTRED_P_SWEEP_LINES", loops + 2);
    let (taken, refused) = check_presentations(&library, loops as u8, most);
    println!("{taken} presentations taken, {refused} refused");
    assert!(taken > 0);
}

#[test]
fn packages_go_through_the_command_and_back() {
    let (_, presentation) = tops().into_iter().next().unwrap();
    let rhs = sums(presentation);
    let options = PSweepOptions {
        workers: 4,
        ..PSweepOptions::default()
    };
    let request = PSweepRequest {
        presentation,
        rhs: &rhs,
        options: options.clone(),
    };
    let inline = library().sweep_reduce(&request).unwrap();
    let terms = |list: &[PReduction]| list.iter().map(|r| r.terms.clone()).collect::<Vec<_>>();
    // In one go.
    let directory = scratch("package");
    assert!(
        library()
            .sweep_read(&request, &directory)
            .unwrap()
            .is_none()
    );
    let package = library()
        .sweep_write(&request, &directory, "a test")
        .unwrap();
    assert_eq!(package.digest, library().sweep_digest(&request).unwrap());
    assert!(package.estimate.core_hours > 0.0);
    assert!(
        library()
            .sweep_read(&request, &directory)
            .unwrap()
            .is_none()
    );
    let spec = directory.join(SPEC_FILE);
    let outcome = tangent_sweep(&spec, &TangentSweepMode::Estimate).unwrap();
    assert_eq!(outcome.report.status, "estimate");
    let outcome = tangent_sweep(&spec, &TangentSweepMode::Exact).unwrap();
    assert_eq!(
        (outcome.report.status.as_str(), outcome.verdict),
        ("ok", None)
    );
    assert_eq!(outcome.report.digest, package.digest);
    let read = library().sweep_read(&request, &directory).unwrap().unwrap();
    assert_eq!(terms(&read), terms(&inline));
    // The same package again is no error; another demand in its directory is,
    // and so is reading its result for another demand.
    library()
        .sweep_write(&request, &directory, "again")
        .unwrap();
    let other = vec![rhs[0].clone()];
    let turned = PSweepRequest {
        presentation,
        rhs: &other,
        options: options.clone(),
    };
    assert_eq!(
        failure(library().sweep_write(&turned, &directory, "other")),
        PSweepFailureKind::Digest
    );
    assert_eq!(
        failure(library().sweep_read(&turned, &directory)),
        PSweepFailureKind::Digest
    );
    // A changed demand is refused by the command.
    let demand = directory.join("demand.json");
    let text = std::fs::read_to_string(&demand).unwrap();
    let changed = text.replacen("\"label\": \"0\"", "\"label\": \"zero\"", 1);
    assert_ne!(changed, text);
    std::fs::write(&demand, &changed).unwrap();
    assert!(tangent_sweep(&spec, &TangentSweepMode::Estimate).is_ok());
    let broken = text.replacen("2*d", "3*d", 1);
    assert_ne!(broken, text);
    std::fs::write(&demand, broken).unwrap();
    assert!(tangent_sweep(&spec, &TangentSweepMode::Estimate).is_err());
    std::fs::remove_dir_all(&directory).unwrap();
    // In pieces.
    let directory = scratch("pieces");
    library()
        .sweep_write(&request, &directory, "pieces")
        .unwrap();
    let spec = directory.join(SPEC_FILE);
    let finish = |files: &[PathBuf]| {
        tangent_sweep(
            &spec,
            &TangentSweepMode::Finish {
                files: files.to_vec(),
            },
        )
    };
    assert!(finish(&[]).is_err(), "no plan yet");
    let plan = tangent_sweep(&spec, &TangentSweepMode::Plan).unwrap();
    assert_eq!(plan.report.status, "plan-only");
    assert!(!plan.report.terminals.is_empty());
    let mut files = Vec::new();
    for round in 0.. {
        assert!(round < 12);
        let outcome = finish(&files).unwrap();
        if outcome.verdict.is_none() {
            assert_eq!(outcome.report.status, "ok");
            break;
        }
        assert_eq!(
            (outcome.report.status.as_str(), outcome.verdict),
            ("missing-points", Some(true))
        );
        for range in outcome.report.missing {
            let file = directory.join(format!("{}.points", files.len()));
            let mode = TangentSweepMode::Points {
                range,
                file: file.clone(),
            };
            assert_eq!(tangent_sweep(&spec, &mode).unwrap().report.status, "points");
            files.push(file);
        }
    }
    let read = library().sweep_read(&request, &directory).unwrap().unwrap();
    assert_eq!(terms(&read), terms(&inline));
    // All values are certified, those of the files as well.
    let result = directory.join(RESULT_FILE);
    let text = std::fs::read_to_string(&result).unwrap();
    let mut report: SweepReportFile = serde_json::from_str(&text).unwrap();
    let statistics = &report.statistics;
    assert_eq!(statistics["certified"], statistics["values"]);
    assert!(statistics["values"].as_u64().unwrap() > 30);
    // The same sums in another order.
    report.sums.reverse();
    std::fs::write(&result, serde_json::to_string(&report).unwrap()).unwrap();
    assert_eq!(
        failure(library().sweep_read(&request, &directory)),
        PSweepFailureKind::Digest
    );
    std::fs::write(&result, text).unwrap();
    assert!(
        library()
            .sweep_read(&request, &directory)
            .unwrap()
            .is_some()
    );
    std::fs::remove_dir_all(&directory).unwrap();
}

/// A finished package that an earlier version made (the two-loop kite: spec, demand,
/// result, plan, structures): its structures are read and stay as they are, and the
/// result is the same. A plan whose terminals can be dependent is made again, any other
/// one is read, and then nothing is learned. A format that a release has written must
/// be read by every later one.
fn golden_package(name: &str, text: &str, planned_again: bool) {
    let files: std::collections::BTreeMap<String, String> = serde_json::from_str(text).unwrap();
    let dir = std::env::temp_dir().join(format!("sweep-golden-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, hex) in &files {
        let bytes: Vec<u8> = (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    let list = || -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        std::fs::read_dir(dir.join("work/structures"))
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let bytes = std::fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect()
    };
    let (structures, plan) = (list(), std::fs::read(dir.join("work/plan.json")).unwrap());
    let expected: SweepReportFile =
        serde_json::from_slice(&std::fs::read(dir.join(RESULT_FILE)).unwrap()).unwrap();
    if planned_again {
        // Where a plan is used as it is, in points and finish, one whose terminals can
        // be dependent is refused (before anything is computed or written).
        let file = dir.join("points-refused.jsonl");
        let range = PointRange {
            prime_index: 0,
            first: 0,
            count: 1,
        };
        let modes = [
            TangentSweepMode::Points {
                range,
                file: file.clone(),
            },
            TangentSweepMode::Finish {
                files: vec![file.clone()],
            },
        ];
        for mode in &modes {
            let refused = tangent_sweep(&dir.join(SPEC_FILE), mode).err();
            let refused = refused.expect("an outdated plan is refused").to_string();
            assert!(refused.contains("plan again"), "{refused}");
        }
        assert!(!file.exists());
        assert_eq!(std::fs::read(dir.join("work/plan.json")).unwrap(), plan);
        // Points of the outdated plan in the work directory are set aside when the
        // plan is made again (they are of other terminals).
        std::fs::create_dir_all(dir.join("work/points")).unwrap();
        std::fs::write(
            dir.join("work/points/exact.points"),
            "of the outdated plan\n",
        )
        .unwrap();
    }
    let outcome = tangent_sweep(&dir.join(SPEC_FILE), &TangentSweepMode::Exact).unwrap();
    let report = outcome.report;
    assert_eq!(report.status, "ok", "{:?}", report.message);
    assert_eq!(report.plan != expected.plan, planned_again);
    if planned_again {
        let aside = dir.join("work").join(format!(
            "points-outdated-{}",
            expected.plan.as_deref().unwrap()
        ));
        assert!(aside.join("exact.points").is_file());
    }
    assert_eq!(report.terminals, expected.terminals);
    let sums = |report: &SweepReportFile| {
        let sums = report.sums.iter();
        sums.map(|sum| (sum.label.clone(), sum.coefficients.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(sums(&report), sums(&expected));
    let now = list();
    for (path, bytes) in &structures {
        assert!(now.get(path) == Some(bytes), "{}", path.display());
    }
    // The sectors of the demands were read: nothing of their class is new.
    let of_demands = |path: &&PathBuf| {
        let name = path.file_name().unwrap().to_str().unwrap();
        name.starts_with("sector-")
    };
    assert_eq!(
        now.keys().filter(of_demands).count(),
        structures.keys().filter(of_demands).count()
    );
    assert!(planned_again || now.len() == structures.len());
    assert_eq!(
        std::fs::read(dir.join("work/plan.json")).unwrap() != plan,
        planned_again
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn packages_of_format_1_are_read() {
    golden_package("v1", include_str!("fixtures/sweep_v1.json"), true);
}

#[test]
fn packages_of_format_2_are_read() {
    golden_package("v2", include_str!("fixtures/sweep_v2.json"), false);
}

/// The step from terminals to masters: equal to a request per key, and kept in
/// the directory.
#[test]
fn terminals_are_reduced_one_by_one_and_kept() {
    let (_, presentation) = tops().into_iter().next().unwrap();
    let context = library().coefficient_context();
    let mut keys: Vec<IntegralKey> = sums(presentation)
        .into_iter()
        .flatten()
        .map(|(key, _)| key)
        .collect();
    keys.push(keys[0].clone());
    let directory = scratch("terminals");
    // This library has no content digest: its rows are kept only on the caller's
    // word.
    assert!(library().content_digest().is_none());
    assert_eq!(
        failure(library().sweep_terminals(presentation, &keys, 1, Some(&directory))),
        PSweepFailureKind::Files
    );
    assert!(!directory.exists());
    let step_with = |workers: usize,
                     directory: Option<&std::path::Path>,
                     threads: usize,
                     replay_points: usize| {
        let options = PTerminalOptions {
            workers,
            directory,
            // Room for one request at a time.
            memory_gb: Some(1.0),
            trust_identity: true,
            threads,
            replay_points,
            replay_memory_gb: None,
            group: 1,
        };
        library()
            .sweep_terminals_with(presentation, &keys, &options)
            .unwrap()
    };
    let step =
        |workers: usize, directory: Option<&std::path::Path>| step_with(workers, directory, 1, 0);
    let same = |found: &[PReduction]| {
        assert_eq!(found.len(), keys.len());
        for (key, row) in keys.iter().zip(found) {
            let one = vec![(key.clone(), context.integer(1))];
            let tables = by_tables(library(), presentation, &one).unwrap();
            assert_eq!(row.terms, tables.terms);
            assert_eq!(row.dimension, tables.dimension);
            assert_eq!(row.nonzero_conditions, tables.nonzero_conditions);
            assert_eq!(row.outside_certified, tables.outside_certified);
        }
    };
    same(&step(1, None));
    // memlow3: threads and a bound on the replay's points in flight change the
    // schedule only.
    same(&step_with(1, None, 4, 3));
    same(&step(3, Some(&directory)));
    let file = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|text| text == "jsonl"))
        .unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(text.lines().count(), keys.len() - 1);
    // Nothing to do, and nothing written, the second time.
    same(&step(1, Some(&directory)));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    // A torn last line and a changed row are computed again.
    let torn = &text[..text.len() - 10];
    std::fs::write(&file, torn.replacen("\"dimension\"", "\"Dimension\"", 1)).unwrap();
    same(&step(1, Some(&directory)));
    let again = std::fs::read_to_string(&file).unwrap();
    assert_eq!(again.lines().count(), keys.len() + 1);
    same(&step(1, Some(&directory)));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), again);
    std::fs::remove_dir_all(&directory).unwrap();
}

/// opcount1 grouped rows: keys reduced in groups (one channel request per
/// group) give every key the result of its own request (terms, dimension, its
/// own nonzero conditions, outside keys), and the same rows file; on one
/// thread and (piece 8: the journaled pass) on four, with a replay bound.
#[test]
fn grouped_terminals_equal_one_request_per_key() {
    let (_, presentation) = tops().into_iter().next().unwrap();
    let context = library().coefficient_context();
    let keys: Vec<IntegralKey> = sums(presentation)
        .into_iter()
        .flatten()
        .map(|(key, _)| key)
        .collect();
    assert!(keys.len() >= 2);
    let step_with =
        |group: usize, directory: Option<&std::path::Path>, threads: usize, points: usize| {
            let options = PTerminalOptions {
                workers: 1,
                directory,
                memory_gb: Some(1.0),
                trust_identity: true,
                threads,
                replay_points: points,
                replay_memory_gb: None,
                group,
            };
            library()
                .sweep_terminals_with(presentation, &keys, &options)
                .unwrap()
        };
    let step =
        |group: usize, directory: Option<&std::path::Path>| step_with(group, directory, 1, 0);
    let same = |found: &[PReduction]| {
        assert_eq!(found.len(), keys.len());
        for (key, row) in keys.iter().zip(found) {
            let one = vec![(key.clone(), context.integer(1))];
            let tables = by_tables(library(), presentation, &one).unwrap();
            assert_eq!(row.terms, tables.terms);
            assert_eq!(row.dimension, tables.dimension);
            assert_eq!(row.nonzero_conditions, tables.nonzero_conditions);
            assert_eq!(row.outside_certified, tables.outside_certified);
        }
    };
    same(&step(2, None));
    same(&step(keys.len(), None));
    // opcount1 (piece 8): four threads walk the journaled pass.
    same(&step_with(2, None, 4, 0));
    same(&step_with(keys.len(), None, 4, 3));
    // The rows a grouped sweep keeps are those of a sweep key by key.
    let rows = |group: usize, threads: usize| {
        let directory = scratch(&format!("grouped-{group}-{threads}"));
        step_with(group, Some(&directory), threads, 0);
        let file = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|text| text == "jsonl"))
            .unwrap();
        let mut lines: Vec<String> = std::fs::read_to_string(&file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        lines.sort();
        std::fs::remove_dir_all(&directory).unwrap();
        lines
    };
    let single = rows(1, 1);
    assert_eq!(single, rows(keys.len(), 1));
    assert_eq!(single, rows(keys.len(), 4));
}

/// The modes of the command enter the computer algebra from one thread only,
/// whatever the number of workers: without a licence a second thread aborts the
/// process. (Only one such process may run per user and machine: the test does
/// nothing while there is another one.)
#[test]
fn the_command_uses_one_symbolica_thread() {
    let presentation = library().top_presentation("P2L").unwrap();
    let powers = |powers: [i64; 5]| IntegralKey::try_new(powers).unwrap();
    let rhs = vec![vec![
        (powers([2, 1, 1, 1, 1]), rational(1, -3, 2, -7)),
        (powers([1, 1, 1, 2, -1]), rational(0, 2, 0, 1)),
    ]];
    let directory = scratch("threads");
    library()
        .sweep_write(
            &PSweepRequest {
                presentation,
                rhs: &rhs,
                options: PSweepOptions {
                    workers: 4,
                    ..PSweepOptions::default()
                },
            },
            &directory,
            "threads",
        )
        .unwrap();
    let report = directory.join("report.json");
    let run = |arguments: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustred"))
            .env_remove("SYMBOLICA_LICENSE")
            .args(["tangent-sweep", "--force", "--spec"])
            .arg(directory.join(SPEC_FILE))
            .arg("--output")
            .arg(&report)
            .args(arguments)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.code(), text)
    };
    // With one worker there is one thread: a process that aborts all the same is
    // not the only one of its kind.
    let (code, text) = run(&["--mode", "plan", "--workers", "1"]);
    if code.is_none() {
        println!("another process without a licence runs: {text}");
        std::fs::remove_dir_all(&directory).unwrap();
        return;
    }
    assert_eq!(code, Some(0), "{text}");
    std::fs::remove_dir_all(directory.join("work")).unwrap();
    let statistics = || -> serde_json::Value {
        let text = std::fs::read(&report).unwrap();
        let read: rustred::propagator::sweep::SweepReportFile =
            serde_json::from_slice(&text).unwrap();
        read.statistics
    };
    let (code, text) = run(&["--mode", "plan"]);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(statistics()["workers"], 4);
    // Another number of threads than the spec's: the same plan.
    let (code, text) = run(&["--mode", "plan", "--workers", "3"]);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(statistics()["workers"], 3);
    assert_eq!(run(&["--mode", "plan", "--workers", "many"]).0, Some(4));
    let mut files: Vec<String> = Vec::new();
    for round in 0.. {
        assert!(round < 12);
        let mut arguments = vec!["--mode", "finish"];
        for file in &files {
            arguments.extend(["--points", file]);
        }
        let (code, text) = run(&arguments);
        if code == Some(0) {
            break;
        }
        assert_eq!(code, Some(9), "{text}");
        let read: rustred::propagator::sweep::SweepReportFile =
            serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
        for range in read.missing {
            let file = directory
                .join(format!("{}.points", files.len()))
                .display()
                .to_string();
            let numbers = [range.prime_index, range.first, range.count].map(|n| n.to_string());
            let (code, text) = run(&[
                "--workers",
                "2",
                "--mode",
                "points",
                "--prime-index",
                &numbers[0],
                "--first",
                &numbers[1],
                "--count",
                &numbers[2],
                "--points-file",
                &file,
            ]);
            assert_eq!(code, Some(0), "{text}");
            assert_eq!(statistics()["workers"], 2);
            files.push(file);
        }
    }
    let first = std::fs::read(directory.join(RESULT_FILE)).unwrap();
    std::fs::remove_dir_all(directory.join("work")).unwrap();
    let (code, text) = run(&["--mode", "exact", "--workers", "1"]);
    assert_eq!(code, Some(0), "{text}");
    let parts = |text: &[u8]| {
        let read: rustred::propagator::sweep::SweepReportFile =
            serde_json::from_slice(text).unwrap();
        (read.digest, read.terminals, read.sums)
    };
    let second = std::fs::read(directory.join(RESULT_FILE)).unwrap();
    assert_eq!(parts(&first), parts(&second));
    std::fs::remove_dir_all(&directory).unwrap();
}

/// The exit code of a spec that cannot be opened is that of input files.
#[test]
fn a_missing_spec_is_an_input_failure() {
    let directory = scratch("missing");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustred"))
        .args(["tangent-sweep", "--mode", "estimate", "--spec"])
        .arg(directory.join(SPEC_FILE))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join(SPEC_FILE), "{}").unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustred"))
        .args(["tangent-sweep", "--mode", "estimate", "--spec"])
        .arg(directory.join(SPEC_FILE))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn refusals_of_the_sweep_are_typed() {
    let (_, presentation) = tops().into_iter().next().unwrap();
    let rhs = sums(presentation);
    let request = |rhs: &'static [Sum], options| PSweepRequest {
        presentation,
        rhs,
        options,
    };
    let rhs: &'static [Sum] = Box::leak(rhs.into_boxed_slice());
    // Above the limit.
    let limited = PSweepOptions {
        core_hour_limit: Some(0.0),
        ..PSweepOptions::default()
    };
    assert_eq!(
        failure(library().sweep_reduce(&request(rhs, limited))),
        PSweepFailureKind::Limit
    );
    // An ISP at a positive power, an empty request.
    let slots = library().presentation(presentation).slots.len();
    let mut powers = vec![1i64; slots];
    powers[0] = 2;
    let positive: &'static [Sum] = Box::leak(Box::new([vec![(
        IntegralKey::try_new(powers).unwrap(),
        rational(0, 1, 0, 1),
    )]]));
    for bad in [positive, &[]] {
        assert_eq!(
            failure(library().sweep_reduce(&request(bad, PSweepOptions::default()))),
            PSweepFailureKind::Unsupported
        );
    }
    // Presentations with a power shift.
    let shifted = library()
        .presentations()
        .iter()
        .find(|p| {
            p.slots
                .iter()
                .any(|slot| matches!(slot, Slot::Line(line) if line.eps_units > 0))
        })
        .expect("a presentation with an eps line");
    assert_eq!(
        failure(library().sweep_supports(shifted.id)),
        PSweepFailureKind::Unsupported
    );
    assert!(library().sweep_supports(PresentationId(u32::MAX)).is_err());
    // The tables refuse none of these keys.
    let keys: Vec<IntegralKey> = rhs.iter().flatten().map(|(key, _)| key.clone()).collect();
    assert!(
        library()
            .sweep_refusal(presentation, &keys)
            .unwrap()
            .is_none()
    );
    // A sum that vanishes.
    let zero: &'static [Sum] = Box::leak(Box::new([vec![(
        IntegralKey::try_new((0..slots).map(|slot| i64::from(slot == 0))).unwrap(),
        rational(0, 1, 0, 1),
    )]]));
    let empty = library()
        .sweep_reduce(&request(zero, PSweepOptions::default()))
        .unwrap();
    assert!(empty[0].terms.is_empty());
}
