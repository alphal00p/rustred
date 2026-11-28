//! Growth between seeding rounds of [`BoxLaportaSession::extend`], and the
//! master check that drives it.
//!
//! With Kira boxes ([`Seeding::KiraBox`]) the seeded boxes are final (no
//! sector grows, `extend` stops after one round) unless
//! `BoxOptions::kira_growth` is set (solve-t266: growth of the sectors above
//! their count, [`BoxLaportaSession::grow_excess`]). Demand and staircase
//! seeding grow from the masters found (Kira 3's tuning recipe,
//! arXiv:2505.20197 §3.1.2); the master check is the analogue of Kira 3
//! `check_masters` (arXiv:2505.20197 §3.6).

use std::collections::{BTreeMap, BTreeSet};

use super::super::super::SolverError;
use super::super::router::integral_bits;
use super::super::seeds::box_coordinates;
use super::super::{
    ColumnOrder, LimitKind, MasterCheckMode, MasterCheckReport, SectorReport, Seeding,
};
use super::BoxLaportaSession;

impl<const N: usize> BoxLaportaSession<N> {
    /// Sectors (Kira ids) to grow after a round with `masters` and the
    /// sector `reports`; empty when the seeding has converged.
    pub(super) fn grow_round(
        &mut self,
        masters: &[[i16; N]],
        reports: &[SectorReport],
    ) -> Result<Vec<u64>, SolverError> {
        match self.options.seeding {
            Seeding::KiraBox { .. } if self.options.kira_growth == 0 => Ok(Vec::new()),
            Seeding::KiraBox { .. } => {
                let check = self.master_check(masters);
                self.grow_excess(masters, reports, &check, self.options.kira_growth)
            }
            Seeding::Demand { max_growth, .. } => {
                let check = self.master_check(masters);
                self.grow(masters, reports, &check, max_growth)
            }
            Seeding::Staircase { max_growth, .. } => {
                let check = self.master_check(masters);
                self.grow_staircase(masters, reports, &check, max_growth)
            }
        }
    }

    /// Kira 3 `check_masters` analogue (arXiv:2505.20197 §3.6): masters
    /// against the preferred set and the expected per-class counts.
    pub(super) fn master_check(&self, masters: &[[i16; N]]) -> MasterCheckReport<N> {
        let master_set: BTreeSet<[i16; N]> = masters.iter().copied().collect();
        let preferred: BTreeSet<[i16; N]> = self.preferred.iter().copied().collect();
        let extra = if preferred.is_empty() {
            Vec::new()
        } else {
            masters
                .iter()
                .filter(|master| !preferred.contains(*master))
                .copied()
                .collect()
        };
        let mut unneeded: Vec<[i16; N]> = preferred
            .iter()
            .filter(|values| !master_set.contains(*values))
            .copied()
            .collect();
        unneeded.extend(self.preferred_zero.iter().copied());
        let mut found: BTreeMap<u64, usize> = BTreeMap::new();
        for master in masters {
            *found.entry(integral_bits(master)).or_default() += 1;
        }
        let expected: BTreeMap<u64, usize> = self
            .options
            .expected_counts
            .as_ref()
            .map(|counts| {
                counts
                    .iter()
                    .filter(|(bits, _)| self.visited.contains(bits) || found.contains_key(bits))
                    .map(|(&bits, &count)| (bits, count))
                    .collect()
            })
            .unwrap_or_default();
        let classes: BTreeSet<u64> = found.keys().chain(expected.keys()).copied().collect();
        let mut report = MasterCheckReport {
            extra,
            unneeded,
            ..Default::default()
        };
        for bits in classes {
            let count = found.get(&bits).copied().unwrap_or(0);
            let wanted = expected.get(&bits).copied();
            report.per_class.push((bits as u32, count, wanted));
            match wanted {
                Some(wanted) if count < wanted => report.missing.push((bits as u32, wanted, count)),
                Some(wanted) if count > wanted => report.excess.push((bits as u32, wanted, count)),
                _ => {}
            }
        }
        report
    }

