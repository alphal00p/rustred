//! The environment switches added with batch 2, checked once per process: a
//! value that the reader of the switch would not understand is REFUSED (every
//! ordered request fails at its start with a message naming the variable, and
//! the CLIs refuse it before any work, see
//! `ModularCommon::check_replay_environment`), as a malformed
//! `RUSTRED_REPLAY_MEMORY_GB` is, instead of quietly meaning another setting
//! (e.g. `RUSTRED_ORDERED_JOURNAL_WINDOW_BYTES=1G` meant "no bound", and
//! `RUSTRED_P_ROUTE_STAGED=no` meant "staged").
//!
//! - `RUSTRED_ORDERED_JOURNAL_WINDOW_BYTES`: a number of bytes (0 = no bound).
//! - `RUSTRED_ORDERED_JOURNAL_CLOSURE_ORDER`: `ordered` or `steal`.
//! - `RUSTRED_REPLAY_PREFETCH`: a number of ops (0 = off).
//! - `RUSTRED_P_ROUTE_STAGED`: `0`, `off`, `false` (off) or `1`, `on`, `true`.
//!
//! memint1 (batch 4, review notes I-N5b, S-N1, L-N5): also the switches whose
//! readers turned an unknown value into their default:
//! - `RUSTRED_P_RELEASE_PROGRAMS_BY_PHASE`, `RUSTRED_P_RELEASE_MEMOS_BY_PHASE`,
//!   `RUSTRED_SHARED_VALUES_SPILL`, `RUSTRED_P_COMPACT_TERMS`: `0`, `off`,
//!   `false` or `1`, `on`, `true`; also `RUSTRED_P_RELEASE_MEMOS_BY_OWNER`
//!   (walk1, batch-5 WK-1b) and `RUSTRED_P_RELEASE_KERNEL_MEMOS` (batch 5:
//!   a misspelt off value counted as unset, so the process default decided).
//! - `RUSTRED_P_SORTED_MERGE`: `0`, `off`, `false` (pairs), `map`, or `1`,
//!   `on`, `true` (sorted, the default); surrounding spaces allowed.
//! - `RUSTRED_ORDERED_JOURNAL_WINDOW`: a number of keys (0 = the default).
//! - `RUSTRED_REPLAY_SIMD`: `off`, `0`, `scalar`, `mont`, `avx2`, `avx512`
//!   (a kernel the CPU lacks still falls back to the detection).
//! - `RUSTRED_SAMPLED_KNOWN_DENOMINATOR` (S1): empty, `0`, `1` or `mutate`;
//!   refused here, at the request's start, not only when the replay starts.
//! - `RUSTRED_P_CACHE_BUDGET_GB` (batch 5): a number of decimal GB >= 0,
//!   `off`, `none` or `auto` (surrounding spaces allowed, empty = unset); a
//!   malformed value (e.g. `16G`) ran with no budget after a warning.
//!
//! reg480 (BETA's six-loop corner buckets: refused here before GammaLoop
//! admits them at its sink): two more switches whose readers took a malformed
//! value for off:
//! - `RUSTRED_DICTIONARY_SPILL_BYTES`: a number of bytes (`0` spills every
//!   dictionary entry with heap bytes), `off` or `false`; surrounding spaces
//!   allowed. Checked by the dictionary's own parser
//!   (`modular::entries::parse_spill_threshold`), so check and reader agree.
//! - `RUSTRED_P_CACHE_REPORT`: `0`, `off`, `false` or `1`, `on`, `true`.
//!
//! replay-io-simd-u32 (2026-12-13; every one off by default, surrounding
//! spaces allowed):
//! - `RUSTRED_REPLAY_SHARED_STREAM`, `RUSTRED_RESUME_WINDOW_CACHE`,
//!   `RUSTRED_REPLAY_HUGEPAGE`, `RUSTRED_ORDERED_MODULAR_STATS_DIGEST` (on
//!   by default): `0`, `off`, `false` or `1`, `on`, `true`.
//! - `RUSTRED_REPLAY_OPS_IO`: `mmap` (the default), `dontneed` or `stream`.
//! - `RUSTRED_REPLAY_U32`: empty, `0`, `off`, `first`, `all` or `mutate`.
//! - `RUSTRED_RESUME_VERIFY_THREADS`, `RUSTRED_REPLAY_BLOCK_OPS`: a number
//!   >= 1; `RUSTRED_REPLAY_RING_BLOCKS`: a number >= 2.
//!
//! replay-recon-opt (both off by default):
//! - `RUSTRED_LIFT_EARLY_VERIFY` (T2, every modular lift): empty, `0`, `1`,
//!   `2` or `mutate`.
//! - `RUSTRED_SAMPLED_FREEZE_COEFFS` (T3, the sampled replay): empty, `0`,
//!   `1` or `mutate`; `1` and `mutate` need S1
//!   (`RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1` or `mutate`), else refused.
//!
//! sym-c140553d-recon (off by default):
//! - `RUSTRED_SAMPLED_FACTOR_REST` (Option B, the sampled replay): empty,
//!   `0`, `1` or `mutate`; `1` and `mutate` need T3 and S1
//!   (`RUSTRED_SAMPLED_FREEZE_COEFFS=1` or `mutate`, and
//!   `RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1` or `mutate`), else refused.
//!   sym-5a9c-b4b5: `1` and `mutate` also run B4 (frozen scalar
//!   denominators) and B5 (Taylor-shifted dense numerators); same values.
//!
//! A value that is not UTF-8 is refused for every checked switch. Unset is
//! always valid (the default).

