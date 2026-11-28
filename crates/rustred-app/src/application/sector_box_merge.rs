//! Merge of sector-box cut runs at explicit points (`cut_classes` / `merge_runs` of `sector-box-reduce`).
//!
//! Each run determines the masters of its region (the sectors containing a cut of its `region.cuts`; all non-zero
//! sectors without cuts) in the basis of its router (IBP + the family's automorphism group for `orbit`, IBP only for
//! `identity`); its coefficients are the uncut ones only if every same-level relation cluster lies wholly inside or
//! outside the region, which is not checked (hence `unverified_cuts`, and no merge says `complete: true`). The merge takes, for every master, the values of the
//! runs whose region contains the master's sector; every such run must give the same value for every target
//! (a master a covering run does not list has coefficient zero there). A value is written only when determined;
//! the caller has checked beforehand that every reachable non-zero sector lies in some region, or labels the result
//! incomplete with the sectors that are not.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::AppError;

/// One run's table at one explicit point.
pub(super) struct RunTable {
    pub dir: PathBuf,
    /// Region cuts as sector bits; `None` = every non-zero sector.
    pub region: Option<Vec<u64>>,
    pub prime: String,
    pub point: Value,
    pub masters: Vec<Vec<i64>>,
    /// target -> master -> value (decimal residue), non-zero entries only.
    pub rules: BTreeMap<Vec<i64>, BTreeMap<Vec<i64>, String>>,
}

pub(super) fn bits_of(key: &[i64]) -> u64 {
    key.iter()
        .enumerate()
        .filter(|(_, p)| **p > 0)
        .map(|(slot, _)| 1u64 << slot)
        .sum()
}

pub(super) fn in_region(region: &Option<Vec<u64>>, bits: u64) -> bool {
    match region {
        None => true,
        Some(cuts) => cuts.iter().any(|&c| c & !bits == 0),
    }
}

fn read(path: &Path) -> Result<Value, AppError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| AppError::input(format!("cannot read {}: {e}", path.display())))?;
    serde_json::from_str(&text).map_err(|e| AppError::input(format!("{}: {e}", path.display())))
}

/// The region of a run from its `region` block (`cuts` as line lists).
pub(super) fn region_of(block: &Value, dir: &Path) -> Result<Option<Vec<u64>>, AppError> {
    match &block["cuts"] {
        Value::Null => Ok(None),
        Value::Array(cuts) => cuts
            .iter()
            .map(|cut| {
                let lines: Vec<usize> = serde_json::from_value(cut.clone())
                    .map_err(|e| AppError::input(format!("{}: region cut: {e}", dir.display())))?;
                Ok(lines.iter().map(|&l| 1u64 << l).sum())
            })
            .collect::<Result<Vec<u64>, AppError>>()
            .map(Some),
        _ => Err(AppError::input(format!(
            "{}: region block without cuts",
            dir.display()
        ))),
    }
}

/// Read `dir/explicit-<index>.json` of one run.
pub(super) fn read_run_table(dir: &Path, index: usize) -> Result<RunTable, AppError> {
    let path = dir.join(format!("explicit-{index}.json"));
    let body = read(&path)?;
    if body["schema"] != "rustred.sector-box-explicit.v1" {
        return Err(AppError::input(format!(
            "{}: not a sector-box explicit file",
            path.display()
        )));
    }
    let region = region_of(&body["region"], dir).map_err(|_| {
        AppError::input(format!(
            "{}: no region block (written before solve-cut); cannot tell what the run determines",
            path.display()
        ))
    })?;
    let masters: Vec<Vec<i64>> = serde_json::from_value(body["masters"].clone())
        .map_err(|e| AppError::input(format!("{}: masters: {e}", path.display())))?;
    let mut rules = BTreeMap::new();
    for rule in body["rules"].as_array().into_iter().flatten() {
        let target: Vec<i64> = serde_json::from_value(rule["target"].clone())
            .map_err(|e| AppError::input(format!("{}: target: {e}", path.display())))?;
        let mut terms = BTreeMap::new();
        for term in rule["terms"].as_array().into_iter().flatten() {
            let (master, value): (Vec<i64>, String) = serde_json::from_value(term.clone())
                .map_err(|e| AppError::input(format!("{}: term: {e}", path.display())))?;
            if value != "0" {
                terms.insert(master, value);
            }
        }
        if rules.insert(target.clone(), terms).is_some() {
            return Err(AppError::input(format!(
                "{}: target {target:?} twice",
                path.display()
            )));
        }
    }
    Ok(RunTable {
        dir: dir.to_path_buf(),
        region,
        prime: body["prime"].as_str().unwrap_or_default().to_string(),
        point: body["point"].clone(),
        masters,
        rules,
    })
}

