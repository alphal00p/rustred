//! The modular lift over Q shared by every modular weight arithmetic.
//!
//! An [`ImageSource`] evaluates one request modulo 64-bit primes. For a set
//! of primes it returns, per prime, the reduced image `numerator /
//! denominator` in `Z_p[d]` (monic denominator) of every terminal coefficient,
//! together with a structural signature: the source's `Structure` (for
//! example the terminal key set and the guard list) and the degrees of every
//! image. [`lift`] then
//!
//! - draws reconstruction primes from a seeded stream and consumes their
//!   images strictly in stream order (images computed ahead of need are kept
//!   for later rounds), so every decision is independent of the thread count;
//! - groups images by signature; the group holding a strict majority of all
//!   usable images leads, the others are unlucky primes (an unusable prime,
//!   reported as `None`, is skipped);
//! - lifts each coefficient of the leading group by CRT and maximal-quotient
//!   rational reconstruction; a coefficient is stable once the candidate
//!   built from the earlier images reproduces a further image (or two
//!   consecutive candidates agree);
//! - once every coefficient of the leading group is stable, checks the
//!   candidates on `verification_primes` fresh primes from a disjoint stream,
//!   never used to build them; a disagreement re-opens the lift (a source
//!   whose verification is a full image may have the next verification
//!   images computed within reconstruction rounds; they are used in the same
//!   stream order);
//! - fails closed after `max_primes` consumed primes (reconstruction,
//!   verification and unusable ones).
//!
//! replay-recon-opt (both off by default, each a checked switch, see
//! `switches.rs`):
//!
//! - T2 `RUSTRED_LIFT_EARLY_VERIFY` ([`EarlyVerify`]): a coefficient whose
//!   every rational reconstructs with `|num| * den < modulus / 2^32`
//!   ([`GUESS_MARGIN_BITS`], Symbolica's margin) is stable at once, without
//!   waiting for a further reconstruction prime to confirm it; the
//!   verification primes then check it as any stable candidate (a refuting
//!   one re-opens the disagreeing coefficients, the CRT state is kept). The
//!   images and the rows are the same; the reconstruction primes are one
//!   fewer when the last prime leaves the margin.
//! - T3 (`RUSTRED_SAMPLED_FREEZE_COEFFS`, the sampled replay only): a source
//!   that asks for it ([`ImageSource::wants_frozen`]) learns before every
//!   round the rationals of the leading group that are frozen
//!   (reconstructed twice alike, or within the margin) and may use them to
//!   sample fewer points; it must check every image it builds from them.
//!
//! sym-c140553d-recon Option B (B3, `RUSTRED_SAMPLED_FACTOR_REST`): a source
//! may hand the lift the images of `g = f K` for a fixed primitive integer
//! polynomial `K` per terminal ([`ImageSource::scaled`]); the lift
//! reconstructs and verifies `g` (verification is the source's, on `g`) and
//! returns `g / K` in the coefficient context's normal form, the same
//! function as `f` for any `K`.
//!
//! sym-5a9c-b4b5 Options B4 and B5 (`RUSTRED_SAMPLED_FACTOR_REST`, with T3): a
//! source may ask the lift ([`ImageSource::numerator_reuse`]) to freeze the
//! numerator values that a common scalar denominator of the frozen ones
//! clears within the margin (B4, Symbolica 5a9c11487's `reuse_denominator`):
//! they reach the source and the candidates earlier; and, for a dense
//! numerator (over a monic remaining denominator, if any), to hand the source
//! a Taylor form in powers of `x - c` with its low and high runs known (B5,
//! `Taylor`; a form without unknowns gives the candidate's numerator). See
//! `numerator.rs`. A lift whose candidate
//! a verification prime refutes reuses nothing again.
//!
//! The driver checks the caller's resource budgets before every round and
//! every consumed prime, and the executor before every job (see
//! `executor.rs`): a refused budget (e.g. a cancelled request) returns its
//! error, and the lift's state, which is local to [`lift`], is dropped.
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use crate::resources;
use rand::{Rng, SeedableRng, rngs::StdRng};
use symbolica::domains::finite_field::{FiniteFieldCore, PrimeIteratorU64, Zp64};
use symbolica::domains::rational_polynomial::FromNumeratorAndDenominator;
use symbolica::domains::{Field, Ring, RingOps};
use symbolica::prelude::{Integer, Rational, Z};

use super::executor::Executor;
use super::field::{self, Fe, Poly};
use super::numerator;
use super::{ModularStatistics, error};
use crate::algebra::{Coefficient, CoefficientContext};
use crate::reduction::ReductionError;
use crate::reduction::ordered_reduction::arithmetic::ModularCommon;

/// Reduced image of one terminal coefficient modulo a prime `p`.
///
/// Coefficients are ascending standard representatives in `0..p`. The
/// denominator is monic, numerator and denominator are coprime, and the
/// numerator has no trailing zero. Zero is the empty numerator over `[1]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Image {
    pub numerator: Vec<u64>,
    pub denominator: Vec<u64>,
}

impl Image {
    /// `(numerator degree, denominator degree)`, `None` for zero.
    pub fn degrees(&self) -> Option<(usize, usize)> {
        (!self.numerator.is_empty()).then(|| (self.numerator.len() - 1, self.denominator.len() - 1))
    }

    /// Numerator coefficients followed by the non-leading denominator
    /// coefficients: the values lifted over Q.
    fn values(&self) -> impl Iterator<Item = u64> + '_ {
        let lower = self.denominator.len().saturating_sub(1);
        self.numerator
            .iter()
            .chain(&self.denominator[..lower])
            .copied()
    }
}

/// Images of every terminal coefficient of one request at one prime, in the
/// order of the structure's terminals.
pub(super) struct PrimeImages<S> {
    pub structure: Arc<S>,
    pub terminals: Vec<Image>,
}

/// Outcome of checking the lifted candidates at one fresh prime.
pub(super) enum Verification<S> {
    /// The source cannot use this prime; another one is drawn.
    Unusable,
    /// Full images; the driver compares the signature and every coefficient.
    Image(PrimeImages<S>),
    /// The source compared the candidates itself (e.g. at fresh sample
    /// points of the prime): the terminals whose candidate disagreed.
    Checked { disagreeing: Vec<usize> },
}

/// Per-prime evaluation of one Ordered request (see the module docs).
pub(super) trait ImageSource {
    /// Weight-independent part of the signature of an image set; images
    /// with different structures are never combined.
    type Structure: PartialEq + Send + Sync;
    type Error: From<ReductionError>;

    /// Images at distinct primes, one entry per prime in order; `None` marks
    /// a prime this source cannot use (e.g. it divides a constant
    /// denominator). Called with primes never used before.
    fn images(
        &mut self,
        primes: &[u64],
        executor: &Executor,
        statistics: &mut ModularStatistics,
    ) -> Result<Vec<Option<PrimeImages<Self::Structure>>>, Self::Error>;

    /// Primes per round worth computing together on `threads` workers.
    /// Extra images are kept for later rounds, never discarded early.
    fn round_capacity(&self, threads: usize) -> usize {
        threads
    }

    /// Fewest primes worth requesting in one round (within the capacity);
    /// by default rounds double from a single image.
    fn round_minimum(&self, _threads: usize) -> usize {
        1
    }

    /// Whether the driver should compute the next verification images
    /// within reconstruction rounds (through [`ImageSource::images`]), for a
    /// source whose verification is a full image anyway. They are kept apart
    /// and used, in stream order, before any fresh verification prime.
    fn prefetch_verification(&self) -> bool {
        false
    }

    /// replay-recon-opt T3: whether the lift should tell this source, before
    /// every round, the coefficients it has frozen ([`ImageSource::learn`]).
    fn wants_frozen(&self) -> bool {
        false
    }

