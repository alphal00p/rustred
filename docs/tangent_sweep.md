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
and `from_bytes` store it (format 2, below; files of format 1 are read as well).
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

## Structure files (format 2)

A structure file (`SECTOR_STRUCTURE_VERSION` 2) is the bytes `RRSTRUC\x02` and a
list of sections, each a tag of four letters, a byte that says whether a reader
must understand it, the length, the content and a checksum of the content:

- `HEAD` (must): the family number (`SweepCache::family`: of the derivative table
  of the family's denominators at fixed values of its parameters, so of no prime
  and no dimension), the lines, the dotted lines with their largest powers, the dot
  states, the rank, the degree of the fields, how the box was chosen (`BoxChoice`:
  the rank and dot margins of the rules for the sector's number of lines, and the
  rank its learn started from, the demanded degree plus the margin; the box is
  larger when it was enlarged), and the numbers of the rules that the positions in
  the record refer to (`StructureRules`: the order of the monomials of a degree; the
  order of the seeds of a degree; the order of the columns; the order of the dot
  states; the meaning of blocks, front rows and late relations in a replay; the
  places of the coefficients of a field);
- `FLDS` (must): the number of components of every field the record uses and a
  number of its content (`TangentFields::content_ids`: of the degree and the places
  of its nonzero coefficients, not of the prime), so that a replay finds its fields
  by content, in whatever order the generator makes them;
- `LEVL` and `FREE` (must): the levels (blocks, front, free columns, late
  relations) and the free columns at the end;
- notes that a reader may skip, and keeps when it writes the record again: `PROV`
  (how the record came about: its class, the dotted lines of the boxes, the null
  rows, the cut) and `COST` (columns and seconds of the learn); `COUN` (a master
  count of the sector from elsewhere: a hint, not a certificate), `ORBI` (the sector
  of the same orbit that it stands for) and `CERT` (what was certified with it) are
  reserved.

A section that a reader does not know is skipped when it is a note.

The field rule: a record whose content ids equal the generator's ids in the same
order is used as it is. Otherwise the generator's ids must be distinct, the counts
must be equal, and every id of the record must be among the generator's; the
fields are then mapped by id, and anything else is a refused replay. A record
whose field sizes, after the mapping, differ from the generator's is refused in
the replay as well. A record without content ids (format 1) is used with the
generator's positions; its number of fields and their sizes are compared in the
replay.

Two kinds of problems with a record are handled differently.

- A refused replay (`ReplayRefusal::Mismatch`): a record of other rule numbers, of
  another family, or of other fields (the field rule above). A failed check of the
  replay (the list in "Replay at other points") is a refused replay as well. A
  sweep that learns learns that sector again and replaces the record. It costs time,
  not a value. In a sweep that does not learn, the point fails with the error
  `replay refused (<kind>): <detail>`. Only the error of a record of another
  family names the file. In the values of a plan (`SweepFunction`, which
  `compute_points`, `finish_exact` and `reduce_exact` use) such a point fails and
  the run goes on. `compute_points` and `reduce_exact` record it as failed in
  their file of points; it is not computed again from that file. In
  `finish_exact` (the verification) another fresh point is tried instead.
- A structure file that cannot be read: a damaged section (its checksum does not
  match), a file that is cut off, a section that must be understood and is
  unknown, a section that is there twice, or a version other than 1 or 2. This is
  an input error (`SolverError::InvalidInput`) that names the file. It is not a
  refused replay, so a sweep that learns does not learn the sector again: it fails
  as well. This holds also when the file lies in a directory that is only read
  (`more_structures`, an earlier layout). In the values of a plan the error is kept
  (`SweepFunction::error`), and the run stops with `a value failed: <error>`. The
  error comes back until the file is removed.

A missing structure in a sweep that does not learn is the input error
`no structure of degree N for <sector>`; in the values of a plan it is kept like
the error of an unreadable file. A change makes only the records that
depend on it unusable. Records of format 1 are read as they are: their fields by
position, their family unchecked (their directory is of one family).

