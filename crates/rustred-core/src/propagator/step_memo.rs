//! rr-alloc: per-thread memos of exact step coefficients (switch
//! `RUSTRED_P_STEP_MEMO`, default ON since M5 batch 3: see [`mode`];
//! `0|off|false` disables it).
//!
//! A p step builds its child coefficients in `Q(d)` with exact Symbolica
//! arithmetic on every application, although the coefficients are functions of
//! a few indices only and repeat across keys (the forward pass of NO3 d2_r8
//! interns about 42 K distinct coefficients for 30 M edges). The memos below
//! keep, per worker thread, the coefficients of
//!
//! - an Insertion step, keyed by the two bubble line powers and the numerator
//!   powers (box and free ISPs): the child weights `Sum_s v_s W_s` of every
//!   monomial of the numerator table, signs applied;
//! - a Route step on a routed sector, keyed by the presentation, the sector
//!   and the non-positive powers of the key: the expansion of the numerator
//!   factors relative to the layered base.
//!
//! A hit costs one hash lookup on the stack key plus one clone per child
//! coefficient; no polynomial arithmetic, and no traffic on a lock shared
//! between workers. Every value is the one the step computes without the memo
//! (the same function of the same inputs); `RUSTRED_P_STEP_MEMO=check` computes
//! both and fails the step on any difference.
//!
//! The memos are thread-local, keyed by a process-unique id of their owner (an
//! Insertion step or a p engine, never an address), and dropped whole when the
//! exact-algebra limits of the calling request change, when a memo exceeds
//! [`MEMO_ENTRIES`] entries, and at the end of every request on the calling
//! thread ([`clear`]; the scheduler's worker threads end with the request).
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use smallvec::SmallVec;

use crate::algebra::{Coefficient, CoefficientContext, ExactAlgebraLimits};

use super::cache_budget::{SHARED_STEP_BYTES, STEP_BYTES, Size, account, coefficient_heap};
use super::engine::EngineHash;
use super::error::PError;

/// Default capacity of a memo (entries; per thread, or of the shared memo).
/// 2^24 since vk5l-physrun (was 2^20): a 1237 five-loop unit fills 2^20
/// entries after ~25 min, and a full memo computes every later step
/// directly (route steps re-expand their numerators): unit 2 3,084.6 s with
/// 2^24 against 4,128.5 s with 2^20, byte-identical, peak RSS +1.3 GB.
/// Memory: one entry is its boxed key (8 B per key element, ~10-25
/// elements), its `Rc` value (an insertion table handle and indices, or a
/// route expansion: offsets + coefficient indices) and its hash-table slot,
/// about 0.2-0.5 KB; distinct coefficients are stored once beside the
/// entries. A full 2^24 memo is thus a few GB (bounded, never cleared
/// within a request).
pub(crate) const MEMO_ENTRIES: usize = 1 << 24;

/// vk5l-physrun: the memo capacity, `RUSTRED_P_STEP_MEMO_ENTRIES` (default
/// [`MEMO_ENTRIES`]); a full memo keeps its entries and its steps compute
/// directly (one stderr line when a memo fills).
pub(crate) fn memo_entries() -> usize {
    static ENTRIES: OnceLock<usize> = OnceLock::new();
    *ENTRIES.get_or_init(|| {
        std::env::var("RUSTRED_P_STEP_MEMO_ENTRIES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(MEMO_ENTRIES)
    })
}

/// Insertion steps with more child weights (numerator-table monomials) than
/// `RUSTRED_P_STEP_MEMO_MAX_CHILDREN` (default 512) are admitted to the memo
/// only on their SECOND occurrence ([`admit_large`]): in T277's phase-15
/// stretch every such step was new and never hit again (+5.7 M kept
/// coefficients per ~200 s, 141 GiB), while in ordinary phases large steps
/// are reused (refusing them outright doubled the record time on the T277
/// phase-14 copy, 1,174 s vs 582 s for the same op window).
pub(crate) fn max_children() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("RUSTRED_P_STEP_MEMO_MAX_CHILDREN")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(512)
    })
}

/// Doorkeeper of the large Insertion steps: true when the step `key` was
/// seen before (admit it to the memo now), false on its first occurrence
/// (compute it directly and remember its 64-bit hash). The set of hashes is
/// cleared when it reaches 2^22 entries (~64 MB), so a step must recur within
/// that window to be admitted. Values never depend on it (memo on and off
/// give identical results); it only changes which steps the memo holds.
pub(crate) fn admit_large(key: &[i64]) -> bool {
    use std::hash::{Hash, Hasher};
    // RUSTRED_P_STEP_MEMO_LARGE=never: large steps are never memoised (the
    // plain bound: T277's phase-15 stretch stayed <= 34 GiB through 4.92 G
    // ops, at 2x the record time in ordinary phases); default 'second'.
    static NEVER: OnceLock<bool> = OnceLock::new();
    if *NEVER.get_or_init(|| {
        std::env::var("RUSTRED_P_STEP_MEMO_LARGE")
            .as_deref()
            .map(str::trim)
            == Ok("never")
    }) {
        return false;
    }
    static SEEN: std::sync::Mutex<Option<std::collections::HashSet<u64>>> =
        std::sync::Mutex::new(None);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    let hash = hasher.finish();
    let Ok(mut seen) = SEEN.lock() else {
        return false;
    };
    let seen = seen.get_or_insert_with(Default::default);
    if seen.contains(&hash) {
        return true;
    }
    if seen.len() >= 1 << 22 {
        seen.clear();
    }
    seen.insert(hash);
    false
}

/// lane bytebound: the mode of a step on this thread: [`mode`], except that
/// under `RUSTRED_P_CACHE_BUDGET_GB` a bypassed step memo
/// ([`super::cache_budget::step_bypassed`]) takes the exact path of `Off`.
pub(crate) fn effective_mode() -> MemoMode {
    let mode = mode();
    if mode == MemoMode::On && super::cache_budget::step_bypassed() {
        MemoMode::Off
    } else {
        mode
    }
}

thread_local! {
    /// lane bytebound: the generation of this thread's memo state, bumped at
    /// every reset of the state while a budget is set (outside `State`, which
    /// a reset replaces). Local handles and `Held::Local` values carry it; a
    /// value of an earlier generation is refused, never resolved through the
    /// new coefficient table.
    static GENERATION: std::cell::Cell<u16> = const { std::cell::Cell::new(0) };
}

/// The generation of this thread's memo state (0 without a budget).
pub(crate) fn generation() -> u16 {
    GENERATION.with(std::cell::Cell::get)
}

/// A reset of this thread's state: under a budget, a new generation.
fn next_generation() {
    if super::cache_budget::active() {
        GENERATION.with(|generation| generation.set(generation.get().wrapping_add(1)));
    }
}

/// The error of a memo value or handle of an earlier generation.
pub(crate) fn stale() -> PError {
    PError::Contract(
        "a step memo value of an earlier memo generation (the memo was reset under \
         RUSTRED_P_CACHE_BUDGET_GB while the value was held): refused"
            .to_owned(),
    )
}

/// lane bytebound: drop this thread's memo state for the budget (at a key
/// boundary or a phase end; the caller drops the light-handle cache).
pub(crate) fn reset_for_budget() {
    clear();
}

/// What `RUSTRED_P_STEP_MEMO` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemoMode {
    Off,
    On,
    /// Memo and direct computation, compared on every step.
    Check,
}

/// The memo mode of every p request of this process: ON by default (M5
/// batch 3, coordinator 2026-11-11 14:16Z: -23..-35 % one-thread reduce on
/// every r8 cell, byte-identical); `RUSTRED_P_STEP_MEMO=0|off|false`
/// disables it, `=check` compares memo and direct computation on every step.
pub(crate) fn mode() -> MemoMode {
    static MODE: OnceLock<MemoMode> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("RUSTRED_P_STEP_MEMO").as_deref() {
        Ok("0" | "off" | "false") => MemoMode::Off,
        Ok("check") => MemoMode::Check,
        _ => MemoMode::On,
    })
}

/// A process-unique id of a memo owner.
pub(crate) fn next_uid() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The key of a memo entry, built on the stack for every p key of the 4L
/// and 5L libraries (owner id, a few tags, at most ~20 powers); stored boxed.
pub(crate) type MemoKey = SmallVec<[i64; 32]>;

/// Child weights of an Insertion step: one per monomial of its numerator
/// table, `None` where the weight is zero, else an index into this thread's
/// coefficient table ([`coefficients`]).
pub(crate) struct InsertionWeights {
    pub table: std::sync::Arc<super::kernel::NumeratorTable>,
    pub weights: Vec<Option<u32>>,
}

/// Endpoints of a routed numerator expansion: target powers relative to the
/// layered base (`arity` entries per endpoint, `i8`), with the index of their
/// coefficient in this thread's coefficient table.
pub(crate) struct RouteExpansion {
    pub arity: usize,
    pub offsets: Vec<i8>,
    pub coefficients: Vec<u32>,
}

/// A memo value: this thread's (`Rc`, with the memo generation that issued
/// its indices) or the shared memo's (`Arc`).
pub(crate) enum Held<V> {
    Local(Rc<V>, u16),
    /// A shared memo value and the memo whose table its indices name. The
    /// memo travels with the value (as before fwd-opt 93126217): a thread
    /// that reaches the shared memo outside a counted request (its lookups
    /// see `SHARED_ACTIVE > 0` from another request) may hold the value after
    /// that request dropped the memo, and resolving its indices through a
    /// newer memo failed ("an interned shared memo coefficient", batch-6 gate).
    Shared(std::sync::Arc<V>, std::sync::Arc<SharedMemo>),
}

