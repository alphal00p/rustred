//! Concurrent execution of Ordered phases.
//!
//! The sequential scheduler pops the greatest pending key, applies its
//! checked step and merges the weighted children into the frontier, one key
//! at a time. Concurrent execution reproduces that execution exactly; it only
//! changes which thread computes what, and when.
//!
//! A phase is processed in *windows*. A window takes the greatest
//! `window_keys` pending keys of the phase (threshold `t` = the last of them)
//! and closes them under same-phase descent above `t`: every same-phase child
//! above `t` of a window step is a window key as well. Every key the
//! sequential scheduler would pop before passing `t` is therefore a window key,
//! and every parent of a window key is a window key or was popped earlier.
//! Inside a window:
//!
//! 1. Steps are computed concurrently by the adapter's [`OrderedStepper`],
//!    exploring the closure by work stealing (a finished step spawns the steps
//!    of its new window children). Steps are pure functions of the key, so
//!    computing them early, out of order, or for keys that later cancel
//!    changes nothing; only the steps of keys the sequential scheduler expands
//!    are ever used.
//! 2. The window keys form a DAG (children strictly descend). A key settles
//!    once all of its window parents have settled: it then merges its window
//!    contributions in sequential order (parent pop order, then child order),
//!    which is exactly the sequence of merges the sequential scheduler applies
//!    to that key, and it is expanded at its turn iff its weight is then
//!    nonzero. Independent keys settle concurrently.
//! 3. Contributions to keys outside the window (lower in this phase or in
//!    later phases) and to terminals are merged per destination key (one task
//!    per destination), concurrently across keys and again in sequential order
//!    per key. A destination that receives a large share of the window is
//!    merged by exact prefix sums on several threads (`merge_prefix`), which
//!    reproduces each of its sequential states.
//! 4. A serial scan visits the expanded window keys in pop order and replays,
//!    from the recorded outcome of every merge, what the sequential scheduler
//!    does at each event: pending-frame and coalescing accounting, interning
//!    of the step's guards (first-appearance order), the adapter's step
//!    accounting ([`ConcurrentOrderedKernel::absorb`]), every progress counter
//!    including the peaks, every observation callback, and the first error.
//!
//! Hence the frontier, the terminals, the guard list, all counters and all
//! observations at every window boundary (so at every phase boundary and at
//! the end) equal those of the sequential scheduler, for every thread count
//! and window size. Exact zero erasure is decided on the same sums in the same
//! order. Weight arithmetic needs no commutativity or associativity for this,
//! except the prefix merge, which is used only for associative arithmetic with
//! a canonical representation ([`ConcurrentWeights::CANONICAL_SUMS`]).
//!
//! Products and merges run concurrently only for value arithmetic
//! ([`ConcurrentWeights`]: weights are plain values, nothing is journaled).
//! Arithmetic with a sequential journal (the modular trace recorder, whose
//! slots and coefficient interning follow the event order) keeps the
//! sequential merge loop; its steps are computed ahead by the workers
//! ([`Prefetched`]).
//!
//! Memory: a window holds at most `window_keys` popped weights and the steps
//! of its keys (children and small step coefficients). Products are formed
//! transiently by the thread that merges them, so in-flight arithmetic is at
//! most one product and one sum per worker. The frontier at every window
//! boundary is the sequential one.
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use rayon::prelude::*;
use symbolica::license::LicenseManager;
use crate::resources::ResourceBudget;

use super::{
    Admitted, Frontier, FrontierLayout, FrontierMode, OrderedKernel, OrderedPhaseBoundary,
    OrderedPosition, OrderedStep, OrderedWeights, Pending, RawOutput, Scheduled, StepSource,
    TailRun, admit, check_descent, invariant, replace_monomials,
};
use crate::algebra::Coefficient;
use crate::family::IntegralKey;
use crate::reduction::{ReductionError, ReductionRequest, ReductionStatistics};

/// Execution options of the Ordered scheduler, independent of its weight
/// arithmetic.
///
/// Every setting returns the same terms, the same guards in the same order
/// and the same progress counters and observations; only the wall time and
/// the number of busy cores differ.
///
/// Callers that expose one core budget (Vakint's `n_cores`) pass it both here
/// and to the modular replay pool (`ModularCommon::threads`); the two pools
/// are never busy at the same time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrderedSchedulerOptions {
    /// Worker threads of the scheduler. `1` (the default) is the sequential
    /// scheduler on the calling thread: no pool and no thread is created.
    /// Larger values create one private pool per request; the calling thread
    /// coordinates and applies every sequential effect.
    pub threads: usize,
    /// Upper bound on the frontier keys taken into one concurrent window
    /// (same-phase descendants above the window's lowest key are added). It
    /// bounds the popped weights and the steps held at once.
    pub window_keys: usize,
    /// Evaluate a single-terminal tail of the request by its adjoint (see
    /// `ordered_reduction::tail`): recorded (modular) replays multiply each
    /// weight entering the tail by the complete reduction of its key onto
    /// the tail's terminal instead of propagating it, and a persistent tail
    /// table (attached with a step cache) can close the tail without
    /// expanding it when that provably leaves the guards unchanged. Terms
    /// and nonzero conditions are identical either way. On by default (it
    /// costs nothing without a recorded arithmetic or a tail table); the
    /// environment variable `RUSTRED_ORDERED_ADJOINT_TAIL` overrides it for
    /// every request: `0`/`off`/`false` disables it, `1`/`on`/`true`
    /// enables it (callers without the option wired, e.g. Vakint).
    pub adjoint_tail: bool,
    /// Value-neutral performance profile (M5 batch 2, see
    /// [`OrderedProfile`]); `Auto` lets the adapter choose.
    pub profile: OrderedProfile,
}

/// Value-neutral performance settings of a request (M5 batch 2): the
/// frontier layout and hash, the adjoint tail and the first round of a
/// modular polynomial lift. Terms, conditions and counters are identical
/// under every profile; only time and memory change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OrderedProfile {
    /// The adapter decides: p library requests (`PLibrary::reduce`) run
    /// `P`, every other request runs `Generic`.
    #[default]
    Auto,
    /// The historical settings: classic frontier with SipHash, the adjoint
    /// tail as `adjoint_tail` says, a first modular round of one prime per
    /// thread.
    Generic,
    /// p requests (measured by rr-prof and rr-frontier on the 4L package):
    /// phased packed frontier (keys stored once, later phases unsorted),
    /// Fx frontier hash, adjoint tail OFF (it logged every step: -28..-38 %
    /// peak RSS at 1 thread), a first modular round of 4 primes in one
    /// replay pass (-20 % cycles at 1 thread, -54..-71 % RSS at 16).
    P,
}

/// The settings a request runs with: its profile (with `Auto` resolved by
/// the caller), then the environment overrides
/// `RUSTRED_ORDERED_FRONTIER=classic|compact|phased`,
/// `RUSTRED_ORDERED_FRONTIER_HASH=fx|sip`,
/// `RUSTRED_ORDERED_ADJOINT_TAIL=on|off`, `RUSTRED_MODULAR_POLY_ROUND=n`
/// (`0`/`off`: one prime per thread), `RUSTRED_ORDERED_PIPELINE=on|off`,
/// `RUSTRED_MODULAR_PAR_REPLAY=on|off`, `RUSTRED_ORDERED_PRESTAGE=on|off` and
/// `RUSTRED_ORDERED_HOLLOW=on|off` (rr-par2, on for p requests since M5 batch 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OrderedTuning {
    pub frontier: super::frontier::FrontierMode,
    pub fx_hash: bool,
    pub adjoint_tail: bool,
    pub modular_round: Option<usize>,
    /// rr-par pipelined step source (M5 batch 3: on for p requests).
    pub pipeline: bool,
    /// rr-par parallel modular replay (M5 batch 3: on for p requests).
    pub par_replay: bool,
    /// rr-par2 pre-staged children + shared intern (M5 batch 4: on for p
    /// requests; needs the pipeline).
    pub prestage: bool,
    /// rr-par2 hollow steps (M5 batch 4: on for p requests; needs prestage).
    pub hollow: bool,
    /// fwd-opt: TFORM-style layered forward pass (`RUSTRED_ORDERED_LAYERED`,
    /// default off; recorded arithmetics only).
    pub layered: bool,
}

impl OrderedSchedulerOptions {
    /// `self` with an `Auto` profile resolved to `profile`.
    pub fn resolve_profile(mut self, profile: OrderedProfile) -> Self {
        if self.profile == OrderedProfile::Auto {
            self.profile = profile;
        }
        self
    }

    pub(crate) fn tuning(&self) -> OrderedTuning {
        use super::frontier::FrontierMode;
        let p = self.profile == OrderedProfile::P;
        OrderedTuning {
            frontier: FrontierMode::environment().unwrap_or(if p {
                FrontierMode::Phased
            } else {
                FrontierMode::Classic
            }),
            fx_hash: super::frontier_hash_environment().unwrap_or(p),
            adjoint_tail: super::tail::environment().unwrap_or(self.adjoint_tail && !p),
            modular_round: super::modular_round_environment().unwrap_or(p.then_some(4)),
            pipeline: super::pipeline_environment().unwrap_or(p),
            par_replay: super::par_replay_environment().unwrap_or(p),
            prestage: super::prestage_environment().unwrap_or(p),
            hollow: super::hollow_environment().unwrap_or(p),
            layered: super::layered::environment().unwrap_or(false),
        }
    }
}

impl Default for OrderedSchedulerOptions {
    fn default() -> Self {
        Self {
            threads: 1,
            window_keys: 4096,
            adjoint_tail: true,
            profile: OrderedProfile::Auto,
        }
    }
}

impl OrderedSchedulerOptions {
    /// Default options with `threads` workers.
    pub fn with_threads(threads: usize) -> Self {
        Self {
            threads,
            ..Self::default()
        }
    }

    pub(crate) fn validate(&self) -> Result<(), ReductionError> {
        if self.threads == 0 {
            return Err(execution("ordered scheduler threads must be positive"));
        }
        if self.window_keys == 0 || self.window_keys > u32::MAX as usize / 2 {
            return Err(execution(
                "ordered scheduler window_keys must be positive and below 2^31",
            ));
        }
        // A malformed value of an engine switch is refused at the start of
        // every ordered request (batch-2 review), not run as another setting.
        super::switches::check().map_err(execution)?;
        Ok(())
    }
}

fn execution(detail: impl Into<String>) -> ReductionError {
    ReductionError::OrderedExecution {
        detail: detail.into(),
    }
}

/// `RUSTRED_TEST_ORDERED_THREADS=N` runs every Ordered unit test of a
/// concurrent adapter that uses the default options with `N` scheduler
/// threads and a small window.
#[cfg(test)]
pub(super) fn test_threads_override(scheduler: OrderedSchedulerOptions) -> OrderedSchedulerOptions {
    match std::env::var("RUSTRED_TEST_ORDERED_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
    {
        Some(threads) if scheduler == OrderedSchedulerOptions::default() && threads > 0 => {
            OrderedSchedulerOptions {
                threads,
                window_keys: 3,
                ..Default::default()
            }
        }
        _ => scheduler,
    }
}

/// The weight-independent part of an Ordered adapter, shared by the worker
/// threads of one request.
///
/// `position` and `step` must be pure functions of the key and of the
/// read-only state the stepper borrows: every call for the same key returns
/// the same position, the same children and terminals with the same exact
/// coefficients, the same nonzero conditions and the same account, on any
/// thread and in any order. The scheduler computes steps ahead of time, out
/// of order and for keys that may later cancel; it applies the account of
/// exactly the keys the sequential scheduler expands, in its order.
pub(crate) trait OrderedStepper: Sync {
    type Key: Clone + Ord + Hash + Send + Sync;
    type Priority: Clone + Ord + Send + Sync;
    type Error: From<ReductionError> + Send;
    /// Work and observation records of one detached step.
    type Account: Send;

    fn position(&self, key: &Self::Key) -> Result<OrderedPosition<Self::Priority>, Self::Error>;
    /// The checked step of `key` and its account. The account is returned
    /// for failed steps as well (attempted work is retained).
    fn step(&self, key: &Self::Key)
    -> (Result<OrderedStep<Self::Key>, Self::Error>, Self::Account);
    /// `true` certifies that `child`, emitted by the step of `parent`, lies
    /// in a strictly later phase, so its position is not needed to place it
    /// outside the window. The default certifies nothing.
    fn later_phase(&self, _parent: &Self::Key, _child: &Self::Key) -> bool {
        false
    }

    /// fwd-opt: switch light steps on for the calling (worker) thread: the
    /// adapter may hand singly met children over as `(key, handle)` pairs
    /// ([`Self::take_light`], right after the step on the same thread)
    /// instead of terms. Default: never.
    fn set_light(&self, _on: bool) {}

    /// fwd-opt: the light children of the step this thread computed last,
    /// sorted by key, disjoint from its terms.
    fn take_light(&self) -> Vec<(Self::Key, u64)> {
        Vec::new()
    }

    /// fwd-opt: the coefficient a light handle names.
    fn light_value(&self, _handle: u64) -> Option<Coefficient> {
        None
    }

    /// fwd-opt: the number of one-time setup tasks the steps of this request
    /// will (probably) need (compiled routes, owner programs, orbit groups),
    /// which the pipelined source runs ahead of time on idle workers.
    fn warm_count(&self) -> usize {
        0
    }

    /// fwd-opt: run setup task `index` (`< warm_count()`). Setup is a pure,
    /// once-per-process function of the read-only state (the steps that need
    /// it compute the very same value when they come first), so running it
    /// ahead of time changes no step.
    fn warm(&self, _index: usize) {}

    /// memlow1: called once on every worker when the forward pass of the
    /// request is over (no step of it follows, the replay reads none of it):
    /// the adapter may drop what the calling worker thread holds for steps
    /// (its caches, its handles on shared memos). Default: nothing.
    fn release_worker(&self) {}
}

/// An adapter whose steps can be computed by worker threads.
pub(crate) trait ConcurrentOrderedKernel:
    OrderedKernel<Key: Send + Sync, Priority: Send + Sync, Error: Send>
{
    type Account: Send;
    type Stepper<'s>: OrderedStepper<
            Key = Self::Key,
            Priority = Self::Priority,
            Error = Self::Error,
            Account = Self::Account,
        >
    where
        Self: 's;

    /// rr-par: a stepper that does not borrow the kernel, for computing
    /// steps on the workers while the scheduler keeps using the kernel
    /// (`Pipelined`). Adapters without one name [`NoDetached`].
    type Detached: OrderedStepper<
            Key = Self::Key,
            Priority = Self::Priority,
            Error = Self::Error,
            Account = Self::Account,
        > + Sync;

    /// The shared stepper, or `None` to keep this request sequential.
    fn stepper(&self) -> Option<Self::Stepper<'_>>;

    /// The detached stepper (`None`: the pipelined source is not used).
    fn detached_stepper(&self) -> Option<Self::Detached> {
        None
    }

    /// Apply the account of one detached step exactly where the sequential
    /// scheduler would have performed the step: `request` and `work` are the
    /// scheduler's, as passed to [`OrderedKernel::step`].
    fn absorb(
        &mut self,
        key: &Self::Key,
        account: Self::Account,
        request: &mut ReductionRequest,
        work: &mut ReductionStatistics,
    ) -> Result<(), Self::Error>;
}

/// The detached stepper of an adapter that has none (never constructed).
pub(crate) struct NoDetached<K, P, E, A>(
    std::convert::Infallible,
    std::marker::PhantomData<fn() -> (K, P, E, A)>,
);

impl<K, P, E, A> OrderedStepper for NoDetached<K, P, E, A>
where
    K: Clone + Ord + Hash + Send + Sync,
    P: Clone + Ord + Send + Sync,
    E: From<ReductionError> + Send,
    A: Send,
{
    type Key = K;
    type Priority = P;
    type Error = E;
    type Account = A;

    fn position(&self, _: &K) -> Result<OrderedPosition<P>, E> {
        match self.0 {}
    }
    fn step(&self, _: &K) -> (Result<OrderedStep<K>, E>, A) {
        match self.0 {}
    }
}

/// Weight arithmetic whose products and merges are pure functions of their
/// operands. The merges into different keys of one window then run on
/// different threads; each key still receives its contributions in the
/// sequential order.
///
/// Value arithmetic keeps no sequential journal: `begin_step`, `end_step`,
/// `cancel` and `cancel_terminal` of [`OrderedWeights`] must be no-ops, and the
/// detached operations must equal their sequential counterparts.
pub(crate) trait ConcurrentWeights:
    OrderedWeights<Weight: Clone + Send + Sync, Contribution: Send> + Sync
{
    /// An adapter step coefficient, checked once for this arithmetic.
    type Prepared: Send + Sync;

    /// Check one step coefficient (the check of [`OrderedWeights::scale`]).
    fn prepare(&self, coefficient: Coefficient) -> Result<Self::Prepared, ReductionError>;
    /// The step coefficient a prepared one was checked from (for the tail log).
    fn prepared_coefficient(prepared: &Self::Prepared) -> &Coefficient;
    fn scale_prepared(
        &self,
        weight: &Self::Weight,
        coefficient: &Self::Prepared,
    ) -> Result<Self::Contribution, ReductionError>;
    fn insert_detached(
        &self,
        contribution: Self::Contribution,
    ) -> Result<Self::Weight, ReductionError>;
    fn merge_detached(
        &self,
        existing: &mut Self::Weight,
        contribution: Self::Contribution,
    ) -> Result<bool, ReductionError>;
    fn insert_terminal_detached(
        &self,
        contribution: Self::Contribution,
    ) -> Result<Self::Weight, ReductionError>;
    fn merge_terminal_detached(
        &self,
        existing: &mut Self::Weight,
        contribution: Self::Contribution,
    ) -> Result<bool, ReductionError>;

    /// Weight sums are associative and canonical (equal values have equal
    /// representations). The sequential states of one destination can then be
    /// formed from partial sums on several threads (`merge_prefix`).
    const CANONICAL_SUMS: bool = false;
    /// `a + b`, possibly zero. Used only when `CANONICAL_SUMS`.
    fn sum_weights(
        &self,
        _a: &Self::Weight,
        _b: &Self::Weight,
    ) -> Result<Self::Weight, ReductionError> {
        Err(invariant("weight arithmetic has no canonical sums"))
    }
    /// Whether a weight formed by `sum_weights` is zero.
    fn weight_is_zero(&self, _weight: &Self::Weight) -> bool {
        false
    }
}

/// The private worker pool of one request.
pub(super) struct Workers {
    pool: rayon::ThreadPool,
    /// Resource budgets active on the calling thread, installed around every
    /// worker task.
    budget: ResourceBudget,
}

impl Workers {
    pub(super) fn new(threads: usize) -> Result<Self, ReductionError> {
        let allowed = LicenseManager::max_threads(threads);
        if allowed < threads {
            return Err(execution(format!(
                "Symbolica allows {allowed} of the {threads} requested ordered scheduler threads"
            )));
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|ordinal| format!("rustred-ordered-{ordinal}"))
            .build()
            .map_err(|error| execution(format!("ordered scheduler pool: {error}")))?;
        // A caller-local library unlock is not inherited by new threads.
        let allowed = pool
            .broadcast(|_| LicenseManager::max_threads(threads))
            .into_iter()
            .min()
            .unwrap_or(0);
        if allowed < threads {
            return Err(execution(format!(
                "Symbolica allows {allowed} of the {threads} ordered scheduler threads on its workers"
            )));
        }
        Ok(Self {
            pool,
            budget: ResourceBudget::capture_current(),
        })
    }

    /// rr-par: run `op` on the calling thread inside a scope whose spawned
    /// jobs run on the workers (`Pipelined`).
    pub(super) fn in_place_scope<'scope, R>(
        &self,
        op: impl FnOnce(&rayon::Scope<'scope>) -> R,
    ) -> R {
        self.pool.in_place_scope(op)
    }

    /// `f` on every item on the workers. Item costs are very uneven (merges
    /// of exact rational functions), so every item is its own task: a
    /// contiguous range never runs on one thread while the others idle.
    pub(super) fn for_each<T: Send>(&self, items: &mut [T], f: impl Fn(&mut T) + Sync + Send) {
        let budget = &self.budget;
        self.pool.install(|| {
            items
                .par_iter_mut()
                .with_max_len(1)
                .for_each(|item| budget.run_captured(|| f(item)))
        });
    }
}

impl Workers {
    /// fwd-opt: `f(i)` for every `i < n` on the workers (one task per index,
    /// inside the request's resource budgets).
    pub(super) fn for_each_index(&self, n: usize, f: impl Fn(usize) + Sync + Send) {
        let budget = &self.budget;
        self.pool.install(|| {
            (0..n)
                .into_par_iter()
                .with_max_len(1)
                .for_each(|index| budget.run_captured(|| f(index)))
        });
    }

    /// fwd-opt: `f` on the pool (rayon parallel iterators inside it run on
    /// the workers), inside the request's resource budgets.
    pub(super) fn install<R: Send>(&self, f: impl FnOnce() -> R + Send) -> R {
        let budget = &self.budget;
        self.pool.install(|| budget.run_captured(f))
    }

    /// fwd-opt: `f` once on every worker.
    pub(super) fn broadcast(&self, f: impl Fn() + Sync) {
        self.pool.broadcast(|_| f());
    }

    /// par-merge: `f` on the calling thread inside the request's resource
    /// budgets (a helper thread of the journaled pass).
    pub(super) fn captured<R>(&self, f: impl FnOnce() -> R) -> R {
        self.budget.run_captured(f)
    }

    /// fwd-opt: the worker count.
    pub(super) fn threads(&self) -> usize {
        self.pool.current_num_threads()
    }
}

/// fwd-opt (layered mode): one computed step of a window closure.
pub(super) struct ClosureStep<K, P, X, E, A> {
    pub key: K,
    pub position: OrderedPosition<P>,
    pub result: Result<X, E>,
    /// Taken when the scheduler absorbs it.
    pub account: Option<A>,
}

/// fwd-opt (layered mode): the steps of `roots` (the greatest pending keys
/// of their phase, greatest first) and of every same-phase descendant at or
/// above the last root, computed on the workers ([`close_window`]); `detach`
/// converts a step on its worker and reports its same-phase children at or
/// above the threshold. Roots come first, the other keys follow in no
/// particular order. Window statistics as for the pipelined source.
pub(super) fn layered_closure<S, X, F>(
    workers: &Workers,
    stepper: &S,
    roots: Vec<(S::Key, OrderedPosition<S::Priority>)>,
    detach: F,
) -> Vec<ClosureStep<S::Key, S::Priority, X, S::Error, S::Account>>
where
    S: OrderedStepper,
    X: Send,
    F: Fn(
            &S::Key,
            &OrderedPosition<S::Priority>,
            OrderedStep<S::Key>,
            &mut Vec<(S::Key, OrderedPosition<S::Priority>)>,
        ) -> X
        + Sync
        + Send,
{
    layered_closure_bounded(workers, stepper, roots, None, detach)
}

/// memlow2: a stop for a window closure ([`layered_closure_bounded`]): once
/// [`ClosureBound::stop`] is called no new step starts, and the keys that
/// were due (roots not yet started, newly found children) are kept here.
/// `ordered`: the closure steps its keys greatest first
/// ([`close_window_ordered`]), so that few stepped keys lie below the keys it
/// keeps.
pub(super) struct ClosureBound<K, P> {
    stopped: AtomicBool,
    unstepped: Mutex<Vec<(K, OrderedPosition<P>)>>,
    ordered: bool,
}

impl<K, P> ClosureBound<K, P> {
    pub(super) fn new(ordered: bool) -> Self {
        Self {
            stopped: AtomicBool::new(false),
            unstepped: Mutex::new(Vec::new()),
            ordered,
        }
    }

    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }

    pub(super) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    fn keep(&self, key: K, position: OrderedPosition<P>) {
        lock(&self.unstepped).push((key, position));
    }

    /// The keys that were not stepped.
    pub(super) fn into_unstepped(self) -> Vec<(K, OrderedPosition<P>)> {
        self.unstepped
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// [`layered_closure`] that starts no new step once `bound` is stopped (the
/// caller stops it, e.g. at a byte budget): the steps computed are returned
/// and the keys not stepped are in `bound`.
pub(super) fn layered_closure_bounded<S, X, F>(
    workers: &Workers,
    stepper: &S,
    roots: Vec<(S::Key, OrderedPosition<S::Priority>)>,
    bound: Option<&ClosureBound<S::Key, S::Priority>>,
    detach: F,
) -> Vec<ClosureStep<S::Key, S::Priority, X, S::Error, S::Account>>
where
    S: OrderedStepper,
    X: Send,
    F: Fn(
            &S::Key,
            &OrderedPosition<S::Priority>,
            OrderedStep<S::Key>,
            &mut Vec<(S::Key, OrderedPosition<S::Priority>)>,
        ) -> X
        + Sync
        + Send,
{
    let stats = super::parstats::enabled();
    let counters = stats.then(WindowCounters::default);
    let started = stats.then(std::time::Instant::now);
    let detached = close_window(workers, stepper, roots, counters.as_ref(), bound, detach);
    if let (Some(started), Some(counters)) = (started, &counters) {
        use super::parstats::{SOURCE, nanos};
        SOURCE.windows.fetch_add(1, Ordering::Relaxed);
        SOURCE
            .window_nanos
            .fetch_add(nanos(started.elapsed()), Ordering::Relaxed);
        SOURCE
            .computed
            .fetch_add(detached.len() as u64, Ordering::Relaxed);
        SOURCE.step_nanos.fetch_add(
            counters.step_nanos.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }
    detached
        .into_iter()
        .map(|step| ClosureStep {
            key: step.key,
            position: step.position,
            result: step.result,
            account: Some(step.account),
        })
        .collect()
}

/// Window threshold comparison: `true` iff a same-phase key with this
/// position is popped before `threshold` (or is `threshold`).
pub(super) fn at_or_above<K: Ord, P: Ord>(
    position: &OrderedPosition<P>,
    key: &K,
    threshold: &Scheduled<K, P>,
) -> bool {
    position.phase == threshold.phase.0
        && (&position.priority, key) >= (&threshold.priority, &threshold.key)
}

/// One step computed by a worker.
struct Detached<K, P, X, E, A> {
    key: K,
    position: OrderedPosition<P>,
    result: Result<X, E>,
    account: A,
}

/// Compute the steps of `roots` and of every same-phase descendant at or
/// above `threshold` on the workers. `detach` converts a step (on the worker)
/// and reports its same-phase children at or above the threshold. Roots come
/// first, in their given order; the other keys follow in no particular order.
///
/// The closure is explored by work stealing: a finished step immediately
/// spawns the steps of its newly found window children, so chains of
/// same-phase descendants (Apply phases) do not wait for synchronous rounds.
fn close_window<S, X, F>(
    workers: &Workers,
    stepper: &S,
    roots: Vec<(S::Key, OrderedPosition<S::Priority>)>,
    counters: Option<&WindowCounters>,
    bound: Option<&ClosureBound<S::Key, S::Priority>>,
    detach: F,
) -> Vec<Detached<S::Key, S::Priority, X, S::Error, S::Account>>
where
    S: OrderedStepper,
    X: Send,
    F: Fn(
            &S::Key,
            &OrderedPosition<S::Priority>,
            OrderedStep<S::Key>,
            &mut Vec<(S::Key, OrderedPosition<S::Priority>)>,
        ) -> X
        + Sync
        + Send,
{
    if let Some(bound) = bound
        && bound.ordered
    {
        return close_window_ordered(workers, stepper, roots, counters, bound, &detach);
    }
    if roots.len() < inline_window() {
        return close_window_inline(stepper, roots, counters, bound, &detach);
    }
    let closure = Closure {
        stepper,
        detach: &detach,
        seen: {
            let seen: Vec<Mutex<HashSet<S::Key, super::FrontierHash>>> = (0..SEEN_SHARDS)
                .map(|_| Mutex::new(HashSet::with_hasher(super::FrontierHash::Fx)))
                .collect();
            for (key, _) in &roots {
                lock(&seen[seen_shard(key)]).insert(key.clone());
            }
            seen
        },
        discovered: Mutex::new(Vec::new()),
        counters,
        budget: &workers.budget,
        bound,
    };
    let mut rooted: Vec<Option<Detached<S::Key, S::Priority, X, S::Error, S::Account>>> =
        roots.iter().map(|_| None).collect();
    // (`step` returns `None` for a key the stopped bound kept.)
    {
        let closure = &closure;
        workers.pool.install(|| {
            rayon::scope(|scope| {
                for ((key, position), slot) in roots.into_iter().zip(rooted.iter_mut()) {
                    scope.spawn(move |scope| *slot = closure.step(scope, key, position));
                }
            })
        });
    }
    let discovered = closure
        .discovered
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(counters) = counters {
        counters
            .discovered
            .fetch_add(discovered.len() as u64, Ordering::Relaxed);
    }
    // A root is missing only when the bound stopped the closure first.
    rooted.into_iter().flatten().chain(discovered).collect()
}

/// memlow2: a key due in [`close_window_ordered`], ordered as it is popped
/// (greater position first, then greater key; all keys of one closure are of
/// one phase), with its root index.
struct Due<K, P> {
    key: K,
    position: OrderedPosition<P>,
    root: Option<usize>,
}

impl<K: Ord, P: Ord> PartialEq for Due<K, P> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl<K: Ord, P: Ord> Eq for Due<K, P> {}

impl<K: Ord, P: Ord> PartialOrd for Due<K, P> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: Ord, P: Ord> Ord for Due<K, P> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (&self.position.priority, &self.key).cmp(&(&other.position.priority, &other.key))
    }
}

/// memlow2: [`close_window`] under a byte bound, in priority order. Every key
/// that becomes due (a root, a new window child) spawns one task, and a task
/// steps the greatest key due when it runs (a shared heap), so the closure
/// keeps the work-stealing closure's parallelism (no barrier) while it steps
/// its keys greatest first, up to the tasks in flight. A child is below its
/// parent: when the bound stops the closure, the keys it keeps lie below all
/// but a few stepped keys, and the cut (the greatest kept key becomes the
/// window's threshold; stepped keys below it are dropped) drops few prepared
/// steps. Roots come first, in their given order; the other keys follow in
/// no particular order.
fn close_window_ordered<S, X, F>(
    workers: &Workers,
    stepper: &S,
    roots: Vec<(S::Key, OrderedPosition<S::Priority>)>,
    counters: Option<&WindowCounters>,
    bound: &ClosureBound<S::Key, S::Priority>,
    detach: &F,
) -> Vec<Detached<S::Key, S::Priority, X, S::Error, S::Account>>
where
    S: OrderedStepper,
    X: Send,
    F: Fn(
            &S::Key,
            &OrderedPosition<S::Priority>,
            OrderedStep<S::Key>,
            &mut Vec<(S::Key, OrderedPosition<S::Priority>)>,
        ) -> X
        + Sync
        + Send,
{
    let count = roots.len();
    let closure = OrderedClosure {
        stepper,
        detach,
        seen: {
            let seen: Vec<Mutex<HashSet<S::Key, super::FrontierHash>>> = (0..SEEN_SHARDS)
                .map(|_| Mutex::new(HashSet::with_hasher(super::FrontierHash::Fx)))
                .collect();
            for (key, _) in &roots {
                lock(&seen[seen_shard(key)]).insert(key.clone());
            }
            seen
        },
        due: Mutex::new(
            roots
                .into_iter()
                .enumerate()
                .map(|(at, (key, position))| Due {
                    key,
                    position,
                    root: Some(at),
                })
                .collect(),
        ),
        stepped: Mutex::new(Vec::new()),
        counters,
        budget: &workers.budget,
        bound,
    };
    {
        let closure = &closure;
        workers.pool.install(|| {
            rayon::scope(|scope| {
                for _ in 0..count {
                    scope.spawn(move |scope| closure.run(scope));
                }
            })
        });
    }
    for Due { key, position, .. } in closure
        .due
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .into_vec()
    {
        bound.keep(key, position);
    }
    let stepped = closure
        .stepped
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut rooted: Vec<Option<Detached<S::Key, S::Priority, X, S::Error, S::Account>>> =
        (0..count).map(|_| None).collect();
    let mut discovered = Vec::new();
    for (root, detached) in stepped {
        match root {
            Some(at) => rooted[at] = Some(detached),
            None => discovered.push(detached),
        }
    }
    if let Some(counters) = counters {
        counters
            .discovered
            .fetch_add(discovered.len() as u64, Ordering::Relaxed);
    }
    // A root is missing only when the bound stopped the closure first.
    rooted.into_iter().flatten().chain(discovered).collect()
}

/// Shared state of one ordered window closure ([`close_window_ordered`]).
struct OrderedClosure<'a, S: OrderedStepper, X, F> {
    stepper: &'a S,
    detach: &'a F,
    /// The keys stepped or due so far (as [`Closure`]'s).
    seen: Vec<Mutex<HashSet<S::Key, super::FrontierHash>>>,
    /// The keys due, greatest first; one task per key pushed.
    due: Mutex<BinaryHeap<Due<S::Key, S::Priority>>>,
    #[allow(clippy::type_complexity)]
    stepped: Mutex<
        Vec<(
            Option<usize>,
            Detached<S::Key, S::Priority, X, S::Error, S::Account>,
        )>,
    >,
    counters: Option<&'a WindowCounters>,
    budget: &'a ResourceBudget,
    bound: &'a ClosureBound<S::Key, S::Priority>,
}

