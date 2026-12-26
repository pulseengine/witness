//! REQ-079 — a run whose recording is cut off never passes for a complete one.
//!
//! Up to v0.46.4 nothing noticed the end of the trace memory. `witness run` died in the
//! instrumented program; a harness that caught the aborted call and carried on got its
//! snapshot accepted, and a condition no test shows could read "proved".

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use base64::Engine as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use wasmtime::{Engine, Instance, Module, Store, Val};

const FORMATS: [&str; 6] = [
    "text",
    "json",
    "mcdc",
    "mcdc-json",
    "mcdc-rollup",
    "mcdc-rollup-json",
];
// Inputs of `(a && b) || c`: a is bit 0, b is bit 1, c is bit 2.
const AB: i32 = 0b011;
const C: i32 = 0b100;
const NONE: i32 = 0b000;
const A_C: i32 = 0b101;
/// One page holds 16,380 records and a round with NONE takes 4. After this many rounds there is
/// room for 2 more, and the last call writes 5.
const NEARLY_FULL: i32 = 4_094;

/// How many decisions have their pair of rows for every branch.
fn complete(report: &serde_json::Value) -> usize {
    let decisions = report["decisions"].as_array().unwrap().iter();
    decisions
        .filter(|d| d["status_reason"] == "not_verified")
        .count()
}

struct Bench {
    dir: tempfile::TempDir,
}

impl Bench {
    fn new(pages: &str) -> Self {
        Self::of("three", pages)
    }

    fn of(fixture: &str, pages: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let b = Self { dir };
        let module = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/fixtures/trace-memory/{fixture}.wasm"));
        let o = Command::new(env!("CARGO_BIN_EXE_witness"))
            .args(["instrument", module.to_str().unwrap(), "-o"])
            .arg(b.path("i.wasm"))
            .env("WITNESS_TRACE_PAGES", pages)
            .output()
            .unwrap();
        assert!(o.status.success(), "{o:?}");
        b
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn witness(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_witness"))
            .current_dir(self.dir.path())
            .args(args)
            .output()
            .unwrap()
    }

    /// What a v2 harness would record for these calls.
    fn rows(&self, many: [i32; 5]) -> Vec<serde_json::Value> {
        self.calls(&[
            ("one", &[AB]),
            ("one", &[C]),
            ("one", &[NONE]),
            ("many", &many),
        ])
    }

    /// What a v2 harness records that catches an aborted call and reports 0 for it.
    fn calls(&self, calls: &[(&str, &[i32])]) -> Vec<serde_json::Value> {
        let engine = Engine::default();
        let module = Module::from_file(&engine, self.path("i.wasm")).unwrap();
        let mut store = Store::new(&engine, ());
        let i = Instance::new(&mut store, &module, &[]).unwrap();
        let mut rows = Vec::new();
        for (name, args) in calls {
            for reset in ["__witness_trace_reset", "__witness_row_reset"] {
                let f = i.get_func(&mut store, reset).unwrap();
                f.call(&mut store, &[], &mut []).unwrap();
            }
            let args: Vec<Val> = args.iter().copied().map(Val::I32).collect();
            let mut out = [Val::I32(0)];
            let f = i.get_func(&mut store, name).unwrap();
            let outcome = match f.call(&mut store, &args, &mut out) {
                Err(_) => 0,
                Ok(()) => out[0]
                    .i32()
                    .unwrap_or_else(|| i32::from(out[0].unwrap_i64() != 0)),
            };
            let trace = i.get_memory(&mut store, "__witness_trace").unwrap();
            rows.push(serde_json::json!({
                "name": name, "outcome": outcome, "brvals": {}, "brcnts": {},
                "trace_b64": base64::engine::general_purpose::STANDARD.encode(trace.data(&store)),
            }));
        }
        rows
    }

    /// `witness run` with a harness that hands over this snapshot.
    fn harness(&self, snapshot: &serde_json::Value) -> Output {
        std::fs::write(self.path("s.json"), snapshot.to_string()).unwrap();
        self.witness(&[
            "run",
            "i.wasm",
            "-o",
            "run.json",
            "--harness",
            "cp s.json \"$WITNESS_OUTPUT\"",
        ])
    }

    fn report(&self, format: &str, extra: &[&str]) -> Output {
        let mut args = vec!["report", "--input", "run.json", "--format", format];
        args.extend(extra);
        self.witness(&args)
    }

    fn manifest(&self) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(self.path("i.wasm.witness.json")).unwrap()).unwrap()
    }

    fn mcdc(&self) -> serde_json::Value {
        serde_json::from_slice(&self.report("mcdc-json", &[]).stdout).unwrap()
    }

    /// Every format says so at the top and fails, and nothing counts as full.
    fn assert_incomplete(&self, says: &str) {
        for format in FORMATS {
            for extra in [&[][..], &["--allow-empty"][..]] {
                let o = self.report(format, extra);
                assert_eq!(o.status.code(), Some(1), "{format} {extra:?}");
                let out = String::from_utf8(o.stdout).unwrap();
                let top: String = out.lines().take(2).collect();
                assert!(
                    top.contains("INCOMPLETE") && top.contains(says),
                    "{format}: {top}"
                );
            }
        }
        assert_eq!(complete(&self.mcdc()), 0);
    }
}

