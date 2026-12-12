# RustRed command-line interface

`rustred derive` is the human-facing entry point for RustRed's generic
LiteRed-like derivation layer. It constructs an exact affine integral family
with Symbolica and emits the complete fully parametric ordinary IBP and
Lorentz-invariance identities. It does not choose sectors, masters, special
recurrences, or reduce a concrete target.

The CLI never invokes FORM. The RustRed crate and binary use Symbolica's GMP
backend; there is no `no_gmp` mode.

## Shared saved-owner dependency campaign

For an opt-in dynamic queue across starting topologies, with the existing
parallel scheduler retained inside each job, see
[independent campaigns](independent_owner_campaigns.md). Native commands are
`campaign shards --config PATH --directory DIR`,
`campaign shards --directory DIR --resume`, and the read-only
`campaign monitor --directory DIR [--once|--json]`. The existing shared mode
and its defaults remain unchanged.

`rustred owner-domain-scan` inventories possible parametric successors of saved
rules without enumerating positive powers or generating IBPs. Its bounded,
Python-steerable report retains actual intermediate-rank requirements but is
not a recursive closure result or a proven missing-rule list; see
[the domain-scan interface](owner_domain_scan.md).

`rustred routed-campaign` loads an externally supplied owner/routing manifest
once and follows a batch of concrete targets with a shared parallel work queue.
It reports uncovered rules/owners, resource failures and live progress rather
than regenerating saved IBPs. The standard-library Python driver adds process
and memory supervision, with no fixed short timeout. See the
[driver, input format and scope](shared_owner_campaign_driver.md).
This is finite dependency inspection, not complete parametric-family generation,
coefficient back-substitution or a resumable work cache.

Optional `--entry-domains DOMAINS.json` supplies a finite union in the existing
owner-domain query format. It replaces starting-root admission only, permitting
an explicitly requested scope distinct from saved rule-generation scope.
`--targets` still specifies the actual inputs; no exhaustive-domain coverage
or descendant truncation is implied. The Python supervisor forwards the same
option; see [the finite-domain contract](shared_owner_campaign_driver.md#explicit-finite-starting-domains).

### Optional application-cell refinement

`owner-domain-match --follow-successors` accepts
`--apply-cell-refinement-max-cardinality N` (positive integer, off when omitted).
After selecting a rule, this experimental policy splits an application cell
with exactly one varying coordinate, whose upper bound is finite (all other
coordinates fixed), into exact singleton cells when its cardinality is at most
`N`. It reuses the matched rule and its guards;
it does not repeat matching, add workers, or change the requested domain.
Ineligible cells use the existing path. All descendants remain obligations.

The Rust setting is `OwnerAppliedLimits::cell_refinement`, using
`OwnerAppliedCellRefinement::SingleFiniteAxis { max_cardinality }` or `Off`.
The Python campaign steering examples forward the same CLI option; this is
not a new installed `import rustred` method. The policy is bound into saved
checkpoints, so changing it requires a fresh campaign. `--unbounded-work`
does not change its eligibility threshold. Native application counters
`application_refinement_steps` and `application_refinement_cells` measure
per-shift-group refinement work, not extra logical completions.

This remains off by default pending recursive-workload measurements. A faster
local inspection can emit more successors and need not accelerate the campaign.

### Walk checkpoints (CP5)

`owner-domain-match --follow-successors --checkpoint DIR` saves the walk
state into an empty directory (`--checkpoint-interval-seconds`, default
3600, is stretched to twenty times the last save duration); `--resume DIR`
continues it and `--stop-file PATH` requests a cooperative save-and-pause
(exit 4). The directory holds a `latest.json`/`previous.json` manifest
(schema 5, `format: "RUSTRED-WALK-CP5"`) over generation-suffixed sections:
`meta-<G>.json`, `nodes-<G>.bin`, `ledger-<G>.bin` and `index-<G>.bin` are
rewritten each save; `domains-<S>.bin`, `edges-<S>.bin` and
`records-<S>.jsonl` are append-only segments tiling their section. Every
referenced file carries its byte length and blake3 digest and is verified
before decoding. The walk keeps at most one 64 KiB batch of committed
records in RAM: each record is serialized when it is committed and its
batch is appended to the open `records-<G>.jsonl`; the save of generation
`G` writes the last batch, seals that segment (fsync, digest) and an unsealed tail left
by a crash is ignored on resume and later removed by cleanup. The final
`result.json` streams its `domains` array from the segments one record at a
time (library callers: `OwnerDomainWalkResult::write_json` or
`into_document`; `document["domains"]` is `null` for checkpointed walks). Resume requires the same request/policy digest, owner
digests and executable `WALK_SEMANTICS_VERSION`; a different executable
digest with the same semantics version is accepted and reported. CP1-CP4
directories are refused; start a fresh campaign.

`rustred walk-semantics-version` is a read-only probe for launchers deciding
whether a paused checkpoint may resume on this executable. It takes no
options, opens no file, runs no algebra, prints one JSON line and exits 0:

```text
$ rustred walk-semantics-version
{"walk_semantics_version":1,"checkpoint_format":"RUSTRED-WALK-CP5","checkpoint_schema":5}
```

A resume on a different executable digest is compatible only when all three
values equal the saved manifest's `walk_semantics_version`, `format` and
`schema`. That is necessary, not sufficient: the native resume also requires
the manifest's request binding (inputs, limits including this executable's
default limits, and the `Debug` form of the reduction-limit, publication and
scheduling policies) to equal the new request's, and otherwise refuses with
`checkpoint request or policy differs; refusing to restart` before touching
the checkpoint. The probe does not report that binding, so a
performance-only change to those defaults or types stops existing
checkpoints from resuming even without a semantics bump. Executables built
before this probe exit 2 (unknown command); the production launcher's
`--upgrade-executable` refuses them unless the campaign's own executable
history lists them (a rollback;
[driver guide](shared_owner_campaign_driver.md#resuming-onto-a-semantics-compatible-binary)).

## Generic complete artifact generation

`rustred family-close` uses the family supplied in the input, not a built-in
family selector. By default it enumerates the full sector census, proves zero sectors
with the existing exact analyzer, and solves the remaining sectors. Durable
bytes are written only after the core replay, guard, strict-descent and complete
coverage gates succeed. An incomplete solver result is an error, not a partial
artifact. The concrete target in a Project input is validated but does not
restrict the family-wide closure request.

```console
rustred family-close --input YOUR_UNIT_MASS_FAMILY.toml \
  --input-format toml --n-cores 4 --output family.rr
rustred campaign inspect --artifact family.rr --output family.inspect.toml
rustred campaign reduce --artifact family.rr --powers 2,2,1
```

The existing core artifact producer currently admits unshifted vacuum families
with 1 through 16 denominator coordinates, dimension `d`, no other scalar
parameters, and literal constant term `-1` in every denominator. Normalize the
common mass before providing input; a denominator containing symbolic `m` is
not unit-mass input. A shared core admission check rejects incompatible families
before the sector census or solver runs, and the installer repeats that same
check at publication.
Accepted mathematical scope is separate from successful closure: challenging
families can still fail with exact incomplete/unsupported-domain diagnostics.

`--permutation 2,1,0` optionally supplies a zero-based coordinate priority used
coherently in every sector (here for a three-coordinate family). Every index
must appear exactly once. `--force` opts into
atomic replacement; otherwise existing output files are preserved.

### Explicit nonpositive coordinates

`--nonpositive-indices 8,9` explicitly restricts input coordinates 8 and 9 to
integer powers at most zero. This is useful for auxiliary scalar-product
coordinates: their numerator powers remain unbounded below. All other powers
remain unrestricted, and every sector and contraction in this declared domain
must still pass the complete closure gates. Indices are zero-based in the
original input order, independently of `--permutation`.

This is a domain declaration, not a finite sample or a list of convenient
sectors. The input target's zero powers never imply this restriction. Omitting
the option requests the unrestricted family. Duplicate or out-of-range indices
are errors. Scopes containing only zero sectors currently fail closed rather
than producing a zero-only artifact.

The artifact stores the domain, cold loading checks it, and reduction rejects
an out-of-domain target. Every published rule still proves strict descent and
valid RHS transitions. Globally proved zero sectors outside the domain remain
available as exact source-replay evidence; they do not expand the reduction
domain. Generation report schema v3 distinguishes `zero_sectors` (inside the
domain) from `global_zero_sectors` and records `root_sector`. Inspection schema
v3 exposes `root_power_lower`, `root_power_upper`, and `in_scope_zero_sectors`.
Its existing zero-terminal list includes the global proof evidence.

```console
rustred family-close --input examples/input/four_loop_fg.toml \
  --nonpositive-indices 8,9 --n-cores 2 --progress --output fg-physical.rr
```

This requests closure of the physical FG domain; it is not a claim that the
four-loop run already passes publication. See the
[current parent-probe evidence](four_loop_parent_closure_probe.md).

On a terminal, `family-close` and `family-candidates` use a bounded, overwriting
inline stderr dashboard with a colored header and a sector-generation progress
bar. They do not enter an alternate screen. An independent presenter refreshes
at most every 100 ms, including during a long solver phase with no new events.
Redirected stderr is quiet by default; add `--progress` to request plain,
newline-delimited snapshots at most once per second (plus final status), without
ANSI escapes:

```console
rustred family-close --input YOUR_UNIT_MASS_FAMILY.toml \
  --n-cores 4 --progress --output family.rr 2>family.progress.log
```

Worker progress may arrive out of order. The dashboard retains the latest
scalar event and coalesces intermediate details; it is **not a complete event
journal**. Generation, checkpoint reuse, checkpoint-save and failure counters
update before coalescing. Completed-sector rule/residual totals are separate
from live observed rule-hit counts. Frame/source/U/L/probe details come from the
latest available event, not an inferred view inside a silent algebra call.
Elapsed time, time since the latest event (`quiet`), and the latest job/phase
age remain visible during that silence. Case counts and pending queues do not
imply a completion percentage or ETA.

The bar uses generated plus reused sectors only after the prepared census
provides a denominator; otherwise it is indeterminate. Even a full bar means
sector generation, **not closure, certification, or durable output**. The
resource line reports current and peak **process** RSS on Linux, not combined
worker-process-tree memory or an enforced memory limit. Peak RSS is the OS
process-lifetime high-water mark. CPU utilization is explicitly unavailable;
active-worker utilization and reconstruction-cache statistics are not measured
by this dashboard. `NO_COLOR` disables terminal colors without disabling cursor
management.

Presentation, resource sampling and stderr I/O run outside solver callbacks.
Presentation failures never change the solve result. Final status flushes once
without waiting for the normal refresh interval; shutdown waits at most 500 ms
for a blocked presenter, with best-effort terminal cleanup if the writer later
unblocks. Progress never shares artifact stdout. The final `output written`
message is emitted only after output succeeds; an early drop reports output as
unconfirmed rather than claiming success. Use the Rust observation API below
when a complete per-event diagnostic record is needed.

The Rust application API exposes `FamilyCloseRequest`, `family_close`, and
`FamilyCloseResult`. The result owns durable bytes through `artifact()` and
`into_artifact()`, and a `to_toml()` report with preparation, generation,
installation and encoding wall times. Those timings are observational metadata,
not part of the semantic artifact. Existing inspect/reduce APIs cold-load and
apply the returned bytes without re-running discovery.
`FamilyCloseRequest::nonpositive_indices` declares the same optional domain;
Python exposes `rustred.family_close(..., nonpositive_indices=[8, 9])`.

`family_close_with_progress(request, observer)` produces identical artifact
bytes and exposes owned, lightweight `FamilyCloseProgress` events. Its observer
has type `Fn(FamilyCloseProgress) + Send + Sync`: generation callbacks can run
concurrently on sector workers, while installation callbacks run on the calling
thread. Keep callbacks short and synchronize any mutable observer state.
Sector masks use bit `i` for input denominator coordinate `i`; ordinals are
zero-based. No symbolic expressions are copied into progress. `family_close`
uses the unobserved path, avoiding renderer locking and application-event construction.

Live progress is currently exposed through the Rust application API and CLI.
Python's existing `rustred.family_close` still provides the same generation,
artifact and timing-report result; Python callbacks are deferred until their
interaction with the detached coordinator and GIL is designed and tested.

## Apply saved candidates through the LiteRed lane (uncertified)

`litered-reduce` loads a saved `family-candidates` bundle under the
`parametric-vacuum` admission. This admits deformed vacuum families with
`-1-eta` constants and extra parameters. The command then:

1. builds the RustRed sector-symmetry census;
2. expands the requested integrals into a modular application DAG;
3. compresses the candidate terminals with exact census rows;
4. reconstructs exact coefficients onto the compressed basis, either at
   rational points or in `Q(x)` for one free parameter.

The output carries `status = "uncertified-litered"`. See
[litered_lane.md](litered_lane.md).

```bash
rustred litered-reduce --spec spec.json --output reduction.json
```

## Reduce at fixed dimension with the sector-box engine (uncertified)

`sector-box-reduce` reduces integrals of one family with the sector-box engine
(`rustred::solver::sector_box`). All parameters but one are fixed to rationals,
and every coefficient is reconstructed exactly in the one free parameter. It
does not use a candidate bundle. The command:

1. lowers the family from a `rustred.project.toml.v1` file and builds the
   router (by default the sector-symmetry census of the top sector);
2. runs the modular phase once (seeding, elimination, master selection at two
   samples). With `derivative_slot = s` it repeats this phase until the demand
   is closed under `I[a] -> I[a + e_s]` for every master with `a_s > 0`. The
   result then also reduces the derivative of every master in the mass of line
   `s`, so the caller can assemble the differential equation from
   `d/dm I[a] = a_s I[a + e_s]` (up to the sign convention of the denominator);
3. for every value of the dimension in `d_list`, reconstructs every
   coefficient in the free parameter (multi-prime, verified at a fresh prime),
   checks a probabilistic certificate at a prime that is neither a
   reconstruction nor a verification prime of that solution (and the exact one
   with `exact_certificate`), and writes the solution
   (`rustred-harness-solution.v1`) with the certificates that passed. A
   certified solution is `solution-<d>.json` (the canonical value of `d`; `/`
   becomes `_` and `-` becomes `m`) and removes a stale
   `solution-<d>.json.rejected` of the same value. A solution whose
   certificates did not all pass is kept for diagnosis as
   `solution-<d>.json.rejected`: it never replaces a `solution-<d>.json`, and a
   `solution-*.json` glob does not match it.

```bash
rustred sector-box-reduce --spec spec.json --output report.json
```

The report (schema `rustred.sector-box-reduce-report.v1`) is also written to
`out_dir/report.json`, atomically after every phase. It carries
`label = "uncertified-sector-box"`. The record of every solution lists the
file written, its reconstruction, verification and certificate primes, and
every certificate's `verdict`: `passed`, `refuted` (a reduction is not in the
span) or `no-verdict` (only special points, or a refused prime). Its final
`status` is always terminal: `ok`, `modular-only`, `master-check-failed`,
`certificate-failed`, or `failed` with `error: {kind, message}` when the run
stopped on an error after its first report write.

Exit codes:
- 0: `status` is `ok`, `modular-only` or `plan-only`;
- 1: the engine's verdict is negative (`master-check-failed` under the strict
  master check, or `certificate-failed`). The report and any solutions are
  still written;
