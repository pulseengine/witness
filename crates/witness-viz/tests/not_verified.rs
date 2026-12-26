//! The viewer also shows reports of older versions, which say "proved" and "full". Nothing
//! it hands out may repeat that, and a report it can't read must be named.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use serde_json::{Value, json};
use std::path::Path;
use witness_viz::AppState;

/// A report as v0.46.4 wrote it: one full decision and one partial one.
fn old_report() -> Value {
    let c = |i: u32, status: &str| {
        json!({ "index": i, "branch_id": i, "status": status,
                "interpretation": "unique-cause", "pair": [0, 1] })
    };
    let rows = json!([
        { "row_id": 0, "evaluated": { "0": true, "1": true }, "outcome": true },
        { "row_id": 1, "evaluated": { "0": false }, "outcome": false },
        { "row_id": 2, "evaluated": { "0": true, "1": false }, "outcome": false }
    ]);
    json!({
        "schema": "https://pulseengine.eu/witness-mcdc/v3", "witness_version": "0.46.4",
        "module": "m",
        "overall": { "decisions_total": 2, "decisions_full_mcdc": 1, "conditions_total": 4,
                     "conditions_proved": 3, "conditions_gap": 1, "conditions_dead": 0 },
        "decisions": [
            { "id": 0, "source_file": "s.rs", "source_line": 1, "status": "full_mcdc",
              "conditions": [c(0, "proved"), c(1, "proved")], "truth_table": rows },
            { "id": 1, "source_file": "s.rs", "source_line": 5, "status": "partial",
              "conditions": [c(0, "proved"),
                             { "index": 1, "branch_id": 1, "status": "gap" }],
              "truth_table": rows }
        ]
    })
}

fn store(dir: &Path, name: &str, text: &str) {
    std::fs::create_dir_all(dir.join(name)).unwrap();
    std::fs::write(dir.join(name).join("report.json"), text).unwrap();
}

/// Outcomes are shown only together with the label that they can be wrong.
fn assert_outcomes_labelled(what: &str, text: &str) {
    if text.contains("class=\"truth-table\"")
        || text.contains("truth_table\\\":")
        || text.contains("truth_table\":")
    {
        assert!(
            text.contains(witness_viz::data::OUTCOME_DERIVED),
            "{what}: {text}"
        );
    }
    assert!(!text.contains("differ in this branch"), "{what}: {text}");
}

fn assert_no_claim(what: &str, text: &str) {
    assert_outcomes_labelled(what, text);
    let small = text.to_lowercase();
    // Fields other programs read stay, with 0.
    let small = small
        .replace("\"conditions_proved\":0", "")
        .replace("\"decisions_full_mcdc\":0", "")
        .replace("\"conditions_proved\": 0", "")
        .replace("\"decisions_full_mcdc\": 0", "");
    for word in [
        "proved",
        "proves",
        "full_mcdc",
        "full mc/dc",
        "partial",
        "100%\"",
        "100 %",
    ] {
        // The bar is 100 % wide when everything in it is a gap: that is a width, not a claim.
        let text = small.replace("class=\"seg-gap\" style=\"width:100%\"", "");
        assert!(!text.contains(word), "{what} says {word:?}:\n{text}");
    }
}

async fn serve(dir: &Path) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hosts = witness_viz::AllowedHosts::new(addr, &[]);
    let app = witness_viz::router(AppState::new(dir.to_path_buf()), hosts);
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{addr}")
}

