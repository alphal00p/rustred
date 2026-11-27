//! The PLAN of a target set: what LEARN keeps, what REPLAY runs.
//!
//! A plan is a list of sector blocks in bottom-up order. A block lists the integrals demanded of its sector (the
//! targets in it and the sub-sector terms of the kept rows of the sectors above), and the rows that express them
//! through masters, in elimination order, each with the pivot column it had when learned. A served block has no
//! rows: its demand goes to the sector server. The file is JSON lines: a header (schema, version constant, family
//! name, arity, number of IBP source rows, targets, preferred masters, the learning point), then one line per block.
//! Validity is decided by the version constant and the header fields only (no digests).

use std::io::{BufRead, Write};

use serde_json::{Value, json};

use super::{DirectError, Key, Point, mask_text};

/// Schema name of a plan file.
pub const PLAN_SCHEMA: &str = "rustred.direct-plan";
/// Version of the plan format and of its replay semantics (row kinds, elimination convention, order of columns).
pub const PLAN_VERSION: u32 = 1;

/// One row of a block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanRow {
    /// IBP source row `source` of the family at `seed`.
    Ibp { seed: Key, source: u32, pivot: Key },
    /// The symmetry relation `I(a) = s I(b)` (`s = -1` when `negative`).
    Sym {
        a: Key,
        b: Key,
        negative: bool,
        pivot: Key,
    },
}

impl PlanRow {
    pub fn pivot(&self) -> &Key {
        match self {
            Self::Ibp { pivot, .. } | Self::Sym { pivot, .. } => pivot,
        }
    }
}

/// One sector block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanBlock {
    pub sector: u32,
    pub served: bool,
    pub demand: Vec<Key>,
    pub rows: Vec<PlanRow>,
    /// The sector's own masters used by the demand (non-pivot columns), sorted.
    pub masters: Vec<Key>,
}

/// A learned plan (see the module documentation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub family: String,
    pub arity: usize,
    pub top: u32,
    pub source_rows: usize,
    pub targets: Vec<Key>,
    pub preferred: Vec<Key>,
    pub master_excess: u32,
    pub learned_at: Point,
    /// Bottom-up.
    pub blocks: Vec<PlanBlock>,
}

impl Plan {
    pub fn rows(&self) -> usize {
        self.blocks.iter().map(|b| b.rows.len()).sum()
    }

    pub fn write(&self, out: &mut impl Write) -> Result<(), DirectError> {
        let n = self.arity;
        let keys = |v: &[Key]| -> Vec<String> { v.iter().map(|k| k.text(n)).collect() };
        let header = json!({
            "schema": PLAN_SCHEMA,
            "version": PLAN_VERSION,
            "family": self.family,
            "arity": n,
            "top": mask_text(self.top, n),
            "source_rows": self.source_rows,
            "targets": keys(&self.targets),
            "preferred": keys(&self.preferred),
            "master_excess": self.master_excess,
            "learned_at": {"d": self.learned_at.d.to_string(), "prime": self.learned_at.prime.to_string()},
            "blocks": self.blocks.len(),
            "rows": self.rows(),
        });
        let io = |e: std::io::Error| DirectError::Input(format!("plan write: {e}"));
        writeln!(out, "{header}").map_err(io)?;
        for b in &self.blocks {
            let rows: Vec<Value> = b
                .rows
                .iter()
                .map(|r| match r {
                    PlanRow::Ibp {
                        seed,
                        source,
                        pivot,
                    } => json!(["i", seed.text(n), source, pivot.text(n)]),
                    PlanRow::Sym {
                        a,
                        b,
                        negative,
                        pivot,
                    } => json!(["s", a.text(n), b.text(n), negative, pivot.text(n)]),
                })
                .collect();
            let line = json!({
                "sector": mask_text(b.sector, n),
                "served": b.served,
                "demand": keys(&b.demand),
                "masters": keys(&b.masters),
                "rows": rows,
            });
            writeln!(out, "{line}").map_err(io)?;
        }
        Ok(())
    }

