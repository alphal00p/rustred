//! memlow2: the census of a loaded library in a compact form.
//!
//! A [`PCensus`] keeps every sector of every presentation in one ordered map
//! (13.25 M sectors, 92 % of them zero, ~1.9 GiB for the five-loop library
//! lib-r4f) and every routed sector's loop map in two heap blocks of its own.
//! A loaded library only asks for the fate of a sector, the owner record of a
//! class and the sectors in census order, so [`CompactCensus`] keeps:
//! - per presentation, one `u32` per support (a dense table over the subsets
//!   of the presentation's support mask, the union of its sectors' supports;
//!   a sorted list for a presentation whose mask is wide for its sectors):
//!   no sector, zero, or the index of an owner fate;
//! - the owner fates in census order (sector, class, loop map index), so that
//!   an owner fate's index is its rank among the non-zero sectors in census
//!   order (the engine's index of a routed sector);
//! - the distinct loop maps once;
//! - the class records as they are.
//!
//! The form is lossless: [`CompactCensus::to_census`] gives the census back.
//! It is built in memory at load; the package files are unchanged.

use std::collections::{BTreeMap, HashMap};

use super::census::{PCensus, PClassRecord, PSectorFate, SignedAffineLoopMap};
use super::error::PError;
use super::{OwnerClassId, PresentationId};

/// The table value of a support that is no sector of the census.
const ABSENT: u32 = u32::MAX;
/// The table value of a zero sector.
const ZERO: u32 = u32::MAX - 1;
/// The widest support mask held as a dense table (`2^DENSE_BITS` values).
const DENSE_BITS: u32 = 20;

/// The fate of a sector of a [`CompactCensus`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CensusFate<'a> {
    Zero,
    /// Routed onto the owner of `class` by `map` (the owner sector itself
    /// included); `index` is the fate's rank among the non-zero sectors in
    /// census order.
    Owner {
        class: OwnerClassId,
        map: &'a SignedAffineLoopMap,
        index: u32,
    },
}

/// One owner fate: its sector, class and loop map.
#[derive(Clone, Debug)]
struct OwnerEntry {
    presentation: PresentationId,
    support: u64,
    class: OwnerClassId,
    map: u32,
}

/// memint1 (batch 5, ML2-2): the largest presentation id + 1 a census may
/// name (the five-loop libraries have 6,650 presentations).
const MAX_PRESENTATIONS: u32 = 1 << 22;

/// The supports of one presentation.
#[derive(Clone, Debug)]
enum Table {
    /// One value per subset of `mask`, at the subset's compressed index; a
    /// support with a bit outside `mask` is no sector.
    Dense { mask: u64, values: Box<[u32]> },
    /// `(support, value)` sorted by support.
    Sparse { values: Box<[(u64, u32)]> },
}

/// See the module docs.
#[derive(Clone, Debug)]
pub struct CompactCensus {
    classes: BTreeMap<OwnerClassId, PClassRecord>,
    /// By presentation id.
    tables: Vec<Table>,
    owners: Vec<OwnerEntry>,
    maps: Vec<SignedAffineLoopMap>,
    sectors: usize,
    zero_sectors: usize,
}

/// The bits of `support` at the set bits of `mask`, packed from bit 0.
#[inline]
fn compress(support: u64, mut mask: u64) -> usize {
    let mut index = 0_usize;
    let mut bit = 0_u32;
    while mask != 0 {
        let lowest = mask & mask.wrapping_neg();
        if support & lowest != 0 {
            index |= 1 << bit;
        }
        bit += 1;
        mask &= mask - 1;
    }
    index
}

/// The inverse of [`compress`]: the bits of `index` placed at the set bits of
/// `mask`, lowest first.
#[inline]
fn deposit(index: usize, mut mask: u64) -> u64 {
    let mut support = 0_u64;
    let mut bit = 0_u32;
    while mask != 0 {
        let lowest = mask & mask.wrapping_neg();
        if index >> bit & 1 == 1 {
            support |= lowest;
        }
        bit += 1;
        mask &= mask - 1;
    }
    support
}

#[inline]
fn decode(value: u32) -> Option<u32> {
    (value != ZERO).then_some(value)
}

