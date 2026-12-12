//! Writes Symbolica save-format-6 fixtures with the 394f6e16d fork, plus the
//! values the fork computes for them (canonical strings, exact evaluations,
//! exact float values, symbol attributes), for the format-11 import tests of
//! `rustred-symbolica-migrate`.
//!
//!   fmt6-fixturegen <output-dir>
//!
//! Every symbol lives in the namespace `fx`, so names do not depend on the
//! crate that reads them.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use symbolica::atom::{Atom, AtomCore, AtomView, Symbol, SymbolAttribute, SymbolBuilder, UserData, UserDataKey};
use symbolica::coefficient::{Coefficient, CoefficientView};
use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
use symbolica::domains::float::{Complex, Float};
use symbolica::domains::integer::{Integer, Z};
use symbolica::domains::rational::Rational;
use symbolica::domains::rational_polynomial::RationalPolynomial;
use symbolica::state::State;
use symbolica::{parse, wrap_symbol};

fn sym(name: &str, attrs: &[SymbolAttribute]) -> Symbol {
    SymbolBuilder::new(wrap_symbol!(name))
        .with_attributes(attrs.to_vec())
        .build()
        .unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn get(name: &str) -> Symbol {
    SymbolBuilder::new(wrap_symbol!(name))
        .build()
        .unwrap_or_else(|e| panic!("{name}: {e}"))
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
    json!({
        "name": s.get_name(),
        "wildcard_level": s.get_wildcard_level(),
        "symmetric": s.is_symmetric(), "antisymmetric": s.is_antisymmetric(),
        "cyclesymmetric": s.is_cyclesymmetric(), "linear": s.is_linear(), "flat": s.is_flat(),
        "scalar": s.is_scalar(), "real": s.is_real(), "integer": s.is_integer(), "positive": s.is_positive(),
        "tags": s.get_tags(), "aliases": s.get_aliases(),
        "user_data": user_data_string(s.get_data()),
    })
}

fn float_record(f: &Float) -> Value {
    json!({"prec": f.prec(), "value": match f.try_to_rational() {
        Some(r) => r.to_string(),
        None => format!("special:{f}"),
    }})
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

fn floats_of(a: &Atom) -> Value {
    if let AtomView::Num(n) = a.as_view()
        && let CoefficientView::Float(re, im) = n.get_coeff_view()
    {
        let (re, im) = (re.to_float(), im.to_float());
        return json!({"re": float_record(&re), "im": float_record(&im)});
    }
    Value::Null
}

/// Substitute every variable symbol by a distinct rational and expand.
fn evaluate(a: &Atom) -> Option<String> {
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
    Some(e.expand().to_canonical_string())
}

fn ratpoly(text: &str) -> Atom {
    let p: RationalPolynomial<_, u16> = parse!(text).to_rational_polynomial(&Z, &Z, ());
    Atom::num(Coefficient::RationalPolynomial(p))
}

fn big(text: &str) -> Integer {
    let (neg, digits) = match text.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, text),
    };
    let mut acc = Integer::from(0);
    for c in digits.bytes() {
        acc = acc * Integer::from(10) + Integer::from((c - b'0') as i64);
    }
    if neg { -acc } else { acc }
}

