//! witness — MC/DC-style branch coverage for WebAssembly components.
//!
//! See `README.md` for the full argument, `DESIGN.md` for architecture and
//! the decision-granularity open question, and `artifacts/requirements.yaml`
//! for traced requirements.

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use witness::run;

#[derive(Parser)]
#[command(
    author,
    // The package is `witness-mcdc` only to sidestep a crates.io squatter (see
    // Cargo.toml). The binary is `witness`, and clap otherwise defaults this to
    // CARGO_PKG_NAME — so `witness --version` reported `witness-mcdc 0.39.0`, a
    // name no user ever types. pulseengine-cli-conventions rule 1: report the
    // installed binary's name.
    name = env!("CARGO_BIN_NAME"),
    version,
    about = "MC/DC-style branch coverage for WebAssembly.",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    /// Verbose output (repeat for more detail).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,
}

#[derive(Subcommand)]
enum Command {
    /// Instrument a Wasm module with branch counters.
    Instrument {
        /// Path to the input .wasm module.
        input: PathBuf,
        /// Path to write the instrumented module.
        #[arg(short, long)]
        output: PathBuf,
        /// v0.36 (REQ-059) — instrument a Component in place: rewrite its
        /// inner core and re-emit the *component* (shell + WIT exports
        /// kept callable), instead of unbundling to a bare core. Requires
        /// a Component with one core module that has code; a code-less
        /// fixup and a wit-component shim (trampolines only, recognised by
        /// structure) beside it are allowed (#405). Lets the instrumented
        /// artifact run through a runtime's component API (kiln / wasmtime).
        #[arg(long = "in-place")]
        in_place: bool,
    },

    /// Execute an instrumented module and collect counters.
    ///
    /// Default mode embeds wasmtime and invokes user-specified exports.
    /// `--harness <cmd>` switches to subprocess mode: witness spawns the
    /// command with WITNESS_MODULE / WITNESS_MANIFEST / WITNESS_OUTPUT env
    /// vars set, and the harness writes a counter snapshot before exit.
    Run {
        /// Path to the instrumented module.
        module: PathBuf,
        /// Path to the branch manifest (defaults to `<module>.witness.json`).
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Path to write the raw counter data (JSON).
        #[arg(short, long, default_value = "witness-run.json")]
        output: PathBuf,
        /// Export to call (no arguments, any number of return values).
        /// May be repeated; exports are invoked in the order given.
        /// Ignored when `--harness` is set.
        #[arg(long = "invoke")]
        invoke: Vec<String>,
        /// v0.9.6 — export to call with positional typed arguments.
        /// Spec is `name=val[,val...]`, e.g. `--invoke-with-args
        /// 'is_leap=2024'` or `--invoke-with-args 'parse=0,12345,3.14'`.
        /// v0.35 (issue #107): the separator is `=` so WIT / canonical-
        /// ABI export names work — `'relay:flight/cascade@1.0.0#monitor=2.0'`
        /// (those names contain ':'). Legacy `name:val` is still accepted
        /// when the spec has no `=`. Types are taken from the export's
        /// Wasm signature via `func.ty()`; no type-annotation needed.
        /// May be repeated; processed after all `--invoke` entries.
        #[arg(long = "invoke-with-args")]
        invoke_with_args: Vec<String>,
        /// Call the `_start` WASI entry-point before `--invoke` targets.
        /// Ignored when `--harness` is set.
        #[arg(long)]
        call_start: bool,
        /// v0.11.3 — auto-invoke every no-arg, non-witness export the
        /// module exposes. Skips `__witness_*` instrumentation
        /// exports, `_start`, `_initialize`, memories/globals, and any
        /// function with parameters (those need explicit
        /// `--invoke-with-args` specs). Discovered exports are added
        /// after explicit `--invoke` / `--invoke-with-args` entries.
        /// Pairs with `witness new --all-exports` for fixtures whose
        /// `run_row_*` shape is the row-per-export convention.
        #[arg(long = "invoke-all")]
        invoke_all: bool,
        /// Subprocess harness command. When set, witness spawns this
        /// command via `sh -c` with WITNESS_MODULE / WITNESS_MANIFEST /
        /// WITNESS_OUTPUT env vars; the harness must write a counter
        /// snapshot to WITNESS_OUTPUT before exiting.
        #[arg(long)]
        harness: Option<String>,
        /// v0.38 (#110) — run an instrumented **component** through
        /// wasmtime's component model, reading counters back via a
        /// coredump (the trap-snapshot backend). Requires an
        /// `--in-place` instrumented component; counters-only (branch
        /// coverage). `--invoke-with-args 'pkg:ns/iface@ver#func=v1,v2'`
        /// passes scalar and string arguments, parsed against the export's
        /// parameter types (#405). The second runtime for `cross-check` vs
        /// kiln.
        #[arg(long = "backend-wasmtime-component")]
        backend_wasmtime_component: bool,
        /// v0.41 (#180) — synthesise implementations for unsatisfied component
        /// imports (hardware seams that can't run under wasmtime) so a driver
        /// runs to completion. Bare `--stub-imports` returns the zero value of
        /// each result type; `--stub-imports=trap` traps on first call (to prove
        /// a seam is not reached). Only for `--backend-wasmtime-component`.
        /// Stubbed imports are recorded in the run JSON (`stubbed_imports`) —
        /// coverage against stubbed seams is a materially weaker claim.
        #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "zero")]
        stub_imports: Option<StubImportsArg>,
    },

    /// Produce a coverage report from collected counter data.
    Report {
        /// Path to a run output file produced by `witness run`.
        #[arg(long, default_value = "witness-run.json")]
        input: PathBuf,
        /// Output format.
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
        /// Which inline frame the per-file mcdc-rollup attributes a decision to
        /// (#179). `outermost` (default) books it to the user's own code (the
        /// outermost call frame); `innermost` keeps the pre-v0.41 leaf-frame
        /// behaviour (usually a stdlib/generated file).
        #[arg(long, value_enum, default_value_t = AttributionArg::Outermost)]
        attribution: AttributionArg,
    },

    /// v0.36 (REQ-058) — cross-check two run JSON files from different
    /// runtime backends. The same instrumented artifact must produce
    /// identical per-branch counters under every backend; this prints any
    /// divergence and exits non-zero (a CI gate). Run the artifact under
    /// each backend first — e.g. embedded `witness run … -o a.json`, then
    /// `witness run … --harness 'kilnd …' -o b.json` — then
    /// `witness cross-check a.json b.json`.
    CrossCheck {
        /// First run JSON (the reference / oracle, e.g. the embedded run).
        a: PathBuf,
        /// Second run JSON (the backend under test, e.g. a kiln harness).
        b: PathBuf,
        /// Label for the A run in the report.
        #[arg(long = "label-a", default_value = "a")]
        label_a: String,
        /// Label for the B run.
        #[arg(long = "label-b", default_value = "b")]
        label_b: String,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },

    /// v0.39 (#109) — reconcile a witness manifest against synth's
    /// decision-provenance map to produce an object-code-traceable
    /// disposition per branch (the WASM→object source-to-object step).
    /// Joins by the WASM `(func_index, byte_offset)` each manifest branch
    /// already carries. Splits flag new object obligations; folds keep the
    /// WASM obligation. An eliminated arm needs a `scry_evidence` reference
    /// naming the proof tool, this module's sha256 and the branch. Without one
    /// it is a gap and the exit code is 1; with one it is reported as
    /// referenced, not checked by witness.
    ObjectDisposition {
        /// Path to the witness manifest (`*.witness.json`).
        #[arg(long)]
        manifest: PathBuf,
        /// Path to synth's `synth-provenance-v1` JSON map.
        #[arg(long)]
        provenance: PathBuf,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },

    /// Merge multiple run JSON files into one by summing per-branch counters.
    ///
    /// Inputs must share the same instrumented module (same `module_path`,
    /// same branch list). `invoked` lists are concatenated in input order.
    /// Use this to combine runs from multiple test binaries or harness
    /// invocations before producing one coverage report.
    Merge {
        /// Run JSON files to merge.
        inputs: Vec<PathBuf>,
        /// Output path for the merged run JSON.
        #[arg(short, long, default_value = "witness-merged.json")]
        output: PathBuf,
    },

