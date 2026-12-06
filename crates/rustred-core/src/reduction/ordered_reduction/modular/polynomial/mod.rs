//! Image source of `ModularPolynomial`: replays of the recorded trace whose
//! weights are rational functions in `Z_p(d)`, carried for several primes
//! (lanes) at once.
//!
//! The recording pass is the one of `ModularSampled` (`ModularRecorder`): the
//! scheduler and the adapters' checked steps run exactly once, and their
//! weight-independent program is the trace. Each replay job evaluates that
//! program for `lanes` primes with one weight representation:
//!
//! - `factorized` (default): partial fractions over the request's factor
//!   basis of step-coefficient denominators (`fraction.rs`); sums are
//!   coefficient-wise, so merging needs no common denominator and no gcd;
//! - `dense`: one reduced numerator/denominator pair per lane, normalized by
//!   a gcd after every operation (`dense.rs`, a reference).
//!
//! A job yields, for every lane, the reduced image of every output terminal;
//! the shared driver (`lift.rs`) lifts them over Q. A prime that is bad for
//! the basis or divides a coefficient denominator (`basis.rs`) is unusable.
//! Every recorded erasure is checked to be exactly zero in every lane: a
//! nonzero lane proves the recorded zero decision wrong and fails the request.
//! An unlucky prime (a terminal whose numerator or denominator degree drops,
//! or which acquires a common factor, modulo `p`) only changes the degrees
//! of its image and is outvoted by the driver's signature majority.
//!
//! Images depend only on their prime, never on the other lanes of a job, on
//! the grouping of primes into jobs or on the thread count.
mod basis;
mod dense;
mod fraction;
mod lane;
mod parallel;

use std::sync::Arc;
use std::time::Instant;

use symbolica::utils::resources;

use self::basis::LaneTables;
pub(super) use self::basis::{Basis, BasisBuilder};
use self::dense::Dense;
use self::fraction::Factorized;
use super::compose::{Program, compose_images};
use super::executor::Executor;
use super::lift::{Image, ImageSource, PrimeImages};
use super::{CoefRef, ModularStatistics, OpTag, Trace, error, statistics_requested};
use crate::reduction::ReductionError;
use crate::reduction::ordered_reduction::arithmetic::{PolynomialDenominators, PolynomialOptions};

/// Weight arithmetic of one replay job (all lanes at once).
pub(super) trait Representation {
    type Weight: Default;
    /// An input weight: the coefficient itself.
    fn coefficient(&mut self, c: CoefRef) -> Result<Self::Weight, ReductionError>;
    /// The popped weight becomes the factor of the following products.
    fn activate(&mut self, active: &mut Self::Weight);
    fn product(
        &mut self,
        active: &Self::Weight,
        c: CoefRef,
    ) -> Result<Self::Weight, ReductionError>;
    fn add_product(
        &mut self,
        destination: &mut Self::Weight,
        active: &Self::Weight,
        c: CoefRef,
    ) -> Result<(), ReductionError>;
    /// Zero in every lane.
    fn is_zero(&self, weight: &Self::Weight) -> bool;
    /// A weight that is no longer needed (rr-par: its buffers may be reused).
    fn recycle(&mut self, weight: Self::Weight) {
        drop(weight);
    }
    /// Resident field elements (memory census).
    fn words(&self, weight: &Self::Weight) -> usize;
    /// Reduced image of one lane.
    fn image(&mut self, weight: &Self::Weight, lane: usize) -> Image;
}

/// Result of one replay job.
struct Replayed {
    /// Per lane, the images of the output terminals.
    images: Vec<Vec<Image>>,
    peak_words: usize,
    cancel_checks: usize,
    /// Seconds per trace segment: before the first phase, then one per
    /// recorded phase start (`Trace::phase_starts`).
    segment_seconds: Vec<f64>,
    /// Per segment, the resident words of the active weight summed over the
    /// products (`New`/`Add`), per lane: the replay's operation volume (0
    /// unless statistics are requested).
    segment_volume: Vec<f64>,
}

/// Trace operations between two resource checkpoints of a replay: every
/// operation combines polynomial weights of all lanes (microseconds or more
/// each), so the checkpoint's cost is negligible.
const CHECKPOINT_OPS: usize = 64;