    /// replay-recon-opt T3: the frozen coefficients of the leading group, one
    /// entry per terminal, before a round (only when
    /// [`ImageSource::wants_frozen`]). A source that builds images from them
    /// must check every such image (a wrong frozen value is a hypothesis,
    /// never a fact): the lift trusts its images.
    fn learn(&mut self, _frozen: &[Frozen<'_>]) {}

    /// sym-c140553d-recon Option B (B3): per terminal, the primitive integer
    /// polynomial `K` (ascending coefficients) by which this source
    /// multiplies every image of the terminal (`g = f K`, from the first
    /// image on), so that the lift reconstructs `g` and returns `g / K`.
    /// `None` (the default): no terminal is scaled.
    fn scaled(&self) -> Option<Vec<Option<Vec<Integer>>>> {
        None
    }

    /// sym-5a9c-b4b5 Option B4: the numerator lifts this source asks for (read
    /// once per lift, with [`ImageSource::wants_frozen`] only). None by
    /// default.
    fn numerator_reuse(&self) -> NumeratorReuse {
        NumeratorReuse::default()
    }

    /// Check `candidates` (one per terminal of `structure`) at fresh primes.
    /// The default computes full images, which the driver compares.
    fn verify(
        &mut self,
        primes: &[u64],
        _structure: &Self::Structure,
        _candidates: &[&Candidate],
        executor: &Executor,
        statistics: &mut ModularStatistics,
    ) -> Result<Vec<Verification<Self::Structure>>, Self::Error> {
        Ok(self
            .images(primes, executor, statistics)?
            .into_iter()
            .map(|image| image.map_or(Verification::Unusable, Verification::Image))
            .collect())
    }
}

/// A coefficient lifted over Q.
#[derive(Clone, Debug)]
pub(super) struct Candidate {
    /// `None` for zero.
    degrees: Option<(usize, usize)>,
    /// Numerator coefficients (ascending), then the non-leading coefficients
    /// of the monic denominator.
    rationals: Vec<Rational>,
    /// The same function in the coefficient context's normal form.
    pub coefficient: Coefficient,
}

impl Candidate {
    fn new(
        context: &CoefficientContext,
        degrees: Option<(usize, usize)>,
        rationals: Vec<Rational>,
    ) -> Option<Self> {
        let Some((numerator_degree, denominator_degree)) = degrees else {
            return Some(Self {
                degrees,
                rationals,
                coefficient: context.zero(),
            });
        };
        let mut lcm = Integer::one();
        for r in &rationals {
            lcm = lcm.lcm(r.denominator_ref());
        }
        let scale = |r: &Rational| -> Integer {
            let (quotient, _) = lcm.quot_rem(r.denominator_ref());
            r.numerator_ref() * &quotient
        };
        let template = &context.thread_template();
        let mut numerator = template.zero();
        for (degree, r) in rationals[..=numerator_degree].iter().enumerate() {
            if !r.is_zero() {
                numerator.append_monomial(scale(r), &exponent(context, degree)?);
            }
        }
        let mut denominator = template.zero();
        for (degree, r) in rationals[numerator_degree + 1..].iter().enumerate() {
            if !r.is_zero() {
                denominator.append_monomial(scale(r), &exponent(context, degree)?);
            }
        }
        denominator.append_monomial(lcm.clone(), &exponent(context, denominator_degree)?);
        let coefficient = Coefficient::from_num_den(numerator, denominator, &Z, true);
        Some(Self {
            degrees,
            rationals,
            coefficient,
        })
    }

    /// The candidate modulo `field` as `(numerator, monic denominator)`;
    /// `None` when the prime divides a denominator of its coefficients.
    pub fn reduce(&self, field: &Zp64) -> Option<(Poly, Poly)> {
        let mut values = Vec::with_capacity(self.rationals.len() + 1);
        for r in &self.rationals {
            let denominator = field::reduce(field, r.denominator_ref());
            if field.is_zero(&denominator) {
                return None;
            }
            values.push(field.div(&field::reduce(field, r.numerator_ref()), &denominator));
        }
        let Some((numerator_degree, _)) = self.degrees else {
            return Some((vec![], vec![field.one()]));
        };
        let mut denominator = values.split_off(numerator_degree + 1);
        denominator.push(field.one());
        Some((values, denominator))
    }

    /// Whether the candidate reduces to `image` modulo `prime`.
    fn agrees(&self, prime: u64, image: &Image) -> bool {
        if self.degrees != image.degrees() {
            return false;
        }
        let field = Zp64::new(prime);
        self.rationals.iter().zip(image.values()).all(|(r, v)| {
            let n = field::reduce(&field, r.numerator_ref());
            let d = field::reduce(&field, r.denominator_ref());
            !field.is_zero(&d) && n == field.mul(&field.to_element(v), &d)
        })
    }
}

/// sym-c140553d-recon Option B (B3): `g / K` (`K` ascending integer
/// coefficients) in the coefficient context's normal form; `None` when the
/// context has no variable for `K`'s degree.
fn unscale(context: &CoefficientContext, g: Coefficient, k: &[Integer]) -> Option<Coefficient> {
    let mut polynomial = context.thread_template().zero();
    for (degree, c) in k.iter().enumerate() {
        if !c.is_zero() {
            polynomial.append_monomial(c.clone(), &exponent(context, degree)?);
        }
    }
    let denominator = &g.denominator * &polynomial;
    Some(Coefficient::from_num_den(
        g.numerator,
        denominator,
        &Z,
        true,
    ))
}

fn exponent(context: &CoefficientContext, degree: usize) -> Option<Vec<u16>> {
    if context.variables().is_empty() {
        (degree == 0).then(Vec::new)
    } else {
        u16::try_from(degree).ok().map(|d| vec![d])
    }
}

/// replay-recon-opt T2/T3: a reconstructed rational `num / den` is accepted
/// before it repeats when `|num| * den < modulus / 2^GUESS_MARGIN_BITS`
/// (Symbolica `lifting/functions.rs`, the same value). Maximal-quotient
/// reconstruction itself returns a rational only with a quotient above
/// `2^11 log2(modulus)` (about 21 bits of slack at 5L sizes), so the margin
/// asks for about 11 bits more than any returned rational has.
pub(super) const GUESS_MARGIN_BITS: u32 = 32;

/// replay-recon-opt T2: `RUSTRED_LIFT_EARLY_VERIFY` (off by default).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EarlyVerify {
    /// Unset, empty or `0`: a coefficient is stable once a further prime
    /// confirms it (or two consecutive candidates agree).
    Off,
    /// `1` (`images` 1) or `2` (`images` 2): also stable as soon as it has
    /// `images` images and every rational of its candidate lies within
    /// `margin_bits` (`GUESS_MARGIN_BITS`); `mutate` (test hook): margin 0,
    /// one image, so premature candidates reach the verification primes,
    /// which must refute them (the rows stay the same).
    On { images: usize, margin_bits: u32 },
}

impl EarlyVerify {
    pub(super) fn parse(value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("" | "0") => Ok(Self::Off),
            Some("1") => Ok(Self::On {
                images: 1,
                margin_bits: GUESS_MARGIN_BITS,
            }),
            Some("2") => Ok(Self::On {
                images: 2,
                margin_bits: GUESS_MARGIN_BITS,
            }),
            Some("mutate") => Ok(Self::On {
                images: 1,
                margin_bits: 0,
            }),
            Some(other) => Err(format!(
                "RUSTRED_LIFT_EARLY_VERIFY={other:?}: expected 0, 1, 2 or mutate"
            )),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: `RUSTRED_LIFT_EARLY_VERIFY` of the lifts run on this thread
    /// (the variable is read by every test of the process).
    pub(crate) static EARLY_VERIFY_TEST: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
    /// Tests (T2 mutant): before each of the next this many verifications of
    /// a lift on this thread, one candidate of the leading group (an early
    /// one when there is one) gets its first rational moved by one: a wrong
    /// candidate that the verification primes must refute.
    pub(crate) static PERTURB_EARLY_TEST: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// The setting of `RUSTRED_LIFT_EARLY_VERIFY` (see [`EarlyVerify`]).
pub(super) fn early_verify_setting() -> Result<EarlyVerify, String> {
    #[cfg(test)]
    if let Some(value) = EARLY_VERIFY_TEST.with(std::cell::Cell::get) {
        return EarlyVerify::parse(Some(value));
    }
    EarlyVerify::parse(std::env::var("RUSTRED_LIFT_EARLY_VERIFY").ok().as_deref())
}

/// `modulus / 2^bits`: the bound of [`within_margin`].
pub(super) fn margin_bound(modulus: &Integer, bits: u32) -> Integer {
    if bits == 0 {
        return modulus.clone();
    }
    modulus.quot_rem(&Integer::from(1u64 << bits)).0
}

/// `|num| * den < bound`.
pub(super) fn within_margin(r: &Rational, bound: &Integer) -> bool {
    &(r.numerator_ref().abs() * r.denominator_ref()) < bound
}

/// replay-recon-opt T3: what the lift knows of one terminal before a round
/// (see [`ImageSource::learn`]).
pub(super) struct Frozen<'a> {
    /// The terminal's degrees in the leading group (`None`: zero).
    pub degrees: Option<(usize, usize)>,
    /// Per value of its images (numerator coefficients, ascending, then the
    /// non-leading coefficients of the monic denominator): the rational once
    /// frozen (its reconstruction repeated, or within the margin).
    pub values: &'a [Option<Rational>],
    /// sym-5a9c-b4b5 B4: how many of `values` a frozen scalar denominator
    /// supplied at the last image (unconfirmed hypotheses; 0 without B4).
    pub reused: usize,
    /// B5: a Taylor form of the numerator at the last image (a hypothesis:
    /// every image built from it must be checked).
    pub taylor: Option<&'a numerator::Taylor>,
}

/// sym-5a9c-b4b5 Option B4: the numerator lifts a source asks the lift for
/// (see [`ImageSource::numerator_reuse`] and `numerator.rs`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct NumeratorReuse {
    /// B4: freeze the numerator values a common scalar denominator of the
    /// frozen ones clears within the margin.
    pub denominator: bool,
    /// Test hook (`mutate`): every value B4 accepts is moved by one.
    pub mutate_denominator: bool,
    /// B5: Taylor forms of dense numerators.
    pub taylor: bool,
    /// Test hook (`mutate`): the constant of every Taylor form moved by one.
    pub mutate_taylor: bool,
}

/// sym-5a9c-b4b5 B4 / B5: what the numerator lifts of one lift did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReuseCounts {
    /// B4: values a frozen scalar denominator supplied (summed over the
    /// images), candidates holding such values that reached a verification
    /// prime, and those refuted there.
    pub values: usize,
    pub verified: usize,
    pub refuted: usize,
    /// B5: Taylor forms handed to the source and candidates expanded from a
    /// form without unknowns (summed over the images), expanded candidates
    /// that reached a verification prime, and those refuted there.
    pub forms: usize,
    pub expanded: usize,
    pub expanded_verified: usize,
    pub expanded_refuted: usize,
}

#[cfg(test)]
thread_local! {
    /// Tests: the numerator lifts (B4, B5) of the lifts run on this thread.
    pub(crate) static REUSE_COUNTS_TEST: std::cell::Cell<ReuseCounts> = const {
        std::cell::Cell::new(ReuseCounts {
            values: 0,
            verified: 0,
            refuted: 0,
            forms: 0,
            expanded: 0,
            expanded_verified: 0,
            expanded_refuted: 0,
        })
    };
}

/// How the lift decides stability (read once per lift).
#[derive(Clone, Copy, Debug)]
struct LiftSettings {
    early: EarlyVerify,
    /// T3: track frozen rationals for the source.
    freeze: bool,
    /// B4 / B5 (with `freeze` only).
    numerator: NumeratorReuse,
}

/// CRT accumulation of one terminal coefficient within one signature group.
struct Lift {
    degrees: Option<(usize, usize)>,
    residues: Vec<Integer>,
    modulus: Integer,
    images: usize,
    candidate: Option<Candidate>,
    stable: bool,
    /// T3 (with `LiftSettings::freeze` only): the last reconstruction of
    /// every value, and the frozen ones.
    previous_guesses: Vec<Option<Rational>>,
    frozen: Vec<Option<Rational>>,
    /// T2: stable through the margin alone (not yet confirmed).
    early: bool,
    /// B4: the values a frozen scalar denominator supplied at the last image,
    /// whether the candidate holds such values, and whether a verification
    /// prime refuted a candidate of this lift (no reuse from then on, B5
    /// included).
    reused: usize,
    reuse_candidate: bool,
    no_reuse: bool,
    /// B5: the Taylor form of the last image, and whether the candidate is
    /// the expansion of one.
    taylor: Option<numerator::Taylor>,
    expanded: bool,
}

impl Lift {
    /// B4 / B5: a verification prime refuted this lift's candidate: no reuse
    /// from then on, and every hypothesis derived so far (the frozen and
    /// reused values, the last guesses, the Taylor form, the candidate)
    /// dropped, so that none reaches the source or a later candidate; the CRT
    /// residues stay.
    fn invalidate(&mut self) {
        self.no_reuse = true;
        self.frozen.clear();
        self.previous_guesses.clear();
        self.candidate = None;
        self.stable = false;
        self.early = false;
        self.reused = 0;
        self.reuse_candidate = false;
        self.taylor = None;
        self.expanded = false;
    }