- 4: invalid request;
- 8: engine or execution failure;
- 3 and 7: input and output I/O.

Spec (schema `rustred.sector-box-reduce-spec.v1`; unknown fields are
refused). `targets`, `preferred`, `seed`, `max_primes` and `workers` mean the
same as in `litered-reduce`.

| field | default | meaning |
|---|---|---|
| `family` | required | `rustred.project.toml.v1` file with a `[family]` table; the top-level `parameters` list fixes the parameter order |
| `out_dir` | required | directory of the solutions and `report.json` |
| `targets` | required | integrals to reduce, one index per denominator |
| `preferred` | `[]` | preferred masters, at the easy end of the column order. One whose route onto its representative sector has several terms is dropped from this set and reported |
| `expected` | `{}` | expected masters per class: Kira id of the representative sector (decimal string) -> count |
| `derivative_slot` | none | close the demand under the derivative in the mass of that line |
| `derivative_slots` | `[]` | further slots (one mass on several lines): closed under `I[a] -> I[a + e_s]` for every listed `s`, so `d/dm I[a] = sum_s a_s I[a + e_s]` is reduced; merged with `derivative_slot` |
| `cut_lines` | `[]` | cut lines (reverse unitarity): every sector lacking one of them is zero, so only sectors containing all cut lines are seeded and reduced. With `router = "identity"` (IBP only) the region is the up-closure of the cut; with `router = "orbit"` it is the set of sectors containing an image of the cut under the family's automorphism group (needs `unverified_cuts`). The region block of the report and of every explicit file says `complete: false` and `exactness: "unverified ..."`: a region gives the uncut coefficients of its masters only if every same-level relation cluster (integrals of non-nested sectors tied by relations from common supersectors) lies wholly inside or wholly outside it, which is not checked. Census routers are refused with cuts |
| `cut_generators` | `[]` | cluster quotients: list of generator line sets; a sector is non-zero iff it contains ALL lines of AT LEAST ONE generator (for `orbit`: of an image of a generator). `cut_lines` is the case of one generator; the two fields are exclusive. Same router rules and exactness caveat as `cut_lines` |
| `closure_rounds` | 8 | maximal closure rounds after the first modular phase; still unclosed after them is an error |
| `d_list` | required unless `modular_only` | values `"p/q"` of the family dimension; each value once (`"1/2"` and `"2/4"` are the same value) |
| `fixed` | `{}` | further fixed parameters, name -> `"p/q"` |
| `free` | the only unfixed parameter | checked when given |
| `router` | `"census-top"` | or `"census"` (all slots), `"identity"` or `"orbit"` (the automorphism group of `top_sector` only: orbit routes and stabiliser rows; not a default: P4L_NO1 55 masters against 21 with the census) |
| `top_sector` | sector of the first target | Kira id `sum 2^i` |
| `seeding` | `{"kind":"staircase","s_pad":0,"d_pad":0,"max_growth":3}` | or `{"kind":"demand","extra_r":..,"extra_s":..,"max_growth":..}` or `{"kind":"kira-box","r":..,"s":..,"d":..,"max_growth":..}`. Kira-box `max_growth` (default 0: final boxes): growth of the sectors above their `expected` (else Lee-Pomeransky) count, +1 dot if one of their masters lies on the dot limit, +1 numerator if on the numerator limit, both if all lie inside; repeated until no sector is above its count (with `rebuild_rounds`: one fresh batch per round) |
| `truncate` | none | Kira 3 numerator truncation `l` |
| `stability` | none | `[r, s, d]` enlargement of the +1 stability check |
| `master_check` | `"report"` | or `"grow"`, `"strict"` |
| `settle_on_expected` | false | stop growing once every class has its expected count |
| `order` | `"lines-rank-dots"` | or `"lines-dots-rank"`, `"numeric"` |
| `slot_priority` | `"top"` | or `"natural"` |
| `tubes` | none | `{"min_rank":..,"halo":..,"subsector_halo":..}` (staircase seeding only) |
| `lp_gate` | true | Lee-Pomeransky gate per sector |
| `workers` | 1 | threads; results do not depend on them |
| `seed` | engine default | seed of the modular sample |
| `max_primes`, `ff_bunch`, `ff_seed` | engine defaults | finite-field lane |
| `certificate_prime` | `2^63 - 25` | a prime outside the reconstruction primes (which descend from `2^62`); a reconstruction or verification prime of the solution fails the certificate |
| `exact_certificate` | false | also certify exactly over Q(free parameter); can be expensive |
| `checkpoint_dir` | none | save the modular phase (session codec, closed target list) and log finite-field probes; a rerun of the same request resumes. The checkpoint is bound to the family, the router and every field that determines the modular phase |
| `limits` | no caps | opt-in `max_rows`, `max_columns`, `max_u_nnz`, `max_l_entries`, `max_selected`, `max_bytes` |
| `modular_only` | false | stop after the modular phase |
| `rebuild_rounds` | false | rebuild the modular system from all seeds in ONE bottom-up batch at every seeding round after the first (growth and closure rounds) instead of inserting the new seeds on top of the old U. Same masters, pivots and rules; much less fill-in for derivative closures (4L one-mass propagator quotient: elimination 3,866 s -> 1,892 s, identical masters, rules and pivot hash) |
| `report_supports` | false | write `supports.jsonl` to `out_dir`: one line per demanded integral with the masters of its reduced row at the first modular sample. Same-level links between non-nested sectors in these supports reveal relation clusters (cluster probes); no reconstruction needed |
| `two_pass` | false | two-pass derivative closure: pass 1 (the targets) gives the masters; pass 2 is a fresh session with `rebuild_rounds` whose targets are the targets plus the derivative seeds `m + e_s` of every pass-1 master, with the pass-1 masters preferred, so the closure is seeded up front in one batch. Needs derivative slots. 4L uncut one-mass propagator family: identical 225 masters and 1,872 rules, 9 h 41 min -> 8 min |
| `two_pass_variants` | false | with `two_pass`: also add the rank-1 numerator variants of the pass-1 masters to pass 2 (the basis can only shrink) |
| `growth_no_inherit` | false | staircase growth stays in the flagged sector's own box: subsectors inherit the un-grown box, and every flagged sector of every level grows in the same round (a lower sector grows when it shows masters at its own dot limit itself). The default passes a grown box down to the whole subsector cone |
| `closure_no_own_box` | false | closure seeding: a demanded integral already inside its sector's seeded region when first demanded (a derivative-closure target of a master not at its sector's limit) gets no own box, so nothing new is seeded or passed down for it. CHANGES THE MASTER SET: a smaller row space can leave reducible integrals as (fake) masters and move a relation cluster's representative; the differential system is the same on a non-minimal basis (4L one-mass propagator family: 350 instead of 347 masters, 73 % fewer seeds, DE exactly equivalent to the 225-master reference). Do not enable it expecting an identical basis |
| `growth_budget_seeds` | none | with `growth_no_inherit` and `rebuild_rounds`: seed budget of the rebuilt batch. Each growth round grows the highest flagged levels only, as many as keep all seeds within the budget (dry run of the next plan); if the top flagged level alone exceeds it the run stops with a rows limit. A grown level pushes its boundary one level down, so the budget sequences growth but does not shrink the final batch |
| `initial_growth` | none | JSON file `[[sector_id, [dots, s]], ..]`: start the staircase growth at this map (Kira ids), e.g. the `growth` of a round state or a predicted end-state box, and eliminate it directly |
| `resume_state` | none | a `round-<n>.json` written under `round_state_dir`: the first modular round is planned with its growth map, not eliminated again, and growth continues from its masters; the next round rebuilds. Needs `rebuild_rounds`, no `lp_gate`, no `expected`; same targets as the interrupted run; exclusive with `initial_growth` and `two_pass` |
| `round_state_dir` | none | write every seeding round's state (`round`, `masters`, `growth`) as `round-<n>.json` here; output only, not part of the checkpoint key |
| `plan_only` | false | plan only: register the targets, plan the first round's seeds and boxes (with `initial_growth`), then `plan_closure_targets`, without generating or eliminating rows; the report's `plan` gives the planned seeds (total, first round, per number of lines) and how many closure targets already lay inside their sector's region; status `plan-only`, exit 0. Sizes a batch in seconds. Not with `two_pass`, `resume_state` or `checkpoint_dir` |
| `plan_closure_targets` | `[]` | with `plan_only`: closure targets added after the first round's boxes exist (as a derivative-closure round adds them) |
| `cut_classes` | `[]` | spanning-set mode (needs `unverified_cuts` and `explicit_points`): one run per cut CLASS (cuts that are images of each other under the automorphism group give one run with `router = "orbit"`; with `"identity"` every cut is its own class) into `out_dir/class-<i>/`, then the merge at every explicit point into `out_dir/explicit-<i>.json`. Before any run the request is refused unless every non-zero sector the targets can reach lies in some region. The merge requires every run whose region contains a master's sector to give the same value (else exit 8); it writes `complete: false`, `spanning: true` and `exactness: "unverified ..."`: the union is the uncut reduction only without relation clusters across the regions, which is not checked (measured counter-examples: T266 key B at 9-line sectors, refused by the overlap check; the massive P3L_NO fixture, a master silently missing). Exclusive with `cut_lines` / `cut_generators`; no derivative closures. Refused on families with a massive line |
| `merge_runs` | `[]` | merge only (needs `unverified_cuts`): the `out_dir`s of earlier cut runs of the same family, router, basis cuts, targets and explicit points; nothing is computed. Refused on families with a massive line |
| `allow_incomplete` | false | with `cut_classes` / `merge_runs`: write the merged table even when some reachable non-zero sectors lie in no region; `spanning: false` and `undetermined_sectors` (their masters' coefficients are unknown, NOT zero) |
| `basis_cuts` | `[]` | with `router = "orbit"`: the cut classes of the spanning set; the router then also uses the census maps that send every basis cut inside a sector to a basis cut of the same class. Runs merged together must have the same basis cuts |
| `unverified_cuts` | false | opt-in for `cut_classes`, `merge_runs` and orbit `cut_lines` / `cut_generators`, which are refused without it: their result is exact only if every region contains whole same-level relation clusters, which is not checked; with it no output says `complete: true`. Families with a massive line (a denominator constant depending on a parameter that is not an external invariant) are refused for these paths even with it. Reduce uncut where possible |
| `explicit_points` | `[]` | explicit sample points after the modular phase (also with `modular_only`): list of `{"prime": p (default 2^61 - 1), "values": {name: "p/q" or an integer}}` giving every family parameter; every `(target, master)` value modulo `p` is written to `out_dir/explicit-<i>.json` (with the region block and `zero_targets`). For comparisons with an oracle at one numeric point (no reconstruction) |
| `explicit_rows` | `"zp"` | how explicit points build the selected rows: `"zp"` (built modulo the prime at the point by the modular pass's row factory: no exact system, no compiled coefficients; T266 (2,3) class run: peak 83.9 -> 49.8 GB) or `"exact"` (exact rows over Q(params) compiled at the point; also checks the row instantiation). Values do not depend on it |
| `explicit_reference` | true | with `explicit_rows = "zp"`: eliminate the rows again with the independent reference elimination (Symbolica's reducer with pivot search) and refuse a disagreement; `false` keeps only the bunch kernel's guards (prescribed pivots, structure, masters). `false` with `"exact"` is refused |
| `release_modular` | true | with `modular_only`: drop the modular system (U, L) before the explicit points; the values do not depend on it |
| `explicit_seeds` | `[]` | explicit seeds (one index list per seed, any sectors) inserted beside the planned boxes before the first modular round; seeds outside the demand's down-closure are skipped and counted. Use the smallest boxes (`kira-box` with `s = 0`, `d = 0`) to let the explicit set dominate |
| `explicit_seeds_file` | none | the same from a file: a JSON array of index lists, or one index list per line |
| `explicit_seeds_asymmetric` | false | explicit seeds need not be closed under their sector's stabiliser (the automorphism-closure check skips their rows): for seed lists ranked or shifted towards a target |
| `symmetry_max_rank` | none | with `router = "orbit"` (and route rows): routes and automorphism rows only for integrals of numerator rank (sum of the negative powers) at most this value; an integral of higher rank in a routed sector stays a column of its own and needs seeds of its own sector (`explicit_seeds`, with `explicit_seeds_asymmetric`), else it stays unreduced. Every row is an exact identity. T266: the automorphism rows of one top-sector integral carry 1,475 terms (0.08 s) at rank 3, 5,283 (0.55 s) at rank 4 and 124,111 (85 s) at rank 7 |
| `automorphism_max_rank` | none | with `router = "orbit"`: automorphism rows only for integrals of numerator rank at most this value; every integral is still routed. Exact (fewer relations). The cheap way to keep symmetry at high rank: on T266 the top sector's automorphism rows are the cost (5,283 terms and 0.55 s per integral at rank 4), the routes are not (146 terms, 0.1 s); `symmetry_max_rank`, which also stops routing, made the elimination fill in (each unrouted boundary integral of a routed sector becomes a column of its own) |
| `elimination` | `"full"` | forward step of the modular elimination: `"full"` (every pivot column of an inserted row substituted: the bottom-up Laporta / Kira pass) or `"lead"` (GPLU, the default before; P4L_NO1 census: 1,525 s / 15.3 GB against 271 s / 4.4 GB with full). Values do not depend on it |
| `route_rows` | true with `census-top`, `census`, `orbit`; false with `identity` | routed integrals stay columns with one route row `J - route(J)` each instead of being expanded in every row (Kira's symmetry equations). Same masters and values |
| `second_sample` | `"replay"` | the selection's second-sample master test: `"replay"` (a second elimination with pivot search) or `"kernel"` (the bunch kernel along the modular pivots over every first-sample candidate: same verdicts, less time and memory; T266 (2,3) class: 363 s instead of 744 s) |
| `growth_inherit` | false | with kira-box `max_growth > 0`: a grown sector's dots pass down to its subsectors (measured on a T266 class: 3.4x more seeds than the own-box growth but 3-4x faster per sample: the un-grown subsectors leave long boundary tails); refused without kira-box growth |
| `growth_excess_only` | false | demand seeding grows only the sectors above their expected (or LP) count, not every sector with a master on its box boundary |

Diagnostics (environment, results do not depend on them): `RUSTRED_SB_DUMP_SEEDS=<path>` writes every seed planned so far (one index list per line, the `explicit_seeds_file` format) after each seeding round, also with `plan_only`; `RUSTRED_SB_PROFILE` prints the input-row length histogram and U by pivot lines; `RUSTRED_SB_DROP_DEPENDENT_L=1` drops the L patterns of dependent rows (never changes a result); `RUSTRED_SB_KERNEL_KEEP_DEAD=1` restores the probe kernel without dead-column pruning.

Progress: with `RUSTRED_SB_PROGRESS` set, the command prints the router start/ready times and, per modular round, the row count after seeding and the master count after selection, to stderr. It also prints the session's stage lines (per seeding round: down-closure, regions and shells per level, seeding check; per batch: generation, checks, elimination, U and L sizes; per round: sector reports, growth, the growth monitor of masters at their own dot limit and flagged sectors by lines) and one line per derivative-closure round. `RUSTRED_CENSUS_PROFILE` prints the stage times of the sector-symmetry census (zero analysis, per-sector support / match / compile, per-class automorphisms). Diagnostics only: results do not depend on them.

Memory: the engine has no memory cap by default. `limits.max_bytes` caps the
engine's structural estimate of the modular system (stored rows and the U and
L entries of the elimination), checked as rows are inserted; it is not a bound
on allocated bytes, and a run also needs working memory for row generation and
the finite-field lane. To bound real memory, run the command under an enforced
limit (for example `systemd-run --user --scope -p MemoryMax=40G rustred
sector-box-reduce ...`) or a watchdog that stops the process tree. A stopped run
resumes from `checkpoint_dir`.

The command dispatches the family arities 3, 6, 10 and 15 (vacuum families,
2-5 loops) and 5, 9, 14 and 20 (propagator families with one external
momentum, 2-5 loops: L(L+3)/2 coordinates). Another arity is
an input error: the engine is compiled once per storage width, so each width
costs build time.

A family in the JSON layout of the campaign driver can be converted with
`tools/sector_box/eta_family_to_toml.py`.

## Reduce with the tangent-field sweep (uncertified)

`tangent-sweep` reduces sums of integrals of one family with the tangent-field
sweep (`rustred::solver::tangent_sweep`, see [tangent_sweep.md](tangent_sweep.md)):
relations that never raise a denominator power, sector by sector. The
coefficients of the integrals are rational in the dimension, the only parameter
of the family; the result is exact coefficients on independent terminals. A
terminal is an integral of low rank that the sweep leaves; a library's tables
take it to its masters (`rustred::propagator::sweep`).

```bash
rustred tangent-sweep --spec SPEC [--mode exact|plan|points|finish|estimate]
        [--prime-index I --first N --count M --points-file FILE] [--points FILE]...
        [--workers N] [--output FILE|-] [--force]
```

Without `--output` (or with `--output -`) the report goes to standard output. An
existing output file is replaced only with `--force`; without it the command stops
before any work (exit 7). So a rerun of a points job with the same `--output` needs
`--force`. `--force` concerns only `--output`: `result.json` next to the spec is
replaced by every finished `exact` or `finish`. The options of points mode are
refused with another mode, and `--points` outside finish mode. These refusals, an
unknown option, a missing `--spec` and a points mode without all four of its
options exit with 4. The paths of `--points-file` and `--points` are taken as
given (a relative one from the current directory); the paths in the spec are
relative to the spec's directory.

Modes (`--mode`):
- `exact` (the default): learn the sectors, choose the terminals, compute the
  values at many dimensions and primes, reconstruct, verify at a fresh prime. Work
  that the work directory holds already is not repeated;
- for a batch system the same in pieces: `plan` (learn and choose), then
  `points --prime-index I --first N --count M --points-file FILE` per job (a range
  of points of one prime, appended to the file; an interrupted range goes on), and
  `finish [--points FILE]...` (merge and reconstruct; one `--points` per extra
  file; the `*.points` files in `<work>/points/` are always read). `finish` also reads every
  `*.points` file in `<work>/points/` by itself; `exact` appends its points to
  `<work>/points/exact.points`. `finish` says which points
  it needs next (`missing`). Prime 0 comes first. While the degrees are not known,
  `finish` asks for max(32, have/4) more points of prime 0, where `have` is the
  number of points of prime 0 that it holds; the range starts at point `have`.
  Once prime 1 says how many points a prime needs, `finish` asks at once for
  primes 1 to 4 (fewer when `max_primes` is smaller), each up to that number.
  After that it asks for the later primes one at a time. `have` counts every point
  of that prime in the files, failed ones included, and the next range starts
  there: a gap in the files (points 0-31 and 64-95, say) is not asked for again,
  so submit contiguous ranges. A point that cannot be used (a refused replay or a
  pole of the demand) is written as `failed`. A later `points` job with the same
  `--points-file` skips it, and `finish` counts it, so it is not computed again
  from that file. In `exact`, the points whose value hit another error are also
  written to `<work>/points/exact.points` as `failed` before the run stops, and
  they are not computed again after the cause is removed. `finish` computes the
  value of the verification itself, at fresh points of a fresh prime: usually one
  value, more when a fresh point fails (it is replaced by another) or when a round
  of the verification fails and another round runs.
  That value is never written to a points file, so every `finish` that reaches the
  reconstruction, and every rerun of `exact`, computes it again, also when all
  points are present. An append cuts the file to its last complete line and appends,
  holding an exclusive lock (`flock`) on `<file>.lock` beside it, so several `points`
  jobs with one `--points-file`, two `exact` runs on one work directory (both append
  to `<work>/points/exact.points`), or a `points` job whose `--points-file` is that
  file, take turns on one host. On a network file system the lock may not hold
  between hosts: give jobs on several hosts their own `--points-file`. `finish`
  writes no points file. A damaged line (an interrupted write) stops every later
  `points`, `exact` or `finish` that reads the file with `<file>: line N is damaged`
  (exit 4) until that line is removed. No value becomes wrong: every line has a
  checksum. The values of a plan use the seed the plan records, not the spec's
  `seed`. `points` and `finish` use the plan of the work directory as it is: a
  plan of version 1 made before all relations among the terminals were found
  (fewer than 32 null rows per sector; its terminals can be dependent) is refused
  there with "plan again", and `plan` or `exact` makes another one in its place.
  That run renames the work directory's `points/` directory to
  `points-outdated-<digest of the old plan>`, which is no longer read (a non-empty
  directory of that name makes the rename fail, and the run stops with exit 4).
  Points files kept elsewhere are not moved: a file of the old plan, given to
  `finish` or reused as the `--points-file` of a `points` job, is refused with
  "the points are of another plan" (exit 4), so jobs of the new plan need new
  files.
  Plans of version 2 are written; those of version 1 are read. Structures of
  format 1 and 2 are read; format 2 is written (see
  [tangent_sweep.md](tangent_sweep.md));
- `estimate`: the rough cost, without any sweep. It was fitted to requests of three
  to five loops between 12 and 2,300 processor seconds, which it meets within a
  factor of 2.5 in both directions on the host of the measurement.

`--workers N` replaces the spec's `workers` for one run (the same spec can run on
hosts with other numbers of cores): it is not a part of the digests, and no result
depends on it. Everything but the modular sweeps runs on the calling thread, so
the command enters the computer algebra from one thread whatever the number of
workers (with `workers` 0, the host's pool, `exact` and `finish` reconstruct in that
pool).

Exit codes: 0 done; 1 a certificate or a verification failed (the report is
still written); 4 invalid request; 8 engine or execution failure; 9 points are
missing (`finish`; `missing` lists the ranges); 2 usage; 3 the spec cannot be
opened (a file that the spec names and that is missing is an invalid request, 4);
7 output I/O.

A points file that is damaged or of another plan is an invalid request (exit 4,
no report).

Stored structures that do not fit are reported as follows. `points`, `finish` and
the value phase of `exact` compute values without learning. There, a refused
replay at a point (a structure of other rule numbers, of another family or of
other fields, or a failed check of the replay) does not stop the run: `points` and
`exact` record the point as failed, and the verification of `finish` tries
another fresh point. Any other error of a value stops the run with status
`certificate-failed` (`points`) or `verification-failed` (`finish`, `exact`) and
exit 1. The message is `a value failed: <error>`, or, in `points`, the error as it
is (`prime P: <error>`) when the fields of the prime could not be prepared.
This includes a structure file that cannot be read (damaged, cut off, of an
unknown version, or with an unknown section that must be understood; the message
names the file) and a missing structure (`no structure of degree N for
<sector>`). In `points`, the batch of points that hit the error is not written (batches
recorded before it stay in the file). In the value phase of
`exact`, the run does not stop at once: points probed at a prime of the
reconstruction whose bunch hit the error are written to
`<work>/points/exact.points` as `failed` (a prime whose fields cannot be
prepared is skipped, and failed points of the fresh-prime verification are not
written). The reconstruction goes on, and only then does the run stop with
`verification-failed`, `a value failed: <error>` and exit 1. Those points are not
computed again from that file, so after fixing the cause (for example, removing
the unreadable structure file), also remove `<work>/points/exact.points` before
running `exact` or `finish` again. In the learning phase of `plan` and `exact`, a structure file that
cannot be read is an invalid request (exit 4, no report); it is not learned
again, so remove the file. See [tangent_sweep.md](tangent_sweep.md),
"Structure files".

Spec (schema `rustred.tangent-sweep-spec.v1`; unknown fields are refused; paths
are relative to the spec's directory):

| field | default | meaning |
|---|---|---|
| `family` | required | `{"slots": {"name", "loops", "slots": [{"line": [..]}, {"isp": [[..], [..]]}]}}`: momenta over `(k_1, .., k_L, q)`, lines `D = momentum^2`, ISPs `left.right`, `q.q = -1`; or `{"project": "family.toml"}` (`rustred.project.toml.v1`) |
| `demand` | required | the demand file |
| `top` | required | lines of the top sector (slots) |
| `cut` | `[]` | cut lines: integrals without one of them are dropped; needs `certificate_points` 0 |
| `terminals` | `"automatic"` | an independent set chosen by the driver, a list of powers, or `{"avoiding": [powers, ..]}`: an independent set without these |
| `raised` | `[]` | sets of terminals (lists of powers); each set is reduced again in a sweep of its own, in boxes with all dotted lines of the set, for more relations among the terminals (the plan adds the terminals of the other sets that the boxes of a set hold) |
| `box_rules`, `relation_rules` | measured | overrides of the margins by number of lines: `{"rank_margin": {"13": 2}, "dot_margin": {"13": 1}}`; the second is for the sweep that finds the relations among the terminals |
| `work` | required | directory of the plan, structures, fields and points |
| `workers` | required | threads; 0 for all, 1 spawns none |
| `batch` | required | points that run side by side |
| `certificate_points` | required | points of the integrand certificate of every value; 0 switches it off |
| `max_primes` | required | primes of the reconstruction at most |
| `seed` | required | random numbers |

Demand (schema `rustred.tangent-sweep-demand.v1`): `label`, `digest` and `sums`,
each with a `label` and `terms`, a list of `[powers, coefficient]` with the
coefficient as a rational function of the dimension. The digest is
`ExactRequest::digest`; it is recomputed, and a demand whose content has another
digest is refused.

Point files (schema `rustred.tangent-sweep-points.v2`) mark the values whose sweeps
were certified; `statistics.certified` of a result counts them over all values,
computed or read from files, so a result in pieces or of a resumed run has
`certified` equal to `values` like one in a single go. Files of version 1 have no
marks and are read as not certified; appending points to one gives it version 2.

Report (schema `rustred.tangent-sweep-report.v1`, `label =
"uncertified-tangent-sweep"`): `status` (`ok`, `missing-points`,
`verification-failed`, `certificate-failed`, `plan-only`, `points`, `estimate`),
the digest of the demand, the digest of the plan, `terminals`, `sums` with
`[numerator, denominator]` per terminal, `missing`, `statistics`. The report of a
finished reduction is also written to `result.json` next to the spec. The label is
fixed and does not change with the certificate: a result is certified when
`statistics.certified` equals `statistics.values`. With the certificate on, the
null rows, which give the relations among the terminals, are checked as well: a
wrong null row stops the value with a certificate failure (see
[tangent_sweep.md](tangent_sweep.md), "What the certificate covers").

`tangent-sweep-data` writes and checks a directory of stored sweep data
(`rustred::propagator::sweep_data`, [tangent_sweep.md](tangent_sweep.md)):

```bash
rustred tangent-sweep-data seal --input basis.json --output DATA/<family>/basis.json
rustred tangent-sweep-data masters --library LIBRARY --basis DATA/<family>/basis.json \
        --output DATA/<family>/masters.json [--rows DIRECTORY] [--workers N] \
        [--memory-gb N] [--trust-identity yes] [--threads N] [--group N] \
        [--replay-memory-gb G] [--replay-points P]
rustred tangent-sweep-data add-result --data DATA --result package/result.json
rustred tangent-sweep-data index --data DATA --library LIBRARY      # or --identity TEXT
rustred tangent-sweep-data verify --data DATA [--library LIBRARY]
rustred tangent-sweep-data digest --library LIBRARY --presentation FAMILY --demand demand.json
```

`seal` reads a basis or rows file, writes every coefficient in lowest terms and
sets its digest; `masters` takes the terminals of a basis through the library's
tables by the terminal step of the sweep (`PLibrary::sweep_terminals`, every
terminal on its own, `--workers` at a time; with `--rows` the rows are kept in
that directory as they are known, so a stopped run goes on and the rows a sweep
kept in the same directory are not computed again; the file of the rows names
the library and presentation; `--memory-gb` is the memory the terminals that run
side by side may expect to need together, four fifths of what the host leaves by
default; `--threads` is the threads of each terminal's request, its forward walk
and its replay modulo primes (1 by default, at most 1024; the rows are the same
for every value, `PTerminalOptions::threads`; from 2 threads on the forward walk
runs the journaled pass (a `--group` request of 2 or more terminals too),
except with `RUSTRED_ORDERED_JOURNAL=off` or
`RUSTRED_ORDERED_FRONTIER_MEMSTATS`: then it runs the pipelined pass, with the
same rows; with `RUSTRED_RESUME_DIR` the journaled walk saves no state inside
the walk but its final state when it has ended (the replay is resumable, the
walk restarts from zero; `RUSTRED_RESUME_SECONDS` and
`RUSTRED_RESUME_STOP_AFTER_PHASE` do not apply to it, one stderr line says so
when they are set), and a request whose resume directory already holds a
state continues on the pipelined pass; `--workers 0` shares the CPUs out among the terminals' requests,
and an explicit `--workers` times `--threads` above the CPUs is said on
stderr); `--replay-memory-gb G` and `--replay-points P`
bound what the replay batches that run at the same time hold: at most `G` GiB
of per-point arrays (one point costs (peak slots + terminal slots +
coefficient window rows) x 8 bytes of the key's trace, the window rows being
the polynomials live at once; the trace and the rest of the
request come on top) and at most `P` points, whatever `--threads` is: the
rounds take fewer primes, the batches are cut narrower (down to 4 points, 8 where the
AVX-512 replay kernels run, there in whole 8-point packets, or the bound) and no more run at once than the bound
allows; schedule only, the
rows are the same (`PTerminalOptions::replay_memory_gb`, `replay_points`;
`ModularCommon::replay_memory_mb`, `replay_points`; the bound acts on the sampled replay
only: exact arithmetic and a polynomial lift that never switches to sampling (128 factors
or fewer) do not use it, the latter says so once on stderr; no bound by default; without the
options the process defaults `RUSTRED_REPLAY_MEMORY_GB=<G>` and `RUSTRED_REPLAY_POINTS=<P>`
apply (0 or empty: no bound; a value that does not parse, e.g. `48G`, is refused:
exit 4 here, an error at the start of every library request), as they do for
every caller of the library that leaves the bound at 0:
`p5l_library reduce-file` / `reduce-files` (which also take `--replay-memory-gb G` and
`--replay-points P` after their positional arguments), vakint and the other
programs, `ModularCommon::replay_bounds`); `--group N` (from 2 on) reduces the terminals N at a time, each group
as ONE request (one forward walk over a random mix of the group, one replay per terminal,
`PLibrary::reduce_channels_per_input`) whose every result, and so every row, is that of the terminal's own
request; a group whose channel replay fails is reduced terminal by terminal (`PTerminalOptions::group`); the replay bound holds for every terminal's replay of a group; a package without a content digest, `p-content.json`, has only its
identity to tell its tables from others, and `--rows` is refused for it unless
`--trust-identity yes` says that its identity changes with its tables); `add-result` files a finished result
under `<family>/results/<first 16 digits of its digest>.json` when its terminals
are those of a basis, or else, written exactly through the relations of the
basis with the fewest terminals that has or drops every terminal of the result
(its statistics then name that basis, `expressed_onto`); `index` writes `INDEX.json`; `verify` opens the data and
checks every file (with `--library`, the rows and families against it);
`digest` prints the digest that the library gives the sums of a demand as keys
of a presentation (`PLibrary::sweep_digest`, under which a stored result is
found). Exit
codes: 0 done; 4 invalid input; 8 engine failure; 2 usage; 3 and 7 input and
output I/O.

## Engine switches (environment)

The forward walk and the replay read these once per process. Unset means the
default. A malformed value (also a value that is not UTF-8) of the switches
listed here and of `RUSTRED_P_RELEASE_PROGRAMS_BY_PHASE`,
`RUSTRED_P_RELEASE_MEMOS_BY_PHASE`, `RUSTRED_P_RELEASE_MEMOS_BY_OWNER`,
`RUSTRED_P_RELEASE_KERNEL_MEMOS`, `RUSTRED_SHARED_VALUES_SPILL`,
`RUSTRED_P_COMPACT_TERMS`, `RUSTRED_P_CACHE_REPORT`
(`0`/`off`/`false`/`1`/`on`/`true`),
`RUSTRED_P_SORTED_MERGE` (those or `map`), `RUSTRED_ORDERED_JOURNAL_WINDOW` (a
number of keys), `RUSTRED_REPLAY_SIMD` (`off`/`0`/`scalar`/`mont`/`avx2`/`avx512`),
`RUSTRED_SAMPLED_KNOWN_DENOMINATOR` (empty/`0`/`1`/`mutate`),
`RUSTRED_P_CACHE_BUDGET_GB` (a number of decimal GB >= 0, `off`/`none`/`auto`)
and `RUSTRED_DICTIONARY_SPILL_BYTES` (a number of bytes, `off`/`false`)
is refused: an
error at the start of every ordered request naming the variable;
`tangent-sweep-data masters` exits 4 before loading the library;
`p5l_library reduce` / `reduce-file` / `reduce-files` exit 2 after loading it,
before any reduction; `rustred p-batch plan` / `run` exit 6 before anything is
read or written; as `RUSTRED_REPLAY_MEMORY_GB` / `RUSTRED_REPLAY_POINTS` are
(also a value of theirs that is not UTF-8). None of
them changes a row, with one qualification: under
`RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1` the rows equal those without it, and do not
depend on the thread count, with probability about 1 - 1e-33 (an interpolation
stopped on a wrong interpolant by chance), and its statistics
(`points_per_prime`, `points_replayed`) can move with the thread count: a gate
for it compares rows, not statistics.

- `RUSTRED_P_ROUTE_STAGED`: `1`/`on`/`true` (default) runs every Route step of a
  key with two or more numerator powers in stages; `0`/`off`/`false` runs the
  one-step transport. The step identity carries `,P_ROUTE_STAGED=on` while staged
  (before `,P_RECIPE_VERSION` on five-loop scopes), so a step cache or a saved
  resume state written by the other setting, or by a binary from before this
  default, is refused (rerun with `=0` to use one written with the one-step
  transport). No state is saved inside a staged Route phase.
- `RUSTRED_ORDERED_JOURNAL_WINDOW_BYTES=<bytes>`: the byte bound of a journaled
  window's closure (0 = none). Default: an eighth of the job's memory, the smallest
  cgroup v2 `memory.max` above the process, else the host's `MemTotal` (also under
  cgroup v1). Under the default bound the closure is work-stealing; under a bound
  set here it steps its keys greatest first.
- `RUSTRED_ORDERED_JOURNAL_CLOSURE_ORDER=ordered|steal`: forces either closure.
- `RUSTRED_REPLAY_PREFETCH=<ops>`: how many ops ahead the replay prefetches its
  rows (default 8, 0 = off).
- `RUSTRED_ORDERED_JOURNAL_WINDOW=<keys>`: the journaled window's key count
  (default the scheduler's `window_keys`, 4,096, at every thread count).
- `RUSTRED_P_CACHE_BUDGET_GB=<GB>|off|auto` (decimal GB): a byte bound on the
  value-neutral memos of a p reduction. DEFAULT in `tangent-sweep-data masters`
  and `p5l_library reduce-file` / `reduce-files`: an eighth of the job's memory
  (the smallest cgroup v2 `memory.max` above the process, else the host's
  `MemTotal`: ~16.8 GB in a 125-GiB job), printed once on stderr; `off` (or
  `none`) turns it off, a number sets it; `auto` asks for that default in a
  process that has none (a library host: no bound unless set). Kernel memos (numerator
  tables, bubble ratios, carpet weights), the live numerator tables and the
  per-thread step memos are swept least recently used at key boundaries down to
  four fifths of the bound; the shared step memo of a multi-thread request takes
  no new entry past a quarter of it, and a sweep that cannot get under the bound
  drops that memo's Insertion entries (which hold tables) and sweeps again. A
  process holds about B + B/4 plus the overshoot between two sweeps (B/4 twice
  when one-thread and multi-thread requests share it); programs, rule bodies,
  prepared weights and the other caches named by the report line are outside
  it. Rows and programs are those of the unbounded run; an evicted entry is
  computed again when needed (time only): an Apply phase whose tables do not
  fit runs slower, but in bounded memory (T270 d0's 9-line apply at 16 GB:
  15 M keys an hour instead of 36 M, resident memory flat at 93-99 GiB where
  it died at 125 GiB without the bound; a heavy L6 key at 6 GB: +4 %). A value
  that is not a number >= 0, `off`, `none` or `auto` (e.g. `16G`, or one that
  is not UTF-8) is refused like a malformed engine switch (next section; since
  batch 5: it used to mean no bound, after a message).
- `RUSTRED_P_CACHE_REPORT=1|on|true`: one line per forward pass with the
  covered bytes, the sweeps, the evictions and re-insertions and what is not
  covered; with `RUSTRED_P_RELEASE_MEMOS_BY_PHASE` on, one line per Apply phase
  end with what it released (and one with what the releases at its owner
  changes gave back, their number and their time). `0`/`off`/`false`, as unset,
  prints none. Any other value (e.g. `yes`, `ON`, ` 1 `, empty) is refused like
  a malformed engine switch (since reg480: it meant no line).
- `RUSTRED_P_PHASE_STATS=1`: one line per phase end (and one every 2^20 popped
  keys) with the scheduler's counters, and at the end of each forward pass the
  process totals of the orbit canonicalisation (keys computed / moved, Apply and
  Route). Off by default: a request at default settings prints no line of the p
  engine (since batch 5; the orbit totals were printed on every request, which
  blocks a process whose piped stderr nobody reads). Still printed by default:
  the replay's progress lines (`RUSTRED_REPLAY_PROGRESS=0` silences them) and,
  when a cache budget is set, its report line at each forward-pass end (so by
  default in `tangent-sweep-data masters` and `p5l_library reduce-file` /
  `reduce-files`, which set the job-memory budget; not in a library host). In
  those command lines also: the one-time notice `rustred cache budget: X GB by
  default ...` at the first read of the budget (at the start of the walk), and
  in `tangent-sweep-data masters`, where the kernel-memo release is on by
  default (one terminal or one group), `rustred kernel memos released at the
  end of the forward pass: ...`. A tool that marks the end of a walk on stderr
  keys on the report line `rustred cache budget: budget ...`, never on the
  notice.
- `RUSTRED_P_RELEASE_MEMOS_BY_PHASE=0|off|false`: turns off the release, at the
  end of each Apply phase, of the step memos' Insertion entries and of every
  kernel-memo entry nothing else holds (on by default where the forward end
  releases kernel memos: a process whose whole run is one terminal or one
  grouped request, or `RUSTRED_P_RELEASE_KERNEL_MEMOS=1`). Skipped while another
  request of the process is in its forward pass on the library ONLY when the
  library has a program budget (`RUSTRED_P_PROGRAM_BUDGET_GB`): without one a
  second request is not seen, and the release (also the one at owner changes
  and at the forward end) drops what that request's walk still uses (computed
  again on use: time, not values). Rows are unchanged.
- `RUSTRED_P_RELEASE_MEMOS_BY_OWNER=0|off|false`: turns off the same release at
  each OWNER change inside an Apply phase (on by default with the release by
  phase): an Apply phase steps its owners one after the other (by node rank) and
  a finished owner's memos are never asked for again, so the running phase's
  numerator tables stay bounded by its largest owner instead of growing to the
  phase end, without the recomputation of a cache budget; what the workers built
  ahead for the next owner is computed again on use. Rows are unchanged.
  Measured (batch 5, 8 threads): what it buys is memory in the WALK, not at the
  process peak (T241 rep A: the walk's high-water 0.4 GiB lower, the typical
  level of its long Apply phases 0.4-1.5 GiB lower; the process peak, in the
  replay, unchanged); what it costs is up to about 1.5 % CPU on a package of
  many owners (p55: +1.5 % user CPU, 40 % more kernel-memo entries computed
  again; nothing measurable on T241 rep A, and nothing at one thread).
- `RUSTRED_P_RELEASE_KERNEL_MEMOS=1|on|true` / `0|off|false`: forces / forbids the
  release of the kernel memos at the forward end (and with it the per-phase
  release above); unset, the process default decides (on for one-terminal
  `tangent-sweep-data` runs).
- `RUSTRED_P_RELEASE_PROGRAMS_BY_PHASE=0|off|false`: turns off the release of
  the lazy programs of dead owners at each phase end (on by default; skipped
  while two or more requests run on the library, and for exact requests). A
  released program is rebuilt from the package's payload files when needed
  again, so replacing those files while a run goes on makes that run fail.
- `RUSTRED_SHARED_VALUES_SPILL=off`: with a trace spill directory
  (`RUSTRED_TRACE_SPILL_DIR`) or a resume directory, the encoded values of the
  shared coefficient table go to a file there by default
  (`shared-dict-<pid>-<n>.bin`, as large as the values the table holds, removed
  with the table; a killed process can leave it, and `dict-*` files, behind);
  `off` keeps them in memory.
- `RUSTRED_DICTIONARY_SPILL_BYTES=<bytes>|off|false` (off by default): with a
  trace spill directory (`RUSTRED_TRACE_SPILL_DIR`) or a resume directory, a new
  entry of the recorder's coefficient dictionary whose heap size exceeds
  `<bytes>` is written to `dict-<pid>-<n>.bin` there (removed with the
  dictionary) and only its 128-bit digest stays in memory; `0` spills every
  entry that has heap bytes (it does NOT mean off). `off`/`false`, as unset,
  keeps every entry in memory. A threaded walk's entries that are the shared
  table's own are never spilled by it (see `RUSTRED_SHARED_VALUES_SPILL`).
  Surrounding spaces are allowed; any other value (e.g. `1G`, `1K`, `-1`, `on`,
  `OFF`, `none`, empty) is refused like a malformed engine switch (since reg480:
  it meant off).
- `RUSTRED_P_SORTED_MERGE=map|0|off|false`: the step result as a B-tree map
  (`map`) or the pair-by-pair B-tree merge (`0`/`off`/`false`) instead of the
  sorted vector (default).
- `RUSTRED_P_COMPACT_TERMS=0|off|false`: keeps the coefficient parts of lazily
  loaded rule bodies (numerators and coefficient denominators, shared per
  chart) in their raw form and evaluates them on the raw path, as before
  2026-12-12. By default (unset, or `1|on|true`) each part a chart shares is
  held ONLY in its compact form (base exponent, slot of the distinct index part
  and `i64` coefficient per monomial, larger coefficients aside: about 16 B per
  monomial against about 66 B raw) and the walk evaluates it from that form;
  the two forms are never both in memory. Readers of a whole coefficient
  outside the walk's evaluation rebuild it from the compact form. A part the
  compact form refuses (an exponent above 255, more than 256 index variables)
  and eagerly prepared tables stay raw. Rows, walk digests and refusals are the
  same in both forms (`0` is the A/B and rollback switch).
- `RUSTRED_P_COMPACT_CENSUS=1` (diagnostics): with `RUSTRED_P_PHASE_STATS=1`,
  one more line per phase end, `rustred compact-terms census: ...`, with the
  live and peak bytes (GB = 1e9 B), parts and monomials of the coefficient parts
  held raw and held compact. Off by default (its counters cost atomic updates
  on every part created and dropped).

## Inspect saved candidate programs

Read trusted native candidate bundles without another generation or coverage
run:

```bash
rustred candidate-inspect --input saved.candidates.rrbin --output inspection.json
rustred candidate-inspect --input saved.candidates.rrbin \
  --options inspection-options.json --output detailed-inspection.json
```

For example, `inspection-options.json` can contain:

```json
{
  "rule_ordinals": [0, 1],
  "include_rhs_coefficients": true,
  "max_output_bytes": 16777216
}
```

Omit `rule_ordinals` to retain every rule. Optional `sectors` is a list of
original-coordinate Boolean masks. Rule ordinals are zero-based within each
selected sector; saved ordering is preserved. Invalid, empty or duplicate
filters fail explicitly. The report states omitted rule/sector/terminal counts.
By default it includes guard expressions and RHS coefficient IDs, but not RHS
coefficient expressions. IDs are local to one payload, never cross-file
algebraic identities. `max_output_bytes` bounds the diagnostic JSON, not import
peak memory; overflow fails instead of silently truncating a successful report.

The same operation is available as
`rustred_app::inspect_generated_candidate_program` in Rust and
`rustred.inspect_candidate_program(bundle_bytes, options_json=...)` in Python
(returning a JSON string). The small Rust example can be built separately with
`cargo build --release --locked -p rustred-app --example inspect_candidate_program`.

Integral coordinates always refer to the original denominators. Saved
`priority_slots` affect ordering, not coordinate labels. Applicability exclusions
are an OR of AND-branches: a rule is excluded if every polynomial in any one
branch vanishes. Ordered candidate cases are not disjoint dispatch cells;
earlier rules, source conditions, denominator poles, zero sectors and terminals
still govern application. Terminal keys are exact saved integers, not a claim
of a minimal basis. Symbolica expression strings here are for diagnosis only;
native binary persistence remains unchanged. No source-replay or closure claim
is established by inspection, and native bundles must be trusted inputs.

## Save candidates, certify independently

Use `family-candidates` when you want the solver's formulas even before global
artifact certification succeeds. It saves an explicitly **uncertified** bundle;
it does not perform original-source replay or prove family closure. A separate
`certify-candidates` invocation reconstructs those formulas and uses the existing
replay, guard, strict-descent, coverage and publication gates without repeating
the search.

```console
rustred family-candidates --input examples/input/three_loop_k6.toml \
  --output k6.rrcandidate --report-output k6.search.toml --n-cores 1
rustred certify-candidates --input k6.rrcandidate \
  --output k6.rribp --report-output k6.certification.toml
rustred campaign inspect --artifact k6.rribp
```

Generation accepts `--input-format`, `--permutation`, and
`--nonpositive-indices` with their existing meanings. Certification alone
accepts `--max-domain-bound-endpoint-cells`,
`--max-predicate-consistency-work`, and `--max-predicate-atoms` as caller-owned
proof budgets. Increasing a budget never certifies an invalid formula.
Generation supports the generic source solver; certification retains the
current unit-mass vacuum publication admission.

To generate only specific nonzero sectors, pass `--selected-sectors` as a
comma-separated list of binary masks, in the **original input-family coordinate
order**. This is independent of `--permutation` and of the mathematical integral
ordering descriptor. For example, generate only the full sector of the supplied
six-coordinate three-loop family:

```console
rustred family-candidates --input examples/input/three_loop_k6.toml \
  --selected-sectors 111111 --n-cores 2 \
  --output selected.rrcandidate --report-output selected.report.toml
```

Without this option, generation still schedules the complete nonzero root
downset. With it, every listed sector must be nonzero and contained in the root
chosen by `--nonpositive-indices`. Empty, repeated, wrong-arity, zero-sector and
out-of-root masks are rejected. The canonical selection is bound into the
checkpoint identity and appears in the generation report as
`generation_scope = "selected-sectors"` and `selected_sectors`.

**Selected generation is intentionally partial.** Completing these jobs neither
certifies family closure nor supplies rules for omitted sectors. Missing nonzero
sectors remain uncovered; the native family-wide zero analysis is retained.
Changing or omitting an explicit selection when resuming a checkpoint is an
error, even if that selection previously listed every nonzero sector. Inspection
returns the root and the actual saved sector inventory. No extra solver or
topology-specific generation path is used.

`--numerical-depth N` controls the signed-L1 search around fully fixed cases
(default `2`). Zero still searches each unresolved initial seed; it can retain
more finite residuals without changing symbolic search, guards or exact rule
checks. It does not claim the retained integrals are independent masters. The
choice is saved in the bundle's versioned solver policy and reported as
`numerical_depth`. It is independent of loop count, workers and exact backend:

```console
rustred family-candidates --input family.toml --numerical-depth 0 \
  --n-cores 6 --output family.rrcandidate --report-output family.report.toml
```

For long campaigns, opt into resumable, native sector checkpoints:

```console
rustred family-candidates --input family.toml --n-cores 6 \
  --checkpoint-dir TMP/my-campaign --output family.rrcandidate
# After interruption, keep every semantic option identical; workers may change.
rustred family-candidates --input family.toml --n-cores 1 \
  --checkpoint-dir TMP/my-campaign --resume --output family.rrcandidate
```

The dedicated directory's parent must exist. Keep the input, final bundle and
report outside it. `--checkpoint-max-bytes N` sets a positive logical disk-payload
budget (default 1 GiB), independent of the unchanged final candidate/algebra
limits; it is not a memory cap. `--resume` and this budget require
`--checkpoint-dir`. Fresh creation requires an empty directory; `--force`
applies only to final outputs, never checkpoint replacement. One process owns
the directory at a time. No checkpoint is removed automatically.

Completed sectors use the existing native candidate format. Resume checks the
same source, family, root, explicit sector selection, ordering, backend and numerical depth, then solves
only missing sectors. Final assembly imports one shard at a time and preserves
original sector/coefficient order; fully saved work resumes without any search.
Malformed committed files cause an error, not silent replacement. Native data
still requires trusted provenance. A saved sector is not a closure certificate.

The optional `[checkpoint]` report gives reused/new sector counts, charged
disk bytes, validation time and assembly time. `solve_us` includes this
attempt's new solves and sector writes, **not** the historical work reused.
`bundle_encoding_us` includes native assembly. Compare solver benchmarks with
checkpointing disabled, or explicitly include this extra I/O boundary.
Checkpointing avoids retaining all completed expanded solutions, but worker
frames, native state and the final global bundle still consume memory. An
output-limit failure preserves the completed files for a later assembly retry.

`--exact-backend sparse` is the unchanged generation default. The opt-in
`sparse-factorized` choice uses Symbolica's native factorized-denominator field
during exact symbolic materialization and the shared numerical-case lift, then
restores ordinary coefficients before rule extraction. `semi-numerical` selects
Symbolica rational reconstruction and retains ordinary exact replay.
The experimental `sparse-target-factorized` choice instead restricts symbolic
GPLU to the harder/target columns and reconstructs the full row using native
factorized arithmetic; the shared numerical-case lift stays full factorized.
It requires source prefixes independent in the harder/target block and reports
a failure rather than silently falling back. All these strategies are
topology/arity generic.
The selected name appears in the report's `exact_backend` field. These choices
retain the same discovery, guards and candidate format; they do not select an
application cache or certify a bundle.

The optional `--max-negative-index-degree N` still fails closed for `N <= 30`;
larger values are input errors. This numerator-only request leaves positive
propagator dots unbounded, and that successor-closed contract is not implemented.
It is never reinterpreted as total excess or replaced by unrestricted
certification.

The certification-only `--max-total-excess-degree D` option, Rust
`CandidateCertificationRequest::with_max_total_excess_degree(D)` builder and
Python `certify_candidates(..., max_total_excess_degree=D)` keyword request
`sum(max(n_i-1,0) + max(-n_i,0)) <= D` at entry. Successful certification
produces native bounded scope and independently checked descendant degrees,
which may exceed `D`; all replay and publication checks remain required. The
option is omitted by default (`None` in Rust/Python), preserving ordinary
certification. `D` is an unsigned 64-bit integer, including zero, with no
degree-30 ceiling. It is independent of resource limits and mutually exclusive
with the numerator-only request. Large accepted arguments do not promise that
proof work fits the chosen resource limits. For example:

```console
rustred certify-candidates --input saved.candidates.rrbin \
  --max-total-excess-degree 2 --output saved.e2.rrbin
rustred campaign inspect --artifact saved.e2.rrbin
```

This certifies saved formulas without rerunning rule generation. See
[the bounded contract](research/rank_bounded_certification.md).

Native binary bundle schema `rustred.generated-candidates.binary.v1` records
`status = "uncertified-candidates"`, not closure. It cannot be passed to
`campaign inspect` or `campaign reduce` as an artifact. The optional separate
generation report (`rustred.family-candidates-output.toml.v1`) records
`preparation_us`, `solve_us`, `bundle_encoding_us`, and `total_us`.
The certification report (`rustred.candidate-certification-output.toml.v2`)
separately records bundle decoding, preparation, native reconstruction,
certification and artifact encoding. These are observational timings, not part
of the bundle or artifact identity, and exclude a later explicit cold reload.
Successful bounded certification reports additionally include optional
`max_total_excess_degree`, `successor_sector_count` and
`max_successor_total_excess_degree` fields; unrestricted reports omit them.
`certify_candidates_with_progress` observes preparation, replay, lowering,
installation and encoding without regenerating rules or changing proof policy.

Both commands default to stdin/stdout and accept `--force` for atomic file
replacement. `--report-output` must differ from the data output stream/path
and the input file. Both destinations are preflighted before expensive work;
bundle/artifact data is written before its report. Certification failure writes
no artifact or success report, while the saved input bundle remains available.

## Generic family solve diagnostic

`rustred family-solve` accepts the same arbitrary Project TOML as `derive`,
lowers it to the topology-neutral core family, and runs the generic sector
solver. It never dispatches on a family name and does not publish a durable
closing artifact; the output is explicitly marked `status = "diagnostic"`.
Sectors can be supplied as comma-separated bit strings, or are enumerated
automatically for families with at most 16 denominators:

```console
rustred family-solve --input examples/input/four_loop_h.toml \
  --input-format toml --sectors 0000000001 --n-cores 4
```

The command remains useful for bounded sector diagnostics separate from
`family-close`'s complete publication gate. Its currently compiled arity
dispatch supports 1 through 16 denominators; an explicit sector manifest
avoids full enumeration but does not lift that implementation limit.

## Quick start

The smallest input is a single Symbolica expression:

```text
I(
  name(tadpole),
  loops(k),
  externals(),
  dimension(d),
  prop(D1,k^2-m2,1)
)
```

Run it from a file or standard input:

```console
rustred derive --input INPUT.symbolica \
  --input-format symbolica --output one_loop.derive.toml --n-cores 4

rustred derive --input-format symbolica < INPUT.symbolica
```

`--n-cores N` is a positive invocation-wide worker-core budget. The current raw
one-family `derive` command uses one private bounded Rayon pool for independent
ordinary IBP rows, then—after an ordinary/LI barrier—independent LI rows and
relation materialization. `--n-cores 1` stays entirely on the coordinator and
is the deterministic serial reference. For `N > 1`, this current command
constructs exactly `N` worker threads; it has no `--max-memory` policy and does
not derive a smaller effective width. Values greater than one require a
Symbolica license. The RustRed-owned scheduler never reads or mutates Rayon's
global pool, and worker count does not enter the semantic output. Vendored
restricted/unlicensed Symbolica
currently initializes its own one-thread global fallback, while the licensed
multicore path does not use it. Integration tests require
byte-identical output for `N=1`, `N=2`, and `N=4`. The separate implemented
`campaign run-waves --n-cores N` option bounds sibling workers within one
atomic K6 wave; it is not a generic multi-topology execution width.

`parameters(d,m2)` is intentionally absent: RustRed infers family scalars after
excluding declared family identifiers, momenta, and propagator IDs. The
optional `parameters(...)` clause is only an advanced strict allowlist. It can
also disambiguate a numerator-only scalar from tensor syntax—for example, in
`c*vec(k,mu)`, an explicit list can identify `c` as scalar without treating the
Lorentz index `mu` as one. The current `derive` command retains numerators as
unprocessed target metadata and therefore does not guess that distinction.

RustRed retains an explicitly declared allowlist and its source order in the
canonical `I(...)` and in `provenance.input_parameters`. Only scalars actually
discovered in dimension, propagators, power shifts, and external Gram values
enter the operational coefficient field. That active subset is sorted in
`family.parameters`, so declaration order and numerator-only extras cannot
change a family fingerprint or specialize a parametric IBP.

## Input modes

All three modes normalize into the same syntax-authenticated DTO and then use
the same affine lowering and parametric relation generator. There is no
topology or loop-count dispatch in this path.

### Raw Symbolica

Select raw mode with `--input-format symbolica`, or let `auto` recognize an
input whose first expression is `I(...)`, `rustred::I(...)`, or Symbolica's
fully explicit `rustred::{}::I(...)` spelling.

The v1 grammar is:

```text
I(
  name(family_name),                 # optional
  loops(k1,k2,...),                  # required, nonempty
  externals(p1,p2,...),              # required, may be empty
  parameters(d,m2,...),              # optional; inferred when absent
  dimension(d),                      # required
  prop(D1, denominator_expression, target_power),
  prop(D2, denominator_expression, target_power),
  ...,
  power_shift(D1, shift_expression), # optional, at most once per propagator
  gram(p1,p1, scalar_expression),    # one upper-triangular entry per pair
  gram(p1,p2, scalar_expression),
  ...,
  numerator(expression)              # optional concrete target metadata
)
```

Clause order is immaterial. Unknown clauses, repeated singleton clauses,
ambiguous patterns, undeclared identifiers, missing Gram entries, noninteger
target powers, and conflicting labels are errors. `prop` rows must form a
complete affine scalar-product basis: for `L` loops and `E` external momenta,
there are exactly `L(L+1)/2 + L E` propagators.

`target_power` and `numerator(...)` describe a concrete validation/reduction
target. `derive` retains them in its output with disposition
`not_processed_by_derive`; they do not specialize the universal IBP rows.

### Hybrid TOML

Hybrid mode embeds the same compact `I(...)` expression and keeps document
metadata outside it:

```toml
schema = "rustred.project.toml.v1"

integral = """
I(
  name(sunset),
  loops(k1,k2),
  externals(),
  dimension(d),
  prop(D1,k1^2-m2,1),
  prop(D2,k2^2-m2,1),
  prop(D3,(k1+k2)^2-m2,1)
)
"""

[metadata]
description = "two-loop massive vacuum family"
campaign = "massive-vacuum-validation"
tags = ["vacuum", "two-loop"]
```

Metadata is a bounded, sorted table whose values are strings or string arrays.
It is reported as provenance but never enters the family or relation
fingerprint. If supplied, `parameters` is a strict declared allowlist, not
metadata: every scalar discovered in a family-defining field must occur in it.
Its complete user-written order is retained in provenance and canonical input,
while only the discovered subset enters the sorted operational coefficient
context.
Consequently, a declared parameter used solely by `numerator(...)` remains
available for later tensor processing without changing derived IBPs.

### Fully explicit compact TOML

The explicit form is useful for generated configurations and tooling while
still accepting concise Symbolica expressions instead of coefficient
matrices:

```toml
schema = "rustred.project.toml.v1"

[family]
name = "sunset"
loop_momenta = ["k1", "k2"]
external_momenta = []
dimension = "d"

[[family.denominators]]
id = "D1"
expression = "k1^2-m2"

[[family.denominators]]
id = "D2"
expression = "k2^2-m2"

[[family.denominators]]
id = "D3"
expression = "(k1+k2)^2-m2"

[kinematics]
external_gram = []

[target]
powers = [1, 1, 1]
numerator = "1"

[metadata]
description = "explicit form of the same family"
```

`power_shift = "..."` is optional on each denominator. For external
kinematics, `external_gram` is a full symmetric matrix of Symbolica strings.
Its mirrored entries must use identical strings after surrounding whitespace
is removed; the sparse form below avoids duplicating off-diagonal entries.
As an alternative, omit the matrix and provide sparse upper-triangular tables:

```toml
[[kinematics.gram]]
left = "p"
right = "p"
value = "s"
```

The explicit and hybrid fields are mutually exclusive. The TOML reader uses
strict schemas and rejects unknown fields rather than silently ignoring a
misspelling.

### Four-loop vacuum input (external family data)

[`examples/input/four_loop_h.toml`](../examples/input/four_loop_h.toml) is a
fully explicit user-supplied four-loop single-scale vacuum family. It has ten
denominator coordinates because a four-loop vacuum has ten independent scalar
products: the first nine rows are the physical H propagators and `D10` is an
auxiliary ISP with target power zero. This is input data, not a RustRed
topology selector or a built-in family. It can be passed directly to the
generic derivation command:

```console
rustred derive --input examples/input/four_loop_h.toml \
  --input-format toml --output four_loop_h.derive.toml --n-cores 4
```

The same file can be generated by tooling or supplied by an application; no
RustRed source change is needed for another routing, mass polynomial, or
loop count (subject to the authenticated family-basis limits). `derive`
produces the complete parametric ordinary/LI source system. Closing-artifact
campaign orchestration is a separate layer and consumes this normalized family
rather than dispatching on the name `four-loop-unit-mass-vacuum-h`.

## Command contract

```text
rustred derive [OPTIONS]

--input <PATH|->          input path or standard input [default: -]
--output <PATH|->         output path or standard output [default: -]
--input-format <FORMAT>   auto, toml, or symbolica [default: auto]
--relations <SELECTION>   all, ordinary, or li [default: all]
--n-cores <COUNT>         maximum worker cores for parallel stages [default: 1]
--force                   atomically replace an existing output file
```

For values above one, `COUNT` may not exceed the logical cores reported as
available to the process, including operating-system/container restrictions.
This prevents an accidental request from creating an unbounded OS-thread
storm; a 100-core request is admitted on a node exposing at least 100 logical
cores.

Successful standard output contains only the complete TOML document.
Diagnostics go to standard error. File output is staged, synchronized, and
installed atomically in the destination directory; without `--force`, an
existing destination is never replaced.

The current command reports these exit-status categories; pre-alpha interfaces
and schemas may still change during the repository reset:

| Status | Category |
|---:|---|
| 0 | success |
| 2 | command usage |
| 3 | input I/O |
| 4 | input schema, grammar, lowering, or resource limit |
| 5 | parametric derivation |
| 6 | output serialization or size policy |
| 7 | output I/O |
| 8 | parallel-execution setup or Symbolica license policy |
| 70 | internal application invariant |

Both input and output have finite byte limits. The output is fully rendered
and checked before any byte is written to stdout, so an error never leaves a
partial machine-readable document.

Before generation, the shared application service checks a topology-independent
worst-case count of raw relation-term additions, capped at 2,000,000 attempts.
Before rendering,
it charges the packed normalized/source Atoms with a conservative canonical
render factor and censuses all exact family and generated-relation rational
polynomials: sparse numerator/denominator terms, dense exponent payload,
integer magnitudes, shifts, and condition sources share the 256 MiB
retained/render budget. These conservative limits are shared application policy
for both the CLI and the existing Python API; lower-level core-library users can
select their own resource policy. `--relations ordinary` does not construct LI rows;
`--relations li` constructs only the authenticated ordinary source rows needed
internally by LiteRed's LI construction and emits only LI rows.

## Output schema

Sector-box reductions (`rustred sector-box-reduce`, or the library API) are exchanged as
`rustred-harness-solution.v1`; see `docs/interfaces.md`, "Sector-box solution
exchange format".

The output schema is `rustred.derive-output.toml.v1`. It includes:

- RustRed and Symbolica producer versions and the canonical expression-format
  identifier;
- detected input mode, canonical normalized `I(...)`, parameter provenance
  including source and operational orders, and external metadata;
- the family fingerprint, exact parameter order, dimension, momentum order,
  and abstract index names;
- typed scalar-product coordinates and every denominator's canonical source,
  normalized expression, constant, and full affine coefficient row;
- the external Gram matrix and all generic-domain nonzero conditions with
  their deterministic `sources` collections;
- generated/emitted row counts;
- every selected relation with a typed row ID, its ordered integer shift
  vectors, canonical Symbolica coefficients, and exceptional nonzero
  conditions.

The equation convention is recorded literally in each document:

```text
sum(term.coefficient * I(n + term.shift) for term in relation.terms) = 0
```

All authoritative expression strings use Symbolica's fully qualified
`AtomCore::to_canonical_string()` representation. They are independent of
symbol registration order and can be parsed back to the same expression.

## Multi-topology campaign planning

The current `derive` command emits raw generic IBP/LI relations for one family;
it does not solve sectors or publish a closed replacement-rule bundle.
`campaign plan` now provides the deliberately smaller roots-only ingress:

```text
rustred campaign plan --input campaign.toml --output campaign.plan.toml
```

The compact v1 container can contain independently named concrete targets
expressed as ordinary Symbolica `I(...)` strings:

```toml
schema = "rustred.campaign-input.toml.v1"

[[roots]]
id = "tadpole-scalar"
integral = """
I(
  name(tadpole),
  loops(k),
  externals(),
  dimension(d),
  prop(D1,k^2-m2,1)
)
"""

[roots.metadata]
purpose = "scalar validation root"
```

Every `integral` value is passed whole to the existing Symbolica input
compiler; the campaign layer does not split strings or define another
expression grammar. Parameter inference, optional `parameters`, target powers,
numerators, and affine-family lowering therefore have exactly the same input
meaning as under `derive`. The roots-only command retains the numerator but
does not tensor-reduce, scalar-lower, or cancel it against propagators.

Generated configurations may instead use the same existing project schema and
fields under a per-root `project` prefix. This cleanly reuses both its hybrid
`integral` and fully explicit `family` forms:

```toml
[[roots]]
id = "generated-root"

[roots.project]
schema = "rustred.project.toml.v1"

[roots.project.family]
name = "tadpole"
loop_momenta = ["k"]
external_momenta = []
dimension = "d"

[[roots.project.family.denominators]]
id = "D1"
expression = "k^2-m2"

[roots.project.target]
powers = [1]
numerator = "1"
```

The root must choose exactly one of `integral` and `project`. Metadata and
parameters belong beside `integral` in compact mode or inside the nested
project in project mode. Root IDs are unique ingress labels. Families with
identical exact representations and identical `(family, declared-power sector,
ordering)` jobs are interned even when they came from different roots or input
modes. The `declared_power_sector` is derived only from the signs of the
declared target powers. It is deliberately not called a target or normalized sector: numerator
lowering or denominator cancellation can change the eventual concrete support.

A one-root raw Symbolica convenience is also available:

```console
rustred campaign plan --input-format symbolica --root-id tadpole \
  < INPUT.symbolica
```

The output schema is `rustred.campaign-plan-output.toml.v1`. It is sorted by
stable mathematical keys, has the same 256 MiB conservative/final output
limit as `derive`, and explicitly reports `status = "ok"` and
`scope = "roots_only"`.

Thus a successful plan authenticates, lowers, deduplicates, and records only
the supplied declarations and their declared-power jobs. It does not normalize
targets, enumerate subsectors, discover dependencies, derive an IBP, claim
masters/closure, or publish replacement rules. It contains no fictional status
records for those unimplemented operations and no dependency counts.
`campaign plan` deliberately rejects `--n-cores` and `--max-memory`: neither
resource controls a roots-only metadata operation. The K6-specific execution
commands below consume their own strict foundry configuration; they do not
consume or upgrade this roots-only plan into a closure claim.

### Physical campaign preflight

The separate topology-free preflight accepts those physical controls today:

```console
rustred campaign preflight \
  --profile PROFILE.toml \
  --n-cores 100 \
  --max-memory 150GiB \
  --output campaign.preflight.toml
```

The profile schema is `rustred.campaign-execution-resource-profile.v1`.
There are deliberately no default byte estimates: it must explicitly provide
an estimator revision, an enclosing memory limit, all fixed components, and
the retained/transient envelope of a one-core minimum runnable task. Byte
strings accept only an unsigned integer followed by the case-sensitive binary
unit `B`, `KiB`, `MiB`, `GiB`, or `TiB`. Unknown TOML fields and arithmetic
overflow are rejected.

Output uses schema
`rustred.campaign-execution-preflight-output.toml.v1`. It reports either a
`ready` width or `paused_for_memory_capacity` with a typed shortfall. Both are
valid preflight outcomes and exit with status 0; invalid arguments exit 2 and
an invalid profile exits 4. Every unsigned output integer is a lossless decimal
string, identified by `unsigned_integer_encoding = "unsigned-decimal-string"`.

This command invokes only the pure width planner. It does not parse a topology,
initialize Symbolica or require a license, consume an accepted plan, construct
a worker pool, hydrate a reducer, or schedule campaign work. The inline test
profiles contain illustrative values, not named-host measurements.

### Bounded K6 foundry execution

Two implemented commands exercise the current K6 foundry without accepting
recurrence algebra from the caller:

```console
rustred campaign run \
  --config CONFIG.toml \
  --output run.report.toml \
  --measurements-output run.measurements.toml

rustred campaign run-waves \
  --config examples/k6_autonomous_campaign.toml \
  --output waves.report.toml \
  --measurements-output waves.measurements.toml \
  --artifact-output waves.rribp \
  --n-cores 4
```

Both commands consume schema `rustred.foundry-campaign-config.toml.v2`.
`mode = "autonomous"` admits no caller-authored hint object: RustRed selects
the proposal ordering, probes, coordinate priority, and itinerary. `mode =
"external-hints-only"` requires a typed `[hints]` object containing only
bounded search metadata. Neither form can encode an imported identity,
recurrence right-hand side, coefficient, source row, support, reduction, or
artifact payload. `campaign run` requires the single-sector fixed-point
itinerary and remains diagnostic-only. `campaign run-waves` requires the
full-rank atomic-wave itinerary and publishes same-rank siblings only as a
complete wave.

The deterministic semantic schemas are
`rustred.foundry-campaign-report.toml.v2` and
`rustred.foundry-wave-campaign-report.toml.v2`. Optional timing sidecars use
`rustred.foundry-campaign-measurements.toml.v1` and
`rustred.foundry-wave-campaign-measurements.toml.v1`; timings never enter the
semantic report. The stderr dashboard is terminal-only by default,
`--no-progress` disables it, and `--color auto|always|never` controls only that
presentation.

A completed process is not necessarily a closed campaign. An incomplete wave
report has `publication = "diagnostic_only"`, `outcome = "incomplete"`,
`artifact_installed = false`, and `durable_artifact_published = false`. It owns
no artifact bytes and does not touch `--artifact-output`; the report instead
contains the blocking wave and detached exact residual diagnostics for every
blocking sibling. Only a fully published wave chain is installed as a K6
artifact, encoded into native bytes, decoded through the cold validation
boundary, replayed, and semantically compared with its re-encoding before artifact bytes become
available. Report, measurement, and artifact destinations must be distinct;
lexical aliases and aliases through existing symlinked parents are rejected
before any write, including with `--force`.

The supplied external-hint and autonomous example configurations are bounded
release inputs, not evidence of K6 closure. Run both from a release build after
each coherent foundry slice and retain their exact residual geometry, resource
stop, and execution time. K6 remains open until both lanes independently pass
the documented closure, replay, reload, and representative-reduction gates.

### Durable closing artifacts

Three fine-grained campaign operations expose the completed `K = 1` and
`K = 3` closing artifacts without introducing topology-name dispatch:

```console
rustred campaign generate \
  --family unit-mass-vacuum-k1 \
  --output one_loop.rr

rustred campaign inspect \
  --artifact one_loop.rr \
  --output one_loop.inspect.toml

rustred campaign reduce \
  --artifact one_loop.rr \
  --powers 3 \
  --output one_loop.I3.toml

rustred campaign generate \
  --family unit-mass-vacuum-k3 \
  --output two_loop_sunset.rr

rustred campaign reduce \
  --artifact two_loop_sunset.rr \
  --powers 2,2,1 \
  --output two_loop_sunset.I221.toml
```

`campaign generate` writes the native binary artifact itself, not a
TOML proxy. The semantic family selectors are `unit-mass-vacuum-k1` and
`unit-mass-vacuum-k3`. There is no preset K6 selector: use the generic
`family-close` command with `examples/input/three_loop_k6.toml` to generate
the closed K6 artifact from its ordinary IBPs. The CLI and Python K6 examples
include fresh-process inspection and canary application.
`campaign inspect` and `campaign reduce` require artifact bytes from a path or
from `--artifact -`; neither substitutes a hidden preset for those bytes. The
`K = 3` cold validation boundary regenerates its registered derivation once
and compares complete program structure and all exact coefficients, including
ordered variable maps, after native state remapping. Ambient Symbolica
registrations can change dump bytes without changing these semantics. Native
Atom/State payloads must come from trusted generators; mathematical validation
does not make the native binary reader a hardened hostile-input parser. No
foundry work or authentication repeats in the reducer hot path. Generation
output uses the existing atomic file installer, so `--force` is required to
replace an existing file. Invalid or truncated bytes are rejected before any
requested TOML output file is created.

The equivalent stream operation is exact binary piping:

```console
rustred campaign generate --family unit-mass-vacuum-k1 \
  | rustred campaign inspect --artifact -
```

Inspection emits schema
`rustred.closing-artifact-inspect-output.toml.v5` after one bounded decode,
authentication, and exact replay. Reduction emits schema
`rustred.closing-artifact-reduce-output.toml.v4`, exact Symbolica-canonical
unit-mass coefficients keyed by master power vectors, and a separate decimal
string `common_mass_squared_power`. For `--powers 3`, the only master is `[1]`,
the coefficient is
`(-6*rustred::{}::d+8+rustred::{}::d^2)*1/8`, and the common-mass-squared
power is `-2`.

For a cold-verified bounded owner, inspection additionally reports
`artifact.total_excess_scope` with `max_entry_total_excess_degree`,
`successor_sector_count` and `max_successor_total_excess_degree`. This is a
summary, not the complete persisted successor map. Existing inspection and
reduction commands consume bounded bytes through their ordinary loader; it
reproves the scope before exposing the owner.

`--max-rule-applications N` is a nonnegative per-call ceiling, defaulting to
and capped at 1,000,000. Durable input is bounded at 256 MiB before decode and
then by the core codec's structural, string, coefficient, arity, and exact-
algebra limits. Successful decoding produces one sealed owner; recursive hot-
path application does not repeat cold authentication.

`family-close`, `campaign inspect` and `campaign reduce` accept three explicit
diagnostic resource controls: `--max-domain-bound-endpoint-cells N`,
`--max-predicate-consistency-work N`, and `--max-predicate-atoms N`. Ordinary
execution does not enforce their historical count templates (8,192 endpoint
cells, 4,194,304 consistency work units, and 32 affine atoms). Supplying any of
these flags enables the diagnostic policy. Zero then remains restrictive.

Boolean coverage uses an explicit depth-first traversal rather than a fixed
256-atom stack ceiling. Native affine consistency retains every exact equation
and rank check; optional finite-axis proofs and cache fallback remain unchanged.
Shared RAM/time resources, checked overflow, allocation failure and native
representation limits remain active regardless of diagnostic policy.

The Rust `SourcePortLimits` and `ArtifactLoadLimits` provide `with_diagnostics()`;
Python's matching optional keywords enable it when explicitly supplied. These
runtime policies never enter artifact bytes or mathematical evidence. Raising
a diagnostic allowance permits more exact work; it never skips a guard or
proof. Reports omit inactive diagnostic fields and encode active limits as decimal
strings so every supported `usize` value is representable in TOML. This is
reported by family-close v5, closing inspect v5, closing reduce v4 and candidate
certification v2. Durable artifact/cache schemas and bindings are unchanged.


The core library contains a host-independent pre-pool effective-width planner,
checked resource values, bounded ordered execution, and the K6-specific
single-sector and atomic-wave foundry drivers. Roots-only family/sector/job
interning is application-owned. The width plan enforces
`M_operational < M_enclosing`, charges the coordinator and every possible
warmed worker plus one minimum runnable task, and returns a typed no-fit pause
without constructing a pool. The roots-only CLI remains separate; the resource
preflight exposes only the pure decision from an explicit profile. Named-host
calibration, task-specific estimator adapters, generic multi-family campaign
execution, and checkpointing remain unimplemented. The
fine-grained artifact commands are separate from roots-only planning and
physical preflight. The generic K6 artifact and through-three-loop Vakint
integration are available. Four-loop public numerical references and pinch
checks pass; see the [numerical acceptance checkpoint](checkpoints/2026-09-19.md#completed-public-numerical-acceptance).
Optional bounded four-loop artifact certification remains unfinished; see the
[bounded certification audit](research/rank30_certification_audit_2026-09-17.md).

`--n-cores` is always a ceiling. The planner derives an effective execution
width `E` with `1 <= E <= --n-cores`. `E=1` denotes inline coordinator
execution without a worker pool; `E>1` denotes `E` worker threads, while the
separate coordinator remains another possible Symbolica workspace owner. The
fixed baseline therefore charges the coordinator plus every possible worker
and any explicitly admitted inner thread. If the inline baseline plus one
minimum runnable task does not fit, preflight returns a typed memory-capacity
pause.

Operators should keep `--max-memory` below physical RAM to preserve headroom
for the OS and opaque Symbolica scratch that its public API cannot census. The
reported width, limits, fixed breakdown, and estimator revision are physical
metadata excluded from mathematical identities. The exact closure boundary,
remaining checkpoint work, and parallel-memory contracts are documented in
the [foundry design](foundry.md); the present K6 commands implement only the
bounded execution and conditional publication surfaces described above.
