//! Run-record types and pure-data aggregation.
//!
//! Witness produces a `RunRecord` for every coverage run — the result
//! of pairing the module's instrumented counter values with the branch
//! manifest. This module holds the data types plus the cross-run
//! aggregation primitives (`merge_records` / `merge_files`).
//!
//! Wasmtime / walrus-side runners live in the `witness` binary crate,
//! not here. This module compiles to `wasm32-wasip2`.

use crate::Result;
use crate::error::Error;
use crate::instrument::BranchKind;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Raw-run output: each branch paired with the counter's final value.
///
/// v0.6 adds the `decisions` and `trace_health` fields for MC/DC truth-table
/// reconstruction. Both are `#[serde(default)]` so v0.5 records (schema "2")
/// still deserialise cleanly with empty decisions and a clean trace_health.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RunRecord {
    pub schema_version: String,
    pub witness_version: String,
    pub module_path: String,
    pub invoked: Vec<String>,
    pub branches: Vec<BranchHit>,
    /// v0.6 — per-decision row tables built from per-condition globals
    /// captured between row-marker invocations. Empty when running a
    /// non-instrumented module, when no decisions were reconstructed via
    /// DWARF, or when the harness path didn't surface row data.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<DecisionRecord>,
    /// v0.6 — health of the per-row capture path. See
    /// [`TraceHealth::incomplete`].
    #[serde(default)]
    pub trace_health: TraceHealth,
    /// v0.41 (#180) — component imports that were *synthesised* (stubbed) to run
    /// this coverage: hardware seams (context save/restore, MPU programming) that
    /// cannot exist under wasmtime, substituted with zero-returning (or trapping)
    /// implementations. A coverage result obtained against stubbed seams is a
    /// materially weaker claim; it is recorded here so the evidence says so on its
    /// face. Empty (skipped) when nothing was stubbed. Names are `instance#func`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stubbed_imports: Vec<String>,
}

/// One source-level decision's per-row truth table.
///
/// `id` matches `Manifest::Decision::id`. `condition_branch_ids` mirrors
/// the manifest's `Decision::conditions` field (branch ids of the conditions
/// in evaluation order). `rows` carries one entry per row marker the runner
/// emitted, in invocation order.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct DecisionRecord {
    pub id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
    /// v0.12.0 — DWARF inlined-call-site context this decision was
    /// reconstructed under. Mirrors `Manifest::Decision::inline_context`
    /// (the manifest is the source of truth at instrument time; this
    /// field plumbs it through into the run record so reporters can
    /// attribute decisions to call sites without re-reading the
    /// manifest). Pre-v0.12 records keep deserialising via
    /// `#[serde(default)]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_context: Option<crate::instrument::InlineContext>,
    pub condition_branch_ids: Vec<u32>,
    pub rows: Vec<DecisionRow>,
    /// #352 — number of trailing short-circuit operands witness cannot
    /// observe (rustc emits no `br_if` for the last operand of a
    /// value-producing chain). Copied from the manifest `Decision`.
    /// Non-zero caps the decision below `FullMcdc` and means row outcomes
    /// must come from the real return value, never from condition values.
    /// Absent (0) on pre-v0.46 records.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub unobserved_tail_conditions: u32,
}

pub(crate) fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

