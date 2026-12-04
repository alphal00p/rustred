use std::cmp::Ordering;

use super::descriptor::arity;
use super::{CompiledOrder, CoordinateGroups, Direction, Error};

/// Honest first decisive component, suitable for higher-level descent evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Component {
    PreSupportDegreeRow(usize),
    SupportCount,
    SupportWeight,
    SupportAxis(usize),
    DegreeRow(usize),
    Coordinate(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Comparison {
    pub ordering: Ordering,
    pub component: Option<Component>,
}

impl Comparison {
    fn at(ordering: Ordering, component: Component) -> Self {
        Self {
            ordering,
            component: (ordering != Ordering::Equal).then_some(component),
        }
    }
    const EQUAL: Self = Self {
        ordering: Ordering::Equal,
        component: None,
    };
}

enum Coordinates<'a> {
    Concrete,
    Mixed {
        symbolic: &'a [bool],
        sector: &'a [bool],
    },
    Shifts {
        support: &'a [bool],
    },
}

impl Coordinates<'_> {
    fn active(&self, axis: usize, value: i64) -> bool {
        match self {
            Self::Concrete => value > 0,
            Self::Mixed { symbolic, sector } => {
                if symbolic[axis] {
                    sector[axis]
                } else {
                    value > 0
                }
            }
            Self::Shifts { support } => support[axis],
        }
    }
    /// Chart of a two-sided offset: `n >= 1` (true) or `n <= 0`, or `None`
    /// for a concrete power. Symbolic charts come from the sector bit, shift
    /// charts from the caller's support bit (its raw chart).
    fn two_sided_chart(&self, axis: usize) -> Option<bool> {
        match self {
            Self::Concrete => None,
            Self::Mixed { symbolic, sector } => symbolic[axis].then_some(sector[axis]),
            Self::Shifts { support } => Some(support[axis]),
        }
    }
    fn excess(&self, axis: usize, value: i64, two_sided: bool) -> i128 {
        if two_sided {
            // Range-checked by `check_two_sided` before any comparison.
            return match self.two_sided_chart(axis) {
                None => i128::from(
                    super::descriptor::two_sided_excess(value)
                        .expect("two-sided power was range checked"),
                ),
                // Offsets from a common symbolic base: e is 2n-2 on n >= 1
                // and 1-2n on n <= 0; the common part cancels.
                Some(true) => 2 * i128::from(value),
                Some(false) => -2 * i128::from(value),
            };
        }
        let active = self.active(axis, value);
        let constant = match self {
            Self::Concrete => active,
            Self::Mixed { symbolic, .. } => active && !symbolic[axis],
            Self::Shifts { .. } => false,
        };
        if active {
            i128::from(value) - i128::from(constant)
        } else {
            -i128::from(value)
        }
    }
}

enum View<'a> {
    Powers {
        coordinates: &'a Coordinates<'a>,
        values: &'a [i64],
    },
    Unsigned {
        support: &'a [bool],
        values: &'a [u64],
    },
    Signed {
        support: &'a [bool],
        values: &'a [i128],
    },
}

