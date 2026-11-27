//! Unit tests of the direct solver on one- and two-loop families, checked against independent eliminations.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::*;
use crate::node::replay::arith::Q;

const BUBBLE: &str = "I(\n  name(B1),\n  loops(k1),\n  externals(q),\n  dimension(d),\n  prop(D1,(k1)^2,1),\n  prop(D2,(k1-q)^2,1),\n  gram(q,q,1)\n)\n";
const SUNSET: &str = "I(\n  name(S2),\n  loops(k1,k2),\n  externals(q),\n  dimension(d),\n  prop(D1,(k1)^2,1),\n  prop(D2,(k2)^2,1),\n  prop(D3,(k1+k2-q)^2,1),\n  prop(D4,(k1-q)^2,0),\n  prop(D5,(k2-q)^2,0),\n  gram(q,q,1)\n)\n";
const KITE: &str = "I(\n  name(K2),\n  loops(k1,k2),\n  externals(q),\n  dimension(d),\n  prop(D1,(k1)^2,1),\n  prop(D2,(k2)^2,1),\n  prop(D3,(k1-q)^2,1),\n  prop(D4,(k2-q)^2,1),\n  prop(D5,(k1-k2)^2,1),\n  gram(q,q,1)\n)\n";

fn system(text: &str, symmetry: bool) -> System {
    let family = crate::node::driver::compile_family(text).unwrap();
    let lines = crate::node::order::physical_slots(text);
    let source = if symmetry {
        SymmetrySource::FamilyText(text.to_string())
    } else {
        SymmetrySource::None
    };
    System::new(&family, &lines, "test", source).unwrap()
}

fn key(v: &[i64]) -> Key {
    Key::from_powers(v).unwrap()
}

fn options(symmetry: SymmetryMode) -> LearnOptions {
    LearnOptions {
        symmetry,
        ..Default::default()
    }
}

fn never(_: u32) -> bool {
    false
}

/// Independent: `node::mastermap::laporta` (its own IBP generator, top sector modulo subsectors).
fn independent_top(text: &str, target: &[i64], basis: &[Vec<i64>], d: Q, p: u64) -> BTreeMap<String, u64> {
    let fam = crate::node::replay::family::Family::parse(text).unwrap();
    let mask = crate::node::order::physical_slots(text);
    let out = crate::node::mastermap::laporta(&fam, &mask, &target.to_vec(), basis, 4, 4, &d, p).unwrap();
    assert_eq!(out["status"], "ok", "{out}");
    assert_eq!(out["extra_terms"], 0, "{out}");
    out["terms"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().parse::<u64>().unwrap()))
        .collect()
}

fn coefficient_map(sol: &Solution, i: usize, n: usize) -> BTreeMap<String, u64> {
    sol.coefficients[i]
        .iter()
        .map(|(m, v)| match m {
            MasterRef::Family(k) => (crate::node::mastermap::key_text(&k.to_vec(n)), *v),
            MasterRef::External(id) => (format!("ext{id}"), *v),
        })
        .collect()
}

#[test]
fn bubble_matches_the_independent_laporta() {
    let sys = system(BUBBLE, false);
    let point = Point::rational(37, 7, ENGINE_PRIME).unwrap();
    let targets = [key(&[2, 1]), key(&[3, 2]), key(&[2, 2]), key(&[1, 1]), key(&[1, 0])];
    let (plan, sol, _) = learn(&sys, &targets, point, &options(SymmetryMode::None), &never, None).unwrap();
    assert_eq!(plan.blocks.len(), 1);
    for (i, t) in targets.iter().enumerate().take(3) {
        let want = independent_top(BUBBLE, &t.to_vec(2), &[vec![1, 1]], Q { n: 37, d: 7 }, ENGINE_PRIME);
        assert_eq!(coefficient_map(&sol, i, 2), want, "target {t:?}");
    }
    assert_eq!(coefficient_map(&sol, 3, 2), BTreeMap::from([("I(1,1)".to_string(), 1)]));
    assert!(sol.coefficients[4].is_empty(), "a scaleless integral is zero");
}

