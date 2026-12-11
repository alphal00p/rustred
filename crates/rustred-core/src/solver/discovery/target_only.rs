//! Native target-block GPLU and a one-shot full identity reconstruction.
//!
//! Write the unchanged source prefix as A=[F|R], with F ending at the target.
//! If every F row is independent, its GPLU has exactly the same pivots and
//! scales as full-A GPLU. With F=L U, native L^T w=e_j therefore recovers the
//! same monic target U row as the default backend, not another span solution.
//! The final native product checks every forbidden column and the unit target.
//! These temporary frame weights are not original-generator certificates.

use symbolica::domains::Field;
#[cfg(test)]
use symbolica::domains::SelfRing;
use symbolica::prelude::Z;
use symbolica::tensors::sparse::{LuLMode, SparseMatrix, SparseRowReducer};

use crate::algebra::Coefficient;
use crate::solver::inner;

use super::variables::FrameVariables;
use super::{
    ExactField, ExactRow, Integral, IntegralOrder, MaterializationError, MaterializationEvent,
    Term, factorized,
};

fn invalid(reason: &'static str) -> MaterializationError {
    MaterializationError::TargetOnlyInvalidDecomposition(reason)
}

pub(super) fn materialize<const N: usize>(
    rows: &[ExactRow<N>],
    columns: &[Integral<N>],
    order: &IntegralOrder<N>,
    target_column: usize,
    variables: &FrameVariables,
    observe: impl FnMut(MaterializationEvent<N>),
) -> Result<ExactRow<N>, MaterializationError> {
    materialize_in_field(
        rows,
        columns,
        order,
        target_column,
        ExactField::new(Z),
        &|value| variables.map_coefficient(value),
        &|value| variables.restore_coefficient(value),
        false,
        observe,
    )
}

/// Explicit native-field composition; no automatic backend selection.
pub(super) fn materialize_factorized<const N: usize>(
    rows: &[ExactRow<N>],
    columns: &[Integral<N>],
    order: &IntegralOrder<N>,
    target_column: usize,
    variables: &FrameVariables,
    observe: impl FnMut(MaterializationEvent<N>),
) -> Result<ExactRow<N>, MaterializationError> {
    use symbolica::domains::factorized_rational_polynomial::FactorizedRationalPolynomialField;
    let active = variables.active_variables();
    materialize_in_field(
        rows,
        columns,
        order,
        target_column,
        FactorizedRationalPolynomialField::<_, u16>::new(Z, active.clone()),
        &|value| factorized::factor(variables.map_coefficient(value)?, &active),
        &|value| variables.restore_coefficient(&factorized::ordinary(value, &active)?),
        true,
        observe,
    )
}