impl<V> std::ops::Deref for Held<V> {
    type Target = V;
    fn deref(&self) -> &V {
        match self {
            Held::Local(value, _) => value,
            Held::Shared(value, _) => value,
        }
    }
}

struct Memo<V> {
    entries: HashMap<Box<[i64]>, Rc<V>, EngineHash>,
    /// Charged bytes of `entries`' own table (lane bytebound).
    table: u64,
    hits: u64,
    misses: u64,
}

impl<V> Default for Memo<V> {
    fn default() -> Self {
        Self {
            entries: HashMap::default(),
            table: 0,
            hits: 0,
            misses: 0,
        }
    }
}

impl<V> Memo<V> {
    /// Insert an entry charged `bytes` (with the entries' table growth, minus
    /// a replaced entry); returns the charge.
    fn put(&mut self, key: &[i64], value: Rc<V>, size: impl Fn(&V) -> Size) -> i64 {
        let mut delta = (Size::vec::<i64>(key.len()) + size(&value)).charge() as i64;
        if let Some(old) = self.entries.insert(key.into(), value) {
            delta -= (Size::vec::<i64>(key.len()) + size(&old)).charge() as i64;
        }
        let table = Size::map::<Box<[i64]>, Rc<V>>(self.entries.capacity()).charge();
        delta += table as i64 - self.table as i64;
        self.table = table;
        delta
    }
}

/// The `Rc` block of a memo value.
fn rc_block<V>() -> Size {
    Size::block(2 * std::mem::size_of::<usize>() + std::mem::size_of::<V>())
}

/// Heap of an Insertion entry's value (its table is counted apart, while it
/// lives: `cache_budget::TABLES_LIVE`).
fn insertion_size(value: &InsertionWeights) -> Size {
    rc_block::<InsertionWeights>() + Size::vec::<Option<u32>>(value.weights.capacity())
}

/// Heap of a Route entry's value.
fn route_size(value: &RouteExpansion) -> Size {
    rc_block::<RouteExpansion>()
        + Size::vec::<i8>(value.offsets.capacity())
        + Size::vec::<u32>(value.coefficients.capacity())
}

/// The distinct coefficients of this thread's memo values, each stored once
/// (on this thread's polynomial context, [`rehome`]).
#[derive(Default)]
struct Coefficients {
    index: HashMap<Coefficient, u32, EngineHash>,
    values: Vec<Coefficient>,
    /// Bytes charged by [`Self::intern`] and not yet taken by the state.
    pending: u64,
}

impl Coefficients {
    fn intern(&mut self, coefficient: &Coefficient) -> u32 {
        if let Some(&index) = self.index.get(coefficient) {
            return index;
        }
        let index = u32::try_from(self.values.len()).expect("fewer than 2^32 memo coefficients");
        let value = rehome(coefficient);
        let before = Size::vec::<Coefficient>(self.values.capacity())
            + Size::map::<Coefficient, u32>(self.index.capacity());
        // Stored twice: in `values` and as the key of `index`.
        let mut size = coefficient_heap(&value);
        self.values.push(value.clone());
        size += coefficient_heap(&self.values[self.values.len() - 1]);
        self.index.insert(value, index);
        size += Size::vec::<Coefficient>(self.values.capacity())
            + Size::map::<Coefficient, u32>(self.index.capacity())
            - before;
        self.pending += size.charge();
        index
    }
}

#[derive(Default)]
struct State {
    limits: Option<ExactAlgebraLimits>,
    insertion: Memo<InsertionWeights>,
    route: Memo<RouteExpansion>,
    coefficients: Coefficients,
    full_reported: bool,
    /// Charged bytes of this state (lane bytebound), part of `STEP_BYTES`.
    bytes: u64,
    /// Tests: where the drop of this state reports what it discharged.
    #[cfg(test)]
    dropped: Option<std::sync::Arc<AtomicU64>>,
}

/// A thread that exits with entries (a request that ended early, a worker's
/// memo) gives its bytes back: `STEP_BYTES` counts live states only.
impl Drop for State {
    fn drop(&mut self) {
        let discharged = self.discharge();
        #[cfg(test)]
        if let Some(dropped) = &self.dropped {
            dropped.store(discharged, Ordering::Relaxed);
        }
        #[cfg(not(test))]
        let _ = discharged;
    }
}

impl State {
    /// Charge `delta` bytes (plus what the coefficient table charged).
    fn charge(&mut self, delta: i64) {
        let delta = delta + std::mem::take(&mut self.coefficients.pending) as i64;
        self.bytes = (self.bytes as i64 + delta) as u64;
        account(&STEP_BYTES, delta);
    }

    /// Discharge everything this state holds (before a reset); returns the
    /// bytes it gave back.
    fn discharge(&mut self) -> u64 {
        let bytes = self.bytes;
        account(&STEP_BYTES, -(bytes as i64));
        self.bytes = 0;
        bytes
    }

    /// Forget everything when the limits change; whether a new entry may be
    /// added. A full memo keeps its entries and stops memoising (the caller
    /// computes directly, as with the full shared memo) instead of resetting
    /// itself: its coefficient indices must stay valid for the whole request,
    /// since light-step handles cache handle -> coefficient per request
    /// (ModularRecorder::scale_handle, the layered HANDLES; memo-audit class H).
    fn admit(&mut self, limits: ExactAlgebraLimits) -> bool {
        if self.limits != Some(limits) {
            self.discharge();
            next_generation();
            self.insertion.entries = HashMap::default();
            self.insertion.table = 0;
            self.route.entries = HashMap::default();
            self.route.table = 0;
            self.coefficients = Coefficients::default();
            self.limits = Some(limits);
        }
        let room = self.insertion.entries.len() + self.route.entries.len() < memo_entries();
        if !room && !self.full_reported {
            self.full_reported = true;
            eprintln!(
                "rustred step memo: full at {} entries (insertion {}, route {}, coefficients {})",
                memo_entries(),
                self.insertion.entries.len(),
                self.route.entries.len(),
                self.coefficients.values.len()
            );
        }
        room
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    /// Spent child power vectors of this thread, for reuse (always on: it
    /// changes no value).
    static POWERS: RefCell<Vec<Vec<i64>>> = const { RefCell::new(Vec::new()) };
}

/// Most spent power vectors kept per thread.
const POOL: usize = 1024;

/// rr-alloc: an empty power vector for a child of a step, from this thread's
/// pool of spent ones (no allocation in the steady state of a reduction).
pub(crate) fn take_powers() -> Vec<i64> {
    POWERS
        .with(|pool| pool.borrow_mut().pop())
        .unwrap_or_default()
}

/// rr-alloc: return the power vector of a consumed child to this thread's pool.
pub(crate) fn put_powers(mut powers: Vec<i64>) {
    if powers.capacity() == 0 || powers.capacity() > 256 {
        return;
    }
    powers.clear();
    POWERS.with(|pool| {
        let mut pool = pool.borrow_mut();
        if pool.len() < POOL {
            pool.push(powers);
        }
    });
}

/// `f` on the memo coefficients (the values the indices of
/// [`InsertionWeights`] and [`RouteExpansion`] name): `get(i)` is a copy of
/// coefficient `i` (on this thread's polynomial context, [`rehome`]).
#[allow(dead_code)] // memo API kept for the check mode and callers without a memo handle (rr-alloc)
pub(crate) fn coefficients<R>(f: impl FnOnce(&dyn Fn(u32) -> Coefficient) -> R) -> R {
    if shared_enabled() {
        return with_shared(|memo| f(&|index| rehome(memo.coefficient(index))));
    }
    local_coefficients(f)
}

/// fwd-opt: the value of index `index` of the current shared memo (on this
/// thread's polynomial context), when the shared memo is in use.
pub(crate) fn shared_value(index: u32) -> Option<Coefficient> {
    if !shared_enabled() {
        return None;
    }
    Some(with_shared(|memo| rehome(memo.coefficient(index))))
}

/// fwd-opt: the value of index `index` of this thread's memo.
pub(crate) fn local_value(index: u32) -> Option<Coefficient> {
    STATE.with(|state| {
        state
            .borrow()
            .coefficients
            .values
            .get(index as usize)
            .cloned()
    })
}

/// [`coefficients`] for the indices of `held`: the table of the memo that
/// issued them (the mode is decided once per lookup, by [`insertion`] or
/// [`route_lookup`]).
pub(crate) fn coefficients_of<V, R>(
    held: &Held<V>,
    f: impl FnOnce(&dyn Fn(u32) -> Coefficient) -> R,
) -> Result<R, PError> {
    match held {
        Held::Shared(_, memo) => Ok(f(&|index| rehome(memo.coefficient(index)))),
        Held::Local(_, issued) if *issued != generation() => Err(stale()),
        Held::Local(..) => Ok(local_coefficients(f)),
    }
}

fn local_coefficients<R>(f: impl FnOnce(&dyn Fn(u32) -> Coefficient) -> R) -> R {
    STATE.with(|state| {
        let state = state.borrow();
        let values = &state.coefficients.values;
        f(&|index| values[index as usize].clone())
    })
}

/// Whether memo values move to a polynomial context of their thread
/// (`RUSTRED_P_STEP_MEMO_REHOME=0` keeps the shared one; default: move).
fn rehome_enabled() -> bool {
    static REHOME: OnceLock<bool> = OnceLock::new();
    *REHOME.get_or_init(|| std::env::var("RUSTRED_P_STEP_MEMO_REHOME").as_deref() != Ok("0"))
}

thread_local! {
    /// Zero polynomials owning this thread's polynomial contexts, one per
    /// variable map met recently (rr-par2: several families' maps alternate;
    /// one slot was rebuilt on every alternation).
    static HOME: RefCell<Vec<crate::algebra::CoefficientPolynomial>> = const { RefCell::new(Vec::new()) };
}

/// rr-alloc, the 16-thread lever: `coefficient` with both polynomials on
/// this thread's own polynomial context (same ring, same variable map, so
/// equal, hashing and comparing as before). Every Symbolica polynomial holds
/// an `Arc` of its context and every clone and drop updates its count: memo
/// values cloned once per edge on a worker would otherwise all update the one
/// count of the library's context, from every worker. Symbolica merges equal
/// contexts on arithmetic (`unify_variables`), so nothing else changes.
pub(crate) fn rehome(coefficient: &Coefficient) -> Coefficient {
    if !rehome_enabled() {
        return coefficient.clone();
    }
    HOME.with(|home| {
        let mut home = home.borrow_mut();
        let variables = coefficient.numerator.variables();
        let at = match home.iter().position(|zero| {
            std::sync::Arc::ptr_eq(zero.variables(), variables)
                && zero.ring() == coefficient.numerator.ring()
        }) {
            Some(at) => at,
            None => {
                if home.len() >= HOME_SLOTS {
                    home.remove(0);
                }
                home.push(crate::algebra::CoefficientPolynomial::new(
                    coefficient.numerator.ring(),
                    None,
                    std::sync::Arc::clone(variables),
                ));
                home.len() - 1
            }
        };
        let zero = &home[at];
        let moved = |polynomial: &crate::algebra::CoefficientPolynomial| {
            if !std::sync::Arc::ptr_eq(polynomial.variables(), variables) {
                return polynomial.clone();
            }
            let mut copy = zero.clone();
            copy.coefficients.clone_from(&polynomial.coefficients);
            copy.exponents.clone_from(&polynomial.exponents);
            copy
        };
        Coefficient {
            numerator: moved(&coefficient.numerator),
            denominator: moved(&coefficient.denominator),
        }
    })
}

/// `RUSTRED_P_HOME_CONTEXT` (rr-par2; on by default since M5 batch 4,
/// `0`/`off`/`false` disables; multi-thread requests only): Insertion
/// weights are computed on a copy of the coefficient context whose template
/// lives on this thread's polynomial context ([`with_home_context`]).
fn home_context_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("RUSTRED_P_HOME_CONTEXT").as_deref(),
            Ok("0" | "off" | "false")
        )
    })
}