/// Evaluate the trace with `representation` and return the images of the
/// terminal accumulators `outputs` for each of its `lanes`.
fn replay<R: Representation>(
    trace: &Trace,
    outputs: &[usize],
    lanes: usize,
    representation: &mut R,
) -> Result<Replayed, ReductionError> {
    let mut weights: Vec<R::Weight> = (0..trace.slots).map(|_| R::Weight::default()).collect();
    let mut terminals: Vec<R::Weight> = (0..trace.terminal_slots)
        .map(|_| R::Weight::default())
        .collect();
    let mut active = R::Weight::default();
    let (mut words, mut peak_words, mut cancel_checks) = (0usize, 0usize, 0usize);
    // The memory census (peak resident words) and the per-phase operation
    // volume only feed the requested statistics; otherwise skip their
    // per-op reads of the weights.
    let census = statistics_requested();
    // Phase timing (diagnostics): one clock read per phase boundary; EN-3:
    // this replay runs on one thread, so its thread CPU.
    let mut segment_seconds = vec![0.0; trace.phase_starts.len() + 1];
    let mut segment_volume = vec![0usize; trace.phase_starts.len() + 1];
    let mut segment = 0usize;
    let mut next_boundary = trace
        .phase_starts
        .first()
        .map_or(usize::MAX, |start| start.1);
    let mut clock = super::CpuClock::Thread.seconds();
    let mut progress =
        super::replay::Progress::new(format!("polynomial ({lanes} lanes)"), trace.ops.len());
    for (index, op) in trace.ops.iter().enumerate() {
        if index % CHECKPOINT_OPS == 0 {
            resources::checkpoint()?;
            progress.at(index);
        }
        while index == next_boundary {
            let now = super::CpuClock::Thread.seconds();
            segment_seconds[segment] += now - clock;
            clock = now;
            segment += 1;
            next_boundary = trace
                .phase_starts
                .get(segment)
                .map_or(usize::MAX, |start| start.1);
        }
        let tag = op.tag();
        let slot = op.slot();
        let target = match tag {
            OpTag::Init | OpTag::Pop | OpTag::New | OpTag::Add | OpTag::Cancel => {
                &mut weights[slot]
            }
            OpTag::TermNew | OpTag::TermAdd | OpTag::TermCancel => &mut terminals[slot],
        };
        let before = if census {
            representation.words(target)
        } else {
            0
        };
        match tag {
            OpTag::Pop => {
                let spent = std::mem::replace(&mut active, std::mem::take(target));
                representation.recycle(spent);
                representation.activate(&mut active);
            }
            OpTag::Cancel | OpTag::TermCancel => {
                cancel_checks += 1;
                if !representation.is_zero(target) {
                    return Err(error(super::ZERO_DECISION_POLYNOMIAL));
                }
                let spent = std::mem::take(target);
                representation.recycle(spent);
            }
            OpTag::Init => *target = representation.coefficient(op.coefficient())?,
            OpTag::New | OpTag::TermNew => {
                if census {
                    segment_volume[segment] += representation.words(&active);
                }
                *target = representation.product(&active, op.coefficient())?
            }
            OpTag::Add | OpTag::TermAdd => {
                if census {
                    segment_volume[segment] += representation.words(&active);
                }
                representation.add_product(target, &active, op.coefficient())?
            }
        }
        if census {
            words = words - before + representation.words(target);
            peak_words = peak_words.max(words);
        }
    }
    segment_seconds[segment] += super::CpuClock::Thread.seconds() - clock;
    let images = (0..lanes)
        .map(|lane| {
            outputs
                .iter()
                .map(|&slot| representation.image(&terminals[slot], lane))
                .collect()
        })
        .collect();
    Ok(Replayed {
        images,
        peak_words,
        cancel_checks,
        segment_seconds,
        segment_volume: segment_volume
            .into_iter()
            .map(|words| words as f64 / lanes.max(1) as f64)
            .collect(),
    })
}

/// Split `primes` usable primes into jobs of at most `lanes` primes, at
/// least one job per thread while primes remain: contiguous job sizes.
fn job_sizes(primes: usize, threads: usize, lanes: usize) -> Vec<usize> {
    if primes == 0 {
        return vec![];
    }
    let jobs = primes
        .min(threads.max(1))
        .max(primes.div_ceil(lanes.max(1)));
    let (base, extra) = (primes / jobs, primes % jobs);
    (0..jobs)
        .map(|job| base + usize::from(job < extra))
        .collect()
}

pub(super) struct PolynomialSource<'a> {
    trace: &'a Trace,
    /// Terminal accumulator slot of every output terminal.
    outputs: &'a [usize],
    basis: &'a Basis,
    options: PolynomialOptions,
    structure: Arc<()>,
    /// Terminal composition applied to every prime's terminal images in
    /// `Z_p(d)` (inside the replay job) before the lift.
    compose: Option<&'a Program>,
    seed: u64,
    /// First round (`OrderedTuning::modular_round`; `None`: one prime per
    /// thread).
    round: Option<usize>,
    /// rr-par: one replay job on the whole pool (`OrderedTuning::par_replay`).
    par_replay: bool,
}

