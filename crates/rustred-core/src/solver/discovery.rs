//! One ordered integral-column space for numerical GPLU and exact replay.

use std::cmp::Ordering;
use std::fmt;

use symbolica::domains::finite_field::Zp64;
use symbolica::domains::rational_polynomial::RationalPolynomialField;
use symbolica::domains::{Ring, Set};
use symbolica::prelude::{IntegerRing, Z};
use symbolica::tensors::sparse::{LuLMode, ParallelOptions, ParallelStats, SparseRowReducer};

use super::{ExactRow, Integral, IntegralOrder, Term};

type NumericalCoefficient = <Zp64 as Set>::Element;
type ExactField = RationalPolynomialField<IntegerRing, u16>;

mod factorized;
mod fraction_free;
#[cfg(feature = "reconstruction")]
mod sampled;
#[cfg(feature = "reconstruction")]
mod semi_numerical;
mod target_only;
mod trace_dump;
mod variables;

/// Largest dense box (unknowns of one prime image) the sampled reconstruction accepts (its cubic dense solve).
pub fn sampled_max_box() -> usize {
    #[cfg(feature = "reconstruction")]
    {
        sampled::MAX_BOX
    }
    #[cfg(not(feature = "reconstruction"))]
    {
        0
    }
}

#[cfg(feature = "reconstruction")]
pub use semi_numerical::{
    ProjectedSourceWeightError, ProjectedSourceWeightEvent, ProjectedSourceWeightLimits,
    ProjectedSourceWeightProposal, reconstruct_projected_source_weights,
    select_projected_source_circuit,
};

#[cfg(all(test, feature = "reconstruction"))]
mod source_weight_pipeline_tests;

// engine-line recipe solve: opt-in capture (per thread) of the exact source weights of the next witnessed lift, so
// that the caller can multiply them out exactly (default off: nothing is captured, nothing changes).
thread_local! {
    static WEIGHT_CAPTURE_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CAPTURED_WEIGHTS: std::cell::RefCell<Option<Vec<(usize, crate::algebra::Coefficient)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Whether [`with_weight_capture`] is active on this thread.
pub(crate) fn weight_capture_on() -> bool {
    WEIGHT_CAPTURE_ON.with(|c| c.get())
}

/// Record the exact source weights (input row index, weight; ORIGINAL coefficient map) of the current lift.
pub(super) fn capture_weights(weights: Vec<(usize, crate::algebra::Coefficient)>) {
    if weight_capture_on() {
        CAPTURED_WEIGHTS.with(|c| *c.borrow_mut() = Some(weights));
    }
}

/// Take the weights recorded by the last witnessed lift on this thread (None if none was recorded).
pub(crate) fn take_captured_weights() -> Option<Vec<(usize, crate::algebra::Coefficient)>> {
    CAPTURED_WEIGHTS.with(|c| c.borrow_mut().take())
}

/// Run `f` with weight capture on (restored on exit).
pub(crate) fn with_weight_capture<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            WEIGHT_CAPTURE_ON.with(|c| c.set(self.0));
            CAPTURED_WEIGHTS.with(|c| *c.borrow_mut() = None);
        }
    }
    let previous = WEIGHT_CAPTURE_ON.with(|c| c.replace(true));
    let _restore = Restore(previous);
    f()
}

/// Witness poles of one exact lift (guard-fix, 2026-11-12).
///
/// A lift returns `row = sum_j w_j(n) * rows[j]` for source weights `w_j`.
/// The selected rows are polynomial combinations of the source relations, so
/// at any point where no `w_j` (and no input denominator of a row with a
/// nonzero weight) has a pole, specialising the sum is a valid relation. Where
/// some `w_j` has a pole, THIS witness proves nothing, even if every final
/// coefficient is regular there (the pole cancelled in the product; e.g. the
/// single row `x*(T+L)` gives `T+L` with weight `1/x`). These denominators
/// (original coefficient map, RAW lift frame, unfiltered) must therefore be
/// guards of any rule built from the row, exactly like its RHS denominators.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WitnessPoles {
    /// Non-constant denominator polynomials, primitive-free, sorted, unique.
    pub denominators: Vec<crate::algebra::CoefficientPolynomial>,
    /// False when the backend kept no witness (diagnostic backends: dense
    /// fraction-free, semi-numerical). Such a row is only generically proven.
    pub recorded: bool,
    /// The row was reconstructed by the modular-sampled backend: checked at
    /// fresh points of a fresh prime with a mutation control (a probabilistic
    /// certificate), not lifted exactly. False for every exact backend and for
    /// a sampled lift that fell back to the exact target-only lift.
    pub sampled_row: bool,
}

impl WitnessPoles {
    pub(super) fn recorded(mut denominators: Vec<crate::algebra::CoefficientPolynomial>) -> Self {
        use symbolica::domains::InternalOrdering;
        denominators.retain(|d| !d.is_constant());
        denominators.sort_unstable_by(InternalOrdering::internal_cmp);
        denominators.dedup();
        Self {
            denominators,
            recorded: true,
            sampled_row: false,
        }
    }

    pub(super) fn unrecorded<T>(value: T) -> (T, Self) {
        (value, Self::default())
    }
}

/// Exact lifting for a single symbolic target. Shared numerical-tail lifting
/// remains sparse; this diagnostic choice does not change source discovery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SymbolicExactBackend {
    #[default]
    Sparse,
    /// Native sparse GPLU over Symbolica's factorized-denominator field.
    /// Coefficients remain factorized only during this exact lift; the target
    /// row is restored to ordinary rational polynomials before rule extraction.
    /// This opt-in does not alter discovery, source guards or artifact authority.
    SparseFactorized,
    /// Native GPLU on the harder/target block, followed by a native triangular
    /// weight solve and one full-row product. Requires an independent prefix.
    /// This is an opt-in scheduling experiment, not a different source search.
    SparseTargetOnly,
    /// The same independent-prefix target-block schedule over Symbolica's
    /// native factorized field. Restores ordinary coefficients before rule
    /// extraction. Explicitly opt-in: a smaller block need not be faster.
    SparseTargetOnlyFactorized,
    /// Native dense polynomial elimination. The bound limits initial matrix
    /// slots, not coefficient growth or total memory. Use an external run cap.
    DenseFractionFree { max_matrix_entries: usize },
    /// Reconstruct the target row from finite-field black-box evaluations
    /// using Symbolica's native multivariate rational reconstruction. This is
    /// SpIReD's semi-numerical route; reconstructed rows still pass the normal
    /// exact replay/publication gates. The bounds are deliberately explicit.
    #[cfg(feature = "reconstruction")]
    SemiNumerical {
        /// Enforce the optional reconstruction work-count diagnostics.
        diagnostics_enabled: bool,
        max_degree: u16,
        max_probes: usize,
        max_attempts: usize,
        max_primes: usize,
    },
    /// Reconstruct ONLY the normalized target row from modular replays of the
    /// fixed trace (degree probe, common denominator, shared numerator box, CRT
    /// and rational reconstruction; discovery/sampled.rs), without any
    /// characteristic-zero elimination. Accepted only after a fresh-prime check
    /// at 3 values of d with a mutation control: a modular certificate, not a
    /// characteristic-zero proof (p5l-lift-sampled, 5L corner pivots).
    /// Traces with fewer than `min_rows` source rows use the
    /// SparseTargetOnlyFactorized lift instead (`min_rows = 0`: always sampled).
    #[cfg(feature = "reconstruction")]
    Sampled {
        threads: usize,
        seed: u64,
        min_rows: usize,
    },
    /// Opt-in sampled reconstruction without target-only factorized fallback.
    /// A dense box beyond the sampler's internal limit is an explicit refusal.
    /// Unlike Sampled, short symbolic traces also stay sampled; constant
    /// frames retain the ordinary sparse path (no reconstruction is needed).
    #[cfg(feature = "reconstruction")]
    SampledStrict { threads: usize, seed: u64 },
    /// Reconstruct both target coefficients and source weights with Symbolica.
    /// A native modular harder-prefix rank certificate and a full exact source
    /// product prove equality to the ordinary first-target GPLU row without
    /// characteristic-zero elimination. An inadmissible prefix or exhausted
    /// budget is an explicit error, never an implicit sparse fallback.
    ///
    /// This changes materialization only: source provenance, canonicalization,
    /// candidate applicability conventions and independent publication remain
    /// unchanged. It grants no stronger integer-point or closure authority.
    #[cfg(feature = "reconstruction")]
    SemiNumericalSourceWeights {
        /// Enforce the optional reconstruction work-count diagnostics.
        diagnostics_enabled: bool,
        max_degree: u16,
        max_probes: usize,
        max_attempts: usize,
        max_primes: usize,
        /// Aggregate cached probe images, including unusable specializations.
        max_cached_images: usize,
        /// Aggregate retained scalar/index slots, not a process-memory bound.
        max_cached_values: usize,
        /// Maximum source-weight slots in the admitted first-hit prefix.
        max_weight_slots: usize,
    },
}

