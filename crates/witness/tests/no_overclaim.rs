//! #352 step 1 — witness must never over-claim.
//!
//! For a value-producing short-circuit decision (`fn f(..) -> bool { a || b || c }`)
//! rustc emits no `br_if` for the LAST operand, because its value is the
//! function result. Before this guard witness (1) derived each row's outcome
//! from the last observed condition value, which is wrong whenever the chain
//! falls through into that unobserved tail, so conditions were reported
//! `proved` by row pairs whose real decision outcome did not change, and
//! (2) reported `FullMcdc` for a decision with an operand it never saw.
//!
//! The module below has exactly rustc's lowering of the Myers triangle
//! predicate `a + b <= c || a + c <= b || b + c <= a` (verdicts/triangle):
//! two `br_if`s for three operands, the third operand's comparison stored
//! to a local and returned. Real return values of the four rows are
//! `[0, 1, 1, 1]`; rows 1 and 3 both return 1, so they cannot show
//! independent effect of anything.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::as_conversions
)]

use std::path::PathBuf;

use witness::{RunOptions, run_module};
use witness_core::instrument::{
    BranchKind, ChainKind, Decision, Manifest, apply_chain_kinds, apply_unobserved_tails,
    instrument_file,
};
use witness_core::mcdc_report::{DecisionStatus, McdcReport};
use witness_core::run_record::RunRecord;

/// rustc's lowering of `a + b <= c || a + c <= b || b + c <= a` (value tail).
const TRIANGLE_WAT: &str = r#"
(module
  (func $f (param i32 i32 i32) (result i32)
    (local i32)
    block
      local.get 1
      local.get 0
      i32.add
      local.get 2
      i32.gt_u
      br_if 0
      i32.const 1
      return
    end
    i32.const 1
    local.set 3
    block
      local.get 2
      local.get 0
      i32.add
      local.get 1
      i32.le_u
      br_if 0
      local.get 2
      local.get 1
      i32.add
      local.get 0
      i32.le_u
      local.set 3
    end
    local.get 3)
  (func (export "run_row_0") (result i32) i32.const 3 i32.const 4 i32.const 5 call $f)
  (func (export "run_row_1") (result i32) i32.const 1 i32.const 2 i32.const 5 call $f)
  (func (export "run_row_2") (result i32) i32.const 5 i32.const 1 i32.const 2 call $f)
  (func (export "run_row_3") (result i32) i32.const 1 i32.const 5 i32.const 2 call $f)
)
"#;

/// `log(a + b <= c || a + c <= b || b + c <= a); 0`: the decision's value goes
/// to a call and the function returns the constant 0 on every row. The
/// function result is NOT the decision's value, so it must never be used as
/// the row outcome (it would read 0 for every row).
const CALLED_TAIL_WAT: &str = r#"
(module
  (func $log (param i32))
  (func $f (param i32 i32 i32) (result i32)
    (local i32)
    block
      local.get 1
      local.get 0
      i32.add
      local.get 2
      i32.gt_u
      br_if 0
      i32.const 1
      call $log
      i32.const 0
      return
    end
    i32.const 1
    local.set 3
    block
      local.get 2
      local.get 0
      i32.add
      local.get 1
      i32.le_u
      br_if 0
      local.get 2
      local.get 1
      i32.add
      local.get 0
      i32.le_u
      local.set 3
    end
    local.get 3
    call $log
    i32.const 0)
  (func (export "run_row_0") (result i32) i32.const 3 i32.const 4 i32.const 5 call $f)
  (func (export "run_row_1") (result i32) i32.const 1 i32.const 2 i32.const 5 call $f)
  (func (export "run_row_2") (result i32) i32.const 5 i32.const 1 i32.const 2 call $f)
  (func (export "run_row_3") (result i32) i32.const 1 i32.const 5 i32.const 2 call $f)
)
"#;

/// `a && b` as a COMPLETE chain: both operands have a `br_if`, the
/// fall-through is a constant. Nothing is unobserved, so the derived
/// (short-circuit) outcome is sound and every branch gets its pair.
const COMPLETE_AND_WAT: &str = r#"
(module
  (func $g (param i32 i32) (result i32)
    block
      local.get 0
      i32.eqz
      br_if 0
      local.get 1
      i32.eqz
      br_if 0
      i32.const 1
      return
    end
    i32.const 0)
  (func (export "run_row_0") (result i32) i32.const 1 i32.const 1 call $g)
  (func (export "run_row_1") (result i32) i32.const 0 i32.const 1 call $g)
  (func (export "run_row_2") (result i32) i32.const 1 i32.const 0 call $g)
)
"#;