impl CompactCensus {
    /// The compact form of `census` (which it consumes).
    pub fn new(census: PCensus) -> Result<Self, PError> {
        let PCensus { sectors, classes } = census;
        let mut builder = CompactCensusBuilder::new(classes);
        for ((presentation, support), fate) in sectors {
            let fate = match fate {
                PSectorFate::Zero => None,
                PSectorFate::Owner { class, map } => Some((class, map)),
            };
            // An ordered map is in census order.
            builder.push(presentation, support, fate)?;
        }
        Ok(builder.finish())
    }

    /// The class ids are their records' keys' ids.
    pub fn check_class_ids(&self) -> Result<(), PError> {
        for (id, record) in &self.classes {
            if record.key.id() != *id {
                return Err(PError::MalformedLibrary(format!(
                    "owner class id {:016x} holds the canonical key {}",
                    id.0,
                    record.key.label()
                )));
            }
        }
        Ok(())
    }

    /// The census again, exactly.
    pub fn to_census(&self) -> PCensus {
        let mut sectors = BTreeMap::new();
        for (sector, index) in self.iter() {
            let fate = match index {
                None => PSectorFate::Zero,
                Some(index) => {
                    let owner = &self.owners[index as usize];
                    PSectorFate::Owner {
                        class: owner.class,
                        map: self.maps[owner.map as usize].clone(),
                    }
                }
            };
            sectors.insert(sector, fate);
        }
        PCensus {
            sectors,
            classes: self.classes.clone(),
        }
    }

    /// The class records.
    pub fn classes(&self) -> &BTreeMap<OwnerClassId, PClassRecord> {
        &self.classes
    }

    fn value(&self, presentation: PresentationId, support: u64) -> u32 {
        match self.tables.get(presentation.0 as usize) {
            None => ABSENT,
            Some(Table::Dense { mask, values }) => {
                if support & !mask != 0 {
                    ABSENT
                } else {
                    values[compress(support, *mask)]
                }
            }
            Some(Table::Sparse { values }) => values
                .binary_search_by_key(&support, |&(support, _)| support)
                .map_or(ABSENT, |at| values[at].1),
        }
    }

    /// `None`: no sector of the census; `Some(None)`: a zero sector;
    /// `Some(Some(index))`: the index of its owner fate.
    #[inline]
    pub fn index_of(&self, presentation: PresentationId, support: u64) -> Option<Option<u32>> {
        match self.value(presentation, support) {
            ABSENT => None,
            value => Some(decode(value)),
        }
    }

    /// The fate of a sector (`None`: no sector of the census).
    pub fn fate(&self, presentation: PresentationId, support: u64) -> Option<CensusFate<'_>> {
        self.index_of(presentation, support)
            .map(|index| match index {
                None => CensusFate::Zero,
                Some(index) => {
                    let owner = &self.owners[index as usize];
                    CensusFate::Owner {
                        class: owner.class,
                        map: &self.maps[owner.map as usize],
                        index,
                    }
                }
            })
    }

    /// The owner fate of `index`: its sector, class and loop map.
    pub fn owner(
        &self,
        index: u32,
    ) -> Option<((PresentationId, u64), OwnerClassId, &SignedAffineLoopMap)> {
        self.owners.get(index as usize).map(|owner| {
            (
                (owner.presentation, owner.support),
                owner.class,
                &self.maps[owner.map as usize],
            )
        })
    }

    /// Owner fates (non-zero sectors).
    pub fn owner_count(&self) -> usize {
        self.owners.len()
    }

    /// Sectors.
    pub fn sector_count(&self) -> usize {
        self.sectors
    }

    /// Zero sectors.
    pub fn zero_count(&self) -> usize {
        self.zero_sectors
    }

    /// Every sector in census order with its owner fate index (`None`: zero).
    pub fn iter(&self) -> Sectors<'_> {
        Sectors {
            census: self,
            presentation: 0,
            position: 0,
        }
    }

    /// The sectors of one presentation in census order (support, owner fate
    /// index; `None`: zero), as [`Self::iter`] gives them, without visiting
    /// the other presentations. A presentation the census does not have has
    /// none.
    pub fn presentation_sectors(
        &self,
        presentation: PresentationId,
    ) -> impl Iterator<Item = (u64, Option<u32>)> + '_ {
        Sectors {
            census: self,
            presentation: presentation.0 as usize,
            position: 0,
        }
        .take_while(move |((id, _), _)| *id == presentation)
        .map(|((_, support), index)| (support, index))
    }
}