impl<'a, S, X, F> OrderedClosure<'a, S, X, F>
where
    S: OrderedStepper,
    X: Send,
    F: Fn(
            &S::Key,
            &OrderedPosition<S::Priority>,
            OrderedStep<S::Key>,
            &mut Vec<(S::Key, OrderedPosition<S::Priority>)>,
        ) -> X
        + Sync
        + Send,
{
    /// Step the greatest key due (none once the bound is stopped: the keys
    /// due stay in the heap and are kept); queue its new window children,
    /// one task each.
    fn run<'scope>(&'scope self, scope: &rayon::Scope<'scope>)
    where
        'a: 'scope,
    {
        if self.bound.stopped() {
            return;
        }
        let Some(Due {
            key,
            position,
            root,
        }) = lock(&self.due).pop()
        else {
            return;
        };
        let (detached, found) = self.budget.run_captured(|| {
            crate::prof!(Source);
            let _timer = self
                .counters
                .map(|counters| CpuTimer::new(&counters.step_nanos));
            let (result, account) = self.stepper.step(&key);
            let mut found = Vec::new();
            let result = result.map(|step| (self.detach)(&key, &position, step, &mut found));
            (
                Detached {
                    key,
                    position,
                    result,
                    account,
                },
                found,
            )
        });
        for (child, position) in found {
            if lock(&self.seen[seen_shard(&child)]).insert(child.clone()) {
                lock(&self.due).push(Due {
                    key: child,
                    position,
                    root: None,
                });
                scope.spawn(move |scope| self.run(scope));
            }
        }
        lock(&self.stepped).push((root, detached));
    }
}

/// `RUSTRED_ORDERED_INLINE_WINDOW=n` (rr-par, switch; unset = 0 = off): a
/// window with fewer than `n` roots is closed on the calling thread instead
/// of the workers (`close_window_inline`). Small requests (the many small
/// reductions of a physics expression) then pay no pool dispatch and wake-up
/// per window; the steps are the same pure functions of their keys.
fn inline_window() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("RUSTRED_ORDERED_INLINE_WINDOW")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    })
}

/// `close_window` on the calling thread: the roots in their order, then
/// their same-phase descendants at or above the threshold.
fn close_window_inline<S, X, F>(
    stepper: &S,
    roots: Vec<(S::Key, OrderedPosition<S::Priority>)>,
    counters: Option<&WindowCounters>,
    bound: Option<&ClosureBound<S::Key, S::Priority>>,
    detach: &F,
) -> Vec<Detached<S::Key, S::Priority, X, S::Error, S::Account>>
where
    S: OrderedStepper,
    F: Fn(
        &S::Key,
        &OrderedPosition<S::Priority>,
        OrderedStep<S::Key>,
        &mut Vec<(S::Key, OrderedPosition<S::Priority>)>,
    ) -> X,
{
    let mut seen: HashSet<S::Key> = roots.iter().map(|(key, _)| key.clone()).collect();
    let mut out = Vec::with_capacity(roots.len());
    let mut pending = Vec::new();
    let mut step = |key: S::Key,
                    position: OrderedPosition<S::Priority>,
                    pending: &mut Vec<(S::Key, OrderedPosition<S::Priority>)>| {
        let _timer = counters.map(|counters| CpuTimer::new(&counters.step_nanos));
        let (result, account) = stepper.step(&key);
        let mut found = Vec::new();
        // chunk1: as in `Closure::step`.
        let result = match (result, crate::propagator::chunking::closure_check()) {
            (Ok(step), None) => Ok(detach(&key, &position, step, &mut found)),
            (Ok(_), Some(error)) => Err(S::Error::from(ReductionError::from(error))),
            (Err(error), _) => Err(error),
        };
        for (child, position) in found {
            if seen.insert(child.clone()) {
                pending.push((child, position));
            }
        }
        Detached {
            key,
            position,
            result,
            account,
        }
    };
    for (key, position) in roots {
        if let Some(bound) = bound
            && bound.stopped()
        {
            bound.keep(key, position);
            continue;
        }
        out.push(step(key, position, &mut pending));
    }
    let mut discovered = 0u64;
    while let Some((key, position)) = pending.pop() {
        if let Some(bound) = bound
            && bound.stopped()
        {
            bound.keep(key, position);
            continue;
        }
        discovered += 1;
        out.push(step(key, position, &mut pending));
    }
    if let Some(counters) = counters {
        counters.discovered.fetch_add(discovered, Ordering::Relaxed);
    }
    out
}

/// fwd-opt: shards of a window closure's `seen` set.
const SEEN_SHARDS: usize = 64;

fn seen_shard<K: Hash>(key: &K) -> usize {
    use std::hash::BuildHasher;
    // Middle bits: the shard tables use the low bits and the top seven.
    (super::FrontierHash::Fx.hash_one(key) >> 24) as usize % SEEN_SHARDS
}

/// Shared state of one window closure (`close_window`).
struct Closure<'a, S: OrderedStepper, X, F> {
    stepper: &'a S,
    detach: &'a F,
    /// fwd-opt: the keys stepped so far, in Fx-hashed shards (one lock per
    /// shard instead of one for the whole closure).
    seen: Vec<Mutex<HashSet<S::Key, super::FrontierHash>>>,
    discovered: Mutex<Vec<Detached<S::Key, S::Priority, X, S::Error, S::Account>>>,
    counters: Option<&'a WindowCounters>,
    budget: &'a ResourceBudget,
    /// memlow2: the closure's stop (no new step once stopped).
    bound: Option<&'a ClosureBound<S::Key, S::Priority>>,
}

impl<'a, S, X, F> Closure<'a, S, X, F>
where
    S: OrderedStepper,
    X: Send,
    F: Fn(
            &S::Key,
            &OrderedPosition<S::Priority>,
            OrderedStep<S::Key>,
            &mut Vec<(S::Key, OrderedPosition<S::Priority>)>,
        ) -> X
        + Sync
        + Send,
{
    /// The step of `key`; spawns the steps of its new window children.
    /// `None` (the key kept in the bound) once the bound is stopped.
    fn step<'scope>(
        &'scope self,
        scope: &rayon::Scope<'scope>,
        key: S::Key,
        position: OrderedPosition<S::Priority>,
    ) -> Option<Detached<S::Key, S::Priority, X, S::Error, S::Account>>
    where
        'a: 'scope,
    {
        if let Some(bound) = self.bound
            && bound.stopped()
        {
            bound.keep(key, position);
            return None;
        }
        let (detached, found) = self.budget.run_captured(|| {
            crate::prof!(Source);
            let _timer = self
                .counters
                .map(|counters| CpuTimer::new(&counters.step_nanos));
            let (result, account) = self.stepper.step(&key);
            let mut found = Vec::new();
            // chunk1: a window closure stops spawning under a chunk's memory
            // bound (the step's result becomes the resource error).
            let stopped = crate::propagator::chunking::closure_check();
            let result = match (result, stopped) {
                (Ok(step), None) => Ok((self.detach)(&key, &position, step, &mut found)),
                (Ok(_), Some(error)) => Err(S::Error::from(ReductionError::from(error))),
                (Err(error), _) => Err(error),
            };
            (
                Detached {
                    key,
                    position,
                    result,
                    account,
                },
                found,
            )
        });
        for (child, position) in found {
            if lock(&self.seen[seen_shard(&child)]).insert(child.clone()) {
                scope.spawn(move |scope| {
                    if let Some(step) = self.step(scope, child, position) {
                        lock(&self.discovered).push(step);
                    }
                });
            }
        }
        Some(detached)
    }
}

/// Steps computed ahead by the workers for the sequential scheduler: the
/// window of the greatest pending keys of the phase, closed under same-phase
/// descent above its lowest key. Any key whose step was not computed ahead
/// starts a new window.
pub(super) struct Prefetched<'w, K: ConcurrentOrderedKernel> {
    workers: &'w Workers,
    window_keys: usize,
    steps: HashMap<K::Key, (Result<OrderedStep<K::Key>, K::Error>, K::Account)>,
}

impl<'w, K: ConcurrentOrderedKernel> Prefetched<'w, K> {
    pub(super) fn new(workers: &'w Workers, window_keys: usize) -> Self {
        Self {
            workers,
            window_keys,
            steps: HashMap::new(),
        }
    }

    fn refill<W>(
        &mut self,
        kernel: &K,
        frontier: &Frontier<K::Key, K::Priority, W>,
        node: &Scheduled<K::Key, K::Priority>,
    ) -> Result<(), K::Error> {
        let phase = node.phase.0;
        // Every key computed ahead is either popped or dead by now.
        self.steps.clear();
        let mut roots = vec![(
            node.key.clone(),
            OrderedPosition {
                phase,
                priority: node.priority.clone(),
            },
        )];
        let mut threshold = std::borrow::Cow::Borrowed(node);
        for (scheduled, _) in frontier
            .iter()
            .take_while(|(scheduled, _)| scheduled.phase.0 == phase)
            .take(self.window_keys.saturating_sub(1))
        {
            roots.push((
                scheduled.key.clone(),
                OrderedPosition {
                    phase,
                    priority: scheduled.priority.clone(),
                },
            ));
            threshold = scheduled;
        }
        let stepper = kernel
            .stepper()
            .ok_or_else(|| invariant("concurrent ordered adapter lost its stepper"))?;
        let stats = super::parstats::enabled();
        let counters = stats.then(WindowCounters::default);
        let started = stats.then(std::time::Instant::now);
        let detached = close_window(
            self.workers,
            &stepper,
            roots,
            counters.as_ref(),
            None,
            |parent, _, step, found| {
                for child in step.terms.keys() {
                    if stepper.later_phase(parent, child) {
                        continue;
                    }
                    if let Ok(position) = stepper.position(child)
                        && at_or_above(&position, child, &threshold)
                    {
                        found.push((child.clone(), position));
                    }
                }
                step
            },
        );
        if let (Some(started), Some(counters)) = (started, &counters) {
            use super::parstats::{SOURCE, nanos};
            SOURCE.windows.fetch_add(1, Ordering::Relaxed);
            SOURCE
                .window_nanos
                .fetch_add(nanos(started.elapsed()), Ordering::Relaxed);
            SOURCE
                .computed
                .fetch_add(detached.len() as u64, Ordering::Relaxed);
            SOURCE.step_nanos.fetch_add(
                counters.step_nanos.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
        }
        for step in detached {
            self.steps.insert(step.key, (step.result, step.account));
        }
        Ok(())
    }
}

impl<K: ConcurrentOrderedKernel> StepSource<K> for Prefetched<'_, K> {
    fn step<W>(
        &mut self,
        kernel: &mut K,
        frontier: &Frontier<K::Key, K::Priority, W>,
        node: &Scheduled<K::Key, K::Priority>,
        request: &mut ReductionRequest,
        work: &mut ReductionStatistics,
    ) -> Result<OrderedStep<K::Key>, K::Error> {
        if !self.steps.contains_key(&node.key) {
            self.refill(kernel, frontier, node)?;
        }
        let (result, account) = self
            .steps
            .remove(&node.key)
            .ok_or_else(|| invariant("a prefetched ordered step is missing"))?;
        kernel.absorb(&node.key, account, request, work)?;
        result
    }

    fn threads(&self) -> usize {
        self.workers.pool.current_num_threads()
    }
}

type StepOf<S> = (
    Result<OrderedStep<<S as OrderedStepper>::Key>, <S as OrderedStepper>::Error>,
    <S as OrderedStepper>::Account,
);

type Candidate<S> = (
    <S as OrderedStepper>::Key,
    OrderedPosition<<S as OrderedStepper>::Priority>,
);

/// rr-par2: what the workers prepare per step besides the interning hashes.
#[derive(Clone, Default)]
struct Prep {
    /// Children packed, hashed (Fx) and positioned (`PreChild`).
    children: bool,
    /// Step coefficients interned into the recorder's shared table.
    intern: Option<std::sync::Arc<super::modular::SharedIntern>>,
    /// Interned coefficients freed here, placeholders handed on.
    hollow: bool,
    /// fwd-opt: light steps on the workers (lean prestaging only): singly
    /// met memo children come by handle and get their shared-table id from
    /// the worker's handle cache of this request (`light_request`), without
    /// a coefficient copy, hash or table lookup per edge.
    light: bool,
    light_request: u64,
}

/// Pipelined requests with light steps started in this process (keys the
/// workers' handle caches).
static LIGHT_REQUESTS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// fwd-opt: this worker's shared-memo handles of the current pipelined
    /// request -> (shared-table id, zero, interning hash).
    static LIGHT_IDS: std::cell::RefCell<(u64, HashMap<u64, (u32, bool, u64), super::FrontierHash>)> =
        const { std::cell::RefCell::new((u64::MAX, HashMap::with_hasher(super::FrontierHash::Fx))) };
}

/// `RUSTRED_ORDERED_CROSS_PHASE=on|off` (fwd-opt; default on): speculate
/// the first window of the next phase while the last window of a phase
/// merges (pipelined source, lean prestaging).
fn cross_phase_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| super::switch_environment("RUSTRED_ORDERED_CROSS_PHASE").unwrap_or(true))
}

/// `RUSTRED_ORDERED_WARM=on|off` (fwd-opt; default on): the pipelined
/// source runs the stepper's one-time setup tasks ([`OrderedStepper::warm`])
/// ahead of time on a quarter of the workers.
fn warm_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| super::switch_environment("RUSTRED_ORDERED_WARM").unwrap_or(true))
}

/// fwd-opt: start the setup tasks of `stepper` on `threads / 4` (at least
/// one) workers, in the stepper's order, until all ran or `stop` is set. A
/// step that needs a setup a task is running waits for it, as it would for
/// another step computing it; the values are the same either way.
pub(super) fn warm_ahead<'scope, S: OrderedStepper>(
    scope: &rayon::Scope<'scope>,
    workers: &'scope Workers,
    stepper: &'scope S,
    stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let count = stepper.warm_count();
    if count == 0 || !warm_enabled() {
        return;
    }
    let next = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let tasks = (workers.pool.current_num_threads() / 4).clamp(1, count);
    for _ in 0..tasks {
        let (next, stop) = (std::sync::Arc::clone(&next), std::sync::Arc::clone(stop));
        scope.spawn(move |_| {
            workers.budget.run_captured(|| {
                while !stop.load(Ordering::Relaxed) {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= count {
                        break;
                    }
                    stepper.warm(index);
                }
            });
        });
    }
}

impl<S: OrderedStepper> Drop for Pipelined<'_, '_, S>
where
    S::Key: super::FrontierKey,
{
    fn drop(&mut self) {
        self.warm_stop.store(true, Ordering::Relaxed);
    }
}

/// `RUSTRED_ORDERED_PIPELINED_LIGHT=on|off` (fwd-opt; default on): light
/// steps on the workers of the pipelined source (lean prestaging only).
fn pipelined_light_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| super::switch_environment("RUSTRED_ORDERED_PIPELINED_LIGHT").unwrap_or(true))
}

/// The shared-table id, zero test and interning hash of the coefficient a
/// light handle names (shared-memo handles cached per worker and request).
fn light_id<S: OrderedStepper>(
    stepper: &S,
    table: &super::modular::SharedIntern,
    request: u64,
    handle: u64,
) -> (u32, bool, u64) {
    let resolve = || {
        let coefficient = stepper
            .light_value(handle)
            .expect("a light handle names a memo coefficient");
        let hash = super::modular::coefficient_hash(&coefficient);
        (table.id(&coefficient, hash), coefficient.is_zero(), hash)
    };
    if crate::propagator::engine::light::is_local(handle) {
        // A thread-local memo may be cleared within a request: no cache.
        return resolve();
    }
    LIGHT_IDS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.0 != request {
            cache.0 = request;
            cache.1.clear();
        }
        if let Some(&found) = cache.1.get(&handle) {
            return found;
        }
        let found = resolve();
        cache.1.insert(handle, found);
        found
    })
}

type PrestagedOf<S> = super::Prestaged<
    <S as OrderedStepper>::Key,
    <<S as OrderedStepper>::Key as super::FrontierKey>::Packed,
    <S as OrderedStepper>::Priority,
>;

type StepEntry<S> = (StepOf<S>, Vec<u64>, Option<PrestagedOf<S>>);

/// A window computed by the workers: its steps, its threshold, and the
/// same-phase children of its steps below the threshold (the candidates of
/// the next window).
struct Computed<S: OrderedStepper>
where
    S::Key: super::FrontierKey,
{
    /// Built by the thread that computed the window (not the scheduler).
    steps: HashMap<S::Key, StepEntry<S>, super::FrontierHash>,
    threshold: Scheduled<S::Key, S::Priority>,
    below: Vec<Candidate<S>>,
}

/// The steps of `roots` and of their same-phase descendants at or above
/// `threshold` (`close_window`), with the same-phase children below it.
/// fwd-opt: the lean prestaging of one step with light children (as the
/// lean branch of [`compute_window`], children in the key order of the full
/// step): positions, window/below candidates, packed keys and shared-table
/// ids; light children never materialise their coefficient.
#[allow(clippy::type_complexity)]
fn light_prestage<S: OrderedStepper>(
    stepper: &S,
    table: &super::modular::SharedIntern,
    request: u64,
    parent: &S::Key,
    mut step: OrderedStep<S::Key>,
    found: &mut Vec<Candidate<S>>,
    threshold: &Scheduled<S::Key, S::Priority>,
) -> (
    OrderedStep<S::Key>,
    Vec<Candidate<S>>,
    Vec<u64>,
    Option<PrestagedOf<S>>,
)
where
    S::Key: super::FrontierKey,
{
    use std::hash::BuildHasher;
    let taken = stepper.take_light();
    #[cfg(test)]
    super::light_capture::took(taken.iter().map(|(_, handle)| *handle));
    let mut light = taken.into_iter().peekable();
    let mut materialised = std::mem::take(&mut step.terms).into_iter().peekable();
    let count = materialised.len() + light.len();
    let mut below = Vec::new();
    let mut children = Vec::with_capacity(count);
    let mut ids = Vec::with_capacity(count + step.terminals.len());
    let mut hashes = Vec::with_capacity(count + step.terminals.len());
    loop {
        let take_light = match (materialised.peek(), light.peek()) {
            (None, None) => break,
            (Some(_), None) => false,
            (None, Some(_)) => true,
            (Some((a, _)), Some((b, _))) => b < a,
        };
        let (child, (id, zero, hash)) = if take_light {
            let (child, handle) = light.next().expect("peeked");
            (child, light_id(stepper, table, request, handle))
        } else {
            let (child, coefficient) = materialised.next().expect("peeked");
            let hash = super::modular::coefficient_hash(&coefficient);
            let id = crate::prof_wrap_fine!(Intern, table.id(&coefficient, hash));
            (child, (id, coefficient.is_zero(), hash))
        };
        let later = stepper.later_phase(parent, &child);
        let position = crate::prof_wrap!(Position, stepper.position(&child)).ok();
        if !later && let Some(position) = &position {
            if at_or_above(position, &child, threshold) {
                found.push((child.clone(), position.clone()));
            } else if position.phase == threshold.phase.0 {
                below.push((child.clone(), position.clone()));
            }
        }
        hashes.push(hash);
        ids.push((id, zero));
        let packed = super::FrontierKey::pack(&child);
        let hash = super::FrontierHash::Fx.hash_one(&packed);
        children.push(super::PreChild {
            key: Some(child),
            packed,
            hash,
            position,
        });
    }
    for coefficient in step.terminals.values_mut() {
        let hash = super::modular::coefficient_hash(coefficient);
        hashes.push(hash);
        ids.push((
            crate::prof_wrap_fine!(Intern, table.id(coefficient, hash)),
            coefficient.is_zero(),
        ));
        let hollow = Coefficient {
            numerator: coefficient.numerator.zero(),
            denominator: coefficient.numerator.zero(),
        };
        drop(std::mem::replace(coefficient, hollow));
    }
    let prestaged = super::Prestaged {
        children,
        ids,
        lean: true,
    };
    (step, below, hashes, Some(prestaged))
}

