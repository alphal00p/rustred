//! The pending frontier of the Ordered scheduler.
//!
//! `Classic` (default) is the historical layout: a hash map from key to
//! pending weight plus an ordered set of `(phase, priority, key)` clones.
//!
//! `phased` is the default of p requests (`OrderedProfile::P`, M5 batch 2);
//! `RUSTRED_ORDERED_FRONTIER=classic|compact|phased` (rr-frontier) overrides
//! the profile. `compact` or `phased` selects
//! `Packed`: every pending key is stored ONCE, packed (`FrontierKey`: small
//! integer powers inline, no heap allocation in the common case), in a slot
//! of a slab together with its certified position and weight. A hash table
//! of slot ids indexes the keys (one table for all phases, so a contribution
//! to a key of any phase merges, and cancels, on insert exactly as in
//! `Classic`), and every phase has its own bucket of slot ids ordered by
//! `(priority, key)`:
//!
//! - `compact`: every bucket is a binary heap at all times;
//! - `phased` (the analogue of FORM's spectators): a bucket of a later phase
//!   is an append-only list of ids, heapified once when its phase starts, so
//!   keys that the current phase cannot touch are neither sorted nor moved.
//!
//! Both pop exactly the keys `Classic` pops, in the same order: within a
//! phase the greatest `(priority, key)` first (the packed comparison is the
//! key type's own `Ord`), cancelled keys stay behind as tombstones that are
//! discarded when reached and revived if the key returns first, as the
//! classic order entries are. Values, guards and counters are unchanged.

use std::borrow::Cow;
use std::cmp::{Ordering, Reverse};
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::hash::{BuildHasher, Hash};

use hashbrown::HashTable;

use super::{FrontierHash, OrderedPosition, Pending, Scheduled};
use crate::family::IntegralKey;
use crate::reduction::ReductionError;

/// A scheduled key type and its packed form inside a `Packed` frontier.
/// `pack` must be injective (equal packed forms exactly for equal keys) and
/// `cmp_packed` must order packed forms as `Ord` orders the keys.
pub(crate) trait FrontierKey: Clone + Ord + Hash + 'static {
    type Packed: Clone + Eq + Hash + Send + Sync;
    fn pack(&self) -> Self::Packed;
    fn unpack(packed: &Self::Packed) -> Self;
    fn cmp_packed(a: &Self::Packed, b: &Self::Packed) -> Ordering;
    /// rr-frontier diagnostics: allocator bytes a packed key owns.
    fn packed_heap_bytes(_packed: &Self::Packed) -> usize {
        0
    }
}

/// Keys stored as they are.
macro_rules! identity_frontier_key {
    ($($t:ty),*) => {$(
        impl FrontierKey for $t {
            type Packed = $t;
            fn pack(&self) -> $t {
                self.clone()
            }
            fn unpack(packed: &$t) -> $t {
                packed.clone()
            }
            fn cmp_packed(a: &$t, b: &$t) -> Ordering {
                a.cmp(b)
            }
        }
    )*};
}
identity_frontier_key!(usize, i64, u64);

/// Inline capacity of [`CompactPowers`]: covers the 5-loop families, also
/// as p-library views (20 powers + the 16 dense Gamma-tag slots = 36; the
/// 4-loop views have 14 + 16 = 30).
pub(crate) const INLINE_POWERS: usize = 38;
const TAG_BIT: u8 = 0x80;

/// Integer powers packed in 40 bytes: up to [`INLINE_POWERS`] powers in
/// `i8` inline, otherwise (a longer key or a power outside `i8`) the wide
/// form on the heap. The form is canonical (inline whenever it fits), so the
/// derived equality and hash are those of the power sequence and the tag.
/// One caller bit (`tag`) rides along in the metadata byte.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CompactPowers {
    Inline {
        /// Bit 7: tag; bits 0-6: number of powers.
        meta: u8,
        powers: [i8; INLINE_POWERS],
    },
    Wide {
        /// Bit 7: tag.
        meta: u8,
        powers: Box<[i64]>,
    },
}

impl CompactPowers {
    pub(crate) fn new(powers: &[i64], tag: bool) -> Self {
        let tag = if tag { TAG_BIT } else { 0 };
        if powers.len() <= INLINE_POWERS && powers.iter().all(|&p| i8::try_from(p).is_ok()) {
            let mut inline = [0_i8; INLINE_POWERS];
            for (slot, &power) in inline.iter_mut().zip(powers) {
                *slot = power as i8;
            }
            Self::Inline {
                meta: powers.len() as u8 | tag,
                powers: inline,
            }
        } else {
            Self::Wide {
                meta: tag,
                powers: powers.into(),
            }
        }
    }

    pub(crate) fn tag(&self) -> bool {
        match self {
            Self::Inline { meta, .. } | Self::Wide { meta, .. } => meta & TAG_BIT != 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Inline { meta, .. } => usize::from(meta & !TAG_BIT),
            Self::Wide { powers, .. } => powers.len(),
        }
    }

    fn get(&self, index: usize) -> i64 {
        match self {
            Self::Inline { powers, .. } => i64::from(powers[index]),
            Self::Wide { powers, .. } => powers[index],
        }
    }

    pub(crate) fn to_vec(&self) -> Vec<i64> {
        match self {
            Self::Inline { powers, .. } => {
                powers[..self.len()].iter().map(|&p| i64::from(p)).collect()
            }
            Self::Wide { powers, .. } => powers.to_vec(),
        }
    }

    /// The order of `Vec<i64>` (lexicographic, then length); tags ignored.
    pub(crate) fn cmp_powers(&self, other: &Self) -> Ordering {
        if let (Self::Inline { powers: a, .. }, Self::Inline { powers: b, .. }) = (self, other) {
            let (la, lb) = (self.len(), other.len());
            let n = la.min(lb);
            return a[..n].cmp(&b[..n]).then(la.cmp(&lb));
        }
        let (la, lb) = (self.len(), other.len());
        for i in 0..la.min(lb) {
            match self.get(i).cmp(&other.get(i)) {
                Ordering::Equal => {}
                unequal => return unequal,
            }
        }
        la.cmp(&lb)
    }

    /// rr-alloc: the same powers with the caller bit set to `tag`.
    pub(crate) fn with_tag(&self, tag: bool) -> Self {
        let mut packed = self.clone();
        let meta = match &mut packed {
            Self::Inline { meta, .. } | Self::Wide { meta, .. } => meta,
        };
        *meta = if tag {
            *meta | TAG_BIT
        } else {
            *meta & !TAG_BIT
        };
        packed
    }

    /// rr-alloc: the powers appended to `out` (cleared first).
    pub(crate) fn decode_into<A: smallvec::Array<Item = i64>>(
        &self,
        out: &mut smallvec::SmallVec<A>,
    ) {
        out.clear();
        match self {
            Self::Inline { powers, .. } => {
                // fwd-opt: one resize and a plain widening loop (was a
                // per-element `extend`, 2.5 % of the 16-thread worker time).
                let n = self.len();
                out.resize(n, 0);
                for (slot, &power) in out.iter_mut().zip(&powers[..n]) {
                    *slot = i64::from(power);
                }
            }
            Self::Wide { powers, .. } => out.extend(powers.iter().copied()),
        }
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            Self::Inline { .. } => 0,
            Self::Wide { powers, .. } => super::memstats::block(powers.as_ptr(), powers.len()),
        }
    }

    /// eng-mem: the powers appended to `out` as one signed byte each (the
    /// step-cache identity form); `false` and `out` unchanged when a power
    /// is outside `i8`.
    pub(crate) fn encode_i8_into(&self, out: &mut Vec<u8>) -> bool {
        match self {
            Self::Inline { powers, .. } => {
                out.extend(powers[..self.len()].iter().map(|&p| p as u8));
                true
            }
            Self::Wide { powers, .. } => {
                let start = out.len();
                for &power in powers.iter() {
                    let Ok(power) = i8::try_from(power) else {
                        out.truncate(start);
                        return false;
                    };
                    out.push(power as u8);
                }
                true
            }
        }
    }
}

impl FrontierKey for IntegralKey {
    type Packed = CompactPowers;
    fn pack(&self) -> CompactPowers {
        CompactPowers::new(self.powers(), false)
    }
    fn unpack(packed: &CompactPowers) -> IntegralKey {
        IntegralKey::try_from_preallocated(packed.to_vec()).expect("a packed key is nonempty")
    }
    fn cmp_packed(a: &CompactPowers, b: &CompactPowers) -> Ordering {
        a.cmp_powers(b)
    }
    fn packed_heap_bytes(packed: &CompactPowers) -> usize {
        packed.heap_bytes()
    }
}

/// Which frontier layout a sequential run uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrontierMode {
    Classic,
    Compact,
    Phased,
}

impl FrontierMode {
    /// `RUSTRED_ORDERED_FRONTIER=classic|compact|phased` overrides the
    /// request's profile (`OrderedProfile`); unset or another value: `None`.
    pub(crate) fn environment() -> Option<Self> {
        static MODE: std::sync::OnceLock<Option<FrontierMode>> = std::sync::OnceLock::new();
        *MODE.get_or_init(
            || match std::env::var("RUSTRED_ORDERED_FRONTIER").as_deref() {
                Ok("classic") => Some(Self::Classic),
                Ok("compact") => Some(Self::Compact),
                Ok("phased") => Some(Self::Phased),
                _ => None,
            },
        )
    }
}