/// Builds a [`CompactCensus`] from its class records and its sectors in
/// census order (presentation, then support, increasing), one presentation
/// at a time: the sectors of the census are never all held at once.
pub struct CompactCensusBuilder {
    classes: BTreeMap<OwnerClassId, PClassRecord>,
    tables: Vec<Table>,
    owners: Vec<OwnerEntry>,
    maps: Vec<SignedAffineLoopMap>,
    map_index: HashMap<SignedAffineLoopMap, u32>,
    sectors: usize,
    zero_sectors: usize,
    /// The presentation being read and its `(support, value)` so far.
    current: Option<(u32, Vec<(u64, u32)>)>,
    last: Option<(u32, u64)>,
}

impl CompactCensusBuilder {
    pub fn new(classes: BTreeMap<OwnerClassId, PClassRecord>) -> Self {
        Self {
            classes,
            tables: Vec::new(),
            owners: Vec::new(),
            maps: Vec::new(),
            map_index: HashMap::new(),
            sectors: 0,
            zero_sectors: 0,
            current: None,
            last: None,
        }
    }

    /// The next sector and its fate (`None`: zero; `Some((class, map))`:
    /// routed onto the owner of `class`). `Ok(false)`: not in census order
    /// (the caller builds the census another way); a sector twice is
    /// refused.
    pub fn push(
        &mut self,
        presentation: PresentationId,
        support: u64,
        fate: Option<(OwnerClassId, SignedAffineLoopMap)>,
    ) -> Result<bool, PError> {
        // memint1 (batch 5, ML2-2): a presentation id far above any library
        // (6,650 presentations in the five-loop libraries) is a damaged file:
        // refused here, before `flush` pads the tables up to it (which aborted
        // the allocation instead of a typed refusal).
        if presentation.0 >= MAX_PRESENTATIONS {
            return Err(PError::MalformedLibrary(format!(
                "presentation id {} above the limit {} (a damaged census)",
                presentation.0,
                MAX_PRESENTATIONS - 1
            )));
        }
        let key = (presentation.0, support);
        match self.last {
            Some(last) if key == last => {
                return Err(PError::MalformedLibrary(format!(
                    "sector ({}, {support:#x}) appears twice",
                    presentation.0
                )));
            }
            Some(last) if key < last => return Ok(false),
            _ => {}
        }
        self.last = Some(key);
        if self
            .current
            .as_ref()
            .is_some_and(|(current, _)| *current != presentation.0)
        {
            self.flush();
        }
        let value = match fate {
            None => {
                self.zero_sectors += 1;
                ZERO
            }
            Some((class, map)) => {
                let map = match self.map_index.get(&map) {
                    Some(&at) => at,
                    None => {
                        let at = u32::try_from(self.maps.len()).map_err(|_| too_many())?;
                        self.maps.push(map.clone());
                        self.map_index.insert(map, at);
                        at
                    }
                };
                let index = u32::try_from(self.owners.len())
                    .ok()
                    .filter(|&index| index < ZERO)
                    .ok_or_else(too_many)?;
                self.owners.push(OwnerEntry {
                    presentation,
                    support,
                    class,
                    map,
                });
                index
            }
        };
        self.current
            .get_or_insert_with(|| (presentation.0, Vec::new()))
            .1
            .push((support, value));
        self.sectors += 1;
        Ok(true)
    }

    /// The table of the presentation read so far (dense when its mask is
    /// narrow and the table at most eight times its sectors; the census
    /// holds ~96 % of all subsets).
    fn flush(&mut self) {
        let Some((presentation, values)) = self.current.take() else {
            return;
        };
        while self.tables.len() < presentation as usize {
            self.tables.push(Table::Sparse {
                values: Box::new([]),
            });
        }
        let mask = values
            .iter()
            .fold(0_u64, |mask, &(support, _)| mask | support);
        let bits = mask.count_ones();
        let table = if bits <= DENSE_BITS && (1_usize << bits) <= 8 * values.len() + 64 {
            let mut dense = vec![ABSENT; 1 << bits];
            for &(support, value) in &values {
                dense[compress(support, mask)] = value;
            }
            Table::Dense {
                mask,
                values: dense.into_boxed_slice(),
            }
        } else {
            Table::Sparse {
                values: values.into_boxed_slice(),
            }
        };
        self.tables.push(table);
    }

    pub fn finish(mut self) -> CompactCensus {
        self.flush();
        self.owners.shrink_to_fit();
        self.maps.shrink_to_fit();
        CompactCensus {
            classes: self.classes,
            tables: self.tables,
            owners: self.owners,
            maps: self.maps,
            sectors: self.sectors,
            zero_sectors: self.zero_sectors,
        }
    }
}

