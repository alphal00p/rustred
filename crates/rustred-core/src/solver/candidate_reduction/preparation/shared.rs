//! Common admission for legacy single-owner and immutable owner-library users.
use super::super::model::{
    CandidateFamilyAdmission, CandidateReductionError, LazyRuleBody, PreparedPolynomial, PreparedRule, PreparedTerm,
    RuleBody, RuleBodyLoader,
};
use crate::algebra::{IndexedCoefficientContext, IndexedPolynomial};
use crate::family::{IntegralFamily, IntegralKey};
use crate::foundry::artifact::SourcePortAudit;
use crate::identity::ParametricIbpGenerator;
use crate::reduction::ReductionLimits;
use crate::sector::{OrderingPolicy, zero};
use crate::solver::{Integral, IntegralOrder, SectorRule, SectorSolution, SourceSystem};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::Hash;
use std::sync::Arc;

fn invalid_input(error: impl std::error::Error + 'static) -> CandidateReductionError {
    match crate::reduction::resource_limit_error(&error) {
        Some(resource) => crate::reduction::ReductionError::Resources(resource.clone()).into(),
        None => CandidateReductionError::InvalidInput(error.to_string()),
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;
    use crate::algebra::CoefficientContext;
    use crate::family::AffineDenominator;
    use std::time::Duration;
    use symbolica::utils::resources::{ResourceBudget, ResourceLimitError, ResourceLimits};

    #[test]
    fn owner_source_preparation_preserves_transient_resource_failures() {
        let context = CoefficientContext::new(["d"]);
        let family = IntegralFamily::new(
            "owner-resource-test",
            vec!["k".into()],
            vec![],
            context.clone(),
            context.parameter("d").unwrap(),
            vec![AffineDenominator::new(
                context.integer(-1),
                vec![context.one()],
            )],
            vec![],
            vec![context.zero()],
        )
        .unwrap();
        let budget = ResourceBudget::new(ResourceLimits {
            max_elapsed: Some(Duration::ZERO),
            ..Default::default()
        });
        let owner_error = budget
            .run(|| prepare_family::<1>(&family, vec![], Default::default()))
            .unwrap_err();
        let source_error = budget
            .run(|| SourceSystem::<1>::from_family(&family))
            .unwrap_err();
        for error in [&owner_error as &dyn std::error::Error, &source_error] {
            assert!(matches!(
                crate::reduction::resource_limit_error(error),
                Some(ResourceLimitError::Elapsed { .. })
            ));
        }
        let healthy = prepare_family::<1>(&family, vec![], Default::default()).unwrap();
        assert_eq!(healthy.context.index_count(), 1);
    }
}

#[cfg(test)]
std::thread_local! { pub(in crate::solver::candidate_reduction) static PREPARATION_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[derive(Debug)]
pub(in crate::solver::candidate_reduction) struct PreparedFamily<const N: usize> {
    pub context: IndexedCoefficientContext,
    pub index_variables: [usize; N],
    pub source_conditions: Vec<IndexedPolynomial>,
    pub zero_sectors: BTreeSet<[bool; N]>,
    pub zero_certificates: Vec<zero::Certificate>,
    pub sources: Arc<SourceSystem<N>>,
}
pub(in crate::solver::candidate_reduction) fn prepare_family<const N: usize>(
    family: &IntegralFamily,
    zero_certificates: Vec<zero::Certificate>,
    limits: ReductionLimits,
) -> Result<PreparedFamily<N>, CandidateReductionError> {
    prepare_family_with_admission(
        family,
        zero_certificates,
        limits,
        CandidateFamilyAdmission::unit_scale_for(family),
    )
}

/// As [`prepare_family`], under an explicit family-shape admission. Only the
/// unit-mass predicate differs between the policies; source preparation and
/// zero-certificate binding are identical.
pub(in crate::solver::candidate_reduction) fn prepare_family_with_admission<const N: usize>(
    family: &IntegralFamily,
    zero_certificates: Vec<zero::Certificate>,
    limits: ReductionLimits,
    admission: CandidateFamilyAdmission,
) -> Result<PreparedFamily<N>, CandidateReductionError> {
    if N == 0 || !crate::fits_storage(family.denominator_count(), N) {
        return Err(CandidateReductionError::InvalidInput(format!(
            "candidate arity {N} does not match family arity {}",
            family.denominator_count()
        )));
    }
    match admission {
        CandidateFamilyAdmission::UnitMassVacuum => {
            if family.external_count() != 0 {
                return Err(CandidateReductionError::UnsupportedFamily(
                    "the unit-mass vacuum admission requires a vacuum family".into(),
                ));
            }
            SourcePortAudit::<N>::validate_install_family(family).map_err(|error| {
                match crate::reduction::resource_limit_error(&error) {
                    Some(resource) => {
                        crate::reduction::ReductionError::Resources(resource.clone()).into()
                    }
                    None => CandidateReductionError::UnsupportedFamily(error.to_string()),
                }
            })?
        }
        CandidateFamilyAdmission::ParametricVacuum => {
            crate::foundry::artifact::validate_parametric_vacuum_family(family)
                .map_err(|e| CandidateReductionError::UnsupportedFamily(e.to_string()))?
        }
        CandidateFamilyAdmission::UnitScalePropagator => {
            crate::foundry::artifact::validate_unit_scale_propagator_family(family).map_err(
                |error| match crate::reduction::resource_limit_error(&error) {
                    Some(resource) => {
                        crate::reduction::ReductionError::Resources(resource.clone()).into()
                    }
                    None => CandidateReductionError::UnsupportedFamily(error.to_string()),
                },
            )?
        }
    }
    let generator = ParametricIbpGenerator::try_new(family).map_err(invalid_input)?;
    let context = generator.context().clone();
    let sources =
        SourceSystem::<N>::from_family_with_capacity(family, true).map_err(invalid_input)?;
    #[cfg(test)]
    PREPARATION_COUNT.with(|count| count.set(count.get() + 1));
    let source_conditions = sources
        .conditions()
        .iter()
        .cloned()
        .map(|p| context.admit_storage_polynomial_result_with_limits(p, limits.exact_algebra))
        .collect::<Result<Vec<_>, _>>()?;
    let mut zero_sectors = BTreeSet::new();
    for certificate in &zero_certificates {
        if certificate.family_fingerprint() != family.fingerprint()
            || certificate.raw_sector().arity() != family.denominator_count()
        {
            return Err(CandidateReductionError::InvalidInput(
                "zero certificate does not belong to the supplied family".into(),
            ));
        }
        for condition in certificate.domain().conditions() {
            let value = condition.polynomial().clone().into();
            family
                .coefficient_context()
                .validate_with_limits(&value, limits.exact_algebra)?;
            if condition.polynomial().is_zero() {
                return Err(CandidateReductionError::InvalidInput(
                    "zero certificate has an identically zero generic-domain condition".into(),
                ));
            }
        }
        let mask = std::array::from_fn(|i| {
            certificate
                .raw_sector()
                .active_bits()
                .get(i)
                .copied()
                .unwrap_or(false)
        });
        zero_sectors.insert(mask);
    }

    Ok(PreparedFamily {
        context,
        index_variables: *sources.index_variables(),
        source_conditions,
        zero_sectors,
        zero_certificates,
        sources: Arc::new(sources),
    })
}

/// As [`prepare_family`] for the p library only: unshifted families through the
/// existing [`CandidateFamilyAdmission::UnitScalePropagator`] predicate, families
/// with eps lines through the p-only `validate_shifted_p_family`. Source
/// preparation and zero-certificate binding are those of
/// [`prepare_family_with_admission`], which every other consumer goes through
/// and which keeps refusing shifted families.
pub(in crate::solver::candidate_reduction) fn prepare_shifted_p_family<const N: usize>(
    family: &IntegralFamily,
    zero_certificates: Vec<zero::Certificate>,
    limits: ReductionLimits,
) -> Result<PreparedFamily<N>, CandidateReductionError> {
    if family.power_shifts().iter().all(|shift| shift.is_zero()) {
        return prepare_family_with_admission(
            family,
            zero_certificates,
            limits,
            CandidateFamilyAdmission::UnitScalePropagator,
        );
    }
    if N == 0 || !crate::fits_storage(family.denominator_count(), N) {
        return Err(CandidateReductionError::InvalidInput(format!(
            "candidate arity {N} does not match family arity {}",
            family.denominator_count()
        )));
    }
    crate::foundry::artifact::validate_shifted_p_family(family).map_err(|error| {
        match crate::reduction::resource_limit_error(&error) {
            Some(resource) => crate::reduction::ReductionError::Resources(resource.clone()).into(),
            None => CandidateReductionError::UnsupportedFamily(error.to_string()),
        }
    })?;
    let generator = ParametricIbpGenerator::try_new(family).map_err(invalid_input)?;
    let context = generator.context().clone();
    let sources =
        SourceSystem::<N>::from_family_with_capacity(family, true).map_err(invalid_input)?;
    let source_conditions = sources
        .conditions()
        .iter()
        .cloned()
        .map(|p| context.admit_storage_polynomial_result_with_limits(p, limits.exact_algebra))
        .collect::<Result<Vec<_>, _>>()?;
    let mut zero_sectors = BTreeSet::new();
    for certificate in &zero_certificates {
        if certificate.family_fingerprint() != family.fingerprint()
            || certificate.raw_sector().arity() != family.denominator_count()
        {
            return Err(CandidateReductionError::InvalidInput(
                "zero certificate does not belong to the supplied family".into(),
            ));
        }
        for condition in certificate.domain().conditions() {
            let value = condition.polynomial().clone().into();
            family
                .coefficient_context()
                .validate_with_limits(&value, limits.exact_algebra)?;
            if condition.polynomial().is_zero() {
                return Err(CandidateReductionError::InvalidInput(
                    "zero certificate has an identically zero generic-domain condition".into(),
                ));
            }
        }
        zero_sectors.insert(std::array::from_fn(|i| {
            certificate
                .raw_sector()
                .active_bits()
                .get(i)
                .copied()
                .unwrap_or(false)
        }));
    }
    Ok(PreparedFamily {
        context,
        index_variables: *sources.index_variables(),
        source_conditions,
        zero_sectors,
        zero_certificates,
        sources: Arc::new(sources),
    })
}

pub(in crate::solver::candidate_reduction) struct PreparedRecords<const N: usize> {
    pub rules: BTreeMap<[bool; N], Vec<PreparedRule<N>>>,
    pub terminals: BTreeSet<IntegralKey>,
}

/// Bind solved metadata before discarding the source-port record. Concrete
/// descent checks during application are not a substitute for preserving the
/// mathematical order selected during generation.
pub(in crate::solver::candidate_reduction) fn validate_solution_order<const N: usize>(
    sector: &[bool; N],
    ordering: &OrderingPolicy,
    actual: &IntegralOrder<N>,
) -> Result<(), CandidateReductionError> {
    if actual.sector() != sector {
        return Err(CandidateReductionError::InvalidInput(
            "candidate solution sector differs from its declared record sector".into(),
        ));
    }
    let actual = actual
        .persisted_policy()
        .map_err(|error| CandidateReductionError::InvalidInput(error.to_string()))?;
    if &actual != ordering {
        return Err(CandidateReductionError::InvalidInput(
            "candidate solution mathematical order differs from its declared owner order".into(),
        ));
    }
    Ok(())
}

pub(in crate::solver::candidate_reduction) fn prepare_records<const N: usize>(
    shared: &PreparedFamily<N>,
    records: BTreeMap<[bool; N], SectorSolution<N>>,
    ordering: &OrderingPolicy,
    limits: ReductionLimits,
) -> Result<PreparedRecords<N>, CandidateReductionError> {
    let mut rules = BTreeMap::new();
    let mut terminals = BTreeSet::new();
    let mut ordinal = 0_usize;
    for (sector, solution) in records {
        validate_solution_order(&sector, ordering, &solution.order)?;
        let (prepared, finite) = prepare_batch(
            shared,
            sector,
            solution.rules,
            solution.finite_residuals,
            limits,
            &mut ordinal,
        )?;
        rules.insert(sector, prepared);
        terminals.extend(finite);
    }
    Ok(PreparedRecords { rules, terminals })
}

/// t162-export: equal coefficients and denominators of one prepared batch are
/// stored once (`Arc`), so the loaded form of a table grows with its distinct
/// values, not with its RHS terms. Interning only shares equal values.
///
/// memlow1: numerators, coefficient denominators and term denominators are
/// interned in one set (a coefficient denominator and its term denominator
/// are the same value); a lazy program keeps one set per chart across its
/// bodies ([`TermInterner::canonicalize`]).
#[derive(Default)]
pub(crate) struct TermInterner {
    /// Term (dispatch) denominators.
    polynomials: HashSet<Arc<IndexedPolynomial>>,
    /// Coefficient numerators and denominators.
    parts: HashSet<Arc<PreparedPolynomial>>,
}

/// memlow1: the polynomials shared by the bodies of one lazy chart, without a
/// global lock: one [`Shards`] per kind (term denominators, coefficient parts);
/// with `RUSTRED_P_COMPACT_TERMS=1` a coefficient part is compiled to its compact
/// form once, when it is first inserted.
pub(crate) struct SharedPolynomials {
    denominators: Shards<IndexedPolynomial>,
    parts: Shards<PreparedPolynomial>,
    /// Compile the coefficient parts (default: `RUSTRED_P_COMPACT_TERMS`).
    compact: bool,
}

impl Default for SharedPolynomials {
    fn default() -> Self {
        Self::with_compact(compact_terms())
    }
}

impl SharedPolynomials {
    /// An empty interner that compiles the coefficient parts when `compact`.
    pub(crate) fn with_compact(compact: bool) -> Self {
        Self {
            denominators: Shards::default(),
            parts: Shards::default(),
            compact,
        }
    }
}

/// 64 shards keyed by a hash computed outside any lock; a shard is locked only
/// to read the candidates of a hash and to insert, candidates are compared
/// outside it.
pub(crate) struct Shards<T> {
    shards: Box<[std::sync::Mutex<std::collections::HashMap<u64, Vec<Arc<T>>>>]>,
}

impl<T> Default for Shards<T> {
    fn default() -> Self {
        Self {
            shards: (0..64).map(|_| Default::default()).collect(),
        }
    }
}

/// A small Fx-style hasher for [`SharedPolynomials`] (hashing whole polynomials
/// with SipHash under a lock was the cost of the first version).
#[derive(Default)]
struct PolyHasher(u64);

impl std::hash::Hasher for PolyHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0_u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }
    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.write_u64(u64::from(value));
    }
    #[inline]
    fn write_u16(&mut self, value: u16) {
        self.write_u64(u64::from(value));
    }
    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.write_u64(u64::from(value));
    }
    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
    #[inline]
    fn write_i64(&mut self, value: i64) {
        self.write_u64(value as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

/// memlow1: `RUSTRED_P_COMPACT_TERMS=1` (with walk1's evaluation).
pub(crate) fn compact_terms() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("RUSTRED_P_COMPACT_TERMS").as_deref(),
            Ok("1" | "on" | "true")
        )
    })
}