    fn new(degrees: Option<(usize, usize)>) -> Self {
        Self {
            degrees,
            residues: vec![],
            modulus: Integer::one(),
            images: 0,
            candidate: None,
            stable: false,
            previous_guesses: vec![],
            frozen: vec![],
            early: false,
            reused: 0,
            reuse_candidate: false,
            no_reuse: false,
            taylor: None,
            expanded: false,
        }
    }

    fn add(
        &mut self,
        prime: u64,
        image: &Image,
        context: &CoefficientContext,
        settings: &LiftSettings,
    ) {
        // A candidate built from earlier primes that also matches this image
        // is confirmed by a prime it was not built from.
        let confirmed = self
            .candidate
            .as_ref()
            .is_some_and(|candidate| candidate.agrees(prime, image));
        let modulus = Integer::from(prime);
        if self.images == 0 {
            self.residues = image.values().map(Integer::from).collect();
            self.modulus = modulus;
        } else {
            for (residue, value) in self.residues.iter_mut().zip(image.values()) {
                *residue = Integer::chinese_remainder(
                    Integer::from(value),
                    std::mem::replace(residue, Integer::zero()),
                    modulus.clone(),
                    self.modulus.clone(),
                );
            }
            self.modulus = &self.modulus * &modulus;
        }
        self.images += 1;
        self.reused = 0;
        self.taylor = None;
        if confirmed {
            self.stable = true;
            self.early = false;
            if settings.freeze
                && let Some(candidate) = &self.candidate
            {
                self.frozen = candidate.rationals.iter().cloned().map(Some).collect();
            }
            return;
        }
        let reconstruct =
            |residue: &Integer| Rational::maximal_quotient_reconstruction(residue, &self.modulus, None).ok();
        let candidate = if settings.freeze {
            // T3: every value is reconstructed (not only up to the first
            // failure); frozen once it repeats or lies within the margin.
            let mut guesses: Vec<Option<Rational>> = self.residues.iter().map(reconstruct).collect();
            let bound = margin_bound(&self.modulus, GUESS_MARGIN_BITS);
            self.frozen = guesses
                .iter()
                .enumerate()
                .map(|(i, guess)| {
                    guess
                        .as_ref()
                        .filter(|guess| {
                            self.previous_guesses
                                .get(i)
                                .is_some_and(|previous| previous.as_ref() == Some(*guess))
                                || within_margin(guess, &bound)
                        })
                        .cloned()
                })
                .collect();
            // B4: the numerator values a frozen scalar denominator clears.
            if settings.numerator.denominator
                && !self.no_reuse
                && let Some((numerator, _)) = self.degrees
            {
                let count = (numerator + 1).min(self.residues.len());
                self.reused = numerator::reuse_denominator(
                    &self.residues[..count],
                    &mut self.frozen[..count],
                    &mut guesses[..count],
                    &self.modulus,
                    &bound,
                    settings.numerator.mutate_denominator,
                );
            }
            self.previous_guesses = guesses.clone();
            // B5: a Taylor form of the dense numerator when it leaves fewer
            // unknowns than ordinary freezing of the numerator values (some
            // is unfrozen); one without unknowns gives the candidate's
            // numerator. A monic remaining denominator (B3's lifted rests:
            // `K_int` is fixed at the first prime, the rest the source keeps
            // from the second one on) keeps ordinary freezing, as in the
            // source, whose numerator is this one divided by `lc(K_int)`.
            self.expanded = false;
            if settings.numerator.taylor
                && !self.no_reuse
                && let Some((numerator, denominator)) = self.degrees
                && self.residues.len() == numerator + 1 + denominator
            {
                let count = numerator + 1;
                let budget = self.frozen[..count].iter().filter(|value| value.is_none()).count();
                self.taylor = numerator::Taylor::predict(
                    &self.residues[..count],
                    &image.numerator,
                    prime,
                    &self.frozen[..count],
                    &self.modulus,
                    &bound,
                    budget,
                    settings.numerator.mutate_taylor,
                );
                if let Some(values) = self.taylor.as_ref().and_then(numerator::Taylor::expand)
                    && values.len() == count
                {
                    for (guess, value) in guesses.iter_mut().zip(values) {
                        *guess = Some(value);
                    }
                    self.expanded = true;
                }
            }
            guesses.into_iter().collect::<Option<Vec<_>>>()
        } else {
            self.residues.iter().map(reconstruct).collect::<Option<Vec<_>>>()
        }
        .and_then(|rationals| Candidate::new(context, self.degrees, rationals));
        let repeated = self.images >= 2
            && candidate.is_some()
            && candidate.as_ref().map(|c| &c.coefficient)
                == self.candidate.as_ref().map(|c| &c.coefficient);
        // T2: within the margin, stable at once (the verification primes
        // check it like any stable candidate).
        let early = match settings.early {
            EarlyVerify::On {
                images,
                margin_bits,
            } if self.images >= images => candidate.as_ref().is_some_and(|candidate| {
                let bound = margin_bound(&self.modulus, margin_bits);
                candidate.rationals.iter().all(|r| within_margin(r, &bound))
            }),
            _ => false,
        };
        self.stable = repeated || early;
        self.early = early && !repeated;
        self.expanded &= candidate.is_some();
        self.reuse_candidate = candidate.is_some() && self.reused > 0 && !self.expanded;
        self.candidate = candidate;
    }
}

/// Images sharing one signature.
struct Group<S> {
    structure: Arc<S>,
    degrees: Vec<Option<(usize, usize)>>,
    images: usize,
    lifts: Vec<Lift>,
}

impl<S> Group<S> {
    fn ready(&self) -> bool {
        self.lifts.iter().all(|lift| lift.stable)
    }

    fn candidates(&self) -> Vec<&Candidate> {
        self.lifts
            .iter()
            .map(|lift| lift.candidate.as_ref().expect("stable candidate"))
            .collect()
    }
}

/// The verified lift of the leading signature group.
pub(super) struct Lifted<S> {
    pub structure: Arc<S>,
    pub coefficients: Vec<Coefficient>,
}

/// Deterministic stream of distinct 64-bit primes; a reconstruction stream
/// may start with 31-bit primes (replay-io-simd-u32 Option C:
/// `RUSTRED_REPLAY_U32=first|all`, the leading primes drawn above
/// `2^30 + (random >> 35)`, below 2^31, and how many are left).
struct PrimeStream(PrimeIteratorU64, Option<(PrimeIteratorU64, usize)>);

impl PrimeStream {
    /// Primes above `base + (random >> shift)`; the streams below use
    /// disjoint ranges below 2^63.
    fn new(seed: u64, salt: u64, base: u64, shift: u32) -> Self {
        let mut rng = StdRng::seed_from_u64(seed ^ salt);
        Self(PrimeIteratorU64::new(base + (rng.random::<u64>() >> shift)), None)
    }

    /// The reconstruction stream of a lift with `seed`: the leading
    /// `RUSTRED_REPLAY_U32` primes below 2^31 (none by default), then the
    /// 62-bit ones. The verification stream never changes.
    fn reconstruction(seed: u64) -> Self {
        let mut stream = Self::new(seed, LIFT_SALT, 1 << 62, 3);
        let small = super::lane::u32_mode().small_primes();
        if small > 0 {
            let mut rng = StdRng::seed_from_u64(seed ^ LIFT_SALT ^ SMALL_SALT);
            let start = (1u64 << 30) + (rng.random::<u64>() >> 35);
            stream.1 = Some((PrimeIteratorU64::new(start), small));
        }
        stream
    }

    fn take(&mut self, count: usize) -> Result<Vec<u64>, ReductionError> {
        (0..count)
            .map(|_| {
                if let Some((small, left)) = &mut self.1
                    && *left > 0
                {
                    *left -= 1;
                    return small
                        .next()
                        .filter(|&p| p < super::simd::U32_PRIME_BOUND)
                        .ok_or_else(|| error("exhausted 31-bit primes"));
                }
                self.0
                    .next()
                    .ok_or_else(|| error("exhausted 64-bit primes"))
            })
            .collect()
    }
}

/// The first `count` primes of the reconstruction stream of a lift with
/// `seed`, in the order [`lift`] consumes them (a sampled shard replays its
/// share of them).
pub(super) fn reconstruction_primes(seed: u64, count: usize) -> Result<Vec<u64>, ReductionError> {
    PrimeStream::reconstruction(seed).take(count)
}

/// The first `count` primes of the reconstruction (or verification) stream of
/// a lift with `seed` (test hook).
#[cfg(test)]
pub(super) fn first_primes(seed: u64, verification: bool, count: usize) -> Vec<u64> {
    let mut stream = if verification {
        PrimeStream::new(seed, VERIFICATION_SALT, (1 << 62) + (1 << 61), 5)
    } else {
        PrimeStream::reconstruction(seed)
    };
    stream.take(count).expect("64-bit primes")
}

/// Reconstruction primes: `[2^62, 2^62 + 2^61)` plus the primes consumed.
const LIFT_SALT: u64 = 0x6c69_6674;
/// Verification primes: `[2^62 + 2^61, 2^62 + 2^61 + 2^59)`.
const VERIFICATION_SALT: u64 = 0x7665_7269_6679;
/// Option C: the 31-bit reconstruction primes: `[2^30, 2^30 + 2^29)` plus
/// the primes consumed (about 2.5e7 primes below 2^31 above that range).
const SMALL_SALT: u64 = 0x7533_32;

struct Driver<'a, S> {
    context: &'a CoefficientContext,
    common: &'a ModularCommon,
    executor: &'a Executor,
    settings: LiftSettings,
    groups: Vec<Group<S>>,
    /// Usable images absorbed into some group.
    usable: usize,
    /// Primes consumed so far (bounded by `max_primes`).
    consumed: usize,
    /// B4 / B5: what the numerator lifts did.
    reuse: ReuseCounts,
}

