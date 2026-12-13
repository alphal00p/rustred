//! Relations of the tangent fields on the integrals of one sector.
//!
//! A relation of the field `V` on a seed integral with powers `a` of the
//! dotted lines and numerator powers `n_k` is the sum over the monomials of
//! the field's action (see [`super::fields::FieldAction`]). Each monomial
//! shifts the seed: a line factor lowers the line's power (and pinches the
//! line when the power reaches zero), a numerator factor raises the degree,
//! and the factor `n_k V(x_k) / x_k` lowers numerator `k` by one.
//!
//! Templates do not depend on the dimension: every coefficient that does is
//! kept as a constant and a dimension part ([`Split`]), so that the same
//! templates serve every value of the dimension and its series.
//! [`Templates::at`] instantiates them.

use std::collections::HashMap;
use std::sync::Arc;

use super::super::SolverError;
use super::boxes::{MAX_DOTTED, MAX_SLOTS, SectorBox};
use super::fields::{Polynomial, TangentFields};
use super::monomials::Monomials;
use super::point::{Arith, Fe};

/// `constant + d * dimension`.
#[derive(Clone, Copy)]
pub(crate) struct Split {
    pub(crate) constant: Fe,
    pub(crate) dimension: Fe,
}

impl Split {
    pub(crate) fn at(&self, arith: &Arith, d: Fe) -> Fe {
        arith.add_mul(self.constant, self.dimension, d)
    }
}

/// A shift of a seed: numerator exponents added (after lowering), powers of
/// the dotted lines subtracted.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Shift {
    /// Per numerator (in the box's order).
    pub(crate) numerators: [i8; MAX_SLOTS],
    /// Per dotted line.
    pub(crate) dots: [u8; MAX_DOTTED],
    /// Change of the numerator degree.
    pub(crate) degree: i32,
    /// Whether the dotted lines keep their powers.
    pub(crate) keeps_dots: bool,
}

/// `(shift, coefficient)` terms of the in-sector part of a relation.
pub(crate) type Terms = Vec<(u32, Fe)>;

/// The d-independent part of the relations of one field.
#[derive(Default)]
struct SplitTerms {
    terms: Vec<(u32, Split)>,
}

/// What a pinching term does to a seed: its coefficient is kept elsewhere, as
/// many fields have terms with the same effect.
#[derive(Clone, Copy)]
pub(crate) struct Pinch {
    /// Powers subtracted from the packed seed (line factors and numerator
    /// factors, minus one for a lowered numerator), modulo `2^128`.
    pub(crate) delta: u128,
    /// Exponents of the dotted lines.
    pub(crate) dots: [u8; MAX_DOTTED],
    /// Undotted lines that are pinched (bits).
    pub(crate) pinched: u64,
    /// Per slot: exponent subtracted from the power of a line, or added to the
    /// exponent of a numerator.
    pub(crate) shift: [i8; MAX_SLOTS],
}

/// `(pinch, coefficient)` terms of the pinching part of a relation.
pub(crate) type PinchTerms = Vec<(u32, Fe)>;

/// Whether the integrals of a sector are zero, so that terms in it are dropped
/// already from the templates.
pub(crate) type IsZero<'a> = &'a dyn Fn(u64) -> Result<bool, SolverError>;

/// The d-independent templates of all fields on one box.
pub(crate) struct Templates {
    /// The prime of the coefficients (that of the fields and of the point).
    prime: u64,
    pub(crate) degree: usize,
    pub(crate) shifts: Arc<Vec<Shift>>,
    pub(crate) pinches: Arc<Vec<Pinch>>,
    fields: Vec<FieldTemplate>,
    pub(crate) cut_dotted: [bool; MAX_DOTTED],
}

struct FieldTemplate {
    /// Terms without a factor of a power: `[split]`.
    constant: SplitTerms,
    /// Pinching terms without a factor of a power.
    pinch_constant: Vec<(u32, Split)>,
    fixed: Arc<FixedRow>,
}