/// One observation of a decision's condition vector + outcome under
/// short-circuit evaluation.
///
/// `evaluated` is sparse: condition indices that were short-circuited and
/// never evaluated are absent. The reporter handles the masking-MC/DC
/// case via this absent-vs-present distinction.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct DecisionRow {
    pub row_id: u32,
    /// condition_index (0..N-1) -> evaluated bool. Absent indices indicate
    /// the condition was short-circuited and not evaluated this row.
    pub evaluated: BTreeMap<u32, bool>,
    /// Decision outcome. `None` if the decision was reached but the
    /// outcome was not observed (e.g. function returned mid-chain).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<bool>,
    /// v0.11.5 — raw per-condition `brval` integers, indexed by
    /// condition_index. Populated by the embedded runner when the
    /// instrumented module exports per-row `__witness_brval_<id>`
    /// globals (v0.6.1 instrumentation onwards for br_if; v0.11.5
    /// onwards for br_table arms).
    ///
    /// For boolean conditions (br_if/if-then/if-else) the value is
    /// the wasm-level br_if value (`0` or `1`) and is redundant
    /// with `evaluated`. For br_table arms it carries the **actual
    /// discriminant integer** when the arm fired:
    /// - target arm `i`: `raw_brvals[i] = i` (constant, can be
    ///   skipped by the audit layer).
    /// - default arm: `raw_brvals[default] = actual_discriminant`
    ///   (the load-bearing capture — the audit layer needs this
    ///   for discriminant-bit independent-effect proofs over the
    ///   full bit width, since target-arm rows only pin the value
    ///   to `< N` and default-arm rows could be any `≥ N`).
    ///
    /// `#[serde(default)]` so v0.11.4 and earlier run records
    /// keep deserialising; absent map = audit layer no-ops.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub raw_brvals: BTreeMap<u32, i32>,
    /// v0.13.0 — DWARF inlined-call-site tag for this row, derived
    /// from the modal `InlineContext` across the row's evaluated
    /// condition branch ids (resolved via the manifest's
    /// `branch_inline_contexts` map at run time). Populated by the
    /// embedded + harness runners; consumed by the mcdc-v2 reporter
    /// to build per-context verdict views *within* a unified
    /// Decision (Variant B).
    ///
    /// Absent when:
    /// - the manifest's `branch_inline_contexts` is empty (pre-v0.13
    ///   instrumentation, no DWARF, or no inlines detected);
    /// - the row's evaluated conditions tied between two contexts
    ///   (conservative tag-as-None — see `mcdc_report::analyse_decision`
    ///   for the per-context grouping rule);
    /// - the row evaluated zero conditions (degenerate — no contexts
    ///   to vote with).
    ///
    /// `#[serde(default)]` so pre-v0.13 run records keep deserialising.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_context: Option<crate::instrument::InlineContext>,
    /// v0.14.0 — full inline call chain for this row, alongside the
    /// single-hop `inline_context` leaf. Populated by the runner
    /// from `Manifest.branch_inline_chains`. Same modal-selection
    /// rule as `inline_context` (the modal chain across the row's
    /// evaluated condition branches; ties resolve to `None`).
    /// `chain.last() == inline_context.as_ref()` is an invariant
    /// when both are populated. v3 mcdc envelopes ship the chain;
    /// v2 envelopes strip it. Pre-v0.14 records deserialise unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_chain: Option<Vec<crate::instrument::InlineContext>>,
}

