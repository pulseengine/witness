//! #458 — `witness object-disposition` exits 1 when synth eliminated a branch
//! without a usable evidence reference, and rejects an unknown map schema.
//!
//! The map is synth's real v0.45.0 sidecar for `prov396` with the `br_if` at
//! offset 47 changed to `eliminated-constant`. No real synth emission with that
//! kind exists yet, so the edit is ours.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use witness_core::instrument::{Manifest, instrument_file};

struct Setup {
    dir: tempfile::TempDir,
    manifest: PathBuf,
    module_sha256: String,
    map: Value,
}

fn setup() -> Setup {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../witness-core/tests/fixtures");
    let dir = tempfile::tempdir().unwrap();
    let instrumented = dir.path().join("i.wasm");
    instrument_file(&fixtures.join("prov396.wasm"), &instrumented).unwrap();
    let manifest = Manifest::path_for(&instrumented);
    let module_sha256 = Manifest::load(&manifest)
        .unwrap()
        .original_module_sha256
        .expect("the manifest records the module hash");
    let map = serde_json::from_slice(
        &std::fs::read(fixtures.join("prov396.synth-provenance-v1.json")).unwrap(),
    )
    .unwrap();
    Setup {
        dir,
        manifest,
        module_sha256,
        map,
    }
}

impl Setup {
    /// Mark the entry at offset 47 as eliminated, with `evidence` if given.
    fn eliminate(&mut self, evidence: Option<&str>) {
        let mut changed = Vec::new();
        for f in self.map["functions"].as_array_mut().unwrap() {
            for e in f["entries"].as_array_mut().unwrap() {
                if e["instruction_offset"] == 47 {
                    e["kind"] = json!("eliminated-constant");
                    if let Some(text) = evidence {
                        e["scry_evidence"] = json!(text);
                    }
                    changed.push(47);
                }
            }
        }
        assert_eq!(changed.len(), 1, "the fixture has one entry at offset 47");
    }

    fn run(&self, extra: &[&str]) -> Output {
        let map = self.dir.path().join("map.json");
        std::fs::write(&map, serde_json::to_vec(&self.map).unwrap()).unwrap();
        Command::new(env!("CARGO_BIN_EXE_witness"))
            .arg("object-disposition")
            .arg("--manifest")
            .arg(&self.manifest)
            .arg("--provenance")
            .arg(&map)
            .args(extra)
            .output()
            .unwrap()
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

#[test]
fn real_map_without_eliminations_exits_0() {
    let o = setup().run(&[]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(stdout(&o).contains("0 eliminated-unjustified"), "{o:?}");
}

#[test]
fn elimination_without_evidence_exits_1() {
    let mut s = setup();
    s.eliminate(None);
    let o = s.run(&[]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(stdout(&o).contains("no evidence reference"), "{o:?}");
}

#[test]
fn elimination_with_nonsense_evidence_exits_1_in_text_and_json() {
    let mut s = setup();
    s.eliminate(Some("not a proof"));
    let o = s.run(&[]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(stdout(&o).contains("GAP branch"), "{o:?}");

    let o = s.run(&["--json"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    let report: Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(report["schema"], "witness-object-disposition-v2");
    assert_eq!(report["branches"][0]["verdict"], "eliminated-unjustified");
    assert_eq!(report["branches"][0]["scry_evidence"], "not a proof");
}

#[test]
fn reference_to_another_module_exits_1() {
    let mut s = setup();
    s.eliminate(Some(&format!(
        "ordeal@0.38.1;module-sha256={};func=0;offset=47",
        "0".repeat(64)
    )));
    let o = s.run(&[]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(stdout(&o).contains("different module"), "{o:?}");
}

#[test]
fn reference_to_another_branch_exits_1() {
    let mut s = setup();
    let reference = format!(
        "ordeal@0.38.1;module-sha256={};func=0;offset=81",
        s.module_sha256
    );
    s.eliminate(Some(&reference));
    let o = s.run(&[]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(stdout(&o).contains("different branch"), "{o:?}");
}

#[test]
fn valid_reference_exits_0_and_says_not_checked() {
    let mut s = setup();
    let reference = format!(
        "ordeal@0.38.1;module-sha256={};func=0;offset=47",
        s.module_sha256
    );
    s.eliminate(Some(&reference));
    let o = s.run(&[]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(
        stdout(&o).contains("referenced, not checked by witness"),
        "{o:?}"
    );
    assert!(!stdout(&o).contains("justified-infeasible"), "{o:?}");
}

#[test]
fn unknown_schema_tag_is_an_error() {
    let mut s = setup();
    s.map["schema"] = json!("anything");
    let o = s.run(&[]);
    assert!(!o.status.success(), "{o:?}");
    assert!(o.stdout.is_empty(), "{o:?}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("synth-provenance-v1"), "{err}");
}