impl<T: Hash + Eq> Shards<T> {
    /// Replace `slot` by the shard's equal value; a new value is inserted
    /// (through `prepare`, which may build a replacement of the same value).
    fn share(&self, slot: &mut Arc<T>, prepare: impl FnOnce(&Arc<T>) -> Option<Arc<T>>) {
        use std::hash::{Hash, Hasher};
        let mut hasher = PolyHasher::default();
        slot.hash(&mut hasher);
        let hash = hasher.finish();
        let shard = &self.shards[(hash >> 58) as usize];
        let candidates: Vec<Arc<T>> = shard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&hash)
            .cloned()
            .unwrap_or_default();
        if let Some(found) = candidates.iter().find(|c| ***c == **slot) {
            if !Arc::ptr_eq(found, slot) {
                *slot = Arc::clone(found);
            }
            return;
        }
        let mut map = shard.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(hash).or_default();
        // another loader may have inserted it meanwhile (rare): compare only
        // the candidates added since the read above
        if let Some(found) = entry[candidates.len()..].iter().find(|c| ***c == **slot) {
            *slot = Arc::clone(found);
        } else {
            if let Some(prepared) = prepare(slot) {
                *slot = prepared;
            }
            entry.push(Arc::clone(slot));
        }
    }
}

impl SharedPolynomials {