    /// Emit an in-toto Statement (unwrapped) carrying coverage or MC/DC
    /// data as a witness predicate. Sigil wraps and signs the statement;
    /// witness produces the body.
    ///
    /// `--kind coverage` (default) emits the
    /// `https://pulseengine.eu/witness-coverage/v1` branch-summary
    /// predicate. `--kind mcdc` (v0.10.0) emits the
    /// `https://pulseengine.eu/witness-mcdc/v1` predicate carrying the
    /// full per-decision truth tables, condition pairs, interpretation,
    /// and a sha256 binding the envelope to the canonical-JSON report
    /// — closing the long-standing gap that left the MC/DC verdict
    /// unsigned next to the signed branch summary.
    Predicate {
        /// Path to a run JSON (typically the output of `witness merge`).
        #[arg(long)]
        run: PathBuf,
        /// Path to the instrumented Wasm module (its digest is the
        /// Statement's first subject).
        #[arg(long)]
        module: PathBuf,
        /// Optional: path to the original (pre-instrumentation) module.
        /// When the manifest sitting next to `--module` records
        /// `original_module_sha256` (v0.10.0+ instrument), this flag
        /// can be omitted — the digest is read from the manifest.
        /// When supplied, the file's bytes are re-hashed and the
        /// computed digest takes precedence.
        #[arg(long)]
        original: Option<PathBuf>,
        /// Optional: harness command, recorded in the measurement metadata.
        #[arg(long)]
        harness: Option<String>,
        /// Predicate kind.
        #[arg(long, value_enum, default_value_t = PredicateKind::Coverage)]
        kind: PredicateKind,
        /// v0.13.0 — MC/DC schema version. Only consulted when
        /// `--kind mcdc`. v0.13.0 defaulted to `v1` for a soak
        /// window; v0.13.1 moved the default to `v2`; v0.15.0
        /// flips the default to `v3` (adds full DWARF inline call
        /// chain per row and per `RowView`, up to 8 levels deep on
        /// real Rust like httparse). Pass `--mcdc-schema v2` to lock
        /// to the v2 shape; `--mcdc-schema v1` for strict v1
        /// schema-validating consumers.
        #[arg(long = "mcdc-schema", value_enum, default_value_t = McdcSchemaArg::V3)]
        mcdc_schema: McdcSchemaArg,
        /// Output path for the JSON Statement.
        #[arg(short, long, default_value = "witness-predicate.json")]
        output: PathBuf,
    },

    /// Compute the coverage / branch-set delta between two manifests
    /// or run records. Used by the `witness-delta.yml` PR workflow.
    Diff {
        /// Base snapshot (manifest or run JSON).
        #[arg(long)]
        base: PathBuf,
        /// Head snapshot (manifest or run JSON).
        #[arg(long)]
        head: PathBuf,
        /// Output path for the JSON delta document.
        #[arg(short, long, default_value = "witness-delta.json")]
        output: PathBuf,
        /// Output format: json (default) or text.
        #[arg(long, value_enum, default_value_t = DiffFormat::Json)]
        format: DiffFormat,
    },

    /// Sign an unwrapped Statement (from `witness predicate`) and
    /// produce a DSSE envelope. Compatible with sigil's `wsc verify`,
    /// cosign, sigstore, and any in-toto-attestation consumer.
    Attest {
        /// Path to the Statement JSON (output of `witness predicate`).
        #[arg(long)]
        predicate: PathBuf,
        /// Path to the Ed25519 secret key (raw 64 bytes: 32-byte seed
        /// + 32-byte public key, no PEM in v0.5; PEM/DER in v0.5.1).
        #[arg(long)]
        secret_key: PathBuf,
        /// Optional key identifier embedded in the DSSE signature.
        #[arg(long)]
        key_id: Option<String>,
        /// Output path for the DSSE envelope JSON.
        #[arg(short, long, default_value = "witness-envelope.json")]
        output: PathBuf,
    },

    /// Generate a fresh Ed25519 keypair (raw 64-byte secret + 32-byte
    /// public). v0.6.4 — used by the verdict-suite signing path which
    /// generates an ephemeral key per release.
    Keygen {
        /// Output path for the secret key (64 bytes).
        #[arg(long)]
        secret: PathBuf,
        /// Output path for the public key (32 bytes).
        #[arg(long)]
        public: PathBuf,
    },

    /// Verify a DSSE envelope (from `witness attest`) against the
    /// matching Ed25519 public key. Exits non-zero on signature failure.
    /// v0.6.4 — closes the verification side of the signed-evidence loop.
    Verify {
        /// Path to the DSSE envelope JSON.
        #[arg(long)]
        envelope: PathBuf,
        /// Path to the Ed25519 public key (32 bytes).
        #[arg(long)]
        public_key: PathBuf,
        /// v0.11.0 — additionally re-derive the canonical-JSON
        /// sha256 of the embedded report and compare to the
        /// `report_sha256` field stored in the predicate body. The
        /// signature already protects `report_sha256` (it's inside
        /// the signed payload), so a mismatch here only catches a
        /// producer that stored the wrong hash. Useful for
        /// auditors who want explicit binding-evidence in their
        /// verification log. No-op for `witness-coverage/v1`
        /// predicates (they don't carry `report_sha256`).
        #[arg(long)]
        check_content: bool,
    },

    /// v0.47 (FEAT-045) — re-check an evidence bundle without the build.
    ///
    /// Checks (a) the inventory `<dir>/INVENTORY.sha256` (every file
    /// re-hashed, none missing, none unlisted), (b) every hash link the
    /// producers record (module -> manifest -> run record -> predicate ->
    /// DSSE payload), and (c) that each `report.json` is byte-equal to the
    /// report re-derived from its `run.json`. Prints one PASS / FAIL /
    /// NOT-CHECKED line per check; a link nothing records is NOT-CHECKED.
    /// `<dir>` is one verdict if it holds verdict files, else every
    /// subdirectory is a verdict. Exit 0: nothing failed; 1: a check failed;
    /// 2: recheck could not run. Shows internal consistency only, not that
    /// the run record came from a real execution.
    Recheck {
        /// Evidence directory: one verdict, or a suite of verdict subdirectories.
        dir: PathBuf,
        /// Raw 32-byte Ed25519 public key the DSSE envelopes must verify
        /// against. The trust anchor must come from outside the bundle; the
        /// in-bundle `verifying-key.pub` is never trusted. Without it the
        /// signature check is NOT-CHECKED. (The keyless cosign certificate
        /// identity check is not implemented.)
        #[arg(long = "expect-key")]
        expect_key: Option<PathBuf>,
        /// Also fail (exit 1) when any check is NOT-CHECKED: no inventory,
        /// no `--expect-key`, or a hash link the evidence does not record.
        /// Use this when recheck is the verify command for a bundle.
        #[arg(long)]
        strict: bool,
        /// Write `<dir>/INVENTORY.sha256` (every regular file, sorted,
        /// `sha256sum` format) instead of checking. Run before archiving.
        #[arg(long = "write-inventory")]
        write_inventory: bool,
        /// Output format.
        #[arg(long, value_enum, default_value_t = RecheckFormat::Text)]
        format: RecheckFormat,
    },

    /// Emit LCOV from a run JSON for codecov ingestion.
    /// DWARF-correlated decisions emit BRDA records; uncorrelated
    /// branches go in a sibling overview text file (per
    /// docs/research/v05-lcov-format.md).
    Lcov {
        /// Path to a run JSON.
        #[arg(long)]
        run: PathBuf,
        /// Path to the manifest (defaults to `<run>.witness.json` style:
        /// the manifest must accompany the run).
        #[arg(long)]
        manifest: PathBuf,
        /// Output path for the LCOV file.
        #[arg(short, long, default_value = "lcov.info")]
        output: PathBuf,
        /// Output path for the sibling overview text.
        #[arg(long, default_value = "witness-overview.txt")]
        overview: PathBuf,
    },

    /// Print the embedded quickstart guide to stdout (v0.9.12+).
    /// The full `docs/quickstart.md` is bundled in the binary at
    /// build time via `include_str!`, so users on a fresh machine
    /// without the repo can still get the 10-minute walkthrough:
    /// `witness quickstart | less` or pipe to a file. The same text
    /// ships at https://github.com/pulseengine/witness/blob/main/docs/quickstart.md.
    Quickstart,

