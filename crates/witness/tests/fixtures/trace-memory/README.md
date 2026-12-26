`three.wasm` is `three.rs`, built with rustc 1.99.1:

    rustc -O -g --edition 2024 --target wasm32-unknown-unknown --crate-type cdylib three.rs

(plus `--remap-path-prefix`, so that no local path is in it). One decision, `(a && b) || c`, and
every condition stays a branch. The argument's lowest three bits are a, b and c.
`many(l, k, m, j, f)` calls the decision k times with l, j times with m and once with f.

`raw.wasm` is `raw.rs`, built the same way. Its conditions are integers other than 0 and 1.

`turned.wasm` is `turned.rs`, built like `three.wasm`; also remap the path of the Rust sources. Its
last comparison is turned round by the compiler (#358).

`abort.wasm` is `abort.rs`, built the same way. Its functions can end the program in the middle of a call.

`option.wasm` is `option.rs` and `other.wasm` is `other.rs`, built with rustc 1.99.1: `rustc --edition 2021 --crate-type cdylib --target
wasm32-unknown-unknown -C opt-level=2 -g --remap-path-prefix=$PWD=. option.rs -o option.wasm`.
For `other.rs` and `returns.rs` also remap the path of the Rust sources; `returns.rs` needs edition 2024.

`raw-v0.46.4.wasm` and its manifest: `witness instrument raw.wasm -o raw-v0.46.4.wasm` with the released v0.46.4.

`thrown.wasm`, `borrowed.wasm` and `hidden.wasm` come from the `.wat` files of the same name, with
`wasm-tools parse -g <name>.wat -o <name>.wasm`.