impl View<'_> {
    fn active(&self, axis: usize, two_sided: bool) -> bool {
        if two_sided {
            // Every power of a two-sided axis lies in the support.
            return true;
        }
        match self {
            Self::Powers {
                coordinates,
                values,
            } => coordinates.active(axis, values[axis]),
            Self::Unsigned { support, .. } | Self::Signed { support, .. } => support[axis],
        }
    }
    fn excess(&self, axis: usize, two_sided: bool) -> i128 {
        match self {
            Self::Powers {
                coordinates,
                values,
            } => coordinates.excess(axis, values[axis], two_sided),
            // Retained concrete keys store e(n) itself on two-sided axes.
            Self::Unsigned { values, .. } => i128::from(values[axis]),
            // Caller offsets follow the raw chart's one-sided sign; the
            // two-sided excess has twice that slope.
            Self::Signed { values, .. } => {
                if two_sided {
                    2 * values[axis]
                } else {
                    values[axis]
                }
            }
        }
    }

    /// Physical absolute power, or its signed offset when the common
    /// fixed-sign symbolic/base contribution has already been cancelled.
    /// A two-sided axis contributes `e(n) + 1` (its offsets: their excess).
    fn absolute(&self, axis: usize, two_sided: bool) -> i128 {
        if two_sided {
            let excess = self.excess(axis, true);
            let concrete = match self {
                Self::Powers { coordinates, .. } => coordinates.two_sided_chart(axis).is_none(),
                Self::Unsigned { .. } => true,
                Self::Signed { .. } => false,
            };
            return excess + i128::from(concrete);
        }
        match self {
            Self::Powers {
                coordinates,
                values,
            } => {
                let value = i128::from(values[axis]);
                if coordinates.active(axis, values[axis]) {
                    value
                } else {
                    -value
                }
            }
            Self::Unsigned { support, values } => {
                i128::from(values[axis]) + i128::from(support[axis])
            }
            Self::Signed { values, .. } => values[axis],
        }
    }
}

impl CompiledOrder {
    /// Whether `axis` is two-sided (see [`crate::OrderDescriptor::two_sided`]).
    pub fn is_two_sided(&self, axis: usize) -> bool {
        self.descriptor()
            .two_sided
            .get(axis)
            .copied()
            .unwrap_or(false)
    }

    /// Two-sided flags, one per coordinate; empty when there are none.
    pub fn two_sided(&self) -> &[bool] {
        &self.descriptor().two_sided
    }

    fn check_two_sided(&self, values: &[i64]) -> Result<(), Error> {
        for (axis, &value) in values.iter().enumerate() {
            if self.is_two_sided(axis)
                && value.unsigned_abs() > super::descriptor::MAX_TWO_SIDED_POWER as u64
            {
                return Err(Error::TwoSidedOutOfRange { axis });
            }
        }
        Ok(())
    }

    /// Compare already retained concrete-key excess without allocating a
    /// second raw-power vector. Arity and representability are still checked.
    /// A two-sided axis must carry an active support bit and `e(n)`.
    pub fn compare_excess(
        &self,
        left_support: &[bool],
        left: &[u64],
        right_support: &[bool],
        right: &[u64],
    ) -> Result<Comparison, Error> {
        for (support, values) in [(left_support, left), (right_support, right)] {
            arity(self.arity(), support.len())?;
            arity(self.arity(), values.len())?;
            for (axis, (&active, &value)) in support.iter().zip(values).enumerate() {
                if self.is_two_sided(axis) && !active {
                    return Err(Error::TwoSidedOutOfRange { axis });
                }
                let maximum = if active {
                    i64::MAX as u64 - 1
                } else {
                    1u64 << 63
                };
                if value > maximum {
                    return Err(Error::ExcessOutOfRange { axis });
                }
            }
        }
        self.compare_views(
            View::Unsigned {
                support: left_support,
                values: left,
            },
            View::Unsigned {
                support: right_support,
                values: right,
            },
            true,
        )
    }

    /// Number of words of [`Self::excess_rank_words`]: two per degree row (both
    /// groups), the support count, the support weight, the support bits (64
    /// per word) and one per coordinate.
    pub fn excess_rank_len(&self) -> usize {
        let descriptor = self.descriptor();
        let rows = descriptor.pre_support_degree_rows.len() + descriptor.degree_rows.len();
        2 * rows + 2 + self.arity().div_ceil(64) + self.arity()
    }

