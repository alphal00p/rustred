//! M5 R0 WP0 path census probe: one p reduction of one benchmark cell, lowered
//! exactly as vakint lowers it (`express_scalar_product`), with the opt-in
//! path census of the p engine (`rustred::propagator::path_census`).
//!
//! usage: p_path_census <p-library dir> <fixture json> <cell> <tops|all> <threads> <arith> <out dir>
//!
//! Environment:
//!   P_CENSUS=off            no census (plain closure inspector): the reference run of "census on and
//!                           off give byte-identical values"
//!   P_CENSUS_KEYS=1         keep every stepped Apply key (apply_keys.tsv, presentations.json): orbit counts
//!   P_CENSUS_MAX_KEYS=N     stop once N keys were popped (sizing)
//!   P_CENSUS_FORWARD_ONLY=1 stop at the end of the forward pass (the inspector errs at the last phase
//!                           boundary, before the modular replay): DAG sizing at about half the cost
//!   P_ORBIT_CANON=on|off    orbit canonicalisation of Apply and Route keys (M5 R0 A2; unset: the library default)
//!   P_ORBIT_CANON_ROUTES=off  canonicalise Apply keys only
//!   P_ORBIT_REP=min         the least exact image represents an orbit (default: the greatest)
//!   P_CENSUS_WARMUP=1       run the request once without census first (per-process setup warm), then measure
//!   R0_LINES=a-b            keep only inputs whose support has a..=b lines
//!   R0_NUMERATOR, R0_POWERS override the cell's numerator and top powers
//!   P_RSS_LIMIT_GB=x        run the request inside a Symbolica ResourceBudget with that RSS ceiling (as vakint)
//!   P_STEP_CACHE=mem|<dir>  give the request(s) an Ordered step cache: `mem` an empty in-memory cache
//!                           (populated by the cold request, replayed by a P_WARM request, as vakint's
//!                           warm-same), `<dir>` a cache directory (e.g. a shipped one), read-only unless
//!                           P_STEP_CACHE_POPULATE=1; statistics in step_cache.json
//!   RUSTRED_FWD_PROFILE=1|2 (feature `fwd-profile`) the built-in phase timer: fwd_profile.json (cold) and
//!                           fwd_profile_warm.json (P_WARM); 2 also times every allocator call
//!
//! Writes into <out dir>: inputs.tsv, phases.jsonl, preduction.txt (rustred.p-reduction.canonical.v1,
//! the T-VAL golden format, `p_path_census/canonical.rs`), summary.json, and with the census on:
//! steps.tsv, order.tsv, owners.tsv, inflow.tsv, inflow_profile.tsv, certificate.json, and when kept
//! apply_keys.tsv and presentations.json.
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

use rustred::algebra::{Coefficient, CoefficientContext};
use rustred::family::IntegralKey;
use rustred::propagator::error::PError;
use rustred::propagator::library::{PInspector, PLibrary, PReductionRequest, PUncoveredPolicy};
use rustred::propagator::path_census::{PPathCensus, PPathCensusOptions};
use rustred::propagator::presentation::{AffineSlotForm, Slot};
use rustred::propagator::{OwnerClassId, PresentationId};
use rustred::reduction::{
    ModularCommon, OrderedPhaseBoundary, OrderedPhaseEvent, OrderedSchedulerOptions,
    OrderedWeightArithmetic, PolynomialOptions, ReductionLimits, SampledOptions,
};
use rustred_app::propagator::{PLibraryOptions, PLibrarySource, load_p_library};
use symbolica::prelude::Rational;

#[path = "p_path_census/canonical.rs"]
mod canonical;

// rr-prof: with the opt-in `mimalloc` feature of rustred-app, the probe uses
// mimalloc as its global allocator (and, through the crate's `override`
// feature, as the process C malloc), as the `rustred` binary does (N3).
// On by default since M5 batch 2; `alloc-count` replaces it.
#[cfg(all(
    feature = "mimalloc",
    not(feature = "alloc-count"),
    not(feature = "fwd-profile")
))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// fwd-profile: mimalloc with the phase timer's allocator hooks (counts at
// level 1, counts and time at level 2; nothing while the timer is stopped).
#[cfg(all(
    feature = "mimalloc",
    feature = "fwd-profile",
    not(feature = "alloc-count")
))]
mod prof_alloc {
    use rustred::prof;
    use std::alloc::{GlobalAlloc, Layout};
    pub struct Profiled;
    // SAFETY: forwards every call to mimalloc unchanged; the hooks never allocate.
    unsafe impl GlobalAlloc for Profiled {
        #[inline]
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            prof::alloc_event(0, layout.size());
            let entered = prof::alloc_enter();
            let p = unsafe { mimalloc::MiMalloc.alloc(layout) };
            prof::alloc_exit(entered);
            p
        }
        #[inline]
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            prof::alloc_event(0, layout.size());
            let entered = prof::alloc_enter();
            let p = unsafe { mimalloc::MiMalloc.alloc_zeroed(layout) };
            prof::alloc_exit(entered);
            p
        }
        #[inline]
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            prof::alloc_event(1, 0);
            let entered = prof::alloc_enter();
            unsafe { mimalloc::MiMalloc.dealloc(ptr, layout) };
            prof::alloc_exit(entered);
        }
        #[inline]
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            prof::alloc_event(2, new_size);
            let entered = prof::alloc_enter();
            let p = unsafe { mimalloc::MiMalloc.realloc(ptr, layout, new_size) };
            prof::alloc_exit(entered);
            p
        }
    }
    #[global_allocator]
    static GLOBAL: Profiled = Profiled;
}

