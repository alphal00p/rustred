//! A memo of a pure, fallible preparation that does not keep an
//! interruption.

use std::sync::{Mutex, OnceLock};

use super::error::PError;

/// Whether `error` cut a preparation off for a reason of the request that ran
/// it, not of the library: a Symbolica resource limit among its causes
/// ([`PError::is_interruption`]), or any error returned while the budget of
/// the calling thread is exhausted (a cancelled request, a deadline, an RSS
/// budget). Several preparations turn their cause into text on the way (the
/// IBP rows of a scheme, for instance), which keeps no resource-limit error.
pub(crate) fn cut_off(error: &PError) -> bool {
    error.is_interruption() || symbolica::utils::resources::checkpoint().is_err()
}

/// The result of a pure, fallible preparation of the library (a route, an
/// orbit, an owner program, the engine), computed on first use. A value and
/// a lasting error are kept. An error that is a property of the request that
/// ran the preparation, not of the library ([`cut_off`]: a Symbolica resource
/// limit, an elapsed or RSS budget or a cancelled request) is returned
/// without being kept, so that a later request prepares again instead of
/// refusing with the interrupted request's error. Concurrent first uses wait
/// for one preparation, as with [`OnceLock::get_or_init`].
pub(crate) struct Memo<T> {
    cell: OnceLock<Result<T, PError>>,
    preparing: Mutex<()>,
}

impl<T> Memo<T> {
    pub(crate) const fn new() -> Self {
        Self {
            cell: OnceLock::new(),
            preparing: Mutex::new(()),
        }
    }

    /// A memo holding `result` from the start.
    pub(crate) fn from(result: Result<T, PError>) -> Self {
        Self {
            cell: OnceLock::from(result),
            preparing: Mutex::new(()),
        }
    }

    pub(crate) fn get(&self) -> Option<&Result<T, PError>> {
        self.cell.get()
    }

    pub(crate) fn get_mut(&mut self) -> Option<&mut Result<T, PError>> {
        self.cell.get_mut()
    }

    pub(crate) fn take(&mut self) -> Option<Result<T, PError>> {
        self.cell.take()
    }

    /// The kept result, or `prepare`'s: kept unless it is [`cut_off`].
    pub(crate) fn get_or_init(
        &self,
        prepare: impl FnOnce() -> Result<T, PError>,
    ) -> Result<&T, PError> {
        if let Some(kept) = self.cell.get() {
            return kept.as_ref().map_err(Clone::clone);
        }
        let _turn = self
            .preparing
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(kept) = self.cell.get() {
            return kept.as_ref().map_err(Clone::clone);
        }
        match prepare() {
            Err(error) if cut_off(&error) => Err(error),
            result => self
                .cell
                .get_or_init(|| result)
                .as_ref()
                .map_err(Clone::clone),
        }
    }
}

impl<T> Default for Memo<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Memo<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("Memo")
            .field(&self.cell.get())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reduction::ReductionError;
    use symbolica::utils::resources::{ResourceBudget, ResourceLimits};

    /// The error of an exhausted Symbolica budget, as a preparation cut off
    /// by a cancellation or a deadline raises it.
    fn interruption() -> PError {
        let budget = ResourceBudget::new(ResourceLimits {
            max_process_rss_bytes: None,
            max_elapsed: Some(std::time::Duration::ZERO),
        });
        let limit = budget
            .run(|| {
                std::thread::sleep(std::time::Duration::from_millis(2));
                symbolica::utils::resources::checkpoint()
            })
            .expect_err("an exhausted budget");
        PError::Engine(ReductionError::from(limit))
    }

    #[test]
    fn an_interruption_is_not_kept_a_value_and_a_lasting_error_are() {
        assert!(interruption().is_interruption());
        let memo = Memo::<u32>::new();
        assert!(memo.get_or_init(|| Err(interruption())).is_err());
        assert!(memo.get().is_none(), "the interruption must not be kept");
        assert_eq!(memo.get_or_init(|| Ok(7)), Ok(&7));
        assert_eq!(memo.get_or_init(|| Ok(8)), Ok(&7));

        let lasting = PError::MalformedLibrary("a broken table".to_owned());
        assert!(!lasting.is_interruption());
        let memo = Memo::<u32>::new();
        assert_eq!(
            memo.get_or_init(|| Err(lasting.clone())),
            Err(lasting.clone())
        );
        assert_eq!(memo.get_or_init(|| Ok(1)), Err(lasting));
    }

    /// Exhausted budgets: a deadline that has passed, and a cancelled request
    /// (a monitor that answers "request cancelled", as a caller cancels).
    fn exhausted_budgets() -> [ResourceBudget; 2] {
        [
            ResourceBudget::new(ResourceLimits {
                max_process_rss_bytes: None,
                max_elapsed: Some(std::time::Duration::ZERO),
            }),
            ResourceBudget::with_memory_monitor(
                ResourceLimits {
                    max_process_rss_bytes: Some(u64::MAX),
                    max_elapsed: None,
                },
                || Err("request cancelled".to_owned()),
            ),
        ]
    }

    /// An error whose resource-limit cause was turned into text on the way
    /// (as the IBP rows of a scheme do) is not kept while the caller's budget
    /// is exhausted; a value prepared under it is.
    #[test]
    fn an_error_under_an_exhausted_budget_is_not_kept() {
        let text = PError::Generation(
            "the IBP rows of presentation 1: cannot enforce process RSS budget: request cancelled"
                .to_owned(),
        );
        assert!(!text.is_interruption());
        for exhausted in exhausted_budgets() {
            let memo = Memo::<u32>::new();
            let cut = exhausted.run(|| {
                std::thread::sleep(std::time::Duration::from_millis(2));
                memo.get_or_init(|| Err(text.clone())).copied()
            });
            assert_eq!(cut, Err(text.clone()));
            assert!(
                memo.get().is_none(),
                "an error under an exhausted budget must not be kept"
            );
            assert_eq!(memo.get_or_init(|| Ok(3)), Ok(&3));

            let memo = Memo::<u32>::new();
            let kept = exhausted.run(|| memo.get_or_init(|| Ok(5)).copied());
            assert_eq!(kept, Ok(5));
            assert_eq!(memo.get_or_init(|| Ok(6)), Ok(&5));
        }
        // Outside a budget the same error is lasting.
        let memo = Memo::<u32>::new();
        assert_eq!(memo.get_or_init(|| Err(text.clone())), Err(text.clone()));
        assert_eq!(memo.get_or_init(|| Ok(4)), Err(text));
    }
}