    /// The comparison of [`Self::compare_excess`] computed once per operand: a
    /// word vector whose lexicographic order (unsigned words) is exactly the
    /// order `compare_excess` gives between two operands, `Equal` included.
    /// The words follow `compare_views` component by component: every
    /// pre-support degree row (its i128 sum, sign bit flipped, high word
    /// first), the support count, the support weight, the support bits in
    /// `support_priority` order (most significant bit first, set = active),
    /// every degree row, then the coordinates in the order of the
    /// coordinate passes, a `Descending` one complemented. The coordinate
    /// passes and directions depend only on the support, which is identical
    /// whenever they are reached (the support components tie only on equal
    /// supports: `support_priority` is a permutation). Validation as
    /// `compare_excess`; `out` is cleared first.
    pub fn excess_rank_words(
        &self,
        support: &[bool],
        values: &[u64],
        out: &mut Vec<u64>,
    ) -> Result<(), Error> {
        arity(self.arity(), support.len())?;
        arity(self.arity(), values.len())?;
        for (axis, (&active, &value)) in support.iter().zip(values).enumerate() {
            if self.is_two_sided(axis) && !active {
                return Err(Error::TwoSidedOutOfRange { axis });
            }
            let maximum = if active {
                i64::MAX as u64 - 1
            } else {
                1u64 << 63
            };
            if value > maximum {
                return Err(Error::ExcessOutOfRange { axis });
            }
        }
        let view = View::Unsigned { support, values };
        let size = self.arity();
        let descriptor = self.descriptor();
        let two_sided = |axis| self.is_two_sided(axis);
        out.clear();
        out.reserve(self.excess_rank_len());
        let push_sum = |out: &mut Vec<u64>, sum: i128| {
            let bits = sum as u128 ^ (1u128 << 127);
            out.push((bits >> 64) as u64);
            out.push(bits as u64);
        };
        for row in &descriptor.pre_support_degree_rows {
            let mut sum = 0i128;
            for axis in 0..size {
                let ts = two_sided(axis);
                let weight = if view.active(axis, ts) {
                    row.active[axis]
                } else {
                    row.inactive[axis]
                };
                sum += i128::from(weight) * view.absolute(axis, ts);
            }
            push_sum(out, sum);
        }
        let (mut count, mut weight) = (0u64, 0u64);
        for axis in 0..size {
            if view.active(axis, two_sided(axis)) {
                count += 1;
                weight += descriptor.support_weights[axis];
            }
        }
        out.push(count);
        out.push(weight);
        let mut word = 0u64;
        for (at, &axis) in descriptor.support_priority.iter().enumerate() {
            if view.active(axis, two_sided(axis)) {
                word |= 1u64 << (63 - at % 64);
            }
            if at % 64 == 63 {
                out.push(word);
                word = 0;
            }
        }
        if size % 64 != 0 {
            out.push(word);
        }
        for row in &descriptor.degree_rows {
            let mut sum = 0i128;
            for axis in 0..size {
                let ts = two_sided(axis);
                let weight = if view.active(axis, ts) {
                    row.active[axis]
                } else {
                    row.inactive[axis]
                };
                sum += i128::from(weight) * view.excess(axis, ts);
            }
            push_sum(out, sum);
        }
        let passes = if descriptor.coordinate_groups == CoordinateGroups::Interleaved {
            1
        } else {
            2
        };
        for pass in 0..passes {
            for &axis in &descriptor.coordinate_priority {
                let ts = two_sided(axis);
                let active = view.active(axis, ts);
                if descriptor.coordinate_groups != CoordinateGroups::Interleaved {
                    let active_pass = (descriptor.coordinate_groups
                        == CoordinateGroups::ActiveFirst)
                        == (pass == 0);
                    if active != active_pass {
                        continue;
                    }
                }
                // Unsigned excess: a validated u64, compared as its value.
                let value = values[axis];
                let direction = if active {
                    descriptor.active_direction
                } else {
                    descriptor.inactive_direction
                };
                out.push(if direction == Direction::Descending {
                    !value
                } else {
                    value
                });
            }
        }
        debug_assert_eq!(out.len(), self.excess_rank_len());
        Ok(())
    }