thread_local! {
    /// This thread's copies of the coefficient contexts seen recently by
    /// [`with_home_context`] (same names and variable map, template rehomed).
    static HOME_CONTEXT: RefCell<Vec<CoefficientContext>> = const { RefCell::new(Vec::new()) };
}

/// Variable maps (and contexts) remembered per thread.
const HOME_SLOTS: usize = 16;

/// rr-par2: `f` on `context`, or (switch on) on its copy whose constants
/// (`zero`, `one`, `integer`, ...) are made on this thread's polynomial
/// context. Every polynomial derived from the library context clones and
/// drops the one `Arc` of that context, from every worker; derived from the
/// copy they touch only this thread's. Same ring, same variable map (the same
/// `Arc`), so every value, comparison and hash is the one of `context`.
pub(crate) fn with_home_context<R>(
    context: &CoefficientContext,
    f: impl FnOnce(&CoefficientContext) -> R,
) -> R {
    // One-thread requests (marked by `begin`) have no reference counts to
    // share: measured +12..+37 % at one thread with the copy.
    if !home_context_enabled() || SINGLE.with(std::cell::Cell::get) {
        return f(context);
    }
    HOME_CONTEXT.with(|home| {
        let find = |home: &[CoefficientContext]| home.iter().position(|c| c.shares_maps(context));
        if find(&home.borrow()).is_none()
            && let Ok(mut slots) = home.try_borrow_mut()
        {
            if slots.len() >= HOME_SLOTS {
                slots.remove(0);
            }
            slots.push(context.with_template(rehome(context.template())));
        }
        match home.try_borrow() {
            Ok(guard) => match find(&guard) {
                Some(at) => f(&guard[at]),
                None => f(context),
            },
            Err(_) => f(context),
        }
    })
}

/// The outcome of an Insertion memo lookup ([`insertion`]).
///
/// Weights computed on a miss that cannot be stored (the shared memo's
/// coefficient table is full, or a cache budget refuses the entry) are handed
/// back (`Computed`): the caller emits them as its direct path emits the
/// weights it computes, instead of computing the same weights a second time.
pub(crate) enum InsertionLookup {
    /// A memo holds the weights (a hit, or computed now and stored).
    Held(Held<InsertionWeights>),
    /// Computed on this miss but not stored (the shared memo's coefficient
    /// table is full, or a cache budget refused the entry): the numerator
    /// table and the weight of each of its monomials, exactly as `compute`
    /// returned them; the caller emits them.
    Computed(
        std::sync::Arc<super::kernel::NumeratorTable>,
        Vec<Option<Coefficient>>,
    ),
    /// Not memoised (the per-thread memo is full before computing): the
    /// caller computes directly.
    Direct,
}

#[cfg(test)]
impl InsertionLookup {
    /// The memo's value, if a memo holds the weights (tests).
    pub(crate) fn held(self) -> Option<Held<InsertionWeights>> {
        match self {
            InsertionLookup::Held(held) => Some(held),
            InsertionLookup::Computed(..) | InsertionLookup::Direct => None,
        }
    }
}

/// The Insertion weights of `key`, from this thread's memo or `compute`
/// (the numerator table and the weight of each of its monomials).
#[allow(clippy::type_complexity)]
pub(crate) fn insertion(
    key: &[i64],
    limits: ExactAlgebraLimits,
    compute: impl FnOnce() -> Result<
        (
            std::sync::Arc<super::kernel::NumeratorTable>,
            Vec<Option<Coefficient>>,
        ),
        PError,
    >,
) -> Result<InsertionLookup, PError> {
    if shared_enabled() {
        return with_shared(|memo| {
            if let Some(value) = memo.get(key, true, limits, |shard| &shard.insertion) {
                return Ok(InsertionLookup::Held(Held::Shared(
                    value,
                    std::sync::Arc::clone(memo),
                )));
            }
            let (table, weights) = compute()?;
            let Some(indices) = weights
                .iter()
                .map(|weight| match weight {
                    None => Some(None),
                    Some(w) => memo.intern(w).map(Some),
                })
                .collect::<Option<Vec<_>>>()
            else {
                // The coefficient table is full: nothing is stored; the
                // computed weights go back to the caller.
                return Ok(InsertionLookup::Computed(table, weights));
            };
            let value = std::sync::Arc::new(InsertionWeights {
                table,
                weights: indices,
            });
            memo.put(
                key,
                limits,
                |shard| &mut shard.insertion,
                &value,
                insertion_size(&value),
            );
            Ok(InsertionLookup::Held(Held::Shared(
                value,
                std::sync::Arc::clone(memo),
            )))
        });
    }
    STATE.with(|state| {
        {
            let mut state = state.borrow_mut();
            let room = state.admit(limits);
            if let Some(value) = state.insertion.entries.get(key).cloned() {
                state.insertion.hits += 1;
                return Ok(InsertionLookup::Held(Held::Local(value, generation())));
            }
            state.insertion.misses += 1;
            if !room {
                // Full: compute directly (the caller's direct path).
                return Ok(InsertionLookup::Direct);
            }
        }
        // Computed outside the borrow (a panic in it must not poison the cell).
        let (table, weights) = compute()?;
        // lane bytebound admission (budget set): an entry of more than a fifth
        // of the budget is not kept; the caller uses the computed weights.
        if super::cache_budget::active() {
            let mut size = Size::vec::<Option<u32>>(weights.len());
            for weight in weights.iter().flatten() {
                size += coefficient_heap(weight) + coefficient_heap(weight);
            }
            if !super::cache_budget::admits(size.charge()) {
                return Ok(InsertionLookup::Computed(table, weights));
            }
        }
        let mut state = state.borrow_mut();
        let weights = weights
            .iter()
            .map(|weight| weight.as_ref().map(|w| state.coefficients.intern(w)))
            .collect();
        let value = Rc::new(InsertionWeights { table, weights });
        let delta = state.insertion.put(key, Rc::clone(&value), insertion_size);
        state.charge(delta);
        Ok(InsertionLookup::Held(Held::Local(value, generation())))
    })
}

/// walk1 (batch-5 WK-3): the outcome of a Route memo lookup.
pub(crate) enum RouteLookup {
    /// A memo entry (a hit, or the computed expansion just kept).
    Held(Held<RouteExpansion>),
    /// Computed and not kept (an offset beyond `i8`, a coefficient or the
    /// entry refused by the memo's bounds): target arity, relative endpoint
    /// powers and coefficients, for the caller to build the step from once,
    /// so that the transport is not computed a second time.
    Computed(usize, Vec<i64>, Vec<Coefficient>),
    /// Not computed (this thread's memo is full): the caller transports
    /// directly.
    Direct,
}

impl RouteLookup {
    #[cfg(test)]
    fn into_held(self) -> Option<Held<RouteExpansion>> {
        match self {
            Self::Held(held) => Some(held),
            Self::Computed(..) | Self::Direct => None,
        }
    }
}

/// The routed expansion of `key`, from this thread's memo or `compute`
/// (target arity, relative endpoint powers and coefficients); `None` when it
/// is not kept (the caller then transports directly). See [`route_lookup`]:
/// the walk calls that one since walk1's WK-3, this form serves the tests.
#[cfg(test)]
#[allow(clippy::type_complexity)]
pub(crate) fn route(
    key: &[i64],
    limits: ExactAlgebraLimits,
    compute: impl FnOnce() -> Result<(usize, Vec<i64>, Vec<Coefficient>), PError>,
) -> Result<Option<Held<RouteExpansion>>, PError> {
    route_lookup(key, limits, compute).map(RouteLookup::into_held)
}

