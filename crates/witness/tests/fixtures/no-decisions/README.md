# Modules with and without decisions

`verdicts/triangle` and `verdicts/state_guard`, each compiled with two compilers:
rustc 1.98.1 keeps the branches of the decision, rustc 1.99.1 turns it into arithmetic (#268).

Rebuild, from `verdicts/<name>`, with `<rustc>` as 1.98.1 or 1.99.1:

    rustup run <rustc> rustc --edition 2024 --crate-type cdylib --crate-name verdict_<name> \
      --target wasm32-unknown-unknown -C opt-level=1 -C debuginfo=2 -C codegen-units=1 \
      -C panic=abort --remap-path-prefix "$PWD=verdicts/<name>" \
      -o ../../crates/witness/tests/fixtures/no-decisions/<name>-rustc-<rustc>.wasm src/lib.rs