fn compute_window<S: OrderedStepper>(
    workers: &Workers,
    stepper: &S,
    roots: Vec<Candidate<S>>,
    threshold: Scheduled<S::Key, S::Priority>,
    prep: &Prep,
) -> Computed<S>
where
    S::Key: super::FrontierKey,
{
    use std::hash::BuildHasher;
    let stats = super::parstats::enabled();
    let counters = stats.then(WindowCounters::default);
    let started = stats.then(std::time::Instant::now);
    let detached = close_window(
        workers,
        stepper,
        roots,
        counters.as_ref(),
        None,
        |parent, _, mut step, found| {
            crate::prof!(Prestage);
            if prep.light
                && let Some(table) = &prep.intern
            {
                return light_prestage(
                    stepper,
                    table,
                    prep.light_request,
                    parent,
                    step,
                    found,
                    &threshold,
                );
            }
            let mut below = Vec::new();
            let mut positions = Vec::new();
            if prep.children {
                positions.reserve(step.terms.len());
            }
            for child in step.terms.keys() {
                let later = stepper.later_phase(parent, child);
                if later && !prep.children {
                    continue;
                }
                let position = crate::prof_wrap!(Position, stepper.position(child)).ok();
                if !later && let Some(position) = &position {
                    if at_or_above(position, child, &threshold) {
                        found.push((child.clone(), position.clone()));
                    } else if position.phase == threshold.phase.0 {
                        below.push((child.clone(), position.clone()));
                    }
                }
                if prep.children {
                    positions.push(position);
                }
            }
            // The recorder's interning hashes, computed here instead of on
            // the sequential merge (terms in order, then terminals).
            let hashes: Vec<u64> = step
                .terms
                .values()
                .chain(step.terminals.values())
                .map(super::modular::coefficient_hash)
                .collect();
            let ids: Vec<(u32, bool)> = match &prep.intern {
                Some(table) => step
                    .terms
                    .values()
                    .chain(step.terminals.values())
                    .zip(&hashes)
                    .map(|(coefficient, &hash)| {
                        (
                            crate::prof_wrap_fine!(Intern, table.id(coefficient, hash)),
                            coefficient.is_zero(),
                        )
                    })
                    .collect(),
                None => Vec::new(),
            };
            // Lean: the terms move into the prepared children (keys) and the
            // ids (coefficients); the coefficients are freed here.
            let lean = prep.children && prep.hollow && prep.intern.is_some();
            let mut children = Vec::with_capacity(positions.len());
            if lean {
                for ((child, coefficient), position) in
                    std::mem::take(&mut step.terms).into_iter().zip(positions)
                {
                    drop(coefficient);
                    let packed = super::FrontierKey::pack(&child);
                    let hash = super::FrontierHash::Fx.hash_one(&packed);
                    children.push(super::PreChild {
                        key: Some(child),
                        packed,
                        hash,
                        position,
                    });
                }
            } else if prep.children {
                for (child, position) in step.terms.keys().zip(positions) {
                    let packed = super::FrontierKey::pack(child);
                    let hash = super::FrontierHash::Fx.hash_one(&packed);
                    children.push(super::PreChild {
                        key: None,
                        packed,
                        hash,
                        position,
                    });
                }
            }
            if prep.hollow && prep.intern.is_some() {
                // Free the coefficients on the thread that allocated them;
                // the scheduler reads them through `ids` only.
                for coefficient in step.terms.values_mut().chain(step.terminals.values_mut()) {
                    let hollow = Coefficient {
                        numerator: coefficient.numerator.zero(),
                        denominator: coefficient.numerator.zero(),
                    };
                    drop(std::mem::replace(coefficient, hollow));
                }
            }
            let prestaged = (prep.children || prep.intern.is_some()).then_some(super::Prestaged {
                children,
                ids,
                lean,
            });
            (step, below, hashes, prestaged)
        },
    );
    if let (Some(started), Some(counters)) = (started, &counters) {
        use super::parstats::{SOURCE, nanos};
        SOURCE.windows.fetch_add(1, Ordering::Relaxed);
        SOURCE
            .window_nanos
            .fetch_add(nanos(started.elapsed()), Ordering::Relaxed);
        SOURCE
            .computed
            .fetch_add(detached.len() as u64, Ordering::Relaxed);
        SOURCE.step_nanos.fetch_add(
            counters.step_nanos.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }
    let mut below = Vec::new();
    let hasher = if prep.children {
        super::FrontierHash::Fx
    } else {
        super::FrontierHash::Sip(std::hash::RandomState::new())
    };
    let mut steps = HashMap::with_capacity_and_hasher(detached.len(), hasher);
    steps.extend(detached.into_iter().map(|step| {
        let mut hashes = Vec::new();
        let mut prestaged = None;
        let result = step.result.map(|(step, mut children, computed, prepared)| {
            below.append(&mut children);
            hashes = computed;
            prestaged = prepared;
            step
        });
        (step.key, ((result, step.account), hashes, prestaged))
    }));
    Computed {
        steps,
        threshold,
        below,
    }
}

/// The next window from its candidates: the greatest `window_keys` of them
/// (deduplicated), closed under same-phase descent above the last.
fn speculate<S: OrderedStepper>(
    workers: &Workers,
    stepper: &S,
    mut candidates: Vec<Candidate<S>>,
    window_keys: usize,
    prep: &Prep,
) -> Option<Computed<S>>
where
    S::Key: super::FrontierKey,
{
    use rayon::slice::ParallelSliceMut;
    workers.pool.install(|| {
        candidates.par_sort_unstable_by(|a, b| (&b.1.priority, &b.0).cmp(&(&a.1.priority, &a.0)))
    });
    candidates.dedup_by(|a, b| a.0 == b.0);
    candidates.truncate(window_keys);
    let (key, position) = candidates.last()?.clone();
    let threshold = Scheduled {
        phase: std::cmp::Reverse(position.phase),
        priority: position.priority,
        key,
    };
    Some(compute_window(
        workers, stepper, candidates, threshold, prep,
    ))
}

/// Steps computed ahead by the workers for the sequential scheduler, in a
/// pipeline (rr-par): while the scheduler merges and records the steps of
/// one window, the workers compute the next one.
///
/// A window is closed as in [`Prefetched`]. When the scheduler starts on a
/// window with threshold `t`, the next window is speculated from the
/// greatest pending keys of the phase below `t` and the same-phase children
/// below `t` of the window's steps: every key the sequential scheduler can
/// pop after the window is one of those or a descendant of one. The greatest
/// `window_keys` of them, closed under descent above the last (`t'`), hold
/// every key popped between `t` and `t'`; a popped key that is not computed
/// (below `t'`, or a new phase) starts a window synchronously. Steps are pure
/// functions of their key (see the module docs), so this changes only which
/// thread computes a step and when; the scheduler applies exactly the
/// accounts of the keys it expands, in its order.
pub(super) struct Pipelined<'scope, 'p, S: OrderedStepper>
where
    S::Key: super::FrontierKey,
{
    scope: &'p rayon::Scope<'scope>,
    workers: &'scope Workers,
    stepper: &'scope S,
    window_keys: usize,
    /// rr-par2: pre-staging requested (`TailOptions::prestage`).
    prestage: bool,
    /// fwd-opt: tells the setup tasks ([`OrderedStepper::warm`]) to stop
    /// when the source is dropped (the end of the forward pass).
    warm_stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    steps: HashMap<S::Key, StepEntry<S>, super::FrontierHash>,
    /// The hashes of the step returned last.
    hashes: Option<Vec<u64>>,
    /// rr-par2: what the workers prepare, and what they prepared for the
    /// step returned last.
    prep: Prep,
    prestaged: Option<PrestagedOf<S>>,
    /// The phase and the receiver of the window being computed ahead.
    ahead: Option<(usize, std::sync::mpsc::Receiver<Option<Computed<S>>>)>,
}

impl<'scope, 'p, S> Pipelined<'scope, 'p, S>
where
    S: OrderedStepper + Sync,
    S::Key: super::FrontierKey,
    S::Priority: Hash,
{
    pub(super) fn new(
        scope: &'p rayon::Scope<'scope>,
        workers: &'scope Workers,
        stepper: &'scope S,
        window_keys: usize,
        prestage: bool,
    ) -> Self {
        let warm_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        warm_ahead(scope, workers, stepper, &warm_stop);
        Self {
            scope,
            workers,
            stepper,
            window_keys,
            prestage,
            warm_stop,
            steps: HashMap::with_hasher(super::FrontierHash::Fx),
            hashes: None,
            prep: Prep {
                children: prestage,
                intern: None,
                hollow: false,
                light: false,
                light_request: 0,
            },
            prestaged: None,
            ahead: None,
        }
    }

    /// Adopt a computed window and start computing the next one.
    fn adopt<W>(&mut self, computed: Computed<S>, frontier: &Frontier<S::Key, S::Priority, W>) {
        let Computed {
            steps,
            threshold,
            below,
        } = computed;
        // The leftover steps (dead keys) are dropped on the workers.
        let spent = std::mem::replace(&mut self.steps, steps);
        if !spent.is_empty() {
            self.scope.spawn(move |_| drop(spent));
        }
        let phase = threshold.phase.0;
        let mut candidates = below;
        if self.prep.children {
            // rr-par2: the same candidates, without materialising the keys
            // at or above the threshold and without ordering a later phase.
            candidates.extend(frontier.phase_candidates(phase, &threshold, self.window_keys));
        } else {
            candidates.extend(
                frontier
                    .iter()
                    .take_while(|(scheduled, _)| scheduled.phase.0 == phase)
                    .skip_while(|(scheduled, _)| **scheduled >= threshold)
                    .take(self.window_keys)
                    .map(|(scheduled, _)| {
                        (
                            scheduled.key.clone(),
                            OrderedPosition {
                                phase,
                                priority: scheduled.priority.clone(),
                            },
                        )
                    }),
            );
        }
        let mut phase = phase;
        if candidates.is_empty() {
            // fwd-opt: the phase ends with this window; speculate the first
            // window of the next phase (lean prestaging only).
            match self.next_phase_candidates(frontier, phase) {
                Some((next, next_candidates)) => {
                    phase = next;
                    candidates = next_candidates;
                }
                None => return,
            }
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let (workers, stepper, window_keys) = (self.workers, self.stepper, self.window_keys);
        let prep = self.prep.clone();
        self.scope.spawn(move |_| {
            let computed = workers
                .budget
                .run_captured(|| speculate(workers, stepper, candidates, window_keys, &prep));
            let _ = sender.send(computed);
        });
        self.ahead = Some((phase, receiver));
    }

    /// fwd-opt: when the current window ends its phase, the candidates of the
    /// first window of the next phase: the greatest pending keys of the next
    /// phase with pending keys and the children of that phase of the window's
    /// steps (not merged yet; nonzero only). Every key of that phase is one
    /// of those, so its first popped key is among them. Lean prestaging only
    /// (`RUSTRED_ORDERED_CROSS_PHASE=off` disables).
    fn next_phase_candidates<W>(
        &self,
        frontier: &Frontier<S::Key, S::Priority, W>,
        phase: usize,
    ) -> Option<(usize, Vec<Candidate<S>>)> {
        let lean = self.prep.children && self.prep.hollow && self.prep.intern.is_some();
        if !lean || !cross_phase_enabled() {
            return None;
        }
        let mut children: Vec<Candidate<S>> = Vec::new();
        let mut least: Option<usize> = None;
        for (_, _, prestaged) in self.steps.values() {
            let Some(prestaged) = prestaged else {
                continue;
            };
            for (child, &(_, zero)) in prestaged.children.iter().zip(&prestaged.ids) {
                if zero {
                    continue;
                }
                if let (Some(key), Some(position)) = (&child.key, &child.position)
                    && position.phase > phase
                    && least.is_none_or(|least| position.phase <= least)
                {
                    if least != Some(position.phase) {
                        children.clear();
                        least = Some(position.phase);
                    }
                    children.push((key.clone(), position.clone()));
                }
            }
        }
        let pending = frontier.next_phase_top(phase, self.window_keys);
        let next = match (&pending, least) {
            (Some((q, _)), Some(c)) => (*q).min(c),
            (Some((q, _)), None) => *q,
            (None, Some(c)) => c,
            (None, None) => return None,
        };
        let mut candidates = children;
        if least != Some(next) {
            candidates.clear();
        }
        if let Some((q, keys)) = pending
            && q == next
        {
            candidates.extend(keys);
        }
        (!candidates.is_empty()).then_some((next, candidates))
    }

    /// Ensure that the step of `node` is computed.
    fn obtain<W>(
        &mut self,
        frontier: &Frontier<S::Key, S::Priority, W>,
        node: &Scheduled<S::Key, S::Priority>,
    ) {
        if self.steps.contains_key(&node.key) {
            return;
        }
        let stats = super::parstats::enabled();
        if let Some((phase, receiver)) = self.ahead.take()
            && phase == node.phase.0
        {
            let waited = stats.then(std::time::Instant::now);
            let computed = crate::prof_wrap!(Wait, receiver.recv().ok().flatten());
            if let Some(waited) = waited {
                super::parstats::SOURCE
                    .wait_nanos
                    .fetch_add(super::parstats::nanos(waited.elapsed()), Ordering::Relaxed);
            }
            if let Some(computed) = computed {
                let hit = computed.steps.contains_key(&node.key);
                if hit {
                    if stats {
                        super::parstats::SOURCE
                            .speculative_hits
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    self.adopt(computed, frontier);
                    return;
                }
            }
        }
        // A window from the popped key and the greatest pending keys after
        // it, computed now (as `Prefetched::refill`).
        let phase = node.phase.0;
        let mut roots = vec![(
            node.key.clone(),
            OrderedPosition {
                phase,
                priority: node.priority.clone(),
            },
        )];
        let mut threshold = node.clone();
        for (scheduled, _) in frontier
            .iter()
            .take_while(|(scheduled, _)| scheduled.phase.0 == phase)
            .take(self.window_keys.saturating_sub(1))
        {
            roots.push((
                scheduled.key.clone(),
                OrderedPosition {
                    phase,
                    priority: scheduled.priority.clone(),
                },
            ));
            threshold = scheduled.into_owned();
        }
        let computed = compute_window(self.workers, self.stepper, roots, threshold, &self.prep);
        self.adopt(computed, frontier);
    }
}

impl<'scope, 'p, K, S> StepSource<K> for Pipelined<'scope, 'p, S>
where
    K: ConcurrentOrderedKernel,
    S: OrderedStepper<Key = K::Key, Priority = K::Priority, Error = K::Error, Account = K::Account>
        + Sync,
    K::Key: 'scope,
    K::Priority: 'scope,
{
    fn step<W>(
        &mut self,
        kernel: &mut K,
        frontier: &Frontier<K::Key, K::Priority, W>,
        node: &Scheduled<K::Key, K::Priority>,
        request: &mut ReductionRequest,
        work: &mut ReductionStatistics,
    ) -> Result<OrderedStep<K::Key>, K::Error> {
        self.obtain(frontier, node);
        let ((result, account), hashes, prestaged) = self
            .steps
            .remove(&node.key)
            .ok_or_else(|| invariant("a pipelined ordered step is missing"))?;
        kernel.absorb(&node.key, account, request, work)?;
        self.hashes = result.is_ok().then_some(hashes);
        self.prestaged = prestaged.filter(|_| result.is_ok());
        result
    }

    fn take_prestaged(&mut self) -> Option<super::PrestagedFor<K>> {
        self.prestaged.take()
    }

    fn configure_prestage(&mut self, prepacked: bool) {
        self.prep.children = self.prestage && prepacked;
        // fwd-opt: light steps on the workers when every step is prestaged
        // lean (ids only; this pool's threads end with the request).
        let light = self.prep.children
            && self.prep.hollow
            && self.prep.intern.is_some()
            && pipelined_light_enabled();
        if light {
            self.prep.light = true;
            self.prep.light_request = LIGHT_REQUESTS.fetch_add(1, Ordering::Relaxed);
            let stepper = self.stepper;
            self.workers.broadcast(|| stepper.set_light(true));
        }
    }

    fn dispose_prestaged(&mut self, spent: Vec<super::PrestagedFor<K>>) {
        self.scope.spawn(move |_| drop(spent));
    }

    fn attach_intern(&mut self, table: std::sync::Arc<super::modular::SharedIntern>, hollow: bool) {
        self.prep.intern = Some(table);
        self.prep.hollow = hollow;
    }

    fn detach_intern(&mut self) {
        self.prep.intern = None;
    }

    fn threads(&self) -> usize {
        self.workers.pool.current_num_threads()
    }

    fn take_hashes(&mut self) -> Option<Vec<u64>> {
        self.hashes.take()
    }

    /// The scheduler hands its spent step coefficients back: they were
    /// allocated by the workers and are freed there.
    fn disposes(&self) -> bool {
        true
    }

    fn dispose(&mut self, spent: Vec<Coefficient>) {
        self.scope.spawn(move |_| drop(spent));
    }
}

/// The accounting call the sequential scheduler makes before an operation
/// that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Accounted {
    Nothing,
    /// The contribution was counted as emitted (terminal contributions are
    /// counted only once their product is known to be nonzero).
    Emitted,
    Coalescing,
    RetainedFrame,
}

/// What one contribution did to its destination, in sequential order.
#[derive(Debug)]
enum Outcome<E> {
    Merged {
        old: usize,
        new: usize,
    },
    Cancelled {
        old: usize,
    },
    Inserted {
        new: usize,
    },
    /// A zero contribution to an absent key: nothing is stored.
    Dropped,
    Failed {
        error: E,
        accounted: Accounted,
    },
}

fn failed<E: From<ReductionError>>(error: ReductionError, accounted: Accounted) -> Outcome<E> {
    Outcome::Failed {
        error: error.into(),
        accounted,
    }
}

/// Destination of one child contribution of a detached step.
enum Target<P> {
    /// An in-window key (index into the window's nodes).
    Window(u32),
    /// A key outside the window: index of its frontier item, and the
    /// certified position when it was computed during the window's closure.
    /// `later` records the adapter's claim that the key is in a later phase;
    /// it is verified against the key's position when that is known.
    Frontier {
        item: u32,
        position: Option<OrderedPosition<P>>,
        later: bool,
    },
    /// The certified position does not descend from the parent: the
    /// sequential scheduler fails at this contribution.
    Violation(ReductionError),
}

const UNRESOLVED: u32 = u32::MAX;

enum Edge<K, P, C> {
    /// A zero step coefficient, skipped before it is emitted.
    Skip,
    Live {
        key: K,
        coefficient: Result<C, ReductionError>,
        target: Target<P>,
    },
}

struct TerminalEdge<C> {
    key: IntegralKey,
    coefficient: Result<C, ReductionError>,
    item: u32,
}

/// A step prepared for concurrent merges.
struct Expansion<K, P, C> {
    children: Vec<Edge<K, P, C>>,
    terminals: Vec<TerminalEdge<C>>,
    conditions: Vec<Coefficient>,
}

/// The state of a window key once all of its window parents have settled.
struct Settled<W> {
    /// The weight at the key's turn; `Some` iff the sequential scheduler pops
    /// the key.
    weight: Option<W>,
    /// Census of `weight`.
    monomials: Result<usize, ReductionError>,
}

/// One window key. Step failures and accounts are kept beside the nodes,
/// which are shared by the workers.
struct Node<K, P, W, C, E> {
    key: K,
    position: OrderedPosition<P>,
    rank: u32,
    initial: Mutex<Option<W>>,
    /// `None` when the step failed.
    expansion: Option<Expansion<K, P, C>>,
    /// Window parents not yet settled.
    remaining: AtomicU32,
    /// Window contributions received so far: (parent node, edge).
    incoming: Mutex<Vec<(u32, u32)>>,
    settled: OnceLock<Settled<W>>,
    /// Window contributions into the key, in sequential order: (parent node,
    /// edge, outcome).
    outcomes: Mutex<Vec<(u32, u32, Outcome<E>)>>,
}

/// One key outside the window that receives contributions from it.
struct FrontierItem<K, P, W, E> {
    key: K,
    /// Some contribution was certified by the adapter as later-phase.
    later: bool,
    position: Option<OrderedPosition<P>>,
    pending: Option<Pending<P, W>>,
    contributions: Vec<(u32, u32)>,
    outcomes: Vec<Outcome<E>>,
    inserted: bool,
    /// Merge time (window statistics only).
    seconds: f64,
}

struct TerminalItem<W, E> {
    key: IntegralKey,
    existing: Option<W>,
    contributions: Vec<(u32, u32)>,
    outcomes: Vec<Outcome<E>>,
}

type NodeOf<K, A> = Node<
    <K as OrderedKernel>::Key,
    <K as OrderedKernel>::Priority,
    <A as OrderedWeights>::Weight,
    <A as ConcurrentWeights>::Prepared,
    <K as OrderedKernel>::Error,
>;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The settled weight of an expanded parent.
fn parent_weight<K: ConcurrentOrderedKernel, A: ConcurrentWeights>(
    nodes: &[NodeOf<K, A>],
    parent: u32,
) -> &A::Weight {
    nodes[parent as usize]
        .settled
        .get()
        .and_then(|settled| settled.weight.as_ref())
        .expect("only expanded parents contribute")
}

fn edge_of<K: ConcurrentOrderedKernel, A: ConcurrentWeights>(
    nodes: &[NodeOf<K, A>],
    parent: u32,
    edge: u32,
) -> (
    &Result<A::Prepared, ReductionError>,
    &OrderedPosition<K::Priority>,
) {
    let node = &nodes[parent as usize];
    let Some(expansion) = &node.expansion else {
        unreachable!("only expanded parents contribute")
    };
    let Edge::Live { coefficient, .. } = &expansion.children[edge as usize] else {
        unreachable!("skipped edges carry no contribution")
    };
    (coefficient, &node.position)
}

/// Apply one contribution to a frontier key exactly as the sequential
/// scheduler does (`run_inner`), recording what happened.
#[allow(clippy::too_many_arguments)]
fn merge_child<S: OrderedStepper, A: ConcurrentWeights>(
    stepper: &S,
    weights: &A,
    state: &mut Option<Pending<S::Priority, A::Weight>>,
    key: &S::Key,
    position: &mut Option<OrderedPosition<S::Priority>>,
    parent_weight: &A::Weight,
    parent_priority: &S::Priority,
    coefficient: &Result<A::Prepared, ReductionError>,
    phase: usize,
    total_phases: usize,
) -> Outcome<S::Error> {
    match state {
        Some(pending) => {
            if let Err(error) =
                check_descent(&pending.position, phase, parent_priority, total_phases)
            {
                return failed(error, Accounted::Nothing);
            }
            let contribution = match coefficient
                .clone_error()
                .and_then(|coefficient| weights.scale_prepared(parent_weight, coefficient))
            {
                Ok(contribution) => contribution,
                Err(error) => return failed(error, Accounted::Nothing),
            };
            let merged = weights.monomials(&pending.weight).and_then(|old| {
                let zero = weights.merge_detached(&mut pending.weight, contribution)?;
                let new = if zero {
                    0
                } else {
                    weights.monomials(&pending.weight)?
                };
                Ok((old, zero, new))
            });
            match merged {
                Ok((old, true, _)) => {
                    *position = state.take().map(|pending| pending.position);
                    Outcome::Cancelled { old }
                }
                Ok((old, false, new)) => Outcome::Merged { old, new },
                Err(error) => failed(error, Accounted::Coalescing),
            }
        }
        None => {
            let certified = match position.take() {
                Some(certified) => certified,
                None => match stepper.position(key) {
                    Ok(certified) => certified,
                    Err(error) => {
                        return Outcome::Failed {
                            error,
                            accounted: Accounted::Nothing,
                        };
                    }
                },
            };
            if let Err(error) = check_descent(&certified, phase, parent_priority, total_phases) {
                *position = Some(certified);
                return failed(error, Accounted::Nothing);
            }
            let contribution = match coefficient
                .clone_error()
                .and_then(|coefficient| weights.scale_prepared(parent_weight, coefficient))
            {
                Ok(contribution) => contribution,
                Err(error) => {
                    *position = Some(certified);
                    return failed(error, Accounted::Nothing);
                }
            };
            if weights.contribution_is_zero(&contribution) {
                *position = Some(certified);
                return Outcome::Dropped;
            }
            let inserted = weights.insert_detached(contribution).and_then(|weight| {
                let new = weights.monomials(&weight)?;
                Ok((weight, new))
            });
            match inserted {
                Ok((weight, new)) => {
                    *state = Some(Pending {
                        position: certified,
                        weight,
                    });
                    Outcome::Inserted { new }
                }
                Err(error) => {
                    *position = Some(certified);
                    failed(error, Accounted::RetainedFrame)
                }
            }
        }
    }
}

/// Contributions per block of `merge_prefix`.
const PREFIX_BLOCK: usize = 16;

/// Merge the leading contributions of one heavily targeted frontier key on
/// several threads, reproducing its sequential states exactly.
///
/// The sequential states are the prefix sums `P_j = E + x_1 + ... + x_j` of
/// the existing weight `E` and the products `x_i`, merged in sequential
/// order. With associative, canonical sums (`CANONICAL_SUMS`) every `P_j` can
/// be formed as `O_b + L_{b,j}`, where `L_{b,j}` are running sums inside block
/// `b` and `O_b = E + (sums of the earlier blocks)`: the products, the block
/// running sums and the final `P_j` are computed concurrently, the block
/// offsets serially. Each `P_j` equals the sequential state as a value and as
/// a representation, so its zero test and census, hence every outcome, are
/// those of the sequential merge. Chunks of `PREFIX_BLOCK * threads`
/// contributions bound the partial sums held at once.
///
/// Returns the number of contributions merged; the caller merges the rest
/// sequentially (the first contribution that would fail, and everything
/// after an arithmetic error here, is left to the sequential merge, which then
/// reproduces the sequential error).
fn merge_prefix<K, A, S>(
    stepper: &S,
    weights: &A,
    budget: &ResourceBudget,
    nodes: &[NodeOf<K, A>],
    item: &mut FrontierItem<K::Key, K::Priority, A::Weight, K::Error>,
    phase: usize,
    total_phases: usize,
) -> usize
where
    K: ConcurrentOrderedKernel,
    A: ConcurrentWeights,
    S: OrderedStepper<Key = K::Key, Priority = K::Priority, Error = K::Error>,
{
    // The key's certified position (stored, cached, or computed once).
    let position = match (&item.pending, &item.position) {
        (Some(pending), _) => pending.position.clone(),
        (None, Some(position)) => position.clone(),
        (None, None) => match stepper.position(&item.key) {
            Ok(position) => position,
            Err(_) => return 0,
        },
    };
    // Contributions that pass the checks made before any arithmetic.
    let clean = item
        .contributions
        .iter()
        .take_while(|&&(parent, edge)| {
            let (coefficient, parent_position) = edge_of::<K, A>(nodes, parent, edge);
            coefficient.is_ok()
                && check_descent(&position, phase, &parent_position.priority, total_phases).is_ok()
        })
        .count();
    let chunk = PREFIX_BLOCK * rayon::current_num_threads().max(2);
    let mut merged = 0;
    while clean - merged >= 2 * PREFIX_BLOCK {
        let end = clean.min(merged + chunk);
        let Some(states) = prefix_states::<K, A>(
            weights,
            budget,
            nodes,
            &item.contributions[merged..end],
            item.pending.as_ref().map(|pending| &pending.weight),
        ) else {
            break;
        };
        // Outcomes from the zero tests and censuses of the states.
        let mut present = item
            .pending
            .as_ref()
            .map(|pending| weights.monomials(&pending.weight));
        let mut outcomes = Vec::with_capacity(states.census.len());
        for &(zero, monomials) in &states.census {
            outcomes.push(match present {
                Some(Ok(old)) if zero => {
                    present = None;
                    Outcome::Cancelled { old }
                }
                Some(Ok(old)) => {
                    present = Some(Ok(monomials));
                    Outcome::Merged {
                        old,
                        new: monomials,
                    }
                }
                None if !zero => {
                    present = Some(Ok(monomials));
                    Outcome::Inserted { new: monomials }
                }
                // A zero product into an absent key, or a census error:
                // leave this chunk to the sequential merge.
                _ => break,
            });
        }
        if outcomes.len() != states.census.len() {
            break;
        }
        item.inserted |= outcomes
            .iter()
            .any(|outcome| matches!(outcome, Outcome::Inserted { .. }));
        item.outcomes.extend(outcomes);
        item.pending = match present {
            Some(_) => Some(Pending {
                position: position.clone(),
                weight: states.last,
            }),
            None => None,
        };
        item.position = Some(position.clone());
        merged = end;
    }
    #[cfg(test)]
    PREFIX_MERGED.fetch_add(merged, Ordering::Relaxed);
    merged
}

/// Contributions merged by `merge_prefix` (tests only).
#[cfg(test)]
static PREFIX_MERGED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The sequential states of one destination after each contribution.
struct PrefixStates<W> {
    /// Zero test and census of each state.
    census: Vec<(bool, usize)>,
    /// The last state.
    last: W,
}

/// `E + x_1 + ... + x_j` for every contribution `j` of `contributions`, by
/// block running sums (see `merge_prefix`). `None` on any arithmetic error
/// or zero product.
fn prefix_states<K, A>(
    weights: &A,
    budget: &ResourceBudget,
    nodes: &[NodeOf<K, A>],
    contributions: &[(u32, u32)],
    existing: Option<&A::Weight>,
) -> Option<PrefixStates<A::Weight>>
where
    K: ConcurrentOrderedKernel,
    A: ConcurrentWeights,
{
    // Block running sums of the products, concurrently per block.
    let blocks: Vec<Option<Vec<A::Weight>>> = contributions
        .par_chunks(PREFIX_BLOCK)
        .with_max_len(1)
        .map(|block| {
            budget.run_captured(|| {
                let mut running: Vec<A::Weight> = Vec::with_capacity(block.len());
                for &(parent, edge) in block {
                    let (coefficient, _) = edge_of::<K, A>(nodes, parent, edge);
                    let coefficient = coefficient.as_ref().ok()?;
                    let product = weights
                        .scale_prepared(parent_weight::<K, A>(nodes, parent), coefficient)
                        .ok()?;
                    if weights.contribution_is_zero(&product) {
                        return None;
                    }
                    let product = weights.insert_detached(product).ok()?;
                    let sum = match running.last() {
                        Some(previous) => weights.sum_weights(previous, &product).ok()?,
                        None => product,
                    };
                    running.push(sum);
                }
                Some(running)
            })
        })
        .collect();
    let blocks: Vec<Vec<A::Weight>> = blocks.into_iter().collect::<Option<_>>()?;
    // Block offsets, serially: O_0 = E, O_{b+1} = O_b + (block b total).
    let mut offsets: Vec<Option<A::Weight>> = Vec::with_capacity(blocks.len() + 1);
    offsets.push(existing.cloned());
    for block in &blocks {
        let total = block.last()?;
        let next = match offsets.last()? {
            Some(offset) => budget
                .run_captured(|| weights.sum_weights(offset, total))
                .ok()?,
            None => total.clone(),
        };
        offsets.push(Some(next));
    }
    // Every state P = O_b + L_{b,i}, concurrently; a block's last state is
    // the next offset.
    let census: Vec<Option<Vec<(bool, usize)>>> = blocks
        .par_iter()
        .with_max_len(1)
        .enumerate()
        .map(|(b, block)| {
            budget.run_captured(|| {
                let census = |state: &A::Weight| -> Option<(bool, usize)> {
                    if weights.weight_is_zero(state) {
                        Some((true, 0))
                    } else {
                        Some((false, weights.monomials(state).ok()?))
                    }
                };
                let mut out = Vec::with_capacity(block.len());
                for running in &block[..block.len() - 1] {
                    let state = match &offsets[b] {
                        Some(offset) => weights.sum_weights(offset, running).ok()?,
                        None => running.clone(),
                    };
                    out.push(census(&state)?);
                }
                out.push(census(offsets[b + 1].as_ref()?)?);
                Some(out)
            })
        })
        .collect();
    let census = census
        .into_iter()
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    Some(PrefixStates {
        census,
        last: offsets.pop()??,
    })
}

fn merge_terminal<A: ConcurrentWeights, E: From<ReductionError>>(
    weights: &A,
    state: &mut Option<A::Weight>,
    parent_weight: &A::Weight,
    coefficient: &Result<A::Prepared, ReductionError>,
) -> Outcome<E> {
    let contribution = match coefficient
        .clone_error()
        .and_then(|coefficient| weights.scale_prepared(parent_weight, coefficient))
    {
        Ok(contribution) => contribution,
        Err(error) => return failed(error, Accounted::Nothing),
    };
    if weights.contribution_is_zero(&contribution) {
        return Outcome::Dropped;
    }
    match state {
        Some(existing) => {
            let merged = weights.monomials(existing).and_then(|old| {
                let zero = weights.merge_terminal_detached(existing, contribution)?;
                let new = if zero {
                    0
                } else {
                    weights.monomials(existing)?
                };
                Ok((old, zero, new))
            });
            match merged {
                Ok((old, true, _)) => {
                    *state = None;
                    Outcome::Cancelled { old }
                }
                Ok((old, false, new)) => Outcome::Merged { old, new },
                Err(error) => failed(error, Accounted::Coalescing),
            }
        }
        None => {
            let inserted = weights
                .insert_terminal_detached(contribution)
                .and_then(|weight| {
                    let new = weights.monomials(&weight)?;
                    Ok((weight, new))
                });
            match inserted {
                Ok((weight, new)) => {
                    *state = Some(weight);
                    Outcome::Inserted { new }
                }
                Err(error) => failed(error, Accounted::Emitted),
            }
        }
    }
}

/// Borrow the value of a prepared coefficient, or clone its (cheap) error.
trait CloneError<C> {
    fn clone_error(&self) -> Result<&C, ReductionError>;
}

impl<C> CloneError<C> for Result<C, ReductionError> {
    fn clone_error(&self) -> Result<&C, ReductionError> {
        self.as_ref().map_err(Clone::clone)
    }
}

/// Settle one window key: merge its window contributions in sequential
/// order, then release its window children.
fn settle<'scope, K, A, S>(
    scope: &rayon::Scope<'scope>,
    context: &'scope WindowContext<'scope, K, A, S>,
    index: u32,
) where
    K: ConcurrentOrderedKernel,
    A: ConcurrentWeights,
    S: OrderedStepper<Key = K::Key, Priority = K::Priority, Error = K::Error>,
{
    let _timer = context
        .counters
        .map(|counters| CpuTimer::new(&counters.settle_nanos));
    let nodes = context.nodes;
    let node = &nodes[index as usize];
    let mut incoming = std::mem::take(&mut *lock(&node.incoming));
    incoming.sort_unstable_by_key(|&(parent, edge)| (nodes[parent as usize].rank, edge));
    let mut state = lock(&node.initial).take().map(|weight| Pending {
        position: node.position.clone(),
        weight,
    });
    let mut failure = false;
    let mut outcomes = Vec::with_capacity(incoming.len());
    for (parent, edge) in incoming {
        let (coefficient, parent_position) = edge_of::<K, A>(nodes, parent, edge);
        let mut position = Some(node.position.clone());
        let outcome = context.budget.run_captured(|| {
            merge_child(
                context.stepper,
                context.weights,
                &mut state,
                &node.key,
                &mut position,
                parent_weight::<K, A>(nodes, parent),
                &parent_position.priority,
                coefficient,
                context.phase,
                context.total_phases,
            )
        });
        failure = matches!(outcome, Outcome::Failed { .. });
        outcomes.push((parent, edge, outcome));
        if failure {
            break;
        }
    }
    let weight = if failure {
        None
    } else {
        state.map(|pending| pending.weight)
    };
    let monomials = weight
        .as_ref()
        .map_or(Ok(0), |weight| context.weights.monomials(weight));
    let expands = weight.is_some() && node.expansion.is_some();
    *lock(&node.outcomes) = outcomes;
    if node.settled.set(Settled { weight, monomials }).is_err() {
        unreachable!("an ordered window key settles exactly once");
    }
    let Some(expansion) = &node.expansion else {
        return;
    };
    for (edge, child) in expansion.children.iter().enumerate() {
        let Edge::Live {
            target: Target::Window(child),
            ..
        } = child
        else {
            continue;
        };
        let child_node = &nodes[*child as usize];
        if expands {
            lock(&child_node.incoming).push((index, edge as u32));
        }
        if child_node.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let child = *child;
            scope.spawn(move |scope| settle(scope, context, child));
        }
    }
}

/// Shared read-only state of one window's dataflow.
struct WindowContext<'a, K: ConcurrentOrderedKernel, A: ConcurrentWeights, S> {
    nodes: &'a [NodeOf<K, A>],
    stepper: &'a S,
    weights: &'a A,
    budget: &'a ResourceBudget,
    phase: usize,
    total_phases: usize,
    counters: Option<&'a WindowCounters>,
}

/// `RUSTRED_ORDERED_WINDOW_STATS=<file>` appends one JSON line per concurrent
/// window (stage wall times, sizes, the heaviest destination). Diagnostic
/// instrumentation only; no effect on results.
fn window_stats_path() -> Option<&'static std::path::Path> {
    static PATH: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| std::env::var_os("RUSTRED_ORDERED_WINDOW_STATS").map(Into::into))
        .as_deref()
}

struct WindowClock {
    last: Option<std::time::Instant>,
    laps: Vec<(&'static str, f64)>,
    counters: WindowCounters,
}

/// Worker-side totals of one window (statistics only).
#[derive(Default)]
struct WindowCounters {
    discovered: std::sync::atomic::AtomicU64,
    step_nanos: std::sync::atomic::AtomicU64,
    settle_nanos: std::sync::atomic::AtomicU64,
}

/// Adds the elapsed nanoseconds to a counter when dropped.
struct CpuTimer<'a>(std::time::Instant, &'a std::sync::atomic::AtomicU64);

impl<'a> CpuTimer<'a> {
    fn new(counter: &'a std::sync::atomic::AtomicU64) -> Self {
        Self(std::time::Instant::now(), counter)
    }
}

impl Drop for CpuTimer<'_> {
    fn drop(&mut self) {
        let nanos = u64::try_from(self.0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.1.fetch_add(nanos, Ordering::Relaxed);
    }
}

impl WindowClock {
    fn start() -> Self {
        Self {
            last: window_stats_path().map(|_| std::time::Instant::now()),
            laps: Vec::new(),
            counters: WindowCounters::default(),
        }
    }
    fn counters(&self) -> Option<&WindowCounters> {
        self.enabled().then_some(&self.counters)
    }
    fn enabled(&self) -> bool {
        self.last.is_some()
    }
    fn lap(&mut self, stage: &'static str) {
        if let Some(last) = &mut self.last {
            let now = std::time::Instant::now();
            self.laps.push((stage, (now - *last).as_secs_f64()));
            *last = now;
        }
    }
    fn report<K, P, W, C, E>(
        &self,
        phase: usize,
        nodes: &[Node<K, P, W, C, E>],
        items: &[(usize, f64)],
        contributions: usize,
        terminal_items: usize,
    ) {
        use std::io::Write;
        let Some(path) = window_stats_path() else {
            return;
        };
        let expanded = nodes
            .iter()
            .filter(|node| node.settled.get().is_some_and(|s| s.weight.is_some()))
            .count();
        let heaviest = items
            .iter()
            .copied()
            .fold((0, 0.0), |a, b| if b.1 > a.1 { b } else { a });
        let merge_cpu: f64 = items.iter().map(|item| item.1).sum();
        let max_fan_in = items.iter().map(|item| item.0).max().unwrap_or(0);
        let mut laps: Vec<String> = self
            .laps
            .iter()
            .map(|(stage, seconds)| format!("\"{stage}\":{seconds:.6}"))
            .collect();
        let seconds =
            |counter: &std::sync::atomic::AtomicU64| counter.load(Ordering::Relaxed) as f64 * 1e-9;
        laps.push(format!(
            "\"discovered\":{},\"step_cpu\":{:.6},\"settle_cpu\":{:.6}",
            self.counters.discovered.load(Ordering::Relaxed),
            seconds(&self.counters.step_nanos),
            seconds(&self.counters.settle_nanos)
        ));
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(
                file,
                "{{\"phase\":{phase},\"nodes\":{},\"expanded\":{expanded},\"items\":{},\
                 \"contributions\":{contributions},\"terminal_items\":{terminal_items},\
                 \"max_fan_in\":{max_fan_in},\"merge_cpu\":{merge_cpu:.6},\
                 \"heaviest_fan_in\":{},\"heaviest_seconds\":{:.6},{}}}",
                nodes.len(),
                items.len(),
                heaviest.0,
                heaviest.1,
                laps.join(",")
            );
        }
    }
}

/// The concurrent scheduler for value arithmetic. See the module docs.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_concurrent<K: ConcurrentOrderedKernel, A: ConcurrentWeights>(
    kernel: &mut K,
    weights: &mut A,
    request: &mut ReductionRequest,
    initial: BTreeMap<K::Key, Coefficient>,
    nonzero_conditions: Vec<Coefficient>,
    work: &mut ReductionStatistics,
    workers: &Workers,
    window_keys: usize,
    adjoint_tail: bool,
    fx_hash: bool,
) -> Result<RawOutput<A::Weight>, K::Error> {
    let mut state = admit(
        kernel,
        weights,
        request,
        initial,
        nonzero_conditions,
        FrontierLayout {
            mode: FrontierMode::Classic,
            fx_hash,
        },
    )?;
    // Value weights rewrite nothing; a persistent tail table can still
    // close the tail (see `tail`). Kernels that ask for it log the tail as
    // the sequential journal does, so that a populating table completes and
    // tabulates it (`OrderedKernel::concurrent_logs_tail`).
    let logging = kernel.concurrent_logs_tail();
    let mut tail = if adjoint_tail {
        TailRun::new(kernel, weights, 1, logging)?
    } else {
        None
    };
    for phase in 0..state.progress.total_phases {
        if let Some(tail) = &mut tail {
            tail.phase_started(kernel, weights, request, work, &mut state, phase)?;
        }
        state.inspect(kernel, OrderedPhaseBoundary::Started, phase)?;
        while run_window(
            kernel,
            weights,
            request,
            work,
            workers,
            window_keys,
            &mut state,
            phase,
            tail.as_mut().filter(|_| logging),
        )? {}
        if logging && let Some(tail) = &mut tail {
            tail.phase_finished(phase);
        }
        state.finish_phase(kernel, phase)?;
    }
    if let Some(tail) = tail {
        tail.finish(kernel, weights, request, work, &mut state)?;
    }
    state.finish(work)
}