    /// Compare retained signed excess offsets on one fixed support. These
    /// offsets must come from physical i64 shifts; applicability is separate.
    /// On a two-sided axis the support bit names the raw chart (`n >= 1` or
    /// `n <= 0`) and the offset keeps its one-sided sign; both translations
    /// must stay in that chart (the caller's domain obligation, as for
    /// support), and the offset must not exceed `MAX_TWO_SIDED_POWER`.
    pub fn compare_shift_excess(
        &self,
        support: &[bool],
        left: &[i128],
        right: &[i128],
    ) -> Result<Comparison, Error> {
        arity(self.arity(), support.len())?;
        for values in [left, right] {
            arity(self.arity(), values.len())?;
            for (axis, (&active, &value)) in support.iter().zip(values).enumerate() {
                let physical = if active {
                    Some(value)
                } else {
                    value.checked_neg()
                };
                if physical.and_then(|n| i64::try_from(n).ok()).is_none() {
                    return Err(Error::ExcessOutOfRange { axis });
                }
                if self.is_two_sided(axis)
                    && value.unsigned_abs() > super::descriptor::MAX_TWO_SIDED_POWER as u128
                {
                    return Err(Error::TwoSidedOutOfRange { axis });
                }
            }
        }
        self.compare_views(
            View::Signed {
                support,
                values: left,
            },
            View::Signed {
                support,
                values: right,
            },
            false,
        )
    }

    /// Support-only comparison, including weights and the declared bit priority.
    /// This is NOT a complete order prefix when pre-support rows are present:
    /// it cannot establish support-changing descent without physical powers.
    /// No degree or coordinate comparison is performed. The bits are taken
    /// as given, also on two-sided axes, where they name raw charts: a
    /// container order of chart-keyed entries, not the order of integrals
    /// (whose support always contains every two-sided axis).
    pub fn compare_support(&self, left: &[bool], right: &[bool]) -> Result<Comparison, Error> {
        arity(self.arity(), left.len())?;
        arity(self.arity(), right.len())?;
        Ok(self.support_comparison(&|axis| left[axis], &|axis| right[axis]))
    }

    pub fn compare(&self, left: &[i64], right: &[i64]) -> Result<Comparison, Error> {
        self.compare_with(left, right, Coordinates::Concrete)
    }

    /// Compare equal symbolic patterns with one common underlying symbolic
    /// coordinate per slot. Numeric slots contain actual powers; symbolic slots
    /// contain offsets. Common fixed-sign symbolic contributions cancel even
    /// in pre-support rows; numeric slots retain their actual absolute powers.
    /// This does not admit cut/delta conventions or prove domain applicability.
    pub fn compare_mixed(
        &self,
        sector: &[bool],
        symbolic: &[bool],
        left: &[i64],
        right: &[i64],
    ) -> Result<Comparison, Error> {
        arity(self.arity(), sector.len())?;
        arity(self.arity(), symbolic.len())?;
        self.compare_with(left, right, Coordinates::Mixed { symbolic, sector })
    }

    /// Compare physical shifts on a fixed support. Callers must separately
    /// establish that both translations remain inside this support throughout
    /// their application domain; crossing zero is not handled by extrapolation.
    /// On a two-sided axis the support bit names the raw chart, as in
    /// [`Self::compare_shift_excess`].
    pub fn compare_shifts(
        &self,
        support: &[bool],
        left: &[i64],
        right: &[i64],
    ) -> Result<Comparison, Error> {
        arity(self.arity(), support.len())?;
        self.compare_with(left, right, Coordinates::Shifts { support })
    }

    fn compare_with(
        &self,
        left: &[i64],
        right: &[i64],
        coordinates: Coordinates<'_>,
    ) -> Result<Comparison, Error> {
        let size = self.arity();
        arity(size, left.len())?;
        arity(size, right.len())?;
        self.check_two_sided(left)?;
        self.check_two_sided(right)?;
        self.compare_views(
            View::Powers {
                coordinates: &coordinates,
                values: left,
            },
            View::Powers {
                coordinates: &coordinates,
                values: right,
            },
            !matches!(coordinates, Coordinates::Shifts { .. }),
        )
    }

