# witness — 10-minute quickstart

This is what I wish I had on hand when I tried `witness` for the
first time. It assumes macOS arm64 and a working Rust toolchain
with `wasm32-unknown-unknown` installed.

## Two things to get right before you start

**1. Pick the right wasm target.** The wasi target landscape moves
fast and witness's "smoothest path today" is not its "best long-term
choice." For Rust:

| Target | When to use | Catches |
|---|---|---|
| `wasm32-wasip1` | **Smoothest path today** — witness consumes the core module directly with no unbundle step. The legacy target everyone has installed; preview 1 is locked in |
| `wasm32-wasip2` | Modern stable wasi (Component Model). **The direction.** Produces a *component*, not a core module — as of **v0.28** `witness instrument` **auto-unbundles** the embedded core module for leaf/computational functions (the common MC/DC case), so no manual step is needed. Syscall-heavy code whose core imports the Component-Model ABI still routes to `wasm32-wasip1` (witness says so clearly) |
| `wasm32-wasip3` | Preview 3 — futures, streams, the *eventual* default. Not yet in stable Rust. Same component output as p2 (auto-unbundle applies once the target is available) |
| `wasm32-unknown-unknown` | Pure `no_std` fixtures; minimal control-flow probes. `std`-using deps produce undefined `__wbindgen_*` symbols at link time |

**Today**: `wasm32-wasip1` is still the smoothest path; `wasm32-wasip2` now works directly for leaf functions (v0.28 auto-unbundle).

**Where this is going**: the wasi ecosystem is moving to `wasm32-wasip2` and `wasm32-wasip3` (Component Model + futures/streams). v0.28 auto-unbundles the single embedded core module; for multi-module / canonical-ABI components, fuse with **meld** first (see "Component Model" below). The default should follow the ecosystem in a future release.

### Component Model inputs — fuse with meld first (v0.30)