/// Several targets of one trace over Symbolica's factorized field. The block
/// ends at the last target column, so every target pivot lies in it; each
/// target's monic U row is rebuilt from the unchanged source prefix up to its
/// hit by `L^T w = e_j` and one full-row product, which checks the forbidden
/// columns and the unit target. Results keep pivot encounter order and carry
/// the caller's target ordinal, as [`factorized::materialize_many`] does. A
/// source row without a block pivot is a `TargetOnlyDependentPrefix` error.
///
/// The elimination runs here, row by row. The targets it hits are finished
/// after it: each source row is imported once, the diagonal of `L` is
/// inverted once for the rows some target depends on, and each target's
/// weights and rebuilt row are independent items of the caller's
/// [`crate::solver::InnerMap`], combined in hit order. The weights are the
/// unique solution of the same triangular system and every rebuilt row
/// passes the same native product check, so the result does not depend on
/// which thread finished which target. Errors are those of finishing each
/// hit as it occurs: the first failing hit's error, else the elimination's.
pub(super) fn materialize_many_factorized<const N: usize>(
    rows: &[ExactRow<N>],
    columns: &[Integral<N>],
    order: &IntegralOrder<N>,
    target_columns: &[usize],
    variables: &FrameVariables,
) -> Result<Vec<(usize, ExactRow<N>)>, MaterializationError> {
    use symbolica::domains::factorized_rational_polynomial::FactorizedRationalPolynomialField;
    let Some(&last) = target_columns.iter().max() else {
        return Ok(Vec::new());
    };
    let width = u32::try_from(columns.len())
        .ok()
        .filter(|width| width.checked_add(1).is_some())
        .ok_or(MaterializationError::TooManyColumns)?;
    if last >= columns.len() {
        return Err(MaterializationError::InvalidTargetSelection(
            "column outside frame",
        ));
    }
    let mut wanted = vec![None; last + 1];
    for (target, &column) in target_columns.iter().enumerate() {
        if wanted[column].replace(target).is_some() {
            return Err(MaterializationError::InvalidTargetSelection(
                "duplicate target column",
            ));
        }
    }
    let active = variables.active_variables();
    let field = FactorizedRationalPolynomialField::<_, u16>::new(Z, active.clone());
    let import =
        |value: &Coefficient| factorized::factor(variables.map_coefficient(value)?, &active);
    let export = |value: &factorized::NativeCoefficient| {
        variables.restore_coefficient(&factorized::ordinary(value, &active)?)
    };
    let one = import(&input_one(rows)?)?;
    let block_columns =
        u32::try_from(last + 2).map_err(|_| MaterializationError::TooManyColumns)?;
    // Each source row is imported once and in full. Its terms before the
    // first one past the block feed the elimination; the whole row feeds the
    // rebuilt target rows. `failed[r]` is row r's first failed import, which
    // stops its import; a failure among the block terms stops the elimination.
    let mut imported = Imported {
        sources: SparseMatrix::new(0, width, field.clone()),
        failed: Vec::with_capacity(rows.len()),
        blocks: Vec::with_capacity(rows.len()),
        stopped: None,
    };
    // Import the next row; false if a block term failed.
    let import_next = |imported: &mut Imported<_>| {
        let row = &rows[imported.failed.len()];
        let mut values = Vec::with_capacity(row.len());
        let mut ids = Vec::with_capacity(row.len());
        let mut block = None;
        let mut error = None;
        for term in row {
            if term.coefficient.is_zero() {
                continue;
            }
            let column = column_id(columns, order, &term.integral);
            if column > last && block.is_none() {
                block = Some(values.len());
            }
            match import(&term.coefficient) {
                Ok(value) => {
                    values.push(value);
                    ids.push(column as u32);
                }
                Err(failure) => {
                    error = Some(failure);
                    break;
                }
            }
        }
        let block_error = error.clone().filter(|_| block.is_none());
        let block = block.unwrap_or(values.len());
        imported.sources.add_row(values, ids);
        imported.failed.push(error);
        if block_error.is_some() {
            imported.stopped = block_error;
            return false;
        }
        imported.blocks.push(block);
        true
    };
    let term = |value: &factorized::NativeCoefficient, column: usize| {
        Ok(Term {
            integral: columns[column],
            coefficient: export(value)?,
        })
    };
    if rows.len() >= thresholds().0 {
        // A large block: every row first, then rows reduced ahead on the
        // caller's threads. Symbolica's reducer below if a native operation
        // panicked, the rows ran out, or a rebuilt row fails its check.
        //
        // Importing every row first imports no row the elimination leaves
        // unused: a numerical trace (`trace_many`) holds only the rows its
        // modular hits depend on, so its last row is a hit, and the exact
        // elimination decides every row up to it unless it falls back.
        // Measured in the 16-worker D186 and D187 fits: all 654 and 317
        // large lifts decided every row they imported (184,980 and 90,224
        // rows), the imports took 3.3 and 1.6 s in all, and no lift imported
        // more than 2.6 MB of coefficients.
        while imported.failed.len() < rows.len() && import_next(&mut imported) {}
        let ahead = eliminate_ahead(
            &field,
            block_columns,
            &imported,
            &wanted,
            target_columns.len(),
            &one,
            &term,
        );
        #[cfg(test)]
        AHEAD.with(|counts| {
            let (answered, left) = counts.get();
            counts.set(if ahead.is_some() {
                (answered + 1, left)
            } else {
                (answered, left + 1)
            });
        });
        if let Some(solutions) = ahead {
            return solutions;
        }
    }
    let mut reducer = native(true, "constructing the target-block reducer", || {
        SparseRowReducer::new(block_columns, field.clone(), LuLMode::Full)
    })?;
    let mut hits = Vec::with_capacity(target_columns.len());
    let mut outcome = Err(MaterializationError::TargetNotPivot);
    for ordinal in 0..rows.len() {
        if ordinal == imported.blocks.len()
            && (imported.stopped.is_some() || !import_next(&mut imported))
        {
            outcome = Err(imported.stopped.clone().expect("a stopped import"));
            break;
        }
        let (values, ids) = imported.block(ordinal);
        let pivot = match native(true, "reducing a target-block source row", || {
            reducer.add_row(values, ids)
        }) {
            Ok(pivot) => pivot,
            Err(error) => {
                outcome = Err(error);
                break;
            }
        };
        let Some(pivot) = pivot else {
            outcome = Err(MaterializationError::TargetOnlyDependentPrefix { row: ordinal + 1 });
            break;
        };
        let prefix_len = ordinal + 1;
        if reducer.l().nrows() as usize != prefix_len || reducer.l().ncols() as usize != prefix_len
        {
            outcome = Err(invalid(
                "L does not represent the complete independent source prefix",
            ));
            break;
        }
        let Some(target) = wanted.get_mut(pivot as usize).and_then(Option::take) else {
            continue;
        };
        hits.push(Hit {
            target,
            row: ordinal,
            column: pivot as usize,
        });
        if hits.len() == target_columns.len() {
            outcome = Ok(());
            break;
        }
    }
    // Only L is needed from here on.
    let lower = reducer.l().clone();
    drop(reducer);
    let solutions = finish_hits(
        &lower,
        &imported.sources,
        &imported.failed,
        &hits,
        &one,
        &term,
    )?;
    outcome.map(|()| solutions)
}