/// The routed expansion of `key`, from this thread's memo or `compute`
/// (target arity, relative endpoint powers and coefficients), with the
/// computed expansion handed back when the memo does not keep it
/// ([`RouteLookup::Computed`]).
#[allow(clippy::type_complexity)]
pub(crate) fn route_lookup(
    key: &[i64],
    limits: ExactAlgebraLimits,
    compute: impl FnOnce() -> Result<(usize, Vec<i64>, Vec<Coefficient>), PError>,
) -> Result<RouteLookup, PError> {
    if shared_enabled() {
        return with_shared(|memo| {
            if let Some(value) = memo.get(key, false, limits, |shard| &shard.route) {
                return Ok(RouteLookup::Held(Held::Shared(
                    value,
                    std::sync::Arc::clone(memo),
                )));
            }
            let (arity, wide, values) = compute()?;
            let Ok(offsets) = wide
                .iter()
                .map(|&o| i8::try_from(o))
                .collect::<Result<Vec<i8>, _>>()
            else {
                return Ok(RouteLookup::Computed(arity, wide, values));
            };
            let Some(coefficients) = values
                .iter()
                .map(|c| memo.intern(c))
                .collect::<Option<Vec<_>>>()
            else {
                return Ok(RouteLookup::Computed(arity, wide, values));
            };
            let value = std::sync::Arc::new(RouteExpansion {
                arity,
                offsets,
                coefficients,
            });
            memo.put(
                key,
                limits,
                |shard| &mut shard.route,
                &value,
                route_size(&value),
            );
            Ok(RouteLookup::Held(Held::Shared(
                value,
                std::sync::Arc::clone(memo),
            )))
        });
    }
    STATE.with(|state| {
        {
            let mut state = state.borrow_mut();
            let room = state.admit(limits);
            if let Some(value) = state.route.entries.get(key).cloned() {
                state.route.hits += 1;
                return Ok(RouteLookup::Held(Held::Local(value, generation())));
            }
            state.route.misses += 1;
            if !room {
                // Full: transport directly (the caller's direct path).
                return Ok(RouteLookup::Direct);
            }
        }
        let (arity, wide, values) = compute()?;
        let Ok(offsets) = wide
            .iter()
            .map(|&o| i8::try_from(o))
            .collect::<Result<Vec<i8>, _>>()
        else {
            return Ok(RouteLookup::Computed(arity, wide, values));
        };
        // lane bytebound admission (budget set), as for Insertion entries.
        if super::cache_budget::active() {
            let mut size = Size::vec::<i8>(offsets.len());
            for coefficient in &values {
                size += coefficient_heap(coefficient) + coefficient_heap(coefficient);
            }
            if !super::cache_budget::admits(size.charge()) {
                return Ok(RouteLookup::Computed(arity, wide, values));
            }
        }
        let mut state = state.borrow_mut();
        let coefficients = values
            .iter()
            .map(|c| state.coefficients.intern(c))
            .collect();
        let value = Rc::new(RouteExpansion {
            arity,
            offsets,
            coefficients,
        });
        let delta = state.route.put(key, Rc::clone(&value), route_size);
        state.charge(delta);
        Ok(RouteLookup::Held(Held::Local(value, generation())))
    })
}

/// helper-vh2 B3: sizes of this thread's pools (spent power vectors, home
/// polynomial contexts, home coefficient contexts).
pub(crate) fn thread_pools() -> [usize; 3] {
    [
        POWERS.with(|pool| pool.borrow().len()),
        HOME.with(|home| home.borrow().len()),
        HOME_CONTEXT.with(|home| home.borrow().len()),
    ]
}

/// helper-vh2 B3: drop this thread's pools and memo state.
pub(crate) fn release_thread_pools() {
    POWERS.with(|pool| *pool.borrow_mut() = Vec::new());
    HOME.with(|home| *home.borrow_mut() = Vec::new());
    HOME_CONTEXT.with(|home| *home.borrow_mut() = Vec::new());
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.discharge();
        *state = State::default();
    });
    next_generation();
}

/// Charged bytes of this thread's memo state (lane bytebound).
pub(crate) fn local_bytes() -> u64 {
    STATE.with(|state| state.try_borrow().map_or(0, |state| state.bytes))
}

/// Drop this thread's memo entries (end of a request); the shared memo is
/// dropped when no request uses it any more ([`begin`]).
pub(crate) fn clear() {
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let (insertion, route) = (
            (state.insertion.hits, state.insertion.misses),
            (state.route.hits, state.route.misses),
        );
        state.discharge();
        next_generation();
        *state = State::default();
        (state.insertion.hits, state.insertion.misses) = insertion;
        (state.route.hits, state.route.misses) = route;
    });
}

/// walk1 (lever A): drop the Insertion entries of the step memos at the end
/// of an Apply phase: those of the shared memo (when no other request uses
/// it) and those of the calling thread's own memo. Each entry holds its
/// numerator table alive ([`InsertionWeights::table`]), so without this the
/// kernel memos could never give the tables of a finished phase back
/// ([`super::cache_budget::release_kernel_memos`] skips a table held
/// elsewhere). Values are pure functions of their keys: a later step of the
/// same key computes the same weights again. The Route entries and the
/// coefficient tables stay (light handles name coefficients by index for the
/// whole request); a step that holds an entry keeps its own `Arc` / `Rc`.
/// Returns (entries dropped, bytes discharged).
pub(crate) fn release_insertion_entries() -> (u64, u64) {
    let mut released = (0u64, 0u64);
    if let Some(memo) = shared_memo_if_alone() {
        let (entries, bytes) = memo.release_insertion();
        released.0 += entries;
        released.1 += bytes;
    }
    STATE.with(|state| {
        let Ok(mut state) = state.try_borrow_mut() else {
            return;
        };
        let state = &mut *state;
        if state.insertion.entries.is_empty() {
            return;
        }
        let mut bytes = state.insertion.table;
        let entries = state.insertion.entries.len() as u64;
        for (key, value) in std::mem::take(&mut state.insertion.entries) {
            bytes += (Size::vec::<i64>(key.len()) + insertion_size(&value)).charge();
        }
        state.insertion.table = 0;
        let bytes = bytes.min(state.bytes);
        state.bytes -= bytes;
        account(&STEP_BYTES, -(bytes as i64));
        released.0 += entries;
        released.1 += bytes;
    });
    released
}

/// The shared memo, when no OTHER request uses it (the calling request
/// counts in `SHARED_ACTIVE` when it runs on several threads).
fn shared_memo_if_alone() -> Option<std::sync::Arc<SharedMemo>> {
    let memo = SHARED_MEMO.lock().unwrap_or_else(|e| e.into_inner());
    let mine = u64::from(shared_requested() && !single_thread());
    if SHARED_ACTIVE.load(Ordering::Acquire) <= mine {
        memo.clone()
    } else {
        None
    }
}

/// walk1 (lever B): the budget's flush of the shared memo's Insertion entries
/// (a sweep left the covered bytes over the budget: the tables these entries
/// hold were skipped as pinned). As [`release_insertion_entries`] for the
/// shared memo only; returns the entries dropped.
pub(crate) fn release_shared_insertion_for_budget() -> u64 {
    shared_memo_if_alone().map_or(0, |memo| memo.release_insertion().0)
}

/// `(insertion hits, misses, entries, route hits, misses, entries,
/// distinct coefficients)` of this thread's memos (diagnostics and tests).
pub(crate) fn counters() -> [u64; 7] {
    if shared_requested()
        && SHARED_MEMO
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    {
        return with_shared(|memo| memo.counters());
    }
    STATE.with(|state| {
        let state = state.borrow();
        [
            state.insertion.hits,
            state.insertion.misses,
            state.insertion.entries.len() as u64,
            state.route.hits,
            state.route.misses,
            state.route.entries.len() as u64,
            state.coefficients.values.len() as u64,
        ]
    })
}

/// `RUSTRED_P_STEP_MEMO_SHARED` (rr-par; ON by default since M5 batch 3,
/// `0`/`off`/`false` disables it; only requests on several threads): with the
/// memo on, ONE memo shared by every thread of the process instead of one
/// per thread (16 copies at 16 threads). Entries are sharded under
/// read-write locks; the distinct coefficients are stored once in an
/// append-only table read without a lock, and copied onto the reading
/// thread's polynomial context ([`rehome`]). The memo is bounded
/// ([`MEMO_ENTRIES`] entries, [`SHARED_COEFFICIENTS`] coefficients): beyond
/// that a step computes directly. It lives while requests use it (a count
/// of active requests, [`begin`] / [`clear`]) and is dropped after the last
/// one. Values are those of the per-thread memo (same keys, same
/// computations).
pub(crate) fn shared_enabled() -> bool {
    // Only for requests on several threads: one thread has nothing to share
    // and keeps the cheaper per-thread memo (a one-thread request runs all
    // its steps on its calling thread, marked by `begin`).
    shared_requested()
        && !SINGLE.with(std::cell::Cell::get)
        && SHARED_ACTIVE.load(Ordering::Relaxed) > 0
}

