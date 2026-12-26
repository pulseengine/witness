//! REQ-079 — `witness report` fails when there is nothing to report on.
//!
//! rustc 1.99 and later compile the decisions of `triangle` and `state_guard` to
//! arithmetic (#268). witness then finds no decision, and until v0.46.4 the MC/DC report
//! said `0/0` and exited with 0, so a gate that only counts gaps passed.
//! The modules in `fixtures/no-decisions` are those two verdicts, built with both compilers.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MCDC: [&str; 4] = ["mcdc", "mcdc-json", "mcdc-rollup", "mcdc-rollup-json"];
const BRANCHES: [&str; 2] = ["text", "json"];

fn witness(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_witness"))
        .args(args)
        .output()
        .unwrap()
}

/// Instrument and run a fixture; the run record and the directory that holds it.
fn run_record(name: &str) -> (tempfile::TempDir, PathBuf) {
    let module = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/no-decisions")
        .join(format!("{name}.wasm"));
    let dir = tempfile::tempdir().unwrap();
    let instrumented = dir.path().join("i.wasm");
    let record = dir.path().join("run.json");
    for args in [
        vec![
            "instrument",
            module.to_str().unwrap(),
            "-o",
            instrumented.to_str().unwrap(),
        ],
        vec![
            "run",
            instrumented.to_str().unwrap(),
            "--invoke-all",
            "-o",
            record.to_str().unwrap(),
        ],
    ] {
        let o = witness(&args);
        assert!(o.status.success(), "{args:?}: {o:?}");
    }
    (dir, record)
}

fn report(record: &Path, format: &str, extra: &[&str]) -> Output {
    let mut args = vec!["report", "--input", record.to_str().unwrap()];
    args.extend(["--format", format]);
    args.extend(extra);
    witness(&args)
}

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

#[test]
fn a_report_without_decisions_exits_1_and_says_why() {
    for name in ["triangle-rustc-1.99.1", "state_guard-rustc-1.99.1"] {
        let (_dir, record) = run_record(name);
        for format in MCDC {
            let o = report(&record, format, &[]);
            assert_eq!(o.status.code(), Some(1), "{name}, {format}: {o:?}");
            let e = stderr(&o);
            assert!(e.contains("no decisions found"), "{name}, {format}: {e}");
            assert!(e.contains("--allow-empty"), "{name}, {format}: {e}");
        }
        for format in BRANCHES {
            let o = report(&record, format, &[]);
            assert_eq!(o.status.code(), Some(1), "{name}, {format}: {o:?}");
            assert!(stderr(&o).contains("no branches found"), "{name}, {format}");
        }
    }
}

/// The report itself is still written, so a bundle keeps it, and is the same either way.
#[test]
fn the_report_is_written_and_the_option_accepts_it() {
    let (_dir, record) = run_record("triangle-rustc-1.99.1");
    for format in MCDC.into_iter().chain(BRANCHES) {
        let refused = report(&record, format, &[]);
        let allowed = report(&record, format, &["--allow-empty"]);
        assert_eq!(allowed.status.code(), Some(0), "{format}: {allowed:?}");
        assert!(!allowed.stdout.is_empty(), "{format}");
        assert_eq!(refused.stdout, allowed.stdout, "{format}");
        let out = String::from_utf8(allowed.stdout).unwrap();
        let top: String = out.lines().take(2).collect();
        assert!(top.contains("nothing was measured"), "{format}: {out}");
        assert!(
            !out.contains("0/0") && !out.contains("100"),
            "{format}: {out}"
        );
    }
}

#[test]
fn a_report_with_decisions_still_exits_0() {
    for name in ["triangle-rustc-1.98.1", "state_guard-rustc-1.98.1"] {
        let (_dir, record) = run_record(name);
        for format in MCDC.into_iter().chain(BRANCHES) {
            let o = report(&record, format, &[]);
            assert_eq!(o.status.code(), Some(0), "{name}, {format}: {o:?}");
        }
    }
}

/// `predicate` for a run record made by [`run_record`]; also the path it writes to.
fn predicate(record: &Path, kind: &str, extra: &[&str]) -> (Output, PathBuf) {
    let out = record.with_file_name(format!("{kind}.json"));
    let module = record.with_file_name("i.wasm");
    let mut args = vec!["predicate", "--run", record.to_str().unwrap()];
    args.extend(["--module", module.to_str().unwrap(), "--kind", kind]);
    args.extend(["-o", out.to_str().unwrap()]);
    args.extend(extra);
    (witness(&args), out)
}

/// A signature on a result that says nothing is the worst case: it vouches for it.
#[test]
fn nothing_is_signed_without_the_option() {
    for kind in ["coverage", "mcdc"] {
        let (_dir, record) = run_record("triangle-rustc-1.99.1");
        let (o, statement) = predicate(&record, kind, &["--allow-empty"]);
        assert_eq!(o.status.code(), Some(0), "{kind}: {o:?}");
        let [secret, public, envelope] =
            ["sk", "pk", "e.json"].map(|n| record.with_file_name(n).to_str().unwrap().to_string());
        let o = witness(&["keygen", "--secret", &secret, "--public", &public]);
        assert!(o.status.success(), "{o:?}");
        let mut args = vec!["attest", "--predicate", statement.to_str().unwrap()];
        args.extend(["--secret-key", &secret, "-o", &envelope]);
        let o = witness(&args);
        assert_eq!(o.status.code(), Some(1), "{kind}: {o:?}");
        assert!(stderr(&o).contains("not signed"), "{kind}: {o:?}");
        assert!(stderr(&o).contains("--allow-empty"), "{kind}: {o:?}");
        assert!(!Path::new(&envelope).exists(), "{kind}");
        args.push("--allow-empty");
        let o = witness(&args);
        assert_eq!(o.status.code(), Some(0), "{kind}: {o:?}");
        assert!(Path::new(&envelope).exists(), "{kind}");
    }
}

#[test]
fn no_predicate_is_written_without_the_option() {
    for (kind, says) in [("coverage", "no branches"), ("mcdc", "no decisions")] {
        let (_dir, record) = run_record("triangle-rustc-1.99.1");
        let (o, statement) = predicate(&record, kind, &[]);
        assert_eq!(o.status.code(), Some(1), "{kind}: {o:?}");
        assert!(stderr(&o).contains(says), "{kind}: {o:?}");
        assert!(!statement.exists(), "{kind}");
        let (_dir, record) = run_record("triangle-rustc-1.98.1");
        let (o, statement) = predicate(&record, kind, &[]);
        assert_eq!(o.status.code(), Some(0), "{kind}: {o:?}");
        assert!(statement.exists(), "{kind}");
    }
}

/// A v1 harness names no calls. For a module without a branch that must not end the run:
/// only the report can take `--allow-empty`.
#[test]
fn a_counters_only_harness_can_run_a_module_without_branches() {
    let (_dir, record) = run_record("triangle-rustc-1.99.1");
    let module = record.with_file_name("i.wasm");
    let command =
        r#"echo '{"schema":"witness-harness-v1","counters":{},"aborted":[]}' > "$WITNESS_OUTPUT""#;
    let mut args = vec!["run", module.to_str().unwrap(), "--harness", command];
    args.extend(["-o", record.to_str().unwrap()]);
    let o = witness(&args);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(report(&record, "text", &[]).status.code(), Some(1));
    let accepted = report(&record, "text", &["--allow-empty"]);
    assert_eq!(accepted.status.code(), Some(0), "{accepted:?}");
}
