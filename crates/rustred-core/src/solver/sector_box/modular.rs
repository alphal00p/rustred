//! The global modular system: one `Discovery` over every seeded row.
//!
//! Batches arrive top-down by sector level; within a batch rows are inserted
//! easiest first (by leading integral), with one native column registration
//! per batch. Accepted rows keep only their provenance.
//!
//! The pivot set depends only on the row space and the column order. Within
//! one batch the result is a function of the row set; across batches (top-down
//! insertion) U, the L patterns and hence the selected rows also depend on the
//! batch partition, while the pivots and the masters do not. `register` and
//! `insert_batch` return `Result` for future fallible storage but cannot fail
//! today.

use std::cmp::Ordering;
use std::sync::Arc;

use symbolica::domains::finite_field::Zp64;
use symbolica::tensors::sparse::{ParallelOptions, ParallelStats, Provisional};

use super::super::discovery::{ColumnComparator, Discovery};
use super::super::{Integral, SolverError};
use super::Elimination;
use super::order::BoxOrder;
use super::rows::{Provenance, Zp, ZpRow};

impl<const N: usize, T: ColumnComparator<N>> ColumnComparator<N> for Arc<T> {
    fn compare(&self, left: &Integral<N>, right: &Integral<N>) -> Ordering {
        (**self).compare(left, right)
    }
}

pub(crate) struct GlobalDiscovery<const N: usize> {
    pub(crate) discovery: Discovery<N, Arc<BoxOrder<N>>>,
    /// Provenance of each accepted row, by basis ordinal.
    pub(crate) provenance: Vec<Provenance>,
    /// Options and work counters of the last batch when it was eliminated in
    /// parallel.
    pub(crate) last_parallel: Option<(ParallelOptions, ParallelStats)>,
    /// Wall seconds of the last parallel batch: sort, column registration,
    /// native rows, forward solve (numerica), bookkeeping, dropping the rows.
    pub(crate) last_parallel_stages: [f64; 6],
    /// Wall seconds of the last full-reduction batch: sort, column
    /// registration, native rows, elimination.
    pub(crate) last_full_stages: [f64; 4],
}

/// The parallel elimination options, when it is on.
///
/// Opt-in while it is measured: `RUSTRED_SB_PARALLEL_ELIM=1` eliminates every
/// batch with numerica's `add_csr_rows_parallel` on the session's worker pool
/// (U, the pivots, the L patterns and the accepted ordinals are identical to
/// the serial elimination for all options and thread counts).
/// `RUSTRED_SB_PARELIM_WINDOW`, `RUSTRED_SB_PARELIM_BLOCK` and
/// `RUSTRED_SB_PARELIM_PROVISIONAL` (`copies`, `all`, `none`) override the
/// numerica defaults (speed only).
pub(crate) fn parallel_options() -> Option<ParallelOptions> {
    let on = std::env::var("RUSTRED_SB_PARALLEL_ELIM")
        .is_ok_and(|value| !value.is_empty() && value != "0");
    if !on {
        return None;
    }
    let read = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|&value| value > 0)
            .unwrap_or(default)
    };
    let defaults = ParallelOptions::default();
    let provisional = match std::env::var("RUSTRED_SB_PARELIM_PROVISIONAL").as_deref() {
        Ok("all") => Provisional::All,
        Ok("none") => Provisional::None,
        _ => defaults.provisional,
    };
    Some(ParallelOptions {
        window: read("RUSTRED_SB_PARELIM_WINDOW", defaults.window),
        block: read("RUSTRED_SB_PARELIM_BLOCK", defaults.block),
        provisional,
    })
}

/// Outcome of one batch insertion.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BatchOutcome {
    pub rows: usize,
    pub accepted: usize,
}

impl<const N: usize> GlobalDiscovery<N> {
    pub(crate) fn new(order: Arc<BoxOrder<N>>, field: Zp64, elimination: Elimination) -> Self {
        let mut discovery = Discovery::new(order, field);
        discovery.set_full_reduction(elimination == Elimination::Full);
        Self {
            discovery,
            provenance: Vec::new(),
            last_parallel: None,
            last_parallel_stages: [0.0; 6],
            last_full_stages: [0.0; 4],
        }
    }