    fn support_comparison(
        &self,
        left: &impl Fn(usize) -> bool,
        right: &impl Fn(usize) -> bool,
    ) -> Comparison {
        let descriptor = self.descriptor();
        let (mut left_count, mut right_count) = (0usize, 0usize);
        let (mut left_weight, mut right_weight) = (0u64, 0u64);
        for axis in 0..self.arity() {
            if left(axis) {
                left_count += 1;
                left_weight += descriptor.support_weights[axis];
            }
            if right(axis) {
                right_count += 1;
                right_weight += descriptor.support_weights[axis];
            }
        }
        let cmp = left_count.cmp(&right_count);
        if cmp != Ordering::Equal {
            return Comparison::at(cmp, Component::SupportCount);
        }
        let cmp = left_weight.cmp(&right_weight);
        if cmp != Ordering::Equal {
            return Comparison::at(cmp, Component::SupportWeight);
        }
        for &axis in &descriptor.support_priority {
            let cmp = left(axis).cmp(&right(axis));
            if cmp != Ordering::Equal {
                return Comparison::at(cmp, Component::SupportAxis(axis));
            }
        }
        Comparison::EQUAL
    }

    fn compare_views(
        &self,
        left: View<'_>,
        right: View<'_>,
        compare_support: bool,
    ) -> Result<Comparison, Error> {
        let size = self.arity();
        let descriptor = self.descriptor();
        let two_sided = |axis| self.is_two_sided(axis);
        for (ordinal, row) in descriptor.pre_support_degree_rows.iter().enumerate() {
            let mut l = 0i128;
            let mut r = 0i128;
            for axis in 0..size {
                let ts = two_sided(axis);
                // Unlike the excess suffix, support has not yet tied. Each
                // operand must use its own physical sign's weight.
                let lw = if left.active(axis, ts) {
                    row.active[axis]
                } else {
                    row.inactive[axis]
                };
                let rw = if right.active(axis, ts) {
                    row.active[axis]
                } else {
                    row.inactive[axis]
                };
                l += i128::from(lw) * left.absolute(axis, ts);
                r += i128::from(rw) * right.absolute(axis, ts);
            }
            let cmp = l.cmp(&r);
            if cmp != Ordering::Equal {
                return Ok(Comparison::at(cmp, Component::PreSupportDegreeRow(ordinal)));
            }
        }
        if compare_support {
            let result = self
                .support_comparison(&|axis| left.active(axis, two_sided(axis)), &|axis| {
                    right.active(axis, two_sided(axis))
                });
            if result.ordering != Ordering::Equal {
                return Ok(result);
            }
        }
        // The preceding full support tie makes these sign choices identical.
        // Validation bounds the sum of absolute products below i128::MAX even
        // for i64::MIN offsets; no per-comparison allocation or fallible math.
        for (ordinal, row) in descriptor.degree_rows.iter().enumerate() {
            let mut l = 0i128;
            let mut r = 0i128;
            for axis in 0..size {
                let ts = two_sided(axis);
                let weight = if left.active(axis, ts) {
                    row.active[axis]
                } else {
                    row.inactive[axis]
                };
                l += i128::from(weight) * left.excess(axis, ts);
                r += i128::from(weight) * right.excess(axis, ts);
            }
            let cmp = l.cmp(&r);
            if cmp != Ordering::Equal {
                return Ok(Comparison::at(cmp, Component::DegreeRow(ordinal)));
            }
        }
        let passes = if descriptor.coordinate_groups == CoordinateGroups::Interleaved {
            1
        } else {
            2
        };
        for pass in 0..passes {
            for &axis in &descriptor.coordinate_priority {
                let ts = two_sided(axis);
                let active = left.active(axis, ts);
                if descriptor.coordinate_groups != CoordinateGroups::Interleaved {
                    let active_pass = (descriptor.coordinate_groups
                        == CoordinateGroups::ActiveFirst)
                        == (pass == 0);
                    if active != active_pass {
                        continue;
                    }
                }
                let mut cmp = left.excess(axis, ts).cmp(&right.excess(axis, ts));
                let direction = if active {
                    descriptor.active_direction
                } else {
                    descriptor.inactive_direction
                };
                if direction == Direction::Descending {
                    cmp = cmp.reverse();
                }
                if cmp != Ordering::Equal {
                    return Ok(Comparison::at(cmp, Component::Coordinate(axis)));
                }
            }
        }
        Ok(Comparison::EQUAL)
    }
}
