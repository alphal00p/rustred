use super::super::{OwnerDomainMatchDisposition, OwnerDomainMatchPiece};
use super::{
    algebra::{self, Zero},
    geometry,
    model::*,
};
use crate::algebra::IndexedCoefficient;
use crate::foundry::artifact::prove_wide_descent_with_limits;
use crate::foundry::completion::{CompletionGeometryLimits, LatticeBox};
use crate::solver::candidate_reduction::owners::CandidateOwnerPrograms;
use crate::solver::candidate_reduction::power_domain::{self, DomainPowerBounds, DomainPowerError};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};

pub(in crate::solver::candidate_reduction::owners::domains) struct Budget<'a> {
    pub limits: OwnerAppliedLimits,
    pub stats: OwnerAppliedStats,
    pub cancel: &'a AtomicBool,
}
fn charge(
    value: &mut usize,
    addition: usize,
    limit: Option<usize>,
    resource: &'static str,
) -> Result<(), OwnerAppliedFailure> {
    symbolica::utils::resources::checkpoint().map_err(OwnerAppliedFailure::Resources)?;
    let requested = if limit.is_some() {
        value
            .checked_add(addition)
            .ok_or(OwnerAppliedFailure::CountOverflow { resource })?
    } else {
        value.saturating_add(addition)
    };
    if let Some(limit) = limit
        && requested > limit
    {
        return Err(OwnerAppliedFailure::ResourceLimit {
            resource,
            requested,
            limit,
        });
    }
    *value = requested;
    Ok(())
}
impl Budget<'_> {
    pub fn cancelled(&self) -> Result<(), OwnerAppliedFailure> {
        symbolica::utils::resources::checkpoint().map_err(OwnerAppliedFailure::Resources)?;
        if self.cancel.load(Ordering::Acquire) {
            Err(OwnerAppliedFailure::Cancelled)
        } else {
            Ok(())
        }
    }
    pub fn check(
        &self,
        requested: usize,
        limit: usize,
        resource: &'static str,
    ) -> Result<(), OwnerAppliedFailure> {
        symbolica::utils::resources::checkpoint().map_err(OwnerAppliedFailure::Resources)?;
        if self.limits.diagnostics_enabled && requested > limit {
            Err(OwnerAppliedFailure::ResourceLimit {
                resource,
                requested,
                limit,
            })
        } else {
            Ok(())
        }
    }
    pub fn native(&mut self) -> Result<(), OwnerAppliedFailure> {
        self.cancelled()?;
        charge(
            &mut self.stats.native_operations,
            1,
            self.limits
                .diagnostic_limit(self.limits.max_native_operations),
            "native operations",
        )
    }
    pub fn sign_splits(&mut self, n: usize) -> Result<(), OwnerAppliedFailure> {
        charge(
            &mut self.stats.sign_splits,
            n,
            self.limits.diagnostic_limit(self.limits.max_sign_splits),
            "sign splits",
        )
    }
    pub fn boundary(&mut self) -> Result<(), OwnerAppliedFailure> {
        charge(
            &mut self.stats.boundary_cells,
            1,
            self.limits.diagnostic_limit(self.limits.max_boundary_cells),
            "boundary cells",
        )
    }
    pub(super) fn refinement_step(&mut self) -> Result<(), OwnerAppliedFailure> {
        charge(
            &mut self.stats.application_refinement_steps,
            1,
            None,
            "application refinement steps",
        )
    }
    pub(super) fn refinement_cell(&mut self) -> Result<(), OwnerAppliedFailure> {
        charge(
            &mut self.stats.application_refinement_cells,
            1,
            None,
            "application refinement cells",
        )
    }
    /// Keep the support partition at the existing attempted-successor boundary,
    /// before emit can stop on cancellation, event admission or the consumer.
    pub(super) fn successor<const N: usize>(
        &mut self,
        source: &[bool; N],
        target: &[bool; N],
        conditional: bool,
    ) -> Result<(), OwnerAppliedFailure> {
        charge(
            &mut self.stats.successors,
            1,
            self.limits.diagnostic_limit(usize::MAX),
            "successors",
        )?;
        // Each component is bounded by the successfully charged total, so these
        // increments cannot overflow and introduce no new failure or allowance.
        if source == target {
            self.stats.same_support_successors =
                self.stats.same_support_successors.saturating_add(1);
        } else if target.iter().zip(source).all(|(&t, &s)| !t || s) {
            self.stats.strict_subsupport_successors =
                self.stats.strict_subsupport_successors.saturating_add(1);
        } else {
            self.stats.unsupported_support_successors =
                self.stats.unsupported_support_successors.saturating_add(1);
            if conditional {
                self.stats.conditional_unsupported_support_successors = self
                    .stats
                    .conditional_unsupported_support_successors
                    .saturating_add(1);
            }
        }
        if conditional {
            self.stats.conditional_successors = self.stats.conditional_successors.saturating_add(1);
        }
        Ok(())
    }
    /// Commit total/stage counters together, before later event/cancel checks.
    /// Returns whether this is the first refusal of this phase in the query.
    pub(super) fn optional_refusal(&mut self, original: bool) -> Result<bool, OwnerAppliedFailure> {
        self.cancelled()?;
        let next = |value: usize, resource| {
            if !self.limits.diagnostics_enabled {
                return Ok(value.saturating_add(1));
            }
            value
                .checked_add(1)
                .ok_or(OwnerAppliedFailure::CountOverflow { resource })
        };
        let total = next(
            self.stats.optional_coefficient_refusals,
            "optional coefficient refusals",
        )?;
        let (original_count, coalesced_count) = if original {
            (
                next(
                    self.stats.optional_original_refusals,
                    "optional original coefficient refusals",
                )?,
                self.stats.optional_coalesced_refusals,
            )
        } else {
            (
                self.stats.optional_original_refusals,
                next(
                    self.stats.optional_coalesced_refusals,
                    "optional coalesced coefficient refusals",
                )?,
            )
        };
        self.stats.optional_coefficient_refusals = total;
        self.stats.optional_original_refusals = original_count;
        self.stats.optional_coalesced_refusals = coalesced_count;
        Ok(if original {
            original_count == 1
        } else {
            coalesced_count == 1
        })
    }
    fn emit<const N: usize>(
        &mut self,
        visit: &mut impl FnMut(OwnerAppliedEvent<'_, N>) -> ControlFlow<()>,
        event: OwnerAppliedEvent<'_, N>,
    ) -> Result<(), OwnerAppliedFailure> {
        self.cancelled()?;
        charge(
            &mut self.stats.events,
            1,
            self.limits.diagnostic_limit(self.limits.max_events),
            "events",
        )?;
        if visit(event).is_break() {
            Err(OwnerAppliedFailure::StoppedByConsumer)
        } else {
            Ok(())
        }
    }
    fn problem<const N: usize>(
        &mut self,
        visit: &mut impl FnMut(OwnerAppliedEvent<'_, N>) -> ControlFlow<()>,
        problem: OwnerAppliedProblem<'_, N>,
    ) -> Result<(), OwnerAppliedFailure> {
        charge(&mut self.stats.problems, 1, None, "problems")?;
        self.emit(visit, OwnerAppliedEvent::Problem(problem))
    }
}

impl<const N: usize> CandidateOwnerPrograms<N> {
    /// Match and inspect local symbolic RHSs on this immutable owner snapshot.
    /// Successful inspection can contain problems or conditional successors;
    /// neither is a reached missing-rule verdict or recursive closure.
    pub fn visit_owner_applied_successors(
        &self,
        owner: [bool; N],
        lower: &[u64],
        upper: &[Option<u64>],
        rank: Option<u32>,
        limits: OwnerAppliedLimits,
        cancellation: &AtomicBool,
        visit: impl FnMut(OwnerAppliedEvent<'_, N>) -> ControlFlow<()>,
    ) -> Result<OwnerAppliedStats, OwnerAppliedError> {
        self.visit_power_bounded_owner_applied_successors(
            owner,
            lower,
            upper,
            rank,
            DomainPowerBounds::default(),
            limits,
            cancellation,
            visit,
        )
    }

    /// Inspect exact shifted domains, retaining and translating their current
    /// A/D predicates. Entry bounds are never reapplied to descendants.
    pub fn visit_power_bounded_owner_applied_successors(
        &self,
        owner: [bool; N],
        lower: &[u64],
        upper: &[Option<u64>],
        rank: Option<u32>,
        powers: DomainPowerBounds,
        limits: OwnerAppliedLimits,
        cancellation: &AtomicBool,
        mut visit: impl FnMut(OwnerAppliedEvent<'_, N>) -> ControlFlow<()>,
    ) -> Result<OwnerAppliedStats, OwnerAppliedError> {
        let mut budget = Budget {
            limits,
            stats: Default::default(),
            cancel: cancellation,
        };
        let mut failure = None;
        let matched = self.visit_power_bounded_owner_domain_matches(
            owner,
            lower,
            upper,
            rank,
            powers,
            limits.matching,
            cancellation,
            |piece| match self.apply_piece(&piece, None, &mut budget, &mut visit) {
                Ok(()) => ControlFlow::Continue(()),
                Err(error) => {
                    failure = Some(error);
                    ControlFlow::Break(())
                }
            },
        );
        match matched {
            Ok(stats) => budget.stats.matching = stats,
            Err(error) => {
                budget.stats.matching = error.stats;
                if failure.is_none() {
                    failure = Some(OwnerAppliedFailure::Matching(error.failure));
                }
            }
        }
        if failure.is_none() {
            failure = budget.cancelled().err();
        }
        match failure {
            Some(failure) => Err(OwnerAppliedError {
                failure,
                stats: budget.stats,
                max_numerator_rank: rank,
                power_bounds: powers,
            }),
            None => Ok(budget.stats),
        }
    }

    pub(in crate::solver::candidate_reduction::owners::domains) fn apply_piece(
        &self,
        piece: &OwnerDomainMatchPiece<N>,
        affine: Option<&crate::solver::AffineCase<N>>,
        budget: &mut Budget<'_>,
        visit: &mut impl FnMut(OwnerAppliedEvent<'_, N>) -> ControlFlow<()>,
    ) -> Result<(), OwnerAppliedFailure> {
        budget.emit(visit, OwnerAppliedEvent::Classified(piece))?;
        let OwnerDomainMatchDisposition::SelectedRule { batch, rule } = piece.disposition() else {
            return Ok(());
        };
        let prepared = &self.owners[piece.owner()].batches[batch];
        let rule = prepared.rules.iter().find(|r| r.ordinal == rule).ok_or(
            OwnerAppliedFailure::InternalInvariant("matched rule absent from same programs"),
        )?;
        charge(
            &mut budget.stats.selected_pieces,
            1,
            None,
            "selected pieces",
        )?;
        budget.check(
            rule.rhs.len(),
            budget.limits.max_scratch_terms,
            "staged term indices",
        )?;
        budget.check(12, budget.limits.max_scratch_boxes, "scratch boxes")?;
        let coordinates = if budget.limits.diagnostics_enabled {
            N.checked_mul(24)
                .ok_or(OwnerAppliedFailure::CountOverflow {
                    resource: "scratch coordinate cells",
                })?
        } else {
            N.saturating_mul(24)
        };
        budget.check(
            coordinates,
            budget.limits.max_scratch_coordinate_cells,
            "scratch coordinate cells",
        )?;
        let mut indices = Vec::new();
        indices.try_reserve_exact(rule.rhs.len()).map_err(|_| {
            OwnerAppliedFailure::AllocationFailure {
                resource: "staged term indices",
            }
        })?;
        indices.extend(0..rule.rhs.len());
        indices
            .sort_unstable_by(|&a, &b| rule.rhs[a].shift.cmp(&rule.rhs[b].shift).then(a.cmp(&b)));
        let source = geometry::copy_box(piece.lower(), piece.upper())?;
        let before_successors = budget.stats.successors;
        let before_problems = budget.stats.problems;
        let mut start = 0;
        while start < indices.len() {
            budget.cancelled()?;
            let stored = &rule.rhs[indices[start]].shift;
            let shift = &rule.rhs[indices[start]].shift();
            let mut end = start + 1;
            while end < indices.len() && rule.rhs[indices[end]].shift == *stored {
                end += 1;
            }
            charge(
                &mut budget.stats.shift_groups,
                1,
                budget
                    .limits
                    .diagnostic_limit(budget.limits.max_shift_groups),
                "shift groups",
            )?;
            let signs = geometry::sign_cells(&source, piece.owner(), shift, budget)?;
            let sign_cell_count = signs.len();
            for sign in signs {
                let Some((sign, sign_rank)) = geometry::normalize(
                    sign,
                    piece.owner(),
                    piece.max_numerator_rank(),
                    piece.power_bounds(),
                    budget,
                )?
                else {
                    continue;
                };
                let mut boundary = geometry::Boundaries::new(&sign, piece.owner(), shift, budget)?;
                let has_crossings = boundary.has_crossings();
                while let Some(cell) = boundary.next(budget)? {
                    // An empty crossing list leaves the already-normalized
                    // sign cell unchanged. Retained A/D predicates and its
                    // inferred rank describe the same set; no second exact
                    // coordinate projection is needed. Keep next's allocation,
                    // cancellation check and boundary charge in both paths.
                    let normalized = if has_crossings {
                        geometry::normalize(
                            cell,
                            piece.owner(),
                            sign_rank,
                            piece.power_bounds(),
                            budget,
                        )?
                    } else {
                        Some((cell, sign_rank))
                    };
                    if let Some((cell, cell_rank)) = normalized {
                        // Restrict only exact application cells, never remake
                        // rule applicability. Keep the original piece and all
                        // equal-shift terms together under the one query budget.
                        // Affine adapters retain their existing path unchanged.
                        let refinement = if affine.is_none() {
                            super::refinement::Cells::new(
                                &cell,
                                piece.owner(),
                                sign_cell_count,
                                budget,
                            )?
                        } else {
                            None
                        };
                        if let Some(mut refinement) = refinement {
                            while let Some(child) = refinement.next(budget)? {
                                let Some((child, child_rank)) = geometry::normalize(
                                    child,
                                    piece.owner(),
                                    cell_rank,
                                    piece.power_bounds(),
                                    budget,
                                )?
                                else {
                                    continue;
                                };
                                self.apply_group(
                                    piece,
                                    &child,
                                    child_rank,
                                    rule,
                                    &indices[start..end],
                                    shift,
                                    affine,
                                    budget,
                                    visit,
                                )?;
                            }
                            continue;
                        }
                        self.apply_group(
                            piece,
                            &cell,
                            cell_rank,
                            rule,
                            &indices[start..end],
                            shift,
                            affine,
                            budget,
                            visit,
                        )?;
                    }
                }
            }
            start = end;
        }
        budget.emit(
            visit,
            OwnerAppliedEvent::RuleFinished {
                source: piece,
                successors: budget.stats.successors - before_successors,
                problems: budget.stats.problems - before_problems,
            },
        )
    }

    fn classify_coefficient(
        &self,
        piece: &OwnerDomainMatchPiece<N>,
        cell: &LatticeBox,
        rank: Option<u32>,
        shift: &[i64; N],
        original_term_ordinal: Option<usize>,
        coefficient: &IndexedCoefficient,
        budget: &mut Budget<'_>,
        visit: &mut impl FnMut(OwnerAppliedEvent<'_, N>) -> ControlFlow<()>,
    ) -> Result<Zero, OwnerAppliedFailure> {
        let classification = algebra::coefficient(
            &self.context.shared.context,
            coefficient,
            cell,
            piece.owner(),
            rank,
            self.context.limits.indexed_algebra,
            budget,
        )?;
        if let Some(failure) = classification.optional_refusal {
            if budget.optional_refusal(original_term_ordinal.is_some())? {
                budget.emit(
                    visit,
                    OwnerAppliedEvent::OptionalCoefficientRefusal {
                        source: piece,
                        source_lower: cell.lower(),
                        source_upper: cell.upper(),
                        shift,
                        original_term_ordinal,
                        failure: &failure,
                    },
                )?;
            }
        }
        budget.cancelled()?;
        Ok(classification.zero)
    }

    fn apply_group(
        &self,
        piece: &OwnerDomainMatchPiece<N>,
        cell: &LatticeBox,
        rank: Option<u32>,
        rule: &crate::solver::candidate_reduction::model::PreparedRule<N>,
        indices: &[usize],
        shift: &[i64; N],
        affine: Option<&crate::solver::AffineCase<N>>,
        budget: &mut Budget<'_>,
        visit: &mut impl FnMut(OwnerAppliedEvent<'_, N>) -> ControlFlow<()>,
    ) -> Result<(), OwnerAppliedFailure> {
        let problem = |kind, ordinal, coefficient, nonzero| OwnerAppliedProblem {
            source: piece,
            source_lower: cell.lower(),
            source_upper: cell.upper(),
            shift,
            original_term_ordinal: ordinal,
            coefficient,
            coefficient_nonzero: nonzero,
            kind,
        };
        let fixed = match geometry::fixed(cell, piece.owner(), rank) {
            Ok(fixed) => fixed,
            Err(axis) => {
                return budget.problem(
                    visit,
                    problem(
                        OwnerAppliedProblemKind::UnresolvedFixedCoordinate { axis },
                        None,
                        None,
                        OwnerAppliedNonzero::Conditional,
                    ),
                );
            }
        };
        let target: [bool; N] = std::array::from_fn(|axis| {
            let x = i128::from(cell.lower()[axis]);
            (if piece.owner()[axis] { x + 1 } else { -x }) + i128::from(shift[axis]) > 0
        });
        let context = &self.context.shared.context;
        let algebra_limits = self.context.limits.indexed_algebra;
        let mut sum: Option<IndexedCoefficient> = None;
        // This classification belongs to the unchanged restricted coefficient,
        // on this exact source cell. Zero neighbours do not change it, but any
        // actual addition permanently invalidates it, even if the sum later
        // happens to equal the first coefficient again.
        let mut singleton_classification = None;
        let mut valid = false;
        let mut zero_sector = false;
        for &ordinal in indices {
            budget.cancelled()?;
            charge(
                &mut budget.stats.term_visits,
                1,
                budget
                    .limits
                    .diagnostic_limit(budget.limits.max_term_visits),
                "RHS term visits",
            )?;
            budget.native()?;
            let coefficient = super::restriction::coefficient(
                context,
                &rule.rhs[ordinal].coefficient(),
                &fixed,
                affine,
                algebra_limits,
                budget,
            )?;
            let nonzero = self.classify_coefficient(
                piece,
                cell,
                rank,
                shift,
                Some(ordinal),
                &coefficient,
                budget,
                visit,
            )?;
            if nonzero == Zero::Yes {
                budget.stats.zero_terms = budget.stats.zero_terms.saturating_add(1);
                continue;
            }
            if !valid {
                if target
                    .iter()
                    .zip(self.owners[piece.owner()].root)
                    .any(|(&active, root)| active && !root)
                {
                    return budget.problem(
                        visit,
                        problem(
                            OwnerAppliedProblemKind::InvalidChildRoot,
                            Some(ordinal),
                            Some(&coefficient),
                            nonzero.nonzero(),
                        ),
                    );
                }
                for (condition_ordinal, condition) in
                    self.context.shared.source_conditions.iter().enumerate()
                {
                    budget.native()?;
                    let shifted = context
                        .translate_polynomial_sealed(condition, shift, algebra_limits)
                        .map_err(OwnerAppliedFailure::Algebra)?;
                    budget.native()?;
                    let restricted = super::restriction::polynomial(
                        context,
                        &shifted,
                        &fixed,
                        affine,
                        algebra_limits,
                        budget,
                    )?;
                    let kind = match algebra::polynomial(
                        context,
                        &restricted,
                        cell,
                        piece.owner(),
                        rank,
                        algebra_limits,
                        budget,
                    )? {
                        Zero::No => continue,
                        Zero::Yes => OwnerAppliedProblemKind::InvalidChildSourceCondition {
                            ordinal: condition_ordinal,
                        },
                        Zero::Unknown => OwnerAppliedProblemKind::UnresolvedChildSourceCondition {
                            ordinal: condition_ordinal,
                        },
                    };
                    return budget.problem(
                        visit,
                        problem(kind, Some(ordinal), Some(&coefficient), nonzero.nonzero()),
                    );
                }
                zero_sector = self.context.shared.zero_sectors.contains(&target);
                if !zero_sector {
                    if let Err(error) = prove_wide_descent_with_limits(
                        [(shift.as_slice(), &())],
                        std::slice::from_ref(cell),
                        piece.owner(),
                        self.owners[piece.owner()].ordering.clone(),
                        CompletionGeometryLimits {
                            diagnostics_enabled: budget.limits.diagnostics_enabled,
                            max_arity: N,
                            max_requested_boxes: 1,
                            max_requested_box_coordinate_cells: N.saturating_mul(2),
                            max_uncovered_boxes: 1,
                            max_uncovered_box_coordinate_cells: if budget.limits.diagnostics_enabled
                            {
                                budget.limits.max_scratch_coordinate_cells
                            } else {
                                N.saturating_mul(2)
                            },
                            max_split_operations: 0,
                            ..Default::default()
                        },
                        |_, _| Ok(false),
                    ) {
                        if let Some(resource) = crate::reduction::resource_limit_error(&error) {
                            return Err(OwnerAppliedFailure::Resources(resource.clone()));
                        }
                        return budget.problem(
                            visit,
                            problem(
                                OwnerAppliedProblemKind::DescentNotEstablished {
                                    detail: error.to_string(),
                                },
                                Some(ordinal),
                                Some(&coefficient),
                                nonzero.nonzero(),
                            ),
                        );
                    }
                }
                valid = true;
            }
            if zero_sector {
                continue;
            }
            sum = Some(match sum {
                None => {
                    singleton_classification = Some(nonzero);
                    coefficient
                }
                Some(previous) => {
                    singleton_classification = None;
                    budget.native()?;
                    budget.stats.coalescing_additions =
                        budget.stats.coalescing_additions.saturating_add(1);
                    context
                        .add_with_limits(&previous, &coefficient, algebra_limits.exact_algebra)
                        .map_err(OwnerAppliedFailure::Algebra)?
                }
            });
        }
        if zero_sector {
            budget.stats.zero_sector_groups = budget.stats.zero_sector_groups.saturating_add(1);
            return Ok(());
        }
        let Some(coefficient) = sum else {
            return Ok(());
        };
        let nonzero = match singleton_classification {
            Some(nonzero) => {
                // Preserve the post-classification cancellation boundary, but
                // do not charge or report an optional attempt that did not run.
                budget.cancelled()?;
                nonzero
            }
            None => self.classify_coefficient(
                piece,
                cell,
                rank,
                shift,
                None,
                &coefficient,
                budget,
                visit,
            )?,
        };
        if nonzero == Zero::Yes {
            budget.stats.cancelled_groups = budget.stats.cancelled_groups.saturating_add(1);
            return Ok(());
        }
        let mut image = match geometry::image(cell, piece.owner(), shift, rank) {
            Ok(image) => image,
            Err(detail) => {
                return budget.problem(
                    visit,
                    problem(
                        OwnerAppliedProblemKind::UnresolvedImage { detail },
                        None,
                        Some(&coefficient),
                        nonzero.nonzero(),
                    ),
                );
            }
        };
        let mut target_powers = piece.power_bounds();
        if !target_powers.is_unconstrained() {
            // On these sign-refined cells every crossing coordinate is fixed:
            // ΔR is exact and ΔA=ΔR+sum(s), including activation and pinching.
            let delta_d = shift
                .iter()
                .try_fold(0i128, |sum, &s| sum.checked_add(i128::from(s)))
                .ok_or(OwnerAppliedFailure::PowerDomain(
                    DomainPowerError::ArithmeticOverflow("shifted D"),
                ))?;
            let delta_a =
                image
                    .delta_rank
                    .checked_add(delta_d)
                    .ok_or(OwnerAppliedFailure::PowerDomain(
                        DomainPowerError::ArithmeticOverflow("shifted A"),
                    ))?;
            let Some(translated) = target_powers
                .shifted(delta_a, delta_d)
                .map_err(OwnerAppliedFailure::PowerDomain)?
            else {
                return Err(OwnerAppliedFailure::InternalInvariant(
                    "nonempty source has empty translated power bounds",
                ));
            };
            target_powers = translated;
            let projected = power_domain::project(
                &image.sector,
                &image.lower,
                &image.upper,
                image.rank,
                target_powers,
            )
            .map_err(OwnerAppliedFailure::PowerDomain)?
            .ok_or(OwnerAppliedFailure::InternalInvariant(
                "nonempty source has empty shifted image",
            ))?;
            image.copy_projected_endpoints(&projected.lower, &projected.upper);
            image.rank = projected.effective_rank;
        }
        budget.successor(piece.owner(), &image.sector, nonzero == Zero::Unknown)?;
        budget.emit(
            visit,
            OwnerAppliedEvent::Successor(OwnerAppliedSuccessor {
                source: piece,
                source_lower: cell.lower(),
                source_upper: cell.upper(),
                target_sector: &image.sector,
                target_lower: &image.lower,
                target_upper: &image.upper,
                target_rank_limit: image.rank,
                target_power_bounds: target_powers,
                shift,
                coefficient: &coefficient,
                coefficient_nonzero: nonzero.nonzero(),
                has_installed_target_owner: self.owners.contains_key(&image.sector),
            }),
        )
    }
}
