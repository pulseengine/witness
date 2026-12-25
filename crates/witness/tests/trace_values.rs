//! A condition is true when its value is not 0, whatever the value is. The value of a whole
//! decision is 0 or 1, and nothing else.
//!
//! wasm branches on any 32-bit integer. A trace record has one byte for the value, and up to
//! v0.46 the raw integer was shifted into the record: 256 and 512 changed the record's kind,
//! so the condition disappeared, and 65536 was recorded as false.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::path::Path;
use std::process::Command;

fn witness(dir: &Path, args: &[&str]) -> Vec<u8> {
    let o = Command::new(env!("CARGO_BIN_EXE_witness"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "{args:?}: {o:?}");
    o.stdout
}

/// The MC/DC report of these calls of `raw.wasm`.
fn report(calls: &[String]) -> String {
    report_of("raw.wasm", calls)
}

fn report_of(module: &str, calls: &[String]) -> String {
    report_as("mcdc-json", module, calls)
}

fn report_as(format: &str, module: &str, calls: &[String]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let module = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/trace-memory")
        .join(module);
    let module = module.to_str().unwrap();
    witness(dir.path(), &["instrument", module, "-o", "i.wasm"]);
    let mut args = vec!["run", "i.wasm", "-o", "run.json"];
    for c in calls {
        args.extend(["--invoke-with-args", c]);
    }
    witness(dir.path(), &args);
    let r = witness(
        dir.path(),
        &["report", "--input", "run.json", "--format", format],
    );
    String::from_utf8(r).unwrap()
}

/// Bits 1, 8, 9, 16 and 31, and all bits: the last two are negative numbers in wasm.
const VALUES: [i32; 8] = [2, 255, 256, 512, 768, 65_536, i32::MIN, -1];

/// For how many conditions the one decision that was executed has its pair of rows.
fn status(report: &str) -> String {
    let r: serde_json::Value = serde_json::from_str(report).unwrap();
    let mut ran = r["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| !d["truth_table"].as_array().unwrap().is_empty());
    let d = ran.next().unwrap();
    assert!(ran.next().is_none(), "one decision ran: {report}");
    let conditions = d["conditions"].as_array().unwrap();
    let seen = conditions.iter().filter(|c| c["reason"] == "not_verified");
    match seen.count() {
        0 => "no pair",
        n if n == conditions.len() && d["status_reason"] == "not_verified" => "every pair",
        _ => "some pairs",
    }
    .to_string()
}

#[test]
fn every_integer_but_0_is_a_true_condition() {
    let or2 = |t: i32| [(0, 0), (0, t), (t, 0)].map(|(x, y)| format!("or2={x},{y}"));
    let expected = report(&or2(1));
    assert_eq!(status(&expected), "every pair", "{expected}");
    for t in VALUES {
        assert_eq!(report(&or2(t)), expected, "{t}");
    }
}

/// By hand: a || b is true in all three tests, so nothing is shown for a or b.
///
///     a b | a || b
///     F T |   T
///     T - |   T
///     F T |   T      b is 65536
///
/// v0.46.4 recorded F F -> F for the last one and reported `full_mcdc`.
#[test]
fn a_decision_that_was_never_false_is_not_full() {
    let r = report(&["or2=0,1", "or2=1,0", "or2=0,65536"].map(String::from));
    assert_eq!(status(&r), "no pair", "{r}");
}

/// Nothing says that a function returns the value of its decision, whatever it returns. So
/// the rows of a decision made of `&&` and `||` have no outcome and show nothing.
///
/// Before, this test expected a full decision when the function returned 1, and no outcome only
/// for other numbers. That was wrong: a 1 can just as well come from something else, as in
/// `other.rs`, and then the rows show the wrong decision.
#[test]
fn the_result_of_a_function_is_no_outcome_of_a_mixed_decision() {
    let mixed3 =
        |t: i32| ["1,1,0", "0,0,0", "0,0,1", "1,0,0"].map(|inputs| format!("mixed3={inputs},{t}"));
    for t in [1].into_iter().chain(VALUES) {
        let r = report(&mixed3(t));
        assert_eq!(status(&r), "no pair", "{t}: {r}");
        let r: serde_json::Value = serde_json::from_str(&r).unwrap();
        let rows = r["decisions"].as_array().unwrap().iter();
        let rows = rows.flat_map(|d| d["truth_table"].as_array().unwrap());
        let outcomes: Vec<_> = rows.map(|row| row["outcome"].as_bool()).collect();
        assert_eq!(outcomes, [None; 4], "{t}");
    }
}

/// `a && b && matches!(c, 1 | 4 | 7)`, returned as `Option<bool>`: false in all four calls.
/// For c = 0 the function returns 0x10100, `Some(false)` with bits left over above it.
#[test]
fn a_false_decision_with_bits_left_over_shows_nothing() {
    let r = report_of(
        "option.wasm",
        &["-1,4,0", "-1,0,0", "0,4,0", "-1,4,9"].map(|a| format!("call={a}")),
    );
    assert!(r.contains("\"evaluated\""), "{r}");
    assert!(!r.contains("\"not_verified\""), "{r}");
    assert!(!r.contains("\"outcome\": true"), "{r}");
}

/// Every row of `a && b && c`, returned in eight types, against the real value: how many rows say
/// true, say false, and are wrong. The decision is true in one of the eight calls.
///
/// v0.46.4 had only the array wrong. A type that becomes wrong is a regression.
#[test]
fn no_row_contradicts_the_real_value() {
    let expected = [
        ("bool", 1, 7, 0),
        ("option", 0, 6, 0),
        ("result", 0, 6, 0),
        ("small", 1, 7, 0),
        ("one", 1, 7, 0),
        ("tuple", 0, 0, 0),
        ("pair", 0, 0, 0),
        // Known fault: the number beside the decision is the lowest byte of the returned word,
        // and it is 1 here. Remove this line's wrong rows when that is repaired.
        ("array", 6, 0, 6),
    ];
    let inputs = [7, 6, 5, 4, 3, 2, 1, 0].map(|i: i32| (i >> 2 & 1, i >> 1 & 1, i & 1));
    for (name, says_true, says_false, wrong) in expected {
        let calls = inputs.map(|(a, b, c)| format!("t_{name}={},{},{c},1", -a, 4 * b));
        let r: serde_json::Value =
            serde_json::from_str(&report_of("returns.wasm", &calls)).unwrap();
        let decisions = r["decisions"].as_array().unwrap().iter();
        let rows: Vec<_> = decisions
            .flat_map(|d| d["truth_table"].as_array().unwrap())
            .map(|row| (row["row_id"].as_u64().unwrap(), row["outcome"].as_bool()))
            .collect();
        let count = |f: &dyn Fn(u64, bool) -> bool| {
            let known = rows.iter().filter_map(|&(id, o)| Some((id, o?)));
            known.filter(|&(id, o)| f(id, o)).count()
        };
        // Only the first call, 1 1 1, makes the decision true.
        let found = (
            rows.len(),
            count(&|_, o| o),
            count(&|_, o| !o),
            count(&|id, o| o != (id == 0)),
        );
        assert_eq!(found, (8, says_true, says_false, wrong), "{name}");
    }
}

/// `if (a && b) || c { .. }` in a function that returns something else, here `ready`.
///
///     a b c | decision | ready
///     T T - |    T     |   1
///     F - T |    T     |   0
///     T F T |    T     |   0
///     T F F |    F     |   1
///
/// By hand: the decision is false only with a true, so nothing shows a. Read as the result,
/// `ready` gives every condition a pair, and v0.46.4 reported `full_mcdc`.
///
/// EXPECTED TO FAIL (#358, to be repaired in v0.47.0): witness no longer reads `ready`, but the
/// compiler turned the comparisons round, so witness takes this decision for a plain `||` and
/// derives the outcomes T F F T. With them every condition seems to have a pair. When this is
/// repaired the assertion holds, this test turns red, and `should_panic` has to go.
#[test]
#[should_panic(expected = "left: \"every pair\"")]
fn a_function_that_returns_something_else_gives_no_outcome() {
    let r = report_of(
        "other.wasm",
        &["9,9,0,1", "0,0,9,0", "9,0,9,0", "9,0,0,1"].map(|a| format!("other={a}")),
    );
    assert_eq!(status(&r), "no pair", "{r}");
}

/// `if a > 5 || b > 5 { .. }`, with the outcomes by hand:
///
///     a b | decision | witness derives
///     F F |    F     |   T
///     F T |    T     |   F
///     T - |    T     |   T
///
/// The compiler turned the last comparison round (#358). Until that is repaired, no output may
/// name a pair of rows or a proof, and each one has to say that its outcomes can be wrong.
#[test]
fn a_wrong_outcome_is_labelled_and_proves_nothing() {
    const LABEL: &str = "result as witness derived it from the branches; it can be wrong";
    let calls = ["or2=0,0", "or2=0,9", "or2=9,0"].map(String::from);
    let json = report_of("turned.wasm", &calls);
    let r: serde_json::Value = serde_json::from_str(&json).unwrap();
    let d = &r["decisions"][0];
    let rows = d["truth_table"].as_array().unwrap().iter();
    let outcomes: Vec<_> = rows.map(|row| row["outcome"].as_bool()).collect();
    assert_eq!(outcomes, [Some(true), Some(false), Some(true)], "{r}");
    assert_eq!(d["outcome_note"], LABEL, "{r}");

    let text = report_as("mcdc", "turned.wasm", &calls);
    assert!(text.contains(&format!("truth table ({LABEL}):")), "{text}");
    for out in [&json, &text] {
        for word in [
            "pair",
            "differ",
            "proved via",
            "\"proved\"",
            "\"full_mcdc\"",
        ] {
            assert!(!out.contains(word), "{word:?} in {out}");
        }
    }
    assert_eq!(r["overall"]["conditions_proved"], 0, "{r}");
    assert_eq!(r["overall"]["decisions_full_mcdc"], 0, "{r}");
}

#[test]
fn a_64_bit_condition_counts_with_all_its_bits() {
    let wide2 = |t: i64| [(0, 0), (0, t), (t, 0)].map(|(x, y)| format!("wide2={x},{y}"));
    let expected = report(&wide2(1));
    assert_eq!(status(&expected), "every pair", "{expected}");
    for t in [256, 65_536, 1 << 31, 1 << 32, 1 << 40, i64::MIN, -1] {
        assert_eq!(report(&wide2(t)), expected, "{t}");
    }
}

/// The fault is in the module, so a module instrumented by v0.46.4 still has it when this
/// version runs it. `raw-v0.46.4.wasm` was written by the released v0.46.4 from `raw.wasm`.
#[test]
fn a_module_from_v0_46_4_is_refused_and_never_full() {
    let dir = tempfile::tempdir().unwrap();
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trace-memory");
    for name in ["raw-v0.46.4.wasm", "raw-v0.46.4.wasm.witness.json"] {
        std::fs::copy(from.join(name), dir.path().join(name)).unwrap();
    }
    let run = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_witness"));
        c.current_dir(dir.path()).args(args).output().unwrap()
    };
    let mut args = vec!["run", "raw-v0.46.4.wasm", "-o", "run.json"];
    for c in ["or2=0,1", "or2=1,0", "or2=0,65536"] {
        args.extend(["--invoke-with-args", c]);
    }
    let o = run(&args);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("Instrument the module again"));

    let mcdc = |file: &str| {
        run(&[
            "report",
            "--input",
            file,
            "--format",
            "mcdc-json",
            "--allow-empty",
        ])
    };
    let check = |file: &str| {
        let o = mcdc(file);
        assert_eq!(o.status.code(), Some(1), "{o:?}");
        let r: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        let ds = r["decisions"].as_array().unwrap();
        assert!(
            ds.iter().all(|d| d["status_reason"] != "not_verified"),
            "{r}"
        );
        assert!(r["incomplete"].as_str().unwrap().contains("v0.46.4"), "{r}");
    };
    check("run.json");
    // The branch counts are right, so the branch report stays usable.
    assert!(run(&["report", "--input", "run.json"]).status.success());
    // Merged, and as v0.46.4 itself would have left the record.
    let o = run(&["merge", "run.json", "run.json", "-o", "merged.json"]);
    assert!(o.status.success(), "{o:?}");
    check("merged.json");
}

/// The old module with the manifest of a new one: the recording itself says what wrote it.
#[test]
fn an_old_module_with_a_new_manifest_is_refused_too() {
    let dir = tempfile::tempdir().unwrap();
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trace-memory");
    let raw = from.join("raw.wasm");
    witness(
        dir.path(),
        &["instrument", raw.to_str().unwrap(), "-o", "i.wasm"],
    );
    std::fs::copy(from.join("raw-v0.46.4.wasm"), dir.path().join("i.wasm")).unwrap();
    let mut args = vec!["run", "i.wasm", "-o", "run.json"];
    for c in ["or2=0,1", "or2=1,0", "or2=0,65536"] {
        args.extend(["--invoke-with-args", c]);
    }
    let run = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_witness"));
        c.current_dir(dir.path()).args(args).output().unwrap()
    };
    let report = ["report", "--input", "run.json", "--format", "mcdc"];
    for o in [run(&args), run(&report)] {
        assert_eq!(o.status.code(), Some(1), "{o:?}");
    }
}
