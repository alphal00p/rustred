//! The family side of the direct solver: IBP row templates, zero sectors, symmetry images.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use smallvec::SmallVec;
use symbolica::domains::finite_field::ToFiniteField;

use crate::family::IntegralFamily;
use crate::propagator::presentation::Presentation;
use crate::sector::Mask;
use crate::sector::zero::{Analyzer, Decision};
use crate::solver::SourceSystem;

use super::{DirectError, Fe, Fp, Key, MAX_ARITY};

/// One slot action of an automorphism: the image slot and whether the denominator changes sign; `None` when the
/// slot maps to a combination of slots.
pub(crate) type Action = Vec<Option<(u8, bool)>>;

/// Where the symmetry images of a sector come from.
#[derive(Clone)]
pub enum SymmetrySource {
    /// No symmetry rows.
    None,
    /// The family text of a `.sym` file: `node::symmetry::node_group` of each sector (chart).
    FamilyText(String),
    /// A library presentation: `propagator::orbit::owner_orbit` of each sector.
    Presentation(Arc<Presentation>),
}

/// One source term, prime independent: the integral offset from the seed and the coefficient as monomials
/// `c * prod var^e` (variables of the source system: `d` and the index variables).
struct SrcTerm {
    offset: [i8; MAX_ARITY],
    monomials: Vec<(symbolica::prelude::Integer, SmallVec<[(u8, u8); 4]>)>,
}

/// The IBP rows of one family, its zero sectors and symmetry images.
pub struct System {
    name: String,
    arity: usize,
    lines: u32,
    rows: Vec<Vec<SrcTerm>>,
    /// Variable roles: the slot of each variable (`None` for `d`).
    var_slot: Vec<Option<usize>>,
    max_exp: Vec<u8>,
    analyzer: Analyzer,
    zero: Mutex<HashMap<u32, bool>>,
    symmetry: SymmetrySource,
    sym_memo: Mutex<HashMap<u32, Arc<Vec<Action>>>>,
}

