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

/// Key of a pinching term: its delta, the exponents of the dotted lines and
/// whether an undotted line is pinched.
type PinchKey = (u128, [u8; MAX_DOTTED], bool);

/// A term that pinches a line.
#[derive(Clone, Copy)]
pub(crate) struct PinchTerm {
    /// Powers subtracted from the packed seed (line factors and numerator
    /// factors, minus one for a lowered numerator), modulo `2^128`.
    pub(crate) delta: u128,
    pub(crate) coefficient: Fe,
    /// Exponents of the dotted lines.
    pub(crate) dots: [u8; MAX_DOTTED],
    /// Whether an undotted line is pinched.
    pub(crate) other: bool,
}

/// The d-independent templates of all fields on one box.
pub(crate) struct Templates {
    pub(crate) degree: usize,
    pub(crate) shifts: Vec<Shift>,
    fields: Vec<FieldTemplate>,
    cut_dotted: [bool; MAX_DOTTED],
}

struct FieldTemplate {
    /// Terms without a factor of a power: `[split]`.
    constant: SplitTerms,
    /// Per dotted line: times the power of the line.
    powers: Vec<Terms>,
    /// Per numerator `k`: times `n_k`.
    numerators: Vec<Terms>,
    /// Pinching terms.
    pinch_constant: Vec<(PinchTerm, Fe)>,
    pinch_powers: Vec<Vec<PinchTerm>>,
    pinch_numerators: Vec<Vec<PinchTerm>>,
}

/// Relations of one field at a value of the dimension.
pub(crate) struct RowField {
    /// Terms without a factor of a power.
    pub(crate) constant: Terms,
    /// Per dotted line: times the power of the line.
    pub(crate) powers: Vec<Terms>,
    /// Per numerator `k`: times `n_k`.
    pub(crate) numerators: Vec<Terms>,
    /// Terms of the top degree without a pinched line: `(shift, coefficient)`.
    pub(crate) leading: RowPart,
    pub(crate) lead: usize,
    pub(crate) pinch_constant: Vec<PinchTerm>,
    pub(crate) pinch_powers: Vec<Vec<PinchTerm>>,
    pub(crate) pinch_numerators: Vec<Vec<PinchTerm>>,
}

/// The leading part of the relations of a field: only the terms of the top
/// numerator degree that keep all dots.
pub(crate) struct RowPart {
    pub(crate) constant: Terms,
    pub(crate) powers: Vec<Terms>,
    pub(crate) numerators: Vec<Terms>,
}

/// Templates at a value of the dimension.
pub(crate) struct Rows {
    pub(crate) degree: usize,
    pub(crate) shifts: Vec<Shift>,
    pub(crate) fields: Vec<RowField>,
    /// Fields in order of increasing number of leading terms.
    pub(crate) by_lead: Vec<u32>,
    /// Per dotted line: whether it is cut.
    pub(crate) cut_dotted: [bool; MAX_DOTTED],
}