// rr-frontier: with the opt-in `alloc-count` feature, the probe counts its
// Rust heap allocations over the system allocator (alloc_count.json).
#[cfg(feature = "alloc-count")]
mod alloc_count {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    pub static ALLOCS: AtomicU64 = AtomicU64::new(0);
    pub static REALLOCS: AtomicU64 = AtomicU64::new(0);
    pub static BYTES: AtomicU64 = AtomicU64::new(0);
    pub struct Counting;
    // SAFETY: forwards every call to the system allocator unchanged.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            ALLOCS.fetch_add(1, Relaxed);
            BYTES.fetch_add(layout.size() as u64, Relaxed);
            #[cfg(feature = "alloc-sites")]
            super::alloc_sites::sample(0, layout.size());
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            ALLOCS.fetch_add(1, Relaxed);
            BYTES.fetch_add(layout.size() as u64, Relaxed);
            #[cfg(feature = "alloc-sites")]
            super::alloc_sites::sample(0, layout.size());
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            REALLOCS.fetch_add(1, Relaxed);
            BYTES.fetch_add(new_size as u64, Relaxed);
            #[cfg(feature = "alloc-sites")]
            super::alloc_sites::sample(1, new_size);
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }
    #[global_allocator]
    static GLOBAL: Counting = Counting;
    pub fn snapshot() -> serde_json::Value {
        serde_json::json!({
            "allocs": ALLOCS.load(Relaxed),
            "reallocs": REALLOCS.load(Relaxed),
            "bytes": BYTES.load(Relaxed),
        })
    }
}

// rr-alloc: with the opt-in `alloc-sites` feature (implies `alloc-count`),
// every allocation/reallocation inside the reduce call is sampled with
// probability 1/P_ALLOC_SAMPLE (default 97, per-thread xorshift) and its
// return addresses (libgcc `_Unwind_Backtrace`, at most 96 frames) are
// aggregated; alloc_sites.tsv (count, bytes, kind, PIE-relative addresses)
// and maps.txt are written at the end for offline symbolisation
// (addr2line -i -f -C). Diagnostics only: never in a production binary.
#[cfg(feature = "alloc-sites")]
mod alloc_sites {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::ffi::{c_int, c_void};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

    const DEPTH: usize = 96;
    pub static ENABLED: AtomicBool = AtomicBool::new(false);
    pub static PERIOD: AtomicU64 = AtomicU64::new(97);
    type Stack = (u8, Vec<usize>);
    static TABLE: Mutex<Option<HashMap<Stack, (u64, u64)>>> = Mutex::new(None);
    thread_local! {
        static BUSY: Cell<bool> = const { Cell::new(false) };
        static RNG: Cell<u64> = const { Cell::new(0) };
    }
    #[repr(C)]
    struct UnwindContext {
        _private: [u8; 0],
    }
    type TraceFn = extern "C" fn(*mut UnwindContext, *mut c_void) -> c_int;
    unsafe extern "C" {
        fn _Unwind_Backtrace(trace: TraceFn, arg: *mut c_void) -> c_int;
        fn _Unwind_GetIP(context: *mut UnwindContext) -> usize;
    }
    struct Frames {
        ips: [usize; DEPTH],
        len: usize,
    }
    extern "C" fn push(context: *mut UnwindContext, arg: *mut c_void) -> c_int {
        // SAFETY: arg is the &mut Frames passed below; context is valid during the callback.
        let frames = unsafe { &mut *(arg as *mut Frames) };
        let ip = unsafe { _Unwind_GetIP(context) };
        if ip == 0 || frames.len == DEPTH {
            return 5;
        }
        frames.ips[frames.len] = ip;
        frames.len += 1;
        0
    }
    #[inline]
    pub fn sample(kind: u8, bytes: usize) {
        if !ENABLED.load(Relaxed) {
            return;
        }
        let take = RNG.with(|rng| {
            let mut x = rng.get();
            if x == 0 {
                x = 0x9E37_79B9_7F4A_7C15 ^ (rng as *const _ as u64);
            }
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            rng.set(x);
            x % PERIOD.load(Relaxed) == 0
        });
        if !take || BUSY.with(|b| b.replace(true)) {
            return;
        }
        let mut frames = Frames {
            ips: [0; DEPTH],
            len: 0,
        };
        // SAFETY: plain libgcc unwinder call with a callback that only writes into `frames`.
        unsafe { _Unwind_Backtrace(push, &mut frames as *mut Frames as *mut c_void) };
        {
            let key = (kind, frames.ips[..frames.len].to_vec());
            let mut table = TABLE.lock().unwrap();
            let entry = table
                .get_or_insert_with(HashMap::new)
                .entry(key)
                .or_insert((0, 0));
            entry.0 += 1;
            entry.1 += bytes as u64;
        }
        BUSY.with(|b| b.set(false));
    }
    pub fn dump(out: &std::path::Path) {
        ENABLED.store(false, Relaxed);
        BUSY.with(|b| b.set(true));
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let exe = std::fs::read_link("/proc/self/exe").unwrap();
        let exe = exe.to_string_lossy().to_string();
        let base = maps
            .lines()
            .find(|l| l.ends_with(&exe))
            .map(|l| usize::from_str_radix(l.split('-').next().unwrap(), 16).unwrap())
            .unwrap_or(0);
        std::fs::write(out.join("maps.txt"), &maps).unwrap();
        let table = TABLE.lock().unwrap().take().unwrap_or_default();
        let mut text = format!(
            "# period {} exe {exe} base {base:#x}\n",
            PERIOD.load(Relaxed)
        );
        for ((kind, ips), (count, bytes)) in table {
            let ips: Vec<String> = ips
                .iter()
                .map(|&ip| format!("{:x}", ip.wrapping_sub(base).wrapping_sub(1)))
                .collect();
            text.push_str(&format!("{count}\t{bytes}\t{kind}\t{}\n", ips.join(",")));
        }
        std::fs::write(out.join("alloc_sites.tsv"), text).unwrap();
    }
}

type Input = (PresentationId, IntegralKey, Coefficient);

const TOP_NAMES: [&str; 32] = [
    "P1L", "P2L", "P3L_LA", "P3L_BE", "P3L_NO", "P3L_FA", "P3L_BU", "P3L_O1", "P4L_LA4", "P4L_J1",
    "P4L_J2", "P4L_J4", "P4L_J5", "P4L_J6", "P4L_J11", "P4L_HAHA", "P4L_NO1", "P4L_NO2", "P4L_NO3",
    "P4L_FA4", "P4L_BU4", "P4L_BE4", "P4L_NONO", "P4L_O4", "P4L_LA", "P4L_BE", "P4L_NO", "P4L_FA",
    "P4L_BU", "P4L_O1", "P4L_ZZ", "P4L_X",
];

