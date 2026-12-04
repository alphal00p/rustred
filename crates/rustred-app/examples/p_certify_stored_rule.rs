//! Opt-in exact certificates for a STORED written parametric row.
//!
//! This example never publishes a candidate and never uses an archived matrix
//! as coefficient authority. Ordinary IBPs are differentiated afresh from the
//! compiled family geometry. Every original column is retained: there is no
//! zero-sector census, quotient, or zero-unit-row shortcut.
//!
//! For R_T=1, P=I-e_T R_rest has inverse I+e_T R_rest. We reconstruct weights
//! of e_T in B=A P with the public projected source-weight API, then separately
//! multiply those weights by ORIGINAL A and require exact equality to R.
//! Membership is S2 only; input/witness poles, written regularity, guards,
//! source applicability, layers, descent and closure remain separate.

#![recursion_limit = "512"]

#[cfg(not(feature = "reconstruction"))]
fn main() {
    eprintln!("p_certify_stored_rule requires feature reconstruction");
    std::process::exit(2);
}

#[cfg(feature = "reconstruction")]
mod app {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::{self, File};
    use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use rustred::algebra::{
        Coefficient, ExactAlgebraLimits, IndexedCoefficient, IndexedCoefficientContext,
    };
    use rustred::family::{
        ContractionMomentum as Momentum, IntegralFamily, ScalarProductCoordinate,
    };
    use rustred::identity::{
        CompletedIbpSourceRows, IndexShift, IntegralShift, ParametricIbpGenerator,
        TranslatedSourceRequest,
    };
    use rustred::solver::{
        ProjectedSourceWeightEvent, ProjectedSourceWeightLimits,
        reconstruct_projected_source_weights,
    };
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};
    use symbolica::atom::AtomCore;
    use symbolica::domains::finite_field::{
        FiniteFieldCore, FiniteFieldElement, ToFiniteField, Zp64,
    };
    use symbolica::domains::rational_polynomial::{
        FromNumeratorAndDenominator, RationalPolynomialField,
    };
    use symbolica::domains::{Field, Ring, RingOps, SelfRing};
    use symbolica::prelude::{IntegerRing, Q, Rational, Z};
    use symbolica::tensors::sparse::{LuLMode, SparseMatrix, SparseRowReducer};

    type Result<T> = std::result::Result<T, String>;
    type RawRow = BTreeMap<Vec<i64>, IndexedCoefficient>;
    type Row = BTreeMap<IndexShift, IndexedCoefficient>;
    fn err(e: impl std::fmt::Display) -> String {
        e.to_string()
    }
    fn require(ok: bool, message: &str) -> Result<()> {
        if ok { Ok(()) } else { Err(message.into()) }
    }

    #[derive(Clone, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct Limits {
        pub max_input_bytes: usize,
        pub max_raw_rows: usize,
        pub max_columns: usize,
        pub max_coefficient_terms: usize,
        pub max_degree: u16,
        pub max_probes: usize,
        pub max_attempts: usize,
        pub max_primes: usize,
        pub max_cached_images: usize,
        pub max_cached_values: usize,
        pub max_weight_slots: usize,
        pub max_scout_points: usize,
    }
    impl Limits {
        fn arithmetic(&self) -> ExactAlgebraLimits {
            ExactAlgebraLimits {
                diagnostics_enabled: true,
                max_exponent: u16::MAX,
                max_polynomial_terms: self.max_coefficient_terms,
                max_term_operations: self.max_coefficient_terms.saturating_mul(16),
            }
        }
        fn projected(&self) -> ProjectedSourceWeightLimits {
            ProjectedSourceWeightLimits {
                arithmetic: self.arithmetic(),
                max_rows: self.max_raw_rows,
                max_columns: self.max_columns,
                max_input_nonzeros: self.max_coefficient_terms,
                max_coefficient_terms: self.max_coefficient_terms,
                max_degree: self.max_degree,
                max_probes: self.max_probes,
                max_attempts: self.max_attempts,
                max_primes: self.max_primes,
                max_cached_images: self.max_cached_images,
                max_cached_values: self.max_cached_values,
                max_weight_slots: self.max_weight_slots,
            }
        }
        fn validate(&self) -> Result<()> {
            require(
                self.max_input_bytes > 0
                    && self.max_raw_rows > 0
                    && self.max_columns > 0
                    && self.max_coefficient_terms > 0
                    && self.max_degree > 0
                    && self.max_probes > 0
                    && self.max_attempts > 0
                    && self.max_primes >= 2
                    && self.max_cached_images > 0
                    && self.max_cached_values > 0
                    && self.max_weight_slots > 0
                    && self.max_scout_points > 0,
                "invalid explicit resource limits",
            )
        }
    }
    #[derive(Clone, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct Origin {
        pub table: PathBuf,
        pub index: usize,
        pub byte_offset: u64,
        pub record_bytes: usize,
    }
    #[derive(Clone, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct Request {
        pub schema: String,
        pub family_file: PathBuf,
        pub origin: Origin,
        pub archive_frame: Option<PathBuf>,
        pub limits: Limits,
        #[serde(default)]
        pub source_support: Option<SourceSupport>,
        /// sym-gen (2026-11-13, opt-in; absent = unchanged behaviour): add EXACT ONE-TERM SYMMETRY ROWS
        /// e_y - e_{g y} as extra original source rows, built here from the table's `symmetry_group` record (read
        /// from the origin table at this address) and the presented family text: every element's slot images are
        /// RECOMPUTED from the family momenta and the element's matrix (the record's `action` is only compared),
        /// a row is formed at a stored NUMERIC chart seed y only when every slot with y_i != 0 is exact.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub symmetry_rows: Option<SymmetryRowsRequest>,
        /// sym-gen (opt-in, default false): a FULLY FIXED Case with zero recenter has a trivial frame (the raw pivot
        /// is the target key), so a numeric rule without `raw_pivot_encoded` is accepted. Implied by `symmetry_rows`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub numeric_case_frame: bool,
    }
    #[derive(Clone, Debug, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct SymmetryRowsRequest {
        pub byte_offset: u64,
        pub record_bytes: usize,
    }
    #[derive(Clone, Debug, Deserialize, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum SourceSupportMode {
        NumericCircuit,
    }
    #[derive(Clone, Debug, Deserialize, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum WeightSolver {
        DirectMinor,
    }
    #[derive(Clone, Debug, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct SourceSupport {
        pub mode: SourceSupportMode,
        pub max_rows: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub weight_solver: Option<WeightSolver>,
    }
    impl SourceSupport {
        fn validate(&self, limits: &Limits) -> Result<()> {
            require(
                self.max_rows > 0
                    && self.max_rows <= limits.max_raw_rows
                    && self.max_rows <= limits.max_weight_slots,
                "invalid numeric source-support row limit",
            )
        }
    }
    #[derive(Clone)]
    struct Case {
        fixed: Vec<Option<i64>>,
        equations: Vec<String>,
    }
    struct Template {
        differentiated_loop: usize,
        contraction: Momentum,
        divergence: bool,
        // derivative D_i.v: constant plus a linear combination of D_j.
        derivative: Vec<Vec<Coefficient>>,
    }
    struct Prepared {
        family: IntegralFamily,
        context: IndexedCoefficientContext,
        templates: Vec<Template>,
        completed: CompletedIbpSourceRows,
        external_indices: Vec<String>,
        variables: Vec<String>,
        family_text: String,
        family_digest: String,
    }
    fn count(v: &IndexedCoefficient) -> usize {
        v.raw().numerator.nterms() + v.raw().denominator.nterms()
    }
    fn coefficient_profile<'a>(values: impl IntoIterator<Item = &'a IndexedCoefficient>) -> Value {
        let mut nonzeros = 0usize;
        let mut terms = 0usize;
        let mut numerator_degree = 0u32;
        let mut denominator_degree = 0u32;
        for value in values {
            nonzeros += 1;
            terms += count(value);
            for (poly, maximum) in [
                (&value.raw().numerator, &mut numerator_degree),
                (&value.raw().denominator, &mut denominator_degree),
            ] {
                for powers in poly.exponents.chunks(poly.nvars().max(1)) {
                    *maximum = (*maximum).max(powers.iter().map(|v| u32::from(*v)).sum());
                }
            }
        }
        json!({"nonzeros":nonzeros,"numerator_plus_denominator_terms":terms,
            "max_numerator_total_degree":numerator_degree,"max_denominator_total_degree":denominator_degree})
    }
    fn charge(total: &mut usize, add: usize, maximum: usize) -> Result<()> {
        *total = total
            .checked_add(add)
            .ok_or("coefficient-term count overflow")?;
        require(
            *total <= maximum,
            "actual aggregate coefficient-term budget exceeded",
        )
    }
    fn poly_text(p: &rustred::algebra::CoefficientPolynomial, names: &[String]) -> String {
        if p.is_zero() {
            return "0".into();
        }
        p.coefficients
            .iter()
            .enumerate()
            .map(|(i, coefficient)| {
                let mut term = format!("({coefficient})");
                for (j, exponent) in p.exponents[i * p.nvars()..(i + 1) * p.nvars()]
                    .iter()
                    .enumerate()
                {
                    if *exponent != 0 {
                        term.push_str(&format!("*({})^{exponent}", names[j]));
                    }
                }
                term
            })
            .collect::<Vec<_>>()
            .join("+")
    }
    fn text(v: &IndexedCoefficient, names: &[String]) -> String {
        format!(
            "({})/({})",
            poly_text(&v.raw().numerator, names),
            poly_text(&v.raw().denominator, names)
        )
    }
    fn rewrite_indices(input: &str, names: &[String]) -> Result<String> {
        require(input.is_ascii(), "non-ASCII coefficient syntax unsupported")?;
        let b = input.as_bytes();
        let mut i = 0;
        let mut out = String::new();
        while i < b.len() {
            if b[i].is_ascii_alphabetic() || b[i] == b'_' {
                let start = i;
                i += 1;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                let token = &input[start..i];
                if token.starts_with('n')
                    && token.len() > 1
                    && token[1..].bytes().all(|c| c.is_ascii_digit())
                {
                    let index: usize = token[1..].parse().map_err(err)?;
                    let name = names.get(index).ok_or("index token out of range")?;
                    out.push_str(&format!("({name})"));
                } else {
                    out.push_str(token);
                }
            } else {
                out.push(char::from(b[i]));
                i += 1;
            }
        }
        Ok(out)
    }
    impl Prepared {
        fn parse(&self, value: &str, limits: &Limits) -> Result<IndexedCoefficient> {
            require(
                value.len() <= limits.max_input_bytes,
                "coefficient input byte limit",
            )?;
            self.context
                .parse_expression_with_limits(
                    &rewrite_indices(value, &self.external_indices)?,
                    limits.arithmetic(),
                )
                .map_err(err)
        }
        fn roundtrip(&self, value: &IndexedCoefficient, limits: &Limits) -> Result<()> {
            let restored = self.parse(&text(value, &self.variables), limits)?;
            require(
                restored.raw() == value.raw(),
                "non-injective coefficient variable transport",
            )
        }
    }

    fn scalar_expansion(
        f: &IntegralFamily,
        a: Momentum,
        b: Momentum,
        limits: &Limits,
    ) -> Result<Vec<Coefficient>> {
        let c = f.coefficient_context();
        let n = f.denominator_count();
        let mut out = vec![c.zero(); n + 1];
        if let (Momentum::External(i), Momentum::External(j)) = (a, b) {
            out[n] = f.external_gram()[i][j].clone();
            return Ok(out);
        }
        let coordinate = match (a, b) {
            (Momentum::Loop(i), Momentum::Loop(j)) => ScalarProductCoordinate::LoopLoop {
                left: i.min(j),
                right: i.max(j),
            },
            (Momentum::Loop(i), Momentum::External(j))
            | (Momentum::External(j), Momentum::Loop(i)) => ScalarProductCoordinate::LoopExternal {
                loop_index: i,
                external_index: j,
            },
            _ => unreachable!(),
        };
        let position = f
            .coordinates()
            .iter()
            .position(|x| *x == coordinate)
            .ok_or("missing scalar-product coordinate")?;
        for j in 0..n {
            out[j] = f.inverse_basis().expect("the basis inverse")[position][j].clone();
            let term = c
                .try_mul(&out[j], f.denominators()[j].constant(), limits.arithmetic())
                .map_err(err)?;
            out[n] = c
                .try_sub(&out[n], &term, limits.arithmetic())
                .map_err(err)?;
        }
        Ok(out)
    }
    fn prepare(family_text: String, limits: &Limits) -> Result<Prepared> {
        let family = rustred::node::driver::compile_family(&family_text)?;
        require(
            family.loop_count() > 0 && family.denominator_count() > 0,
            "empty family",
        )?;
        require(
            family.power_shifts().iter().all(|x| x.is_zero()),
            "EPS/shifted powers are unsupported",
        )?;
        let context = IndexedCoefficientContext::try_new(
            family.coefficient_context(),
            &format!("stored-rule-certificate-v1:{}", family.fingerprint()),
            family.denominator_count(),
        )
        .map_err(err)?;
        let external_indices = (0..family.denominator_count())
            .map(|i| {
                context
                    .index(i)
                    .map(|x| x.to_expression().to_canonical_string())
                    .map_err(err)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut variables = family.coefficient_context().parameter_names().to_vec();
        require(
            !variables
                .iter()
                .any(|x| x.starts_with('n') && x[1..].bytes().all(|c| c.is_ascii_digit())),
            "ambiguous family parameter/index names",
        )?;
        variables.extend((0..family.denominator_count()).map(|i| format!("n{i}")));
        let mut templates = Vec::new();
        let c = family.coefficient_context();
        for l in 0..family.loop_count() {
            let contractions = (0..family.external_count())
                .rev()
                .map(Momentum::External)
                .chain((0..family.loop_count()).map(Momentum::Loop));
            for v in contractions {
                let mut derivative = Vec::new();
                for denominator in family.denominators() {
                    let mut expansion = vec![c.zero(); family.denominator_count() + 1];
                    for (coordinate, coefficient) in
                        family.coordinates().iter().zip(denominator.coefficients())
                    {
                        let momenta: Vec<_> = match *coordinate {
                            ScalarProductCoordinate::LoopLoop { left, right } => {
                                let mut m = Vec::new();
                                if left == l {
                                    m.push(Momentum::Loop(right));
                                }
                                if right == l {
                                    m.push(Momentum::Loop(left));
                                }
                                m
                            }
                            ScalarProductCoordinate::LoopExternal {
                                loop_index,
                                external_index,
                            } => {
                                if loop_index == l {
                                    vec![Momentum::External(external_index)]
                                } else {
                                    vec![]
                                }
                            }
                        };
                        for momentum in momenta {
                            for (out, factor) in expansion
                                .iter_mut()
                                .zip(scalar_expansion(&family, momentum, v, limits)?)
                            {
                                let term = c
                                    .try_mul(coefficient, &factor, limits.arithmetic())
                                    .map_err(err)?;
                                *out = c.try_add(out, &term, limits.arithmetic()).map_err(err)?;
                            }
                        }
                    }
                    derivative.push(expansion);
                }
                templates.push(Template {
                    differentiated_loop: l,
                    contraction: v,
                    divergence: v == Momentum::Loop(l),
                    derivative,
                });
            }
        }
        // Public translated sources are used ONLY to obtain checked lattice
        // key objects. Their coefficients never enter the independently built A.
        let g = ParametricIbpGenerator::try_new(&family).map_err(err)?;
        let batch = g.prepare_ordinary_ibp().map_err(err)?;
        let rows = (0..batch.len()).map(|i| batch.generate(i)).collect();
        let completed = batch.complete(rows).map_err(err)?;
        let family_digest = blake3::hash(family_text.as_bytes()).to_hex().to_string();
        let result = Prepared {
            family,
            context,
            templates,
            completed,
            external_indices,
            variables,
            family_text,
            family_digest,
        };
        for i in 0..result.family.denominator_count() {
            result.roundtrip(&result.context.index(i).map_err(err)?, limits)?;
        }
        Ok(result)
    }

    fn evaluate_polynomial(
        p: &rustred::algebra::CoefficientPolynomial,
        substitutions: &[IndexedCoefficient],
        c: &IndexedCoefficientContext,
        limits: &Limits,
    ) -> Result<IndexedCoefficient> {
        require(p.nvars() == substitutions.len(), "polynomial map mismatch")?;
        let mut sum = c.zero();
        for (i, integer) in p.coefficients.iter().enumerate() {
            let mut term = c
                .parse_expression_with_limits(&integer.to_string(), limits.arithmetic())
                .map_err(err)?;
            for (value, exponent) in substitutions
                .iter()
                .zip(&p.exponents[i * p.nvars()..(i + 1) * p.nvars()])
            {
                let mut power = *exponent;
                let mut factor = value.clone();
                while power > 0 {
                    if power & 1 == 1 {
                        term = c
                            .mul_with_limits(&term, &factor, limits.arithmetic())
                            .map_err(err)?;
                    }
                    power >>= 1;
                    if power > 0 {
                        factor = c
                            .mul_with_limits(&factor, &factor, limits.arithmetic())
                            .map_err(err)?;
                    }
                }
            }
            sum = c
                .add_with_limits(&sum, &term, limits.arithmetic())
                .map_err(err)?;
        }
        Ok(sum)
    }
    fn substitute(
        value: &IndexedCoefficient,
        substitutions: &[IndexedCoefficient],
        p: &Prepared,
        limits: &Limits,
        conditions: &mut BTreeSet<String>,
    ) -> Result<IndexedCoefficient> {
        let numerator =
            evaluate_polynomial(&value.raw().numerator, substitutions, &p.context, limits)?;
        let denominator =
            evaluate_polynomial(&value.raw().denominator, substitutions, &p.context, limits)?;
        require(
            !denominator.is_zero(),
            "coefficient denominator vanishes identically on full Case",
        )?;
        if !denominator.raw().is_constant() {
            conditions.insert(text(&denominator, &p.variables));
        }
        p.context
            .div_with_limits(&numerator, &denominator, limits.arithmetic())
            .map_err(err)
    }
    fn case_substitution(
        case: &Case,
        p: &Prepared,
        limits: &Limits,
    ) -> Result<Vec<IndexedCoefficient>> {
        let n = p.context.index_count();
        let offset = p.family.coefficient_context().parameter_names().len();
        require(case.fixed.len() == n, "Case arity mismatch")?;
        let mut equations = case.equations.clone();
        for (i, value) in case.fixed.iter().enumerate() {
            if let Some(v) = value {
                equations.push(format!("n{i}-({v})"));
            }
        }
        let mut reducer = SparseRowReducer::new((n + 1).try_into().map_err(err)?, Q, LuLMode::None);
        for equation in &equations {
            let value = p.parse(equation, limits)?;
            require(
                value.raw().denominator.is_constant(),
                "nonconstant Case denominator unsupported",
            )?;
            let poly = &value.raw().numerator;
            let mut row = BTreeMap::<u32, Rational>::new();
            for (i, coefficient) in poly.coefficients.iter().enumerate() {
                let powers = &poly.exponents[i * poly.nvars()..(i + 1) * poly.nvars()];
                let total: u32 = powers.iter().map(|x| u32::from(*x)).sum();
                require(total <= 1, "nonlinear Case equations unsupported")?;
                let column = if total == 0 {
                    n
                } else {
                    let position = powers
                        .iter()
                        .position(|x| *x != 0)
                        .ok_or("empty affine monomial")?;
                    require(
                        position >= offset,
                        "parameter-dependent Case equation unsupported",
                    )?;
                    position - offset
                };
                let integer: i64 = coefficient
                    .to_string()
                    .parse()
                    .map_err(|_| "Case integer coefficient outside i64")?;
                let entry = row
                    .entry(column.try_into().map_err(err)?)
                    .or_insert(Rational::from(0));
                *entry = &*entry + &Rational::from(integer);
            }
            let (ids, values): (Vec<_>, Vec<_>) =
                row.into_iter().filter(|(_, v)| !Q.is_zero(v)).unzip();
            if reducer.add_row(&values, &ids) == Some(n as u32) {
                return Err("inconsistent full AND Case".into());
            }
        }
        let mut substitutions = Vec::new();
        for name in p.family.coefficient_context().parameter_names() {
            substitutions.push(
                p.context
                    .lift(
                        &p.family
                            .coefficient_context()
                            .parameter(name)
                            .ok_or("unknown base parameter")?,
                    )
                    .map_err(err)?,
            );
        }
        substitutions.extend(
            (0..n)
                .map(|i| p.context.index(i))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(err)?,
        );
        let u = reducer.u();
        for r in (0..u.nrows() as usize).rev() {
            let range = u.row_ptrs()[r]..u.row_ptrs()[r + 1];
            let ids = &u.col_idcs()[range.clone()];
            let values = &u.values()[range];
            if ids.is_empty() {
                continue;
            }
            let pivot = ids[0] as usize;
            require(pivot < n, "inconsistent Case pivot")?;
            let mut value = p.context.zero();
            for (&column, scalar) in ids.iter().zip(values).skip(1) {
                let scalar = p.parse(&scalar.to_string(), limits)?;
                let v = if column as usize == n {
                    p.context.one()
                } else {
                    substitutions[offset + column as usize].clone()
                };
                let term = p
                    .context
                    .mul_with_limits(&scalar, &v, limits.arithmetic())
                    .map_err(err)?;
                value = p
                    .context
                    .sub_with_limits(&value, &term, limits.arithmetic())
                    .map_err(err)?;
            }
            let pivot_value = p.parse(&values[0].to_string(), limits)?;
            substitutions[offset + pivot] = p
                .context
                .div_with_limits(&value, &pivot_value, limits.arithmetic())
                .map_err(err)?;
        }
        for equation in equations {
            require(
                substitute(
                    &p.parse(&equation, limits)?,
                    &substitutions,
                    p,
                    limits,
                    &mut BTreeSet::new(),
                )?
                .is_zero(),
                "Case substitution did not preserve every AND equation",
            )?;
        }
        Ok(substitutions)
    }

    fn check_recenter(
        case: &Case,
        recenter: &[i64],
        substitutions: &[IndexedCoefficient],
        p: &Prepared,
        limits: &Limits,
    ) -> Result<()> {
        let offset = p.variables.len() - p.context.index_count();
        let mut shifted = substitutions.to_vec();
        for (i, displacement) in recenter.iter().enumerate() {
            shifted[offset + i] = p
                .context
                .add_with_limits(
                    &shifted[offset + i],
                    &p.context.integer(*displacement),
                    limits.arithmetic(),
                )
                .map_err(err)?;
            require(
                case.fixed[i].is_none() || *displacement == 0,
                "recenter changes a fixed Case coordinate",
            )?;
        }
        for equation in &case.equations {
            require(
                substitute(
                    &p.parse(equation, limits)?,
                    &shifted,
                    p,
                    limits,
                    &mut BTreeSet::new(),
                )?
                .is_zero(),
                "recenter does not preserve the full affine AND Case",
            )?;
        }
        Ok(())
    }

    fn constant_integer(value: &IndexedCoefficient) -> Result<i64> {
        let n = &value.raw().numerator;
        let d = &value.raw().denominator;
        require(
            n.is_constant() && d.is_constant(),
            "integral power is not Case-base plus an integer",
        )?;
        if n.is_zero() {
            return Ok(0);
        }
        let a: i64 = n.coefficients[0].to_string().parse().map_err(err)?;
        let b: i64 = d.coefficients[0].to_string().parse().map_err(err)?;
        require(
            b != 0 && a % b == 0,
            "nonintegral integral-power displacement",
        )?;
        a.checked_div(b)
            .ok_or_else(|| "integral displacement overflow".into())
    }
    fn integral_parts(input: &str, arity: usize) -> Result<Vec<&str>> {
        require(
            input.starts_with("I(") && input.ends_with(')'),
            "unsupported integral syntax",
        )?;
        let values: Vec<_> = input[2..input.len() - 1]
            .split(',')
            .map(str::trim)
            .collect();
        require(values.len() == arity, "integral arity mismatch")?;
        Ok(values)
    }
    fn integral_offsets(
        input: &str,
        recenter: &[i64],
        substitutions: &[IndexedCoefficient],
        p: &Prepared,
        limits: &Limits,
    ) -> Result<Vec<i64>> {
        let n = p.context.index_count();
        let offset = p.variables.len() - n;
        require(recenter.len() == n, "recenter arity mismatch")?;
        integral_parts(input, n)?
            .into_iter()
            .enumerate()
            .map(|(i, expression)| {
                let raw = p
                    .context
                    .add_with_limits(
                        &p.parse(expression, limits)?,
                        &p.context.integer(recenter[i]),
                        limits.arithmetic(),
                    )
                    .map_err(err)?;
                let value = substitute(&raw, substitutions, p, limits, &mut BTreeSet::new())?;
                let displacement = p
                    .context
                    .sub_with_limits(&value, &substitutions[offset + i], limits.arithmetic())
                    .map_err(err)?;
                constant_integer(&displacement)
            })
            .collect()
    }
    fn add_raw(
        row: &mut RawRow,
        key: Vec<i64>,
        value: IndexedCoefficient,
        p: &Prepared,
        limits: &Limits,
    ) -> Result<()> {
        let value = if let Some(old) = row.remove(&key) {
            p.context
                .add_with_limits(&old, &value, limits.arithmetic())
                .map_err(err)?
        } else {
            value
        };
        if !value.is_zero() {
            row.insert(key, value);
        }
        Ok(())
    }
    #[derive(Clone, Serialize)]
    struct SourceDescriptor {
        original_ordinal: usize,
        stored_seed_ordinal: usize,
        raw_seed: String,
        written_frame_offset: Vec<i64>,
        differentiated_loop: usize,
        contraction: String,
    }
    fn sources(
        seeds: &[String],
        recenter: &[i64],
        substitutions: &[IndexedCoefficient],
        p: &Prepared,
        limits: &Limits,
        conditions: &mut BTreeSet<String>,
    ) -> Result<(
        Vec<RawRow>,
        Vec<SourceDescriptor>,
        BTreeSet<Vec<i64>>,
        Vec<Vec<i64>>,
    )> {
        let c = &p.context;
        let n = c.index_count();
        let index_offset = p.variables.len() - n;
        require(
            seeds
                .len()
                .checked_mul(p.templates.len())
                .ok_or("source-row count overflow")?
                <= limits.max_raw_rows,
            "raw source-row budget exceeded",
        )?;
        let mut rows = Vec::new();
        let mut descriptors = Vec::new();
        let mut universe = BTreeSet::new();
        let mut seed_offsets = Vec::new();
        for (seed_ordinal, seed) in seeds.iter().enumerate() {
            let offset = integral_offsets(seed, recenter, substitutions, p, limits)?;
            seed_offsets.push(offset.clone());
            let powers = (0..n)
                .map(|i| {
                    c.add_with_limits(
                        &substitutions[index_offset + i],
                        &c.integer(offset[i]),
                        limits.arithmetic(),
                    )
                    .map_err(err)
                })
                .collect::<Result<Vec<_>>>()?;
            for template in &p.templates {
                let mut row = RawRow::new();
                if template.divergence {
                    universe.insert(offset.clone());
                    let d = c
                        .lift_with_limits(p.family.dimension(), limits.arithmetic())
                        .map_err(err)?;
                    add_raw(&mut row, offset.clone(), d, p, limits)?;
                }
                for (i, expansion) in template.derivative.iter().enumerate() {
                    for (j, factor) in expansion.iter().enumerate() {
                        if factor.is_zero() {
                            continue;
                        }
                        let mut key = offset.clone();
                        key[i] = key[i].checked_add(1).ok_or("source shift overflow")?;
                        if j < n {
                            key[j] = key[j].checked_sub(1).ok_or("source shift overflow")?;
                        }
                        universe.insert(key.clone());
                        let factor = c
                            .lift_with_limits(factor, limits.arithmetic())
                            .map_err(err)?;
                        let value = c
                            .neg_with_limits(
                                &c.mul_with_limits(&powers[i], &factor, limits.arithmetic())
                                    .map_err(err)?,
                                limits.arithmetic(),
                            )
                            .map_err(err)?;
                        if !value.raw().denominator.is_constant() {
                            conditions.insert(poly_text(&value.raw().denominator, &p.variables));
                        }
                        add_raw(&mut row, key, value, p, limits)?;
                    }
                }
                descriptors.push(SourceDescriptor {
                    original_ordinal: rows.len(),
                    stored_seed_ordinal: seed_ordinal,
                    raw_seed: seed.clone(),
                    written_frame_offset: offset.clone(),
                    differentiated_loop: template.differentiated_loop,
                    contraction: match template.contraction {
                        Momentum::Loop(i) => format!("loop:{i}"),
                        Momentum::External(i) => format!("external:{i}"),
                    },
                });
                rows.push(row);
            }
        }
        require(
            universe.len() <= limits.max_columns,
            "original column-universe budget exceeded",
        )?;
        Ok((rows, descriptors, universe, seed_offsets))
    }
    fn public_keys(
        seed_offsets: &[Vec<i64>],
        p: &Prepared,
    ) -> Result<BTreeMap<Vec<i64>, IndexShift>> {
        let g = ParametricIbpGenerator::try_new(&p.family).map_err(err)?;
        let mut requests = Vec::new();
        let count = p.templates.len();
        for seed in seed_offsets {
            for ordinal in 0..count {
                requests.push(TranslatedSourceRequest::new(
                    ordinal,
                    IntegralShift::try_new(seed.iter().copied()).map_err(err)?,
                ));
            }
        }
        let batch = g
            .translate_selected_completed_source_rows(&p.completed, requests, Default::default())
            .map_err(err)?;
        let mut keys = BTreeMap::new();
        for source in batch.sources() {
            for key in source.terms().keys() {
                keys.insert(key.values().to_vec(), key.clone());
            }
        }
        Ok(keys)
    }
    fn convert_row(row: &RawRow, keys: &BTreeMap<Vec<i64>, IndexShift>) -> Result<Row> {
        row.iter().map(|(k,v)| Ok((keys.get(k).ok_or("UNKNOWN: public key transport does not contain an independently rebuilt column")?.clone(), v.clone()))).collect()
    }
    fn transform(
        row: &Row,
        target: &IndexShift,
        written: &Row,
        p: &Prepared,
        limits: &Limits,
    ) -> Result<Row> {
        let mut out = row.clone();
        let a = row.get(target).cloned().unwrap_or_else(|| p.context.zero());
        if a.is_zero() {
            return Ok(out);
        }
        for (key, value) in written {
            if key == target {
                continue;
            }
            let prior = out.remove(key).unwrap_or_else(|| p.context.zero());
            let product = p
                .context
                .mul_with_limits(&a, value, limits.arithmetic())
                .map_err(err)?;
            let value = p
                .context
                .sub_with_limits(&prior, &product, limits.arithmetic())
                .map_err(err)?;
            if !value.is_zero() {
                out.insert(key.clone(), value);
            }
        }
        Ok(out)
    }
    fn splitmix(value: &mut u64) -> u64 {
        *value = value.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = *value;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
    fn scout(
        rows: &[Row],
        columns: &[IndexShift],
        target: &IndexShift,
        p: &Prepared,
        limits: &Limits,
    ) -> Result<(Vec<usize>, Value)> {
        let registry: BTreeMap<_, _> = columns
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), i as u32))
            .collect();
        let target_column = registry[target];
        let field = Zp64::new((1u64 << 61) - 1);
        let mut random = 0x53544f5245445f52;
        let mut visited = 0usize;
        for pass in 0..limits.max_scout_points {
            let point: Vec<_> = (0..p.variables.len())
                .map(|_| field.to_element(1 + splitmix(&mut random) % (field.get_prime() - 1)))
                .collect();
            let mut reducer = SparseRowReducer::new(
                (columns.len() + 1).try_into().map_err(err)?,
                field.clone(),
                LuLMode::None,
            );
            let mut accepted = Vec::new();
            let mut unusable = false;
            for (ordinal, row) in rows.iter().enumerate() {
                visited += 1;
                let mut data = Vec::new();
                for (key, coefficient) in row {
                    let numerator = coefficient.raw().numerator.evaluate_with_coeff_map(
                        |v| v.to_finite_field(&field),
                        &point,
                        &field,
                    );
                    let denominator = coefficient.raw().denominator.evaluate_with_coeff_map(
                        |v| v.to_finite_field(&field),
                        &point,
                        &field,
                    );
                    if field.is_zero(&denominator) {
                        unusable = true;
                        break;
                    }
                    let value = field.div(&numerator, &denominator);
                    if !field.is_zero(&value) {
                        data.push((registry[key], value));
                    }
                }
                if unusable {
                    break;
                }
                data.sort_unstable_by_key(|x| x.0);
                let (ids, values): (Vec<_>, Vec<_>) = data.into_iter().unzip();
                if let Some(pivot) = reducer.add_row(&values, &ids) {
                    accepted.push(ordinal);
                    if pivot == target_column {
                        return Ok((
                            accepted,
                            json!({"native_scout_pass":pass,"source_rows_visited":visited,"prime":field.get_prime(),"full_column_count":columns.len(),"scope":"proposal only; exact original product remains mandatory"}),
                        ));
                    }
                }
            }
        }
        Err(format!(
            "UNKNOWN_SCOUT_NO_TARGET: native re-solved {visited} transformed source rows; selected finite source space only, not global nonmembership"
        ))
    }

    type ScoutValue = FiniteFieldElement<u64>;
    type NumericRow = Vec<(u32, ScoutValue)>;

    fn validate_source_selection(selected: &[usize], source_count: usize) -> Result<()> {
        require(
            !selected.is_empty()
                && selected.iter().all(|i| *i < source_count)
                && selected.windows(2).all(|w| w[0] < w[1]),
            "UNKNOWN_SOURCE_SUPPORT_IDS: empty, repeated, reordered or out-of-range source",
        )
    }

    fn numeric_rows(
        rows: &[Row],
        registry: &BTreeMap<IndexShift, u32>,
        point: &[ScoutValue],
        field: &Zp64,
    ) -> Result<Option<Vec<NumericRow>>> {
        let mut output = Vec::with_capacity(rows.len());
        for row in rows {
            let mut data = Vec::new();
            for (key, coefficient) in row {
                require(
                    coefficient.raw().numerator.nvars() == point.len()
                        && coefficient.raw().denominator.nvars() == point.len(),
                    "numeric point variable-map mismatch",
                )?;
                let denominator = coefficient.raw().denominator.evaluate_with_coeff_map(
                    |v| v.to_finite_field(field),
                    point,
                    field,
                );
                if field.is_zero(&denominator) {
                    return Ok(None);
                }
                let numerator = coefficient.raw().numerator.evaluate_with_coeff_map(
                    |v| v.to_finite_field(field),
                    point,
                    field,
                );
                let value = field.div(&numerator, &denominator);
                if !field.is_zero(&value) {
                    data.push((
                        *registry
                            .get(key)
                            .ok_or("numeric column absent from full original U")?,
                        value,
                    ));
                }
            }
            data.sort_unstable_by_key(|x| x.0);
            output.push(data);
        }
        Ok(Some(output))
    }

    // Native L rows can include dependent inputs. Select their actual row
    // addresses; L columns are accepted-U ordinals, not source/integral IDs.
    fn numeric_original_weights(
        native_l: &SparseMatrix<Zp64>,
        accepted_l_rows: &[usize],
        field: &Zp64,
    ) -> Result<Vec<ScoutValue>> {
        let count = accepted_l_rows.len();
        require(
            count > 0 && native_l.ncols() as usize == count,
            "numeric accepted L is not square",
        )?;
        let mut transposed: Vec<Vec<(u32, ScoutValue)>> = vec![Vec::new(); count];
        for (accepted, &native_row) in accepted_l_rows.iter().enumerate() {
            require(
                native_row < native_l.nrows() as usize,
                "numeric L source-row embedding out of range",
            )?;
            let range = native_l.row_ptrs()[native_row]..native_l.row_ptrs()[native_row + 1];
            let mut entries: Vec<_> = native_l.col_idcs()[range.clone()]
                .iter()
                .copied()
                .zip(native_l.values()[range].iter().cloned())
                .collect();
            entries.sort_unstable_by_key(|x| x.0);
            require(
                entries.windows(2).all(|w| w[0].0 < w[1].0),
                "duplicate numeric L coordinate",
            )?;
            require(
                entries
                    .iter()
                    .all(|(column, _)| *column as usize <= accepted),
                "numeric L is not lower triangular",
            )?;
            require(
                entries
                    .iter()
                    .any(|(column, value)| *column as usize == accepted && !field.is_zero(value)),
                "numeric L has a missing/zero diagonal",
            )?;
            for (column, value) in entries {
                transposed[column as usize].push((accepted as u32, value));
            }
        }
        let mut solver = SparseRowReducer::new(
            u32::try_from(count)
                .map_err(err)?
                .checked_add(1)
                .ok_or("numeric solve width overflow")?,
            field.clone(),
            LuLMode::None,
        );
        for (row, entries) in transposed.into_iter().enumerate() {
            require(
                entries.first().is_some_and(|(column, value)| {
                    *column as usize == row && !field.is_zero(value)
                }),
                "bad numeric transposed diagonal",
            )?;
            let (mut ids, mut values): (Vec<_>, Vec<_>) = entries.into_iter().unzip();
            if row + 1 == count {
                ids.push(count as u32);
                values.push(field.one());
            }
            // add_row normalizes the actual nonunit diagonal. Raw L must not
            // enter from_upper_triangular_matrix as if it already had unit pivots.
            require(
                solver.add_row(&values, &ids) == Some(row as u32),
                "numeric triangular pivot changed",
            )?;
        }
        solver.back_substitute();
        let mut weights = vec![field.zero(); count];
        for (variable, weight) in weights.iter_mut().enumerate() {
            let row = solver.pivots()[variable].ok_or("numeric solution pivot absent")? as usize;
            for position in solver.u().row_ptrs()[row]..solver.u().row_ptrs()[row + 1] {
                if solver.u().col_idcs()[position] as usize == count {
                    *weight = solver.u().values()[position].clone();
                }
            }
        }
        Ok(weights)
    }

    fn numeric_circuit_at_point(
        rows: &[Row],
        original: &[Row],
        written: &Row,
        columns: &[IndexShift],
        target: &IndexShift,
        conditions: &[&str],
        p: &Prepared,
        limits: &Limits,
        options: &SourceSupport,
        residues: &[u64],
    ) -> Result<Option<(Vec<usize>, Value)>> {
        options.validate(limits)?;
        require(
            rows.len() == original.len(),
            "original/transformed source arity mismatch",
        )?;
        let field = Zp64::new((1u64 << 61) - 1);
        require(
            residues.len() == p.variables.len() && residues.iter().all(|x| *x < field.get_prime()),
            "invalid numeric scout residues",
        )?;
        let point: Vec<_> = residues.iter().map(|x| field.to_element(*x)).collect();
        let registry: BTreeMap<_, _> = columns
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), i as u32))
            .collect();
        let target_column = *registry
            .get(target)
            .ok_or("numeric target absent from full U")?;
        // Admit ALL original and written denominators, including post-hit and
        // omitted rows. Their generic condition ledger is retained unchanged.
        if numeric_rows(original, &registry, &point, &field)?.is_none()
            || numeric_rows(std::slice::from_ref(written), &registry, &point, &field)?.is_none()
        {
            return Ok(None);
        }
        for condition in conditions {
            let value = p.parse(condition, limits)?;
            let numerator = value.raw().numerator.evaluate_with_coeff_map(
                |v| v.to_finite_field(&field),
                &point,
                &field,
            );
            let denominator = value.raw().denominator.evaluate_with_coeff_map(
                |v| v.to_finite_field(&field),
                &point,
                &field,
            );
            if field.is_zero(&numerator) || field.is_zero(&denominator) {
                return Ok(None);
            }
        }
        let Some(numeric) = numeric_rows(rows, &registry, &point, &field)? else {
            return Ok(None);
        };
        let mut reducer = SparseRowReducer::new(
            u32::try_from(columns.len())
                .map_err(err)?
                .checked_add(1)
                .ok_or("numeric scout width overflow")?,
            field.clone(),
            LuLMode::Full,
        );
        let mut accepted_sources = Vec::new();
        let mut accepted_l_rows = Vec::new();
        for (ordinal, row) in numeric.iter().enumerate() {
            let before_l = reducer.l().nrows();
            let before_u = reducer.u().nrows();
            let (ids, values): (Vec<_>, Vec<_>) = row.iter().cloned().unzip();
            let pivot = reducer.add_row(&values, &ids);
            let growth_l = reducer
                .l()
                .nrows()
                .checked_sub(before_l)
                .ok_or("numeric L row count decreased")?;
            let growth_u = reducer
                .u()
                .nrows()
                .checked_sub(before_u)
                .ok_or("numeric U row count decreased")?;
            require(
                growth_l <= 1 && growth_u == u32::from(pivot.is_some()) && growth_u <= growth_l,
                "unexpected numeric source/L/U embedding",
            )?;
            if pivot.is_some() {
                accepted_sources.push(ordinal);
                accepted_l_rows.push(before_l as usize);
            }
            if pivot != Some(target_column) {
                continue;
            }
            let count = accepted_sources.len();
            let upper = reducer.u();
            let range = upper.row_ptrs()[count - 1]..upper.row_ptrs()[count];
            require(
                range.len() == 1
                    && upper.col_idcs()[range.start] == target_column
                    && field.is_one(&upper.values()[range.start]),
                "numeric first-target image is not exactly the unit target",
            )?;
            let weights = numeric_original_weights(reducer.l(), &accepted_l_rows, &field)?;
            let selected: Vec<_> = accepted_sources
                .iter()
                .zip(&weights)
                .filter_map(|(i, w)| (!field.is_zero(w)).then_some(*i))
                .collect();
            validate_source_selection(&selected, rows.len())?;
            require(
                selected.len() <= options.max_rows,
                "UNKNOWN_SOURCE_SUPPORT_LIMIT: numeric support exceeds admitted row limit",
            )?;
            let mut product = vec![field.zero(); columns.len()];
            for (&source, weight) in accepted_sources.iter().zip(&weights) {
                if field.is_zero(weight) {
                    continue;
                }
                for (column, value) in &numeric[source] {
                    let term = field.mul(weight, value);
                    product[*column as usize] = field.add(&product[*column as usize], &term);
                }
            }
            require(
                product.iter().enumerate().all(|(i, v)| {
                    if i == target_column as usize {
                        field.is_one(v)
                    } else {
                        field.is_zero(v)
                    }
                }),
                "UNKNOWN_NUMERIC_CIRCUIT_PRODUCT: full-U diagnostic mismatch",
            )?;
            return Ok(Some((
                selected.clone(),
                json!({"mode":"numeric_circuit","prime":field.get_prime(),"raw_point_residues":residues,
                "first_target_independent_rows":count,"source_rows_visited":ordinal+1,"accepted_source_ordinals":accepted_sources,
                "accepted_native_L_rows":accepted_l_rows,"proposed_original_ordinals":selected,"proposed_rows":selected.len(),
                "full_original_rows":rows.len(),"full_original_column_count":columns.len(),"all_original_input_denominators_admitted_at_point":true,
                "numeric_product_all_U":true,"numeric_weights_are_generic_authority":false,"omitted_weights_chosen_zero":rows.len()-selected.len(),
                "max_rows":options.max_rows,"scope":"proposal only; original FULL A exact product remains mandatory"}),
            )));
        }
        Ok(None)
    }

    fn numeric_support_scout(
        rows: &[Row],
        original: &[Row],
        written: &Row,
        columns: &[IndexShift],
        target: &IndexShift,
        conditions: &[&str],
        p: &Prepared,
        limits: &Limits,
        options: &SourceSupport,
        forced_point: Option<&[u64]>,
    ) -> Result<(Vec<usize>, Value)> {
        options.validate(limits)?;
        let mut random = 0x53544f5245445f52;
        let count = if forced_point.is_some() {
            1
        } else {
            limits.max_scout_points
        };
        for pass in 0..count {
            let generated: Vec<_> = (0..p.variables.len())
                .map(|_| 1 + splitmix(&mut random) % ((1u64 << 61) - 2))
                .collect();
            let residues = forced_point.unwrap_or(&generated);
            if let Some((selected, mut report)) = numeric_circuit_at_point(
                rows, original, written, columns, target, conditions, p, limits, options, residues,
            )? {
                report["native_scout_pass"] = json!(pass);
                return Ok((selected, report));
            }
        }
        Err("UNKNOWN_NUMERIC_SUPPORT_NO_TARGET: bounded fresh numeric proposal only; not generic nonmembership".into())
    }

    // C selects equations for a proposed weight solve only. FULL U remains
    // the final product domain; no integral-column quotient is introduced.
    fn select_original_pivot_minor(
        original: &[Row],
        selected: &[usize],
        columns: &[IndexShift],
        residues: &[u64],
        p: &Prepared,
    ) -> Result<(Vec<usize>, Value)> {
        validate_source_selection(selected, original.len())?;
        require(
            columns.len() <= u32::MAX as usize
                && columns.iter().collect::<BTreeSet<_>>().len() == columns.len(),
            "UNKNOWN_DIRECT_MINOR_COLUMNS: invalid full original column registry",
        )?;
        let field = Zp64::new((1u64 << 61) - 1);
        require(
            residues.len() == p.variables.len() && residues.iter().all(|v| *v < field.get_prime()),
            "UNKNOWN_DIRECT_MINOR_POINT: same admitted scout point required",
        )?;
        let point: Vec<_> = residues.iter().map(|v| field.to_element(*v)).collect();
        let registry = columns
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), i as u32))
            .collect();
        let rows: Vec<_> = selected.iter().map(|i| original[*i].clone()).collect();
        let numeric = numeric_rows(&rows, &registry, &point, &field)?
            .ok_or("UNKNOWN_DIRECT_MINOR_POINT: original source denominator at scout point")?;
        let mut reducer = SparseRowReducer::new(columns.len() as u32, field, LuLMode::None);
        for row in numeric {
            let (ids, values): (Vec<_>, Vec<_>) = row.into_iter().unzip();
            require(
                reducer.add_row(&values, &ids).is_some(),
                "UNKNOWN_DIRECT_MINOR_RANK: selected original sources dependent at point",
            )?;
        }
        let minor: Vec<_> = reducer
            .pivots()
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.is_some().then_some(i))
            .collect();
        require(
            minor.len() == selected.len(),
            "UNKNOWN_DIRECT_MINOR_RANK: incomplete minor",
        )?;
        let report = json!({"solver":"direct_minor","field":"native_rational_polynomial",
            "same_scout_point_residues":residues,"minor_original_column_ids":minor,
            "minor_integral_columns":minor.iter().map(|i| columns[*i].values()).collect::<Vec<_>>(),
            "selected_original_source_ordinals":selected,"numeric_original_A_rank":minor.len(),
            "full_original_column_count":columns.len(),"minor_is_rule_authority":false,
            "exact_solve_executed":false,"reconstruction_executed":false,
            "no_alternate_point_minor_support_or_backend_fallback":true});
        Ok((minor, report))
    }

    // Same injective absent-variable compaction as the native exact frame:
    // no substitution or quotient occurs here. The existing full Case has
    // already been applied to A and R before this representation boundary.
    struct DirectVariables {
        original: std::sync::Arc<Vec<symbolica::poly::PolyVariable>>,
        active: std::sync::Arc<Vec<symbolica::poly::PolyVariable>>,
        active_original_positions: Vec<usize>,
    }
    impl DirectVariables {
        fn new(original: &[Row], written: &Row, p: &Prepared) -> Result<Self> {
            let variables = p.context.one().raw().numerator.variables().clone();
            let mut used = vec![false; variables.len()];
            for value in original
                .iter()
                .flat_map(BTreeMap::values)
                .chain(written.values())
            {
                require(
                    value.raw().numerator.variables() == &variables
                        && value.raw().denominator.variables() == &variables,
                    "UNKNOWN_DIRECT_MINOR_VARIABLE_MAP: input context",
                )?;
                for (i, present) in used.iter_mut().enumerate() {
                    *present |=
                        value.raw().numerator.contains(i) || value.raw().denominator.contains(i);
                }
            }
            let positions: Vec<_> = used
                .iter()
                .enumerate()
                .filter_map(|(i, used)| used.then_some(i))
                .collect();
            let active =
                std::sync::Arc::new(positions.iter().map(|i| variables[*i].clone()).collect());
            Ok(Self {
                original: variables,
                active,
                active_original_positions: positions,
            })
        }
        fn remap(
            value: &Coefficient,
            from: &std::sync::Arc<Vec<symbolica::poly::PolyVariable>>,
            to: &std::sync::Arc<Vec<symbolica::poly::PolyVariable>>,
        ) -> Result<Coefficient> {
            require(
                value.numerator.variables() == from && value.denominator.variables() == from,
                "UNKNOWN_DIRECT_MINOR_VARIABLE_MAP: native coefficient",
            )?;
            if from == to {
                return Ok(value.clone());
            }
            let numerator = value.numerator.rearrange_with_growth(to).map_err(err)?;
            let denominator = value.denominator.rearrange_with_growth(to).map_err(err)?;
            Ok(Coefficient::from_num_den(numerator, denominator, &Z, false))
        }
        fn map(&self, value: &Coefficient) -> Result<Coefficient> {
            let mapped = Self::remap(value, &self.original, &self.active)?;
            require(
                Self::remap(&mapped, &self.active, &self.original)? == *value,
                "UNKNOWN_DIRECT_MINOR_VARIABLE_MAP: noninjective roundtrip",
            )?;
            Ok(mapped)
        }
        fn restore(&self, value: &Coefficient) -> Result<Coefficient> {
            Self::remap(value, &self.active, &self.original)
        }
    }

    fn admit_direct_coefficient(
        raw: Coefficient,
        p: &Prepared,
        limits: &Limits,
    ) -> Result<IndexedCoefficient> {
        let value = p
            .context
            .admit_native_result_with_limits(raw, limits.arithmetic())
            .map_err(err)?;
        p.roundtrip(&value, limits)?;
        let profile = coefficient_profile(std::iter::once(&value));
        require(
            profile["max_numerator_total_degree"]
                .as_u64()
                .unwrap_or(u64::MAX)
                <= u64::from(limits.max_degree)
                && profile["max_denominator_total_degree"]
                    .as_u64()
                    .unwrap_or(u64::MAX)
                    <= u64::from(limits.max_degree),
            "UNKNOWN_DIRECT_MINOR_BUDGET: exact coefficient degree",
        )?;
        Ok(value)
    }

    fn direct_native<T>(operation: &str, f: impl FnOnce() -> T) -> Result<T> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
            .map_err(|_| format!("UNKNOWN_DIRECT_MINOR_NATIVE: {operation}"))
    }

    fn solve_direct_minor_weights(
        original: &[Row],
        selected: &[usize],
        columns: &[IndexShift],
        minor: &[usize],
        written: &Row,
        p: &Prepared,
        limits: &Limits,
        events: &mut Vec<Value>,
    ) -> Result<(BTreeMap<usize, IndexedCoefficient>, Value)> {
        validate_source_selection(selected, original.len())?;
        let k = selected.len();
        require(
            k <= limits.max_weight_slots
                && k <= limits.max_raw_rows
                && k < u32::MAX as usize
                && columns.len() <= limits.max_columns
                && minor.len() == k
                && minor.iter().all(|c| *c < columns.len())
                && minor.windows(2).all(|w| w[0] < w[1]),
            "UNKNOWN_DIRECT_MINOR_COLUMNS: empty, repeated, reordered, out-of-range or over budget",
        )?;
        let variables = DirectVariables::new(original, written, p)?;
        let field = RationalPolynomialField::<IntegerRing, u16>::new(Z);
        // Full L permits exporting every actual native pivot inversion before
        // back_substitute clears L. It is never an external matrix authority.
        let mut reducer = SparseRowReducer::new(k as u32 + 1, field.clone(), LuLMode::Full);
        let mut pivots = Vec::new();
        let mut solve_conditions = BTreeSet::new();
        let mut peak_live_terms = 0usize;
        let mut observe = |value: Value| {
            eprintln!("{value}");
            events.push(value);
        };
        observe(
            json!({"event":"direct_minor_started","rows":k,"full_original_columns":columns.len()}),
        );
        for (equation, &column) in minor.iter().enumerate() {
            let mut ids = Vec::new();
            let mut values = Vec::new();
            for (local, &source) in selected.iter().enumerate() {
                if let Some(value) = original[source].get(&columns[column]) {
                    if !value.raw().is_zero() {
                        ids.push(local as u32);
                        values.push(variables.map(value.raw())?);
                    }
                }
            }
            if let Some(value) = written.get(&columns[column]) {
                if !value.raw().is_zero() {
                    ids.push(k as u32);
                    values.push(variables.map(value.raw())?);
                }
            }
            let before = reducer.u().nrows() as usize;
            let pivot = direct_native("exact augmented row", || reducer.add_row(&values, &ids))?
                .ok_or("UNKNOWN_DIRECT_MINOR_RANK: exact dependent equation")?
                as usize;
            require(
                pivot < k && reducer.u().nrows() as usize == before + 1,
                "UNKNOWN_DIRECT_MINOR_RANK: missing variable pivot or augmented-only pivot",
            )?;
            let l = reducer.l();
            require(
                l.nrows() as usize == before + 1,
                "UNKNOWN_DIRECT_MINOR_RANK: native L embedding",
            )?;
            let diagonal = (l.row_ptrs()[before]..l.row_ptrs()[before + 1])
                .find(|i| l.col_idcs()[*i] as usize == before)
                .ok_or("UNKNOWN_DIRECT_MINOR_RANK: missing native pivot diagonal")?;
            let leading =
                admit_direct_coefficient(variables.restore(&l.values()[diagonal])?, p, limits)?;
            require(
                !leading.raw().is_zero(),
                "UNKNOWN_DIRECT_MINOR_RANK: zero exact pivot",
            )?;
            for polynomial in [&leading.raw().numerator, &leading.raw().denominator] {
                if !polynomial.is_constant() {
                    solve_conditions.insert(poly_text(polynomial, &p.variables));
                }
            }
            pivots.push(
                json!({"equation":equation,"original_integral_column":column,
                "weight_variable":pivot,"native_pivot":text(&leading,&p.variables)}),
            );
            let mut live_terms = 0usize;
            for value in reducer.u().values().iter().chain(reducer.l().values()) {
                let admitted = admit_direct_coefficient(variables.restore(value)?, p, limits)?;
                charge(
                    &mut live_terms,
                    count(&admitted),
                    limits.max_coefficient_terms,
                )?;
                if !admitted.raw().denominator.is_constant() {
                    solve_conditions.insert(poly_text(&admitted.raw().denominator, &p.variables));
                }
            }
            peak_live_terms = peak_live_terms.max(live_terms);
            observe(
                json!({"event":"direct_minor_row_finished","equation":equation,
                "weight_variable_pivot":pivot,"exact_U_nonzeros":reducer.u().nvalues(),
                "exact_L_nonzeros":reducer.l().nvalues(),"live_coefficient_terms":live_terms}),
            );
        }
        require(
            reducer.pivots()[..k].iter().all(Option::is_some) && reducer.pivots()[k].is_none(),
            "UNKNOWN_DIRECT_MINOR_RANK: incomplete exact variable rank",
        )?;
        direct_native("exact back substitution", || reducer.back_substitute())?;
        let mut final_terms = 0usize;
        for value in reducer.u().values() {
            let admitted = admit_direct_coefficient(variables.restore(value)?, p, limits)?;
            charge(
                &mut final_terms,
                count(&admitted),
                limits.max_coefficient_terms,
            )?;
            if !admitted.raw().denominator.is_constant() {
                solve_conditions.insert(poly_text(&admitted.raw().denominator, &p.variables));
            }
        }
        peak_live_terms = peak_live_terms.max(final_terms);
        let mut weights = BTreeMap::new();
        for variable in 0..k {
            let row = reducer.pivots()[variable]
                .ok_or("UNKNOWN_DIRECT_MINOR_RANK: weight pivot absent")?
                as usize;
            for position in reducer.u().row_ptrs()[row]..reducer.u().row_ptrs()[row + 1] {
                let column = reducer.u().col_idcs()[position] as usize;
                let value = &reducer.u().values()[position];
                if column == k {
                    let admitted = admit_direct_coefficient(variables.restore(value)?, p, limits)?;
                    if !admitted.raw().is_zero() {
                        weights.insert(variable, admitted);
                    }
                } else {
                    require(
                        column == variable && field.is_one(value),
                        "UNKNOWN_DIRECT_MINOR_NATIVE: unsolved exact coefficient",
                    )?;
                }
            }
        }
        observe(json!({"event":"direct_minor_weights_finished","nonzero_weights":weights.len()}));
        Ok((
            weights,
            json!({"exact_solve_executed":true,"reconstruction_executed":false,
            "exact_rank":k,"original_variables":variables.original.len(),"active_variables":variables.active.len(),
            "active_original_variable_positions":variables.active_original_positions,"injective_variable_map_roundtrip_checked":true,
            "Case_substitution_reused":true,"no_additional_quotient_or_substitution":true,"native_exact_pivots":pivots,"solve_local_nonzero_conditions":solve_conditions,
            "peak_admitted_live_coefficient_terms":peak_live_terms,
            "scope":"minor solves propose weights only; FULL original product mandatory"}),
        ))
    }

    fn embed_original_weights(
        selected: &[usize],
        weights: &BTreeMap<usize, IndexedCoefficient>,
        source_count: usize,
    ) -> Result<BTreeMap<usize, IndexedCoefficient>> {
        validate_source_selection(selected, source_count)?;
        weights
            .iter()
            .map(|(local, value)| {
                let source = *selected.get(*local).ok_or(
                    "UNKNOWN_SOURCE_SUPPORT_IDS: reconstructed local ordinal out of range",
                )?;
                Ok((source, value.clone()))
            })
            .collect()
    }
    fn validate_original_product(
        rows: &[Row],
        weights: &BTreeMap<usize, IndexedCoefficient>,
        columns: &[IndexShift],
        written: &Row,
        p: &Prepared,
        limits: &Limits,
    ) -> Result<()> {
        let registry: BTreeMap<_, _> = columns
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), i as u32))
            .collect();
        let field = RationalPolynomialField::<IntegerRing, u16>::new(Z);
        let mut sources =
            SparseMatrix::new(0, columns.len().try_into().map_err(err)?, field.clone());
        for row in rows {
            let mut data: Vec<_> = row
                .iter()
                .map(|(k, v)| (registry[k], v.raw().clone()))
                .collect();
            data.sort_unstable_by_key(|x| x.0);
            let (ids, values) = data.into_iter().unzip();
            sources.add_row(values, ids);
        }
        let mut w = SparseMatrix::new(0, rows.len().try_into().map_err(err)?, field.clone());
        let (ids, values) = weights
            .iter()
            .map(|(i, v)| Ok((u32::try_from(*i).map_err(err)?, v.raw().clone())))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .unzip();
        w.add_row(values, ids);
        let actual = &w * &sources;
        for value in actual.values() {
            let sealed = p
                .context
                .admit_native_result_with_limits(value.clone(), limits.arithmetic())
                .map_err(err)?;
            p.roundtrip(&sealed, limits)?;
        }
        let mut expected = SparseMatrix::new(0, columns.len().try_into().map_err(err)?, field);
        let mut data: Vec<_> = written
            .iter()
            .map(|(k, v)| (registry[k], v.raw().clone()))
            .collect();
        data.sort_unstable_by_key(|x| x.0);
        let (ids, values) = data.into_iter().unzip();
        expected.add_row(values, ids);
        require(
            actual == expected,
            "UNKNOWN_ORIGINAL_PRODUCT_MISMATCH: all original columns checked",
        )
    }

    fn read_bounded(path: &Path, maximum: usize) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        File::open(path)
            .map_err(err)?
            .take((maximum as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(err)?;
        require(bytes.len() <= maximum, "input byte limit exceeded")?;
        Ok(bytes)
    }
    fn origin(request: &Request) -> Result<(Value, Value, Value)> {
        let mut file = File::open(&request.origin.table).map_err(err)?;
        let mut header_bytes = Vec::new();
        BufReader::new((&file).take(request.limits.max_input_bytes as u64 + 1))
            .read_until(b'\n', &mut header_bytes)
            .map_err(err)?;
        require(
            header_bytes.len() <= request.limits.max_input_bytes,
            "native header byte limit",
        )?;
        require(
            header_bytes.last() == Some(&b'\n'),
            "native header must include its LF delimiter",
        )?;
        require(
            request.origin.record_bytes <= request.limits.max_input_bytes,
            "native rule byte limit",
        )?;
        if request.origin.byte_offset > 0 {
            file.seek(SeekFrom::Start(request.origin.byte_offset - 1))
                .map_err(err)?;
            let mut byte = [0];
            file.read_exact(&mut byte).map_err(err)?;
            require(byte[0] == b'\n', "native address is not a record boundary")?;
        }
        file.seek(SeekFrom::Start(request.origin.byte_offset))
            .map_err(err)?;
        let mut bytes = vec![0; request.origin.record_bytes];
        file.read_exact(&mut bytes).map_err(err)?;
        require(
            bytes.last() == Some(&b'\n'),
            "native rule record must include its LF boundary",
        )?;
        let header: Value = serde_json::from_slice(&header_bytes).map_err(err)?;
        let rule: Value = serde_json::from_slice(&bytes).map_err(err)?;
        require(
            header["type"] == "header"
                && rule["type"] == "rule"
                && rule["index"].as_u64() == Some(request.origin.index as u64),
            "native header/index/type mismatch",
        )?;
        Ok((
            header,
            rule,
            json!({"algorithm":"BLAKE3","native_header":blake3::hash(&header_bytes).to_hex().to_string(),"native_written_record_including_LF":blake3::hash(&bytes).to_hex().to_string(),"origin":request.origin,
                "native_header_byte_offset":0,"native_header_bytes":header_bytes.len(),"delimiter":"LF","native_header_includes_LF":true,"written_record_includes_LF":true}),
        ))
    }
    fn strings(value: &Value, name: &str) -> Result<Vec<String>> {
        value
            .as_array()
            .ok_or_else(|| format!("missing array {name}"))?
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("non-string {name}"))
            })
            .collect()
    }

    #[cfg(test)]
    fn certify(
        p: &Prepared,
        header: &Value,
        rule: &Value,
        limits: &Limits,
        profile_only: bool,
    ) -> Result<Value> {
        certify_with_support(p, header, rule, limits, profile_only, None, None)
    }

    fn certify_with_support(
        p: &Prepared,
        header: &Value,
        rule: &Value,
        limits: &Limits,
        profile_only: bool,
        source_support: Option<&SourceSupport>,
        forced_point: Option<&[u64]>,
    ) -> Result<Value> {
        certify_with_support_sym(
            p,
            header,
            rule,
            limits,
            profile_only,
            source_support,
            forced_point,
            None,
            false,
            &mut Value::Null,
        )
    }

    /// sym-gen: the momentum vectors (over loops + externals) and line flags of the presented family text.
    fn family_momenta(text: &str) -> Result<(Vec<Vec<i64>>, Vec<bool>, usize)> {
        let t: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let list = |name: &str| -> Result<Vec<String>> {
            let a = t
                .find(&format!("{name}("))
                .ok_or(format!("family without {name}"))?
                + name.len()
                + 1;
            let b = a + t[a..].find(')').ok_or("unterminated list")?;
            Ok(t[a..b]
                .split(',')
                .filter(|x| !x.is_empty())
                .map(str::to_string)
                .collect())
        };
        let mut vars = list("loops")?;
        let nloops = vars.len();
        vars.extend(list("externals")?);
        let mut moms = Vec::new();
        let mut lines = Vec::new();
        let mut rest = t.as_str();
        while let Some(i) = rest.find("prop(") {
            let body = &rest[i + 5..];
            let mut depth = 1i32;
            let mut end = None;
            for (j, ch) in body.char_indices() {
                if ch == '(' {
                    depth += 1;
                }
                if ch == ')' {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(j);
                        break;
                    }
                }
            }
            let end = end.ok_or("unterminated prop")?;
            let inner = &body[..end];
            let c1 = inner.find(',').ok_or("prop without momentum")?;
            let c2 = inner.rfind(',').ok_or("prop without flag")?;
            let mom = &inner[c1 + 1..c2];
            let flag = &inner[c2 + 1..];
            let mom = mom
                .strip_prefix('(')
                .and_then(|m| m.strip_suffix(")^2"))
                .ok_or("prop momentum is not a square")?;
            let mut v = vec![0i64; vars.len()];
            let mut term = String::new();
            let push = |term: &str, v: &mut Vec<i64>| -> Result<()> {
                if term.is_empty() {
                    return Ok(());
                }
                let (sign, body) = match term.as_bytes()[0] {
                    b'-' => (-1, &term[1..]),
                    b'+' => (1, &term[1..]),
                    _ => (1, term),
                };
                let (c, name) = match body.find('*') {
                    Some(k) => (body[..k].parse::<i64>().map_err(err)?, &body[k + 1..]),
                    None => (1, body),
                };
                let k = vars
                    .iter()
                    .position(|x| x == name)
                    .ok_or(format!("unknown momentum {name}"))?;
                v[k] += sign * c;
                Ok(())
            };
            for ch in mom.chars() {
                if (ch == '+' || ch == '-') && !term.is_empty() {
                    push(&term, &mut v)?;
                    term.clear();
                }
                term.push(ch);
            }
            push(&term, &mut v)?;
            moms.push(v);
            lines.push(flag == "1");
            rest = &body[end..];
        }
        Ok((moms, lines, nloops))
    }

    fn det_i128(mut a: Vec<Vec<i128>>) -> i128 {
        // Bareiss fraction-free elimination (exact for integer matrices)
        let n = a.len();
        let mut sign = 1i128;
        let mut prev = 1i128;
        for k in 0..n {
            if a[k][k] == 0 {
                match (k + 1..n).find(|&r| a[r][k] != 0) {
                    Some(r) => {
                        a.swap(k, r);
                        sign = -sign;
                    }
                    None => return 0,
                }
            }
            for i in k + 1..n {
                for j in k + 1..n {
                    a[i][j] = (a[i][j] * a[k][k] - a[i][k] * a[k][j]) / prev;
                }
            }
            prev = a[k][k];
        }
        sign * a[n - 1][n - 1]
    }

    /// sym-gen: exact one-term symmetry rows at the stored numeric chart seeds, as extra original rows.
    #[allow(clippy::type_complexity)]
    fn symmetry_rows(
        group: &Value,
        chart: &str,
        seeds: &[String],
        seed_offsets: &[Vec<i64>],
        p: &Prepared,
        first_ordinal: usize,
    ) -> Result<(Vec<RawRow>, Vec<SourceDescriptor>, Value)> {
        let (moms, lines, nloops) = family_momenta(&p.family_text)?;
        let n = moms.len();
        let nv = moms.first().map_or(0, Vec::len);
        let chart_lines: Vec<bool> = chart.chars().map(|c| c == '1').collect();
        require(
            chart_lines == lines,
            "symmetry: chart differs from the family's line flags",
        )?;
        require(
            group["type"] == "symmetry_group" && group["chart"].as_str() == Some(chart),
            "symmetry: record is not the chart's symmetry_group",
        )?;
        let elements = group["group"]["elements"]
            .as_array()
            .ok_or("symmetry: record without elements")?;
        let mut pis: Vec<(i64, Vec<Option<usize>>)> = Vec::new();
        let mut verdicts = Vec::new();
        for e in elements {
            let id = e["element"].as_i64().ok_or("symmetry: element id")?;
            let flat: Vec<i64> = e["matrix"]
                .as_array()
                .ok_or("symmetry: matrix")?
                .iter()
                .map(|x| {
                    x.as_i64()
                        .ok_or_else(|| "symmetry: matrix entry".to_string())
                })
                .collect::<Result<_>>()?;
            require(flat.len() == nv * nv, "symmetry: matrix size")?;
            let tm = |i: usize, j: usize| flat[nv * i + j];
            // q -> +-q (row convention u -> u T: the external row of T is +-e_q), |det(loop block)| = 1
            let q_ok = (0..nv).all(|j| if j < nloops { tm(nv - 1, j) == 0 } else { true })
                && nv == nloops + 1
                && tm(nv - 1, nv - 1).abs() == 1;
            let det = det_i128(
                (0..nloops)
                    .map(|i| (0..nloops).map(|j| tm(i, j) as i128).collect())
                    .collect(),
            );
            let mut pi: Vec<Option<usize>> = vec![None; n];
            for (i, u) in moms.iter().enumerate() {
                let w: Vec<i64> = (0..nv)
                    .map(|j| (0..nv).map(|r| u[r] * tm(r, j)).sum())
                    .collect();
                let neg: Vec<i64> = w.iter().map(|x| -x).collect();
                pi[i] = moms.iter().position(|v| *v == w || *v == neg);
            }
            let lines_ok = (0..n).all(|i| !lines[i] || pi[i].is_some_and(|t| lines[t]));
            let action = e["action"].as_array().ok_or("symmetry: action")?;
            let record_ok = action.len() == n
                && action
                    .iter()
                    .enumerate()
                    .all(|(i, a)| a.is_null() || a[0].as_u64().map(|t| t as usize) == pi[i]);
            let ok = q_ok && det.abs() == 1 && lines_ok && record_ok;
            verdicts.push(json!({"element": id, "q_to_pm_q": q_ok, "loop_det": det.to_string(), "lines_onto_lines": lines_ok, "record_action_equals_geometry": record_ok,
                "exact_slots": pi.iter().enumerate().filter(|(_, x)| x.is_some()).map(|(i, _)| i).collect::<Vec<_>>(), "pass": ok}));
            require(
                ok,
                &format!("SYMMETRY_ELEMENT_REJECTED: element {id} fails the geometry check"),
            )?;
            pis.push((id, pi));
        }
        let mut rows = Vec::new();
        let mut descs = Vec::new();
        let mut seen = BTreeSet::new();
        let mut list = Vec::new();
        for (s, seed) in seeds.iter().enumerate() {
            let parts = integral_parts(seed, n)?;
            let Ok(y) = parts
                .iter()
                .map(|x| x.parse::<i64>())
                .collect::<std::result::Result<Vec<i64>, _>>()
            else {
                return Err("SYMMETRY_ROWS_NUMERIC_SEEDS_ONLY: a stored seed is symbolic".into());
            };
            if (0..n).any(|i| chart_lines[i] && y[i] < 1) {
                continue;
            }
            for (id, pi) in &pis {
                let mut gy = vec![0i64; n];
                let mut exact = true;
                for i in 0..n {
                    if y[i] == 0 {
                        continue;
                    }
                    match pi[i] {
                        Some(t) => gy[t] = y[i],
                        None => {
                            exact = false;
                            break;
                        }
                    }
                }
                if !exact || gy == y {
                    continue;
                }
                let pair = if y <= gy {
                    (y.clone(), gy.clone())
                } else {
                    (gy.clone(), y.clone())
                };
                if !seen.insert(pair) {
                    continue;
                }
                let o = &seed_offsets[s];
                let o2: Vec<i64> = (0..n).map(|i| o[i] + gy[i] - y[i]).collect();
                let mut row = RawRow::new();
                row.insert(o.clone(), p.context.integer(1));
                row.insert(o2, p.context.integer(-1));
                let image = format!(
                    "I({})",
                    gy.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
                );
                descs.push(SourceDescriptor {
                    original_ordinal: first_ordinal + rows.len(),
                    stored_seed_ordinal: s,
                    raw_seed: seed.clone(),
                    written_frame_offset: o.clone(),
                    differentiated_loop: usize::MAX,
                    contraction: format!("symmetry_row:element={id}:image={image}:sign=+1"),
                });
                list.push(json!({"seed": seed, "element": id, "image": image, "sign": 1}));
                rows.push(row);
            }
        }
        Ok((
            rows,
            descs,
            json!({"elements": verdicts, "rows": list.len(), "pairs": list,
            "statement": "rows e_y - e_{g y} at stored numeric chart seeds; slot images recomputed from the presented family text (u -> u T); exact on the support of y; squares only (sign +1)"}),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn certify_with_support_sym(
        p: &Prepared,
        header: &Value,
        rule: &Value,
        limits: &Limits,
        profile_only: bool,
        source_support: Option<&SourceSupport>,
        forced_point: Option<&[u64]>,
        symmetry: Option<&Value>,
        numeric_case_frame: bool,
        symmetry_report: &mut Value,
    ) -> Result<Value> {
        let start = Instant::now();
        limits.validate()?;
        if let Some(options) = source_support {
            options.validate(limits)?;
        }
        require(
            forced_point.is_none() || source_support.is_some(),
            "forced scout point requires numeric support",
        )?;
        require(
            header["family_source"].as_str() == Some(p.family_text.as_str()),
            "presented family.sym differs from native header.family_source",
        )?;
        require(
            header["mask"] == rule["chart"],
            "native chart/header mismatch",
        )?;
        require(
            !header["two_sided_axes"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v.as_bool() == Some(true))),
            "two-sided/EPS axes unsupported",
        )?;
        let fixed = rule["fixed"]
            .as_array()
            .ok_or("missing full fixed Case")?
            .iter()
            .map(|x| {
                if x.is_null() {
                    Ok(None)
                } else {
                    x.as_i64()
                        .map(Some)
                        .ok_or_else(|| "invalid fixed Case coordinate".into())
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let case = Case {
            fixed,
            equations: strings(&rule["equations"], "equations")?,
        };
        let recenter = rule["recenter"]
            .as_array()
            .ok_or("missing explicit recenter")?
            .iter()
            .map(|x| {
                x.as_i64()
                    .ok_or_else(|| "invalid recenter coordinate".into())
            })
            .collect::<Result<Vec<_>>>()?;
        require(
            recenter.len() == p.context.index_count(),
            "recenter arity mismatch",
        )?;
        let trivial_numeric_frame = (numeric_case_frame || symmetry.is_some())
            && case.fixed.iter().all(Option::is_some)
            && case.equations.is_empty()
            && recenter.iter().all(|&x| x == 0)
            && rule["raw_pivot_encoded"].is_null();
        require(
            trivial_numeric_frame
                || rule["raw_pivot_encoded"]
                    .as_array()
                    .is_some_and(|a| a.len() == recenter.len()),
            "missing raw-pivot frame binding",
        )?;
        let substitutions = case_substitution(&case, p, limits)?;
        check_recenter(&case, &recenter, &substitutions, p, limits)?;
        let mut written_conditions = BTreeSet::new();
        let mut source_conditions = BTreeSet::new();
        for condition in p.family.domain().conditions() {
            source_conditions.insert(poly_text(condition.polynomial(), &p.variables));
        }
        let n = p.context.index_count();
        let zero = vec![0; n];
        let target_offset = integral_offsets(
            rule["target"].as_str().ok_or("missing written target")?,
            &zero,
            &substitutions,
            p,
            limits,
        )?;
        let mut written_raw = RawRow::from([(target_offset.clone(), p.context.one())]);
        for term in rule["rhs"].as_array().ok_or("missing written RHS")? {
            let a = term.as_array().ok_or("invalid RHS term")?;
            require(a.len() == 2, "invalid RHS pair")?;
            let integral = a[0].as_str().ok_or("invalid RHS integral")?;
            let value = p.parse(a[1].as_str().ok_or("invalid RHS coefficient")?, limits)?;
            p.roundtrip(&value, limits)?;
            let value = substitute(&value, &substitutions, p, limits, &mut written_conditions)?;
            let key = integral_offsets(integral, &zero, &substitutions, p, limits)?;
            add_raw(
                &mut written_raw,
                key,
                p.context
                    .neg_with_limits(&value, limits.arithmetic())
                    .map_err(err)?,
                p,
                limits,
            )?;
        }
        require(
            written_raw
                .get(&target_offset)
                .is_some_and(|v| v.raw().is_one()),
            "nonunit written pivot: no silent normalization or division on a Case layer",
        )?;
        let seeds = strings(&rule["seeds"], "stored raw seed integrals")?;
        let (mut raw_rows, mut descriptors, mut raw_universe, seed_offsets) = sources(
            &seeds,
            &recenter,
            &substitutions,
            p,
            limits,
            &mut source_conditions,
        )?;
        if let Some(group) = symmetry {
            let chart = rule["chart"].as_str().ok_or("rule without chart")?;
            let (rows, descs, report) =
                symmetry_rows(group, chart, &seeds, &seed_offsets, p, raw_rows.len())?;
            for r in &rows {
                raw_universe.extend(r.keys().cloned());
            }
            require(
                raw_rows.len() + rows.len() <= limits.max_raw_rows,
                "raw source-row budget exceeded (with symmetry rows)",
            )?;
            raw_rows.extend(rows);
            descriptors.extend(descs);
            *symmetry_report = report;
            // a written rule that IS one geometry-checked symmetry row (all weights constant: the projected weight API
            // refuses constant-only frames) is certified by exact equality of the two rows on every column
            for (i, row) in raw_rows.iter().enumerate() {
                if descriptors[i].differentiated_loop != usize::MAX {
                    continue;
                }
                let negated: RawRow = row
                    .iter()
                    .map(|(k, v)| {
                        Ok((
                            k.clone(),
                            p.context
                                .neg_with_limits(v, limits.arithmetic())
                                .map_err(err)?,
                        ))
                    })
                    .collect::<Result<_>>()?;
                let same = *row == written_raw;
                if same || negated == written_raw {
                    return Ok(
                        json!({"schema":"rustred.stored-rule-certificate.v1","status":"S2_ONLY_EXACT_STORED_MEMBERSHIP",
                        "certificate_kind":"written rule equals ONE geometry-checked symmetry row exactly (constant frame; no weight reconstruction)",
                        "original_all_column_exact_product":true,"quotient_used":false,"zero_census_generated_or_used":false,
                        "archived_matrix_coefficients_used":false,"checked_original_columns":written_raw.len(),"raw_source_rows":raw_rows.len(),
                        "exhibited_weights":[{"original_source":descriptors[i],"coefficient":if same {"1"} else {"-1"}}],
                        "stored_native_rule":{"index":rule["index"],"target":rule["target"],"chart":rule["chart"]}}),
                    );
                }
            }
        }
        let mut terms = 0;
        for row in &raw_rows {
            for value in row.values() {
                charge(&mut terms, count(value), limits.max_coefficient_terms)?;
            }
        }
        for value in written_raw.values() {
            charge(&mut terms, count(value), limits.max_coefficient_terms)?;
        }
        let source_profile = coefficient_profile(raw_rows.iter().flat_map(BTreeMap::values));
        let written_profile = coefficient_profile(written_raw.values());
        eprintln!(
            "{}",
            json!({"phase":"independent_sources_prepared","raw_source_rows":raw_rows.len(),"structural_columns":raw_universe.len(),
            "source_coefficients":source_profile,"written_coefficients":written_profile,"shared_host_seconds":start.elapsed().as_secs_f64()})
        );
        // A nonzero written column absent from every freshly rebuilt source is
        // a finite-pool miss. Never obtain a synthetic key or assert invalidity
        // modulo zero sectors, other seeds, or a larger family source space.
        let nonzero_source_columns: BTreeSet<_> =
            raw_rows.iter().flat_map(|r| r.keys().cloned()).collect();
        require(
            written_raw
                .keys()
                .all(|k| nonzero_source_columns.contains(k)),
            "UNKNOWN_WRITTEN_COLUMN_ABSENT_FROM_SELECTED_ORIGINAL_SOURCE_POOL",
        )?;
        raw_universe.extend(written_raw.keys().cloned());
        require(
            raw_universe.len() <= limits.max_columns,
            "full original column budget exceeded",
        )?;
        let keys = public_keys(&seed_offsets, p)?;
        let universe = raw_universe
            .iter()
            .map(|k| {
                keys.get(k)
                    .cloned()
                    .ok_or_else(|| "UNKNOWN_PUBLIC_KEY_TRANSPORT_INCOMPLETE".into())
            })
            .collect::<Result<BTreeSet<_>>>()?;
        let target = keys
            .get(&target_offset)
            .ok_or("target missing from public genuine key dictionary")?
            .clone();
        let written = convert_row(&written_raw, &keys)?;
        let original = raw_rows
            .iter()
            .map(|r| convert_row(r, &keys))
            .collect::<Result<Vec<_>>>()?;
        let transformed = original
            .iter()
            .map(|r| transform(r, &target, &written, p, limits))
            .collect::<Result<Vec<_>>>()?;
        for row in &transformed {
            for value in row.values() {
                charge(&mut terms, count(value), limits.max_coefficient_terms)?;
            }
        }
        let profiles = json!({"original_A":source_profile,"written_R":written_profile,
            "transformed_B":coefficient_profile(transformed.iter().flat_map(BTreeMap::values))});
        let mut columns: Vec<_> = universe.iter().filter(|k| **k != target).cloned().collect();
        columns.push(target.clone());
        let frame_seconds = start.elapsed().as_secs_f64();
        eprintln!(
            "{}",
            json!({"phase":"frame_prepared","raw_source_rows":original.len(),"columns":columns.len(),"retained_coefficient_terms":terms,"coefficient_profiles":profiles,"shared_host_seconds":frame_seconds})
        );
        let scout_start = Instant::now();
        let (selected, mut scout_report) = if let Some(options) = source_support {
            let conditions: Vec<_> = source_conditions
                .iter()
                .chain(written_conditions.iter())
                .map(String::as_str)
                .collect();
            numeric_support_scout(
                &transformed,
                &original,
                &written,
                &columns,
                &target,
                &conditions,
                p,
                limits,
                options,
                forced_point,
            )?
        } else {
            scout(&transformed, &columns, &target, p, limits)?
        };
        if source_support.is_some() {
            validate_source_selection(&selected, descriptors.len())?;
            require(
                selected
                    .iter()
                    .all(|i| descriptors[*i].original_ordinal == *i),
                "UNKNOWN_SOURCE_SUPPORT_IDS: descriptor ordinal mismatch",
            )?;
            scout_report["descriptor_bridge"]=json!(selected.iter().enumerate().map(|(local,original)|json!({"proposed_local_ordinal":local,"original_source":descriptors[*original]})).collect::<Vec<_>>());
        }
        let scout_seconds = scout_start.elapsed().as_secs_f64();
        eprintln!(
            "{}",
            json!({"phase":"scout_finished","selected_rows":selected.len(),"shared_host_seconds":scout_seconds})
        );
        let direct_enabled = matches!(
            source_support.and_then(|o| o.weight_solver.as_ref()),
            Some(WeightSolver::DirectMinor)
        );
        let mut direct_info = None;
        let minor = if direct_enabled {
            for profile in profiles
                .as_object()
                .ok_or("invalid coefficient profiles")?
                .values()
            {
                require(
                    profile["max_numerator_total_degree"]
                        .as_u64()
                        .unwrap_or(u64::MAX)
                        <= u64::from(limits.max_degree)
                        && profile["max_denominator_total_degree"]
                            .as_u64()
                            .unwrap_or(u64::MAX)
                            <= u64::from(limits.max_degree),
                    "UNKNOWN_DIRECT_MINOR_BUDGET: original input coefficient degree",
                )?;
            }
            let residues: Vec<u64> =
                serde_json::from_value(scout_report["raw_point_residues"].clone()).map_err(err)?;
            let (minor, mut report) =
                select_original_pivot_minor(&original, &selected, &columns, &residues, p)?;
            let variables = DirectVariables::new(&original, &written, p)?;
            report["original_variables"] = json!(variables.original.len());
            report["active_variables"] = json!(variables.active.len());
            report["active_original_variable_positions"] =
                json!(variables.active_original_positions);
            direct_info = Some(report);
            Some(minor)
        } else {
            None
        };
        if profile_only {
            let mut result = json!({"schema":"rustred.stored-rule-profile.v1","status":"PROFILE_ONLY_NO_CERTIFICATE","S2_credit":false,
                "family_blake3":p.family_digest,"family_fingerprint":p.family.fingerprint(),"stored_native_rule":rule,
                "full_original_Case":{"fixed":case.fixed,"equations":case.equations},"raw_source_rows":original.len(),
                "raw_source_nonzeros":original.iter().map(BTreeMap::len).sum::<usize>(),"full_original_column_count":columns.len(),
                "selected_source_rows":selected.len(),"selected_original_ordinals":selected,"scout":scout_report,
                "aggregate_retained_coefficient_terms":terms,"zero_erased_columns":[],"zero_axiom_rows":0,"quotient_used":false,
                "coefficient_profiles":profiles,"native_header":header,
                "zero_census_generated_or_used":false,"archived_matrix_coefficients_used":false,
                "reconstruction_executed":false,"original_all_column_exact_product":false,"guard_transfer":false,
                "limits":limits,"timings_shared_host_seconds":{"frame_and_source":frame_seconds,"scout":scout_seconds,"total":start.elapsed().as_secs_f64()}});
            if let Some(options) = source_support {
                result["source_support"] = json!({"options":options,"proposal":scout_report});
            }
            if let Some(info) = direct_info {
                result["direct_minor"] = info;
            }
            return Ok(result);
        }
        let selected_b = selected
            .iter()
            .map(|i| transformed[*i].clone())
            .collect::<Vec<_>>();
        let selected_a = selected
            .iter()
            .map(|i| original[*i].clone())
            .collect::<Vec<_>>();
        let forbidden = universe.iter().filter(|k| **k != target).cloned().collect();
        let recon_start = Instant::now();
        let mut events = Vec::new();
        let (proposal_weights, weight_slots) = if let Some(minor) = minor.as_ref() {
            let (weights, report) = solve_direct_minor_weights(
                &original,
                &selected,
                &columns,
                minor,
                &written,
                p,
                limits,
                &mut events,
            )?;
            let info = direct_info.as_mut().ok_or("missing direct minor report")?;
            for (key, value) in report.as_object().ok_or("invalid direct minor report")? {
                info[key] = value.clone();
            }
            (weights, selected.len())
        } else {
            let proposal = reconstruct_projected_source_weights(&p.context,&selected_b,&target,&forbidden,limits.projected(),|event| {
            let value = match event {
                ProjectedSourceWeightEvent::FramePrepared { rows,columns,target_column,original_variables,active_variables } => json!({"event":"frame","rows":rows,"columns":columns,"target_column":target_column,"original_variables":original_variables,"active_variables":active_variables}),
                ProjectedSourceWeightEvent::Coefficient { column,probes,primes } => json!({"event":"coefficient","column":column,"probes":probes,"primes":primes}),
                ProjectedSourceWeightEvent::CoefficientPasses { column,oracle_probes,native_passes,primes } => json!({"event":"coefficient_passes","column":column,"oracle_probes":oracle_probes,"native_passes":native_passes,"primes":primes}),
                ProjectedSourceWeightEvent::WeightsStarted { rows,lower_nonzeros } => json!({"event":"weights_started","rows":rows,"lower_nonzeros":lower_nonzeros}),
                ProjectedSourceWeightEvent::WeightsFinished { nonzero_weights } => json!({"event":"weights_finished","nonzero_weights":nonzero_weights}),
                ProjectedSourceWeightEvent::ExactProductStarted { rows,columns } => json!({"event":"transformed_exact_product_started","rows":rows,"columns":columns}),
                ProjectedSourceWeightEvent::ExactProductFinished { output_terms } => json!({"event":"transformed_exact_product_finished","output_terms":output_terms}),
            }; eprintln!("{value}"); events.push(value);
        }).map_err(|e| format!("UNKNOWN_RECONSTRUCTION: {e}"))?;
            require(
                proposal.image.len() == 1
                    && proposal
                        .image
                        .get(&target)
                        .is_some_and(|v| v.raw().is_one()),
                "transformed full-image result is not exactly e_T",
            )?;
            (proposal.weights, proposal.prefix_rows)
        };
        let reconstruction_seconds = recon_start.elapsed().as_secs_f64();
        let mut witness_conditions = BTreeSet::new();
        for value in proposal_weights.values() {
            charge(&mut terms, count(value), limits.max_coefficient_terms)?;
            p.roundtrip(value, limits)?;
            if !value.raw().denominator.is_constant() {
                witness_conditions.insert(poly_text(&value.raw().denominator, &p.variables));
            }
        }
        let product_start = Instant::now();
        let full_weights = if source_support.is_some() {
            let mapped = embed_original_weights(&selected, &proposal_weights, original.len())?;
            validate_original_product(&original, &mapped, &columns, &written, p, limits)?;
            Some(mapped)
        } else {
            validate_original_product(
                &selected_a,
                &proposal_weights,
                &columns,
                &written,
                p,
                limits,
            )?;
            None
        };
        let product_seconds = product_start.elapsed().as_secs_f64();
        let weights = proposal_weights.iter().map(|(i,w)| json!({"selected_ordinal":i,"original_source":descriptors[selected[*i]],"coefficient":text(w,&p.variables)})).collect::<Vec<_>>();
        let source_rows = selected.iter().map(|i| json!({"descriptor":descriptors[*i],"terms":raw_rows[*i].iter().map(|(k,v)| json!([k,text(v,&p.variables)])).collect::<Vec<_>>()})).collect::<Vec<_>>();
        let encoded_substitutions = substitutions
            .iter()
            .skip(p.variables.len() - n)
            .map(|v| text(v, &p.variables))
            .collect::<Vec<_>>();
        let mut result = json!({
            "schema":"rustred.stored-rule-certificate.v1","status":"S2_ONLY_EXACT_STORED_MEMBERSHIP",
            "app_source_blake3":blake3::hash(include_str!("p_certify_stored_rule.rs").as_bytes()).to_hex().to_string(),
            "family_blake3":p.family_digest,"family_fingerprint":p.family.fingerprint(),"family_source":p.family_text,
            "source_coefficient_authority":"APP_OWNED_ORDINARY_IBP_DERIVATIVE_FROM_FAMILY_GEOMETRY",
            "public_generator_role":"integer key dictionary only; generated coefficients never enter A",
            "archived_matrix_coefficients_used":false,"zero_erased_columns":[],"zero_axiom_rows":0,"zero_census_generated_or_used":false,"quotient_used":false,
            "stored_native_rule":rule,"native_header":header,"native_header_order":{"producer_node_order":header["node_order"],"applied_integral_order":header["order"]},"chart":rule["chart"],
            "full_original_Case":{"fixed":case.fixed,"equations":case.equations},"affine_substitution":encoded_substitutions,
            "raw_seed_recenter_applied_once":recenter,"written_row_recenter_applied":false,
            "target_offset":target_offset,"written_signed_row":written_raw.iter().map(|(k,v)| json!([k,text(v,&p.variables)])).collect::<Vec<_>>(),
            "full_original_columns":columns.iter().map(|k| k.values()).collect::<Vec<_>>(),"full_original_column_count":columns.len(),
            "raw_source_rows":raw_rows.len(),"raw_source_nonzeros":raw_rows.iter().map(BTreeMap::len).sum::<usize>(),
            "selected_source_rows":selected.len(),"all_source_descriptors":descriptors,"selected_original_source_rows":source_rows,
            "exhibited_weights":weights,"reconstructed_weight_slots":if direct_enabled {0}else{weight_slots},"aggregate_retained_coefficient_terms":terms,
            "transformed_product_validated_by_public_API":!direct_enabled,"original_all_column_exact_product":true,
            "checked_original_columns":columns.len(),"column_transform":{"P":"I-e_T*R_rest","P_inverse":"I+e_T*R_rest","R_T_exactly_one":true,"R_rest_T_exactly_zero":true,"nilpotent_square_exactly_zero":true},
            "coefficient_profiles":profiles,"witness_coefficient_profile":coefficient_profile(proposal_weights.values()),
            "variable_map_roundtrip_checked":true,"pivot_normalized_without_division":true,
            "input_source_nonzero_conditions":source_conditions,"witness_denominator_obligations":witness_conditions,
            "written_coefficient_nonzero_conditions":written_conditions,"existing_literal_full_AND_guards":rule["exceptions"],
            "existing_guard_epoch":header.get("guard_version").cloned().unwrap_or_else(||json!("UNKNOWN_NOT_SERIALIZED")),"guard_version_upgraded":false,"guards_source_pole_layers_closed":false,
            "guard_transfer":false,"parent_node_or_table_closure":false,"descent_checked":false,
            "scout":scout_report,"events":events,"limits":limits,
            "timings_shared_host_seconds":{"frame_and_source":frame_seconds,"reconstruction":reconstruction_seconds,"original_exact_product":product_seconds,"total":start.elapsed().as_secs_f64()}
        });
        if let Some(options) = source_support {
            result["source_support"] = json!({"options":options,"proposal":scout_report,
                "full_original_product_source_rows":original.len(),"full_weight_row_domain":original.len(),
                "chosen_zero_omitted_source_count":original.len()-selected.len(),
                "exact_nonzero_original_source_ordinals":full_weights.as_ref().ok_or("missing original weight embedding")?.keys().copied().collect::<Vec<_>>(),
                "reconstruction_local_to_original":selected,"full_original_A_used_for_final_product":true});
        }
        if let Some(mut info) = direct_info {
            info["original_full_product_validated"] = json!(true);
            result["direct_minor"] = info;
            result["directly_solved_weight_slots"] = json!(weight_slots);
        }
        Ok(result)
    }

    fn execute(
        request: &Request,
        cache: &mut BTreeMap<String, Prepared>,
        profile_only: bool,
    ) -> Result<Value> {
        require(
            request.schema == "rustred.stored-rule-certificate-request.v1",
            "unsupported request schema",
        )?;
        request.limits.validate()?;
        if let Some(options) = &request.source_support {
            options.validate(&request.limits)?;
        }
        let family_bytes = read_bounded(&request.family_file, request.limits.max_input_bytes)?;
        let family_text = String::from_utf8(family_bytes).map_err(err)?;
        let digest = blake3::hash(family_text.as_bytes()).to_hex().to_string();
        let cache_hit = cache.contains_key(&digest);
        if !cache_hit {
            cache.insert(digest.clone(), prepare(family_text, &request.limits)?);
        }
        let (header, rule, provenance) = origin(request)?;
        let group = match &request.symmetry_rows {
            None => None,
            Some(sr) => {
                require(
                    sr.record_bytes <= request.limits.max_input_bytes,
                    "symmetry_group record byte limit",
                )?;
                let mut file = File::open(&request.origin.table).map_err(err)?;
                if sr.byte_offset > 0 {
                    file.seek(SeekFrom::Start(sr.byte_offset - 1))
                        .map_err(err)?;
                    let mut byte = [0];
                    file.read_exact(&mut byte).map_err(err)?;
                    require(
                        byte[0] == b'\n',
                        "symmetry_group address is not a record boundary",
                    )?;
                }
                file.seek(SeekFrom::Start(sr.byte_offset)).map_err(err)?;
                let mut bytes = vec![0; sr.record_bytes];
                file.read_exact(&mut bytes).map_err(err)?;
                require(
                    bytes.last() == Some(&b'\n'),
                    "symmetry_group record must include its LF boundary",
                )?;
                let v: Value = serde_json::from_slice(&bytes).map_err(err)?;
                Some((v, blake3::hash(&bytes).to_hex().to_string()))
            }
        };
        let mut symmetry_report = Value::Null;
        let mut result = certify_with_support_sym(
            &cache[&digest],
            &header,
            &rule,
            &request.limits,
            profile_only,
            request.source_support.as_ref(),
            None,
            group.as_ref().map(|g| &g.0),
            request.numeric_case_frame,
            &mut symmetry_report,
        )?;
        if let Some((_, h)) = &group {
            symmetry_report["record_blake3"] = json!(h);
            symmetry_report["record_address"] = json!(request.symmetry_rows);
            result["symmetry_rows"] = symmetry_report;
        }
        result["app_source_blake3"] = json!(
            blake3::hash(include_str!("p_certify_stored_rule.rs").as_bytes())
                .to_hex()
                .to_string()
        );
        result["input_provenance"] = provenance;
        result["family_file"] = json!(request.family_file);
        result["immutable_family_base_IBP_cache_hit"] = json!(cache_hit);
        result["archive_frame_reference_only"] = json!(request.archive_frame);
        result["archive_frame_read_for_mathematical_authority"] = json!(false);
        Ok(result)
    }

    pub fn run() -> Result<()> {
        let args: Vec<_> = std::env::args().skip(1).collect();
        require(
            args.len() == 4
                && (args[0] == "--request" || args[0] == "--profile-request")
                && args[2] == "--out",
            "usage: p_certify_stored_rule --request|--profile-request REQUEST.json --out REPORT.json (a JSON array is a batch)",
        )?;
        let profile_only = args[0] == "--profile-request";
        let bytes = read_bounded(Path::new(&args[1]), 16 * 1024 * 1024)?;
        let input: Value = serde_json::from_slice(&bytes).map_err(err)?;
        let requests: Vec<Request> = if input.is_array() {
            serde_json::from_value(input).map_err(err)?
        } else {
            vec![serde_json::from_value(input).map_err(err)?]
        };
        let mut cache = BTreeMap::new();
        let mut output = Vec::new();
        let mut native_panicked = false;
        for request in &requests {
            if native_panicked {
                output.push(json!({"schema":"rustred.stored-rule-certificate.v1","status":"UNKNOWN_NOT_RUN_AFTER_NATIVE_PANIC","origin":request.origin,"S2_credit":false,"guard_transfer":false}));
                continue;
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                execute(request, &mut cache, profile_only)
            }));
            output.push(match result {
                Ok(Ok(v))=>v,
                Ok(Err(e))=>json!({"schema":"rustred.stored-rule-certificate.v1","status":"UNKNOWN_NO_CERTIFICATE","reason":e,"origin":request.origin,"S2_credit":false,"guard_transfer":false,"global_nonmembership_claim":false}),
                Err(_)=>{native_panicked=true;json!({"schema":"rustred.stored-rule-certificate.v1","status":"UNKNOWN_NATIVE_PANIC","origin":request.origin,"S2_credit":false,"guard_transfer":false})},
            });
        }
        let all = output.iter().all(|v| {
            v["status"]
                == if profile_only {
                    "PROFILE_ONLY_NO_CERTIFICATE"
                } else {
                    "S2_ONLY_EXACT_STORED_MEMBERSHIP"
                }
        });
        let result = if output.len() == 1 {
            output.remove(0)
        } else {
            json!({"schema":"rustred.stored-rule-certificate-batch.v1","results":output})
        };
        fs::write(&args[3], serde_json::to_vec_pretty(&result).map_err(err)?).map_err(err)?;
        if !all {
            std::process::exit(1);
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const TADPOLE: &str = "I(loops(k),externals(),dimension(d),prop(D1,k^2+1,1))";
        const BUBBLE: &str = "I(loops(k),externals(q),dimension(d),prop(D1,k^2+1,1),prop(D2,(k-q)^2+2,1),gram(q,q,1))";
        fn limits() -> Limits {
            Limits {
                max_input_bytes: 65536,
                max_raw_rows: 64,
                max_columns: 128,
                max_coefficient_terms: 100000,
                max_degree: 8,
                max_probes: 2000,
                max_attempts: 3,
                max_primes: 4,
                max_cached_images: 128,
                max_cached_values: 100000,
                max_weight_slots: 64,
                max_scout_points: 3,
            }
        }
        fn header(family: &str, mask: &str) -> Value {
            let priority = (0..mask.len()).collect::<Vec<_>>();
            json!({"type":"header","family_source":family,"mask":mask,"guard_version":2,
                "fixture_kind":"ANALYTIC_FRONTEND_CONTROL",
                "node_order":{"name":"explicit_tiny_control","slot_permutation":null,"coordinate_priority":null,"source_order":"Input"},
                "order":{"support_priority":priority,"coordinate_priority":priority,"two_sided":[]}})
        }
        fn rule(rhs: Value) -> Value {
            json!({"type":"rule","index":0,"chart":"1","fixed":[null],"equations":[],
                "recenter":[0],"raw_pivot_encoded":[128],"target":"I(n0)","rhs":rhs,
                "seeds":["I(n0-1)","I(n0-2)"],"exceptions":[]})
        }
        fn assert_equal(a: &IndexedCoefficient, b: &IndexedCoefficient) {
            assert_eq!(a.raw(), b.raw());
        }
        fn support(max_rows: usize) -> SourceSupport {
            SourceSupport {
                mode: SourceSupportMode::NumericCircuit,
                max_rows,
                weight_solver: None,
            }
        }
        fn reversed_seed_rule(rhs: Value) -> Value {
            let mut r = rule(rhs);
            r["seeds"] = json!(["I(n0-2)", "I(n0-1)"]);
            r
        }
        fn r1() -> Value {
            reversed_seed_rule(json!([["I(n0-1)", "-(d-2*n0+2)/(2*n0-2)"]]))
        }
        fn r2() -> Value {
            reversed_seed_rule(json!([
                ["I(n0-1)", "-(d-2*n0+2)/(2*n0-2)-(2*n0-4)"],
                ["I(n0-2)", "-(d-2*n0+4)"]
            ]))
        }

        #[test]
        fn numeric_support_is_absent_or_null_by_default_and_reduces_unused_rows() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let h = header(TADPOLE, "1");
            let input = json!({"schema":"rustred.stored-rule-certificate-request.v1","family_file":"unused.sym",
                "origin":{"table":"unused.jsonl","index":0,"byte_offset":0,"record_bytes":1},"archive_frame":null,"limits":l});
            let absent: Request = serde_json::from_value(input.clone()).unwrap();
            let mut null = input;
            null["source_support"] = Value::Null;
            let explicit_null: Request = serde_json::from_value(null).unwrap();
            assert!(absent.source_support.is_none() && explicit_null.source_support.is_none());
            let default = certify(&p, &h, &r1(), &l, false).unwrap();
            let shrunk =
                certify_with_support(&p, &h, &r1(), &l, false, Some(&support(1)), Some(&[13, 5]))
                    .unwrap();
            assert_eq!(default["selected_source_rows"], 2);
            assert!(default.get("source_support").is_none());
            assert_eq!(shrunk["selected_source_rows"], 1);
            assert_eq!(
                shrunk["source_support"]["proposal"]["proposed_original_ordinals"],
                json!([1])
            );
            assert_eq!(
                shrunk["source_support"]["chosen_zero_omitted_source_count"],
                1
            );
            assert_eq!(
                shrunk["source_support"]["full_original_product_source_rows"],
                2
            );
            assert_eq!(
                shrunk["source_support"]["exact_nonzero_original_source_ordinals"],
                json!([1])
            );
            assert_eq!(shrunk["full_original_column_count"], 3);
            for field in [
                "stored_native_rule",
                "written_signed_row",
                "full_original_columns",
                "full_original_Case",
                "affine_substitution",
                "input_source_nonzero_conditions",
                "written_coefficient_nonzero_conditions",
                "existing_literal_full_AND_guards",
                "existing_guard_epoch",
                "original_all_column_exact_product",
            ] {
                assert_eq!(
                    shrunk[field], default[field],
                    "changed default semantics: {field}"
                );
            }
        }

        #[test]
        fn numeric_support_certifies_two_different_written_relations() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let h = header(TADPOLE, "1");
            let first =
                certify_with_support(&p, &h, &r1(), &l, false, Some(&support(2)), Some(&[13, 5]))
                    .unwrap();
            let second =
                certify_with_support(&p, &h, &r2(), &l, false, Some(&support(2)), Some(&[13, 5]))
                    .unwrap();
            assert_ne!(
                first["stored_native_rule"]["rhs"],
                second["stored_native_rule"]["rhs"]
            );
            assert_eq!(first["selected_source_rows"], 1);
            assert_eq!(second["selected_source_rows"], 2);
            assert_eq!(
                second["source_support"]["proposal"]["proposed_original_ordinals"],
                json!([0, 1])
            );
            for proof in [&first, &second] {
                assert_eq!(proof["status"], "S2_ONLY_EXACT_STORED_MEMBERSHIP");
                assert_eq!(proof["original_all_column_exact_product"], true);
                assert_eq!(
                    proof["source_support"]["full_original_A_used_for_final_product"],
                    true
                );
                assert_eq!(proof["source_support"]["full_weight_row_domain"], 2);
                assert_eq!(proof["checked_original_columns"], 3);
                assert_eq!(proof["zero_erased_columns"], json!([]));
                assert_eq!(proof["guard_transfer"], false);
            }
        }

        #[test]
        fn special_point_bad_support_is_unknown_and_missing_column_is_retained() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let h = header(TADPOLE, "1");
            // d=0,n=2 makes A0 zero and hides its GENERIC contribution to R2.
            // Written denominators remain nonzero; this is a bad proposal, not
            // an unusable input point or a change of the full generic Case.
            let profile =
                certify_with_support(&p, &h, &r2(), &l, true, Some(&support(2)), Some(&[0, 2]))
                    .unwrap();
            assert_eq!(profile["selected_original_ordinals"], json!([1]));
            assert_eq!(profile["full_original_column_count"], 3);
            assert_eq!(
                profile["source_support"]["proposal"]["numeric_product_all_U"],
                true
            );
            let error =
                certify_with_support(&p, &h, &r2(), &l, false, Some(&support(2)), Some(&[0, 2]))
                    .unwrap_err();
            assert!(error.contains("UNKNOWN_RECONSTRUCTION"), "{error}");

            // Independent hand-calculus fixture checks the final authority too:
            // W=[0,1/(2n-2)] proves R1, but cannot prove the distinct generic R2.
            let keys = public_keys(&[vec![-2], vec![-1]], &p).unwrap();
            let parse = |s: &str| p.parse(s, &l).unwrap();
            let a0 = Row::from([
                (keys[&vec![-2]].clone(), parse("d-2*n0+4")),
                (keys[&vec![-1]].clone(), parse("2*n0-4")),
            ]);
            let a1 = Row::from([
                (keys[&vec![-1]].clone(), parse("d-2*n0+2")),
                (keys[&vec![0]].clone(), parse("2*n0-2")),
            ]);
            let written = Row::from([
                (keys[&vec![-2]].clone(), parse("d-2*n0+4")),
                (
                    keys[&vec![-1]].clone(),
                    parse("(d-2*n0+2)/(2*n0-2)+(2*n0-4)"),
                ),
                (keys[&vec![0]].clone(), p.context.one()),
            ]);
            let columns = vec![
                keys[&vec![-2]].clone(),
                keys[&vec![-1]].clone(),
                keys[&vec![0]].clone(),
            ];
            let wrong = BTreeMap::from([(1, parse("1/(2*n0-2)"))]);
            assert!(
                validate_original_product(&[a0, a1], &wrong, &columns, &written, &p, &l)
                    .unwrap_err()
                    .contains("UNKNOWN_ORIGINAL_PRODUCT_MISMATCH")
            );
        }

        #[test]
        fn numeric_support_tracks_dependent_empty_and_nonunit_l_rows() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let h = header(TADPOLE, "1");
            let mut duplicate = r1();
            duplicate["seeds"] = json!(["I(n0-2)", "I(n0-2)", "I(n0-1)"]);
            let generic = certify_with_support(
                &p,
                &h,
                &duplicate,
                &l,
                true,
                Some(&support(1)),
                Some(&[13, 5]),
            )
            .unwrap();
            let g = &generic["source_support"]["proposal"];
            assert_eq!(g["accepted_source_ordinals"], json!([0, 2]));
            assert_eq!(g["accepted_native_L_rows"], json!([0, 2]));
            assert_eq!(g["proposed_original_ordinals"], json!([2]));
            let empty = certify_with_support(
                &p,
                &h,
                &duplicate,
                &l,
                true,
                Some(&support(1)),
                Some(&[0, 2]),
            )
            .unwrap();
            let e = &empty["source_support"]["proposal"];
            assert_eq!(e["accepted_source_ordinals"], json!([2]));
            assert_eq!(e["accepted_native_L_rows"], json!([0]));
            assert_eq!(e["proposed_original_ordinals"], json!([2]));
            // Native accepted L at the generic R2 point has diagonals7 and8.
            let field = Zp64::new((1u64 << 61) - 1);
            let mut lower = SparseMatrix::new(0, 2, field.clone());
            lower.add_row(vec![field.to_element(7)], vec![0]);
            lower.add_row(
                vec![
                    field.to_element(field.get_prime() - 56),
                    field.to_element(8),
                ],
                vec![0, 1],
            );
            let weights = numeric_original_weights(&lower, &[0, 1], &field).unwrap();
            assert!(field.is_one(&weights[0]));
            assert!(field.is_one(&field.mul(&weights[1], &field.to_element(8))));
        }

        #[test]
        fn numeric_support_refuses_bad_ids_limits_and_re_solves_invalid_r() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let h = header(TADPOLE, "1");
            for ids in [vec![], vec![0, 0], vec![1, 0], vec![2]] {
                assert!(validate_source_selection(&ids, 2).is_err());
            }
            assert!(validate_source_selection(&[0, 1], 2).is_ok());
            assert!(
                embed_original_weights(&[1], &BTreeMap::from([(1, p.context.one())]), 2).is_err()
            );
            assert!(support(0).validate(&l).is_err());
            assert!(support(65).validate(&l).is_err());
            let cap =
                certify_with_support(&p, &h, &r2(), &l, false, Some(&support(1)), Some(&[13, 5]))
                    .unwrap_err();
            assert!(cap.contains("UNKNOWN_SOURCE_SUPPORT_LIMIT"), "{cap}");
            let invalid = reversed_seed_rule(json!([["I(n0-1)", "-(d-2*n0+2)/(2*n0-2)+1"]]));
            let error = certify_with_support(
                &p,
                &h,
                &invalid,
                &l,
                false,
                Some(&support(2)),
                Some(&[13, 5]),
            )
            .unwrap_err();
            assert!(
                error.contains("UNKNOWN_NUMERIC_SUPPORT_NO_TARGET"),
                "{error}"
            );
        }

        #[test]
        fn numeric_support_admits_post_hit_input_denominators_and_condition_ledger() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let keys = public_keys(&[vec![-1], vec![-2]], &p).unwrap();
            let parse = |s: &str| p.parse(s, &l).unwrap();
            let needed = Row::from([
                (keys[&vec![-1]].clone(), parse("d-2*n0+2")),
                (keys[&vec![0]].clone(), parse("2*n0-2")),
            ]);
            // A test-only rationally rescaled ordinary IBP after the target hit
            // has a pole. It is NOT a production source option or a new basis.
            let post_hit = Row::from([
                (keys[&vec![-2]].clone(), parse("(d-2*n0+4)/(n0-5)")),
                (keys[&vec![-1]].clone(), parse("(2*n0-4)/(n0-5)")),
            ]);
            let written = Row::from([
                (keys[&vec![-1]].clone(), parse("(d-2*n0+2)/(2*n0-2)")),
                (keys[&vec![0]].clone(), p.context.one()),
            ]);
            let original = vec![needed, post_hit];
            let target = keys[&vec![0]].clone();
            let transformed = original
                .iter()
                .map(|row| transform(row, &target, &written, &p, &l).unwrap())
                .collect::<Vec<_>>();
            let columns = vec![
                keys[&vec![-2]].clone(),
                keys[&vec![-1]].clone(),
                target.clone(),
            ];
            assert!(
                numeric_circuit_at_point(
                    &transformed,
                    &original,
                    &written,
                    &columns,
                    &target,
                    &[],
                    &p,
                    &l,
                    &support(2),
                    &[13, 5]
                )
                .unwrap()
                .is_none()
            );
            assert!(
                numeric_circuit_at_point(
                    &transformed,
                    &original,
                    &written,
                    &columns,
                    &target,
                    &["d-11"],
                    &p,
                    &l,
                    &support(2),
                    &[11, 4]
                )
                .unwrap()
                .is_none()
            );
        }

        fn direct_support(max_rows: usize) -> SourceSupport {
            SourceSupport {
                weight_solver: Some(WeightSolver::DirectMinor),
                ..support(max_rows)
            }
        }

        #[test]
        fn direct_minor_is_off_for_absent_null_and_existing_support_options() {
            let absent: SourceSupport =
                serde_json::from_value(json!({"mode":"numeric_circuit","max_rows":2})).unwrap();
            let null: SourceSupport = serde_json::from_value(
                json!({"mode":"numeric_circuit","max_rows":2,"weight_solver":null}),
            )
            .unwrap();
            assert!(absent.weight_solver.is_none() && null.weight_solver.is_none());
            assert_eq!(
                serde_json::to_value(&absent).unwrap(),
                json!({"mode":"numeric_circuit","max_rows":2})
            );
            assert_eq!(
                serde_json::to_value(&absent).unwrap(),
                serde_json::to_value(&null).unwrap()
            );
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let h = header(TADPOLE, "1");
            let a = certify_with_support(&p, &h, &r2(), &l, false, Some(&absent), Some(&[13, 5]))
                .unwrap();
            let b = certify_with_support(&p, &h, &r2(), &l, false, Some(&null), Some(&[13, 5]))
                .unwrap();
            for key in [
                "stored_native_rule",
                "source_support",
                "exhibited_weights",
                "events",
                "full_original_columns",
                "original_all_column_exact_product",
                "transformed_product_validated_by_public_API",
            ] {
                assert_eq!(a[key], b[key], "default changed {key}");
            }
            assert!(a.get("direct_minor").is_none());
            for illegal in [
                json!({"mode":"numeric_circuit","max_rows":2,"weight_solver":"other"}),
                json!({"mode":"numeric_circuit","max_rows":2,"weight_solver":"direct_minor","minor_columns":[0]}),
            ] {
                assert!(serde_json::from_value::<SourceSupport>(illegal).is_err());
            }
        }

        #[test]
        fn direct_minor_certifies_two_literal_geometry_relations_without_reconstruction() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let h = header(TADPOLE, "1");
            for r in [r1(), r2()] {
                let proof = certify_with_support(
                    &p,
                    &h,
                    &r,
                    &l,
                    false,
                    Some(&direct_support(2)),
                    Some(&[13, 5]),
                )
                .unwrap();
                let reconstructed =
                    certify_with_support(&p, &h, &r, &l, false, Some(&support(2)), Some(&[13, 5]))
                        .unwrap();
                for key in [
                    "stored_native_rule",
                    "full_original_Case",
                    "full_original_columns",
                    "written_signed_row",
                    "exhibited_weights",
                    "input_source_nonzero_conditions",
                    "witness_denominator_obligations",
                    "written_coefficient_nonzero_conditions",
                    "existing_literal_full_AND_guards",
                ] {
                    assert_eq!(
                        proof[key], reconstructed[key],
                        "different literal proof {key}"
                    );
                }
                assert_eq!(proof["original_all_column_exact_product"], true);
                assert_eq!(proof["transformed_product_validated_by_public_API"], false);
                assert_eq!(
                    proof["direct_minor"]["original_full_product_validated"],
                    true
                );
                assert_eq!(proof["direct_minor"]["reconstruction_executed"], false);
                assert_eq!(proof["reconstructed_weight_slots"], 0);
                assert_eq!(
                    proof["directly_solved_weight_slots"],
                    proof["selected_source_rows"]
                );
                assert!(
                    proof["events"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|v| v["event"].as_str().unwrap().starts_with("direct_minor_"))
                );
                let profile = certify_with_support(
                    &p,
                    &h,
                    &r,
                    &l,
                    true,
                    Some(&direct_support(2)),
                    Some(&[13, 5]),
                )
                .unwrap();
                assert_eq!(profile["direct_minor"]["exact_solve_executed"], false);
                assert_eq!(profile["S2_credit"], false);
            }
        }

        #[test]
        fn direct_minor_nonunit_swapped_pivots_and_minor_only_wrong_row() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let keys = public_keys(&[vec![-2], vec![-1]], &p).unwrap();
            let columns: Vec<_> = [-2, -1, 0]
                .iter()
                .map(|i| keys[&vec![*i]].clone())
                .collect();
            let row = |values: [&str; 3]| -> Row {
                columns
                    .iter()
                    .cloned()
                    .zip(values.map(|v| p.parse(v, &l).unwrap()))
                    .filter(|(_, v)| !v.raw().is_zero())
                    .collect()
            };
            let original = vec![row(["0", "8", "1"]), row(["7", "0", "1"])];
            let (minor, _) =
                select_original_pivot_minor(&original, &[0, 1], &columns, &[13, 5], &p).unwrap();
            assert_eq!(minor, vec![0, 1]);
            for (desired, expected) in [
                (row(["7/2", "4", "1"]), ["1/2", "1/2"]),
                (row(["14/3", "8/3", "1"]), ["1/3", "2/3"]),
            ] {
                let (w, info) = solve_direct_minor_weights(
                    &original,
                    &[0, 1],
                    &columns,
                    &minor,
                    &desired,
                    &p,
                    &l,
                    &mut Vec::new(),
                )
                .unwrap();
                assert_eq!(info["active_variables"], 0);
                assert_eq!(info["injective_variable_map_roundtrip_checked"], true);
                assert_eq!(info["native_exact_pivots"][0]["weight_variable"], 1);
                assert_eq!(info["native_exact_pivots"][1]["weight_variable"], 0);
                assert_equal(
                    &p.parse(
                        info["native_exact_pivots"][0]["native_pivot"]
                            .as_str()
                            .unwrap(),
                        &l,
                    )
                    .unwrap(),
                    &p.parse("7", &l).unwrap(),
                );
                assert_equal(
                    &p.parse(
                        info["native_exact_pivots"][1]["native_pivot"]
                            .as_str()
                            .unwrap(),
                        &l,
                    )
                    .unwrap(),
                    &p.parse("8", &l).unwrap(),
                );
                for (i, value) in expected.iter().enumerate() {
                    assert_equal(&w[&i], &p.parse(value, &l).unwrap());
                }
                validate_original_product(&original, &w, &columns, &desired, &p, &l).unwrap();
            }
            // This mutant is freshly solved on C, not tested with old weights.
            let mutant = row(["9/2", "4", "1"]);
            let (w, _) = solve_direct_minor_weights(
                &original,
                &[0, 1],
                &columns,
                &minor,
                &mutant,
                &p,
                &l,
                &mut Vec::new(),
            )
            .unwrap();
            assert_equal(&w[&0], &p.parse("1/2", &l).unwrap());
            assert_equal(&w[&1], &p.parse("9/14", &l).unwrap());
            assert!(
                validate_original_product(&original, &w, &columns, &mutant, &p, &l)
                    .unwrap_err()
                    .contains("UNKNOWN_ORIGINAL_PRODUCT_MISMATCH")
            );
        }

        #[test]
        fn direct_minor_rejects_bad_support_columns_and_budgets() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let keys = public_keys(&[vec![-2], vec![-1]], &p).unwrap();
            let columns: Vec<_> = [-2, -1, 0]
                .iter()
                .map(|i| keys[&vec![*i]].clone())
                .collect();
            let row = |values: [&str; 3]| -> Row {
                columns
                    .iter()
                    .cloned()
                    .zip(values.map(|v| p.parse(v, &l).unwrap()))
                    .filter(|(_, v)| !v.raw().is_zero())
                    .collect()
            };
            let original = vec![row(["0", "8", "1"]), row(["7", "0", "1"])];
            let desired = row(["7/2", "4", "1"]);
            for ids in [vec![], vec![0, 0], vec![1, 0], vec![2]] {
                assert!(
                    select_original_pivot_minor(&original, &ids, &columns, &[13, 5], &p).is_err()
                );
            }
            assert!(
                select_original_pivot_minor(
                    &[original[0].clone(), original[0].clone()],
                    &[0, 1],
                    &columns,
                    &[13, 5],
                    &p
                )
                .unwrap_err()
                .contains("RANK")
            );
            assert!(
                select_original_pivot_minor(&[Row::new()], &[0], &columns, &[13, 5], &p).is_err()
            );
            for c in [vec![], vec![0, 0], vec![1, 0], vec![0, 3]] {
                assert!(
                    solve_direct_minor_weights(
                        &original,
                        &[0, 1],
                        &columns,
                        &c,
                        &desired,
                        &p,
                        &l,
                        &mut Vec::new()
                    )
                    .is_err()
                );
            }
            let (c, _) =
                select_original_pivot_minor(&original, &[0], &columns, &[13, 5], &p).unwrap();
            let (w, _) = solve_direct_minor_weights(
                &original,
                &[0],
                &columns,
                &c,
                &desired,
                &p,
                &l,
                &mut Vec::new(),
            )
            .unwrap();
            let embedded = embed_original_weights(&[0], &w, original.len()).unwrap();
            assert!(
                validate_original_product(&original, &embedded, &columns, &desired, &p, &l)
                    .is_err()
            );
            let mut small = l.clone();
            small.max_weight_slots = 1;
            assert!(
                solve_direct_minor_weights(
                    &original,
                    &[0, 1],
                    &columns,
                    &[0, 1],
                    &desired,
                    &p,
                    &small,
                    &mut Vec::new()
                )
                .is_err()
            );
            small = l.clone();
            small.max_coefficient_terms = 3;
            assert!(
                solve_direct_minor_weights(
                    &original,
                    &[0, 1],
                    &columns,
                    &[0, 1],
                    &desired,
                    &p,
                    &small,
                    &mut Vec::new()
                )
                .is_err()
            );
            small = l.clone();
            small.max_degree = 1;
            let high = vec![row(["0", "n0^2+8", "1"]), original[1].clone()];
            assert!(
                solve_direct_minor_weights(
                    &high,
                    &[0, 1],
                    &columns,
                    &[0, 1],
                    &desired,
                    &p,
                    &small,
                    &mut Vec::new()
                )
                .unwrap_err()
                .contains("degree")
            );
        }

        #[test]
        fn direct_minor_preserves_full_case_and_conditions() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let h = header(TADPOLE, "1");
            let mut r = r2();
            r["equations"] = json!(["n0-5"]);
            r["exceptions"] = json!([["n0-3", "d-2"], ["n0-4"]]);
            let proof = certify_with_support(
                &p,
                &h,
                &r,
                &l,
                false,
                Some(&direct_support(2)),
                Some(&[13, 5]),
            )
            .unwrap();
            assert_eq!(
                proof["full_original_Case"],
                json!({"fixed":[null],"equations":["n0-5"]})
            );
            assert_eq!(proof["existing_literal_full_AND_guards"], r["exceptions"]);
            assert_eq!(proof["direct_minor"]["original_variables"], 2);
            assert_eq!(proof["direct_minor"]["active_variables"], 1);
            assert_eq!(
                proof["direct_minor"]["injective_variable_map_roundtrip_checked"],
                true
            );
            assert_eq!(
                proof["direct_minor"]["no_additional_quotient_or_substitution"],
                true
            );
            assert_eq!(proof["original_all_column_exact_product"], true);
            assert_eq!(proof["guard_transfer"], false);
            assert_eq!(proof["guards_source_pole_layers_closed"], false);
            r["fixed"] = json!([4]);
            assert!(
                certify_with_support(
                    &p,
                    &h,
                    &r,
                    &l,
                    false,
                    Some(&direct_support(2)),
                    Some(&[13, 5])
                )
                .is_err()
            );
        }

        #[test]
        fn direct_minor_bad_numeric_support_and_fresh_geometry_mutant_fail_closed() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let h = header(TADPOLE, "1");
            let bad = certify_with_support(
                &p,
                &h,
                &r2(),
                &l,
                false,
                Some(&direct_support(2)),
                Some(&[0, 2]),
            )
            .unwrap_err();
            assert!(bad.contains("UNKNOWN_ORIGINAL_PRODUCT_MISMATCH"), "{bad}");
            let mut mutant = r1();
            mutant["rhs"][0][1] = json!("-(d-2*n0+2)/(2*n0-2)+1");
            assert!(
                certify_with_support(
                    &p,
                    &h,
                    &mutant,
                    &l,
                    false,
                    Some(&direct_support(2)),
                    Some(&[13, 5])
                )
                .is_err()
            );
        }

        #[test]
        fn independently_differentiates_massive_tadpole() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let case = Case {
                fixed: vec![None],
                equations: vec![],
            };
            let s = case_substitution(&case, &p, &l).unwrap();
            let (rows, descriptors, _, _) =
                sources(&["I(n0-1)".into()], &[0], &s, &p, &l, &mut BTreeSet::new()).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].len(), 2);
            assert_eq!(descriptors[0].differentiated_loop, 0);
            assert_equal(&rows[0][&vec![-1]], &p.parse("d-2*n0+2", &l).unwrap());
            assert_equal(&rows[0][&vec![0]], &p.parse("2*n0-2", &l).unwrap());
            let (translated, _, _, _) =
                sources(&["I(n0-2)".into()], &[1], &s, &p, &l, &mut BTreeSet::new()).unwrap();
            assert_eq!(
                rows[0].keys().collect::<Vec<_>>(),
                translated[0].keys().collect::<Vec<_>>()
            );
            for (key, value) in &rows[0] {
                assert_equal(value, &translated[0][key]);
            }
        }

        #[test]
        fn independent_massless_bubble_handcheck_shifts_both_keys_and_powers() {
            let l = limits();
            let p=prepare("I(loops(k),externals(q),dimension(d),prop(D1,k^2,1),prop(D2,(k-q)^2,1),gram(q,q,1))".into(),&l).unwrap();
            let s = case_substitution(
                &Case {
                    fixed: vec![None, None],
                    equations: vec![],
                },
                &p,
                &l,
            )
            .unwrap();
            for (seed, recenter) in [
                ("I(n0,n1)", vec![0, 0]),
                ("I(n0,n1-1)", vec![0, 0]),
                ("I(n0,n1-2)", vec![0, 1]),
            ] {
                let (rows, descriptors, _, _) =
                    sources(&[seed.into()], &recenter, &s, &p, &l, &mut BTreeSet::new()).unwrap();
                let i = descriptors
                    .iter()
                    .position(|d| d.contraction == "loop:0")
                    .unwrap();
                let shifted = seed != "I(n0,n1)";
                let offset = if shifted { -1 } else { 0 };
                let power = if shifted { "n1-1" } else { "n1" };
                assert_eq!(rows[i].len(), 3);
                assert_equal(
                    &rows[i][&vec![0, offset]],
                    &p.parse(&format!("d-2*n0-({power})"), &l).unwrap(),
                );
                assert_equal(
                    &rows[i][&vec![-1, offset + 1]],
                    &p.parse(&format!("-({power})"), &l).unwrap(),
                );
                assert_equal(&rows[i][&vec![0, offset + 1]], &p.parse(power, &l).unwrap());
            }
        }

        #[test]
        fn independent_external_and_loop_derivatives_match_public_generator_up_to_content() {
            for (family_text, seed, n) in [
                (BUBBLE, "I(n0-1,n1-2)", 2),
                (
                    "I(loops(k,l),externals(),dimension(d),prop(D1,k^2+1,1),prop(D2,l^2+2,1),prop(D3,(k-l)^2+3,1))",
                    "I(n0-1,n1-2,n2)",
                    3,
                ),
            ] {
                let l = limits();
                let p = prepare(family_text.into(), &l).unwrap();
                let case = Case {
                    fixed: vec![None; n],
                    equations: vec![],
                };
                let s = case_substitution(&case, &p, &l).unwrap();
                let (raw, _, _, offsets) = sources(
                    &[seed.into()],
                    &vec![0; n],
                    &s,
                    &p,
                    &l,
                    &mut BTreeSet::new(),
                )
                .unwrap();
                let g = ParametricIbpGenerator::try_new(&p.family).unwrap();
                let requests: Vec<_> = (0..p.templates.len())
                    .map(|i| {
                        TranslatedSourceRequest::new(
                            i,
                            IntegralShift::try_new(offsets[0].iter().copied()).unwrap(),
                        )
                    })
                    .collect();
                let batch = g
                    .translate_selected_completed_source_rows(
                        &p.completed,
                        requests,
                        Default::default(),
                    )
                    .unwrap();
                let normalize = |row: &RawRow| {
                    let first = row.values().next().unwrap();
                    row.iter()
                        .map(|(k, v)| {
                            (
                                k.clone(),
                                p.context.div_with_limits(v, first, l.arithmetic()).unwrap(),
                            )
                        })
                        .collect::<RawRow>()
                };
                let expected = raw.iter().map(normalize).collect::<Vec<_>>();
                let actual = batch
                    .sources()
                    .iter()
                    .map(|source| {
                        let row = source
                            .terms()
                            .iter()
                            .map(|(k, v)| {
                                (
                                    k.values().to_vec(),
                                    p.parse(&text(v, &p.variables), &l).unwrap(),
                                )
                            })
                            .collect::<RawRow>();
                        normalize(&row)
                    })
                    .collect::<Vec<_>>();
                assert_eq!(expected.len(), actual.len());
                for a in &expected {
                    assert!(actual.iter().any(|b| {
                        a.len() == b.len()
                            && a.iter()
                                .all(|(k, v)| b.get(k).is_some_and(|w| v.raw() == w.raw()))
                    }));
                }
            }
        }

        #[test]
        fn certifies_two_distinct_same_case_written_rows_and_resolves_invalid_coefficient() {
            let l = limits();
            let p = prepare(TADPOLE.into(), &l).unwrap();
            let h = header(TADPOLE, "1");
            let first = rule(json!([["I(n0-1)", "-(d-2*n0+2)/(2*n0-2)"]]));
            let second = rule(json!([
                ["I(n0-1)", "-(d-2*n0+2)/(2*n0-2)-(2*n0-4)"],
                ["I(n0-2)", "-(d-2*n0+4)"]
            ]));
            assert_ne!(first["rhs"], second["rhs"]);
            for r in [&first, &second] {
                let proof = certify(&p, &h, r, &l, false).unwrap();
                assert_eq!(proof["status"], "S2_ONLY_EXACT_STORED_MEMBERSHIP");
                assert_eq!(proof["original_all_column_exact_product"], true);
                assert_eq!(proof["stored_native_rule"]["rhs"], r["rhs"]);
                assert_eq!(proof["zero_census_generated_or_used"], false);
                assert!(!proof["exhibited_weights"].as_array().unwrap().is_empty());
            }
            let invalid = rule(json!([["I(n0-1)", "-(d-2*n0+2)/(2*n0-2)+1"]]));
            // An independent exact determinant establishes that this particular
            // mutant is outside the two-row, three-column source span. The
            // subsequent scout still re-solves the mutant from scratch.
            let s = case_substitution(
                &Case {
                    fixed: vec![None],
                    equations: vec![],
                },
                &p,
                &l,
            )
            .unwrap();
            let (a, _, _, _) = sources(
                &["I(n0-1)".into(), "I(n0-2)".into()],
                &[0],
                &s,
                &p,
                &l,
                &mut BTreeSet::new(),
            )
            .unwrap();
            let rhs = p.parse(invalid["rhs"][0][1].as_str().unwrap(), &l).unwrap();
            let r = p.context.neg_with_limits(&rhs, l.arithmetic()).unwrap();
            let delta = p
                .context
                .sub_with_limits(
                    &p.context
                        .mul_with_limits(&a[0][&vec![0]], &r, l.arithmetic())
                        .unwrap(),
                    &a[0][&vec![-1]],
                    l.arithmetic(),
                )
                .unwrap();
            let determinant = p
                .context
                .mul_with_limits(&a[1][&vec![-2]], &delta, l.arithmetic())
                .unwrap();
            assert_equal(&determinant, &p.parse("-(2*n0-2)*(d-2*n0+4)", &l).unwrap());
            assert!(!determinant.is_zero());
            let error = certify(&p, &h, &invalid, &l, false).unwrap_err();
            assert!(error.contains("UNKNOWN_SCOUT_NO_TARGET"), "{error}");
            assert!(
                error.contains("native re-solved 6 transformed source rows"),
                "{error}"
            );
        }

        #[test]
        fn full_and_case_and_recenter_fail_closed() {
            let l = limits();
            let p = prepare(BUBBLE.into(), &l).unwrap();
            let case = Case {
                fixed: vec![None, None],
                equations: vec!["n0-n1-1".into()],
            };
            let s = case_substitution(&case, &p, &l).unwrap();
            assert!(check_recenter(&case, &[1, 1], &s, &p, &l).is_ok());
            assert!(check_recenter(&case, &[1, 0], &s, &p, &l).is_err());
            assert!(
                case_substitution(
                    &Case {
                        fixed: vec![Some(1), Some(1)],
                        equations: case.equations
                    },
                    &p,
                    &l
                )
                .is_err()
            );
            assert!(
                case_substitution(
                    &Case {
                        fixed: vec![None, None],
                        equations: vec!["n0*n1-1".into()]
                    },
                    &p,
                    &l
                )
                .is_err()
            );
            assert!(p.parse("n0+\u{03b1}", &l).is_err());
            assert!(
                certify(&p, &header(TADPOLE, "11"), &rule(json!([])), &l, false)
                    .unwrap_err()
                    .contains("family")
            );
        }

        #[test]
        fn exact_native_record_binding_and_archive_is_not_coefficient_authority() {
            let l = limits();
            let directory =
                std::env::temp_dir().join(format!("stored-rule-control-{}", std::process::id()));
            fs::create_dir_all(&directory).unwrap();
            let family = directory.join("family.sym");
            fs::write(&family, TADPOLE).unwrap();
            let mut h = serde_json::to_vec(&header(TADPOLE, "1")).unwrap();
            h.push(b'\n');
            let r = rule(json!([["I(n0-1)", "-(d-2*n0+2)/(2*n0-2)"]]));
            let mut body = serde_json::to_vec(&r).unwrap();
            body.push(b'\n');
            let table = directory.join("control-native.jsonl");
            let mut file = h.clone();
            file.extend(&body);
            fs::write(&table, file).unwrap();
            let request = Request {
                schema: "rustred.stored-rule-certificate-request.v1".into(),
                family_file: family,
                origin: Origin {
                    table,
                    index: 0,
                    byte_offset: h.len() as u64,
                    record_bytes: body.len(),
                },
                archive_frame: Some(directory.join("intentionally-absent-poison-matrix")),
                limits: l,
                source_support: None,
            };
            let proof = execute(&request, &mut BTreeMap::new(), false).unwrap();
            assert_eq!(
                proof["archive_frame_read_for_mathematical_authority"],
                false
            );
            assert_eq!(
                proof["input_provenance"]["native_written_record_including_LF"],
                blake3::hash(&body).to_hex().to_string()
            );
            let mut bad = request.clone();
            bad.origin.byte_offset += 1;
            assert!(origin(&bad).unwrap_err().contains("record boundary"));
            bad = request.clone();
            bad.origin.index = 1;
            assert!(origin(&bad).unwrap_err().contains("mismatch"));
            fs::remove_dir_all(directory).unwrap();
        }
    }
}

#[cfg(feature = "reconstruction")]
fn main() {
    if let Err(error) = app::run() {
        eprintln!("{error}");
        std::process::exit(2);
    }
}