witness instruments **core modules**. A Wasm *Component* (the
`wasm32-wasip2` output) is a wrapper around one or more core
modules plus canonical-ABI glue. For the simple leaf case witness
auto-extracts the single embedded core; for anything else, fuse
the component to one core module with [`meld`](https://github.com/pulseengine/meld)
first, then instrument that:

```bash
meld fuse mycomponent.wasm -o core.wasm   # component → single core module
witness instrument core.wasm -o inst.wasm # witness's normal core pipeline
witness run inst.wasm --invoke-with-args 'f=…' -o run.json
witness report --input run.json
```

Why this split (DEC-037): meld resolves the canonical ABI at
build time and emits a single core module — exactly what witness
instruments. witness's counter mechanism (exported globals) works
unchanged on that core, so no component surgery is needed in
witness. Each tool stays in its lane: **meld fuses, witness
measures.**

Honest boundaries (spike-verified):

- A **leaf / computational** component (no host I/O) fuses to a
  core with **zero imports** — it instruments *and runs* directly
  under witness's embedded runtime. (Verified: `is_leap` → 3/3.)
- A **syscall-heavy** component's fused core imports `wasi:cli/*`
  + `wasi:io/*` — witness instruments it, but running it needs a
  WASI-p2 host: use `witness run --harness <cmd>` with a
  component-aware runtime, or build `wasm32-wasip1` instead.
- For function names in the report (not `(anon)`), fuse with
  `meld fuse --preserve-names` so the name section survives into
  the core module; witness reads it. Names arrive demangled in
  v0.31+ (e.g. `verdict_leap_year::is_leap_year`).

The scaffolded leap-year fixture uses `wasm32-unknown-unknown`
because it's `no_std`-compatible. For realistic crates today,
prefer `wasm32-wasip1`. Don't enshrine it — assume the default
shifts toward p2/p3 in a future witness release.

**2. Use the dev profile, not `--release`.** `cargo build
--release` with the default `opt-level=z` (or `s`) dead-strips
witness's counter globals and the branches it inserted, producing
a near-empty manifest. The leap-year fixture's `build.sh` already
uses `--release` with `opt-level=1` set explicitly — that works.
For your own crates either:
- Build with `cargo build --target wasm32-wasip1` (dev profile,
  default `opt-level=0`), **or**
- Set `[profile.release] opt-level = 1` in your `Cargo.toml`
  before building with `--release`.

With every `opt-level` the last operand of a decision like `a && b && c` can be
without a branch. witness doesn't measure it then, and doesn't always notice
(#358).

If `witness instrument` reports zero branches on a non-trivial
program, **the profile stripped them.** It's not witness's fault;
it's the optimiser doing what you asked.

## What is witness?

witness shows which branches of your module the tests took, measured on an
instrumented copy. It can't tell whether every condition in the source was
shown. That has to be measured in the compiler, before it merges conditions.

`witness` is a CLI. It instruments a WebAssembly module, runs it under embedded
`wasmtime` (or your own harness), and writes a truth table for each decision, a
statement you can sign, and an LCOV file for codecov. For each branch the report
says which row is missing, if one is. It never says that a decision is complete.

## 1. Install

Grab the release tarball for your platform from
https://github.com/pulseengine/witness/releases.

```bash
mkdir -p /tmp/witness-eval && cd /tmp/witness-eval
gh release download v0.9.11 --repo pulseengine/witness \
  --pattern '*aarch64-apple-darwin.tar.gz'
tar -xzf witness-v0.9.11-aarch64-apple-darwin.tar.gz
export PATH="$PWD:$PATH"
witness --version       # witness 0.9.11
witness-viz --version   # witness-viz 0.9.11
```

Both binaries ship in the same tarball. `witness viz` spawns
`witness-viz`, so they need to live next to each other on `$PATH`,
or you set `WITNESS_VIZ_BIN=/abs/path/to/witness-viz`.

### macOS Gatekeeper note (read me first if you're on macOS)

The macOS binaries are **not yet** Apple Developer ID-signed
(planned; see the v0.10.x stability contract). On first launch
Gatekeeper will refuse with *"witness cannot be opened because the
developer cannot be verified."* Two options:

```sh
# Option 1: clear the quarantine attribute Apple's Safari/curl set on download.
xattr -d com.apple.quarantine witness witness-viz

# Option 2: tell Gatekeeper to allow once via System Preferences.
# Open System Settings → Privacy & Security → scroll to "witness was
# blocked..." → Allow Anyway.
```

The release tarballs ARE cosign-signed (sigstore-OIDC). Verify
provenance in CI/CD before trusting the binary:

```sh
cosign verify-blob \
  --certificate-identity 'https://github.com/pulseengine/witness/.github/workflows/release.yml@refs/tags/v0.10.1' \
  --certificate-oidc-issuer 'https://token.actions.githubusercontent.com' \
  --signature witness-v0.10.1-aarch64-apple-darwin.tar.gz.sig \
  --certificate witness-v0.10.1-aarch64-apple-darwin.tar.gz.cert \
  witness-v0.10.1-aarch64-apple-darwin.tar.gz
```

A successful verify proves the tarball was produced by the
`pulseengine/witness/.github/workflows/release.yml` workflow on the
named tag. No long-term key custody.

## 2. Scaffold a fixture

```bash
witness new my-fixture --dir /tmp/witness-eval
cd /tmp/witness-eval/my-fixture
./build.sh   # cargo build --release --target wasm32-unknown-unknown
./run.sh     # instrument + run + report + bundle
```

`witness new` writes a tiny `no_std` Rust crate that compiles to
core wasm. The fixture exports a single `is_leap(year: i32) -> i32`
function and drives it from `run.sh` via `--invoke-with-args`
(typed-arg form, v0.9.6+). The runtime input flows through the wasm
parameter rather than `core::hint::black_box`, so DWARF line
attribution lands on the predicate's source line.

The report of v0.46.5:

```
NOT VERIFIED: witness shows which branches of your module the tests took, measured on an instrumented copy. It can't tell whether every condition in the source was shown. That has to be measured in the compiler, before it merges conditions.
module: i.wasm
decisions: 0/1 full MC/DC; conditions: 0 proved, 2 gap, 0 dead
not verified: 2 of the conditions counted as gap

decision #0 src/lib.rs:33: NoWitness
  NOTE: 1 trailing operand(s) of this decision produce its value and have no branch, so witness never observes them (reason: unobserved_tail_conditions). Row outcomes come from the real return value, never inferred from conditions; they can be wrong for a small array or struct.
  truth table:
    row 0: {c0=T} -> F
    row 1: {c0=F, c1=T} -> T
    row 2: {c0=F, c1=F} -> F
    row 3: {c0=F, c1=F} -> T
    row 4: {c0=F, c1=F} -> F
  conditions:
    c0 (branch 0): GAP, not verified
    c1 (branch 1): GAP, not verified
```

Two notes on the output:

- The leap-year decision has **three** conditions in the source, but witness
  shows **two**. The third (`% 400 == 0`) has no branch of its own.
- Both conditions are a gap, "not verified": your tests took these two
  branches both ways, but that is no proof about the source. See
  [concepts](concepts.md), sections 3 and 4. `c0=T` means that the branch was
  taken, not that `year % 4 == 0` was true.

## 3. Modify the code, re-run

Edit `src/lib.rs` to widen the predicate or add another row in
`run.sh`. The fixture's typed-args style means **no `run.sh` edit
is needed for new test years — just add another
`--invoke-with-args 'is_leap=1996'` line:

```bash
# in run.sh, append --invoke-with-args 'is_leap=1996'
./run.sh
```

If you DO add a new export (e.g. a different predicate), remember
to invoke it explicitly. `witness run` only calls exports you list
on the command line; new exports are silently ignored. There is no
auto-discovery flag yet (planned for v0.10.x).

The typed-args form (v0.9.6+, default in v0.9.11+ scaffolds)
eliminates the `core::hint::black_box` workaround older fixtures
needed. Syntax: `'export_name:value[,value,...]'`. The type comes
from the export's wasm signature via `func.ty()`; do not annotate
it in the spec (`'is_leap:i32=2024'` is wrong; `'is_leap:2024'` is
right).

## 4. Sign the evidence

```bash
witness instrument verdict_my_fixture.wasm -o inst.wasm
witness run inst.wasm \
    --invoke run_row_0 --invoke run_row_1 --invoke run_row_2 \
    --invoke run_row_3 --invoke run_row_4 -o run.json

witness predicate --run run.json --module inst.wasm -o predicate.json
witness keygen    --secret sk --public pk
witness attest    --predicate predicate.json --secret-key sk -o envelope.json
witness verify    --envelope envelope.json --public-key pk
# OK — DSSE envelope envelope.json verifies against pk
#   predicate type: https://pulseengine.eu/witness-coverage/v1
#   subjects: 1
```

`instrument`, `run`, `predicate`, and `attest` print nothing on
v0.9.11+: every command prints what it wrote on success. Older
versions had `instrument` / `run` / `predicate` / `attest` silent
while `keygen` / `verify` were chatty — that asymmetry is fixed.

The DSSE envelope is sigstore/cosign-compatible. Hand it to your
release artifact pipeline.

## 5. Visualise a compliance bundle

In v0.9.11+ the scaffold's `run.sh` writes a `verdict-evidence/`
layout automatically. Just point `witness viz` at it:

```bash
witness viz --reports-dir verdict-evidence
# witness-viz listening on http://127.0.0.1:3037
```

(In pre-v0.9.11 the layouts didn't match — you can still convert by
hand: `mkdir -p evidence/<name>` then
`witness report --input run.json --format mcdc-json > evidence/<name>/report.json`
and `cp instrumented.wasm.witness.json evidence/<name>/manifest.json`.)

The dashboard has no login. It listens only on this machine and answers
only to `localhost`, `127.0.0.1` and `[::1]` with the port in use. With
`--bind <address>`, everybody who can reach that address can read the
reports, so do that only in a network you trust. Behind a proxy or a
forwarded port, name the address you open:
`--allow-host viewer.example` or `--allow-host localhost:8080`. With
`--bind 0.0.0.0` or `--bind [::]`, the machine's own address needs
`--allow-host` too.

Open http://127.0.0.1:3037 to see the dashboard with per-verdict
progress bars. Click a verdict for the decision list, click a
decision for the truth-table widget, click `view gap` on any
condition for the **gap view**: it explains which row is missing,
with a Rust `#[test]` stub to copy, or says that the condition isn't
verified.

There's also a spec-compliant MCP endpoint at `/mcp` exposing three
tools to agents: `get_decision_truth_table`, `find_missing_witness`,
`list_uncovered_conditions`. The full handshake (initialize →
tools/list → tools/call) works in v0.9.11+; pre-v0.9.11 lacked the
`initialize` handler. Quick smoke:

```bash
# initialize
curl -s http://127.0.0.1:3037/mcp -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize",
       "params":{"protocolVersion":"2025-06-18","capabilities":{},
                 "clientInfo":{"name":"curl","version":"0"}}}'

# list tools
curl -s http://127.0.0.1:3037/mcp -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
```

The MCP surface is a strict subset of the HTTP API surface — humans
reviewing a PR see exactly what an agent saw.

## 6. LCOV for codecov

```bash
witness lcov --run run.json --manifest instrumented.wasm.witness.json \
  -o lcov.info
```

In v0.9.11+ the scaffold uses `--invoke-with-args` by default, so
LCOV `BRDA` records are attributed to your source file. Older
fixtures using `core::hint::black_box` wrappers attribute to
`hint.rs`; switch to typed-args to fix.

## 7. Harness mode — running on a non-wasmtime runtime

Embedded mode (everything above) loads the instrumented module
under wasmtime. If your target is a different runtime — Node WASI,
WAMR on an in-vehicle ECU, WasmEdge, a custom embedder — switch to
**harness mode**:

```sh
witness run app.instrumented.wasm --harness "node tests/runner.mjs"
```

witness spawns the harness with three env vars:

```
WITNESS_MODULE   absolute path to the instrumented .wasm
WITNESS_MANIFEST absolute path to <module>.witness.json
WITNESS_OUTPUT   absolute path the harness must write before exit
```

The harness loads the module, exercises it, and writes a JSON
snapshot to `$WITNESS_OUTPUT`. Two schema versions:

### v1 — counters only (~10-line harness, branch coverage)

```json
{
  "schema": "witness-harness-v1",
  "counters": { "0": 7, "1": 0, "2": 12 },
  "aborted": []
}
```

Keys are the per-branch decimal IDs from the manifest's
`branches[].id`. Values are u64 hit counts. v1 produces branch
counts but **no truth tables**, because the values per call aren't in it.

```js
// harness.mjs — minimal v1 implementation
import fs from "node:fs/promises";
import { WASI } from "node:wasi";
const mod = await WebAssembly.compile(
  await fs.readFile(process.env.WITNESS_MODULE),
);
const wasi = new WASI({ version: "preview1" });
const inst = await WebAssembly.instantiate(mod, {
  wasi_snapshot_preview1: wasi.wasiImport,
});
inst.exports.__witness_trace_reset?.();
// A call that throws ends this script here, so every call below has returned.
inst.exports.run_row_0(); /* ... drive your rows ... */
const counters = {};
for (const [name, val] of Object.entries(inst.exports)) {
  if (name.startsWith("__witness_counter_") && typeof val.value === "bigint") {
    counters[name.replace("__witness_counter_", "")] = Number(val.value);
  }
}
await fs.writeFile(process.env.WITNESS_OUTPUT, JSON.stringify({
  schema: "witness-harness-v1", counters, aborted: [],
}));
```

### v2: with truth tables (v0.9.5+)

Same wire format extended with per-row snapshots carrying brvals,
brcnts, and base64-encoded trace memory:

```json
{
  "schema": "witness-harness-v2",
  "counters": { "0": 7 },
  "rows": [
    {
      "name": "run_row_0",
      "outcome": 1,
      "brvals": { "0": 1 },
      "brcnts": { "0": 1 },
      "trace_b64": "AAAA..."
    }
  ],
  "aborted": []
}
```

The harness must call `__witness_trace_reset` and
`__witness_row_reset` between rows so each entry carries isolated
state. v2 produces truth tables identical to embedded mode.

Both schemas need `"aborted"`: the names of the calls that did not return, or
an empty list when every call returned. Without the field `witness run` exits
with 1. A run with an aborted call is reported as `INCOMPLETE`, also with exit
code 1.

Backward compat: v1 harnesses are still accepted. Since v0.46.5 they need
`"aborted"`, and they must call `__witness_trace_reset` before the first row.
Schema dispatch picks the right path at parse time.

## 8. Rivet-evidence (requirement-to-test traceability)

If you also use [rivet](https://github.com/pulseengine/rivet) to
track REQ → FEAT → DEC artefacts, witness can emit coverage as
rivet-shaped YAML. Map each branch ID to a rivet artefact in a
small YAML file, then:

```sh
cat > requirement-map.yaml <<'EOF'
mappings:
  - artifact: REQ-014
    branches: [0, 1]
  - artifact: REQ-015
    branches: [2]
EOF

witness rivet-evidence \
    --run run.json \
    --requirement-map requirement-map.yaml \
    -o coverage-evidence.yaml
```

The output is a `witness-rivet-evidence/v1` document rivet's
`CoverageStore` consumes. Schema lives at
[`docs/schemas/witness-rivet-evidence-v1.json`](schemas/witness-rivet-evidence-v1.json).

## 9. CI in 8 lines — the witness GitHub Action

`pulseengine/witness/.github/actions/witness@v0.10.x` is a composite
Action that downloads the latest release tarball, runs the full
pipeline, and (on tag push) attaches outputs to the matching
GitHub release:

```yaml
- uses: pulseengine/witness/.github/actions/witness@v0.10.4
  with:
    module: build/app.wasm
    invoke: |
      run_row_0
      run_row_1
      run_row_2
    upload-to-release: ${{ startsWith(github.ref, 'refs/tags/') }}
```

That's it. No witness compile cost in your CI; the action pulls the
prebuilt witness + witness-viz binaries, runs instrument → run →
predicate → attest, optionally uploads the signed envelope + verifying
key to your release. Documented at
[`.github/actions/witness/README.md`](https://github.com/pulseengine/witness/blob/main/.github/actions/witness/README.md).

## What's missing from this guide

- `witness merge` for multi-run aggregation across test binaries.
- `witness diff` for PR-shaped coverage deltas.
- `witness viz` MCP tool reference (the dashboard's JSON-RPC
  endpoint exposes `get_decision_truth_table`,
  `find_missing_witness`, and `list_uncovered_conditions` to agents).