fn rows(dot: (usize, usize), loops: usize) -> (Vec<i64>, Vec<i64>) {
    let unit = |index: usize| {
        let mut row = vec![0; loops + 1];
        row[index] = 1;
        row
    };
    (unit(dot.0), unit(dot.1))
}

struct Cell {
    loops: usize,
    tops: Vec<(String, Vec<i64>)>,
    dots: Vec<(usize, usize)>,
}

fn cell(fixture: &serde_json::Value, name: &str, filter: &str) -> Cell {
    let cell = fixture["cells"]
        .as_array()
        .unwrap()
        .iter()
        .find(|cell| cell["name"] == name)
        .unwrap_or_else(|| panic!("cell {name}"));
    let loops = cell["loops"].as_u64().unwrap() as usize;
    let wanted: Vec<&str> = filter.split(',').collect();
    let tops = cell["tops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|top| {
            (
                top["family"].as_str().unwrap().to_owned(),
                top["powers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| p.as_i64().unwrap())
                    .collect(),
            )
        })
        .filter(|(family, _): &(String, Vec<i64>)| {
            filter == "all" || wanted.contains(&family.as_str())
        })
        .collect::<Vec<_>>();
    assert!(!tops.is_empty(), "no top of {name} matches {filter}");
    let numerator = std::env::var("R0_NUMERATOR")
        .unwrap_or_else(|_| cell["numerator"].as_str().unwrap().to_owned());
    let mut dots = Vec::new();
    if numerator != "1" {
        for factor in numerator.split('*') {
            let inner = factor.trim_start_matches("dot(").trim_end_matches(')');
            let (a, b) = inner.split_once("),").unwrap();
            let index = |text: &str| -> usize {
                text.trim_start_matches("k(")
                    .trim_end_matches(')')
                    .parse()
                    .unwrap()
            };
            let a = index(a);
            let b = if b.starts_with("p(") {
                loops + 1
            } else {
                index(b)
            };
            dots.push((a - 1, b - 1));
        }
    }
    let tops = match std::env::var("R0_POWERS") {
        Ok(text) => {
            let powers: Vec<i64> = text.split(',').map(|p| p.trim().parse().unwrap()).collect();
            tops.into_iter()
                .map(|(family, _)| (family, powers.clone()))
                .collect()
        }
        Err(_) => tops,
    };
    Cell { loops, tops, dots }
}

fn multiply(
    polynomial: &BTreeMap<Vec<u32>, Rational>,
    form: &AffineSlotForm,
) -> BTreeMap<Vec<u32>, Rational> {
    let mut product = BTreeMap::<Vec<u32>, Rational>::new();
    let mut add = |monomial: Vec<u32>, value: Rational| {
        let entry = product.entry(monomial).or_insert_with(Rational::zero);
        *entry += &value;
    };
    for (monomial, coefficient) in polynomial {
        if !form.constant.is_zero() {
            add(monomial.clone(), coefficient * &form.constant);
        }
        for (slot, value) in &form.terms {
            let mut shifted = monomial.clone();
            shifted[usize::from(*slot)] += 1;
            add(shifted, coefficient * value);
        }
    }
    product.retain(|_, value| !value.is_zero());
    product
}

fn coefficient(context: &CoefficientContext, value: &Rational) -> Coefficient {
    let n = i64::try_from(value.numerator_ref().clone()).unwrap();
    let d = i64::try_from(value.denominator_ref().clone()).unwrap();
    context
        .try_div(
            &context.integer(n),
            &context.integer(d),
            ReductionLimits::default().exact_algebra,
        )
        .unwrap()
}

/// vakint's lowering of `numerator * top(powers)`, summed over the tops.
fn inputs(library: &PLibrary, cell: &Cell) -> Vec<Input> {
    let mut lowered = BTreeMap::<(PresentationId, Vec<i64>), Rational>::new();
    for (family, powers) in &cell.tops {
        let top = library
            .top_presentation(family)
            .unwrap_or_else(|| panic!("top {family}"));
        let presentation = library.presentation(top);
        let arity = presentation.slots.len();
        let mut product = BTreeMap::from([(vec![0u32; arity], Rational::one())]);
        for &dot in &cell.dots {
            let (a, b) = rows(dot, cell.loops);
            let form = presentation.express_scalar_product(&a, &b).unwrap();
            product = multiply(&product, &form);
        }
        for (monomial, value) in product {
            let key: Vec<i64> = (0..arity)
                .map(|slot| {
                    powers.get(slot).copied().unwrap_or(0).max(0) - i64::from(monomial[slot])
                })
                .collect();
            *lowered.entry((top, key)).or_insert_with(Rational::zero) += &value;
        }
    }
    let context = library.coefficient_context();
    lowered
        .into_iter()
        .filter(|(_, value)| !value.is_zero())
        .map(|((top, key), value)| {
            (
                top,
                IntegralKey::try_new(key).unwrap(),
                coefficient(context, &value),
            )
        })
        .collect()
}

fn arithmetic(name: &str, threads: usize) -> OrderedWeightArithmetic {
    let common = ModularCommon {
        threads,
        ..ModularCommon::default()
    };
    match name {
        "exact" => OrderedWeightArithmetic::Exact,
        "modular_polynomial" => {
            OrderedWeightArithmetic::ModularPolynomial(common, PolynomialOptions::default())
        }
        "modular_sampled" => {
            OrderedWeightArithmetic::ModularSampled(common, SampledOptions::default())
        }
        other => panic!("arithmetic {other}"),
    }
}

/// CPU seconds (user + system) of this process so far (/proc/self/stat):
/// with floating foreign load on a shared CPU, the 1-thread comparison
/// that wall time cannot give (M5 batch 2).
fn cpu_seconds() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .map_or(Vec::new(), |(_, rest)| rest.split_whitespace().collect());
    let ticks = |i: usize| {
        fields
            .get(i)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    (ticks(11) + ticks(12)) / 100.0
}

fn rss() -> (u64, u64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find(|line| line.starts_with(name))
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<u64>().ok())
            .unwrap_or(0)
    };
    (field("VmRSS:"), field("VmHWM:"))
}

/// The inspector of this probe: phases.jsonl (time, RSS, progress), the census
/// when it is on, and the forward-only stop.
struct Probe {
    census: Option<PPathCensus>,
    phases: std::fs::File,
    started: Instant,
    last_phase: usize,
    forward_only: bool,
}

