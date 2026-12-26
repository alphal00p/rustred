//! Process layer of the child-job contract (child-job.md 3.4.1, 3.4.6, 3.11; rulings R-a, R-h): signal flag, fork
//! hooks for every helper the engine forks, and the helper registry every stop path kills and reaps.
//!
//! Everything here is async-signal-safe where it has to be: the handler only does two relaxed atomic stores; the
//! post-fork hook only calls `prctl`, `getppid`, `signal` and `_exit`.

use std::sync::atomic::{AtomicI32, AtomicU32, Ordering::Relaxed};

/// Number of SIGTERM / SIGINT / SIGHUP received since [`install_signals`].
static SIGNALS: AtomicU32 = AtomicU32::new(0);
/// The last of those signals.
static LAST_SIG: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: libc::c_int) {
    LAST_SIG.store(sig, Relaxed);
    SIGNALS.fetch_add(1, Relaxed);
}

/// Install the counting handlers for SIGTERM, SIGINT and SIGHUP (job mode only, first thing in `main`, before any
/// thread or fork). Legacy invocations never call it: their signal behaviour is unchanged.
pub fn install_signals() {
    for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only performs atomic stores (async-signal-safe); the struct is zeroed, then the
        // handler and an empty mask are set.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as *const () as usize;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(s, &sa, std::ptr::null_mut());
        }
    }
}

/// (signals received so far, last signal number).
pub fn signals() -> (u32, i32) {
    (SIGNALS.load(Relaxed), LAST_SIG.load(Relaxed))
}

/// The pid of this process.
pub fn pid() -> i32 {
    // SAFETY: getpid has no preconditions.
    unsafe { libc::getpid() }
}

/// Call in a forked helper IMMEDIATELY after `fork` returned 0, with the parent's pid read BEFORE the fork
/// (3.4.6): the helper dies with its parent (PR_SET_PDEATHSIG = SIGKILL, also on SIGKILL / OOM kill of the parent),
/// leaves at once if the parent is already gone (the race between fork and prctl), and in job mode ignores
/// SIGTERM / SIGINT / SIGHUP (a group signal must not kill it behind the parent's back; the parent kills its helpers
/// itself). Only async-signal-safe calls. In legacy mode only the first two (the escaping-helper fix, ruling R-h).
#[cfg(not(target_arch = "wasm32"))]
pub fn after_fork_child(parent: i32) {
    // SAFETY: prctl / getppid / signal / _exit are async-signal-safe and act on this process only.
    unsafe {
        #[cfg(target_os = "linux")]
        libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGKILL as libc::c_ulong,
            0,
            0,
            0,
        );
        if libc::getppid() != parent {
            libc::_exit(0);
        }
        if super::active() {
            for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::signal(s, libc::SIG_IGN);
            }
        }
    }
}

const SLOTS: usize = 32;
#[allow(clippy::declare_interior_mutable_const)]
const FREE: AtomicI32 = AtomicI32::new(0);
/// Live helpers (pids; 0 = free slot).
static HELPERS: [AtomicI32; SLOTS] = [FREE; SLOTS];
/// Largest `ru_maxrss` (KiB) of any helper reaped through [`kill_helpers`] or [`note_reaped`].
static HELPERS_PEAK_KB: AtomicI32 = AtomicI32::new(0);

/// Register a live helper (parent side, right after `fork`); false when the registry is full (the helper is then
/// still covered by PDEATHSIG and by the supervisor's group kill, and its owner reaps it alone).
pub fn register_helper(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    HELPERS
        .iter()
        .any(|s| s.compare_exchange(0, pid, Relaxed, Relaxed).is_ok())
}

/// Forget a helper; true when this call removed it (false: not registered, or [`kill_helpers`] took it first).
pub fn unregister_helper(pid: i32) -> bool {
    HELPERS
        .iter()
        .any(|s| s.compare_exchange(pid, 0, Relaxed, Relaxed).is_ok())
}

