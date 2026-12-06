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
//! A value that is not UTF-8 is refused for every checked switch. Unset is
//! always valid (the default).

use std::sync::OnceLock;

/// `Ok` when every checked switch is unset or valid (read once per process).
pub(crate) fn check() -> Result<(), String> {
    static CHECKED: OnceLock<Result<(), String>> = OnceLock::new();
    CHECKED
        .get_or_init(|| {
            for name in CHECKED_NAMES {
                if std::env::var_os(name).is_some() && std::env::var(name).is_err() {
                    return Err(format!("{name} is not UTF-8"));
                }
            }
            check_values(|name| std::env::var(name).ok())
        })
        .clone()
}

/// Every switch [`check`] reads.
const CHECKED_NAMES: [&str; 15] = [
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
];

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
    if let Some(text) = get("RUSTRED_P_CACHE_BUDGET_GB")
        && !crate::propagator::cache_budget::budget_text_is_valid(&text)
    {
        return Err(format!(
            "RUSTRED_P_CACHE_BUDGET_GB={text:?} is not a number of decimal GB >= 0 (e.g. 16), off, none or auto"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check_values;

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
        ] {
            assert_eq!(with(&[(name, value)]), Ok(()), "{name}={value:?}");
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
        ] {
            let refused = with(&[(name, value)]).unwrap_err();
            assert!(refused.starts_with(name), "{name}={value:?}: {refused}");
        }
    }
}
