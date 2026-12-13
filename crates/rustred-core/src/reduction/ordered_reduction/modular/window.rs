//! memlow2 (A): the windowed coefficient table of the sampled replay.
//!
//! The sampled replay used to evaluate EVERY polynomial coefficient of the
//! trace at every point of a batch before its op loop (`polynomials × width`
//! values, plus an inverse table of the same size while filling). A
//! polynomial is needed only between its first and its last use, and few are
//! live at once (p55: at most 562,841 of 5,409,583, 40,239 at the slot peak).
//! The [`Window`] plan, made once per trace by one pass over the ops, gives
//! every polynomial a row of a much smaller table; a batch evaluates the
//! polynomials in chunks of [`CHUNK`] (one batched inversion each) at the first
//! use of the chunk, in first-use order, into their rows, and a row is reused
//! once its polynomial has had its last use.
//!
//! Every polynomial is still evaluated exactly once per batch, from the same
//! reduced integers by the same Horner scheme, and divided by the field
//! inverse of its denominator: the same field elements as the full table
//! (the inverse of a nonzero element does not depend on how the inversion is
//! batched; a zero denominator leaves the value 0 and marks the point bad in
//! both). The replay defers its Cancel verdicts to the end of the batch,
//! because a point can now become bad after a Cancel has read it
//! (`replay.rs`).
use std::cmp::Reverse;
use std::collections::BinaryHeap;

use super::{OpTag, Trace};

/// Polynomials evaluated together, with one batched field inversion: a
/// chunk's rows are live from the first use of its first member, so a larger
/// chunk adds up to `CHUNK` rows to the table; a smaller one adds inversions
/// (one per chunk and batch, ~1 µs each).
pub(super) const CHUNK: usize = 256;

const NONE: u64 = u64::MAX;

/// The row of every polynomial in the batch value tables, and the order in
/// which a batch evaluates them.
pub(super) struct Window {
    /// Row of every polynomial (`u32::MAX`: no op references it).
    rows: Vec<u32>,
    /// Polynomials in evaluation order (by first use, the referenced ones
    /// first), when that order is not `0, 1, 2, ...` (the recorder numbers
    /// polynomials at their first use, so it normally is).
    order: Option<Vec<u32>>,
    /// The position of every polynomial in `order` (with `order`).
    position: Option<Vec<u32>>,
    /// Polynomials referenced by an op: a prefix of the order.
    referenced: usize,
    /// Rows of a batch value table.
    row_count: usize,
    /// Ops and polynomial references of the trace the plan was made for
    /// (checked by every replay: the plan must never be stale).
    ops: usize,
    references: u64,
}

impl Window {
    /// Plan the rows of `trace`'s polynomials (one pass over its ops).
    pub(super) fn plan(trace: &Trace) -> Self {
        let count = trace.polynomials.len();
        let mut first = vec![NONE; count];
        let mut last = vec![NONE; count];
        let mut references = 0u64;
        for (index, op) in trace.ops.iter().enumerate() {
            if matches!(op.tag(), OpTag::Pop | OpTag::Cancel | OpTag::TermCancel)
                || op.coefficient().is_constant()
            {
                continue;
            }
            let polynomial = op.coefficient().index();
            if first[polynomial] == NONE {
                first[polynomial] = index as u64;
            }
            last[polynomial] = index as u64;
            references += 1;
        }
        let referenced = first.iter().filter(|&&f| f != NONE).count();
        // Identity order: the referenced polynomials are 0..referenced, in
        // increasing first use.
        let identity = first[..referenced].windows(2).all(|pair| pair[0] < pair[1])
            && first[..referenced].iter().all(|&f| f != NONE);
        let order: Option<Vec<u32>> = (!identity).then(|| {
            let mut order: Vec<u32> = (0..count as u32).collect();
            // Referenced by first use, then the others by index.
            order.sort_unstable_by_key(|&p| (first[p as usize], p));
            order
        });
        let at = |k: usize| order.as_ref().map_or(k, |order| order[k] as usize);
        let mut rows = vec![u32::MAX; count];
        let mut ends: BinaryHeap<Reverse<(u64, u32)>> = BinaryHeap::new();
        let mut free: Vec<u32> = Vec::new();
        let mut row_count = 0u32;
        for start in (0..referenced).step_by(CHUNK) {
            // The chunk is evaluated at its first member's first use, BEFORE
            // that op runs; a row whose polynomial was last used before then
            // is free (an op references one coefficient, so no polynomial of
            // an earlier chunk has its last use at that very op).
            let begins = first[at(start)];
            while let Some(&Reverse((end, row))) = ends.peek()
                && end < begins
            {
                ends.pop();
                free.push(row);
            }
            for k in start..(start + CHUNK).min(referenced) {
                let polynomial = at(k);
                let row = free.pop().unwrap_or_else(|| {
                    row_count += 1;
                    row_count - 1
                });
                rows[polynomial] = row;
                ends.push(Reverse((last[polynomial], row)));
            }
        }
        let position = order.as_ref().map(|order| {
            let mut position = vec![0u32; count];
            for (k, &p) in order.iter().enumerate() {
                position[p as usize] = k as u32;
            }
            position
        });
        Self {
            rows,
            order,
            position,
            referenced,
            row_count: row_count as usize,
            ops: trace.ops.len(),
            references,
        }
    }