thread_local! {
    /// This thread runs a one-thread request (per-thread memo).
    static SINGLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// fwd-opt: whether this thread runs a one-thread request ([`begin`]).
pub(crate) fn single_thread() -> bool {
    SINGLE.with(std::cell::Cell::get)
}

/// Tests: whether multi-thread requests use the shared memo (the switches).
#[cfg(test)]
pub(crate) fn shared_enabled_by_default() -> bool {
    shared_requested()
}

fn shared_requested() -> bool {
    static SHARED: OnceLock<bool> = OnceLock::new();
    *SHARED.get_or_init(|| {
        mode() != MemoMode::Off
            && !matches!(
                std::env::var("RUSTRED_P_STEP_MEMO_SHARED").as_deref(),
                Ok("0" | "off" | "false")
            )
    })
}

/// Distinct coefficients of the shared memo.
pub(crate) const SHARED_COEFFICIENTS: usize = 1 << 20;
const CHUNK: usize = 1 << 12;
const SHARDS: usize = 64;

#[derive(Default)]
struct Shard {
    insertion: HashMap<Box<[i64]>, std::sync::Arc<InsertionWeights>, EngineHash>,
    route: HashMap<Box<[i64]>, std::sync::Arc<RouteExpansion>, EngineHash>,
}

pub(crate) struct SharedMemo {
    /// The limits of the first request (rr-par2: set once, read lock-free).
    limits: OnceLock<ExactAlgebraLimits>,
    shards: Box<[std::sync::RwLock<Shard>]>,
    entries: AtomicU64,
    #[allow(clippy::type_complexity)] // chunked append-only coefficient table (rr-par)
    chunks: Box<[OnceLock<Box<[OnceLock<Coefficient>]>>]>,
    /// rr-par2: the coefficient index, sharded by value (Fx hash), and the
    /// next free index. Index numbering follows the arrival order of the
    /// threads (as with one lock); the values the indices name do not.
    index: Box<[std::sync::Mutex<HashMap<Coefficient, u32, FxLiteBuild>>]>,
    next: std::sync::atomic::AtomicUsize,
    /// Hit/miss counters per shard (fwd-opt: one shared line was updated
    /// by every lookup of every worker).
    stats: Box<[PaddedStats]>,
    /// Charged bytes (lane bytebound, counted only: entries and coefficients,
    /// without the growth of the sharded tables), part of `SHARED_STEP_BYTES`.
    bytes: AtomicU64,
}

impl Drop for SharedMemo {
    fn drop(&mut self) {
        account(&SHARED_STEP_BYTES, -(*self.bytes.get_mut() as i64));
    }
}

impl SharedMemo {
    fn charge(&self, size: Size) {
        let bytes = size.charge();
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        account(&SHARED_STEP_BYTES, bytes as i64);
    }
}

#[derive(Default)]
#[repr(align(128))]
struct PaddedStats([AtomicU64; 4]);

#[derive(Clone, Copy, Default)]
struct FxLiteBuild;

impl std::hash::BuildHasher for FxLiteBuild {
    type Hasher = FxLite;
    fn build_hasher(&self) -> FxLite {
        FxLite(0)
    }
}

impl SharedMemo {
    fn new() -> Self {
        Self {
            limits: OnceLock::new(),
            shards: (0..SHARDS).map(|_| Default::default()).collect(),
            entries: AtomicU64::new(0),
            chunks: (0..SHARED_COEFFICIENTS / CHUNK)
                .map(|_| OnceLock::new())
                .collect(),
            index: (0..SHARDS).map(|_| Default::default()).collect(),
            next: std::sync::atomic::AtomicUsize::new(0),
            stats: (0..SHARDS).map(|_| PaddedStats::default()).collect(),
            bytes: AtomicU64::new(0),
        }
    }

    fn shard_index(&self, key: &[i64]) -> usize {
        use std::hash::{Hash, Hasher};
        let mut h = FxLite(0);
        key.hash(&mut h);
        (h.finish() as usize) % SHARDS
    }

    fn shard(&self, key: &[i64]) -> &std::sync::RwLock<Shard> {
        &self.shards[self.shard_index(key)]
    }

    /// The memo applies to requests with the limits of its first request.
    fn admits(&self, limits: ExactAlgebraLimits) -> bool {
        *self.limits.get_or_init(|| limits) == limits
    }

    fn get<V>(
        &self,
        key: &[i64],
        insertion: bool,
        limits: ExactAlgebraLimits,
        map: impl Fn(&Shard) -> &HashMap<Box<[i64]>, std::sync::Arc<V>, EngineHash>,
    ) -> Option<std::sync::Arc<V>> {
        let stat = if insertion { 0 } else { 2 };
        if !self.admits(limits) {
            return None;
        }
        let at = self.shard_index(key);
        let shard = self.shards[at].read().unwrap_or_else(|e| e.into_inner());
        let found = map(&shard).get(key).cloned();
        self.stats[at].0[stat + usize::from(found.is_none())].fetch_add(1, Ordering::Relaxed);
        found
    }

    fn put<V>(
        &self,
        key: &[i64],
        limits: ExactAlgebraLimits,
        map: impl Fn(&mut Shard) -> &mut HashMap<Box<[i64]>, std::sync::Arc<V>, EngineHash>,
        value: &std::sync::Arc<V>,
        size: Size,
    ) {
        if !self.admits(limits) {
            return;
        }
        // walk1 (lever B): under a budget the shared memo keeps to the step
        // memos' share (`cache_budget::shared_memo_admits`): beyond it a step
        // computes directly, as with a full memo.
        if !super::cache_budget::shared_memo_admits() {
            return;
        }
        if self.entries.load(Ordering::Relaxed) >= memo_entries() as u64 {
            static REPORTED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !REPORTED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "rustred step memo: shared memo full at {} entries",
                    memo_entries()
                );
            }
            return;
        }
        let mut shard = self.shard(key).write().unwrap_or_else(|e| e.into_inner());
        if map(&mut shard)
            .insert(key.into(), std::sync::Arc::clone(value))
            .is_none()
        {
            self.entries.fetch_add(1, Ordering::Relaxed);
            self.charge(Size::vec::<i64>(key.len()) + size);
        }
    }

    /// walk1 (lever A, [`release_insertion_entries`]): drop every Insertion
    /// entry (their tables' buckets too); returns (entries, bytes
    /// discharged: the charges of their `put`).
    fn release_insertion(&self) -> (u64, u64) {
        let (mut entries, mut bytes) = (0u64, 0u64);
        for shard in self.shards.iter() {
            let mut shard = shard.write().unwrap_or_else(|e| e.into_inner());
            for (key, value) in std::mem::take(&mut shard.insertion) {
                entries += 1;
                bytes += (Size::vec::<i64>(key.len()) + insertion_size(&value)).charge();
            }
        }
        self.entries.fetch_sub(entries, Ordering::Relaxed);
        // One saturating update (batch-3 review I-N11): a charge between a
        // load and a subtraction cannot make the counter wrap.
        let held = self
            .bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
                Some(held.saturating_sub(bytes))
            })
            .unwrap_or_else(|held| held);
        let bytes = bytes.min(held);
        account(&SHARED_STEP_BYTES, -(bytes as i64));
        (entries, bytes)
    }

    /// The index of `coefficient` in the table; `None` when it is full.
    fn intern(&self, coefficient: &Coefficient) -> Option<u32> {
        use std::hash::BuildHasher;
        let shard = (FxLiteBuild.hash_one(coefficient) >> 32) as usize % SHARDS;
        let mut index = self.index[shard].lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&found) = index.get(coefficient) {
            return Some(found);
        }
        if self.next.load(Ordering::Relaxed) >= SHARED_COEFFICIENTS
            || !super::cache_budget::shared_memo_admits()
        {
            return None;
        }
        let next = self.next.fetch_add(1, Ordering::Relaxed);
        if next >= SHARED_COEFFICIENTS {
            return None;
        }
        let value = rehome(coefficient);
        let chunk = self.chunks[next / CHUNK].get_or_init(|| {
            self.charge(Size::vec::<OnceLock<Coefficient>>(CHUNK));
            (0..CHUNK).map(|_| OnceLock::new()).collect()
        });
        self.charge(coefficient_heap(&value) + coefficient_heap(&value));
        let _ = chunk[next % CHUNK].set(value.clone());
        index.insert(value, next as u32);
        Some(next as u32)
    }

    fn coefficient(&self, index: u32) -> &Coefficient {
        let index = index as usize;
        self.chunks[index / CHUNK]
            .get()
            .and_then(|chunk| chunk[index % CHUNK].get())
            .expect("an interned shared memo coefficient")
    }

    fn counters(&self) -> [u64; 7] {
        let (mut insertion, mut route) = (0u64, 0u64);
        for shard in self.shards.iter() {
            let shard = shard.read().unwrap_or_else(|e| e.into_inner());
            insertion += shard.insertion.len() as u64;
            route += shard.route.len() as u64;
        }
        let stat = |i: usize| -> u64 {
            self.stats
                .iter()
                .map(|s| s.0[i].load(Ordering::Relaxed))
                .sum()
        };
        let distinct = (self.next.load(Ordering::Relaxed) as u64).min(SHARED_COEFFICIENTS as u64);
        [
            stat(0),
            stat(1),
            insertion,
            stat(2),
            stat(3),
            route,
            distinct,
        ]
    }
}

/// A small fixed hasher for shard selection.
struct FxLite(u64);

impl std::hash::Hasher for FxLite {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    fn write_i64(&mut self, value: i64) {
        self.write_u64(value as u64);
    }
    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

/// The process-wide shared memo, its generation and its active requests.
static SHARED_MEMO: std::sync::Mutex<Option<std::sync::Arc<SharedMemo>>> =
    std::sync::Mutex::new(None);
static SHARED_GENERATION: AtomicU64 = AtomicU64::new(1);
static SHARED_ACTIVE: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// This thread's handle on the shared memo and its generation.
    static SHARED_LOCAL: RefCell<Option<(u64, std::sync::Arc<SharedMemo>)>> = const { RefCell::new(None) };
}