/// Instrument `wat`, reconstruct ONE decision over its `br_if`s the way DWARF
/// reconstruction would (this synthetic module has no DWARF), run every
/// `run_row_N` export, and return the report plus the manifest decision.
fn run(wat: &str, rows: usize) -> (McdcReport, Decision) {
    let dir = tempfile::tempdir().expect("tempdir");
    let source = dir.path().join("source.wasm");
    std::fs::write(&source, wat::parse_str(wat).expect("wat")).expect("write wasm");
    let instrumented = dir.path().join("instrumented.wasm");
    instrument_file(&source, &instrumented).expect("instrument");

    let manifest_path = Manifest::path_for(&instrumented);
    let mut manifest = Manifest::load(&manifest_path).expect("manifest");
    let conditions: Vec<u32> = manifest
        .branches
        .iter()
        .filter(|b| b.kind == BranchKind::BrIf)
        .map(|b| b.id)
        .collect();
    let mut decisions = vec![Decision {
        id: 0,
        conditions,
        source_file: None,
        source_line: None,
        chain_kind: ChainKind::default(),
        inline_context: None,
        unobserved_tail_conditions: 0,
        unobserved_tail_indirect: false,
    }];
    // Same two passes `instrument_file` runs on DWARF-reconstructed decisions.
    // The instrument-time stashes they read are still set on this thread.
    apply_chain_kinds(&mut decisions);
    apply_unobserved_tails(&mut decisions);
    manifest.decisions = decisions.clone();
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).expect("serialize"),
    )
    .expect("write manifest");

    let run_path = dir.path().join("run.json");
    let options = RunOptions {
        module: &instrumented,
        manifest: PathBuf::from(&manifest_path),
        output: &run_path,
        invoke: (0..rows).map(|i| format!("run_row_{i}")).collect(),
        invoke_with_args: vec![],
        call_start: false,
        invoke_all: false,
        harness: None,
        component_backend: false,
        stub_imports: None,
    };
    run_module(&options).expect("run");
    let record = RunRecord::load(&run_path).expect("load run record");
    (
        McdcReport::from_record(&record),
        decisions.into_iter().next().expect("one decision"),
    )
}

#[test]
fn value_tail_chain_never_proves_with_unchanged_outcome_and_is_never_full() {
    let (report, decision) = run(TRIANGLE_WAT, 4);
    let real_outcomes = [false, true, true, true];

    // G2 detection: the last br_if falls into the value tail.
    assert_eq!(
        decision.unobserved_tail_conditions, 1,
        "the unobserved third operand must be detected"
    );

    let d = &report.decisions[0];
    // G2: never marked as complete, with a machine-readable reason.
    assert!(
        !d.all_branches_seen(),
        "decision with an unobserved trailing operand counts as complete: {:?}",
        d.status
    );
    assert_eq!(
        d.status_reason.as_deref(),
        Some("unobserved_tail_conditions")
    );
    assert_eq!(d.unobserved_tail_conditions, 1);
    assert_eq!(report.overall.decisions_full_mcdc, 0);

    // G1: every row's outcome is the REAL return value ...
    for r in &d.truth_table {
        assert_eq!(
            r.outcome,
            Some(real_outcomes[r.row_id as usize]),
            "row {} outcome is not the actual return value",
            r.row_id
        );
    }
    // ... and no condition is proved by a pair whose real outcome is unchanged.
    for c in &d.conditions {
        if c.branch_seen() {
            let taken = |v: bool| {
                let rows = d.truth_table.iter();
                rows.filter(move |r| r.evaluated.get(&c.index) == Some(&v))
            };
            let real = |r: &witness_core::mcdc_report::RowView| real_outcomes[r.row_id as usize];
            assert!(
                taken(true).any(|a| taken(false).any(|b| real(a) != real(b))),
                "c{} counts as seen, but no two rows differ in it and in the real outcome",
                c.index
            );
        }
    }
}

#[test]
fn complete_chain_shows_every_branch() {
    let (report, decision) = run(COMPLETE_AND_WAT, 3);
    assert_eq!(
        decision.unobserved_tail_conditions, 0,
        "a constant fall-through is not an unobserved operand"
    );
    let d = &report.decisions[0];
    assert!(
        d.all_branches_seen(),
        "complete chain must show every branch, got {:?}",
        d.status
    );
}

