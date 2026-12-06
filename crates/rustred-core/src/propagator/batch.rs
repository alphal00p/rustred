//! pbatch1 B2: the files of route (B), the pooled stage d (WS/notes/pbatch1/FORMAT.md): a bucket's contribution
//! (`contribution.rpb`), the runner's result (`result.rpb`) or refusal (`error.json`) per outcome directory, its
//! statistics (`stats.json`) and the pool (`pool.json`), with their digests. Every file is written once (`.tmp`,
//! then a rename that never replaces an existing file); a framed file (`.rpb`) is a text header, a zlib body and a
//! closing blake3 over the header and the INFLATED body, so the digest does not depend on the compressor.
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use symbolica::domains::integer::Integer;
use symbolica::prelude::AtomCore;

use crate::algebra::{Coefficient, CoefficientPolynomial, ExactAlgebraLimits};
use crate::family::IntegralKey;

use super::error::PError;
use super::library::{PBasis, PLibrary, POutsideKey, PTerm, p_inputs_stream};
use super::tag::GammaTag;
use super::{PTerminalId, PresentationId};

pub const P_BATCH_CONTRIBUTION_SCHEMA: &str = "rustred.p-batch-contribution.v1";
pub const P_BATCH_RESULT_SCHEMA: &str = "rustred.p-batch-result.v1";
pub const P_BATCH_RHS_SCHEMA: &str = "rustred.p-batch-rhs.v1";
pub const P_BATCH_ERROR_SCHEMA: &str = "rustred.p-batch-error.v1";
pub const P_BATCH_STATS_SCHEMA: &str = "rustred.p-batch-stats.v1";
pub const P_BATCH_POOL_SCHEMA: &str = "rustred.p-batch-pool.v1";
pub const P_BATCH_SPOOL_SCHEMA: &str = "rustred.p-batch-spool.v1";

pub const CONTRIBUTION_FILE: &str = "contribution.rpb";
pub const RESULT_FILE: &str = "result.rpb";
pub const ERROR_FILE: &str = "error.json";
pub const STATS_FILE: &str = "stats.json";

/// The modular arithmetic a contribution asks for (exact has no joint route).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PBatchArithmetic {
    Sampled,
    Polynomial,
}

/// What decides a result, and so enters every digest: the loop count, the arithmetic, the mapping onto the
/// masters. v1 fixes `uncovered=reject` and the default reduction limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PBatchOptions {
    pub loops: u8,
    pub arithmetic: PBatchArithmetic,
    pub onto_masters: bool,
}

impl PBatchOptions {
    /// `loops=<L> arithmetic=<sampled|polynomial> uncovered=reject onto_masters=<b> limits=default`.
    pub fn line(&self) -> String {
        let arithmetic = match self.arithmetic {
            PBatchArithmetic::Sampled => "sampled",
            PBatchArithmetic::Polynomial => "polynomial",
        };
        format!(
            "loops={} arithmetic={arithmetic} uncovered=reject onto_masters={} limits=default",
            self.loops, self.onto_masters
        )
    }

    fn parse(line: &str) -> Result<Self, PError> {
        let mut fields = std::collections::BTreeMap::new();
        for field in line.split(' ') {
            let (key, value) = field
                .split_once('=')
                .ok_or_else(|| refused(format!("options field '{field}'")))?;
            fields.insert(key, value);
        }
        let get = |key: &str| {
            fields
                .get(key)
                .copied()
                .ok_or_else(|| refused(format!("options without {key}")))
        };
        let options = Self {
            loops: get("loops")?
                .parse()
                .map_err(|_| refused("options: loops"))?,
            arithmetic: match get("arithmetic")? {
                "sampled" => PBatchArithmetic::Sampled,
                "polynomial" => PBatchArithmetic::Polynomial,
                other => return Err(refused(format!("options: arithmetic {other}"))),
            },
            onto_masters: match get("onto_masters")? {
                "true" => true,
                "false" => false,
                other => return Err(refused(format!("options: onto_masters {other}"))),
            },
        };
        if options.line() != line {
            return Err(refused(format!("options line not canonical: '{line}'")));
        }
        Ok(options)
    }
}

/// One right-hand side: exactly the inputs of today's stand-alone request, in its order, with multiplicities.
#[derive(Clone, Debug, PartialEq)]
pub struct PBatchRhs {
    /// The caller's, opaque, unique in its contribution.
    pub tag: String,
    pub inputs: Vec<(PresentationId, IntegralKey, Coefficient)>,
}

/// One bucket's right-hand sides.
#[derive(Clone, Debug, PartialEq)]
pub struct PBatchContribution {
    /// The caller's label: recorded, NOT digested.
    pub name: String,
    pub options: PBatchOptions,
    pub rhs: Vec<PBatchRhs>,
}

/// One right-hand side's result in `result.rpb`.
#[derive(Clone, Debug, PartialEq)]
pub struct PBatchRhsResult {
    /// Echo of the contribution's tag and of its `rhs_digest`.
    pub tag: String,
    pub rhs_digest: String,
    /// In RustRed's order.
    pub terms: Vec<PTerm>,
    /// Its own guards in single-run order; with `split`, the united set in `Sorted` order.
    pub guards: Vec<Coefficient>,
    pub outside: Vec<POutsideKey>,
    pub split: bool,
}

/// `result.rpb`: every right-hand side of one contribution, in its order, bound to the runner.
#[derive(Clone, Debug, PartialEq)]
pub struct PBatchResult {
    pub contribution: String,
    pub runner: String,
    pub runner_sha256: String,
    pub rhs: Vec<PBatchRhsResult>,
}

/// `error.json`'s reason: their driver retries `resource` refusals only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PBatchErrorReason {
    Resource,
    Deterministic,
}

/// The RHS a refusal names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PBatchErrorRhs {
    pub tag: String,
    pub rhs_digest: String,
}