    /// Rows of a batch value table.
    pub(super) fn row_count(&self) -> usize {
        self.row_count
    }

    /// Polynomials referenced by an op.
    pub(super) fn referenced(&self) -> usize {
        self.referenced
    }

    /// The polynomial at `position` of the evaluation order.
    #[inline]
    pub(super) fn polynomial(&self, position: usize) -> usize {
        self.order
            .as_ref()
            .map_or(position, |order| order[position] as usize)
    }

    /// The position of `polynomial` in the evaluation order.
    #[inline(always)]
    pub(super) fn position(&self, polynomial: usize) -> usize {
        self.position
            .as_ref()
            .map_or(polynomial, |position| position[polynomial] as usize)
    }

    /// The row of a referenced `polynomial`.
    #[inline(always)]
    pub(super) fn row(&self, polynomial: usize) -> usize {
        self.rows[polynomial] as usize
    }

    /// The plan was made for a trace of `ops` ops (the replay also checks the
    /// polynomial references it met against [`Window::references`]).
    pub(super) fn ops(&self) -> usize {
        self.ops
    }

    pub(super) fn references(&self) -> u64 {
        self.references
    }

    /// replay-io-simd-u32, Option D: the plan of `trace`, read from the
    /// window cache `<dir>/window.bin` of a kept (resume) trace when
    /// `RUSTRED_RESUME_WINDOW_CACHE=1` and the cache is valid, else planned
    /// (and then written there). Returns the plan and where it came from.
    ///
    /// The contract is fail-closed toward the plan, never toward the run: a
    /// cache is used only when its own BLAKE3 (the last 32 bytes) matches,
    /// its format, `CHUNK`, op count, polynomial count and the trace digest
    /// it was made for (the saved state's digest of `ops.bin`) all equal the
    /// trace's, and its fields are consistent (rows below the row count,
    /// order and position inverse permutations); anything else (missing,
    /// short, altered, another trace's) is logged and planned afresh, which
    /// is always correct (the plan is a function of the ops and the
    /// polynomial count). A cache that cannot be written is logged and
    /// skipped. The replay's own checks (op count at its start, polynomial
    /// references at its end) stay.
    pub(super) fn plan_cached(trace: &Trace) -> (Self, &'static str) {
        let Some((dir, digest)) = trace.ops.cache_binding() else {
            return (Self::plan(trace), "planned");
        };
        if !cache_enabled() {
            return (Self::plan(trace), "planned");
        }
        let path = dir.join(CACHE_FILE);
        let count = trace.polynomials.len();
        match std::fs::read(&path) {
            Ok(bytes) => match Self::decode(&bytes, trace.ops.len(), count, &digest) {
                Ok(window) => return (window, "read from the window cache"),
                Err(why) => eprintln!(
                    "rustred replay: window cache {} not used ({why}); planning afresh",
                    path.display()
                ),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!(
                "rustred replay: window cache {} unreadable ({e}); planning afresh",
                path.display()
            ),
        }
        let window = Self::plan(trace);
        if let Err(e) = write_atomically(&path, &window.encode(&digest)) {
            eprintln!(
                "rustred replay: window cache {} not written ({e}); the run continues without it",
                path.display()
            );
            (window, "planned")
        } else {
            (window, "planned and cached")
        }
    }

    /// Option D: the cache bytes (little-endian; see `plan_cached`).
    pub(super) fn encode(&self, digest: &[u8; 32]) -> Vec<u8> {
        let count = self.rows.len();
        let mut out = Vec::with_capacity(CACHE_MAGIC.len() + 80 + 12 * count);
        out.extend_from_slice(CACHE_MAGIC);
        out.extend_from_slice(&(CHUNK as u64).to_le_bytes());
        out.extend_from_slice(&(self.ops as u64).to_le_bytes());
        out.extend_from_slice(&(count as u64).to_le_bytes());
        out.extend_from_slice(&self.references.to_le_bytes());
        out.extend_from_slice(&(self.referenced as u64).to_le_bytes());
        out.extend_from_slice(&(self.row_count as u64).to_le_bytes());
        out.push(u8::from(self.order.is_some()));
        out.extend_from_slice(digest);
        let mut words = |values: &[u32]| {
            for value in values {
                out.extend_from_slice(&value.to_le_bytes());
            }
        };
        words(&self.rows);
        if let (Some(order), Some(position)) = (&self.order, &self.position) {
            words(order);
            words(position);
        }
        let own = blake3::hash(&out);
        out.extend_from_slice(own.as_bytes());
        out
    }

    /// Option D: the plan in `bytes`, if they are a valid cache of the trace
    /// with `ops` ops, `count` polynomials and `digest`.
    pub(super) fn decode(
        bytes: &[u8],
        ops: usize,
        count: usize,
        digest: &[u8; 32],
    ) -> Result<Self, String> {
        let header = CACHE_MAGIC.len() + 6 * 8 + 1 + 32;
        if bytes.len() < header + 32 {
            return Err(format!("{} bytes, shorter than a header", bytes.len()));
        }
        let (body, own) = bytes.split_at(bytes.len() - 32);
        if blake3::hash(body).as_bytes() != own {
            return Err("its BLAKE3 does not match its content".into());
        }
        if &body[..CACHE_MAGIC.len()] != CACHE_MAGIC {
            return Err("another format".into());
        }
        let mut at = CACHE_MAGIC.len();
        let mut word = || {
            let value = u64::from_le_bytes(body[at..at + 8].try_into().expect("8 bytes"));
            at += 8;
            value
        };
        let (chunk, cached_ops, cached_count) = (word(), word(), word());
        let (references, referenced, row_count) = (word(), word(), word());
        let ordered = body[at];
        at += 1;
        let bound: &[u8; 32] = body[at..at + 32].try_into().expect("32 bytes");
        at += 32;
        if chunk != CHUNK as u64 {
            return Err(format!("made with chunks of {chunk}, not {CHUNK}"));
        }
        if cached_ops != ops as u64 || cached_count != count as u64 {
            return Err(format!(
                "made for {cached_ops} ops and {cached_count} polynomials, the trace has {ops} and {count}"
            ));
        }
        if bound != digest {
            return Err("made for another trace (digest)".into());
        }
        let arrays = if ordered == 1 { 3 } else { 1 };
        if ordered > 1 || body.len() - at != arrays * 4 * count {
            return Err(format!("{} bytes of rows for {count} polynomials", body.len() - at));
        }
        let mut read = |n: usize| -> Vec<u32> {
            let values = body[at..at + 4 * n]
                .chunks_exact(4)
                .map(|w| u32::from_le_bytes(w.try_into().expect("4 bytes")))
                .collect();
            at += 4 * n;
            values
        };
        let rows = read(count);
        let (order, position) = if ordered == 1 {
            (Some(read(count)), Some(read(count)))
        } else {
            (None, None)
        };
        let referenced = usize::try_from(referenced).map_err(|_| "referenced overflows")?;
        let row_count = usize::try_from(row_count).map_err(|_| "row count overflows")?;
        if referenced > count || row_count > referenced {
            return Err(format!(
                "{row_count} rows for {referenced} referenced of {count} polynomials"
            ));
        }
        // consistency: referenced rows below the row count, the others
        // unassigned, order and position inverse permutations
        let at_position = |k: usize| order.as_ref().map_or(k, |o| o[k] as usize);
        for k in 0..count {
            let polynomial = at_position(k);
            if polynomial >= count {
                return Err("an order entry beyond the polynomials".into());
            }
            let row = rows[polynomial];
            if (k < referenced) != (row != u32::MAX) || (row != u32::MAX && row as usize >= row_count)
            {
                return Err(format!("row {row} of polynomial {polynomial} is inconsistent"));
            }
            if let Some(position) = &position
                && position[polynomial] as usize != k
            {
                return Err("order and position are not inverse".into());
            }
        }
        Ok(Self {
            rows,
            order,
            position,
            referenced,
            row_count,
            ops,
            references,
        })
    }

    /// Tests: every field equal.
    #[cfg(test)]
    pub(super) fn same_as(&self, other: &Self) -> bool {
        self.rows == other.rows
            && self.order == other.order
            && self.position == other.position
            && self.referenced == other.referenced
            && self.row_count == other.row_count
            && self.ops == other.ops
            && self.references == other.references
    }
}

/// Option D: the cache file beside `state.bin` (removed with the request,
/// `resume::remove_request`).
pub(crate) const CACHE_FILE: &str = "window.bin";

/// Option D: format line of the cache (24 bytes).
const CACHE_MAGIC: &[u8; 24] = b"rustred.window-cache.v1\n";

/// `RUSTRED_RESUME_WINDOW_CACHE=1` (checked in `switches.rs`; off by default).
fn cache_enabled() -> bool {
    #[cfg(test)]
    if let Some(on) = CACHE_TEST.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("RUSTRED_RESUME_WINDOW_CACHE").as_deref().map(str::trim),
            Ok("1" | "on" | "true")
        )
    })
}

