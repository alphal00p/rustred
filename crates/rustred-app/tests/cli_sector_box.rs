//! `rustred sector-box-reduce`: the CLI against golden eta-derivative
//! reductions produced by the campaign driver of the sector-box engine.
//!
//! Default tests (seconds): the three-loop K6 vacuum family with one massive
//! line deformed by `eta` (2 dimension values, 12 masters), checkpoint
//! resume, the certificate-prime rule, a two-loop family at arity 3 and the
//! input-error contract. Ignored: the four-loop prism family at 68 dimension
//! values; see `prism_4l_eta_derivative_equations_match_the_campaign`.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sector_box");

fn scratch(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rustred-sector-box-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs the CLI on `spec` (written into `dir`); returns the exit code and
/// the report.
fn run(dir: &Path, spec: &Value) -> (i32, Value) {
    let spec_path = dir.join("spec.json");
    std::fs::write(&spec_path, spec.to_string()).unwrap();
    let report_path = dir.join("cli-report.json");
    let output = Command::new(env!("CARGO_BIN_EXE_rustred"))
        .args(["sector-box-reduce", "--spec"])
        .arg(&spec_path)
        .arg("--output")
        .arg(&report_path)
        .arg("--force")
        .output()
        .unwrap();
    let code = output.status.code().unwrap();
    let report = std::fs::read_to_string(&report_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    if code != 0 && report.is_null() {
        eprintln!("stderr: {}", String::from_utf8_lossy(&output.stderr));
    }
    (code, report)
}

/// The exchange-format content that must be identical: parameters, fixed
/// values, coefficient field, ordered masters and every rule as a map
/// integral -> coefficient string (stats, timings, provenance and the family
/// block may differ).
fn content(
    path: &Path,
) -> (
    Value,
    Vec<Value>,
    BTreeMap<String, BTreeMap<String, String>>,
) {
    let solution: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(solution["schema"], "rustred-harness-solution.v1");
    let head = json!([
        solution["parameters"],
        solution["fixed"],
        solution["coefficient_field"]
    ]);
    let masters = solution["masters"].as_array().unwrap().clone();
    let rules = solution["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|rule| {
            let terms = rule["terms"]
                .as_array()
                .unwrap()
                .iter()
                .map(|term| {
                    (
                        term["integral"].to_string(),
                        term["coefficient"].as_str().unwrap().to_string(),
                    )
                })
                .collect();
            (rule["target"].to_string(), terms)
        })
        .collect();
    (head, masters, rules)
}

fn assert_same_solution(produced: &Path, golden: &Path) {
    let (head, masters, rules) = content(produced);
    let (golden_head, golden_masters, golden_rules) = content(golden);
    assert_eq!(head, golden_head, "{}", produced.display());
    assert_eq!(masters, golden_masters, "{}", produced.display());
    assert_eq!(rules.len(), golden_rules.len(), "{}", produced.display());
    assert!(
        rules == golden_rules,
        "rules differ: {}",
        produced.display()
    );
}

/// Every verification prime and the certificate prime lie outside the
/// reconstruction primes of the solution.
fn assert_independent_primes(per_d: &Value) {
    let primes: Vec<u64> = serde_json::from_value(per_d["reconstruction_primes"].clone()).unwrap();
    let verification: Vec<u64> =
        serde_json::from_value(per_d["verification_primes"].clone()).unwrap();
    assert!(!primes.is_empty() && !verification.is_empty());
    assert!(verification.iter().all(|prime| !primes.contains(prime)));
    let certificate = per_d["certificates"]["probabilistic"]["prime"]
        .as_u64()
        .unwrap();
    assert!(!primes.contains(&certificate) && !verification.contains(&certificate));
}

fn k6_spec(dir: &Path) -> Value {
    json!({
        "schema": "rustred.sector-box-reduce-spec.v1",
        "family": format!("{FIXTURES}/k6/family.toml"),
        "out_dir": dir.join("out"),
        "targets": [[1, 1, 1, 1, 1, 1]],
        "preferred": [[1, 1, 1, 1, 1, 1]],
        "derivative_slot": 0,
        "closure_rounds": 8,
        "d_list": ["319999/80000", "37/11"],
        "router": "census-top",
        "seeding": {"kind": "staircase", "s_pad": 0, "d_pad": 0, "max_growth": 0},
        "master_check": "report",
        "lp_gate": false,
        "workers": 2,
        "max_primes": 64,
        "checkpoint_dir": dir.join("ckpt"),
    })
}

/// Three-loop K6 eta family: the same 12 masters and exactly the same
/// reductions (closed under the eta derivative) as the campaign driver at
/// two dimension values; a second run resumes from the checkpoint and
/// reproduces them.
#[test]
fn k6_eta_derivative_equations_match_the_campaign_goldens() {
    let dir = scratch("k6");
    let spec = k6_spec(&dir);
    let (code, report) = run(&dir, &spec);
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["status"], "ok");
    assert_eq!(report["restored_from_checkpoint"], false);
    assert_eq!(report["modular"]["masters"].as_array().unwrap().len(), 12);
    let closure = report["modular"]["closure"].as_array().unwrap();
    assert_eq!(closure.last().unwrap()["added"], 0);
    assert!(closure.len() > 1, "the closure added derivative seeds");
    for value in ["319999_80000", "37_11"] {
        let name = format!("solution-{value}.json");
        assert_same_solution(
            &dir.join("out").join(&name),
            &Path::new(FIXTURES).join("k6").join(&name),
        );
    }
    for per_d in report["per_d"].as_array().unwrap() {
        assert_eq!(per_d["ok"], true);
        assert_independent_primes(per_d);
    }
    // Resume: the modular phase comes from the checkpoint, the probes from
    // the probe log; the solutions are the same.
    let (code, again) = run(&dir, &spec);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["restored_from_checkpoint"], true);
    assert_eq!(again["targets"], report["targets"]);
    assert!(again["per_d"][0]["resumed_probes"].as_u64().unwrap() > 0);
    for value in ["319999_80000", "37_11"] {
        let name = format!("solution-{value}.json");
        assert_same_solution(
            &dir.join("out").join(&name),
            &Path::new(FIXTURES).join("k6").join(&name),
        );
    }
    // Another request (other seeding) does not reuse the checkpoint.
    let mut other = spec.clone();
    other["seeding"]["max_growth"] = json!(1);
    other["d_list"] = json!(["37/11"]);
    let (code, third) = run(&dir, &other);
    assert_eq!(code, 0, "{third}");
    assert_eq!(third["restored_from_checkpoint"], false);
    // A reconstruction prime as the certificate prime is refused: the
    // certificate fails, exit 1, and the solution is kept for diagnosis as
    // `solution-37_11.json.rejected`; the certified `solution-37_11.json`
    // of the earlier run is not replaced.
    let good = std::fs::read(dir.join("out").join("solution-37_11.json")).unwrap();
    let mut reused = spec.clone();
    reused["d_list"] = json!(["37/11"]);
    reused["certificate_prime"] = json!(
        report["per_d"][1]["reconstruction_primes"][0]
            .as_u64()
            .unwrap()
    );
    let (code, verdict) = run(&dir, &reused);
    assert_eq!(code, 1, "{verdict}");
    assert_eq!(verdict["status"], "certificate-failed");
    assert_eq!(
        verdict["per_d"][0]["certificates"]["probabilistic"]["ok"],
        false
    );
    assert_eq!(
        verdict["per_d"][0]["certificates"]["probabilistic"]["verdict"],
        "no-verdict"
    );
    assert_eq!(verdict["per_d"][0]["file"], "solution-37_11.json.rejected");
    assert!(
        dir.join("out")
            .join("solution-37_11.json.rejected")
            .exists()
    );
    assert_eq!(
        std::fs::read(dir.join("out").join("solution-37_11.json")).unwrap(),
        good
    );
    // A solution-*.json glob of the output directory sees only certified
    // solutions, never the rejected one.
    let globbed = |dir: &Path| -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("solution-") && name.ends_with(".json"))
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        globbed(&dir.join("out")),
        vec!["solution-319999_80000.json", "solution-37_11.json"]
    );
    // A later certified run of the same value supersedes the rejected file.
    let mut certified = reused.clone();
    certified["certificate_prime"] = Value::Null;
    let (code, again) = run(&dir, &certified);
    assert_eq!(code, 0, "{again}");
    assert!(
        !dir.join("out")
            .join("solution-37_11.json.rejected")
            .exists()
    );
    assert_eq!(again["per_d"][0]["file"], "solution-37_11.json");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Two loops at arity 3 (a sunrise with one deformed line): the finite-field
