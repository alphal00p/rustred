# Save-format-6 fixtures

Every `*.export` and `stream_*.bin` file here was written by Symbolica
394f6e16d, the fork that RustRed de81d0359 pins: `EXPORT_FORMAT_VERSION = 6`,
atom storage format 1. `expected.json` records what that Symbolica computed for
each case:

- the canonical string and display string;
- an exact evaluation: every variable replaced by a distinct rational, then expanded;
- exact float values and precisions;
- symbol attributes, tags, aliases and user data.

`tests/cross_version.rs` converts the files and imports them with the
Symbolica this workspace links (community b79ed1e55, save format 11). It then
compares the results with these records.

`generator/` is the program that wrote the fixtures (`fmt6-fixturegen`). Its
`Cargo.toml` points at a checkout of the 394f6e16d fork. To regenerate:

```
cargo run --release -- <output-dir>
```

Run it with that checkout's `numerica` and `graphica` patched in, as the
manifest shows, and copy the output here.

Cases (113 `Atom::export` cases and 6 other streams):

- **Integers.** Values across every packed width and the inline range −15..=15, plus 2^63, −2^64, 2^100 and −10^50.
- **Rationals.** Small and large, including i64::MAX/2 and 2^70/3.
- **Exact complex numbers**, complex and directed infinities, and indeterminate.
- **Finite-field elements**: mod 17, mod 2^61−1, zero, and one inside a product.
- **Floats** at precisions 10, 53, 64, 80, 100, 200, 300 and 1000: zero, tiny, huge, ±inf, NaN, and complex numbers with zero imaginary parts of the same or a different precision.
- **Rational polynomials** over symbol, function and power variables.
- **Symbols** with every attribute (symmetric, antisymmetric, cyclesymmetric, linear, flat, scalar, real, integer, positive), wildcards, tags, aliases, and user data (map, list, atom, serialized bytes).
- **Built-in functions and constants.**
- **Powers** with the inline exponents ±1, 2, ±15 and ±16, rational, symbolic, float, big and nested exponents.
- **Products and sums**: 300 and 7000 terms, a 300-argument function, and 1500-level nesting.
- **Streams**: a three-term export, zero terms, a state followed by records, records alone, a bincode `Atom`, and the full `State::export` of the session.
