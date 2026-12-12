//! Cross-version proof: fixtures exported by Symbolica 394f6e16d (save
//! format 6, see `tests/fixtures/README.md`) are converted and imported by
//! Symbolica b79ed1e55 (save format 11), then compared with what 394f6e16d
//! computed for them: canonical strings, exact evaluations at rational
//! points, exact float values and precisions, symbol attributes and user
//! data. Re-export by b79ed1e55 must be deterministic and round-trip.
//!
//! The negative matrix checks that the converter refuses every truncation,
//! wrong version, wrong atom format, unknown tag and noncanonical number,
//! and never panics on corrupted input.
//!
//! Symbolica keeps one global state per process, so everything runs in one
//! test function, in order.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;
use symbolica::atom::{Atom, AtomCore, AtomView, Symbol, UserData, UserDataKey};
use symbolica::coefficient::CoefficientView;
use symbolica::domains::float::Float;
use symbolica::domains::rational::Rational;
use symbolica::get_symbol;
use symbolica::state::State;
use symbolica_migrate::{BlobKind, Error, convert_blob};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn user_data_string(d: &UserData) -> String {
    match d {
        UserData::None => "none".into(),
        UserData::Integer(i) => format!("int:{i}"),
        UserData::String(s) => format!("str:{s:?}"),
        UserData::Atom(a) => format!("atom:{}", a.to_canonical_string()),
        UserData::List(l) => format!("[{}]", l.iter().map(user_data_string).collect::<Vec<_>>().join(",")),
        UserData::Map(m) => {
            let mut items: Vec<String> = m
                .iter()
                .map(|(k, v)| {
                    let k = match k {
                        UserDataKey::Integer(i) => format!("int:{i}"),
                        UserDataKey::String(s) => format!("str:{s:?}"),
                        UserDataKey::Atom(a) => format!("atom:{}", a.to_canonical_string()),
                    };
                    format!("{k}=>{}", user_data_string(v))
                })
                .collect();
            items.sort();
            format!("{{{}}}", items.join(","))
        }
        UserData::Serialized(b) => format!("bytes:{b:?}"),
        #[allow(unreachable_patterns)]
        _ => "other".into(),
    }
}

fn symbol_record(s: Symbol) -> Value {
    serde_json::json!({
        "name": s.get_name(),
        "wildcard_level": s.get_wildcard_level(),
        "symmetric": s.is_symmetric(), "antisymmetric": s.is_antisymmetric(),
        "cyclesymmetric": s.is_cyclesymmetric(), "linear": s.is_linear(), "flat": s.is_flat(),
        "scalar": s.is_scalar(), "real": s.is_real(), "integer": s.is_integer(), "positive": s.is_positive(),
        "tags": s.get_tags(), "aliases": s.get_aliases(),
        "user_data": user_data_string(s.get_data()),
    })
}

fn has_float(a: AtomView) -> bool {
    match a {
        AtomView::Num(n) => matches!(n.get_coeff_view(), CoefficientView::Float(..)),
        AtomView::Var(_) => false,
        AtomView::Fun(f) => f.iter().any(has_float),
        AtomView::Pow(p) => {
            let (b, e) = p.get_base_exp();
            has_float(b) || has_float(e)
        }
        AtomView::Mul(m) => m.iter().any(has_float),
        AtomView::Add(a) => a.iter().any(has_float),
    }
}

/// The evaluation the fixture generator performed, with b79ed1e55.
fn evaluate(a: &Atom) -> Option<String> {
    evaluate_atom(a).map(|e| e.to_canonical_string())
}

fn evaluate_atom(a: &Atom) -> Option<Atom> {
    if has_float(a.as_view()) {
        return None;
    }
    let vars: BTreeMap<String, Symbol> = a
        .get_all_symbols(false)
        .into_iter()
        .map(|s| (s.get_name().to_owned(), s))
        .collect();
    let mut e = a.clone();
    for (k, (_, s)) in vars.iter().enumerate() {
        let k = k as i64;
        let v = Atom::num(Rational::from((k + 2, 2 * k + 3)));
        e = e.replace(Atom::var(*s).to_pattern()).with(v.to_pattern());
    }
    Some(e.expand())
}