    /// End-to-end pipeline: build, instrument, run, and report on a
    /// cargo project in one command. Mirrors the manual sequence
    /// `cargo build --target ... && witness instrument ... &&
    /// witness run --invoke-all ... && witness report`, with
    /// sensible defaults for new users coming from
    /// `cargo-witness` (`cargo witness all ...`).
    ///
    /// Defaults: target `wasm32-wasip1`, release profile, every
    /// no-arg export auto-invoked, outputs written under
    /// `target/witness/`. Override any of those with the flags
    /// below.
    All {
        /// Path to the cargo project (directory containing
        /// Cargo.toml). Defaults to the current directory.
        #[arg(long, default_value = ".")]
        manifest_path: PathBuf,
        /// Wasm target triple to build for. Defaults to
        /// `wasm32-wasip1` because that's the path witness consumes
        /// without intervention today (core module, no
        /// component-unbundle step). The ecosystem is moving to
        /// `wasm32-wasip2` (Component Model) and `wasm32-wasip3`
        /// (futures, streams; still preview); both produce
        /// components, which witness will tell you to unbundle
        /// with `wasm-tools component unbundle` before it can
        /// instrument them. Auto-unbundling is tracked work.
        #[arg(long, default_value = "wasm32-wasip1")]
        target: String,
        /// Cargo profile name. Default is `release`; for crates
        /// that haven't set `opt-level = 1` in `[profile.release]`,
        /// `dev` is safer (avoids the dead-strip pitfall).
        #[arg(long, default_value = "release")]
        profile: String,
        /// Extra arguments passed verbatim to `cargo build` after
        /// the witness-set ones. Useful for `--features`, `-p`,
        /// `--no-default-features`, etc.
        #[arg(long = "cargo-arg", value_name = "ARG")]
        cargo_args: Vec<String>,
        /// Explicit export(s) to invoke. May be repeated. If
        /// neither this nor `--invoke-with-args` is given,
        /// witness auto-invokes every no-arg export
        /// (`--invoke-all`).
        #[arg(long = "invoke")]
        invoke: Vec<String>,
        /// Same shape as the `run` subcommand's `--invoke-with-args`:
        /// `'name:val,val,...'`. May be repeated.
        #[arg(long = "invoke-with-args")]
        invoke_with_args: Vec<String>,
        /// Output directory for instrumented module, run record,
        /// and report. Defaults to `target/witness/`.
        #[arg(long, default_value = "target/witness")]
        output_dir: PathBuf,
    },

    /// Scaffold a new witness fixture project (v0.9.10+). Writes a
    /// working `Cargo.toml`, `src/lib.rs`, `build.sh`, `run.sh`, and
    /// `.gitignore` into `<dir>/<name>/` (default dir: cwd). The
    /// fixture is a minimal `no_std` Rust crate with five no-arg
    /// `run_row_*` exports wired to a 3-condition decision so
    /// reviewers can see witness reconstruct full MC/DC end-to-end.
    /// Eliminates the fiddly setup of cdylib + wasm32-unknown-unknown
    /// + debuginfo=2 + panic=abort + black_box that new users hit.
    New {
        /// Fixture project name; becomes the directory name + crate
        /// name (kebab-case in Cargo.toml, snake_case in module
        /// references).
        name: String,
        /// Parent directory to create the project under. Default: cwd.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Overwrite if `<dir>/<name>/` already exists. Without this
        /// flag, witness refuses rather than clobber.
        #[arg(long)]
        force: bool,
        /// v0.11.3 — scaffold the alternate "row-per-export" fixture
        /// shape: five no-arg `run_row_*` exports + a run.sh that
        /// drives them via `witness run --invoke-all`. Useful for
        /// fixtures that prefer one fixed input per row over the
        /// typed-args form. Without this flag the default scaffold
        /// is the v0.9.11+ single typed-arg `is_leap` shape.
        #[arg(long = "all-exports")]
        all_exports: bool,
    },

    /// Boot the witness-viz HTMX visualiser against a compliance bundle
    /// (v0.9.0). Renders truth tables for every decision in the bundle
    /// at http://127.0.0.1:3037 by default. Spawns the `witness-viz`
    /// binary; set `WITNESS_VIZ_BIN` to override its path. Install with
    /// `cd crates/witness-viz && cargo install --path .` or build the
    /// release artifact alongside `witness`.
    Viz {
        /// Path to the verdict-evidence directory (e.g.
        /// `compliance/verdict-evidence/`). Each subdir must contain
        /// `report.json` and `manifest.json`.
        #[arg(long = "reports-dir")]
        reports_dir: PathBuf,
        /// Port to listen on.
        #[arg(long, default_value_t = 3037)]
        port: u16,
        /// Bind address (default 127.0.0.1 — localhost only).
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
    },

    /// Walk every page of the viz dashboard and write static HTML to a
    /// directory. Output is browseable from `file://` and deployable
    /// to GitHub Pages or any static host (no HTMX, no API endpoints
    /// in the dump). Companion to `witness viz` — same data, no server.
    ///
    /// Spawns the `witness-viz` binary. v0.23.0+.
    VizExport {
        /// Path to the verdict-evidence directory.
        #[arg(long = "reports-dir")]
        reports_dir: PathBuf,
        /// Output directory; created if missing, files overwritten.
        #[arg(long)]
        out: PathBuf,
        /// Optional site-title prefix (e.g. "witness v0.23.0").
        #[arg(long = "site-title")]
        site_title: Option<String>,
        /// v0.24+ — Repository root for source-file lookup. When set,
        /// Decision and Gap pages render an inline `±5 lines` snippet
        /// around `source_file:source_line`.
        #[arg(long = "source-root")]
        source_root: Option<PathBuf>,
    },

    /// Build the cross-version landing page for a multi-version Pages
    /// site: scan <site-dir> for vX.Y.Z/ dirs (each with summary.json)
    /// and write <site-dir>/index.html. Spawns witness-viz. v0.26+.
    VizPagesIndex {
        /// Multi-version site root containing vX.Y.Z/ dirs.
        #[arg(long = "site-dir")]
        site_dir: PathBuf,
    },

    /// Emit a Markdown MC/DC coverage delta between two report sets
    /// (base vs head) for posting as a PR comment. Each path may be a
    /// verdict-evidence directory or a single report.json. Writes to
    /// stdout, or --out FILE. Spawns witness-viz. v0.25+.
    VizPrComment {
        /// Base (e.g. main) report set.
        #[arg(long)]
        base: PathBuf,
        /// Head (e.g. PR branch) report set.
        #[arg(long)]
        head: PathBuf,
        /// Write Markdown here instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Emit rivet-shape coverage evidence YAML, partitioned by a
    /// branch→artefact mapping. Output is consumable by rivet's
    /// `CoverageStore` (landing in the rivet upstream PR coordinated
    /// with this v0.3 release).
    RivetEvidence {
        /// Path to a run JSON (typically the output of `witness merge`).
        #[arg(long)]
        run: PathBuf,
        /// Path to the requirement-map YAML (mappings of branch ids to
        /// rivet artefact ids). See docs/research/rivet-evidence-consumer.md.
        #[arg(long = "requirement-map")]
        requirement_map: PathBuf,
        /// Optional environment label for the run-metadata block.
        #[arg(long)]
        environment: Option<String>,
        /// Optional commit SHA for the run-metadata block.
        #[arg(long)]
        commit: Option<String>,
        /// Output path for the YAML evidence file.
        #[arg(short, long, default_value = "witness-coverage-evidence.yaml")]
        output: PathBuf,
    },
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum ReportFormat {
    /// Human-readable branch-coverage summary.
    Text,
    /// Machine-readable JSON branch coverage for tools (rivet, CI).
    Json,
    /// Human-readable MC/DC truth tables, verdicts, gap analysis (v0.6).
    Mcdc,
    /// Machine-readable MC/DC JSON, schema https://pulseengine.eu/witness-mcdc/v1 (v0.6).
    McdcJson,
    /// Per-file MC/DC roll-up table (v0.7.1) — usable on httparse-scale runs
    /// where the per-decision detail report is unreadable.
    McdcRollup,
    /// Per-file MC/DC roll-up as JSON (v0.7.1).
    McdcRollupJson,
}

/// #179 — which inline frame the per-file rollup attributes a decision to.
#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum AttributionArg {
    /// Book decisions to the outermost inline frame (user code). Default.
    Outermost,
    /// Book decisions to the innermost inlined frame (pre-v0.41 behaviour).
    Innermost,
}

impl From<AttributionArg> for witness_core::mcdc_report::Attribution {
    fn from(a: AttributionArg) -> Self {
        match a {
            AttributionArg::Outermost => witness_core::mcdc_report::Attribution::Outermost,
            AttributionArg::Innermost => witness_core::mcdc_report::Attribution::Innermost,
        }
    }
}

/// #180 — how to synthesise unsatisfied component imports on `witness run`.
#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum StubImportsArg {
    /// Return the zero value of each result type (0 / false / "" / empty). Default.
    Zero,
    /// Trap on first call — proves a seam is not reached on a given path.
    Trap,
}