    /// A fresh, empty system (used when a reorder rebuilds the system).
    pub(crate) fn rebuilt(
        order: Arc<BoxOrder<N>>,
        field: Zp64,
        old: &mut Self,
    ) -> Result<Self, SolverError> {
        let elimination = if old.discovery.full_reduction() {
            Elimination::Full
        } else {
            Elimination::Lead
        };
        Ok(Self::new(order, field, elimination))
    }

    /// Register integrals as columns (one native `add_cols`).
    pub(crate) fn register(&mut self, integrals: Vec<Integral<N>>) -> Result<(), SolverError> {
        self.discovery.register(integrals);
        Ok(())
    }

    /// Insert one batch: easiest leading integral first, then shorter rows,
    /// then provenance, so the result is a function of the row set alone.
    pub(crate) fn insert_batch(
        &mut self,
        mut rows: Vec<ZpRow<N>>,
    ) -> Result<BatchOutcome, SolverError> {
        let order = self.discovery.order().clone();
        let compare = |left: &ZpRow<N>, right: &ZpRow<N>| {
            order
                .compare(&right.terms[0].integral, &left.terms[0].integral)
                .then(left.terms.len().cmp(&right.terms.len()))
                .then(left.provenance.cmp(&right.provenance))
        };
        // The parallel kernel is the lead-only step only.
        let parallel = parallel_options().filter(|_| !self.discovery.full_reduction());
        if std::env::var_os("RUSTRED_SB_PROFILE").is_some() {
            profile_input_rows(&rows);
        }
        let sort_started = std::time::Instant::now();
        if parallel.is_some() || rows.len() >= 100_000 {
            // provenance is unique within a batch, so the order is total and any sort agrees
            use rayon::slice::ParallelSliceMut;
            rows.par_sort_unstable_by(compare);
        } else {
            rows.sort_unstable_by(compare);
        }
        let sort_seconds = sort_started.elapsed().as_secs_f64();
        let pivots = match parallel {
            Some(options) => {
                let (pivots, stats, stages) = self.discovery.add_rows_parallel(&rows, options);
                self.last_parallel = Some((options, stats));
                self.last_parallel_stages = [
                    sort_seconds,
                    stages[0],
                    stages[1],
                    stages[2],
                    stages[3],
                    0.0,
                ];
                pivots
            }
            None if self.discovery.full_reduction() => {
                self.last_parallel = None;
                let (values, column_ids, row_ptrs, stages) = self.discovery.csr_rows(&rows);
                // The generated rows are not needed past their native copy:
                // keep the provenance only (the rows were the batch's largest
                // allocation, 48 bytes per term).
                let provenance: Vec<Provenance> = rows.iter().map(|row| row.provenance).collect();
                let count = rows.len();
                drop(rows);
                let (pivots, seconds) =
                    self.discovery
                        .eliminate_csr_full(&values, &column_ids, &row_ptrs);
                drop((values, column_ids, row_ptrs));
                self.last_full_stages = [sort_seconds, stages[0], stages[1], seconds];
                let mut outcome = BatchOutcome {
                    rows: count,
                    accepted: 0,
                };
                for (provenance, pivot) in provenance.into_iter().zip(pivots) {
                    if pivot.is_some() {
                        self.provenance.push(provenance);
                        outcome.accepted += 1;
                    }
                }
                debug_assert_eq!(self.provenance.len(), self.discovery.basis_len());
                return Ok(outcome);
            }
            None => {
                self.last_parallel = None;
                self.discovery.add_rows(&rows)
            }
        };
        let mut outcome = BatchOutcome {
            rows: rows.len(),
            accepted: 0,
        };
        for (row, pivot) in rows.iter().zip(pivots) {
            if pivot.is_some() {
                self.provenance.push(row.provenance);
                outcome.accepted += 1;
            }
        }
        debug_assert_eq!(self.provenance.len(), self.discovery.basis_len());
        if self.last_parallel.is_some() {
            let started = std::time::Instant::now();
            drop(rows);
            self.last_parallel_stages[5] = started.elapsed().as_secs_f64();
        }
        Ok(outcome)
    }

