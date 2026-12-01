//! The reading of a rule record's `domain_bounds` is one source that exists twice: in this crate
//! (`src/node/bounds_rule.rs`) and in the proof crate (`rustred-proof/src/bounds_rule.rs`). Each crate has to build
//! from its own directory, so neither can include the other's file; this test keeps the two copies equal.

use std::path::Path;

#[test]
fn bounds_rule_copies_are_identical() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let own = here.join("src/node/bounds_rule.rs");
    let sibling = here.join("../rustred-proof/src/bounds_rule.rs");
    let own_text = std::fs::read(&own).expect("this crate's copy of bounds_rule.rs");
    // Outside the workspace (this crate vendored on its own) there is no sibling to compare with.
    let Ok(sibling_text) = std::fs::read(&sibling) else {
        eprintln!("bounds_rule_copy: no sibling crate next to this one, nothing to compare");
        return;
    };
    assert!(
        own_text == sibling_text,
        "src/node/bounds_rule.rs differs from rustred-proof/src/bounds_rule.rs: the two copies must be changed together"
    );
}