/// Native coefficient-variable order during single-target exact lifting only.
/// This bijective representation change never reorders integral columns or
/// source rows. The original variable map is restored before rule extraction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CoefficientVariableOrder {
    #[default]
    Original,
    Reverse,
    /// Registered source priority: physical index variables, dimension when
    /// identifiable as one parameter, then the remaining parameters. This
    /// changes variable layout in the native Lex field, not monomial order.
    IndicesFirst,
}

/// Sizes of the numerical system, excluding its structural zero sentinel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiscoveryStats {
    pub rows_seen: usize,
    pub independent_rows: usize,
    pub columns: usize,
    pub reducer_nonzeros: usize,
    /// Direct dependencies of accepted rows, excluding their diagonals.
    pub dependency_edges: usize,
    /// Native L rows retained for both independent and dependent inputs.
    /// Empty numerical inputs do not append a native L row.
    pub retained_l_rows: usize,
    /// Native L column indices, including accepted diagonals and the patterns
    /// of dependent inputs. Pattern mode stores no coefficient values.
    pub retained_l_entries: usize,
}

/// Exact-frame diagnostics, distinct from the larger modular discovery system.
/// All sizes are structural native storage counts; no coefficient expansion,
/// expression copies, timing or formatting is performed for these events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaterializationEvent<const N: usize> {
    FramePrepared {
        source_rows: usize,
        integral_columns: usize,
        target_column: usize,
        /// Stored input terms, including any explicit coefficient zeros.
        input_terms: usize,
        coefficient_variables: usize,
        active_variables: usize,
    },
    DenseFractionFreeStarted {
        rows: usize,
        columns: usize,
        reduction_columns: usize,
        /// True for the native Q-polynomial lane; otherwise native Z.
        rational_coefficients: bool,
    },
    DenseFractionFreeFinished {
        rank: usize,
    },
    TargetBlockStarted {
        columns: usize,
    },
    TargetWeightsStarted {
        rows: usize,
        lower_nonzeros: usize,
    },
    TargetWeightsFinished {
        nonzero_weights: usize,
    },
    TargetReconstructionStarted {
        rows: usize,
        columns: usize,
    },
    TargetReconstructionFinished {
        output_terms: usize,
    },
    SemiNumericalStarted {
        rows: usize,
        columns: usize,
        variables: usize,
    },
    SemiNumericalCoefficient {
        column: usize,
        probes: usize,
        primes: usize,
    },
    /// The internal characteristic-zero comparison is part of generation,
    /// not optional artifact certification. Observers may time this pair.
    SemiNumericalExactReplayStarted {
        /// True when a reconstruction miss requires exact support recovery.
        support_recovery: bool,
    },
    /// Completing replay does not mean the reconstructed row agrees with it.
    /// `None` records a failed replay; neither outcome grants rule authority.
    SemiNumericalExactReplayFinished {
        output_terms: Option<usize>,
    },
    SemiNumericalFinished {
        output_terms: usize,
    },
    RowStarted {
        /// One-based ordinal in the selected original-source trace.
        row: usize,
        input_nonzeros: usize,
        reducer_rows: usize,
        reducer_nonzeros: usize,
    },
    RowFinished {
        row: usize,
        pivot: Option<Integral<N>>,
        reducer_rows: usize,
        reducer_nonzeros: usize,
    },
}

/// A harder-first total order on integral columns.
///
/// [`IntegralOrder`] is the solver's own order. The sector-box engine supplies
/// other presets (and preferred masters at the easy end) through this trait,
/// so one discovery implementation serves every column order.
pub(crate) trait ColumnComparator<const N: usize>: fmt::Debug {
    /// `Less` when `left` is harder (further left) than `right`.
    fn compare(&self, left: &Integral<N>, right: &Integral<N>) -> Ordering;
}

impl<const N: usize> ColumnComparator<N> for IntegralOrder<N> {
    fn compare(&self, left: &Integral<N>, right: &Integral<N>) -> Ordering {
        IntegralOrder::compare(self, left, right)
    }
}

/// Incremental SpIRed GPLU over all integral columns in harder-first order.
///
/// The caller retains an original exact row only when [`Self::add_row`]
/// returns a pivot. Its ordinal among those retained rows is the basis ordinal
/// used by [`Self::trace`]. Whether a pivot solves a case belongs to the caller:
/// discovery does not collapse case matches into a distinguished target column.
///
/// Unlike C++ SpIRed, the native reducer retains the L patterns of dependent
/// inputs. The accepted-row mapping preserves trace correctness, but for `m`
/// inputs and rank `r` retained L can grow as `O(m * r)` even when the basis
/// stops growing. [`Self::stats`] reports this storage separately from
/// accepted dependency edges; its entry counts are not allocation bytes.
/// (Dropping those patterns needs a reducer option that the pinned
/// Symbolica/numerica revision does not have; it is proposed upstream and is a
/// future option here.)
///
/// Basis ordinals are also native U row indices: the reducer appends a U row
/// exactly when it accepts an input.
#[derive(Debug)]
pub struct Discovery<const N: usize, O = IntegralOrder<N>> {
    order: O,
    columns: Vec<Integral<N>>,
    reducer: SparseRowReducer<Zp64>,
    /// Native L also records dependent input rows, whereas its column indices
    /// refer to accepted U rows. Keep that distinction without copying L.
    accepted_l_rows: Vec<usize>,
    rows_seen: usize,
    dependency_edges: usize,
    /// Native `add_cols` calls; each one remaps every stored U column index.
    column_batches: usize,
    /// solve-elim (profile): forward solve with substitution of EVERY pivot
    /// column of the row (numerica `add_row_with_back_subs`) instead of the
    /// lead-only GPLU step. Off by default.
    full_reduction: bool,
    /// solve-elim (profile): entries of the U rows subtracted while
    /// forward-solving the accepted rows (dependent rows are not counted
    /// when their L is dropped).
    subtracted_accepted: u64,
}

