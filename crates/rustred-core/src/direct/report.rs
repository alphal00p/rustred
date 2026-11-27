//! Text and JSON reports of solutions and statistics.

use serde_json::{Value, json};

use super::solve::{BlockStats, LearnStats, MasterRef, ReplayStats, Solution};
use super::mask_text;

fn master_text(m: &MasterRef, n: usize, external: &dyn Fn(u32) -> String) -> String {
    match m {
        MasterRef::Family(k) => format!("I({})", k.text(n)),
        MasterRef::External(id) => external(*id),
    }
}

/// One line per (target, master): `target TAB master TAB coefficient` (a target with no master prints `0`).
pub fn solution_tsv(sol: &Solution, n: usize, external: &dyn Fn(u32) -> String) -> String {
    let mut out = String::new();
    for (t, c) in sol.targets.iter().zip(&sol.coefficients) {
        if c.is_empty() {
            out.push_str(&format!("{}\t-\t0\n", t.text(n)));
        }
        for (m, v) in c {
            out.push_str(&format!("{}\t{}\t{v}\n", t.text(n), master_text(m, n, external)));
        }
    }
    out
}

pub fn solution_json(sol: &Solution, n: usize, external: &dyn Fn(u32) -> String) -> Value {
    let rows: Vec<Value> = sol
        .targets
        .iter()
        .zip(&sol.coefficients)
        .map(|(t, c)| {
            json!({
                "target": t.text(n),
                "terms": c.iter().map(|(m, v)| json!([master_text(m, n, external), v.to_string()])).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({"d": sol.point.d.to_string(), "prime": sol.point.prime.to_string(), "targets": rows})
}

fn block_json(b: &BlockStats, n: usize) -> Value {
    json!({
        "sector": mask_text(b.sector, n), "lines": b.lines, "served": b.served, "demand": b.demand,
        "seeds": b.seeds, "level": b.level, "rows": b.rows, "columns": b.columns, "nnz_in": b.nnz_in,
        "nnz_u": b.nnz_u, "ops": b.ops, "kept": b.kept, "masters": b.masters, "seconds": b.seconds,
    })
}

/// Totals over blocks, per number of lines, and every block.
pub fn learn_stats_json(s: &LearnStats, n: usize) -> Value {
    let sum = |f: &dyn Fn(&BlockStats) -> u64| -> u64 { s.blocks.iter().map(f).sum() };
    let mut by_lines = std::collections::BTreeMap::<u32, [u64; 8]>::new();
    for b in &s.blocks {
        let e = by_lines.entry(b.lines).or_default();
        e[0] += 1;
        e[1] += u64::from(b.served);
        e[2] += b.seeds as u64;
        e[3] += b.rows as u64;
        e[4] += b.kept as u64;
        e[5] += b.nnz_in;
        e[6] += b.nnz_u;
        e[7] += b.demand as u64;
    }
    json!({
        "sectors": s.blocks.len(),
        "served_sectors": s.blocks.iter().filter(|b| b.served).count(),
        "seeds": sum(&|b| b.seeds as u64),
        "rows_generated": sum(&|b| b.rows as u64),
        "rows_kept": sum(&|b| b.kept as u64),
        "nnz_in": sum(&|b| b.nnz_in),
        "nnz_u": sum(&|b| b.nnz_u),
        "ops": sum(&|b| b.ops),
        "demand": sum(&|b| b.demand as u64),
        "seconds_top_down": s.seconds_top_down,
        "peak_rss_bytes": s.peak_rss,
        "by_lines": by_lines.iter().rev().map(|(l, e)| json!({"lines": l, "sectors": e[0], "served": e[1], "seeds": e[2],
            "rows": e[3], "kept": e[4], "nnz_in": e[5], "nnz_u": e[6], "demand": e[7]})).collect::<Vec<_>>(),
        "replay_at_learn_point": replay_stats_json(&s.replay),
        "blocks": s.blocks.iter().map(|b| block_json(b, n)).collect::<Vec<_>>(),
    })
}

pub fn replay_stats_json(s: &ReplayStats) -> Value {
    json!({
        "blocks": s.blocks, "rows": s.rows, "nnz_in": s.nnz_in, "nnz_u": s.nnz_u, "ops": s.ops,
        "served_keys": s.served_keys, "seconds": s.seconds, "seconds_served": s.seconds_served,
        "peak_rss_bytes": s.peak_rss,
    })
}
