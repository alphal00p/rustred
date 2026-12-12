//! routed-sweep: the facts of a sweep routing decision
//! (`PLibrary::sweep_route_facts`, `PLibrary::sweep_route_classes`) against an
//! independent closure of the owner graph, built here from the whole census
//! and the owners as the sweep-vs-tables audit's `reach.py` builds it
//! (presentation -> owner classes of its sectors; class -> child
//! presentations of its edge maps).
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use rustred::family::IntegralKey;
use rustred::propagator::error::PError;
use rustred::propagator::library::PLibrary;
use rustred::propagator::presentation::{Presentation, PresentationKind, Slot};
use rustred::propagator::sweep::{PSweepOptions, PSweepRequest};
use rustred::propagator::{OwnerClassId, PresentationId};
use rustred_app::propagator::{PLibraryOptions, PLibrarySource, load_p_library};

fn library() -> &'static PLibrary {
    super::basis::mapped_three()
}

/// The owner graph of `reach.py`, from the whole census and the owners.
struct Graph {
    classes: BTreeMap<PresentationId, BTreeSet<OwnerClassId>>,
    /// The sectors of each presentation with their owner class.
    sectors: BTreeMap<PresentationId, Vec<(u64, OwnerClassId)>>,
    children: BTreeMap<OwnerClassId, BTreeSet<PresentationId>>,
}

impl Graph {
    fn of(library: &PLibrary) -> Self {
        let census = library.census_compact();
        let mut graph = Graph {
            classes: BTreeMap::new(),
            sectors: BTreeMap::new(),
            children: BTreeMap::new(),
        };
        for ((presentation, support), index) in census.iter() {
            let Some(index) = index else { continue };
            let (_, class, _) = census.owner(index).unwrap();
            graph.classes.entry(presentation).or_default().insert(class);
            graph
                .sectors
                .entry(presentation)
                .or_default()
                .push((support, class));
        }
        for owner in library.owners() {
            let children = owner
                .spec
                .edge_maps
                .iter()
                .filter_map(|&edge| library.edge_maps().get(edge))
                .map(|map| map.child)
                .collect();
            graph.children.insert(owner.spec.class, children);
        }
        graph
    }

    /// `reach.py`'s `reach(P)`: the classes of `P`'s sectors, closed under
    /// class -> children -> all their sectors' classes.
    fn reach(&self, presentation: PresentationId) -> BTreeSet<OwnerClassId> {
        let start = self.classes.get(&presentation).cloned().unwrap_or_default();
        self.close(start, BTreeSet::from([presentation]))
    }

    /// The classes of the sectors of `presentation` at or below one of
    /// `supports`, closed as [`Self::reach`] (the start presentation is
    /// expanded again if an edge leads back to it).
    fn reach_below(
        &self,
        presentation: PresentationId,
        supports: &[u64],
    ) -> BTreeSet<OwnerClassId> {
        let start = self
            .sectors
            .get(&presentation)
            .into_iter()
            .flatten()
            .filter(|(support, _)| supports.iter().any(|top| support & !top == 0))
            .map(|&(_, class)| class)
            .collect();
        self.close(start, BTreeSet::new())
    }

    fn close(
        &self,
        start: BTreeSet<OwnerClassId>,
        mut seen: BTreeSet<PresentationId>,
    ) -> BTreeSet<OwnerClassId> {
        let mut reached = BTreeSet::new();
        let mut stack: Vec<OwnerClassId> = start.into_iter().collect();
        while let Some(class) = stack.pop() {
            if !reached.insert(class) {
                continue;
            }
            for &child in self.children.get(&class).into_iter().flatten() {
                if seen.insert(child) {
                    stack.extend(self.classes.get(&child).into_iter().flatten().copied());
                }
            }
        }
        reached
    }
}

/// The payload bytes, payload owners and unsized payloads of `classes`.
fn payloads(library: &PLibrary, classes: &BTreeSet<OwnerClassId>) -> (u64, usize, usize) {
    let mut total = (0, 0, 0);
    for class in classes {
        if let Some(payload) = library
            .owner(*class)
            .and_then(|owner| owner.spec.payload.as_ref())
        {
            total.1 += 1;
            match payload.len_hint() {
                Some(bytes) => total.0 += bytes,
                None => total.2 += 1,
            }
        }
    }
    total
}

/// Every line at power one (the top sector), the ISPs at zero.
fn top_key(presentation: &Presentation) -> IntegralKey {
    IntegralKey::try_new(
        presentation
            .slots
            .iter()
            .map(|slot| i64::from(matches!(slot, Slot::Line(_)))),
    )
    .unwrap()
}

fn line_slots(presentation: &Presentation) -> Vec<usize> {
    (0..presentation.slots.len())
        .filter(|&slot| matches!(presentation.slots[slot], Slot::Line(_)))
        .collect()
}

fn eps_units(presentation: &Presentation) -> usize {
    presentation
        .slots
        .iter()
        .map(|slot| match slot {
            Slot::Line(line) => usize::from(line.eps_units),
            Slot::Isp(_) => 0,
        })
        .sum()
}

