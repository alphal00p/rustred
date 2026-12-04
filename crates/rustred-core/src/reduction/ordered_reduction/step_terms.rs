//! The children of one step ([`super::OrderedStep::terms`]): exact
//! coefficients by key, in key order, no zero coefficient.
//!
//! Two forms with the same contents and the same order. `Sorted` keeps the
//! children as one vector sorted by key (strictly increasing), as the merge of
//! a whole child list produces them (`merge_all` in the propagator engine):
//! no tree is built for a step. `Map` is the B-tree. Which form new terms take
//! is fixed per process by `RUSTRED_P_SORTED_MERGE`:
//! - unset / `on`: the sorted vector;
//! - `map`: the B-tree, filled from the sorted merge (the form before the
//!   vector: the control of the vector);
//! - `off` / `0` / `false`: the B-tree, merged pair by pair (the control of
//!   the sorted merge).
//!
//! No result depends on the form: both iterate in key order, an insert
//! replaces an existing value, a collected list keeps the last value of a key.
use crate::algebra::Coefficient;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::btree_map;
use std::sync::OnceLock;

/// The form of new step terms (see the module documentation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TermsForm {
    /// The sorted vector (default).
    Sorted,
    /// The B-tree, from the sorted merge.
    Map,
    /// The B-tree, merged pair by pair.
    Pairs,
}

/// `RUSTRED_P_SORTED_MERGE` (read once).
pub(crate) fn terms_form() -> TermsForm {
    static FORM: OnceLock<TermsForm> = OnceLock::new();
    *FORM.get_or_init(|| {
        match std::env::var("RUSTRED_P_SORTED_MERGE")
            .as_deref()
            .map(str::trim)
        {
            Ok("0" | "off" | "false") => TermsForm::Pairs,
            Ok("map") => TermsForm::Map,
            _ => TermsForm::Sorted,
        }
    })
}

/// The children of one step, in key order (see the module documentation).
#[derive(Clone, Debug)]
pub(crate) enum StepTerms<K> {
    /// Strictly increasing keys.
    Sorted(Vec<(K, Coefficient)>),
    Map(BTreeMap<K, Coefficient>),
}

impl<K> Default for StepTerms<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K> StepTerms<K> {
    /// No children, in the process's form.
    pub(crate) fn new() -> Self {
        match terms_form() {
            TermsForm::Sorted => Self::Sorted(Vec::new()),
            TermsForm::Map | TermsForm::Pairs => Self::Map(BTreeMap::new()),
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Sorted(terms) => terms.len(),
            Self::Map(terms) => terms.len(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn iter(&self) -> Iter<'_, K> {
        match self {
            Self::Sorted(terms) => Iter::Sorted(terms.iter()),
            Self::Map(terms) => Iter::Map(terms.iter()),
        }
    }

    pub(crate) fn keys(
        &self,
    ) -> impl DoubleEndedIterator<Item = &K> + ExactSizeIterator + Clone + '_ {
        self.iter().map(|(key, _)| key)
    }

    pub(crate) fn values(
        &self,
    ) -> impl DoubleEndedIterator<Item = &Coefficient> + ExactSizeIterator + Clone + '_ {
        self.iter().map(|(_, value)| value)
    }

    pub(crate) fn values_mut(&mut self) -> ValuesMut<'_, K> {
        match self {
            Self::Sorted(terms) => ValuesMut::Sorted(terms.iter_mut()),
            Self::Map(terms) => ValuesMut::Map(terms.values_mut()),
        }
    }

    /// The vector of a merge: strictly increasing keys, no zero coefficient
    /// (checked in debug builds). In the B-tree forms it is collected.
    pub(crate) fn from_sorted_unique(terms: Vec<(K, Coefficient)>) -> Self
    where
        K: Ord,
    {
        debug_assert!(
            terms.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "step terms out of order"
        );
        match terms_form() {
            TermsForm::Sorted => Self::Sorted(terms),
            TermsForm::Map | TermsForm::Pairs => Self::Map(terms.into_iter().collect()),
        }
    }

    /// A B-tree in the process's form.
    pub(crate) fn from_map(terms: BTreeMap<K, Coefficient>) -> Self {
        match terms_form() {
            TermsForm::Sorted => Self::Sorted(terms.into_iter().collect()),
            TermsForm::Map | TermsForm::Pairs => Self::Map(terms),
        }
    }

    /// The children as a B-tree.
    pub(crate) fn into_map(self) -> BTreeMap<K, Coefficient>
    where
        K: Ord,
    {
        match self {
            Self::Sorted(terms) => terms.into_iter().collect(),
            Self::Map(terms) => terms,
        }
    }
}