/// `error.json`: a contribution whose own right-hand side fails alone.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PBatchError {
    pub schema: String,
    pub contribution: String,
    pub reason: PBatchErrorReason,
    pub rhs: PBatchErrorRhs,
    pub kind: String,
    pub text: String,
    pub reproduce: String,
    pub bound_gib: Option<f64>,
    /// Batch 5 (fit-first): `run --chunk-keys N`, echoed beside the bound. Without the flag the field is NOT WRITTEN (an
    /// error.json / spool `.e` then has the bytes an older runner writes, and an older reader still reads it); a file
    /// without the field reads as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_keys: Option<usize>,
    pub node_class: Option<String>,
    pub runner: String,
    pub runner_sha256: String,
}

/// How a right-hand side was reduced (its ORIGINAL route, also on a spool hit).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PBatchRoute {
    /// In a joint runner call (census `route:vakint_p_batch`).
    Joint,
    /// Planned alone (`route:vakint_p_batch_single`).
    Alone,
    /// Alone after a decline or a failed joint call (`route:vakint_p_batch_one_by_one`).
    OneByOne,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PBatchStatsRhs {
    /// The contribution's own tag, unescaped (one entry per RHS, in contribution order).
    pub tag: String,
    pub rhs_digest: String,
    /// The RHS's input pairs (F11: their sink check reads them here).
    pub input_pairs: u64,
    pub route: PBatchRoute,
    /// A decline code or an error kind, `one_by_one` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub call: u64,
    pub members: u64,
    pub union_keys: u64,
    pub share: f64,
    /// Gate 2: the cut of a split result (its call's `cuts` entry); absent for split=0. Two split results of one RHS
    /// with the same cut are byte-identical; with different cuts only their terms are (the split=1 rule).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PBatchStatsCall {
    pub id: u64,
    pub loops: u8,
    pub rhs: u64,
    pub union_keys: u64,
    pub input_pairs: u64,
    pub outcome: String,
    pub seconds: f64,
    pub cpu_seconds: f64,
    pub anon_peak_bytes: u64,
    pub walk_seconds: f64,
    pub guard_seconds: f64,
    pub outside: Vec<String>,
    pub split: bool,
    /// Gate 2: the cut (chunk1's `rustred.p-chunk-cut.v1` digest, `PChunkReport::cut`) of each right-hand side of the
    /// call whose result is a sum of several chunks (split=1), by rhs_digest; absent when nothing was split.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub cuts: std::collections::BTreeMap<String, String>,
    /// Review N14: the `RUSTRED_*` environment variables of the process that ran the call (name -> value), recorded so a
    /// result can be tied to the switches it ran under; absent when there were none.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub environment: std::collections::BTreeMap<String, String>,
}

/// `stats.json`: never digested.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PBatchStats {
    pub schema: String,
    pub pool: String,
    pub runner: String,
    pub runner_sha256: String,
    pub rhs: Vec<PBatchStatsRhs>,
    pub calls: Vec<PBatchStatsCall>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PBatchPoolLibrary {
    pub identity: String,
    pub content_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PBatchPoolMember {
    pub directory: String,
    pub digest: String,
}

/// `pool.json`: written by their driver; one campaign (level).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PBatchPool {
    pub schema: String,
    pub level: u8,
    pub library: PBatchPoolLibrary,
    /// Sorted by digest.
    pub contributions: Vec<PBatchPoolMember>,
    /// The spool root (not digested).
    pub work: String,
}

impl PBatchPool {
    /// blake3 over the sorted contribution digests, each as hex + `\n`. Names a run only.
    pub fn digest(&self) -> String {
        let mut digests: Vec<&str> = self
            .contributions
            .iter()
            .map(|m| m.digest.as_str())
            .collect();
        digests.sort_unstable();
        let mut hasher = blake3::Hasher::new();
        for digest in digests {
            hasher.update(digest.as_bytes());
            hasher.update(b"\n");
        }
        hasher.finalize().to_hex().to_string()
    }
}

fn refused(detail: impl Into<String>) -> PError {
    PError::Unsupported(format!("p-batch: {}", detail.into()))
}

fn io(path: &Path, error: std::io::Error) -> PError {
    refused(format!("{}: {error}", path.display()))
}

// ------------------------------------------------------------------ text pieces

/// Percent-escapes `%`, space, DEL and every character below 0x20 (tab, LF, CR, `\x1f`, ...) as `%XX`; other
/// characters stay as they are (UTF-8).
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        if (character as u32) < 0x20 || matches!(character, '%' | ' ' | '\x7f') {
            out.push_str(&format!("%{:02X}", character as u32));
        } else {
            out.push(character);
        }
    }
    out
}

fn unescape(text: &str) -> Result<String, PError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = text
                .get(at + 1..at + 3)
                .ok_or_else(|| refused(format!("escape in '{text}'")))?;
            out.push(
                u8::from_str_radix(hex, 16).map_err(|_| refused(format!("escape in '{text}'")))?,
            );
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).map_err(|_| refused(format!("tag not UTF-8: '{text}'")))
}

fn powers_text(powers: &[i64]) -> String {
    powers
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_powers(text: &str) -> Result<Vec<i64>, PError> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    text.split(',')
        .map(|p| p.parse().map_err(|_| refused(format!("powers '{text}'"))))
        .collect()
}

/// `0`, or the terms in the polynomial's (ascending) order as `<c>@<e>` joined by `,`.
fn polynomial_text(polynomial: &CoefficientPolynomial) -> Result<String, PError> {
    if polynomial.coefficients.is_empty() {
        return Ok("0".to_owned());
    }
    let variables = polynomial.nvars();
    if variables > 1 {
        return Err(refused("a coefficient in more than one variable"));
    }
    let mut out = String::new();
    for (index, coefficient) in polynomial.coefficients.iter().enumerate() {
        let exponent = if variables == 1 {
            polynomial.exponents[index]
        } else {
            0
        };
        if index > 0 {
            out.push(',');
        }
        out.push_str(&format!("{coefficient}@{exponent}"));
    }
    Ok(out)
}

fn coefficient_text(coefficient: &Coefficient) -> Result<String, PError> {
    Ok(format!(
        "{}\t{}",
        polynomial_text(&coefficient.numerator)?,
        polynomial_text(&coefficient.denominator)?
    ))
}