The file of a sector and its dotted lines is
`<class>sector-<lines as a hexadecimal mask>[_<line>x<power>..].r<rank>.structure`:
the boxes of several ranks of a sector are kept side by side, a sweep replays the
smallest that holds its demand with the margin of its rules, and a box that it
learns is kept beside the others (one of the same rank is replaced). A value pays
for the size of its boxes, so a sweep that learns does not take a box whose learn
started from a larger rank than its own demand needs: it learns the smaller box
beside it. A sweep that does not learn (the values of a plan) replays such a box
and says so (`SectorReport::larger`; `PointReport::larger_boxes` and
`ExactReport::larger_boxes` count the sectors of a value). A change of the margins
of the rules never makes a stored box silently too small: the rank a sweep wants
is its demand plus its present margin, and the dotted powers of a box are in its
name. Records of format 1 do not say where their learn started and are used as
before. Names without the rank (format 1) are read as well; `SweepCacheOptions::more_structures` lists
further directories that are read and never written (shipped structures, those of
earlier layouts).

What cannot be made stable this way: another basis of the fields, another order of
monomials or columns, another meaning of a block or a front row. Each has a rule
number, so only the sectors it touches are learned again; the content of a record
is never reinterpreted.

## Certificate

`reduce_with(demand, true)` also returns the multipliers of the relations that
were used. `certify` checks them against the integrand: at random points of the
coordinates, `demand - masters - pushes` must equal the divergence of the fields
times their seeds. The divergence is computed from the components of the fields
by the chain rule, not from the rows that the solver used. This is the only check
that sees a wrong sign in a field of a sector without local masters, where the
solver's own checks compare nothing. It needs a reduction learned without a
cut.

### What the certificate covers

Every result carries the fixed label `uncertified-tangent-sweep`
(`rustred::propagator::sweep::TANGENT_SWEEP_LABEL`), whether or not its values
were certified. The label does not change with the certificate. The certificate
is counted per value: a result is certified when `statistics.certified` equals
`statistics.values`. A value is marked certified when the integrand certificate
was on and the telescoped check of its main sweep passed: every sector of the
main sweep was checked against the integrand identity at random points. A wrong
identity survives one point with a probability of about 1/p.

The null rows (see "Relations among the terminals") are checked as well, whenever
the certificate is on: every null right-hand side that a sector makes, in the main
sweep, the sweeps of the raised sets and the relation sweep, is checked against the
integrand identity like a reduction, with the relations it is made of (field, seed,
weight) and no masters or pushes. A wrong null row is an error of that value (a
certificate failure), never a wrong relation among the terminals that is counted as
certified. With the certificate off, nothing of this is checked.

The certificate does not check the following:

- that the terminals are independent;
- the demand itself.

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
difference. It is also of one version of the sweep (`SWEEP_VERSION`, 5 since its
sector reports are JSON, which leaves out the series a sweep of values does not
have; 4 since the fields of the next degree): a checkpoint of another version, as
of the first releases of this sweep (3), is refused, and that sweep starts again. A
series sweep has no checkpoints. Instead, a series sweep of one point can extend an
earlier one of fewer orders at the same point (`SweepOptions::resume`,
`SeriesResume`): its sectors keep their boxes, structures and the multipliers of
the last order, as between the chunks of `SeriesOptions::chunk_orders`, and only
the new orders are swept; the terminals are those of a sweep from order 0. Null
rows (orders 0 and 1) are seeded in the first part, so with null rows chunks have
at least two orders. The exact reduction from series doubles its orders this way,
and fits the coefficients at later primes with the known linear factors of their
first images' denominators (`ExactSeriesOptions::known_denominators`, falling
back to full Padé approximants on any disagreement).

`sweep_points` runs several points of one prime side by side, each with its own
demands: the fields and the rows of a sector are made once for all of them and
dropped after the sector. For a lattice of thousands of sectors this is the way to
share them, as keeping them for all sectors takes some hundred gigabytes.

A `SweepCache` is shared by the sweeps of one family:

- the fields of every sector, per prime and degree, in memory and (by option) in
  files; a file is bound to its prime and sector and every field in it is applied
  to every line of the sector again. Without fields kept in memory
  (`keep_fields`), the cache keeps their encoded bytes up to a budget
  (`SweepCache::with_encoded_field_bytes`, by default 4 GiB or
  `RUSTRED_SWEEP_FIELD_CACHE_GIB`): decoding them again costs far less than
  reading a file or generating them;