impl<const N: usize, O: ColumnComparator<N>> Discovery<N, O> {
    pub fn new(order: O, field: Zp64) -> Self {
        // A permanent zero column follows every physical integral. It
        // prevents the native full-rank shortcut from suppressing L rows.
        let mut reducer = SparseRowReducer::new(1, field, LuLMode::Pattern);
        // Only the L rows of accepted (independent) rows are ever read
        // (`accepted_l_rows`); the L rows of dependent rows can be dropped
        // without changing any result. Opt-in while it is measured.
        if std::env::var_os("RUSTRED_SB_DROP_DEPENDENT_L").is_some() {
            reducer.set_retain_dependent_l(false);
        }
        Self {
            order,
            columns: Vec::new(),
            reducer,
            accepted_l_rows: Vec::new(),
            rows_seen: 0,
            dependency_edges: 0,
            column_batches: 0,
            full_reduction: false,
            subtracted_accepted: 0,
        }
    }

    /// solve-elim: substitute every pivot column of an inserted row (full
    /// reduction against the pivots present) instead of the lead-only step.
    pub(crate) fn set_full_reduction(&mut self, full: bool) {
        self.full_reduction = full;
    }

    pub(crate) fn full_reduction(&self) -> bool {
        self.full_reduction
    }

    /// solve-elim (profile): U entries subtracted for the accepted rows.
    pub(crate) fn subtracted_accepted(&self) -> u64 {
        self.subtracted_accepted
    }

    pub(crate) fn order(&self) -> &O {
        &self.order
    }

    /// Add terms with distinct integral keys in this discovery's order.
    /// Numerically zero coefficients are omitted from the native row, but
    /// their integral columns are still registered.
    pub fn add_row(&mut self, terms: &[Term<N, NumericalCoefficient>]) -> Option<Integral<N>> {
        debug_assert!(terms.windows(2).all(|pair| {
            self.order.compare(&pair[0].integral, &pair[1].integral) == Ordering::Less
        }));
        self.register_columns(terms);
        self.add_registered_row(terms)
    }

    /// Batch insertion: register every new column of `rows` with one native
    /// `add_cols` call, then forward-solve the rows in the given order.
    ///
    /// Row order, pivots, L patterns and accepted ordinals are exactly those
    /// of calling [`Self::add_row`] on each row in turn; only the column
    /// registration is batched, so one U remap serves the whole batch.
    pub(crate) fn add_rows<R: AsRef<[Term<N, NumericalCoefficient>]>>(
        &mut self,
        rows: &[R],
    ) -> Vec<Option<Integral<N>>> {
        self.register_rows(rows);
        let progress = std::env::var_os("RUSTRED_SB_PROGRESS").is_some() && rows.len() >= 10_000;
        let step = (rows.len() / 50).max(1);
        let started = std::time::Instant::now();
        let mut out = Vec::with_capacity(rows.len());
        for (index, row) in rows.iter().enumerate() {
            if progress && index > 0 && index % step == 0 {
                eprintln!(
                    "[sector-box elim] {:>6.1}s rows {index}/{} rank {} u_nnz {} l {} subtracted(acc) {} rss_kb {}",
                    started.elapsed().as_secs_f64(),
                    rows.len(),
                    self.basis_len(),
                    self.u_nnz(),
                    self.l_entries(),
                    self.subtracted_accepted,
                    rss_kb()
                );
            }
            out.push(self.add_registered_row(row.as_ref()));
        }
        out
    }

    /// Register every new column of `rows` with one native `add_cols` call.
    fn register_rows<R: AsRef<[Term<N, NumericalCoefficient>]>>(&mut self, rows: &[R]) {
        let mut additions = Vec::new();
        for row in rows {
            let terms = row.as_ref();
            debug_assert!(terms.windows(2).all(|pair| {
                self.order.compare(&pair[0].integral, &pair[1].integral) == Ordering::Less
            }));
            for term in terms {
                if self.column_index(&term.integral).is_none() {
                    additions.push(term.integral);
                }
            }
        }
        additions.sort_unstable_by(|left, right| self.order.compare(left, right));
        additions.dedup();
        self.insert_sorted_columns(additions);
    }

    fn add_registered_row(
        &mut self,
        terms: &[Term<N, NumericalCoefficient>],
    ) -> Option<Integral<N>> {
        self.rows_seen += 1;
        let mut values = Vec::with_capacity(terms.len());
        let mut column_ids = Vec::with_capacity(terms.len());
        for term in terms {
            if !self.reducer.u().field().is_zero(&term.coefficient) {
                let column = self
                    .column_index(&term.integral)
                    .expect("every row integral was registered");
                values.push(term.coefficient);
                column_ids.push(column as u32);
            }
        }

        let pivot = if self.full_reduction {
            self.reducer.add_row_with_back_subs(&values, &column_ids)?
        } else {
            self.reducer.add_row(&values, &column_ids)?
        };
        let basis_row = self.accepted_l_rows.len();
        let l = self.reducer.l();
        let l_row = l.row_ptrs().len() - 2;
        let dependencies = &l.col_idcs()[l.row_ptrs()[l_row]..l.row_ptrs()[l_row + 1]];
        debug_assert!(dependencies.contains(&(basis_row as u32)));
        debug_assert!(dependencies.iter().all(|&row| row as usize <= basis_row));
        {
            let u = self.reducer.u();
            let ptrs = u.row_ptrs();
            self.subtracted_accepted += dependencies
                .iter()
                .filter(|&&row| row as usize != basis_row)
                .map(|&row| (ptrs[row as usize + 1] - ptrs[row as usize]) as u64)
                .sum::<u64>();
        }
        self.dependency_edges += dependencies
            .iter()
            .filter(|&&row| row as usize != basis_row)
            .count();
        self.accepted_l_rows.push(l_row);
        Some(self.columns[pivot as usize])
    }

    pub fn basis_len(&self) -> usize {
        self.accepted_l_rows.len()
    }

    pub fn stats(&self) -> DiscoveryStats {
        DiscoveryStats {
            rows_seen: self.rows_seen,
            independent_rows: self.basis_len(),
            columns: self.columns.len(),
            reducer_nonzeros: self.reducer.u().nvalues(),
            dependency_edges: self.dependency_edges,
            retained_l_rows: self.reducer.l().nrows() as usize,
            retained_l_entries: self.reducer.l().col_idcs().len(),
        }
    }

    /// Registered integral columns, hardest first. Positions are live column
    /// indices; they shift when later batches register harder columns.
    pub(crate) fn columns(&self) -> &[Integral<N>] {
        &self.columns
    }

    /// Live column index of a registered integral.
    pub(crate) fn column_index(&self, integral: &Integral<N>) -> Option<usize> {
        self.columns
            .binary_search_by(|column| self.order.compare(column, integral))
            .ok()
    }

    /// `(live column, basis ordinal)` of every pivot, in column order.
    pub(crate) fn pivot_columns(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.reducer.pivots()[..self.columns.len()]
            .iter()
            .enumerate()
            .filter_map(|(column, row)| row.map(|row| (column, row as usize)))
    }

    /// Basis ordinal (U row) whose pivot is the live column `column`.
    pub(crate) fn pivot_row(&self, column: usize) -> Option<usize> {
        self.reducer.pivots()[column].map(|row| row as usize)
    }