#[cfg(test)]
thread_local! {
    /// Tests: the cache switch of this thread (replaces the variable).
    pub(super) static CACHE_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Write `bytes` to `path` through a temporary file in the same directory,
/// synced, then renamed over it.
fn write_atomically(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("bin.tmp-{}", std::process::id()));
    let result = (|| {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use symbolica::prelude::Integer;

    use super::super::field::DenseRational;
    use super::super::{CONSTANT_FLAG, CoefRef, Op};
    use super::*;

    fn polynomial(index: u32) -> CoefRef {
        CoefRef(index)
    }

    fn trace(ops: Vec<Op>, polynomials: usize) -> Trace {
        Trace {
            ops: ops.into(),
            constants: vec![(Integer::one(), Integer::one())],
            polynomials: (0..polynomials)
                .map(|_| DenseRational {
                    numerator: vec![Integer::one()],
                    denominator: vec![Integer::from(-1i64), Integer::one()],
                })
                .collect::<Vec<_>>()
                .into(),
            slots: 1,
            terminal_slots: 1,
            phase_starts: vec![],
            window: Default::default(),
        }
    }

    /// No two polynomials whose live ranges (chunk start to last use)
    /// overlap share a row; rows are reused once free.
    #[test]
    fn rows_of_overlapping_polynomials_differ_and_free_rows_are_reused() {
        // 3 * CHUNK polynomials, each used twice: at 2k and at 2k + CHUNK + 1
        // (about CHUNK / 2 live at once), in first-use order.
        let n = 3 * CHUNK;
        let mut ops = vec![
            Op::new(OpTag::Init, 0, CoefRef(CONSTANT_FLAG)),
            Op::new(OpTag::Pop, 0, CoefRef(CONSTANT_FLAG)),
        ];
        let mut uses: Vec<(usize, u32)> = vec![];
        for k in 0..n {
            uses.push((2 * k, k as u32));
            uses.push((2 * k + CHUNK + 1, k as u32));
        }
        uses.sort();
        for (_, p) in &uses {
            ops.push(Op::new(OpTag::Add, 0, polynomial(*p)));
        }
        let trace = trace(ops.clone(), n);
        let window = Window::plan(&trace);
        assert!(window.order.is_none(), "first-use order is the identity");
        assert_eq!(window.referenced(), n);
        assert_eq!(window.references(), 2 * n as u64);
        // live ranges [chunk start, last use] in op indices
        let mut first = vec![usize::MAX; n];
        let mut last = vec![0; n];
        for (index, op) in ops.iter().enumerate().skip(2) {
            let p = op.coefficient().index();
            first[p] = first[p].min(index);
            last[p] = index;
        }
        let start = |p: usize| first[p - p % CHUNK];
        for a in 0..n {
            for b in a + 1..n {
                let overlap = start(a) <= last[b] && start(b) <= last[a];
                if overlap {
                    assert_ne!(window.row(a), window.row(b), "{a} {b}");
                }
            }
        }
        assert!(
            window.row_count() < n,
            "rows are reused: {}",
            window.row_count()
        );
        assert!(window.row_count() >= CHUNK);
    }

    /// Polynomials first used out of index order and unreferenced ones get
    /// an explicit order: referenced by first use, then the rest.
    #[test]
    fn an_order_other_than_the_numbering_is_kept() {
        let ops = vec![
            Op::new(OpTag::Init, 0, CoefRef(CONSTANT_FLAG)),
            Op::new(OpTag::Pop, 0, CoefRef(CONSTANT_FLAG)),
            Op::new(OpTag::Add, 0, polynomial(2)),
            Op::new(OpTag::Add, 0, polynomial(0)),
            Op::new(OpTag::TermAdd, 0, polynomial(2)),
        ];
        let window = Window::plan(&trace(ops, 4));
        assert_eq!(window.referenced(), 2);
        assert_eq!(
            (0..4).map(|k| window.polynomial(k)).collect::<Vec<_>>(),
            [2, 0, 1, 3]
        );
        assert_eq!(window.position(1), 2);
        assert_eq!(window.row_count(), 2);
    }

    /// Ops over `count` polynomials: first uses in index order (`shuffled`
    /// false) or out of it, several chunks, the last tenth unreferenced.
    fn program(count: usize, shuffled: bool) -> Vec<Op> {
        let mut ops = vec![
            Op::new(OpTag::Init, 0, CoefRef(CONSTANT_FLAG)),
            Op::new(OpTag::Pop, 0, CoefRef(CONSTANT_FLAG)),
        ];
        let referenced = count - count / 10;
        for step in 0..3 * referenced {
            let k = step / 3;
            let index = if shuffled { (k * 7919) % referenced } else { k };
            ops.push(Op::new(OpTag::Add, 0, polynomial(index as u32)));
            if step % 5 == 0 {
                ops.push(Op::new(OpTag::TermAdd, 0, polynomial((index / 2) as u32)));
            }
        }
        ops
    }

    /// replay-io-simd-u32 Option D: a cache decodes to the plan it was made
    /// from (with and without an explicit order); any other trace (digest,
    /// op count, polynomial count), any flipped byte, a cut, and contents
    /// made inconsistent under a recomputed BLAKE3 are refused.
    #[test]
    fn a_window_cache_round_trips_and_refuses_every_alteration() {
        for shuffled in [false, true] {
            let count = 3 * CHUNK + 41;
            let trace = trace(program(count, shuffled), count);
            let window = Window::plan(&trace);
            assert_eq!(window.order.is_some(), shuffled);
            let ops = trace.ops.len();
            let digest = [7u8; 32];
            let bytes = window.encode(&digest);
            let decoded = Window::decode(&bytes, ops, count, &digest).expect("a valid cache");
            assert!(decoded.same_as(&window));
            let mut other = digest;
            other[31] ^= 1;
            assert!(Window::decode(&bytes, ops, count, &other).is_err());
            assert!(Window::decode(&bytes, ops + 1, count, &digest).is_err());
            assert!(Window::decode(&bytes, ops, count - 1, &digest).is_err());
            for at in 0..bytes.len() {
                let mut flipped = bytes.clone();
                flipped[at] ^= 0x01;
                assert!(
                    Window::decode(&flipped, ops, count, &digest).is_err(),
                    "byte {at} flipped"
                );
            }
            for cut in [0, 1, bytes.len() / 2, bytes.len() - 1] {
                assert!(Window::decode(&bytes[..cut], ops, count, &digest).is_err(), "cut {cut}");
            }
            // inconsistent contents with a recomputed footer: a row beyond
            // the row count; (ordered) an order that is not the position's
            // inverse
            let reseal = |mut body: Vec<u8>| {
                body.truncate(body.len() - 32);
                let own = blake3::hash(&body);
                body.extend_from_slice(own.as_bytes());
                body
            };
            let rows_at = CACHE_MAGIC.len() + 6 * 8 + 1 + 32;
            let mut bad = bytes.clone();
            bad[rows_at..rows_at + 4].copy_from_slice(&(window.row_count() as u32).to_le_bytes());
            assert!(Window::decode(&reseal(bad), ops, count, &digest).is_err());
            if shuffled {
                let order_at = rows_at + 4 * count;
                let mut bad = bytes.clone();
                bad.copy_within(order_at..order_at + 4, order_at + 4);
                assert!(Window::decode(&reseal(bad), ops, count, &digest).is_err());
            }
        }
    }

    /// Option D: `plan_cached` on a kept (resume) trace plans and writes
    /// `window.bin`, then reads the same plan from it; an altered cache is
    /// logged and replaced by a fresh plan; off (the default) it neither
    /// reads nor writes; a trace that is not kept never caches.
    #[test]
    fn plan_cached_writes_reads_and_replaces_the_window_cache() {
        use super::super::spill::Spill;
        let root = std::env::temp_dir().join(format!("rustred-window-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let count = 2 * CHUNK + 9;
        let ops = program(count, true);
        let mut spill = Spill::at(&root, None).unwrap();
        let mut buffer = ops.clone();
        spill.flush(&mut buffer).unwrap();
        let mut rest = Vec::new();
        let store = spill.finish(&mut rest).unwrap();
        let mut kept = trace(Vec::new(), count);
        kept.ops = store;
        let fresh = Window::plan(&kept);
        let path = root.join(CACHE_FILE);
        CACHE_TEST.with(|on| on.set(Some(false)));
        let (window, source) = Window::plan_cached(&kept);
        assert_eq!(source, "planned");
        assert!(window.same_as(&fresh) && !path.exists());
        CACHE_TEST.with(|on| on.set(Some(true)));
        let (window, source) = Window::plan_cached(&kept);
        assert_eq!(source, "planned and cached");
        assert!(window.same_as(&fresh) && path.exists());
        let (window, source) = Window::plan_cached(&kept);
        assert_eq!(source, "read from the window cache");
        assert!(window.same_as(&fresh));
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[100] ^= 0x40;
        std::fs::write(&path, &bytes).unwrap();
        let (window, source) = Window::plan_cached(&kept);
        assert_eq!(source, "planned and cached");
        assert!(window.same_as(&fresh));
        assert_eq!(Window::plan_cached(&kept).1, "read from the window cache");
        let memory = trace(ops, count);
        assert_eq!(Window::plan_cached(&memory).1, "planned");
        CACHE_TEST.with(|on| on.set(None));
        drop(kept);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