fn float_record(f: &Float) -> Value {
    serde_json::json!({"prec": f.prec(), "value": match f.try_to_rational() {
        Some(r) => r.to_string(),
        None => format!("special:{f}"),
    }})
}

fn floats_of(a: &Atom) -> Value {
    if let AtomView::Num(n) = a.as_view()
        && let CoefficientView::Float(re, im) = n.get_coeff_view()
    {
        return serde_json::json!({"re": float_record(&re.to_float()), "im": float_record(&im.to_float())});
    }
    Value::Null
}

/// Printer changes between 394f6e16d and b79ed1e55, not conversion
/// differences. b79ed1e55 parenthesises a power used as a
/// rational-polynomial variable when it raises it (`(x^(1/6))^3`), where
/// 394f6e16d printed the ambiguous `x^(1/6)^3`. For these cases the imported
/// expression must be the same rational function as the one b79ed1e55
/// builds itself from the generator's input (which orders the variables
/// differently, so the strings differ in term order too).
fn built_natively(name: &str) -> Option<Atom> {
    use symbolica::domains::integer::Z;
    use symbolica::domains::rational_polynomial::RationalPolynomial;
    let ratpoly = |text: &str| {
        let p: RationalPolynomial<_, u16> = symbolica::parse!(text).to_rational_polynomial(&Z, &Z, ());
        Atom::num(symbolica::coefficient::Coefficient::RationalPolynomial(p))
    };
    match name {
        "ratpoly_powvar" => Some(ratpoly("(fx::x^(1/2)+fx::y)^2/(fx::x^(1/3)-1)")),
        _ => None,
    }
}

/// Whether `a - b` is the zero rational function (variables unified by b79ed1e55).
fn same_rational_function(a: &Atom, b: &Atom) -> bool {
    use symbolica::domains::integer::Z;
    use symbolica::domains::rational_polynomial::RationalPolynomial;
    let d: RationalPolynomial<_, u16> = (a - b).to_rational_polynomial(&Z, &Z, ());
    d.numerator.is_zero()
}

/// An empty partial version-11 state, one term: wraps a stateless record.
fn wrap_record(record: &[u8]) -> Vec<u8> {
    let mut v = 0x3787_1367u32.to_le_bytes().to_vec();
    v.extend_from_slice(&11u16.to_le_bytes());
    v.push(!1u8);
    v.extend_from_slice(&[0; 24]);
    v.extend_from_slice(&1u64.to_le_bytes());
    v.extend_from_slice(record);
    v
}

fn split_records(mut b: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let n = u64::from_le_bytes(b[1..9].try_into().unwrap()) as usize;
        out.push(b[..9 + n].to_vec());
        b = &b[9 + n..];
    }
    out
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

#[test]
fn format6_fixtures_convert_and_import_exactly() {
    // The 1,500-level nesting case recurses deeply in normalise and expand.
    std::thread::Builder::new()
        .stack_size(1 << 30)
        .spawn(run_matrix)
        .unwrap()
        .join()
        .unwrap();
}

