//! owner1 (r5): library-level test of the terminal map (rustred::propagator::terminal_map) on a real package with extra terminals.
//! Ignored by default (it needs a five-loop package): run with
//!
//! ```text
//! RUSTRED_TEST_TERMINAL_MAP_PACKAGE=<p-library dir with terminal-map.json> \
//! [RUSTRED_TEST_TERMINAL_MAP_PARENT=<presentation>:<k1,k2,..>] \
//!   cargo test --release -p rustred-app --features runtime-arity-selection --test p_terminal_map -- --ignored --nocapture
//! ```
//!
//! For every entry of the package's map: (1) reduce(extra key, onto the masters) is EXACTLY the entry's stored row (same (basis, tag)
//! terms, coefficients equal in Q(d)), and names no extra terminal; (2) under the test-only control the same key is ONE term on its
//! extra terminal ((d-3)^L and the convention-C3 tag) and the identity carries the control suffix (the package identity does not);
//! (3) a parent request reaching the extra terminal gives the same result with the map as without it after the stored row is put in by
//! hand: by default the two-input request "extra key + the owner's first original terminal"; with RUSTRED_TEST_TERMINAL_MAP_PARENT
//! a real parent key instead (its walk passes through the extra terminals). The loader's fail-closed variants are measured by the
//! candidate's scripts (owner1 r5_fc_variants.py / r5_load_tests.sh).
use std::collections::BTreeMap;
use std::path::PathBuf;

use rustred::algebra::{Coefficient, CoefficientContext, ExactAlgebraLimits};
use rustred::family::IntegralKey;
use rustred::propagator::basis::parse_coefficient;
use rustred::propagator::library::{PBasis, PLibrary, PReduction, PReductionRequest, PTerminal, PUncoveredPolicy};
use rustred::propagator::tag::GammaTag;
use rustred::propagator::terminal_map::{P_TERMINAL_MAP_CONTROL_SUFFIX, PTerminalMapBasis, PTerminalMapFile};
use rustred::propagator::{PTerminalId, PresentationId};
use rustred::reduction::{ModularCommon, OrderedSchedulerOptions, OrderedWeightArithmetic, PolynomialOptions, ReductionLimits};
use rustred_app::propagator::{PLibraryOptions, PLibrarySource, load_p_library};

/// A basis as an ordered key (PBasis has no Ord): (0, "", 0) Unit, (1, name, 0) a master, (2, "", id) a residual.
type BKey = (u8, String, u32);
type Terms = BTreeMap<(BKey, GammaTag), Coefficient>;

fn bkey(basis: &PBasis) -> BKey {
    match basis {
        PBasis::Unit => (0, String::new(), 0),
        PBasis::Master(name) => (1, name.clone(), 0),
        PBasis::Residual(PTerminalId(id)) => (2, String::new(), *id),
    }
}

fn reduce(library: &PLibrary, inputs: Vec<(PresentationId, IntegralKey, Coefficient)>) -> PReduction {
    library
        .reduce(PReductionRequest {
            inputs,
            arithmetic: OrderedWeightArithmetic::ModularPolynomial(
                ModularCommon { threads: 1, ..Default::default() },
                PolynomialOptions::default(),
            ),
            scheduler: OrderedSchedulerOptions::default(),
            step_cache: None,
            uncovered: PUncoveredPolicy::Reject,
            onto_masters: true,
            limits: ReductionLimits::default(),
            inspector: None,
        })
        .expect("reduction")
}

fn limits() -> ExactAlgebraLimits {
    ExactAlgebraLimits::default()
}

fn add(context: &CoefficientContext, terms: &mut Terms, basis: BKey, tag: GammaTag, value: Coefficient) {
    let sum = match terms.remove(&(basis.clone(), tag.clone())) {
        Some(old) => context.try_add(&old, &value, limits()).expect("add"),
        None => value,
    };
    if sum != context.zero() {
        terms.insert((basis, tag), sum);
    }
}

fn terms_of(context: &CoefficientContext, reduction: &PReduction) -> Terms {
    let mut out = Terms::new();
    for term in &reduction.terms {
        add(context, &mut out, bkey(&term.basis), term.tag.clone(), term.coefficient.clone());
    }
    out
}