    /// Live column indices of one U row, pivot first, harder first.
    pub(crate) fn u_row_columns(&self, basis_row: usize) -> &[u32] {
        let u = self.reducer.u();
        &u.col_idcs()[u.row_ptrs()[basis_row]..u.row_ptrs()[basis_row + 1]]
    }

    /// Normalized values of one U row, aligned with [`Self::u_row_columns`].
    pub(crate) fn u_row_values(&self, basis_row: usize) -> &[NumericalCoefficient] {
        let u = self.reducer.u();
        &u.values()[u.row_ptrs()[basis_row]..u.row_ptrs()[basis_row + 1]]
    }

    /// Stored U entries, including pivot diagonals.
    pub(crate) fn u_nnz(&self) -> usize {
        self.reducer.u().values().len()
    }

    /// Retained native L pattern entries.
    pub(crate) fn l_entries(&self) -> usize {
        self.reducer.l().col_idcs().len()
    }

    /// Native `add_cols` calls so far.
    pub(crate) fn column_batches(&self) -> usize {
        self.column_batches
    }

    pub(crate) fn field(&self) -> &Zp64 {
        self.reducer.u().field()
    }

    /// Original accepted-row ordinals needed for `root`, in pivot-column order.
    ///
    /// This is SpIRed's `optimizeSystem`: close the L dependencies, retain
    /// pivots at or to the left of the root pivot, then sort by live column.
    /// Column positions are read after insertion, so late harder integrals
    /// cannot leave a stale pivot index in the trace.
    pub fn trace(&self, root: usize) -> Vec<usize> {
        self.trace_many(&[root])
    }

    /// Union of winning traces in live pivot-column order. Each root retains
    /// only ancestors at or left of its own pivot, as in C++ optimizeSystem.
    /// This operation is performed after discovery, never per streamed row.
    pub fn trace_many(&self, roots: &[usize]) -> Vec<usize> {
        self.trace_many_checked(roots, |_| Ok::<_, std::convert::Infallible>(()))
            .unwrap_or_else(|never| match never {})
    }

    /// The same union as [`Self::trace_many`] in one dependency walk.
    ///
    /// Forward solving subtracts only pivot rows strictly left of the pivot
    /// it finally accepts, so every L ancestor of an accepted row already lies
    /// left of that row's pivot and the per-root column filter of
    /// `trace_many` never removes a row. One shared visited set therefore
    /// gives the identical result in `O(rows + dependency edges)`, instead of
    /// one walk per root. Debug builds assert the ancestor property.
    pub(crate) fn trace_union(&self, roots: &[usize]) -> Vec<usize> {
        assert!(roots.iter().all(|&root| root < self.basis_len()));
        let u = self.reducer.u();
        let l = self.reducer.l();
        let mut needed = vec![false; self.basis_len()];
        let mut pending = Vec::new();
        for &root in roots {
            if !needed[root] {
                needed[root] = true;
                pending.push(root);
            }
        }
        while let Some(row) = pending.pop() {
            let l_row = self.accepted_l_rows[row];
            for &dependency in &l.col_idcs()[l.row_ptrs()[l_row]..l.row_ptrs()[l_row + 1]] {
                let dependency = dependency as usize;
                // Lead-only forward solving subtracts only pivots left of the
                // accepted one; full reduction also substitutes tail pivots.
                debug_assert!(
                    self.full_reduction
                        || dependency == row
                        || u.col_idcs()[u.row_ptrs()[dependency]] < u.col_idcs()[u.row_ptrs()[row]]
                );
                if !needed[dependency] {
                    needed[dependency] = true;
                    pending.push(dependency);
                }
            }
        }
        self.reducer
            .pivots()
            .iter()
            .filter_map(|&row| row.map(|row| row as usize))
            .filter(|&row| needed[row])
            .collect()
    }

    /// Optional search-input cap, using the same exact dependency walk and
    /// pivot order as `trace`. Refusal never truncates a trace used for lifting.
    pub(super) fn trace_bounded(
        &self,
        root: usize,
        max_rows: usize,
        max_terms: usize,
        mut terms: impl FnMut(usize) -> usize,
    ) -> Result<Vec<usize>, super::RuleTrialBudget> {
        let mut rows = 0usize;
        let mut total_terms = 0usize;
        self.trace_many_checked(&[root], |row| {
            if rows >= max_rows {
                return Err(super::RuleTrialBudget::ExactTraceRows);
            }
            rows += 1;
            total_terms = total_terms
                .checked_add(terms(row))
                .filter(|&value| value <= max_terms)
                .ok_or(super::RuleTrialBudget::ExactTraceTerms)?;
            Ok(())
        })
    }