impl PInspector for Probe {
    fn inspect(&mut self, event: &OrderedPhaseEvent<'_>) -> Result<(), PError> {
        let now = self.started.elapsed().as_secs_f64();
        let (vmrss, vmhwm) = rss();
        let p = &event.progress;
        let boundary = match event.boundary {
            OrderedPhaseBoundary::Started => "started",
            OrderedPhaseBoundary::Finished => "finished",
        };
        writeln!(
            self.phases,
            "{{\"boundary\":\"{boundary}\",\"phase\":{},\"kind\":\"{:?}\",\"support\":{},\"t\":{now:.3},\"vmrss_kb\":{vmrss},\"vmhwm_kb\":{vmhwm},\"processed\":{},\"frontier\":{},\"peak_frontier\":{},\"terminal_keys\":{},\"emitted\":{},\"merged\":{},\"cancelled\":{},\"hits\":{},\"misses\":{}}}",
            event.phase,
            event.descriptor.kind,
            event.descriptor.support.map_or(-1, |s| s as i64),
            p.processed_keys,
            p.frontier_keys,
            p.peak_frontier_keys,
            p.terminal_keys,
            p.emitted_terms,
            p.merged_terms,
            p.cancelled_terms,
            p.step_cache_hits,
            p.step_cache_misses,
        )
        .unwrap();
        self.phases.flush().unwrap();
        eprintln!(
            "[census] {now:9.2}s phase {:2} {boundary:8} processed {:>10} frontier {:>9} rss {:.2} GB",
            event.phase,
            p.processed_keys,
            p.frontier_keys,
            vmrss as f64 / 1048576.0
        );
        if self.forward_only
            && event.boundary == OrderedPhaseBoundary::Finished
            && event.phase == self.last_phase
        {
            return Err(PError::Unsupported(
                "forward-only census: stopped before the replay".to_owned(),
            ));
        }
        Ok(())
    }

    fn path_census(&mut self) -> Option<&mut PPathCensus> {
        self.census.as_mut()
    }
}

fn tsv(path: PathBuf) -> std::io::BufWriter<std::fs::File> {
    std::io::BufWriter::new(std::fs::File::create(path).unwrap())
}