#[test]
fn tail_passed_to_a_call_never_uses_the_return_value() {
    let (report, decision) = run(CALLED_TAIL_WAT, 4);
    assert_eq!(decision.unobserved_tail_conditions, 1);
    assert!(
        decision.unobserved_tail_indirect,
        "a tail whose value is passed to a call is not a direct return"
    );
    let d = &report.decisions[0];
    assert!(
        matches!(d.status, DecisionStatus::NoWitness),
        "{:?}",
        d.status
    );
    assert!(!d.all_branches_seen());
    for r in &d.truth_table {
        assert_eq!(
            r.outcome, None,
            "row {} carries the function's constant return as the decision outcome",
            r.row_id
        );
    }
    for c in &d.conditions {
        assert!(
            !c.branch_seen(),
            "c{} proved from the function's return value, which is not the decision",
            c.index
        );
    }
    assert!(
        d.conditions
            .iter()
            .any(|c| c.reason.as_deref() == Some("outcome_unverified")),
        "expected outcome_unverified gaps"
    );
}

// ---- #358: a last operand outside a function that returns `i32` ----

/// A function without a result whose body is `body`, called with the four
/// triangle rows. The store target is address 16.
fn void_wat(body: &str) -> String {
    let rows: String = [(3, 4, 5), (1, 2, 5), (5, 1, 2), (1, 5, 2)]
        .iter()
        .enumerate()
        .map(|(i, (a, b, c))| {
            format!(
                "(func (export \"run_row_{i}\") (result i32) \
                 i32.const {a} i32.const {b} i32.const {c} call $f i32.const 0)\n"
            )
        })
        .collect();
    format!(
        "(module (memory 1) (func $log (param i32))
           (func $f (param i32 i32 i32) (local i32) {body})
           {rows})"
    )
}

/// rustc 1.98.1's lowering of `a + b <= c || a + c <= b || b + c <= a` up to
/// the join, where local 3 holds the decision.
const TRIANGLE_TO_LOCAL: &str = r#"
    block
      block
        local.get 1
        local.get 0
        i32.add
        local.get 2
        i32.gt_u
        br_if 0
        i32.const 1
        local.set 3
        br 1
      end
      i32.const 1
      local.set 3
      local.get 2
      local.get 0
      i32.add
      local.get 1
      i32.le_u
      br_if 0
      local.get 2
      local.get 1
      i32.add
      local.get 0
      i32.le_u
      local.set 3
    end"#;

/// `sink(a || b || c)`, `*o = a || b || c` and a struct whose first field is
/// written before the flag. Each used to be `FullMcdc` on two of the three
/// conditions, proved by rows on which the decision is true both times.
#[test]
fn a_tail_in_a_function_without_a_result_is_never_full() {
    for (name, consumer) in [
        ("call", "local.get 3 call $log"),
        ("store", "i32.const 16 local.get 3 i32.store8"),
        (
            "struct",
            "i32.const 20 local.get 0 i32.store i32.const 16 local.get 3 i32.store8",
        ),
    ] {
        let wat = void_wat(&format!("{TRIANGLE_TO_LOCAL} {consumer}"));
        let (report, decision) = run(&wat, 4);
        assert_eq!(decision.unobserved_tail_conditions, 1, "{name}");
        assert!(decision.unobserved_tail_indirect, "{name}");
        let d = &report.decisions[0];
        assert!(!d.all_branches_seen(), "{name}");
        // Real outcomes are [false, true, true, true].
        for r in &d.truth_table {
            assert!(
                r.outcome.is_none() || r.outcome == Some(r.row_id != 0),
                "{name}: row {} reports {:?}",
                r.row_id,
                r.outcome
            );
        }
        for c in &d.conditions[..2] {
            assert!(!c.branch_seen(), "{name}: c{} proved", c.index);
        }
    }
}

/// `if a > 3 && b > 4 { <body> }` in a function without a result.
fn if_body(body: &str) -> String {
    void_wat(&format!(
        "block
           local.get 0 i32.const 3 i32.le_u br_if 0
           local.get 1 i32.const 4 i32.le_u br_if 0
           {body}
         end"
    ))
}