    fn trace_many_checked<E>(
        &self,
        roots: &[usize],
        mut admit: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Vec<usize>, E> {
        assert!(roots.iter().all(|&root| root < self.basis_len()));
        let u = self.reducer.u();
        let l = self.reducer.l();
        let mut needed = vec![false; self.basis_len()];
        let mut visited = vec![usize::MAX; self.basis_len()];
        let mut pending = Vec::new();
        for (visit, &root) in roots.iter().enumerate() {
            let root_column = u.col_idcs()[u.row_ptrs()[root]];
            pending.push(root);
            while let Some(row) = pending.pop() {
                if visited[row] == visit {
                    continue;
                }
                visited[row] = visit;
                if u.col_idcs()[u.row_ptrs()[row]] <= root_column {
                    if !needed[row] {
                        admit(row)?;
                    }
                    needed[row] = true;
                }
                let l_row = self.accepted_l_rows[row];
                for &dependency in &l.col_idcs()[l.row_ptrs()[l_row]..l.row_ptrs()[l_row + 1]] {
                    let dependency = dependency as usize;
                    if dependency != row && visited[dependency] != visit {
                        pending.push(dependency);
                    }
                }
            }
        }
        Ok(self
            .reducer
            .pivots()
            .iter()
            .filter_map(|&row| row.map(|row| row as usize))
            .filter(|&row| needed[row])
            .collect())
    }

    /// Register integrals as columns without adding rows (for example
    /// demanded integrals that no row has reached yet), with one `add_cols`.
    pub(crate) fn register(&mut self, mut integrals: Vec<Integral<N>>) {
        integrals.retain(|integral| self.column_index(integral).is_none());
        integrals.sort_unstable_by(|left, right| self.order.compare(left, right));
        integrals.dedup();
        self.insert_sorted_columns(integrals);
    }

    fn register_columns(&mut self, terms: &[Term<N, NumericalCoefficient>]) {
        let additions = terms
            .iter()
            .filter(|term| self.column_index(&term.integral).is_none())
            .map(|term| term.integral)
            .collect();
        self.insert_sorted_columns(additions);
    }

    /// Register distinct new integrals, already sorted harder first, with a
    /// single native `add_cols` call.
    fn insert_sorted_columns(&mut self, additions: Vec<Integral<N>>) {
        if additions.is_empty() {
            return;
        }
        // Positions are relative to the old registry, as required by native
        // add_cols. Several new columns may have the same insertion position.
        let positions: Vec<u32> = additions
            .iter()
            .map(|integral| {
                let position = self
                    .columns
                    .binary_search_by(|column| self.order.compare(column, integral))
                    .expect_err("only unregistered integrals are inserted");
                position as u32
            })
            .collect();
        debug_assert!(positions.windows(2).all(|pair| pair[0] <= pair[1]));
        let next_len = self
            .columns
            .len()
            .checked_add(additions.len())
            .expect("integral-column count overflow");
        assert!(
            next_len < u32::MAX as usize,
            "native sparse integral columns and sentinel must fit in u32"
        );
        self.reducer.add_cols(&positions);
        self.column_batches += 1;

        let mut merged = Vec::with_capacity(next_len);
        let mut old_position = 0;
        for (integral, &position) in additions.into_iter().zip(&positions) {
            let position = position as usize;
            merged.extend_from_slice(&self.columns[old_position..position]);
            merged.push(integral);
            old_position = position;
        }
        merged.extend_from_slice(&self.columns[old_position..]);
        self.columns = merged;
    }
}

impl<const N: usize, O: ColumnComparator<N> + Sync> Discovery<N, O> {
    /// [`Self::add_rows`] with the native forward solve run in parallel on the
    /// current rayon pool (numerica `add_csr_rows_parallel`).
    ///
    /// The result is identical to [`Self::add_rows`]: the same pivots, U, L
    /// patterns, accepted ordinals and counters, for every `window` and every
    /// number of threads. The `options` change only the speed.
    /// Register every new column of `rows` and build the native CSR rows, with
    /// the column lookups in parallel on the current rayon pool (once per
    /// distinct integral of each chunk of rows). Seconds of the two stages.
    #[allow(clippy::type_complexity)]
    pub(crate) fn csr_rows<R: AsRef<[Term<N, NumericalCoefficient>]> + Sync>(
        &mut self,
        rows: &[R],
    ) -> (Vec<NumericalCoefficient>, Vec<u32>, Vec<usize>, [f64; 2]) {
        use rayon::prelude::*;
        let started = std::time::Instant::now();
        let mut stages = [0.0; 2];
        // The same registration as `register_rows` and the same native rows as
        // `add_registered_row`, with the column lookups (binary searches with the
        // column comparator) in parallel and done once per distinct integral of
        // each chunk of rows instead of once per term.
        const CHUNK: usize = 2048;
        let distinct_of = |rows: &[R]| {
            let mut distinct: Vec<Integral<N>> = rows
                .iter()
                .flat_map(|row| row.as_ref().iter().map(|term| term.integral))
                .collect();
            distinct.sort_unstable();
            distinct.dedup();
            distinct
        };
        let mut additions: Vec<Integral<N>> = {
            let this = &*self;
            rows.par_chunks(CHUNK)
                .flat_map_iter(|rows| {
                    let mut distinct = distinct_of(rows);
                    distinct.retain(|integral| this.column_index(integral).is_none());
                    distinct
                })
                .collect()
        };
        {
            let order = &self.order;
            additions.par_sort_unstable_by(|left, right| order.compare(left, right));
        }
        additions.dedup();
        self.insert_sorted_columns(additions);
        stages[0] = started.elapsed().as_secs_f64();
        let started = std::time::Instant::now();
        // Native rows in compressed sparse row form, filled in parallel by chunks of rows
        // (no per-row intermediate vectors: the pages of the arrays are first touched by the
        // threads that fill them).
        let field = self.reducer.u().field().clone();
        let lengths: Vec<usize> = rows
            .par_iter()
            .map(|row| {
                row.as_ref()
                    .iter()
                    .filter(|term| !field.is_zero(&term.coefficient))
                    .count()
            })
            .collect();
        let mut row_ptrs = Vec::with_capacity(rows.len() + 1);
        row_ptrs.push(0);
        for length in &lengths {
            row_ptrs.push(row_ptrs.last().unwrap() + length);
        }
        drop(lengths);
        let total = *row_ptrs.last().unwrap();
        let mut values: Vec<NumericalCoefficient> = Vec::with_capacity(total);
        let mut column_ids: Vec<u32> = Vec::with_capacity(total);
        {
            let this = &*self;
            let mut value_parts = Vec::new();
            let mut column_parts = Vec::new();
            let mut value_rest = &mut values.spare_capacity_mut()[..total];
            let mut column_rest = &mut column_ids.spare_capacity_mut()[..total];
            for start in (0..rows.len()).step_by(CHUNK) {
                let end = (start + CHUNK).min(rows.len());
                let len = row_ptrs[end] - row_ptrs[start];
                let (part, rest) = value_rest.split_at_mut(len);
                value_parts.push(part);
                value_rest = rest;
                let (part, rest) = column_rest.split_at_mut(len);
                column_parts.push(part);
                column_rest = rest;
            }
            rows.par_chunks(CHUNK)
                .zip(value_parts.into_par_iter())
                .zip(column_parts.into_par_iter())
                .for_each(|((rows, value_part), column_part)| {
                    let distinct = distinct_of(rows);
                    let columns: Vec<u32> = distinct
                        .iter()
                        .map(|integral| {
                            this.column_index(integral)
                                .expect("every row integral was registered")
                                as u32
                        })
                        .collect();
                    let mut k = 0;
                    for row in rows {
                        for term in row.as_ref() {
                            if !field.is_zero(&term.coefficient) {
                                let index = distinct
                                    .binary_search(&term.integral)
                                    .expect("every term integral is in its chunk");
                                value_part[k].write(term.coefficient);
                                column_part[k].write(columns[index]);
                                k += 1;
                            }
                        }
                    }
                    assert_eq!(k, value_part.len(), "every native slot is written");
                });
        }
        // SAFETY: the chunks partition `0..total` and every slot of every chunk was written
        // exactly once above (checked by the assertion in each chunk).
        unsafe {
            values.set_len(total);
            column_ids.set_len(total);
        }
        stages[1] = started.elapsed().as_secs_f64();
        (values, column_ids, row_ptrs, stages)
    }

    /// solve-elim: [`Self::add_rows`] with the full-reduction forward step
    /// (numerica `add_row_with_back_subs`) over native CSR rows from
    /// [`Self::csr_rows`] (parallel column lookups), serial, in row order,
    /// so the caller may drop its generated rows first. Wall seconds.
    pub(crate) fn eliminate_csr_full(
        &mut self,
        values: &[NumericalCoefficient],
        column_ids: &[u32],
        row_ptrs: &[usize],
    ) -> (Vec<Option<Integral<N>>>, f64) {
        let rows = row_ptrs.len().saturating_sub(1);
        let started = std::time::Instant::now();
        let progress = std::env::var_os("RUSTRED_SB_PROGRESS").is_some() && rows >= 10_000;
        let step = (rows / 50).max(1);
        let mut pivots = Vec::with_capacity(rows);
        for index in 0..rows {
            if progress && index > 0 && index % step == 0 {
                eprintln!(
                    "[sector-box elim] {:>6.1}s rows {index}/{} rank {} u_nnz {} l {} subtracted(acc) {} rss_kb {}",
                    started.elapsed().as_secs_f64(),
                    rows,
                    self.basis_len(),
                    self.u_nnz(),
                    self.l_entries(),
                    self.subtracted_accepted,
                    rss_kb()
                );
            }
            let (from, to) = (row_ptrs[index], row_ptrs[index + 1]);
            pivots.push(self.add_native_row(&values[from..to], &column_ids[from..to]));
        }
        (pivots, started.elapsed().as_secs_f64())
    }