/// The layout and hash of one request's frontier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrontierLayout {
    pub mode: FrontierMode,
    pub fx_hash: bool,
}

impl From<FrontierMode> for FrontierLayout {
    fn from(mode: FrontierMode) -> Self {
        Self {
            mode,
            fx_hash: false,
        }
    }
}

/// The historical layout (see the module docs).
pub(crate) struct Classic<K, P, W> {
    pub pending: HashMap<K, Pending<P, W>, FrontierHash>,
    pub order: BTreeSet<Scheduled<K, P>>,
}

#[derive(Clone)]
struct Slot<C, W> {
    key: C,
    /// Interned priority (see `Priorities`).
    priority: u32,
    /// walk1 W1 (c): two bytes (with the packed key of 48 bytes and a
    /// weight of 24 the slot is 80 bytes instead of 88); a walk of more than
    /// [`PACKED_PHASE_LIMIT`] phases is refused before it starts.
    phase: u16,
    /// `None`: a tombstone (cancelled or removed, its bucket entry pending).
    weight: Option<W>,
}

/// walk1 W1 (c): the number of phases a packed frontier can hold.
pub(crate) const PACKED_PHASE_LIMIT: usize = u16::MAX as usize + 1;

/// memint1 (batch 3 review B1): the largest number of slab entries of a
/// `Packed` frontier (live keys AND tombstones: a cancelled or removed key
/// keeps its entry until its bucket entry is popped) and of its interned
/// priorities. Their ids are `u32` and `u32::MAX` stays unused, so the next
/// entry beyond the limit stops the walk with a message naming it instead of
/// wrapping onto id 0. Below 2^32 entries nothing changes (ids, order, trace).
/// The recorder's own limit (2^32-1 live slots, typed error) does not bound
/// the tombstones, so on the one-frontier schedulers (sequential, pipelined)
/// this is the bound that applies first; the journaled pass splits its
/// frontier into shards.
fn packed_entry_limit() -> usize {
    #[cfg(test)]
    if let Some(limit) = TEST_ENTRY_LIMIT.with(std::cell::Cell::get) {
        return limit;
    }
    u32::MAX as usize
}

#[cfg(test)]
thread_local! {
    /// Tests: a small [`packed_entry_limit`] for the frontiers of this thread.
    static TEST_ENTRY_LIMIT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// The id of a new entry appended to a store of `len` entries (`what` names
/// the store in the message), checked against [`packed_entry_limit`].
fn next_packed_id(len: usize, what: &str) -> u32 {
    let limit = packed_entry_limit();
    assert!(
        len < limit,
        "packed frontier: more than {limit} {what} (ids are u32; a frontier entry is a live key or a tombstone)"
    );
    u32::try_from(len).expect("below packed_entry_limit")
}

#[derive(Clone, Default)]
struct Bucket {
    ids: Vec<u32>,
    /// `ids` is a max-heap by `(priority, key)`.
    heap: bool,
}

/// eng-mem: the slot store of a packed frontier in chunks of
/// [`SLAB_CHUNK`] elements (the first chunk grows by doubling up to that
/// size, every later one is allocated whole): growth adds a chunk and never
/// moves or copies the store, and leaves no doubled capacity behind. Ids are
/// positions, as in the `Vec` it replaces (same push order, same ids).
#[derive(Clone)]
struct Slab<T> {
    chunks: Vec<Vec<T>>,
    len: usize,
}

const SLAB_SHIFT: u32 = 16;
const SLAB_CHUNK: usize = 1 << SLAB_SHIFT;

impl<T> Slab<T> {
    const fn new() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    fn push(&mut self, value: T) {
        match self.chunks.last_mut() {
            Some(chunk) if chunk.len() < SLAB_CHUNK => {
                if chunk.len() == chunk.capacity() {
                    let target = (2 * chunk.capacity()).clamp(4, SLAB_CHUNK);
                    chunk.reserve_exact(target - chunk.len());
                }
                chunk.push(value);
            }
            _ => {
                let mut chunk =
                    Vec::with_capacity(if self.chunks.is_empty() { 4 } else { SLAB_CHUNK });
                chunk.push(value);
                self.chunks.push(chunk);
            }
        }
        self.len += 1;
    }

    /// Grow to `len` elements, the new ones `value`.
    fn resize(&mut self, len: usize, value: T)
    where
        T: Clone,
    {
        while self.len < len {
            self.push(value.clone());
        }
    }

    fn iter(&self) -> impl Iterator<Item = &T> + '_ {
        self.chunks.iter().flatten()
    }

    /// Elements the chunks have room for.
    fn capacity(&self) -> usize {
        self.chunks.iter().map(Vec::capacity).sum()
    }

    /// Allocator bytes of the chunks and of the chunk list (diagnostics).
    fn heap_bytes(&self) -> usize {
        use super::memstats::block;
        (self.chunks.iter())
            .map(|chunk| block(chunk.as_ptr(), chunk.capacity()))
            .sum::<usize>()
            + block(self.chunks.as_ptr(), self.chunks.capacity())
    }
}

impl<T> std::ops::Index<usize> for Slab<T> {
    type Output = T;
    #[inline]
    fn index(&self, at: usize) -> &T {
        &self.chunks[at >> SLAB_SHIFT][at & (SLAB_CHUNK - 1)]
    }
}

impl<T> std::ops::IndexMut<usize> for Slab<T> {
    #[inline]
    fn index_mut(&mut self, at: usize) -> &mut T {
        &mut self.chunks[at >> SLAB_SHIFT][at & (SLAB_CHUNK - 1)]
    }
}

/// Interned priorities of a `Packed` frontier, reference counted by slots:
/// many pending keys share one priority (owner rank and order key), and a
/// slot then holds 4 bytes instead of the value. Interning is by `Eq` (and
/// `Hash`); comparisons stay `Ord` on the values, so nothing is reordered.
#[derive(Clone)]
struct Priorities<P> {
    /// walk1 (W1 b): each live value with its reference count behind a box,
    /// so that a dead entry (kept for reuse by `free`) holds 8 bytes, not a
    /// whole priority: the vector keeps the length of the largest number of
    /// priorities ever live at once (15.4 M at the end of Route 10 on the
    /// T266 two-dot, against 2 M live in Route 9).
    values: Vec<Option<Box<(P, u32)>>>,
    free: Vec<u32>,
    index: HashTable<u32>,
    /// fwd-opt: the priority id of every slot, by slot id (a dense copy of
    /// `Slot::priority`), so that a heap comparison reads two `u32`s instead
    /// of two slots; the slots are read only when the priorities tie.
    /// eng-mem: chunked like the slots.
    of: Slab<u32>,
}

impl<P: Clone + Ord + Hash> Priorities<P> {
    fn new() -> Self {
        Self {
            values: Vec::new(),
            free: Vec::new(),
            index: HashTable::new(),
            of: Slab::new(),
        }
    }

    #[inline]
    fn get(&self, id: u32) -> &P {
        &self.values[id as usize].as_ref().expect("live priority").0
    }

    #[inline]
    fn cmp(&self, a: u32, b: u32) -> Ordering {
        if a == b {
            Ordering::Equal
        } else {
            self.get(a).cmp(self.get(b))
        }
    }

    fn intern(&mut self, hasher: &FrontierHash, priority: P) -> u32 {
        let hash = hasher.hash_one(&priority);
        let values = &self.values;
        if let Some(&id) = self.index.find(hash, |&id| {
            values[id as usize]
                .as_ref()
                .is_some_and(|entry| entry.0 == priority)
        }) {
            let entry = self.values[id as usize].as_mut().expect("live priority");
            entry.1 = entry
                .1
                .checked_add(1)
                .expect("packed frontier: a priority shared by more than u32::MAX entries");
            return id;
        }
        let id = match self.free.pop() {
            Some(id) => {
                self.values[id as usize] = Some(Box::new((priority, 1)));
                id
            }
            None => {
                let id = next_packed_id(self.values.len(), "interned priorities");
                self.values.push(Some(Box::new((priority, 1))));
                id
            }
        };
        let values = &self.values;
        self.index.insert_unique(hash, id, |&x| {
            hasher.hash_one(&values[x as usize].as_ref().expect("live priority").0)
        });
        id
    }

    fn release(&mut self, hasher: &FrontierHash, id: u32) {
        let entry = self.values[id as usize].as_mut().expect("live priority");
        entry.1 -= 1;
        if entry.1 == 0 {
            let hash = hasher.hash_one(&entry.0);
            if let Ok(found) = self.index.find_entry(hash, |&x| x == id) {
                found.remove();
            }
            self.values[id as usize] = None;
            self.free.push(id);
        }
    }

    /// fwd-opt: [`Self::release`] returning the value: moved out when this
    /// was its last reference, cloned otherwise (as `get(id).clone()` then
    /// `release(id)`).
    fn release_value(&mut self, hasher: &FrontierHash, id: u32) -> P {
        let entry = self.values[id as usize].as_mut().expect("live priority");
        if entry.1 > 1 {
            entry.1 -= 1;
            return entry.0.clone();
        }
        let hash = hasher.hash_one(&entry.0);
        if let Ok(found) = self.index.find_entry(hash, |&x| x == id) {
            found.remove();
        }
        let (value, _) = *self.values[id as usize].take().expect("live priority");
        self.free.push(id);
        value
    }

    fn live(&self) -> usize {
        self.values.len() - self.free.len()
    }

    /// Record that slot `slot` holds priority `id`.
    #[inline]
    fn set_of(&mut self, slot: u32, id: u32) {
        let at = slot as usize;
        if at >= self.of.len() {
            self.of.resize(at + 1, 0);
        }
        self.of[at] = id;
    }
}