    /// memlow1: replace the polynomials of `terms` (prepared with a body's own
    /// interner) by the chart's equal ones, adding the new values: the bodies
    /// of one chart then share every repeated polynomial.
    pub(crate) fn canonicalize<const N: usize>(&self, terms: &mut [PreparedTerm<N>]) {
        let compact = self.compact;
        let compile = |part: &Arc<PreparedPolynomial>| {
            (compact && part.compact.is_none())
                .then(|| Arc::new(PreparedPolynomial::compiled(part.raw.clone())))
        };
        for term in terms {
            self.parts.share(&mut term.numerator, compile);
            self.parts.share(&mut term.coefficient_denominator, compile);
            self.denominators.share(&mut term.denominator, |_| None);
        }
    }
}

fn intern<T: Hash + Eq>(set: &mut HashSet<Arc<T>>, value: T) -> Arc<T> {
    if let Some(found) = set.get(&value) {
        return Arc::clone(found);
    }
    let value = Arc::new(value);
    set.insert(Arc::clone(&value));
    value
}

/// batch 12c: a rule for [`prepare_batch_from`]: restored whole, or restored
/// without its right-hand side, which a [`RuleBodyLoader`] gives at first
/// use ([`LazyRuleBody`]).
pub(crate) enum StreamedRule<const N: usize> {
    Full(SectorRule<N>),
    Lazy(SectorRule<N>, LazyRhs<N>),
}