- the structures, in memory and in files, several boxes of a sector side by side.
  The smallest box that holds the degree a fresh run would start from (demand plus
  margin) is replayed when it is not open at the demanded degrees, or is one that a
  fresh run would keep; otherwise the sector is learned again and the new box is
  kept beside the others. Several threads may ask for the structure of one sector
  at once, and each of them finds it;
- the rows of every sector without the dimension, and the targets of its pushes.

With several workers the fields of the sectors below the first level are made
ahead (`SweepOptions::prefetch_fields`, on by default, `RUSTRED_SWEEP_PREFETCH=0`
switches the default off): one job per sector, most lines first, which a worker
takes only when it has nothing else to do, for example while a level waits for its
largest sector. A sector whose job is running waits for it; one whose job has not
started makes its own fields. With fields kept in memory a job puts them there;
without, it hands the decoded fields to its sector while the handed fields are
below their budget (as many bytes as the encoded store's), and the sector takes
them once without a load of its own; with no room there it writes a new file of
fields that have none. A job whose work nothing would use (fields that are a file
already, with no room to hand them over) is skipped, and its sector reads them
itself. Handed fields that no sector took are dropped after the sweep. The
terminals are the same with and without.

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
whose common denominator is divided out once it is known (FireFly driver only;
Symbolica's reconstructor reuses the support and the stable coefficients of
earlier primes itself, and `split_denominators` passes the learned linear
factors of each function as its denominator hints). The example
`tangent_sweep_reconstruct` learns, computes values and solves. The points of a
reconstruction come from the reconstruction as it goes: `finish_exact` records
those it asks for in the plan's directory (`wanted.json`), and the ranges it
returns index them.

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
is a sign of it. Boxes without a dot can leave a tower of terminals of growing
numerator degree whatever their degree; relations with a dot on one line reduce it.
So when the demands leave terminals of a numerator degree above two, the plan dots
a line in the boxes of the demands (`SweepOptions::box_dots`, power two, two lines
at most), the one that leaves the fewest in trials on the maximal cuts of the open
sectors, and sweeps again.

The plan (`ExactPlan`, `plan.json`, `EXACT_PLAN_VERSION` 2) holds the choice of the
terminals, the relations among them and what a value needs (null rows, raised sets,
the dotted lines of the boxes, the primes); the structures stay outside it. Its
digest is of the canonical JSON of all its fields but the digest and the seconds,
so a field that a later version adds is covered as well. A plan of version 1 is
read with the digest of its version; one with fewer than 32 null rows per sector
was made before all relations among the terminals were found, and its terminals
can be dependent: `plan_exact` makes another one in its place, and
`ExactPlan::read`, with it `compute_points` and `finish_exact`, refuses it ("plan
again"). When `plan_exact` (plan or exact mode) makes such a plan again, it renames
the `points/` directory of the request to `points-outdated-<digest of the old
plan>`. That directory is no longer read; a non-empty directory of that name makes
the rename fail with an input error. Files of points elsewhere are not moved:
those given to `finish_exact` by path, and the file of a `compute_points` job, must
then be of the new plan; a file of the old plan is an error. `reduce_exact` appends
its points to `points/exact.points` of the request's directory, and
`finish_exact` reads every `*.points` file in `points/` besides the files it is
given. `compute_points` and
`finish_exact` do the same in pieces: the files of points carry the digest of the
plan, and a file of another plan, a damaged line, or two files that contradict each
other at a point, are errors. Every value in such a file carries whether its sweeps
were certified, and `ExactReport::certified` counts over all values of the result,
computed or read.

`finish_exact` computes the value of the verification itself, at fresh points of a
fresh prime. This value is never written to a file of points. So every run of
`finish_exact` that reaches the reconstruction, and every rerun of `reduce_exact`,
computes it again, also when all points are present. Usually this is one value; a
fresh point that fails is replaced by another (at most 64 attempts per wanted
point), and a failed round of the verification is followed by another round, up to
the reconstruction's limit of rounds.

The range that `finish_exact` asks for next starts at the number of points held for
that prime, failed points included. A gap between the ranges in the files is
therefore not asked for again: compute contiguous ranges.

An append reads the file, cuts it to its last complete line and appends the new
lines, holding an exclusive lock (`flock`) on the file `<file>.lock` beside it from
the read to the end of the write. So several processes, or two `reduce_exact` runs
on one work directory (both append to `points/exact.points`), may append to one file
of points on one host. Limit: on a network file system the lock may not hold
between processes on different hosts; jobs on several hosts should each have their
own file of points. The `.lock` files stay; they are never read as points. No value
becomes wrong in any case: every line has a checksum.

The values of a plan use the seed that the plan records (for their null rows),
whatever seed the options of the call say.

With `workers = 1` everything runs on the calling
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
rough cost, and a request above its `core_hour_limit` is refused. The limit is
compared with the estimate before any sweep. A request above the limit is refused
even when the lasting cache or the directory already holds its plan and all its
points. Only a stored result of its digest (`PSweepOptions::data`) skips the limit.
`sweep_write`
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

A result has no digest of its own content: its `digest` is the digest of its
demand. A coefficient that was edited in a result file is therefore used as it is.
A stored result is used only when its statistics record every value as certified
(`SweepReportFile::uncertified`: the field `uncertified`, else `values` minus
`certified`, is zero; a result that records neither counts as not certified); else
`sweep_reduce` stops with an error ("not every value certified ... set
accept_uncertified to use it"), not with a sweep in its place, unless the request
sets `PSweepOptions::accept_uncertified`. `add-result`, `index` and `verify` check
integrity, not certification. Opening a data
directory, and `verify`, accept an `INDEX.json` that lists two results of one
demand digest (in different files); the first one listed is used. Only `index`
refuses two results of one digest.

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
directory shared by its requests (`PSweepCacheLayout`: `<root>/f2/<family
name>-<first 16 digits of the digest of its slots>/`, where `f2` is the format of
the structure files and no other version is in the name, as a structure, a plan
and a file of points say themselves what they are of; the directories of the
family in earlier layouts, `<root>/v<versions>/` and those of another format, are
read and never written: their structures where they are, their rows of the
terminal step and the plan and points of a request copied into the present layout
the first time they are wanted, `PSweepCacheLayout::adopt_rows` and
`adopt_request`; a plan that the solver no longer takes as it is, is then made
again, its points set aside), as are the
rows of the terminal step when the request has no directory (`masters/`, one
file per library); plans and points per request digest; the fields of a call go
to a directory that is removed after it. `ExactOptions::structures` and `ExactOptions::fields` place
the two outside the request's directory. The command
`rustred tangent-sweep-data` ([CLI.md](CLI.md)) writes and checks the files.

The directory of a request is `requests/<first 16 digits of its digest>`. When a
stored basis was tried first and the driver's own choice follows, that run uses
`requests/<first 16 digits>-automatic`. Under `PSweepOptions::directory` the
directory is `<directory>/<first 16 digits>[-automatic]`, with no `requests/`
level. The fallback to the driver's own choice happens only
for an error that names the basis. A plan records the terminals it was made with.
So when the request's directory already holds a plan made on other terminals than a
basis that covers the request (made without stored data, or on an earlier basis), a
later run with that basis keeps that plan and its points in the same directory: the
result is on the plan's terminals, stored rows serve those it shares with the basis,
and it counts as a fallback (`PSweepDataStatistics::fallbacks`). Nothing in the
directory is moved. While that directory exists, the request does not use the new
basis: remove or rename the request directory to plan on it. `compute_points` and
`finish_exact` still refuse a plan of other terminals ("the plan is of other
terminals", with that remedy in the message).
The other direction is not refused: a plan made with the terminals of a basis
under `<first 16 digits>` is used by a later run without stored data, since a plan
is checked against the driver's own choice only for its request and rules.

Every directory under the root whose name starts with `v`, or with `f` and is not
`f2`, and that holds the family's directory, counts as an earlier layout. This
includes the directory of a later format. Structure files of a later format cannot
be read and stop the sweep (see "Structure files"), so a cache root must not be
shared with a program that writes a later format. The earlier layouts are taken in
descending order of the name as a string (`v*` before `f*`, then by name, so `v9`
before `v10`; not by age). A rows file is copied from the first of them that has
it, and a request (plan and points files) from the first whose request directory
has `plan.json`.

A file is copied only when its target does not exist: to a temporary name, then
linked to the target, which fails when a file appeared there meanwhile; that file
(another process may be appending to it) is kept and the copy dropped. On a file
system without hard links the target is created only if it is absent. Limit: a
process that finds the request directory before `plan.json` is linked into it plans
again (no value is wrong; the work is done twice).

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