/// Source rows imported for a many-target lift.
struct Imported<F: Field> {
    /// Every imported row in full (up to a failed import).
    sources: SparseMatrix<F>,
    /// Each imported row's failed import, if any.
    failed: Vec<Option<MaterializationError>>,
    /// The length of each usable row's block prefix (the terms up to the
    /// last target column).
    blocks: Vec<usize>,
    /// The failed import of a block term that ended the usable rows.
    stopped: Option<MaterializationError>,
}

impl<F: Field> Imported<F> {
    fn block(&self, row: usize) -> (&[F::Element], &[u32]) {
        let start = self.sources.row_ptrs()[row];
        let end = start + self.blocks[row];
        (
            &self.sources.values()[start..end],
            &self.sources.col_idcs()[start..end],
        )
    }
}

/// The many-target lift of a large block with its rows reduced ahead
/// ([`elimination`]). `None` if it cannot answer for Symbolica's reducer
/// (a native operation panicked, the usable rows ran out, or the rows fail
/// their checks), which the caller then runs; otherwise the reducer's
/// answer, as it has the same pivots and `L`.
fn eliminate_ahead<F, T>(
    field: &F,
    block_columns: u32,
    imported: &Imported<F>,
    wanted: &[Option<usize>],
    targets: usize,
    one: &F::Element,
    term: &(dyn Fn(&F::Element, usize) -> Result<T, MaterializationError> + Sync),
) -> Option<Result<Vec<(usize, Vec<T>)>, MaterializationError>>
where
    F: Field + Sync,
    F::Element: Send + Sync,
    T: Send,
{
    let rows = (0..imported.blocks.len())
        .map(|row| imported.block(row))
        .collect::<Vec<_>>();
    let target = wanted.iter().map(Option::is_some).collect::<Vec<_>>();
    let eliminated = elimination::eliminate(
        field,
        block_columns,
        &rows,
        &target,
        targets,
        ELIMINATION_LANES,
        true,
    )?;
    let mut wanted = wanted.to_vec();
    let mut hits = Vec::with_capacity(targets);
    for (row, &pivot) in eliminated.pivots.iter().enumerate() {
        if let Some(target) = wanted.get_mut(pivot as usize).and_then(Option::take) {
            hits.push(Hit {
                target,
                row,
                column: pivot as usize,
            });
        }
    }
    let outcome = match eliminated.end {
        elimination::End::Complete if hits.len() == targets => Ok(()),
        elimination::End::Dependent { row } if hits.len() < targets => {
            Err(MaterializationError::TargetOnlyDependentPrefix { row: row + 1 })
        }
        _ => return None,
    };
    let solutions = finish_hits(
        &eliminated.lower,
        &imported.sources,
        &imported.failed,
        &hits,
        one,
        term,
    )
    .ok()?;
    Some(outcome.map(|()| solutions))
}

