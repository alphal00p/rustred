//! The reduction of a demand given as a truncated series in `t = d - d0`
//! ([`super::super::SweepOptions::series`]), with the elimination of the sector
//! made ONCE at `d0` (the learn or replay of the sector at the sweep's point).
//!
//! The rows are of degree one in `t`: `A(t) = A0 + t A1` exactly, with `A1` the
//! dimension parts of the relations (`Templates::dimension_rows`). The
//! multipliers of the used relations solve `A_P(t)^T lambda(t) = w_P(t)` (`P` the
//! solved columns and late pivots), so order by order
//!
//! ```text
//! A_P0^T lambda_k = (w_k - A1^T lambda_{k-1})_P
//! ```
//!
//! which is ONE application of the recorded elimination at `d0` (late relations,
//! then the adjoint) to the corrected demand `u_k = w_k - A1^T lambda_{k-1}`. The
//! masters of order `k` are what that application leaves on the free columns; the
//! pushes of order `k` are `-(P0^T lambda_k + P1^T lambda_{k-1})`, `P` the
//! pinching terms. Nothing is reconstructed here: the masters and the pushes are
//! carried as series down to the children, and truncated arithmetic modulo
//! `t^N` is exact, so every order below `N` is exact.
//!
//! - The applications are sequential in the order (order `k` needs
//!   `lambda_{k-1}`). The pushes of a block of `B` orders are made in one pass over
//!   the used relations and their pinching terms, each relation's multipliers as a
//!   contiguous vector of `B` orders (`B = 1`: the scalar loop of the engine's
//!   push). The width changes no value.
//! - A reduction continues where an earlier one of the same sector stopped when
//!   it is given the multipliers of the order before its first one
//!   ([`SeriesSlots`] numbers them): the sweep in chunks of orders keeps only
//!   those between its chunks.

use std::time::Instant;

use super::super::super::SolverError;
use super::super::boxes::{MAX_POWER, MAX_SLOTS};
use super::super::flat::Layout;
use super::super::point::{Deferred, Fe};
use super::super::rows::Rows;
use super::push::{Children, NONE, PushPlan};
use super::{FlatReduction, LearnedSector, Seed};

/// What one series reduction (one demand, the orders of one call) did.
#[derive(Clone, Debug, Default)]
pub(in super::super) struct SeriesStats {
    pub(in super::super) correction_seconds: f64,
    pub(in super::super) adjoint_seconds: f64,
    pub(in super::super) push_seconds: f64,
    /// Multiply-adds of the corrections `A1^T lambda`.
    pub(in super::super) correction_terms: u64,
    /// Events of the elimination applied (all orders).
    pub(in super::super) adjoint_events: u64,
    /// In-sector terms subtracted by the applications (all orders).
    pub(in super::super) adjoint_terms: u64,
    /// Nonzero multipliers (all orders).
    pub(in super::super) used: u64,
    /// Pinching terms visited by the pushes (all orders).
    pub(in super::super) push_terms: u64,
}

/// Every relation that an application can use, numbered once per sector: the
/// multipliers of one order are a dense vector over these slots.
pub(in super::super) struct SeriesSlots {
    relations: Vec<(u32, Seed)>,
    /// Per level: the first slot of the front's raw rows.
    front: Vec<usize>,
    /// Per level and block: the first slot of the block's rows.
    block: Vec<Vec<usize>>,
    /// The first slot of the late relations.
    late: usize,
    /// The slots grouped by seed.
    order: Vec<u32>,
    /// A number of the relations and their order: two eliminations with the same
    /// number number their multipliers alike.
    fingerprint: u64,
}

impl SeriesSlots {
    pub(in super::super) fn len(&self) -> usize {
        self.relations.len()
    }

    pub(in super::super) fn fingerprint(&self) -> u64 {
        self.fingerprint
    }
}