/// The packed layout (see the module docs).
pub(crate) struct Packed<K: FrontierKey, P, W> {
    slots: Slab<Option<Slot<K::Packed, W>>>,
    priorities: Priorities<P>,
    free: Vec<u32>,
    index: HashTable<u32>,
    hasher: FrontierHash,
    live: usize,
    buckets: Vec<Bucket>,
    /// `phased`: buckets of later phases are appended to, not heaped.
    lazy: bool,
    /// Diagnostics: merges and cancellations into keys of a later phase
    /// than the popped key (what a frontier without a hash over later
    /// phases would defer to their phase start).
    pub later_merges: usize,
    pub later_cancels: usize,
    pub current: usize,
}

pub(crate) enum Frontier<K: FrontierKey, P, W> {
    Classic(Classic<K, P, W>),
    Packed(Packed<K, P, W>),
}

/// What a child contribution finds.
pub(crate) enum Child<'f, K, P, W> {
    Occupied {
        phase: usize,
        priority: &'f P,
        weight: &'f mut W,
    },
    Vacant(&'f K),
}

/// What the caller does with it.
pub(crate) enum ChildAction<P, W> {
    Keep,
    Remove,
    Insert(Pending<P, W>),
}

fn sift_up<T>(v: &mut [T], mut i: usize, cmp: &impl Fn(&T, &T) -> Ordering) {
    while i > 0 {
        let parent = (i - 1) / 2;
        if cmp(&v[i], &v[parent]) != Ordering::Greater {
            break;
        }
        v.swap(i, parent);
        i = parent;
    }
}

fn sift_down<T>(v: &mut [T], mut i: usize, cmp: &impl Fn(&T, &T) -> Ordering) {
    let n = v.len();
    loop {
        let (l, r) = (2 * i + 1, 2 * i + 2);
        let mut largest = i;
        if l < n && cmp(&v[l], &v[largest]) == Ordering::Greater {
            largest = l;
        }
        if r < n && cmp(&v[r], &v[largest]) == Ordering::Greater {
            largest = r;
        }
        if largest == i {
            return;
        }
        v.swap(i, largest);
        i = largest;
    }
}

impl<K: FrontierKey, P: Clone + Ord + Hash, W> Packed<K, P, W> {
    fn new(lazy: bool, hasher: FrontierHash) -> Self {
        Self {
            slots: Slab::new(),
            priorities: Priorities::new(),
            free: Vec::new(),
            index: HashTable::new(),
            hasher,
            live: 0,
            buckets: Vec::new(),
            lazy,
            later_merges: 0,
            later_cancels: 0,
            current: 0,
        }
    }

    fn slot(&self, id: u32) -> &Slot<K::Packed, W> {
        self.slots[id as usize]
            .as_ref()
            .expect("a bucket entry refers to a live slot")
    }

    #[inline]
    fn cmp_ids(
        slots: &Slab<Option<Slot<K::Packed, W>>>,
        priorities: &Priorities<P>,
        a: u32,
        b: u32,
    ) -> Ordering {
        // fwd-opt: the priority ids from the dense array; the slots only on
        // a tie (same order as comparing `(priority, key)` of the slots).
        let (pa, pb) = (priorities.of[a as usize], priorities.of[b as usize]);
        debug_assert_eq!(
            (pa, pb),
            (
                slots[a as usize].as_ref().expect("live slot").priority,
                slots[b as usize].as_ref().expect("live slot").priority
            )
        );
        priorities.cmp(pa, pb).then_with(|| {
            let (a, b) = (
                slots[a as usize].as_ref().expect("live slot"),
                slots[b as usize].as_ref().expect("live slot"),
            );
            K::cmp_packed(&a.key, &b.key)
        })
    }

    fn hash(&self, packed: &K::Packed) -> u64 {
        self.hasher.hash_one(packed)
    }

    fn find(&self, hash: u64, packed: &K::Packed) -> Option<u32> {
        let slots = &self.slots;
        self.index
            .find(hash, |&id| {
                slots[id as usize]
                    .as_ref()
                    .is_some_and(|slot| slot.key == *packed)
            })
            .copied()
    }

    fn unindex(&mut self, id: u32) {
        let hash = self.hash(&self.slot(id).key);
        if let Ok(entry) = self.index.find_entry(hash, |&x| x == id) {
            entry.remove();
        }
    }

    fn release(&mut self, id: u32) {
        if let Some(slot) = self.slots[id as usize].take() {
            self.priorities.release(&self.hasher, slot.priority);
        }
        self.free.push(id);
    }

    fn schedule(&mut self, id: u32, phase: usize) {
        let lazy = self.lazy && phase > self.current;
        if self.buckets.len() <= phase {
            self.buckets.resize_with(phase + 1, Bucket::default);
        }
        let Self {
            slots,
            priorities,
            buckets,
            ..
        } = self;
        let bucket = &mut buckets[phase];
        bucket.ids.push(id);
        if lazy {
            bucket.heap = false;
        } else if bucket.heap || bucket.ids.len() == 1 {
            bucket.heap = true;
            let last = bucket.ids.len() - 1;
            sift_up(&mut bucket.ids, last, &|&a, &b| {
                Self::cmp_ids(slots, priorities, a, b)
            });
        } else {
            Self::heapify(slots, priorities, bucket);
        }
    }

    fn heapify(
        slots: &Slab<Option<Slot<K::Packed, W>>>,
        priorities: &Priorities<P>,
        bucket: &mut Bucket,
    ) {
        let n = bucket.ids.len();
        for i in (0..n / 2).rev() {
            sift_down(&mut bucket.ids, i, &|&a, &b| {
                Self::cmp_ids(slots, priorities, a, b)
            });
        }
        bucket.heap = true;
    }

    /// A new slot (or a revived tombstone) for `packed` at `position`;
    /// returns its slot id.
    fn insert(&mut self, hash: u64, packed: K::Packed, pending: Pending<P, W>) -> u32 {
        let phase = pending.position.phase;
        if let Some(id) = self.find(hash, &packed) {
            let slot = self.slots[id as usize].as_mut().expect("indexed slot");
            debug_assert!(slot.weight.is_none(), "insert into a live key");
            if slot.phase as usize == phase
                && *self.priorities.get(slot.priority) == pending.position.priority
            {
                // The key returned before its bucket entry was reached.
                slot.weight = Some(pending.weight);
                self.live += 1;
                return id;
            }
            // A different position (never produced by a pure position
            // function): the old entry becomes an orphan, popped as a
            // tombstone.
            self.unindex(id);
        }
        let priority = self
            .priorities
            .intern(&self.hasher, pending.position.priority);
        let slot = Slot {
            key: packed,
            priority,
            phase: u16::try_from(phase)
                // walk1 (batch-5 WK-7): only the journaled walk refuses a
                // walk of more phases at its start (journal.rs); the other
                // packed walks would stop here, which no p walk reaches.
                .expect(
                    "a phase beyond PACKED_PHASE_LIMIT (the journaled walk refuses such a walk at its start; \
                     the other packed walks stop here)",
                ),
            weight: Some(pending.weight),
        };
        let id = match self.free.pop() {
            Some(id) => {
                self.slots[id as usize] = Some(slot);
                id
            }
            None => {
                let id = next_packed_id(self.slots.len(), "frontier entries");
                self.slots.push(Some(slot));
                id
            }
        };
        self.priorities.set_of(id, priority);
        let slots = &self.slots;
        let hasher = &self.hasher;
        self.index.insert_unique(hash, id, |&x| {
            hasher.hash_one(&slots[x as usize].as_ref().expect("indexed slot").key)
        });
        self.live += 1;
        self.schedule(id, phase);
        id
    }

    fn pop_in_phase(&mut self, phase: usize) -> Option<(Scheduled<K, P>, W)> {
        self.current = self.current.max(phase);
        if phase >= self.buckets.len() {
            return None;
        }
        if !self.buckets[phase].heap {
            let Self {
                slots,
                priorities,
                buckets,
                ..
            } = self;
            Self::heapify(slots, priorities, &mut buckets[phase]);
        }
        loop {
            let id = {
                let Self {
                    slots,
                    priorities,
                    buckets,
                    ..
                } = self;
                let bucket = &mut buckets[phase];
                let last = bucket.ids.len().checked_sub(1)?;
                bucket.ids.swap(0, last);
                let id = bucket.ids.pop().expect("nonempty bucket");
                sift_down(&mut bucket.ids, 0, &|&a, &b| {
                    Self::cmp_ids(slots, priorities, a, b)
                });
                id
            };
            self.unindex(id);
            let slot = self.slots[id as usize].take().expect("live slot");
            self.free.push(id);
            if slot.weight.is_none() {
                // A tombstone: its priority is not returned.
                self.priorities.release(&self.hasher, slot.priority);
                continue;
            }
            let priority = self.priorities.release_value(&self.hasher, slot.priority);
            if let Some(weight) = slot.weight {
                self.live -= 1;
                return Some((
                    Scheduled {
                        phase: Reverse(phase),
                        priority,
                        key: K::unpack(&slot.key),
                    },
                    weight,
                ));
            }
        }
    }

    fn remove(&mut self, key: &K) -> Option<W> {
        let packed = key.pack();
        let hash = self.hash(&packed);
        let id = self.find(hash, &packed)?;
        let slot = self.slots[id as usize].as_mut().expect("indexed slot");
        let weight = slot.weight.take()?;
        self.live -= 1;
        Some(weight)
    }