impl<K: Ord> StepTerms<K> {
    /// Keep the children for which `keep` holds (in key order).
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&K, &mut Coefficient) -> bool) {
        match self {
            Self::Sorted(terms) => terms.retain_mut(|(key, value)| keep(key, value)),
            Self::Map(terms) => terms.retain(|key, value| keep(key, value)),
        }
    }

    fn position(terms: &[(K, Coefficient)], key: &K) -> Result<usize, usize> {
        terms.binary_search_by(|(probe, _)| probe.cmp(key))
    }

    pub(crate) fn get(&self, key: &K) -> Option<&Coefficient> {
        match self {
            Self::Sorted(terms) => Self::position(terms, key).ok().map(|at| &terms[at].1),
            Self::Map(terms) => terms.get(key),
        }
    }

    pub(crate) fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    /// Insert or replace (the replaced value is returned), as a B-tree does.
    pub(crate) fn insert(&mut self, key: K, value: Coefficient) -> Option<Coefficient> {
        match self {
            Self::Sorted(terms) => match Self::position(terms, &key) {
                Ok(at) => Some(std::mem::replace(&mut terms[at].1, value)),
                Err(at) => {
                    terms.insert(at, (key, value));
                    None
                }
            },
            Self::Map(terms) => terms.insert(key, value),
        }
    }

    pub(crate) fn remove(&mut self, key: &K) -> Option<Coefficient> {
        match self {
            Self::Sorted(terms) => Self::position(terms, key)
                .ok()
                .map(|at| terms.remove(at).1),
            Self::Map(terms) => terms.remove(key),
        }
    }

    /// Add `value` to `key` with `add`: a zero `value` changes nothing, a
    /// sum that cancels removes the key (the propagator's `merge`).
    pub(crate) fn merge_with<E>(
        &mut self,
        key: K,
        value: Coefficient,
        add: impl FnOnce(&Coefficient, &Coefficient) -> Result<Coefficient, E>,
    ) -> Result<(), E> {
        if value.is_zero() {
            return Ok(());
        }
        match self {
            Self::Sorted(terms) => match Self::position(terms, &key) {
                Ok(at) => {
                    let sum = add(&terms[at].1, &value)?;
                    if sum.is_zero() {
                        terms.remove(at);
                    } else {
                        terms[at].1 = sum;
                    }
                }
                Err(at) => terms.insert(at, (key, value)),
            },
            Self::Map(terms) => match terms.entry(key) {
                btree_map::Entry::Vacant(entry) => {
                    entry.insert(value);
                }
                btree_map::Entry::Occupied(mut entry) => {
                    let sum = add(entry.get(), &value)?;
                    if sum.is_zero() {
                        entry.remove();
                    } else {
                        entry.insert(sum);
                    }
                }
            },
        }
        Ok(())
    }
}

/// A collected list keeps the last value of a key, as a B-tree's does.
impl<K: Ord> FromIterator<(K, Coefficient)> for StepTerms<K> {
    fn from_iter<I: IntoIterator<Item = (K, Coefficient)>>(iter: I) -> Self {
        match terms_form() {
            TermsForm::Sorted => {
                let mut terms: Vec<(K, Coefficient)> = iter.into_iter().collect();
                if terms.windows(2).all(|pair| pair[0].0 < pair[1].0) {
                    return Self::Sorted(terms);
                }
                // Stable: equal keys keep their order; the last one stays.
                terms.sort_by(|a, b| a.0.cmp(&b.0));
                let mut unique: Vec<(K, Coefficient)> = Vec::with_capacity(terms.len());
                for (key, value) in terms {
                    match unique.last_mut() {
                        Some(last) if last.0.cmp(&key) == Ordering::Equal => *last = (key, value),
                        _ => unique.push((key, value)),
                    }
                }
                Self::Sorted(unique)
            }
            TermsForm::Map | TermsForm::Pairs => Self::Map(iter.into_iter().collect()),
        }
    }
}