fn parse_polynomial(
    template: &CoefficientPolynomial,
    text: &str,
) -> Result<CoefficientPolynomial, PError> {
    let mut polynomial = template.zero();
    if text == "0" {
        return Ok(polynomial);
    }
    let variables = template.nvars();
    for term in text.split(',') {
        let (coefficient, exponent) = term
            .split_once('@')
            .ok_or_else(|| refused(format!("polynomial term '{term}'")))?;
        let coefficient: Integer = coefficient
            .parse()
            .map_err(|_| refused(format!("integer '{coefficient}'")))?;
        let exponent: u16 = exponent
            .parse()
            .map_err(|_| refused(format!("exponent '{exponent}'")))?;
        match variables {
            1 => polynomial.append_monomial(coefficient, &[exponent]),
            0 if exponent == 0 => polynomial.append_monomial(coefficient, &[]),
            _ => return Err(refused("a polynomial outside the library's context")),
        }
    }
    Ok(polynomial)
}

impl PLibrary {
    /// The coefficient `<numerator>\t<denominator>` (polynomial texts) in this library's context, normalised.
    fn batch_coefficient(&self, numerator: &str, denominator: &str) -> Result<Coefficient, PError> {
        let context = self.coefficient_context();
        let template = context.thread_template();
        let numerator: Coefficient = parse_polynomial(&template, numerator)?.into();
        // Gate 2 part 2 (result reading cost): a polynomial (denominator 1, as every guard) is normal already; no exact
        // division. The readers re-encode what they parse and compare bytes, so a wrong shortcut is refused, not kept.
        if denominator == "1@0" {
            return Ok(numerator);
        }
        let denominator: Coefficient = parse_polynomial(&template, denominator)?.into();
        context
            .try_div(&numerator, &denominator, ExactAlgebraLimits::default())
            .map_err(|error| refused(format!("coefficient: {error}")))
    }

    /// Route (B)'s content digest of the library (`blake3:<hex>`): the one its package's `p-content.json` records
    /// ([`PLibrary::content_digest`]); for a package without that file (batch 5, Tier A), the digest of the same
    /// definition computed from the package's files once per process at the first call
    /// ([`PLibrary::computed_content_digest`], set up by the package loader for a package without one: a directory or
    /// in-memory files). Refused when the
    /// library has neither (not loaded from a package directory) or the computation fails.
    pub fn batch_content(&self) -> Result<String, PError> {
        if let Some(content) = self.content_digest() {
            return Ok(content.digest.clone());
        }
        match self.computed_content_digest() {
            Some(Ok(digest)) => Ok(digest.to_owned()),
            Some(Err(error)) => Err(refused(format!(
                "the library's content digest (no p-content.json; computed from the package's files): {error}"
            ))),
            None => Err(refused(
                "the library has no content digest (no p-content.json and not loaded from a package directory)",
            )),
        }
    }