impl System {
    /// The family's ordinary IBP rows (no Lorentz-invariance rows: a propagator family has one external momentum),
    /// the family's propagator lines `lines` (bits of the slots that are lines of the top sector), a name used in
    /// plans and messages, and where symmetry images come from.
    pub fn new(
        family: &IntegralFamily,
        lines: &[bool],
        name: &str,
        symmetry: SymmetrySource,
    ) -> Result<Self, DirectError> {
        let n = family.denominator_count();
        if n == 0 || n > MAX_ARITY || lines.len() != n {
            return Err(DirectError::Input(format!(
                "family {name}: {n} slots, {} line flags (at most {MAX_ARITY} slots)",
                lines.len()
            )));
        }
        let (rows, var_slot) = match n {
            2 => templates::<2>(family)?,
            5 => templates::<5>(family)?,
            9 => templates::<9>(family)?,
            12 => templates::<12>(family)?,
            14 => templates::<14>(family)?,
            20 => templates::<20>(family)?,
            27 => templates::<27>(family)?,
            other => {
                return Err(DirectError::Input(format!(
                    "family {name}: arity {other} is not compiled for the direct solver"
                )));
            }
        };
        let mut max_exp = vec![0u8; var_slot.len()];
        for term in rows.iter().flatten() {
            for (_, mono) in &term.monomials {
                for &(v, e) in mono {
                    max_exp[v as usize] = max_exp[v as usize].max(e);
                }
            }
        }
        let analyzer = Analyzer::try_unrestricted(family)
            .map_err(|e| DirectError::Input(format!("zero analyzer: {e:?}")))?;
        let mask = lines
            .iter()
            .enumerate()
            .fold(0u32, |m, (i, &l)| if l { m | 1 << i } else { m });
        Ok(Self {
            name: name.to_string(),
            arity: n,
            lines: mask,
            rows,
            var_slot,
            max_exp,
            analyzer,
            zero: Mutex::new(HashMap::new()),
            symmetry,
            sym_memo: Mutex::new(HashMap::new()),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Number of slots.
    pub fn arity(&self) -> usize {
        self.arity
    }

    /// The top sector (the family's lines) as bits.
    pub fn top(&self) -> u32 {
        self.lines
    }

    /// Number of IBP source rows per seed.
    pub fn source_rows(&self) -> usize {
        self.rows.len()
    }

    /// Whether the sector `mask` is scaleless (proved zero by the engine's analyzer); memoised.
    pub fn is_zero(&self, mask: u32) -> bool {
        if let Some(&z) = self.zero.lock().expect("zero memo").get(&mask) {
            return z;
        }
        let bits: Vec<bool> = (0..self.arity).map(|i| mask >> i & 1 == 1).collect();
        let z = match Mask::try_new(bits) {
            Ok(m) => matches!(self.analyzer.analyze(&m), Ok(Decision::ProvedZero(_))),
            Err(_) => false,
        };
        self.zero.lock().expect("zero memo").insert(mask, z);
        z
    }

    /// The verified automorphisms of sector `mask` as slot actions (identity excluded); memoised. Empty when the
    /// source has none or fails (the failure only removes symmetry rows, it never changes a result).
    pub(crate) fn actions(&self, mask: u32) -> Arc<Vec<Action>> {
        if let Some(a) = self.sym_memo.lock().expect("sym memo").get(&mask) {
            return Arc::clone(a);
        }
        let n = self.arity;
        let actions: Vec<Action> = match &self.symmetry {
            SymmetrySource::None => Vec::new(),
            SymmetrySource::FamilyText(text) => {
                let chart: Vec<bool> = (0..n).map(|i| mask >> i & 1 == 1).collect();
                match crate::node::symmetry::node_group(text, &chart) {
                    Ok(group) => group
                        .elements
                        .iter()
                        .map(|e| {
                            e.action
                                .iter()
                                .map(|a| a.map(|(t, f)| (t as u8, f)))
                                .collect()
                        })
                        .collect(),
                    Err(_) => Vec::new(),
                }
            }
            SymmetrySource::Presentation(p) => {
                match crate::propagator::orbit::owner_orbit(p, u64::from(mask)) {
                    Ok(orbit) => orbit
                        .actions
                        .iter()
                        .map(|a| a.iter().map(|x| x.map(|(t, f)| (t as u8, f))).collect())
                        .collect(),
                    Err(_) => Vec::new(),
                }
            }
        };
        let actions: Vec<Action> = actions
            .into_iter()
            .filter(|a: &Action| {
                a.len() >= n && (0..n).any(|i| a[i] != Some((i as u8, false)))
            })
            .collect();
        let actions = Arc::new(actions);
        self.sym_memo
            .lock()
            .expect("sym memo")
            .insert(mask, Arc::clone(&actions));
        actions
    }

    /// The exact image of `key` under `action` with its sign (`true` = minus), when every slot with a nonzero power
    /// maps onto one slot.
    pub(crate) fn image(&self, action: &Action, key: &Key) -> Option<(Key, bool)> {
        let mut out = [0i8; MAX_ARITY];
        let mut negative = false;
        for slot in 0..self.arity {
            let v = key.0[slot];
            if v == 0 {
                continue;
            }
            let (t, flip) = action.get(slot).copied().flatten()?;
            let t = usize::from(t);
            if t >= self.arity || out[t] != 0 {
                return None;
            }
            out[t] = v;
            if flip && v % 2 != 0 {
                negative = !negative;
            }
        }
        Some((Key(out), negative))
    }

    /// The rows of this family modulo `p`, ready to be evaluated at seeds.
    pub(crate) fn modular(&self, fp: &Fp) -> ModRows {
        let rows = self
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|t| ModTerm {
                        offset: t.offset,
                        monomials: t
                            .monomials
                            .iter()
                            .map(|(c, m)| (c.to_finite_field(fp.zp()), m.clone()))
                            .filter(|(c, _)| !fp.is_zero(*c))
                            .collect(),
                    })
                    .collect()
            })
            .collect();
        ModRows {
            fp: fp.clone(),
            arity: self.arity,
            rows,
            var_slot: self.var_slot.clone(),
            max_exp: self.max_exp.clone(),
        }
    }
}

