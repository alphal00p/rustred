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
use rustred::propagator::sweep::{PSweepFailureKind, PSweepOptions, PSweepRequest, SPEC_FILE};
use rustred::reduction::{OrderedSchedulerOptions, OrderedWeightArithmetic, ReductionLimits};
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
/// the tables. `None` for a presentation that the sweep refuses, else the number
/// of terms.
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
    let supported = library.sweep_supports(p.id).is_ok();
    // Take lines out as long as the sector does not vanish.
    let mut position = own.len();
    while supported && own.len() > most && position > 0 {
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
    let sum: Sum = keys
        .into_iter()
        .zip(1..)
        .map(|(key, weight)| (key, context.integer(weight)))
        .collect();
    let swept = library.sweep_reduce(&PSweepRequest {
        presentation: p.id,
        rhs: std::slice::from_ref(&sum),
        options: PSweepOptions {
            workers: 1,
            ..PSweepOptions::default()
        },
    });
    if !supported {
        assert_eq!(failure(swept), PSweepFailureKind::Unsupported, "{p:?}");
        return None;
    }
    let swept = match swept {
        Ok(mut swept) => swept.pop().unwrap(),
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