impl From<StubImportsArg> for run::StubImports {
    fn from(a: StubImportsArg) -> Self {
        match a {
            StubImportsArg::Zero => run::StubImports::Zero,
            StubImportsArg::Trap => run::StubImports::Trap,
        }
    }
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum RecheckFormat {
    /// One line per check, then a verdict line.
    Text,
    /// Machine-readable JSON (`https://pulseengine.eu/witness-recheck/v1`).
    Json,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum DiffFormat {
    /// Machine-readable JSON.
    Json,
    /// Human-readable text (used as the PR-comment body).
    Text,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum PredicateKind {
    /// `https://pulseengine.eu/witness-coverage/v1` — branch summary
    /// (total / covered / per-function / uncovered). v0.9.x default.
    Coverage,
    /// `https://pulseengine.eu/witness-mcdc/v1` — MC/DC truth tables,
    /// condition pairs, interpretation, gap-closure recommendations,
    /// plus a sha256 binding the envelope to the canonical-JSON report.
    /// v0.10.0; closes E1 BUG-2 / B1.
    Mcdc,
}

/// v0.13.0 — `--mcdc-schema` selector. Mirrors
/// `witness_core::mcdc_report::McdcSchemaVersion` at the CLI surface.
#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum McdcSchemaArg {
    /// `https://pulseengine.eu/witness-mcdc/v1` — pre-v0.13 shape.
    V1,
    /// `https://pulseengine.eu/witness-mcdc/v2` — v0.13.0 superset.
    /// Adds per-row `inline_context` tags + per-context verdict
    /// drill-down on `DecisionVerdict.per_context`. Default since v0.13.1.
    V2,
    /// `https://pulseengine.eu/witness-mcdc/v3` — v0.14.0 superset.
    /// Adds full DWARF inline call CHAIN (`Vec<InlineContext>`) per
    /// row + per `RowView`, on top of v2's single-hop leaf.
    V3,
}

impl From<McdcSchemaArg> for witness_core::mcdc_report::McdcSchemaVersion {
    fn from(a: McdcSchemaArg) -> Self {
        match a {
            McdcSchemaArg::V1 => Self::V1,
            McdcSchemaArg::V2 => Self::V2,
            McdcSchemaArg::V3 => Self::V3,
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    match cli.command {
        Command::Instrument {
            input,
            output,
            in_place,
        } => {
            if in_place {
                witness_core::instrument::instrument_file_in_place(&input, &output)?;
            } else {
                witness_core::instrument::instrument_file(&input, &output)?;
            }
            // v0.9.11 — chatty success. Tester review found instrument /
            // run / predicate / attest were silent on success while
            // keygen / verify were chatty; the asymmetry made users
            // re-run commands thinking they had failed.
            let manifest_path = witness_core::instrument::Manifest::path_for(&output);
            // SAFETY-REVIEW: this is the user-facing CLI; print is the
            // intended channel.
            #[allow(clippy::print_stdout)]
            {
                println!(
                    "wrote {} ({} bytes)",
                    output.display(),
                    std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0)
                );
                println!("wrote {} (manifest)", manifest_path.display());
            }
            // Silent-degradation diagnostics (#178): output that looks fine and
            // exits 0 but is quietly unusable for MC/DC. Detection lives in
            // witness-core (`Manifest::warnings`, unit-tested); the CLI renders
            // each. Covers the profile-strip 0-branches case (a --release build
            // dead-strips branches before witness sees them — Sigil's PoC hit
            // this), the no-name-section case, and the adapter-only-DWARF case.
            if let Ok(bytes) = std::fs::read(&manifest_path)
                && let Ok(m) = serde_json::from_slice::<witness_core::instrument::Manifest>(&bytes)
            {
                use witness_core::instrument::ManifestWarning;
                // SAFETY-REVIEW: hint diagnostics on stderr; the CLI's
                // print-stderr lint targets unconditional logs, not
                // user-facing warnings.
                #[allow(clippy::print_stderr)]
                {
                    for w in m.warnings() {
                        eprintln!();
                        match w {
                            ManifestWarning::NoBranches => {
                                eprintln!(
                                    "warning: instrumented module has 0 branches. This usually means the"
                                );
                                eprintln!(
                                    "         build profile dead-stripped them before witness saw them."
                                );
                                eprintln!(
                                    "         Try `cargo build --target wasm32-wasip1` (dev profile) or set"
                                );
                                eprintln!(
                                    "         `[profile.release] opt-level = 1` in Cargo.toml. See"
                                );
                                eprintln!(
                                    "         docs/quickstart.md \"Two things to get right before you start\"."
                                );
                            }
                            ManifestWarning::NoNameSection => {
                                eprintln!(
                                    "warning: no name section — every function is (anon), so gap rows"
                                );
                                eprintln!(
                                    "         cannot be attributed. If this came from `meld fuse`, re-fuse"
                                );
                                eprintln!("         with `meld --preserve-names`.");
                            }
                            ManifestWarning::AdapterOnlyDwarf => {
                                eprintln!(
                                    "warning: DWARF present but 0 decisions attributed to user code — every"
                                );
                                eprintln!(
                                    "         decision is meld's synthetic <meld-adapter> unit. Was the input"
                                );
                                eprintln!(
                                    "         built with debuginfo=2? Rebuild with debug info for real"
                                );
                                eprintln!("         source attribution.");
                            }
                            ManifestWarning::BranchesOutsideLineTable { count } => {
                                eprintln!(
                                    "warning: {count} branch(es) fell outside the DWARF line table and were"
                                );
                                eprintln!(
                                    "         clamped to the last row — their source file/line is unreliable."
                                );
                                eprintln!(
                                    "         This is an offset-domain mismatch between the module and its"
                                );
                                eprintln!(
                                    "         DWARF (the gale #179 class). Per-file rollups are suspect; the"
                                );
                                eprintln!(
                                    "         function-level (name-section) and per-condition counts are not."
                                );
                            }
                        }
                    }
                }
            }
        }
        Command::Run {
            module,
            manifest,
            output,
            invoke,
            invoke_with_args,
            call_start,
            invoke_all,
            harness,
            backend_wasmtime_component,
            stub_imports,
        } => {
            let manifest =
                manifest.unwrap_or_else(|| witness_core::instrument::Manifest::path_for(&module));
            let options = run::RunOptions {
                module: &module,
                manifest,
                output: &output,
                invoke,
                invoke_with_args,
                call_start,
                invoke_all,
                harness,
                component_backend: backend_wasmtime_component,
                stub_imports: stub_imports.map(Into::into),
            };
            run::run_module(&options)?;
            // v0.9.11 — chatty success.
            #[allow(clippy::print_stdout)]
            {
                println!(
                    "wrote {} ({} bytes)",
                    output.display(),
                    std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0)
                );
            }
        }
        Command::CrossCheck {
            a,
            b,
            label_a,
            label_b,
            json,
        } => {
            let ra = witness_core::run_record::RunRecord::load(&a)?;
            let rb = witness_core::run_record::RunRecord::load(&b)?;
            let report = witness_core::cross_check::cross_check(&ra, &rb, &label_a, &label_b);
            // SAFETY-REVIEW: CLI output channel.
            #[allow(clippy::print_stdout)]
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.to_text());
            }
            if !report.agree() {
                // Cross-runtime divergence is a defect signal, not a
                // coverage delta — exit non-zero so CI gates on it.
                #[allow(clippy::exit)]
                std::process::exit(1);
            }
        }
        Command::ObjectDisposition {
            manifest,
            provenance,
            json,
        } => {
            let manifest = witness_core::instrument::Manifest::load(&manifest)?;
            let map_bytes = std::fs::read(&provenance)?;
            let map: witness_core::object_disposition::SynthProvenanceMap =
                serde_json::from_slice(&map_bytes)?;
            let report = witness_core::object_disposition::reconcile(
                &manifest.branches,
                &map,
                manifest.original_module_sha256.as_deref(),
            )?;
            // SAFETY-REVIEW: CLI output channel.
            #[allow(clippy::print_stdout)]
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.to_text());
            }
            if report.unjustified_eliminations() > 0 {
                // SAFETY-REVIEW: an elimination without a usable evidence
                // reference is a gap — exit non-zero so CI gates on it.
                #[allow(clippy::exit)]
                std::process::exit(1);
            }
        }
        Command::Report {
            input,
            format,
            attribution,
        } => {
            // SAFETY-REVIEW: CLI's job is to write the report to stdout;
            // `println!` is the intended output channel for end users.
            #[allow(clippy::print_stdout)]
            match format {
                ReportFormat::Text => {
                    let report = witness_core::report::from_run_file(&input)?;
                    println!("{}", report.to_text());
                }
                ReportFormat::Json => {
                    let report = witness_core::report::from_run_file(&input)?;
                    println!("{}", serde_json::to_string_pretty(&report)?);
                }
                ReportFormat::Mcdc => {
                    let report = witness_core::mcdc_report::from_run_file(&input)?;
                    println!("{}", report.to_text());
                }
                ReportFormat::McdcJson => {
                    // Same bytes `witness recheck` re-derives (FEAT-045).
                    let report = witness_core::mcdc_report::from_run_file(&input)?;
                    print!("{}", report.to_json_document()?);
                }
                ReportFormat::McdcRollup => {
                    let rollup = witness_core::mcdc_report::rollup_from_run_file(
                        &input,
                        attribution.into(),
                    )?;
                    println!("{}", rollup.to_text());
                }
                ReportFormat::McdcRollupJson => {
                    let rollup = witness_core::mcdc_report::rollup_from_run_file(
                        &input,
                        attribution.into(),
                    )?;
                    println!("{}", serde_json::to_string_pretty(&rollup)?);
                }
            }
        }
        Command::Merge { inputs, output } => {
            witness_core::run_record::merge_files(&inputs, &output)?;
        }
        Command::Predicate {
            run,
            module,
            original,
            harness,
            kind,
            mcdc_schema,
            output,
        } => {
            // v0.10.0 — when `--original` is omitted, fall back to the
            // pre-instrumentation digest the manifest captured at
            // `instrument` time. This ensures every predicate emitted
            // for an instrumented module carries the chain back to
            // `source.wasm` (E1 BUG-3 / B2 closure).
            let original_module = if original.is_some() {
                None
            } else {
                let manifest_path = witness_core::instrument::Manifest::path_for(&module);
                if manifest_path.exists() {
                    let manifest = witness_core::instrument::Manifest::load(&manifest_path)?;
                    manifest.original_module_sha256.map(|sha| {
                        witness_core::predicate::OriginalModule::from_manifest(
                            &manifest.module_source,
                            sha,
                        )
                    })
                } else {
                    None
                }
            };

            let stmt = match kind {
                PredicateKind::Coverage => {
                    let report = witness_core::report::from_run_file(&run)?;
                    if let Some(om) = original_module {
                        witness_core::predicate::build_statement_with_original(
                            &report,
                            &module,
                            Some(om),
                            harness.as_deref(),
                        )?
                    } else {
                        witness_core::predicate::build_statement(
                            &report,
                            &module,
                            original.as_deref(),
                            harness.as_deref(),
                        )?
                    }
                }
                PredicateKind::Mcdc => {
                    // v0.13.0 — load the run record once, then build
                    // the MC/DC report with the user-selected schema
                    // version. v1 (default) strips per_context + row
                    // inline_context tags; v2 keeps them.
                    let record = witness_core::run_record::RunRecord::load(&run)?;
                    let mcdc = witness_core::mcdc_report::McdcReport::from_record_with_schema(
                        &record,
                        mcdc_schema.into(),
                    );
                    if let Some(om) = original_module {
                        witness_core::predicate::build_mcdc_statement_with_original(
                            &mcdc,
                            &module,
                            Some(om),
                            harness.as_deref(),
                        )?
                    } else {
                        witness_core::predicate::build_mcdc_statement(
                            &mcdc,
                            &module,
                            original.as_deref(),
                            harness.as_deref(),
                        )?
                    }
                }
            };
            // v0.11.0 — populate `predicate.measurement.test_cases` from
            // the run record's `invoked` list. The library-level
            // builders don't know about RunRecord.invoked (they take a
            // Report / McdcReport which doesn't carry it), so we
            // enrich the JSON post-build at the CLI layer where both
            // pieces are in scope. Closes E1/P2 finding: an auditor
            // wants row-id ↔ named-export traceability.
            let mut stmt = stmt;
            let record = witness_core::run_record::RunRecord::load(&run)?;
            let test_cases: Vec<serde_json::Value> = record
                .invoked
                .iter()
                .filter(|s| !s.starts_with("__witness_trace_bytes="))
                .enumerate()
                .map(|(i, name)| {
                    serde_json::json!({
                        "row_id": u32::try_from(i).unwrap_or(u32::MAX),
                        "invocation": name,
                    })
                })
                .collect();
            if let Some(measurement) = stmt
                .predicate
                .get_mut("measurement")
                .and_then(|m| m.as_object_mut())
            {
                measurement.insert(
                    "test_cases".to_string(),
                    serde_json::Value::Array(test_cases),
                );
                // v0.47 (FEAT-045) — bind the whole run record into the
                // statement, so a signature over it covers the MC/DC rows
                // `witness recheck` re-derives report.json from.
                let run_bytes = std::fs::read(&run)?;
                measurement.insert(
                    "run_sha256".to_string(),
                    serde_json::Value::String(witness_core::predicate::sha256_hex_pub(&run_bytes)),
                );
            }
            witness_core::predicate::save_statement(&stmt, &output)?;
            // v0.9.11 — chatty success.
            #[allow(clippy::print_stdout)]
            {
                println!(
                    "wrote {} ({} bytes)",
                    output.display(),
                    std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0)
                );
                println!("  predicate type: {}", stmt.predicate_type);
                println!("  subjects: {}", stmt.subject.len());
            }
        }
        Command::Diff {
            base,
            head,
            output,
            format,
        } => {
            let delta = witness_core::diff::diff(&base, &head)?;
            // SAFETY-REVIEW: CLI prints to stdout for human consumers.
            #[allow(clippy::print_stdout)]
            match format {
                DiffFormat::Json => {
                    let json = serde_json::to_string_pretty(&delta)?;
                    std::fs::write(&output, &json)?;
                    println!("{json}");
                }
                DiffFormat::Text => {
                    let text = witness_core::diff::delta_to_text(&delta);
                    std::fs::write(&output, &text)?;
                    println!("{text}");
                }
            }
        }
        Command::Attest {
            predicate,
            secret_key,
            key_id,
            output,
        } => {
            witness_core::attest::sign_predicate_file(
                &predicate,
                &secret_key,
                &output,
                key_id.as_deref(),
            )?;
            // v0.9.11 — chatty success (matches keygen / verify).
            #[allow(clippy::print_stdout)]
            {
                println!(
                    "wrote {} ({} bytes, DSSE envelope)",
                    output.display(),
                    std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0)
                );
                println!(
                    "verify with: witness verify --envelope {} --public-key <path>",
                    output.display()
                );
            }
        }
        Command::Keygen { secret, public } => {
            witness_core::attest::generate_keypair_files(&secret, &public)?;
            #[allow(clippy::print_stdout)]
            {
                println!("wrote secret key: {}", secret.display());
                println!("wrote public key: {}", public.display());
            }
        }
        Command::Verify {
            envelope,
            public_key,
            check_content,
        } => {
            let stmt = witness_core::attest::verify_envelope_file(&envelope, &public_key)?;
            // v0.11.0 — optional content-binding check. Re-canonicalise
            // the embedded report and compare its sha256 to the
            // predicate's `report_sha256`. The signature already
            // protected `report_sha256` (it's inside the signed
            // payload), so a mismatch here means the producer stored
            // a wrong hash, not that the envelope was tampered.
            // Auditors get a separate cite-able line for the binding
            // step.
            let mut content_check_msg: Option<String> = None;
            if check_content {
                if let (Some(report), Some(stored_sha)) = (
                    stmt.predicate.get("report"),
                    stmt.predicate.get("report_sha256").and_then(|v| v.as_str()),
                ) {
                    let canonical = serde_json::to_vec(report)?;
                    let derived = witness_core::predicate::sha256_hex_pub(&canonical);
                    if derived != stored_sha {
                        anyhow::bail!(
                            "content check failed: stored report_sha256 = {}, derived = {}",
                            stored_sha,
                            derived,
                        );
                    }
                    content_check_msg = Some(format!(
                        "  content: report sha256 matches stored value ({}…)",
                        &derived[..16]
                    ));
                } else {
                    content_check_msg = Some(
                        "  content: predicate has no `report_sha256` field (witness-coverage/v1 envelope; check skipped)"
                            .to_string(),
                    );
                }
            }
            #[allow(clippy::print_stdout)]
            {
                println!(
                    "OK — DSSE envelope {} verifies against {}",
                    envelope.display(),
                    public_key.display(),
                );
                println!("  predicate type: {}", stmt.predicate_type);
                for subject in &stmt.subject {
                    println!(
                        "  subject: {} sha256:{}",
                        subject.name, subject.digest.sha256,
                    );
                }
                if let Some(msg) = content_check_msg {
                    println!("{msg}");
                }
            }
        }
        Command::Recheck {
            dir,
            expect_key,
            strict,
            write_inventory,
            format,
        } => run_recheck(&dir, expect_key.as_deref(), strict, write_inventory, format)?,
        Command::Lcov {
            run,
            manifest,
            output,
            overview,
        } => {
            let manifest_loaded = witness_core::instrument::Manifest::load(&manifest)?;
            let record = witness_core::run_record::RunRecord::load(&run)?;
            witness_core::lcov::emit_lcov_files(&manifest_loaded, &record, &output, &overview)?;
        }
        Command::Quickstart => {
            // SAFETY-REVIEW: stdout is the intended channel for end-user docs.
            #[allow(clippy::print_stdout)]
            {
                print!("{}", QUICKSTART_TEXT);
            }
        }
        Command::All {
            manifest_path,
            target,
            profile,
            cargo_args,
            invoke,
            invoke_with_args,
            output_dir,
        } => {
            run_all(
                &manifest_path,
                &target,
                &profile,
                &cargo_args,
                invoke,
                invoke_with_args,
                &output_dir,
            )?;
        }
        Command::New {
            name,
            dir,
            force,
            all_exports,
        } => {
            let parent = dir.unwrap_or_else(|| std::path::PathBuf::from("."));
            scaffold_fixture(&parent, &name, force, all_exports)?;
        }
        Command::VizExport {
            reports_dir,
            out,
            site_title,
            source_root,
        } => run_viz_export(
            &reports_dir,
            &out,
            site_title.as_deref(),
            source_root.as_deref(),
        )?,
        Command::VizPrComment { base, head, out } => {
            run_viz_pr_comment(&base, &head, out.as_deref())?
        }
        Command::VizPagesIndex { site_dir } => run_viz_pages_index(&site_dir)?,
        Command::Viz {
            reports_dir,
            port,
            bind,
        } => {
            run_viz(&reports_dir, port, &bind)?;
        }
        Command::RivetEvidence {
            run,
            requirement_map,
            environment,
            commit,
            output,
        } => {
            let record = witness_core::run_record::RunRecord::load(&run)?;
            let map = witness_core::rivet_evidence::RequirementMap::load(&requirement_map)?;
            let flat = map.flatten()?;
            let file = witness_core::rivet_evidence::build_evidence(
                &record,
                &flat,
                "witness rivet-evidence",
                environment.as_deref(),
                commit.as_deref(),
            )?;
            witness_core::rivet_evidence::save_evidence(&file, &output)?;
        }
    }

    Ok(())
}

