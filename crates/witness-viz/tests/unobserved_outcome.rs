//! A row without an outcome is normal since v0.46.0 (#358): the decision ran and its result
//! wasn't observed. Such a report must be shown; it used to disappear without a word.

use serde_json::json;
use witness_viz::data::{find_verdict, load_report_set, load_verdicts};

#[test]
fn a_report_with_an_unobserved_outcome_is_shown() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let row = |id: u32, extra: serde_json::Value| {
        let mut r = json!({ "row_id": id, "evaluated": { "0": true } });
        r.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        r
    };
    let report = json!({
        "schema": "https://pulseengine.eu/witness-mcdc/v3",
        "witness_version": "0.46.5",
        "module": "m",
        "overall": {
            "decisions_total": 1, "decisions_full_mcdc": 0, "conditions_total": 1,
            "conditions_proved": 0, "conditions_gap": 1, "conditions_dead": 0
        },
        "decisions": [{
            "id": 0, "source_file": "s.rs", "source_line": 1, "status": "partial_mcdc",
            "conditions": [{ "index": 0, "branch_id": 0, "status": "gap" }],
            "truth_table": [
                row(0, json!({ "outcome": null })),
                row(1, json!({})),
                row(2, json!({ "outcome": true }))
            ]
        }]
    });
    let dir = tmp.path().join("store");
    std::fs::create_dir(&dir).expect("mkdir");
    let file = dir.join("report.json");
    std::fs::write(&file, report.to_string()).expect("write");

    let all = load_verdicts(tmp.path()).expect("load");
    let one = load_report_set(&file).expect("load one");
    let found = find_verdict(tmp.path(), "store")
        .expect("find")
        .expect("some");
    for v in [&all[0], &one[0], &found] {
        let outcomes: Vec<_> = v.report.decisions[0]
            .truth_table
            .iter()
            .map(|r| r.outcome)
            .collect();
        assert_eq!(outcomes, [None, None, Some(true)]);
    }
}