/// Process one window of `phase`; `false` when the phase has drained.
#[allow(clippy::too_many_arguments)]
fn run_window<K: ConcurrentOrderedKernel, A: ConcurrentWeights>(
    kernel: &mut K,
    weights: &A,
    request: &mut ReductionRequest,
    work: &mut ReductionStatistics,
    workers: &Workers,
    window_keys: usize,
    state: &mut Admitted<K, A>,
    phase: usize,
    mut tail: Option<&mut TailRun<K>>,
) -> Result<bool, K::Error> {
    let total_phases = state.progress.total_phases;
    let log_context = tail
        .as_ref()
        .map(|_| (kernel.context().clone(), kernel.limits().exact_algebra));
    let mut clock = WindowClock::start();
    let frontier_keys_before = state.frontier.len();
    let mut taken = Vec::new();
    while taken.len() < window_keys {
        let Some(popped) = state.frontier.pop_in_phase(phase) else {
            break;
        };
        taken.push(popped);
    }
    let Some((threshold, _)) = taken.last() else {
        return Ok(false);
    };
    let threshold = threshold.clone();
    let roots = taken
        .iter()
        .map(|(scheduled, _)| {
            (
                scheduled.key.clone(),
                OrderedPosition {
                    phase,
                    priority: scheduled.priority.clone(),
                },
            )
        })
        .collect();
    // 1. Steps of the window and of its same-phase descendants above the
    //    threshold, prepared for the arithmetic and classified per child.
    let mut accounts = Vec::new();
    let mut failures = Vec::new();
    let mut nodes: Vec<NodeOf<K, A>> = {
        let stepper = kernel
            .stepper()
            .ok_or_else(|| invariant("concurrent ordered adapter lost its stepper"))?;
        let threshold = &threshold;
        let shared: &A = weights;
        let detached = close_window(
            workers,
            &stepper,
            roots,
            clock.counters(),
            None,
            |parent, position, step, found| {
                let children = step
                    .terms
                    .into_iter()
                    .map(|(child, coefficient)| {
                        if coefficient.is_zero() {
                            return Edge::Skip;
                        }
                        let coefficient = shared.prepare(coefficient);
                        let target = if stepper.later_phase(parent, &child) {
                            Target::Frontier {
                                item: UNRESOLVED,
                                position: None,
                                later: true,
                            }
                        } else {
                            match stepper.position(&child) {
                                // Only a vacant key asks for its position; the
                                // sequential error is reproduced there.
                                Err(_) => Target::Frontier {
                                    item: UNRESOLVED,
                                    position: None,
                                    later: false,
                                },
                                Ok(certified) => match check_descent(
                                    &certified,
                                    phase,
                                    &position.priority,
                                    total_phases,
                                ) {
                                    Err(error) => Target::Violation(error),
                                    Ok(()) if at_or_above(&certified, &child, threshold) => {
                                        found.push((child.clone(), certified));
                                        Target::Window(UNRESOLVED)
                                    }
                                    Ok(()) => Target::Frontier {
                                        item: UNRESOLVED,
                                        position: Some(certified),
                                        later: false,
                                    },
                                },
                            }
                        };
                        Edge::Live {
                            key: child,
                            coefficient,
                            target,
                        }
                    })
                    .collect();
                let terminals = step
                    .terminals
                    .into_iter()
                    .map(|(key, coefficient)| TerminalEdge {
                        key,
                        coefficient: shared.prepare(coefficient),
                        item: UNRESOLVED,
                    })
                    .collect();
                Expansion {
                    children,
                    terminals,
                    conditions: step.nonzero_conditions,
                }
            },
        );
        let mut initial = taken.into_iter().map(|(_, weight)| weight);
        detached
            .into_iter()
            .map(|step| {
                let (expansion, failure) = match step.result {
                    Ok(expansion) => (Some(expansion), None),
                    Err(error) => (None, Some(error)),
                };
                accounts.push(Some(step.account));
                failures.push(failure);
                Node {
                    key: step.key,
                    position: step.position,
                    rank: 0,
                    initial: Mutex::new(initial.next()),
                    expansion,
                    remaining: AtomicU32::new(0),
                    incoming: Mutex::new(Vec::new()),
                    settled: OnceLock::new(),
                    outcomes: Mutex::new(Vec::new()),
                }
            })
            .collect()
    };
    if nodes.len() >= UNRESOLVED as usize {
        return Err(execution("ordered window exceeds 2^32 keys").into());
    }
    // Pop order of the window keys: all of them are in `phase`.
    let mut order: Vec<u32> = (0..nodes.len() as u32).collect();
    order.sort_unstable_by(|&a, &b| {
        let (a, b) = (&nodes[a as usize], &nodes[b as usize]);
        (&b.position.priority, &b.key).cmp(&(&a.position.priority, &a.key))
    });
    for (rank, &index) in order.iter().enumerate() {
        nodes[index as usize].rank = rank as u32;
    }
    // Resolve window edges and count window parents.
    {
        let index: HashMap<&K::Key, u32> = nodes
            .iter()
            .enumerate()
            .map(|(i, node)| (&node.key, i as u32))
            .collect();
        let mut resolved = Vec::new();
        for (parent, node) in nodes.iter().enumerate() {
            let Some(expansion) = &node.expansion else {
                continue;
            };
            for (edge, child) in expansion.children.iter().enumerate() {
                if let Edge::Live {
                    key,
                    target: Target::Window(_),
                    ..
                } = child
                {
                    let child = *index
                        .get(key)
                        .ok_or_else(|| invariant("ordered window child was not closed"))?;
                    resolved.push((parent, edge, child));
                }
            }
        }
        for (parent, edge, child) in resolved {
            if let Some(expansion) = &mut nodes[parent].expansion
                && let Edge::Live { target, .. } = &mut expansion.children[edge]
            {
                *target = Target::Window(child);
            }
            *nodes[child as usize].remaining.get_mut() += 1;
        }
    }
    clock.lap("steps");
    // 2. Settle the window keys as their window parents settle.
    {
        let stepper = kernel
            .stepper()
            .ok_or_else(|| invariant("concurrent ordered adapter lost its stepper"))?;
        let context = WindowContext::<K, A, _> {
            nodes: &nodes,
            stepper: &stepper,
            weights,
            budget: &workers.budget,
            phase,
            total_phases,
            counters: clock.counters(),
        };
        let context = &context;
        // Roots are collected before any key settles: settling releases
        // children concurrently, and each key must settle exactly once.
        let roots: Vec<u32> = order
            .iter()
            .copied()
            .filter(|&index| {
                context.nodes[index as usize]
                    .remaining
                    .load(Ordering::Acquire)
                    == 0
            })
            .collect();
        workers.pool.install(|| {
            rayon::scope(|scope| {
                for index in roots {
                    scope.spawn(move |scope| settle(scope, context, index));
                }
            })
        });
    }
    if nodes.iter().any(|node| node.settled.get().is_none()) {
        return Err(invariant("ordered window dataflow left a key unsettled").into());
    }
    clock.lap("dataflow");
    // 3. Contributions leaving the window, grouped per destination in
    //    sequential order, merged concurrently across destinations.
    let mut items: Vec<FrontierItem<K::Key, K::Priority, A::Weight, K::Error>> = Vec::new();
    let mut terminal_items: Vec<TerminalItem<A::Weight, K::Error>> = Vec::new();
    {
        let mut item_index: HashMap<K::Key, u32> = HashMap::new();
        let mut terminal_index: HashMap<IntegralKey, u32> = HashMap::new();
        for &parent in &order {
            let node = &mut nodes[parent as usize];
            let expands = node
                .settled
                .get()
                .is_some_and(|settled| settled.weight.is_some());
            let Some(expansion) = &mut node.expansion else {
                continue;
            };
            if !expands {
                continue;
            }
            // The step of an expanded key, in pop order, as the sequential
            // journal observes it (only when the tail is logged).
            if let Some(tail) = tail.as_deref_mut().filter(|tail| tail.logging()) {
                let step = OrderedStep {
                    terms: (expansion.children.iter())
                        .filter_map(|edge| match edge {
                            Edge::Live {
                                key,
                                coefficient: Ok(coefficient),
                                ..
                            } => Some((key.clone(), A::prepared_coefficient(coefficient).clone())),
                            _ => None,
                        })
                        .collect(),
                    terminals: (expansion.terminals.iter())
                        .filter_map(|terminal| {
                            let coefficient = terminal.coefficient.as_ref().ok()?;
                            Some((
                                terminal.key.clone(),
                                A::prepared_coefficient(coefficient).clone(),
                            ))
                        })
                        .collect(),
                    nonzero_conditions: expansion.conditions.clone(),
                };
                let scheduled = Scheduled {
                    phase: std::cmp::Reverse(node.position.phase),
                    priority: node.position.priority.clone(),
                    key: node.key.clone(),
                };
                let (context, limits) = log_context
                    .as_ref()
                    .ok_or_else(|| invariant("ordered tail log without its context"))?;
                tail.observe_step(&scheduled, &step, context, *limits)?;
            }
            for (edge, child) in expansion.children.iter_mut().enumerate() {
                let Edge::Live {
                    key,
                    target:
                        Target::Frontier {
                            item,
                            position,
                            later,
                        },
                    ..
                } = child
                else {
                    continue;
                };
                let index = match item_index.entry(key.clone()) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => {
                        let index = items.len() as u32;
                        items.push(FrontierItem {
                            key: entry.key().clone(),
                            later: false,
                            position: None,
                            pending: None,
                            contributions: Vec::new(),
                            outcomes: Vec::new(),
                            inserted: false,
                            seconds: 0.0,
                        });
                        entry.insert(index);
                        index
                    }
                };
                *item = index;
                let destination = &mut items[index as usize];
                destination.later |= *later;
                if destination.position.is_none() {
                    destination.position = position.clone();
                }
                destination.contributions.push((parent, edge as u32));
            }
            for (edge, terminal) in expansion.terminals.iter_mut().enumerate() {
                let index = match terminal_index.entry(terminal.key.clone()) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => {
                        let index = terminal_items.len() as u32;
                        terminal_items.push(TerminalItem {
                            key: entry.key().clone(),
                            existing: None,
                            contributions: Vec::new(),
                            outcomes: Vec::new(),
                        });
                        entry.insert(index);
                        index
                    }
                };
                terminal.item = index;
                terminal_items[index as usize]
                    .contributions
                    .push((parent, edge as u32));
            }
        }
    }
    let terminal_keys_before = state.output.len();
    for item in &mut items {
        item.pending = state.frontier.classic_mut()?.pending.remove(&item.key);
    }
    for item in &mut terminal_items {
        item.existing = state.output.remove(&item.key);
    }
    {
        let stepper = kernel
            .stepper()
            .ok_or_else(|| invariant("concurrent ordered adapter lost its stepper"))?;
        let nodes = &nodes;
        let stepper = &stepper;
        clock.lap("group");
        let threads = workers.pool.current_num_threads();
        let contributions_total: usize = items.iter().map(|item| item.contributions.len()).sum();
        workers.for_each(&mut items, |item| {
            let started = clock.enabled().then(std::time::Instant::now);
            'merge: {
                if item.later {
                    // The adapter placed this key outside the window without its
                    // position. A same-phase key would break the window's
                    // closure, so the claim is checked when the position is known
                    // (a pending key's stored one, or the one certified at its
                    // insertion below).
                    let stored = item.pending.as_ref().map(|pending| &pending.position);
                    if stored.is_some_and(|position| position.phase <= phase) {
                        item.outcomes.push(failed(
                            invariant("ordered adapter misplaced a same-phase child"),
                            Accounted::Nothing,
                        ));
                        break 'merge;
                    }
                }
                let heavy = A::CANONICAL_SUMS
                    && item.contributions.len() >= 2 * PREFIX_BLOCK
                    && item.contributions.len() * threads > contributions_total;
                let start = if heavy {
                    merge_prefix::<K, A, _>(
                        stepper,
                        weights,
                        &workers.budget,
                        nodes,
                        item,
                        phase,
                        total_phases,
                    )
                } else {
                    0
                };
                for &(parent, edge) in &item.contributions[start..] {
                    let (coefficient, parent_position) = edge_of::<K, A>(nodes, parent, edge);
                    let outcome = merge_child(
                        stepper,
                        weights,
                        &mut item.pending,
                        &item.key,
                        &mut item.position,
                        parent_weight::<K, A>(nodes, parent),
                        &parent_position.priority,
                        coefficient,
                        phase,
                        total_phases,
                    );
                    let misplaced = item.later
                        && matches!(outcome, Outcome::Inserted { .. })
                        && item
                            .pending
                            .as_ref()
                            .is_some_and(|pending| pending.position.phase <= phase);
                    if misplaced {
                        item.outcomes.push(failed(
                            invariant("ordered adapter misplaced a same-phase child"),
                            Accounted::Nothing,
                        ));
                        break;
                    }
                    item.inserted |= matches!(outcome, Outcome::Inserted { .. });
                    let failure = matches!(outcome, Outcome::Failed { .. });
                    item.outcomes.push(outcome);
                    if failure {
                        break;
                    }
                }
            }
            if let Some(started) = started {
                item.seconds += started.elapsed().as_secs_f64();
            }
        });
        workers.for_each(&mut terminal_items, |item| {
            for &(parent, edge) in &item.contributions {
                let node = &nodes[parent as usize];
                let Some(expansion) = &node.expansion else {
                    unreachable!("only expanded parents contribute")
                };
                let outcome = merge_terminal::<A, K::Error>(
                    weights,
                    &mut item.existing,
                    parent_weight::<K, A>(nodes, parent),
                    &expansion.terminals[edge as usize].coefficient,
                );
                let failure = matches!(outcome, Outcome::Failed { .. });
                item.outcomes.push(outcome);
                if failure {
                    break;
                }
            }
        });
    }
    clock.lap("merge");
    // 4. Serial scan in pop order.
    let scanned = scan(
        kernel,
        request,
        work,
        state,
        &mut nodes,
        &mut accounts,
        &mut failures,
        &order,
        &mut items,
        &mut terminal_items,
        frontier_keys_before,
        terminal_keys_before,
    );
    // Restore every destination (the request fails anyway on an error).
    let contributions: usize = items.iter().map(|item| item.contributions.len()).sum();
    let terminal_items_count = terminal_items.len();
    let items_seconds: Vec<(usize, f64)> = if clock.enabled() {
        items
            .iter()
            .map(|item| (item.contributions.len(), item.seconds))
            .collect()
    } else {
        Vec::new()
    };
    for item in items {
        let FrontierItem {
            key,
            position,
            pending,
            inserted,
            ..
        } = item;
        if inserted {
            let position = pending
                .as_ref()
                .map(|pending| &pending.position)
                .or(position.as_ref())
                .ok_or_else(|| invariant("an inserted ordered key has no position"))?;
            state.frontier.classic_mut()?.order.insert(Scheduled {
                phase: std::cmp::Reverse(position.phase),
                priority: position.priority.clone(),
                key: key.clone(),
            });
        }
        if let Some(pending) = pending {
            state.frontier.classic_mut()?.pending.insert(key, pending);
        }
    }
    for item in terminal_items {
        if let Some(existing) = item.existing {
            state.output.insert(item.key, existing);
        }
    }
    clock.lap("scan");
    clock.report(
        phase,
        &nodes,
        &items_seconds,
        contributions,
        terminal_items_count,
    );
    let (frontier_after, terminals_after) = scanned?;
    if frontier_after != state.frontier.len() || terminals_after != state.output.len() {
        return Err(
            invariant("concurrent ordered window diverged from its sequential census").into(),
        );
    }
    Ok(true)
}