    /// Demand seeding: grow sectors with boundary masters, more masters
    /// than their LP or expected count, or (master check `Grow`/`Strict`)
    /// masters outside the preferred set. Returns the grown sectors.
    fn grow(
        &mut self,
        masters: &[[i16; N]],
        reports: &[SectorReport],
        check: &MasterCheckReport<N>,
        max_growth: u8,
    ) -> Result<Vec<u64>, SolverError> {
        if self.options.growth_excess_only {
            return self.grow_excess(masters, reports, check, max_growth);
        }
        let mut wanted: BTreeMap<u64, (bool, bool)> = BTreeMap::new();
        for master in masters {
            let bits = integral_bits(master);
            let (lines, dots, numerators) = box_coordinates(master);
            let r = lines as i16 + dots;
            let Some(seed_box) = self.boxes.get(&bits).and_then(|region| region.hull()) else {
                wanted.entry(bits).or_default().0 = true;
                continue;
            };
            let on_r = r >= seed_box.r || dots >= seed_box.max_dots(lines);
            let on_s = numerators > 0 && numerators >= seed_box.s;
            if on_r || on_s {
                let entry = wanted.entry(bits).or_default();
                entry.0 |= on_r;
                entry.1 |= on_s;
            }
        }
        for report in reports {
            if let Some(lp) = report.lp
                && report.masters > lp
            {
                wanted.entry(report.id as u64).or_default().0 = true;
            }
        }
        for &(class, _, _) in &check.excess {
            wanted.entry(u64::from(class)).or_default().0 = true;
        }
        if self.options.master_check != MasterCheckMode::Report {
            for master in &check.extra {
                wanted.entry(integral_bits(master)).or_default().0 = true;
            }
        }
        let mut grown = Vec::new();
        for (bits, (r, s)) in wanted {
            let entry = self.growth.entry(bits).or_insert((0, 0));
            if entry.0.max(entry.1) >= max_growth {
                continue;
            }
            if r {
                entry.0 += 1;
            }
            if s {
                entry.1 += 1;
            }
            grown.push(bits);
        }
        Ok(grown)
    }

    /// solve-t266: growth of the sectors above their count only (Kira-box
    /// growth, and demand growth with `growth_excess_only`). A class is above
    /// its count when it has more masters than its expected count (else than
    /// its Lee-Pomeransky count). Such a class grows by one dot (and `r`)
    /// when one of its masters lies on the dot limit of its box, by one
    /// numerator when one lies on the numerator limit, and in both directions
    /// when all its masters lie inside the box; a class that has used
    /// `max_growth` steps does not grow. Returns the grown sectors (empty:
    /// converged or exhausted).
    pub(super) fn grow_excess(
        &mut self,
        masters: &[[i16; N]],
        reports: &[SectorReport],
        check: &MasterCheckReport<N>,
        max_growth: u8,
    ) -> Result<Vec<u64>, SolverError> {
        let mut excess: BTreeSet<u64> = check
            .excess
            .iter()
            .map(|&(class, _, _)| u64::from(class))
            .collect();
        for report in reports {
            let expected = self
                .options
                .expected_counts
                .as_ref()
                .and_then(|counts| counts.get(&u64::from(report.id)).copied());
            if expected.is_none()
                && let Some(lp) = report.lp
                && report.masters > lp
            {
                excess.insert(u64::from(report.id));
            }
        }
        let mut wanted: BTreeMap<u64, (bool, bool)> = BTreeMap::new();
        for master in masters {
            let bits = integral_bits(master);
            if !excess.contains(&bits) {
                continue;
            }
            let (lines, dots, numerators) = box_coordinates(master);
            let entry = wanted.entry(bits).or_default();
            let on_dots = match self.boxes.get(&bits) {
                Some(region) => !region.contains(lines, dots + 1, numerators),
                None => true,
            };
            let on_s = numerators > 0
                && self
                    .boxes
                    .get(&bits)
                    .is_none_or(|region| !region.contains(lines, dots, numerators + 1));
            entry.0 |= on_dots;
            entry.1 |= on_s;
        }
        let mut grown = Vec::new();
        for (bits, (mut dots, mut s)) in wanted {
            if !dots && !s {
                // Every master inside the box and still above the count: the
                // box gives too few relations in both directions.
                dots = true;
                s = true;
            }
            let entry = self.growth.entry(bits).or_insert((0, 0));
            if entry.0.max(entry.1) >= max_growth {
                continue;
            }
            if dots {
                entry.0 += 1;
            }
            if s {
                entry.1 += 1;
            }
            grown.push(bits);
        }
        if self.progress.is_some() {
            let (count, steps) = (grown.len(), excess.len());
            self.note(|| {
                format!("growth (excess rule): {steps} classes above their count, {count} grown")
            });
        }
        Ok(grown)
    }