fn main() {
    let t_main = Instant::now();
    let args: Vec<String> = std::env::args().collect();
    assert!(
        args.len() >= 8,
        "usage: p_path_census <p-library dir> <fixture json> <cell> <tops|all> <threads> <arith> <out dir>"
    );
    let library_dir = PathBuf::from(&args[1]);
    let fixture: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&args[2]).unwrap()).unwrap();
    let cell_name = args[3].as_str();
    let filter = args[4].as_str();
    let threads: usize = args[5].parse().unwrap();
    let arith = args[6].as_str();
    let out = PathBuf::from(&args[7]);
    let flag = |name: &str| std::env::var(name).is_ok_and(|v| v == "1");
    let census_on = std::env::var("P_CENSUS").map_or(true, |v| v != "off");
    let keep_keys = flag("P_CENSUS_KEYS");
    let forward_only = flag("P_CENSUS_FORWARD_ONLY");
    let max_keys = std::env::var("P_CENSUS_MAX_KEYS")
        .ok()
        .map(|v| v.parse::<u64>().unwrap());
    std::fs::create_dir_all(&out).unwrap();
    let t_load = Instant::now();
    let library = load_p_library(
        PLibrarySource::Directory(library_dir.clone()),
        &PLibraryOptions {
            verify_descent: false,
        },
    )
    .unwrap();
    let load_seconds = t_load.elapsed().as_secs_f64();
    let load_cpu_seconds = cpu_seconds();
    #[cfg(feature = "alloc-count")]
    let alloc_after_load = alloc_count::snapshot();
    let (_, load_vmhwm) = rss();
    let orbit_canon = match std::env::var("P_ORBIT_CANON").as_deref() {
        Ok("off") => false,
        Ok("on") => true,
        _ => library.orbit_canonicalization(),
    };
    library.set_orbit_canonicalization(orbit_canon);
    let route_canon = std::env::var("P_ORBIT_CANON_ROUTES").map_or(true, |v| v != "off");
    library.set_route_canonicalization(route_canon);
    let prefer_high = std::env::var("P_ORBIT_REP").as_deref() != Ok("min");
    library.set_orbit_prefer_high(prefer_high);
    let cell = cell(&fixture, cell_name, filter);
    let mut inputs = inputs(&library, &cell);
    if let Ok(range) = std::env::var("R0_LINES") {
        let (lo, hi) = range
            .split_once('-')
            .unwrap_or((range.as_str(), range.as_str()));
        let (lo, hi): (u32, u32) = (lo.parse().unwrap(), hi.parse().unwrap());
        inputs.retain(|(presentation, key, _)| {
            let p = library.presentation(*presentation);
            let lines = key
                .powers()
                .iter()
                .zip(&p.slots)
                .filter(|(power, slot)| **power > 0 && matches!(slot, Slot::Line(_)))
                .count() as u32;
            (lo..=hi).contains(&lines)
        });
    }
    eprintln!(
        "[census] load {load_seconds:.2} s; {cell_name} tops {:?}; {} inputs; census {census_on}; orbit canonicalisation {orbit_canon}",
        cell.tops,
        inputs.len()
    );

    let presentations = library.presentations();
    let lines_mask: Vec<u64> = presentations
        .iter()
        .map(|p| {
            p.slots
                .iter()
                .enumerate()
                .filter(|(_, slot)| matches!(slot, Slot::Line(_)))
                .fold(0u64, |mask, (slot, _)| mask | 1 << slot)
        })
        .collect();
    let mut names: HashMap<u32, String> = HashMap::new();
    for name in TOP_NAMES {
        if let Some(id) = library.top_presentation(name) {
            names.insert(id.0, name.to_owned());
        }
    }
    {
        let mut census: BTreeMap<(u32, u32, i64, i64), usize> = BTreeMap::new();
        for (presentation, key, _) in &inputs {
            let mask = lines_mask[presentation.0 as usize];
            let powers = key.powers();
            let lines = powers
                .iter()
                .enumerate()
                .filter(|&(s, &p)| p > 0 && mask >> s & 1 == 1)
                .count() as u32;
            let dots: i64 = powers.iter().filter(|&&p| p > 1).map(|&p| p - 1).sum();
            let rank: i64 = powers.iter().filter(|&&p| p < 0).map(|&p| -p).sum();
            *census
                .entry((presentation.0, lines, dots, rank))
                .or_default() += 1;
        }
        let mut file = tsv(out.join("inputs.tsv"));
        writeln!(file, "presentation\tname\tlines\tdots\trank\tinputs").unwrap();
        for ((presentation, lines, dots, rank), count) in census {
            let name = names.get(&presentation).cloned().unwrap_or_default();
            writeln!(
                file,
                "{presentation}\t{name}\t{lines}\t{dots}\t{rank}\t{count}"
            )
            .unwrap();
        }
    }

    let options = PPathCensusOptions {
        keep_apply_keys: keep_keys,
        max_keys,
    };
    let mut probe = Probe {
        census: census_on.then(|| PPathCensus::new(options)),
        phases: std::fs::File::create(out.join("phases.jsonl")).unwrap(),
        started: Instant::now(),
        last_phase: 0,
        forward_only,
    };
    // The last phase index: 2 * max_lines + 1 (PhasePlan), max_lines over the presentations.
    let max_lines = lines_mask
        .iter()
        .map(|m| m.count_ones() as usize)
        .max()
        .unwrap_or(0);
    probe.last_phase = 2 * max_lines + 1;
    // P_CENSUS_WARMUP=1: one plain request first (no inspector, no step cache), so the measured request
    // finds the per-process setup (compiled routes, orbit groups) done, as in a long-lived vakint process.
    let warmup_seconds = (std::env::var("P_CENSUS_WARMUP").as_deref() == Ok("1")).then(|| {
        let t_warm = Instant::now();
        library
            .reduce(PReductionRequest {
                inputs: inputs.clone(),
                arithmetic: arithmetic(arith, threads),
                scheduler: OrderedSchedulerOptions::with_threads(threads),
                step_cache: None,
                uncovered: PUncoveredPolicy::Reject,
                onto_masters: true,
                limits: ReductionLimits::default(),
                inspector: None,
            })
            .unwrap();
        let seconds = t_warm.elapsed().as_secs_f64();
        eprintln!("[census] warm-up request {seconds:.2} s");
        seconds
    });
    // P_RSS_LIMIT_GB=x (rr-prof): run the request inside a Symbolica
    // ResourceBudget with that process-RSS ceiling, as vakint does with
    // VAKINT_TEST_P4L_CASE_RSS_GB: measures the cost of the cooperative RSS
    // checks. Unset = no budget (unchanged).
    let rss_budget = std::env::var("P_RSS_LIMIT_GB").ok().map(|gb| {
        let gb: f64 = gb.parse().expect("P_RSS_LIMIT_GB");
        symbolica::utils::resources::ResourceBudget::new(
            symbolica::utils::resources::ResourceLimits {
                max_process_rss_bytes: Some((gb * 1e9) as u64),
                ..Default::default()
            },
        )
    });
    #[cfg(feature = "alloc-sites")]
    {
        if let Ok(period) = std::env::var("P_ALLOC_SAMPLE") {
            alloc_sites::PERIOD.store(
                period.parse().unwrap(),
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        alloc_sites::ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // P_STEP_CACHE=mem|<dir>: an Ordered step cache for the request(s).
    let step_cache = std::env::var("P_STEP_CACHE").ok().map(|spec| {
        let binding = library.step_cache_binding().expect("step cache binding");
        let options = rustred::reduction::OrderedStepCacheOptions {
            populate: spec == "mem" || flag("P_STEP_CACHE_POPULATE"),
            ..Default::default()
        };
        if spec == "mem" {
            rustred::reduction::OrderedStepCache::in_memory(binding, options)
        } else {
            // memint1 (batch 4, review note L-N10): a refused cache (another
            // program's binding) stops with its message, exit 2, not a panic.
            rustred::reduction::OrderedStepCache::open(&spec, binding, options).unwrap_or_else(
                |refused| {
                    eprintln!("p_path_census: P_STEP_CACHE={spec}: {refused}");
                    std::process::exit(2);
                },
            )
        }
    });
    let step_cache_stats = |label: &str| {
        if let Some(cache) = &step_cache {
            let s = cache.statistics();
            let mut v = serde_json::json!({"after": label, "records": s.records, "hits": s.hits,
                "misses": s.misses, "inserts": s.inserts, "skipped_inserts": s.skipped_inserts,
                "resident_bytes": s.resident_bytes, "load_seconds": s.load_seconds,
                "loaded_shards": s.loaded_shards, "rejected_shards": s.rejected_shards});
            // P_STEP_CACHE_MEASURE=1: the resident shards' heap measured on the allocator (diagnostic)
            if flag("P_STEP_CACHE_MEASURE") {
                let rss_before = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
                let (estimated, measured) = cache.measure_resident_bytes();
                v["measured"] = serde_json::json!({"estimated_bytes": estimated, "measured_bytes": measured,
                    "ratio": measured as f64 / estimated.max(1) as f64, "statm": rss_before.trim()});
            }
            v
        } else {
            serde_json::Value::Null
        }
    };
    // RUSTRED_FWD_PROFILE=1|2 (feature fwd-profile): the built-in phase timer.
    #[cfg(feature = "fwd-profile")]
    let fwd_profile: Option<u8> = std::env::var("RUSTRED_FWD_PROFILE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&v| v > 0);
    #[cfg(feature = "fwd-profile")]
    if let Some(level) = fwd_profile {
        rustred::prof::start(level);
        rustred::prof::reset();
    }
    #[cfg(feature = "fwd-profile")]
    let fwd_write = |name: &str, seconds: f64, cpu: f64, extra: serde_json::Value| {
        if fwd_profile.is_some() {
            let mut report = rustred::prof::report();
            report["reduce_seconds"] = seconds.into();
            report["reduce_cpu_seconds"] = cpu.into();
            report["threads"] = threads.into();
            report["step_cache"] = extra;
            std::fs::write(
                out.join(name),
                serde_json::to_string_pretty(&report).unwrap(),
            )
            .unwrap();
            rustred::prof::reset();
        }
    };
    let t_reduce = Instant::now();
    let cpu_before_reduce = cpu_seconds();
    #[cfg(feature = "fwd-profile")]
    let root = rustred::prof::Scope::enter(rustred::prof::Cat::Root);
    let request = PReductionRequest {
        inputs: inputs.clone(),
        arithmetic: arithmetic(arith, threads),
        scheduler: OrderedSchedulerOptions::with_threads(threads),
        step_cache: step_cache.clone(),
        uncovered: PUncoveredPolicy::Reject,
        onto_masters: true,
        limits: ReductionLimits::default(),
        inspector: Some(&mut probe),
    };
    let result = match &rss_budget {
        Some(budget) => budget.run(|| library.reduce(request)),
        None => library.reduce(request),
    };
    #[cfg(feature = "fwd-profile")]
    drop(root);
    let reduce_seconds = t_reduce.elapsed().as_secs_f64();
    let reduce_cpu_seconds = cpu_seconds() - cpu_before_reduce;
    #[cfg(feature = "fwd-profile")]
    fwd_write(
        "fwd_profile.json",
        reduce_seconds,
        reduce_cpu_seconds,
        step_cache_stats("cold"),
    );
    let cold_cache_stats = step_cache_stats("cold");
    #[cfg(feature = "alloc-sites")]
    alloc_sites::dump(&out);
    #[cfg(feature = "alloc-count")]
    let alloc_after_reduce = alloc_count::snapshot();
    let (vmrss, vmhwm) = rss();
    // P_WARM=1 (M5 1L-3L): the same request again in this process, without
    // inspector or census, after the cold one prepared routes and owner
    // programs: the warm time of a long-lived process (vakint).
    let mut warm_cpu_seconds = None;
    let warm_seconds = flag("P_WARM").then(|| {
        let t_warm = Instant::now();
        let cpu_before_warm = cpu_seconds();
        #[cfg(feature = "fwd-profile")]
        let root = rustred::prof::Scope::enter(rustred::prof::Cat::Root);
        let warm = library.reduce(PReductionRequest {
            inputs: inputs.clone(),
            arithmetic: arithmetic(arith, threads),
            scheduler: OrderedSchedulerOptions::with_threads(threads),
            step_cache: step_cache.clone(),
            uncovered: PUncoveredPolicy::Reject,
            onto_masters: true,
            limits: ReductionLimits::default(),
            inspector: None,
        });
        #[cfg(feature = "fwd-profile")]
        drop(root);
        let seconds = t_warm.elapsed().as_secs_f64();
        warm_cpu_seconds = Some(cpu_seconds() - cpu_before_warm);
        #[cfg(feature = "fwd-profile")]
        fwd_write(
            "fwd_profile_warm.json",
            seconds,
            warm_cpu_seconds.unwrap_or(0.0),
            step_cache_stats("warm"),
        );
        if let (Ok(cold), Ok(warm)) = (&result, &warm) {
            assert_eq!(
                canonical::canonical_text(cold),
                canonical::canonical_text(warm),
                "the warm request gives another reduction"
            );
        }
        seconds
    });
    let (status, terms, progress) = match &result {
        Ok(reduction) => {
            std::fs::write(
                out.join("preduction.txt"),
                canonical::canonical_text(reduction),
            )
            .unwrap();
            (
                "ok".to_owned(),
                reduction.terms.len(),
                Some(reduction.statistics.progress),
            )
        }
        Err(error) => (format!("stopped: {error}"), 0, None),
    };
    eprintln!(
        "[census] reduce {reduce_seconds:.2} s, {status}, peak RSS {:.2} GB",
        vmhwm as f64 / 1048576.0
    );

    if step_cache.is_some() {
        std::fs::write(
            out.join("step_cache.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "cold": cold_cache_stats, "end": step_cache_stats("end"),
            }))
            .unwrap(),
        )
        .unwrap();
    }
    let mut summary = serde_json::json!({
        "cell": cell_name, "tops": filter, "threads": threads, "arithmetic": arith, "inputs": inputs.len(),
        "census": census_on, "orbit_canonicalization": orbit_canon, "orbit_prefer_high": prefer_high, "route_canonicalization": route_canon, "keep_apply_keys": keep_keys, "forward_only": forward_only, "max_keys": max_keys,
        "status": status, "terms": terms, "load_seconds": load_seconds, "reduce_seconds": reduce_seconds, "warmup_seconds": warmup_seconds,
        "vmrss_kb": vmrss, "vmhwm_kb": vmhwm, "schema": canonical::CANONICAL_SCHEMA,
        "load_vmhwm_kb": load_vmhwm, "warm_seconds": warm_seconds,
        "process_seconds": t_main.elapsed().as_secs_f64(),
        "reduce_cpu_seconds": reduce_cpu_seconds, "warm_cpu_seconds": warm_cpu_seconds,
        "process_cpu_seconds": cpu_seconds(), "load_cpu_seconds": load_cpu_seconds,
        "program_budget": library.program_budget().map(|budget| {
            let stats = budget.stats();
            serde_json::json!({"limit_gb": stats.limit_bytes as f64 / 1e9,
                "peak_resident_gb": stats.peak_resident_bytes as f64 / 1e9,
                "builds": stats.builds, "rebuilds": stats.rebuilds, "evictions": stats.evictions,
                "build_seconds": stats.build_seconds_millis as f64 / 1e3})
        }),
    });
    if let Some(p) = progress {
        summary["processed"] = p.processed_keys.into();
        summary["peak_frontier"] = p.peak_frontier_keys.into();
        summary["emitted"] = p.emitted_terms.into();
        summary["merged"] = p.merged_terms.into();
        summary["cancelled"] = p.cancelled_terms.into();
        summary["terminal_keys"] = p.terminal_keys.into();
    }
    if let Some(census) = &probe.census {
        let certificate = census.certificate();
        let total = census
            .steps
            .values()
            .fold((0u64, 0u64, 0u64, 0u64), |acc, a| {
                (
                    acc.0 + a.steps,
                    acc.1 + a.edges(),
                    acc.2 + a.nanos,
                    acc.3 + a.ch_zero,
                )
            });
        summary["steps"] = total.0.into();
        summary["edges"] = total.1.into();
        summary["step_seconds"] = (total.2 as f64 / 1e9).into();
        summary["edges_into_zero_sectors"] = total.3.into();
        summary["popped"] = census.popped.into();
        summary["distinct"] = census.distinct().into();
        summary["repeats"] = census.repeats.into();
        summary["owners_used"] = census.owners.len().into();
        summary["order_runs"] = census.order.len().into();
        summary["t_bfs"] = certificate.holds().into();
        let certificate_json = serde_json::json!({
            "holds": certificate.holds(), "popped": certificate.popped, "distinct": certificate.distinct,
            "repeats": certificate.repeats, "phase_regressions": certificate.phase_regressions,
            "split_owner_phases": certificate.split_owner_phases, "apply_phases": certificate.apply_phases,
            "earlier_phase_children": certificate.earlier_phase_children,
            "foreign_same_phase_children": certificate.foreign_same_phase_children,
            "cache_hits": certificate.cache_hits,
            "fold": "off: SeriesParallelStep::with_fold is only called from tests (src never sets it)",
            "check_descent": status == "ok" || forward_only,
        });
        std::fs::write(
            out.join("certificate.json"),
            serde_json::to_string_pretty(&certificate_json).unwrap(),
        )
        .unwrap();
        let lane = |class: u64| {
            census
                .owners
                .get(&class)
                .map_or(String::new(), |o| o.lane.clone())
        };
        let owner_presentation =
            |class: u64| census.owners.get(&class).map_or(0, |o| o.presentation);
        // rule_hits.tsv (M5 artefact v2, spec item 8): per Custom owner, chart,
        // rule position (application order) and phase, the steps that applied it.
        let mut file = tsv(out.join("rule_hits.tsv"));
        writeln!(file, "class\tpresentation\tchart\trule\tphase\thits").unwrap();
        for ((class, chart, rule, phase), hits) in &census.rule_hits {
            writeln!(
                file,
                "{class:016x}\t{}\t{chart:#x}\t{rule}\t{phase}\t{hits}",
                owner_presentation(*class)
            )
            .unwrap();
        }
        drop(file);
        summary["rule_hits"] = census.rule_hits.values().sum::<u64>().into();
        // scheme_rule_hits.tsv (scheme-certs): per Scheme owner, rule (stored position and name;
        // `fallback` = the Custom fallback closure) and phase, the steps that applied it.
        let mut scheme_names: BTreeMap<u64, (String, Vec<String>)> = BTreeMap::new();
        for owner in library.owners() {
            if owner.spec.lane == rustred::propagator::lane::OwnerLane::Scheme
                && let Ok(step) =
                    rustred::propagator::scheme::SchemeStep::from_owner(&library, &owner.spec)
            {
                let template = step.template();
                scheme_names.insert(
                    owner.spec.class.0,
                    (
                        template.name().to_owned(),
                        template.rules().iter().map(|r| r.name.clone()).collect(),
                    ),
                );
            }
        }
        let mut file = tsv(out.join("scheme_rule_hits.tsv"));
        writeln!(file, "class\tscheme\tposition\trule\tphase\thits").unwrap();
        for ((class, position, phase), hits) in &census.scheme_rule_hits {
            let (scheme, rules) = scheme_names
                .get(class)
                .map_or(("?", &[][..]), |(s, r)| (s.as_str(), r.as_slice()));
            let rule = if *position == u32::MAX {
                "fallback"
            } else {
                rules.get(*position as usize).map_or("?", String::as_str)
            };
            writeln!(
                file,
                "{class:016x}\t{scheme}\t{position}\t{rule}\t{phase}\t{hits}"
            )
            .unwrap();
        }
        drop(file);
        summary["scheme_rule_hits"] = census.scheme_rule_hits.values().sum::<u64>().into();
        // steps.tsv: the rustred-path columns, then the census additions.
        let mut file = tsv(out.join("steps.tsv"));
        writeln!(file, "kind\tid\tpresentation\tname\tlane\tphase\tlines\tdots\trank\tsteps\tstep_ms\tch_same\tch_apply\tch_route\tterminals\tch_max\tcoeff_terms\tcoeff_terms_max\tempty\tch_zero\tch_same_phase\tch_foreign_same_phase\tch_earlier_phase").unwrap();
        for ((phase, kind, id, lines, dots, rank), a) in &census.steps {
            let (presentation, lane) = if *kind == 0 {
                (*id as u32, "Route".to_owned())
            } else {
                (owner_presentation(*id), lane(*id))
            };
            writeln!(
                file,
                "{}\t{id:016x}\t{presentation}\t{}\t{lane}\t{phase}\t{lines}\t{dots}\t{rank}\t{}\t{:.3}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                if *kind == 0 { "R" } else { "A" },
                names.get(&presentation).cloned().unwrap_or_default(),
                a.steps, a.nanos as f64 / 1e6, a.ch_same, a.ch_apply, a.ch_route, a.terminals, a.ch_max, a.coeff_terms,
                a.coeff_terms_max, a.empty, a.ch_zero, a.ch_same_phase, a.ch_foreign_same_phase, a.ch_earlier_phase
            )
            .unwrap();
        }
        let mut file = tsv(out.join("order.tsv"));
        writeln!(file, "seq\tphase\tkind\tid\tpresentation\tlane\tcount").unwrap();
        for (seq, (phase, kind, id, count)) in census.order.iter().enumerate() {
            let (presentation, lane) = if *kind == 0 {
                (*id as u32, "Route".to_owned())
            } else {
                (owner_presentation(*id), lane(*id))
            };
            writeln!(
                file,
                "{seq}\t{phase}\t{}\t{id:016x}\t{presentation}\t{lane}\t{count}",
                if *kind == 0 { "R" } else { "A" }
            )
            .unwrap();
        }
        let mut file = tsv(out.join("owners.tsv"));
        writeln!(
            file,
            "class\tlane\tpresentation\tname\tt\tnode_rank\tloops\tlines\tkind\tsupport"
        )
        .unwrap();
        for (class, o) in &census.owners {
            let p = &presentations[o.presentation as usize];
            let support = library
                .census()
                .classes
                .get(&OwnerClassId(*class))
                .map_or(0, |r| r.owner.1);
            writeln!(
                file,
                "{class:016x}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:?}\t{support:#x}",
                o.lane,
                o.presentation,
                names.get(&o.presentation).cloned().unwrap_or_default(),
                o.t,
                o.rank,
                p.loops,
                lines_mask[o.presentation as usize].count_ones(),
                p.kind
            )
            .unwrap();
        }
        let mut file = tsv(out.join("inflow.tsv"));
        writeln!(file, "phase\tkind\tid\tpresentation\tlane\tinflow\tlater").unwrap();
        for (phase, inflow) in &census.inflow {
            let later = census.later.get(phase).copied().unwrap_or(0);
            for ((kind, id), n) in inflow {
                let (presentation, lane) = if *kind == 0 {
                    (*id as u32, "Route".to_owned())
                } else {
                    let o = library.census().classes.get(&OwnerClassId(*id));
                    let lane = library
                        .owner(OwnerClassId(*id))
                        .map_or(String::new(), |o| format!("{:?}", o.spec.lane));
                    (o.map_or(0, |o| o.owner.0.0), lane)
                };
                writeln!(
                    file,
                    "{phase}\t{}\t{id:016x}\t{presentation}\t{lane}\t{n}\t{later}",
                    if *kind == 0 { "R" } else { "A" }
                )
                .unwrap();
            }
        }
        let mut file = tsv(out.join("inflow_profile.tsv"));
        writeln!(file, "phase\tlines\tdots\trank\tinflow").unwrap();
        for (phase, profile) in &census.inflow_profile {
            for ((lines, dots, rank), n) in profile {
                writeln!(file, "{phase}\t{lines}\t{dots}\t{rank}\t{n}").unwrap();
            }
        }
        let mut file = tsv(out.join("census_phases.tsv"));
        writeln!(file, "phase\tboundary\tseconds\tprocessed\tfrontier\tpeak_frontier\temitted\tmerged\tcancelled").unwrap();
        for ph in &census.phases {
            let p = &ph.progress;
            writeln!(
                file,
                "{}\t{}\t{:.3}\t{}\t{}\t{}\t{}\t{}\t{}",
                ph.phase,
                if ph.started { "started" } else { "finished" },
                ph.seconds,
                p.processed_keys,
                p.frontier_keys,
                p.peak_frontier_keys,
                p.emitted_terms,
                p.merged_terms,
                p.cancelled_terms
            )
            .unwrap();
        }
        // routes.tsv (M5 maps): per routed sector and numerator part of the key,
        // the keys routed, the transport terms and the step time.
        let mut file = tsv(out.join("routes.tsv"));
        writeln!(
            file,
            "presentation\tsupport\tclass\tnumerator\tkeys\tterms\tstep_ms"
        )
        .unwrap();
        for ((presentation, support), numerators) in &census.routes {
            let class = match library
                .census()
                .sectors
                .get(&(PresentationId(*presentation), *support))
            {
                Some(rustred::propagator::census::PSectorFate::Owner { class, .. }) => {
                    format!("{:016x}", class.0)
                }
                _ => String::new(),
            };
            for (numerator, a) in numerators {
                let numerator: Vec<String> = numerator.iter().map(i64::to_string).collect();
                writeln!(
                    file,
                    "{presentation}\t{support:#x}\t{class}\t{}\t{}\t{}\t{:.3}",
                    numerator.join(","),
                    a.keys,
                    a.terms,
                    a.nanos as f64 / 1e6
                )
                .unwrap();
            }
        }
        if std::env::var("P_CENSUS_SLOTS").is_ok_and(|v| v == "1") {
            // Slots of every presentation of the library (M5 maps).
            let all: Vec<serde_json::Value> = presentations
                .iter()
                .map(|p| {
                    let slots: Vec<serde_json::Value> = p
                        .slots
                        .iter()
                        .map(|slot| match slot {
                            Slot::Line(line) => {
                                serde_json::json!({"line": line.momentum, "eps": line.eps_units})
                            }
                            Slot::Isp(isp) => serde_json::json!({"isp": [isp.left, isp.right]}),
                        })
                        .collect();
                    serde_json::json!({
                        "id": p.id.0, "loops": p.loops, "kind": format!("{:?}", p.kind),
                        "name": names.get(&p.id.0).cloned().unwrap_or_default(), "slots": slots,
                    })
                })
                .collect();
            std::fs::write(out.join("slots.json"), serde_json::to_string(&all).unwrap()).unwrap();
        }
        if keep_keys {
            let mut file = tsv(out.join("apply_keys.tsv"));
            writeln!(file, "class\tview").unwrap();
            for (class, view) in &census.apply_keys {
                let view: Vec<String> = view.iter().map(i64::to_string).collect();
                writeln!(file, "{class:016x}\t{}", view.join(",")).unwrap();
            }
            // Slots of every owner presentation, for the orbit counts.
            let mut owners = Vec::new();
            for (class, o) in &census.owners {
                let p = &presentations[o.presentation as usize];
                let support = library
                    .census()
                    .classes
                    .get(&OwnerClassId(*class))
                    .map_or(0, |r| r.owner.1);
                let slots: Vec<serde_json::Value> = p
                    .slots
                    .iter()
                    .map(|slot| match slot {
                        Slot::Line(line) => {
                            serde_json::json!({"line": line.momentum, "eps": line.eps_units})
                        }
                        Slot::Isp(isp) => serde_json::json!({"isp": [isp.left, isp.right]}),
                    })
                    .collect();
                owners.push(serde_json::json!({
                    "class": format!("{class:016x}"), "lane": o.lane, "presentation": o.presentation,
                    "loops": p.loops, "support": support, "t": o.t, "slots": slots,
                }));
            }
            std::fs::write(
                out.join("presentations.json"),
                serde_json::to_string(&owners).unwrap(),
            )
            .unwrap();
        }
    }
    std::fs::write(
        out.join("summary.json"),
        serde_json::to_string_pretty(&summary).unwrap(),
    )
    .unwrap();
    #[cfg(feature = "alloc-count")]
    std::fs::write(
        out.join("alloc_count.json"),
        serde_json::json!({"after_load": alloc_after_load, "after_reduce": alloc_after_reduce, "end": alloc_count::snapshot()})
            .to_string(),
    )
    .unwrap();
    println!("{summary}");
}
