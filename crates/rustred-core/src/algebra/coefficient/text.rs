//! Text of exact values for files, digests and texts that are parsed again.

use symbolica::domains::SelfRing;
use symbolica::printer::legacy::{PrintOptions, PrintState};

/// The text of an exact value, the same wherever standard output goes.
///
/// `Display` of Symbolica's polynomials and rational functions is meant for a
/// reader: when standard output is a terminal it writes `d²` for `d^2`, and the
/// parser reads `d²` as another symbol. Everything that is stored, hashed,
/// compared or parsed again therefore uses this text.
///
/// It leaves out the modulus of coefficients in a prime field, which `Display`
/// writes, so use it for integer and rational coefficients.
pub trait PlainText {
    fn plain_text(&self) -> String;
}

impl<T: SelfRing> PlainText for T {
    fn plain_text(&self) -> String {
        PrintOptions::file_no_namespace().format_value(self, PrintState::new())
    }
}