    fn clear_order(&mut self) {
        let buckets = std::mem::take(&mut self.buckets);
        for id in buckets.into_iter().flat_map(|bucket| bucket.ids) {
            if self.slot(id).weight.is_none() {
                self.unindex(id);
                self.release(id);
            }
        }
    }

    fn earlier_than(&self, phase: usize) -> bool {
        self.buckets
            .iter()
            .take(phase)
            .any(|bucket| !bucket.ids.is_empty())
    }

    /// Bucket `phase` in pop order (live and tombstone ids).
    fn ordered_ids(&self, phase: usize) -> Vec<u32> {
        let bucket = &self.buckets[phase];
        let (slots, priorities) = (&self.slots, &self.priorities);
        let mut ids = bucket.ids.clone();
        ids.sort_unstable_by(|&a, &b| Self::cmp_ids(slots, priorities, b, a));
        ids
    }

    fn iter(&self) -> impl Iterator<Item = (Cow<'_, Scheduled<K, P>>, &W)> + '_ {
        (0..self.buckets.len()).flat_map(move |phase| {
            let ids: Box<dyn Iterator<Item = u32> + '_> = if self.buckets[phase].heap {
                Box::new(HeapWalk::<K, P, W>::new(
                    &self.buckets[phase].ids,
                    &self.slots,
                    &self.priorities,
                ))
            } else {
                Box::new(self.ordered_ids(phase).into_iter())
            };
            ids.filter_map(move |id| {
                let slot = self.slot(id);
                let weight = slot.weight.as_ref()?;
                Some((
                    Cow::Owned(Scheduled {
                        phase: Reverse(phase),
                        priority: self.priorities.get(slot.priority).clone(),
                        key: K::unpack(&slot.key),
                    }),
                    weight,
                ))
            })
        })
    }

    pub(crate) fn memstats(&self) -> serde_json::Value
    where
        P: Clone,
        W: Clone,
    {
        use super::memstats::{block, measure_clone};
        let key_heap: usize = (self.slots.iter().flatten())
            .map(|slot| K::packed_heap_bytes(&slot.key))
            .sum();
        let wide = (self.slots.iter().flatten())
            .filter(|slot| K::packed_heap_bytes(&slot.key) > 0)
            .count();
        let tombstones = (self.slots.iter().flatten())
            .filter(|slot| slot.weight.is_none())
            .count();
        let buckets: usize = self
            .buckets
            .iter()
            .map(|b| block(b.ids.as_ptr(), b.ids.capacity()))
            .sum();
        serde_json::json!({
            "priorities": self.priorities.live(),
            "priorities_clone_bytes": measure_clone(|| self.priorities.clone()),
            "slot_size": std::mem::size_of::<Option<Slot<K::Packed, W>>>(),
            "packed_key_size": std::mem::size_of::<K::Packed>(),
            "slots": self.slots.len(),
            "slots_capacity": self.slots.capacity(),
            "slots_bytes": self.slots.heap_bytes(),
            "slots_clone_bytes": measure_clone(|| self.slots.clone()),
            "tombstones": tombstones,
            "free": self.free.len(),
            "free_bytes": block(self.free.as_ptr(), self.free.capacity()),
            "index_capacity": self.index.capacity(),
            "index_clone_bytes": measure_clone(|| self.index.clone()),
            "bucket_bytes": buckets,
            "wide_keys": wide,
            "key_heap_bytes": key_heap,
            "later_merges": self.later_merges,
            "later_cancels": self.later_cancels,
        })
    }

    /// Priority heap bytes and weights of the live slots (diagnostics).
    pub(crate) fn live(&self) -> impl Iterator<Item = (&P, &W)> {
        (self.slots.iter().flatten())
            .filter_map(|slot| Some((self.priorities.get(slot.priority), slot.weight.as_ref()?)))
    }
}

/// The ids of a heap in pop order, lazily (an auxiliary heap of positions).
struct HeapWalk<'h, K: FrontierKey, P, W> {
    heap: &'h [u32],
    slots: &'h Slab<Option<Slot<K::Packed, W>>>,
    priorities: &'h Priorities<P>,
    aux: Vec<usize>,
}

impl<'h, K: FrontierKey, P: Clone + Ord + Hash, W> HeapWalk<'h, K, P, W> {
    fn new(
        heap: &'h [u32],
        slots: &'h Slab<Option<Slot<K::Packed, W>>>,
        priorities: &'h Priorities<P>,
    ) -> Self {
        Self {
            heap,
            slots,
            priorities,
            aux: if heap.is_empty() { vec![] } else { vec![0] },
        }
    }
}

impl<'h, K: FrontierKey, P: Clone + Ord + Hash, W> HeapWalk<'h, K, P, W> {
    /// rr-par2: the walk of the subtrees under `roots` (heap positions none
    /// of which is an ancestor of another), in pop order.
    fn from_roots(
        heap: &'h [u32],
        slots: &'h Slab<Option<Slot<K::Packed, W>>>,
        priorities: &'h Priorities<P>,
        mut roots: Vec<usize>,
    ) -> Self {
        let cmp = |&a: &usize, &b: &usize| {
            Packed::<K, P, W>::cmp_ids(slots, priorities, heap[a], heap[b])
        };
        for i in (0..roots.len() / 2).rev() {
            sift_down(&mut roots, i, &cmp);
        }
        Self {
            heap,
            slots,
            priorities,
            aux: roots,
        }
    }
}

impl<K: FrontierKey, P: Clone + Ord + Hash, W> Iterator for HeapWalk<'_, K, P, W> {
    type Item = u32;
    fn next(&mut self) -> Option<u32> {
        let (heap, slots, priorities) = (self.heap, self.slots, self.priorities);
        let cmp = |&a: &usize, &b: &usize| {
            Packed::<K, P, W>::cmp_ids(slots, priorities, heap[a], heap[b])
        };
        let last = self.aux.len().checked_sub(1)?;
        self.aux.swap(0, last);
        let top = self.aux.pop().expect("nonempty walk");
        sift_down(&mut self.aux, 0, &cmp);
        for child in [2 * top + 1, 2 * top + 2] {
            if child < heap.len() {
                self.aux.push(child);
                let at = self.aux.len() - 1;
                sift_up(&mut self.aux, at, &cmp);
            }
        }
        Some(heap[top])
    }
}