/// Many-target lifts of at least this many source rows reduce rows ahead.
const ELIMINATION_ROWS: usize = 192;

#[cfg(test)]
thread_local! {
    /// Large-block lifts on this thread answered by [`eliminate_ahead`], and
    /// those it left to Symbolica's reducer.
    pub(super) static AHEAD: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };
    /// [`ELIMINATION_ROWS`] and [`SHARED_FINISH_ROWS`] for the lifts on this
    /// thread: by default zero, so that small systems take the paths of
    /// large lifts (see [`with_thresholds`]).
    static THRESHOLDS: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };
}

/// Run `f` with the lifts on this thread taking `elimination` source rows
/// for [`ELIMINATION_ROWS`] and `finish` for [`SHARED_FINISH_ROWS`].
#[cfg(test)]
pub(crate) fn with_thresholds<R>(elimination: usize, finish: usize, f: impl FnOnce() -> R) -> R {
    struct Restore((usize, usize));
    impl Drop for Restore {
        fn drop(&mut self) {
            THRESHOLDS.set(self.0);
        }
    }
    let _restore = Restore(THRESHOLDS.replace((elimination, finish)));
    f()
}

/// Large-block lifts on this thread so far: those [`eliminate_ahead`]
/// answered, and those it left to Symbolica's reducer.
#[cfg(test)]
pub(crate) fn ahead_counts() -> (usize, usize) {
    AHEAD.get()
}

/// [`ELIMINATION_ROWS`] and [`SHARED_FINISH_ROWS`] (in tests, this thread's
/// values).
fn thresholds() -> (usize, usize) {
    #[cfg(test)]
    return THRESHOLDS.get();
    #[cfg(not(test))]
    (ELIMINATION_ROWS, SHARED_FINISH_ROWS)
}

/// Lanes of the elimination of a large target block (at most this many
/// threads reduce its rows at once).
const ELIMINATION_LANES: usize = 16;

/// A target pivot found by the target-block elimination.
#[derive(Clone, Copy, Debug)]
struct Hit {
    /// The caller's target ordinal.
    target: usize,
    /// The source row whose pivot it is.
    row: usize,
    /// Its column.
    column: usize,
}