use std::ffi::OsString;
use std::sync::OnceLock;

/// `Ok` when every checked switch is unset or valid (read once per process).
pub(crate) fn check() -> Result<(), String> {
    static CHECKED: OnceLock<Result<(), String>> = OnceLock::new();
    CHECKED
        .get_or_init(|| {
            check_utf8(|name| std::env::var_os(name))?;
            check_values(|name| std::env::var(name).ok())
        })
        .clone()
}

/// Every switch [`check`] reads.
const CHECKED_NAMES: [&str; 29] = [
    "RUSTRED_ORDERED_JOURNAL_WINDOW_BYTES",
    "RUSTRED_ORDERED_JOURNAL_CLOSURE_ORDER",
    "RUSTRED_REPLAY_PREFETCH",
    "RUSTRED_P_ROUTE_STAGED",
    "RUSTRED_P_RELEASE_PROGRAMS_BY_PHASE",
    "RUSTRED_P_RELEASE_MEMOS_BY_PHASE",
    "RUSTRED_P_RELEASE_MEMOS_BY_OWNER",
    "RUSTRED_P_RELEASE_KERNEL_MEMOS",
    "RUSTRED_SHARED_VALUES_SPILL",
    "RUSTRED_P_COMPACT_TERMS",
    "RUSTRED_P_SORTED_MERGE",
    "RUSTRED_ORDERED_JOURNAL_WINDOW",
    "RUSTRED_REPLAY_SIMD",
    "RUSTRED_SAMPLED_KNOWN_DENOMINATOR",
    "RUSTRED_P_CACHE_BUDGET_GB",
    "RUSTRED_DICTIONARY_SPILL_BYTES",
    "RUSTRED_P_CACHE_REPORT",
    "RUSTRED_REPLAY_SHARED_STREAM",
    "RUSTRED_RESUME_WINDOW_CACHE",
    "RUSTRED_REPLAY_OPS_IO",
    "RUSTRED_REPLAY_U32",
    "RUSTRED_RESUME_VERIFY_THREADS",
    "RUSTRED_REPLAY_BLOCK_OPS",
    "RUSTRED_REPLAY_RING_BLOCKS",
    "RUSTRED_REPLAY_HUGEPAGE",
    "RUSTRED_ORDERED_MODULAR_STATS_DIGEST",
    "RUSTRED_LIFT_EARLY_VERIFY",
    "RUSTRED_SAMPLED_FREEZE_COEFFS",
    "RUSTRED_SAMPLED_FACTOR_REST",
];

/// [`check`]: a checked switch whose value (`get`, `None`: unset) is not
/// UTF-8 is refused.
fn check_utf8(get: impl Fn(&str) -> Option<OsString>) -> Result<(), String> {
    for name in CHECKED_NAMES {
        if get(name).is_some_and(|value| value.to_str().is_none()) {
            return Err(format!("{name} is not UTF-8"));
        }
    }
    Ok(())
}

/// `0`, `off`, `false`, `1`, `on`, `true`.
fn on_off(text: &str) -> bool {
    matches!(text, "0" | "off" | "false" | "1" | "on" | "true")
}