/// Health of the per-row capture path. See [`TraceHealth::incomplete`].
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct TraceHealth {
    /// True if the trace memory was full, so records are missing.
    #[serde(default)]
    pub overflow: bool,
    /// Total rows captured.
    #[serde(default)]
    pub rows: u64,
    /// v0.10.0 — renamed from `ambiguous_rows` (E1 BUG-11 / B5).
    /// Now: True when the trace-buffer parser produced per-iteration
    /// rows (post-v0.7.3 instrumentation with kind=0 + kind=2 records).
    /// Pre-v0.7.3 modules and harness-v1 snapshots leave this `false`
    /// because they only ship counter aggregates. The old name was
    /// misleading — both fully-proved and fully-gap runs would set it
    /// to `true` so long as trace memory had data. Reviewers reading
    /// the field cold thought it indicated *errors*.
    ///
    /// The legacy name `ambiguous_rows` is still accepted on
    /// deserialise (via `#[serde(alias)]`) so v0.9.x run.json files
    /// keep loading; it will be removed in v0.11.
    #[serde(default, alias = "ambiguous_rows")]
    pub trace_parser_active: bool,
    /// v0.9.8 — total trace memory bytes consumed across all rows
    /// (sum of `cursor - TRACE_HEADER_BYTES` per row). Lets reviewers
    /// see how close they got to the trace memory cap. Zero means no
    /// trace records were emitted (pre-v0.7.2 instrumentation, or a
    /// run where every decision short-circuited before reaching a
    /// br_if site).
    #[serde(default)]
    pub bytes_used: u64,
    /// v0.9.8 — pages of trace memory the instrumented module
    /// allocates. Reflects what `WITNESS_TRACE_PAGES` was set to at
    /// `witness instrument` time. Default 16 (= 1 MiB).
    #[serde(default)]
    pub pages_allocated: u32,
    /// REQ-079 — trace records that found no room. 0 with `overflow` set means
    /// that the number is not known.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub records_lost: u64,
    /// REQ-079 — invocations that did not return.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aborted_calls: Vec<String>,
    /// [`crate::instrument::TRACE_FORMAT`] of the module that ran; 0 up to v0.46.4.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub trace_format: u32,
    /// Functions (local index, name and reason) whose decisions get no result,
    /// see [`crate::instrument::Manifest::not_measured`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub not_measured: BTreeMap<u32, String>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's signature
fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl TraceHealth {
    /// First line of every report when some functions could not be measured.
    pub fn not_measured_line(&self) -> Option<String> {
        const SHOWN: usize = 10;
        let n = self.not_measured.len();
        let names: Vec<&str> = self
            .not_measured
            .values()
            .take(SHOWN)
            .map(String::as_str)
            .collect();
        let more = match n.saturating_sub(SHOWN) {
            0 => String::new(),
            m => format!("; and {m} more"),
        };
        (n > 0).then(|| {
            format!(
                "NOT MEASURED: {n} function(s): {}{more}. Their decisions get no MC/DC result.",
                names.join("; ")
            )
        })
    }

    /// Why the rows of this run can't be relied on, although none is missing:
    /// a module instrumented by v0.46.4 or older wrote them. Branch counts are
    /// not affected.
    pub fn old_rows(&self) -> Option<String> {
        (self.trace_parser_active && self.trace_format < crate::instrument::TRACE_FORMAT).then(
            || {
                "INCOMPLETE: this comes from a module instrumented by witness v0.46.4 or older, \
                 which can record a condition wrongly or leave it out. Instrument the module again \
                 with this version, then run it again. Nothing here counts as full MC/DC."
                    .to_string()
            },
        )
    }

    /// Why this run is not complete; `None` when nothing is known to be missing.
    pub fn incomplete(&self) -> Option<String> {
        let mut why = Vec::new();
        if self.overflow {
            let lost = match self.records_lost {
                0 => "an unknown number of records lost".to_string(),
                1 => "1 record lost".to_string(),
                n => format!("{n} records lost"),
            };
            why.push(format!(
                "the trace memory was full, {lost}. Instrument again with a higher \
                 WITNESS_TRACE_PAGES"
            ));
        }
        if !self.aborted_calls.is_empty() {
            why.push(format!(
                "{} call(s) did not return: {}",
                self.aborted_calls.len(),
                self.aborted_calls.join(", ")
            ));
        }
        (!why.is_empty()).then(|| {
            format!(
                "INCOMPLETE: {}. Part of the run is missing, so nothing here counts as full MC/DC.",
                why.join("; ")
            )
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BranchHit {
    pub id: u32,
    pub function_index: u32,
    pub function_name: Option<String>,
    /// v0.31 (DEC-038) — demangled display form of `function_name`,
    /// propagated from the manifest so the report reads it without
    /// re-demangling. Absent for plain (non-mangled) names and for run
    /// records produced before v0.31.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_display: Option<String>,
    pub kind: BranchKind,
    pub instr_index: u32,
    pub hits: u64,
}

impl BranchHit {
    /// Human-readable name: demangled `function_display` if present,
    /// else the raw `function_name`. Mirrors
    /// [`crate::instrument::BranchEntry::display_name`].
    pub fn display_name(&self) -> Option<&str> {
        self.function_display
            .as_deref()
            .or(self.function_name.as_deref())
    }
}

impl RunRecord {
    /// REQ-079 — set when the module has branches, no call was recorded and none was reached.
    /// Without any branch it is not judged here: the report says so and takes `--allow-empty`.
    pub fn nothing_called(&self) -> Option<String> {
        let called = self
            .invoked
            .iter()
            .any(|n| !n.starts_with("__witness_trace_bytes="));
        let reached = self.branches.iter().any(|b| b.hits > 0)
            || self.decisions.iter().any(|d| !d.rows.is_empty());
        (!self.branches.is_empty() && !called && !reached).then(|| {
            "nothing was measured: no function was called, or none that reaches a branch. \
             Name one with --invoke, or call one in the harness."
                .to_string()
        })
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self).map_err(Error::Serde)?;
        std::fs::write(path, json).map_err(Error::Io)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).map_err(Error::Io)?;
        serde_json::from_slice(&bytes).map_err(|source| Error::RunOutput {
            path: path.to_path_buf(),
            source,
        })
    }
}

/// Counter snapshot the subprocess harness writes; the bridge format
/// between harnesses and witness's run-record assembly.
///
/// Two schema versions are supported:
///
/// - `witness-harness-v1` (v0.6.0+) — counters only. MC/DC reconstruction
///   degrades to branch coverage in this mode.
/// - `witness-harness-v2` (v0.9.5+) — counters plus per-row snapshots
///   carrying brvals / brcnts / trace memory, mirroring exactly what
///   embedded wasmtime mode reads. Subprocess harnesses producing v2
///   data give full MC/DC truth tables.
///
/// The `rows` field is required for v2 and ignored for v1. Existing v1
/// harnesses need one addition since v0.46.5: `aborted`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HarnessSnapshot {
    pub schema: String,
    pub counters: HashMap<String, u64>,

    /// v0.9.5+ — per-row snapshots for full MC/DC reconstruction.
    /// Required when `schema == "witness-harness-v2"`. Each entry is the
    /// captured state immediately after a row's invocation, with
    /// `__witness_trace_reset` + `__witness_row_reset` called before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<Vec<HarnessRow>>,

    /// REQ-079 — names of the calls that did not return (trap, exit). Both
    /// schemas; an empty list says that every call returned. Without this field
    /// `witness run` refuses the snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aborted: Option<Vec<String>>,
}

/// One row's worth of captured state in a v2 harness snapshot.
///
/// Maps directly onto what `run_via_embedded` reads after each
/// `--invoke` call — same field semantics, same encoding rules.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HarnessRow {
    /// Name of the export the harness invoked for this row.
    pub name: String,
    /// First i32 result of the export. Read but not used since v0.46.5: it
    /// can be the value of something other than the decision.
    #[serde(default)]
    pub outcome: Option<i32>,
    /// `__witness_brval_<id>` global value at end-of-row.
    pub brvals: HashMap<String, u32>,
    /// `__witness_brcnt_<id>` global value at end-of-row.
    pub brcnts: HashMap<String, u32>,
    /// Base64-encoded snapshot of `__witness_trace` memory (with the
    /// 16-byte header). Empty string is allowed and means the harness
    /// chose not to ship the trace (acceptable for chain_kind=And/Or
    /// decisions where condition values alone derive the outcome, but
    /// breaks per-iteration MC/DC for inlined code).
    #[serde(default)]
    pub trace_b64: String,
}

impl HarnessSnapshot {
    /// v0.6.0 schema — counters only.
    pub const SCHEMA_V1: &'static str = "witness-harness-v1";
    /// v0.9.5 schema — counters plus per-row snapshots.
    pub const SCHEMA_V2: &'static str = "witness-harness-v2";

    /// Backwards-compat alias retained because the v0.6.0 docs and
    /// integration test reference `HarnessSnapshot::SCHEMA`. New code
    /// should use `SCHEMA_V1` or `SCHEMA_V2` explicitly.
    pub const SCHEMA: &'static str = Self::SCHEMA_V1;

    pub fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).map_err(Error::Io)?;
        serde_json::from_slice(&bytes).map_err(|source| Error::RunOutput {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Convert string-keyed counters to `branch_id -> hits` for merging.
    pub fn into_id_map(self) -> Result<HashMap<u32, u64>> {
        let mut out = HashMap::new();
        for (k, v) in self.counters {
            let id = k.parse::<u32>().map_err(|_| {
                Error::Runtime(anyhow::anyhow!(
                    "harness snapshot contains non-numeric counter id `{k}`"
                ))
            })?;
            out.insert(id, v);
        }
        Ok(out)
    }

    /// Borrow-friendly counter conversion (used by the v2 path which
    /// also wants to inspect `rows` afterwards).
    pub fn counters_as_id_map(&self) -> Result<HashMap<u32, u64>> {
        let mut out = HashMap::new();
        for (k, v) in &self.counters {
            let id = k.parse::<u32>().map_err(|_| {
                Error::Runtime(anyhow::anyhow!(
                    "harness snapshot contains non-numeric counter id `{k}`"
                ))
            })?;
            out.insert(id, *v);
        }
        Ok(out)
    }
}

/// Merge multiple `RunRecord`s into one by summing per-branch counters.
///
/// All inputs must share the same `schema_version`, `module_path`, and
/// branch list (same length, same `(id, function_index, instr_index,
/// kind)` per position). `invoked` lists are concatenated in input
/// order; `witness_version` is set to the current crate version (the
/// merge tool advertises itself, not any single input run).
pub fn merge_records(records: &[RunRecord]) -> Result<RunRecord> {
    let head = records
        .first()
        .ok_or_else(|| Error::Runtime(anyhow::anyhow!("merge_records called with no inputs")))?;

    for (i, r) in records.iter().enumerate().skip(1) {
        if r.schema_version != head.schema_version {
            return Err(Error::Runtime(anyhow::anyhow!(
                "schema mismatch at input {i}: expected `{}`, got `{}`",
                head.schema_version,
                r.schema_version
            )));
        }
        if r.module_path != head.module_path {
            return Err(Error::Runtime(anyhow::anyhow!(
                "module_path mismatch at input {i}: expected `{}`, got `{}`",
                head.module_path,
                r.module_path
            )));
        }
        if r.branches.len() != head.branches.len() {
            return Err(Error::Runtime(anyhow::anyhow!(
                "branch count mismatch at input {i}: expected {}, got {}",
                head.branches.len(),
                r.branches.len()
            )));
        }
        for (j, (a, b)) in head.branches.iter().zip(r.branches.iter()).enumerate() {
            let same = a.id == b.id
                && a.function_index == b.function_index
                && a.instr_index == b.instr_index
                && a.kind == b.kind;
            if !same {
                return Err(Error::Runtime(anyhow::anyhow!(
                    "branch entry {j} differs between input 0 and input {i} \
                     (id/function_index/instr_index/kind must match)"
                )));
            }
        }
    }

    let mut merged_branches: Vec<BranchHit> = head.branches.clone();
    for r in records.iter().skip(1) {
        for (acc, b) in merged_branches.iter_mut().zip(r.branches.iter()) {
            acc.hits = acc.hits.saturating_add(b.hits);
        }
    }

    let mut invoked: Vec<String> = Vec::new();
    for r in records {
        invoked.extend(r.invoked.iter().cloned());
    }

    // v0.6: concatenate decision rows in input order, preserving per-decision
    // identity. Cross-record decision ids must agree (they come from the
    // shared manifest); we trust the validation above to catch mismatches.
    let mut merged_decisions: Vec<DecisionRecord> = head.decisions.clone();
    for r in records.iter().skip(1) {
        for (acc, d) in merged_decisions.iter_mut().zip(r.decisions.iter()) {
            acc.rows.extend(d.rows.iter().cloned());
        }
    }
    let merged_health = TraceHealth {
        overflow: records.iter().any(|r| r.trace_health.overflow),
        rows: records.iter().map(|r| r.trace_health.rows).sum(),
        trace_parser_active: records.iter().any(|r| r.trace_health.trace_parser_active),
        // v0.9.8 — sum bytes-used across merged runs, but take the max
        // pages_allocated since that's a fixed-per-module value (any
        // disagreement here means the inputs were instrumented with
        // different WITNESS_TRACE_PAGES, which is technically a manifest
        // mismatch the merge validator should reject — for now we keep
        // the larger value, which is the safer-side reading).
        bytes_used: records.iter().map(|r| r.trace_health.bytes_used).sum(),
        pages_allocated: records
            .iter()
            .map(|r| r.trace_health.pages_allocated)
            .max()
            .unwrap_or(0),
        records_lost: records
            .iter()
            .fold(0, |n, r| r.trace_health.records_lost.saturating_add(n)),
        aborted_calls: records
            .iter()
            .flat_map(|r| r.trace_health.aborted_calls.iter().cloned())
            .collect(),
        // One old run spoils the rows of all.
        trace_format: records
            .iter()
            .filter(|r| r.trace_health.trace_parser_active)
            .map(|r| r.trace_health.trace_format)
            .min()
            .unwrap_or(crate::instrument::TRACE_FORMAT),
        not_measured: records
            .iter()
            .flat_map(|r| r.trace_health.not_measured.clone())
            .collect(),
    };

    Ok(RunRecord {
        schema_version: head.schema_version.clone(),
        witness_version: env!("CARGO_PKG_VERSION").to_string(),
        module_path: head.module_path.clone(),
        invoked,
        branches: merged_branches,
        decisions: merged_decisions,
        trace_health: merged_health,
        stubbed_imports: Vec::new(),
    })
}

/// Read N run JSON files and write the merged result to `output`.
pub fn merge_files(inputs: &[PathBuf], output: &Path) -> Result<()> {
    if inputs.is_empty() {
        return Err(Error::Runtime(anyhow::anyhow!(
            "merge requires at least one input run JSON"
        )));
    }
    let records: Vec<RunRecord> = inputs
        .iter()
        .map(|p| RunRecord::load(p))
        .collect::<Result<Vec<_>>>()?;
    let merged = merge_records(&records)?;
    merged.save(output)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::*;
    use crate::instrument::BranchKind;
    use tempfile::tempdir;

    fn make_record(module_path: &str, hits_seq: &[u64]) -> RunRecord {
        let branches: Vec<BranchHit> = hits_seq
            .iter()
            .enumerate()
            .map(|(i, &h)| BranchHit {
                id: u32::try_from(i).unwrap(),
                function_index: 0,
                function_name: None,
                function_display: None,
                kind: BranchKind::BrIf,
                instr_index: u32::try_from(i).unwrap(),
                hits: h,
            })
            .collect();
        RunRecord {
            schema_version: "2".to_string(),
            witness_version: "test".to_string(),
            module_path: module_path.to_string(),
            invoked: vec!["fn1".to_string()],
            branches,
            decisions: vec![],
            trace_health: TraceHealth::default(),
            stubbed_imports: Vec::new(),
        }
    }

    #[test]
    fn merge_sums_counters() {
        let a = make_record("m.wasm", &[1, 0, 3]);
        let b = make_record("m.wasm", &[0, 5, 2]);
        let merged = merge_records(&[a, b]).unwrap();
        assert_eq!(merged.branches.len(), 3);
        assert_eq!(merged.branches[0].hits, 1);
        assert_eq!(merged.branches[1].hits, 5);
        assert_eq!(merged.branches[2].hits, 5);
        assert_eq!(merged.invoked, vec!["fn1".to_string(), "fn1".to_string()]);
    }

    #[test]
    fn merge_rejects_module_mismatch() {
        let a = make_record("m1.wasm", &[1]);
        let b = make_record("m2.wasm", &[1]);
        let result = merge_records(&[a, b]);
        assert!(matches!(result, Err(Error::Runtime(_))));
    }

    #[test]
    fn merge_rejects_branch_count_mismatch() {
        let a = make_record("m.wasm", &[1, 2]);
        let b = make_record("m.wasm", &[1, 2, 3]);
        let result = merge_records(&[a, b]);
        assert!(matches!(result, Err(Error::Runtime(_))));
    }

    #[test]
    fn merge_rejects_empty() {
        let result = merge_records(&[]);
        assert!(matches!(result, Err(Error::Runtime(_))));
    }

    #[test]
    fn merge_files_round_trip() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.json");
        let b = dir.path().join("b.json");
        let out = dir.path().join("merged.json");
        make_record("m.wasm", &[2, 0]).save(&a).unwrap();
        make_record("m.wasm", &[0, 3]).save(&b).unwrap();
        merge_files(&[a, b], &out).unwrap();
        let merged = RunRecord::load(&out).unwrap();
        assert_eq!(merged.branches[0].hits, 2);
        assert_eq!(merged.branches[1].hits, 3);
        assert_eq!(merged.witness_version, env!("CARGO_PKG_VERSION"));
    }
}