/// The terms of a field that do not depend on the dimension.
pub(crate) struct FixedRow {
    /// Per dotted line: times the power of the line.
    pub(crate) powers: Vec<Terms>,
    /// Per numerator `k`: times `n_k`.
    pub(crate) numerators: Vec<Terms>,
    /// Of these, the terms of the top degree without a pinched line.
    pub(crate) leading_powers: Vec<Terms>,
    pub(crate) leading_numerators: Vec<Terms>,
    pub(crate) pinch_powers: Vec<PinchTerms>,
    pub(crate) pinch_numerators: Vec<PinchTerms>,
}

/// Relations of one field at a value of the dimension.
pub(crate) struct RowField {
    /// Terms without a factor of a power.
    pub(crate) constant: Terms,
    /// Of these, the terms of the top degree without a pinched line.
    pub(crate) leading_constant: Terms,
    /// Number of leading terms.
    pub(crate) lead: usize,
    pub(crate) pinch_constant: PinchTerms,
    pub(crate) fixed: Arc<FixedRow>,
}

/// Templates at a value of the dimension.
pub(crate) struct Rows {
    pub(crate) degree: usize,
    pub(crate) shifts: Arc<Vec<Shift>>,
    pub(crate) pinches: Arc<Vec<Pinch>>,
    pub(crate) fields: Vec<RowField>,
    /// Fields in order of increasing number of leading terms.
    pub(crate) by_lead: Vec<u32>,
    /// Per dotted line: whether it is cut.
    pub(crate) cut_dotted: [bool; MAX_DOTTED],
}