fn run_matrix() {
    let expected: Value =
        serde_json::from_slice(&std::fs::read(dir().join("expected.json")).expect("fixtures")).unwrap();
    let cases = expected["cases"].as_array().unwrap();
    let mut failures: Vec<String> = Vec::new();
    let mut display_differences = 0;
    let mut printer_changes = 0;
    let mut checked = BTreeMap::<&str, usize>::new();
    let mut converted: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let file = case["file"].as_str().unwrap();
        let kind = case["kind"].as_str().unwrap();
        let src = std::fs::read(dir().join(file)).unwrap();
        let k = BlobKind::parse(kind).unwrap();
        let (out, detected, _) = match convert_blob(&src, k) {
            Ok(r) => r,
            Err(e) => {
                failures.push(format!("{name}: conversion refused: {e}"));
                continue;
            }
        };
        // Determinism and detection.
        let (again, _, _) = convert_blob(&src, None).unwrap();
        if again != out || detected.name() != kind {
            failures.push(format!("{name}: auto-detected conversion differs ({})", detected.name()));
        }
        converted.insert(name.to_owned(), out.clone());
        match kind {
            "export" => {
                let atom = match Atom::import(&mut &out[..], None) {
                    Ok(a) => a,
                    Err(e) => {
                        failures.push(format!("{name}: b79ed1e55 import failed: {e}"));
                        continue;
                    }
                };
                let canonical = atom.to_canonical_string();
                let old = case["canonical"].as_str().unwrap();
                let native = built_natively(name);
                let same = match &native {
                    None => canonical == old,
                    Some(n) => same_rational_function(&atom, n),
                };
                if !same {
                    failures.push(format!(
                        "{name}: canonical differs\n  394f6e16d: {old}\n  b79ed1e55: {canonical}\n  built by b79ed1e55: {:?}",
                        native.as_ref().map(|n| n.to_canonical_string())
                    ));
                }
                if native.is_some() {
                    printer_changes += 1;
                    eprintln!("{name}: printer change, checked against b79ed1e55's own construction:\n  394f6e16d: {old}\n  b79ed1e55: {canonical}");
                }
                *checked.entry("canonical").or_default() += 1;
                if format!("{atom}") != case["display"].as_str().unwrap() {
                    display_differences += 1;
                    eprintln!("{name}: display differs: {:?} vs {:?}", case["display"], format!("{atom}"));
                }
                if !case["eval"].is_null() {
                    let e = evaluate(&atom);
                    let agree = match &native {
                        Some(n) => match (evaluate_atom(&atom), evaluate_atom(n)) {
                            (Some(x), Some(y)) => same_rational_function(&x, &y),
                            _ => false,
                        },
                        None => e.as_deref() == case["eval"].as_str(),
                    };
                    if !agree {
                        failures.push(format!("{name}: evaluation differs: {:?} vs {:?}", case["eval"], e));
                    }
                    *checked.entry("eval").or_default() += 1;
                }
                if !case["float"].is_null() {
                    let f = floats_of(&atom);
                    if f != case["float"] {
                        failures.push(format!("{name}: float differs: {} vs {f}", case["float"]));
                    }
                    *checked.entry("float").or_default() += 1;
                }
                for s in case["symbols"].as_array().unwrap() {
                    let n = s["name"].as_str().unwrap();
                    let got = symbol_record(get_symbol!(n).unwrap());
                    if &got != s {
                        failures.push(format!("{name}: symbol {n} differs:\n  {s}\n  {got}"));
                    }
                    *checked.entry("symbol").or_default() += 1;
                }
                // b79ed1e55 re-export: deterministic, round-trips.
                let mut a1 = Vec::new();
                let mut a2 = Vec::new();
                atom.export(&mut a1).unwrap();
                atom.export(&mut a2).unwrap();
                let back = Atom::import(&mut &a1[..], None).unwrap();
                if a1 != a2 || back != atom || a1[4..6] != 11u16.to_le_bytes() {
                    failures.push(format!("{name}: re-export not deterministic or not round-tripping"));
                }
                *checked.entry("reexport").or_default() += 1;
            }
            "state-records" => {
                let mut r = &out[..];
                let map = State::import(&mut r, None).unwrap();
                for p in case["parts"].as_array().unwrap() {
                    let a = Atom::import_with_map(&mut r, &map).unwrap();
                    if a.to_canonical_string() != p.as_str().unwrap() {
                        failures.push(format!("{name}: part differs: {p} vs {}", a.to_canonical_string()));
                    }
                    *checked.entry("canonical").or_default() += 1;
                }
                assert!(r.is_empty());
            }
            "records" => {
                let parts = case["parts"].as_array().unwrap();
                let recs = split_records(&out);
                assert_eq!(recs.len(), parts.len(), "{name}");
                for (rec, p) in recs.iter().zip(parts) {
                    let a = Atom::import(&mut &wrap_record(rec)[..], None).unwrap();
                    if a.to_canonical_string() != p.as_str().unwrap() {
                        failures.push(format!("{name}: record differs: {p} vs {}", a.to_canonical_string()));
                    }
                    *checked.entry("canonical").or_default() += 1;
                }
            }
            "state" => {
                State::import(&mut &out[..], None).unwrap();
                for s in case["symbols"].as_array().unwrap() {
                    let n = s["name"].as_str().unwrap();
                    let got = symbol_record(get_symbol!(n).unwrap());
                    if &got != s {
                        failures.push(format!("{name}: symbol {n} differs:\n  {s}\n  {got}"));
                    }
                    *checked.entry("symbol").or_default() += 1;
                }
            }
            other => panic!("unknown kind {other}"),
        }
    }
    eprintln!(
        "checked {checked:?}; printer changes checked natively: {printer_changes}; display differences (informational): {display_differences}"
    );
    assert!(failures.is_empty(), "{} failure(s):\n{}", failures.len(), failures.join("\n"));
    // Every case of the fixture set is compared (float_64_zero normalises to an exact 0).
    assert!(checked["canonical"] >= 123 && checked["eval"] >= 97 && checked["float"] >= 13, "{checked:?}");
    assert!(printer_changes <= 1, "{printer_changes}");

    negative_matrix(cases);
}

