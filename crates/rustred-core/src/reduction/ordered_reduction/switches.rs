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
//! Unset is always valid (the default).

use std::sync::OnceLock;

/// `Ok` when every checked switch is unset or valid (read once per process).
pub(crate) fn check() -> Result<(), String> {
    static CHECKED: OnceLock<Result<(), String>> = OnceLock::new();
    CHECKED
        .get_or_init(|| check_values(|name| std::env::var(name).ok()))
        .clone()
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
        ] {
            let refused = with(&[(name, value)]).unwrap_err();
            assert!(refused.starts_with(name), "{name}={value:?}: {refused}");
        }
    }
}