    /// One native row (nonzero values, live column ids): forward step, L and
    /// counters. Shared by the serial paths.
    fn add_native_row(
        &mut self,
        values: &[NumericalCoefficient],
        column_ids: &[u32],
    ) -> Option<Integral<N>> {
        self.rows_seen += 1;
        let pivot = if self.full_reduction {
            self.reducer.add_row_with_back_subs(values, column_ids)?
        } else {
            self.reducer.add_row(values, column_ids)?
        };
        let basis_row = self.accepted_l_rows.len();
        let l = self.reducer.l();
        let l_row = l.row_ptrs().len() - 2;
        let dependencies = &l.col_idcs()[l.row_ptrs()[l_row]..l.row_ptrs()[l_row + 1]];
        debug_assert!(dependencies.contains(&(basis_row as u32)));
        debug_assert!(dependencies.iter().all(|&row| row as usize <= basis_row));
        {
            let u = self.reducer.u();
            let ptrs = u.row_ptrs();
            self.subtracted_accepted += dependencies
                .iter()
                .filter(|&&row| row as usize != basis_row)
                .map(|&row| (ptrs[row as usize + 1] - ptrs[row as usize]) as u64)
                .sum::<u64>();
        }
        self.dependency_edges += dependencies
            .iter()
            .filter(|&&row| row as usize != basis_row)
            .count();
        self.accepted_l_rows.push(l_row);
        Some(self.columns[pivot as usize])
    }

    pub(crate) fn add_rows_parallel<R: AsRef<[Term<N, NumericalCoefficient>]> + Sync>(
        &mut self,
        rows: &[R],
        options: ParallelOptions,
    ) -> (Vec<Option<Integral<N>>>, ParallelStats, [f64; 4]) {
        let mut stages = [0.0; 4];
        let (values, column_ids, row_ptrs, csr) = self.csr_rows(rows);
        stages[0] = csr[0];
        stages[1] = csr[1];
        let started = std::time::Instant::now();
        let (outcomes, stats) =
            self.reducer
                .add_csr_rows_parallel(&values, &column_ids, &row_ptrs, options);
        drop((values, column_ids, row_ptrs));
        stages[2] = started.elapsed().as_secs_f64();
        let started = std::time::Instant::now();
        self.rows_seen += rows.len();
        let mut pivots = Vec::with_capacity(outcomes.len());
        for outcome in outcomes {
            let Some(pivot) = outcome.pivot else {
                pivots.push(None);
                continue;
            };
            let basis_row = self.accepted_l_rows.len();
            let l_row = outcome
                .l_row
                .expect("pattern mode records an L row for every accepted row")
                as usize;
            let l = self.reducer.l();
            let dependencies = &l.col_idcs()[l.row_ptrs()[l_row]..l.row_ptrs()[l_row + 1]];
            debug_assert!(dependencies.contains(&(basis_row as u32)));
            debug_assert!(dependencies.iter().all(|&row| row as usize <= basis_row));
            self.dependency_edges += dependencies
                .iter()
                .filter(|&&row| row as usize != basis_row)
                .count();
            self.accepted_l_rows.push(l_row);
            pivots.push(Some(self.columns[pivot as usize]));
        }
        stages[3] = started.elapsed().as_secs_f64();
        (pivots, stats, stages)
    }
}

/// Exact replay failed to recover the numerical target pivot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MaterializationError {
    Resources(symbolica::utils::resources::ResourceLimitError),
    TooManyColumns,
    NonCanonicalRow {
        row: usize,
    },
    TargetAbsent,
    TargetNotPivot,
    CoefficientVariableMapMismatch,
    InvalidCoefficientVariablePriority,
    TargetOnlyDependentPrefix {
        row: usize,
    },
    TargetOnlyInvalidDecomposition(&'static str),
    CoefficientVariableRemap(String),
    FactorizedNativePanic {
        operation: &'static str,
    },
    InvalidFactorizedCoefficient(&'static str),
    InvalidTargetSelection(&'static str),
    FractionFreeNonPolynomialCoefficient {
        row: usize,
        term: usize,
    },
    FractionFreeMatrixBudget {
        rows: usize,
        columns: usize,
        limit: usize,
    },
    FractionFreeDimensionOverflow,
    #[cfg(feature = "reconstruction")]
    SemiNumericalReconstruction(String),
    /// A native nonzero forbidden-column minor witnesses full row rank for
    /// this exact selected frame/prefix. No nonzero generic source circuit can
    /// annihilate its forbidden columns; other frames/families are unaffected.
    #[cfg(feature = "reconstruction")]
    SourceFrameIneligible {
        rows: usize,
        forbidden_columns: usize,
    },
}

/// Native factorized replay of a shared finite-corner trace. Column ordering
/// and target admission belong to the common caller, not to the field choice.
pub(super) fn exact_materialize_factorized_targets<const N: usize>(
    rows: &[ExactRow<N>],
    columns: &[Integral<N>],
    order: &IntegralOrder<N>,
    target_columns: &[usize],
) -> Result<Vec<(usize, ExactRow<N>)>, MaterializationError> {
    let variables =
        variables::FrameVariables::try_new(rows, CoefficientVariableOrder::Original, &[])?;
    factorized::materialize_many(rows, columns, order, target_columns, &variables, |_| {})
}

impl fmt::Display for MaterializationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resources(error) => error.fmt(f),
            Self::TooManyColumns => write!(f, "exact integral-column count does not fit in u32"),
            Self::NonCanonicalRow { row } => {
                write!(
                    f,
                    "exact row {row} is not in distinct harder-first integral order"
                )
            }
            Self::TargetAbsent => {
                write!(f, "target integral is absent from the selected exact rows")
            }
            Self::TargetNotPivot => {
                write!(f, "selected exact rows do not produce the target pivot")
            }
            Self::TargetOnlyDependentPrefix { row } => write!(
                f,
                "target-only lifting requires an independent harder/target prefix; row {row} is empty or dependent"
            ),
            Self::TargetOnlyInvalidDecomposition(reason) => {
                write!(f, "invalid native target-only decomposition: {reason}")
            }
            Self::FractionFreeNonPolynomialCoefficient { row, term } => write!(
                f,
                "fraction-free lifting requires polynomial input over Z or Q; row {row}, term {term} has a zero or variable-dependent denominator"
            ),
            Self::FractionFreeMatrixBudget {
                rows,
                columns,
                limit,
            } => write!(
                f,
                "fraction-free matrix {rows}x{columns} exceeds the {limit}-entry initial allocation budget"
            ),
            Self::FractionFreeDimensionOverflow => {
                write!(f, "fraction-free matrix dimensions overflow native storage")
            }
            #[cfg(feature = "reconstruction")]
            Self::SemiNumericalReconstruction(reason) => {
                write!(f, "semi-numerical reconstruction failed: {reason}")
            }
            #[cfg(feature = "reconstruction")]
            Self::SourceFrameIneligible {
                rows,
                forbidden_columns,
            } => write!(
                f,
                "selected {rows}-row source frame/prefix has full generic row rank on its {forbidden_columns} forbidden columns; no terminal circuit exists within this frame/prefix"
            ),
            Self::CoefficientVariableMapMismatch => {
                write!(
                    f,
                    "selected exact coefficients have inconsistent variable maps"
                )
            }
            Self::FactorizedNativePanic { operation } => {
                write!(
                    f,
                    "native factorized exact lifting failed while {operation}"
                )
            }
            Self::InvalidFactorizedCoefficient(reason) => {
                write!(f, "invalid factorized exact-lift coefficient: {reason}")
            }
            Self::InvalidTargetSelection(reason) => {
                write!(f, "invalid exact target selection: {reason}")
            }
            Self::InvalidCoefficientVariablePriority => write!(
                f,
                "exact coefficient priority must permute the complete original variable map"
            ),
            Self::CoefficientVariableRemap(reason) => {
                write!(
                    f,
                    "native exact coefficient variable remap failed: {reason}"
                )
            }
        }
    }
}