impl LearnedSector {
    /// The slots of the relations of this elimination.
    pub(in super::super) fn series_slots(&self) -> SeriesSlots {
        let mut relations = Vec::new();
        let mut front = Vec::with_capacity(self.levels.len());
        let mut block = Vec::with_capacity(self.levels.len());
        for level in &self.levels {
            let mut starts = Vec::with_capacity(level.blocks.len());
            for b in &level.blocks {
                starts.push(relations.len());
                for &row in &b.rows {
                    relations.push((row, b.seed));
                }
            }
            block.push(starts);
            front.push(relations.len());
            relations.extend(level.front.rows.iter().copied());
        }
        let late = relations.len();
        relations.extend(self.late.iter().map(|late| (late.field, late.seed)));
        let mut order: Vec<u32> = (0..relations.len() as u32).collect();
        order.sort_by_key(|&slot| {
            let seed = relations[slot as usize].1;
            (seed.state, seed.degree, seed.monomial, slot)
        });
        let mut fingerprint = 0xCBF2_9CE4_8422_2325u64;
        let mut mix = |value: u64| {
            fingerprint = (fingerprint ^ value).wrapping_mul(0x0000_0100_0000_01B3);
        };
        mix(relations.len() as u64);
        mix(late as u64);
        for &(field, seed) in &relations {
            mix(u64::from(field));
            mix(seed.degree as u64);
            mix(seed.state as u64);
            mix(seed.monomial as u64);
        }
        SeriesSlots {
            relations,
            front,
            block,
            late,
            order,
            fingerprint,
        }
    }