impl<const N: usize> From<SectorRule<N>> for StreamedRule<N> {
    fn from(rule: SectorRule<N>) -> Self {
        Self::Full(rule)
    }
}

/// batch 12c: the lazy right-hand side of a [`StreamedRule::Lazy`]; the
/// denominators are raw (distinct, first-appearance order) and are prepared
/// with the batch.
pub(crate) struct LazyRhs<const N: usize> {
    pub loader: Arc<dyn RuleBodyLoader<N>>,
    pub index: usize,
    pub len: usize,
    pub duplicate_shifts: usize,
    pub denominators: Vec<crate::algebra::CoefficientPolynomial>,
}

/// The prepared right-hand side of a rule with target `target` (the eager
/// preparation, and a lazy body's load): layout and shift checks, admission,
/// coefficients and denominators interned in `interner`.
pub(crate) fn prepare_terms<const N: usize>(
    context: &IndexedCoefficientContext,
    target: &Integral<N>,
    terms: Vec<crate::solver::Term<N, crate::algebra::Coefficient>>,
    limits: ReductionLimits,
    interner: &mut TermInterner,
) -> Result<Vec<PreparedTerm<N>>, CandidateReductionError> {
    let mut rhs = Vec::with_capacity(terms.len());
    for term in terms {
        if term
            .integral
            .powers()
            .iter()
            .zip(target.powers())
            .any(|(child, target)| child.is_symbolic() != target.is_symbolic())
        {
            return Err(CandidateReductionError::InvalidInput(
                "candidate RHS changes symbolic versus fixed coordinate layout".into(),
            ));
        }
        let denominator = context.admit_storage_polynomial_result_with_limits(
            term.coefficient.denominator.clone(),
            limits.exact_algebra,
        )?;
        let coefficient =
            context.admit_storage_result_with_limits(term.coefficient, limits.exact_algebra)?;
        let (numerator, coefficient_denominator) = coefficient.split_sealed();
        let mut shift = [0_i8; N];
        for (i, out) in shift.iter_mut().enumerate() {
            *out = i8::try_from(i64::from(term.integral[i].value()) - i64::from(target[i].value()))
                .map_err(|_| {
                    CandidateReductionError::InvalidInput(
                        "candidate RHS shift exceeds the i8 storage of a prepared term".into(),
                    )
                })?;
        }
        rhs.push(PreparedTerm {
            shift,
            numerator: intern(&mut interner.parts, PreparedPolynomial::new(numerator)),
            coefficient_denominator: intern(
                &mut interner.parts,
                PreparedPolynomial::new(coefficient_denominator),
            ),
            denominator: intern(&mut interner.polynomials, denominator),
        });
    }
    rhs.shrink_to_fit();
    Ok(rhs)
}