#[test]
fn sunset_numerators_match_the_independent_laporta() {
    let sys = system(SUNSET, false);
    let point = Point::rational(-11, 5, ENGINE_PRIME).unwrap();
    let mut targets = Vec::new();
    for a in [1, 2] {
        for b in 0..=2i64 {
            for c in 0..=(2 - b) {
                targets.push(key(&[a, 1, 1, -b, -c]));
            }
        }
    }
    let (_, sol, _) = learn(&sys, &targets, point, &options(SymmetryMode::None), &never, None).unwrap();
    for (i, t) in targets.iter().enumerate() {
        if *t == key(&[1, 1, 1, 0, 0]) {
            assert_eq!(coefficient_map(&sol, i, 5), BTreeMap::from([("I(1,1,1,0,0)".to_string(), 1)]));
            continue;
        }
        let want = independent_top(SUNSET, &t.to_vec(5), &[vec![1, 1, 1, 0, 0]], Q { n: -11, d: 5 }, ENGINE_PRIME);
        assert_eq!(coefficient_map(&sol, i, 5), want, "target {t:?}");
    }
}

/// A global Laporta over every non-zero sector (one elimination, sectors ordered by lines then mask): the
/// reference for the sector-blocked solve.
fn global_laporta(sys: &System, targets: &[Key], point: Point, dots: u32, rank: u32) -> Vec<BTreeMap<Key, u64>> {
    let n = sys.arity();
    let fp = Fp::new(point.prime);
    let mr = sys.modular(&fp);
    let d = fp.element(point.d);
    let top = sys.top();
    let mut seeds = Vec::new();
    let mut sub = top;
    loop {
        if sub != 0 && !sys.is_zero(sub) {
            seeds.extend(super::solve::keys_in_box(sub, n, dots, rank, dots + rank));
        }
        if sub == 0 {
            break;
        }
        sub = (sub - 1) & top;
    }
    let mut ids: HashMap<Key, u32> = HashMap::new();
    let mut keys: Vec<Key> = Vec::new();
    let mut rows: Vec<Vec<(u32, Fe)>> = Vec::new();
    let mut buf = Vec::new();
    for s in &seeds {
        let pw = mr.powers(s, d);
        for src in 0..mr.rows() {
            buf.clear();
            mr.eval(src, s, &pw, &mut buf).unwrap();
            let mut r = Vec::new();
            for &(k, v) in &buf {
                if sys.is_zero(k.support(n)) {
                    continue;
                }
                let id = *ids.entry(k).or_insert_with(|| {
                    keys.push(k);
                    keys.len() as u32 - 1
                });
                r.push((id, v));
            }
            rows.push(r);
        }
    }
    // order: lines, then mask, then the in-sector hardness
    let mut order: Vec<u32> = (0..keys.len() as u32).collect();
    let hard = |k: &Key| {
        let m = k.support(n);
        let (dd, rr) = k.dots_rank(n);
        (m.count_ones(), m, dd + rr, rr, dd, k.0)
    };
    order.sort_by_key(|&i| hard(&keys[i as usize]));
    let mut pos = vec![0u32; keys.len()];
    for (r, &i) in order.iter().enumerate() {
        pos[i as usize] = r as u32;
    }
    rows.sort_by_key(|r| (r.iter().map(|&(c, _)| pos[c as usize]).max().unwrap_or(0), r.len()));
    let mut ech = super::elim::Echelon::new(fp.clone(), false);
    ech.grow(keys.len());
    for (i, r) in rows.iter().enumerate() {
        ech.add(i as u32, r, &pos);
    }
    targets
        .iter()
        .map(|t| {
            let c = ids[t];
            ech.back(c, &pos, None)
                .into_iter()
                .map(|(c, v)| (keys[c as usize], fp.value(v)))
                .collect()
        })
        .collect()
}