    /// [`Self::adjoint`], with the multipliers added to their slots.
    fn series_adjoint(
        &self,
        weights: &mut [Deferred],
        slots: &SeriesSlots,
        lam: &mut Option<&mut [Fe]>,
        counts: &mut (u64, u64),
    ) -> Result<(), SolverError> {
        let arith = &self.arith;
        let mut columns = Vec::new();
        let mut combination: Vec<Deferred> = Vec::new();
        for (index, level) in self.levels.iter().enumerate().rev() {
            self.series_adjoint_front(&level.front, slots.front[index], weights, lam, counts)?;
            for (number, block) in level.blocks.iter().enumerate().rev() {
                combination.clear();
                combination.resize(block.rows.len(), Deferred::default());
                let mut nonzero = false;
                for (position, &column) in block.solved.iter().enumerate() {
                    let weight = arith.settle(weights[column as usize]);
                    if arith.is_zero(weight) {
                        continue;
                    }
                    nonzero = true;
                    let first = position * block.rows.len();
                    for (entry, &own) in combination.iter_mut().zip(&block.weights[first..]) {
                        arith.defer(entry, weight, own);
                    }
                    counts.0 += block.rows.len() as u64;
                }
                if !nonzero {
                    continue;
                }
                self.shift_columns(block.seed, false, &mut columns);
                let base = slots.block[index][number];
                for (slot, &weight) in combination.iter().enumerate() {
                    let weight = arith.settle(weight);
                    if arith.is_zero(weight) {
                        continue;
                    }
                    counts.1 +=
                        self.series_subtract(block.rows[slot], block.seed, weight, &columns, weights);
                    if let Some(lam) = lam.as_deref_mut() {
                        lam[base + slot] = arith.add(lam[base + slot], weight);
                    }
                }
                for &column in &block.solved {
                    if !arith.is_zero(arith.settle(weights[column as usize])) {
                        return Err(SolverError::Certification(
                            "a block leaves a weight on a column it solves (series)".into(),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// [`Self::adjoint_front`], with the multipliers added to their slots.
    fn series_adjoint_front(
        &self,
        front: &super::Front,
        base: usize,
        weights: &mut [Deferred],
        lam: &mut Option<&mut [Fe]>,
        counts: &mut (u64, u64),
    ) -> Result<(), SolverError> {
        let arith = &self.arith;
        if front.created == 0 {
            return Ok(());
        }
        let any = front
            .columns
            .iter()
            .any(|&column| !arith.is_zero(arith.settle(weights[column as usize])));
        if !any {
            return Ok(());
        }
        let mut row_weight = vec![arith.zero(); front.created];
        let mut lambda = arith.zero();
        let mut columns = Vec::new();
        let mut last: Option<Seed> = None;
        counts.0 += front.events.len() as u64;
        for event in front.events.iter().rev() {
            match *event {
                super::Event::Solve { row, column } => {
                    let weight = arith.settle(weights[column as usize]);
                    row_weight[row as usize] = arith.add(row_weight[row as usize], weight);
                }
                super::Event::Eliminate { row, other, weight } => {
                    let value = row_weight[row as usize];
                    if !arith.is_zero(value) {
                        row_weight[other as usize] =
                            arith.sub_mul(row_weight[other as usize], weight, value);
                    }
                }
                super::Event::Create { row, raw, weight } => {
                    let value = row_weight[row as usize];
                    row_weight[row as usize] = arith.zero();
                    lambda = if arith.is_zero(value) {
                        arith.zero()
                    } else {
                        arith.mul(value, weight)
                    };
                    if !arith.is_zero(lambda) {
                        let (field, seed) = front.rows[raw as usize];
                        if last != Some(seed) {
                            self.shift_columns(seed, false, &mut columns);
                            last = Some(seed);
                        }
                        counts.1 += self.series_subtract(field, seed, lambda, &columns, weights);
                        if let Some(lam) = lam.as_deref_mut() {
                            let slot = base + raw as usize;
                            lam[slot] = arith.add(lam[slot], lambda);
                        }
                    }
                }
                super::Event::Subtract { other, weight } => {
                    if !arith.is_zero(lambda) {
                        row_weight[other as usize] =
                            arith.sub_mul(row_weight[other as usize], weight, lambda);
                    }
                }
            }
        }
        for &column in &front.columns {
            if self.parameter_of[column as usize] < 0
                && !arith.is_zero(arith.settle(weights[column as usize]))
            {
                return Err(SolverError::Certification(
                    "a front leaves a weight on a column it solves (series)".into(),
                ));
            }
        }
        Ok(())
    }

    /// [`Self::subtract_relation`] that also counts the terms.
    fn series_subtract(
        &self,
        field: u32,
        seed: Seed,
        weight: Fe,
        columns: &[i32],
        weights: &mut [Deferred],
    ) -> u64 {
        let row = &self.rows.fields[field as usize];
        let mut terms = row.constant.len() as u64;
        for (list, &power) in row.fixed.powers.iter().zip(self.bx.state(seed.state)) {
            if power != 0 {
                terms += list.len() as u64;
            }
        }
        for (list, &exponent) in row.fixed.numerators.iter().zip(self.monomial(seed)) {
            if exponent != 0 {
                terms += list.len() as u64;
            }
        }
        self.subtract_relation(field, seed, weight, columns, weights);
        terms
    }

    /// `weights -= A1^T lambda`: the dimension parts of the in-sector terms of the
    /// relations, times the multipliers of the order before.
    fn series_correct(
        &self,
        rows1: &Rows,
        slots: &SeriesSlots,
        previous: &[Fe],
        weights: &mut [Deferred],
    ) -> u64 {
        let arith = &self.arith;
        let mut columns = Vec::new();
        let mut last: Option<Seed> = None;
        let mut terms = 0u64;
        for &slot in &slots.order {
            let value = previous[slot as usize];
            if arith.is_zero(value) {
                continue;
            }
            let (field, seed) = slots.relations[slot as usize];
            let row = &rows1.fields[field as usize];
            if row.constant.is_empty() {
                continue;
            }
            if last != Some(seed) {
                self.shift_columns(seed, false, &mut columns);
                last = Some(seed);
            }
            let factor = arith.neg(value);
            for &(shift, coefficient) in &row.constant {
                let column = columns[shift as usize];
                if column >= 0 {
                    arith.defer(&mut weights[column as usize], factor, coefficient);
                }
            }
            terms += row.constant.len() as u64;
        }
        terms
    }

    /// One application at `d0` to a corrected demand: the late relations, the
    /// adjoint, and the checks of [`Self::reduce_flat`]'s reduction (no weight
    /// left on a solved column or a late pivot; the demand and its masters agree
    /// on the random solution of the box). `start` is the corrected demand.
    fn series_apply(
        &self,
        start: &[Fe],
        mut weights: Vec<Deferred>,
        slots: &SeriesSlots,
        lam: &mut [Fe],
        counts: &mut (u64, u64),
    ) -> Result<Vec<Fe>, SolverError> {
        let arith = &self.arith;
        if !self.late.is_empty() {
            let mut first = weights.clone();
            self.series_adjoint(&mut first, slots, &mut None, counts)?;
            let left: Vec<Fe> = self
                .parameters
                .iter()
                .map(|&column| arith.settle(first[column as usize]))
                .collect();
            let mut columns = Vec::new();
            let combination = self.basis.combination(arith, left);
            for (number, (late, sum)) in self.late.iter().zip(combination).enumerate() {
                if arith.is_zero(sum) {
                    continue;
                }
                self.shift_columns(late.seed, false, &mut columns);
                counts.1 += self.series_subtract(late.field, late.seed, sum, &columns, &mut weights);
                let slot = slots.late + number;
                lam[slot] = arith.add(lam[slot], sum);
            }
        }
        self.series_adjoint(&mut weights, slots, &mut Some(lam), counts)?;
        let weights: Vec<Fe> = weights
            .into_iter()
            .map(|weight| arith.settle(weight))
            .collect();
        for late in &self.late {
            if !arith.is_zero(weights[self.parameters[late.pivot] as usize]) {
                return Err(SolverError::Certification(
                    "a late parameter is left in the reduction (series)".into(),
                ));
            }
        }
        for (column, weight) in weights.iter().enumerate() {
            if self.solved[column] && !arith.is_zero(*weight) {
                return Err(SolverError::Certification(
                    "a solved column is left in the reduction (series)".into(),
                ));
            }
        }
        let mut difference = arith.zero();
        for (column, value) in self.solution.iter().enumerate() {
            let a = arith.mul(start[column], *value);
            let b = arith.mul(weights[column], *value);
            difference = arith.add(difference, arith.sub(a, b));
        }
        if !arith.is_zero(difference) {
            return Err(SolverError::Certification(
                "the demand and its masters differ on a solution of the box (series)".into(),
            ));
        }
        Ok(weights)
    }

    /// The pushes of a block of `B = lam.len()` orders in one pass over the used
    /// relations: `-(P0^T lambda_k + P1^T lambda_{k-1})` for every order `k` of the
    /// block, `previous` the multipliers of the order before the block. Returns the
    /// children per order of the block and the pinching terms visited.
    fn series_push_block(
        &self,
        lam: &[Vec<Fe>],
        previous: &[Fe],
        rows1: &Rows,
        slots: &SeriesSlots,
        plan: &PushPlan,
    ) -> Result<(Vec<Children>, u64), SolverError> {
        let arith = &self.arith;
        let width = lam.len();
        let pinches = self.rows.pinches.len();
        if plan.targets.len() != self.bx.state_count()
            || plan.targets.iter().any(|list| list.len() != pinches)
        {
            return Err(super::internal("the push plan is of another box (series)"));
        }
        let zero = arith.zero();
        let mut terms = 0u64;
        let mut arrays: Vec<Vec<Fe>> = vec![Vec::new(); plan.children.len()];
        let mut suffixes = [0usize; MAX_SLOTS + 1];
        // B = 1: deferred sums per pinch, as the engine's push.
        let mut deferred: Vec<Deferred> = Vec::new();
        // B > 1: `[pinch][B]`, B-wide multiply-adds.
        let mut sums: Vec<Fe> = Vec::new();
        if width == 1 {
            deferred = vec![Deferred::default(); pinches];
        } else {
            sums = vec![zero; pinches * width];
        }
        let mut touched: Vec<bool> = vec![false; pinches];
        let mut lam0 = vec![zero; width];
        let mut lam1 = vec![zero; width];
        let mut scaled = vec![zero; width];
        let order = &slots.order;
        let mut start = 0;
        while start < order.len() {
            let seed = slots.relations[order[start] as usize].1;
            let mut end = start + 1;
            while end < order.len() && slots.relations[order[end] as usize].1 == seed {
                end += 1;
            }
            let monomial = *self.monomial(seed);
            let powers = *self.bx.state(seed.state);
            let mut any = false;
            for &slot in &order[start..end] {
                let slot = slot as usize;
                let field = slots.relations[slot].0;
                let mut live0 = false;
                let mut live1 = false;
                for b in 0..width {
                    let value = lam[b][slot];
                    lam0[b] = arith.neg(value);
                    live0 |= !arith.is_zero(value);
                    let before = if b == 0 { previous[slot] } else { lam[b - 1][slot] };
                    lam1[b] = arith.neg(before);
                    live1 |= !arith.is_zero(before);
                }
                if !live0 && !live1 {
                    continue;
                }
                any = true;
                let row = &self.rows.fields[field as usize];
                let row1 = &rows1.fields[field as usize];
                if width == 1 {
                    let mut part = |list: &[(u32, Fe)], factor: Fe| {
                        terms += list.len() as u64;
                        for &(pinch, value) in list {
                            arith.defer(&mut deferred[pinch as usize], factor, value);
                            touched[pinch as usize] = true;
                        }
                    };
                    if live0 {
                        let weight = lam0[0];
                        part(&row.pinch_constant, weight);
                        for (list, &power) in row.fixed.pinch_powers.iter().zip(&powers) {
                            part(list, arith.mul(weight, self.small[power as usize]));
                        }
                        for (list, &exponent) in row.fixed.pinch_numerators.iter().zip(&monomial) {
                            if exponent != 0 {
                                part(list, arith.mul(weight, self.small[exponent as usize]));
                            }
                        }
                    }
                    if live1 {
                        part(&row1.pinch_constant, lam1[0]);
                    }
                } else {
                    let mut part = |list: &[(u32, Fe)], source: &[Fe]| {
                        terms += list.len() as u64;
                        for &(pinch, value) in list {
                            let at = pinch as usize * width;
                            arith.axpy(&mut sums[at..at + width], source, value);
                            touched[pinch as usize] = true;
                        }
                    };
                    if live0 {
                        part(&row.pinch_constant, &lam0);
                        for (list, &power) in row.fixed.pinch_powers.iter().zip(&powers) {
                            if list.is_empty() {
                                continue;
                            }
                            let factor = self.small[power as usize];
                            for b in 0..width {
                                scaled[b] = arith.mul(lam0[b], factor);
                            }
                            part(list, &scaled);
                        }
                        for (list, &exponent) in row.fixed.pinch_numerators.iter().zip(&monomial) {
                            if exponent == 0 || list.is_empty() {
                                continue;
                            }
                            let factor = self.small[exponent as usize];
                            for b in 0..width {
                                scaled[b] = arith.mul(lam0[b], factor);
                            }
                            part(list, &scaled);
                        }
                    }
                    if live1 {
                        part(&row1.pinch_constant, &lam1);
                    }
                }
            }
            if !any {
                start = end;
                continue;
            }
            let count = self.columns.numerators;
            suffixes[count] = 0;
            for position in (0..count).rev() {
                suffixes[position] = suffixes[position + 1] + monomial[position] as usize;
            }
            for (pinch, target) in plan.targets[seed.state].iter().enumerate() {
                if !touched[pinch] {
                    continue;
                }
                touched[pinch] = false;
                let values: &[Fe] = if width == 1 {
                    let value = arith.settle(std::mem::take(&mut deferred[pinch]));
                    lam0[0] = value;
                    &lam0[..1]
                } else {
                    &sums[pinch * width..pinch * width + width]
                };
                if target.child == NONE || values.iter().all(|&v| arith.is_zero(v)) {
                    if width > 1 {
                        sums[pinch * width..pinch * width + width].fill(zero);
                    }
                    continue;
                }
                let layout = &plan.children[target.child as usize];
                let degree = usize::try_from(seed.degree as i32 + target.degree)
                    .ok()
                    .filter(|&degree| degree <= MAX_POWER)
                    .ok_or_else(|| super::internal("a pushed integral has a bad degree (series)"))?;
                let mut position = layout.piece(degree, target.state as usize).start;
                let first = target.first as usize;
                for step in &plan.steps[first..first + target.steps as usize] {
                    let entry = step.offset + suffixes[step.suffix as usize] as i32;
                    position += plan.table[entry as usize] as usize;
                }
                let array = &mut arrays[target.child as usize];
                if (position + 1) * width > array.len() {
                    array.resize(layout.length(degree) * width, zero);
                }
                let into = &mut array[position * width..position * width + width];
                if width == 1 {
                    into[0] = arith.add(into[0], lam0[0]);
                } else {
                    for b in 0..width {
                        into[b] = arith.add(into[b], sums[pinch * width + b]);
                    }
                    sums[pinch * width..pinch * width + width].fill(zero);
                }
            }
            start = end;
        }
        // Per order: the children with a nonzero entry.
        let mut out: Vec<Children> = (0..width).map(|_| Vec::new()).collect();
        for (layout, array) in plan.children.iter().zip(arrays) {
            if array.is_empty() {
                continue;
            }
            if width == 1 {
                if array.iter().any(|&value| !arith.is_zero(value)) {
                    out[0].push((layout.clone(), array));
                }
                continue;
            }
            let length = array.len() / width;
            for (b, list) in out.iter_mut().enumerate() {
                let own: Vec<Fe> = (0..length).map(|i| array[i * width + b]).collect();
                if own.iter().any(|&value| !arith.is_zero(value)) {
                    list.push((layout.clone(), own));
                }
            }
        }
        Ok((out, terms))
    }

    /// Reduce one demand given by consecutive orders in `t = d - d0`: one
    /// application of the elimination at the point of this sector (its `d` is
    /// `d0`) per order, the pushes in blocks of `width` orders (at least one, at
    /// most the orders given). `before` are the multipliers of the order before
    /// the first one given (in `slots`), from an earlier call on the same
    /// elimination; `None` when the first order given is order zero. Returns
    /// the reduction of every order and the multipliers of the last one.
    #[allow(clippy::too_many_arguments)]
    pub(in super::super) fn reduce_series(
        &self,
        layout: &Layout,
        orders: &[&[Fe]],
        plan: &PushPlan,
        rows1: &Rows,
        slots: &SeriesSlots,
        width: usize,
        before: Option<&[Fe]>,
    ) -> Result<(Vec<FlatReduction>, Vec<Fe>, SeriesStats), SolverError> {
        let arith = &self.arith;
        let zero = arith.zero();
        let count = orders.len();
        let width = width.clamp(1, count.max(1));
        let mut stats = SeriesStats::default();
        let mut previous = match before {
            Some(before) if before.len() != slots.len() => {
                return Err(super::internal(
                    "the multipliers to continue a series are of another elimination",
                ));
            }
            Some(before) => before.to_vec(),
            None => vec![zero; slots.len()],
        };
        let mut out: Vec<FlatReduction> = Vec::with_capacity(count);
        let mut first = 0;
        while first < count {
            let size = width.min(count - first);
            let mut lam: Vec<Vec<Fe>> = Vec::with_capacity(size);
            let mut masters: Vec<Vec<(Vec<i16>, u64)>> = Vec::with_capacity(size);
            let mut used: Vec<usize> = Vec::with_capacity(size);
            let mut adjoint: Vec<f64> = Vec::with_capacity(size);
            for k in first..first + size {
                let mut own = vec![zero; slots.len()];
                let started = Instant::now();
                let start = self.demand_weights(layout, orders[k])?;
                let mut weights: Vec<Deferred> =
                    start.iter().map(|&weight| arith.deferred(weight)).collect();
                let before = if k == first {
                    &previous[..]
                } else {
                    &lam[k - first - 1][..]
                };
                stats.correction_terms += self.series_correct(rows1, slots, before, &mut weights);
                let corrected: Vec<Fe> = weights.iter().map(|&weight| arith.settle(weight)).collect();
                stats.correction_seconds += started.elapsed().as_secs_f64();
                let started = Instant::now();
                let mut counts = (0u64, 0u64);
                let weights = self.series_apply(&corrected, weights, slots, &mut own, &mut counts)?;
                stats.adjoint_events += counts.0;
                stats.adjoint_terms += counts.1;
                let mut list: Vec<(u32, Vec<i16>, u64)> = Vec::new();
                for (column, weight) in weights.iter().enumerate() {
                    if !arith.is_zero(*weight) {
                        list.push((
                            self.columns.hardness[column],
                            super::powers_i16(&self.columns.powers[column], self.bx.slots()),
                            arith.to_u64(*weight),
                        ));
                    }
                }
                list.sort_by_key(|&(hardness, _, _)| std::cmp::Reverse(hardness));
                masters.push(list.into_iter().map(|(_, p, v)| (p, v)).collect());
                let nonzero = own.iter().filter(|value| !arith.is_zero(**value)).count();
                used.push(nonzero);
                stats.used += nonzero as u64;
                lam.push(own);
                let seconds = started.elapsed().as_secs_f64();
                adjoint.push(seconds);
                stats.adjoint_seconds += seconds;
            }
            let started = Instant::now();
            let (children, terms) = self.series_push_block(&lam, &previous, rows1, slots, plan)?;
            let seconds = started.elapsed().as_secs_f64();
            stats.push_seconds += seconds;
            stats.push_terms += terms;
            let (share, rest) = (terms as usize / size, terms as usize % size);
            for (offset, children) in children.into_iter().enumerate() {
                out.push(FlatReduction {
                    masters: std::mem::take(&mut masters[offset]),
                    children,
                    pinched_terms: share + usize::from(offset < rest),
                    relations: used[offset],
                    multipliers: Vec::new(),
                    adjoint_seconds: adjoint[offset],
                    push_seconds: seconds / size as f64,
                });
            }
            previous = lam.pop().unwrap_or(previous);
            first += size;
        }
        Ok((out, previous, stats))
    }
}
