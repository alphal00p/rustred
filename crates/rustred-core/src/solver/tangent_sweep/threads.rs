//! The threads of a computation.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Mutex};

use rayon::{ThreadBuilder, ThreadPoolBuilder};

use super::super::SolverError;

/// Run `work` with this number of threads:
///
/// - 0: in the caller's pool (the global one when the caller has none);
/// - 1: on the calling thread; no thread is spawned. (A caller that is itself a
///   thread of a pool runs the work in that pool: a thread belongs to one.)
/// - more: in a pool of its own.
pub(super) fn with_threads<T: Send>(
    threads: usize,
    work: impl FnOnce() -> Result<T, SolverError> + Send,
) -> Result<T, SolverError> {
    match threads {
        0 => work(),
        1 if rayon::current_thread_index().is_some() => work(),
        1 => on_this_thread(work)?,
        threads => ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .map_err(pool_error)?
            .install(work),
    }
}

fn pool_error(error: impl std::fmt::Display) -> SolverError {
    SolverError::InvalidInput(format!("thread pool: {error}"))
}

/// Run `work` in a pool whose only thread is the calling one, while it runs.
fn on_this_thread<T: Send>(work: impl FnOnce() -> T + Send) -> Result<T, SolverError> {
    let thread: Arc<Mutex<Option<ThreadBuilder>>> = Arc::new(Mutex::new(None));
    let kept = thread.clone();
    // The pool asks for its thread: the builder is kept and run below.
    let pool = ThreadPoolBuilder::new()
        .num_threads(1)
        .spawn_handler(move |builder| {
            *kept.lock().expect("thread") = Some(builder);
            Ok(())
        })
        .build()
        .map_err(pool_error)?;
    let builder = thread
        .lock()
        .expect("thread")
        .take()
        .ok_or_else(|| pool_error("the pool did not ask for its thread"))?;
    let result: Mutex<Option<Result<T, Box<dyn Any + Send>>>> = Mutex::new(None);
    {
        let pool = Arc::new(pool);
        let own = pool.clone();
        let result = &result;
        let job: Box<dyn FnOnce() + Send + '_> = Box::new(move || {
            let value = catch_unwind(AssertUnwindSafe(work));
            *result.lock().expect("result") = Some(value);
            // The last owner: the pool ends, and with it the loop of its thread.
            drop(own);
        });
        // SAFETY: the job is run and dropped by the loop of the pool's thread,
        // which runs below on this thread and returns only after the pool has
        // ended, that is after the job; what it borrows outlives this block.
        let job: Box<dyn FnOnce() + Send + 'static> = unsafe { std::mem::transmute(job) };
        pool.spawn(job);
        drop(pool);
        builder.run();
    }
    match result.into_inner().expect("result") {
        Some(Ok(value)) => Ok(value),
        Some(Err(panic)) => resume_unwind(panic),
        None => Err(pool_error("the work was not run")),
    }
}

#[cfg(test)]
mod tests {
    use rayon::prelude::*;

    use super::*;

    #[test]
    fn one_thread_is_the_calling_one() {
        let here = std::thread::current().id();
        for _ in 0..3 {
            let threads = with_threads(1, || {
                assert_eq!(rayon::current_num_threads(), 1);
                Ok((0..1000)
                    .into_par_iter()
                    .map(|k| {
                        let inner: usize = (0..k % 7).into_par_iter().sum();
                        (std::thread::current().id(), inner)
                    })
                    .collect::<Vec<_>>())
            })
            .unwrap();
            assert!(threads.iter().all(|(id, _)| *id == here));
            // The thread is free again afterwards.
            assert!(rayon::current_thread_index().is_none());
        }
        // An error and a panic come back; the thread stays usable.
        let error: Result<(), SolverError> =
            with_threads(1, || Err(SolverError::InvalidInput("no".into())));
        assert!(error.is_err());
        let panic = catch_unwind(|| with_threads(1, || -> Result<(), SolverError> { panic!("x") }));
        assert!(panic.is_err());
        assert_eq!(with_threads(1, || Ok(5)).unwrap(), 5);
        // Within a pool: its threads.
        let nested = with_threads(2, || with_threads(1, || Ok(rayon::current_num_threads())));
        assert_eq!(nested.unwrap(), 2);
    }
}