impl<S: PartialEq + Send + Sync> Driver<'_, S> {
    /// The group with the most images (earliest on ties) if it holds a strict
    /// majority of all usable images and every coefficient is stable.
    fn leader(&self) -> Option<usize> {
        let (index, group) = self
            .groups
            .iter()
            .enumerate()
            .max_by(|(i, a), (j, b)| a.images.cmp(&b.images).then(j.cmp(i)))?;
        (2 * group.images > self.usable && group.ready()).then_some(index)
    }

    fn leading_images(&self) -> usize {
        self.groups.iter().map(|g| g.images).max().unwrap_or(0)
    }

    fn exhausted(&self) -> ReductionError {
        error(format!(
            "modular reconstruction did not stabilize within {} primes \
             ({} usable images in {} signature groups, the largest with {})",
            self.common.max_primes,
            self.usable,
            self.groups.len(),
            self.leading_images()
        ))
    }

    fn consume(&mut self, count: usize) -> Result<(), ReductionError> {
        if self.consumed + count > self.common.max_primes {
            return Err(self.exhausted());
        }
        self.consumed += count;
        Ok(())
    }

    /// Absorb a usable image into its signature group; returns the group.
    fn absorb(
        &mut self,
        prime: u64,
        image: PrimeImages<S>,
        statistics: &mut ModularStatistics,
    ) -> Result<usize, ReductionError> {
        let degrees: Vec<_> = image.terminals.iter().map(Image::degrees).collect();
        let index = match self.groups.iter().position(|group| {
            (Arc::ptr_eq(&group.structure, &image.structure)
                || *group.structure == *image.structure)
                && group.degrees == degrees
        }) {
            Some(index) => index,
            None => {
                self.groups.push(Group {
                    structure: image.structure,
                    lifts: degrees.iter().map(|d| Lift::new(*d)).collect(),
                    degrees,
                    images: 0,
                });
                self.groups.len() - 1
            }
        };
        let started = Instant::now();
        let group = &mut self.groups[index];
        group.images += 1;
        let context = self.context;
        let settings = self.settings;
        let terminals = &image.terminals;
        self.executor.map_mut(&mut group.lifts, |t, lift| {
            lift.add(prime, &terminals[t], context, &settings)
        })?;
        for lift in &group.lifts {
            self.reuse.values += lift.reused;
            self.reuse.forms += usize::from(lift.taylor.is_some());
            self.reuse.expanded += usize::from(lift.expanded);
        }
        statistics.lift_seconds += started.elapsed().as_secs_f64();
        self.usable += 1;
        Ok(index)
    }

    /// Tests (T2 mutant, `PERTURB_EARLY_TEST`): make one candidate of the
    /// leader wrong before it is verified.
    #[cfg(test)]
    fn perturb_for_test(&mut self, leader: usize) {
        if PERTURB_EARLY_TEST.with(std::cell::Cell::get) == 0 {
            return;
        }
        let context = self.context;
        let lifts = &mut self.groups[leader].lifts;
        let usable = |lift: &Lift| lift.candidate.as_ref().is_some_and(|c| !c.rationals.is_empty());
        let Some(lift) = (match lifts.iter().position(|l| l.early && usable(l)) {
            Some(index) => Some(&mut lifts[index]),
            None => lifts.iter_mut().find(|l| usable(l)),
        }) else {
            return;
        };
        PERTURB_EARLY_TEST.with(|n| n.set(n.get() - 1));
        let candidate = lift.candidate.take().expect("a candidate");
        let mut rationals = candidate.rationals;
        rationals[0] = &rationals[0] + &Rational::one();
        lift.candidate = Candidate::new(context, lift.degrees, rationals);
    }

    /// Check the leader on fresh primes; false re-opens the lift.
    fn verify<I: ImageSource<Structure = S>>(
        &mut self,
        leader: usize,
        source: &mut I,
        primes: &mut PrimeStream,
        prefetched: &mut VecDeque<(u64, Option<PrimeImages<S>>)>,
        statistics: &mut ModularStatistics,
    ) -> Result<bool, I::Error> {
        // B4 / B5: the candidates holding reused values or expanded from a
        // Taylor form checked by this verification, and the lifts it refutes
        // (no reuse from then on).
        let reusing: Vec<(bool, bool)> = self.groups[leader]
            .lifts
            .iter()
            .map(|lift| (lift.reuse_candidate, lift.expanded))
            .collect();
        self.reuse.verified += reusing.iter().filter(|r| r.0).count();
        self.reuse.expanded_verified += reusing.iter().filter(|r| r.1).count();
        let mut refuted = vec![false; reusing.len()];
        let result = self.verify_rounds(leader, source, primes, prefetched, statistics, &mut refuted);
        // With B4 or B5 a refuted lift drops what it derived (none of it
        // reaches the next `learn`); without, it only reuses nothing (T3 as
        // before).
        let invalidate = self.settings.numerator.denominator || self.settings.numerator.taylor;
        for (t, refuted) in refuted.into_iter().enumerate() {
            if refuted {
                let lift = &mut self.groups[leader].lifts[t];
                lift.no_reuse = true;
                if invalidate {
                    lift.invalidate();
                }
                self.reuse.refuted += usize::from(reusing[t].0);
                self.reuse.expanded_refuted += usize::from(reusing[t].1);
            }
        }
        result
    }

    /// The rounds of [`Driver::verify`]; `refuted` marks the leader's lifts a
    /// verification prime disagreed with.
    fn verify_rounds<I: ImageSource<Structure = S>>(
        &mut self,
        leader: usize,
        source: &mut I,
        primes: &mut PrimeStream,
        prefetched: &mut VecDeque<(u64, Option<PrimeImages<S>>)>,
        statistics: &mut ModularStatistics,
        refuted: &mut [bool],
    ) -> Result<bool, I::Error> {
        let mut agreed = 0;
        while agreed < self.common.verification_primes {
            resources::checkpoint().map_err(ReductionError::from)?;
            let missing = self.common.verification_primes - agreed;
            self.consume(missing)?;
            statistics.verification_primes += missing;
            // Verification images computed ahead come first (stream order).
            let ready = missing.min(prefetched.len());
            let mut checks: Vec<(u64, Verification<S>)> = prefetched
                .drain(..ready)
                .map(|(prime, image)| {
                    (
                        prime,
                        image.map_or(Verification::Unusable, Verification::Image),
                    )
                })
                .collect();
            let fresh = primes.take(missing - ready)?;
            if !fresh.is_empty() {
                let results = {
                    let group = &self.groups[leader];
                    source.verify(
                        &fresh,
                        &group.structure,
                        &group.candidates(),
                        self.executor,
                        statistics,
                    )?
                };
                if results.len() != fresh.len() {
                    return Err(
                        error("image source returned a wrong number of verifications").into(),
                    );
                }
                checks.extend(fresh.into_iter().zip(results));
            }
            let mut rejected = false;
            for (prime, result) in checks {
                let disagreeing = match result {
                    Verification::Unusable => {
                        statistics.unusable_primes += 1;
                        continue;
                    }
                    Verification::Checked { disagreeing } => disagreeing,
                    Verification::Image(image) => {
                        let group = &self.groups[leader];
                        let same = (Arc::ptr_eq(&group.structure, &image.structure)
                            || *group.structure == *image.structure)
                            && image.terminals.len() == group.lifts.len()
                            && image
                                .terminals
                                .iter()
                                .zip(&group.degrees)
                                .all(|(image, degrees)| image.degrees() == *degrees);
                        let disagreeing: Vec<usize> = if same {
                            group
                                .lifts
                                .iter()
                                .zip(&image.terminals)
                                .enumerate()
                                .filter(|(_, (lift, image))| {
                                    !lift
                                        .candidate
                                        .as_ref()
                                        .is_some_and(|c| c.agrees(prime, image))
                                })
                                .map(|(t, _)| t)
                                .collect()
                        } else {
                            vec![]
                        };
                        if !same || !disagreeing.is_empty() {
                            for &t in &disagreeing {
                                refuted[t] = true;
                            }
                            // A usable fresh image that refutes the leader is
                            // also a further reconstruction image (or vote).
                            let index = self.absorb(prime, image, statistics)?;
                            for &t in &disagreeing {
                                self.groups[index].lifts[t].stable = false;
                            }
                            rejected = true;
                            statistics.verification_failures += disagreeing.len().max(1);
                            continue;
                        }
                        disagreeing
                    }
                };
                if disagreeing.is_empty() {
                    agreed += 1;
                } else {
                    statistics.verification_failures += disagreeing.len();
                    for t in disagreeing {
                        refuted[t] = true;
                        self.groups[leader].lifts[t].stable = false;
                    }
                    rejected = true;
                }
            }
            if rejected {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Lift the images of `source` over Q (see the module docs).
pub(super) fn lift<I: ImageSource>(
    source: &mut I,
    context: &CoefficientContext,
    common: &ModularCommon,
    executor: &Executor,
    statistics: &mut ModularStatistics,
) -> Result<Lifted<I::Structure>, I::Error> {
    let mut lift_primes = PrimeStream::reconstruction(common.seed);
    let mut verification_primes =
        PrimeStream::new(common.seed, VERIFICATION_SALT, (1 << 62) + (1 << 61), 5);
    let freeze = source.wants_frozen();
    let settings = LiftSettings {
        early: early_verify_setting().map_err(error)?,
        freeze,
        numerator: if freeze {
            source.numerator_reuse()
        } else {
            NumeratorReuse::default()
        },
    };
    let mut driver = Driver {
        context,
        common,
        executor,
        settings,
        groups: vec![],
        usable: 0,
        consumed: 0,
        reuse: ReuseCounts::default(),
    };
    // Images computed ahead of need, consumed strictly in prime order, and
    // verification images computed ahead (`prefetch_verification`).
    let mut pending: VecDeque<(u64, Option<PrimeImages<I::Structure>>)> = VecDeque::new();
    let mut prefetched: VecDeque<(u64, Option<PrimeImages<I::Structure>>)> = VecDeque::new();
    let leader = loop {
        resources::checkpoint().map_err(ReductionError::from)?;
        if let Some(leader) = driver.leader() {
            #[cfg(test)]
            driver.perturb_for_test(leader);
            if driver.verify(
                leader,
                source,
                &mut verification_primes,
                &mut prefetched,
                statistics,
            )? {
                break leader;
            }
            continue;
        }
        if pending.is_empty() {
            // Double the images of the leading group, within what the
            // threads can compute together; never beyond the prime budget.
            let budget = common.max_primes.saturating_sub(driver.consumed);
            if budget == 0 {
                return Err(driver.exhausted().into());
            }
            let count = driver
                .leading_images()
                .max(source.round_minimum(executor.threads()).max(1))
                .min(source.round_capacity(executor.threads()).max(1))
                .min(budget);
            // A round with room beyond one reconstruction prime also
            // computes the verification images still missing.
            let ahead = if source.prefetch_verification() {
                let missing = common.verification_primes.saturating_sub(prefetched.len());
                if count > missing { missing } else { 0 }
            } else {
                0
            };
            // T3: the source learns the leading group's frozen rationals
            // before the round (the group `leader` would pick).
            if driver.settings.freeze
                && let Some((_, group)) = driver
                    .groups
                    .iter()
                    .enumerate()
                    .max_by(|(i, a), (j, b)| a.images.cmp(&b.images).then(j.cmp(i)))
            {
                let frozen: Vec<Frozen<'_>> = group
                    .lifts
                    .iter()
                    .map(|lift| Frozen {
                        degrees: lift.degrees,
                        values: &lift.frozen,
                        reused: lift.reused,
                        taylor: lift.taylor.as_ref(),
                    })
                    .collect();
                source.learn(&frozen);
            }
            let mut primes = lift_primes.take(count - ahead)?;
            let verification = verification_primes.take(ahead)?;
            primes.extend_from_slice(&verification);
            let mut images = source.images(&primes, executor, statistics)?;
            if images.len() != primes.len() {
                return Err(error("image source returned a wrong number of images").into());
            }
            statistics.rounds += 1;
            let ahead_images = images.split_off(count - ahead);
            primes.truncate(count - ahead);
            pending.extend(primes.into_iter().zip(images));
            prefetched.extend(verification.into_iter().zip(ahead_images));
        }
        let (prime, image) = pending.pop_front().expect("pending image");
        driver.consume(1)?;
        match image {
            None => statistics.unusable_primes += 1,
            Some(image) => {
                driver.absorb(prime, image, statistics)?;
                statistics.primes += 1;
            }
        }
    };
    statistics.discarded_images += pending.len() + prefetched.len();
    if let EarlyVerify::On {
        images,
        margin_bits,
    } = driver.settings.early
    {
        let early = driver
            .groups
            .iter()
            .map(|group| group.lifts.iter().filter(|lift| lift.early).count())
            .max()
            .unwrap_or(0);
        eprintln!(
            "rustred lift: early verification (RUSTRED_LIFT_EARLY_VERIFY, margin {margin_bits} bits, \
             images >= {images}): verified after {} reconstruction primes, {} verification primes, \
             {} verification failures; {early} coefficients verified unconfirmed (margin only)",
            statistics.primes, statistics.verification_primes, statistics.verification_failures
        );
    }
    let numerator_reuse = driver.settings.numerator;
    let counts = driver.reuse;
    let mutated = |on: bool| if on { ", MUTATED" } else { "" };
    if numerator_reuse.denominator {
        eprintln!(
            "rustred lift: frozen scalar denominators (B4{}): {} numerator values supplied; {} candidates \
             holding such values verified, {} refuted (no reuse for those from then on)",
            mutated(numerator_reuse.mutate_denominator),
            counts.values,
            counts.verified,
            counts.refuted
        );
    }
    if numerator_reuse.taylor {
        eprintln!(
            "rustred lift: Taylor-shifted numerators (B5{}): {} forms handed to the source, {} candidates \
             expanded from one; {} expanded candidates verified, {} refuted (no reuse for those from then on)",
            mutated(numerator_reuse.mutate_taylor),
            counts.forms,
            counts.expanded,
            counts.expanded_verified,
            counts.expanded_refuted
        );
    }
    #[cfg(test)]
    if numerator_reuse.denominator || numerator_reuse.taylor {
        REUSE_COUNTS_TEST.with(|c| {
            let mut total = c.get();
            total.values += counts.values;
            total.verified += counts.verified;
            total.refuted += counts.refuted;
            total.forms += counts.forms;
            total.expanded += counts.expanded;
            total.expanded_verified += counts.expanded_verified;
            total.expanded_refuted += counts.expanded_refuted;
            c.set(total);
        });
    }
    let Driver { groups, usable, .. } = driver;
    let group = groups.into_iter().nth(leader).expect("leading group");
    statistics.unlucky_images += usable - group.images;
    // B3: the terminals the source scaled (the statistics below are those of
    // the lifted `g`).
    let scales = source.scaled();
    let mut coefficients = Vec::with_capacity(group.lifts.len());
    for (t, lift) in group.lifts.into_iter().enumerate() {
        let candidate = lift.candidate.expect("verified candidate");
        if let Some((n, d)) = candidate.degrees {
            statistics.max_numerator_degree = statistics.max_numerator_degree.max(n);
            statistics.max_denominator_degree = statistics.max_denominator_degree.max(d);
        }
        for c in candidate
            .coefficient
            .numerator
            .coefficients
            .iter()
            .chain(candidate.coefficient.denominator.coefficients.iter())
        {
            statistics.max_coefficient_bits = statistics
                .max_coefficient_bits
                .max(c.abs().significant_bits() as usize);
        }
        let coefficient = match scales.as_ref().and_then(|scales| scales.get(t)) {
            Some(Some(k)) => unscale(context, candidate.coefficient, k).ok_or_else(|| {
                error("a scaled terminal has a factor of positive degree in a context without a variable")
            })?,
            _ => candidate.coefficient,
        };
        coefficients.push(coefficient);
    }
    Ok(Lifted {
        structure: group.structure,
        coefficients,
    })
}

/// Convert a reduced Montgomery-form image to standard representatives.
pub(super) fn image_from(field: &Zp64, numerator: &[Fe], denominator: &[Fe]) -> Image {
    Image {
        numerator: numerator.iter().map(|c| field::to_u64(field, c)).collect(),
        denominator: denominator
            .iter()
            .map(|c| field::to_u64(field, c))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reduction::ordered_reduction::modular::field::DenseRational;

    /// sym-c140553d-recon Option B (B3): `g / K` in normal form is the
    /// function the scaled images came from, for the true `K` and any other.
    #[test]
    fn b3_unscale_returns_the_function_of_the_scaled_images() {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let int = |values: &[i64]| values.iter().map(|&v| Integer::from(v)).collect::<Vec<_>>();
        let f = context.coefficient_fixture("(3*d^2-7)/((2*d-3)*(5*d+1)*(d^2+11))");
        // K_int = (2 d - 3)(5 d + 1) = 10 d^2 - 13 d - 3: g = (3 d^2 - 7) / (d^2 + 11).
        let g = context.coefficient_fixture("(3*d^2-7)/(d^2+11)");
        assert_eq!(unscale(&context, g, &int(&[-3, -13, 10])), Some(f.clone()));
        // Another K: g = f (d + 2).
        let g = context.coefficient_fixture("(3*d^2-7)*(d+2)/((2*d-3)*(5*d+1)*(d^2+11))");
        assert_eq!(unscale(&context, g, &int(&[2, 1])), Some(f));
        assert_eq!(
            unscale(&context, context.zero(), &int(&[-3, -13, 10])),
            Some(context.zero())
        );
    }

    /// Images of fixed rational functions, with scripted bad behaviour by
    /// image index (in the order the driver requests them).
    struct Scripted {
        functions: Vec<DenseRational>,
        produced: usize,
        unusable: Vec<usize>,
        /// Leading numerator coefficient dropped (an unlucky prime).
        degree_drop: Vec<usize>,
        /// A different structure (e.g. a spurious zero erasure).
        odd_structure: Vec<usize>,
        /// Unrelated values at every prime.
        garbage: bool,
        verifications: usize,
        /// `round_minimum`, `prefetch_verification`, and the sizes of the
        /// image requests.
        minimum: usize,
        prefetch: bool,
        requests: Vec<usize>,
        /// T3: ask for the frozen rationals, and what was learned per round.
        wants: bool,
        learned: Vec<Vec<(Option<(usize, usize)>, Vec<Option<Rational>>)>>,
        /// B4 / B5: the numerator lifts asked for, and the reused values and
        /// the Taylor forms learned per round.
        reuse: NumeratorReuse,
        reused: Vec<usize>,
        forms: Vec<Vec<bool>>,
        /// Verify as the sampled source does (`Checked`: the refuting
        /// prime is not a reconstruction image) instead of full images.
        checked: bool,
        /// `Checked` rejections: the learned rounds before each, and the
        /// rejected terminals.
        rejected: Vec<(usize, Vec<usize>)>,
    }

    impl Scripted {
        fn new(context: &CoefficientContext, functions: &[&str]) -> Self {
            Self {
                functions: functions
                    .iter()
                    .map(|text| DenseRational::from_coefficient(&context.coefficient_fixture(text)))
                    .collect(),
                produced: 0,
                unusable: vec![],
                degree_drop: vec![],
                odd_structure: vec![],
                garbage: false,
                verifications: 0,
                minimum: 1,
                prefetch: false,
                requests: vec![],
                wants: false,
                learned: vec![],
                reuse: NumeratorReuse::default(),
                reused: vec![],
                forms: vec![],
                checked: false,
                rejected: vec![],
            }
        }

        fn image(&self, prime: u64, function: &DenseRational, index: usize) -> Image {
            let f = Zp64::new(prime);
            let reduce = |values: &[Integer]| -> Poly {
                let mut poly: Poly = values.iter().map(|c| field::reduce(&f, c)).collect();
                field::trim(&f, &mut poly);
                poly
            };
            let mut numerator = reduce(&function.numerator);
            let mut denominator = reduce(&function.denominator);
            let lead = f.inv(denominator.last().unwrap());
            for c in numerator.iter_mut().chain(denominator.iter_mut()) {
                *c = f.mul(&*c, &lead);
            }
            if self.garbage {
                numerator[0] = f.to_element((prime ^ index as u64) % 1_000_003);
            }
            if self.degree_drop.contains(&index) {
                numerator.pop();
            }
            image_from(&f, &numerator, &denominator)
        }
    }

    impl ImageSource for Scripted {
        type Structure = u8;
        type Error = ReductionError;

        fn images(
            &mut self,
            primes: &[u64],
            _: &Executor,
            _: &mut ModularStatistics,
        ) -> Result<Vec<Option<PrimeImages<u8>>>, ReductionError> {
            self.requests.push(primes.len());
            Ok(primes
                .iter()
                .map(|&prime| {
                    let index = self.produced;
                    self.produced += 1;
                    (!self.unusable.contains(&index)).then(|| PrimeImages {
                        structure: Arc::new(u8::from(self.odd_structure.contains(&index))),
                        terminals: self
                            .functions
                            .iter()
                            .map(|function| self.image(prime, function, index))
                            .collect(),
                    })
                })
                .collect())
        }

        fn round_minimum(&self, _: usize) -> usize {
            self.minimum
        }

        fn prefetch_verification(&self) -> bool {
            self.prefetch
        }

        fn wants_frozen(&self) -> bool {
            self.wants
        }

        fn learn(&mut self, frozen: &[Frozen<'_>]) {
            self.learned.push(
                frozen
                    .iter()
                    .map(|f| (f.degrees, f.values.to_vec()))
                    .collect(),
            );
            self.reused.push(frozen.iter().map(|f| f.reused).sum());
            self.forms.push(frozen.iter().map(|f| f.taylor.is_some()).collect());
        }

        fn numerator_reuse(&self) -> NumeratorReuse {
            self.reuse
        }

        fn verify(
            &mut self,
            primes: &[u64],
            _: &u8,
            candidates: &[&Candidate],
            executor: &Executor,
            statistics: &mut ModularStatistics,
        ) -> Result<Vec<Verification<u8>>, ReductionError> {
            self.verifications += primes.len();
            let checked = self.checked;
            let verifications: Vec<Verification<u8>> = self
                .images(primes, executor, statistics)?
                .into_iter()
                .zip(primes)
                .map(|(image, &prime)| match image {
                    None => Verification::Unusable,
                    Some(image) if checked => Verification::Checked {
                        disagreeing: candidates
                            .iter()
                            .zip(&image.terminals)
                            .enumerate()
                            .filter(|(_, (candidate, image))| !candidate.agrees(prime, image))
                            .map(|(t, _)| t)
                            .collect(),
                    },
                    Some(image) => Verification::Image(image),
                })
                .collect();
            for verification in &verifications {
                if let Verification::Checked { disagreeing } = verification
                    && !disagreeing.is_empty()
                {
                    self.rejected.push((self.learned.len(), disagreeing.clone()));
                }
            }
            Ok(verifications)
        }
    }

    const FUNCTIONS: [&str; 3] = [
        "(123456789012345678901*d^2-5*d+7)/(7*d+3)",
        "-11/13",
        "d^3/(2*d^2-9)",
    ];

    fn run(
        source: &mut Scripted,
        common: ModularCommon,
    ) -> Result<(Lifted<u8>, ModularStatistics), ReductionError> {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let mut statistics = ModularStatistics::default();
        let executor = Executor::new(common.threads)?;
        lift(source, &context, &common, &executor, &mut statistics)
            .map(|lifted| (lifted, statistics))
    }

    fn expected() -> Vec<Coefficient> {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        FUNCTIONS
            .iter()
            .map(|text| context.coefficient_fixture(text))
            .collect()
    }

    #[test]
    fn majority_rejects_unlucky_and_structurally_different_images() {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let mut source = Scripted::new(&context, &FUNCTIONS);
        source.unusable = vec![1];
        source.degree_drop = vec![0];
        source.odd_structure = vec![3];
        let (lifted, statistics) = run(&mut source, ModularCommon::default()).unwrap();
        assert_eq!(lifted.coefficients, expected());
        assert_eq!(*lifted.structure, 0);
        // Images 0 and 3 are outvoted, image 1 is unusable.
        assert_eq!(statistics.unlucky_images, 2);
        assert_eq!(statistics.unusable_primes, 1);
        assert_eq!(statistics.verification_primes, 1);
        assert_eq!(statistics.max_coefficient_bits, 67);
    }

    /// The driver checks the caller's budgets in every round, for every
    /// consumed prime and verification, and per lifted coefficient: a
    /// refused checkpoint anywhere returns the refusal (one or several
    /// threads), and the lift is unchanged otherwise.
    #[test]
    fn a_lift_stops_at_every_refused_checkpoint() {
        use crate::reduction::stopping::{Stopping, is_stop};
        let context = CoefficientContext::try_new(["d"]).unwrap();
        for threads in [1, 3] {
            let common = ModularCommon {
                threads,
                ..Default::default()
            };
            let clean = Stopping::armed(None);
            let mut source = Scripted::new(&context, &FUNCTIONS);
            let (lifted, statistics) = clean.run(|| run(&mut source, common)).unwrap();
            assert_eq!(lifted.coefficients, expected());
            let checkpoints = clean.seen();
            // A round, a prime and a job per coefficient for every image.
            assert!(
                checkpoints >= statistics.primes * (FUNCTIONS.len() + 1),
                "{threads}: {checkpoints}"
            );
            for stop_at in 1..=checkpoints {
                let stopping = Stopping::armed(Some(stop_at));
                let mut source = Scripted::new(&context, &FUNCTIONS);
                let Err(error) = stopping.run(|| run(&mut source, common)) else {
                    panic!("{threads}: checkpoint {stop_at} did not stop the lift");
                };
                assert!(is_stop(&error), "{threads} {stop_at}: {error}");
                if threads == 1 {
                    // Nothing runs past the refused checkpoint.
                    assert_eq!(stopping.seen(), stop_at);
                }
            }
        }
    }

    #[test]
    fn a_refuting_verification_reopens_the_lift() {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let mut clean = Scripted::new(&context, &FUNCTIONS);
        let (_, reference) = run(&mut clean, ModularCommon::default()).unwrap();
        // The first verification image has another structure.
        let mut source = Scripted::new(&context, &FUNCTIONS);
        source.odd_structure = vec![reference.primes];
        let (lifted, statistics) = run(&mut source, ModularCommon::default()).unwrap();
        assert_eq!(lifted.coefficients, expected());
        assert_eq!(statistics.verification_failures, 1);
        assert_eq!(statistics.verification_primes, 2);
        assert_eq!(source.verifications, 2);
    }

    #[test]
    fn inconsistent_images_fail_closed_at_the_prime_budget() {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let mut source = Scripted::new(&context, &FUNCTIONS);
        source.garbage = true;
        let error = run(
            &mut source,
            ModularCommon {
                max_primes: 12,
                ..Default::default()
            },
        )
        .err()
        .expect("never stable");
        assert!(matches!(error, ReductionError::ModularWeights { .. }));
        assert!(
            error
                .to_string()
                .contains("did not stabilize within 12 primes"),
            "{error}"
        );
        assert_eq!(source.produced, 12);
    }

    #[test]
    fn rounds_double_within_the_source_capacity() {
        const LARGE: [&str; 2] = [
            "(1234567890123456789012345678901234567890123456789012345678901234567890123456789*d+1)\
             /(98765432109876543210987654321098765432109876543210987654321*d-3)",
            "1/3",
        ];
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let mut sequential = Scripted::new(&context, &LARGE);
        let (reference, one) = run(&mut sequential, ModularCommon::default()).unwrap();
        let mut parallel = Scripted::new(&context, &LARGE);
        let (lifted, four) = run(
            &mut parallel,
            ModularCommon {
                threads: 4,
                ..Default::default()
            },
        )
        .unwrap();
        let expected: Vec<_> = LARGE
            .iter()
            .map(|text| context.coefficient_fixture(text))
            .collect();
        assert_eq!(reference.coefficients, expected);
        assert_eq!(lifted.coefficients, expected);
        // The same images are consumed; more threads only compute ahead.
        assert!(one.primes > 4, "{}", one.primes);
        assert_eq!(
            (one.primes, one.verification_primes, one.unlucky_images),
            (four.primes, four.verification_primes, four.unlucky_images)
        );
        assert_eq!((one.rounds, one.discarded_images), (one.primes, 0));
        assert!(four.rounds < one.rounds);
        assert_eq!(parallel.produced, four.primes + four.discarded_images + 1);
    }

    #[test]
    fn a_round_minimum_fills_the_first_round_without_changing_the_result() {
        const LARGE: [&str; 1] =
            ["(123456789012345678901234567890123456789*d+1)/(98765432109876543210*d-3)"];
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let mut doubling = Scripted::new(&context, &LARGE);
        let (reference, one) = run(
            &mut doubling,
            ModularCommon {
                threads: 4,
                ..Default::default()
            },
        )
        .unwrap();
        let mut filled = Scripted::new(&context, &LARGE);
        filled.minimum = 4;
        let (lifted, four) = run(
            &mut filled,
            ModularCommon {
                threads: 4,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(lifted.coefficients, reference.coefficients);
        assert_eq!(
            (one.primes, one.verification_primes),
            (four.primes, four.verification_primes)
        );
        // Rounds double from one image, or start at the minimum; the
        // capacity (the thread count) bounds both; the last request is the
        // verification prime.
        assert_eq!(doubling.requests[..3], [1, 1, 2]);
        assert_eq!(filled.requests[0], 4);
        assert!(
            filled.requests[..filled.requests.len() - 1]
                .iter()
                .all(|&n| n == 4)
        );
        assert!(four.rounds < one.rounds);
    }

    #[test]
    fn prefetched_verification_images_save_the_verification_round() {
        const LARGE: [&str; 2] = [
            "(123456789012345678901234567890123456789*d+1)/(98765432109876543210*d-3)",
            "d^2/(7*d+5)",
        ];
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let common = ModularCommon {
            threads: 4,
            verification_primes: 2,
            ..Default::default()
        };
        let mut plain = Scripted::new(&context, &LARGE);
        plain.minimum = 4;
        let (reference, before) = run(&mut plain, common).unwrap();
        let mut ahead = Scripted::new(&context, &LARGE);
        ahead.minimum = 4;
        ahead.prefetch = true;
        let (lifted, after) = run(&mut ahead, common).unwrap();
        assert_eq!(lifted.coefficients, reference.coefficients);
        // The same reconstruction and verification primes are consumed.
        assert_eq!(
            (
                before.primes,
                before.verification_primes,
                before.unlucky_images
            ),
            (
                after.primes,
                after.verification_primes,
                after.unlucky_images
            )
        );
        assert_eq!(before.verification_primes, 2);
        // Without prefetching the verification primes take a round of their
        // own; with it every request is a full round and verify is never
        // called.
        assert_eq!(plain.verifications, 2);
        assert_eq!(ahead.verifications, 0);
        assert!(
            ahead.requests.iter().all(|&n| n == 4),
            "{:?}",
            ahead.requests
        );
        assert_eq!(*plain.requests.last().unwrap(), 2);
        assert!(ahead.requests.len() <= plain.requests.len());
    }

    /// replay-io-simd-u32 Option C: by default the reconstruction stream is
    /// unchanged; `first` replaces its first prime by a 31-bit prime and
    /// `all` every prime, all distinct, below 2^31 and above 2^30; the
    /// verification stream never changes.
    #[test]
    fn the_u32_modes_draw_leading_31_bit_reconstruction_primes() {
        use super::super::lane::{U32_TEST, U32Mode};
        let seed = 0x5eed;
        let default = first_primes(seed, false, 6);
        let verification = first_primes(seed, true, 3);
        assert!(default.iter().all(|&p| p >= 1 << 62));
        for (mode, small) in [(U32Mode::First, 1), (U32Mode::All, 6), (U32Mode::Mutate, 6)] {
            U32_TEST.with(|m| m.set(Some(mode)));
            let primes = first_primes(seed, false, 6);
            assert_eq!(reconstruction_primes(seed, 6).unwrap(), primes);
            assert_eq!(first_primes(seed, true, 3), verification);
            U32_TEST.with(|m| m.set(None));
            assert!(primes[..small].iter().all(|&p| p > 1 << 30 && p < 1 << 31), "{primes:?}");
            assert!(primes[..small].windows(2).all(|w| w[0] < w[1]));
            assert_eq!(&primes[small..], &default[..6 - small]);
        }
        assert_eq!(first_primes(seed, false, 6), default);
    }

    /// The exact values a lift reconstructs for `text`: numerator
    /// coefficients over the leading denominator coefficient, then the
    /// non-leading denominator coefficients over it.
    fn exact_values(context: &CoefficientContext, text: &str) -> Vec<Rational> {
        let function = DenseRational::from_coefficient(&context.coefficient_fixture(text));
        if function.numerator.iter().all(|c| c.is_zero()) {
            return vec![];
        }
        let lead = function.denominator.last().unwrap().clone();
        let lower = function.denominator.len() - 1;
        function
            .numerator
            .iter()
            .chain(&function.denominator[..lower])
            .map(|c| Rational::from((c.clone(), lead.clone())))
            .collect()
    }

    fn with_early<T>(value: Option<&'static str>, run: impl FnOnce() -> T) -> T {
        EARLY_VERIFY_TEST.with(|v| v.set(value));
        let result = run();
        EARLY_VERIFY_TEST.with(|v| v.set(None));
        result
    }

    /// replay-recon-opt T2: `RUSTRED_LIFT_EARLY_VERIFY` values.
    #[test]
    fn early_verify_values_are_off_one_two_mutate_or_refused() {
        assert_eq!(EarlyVerify::parse(None), Ok(EarlyVerify::Off));
        assert_eq!(EarlyVerify::parse(Some("")), Ok(EarlyVerify::Off));
        assert_eq!(EarlyVerify::parse(Some("0")), Ok(EarlyVerify::Off));
        assert_eq!(
            EarlyVerify::parse(Some("1")),
            Ok(EarlyVerify::On {
                images: 1,
                margin_bits: 32
            })
        );
        assert_eq!(
            EarlyVerify::parse(Some("2")),
            Ok(EarlyVerify::On {
                images: 2,
                margin_bits: 32
            })
        );
        assert_eq!(
            EarlyVerify::parse(Some("mutate")),
            Ok(EarlyVerify::On {
                images: 1,
                margin_bits: 0
            })
        );
        for bad in ["on", "yes", "3", " 1"] {
            assert!(EarlyVerify::parse(Some(bad)).is_err(), "{bad}");
        }
        // the margin bound: |num| * den < modulus / 2^bits
        let modulus = Integer::from(1u64 << 40);
        let bound = margin_bound(&modulus, 32);
        assert_eq!(bound, Integer::from(256u64));
        assert!(within_margin(&Rational::from((-85, 3)), &bound));
        assert!(!within_margin(&Rational::from((-86, 3)), &bound));
        assert_eq!(margin_bound(&modulus, 0), modulus);
    }

    /// replay-recon-opt T2: within the margin a candidate is verified at
    /// once: one reconstruction prime fewer (two primes: the 67-bit
    /// coefficient of FUNCTIONS needs two), the same verification prime, the
    /// same rows; one image suffices for small constants (`1`), two with `2`.
    #[test]
    fn early_verification_saves_the_confirming_prime_with_the_same_rows() {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let mut source = Scripted::new(&context, &FUNCTIONS);
        let (reference, off) = run(&mut source, ModularCommon::default()).unwrap();
        assert_eq!(reference.coefficients, expected());
        assert_eq!((off.primes, off.verification_primes), (3, 1));
        for value in ["1", "2"] {
            let mut source = Scripted::new(&context, &FUNCTIONS);
            let (lifted, on) = with_early(Some(value), || run(&mut source, ModularCommon::default()))
                .unwrap();
            assert_eq!(lifted.coefficients, expected(), "{value}");
            assert_eq!(
                (on.primes, on.verification_primes, on.verification_failures),
                (2, 1, 0),
                "{value}"
            );
        }
        // Small constants alone: one image (`1`) or two (`2`, as off).
        const SMALL: [&str; 3] = ["-11/13", "0", "(3*d-1)/(d+5)"];
        let small: Vec<_> = SMALL.iter().map(|t| context.coefficient_fixture(t)).collect();
        for (value, primes) in [(None, 2), (Some("1"), 1), (Some("2"), 2)] {
            let mut source = Scripted::new(&context, &SMALL);
            let (lifted, stats) =
                with_early(value, || run(&mut source, ModularCommon::default())).unwrap();
            assert_eq!(lifted.coefficients, small, "{value:?}");
            assert_eq!((stats.primes, stats.verification_failures), (primes, 0), "{value:?}");
        }
    }

    /// replay-recon-opt T2 mutant: an early candidate made wrong (its first
    /// rational moved by one) is refuted by the disjoint verification prime;
    /// only the disagreeing coefficient re-opens, its CRT residues are kept
    /// (the next reconstruction prime restabilises it: exactly one prime more
    /// than a clean early lift, no restart), and the rows are exact. The
    /// margin-0 mutant (`mutate`) gives the same rows. Both with one and
    /// several threads.
    #[test]
    fn a_wrong_early_candidate_is_refuted_and_the_lift_recovers_exactly() {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        for threads in [1, 3] {
            let common = ModularCommon {
                threads,
                ..Default::default()
            };
            for checked in [false, true] {
                let mut clean = Scripted::new(&context, &FUNCTIONS);
                clean.checked = checked;
                let (_, early) = with_early(Some("1"), || run(&mut clean, common)).unwrap();
                PERTURB_EARLY_TEST.with(|n| n.set(1));
                let mut source = Scripted::new(&context, &FUNCTIONS);
                source.checked = checked;
                let (lifted, stats) = with_early(Some("1"), || run(&mut source, common)).unwrap();
                let case = format!("threads {threads}, checked {checked}");
                assert_eq!(PERTURB_EARLY_TEST.with(|n| n.replace(0)), 0, "{case}: perturbed");
                assert_eq!(lifted.coefficients, expected(), "{case}");
                assert_eq!(stats.verification_failures, 1, "{case}");
                assert_eq!(stats.verification_primes, early.verification_primes + 1, "{case}");
                // The refuted coefficient re-opens and the next
                // reconstruction prime restabilises it (a refuting full image
                // is also absorbed, a `Checked` one, the sampled source's, is
                // not): exactly one prime more, the CRT state kept.
                assert_eq!(stats.primes, early.primes + 1, "{case}");
            }
            let mut mutated = Scripted::new(&context, &FUNCTIONS);
            let (lifted, _) = with_early(Some("mutate"), || run(&mut mutated, common)).unwrap();
            assert_eq!(lifted.coefficients, expected(), "{threads} mutate");
        }
        // A perturbed candidate before each of three verifications (large
        // coefficients over several primes): every one is refuted, the rows
        // stay exact.
        const LARGE: [&str; 2] = [
            "(1234567890123456789012345678901234567890123456789012345678901234567890123456789*d+1)\
             /(98765432109876543210987654321098765432109876543210987654321*d-3)",
            "1/3",
        ];
        let large: Vec<_> = LARGE.iter().map(|t| context.coefficient_fixture(t)).collect();
        PERTURB_EARLY_TEST.with(|n| n.set(3));
        let mut source = Scripted::new(&context, &LARGE);
        let (lifted, stats) =
            with_early(Some("1"), || run(&mut source, ModularCommon::default())).unwrap();
        assert_eq!(PERTURB_EARLY_TEST.with(|n| n.replace(0)), 0);
        assert_eq!(lifted.coefficients, large);
        assert_eq!(stats.verification_failures, 3);
    }

    /// replay-recon-opt T3: a source that asks learns before every round the
    /// rationals the leading group froze; every frozen rational is exact (no
    /// false freeze on these functions), freezing only grows, and the rows
    /// are unchanged. Without the request nothing is learned.
    #[test]
    fn frozen_rationals_reach_the_source_and_are_exact() {
        const LARGE: [&str; 3] = [
            "(123456789012345678901234567890123456789*d^2+7*d+1)/(98765432109876543210*d-3)",
            "d^2/(7*d+5)",
            "0",
        ];
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let exact: Vec<Vec<Rational>> = LARGE.iter().map(|t| exact_values(&context, t)).collect();
        let mut plain = Scripted::new(&context, &LARGE);
        let (reference, _) = run(&mut plain, ModularCommon::default()).unwrap();
        assert!(plain.learned.is_empty());
        let mut source = Scripted::new(&context, &LARGE);
        source.wants = true;
        let (lifted, _) = run(&mut source, ModularCommon::default()).unwrap();
        assert_eq!(lifted.coefficients, reference.coefficients);
        assert!(source.learned.len() >= 2, "{}", source.learned.len());
        let mut previous = 0;
        for round in &source.learned {
            assert_eq!(round.len(), LARGE.len());
            let mut count = 0;
            for ((degrees, values), exact) in round.iter().zip(&exact) {
                if degrees.is_none() {
                    assert!(values.is_empty());
                    continue;
                }
                assert_eq!(values.len(), exact.len());
                for (value, exact) in values.iter().zip(exact) {
                    if let Some(value) = value {
                        assert_eq!(value, exact);
                        count += 1;
                    }
                }
            }
            assert!(count >= previous);
            previous = count;
        }
        // the small values froze after the first image, the large one later
        let first = &source.learned[0];
        assert!(first[1].1.iter().all(Option::is_some));
        assert!(first[0].1[0].is_none());
        let last = source.learned.last().unwrap();
        assert!(last[0].1.iter().all(Option::is_some));
    }

    /// sym-5a9c-b4b5 B4: values sharing a large scalar denominator (about
    /// 2^120; the numerators about 2^150).
    const B4_SCALAR: [&str; 3] = [
        "(7+1427247692705959881058285969449495136382746771*d\
         +1427247692705959881058285969449495136382746773*d^2)/1329227995784915872903807060280345027",
        "d^2/(7*d+5)",
        "0",
    ];

    /// sym-5a9c-b4b5 B4: numerator values sharing a large scalar denominator
    /// (about 2^120; the numerators about 2^150): with B4 the lift needs
    /// fewer reconstruction primes and gives the same rows, the reused values
    /// reach the source and are exact; with every reused value moved by one
    /// (`mutate`) the rows are the same and the wrong candidates (stable by
    /// repetition: the same wrong values are reused at the next image) are
    /// refuted at a verification prime.
    #[test]
    fn b4_a_frozen_scalar_denominator_saves_primes_and_wrong_reuse_is_refuted() {
        const SCALAR: [&str; 3] = B4_SCALAR;
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let exact: Vec<Vec<Rational>> = SCALAR.iter().map(|t| exact_values(&context, t)).collect();
        let mut plain = Scripted::new(&context, &SCALAR);
        plain.wants = true;
        let (reference, plain_statistics) = run(&mut plain, ModularCommon::default()).unwrap();
        assert_eq!(plain.reused.iter().sum::<usize>(), 0);
        let mut source = Scripted::new(&context, &SCALAR);
        source.wants = true;
        source.reuse.denominator = true;
        REUSE_COUNTS_TEST.with(|c| c.set(ReuseCounts::default()));
        let (lifted, statistics) = run(&mut source, ModularCommon::default()).unwrap();
        let ReuseCounts {
            values,
            verified,
            refuted,
            ..
        } = REUSE_COUNTS_TEST.with(|c| c.replace(ReuseCounts::default()));
        assert_eq!(lifted.coefficients, reference.coefficients);
        assert!(
            statistics.primes < plain_statistics.primes,
            "B4 {} vs T3 {} reconstruction primes",
            statistics.primes,
            plain_statistics.primes
        );
        assert!(values > 0 && source.reused.iter().sum::<usize>() > 0, "{values} {:?}", source.reused);
        assert_eq!(refuted, 0);
        assert_eq!(statistics.verification_failures, 0);
        let b4_primes = statistics.primes;
        for round in &source.learned {
            for ((_, values), exact) in round.iter().zip(&exact) {
                for (value, exact) in values.iter().zip(exact) {
                    if let Some(value) = value {
                        assert_eq!(value, exact);
                    }
                }
            }
        }
        // mutate: every reused value moved by one
        let mut mutated = Scripted::new(&context, &SCALAR);
        mutated.wants = true;
        mutated.reuse = NumeratorReuse {
            denominator: true,
            mutate_denominator: true,
            ..NumeratorReuse::default()
        };
        let (lifted, statistics) = run(&mut mutated, ModularCommon::default()).unwrap();
        let ReuseCounts {
            values,
            verified: verified_mutated,
            refuted,
            ..
        } = REUSE_COUNTS_TEST.with(|c| c.replace(ReuseCounts::default()));
        assert_eq!(lifted.coefficients, reference.coefficients);
        assert!(values > 0);
        assert!(verified_mutated > 0 && refuted == verified_mutated, "{verified_mutated} {refuted}");
        assert!(statistics.verification_failures > 0);
        eprintln!(
            "b4: reconstruction primes {b4_primes} (T3 {}), candidates with reuse verified {verified}; \
             mutated: {values} reused values, {refuted} of {verified_mutated} refuted, {} reconstruction primes",
            plain_statistics.primes, statistics.primes
        );
    }

    /// B5 (sym-5a9c-b4b5): a dense polynomial of degree 40 with short Taylor
    /// coefficients around -6 (long monomial ones) gets a form without
    /// unknowns at the first image, so its candidate is the expansion,
    /// confirmed by the next image: fewer reconstruction primes than T3, the
    /// same values, every learned form handed on; the same numerator over a
    /// monic quadratic gets forms too (the numerator part of its values); the
    /// low-degree rational function beside them gets none. With the constant
    /// of every form moved by one
    /// (`mutate`) the values are the same and no expanded candidate survives
    /// a verification prime.
    #[test]
    fn b5_a_taylor_form_without_unknowns_saves_primes_and_a_wrong_one_is_refuted() {
        let shifted: Vec<String> = (0..=40).map(|k| format!("{}*(d+6)^{k}", k % 9 + 1)).collect();
        let dense = shifted.join("+");
        let over = format!("({dense})/(d^2+3*d+5)");
        let functions = [dense.as_str(), "d^2/(7*d+5)", "0", over.as_str()];
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let mut plain = Scripted::new(&context, &functions);
        plain.wants = true;
        let (reference, plain_statistics) = run(&mut plain, ModularCommon::default()).unwrap();
        assert!(!plain.forms.iter().flatten().any(|&f| f));
        let mut source = Scripted::new(&context, &functions);
        source.wants = true;
        source.reuse.taylor = true;
        REUSE_COUNTS_TEST.with(|c| c.set(ReuseCounts::default()));
        let (lifted, statistics) = run(&mut source, ModularCommon::default()).unwrap();
        let counts = REUSE_COUNTS_TEST.with(|c| c.replace(ReuseCounts::default()));
        assert_eq!(lifted.coefficients, reference.coefficients);
        assert!(
            statistics.primes < plain_statistics.primes,
            "B5 {} vs T3 {} reconstruction primes",
            statistics.primes,
            plain_statistics.primes
        );
        assert!(counts.forms > 0 && counts.expanded > 0, "{counts:?}");
        assert_eq!(source.forms.iter().flatten().filter(|&&f| f).count(), counts.forms, "{counts:?}");
        assert!(source.forms.iter().any(|round| round.get(3) == Some(&true)), "no form over the denominator");
        assert!(!source.forms.iter().any(|round| round.get(1) == Some(&true)));
        assert_eq!((counts.refuted, counts.expanded_refuted, statistics.verification_failures), (0, 0, 0));
        let mut mutated = Scripted::new(&context, &functions);
        mutated.wants = true;
        mutated.reuse = NumeratorReuse {
            taylor: true,
            mutate_taylor: true,
            ..NumeratorReuse::default()
        };
        let (lifted, mutated_statistics) = run(&mut mutated, ModularCommon::default()).unwrap();
        let wrong = REUSE_COUNTS_TEST.with(|c| c.replace(ReuseCounts::default()));
        assert_eq!(lifted.coefficients, reference.coefficients);
        assert!(wrong.expanded > 0, "{wrong:?}");
        assert_eq!(wrong.expanded_refuted, wrong.expanded_verified, "{wrong:?}");
        eprintln!(
            "b5: reconstruction primes {} (T3 {}), {counts:?}; mutated: {wrong:?}, {} reconstruction primes",
            statistics.primes, plain_statistics.primes, mutated_statistics.primes
        );
    }

    /// sym-5a9c-b4b5 (review steer): a candidate a verification prime rejects
    /// with B4 or B5 on is not reused: the next round hands the source
    /// nothing the rejected lift derived (no frozen value, no Taylor form),
    /// no later round a wrong value or a form of it, and the rows are exact.
    /// For wrong reused values (`mutate`, the candidate stable by
    /// repetition), for a perturbed early candidate (T2) and for wrong Taylor
    /// forms (`mutate`: the same wrong expansion at the next image), all
    /// rejected at a `Checked` verification (the sampled source's: the
    /// refuting prime is no reconstruction image).
    #[test]
    fn b4_a_rejected_hypothesis_is_not_handed_on() {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let common = ModularCommon {
            threads: 1,
            ..Default::default()
        };
        let reuse = |mutate: bool| {
            let mut reuse = NumeratorReuse::default();
            reuse.denominator = true;
            reuse.mutate_denominator = mutate;
            reuse
        };
        let shifted: Vec<String> = (0..=40).map(|k| format!("{}*(d+6)^{k}", k % 9 + 1)).collect();
        let dense = shifted.join("+");
        let taylor = [dense.as_str(), "d^2/(7*d+5)", "0"];
        let mut wrong_forms = NumeratorReuse::default();
        wrong_forms.taylor = true;
        wrong_forms.mutate_taylor = true;
        let cases: [(&str, &[&str], NumeratorReuse, Option<&'static str>, usize); 3] = [
            ("b4 mutate", &B4_SCALAR, reuse(true), None, 0),
            ("b4 early perturbed", &FUNCTIONS, reuse(false), Some("1"), 1),
            ("b5 mutate", &taylor, wrong_forms, None, 0),
        ];
        for (case, functions, reuse, early, perturb) in cases {
            let exact: Vec<Vec<Rational>> = functions.iter().map(|t| exact_values(&context, t)).collect();
            let mut plain = Scripted::new(&context, functions);
            let (reference, _) = with_early(early, || run(&mut plain, common)).unwrap();
            let mut source = Scripted::new(&context, functions);
            source.wants = true;
            source.checked = true;
            source.reuse = reuse;
            PERTURB_EARLY_TEST.with(|n| n.set(perturb));
            let (lifted, statistics) = with_early(early, || run(&mut source, common)).unwrap();
            assert_eq!(PERTURB_EARLY_TEST.with(|n| n.replace(0)), 0, "{case}: perturbed");
            assert_eq!(lifted.coefficients, reference.coefficients, "{case}");
            assert!(statistics.verification_failures > 0, "{case}");
            let (round, rejected) = source.rejected.first().cloned().expect("a rejection");
            let next = source.learned.get(round).expect("a round after the rejection");
            for &t in &rejected {
                assert!(next[t].1.iter().all(Option::is_none), "{case}: terminal {t} handed on {:?}", next[t]);
                assert!(
                    source.forms[round..].iter().all(|forms| !forms[t]),
                    "{case}: a Taylor form of terminal {t} handed on"
                );
                for (k, learned) in source.learned[round..].iter().enumerate() {
                    for (value, exact) in learned[t].1.iter().zip(&exact[t]) {
                        assert!(value.as_ref().is_none_or(|v| v == exact), "{case}: round {k}, terminal {t}");
                    }
                }
            }
            eprintln!(
                "{case}: {} rejections (first after round {round}: terminals {rejected:?}), {} verification \
                 failures, {} rounds learned",
                source.rejected.len(),
                statistics.verification_failures,
                source.learned.len()
            );
        }
    }
}
