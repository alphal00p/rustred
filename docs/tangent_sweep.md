# Tangent-field sweep (library, uncertified)

`rustred::solver::tangent_sweep` reduces integrals of one sector with relations
that never raise a denominator power. It is meant for the hardest propagator
integrals, whose ordinary Laporta systems are dominated by integrals with more
dots than the seeds. The module sits beside `solver::sector_box`. The command is
`rustred tangent-sweep` ([CLI.md](CLI.md)), the entry for keys of a propagator
library is `rustred::propagator::sweep`; the examples `tangent_sweep_point` and
`tangent_sweep_reconstruct` use the library directly. It has the field generator, the solve of a single sector, the replay of its
structure, the certificate of a reduction and the sweep over the sectors of a
top sector.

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

## Replay at other points

`LearnedSector::structure` gives the learned structure of a sector: which
relations, in which order, solve which columns, and which columns are free. It
does not depend on the dimension or on the prime. `SectorStructure::to_bytes`
and `from_bytes` store it (the version must be the present one).
`LearnedSector::replay` re-derives every number at another value of the dimension
or prime: it never pivots on a free column of the learn, and it refuses any
difference:

- the structure is of another box, other fields (number, degree, component
  counts) or other dot states;
- a recorded block or front row does not solve its columns at this point;
- the free columns of any level, the number of parameters or of late relations,
  or the final free columns differ from the learn's;
- a late relation has no parameter as its pivot;
- a random relation of the box, or a late relation, does not hold.

## Certificate

`reduce_with(demand, true)` also returns the multipliers of the relations that
were used. `certify` checks them against the integrand: at random points of the
coordinates, `demand - masters - pushes` must equal the divergence of the fields
times their seeds. The divergence is computed from the components of the fields
by the chain rule, not from the rows that the solver used. This is the only check
that sees a wrong sign in a field of a sector without local masters, where the
solver's own checks compare nothing. It needs a reduction learned without a
cut.

## Sweep over sectors

`sweep` reduces demands (several right-hand sides) down through the sectors of a
top sector at one value of the dimension and one prime. The demand of a sector is
the demand of the sectors above it plus the pinched terms of their reductions;
scaleless sectors are dropped, with `cut` also the sectors without a cut line.
The box of a sector is the demand's degree plus the margin of `BoxRules`, and the
dotted lines of the demand. The fields have the lowest degree (two or three) that
has any. A box with a free integral of a numerator degree above two within the
demanded degrees is *open*; it is enlarged and learned again, up to three times,
as long as an enlargement closes at least half of what was open. If the demand
then still leaves a local master of such a degree, the sector is learned with the
fields of the next degree as well (the fields of the lower degree times the
numerators of the sector, and those that no product gives). A demand that leaves
such a master after that is reduced all the same, and `SectorReport::open` says
so. The structure of a sector records the degree of its fields, and a replay uses
the fields of that degree. The local masters of all sectors are the
terminals of the sweep. The example `tangent_sweep_point` runs one value. Its
exit code is 0 when the sweep and all its checks passed and 1 otherwise: a
refused input, a file of another sweep, or a check that failed; the reason is on
the standard error.

A checkpoint is written after every line count. It is of exactly one sweep: the
prime, the dimension, the family (its derivative table at the point), the top
sector, the cut, the box rules, the demands, the null rows and the points of the
certificate must agree, otherwise the sweep stops with an error that names the
difference. It is also of one version of the sweep (`SWEEP_VERSION`, 4 since the fields
of the next degree): a checkpoint of another version, as of the first releases of
this sweep (3), is refused, and that sweep starts again.

`sweep_points` runs several points of one prime side by side, each with its own
demands: the fields and the rows of a sector are made once for all of them and
dropped after the sector. For a lattice of thousands of sectors this is the way to
share them, as keeping them for all sectors takes some hundred gigabytes.

A `SweepCache` is shared by the sweeps of one family:

- the fields of every sector, per prime and degree, in memory and (by option) in
  files; a file is bound to its prime and sector and every field in it is applied
  to every line of the sector again;
- the structures, in memory and in files. A structure is replayed only when its
  box has the degree that a fresh run would start from (demand plus margin) and is
  not open at the demanded degrees, or is one that a fresh run would keep;
  otherwise the sector is learned again and the file replaced;
- the rows of every sector without the dimension, and the targets of its pushes.

The demands that the sectors hand down are flat arrays: the relations never raise
a denominator power, so the powers of the lines are bounded by the demand's and
the integrals of a sector are a box. The relations that a reduction uses are
grouped by seed: first the coefficients of every effect (powers and degrees
changed) are added up over the fields, then every effect is placed once. Without
a certificate the terms in vanishing sectors are dropped from the rows.

When the certificate is on, the sweep also makes a *telescoped* check: the sum of
the divergences of all sectors must equal the demands minus the terminals minus
the dropped integrals, at the certificate's points. It sees a push that is lost,
doubled or wrong, which the certificate of a single sector cannot
(`SweepResult::telescoped`; a mismatch is an error). A sweep with a cut has no
certificate.

## Relations among the terminals