/// Rebuild every hit's monic U row from the full `sources` with weights
/// solving `L^T w = e_row`, as [`solve_transposed_lower`] and [`reconstruct`]
/// do one at a time, and check each. `lower` is the elimination's `L`, whose
/// row r was reduced by the U rows of its strictly lower entries, ending with
/// its own leading coefficient. The first failing hit's error is returned:
/// a malformed L prefix, a failed import of a source row up to the hit, a
/// native panic or a failed product check.
fn finish_hits<F, T>(
    lower: &SparseMatrix<F>,
    sources: &SparseMatrix<F>,
    failed: &[Option<MaterializationError>],
    hits: &[Hit],
    one: &F::Element,
    term: &(dyn Fn(&F::Element, usize) -> Result<T, MaterializationError> + Sync),
) -> Result<Vec<(usize, Vec<T>)>, MaterializationError>
where
    F: Field + Sync,
    F::Element: Send + Sync,
    T: Send,
{
    let Some(count) = hits.last().map(|hit| hit.row + 1) else {
        return Ok(Vec::new());
    };
    let field = lower.field();
    // Column i of L below its diagonal, in source row order, and the first
    // malformed L row.
    let mut diagonal = Vec::with_capacity(count);
    let mut below: Vec<Vec<(usize, &F::Element)>> = vec![Vec::new(); count];
    let mut broken = None;
    for row in 0..count.min(lower.nrows() as usize) {
        let entries = lower.row_ptrs()[row]..lower.row_ptrs()[row + 1];
        let mut own = None;
        for position in entries {
            let column = lower.col_idcs()[position] as usize;
            let value = &lower.values()[position];
            if column > row {
                broken = Some((row, invalid("L contains an entry above its diagonal")));
            } else if column == row {
                if own.replace(value).is_some() || field.is_zero(value) {
                    broken = Some((row, invalid(MISSING_DIAGONAL)));
                }
            } else if below[column].last().is_some_and(|(source, _)| *source == row) {
                broken = Some((row, invalid(MISSING_DIAGONAL)));
            } else {
                below[column].push((row, value));
            }
            if broken.is_some() {
                break;
            }
        }
        match own {
            Some(value) if broken.is_none() => diagonal.push(value),
            _ => {
                broken.get_or_insert_with(|| (row, invalid(MISSING_DIAGONAL)));
                break;
            }
        }
    }
    if broken.is_none() && diagonal.len() < count {
        broken = Some((diagonal.len(), invalid(MISSING_DIAGONAL)));
    }
    // The source rows each hit depends on through L, highest first.
    let mut reaches = Vec::with_capacity(hits.len());
    let mut needed = vec![false; count];
    let mut seen = vec![usize::MAX; count];
    for (ordinal, hit) in hits.iter().enumerate() {
        if broken.as_ref().is_some_and(|(row, _)| *row <= hit.row) {
            reaches.push(Vec::new());
            continue;
        }
        let mut reach = vec![hit.row];
        seen[hit.row] = ordinal;
        let mut next = 0;
        while let Some(&row) = reach.get(next) {
            next += 1;
            for position in lower.row_ptrs()[row]..lower.row_ptrs()[row + 1] {
                let column = lower.col_idcs()[position] as usize;
                if column < row && seen[column] != ordinal {
                    seen[column] = ordinal;
                    reach.push(column);
                }
            }
        }
        reach.sort_unstable_by(|left, right| right.cmp(left));
        for &row in &reach {
            needed[row] = true;
        }
        reaches.push(reach);
    }
    let needed: Vec<usize> = (0..count).filter(|&row| needed[row]).collect();
    let offer = count >= thresholds().1;
    let inverted = inner::map_inner_if(offer, needed.len(), |item| {
        native(true, "inverting a lower diagonal entry", || {
            field.inv(diagonal[needed[item]])
        })
    });
    let mut inverses = vec![None; count];
    for (&row, inverse) in needed.iter().zip(&inverted) {
        inverses[row] = Some(inverse);
    }
    let finished = inner::map_inner_if(offer, hits.len(), |ordinal| {
        let hit = &hits[ordinal];
        if let Some((row, error)) = &broken
            && *row <= hit.row
        {
            return Err(error.clone());
        }
        let reach = &reaches[ordinal];
        let inverse = |row: usize| inverses[row].expect("every reached row is inverted");
        if let Some(Err(error)) = reach
            .iter()
            .rev()
            .map(|&row| inverse(row))
            .find(|inverse| inverse.is_err())
        {
            return Err(error.clone());
        }
        let inverse = |row: usize| inverse(row).as_ref().expect("checked above");
        let weights = native(true, "solving target weights", || {
            let mut weights: Vec<Option<F::Element>> = vec![None; hit.row + 1];
            for &row in reach {
                if row == hit.row {
                    weights[row] = Some(field.mul(one, inverse(row)));
                    continue;
                }
                let mut sum: Option<F::Element> = None;
                for &(source, value) in &below[row] {
                    if source > hit.row {
                        break;
                    }
                    if let Some(weight) = &weights[source] {
                        let product = field.mul(value, weight);
                        sum = Some(match sum {
                            Some(sum) => field.add(&sum, &product),
                            None => product,
                        });
                    }
                }
                if let Some(sum) = sum.filter(|sum| !field.is_zero(sum)) {
                    weights[row] = Some(field.neg(&field.mul(&sum, inverse(row))));
                }
            }
            let mut matrix = SparseMatrix::new(0, sources.nrows(), field.clone());
            let (ids, values): (Vec<u32>, Vec<F::Element>) = weights
                .into_iter()
                .enumerate()
                .filter_map(|(row, weight)| Some((row as u32, weight?)))
                .unzip();
            matrix.add_row(values, ids);
            matrix
        })?;
        if let Some(error) = failed[..=hit.row].iter().flatten().next() {
            return Err(error.clone());
        }
        let product = native(
            true,
            "multiplying target weights by full sources",
            || &weights * sources,
        )?;
        if product.col_idcs().first().copied() != Some(hit.column as u32)
            || product
                .values()
                .first()
                .is_none_or(|value| !product.field().is_one(value))
        {
            return Err(invalid(
                "full source product has a forbidden term or nonunit target",
            ));
        }
        product
            .col_idcs()
            .iter()
            .zip(product.values())
            .map(|(&column, value)| term(value, column as usize))
            .collect::<Result<Vec<_>, _>>()
            .map(|row| (hit.target, row))
    });
    finished.into_iter().collect()
}

