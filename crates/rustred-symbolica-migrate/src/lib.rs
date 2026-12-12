//! Symbolica save format 6 -> save format 11, without Symbolica.
//!
//! Symbolica 394f6e16d (the fork RustRed pinned) exports states as version 6
//! with atoms in storage format 1; community b79ed1e55 exports version 11
//! with atom storage format 6 and imports versions 10 and 11 (atom formats 5
//! and 6) only. This crate converts the bytes directly: it links no Symbolica
//! at all, old or new, and refuses (with a typed [`Error`]) anything it
//! cannot map exactly.
//!
//! What changes between the formats (all else is byte-identical):
//! - the state header version, 6 -> 11 ([`state`]);
//! - inside every atom record ([`atom`]): the record's format byte 1 -> 6,
//!   inline headers for integers in -15..=15, the compact-power flag,
//!   binary instead of hexadecimal-text floats ([`float`]), narrowest
//!   container headers, and composites marked for renormalization as
//!   Symbolica's own format-5 import does.
//!
//! On top, [`rustred`] converts RustRed's containers (family files, binary
//! programs, coefficient and value tables, gzip; [`maps`] the terminal maps
//! of saved applications), [`saved_app`] whole saved applications (chunked
//! payloads, `application.json`, `selection.json`, route add-on) and
//! [`library`] whole
//! p-library packages and release directories, updating `library.json` and
//! `manifest.json` in place ([`json_edit`]).

pub mod atom;
mod cursor;
pub mod error;
pub mod float;
pub mod json_edit;
pub mod library;
pub mod maps;
pub mod packed;
pub mod rustred;
pub mod saved_app;
pub mod sha256;
pub mod state;
pub mod stream;

pub use atom::{Context, Stats};
pub use error::{Error, Result};
pub use stream::{BlobKind, convert_blob};