The terminals are not independent. `NullRows` are further right-hand sides that
are zero: random relations of every sector (the same ones at every point), summed with
random weights, of a low
seed degree whatever the degree of the demands. They are put into the sectors
with a demand, never beyond its degree, or (`everywhere`) into all sectors of the
lattice. `relations` runs a sweep of its own for them, of a low degree. A terminal
at the edge of its box is one of a larger box (a dotted line whose margin was
missing): `RelationOptions::again` lists terminals that are reduced again with
the rules of the relation sweep; a terminal minus its reduction is a relation.

`RelationOptions::raised` holds sets of terminals that are reduced again together, one
sweep per set with the rules of the main sweep: the box of a set has all dotted lines
of its members, so a member with a dot on one more line opens the box of the others.
A box has at most four dotted lines; relations that need more come from several sets.
The sets leave different terminals of a sector, each on its own dotted lines. So the
exact driver adds to every set the terminals of the other sets that its boxes hold,
until there are no more, and a value then reduces those that brought a relation.
With `TerminalChoice::Avoiding` the exact driver eliminates given terminals with them
(terminals that are expensive to take to the masters, for example).

`SweepResult::eliminate` finds an independent set (the hardest terminals are
eliminated; its `count` is the number of right-hand sides that are not zero, a
smaller one takes demands for relations); `TerminalBasis::express` writes sums on a fixed one: a terminal
outside the set that no relation eliminates, and a relation among the terminals
of the set, are errors. Which terminals are kept decides the degrees of the
coefficients in the dimension; the set is an input.

## Values and exact coefficients

`value` is one value of the sums on a fixed set: the sweep of the demands, the
sweep of the relations, the elimination. `SweepFunction` is the black box of the
coefficients for `reconstruct_univariate`: one `SweepCache` per prime, the
structures of a learn before (a value never learns), the points of a bunch side by
side. A
replay that is refused discards its point; any other error is kept
(`SweepFunction::error`) and the caller must report it.
`UnivariateOptions::carry_denominators` lifts with a common denominator that is
carried through the coefficients of a function, and `groups` names the functions
whose common denominator is divided out once it is known. The example
`tangent_sweep_reconstruct` learns, computes values, computes probes of one prime
(for several processes: `probe_points` gives the points of a reconstruction in
advance) and solves.

`reduce_exact` is the whole thing in one call: `ExactRequest` holds sums of
integrals with coefficients in the family's context, the box rules and the choice
of the terminals. It learns the sectors and chooses the terminals at one point
(`plan_exact`), checks the choice at a second point of another prime, computes the
values with the certificate, reconstructs and verifies at a fresh prime.
`TerminalBasis::choose` is the automatic choice: in every relation the most complex
terminal is eliminated (lines, numerator degree, dots, powers). The relation sweep
reduces again every terminal with a dot or a numerator, those of the sectors with the
most lines, and those of sectors in which it finds terminals that the main sweep does
not have (when the terminals are given: only the last two). Null rows are doubled until
enough of them bring no new relation, and a value then takes those that are needed and
two more. There are null rows of three kinds: of a low degree in all sectors, and of all
degrees in the boxes of the demands and in those of the raised sets
(`NullRows::of_demands`). The latter say whether the coefficients are unique: the
multipliers of a reduction are fixed only up to relations between the relations of a
box, and what these leave in the sectors below are relations among the terminals. A
terminal that obeys a missing relation does not make a value wrong, but the
coefficients are then those of one of many representations, whose degree in the
dimension is huge: a reconstruction that does not settle where others of its kind do
is a sign of it. `compute_points` and
`finish_exact` do the same in pieces: the files of points carry the digest of the
plan, and a file of another plan, a damaged line, or two files that contradict each
other at a point, are errors. Every value in such a file carries whether its sweeps
were certified, and `ExactReport::certified` counts over all values of the result,
computed or read. With `workers = 1` everything runs on the calling
thread and no thread is spawned (a caller that is itself a thread of a rayon pool
runs the work in that pool).

## Keys of a propagator library

`PLibrary::sweep_reduce` takes sums of keys of one presentation and returns, per
sum, what `PLibrary::reduce` returns with `onto_masters`: the terminals go through
the tables once, each as a request of its own (`PLibrary::sweep_terminals`, which is
public: the step can be run before or after a sweep). Terminals in the sectors of a
node that the library declares not closed stay residual; a terminal that the tables
refuse for any other reason is `PError::Sweep` (unresolved), not a silent residual.

The requests run side by side on the given number of threads, as far as the memory
that they are expected to need fits: a rough expectation from the lines, dots and
numerators of the terminal, for five loops 5 to 150 GB, against
`PTerminalOptions::memory_gb` (`PSweepOptions::terminal_memory_gb`; four fifths of
what the machine and the control groups of the process leave when it is not given).
A terminal above the limit runs alone; the limit does not bound what a single
request takes. With more than one thread the requests, and with them the computer
algebra, run on several threads: a host that allows it one thread needs `workers` 1
here (the command `tangent-sweep` has no such step).