fn equal(context: &CoefficientContext, a: &Terms, b: &Terms) -> bool {
    a.len() == b.len()
        && a.iter().all(|(k, va)| {
            b.get(k)
                .is_some_and(|vb| context.try_sub(va, vb, limits()).expect("sub") == context.zero())
        })
}

fn scheme(loops: i16) -> GammaTag {
    GammaTag::from_pairs([(1, -loops), (-1, -2 * loops), (-2, loops)]).expect("scheme tag")
}

fn d_minus_3_pow(context: &CoefficientContext, loops: u8) -> Coefficient {
    let d = context.parameter("d").expect("d");
    let d3 = context.try_sub(&d, &context.integer(3), limits()).expect("d-3");
    let mut out = context.one();
    for _ in 0..loops {
        out = context.try_mul(&out, &d3, limits()).expect("mul");
    }
    out
}

#[test]
#[ignore = "needs a five-loop package with a terminal map: RUSTRED_TEST_TERMINAL_MAP_PACKAGE"]
fn terminal_map_on_a_package() {
    let Some(dir) = std::env::var_os("RUSTRED_TEST_TERMINAL_MAP_PACKAGE") else {
        eprintln!("terminal_map_on_a_package: RUSTRED_TEST_TERMINAL_MAP_PACKAGE unset, skipped");
        return;
    };
    let dir = PathBuf::from(dir);
    let library =
        load_p_library(PLibrarySource::Directory(dir.clone()), &PLibraryOptions { verify_descent: false }).expect("load");
    let context = library.coefficient_context().clone();
    let file: PTerminalMapFile =
        serde_json::from_str(&std::fs::read_to_string(dir.join("terminal-map.json")).expect("map")).expect("map json");
    let original = file.original_terminals;
    assert!(library.terminal_map_applied());
    let package_identity = library.package_identity();
    assert_eq!(library.identity(), package_identity);
    let presentation_of = |id: u32| -> (PresentationId, u32) {
        let Some(PTerminal::Residual { owner, .. }) = library.terminals().get(id as usize) else {
            panic!("terminal {id} is no residual")
        };
        let spec = &library.owners().find(|o| &o.spec.class == owner).expect("owner").spec;
        let first = spec.terminals.iter().map(|t| t.0).min().expect("owner terminals");
        (spec.presentation, first)
    };
    let one = context.one();
    let mut rows: BTreeMap<u32, (u8, Terms)> = BTreeMap::new();
    for entry in &file.entries {
        let id = entry.terminal.id;
        let (presentation, _) = presentation_of(id);
        let key = IntegralKey::try_new(entry.terminal.key.iter().copied()).expect("key");
        // (1) the map applied: exactly the stored row, no extra terminal.
        let got = terms_of(&context, &reduce(&library, vec![(presentation, key.clone(), one.clone())]));
        let mut want = Terms::new();
        for term in &entry.terms {
            let basis = match &term.basis {
                PTerminalMapBasis::Unit => PBasis::Unit,
                PTerminalMapBasis::Residual(name) => PBasis::Residual(PTerminalId(name.id)),
            };
            let tag = GammaTag::from_pairs(term.tag.iter().copied()).expect("tag");
            let value = parse_coefficient(&context, &term.coefficient, limits()).expect("coefficient");
            add(&context, &mut want, bkey(&basis), tag, value);
        }
        assert!(
            got.keys().all(|(b, _)| !(b.0 == 2 && b.2 >= original)),
            "entry {id}: the result names an extra terminal"
        );
        assert!(equal(&context, &got, &want), "entry {id}: reduce(extra key) is not the stored row");
        // (2) the control: one term on the extra terminal; the identity carries the suffix.
        library.set_terminal_map_control(true);
        assert_eq!(library.identity(), format!("{package_identity}{P_TERMINAL_MAP_CONTROL_SUFFIX}"));
        assert_eq!(library.package_identity(), package_identity);
        let bare = terms_of(&context, &reduce(&library, vec![(presentation, key, one.clone())]));
        library.set_terminal_map_control(false);
        let mut expect_bare = Terms::new();
        expect_bare.insert(
            (bkey(&PBasis::Residual(PTerminalId(id))), scheme(i16::from(entry.dimension))),
            d_minus_3_pow(&context, entry.dimension),
        );
        assert!(equal(&context, &bare, &expect_bare), "entry {id}: under the control the key is not its bare terminal");
        rows.insert(id, (entry.dimension, want));
        eprintln!("terminal map entry {id}: reduce = stored row ({} terms); control = bare terminal", entry.terms.len());
    }
    // (3) a parent request: with the map == without it after the stored rows are put in by hand.
    let parent: Vec<(PresentationId, IntegralKey, Coefficient)> = match std::env::var("RUSTRED_TEST_TERMINAL_MAP_PARENT") {
        Ok(text) => {
            let (p, k) = text.split_once(':').expect("<presentation>:<key>");
            let key = IntegralKey::try_new(k.split(',').map(|v| v.trim().parse::<i64>().expect("power"))).expect("key");
            vec![(PresentationId(p.parse().expect("presentation")), key, one.clone())]
        }
        Err(_) => {
            let entry = &file.entries[0];
            let (presentation, first) = presentation_of(entry.terminal.id);
            let Some(PTerminal::Residual { key: first_key, .. }) = library.terminals().get(first as usize) else {
                panic!("first terminal")
            };
            let key = IntegralKey::try_new(entry.terminal.key.iter().copied()).expect("key");
            let d = context.parameter("d").expect("d");
            vec![(presentation, key, one.clone()), (presentation, first_key.clone(), d)]
        }
    };
    let with_map = terms_of(&context, &reduce(&library, parent.clone()));
    library.set_terminal_map_control(true);
    let without = terms_of(&context, &reduce(&library, parent));
    library.set_terminal_map_control(false);
    let mut substituted = Terms::new();
    let mut met = 0usize;
    for ((basis, tag), value) in without {
        let Some((loops, row)) = (basis.0 == 2).then(|| rows.get(&basis.2)).flatten() else {
            add(&context, &mut substituted, basis, tag, value);
            continue;
        };
        // c tag T_x with N scheme T_x = row: sum_j c c_j / (d-3)^L (tag + tag_j - scheme).
        met += 1;
        let norm = d_minus_3_pow(&context, *loops);
        let back = scheme(i16::from(*loops)).neg();
        for ((b, t), cj) in row {
            let v = context.try_mul(&value, cj, limits()).expect("mul");
            let v = context.try_div(&v, &norm, limits()).expect("div");
            add(&context, &mut substituted, b.clone(), tag.add(t).add(&back), v);
        }
    }
    assert!(met > 0, "the parent request met no extra terminal under the control");
    assert!(equal(&context, &with_map, &substituted), "parent: with the map != without it + the stored rows");
    eprintln!("parent request: {met} extra-terminal term(s) without the map; with the map == by hand ({} terms)", with_map.len());
}