/// [`check`] of the values `get` returns (`None`: unset).
fn check_values(get: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    if let Some(text) = get("RUSTRED_ORDERED_JOURNAL_WINDOW_BYTES")
        && text.trim().parse::<u64>().is_err()
    {
        return Err(format!(
            "RUSTRED_ORDERED_JOURNAL_WINDOW_BYTES={text:?} is not a number of bytes (a non-negative integer, e.g. \
             1073741824; 0 = no bound)"
        ));
    }
    if let Some(text) = get("RUSTRED_ORDERED_JOURNAL_CLOSURE_ORDER")
        && !matches!(text.as_str(), "ordered" | "steal")
    {
        return Err(format!(
            "RUSTRED_ORDERED_JOURNAL_CLOSURE_ORDER={text:?} is neither \"ordered\" nor \"steal\""
        ));
    }
    if let Some(text) = get("RUSTRED_REPLAY_PREFETCH")
        && text.parse::<usize>().is_err()
    {
        return Err(format!(
            "RUSTRED_REPLAY_PREFETCH={text:?} is not a number of ops (a non-negative integer, 0 = off)"
        ));
    }
    if let Some(text) = get("RUSTRED_P_ROUTE_STAGED")
        && !matches!(text.as_str(), "0" | "off" | "false" | "1" | "on" | "true")
    {
        return Err(format!(
            "RUSTRED_P_ROUTE_STAGED={text:?} is not one of 0, off, false (the one-step transport) or 1, on, true \
             (the staged Route, the default)"
        ));
    }
    for name in [
        "RUSTRED_P_RELEASE_PROGRAMS_BY_PHASE",
        "RUSTRED_P_RELEASE_MEMOS_BY_PHASE",
        "RUSTRED_P_RELEASE_MEMOS_BY_OWNER",
        "RUSTRED_P_RELEASE_KERNEL_MEMOS",
        "RUSTRED_SHARED_VALUES_SPILL",
        "RUSTRED_P_COMPACT_TERMS",
        "RUSTRED_P_CACHE_REPORT",
    ] {
        if let Some(text) = get(name)
            && !on_off(&text)
        {
            return Err(format!(
                "{name}={text:?} is not one of 0, off, false, 1, on, true"
            ));
        }
    }
    if let Some(text) = get("RUSTRED_P_SORTED_MERGE")
        && !(on_off(text.trim()) || text.trim() == "map")
    {
        return Err(format!(
            "RUSTRED_P_SORTED_MERGE={text:?} is not one of 0, off, false (pairs), map, 1, on, true (sorted)"
        ));
    }
    if let Some(text) = get("RUSTRED_ORDERED_JOURNAL_WINDOW")
        && text.trim().parse::<usize>().is_err()
    {
        return Err(format!(
            "RUSTRED_ORDERED_JOURNAL_WINDOW={text:?} is not a number of keys (a non-negative integer; 0 = the default)"
        ));
    }
    if let Some(text) = get("RUSTRED_REPLAY_SIMD")
        && !matches!(
            text.as_str(),
            "off" | "0" | "scalar" | "mont" | "avx2" | "avx512"
        )
    {
        return Err(format!(
            "RUSTRED_REPLAY_SIMD={text:?} is not one of off, 0, scalar, mont, avx2, avx512"
        ));
    }
    if let Some(text) = get("RUSTRED_SAMPLED_KNOWN_DENOMINATOR")
        && !matches!(text.as_str(), "" | "0" | "1" | "mutate")
    {
        return Err(format!(
            "RUSTRED_SAMPLED_KNOWN_DENOMINATOR={text:?}: expected 0, 1 or mutate"
        ));
    }
    if let Some(text) = get("RUSTRED_LIFT_EARLY_VERIFY")
        && !matches!(text.as_str(), "" | "0" | "1" | "2" | "mutate")
    {
        return Err(format!(
            "RUSTRED_LIFT_EARLY_VERIFY={text:?}: expected 0, 1, 2 or mutate"
        ));
    }
    if let Some(text) = get("RUSTRED_SAMPLED_FREEZE_COEFFS") {
        if !matches!(text.as_str(), "" | "0" | "1" | "mutate") {
            return Err(format!(
                "RUSTRED_SAMPLED_FREEZE_COEFFS={text:?}: expected 0, 1 or mutate"
            ));
        }
        let known = get("RUSTRED_SAMPLED_KNOWN_DENOMINATOR");
        if matches!(text.as_str(), "1" | "mutate")
            && !matches!(known.as_deref(), Some("1" | "mutate"))
        {
            return Err(format!(
                "RUSTRED_SAMPLED_FREEZE_COEFFS={text:?} needs RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1: frozen \
                 numerator coefficients are used only with a kept denominator (S1)"
            ));
        }
    }
    if let Some(text) = get("RUSTRED_SAMPLED_FACTOR_REST") {
        if !matches!(text.as_str(), "" | "0" | "1" | "mutate") {
            return Err(format!(
                "RUSTRED_SAMPLED_FACTOR_REST={text:?}: expected 0, 1 or mutate"
            ));
        }
        let on = |name: &str| matches!(get(name).as_deref(), Some("1" | "mutate"));
        if matches!(text.as_str(), "1" | "mutate")
            && !(on("RUSTRED_SAMPLED_FREEZE_COEFFS") && on("RUSTRED_SAMPLED_KNOWN_DENOMINATOR"))
        {
            return Err(format!(
                "RUSTRED_SAMPLED_FACTOR_REST={text:?} needs RUSTRED_SAMPLED_FREEZE_COEFFS=1 and \
                 RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1: learned denominator factors extend the lifted \
                 non-split parts (T3c) and the kept denominators (S1)"
            ));
        }
    }
    if let Some(text) = get("RUSTRED_P_CACHE_BUDGET_GB")
        && !crate::propagator::cache_budget::budget_text_is_valid(&text)
    {
        return Err(format!(
            "RUSTRED_P_CACHE_BUDGET_GB={text:?} is not a number of decimal GB >= 0 (e.g. 16), off, none or auto"
        ));
    }
    if let Some(text) = get("RUSTRED_DICTIONARY_SPILL_BYTES") {
        super::modular::parse_spill_threshold(&text)?;
    }
    for name in [
        "RUSTRED_REPLAY_SHARED_STREAM",
        "RUSTRED_RESUME_WINDOW_CACHE",
        "RUSTRED_REPLAY_HUGEPAGE",
        "RUSTRED_ORDERED_MODULAR_STATS_DIGEST",
    ] {
        if let Some(text) = get(name)
            && !on_off(text.trim())
        {
            return Err(format!(
                "{name}={text:?} is not one of 0, off, false, 1, on, true"
            ));
        }
    }
    if let Some(text) = get("RUSTRED_REPLAY_OPS_IO")
        && !matches!(text.trim(), "mmap" | "dontneed" | "stream")
    {
        return Err(format!(
            "RUSTRED_REPLAY_OPS_IO={text:?} is not one of mmap, dontneed, stream"
        ));
    }
    if let Some(text) = get("RUSTRED_REPLAY_U32")
        && !matches!(text.trim(), "" | "0" | "off" | "first" | "all" | "mutate")
    {
        return Err(format!(
            "RUSTRED_REPLAY_U32={text:?} is not one of 0, off, first, all, mutate"
        ));
    }
    for (name, least) in [
        ("RUSTRED_RESUME_VERIFY_THREADS", 1),
        ("RUSTRED_REPLAY_BLOCK_OPS", 1),
        ("RUSTRED_REPLAY_RING_BLOCKS", 2),
    ] {
        if let Some(text) = get(name)
            && text.trim().parse::<usize>().map_or(true, |n| n < least)
        {
            return Err(format!("{name}={text:?} is not a number >= {least}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{CHECKED_NAMES, check_utf8, check_values};

    fn with(pairs: &[(&str, &str)]) -> Result<(), String> {
        check_values(|name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn unset_and_valid_switch_values_are_accepted() {
        assert_eq!(with(&[]), Ok(()));
        assert_eq!(
            with(&[
                ("RUSTRED_ORDERED_JOURNAL_WINDOW_BYTES", " 1073741824 "),
                ("RUSTRED_ORDERED_JOURNAL_CLOSURE_ORDER", "steal"),
                ("RUSTRED_REPLAY_PREFETCH", "0"),
                ("RUSTRED_P_ROUTE_STAGED", "off"),
            ]),
            Ok(())
        );
        for staged in ["0", "off", "false", "1", "on", "true"] {
            assert_eq!(
                with(&[("RUSTRED_P_ROUTE_STAGED", staged)]),
                Ok(()),
                "{staged}"
            );
        }
        for (name, value) in [
            ("RUSTRED_P_RELEASE_PROGRAMS_BY_PHASE", "1"),
            ("RUSTRED_P_RELEASE_MEMOS_BY_PHASE", "0"),
            ("RUSTRED_P_RELEASE_MEMOS_BY_OWNER", "off"),
            ("RUSTRED_P_RELEASE_KERNEL_MEMOS", "0"),
            ("RUSTRED_P_RELEASE_KERNEL_MEMOS", "on"),
            ("RUSTRED_SHARED_VALUES_SPILL", "off"),
            ("RUSTRED_P_COMPACT_TERMS", "true"),
            ("RUSTRED_P_SORTED_MERGE", " map "),
            ("RUSTRED_P_SORTED_MERGE", "off"),
            ("RUSTRED_ORDERED_JOURNAL_WINDOW", "4096"),
            ("RUSTRED_ORDERED_JOURNAL_WINDOW", "0"),
            ("RUSTRED_REPLAY_SIMD", "avx2"),
            ("RUSTRED_REPLAY_SIMD", "off"),
            ("RUSTRED_SAMPLED_KNOWN_DENOMINATOR", "mutate"),
            ("RUSTRED_SAMPLED_KNOWN_DENOMINATOR", ""),
            ("RUSTRED_P_CACHE_BUDGET_GB", "16"),
            ("RUSTRED_P_CACHE_BUDGET_GB", " 0.5 "),
            ("RUSTRED_P_CACHE_BUDGET_GB", "0"),
            ("RUSTRED_P_CACHE_BUDGET_GB", "off"),
            ("RUSTRED_P_CACHE_BUDGET_GB", "None"),
            ("RUSTRED_P_CACHE_BUDGET_GB", "auto"),
            ("RUSTRED_P_CACHE_BUDGET_GB", ""),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", "0"),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", "256"),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", " 1024 "),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", "off"),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", "false"),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", " off "),
            ("RUSTRED_P_CACHE_REPORT", "0"),
            ("RUSTRED_P_CACHE_REPORT", "off"),
            ("RUSTRED_P_CACHE_REPORT", "false"),
            ("RUSTRED_P_CACHE_REPORT", "1"),
            ("RUSTRED_P_CACHE_REPORT", "on"),
            ("RUSTRED_P_CACHE_REPORT", "true"),
            ("RUSTRED_REPLAY_SHARED_STREAM", "1"),
            ("RUSTRED_REPLAY_SHARED_STREAM", " off "),
            ("RUSTRED_RESUME_WINDOW_CACHE", "on"),
            ("RUSTRED_RESUME_WINDOW_CACHE", "0"),
            ("RUSTRED_REPLAY_OPS_IO", "mmap"),
            ("RUSTRED_REPLAY_OPS_IO", "dontneed"),
            ("RUSTRED_REPLAY_OPS_IO", " stream "),
            ("RUSTRED_REPLAY_U32", ""),
            ("RUSTRED_REPLAY_U32", "off"),
            ("RUSTRED_REPLAY_U32", "first"),
            ("RUSTRED_REPLAY_U32", "all"),
            ("RUSTRED_REPLAY_U32", "mutate"),
            ("RUSTRED_RESUME_VERIFY_THREADS", "16"),
            ("RUSTRED_RESUME_VERIFY_THREADS", "1"),
            ("RUSTRED_REPLAY_BLOCK_OPS", "1048576"),
            ("RUSTRED_REPLAY_RING_BLOCKS", "2"),
            ("RUSTRED_REPLAY_HUGEPAGE", "1"),
            ("RUSTRED_REPLAY_HUGEPAGE", "off"),
            ("RUSTRED_ORDERED_MODULAR_STATS_DIGEST", "0"),
            ("RUSTRED_ORDERED_MODULAR_STATS_DIGEST", " on "),
            ("RUSTRED_LIFT_EARLY_VERIFY", ""),
            ("RUSTRED_LIFT_EARLY_VERIFY", "0"),
            ("RUSTRED_LIFT_EARLY_VERIFY", "1"),
            ("RUSTRED_LIFT_EARLY_VERIFY", "2"),
            ("RUSTRED_LIFT_EARLY_VERIFY", "mutate"),
            ("RUSTRED_SAMPLED_FREEZE_COEFFS", ""),
            ("RUSTRED_SAMPLED_FREEZE_COEFFS", "0"),
            ("RUSTRED_SAMPLED_FACTOR_REST", ""),
            ("RUSTRED_SAMPLED_FACTOR_REST", "0"),
        ] {
            assert_eq!(with(&[(name, value)]), Ok(()), "{name}={value:?}");
        }
        // sym-c140553d-recon Option B: learned factors with T3 and S1.
        for rest in ["1", "mutate"] {
            for freeze in ["1", "mutate"] {
                for known in ["1", "mutate"] {
                    assert_eq!(
                        with(&[
                            ("RUSTRED_SAMPLED_FACTOR_REST", rest),
                            ("RUSTRED_SAMPLED_FREEZE_COEFFS", freeze),
                            ("RUSTRED_SAMPLED_KNOWN_DENOMINATOR", known),
                        ]),
                        Ok(()),
                        "{rest} {freeze} {known}"
                    );
                }
            }
        }
        // replay-recon-opt T3: a freeze with S1.
        for freeze in ["1", "mutate"] {
            for known in ["1", "mutate"] {
                assert_eq!(
                    with(&[
                        ("RUSTRED_SAMPLED_FREEZE_COEFFS", freeze),
                        ("RUSTRED_SAMPLED_KNOWN_DENOMINATOR", known),
                    ]),
                    Ok(()),
                    "{freeze} {known}"
                );
            }
        }
    }

    /// reg480: a value that is not UTF-8 is refused for every checked switch,
    /// the two added here included.
    #[test]
    fn a_switch_value_that_is_not_utf8_is_refused_naming_the_variable() {
        use std::os::unix::ffi::OsStringExt;
        assert_eq!(check_utf8(|_| None), Ok(()));
        assert_eq!(check_utf8(|_| Some("off".into())), Ok(()));
        for name in ["RUSTRED_DICTIONARY_SPILL_BYTES", "RUSTRED_P_CACHE_REPORT"] {
            assert!(CHECKED_NAMES.contains(&name), "{name}");
        }
        for name in CHECKED_NAMES {
            let refused = check_utf8(|key| {
                (key == name).then(|| std::ffi::OsString::from_vec(vec![b'1', 0xff]))
            })
            .unwrap_err();
            assert_eq!(refused, format!("{name} is not UTF-8"));
        }
    }

    #[test]
    fn a_malformed_switch_value_is_refused_naming_the_variable() {
        for (name, value) in [
            ("RUSTRED_ORDERED_JOURNAL_WINDOW_BYTES", "1G"),
            ("RUSTRED_ORDERED_JOURNAL_WINDOW_BYTES", ""),
            ("RUSTRED_ORDERED_JOURNAL_CLOSURE_ORDER", "greatest"),
            ("RUSTRED_REPLAY_PREFETCH", "eight"),
            ("RUSTRED_REPLAY_PREFETCH", "-1"),
            ("RUSTRED_P_ROUTE_STAGED", "no"),
            ("RUSTRED_P_ROUTE_STAGED", "OFF"),
            ("RUSTRED_P_ROUTE_STAGED", ""),
            ("RUSTRED_P_RELEASE_PROGRAMS_BY_PHASE", "no"),
            ("RUSTRED_P_RELEASE_MEMOS_BY_PHASE", "OFF"),
            ("RUSTRED_P_RELEASE_MEMOS_BY_PHASE", ""),
            ("RUSTRED_P_RELEASE_MEMOS_BY_OWNER", "no"),
            ("RUSTRED_P_RELEASE_KERNEL_MEMOS", "of"),
            ("RUSTRED_P_RELEASE_KERNEL_MEMOS", "yes"),
            ("RUSTRED_SHARED_VALUES_SPILL", "disk"),
            ("RUSTRED_P_COMPACT_TERMS", "yes"),
            ("RUSTRED_P_SORTED_MERGE", "pairs"),
            ("RUSTRED_ORDERED_JOURNAL_WINDOW", "4k"),
            ("RUSTRED_REPLAY_SIMD", "on"),
            ("RUSTRED_SAMPLED_KNOWN_DENOMINATOR", "yes"),
            ("RUSTRED_P_CACHE_BUDGET_GB", "16G"),
            ("RUSTRED_P_CACHE_BUDGET_GB", "-1"),
            ("RUSTRED_P_CACHE_BUDGET_GB", "inf"),
            ("RUSTRED_P_CACHE_BUDGET_GB", "NaN"),
            ("RUSTRED_P_CACHE_BUDGET_GB", "unbounded"),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", ""),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", "1K"),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", "1G"),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", "-1"),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", "on"),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", "yes"),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", "OFF"),
            ("RUSTRED_DICTIONARY_SPILL_BYTES", "none"),
            ("RUSTRED_P_CACHE_REPORT", ""),
            ("RUSTRED_P_CACHE_REPORT", "yes"),
            ("RUSTRED_P_CACHE_REPORT", "2"),
            ("RUSTRED_P_CACHE_REPORT", "ON"),
            ("RUSTRED_P_CACHE_REPORT", " 1 "),
            ("RUSTRED_REPLAY_SHARED_STREAM", "yes"),
            ("RUSTRED_RESUME_WINDOW_CACHE", ""),
            ("RUSTRED_REPLAY_OPS_IO", "madvise"),
            ("RUSTRED_REPLAY_OPS_IO", ""),
            ("RUSTRED_REPLAY_U32", "1"),
            ("RUSTRED_REPLAY_U32", "u32"),
            ("RUSTRED_RESUME_VERIFY_THREADS", "0"),
            ("RUSTRED_RESUME_VERIFY_THREADS", "auto"),
            ("RUSTRED_REPLAY_BLOCK_OPS", "1M"),
            ("RUSTRED_REPLAY_RING_BLOCKS", "1"),
            ("RUSTRED_REPLAY_HUGEPAGE", "huge"),
            ("RUSTRED_ORDERED_MODULAR_STATS_DIGEST", "skip"),
            ("RUSTRED_LIFT_EARLY_VERIFY", "on"),
            ("RUSTRED_LIFT_EARLY_VERIFY", "3"),
            ("RUSTRED_LIFT_EARLY_VERIFY", " 1"),
            ("RUSTRED_SAMPLED_FREEZE_COEFFS", "on"),
            ("RUSTRED_SAMPLED_FREEZE_COEFFS", "2"),
            // a freeze without S1
            ("RUSTRED_SAMPLED_FREEZE_COEFFS", "1"),
            ("RUSTRED_SAMPLED_FREEZE_COEFFS", "mutate"),
            ("RUSTRED_SAMPLED_FACTOR_REST", "on"),
            ("RUSTRED_SAMPLED_FACTOR_REST", "2"),
            ("RUSTRED_SAMPLED_FACTOR_REST", " 1"),
            // learned factors without T3 and S1
            ("RUSTRED_SAMPLED_FACTOR_REST", "1"),
            ("RUSTRED_SAMPLED_FACTOR_REST", "mutate"),
        ] {
            let refused = with(&[(name, value)]).unwrap_err();
            assert!(refused.starts_with(name), "{name}={value:?}: {refused}");
        }
        let refused = with(&[
            ("RUSTRED_SAMPLED_FREEZE_COEFFS", "1"),
            ("RUSTRED_SAMPLED_KNOWN_DENOMINATOR", "0"),
        ])
        .unwrap_err();
        assert!(refused.contains("needs RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1"), "{refused}");
        // Option B: refused without T3 (with S1 or not); without S1 the
        // freeze itself is refused first.
        for (freeze, known) in [("0", "1"), ("0", "0"), ("", "mutate")] {
            let refused = with(&[
                ("RUSTRED_SAMPLED_FACTOR_REST", "1"),
                ("RUSTRED_SAMPLED_FREEZE_COEFFS", freeze),
                ("RUSTRED_SAMPLED_KNOWN_DENOMINATOR", known),
            ])
            .unwrap_err();
            assert!(
                refused.starts_with(
                    "RUSTRED_SAMPLED_FACTOR_REST=\"1\" needs RUSTRED_SAMPLED_FREEZE_COEFFS=1"
                ),
                "{freeze} {known}: {refused}"
            );
        }
        let refused = with(&[
            ("RUSTRED_SAMPLED_FACTOR_REST", "1"),
            ("RUSTRED_SAMPLED_KNOWN_DENOMINATOR", "1"),
        ])
        .unwrap_err();
        assert!(
            refused.starts_with("RUSTRED_SAMPLED_FACTOR_REST"),
            "{refused}"
        );
        assert!(
            with(&[
                ("RUSTRED_SAMPLED_FACTOR_REST", "1"),
                ("RUSTRED_SAMPLED_FREEZE_COEFFS", "1"),
                ("RUSTRED_SAMPLED_KNOWN_DENOMINATOR", "0"),
            ])
            .is_err()
        );
    }
}