/// Replay the sequential scheduler's per-key effects for the expanded window
/// keys, in pop order. Returns the frontier and terminal key counts after the
/// window, as the sequential scheduler would observe them.
#[allow(clippy::too_many_arguments)]
fn scan<K: ConcurrentOrderedKernel, A: ConcurrentWeights>(
    kernel: &mut K,
    request: &mut ReductionRequest,
    work: &mut ReductionStatistics,
    state: &mut Admitted<K, A>,
    nodes: &mut [NodeOf<K, A>],
    accounts: &mut [Option<K::Account>],
    failures: &mut [Option<K::Error>],
    order: &[u32],
    items: &mut [FrontierItem<K::Key, K::Priority, A::Weight, K::Error>],
    terminal_items: &mut [TerminalItem<A::Weight, K::Error>],
    mut frontier_keys: usize,
    mut terminal_keys: usize,
) -> Result<(usize, usize), K::Error> {
    let limits = kernel.limits();
    let coalescing_limit = limits.diagnostic_limit(limits.max_coalescing_additions);
    let frame_limit = limits.diagnostic_limit(limits.max_pending_frames);
    let mut window_cursor = vec![0usize; nodes.len()];
    let mut item_cursor = vec![0usize; items.len()];
    let mut terminal_cursor = vec![0usize; terminal_items.len()];
    // Window outcomes are consumed by value; take them out of the cells.
    let mut window_outcomes: Vec<Vec<(u32, u32, Outcome<K::Error>)>> = nodes
        .iter_mut()
        .map(|node| {
            std::mem::take(
                node.outcomes
                    .get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        })
        .collect();
    let mut taken_outcomes: Vec<std::vec::IntoIter<Outcome<K::Error>>> = items
        .iter_mut()
        .map(|item| std::mem::take(&mut item.outcomes).into_iter())
        .collect();
    let mut terminal_outcomes: Vec<std::vec::IntoIter<Outcome<K::Error>>> = terminal_items
        .iter_mut()
        .map(|item| std::mem::take(&mut item.outcomes).into_iter())
        .collect();
    let progress = &mut state.progress;
    for &index in order {
        let node = &mut nodes[index as usize];
        let Some(settled) = node.settled.get_mut() else {
            return Err(invariant("ordered window key was not settled").into());
        };
        if settled.weight.is_none() {
            continue;
        }
        let monomials = settled.monomials.clone();
        // Pop.
        request.release_pending_frame()?;
        replace_monomials(&mut progress.frontier_coefficient_monomials, monomials?, 0)?;
        frontier_keys = frontier_keys
            .checked_sub(1)
            .ok_or_else(|| invariant("ordered window frontier census underflow"))?;
        progress.frontier_keys = frontier_keys;
        kernel.observe(progress, Some(&node.key))?;
        let account = accounts[index as usize]
            .take()
            .ok_or_else(|| invariant("ordered window step account was consumed twice"))?;
        kernel.absorb(&node.key, account, request, work)?;
        let Some(expansion) = node.expansion.take() else {
            return Err(failures[index as usize]
                .take()
                .unwrap_or_else(|| invariant("ordered window step was consumed twice").into()));
        };
        for condition in &expansion.conditions {
            state
                .guards
                .intern(&mut state.nonzero_conditions, condition, |_| Ok(()))?;
        }
        for (edge, child) in expansion.children.into_iter().enumerate() {
            let target = match child {
                Edge::Skip => continue,
                Edge::Live { target, .. } => target,
            };
            progress.emitted_terms = progress.emitted_terms.saturating_add(1);
            let outcome = match target {
                Target::Violation(error) => failed(error, Accounted::Nothing),
                Target::Window(child) => {
                    let cursor = &mut window_cursor[child as usize];
                    let entries = &mut window_outcomes[child as usize];
                    let entry = entries.get_mut(*cursor).ok_or_else(|| {
                        invariant("ordered window contribution has no recorded outcome")
                    })?;
                    if (entry.0, entry.1) != (index, edge as u32) {
                        return Err(invariant(
                            "ordered window contributions were merged out of order",
                        )
                        .into());
                    }
                    *cursor += 1;
                    std::mem::replace(&mut entry.2, Outcome::Dropped)
                }
                Target::Frontier { item, .. } => {
                    let cursor = &mut item_cursor[item as usize];
                    if items[item as usize].contributions.get(*cursor)
                        != Some(&(index, edge as u32))
                    {
                        return Err(invariant(
                            "ordered frontier contributions were merged out of order",
                        )
                        .into());
                    }
                    *cursor += 1;
                    taken_outcomes[item as usize].next().ok_or_else(|| {
                        invariant("ordered frontier contribution has no recorded outcome")
                    })?
                }
            };
            match outcome {
                Outcome::Merged { old, new } => {
                    work.record_coalescing_additions(1);
                    request.record_coalescing_additions(1, coalescing_limit)?;
                    replace_monomials(&mut progress.frontier_coefficient_monomials, old, new)?;
                    progress.merged_terms = progress.merged_terms.saturating_add(1);
                }
                Outcome::Cancelled { old } => {
                    work.record_coalescing_additions(1);
                    request.record_coalescing_additions(1, coalescing_limit)?;
                    replace_monomials(&mut progress.frontier_coefficient_monomials, old, 0)?;
                    request.release_pending_frame()?;
                    frontier_keys = frontier_keys
                        .checked_sub(1)
                        .ok_or_else(|| invariant("ordered window frontier census underflow"))?;
                    progress.cancelled_terms = progress.cancelled_terms.saturating_add(1);
                }
                Outcome::Inserted { new } => {
                    request.retain_pending_frame(frame_limit)?;
                    replace_monomials(&mut progress.frontier_coefficient_monomials, 0, new)?;
                    frontier_keys += 1;
                    progress.peak_frontier_keys = progress.peak_frontier_keys.max(frontier_keys);
                }
                Outcome::Dropped => {}
                Outcome::Failed { error, accounted } => {
                    match accounted {
                        Accounted::Nothing | Accounted::Emitted => {}
                        Accounted::Coalescing => {
                            work.record_coalescing_additions(1);
                            request.record_coalescing_additions(1, coalescing_limit)?;
                        }
                        Accounted::RetainedFrame => request.retain_pending_frame(frame_limit)?,
                    }
                    return Err(error);
                }
            }
            progress.peak_frontier_coefficient_monomials = progress
                .peak_frontier_coefficient_monomials
                .max(progress.frontier_coefficient_monomials);
        }
        for (edge, terminal) in expansion.terminals.into_iter().enumerate() {
            let item = terminal.item as usize;
            let cursor = &mut terminal_cursor[item];
            if terminal_items[item].contributions.get(*cursor) != Some(&(index, edge as u32)) {
                return Err(
                    invariant("ordered terminal contributions were merged out of order").into(),
                );
            }
            *cursor += 1;
            let outcome = terminal_outcomes[item].next().ok_or_else(|| {
                invariant("ordered terminal contribution has no recorded outcome")
            })?;
            if matches!(outcome, Outcome::Dropped) {
                continue;
            }
            if let Outcome::Failed {
                error,
                accounted: Accounted::Nothing,
            } = outcome
            {
                return Err(error);
            }
            progress.emitted_terms = progress.emitted_terms.saturating_add(1);
            match outcome {
                Outcome::Merged { old, new } => {
                    work.record_coalescing_additions(1);
                    request.record_coalescing_additions(1, coalescing_limit)?;
                    replace_monomials(&mut progress.terminal_coefficient_monomials, old, new)?;
                    progress.terminal_merges = progress.terminal_merges.saturating_add(1);
                }
                Outcome::Cancelled { old } => {
                    work.record_coalescing_additions(1);
                    request.record_coalescing_additions(1, coalescing_limit)?;
                    replace_monomials(&mut progress.terminal_coefficient_monomials, old, 0)?;
                    terminal_keys = terminal_keys
                        .checked_sub(1)
                        .ok_or_else(|| invariant("ordered window terminal census underflow"))?;
                    progress.terminal_cancellations =
                        progress.terminal_cancellations.saturating_add(1);
                }
                Outcome::Inserted { new } => {
                    replace_monomials(&mut progress.terminal_coefficient_monomials, 0, new)?;
                    terminal_keys += 1;
                }
                Outcome::Failed { error, accounted } => {
                    if accounted == Accounted::Coalescing {
                        work.record_coalescing_additions(1);
                        request.record_coalescing_additions(1, coalescing_limit)?;
                    }
                    return Err(error);
                }
                Outcome::Dropped => unreachable!("handled above"),
            }
            progress.peak_terminal_coefficient_monomials = progress
                .peak_terminal_coefficient_monomials
                .max(progress.terminal_coefficient_monomials);
        }
        progress.processed_keys = progress.processed_keys.saturating_add(1);
        progress.frontier_keys = frontier_keys;
        progress.peak_frontier_keys = progress.peak_frontier_keys.max(frontier_keys);
        progress.terminal_keys = terminal_keys;
        kernel.observe(progress, Some(&node.key))?;
    }
    Ok((frontier_keys, terminal_keys))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;
    use std::thread::ThreadId;

    use super::*;
    use crate::algebra::CoefficientContext;
    use crate::reduction::ordered_reduction::step_cache::codec::NodeStage;
    use crate::reduction::ordered_reduction::step_cache::kernel::{
        ConcurrentStepCacheKernel, OrderedStepCacheKernel, run_with_step_cache_and_options,
    };
    use crate::reduction::ordered_reduction::step_cache::tests::Scratch;
    use crate::reduction::ordered_reduction::{OrderedKeyStage, OrderedOutput, OrderedPhaseEvent};
    use crate::reduction::{
        ModularCommon, OrderedStepCache, OrderedStepCacheAdapter, OrderedStepCacheBinding,
        OrderedStepCacheStatistics, OrderedStepShard, OrderedStepStage, OrderedWeightArithmetic,
        PolynomialOptions, ReductionLimits, SampledOptions,
    };
    use crate::solver::CandidateOrderedReductionProgress;

    const PHASES: i64 = 5;

    thread_local! {
        /// walk-resume-a tests: the phases whose in-phase saves the lattice
        /// kernel refuses on this thread.
        static REFUSED_PHASES: std::cell::RefCell<Vec<usize>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn mix(mut value: u64) -> u64 {
        value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    /// A pseudo-random weighted DAG over keys `[phase, id]`, larger ids
    /// first. Even phases are chains (same-phase descent), odd phases are
    /// antichains. Small integer coefficients make exact cancellations of
    /// frontier keys and terminals frequent; some parents scale everything
    /// they emit by a rational function of `d`.
    struct Lattice {
        context: CoefficientContext,
        size: i64,
        seed: u64,
        /// Keys whose step fails.
        poisoned: BTreeSet<[i64; 2]>,
        /// Explicit steps overriding the generated ones.
        explicit: BTreeMap<[i64; 2], Vec<([i64; 2], i64)>>,
    }

    impl Lattice {
        fn new(size: i64, seed: u64) -> Self {
            Self {
                context: CoefficientContext::try_new(["d"]).unwrap(),
                size,
                seed,
                poisoned: BTreeSet::new(),
                explicit: BTreeMap::new(),
            }
        }

        fn key(phase: i64, id: i64) -> IntegralKey {
            IntegralKey::try_new([phase, id]).unwrap()
        }

        fn position(&self, key: &IntegralKey) -> OrderedPosition<i64> {
            OrderedPosition {
                phase: key.powers()[0] as usize,
                priority: key.powers()[1],
            }
        }

        fn small(&self, value: u64) -> i64 {
            [-2, -1, 1, 2, 1, -1][(value % 6) as usize]
        }

        fn step(&self, key: &IntegralKey) -> Result<OrderedStep<IntegralKey>, ReductionError> {
            let (phase, id) = (key.powers()[0], key.powers()[1]);
            if self.poisoned.contains(&[phase, id]) {
                return Err(ReductionError::ReducerInvariant {
                    detail: "poisoned lattice key",
                });
            }
            let c = |text: String| self.context.coefficient_fixture(&text);
            if let Some(children) = self.explicit.get(&[phase, id]) {
                let mut step = OrderedStep::default();
                for (child, coefficient) in children {
                    if child[0] < 0 {
                        step.terminals
                            .insert(Self::key(9, child[1]), self.context.integer(*coefficient));
                    } else {
                        step.terms.insert(
                            Self::key(child[0], child[1]),
                            self.context.integer(*coefficient),
                        );
                    }
                }
                return Ok(step);
            }
            let hash = mix(self.seed ^ ((phase as u64) << 32) ^ id as u64);
            let factor = match hash % 13 {
                0 => "(d+1)/(d-2)",
                1 => "d",
                _ => "1",
            };
            let conditions = ["d+1", "d-2", "2*d+3", "d+5"];
            let first = (hash >> 40) as usize % conditions.len();
            let mut step = OrderedStep {
                nonzero_conditions: vec![
                    c(conditions[first].into()),
                    c(
                        conditions[(first + 1 + (hash >> 44) as usize % 2) % conditions.len()]
                            .into(),
                    ),
                ],
                ..Default::default()
            };
            if id < 4 || (phase == PHASES - 1 && hash % 3 != 0) {
                step.terminals.insert(
                    Self::key(9, (hash >> 8) as i64 % 3),
                    c(format!("{}*{factor}", self.small(hash >> 12))),
                );
                if hash % 5 == 0 {
                    step.terminals
                        .insert(Self::key(9, 7), c(format!("(d-{id})/(d+{phase}+1)")));
                }
                return Ok(step);
            }
            if phase % 2 == 0 {
                for k in 0..1 + (hash >> 4) % 3 {
                    let h = mix(hash + k);
                    let child = id - 1 - (h % 5) as i64;
                    if child >= 0 {
                        step.terms.insert(
                            Self::key(phase, child),
                            c(format!("{}*{factor}", self.small(h >> 8))),
                        );
                    }
                }
            }
            if phase + 1 < PHASES {
                for k in 0..1 + (hash >> 6) % 3 {
                    let h = mix(hash ^ (k << 20));
                    let later = phase + 1 + (h % (PHASES - phase - 1) as u64) as i64;
                    let child = (h >> 16) as i64 % (self.size / 3);
                    step.terms.insert(
                        Self::key(later, child),
                        c(format!("{}*{factor}", self.small(h >> 8))),
                    );
                }
            }
            if (hash >> 16) % 5 == 0 {
                step.terms.insert(
                    Self::key(PHASES - 1, (hash >> 24) as i64 % 4),
                    c("0".into()),
                );
            }
            if (hash >> 20) % 4 == 0 {
                step.terminals.insert(
                    Self::key(9, (hash >> 24) as i64 % 3),
                    c(format!("{}", self.small(hash >> 28))),
                );
            }
            Ok(step)
        }

        fn initial(&self) -> BTreeMap<IntegralKey, Coefficient> {
            (0..self.size)
                .filter(|id| mix(self.seed ^ 0x1717 ^ *id as u64) % 3 == 0)
                .map(|id| {
                    let phase = (mix(self.seed ^ id as u64) % 3) as i64;
                    (
                        Self::key(phase, id),
                        self.context
                            .integer(self.small(mix(self.seed ^ 0x55 ^ id as u64))),
                    )
                })
                .collect()
        }
    }

    #[derive(Debug, PartialEq)]
    struct Record {
        output: Result<(OrderedOutput, String), String>,
        observations: Vec<(CandidateOrderedReductionProgress, Option<IntegralKey>)>,
        steps: Vec<IntegralKey>,
        inspections: Vec<String>,
        /// Keys whose step was replayed from a step cache, in hit order.
        hits: Vec<IntegralKey>,
    }

    impl PartialEq for OrderedOutput {
        fn eq(&self, other: &Self) -> bool {
            (
                &self.terms,
                &self.composed,
                &self.nonzero_conditions,
                &self.work,
                &self.progress,
            ) == (
                &other.terms,
                &other.composed,
                &other.nonzero_conditions,
                &other.work,
                &other.progress,
            )
        }
    }

    impl std::fmt::Debug for OrderedOutput {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("OrderedOutput")
                .field("terms", &self.terms)
                .field("nonzero_conditions", &self.nonzero_conditions)
                .field("progress", &self.progress)
                .finish_non_exhaustive()
        }
    }

    struct LatticeKernel<'a> {
        lattice: &'a Lattice,
        record: Record,
        threads: &'a Mutex<HashSet<ThreadId>>,
        stepped: &'a AtomicUsize,
    }

    struct LatticeStepper<'a> {
        lattice: &'a Lattice,
        threads: &'a Mutex<HashSet<ThreadId>>,
        /// Steps computed by the stepper (window keys, including keys that
        /// cancel before their turn).
        stepped: &'a AtomicUsize,
    }

    fn work_of_one_step() -> ReductionStatistics {
        let mut work = ReductionStatistics::default();
        work.record_rule_application();
        work
    }

    impl OrderedKernel for LatticeKernel<'_> {
        type Key = IntegralKey;
        type Priority = i64;
        type Error = ReductionError;

        fn context(&self) -> &CoefficientContext {
            &self.lattice.context
        }
        fn limits(&self) -> ReductionLimits {
            ReductionLimits::default()
        }
        fn phase_count(&self) -> usize {
            PHASES as usize
        }
        fn position(&mut self, key: &IntegralKey) -> Result<OrderedPosition<i64>, ReductionError> {
            lock(self.threads).insert(std::thread::current().id());
            Ok(self.lattice.position(key))
        }
        fn step(
            &mut self,
            key: &IntegralKey,
            _: &mut ReductionRequest,
            work: &mut ReductionStatistics,
        ) -> Result<OrderedStep<IntegralKey>, ReductionError> {
            lock(self.threads).insert(std::thread::current().id());
            self.record.steps.push(key.clone());
            work.merge_work(work_of_one_step());
            self.lattice.step(key)
        }
        fn observe(
            &mut self,
            progress: &CandidateOrderedReductionProgress,
            current: Option<&IntegralKey>,
        ) -> Result<(), ReductionError> {
            self.record.observations.push((*progress, current.cloned()));
            Ok(())
        }
        fn key_view(key: &IntegralKey) -> Option<(OrderedKeyStage<'_>, &IntegralKey)> {
            Some((OrderedKeyStage::Integral, key))
        }
        // walk-resume-a: a restore of a state saved inside a phase rebuilds
        // its pending keys from their compact form.
        fn tail_key(&self, encoded: &[u8]) -> Option<IntegralKey> {
            let (stage, integral) =
                crate::reduction::ordered_reduction::step_cache::codec::decode_node(encoded).ok()?;
            lattice_key(stage, integral).ok()
        }
        // walk-resume-a (gate point 5): the phases of [`REFUSED_PHASES`]
        // refuse in-phase saves, as a staged Route phase does.
        fn inphase_save_refusal(&self, phase: usize) -> Option<String> {
            REFUSED_PHASES
                .with(|phases| phases.borrow().contains(&phase))
                .then(|| "a refused phase (test)".to_owned())
        }
        fn inspect_phase(&mut self, event: OrderedPhaseEvent<'_>) -> Result<(), ReductionError> {
            let frontier: Vec<String> = event
                .frontier()
                .map(|entry| {
                    format!(
                        "{}:{:?}={}",
                        entry.phase,
                        entry.integral.powers(),
                        entry.weight.map_or("-".into(), |w| w.to_string())
                    )
                })
                .collect();
            let terminals: Vec<String> = event
                .terminals()
                .map(|(key, weight)| {
                    format!(
                        "{:?}={}",
                        key.powers(),
                        weight.map_or("-".into(), |w| w.to_string())
                    )
                })
                .collect();
            let conditions: Vec<String> = event
                .nonzero_conditions()
                .iter()
                .map(ToString::to_string)
                .collect();
            self.record.inspections.push(format!(
                "{:?} {} {:?} | {frontier:?} | {terminals:?} | {conditions:?}",
                event.boundary, event.phase, event.progress
            ));
            Ok(())
        }
    }

    impl OrderedStepper for LatticeStepper<'_> {
        type Key = IntegralKey;
        type Priority = i64;
        type Error = ReductionError;
        type Account = ReductionStatistics;

        fn position(&self, key: &IntegralKey) -> Result<OrderedPosition<i64>, ReductionError> {
            lock(self.threads).insert(std::thread::current().id());
            Ok(self.lattice.position(key))
        }
        fn step(
            &self,
            key: &IntegralKey,
        ) -> (
            Result<OrderedStep<IntegralKey>, ReductionError>,
            ReductionStatistics,
        ) {
            lock(self.threads).insert(std::thread::current().id());
            self.stepped.fetch_add(1, Ordering::Relaxed);
            (self.lattice.step(key), work_of_one_step())
        }
        fn later_phase(&self, parent: &IntegralKey, child: &IntegralKey) -> bool {
            // Certify only part of the later-phase children, so that both
            // classifications are exercised.
            child.powers()[0] > parent.powers()[0] + 1
        }
    }

    impl<'a> ConcurrentOrderedKernel for LatticeKernel<'a> {
        type Account = ReductionStatistics;
        type Detached = LatticeStepper<'a>;

        fn detached_stepper(&self) -> Option<LatticeStepper<'a>> {
            Some(LatticeStepper {
                lattice: self.lattice,
                threads: self.threads,
                stepped: self.stepped,
            })
        }
        type Stepper<'s>
            = LatticeStepper<'s>
        where
            Self: 's;

        fn stepper(&self) -> Option<LatticeStepper<'_>> {
            Some(LatticeStepper {
                lattice: self.lattice,
                threads: self.threads,
                stepped: self.stepped,
            })
        }
        fn absorb(
            &mut self,
            key: &IntegralKey,
            account: ReductionStatistics,
            _: &mut ReductionRequest,
            work: &mut ReductionStatistics,
        ) -> Result<(), ReductionError> {
            self.record.steps.push(key.clone());
            work.merge_work(account);
            Ok(())
        }
    }

    /// Lattice records are sharded by phase; phase 3 is not recorded.
    fn lattice_shard(key: &IntegralKey) -> Option<OrderedStepShard> {
        let phase = key.powers()[0];
        (phase != 3).then_some(OrderedStepShard {
            stage: OrderedStepStage::Integral,
            support: phase as u16,
            class: 0,
        })
    }

    fn lattice_key(stage: NodeStage, integral: IntegralKey) -> Result<IntegralKey, ReductionError> {
        match stage {
            NodeStage::Integral => Ok(integral),
            _ => Err(invariant("a recorded lattice key is not an integral")),
        }
    }

    impl OrderedStepCacheKernel for LatticeKernel<'_> {
        fn step_cache_shard(&mut self, key: &IntegralKey) -> Option<OrderedStepShard> {
            lattice_shard(key)
        }
        fn step_cache_key(
            &self,
            stage: NodeStage,
            integral: IntegralKey,
        ) -> Result<IntegralKey, ReductionError> {
            lattice_key(stage, integral)
        }
        fn step_cache_hit(&mut self, key: &IntegralKey) -> Result<(), ReductionError> {
            self.record.hits.push(key.clone());
            Ok(())
        }
    }

    impl<'a> ConcurrentStepCacheKernel for LatticeKernel<'a> {
        fn detached_shard(_: &LatticeStepper<'a>, key: &IntegralKey) -> Option<OrderedStepShard> {
            lattice_shard(key)
        }
        fn detached_key(
            _: &LatticeStepper<'a>,
            stage: NodeStage,
            integral: IntegralKey,
        ) -> Result<IntegralKey, ReductionError> {
            lattice_key(stage, integral)
        }
        fn stepper_shard<'s>(_: &LatticeStepper<'s>, key: &IntegralKey) -> Option<OrderedStepShard>
        where
            Self: 's,
        {
            lattice_shard(key)
        }
        fn stepper_key<'s>(
            _: &LatticeStepper<'s>,
            stage: NodeStage,
            integral: IntegralKey,
        ) -> Result<IntegralKey, ReductionError>
        where
            Self: 's,
        {
            lattice_key(stage, integral)
        }
    }

    fn run(
        lattice: &Lattice,
        initial: &BTreeMap<IntegralKey, Coefficient>,
        arithmetic: OrderedWeightArithmetic,
        scheduler: OrderedSchedulerOptions,
    ) -> (Record, HashSet<ThreadId>) {
        let (record, threads, _) = run_cached(lattice, initial, arithmetic, scheduler, None);
        (record, threads)
    }

    /// One request through the step-cache entry point (`None`: uncached,
    /// i.e. `run_with_options`). Also returns the stepper's step count.
    fn run_cached(
        lattice: &Lattice,
        initial: &BTreeMap<IntegralKey, Coefficient>,
        arithmetic: OrderedWeightArithmetic,
        scheduler: OrderedSchedulerOptions,
        cache: Option<&OrderedStepCache>,
    ) -> (Record, HashSet<ThreadId>, usize) {
        let threads = Mutex::new(HashSet::new());
        let stepped = AtomicUsize::new(0);
        let mut kernel = LatticeKernel {
            lattice,
            record: Record {
                output: Err(String::new()),
                observations: Vec::new(),
                steps: Vec::new(),
                inspections: Vec::new(),
                hits: Vec::new(),
            },
            threads: &threads,
            stepped: &stepped,
        };
        let mut request = ReductionRequest::default();
        let result = run_with_step_cache_and_options(
            &mut kernel,
            &mut request,
            initial.clone(),
            vec![lattice.context.coefficient_fixture("d-2")],
            arithmetic,
            scheduler,
            cache,
        );
        kernel.record.output = result
            .map(|output| (output, format!("{}", request.pending_frame_count())))
            .map_err(|error| format!("{error:?}"));
        (
            kernel.record,
            threads.into_inner().unwrap(),
            stepped.into_inner(),
        )
    }

    /// The sequential scheduler, explicitly (immune to the test override).
    fn sequential() -> OrderedSchedulerOptions {
        OrderedSchedulerOptions {
            threads: 1,
            window_keys: 1,
            ..Default::default()
        }
    }

    fn arithmetics() -> [OrderedWeightArithmetic; 5] {
        let common = ModularCommon {
            threads: 2,
            ..Default::default()
        };
        let checked = ModularCommon {
            cross_check_exact: true,
            ..common
        };
        let sampled = SampledOptions {
            batch_points: 4,
            ..Default::default()
        };
        let polynomial = PolynomialOptions {
            lanes: 2,
            ..Default::default()
        };
        [
            OrderedWeightArithmetic::Exact,
            OrderedWeightArithmetic::ModularSampled(common, sampled),
            OrderedWeightArithmetic::ModularSampled(checked, sampled),
            OrderedWeightArithmetic::ModularPolynomial(common, polynomial),
            OrderedWeightArithmetic::ModularPolynomial(checked, polynomial),
        ]
    }

    #[test]
    fn concurrent_phases_reproduce_the_sequential_execution() {
        let mut cancellations = 0;
        for seed in 0..6 {
            let lattice = Lattice::new(40, seed);
            let initial = lattice.initial();
            for arithmetic in arithmetics() {
                let (sequential, used) = run(&lattice, &initial, arithmetic, sequential());
                assert_eq!(used.len(), 1, "one thread runs the sequential scheduler");
                let output = &sequential.output.as_ref().unwrap().0;
                assert!(!output.terms.is_empty());
                cancellations +=
                    output.progress.cancelled_terms + output.progress.terminal_cancellations;
                for threads in [2, 3, 8] {
                    for window_keys in [1, 2, 5, 64, 4096] {
                        let (concurrent, _) = run(
                            &lattice,
                            &initial,
                            arithmetic,
                            OrderedSchedulerOptions {
                                threads,
                                window_keys,
                                ..Default::default()
                            },
                        );
                        assert_eq!(
                            concurrent, sequential,
                            "seed {seed}, {arithmetic:?}, {threads} threads, window {window_keys}"
                        );
                    }
                }
            }
        }
        assert!(
            cancellations > 20,
            "the fixture must exercise exact erasure ({cancellations})"
        );
    }

    #[test]
    fn one_thread_creates_no_worker_and_more_threads_use_them() {
        let lattice = Lattice::new(60, 11);
        let initial = lattice.initial();
        let caller = std::thread::current().id();
        let (_, used) = run(
            &lattice,
            &initial,
            OrderedWeightArithmetic::Exact,
            sequential(),
        );
        assert_eq!(used, HashSet::from([caller]));
        for arithmetic in arithmetics() {
            let (_, used) = run(
                &lattice,
                &initial,
                arithmetic,
                OrderedSchedulerOptions {
                    threads: 4,
                    window_keys: 64,
                    ..Default::default()
                },
            );
            assert!(used.iter().any(|thread| *thread != caller));
        }
        assert!(OrderedSchedulerOptions::with_threads(0).validate().is_err());
    }

    /// Many parents of one window merge into the same keys: alternating
    /// signs cancel and re-insert one destination at every other contribution,
    /// another accumulates onto an existing weight. The concurrent prefix
    /// merge of such heavy destinations must reproduce every sequential state
    /// (outcomes, census, peaks, observations).
    #[test]
    fn heavy_destinations_reproduce_every_sequential_state() {
        let mut lattice = Lattice::new(20, 5);
        let mut initial = BTreeMap::new();
        for id in 1000..1240 {
            let sign = if id % 2 == 0 { 1 } else { -1 };
            lattice.explicit.insert(
                [0, id],
                vec![
                    ([1, 5], sign),
                    ([1, 6], 1 + id % 3),
                    ([1, 7], id % 5 - 2),
                    ([-1, 0], 1),
                ],
            );
            initial.insert(
                Lattice::key(0, id),
                lattice
                    .context
                    .coefficient_fixture(if id % 7 == 0 { "(d+1)/(d-2)" } else { "1" }),
            );
        }
        // A zero product never reaches a destination: `[1, 7]` gets id % 5 == 2
        // as a zero coefficient (skipped), the others are nonzero.
        initial.insert(Lattice::key(1, 6), lattice.context.integer(7));
        for id in [5, 6, 7] {
            lattice.explicit.insert([1, id], vec![([-1, id], 1)]);
        }
        let before = PREFIX_MERGED.load(Ordering::Relaxed);
        for arithmetic in arithmetics() {
            let (sequential, _) = run(&lattice, &initial, arithmetic, sequential());
            let progress = sequential.output.as_ref().unwrap().0.progress;
            assert!(progress.cancelled_terms > 50, "{progress:?}");
            for threads in [2, 3, 8] {
                for window_keys in [64, 4096] {
                    let (concurrent, _) = run(
                        &lattice,
                        &initial,
                        arithmetic,
                        OrderedSchedulerOptions {
                            threads,
                            window_keys,
                            ..Default::default()
                        },
                    );
                    assert_eq!(
                        concurrent, sequential,
                        "{arithmetic:?}, {threads} threads, window {window_keys}"
                    );
                }
            }
        }
        // Exact weights took the concurrent prefix merge (the journaled
        // modular arithmetics keep the sequential merge loop), unless the
        // test override runs exact requests as cross-checked modular ones.
        if std::env::var("RUSTRED_TEST_ORDERED_MODULAR")
            .ok()
            .is_none_or(|value| !matches!(value.as_str(), "1" | "sampled" | "polynomial"))
        {
            assert!(PREFIX_MERGED.load(Ordering::Relaxed) - before > 1000);
        }
    }

    /// Two equal weights emit opposite contributions to a key whose step
    /// fails: the key cancels before its turn, so its (speculatively
    /// computed) failure must not surface. An expanded failing key, and a
    /// child above its parent, fail exactly as in the sequential scheduler.
    #[test]
    fn concurrent_failures_are_those_of_the_sequential_scheduler() {
        let mut lattice = Lattice::new(20, 3);
        lattice.explicit = BTreeMap::from([
            ([0, 10], vec![([0, 5], 1), ([0, 4], 1)]),
            ([0, 9], vec![([0, 5], -1), ([0, 4], 2)]),
            ([0, 4], vec![([-1, 0], 1), ([1, 3], 1)]),
            ([0, 1], vec![([-1, 1], 1)]),
            ([1, 3], vec![([-1, 0], -3)]),
        ]);
        lattice.poisoned.insert([0, 5]);
        let initial = BTreeMap::from([
            (Lattice::key(0, 10), lattice.context.one()),
            (Lattice::key(0, 9), lattice.context.one()),
            (Lattice::key(0, 1), lattice.context.one()),
        ]);
        let failing_steps = |lattice: &Lattice| {
            for arithmetic in arithmetics() {
                let (sequential, _) = run(lattice, &initial, arithmetic, sequential());
                for window_keys in [1, 2, 3, 16] {
                    let (concurrent, _) = run(
                        lattice,
                        &initial,
                        arithmetic,
                        OrderedSchedulerOptions {
                            threads: 3,
                            window_keys,
                            ..Default::default()
                        },
                    );
                    assert_eq!(concurrent, sequential, "window {window_keys}");
                }
                assert!(sequential.output.is_ok() || sequential.observations.len() > 1);
            }
        };
        failing_steps(&lattice);
        let (ok, _) = run(
            &lattice,
            &initial,
            OrderedWeightArithmetic::Exact,
            sequential(),
        );
        assert!(
            ok.output.is_ok(),
            "the cancelled poisoned key is never expanded"
        );
        // An expanded failing key.
        lattice.poisoned.insert([0, 4]);
        failing_steps(&lattice);
        // A child above its parent.
        lattice.poisoned.clear();
        lattice.explicit.insert([0, 4], vec![([0, 6], 1)]);
        failing_steps(&lattice);
        let (failed, _) = run(
            &lattice,
            &initial,
            OrderedWeightArithmetic::Exact,
            sequential(),
        );
        assert!(
            failed
                .output
                .unwrap_err()
                .contains("does not strictly decrease")
        );
    }

    /// Every file under `root`, by relative path.
    fn listing(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(&directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    files.push((path.strip_prefix(root).unwrap().to_path_buf(), bytes));
                }
            }
        }
        files.sort();
        files
    }

    /// The counted lookups and inserts of every shard. Shard loading (state,
    /// loaded records, resident bytes, load time) may differ: a worker can
    /// load a shard for a key that then cancels.
    fn counted(statistics: OrderedStepCacheStatistics) -> Vec<(OrderedStepShard, [u64; 5])> {
        statistics
            .shards
            .iter()
            .map(|shard| {
                let counters = [
                    shard.hits,
                    shard.misses,
                    shard.inserts,
                    shard.skipped_inserts,
                    shard.opaque_hits,
                ];
                (shard.shard, counters)
            })
            .filter(|(_, counters)| counters.iter().any(|&count| count > 0))
            .collect()
    }

    /// A cached request on the scheduler's workers does what the sequential
    /// cached request does: same results, observations (with the request's
    /// cache hits and misses), adapter accounts and hit accounting in pop
    /// order, and it leaves the same shard counters and byte-identical saved
    /// files, starting from an empty, a partial and a complete cache.
    /// Its workers also step keys that cancel before their turn; those steps
    /// are neither counted nor recorded.
    #[test]
    fn cached_concurrent_runs_replay_and_record_exactly_the_sequential_steps() {
        let binding = |lattice: &Lattice| {
            OrderedStepCacheBinding::new(
                OrderedStepCacheAdapter::CandidateProgram,
                "ordered parallel lattice",
                &lattice.context,
                None,
            )
        };
        let copy = |from: &Path, label: &str| {
            let target = Scratch::new(label);
            for (path, bytes) in listing(from) {
                let path = target.0.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, bytes).unwrap();
            }
            target
        };
        let caller = std::thread::current().id();
        let (mut speculative, mut replayed) = (0, 0);
        for (seed, poisoned) in [(0, false), (1, false), (2, false), (3, true)] {
            let mut lattice = Lattice::new(40, seed);
            let initial = lattice.initial();
            let (uncached, _) = run(
                &lattice,
                &initial,
                OrderedWeightArithmetic::Exact,
                sequential(),
            );
            if poisoned {
                // The request fails at an expanded key half-way through.
                let middle = &uncached.steps[uncached.steps.len() / 2];
                lattice
                    .poisoned
                    .insert([middle.powers()[0], middle.powers()[1]]);
            }
            for arithmetic in arithmetics() {
                let (uncached, _) = run(&lattice, &initial, arithmetic, sequential());
                assert_eq!(uncached.output.is_err(), poisoned);
                // Saved caches: empty, trained on part of the inputs, and
                // complete (trained on the whole request).
                let empty = Scratch::new("lattice-empty");
                let partial = Scratch::new("lattice-partial");
                let trained =
                    OrderedStepCache::open(&partial.0, binding(&lattice), Default::default())
                        .unwrap();
                let half: BTreeMap<_, _> = initial
                    .iter()
                    .step_by(2)
                    .map(|(key, weight)| (key.clone(), weight.clone()))
                    .collect();
                run_cached(&lattice, &half, arithmetic, sequential(), Some(&trained));
                trained.save().unwrap();
                let complete = Scratch::new("lattice-complete");
                let full =
                    OrderedStepCache::open(&complete.0, binding(&lattice), Default::default())
                        .unwrap();
                run_cached(&lattice, &initial, arithmetic, sequential(), Some(&full));
                full.save().unwrap();
                for start in [&empty, &partial, &complete] {
                    let cached_run = |scheduler: OrderedSchedulerOptions| {
                        let directory = copy(&start.0, "lattice-run");
                        let cache = OrderedStepCache::open(
                            &directory.0,
                            binding(&lattice),
                            Default::default(),
                        )
                        .unwrap();
                        let (record, threads, stepped) =
                            run_cached(&lattice, &initial, arithmetic, scheduler, Some(&cache));
                        let statistics = counted(cache.statistics());
                        cache.save().unwrap();
                        (record, threads, stepped, statistics, listing(&directory.0))
                    };
                    let (sequential, _, _, statistics, files) = cached_run(sequential());
                    // A cached request reproduces the uncached one.
                    match (&sequential.output, &uncached.output) {
                        (Ok((cached, _)), Ok((plain, _))) => {
                            assert_eq!(cached.terms, plain.terms);
                            assert_eq!(cached.nonzero_conditions, plain.nonzero_conditions);
                        }
                        (Err(cached), Err(plain)) => assert_eq!(cached, plain),
                        _ => panic!("cached and uncached requests disagree"),
                    }
                    for (threads, window_keys) in [(2, 1), (3, 3), (8, 64)] {
                        let (concurrent, used, stepped, concurrent_statistics, concurrent_files) =
                            cached_run(OrderedSchedulerOptions {
                                threads,
                                window_keys,
                                ..Default::default()
                            });
                        let context =
                            format!("seed {seed} {arithmetic:?} t{threads} w{window_keys}");
                        assert_eq!(concurrent, sequential, "{context}");
                        assert_eq!(concurrent_statistics, statistics, "{context}");
                        assert_eq!(concurrent_files, files, "{context}");
                        assert!(used.iter().any(|thread| *thread != caller), "{context}");
                        // Steps computed on the workers beyond the expanded
                        // keys that missed: keys that cancelled.
                        let computed = concurrent.steps.len();
                        speculative += stepped.saturating_sub(computed);
                        replayed += concurrent.hits.len();
                    }
                }
            }
        }
        assert!(
            speculative > 0,
            "no key was stepped ahead and then cancelled"
        );
        assert!(replayed > 0, "no step was replayed");
    }

    /// par-merge: the request with the p tuning (phased frontier, pipelined
    /// pre-staged source, no adjoint tail) on `threads` threads.
    fn p_tuned(threads: usize, window_keys: usize) -> OrderedSchedulerOptions {
        OrderedSchedulerOptions {
            threads,
            window_keys,
            profile: OrderedProfile::P,
            ..Default::default()
        }
    }

    /// par-merge: the recorded arithmetics the journaled pass serves.
    fn recorded() -> [OrderedWeightArithmetic; 2] {
        let common = ModularCommon {
            threads: 2,
            ..Default::default()
        };
        [
            OrderedWeightArithmetic::ModularSampled(
                common,
                SampledOptions {
                    batch_points: 4,
                    ..Default::default()
                },
            ),
            OrderedWeightArithmetic::ModularPolynomial(
                common,
                PolynomialOptions {
                    lanes: 2,
                    ..Default::default()
                },
            ),
        ]
    }

    /// `run` with the journaled pass switched on or off on this thread
    /// (window and shard count overrides; 0: the default), returning the
    /// record and the bytes of the traces it recorded.
    fn run_journal(
        lattice: &Lattice,
        initial: &BTreeMap<IntegralKey, Coefficient>,
        arithmetic: OrderedWeightArithmetic,
        scheduler: OrderedSchedulerOptions,
        journal: (bool, usize, usize),
        cache: Option<&OrderedStepCache>,
    ) -> (Record, HashSet<ThreadId>, Vec<Vec<u8>>) {
        super::super::modular::take_recorded_traces();
        super::super::journal::TEST.with(|test| test.set(Some(journal)));
        let (record, threads, _) = run_cached(lattice, initial, arithmetic, scheduler, cache);
        super::super::journal::TEST.with(|test| test.set(None));
        (record, threads, super::super::modular::take_recorded_traces())
    }

    /// par-merge: the journaled forward pass (merges on the workers) records
    /// the sequential trace byte for byte, and reproduces every output,
    /// counter, observation, step account and inspection of the sequential
    /// scheduler, at every thread count, window size and shard count; every
    /// run is repeated to catch an order dependence. The pipelined path
    /// (journal off) records the same trace.
    #[test]
    fn journaled_forward_pass_records_the_sequential_trace() {
        let caller = std::thread::current().id();
        let (mut cancellations, mut journaled) = (0, 0);
        for seed in 0..6 {
            let lattice = Lattice::new(60, seed);
            let initial = lattice.initial();
            for arithmetic in recorded() {
                let (sequential, used, reference) = run_journal(
                    &lattice,
                    &initial,
                    arithmetic,
                    p_tuned(1, 4096),
                    (false, 0, 0),
                    None,
                );
                assert_eq!(used, HashSet::from([caller]));
                assert_eq!(reference.len(), 1, "one recording");
                let output = &sequential.output.as_ref().unwrap().0;
                cancellations +=
                    output.progress.cancelled_terms + output.progress.terminal_cancellations;
                let (pipelined, _, traces) = run_journal(
                    &lattice,
                    &initial,
                    arithmetic,
                    p_tuned(4, 3),
                    (false, 0, 0),
                    None,
                );
                assert_eq!(pipelined, sequential, "seed {seed} pipelined");
                assert_eq!(traces, reference, "seed {seed} pipelined trace");
                for threads in [2, 3, 8] {
                    for window_keys in [1, 2, 5, 64, 4096] {
                        for shards in [1, 2, 64] {
                            for repeat in 0..2 {
                                let context = format!(
                                    "seed {seed} {arithmetic:?} t{threads} w{window_keys} s{shards} r{repeat}"
                                );
                                let (journal, used, traces) = run_journal(
                                    &lattice,
                                    &initial,
                                    arithmetic,
                                    p_tuned(threads, window_keys),
                                    (true, 0, shards),
                                    None,
                                );
                                assert_eq!(journal, sequential, "{context}");
                                assert_eq!(traces, reference, "{context}: trace bytes");
                                assert!(used.iter().any(|thread| *thread != caller), "{context}");
                                journaled += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(journaled > 0);
        assert!(
            cancellations > 20,
            "the fixture must exercise exact erasure ({cancellations})"
        );
    }

    /// opcount1 (piece 8): a channel request (several inputs mixed into one
    /// request, each channel with its own nonzero conditions: grouped rows)
    /// on `scheduler`, the journaled pass switched by `journal`: the
    /// per-channel terminals (zero values left out) and conditions, the
    /// traces the channel replays recorded, and whether the journaled pass
    /// took the request.
    #[allow(clippy::type_complexity)]
    fn run_channels(
        lattice: &Lattice,
        channels: &[BTreeMap<IntegralKey, Coefficient>],
        arithmetic: OrderedWeightArithmetic,
        scheduler: OrderedSchedulerOptions,
        journal: (bool, usize, usize),
    ) -> (
        Vec<(BTreeMap<IntegralKey, Coefficient>, Vec<Coefficient>)>,
        Vec<Vec<u8>>,
        bool,
    ) {
        let one = lattice.context.integer(1);
        let mut mixed = BTreeMap::new();
        for channel in channels {
            for (key, value) in channel {
                if !value.is_zero() {
                    mixed.entry(key.clone()).or_insert_with(|| one.clone());
                }
            }
        }
        let lambdas = (0..channels.len() as u64)
            .map(|k| 1 + mix(0xc4a7 ^ k) % 1_000_003)
            .collect();
        // pbatch1 R1: one distinct echo per channel, returned with its terms.
        let echoes: Vec<[u8; 32]> = (0..channels.len()).map(|k| [k as u8 + 1; 32]).collect();
        super::super::modular_channels_set(channels.to_vec(), lambdas, echoes.clone());
        super::super::modular_channels_set_per_input(true);
        let before = super::super::journal::CHANNEL_RUNS.with(std::cell::Cell::get);
        let (record, _, traces) =
            run_journal(lattice, &mixed, arithmetic, scheduler, journal, None);
        let journaled = super::super::journal::CHANNEL_RUNS.with(std::cell::Cell::get) > before;
        let conditions = super::super::modular_channels_take_out_conditions();
        let terms = super::super::modular_channels_take_out();
        assert!(record.output.is_ok(), "{:?}", record.output);
        assert_eq!(super::super::modular_channels_take_declined(), None);
        let (terms, conditions) = (
            terms.expect("per-channel terminals"),
            conditions.expect("per-channel conditions"),
        );
        assert_eq!(terms.len(), channels.len());
        assert_eq!(
            terms.iter().map(|channel| channel.echo).collect::<Vec<_>>(),
            echoes,
            "each channel's echo comes back with its terms"
        );
        let out = terms
            .into_iter()
            .zip(conditions)
            .map(|(channel, conditions)| {
                let terms = channel
                    .terms
                    .into_iter()
                    .filter(|(_, value)| !value.is_zero())
                    .collect();
                (terms, conditions)
            })
            .collect();
        (out, traces, journaled)
    }

    /// opcount1 (piece 8): a channel request records through the journaled
    /// pass at every thread count, window size and shard count, and gives
    /// every channel exactly the terminals and the nonzero conditions of a
    /// request of its own inputs alone; the per-channel results and the
    /// channel replays' traces (byte for byte) are those of the sequential
    /// scheduler and of the pipelined pass, which the journal never takes.
    #[test]
    fn journaled_channel_requests_equal_their_singles() {
        let mut journaled = 0;
        for seed in 0..4 {
            let lattice = Lattice::new(60, seed);
            let initial = lattice.initial();
            // Three channels: every other input each, and one that holds
            // every input with other coefficients (overlapping programs).
            let mut channels = vec![BTreeMap::new(); 3];
            for (index, (key, value)) in initial.iter().enumerate() {
                channels[index % 2].insert(key.clone(), value.clone());
                channels[2].insert(
                    key.clone(),
                    lattice
                        .context
                        .integer(1 + (mix(seed ^ index as u64) % 5) as i64),
                );
            }
            for arithmetic in recorded() {
                let singles: Vec<_> = channels
                    .iter()
                    .map(|channel| {
                        let (record, _, _) = run_journal(
                            &lattice,
                            channel,
                            arithmetic,
                            p_tuned(1, 4096),
                            (false, 0, 0),
                            None,
                        );
                        let (output, _) = record.output.expect("single request");
                        let terms: BTreeMap<_, _> = output
                            .terms
                            .into_iter()
                            .filter(|(_, value)| !value.is_zero())
                            .collect();
                        (terms, output.nonzero_conditions)
                    })
                    .collect();
                let (sequential, reference, took) = run_channels(
                    &lattice,
                    &channels,
                    arithmetic,
                    p_tuned(1, 4096),
                    (false, 0, 0),
                );
                assert!(!took);
                assert_eq!(
                    sequential, singles,
                    "seed {seed} {arithmetic:?}: channels vs singles"
                );
                assert_eq!(
                    reference.len(),
                    channels.len(),
                    "one replayed trace per channel"
                );
                let (pipelined, traces, took) = run_channels(
                    &lattice,
                    &channels,
                    arithmetic,
                    p_tuned(4, 3),
                    (false, 0, 0),
                );
                assert!(!took);
                assert_eq!(pipelined, sequential, "seed {seed} pipelined");
                assert_eq!(traces, reference, "seed {seed} pipelined traces");
                for threads in [2, 3, 8] {
                    for window_keys in [1, 5, 4096] {
                        for shards in [1, 64] {
                            let context = format!(
                                "seed {seed} {arithmetic:?} t{threads} w{window_keys} s{shards}"
                            );
                            let (journal, traces, took) = run_channels(
                                &lattice,
                                &channels,
                                arithmetic,
                                p_tuned(threads, window_keys),
                                (true, 0, shards),
                            );
                            assert!(took, "{context}: the journaled pass took the request");
                            assert_eq!(journal, sequential, "{context}");
                            assert_eq!(traces, reference, "{context}: trace bytes");
                            journaled += 1;
                        }
                    }
                }
            }
        }
        assert!(journaled > 0);
    }

    /// pbatch1 R1: a channel request whose joint route cannot serve it fails
    /// with the decline recorded, typed (`modular_channels_take_declined`),
    /// on the sequential, pipelined and journaled passes, and leaves nothing
    /// on the thread. Explicit lattice steps: keys A = [0,40] and B = [0,39]
    /// each step to C = [0,30] (coefficient 1) and to a terminal of their
    /// own; C steps to a third terminal.
    #[test]
    fn channel_declines_are_typed_and_leave_no_state() {
        use super::super::ModularChannelDecline as Decline;
        let mut lattice = Lattice::new(60, 0);
        lattice
            .explicit
            .insert([0, 40], vec![([0, 30], 1), ([-1, 0], 1)]);
        lattice
            .explicit
            .insert([0, 39], vec![([0, 30], 1), ([-1, 1], 1)]);
        lattice.explicit.insert([0, 30], vec![([-1, 2], 1)]);
        let a = Lattice::key(0, 40);
        let b = Lattice::key(0, 39);
        let one = lattice.context.integer(1);
        let minus = lattice.context.integer(-1);
        let tail_on = OrderedSchedulerOptions {
            threads: 1,
            window_keys: 4096,
            profile: OrderedProfile::Generic,
            adjoint_tail: true,
            ..Default::default()
        };
        // (case, mixed keys, channels, per input, schedulers, expected decline)
        #[allow(clippy::type_complexity)]
        let cases: Vec<(
            &str,
            Vec<IntegralKey>,
            Vec<BTreeMap<IntegralKey, Coefficient>>,
            bool,
            Vec<(OrderedSchedulerOptions, (bool, usize, usize))>,
            (Decline, Option<usize>),
        )> = vec![
            (
                // A cancels in the mix: 1 * 1 + 1 * (-1).
                "mix vanishes at the probes",
                vec![a.clone()],
                vec![
                    BTreeMap::from([(a.clone(), one.clone())]),
                    BTreeMap::from([(a.clone(), minus.clone())]),
                ],
                true,
                vec![
                    (p_tuned(1, 4096), (false, 0, 0)),
                    (p_tuned(4, 3), (false, 0, 0)),
                    (p_tuned(3, 5), (true, 0, 1)),
                ],
                (Decline::MixVanishesAtProbes, None),
            ),
            (
                // B is no key of the mixed recording.
                "a channel input vanished in the mix",
                vec![a.clone()],
                vec![
                    BTreeMap::from([(a.clone(), one.clone())]),
                    BTreeMap::from([(b.clone(), one.clone())]),
                ],
                true,
                vec![
                    (p_tuned(1, 4096), (false, 0, 0)),
                    (p_tuned(3, 5), (true, 0, 1)),
                ],
                (Decline::InputVanishedInMix, Some(1)),
            ),
            (
                // C's mixed weight 1 * 1 + 1 * (-1) is erased; channel 0's
                // own weight at C is 1: the per-input guard pass refuses.
                "the mix's erasure fails (guard pass)",
                vec![a.clone(), b.clone()],
                vec![
                    BTreeMap::from([(a.clone(), one.clone())]),
                    BTreeMap::from([(b.clone(), minus.clone())]),
                ],
                true,
                vec![
                    (p_tuned(1, 4096), (false, 0, 0)),
                    (p_tuned(4, 3), (false, 0, 0)),
                    (p_tuned(3, 5), (true, 0, 1)),
                ],
                (Decline::MixErasureFails { replay: false }, Some(0)),
            ),
            (
                // The same with joint guards: channel 0's replay checks C.
                "the mix's erasure fails (replay)",
                vec![a.clone(), b.clone()],
                vec![
                    BTreeMap::from([(a.clone(), one.clone())]),
                    BTreeMap::from([(b.clone(), minus.clone())]),
                ],
                false,
                vec![(p_tuned(1, 4096), (false, 0, 0))],
                (Decline::MixErasureFails { replay: true }, Some(0)),
            ),
            (
                "per-channel conditions with the adjoint tail",
                vec![a.clone(), b.clone()],
                vec![
                    BTreeMap::from([(a.clone(), one.clone())]),
                    BTreeMap::from([(b.clone(), one.clone())]),
                ],
                true,
                vec![(tail_on, (false, 0, 0))],
                (Decline::AdjointTail, None),
            ),
        ];
        for (case, mixed, channels, per_input, schedulers, expected) in cases {
            let mixed: BTreeMap<_, _> = mixed.into_iter().map(|key| (key, one.clone())).collect();
            for arithmetic in recorded() {
                for &(scheduler, journal) in &schedulers {
                    let context = format!("{case}: {arithmetic:?} {scheduler:?} {journal:?}");
                    super::super::modular_channels_set(
                        channels.clone(),
                        vec![1, 1],
                        vec![[7u8; 32]; channels.len()],
                    );
                    super::super::modular_channels_set_per_input(per_input);
                    let (record, _, _) =
                        run_journal(&lattice, &mixed, arithmetic, scheduler, journal, None);
                    let declined = super::super::modular_channels_take_declined();
                    let (walk, guards) = super::super::modular_channels_take_seconds();
                    let conditions = super::super::modular_channels_take_out_conditions();
                    let out = super::super::modular_channels_take_out();
                    assert!(record.output.is_err(), "{context}: {:?}", record.output);
                    assert_eq!(declined, Some(expected), "{context}");
                    assert!(out.is_none() && conditions.is_none(), "{context}");
                    assert_eq!((walk, guards), (0.0, 0.0), "{context}");
                    // Nothing is left on the thread for the next request.
                    assert!(super::super::modular::channels::take::<IntegralKey>().is_none());
                    assert_eq!(super::super::modular_channels_take_declined(), None);
                }
            }
        }
        // A good channel request on the same thread right after: replayed,
        // no decline recorded.
        let good = vec![
            BTreeMap::from([(a.clone(), one.clone())]),
            BTreeMap::from([(b.clone(), one.clone())]),
        ];
        let (out, _, _) = run_channels(
            &lattice,
            &good,
            recorded()[0],
            p_tuned(1, 4096),
            (false, 0, 0),
        );
        assert_eq!(out.len(), 2);
    }

    /// memlow3 (batch 3): with a resume directory the journaled pass walks
    /// the request (trace in the request directory, no state inside the walk)
    /// and saves the final state at its end: the record and the trace are the
    /// sequential scheduler's. The same request run again finds the state and
    /// is restored on the pipelined path (the journaled pass declines it): the
    /// walk is skipped, the trace read back is the same, and so are the
    /// terminals, also with the sampled replay's point store cut to its first
    /// half (a replay that stopped there re-imports those batches and replays
    /// the rest). Once committed, nothing of the request is left.
    #[test]
    fn journaled_walk_with_a_resume_directory_saves_its_final_state_for_the_replay() {
        use super::super::{journal, resume};
        let _serial = resume::CALLER_COMMIT_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = std::env::temp_dir().join(format!(
            "rustred-journal-resume-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let journal_runs = || journal::RUNS.with(std::cell::Cell::get);
        fn terminals(record: &Record) -> String {
            let output = &record.output.as_ref().expect("an output").0;
            format!(
                "{:?}",
                (&output.terms, &output.composed, &output.nonzero_conditions)
            )
        }
        let mut cut_stores = 0;
        for seed in 0..3 {
            let lattice = Lattice::new(60, seed);
            let initial = lattice.initial();
            for arithmetic in recorded() {
                let context = format!("seed {seed} {arithmetic:?}");
                let (sequential, _, reference) = run_journal(
                    &lattice,
                    &initial,
                    arithmetic,
                    p_tuned(1, 4096),
                    (false, 0, 0),
                    None,
                );
                // caller commit: the state, trace and point store stay after
                // the result until `commit`.
                resume::set_caller_commit(true);
                resume::TEST_DIR.with(|dir| *dir.borrow_mut() = Some(root.clone()));
                let before = journal_runs();
                let (walked, _, traces) = run_journal(
                    &lattice,
                    &initial,
                    arithmetic,
                    p_tuned(4, 5),
                    (true, 0, 0),
                    None,
                );
                assert_eq!(
                    journal_runs(),
                    before + 1,
                    "{context}: the journaled pass walked"
                );
                assert_eq!(walked, sequential, "{context}");
                assert_eq!(traces, reference, "{context}: trace bytes");
                let requests: Vec<_> = std::fs::read_dir(&root)
                    .expect("the resume root")
                    .flatten()
                    .map(|entry| entry.path())
                    .collect();
                assert_eq!(requests.len(), 1, "{context}: {requests:?}");
                let request = &requests[0];
                assert!(request.join("state.bin").exists(), "{context}: final state");
                assert!(request.join("ops.bin").exists(), "{context}: trace");
                for cut in [false, true] {
                    let store = request.join("samples.jsonl");
                    if cut && let Ok(text) = std::fs::read_to_string(&store) {
                        let lines: Vec<&str> = text.lines().collect();
                        if lines.len() >= 2 {
                            let kept: String = lines[..lines.len() / 2]
                                .iter()
                                .map(|line| format!("{line}\n"))
                                .collect();
                            std::fs::write(&store, kept).expect("the cut point store");
                            cut_stores += 1;
                        }
                    }
                    let before = journal_runs();
                    let (resumed, _, traces) = run_journal(
                        &lattice,
                        &initial,
                        arithmetic,
                        p_tuned(4, 5),
                        (true, 0, 0),
                        None,
                    );
                    assert_eq!(
                        journal_runs(),
                        before,
                        "{context} cut {cut}: restored, not walked"
                    );
                    assert!(
                        resumed.steps.is_empty(),
                        "{context} cut {cut}: the walk was skipped"
                    );
                    assert_eq!(
                        terminals(&resumed),
                        terminals(&sequential),
                        "{context} cut {cut}"
                    );
                    assert_eq!(
                        traces, reference,
                        "{context} cut {cut}: trace bytes read back"
                    );
                }
                resume::TEST_DIR.with(|dir| *dir.borrow_mut() = None);
                resume::set_caller_commit(false);
                assert!(resume::commit() > 0, "{context}: the request was pending");
                let left: Vec<_> = std::fs::read_dir(&root)
                    .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
                    .unwrap_or_default();
                assert!(
                    left.is_empty(),
                    "{context}: left after the commit: {left:?}"
                );
            }
        }
        assert!(
            cut_stores > 0,
            "a sampled replay must have stored batches to cut"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// walk-resume-a: one leg of a resumable request under the resume root
    /// `root` (the caller commits: state and trace stay after a result).
    struct Leg {
        record: Record,
        /// The storage stop the leg raised (a stop or a refusal).
        stop: Option<String>,
        /// The journaled pass ran the leg.
        journaled: bool,
        /// The saves of its journaled walk: (completed phase, inside the
        /// next phase, written).
        saves: Vec<(usize, bool, bool)>,
        /// The cadence its journaled walk used (`None`: no saves).
        cadence_used: Option<super::super::resume::JournalCadence>,
    }

    /// walk-resume-a: the save settings of a [`resumable_leg`].
    #[derive(Clone, Default)]
    struct LegOptions {
        /// The journaled walk's cadence (`None`: it saves nothing while it
        /// runs, as without save settings).
        cadence: Option<super::super::resume::JournalCadence>,
        /// Stop after this window of the leg's journaled walk (saving first
        /// when a state can be written); needs a cadence.
        stop_window: Option<usize>,
        /// The sequential walk saves inside its phases every n keys and
        /// stops after its first such save.
        sequential_stop_every: Option<usize>,
        /// The journaled walk's closure byte bound (`Some(None)`: none).
        bound: Option<Option<u64>>,
        /// Create the cadence's stop flag at the start of this window of the
        /// journaled walk.
        raise_flag_at: Option<usize>,
        /// The phases whose in-phase saves the kernel refuses.
        refused_phases: Vec<usize>,
        /// Every save of the journaled walk is refused (no state written).
        save_fails: bool,
        /// The stop flag of the sequential and pipelined walks
        /// (`RUSTRED_RESUME_STOP_FLAG`).
        flag: Option<PathBuf>,
    }

    #[allow(clippy::too_many_arguments)]
    fn resumable_leg(
        lattice: &Lattice,
        initial: &BTreeMap<IntegralKey, Coefficient>,
        arithmetic: OrderedWeightArithmetic,
        scheduler: OrderedSchedulerOptions,
        journal: (bool, usize, usize),
        root: &Path,
        options: &LegOptions,
    ) -> Leg {
        use super::super::{journal as j, resume};
        resume::TEST_DIR.with(|dir| *dir.borrow_mut() = Some(root.to_path_buf()));
        resume::TEST_CADENCE.with(|cadence| *cadence.borrow_mut() = Some(options.cadence.clone()));
        j::TEST_STOP_WINDOW.with(|window| window.set(options.stop_window));
        resume::TEST_INPHASE_KEYS.with(|keys| keys.set(options.sequential_stop_every));
        resume::TEST_STOP_INPHASE.with(|stop| stop.set(options.sequential_stop_every.is_some()));
        j::TEST_BOUND.with(|bound| bound.set(options.bound));
        j::TEST_RAISE_FLAG_AT_WINDOW.with(|window| window.set(options.raise_flag_at));
        j::TEST_SAVE_FAILS.with(|fails| fails.set(options.save_fails));
        REFUSED_PHASES.with(|phases| phases.borrow_mut().clone_from(&options.refused_phases));
        resume::TEST_STOP_FLAG.with(|flag| flag.borrow_mut().clone_from(&options.flag));
        j::TEST_SAVES.with(|saves| saves.borrow_mut().clear());
        j::TEST_CADENCE_USED.with(|used| *used.borrow_mut() = None);
        let _ = resume::take_storage_stop();
        let before = j::RUNS.with(std::cell::Cell::get);
        let (record, _, _) = run_journal(lattice, initial, arithmetic, scheduler, journal, None);
        let journaled = j::RUNS.with(std::cell::Cell::get) > before;
        let stop = resume::take_storage_stop();
        resume::TEST_DIR.with(|dir| *dir.borrow_mut() = None);
        resume::TEST_CADENCE.with(|cadence| *cadence.borrow_mut() = None);
        j::TEST_STOP_WINDOW.with(|window| window.set(None));
        resume::TEST_INPHASE_KEYS.with(|keys| keys.set(None));
        resume::TEST_STOP_INPHASE.with(|stop| stop.set(false));
        j::TEST_BOUND.with(|bound| bound.set(None));
        j::TEST_RAISE_FLAG_AT_WINDOW.with(|window| window.set(None));
        j::TEST_SAVE_FAILS.with(|fails| fails.set(false));
        REFUSED_PHASES.with(|phases| phases.borrow_mut().clear());
        resume::TEST_STOP_FLAG.with(|flag| *flag.borrow_mut() = None);
        Leg {
            record,
            stop,
            journaled,
            saves: j::TEST_SAVES.with(|saves| std::mem::take(&mut *saves.borrow_mut())),
            cadence_used: j::TEST_CADENCE_USED.with(|used| used.borrow_mut().take()),
        }
    }

    /// walk-resume-a: the one request directory under `root`, with its
    /// state.bin and ops.bin when they exist.
    fn request_files(root: &Path) -> (PathBuf, Option<Vec<u8>>, Option<Vec<u8>>) {
        let dirs: Vec<PathBuf> = std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        assert_eq!(dirs.len(), 1, "one request directory: {dirs:?}");
        let dir = dirs[0].clone();
        let state = std::fs::read(dir.join("state.bin")).ok();
        let ops = std::fs::read(dir.join("ops.bin")).ok();
        (dir, state, ops)
    }

    /// walk-resume-a: a fresh resume root (pending commits dropped).
    fn fresh_root(root: &Path) {
        let _ = super::super::resume::commit();
        let _ = std::fs::remove_dir_all(root);
    }

    fn resumed_terminals(record: &Record) -> String {
        let output = &record.output.as_ref().expect("an output").0;
        format!(
            "{:?}",
            (&output.terms, &output.composed, &output.nonzero_conditions)
        )
    }

    /// walk-resume-a, test plan item 1 (design A). The journaled walk with a
    /// resume directory, against the sequential walk's final state.bin and
    /// ops.bin and its terminals, composed terms and conditions (the
    /// reference), over seeds 0..8, the sampled and polynomial recorders,
    /// 2 and 4 threads, windows of 1, 5 and 4,096 keys and 1 or 16 shards:
    /// - uninterrupted without saves, and with saves at every window and
    ///   every phase end: byte-identical;
    /// - stopped at one window boundary (the first and the last window of
    ///   every phase and two drawn at random; a stop in phase 0 keeps no
    ///   state), then restored (on the journaled pass when a state was
    ///   saved): byte-identical;
    /// - chains of 2 to 5 stops at random window boundaries: byte-identical;
    /// - cross restores of a state saved inside a phase: continued at one
    ///   thread (sequential) and at 8 threads with another window, shard
    ///   count and a closure byte bound of one byte; and a state the
    ///   sequential walk saved inside a phase continued on the journaled
    ///   pass: byte-identical.
    #[test]
    fn journaled_walk_resumes_at_window_boundaries_byte_identically() {
        use super::super::journal;
        use super::super::resume::{self, JournalCadence};
        let _serial = resume::CALLER_COMMIT_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _stops = resume::STORAGE_STOP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = std::env::temp_dir().join(format!(
            "rustred-walk-resume-a-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        resume::set_caller_commit(true);
        let every_window = JournalCadence {
            inphase_seconds: Some(0.0),
            phase_end_seconds: Some(0.0),
            ..Default::default()
        };
        let stops_only = JournalCadence::default();
        let mut state = 0x7761_6c6b_2d72_6573u64;
        let mut draw = move |n: usize| -> usize {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 33) as usize) % n.max(1)
        };
        let (mut inside, mut in_phase0, mut chains, mut crosses, mut sequential_states) =
            (0, 0, 0, 0, 0);
        for seed in 0..8 {
            let lattice = Lattice::new(60, seed);
            let initial = lattice.initial();
            for arithmetic in recorded() {
                fresh_root(&root);
                let reference = resumable_leg(
                    &lattice,
                    &initial,
                    arithmetic,
                    p_tuned(1, 4096),
                    (false, 0, 0),
                    &root,
                    &LegOptions::default(),
                );
                assert!(reference.stop.is_none() && !reference.journaled);
                let (_, ref_state, ref_ops) = request_files(&root);
                let (ref_state, ref_ops) = (
                    ref_state.expect("the final state"),
                    ref_ops.expect("the trace"),
                );
                let ref_terms = resumed_terminals(&reference.record);
                let check = |what: &str, leg: &Leg| {
                    assert!(leg.stop.is_none(), "{what}: stopped: {:?}", leg.stop);
                    assert_eq!(resumed_terminals(&leg.record), ref_terms, "{what}: terms");
                    let (_, state, ops) = request_files(&root);
                    assert!(
                        state.as_deref() == Some(&ref_state[..]),
                        "{what}: final state.bin differs ({:?} against {} bytes)",
                        state.as_ref().map(Vec::len),
                        ref_state.len()
                    );
                    assert!(
                        ops.as_deref() == Some(&ref_ops[..]),
                        "{what}: ops.bin differs ({:?} against {} bytes)",
                        ops.as_ref().map(Vec::len),
                        ref_ops.len()
                    );
                };
                for threads in [2, 4] {
                    for window_keys in [1, 5, 4096] {
                        for shards in [1, 16] {
                            let context = format!(
                                "seed {seed} {arithmetic:?} t{threads} w{window_keys} s{shards}"
                            );
                            let scheduler = p_tuned(threads, window_keys);
                            let config = (true, 0, shards);
                            let leg = |options: &LegOptions| {
                                resumable_leg(
                                    &lattice, &initial, arithmetic, scheduler, config, &root,
                                    options,
                                )
                            };
                            fresh_root(&root);
                            let plain = leg(&LegOptions::default());
                            assert!(plain.journaled, "{context}");
                            check(&format!("{context} uninterrupted"), &plain);
                            let phases: Vec<usize> =
                                journal::TEST_WINDOW_PHASES.with(|phases| phases.borrow().clone());
                            let windows = phases.len();
                            assert!(windows > 0, "{context}");
                            fresh_root(&root);
                            let saved = leg(&LegOptions {
                                cadence: Some(every_window.clone()),
                                ..Default::default()
                            });
                            check(&format!("{context} saves at every window"), &saved);
                            // One stop: the first and last window of every
                            // phase, and two at random.
                            let mut points = BTreeSet::new();
                            for (at, phase) in phases.iter().enumerate() {
                                if at == 0 || phases[at - 1] != *phase {
                                    points.insert(at + 1);
                                }
                                if at + 1 == windows || phases[at + 1] != *phase {
                                    points.insert(at + 1);
                                }
                            }
                            points.insert(1 + draw(windows));
                            points.insert(1 + draw(windows));
                            let mut inside_point = None;
                            for &stop in &points {
                                let phase = phases[stop - 1];
                                let what = format!("{context} stop at window {stop} of {windows} (phase {phase})");
                                fresh_root(&root);
                                let first = leg(&LegOptions {
                                    cadence: Some(stops_only.clone()),
                                    stop_window: Some(stop),
                                    ..Default::default()
                                });
                                let stopped = first.stop.as_deref().expect("a stop");
                                assert!(first.record.output.is_err(), "{what}");
                                if phase == 0 {
                                    assert!(stopped.contains("no state inside phase 0"), "{what}: {stopped}");
                                    in_phase0 += 1;
                                } else {
                                    assert!(
                                        stopped.contains(&format!("state saved inside phase {phase}")),
                                        "{what}: {stopped}"
                                    );
                                    inside += 1;
                                    inside_point.get_or_insert(stop);
                                }
                                let second = leg(&LegOptions::default());
                                assert!(second.journaled, "{what}: the journaled pass continued");
                                check(&what, &second);
                            }
                            // Chains of 2 to 5 stops.
                            fresh_root(&root);
                            let legs = 2 + draw(4);
                            let mut done = false;
                            for k in 0..legs {
                                let stop = 1 + draw(windows / legs + 1);
                                let next = leg(&LegOptions {
                                    cadence: Some(stops_only.clone()),
                                    stop_window: Some(stop),
                                    ..Default::default()
                                });
                                if next.stop.is_none() {
                                    check(&format!("{context} chain leg {k} ended"), &next);
                                    done = true;
                                    break;
                                }
                            }
                            if !done {
                                let last = leg(&LegOptions::default());
                                check(&format!("{context} chain of {legs} stops"), &last);
                            }
                            chains += 1;
                            // Cross restores of a state saved inside a phase.
                            if let Some(stop) = inside_point {
                                for (other, other_config, bound) in [
                                    (p_tuned(1, 4096), (false, 0, 0), None),
                                    (p_tuned(8, 3), (true, 0, 64), Some(Some(1))),
                                ] {
                                    fresh_root(&root);
                                    let first = leg(&LegOptions {
                                        cadence: Some(stops_only.clone()),
                                        stop_window: Some(stop),
                                        ..Default::default()
                                    });
                                    assert!(first.stop.is_some(), "{context}");
                                    let second = resumable_leg(
                                        &lattice,
                                        &initial,
                                        arithmetic,
                                        other,
                                        other_config,
                                        &root,
                                        &LegOptions {
                                            bound,
                                            ..Default::default()
                                        },
                                    );
                                    assert_eq!(second.journaled, other.threads > 1, "{context}");
                                    check(
                                        &format!("{context} window {stop} state continued at {} threads", other.threads),
                                        &second,
                                    );
                                    crosses += 1;
                                }
                            }
                        }
                    }
                }
                // A state the sequential walk saved inside a phase, continued
                // on the journaled pass.
                for every in [7, 23, 61] {
                    fresh_root(&root);
                    let first = resumable_leg(
                        &lattice,
                        &initial,
                        arithmetic,
                        p_tuned(1, 4096),
                        (false, 0, 0),
                        &root,
                        &LegOptions {
                            sequential_stop_every: Some(every),
                            ..Default::default()
                        },
                    );
                    let Some(stopped) = first.stop else {
                        continue;
                    };
                    assert!(stopped.contains("inside a phase"), "{stopped}");
                    let second = resumable_leg(
                        &lattice,
                        &initial,
                        arithmetic,
                        p_tuned(4, 5),
                        (true, 0, 16),
                        &root,
                        &LegOptions::default(),
                    );
                    assert!(second.journaled, "seed {seed}: the journaled pass continued");
                    check(&format!("seed {seed} {arithmetic:?} sequential state every {every}"), &second);
                    sequential_states += 1;
                }
            }
        }
        resume::set_caller_commit(false);
        fresh_root(&root);
        assert!(
            inside > 0 && in_phase0 > 0 && chains > 0 && crosses > 0 && sequential_states > 0,
            "coverage: {inside} stops inside phases, {in_phase0} in phase 0, {chains} chains, {crosses} cross \
             restores, {sequential_states} sequential states"
        );
        eprintln!(
            "walk-resume-a coverage: {inside} stops inside phases, {in_phase0} in phase 0, {chains} chains, {crosses} \
             cross restores, {sequential_states} sequential states"
        );
    }

    /// walk-resume-a, test plan item 3: refusals of a restore on the
    /// journaled pass are loud (an error, a storage stop naming the cause,
    /// the directory kept): a state saved with another probe seed (both
    /// ways), a trace cut below the saved count, one flipped byte in the
    /// trace prefix, one flipped byte in the state, a v1 state without
    /// RUSTRED_RESUME_ACCEPT_V1, a sampled shard on a state saved during the
    /// walk. A state saved with a seed is accepted by the same seed (byte
    /// identical to that seed's uninterrupted run), and a channel request
    /// with a resume directory and save settings writes no state.
    #[test]
    fn journaled_resume_refusals_are_loud_and_keep_the_directory() {
        use super::super::journal;
        use super::super::resume::{self, JournalCadence};
        let _serial = resume::CALLER_COMMIT_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _stops = resume::STORAGE_STOP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = std::env::temp_dir().join(format!(
            "rustred-walk-resume-a-refusals-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        resume::set_caller_commit(true);
        let lattice = Lattice::new(60, 3);
        let initial = lattice.initial();
        let scheduler = p_tuned(4, 5);
        let config = (true, 0, 16);
        let with_seed = |arithmetic: OrderedWeightArithmetic, seed: u64| match arithmetic {
            OrderedWeightArithmetic::ModularSampled(common, options) => {
                OrderedWeightArithmetic::ModularSampled(ModularCommon { seed, ..common }, options)
            }
            OrderedWeightArithmetic::ModularPolynomial(common, options) => {
                OrderedWeightArithmetic::ModularPolynomial(ModularCommon { seed, ..common }, options)
            }
            other => other,
        };
        let default_seed = ModularCommon::default().seed;
        for arithmetic in recorded() {
            let leg = |arithmetic: OrderedWeightArithmetic, options: &LegOptions| {
                resumable_leg(&lattice, &initial, arithmetic, scheduler, config, &root, options)
            };
            // A window of the walk inside phase 1 or later.
            fresh_root(&root);
            let plain = leg(arithmetic, &LegOptions::default());
            assert!(plain.stop.is_none());
            let phases: Vec<usize> = journal::TEST_WINDOW_PHASES.with(|phases| phases.borrow().clone());
            let stop = 1 + phases.iter().position(|&phase| phase >= 1).expect("a window in phase 1");
            let stopped = |arithmetic: OrderedWeightArithmetic| {
                fresh_root(&root);
                let first = leg(
                    arithmetic,
                    &LegOptions {
                        cadence: Some(JournalCadence::default()),
                        stop_window: Some(stop),
                        ..Default::default()
                    },
                );
                assert!(
                    first.stop.as_deref().is_some_and(|stop| stop.contains("state saved inside phase")),
                    "{:?}",
                    first.stop
                );
            };
            // Gate point 6: the directory is kept byte for byte (state.bin
            // and ops.bin as before the refused leg, compared by content).
            let refused = |what: &str, restored: OrderedWeightArithmetic, cause: &str| {
                let (_, state_before, ops_before) = request_files(&root);
                assert!(state_before.is_some() && ops_before.is_some(), "{what}: a saved state");
                let leg = leg(restored, &LegOptions::default());
                assert!(leg.record.output.is_err(), "{what}: refused");
                let stop = leg.stop.as_deref().unwrap_or_else(|| panic!("{what}: a storage stop"));
                assert!(stop.contains(cause), "{what}: the cause ({cause}) named: {stop}");
                let (_, state, ops) = request_files(&root);
                assert!(
                    state == state_before && ops == ops_before,
                    "{what}: the directory is kept unchanged"
                );
                leg
            };
            let context = format!("{arithmetic:?}");
            // Another seed, both ways; the same seed is accepted.
            let other = with_seed(arithmetic, 0x5eed);
            assert_ne!(0x5eed, default_seed);
            for (saved, restored, accepted) in [
                (arithmetic, other, false),
                (other, arithmetic, false),
                (other, with_seed(arithmetic, 0x5eee), false),
                (other, other, true),
            ] {
                stopped(saved);
                if accepted {
                    let second = leg(restored, &LegOptions::default());
                    assert!(second.stop.is_none(), "{context}: {:?}", second.stop);
                    let (_, state, ops) = request_files(&root);
                    fresh_root(&root);
                    let reference = leg(other, &LegOptions::default());
                    assert_eq!(resumed_terminals(&second.record), resumed_terminals(&reference.record));
                    let (_, ref_state, ref_ops) = request_files(&root);
                    assert!(state == ref_state && ops == ref_ops, "{context}: same seed, same bytes");
                } else {
                    refused(
                        &format!("{context} another seed"),
                        restored,
                        "made by another program, library, target selection or probe seed",
                    );
                }
            }
            // The trace cut below the saved count.
            stopped(arithmetic);
            let (dir, _, ops) = request_files(&root);
            let ops = ops.expect("a trace");
            std::fs::write(dir.join("ops.bin"), &ops[..ops.len() - 8]).unwrap();
            refused(&format!("{context} cut trace"), arithmetic, "the saved state needs");
            // One flipped byte in the trace prefix.
            stopped(arithmetic);
            let (dir, _, ops) = request_files(&root);
            let mut ops = ops.expect("a trace");
            let middle = ops.len() / 2;
            ops[middle] ^= 0x10;
            std::fs::write(dir.join("ops.bin"), &ops).unwrap();
            refused(
                &format!("{context} flipped trace byte"),
                arithmetic,
                "do not match the saved state",
            );
            // One flipped byte in the state.
            stopped(arithmetic);
            let (dir, state, _) = request_files(&root);
            let mut state = state.expect("a state");
            let at = state.len() / 2;
            state[at] ^= 0x01;
            std::fs::write(dir.join("state.bin"), &state).unwrap();
            refused(
                &format!("{context} flipped state byte"),
                arithmetic,
                "does not match its own digest",
            );
            // A v1 state (the v1 magic) without RUSTRED_RESUME_ACCEPT_V1.
            stopped(arithmetic);
            let (dir, state, _) = request_files(&root);
            let mut state = state.expect("a state");
            state[..resume::RESUME_VERSION.len()].copy_from_slice(resume::RESUME_VERSION.as_bytes());
            std::fs::write(dir.join("state.bin"), &state).unwrap();
            refused(&format!("{context} v1 state"), arithmetic, "format v1 state");
            // A sampled shard on a state saved during the walk.
            if !matches!(arithmetic, OrderedWeightArithmetic::ModularSampled(..)) {
                continue;
            }
            stopped(arithmetic);
            super::super::modular::SAMPLED_SHARD_TEST.with(|shard| {
                *shard.borrow_mut() = Some(Ok(super::super::modular::SampledShard {
                    index: 0,
                    count: 2,
                    primes: 2,
                    stop: None,
                }))
            });
            // Gate point 2: the refusal is a storage stop (reduce-files: exit
            // 3, no row), the directory kept unchanged.
            let shard = refused(
                &format!("{context} sampled shard on a mid-walk state"),
                arithmetic,
                "saved during the walk",
            );
            super::super::modular::SAMPLED_SHARD_TEST.with(|shard| *shard.borrow_mut() = None);
            let message = format!("{:?}", shard.record.output);
            assert!(
                message.contains("refused before any walk") && message.contains("saved during the walk"),
                "{context}: {message}"
            );
            assert!(
                shard.stop.as_deref().is_some_and(|stop| stop.contains("refused before any walk")),
                "{context}: {:?}",
                shard.stop
            );
        }
        // A channel request with a resume directory and save settings: no
        // state is written (it is not resumable).
        fresh_root(&root);
        let mut channels = vec![BTreeMap::new(); 2];
        for (index, (key, value)) in initial.iter().enumerate() {
            channels[index % 2].insert(key.clone(), value.clone());
        }
        resume::TEST_DIR.with(|dir| *dir.borrow_mut() = Some(root.clone()));
        resume::TEST_CADENCE.with(|cadence| {
            *cadence.borrow_mut() = Some(Some(JournalCadence {
                inphase_seconds: Some(0.0),
                phase_end_seconds: Some(0.0),
                ..Default::default()
            }))
        });
        let (_, _, took) = run_channels(&lattice, &channels, recorded()[0], scheduler, config);
        resume::TEST_DIR.with(|dir| *dir.borrow_mut() = None);
        resume::TEST_CADENCE.with(|cadence| *cadence.borrow_mut() = None);
        assert!(took, "the journaled pass took the channel request");
        let states: Vec<_> = std::fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().join("state.bin").exists())
            .collect();
        assert!(states.is_empty(), "a channel request saved a state: {states:?}");
        resume::set_caller_commit(false);
        fresh_root(&root);
    }

    /// walk-resume-a, gate points 1, 3, 4, 5, 6 and P: the save settings and
    /// the stop flag on the journaled walk (2 threads with windows of 1 key
    /// and 1 shard, 4 threads with windows of 5 keys and 16 shards), against
    /// the sequential walk's final state.bin, ops.bin and terminals:
    /// - phase-end saves only, and in-phase saves every n keys: the saves
    ///   where they are due, byte-identical results;
    /// - a chain of stops after every in-phase save (every n keys): a NEW
    ///   state after each stop, byte-identical at the end;
    /// - a stop after each phase but the last (`stop_after_phase`): the
    ///   state of that phase, then restored with no settings: the default
    ///   cadence (phase ends every RUSTRED_RESUME_SECONDS), byte-identical;
    /// - the stop flag raised inside phase >= 1: a state saved inside it,
    ///   restored byte-identically; raised in phase 0 or a refused phase: it
    ///   waits for the phase end and saves there; in a refused last phase
    ///   the walk ends with its final result;
    /// - refused saves: the flag stops and says that no state was written
    ///   (none on disk); a stop after a save inside a phase does not stop;
    ///   a restart sets the trace aside and its commit removes the request
    ///   directory with it;
    /// - the sequential and the pipelined walks with the stop flag
    ///   (`RUSTRED_RESUME_STOP_FLAG`) raised from the start: they stop at
    ///   the end of phase 0 with its state and continue byte-identically.
    #[test]
    fn journaled_save_settings_and_the_stop_flag() {
        use super::super::resume::{self, JournalCadence};
        let _serial = resume::CALLER_COMMIT_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _stops = resume::STORAGE_STOP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = std::env::temp_dir().join(format!(
            "rustred-walk-resume-a-settings-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let flag = root.with_extension("flag");
        let lower = |flag: &Path| {
            let _ = std::fs::remove_file(flag);
        };
        lower(&flag);
        resume::set_caller_commit(true);
        let phases_total = PHASES as usize;
        let saved_phase = |root: &Path| {
            let (dir, _, _) = request_files(root);
            resume::saved_phase(&dir.join("state.bin"))
        };
        let (mut flag_stops, mut deferred, mut chain_stops, mut orphans) = (0, 0, 0, 0);
        for seed in [3, 5] {
            let lattice = Lattice::new(60, seed);
            let initial = lattice.initial();
            for arithmetic in recorded() {
                fresh_root(&root);
                let reference = resumable_leg(
                    &lattice,
                    &initial,
                    arithmetic,
                    p_tuned(1, 4096),
                    (false, 0, 0),
                    &root,
                    &LegOptions::default(),
                );
                assert!(reference.stop.is_none() && !reference.journaled);
                let (_, ref_state, ref_ops) = request_files(&root);
                let (ref_state, ref_ops) = (
                    ref_state.expect("the final state"),
                    ref_ops.expect("the trace"),
                );
                let ref_terms = resumed_terminals(&reference.record);
                let check = |what: &str, leg: &Leg| {
                    assert!(leg.stop.is_none(), "{what}: stopped: {:?}", leg.stop);
                    assert_eq!(resumed_terminals(&leg.record), ref_terms, "{what}: terms");
                    let (_, state, ops) = request_files(&root);
                    assert!(state.as_deref() == Some(&ref_state[..]), "{what}: final state.bin differs");
                    assert!(ops.as_deref() == Some(&ref_ops[..]), "{what}: ops.bin differs");
                };
                // The sequential (1 thread) and pipelined (2 threads) walks
                // with the stop flag raised from the start.
                for threads in [1, 2] {
                    let what = format!("seed {seed} {arithmetic:?} t{threads} unjournaled flag");
                    let walk = |options: &LegOptions| {
                        resumable_leg(
                            &lattice,
                            &initial,
                            arithmetic,
                            p_tuned(threads, 4096),
                            (false, 0, 0),
                            &root,
                            options,
                        )
                    };
                    fresh_root(&root);
                    std::fs::write(&flag, b"").unwrap();
                    let first = walk(&LegOptions {
                        flag: Some(flag.clone()),
                        ..Default::default()
                    });
                    lower(&flag);
                    assert!(!first.journaled, "{what}");
                    let stop = first.stop.as_deref().unwrap_or_else(|| panic!("{what}: a stop"));
                    assert!(
                        stop.contains("stopped by the stop flag") && stop.contains("state saved after phase 0"),
                        "{what}: {stop}"
                    );
                    assert_eq!(saved_phase(&root), Some(0), "{what}");
                    check(&what, &walk(&LegOptions::default()));
                    flag_stops += 1;
                }
                for (threads, window_keys, shards) in [(2, 1, 1), (4, 5, 16)] {
                    let context = format!("seed {seed} {arithmetic:?} t{threads} w{window_keys} s{shards}");
                    let scheduler = p_tuned(threads, window_keys);
                    let config = (true, 0, shards);
                    let leg = |options: &LegOptions| {
                        resumable_leg(&lattice, &initial, arithmetic, scheduler, config, &root, options)
                    };
                    fresh_root(&root);
                    let plain = leg(&LegOptions::default());
                    assert!(plain.journaled, "{context}");
                    check(&format!("{context} uninterrupted"), &plain);
                    // Gate point 1: no settings, no restore: no saves.
                    assert_eq!(plain.cadence_used, None, "{context}");
                    assert!(plain.saves.is_empty(), "{context}");
                    let phases: Vec<usize> =
                        super::super::journal::TEST_WINDOW_PHASES.with(|phases| phases.borrow().clone());
                    let first_window = |phase: usize| phases.iter().position(|&p| p == phase).map(|at| at + 1);
                    let processed = plain.record.output.as_ref().expect("an output").0.progress.processed_keys;
                    let every = (processed / 4).max(1);
                    // Phase-end saves only.
                    fresh_root(&root);
                    let ends = leg(&LegOptions {
                        cadence: Some(JournalCadence {
                            phase_end_seconds: Some(0.0),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                    check(&format!("{context} phase-end saves"), &ends);
                    let expected: Vec<_> = (0..phases_total - 1).map(|phase| (phase, false, true)).collect();
                    assert_eq!(ends.saves, expected, "{context} phase-end saves");
                    // In-phase saves every `every` keys.
                    fresh_root(&root);
                    let keyed = leg(&LegOptions {
                        cadence: Some(JournalCadence {
                            inphase_keys: Some(every),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                    check(&format!("{context} saves every {every} keys"), &keyed);
                    assert!(
                        !keyed.saves.is_empty() && keyed.saves.iter().all(|&(_, inside, wrote)| inside && wrote),
                        "{context}: {:?}",
                        keyed.saves
                    );
                    // A chain of stops after every in-phase save: a new state
                    // after each.
                    fresh_root(&root);
                    let chained = LegOptions {
                        cadence: Some(JournalCadence {
                            inphase_keys: Some(every),
                            stop_inphase: true,
                            ..Default::default()
                        }),
                        ..Default::default()
                    };
                    let mut last_state: Option<Vec<u8>> = None;
                    let mut links = 0;
                    loop {
                        let next = leg(&chained);
                        let Some(stop) = next.stop.as_deref() else {
                            check(&format!("{context} chain of {links} in-phase stops"), &next);
                            break;
                        };
                        assert!(
                            stop.contains("stopped after a save inside a phase") && stop.contains("state saved inside phase"),
                            "{context}: {stop}"
                        );
                        let (_, state, _) = request_files(&root);
                        let state = state.expect("a state after each stop");
                        assert!(last_state.as_ref() != Some(&state), "{context}: a NEW state after stop {links}");
                        last_state = Some(state);
                        links += 1;
                        assert!(links <= 64, "{context}: the chain ends");
                    }
                    assert!(links > 0, "{context}: the chain stopped");
                    chain_stops += links;
                    // A stop after each phase but the last, then a restore
                    // without settings (gate point 1: phase ends every
                    // RUSTRED_RESUME_SECONDS).
                    for phase in 0..phases_total - 1 {
                        let what = format!("{context} stop after phase {phase}");
                        fresh_root(&root);
                        let first = leg(&LegOptions {
                            cadence: Some(JournalCadence {
                                stop_after_phase: Some(phase),
                                ..Default::default()
                            }),
                            ..Default::default()
                        });
                        let stop = first.stop.as_deref().unwrap_or_else(|| panic!("{what}: a stop"));
                        assert!(stop.contains("stopped after a saved phase"), "{what}: {stop}");
                        assert_eq!(saved_phase(&root), Some(phase), "{what}");
                        let second = leg(&LegOptions::default());
                        assert!(second.journaled, "{what}");
                        assert_eq!(
                            second.cadence_used,
                            Some(JournalCadence {
                                phase_end_seconds: Some(resume::interval()),
                                ..Default::default()
                            }),
                            "{what}: the default cadence after a restore"
                        );
                        check(&what, &second);
                    }
                    // The stop flag raised inside phase >= 1 (its second
                    // window when it has one): a state saved inside it.
                    let flagged = |raise_at: usize, refused: Vec<usize>, save_fails: bool| {
                        lower(&flag);
                        fresh_root(&root);
                        let first = leg(&LegOptions {
                            cadence: Some(JournalCadence {
                                stop_flag: Some(flag.clone()),
                                ..Default::default()
                            }),
                            raise_flag_at: Some(raise_at),
                            refused_phases: refused,
                            save_fails,
                            ..Default::default()
                        });
                        assert!(flag.exists(), "{context}: the flag was raised");
                        lower(&flag);
                        first
                    };
                    let inside = (1..phases_total).find_map(|phase| {
                        let at = first_window(phase)?;
                        Some(if phases.get(at) == Some(&phase) { at + 1 } else { at })
                    });
                    if let Some(at) = inside {
                        let phase = phases[at - 1];
                        let what = format!("{context} flag at window {at} (phase {phase})");
                        let first = flagged(at, Vec::new(), false);
                        let stop = first.stop.as_deref().unwrap_or_else(|| panic!("{what}: a stop"));
                        assert!(
                            stop.contains("stopped by the stop flag")
                                && stop.contains(&format!("state saved inside phase {phase}")),
                            "{what}: {stop}"
                        );
                        assert_eq!(saved_phase(&root), Some(phase - 1), "{what}");
                        assert_eq!(first.saves, vec![(phase - 1, true, true)], "{what}");
                        check(&what, &leg(&LegOptions::default()));
                        flag_stops += 1;
                        // Gate point 3: the same with a refused save: the
                        // stop says so, no state is on disk; the restart
                        // sets the trace aside, and the commit removes it.
                        let what = format!("{what}, save refused");
                        let first = flagged(at, Vec::new(), true);
                        let stop = first.stop.as_deref().unwrap_or_else(|| panic!("{what}: a stop"));
                        assert!(
                            stop.contains(&format!("NO state written inside phase {phase}")),
                            "{what}: {stop}"
                        );
                        assert_eq!(first.saves, vec![(phase - 1, true, false)], "{what}");
                        let (_, state, ops) = request_files(&root);
                        assert!(state.is_none(), "{what}: no state");
                        let traced = ops.is_some_and(|ops| !ops.is_empty());
                        let second = leg(&LegOptions::default());
                        check(&what, &second);
                        let (dir, _, _) = request_files(&root);
                        let orphan = std::fs::read_dir(&dir).unwrap().flatten().any(|entry| {
                            entry.file_name().to_string_lossy().starts_with("ops.bin.orphan-")
                        });
                        assert_eq!(orphan, traced, "{what}: a written trace is set aside");
                        orphans += usize::from(orphan);
                        assert!(resume::commit() >= 1, "{what}");
                        assert!(!dir.exists(), "{what}: the commit removed the directory with the set-aside trace");
                    }
                    // A stop after each in-phase save that is refused: no stop.
                    fresh_root(&root);
                    let refused_saves = leg(&LegOptions {
                        save_fails: true,
                        ..chained.clone()
                    });
                    check(&format!("{context} refused in-phase saves"), &refused_saves);
                    assert!(
                        !refused_saves.saves.is_empty()
                            && refused_saves.saves.iter().all(|&(_, inside, wrote)| inside && !wrote),
                        "{context}: {:?}",
                        refused_saves.saves
                    );
                    // Gate point 4: the flag raised in phase 0 or in a
                    // refused phase waits for the phase end.
                    for phase in 0..phases_total {
                        let Some(at) = first_window(phase) else {
                            continue;
                        };
                        let what = format!("{context} flag at window {at} (phase {phase}, refused)");
                        let refused = if phase == 0 { Vec::new() } else { vec![phase] };
                        let first = flagged(at, refused, false);
                        if phase + 1 == phases_total {
                            assert!(first.saves.is_empty(), "{what}: {:?}", first.saves);
                            check(&format!("{what}: the last phase ends the walk"), &first);
                            continue;
                        }
                        let stop = first.stop.as_deref().unwrap_or_else(|| panic!("{what}: a stop"));
                        assert!(
                            stop.contains("stopped by the stop flag")
                                && stop.contains(&format!("state saved after phase {phase}")),
                            "{what}: {stop}"
                        );
                        assert_eq!(first.saves, vec![(phase, false, true)], "{what}");
                        assert_eq!(saved_phase(&root), Some(phase), "{what}");
                        check(&what, &leg(&LegOptions::default()));
                        deferred += 1;
                    }
                }
            }
        }
        eprintln!(
            "walk-resume-a settings: {flag_stops} flag stops inside phases or after phase 0, {deferred} deferred \
             flags, {chain_stops} chained in-phase stops, {orphans} set-aside traces removed at the commit"
        );
        assert!(flag_stops > 0 && deferred > 0 && chain_stops > 0);
        lower(&flag);
        resume::set_caller_commit(false);
        fresh_root(&root);
    }

    /// Batch 6: the sampled replay stores each batch as soon as it is done. A
    /// replay stopped after its first stored batch (the stop-after hook, now
    /// checked per batch, as a host stop or a memory bound inside a round)
    /// leaves exactly that one batch in the store, where before the whole
    /// round that stored it was kept; the restart re-imports it, replays the
    /// rest and gives the uninterrupted run's terminals. The first round is
    /// 16 points (`RUSTRED_SAMPLED_FIRST=16`), four batches of 4, so the stop
    /// falls inside it (review G3: with one batch per round the old behaviour
    /// passed too); the restart's store ends with as many lines as an
    /// uninterrupted run's, so the stored batch was re-imported, not replayed
    /// and stored again.
    #[test]
    fn a_replay_stopped_inside_a_round_keeps_the_batches_finished_before_the_stop() {
        use super::super::{modular, resume};
        let _serial = resume::CALLER_COMMIT_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = std::env::temp_dir().join(format!(
            "rustred-replay-stop-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        fn terminals(record: &Record) -> String {
            let output = &record.output.as_ref().expect("an output").0;
            format!(
                "{:?}",
                (&output.terms, &output.composed, &output.nonzero_conditions)
            )
        }
        let lines = |root: &std::path::Path| -> usize {
            std::fs::read_dir(root)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| {
                    std::fs::read_to_string(entry.path().join("samples.jsonl")).ok()
                })
                .map(|text| text.lines().count())
                .sum()
        };
        let clean = |root: &std::path::Path| {
            resume::TEST_DIR.with(|dir| *dir.borrow_mut() = None);
            resume::set_caller_commit(false);
            let _ = resume::commit();
            let _ = std::fs::remove_dir_all(root);
        };
        modular::SAMPLED_FIRST_TEST.with(|n| n.set(Some(16)));
        let (mut stopped_runs, mut longer) = (0, 0);
        for seed in 0..3 {
            let lattice = Lattice::new(60, seed);
            let initial = lattice.initial();
            for arithmetic in recorded() {
                let context = format!("seed {seed} {arithmetic:?}");
                let journal = (true, 0, 0);
                let (reference, _, _) =
                    run_journal(&lattice, &initial, arithmetic, p_tuned(4, 5), journal, None);
                // The store an uninterrupted resumable run leaves.
                resume::set_caller_commit(true);
                resume::TEST_DIR.with(|dir| *dir.borrow_mut() = Some(root.clone()));
                let (whole, _, _) =
                    run_journal(&lattice, &initial, arithmetic, p_tuned(4, 5), journal, None);
                assert_eq!(terminals(&whole), terminals(&reference), "{context}");
                let total = lines(&root);
                clean(&root);
                resume::set_caller_commit(true);
                resume::TEST_DIR.with(|dir| *dir.borrow_mut() = Some(root.clone()));
                modular::SAMPLED_STOP_AFTER_TEST.with(|n| n.set(Some(1)));
                let (stopped, _, _) =
                    run_journal(&lattice, &initial, arithmetic, p_tuned(4, 5), journal, None);
                modular::SAMPLED_STOP_AFTER_TEST.with(|n| n.set(None));
                if let Err(error) = &stopped.output {
                    assert!(
                        error.contains("stopped after 1 stored replay batches"),
                        "{context}: {error}"
                    );
                    assert_eq!(
                        lines(&root),
                        1,
                        "{context}: one batch stored before the stop"
                    );
                    let (resumed, _, _) =
                        run_journal(&lattice, &initial, arithmetic, p_tuned(4, 5), journal, None);
                    assert_eq!(terminals(&resumed), terminals(&reference), "{context}");
                    assert_eq!(
                        lines(&root),
                        total,
                        "{context}: the stored batch re-imported, not stored again"
                    );
                    if total > 1 {
                        longer += 1;
                    }
                    stopped_runs += 1;
                } else {
                    // No sampled replay with a store in this arithmetic.
                    assert_eq!(terminals(&stopped), terminals(&reference), "{context}");
                }
                clean(&root);
            }
        }
        modular::SAMPLED_FIRST_TEST.with(|n| n.set(None));
        assert!(stopped_runs > 0, "a sampled replay must have been stopped");
        assert!(
            longer > 0,
            "a replay with more than one batch must have been stopped"
        );
    }

    /// `RUSTRED_SAMPLED_SHARD=k/N` (gate test). The row of a single resumable
    /// run equals, byte for byte, the row made in pieces: the first prime
    /// closed by one job (its store cut to the first prime's lines, as a job
    /// stopped there leaves it), three shards (`k/3`) started from copies of
    /// that resume directory with the trace a link to ONE read-only file,
    /// their stores appended whole to the main one (the first prime's lines
    /// four times: duplicates collapse), and one replay-only resume of the main
    /// directory, which imports every reconstruction point (its store does not
    /// grow). Each shard's summary counts its primes as replayed; shard 0
    /// resubmitted as it is reads all of them back (nothing replayed or
    /// stored). The shares: shard k stores exactly the primes of the stream
    /// indices i > d with i mod 3 = k, the first `PRIMES` of them, so the
    /// three cover the indices d+1 .. d+24 each exactly once (d: the first
    /// prime's index). The shared trace keeps its bytes' length and its
    /// modification time through every shard and refusal. Refused, each
    /// tested: a shard whose first prime is still open (the store one line
    /// short: nothing replayed or stored); a malformed setting, before the
    /// trace is opened (nothing stored); a shard whose resume directory holds
    /// no saved state, before any walk (nothing written); a shard without a
    /// resume directory; a store line bound to another saved state (the
    /// resume refuses the store, naming file and line).
    #[test]
    fn sampled_shards_and_one_replay_only_resume_give_the_single_run_row() {
        use super::super::{modular, resume};
        use std::path::{Path, PathBuf};
        let _serial = resume::CALLER_COMMIT_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let base = std::env::temp_dir().join(format!(
            "rustred-shard-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        fn terminals(record: &Record) -> String {
            let output = &record.output.as_ref().expect("an output").0;
            format!(
                "{:?}",
                (&output.terms, &output.composed, &output.nonzero_conditions)
            )
        }
        fn error(record: &Record) -> String {
            match &record.output {
                Ok(_) => "an output".to_owned(),
                Err(error) => error.clone(),
            }
        }
        // The request directory (the only one) under a resume root.
        fn request(root: &Path) -> Option<PathBuf> {
            std::fs::read_dir(root)
                .ok()?
                .flatten()
                .map(|entry| entry.path())
                .find(|path| path.join("state.bin").exists())
        }
        fn copy_tree(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap().flatten() {
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_tree(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), target).unwrap();
                }
            }
        }
        fn store(dir: &Path) -> Vec<String> {
            std::fs::read_to_string(dir.join("samples.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }
        fn write_store(dir: &Path, lines: &[String]) {
            let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
            std::fs::write(dir.join("samples.jsonl"), text).unwrap();
        }
        fn prime(line: &str) -> u64 {
            let body = line.rsplit_once('\t').expect("a line digest").0;
            let record: serde_json::Value = serde_json::from_str(body).unwrap();
            record["prime"].as_u64().expect("a prime")
        }
        let journal = (true, 0, 0);
        let run = |lattice: &Lattice,
                   initial: &BTreeMap<IntegralKey, Coefficient>,
                   arithmetic: OrderedWeightArithmetic,
                   root: Option<&Path>,
                   shard: Option<Result<modular::SampledShard, String>>| {
            resume::set_caller_commit(true);
            resume::TEST_DIR.with(|dir| *dir.borrow_mut() = root.map(Path::to_path_buf));
            modular::SAMPLED_SHARD_TEST.with(|s| *s.borrow_mut() = shard);
            let (record, _, _) =
                run_journal(lattice, initial, arithmetic, p_tuned(4, 5), journal, None);
            modular::SAMPLED_SHARD_TEST.with(|s| *s.borrow_mut() = None);
            resume::TEST_DIR.with(|dir| *dir.borrow_mut() = None);
            record
        };
        const PRIMES: usize = 8;
        let shard = |index: usize| {
            Some(Ok(modular::SampledShard {
                index,
                count: 3,
                primes: PRIMES,
                stop: None,
            }))
        };
        // The trace's length and modification time (a link: its target's).
        let stamp = |path: &Path| {
            let meta = std::fs::metadata(path).unwrap();
            (meta.len(), meta.modified().unwrap())
        };
        let (mut assembled, mut refusals) = (0, 0);
        for seed in 0..3 {
            let lattice = Lattice::new(60, seed);
            let initial = lattice.initial();
            for arithmetic in recorded() {
                let context = format!("seed {seed} {arithmetic:?}");
                let (reference, _, _) =
                    run_journal(&lattice, &initial, arithmetic, p_tuned(4, 5), journal, None);
                let main = base.join("main");
                let whole = run(&lattice, &initial, arithmetic, Some(&main), None);
                assert_eq!(terminals(&whole), terminals(&reference), "{context}");
                let lines = request(&main).map(|dir| store(&dir)).unwrap_or_default();
                let first = lines.first().map(|line| prime(line));
                let first_lines = lines
                    .iter()
                    .take_while(|line| Some(prime(line)) == first)
                    .count();
                if lines.is_empty() || first_lines == lines.len() {
                    // No sampled store, or no prime after the first one.
                    resume::set_caller_commit(false);
                    let _ = resume::commit();
                    let _ = std::fs::remove_dir_all(&base);
                    continue;
                }
                let OrderedWeightArithmetic::ModularSampled(common, _) = arithmetic else {
                    panic!("{context}: a sample store without the sampled replay");
                };
                // The lift's reconstruction stream and the first prime's index.
                let stream = modular::test_hooks::lift_primes(common.seed, 64);
                let d = stream
                    .iter()
                    .position(|&p| Some(p) == first)
                    .expect("the first prime is a stream prime");
                let dir = request(&main).expect("the main request directory");
                let name = dir.file_name().expect("a request name").to_owned();
                // The first prime closed by one job, nothing more.
                write_store(&dir, &lines[..first_lines]);
                // One shared trace, read-only, linked into every shard.
                let shared = base.join("shared-ops.bin");
                std::fs::copy(dir.join("ops.bin"), &shared).unwrap();
                let mut readonly = std::fs::metadata(&shared).unwrap().permissions();
                readonly.set_readonly(true);
                std::fs::set_permissions(&shared, readonly).unwrap();
                let shared_stamp = stamp(&shared);
                let open = base.join("open");
                copy_tree(&main, &open);
                let mut merged = store(&dir);
                let mut covered = Vec::new();
                for k in 0..3 {
                    let root = base.join(format!("shard{k}"));
                    copy_tree(&main, &root);
                    let ops = root.join(&name).join("ops.bin");
                    std::fs::remove_file(&ops).unwrap();
                    std::os::unix::fs::symlink(&shared, &ops).unwrap();
                    let ended = run(&lattice, &initial, arithmetic, Some(&root), shard(k));
                    let message = error(&ended);
                    assert!(
                        message.contains(&format!("sampled shard {k}/3: first prime"))
                            && message.contains(&format!(
                                "{PRIMES} of the shard's {PRIMES} primes done: {PRIMES} replayed and \
                                 stored, 0 read back"
                            )),
                        "{context} shard {k}: {message}"
                    );
                    if k == 0 {
                        // Resubmitted as it is: every prime read back from its
                        // store, nothing replayed or stored.
                        let before = store(&root.join(&name));
                        let again =
                            error(&run(&lattice, &initial, arithmetic, Some(&root), shard(k)));
                        assert!(
                            again.contains(&format!(
                                "{PRIMES} of the shard's {PRIMES} primes done: 0 replayed and stored, \
                                 {PRIMES} read back"
                            )),
                            "{context} shard {k} again: {again}"
                        );
                        assert_eq!(
                            store(&root.join(&name)),
                            before,
                            "{context} shard {k} again: nothing stored"
                        );
                    }
                    let own = store(&root.join(&name));
                    assert!(
                        own.len() > first_lines,
                        "{context} shard {k}: stored nothing ({message})"
                    );
                    assert!(
                        own[first_lines..]
                            .iter()
                            .all(|line| Some(prime(line)) != first),
                        "{context} shard {k}: the first prime was replayed"
                    );
                    // Its share: the first PRIMES stream indices i > d with
                    // i mod 3 = k, each prime stored.
                    let mut indices: Vec<usize> = own[first_lines..]
                        .iter()
                        .map(|line| {
                            let p = prime(line);
                            stream
                                .iter()
                                .position(|&q| q == p)
                                .expect("a stored prime of the stream")
                        })
                        .collect();
                    indices.sort_unstable();
                    indices.dedup();
                    let share: Vec<usize> = (d + 1..).filter(|i| i % 3 == k).take(PRIMES).collect();
                    assert_eq!(indices, share, "{context} shard {k}: its share");
                    covered.extend(indices);
                    merged.extend(own);
                }
                covered.sort_unstable();
                assert_eq!(
                    covered,
                    (d + 1..=d + 3 * PRIMES).collect::<Vec<_>>(),
                    "{context}: the shares cover every index exactly once"
                );
                write_store(&dir, &merged);
                // The replay-only resume of the main directory.
                let resumed = run(&lattice, &initial, arithmetic, Some(&main), None);
                assert_eq!(
                    terminals(&resumed),
                    terminals(&reference),
                    "{context}: the row from the shards"
                );
                assert_eq!(
                    store(&dir).len(),
                    merged.len(),
                    "{context}: every reconstruction point imported, none replayed"
                );
                assembled += 1;
                // Refused: the first prime still open (one line short).
                let open_dir = open.join(&name);
                write_store(&open_dir, &lines[..first_lines - 1]);
                let refused = run(&lattice, &initial, arithmetic, Some(&open), shard(1));
                let message = error(&refused);
                assert!(
                    message.contains("the first prime is still open"),
                    "{context}: {message}"
                );
                assert_eq!(
                    store(&open_dir).len(),
                    first_lines - 1,
                    "{context}: nothing stored by a refused shard"
                );
                // Refused: a malformed setting (k >= N), before the trace (a
                // link to the shared read-only one) is opened.
                let malformed = base.join("malformed");
                copy_tree(&main, &malformed);
                let ops = malformed.join(&name).join("ops.bin");
                std::fs::remove_file(&ops).unwrap();
                std::os::unix::fs::symlink(&shared, &ops).unwrap();
                let before = store(&malformed.join(&name));
                let setting = modular::SampledShard::parse("3/3").expect_err("k >= N");
                let message = error(&run(
                    &lattice,
                    &initial,
                    arithmetic,
                    Some(&malformed),
                    Some(Err(setting)),
                ));
                // (the record holds the error's Debug form: quotes escaped)
                assert!(
                    message.contains("RUSTRED_SAMPLED_SHARD=")
                        && message.contains("3/3")
                        && message.contains("k must be below N"),
                    "{context}: {message}"
                );
                assert_eq!(
                    store(&malformed.join(&name)),
                    before,
                    "{context}: nothing stored by a malformed shard"
                );
                // Refused: no saved state in the resume directory (a copy
                // under another request's name), before any walk.
                let elsewhere = base.join("elsewhere");
                copy_tree(&main, &elsewhere.join("another-request"));
                let message = error(&run(
                    &lattice,
                    &initial,
                    arithmetic,
                    Some(&elsewhere),
                    shard(2),
                ));
                assert!(
                    message.contains("refused before any walk")
                        && message.contains("no saved state"),
                    "{context}: {message}"
                );
                assert!(
                    !elsewhere.join(&name).exists(),
                    "{context}: nothing walked or written by a shard without a saved state"
                );
                // The shared trace: untouched by every shard and refusal.
                assert_eq!(stamp(&shared), shared_stamp, "{context}: the shared trace");
                // Refused: a shard without a resume directory.
                let message = error(&run(&lattice, &initial, arithmetic, None, shard(0)));
                assert!(
                    message.contains("no resume directory"),
                    "{context}: {message}"
                );
                // Refused: a line bound to another saved state.
                let mut lines = lines[..first_lines].to_vec();
                let (body, _) = lines[0].rsplit_once('\t').unwrap();
                let mut record: serde_json::Value = serde_json::from_str(body).unwrap();
                record["binding"] = serde_json::Value::String(
                    blake3::hash(b"another saved state").to_hex().to_string(),
                );
                let body = record.to_string();
                lines.push(format!(
                    "{body}\t{}",
                    blake3::hash(body.as_bytes()).to_hex()
                ));
                write_store(&open_dir, &lines);
                let message = error(&run(&lattice, &initial, arithmetic, Some(&open), None));
                assert!(
                    message.contains("binding mismatch") && message.contains("samples.jsonl"),
                    "{context}: {message}"
                );
                refusals += 1;
                resume::set_caller_commit(false);
                let _ = resume::commit();
                let _ = std::fs::remove_dir_all(&base);
            }
        }
        resume::set_caller_commit(false);
        let _ = std::fs::remove_dir_all(&base);
        assert!(assembled > 0, "a row must have been made from shards");
        assert!(refusals > 0, "the refusals must have been tested");
    }

    /// replay-recon-opt Task 1 (gate test): S1
    /// (`RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1`) with `RUSTRED_SAMPLED_SHARD=k/N`
    /// and the replay-only assembly resume gives, byte for byte, the row of
    /// the unsharded run without S1; so do S1 + T2 (`RUSTRED_LIFT_EARLY_VERIFY=1`),
    /// S1 + T2 + T3 (`RUSTRED_SAMPLED_FREEZE_COEFFS=1`) and S1 + T2 + T3 with
    /// every freeze corrupted (`=mutate`: refuted by the check points). The
    /// lattice starts from large rational coefficients (several primes). For
    /// each arm: the whole resumable run with the switches equals the
    /// reference; then the first prime closed by one job, three shards `k/3`
    /// (each a copy of that resume directory, the switches on), their stores
    /// appended to the main one, and one replay-only resume of the main
    /// directory with the switches: the same row, every reconstruction point
    /// imported (the store does not grow: the frozen solves and their
    /// refutations need no point beyond the S1 ones the shards stored). S1
    /// kept denominators in every sampled run; frozen coefficients were used,
    /// and with `mutate` every frozen output was refuted.
    #[test]
    fn s1_shards_and_the_assembly_resume_give_the_unsharded_row() {
        use super::super::{modular, resume};
        use std::path::{Path, PathBuf};
        let _serial = resume::CALLER_COMMIT_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let base = std::env::temp_dir().join(format!(
            "rustred-s1-shard-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        fn terminals(record: &Record) -> String {
            let output = &record.output.as_ref().expect("an output").0;
            format!(
                "{:?}",
                (&output.terms, &output.composed, &output.nonzero_conditions)
            )
        }
        fn error(record: &Record) -> String {
            match &record.output {
                Ok(_) => "an output".to_owned(),
                Err(error) => error.clone(),
            }
        }
        fn request(root: &Path) -> Option<PathBuf> {
            std::fs::read_dir(root)
                .ok()?
                .flatten()
                .map(|entry| entry.path())
                .find(|path| path.join("state.bin").exists())
        }
        fn copy_tree(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap().flatten() {
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_tree(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), target).unwrap();
                }
            }
        }
        fn store(dir: &Path) -> Vec<String> {
            std::fs::read_to_string(dir.join("samples.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }
        fn write_store(dir: &Path, lines: &[String]) {
            let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
            std::fs::write(dir.join("samples.jsonl"), text).unwrap();
        }
        fn prime(line: &str) -> u64 {
            let body = line.rsplit_once('\t').expect("a line digest").0;
            let record: serde_json::Value = serde_json::from_str(body).unwrap();
            record["prime"].as_u64().expect("a prime")
        }
        type Switches = (Option<&'static str>, Option<&'static str>, Option<&'static str>);
        const ARMS: [(&str, Switches); 4] = [
            ("S1", (Some("1"), Some("0"), Some("0"))),
            ("S1+EV", (Some("1"), Some("0"), Some("1"))),
            ("S1+EV+FREEZE", (Some("1"), Some("1"), Some("1"))),
            ("S1+EV+FREEZE=mutate", (Some("1"), Some("mutate"), Some("1"))),
        ];
        let journal = (true, 0, 0);
        let run = |lattice: &Lattice,
                   initial: &BTreeMap<IntegralKey, Coefficient>,
                   arithmetic: OrderedWeightArithmetic,
                   root: Option<&Path>,
                   switches: Switches,
                   shard: Option<Result<modular::SampledShard, String>>| {
            resume::set_caller_commit(true);
            resume::TEST_DIR.with(|dir| *dir.borrow_mut() = root.map(Path::to_path_buf));
            modular::SAMPLED_SHARD_TEST.with(|s| *s.borrow_mut() = shard);
            modular::test_hooks::set_recon_switches(switches.0, switches.1, switches.2);
            let (record, _, _) =
                run_journal(lattice, initial, arithmetic, p_tuned(4, 5), journal, None);
            modular::test_hooks::set_recon_switches(None, None, None);
            modular::SAMPLED_SHARD_TEST.with(|s| *s.borrow_mut() = None);
            resume::TEST_DIR.with(|dir| *dir.borrow_mut() = None);
            record
        };
        const PRIMES: usize = 8;
        let shard = |index: usize| {
            Some(Ok(modular::SampledShard {
                index,
                count: 3,
                primes: PRIMES,
                stop: None,
            }))
        };
        let off: Switches = (Some("0"), Some("0"), Some("0"));
        let mut assembled = std::collections::BTreeMap::<&str, usize>::new();
        let (mut used, mut refuted, mut used_mutated, mut refuted_mutated) = (0, 0, 0, 0);
        for seed in 0..3 {
            let lattice = Lattice::new(60, seed);
            // Large rational initial coefficients (~90-bit numerators over
            // 3^40): the lifts need several primes, so the shards carry the
            // later primes, T2 can save one and T3 can freeze between them
            // (the lattice's own small coefficients close after one prime
            // with T2: nothing left to shard).
            let initial: BTreeMap<IntegralKey, Coefficient> = lattice
                .initial()
                .into_keys()
                .enumerate()
                .map(|(i, key)| {
                    let text = format!(
                        "({}+{})/{}",
                        "1237940039285380274899124224",
                        1_000_003 * i + 17,
                        "12157665459056928801"
                    );
                    (key, lattice.context.coefficient_fixture(&text))
                })
                .collect();
            for arithmetic in recorded() {
                let sampled = matches!(arithmetic, OrderedWeightArithmetic::ModularSampled(..));
                modular::test_hooks::set_recon_switches(off.0, off.1, off.2);
                let (reference, _, _) =
                    run_journal(&lattice, &initial, arithmetic, p_tuned(4, 5), journal, None);
                modular::test_hooks::set_recon_switches(None, None, None);
                let _ = modular::test_hooks::take_recon_counts();
                for (arm, switches) in ARMS {
                    let context = format!("seed {seed} {arithmetic:?} {arm}");
                    let main = base.join("main");
                    let whole = run(&lattice, &initial, arithmetic, Some(&main), switches, None);
                    assert_eq!(terminals(&whole), terminals(&reference), "{context}: whole");
                    let (kept, _, _) = modular::test_hooks::take_recon_counts();
                    if sampled {
                        assert!(kept > 0, "{context}: S1 kept no denominator");
                    }
                    let lines = request(&main).map(|dir| store(&dir)).unwrap_or_default();
                    let first = lines.first().map(|line| prime(line));
                    let first_lines = lines
                        .iter()
                        .take_while(|line| Some(prime(line)) == first)
                        .count();
                    if lines.is_empty() || first_lines == lines.len() {
                        assert!(!sampled || !lines.is_empty(), "{context}: no sample store");
                        resume::set_caller_commit(false);
                        let _ = resume::commit();
                        let _ = std::fs::remove_dir_all(&base);
                        continue;
                    }
                    let dir = request(&main).expect("the main request directory");
                    let name = dir.file_name().expect("a request name").to_owned();
                    write_store(&dir, &lines[..first_lines]);
                    let mut merged = store(&dir);
                    for k in 0..3 {
                        let root = base.join(format!("shard{k}"));
                        copy_tree(&main, &root);
                        let ended = run(&lattice, &initial, arithmetic, Some(&root), switches, shard(k));
                        let message = error(&ended);
                        assert!(
                            message.contains(&format!("sampled shard {k}/3: first prime"))
                                && message.contains(&format!("{PRIMES} of the shard's {PRIMES} primes done")),
                            "{context} shard {k}: {message}"
                        );
                        let own = store(&root.join(&name));
                        assert!(own.len() > first_lines, "{context} shard {k}: stored nothing");
                        merged.extend(own);
                    }
                    let _ = modular::test_hooks::take_recon_counts();
                    write_store(&dir, &merged);
                    let resumed = run(&lattice, &initial, arithmetic, Some(&main), switches, None);
                    assert_eq!(
                        terminals(&resumed),
                        terminals(&reference),
                        "{context}: the row from the S1 shards"
                    );
                    assert_eq!(
                        store(&dir).len(),
                        merged.len(),
                        "{context}: every reconstruction point imported, none replayed"
                    );
                    let (_, u, r) = modular::test_hooks::take_recon_counts();
                    if switches.1 == Some("mutate") {
                        (used_mutated, refuted_mutated) = (used_mutated + u, refuted_mutated + r);
                    } else {
                        (used, refuted) = (used + u, refuted + r);
                    }
                    eprintln!("{context}: assembled; frozen outputs used {u}, refuted {r}");
                    *assembled.entry(arm).or_default() += 1;
                    resume::set_caller_commit(false);
                    let _ = resume::commit();
                    let _ = std::fs::remove_dir_all(&base);
                }
            }
        }
        resume::set_caller_commit(false);
        let _ = std::fs::remove_dir_all(&base);
        for (arm, _) in ARMS {
            assert!(
                assembled.get(arm).copied().unwrap_or(0) > 0,
                "{arm}: a row must have been made from S1 shards ({assembled:?})"
            );
        }
        eprintln!(
            "S1 shards: assembled {assembled:?}; frozen used {used} refuted {refuted}; \
             mutated used {used_mutated} refuted {refuted_mutated}"
        );
        assert!(used > 0, "T3 froze no output in an assembly resume");
        assert_eq!(refuted, 0, "an honest freeze was refuted");
        assert!(used_mutated > 0, "T3=mutate froze no output in an assembly resume");
        assert_eq!(refuted_mutated, used_mutated, "every corrupted freeze must be refuted");
    }

    /// sym-c140553d-recon Option B (`RUSTRED_SAMPLED_FACTOR_REST`) with the
    /// sample store: shards and the assembly resume, and a store written
    /// without the switch. The initial coefficients carry a denominator with
    /// a small root, a small irreducible quadratic and a large root, so every
    /// output's first-prime denominator has a non-split rest (B1 learns the
    /// quadratic, B2 interpolates with the known part while the large root
    /// lifts, B3 lifts `f K_int` with `lc(K_int) = 7`).
    mod factor_rest_store {
        use super::super::super::{modular, resume};
        use super::*;
        use std::path::{Path, PathBuf};

        type Switches = (
            Option<&'static str>,
            Option<&'static str>,
            Option<&'static str>,
        );
        /// S1 + T3 + T2 (`set_recon_switches` order: known, freeze, early).
        const FREEZE: Switches = (Some("1"), Some("1"), Some("1"));
        const OFF: Switches = (Some("0"), Some("0"), Some("0"));
        const PRIMES: usize = 12;

        fn base(name: &str) -> PathBuf {
            let base = std::env::temp_dir().join(format!(
                "rustred-factor-rest-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&base);
            base
        }

        fn sampled() -> OrderedWeightArithmetic {
            recorded()
                .into_iter()
                .find(|a| matches!(a, OrderedWeightArithmetic::ModularSampled(..)))
                .expect("a sampled arithmetic")
        }

        /// The sampled arithmetic with replay batches of at most `width`
        /// points (the recorded one: 4).
        fn sampled_width(width: usize) -> OrderedWeightArithmetic {
            match sampled() {
                OrderedWeightArithmetic::ModularSampled(common, options) => {
                    OrderedWeightArithmetic::ModularSampled(
                        common,
                        SampledOptions {
                            batch_points: width,
                            ..options
                        },
                    )
                }
                _ => unreachable!("a sampled arithmetic"),
            }
        }

        fn initial(lattice: &Lattice) -> BTreeMap<IntegralKey, Coefficient> {
            lattice
                .initial()
                .into_keys()
                .enumerate()
                .map(|(i, key)| {
                    let text = format!(
                        "({}+{})/({}*(7*d+3)*(d^2+d+11)*(d-{}))",
                        "1237940039285380274899124224",
                        1_000_003 * i + 17,
                        "12157665459056928801",
                        "604462909807314587353111"
                    );
                    (key, lattice.context.coefficient_fixture(&text))
                })
                .collect()
        }

        fn terminals(record: &Record) -> String {
            let output = &record.output.as_ref().expect("an output").0;
            format!(
                "{:?}",
                (&output.terms, &output.composed, &output.nonzero_conditions)
            )
        }

        fn error(record: &Record) -> String {
            match &record.output {
                Ok(_) => "an output".to_owned(),
                Err(error) => error.clone(),
            }
        }

        fn request(root: &Path) -> Option<PathBuf> {
            std::fs::read_dir(root)
                .ok()?
                .flatten()
                .map(|entry| entry.path())
                .find(|path| path.join("state.bin").exists())
        }

        fn copy_tree(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap().flatten() {
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_tree(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), target).unwrap();
                }
            }
        }

        fn store(dir: &Path) -> Vec<String> {
            std::fs::read_to_string(dir.join("samples.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn write_store(dir: &Path, lines: &[String]) {
            let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
            std::fs::write(dir.join("samples.jsonl"), text).unwrap();
        }

        /// The `(prime, point)` pairs of a store line.
        fn points(line: &str) -> Vec<(u64, u64)> {
            let body = line.rsplit_once('\t').expect("a line digest").0;
            let record: serde_json::Value = serde_json::from_str(body).unwrap();
            let prime = record["prime"].as_u64().expect("a prime");
            record["points"]
                .as_array()
                .expect("points")
                .iter()
                .map(|x| (prime, x.as_u64().expect("a point")))
                .collect()
        }

        /// The prime and the number of points of a store line.
        fn batch(line: &str) -> (u64, usize) {
            let body = line.rsplit_once('\t').expect("a line digest").0;
            let record: serde_json::Value = serde_json::from_str(body).unwrap();
            (
                record["prime"].as_u64().expect("a prime"),
                record["points"].as_array().expect("points").len(),
            )
        }

        /// One run of `lattice` on this thread with the switches, Option B's
        /// setting and a shard, resumable in `root`.
        fn run(
            lattice: &Lattice,
            initial: &BTreeMap<IntegralKey, Coefficient>,
            root: Option<&Path>,
            switches: Switches,
            rest: Option<&'static str>,
            shard: Option<Result<modular::SampledShard, String>>,
        ) -> Record {
            run_with(lattice, initial, root, switches, rest, shard, sampled())
        }

        /// [`run`] with another sampled arithmetic (batch width).
        fn run_with(
            lattice: &Lattice,
            initial: &BTreeMap<IntegralKey, Coefficient>,
            root: Option<&Path>,
            switches: Switches,
            rest: Option<&'static str>,
            shard: Option<Result<modular::SampledShard, String>>,
            arithmetic: OrderedWeightArithmetic,
        ) -> Record {
            resume::set_caller_commit(true);
            resume::TEST_DIR.with(|dir| *dir.borrow_mut() = root.map(Path::to_path_buf));
            modular::SAMPLED_SHARD_TEST.with(|s| *s.borrow_mut() = shard);
            modular::test_hooks::set_recon_switches(switches.0, switches.1, switches.2);
            modular::test_hooks::set_factor_rest(rest);
            let (record, _, _) = run_journal(
                lattice,
                initial,
                arithmetic,
                p_tuned(4, 5),
                (true, 0, 0),
                None,
            );
            modular::test_hooks::set_factor_rest(None);
            modular::test_hooks::set_recon_switches(None, None, None);
            modular::SAMPLED_SHARD_TEST.with(|s| *s.borrow_mut() = None);
            resume::TEST_DIR.with(|dir| *dir.borrow_mut() = None);
            record
        }

        fn finish(base: &Path) {
            resume::set_caller_commit(false);
            let _ = resume::commit();
            let _ = std::fs::remove_dir_all(base);
        }

        /// The row without any switch (no store).
        fn reference(lattice: &Lattice, initial: &BTreeMap<IntegralKey, Coefficient>) -> String {
            let record = run(lattice, initial, None, OFF, None, None);
            let _ = modular::test_hooks::take_recon_counts();
            let _ = modular::test_hooks::take_factor_counts();
            terminals(&record)
        }

        /// Option B with `RUSTRED_SAMPLED_SHARD=k/3` and the replay-only
        /// assembly resume: the whole run with `FACTOR_REST=1` gives the
        /// reference row; the first prime closed by one job, three shards
        /// (copies of that directory, the switches on: shards learn nothing)
        /// appended to the main store, and one resume of the main directory
        /// with `FACTOR_REST=1` give the same row byte for byte with every
        /// point imported (the store does not grow). Learned factors were used
        /// and none was refuted; with `mutate` the row is the same and every
        /// use is refuted (more primes may be replayed: a wrong `K_int` makes
        /// `f K_int` larger).
        #[test]
        fn b_shards_and_the_assembly_resume_give_the_unsharded_row() {
            let _serial = resume::CALLER_COMMIT_TEST_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let base = base("shards");
            let shard = |index: usize| {
                Some(Ok(modular::SampledShard {
                    index,
                    count: 3,
                    primes: PRIMES,
                    stop: None,
                }))
            };
            let mut assembled = BTreeMap::<&str, usize>::new();
            let mut counts = BTreeMap::<&str, (usize, usize)>::new();
            for seed in 0..3 {
                let lattice = Lattice::new(60, seed);
                let initial = initial(&lattice);
                let reference = reference(&lattice, &initial);
                for rest in ["1", "mutate"] {
                    let context = format!("seed {seed} FACTOR_REST={rest}");
                    let main = base.join("main");
                    let whole = run(&lattice, &initial, Some(&main), FREEZE, Some(rest), None);
                    assert_eq!(terminals(&whole), reference, "{context}: whole");
                    let _ = modular::test_hooks::take_factor_counts();
                    let lines = request(&main).map(|dir| store(&dir)).unwrap_or_default();
                    let first = lines.first().map(|line| batch(line).0);
                    let first_lines = lines
                        .iter()
                        .take_while(|line| Some(batch(line).0) == first)
                        .count();
                    assert!(first_lines < lines.len(), "{context}: one prime only");
                    let dir = request(&main).expect("the main request directory");
                    let name = dir.file_name().expect("a request name").to_owned();
                    write_store(&dir, &lines[..first_lines]);
                    let mut merged = store(&dir);
                    for k in 0..3 {
                        let root = base.join(format!("shard{k}"));
                        copy_tree(&main, &root);
                        let ended = run(
                            &lattice,
                            &initial,
                            Some(&root),
                            FREEZE,
                            Some(rest),
                            shard(k),
                        );
                        let message = error(&ended);
                        assert!(
                            message.contains(&format!("sampled shard {k}/3: first prime"))
                                && message.contains(&format!(
                                    "{PRIMES} of the shard's {PRIMES} primes done"
                                )),
                            "{context} shard {k}: {message}"
                        );
                        let own = store(&root.join(&name));
                        assert!(
                            own.len() > first_lines,
                            "{context} shard {k}: stored nothing"
                        );
                        merged.extend(own);
                    }
                    assert_eq!(
                        modular::test_hooks::take_factor_counts(),
                        (0, 0),
                        "{context}: a shard learned factors"
                    );
                    write_store(&dir, &merged);
                    let resumed = run(&lattice, &initial, Some(&main), FREEZE, Some(rest), None);
                    assert_eq!(
                        terminals(&resumed),
                        reference,
                        "{context}: the row from the shards"
                    );
                    if rest == "1" {
                        assert_eq!(
                            store(&dir).len(),
                            merged.len(),
                            "{context}: every point imported, none replayed"
                        );
                    }
                    let (used, refuted) = modular::test_hooks::take_factor_counts();
                    let (b4, b5) = modular::test_hooks::take_reuse_counts();
                    let _ = modular::test_hooks::take_recon_counts();
                    eprintln!(
                        "{context}: assembled from {} stored batches (store now {}); learned factors used {used}, \
                         refuted {refuted} (B4 solves used / refuted {b4:?}, B5 {b5:?})",
                        merged.len(),
                        store(&dir).len()
                    );
                    if rest == "mutate" {
                        assert_eq!((b4.1, b5.1), (b4.0, b5.0), "{context}: a wrong B4 / B5 use not refuted");
                    } else {
                        assert_eq!((b4.1, b5.1), (0, 0), "{context}: an honest B4 / B5 use refuted");
                    }
                    let total = counts.entry(rest).or_default();
                    *total = (total.0 + used, total.1 + refuted);
                    *assembled.entry(rest).or_default() += 1;
                    finish(&base);
                }
            }
            finish(&base);
            eprintln!("FACTOR_REST shards: assembled {assembled:?}; used / refuted {counts:?}");
            assert_eq!(assembled.get("1"), Some(&3));
            assert_eq!(assembled.get("mutate"), Some(&3));
            let (used, refuted) = counts["1"];
            assert!(used > 0, "no learned factor used in an assembly resume");
            assert_eq!(refuted, 0, "an honest learned factor was refuted");
            let (used, refuted) = counts["mutate"];
            assert!(
                used > 0,
                "mutate: no learned factor used in an assembly resume"
            );
            assert_eq!(
                refuted, used,
                "mutate: every wrong learned factor must be refuted"
            );
        }

        /// A store written without Option B (S1 + T2 + T3, `FACTOR_REST`
        /// unset, as 1dff91caf writes it), cut after its first two primes,
        /// resumes with `FACTOR_REST=1`: the reference row, no batch of the two
        /// stored primes replayed again (the stored lines stay the store's
        /// prefix, no new line is theirs), and fewer new points on the later
        /// primes than the same resume without the switch.
        #[test]
        fn b_resumes_a_store_written_without_it() {
            let _serial = resume::CALLER_COMMIT_TEST_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let base = base("store");
            let (mut with, mut without) = (0, 0);
            for seed in 0..3 {
                let lattice = Lattice::new(60, seed);
                let initial = initial(&lattice);
                let reference = reference(&lattice, &initial);
                let context = format!("seed {seed}");
                let main = base.join("main");
                let whole = run(&lattice, &initial, Some(&main), FREEZE, None, None);
                assert_eq!(terminals(&whole), reference, "{context}: the store's run");
                let dir = request(&main).expect("the main request directory");
                let name = dir.file_name().expect("a request name").to_owned();
                let lines = store(&dir);
                let mut primes: Vec<u64> = vec![];
                for line in &lines {
                    let (prime, _) = batch(line);
                    if !primes.contains(&prime) {
                        primes.push(prime);
                    }
                }
                assert!(
                    primes.len() > 2,
                    "{context}: {} primes stored",
                    primes.len()
                );
                let stored = &primes[..2];
                let kept: Vec<String> = lines
                    .iter()
                    .filter(|line| stored.contains(&batch(line).0))
                    .cloned()
                    .collect();
                write_store(&dir, &kept);
                let control = base.join("control");
                copy_tree(&main, &control);
                let new_points = |root: &Path, rest: Option<&'static str>| -> usize {
                    let resumed = run(&lattice, &initial, Some(root), FREEZE, rest, None);
                    assert_eq!(
                        terminals(&resumed),
                        reference,
                        "{context} {rest:?}: the resumed row"
                    );
                    let after = store(&root.join(&name));
                    assert_eq!(
                        after[..kept.len()],
                        kept[..],
                        "{context} {rest:?}: the stored lines"
                    );
                    let added: Vec<(u64, usize)> =
                        after[kept.len()..].iter().map(|line| batch(line)).collect();
                    assert!(
                        added.iter().all(|(prime, _)| !stored.contains(prime)),
                        "{context} {rest:?}: a stored prime replayed again"
                    );
                    added.iter().map(|(_, points)| points).sum()
                };
                let fewer = new_points(&main, Some("1"));
                let (used, refuted) = modular::test_hooks::take_factor_counts();
                assert!(used > 0, "{context}: no learned factor used");
                assert_eq!(refuted, 0, "{context}: an honest learned factor refuted");
                let plain = new_points(&control, None);
                assert_eq!(modular::test_hooks::take_factor_counts(), (0, 0));
                let _ = modular::test_hooks::take_recon_counts();
                eprintln!(
                    "{context}: {} stored batches of primes 1-2; new points on later primes: FACTOR_REST=1 \
                     {fewer}, unset {plain}; learned factors used {used}",
                    kept.len()
                );
                assert!(fewer <= plain, "{context}: {fewer} > {plain}");
                (with, without) = (with + fewer, without + plain);
                finish(&base);
            }
            finish(&base);
            eprintln!("FACTOR_REST store resume: new later-prime points {with} vs {without} unset");
            assert!(
                with < without,
                "Option B drew no fewer points: {with} vs {without}"
            );
        }

        /// The stored lines of `kept` stay the prefix of the store `after`;
        /// the points of the lines appended since: how many were stored
        /// already, and whether a whole appended line was (a fully covered
        /// batch replayed).
        fn appended(kept: &[String], after: &[String], context: &str) -> (usize, usize, bool) {
            assert!(after.len() >= kept.len(), "{context}: the store shrank");
            assert_eq!(after[..kept.len()], kept[..], "{context}: the stored lines");
            let stored: std::collections::HashSet<(u64, u64)> =
                kept.iter().flat_map(|line| points(line)).collect();
            let mut again = 0;
            let mut whole = false;
            let mut total = 0;
            for line in &after[kept.len()..] {
                let line_points = points(line);
                let hits = line_points.iter().filter(|p| stored.contains(p)).count();
                again += hits;
                total += line_points.len();
                whole |= hits == line_points.len();
            }
            (total, again, whole)
        }

        /// sym-5a9c-b4b5: stores written without Option B (S1 + T2 + T3,
        /// `FACTOR_REST` unset, as 1dff91caf and the live jobs write them) cut
        /// after the first prime, and in the middle of the second prime's
        /// batches (a job stopped during prime 2), resume with
        /// `FACTOR_REST=1` (every stage, B4 and B5 included): the reference
        /// row, the stored lines stay the store's prefix, no line of the first
        /// prime is appended again and no appended batch is one the store
        /// already held (a batch partly covered by the stored points of the
        /// second prime may replay those: counted).
        #[test]
        fn b_resumes_prime_one_and_mid_prime_two_stores_written_without_it() {
            let _serial = resume::CALLER_COMMIT_TEST_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let base = base("cut");
            let mut resumed = BTreeMap::<&str, (usize, usize, usize)>::new();
            for seed in 0..3 {
                let lattice = Lattice::new(60, seed);
                let initial = initial(&lattice);
                let reference = reference(&lattice, &initial);
                let main = base.join("main");
                let whole = run(&lattice, &initial, Some(&main), FREEZE, None, None);
                assert_eq!(terminals(&whole), reference, "seed {seed}: the store's run");
                let dir = request(&main).expect("the main request directory");
                let name = dir.file_name().expect("a request name").to_owned();
                let lines = store(&dir);
                let mut primes: Vec<u64> = vec![];
                for line in &lines {
                    let (prime, _) = batch(line);
                    if !primes.contains(&prime) {
                        primes.push(prime);
                    }
                }
                assert!(primes.len() > 2, "seed {seed}: {} primes stored", primes.len());
                let of = |prime: u64| -> Vec<String> {
                    lines.iter().filter(|line| batch(line).0 == prime).cloned().collect()
                };
                let (first, second) = (of(primes[0]), of(primes[1]));
                assert!(second.len() >= 2, "seed {seed}: the second prime in {} batch", second.len());
                let mid: Vec<String> = first.iter().chain(&second[..second.len() / 2]).cloned().collect();
                for (cut, kept) in [("prime 1", first.clone()), ("mid prime 2", mid)] {
                    let context = format!("seed {seed}, {cut} ({} stored batches)", kept.len());
                    let root = base.join(cut.replace(' ', "-"));
                    copy_tree(&main, &root);
                    let target = root.join(&name);
                    write_store(&target, &kept);
                    let _ = modular::test_hooks::take_factor_counts();
                    let record = run(&lattice, &initial, Some(&root), FREEZE, Some("1"), None);
                    assert_eq!(terminals(&record), reference, "{context}: the resumed row");
                    let after = store(&target);
                    let (total, again, whole) = appended(&kept, &after, &context);
                    assert!(!whole, "{context}: a stored batch replayed again");
                    assert!(
                        after[kept.len()..].iter().all(|line| batch(line).0 != primes[0]),
                        "{context}: a batch of the stored first prime replayed again"
                    );
                    let (used, refuted) = modular::test_hooks::take_factor_counts();
                    let (b4, b5) = modular::test_hooks::take_reuse_counts();
                    let _ = modular::test_hooks::take_recon_counts();
                    assert!(used > 0, "{context}: no learned factor used");
                    assert_eq!(refuted, 0, "{context}: an honest Option B use refuted");
                    eprintln!(
                        "{context}: resumed; {total} new points ({again} of them stored, in partly covered \
                         batches); Option B used {used} (B4 {b4:?}, B5 {b5:?})"
                    );
                    let entry = resumed.entry(cut).or_default();
                    *entry = (entry.0 + 1, entry.1 + total, entry.2 + again);
                }
                finish(&base);
            }
            finish(&base);
            eprintln!("FACTOR_REST cut stores (resumes, new points, stored points replayed): {resumed:?}");
            assert_eq!(resumed.get("prime 1").map(|r| r.0), Some(3));
            assert_eq!(resumed.get("mid prime 2").map(|r| r.0), Some(3));
            assert_eq!(resumed["prime 1"].2, 0, "prime 1 stores: a stored point replayed");
        }

        /// sym-5a9c-b4b5: a store written without Option B with batches of 4
        /// points resumes with `FACTOR_REST=1` and batches of 16, and one
        /// written with batches of 16 resumes with batches of 4 (both cut
        /// after their first two primes): the reference row, the stored lines
        /// stay the prefix, no stored batch is replayed again and no stored
        /// point either (the resume needs no more points at the stored
        /// primes).
        #[test]
        fn b_resumes_stores_of_other_batch_widths() {
            let _serial = resume::CALLER_COMMIT_TEST_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let base = base("width");
            let mut resumed = 0;
            for seed in 0..3 {
                let lattice = Lattice::new(60, seed);
                let initial = initial(&lattice);
                let reference = reference(&lattice, &initial);
                for (written, read) in [(4, 16), (16, 4)] {
                    let context = format!("seed {seed}, batches {written} -> {read}");
                    let main = base.join("main");
                    let whole = run_with(
                        &lattice,
                        &initial,
                        Some(&main),
                        FREEZE,
                        None,
                        None,
                        sampled_width(written),
                    );
                    assert_eq!(terminals(&whole), reference, "{context}: the store's run");
                    let dir = request(&main).expect("the main request directory");
                    let lines = store(&dir);
                    let mut primes: Vec<u64> = vec![];
                    for line in &lines {
                        let (prime, _) = batch(line);
                        if !primes.contains(&prime) {
                            primes.push(prime);
                        }
                    }
                    assert!(primes.len() > 2, "{context}: {} primes stored", primes.len());
                    let kept: Vec<String> = lines
                        .iter()
                        .filter(|line| primes[..2].contains(&batch(line).0))
                        .cloned()
                        .collect();
                    write_store(&dir, &kept);
                    let _ = modular::test_hooks::take_factor_counts();
                    let record = run_with(
                        &lattice,
                        &initial,
                        Some(&main),
                        FREEZE,
                        Some("1"),
                        None,
                        sampled_width(read),
                    );
                    assert_eq!(terminals(&record), reference, "{context}: the resumed row");
                    let after = store(&dir);
                    let (total, again, whole) = appended(&kept, &after, &context);
                    assert!(!whole && again == 0, "{context}: {again} stored points replayed again");
                    assert!(
                        after[kept.len()..].iter().all(|line| !primes[..2].contains(&batch(line).0)),
                        "{context}: a batch of a stored prime replayed again"
                    );
                    let (used, refuted) = modular::test_hooks::take_factor_counts();
                    let _ = modular::test_hooks::take_reuse_counts();
                    let _ = modular::test_hooks::take_recon_counts();
                    assert!(used > 0, "{context}: no learned factor used");
                    assert_eq!(refuted, 0, "{context}: an honest Option B use refuted");
                    eprintln!("{context}: {} stored batches, {total} new points, Option B used {used}", kept.len());
                    resumed += 1;
                    finish(&base);
                }
            }
            finish(&base);
            assert_eq!(resumed, 6);
        }
    }

    /// memlow2: with the workers' shared table writing every value to its
    /// file (digests for equality, values read back by the recorder's
    /// finish), the journaled pass still records the sequential trace byte
    /// for byte and reproduces every output, at several thread counts, window
    /// sizes and shard counts; values were written and no file is left. (The
    /// other journaled tests run with the values encoded in RAM.)
    #[test]
    fn journaled_pass_with_the_shared_table_spilled_records_the_sequential_trace() {
        let dir = std::env::temp_dir().join(format!(
            "rustred-shared-spill-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("test spill directory");
        let written_before = super::super::modular::test_hooks::shared_spill_written();
        for seed in 0..3 {
            let lattice = Lattice::new(60, seed);
            let initial = lattice.initial();
            for arithmetic in recorded() {
                let (sequential, _, reference) = run_journal(
                    &lattice,
                    &initial,
                    arithmetic,
                    p_tuned(1, 4096),
                    (false, 0, 0),
                    None,
                );
                for threads in [2, 8] {
                    for window_keys in [1, 64] {
                        for shards in [1, 64] {
                            let context =
                                format!("seed {seed} {arithmetic:?} t{threads} w{window_keys} s{shards}");
                            super::super::modular::test_hooks::set_shared_spill(Some(dir.clone()));
                            let (journal, _, traces) = run_journal(
                                &lattice,
                                &initial,
                                arithmetic,
                                p_tuned(threads, window_keys),
                                (true, 0, shards),
                                None,
                            );
                            super::super::modular::test_hooks::set_shared_spill(None);
                            assert_eq!(journal, sequential, "{context}");
                            assert_eq!(traces, reference, "{context}: trace bytes");
                        }
                    }
                }
            }
        }
        assert!(
            super::super::modular::test_hooks::shared_spill_written() > written_before,
            "the spill must have written values"
        );
        let left: Vec<_> = std::fs::read_dir(&dir)
            .map(|entries| entries.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "spill files left: {left:?}");
        let _ = std::fs::remove_dir(&dir);
    }

    /// memlow2: under a byte bound on the window closures (1 byte: every
    /// closure is cut after its first step; 4 KiB; 1 MiB) the journaled pass
    /// records the sequential trace byte for byte and reproduces every
    /// output, at 2 and 8 threads, windows of 64 and 4,096 keys, 1 and 64
    /// shards; closures were cut.
    #[test]
    fn journaled_pass_under_a_closure_byte_bound_records_the_sequential_trace() {
        use super::super::journal::{TEST_BOUND, TEST_CUTS, TEST_ORDER};
        let cuts_before = TEST_CUTS.load(Ordering::Relaxed);
        for seed in 0..3 {
            let lattice = Lattice::new(60, seed);
            let initial = lattice.initial();
            for arithmetic in recorded() {
                let (sequential, _, reference) = run_journal(
                    &lattice,
                    &initial,
                    arithmetic,
                    p_tuned(1, 4096),
                    (false, 0, 0),
                    None,
                );
                for (budget, ordered) in [1u64, 4096, 1 << 20]
                    .into_iter()
                    .flat_map(|budget| [(budget, true), (budget, false)])
                {
                    for threads in [2, 8] {
                        for (window_keys, shards) in [(64, 1), (4096, 64)] {
                            let context = format!(
                                "seed {seed} {arithmetic:?} bound {budget} ordered {ordered} t{threads} w{window_keys} s{shards}"
                            );
                            TEST_BOUND.with(|bound| bound.set(Some(Some(budget))));
                            TEST_ORDER.with(|order| order.set(Some(ordered)));
                            let (journal, _, traces) = run_journal(
                                &lattice,
                                &initial,
                                arithmetic,
                                p_tuned(threads, window_keys),
                                (true, window_keys, shards),
                                None,
                            );
                            TEST_BOUND.with(|bound| bound.set(None));
                            TEST_ORDER.with(|order| order.set(None));
                            assert_eq!(journal, sequential, "{context}");
                            assert_eq!(traces, reference, "{context}: trace bytes");
                        }
                    }
                }
            }
        }
        assert!(
            TEST_CUTS.load(Ordering::Relaxed) > cuts_before,
            "the bound must have cut closures"
        );
    }

    /// par-merge: a failing step, and steps that cancel and re-insert one
    /// destination at every other contribution (window and frontier keys):
    /// the journaled pass fails, counts and records exactly as the
    /// sequential scheduler, and its step-cache records are the same bytes.
    #[test]
    fn journaled_failures_cancellations_and_cache_records_are_sequential() {
        let binding = |lattice: &Lattice| {
            OrderedStepCacheBinding::new(
                OrderedStepCacheAdapter::CandidateProgram,
                "ordered journal lattice",
                &lattice.context,
                None,
            )
        };
        let mut heavy = Lattice::new(20, 5);
        let mut heavy_initial = BTreeMap::new();
        // Many parents of phase 0 merge into the same keys of phase 0 (pending
        // keys above them: window keys or frontier keys by the window size,
        // some cancelled before their turn), of a later phase and into
        // terminals, with alternating signs.
        for id in 1000..1240 {
            let sign = if id % 2 == 0 { 1 } else { -1 };
            heavy.explicit.insert(
                [0, id],
                vec![
                    ([0, id - 3], -1),
                    ([0, 6], sign),
                    ([0, 5], 1),
                    ([2, 1], sign),
                    ([2, 0], 2),
                    ([-1, 1], sign),
                ],
            );
            heavy_initial.insert(Lattice::key(0, id), heavy.context.integer(1));
        }
        for id in [5, 6, 997, 998, 999] {
            heavy.explicit.insert([0, id], vec![([-1, id % 4], 1)]);
        }
        for id in [0, 1] {
            heavy.explicit.insert([2, id], vec![([-1, id + 2], 1)]);
        }
        let mut poisoned = Lattice::new(60, 3);
        let (uncached, _) = run(
            &poisoned,
            &poisoned.initial(),
            OrderedWeightArithmetic::Exact,
            sequential(),
        );
        let middle = &uncached.steps[uncached.steps.len() / 2];
        poisoned
            .poisoned
            .insert([middle.powers()[0], middle.powers()[1]]);
        let poisoned_initial = poisoned.initial();
        for (lattice, initial, fails) in [
            (&heavy, heavy_initial, false),
            (&poisoned, poisoned_initial, true),
        ] {
            for arithmetic in recorded() {
                let cached = |scheduler: OrderedSchedulerOptions, journal: (bool, usize, usize)| {
                    let directory = Scratch::new("journal-lattice");
                    let cache =
                        OrderedStepCache::open(&directory.0, binding(lattice), Default::default())
                            .unwrap();
                    let (record, _, traces) = run_journal(
                        lattice,
                        &initial,
                        arithmetic,
                        scheduler,
                        journal,
                        Some(&cache),
                    );
                    let statistics = counted(cache.statistics());
                    cache.save().unwrap();
                    (record, traces, statistics, listing(&directory.0))
                };
                let (sequential, reference, statistics, files) =
                    cached(p_tuned(1, 4096), (false, 0, 0));
                assert_eq!(sequential.output.is_err(), fails);
                if let Ok((output, _)) = &sequential.output {
                    assert!(output.progress.cancelled_terms > 50, "{:?}", output.progress);
                    assert!(output.progress.terminal_cancellations > 0, "{:?}", output.progress);
                }
                for threads in [2, 8] {
                    for (window_keys, shards) in [(1, 1), (2, 4), (64, 64), (4096, 2)] {
                        for repeat in 0..2 {
                            let context = format!(
                                "fails {fails} {arithmetic:?} t{threads} w{window_keys} s{shards} r{repeat}"
                            );
                            let (journal, traces, journal_statistics, journal_files) = cached(
                                p_tuned(threads, window_keys),
                                (true, 0, shards),
                            );
                            assert_eq!(journal, sequential, "{context}");
                            assert_eq!(traces, reference, "{context}: trace bytes");
                            assert_eq!(journal_statistics, statistics, "{context}");
                            assert_eq!(journal_files, files, "{context}: cache files");
                        }
                    }
                }
            }
        }
    }
}
