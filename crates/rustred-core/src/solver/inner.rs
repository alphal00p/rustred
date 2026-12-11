//! Caller-provided concurrency for independent items inside one exact lift.
//!
//! RustRed's exact lifts run on the caller's thread. A caller that can run
//! work on other threads, for example idle workers of its own pool, installs
//! an [`InnerMap`] for the duration of a call with [`with_inner_map`]. A lift
//! then offers items that are independent of each other, such as the weights
//! and the rebuilt rows of the several targets of one trace.
//!
//! Every item returns its value by index ([`map_inner`]), and a lift
//! combines them in index order, so a result never depends on which thread ran an item or when.
//! Without an installed map, the items run in order on the calling thread.
//! Items run with no map installed, on whichever thread runs them, so they
//! never offer items of their own.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Mutex;

/// Runs independent items for a lift on the caller's threads.
pub trait InnerMap: Sync {
    /// Call `job(index)` exactly once for every `index < len`, possibly
    /// concurrently and in any order, and return after every call returned.
    /// `job` does not unwind.
    fn run(&self, len: usize, job: &(dyn Fn(usize) + Sync));
}

type Installed = *const (dyn InnerMap + 'static);

thread_local! {
    static INSTALLED: Cell<Option<Installed>> = const { Cell::new(None) };
}

/// Restores the previously installed map, also when unwinding.
struct Restore(Option<Installed>);

impl Drop for Restore {
    fn drop(&mut self) {
        INSTALLED.with(|installed| installed.set(self.0));
    }
}

fn install(map: Option<Installed>) -> Restore {
    Restore(INSTALLED.with(|installed| installed.replace(map)))
}

/// Run `f` on this thread with `map` installed: lifts that `f` runs on this
/// thread may run their independent items through `map`.
pub fn with_inner_map<R>(map: &dyn InnerMap, f: impl FnOnce() -> R) -> R {
    let map: *const (dyn InnerMap + '_) = map;
    // SAFETY: only the lifetime is erased. The pointer is dereferenced only
    // by `map_inner` on this thread while `f` runs: `_restore` removes it on
    // every exit path before `map`'s borrow ends.
    let map = unsafe { std::mem::transmute::<*const (dyn InnerMap + '_), Installed>(map) };
    let _restore = install(Some(map));
    f()
}

/// Whether a map is installed on this thread (tests).
#[cfg(test)]
pub(crate) fn installed() -> bool {
    INSTALLED.with(|installed| installed.get().is_some())
}

/// `f` over `0..len`, results in index order. With a map installed on this
/// thread the items may run concurrently on other threads; without one they
/// run in order here. No item sees an installed map. A panic in an item
/// resumes here after every item has finished; with several, the one of
/// the lowest index.
pub fn map_inner<T: Send>(len: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    map_inner_if(true, len, f)
}

/// [`map_inner`], offering the items only if `offer` holds: work too small
/// to repay sharing runs in order here, with the same results.
pub(crate) fn map_inner_if<T: Send>(
    offer: bool,
    len: usize,
    f: impl Fn(usize) -> T + Sync,
) -> Vec<T> {
    let Some(map) = INSTALLED.with(Cell::get).filter(|_| offer && len > 1) else {
        let _restore = install(None);
        return (0..len).map(f).collect();
    };
    let slots: Vec<Mutex<Option<std::thread::Result<T>>>> =
        (0..len).map(|_| Mutex::new(None)).collect();
    let job = |index: usize| {
        let outcome = {
            let _restore = install(None);
            catch_unwind(AssertUnwindSafe(|| f(index)))
        };
        *slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
    };
    {
        // SAFETY: installed by `with_inner_map` on this thread, whose `f`
        // is still running (this call is inside it).
        let map = unsafe { &*map };
        let _restore = install(None);
        map.run(len, &job);
    }
    slots
        .into_iter()
        .map(|slot| {
            match slot
                .into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
            {
                Some(Ok(value)) => value,
                Some(Err(panic)) => resume_unwind(panic),
                None => panic!("an inner map returned before running every item"),
            }
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Runs the items on scoped threads in reverse order of index.
    pub(crate) struct Threads(pub(crate) usize);

    impl InnerMap for Threads {
        fn run(&self, len: usize, job: &(dyn Fn(usize) + Sync)) {
            let next = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                for _ in 0..self.0 {
                    scope.spawn(|| {
                        loop {
                            let claimed = next.fetch_add(1, Ordering::Relaxed);
                            if claimed >= len {
                                return;
                            }
                            job(len - 1 - claimed);
                        }
                    });
                }
            });
        }
    }

    #[test]
    fn items_keep_index_order_with_and_without_a_map() {
        let square = |index: usize| {
            assert!(!installed(), "items never see a map");
            index * index
        };
        let serial = map_inner(50, square);
        assert_eq!(serial, (0..50).map(|i| i * i).collect::<Vec<_>>());
        let threaded = with_inner_map(&Threads(4), || {
            assert!(installed());
            map_inner(50, square)
        });
        assert_eq!(threaded, serial);
        assert!(!installed(), "the map is removed after its call");
    }

    #[test]
    fn a_panic_resumes_after_every_item_and_names_the_lowest_index() {
        let finished = AtomicUsize::new(0);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            with_inner_map(&Threads(3), || {
                map_inner(20, |index| {
                    if index % 7 == 3 {
                        panic!("item {index}");
                    }
                    finished.fetch_add(1, Ordering::Relaxed);
                })
            })
        }));
        let panic = outcome.unwrap_err();
        assert_eq!(panic.downcast_ref::<String>().unwrap(), "item 3");
        assert_eq!(finished.load(Ordering::Relaxed), 20 - 3);
        assert!(!installed(), "unwinding removes the map");
    }
}