impl std::error::Error for MaterializationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Resources(error) => Some(error),
            _ => None,
        }
    }
}

/// Replay pruned original rows over Symbolica's rational-polynomial field.
///
/// `rows` must be in the order returned by [`Discovery::trace`]. Like SpIRed's
/// `runGPLU`, stop when `target` is the new pivot and return that normalized U
/// row. Later pivots and back substitution are unnecessary for this solution.
#[cfg(test)]
pub fn exact_materialize<const N: usize>(
    rows: &[ExactRow<N>],
    order: &IntegralOrder<N>,
    target: Integral<N>,
) -> Result<ExactRow<N>, MaterializationError> {
    exact_materialize_with_observer(rows, order, target, |_| {})
}

/// The observer brackets each native exact row reduction, including dependent
/// inputs. It cannot change row order, pivots, or the early target stop.
#[cfg(test)]
pub fn exact_materialize_with_observer<const N: usize>(
    rows: &[ExactRow<N>],
    order: &IntegralOrder<N>,
    target: Integral<N>,
    observe: impl FnMut(MaterializationEvent<N>),
) -> Result<ExactRow<N>, MaterializationError> {
    exact_materialize_using_with_observer(
        rows,
        order,
        target,
        SymbolicExactBackend::Sparse,
        CoefficientVariableOrder::Original,
        &[],
        observe,
    )
}

/// Alternative backends change exact elimination scheduling, not the discovery
/// trace. They are diagnostics and grant no artifact or closure authority.
/// guard-fix (Y3c D4d): TEST-ONLY. It drops the witness poles; production lifts use
/// [`exact_materialize_witnessed`] so that every rule carries them as guards.
#[cfg(test)]
#[allow(
    clippy::collapsible_if,
    reason = "the pre-screen hook is one cfg-gated block"
)]
pub(super) fn exact_materialize_using_with_observer<const N: usize>(
    rows: &[ExactRow<N>],
    order: &IntegralOrder<N>,
    target: Integral<N>,
    backend: SymbolicExactBackend,
    coefficient_order: CoefficientVariableOrder,
    source_priority: &[usize],
    observe: impl FnMut(MaterializationEvent<N>),
) -> Result<ExactRow<N>, MaterializationError> {
    exact_materialize_witnessed(
        rows,
        order,
        target,
        backend,
        coefficient_order,
        source_priority,
        observe,
    )
    .map(|(row, _)| row)
}

/// [`exact_materialize_using_with_observer`] that also returns the witness
/// poles of the lift (guard-fix, see [`WitnessPoles`]). The row is identical.
pub(super) fn exact_materialize_witnessed<const N: usize>(
    rows: &[ExactRow<N>],
    order: &IntegralOrder<N>,
    target: Integral<N>,
    backend: SymbolicExactBackend,
    coefficient_order: CoefficientVariableOrder,
    source_priority: &[usize],
    mut observe: impl FnMut(MaterializationEvent<N>),
) -> Result<(ExactRow<N>, WitnessPoles), MaterializationError> {
    let mut columns = Vec::new();
    for (row_id, row) in rows.iter().enumerate() {
        if !row
            .windows(2)
            .all(|pair| order.compare(&pair[0].integral, &pair[1].integral) == Ordering::Less)
        {
            return Err(MaterializationError::NonCanonicalRow { row: row_id });
        }
        columns.extend(row.iter().map(|term| term.integral));
    }
    columns.sort_unstable_by(|a, b| order.compare(a, b));
    columns.dedup();
    let target_column = columns
        .binary_search_by(|column| order.compare(column, &target))
        .map_err(|_| MaterializationError::TargetAbsent)?;
    let variables = variables::FrameVariables::try_new(rows, coefficient_order, source_priority)?;
    observe(MaterializationEvent::FramePrepared {
        source_rows: rows.len(),
        integral_columns: columns.len(),
        target_column,
        input_terms: rows.iter().map(Vec::len).sum(),
        coefficient_variables: variables.original_len(),
        active_variables: variables.active_len(),
    });
    trace_dump::maybe_dump(rows, &columns, order, target_column);
    // Lift pre-screen (rr-consolidate): only when a caller installed a policy on this thread
    // (crate::node::screen::with_screen); the default engine path is unchanged.
    #[cfg(feature = "reconstruction")]
    if let Some(screen) = crate::node::screen::active() {
        let screened = screen.screens(rows.len(), target_column + 1);
        if screened || screen.pose_gated(rows.len()) {
            let measure = sampled::screen(
                rows,
                &columns,
                order,
                target_column,
                &variables,
                screen.max_points,
                screen.seed,
            )?;
            let symbolic_first = crate::node::screen::seed_schedule_override()
                == Some(super::SeedSchedule::SymbolicFirst);
            let decision = screen.decide_gated(&measure, symbolic_first, screened);
            crate::node::screen::record(measure, decision.clone());
            match decision {
                crate::node::screen::ScreenDecision::Refuse(reason) => {
                    return Err(MaterializationError::SemiNumericalReconstruction(format!(
                        "lift pre-screen refused: {reason}"
                    )));
                }
                crate::node::screen::ScreenDecision::Sampled => {
                    return sampled::materialize(
                        rows,
                        &columns,
                        order,
                        target_column,
                        &variables,
                        screen.sampled_threads.max(1),
                        screen.seed,
                        matches!(backend, SymbolicExactBackend::SampledStrict { .. }),
                        observe,
                    );
                }
                crate::node::screen::ScreenDecision::Pass => {}
            }
        }
    }
    if backend == SymbolicExactBackend::SparseFactorized {
        return factorized::materialize_witnessed(
            rows,
            &columns,
            order,
            target_column,
            &variables,
            observe,
        );
    }
    if backend == SymbolicExactBackend::SparseTargetOnly {
        return target_only::materialize_witnessed(
            rows,
            &columns,
            order,
            target_column,
            &variables,
            observe,
        );
    }
    if backend == SymbolicExactBackend::SparseTargetOnlyFactorized {
        return target_only::materialize_factorized_witnessed(
            rows,
            &columns,
            order,
            target_column,
            &variables,
            observe,
        );
    }
    #[cfg(feature = "reconstruction")]
    if let SymbolicExactBackend::SemiNumerical {
        diagnostics_enabled,
        max_degree,
        max_probes,
        max_attempts,
        max_primes,
    } = backend
    {
        return semi_numerical::materialize(
            rows,
            &columns,
            order,
            target_column,
            &variables,
            diagnostics_enabled,
            max_degree,
            max_probes,
            max_attempts,
            max_primes,
            observe,
        )
        .map(WitnessPoles::unrecorded);
    }
    #[cfg(feature = "reconstruction")]
    if let SymbolicExactBackend::Sampled {
        threads,
        seed,
        min_rows: _,
    }
    | SymbolicExactBackend::SampledStrict { threads, seed } = backend
    {
        let min_rows = match backend {
            SymbolicExactBackend::Sampled { min_rows, .. } => min_rows,
            _ => 0,
        };
        if rows.len() < min_rows {
            return target_only::materialize_factorized_witnessed(
                rows,
                &columns,
                order,
                target_column,
                &variables,
                observe,
            );
        }
        return sampled::materialize(
            rows,
            &columns,
            order,
            target_column,
            &variables,
            threads,
            seed,
            matches!(backend, SymbolicExactBackend::SampledStrict { .. }),
            observe,
        );
    }
    #[cfg(feature = "reconstruction")]
    if let SymbolicExactBackend::SemiNumericalSourceWeights {
        diagnostics_enabled,
        max_degree,
        max_probes,
        max_attempts,
        max_primes,
        max_cached_images,
        max_cached_values,
        max_weight_slots,
    } = backend
    {
        return semi_numerical::materialize_source_weights(
            rows,
            &columns,
            order,
            target_column,
            &variables,
            diagnostics_enabled,
            max_degree,
            max_probes,
            max_attempts,
            max_primes,
            max_cached_images,
            max_cached_values,
            max_weight_slots,
            observe,
        )
        .map(WitnessPoles::unrecorded);
    }
    if let SymbolicExactBackend::DenseFractionFree { max_matrix_entries } = backend {
        return fraction_free::materialize(
            rows,
            &columns,
            order,
            target_column,
            &variables,
            max_matrix_entries,
            observe,
        )
        .map(WitnessPoles::unrecorded);
    }
    sparse_materialize_witnessed(rows, &columns, order, target_column, &variables, observe)
}