    /// `rhs_digest`: blake3 over `rustred.p-batch-rhs.v1\n`, `content <hex>\n`, `options <line>\n`, then R1's input
    /// stream (the bytes of [`super::library::p_inputs_digest`]). Hex.
    pub fn batch_rhs_digest(
        &self,
        options: &PBatchOptions,
        inputs: &[(PresentationId, IntegralKey, Coefficient)],
    ) -> Result<String, PError> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(P_BATCH_RHS_SCHEMA.as_bytes());
        hasher.update(b"\n");
        hasher.update(format!("content {}\n", self.batch_content()?).as_bytes());
        hasher.update(format!("options {}\n", options.line()).as_bytes());
        p_inputs_stream(&mut hasher, inputs);
        Ok(hasher.finalize().to_hex().to_string())
    }

    fn contribution_header(
        &self,
        contribution: &PBatchContribution,
    ) -> Result<Vec<String>, PError> {
        let inputs: usize = contribution.rhs.iter().map(|rhs| rhs.inputs.len()).sum();
        let keys = contribution_keys(contribution).len();
        if contribution.name.contains('\n') {
            return Err(refused("a contribution name with a line break"));
        }
        Ok(vec![
            P_BATCH_CONTRIBUTION_SCHEMA.to_owned(),
            format!("library {}", self.identity()),
            format!("content {}", self.batch_content()?),
            format!("options {}", contribution.options.line()),
            format!("name {}", contribution.name),
            format!(
                "counts rhs={} keys={keys} inputs={inputs}",
                contribution.rhs.len()
            ),
        ])
    }

    fn contribution_body(&self, contribution: &PBatchContribution) -> Result<String, PError> {
        let keys = contribution_keys(contribution);
        let index: std::collections::BTreeMap<(u32, &[i64]), usize> = keys
            .iter()
            .enumerate()
            .map(|(at, (presentation, powers))| ((*presentation, *powers), at))
            .collect();
        let mut body = String::new();
        for (presentation, powers) in &keys {
            body.push_str(&format!("k p{presentation}:{}\n", powers_text(powers)));
        }
        let mut tags = std::collections::BTreeSet::new();
        for rhs in &contribution.rhs {
            if !tags.insert(rhs.tag.as_str()) {
                return Err(refused(format!(
                    "tag '{}' twice in a contribution",
                    rhs.tag
                )));
            }
            body.push_str(&format!("r {} {}\n", escape(&rhs.tag), rhs.inputs.len()));
            for (presentation, key, coefficient) in &rhs.inputs {
                let at = index[&(presentation.0, key.powers())];
                body.push_str(&format!("{at}\t{}\n", coefficient_text(coefficient)?));
            }
        }
        Ok(body)
    }

    /// The contribution digest (the closing blake3 of its `contribution.rpb`), without writing it: round 2
    /// recomputes it from the bucket's own capture.
    pub fn batch_contribution_digest(
        &self,
        contribution: &PBatchContribution,
    ) -> Result<String, PError> {
        let header = self.contribution_header(contribution)?;
        let body = self.contribution_body(contribution)?;
        Ok(frame_digest(&header, &body, Some("name ")))
    }

    /// Writes `<directory>/contribution.rpb` once and returns its digest; the same contribution already there is
    /// accepted (nothing written), another one is refused.
    pub fn batch_write_contribution(
        &self,
        contribution: &PBatchContribution,
        directory: &Path,
    ) -> Result<String, PError> {
        let header = self.contribution_header(contribution)?;
        let body = self.contribution_body(contribution)?;
        let digest = frame_digest(&header, &body, Some("name "));
        let path = directory.join(CONTRIBUTION_FILE);
        if path.exists() {
            let (_, existing) = self.batch_read_contribution(&path)?;
            return if existing == digest {
                Ok(digest)
            } else {
                Err(refused(format!(
                    "{} holds contribution {existing}, not {digest}",
                    path.display()
                )))
            };
        }
        if let Err(error) = write_once(&path, &encode_frame(&header, &body, &digest)?) {
            // F9: a simultaneous writer of the same package won the race: its file stands; an equal digest is
            // this writer's success, another digest a refusal.
            if !path.exists() {
                return Err(error);
            }
            let (_, existing) = self.batch_read_contribution(&path)?;
            if existing != digest {
                return Err(refused(format!(
                    "{} holds contribution {existing}, not {digest}",
                    path.display()
                )));
            }
        }
        Ok(digest)
    }

    /// Reads a `contribution.rpb` of THIS library (identity and content digest checked) and returns it with its
    /// digest (verified).
    pub fn batch_read_contribution(
        &self,
        path: &Path,
    ) -> Result<(PBatchContribution, String), PError> {
        let bytes = std::fs::read(path).map_err(|error| io(path, error))?;
        let frame = decode_frame(&bytes, Some("name "))?;
        let field = |at: usize, key: &str| -> Result<&str, PError> {
            frame
                .header
                .get(at)
                .and_then(|line| line.strip_prefix(key))
                .ok_or_else(|| {
                    refused(format!(
                        "{}: header line {at} is not '{key}'",
                        path.display()
                    ))
                })
        };
        if frame.header.first().map(String::as_str) != Some(P_BATCH_CONTRIBUTION_SCHEMA)
            || frame.header.len() != 6
        {
            return Err(refused(format!(
                "{}: not a {P_BATCH_CONTRIBUTION_SCHEMA}",
                path.display()
            )));
        }
        if field(1, "library ")? != self.identity() {
            return Err(refused(format!("{}: another library", path.display())));
        }
        if field(2, "content ")? != self.batch_content()? {
            return Err(refused(format!(
                "{}: another library content",
                path.display()
            )));
        }
        let options = PBatchOptions::parse(field(3, "options ")?)?;
        let name = field(4, "name ")?.to_owned();
        let mut keys: Vec<(PresentationId, IntegralKey)> = Vec::new();
        let mut rhs: Vec<PBatchRhs> = Vec::new();
        let mut lines = frame.body.lines();
        while let Some(line) = lines.next() {
            if let Some(key) = line.strip_prefix("k p") {
                let (presentation, powers) = key
                    .split_once(':')
                    .ok_or_else(|| refused(format!("key line '{line}'")))?;
                let presentation = PresentationId(
                    presentation
                        .parse()
                        .map_err(|_| refused(format!("key line '{line}'")))?,
                );
                let key = IntegralKey::try_new(parse_powers(powers)?)
                    .map_err(|error| refused(format!("key line '{line}': {error:?}")))?;
                keys.push((presentation, key));
            } else if let Some(head) = line.strip_prefix("r ") {
                let (tag, count) = head
                    .rsplit_once(' ')
                    .ok_or_else(|| refused(format!("rhs line '{line}'")))?;
                let count: usize = count
                    .parse()
                    .map_err(|_| refused(format!("rhs line '{line}'")))?;
                let mut inputs = Vec::with_capacity(count);
                for _ in 0..count {
                    let input = lines
                        .next()
                        .ok_or_else(|| refused("a right-hand side cut short"))?;
                    let mut parts = input.split('\t');
                    let (Some(at), Some(numerator), Some(denominator), None) =
                        (parts.next(), parts.next(), parts.next(), parts.next())
                    else {
                        return Err(refused(format!("input line '{input}'")));
                    };
                    let at: usize = at
                        .parse()
                        .map_err(|_| refused(format!("input line '{input}'")))?;
                    let (presentation, key) = keys
                        .get(at)
                        .ok_or_else(|| refused(format!("input line '{input}': no key {at}")))?;
                    inputs.push((
                        *presentation,
                        key.clone(),
                        self.batch_coefficient(numerator, denominator)?,
                    ));
                }
                rhs.push(PBatchRhs {
                    tag: unescape(tag)?,
                    inputs,
                });
            } else {
                return Err(refused(format!("body line '{line}'")));
            }
        }
        let contribution = PBatchContribution { name, options, rhs };
        // The header's counts and the canonical re-encoding must agree with what was read.
        if self.contribution_header(&contribution)? != frame.header
            || self.contribution_body(&contribution)? != frame.body
        {
            return Err(refused(format!("{}: not canonical", path.display())));
        }
        Ok((contribution, frame.digest))
    }

    /// The `terms_blake3` of vakint's `native_terms_digest`: per term the basis (`1`, `PMaster(name)`,
    /// `PResidual(node,[k..])`), `\n`, the tag (`m^e,..`), `\n`, the coefficient's canonical string, `\n`.
    pub fn batch_terms_digest(&self, terms: &[PTerm]) -> Result<String, PError> {
        let mut hasher = blake3::Hasher::new();
        for term in terms {
            let basis = match &term.basis {
                PBasis::Unit => "1".to_owned(),
                PBasis::Master(name) => format!("PMaster({name})"),
                PBasis::Residual(id) => {
                    let residual = self
                        .residual_terminal(*id)?
                        .ok_or_else(|| refused(format!("terminal {} is no residual", id.0)))?;
                    format!(
                        "PResidual({},{:?})",
                        residual.node,
                        residual.key.powers().to_vec()
                    )
                }
            };
            hasher.update(basis.as_bytes());
            hasher.update(b"\n");
            hasher.update(tag_text(&term.tag).as_bytes());
            hasher.update(b"\n");
            hasher.update(
                term.coefficient
                    .to_expression()
                    .to_canonical_string()
                    .as_bytes(),
            );
            hasher.update(b"\n");
        }
        Ok(hasher.finalize().to_hex().to_string())
    }

    fn result_header(&self, result: &PBatchResult) -> Result<Vec<String>, PError> {
        for (key, value) in [
            ("runner", &result.runner),
            ("runner_sha256", &result.runner_sha256),
        ] {
            if value.is_empty() || value.contains(char::is_whitespace) {
                return Err(refused(format!("{key} '{value}'")));
            }
        }
        Ok(vec![
            P_BATCH_RESULT_SCHEMA.to_owned(),
            format!("contribution {}", result.contribution),
            format!("content {}", self.batch_content()?),
            format!("runner {}", result.runner),
            format!("runner_sha256 {}", result.runner_sha256),
            format!("counts rhs={}", result.rhs.len()),
        ])
    }

    fn result_body(&self, result: &PBatchResult) -> Result<String, PError> {
        let mut body = String::new();
        for rhs in &result.rhs {
            body.push_str(&format!(
                "r {} {} terms={} guards={} outside={} split={}\n",
                escape(&rhs.tag),
                rhs.rhs_digest,
                rhs.terms.len(),
                rhs.guards.len(),
                rhs.outside.len(),
                u8::from(rhs.split)
            ));
            for term in &rhs.terms {
                let basis = match &term.basis {
                    PBasis::Unit => "1".to_owned(),
                    PBasis::Master(name) => {
                        if name.contains(char::is_whitespace) {
                            return Err(refused(format!("master name '{name}'")));
                        }
                        format!("M {name}")
                    }
                    PBasis::Residual(id) => {
                        let residual = self
                            .residual_terminal(*id)?
                            .ok_or_else(|| refused(format!("terminal {} is no residual", id.0)))?;
                        if residual.retained.is_some() {
                            return Err(refused(
                                "a retained terminal (route (B) runs uncovered=reject)",
                            ));
                        }
                        format!(
                            "R {}\t{}\t{}\t{}",
                            escape(&residual.node),
                            powers_text(residual.key.powers()),
                            u8::from(residual.boxed),
                            id.0
                        )
                    }
                };
                body.push_str(&format!(
                    "{basis}\t{}\t{}\n",
                    tag_text(&term.tag),
                    coefficient_text(&term.coefficient)?
                ));
            }
            let mut guard_texts = Vec::with_capacity(rhs.guards.len());
            for guard in &rhs.guards {
                body.push_str(&format!("{}\n", coefficient_text(guard)?));
                guard_texts.push(guard.to_expression().to_canonical_string());
            }
            for key in &rhs.outside {
                body.push_str(&format!(
                    "{}\tp{}:{}\n",
                    escape(&key.node),
                    key.presentation.0,
                    powers_text(&key.powers)
                ));
            }
            let ordered = {
                let mut hasher = blake3::Hasher::new();
                for text in &guard_texts {
                    hasher.update(text.as_bytes());
                    hasher.update(b"\n");
                }
                hasher.finalize().to_hex().to_string()
            };
            guard_texts.sort();
            guard_texts.dedup();
            let set = {
                let mut hasher = blake3::Hasher::new();
                for text in &guard_texts {
                    hasher.update(text.as_bytes());
                    hasher.update(b"\n");
                }
                hasher.finalize().to_hex().to_string()
            };
            body.push_str(&format!(
                "d terms_blake3={} guards_blake3={ordered} guards_set_blake3={set}\n",
                self.batch_terms_digest(&rhs.terms)?
            ));
        }
        Ok(body)
    }

    /// The result digest (the closing blake3 of its `result.rpb`), without writing it.
    pub fn batch_result_digest(&self, result: &PBatchResult) -> Result<String, PError> {
        Ok(frame_digest(
            &self.result_header(result)?,
            &self.result_body(result)?,
            None,
        ))
    }

    /// Writes `<outcome directory>/result.rpb` once; refused when the directory already holds `result.rpb` or
    /// `error.json` (exactly one of them per outcome directory). Returns the result digest.
    pub fn batch_write_result(
        &self,
        result: &PBatchResult,
        outcome: &Path,
    ) -> Result<String, PError> {
        refuse_taken_outcome(outcome)?;
        let header = self.result_header(result)?;
        let body = self.result_body(result)?;
        let digest = frame_digest(&header, &body, None);
        write_once(
            &outcome.join(RESULT_FILE),
            &encode_frame(&header, &body, &digest)?,
        )?;
        Ok(digest)
    }

    /// Reads a `result.rpb` of THIS library (content digest checked; every residual's name checked against its
    /// package id; every `d` line recomputed) and returns it with its digest (verified).
    pub fn batch_read_result(&self, path: &Path) -> Result<(PBatchResult, String), PError> {
        let bytes = std::fs::read(path).map_err(|error| io(path, error))?;
        let frame = decode_frame(&bytes, None)?;
        let field = |at: usize, key: &str| -> Result<&str, PError> {
            frame
                .header
                .get(at)
                .and_then(|line| line.strip_prefix(key))
                .ok_or_else(|| {
                    refused(format!(
                        "{}: header line {at} is not '{key}'",
                        path.display()
                    ))
                })
        };
        if frame.header.first().map(String::as_str) != Some(P_BATCH_RESULT_SCHEMA)
            || frame.header.len() != 6
        {
            return Err(refused(format!(
                "{}: not a {P_BATCH_RESULT_SCHEMA}",
                path.display()
            )));
        }
        if field(2, "content ")? != self.batch_content()? {
            return Err(refused(format!(
                "{}: another library content",
                path.display()
            )));
        }
        let mut result = PBatchResult {
            contribution: field(1, "contribution ")?.to_owned(),
            runner: field(3, "runner ")?.to_owned(),
            runner_sha256: field(4, "runner_sha256 ")?.to_owned(),
            rhs: Vec::new(),
        };
        result.rhs = self.parse_result_body(&frame.body)?;
        // Counts, residual names, the `d` digests and the canonical form are checked by re-encoding.
        if self.result_header(&result)? != frame.header || self.result_body(&result)? != frame.body
        {
            return Err(refused(format!(
                "{}: a digest line or the encoding does not match",
                path.display()
            )));
        }
        Ok((result, frame.digest))
    }

    /// The right-hand sides of a result body (`r` line, terms, guards, outside keys, `d` line), not yet checked
    /// against their re-encoding.
    fn parse_result_body(&self, body: &str) -> Result<Vec<PBatchRhsResult>, PError> {
        let mut out = Vec::new();
        let mut lines = body.lines();
        let mut next = |what: &str| {
            lines
                .next()
                .ok_or_else(|| refused(format!("result cut short at {what}")))
        };
        while let Ok(line) = next("r") {
            let fields: Vec<&str> = line
                .strip_prefix("r ")
                .ok_or_else(|| refused(format!("result line '{line}'")))?
                .split(' ')
                .collect();
            let &[tag, rhs_digest, terms, guards, outside, split] = fields.as_slice() else {
                return Err(refused(format!("result line '{line}'")));
            };
            let count = |text: &str, key: &str| -> Result<usize, PError> {
                text.strip_prefix(key)
                    .and_then(|n| n.parse().ok())
                    .ok_or_else(|| refused(format!("result line '{line}'")))
            };
            let (terms, guards, outside) = (
                count(terms, "terms=")?,
                count(guards, "guards=")?,
                count(outside, "outside=")?,
            );
            let split = match split {
                "split=0" => false,
                "split=1" => true,
                _ => return Err(refused(format!("result line '{line}'"))),
            };
            let mut rhs = PBatchRhsResult {
                tag: unescape(tag)?,
                rhs_digest: rhs_digest.to_owned(),
                terms: Vec::with_capacity(terms),
                guards: Vec::with_capacity(guards),
                outside: Vec::with_capacity(outside),
                split,
            };
            for _ in 0..terms {
                let term = next("a term")?;
                rhs.terms.push(self.parse_term(term)?);
            }
            for _ in 0..guards {
                let guard = next("a guard")?;
                let (numerator, denominator) = guard
                    .split_once('\t')
                    .ok_or_else(|| refused(format!("guard line '{guard}'")))?;
                rhs.guards
                    .push(self.batch_coefficient(numerator, denominator)?);
            }
            for _ in 0..outside {
                let key = next("an outside key")?;
                let (node, key_text) = key
                    .split_once("\tp")
                    .ok_or_else(|| refused(format!("outside line '{key}'")))?;
                let (presentation, powers) = key_text
                    .split_once(':')
                    .ok_or_else(|| refused(format!("outside line '{key}'")))?;
                rhs.outside.push(POutsideKey {
                    node: unescape(node)?,
                    presentation: PresentationId(
                        presentation
                            .parse()
                            .map_err(|_| refused(format!("outside line '{key}'")))?,
                    ),
                    powers: parse_powers(powers)?,
                });
            }
            next("the d line")?;
            out.push(rhs);
        }
        Ok(out)
    }

    /// pbatch1 B4: writes one right-hand side's spool entry `<directory>/<rhs_digest>.r` (FORMAT.md §8): its result
    /// (as in result.rpb, without a tag: an entry serves every contribution that holds the RHS), its ORIGINAL route
    /// and call, bound to the content digest and the runner binary. An entry already there is kept (another job wrote
    /// the same RHS). Returns whether THIS process linked the entry (review R4-N3: only that process writes its `.s`).
    #[doc(hidden)]
    pub fn batch_write_spool(
        &self,
        directory: &Path,
        result: &PBatchRhsResult,
        route: PBatchRoute,
        reason: Option<&str>,
        call: u64,
        options: &super::batch_run::PBatchRunOptions,
    ) -> Result<bool, PError> {
        let path = directory.join(format!("{}.r", result.rhs_digest));
        if path.exists() {
            return Ok(false);
        }
        let (header, body) =
            self.spool_parts(result, route, reason, call, &options.runner_sha256)?;
        let digest = frame_digest(&header, &body, None);
        match write_once(&path, &encode_frame(&header, &body, &digest)?) {
            Ok(()) => Ok(true),
            Err(_) if path.exists() => Ok(false),
            Err(other) => Err(other),
        }
    }

    fn spool_parts(
        &self,
        result: &PBatchRhsResult,
        route: PBatchRoute,
        reason: Option<&str>,
        call: u64,
        runner_sha256: &str,
    ) -> Result<(Vec<String>, String), PError> {
        let route = match (route, reason) {
            (PBatchRoute::Joint, _) => "joint".to_owned(),
            (PBatchRoute::Alone, _) => "alone".to_owned(),
            (PBatchRoute::OneByOne, None) => "one_by_one".to_owned(),
            (PBatchRoute::OneByOne, Some(reason)) => format!("one_by_one {}", escape(reason)),
        };
        let header = vec![
            P_BATCH_SPOOL_SCHEMA.to_owned(),
            format!("rhs {}", result.rhs_digest),
            format!("content {}", self.batch_content()?),
            format!("runner_sha256 {runner_sha256}"),
            format!("route {route}"),
            format!("call {call}"),
        ];
        let untagged = PBatchRhsResult {
            tag: String::new(),
            ..result.clone()
        };
        let body = self.result_body(&PBatchResult {
            contribution: String::new(),
            runner: String::new(),
            runner_sha256: String::new(),
            rhs: vec![untagged],
        })?;
        Ok((header, body))
    }

    /// pbatch1 B4: reads `<directory>/<rhs_digest>.r` when it exists: `None` without an entry; refused when the entry
    /// is not of this content digest and runner binary, or does not re-encode byte for byte.
    #[allow(clippy::type_complexity)]
    pub(crate) fn batch_read_spool(
        &self,
        directory: &Path,
        rhs_digest: &str,
        options: &super::batch_run::PBatchRunOptions,
    ) -> Result<Option<(PBatchRhsResult, PBatchRoute, Option<String>, u64)>, PError> {
        let path = directory.join(format!("{rhs_digest}.r"));
        if !path.exists() {
            return Ok(None);
        }
        let bytes = std::fs::read(&path).map_err(|error| io(&path, error))?;
        let frame = decode_frame(&bytes, None)?;
        let field = |at: usize, key: &str| -> Result<&str, PError> {
            frame
                .header
                .get(at)
                .and_then(|line| line.strip_prefix(key))
                .ok_or_else(|| {
                    refused(format!(
                        "{}: header line {at} is not '{key}'",
                        path.display()
                    ))
                })
        };
        if frame.header.first().map(String::as_str) != Some(P_BATCH_SPOOL_SCHEMA)
            || frame.header.len() != 6
        {
            return Err(refused(format!(
                "{}: not a {P_BATCH_SPOOL_SCHEMA}",
                path.display()
            )));
        }
        if field(1, "rhs ")? != rhs_digest || field(2, "content ")? != self.batch_content()? {
            return Err(refused(format!(
                "{}: another right-hand side or library content",
                path.display()
            )));
        }
        if field(3, "runner_sha256 ")? != options.runner_sha256 {
            return Err(refused(format!(
                "{}: written by another runner binary",
                path.display()
            )));
        }
        let (route, reason) = match field(4, "route ")?.split_once(' ') {
            None => (field(4, "route ")?, None),
            Some((route, reason)) => (route, Some(unescape(reason)?)),
        };
        let route = match route {
            "joint" => PBatchRoute::Joint,
            "alone" => PBatchRoute::Alone,
            "one_by_one" => PBatchRoute::OneByOne,
            other => return Err(refused(format!("{}: route '{other}'", path.display()))),
        };
        let call: u64 = field(5, "call ")?
            .parse()
            .map_err(|_| refused(format!("{}: call line", path.display())))?;
        let mut rhs = self.parse_result_body(&frame.body)?;
        let (Some(result), true) = (rhs.pop(), rhs.is_empty()) else {
            return Err(refused(format!(
                "{}: not one right-hand side",
                path.display()
            )));
        };
        let (header, body) = self.spool_parts(
            &result,
            route,
            reason.as_deref(),
            call,
            &options.runner_sha256,
        )?;
        if header != frame.header || body != frame.body {
            return Err(refused(format!("{}: does not re-encode", path.display())));
        }
        Ok(Some((result, route, reason, call)))
    }

    fn parse_term(&self, line: &str) -> Result<PTerm, PError> {
        let parts: Vec<&str> = line.split('\t').collect();
        let (basis, rest) = match parts.first().copied() {
            Some("1") => (PBasis::Unit, &parts[1..]),
            Some(master) if master.starts_with("M ") => {
                (PBasis::Master(master[2..].to_owned()), &parts[1..])
            }
            Some(residual) if residual.starts_with("R ") && parts.len() >= 4 => {
                let id: u32 = parts[3]
                    .parse()
                    .map_err(|_| refused(format!("term line '{line}'")))?;
                let id = PTerminalId(id);
                let named = self.residual_terminal(id)?.ok_or_else(|| {
                    refused(format!(
                        "term line '{line}': terminal {} is no residual",
                        id.0
                    ))
                })?;
                if unescape(&residual[2..])? != named.node
                    || parse_powers(parts[1])? != named.key.powers()
                    || parts[2] != if named.boxed { "1" } else { "0" }
                {
                    return Err(refused(format!(
                        "term line '{line}': the residual is not terminal {}",
                        id.0
                    )));
                }
                (PBasis::Residual(id), &parts[4..])
            }
            _ => return Err(refused(format!("term line '{line}'"))),
        };
        let &[tag, numerator, denominator] = rest else {
            return Err(refused(format!("term line '{line}'")));
        };
        Ok(PTerm {
            basis,
            tag: parse_tag(tag)?,
            coefficient: self.batch_coefficient(numerator, denominator)?,
        })
    }
}