impl<'a> PolynomialSource<'a> {
    #[allow(clippy::too_many_arguments)] // the replay inputs of one lift (trace, outputs, basis, options, composition, seed, round, parallel replay)
    pub fn new(
        trace: &'a Trace,
        outputs: &'a [usize],
        basis: &'a Basis,
        options: PolynomialOptions,
        compose: Option<&'a Program>,
        seed: u64,
        round: Option<usize>,
        par_replay: bool,
    ) -> Self {
        Self {
            trace,
            outputs,
            basis,
            options,
            structure: Arc::new(()),
            compose,
            seed,
            round,
            par_replay,
        }
    }

    /// The structure of every image: fixed by the recording.
    pub fn structure(&self) -> &Arc<()> {
        &self.structure
    }
}

// The first round (rr-prof's `RUSTRED_MODULAR_POLY_ROUND`, M5 batch 2: 4 for
// p requests, `OrderedTuning::modular_round`): every image round requests at
// least `n` primes and at most `max(n, lanes)`, whatever the thread count,
// instead of between `threads` and `max(threads, lanes)`. One thread then
// replays the first `n` primes (up to `lanes`) in one pass instead of
// doubling from one prime; many threads replay `n` primes instead of one per
// thread (fewer discarded images and fewer concurrent weight stores). Images
// depend only on their prime and the lift consumes them in prime order, so
// the result is the same for every value.