/// `f` on the current shared memo (created on first use).
fn with_shared<R>(f: impl FnOnce(&std::sync::Arc<SharedMemo>) -> R) -> R {
    let generation = SHARED_GENERATION.load(Ordering::Acquire);
    // The thread's handle, without touching the shared count of the memo on
    // every call (one refresh per generation).
    let fresh = SHARED_LOCAL.with(|local| {
        local
            .try_borrow()
            .is_ok_and(|local| matches!(&*local, Some((held, _)) if *held == generation))
    });
    if !fresh {
        let memo = std::sync::Arc::clone(
            SHARED_MEMO
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert_with(|| std::sync::Arc::new(SharedMemo::new())),
        );
        let installed = SHARED_LOCAL.with(|local| match local.try_borrow_mut() {
            Ok(mut local) => {
                *local = Some((generation, std::sync::Arc::clone(&memo)));
                true
            }
            Err(_) => false,
        });
        if !installed {
            // A nested call while the handle is borrowed: use this one.
            return f(&memo);
        }
    }
    SHARED_LOCAL.with(|local| {
        let local = local.borrow();
        f(&local.as_ref().expect("installed above").1)
    })
}

/// A request on `threads` threads starts using the memos: the shared memo
/// (when requested) serves requests on several threads and lives while any
/// of them runs. Returns whether this request counts as one ([`end`]).
pub(crate) fn begin(threads: usize) -> bool {
    SINGLE.with(|single| single.set(threads <= 1));
    let counted = shared_requested() && threads > 1;
    if counted {
        // Under the memo lock, like the drop in `end_shared`: a request never
        // starts between another request's last decrement and its drop of the
        // memo (since fwd-opt 93126217 light handles name shared memo
        // coefficients by index and resolve through the current memo, so a
        // memo replaced under a running request made them dangle: "an
        // interned shared memo coefficient" with concurrent requests;
        // Held::Shared values carry their own memo's Arc since faf03f5a).
        let _memo = SHARED_MEMO.lock().unwrap_or_else(|e| e.into_inner());
        SHARED_ACTIVE.fetch_add(1, Ordering::AcqRel);
    }
    counted
}

/// The request of [`begin`] ends: drop the calling thread's memo entries,
/// and the shared memo after the last request that used it.
pub(crate) fn end(counted: bool) {
    #[cfg(feature = "fwd-profile")]
    crate::prof::note_memo(counters());
    if counted {
        end_shared();
    }
    SINGLE.with(|single| single.set(false));
    clear();
}

/// memlow1: the counters of the shared memo released last at the end of a
/// forward pass ([`forward_finished`]), for the diagnostics written after
/// the request ([`report_counters`]).
static RELEASED_COUNTERS: std::sync::Mutex<Option<[u64; 7]>> = std::sync::Mutex::new(None);

/// memlow1: the forward pass of the request of [`begin`] is over and every
/// step task of it has joined (called from the p kernel's `forward_joined`:
/// the journaled pass only, or a one-thread request; never on the pipelined
/// or prefetched sources, whose workers keep their handles). A counted
/// request stops using the shared memo now instead of at its [`end`], so
/// that the memo is dropped before the replay when no other request uses it
/// (each worker drops its own handle with [`drop_shared_handle`]). Returns
/// whether the request still counts for [`end`]: always `false`.
pub(crate) fn forward_finished(counted: bool) -> bool {
    if counted {
        let counters = counters();
        *RELEASED_COUNTERS.lock().unwrap_or_else(|e| e.into_inner()) = Some(counters);
        end_shared();
    }
    false
}

/// memlow1: [`counters`], or (taken once) those of the shared memo that the
/// last [`forward_finished`] released.
pub(crate) fn report_counters() -> [u64; 7] {
    RELEASED_COUNTERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_else(counters)
}

/// memlow1: drop this thread's handle on the shared memo (a worker of a
/// request whose forward pass is over), so that the memo can be freed; a
/// later use takes a fresh handle.
pub(crate) fn drop_shared_handle() {
    SHARED_LOCAL.with(|local| {
        if let Ok(mut local) = local.try_borrow_mut() {
            *local = None;
        }
    });
}

fn end_shared() {
    // The decrement and the drop under one lock (see `begin`).
    let mut memo = SHARED_MEMO.lock().unwrap_or_else(|e| e.into_inner());
    let before = SHARED_ACTIVE
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            Some(n.saturating_sub(1))
        })
        .unwrap_or(0);
    if before <= 1 {
        SHARED_GENERATION.fetch_add(1, Ordering::AcqRel);
        *memo = None;
        SHARED_LOCAL.with(|local| *local.borrow_mut() = None);
    }
}

/// The error of a `check` step whose memo value differs from the direct one.
pub(crate) fn mismatch(what: &str) -> PError {
    PError::Contract(format!(
        "RUSTRED_P_STEP_MEMO=check: the memoised {what} differs from the direct computation"
    ))
}

#[cfg(test)]
mod tests {
    use std::hash::BuildHasher;

    use super::*;
    use crate::algebra::CoefficientContext;

    fn sample() -> (CoefficientContext, Coefficient) {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let limits = ExactAlgebraLimits::default();
        let d = context.parameter("d").unwrap();
        let numerator = context.try_sub(&d, &context.integer(4), limits).unwrap();
        let denominator = context.try_add(&d, &context.integer(3), limits).unwrap();
        let value = context.try_div(&numerator, &denominator, limits).unwrap();
        (context, value)
    }

    /// A rehomed coefficient is the same value on another polynomial context:
    /// equal, same hash, accepted by the context, and arithmetic with it
    /// gives the same results.
    #[test]
    fn a_rehomed_coefficient_is_the_same_value() {
        let (context, value) = sample();
        let moved = std::thread::spawn({
            let value = value.clone();
            move || rehome(&value)
        })
        .join()
        .unwrap();
        assert_eq!(moved, value);
        let hasher = std::collections::hash_map::RandomState::new();
        assert_eq!(hasher.hash_one(&moved), hasher.hash_one(&value));
        assert!(context.contains(&moved));
        let limits = ExactAlgebraLimits::default();
        assert_eq!(
            context.try_add(&moved, &value, limits).unwrap(),
            context.try_add(&value, &value, limits).unwrap()
        );
        assert_eq!(
            context.try_mul(&moved, &moved, limits).unwrap(),
            context.try_mul(&value, &value, limits).unwrap()
        );
    }

    /// The memo returns what `compute` gave for a key, computes once per key
    /// and limits, stores equal coefficients once, and forgets everything on
    /// `clear`.
    #[test]
    fn the_route_memo_computes_once_per_key() {
        // A one-thread request on this thread: the per-thread memo whatever
        // other tests run. Without it `shared_enabled()` follows the
        // process-wide count of multi-thread requests, which another test's
        // reduce can change between `route` and `coefficients` (value put in
        // the shared memo, read from the empty per-thread one: the index out
        // of bounds seen only in parallel runs).
        let counted = begin(1);
        let (_, value) = sample();
        let limits = ExactAlgebraLimits::default();
        let key = [next_uid() as i64, 1, -2];
        let mut calls = 0;
        for _ in 0..3 {
            let got = route(&key, limits, || {
                calls += 1;
                Ok((2, vec![0, -1, 1, 0], vec![value.clone(), value.clone()]))
            })
            .unwrap()
            .unwrap();
            assert_eq!(got.offsets, [0, -1, 1, 0]);
            assert_eq!(got.coefficients[0], got.coefficients[1]);
            coefficients(|values| assert_eq!(values(got.coefficients[0]), value));
        }
        assert_eq!(calls, 1);
        // An offset outside i8 is not memoised.
        let wide = [next_uid() as i64];
        assert!(
            route(&wide, limits, || Ok((1, vec![300], vec![value.clone()])))
                .unwrap()
                .is_none()
        );
        clear();
        route(&key, limits, || {
            calls += 1;
            Ok((0, vec![], vec![]))
        })
        .unwrap();
        assert_eq!(calls, 2);
        end(counted);
    }

    /// lane bytebound: every reset of the state under a budget (clear,
    /// release_thread_pools, a limits change in admit, the budget's own reset)
    /// starts a new generation: a value or a light handle of the earlier one is
    /// refused, never resolved through the new coefficient table. Without a
    /// budget the generation stays.
    #[test]
    fn a_reset_refuses_values_and_handles_of_the_earlier_generation() {
        std::thread::spawn(|| {
            use crate::propagator::cache_budget::TEST_ACTIVE;
            use crate::propagator::engine::light;
            let counted = begin(1);
            let context = CoefficientContext::try_new(["d"]).unwrap();
            let limits = ExactAlgebraLimits::default();
            let c = context.integer(7);
            let fresh = |limits: ExactAlgebraLimits| {
                let key = [next_uid() as i64, 1];
                route(&key, limits, || Ok((1, vec![0], vec![c.clone()])))
                    .unwrap()
                    .unwrap()
            };
            // No budget: a reset keeps the generation (today's handles).
            let before = generation();
            clear();
            release_thread_pools();
            assert_eq!(generation(), before);
            TEST_ACTIVE.with(|active| active.set(true));
            for reset in 0..4 {
                let held = fresh(limits);
                let index = held.coefficients[0];
                assert_eq!(coefficients_of(&held, |values| values(index)).unwrap(), c);
                let handle = light::handle(index, false, true);
                assert_eq!(light::generation(handle), generation());
                assert_eq!(light::split(handle), (index, false));
                match reset {
                    0 => clear(),
                    1 => release_thread_pools(),
                    2 => {
                        let other = ExactAlgebraLimits {
                            max_exponent: limits.max_exponent - 1,
                            ..limits
                        };
                        let _ = fresh(other);
                        // back to the request's limits (a second reset)
                        let _ = fresh(limits);
                    }
                    _ => reset_for_budget(),
                }
                assert!(
                    coefficients_of(&held, |values| values(index)).is_err(),
                    "reset {reset}: a stale value is refused"
                );
                assert_ne!(light::generation(handle), generation(), "reset {reset}");
            }
            TEST_ACTIVE.with(|active| active.set(false));
            end(counted);
        })
        .join()
        .unwrap();
    }