    /// Staircase growth, Kira 3's tuning recipe (arXiv:2505.20197 §3.1.2),
    /// applied to the highest line level with any request:
    /// - a class with more masters than expected (expected count, else LP
    ///   count with the LP gate, else masters outside a preferred set under
    ///   [`MasterCheckMode::Grow`]) raises its `s`; when at least half of the
    ///   classes of that level (and at least two) need it and truncation is
    ///   on, `l` is lowered instead, far enough that the cap of that level
    ///   rises by one;
    /// - a master with numerators (numerator-free order `LinesRankDots`) or
    ///   on the dot boundary raises its class's dots.
    ///
    /// With `settle_on_expected`, nothing grows once every class has
    /// exactly its expected count. Returns the grown sectors (the whole
    /// level when `l` was lowered).
    fn grow_staircase(
        &mut self,
        masters: &[[i16; N]],
        reports: &[SectorReport],
        check: &MasterCheckReport<N>,
        max_growth: u8,
    ) -> Result<Vec<u64>, SolverError> {
        if self.options.settle_on_expected
            && let Some(expected) = &self.options.expected_counts
        {
            let settled = check.missing.is_empty()
                && check.excess.is_empty()
                && reports
                    .iter()
                    .all(|report| match expected.get(&u64::from(report.id)) {
                        Some(&count) => report.masters == count,
                        None => report.masters == 0,
                    });
            if settled {
                return Ok(Vec::new());
            }
        }
        let numerator_free = matches!(self.options.order, ColumnOrder::LinesRankDots);
        // (dots, s) requests per class.
        let mut wanted: BTreeMap<u64, (bool, bool)> = BTreeMap::new();
        for master in masters {
            let bits = integral_bits(master);
            let (lines, dots, numerators) = box_coordinates(master);
            let on_dots = match self.boxes.get(&bits) {
                Some(region) => !region.contains(lines, dots + 1, numerators),
                None => true,
            };
            if on_dots || (numerator_free && numerators > 0) {
                wanted.entry(bits).or_default().0 = true;
            }
        }
        let expected = self.options.expected_counts.clone();
        for report in reports {
            let bits = u64::from(report.id);
            let limit = expected
                .as_ref()
                .and_then(|counts| counts.get(&bits).copied())
                .or(report.lp);
            if limit.is_some_and(|limit| report.masters > limit) {
                wanted.entry(bits).or_default().1 = true;
            }
        }
        if self.options.master_check != MasterCheckMode::Report {
            for master in &check.extra {
                wanted.entry(integral_bits(master)).or_default().1 = true;
            }
        }
        // Drop classes that cannot grow any more, then keep the top level.
        wanted.retain(|bits, _| self.growth.get(bits).map_or(0, |&(d, s)| d.max(s)) < max_growth);
        let Some(level) = wanted.keys().map(|bits| bits.count_ones()).max() else {
            return Ok(Vec::new());
        };
        // Growth monitor (progress only): masters at their own dot limit and
        // flagged sectors by number of lines.
        if self.progress.is_some() {
            let mut by_lines: BTreeMap<u32, usize> = BTreeMap::new();
            for bits in wanted.keys() {
                *by_lines.entry(bits.count_ones()).or_default() += 1;
            }
            let at_limit = masters
                .iter()
                .filter(|master| {
                    let (lines, dots, numerators) = box_coordinates(*master);
                    self.boxes
                        .get(&integral_bits(master))
                        .is_none_or(|region| !region.contains(lines, dots + 1, numerators))
                })
                .count();
            self.note(|| {
                format!("growth monitor: {at_limit} masters at their own dot limit; flagged sectors by lines {by_lines:?}")
            });
        }
        // Grow the top flagged level only by default; lower levels follow in
        // later rounds. grow_all_levels (opt-in) raises every flagged level
        // at once; with inheritance each grown level passes its box down to
        // its whole subsector cone. growth_no_inherit grows every flagged
        // sector in its own box only.
        if !self.options.grow_all_levels && !self.options.growth_no_inherit {
            wanted.retain(|bits, _| bits.count_ones() == level);
        } else if let Some(budget) = self.options.growth_budget_seeds {
            // Top-down growth with a batch budget: the highest flagged levels
            // only, as many as keep all seeds of the rebuilt batch within it.
            let mut levels: Vec<u32> = wanted
                .iter()
                .filter(|(_, (dots, s))| *dots || *s)
                .map(|(bits, _)| bits.count_ones())
                .collect();
            levels.sort_unstable_by(|a, b| b.cmp(a));
            levels.dedup();
            let base = self.growth.clone();
            let mut lowest_kept = None;
            let mut top_total = None;
            for &lowest in &levels {
                let mut trial = base.clone();
                for (&bits, &(dots, s)) in &wanted {
                    if bits.count_ones() >= lowest {
                        let entry = trial.entry(bits).or_insert((0, 0));
                        entry.0 += u8::from(dots);
                        entry.1 += u8::from(s);
                    }
                }
                self.growth = trial;
                let planned = self.planned_new_seeds();
                self.growth = base.clone();
                let total = self.seeds.len() + planned?;
                top_total.get_or_insert(total);
                self.note(|| {
                    format!("growth budget: levels >= {lowest}: {total} seeds (budget {budget})")
                });
                if total > budget {
                    break;
                }
                lowest_kept = Some(lowest);
            }
            let Some(lowest) = lowest_kept else {
                return Err(SolverError::Limit {
                    kind: LimitKind::Rows,
                    estimate: top_total.unwrap_or(0) as u64,
                    cap: budget as u64,
                });
            };
            wanted.retain(|bits, _| bits.count_ones() >= lowest);
        }
        let raise_s = wanted
            .iter()
            .filter(|(bits, (_, s))| bits.count_ones() == level && *s)
            .count();
        let classes_at_level = self
            .visited
            .iter()
            .filter(|bits| bits.count_ones() == level)
            .count();
        let mut grown = BTreeSet::new();
        if let Some(l) = self.truncate
            && raise_s >= 2
            && 2 * raise_s >= classes_at_level
            && self.truncate_steps < max_growth
        {
            // Lower `l` far enough that the cap of this level rises by
            // one: below `max(1, t - l + 1) = 1` a step of one may not
            // change the level at all.
            let cap = 1.max(level as i16 - l + 1);
            self.truncate = Some((l - 1).min(level as i16 - cap));
            self.truncate_steps += 1;
            for entry in wanted.values_mut() {
                entry.1 = false;
            }
            grown.extend(
                self.visited
                    .iter()
                    .copied()
                    .filter(|bits| bits.count_ones() <= level),
            );
        }
        for (bits, (dots, s)) in wanted {
            if !dots && !s {
                continue;
            }
            let entry = self.growth.entry(bits).or_insert((0, 0));
            if dots {
                entry.0 += 1;
            }
            if s {
                entry.1 += 1;
            }
            grown.insert(bits);
        }
        Ok(grown.into_iter().collect())
    }
}