/// `if a > 3 && b > 4 { log(c == 7) }`: the argument is not a condition. It
/// looks like `log(a > 3 && b > 4 && c == 7)`, so the decision stays partial.
#[test]
fn an_argument_inside_the_if_body_is_not_a_condition() {
    let void = if_body("local.get 2 i32.const 7 i32.eq call $log");
    let returns_i32 = void
        .replace(
            "(param i32 i32 i32) (local i32)",
            "(param i32 i32 i32) (result i32)",
        )
        .replace("end)", "end i32.const 0)")
        .replace("call $f", "call $f drop");
    for wat in [void, returns_i32] {
        let (report, decision) = run(&wat, 4);
        assert_eq!(decision.conditions.len(), 2);
        assert_eq!(decision.unobserved_tail_conditions, 1);
        assert!(!report.decisions[0].all_branches_seen());
    }
}

/// Control: bodies that leave no boolean are bodies. Both operands have a
/// `br_if`, so the chain is complete and nothing is unobserved.
#[test]
fn a_complete_chain_with_an_ordinary_body_stays_complete() {
    for body in [
        "local.get 2 i32.const 1 i32.add call $log",
        "local.get 2 call $log",
        "local.get 2 local.set 3 local.get 3 i32.const 1 i32.add call $log",
        "i32.const 16 local.get 2 i32.const 1 i32.add i32.store",
    ] {
        let (_, decision) = run(&if_body(body), 4);
        assert_eq!(decision.conditions.len(), 2, "{body}");
        assert_eq!(decision.unobserved_tail_conditions, 0, "{body}");
    }
}

/// `fn f(..) -> bool { a > 3 || b > 4 || *flag }` with a stack frame: the
/// epilogue's `global.set` restores the stack pointer and does not take the
/// decision. The last operand is a loaded bool without a `br_if`.
#[test]
fn a_stack_pointer_restore_does_not_hide_a_returned_tail() {
    let wat = r#"(module (memory 1) (global $sp (mut i32) (i32.const 1024))
      (func $f (param i32 i32 i32) (result i32) (local i32)
        global.get $sp i32.const 16 i32.sub global.set $sp
        i32.const 1 local.set 3
        block
          local.get 0 i32.const 3 i32.gt_u br_if 0
          local.get 1 i32.const 4 i32.gt_u br_if 0
          local.get 2 i32.load8_u local.set 3
        end
        global.get $sp i32.const 16 i32.add global.set $sp
        local.get 3)
      (func (export "run_row_0") (result i32)
        i32.const 1 i32.const 1 i32.const 0 call $f)
      (func (export "run_row_1") (result i32)
        i32.const 5 i32.const 1 i32.const 0 call $f)
      (func (export "run_row_2") (result i32)
        i32.const 1 i32.const 5 i32.const 0 call $f))"#;
    let (report, decision) = run(wat, 3);
    assert!(
        decision.unobserved_tail_conditions == 1 || decision.conditions.len() == 3,
        "the loaded last operand went unnoticed: {decision:?}"
    );
    if decision.conditions.len() == 2 {
        assert!(!report.decisions[0].all_branches_seen());
    }
}

/// The opposite case: the function restores the stack pointer AND stores the
/// decision, once without a result and once returning an unrelated `i32`.
/// The stored decision must be noticed, and the returned 7 must not be taken
/// for its outcome.
#[test]
fn a_stored_decision_is_noticed_in_a_function_with_a_stack_frame() {
    let enter = "global.get $sp i32.const 16 i32.sub global.set $sp";
    let store = "i32.const 16 local.get 3 i32.store8";
    let leave = "global.get $sp i32.const 16 i32.add global.set $sp";
    let void = void_wat(&format!("{enter} {TRIANGLE_TO_LOCAL} {store} {leave}")).replace(
        "(memory 1)",
        "(memory 1) (global $sp (mut i32) (i32.const 1024))",
    );
    let returns_i32 = void
        .replace(
            "(param i32 i32 i32) (local i32)",
            "(param i32 i32 i32) (result i32) (local i32)",
        )
        .replace(leave, &format!("{leave} i32.const 7"))
        .replace("call $f", "call $f drop");
    for (name, wat) in [("void", void), ("i32", returns_i32)] {
        let (report, decision) = run(&wat, 4);
        assert_eq!(decision.unobserved_tail_conditions, 1, "{name}");
        assert_eq!(decision.conditions.len(), 2, "{name}");
        let d = &report.decisions[0];
        assert!(!d.all_branches_seen(), "{name}");
        // Real outcomes are [false, true, true, true].
        for r in &d.truth_table {
            assert!(
                r.outcome.is_none() || r.outcome == Some(r.row_id != 0),
                "{name}: row {} reports {:?}",
                r.row_id,
                r.outcome
            );
        }
    }
}