/// solution passes the probabilistic and the exact certificate.
#[test]
fn two_loop_sunrise_passes_both_certificates() {
    let dir = scratch("sunrise");
    std::fs::write(
        dir.join("family.toml"),
        r#"schema = "rustred.project.toml.v1"
parameters = ["d", "eta"]

[family]
name = "sunrise_eta"
loop_momenta = ["k1", "k2"]
external_momenta = []
dimension = "d"

[[family.denominators]]
id = "D1"
expression = "k1^2-1-eta"

[[family.denominators]]
id = "D2"
expression = "k2^2-1"

[[family.denominators]]
id = "D3"
expression = "(k1+k2)^2-1"
"#,
    )
    .unwrap();
    let spec = json!({
        "schema": "rustred.sector-box-reduce-spec.v1",
        "family": dir.join("family.toml"),
        "out_dir": dir.join("out"),
        "targets": [[1, 1, 1], [2, 1, 1], [1, 2, 1]],
        "derivative_slot": 0,
        "d_list": ["7/2"],
        "seeding": {"kind": "staircase", "s_pad": 0, "d_pad": 1, "max_growth": 1},
        "lp_gate": false,
        "exact_certificate": true,
    });
    let (code, report) = run(&dir, &spec);
    assert_eq!(code, 0, "{report}");
    let per_d = &report["per_d"][0];
    assert_eq!(per_d["certificates"]["exact"]["ok"], true);
    assert_eq!(per_d["certificates"]["probabilistic"]["ok"], true);
    assert_independent_primes(per_d);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Invalid requests are input errors (exit 4) with no panic; the report
/// says why when the request got far enough to write one.
#[test]
fn invalid_requests_are_input_errors() {
    let dir = scratch("invalid");
    let base = k6_spec(&dir);
    let mut cases: Vec<(&str, Value)> = Vec::new();
    let mut with = |label: &'static str, edit: &dyn Fn(&mut Value)| {
        let mut spec = base.clone();
        edit(&mut spec);
        cases.push((label, spec));
    };
    with("schema", &|s| {
        s["schema"] = json!("rustred.sector-box-reduce-spec.v0")
    });
    with("unknown field", &|s| s["bogus"] = json!(1));
    with("missing family", &|s| {
        s["family"] = json!("/nonexistent/family.toml")
    });
    with("target arity", &|s| s["targets"] = json!([[1, 1, 1]]));
    with("no targets", &|s| s["targets"] = json!([]));
    with("index range", &|s| {
        s["targets"] = json!([[1, 1, 1, 1, 1, 40000]])
    });
    with("empty d_list", &|s| s["d_list"] = json!([]));
    with("zero denominator", &|s| s["d_list"] = json!(["1/0"]));
    with("not a rational", &|s| s["d_list"] = json!(["x"]));
    with("two slashes", &|s| s["d_list"] = json!(["1/2/3"]));
    with("one value twice", &|s| s["d_list"] = json!(["1/2", "2/4"]));
    with("derivative slot", &|s| s["derivative_slot"] = json!(6));
    with("top sector", &|s| s["top_sector"] = json!(64));
    with("router", &|s| s["router"] = json!("global"));
    with("order", &|s| s["order"] = json!("dots-first"));
    with("master check", &|s| s["master_check"] = json!("loose"));
    with("seeding kind", &|s| {
        s["seeding"] = json!({"kind": "hull", "r": 1})
    });
    with("workers", &|s| s["workers"] = json!(0));
    with("free parameter", &|s| s["free"] = json!("d"));
    with("fixed unknown", &|s| s["fixed"] = json!({"m": "1"}));
    with("expected id", &|s| s["expected"] = json!({"top": 1}));
    with("tubes without staircase", &|s| {
        s["seeding"] = json!({"kind": "kira-box", "r": 8, "s": 0, "d": 2});
        s["tubes"] = json!({"min_rank": 1, "halo": 0});
    });
    // The report in `out_dir` is never left at "running": a request that
    // fails after its first write ends with status "failed" and the error.
    let out_report =
        |spec: &Value| PathBuf::from(spec["out_dir"].as_str().unwrap()).join("report.json");
    for (label, spec) in cases {
        let _ = std::fs::remove_file(out_report(&spec));
        let (code, report) = run(&dir, &spec);
        assert_eq!(code, 4, "{label}: {report}");
        if let Ok(text) = std::fs::read_to_string(out_report(&spec)) {
            let written: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(written["status"], "failed", "{label}: {written}");
            assert_eq!(written["error"]["kind"], "input", "{label}: {written}");
        } else {
            assert_ne!(
                label, "index range",
                "the index check runs after the first write"
            );
        }
    }
    // An arity without a compiled dispatch (2 denominators).
    std::fs::write(
        dir.join("two.toml"),
        r#"schema = "rustred.project.toml.v1"
[family]
name = "two"
loop_momenta = ["k1", "k2"]
external_momenta = []
dimension = "d"
[[family.denominators]]
id = "D1"
expression = "k1^2-1"
[[family.denominators]]
id = "D2"
expression = "k2^2-1"
"#,
    )
    .unwrap();
    let mut spec = base.clone();
    spec["family"] = json!(dir.join("two.toml"));
    spec["targets"] = json!([[1, 1]]);
    let (code, _) = run(&dir, &spec);
    assert_eq!(code, 4);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Four-loop prism family (arity 10), 68 dimension values: every solution
/// equals the campaign's. Needs the campaign reference solutions:
/// `RUSTRED_SECTOR_BOX_PRISM_REFERENCE=<dir of solution-*.json>`
/// `cargo test -p rustred-app --release --test cli_sector_box -- --ignored prism`
/// (about 15 s at 2 workers).
#[test]
#[ignore = "four loops; needs RUSTRED_SECTOR_BOX_PRISM_REFERENCE"]
fn prism_4l_eta_derivative_equations_match_the_campaign() {
    let reference = PathBuf::from(
        std::env::var("RUSTRED_SECTOR_BOX_PRISM_REFERENCE")
            .expect("set RUSTRED_SECTOR_BOX_PRISM_REFERENCE to the reference solution directory"),
    );
    let dir = scratch("prism");
    let mut spec: Value = serde_json::from_str(
        &std::fs::read_to_string(Path::new(FIXTURES).join("prism4l/spec.json")).unwrap(),
    )
    .unwrap();
    spec["family"] = json!(format!("{FIXTURES}/prism4l/family.toml"));
    spec["out_dir"] = json!(dir.join("out"));
    let (code, report) = run(&dir, &spec);
    assert_eq!(code, 0, "{report}");
    let values = spec["d_list"].as_array().unwrap();
    assert_eq!(values.len(), 68);
    for (value, per_d) in values.iter().zip(report["per_d"].as_array().unwrap()) {
        let name = format!(
            "solution-{}.json",
            value.as_str().unwrap().replace('/', "_").replace('-', "m")
        );
        assert_same_solution(&dir.join("out").join(&name), &reference.join(&name));
        assert_independent_primes(per_d);
        assert_eq!(per_d["ok"], true);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The default certificate prime is a prime outside the reconstruction
/// primes and distinct from the structure prime.
#[test]
fn default_certificate_prime_is_independent() {
    let prime = rustred_app::DEFAULT_CERTIFICATE_PRIME;
    assert!(symbolica::domains::integer::Integer::from(prime).is_prime(0));
    let list = rustred::algebra::reconstruct::reconstruction_primes(4096);
    assert!(!list.contains(&prime));
    assert_ne!(prime, (1 << 61) - 1);
}

#[test]
fn solution_names_are_file_safe() {
    assert_eq!(
        rustred_app::solution_file_name("319999/80000"),
        "solution-319999_80000.json"
    );
    assert_eq!(
        rustred_app::solution_file_name("-7/2"),
        "solution-m7_2.json"
    );
}

/// `report_supports` (cluster probes): `supports.jsonl` lists every demanded
/// integral once with the masters of its reduced row; every support entry is
/// a master, and a demanded master is its own support.
#[test]
fn supports_list_the_masters_of_each_demanded_integral() {
    let dir = scratch("supports");
    let spec = json!({
        "schema": "rustred.sector-box-reduce-spec.v1",
        "family": format!("{FIXTURES}/p3l_no/family.toml"),
        "out_dir": dir.join("out"),
        "targets": [[1, 1, 1, 1, 1, 1, 1, 1, 0], [1, 1, 1, 1, 1, 1, 1, 2, 0]],
        "derivative_slots": [0],
        "d_list": ["37/11"],
        "free": "z",
        "router": "identity",
        "lp_gate": false,
        "seeding": {"kind": "staircase", "s_pad": 0, "d_pad": 0, "max_growth": 3},
        "workers": 2,
        "modular_only": true,
        "report_supports": true,
    });
    let (code, report) = run(&dir, &spec);
    assert_eq!(code, 0, "{report}");
    let masters: BTreeSet<Vec<i64>> =
        serde_json::from_value(report["modular"]["masters"].clone()).unwrap();
    let text = std::fs::read_to_string(dir.join("out").join("supports.jsonl")).unwrap();
    let mut targets = BTreeSet::new();
    for line in text.lines() {
        let entry: Value = serde_json::from_str(line).unwrap();
        let target: Vec<i64> = serde_json::from_value(entry["target"].clone()).unwrap();
        let support: Vec<Vec<i64>> = serde_json::from_value(entry["support"].clone()).unwrap();
        assert!(targets.insert(target.clone()), "{target:?} listed twice");
        assert!(
            support.iter().all(|m| masters.contains(m)),
            "{target:?}: {support:?}"
        );
        if masters.contains(&target) {
            assert_eq!(support, vec![target.clone()]);
        }
    }
    assert!(targets.len() >= 2, "{text}");
    assert_eq!(
        targets.len() as u64,
        report["modular"]["demand"].as_u64().unwrap()
    );
}

/// `two_pass` (three-loop NO, mass z on line 0, a dotted target): pass 2
/// seeds the derivative closure up front in one rebuilt batch; the masters
/// equal the incremental closure's, and every rule both runs produce is
/// identical (same basis, unique reduced rows). With `two_pass_variants`
/// (rule ii') the basis can only shrink and the closure still closes.
#[test]
fn two_pass_equals_the_incremental_derivative_closure() {
    let base = |dir: &Path| {
        json!({
            "schema": "rustred.sector-box-reduce-spec.v1",
            "family": format!("{FIXTURES}/p3l_no/family.toml"),
            "out_dir": dir.join("out"),
            "targets": [[1, 1, 1, 1, 1, 1, 1, 1, 0], [1, 1, 1, 1, 1, 1, 1, 2, 0]],
            "derivative_slots": [0],
            "d_list": ["37/11"],
            "free": "z",
            "router": "identity",
            "lp_gate": false,
            "seeding": {"kind": "staircase", "s_pad": 0, "d_pad": 0, "max_growth": 3},
            "master_check": "report",
            "workers": 2,
        })
    };
    let dir = scratch("two-pass-ref");
    let (code, report) = run(&dir, &base(&dir));
    assert_eq!(code, 0, "{report}");
    let (masters, rules) = rules_of(&dir.join("out").join("solution-37_11.json"));
    let tdir = scratch("two-pass");
    let mut spec = base(&tdir);
    spec["two_pass"] = json!(true);
    let (code, treport) = run(&tdir, &spec);
    assert_eq!(code, 0, "{treport}");
    assert!(
        treport["modular"]["two_pass"]["masters"].as_u64().unwrap() > 0,
        "{treport}"
    );
    let (tmasters, trules) = rules_of(&tdir.join("out").join("solution-37_11.json"));
    let sorted = |mut m: Vec<Vec<i64>>| {
        m.sort();
        m
    };
    assert_eq!(sorted(masters), sorted(tmasters));
    let mut common = 0;
    for (target, terms) in &rules {
        if let Some(other) = trules.get(target) {
            assert_eq!(terms, other, "rule for {target:?} differs");
            common += 1;
        }
    }
    assert!(common >= 2, "only {common} common rules");
    // With the (ii') variants the basis can only shrink, and the closure closes.
    let vdir = scratch("two-pass-variants");
    let mut spec = base(&vdir);
    spec["two_pass"] = json!(true);
    spec["two_pass_variants"] = json!(true);
    let (code, vreport) = run(&vdir, &spec);
    assert_eq!(code, 0, "{vreport}");
    let (vmasters, _) = rules_of(&vdir.join("out").join("solution-37_11.json"));
    assert!(
        vmasters.len() <= trules_masters_len(&tdir),
        "{} masters with variants",
        vmasters.len()
    );
    assert_eq!(
        vreport["modular"]["closure"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["added"],
        0
    );
}

fn trules_masters_len(dir: &Path) -> usize {
    rules_of(&dir.join("out").join("solution-37_11.json"))
        .0
        .len()
}

/// Two-loop massless propagator family (kite, one external momentum q with
/// q.q = -1, arity 5) with mass z on the rung: the derivative closure in z
/// closes with the six masters of the one-mass kite family and both
/// certificates hold.
#[test]
fn two_loop_one_mass_kite_propagator_family_closes() {
    let dir = scratch("p2l-kite");
    let spec = json!({
        "schema": "rustred.sector-box-reduce-spec.v1",
        "family": format!("{FIXTURES}/p2l_kite/family.toml"),
        "out_dir": dir.join("out"),
        "targets": [[1, 1, 1, 1, 1]],
        "derivative_slot": 1,
        "d_list": ["37/11"],
        "free": "z",
        "seeding": {"kind": "staircase", "s_pad": 0, "d_pad": 0, "max_growth": 3},
        "lp_gate": false,
        "exact_certificate": true,
        "workers": 1,
    });
    let (code, report) = run(&dir, &spec);
    assert_eq!(code, 0, "{report}");
    assert_eq!(
        report["modular"]["masters"].as_array().unwrap().len(),
        6,
        "{report}"
    );
    let closure = report["modular"]["closure"].as_array().unwrap();
    assert_eq!(closure.last().unwrap()["added"], 0);
}

/// One mass on several lines (`derivative_slots`): the all-mass kite
/// (mass z on all five lines) closes under d/dz = sum_s a_s e_s with eight
/// masters; listing the slots in another order gives the same report masters.
#[test]
fn derivative_slots_close_the_all_mass_kite() {
    let spec = |dir: &Path, slots: Value| {
        json!({
            "schema": "rustred.sector-box-reduce-spec.v1",
            "family": format!("{FIXTURES}/p2l_kite/family-allmass.toml"),
            "out_dir": dir.join("out"),
            "targets": [[1, 1, 1, 1, 1]],
            "derivative_slots": slots,
            "d_list": ["37/11"],
            "free": "z",
            "lp_gate": false,
            "workers": 1,
        })
    };
    let dir = scratch("p2l-allmass");
    let (code, report) = run(&dir, &spec(&dir, json!([0, 1, 2, 3, 4])));
    assert_eq!(code, 0, "{report}");
    assert_eq!(
        report["modular"]["masters"].as_array().unwrap().len(),
        8,
        "{report}"
    );
    assert_eq!(
        report["modular"]["closure"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["added"],
        0
    );
    let dir2 = scratch("p2l-allmass-perm");
    let (code2, report2) = run(&dir2, &spec(&dir2, json!([4, 2, 0, 3, 1])));
    assert_eq!(code2, 0);
    assert_eq!(report["modular"]["masters"], report2["modular"]["masters"]);
}

/// `derivative_slots` adds nothing to the checkpoint key when it is empty, so
/// specs without it keep the key they had before the field existed and
/// existing checkpoints are still found; a non-empty field changes the key.
///
/// The key is a hash of the serialised spec (without paths and the
/// finite-field fields) and of the family block, which includes the router
/// fingerprint. The test therefore checks the serialisation itself, and
/// compares keys only with each other, so it holds for any router
/// fingerprint format. (For the record: with the v1 census-router
/// fingerprint, i.e. before the v2 router fingerprint, the K6 spec below,
/// modular phase only, has the key
/// d6a5ee80df8daa08481000be9c3a4b4a191c6c39ef8514c0bea8face09fc131e, the same
/// with and without this change, measured with the pre-field binary.)
#[test]
fn derivative_slots_adds_nothing_to_the_checkpoint_key_when_empty() {
    let serialised = |spec: &Value| -> String {
        let spec: rustred_app::SectorBoxReduceSpec = serde_json::from_value(spec.clone()).unwrap();
        serde_json::to_string(&serde_json::to_value(&spec).unwrap()).unwrap()
    };
    let dir = scratch("key-input");
    let mut without = k6_spec(&dir);
    without["modular_only"] = json!(true);
    let mut empty = without.clone();
    empty["derivative_slots"] = json!([]);
    let mut with_slots = without.clone();
    with_slots["derivative_slots"] = json!([0]);
    // The key input: no entry when empty, byte-identical to no field at all.
    assert!(!serialised(&without).contains("derivative_slots"));
    assert_eq!(serialised(&empty), serialised(&without));
    assert!(serialised(&with_slots).contains("\"derivative_slots\":[0]"));
    // A non-empty field changes the key (keys compared with each other only).
    let binding = |dir: &Path, spec: &Value| -> String {
        let mut spec = spec.clone();
        spec["out_dir"] = json!(dir.join("out"));
        spec["checkpoint_dir"] = json!(dir.join("ckpt"));
        let (code, report) = run(dir, &spec);
        assert_eq!(code, 0, "{report}");
        let saved: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("ckpt").join("modular.json")).unwrap(),
        )
        .unwrap();
        saved["binding"].as_str().unwrap().to_string()
    };
    let plain = binding(&dir, &without);
    let other = scratch("key-input-slots");
    assert_ne!(binding(&other, &with_slots), plain);
    let again = scratch("key-input-empty");
    assert_eq!(binding(&again, &empty), plain);
    for path in [dir, other, again] {
        std::fs::remove_dir_all(path).unwrap();
    }
}

/// Masters and rules (target -> {integral -> coefficient string}) of a solution file.
/// Rules of a solution file: target -> {integral -> coefficient string}.
type Rules = BTreeMap<Vec<i64>, BTreeMap<Vec<i64>, String>>;

fn rules_of(path: &Path) -> (Vec<Vec<i64>>, Rules) {
    let solution: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let masters: Vec<Vec<i64>> = serde_json::from_value(solution["masters"].clone()).unwrap();
    let mut rules = BTreeMap::new();
    for rule in solution["rules"].as_array().unwrap() {
        let target: Vec<i64> = serde_json::from_value(rule["target"].clone()).unwrap();
        let mut terms = BTreeMap::new();
        for term in rule["terms"].as_array().unwrap() {
            let integral: Vec<i64> = serde_json::from_value(term["integral"].clone()).unwrap();
            terms.insert(integral, term["coefficient"].as_str().unwrap().to_string());
        }
        rules.insert(target, terms);
    }
    (masters, rules)
}

fn contains_cut(integral: &[i64], cut: &[usize]) -> bool {
    cut.iter().all(|&slot| integral[slot] > 0)
}

/// Three-loop non-planar propagator family (NO) with mass z on line 0 (arity
/// 9, one external momentum): a reduction on each spanning cut through the
/// massive line (`cut_lines`, sectors without the cut lines are zero) equals
/// the uncut reduction restricted to the cut sectors, rule by rule, with the
/// uncut masters as the common preferred basis.
#[test]
fn cut_reductions_equal_the_uncut_reduction_on_the_cut_sectors() {
    let base = |dir: &Path| {
        json!({
            "schema": "rustred.sector-box-reduce-spec.v1",
            "family": format!("{FIXTURES}/p3l_no/family.toml"),
            "out_dir": dir.join("out"),
            "targets": [[1, 1, 1, 1, 1, 1, 1, 1, 0]],
            "derivative_slots": [0],
            "d_list": ["37/11"],
            "free": "z",
            "router": "identity",
            "lp_gate": true,
            "seeding": {"kind": "staircase", "s_pad": 0, "d_pad": 0, "max_growth": 3},
            "master_check": "report",
            "workers": 2,
        })
    };
    let dir = scratch("cut-uncut");
    let (code, report) = run(&dir, &base(&dir));
    assert_eq!(code, 0, "{report}");
    let (masters, uncut) = rules_of(&dir.join("out").join("solution-37_11.json"));
    // solve-rank (gate 2, R2): an uncut solution carries no region label, a cut solution its region block
    let region_of = |path: &Path| -> Value {
        let file: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        file["provenance"]["extra"]["region"].clone()
    };
    assert!(region_of(&dir.join("out").join("solution-37_11.json")).is_null());
    for cut in [vec![0usize, 4], vec![0, 1, 6], vec![0, 1, 3, 7]] {
        let cdir = scratch(&format!(
            "cut-{}",
            cut.iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join("_")
        ));
        let mut spec = base(&cdir);
        spec["cut_lines"] = json!(cut);
        spec["preferred"] = json!(
            masters
                .iter()
                .filter(|m| contains_cut(m, &cut))
                .collect::<Vec<_>>()
        );
        let (code, report) = run(&cdir, &spec);
        assert_eq!(code, 0, "cut {cut:?}: {report}");
        let (cut_masters, cut_rules) = rules_of(&cdir.join("out").join("solution-37_11.json"));
        let region = region_of(&cdir.join("out").join("solution-37_11.json"));
        assert_eq!(region["complete"], false, "cut {cut:?}: {region}");
        assert!(
            region["exactness"]
                .as_str()
                .unwrap()
                .starts_with("unverified")
        );
        let expected: Vec<Vec<i64>> = masters
            .iter()
            .filter(|m| contains_cut(m, &cut))
            .cloned()
            .collect();
        let mut got = cut_masters.clone();
        got.sort();
        let mut want = expected.clone();
        want.sort();
        assert_eq!(
            got, want,
            "cut {cut:?}: masters differ from the uncut masters of the cut sectors"
        );
        assert!(!cut_rules.is_empty(), "cut {cut:?}: no rules");
        for (target, terms) in &cut_rules {
            assert!(contains_cut(target, &cut));
            let full = uncut.get(target).unwrap_or_else(|| {
                panic!("cut {cut:?}: target {target:?} not in the uncut solution")
            });
            let restricted: BTreeMap<Vec<i64>, String> = full
                .iter()
                .filter(|(integral, _)| contains_cut(integral, &cut))
                .map(|(integral, coefficient)| (integral.clone(), coefficient.clone()))
                .collect();
            assert_eq!(
                terms, &restricted,
                "cut {cut:?}: rule for {target:?} differs"
            );
        }
    }
}

/// Cluster quotients (generator-list router, three-loop NO, mass z on line 0):
/// a union of two up-closures, `cut_generators = [[0, 4], [0, 1, 6]]`, equals
/// the uncut reduction restricted to the sectors that contain at least one
/// generator, rule by rule; and a single generator reproduces the
/// `cut_lines` masters and rules exactly.
#[test]
fn generator_quotients_equal_the_uncut_reduction_on_their_sectors() {
    let base = |dir: &Path| {
        json!({
            "schema": "rustred.sector-box-reduce-spec.v1",
            "family": format!("{FIXTURES}/p3l_no/family.toml"),
            "out_dir": dir.join("out"),
            "targets": [[1, 1, 1, 1, 1, 1, 1, 1, 0]],
            "derivative_slots": [0],
            "d_list": ["37/11"],
            "free": "z",
            "router": "identity",
            "lp_gate": true,
            "seeding": {"kind": "staircase", "s_pad": 0, "d_pad": 0, "max_growth": 3},
            "master_check": "report",
            "workers": 2,
        })
    };
    let dir = scratch("gen-uncut");
    let (code, report) = run(&dir, &base(&dir));
    assert_eq!(code, 0, "{report}");
    let (masters, uncut) = rules_of(&dir.join("out").join("solution-37_11.json"));
    let generators = vec![vec![0usize, 4], vec![0, 1, 6]];
    let keeps = |integral: &[i64]| generators.iter().any(|g| contains_cut(integral, g));
    let gdir = scratch("gen-union");
    let mut spec = base(&gdir);
    spec["cut_generators"] = json!(generators);
    spec["preferred"] = json!(masters.iter().filter(|m| keeps(m)).collect::<Vec<_>>());
    let (code, report) = run(&gdir, &spec);
    assert_eq!(code, 0, "{report}");
    let (gen_masters, gen_rules) = rules_of(&gdir.join("out").join("solution-37_11.json"));
    let mut got = gen_masters.clone();
    got.sort();
    let mut want: Vec<Vec<i64>> = masters.iter().filter(|m| keeps(m)).cloned().collect();
    want.sort();
    assert_eq!(
        got, want,
        "masters differ from the uncut masters of the quotient sectors"
    );
    assert!(!gen_rules.is_empty());
    for (target, terms) in &gen_rules {
        assert!(keeps(target));
        let full = uncut
            .get(target)
            .unwrap_or_else(|| panic!("target {target:?} not in the uncut solution"));
        let restricted: BTreeMap<Vec<i64>, String> = full
            .iter()
            .filter(|(integral, _)| keeps(integral))
            .map(|(integral, coefficient)| (integral.clone(), coefficient.clone()))
            .collect();
        assert_eq!(terms, &restricted, "rule for {target:?} differs");
    }
    // one generator == cut_lines, byte for byte
    let one = vec![0usize, 1, 6];
    let adir = scratch("gen-one-a");
    let mut a = base(&adir);
    a["cut_lines"] = json!(one);
    let bdir = scratch("gen-one-b");
    let mut b = base(&bdir);
    b["cut_generators"] = json!([one]);
    assert_eq!(run(&adir, &a).0, 0);
    assert_eq!(run(&bdir, &b).0, 0);
    let sa = rules_of(&adir.join("out").join("solution-37_11.json"));
    let sb = rules_of(&bdir.join("out").join("solution-37_11.json"));
    assert_eq!(
        sa, sb,
        "a single generator must reproduce the cut_lines masters and rules"
    );
    // exclusive fields
    let cdir = scratch("gen-both");
    let mut c = base(&cdir);
    c["cut_lines"] = json!([0, 4]);
    c["cut_generators"] = json!([[0, 4]]);
    assert_ne!(
        run(&cdir, &c).0,
        0,
        "cut_lines and cut_generators together must be rejected"
    );
}

/// Spec fields added after the first spec schema, at their default value, are
/// not serialised: specs without them keep their checkpoint key.
const UNSET_FIELDS: &[&str] = &[
    "elimination",
    "route_rows",
    "cut_lines",
    "cut_generators",
    "rebuild_rounds",
    "report_supports",
    "two_pass",
    "two_pass_variants",
    "growth_no_inherit",
    "closure_no_own_box",
    "growth_budget_seeds",
    "initial_growth",
    "resume_state",
    "round_state_dir",
    "plan_only",
    "plan_closure_targets",
    "unverified_cuts",
    "growth_inherit",
    "growth_excess_only",
    "explicit_seeds_asymmetric",
    "second_sample",
    "explicit_rows",
    "explicit_reference",
    "release_modular",
    "symmetry_max_rank",
    "automorphism_max_rank",
];

#[test]
fn unset_fields_add_nothing_to_the_key_input() {
    let dir = scratch("key-input-unset");
    let mut spec = k6_spec(&dir);
    spec["modular_only"] = json!(true);
    let parsed: rustred_app::SectorBoxReduceSpec = serde_json::from_value(spec).unwrap();
    let serialised = serde_json::to_string(&serde_json::to_value(&parsed).unwrap()).unwrap();
    for field in UNSET_FIELDS {
        assert!(
            !serialised.contains(&format!("\"{field}\"")),
            "{field} is in the key input"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// `closure_no_own_box`: the derivative closure of a 3L one-mass propagator
/// family with staircase growth closes with fewer (or as many) seeds. On this
/// family the masters and the rules are the same as without the option; in
/// general the option can change the master set (non-minimal, equivalent
/// system), which this test does not cover.
#[test]
fn closure_without_own_boxes_closes_with_fewer_seeds() {
    let base = |dir: &Path| {
        json!({
            "schema": "rustred.sector-box-reduce-spec.v1",
            "family": format!("{FIXTURES}/p3l_no/family.toml"),
            "out_dir": dir.join("out"),
            "targets": [[1, 1, 1, 1, 1, 1, 1, 1, 0], [2, 1, 1, 1, 1, 1, 1, 1, 0]],
            "derivative_slots": [0],
            "d_list": ["37/11"],
            "free": "z",
            "router": "identity",
            "lp_gate": false,
            "rebuild_rounds": true,
            "growth_no_inherit": true,
            "seeding": {"kind": "staircase", "s_pad": 0, "d_pad": 0, "max_growth": 3},
            "master_check": "report",
            "workers": 2,
        })
    };
    let dir = scratch("closure-own-box-ref");
    let (code, report) = run(&dir, &base(&dir));
    assert_eq!(code, 0, "{report}");
    let ddir = scratch("closure-no-own-box");
    let mut spec = base(&ddir);
    spec["closure_no_own_box"] = json!(true);
    let (code, dreport) = run(&ddir, &spec);
    assert_eq!(code, 0, "{dreport}");
    assert_eq!(
        dreport["modular"]["closure"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["added"],
        0
    );
    let seeds = |r: &Value| r["modular"]["seeds"].as_u64().unwrap();
    assert!(
        seeds(&dreport) <= seeds(&report),
        "{} > {} seeds",
        seeds(&dreport),
        seeds(&report)
    );
    let (masters, rules) = rules_of(&dir.join("out").join("solution-37_11.json"));
    let (dmasters, drules) = rules_of(&ddir.join("out").join("solution-37_11.json"));
    let sorted = |mut m: Vec<Vec<i64>>| {
        m.sort();
        m
    };
    assert_eq!(sorted(masters), sorted(dmasters));
    for (target, terms) in &rules {
        if let Some(other) = drules.get(target) {
            assert_eq!(terms, other, "rule for {target:?} differs");
        }
    }
    for path in [dir, ddir] {
        std::fs::remove_dir_all(path).unwrap();
    }
}

/// `plan_only`: the planned first round equals the seeds of the first round of
/// a real run, without eliminating anything; closure targets are reported.
#[test]
fn plan_only_counts_the_seeds_of_the_first_round() {
    let base = |dir: &Path| {
        json!({
            "schema": "rustred.sector-box-reduce-spec.v1",
            "family": format!("{FIXTURES}/p3l_no/family.toml"),
            "out_dir": dir.join("out"),
            "targets": [[1, 1, 1, 1, 1, 1, 1, 1, 0], [2, 1, 1, 1, 1, 1, 1, 1, 0]],
            "derivative_slots": [0],
            "router": "identity",
            "lp_gate": false,
            "rebuild_rounds": true,
            "growth_no_inherit": true,
            "seeding": {"kind": "staircase", "s_pad": 0, "d_pad": 0, "max_growth": 3},
            "master_check": "report",
            "modular_only": true,
            "workers": 2,
        })
    };
    // Reference: the same first round, with neither growth nor closure, run for real.
    let dir = scratch("plan-only-ref");
    let mut reference = base(&dir);
    reference["seeding"]["max_growth"] = json!(0);
    reference
        .as_object_mut()
        .unwrap()
        .remove("derivative_slots");
    let (code, report) = run(&dir, &reference);
    assert_eq!(code, 0, "{report}");
    let first_round = report["modular"]["seeds"].as_u64().unwrap();
    let pdir = scratch("plan-only");
    let mut spec = base(&pdir);
    spec["plan_only"] = json!(true);
    spec.as_object_mut().unwrap().remove("modular_only");
    spec["plan_closure_targets"] = json!([[3, 1, 1, 1, 1, 1, 1, 1, 0]]);
    let (code, plan) = run(&pdir, &spec);
    assert_eq!(code, 0, "{plan}");
    assert_eq!(plan["status"], "plan-only");
    assert_eq!(
        plan["plan"]["first_round_seeds"].as_u64().unwrap(),
        first_round,
        "{plan}"
    );
    assert_eq!(plan["plan"]["closure_demand"], 1, "{plan}");
    assert!(plan["plan"]["seeds"].as_u64().unwrap() >= first_round);
    for path in [dir, pdir] {
        std::fs::remove_dir_all(path).unwrap();
    }
}

/// solve-core: `(target, master) -> value` of an `explicit-<i>.json` file.
fn explicit_values(path: &Path) -> BTreeMap<(Vec<i64>, Vec<i64>), String> {
    let file: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut out = BTreeMap::new();
    for rule in file["rules"].as_array().unwrap() {
        let target: Vec<i64> = serde_json::from_value(rule["target"].clone()).unwrap();
        for term in rule["terms"].as_array().unwrap() {
            let master: Vec<i64> = serde_json::from_value(term[0].clone()).unwrap();
            out.insert(
                (target.clone(), master),
                term[1].as_str().unwrap().to_string(),
            );
        }
    }
    out
}

/// Every key of `sector` (bits over 9 slots) with total dots <= `dots`, numerator rank <= `rank` and
/// lines + dots <= `r` (Kira's box).
fn box_keys(sector: u32, r: i64, rank: i64, dots: i64) -> Vec<Vec<i64>> {
    fn rec(
        slot: usize,
        sector: u32,
        left: (i64, i64),
        cur: &mut Vec<i64>,
        out: &mut Vec<Vec<i64>>,
    ) {
        if slot == 9 {
            out.push(cur.clone());
            return;
        }
        if sector >> slot & 1 == 1 {
            for extra in 0..=left.0 {
                cur.push(1 + extra);
                rec(slot + 1, sector, (left.0 - extra, left.1), cur, out);
                cur.pop();
            }
        } else {
            for extra in 0..=left.1 {
                cur.push(-extra);
                rec(slot + 1, sector, (left.0, left.1 - extra), cur, out);
                cur.pop();
            }
        }
    }
    let lines = i64::from(sector.count_ones());
    let mut out = Vec::new();
    if lines <= r {
        rec(
            0,
            sector,
            (dots.min(r - lines), rank),
            &mut Vec::new(),
            &mut out,
        );
    }
    out
}

/// `explicit_points`, and `explicit_seeds` equal to a Kira box over the corner-only box: the same masters and
/// the same values at the explicit point as the plain Kira-box run (three-loop NO, mass z on line 0).
#[test]
fn explicit_seeds_of_a_box_reproduce_the_box() {
    let base = |dir: &Path| {
        json!({
            "schema": "rustred.sector-box-reduce-spec.v1",
            "family": format!("{FIXTURES}/p3l_no/family.toml"),
            "out_dir": dir.join("out"),
            "targets": [[1, 1, 1, 1, 1, 1, 1, 2, 0], [1, 1, 1, 1, 1, 1, 1, 1, -1]],
            "router": "identity",
            "lp_gate": false,
            "modular_only": true,
            "workers": 2,
            "explicit_points": [{"values": {"d": "37/11", "z": "3/7"}}],
        })
    };
    let dir = scratch("explicit-box");
    let mut spec = base(&dir);
    spec["seeding"] = json!({"kind": "kira-box", "r": 9, "s": 1, "d": 1});
    let (code, report) = run(&dir, &spec);
    assert_eq!(code, 0, "{report}");
    let edir = scratch("explicit-seeds");
    let mut seeds = Vec::new();
    for sector in 1u32..256 {
        seeds.extend(box_keys(sector, 9, 1, 1));
    }
    let mut spec = base(&edir);
    spec["seeding"] = json!({"kind": "kira-box", "r": 8, "s": 0, "d": 0});
    spec["explicit_seeds"] = json!(seeds);
    let (code, ereport) = run(&edir, &spec);
    assert_eq!(code, 0, "{ereport}");
    assert_eq!(report["modular"]["masters"], ereport["modular"]["masters"]);
    // the explicit seeds are not part of the planned regions (`modular.seeds` counts those): the explicit run
    // planned only corner seeds and received the box through `explicit_seeds`
    assert!(
        ereport["modular"]["seeds"].as_u64().unwrap()
            < report["modular"]["seeds"].as_u64().unwrap()
    );
    assert_eq!(
        ereport["explicit_seeds"]["queued"].as_u64().unwrap() as usize,
        seeds.len()
    );
    assert!(
        ereport["modular"]["explicit_seeds_skipped"]
            .as_u64()
            .unwrap()
            > 0
    );
    let plain = explicit_values(&dir.join("out").join("explicit-0.json"));
    assert!(!plain.is_empty());
    assert_eq!(
        plain,
        explicit_values(&edir.join("out").join("explicit-0.json"))
    );
}

/// solve-cut: the sector bits of an integral.
fn sector_of(integral: &[i64]) -> u64 {
    integral
        .iter()
        .enumerate()
        .filter(|(_, p)| **p > 0)
        .map(|(slot, _)| 1u64 << slot)
        .sum()
}

/// solve-cut: the region cuts of an explicit file (`None` = every sector).
fn region_cuts(path: &Path) -> Option<Vec<u64>> {
    let file: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    file["region"]["cuts"].as_array().map(|cuts| {
        cuts.iter()
            .map(|cut| {
                cut.as_array()
                    .unwrap()
                    .iter()
                    .map(|l| 1u64 << l.as_u64().unwrap())
                    .sum()
            })
            .collect()
    })
}

fn explicit_masters(path: &Path) -> BTreeSet<Vec<i64>> {
    let file: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    serde_json::from_value(file["masters"].clone()).unwrap()
}

/// The eleven minimal s-t cuts of the three-loop non-planar graph (slots of `p3l_no`).
const P3L_NO_CUTS: [&[usize]; 11] = [
    &[0, 4],
    &[5, 7],
    &[0, 1, 6],
    &[1, 2, 7],
    &[2, 3, 4],
    &[3, 5, 6],
    &[0, 1, 3, 7],
    &[0, 2, 5, 6],
    &[1, 2, 3, 6],
    &[1, 3, 4, 5],
    &[2, 4, 6, 7],
];

fn orbit_base(dir: &Path) -> Value {
    json!({
        "schema": "rustred.sector-box-reduce-spec.v1",
        "family": format!("{FIXTURES}/p3l_no_massless/family.toml"),
        "out_dir": dir.join("out"),
        "targets": [[1, 1, 1, 1, 1, 1, 1, 2, 0], [1, 1, 1, 1, 1, 1, 1, 1, -1], [1, 1, 1, 1, 1, 1, 1, 1, -2],
                    [2, 1, 1, 1, 1, 1, 1, 1, -1]],
        "router": "orbit",
        "seeding": {"kind": "kira-box", "r": 10, "s": 2, "d": 2},
        "lp_gate": false,
        "modular_only": true,
        "workers": 2,
        "explicit_points": [{"values": {"d": "37/11", "s": "1"}},
                            {"prime": 4611686018427387847u64, "values": {"d": "-29/3", "s": "1"}}],
    })
}

/// solve-cut: cut classes with the orbit router (massless three-loop NO, automorphism group of order 8). Every
/// class run determines exactly the masters of its region (sectors containing an image of its cut under the
/// group), with the uncut values; the merge over the classes of all minimal s-t cuts equals the uncut orbit
/// reduction for every target and every master at two points; an incomplete set is refused, or labelled
/// incomplete on request; `merge_runs` over the class directories reproduces the merge.
#[test]
fn orbit_cut_classes_merge_to_the_uncut_reduction() {
    orbit_classes_merge(false);
}

/// The same with basis cuts (the minimal s-t cuts): the class-preserving census maps join the automorphism group,
/// in the uncut run and in every class run alike.
#[test]
fn orbit_cut_classes_with_basis_cuts_merge_to_the_uncut_reduction() {
    orbit_classes_merge(true);
}

fn orbit_classes_merge(basis: bool) {
    let orbit_base = |dir: &Path| {
        let mut spec = orbit_base(dir);
        if basis {
            spec["basis_cuts"] = json!(P3L_NO_CUTS);
        }
        spec
    };
    let dir = scratch(&format!("orbit-uncut-{basis}"));
    let (code, report) = run(&dir, &orbit_base(&dir));
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["region"]["complete"], true, "{report}");
    // solve-t266 (gate of c9a2f178d): without the opt-in the cut-class path is refused
    let rdir = scratch(&format!("orbit-classes-refused-{basis}"));
    let mut spec = orbit_base(&rdir);
    spec["cut_classes"] = json!(P3L_NO_CUTS);
    let (code, _) = run(&rdir, &spec);
    assert_eq!(
        code, 4,
        "cut_classes without unverified_cuts must be refused"
    );
    let cdir = scratch(&format!("orbit-classes-{basis}"));
    let mut spec = orbit_base(&cdir);
    spec["cut_classes"] = json!(P3L_NO_CUTS);
    spec["unverified_cuts"] = json!(true);
    let (code, creport) = run(&cdir, &spec);
    assert_eq!(code, 0, "{creport}");
    // a merge never claims completeness: it spans, and its exactness is unverified
    assert_eq!(creport["merge"]["complete"], false, "{creport}");
    assert_eq!(creport["merge"]["spanning"], true, "{creport}");
    assert!(
        creport["merge"]["exactness"]
            .as_str()
            .unwrap()
            .starts_with("unverified")
    );
    let classes = creport["classes"].as_array().unwrap();
    let duplicates = creport["duplicate_classes"].as_array().unwrap();
    assert_eq!(classes.len() + duplicates.len(), P3L_NO_CUTS.len());
    assert!(!duplicates.is_empty(), "the group must move some cuts");
    for point in 0..2 {
        let name = format!("explicit-{point}.json");
        let uncut_masters = explicit_masters(&dir.join("out").join(&name));
        let uncut = explicit_values(&dir.join("out").join(&name));
        assert!(!uncut.is_empty());
        // the merge: every master, every target (this massless family has no relation cluster across the regions)
        let merged: Value =
            serde_json::from_str(&std::fs::read_to_string(cdir.join("out").join(&name)).unwrap())
                .unwrap();
        assert_eq!(merged["complete"], false);
        assert_eq!(merged["spanning"], true);
        assert!(
            merged["exactness"]
                .as_str()
                .unwrap()
                .starts_with("unverified")
        );
        assert_eq!(
            explicit_masters(&cdir.join("out").join(&name)),
            uncut_masters
        );
        assert_eq!(explicit_values(&cdir.join("out").join(&name)), uncut);
        // each class: no omission inside its region, nothing outside it
        for class in classes {
            let file = Path::new(class["dir"].as_str().unwrap()).join(&name);
            let cuts = region_cuts(&file).expect("a class run has a region");
            let inside = |m: &Vec<i64>| cuts.iter().any(|&c| c & !sector_of(m) == 0);
            let want: BTreeSet<Vec<i64>> = uncut_masters
                .iter()
                .filter(|m| inside(m))
                .cloned()
                .collect();
            assert_eq!(explicit_masters(&file), want, "{}", file.display());
            let restricted: BTreeMap<_, _> = uncut
                .iter()
                .filter(|((_, m), _)| inside(m))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            assert_eq!(explicit_values(&file), restricted, "{}", file.display());
        }
    }
    // one class does not span: refused before any run, or written as incomplete on request
    let idir = scratch(&format!("orbit-incomplete-{basis}"));
    let mut spec = orbit_base(&idir);
    spec["cut_classes"] = json!([[0, 4]]);
    spec["unverified_cuts"] = json!(true);
    let (code, _) = run(&idir, &spec);
    assert_eq!(code, 4);
    let adir = scratch(&format!("orbit-allow-incomplete-{basis}"));
    let mut spec = orbit_base(&adir);
    spec["cut_classes"] = json!([[0, 4]]);
    spec["allow_incomplete"] = json!(true);
    spec["unverified_cuts"] = json!(true);
    let (code, areport) = run(&adir, &spec);
    assert_eq!(code, 0, "{areport}");
    assert_eq!(areport["merge"]["complete"], false);
    assert_eq!(areport["merge"]["spanning"], false);
    let merged: Value = serde_json::from_str(
        &std::fs::read_to_string(adir.join("out").join("explicit-0.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(merged["complete"], false);
    assert!(
        !merged["undetermined_sectors"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let uncut = explicit_values(&dir.join("out").join("explicit-0.json"));
    for (key, value) in explicit_values(&adir.join("out").join("explicit-0.json")) {
        assert_eq!(uncut.get(&key), Some(&value), "{key:?}");
    }
    // merge_runs over the class directories reproduces the in-process merge
    let mdir = scratch(&format!("orbit-merge-runs-{basis}"));
    let mut spec = orbit_base(&mdir);
    spec["merge_runs"] = json!(classes.iter().map(|c| c["dir"].clone()).collect::<Vec<_>>());
    spec["unverified_cuts"] = json!(true);
    let (code, mreport) = run(&mdir, &spec);
    assert_eq!(code, 0, "{mreport}");
    assert_eq!(
        explicit_values(&mdir.join("out").join("explicit-1.json")),
        explicit_values(&dir.join("out").join("explicit-1.json"))
    );
    for path in [dir, rdir, cdir, idir, adir, mdir] {
        std::fs::remove_dir_all(path).unwrap();
    }
}

/// solve-cut / solve-t266 (gate of c9a2f178d): the massive fixture (mass z on line 0) is where the union merge does not
/// apply (relation clusters of non-nested sectors cross the regions: the gate's class set [[2,3,5,7],[1],[4]] passed the
/// spanning check and wrote `complete: true` with a master silently missing). Orbit cuts and every merge are refused on a
/// family with a massive line, with or without `unverified_cuts`; the identity router's single cut stays available.
#[test]
fn massive_fixture_cuts_and_merges_are_refused() {
    let base = |dir: &Path| {
        let mut spec = orbit_base(dir);
        spec["family"] = json!(format!("{FIXTURES}/p3l_no/family.toml"));
        spec["targets"] = json!([
            [1, 1, 1, 1, 1, 1, 1, 2, 0],
            [1, 1, 1, 1, 1, 1, 1, 1, -1],
            [1, 1, 1, 1, 1, 1, 1, 1, -2]
        ]);
        spec["seeding"] = json!({"kind": "kira-box", "r": 9, "s": 2, "d": 1});
        spec["explicit_points"] = json!([{"values": {"d": "37/11", "z": "3/7"}}]);
        spec
    };
    let mut all: Vec<Vec<usize>> = P3L_NO_CUTS.iter().map(|c| c.to_vec()).collect();
    all.push(vec![0, 1, 3, 5]);
    for (name, router, extra) in [
        (
            "gate-reproducer",
            "orbit",
            json!({"cut_classes": [[2, 3, 5, 7], [1], [4]]}),
        ),
        ("all-classes", "orbit", json!({"cut_classes": all})),
        ("orbit-cut", "orbit", json!({"cut_lines": [0, 4]})),
        (
            "identity-classes",
            "identity",
            json!({"cut_classes": [[2, 3, 5, 7], [1], [4]]}),
        ),
        (
            "identity-merge-runs",
            "identity",
            json!({"merge_runs": ["/nonexistent"]}),
        ),
    ] {
        for opt_in in [false, true] {
            let dir = scratch(&format!("massive-{name}-{opt_in}"));
            let mut spec = base(&dir);
            spec["router"] = json!(router);
            for (key, value) in extra.as_object().unwrap() {
                spec[key] = value.clone();
            }
            if opt_in {
                spec["unverified_cuts"] = json!(true);
            }
            let (code, report) = run(&dir, &spec);
            assert_eq!(
                code, 4,
                "{name} (opt-in {opt_in}) must be refused: {report}"
            );
            assert!(!dir.join("out").join("explicit-0.json").exists());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
    // the identity router's single cut is not a merge: still available (complete false, exactness unverified)
    let dir = scratch("massive-identity-cut");
    let mut spec = base(&dir);
    spec["router"] = json!("identity");
    spec["cut_lines"] = json!([0, 4]);
    let (code, report) = run(&dir, &spec);
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["region"]["complete"], false);
    assert!(
        report["region"]["exactness"]
            .as_str()
            .unwrap()
            .starts_with("unverified")
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// solve-rank (gate 2, R1): a mass that the old test could not see is refused as well: a numeric mass `(k1)^2 - 1`, and a mass
/// equal to the external invariant (`(k1)^2 - z` with `q.q = -z`); the massless fixture with the same graph is accepted.
#[test]
fn numeric_and_external_invariant_masses_refuse_orbit_cuts() {
    let fixture = std::fs::read_to_string(format!("{FIXTURES}/p3l_no/family.toml")).unwrap();
    assert!(fixture.contains("expression = \"(k1)^2-z\""));
    assert!(fixture.contains("value = \"-1\""));
    let numeric = fixture
        .replace("parameters = [\"d\", \"z\"]", "parameters = [\"d\"]")
        .replace("expression = \"(k1)^2-z\"", "expression = \"(k1)^2-1\"");
    let invariant = fixture.replace("value = \"-1\"", "value = \"-z\"");
    for (name, family, point) in [
        ("numeric-mass", numeric, json!({"d": "37/11"})),
        (
            "invariant-mass",
            invariant,
            json!({"d": "37/11", "z": "3/7"}),
        ),
    ] {
        let dir = scratch(&format!("massive-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("family.toml");
        std::fs::write(&path, family).unwrap();
        let mut spec = orbit_base(&dir);
        spec["family"] = json!(path);
        spec["seeding"] = json!({"kind": "kira-box", "r": 9, "s": 1, "d": 1});
        spec["explicit_points"] = json!([{"values": point}]);
        spec["cut_lines"] = json!([0, 4]);
        spec["unverified_cuts"] = json!(true);
        let (code, report) = run(&dir, &spec);
        assert_eq!(code, 4, "{name} must be refused: {report}");
        std::fs::remove_dir_all(dir).unwrap();
    }
    let dir = scratch("massless-orbit-cut-accepted");
    let mut spec = orbit_base(&dir);
    spec["seeding"] = json!({"kind": "kira-box", "r": 9, "s": 1, "d": 1});
    spec["cut_lines"] = json!([0, 4]);
    spec["unverified_cuts"] = json!(true);
    let (code, report) = run(&dir, &spec);
    assert_eq!(code, 0, "{report}");
    std::fs::remove_dir_all(dir).unwrap();
    // only the lines are checked: a numerator slot may be any quadratic form (here k1.k2, no square term)
    let massless =
        std::fs::read_to_string(format!("{FIXTURES}/p3l_no_massless/family.toml")).unwrap();
    assert!(massless.contains("expression = \"(k1-k2)^2\""));
    let dir = scratch("massless-non-square-numerator");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("family.toml");
    std::fs::write(
        &path,
        massless.replace("expression = \"(k1-k2)^2\"", "expression = \"k1*k2\""),
    )
    .unwrap();
    let mut spec = orbit_base(&dir);
    spec["family"] = json!(path);
    spec["seeding"] = json!({"kind": "kira-box", "r": 9, "s": 1, "d": 1});
    spec["cut_lines"] = json!([0, 4]);
    spec["unverified_cuts"] = json!(true);
    let (code, report) = run(&dir, &spec);
    assert_eq!(code, 0, "non-square numerator: {report}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// solve-cut: round 1's `cut_symmetry` (census router projected onto a cut) is withdrawn, and census routers are
/// refused with cuts: their class maps need not map the cut region onto itself.
#[test]
fn cut_symmetry_is_withdrawn_and_census_cuts_are_refused() {
    for (name, extra) in [
        (
            "cutsym",
            json!({"router": "census-top", "cut_lines": [0, 4], "cut_symmetry": true}),
        ),
        (
            "census-cut",
            json!({"router": "census-top", "cut_lines": [0, 4]}),
        ),
        (
            "census-classes",
            json!({"router": "census-top", "cut_classes": [[0, 4]]}),
        ),
    ] {
        let dir = scratch(name);
        let mut spec = orbit_base(&dir);
        for (key, value) in extra.as_object().unwrap() {
            spec[key] = value.clone();
        }
        let (code, report) = run(&dir, &spec);
        assert_eq!(code, 4, "{name}: {report}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// solve-elim: `elimination: "full"` (every pivot column of an inserted row substituted) gives the same masters
/// and the same values at the explicit points as the default lead-only step, with the identity and the census
/// router (three-loop NO, mass z on line 0), at two points and two primes, also with `route_rows` (census router);
/// an unknown value is an input error.
#[test]
fn full_reduction_equals_the_lead_only_elimination() {
    for router in ["identity", "census-top"] {
        let base = |dir: &Path| {
            json!({
                "schema": "rustred.sector-box-reduce-spec.v1",
                "family": format!("{FIXTURES}/p3l_no/family.toml"),
                "out_dir": dir.join("out"),
                "targets": [[1, 1, 1, 1, 1, 1, 1, 2, 0], [1, 1, 1, 1, 1, 1, 1, 1, -1], [2, 1, 1, 1, 1, 1, 1, 1, -1]],
                "router": router,
                "seeding": {"kind": "kira-box", "r": 10, "s": 1, "d": 2},
                "lp_gate": false,
                "modular_only": true,
                "workers": 2,
                "explicit_points": [
                    {"values": {"d": "37/11", "z": "3/7"}},
                    {"prime": 4611686018427387847u64, "values": {"d": "-29/3", "z": "5/2"}}
                ],
            })
        };
        let ldir = scratch(&format!("elim-lead-{router}"));
        // solve-t266: the defaults are now full + route rows (routing routers): ask for the old step explicitly
        let mut spec = base(&ldir);
        spec["elimination"] = json!("lead");
        spec["route_rows"] = json!(false);
        let (code, lead) = run(&ldir, &spec);
        assert_eq!(code, 0, "{lead}");
        let fdir = scratch(&format!("elim-full-{router}"));
        let mut spec = base(&fdir);
        spec["elimination"] = json!("full");
        spec["route_rows"] = json!(false);
        let (code, full) = run(&fdir, &spec);
        assert_eq!(code, 0, "{full}");
        assert_eq!(lead["modular"]["masters"], full["modular"]["masters"]);
        for point in 0..2 {
            let file = format!("explicit-{point}.json");
            let values = explicit_values(&ldir.join("out").join(&file));
            assert!(!values.is_empty());
            assert_eq!(
                values,
                explicit_values(&fdir.join("out").join(&file)),
                "{router} {file}"
            );
        }
        if router == "census-top" {
            // route rows: routed integrals stay columns with one route row each; same masters and values
            for elimination in ["lead", "full"] {
                let rdir = scratch(&format!("elim-route-rows-{elimination}"));
                let mut spec = base(&rdir);
                spec["elimination"] = json!(elimination);
                spec["route_rows"] = json!(true);
                let (code, routed) = run(&rdir, &spec);
                assert_eq!(code, 0, "{routed}");
                assert_eq!(lead["modular"]["masters"], routed["modular"]["masters"]);
                for point in 0..2 {
                    let file = format!("explicit-{point}.json");
                    assert_eq!(
                        explicit_values(&ldir.join("out").join(&file)),
                        explicit_values(&rdir.join("out").join(&file)),
                        "route rows {elimination} {file}"
                    );
                }
            }
        }
    }
    let bad = scratch("elim-unknown");
    let mut spec = json!({
        "schema": "rustred.sector-box-reduce-spec.v1",
        "family": format!("{FIXTURES}/p3l_no/family.toml"),
        "out_dir": bad.join("out"),
        "targets": [[1, 1, 1, 1, 1, 1, 1, 2, 0]],
        "modular_only": true,
    });
    spec["elimination"] = json!("sideways");
    let (code, _) = run(&bad, &spec);
    assert_eq!(code, 4);
}

/// solve-elim (engine request of solve-cut): with the orbit router, explicit seeds whose automorphism images are
/// explicit seeds too are accepted (the automorphism-closure check admits an image that is a seed), and a corner-only
/// box plus the explicit seeds of a symmetric box gives the masters and explicit values of that box; the full step and
/// route rows agree with it (massless three-loop NO).
#[test]
fn orbit_explicit_seeds_closed_under_the_stabiliser_reproduce_the_box() {
    let dir = scratch("orbit-box-plain");
    let mut spec = orbit_base(&dir);
    spec["seeding"] = json!({"kind": "kira-box", "r": 9, "s": 1, "d": 1});
    let (code, plain) = run(&dir, &spec);
    assert_eq!(code, 0, "{plain}");
    let mut seeds = Vec::new();
    for sector in 1u32..256 {
        seeds.extend(box_keys(sector, 9, 1, 1));
    }
    let edir = scratch("orbit-box-explicit");
    let mut spec = orbit_base(&edir);
    spec["seeding"] = json!({"kind": "kira-box", "r": 8, "s": 0, "d": 0});
    spec["explicit_seeds"] = json!(seeds);
    let (code, explicit) = run(&edir, &spec);
    assert_eq!(code, 0, "{explicit}");
    assert_eq!(plain["modular"]["masters"], explicit["modular"]["masters"]);
    for variant in ["full", "full-route-rows"] {
        let vdir = scratch(&format!("orbit-box-{variant}"));
        let mut spec = orbit_base(&vdir);
        spec["seeding"] = json!({"kind": "kira-box", "r": 9, "s": 1, "d": 1});
        spec["elimination"] = json!("full");
        if variant == "full-route-rows" {
            spec["route_rows"] = json!(true);
        }
        let (code, report) = run(&vdir, &spec);
        assert_eq!(code, 0, "{report}");
        assert_eq!(
            plain["modular"]["masters"], report["modular"]["masters"],
            "{variant}"
        );
        for point in 0..2 {
            let file = format!("explicit-{point}.json");
            assert_eq!(
                explicit_values(&dir.join("out").join(&file)),
                explicit_values(&vdir.join("out").join(&file)),
                "{variant} {file}"
            );
        }
    }
    for point in 0..2 {
        let file = format!("explicit-{point}.json");
        let values = explicit_values(&dir.join("out").join(&file));
        assert!(!values.is_empty());
        assert_eq!(
            values,
            explicit_values(&edir.join("out").join(&file)),
            "{file}"
        );
    }
}

/// solve-rank: `symmetry_max_rank` (orbit router): with symmetry only up to rank 1 and the rank-2 seeds of every
/// sector given explicitly (a routed sector's rank-2 integrals are then its own columns, reduced by its own
/// seeds), the masters and the values at two points are those of the plain orbit run with the same box
/// (massless three-loop NO, group of order 8); the field is refused without the orbit router.
#[test]
fn symmetry_below_a_rank_threshold_reproduces_the_orbit_reduction() {
    let dir = scratch("orbit-hybrid-plain");
    let spec = orbit_base(&dir);
    let (code, plain) = run(&dir, &spec);
    assert_eq!(code, 0, "{plain}");
    let mut seeds = Vec::new();
    for sector in 1u32..256 {
        seeds.extend(
            box_keys(sector, 10, 2, 2)
                .into_iter()
                .filter(|key| key.iter().filter(|&&p| p < 0).map(|&p| -p).sum::<i64>() == 2),
        );
    }
    let hdir = scratch("orbit-hybrid-t1");
    let mut spec = orbit_base(&hdir);
    spec["symmetry_max_rank"] = json!(1);
    spec["explicit_seeds"] = json!(seeds);
    spec["explicit_seeds_asymmetric"] = json!(true);
    let (code, hybrid) = run(&hdir, &spec);
    assert_eq!(code, 0, "{hybrid}");
    assert_eq!(plain["modular"]["masters"], hybrid["modular"]["masters"]);
    for point in 0..2 {
        let file = format!("explicit-{point}.json");
        let values = explicit_values(&dir.join("out").join(&file));
        assert!(!values.is_empty());
        assert_eq!(
            values,
            explicit_values(&hdir.join("out").join(&file)),
            "{file}"
        );
    }
    let adir = scratch("orbit-hybrid-automorphism-t1");
    let mut spec = orbit_base(&adir);
    spec["automorphism_max_rank"] = json!(1);
    let (code, rows_only) = run(&adir, &spec);
    assert_eq!(code, 0, "{rows_only}");
    assert_eq!(plain["modular"]["masters"], rows_only["modular"]["masters"]);
    for point in 0..2 {
        let file = format!("explicit-{point}.json");
        assert_eq!(
            explicit_values(&dir.join("out").join(&file)),
            explicit_values(&adir.join("out").join(&file)),
            "automorphism_max_rank {file}"
        );
    }
    let _ = std::fs::remove_dir_all(adir);
    let rdir = scratch("orbit-hybrid-refused");
    let mut spec = orbit_base(&rdir);
    spec["router"] = json!("identity");
    spec["symmetry_max_rank"] = json!(1);
    let (code, _) = run(&rdir, &spec);
    assert_eq!(code, 4);
    for path in [dir, hdir, rdir] {
        let _ = std::fs::remove_dir_all(path);
    }
}

/// solve-t266: explicit points with the selected rows built modulo the prime at the point (`explicit_rows = "zp"`,
/// the default) give exactly the values of the exact rows compiled at the point (`"exact"`), with and without the
/// reference elimination, for the identity, census and orbit routers, the lead and full steps and route rows.
#[test]
fn explicit_rows_modulo_the_prime_equal_the_exact_rows() {
    let configs: [(&str, &str, bool); 4] = [
        ("identity", "lead", false),
        ("census-top", "full", false),
        ("census-top", "full", true),
        ("orbit", "full", true),
    ];
    for (router, elimination, route_rows) in configs {
        let base = |dir: &Path| {
            let mut spec = if router == "orbit" {
                orbit_base(dir)
            } else {
                json!({
                    "schema": "rustred.sector-box-reduce-spec.v1",
                    "family": format!("{FIXTURES}/p3l_no/family.toml"),
                    "out_dir": dir.join("out"),
                    "targets": [[1, 1, 1, 1, 1, 1, 1, 2, 0], [1, 1, 1, 1, 1, 1, 1, 1, -1], [2, 1, 1, 1, 1, 1, 1, 1, -1]],
                    "router": router,
                    "seeding": {"kind": "kira-box", "r": 10, "s": 1, "d": 2},
                    "lp_gate": false,
                    "modular_only": true,
                    "workers": 2,
                    "explicit_points": [
                        {"values": {"d": "37/11", "z": "3/7"}},
                        {"prime": 4611686018427387847u64, "values": {"d": "-29/3", "z": "5/2"}}
                    ],
                })
            };
            spec["elimination"] = json!(elimination);
            spec["route_rows"] = json!(route_rows);
            spec
        };
        let label = format!("{router}-{elimination}-{route_rows}");
        let edir = scratch(&format!("xrows-exact-{label}"));
        let mut spec = base(&edir);
        spec["explicit_rows"] = json!("exact");
        let (code, exact) = run(&edir, &spec);
        assert_eq!(code, 0, "{exact}");
        assert_eq!(exact["explicit_rows"], "exact");
        for reference in [true, false] {
            let zdir = scratch(&format!("xrows-zp-{label}-{reference}"));
            let mut spec = base(&zdir);
            spec["explicit_reference"] = json!(reference);
            let (code, zp) = run(&zdir, &spec);
            assert_eq!(code, 0, "{zp}");
            assert_eq!(zp["explicit_rows"], "zp");
            assert_eq!(zp["explicit_reference"], json!(reference));
            assert_eq!(
                exact["modular"]["masters"], zp["modular"]["masters"],
                "{label}"
            );
            for point in 0..2 {
                let file = format!("explicit-{point}.json");
                let values = explicit_values(&edir.join("out").join(&file));
                assert!(!values.is_empty());
                assert_eq!(
                    values,
                    explicit_values(&zdir.join("out").join(&file)),
                    "{label} {reference} {file}"
                );
            }
        }
    }
    for (rows, reference) in [("exact", false), ("sideways", true)] {
        let bad = scratch(&format!("xrows-bad-{rows}"));
        let mut spec = orbit_base(&bad);
        spec["explicit_rows"] = json!(rows);
        spec["explicit_reference"] = json!(reference);
        let (code, _) = run(&bad, &spec);
        assert_eq!(code, 4, "{rows} {reference}");
    }
}

/// solve-t266: Kira-box growth of the sectors above their expected count. With the expected counts of a closed
/// reference box (massless three-loop NO, orbit router), a box too small to close (`r9 s1 d0`: extra masters in
/// the top and two subsectors) grows exactly the sectors above their count, in their own box or passing the grown
/// dots down, until the masters and the explicit values are the reference's at both points.
#[test]
fn kira_box_growth_closes_the_sectors_above_their_count() {
    let rdir = scratch("kgrow-ref");
    let (code, reference) = run(&rdir, &orbit_base(&rdir));
    assert_eq!(code, 0, "{reference}");
    let masters: Vec<Vec<i64>> =
        serde_json::from_value(reference["modular"]["masters"].clone()).unwrap();
    let mut expected: BTreeMap<String, usize> =
        (1u64..256).map(|bits| (bits.to_string(), 0)).collect();
    for master in &masters {
        *expected.get_mut(&sector_of(master).to_string()).unwrap() += 1;
    }
    let small = |dir: &Path, growth: u8| {
        let mut spec = orbit_base(dir);
        spec["seeding"] = json!({"kind": "kira-box", "r": 9, "s": 1, "d": 0, "max_growth": growth});
        spec["expected"] = json!(expected);
        spec["rebuild_rounds"] = json!(true);
        spec
    };
    let sdir = scratch("kgrow-small");
    let (code, report) = run(&sdir, &small(&sdir, 0));
    assert_eq!(code, 0, "{report}");
    assert!(report["modular"]["masters"].as_array().unwrap().len() > masters.len());
    for inherit in [false, true] {
        let gdir = scratch(&format!("kgrow-{inherit}"));
        let mut spec = small(&gdir, 3);
        if inherit {
            spec["growth_inherit"] = json!(true);
        }
        let (code, grown) = run(&gdir, &spec);
        assert_eq!(code, 0, "{grown}");
        assert_eq!(
            grown["modular"]["masters"], reference["modular"]["masters"],
            "inherit {inherit}"
        );
        assert!(grown["modular"]["rounds"].as_u64().unwrap() >= 2);
        for point in 0..2 {
            let file = format!("explicit-{point}.json");
            assert_eq!(
                explicit_values(&rdir.join("out").join(&file)),
                explicit_values(&gdir.join("out").join(&file)),
                "inherit {inherit} {file}"
            );
        }
    }
    let bad = scratch("kgrow-bad");
    let mut spec = small(&bad, 0);
    spec["growth_inherit"] = json!(true);
    let (code, _) = run(&bad, &spec);
    assert_eq!(code, 4);
}

/// solve-t266: the selection's second-sample master test by the bunch kernel (`second_sample = "kernel"`) gives
/// the masters and explicit values of the default second elimination, with the orbit router and the census router.
#[test]
fn second_sample_kernel_gives_the_masters_of_the_replay() {
    for router in ["orbit", "census-top"] {
        let base = |dir: &Path| {
            let mut spec = orbit_base(dir);
            spec["router"] = json!(router);
            spec["elimination"] = json!("full");
            spec["route_rows"] = json!(true);
            spec
        };
        let rdir = scratch(&format!("second-replay-{router}"));
        let (code, replay) = run(&rdir, &base(&rdir));
        assert_eq!(code, 0, "{replay}");
        let kdir = scratch(&format!("second-kernel-{router}"));
        let mut spec = base(&kdir);
        spec["second_sample"] = json!("kernel");
        let (code, kernel) = run(&kdir, &spec);
        assert_eq!(code, 0, "{kernel}");
        assert_eq!(
            replay["modular"]["masters"], kernel["modular"]["masters"],
            "{router}"
        );
        for point in 0..2 {
            let file = format!("explicit-{point}.json");
            let values = explicit_values(&rdir.join("out").join(&file));
            assert!(!values.is_empty());
            assert_eq!(
                values,
                explicit_values(&kdir.join("out").join(&file)),
                "{router} {file}"
            );
        }
    }
}
