//! witness measures branches of the module and can't tell whether every condition of the
//! source was shown. So no output may call a condition proved or a decision full, and what
//! isn't verified counts as a gap. The formats come from `--help`: a new one is covered too.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use base64::Engine as _;
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Command, Output};

struct Bench(tempfile::TempDir);

impl Bench {
    /// `(a && b) || c`, called so that every branch condition has its pair of rows. Up to
    /// v0.46.4 this was a full decision. Two call sites, so that there are views per context.
    fn new() -> Self {
        let b = Self(tempfile::tempdir().unwrap());
        let module =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trace-memory/three.wasm");
        b.ok(&["instrument", module.to_str().unwrap(), "-o", "i.wasm"]);
        let mut run = vec!["run", "i.wasm", "-o", "run.json"];
        for call in ["one:3", "one:4", "one:0", "one:5", "one:1"] {
            run.extend(["--invoke-with-args", call]);
        }
        b.ok(&run);
        let mut record: Value = serde_json::from_str(&b.read("run.json")).unwrap();
        let rows = record["decisions"][0]["rows"].as_array_mut().unwrap();
        for (row, outcome) in rows.iter_mut().zip([true, true, false, true, false]) {
            row["outcome"] = json!(outcome);
            row["inline_context"] = json!({"call_file": "a.rs", "call_line": 1});
        }
        let mut second = rows.clone();
        for row in &mut second {
            row["row_id"] = json!(row["row_id"].as_u64().unwrap().saturating_add(5));
            row["inline_context"] = json!({"call_file": "b.rs", "call_line": 2});
        }
        rows.extend(second);
        std::fs::write(b.0.path().join("run.json"), record.to_string()).unwrap();
        b
    }

    fn witness(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_witness"))
            .current_dir(self.0.path())
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.witness(args);
        assert!(o.status.success(), "{args:?}: {o:?}");
        String::from_utf8(o.stdout).unwrap()
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.path().join(name)).unwrap()
    }

    fn report(&self, format: &str) -> String {
        self.ok(&["report", "--input", "run.json", "--format", format])
    }

    fn predicate(&self, schema: &str) -> Value {
        self.ok(&[
            "predicate",
            "--run",
            "run.json",
            "--module",
            "i.wasm",
            "--kind",
            "mcdc",
            "--mcdc-schema",
            schema,
            "-o",
            "p.json",
        ]);
        serde_json::from_str(&self.read("p.json")).unwrap()
    }
}

/// The values clap lists for `option` in the help of `command`.
fn values_of(b: &Bench, command: &str, option: &str) -> Vec<String> {
    let help = b.ok(&[command, "--help"]);
    // The description may name the option as well: take the line that defines it.
    let part = help.split(&format!("{option} <")).nth(1).unwrap();
    let part = part.split("[default").next().unwrap();
    let values: Vec<String> = part
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- ")?.split(':').next())
        .map(str::to_string)
        .collect();
    assert!(values.len() >= 2, "{command} {option}: {values:?}");
    values
}

/// Every claim in a text: a number above 0 before "proved" or "full", "100 %", the old words.
fn claims_in_text(text: &str) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let above_zero = |w: &str| {
        let first = w.trim_start_matches('(').split('/').next().unwrap_or("");
        first.parse::<u64>().is_ok_and(|n| n > 0)
    };
    let mut found: Vec<String> = words
        .windows(2)
        .filter(|w| above_zero(w[0]) && (w[1].starts_with("proved") || w[1].starts_with("full")))
        .map(|w| w.join(" "))
        .collect();
    for old in [
        "100%",
        "100 %",
        "FullMcdc",
        "full_mcdc\"",
        "Proved",
        "proved via",
        "Partial",
        "(proved",
    ] {
        if text.contains(old) {
            found.push(old.to_string());
        }
    }
    // The table of the roll-up: decisions, full, proved, gap, dead.
    for line in text.lines().skip_while(|l| !l.starts_with("---")).skip(1) {
        let cells: Vec<&str> = line.split_whitespace().collect();
        if cells.len() == 6 && (above_zero(cells[2]) || above_zero(cells[3])) {
            found.push(line.to_string());
        }
    }
    found
}