impl ImageSource for PolynomialSource<'_> {
    type Structure = ();
    type Error = ReductionError;

    fn images(
        &mut self,
        primes: &[u64],
        executor: &Executor,
        statistics: &mut ModularStatistics,
    ) -> Result<Vec<Option<PrimeImages<()>>>, ReductionError> {
        let (trace, basis, outputs, options) = (self.trace, self.basis, self.outputs, self.options);
        let prepared = Instant::now();
        let tables = executor.map(primes.to_vec(), |prime| {
            crate::prof!(FinTables);
            LaneTables::new(prime, trace, basis)
        })?;
        statistics.prepare_seconds += prepared.elapsed().as_secs_f64();
        let mut usable: Vec<(usize, LaneTables)> = tables
            .into_iter()
            .enumerate()
            .filter_map(|(index, tables)| tables.map(|tables| (index, tables)))
            .collect();
        // rr-par: one job at a time on the whole pool (factorized weights).
        let par_replay = self.par_replay;
        let parallel_pool = executor
            .pool()
            .filter(|_| par_replay && options.denominators == PolynomialDenominators::Factorized);
        let job_threads = if parallel_pool.is_some() {
            1
        } else {
            executor.threads()
        };
        let mut jobs = vec![];
        for size in job_sizes(usable.len(), job_threads, options.lanes)
            .into_iter()
            .rev()
        {
            jobs.push(usable.split_off(usable.len() - size));
        }
        jobs.reverse();
        let started = Instant::now();
        let (compose, seed) = (self.compose, self.seed);
        // EN-3: a job on one thread is timed by its thread CPU; on the pool the
        // jobs run one at a time, each over the whole pool: the process CPU.
        let cpu = if parallel_pool.is_some() {
            super::CpuClock::Process
        } else {
            super::CpuClock::Thread
        };
        let replay_job = |job: Vec<(usize, LaneTables)>| {
            #[cfg(feature = "fwd-profile")]
            let replay_scope = crate::prof::Scope::enter(crate::prof::Cat::FinReplay);
            let begun = Instant::now();
            let cpu_begun = cpu.seconds();
            let (indices, tables): (Vec<usize>, Vec<LaneTables>) = job.into_iter().unzip();
            let parallel = parallel_pool.and_then(|pool| {
                parallel::replay_parallel(
                    trace,
                    outputs,
                    tables.len(),
                    pool,
                    executor.budget(),
                    || Factorized::new(&tables, basis, options.max_degree),
                )
            });
            let replayed = match parallel {
                Some(replayed) => replayed.map(|replayed| Replayed {
                    images: replayed.images,
                    peak_words: 0,
                    cancel_checks: replayed.cancel_checks,
                    segment_seconds: vec![0.0; trace.phase_starts.len() + 1],
                    segment_volume: vec![0.0; trace.phase_starts.len() + 1],
                }),
                None => match options.denominators {
                    PolynomialDenominators::Factorized => replay(
                        trace,
                        outputs,
                        tables.len(),
                        &mut Factorized::new(&tables, basis, options.max_degree),
                    ),
                    PolynomialDenominators::Dense => replay(
                        trace,
                        outputs,
                        tables.len(),
                        &mut Dense::new(&tables, basis, options.max_degree),
                    ),
                },
            };
            let replay_wall = begun.elapsed().as_secs_f64();
            let replay_seconds = cpu.seconds() - cpu_begun;
            #[cfg(feature = "fwd-profile")]
            drop(replay_scope);
            crate::prof!(FinCompose);
            // Compose every lane's terminal images (None: unusable prime).
            let composed = match (compose, &replayed) {
                (Some(program), Ok(replayed)) => Some(
                    indices
                        .iter()
                        .zip(&replayed.images)
                        .map(|(&index, images)| {
                            compose_images(program, primes[index], images, seed)
                        })
                        .collect::<Result<Vec<_>, _>>(),
                ),
                _ => None,
            };
            let compose_seconds = cpu.seconds() - cpu_begun - replay_seconds;
            (
                indices,
                replayed,
                composed,
                (replay_wall, replay_seconds),
                compose_seconds,
            )
        };
        let results = if parallel_pool.is_some() {
            // Jobs one after the other, each spread over the pool.
            let mut results = Vec::with_capacity(jobs.len());
            for job in jobs {
                resources::checkpoint()?;
                executor.note_caller();
                results.push(replay_job(job));
            }
            results
        } else {
            executor.map(jobs, replay_job)?
        };
        statistics.replay_seconds += started.elapsed().as_secs_f64();
        let mut images: Vec<Option<PrimeImages<()>>> = primes.iter().map(|_| None).collect();
        for (indices, replayed, composed, (wall, seconds), compose_seconds) in results {
            let replayed = replayed?;
            if crate::reduction::ordered_reduction::parstats::enabled() {
                crate::reduction::ordered_reduction::parstats::write(&format!(
                    "{{\"stage\":\"replay_job\",\"lanes\":{},\"seconds\":{wall:.6},\"jobs\":{}}}",
                    indices.len(),
                    primes.len()
                ));
            }
            statistics.replay_cpu_seconds += seconds;
            statistics.composition_cpu_seconds += compose_seconds;
            let composed = composed.transpose()?;
            statistics.passes += 1;
            statistics.lanes_replayed += indices.len();
            statistics.cancel_checks += replayed.cancel_checks * indices.len();
            statistics.peak_weight_words = statistics.peak_weight_words.max(replayed.peak_words);
            let labels = std::iter::once(None)
                .chain(trace.phase_starts.iter().map(|&(phase, _)| Some(phase)));
            for ((label, seconds), volume) in labels
                .zip(&replayed.segment_seconds)
                .zip(&replayed.segment_volume)
            {
                match statistics
                    .replay_phase_cpu_seconds
                    .iter_mut()
                    .find(|(known, _)| *known == label)
                {
                    Some((_, total)) => *total += seconds,
                    None => statistics.replay_phase_cpu_seconds.push((label, *seconds)),
                }
                // The volume per lane is the same in every job: keep one.
                if !statistics
                    .replay_phase_volume
                    .iter()
                    .any(|(known, _)| *known == label)
                {
                    statistics.replay_phase_volume.push((label, *volume));
                }
            }
            match composed {
                None => {
                    for (index, terminals) in indices.into_iter().zip(replayed.images) {
                        images[index] = Some(PrimeImages {
                            structure: self.structure.clone(),
                            terminals,
                        });
                    }
                }
                Some(composed) => {
                    for (index, (terminals, points)) in indices.into_iter().zip(composed) {
                        statistics.composition_points += points.drawn;
                        statistics.bad_points += points.bad;
                        images[index] = terminals.map(|terminals| PrimeImages {
                            structure: self.structure.clone(),
                            terminals,
                        });
                    }
                }
            }
        }
        Ok(images)
    }

    /// One wave of jobs: a replay's cost grows with its lanes, so a round of
    /// more primes than threads would take as long as several rounds, which
    /// can stop early. Few threads share one replay among up to `lanes`
    /// primes.
    fn round_capacity(&self, threads: usize) -> usize {
        match self.round {
            Some(round) => round.max(self.options.lanes),
            // rr-par: a parallel pass replays `lanes` primes on all threads.
            None if self.par_replay && threads > 1 => self.options.lanes,
            None => threads.max(self.options.lanes),
        }
    }

    /// The first round already occupies every thread with one prime.
    fn round_minimum(&self, threads: usize) -> usize {
        match self.round {
            Some(round) => round,
            None if self.par_replay && threads > 1 => self.options.lanes,
            None => threads,
        }
    }

    /// A verification is a full replay: computing it within a
    /// reconstruction round saves a round in which one thread works.
    fn prefetch_verification(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests;