    pub fn read(input: impl BufRead) -> Result<Self, DirectError> {
        let bad = |s: String| DirectError::Input(format!("plan read: {s}"));
        let mut lines = input.lines();
        let header: Value = serde_json::from_str(
            &lines
                .next()
                .ok_or_else(|| bad("empty file".into()))?
                .map_err(|e| bad(e.to_string()))?,
        )
        .map_err(|e| bad(e.to_string()))?;
        if header["schema"] != PLAN_SCHEMA {
            return Err(bad(format!("schema {} (want {PLAN_SCHEMA})", header["schema"])));
        }
        if header["version"].as_u64() != Some(u64::from(PLAN_VERSION)) {
            return Err(bad(format!(
                "version {} (this build replays version {PLAN_VERSION})",
                header["version"]
            )));
        }
        let n = header["arity"].as_u64().ok_or_else(|| bad("arity".into()))? as usize;
        let key = |v: &Value| -> Result<Key, DirectError> {
            Key::parse(v.as_str().ok_or_else(|| bad(format!("key {v}")))?)
        };
        let keys = |v: &Value| -> Result<Vec<Key>, DirectError> {
            v.as_array()
                .ok_or_else(|| bad(format!("key list {v}")))?
                .iter()
                .map(key)
                .collect()
        };
        let mask = |v: &Value| -> Result<u32, DirectError> {
            let s = v.as_str().ok_or_else(|| bad("mask".into()))?;
            Ok(s.chars()
                .enumerate()
                .fold(0u32, |m, (i, c)| if c == '1' { m | 1 << i } else { m }))
        };
        let num = |v: &Value| -> Result<u64, DirectError> {
            v.as_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| bad(format!("number {v}")))
        };
        let mut plan = Plan {
            family: header["family"].as_str().unwrap_or("").to_string(),
            arity: n,
            top: mask(&header["top"])?,
            source_rows: header["source_rows"].as_u64().unwrap_or(0) as usize,
            targets: keys(&header["targets"])?,
            preferred: keys(&header["preferred"])?,
            master_excess: header["master_excess"].as_u64().unwrap_or(1) as u32,
            learned_at: Point {
                d: num(&header["learned_at"]["d"])?,
                prime: num(&header["learned_at"]["prime"])?,
            },
            blocks: Vec::new(),
        };
        for line in lines {
            let line = line.map_err(|e| bad(e.to_string()))?;
            if line.trim().is_empty() {
                continue;
            }
            let v: Value = serde_json::from_str(&line).map_err(|e| bad(e.to_string()))?;
            let mut rows = Vec::new();
            for r in v["rows"].as_array().ok_or_else(|| bad("rows".into()))? {
                let kind = r[0].as_str().unwrap_or("");
                rows.push(match kind {
                    "i" => PlanRow::Ibp {
                        seed: key(&r[1])?,
                        source: r[2].as_u64().ok_or_else(|| bad("source".into()))? as u32,
                        pivot: key(&r[3])?,
                    },
                    "s" => PlanRow::Sym {
                        a: key(&r[1])?,
                        b: key(&r[2])?,
                        negative: r[3].as_bool().ok_or_else(|| bad("sign".into()))?,
                        pivot: key(&r[4])?,
                    },
                    other => return Err(bad(format!("row kind {other:?}"))),
                });
            }
            plan.blocks.push(PlanBlock {
                sector: mask(&v["sector"])?,
                served: v["served"].as_bool().unwrap_or(false),
                demand: keys(&v["demand"])?,
                masters: keys(&v["masters"])?,
                rows,
            });
        }
        if plan.blocks.len() as u64 != header["blocks"].as_u64().unwrap_or(u64::MAX) {
            return Err(bad(format!(
                "{} blocks read, header says {}",
                plan.blocks.len(),
                header["blocks"]
            )));
        }
        Ok(plan)
    }
}