/// Source rows up to the last hit from which a lift offers its finish to
/// the caller's [`crate::solver::InnerMap`]. Smaller lifts take milliseconds
/// and finish here: sharing them would cost more than it saves. (In D187's
/// `06ce` family, 57 of 2,142 lifts reach this size and hold 72 % of the
/// finish work.) Tests offer every finish by default, so that small systems
/// exercise it.
const SHARED_FINISH_ROWS: usize = 192;

const MISSING_DIAGONAL: &str = "L has a missing/zero diagonal or repeated source entry";

/// Shared schedule over a native field. The closures only transport coefficients;
/// every algebraic operation remains in Symbolica's reducer/matrix services.
fn materialize_in_field<const N: usize, F: Field>(
    rows: &[ExactRow<N>],
    columns: &[Integral<N>],
    order: &IntegralOrder<N>,
    target_column: usize,
    field: F,
    import: &impl Fn(&Coefficient) -> Result<F::Element, MaterializationError>,
    export: &impl Fn(&F::Element) -> Result<Coefficient, MaterializationError>,
    catch_native: bool,
    mut observe: impl FnMut(MaterializationEvent<N>),
) -> Result<ExactRow<N>, MaterializationError> {
    // Admit the full reconstruction width, not only the smaller target block.
    // The sentinel convention is shared with the full sparse backends.
    u32::try_from(columns.len())
        .ok()
        .and_then(|width| width.checked_add(1))
        .ok_or(MaterializationError::TooManyColumns)?;
    // Authenticate the entire input, including explicit zeros, tail-only terms
    // and rows after the eventual hit, before a shortcut can omit them.
    let one = import(&input_one(rows)?)?;
    // Common preflight checked distinct sorted source terms and every
    // coefficient map. The trailing zero sentinel is retained.
    let block_columns =
        u32::try_from(target_column + 2).map_err(|_| MaterializationError::TooManyColumns)?;
    let mut reducer = native(
        catch_native,
        "constructing the target-block reducer",
        || SparseRowReducer::new(block_columns, field, LuLMode::Full),
    )?;
    observe(MaterializationEvent::TargetBlockStarted {
        columns: target_column + 1,
    });
    let mut values = Vec::new();
    let mut ids = Vec::new();
    for (ordinal, row) in rows.iter().enumerate() {
        values.clear();
        ids.clear();
        for term in row {
            if term.coefficient.is_zero() {
                continue;
            }
            let column = column_id(columns, order, &term.integral);
            if column > target_column {
                break;
            }
            values.push(import(&term.coefficient)?);
            ids.push(column as u32);
        }
        observe(MaterializationEvent::RowStarted {
            row: ordinal + 1,
            input_nonzeros: values.len(),
            reducer_rows: reducer.u().nrows() as usize,
            reducer_nonzeros: reducer.u().nvalues(),
        });
        let pivot = native(catch_native, "reducing a target-block source row", || {
            reducer.add_row(&values, &ids)
        })?;
        observe(MaterializationEvent::RowFinished {
            row: ordinal + 1,
            pivot: pivot.map(|column| columns[column as usize]),
            reducer_rows: reducer.u().nrows() as usize,
            reducer_nonzeros: reducer.u().nvalues(),
        });
        if pivot.is_none() {
            return Err(MaterializationError::TargetOnlyDependentPrefix { row: ordinal + 1 });
        }
        let prefix_len = ordinal + 1;
        if reducer.l().nrows() as usize != prefix_len || reducer.l().ncols() as usize != prefix_len
        {
            return Err(invalid(
                "L does not represent the complete independent source prefix",
            ));
        }
        if pivot != Some(target_column as u32) {
            continue;
        }
        observe(MaterializationEvent::TargetWeightsStarted {
            rows: prefix_len,
            lower_nonzeros: reducer.l().nvalues(),
        });
        let weights = solve_transposed_lower(reducer.l(), ordinal, one, catch_native)?;
        observe(MaterializationEvent::TargetWeightsFinished {
            nonzero_weights: weights.nvalues(),
        });
        // Do not retain the full exact L/U alongside the reconstructed A.
        drop(reducer);
        observe(MaterializationEvent::TargetReconstructionStarted {
            rows: prefix_len,
            columns: columns.len(),
        });
        let result = reconstruct(
            &rows[..prefix_len],
            columns,
            order,
            target_column,
            import,
            export,
            weights,
            catch_native,
        )?;
        observe(MaterializationEvent::TargetReconstructionFinished {
            output_terms: result.len(),
        });
        return Ok(result);
    }
    Err(MaterializationError::TargetNotPivot)
}