#[tokio::test]
async fn no_page_and_no_answer_repeats_an_old_claim() {
    let tmp = tempfile::tempdir().unwrap();
    store(tmp.path(), "old", &old_report().to_string());
    let base = serve(tmp.path()).await;
    let client = reqwest::Client::new();
    for path in [
        "/",
        "/verdict/old",
        "/decision/old/0",
        "/decision/old/1",
        "/gap/old/0/0",
        "/gap/old/1/1",
        "/api/v1/summary",
        "/api/v1/verdicts",
        "/api/v1/verdict/old",
        "/api/v1/decision/old/0",
    ] {
        let r = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(r.status(), 200, "{path}");
        let text = r.text().await.unwrap();
        assert_no_claim(path, &text);
        assert!(
            text.to_lowercase().contains("not verified") || text.contains("not_verified"),
            "{path}: {text}"
        );
    }
    let summary: Value = client
        .get(format!("{base}/api/v1/summary"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(summary["conditions_gap"], 4);
    assert_eq!(summary["conditions_proved"], 0);

    let call = |name: &str, args: Value| {
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": name, "arguments": args } })
    };
    for body in [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        call(
            "get_decision_truth_table",
            json!({ "verdict": "old", "decision_id": 0 }),
        ),
        call(
            "find_missing_witness",
            json!({ "verdict": "old", "decision_id": 0, "condition_index": 0 }),
        ),
        call("list_uncovered_conditions", json!({})),
    ] {
        let r = client
            .post(format!("{base}/mcp"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let text = r.text().await.unwrap();
        assert!(!text.contains("\"error\""), "{text}");
        assert_no_claim(&body.to_string(), &text);
    }
    // All four conditions, not only the one that was a gap in the old report.
    let r = client
        .post(format!("{base}/mcp"))
        .json(&call("list_uncovered_conditions", json!({})))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(r.matches("condition_index").count(), 4, "{r}");
}

#[test]
fn no_static_page_and_no_comment_repeats_an_old_claim() {
    let tmp = tempfile::tempdir().unwrap();
    store(&tmp.path().join("r"), "old", &old_report().to_string());
    let site = tmp.path().join("site/v0.46.4");
    let opts = witness_viz::export::ExportOpts {
        reports_dir: tmp.path().join("r"),
        out_dir: site.clone(),
        site_title: None,
        source_root: None,
    };
    witness_viz::export::run_export(&opts).unwrap();
    let mut files = vec![site];
    while let Some(p) = files.pop() {
        if p.is_dir() {
            files.extend(std::fs::read_dir(&p).unwrap().map(|e| e.unwrap().path()));
        } else if p.extension().is_some_and(|e| e == "html" || e == "json") {
            assert_no_claim(
                &p.display().to_string(),
                &std::fs::read_to_string(&p).unwrap(),
            );
        }
    }
    let set = witness_viz::data::load_report_set(&tmp.path().join("r")).unwrap();
    let md = witness_viz::prcomment::render_pr_comment(&set, &set);
    assert_no_claim("comment", &md);
    assert!(md.contains("NOT VERIFIED"), "{md}");
}

/// The page with all releases reads the `summary.json` that older versions wrote.
#[test]
fn the_page_with_all_releases_repeats_no_old_claim() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("v0.46.4")).unwrap();
    std::fs::write(
        tmp.path().join("v0.46.4/summary.json"),
        r#"{"verdicts":1,"decisions":2,"decisions_full_mcdc":1,"conditions":4,
            "conditions_proved":3,"conditions_gap":1,"conditions_dead":0,"source_files":0}"#,
    )
    .unwrap();
    let rows = witness_viz::pages_index::load_site_versions(tmp.path()).unwrap();
    assert_eq!(rows[0].conditions_gap, 4);
    assert_eq!(rows[0].conditions_not_verified, 3);
    let page = witness_viz::pages_index::render_pages_index(&rows).body;
    assert_no_claim("releases", &page);
    assert!(page.contains("NOT VERIFIED"), "{page}");
}

/// Unknown words count as a gap too: only `dead` is known to be something else.
#[test]
fn a_word_nobody_knows_is_a_gap() {
    let mut r = old_report();
    r["decisions"][0]["conditions"][0]["status"] = json!("covered");
    r["decisions"][0]["status"] = json!("complete");
    let r: witness_viz::data::McdcReport = serde_json::from_value(r).unwrap();
    assert_eq!(r.decisions[0].conditions[0].status, "gap");
    assert_eq!(r.decisions[0].status, "no_witness");
    assert_eq!(
        (r.overall.conditions_gap, r.overall.conditions_total),
        (4, 4)
    );
}

/// The number of a report made by this version stays as it is.
#[test]
fn a_new_report_is_taken_as_it_is() {
    let mut r = old_report();
    r["witness_version"] = json!("0.46.5");
    r["overall"]["conditions_proved"] = json!(0);
    r["overall"]["decisions_full_mcdc"] = json!(0);
    r["overall"]["conditions_gap"] = json!(4);
    for d in 0..2 {
        r["decisions"][d]["status"] = json!("no_witness");
        for c in 0..2 {
            let c = &mut r["decisions"][d]["conditions"][c];
            c["status"] = json!("gap");
            c.as_object_mut().unwrap().remove("pair");
        }
        r["decisions"][d]["conditions"][0]["reason"] = json!("not_verified");
    }
    let r: witness_viz::data::McdcReport = serde_json::from_value(r).unwrap();
    let of = |d: usize, c: usize| r.decisions[d].conditions[c].reason.as_deref();
    assert_eq!(
        [of(0, 0), of(0, 1), of(1, 1)],
        [Some("not_verified"), None, None]
    );
    // The outcomes are derived, and the page and the MCP tools say so.
    let note = r.decisions[0].outcome_note.as_deref();
    assert_eq!(note, Some(witness_viz::data::OUTCOME_DERIVED));
    assert_eq!(r.overall.conditions_gap, 4);
}

/// Up to v0.46.4 such reports were left out without a word.
#[tokio::test]
async fn a_report_that_cant_be_read_is_named_on_the_page() {
    let tmp = tempfile::tempdir().unwrap();
    store(tmp.path(), "good", &old_report().to_string());
    store(tmp.path(), "broken", "{ \"schema\": 1");
    let base = serve(tmp.path()).await;
    let page = reqwest::get(&base).await.unwrap().text().await.unwrap();
    assert!(
        page.contains("1 report can't be read and isn't shown: broken"),
        "{page}"
    );
    let r = reqwest::get(format!("{base}/verdict/broken"))
        .await
        .unwrap();
    assert!(!r.status().is_success());
    let text = r.text().await.unwrap();
    assert!(
        text.replace("&#39;", "'").contains("can't be read"),
        "{text}"
    );
    let api: Value = reqwest::get(format!("{base}/api/v1/summary"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(api["not_readable"], json!(["broken"]));

    // Readable before and not now: that isn't "removed". The other report is still compared.
    let before = tempfile::tempdir().unwrap();
    store(before.path(), "good", &old_report().to_string());
    store(before.path(), "broken", &old_report().to_string());
    let comment = |a: &Path, b: &Path| witness_viz::prcomment::pr_comment(a, b).unwrap();
    for md in [
        comment(before.path(), tmp.path()),
        comment(tmp.path(), before.path()),
    ] {
        assert!(
            md.starts_with("**Can't be read, so not compared: `broken`**"),
            "{md}"
        );
        assert!(!md.contains("removed") && !md.contains("🆕"), "{md}");
        assert!(md.contains("| `good` |"), "{md}");
    }

    let out = tempfile::tempdir().unwrap();
    let opts = witness_viz::export::ExportOpts {
        reports_dir: tmp.path().to_path_buf(),
        out_dir: out.path().to_path_buf(),
        source_root: None,
        site_title: None,
    };
    witness_viz::export::run_export(&opts).unwrap();
    let summary = std::fs::read_to_string(out.path().join("summary.json")).unwrap();
    let summary: Value = serde_json::from_str(&summary).unwrap();
    assert_eq!(summary["not_readable"], json!(["broken"]));
}

/// Without a single good report the page must not say that there is nothing.
#[tokio::test]
async fn a_broken_report_is_named_even_if_it_is_the_only_one() {
    let tmp = tempfile::tempdir().unwrap();
    store(tmp.path(), "broken", "{ \"schema\": 1");
    let base = serve(tmp.path()).await;
    let page = reqwest::get(&base).await.unwrap().text().await.unwrap();
    assert!(
        page.contains("1 report can't be read and isn't shown: broken"),
        "{page}"
    );
    store(tmp.path(), "torn", "{");
    let page = reqwest::get(&base).await.unwrap().text().await.unwrap();
    assert!(
        page.contains("2 reports can't be read and aren't shown: broken, torn"),
        "{page}"
    );
    // The same for the comment: nothing left to compare isn't "no verdicts".
    let md = witness_viz::prcomment::pr_comment(tmp.path(), tmp.path()).unwrap();
    assert!(md.contains("`broken`, `torn`"), "{md}");
    assert!(!md.contains("No verdicts on either side"), "{md}");
}

/// A new v3 report with one decision, for the cases below.
fn new_report(decision: &Value) -> Value {
    json!({
        "schema": "https://pulseengine.eu/witness-mcdc/v3", "witness_version": "0.46.5",
        "module": "m",
        "overall": { "decisions_total": 1, "decisions_full_mcdc": 0, "conditions_total": 1,
                     "conditions_proved": 0, "conditions_gap": 1, "conditions_dead": 0 },
        "decisions": [decision]
    })
}

async fn missing_witness(base: &str) -> String {
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "find_missing_witness", "arguments":
            { "verdict": "new", "decision_id": 0, "condition_index": 0 } } });
    let r = reqwest::Client::new()
        .post(format!("{base}/mcp"))
        .json(&call);
    r.send().await.unwrap().text().await.unwrap()
}