impl Templates {
    /// The relations of `fields` on the box `bx`. `cut` lists the lines whose
    /// pinching terms are dropped.
    ///
    /// The fields must be tangent to the lines of the box
    /// ([`TangentFields::generate`] with its lines): the generator checks it,
    /// and a field that is not is refused here as well.
    pub(crate) fn new(
        arith: &Arith,
        fields: &TangentFields,
        bx: &SectorBox,
        cut: &[usize],
    ) -> Result<Self, SolverError> {
        let input = |message: &str| SolverError::InvalidInput(message.into());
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
        let mut out = Vec::with_capacity(fields.actions.len());
        for action in &fields.actions {
            let mut template = FieldTemplate {
                constant: SplitTerms::default(),
                powers: vec![Vec::new(); bx.dotted().len()],
                numerators: vec![Vec::new(); bx.numerators().len()],
                pinch_constant: Vec::new(),
                pinch_powers: vec![Vec::new(); bx.dotted().len()],
                pinch_numerators: vec![Vec::new(); bx.numerators().len()],
            };
            let mut constant: HashMap<u32, Split> = HashMap::new();
            let mut powers: Vec<HashMap<u32, Fe>> = vec![HashMap::new(); bx.dotted().len()];
            let mut pinch_constant: HashMap<PinchKey, Split> = HashMap::new();
            let mut pinch_powers: Vec<HashMap<PinchKey, Fe>> =
                vec![HashMap::new(); bx.dotted().len()];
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
                    let mut cut_pinched = false;
                    for &line in bx.lines() {
                        if dot_of[line] == usize::MAX && exponents[line] > 0 {
                            other = true;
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
                                template.numerators[number_of[slot]].push((id, value));
                            }
                        }
                    }
                    if (other || dots_pinch) && !cut_pinched && !dead {
                        // Lowered seeds subtract a factor fewer of the numerator.
                        let mut delta = 0u128;
                        for (slot, &exponent) in exponents.iter().enumerate().take(slots) {
                            delta += u128::from(exponent) << (6 * slot);
                        }
                        if let Kind::Numerator(slot) = kind {
                            delta = delta.wrapping_sub(1u128 << (6 * slot));
                        }
                        match kind {
                            Kind::Dimension | Kind::Divergence => {
                                let split = pinch_constant
                                    .entry((delta, dots, other))
                                    .or_insert(Split::zero(arith));
                                if matches!(kind, Kind::Dimension) {
                                    split.dimension = arith.add(split.dimension, value);
                                } else {
                                    split.constant = arith.add(split.constant, value);
                                }
                            }
                            Kind::Line(line) => match dot_of[line] {
                                usize::MAX => {
                                    let split = pinch_constant
                                        .entry((delta, dots, other))
                                        .or_insert(Split::zero(arith));
                                    split.constant = arith.add(split.constant, value);
                                }
                                position => {
                                    let sum = pinch_powers[position]
                                        .entry((delta, dots, other))
                                        .or_insert(arith.zero());
                                    *sum = arith.add(*sum, value);
                                }
                            },
                            Kind::Numerator(slot) => {
                                template.pinch_numerators[number_of[slot]].push(PinchTerm {
                                    delta,
                                    coefficient: value,
                                    dots,
                                    other,
                                });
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
            template.constant.terms = sorted(constant, |split| {
                !arith.is_zero(split.constant) || !arith.is_zero(split.dimension)
            });
            for (position, map) in powers.into_iter().enumerate() {
                template.powers[position] = sorted(map, |value| !arith.is_zero(*value));
            }
            template.pinch_constant = pinch_constant
                .into_iter()
                .filter(|(_, split)| {
                    !arith.is_zero(split.constant) || !arith.is_zero(split.dimension)
                })
                .map(|((delta, dots, other), split)| {
                    (
                        PinchTerm {
                            delta,
                            coefficient: split.constant,
                            dots,
                            other,
                        },
                        split.dimension,
                    )
                })
                .collect();
            // HashMap order must not decide anything.
            template
                .pinch_constant
                .sort_by_key(|(term, _)| (term.delta, term.dots, term.other));
            for (position, map) in pinch_powers.into_iter().enumerate() {
                let mut terms: Vec<PinchTerm> = map
                    .into_iter()
                    .filter(|(_, value)| !arith.is_zero(*value))
                    .map(|((delta, dots, other), coefficient)| PinchTerm {
                        delta,
                        coefficient,
                        dots,
                        other,
                    })
                    .collect();
                terms.sort_by_key(|term| (term.delta, term.dots, term.other));
                template.pinch_powers[position] = terms;
            }
            out.push(template);
        }
        let mut cut_dotted = [false; MAX_DOTTED];
        for (position, &line) in bx.dotted().iter().enumerate() {
            cut_dotted[position] = is_cut[line];
        }
        Ok(Self {
            degree,
            shifts,
            fields: out,
            cut_dotted,
        })
    }

    /// The rows at the value `d` of the dimension.
    pub(crate) fn at(&self, arith: &Arith, d: Fe) -> Rows {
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
                let lead_of = |terms: &Terms| -> Terms {
                    terms
                        .iter()
                        .copied()
                        .filter(|&(shift, _)| {
                            let shift = &self.shifts[shift as usize];
                            shift.degree == self.degree as i32 && shift.keeps_dots
                        })
                        .collect()
                };
                let leading = RowPart {
                    constant: lead_of(&constant),
                    powers: template.powers.iter().map(lead_of).collect(),
                    numerators: template.numerators.iter().map(lead_of).collect(),
                };
                let lead = leading.constant.len()
                    + leading.powers.iter().map(Vec::len).sum::<usize>()
                    + leading.numerators.iter().map(Vec::len).sum::<usize>();
                let pinch_constant = template
                    .pinch_constant
                    .iter()
                    .map(|&(term, dimension)| PinchTerm {
                        coefficient: arith.add_mul(term.coefficient, dimension, d),
                        ..term
                    })
                    .filter(|term| !arith.is_zero(term.coefficient))
                    .collect();
                RowField {
                    constant,
                    powers: template.powers.clone(),
                    numerators: template.numerators.clone(),
                    leading,
                    lead,
                    pinch_constant,
                    pinch_powers: template.pinch_powers.clone(),
                    pinch_numerators: template.pinch_numerators.clone(),
                }
            })
            .collect();
        let mut by_lead: Vec<u32> = (0..fields.len() as u32).collect();
        by_lead.sort_by_key(|&field| fields[field as usize].lead);
        Rows {
            degree: self.degree,
            shifts: self.shifts.clone(),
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

fn sorted<V: Copy>(map: HashMap<u32, V>, keep: impl Fn(&V) -> bool) -> Vec<(u32, V)> {
    let mut terms: Vec<(u32, V)> = map.into_iter().filter(|(_, value)| keep(value)).collect();
    terms.sort_by_key(|&(shift, _)| shift);
    terms
}