fn input_one<const N: usize>(rows: &[ExactRow<N>]) -> Result<Coefficient, MaterializationError> {
    let first = rows
        .iter()
        .flatten()
        .next()
        .ok_or(MaterializationError::TargetNotPivot)?;
    let variables = first.coefficient.numerator.variables();
    for term in rows.iter().flatten() {
        if term.coefficient.numerator.variables() != variables
            || term.coefficient.denominator.variables() != variables
        {
            return Err(MaterializationError::CoefficientVariableMapMismatch);
        }
        if term.coefficient.denominator.is_zero() {
            return Err(MaterializationError::InvalidFactorizedCoefficient(
                "zero input denominator",
            ));
        }
    }
    // RationalPolynomialField has no registered map of its own. Its generic
    // `one()` is not a substitute for a unit in this exact frame's context.
    Ok(first.coefficient.numerator.one().into())
}

fn native<T>(
    catch_native: bool,
    operation: &'static str,
    function: impl FnOnce() -> T,
) -> Result<T, MaterializationError> {
    if catch_native {
        factorized::native(operation, function)
    } else {
        // Ordinary target-only preserves its original native panic behavior.
        Ok(function())
    }
}

/// Transpose sparse structure only; all normalization/back substitution is
/// native. L columns need not be sorted in pivot-acceptance order. Iterating
/// its source rows in order nevertheless builds sorted rows of L^T.
pub(super) fn solve_transposed_lower<F: Field>(
    lower: &SparseMatrix<F>,
    target_row: usize,
    one: F::Element,
    catch_native: bool,
) -> Result<SparseMatrix<F>, MaterializationError> {
    let count = lower.nrows() as usize;
    if count == 0 || lower.ncols() as usize != count || target_row >= count {
        return Err(invalid(
            "L must be nonempty and square with a valid target row",
        ));
    }
    if lower.values().is_empty() {
        return Err(invalid("empty L"));
    }
    let field = lower.field();
    let mut transposed: Vec<Vec<(u32, &F::Element)>> = vec![Vec::new(); count];
    for source in 0..count {
        for position in lower.row_ptrs()[source]..lower.row_ptrs()[source + 1] {
            let column = lower.col_idcs()[position] as usize;
            if column > source {
                return Err(invalid("L contains an entry above its diagonal"));
            }
            transposed[column].push((source as u32, &lower.values()[position]));
        }
    }
    let augmented_columns = lower
        .ncols()
        .checked_add(1)
        .ok_or(MaterializationError::TooManyColumns)?;
    let mut solver = native(catch_native, "constructing the triangular reducer", || {
        SparseRowReducer::new(augmented_columns, field.clone(), LuLMode::None)
    })?;
    for (row, terms) in transposed.into_iter().enumerate() {
        if terms
            .first()
            .is_none_or(|(column, value)| *column as usize != row || field.is_zero(value))
            || terms.windows(2).any(|pair| pair[0].0 >= pair[1].0)
        {
            return Err(invalid(
                "L has a missing/zero diagonal or repeated source entry",
            ));
        }
        let mut values: Vec<_> = terms.iter().map(|(_, value)| (*value).clone()).collect();
        let mut ids: Vec<_> = terms.iter().map(|(column, _)| *column).collect();
        if row == target_row {
            ids.push(lower.ncols());
            values.push(one.clone());
        }
        // Each upper-triangular row takes the native direct-normalization path.
        // Raw nonunit pivots must not go to from_upper_triangular_matrix.
        if native(catch_native, "normalizing a triangular row", || {
            solver.add_row(&values, &ids)
        })? != Some(row as u32)
        {
            return Err(invalid(
                "native triangular normalization changed the expected pivot",
            ));
        }
    }
    native(catch_native, "solving target weights", || {
        solver.back_substitute()
    })?;
    let mut values = Vec::new();
    let mut ids = Vec::new();
    let upper = solver.u();
    for variable in 0..count {
        let row = solver.pivots()[variable]
            .ok_or_else(|| invalid("native triangular solution is missing a pivot"))?
            as usize;
        for position in upper.row_ptrs()[row]..upper.row_ptrs()[row + 1] {
            let column = upper.col_idcs()[position] as usize;
            let value = &upper.values()[position];
            if column == count {
                if !field.is_zero(value) {
                    values.push(value.clone());
                    ids.push(variable as u32);
                }
            } else if column != variable || !field.is_one(value) {
                return Err(invalid(
                    "native triangular solution retains an unsolved coefficient",
                ));
            }
        }
    }
    let mut result = SparseMatrix::new(0, lower.ncols(), field.clone());
    result.add_row(values, ids);
    Ok(result)
}