/// A top key of every presentation reaches exactly `reach.py`'s `reach(P)`,
/// and the facts' table bytes are the payload bytes of those classes; some
/// presentation reaches a payload (the scope 1-3 library generates Custom
/// owners), so the comparison is not vacuous.
fn check_top_keys(library: &PLibrary) -> usize {
    let graph = Graph::of(library);
    let mut with_tables = 0;
    for presentation in library.presentations() {
        let key = top_key(presentation);
        let classes = library
            .sweep_route_classes(presentation.id, std::slice::from_ref(&key))
            .unwrap();
        let expected = graph.reach(presentation.id);
        assert_eq!(classes, expected, "presentation {}", presentation.id.0);
        let facts = library
            .sweep_route_facts(presentation.id, &[key], false)
            .unwrap();
        let (bytes, tables, unsized_tables) = payloads(library, &expected);
        assert_eq!(
            (facts.table_bytes, facts.tables, facts.unsized_tables),
            (bytes, tables, unsized_tables),
            "presentation {}",
            presentation.id.0
        );
        assert_eq!(facts.eps_units, eps_units(presentation));
        assert_eq!(facts.loops, usize::from(presentation.loops));
        assert_eq!(facts.family_name, presentation.family.name());
        assert_eq!(facts.presentation, presentation.id);
        assert!(facts.estimate.is_none() && facts.estimate_refusal.is_none());
        if facts.table_bytes > 0 {
            with_tables += 1;
        }
    }
    with_tables
}

#[test]
fn a_top_key_reaches_the_audit_closure_of_its_presentation() {
    let with_tables = check_top_keys(library());
    assert!(
        with_tables > 0,
        "no presentation of the scope 1-3 library reaches a payload"
    );
}

/// Keys below the top start the closure at their own sectors: the classes are
/// the independent closure from the sectors at or below the keys, inside the
/// top key's; the closure of several keys is the union of theirs.
#[test]
fn subsector_keys_start_the_closure_at_their_sectors() {
    let library = library();
    let graph = Graph::of(library);
    let mut smaller = 0;
    for presentation in library.presentations() {
        let lines = line_slots(presentation);
        if lines.len() < 3 || eps_units(presentation) > 0 {
            continue;
        }
        let forced = presentation.forced_axes();
        let full = graph.reach(presentation.id);
        let mut keys = Vec::new();
        for drop in [0, lines.len() / 2, lines.len() - 1] {
            let mut powers = vec![0_i64; presentation.slots.len()];
            for &line in &lines {
                powers[line] = 1;
            }
            powers[lines[drop]] = 0;
            keys.push(IntegralKey::try_new(powers).unwrap());
        }
        let mut union = BTreeSet::new();
        for key in &keys {
            let support = key
                .powers()
                .iter()
                .enumerate()
                .filter(|&(_, &power)| power > 0)
                .fold(forced, |mask, (slot, _)| mask | 1 << slot);
            let classes = library
                .sweep_route_classes(presentation.id, std::slice::from_ref(key))
                .unwrap();
            assert_eq!(
                classes,
                graph.reach_below(presentation.id, &[support]),
                "presentation {} key {:?}",
                presentation.id.0,
                key.powers()
            );
            assert!(classes.is_subset(&full));
            if classes.len() < full.len() {
                smaller += 1;
            }
            union.extend(classes);
        }
        assert_eq!(
            library.sweep_route_classes(presentation.id, &keys).unwrap(),
            union,
            "presentation {}",
            presentation.id.0
        );
    }
    assert!(smaller > 0, "no subsector key reached fewer classes");
}