    /// lane bytebound: the charge of this thread's memo state equals what its
    /// entries and coefficients allocated (random Route and Insertion entries,
    /// repeated coefficients, table growth), and a reset frees all of it.
    #[test]
    fn step_memo_charges_match_the_allocator() {
        std::thread::spawn(|| {
            use crate::propagator::cache_budget::alloc_count::{charge, net};
            let counted = begin(1);
            assert!(!counted);
            let context = CoefficientContext::try_new(["d"]).unwrap();
            let limits = ExactAlgebraLimits::default();
            let d = context.parameter("d").unwrap();
            let values: Vec<Coefficient> = (0..40_i64)
                .map(|i| {
                    let mut c = context.integer(i + 2);
                    for _ in 0..i % 2 {
                        c = context
                            .try_mul(&c, &context.integer(i64::MAX - i), limits)
                            .unwrap();
                    }
                    let n = context.try_add(&d, &c, limits).unwrap();
                    context
                        .try_div(
                            &n,
                            &context
                                .try_add(&d, &context.integer(i % 5 + 1), limits)
                                .unwrap(),
                            limits,
                        )
                        .unwrap()
                })
                .collect();
            let tables: Vec<std::sync::Arc<super::super::kernel::NumeratorTable>> = (1..6_u32)
                .map(|rows| {
                    std::sync::Arc::new(super::super::kernel::NumeratorTable::for_test(
                        (0..rows)
                            .map(|r| {
                                (
                                    vec![r; 3],
                                    vec![(0, symbolica::prelude::Rational::from(i64::from(r) + 1))],
                                )
                            })
                            .collect(),
                    ))
                })
                .collect();
            let _ = rehome(&values[0]);
            let owner = next_uid() as i64;
            let mut seed = 0x2545_f491_4f6c_dd1d_u64;
            let mut next = move || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed
            };
            let start = net();
            for i in 0..600_i64 {
                let n = (next() % 6) as usize;
                let picked: Vec<usize> = (0..n).map(|_| (next() % 40) as usize).collect();
                let key = [owner, 1, i % 211, (i % 7) - 3];
                let held = route(&key, limits, || {
                    Ok((
                        2,
                        vec![1; 2 * n],
                        picked.iter().map(|&j| values[j].clone()).collect(),
                    ))
                })
                .unwrap();
                drop(held);
                drop(picked);
                assert_eq!(
                    charge(start, net()),
                    local_bytes() as i64,
                    "after route {i} (n {n})"
                );
                let table = std::sync::Arc::clone(&tables[(next() % 5) as usize]);
                let rows = table.len();
                let weights: Vec<Option<usize>> = (0..rows)
                    .map(|r| (next() % 3 != 0).then_some((r * 7 + i as usize) % 40))
                    .collect();
                let key = [owner, 2, i % 173];
                let held = insertion(&key, limits, || {
                    Ok((
                        table,
                        weights
                            .iter()
                            .map(|w| w.map(|j| values[j].clone()))
                            .collect(),
                    ))
                })
                .unwrap();
                drop(held);
                drop(weights);
                assert_eq!(charge(start, net()), local_bytes() as i64, "after step {i}");
            }
            assert!(local_bytes() > 0);
            clear();
            assert_eq!(local_bytes(), 0);
            assert_eq!(charge(start, net()), 0, "a reset frees what was charged");
            end(counted);
        })
        .join()
        .unwrap();
    }

    /// Route entries of `n` coefficients each under `limits` (a fresh owner).
    fn fill(context: &CoefficientContext, limits: ExactAlgebraLimits, entries: i64) {
        let owner = next_uid() as i64;
        let d = context.parameter("d").unwrap();
        for i in 0..entries {
            let c = context
                .try_add(&d, &context.integer(i + 2), limits)
                .unwrap();
            drop(route(&[owner, i], limits, || Ok((2, vec![1, 0], vec![c.clone()]))).unwrap());
        }
    }

    /// lane bytebound (rv1 L1): the two resets the accounting test does not
    /// reach discharge what they free: a limits change in `admit` (the old
    /// entries go, the new entry stays charged) and `release_thread_pools`.
    #[test]
    fn a_limits_change_and_released_pools_discharge() {
        std::thread::spawn(|| {
            use crate::propagator::cache_budget::alloc_count::{charge, net};
            let counted = begin(1);
            let context = CoefficientContext::try_new(["d"]).unwrap();
            let limits = ExactAlgebraLimits::default();
            let other = ExactAlgebraLimits {
                max_exponent: limits.max_exponent - 1,
                ..limits
            };
            let _ = rehome(&context.integer(1));
            fill(&context, limits, 1);
            clear();
            let start = net();
            fill(&context, limits, 300);
            let held = local_bytes();
            assert!(held > 0);
            assert_eq!(charge(start, net()), held as i64);
            // A limits change: the 300 entries go, one entry of the new
            // limits is charged; the allocator agrees.
            fill(&context, other, 1);
            assert!(local_bytes() < held / 100, "{} of {held}", local_bytes());
            assert_eq!(charge(start, net()), local_bytes() as i64);
            fill(&context, other, 200);
            assert!(local_bytes() > 0);
            let before = net();
            let bytes = local_bytes() as i64;
            release_thread_pools();
            assert_eq!(local_bytes(), 0);
            // The pools go too: at least the memo's bytes are freed.
            assert!(
                charge(before, net()) <= -bytes,
                "{} vs {bytes}",
                charge(before, net())
            );
            end(counted);
        })
        .join()
        .unwrap();
    }

    /// lane bytebound (rv1 L2): a thread that exits holding memo entries
    /// discharges them (the drop of its state), so `STEP_BYTES` counts live
    /// states only.
    #[test]
    fn an_exiting_thread_discharges_its_step_memo() {
        let dropped = std::sync::Arc::new(AtomicU64::new(u64::MAX));
        let seen = std::sync::Arc::clone(&dropped);
        let held = std::thread::spawn(move || {
            let _counted = begin(1);
            let context = CoefficientContext::try_new(["d"]).unwrap();
            fill(&context, ExactAlgebraLimits::default(), 50);
            STATE.with(|state| state.borrow_mut().dropped = Some(seen));
            // No `end`: the thread exits with its entries.
            local_bytes()
        })
        .join()
        .unwrap();
        assert!(held > 0);
        assert_eq!(
            dropped.load(Ordering::Relaxed),
            held,
            "the drop gave back what the state held"
        );
    }

    #[test]
    fn spent_powers_are_reused() {
        let mut powers = take_powers();
        powers.extend([1, 2, 3]);
        let address = powers.as_ptr();
        put_powers(powers);
        let again = take_powers();
        assert!(again.is_empty());
        assert_eq!(again.as_ptr(), address);
    }

    // memo-audit (2026-11-14): the shared memo seen from a thread OUTSIDE a
    // counted request (class A of notes/memo-audit.md). These tests touch the
    // process-wide memo statics: run them alone, one test thread:
    //   cargo test -p rustred --lib propagator::step_memo::tests::memo_audit -- --test-threads 1
    // (add --include-ignored for the slow class-H demonstration).

    /// A counted request on another thread that stays open until told to end.
    /// `others`: coefficients it interns first (into whatever memo is current).
    /// The memo-audit tests start counted multi-thread requests and assume
    /// none of another test runs at the same time (the shared memo is
    /// dropped after the LAST active request): run them one at a time.
    fn memo_audit_serial() -> std::sync::MutexGuard<'static, ()> {
        static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn memo_audit_request(
        others: Vec<Coefficient>,
    ) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (end_tx, end_rx) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let counted = begin(2);
            assert!(
                counted,
                "the memo-audit tests need the shared memo (default on)"
            );
            if !others.is_empty() {
                let key = [next_uid() as i64, 8];
                let n = others.len();
                let held = route(&key, ExactAlgebraLimits::default(), || {
                    Ok((1, vec![0; n], others))
                })
                .unwrap()
                .unwrap();
                assert!(matches!(held, Held::Shared(..)));
            }
            started_tx.send(()).unwrap();
            end_rx.recv().unwrap();
            end(counted);
        });
        started_rx.recv().unwrap();
        (end_tx, thread)
    }

    /// This (test) thread is in no request: SINGLE is false, so while another
    /// request runs it takes values of the shared memo.
    fn memo_audit_uncounted_value(c1: &Coefficient) -> (Held<RouteExpansion>, u32) {
        SINGLE.with(|single| single.set(false));
        assert!(shared_enabled(), "SHARED_ACTIVE > 0 from the open request");
        let key = [next_uid() as i64, 7];
        let held = route(&key, ExactAlgebraLimits::default(), || {
            Ok((1, vec![0], vec![c1.clone()]))
        })
        .unwrap()
        .unwrap();
        assert!(matches!(held, Held::Shared(..)));
        let index = held.coefficients[0];
        (held, index)
    }

    /// Class A, silent case: the value is resolved after its request ended
    /// and a NEW memo was filled by a second request. 93126217..eb038781
    /// resolve the index through the new memo: another coefficient, no
    /// panic (this assertion fails). faf03f5a: through the value's own memo.
    #[test]
    fn memo_audit_held_shared_survives_a_memo_replacement_silent() {
        let _serial = memo_audit_serial();
        if !shared_requested() {
            return;
        }
        let (context, c1) = sample();
        let (end1, r1) = memo_audit_request(Vec::new());
        let (held, index) = memo_audit_uncounted_value(&c1);
        end1.send(()).unwrap();
        r1.join().unwrap();
        // A second request interns index + 1 other coefficients first: in
        // the new memo, `index` names one of them.
        let others: Vec<Coefficient> = (0..=index)
            .map(|k| context.integer(1000 + i64::from(k)))
            .collect();
        let (end2, r2) = memo_audit_request(others);
        let got = coefficients_of(&held, |values| values(index)).unwrap();
        end2.send(()).unwrap();
        r2.join().unwrap();
        assert_eq!(got, c1, "a shared memo value resolved through another memo");
    }

    /// memlow1 review: a request that stops using the shared memo at its
    /// forward end (`forward_finished`) while another counted request begins
    /// leaves the memo to that request, which keeps it until its own end;
    /// the early request's `end` decrements nothing more, and the memo goes
    /// with the last request.
    #[test]
    fn memo_audit_an_early_release_leaves_the_memo_to_another_request() {
        let _serial = memo_audit_serial();
        if !shared_requested() {
            return;
        }
        let active = || SHARED_ACTIVE.load(Ordering::Acquire);
        let alive = || {
            SHARED_MEMO
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
        };
        let base = active();
        let a = begin(2);
        assert!(a);
        let (_, c1) = sample();
        let _ = with_shared(|memo| memo.counters());
        assert!(alive());
        let (end_b, b) = memo_audit_request(vec![c1]);
        let a = forward_finished(a);
        assert!(!a);
        assert_eq!(active(), base + 1, "the other request still counts");
        assert!(alive(), "the memo stays for the other request");
        end(a);
        assert_eq!(active(), base + 1, "an early release is not counted twice");
        end_b.send(()).unwrap();
        b.join().unwrap();
        assert_eq!(active(), base);
        if base == 0 {
            assert!(!alive(), "the last request drops the memo");
        }
    }

    /// Class A, panic case: resolved after its request ended, no other
    /// request: 93126217..eb038781 create an empty memo and panic with "an
    /// interned shared memo coefficient"; faf03f5a returns the value.
    #[test]
    fn memo_audit_held_shared_survives_a_memo_replacement_panic() {
        let _serial = memo_audit_serial();
        if !shared_requested() {
            return;
        }
        let (_, c1) = sample();
        let (end1, r1) = memo_audit_request(Vec::new());
        let (held, index) = memo_audit_uncounted_value(&c1);
        end1.send(()).unwrap();
        r1.join().unwrap();
        let got = coefficients_of(&held, |values| values(index)).unwrap();
        assert_eq!(got, c1);
    }

    /// Documents what faf03f5a does NOT change: light handles carry a bare
    /// index and `shared_value` resolves it through the CURRENT memo, so a
    /// handle taken in the situation above names another coefficient. Passes
    /// on every version; it holds only while producer and resolver are
    /// threads of ONE counted request (layered mode at one thread and the
    /// cfg(test) thread override break that).
    #[test]
    fn memo_audit_light_handles_follow_the_current_memo() {
        let _serial = memo_audit_serial();
        if !shared_requested() {
            return;
        }
        let (context, c1) = sample();
        let (end1, r1) = memo_audit_request(Vec::new());
        let (held, index) = memo_audit_uncounted_value(&c1);
        drop(held); // a light step keeps only the handle
        end1.send(()).unwrap();
        r1.join().unwrap();
        let others: Vec<Coefficient> = (0..=index)
            .map(|k| context.integer(1000 + i64::from(k)))
            .collect();
        let (end2, r2) = memo_audit_request(others);
        let got = shared_value(index);
        end2.send(()).unwrap();
        r2.join().unwrap();
        assert_eq!(got, Some(context.integer(1000 + i64::from(index))));
        assert_ne!(got, Some(c1));
    }

    /// Class H (memo-audit), fixed: within ONE one-thread request a full
    /// per-thread memo keeps its entries and stops memoising instead of
    /// resetting itself, so a local index keeps naming the same coefficient
    /// for the whole request (per-request handle caches rely on it), and new
    /// keys are computed directly (`None`). Slow: fills the whole memo (run it
    /// with `RUSTRED_P_STEP_MEMO_ENTRIES=1048576`).
    #[test]
    #[ignore]
    fn memo_audit_a_full_local_memo_keeps_its_indices_within_a_request() {
        let (context, c1) = sample();
        let limits = ExactAlgebraLimits::default();
        clear();
        let counted = begin(1);
        let owner = next_uid() as i64;
        let first = route(&[owner, -1], limits, || Ok((1, vec![0], vec![c1.clone()])))
            .unwrap()
            .unwrap();
        assert!(matches!(first, Held::Local(..)));
        let index = first.coefficients[0];
        assert_eq!(local_value(index), Some(c1.clone()));
        drop(first);
        for k in 0..memo_entries() as i64 {
            route(&[owner, k], limits, || Ok((0, vec![], vec![]))).unwrap();
        }
        let c2 = context.integer(77);
        let after = route(&[owner, -2], limits, || Ok((1, vec![0], vec![c2.clone()]))).unwrap();
        // Full: no new entry, the caller computes directly.
        assert!(after.is_none());
        // The old index still names its coefficient, and old entries still hit.
        assert_eq!(local_value(index), Some(c1.clone()));
        let again = route(&[owner, -1], limits, || panic!("a hit, not a computation"))
            .unwrap()
            .unwrap();
        assert_eq!(again.coefficients[0], index);
        end(counted);
    }

    /// walk1 (lever A): the Insertion entries of this thread's memo go at a
    /// phase end with exactly what they charged; their numerator tables are
    /// then held by nothing else; a later step of the same key computes again.
    #[test]
    fn released_insertion_entries_give_their_tables_back() {
        std::thread::spawn(|| {
            use crate::propagator::cache_budget::alloc_count::{charge, net};
            let counted = begin(1);
            assert!(!counted);
            let context = CoefficientContext::try_new(["d"]).unwrap();
            let limits = ExactAlgebraLimits::default();
            let d = context.parameter("d").unwrap();
            let weight = context.try_add(&d, &context.integer(3), limits).unwrap();
            let table = std::sync::Arc::new(super::super::kernel::NumeratorTable::for_test(vec![
                (
                    vec![1, 0, 0],
                    vec![(0, symbolica::prelude::Rational::from(2))],
                ),
                (
                    vec![0, 1, 0],
                    vec![(0, symbolica::prelude::Rational::from(3))],
                ),
            ]));
            let _ = rehome(&weight);
            let owner = next_uid() as i64;
            let start = net();
            for i in 0..5_i64 {
                drop(
                    insertion(&[owner, 3, i], limits, || {
                        Ok((
                            std::sync::Arc::clone(&table),
                            vec![Some(weight.clone()), None],
                        ))
                    })
                    .unwrap(),
                );
            }
            assert_eq!(std::sync::Arc::strong_count(&table), 6);
            assert_eq!(
                STATE.with(|state| state.borrow().insertion.entries.len()),
                5
            );
            let filled = local_bytes();
            assert_eq!(charge(start, net()), filled as i64);
            let (entries, bytes) = release_insertion_entries();
            assert_eq!(entries, 5);
            assert!(bytes > 0);
            assert_eq!(local_bytes(), filled - bytes);
            assert_eq!(std::sync::Arc::strong_count(&table), 1);
            assert_eq!(
                STATE.with(|state| state.borrow().insertion.entries.len()),
                0
            );
            assert_eq!(
                charge(start, net()),
                local_bytes() as i64,
                "the release frees what it discharged"
            );
            let mut computed = false;
            drop(
                insertion(&[owner, 3, 0], limits, || {
                    computed = true;
                    Ok((
                        std::sync::Arc::clone(&table),
                        vec![Some(weight.clone()), None],
                    ))
                })
                .unwrap(),
            );
            assert!(computed, "a released key is computed again");
            assert_eq!(
                STATE.with(|state| state.borrow().insertion.entries.len()),
                1
            );
            assert_eq!(release_insertion_entries().0, 1);
            clear();
            end(counted);
        })
        .join()
        .unwrap();
    }

    /// walk1 (lever A): a shared memo drops its Insertion entries (with their
    /// charge and their entry count) and keeps its Route entries.
    #[test]
    fn a_shared_memo_releases_its_insertion_entries_only() {
        let memo = SharedMemo::new();
        let limits = ExactAlgebraLimits::default();
        let table = std::sync::Arc::new(super::super::kernel::NumeratorTable::for_test(vec![(
            vec![2, 0, 1],
            vec![(1, symbolica::prelude::Rational::from(5))],
        )]));
        for i in 0..4_i64 {
            let value = std::sync::Arc::new(InsertionWeights {
                table: std::sync::Arc::clone(&table),
                weights: vec![Some(0), None],
            });
            memo.put(
                &[7, i],
                limits,
                |shard| &mut shard.insertion,
                &value,
                insertion_size(&value),
            );
        }
        let route = std::sync::Arc::new(RouteExpansion {
            arity: 2,
            offsets: vec![1, 0],
            coefficients: vec![0],
        });
        memo.put(
            &[8],
            limits,
            |shard| &mut shard.route,
            &route,
            route_size(&route),
        );
        assert_eq!(std::sync::Arc::strong_count(&table), 5);
        let charged = memo.bytes.load(Ordering::Relaxed);
        let (entries, bytes) = memo.release_insertion();
        assert_eq!(entries, 4);
        assert!(bytes > 0);
        assert_eq!(std::sync::Arc::strong_count(&table), 1);
        assert_eq!(memo.entries.load(Ordering::Relaxed), 1);
        assert_eq!(memo.bytes.load(Ordering::Relaxed), charged - bytes);
        assert!(
            memo.get(&[7, 0], true, limits, |shard| &shard.insertion)
                .is_none()
        );
        assert!(
            memo.get(&[8], false, limits, |shard| &shard.route)
                .is_some()
        );
    }
}