/// Whether the helper `pid` has ended, WITHOUT reaping it (`waitid` with WNOWAIT): an ended helper stays a zombie,
/// so its pid cannot be reused while it is still registered (audit-engjob m4). An error (e.g. the helper was reaped
/// by [`kill_helpers`]) counts as ended.
#[cfg(not(target_arch = "wasm32"))]
pub fn helper_ended(pid: i32) -> bool {
    // SAFETY: waitid fills the zeroed siginfo of our own child; no reaping (WNOWAIT).
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let r = libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        r != 0 || info.si_pid() == pid
    }
}

/// Reap an ended helper (see [`helper_ended`]) in the race-free order: unregister FIRST, then reap, so the watchdog's
/// [`kill_helpers`] can only signal a registered and therefore unreaped pid (audit-engjob m4). Returns the wait
/// status; None when [`kill_helpers`] took the helper first (it reaps it) or the wait failed.
pub fn reap_helper(pid: i32, registered: bool) -> Option<i32> {
    if registered && !unregister_helper(pid) {
        return None;
    }
    let mut status = 0;
    // SAFETY: plain waitpid on our own child.
    (unsafe { libc::waitpid(pid, &mut status, 0) } == pid).then_some(status)
}

/// SIGKILL and reap a live helper (a timeout), in the same race-free order as [`reap_helper`].
pub fn kill_reap_helper(pid: i32, registered: bool) {
    if registered && !unregister_helper(pid) {
        return;
    }
    // SAFETY: our own child, still unreaped (we hold it exclusively now).
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        let mut status = 0;
        libc::waitpid(pid, &mut status, 0);
    }
}

/// Live registered helpers.
pub fn live_helpers() -> Vec<i32> {
    HELPERS
        .iter()
        .map(|s| s.load(Relaxed))
        .filter(|&p| p > 0)
        .collect()
}

/// SIGKILL and reap every registered helper (every stop path of the job). Returns the helpers' peak RSS (KiB).
pub fn kill_helpers() -> u64 {
    for s in &HELPERS {
        let pid = s.swap(0, Relaxed);
        if pid > 0 {
            // SAFETY: plain syscalls on our own registered child.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                let mut status = 0;
                let mut ru: libc::rusage = std::mem::zeroed();
                if libc::wait4(pid, &mut status, 0, &mut ru) == pid {
                    HELPERS_PEAK_KB.fetch_max(
                        ru.ru_maxrss.clamp(0, i32::MAX as libc::c_long) as i32,
                        Relaxed,
                    );
                }
            }
        }
    }
    helpers_peak_kb()
}

/// Peak RSS (KiB) of the helpers reaped through this module.
pub fn helpers_peak_kb() -> u64 {
    HELPERS_PEAK_KB.load(Relaxed).max(0) as u64
}

/// Resident set size of a process in KiB (`/proc/<pid>/statm`; 0 = self).
pub fn rss_kb(pid: i32) -> u64 {
    let p = if pid == 0 {
        "/proc/self/statm".to_string()
    } else {
        format!("/proc/{pid}/statm")
    };
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_kb = if page > 0 { page as u64 / 1024 } else { 4 };
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| {
            s.split_whitespace()
                .nth(1)
                .and_then(|x| x.parse::<u64>().ok())
        })
        .map_or(0, |pages| pages * page_kb)
}

/// CPU seconds of this process (user + system).
pub fn cpu_seconds() -> f64 {
    // SAFETY: getrusage fills the zeroed struct.
    unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut ru) != 0 {
            return 0.0;
        }
        let t = |v: libc::timeval| v.tv_sec as f64 + v.tv_usec as f64 / 1e6;
        t(ru.ru_utime) + t(ru.ru_stime)
    }
}

/// End the process at once without running destructors (hard-safe stop: the main thread may hold locks or be
/// inside a write).
pub fn exit_now(code: i32) -> ! {
    // SAFETY: _exit never returns and touches no Rust state.
    unsafe { libc::_exit(code) }
}
