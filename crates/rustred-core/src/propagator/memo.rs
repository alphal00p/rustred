//! A memo of a pure, fallible preparation that does not keep an
//! interruption.

use std::sync::{Mutex, OnceLock};

use super::error::PError;

/// The result of a pure, fallible preparation of the library (a route, an
/// orbit, an owner program, the engine), computed on first use. A value and
/// a lasting error are kept. An error raised by a Symbolica resource limit
/// (an elapsed or RSS budget, a cancelled request: a property of the request
/// that ran the preparation, not of the library, [`PError::is_interruption`])
/// is returned without being kept, so that a later request prepares again
/// instead of refusing with the interrupted request's error. Concurrent first
/// uses wait for one preparation, as with [`OnceLock::get_or_init`].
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

    /// The kept result, or `prepare`'s: kept unless it is an interruption.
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
            Err(error) if error.is_interruption() => Err(error),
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
}