impl<K: FrontierKey, P: Clone + Ord + Hash, W> Frontier<K, P, W> {
    pub(crate) fn new(layout: impl Into<FrontierLayout>) -> Self {
        let layout = layout.into();
        let hasher = FrontierHash::new(layout.fx_hash);
        match layout.mode {
            FrontierMode::Classic => Self::Classic(Classic {
                pending: HashMap::with_hasher(hasher),
                order: BTreeSet::new(),
            }),
            FrontierMode::Compact => Self::Packed(Packed::new(false, hasher)),
            FrontierMode::Phased => Self::Packed(Packed::new(true, hasher)),
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Classic(c) => c.pending.len(),
            Self::Packed(p) => p.live,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The classic layout (the concurrent exact scheduler works on it).
    pub(crate) fn classic_mut(&mut self) -> Result<&mut Classic<K, P, W>, ReductionError> {
        match self {
            Self::Classic(c) => Ok(c),
            Self::Packed(_) => Err(ReductionError::ReducerInvariant {
                detail: "the concurrent ordered scheduler needs the classic frontier",
            }),
        }
    }

    /// Pending entries in pop order. A cancelled key leaves its order entry
    /// behind until it is reached; such entries are skipped.
    #[allow(clippy::type_complexity)] // one boxed iterator over both layouts
    pub(crate) fn iter(&self) -> Box<dyn Iterator<Item = (Cow<'_, Scheduled<K, P>>, &W)> + '_> {
        match self {
            Self::Classic(c) => Box::new(c.order.iter().rev().filter_map(|scheduled| {
                let pending = c.pending.get(&scheduled.key)?;
                (pending.position.phase == scheduled.phase.0
                    && pending.position.priority == scheduled.priority)
                    .then_some((Cow::Borrowed(scheduled), &pending.weight))
            })),
            Self::Packed(p) => Box::new(p.iter()),
        }
    }

    /// Pop the greatest pending key of `phase`, discarding cancelled entries.
    pub(crate) fn pop_in_phase(&mut self, phase: usize) -> Option<(Scheduled<K, P>, W)> {
        match self {
            Self::Classic(c) => {
                while c
                    .order
                    .last()
                    .is_some_and(|scheduled| scheduled.phase.0 == phase)
                {
                    let scheduled = c.order.pop_last().expect("nonempty checked frontier");
                    if let Some(pending) = c.pending.remove(&scheduled.key) {
                        return Some((scheduled, pending.weight));
                    }
                }
                None
            }
            Self::Packed(p) => p.pop_in_phase(phase),
        }
    }

    /// Whether an order entry of a phase before `phase` exists.
    pub(crate) fn earlier_than(&self, phase: usize) -> bool {
        match self {
            Self::Classic(c) => c.order.last().is_some_and(|node| node.phase.0 < phase),
            Self::Packed(p) => p.earlier_than(phase),
        }
    }

    /// eng-mem: room in the key index for `additional` more keys (a
    /// restore knows their number: the index is sized once instead of
    /// growing, and copying itself, step by step). Changes no order.
    pub(crate) fn reserve(&mut self, additional: usize) {
        match self {
            Self::Classic(c) => c.pending.reserve(additional),
            Self::Packed(p) => {
                let (slots, hasher) = (&p.slots, &p.hasher);
                p.index.reserve(additional, |&x| {
                    hasher.hash_one(&slots[x as usize].as_ref().expect("indexed slot").key)
                });
            }
        }
    }

    /// Admit a key that is not pending.
    pub(crate) fn insert(&mut self, key: K, pending: Pending<P, W>) {
        match self {
            Self::Classic(c) => {
                c.order.insert(Scheduled {
                    phase: Reverse(pending.position.phase),
                    priority: pending.position.priority.clone(),
                    key: key.clone(),
                });
                c.pending.insert(key, pending);
            }
            Self::Packed(p) => {
                let packed = key.pack();
                let hash = p.hash(&packed);
                p.insert(hash, packed, pending);
            }
        }
    }

    /// Remove a pending key (its order entry stays behind): its weight.
    pub(crate) fn remove(&mut self, key: &K) -> Option<W> {
        match self {
            Self::Classic(c) => c.pending.remove(key).map(|pending| pending.weight),
            Self::Packed(p) => p.remove(key),
        }
    }

    /// Drop every order entry (closing tail).
    pub(crate) fn clear_order(&mut self) {
        match self {
            Self::Classic(c) => c.order.clear(),
            Self::Packed(p) => p.clear_order(),
        }
    }

    /// rr-par2: whether a key packed and hashed elsewhere with the Fx frontier
    /// hash ([`FrontierHash::Fx`]) can be probed here ([`Self::child_packed`]):
    /// a packed frontier with the Fx hash.
    pub(crate) fn takes_prepacked(&self) -> bool {
        matches!(self, Self::Packed(p) if matches!(p.hasher, FrontierHash::Fx))
    }

    /// fwd-opt: the first phase after `after` with pending keys and its
    /// greatest `n` pending keys with their positions (in no particular
    /// order; ties and order are left to the caller's sort).
    #[allow(clippy::type_complexity)]
    pub(crate) fn next_phase_top(
        &self,
        after: usize,
        n: usize,
    ) -> Option<(usize, Vec<(K, OrderedPosition<P>)>)> {
        if n == 0 {
            return None;
        }
        let p = match self {
            Self::Classic(_) => {
                let mut phase = None;
                let mut out = Vec::new();
                for (scheduled, _) in self.iter() {
                    let q = scheduled.phase.0;
                    if q <= after {
                        continue;
                    }
                    match phase {
                        None => phase = Some(q),
                        Some(p) if p != q => break,
                        Some(_) => {}
                    }
                    out.push((
                        scheduled.key.clone(),
                        OrderedPosition {
                            phase: q,
                            priority: scheduled.priority.clone(),
                        },
                    ));
                    if out.len() == n {
                        break;
                    }
                }
                return phase.map(|phase| (phase, out));
            }
            Self::Packed(p) => p,
        };
        for q in after + 1..p.buckets.len() {
            let mut ids: Vec<u32> = p.buckets[q]
                .ids
                .iter()
                .copied()
                .filter(|&id| p.slot(id).weight.is_some())
                .collect();
            if ids.is_empty() {
                continue;
            }
            if ids.len() > n {
                let (slots, priorities) = (&p.slots, &p.priorities);
                ids.select_nth_unstable_by(n - 1, |&a, &b| {
                    Packed::<K, P, W>::cmp_ids(slots, priorities, b, a)
                });
                ids.truncate(n);
            }
            let out = ids
                .into_iter()
                .map(|id| {
                    let slot = p.slot(id);
                    (
                        K::unpack(&slot.key),
                        OrderedPosition {
                            phase: q,
                            priority: p.priorities.get(slot.priority).clone(),
                        },
                    )
                })
                .collect();
            return Some((q, out));
        }
        None
    }

    /// rr-par2: the first `n` pending keys of `phase` below `threshold`, in pop
    /// order, with their positions: what
    /// `iter().take_while(phase).skip_while(>= threshold).take(n)` yields, without
    /// materialising the skipped entries and without ordering a later phase.
    pub(crate) fn phase_candidates(
        &self,
        phase: usize,
        threshold: &Scheduled<K, P>,
        n: usize,
    ) -> Vec<(K, OrderedPosition<P>)> {
        let position = |scheduled: &Scheduled<K, P>| OrderedPosition {
            phase,
            priority: scheduled.priority.clone(),
        };
        let p = match self {
            Self::Classic(_) => {
                return self
                    .iter()
                    .take_while(|(scheduled, _)| scheduled.phase.0 == phase)
                    .skip_while(|(scheduled, _)| **scheduled >= *threshold)
                    .take(n)
                    .map(|(scheduled, _)| (scheduled.key.clone(), position(&scheduled)))
                    .collect();
            }
            Self::Packed(p) => p,
        };
        let mut out = Vec::new();
        if phase >= p.buckets.len() || n == 0 || threshold.phase.0 != phase {
            return out;
        }
        let bound = threshold.key.pack();
        let at_or_above = |id: u32| {
            let slot = p.slot(id);
            p.priorities
                .get(slot.priority)
                .cmp(&threshold.priority)
                .then_with(|| K::cmp_packed(&slot.key, &bound))
                != Ordering::Less
        };
        let ids: Box<dyn Iterator<Item = u32> + '_> = if p.buckets[phase].heap {
            // The entries at or above the threshold form a subtree at the
            // top of the heap: find the positions just below it (one
            // comparison per visited entry), then walk best-first from them.
            let heap = &p.buckets[phase].ids;
            let mut stack = if heap.is_empty() {
                vec![]
            } else {
                vec![0usize]
            };
            let mut roots = Vec::new();
            while let Some(at) = stack.pop() {
                if at_or_above(heap[at]) {
                    stack.extend(
                        [2 * at + 1, 2 * at + 2]
                            .into_iter()
                            .filter(|&c| c < heap.len()),
                    );
                } else {
                    roots.push(at);
                }
            }
            Box::new(HeapWalk::<K, P, W>::from_roots(
                heap,
                &p.slots,
                &p.priorities,
                roots,
            ))
        } else {
            Box::new(p.ordered_ids(phase).into_iter())
        };
        let mut skipping = !p.buckets[phase].heap;
        for id in ids {
            let slot = p.slot(id);
            if slot.weight.is_none() {
                continue;
            }
            let priority = p.priorities.get(slot.priority);
            if skipping {
                if at_or_above(id) {
                    continue;
                }
                skipping = false;
            }
            out.push((
                K::unpack(&slot.key),
                OrderedPosition {
                    phase,
                    priority: priority.clone(),
                },
            ));
            if out.len() == n {
                break;
            }
        }
        out
    }

    /// rr-par2: [`Self::child`] for a key already packed and hashed (Fx) by a
    /// worker. Only for frontiers that [`Self::takes_prepacked`].
    pub(crate) fn child_packed<E>(
        &mut self,
        key: K,
        packed: K::Packed,
        hash: u64,
        f: impl FnOnce(Child<'_, K, P, W>) -> Result<ChildAction<P, W>, E>,
    ) -> Result<Option<W>, E> {
        let Self::Packed(p) = self else {
            return self.child(key, f);
        };
        debug_assert_eq!(
            hash,
            p.hash(&packed),
            "a prepacked key carries its frontier hash"
        );
        p.child_at(&key, hash, PackedArg::Owned(packed), f)
    }

    /// rr-par2: [`Self::child_packed`] for a borrowed key and packed key (the
    /// packed key is cloned only when the key is admitted).
    pub(crate) fn child_packed_ref<E>(
        &mut self,
        key: &K,
        packed: &K::Packed,
        hash: u64,
        f: impl FnOnce(Child<'_, K, P, W>) -> Result<ChildAction<P, W>, E>,
    ) -> Result<Option<W>, E> {
        let Self::Packed(p) = self else {
            return self.child(key.clone(), f);
        };
        debug_assert_eq!(
            hash,
            p.hash(packed),
            "a prepacked key carries its frontier hash"
        );
        p.child_at(key, hash, PackedArg::Borrowed(packed), f)
    }

    /// One child contribution: `f` sees the pending entry of `key`, or its
    /// absence, and decides. Returns the removed weight on `Remove`.
    pub(crate) fn child<E>(
        &mut self,
        key: K,
        f: impl FnOnce(Child<'_, K, P, W>) -> Result<ChildAction<P, W>, E>,
    ) -> Result<Option<W>, E> {
        match self {
            Self::Classic(c) => match c.pending.entry(key) {
                Entry::Occupied(mut entry) => {
                    let pending = entry.get_mut();
                    let action = f(Child::Occupied {
                        phase: pending.position.phase,
                        priority: &pending.position.priority,
                        weight: &mut pending.weight,
                    })?;
                    Ok(match action {
                        ChildAction::Remove => Some(entry.remove().weight),
                        _ => None,
                    })
                }
                Entry::Vacant(entry) => {
                    if let ChildAction::Insert(pending) = f(Child::Vacant(entry.key()))? {
                        c.order.insert(Scheduled {
                            phase: Reverse(pending.position.phase),
                            priority: pending.position.priority.clone(),
                            key: entry.key().clone(),
                        });
                        entry.insert(pending);
                    }
                    Ok(None)
                }
            },
            Self::Packed(p) => {
                let packed = key.pack();
                let hash = p.hash(&packed);
                p.child_at(&key, hash, PackedArg::Owned(packed), f)
            }
        }
    }
}

impl<K: FrontierKey, P: Clone + Ord + Hash, W> Packed<K, P, W> {
    fn child_at<E>(
        &mut self,
        key: &K,
        hash: u64,
        packed: PackedArg<'_, K::Packed>,
        f: impl FnOnce(Child<'_, K, P, W>) -> Result<ChildAction<P, W>, E>,
    ) -> Result<Option<W>, E> {
        let p = self;
        let found = p.find(hash, packed.get());
        let current = p.current;
        if let Some(id) = found
            && let Some(slot) = p.slots[id as usize].as_mut()
            && let Some(weight) = slot.weight.as_mut()
        {
            let later = slot.phase as usize > current;
            let action = f(Child::Occupied {
                phase: slot.phase as usize,
                priority: p.priorities.get(slot.priority),
                weight,
            })?;
            return Ok(match action {
                ChildAction::Remove => {
                    if later {
                        p.later_cancels += 1;
                    }
                    let slot = p.slots[id as usize].as_mut().expect("live slot");
                    p.live -= 1;
                    slot.weight.take()
                }
                _ => {
                    if later {
                        p.later_merges += 1;
                    }
                    None
                }
            });
        }
        if let ChildAction::Insert(pending) = f(Child::Vacant(key))? {
            p.insert(hash, packed.into_owned(), pending);
        }
        Ok(None)
    }
}

/// eng-mem: a pending key as the frontier stores it.
pub(crate) enum StoredKey<'f, K: FrontierKey> {
    Key(&'f K),
    Packed(&'f K::Packed),
}

/// eng-mem: the pending entries of a frontier by handle: the entries that
/// [`Frontier::iter`] yields (the caller checks their number against
/// [`Frontier::len`]), without unpacking or cloning a key or a priority. A handle is a slot id of a packed frontier, a position
/// in a list of references for the classic one.
pub(super) enum PendingTable<'f, K: FrontierKey, P, W> {
    Classic(Vec<(&'f K, &'f W)>),
    Packed(&'f Packed<K, P, W>),
    /// walk-resume-a: the shards of a journaled walk
    /// ([`PendingTable::sharded`]); a handle is a slot id of its shard plus
    /// the shard's offset (the slot counts of the shards before it).
    Sharded(&'f [Packed<K, P, W>], Vec<u32>),
}

impl<'f, K: FrontierKey, P: Clone + Ord + Hash, W> PendingTable<'f, K, P, W> {
    /// Every pending entry once, in no particular order.
    pub(crate) fn for_each(&self, mut f: impl FnMut(u32, StoredKey<'f, K>, &'f W)) {
        match *self {
            Self::Classic(ref entries) => {
                for (handle, &(key, weight)) in entries.iter().enumerate() {
                    let handle = u32::try_from(handle).expect(
                        "a classic frontier of more than u32::MAX entries has no u32 handles",
                    );
                    f(handle, StoredKey::Key(key), weight);
                }
            }
            // In slot order (one sequential read of the slab): every live
            // slot is scheduled in exactly one bucket entry (an entry is
            // dropped only with its slot, at its pop; a cancelled key keeps
            // its slot as a tombstone until then), so these are the entries
            // `iter` yields; only a closing tail (`clear_order`, never with
            // a resume state) unschedules live slots.
            Self::Packed(p) => {
                for (id, slot) in p.slots.iter().enumerate() {
                    if let Some(slot) = slot
                        && let Some(weight) = slot.weight.as_ref()
                    {
                        let id = u32::try_from(id).expect("packed ids are checked at insert");
                        f(id, StoredKey::Packed(&slot.key), weight);
                    }
                }
            }
            // Shard by shard, each as a packed frontier (the same entries).
            Self::Sharded(shards, ref offsets) => {
                for (shard, &offset) in shards.iter().zip(offsets) {
                    for (id, slot) in shard.slots.iter().enumerate() {
                        if let Some(slot) = slot
                            && let Some(weight) = slot.weight.as_ref()
                        {
                            // below the total slot count, checked by `sharded`
                            f(offset + id as u32, StoredKey::Packed(&slot.key), weight);
                        }
                    }
                }
            }
        }
    }

    /// The entry of a handle given by [`Self::for_each`].
    pub(crate) fn get(&self, handle: u32) -> (StoredKey<'f, K>, &'f W) {
        match *self {
            Self::Classic(ref entries) => {
                let (key, weight) = entries[handle as usize];
                (StoredKey::Key(key), weight)
            }
            Self::Packed(p) => {
                let slot = p.slot(handle);
                (
                    StoredKey::Packed(&slot.key),
                    slot.weight.as_ref().expect("a handle names a pending entry"),
                )
            }
            Self::Sharded(shards, ref offsets) => {
                let shard = offsets.partition_point(|&offset| offset <= handle) - 1;
                let slot = shards[shard].slot(handle - offsets[shard]);
                (
                    StoredKey::Packed(&slot.key),
                    slot.weight.as_ref().expect("a handle names a pending entry"),
                )
            }
        }
    }

    /// walk-resume-a: the pending entries of the shards of a journaled walk
    /// (every live slot of every shard); `None` when their slots together
    /// number more than `u32::MAX` (no `u32` handles).
    pub(crate) fn sharded(shards: &'f [Packed<K, P, W>]) -> Option<Self> {
        let mut offsets = Vec::with_capacity(shards.len());
        let mut total = 0u64;
        for shard in shards {
            offsets.push(u32::try_from(total).ok()?);
            total += shard.slots.len() as u64;
        }
        u32::try_from(total).ok()?;
        Some(Self::Sharded(shards, offsets))
    }
}

impl<K: FrontierKey, P: Clone + Ord + Hash, W> Frontier<K, P, W> {
    /// eng-mem: the pending entries by handle ([`PendingTable`]); `None`
    /// for a classic frontier of more than `u32::MAX` keys.
    pub(crate) fn pending_table(&self) -> Option<PendingTable<'_, K, P, W>> {
        match self {
            Self::Classic(c) => {
                let entries: Vec<(&K, &W)> = c
                    .order
                    .iter()
                    .rev()
                    .filter_map(|scheduled| {
                        let pending = c.pending.get(&scheduled.key)?;
                        (pending.position.phase == scheduled.phase.0
                            && pending.position.priority == scheduled.priority)
                            .then_some((&scheduled.key, &pending.weight))
                    })
                    .collect();
                (u32::try_from(entries.len()).is_ok()).then_some(PendingTable::Classic(entries))
            }
            Self::Packed(p) => Some(PendingTable::Packed(p)),
        }
    }
}

/// A packed key passed by value or borrowed (cloned only when stored).
enum PackedArg<'a, C: Clone> {
    Owned(C),
    Borrowed(&'a C),
}

impl<C: Clone> PackedArg<'_, C> {
    fn get(&self) -> &C {
        match self {
            Self::Owned(packed) => packed,
            Self::Borrowed(packed) => packed,
        }
    }
    fn into_owned(self) -> C {
        match self {
            Self::Owned(packed) => packed,
            Self::Borrowed(packed) => packed.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::OrderedPosition;
    use super::*;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    fn powers(rng: &mut StdRng) -> Vec<i64> {
        let len = rng.random_range(1..=41);
        (0..len)
            .map(|_| match rng.random_range(0..20) {
                0 => rng.random_range(-1000..1000),
                1 => i64::from(i8::MIN) - rng.random_range(0..3),
                2 => i64::from(i8::MAX) + rng.random_range(0..3),
                _ => rng.random_range(-3..4),
            })
            .collect()
    }

    /// memint1 (batch 3 review B1): a packed frontier refuses the entry after
    /// its limit (ids are u32) instead of wrapping onto id 0, and its entries
    /// are live keys AND tombstones: here the 4 entries of the (test) limit
    /// are 2 live keys and 2 tombstones (3 inserted, 2 removed, 1 inserted),
    /// and the fifth entry is refused although only 2 keys are live.
    #[test]
    fn a_packed_frontier_stops_at_its_entry_limit_counting_tombstones() {
        let key = |i: i64| IntegralKey::try_new(vec![i, 1]).unwrap();
        let pending = || Pending {
            position: OrderedPosition {
                phase: 0,
                priority: 0_i64,
            },
            weight: 1_i64,
        };
        TEST_ENTRY_LIMIT.with(|limit| limit.set(Some(4)));
        let mut packed: Frontier<IntegralKey, i64, i64> = Frontier::new(FrontierMode::Compact);
        for i in 0..3 {
            packed.insert(key(i), pending());
        }
        assert_eq!(packed.remove(&key(0)), Some(1));
        assert_eq!(packed.remove(&key(1)), Some(1));
        packed.insert(key(3), pending());
        assert_eq!(packed.len(), 2);
        let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            packed.insert(key(4), pending());
        }));
        TEST_ENTRY_LIMIT.with(|limit| limit.set(None));
        let payload = refused.expect_err("the fifth entry is beyond the limit of 4");
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .unwrap_or_default();
        assert!(
            message.contains("packed frontier: more than 4 frontier entries"),
            "{message}"
        );
        assert_eq!(next_packed_id(3, "test entries"), 3);
    }

    /// memint1 (batch 5, MI-6): the orphan path of a packed frontier: a key
    /// removed (a tombstone) and inserted again at ANOTHER position leaves
    /// its old entry as an orphan popped as a tombstone, so the key pops
    /// once, at its new position, with its new weight. The classic frontier
    /// differs here: it pops the key at its EARLIER order entry (with the new
    /// weight) and skips the later one. The engine's position is a pure
    /// function of the key, so a walk never re-positions a key and the two
    /// frontiers pop alike; this test pins both behaviours.
    #[test]
    fn a_key_reinserted_at_another_position_pops_once_at_its_new_position() {
        let key = |i: i64| IntegralKey::try_new(vec![i, 1]).unwrap();
        let pending = |priority: i64, weight: i64| Pending {
            position: OrderedPosition { phase: 0, priority },
            weight,
        };
        let popped = |priority: i64, i: i64, weight: i64| {
            Some((
                Scheduled {
                    phase: Reverse(0),
                    priority,
                    key: key(i),
                },
                weight,
            ))
        };
        let pops = |mode: FrontierMode| {
            let mut frontier: Frontier<IntegralKey, i64, i64> = Frontier::new(mode);
            frontier.insert(key(0), pending(5, 1));
            frontier.insert(key(1), pending(2, 1));
            assert_eq!(frontier.remove(&key(0)), Some(1));
            frontier.insert(key(0), pending(3, 7));
            frontier.insert(key(2), pending(4, 1));
            let mut pops = Vec::new();
            while let Some(pop) = frontier.pop_in_phase(0) {
                pops.push(Some(pop));
            }
            assert_eq!(frontier.len(), 0, "{mode:?}");
            pops
        };
        for mode in [FrontierMode::Compact, FrontierMode::Phased] {
            assert_eq!(
                pops(mode),
                vec![popped(4, 2, 1), popped(3, 0, 7), popped(2, 1, 1)],
                "{mode:?}"
            );
        }
        assert_eq!(
            pops(FrontierMode::Classic),
            vec![popped(5, 0, 7), popped(4, 2, 1), popped(2, 1, 1)]
        );
    }

    /// memint1 (batch 4, review note D-2): the interned priorities stop at
    /// the same limit (the third distinct priority at a test limit of 2 is
    /// refused before its slab entry is taken).
    #[test]
    fn a_packed_frontier_stops_at_its_priority_limit() {
        let key = |i: i64| IntegralKey::try_new(vec![i, 1]).unwrap();
        let pending = |priority: i64| Pending {
            position: OrderedPosition { phase: 0, priority },
            weight: 1_i64,
        };
        TEST_ENTRY_LIMIT.with(|limit| limit.set(Some(2)));
        let mut packed: Frontier<IntegralKey, i64, i64> = Frontier::new(FrontierMode::Compact);
        packed.insert(key(0), pending(7));
        packed.insert(key(1), pending(8));
        let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            packed.insert(key(2), pending(9));
        }));
        TEST_ENTRY_LIMIT.with(|limit| limit.set(None));
        let payload = refused.expect_err("a third priority beyond the limit of 2");
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .unwrap_or_default();
        assert!(
            message.contains("packed frontier: more than 2 interned priorities"),
            "{message}"
        );
    }

    /// eng-mem: the chunked store indexes and iterates as a vector, keeps at
    /// most one chunk of spare room, and its first chunk stays small.
    #[test]
    fn a_slab_is_a_vector_without_doubled_capacity() {
        let mut slab = Slab::new();
        let n = 3 * SLAB_CHUNK + 17;
        for i in 0..n {
            slab.push(i);
            let room = if slab.len() <= SLAB_CHUNK {
                (2 * slab.len()).max(4)
            } else {
                slab.len() + SLAB_CHUNK
            };
            assert!(slab.capacity() <= room, "{} for {}", slab.capacity(), slab.len());
        }
        assert_eq!(slab.len(), n);
        assert!(slab.iter().copied().eq(0..n));
        for i in (0..n).step_by(997) {
            slab[i] += n;
        }
        assert!((0..n).all(|i| slab[i] == if i % 997 == 0 { i + n } else { i }));
        slab.resize(n + 5, 7);
        assert_eq!((slab.len(), slab[n + 4]), (n + 5, 7));
    }

    #[test]
    fn compact_powers_round_trip_and_order_as_vectors() {
        let mut rng = StdRng::seed_from_u64(7);
        let keys: Vec<Vec<i64>> = (0..400).map(|_| powers(&mut rng)).collect();
        for a in &keys {
            let pa = CompactPowers::new(a, false);
            assert_eq!(pa.to_vec(), *a);
            assert_eq!(
                matches!(pa, CompactPowers::Inline { .. }),
                a.len() <= INLINE_POWERS && a.iter().all(|&p| i8::try_from(p).is_ok())
            );
            for b in &keys {
                let pb = CompactPowers::new(b, false);
                assert_eq!(pa.cmp_powers(&pb), a.cmp(b));
                assert_eq!(pa == pb, a == b);
            }
        }
        assert_eq!(std::mem::size_of::<CompactPowers>(), 40);
    }

    /// The packed frontiers pop what the classic one pops, in its order,
    /// through inserts, merges, cancellations, returns and removals.
    #[test]
    #[allow(clippy::needless_borrows_for_generic_args)] // one closure feeds both frontiers
    fn packed_frontiers_pop_the_classic_sequence() {
        for (seed, mode) in [
            (1, FrontierMode::Compact),
            (2, FrontierMode::Phased),
            (3, FrontierMode::Phased),
        ] {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut classic: Frontier<IntegralKey, i64, i64> = Frontier::new(FrontierMode::Classic);
            let mut packed: Frontier<IntegralKey, i64, i64> = Frontier::new(mode);
            let phases = 6;
            let position = |key: &IntegralKey| -> (usize, i64) {
                let p = key.powers();
                (
                    (p[0].unsigned_abs() as usize) % phases,
                    p.iter().sum::<i64>() % 5,
                )
            };
            let random_key = |rng: &mut StdRng| {
                let len = rng.random_range(1..=4);
                let v: Vec<i64> = (0..len).map(|_| rng.random_range(-3..4)).collect();
                IntegralKey::try_new(v).unwrap()
            };
            for _ in 0..200 {
                let key = random_key(&mut rng);
                let (phase, priority) = position(&key);
                let pending = || Pending {
                    position: OrderedPosition { phase, priority },
                    weight: 1,
                };
                if classic.remove(&key).is_none() {
                    classic.insert(key.clone(), pending());
                    packed.insert(key, pending());
                } else {
                    packed.remove(&key).unwrap();
                    classic.insert(key.clone(), pending());
                    packed.insert(key, pending());
                }
            }
            for phase in 0..phases {
                let order_c: Vec<_> = classic.iter().map(|(s, w)| (s.into_owned(), *w)).collect();
                let order_p: Vec<_> = packed.iter().map(|(s, w)| (s.into_owned(), *w)).collect();
                assert_eq!(order_c, order_p);
                // rr-par2: speculation candidates below every threshold of
                // this phase equal the iterator's.
                for (threshold, _) in order_c.iter().filter(|(s, _)| s.phase.0 == phase) {
                    for n in [1, 3, 1000] {
                        let expected: Vec<_> = classic
                            .iter()
                            .take_while(|(s, _)| s.phase.0 == phase)
                            .skip_while(|(s, _)| **s >= *threshold)
                            .take(n)
                            .map(|(s, _)| {
                                (
                                    s.key.clone(),
                                    OrderedPosition {
                                        phase,
                                        priority: s.priority,
                                    },
                                )
                            })
                            .collect();
                        assert_eq!(packed.phase_candidates(phase, threshold, n), expected);
                        assert_eq!(classic.phase_candidates(phase, threshold, n), expected);
                    }
                }
                loop {
                    let (a, b) = (classic.pop_in_phase(phase), packed.pop_in_phase(phase));
                    assert_eq!(a, b);
                    let Some((node, _)) = a else { break };
                    for _ in 0..rng.random_range(0..6) {
                        let key = random_key(&mut rng);
                        let (p, priority) = position(&key);
                        if p < phase || (p == phase && priority >= node.priority) {
                            continue;
                        }
                        let w = rng.random_range(-2..3);
                        let mut decide = |found: Child<'_, IntegralKey, i64, i64>| {
                            Ok::<_, ()>(match found {
                                Child::Occupied { weight, .. } => {
                                    *weight += w;
                                    if *weight == 0 {
                                        ChildAction::Remove
                                    } else {
                                        ChildAction::Keep
                                    }
                                }
                                Child::Vacant(_) if w == 0 => ChildAction::Keep,
                                Child::Vacant(_) => ChildAction::Insert(Pending {
                                    position: OrderedPosition { phase: p, priority },
                                    weight: w,
                                }),
                            })
                        };
                        let rc = classic.child(key.clone(), &mut decide).unwrap();
                        let rp = packed.child(key, &mut decide).unwrap();
                        assert_eq!(rc, rp);
                        assert_eq!(classic.len(), packed.len());
                    }
                }
                assert_eq!(
                    classic.earlier_than(phase + 1),
                    packed.earlier_than(phase + 1)
                );
            }
            assert!(classic.is_empty() && packed.is_empty());
        }
    }

    #[test]
    fn a_frontier_slot_of_a_48_byte_key_and_a_24_byte_weight_is_80_bytes() {
        // walk1 W1 (c): the p frontier's slot (PackedPKey = u64 id + powers,
        // JWeight = probe + packed slot reference), as stored.
        type Weight = ([u64; 2], std::num::NonZeroU64);
        assert_eq!(
            std::mem::size_of::<Option<Slot<(u64, CompactPowers), Weight>>>(),
            80
        );
    }

    /// walk1 (W1 b): a dead priority entry holds a pointer (8 bytes), not a
    /// value; interning, reference counts, comparisons and the reuse of a
    /// freed id are those of the unboxed store.
    #[test]
    fn a_dead_priority_holds_a_pointer_and_its_id_is_reused() {
        assert_eq!(std::mem::size_of::<Option<Box<([u64; 18], u32)>>>(), 8);
        let hasher = FrontierHash::new(true);
        let mut p: Priorities<Vec<u64>> = Priorities::new();
        let a = p.intern(&hasher, vec![1, 2]);
        let b = p.intern(&hasher, vec![3]);
        assert_eq!(p.intern(&hasher, vec![1, 2]), a);
        assert_eq!(p.live(), 2);
        assert_eq!(p.cmp(a, b), vec![1_u64, 2].cmp(&vec![3]));
        p.release(&hasher, a);
        assert_eq!(p.live(), 2, "one reference left");
        assert_eq!(p.release_value(&hasher, a), vec![1, 2]);
        assert_eq!(p.live(), 1);
        let c = p.intern(&hasher, vec![5]);
        assert_eq!(c, a, "the freed id is reused");
        assert_eq!(p.get(c), &vec![5]);
        assert_eq!(p.intern(&hasher, vec![3]), b);
        assert_eq!(
            p.release_value(&hasher, b),
            vec![3],
            "cloned while referenced"
        );
        assert_eq!(
            p.release_value(&hasher, b),
            vec![3],
            "moved out at the last reference"
        );
        assert_eq!(p.live(), 1);
    }
}

/// par-merge: one shard of the sharded frontier of a journaled forward pass
/// (`journal.rs`). A shard is a phased packed frontier with the Fx hash that
/// holds the keys whose frontier hash falls into it; the pop order of the
/// whole frontier is the merge of the shards' orders (the key order is
/// total), so sharding changes no decision.
impl<K: FrontierKey, P: Clone + Ord + Hash, W> Packed<K, P, W> {
    /// An empty phased shard (Fx hash).
    pub(crate) fn shard() -> Self {
        Self::new(true, FrontierHash::Fx)
    }