/// batch 12c: a term interner seeded with prepared denominators (a lazy
/// body shares its dispatch denominators).
pub(crate) fn term_interner_with(denominators: &[Arc<IndexedPolynomial>]) -> TermInterner {
    TermInterner {
        polynomials: denominators.iter().cloned().collect(),
        parts: HashSet::new(),
    }
}

/// Shared native conversion for complete records and source-bound partial jobs.
/// This helper confers no completeness or source authority on its caller.
pub(in crate::solver::candidate_reduction) fn prepare_batch<const N: usize>(
    shared: &PreparedFamily<N>,
    sector: [bool; N],
    source_rules: Vec<SectorRule<N>>,
    residuals: Vec<Integral<N>>,
    limits: ReductionLimits,
    ordinal: &mut usize,
) -> Result<(Vec<PreparedRule<N>>, BTreeSet<IntegralKey>), CandidateReductionError> {
    prepare_batch_from(
        shared,
        sector,
        source_rules.into_iter().map(Ok),
        residuals,
        limits,
        ordinal,
    )
}

/// [`prepare_batch`] over rules restored one at a time (t162-export): each
/// source rule is dropped once prepared, so the restored form of the whole
/// batch is never held next to the prepared one.
pub(in crate::solver::candidate_reduction) fn prepare_batch_from<
    const N: usize,
    R: Into<StreamedRule<N>>,