/// v0.9.10 — scaffold a new witness fixture under `parent/<name>/`.
///
/// Embeds five small text templates: `Cargo.toml`, `src/lib.rs`,
/// `build.sh`, `run.sh`, `.gitignore`. Substitutes `{{NAME}}` for the
/// kebab-case crate name and `{{NAME_SNAKE}}` for the snake-case
/// module name. Writes them with `0644` (or `0755` for the shell
/// scripts) and prints a one-screen "next steps" message.
fn scaffold_fixture(
    parent: &std::path::Path,
    name: &str,
    force: bool,
    all_exports: bool,
) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!(
            "fixture name `{name}` must be ASCII alphanumeric / '-' / '_' (it becomes the crate name)"
        );
    }
    let project_dir = parent.join(name);
    if project_dir.exists() && !force {
        anyhow::bail!(
            "{} already exists (pass --force to overwrite)",
            project_dir.display()
        );
    }

    let snake = name.replace('-', "_");
    let kebab = name.replace('_', "-");

    let (lib_template, run_template) = if all_exports {
        (SCAFFOLD_LIB_RS_ALL_EXPORTS, SCAFFOLD_RUN_SH_ALL_EXPORTS)
    } else {
        (SCAFFOLD_LIB_RS, SCAFFOLD_RUN_SH)
    };

    let cargo_toml = SCAFFOLD_CARGO_TOML
        .replace("{{NAME}}", &kebab)
        .replace("{{NAME_SNAKE}}", &snake);
    let lib_rs = lib_template
        .replace("{{NAME}}", &kebab)
        .replace("{{NAME_SNAKE}}", &snake);
    let build_sh = SCAFFOLD_BUILD_SH
        .replace("{{NAME}}", &kebab)
        .replace("{{NAME_SNAKE}}", &snake);
    let run_sh = run_template
        .replace("{{NAME}}", &kebab)
        .replace("{{NAME_SNAKE}}", &snake);
    let gitignore = SCAFFOLD_GITIGNORE.to_string();

    std::fs::create_dir_all(project_dir.join("src"))?;
    std::fs::write(project_dir.join("Cargo.toml"), cargo_toml)?;
    std::fs::write(project_dir.join("src").join("lib.rs"), lib_rs)?;
    let build_path = project_dir.join("build.sh");
    let run_path = project_dir.join("run.sh");
    std::fs::write(&build_path, build_sh)?;
    std::fs::write(&run_path, run_sh)?;
    std::fs::write(project_dir.join(".gitignore"), gitignore)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = std::fs::metadata(&build_path)?.permissions();
        p.set_mode(0o755);
        std::fs::set_permissions(&build_path, p)?;
        let mut p = std::fs::metadata(&run_path)?.permissions();
        p.set_mode(0o755);
        std::fs::set_permissions(&run_path, p)?;
    }

    // SAFETY-REVIEW: this is the user-facing scaffold output; print to
    // stdout is the intended channel.
    #[allow(clippy::print_stdout)]
    {
        println!("Created witness fixture at {}", project_dir.display());
        println!();
        println!("  cd {}", project_dir.display());
        println!("  ./build.sh         # builds verdict_{snake}.wasm");
        println!("  ./run.sh           # instruments + runs + reports + bundles");
        println!("  witness viz --reports-dir verdict-evidence");
        println!();
        if all_exports {
            println!(
                "v0.11.3 row-per-export shape: 5 no-arg `run_row_*` exports driven by\n  `witness run --invoke-all` auto-discovery; 1/1 decisions full MC/DC."
            );
        } else {
            println!(
                "Single typed-arg export (`is_leap`) driven by 5 years; 1/1 decisions\n  full MC/DC, 2 conditions proved (rustc fuses the third condition)."
            );
        }
    }

    Ok(())
}

