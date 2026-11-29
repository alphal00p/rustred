# Tangent-field sweep (library, uncertified)

`rustred::solver::tangent_sweep` reduces integrals of one sector with relations
that never raise a denominator power. It is meant for the hardest propagator
integrals, whose ordinary Laporta systems are dominated by integrals with more
dots than the seeds. The module sits beside `solver::sector_box`; it has no CLI
command yet. The present step contains the field generator and the solve of a
single sector; the sweep over all sectors is not part of it.

## What it does

For a sector (a set of lines of one family) and a *box* of integrals of it:

1. `TangentFields::generate` computes the vector fields
   `V = sum f_{iv}(x) v . d/dk_i` of one degree with `V(x_j) = x_j C_j` for every
   line `j` of the sector. The components are polynomials in the denominators
   `x_0 .. x_{N-1}` and a homogenising coordinate. The integration-by-parts
   relation of such a field never raises the power of any of these lines,
   whatever the seed.
2. `SectorBox` describes the box: the dotted lines with their maximal powers
   (all combinations are dot states), the other lines at power one, and
   numerators up to a total degree. `BoxRules` holds the margins by which a box
   must exceed the demand, as data (a rank margin and a dot margin per number of
   lines).
3. `LearnedSector::learn` solves the box with these relations at one value of the
   dimension. It finds which integrals of the box stay *free* (the local
   masters) and how every other one is expressed through them.
4. `LearnedSector::reduce` takes a demand, a weighted sum of integrals of the
   box, and returns it as local masters plus *pushes*: integrals with a line of
   the sector pinched. The sum is exact: only multiples of valid relations are
   subtracted.

All arithmetic is modulo one prime at a numeric point (the values of every family
parameter). The fields do not depend on the dimension.

```rust
use rustred::solver::tangent_sweep::{
    LearnOptions, LearnedSector, SectorBox, SweepPoint, TangentFields, TangentOptions,
};

// family: an `Arc<IntegralFamily>`
let point = SweepPoint::new(&family, (1 << 61) - 1, &[("d", 5)])?;
let lines = [0, 1, 2, 3, 4, 5, 7];
let fields = TangentFields::generate(
    &family,
    &point,
    &lines,
    &TangentOptions { degree: 2, workers: 4 },
)?;
// line 0 has powers up to two; numerators up to degree three
let bx = SectorBox::new(family.denominator_count(), &lines, &[(0, 2)], 3, None)?;
let sector = LearnedSector::learn(&fields, &point, &bx, &[], &LearnOptions::default())?;
let reduction = sector.reduce(&[(vec![1, 1, 1, 1, 1, 1, -2, 1, 0], 1)])?;
// `reduction.masters` and `reduction.pushes`: (powers, residue)
# Ok::<(), rustred::solver::SolverError>(())
```

Integrals are lists of powers as long as the family has denominators; positive
entries are denominator powers, nonpositive entries are numerator powers.
Coefficients are canonical residues modulo the prime.

## Checks

- Every field is applied to every line of the sector and refused when it is not
  tangent to one of them.
- The independence of fields is tested by evaluation at a number of random
  points that grows with the dimension of the field space; a result that fills
  all evaluations is refused.
- Every relation of the box is tested against a random solution of the
  relations used so far, so the list of free columns is complete for the given
  fields, up to a probability of about 1/p per missed relation.
- A demand: no weight is left on a solved column or a late parameter; and the
  demand and its local masters agree on the random solution. This last check is
  independent of the adjoint, but it sees only the in-sector part: in a sector
  without local masters the random solution is zero and the check is blind, and
  it never sees the pinched terms. The pushes need an independent verification
  (a comparison with another reduction, or a check of the integrand identity
  that uses the multipliers of the used relations).
- Invalid requests are `SolverError::InvalidInput`; an internal check that fails
  is `SolverError::Certification`.

Not checked: that the fields are a complete set of relations. A free column can
be reducible by relations that raise a denominator power, and the coefficients on
such a column depend on the column order. It is eliminated in the caller's
terminal convention, not here.

## Limits

- Families with a power shift are refused; the local solve takes at most 21
  denominators, the field generator at most 23.
- The leading part of a relation is defined by the numerator degree: a sector
  without any numerator is solved only as far as its own levels, where nothing
  is reduced (every integral of its box stays free).
- A box has at most four dotted lines; powers and degrees are at most 28.
- One prime per point; a family with a vanishing denominator of a coefficient at
  the point is refused.
- The free columns are the hardest columns of the fixed column order
  (numerator degree, dot state, then the packed powers) that no relation
  reaches. They do not depend on the order of seeds, on the peeling, on the
  number of workers or on the random numbers.