impl<K: Ord> Extend<(K, Coefficient)> for StepTerms<K> {
    fn extend<I: IntoIterator<Item = (K, Coefficient)>>(&mut self, iter: I) {
        for (key, value) in iter {
            self.insert(key, value);
        }
    }
}

impl<K> From<BTreeMap<K, Coefficient>> for StepTerms<K> {
    fn from(terms: BTreeMap<K, Coefficient>) -> Self {
        Self::from_map(terms)
    }
}

/// Same children with the same coefficients, whatever the forms.
impl<K: PartialEq> PartialEq for StepTerms<K> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<K: Eq> Eq for StepTerms<K> {}

/// The children by reference, in key order.
pub(crate) enum Iter<'a, K> {
    Sorted(std::slice::Iter<'a, (K, Coefficient)>),
    Map(btree_map::Iter<'a, K, Coefficient>),
}

impl<K> Clone for Iter<'_, K> {
    fn clone(&self) -> Self {
        match self {
            Self::Sorted(iter) => Self::Sorted(iter.clone()),
            Self::Map(iter) => Self::Map(iter.clone()),
        }
    }
}

impl<'a, K> Iterator for Iter<'a, K> {
    type Item = (&'a K, &'a Coefficient);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Sorted(iter) => iter.next().map(|(key, value)| (key, value)),
            Self::Map(iter) => iter.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Sorted(iter) => iter.size_hint(),
            Self::Map(iter) => iter.size_hint(),
        }
    }
}

impl<K> DoubleEndedIterator for Iter<'_, K> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            Self::Sorted(iter) => iter.next_back().map(|(key, value)| (key, value)),
            Self::Map(iter) => iter.next_back(),
        }
    }
}

impl<K> ExactSizeIterator for Iter<'_, K> {}

/// The coefficients, mutable, in key order.
pub(crate) enum ValuesMut<'a, K> {
    Sorted(std::slice::IterMut<'a, (K, Coefficient)>),
    Map(btree_map::ValuesMut<'a, K, Coefficient>),
}

impl<'a, K> Iterator for ValuesMut<'a, K> {
    type Item = &'a mut Coefficient;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Sorted(iter) => iter.next().map(|(_, value)| value),
            Self::Map(iter) => iter.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Sorted(iter) => iter.size_hint(),
            Self::Map(iter) => iter.size_hint(),
        }
    }
}

impl<K> DoubleEndedIterator for ValuesMut<'_, K> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            Self::Sorted(iter) => iter.next_back().map(|(_, value)| value),
            Self::Map(iter) => iter.next_back(),
        }
    }
}

impl<K> ExactSizeIterator for ValuesMut<'_, K> {}

/// The children by value, in key order.
pub(crate) enum IntoIter<K> {
    Sorted(std::vec::IntoIter<(K, Coefficient)>),
    Map(btree_map::IntoIter<K, Coefficient>),
}

impl<K> Iterator for IntoIter<K> {
    type Item = (K, Coefficient);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Sorted(iter) => iter.next(),
            Self::Map(iter) => iter.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Sorted(iter) => iter.size_hint(),
            Self::Map(iter) => iter.size_hint(),
        }
    }
}

impl<K> DoubleEndedIterator for IntoIter<K> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            Self::Sorted(iter) => iter.next_back(),
            Self::Map(iter) => iter.next_back(),
        }
    }
}

impl<K> ExactSizeIterator for IntoIter<K> {}

impl<K> IntoIterator for StepTerms<K> {
    type Item = (K, Coefficient);
    type IntoIter = IntoIter<K>;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            Self::Sorted(terms) => IntoIter::Sorted(terms.into_iter()),
            Self::Map(terms) => IntoIter::Map(terms.into_iter()),
        }
    }
}