fn cases() -> Vec<(String, Atom)> {
    let mut v: Vec<(String, Atom)> = Vec::new();
    let mut add = |n: &str, a: Atom| v.push((n.to_owned(), a));
    // Integers around every width and the inline range.
    for i in [0i64, 1, -1, 2, 7, -8, 15, -15, 16, -16, 17, 100, 255, -255, 256, 65535, 65536, -65536,
        1 << 31, (1 << 32) + 1, i64::MAX, i64::MIN, i64::MIN + 1]
    {
        add(&format!("int_{i}"), Atom::num(i));
    }
    add("int_2p63", Atom::num(Integer::from(1i128 << 63)));
    add("int_m2p64", Atom::num(Integer::from(-(1i128 << 64))));
    add("int_2p100", Atom::num(big("1267650600228229401496703205376")));
    add("int_m10p50", Atom::num(big("-100000000000000000000000000000000000000000000000000")));
    // Rationals.
    for (n, d) in [(1i64, 2i64), (-15, 16), (7, 3), (1, 255), (-1, 256), (15, 2), (-31, 2), (i64::MAX, 2), (3, i64::MAX)] {
        add(&format!("rat_{n}_{d}"), Atom::num(Rational::from((n, d))));
    }
    add("rat_2p70_3", Atom::num(Rational::from((big("1180591620717411303424"), Integer::from(3)))));
    add("rat_m1_2p65", Atom::num(Rational::from((Integer::from(-1), big("36893488147419103232")))));
    add("rat_big_big", Atom::num(Rational::from((big("-123456789012345678901234567890"), big("98765432109876543210987")))));
    // Exact complex numbers.
    let c = |re: Rational, im: Rational| Atom::num(Coefficient::Complex(Complex::new(re, im)));
    add("cplx_1_2i", c(Rational::from(1), Rational::from(2)));
    add("cplx_i", c(Rational::from(0), Rational::from(1)));
    add("cplx_m3_4i", c(Rational::from(0), Rational::from((-3, 4))));
    add("cplx_15i", c(Rational::from(0), Rational::from(15)));
    add("cplx_15_m15i", c(Rational::from(15), Rational::from(-15)));
    add("cplx_big", c(Rational::from(big("1180591620717411303424")), Rational::from((1, 3))));
    // Infinities, indeterminate.
    add("inf_complex", Atom::num(Coefficient::complex_infinity()));
    add("inf_dir_1", Atom::num(Coefficient::Infinity(Some(Complex::new(Rational::from(1), Rational::from(0))))));
    add("inf_dir_mi", Atom::num(Coefficient::Infinity(Some(Complex::new(Rational::from(0), Rational::from(-1))))));
    add("indeterminate", Atom::num(Coefficient::indeterminate()));
    // Finite fields.
    let f17 = Zp64::new(17);
    add("ff_17_5", Atom::num(Coefficient::from_finite_field(f17.clone(), f17.to_element(5))));
    let fbig = Zp64::new(2305843009213693951);
    add("ff_m61_big", Atom::num(Coefficient::from_finite_field(fbig.clone(), fbig.to_element(1234567890123456789))));
    add("ff_17_0", Atom::num(Coefficient::from_finite_field(f17.clone(), f17.to_element(0))));
    // Floats.
    let fl = |re: Float, im: Float| Atom::num(Coefficient::Float(Complex::new(re, im)));
    add("float_53_1p5", Atom::num(Float::with_val(53, 1.5)));
    add("float_53_m0p1", Atom::num(Float::with_val(53, -0.1)));
    add("float_200_m0p1", Atom::num(Float::with_val(200, -0.1)));
    add("float_10_3", Atom::num(Float::with_val(10, 3.0)));
    add("float_64_zero", Atom::num(Float::with_val(64, 0.0)));
    add("float_53_tiny", Atom::num(Float::with_val(53, 1e-300)));
    add("float_300_huge", Atom::num(Float::with_val(300, 1.7e308)));
    add("float_1000_third", Atom::num(Float::with_val(1000, 1.0) / Float::with_val(1000, 3.0)));
    add("float_53_cplx", fl(Float::with_val(53, 1.25), Float::with_val(53, -2.5)));
    add("float_53_im_zero_100", fl(Float::with_val(53, 2.0), Float::new(100)));
    add("float_80_im_only", fl(Float::new(80), Float::with_val(80, 0.375)));
    add("float_53_pos_inf", Atom::num(Float::with_val(53, f64::INFINITY)));
    add("float_53_neg_inf", Atom::num(Float::with_val(53, f64::NEG_INFINITY)));
    add("float_53_nan", Atom::num(Float::with_val(53, f64::NAN)));
    // Rational polynomials (variable lists with symbols, functions and powers).
    add("ratpoly_simple", ratpoly("(fx::x+1)/(fx::y-2)"));
    add("ratpoly_bigcoeff", ratpoly("(fx::x+100000000000000000000000000000*fx::y)^3/(fx::x-fx::y)"));
    add("ratpoly_i128", ratpoly("(fx::x+100000000000000000000*fx::y)/(3*fx::x+7)"));
    add("ratpoly_funvars", ratpoly("(fx::f(fx::y)+1)/(exp(fx::x)-fx::f(fx::y)^2)"));
    add("ratpoly_powvar", ratpoly("(fx::x^(1/2)+fx::y)^2/(fx::x^(1/3)-1)"));
    // Symbols with every attribute.
    let x = get("fx::x");
    let y = get("fx::y");
    let z = get("fx::z");
    let _ = (x, y, z);
    let xr = sym("fx::xr", &[SymbolAttribute::Real]);
    let xi = sym("fx::xi", &[SymbolAttribute::Integer]);
    let xp = sym("fx::xp", &[SymbolAttribute::Positive]);
    let xs = sym("fx::xs", &[SymbolAttribute::Scalar]);
    add("var_plain", parse!("fx::x"));
    add("var_attrs", Atom::var(xr) + Atom::var(xi) * Atom::var(xp) - Atom::var(xs));
    let fs = sym("fx::fs", &[SymbolAttribute::Symmetric]);
    let fa = sym("fx::fa", &[SymbolAttribute::Antisymmetric]);
    let fc = sym("fx::fc", &[SymbolAttribute::Cyclesymmetric]);
    let fl_ = sym("fx::fl", &[SymbolAttribute::Linear]);
    let ff = sym("fx::ff", &[SymbolAttribute::Flat]);
    let fsc = sym("fx::fsc", &[SymbolAttribute::Symmetric, SymbolAttribute::Scalar, SymbolAttribute::Real]);
    let _ = (fs, fa, fc, fl_, ff, fsc);
    add("fun_symmetric", parse!("fx::fs(fx::z, fx::y, fx::x, 3, -20)"));
    add("fun_antisymmetric", parse!("fx::fa(fx::z, fx::y, fx::x)"));
    add("fun_cyclesymmetric", parse!("fx::fc(fx::z, fx::x, fx::y, fx::x)"));
    add("fun_linear", parse!("fx::fl(2*fx::x + 3*fx::y*fx::xs, fx::z)"));
    add("fun_flat", parse!("fx::ff(fx::ff(fx::x, fx::y), fx::z)"));
    add("fun_attr_mix", parse!("fx::fsc(fx::y, fx::x)^2 + fx::fsc(fx::x, fx::y)"));
    add("fun_noargs", parse!("fx::g()"));
    add("wildcards", parse!("fx::w_ + fx::v__*fx::u___ + fx::f(fx::w_)"));
    // Tags, aliases, user data.
    let tagged = SymbolBuilder::new(wrap_symbol!("fx::tagged"))
        .with_tags(["fx::t1", "fx::t2"])
        .with_aliases(["fx::tagged_alias"])
        .build()
        .unwrap();
    let mut map = std::collections::HashMap::default();
    map.insert(UserDataKey::Integer(1), UserData::Atom(parse!("fx::x^2+1")));
    map.insert(
        UserDataKey::String("k".into()),
        UserData::List(vec![
            UserData::Integer(5),
            UserData::String("s".into()),
            UserData::Atom(Atom::num(Rational::from((3, 7)))),
            UserData::None,
            UserData::Serialized(vec![1, 2, 3]),
        ]),
    );
    map.insert(UserDataKey::Atom(parse!("fx::y")), UserData::Integer(-4));
    let ud = SymbolBuilder::new(wrap_symbol!("fx::ud"))
        .with_user_data(UserData::Map(map))
        .build()
        .unwrap();
    let ud_atom = SymbolBuilder::new(wrap_symbol!("fx::ud_atom"))
        .with_user_data(UserData::Atom(parse!("fx::x^15*fx::y + 2^70 + 1.5")))
        .build()
        .unwrap();
    add("tags_aliases", Atom::var(tagged) * parse!("fx::x"));
    add("user_data", parse!("fx::ud(fx::x) + fx::ud_atom"));
    let _ = (ud, ud_atom);
    // Built-in functions and constants.
    add("builtins", parse!("exp(fx::x) + log(fx::y) + sin(fx::x)^2 + cos(fx::x)^2 + sqrt(2) + 𝜋 + 𝑒 + conj(fx::z) + abs(fx::x) + 𝑖*fx::x"));
    // Powers.
    for (n, e) in [("p2", "fx::x^2"), ("pm1", "fx::x^-1"), ("p15", "fx::x^15"), ("pm15", "fx::x^-15"), ("p16", "fx::x^16"),
        ("pm16", "fx::x^-16"), ("p0_5", "fx::x^(1/2)"), ("py", "fx::x^fx::y"), ("2px", "2^fx::x"), ("xy3", "(fx::x+fx::y)^3"),
        ("fun2", "fx::f(fx::x)^2"), ("big", "fx::x^100000000000000000000"), ("float", "fx::x^1.5"), ("nested", "(fx::x^2)^fx::y")]
    {
        add(&format!("pow_{n}"), parse!(e));
    }
    // Products and sums.
    add("mul_coeff", parse!("3*fx::x*fx::y"));
    add("mul_neg", parse!("-fx::x"));
    add("mul_half", parse!("fx::x*fx::y*fx::z/2"));
    add("mul_big", parse!("1180591620717411303424*fx::x"));
    add("mul_cplx", parse!("fx::x*𝑖 + 3*𝑖"));
    add("add_const", parse!("fx::x + fx::y + 1"));
    add("add_m15", parse!("fx::x - 15"));
    let mut terms = Vec::new();
    for i in 0..300i64 {
        terms.push(format!("({}/{})*fx::x^{i}", i * 37 - 5000, i + 1));
    }
    add("add_300_terms", parse!(&terms.join("+")));
    let mut terms = Vec::new();
    for i in 0..7000i64 {
        terms.push(format!("{}*fx::f(fx::x,{i})", (i % 31) - 15));
    }
    add("add_7000_terms", parse!(&terms.join("+")));
    let args: Vec<String> = (0..300).map(|i| (i - 150).to_string()).collect();
    add("fun_300_args", parse!(&format!("fx::f({})", args.join(","))));
    let mut deep = parse!("fx::x");
    let f = get("fx::f");
    for i in 0..1500 {
        deep = if i % 3 == 0 {
            symbolica::function!(f, deep)
        } else if i % 3 == 1 {
            deep * parse!("fx::y") + Atom::num(i as i64 % 31 - 15)
        } else {
            deep.pow(Atom::num(2))
        };
    }
    add("deep_nesting", deep);
    add("expanded_poly", parse!("(fx::x+fx::y+fx::z+1)^8").expand());
    add("mixed", parse!("fx::f(fx::x, 1/3, 2.5, -7, 𝑖/2) * fx::y^-3 + fx::g(fx::f(fx::z)^fx::x)"));
    add("ratpoly_in_fun", symbolica::function!(f, ratpoly("(fx::x+1)/(fx::x-1)")));
    add("ff_in_expr", Atom::num(Coefficient::from_finite_field(f17.clone(), f17.to_element(3))) * parse!("fx::x"));
    v
}