fn snapshot(rows: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({
        "schema": "witness-harness-v2", "counters": {}, "rows": rows, "aborted": []
    })
}

/// Change the 32-bit words of the last row's trace header.
fn patch(rows: &mut [serde_json::Value], change: impl Fn(&mut [u32; 4])) {
    let b64 = base64::engine::general_purpose::STANDARD;
    let row = rows.last_mut().unwrap();
    let mut bytes = b64.decode(row["trace_b64"].as_str().unwrap()).unwrap();
    let mut head = [0u32; 4];
    for (w, b) in head.iter_mut().zip(bytes.chunks(4)) {
        *w = u32::from_le_bytes(b.try_into().unwrap());
    }
    change(&mut head);
    for (w, b) in head.iter().zip(bytes.chunks_mut(4)) {
        b.copy_from_slice(&w.to_le_bytes());
    }
    row["trace_b64"] = b64.encode(bytes).into();
}

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

/// The status of b, the condition no complete test of these shows.
fn status_of_b(report: &serde_json::Value) -> String {
    let d = report["decisions"].as_array().unwrap();
    let three = d
        .iter()
        .find(|d| d["conditions"].as_array().unwrap().len() == 3);
    three.unwrap()["conditions"][1]["status"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn a_full_trace_memory_fails_the_run_and_every_report() {
    let b = Bench::new("1");
    let o = b.witness(&[
        "run",
        "i.wasm",
        "-o",
        "run.json",
        "--invoke-with-args",
        "one:3",
        "--invoke-with-args",
        "one:0",
        "--invoke-with-args",
        "many:0,4094,0,0,5",
    ]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(stderr(&o).contains("3 records lost"), "{}", stderr(&o));
    b.assert_incomplete("3 records lost");
}

#[test]
fn the_lost_records_are_counted() {
    let b = Bench::new("1");
    let o = b.harness(&snapshot(b.rows([NONE, NEARLY_FULL + 1_000, NONE, 0, A_C])));
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    b.assert_incomplete("4003 records lost");
}

/// A module instrumented by v0.46.4 aborts at the end of the memory without setting the flag.
#[test]
fn an_older_module_that_aborted_at_the_end_of_the_memory_is_noticed() {
    let b = Bench::new("1");
    let mut rows = b.rows([NONE, NEARLY_FULL, NONE, 0, A_C]);
    patch(&mut rows, |h| (h[2], h[3]) = (0, h[3] & 0xFF00_0000));
    rows.last_mut().unwrap()["outcome"] = 0.into();
    let o = b.harness(&snapshot(rows));
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    b.assert_incomplete("unknown number of records lost");
    assert_eq!(status_of_b(&b.mcdc()), "gap");
}

/// Aborted for another reason, with room to spare: the return record is missing.
#[test]
fn an_aborted_call_is_noticed_although_the_harness_reports_a_value() {
    let b = Bench::new("4");
    let mut rows = b.rows([NONE, 3, NONE, 0, A_C]);
    patch(&mut rows, |h| h[0] -= 4);
    rows.last_mut().unwrap()["outcome"] = 0.into();
    let o = b.harness(&snapshot(rows));
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    b.assert_incomplete("many");
    assert_eq!(status_of_b(&b.mcdc()), "gap");
}

/// The harness names the call but sends no trace, and still reports a value for it.
#[test]
fn the_value_of_a_named_aborted_call_is_not_used() {
    let b = Bench::new("4");
    let mut rows = b.rows([NONE, 3, NONE, 0, A_C]);
    let last = rows.last_mut().unwrap();
    last["trace_b64"] = "".into();
    last["outcome"] = 0.into();
    // a and c true, b false, as the globals of the aborted call show it.
    let ids = &b.manifest()["decisions"][0]["conditions"];
    for (id, v) in ids.as_array().unwrap().iter().zip([1, 0, 1]) {
        last["brvals"][id.to_string()] = v.into();
        last["brcnts"][id.to_string()] = 1.into();
    }
    let mut s = snapshot(rows);
    s["aborted"] = serde_json::json!(["many"]);
    let o = b.harness(&s);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    b.assert_incomplete("many");
    assert_eq!(status_of_b(&b.mcdc()), "gap");
}

/// The rows alone don't show the abort. `a, b` and `c` and nothing set, then a and c with the
/// program ending before the decision's value is known: a made-up value 0 would show b.
#[test]
fn an_abort_the_rows_do_not_show_is_refused_or_named() {
    // Bit 10 ends the program at c; bits 4 and 5 after an inner call that returned.
    for (name, cut) in [("wide", A_C | 1 << 10), ("rec", A_C | 1 << 4 | 1 << 5)] {
        let b = Bench::of("abort", "1");
        let args: [&[i32]; 4] = [&[AB], &[C], &[NONE], &[cut]];
        let mut s = snapshot(b.calls(&args.map(|a| (name, a))));

        // Without the field: refused, nothing written, and the message has the line to add.
        s.as_object_mut().unwrap().remove("aborted");
        let o = b.harness(&s);
        assert_eq!(o.status.code(), Some(1), "{name}: {o:?}");
        assert!(stderr(&o).contains("\"aborted\": []"), "{name}: {o:?}");
        assert!(!b.path("run.json").exists(), "{name}");

        // Named: stored, and not full.
        s["aborted"] = serde_json::json!([name]);
        let o = b.harness(&s);
        assert_eq!(o.status.code(), Some(1), "{name}: {o:?}");
        b.assert_incomplete(name);

        // A harness that is wrong about it is believed, but the call shows nothing about b.
        s["aborted"] = serde_json::json!([]);
        let o = b.harness(&s);
        assert_eq!(o.status.code(), Some(0), "{name}: {o:?}");
        assert_eq!(complete(&b.mcdc()), 0, "{name}");
    }
}

/// a, b and c have their rows, so only the missing part keeps the decision from being complete.
///
/// This used `(a && b) || c` before. That was wrong: witness took the outcome of such a decision
/// from the function's return value, and nothing says that a function returns its decision.
/// Without outcomes no rows can be complete, so the test needs a plain `||`.
#[test]
fn a_decision_with_all_its_rows_is_not_complete_in_an_incomplete_run() {
    let full: [(&str, &[i32]); 4] = [
        ("seen", &[1, 0, 0]),
        ("seen", &[0, 1, 0]),
        ("seen", &[0, 0, 1]),
        ("seen", &[0, 0, 0]),
    ];
    let b = Bench::of("hidden", "1");
    let o = b.harness(&snapshot(b.calls(&full)));
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(complete(&b.mcdc()), 1);

    // A call that sent nothing but its name.
    let mut s = snapshot(b.calls(&full));
    s["aborted"] = serde_json::json!(["step"]);
    let o = b.harness(&s);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    b.assert_incomplete("step");

    // The trace memory full after the decision was shown, without a harness.
    let mut args = vec!["run", "i.wasm", "-o", "run.json"];
    for call in [
        "seen:1,0,0",
        "seen:0,1,0",
        "seen:0,0,1",
        "seen:0,0,0",
        "again:9000",
    ] {
        args.extend(["--invoke-with-args", call]);
    }
    let o = b.witness(&args);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    b.assert_incomplete("records lost");
}

#[test]
fn both_schemas_need_the_list_of_aborted_calls() {
    let b = Bench::new("4");
    let id = b.manifest()["branches"][0]["id"].to_string();
    let mut s = snapshot(b.calls(&[("one", &[AB])]));
    for schema in ["witness-harness-v1", "witness-harness-v2"] {
        s["schema"] = schema.into();
        s["counters"][&id] = 1.into();
        s.as_object_mut().unwrap().remove("aborted");
        let o = b.harness(&s);
        assert_eq!(o.status.code(), Some(1), "{schema}: {o:?}");
        for says in ["no field \"aborted\"", "\"aborted\": []", "didn't return"] {
            assert!(stderr(&o).contains(says), "{schema}: {}", stderr(&o));
        }
        assert!(!b.path("run.json").exists(), "{schema}");
        s["aborted"] = serde_json::json!([]);
        let o = b.harness(&s);
        assert_eq!(o.status.code(), Some(0), "{schema}: {o:?}");
        s["aborted"] = serde_json::json!(["step"]);
        let o = b.harness(&s);
        assert_eq!(o.status.code(), Some(1), "{schema}: {o:?}");
        b.assert_incomplete("step");
        std::fs::remove_file(b.path("run.json")).unwrap();
    }
}

/// LCOV and rivet evidence can't say that something is missing, so there is no file.
#[test]
fn files_for_other_tools_are_not_written_from_an_incomplete_run() {
    let b = Bench::new("4");
    std::fs::write(b.path("map.yaml"), "mappings: []\n").unwrap();
    let lcov = [
        "lcov",
        "--run",
        "run.json",
        "--manifest",
        "i.wasm.witness.json",
        "-o",
        "out",
        "--overview",
        "o.txt",
    ];
    let rivet = [
        "rivet-evidence",
        "--run",
        "run.json",
        "--requirement-map",
        "map.yaml",
        "-o",
        "out",
    ];
    let mut s = snapshot(b.calls(&[("one", &[AB])]));
    for (aborted, code) in [(vec!["step"], 1), (vec![], 0)] {
        s["aborted"] = serde_json::json!(aborted);
        assert_eq!(b.harness(&s).status.code(), Some(code));
        for args in [&lcov[..], &rivet[..]] {
            let o = b.witness(args);
            assert_eq!(o.status.code(), Some(code), "{args:?}: {o:?}");
            assert_eq!(b.path("out").exists(), code == 0, "{args:?}");
            assert_eq!(stderr(&o).contains("INCOMPLETE"), code == 1, "{o:?}");
            if code == 0 {
                std::fs::remove_file(b.path("out")).unwrap();
            }
        }
    }
}

/// No function called: the module has decisions, and none of them ran.
#[test]
fn a_run_without_a_call_fails_and_says_so() {
    let b = Bench::new("4");
    let o = b.witness(&["run", "i.wasm", "-o", "run.json"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(stderr(&o).contains("no function was called"), "{o:?}");
    for format in FORMATS {
        let o = b.report(format, &[]);
        assert_eq!(o.status.code(), Some(1), "{format}: {o:?}");
        let accepted = b.report(format, &["--allow-empty"]);
        assert_eq!(accepted.status.code(), Some(0), "{format}: {accepted:?}");
        let top: String = String::from_utf8(accepted.stdout)
            .unwrap()
            .lines()
            .take(2)
            .collect();
        assert!(top.contains("nothing was measured"), "{format}: {top}");
    }
    for kind in ["coverage", "mcdc"] {
        let o = b.witness(&[
            "predicate",
            "--run",
            "run.json",
            "--module",
            "i.wasm",
            "--kind",
            kind,
            "-o",
            "p.json",
        ]);
        assert_eq!(o.status.code(), Some(1), "{kind}: {o:?}");
        assert!(!b.path("p.json").exists(), "{kind}");
    }
    // A harness that sends no rows.
    let o = b.harness(&snapshot(vec![]));
    assert_eq!(o.status.code(), Some(1), "{o:?}");
}

#[test]
fn a_complete_run_is_accepted() {
    let b = Bench::new("4");
    let o = b.harness(&snapshot(b.rows([NONE, NEARLY_FULL, NONE, 0, A_C])));
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    for format in FORMATS {
        let o = b.report(format, &[]);
        assert_eq!(o.status.code(), Some(0), "{format}: {o:?}");
        assert!(
            !String::from_utf8(o.stdout).unwrap().contains("INCOMPLETE"),
            "{format}"
        );
    }
    assert_eq!(status_of_b(&b.mcdc()), "gap");
}

/// A function was called, but no decision was reached. Up to now every decision got a row
/// without conditions, and that passed for a measurement.
#[test]
fn a_call_that_reaches_no_decision_measures_nothing() {
    let b = Bench::new("4");
    let row = serde_json::json!({
        "name": "one", "outcome": 1, "brvals": {}, "brcnts": {}, "trace_b64": ""
    });
    let o = b.harness(&snapshot(vec![row]));
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    for (extra, code) in [(&[][..], 1), (&["--allow-empty"][..], 0)] {
        let o = b.report("mcdc", extra);
        assert_eq!(o.status.code(), Some(code), "{o:?}");
        let out = String::from_utf8(o.stdout).unwrap();
        assert!(out.contains("nothing was measured"), "{out}");
    }
}

/// An exception leaves a function without a return record. If the module catches exceptions,
/// a missing record is no sign of an aborted call.
#[test]
fn a_module_that_catches_exceptions_is_not_judged_by_its_return_records() {
    for (catching, expected) in [("", false), ("(block $h (try_table (catch_all $h)))", true)] {
        let wat = format!(
            r#"(module (func (export "f") (param i32) (result i32)
                 {catching}
                 (block (br_if 0 (local.get 0)) (return (i32.const 0)))
                 (i32.const 1)))"#
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("m.wasm"), wat::parse_str(wat).unwrap()).unwrap();
        let o = Command::new(env!("CARGO_BIN_EXE_witness"))
            .current_dir(dir.path())
            .args(["instrument", "m.wasm", "-o", "i.wasm"])
            .output()
            .unwrap();
        assert!(o.status.success(), "{o:?}");
        let m = std::fs::read(dir.path().join("i.wasm.witness.json")).unwrap();
        let m: serde_json::Value = serde_json::from_slice(&m).unwrap();
        assert_eq!(m["returns_recorded"].is_null(), expected, "{m}");
    }
}

/// A trace record has 16 bits for the branch. A decision with a larger number gets no row at
/// all, not one made of the last value of each condition. Only the numbers are large here: a
/// module with that many branches takes minutes.
#[test]
fn a_decision_beyond_the_trace_numbers_gets_no_row() {
    for (first, rows) in [(100, 1), (0xFFFE, 1), (0xFFFF, 0), (0x1_0000, 0)] {
        let b = Bench::new("4");
        let mut m = b.manifest();
        let mut branch = m["branches"][0].clone();
        for id in [first, first + 1] {
            branch["id"] = id.into();
            m["branches"].as_array_mut().unwrap().push(branch.clone());
        }
        let d = m["decisions"].as_array_mut().unwrap();
        d.truncate(1);
        d[0]["conditions"] = serde_json::json!([first, first + 1]);
        std::fs::write(b.path("i.wasm.witness.json"), m.to_string()).unwrap();
        let ids = |v: u32| serde_json::json!({ first.to_string(): v, (first + 1).to_string(): v });
        let row = serde_json::json!({
            "name": "one", "outcome": 1, "brvals": ids(1), "brcnts": ids(1), "trace_b64": ""
        });
        let o = b.harness(&snapshot(vec![row]));
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        let table = &b.mcdc()["decisions"][0]["truth_table"];
        assert_eq!(table.as_array().unwrap().len(), rows, "{first}: {table}");
    }
}

/// No call shows what `b` does, neither in the built-in runner nor through a harness.
fn assert_b_is_a_gap(b: &Bench, calls: &[&[i32]]) {
    let mut args = vec![
        "run".to_string(),
        "i.wasm".into(),
        "-o".into(),
        "run.json".into(),
    ];
    for c in calls {
        let c: Vec<String> = c.iter().map(i32::to_string).collect();
        args.extend(["--invoke-with-args".into(), format!("run={}", c.join(","))]);
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let o = b.witness(&args);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(status_of_b(&b.mcdc()), "gap", "{}", b.mcdc());

    let calls: Vec<(&str, &[i32])> = calls.iter().map(|c| ("run", *c)).collect();
    let o = b.harness(&snapshot(b.calls(&calls)));
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(status_of_b(&b.mcdc()), "gap", "{}", b.mcdc());
}

/// `c` throws, the caller catches it and returns 0. The decision never had a value.
#[test]
fn a_decision_left_by_an_exception_gets_no_outcome() {
    let b = Bench::of("thrown", "4");
    assert_b_is_a_gap(&b, &[&[1, 1, 0], &[0, 0, 0], &[0, 0, 1], &[1, 0, 2]]);
}

/// The exported function returns `f(a, b, c) & d`, and `f` has no return record of its own.
#[test]
fn the_result_of_the_exported_call_is_not_the_outcome() {
    let b = Bench::of("borrowed", "4");
    let calls: [&[i32]; 4] = [&[1, 1, 0, 1], &[0, 0, 0, 1], &[0, 0, 1, 1], &[1, 0, 1, 0]];
    assert_b_is_a_gap(&b, &calls);
}

/// The same calls from a harness that ships no trace, only the globals and the result.
#[test]
fn a_row_without_trace_does_not_borrow_the_result() {
    let b = Bench::new("4");
    let ids = b.manifest()["decisions"][0]["conditions"].clone();
    let row = |values: [Option<u32>; 3], count: u32, outcome: i32| {
        let mut r = serde_json::json!({
            "name": "one", "outcome": outcome, "brvals": {}, "brcnts": {}, "trace_b64": ""
        });
        for (id, v) in ids.as_array().unwrap().iter().zip(values) {
            r["brvals"][id.to_string()] = v.unwrap_or(0).into();
            r["brcnts"][id.to_string()] = if v.is_some() { count } else { 0 }.into();
        }
        r
    };
    let (t, f) = (Some(1), Some(0));
    let rows = |count| {
        vec![
            row([t, t, None], count, 1),
            row([t, f, f], count, 1),
            row([f, None, t], count, 1),
            row([f, None, f], count, 0),
            row([t, f, t], count, 0),
        ]
    };
    for (count, expected) in [(1, 5), (2, 0)] {
        let o = b.harness(&snapshot(rows(count)));
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        let r = b.mcdc();
        assert_eq!(complete(&r), 0, "{r}");
        let table = r["decisions"][0]["truth_table"].as_array().unwrap();
        assert_eq!(table.len(), expected, "{r}");
        assert!(table.iter().all(|r| r["outcome"].is_null()), "{r}");
    }
}

/// `hidden` has a third condition inside a `try_table` body that witness doesn't list. Its
/// decision was full without it. `seen` is measured completely.
///
/// `seen` was `(a && b) || c` before and expected to be full. That was wrong: its outcomes were
/// only the function's return value. It is a plain `||` now, whose outcomes witness can derive.
#[test]
fn a_function_with_branches_inside_try_table_is_not_measured() {
    let b = Bench::of("hidden", "4");
    let run = |calls: &[&str]| {
        let mut args = vec!["run", "i.wasm", "-o", "run.json"];
        for c in calls {
            args.extend(["--invoke-with-args", c]);
        }
        let o = b.witness(&args);
        assert_eq!(o.status.code(), Some(0), "{o:?}");
    };
    let hidden = ["hidden=1,1,1", "hidden=1,0,1", "hidden=0,1,1"];
    let seen = ["seen=1,0,0", "seen=0,1,0", "seen=0,0,1", "seen=0,0,0"];

    run(&hidden);
    let o = b.report("mcdc", &[]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    let out = String::from_utf8(o.stdout).unwrap();
    assert!(
        out.starts_with("NOT MEASURED: 1 function(s): hidden"),
        "{out}"
    );

    run(&[&hidden[..], &seen[..]].concat());
    let r = b.mcdc();
    assert_eq!(complete(&r), 1, "{r}");
    assert_eq!(r["overall"]["decisions_total"], 2, "{r}");
    for d in r["decisions"].as_array().unwrap() {
        let of_hidden = d["conditions"].as_array().unwrap().len() == 2;
        assert_eq!(d["status_reason"] == "not_measured", of_hidden, "{d}");
        assert_eq!(d["status_reason"] == "not_verified", !of_hidden, "{d}");
    }
    for format in FORMATS {
        let o = b.report(format, &[]);
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        let out = String::from_utf8(o.stdout).unwrap();
        assert!(out.contains("try_table"), "{format}: {out}");
    }
}

/// Only branches make a function with a `try` or `try_table` unmeasured.
#[test]
fn a_try_without_branches_changes_nothing() {
    let plain = "(block (br_if 0 (local.get 0)))";
    for (inside, hidden) in [
        ("(block $h (try_table (catch_all $h) (nop)))", 0),
        (
            "(block $h (try_table (catch_all $h) (br_if $h (local.get 0))))",
            1,
        ),
        ("try nop catch_all nop end", 0),
        ("try nop catch_all local.get 0 if end end", 1),
        ("(block $n (drop (br_on_null $n (ref.null func))))", 1),
    ] {
        let wat = format!(
            "(module (func (export \"f\") (param i32) {inside} {plain}) (func (param i32) {plain}))"
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("m.wasm"), wat::parse_str(wat).unwrap()).unwrap();
        let o = Command::new(env!("CARGO_BIN_EXE_witness"))
            .current_dir(dir.path())
            .args(["instrument", "m.wasm", "-o", "i.wasm"])
            .output()
            .unwrap();
        assert!(o.status.success(), "{inside}: {o:?}");
        let m = std::fs::read(dir.path().join("i.wasm.witness.json")).unwrap();
        let m: serde_json::Value = serde_json::from_slice(&m).unwrap();
        let n = m["hidden_branches"].as_object().map_or(0, |h| h.len());
        assert_eq!(n, hidden, "{inside}: {m}");
        assert_eq!(m["branches"].as_array().unwrap().len(), 2, "{inside}");
    }
}

/// Every report with a condition that isn't verified starts with what witness can say.
///
/// Before, only a report with a full decision had a warning, and `seen` was `(a && b) || c`.
/// Both were wrong: no decision may count as full (#358), and the outcomes of that decision were
/// only the function's return value. One row is no pair, so the last case has no such condition.
#[test]
fn a_report_says_first_what_it_does_not_verify() {
    let b = Bench::of("hidden", "4");
    let calls = ["seen=1,0,0", "seen=0,1,0", "seen=0,0,1", "seen=0,0,0"];
    for (n, some) in [(4, true), (1, false)] {
        let mut args = vec!["run", "i.wasm", "-o", "run.json"];
        for c in &calls[..n] {
            args.extend(["--invoke-with-args", c]);
        }
        let o = b.witness(&args);
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        for format in FORMATS.iter().filter(|f| f.starts_with("mcdc")) {
            let o = b.report(format, &[]);
            assert_eq!(o.status.code(), Some(0), "{o:?}");
            let out = String::from_utf8(o.stdout).unwrap();
            assert_eq!(
                out.contains("NOT VERIFIED: witness shows"),
                some,
                "{format}: {out}"
            );
        }
        assert_eq!(b.mcdc()["not_verified"].is_string(), some);
    }
}