/// The leap-year example: the last operand has no branch, the results come from the function.
#[tokio::test]
async fn a_missing_last_operand_is_said_wherever_results_are_shown() {
    let tmp = tempfile::tempdir().unwrap();
    let report = new_report(&json!({
        "id": 0, "source_file": "s.rs", "source_line": 1, "status": "no_witness",
        "unobserved_tail_conditions": 1,
        "conditions": [{ "index": 0, "branch_id": 0, "status": "gap" }],
        "truth_table": [{ "row_id": 0, "evaluated": { "0": true }, "outcome": true }]
    }));
    store(tmp.path(), "new", &report.to_string());
    let base = serve(tmp.path()).await;
    let mut texts = vec![missing_witness(&base).await];
    for path in ["/decision/new/0", "/gap/new/0/0", "/api/v1/decision/new/0"] {
        let r = reqwest::get(format!("{base}{path}")).await.unwrap();
        texts.push(r.text().await.unwrap());
    }
    for text in texts {
        let text = text.replace("&#39;", "'");
        assert!(text.contains(witness_viz::data::OUTCOME_RETURNED), "{text}");
        assert!(!text.contains(witness_viz::data::OUTCOME_DERIVED), "{text}");
    }
}

/// A row is suggested only if witness knows a result to compare with, as in `witness report`.
#[tokio::test]
async fn a_row_is_suggested_only_if_witness_knows_a_result() {
    let t = json!({ "row_id": 0, "evaluated": { "0": true } });
    let f = json!({ "row_id": 1, "evaluated": { "0": false } });
    let known = json!({ "row_id": 1, "evaluated": { "0": false }, "outcome": false });
    let unverified = json!("outcome_unverified");
    for (what, schema, reason, rows, advice) in [
        ("both ways", "v3", &unverified, json!([t, f]), false),
        ("one row", "v3", &Value::Null, json!([t]), false),
        (
            "no field for the reason",
            "v2",
            &Value::Null,
            json!([t, f]),
            false,
        ),
        (
            "one result known",
            "v3",
            &unverified,
            json!([t, known]),
            true,
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let mut report = new_report(&json!({
            "id": 0, "source_file": "s.rs", "source_line": 1, "status": "no_witness",
            "conditions": [{ "index": 0, "branch_id": 0, "status": "gap", "reason": reason,
                             "gap_closure": if advice { json!({}) } else { Value::Null } }],
            "truth_table": rows
        }));
        report["schema"] = json!(format!("https://pulseengine.eu/witness-mcdc/{schema}"));
        store(tmp.path(), "new", &report.to_string());
        let base = serve(tmp.path()).await;
        let page = reqwest::get(format!("{base}/gap/new/0/0")).await.unwrap();
        let page = page.text().await.unwrap().replace("&#39;", "'");
        let answer = missing_witness(&base).await;
        let no_advice = witness_viz::data::NO_ADVICE;
        assert_eq!(page.contains(no_advice), !advice, "{what}: {page}");
        assert_eq!(answer.contains(no_advice), !advice, "{what}: {answer}");
        assert_eq!(page.contains("Required condition vector"), advice, "{what}");
        // The suggestion starts from the row whose result is known.
        assert_eq!(
            page.contains("differs from row <code>1</code>"),
            advice,
            "{what}: {page}"
        );
        assert_eq!(
            answer.contains("pair existing row 1"),
            advice,
            "{what}: {answer}"
        );
    }
}

/// v1 and v2 can't carry the reason. The same run must look the same in all three.
#[test]
fn a_new_report_reads_the_same_in_every_schema() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../witness/tests/fixtures/not-verified");
    let of = |v: u32| {
        let text = std::fs::read_to_string(dir.join(format!("report-v{v}.json"))).unwrap();
        serde_json::from_str::<witness_viz::data::McdcReport>(&text).unwrap()
    };
    for r in [of(1), of(2), of(3)] {
        assert_eq!(r.conditions_not_verified(), 3, "{}", r.schema);
        assert!(r.not_verified.is_some(), "{}", r.schema);
    }
    // A jump table: its rows never have a result, and v3 says "not verified" for each arm taken.
    let mut table = new_report(&json!({
        "id": 0, "status": "no_witness", "br_table_audit": { "status": "gap", "bits": [] },
        "conditions": [{ "index": 0, "branch_id": 0, "status": "gap" },
                       { "index": 1, "branch_id": 1, "status": "dead" }],
        "truth_table": [{ "row_id": 0, "evaluated": { "0": true } }]
    }));
    table["schema"] = json!("https://pulseengine.eu/witness-mcdc/v1");
    let table: witness_viz::data::McdcReport = serde_json::from_value(table).unwrap();
    assert_eq!(table.conditions_not_verified(), 1);
    // A suggested row means that one is missing.
    let text = std::fs::read_to_string(dir.join("report-v2.json")).unwrap();
    let mut r: Value = serde_json::from_str(&text).unwrap();
    r["decisions"][0]["conditions"][0]["gap_closure"] = json!({ "evaluated": {} });
    let r: witness_viz::data::McdcReport = serde_json::from_value(r).unwrap();
    assert_eq!(r.conditions_not_verified(), 2);
}

/// A decision without debug information has no source file. The report is shown anyway.
#[test]
fn a_decision_without_a_source_file_is_shown() {
    let mut r = old_report();
    let d = r["decisions"][0].as_object_mut().unwrap();
    d.remove("source_file");
    d.remove("source_line");
    let r: witness_viz::data::McdcReport = serde_json::from_value(r).unwrap();
    assert_eq!(r.decisions[0].source_file, "(no source-file)");
}