fn reconstruct<const N: usize, F: Field>(
    rows: &[ExactRow<N>],
    columns: &[Integral<N>],
    order: &IntegralOrder<N>,
    target_column: usize,
    import: &impl Fn(&Coefficient) -> Result<F::Element, MaterializationError>,
    export: &impl Fn(&F::Element) -> Result<Coefficient, MaterializationError>,
    weights: SparseMatrix<F>,
    catch_native: bool,
) -> Result<ExactRow<N>, MaterializationError> {
    if weights.nrows() != 1 || weights.ncols() as usize != rows.len() {
        return Err(invalid(
            "source weights do not match the unchanged source prefix",
        ));
    }
    let mut original = SparseMatrix::new(0, columns.len() as u32, weights.field().clone());
    for row in rows {
        let mut values = Vec::with_capacity(row.len());
        let mut ids = Vec::with_capacity(row.len());
        for term in row {
            if !term.coefficient.is_zero() {
                values.push(import(&term.coefficient)?);
                ids.push(column_id(columns, order, &term.integral) as u32);
            }
        }
        original.add_row(values, ids);
    }
    // Native sparse multiplication accumulates only one output row. No local
    // matrix/field elimination or coefficient-combination kernel is introduced.
    let product = native(
        catch_native,
        "multiplying target weights by full sources",
        || &weights * &original,
    )?;
    if product.col_idcs().first().copied() != Some(target_column as u32)
        || product
            .values()
            .first()
            .is_none_or(|value| !product.field().is_one(value))
    {
        return Err(invalid(
            "full source product has a forbidden term or nonunit target",
        ));
    }
    product
        .col_idcs()
        .iter()
        .zip(product.values())
        .map(|(&column, coefficient)| {
            Ok(Term {
                integral: columns[column as usize],
                coefficient: export(coefficient)?,
            })
        })
        .collect()
}

fn column_id<const N: usize>(
    columns: &[Integral<N>],
    order: &IntegralOrder<N>,
    integral: &Integral<N>,
) -> usize {
    columns
        .binary_search_by(|column| order.compare(column, integral))
        .expect("common exact-frame registry contains every source term")
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod benchmark;

#[cfg(test)]
mod random_systems;

mod elimination;
