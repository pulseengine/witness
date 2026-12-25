//! The two scripts of the compliance action read reports of every version. An old "proved" is
//! a gap there too, and the matrix has to fit its schema.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

/// Runs a script with a stand-in for `PyYAML`, which reads every file as empty.
fn python(root: &Path, tmp: &Path, script: &str, args: &[&Path]) {
    let o = Command::new("python3")
        .arg(root.join(".github/actions/compliance").join(script))
        .args(args)
        .env("PYTHONPATH", tmp.join("lib"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("python3 is needed for this test");
    assert!(o.status.success(), "{script}: {o:?}");
}

#[test]
fn an_old_proved_is_a_gap_in_the_compliance_files() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path();
    for d in [
        "lib",
        "artifacts",
        "evidence/old",
        "evidence/new",
        "evidence/null",
        "v2/new",
        "out",
    ] {
        std::fs::create_dir_all(tmp.join(d)).unwrap();
    }
    std::fs::write(
        tmp.join("lib/yaml.py"),
        "def safe_load(f):\n    return {}\n",
    )
    .unwrap();
    for f in ["requirements", "features", "design-decisions"] {
        std::fs::write(tmp.join(format!("artifacts/{f}.yaml")), "").unwrap();
    }
    let old = json!({
        "overall": { "decisions_total": 1, "decisions_full_mcdc": 1, "conditions_total": 2,
                     "conditions_proved": 2, "conditions_gap": 0, "conditions_dead": 0 },
        "decisions": [{ "conditions": [{ "status": "proved" }, { "status": "proved" }] }]
    });
    std::fs::write(tmp.join("evidence/old/report.json"), old.to_string()).unwrap();
    let new = root.join("crates/witness/tests/fixtures/not-verified/report-v3.json");
    std::fs::copy(new, tmp.join("evidence/new/report.json")).unwrap();

    let v2 = root.join("crates/witness/tests/fixtures/not-verified/report-v2.json");
    std::fs::copy(v2, tmp.join("v2/new/report.json")).unwrap();
    // A count without a value must not stop the scripts.
    let null = r#"{"overall":{"conditions_proved":null},"decisions":[]}"#;
    std::fs::write(tmp.join("evidence/null/report.json"), null).unwrap();

    let (evidence, out) = (tmp.join("evidence"), tmp.join("out"));
    let artifacts = tmp.join("artifacts");
    python(
        &root,
        tmp,
        "trace-matrix.py",
        &[&artifacts, &evidence, &out],
    );
    python(
        &root,
        tmp,
        "suite-index.py",
        &[&evidence, &out.join("index.html")],
    );

    let read = |p: &Path| std::fs::read_to_string(p).unwrap();
    let matrix: Value = serde_json::from_str(&read(&out.join("traceability-matrix.json"))).unwrap();
    let schema = read(&root.join("docs/schemas/witness-trace-matrix-v1.json"));
    let schema: Value = serde_json::from_str(&schema).unwrap();
    let allowed = schema["$defs"]["VerdictEntry"]["properties"]
        .as_object()
        .unwrap();
    let verdicts = matrix["verdicts"].as_array().unwrap();
    assert_eq!(verdicts.len(), 3);
    for v in verdicts {
        for field in v.as_object().unwrap().keys() {
            assert!(
                allowed.contains_key(field),
                "the schema doesn't know {field}"
            );
        }
        assert_eq!(
            (&v["conditions_proved"], &v["decisions_full_mcdc"]),
            (&json!(0), &json!(0))
        );
    }
    let gaps = |name: &str| {
        let v = verdicts.iter().find(|v| v["name"] == name).unwrap();
        v["conditions_gap"].as_u64().unwrap()
    };
    assert_eq!((gaps("old"), gaps("new")), (2, 3));
    let page = read(&out.join("traceability-matrix.html"));
    assert!(page.contains("2 gap (2 not verified) / 0 dead"), "{page}");
    assert!(page.contains("3 gap (3 not verified) / 4 dead"), "{page}");
    let index = read(&out.join("index.html"));
    assert!(
        index.contains("<strong>5</strong><small>conditions with a gap"),
        "{index}"
    );
    assert!(
        index.contains("<strong>5</strong><small>of these not verified"),
        "{index}"
    );

    // v2 can't say how many are not verified. A 0 would read like "nothing to worry about".
    let evidence = tmp.join("v2");
    python(
        &root,
        tmp,
        "trace-matrix.py",
        &[&artifacts, &evidence, &out],
    );
    python(
        &root,
        tmp,
        "suite-index.py",
        &[&evidence, &out.join("index.html")],
    );
    let page = read(&out.join("traceability-matrix.html"));
    assert!(
        page.contains("3 gap (unknown not verified) / 4 dead"),
        "{page}"
    );
    let index = read(&out.join("index.html"));
    assert!(
        index.contains("<strong>unknown</strong><small>of these not verified"),
        "{index}"
    );
}