fn family_map(sol: &Solution, i: usize) -> BTreeMap<Key, u64> {
    sol.coefficients[i]
        .iter()
        .map(|(m, v)| match m {
            MasterRef::Family(k) => (*k, *v),
            MasterRef::External(_) => panic!("external master"),
        })
        .collect()
}

fn kite_targets() -> Vec<Key> {
    let mut t = Vec::new();
    for i in 0..5 {
        let mut k = [1i64; 5];
        k[i] = 2;
        t.push(key(&k));
        for j in i..5 {
            let mut k2 = k;
            k2[j] += 1;
            t.push(key(&k2));
        }
    }
    t.push(key(&[1, 1, 1, 1, 1]));
    t.push(key(&[2, 1, 0, 1, 1]));
    t.push(key(&[1, 1, 1, 1, -1]));
    t.sort();
    t.dedup();
    t
}

#[test]
fn kite_equals_a_global_laporta_and_replays() {
    let sys = system(KITE, false);
    let p1 = Point::rational(37, 7, ENGINE_PRIME).unwrap();
    let targets = kite_targets();
    let (plan, sol, stats) = learn(&sys, &targets, p1, &options(SymmetryMode::None), &never, None).unwrap();
    assert!(plan.blocks.len() > 1, "sub-sectors are solved");
    assert!(stats.blocks.iter().all(|b| b.kept <= b.rows));
    let reference = global_laporta(&sys, &targets, p1, 4, 2);
    for (i, t) in targets.iter().enumerate() {
        assert_eq!(family_map(&sol, i), reference[i], "target {t:?}");
    }
    // the plan file round trip, and a replay at a second point equals a fresh solve there
    let mut text = Vec::new();
    plan.write(&mut text).unwrap();
    let back = Plan::read(std::io::Cursor::new(text)).unwrap();
    assert_eq!(back, plan);
    let p2 = Point::rational(-29, 3, (1u64 << 62) - 57).unwrap();
    let (replayed, _) = replay(&sys, &back, p2, None).unwrap();
    let (_, fresh, _) = learn(&sys, &targets, p2, &options(SymmetryMode::None), &never, None).unwrap();
    assert_eq!(replayed, fresh);
    // the bounding-box seeds give the same masters and coefficients
    let boxed = LearnOptions {
        seeds: SeedMode::Box,
        ..options(SymmetryMode::None)
    };
    let (_, fresh_box, _) = learn(&sys, &targets, p2, &boxed, &never, None).unwrap();
    assert_eq!(fresh_box, fresh);
    let reference2 = global_laporta(&sys, &targets, p2, 4, 2);
    for i in 0..targets.len() {
        assert_eq!(family_map(&replayed, i), reference2[i]);
    }
}

#[test]
fn sunset_symmetry_rows_agree_with_plain_ibp() {
    // k1 <-> k2: slots 0<->1 and 3<->4 (line 2 is fixed)
    let pairs = [
        (key(&[1, 1, 1, -1, 0]), key(&[1, 1, 1, 0, -1])),
        (key(&[2, 1, 1, 0, 0]), key(&[1, 2, 1, 0, 0])),
        (key(&[2, 1, 1, -2, 0]), key(&[1, 2, 1, 0, -2])),
        (key(&[1, 3, 1, -1, -1]), key(&[3, 1, 1, -1, -1])),
    ];
    let targets: Vec<Key> = pairs.iter().flat_map(|(a, b)| [*a, *b]).collect();
    let p = Point::rational(19, 13, ENGINE_PRIME).unwrap();
    let plain = learn(&system(SUNSET, false), &targets, p, &options(SymmetryMode::None), &never, None).unwrap().1;
    let sys = system(SUNSET, true);
    assert!(!sys.actions(sys.top()).is_empty(), "the sunset has automorphisms");
    let (plan, sym, _) = learn(&sys, &targets, p, &options(SymmetryMode::All), &never, None).unwrap();
    assert_eq!(sym, plain);
    for i in 0..pairs.len() {
        assert_eq!(sym.coefficients[2 * i], sym.coefficients[2 * i + 1], "pair {i}");
    }
    let _ = plan;
}