/// Merge the runs' tables at one point. `targets` are the request's targets; `undetermined` the reachable non-zero
/// sectors in no region (line lists; empty for a complete merge).
pub(super) fn merge_point(
    runs: &[RunTable],
    targets: &[Vec<i64>],
    undetermined: &[Vec<usize>],
) -> Result<Value, AppError> {
    let first = runs
        .first()
        .ok_or_else(|| AppError::input("merge: no runs"))?;
    for run in runs {
        if run.prime != first.prime || run.point != first.point {
            return Err(AppError::input(format!(
                "merge: {} has point {} mod {}, {} has {} mod {}",
                run.dir.display(),
                run.point,
                run.prime,
                first.dir.display(),
                first.point,
                first.prime
            )));
        }
        let mine: BTreeSet<&Vec<i64>> = run.rules.keys().collect();
        let wanted: BTreeSet<&Vec<i64>> = targets.iter().collect();
        if mine != wanted {
            return Err(AppError::input(format!(
                "merge: {} was run for other targets ({} vs {} requested)",
                run.dir.display(),
                mine.len(),
                wanted.len()
            )));
        }
        for master in &run.masters {
            if !in_region(&run.region, bits_of(master)) {
                return Err(AppError::input(format!(
                    "merge: {} lists master {master:?} outside its own region",
                    run.dir.display()
                )));
            }
        }
    }
    let masters: BTreeSet<Vec<i64>> = runs
        .iter()
        .flat_map(|r| r.masters.iter().cloned())
        .collect();
    let mut merged: BTreeMap<Vec<i64>, BTreeMap<Vec<i64>, String>> = targets
        .iter()
        .map(|t| (t.clone(), BTreeMap::new()))
        .collect();
    let mut sources = Vec::new();
    for master in &masters {
        let bits = bits_of(master);
        let covering: Vec<&RunTable> = runs.iter().filter(|r| in_region(&r.region, bits)).collect();
        sources.push(json!({"master": master, "runs": covering.len()}));
        for target in targets {
            let mut value: Option<(&str, &Path)> = None;
            for run in &covering {
                let here = run.rules[target].get(master).map_or("0", String::as_str);
                match value {
                    None => value = Some((here, &run.dir)),
                    Some((seen, dir)) if seen != here => {
                        return Err(AppError::execution(format!(
                            "merge: inconsistent coefficient of master {master:?} in target {target:?}: {seen} in {} \
                             but {here} in {} (a run is not closed, or the cut semantics is violated)",
                            dir.display(),
                            run.dir.display()
                        )));
                    }
                    _ => {}
                }
            }
            if let Some((value, _)) = value
                && value != "0"
            {
                merged
                    .get_mut(target)
                    .expect("target registered")
                    .insert(master.clone(), value.to_string());
            }
        }
    }
    let mut ordered: Vec<&Vec<i64>> = masters.iter().collect();
    ordered.sort_by_key(|m| (std::cmp::Reverse(bits_of(m).count_ones()), (*m).clone()));
    let rules: Vec<Value> = targets
        .iter()
        .map(|t| {
            json!({"target": t, "terms": merged[t].iter().map(|(m, v)| json!([m, v])).collect::<Vec<_>>()})
        })
        .collect();
    Ok(json!({
        "schema": "rustred.sector-box-explicit.v1",
        "prime": first.prime,
        "point": first.point,
        "masters": ordered,
        "rules": rules,
        // solve-t266 (gate of c9a2f178d): never complete; `spanning` says whether every reachable sector is covered.
        "complete": false,
        "spanning": undetermined.is_empty(),
        "exactness": super::sector_box::UNVERIFIED_CUTS_EXACTNESS,
        "undetermined_sectors": undetermined,
        "merge": {
            "runs": runs.iter().map(|r| r.dir.display().to_string()).collect::<Vec<_>>(),
            "covering_runs_per_master": sources,
        },
    }))
}