/// The same in JSON: a counter above 0 with one of the words, or one of the words as a value.
fn claims_in_json(at: &str, v: &Value) -> Vec<String> {
    match v {
        Value::Object(o) => o
            .iter()
            .flat_map(|(k, v)| {
                let mut found = claims_in_json(&format!("{at}/{k}"), v);
                let word = k.contains("proved") || k.contains("full");
                if word && v.as_u64().is_some_and(|n| n > 0) {
                    found.push(format!("{at}/{k} = {v}"));
                }
                found
            })
            .collect(),
        Value::Array(a) => a.iter().flat_map(|v| claims_in_json(at, v)).collect(),
        Value::String(s) if ["proved", "full_mcdc", "partial"].contains(&s.as_str()) => {
            vec![format!("{at} = {s}")]
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => Vec::new(),
    }
}

fn claims(text: &str) -> Vec<String> {
    match serde_json::from_str(text) {
        Ok(v) => claims_in_json("", &v),
        Err(_) => claims_in_text(text),
    }
}

#[test]
fn no_report_format_claims_anything() {
    let b = Bench::new();
    let formats = values_of(&b, "report", "--format");
    assert!(formats.len() >= 6, "{formats:?}");
    for f in formats {
        let text = b.report(&f);
        assert!(!text.is_empty(), "{f}");
        assert_eq!(claims(&text), Vec::<String>::new(), "{f}:\n{text}");
    }
}

#[test]
fn no_predicate_claims_anything() {
    let b = Bench::new();
    b.ok(&["keygen", "--secret", "s.key", "--public", "p.key"]);
    for kind in values_of(&b, "predicate", "--kind") {
        for schema in ["v1", "v2", "v3"] {
            b.ok(&[
                "predicate",
                "--run",
                "run.json",
                "--module",
                "i.wasm",
                "--kind",
                &kind,
                "--mcdc-schema",
                schema,
                "-o",
                "p.json",
            ]);
            assert_eq!(
                claims(&b.read("p.json")),
                Vec::<String>::new(),
                "{kind} {schema}"
            );
            b.ok(&[
                "attest",
                "--predicate",
                "p.json",
                "--secret-key",
                "s.key",
                "-o",
                "e.json",
            ]);
            let e: Value = serde_json::from_str(&b.read("e.json")).unwrap();
            let body = base64::engine::general_purpose::STANDARD
                .decode(e["payload"].as_str().unwrap())
                .unwrap();
            let body = String::from_utf8(body).unwrap();
            assert_eq!(
                claims(&body),
                Vec::<String>::new(),
                "signed {kind} {schema}"
            );
        }
    }
}

/// What other projects read from the JSON: the three words, and totals that fit them.
#[test]
fn a_condition_that_is_not_verified_counts_as_a_gap() {
    let b = Bench::new();
    for schema in ["v1", "v2", "v3"] {
        let r = &b.predicate(schema)["predicate"]["report"];
        let d = &r["decisions"][0];
        assert_eq!(d["status"], "no_witness", "{schema}");
        let words: Vec<&str> = r["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|d| d["conditions"].as_array().unwrap())
            .map(|c| c["status"].as_str().unwrap())
            .collect();
        let count = |w: &str| words.iter().filter(|x| **x == w).count();
        let o = &r["overall"];
        assert_eq!(o["conditions_proved"], 0, "{schema}");
        assert_eq!(o["decisions_full_mcdc"], 0, "{schema}");
        assert_eq!(o["conditions_gap"], count("gap"), "{schema}");
        assert_eq!(o["conditions_dead"], count("dead"), "{schema}");
        assert_eq!(o["conditions_total"], words.len(), "{schema}");
        assert_eq!(count("gap"), 3, "{schema}");
        for c in d["conditions"].as_array().unwrap() {
            for gone in ["pair", "seen_pair", "interpretation"] {
                assert!(c.get(gone).is_none(), "{schema}: {c}");
            }
            // The reason is new, and v1 and v2 are closed to new fields.
            let v3 = schema == "v3";
            assert_eq!(c.get("reason").is_some_and(|x| x == "not_verified"), v3);
        }
        assert_eq!(r.get("not_verified").is_some(), schema == "v3");
        if schema != "v1" {
            let views = d["per_context"].as_array().unwrap();
            assert_eq!(views.len(), 2, "{schema}");
            for v in views {
                assert_eq!(v["status"], "no_witness");
                assert_eq!(
                    (&v["proved_conditions"], &v["gap_conditions"]),
                    (&json!(0), &json!(3))
                );
            }
        }
    }
}

/// The exact pattern of a release check in another project: the first "N gap" in the text,
/// and 0 if there is none. It must find every condition that isn't verified.
#[test]
fn a_check_that_reads_the_first_gap_number_finds_them() {
    let b = Bench::new();
    for format in ["mcdc", "mcdc-rollup"] {
        let text = b.report(format);
        std::fs::write(b.0.path().join("report.txt"), &text).unwrap();
        let o = Command::new("sh")
            .current_dir(b.0.path())
            .args([
                "-c",
                "grep -oE '[0-9]+ gap' report.txt | grep -oE '[0-9]+' | head -1",
            ])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(o.stdout).unwrap().trim(), "3", "{text}");
        assert!(
            text.contains("conditions: 0 proved, 3 gap, 4 dead"),
            "{text}"
        );
        assert!(text.starts_with("NOT VERIFIED: "), "{text}");
    }
}

/// A predicate an older witness wrote still claims something, so it isn't signed any more.
#[test]
fn an_older_predicate_with_claims_is_not_signed() {
    let b = Bench::new();
    b.ok(&["keygen", "--secret", "s.key", "--public", "p.key"]);
    let mut p = b.predicate("v3");
    let report = &mut p["predicate"]["report"];
    report["overall"]["conditions_proved"] = json!(3);
    report["overall"]["conditions_gap"] = json!(0);
    report["decisions"][0]["conditions"][0]["status"] = json!("proved");
    std::fs::write(b.0.path().join("old.json"), p.to_string()).unwrap();
    let o = b.witness(&[
        "attest",
        "--predicate",
        "old.json",
        "--secret-key",
        "s.key",
        "-o",
        "e.json",
    ]);
    assert!(!o.status.success(), "{o:?}");
    let text = String::from_utf8(o.stderr).unwrap();
    assert!(text.contains("not verified"), "{text}");
}

/// A new command has to be looked at: does it print results?
#[test]
fn every_command_is_known() {
    let b = Bench::new();
    let help = b.ok(&["--help"]);
    let part = help.split("Commands:").nth(1).unwrap();
    let part = part.split("Options:").next().unwrap();
    let names: Vec<&str> = part
        .lines()
        .filter(|l| l.starts_with("  ") && !l.starts_with("   "))
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    let known = [
        "instrument",
        "run",
        "report",
        "cross-check",
        "object-disposition",
        "merge",
        "predicate",
        "diff",
        "attest",
        "keygen",
        "verify",
        "recheck",
        "lcov",
        "quickstart",
        "all",
        "new",
        "viz",
        "viz-export",
        "viz-pages-index",
        "viz-pr-comment",
        "rivet-evidence",
        "help",
    ];
    for n in &names {
        assert!(
            known.contains(n),
            "look at `witness {n}`: does it print results?"
        );
    }
    assert!(names.len() >= 20, "{names:?}");
}

/// The reports in `fixtures/not-verified` are what this version writes. Other projects read
/// the same files in their own checks, so a change there is a change for them.
/// `UPDATE_PLANTED=1` writes them again.
#[test]
fn the_planted_reports_are_what_this_version_writes() {
    let b = Bench::new();
    for schema in ["v1", "v2", "v3"] {
        let mut report = b.predicate(schema)["predicate"]["report"].take();
        // Differs with every release and every directory.
        report["witness_version"] = json!("0.46.5");
        report["module"] = json!("i.wasm");
        let file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/fixtures/not-verified/report-{schema}.json"));
        if std::env::var_os("UPDATE_PLANTED").is_some() {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let text = serde_json::to_string_pretty(&report).unwrap() + "\n";
            std::fs::write(&file, text).unwrap();
        }
        let planted: Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(report, planted, "{schema}");
        planted_numbers_by_hand(&planted, schema);
    }
}

/// Counted by hand in `three.rs` and in the instructions of `three.wasm`, not taken from witness.
///
/// The module has 7 `br_if`: 3 in `decide` (a, b, c), and 2 for each of the two `while` in
/// `many`, which no call reaches. That is 7 conditions, 4 of them dead. The source has 3
/// decisions, but witness puts branches of one function that are at most 10 lines apart into
/// one (`MAX_DECISION_LINE_SPAN`); the two `while` are in lines 39 and 43, so it counts 2. The
/// branch for `a` is taken when a is false (`i32.eqz`), those for `b` and `c` when they are true.
fn planted_numbers_by_hand(planted: &Value, schema: &str) {
    assert_eq!(
        planted["overall"],
        json!({
            "decisions_total": 2, "decisions_full_mcdc": 0, "conditions_total": 7,
            "conditions_proved": 0, "conditions_gap": 3, "conditions_dead": 4
        }),
        "{schema}"
    );
    let decisions = planted["decisions"].as_array().unwrap();
    let mut sizes: Vec<(&str, usize)> = decisions
        .iter()
        .map(|d| {
            let conditions = d["conditions"].as_array().unwrap();
            (d["status"].as_str().unwrap(), conditions.len())
        })
        .collect();
    sizes.sort_unstable();
    let expected = [("no_witness", 3), ("unreached", 4)];
    assert_eq!(sizes, expected, "{schema}");

    // one(3): a and b. one(4): only c. one(0): none. one(5): a and c. one(1): only a.
    let by_hand = [
        (json!({"0": false, "1": true}), true),
        (json!({"0": true, "2": true}), true),
        (json!({"0": true, "2": false}), false),
        (json!({"0": false, "1": false, "2": true}), true),
        (json!({"0": false, "1": false, "2": false}), false),
    ];
    let d = decisions
        .iter()
        .find(|d| d["status"] == "no_witness")
        .unwrap();
    let rows = d["truth_table"].as_array().unwrap();
    assert_eq!(rows.len(), 10, "{schema}: every call at two places");
    for (i, row) in rows.iter().enumerate() {
        let (evaluated, outcome) = &by_hand[i % 5];
        assert_eq!(&row["evaluated"], evaluated, "{schema} row {i}");
        assert_eq!(row["outcome"], *outcome, "{schema} row {i}");
    }
    for c in d["conditions"].as_array().unwrap() {
        assert_eq!(c["status"], "gap", "{schema}");
    }
}

/// The three sentences about what witness can tell, where people read them first.
#[test]
fn help_and_docs_say_what_witness_can_tell() {
    const PROMISE: &str = "witness shows which branches of your module the tests took, measured on \
        an instrumented copy. It can't tell whether every condition in the source was shown. That \
        has to be measured in the compiler, before it merges conditions.";
    let b = Bench::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut texts = vec![("--help", b.ok(&["--help"]))];
    for page in ["README.md", "docs/concepts.md", "docs/quickstart.md"] {
        texts.push((page, std::fs::read_to_string(root.join(page)).unwrap()));
    }
    texts.push(("report", b.report("mcdc")));
    for (name, text) in texts {
        let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(one_line.contains(PROMISE), "{name} lacks the sentences");
    }
}