/// Serves sub-sectors by a separate solve of the same family: the served result must equal the unserved one.
struct SelfServer<'a> {
    sys: &'a System,
    names: Vec<MasterRef>,
    ids: HashMap<MasterRef, u32>,
}

impl SectorServer for SelfServer<'_> {
    fn serve(&mut self, _sector: u32, keys: &[Key], point: Point) -> Result<Vec<Vec<(u32, u64)>>, DirectError> {
        let (_, sol, _) = learn(self.sys, keys, point, &options(SymmetryMode::None), &never, None)?;
        Ok(sol
            .coefficients
            .iter()
            .map(|c| {
                c.iter()
                    .map(|(m, v)| {
                        let id = *self.ids.entry(*m).or_insert_with(|| {
                            self.names.push(*m);
                            self.names.len() as u32 - 1
                        });
                        (id, *v)
                    })
                    .collect()
            })
            .collect())
    }
    fn external_name(&self, id: u32) -> String {
        format!("{:?}", self.names[id as usize])
    }
}

#[test]
fn served_sub_sectors_give_the_same_solution() {
    let sys = system(KITE, false);
    let p = Point::rational(23, 11, ENGINE_PRIME).unwrap();
    let targets = kite_targets();
    let (_, plain, _) = learn(&sys, &targets, p, &options(SymmetryMode::None), &never, None).unwrap();
    let top = sys.top();
    let four_lines = |m: u32| m.count_ones() == 4 && m != top;
    let mut server = SelfServer {
        sys: &sys,
        names: Vec::new(),
        ids: HashMap::new(),
    };
    let (plan, served, _) = learn(&sys, &targets, p, &options(SymmetryMode::None), &four_lines, Some(&mut server)).unwrap();
    assert!(plan.blocks.iter().any(|b| b.served));
    for i in 0..targets.len() {
        let mapped: BTreeMap<MasterRef, u64> = served.coefficients[i]
            .iter()
            .map(|(m, v)| match m {
                MasterRef::External(id) => (server.names[*id as usize], *v),
                other => (*other, *v),
            })
            .fold(BTreeMap::new(), |mut acc, (m, v)| {
                let e = acc.entry(m).or_insert(0u64);
                *e = ((*e as u128 + v as u128) % ENGINE_PRIME as u128) as u64;
                acc
            });
        let mapped: BTreeMap<MasterRef, u64> = mapped.into_iter().filter(|(_, v)| *v != 0).collect();
        let want: BTreeMap<MasterRef, u64> = plain.coefficients[i].iter().copied().collect();
        assert_eq!(mapped, want, "target {:?}", targets[i]);
    }
}

#[test]
fn a_bound_names_the_sector_and_the_integral() {
    let sys = system(KITE, false);
    let p = Point::engine();
    let o = LearnOptions {
        max_seeds: 3,
        symmetry: SymmetryMode::None,
        ..Default::default()
    };
    let err = learn(&sys, &[key(&[3, 1, 1, 1, 1])], p, &o, &never, None).unwrap_err();
    match err {
        DirectError::NotClosed { sector, integral, .. } => {
            assert_eq!(sector, "11111");
            assert!(!integral.is_empty());
        }
        other => panic!("{other}"),
    }
}

#[test]
fn plan_refuses_another_version() {
    let text = format!(
        "{}\n",
        serde_json::json!({"schema": PLAN_SCHEMA, "version": PLAN_VERSION + 1, "arity": 2})
    );
    assert!(Plan::read(std::io::Cursor::new(text)).is_err());
}