fn too_many() -> PError {
    PError::MalformedLibrary("the census has too many routed sectors or maps".to_owned())
}

/// [`CompactCensus::iter`].
pub struct Sectors<'a> {
    census: &'a CompactCensus,
    presentation: usize,
    position: usize,
}

impl Iterator for Sectors<'_> {
    type Item = ((PresentationId, u64), Option<u32>);

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(table) = self.census.tables.get(self.presentation) {
            let id = PresentationId(self.presentation as u32);
            match table {
                Table::Dense { mask, values } => {
                    while let Some(&value) = values.get(self.position) {
                        let at = self.position;
                        self.position += 1;
                        if value != ABSENT {
                            return Some(((id, deposit(at, *mask)), decode(value)));
                        }
                    }
                }
                Table::Sparse { values } => {
                    if let Some(&(support, value)) = values.get(self.position) {
                        self.position += 1;
                        return Some(((id, support), decode(value)));
                    }
                }
            }
            self.presentation += 1;
            self.position = 0;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::propagator::class::OwnerClassKey;

    /// memint1 (batch 5, ML2-3): the streamed builder refuses a sector seen
    /// twice in a row (typed, naming it) and answers `false` for a sector out
    /// of census order (the caller then decodes the whole file instead).
    #[test]
    fn the_builder_refuses_a_duplicate_and_flags_an_out_of_order_sector() {
        let mut builder = CompactCensusBuilder::new(BTreeMap::new());
        assert!(builder.push(PresentationId(3), 0b101, None).unwrap());
        let refused = builder.push(PresentationId(3), 0b101, None).unwrap_err();
        assert!(
            matches!(&refused, PError::MalformedLibrary(detail) if detail.contains("appears twice")),
            "{refused:?}"
        );
        let mut builder = CompactCensusBuilder::new(BTreeMap::new());
        assert!(builder.push(PresentationId(3), 0b101, None).unwrap());
        assert!(!builder.push(PresentationId(2), 0b1, None).unwrap());
    }

    /// memint1 (batch 5, ML2-2): a presentation id at the limit is refused
    /// (typed) before any table is padded; one below it is accepted.
    #[test]
    fn a_presentation_id_above_the_limit_is_refused() {
        let mut builder = CompactCensusBuilder::new(BTreeMap::new());
        let refused = builder
            .push(PresentationId(MAX_PRESENTATIONS), 1, None)
            .unwrap_err();
        assert!(
            matches!(&refused, PError::MalformedLibrary(detail) if detail.contains("above the limit")),
            "{refused:?}"
        );
        assert!(
            CompactCensusBuilder::new(BTreeMap::new())
                .push(PresentationId(7), 1, None)
                .unwrap()
        );
    }

    fn record(owner: (PresentationId, u64)) -> PClassRecord {
        PClassRecord {
            key: OwnerClassKey {
                loops: 2,
                lines: 3,
                eps_lines: 0,
                canonical: std::sync::Arc::from(owner.1.to_le_bytes().as_slice()),
            },
            owner,
            node: None,
            nodes: Vec::new(),
            t: 0,
            eps_lines: 0,
        }
    }

    fn map(seed: u64) -> SignedAffineLoopMap {
        SignedAffineLoopMap {
            loops_in: 2,
            loops_out: 2,
            loop_linear: vec![1, (seed % 3) as i64, 0, 1].into_boxed_slice(),
            loop_external: vec![(seed % 5) as i64, 0].into_boxed_slice(),
            external_sign: if seed % 2 == 0 { 1 } else { -1 },
        }
    }

    /// A census of random sectors: narrow presentations (dense tables), one
    /// with a wide mask and few sectors (a sorted list), gaps, zero and
    /// routed sectors with shared and distinct maps.
    fn census(seed: u64) -> PCensus {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut census = PCensus::default();
        for presentation in 0..7_u32 {
            let id = PresentationId(presentation);
            let (forced, lines): (u64, u64) = match presentation {
                3 => (0, 0x3f_ffff_fff0), // wide: 34 bits, few sectors
                5 => continue,            // a presentation without sectors
                _ => (1 << presentation, (1_u64 << (6 + presentation)) - 1),
            };
            let subsets = if presentation == 3 {
                40
            } else {
                1 << (lines.count_ones() - 1)
            };
            for _ in 0..subsets {
                let support = (next() & lines) | forced;
                let fate = if next() % 10 < 8 {
                    PSectorFate::Zero
                } else {
                    let class = OwnerClassId(next() % 6);
                    census
                        .classes
                        .entry(class)
                        .or_insert_with(|| record((id, support)));
                    PSectorFate::Owner {
                        class,
                        map: map(next() % 4),
                    }
                };
                census.sectors.insert((id, support), fate);
            }
        }
        census
    }

    #[test]
    fn the_compact_census_answers_as_the_census_and_gives_it_back() {
        for seed in 1..6 {
            let census = census(seed);
            let compact = CompactCensus::new(census.clone()).unwrap();
            assert_eq!(compact.to_census(), census, "seed {seed}");
            assert_eq!(compact.sector_count(), census.sectors.len());
            assert_eq!(
                compact.zero_count(),
                census
                    .sectors
                    .values()
                    .filter(|fate| **fate == PSectorFate::Zero)
                    .count()
            );
            assert_eq!(compact.classes(), &census.classes);
            // Iteration: census order, owner indices as ranks of the
            // non-zero sectors.
            let mut rank = 0_u32;
            let expected: Vec<_> = census
                .sectors
                .iter()
                .map(|(&sector, fate)| {
                    (
                        sector,
                        match fate {
                            PSectorFate::Zero => None,
                            PSectorFate::Owner { .. } => {
                                rank += 1;
                                Some(rank - 1)
                            }
                        },
                    )
                })
                .collect();
            assert_eq!(compact.iter().collect::<Vec<_>>(), expected, "seed {seed}");
            assert_eq!(compact.owner_count(), rank as usize);
            for (&(id, support), fate) in &census.sectors {
                let found = compact.fate(id, support).unwrap();
                match (fate, found) {
                    (PSectorFate::Zero, CensusFate::Zero) => {}
                    (
                        PSectorFate::Owner { class, map },
                        CensusFate::Owner {
                            class: c,
                            map: m,
                            index,
                        },
                    ) => {
                        assert_eq!((class, map), (&c, m));
                        let (sector, c2, m2) = compact.owner(index).unwrap();
                        assert_eq!((sector, &c2, m2), ((id, support), class, map));
                    }
                    other => panic!("seed {seed} sector ({}, {support:#x}): {other:?}", id.0),
                }
            }
            // Supports that are no sector: gaps, bits outside a mask,
            // presentations without sectors or beyond the last.
            for presentation in 0..9_u32 {
                for support in [0_u64, 1, 0xff, 1 << 40, u64::MAX, 0x1234_5678] {
                    let id = PresentationId(presentation);
                    assert_eq!(
                        compact.index_of(id, support).is_some(),
                        census.sectors.contains_key(&(id, support)),
                        "seed {seed} ({presentation}, {support:#x})"
                    );
                }
            }
        }
    }

    /// routed-sweep: the sectors of one presentation are exactly that
    /// presentation's part of the whole iteration, in the same order, for
    /// dense and sorted tables, a presentation without sectors (5) and ids
    /// beyond the last.
    #[test]
    fn the_sectors_of_one_presentation_are_its_part_of_the_census() {
        for seed in 1..6 {
            let compact = CompactCensus::new(census(seed)).unwrap();
            let all: Vec<_> = compact.iter().collect();
            for presentation in 0..10_u32 {
                let id = PresentationId(presentation);
                let expected: Vec<(u64, Option<u32>)> = all
                    .iter()
                    .filter(|((at, _), _)| *at == id)
                    .map(|&((_, support), index)| (support, index))
                    .collect();
                assert_eq!(
                    compact.presentation_sectors(id).collect::<Vec<_>>(),
                    expected,
                    "seed {seed} presentation {presentation}"
                );
                if presentation == 5 || presentation >= 7 {
                    assert!(
                        expected.is_empty(),
                        "seed {seed} presentation {presentation}"
                    );
                }
            }
        }
    }

    #[test]
    fn compress_and_deposit_are_inverse_and_keep_the_order() {
        let mask = 0b1011_0110_0001_u64;
        let mut last = None;
        for index in 0..1_usize << mask.count_ones() {
            let support = deposit(index, mask);
            assert_eq!(support & !mask, 0);
            assert_eq!(compress(support, mask), index);
            assert!(last.is_none_or(|last| last < support));
            last = Some(support);
        }
    }
}