>(
    shared: &PreparedFamily<N>,
    sector: [bool; N],
    source_rules: impl IntoIterator<Item = Result<R, CandidateReductionError>>,
    residuals: Vec<Integral<N>>,
    limits: ReductionLimits,
    ordinal: &mut usize,
) -> Result<(Vec<PreparedRule<N>>, BTreeSet<IntegralKey>), CandidateReductionError> {
    let context = &shared.context;
    let mut interner = TermInterner::default();
    let mut terminals = BTreeSet::new();
    if shared.zero_sectors.contains(&sector) {
        return Err(CandidateReductionError::InvalidInput(
            "a solved sector record also has zero-sector evidence".into(),
        ));
    }
    for residual in residuals {
        if residual.powers().iter().any(|p| p.is_symbolic()) {
            return Err(CandidateReductionError::InvalidInput(
                "a symbolic residual is not a finite candidate terminal".into(),
            ));
        }
        let key = IntegralKey::try_new(
            residual
                .powers()
                .iter()
                .take(context.index_count())
                .map(|p| i64::from(p.value())),
        )
        .map_err(crate::reduction::ReductionError::IntegralKey)?;
        if key
            .powers()
            .iter()
            .zip(sector)
            .any(|(&n, active)| (n > 0) != active)
        {
            return Err(CandidateReductionError::InvalidInput(
                "finite candidate terminal does not belong to its sector record".into(),
            ));
        }
        terminals.insert(key);
    }
    let mut prepared = Vec::new();
    for rule in source_rules {
        let (rule, lazy) = match rule?.into() {
            StreamedRule::Full(rule) => (rule, None),
            StreamedRule::Lazy(rule, lazy) => (rule, Some(lazy)),
        };
        let candidate = rule.candidate;
        if !candidate.case.is_in_sector(&sector) || candidate.target != candidate.case.integral() {
            return Err(CandidateReductionError::InvalidInput(
                "candidate target is not its canonical case in the supplied sector".into(),
            ));
        }
        let equalities = if let Some(affine) = candidate.case.affine() {
            if affine.index_variables() != &shared.index_variables {
                return Err(CandidateReductionError::InvalidInput(
                    "candidate affine chart has a different index-variable map".into(),
                ));
            }
            affine
                .equations()
                .iter()
                .cloned()
                .map(|p| {
                    context.admit_storage_polynomial_result_with_limits(p, limits.exact_algebra)
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        let exceptions = rule
            .exceptions
            .branches
            .into_iter()
            .map(|branch| {
                branch
                    .into_iter()
                    .map(|p| {
                        context.admit_storage_polynomial_result_with_limits(p, limits.exact_algebra)
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<Vec<_>, _>>()?;
        let rhs = match lazy {
            None => RuleBody::eager(prepare_terms(
                context,
                &candidate.target,
                candidate.rhs,
                limits,
                &mut interner,
            )?),
            Some(lazy) => {
                if !candidate.rhs.is_empty() {
                    return Err(CandidateReductionError::InvalidInput(
                        "a lazy candidate rule carries its terms in its body only".into(),
                    ));
                }
                let denominators = lazy
                    .denominators
                    .into_iter()
                    .map(|denominator| {
                        context
                            .admit_storage_polynomial_result_with_limits(
                                denominator,
                                limits.exact_algebra,
                            )
                            .map(|denominator| intern(&mut interner.polynomials, denominator))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                RuleBody::lazy(LazyRuleBody {
                    loader: lazy.loader,
                    index: lazy.index,
                    len: lazy.len,
                    duplicate_shifts: lazy.duplicate_shifts,
                    denominators,
                })
            }
        };
        prepared.push(PreparedRule {
            ordinal: *ordinal,
            dispatch_policy: rule.dispatch_policy,
            fixed: *candidate.case.fixed(),
            case: candidate.case,
            equalities,
            exceptions,
            rhs,
        });
        *ordinal = ordinal.checked_add(1).ok_or_else(|| {
            CandidateReductionError::InvalidInput("candidate rule ordinal overflow".into())
        })?;
    }
    Ok((prepared, terminals))
}

#[cfg(test)]
mod shared_polynomials_tests {
    use std::sync::Arc;

    use super::{PreparedTerm, SharedPolynomials};
    use crate::algebra::{CoefficientContext, IndexedCoefficientContext};

    /// memlow1: the bodies of one chart share equal parts, and with the
    /// compact form on, each shared part carries a form that rebuilds to it.
    #[test]
    fn shared_parts_are_interned_and_compiled_once() {
        let base = CoefficientContext::new(["d"]);
        let c = IndexedCoefficientContext::try_new(&base, "shared-parts", 2).unwrap();
        let n0 = c.index(0).unwrap();
        let num = c.add(&n0, &c.integer(3)).unwrap();
        let den = c.add(&c.index(1).unwrap(), &c.integer(2)).unwrap();
        let coefficient = c.div(&num, &den).unwrap();
        let denominator = c.numerator_condition_with_limits(&den, Default::default()).unwrap();
        let term = || PreparedTerm::<2>::new([0, 0], Arc::new(coefficient.clone()), Arc::new(denominator.clone()));
        let mut first = vec![term()];
        let mut second = vec![term()];
        assert!(!Arc::ptr_eq(&first[0].coefficient_denominator, &second[0].coefficient_denominator));
        for compact in [false, true] {
            let shared = SharedPolynomials::with_compact(compact);
            shared.canonicalize(&mut first);
            shared.canonicalize(&mut second);
            assert!(Arc::ptr_eq(&first[0].numerator, &second[0].numerator));
            assert!(Arc::ptr_eq(&first[0].coefficient_denominator, &second[0].coefficient_denominator));
            assert!(Arc::ptr_eq(&first[0].denominator, &second[0].denominator));
            assert_eq!(first[0].coefficient(), coefficient);
            match first[0].compact_parts() {
                Some((n, d)) => {
                    assert!(compact);
                    assert_eq!(&n.rebuild(first[0].numerator.raw()), first[0].numerator.raw());
                    assert_eq!(&d.rebuild(first[0].coefficient_denominator.raw()), first[0].coefficient_denominator.raw());
                }
                None => assert!(!compact),
            }
            first = vec![term()];
            second = vec![term()];
        }
    }
}