With a directory every finished terminal is kept there. The file is named after the
identity of the library, the content digest of its package and the presentation. A
package without a content digest (`p-content.json`) has only its identity to tell
its tables from others, and an identity does not see every change of the tables:
`sweep_terminals` refuses a directory then, and `sweep_reduce` computes the
terminals again, unless the caller says that the identity changes with the tables
(`trust_identity`).

`sweep_supports` refuses presentations with a power shift, and those where not even
the terminals of the smallest sectors have their owner programs in the build (an
arity that is not in `RUSTRED_RUNTIME_ARITIES`). Larger sectors may need more owners:
`sweep_supports_keys` answers for given keys, and is what `sweep_reduce`,
`sweep_write` and `sweep_read` ask for their own keys before any work, so a caller
that chooses between the sweep and the tables asks it per key. `sweep_refusal`
gives the refusal that the
tables are certain to give for a key without any table work, `sweep_estimate` the
rough cost, and a request above its `core_hour_limit` is refused. `sweep_write`
writes the same request as a package for `rustred tangent-sweep`, which needs no
library; `sweep_read` reads its result and refuses one of another demand or with the
sums in another order (by their labels).

## Stored data and the lasting cache

`rustred::propagator::sweep_data` keeps what a finished sweep produced that is
worth reusing, for a library to ship or a user to keep. A directory of sweep
data (`rustred.p-sweep-data.v1`, `INDEX.json`) is bound to one library by its
identity and holds, per family (a presentation's family name):

- a basis (`rustred.tangent-sweep-basis.v1`): independent terminals, the box
  they are complete for (dotted slots with their largest powers, numerator rank
  plus pinched lines), and the exact relations that write the other terminals
  of the box through them, in the library's convention;
- rows (`rustred.p-terminal-masters.v1`): what the tables give for every
  terminal alone (onto the masters, a residual named by its id and by its node
  and key), the rows the terminal step keeps;
- results (`rustred.tangent-sweep-report.v1`, as the command writes them),
  keyed by the digest of their demand; as `sweep_read`, the reader refuses a
  result whose sums are not labelled in the order of the demand (the digest
  does not see that order).

A family may list several bases (`basis*.json`): a request uses the one with
the fewest terminals among those whose top and box hold it, so a later basis
that writes more terminals through relations (found, for example, in larger
boxes) supersedes an earlier one for new sweeps, and needs no rows for the
terminals it drops; a result stays on the basis it names.

A basis or rows file carries the blake3 digest of its own JSON text with an
empty `digest`; it is recomputed when the file is read, as are the library
identity, the family's slots and the references between the files. Versions are
the schema strings.

With `PSweepOptions::data`, `sweep_reduce` uses a result of the request's
digest instead of a sweep, reduces a request whose keys lie in the box of a
basis onto exactly its terminals (`TerminalChoice::Fixed`; when the sum needs a
terminal the basis does not cover, the sweep is made again with the driver's
own choice), and takes terminals to the masters by the stored rows before the
terminal step; `sweep_write` writes those terminals into the spec of a package (whose
plan then stops with an error naming the basis when the sum needs another
terminal: `"terminals": "automatic"` in the spec runs it with the driver's
choice). With
`PSweepOptions::cache`, the structures of a family are kept in a lasting
directory shared by its requests (`PSweepCacheLayout`: the versions of the
solver's files, then the family name and the digest of its slots), as are the
rows of the terminal step when the request has no directory (`masters/`, one
file per library); plans and points per request digest; the fields of a call go
to a directory that is removed after it. `ExactOptions::structures` and `ExactOptions::fields` place
the two outside the request's directory. The command
`rustred tangent-sweep-data` ([CLI.md](CLI.md)) writes and checks the files.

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
- The box of a sector has at most four dotted lines; these are the lines with a
  dot in the demand of the sector and in what the sectors above hand down, so a
  sweep may have more dotted lines than that. `value`, `SweepFunction` and
  `reduce_exact` take sums with any number of dotted lines, as long as one
  integral has at most four: they sweep such a sum in groups of integrals with
  the same few dotted lines (two, or as many as one integral has) and add the
  terminals; the relations are found per group. `sweep` and `sweep_points` refuse
  a sector with more. Powers and degrees are at most 28.
- The points of one `sweep_points` call may differ in the dimension only: a point
  of other denominators or invariants is refused, and `SweepFunction`,
  `reduce_exact` and the library entry take functions of the dimension only.
  A `SweepCache` may hold points of any kinematics, each with fields of its own in
  memory; a directory of field files belongs to one kinematic point (fields that
  are not tangent at another point are refused when they are read).
- The sweep uses fields of degree two, or three where there is none of degree
  two or those of degree two do not close the demand; a sector without a field of
  these degrees is an error.
- Terminals of a node that is not closed: no shipped package declares such a
  node, so that path is tested on no shipped data.
- One prime per point; a family with a vanishing denominator of a coefficient at
  the point is refused.
- The free columns are the hardest columns of the fixed column order
  (numerator degree, dot state, then the packed powers) that no relation
  reaches. They do not depend on the order of seeds, on the peeling, on the
  number of workers or on the random numbers.