/// The sorted distinct (presentation, powers) of a contribution's inputs.
fn contribution_keys(contribution: &PBatchContribution) -> Vec<(u32, &[i64])> {
    let keys: std::collections::BTreeSet<(u32, &[i64])> = contribution
        .rhs
        .iter()
        .flat_map(|rhs| rhs.inputs.iter().map(|(p, key, _)| (p.0, key.powers())))
        .collect();
    keys.into_iter().collect()
}

/// `m^e` pairs joined by `,` (empty for the unit tag), as vakint's `native_terms_digest`.
fn tag_text(tag: &GammaTag) -> String {
    tag.exponents()
        .iter()
        .map(|(m, e)| format!("{m}^{e}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_tag(text: &str) -> Result<GammaTag, PError> {
    if text.is_empty() {
        return Ok(GammaTag::one());
    }
    let mut pairs = Vec::new();
    for pair in text.split(',') {
        let (m, e) = pair
            .split_once('^')
            .ok_or_else(|| refused(format!("tag '{text}'")))?;
        pairs.push((
            m.parse().map_err(|_| refused(format!("tag '{text}'")))?,
            e.parse().map_err(|_| refused(format!("tag '{text}'")))?,
        ));
    }
    let tag = GammaTag::from_pairs(pairs)?;
    if tag_text(&tag) != text {
        return Err(refused(format!("tag '{text}' not canonical")));
    }
    Ok(tag)
}

// ------------------------------------------------------------------ framed files

struct Frame {
    header: Vec<String>,
    body: String,
    digest: String,
}

/// blake3 over the header lines (each with `\n`; a line starting with `skip` is left out) and the body text.
fn frame_digest(header: &[String], body: &str, skip: Option<&str>) -> String {
    let mut hasher = blake3::Hasher::new();
    for line in header {
        if skip.is_some_and(|skip| line.starts_with(skip)) {
            continue;
        }
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(body.as_bytes());
    hasher.finalize().to_hex().to_string()
}

fn encode_frame(header: &[String], body: &str, digest: &str) -> Result<Vec<u8>, PError> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(body.as_bytes())
        .and_then(|()| encoder.flush())
        .map_err(|error| refused(format!("deflate: {error}")))?;
    let deflated = encoder
        .finish()
        .map_err(|error| refused(format!("deflate: {error}")))?;
    let mut out = Vec::with_capacity(deflated.len() + 256);
    for line in header {
        if line.contains('\n') {
            return Err(refused("a header line with a line break"));
        }
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
    out.extend_from_slice(format!("body {}\n", deflated.len()).as_bytes());
    out.extend_from_slice(&deflated);
    out.extend_from_slice(format!("\nblake3 {digest}\n").as_bytes());
    Ok(out)
}

fn decode_frame(bytes: &[u8], skip: Option<&str>) -> Result<Frame, PError> {
    let mut header = Vec::new();
    let mut at = 0;
    let length = loop {
        let end = bytes[at..]
            .iter()
            .position(|&b| b == b'\n')
            .ok_or_else(|| refused("a header without its body line"))?;
        let line = std::str::from_utf8(&bytes[at..at + end])
            .map_err(|_| refused("a header line not UTF-8"))?;
        at += end + 1;
        if let Some(length) = line.strip_prefix("body ") {
            break length
                .parse::<usize>()
                .map_err(|_| refused("the body line"))?;
        }
        header.push(line.to_owned());
    };
    let deflated = bytes
        .get(at..at + length)
        .ok_or_else(|| refused("a body cut short"))?;
    let tail =
        std::str::from_utf8(&bytes[at + length..]).map_err(|_| refused("the closing line"))?;
    let digest = tail
        .strip_prefix("\nblake3 ")
        .and_then(|rest| rest.strip_suffix('\n'))
        .filter(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
        .ok_or_else(|| refused("the closing blake3 line"))?
        .to_owned();
    let mut body = String::new();
    // Batch 5 PB-12 (R-N9): the zlib stream must end exactly at the declared body length; bytes after its end inside
    // that length were ignored (content and digest unchanged).
    let mut decoder = flate2::bufread::ZlibDecoder::new(deflated);
    decoder
        .read_to_string(&mut body)
        .map_err(|error| refused(format!("inflate: {error}")))?;
    if !decoder.into_inner().is_empty() {
        return Err(refused(
            "bytes after the end of the compressed body, inside its declared length",
        ));
    }
    if frame_digest(&header, &body, skip) != digest {
        return Err(refused("the closing blake3 does not match the content"));
    }
    Ok(Frame {
        header,
        body,
        digest,
    })
}

// ------------------------------------------------------------------ write once, outcome directories, JSON

/// Writes `path` once: `<path>.tmp`, fsync, then a rename refused when `path` exists.
fn write_once(path: &Path, bytes: &[u8]) -> Result<(), PError> {
    if path.exists() {
        return Err(refused(format!(
            "{} exists: files are written once",
            path.display()
        )));
    }
    // FORMAT.md (C2): a temporary name of this writer alone, created exclusively (`<name>.tmp.<pid>.<n>`; readers
    // ignore `*.tmp.*`), then a hard link, which fails when `path` exists: no file is ever replaced or shared.
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut temporary = PathBuf::from(path);
    temporary.as_mut_os_string().push(format!(
        ".tmp.{}.{}",
        std::process::id(),
        WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| io(&temporary, error))?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let linked = written.and_then(|()| std::fs::hard_link(&temporary, path));
    let _ = std::fs::remove_file(&temporary);
    linked.map_err(|error| io(path, error))
}

/// An outcome directory holds at most one of `result.rpb` / `error.json`, written once.
fn refuse_taken_outcome(outcome: &Path) -> Result<(), PError> {
    for file in [RESULT_FILE, ERROR_FILE] {
        if outcome.join(file).exists() {
            return Err(refused(format!(
                "{} already holds {file} (one outcome per directory; a retry is a new outcome-<k>)",
                outcome.display()
            )));
        }
    }
    Ok(())
}

pub(crate) fn write_json_once<T: Serialize>(path: &Path, value: &T) -> Result<(), PError> {
    let mut text =
        serde_json::to_string_pretty(value).map_err(|error| refused(format!("json: {error}")))?;
    text.push('\n');
    write_once(path, text.as_bytes())
}

pub(crate) fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, PError> {
    let text = std::fs::read_to_string(path).map_err(|error| io(path, error))?;
    serde_json::from_str(&text).map_err(|error| refused(format!("{}: {error}", path.display())))
}

/// Writes `<outcome directory>/error.json` once; refused beside a `result.rpb` or another `error.json`.
pub fn batch_write_error(outcome: &Path, error: &PBatchError) -> Result<(), PError> {
    if error.schema != P_BATCH_ERROR_SCHEMA {
        return Err(refused(format!("error schema '{}'", error.schema)));
    }
    refuse_taken_outcome(outcome)?;
    write_json_once(&outcome.join(ERROR_FILE), error)
}

pub fn batch_read_error(path: &Path) -> Result<PBatchError, PError> {
    let error: PBatchError = read_json(path)?;
    if error.schema != P_BATCH_ERROR_SCHEMA {
        return Err(refused(format!(
            "{}: schema '{}'",
            path.display(),
            error.schema
        )));
    }
    Ok(error)
}

/// Writes `<outcome directory>/stats.json` once.
pub fn batch_write_stats(outcome: &Path, stats: &PBatchStats) -> Result<(), PError> {
    if stats.schema != P_BATCH_STATS_SCHEMA {
        return Err(refused(format!("stats schema '{}'", stats.schema)));
    }
    write_json_once(&outcome.join(STATS_FILE), stats)
}

pub fn batch_read_stats(path: &Path) -> Result<PBatchStats, PError> {
    let stats: PBatchStats = read_json(path)?;
    if stats.schema != P_BATCH_STATS_SCHEMA {
        return Err(refused(format!(
            "{}: schema '{}'",
            path.display(),
            stats.schema
        )));
    }
    Ok(stats)
}

/// Writes a `pool.json` once (their driver writes it; the runner's tests and tools too).
pub fn batch_write_pool(path: &Path, pool: &PBatchPool) -> Result<(), PError> {
    if pool.schema != P_BATCH_POOL_SCHEMA {
        return Err(refused(format!("pool schema '{}'", pool.schema)));
    }
    write_json_once(path, pool)
}

/// Reads a `pool.json`; its contributions must be sorted by digest and distinct.
pub fn batch_read_pool(path: &Path) -> Result<PBatchPool, PError> {
    let pool: PBatchPool = read_json(path)?;
    if pool.schema != P_BATCH_POOL_SCHEMA {
        return Err(refused(format!(
            "{}: schema '{}'",
            path.display(),
            pool.schema
        )));
    }
    if pool
        .contributions
        .windows(2)
        .any(|pair| pair[0].digest >= pair[1].digest)
    {
        return Err(refused(format!(
            "{}: contributions not sorted by digest or repeated",
            path.display()
        )));
    }
    Ok(pool)
}
