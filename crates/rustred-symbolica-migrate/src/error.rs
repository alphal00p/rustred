//! Typed refusals. The converter never guesses: every input it cannot map
//! exactly onto format 11 is refused with one of these variants.

use std::fmt;

/// A refusal of the converter. Offsets count bytes from the start of the unit
/// the variant names (an atom payload, a state export, a section or a file).
#[derive(Debug)]
pub enum Error {
    /// The input ended inside a value.
    Truncated { what: &'static str, offset: usize },
    /// A magic number does not identify the expected container.
    BadMagic { what: &'static str },
    /// A Symbolica state export with a version other than 6.
    UnsupportedStateVersion { found: u16 },
    /// An atom record with a storage format other than 1.
    UnsupportedAtomFormat { found: u8 },
    /// An atom node type the format-1 layout does not define.
    UnknownAtomNode { tag: u8, offset: usize },
    /// A coefficient tag the format-1 layout does not define.
    UnknownCoefficient { tag: u8, offset: usize },
    /// Structurally invalid bytes (lengths, counts, widths, tags).
    Malformed { what: String, offset: usize },
    /// Well-framed bytes Symbolica 394f6e16d never writes (for example a
    /// non-reduced rational); refused rather than reinterpreted.
    NonCanonical { what: String, offset: usize },
    /// A floating-point component that cannot be converted exactly.
    Float { what: String },
    /// A RustRed container, kind or section this converter does not handle.
    UnsupportedContainer { what: String },
    /// Bytes after a complete value where none may follow.
    TrailingBytes { what: &'static str, count: usize },
    /// Nesting deeper than the converter's bound.
    TooDeep { what: &'static str },
    /// A file-system failure.
    Io { path: String, source: std::io::Error },
    /// A JSON manifest that cannot be read or edited exactly.
    Json { what: String },
    /// A library directory that does not match its `library.json`.
    Library { what: String },
    /// A saved application that does not match its `application.json`, or
    /// that cannot be rewritten in place.
    Application { what: String },
    /// An error inside the named file.
    File { path: String, source: Box<Error> },
    /// The converter's own output failed its format-11 self-check (a bug).
    SelfCheck { what: String },
}

/// Result of every converter operation.
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(crate) fn malformed(what: impl Into<String>, offset: usize) -> Self {
        Error::Malformed {
            what: what.into(),
            offset,
        }
    }

    pub(crate) fn noncanonical(what: impl Into<String>, offset: usize) -> Self {
        Error::NonCanonical {
            what: what.into(),
            offset,
        }
    }

    pub(crate) fn io(path: impl Into<String>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }

    /// Attach the file the error occurred in.
    pub fn in_file(self, path: impl Into<String>) -> Self {
        match self {
            Error::File { .. } | Error::Io { .. } => self,
            other => Error::File {
                path: path.into(),
                source: Box::new(other),
            },
        }
    }

    /// A short stable name of the variant, for reports.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::Truncated { .. } => "truncated",
            Error::BadMagic { .. } => "bad-magic",
            Error::UnsupportedStateVersion { .. } => "unsupported-state-version",
            Error::UnsupportedAtomFormat { .. } => "unsupported-atom-format",
            Error::UnknownAtomNode { .. } => "unknown-atom-node",
            Error::UnknownCoefficient { .. } => "unknown-coefficient",
            Error::Malformed { .. } => "malformed",
            Error::NonCanonical { .. } => "noncanonical",
            Error::Float { .. } => "float",
            Error::UnsupportedContainer { .. } => "unsupported-container",
            Error::TrailingBytes { .. } => "trailing-bytes",
            Error::TooDeep { .. } => "too-deep",
            Error::Io { .. } => "io",
            Error::Json { .. } => "json",
            Error::Library { .. } => "library",
            Error::Application { .. } => "application",
            Error::File { source, .. } => source.kind(),
            Error::SelfCheck { .. } => "self-check",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Truncated { what, offset } => write!(f, "truncated {what} at byte {offset}"),
            Error::BadMagic { what } => write!(f, "not a {what} (wrong magic)"),
            Error::UnsupportedStateVersion { found } => write!(
                f,
                "Symbolica state export version {found}; this converter reads version 6 only{}",
                if matches!(found, 10 | 11) {
                    " (the input is already in a format Symbolica b79ed1e55 imports)"
                } else {
                    ""
                }
            ),
            Error::UnsupportedAtomFormat { found } => write!(
                f,
                "atom storage format {found}; this converter reads format 1 (Symbolica save format 6) only"
            ),
            Error::UnknownAtomNode { tag, offset } => {
                write!(f, "unknown atom node tag {tag:#04x} at byte {offset}")
            }
            Error::UnknownCoefficient { tag, offset } => {
                write!(f, "unknown coefficient tag {tag:#04x} at byte {offset}")
            }
            Error::Malformed { what, offset } => write!(f, "malformed input at byte {offset}: {what}"),
            Error::NonCanonical { what, offset } => write!(
                f,
                "noncanonical input at byte {offset} (never written by Symbolica 394f6e16d): {what}"
            ),
            Error::Float { what } => write!(f, "floating-point coefficient: {what}"),
            Error::UnsupportedContainer { what } => write!(f, "unsupported container: {what}"),
            Error::TrailingBytes { what, count } => {
                write!(f, "{count} trailing byte(s) after {what}")
            }
            Error::TooDeep { what } => write!(f, "{what} nested too deeply"),
            Error::Io { path, source } => write!(f, "{path}: {source}"),
            Error::Json { what } => write!(f, "JSON: {what}"),
            Error::Library { what } => write!(f, "library: {what}"),
            Error::Application { what } => write!(f, "saved application: {what}"),
            Error::File { path, source } => write!(f, "{path}: {source}"),
            Error::SelfCheck { what } => {
                write!(f, "internal error, converted bytes fail the format-11 check: {what}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            Error::File { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}