fn main() {
    // The 1,500-level nesting case recurses deeply in parse, normalise and expand.
    std::thread::Builder::new()
        .stack_size(1 << 30)
        .spawn(generate)
        .unwrap()
        .join()
        .unwrap();
}

fn generate() {
    let out = std::env::args().nth(1).expect("output directory");
    let out = Path::new(&out);
    fs::create_dir_all(out).unwrap();
    let mut records = Vec::new();
    let cases = cases();
    for (i, (name, a)) in cases.iter().enumerate() {
        let file = format!("{i:03}_{name}.export");
        let mut bytes = Vec::new();
        a.export(&mut bytes).unwrap();
        assert_eq!(&bytes[4..6], &6u16.to_le_bytes());
        fs::write(out.join(&file), &bytes).unwrap();
        let symbols: Vec<Value> = {
            let mut s: Vec<Symbol> = a.get_all_symbols(true).into_iter().collect();
            s.sort_by_key(|s| s.get_name().to_owned());
            s.into_iter().map(symbol_record).collect()
        };
        records.push(json!({
            "name": name, "file": file, "kind": "export",
            "canonical": a.to_canonical_string(),
            "display": format!("{a}"),
            // x^(10^20) at a rational point is out of reach for both versions.
            "eval": if name == "pow_big" { None } else { evaluate(a) },
            "float": floats_of(a),
            "symbols": symbols,
            "bytes": bytes.len(),
        }));
    }
    // Streams beyond Atom::export.
    let parts = [parse!("fx::x^2 + 3"), parse!("fx::f(fx::y, 1/3)"), Atom::num(Float::with_val(53, 0.5))];
    let mut syms = parts[0].get_all_symbols(true);
    for p in &parts[1..] {
        syms.extend(p.get_all_symbols(true));
    }
    // A three-term import stream: Atom::import sums the terms.
    let mut bytes = Vec::new();
    State::export_partial(&mut bytes, syms.clone()).unwrap();
    bytes.extend_from_slice(&3u64.to_le_bytes());
    for p in &parts {
        p.as_view().write(&mut bytes).unwrap();
    }
    fs::write(out.join("stream_multi_term.export"), &bytes).unwrap();
    let sum = &parts[0] + &parts[1] + &parts[2];
    records.push(json!({"name": "multi_term", "file": "stream_multi_term.export", "kind": "export",
        "canonical": sum.to_canonical_string(), "display": format!("{sum}"), "eval": Value::Null,
        "float": Value::Null, "symbols": [], "bytes": bytes.len()}));
    // Zero terms.
    let mut bytes = Vec::new();
    State::export_partial(&mut bytes, Default::default()).unwrap();
    bytes.extend_from_slice(&0u64.to_le_bytes());
    fs::write(out.join("stream_zero_terms.export"), &bytes).unwrap();
    records.push(json!({"name": "zero_terms", "file": "stream_zero_terms.export", "kind": "export",
        "canonical": Atom::num(0).to_canonical_string(), "display": "0", "eval": Value::Null,
        "float": Value::Null, "symbols": [], "bytes": bytes.len()}));
    // State followed by records (no count).
    let mut bytes = Vec::new();
    State::export_partial(&mut bytes, syms.clone()).unwrap();
    for p in &parts {
        p.as_view().write(&mut bytes).unwrap();
    }
    fs::write(out.join("stream_state_records.bin"), &bytes).unwrap();
    records.push(json!({"name": "state_records", "file": "stream_state_records.bin", "kind": "state-records",
        "parts": parts.iter().map(|p| p.to_canonical_string()).collect::<Vec<_>>(), "bytes": bytes.len()}));
    // Records without a state (numbers only), and a bincode Atom.
    let nums = [Atom::num(Rational::from((3, 4))), Atom::num(Integer::from(1i128 << 70)), Atom::num(Float::with_val(64, -2.75)), Atom::num(-7)];
    let mut bytes = Vec::new();
    for p in &nums {
        p.as_view().write(&mut bytes).unwrap();
    }
    fs::write(out.join("stream_records.bin"), &bytes).unwrap();
    records.push(json!({"name": "records", "file": "stream_records.bin", "kind": "records",
        "parts": nums.iter().map(|p| p.to_canonical_string()).collect::<Vec<_>>(), "bytes": bytes.len()}));
    let enc = bincode::encode_to_vec(&nums[1], bincode::config::standard()).unwrap();
    fs::write(out.join("stream_bincode_atom.bin"), &enc).unwrap();
    records.push(json!({"name": "bincode_atom", "file": "stream_bincode_atom.bin", "kind": "records",
        "parts": [nums[1].to_canonical_string()], "bytes": enc.len()}));
    // The full state of this session (every symbol above, user data included).
    let mut bytes = Vec::new();
    State::export(&mut bytes).unwrap();
    fs::write(out.join("stream_state_full.bin"), &bytes).unwrap();
    let all: Vec<Value> = ["fx::x", "fx::xr", "fx::xi", "fx::xp", "fx::xs", "fx::fs", "fx::fa", "fx::fc", "fx::fl", "fx::ff",
        "fx::fsc", "fx::tagged", "fx::ud", "fx::ud_atom", "fx::w_", "fx::v__", "fx::u___"]
        .iter()
        .map(|n| symbol_record(get(n)))
        .collect();
    records.push(json!({"name": "state_full", "file": "stream_state_full.bin", "kind": "state",
        "symbols": all, "bytes": bytes.len()}));
    let doc = json!({
        "generator": "fmt6-fixturegen",
        "symbolica": "394f6e16d (fork, symbolica 3.0.1 pin of RustRed de81d0359)",
        "state_format": 6, "atom_format": 1,
        "cases": records,
    });
    fs::write(out.join("expected.json"), serde_json::to_string_pretty(&doc).unwrap() + "\n").unwrap();
    eprintln!("wrote {} cases to {}", cases.len() + 6, out.display());
}