/// owner1 (r5), review S2: the ordering tag goes where PLibrary::identity writes it: after the 5L families, before the terminal-map
/// tag and the revision (rustred_app::propagator::ordering::ordered_identity). Runs by default (no package needed).
#[test]
fn the_ordering_tag_precedes_the_terminal_map_tag_and_the_revision() {
    use rustred::propagator::P_ORDERING_VERSION;
    use rustred_app::propagator::ordering::ordered_identity;
    let base = "p-library:scope=1-5:V=1,P_FAMILIES_5L_VERSION=1";
    assert_eq!(
        ordered_identity(&format!("{base},P_TERMINAL_MAP_VERSION=1,P_PACKAGE_REVISION=r5"), "h"),
        format!("{base},P_ORDERING_VERSION={P_ORDERING_VERSION}:h,P_TERMINAL_MAP_VERSION=1,P_PACKAGE_REVISION=r5")
    );
    assert_eq!(
        ordered_identity(&format!("{base},P_PACKAGE_REVISION=r4"), "h"),
        format!("{base},P_ORDERING_VERSION={P_ORDERING_VERSION}:h,P_PACKAGE_REVISION=r4")
    );
    assert_eq!(ordered_identity(base, "h"), format!("{base},P_ORDERING_VERSION={P_ORDERING_VERSION}:h"));
}