/// v0.9.12 — quickstart guide embedded at build time. Lets users on
/// a fresh machine without the repo still run `witness quickstart`
/// and get the full 10-minute walkthrough. Source of truth lives at
/// `docs/quickstart.md`; `build.rs` stages it into OUT_DIR so this
/// `include_str!` does not escape the crate directory (v0.27.1 —
/// the old `../../../docs/...` path broke `cargo publish`, since the
/// package tarball contains only the crate's own files). The
/// crates.io build embeds a short online-pointer fallback instead.
const QUICKSTART_TEXT: &str = include_str!(concat!(env!("OUT_DIR"), "/quickstart.md"));

const SCAFFOLD_CARGO_TOML: &str = r#"[package]
name = "verdict-{{NAME}}"
version = "0.0.0"
edition = "2024"
publish = false
description = "Witness fixture: scaffolded by `witness new`."
license = "Apache-2.0 OR MIT"

# Standalone — not part of any parent workspace. witness instruments
# core modules (wasm32-unknown-unknown produces these); using
# wasm32-wasip2 here would emit a Component witness can't yet
# instrument.
[workspace]

[lib]
crate-type = ["cdylib"]

# debuginfo = true is REQUIRED — DWARF data is what witness uses to
# group br_if branches into source-level decisions. Without it the
# manifest still contains branches, but they don't merge into multi-
# condition Decisions and MC/DC reconstruction degrades to per-
# branch counter coverage.
[profile.release]
debug = true
strip = false
codegen-units = 1
lto = false
panic = "abort"
"#;

const SCAFFOLD_LIB_RS: &str = r#"//! Witness fixture: scaffolded by `witness new {{NAME}}`.
//!
//! Decision under test:  `(year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)`
//!
//! This is the textbook ISO leap-year rule — three short-circuit
//! conditions in mixed AND/OR shape. Modular arithmetic blocks the
//! constant-fold + bitwise-collapse rustc would otherwise apply to
//! plain `(a && b) || c` over bools. Witness reconstructs **one
//! decision with two conditions** (rustc fuses the `% 400 == 0`
//! check into the same `br_if` chain as the first two), and the five
//! rows in run.sh prove independent effect of those two conditions
//! under masking MC/DC (DO-178C accepted).
//!
//! v0.9.11+: this fixture exports a single `is_leap` function and
//! drives it via `--invoke-with-args` (v0.9.6 typed-arg form). That
//! puts the runtime input through the export's parameter rather than
//! `core::hint::black_box`, so DWARF line attribution lands on the
//! predicate's source line (`lib.rs` here) instead of `hint.rs:491`.

#![no_std]

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