fn expect_err(what: &str, r: symbolica_migrate::Result<(Vec<u8>, BlobKind, symbolica_migrate::Stats)>) -> Error {
    match r {
        Ok(_) => panic!("{what}: accepted"),
        Err(e) => e,
    }
}

fn negative_matrix(cases: &[Value]) {
    let exports: Vec<(String, Vec<u8>)> = cases
        .iter()
        .filter(|c| c["kind"] == "export")
        .map(|c| (c["name"].as_str().unwrap().to_owned(), std::fs::read(dir().join(c["file"].as_str().unwrap())).unwrap()))
        .collect();
    let mut refusals = BTreeMap::<&'static str, usize>::new();
    // Every truncation of every export is refused (sampled for large ones).
    for (name, b) in &exports {
        let step = (b.len() / 400).max(1);
        for cut in (0..b.len()).step_by(step) {
            let e = expect_err(&format!("{name} cut at {cut}"), convert_blob(&b[..cut], Some(BlobKind::Export)));
            *refusals.entry(e.kind()).or_default() += 1;
        }
        // Trailing bytes.
        let mut t = b.clone();
        t.push(0);
        let e = expect_err(&format!("{name} + trailing"), convert_blob(&t, Some(BlobKind::Export)));
        *refusals.entry(e.kind()).or_default() += 1;
        // Versions.
        for v in [0u16, 5, 7, 10, 11, u16::MAX] {
            let mut t = b.clone();
            t[4..6].copy_from_slice(&v.to_le_bytes());
            let e = expect_err(&format!("{name} version {v}"), convert_blob(&t, None));
            assert!(matches!(e, Error::UnsupportedStateVersion { found } if found == v), "{name}: {e}");
        }
        let mut t = b.clone();
        t[0] ^= 0xff;
        assert!(convert_blob(&t, Some(BlobKind::Export)).is_err());
    }
    // Atom record format byte: everything but 1 is refused.
    let (_, b) = exports.iter().find(|(n, _)| n == "mul_coeff").unwrap();
    let (out, _, _) = convert_blob(b, None).unwrap();
    let state_len = {
        // The record starts 8 bytes after the state (term count).
        let mut s = Vec::new();
        let (used, _) = symbolica_migrate::state::transcode_state(b, &mut s, &mut Default::default()).unwrap();
        used
    };
    let rec = state_len + 8;
    for f in [0u8, 2, 5, 6, 0xff] {
        let mut t = b.clone();
        t[rec] = f;
        let e = expect_err(&format!("atom format {f}"), convert_blob(&t, Some(BlobKind::Export)));
        assert!(matches!(e, Error::File { ref source, .. } if matches!(**source, Error::UnsupportedAtomFormat { found } if found == f)), "{e}");
    }
    let _ = out;
    // Hand-built atom payloads (format-1 record without state).
    let record = |data: &[u8]| {
        let mut r = vec![1u8];
        r.extend_from_slice(&(data.len() as u64).to_le_bytes());
        r.extend_from_slice(data);
        r
    };
    let bad: &[(&str, &[u8], &str)] = &[
        ("unknown node 0", &[0x00], "unknown-atom-node"),
        ("unknown node 7", &[0x07], "unknown-atom-node"),
        ("numeric flags", &[0x81, 0x01, 0x05], "noncanonical"),
        ("unknown coefficient 0", &[0x01, 0x00, 0x05], "unknown-coefficient"),
        ("unknown coefficient 6", &[0x01, 0x06, 0x05], "unknown-coefficient"),
        ("compact float in format 1", &[0x01, 0x0b, 0x01, 0x05], "unknown-coefficient"),
        ("non-reduced rational", &[0x01, 0x11, 0x02, 0x04], "noncanonical"),
        ("zero denominator", &[0x01, 0x11, 0x02, 0x00], "malformed"),
        ("complex zero imaginary", &[0x01, 0x0a, 0x01, 0x14, 0x01, 0x00], "noncanonical"),
        ("signed var", &[0x02, 0x81, 0x05], "malformed"),
        ("var not normalized", &[0x82, 0x01, 0x05], "noncanonical"),
        ("pow flag in format 1", &[0x0e, 0x02, 0x01, 0x05, 0x01, 0x01, 0x02], "noncanonical"),
        ("fun bad size header", &[0x03, 0x11, 0x01, 0x01], "malformed"),
        ("fun size overflow", &[0x03, 0x01, 0x09, 0x01, 0x05], "truncated"),
        ("mul count > payload", &[0x04, 0x11, 0x05, 0x01, 0x02], "malformed"),
        ("list child overruns", &[0x05, 0x11, 0x01, 0x02, 0x01, 0x01, 0x07], "truncated"),
        ("trailing after atom", &[0x01, 0x01, 0x20, 0x00], "trailing-bytes"),
        ("float zero precision", &[0x01, 0x09, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, b'1', 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, b'0'], "float"),
        ("float bad text", &[0x01, 0x09, 5, 0, 0, 0, 0, 0, 0, 0, 53, 0, 0, 0, b'x', 5, 0, 0, 0, 0, 0, 0, 0, 53, 0, 0, 0, b'0'], "float"),
        ("float too many bits", &[0x01, 0x09, 7, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, b'f', b'f', b'f', 5, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, b'0'], "float"),
    ];
    let mut wrong = Vec::new();
    for (what, data, kind) in bad {
        let e = expect_err(what, convert_blob(&record(data), Some(BlobKind::Records)));
        if e.kind() != *kind {
            wrong.push(format!("{what}: expected {kind}, got {}: {e}", e.kind()));
        }
        *refusals.entry(e.kind()).or_default() += 1;
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Corruption never panics; accepted output always passes the format-11 check
    // (enforced inside the converter) and the b79ed1e55 framing check below.
    let mut rng = Lcg(0x5eed);
    let mut accepted = 0;
    let mut refused = 0;
    let mut imported = 0;
    let mut import_refusals = BTreeMap::<String, usize>::new();
    let mut import_panics = Vec::new();
    for (name, b) in exports.iter().filter(|(_, b)| b.len() < 4096) {
        for _ in 0..200 {
            let mut t = b.clone();
            for _ in 0..1 + rng.next() % 3 {
                let i = (rng.next() as usize) % t.len();
                t[i] ^= 1 << (rng.next() % 8);
            }
            let r = std::panic::catch_unwind(|| convert_blob(&t, Some(BlobKind::Export)));
            match r {
                Err(_) => panic!("{name}: converter panicked on corrupted input"),
                Ok(Ok((out, _, _))) => {
                    accepted += 1;
                    // What the converter accepts, b79ed1e55 must read without
                    // panicking (it may still refuse, e.g. a flipped attribute
                    // bit that conflicts with a symbol defined earlier).
                    match std::panic::catch_unwind(|| Atom::import(&mut &out[..], None)) {
                        Ok(Ok(_)) => imported += 1,
                        Ok(Err(e)) => {
                            *import_refusals.entry(e.to_string().chars().take(60).collect::<String>()).or_default() += 1
                        }
                        Err(_) => import_panics.push(name.clone()),
                    }
                }
                Ok(Err(_)) => refused += 1,
            }
        }
    }
    eprintln!("negative matrix: refusals by kind {refusals:?}; corrupted inputs refused {refused}, accepted {accepted}");
    eprintln!(
        "accepted corrupted inputs: b79ed1e55 imported {imported}, refused {} ({import_refusals:?}), panicked {}",
        import_refusals.values().sum::<usize>(),
        import_panics.len()
    );
    assert!(import_panics.is_empty(), "b79ed1e55 panicked on converted output of corrupted {import_panics:?}");
}