/// Extract the prime-independent templates of `SourceSystem<N>`.
#[allow(clippy::type_complexity)]
fn templates<const N: usize>(
    family: &IntegralFamily,
) -> Result<(Vec<Vec<SrcTerm>>, Vec<Option<usize>>), DirectError> {
    let sources = SourceSystem::<N>::from_family_with_lorentz(family, false)
        .map_err(|e| DirectError::Input(format!("IBP sources: {e:?}")))?;
    if sources.fixed().iter().any(Option::is_some) {
        return Err(DirectError::Input(
            "prepared (fixed) source coordinates are not supported".into(),
        ));
    }
    let index = *sources.index_variables();
    let nvars = sources.coefficient_variables().len();
    let mut var_slot: Vec<Option<usize>> = vec![None; nvars];
    for (slot, &v) in index.iter().enumerate() {
        var_slot[v] = Some(slot);
    }
    let others = var_slot.iter().filter(|s| s.is_none()).count();
    if others > 1 {
        return Err(DirectError::Input(format!(
            "IBP coefficients depend on {others} parameters besides the indices (only d is supported)"
        )));
    }
    if nvars > 255 {
        return Err(DirectError::Input("too many coefficient variables".into()));
    }
    let mut rows = Vec::with_capacity(sources.rows().len());
    for row in sources.rows() {
        let mut terms = Vec::with_capacity(row.len());
        for term in row {
            let mut offset = [0i8; MAX_ARITY];
            for (slot, o) in offset.iter_mut().enumerate().take(N) {
                *o = i8::try_from(term.integral[slot].value())
                    .map_err(|_| DirectError::Input("source offset out of range".into()))?;
            }
            let mut monomials = Vec::new();
            for m in &term.coefficient {
                let mut mono: SmallVec<[(u8, u8); 4]> = SmallVec::new();
                for (v, &e) in m.exponents.iter().enumerate() {
                    if e > 0 {
                        mono.push((
                            v as u8,
                            u8::try_from(e).map_err(|_| {
                                DirectError::Input("coefficient degree out of range".into())
                            })?,
                        ));
                    }
                }
                monomials.push((m.coefficient.clone(), mono));
            }
            if !monomials.is_empty() {
                terms.push(SrcTerm { offset, monomials });
            }
        }
        rows.push(terms);
    }
    Ok((rows, var_slot))
}

struct ModTerm {
    offset: [i8; MAX_ARITY],
    monomials: Vec<(Fe, SmallVec<[(u8, u8); 4]>)>,
}

/// The IBP rows modulo one prime.
pub(crate) struct ModRows {
    pub(crate) fp: Fp,
    arity: usize,
    rows: Vec<Vec<ModTerm>>,
    var_slot: Vec<Option<usize>>,
    max_exp: Vec<u8>,
}

/// Powers of every coefficient variable at one seed.
pub(crate) struct SeedPowers {
    table: Vec<SmallVec<[Fe; 4]>>,
}

impl ModRows {
    pub(crate) fn rows(&self) -> usize {
        self.rows.len()
    }

    /// The variable powers at `seed` and `d`.
    pub(crate) fn powers(&self, seed: &Key, d: Fe) -> SeedPowers {
        let fp = &self.fp;
        let table = self
            .var_slot
            .iter()
            .zip(&self.max_exp)
            .map(|(slot, &e)| {
                let base = match slot {
                    Some(s) => fp.from_i64(i64::from(seed.0[*s])),
                    None => d,
                };
                let mut v: SmallVec<[Fe; 4]> = SmallVec::with_capacity(e as usize + 1);
                v.push(fp.one());
                for k in 1..=e as usize {
                    let next = fp.mul(v[k - 1], base);
                    v.push(next);
                }
                v
            })
            .collect();
        SeedPowers { table }
    }

    /// Source row `src` at `seed` (nonzero terms only) appended to `out` as (key, value).
    pub(crate) fn eval(
        &self,
        src: usize,
        seed: &Key,
        powers: &SeedPowers,
        out: &mut Vec<(Key, Fe)>,
    ) -> Result<(), DirectError> {
        let fp = &self.fp;
        for term in &self.rows[src] {
            let mut value = fp.zero();
            for (c, mono) in &term.monomials {
                let mut x = *c;
                for &(v, e) in mono {
                    x = fp.mul(x, powers.table[v as usize][e as usize]);
                }
                value = fp.add(value, x);
            }
            if fp.is_zero(value) {
                continue;
            }
            let mut key = *seed;
            for slot in 0..self.arity {
                let o = term.offset[slot];
                if o != 0 {
                    key.0[slot] = seed.0[slot].checked_add(o).ok_or_else(|| {
                        DirectError::Input(format!("power out of range at seed {seed:?}"))
                    })?;
                }
            }
            out.push((key, value));
        }
        Ok(())
    }
}