/// A three-loop ladder top of the sweep: the measures of its keys (distinct
/// keys, lines, dots, numerator rank), and RustRed's estimate only when asked
/// for, equal to `sweep_estimate` of one right-hand side of the keys.
#[test]
fn the_facts_measure_the_keys_and_estimate_only_when_asked() {
    let library = library();
    let presentation = library
        .presentations()
        .iter()
        .filter(|p| p.loops == 3 && library.sweep_supports(p.id).is_ok())
        .find(|p| matches!(&p.kind, PresentationKind::Top { name } if name.contains("LA")))
        .expect("a three-loop ladder top");
    let lines = line_slots(presentation);
    let isp = (0..presentation.slots.len())
        .find(|&slot| matches!(presentation.slots[slot], Slot::Isp(_)))
        .expect("an ISP slot");
    let key = |change: &[(usize, i64)]| {
        let mut powers = top_key(presentation).powers().to_vec();
        for &(slot, power) in change {
            powers[slot] = power;
        }
        IntegralKey::try_new(powers).unwrap()
    };
    let corner = key(&[]);
    let dotted = key(&[(lines[0], 3), (lines[1], 2)]);
    let numerator = key(&[(lines[2], 0), (isp, -2), (lines[3], -1)]);
    let keys = vec![
        corner.clone(),
        dotted.clone(),
        numerator.clone(),
        corner.clone(),
    ];
    let facts = library
        .sweep_route_facts(presentation.id, &keys, false)
        .unwrap();
    assert_eq!(facts.keys, 3);
    assert_eq!(facts.max_lines, lines.len());
    assert_eq!(facts.max_dots, 3);
    assert_eq!(facts.max_rank, 3);
    assert_eq!(facts.eps_units, 0);
    assert!(facts.sweep_supported && facts.unsupported.is_none());
    assert_eq!(facts.loops, 3);
    assert!(facts.estimate.is_none() && facts.estimate_refusal.is_none());
    // the same request as one right-hand side at weight one
    let one = library.coefficient_context().one();
    let rhs = vec![
        [corner, dotted, numerator]
            .into_iter()
            .map(|key| (key, one.clone()))
            .collect::<Vec<_>>(),
    ];
    let expected = library
        .sweep_estimate(&PSweepRequest {
            presentation: presentation.id,
            rhs: &rhs,
            options: PSweepOptions::default(),
        })
        .unwrap();
    let asked = library
        .sweep_route_facts(presentation.id, &keys, true)
        .unwrap();
    assert_eq!(asked.estimate, Some(expected));
    assert!(asked.estimate_refusal.is_none());
    // everything else as without the estimate
    let mut without = asked.clone();
    without.estimate = None;
    assert_eq!(without, facts);
    // no keys: nothing measured, nothing reached, no estimate
    let empty = library
        .sweep_route_facts(presentation.id, &[], true)
        .unwrap();
    assert_eq!(
        (empty.keys, empty.max_lines, empty.max_dots, empty.max_rank),
        (0, 0, 0, 0)
    );
    assert_eq!((empty.table_bytes, empty.tables), (0, 0));
    assert!(empty.estimate.is_none() && empty.sweep_supported);
}

/// Presentations with a power-shifted line (eps units) are not taken by the
/// sweep: `sweep_supported` is false with the sweep's reason, and no estimate
/// is made even when asked for; their reach is still measured.
#[test]
fn eps_presentations_are_not_supported_and_get_no_estimate() {
    let library = library();
    let graph = Graph::of(library);
    let mut seen = 0;
    for presentation in library.presentations() {
        let units = eps_units(presentation);
        if units == 0 {
            continue;
        }
        seen += 1;
        let key = top_key(presentation);
        let facts = library
            .sweep_route_facts(presentation.id, std::slice::from_ref(&key), true)
            .unwrap();
        assert_eq!(facts.eps_units, units);
        assert!(!facts.sweep_supported, "presentation {}", presentation.id.0);
        assert!(
            facts
                .unsupported
                .as_deref()
                .is_some_and(|reason| reason.contains("power shift")),
            "{:?}",
            facts.unsupported
        );
        assert!(facts.estimate.is_none() && facts.estimate_refusal.is_none());
        assert_eq!(
            facts.table_bytes,
            payloads(library, &graph.reach(presentation.id)).0
        );
    }
    assert!(
        seen > 0,
        "no presentation with eps units in the scope 1-3 library"
    );
}

/// An unknown presentation and a key of another arity are errors.
#[test]
fn unknown_presentations_and_keys_of_another_arity_are_errors() {
    let library = library();
    let beyond = PresentationId(library.presentations().len() as u32);
    assert!(library.sweep_route_facts(beyond, &[], false).is_err());
    assert!(library.sweep_route_classes(beyond, &[]).is_err());
    let presentation = &library.presentations()[0];
    let mut powers = top_key(presentation).powers().to_vec();
    powers.push(0);
    let key = IntegralKey::try_new(powers).unwrap();
    for result in [
        library
            .sweep_route_facts(presentation.id, std::slice::from_ref(&key), false)
            .map(|_| ()),
        library
            .sweep_route_classes(presentation.id, std::slice::from_ref(&key))
            .map(|_| ()),
    ] {
        assert!(
            matches!(&result, Err(PError::Unsupported(detail)) if detail.contains("powers")),
            "{result:?}"
        );
    }
}

/// The scope 1-4 package of `RUSTRED_P_LIBRARY_1_4` (payload files on disk:
/// the table bytes are their sizes), loaded once.
fn package_four() -> Option<&'static Arc<PLibrary>> {
    static LIBRARY: OnceLock<Option<Arc<PLibrary>>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            let directory = PathBuf::from(std::env::var_os("RUSTRED_P_LIBRARY_1_4")?);
            Some(
                load_p_library(
                    PLibrarySource::Directory(directory),
                    &PLibraryOptions {
                        verify_descent: false,
                    },
                )
                .unwrap(),
            )
        })
        .as_ref()
}

/// The same closure on the scope 1-4 package: every presentation's top key
/// reaches `reach(P)`, with payload files on disk.
#[test]
#[ignore = "needs the scope 1-4 package (RUSTRED_P_LIBRARY_1_4)"]
fn a_top_key_reaches_the_audit_closure_on_the_scope_four_package() {
    let Some(library) = package_four() else {
        eprintln!("RUSTRED_P_LIBRARY_1_4 unset: skipped");
        return;
    };
    assert!(check_top_keys(library) > 0);
}