/// The decision under test. Marked `#[inline(never)]` so the call
/// site keeps a stable DWARF line entry — without this the inliner
/// fuses the predicate into each invocation and the truth table loses
/// its consistent attribution.
#[inline(never)]
fn is_leap_year(year: u32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

// Single typed-arg export. Drive it from run.sh with
// `--invoke-with-args 'is_leap:2001'` (year passed as i32 → cast to
// u32 inside). The wasm signature is `(param i32) (result i32)`;
// witness reads parameter types from `func.ty()` so no annotation is
// needed in the spec.
#[unsafe(no_mangle)]
pub extern "C" fn is_leap(year: i32) -> i32 {
    is_leap_year(year as u32) as i32
}
"#;

const SCAFFOLD_BUILD_SH: &str = r#"#!/usr/bin/env bash
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

# wasm32-unknown-unknown produces a *core* module (witness's input
# format). wasm32-wasip2 would produce a Component, which witness
# instrument refuses with v0.9.4's preflight error.
TARGET="${TARGET:-wasm32-unknown-unknown}"

cargo build --release --target "$TARGET"
BUILT="target/${TARGET}/release/verdict_{{NAME_SNAKE}}.wasm"
[ -f "$BUILT" ] || { echo "build did not produce $BUILT" >&2; exit 1; }
cp "$BUILT" "$SCRIPT_DIR/verdict_{{NAME_SNAKE}}.wasm"
echo "built: $SCRIPT_DIR/verdict_{{NAME_SNAKE}}.wasm ($(wc -c < "$SCRIPT_DIR/verdict_{{NAME_SNAKE}}.wasm") bytes)"
"#;

const SCAFFOLD_RUN_SH: &str = r#"#!/usr/bin/env bash
# End-to-end pipeline: build → instrument → run → report.
# Expected outcome: 1 decision reconstructed; 2 conditions proved
# under masking MC/DC (rustc fuses the third — see lib.rs comment).
#
# v0.9.11+: also emits the verdict-evidence/{{NAME_SNAKE}}/ layout
# that `witness viz` consumes, so the next step ("./run.sh && witness
# viz --reports-dir verdict-evidence") works without any glue.
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

WITNESS="${WITNESS:-witness}"

./build.sh
"$WITNESS" instrument verdict_{{NAME_SNAKE}}.wasm -o instrumented.wasm
# v0.9.11+: typed-arg form. Each --invoke-with-args call passes one
# i32 to `is_leap`. Five years cover the truth table:
#   2001  → c0=F                      → outcome F
#   2004  → c0=T, c1=T                → outcome T (a&&b carries)
#   2100  → c0=T, c1=F, c2=F          → outcome F
#   2000  → c0=T, c1=F, c2=T          → outcome T (% 400 fused with a&&b)
#   1900  → c0=T, c1=F, c2=F          → outcome F (independent of 2100)
"$WITNESS" run instrumented.wasm \
    --invoke-with-args 'is_leap:2001' \
    --invoke-with-args 'is_leap:2004' \
    --invoke-with-args 'is_leap:2100' \
    --invoke-with-args 'is_leap:2000' \
    --invoke-with-args 'is_leap:1900' \
    -o run.json
"$WITNESS" report --input run.json --format mcdc

# v0.9.11 — emit the bundle layout `witness viz` expects, so a fresh
# user goes from `witness new` → `./run.sh` → `witness viz` with no
# manual glue. Each verdict gets its own subdir under verdict-evidence/.
EVIDENCE_DIR="verdict-evidence/{{NAME_SNAKE}}"
mkdir -p "$EVIDENCE_DIR"
"$WITNESS" report --input run.json --format mcdc-json \
    > "$EVIDENCE_DIR/report.json"
cp instrumented.wasm.witness.json "$EVIDENCE_DIR/manifest.json"
echo
echo "Bundle written under verdict-evidence/. Browse with:"
echo "  witness viz --reports-dir verdict-evidence"
"#;

const SCAFFOLD_GITIGNORE: &str =
    "target/\nCargo.lock\n*.wasm\n*.witness.json\nrun.json\nverdict-evidence/\n";

/// v0.11.3 — alternate scaffold (selected by `--all-exports`). Five
/// no-arg `run_row_*` exports each driving the leap-year predicate
/// with a hardcoded year. The reviewer reads each export name to see
/// which row of the truth table it produces. Pairs with the
/// `--invoke-all` run.sh template that auto-discovers + invokes the
/// exports without needing typed-args specs.
const SCAFFOLD_LIB_RS_ALL_EXPORTS: &str = r#"//! Witness fixture: scaffolded by `witness new --all-exports {{NAME}}`.
//!
//! Decision under test:  `(year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)`
//!
//! Same predicate as the default scaffold; this fixture exposes one
//! no-arg export per row of the truth table instead of a single
//! typed-arg export. `witness run --invoke-all` (v0.11.3+) auto-
//! discovers every `run_row_*` export and invokes it once. Each
//! export embeds its year inside `core::hint::black_box` so the
//! constant doesn't fold and the predicate's branches are reached.
//!
//! When to prefer this shape over the default:
//! - You want one named test case per row, not a typed-args spec
//!   (more obvious in test reports / CI logs).
//! - You're integrating with a harness that calls every export it
//!   finds (the v0.11.3 auto-discovery convention).
//!
//! When to prefer the default `is_leap` shape:
//! - You want DWARF source attribution on the predicate's source
//!   line in `lib.rs` instead of `hint.rs:491` (typed-args lifts the
//!   input through a function parameter, eliminating black_box).

#![no_std]

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

/// The decision under test. Marked `#[inline(never)]` so the call
/// site keeps a stable DWARF line entry — without this the inliner
/// fuses the predicate into each export and the truth table loses
/// its consistent attribution.
#[inline(never)]
fn is_leap_year(year: u32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Helper: run the predicate against a year wrapped in `black_box`.
/// `black_box` blocks the constant-folding pass that would otherwise
/// fold each export into a return-of-constant.
#[inline(never)]
fn check(year: u32) -> i32 {
    is_leap_year(core::hint::black_box(year)) as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn run_row_0() -> i32 { check(2001) } // c0=F                       → F

#[unsafe(no_mangle)]
pub extern "C" fn run_row_1() -> i32 { check(2004) } // c0=T, c1=T                 → T

#[unsafe(no_mangle)]
pub extern "C" fn run_row_2() -> i32 { check(2100) } // c0=T, c1=F, c2=F           → F

#[unsafe(no_mangle)]
pub extern "C" fn run_row_3() -> i32 { check(2000) } // c0=T, c1=F, c2=T           → T

#[unsafe(no_mangle)]
pub extern "C" fn run_row_4() -> i32 { check(1900) } // c0=T, c1=F, c2=F (≠row 2)  → F
"#;

/// v0.11.3 — alternate run.sh that drives the row-per-export shape
/// via `witness run --invoke-all`. The runner auto-discovers every
/// no-arg, non-`__witness_*` export and invokes it once.
const SCAFFOLD_RUN_SH_ALL_EXPORTS: &str = r#"#!/usr/bin/env bash
# End-to-end pipeline (row-per-export shape, v0.11.3+):
#   build → instrument → run --invoke-all → report → bundle.
# Expected outcome: 1 decision reconstructed; 2 conditions proved
# under masking MC/DC (rustc fuses the third — see lib.rs comment).
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

WITNESS="${WITNESS:-witness}"

./build.sh
"$WITNESS" instrument verdict_{{NAME_SNAKE}}.wasm -o instrumented.wasm
# v0.11.3+: --invoke-all auto-discovers every no-arg, non-witness
# export. With this scaffold that's run_row_0..4. No typed-args
# spec needed; reviewers can read row N as `run_row_N`.
"$WITNESS" run instrumented.wasm --invoke-all -o run.json
"$WITNESS" report --input run.json --format mcdc

EVIDENCE_DIR="verdict-evidence/{{NAME_SNAKE}}"
mkdir -p "$EVIDENCE_DIR"
"$WITNESS" report --input run.json --format mcdc-json \
    > "$EVIDENCE_DIR/report.json"
cp instrumented.wasm.witness.json "$EVIDENCE_DIR/manifest.json"
echo
echo "Bundle written under verdict-evidence/. Browse with:"
echo "  witness viz --reports-dir verdict-evidence"
"#;

fn run_viz_export(
    reports_dir: &std::path::Path,
    out: &std::path::Path,
    site_title: Option<&str>,
    source_root: Option<&std::path::Path>,
) -> Result<()> {
    let bin = std::env::var_os("WITNESS_VIZ_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("witness-viz"));
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("--reports-dir")
        .arg(reports_dir)
        .arg("export")
        .arg("--out")
        .arg(out);
    if let Some(s) = site_title {
        cmd.arg("--site-title").arg(s);
    }
    if let Some(sr) = source_root {
        cmd.arg("--source-root").arg(sr);
    }
    let status = cmd.status().map_err(|e| {
        anyhow::anyhow!(
            "failed to spawn witness-viz at '{}': {e}\n  hint: install with `cd crates/witness-viz && cargo install --path .`, or set WITNESS_VIZ_BIN to the binary path.",
            bin.display()
        )
    })?;
    if !status.success() {
        anyhow::bail!("witness-viz export exited with {status}");
    }
    Ok(())
}

fn run_viz_pr_comment(
    base: &std::path::Path,
    head: &std::path::Path,
    out: Option<&std::path::Path>,
) -> Result<()> {
    let bin = std::env::var_os("WITNESS_VIZ_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("witness-viz"));
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("pr-comment")
        .arg("--base")
        .arg(base)
        .arg("--head")
        .arg(head);
    if let Some(o) = out {
        cmd.arg("--out").arg(o);
    }
    let status = cmd.status().map_err(|e| {
        anyhow::anyhow!(
            "failed to spawn witness-viz at '{}': {e}\n  hint: install with `cd crates/witness-viz && cargo install --path .`, or set WITNESS_VIZ_BIN to the binary path.",
            bin.display()
        )
    })?;
    if !status.success() {
        anyhow::bail!("witness-viz pr-comment exited with {status}");
    }
    Ok(())
}

fn run_viz_pages_index(site_dir: &std::path::Path) -> Result<()> {
    let bin = std::env::var_os("WITNESS_VIZ_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("witness-viz"));
    let status = std::process::Command::new(&bin)
        .arg("pages-index")
        .arg("--site-dir")
        .arg(site_dir)
        .status()
        .map_err(|e| {
            anyhow::anyhow!(
                "failed to spawn witness-viz at '{}': {e}\n  hint: install with `cd crates/witness-viz && cargo install --path .`, or set WITNESS_VIZ_BIN to the binary path.",
                bin.display()
            )
        })?;
    if !status.success() {
        anyhow::bail!("witness-viz pages-index exited with {status}");
    }
    Ok(())
}

fn run_viz(reports_dir: &std::path::Path, port: u16, bind: &str) -> Result<()> {
    let bin = std::env::var_os("WITNESS_VIZ_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("witness-viz"));
    let status = std::process::Command::new(&bin)
        .arg("--reports-dir")
        .arg(reports_dir)
        .arg("--port")
        .arg(port.to_string())
        .arg("--bind")
        .arg(bind)
        .status()
        .map_err(|e| {
            anyhow::anyhow!(
                "failed to spawn witness-viz at '{}': {e}\n  hint: install with `cd crates/witness-viz && cargo install --path .`, or set WITNESS_VIZ_BIN to the binary path.",
                bin.display()
            )
        })?;
    if !status.success() {
        anyhow::bail!("witness-viz exited with {status}");
    }
    Ok(())
}

/// `witness recheck` (FEAT-045). Exit 0: no check failed; 1: a check failed;
/// 2: recheck could not run (bad directory, malformed `--expect-key`).
// SAFETY-REVIEW: CLI output channel; `exit` sets the documented exit codes.
#[allow(clippy::print_stdout, clippy::print_stderr, clippy::exit)]
fn run_recheck(
    dir: &std::path::Path,
    expect_key: Option<&std::path::Path>,
    strict: bool,
    write_inventory: bool,
    format: RecheckFormat,
) -> Result<()> {
    use witness::recheck;
    fn cannot_run(e: anyhow::Error) -> ! {
        eprintln!("error: witness recheck could not run: {e:#}");
        std::process::exit(2)
    }
    if write_inventory {
        let n = recheck::write_inventory(dir).unwrap_or_else(|e| cannot_run(e));
        println!(
            "wrote {} ({n} files)",
            dir.join(recheck::INVENTORY_FILE).display()
        );
        return Ok(());
    }
    let key = expect_key
        .map(recheck::ExpectedKey::load)
        .transpose()
        .unwrap_or_else(|e| cannot_run(e));
    let outcome = recheck::recheck(dir, key.as_ref()).unwrap_or_else(|e| cannot_run(e));
    match format {
        RecheckFormat::Text => print!("{}", outcome.to_text()),
        RecheckFormat::Json => println!("{}", serde_json::to_string_pretty(&outcome)?),
    }
    if !outcome.ok {
        std::process::exit(1);
    }
    if strict && !outcome.strict_ok() {
        eprintln!(
            "error: --strict: {} check(s) NOT-CHECKED; a verify command must check every link",
            outcome.summary.not_checked
        );
        std::process::exit(1);
    }
    Ok(())
}

fn init_tracing(verbosity: u8) {
    let level = match verbosity {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    // v0.9.4 — silence walrus's `name-section parse` warning by default.
    // Walrus emits `WARN walrus::module: in name section: function index 0
    // is out of bounds for local` for every well-formed cdylib produced
    // by stable rustc, which makes good output look broken (tester
    // review). At -v or higher we restore the default for diagnostics.
    let walrus_filter = if verbosity >= 1 { "" } else { ",walrus=error" };
    let default_directive = format!("{level}{walrus_filter}");
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_directive)),
        )
        .init();
}

/// End-to-end pipeline implementation for `witness all` / `cargo
/// witness all`. Runs `cargo build`, locates the produced wasm
/// artifact, instruments it, runs it, and prints a report — the
/// manual `cargo build && witness instrument && witness run &&
/// witness report` sequence in one command.
fn run_all(
    manifest_path: &std::path::Path,
    target: &str,
    profile: &str,
    cargo_args: &[String],
    invoke: Vec<String>,
    invoke_with_args: Vec<String>,
    output_dir: &std::path::Path,
) -> Result<()> {
    use std::process::{Command as Cmd, Stdio};

    // 1. cargo build with JSON output so we can find the artifact.
    //
    // We use `--message-format=json-render-diagnostics` (not just
    // `json`) so cargo still streams human-readable diagnostics to
    // stderr; only the structured artifact lines go to our stdout
    // pipe. The user sees a normal build.
    let manifest_file = if manifest_path.is_dir() {
        manifest_path.join("Cargo.toml")
    } else {
        manifest_path.to_path_buf()
    };

    // SAFETY-REVIEW: end-user CLI; stdout/stderr are the intended
    // channels and the wrapper logs are explicitly part of the UX.
    #[allow(clippy::print_stderr)]
    {
        eprintln!("witness all: cargo build --target {target} --profile {profile}");
    }

    let mut cargo = Cmd::new("cargo");
    cargo
        .arg("build")
        .arg("--manifest-path")
        .arg(&manifest_file)
        .arg("--target")
        .arg(target)
        .arg("--profile")
        .arg(profile)
        .arg("--message-format=json-render-diagnostics")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    for arg in cargo_args {
        cargo.arg(arg);
    }
    let cargo_out = cargo
        .output()
        .map_err(|source| anyhow::anyhow!("failed to spawn `cargo build`: {source}"))?;
    if !cargo_out.status.success() {
        anyhow::bail!(
            "cargo build failed (exit {})",
            cargo_out.status.code().unwrap_or(1)
        );
    }

    // 2. Parse the artifact stream to find the produced .wasm. The
    // last cdylib/bin artifact wins (for crates that produce
    // both, the bin is what witness instruments; for cdylib-only
    // crates that's what's there).
    let wasm_path = find_wasm_artifact(&cargo_out.stdout)?;
    #[allow(clippy::print_stderr)]
    {
        eprintln!("  built: {}", wasm_path.display());
    }

    // 3. instrument
    std::fs::create_dir_all(output_dir).map_err(|source| {
        anyhow::anyhow!(
            "failed to create output dir {}: {source}",
            output_dir.display()
        )
    })?;
    let inst_path = output_dir.join("instrumented.wasm");
    witness_core::instrument::instrument_file(&wasm_path, &inst_path)?;
    let manifest_path_inst = witness_core::instrument::Manifest::path_for(&inst_path);
    #[allow(clippy::print_stderr)]
    {
        eprintln!("  instrumented: {}", inst_path.display());
    }

    // 4. run — default to --invoke-all (auto-invoke every no-arg
    // export) when the user hasn't passed any explicit invoke flags.
    // For crates with parameter-taking entry points the user must
    // pass `--invoke-with-args` explicitly; we can't guess values.
    let invoke_all = invoke.is_empty() && invoke_with_args.is_empty();
    let run_output = output_dir.join("run.json");
    witness::run_module(&witness::RunOptions {
        module: &inst_path,
        manifest: manifest_path_inst,
        output: &run_output,
        invoke,
        invoke_with_args,
        call_start: false,
        invoke_all,
        harness: None,
        component_backend: false,
        stub_imports: None,
    })?;
    #[allow(clippy::print_stderr)]
    {
        eprintln!("  ran: {}", run_output.display());
        eprintln!();
    }

    // 5. report — text format on stdout.
    let report = witness_core::report::from_run_file(&run_output)?;
    // SAFETY-REVIEW: stdout is the intended channel for the report.
    #[allow(clippy::print_stdout)]
    {
        println!("{}", report.to_text());
    }
    Ok(())
}

/// Walk cargo's `--message-format=json-render-diagnostics` stdout
/// stream and return the path of the last `.wasm` artifact in any
/// `compiler-artifact` message. cargo emits one artifact line per
/// produced binary; for a typical wasm crate that's a single .wasm
/// file under `target/<triple>/<profile>/`.
fn find_wasm_artifact(stdout_bytes: &[u8]) -> Result<std::path::PathBuf> {
    let mut last_wasm: Option<std::path::PathBuf> = None;
    for line in stdout_bytes.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let v: serde_json::Value = match serde_json::from_slice(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if v.get("reason").and_then(|r| r.as_str()) != Some("compiler-artifact") {
            continue;
        }
        let Some(filenames) = v.get("filenames").and_then(|f| f.as_array()) else {
            continue;
        };
        for f in filenames {
            if let Some(s) = f.as_str()
                && s.ends_with(".wasm")
            {
                last_wasm = Some(std::path::PathBuf::from(s));
            }
        }
    }
    last_wasm.ok_or_else(|| {
        anyhow::anyhow!(
            "no .wasm artifact in cargo build output — the target may not produce wasm \
             (check `crate-type = [\"cdylib\"]` or that the `[[bin]]` is configured for wasm)"
        )
    })
}