    /// Live keys of the shard.
    pub(crate) fn live_len(&self) -> usize {
        self.live
    }

    /// Whether a bucket entry of a phase before `phase` remains.
    pub(crate) fn shard_earlier_than(&self, phase: usize) -> bool {
        self.earlier_than(phase)
    }

    /// The pending entries in pop order (inspection).
    pub(crate) fn shard_iter(&self) -> impl Iterator<Item = (Cow<'_, Scheduled<K, P>>, &W)> + '_ {
        self.iter()
    }

    /// Make `phase` current: its bucket becomes a heap, and later inserts
    /// into it are sifted in (as `pop_in_phase` does on its first pop).
    pub(crate) fn enter_phase(&mut self, phase: usize) {
        self.current = self.current.max(phase);
        if phase < self.buckets.len() && !self.buckets[phase].heap {
            let Self {
                slots,
                priorities,
                buckets,
                ..
            } = self;
            Self::heapify(slots, priorities, &mut buckets[phase]);
        }
    }

    /// After [`Self::enter_phase`]: the live keys of `phase` in pop order,
    /// up to the `k`-th: their count and the last one's priority and packed
    /// key (`None` without a live key).
    pub(crate) fn kth_in_phase(&self, phase: usize, k: usize) -> Option<(usize, P, K::Packed)> {
        if phase >= self.buckets.len() || k == 0 {
            return None;
        }
        let bucket = &self.buckets[phase];
        debug_assert!(bucket.heap || bucket.ids.is_empty());
        let mut count = 0;
        let mut last = None;
        for id in HeapWalk::<K, P, W>::new(&bucket.ids, &self.slots, &self.priorities) {
            let slot = self.slot(id);
            if slot.weight.is_none() {
                continue;
            }
            count += 1;
            last = Some(id);
            if count == k {
                break;
            }
        }
        let slot = self.slot(last?);
        Some((
            count,
            self.priorities.get(slot.priority).clone(),
            slot.key.clone(),
        ))
    }

    /// After [`Self::enter_phase`]: the first `k` live keys of `phase` in
    /// pop order with their priorities, and whether there were `k` of them.
    pub(crate) fn top_in_phase(&self, phase: usize, k: usize) -> (Vec<(K, P)>, bool) {
        let mut out = Vec::new();
        if phase >= self.buckets.len() || k == 0 {
            return (out, false);
        }
        let bucket = &self.buckets[phase];
        debug_assert!(bucket.heap || bucket.ids.is_empty());
        for id in HeapWalk::<K, P, W>::new(&bucket.ids, &self.slots, &self.priorities) {
            let slot = self.slot(id);
            if slot.weight.is_none() {
                continue;
            }
            out.push((
                K::unpack(&slot.key),
                self.priorities.get(slot.priority).clone(),
            ));
            if out.len() == k {
                return (out, true);
            }
        }
        (out, false)
    }

    /// Pop every live key of `phase` at or above `(priority, packed)`, in
    /// pop order, with its packed key (after [`Self::enter_phase`]).
    pub(crate) fn pop_at_or_above(
        &mut self,
        phase: usize,
        priority: &P,
        packed: &K::Packed,
    ) -> Vec<(Scheduled<K, P>, K::Packed, W)> {
        let mut out = Vec::new();
        if phase >= self.buckets.len() {
            return out;
        }
        loop {
            let Some(&top) = self.buckets[phase].ids.first() else {
                break;
            };
            let slot = self.slot(top);
            if slot.weight.is_some()
                && self
                    .priorities
                    .get(slot.priority)
                    .cmp(priority)
                    .then_with(|| K::cmp_packed(&slot.key, packed))
                    == Ordering::Less
            {
                break;
            }
            // Remove the top entry, exactly as `pop_in_phase` does.
            let id = {
                let Self {
                    slots,
                    priorities,
                    buckets,
                    ..
                } = self;
                let bucket = &mut buckets[phase];
                let last = bucket.ids.len() - 1;
                bucket.ids.swap(0, last);
                let id = bucket.ids.pop().expect("nonempty bucket");
                sift_down(&mut bucket.ids, 0, &|&a, &b| {
                    Self::cmp_ids(slots, priorities, a, b)
                });
                id
            };
            self.unindex(id);
            let slot = self.slots[id as usize].take().expect("live slot");
            self.free.push(id);
            let Some(weight) = slot.weight else {
                self.priorities.release(&self.hasher, slot.priority);
                continue;
            };
            let priority = self.priorities.release_value(&self.hasher, slot.priority);
            self.live -= 1;
            out.push((
                Scheduled {
                    phase: Reverse(phase),
                    priority,
                    key: K::unpack(&slot.key),
                },
                slot.key,
                weight,
            ));
        }
        out
    }

    /// Drop the entries left in the bucket of `phase` once it has no live
    /// key (tombstones; as the sequential pops discard them).
    pub(crate) fn drain_phase(&mut self, phase: usize) {
        if phase >= self.buckets.len() {
            return;
        }
        for id in std::mem::take(&mut self.buckets[phase].ids) {
            let slot = self.slot(id);
            debug_assert!(slot.weight.is_none(), "a live key in a drained phase");
            if slot.weight.is_some() {
                // Never: kept scheduled (the phase-end check reports it).
                self.buckets[phase].ids.push(id);
                continue;
            }
            self.unindex(id);
            if let Some(slot) = self.slots[id as usize].take() {
                self.priorities.release(&self.hasher, slot.priority);
            }
            self.free.push(id);
        }
    }

    /// [`Frontier::child_packed_ref`] on this shard; also returns the slot id
    /// of an admitted key. memlow2: the key is unpacked only for a vacant
    /// slot (the caller holds it packed).
    pub(crate) fn shard_child<E>(
        &mut self,
        hash: u64,
        packed: &K::Packed,
        f: impl FnOnce(Child<'_, K, P, W>) -> Result<ChildAction<P, W>, E>,
    ) -> Result<(Option<W>, Option<u32>), E> {
        debug_assert_eq!(hash, self.hash(packed));
        let found = self.find(hash, packed);
        let current = self.current;
        if let Some(id) = found
            && let Some(slot) = self.slots[id as usize].as_mut()
            && let Some(weight) = slot.weight.as_mut()
        {
            let later = slot.phase as usize > current;
            let action = f(Child::Occupied {
                phase: slot.phase as usize,
                priority: self.priorities.get(slot.priority),
                weight,
            })?;
            return Ok(match action {
                ChildAction::Remove => {
                    if later {
                        self.later_cancels += 1;
                    }
                    let slot = self.slots[id as usize].as_mut().expect("live slot");
                    self.live -= 1;
                    (slot.weight.take(), None)
                }
                _ => {
                    if later {
                        self.later_merges += 1;
                    }
                    (None, None)
                }
            });
        }
        let key = K::unpack(packed);
        if let ChildAction::Insert(pending) = f(Child::Vacant(&key))? {
            return Ok((None, Some(self.insert(hash, packed.clone(), pending))));
        }
        Ok((None, None))
    }

    /// Admit a key that is not pending (see [`Frontier::insert`]).
    pub(crate) fn shard_insert(&mut self, hash: u64, packed: K::Packed, pending: Pending<P, W>) {
        self.insert(hash, packed, pending);
    }

    /// The weight of a live slot by its id.
    pub(crate) fn weight_at_mut(&mut self, id: u32) -> Option<&mut W> {
        if id as usize >= self.slots.len() {
            return None;
        }
        self.slots[id as usize].as_mut()?.weight.as_mut()
    }
}
