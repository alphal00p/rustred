use symbolica::poly::factor::Factorize;

use super::super::{CoefficientContext, PlainText};

/// Files, digests and the parser rely on this exact text, in a terminal too.
#[test]
fn plain_text_is_fixed_and_parses_back() {
    let context = CoefficientContext::new(["d", "m2"]);
    for (input, expected) in [
        ("0", "0"),
        ("-7", "-7"),
        ("3/2", "3/2"),
        ("d^2-4", "-4+d^2"),
        ("(d^12*m2-1)/(3*m2^2)", "(-1+d^12*m2)/(3*m2^2)"),
    ] {
        let value = context.coefficient_fixture(input);
        assert_eq!(value.plain_text(), expected);
        assert_eq!(context.coefficient_fixture(&value.plain_text()), value);
    }
    let square = context.coefficient_fixture("(d-4)^2").numerator;
    assert_eq!(square.plain_text(), "16-8*d+d^2");
    assert_eq!(square.factor()[0].0.plain_text(), "-4+d");
}