impl<'a, K> IntoIterator for &'a StepTerms<K> {
    type Item = (&'a K, &'a Coefficient);
    type IntoIter = Iter<'a, K>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::algebra::CoefficientContext;

    fn context() -> CoefficientContext {
        CoefficientContext::new(["d"])
    }

    fn forms(
        context: &CoefficientContext,
        pairs: &[(u32, i64)],
    ) -> (StepTerms<u32>, StepTerms<u32>) {
        let items = || pairs.iter().map(|&(key, value)| (key, context.integer(value)));
        let map: BTreeMap<u32, Coefficient> = items().collect();
        let mut sorted: Vec<(u32, Coefficient)> = Vec::new();
        for (key, value) in items() {
            match sorted.binary_search_by(|(probe, _)| probe.cmp(&key)) {
                Ok(at) => sorted[at].1 = value,
                Err(at) => sorted.insert(at, (key, value)),
            }
        }
        (StepTerms::Sorted(sorted), StepTerms::Map(map))
    }

    /// Both forms hold the same children in the same order and answer the
    /// map operations the walk uses alike.
    #[test]
    fn the_sorted_form_behaves_as_the_map() {
        let context = context();
        let (mut sorted, mut map) = forms(&context, &[(5, 1), (2, -3), (9, 4), (2, 7), (7, 2)]);
        assert_eq!(sorted, map);
        assert_eq!(sorted.keys().copied().collect::<Vec<_>>(), vec![2, 5, 7, 9]);
        assert_eq!(sorted.get(&2), map.get(&2));
        assert_eq!(sorted.get(&2), Some(&context.integer(7)));
        assert!(sorted.contains_key(&9) && !sorted.contains_key(&3));
        assert_eq!(sorted.insert(3, context.integer(8)), map.insert(3, context.integer(8)));
        assert_eq!(sorted.insert(5, context.integer(6)), map.insert(5, context.integer(6)));
        assert_eq!(sorted, map);
        assert_eq!(sorted.remove(&7), map.remove(&7));
        assert_eq!(sorted.remove(&7), None);
        assert_eq!(sorted, map);
        sorted.retain(|key, _| key % 3 != 0);
        map.retain(|key, _| key % 3 != 0);
        assert_eq!(sorted, map);
        for value in sorted.values_mut().chain(map.values_mut()) {
            *value = context.integer(1);
        }
        assert_eq!(sorted, map);
        assert_eq!(
            sorted.clone().into_iter().rev().collect::<Vec<_>>(),
            map.clone().into_iter().rev().collect::<Vec<_>>()
        );
        assert_eq!(sorted.into_map(), map.into_map());
    }

    /// The propagator's merge: a zero changes nothing, a cancelling sum
    /// removes the key, in both forms.
    #[test]
    fn merging_sums_and_cancels_in_both_forms() {
        let context = context();
        let add = |a: &Coefficient, b: &Coefficient| -> Result<Coefficient, ()> {
            context.try_add(a, b, Default::default()).map_err(|_| ())
        };
        let (mut sorted, mut map) = forms(&context, &[(4, 2), (1, 5)]);
        for (key, value) in [(4, -2), (6, 3), (1, 1), (8, 0), (6, -1)] {
            sorted.merge_with(key, context.integer(value), add).unwrap();
            map.merge_with(key, context.integer(value), add).unwrap();
        }
        assert_eq!(sorted, map);
        assert_eq!(
            sorted.iter().map(|(key, value)| (*key, value.clone())).collect::<Vec<_>>(),
            vec![(1, context.integer(6)), (6, context.integer(2))]
        );
    }

    /// A collected list is sorted and keeps the last value of a key.
    #[test]
    fn collecting_keeps_the_last_value_of_a_key() {
        let context = context();
        let pairs = [(3u32, 1i64), (1, 2), (3, 5), (2, 4)];
        let collected: StepTerms<u32> =
            pairs.iter().map(|&(key, value)| (key, context.integer(value))).collect();
        let map: BTreeMap<u32, Coefficient> =
            pairs.iter().map(|&(key, value)| (key, context.integer(value))).collect();
        assert_eq!(collected.get(&3), Some(&context.integer(5)));
        assert_eq!(collected.into_map(), map);
    }
}