    #[allow(dead_code)] // used by demand seeding (a later step)
    pub(crate) fn rank(&self) -> usize {
        self.discovery.basis_len()
    }

    /// Structural estimate of resident modular state in bytes.
    pub(crate) fn bytes(&self) -> usize {
        let u = self.discovery.u_nnz() * (std::mem::size_of::<Zp>() + 4);
        let l = self.discovery.l_entries() * 4;
        let columns = self.discovery.columns().len() * (N + 8 + 8 + 16);
        let rows = self.provenance.len() * (std::mem::size_of::<Provenance>() + 16);
        u + l + columns + rows
    }
}

/// solve-elim (profile): length distribution of the rows of one batch, as
/// generated (after zero pruning and routing).
fn profile_input_rows<const N: usize>(rows: &[ZpRow<N>]) {
    let mut histogram = std::collections::BTreeMap::<usize, usize>::new();
    let mut total = 0usize;
    let mut longest = 0usize;
    for row in rows {
        let length = row.terms.len();
        total += length;
        longest = longest.max(length);
        let bucket = match length {
            0..=16 => length,
            17..=32 => 32,
            33..=64 => 64,
            65..=128 => 128,
            129..=256 => 256,
            _ => 1 << (usize::BITS - (length - 1).leading_zeros()),
        };
        *histogram.entry(bucket).or_default() += 1;
    }
    let text: Vec<String> = histogram.iter().map(|(b, n)| format!("{b}:{n}")).collect();
    eprintln!(
        "[sector-box profile] input rows {} terms {} mean {:.2} max {} | length<=bucket:count {}",
        rows.len(),
        total,
        total as f64 / rows.len().max(1) as f64,
        longest,
        text.join(" ")
    );
}

impl<const N: usize> GlobalDiscovery<N> {
    /// solve-elim (profile): U by the number of lines of the pivot column:
    /// rows, entries, mean / max length, and the entries of the tails by the
    /// number of lines of their columns.
    pub(crate) fn profile_u(&self) {
        let discovery = &self.discovery;
        let columns = discovery.columns();
        let lines_of = |column: usize| -> usize {
            columns[column]
                .powers()
                .iter()
                .filter(|power| power.value() > 0)
                .count()
        };
        let mut by_lines = std::collections::BTreeMap::<usize, (usize, usize, usize)>::new();
        let mut tails = std::collections::BTreeMap::<(usize, usize), usize>::new();
        let mut lengths = Vec::new();
        for (column, row) in discovery.pivot_columns() {
            let entries = discovery.u_row_columns(row);
            let lines = lines_of(column);
            let slot = by_lines.entry(lines).or_default();
            slot.0 += 1;
            slot.1 += entries.len();
            slot.2 = slot.2.max(entries.len());
            lengths.push(entries.len());
            for &tail in &entries[1..] {
                *tails.entry((lines, lines_of(tail as usize))).or_default() += 1;
            }
        }
        lengths.sort_unstable();
        let quantile = |q: f64| -> usize {
            if lengths.is_empty() {
                0
            } else {
                lengths[((lengths.len() - 1) as f64 * q) as usize]
            }
        };
        eprintln!(
            "[sector-box profile] U rows {} entries {} | length p50 {} p90 {} p99 {} p999 {} max {} | subtracted(accepted) {} | full_reduction {}",
            lengths.len(),
            lengths.iter().sum::<usize>(),
            quantile(0.5),
            quantile(0.9),
            quantile(0.99),
            quantile(0.999),
            lengths.last().copied().unwrap_or(0),
            discovery.subtracted_accepted(),
            discovery.full_reduction()
        );
        for (lines, (rows, entries, longest)) in &by_lines {
            let tail: Vec<String> = tails
                .range((*lines, 0)..=(*lines, usize::MAX))
                .map(|((_, tail_lines), count)| format!("{tail_lines}:{count}"))
                .collect();
            eprintln!(
                "[sector-box profile]   pivot lines {lines}: rows {rows} entries {entries} mean {:.1} max {longest} | tail entries by lines {}",
                *entries as f64 / (*rows).max(1) as f64,
                tail.join(" ")
            );
        }
    }
}