impl Templates {
    /// The relations of `fields` on the box `bx`. `cut` lists the lines whose
    /// pinching terms are dropped; with `zero`, so are the terms in sectors
    /// that vanish.
    ///
    /// The fields must be tangent to the lines of the box
    /// ([`TangentFields::generate`] with its lines): the generator checks it,
    /// and a field that is not is refused here as well.
    ///
    /// The fields must be of the prime of `arith` (the point's): their
    /// coefficients are combined in `arith`, so another prime is refused before
    /// any arithmetic.
    pub(crate) fn new(
        arith: &Arith,
        fields: &TangentFields,
        bx: &SectorBox,
        cut: &[usize],
        zero: Option<IsZero<'_>>,
    ) -> Result<Self, SolverError> {
        let input = |message: &str| SolverError::InvalidInput(message.into());
        if fields.prime() != arith.prime() {
            return Err(input("the fields and the point have different primes"));
        }
        if fields.lines() != bx.lines() || fields.denominators() != bx.slots() {
            return Err(input("the fields and the box are of different sectors"));
        }
        let mut is_cut = [false; MAX_SLOTS];
        for &line in cut {
            if !bx.lines().contains(&line) {
                return Err(input("a cut line is not a line of the sector"));
            }
            is_cut[line] = true;
        }
        let slots = bx.slots();
        let degree = fields.degree();
        let middle = Monomials::new(slots + 1, degree)?;
        let upper = Monomials::new(slots + 1, degree + 1)?;
        let mut number_of = [usize::MAX; MAX_SLOTS];
        for (position, &slot) in bx.numerators().iter().enumerate() {
            number_of[slot] = position;
        }
        let mut dot_of = [usize::MAX; MAX_SLOTS];
        for (position, &line) in bx.dotted().iter().enumerate() {
            dot_of[line] = position;
        }
        let is_line = |slot: usize| bx.lines().contains(&slot);
        let mut shifts: Vec<Shift> = Vec::new();
        let mut shift_index: HashMap<Shift, u32> = HashMap::new();
        let mut pinches: Vec<Pinch> = Vec::new();
        // `None` for a term that vanishes in every dot state.
        let mut pinch_index: HashMap<u128, Option<u32>> = HashMap::new();
        let sector = bx.lines().iter().fold(0u64, |mask, &line| mask | 1 << line);
        // Whether a pinch leads to a sector that does not vanish, from any state.
        let alive = |pinch: &Pinch| -> Result<bool, SolverError> {
            let Some(zero) = zero else { return Ok(true) };
            for state in 0..bx.state_count() {
                let mut mask = sector & !pinch.pinched;
                for (position, (&dots, &power)) in
                    pinch.dots.iter().zip(bx.state(state)).enumerate()
                {
                    if position < bx.dotted().len() && dots >= power {
                        mask &= !(1 << bx.dotted()[position]);
                    }
                }
                if mask != sector && !zero(mask)? {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let mut out = Vec::with_capacity(fields.actions.len());
        for action in &fields.actions {
            let mut numerators: Vec<Terms> = vec![Vec::new(); bx.numerators().len()];
            let mut pinch_numerators: Vec<PinchTerms> = vec![Vec::new(); bx.numerators().len()];
            let mut constant: HashMap<u32, Split> = HashMap::new();
            let mut powers: Vec<HashMap<u32, Fe>> = vec![HashMap::new(); bx.dotted().len()];
            let mut pinch_constant: HashMap<u32, Split> = HashMap::new();
            let mut pinch_powers: Vec<HashMap<u32, Fe>> = vec![HashMap::new(); bx.dotted().len()];
            let mut visit = |polynomial: &Polynomial,
                             monomials: &Monomials,
                             kind: Kind|
             -> Result<(), SolverError> {
                for &(position, value) in polynomial {
                    let mut exponents = monomials.list()[position as usize];
                    let mut value = value;
                    // The coefficient of V(x_line) is x_line C_line: divide.
                    if let Kind::Line(line) = kind {
                        if exponents[line] == 0 {
                            return Err(SolverError::Certification(format!(
                                "a field is not tangent to line {line}"
                            )));
                        }
                        exponents[line] -= 1;
                        value = arith.neg(value);
                    }
                    let mut dots = [0u8; MAX_DOTTED];
                    let mut in_box = true;
                    let mut dots_pinch = false;
                    let mut dead = false;
                    for (index, &line) in bx.dotted().iter().enumerate() {
                        dots[index] = exponents[line];
                        if usize::from(exponents[line]) >= bx.maxima()[index] {
                            in_box = false;
                        }
                        if exponents[line] > 0 {
                            if is_cut[line] {
                                if usize::from(exponents[line]) >= bx.maxima()[index] {
                                    dead = true;
                                }
                            } else {
                                dots_pinch = true;
                            }
                        }
                    }
                    let mut other = false;
                    let mut pinched = 0u64;
                    let mut cut_pinched = false;
                    for &line in bx.lines() {
                        if dot_of[line] == usize::MAX && exponents[line] > 0 {
                            other = true;
                            pinched |= 1 << line;
                            cut_pinched |= is_cut[line];
                        }
                    }
                    // The term's shift of a seed: raised numerators, and the
                    // lowered one for the derivative of a numerator.
                    let lowered = match kind {
                        Kind::Numerator(slot) => Some(number_of[slot]),
                        _ => None,
                    };
                    if !other && in_box {
                        let mut shift = Shift {
                            numerators: [0; MAX_SLOTS],
                            dots,
                            degree: 0,
                            keeps_dots: dots.iter().all(|&e| e == 0),
                        };
                        for (position, &slot) in bx.numerators().iter().enumerate() {
                            shift.numerators[position] = exponents[slot] as i8;
                            shift.degree += i32::from(exponents[slot]);
                        }
                        if let Some(position) = lowered {
                            shift.numerators[position] -= 1;
                            shift.degree -= 1;
                        }
                        let id = *shift_index.entry(shift).or_insert_with(|| {
                            shifts.push(shift);
                            (shifts.len() - 1) as u32
                        });
                        match kind {
                            Kind::Dimension => {
                                let entry = constant.entry(id).or_insert(Split::zero(arith));
                                entry.dimension = arith.add(entry.dimension, value);
                            }
                            Kind::Divergence => {
                                let entry = constant.entry(id).or_insert(Split::zero(arith));
                                entry.constant = arith.add(entry.constant, value);
                            }
                            Kind::Line(line) => match dot_of[line] {
                                usize::MAX => {
                                    let entry = constant.entry(id).or_insert(Split::zero(arith));
                                    entry.constant = arith.add(entry.constant, value);
                                }
                                position => {
                                    let entry = powers[position].entry(id).or_insert(arith.zero());
                                    *entry = arith.add(*entry, value);
                                }
                            },
                            Kind::Numerator(slot) => {
                                numerators[number_of[slot]].push((id, value));
                            }
                        }
                    }
                    if (other || dots_pinch) && !cut_pinched && !dead {
                        // Lowered seeds subtract a factor fewer of the numerator.
                        let mut delta = 0u128;
                        let mut shift = [0i8; MAX_SLOTS];
                        for (slot, &exponent) in exponents.iter().enumerate().take(slots) {
                            delta += u128::from(exponent) << (6 * slot);
                            shift[slot] = exponent as i8;
                        }
                        if let Kind::Numerator(slot) = kind {
                            delta = delta.wrapping_sub(1u128 << (6 * slot));
                            shift[slot] -= 1;
                        }
                        let known = match pinch_index.get(&delta) {
                            Some(known) => *known,
                            None => {
                                let pinch = Pinch {
                                    delta,
                                    dots,
                                    pinched,
                                    shift,
                                };
                                let index = alive(&pinch)?.then(|| {
                                    pinches.push(pinch);
                                    (pinches.len() - 1) as u32
                                });
                                pinch_index.insert(delta, index);
                                index
                            }
                        };
                        let Some(id) = known else { continue };
                        match kind {
                            Kind::Dimension | Kind::Divergence => {
                                let split = pinch_constant.entry(id).or_insert(Split::zero(arith));
                                if matches!(kind, Kind::Dimension) {
                                    split.dimension = arith.add(split.dimension, value);
                                } else {
                                    split.constant = arith.add(split.constant, value);
                                }
                            }
                            Kind::Line(line) => match dot_of[line] {
                                usize::MAX => {
                                    let split =
                                        pinch_constant.entry(id).or_insert(Split::zero(arith));
                                    split.constant = arith.add(split.constant, value);
                                }
                                position => {
                                    let sum =
                                        pinch_powers[position].entry(id).or_insert(arith.zero());
                                    *sum = arith.add(*sum, value);
                                }
                            },
                            Kind::Numerator(slot) => {
                                pinch_numerators[number_of[slot]].push((id, value));
                            }
                        }
                    }
                }
                Ok(())
            };
            visit(&action.dimension, &middle, Kind::Dimension)?;
            visit(&action.divergence, &middle, Kind::Divergence)?;
            for (slot, polynomial) in action.derivatives.iter().enumerate() {
                let kind = if is_line(slot) {
                    Kind::Line(slot)
                } else {
                    Kind::Numerator(slot)
                };
                visit(polynomial, &upper, kind)?;
            }
            let nonzero =
                |split: &Split| !arith.is_zero(split.constant) || !arith.is_zero(split.dimension);
            let leading = |terms: &Terms| -> Terms {
                terms
                    .iter()
                    .copied()
                    .filter(|&(shift, _)| is_leading(&shifts[shift as usize], degree))
                    .collect()
            };
            let powers: Vec<Terms> = powers
                .into_iter()
                .map(|map| sorted(map, |value| !arith.is_zero(*value)))
                .collect();
            out.push(FieldTemplate {
                // HashMap order must not decide anything.
                constant: SplitTerms {
                    terms: sorted(constant, nonzero),
                },
                pinch_constant: sorted(pinch_constant, nonzero),
                fixed: Arc::new(FixedRow {
                    leading_powers: powers.iter().map(leading).collect(),
                    leading_numerators: numerators.iter().map(leading).collect(),
                    powers,
                    numerators,
                    pinch_powers: pinch_powers
                        .into_iter()
                        .map(|map| sorted(map, |value| !arith.is_zero(*value)))
                        .collect(),
                    pinch_numerators,
                }),
            });
        }
        let mut cut_dotted = [false; MAX_DOTTED];
        for (position, &line) in bx.dotted().iter().enumerate() {
            cut_dotted[position] = is_cut[line];
        }
        Ok(Self {
            prime: arith.prime(),
            degree,
            shifts: Arc::new(shifts),
            pinches: Arc::new(pinches),
            fields: out,
            cut_dotted,
        })
    }

    /// The prime of the coefficients.
    pub(crate) fn prime(&self) -> u64 {
        self.prime
    }

    /// The rows at the value `d` of the dimension.
    pub(crate) fn at(&self, arith: &Arith, d: Fe) -> Rows {
        debug_assert_eq!(arith.prime(), self.prime, "templates of another prime");
        let fields: Vec<RowField> = self
            .fields
            .iter()
            .map(|template| {
                let constant: Terms = template
                    .constant
                    .terms
                    .iter()
                    .map(|&(shift, split)| (shift, split.at(arith, d)))
                    .filter(|&(_, value)| !arith.is_zero(value))
                    .collect();
                let leading_constant: Terms = constant
                    .iter()
                    .copied()
                    .filter(|&(shift, _)| is_leading(&self.shifts[shift as usize], self.degree))
                    .collect();
                let fixed = &template.fixed;
                let lead = leading_constant.len()
                    + fixed.leading_powers.iter().map(Vec::len).sum::<usize>()
                    + fixed.leading_numerators.iter().map(Vec::len).sum::<usize>();
                RowField {
                    constant,
                    leading_constant,
                    lead,
                    pinch_constant: template
                        .pinch_constant
                        .iter()
                        .map(|&(pinch, split)| (pinch, split.at(arith, d)))
                        .filter(|&(_, value)| !arith.is_zero(value))
                        .collect(),
                    fixed: fixed.clone(),
                }
            })
            .collect();
        let mut by_lead: Vec<u32> = (0..fields.len() as u32).collect();
        by_lead.sort_by_key(|&field| fields[field as usize].lead);
        Rows {
            degree: self.degree,
            shifts: self.shifts.clone(),
            pinches: self.pinches.clone(),
            fields,
            by_lead,
            cut_dotted: self.cut_dotted,
        }
    }

    /// The derivative of the rows in the dimension (`A1` of a series sweep).
    /// Every coefficient of a relation is `constant + d * dimension` ([`Split`]);
    /// the terms times a power or a numerator exponent do not depend on `d`. So
    /// `row(d0 + t) = row(d0) + t * row'` exactly (degree one in `t`), and these
    /// rows are `row'`: the dimension parts of the in-sector and of the pinching
    /// terms without a factor, nothing else.
    pub(crate) fn dimension_rows(&self, arith: &Arith) -> Rows {
        debug_assert_eq!(arith.prime(), self.prime, "templates of another prime");
        let fields: Vec<RowField> = self
            .fields
            .iter()
            .map(|template| {
                let constant: Terms = template
                    .constant
                    .terms
                    .iter()
                    .filter(|(_, split)| !arith.is_zero(split.dimension))
                    .map(|&(shift, split)| (shift, split.dimension))
                    .collect();
                let fixed = &template.fixed;
                let empty = FixedRow {
                    powers: vec![Vec::new(); fixed.powers.len()],
                    numerators: vec![Vec::new(); fixed.numerators.len()],
                    leading_powers: vec![Vec::new(); fixed.leading_powers.len()],
                    leading_numerators: vec![Vec::new(); fixed.leading_numerators.len()],
                    pinch_powers: vec![Vec::new(); fixed.pinch_powers.len()],
                    pinch_numerators: vec![Vec::new(); fixed.pinch_numerators.len()],
                };
                RowField {
                    leading_constant: Vec::new(),
                    lead: 0,
                    constant,
                    pinch_constant: template
                        .pinch_constant
                        .iter()
                        .filter(|(_, split)| !arith.is_zero(split.dimension))
                        .map(|&(pinch, split)| (pinch, split.dimension))
                        .collect(),
                    fixed: Arc::new(empty),
                }
            })
            .collect();
        let by_lead: Vec<u32> = (0..fields.len() as u32).collect();
        Rows {
            degree: self.degree,
            shifts: self.shifts.clone(),
            pinches: self.pinches.clone(),
            fields,
            by_lead,
            cut_dotted: self.cut_dotted,
        }
    }
}

impl Split {
    fn zero(arith: &Arith) -> Self {
        Self {
            constant: arith.zero(),
            dimension: arith.zero(),
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Dimension,
    Divergence,
    /// Derivative of a line of the sector.
    Line(usize),
    /// Derivative of a numerator.
    Numerator(usize),
}

/// Whether a shift is of the top degree and keeps all dots.
fn is_leading(shift: &Shift, degree: usize) -> bool {
    shift.degree == degree as i32 && shift.keeps_dots
}

fn sorted<V: Copy>(map: HashMap<u32, V>, keep: impl Fn(&V) -> bool) -> Vec<(u32, V)> {
    let mut terms: Vec<(u32, V)> = map.into_iter().filter(|(_, value)| keep(value)).collect();
    terms.sort_by_key(|&(shift, _)| shift);
    terms
}