/// The ordinary sparse backend with `LuLMode::Full`, returning the source-weight
/// poles of its target row as well ([`WitnessPoles`]); same pivots and row.
fn sparse_materialize_witnessed<const N: usize>(
    rows: &[ExactRow<N>],
    columns: &[Integral<N>],
    order: &IntegralOrder<N>,
    target_column: usize,
    variables: &variables::FrameVariables,
    mut observe: impl FnMut(MaterializationEvent<N>),
) -> Result<(ExactRow<N>, WitnessPoles), MaterializationError> {
    let native_columns = columns
        .len()
        .checked_add(1)
        .and_then(|count| u32::try_from(count).ok())
        .ok_or(MaterializationError::TooManyColumns)?;
    let field = ExactField::new(Z);
    let mut reducer = SparseRowReducer::new(native_columns, field, LuLMode::Full);
    let mut values = Vec::new();
    let mut column_ids = Vec::new();
    let mut one = None;
    for (ordinal, row) in rows.iter().enumerate() {
        values.clear();
        column_ids.clear();
        for term in row {
            if !term.coefficient.is_zero() {
                let column = columns
                    .binary_search_by(|column| order.compare(column, &term.integral))
                    .expect("exact column union contains every row integral");
                let mapped = variables.map_coefficient(&term.coefficient)?;
                if one.is_none() {
                    one = Some(crate::algebra::Coefficient::from(mapped.numerator.one()));
                }
                values.push(mapped);
                column_ids.push(column as u32);
            }
        }
        observe(MaterializationEvent::RowStarted {
            row: ordinal + 1,
            input_nonzeros: values.len(),
            reducer_rows: reducer.u().nrows() as usize,
            reducer_nonzeros: reducer.u().nvalues(),
        });
        let pivot = reducer.add_row(&values, &column_ids);
        observe(MaterializationEvent::RowFinished {
            row: ordinal + 1,
            pivot: pivot.map(|column| columns[column as usize]),
            reducer_rows: reducer.u().nrows() as usize,
            reducer_nonzeros: reducer.u().nvalues(),
        });
        if pivot == Some(target_column as u32) {
            let u = reducer.u();
            let last = u.nrows() as usize - 1;
            let start = u.row_ptrs()[last];
            let end = u.row_ptrs()[last + 1];
            let solution = u.col_idcs()[start..end]
                .iter()
                .zip(&u.values()[start..end])
                .map(|(&column, coefficient)| {
                    Ok(Term {
                        integral: columns[column as usize],
                        coefficient: variables.restore_coefficient(coefficient)?,
                    })
                })
                .collect::<Result<_, MaterializationError>>()?;
            let one = one.ok_or(MaterializationError::TargetNotPivot)?;
            let witness = target_only::witness_of_full_lower(
                &rows[..=ordinal],
                reducer.l(),
                last,
                one,
                &|value: &crate::algebra::Coefficient| Ok(vec![value.denominator.clone()]),
                &|poly| variables.restore_polynomial(poly),
                &|value: &crate::algebra::Coefficient| variables.restore_coefficient(value),
                &solution,
                false,
            )?;
            return Ok((solution, witness));
        }
    }
    Err(MaterializationError::TargetNotPivot)
}

/// Materialize the ordinary sparse exact backend after the backend-dispatch
/// layer has selected it.  Keeping this as a separate non-dispatch helper is
/// important for semi-numerical replay: replay must never instantiate the
/// backend dispatcher recursively through its generic observer type.
fn sparse_materialize<const N: usize>(
    rows: &[ExactRow<N>],
    columns: &[Integral<N>],
    order: &IntegralOrder<N>,
    target_column: usize,
    variables: &variables::FrameVariables,
    mut observe: impl FnMut(MaterializationEvent<N>),
) -> Result<ExactRow<N>, MaterializationError> {
    let native_columns = columns
        .len()
        .checked_add(1)
        .and_then(|count| u32::try_from(count).ok())
        .ok_or(MaterializationError::TooManyColumns)?;
    let field = ExactField::new(Z);
    let mut reducer = SparseRowReducer::new(native_columns, field, LuLMode::None);
    let mut values = Vec::new();
    let mut column_ids = Vec::new();
    for (ordinal, row) in rows.iter().enumerate() {
        values.clear();
        column_ids.clear();
        for term in row {
            if !term.coefficient.is_zero() {
                let column = columns
                    .binary_search_by(|column| order.compare(column, &term.integral))
                    .expect("exact column union contains every row integral");
                values.push(variables.map_coefficient(&term.coefficient)?);
                column_ids.push(column as u32);
            }
        }
        observe(MaterializationEvent::RowStarted {
            row: ordinal + 1,
            input_nonzeros: values.len(),
            reducer_rows: reducer.u().nrows() as usize,
            reducer_nonzeros: reducer.u().nvalues(),
        });
        let pivot = reducer.add_row(&values, &column_ids);
        observe(MaterializationEvent::RowFinished {
            row: ordinal + 1,
            pivot: pivot.map(|column| columns[column as usize]),
            reducer_rows: reducer.u().nrows() as usize,
            reducer_nonzeros: reducer.u().nvalues(),
        });
        if pivot == Some(target_column as u32) {
            let u = reducer.u();
            let start = u.row_ptrs()[u.nrows() as usize - 1];
            let end = u.row_ptrs()[u.nrows() as usize];
            return u.col_idcs()[start..end]
                .iter()
                .zip(&u.values()[start..end])
                .map(|(&column, coefficient)| {
                    Ok(Term {
                        integral: columns[column as usize],
                        coefficient: variables.restore_coefficient(coefficient)?,
                    })
                })
                .collect();
        }
    }
    Err(MaterializationError::TargetNotPivot)
}

#[cfg(test)]
mod tests;

/// solve-elim (profile): resident set size in kB from /proc/self/status.
pub(crate) fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmRSS:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|value| value.parse().ok())
        })
        .unwrap_or(0)
}
