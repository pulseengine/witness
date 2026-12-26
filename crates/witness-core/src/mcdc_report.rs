//! MC/DC report — truth tables, independent-effect verdicts, gap analysis.
//!
//! Consumes `RunRecord.decisions` (populated by the v0.6 runner from
//! per-condition globals captured between row markers) and emits per-decision
//! truth tables, condition-level independent-effect verdicts under masking
//! MC/DC (DO-178C accepted variant), and row-closure recommendations for
//! conditions that lack a proving pair.
//!
//! Schema URL: `https://pulseengine.eu/witness-mcdc/v1`.
//!
//! Pure-data: this module compiles to `wasm32-wasip2`. Inputs are
//! deserialised RunRecord values; outputs are serialisable McdcReport
//! values plus a human-readable text formatter.

use crate::Result;
use crate::run_record::{DecisionRecord, DecisionRow, RunRecord, TraceHealth};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const MCDC_SCHEMA_URL: &str = "https://pulseengine.eu/witness-mcdc/v1";
/// v0.13.0 — mcdc-v2 endpoint. Adds per-row `inline_context` tags
/// and per-context `DecisionVerdict.per_context` drill-down views.
/// Producers select via `--mcdc-schema v2` (default stays v1 in
/// v0.13.0; flipped to v2 in v0.13.1 once the soak validates).
pub const MCDC_SCHEMA_URL_V2: &str = "https://pulseengine.eu/witness-mcdc/v2";
/// v0.14.0 — mcdc-v3 endpoint. Adds full DWARF inlined-call CHAIN
/// (`Vec<InlineContext>`) per row + per RowView, alongside the
/// single-hop leaf context that v2 already ships. Producers select
/// via `--mcdc-schema v3`. v0.14.0 keeps default at v2; a later
/// release will flip when the chain shape stabilises.
pub const MCDC_SCHEMA_URL_V3: &str = "https://pulseengine.eu/witness-mcdc/v3";

/// v0.13.0 — schema selector for `McdcReport::from_record_v*` and
/// `predicate::build_mcdc_statement_v*`. Kept as a small enum
/// instead of a bool so future schema bumps extend cleanly without
/// rewriting call-site signatures.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum McdcSchemaVersion {
    /// v0.13.0 shipped V1 as default for a soak window. v0.13.1
    /// flipped the default to V2.
    V1,
    /// v0.13.0 superset. Default in v0.13.1..v0.14.x. Pass
    /// `--mcdc-schema v2` to lock to this version explicitly.
    V2,
    /// v0.14.0 — adds full inline call chain (`Vec<InlineContext>`)
    /// per row + per `RowView`, on top of v2's single-hop leaf.
    /// v0.15.0 (this release) flips the default to V3.
    #[default]
    V3,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct McdcReport {
    /// REQ-079 — set, and first in every format, when part of the run is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<String>,
    /// REQ-079 — set when the report says nothing about the tests: why not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nothing_measured: Option<String>,
    /// [`NOT_VERIFIED`], set when a condition here has that reason. Not in v1 and v2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_verified: Option<String>,
    pub schema: String,
    pub witness_version: String,
    pub module: String,
    pub overall: McdcOverall,
    pub decisions: Vec<DecisionVerdict>,
    pub trace_health: TraceHealth,
    /// v0.10.0 — declares the polarity convention the truth-table
    /// `c0=T` columns use. v0.9.x reports recorded the **wasm
    /// br_if value** (a Rust `if a { ... }` lowers to
    /// `i32.eqz; br_if`, so the br_if fires when `a` is FALSE; we
    /// recorded that value). v0.10.0 keeps the same on-the-wire
    /// semantics (changing it would silently invert thousands of
    /// existing reports) but adds this field so consumers can detect
    /// the convention. See `docs/concepts.md` §4 for a worked example.
    ///
    /// Always `"wasm-early-exit"` in v0.10.0. v0.10.x may add
    /// `"source-equivalent"` as an opt-in (`witness report
    /// --polarity source`) once the inversion table is fully tested.
    /// Field is `#[serde(default)]` so v0.9.x reports keep loading.
    #[serde(default = "default_polarity")]
    pub interpretation_polarity: String,
}

fn default_polarity() -> String {
    "wasm-early-exit".to_string()
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct McdcOverall {
    pub decisions_total: u32,
    /// Always 0 since v0.46.5: see [`NOT_VERIFIED`]. Kept for programs that read it.
    pub decisions_full_mcdc: u32,
    pub conditions_total: u32,
    /// Always 0 since v0.46.5, like `decisions_full_mcdc`.
    pub conditions_proved: u32,
    /// Includes the conditions with the reason `not_verified`.
    pub conditions_gap: u32,
    pub conditions_dead: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct DecisionVerdict {
    pub id: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
    /// v0.12.0 — inlined call-site context, when the source decision
    /// was reconstructed from an inlined-subroutine instance. Lets
    /// reviewers see "this Decision is `is_safe` inlined from
    /// `validate.rs:5`" vs "...from `audit.rs:10`" — otherwise the
    /// two split Decisions look identical at the source level. Absent
    /// when the decision is at top level or DWARF didn't supply
    /// inlining info.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_context: Option<crate::instrument::InlineContext>,
    /// #179 — the full inlined call chain (outermost→innermost) for this
    /// decision, taken from its rows. `inline_context` above is the leaf
    /// (innermost); this preserves the *outermost* frame (the user's own call
    /// site) so the per-file rollup can book the decision to user code, not the
    /// stdlib frame it was inlined into. Absent when no row carried a chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_chain: Option<Vec<crate::instrument::InlineContext>>,
    pub conditions: Vec<ConditionVerdict>,
    /// Read-only view of `DecisionRow` for downstream renderers.
    pub truth_table: Vec<RowView>,
    /// [`OUTCOME_DERIVED`], set when the outcomes in `truth_table` are derived. Not in v1 and v2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_note: Option<String>,
    pub status: DecisionStatus,
    /// v0.11.5 — discriminant-bit independent-effect derivation for
    /// br_table-shape decisions. Present only when (a) the decision
    /// is br_table-shaped, (b) at least one row carried a non-empty
    /// `raw_brvals` map (i.e. the run was produced by v0.11.5+
    /// instrumentation). The per-arm verdict in `conditions` stays
    /// the headline reviewer view; this audit block carries the
    /// textbook MC/DC-over-the-discriminant proof for DO-178C
    /// objective 5.2 work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub br_table_audit: Option<BrTableAudit>,
    /// v0.13.0 — per-context verdict drill-down. One entry per
    /// distinct non-`None` `inline_context` observed across the
    /// decision's rows that has at least 2 rows. Each entry runs the
    /// same MC/DC kernel as the headline (using only that context's
    /// rows), so reviewers can see "this Decision has all its pairs when
    /// inlined from `validate.rs:5` but Partial when inlined from
    /// `audit.rs:10`" without losing the unified-Decision shape.
    /// Empty when no rows carry inline_context tags (pre-v0.13
    /// instrumentation, or no DWARF inlining detected) or when every
    /// row tagged the same context (the headline already covers it).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub per_context: Vec<PerContextVerdict>,
    /// #352 — machine-readable reason the status was capped below what
    /// the row pairs alone would give. `unobserved_tail_conditions`: the
    /// decision's last operand produces its value and has no `br_if`, so
    /// it is never observed. Absent when nothing was capped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
    /// #352 — trailing operands witness cannot observe (see
    /// `Decision::unobserved_tail_conditions`). Absent when 0.
    #[serde(default, skip_serializing_if = "crate::run_record::is_zero_u32")]
    pub unobserved_tail_conditions: u32,
}

/// v0.13.0 — per-call-site verdict view within a unified Decision.
/// The reviewer reads the headline `DecisionVerdict` for the all-
/// rows aggregate; this drill-down filters rows by their
/// `inline_context` tag and re-runs the kernel against just that
/// subset. A Decision with split contexts where one site has full
/// pair coverage and another has gaps surfaces both pictures here
/// instead of being aggregated into a single Partial verdict.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PerContextVerdict {
    pub inline_context: crate::instrument::InlineContext,
    /// v0.14.1 — full call chain for this bucket, when v3 mcdc
    /// envelope is requested. The bucket's `inline_context` is the
    /// chain's leaf (`chain.last()`); reviewers reading the drill-
    /// down see the full call path the bucket represents (not just
    /// the leaf). Stripped under v1/v2 schemas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_chain: Option<Vec<crate::instrument::InlineContext>>,
    pub conditions: Vec<ConditionVerdict>,
    pub status: DecisionStatus,
    pub proved_conditions: u32,
    pub gap_conditions: u32,
    pub dead_conditions: u32,
    /// Row ids contributing to this context's view. Reviewers can
    /// correlate against `truth_table[].row_id` to read the per-
    /// context truth-table without re-deriving the filter.
    pub row_ids: Vec<u32>,
}

/// v0.11.5 — discriminant-bit MC/DC audit derivation for a br_table
/// decision. Treats the integer discriminant as a vector of bits and
/// tries to find independent-effect witness pairs across rows. Two
/// rows form an independent-effect pair for bit *i* when bit *i*
/// differs and the firing arm differs (because the arm fired *is*
/// the outcome for a switch-shape decision). Since v0.46.5 no bit is
/// called proved: see [`NOT_VERIFIED`].
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BrTableAudit {
    /// Number of bits the audit considered. Equal to the highest set
    /// bit position across all observed discriminants, plus one. For a
    /// br_table with arms 0..7 + default, every observed value fits in
    /// 3 bits → `bit_width = 3`. Default-arm rows can lift this if the
    /// observed value runs higher.
    pub bit_width: u32,
    /// Per-bit verdict in ascending bit-position order (bit 0 first).
    pub bits: Vec<BrTableBitVerdict>,
    /// `gap` since v0.46.5.
    pub status: BrTableAuditStatus,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum BrTableAuditStatus {
    /// Reports up to v0.46.4 also say `proved` or `partial`; both are read as this.
    #[serde(alias = "proved", alias = "partial")]
    Gap,
    /// Decision was reached but no rows carried `raw_brvals` data
    /// (pre-v0.11.5 instrumentation).
    NotApplicable,
}

/// v0.11.5 — per-bit verdict within a br_table audit derivation.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BrTableBitVerdict {
    /// Bit position (0 = least-significant).
    pub bit: u32,
    pub status: BrTableBitStatus,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum BrTableBitStatus {
    /// The bit was observed. Reports up to v0.46.4 also say `proved`.
    #[serde(alias = "proved")]
    Gap,
    /// Bit position is dead — every observed discriminant agreed on
    /// this bit's value.
    Dead,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum DecisionStatus {
    /// The decision was reached. That's all witness says since v0.46.5: see
    /// [`NOT_VERIFIED`]. Reports up to v0.46.4 also say `full_mcdc` or
    /// `partial`; both are read as this.
    #[serde(alias = "full_mcdc", alias = "partial")]
    NoWitness,
    /// Decision had zero rows in the run.
    Unreached,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ConditionVerdict {
    pub index: u32,
    pub branch_id: u32,
    pub status: ConditionStatus,
    /// When `status` is `Gap`, a recommended condition vector that would
    /// close the missing pair. The expected outcome is "differs from the
    /// existing row this is paired with".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap_closure: Option<GapClosure>,
    /// Machine-readable reason for a gap. `not_verified` ([`NOT_VERIFIED_REASON`]):
    /// the tests took this branch both ways (a `br_table` arm: they took it), but
    /// witness can't tell whether that shows every condition of the source. `outcome_unverified` (#352): a row pair that differs on this condition
    /// exists, but its decision outcomes were not observed (they would
    /// have had to be inferred from condition values, which is unsound for
    /// a decision with an unobserved trailing operand). Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum ConditionStatus {
    /// Condition was evaluated in at least one row. Everything witness doesn't
    /// verify is a gap; `reason` says why. Reports up to v0.46.4 also say `proved`.
    #[serde(alias = "proved")]
    Gap,
    /// Condition never evaluated across any row in the run.
    Dead,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct GapClosure {
    /// Existing row this recommendation is paired against. The
    /// recommended row should have the same evaluated map for all
    /// indices except the target condition, with the target flipped.
    pub paired_with_row: u32,
    /// Recommended condition vector (target condition flipped from
    /// `paired_with_row`'s value).
    pub evaluated: BTreeMap<u32, bool>,
    /// The recommended row's outcome must differ from
    /// `paired_with_row`'s outcome to close the pair under masking
    /// MC/DC; the runner will confirm by executing the predicate.
    pub outcome_must_differ_from: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RowView {
    pub row_id: u32,
    pub evaluated: BTreeMap<u32, bool>,
    pub outcome: Option<bool>,
    /// v0.13.0 — DWARF inlined-call-site tag for this row, propagated
    /// from `DecisionRow.inline_context`. Lets reviewers reading the
    /// truth-table see which call site each row came from without
    /// cross-referencing the `per_context` drill-down. Absent on
    /// pre-v0.13 reports and on rows that tied between contexts at
    /// runner-tag time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_context: Option<crate::instrument::InlineContext>,
    /// v0.14.0 — full inline call chain for this row, alongside the
    /// single-hop `inline_context` leaf. Populated only on v3
    /// envelopes; v2/v1 strip it via `from_record_with_schema`.
    /// `chain.last() == inline_context.as_ref()` invariant holds
    /// when both are populated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_chain: Option<Vec<crate::instrument::InlineContext>>,
}

/// #352 — the guard's reason fields exist only in the v3 envelope (v1/v2 are
/// frozen with `additionalProperties: false`). The status itself is already
/// capped, so stripping loses only the explanation, never the honesty.
fn strip_v3_guard_fields(d: &mut DecisionVerdict) {
    d.status_reason = None;
    d.outcome_note = None;
    d.unobserved_tail_conditions = 0;
    let views = d.per_context.iter_mut().flat_map(|v| &mut v.conditions);
    for c in d.conditions.iter_mut().chain(views) {
        c.reason = None;
    }
}

impl McdcReport {
    /// v0.13.0 — schema-aware report builder. v2 keeps the new
    /// per-context drill-down + per-row inline_context tags;
    /// v1 strips them (zeroes `per_context` and clears each
    /// `RowView.inline_context`) so byte-clean v1 envelopes pass
    /// strict `additionalProperties: false` validators.
    pub fn from_record_with_schema(record: &RunRecord, schema: McdcSchemaVersion) -> Self {
        let mut report = Self::from_record_inner(record);
        match schema {
            McdcSchemaVersion::V1 => {
                report.schema = MCDC_SCHEMA_URL.to_string();
                report.not_verified = None;
                for d in &mut report.decisions {
                    strip_v3_guard_fields(d);
                    d.per_context.clear();
                    for r in &mut d.truth_table {
                        r.inline_context = None;
                        r.inline_chain = None;
                    }
                }
            }
            McdcSchemaVersion::V2 => {
                report.schema = MCDC_SCHEMA_URL_V2.to_string();
                report.not_verified = None;
                // v2 strips v3-only fields; keeps v2 fields intact.
                for d in &mut report.decisions {
                    strip_v3_guard_fields(d);
                    for r in &mut d.truth_table {
                        r.inline_chain = None;
                    }
                    for p in &mut d.per_context {
                        p.inline_chain = None;
                    }
                }
            }
            McdcSchemaVersion::V3 => {
                report.schema = MCDC_SCHEMA_URL_V3.to_string();
                // v3 keeps everything populated.
            }
        }
        report
    }

    /// Default entry-point. v0.13.0 keeps the v1 default (soak
    /// window); v0.13.1 will flip the default to v2.
    pub fn from_record(record: &RunRecord) -> Self {
        Self::from_record_with_schema(record, McdcSchemaVersion::default())
    }

    fn from_record_inner(record: &RunRecord) -> Self {
        let mut overall = McdcOverall::default();
        let mut decisions: Vec<DecisionVerdict> = Vec::with_capacity(record.decisions.len());

        for d in &record.decisions {
            let mut verdict = analyse_decision(d, &record.branches);
            // v0.9.7 — br_table-shape decisions are arm-coverage, not
            // Boolean MC/DC. Count their conditions in proved/gap/dead
            // (so reviewers see arm-hit truth) but exclude them from
            // the decision MC/DC ratio (numerator + denominator) — that
            // ratio is reserved for Boolean decisions where independent-
            // effect proofs apply. Reliable signal: every condition's
            // branch entry is BrTableTarget / BrTableDefault.
            let kinds: Vec<crate::instrument::BranchKind> = d
                .condition_branch_ids
                .iter()
                .filter_map(|bid| {
                    record
                        .branches
                        .iter()
                        .find(|b| b.id == *bid)
                        .map(|b| b.kind)
                })
                .collect();
            let is_br_table = !kinds.is_empty()
                && kinds.iter().all(|k| {
                    matches!(
                        k,
                        crate::instrument::BranchKind::BrTableTarget
                            | crate::instrument::BranchKind::BrTableDefault
                    )
                });
            // Without rows only: other decisions of the function may have a result.
            if d.rows.is_empty()
                && record.branches.iter().any(|b| {
                    d.condition_branch_ids.contains(&b.id)
                        && record
                            .trace_health
                            .not_measured
                            .contains_key(&b.function_index)
                })
            {
                verdict.status_reason = Some(NOT_MEASURED_REASON.to_string());
            }
            if !is_br_table {
                overall.decisions_total = overall.decisions_total.saturating_add(1);
            }
            for c in &verdict.conditions {
                overall.conditions_total = overall.conditions_total.saturating_add(1);
                match c.status {
                    ConditionStatus::Gap => {
                        overall.conditions_gap = overall.conditions_gap.saturating_add(1);
                    }
                    ConditionStatus::Dead => {
                        overall.conditions_dead = overall.conditions_dead.saturating_add(1);
                    }
                }
            }
            decisions.push(verdict);
        }

        // REQ-079 — with part of the run missing, no decision has all its rows.
        let health = &record.trace_health;
        let incomplete = health.incomplete().or_else(|| health.old_rows());
        if incomplete.is_some() {
            for d in &mut decisions {
                if d.all_branches_seen() {
                    d.status_reason = None;
                }
            }
        }

        let nothing_measured = crate::measured::no_decisions(overall.decisions_total, &decisions);
        let not_verified = (count_not_verified(&decisions) > 0).then(|| NOT_VERIFIED.to_string());
        McdcReport {
            incomplete,
            nothing_measured,
            not_verified,
            schema: MCDC_SCHEMA_URL.to_string(),
            witness_version: env!("CARGO_PKG_VERSION").to_string(),
            module: record.module_path.clone(),
            overall,
            decisions,
            trace_health: record.trace_health.clone(),
            interpretation_polarity: default_polarity(),
        }
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let unseen = self.trace_health.not_measured_line();
        for why in [
            &self.incomplete,
            &unseen,
            &self.nothing_measured,
            &self.not_verified,
        ]
        .into_iter()
        .flatten()
        {
            out.push_str(&format!("{why}\n"));
        }
        out.push_str(&format!("module: {}\n", self.module));
        if self.overall.decisions_total > 0 {
            out.push_str(&format!(
                "decisions: {}/{} full MC/DC{}; conditions: {} proved, {} gap, {} dead\n",
                self.overall.decisions_full_mcdc,
                self.overall.decisions_total,
                not_measured_part(&self.trace_health),
                self.overall.conditions_proved,
                self.overall.conditions_gap,
                self.overall.conditions_dead,
            ));
            // On a line of its own, after the totals: programs read the first "N gap".
            match count_not_verified(&self.decisions) {
                0 => {}
                n => out.push_str(&format!(
                    "not verified: {n} of the conditions counted as gap\n"
                )),
            }
        }
        for d in &self.decisions {
            out.push_str(&format!(
                "\ndecision #{}{}{}: {:?}\n",
                d.id,
                d.source_file
                    .as_ref()
                    .map(|f| format!(" {f}"))
                    .unwrap_or_default(),
                d.source_line.map(|l| format!(":{l}")).unwrap_or_default(),
                d.status,
            ));
            if d.status_reason.as_deref() == Some(NOT_MEASURED_REASON) {
                out.push_str("  NOT MEASURED: see the first lines of this report.\n");
            }
            if d.unobserved_tail_conditions > 0 {
                out.push_str(&format!(
                    "  NOTE: {} trailing operand(s) of this decision produce its value and have no \
                     branch, so witness never observes them \
                     (reason: {UNOBSERVED_TAIL_REASON}). Row outcomes come from the real return value, never inferred from conditions; they can be wrong for a small array or struct.\n",
                    d.unobserved_tail_conditions
                ));
            }
            if d.outcomes_derived() {
                out.push_str(&format!("  truth table ({OUTCOME_DERIVED}):\n"));
            } else {
                out.push_str("  truth table:\n");
            }
            for r in &d.truth_table {
                let cells = r
                    .evaluated
                    .iter()
                    .map(|(i, v)| format!("c{i}={}", if *v { "T" } else { "F" }))
                    .collect::<Vec<_>>()
                    .join(", ");
                let outcome = match r.outcome {
                    Some(true) => "T",
                    Some(false) => "F",
                    None => "?",
                };
                out.push_str(&format!(
                    "    row {}: {{{}}} -> {}\n",
                    r.row_id, cells, outcome
                ));
            }
            out.push_str("  conditions:\n");
            for c in &d.conditions {
                match c.status {
                    ConditionStatus::Gap => {
                        out.push_str(&format!("    c{} (branch {}): GAP", c.index, c.branch_id));
                        if c.branch_seen() {
                            out.push_str(", not verified\n");
                            continue;
                        }
                        if let Some(gap) = &c.gap_closure {
                            let cells = gap
                                .evaluated
                                .iter()
                                .map(|(i, v)| format!("c{i}={}", if *v { "T" } else { "F" }))
                                .collect::<Vec<_>>()
                                .join(", ");
                            out.push_str(&format!(
                                " — try a row {{{}}} (outcome must differ from row {})",
                                cells, gap.paired_with_row,
                            ));
                        }
                        if let Some(reason) = &c.reason {
                            out.push_str(&format!(" [reason: {reason}]"));
                        }
                        out.push('\n');
                    }
                    ConditionStatus::Dead => {
                        out.push_str(&format!(
                            "    c{} (branch {}): DEAD — never evaluated in any row\n",
                            c.index, c.branch_id
                        ));
                    }
                }
            }
            // v0.33 (DEC-041) — surface the discriminant-bit audit. The per-arm lines
            // above are branch coverage.
            if let Some(audit) = &d.br_table_audit {
                out.push_str(&format!(
                    "  br_table bit-audit ({} bit(s)): {:?}\n",
                    audit.bit_width, audit.status
                ));
                for bit in &audit.bits {
                    out.push_str(&format!("    bit {}: {:?}\n", bit.bit, bit.status));
                }
            }
        }
        out
    }
}

pub fn from_run_file(path: &Path) -> Result<McdcReport> {
    let record = RunRecord::load(path)?;
    Ok(McdcReport::from_record(&record))
}

// ---------------------------------------------------------------------------
// v0.7.1 — module-rollup report
// ---------------------------------------------------------------------------

/// Per-file MC/DC summary suitable for httparse-scale outputs where the
/// per-decision detail report (1500+ lines) is unreadable. Groups
/// decisions by `source_file` and reports decision / condition tallies
/// per file plus an overall total.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct McdcRollup {
    /// REQ-079 — set, and first in every format, when part of the run is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<String>,
    /// REQ-079 — set when the report says nothing about the tests: why not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nothing_measured: Option<String>,
    /// [`NOT_VERIFIED`], set when a condition here has that reason. Not in v1 and v2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_verified: Option<String>,
    pub schema: String,
    pub witness_version: String,
    pub module: String,
    pub overall: McdcOverall,
    pub by_file: Vec<FileRollup>,
    pub trace_health: TraceHealth,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FileRollup {
    pub source_file: String,
    pub decisions_total: u32,
    pub decisions_full_mcdc: u32,
    pub conditions_total: u32,
    pub conditions_proved: u32,
    pub conditions_gap: u32,
    pub conditions_dead: u32,
}

/// Which frame of a decision's inline chain the per-file rollup attributes it to
/// (#179). `Outermost` books a decision to the user's own code (the outermost call
/// frame — e.g. `lib.rs`), not the innermost inlined stdlib frame (`option.rs`),
/// which systematically under-reports the code under test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Attribution {
    /// Book to the outermost inline frame (user code). The default from v0.41.
    #[default]
    Outermost,
    /// Book to the innermost inlined frame (pre-v0.41 behaviour) — the leaf
    /// `source_file`, usually a stdlib/generated file.
    Innermost,
}

/// The file a decision is attributed to under `attribution`. `Outermost` uses the
/// first (outermost) frame of the inline chain — the user's own call site —
/// falling back to `source_file` when no chain is present; `Innermost` keeps the
/// leaf `source_file`. The innermost frame is never lost: it stays on the
/// decision's `source_file` and full `inline_chain` in the detailed report.
fn attribution_file(d: &DecisionVerdict, attribution: Attribution) -> String {
    let file = match attribution {
        Attribution::Innermost => d.source_file.clone(),
        Attribution::Outermost => d
            .inline_chain
            .as_ref()
            .and_then(|chain| chain.first())
            .and_then(|frame| frame.call_file.clone())
            .or_else(|| d.source_file.clone()),
    };
    file.unwrap_or_else(|| "(no source-file)".to_string())
}

impl McdcRollup {
    pub fn from_report(r: &McdcReport, attribution: Attribution) -> Self {
        let mut by_file_map: BTreeMap<String, FileRollup> = BTreeMap::new();
        for d in &r.decisions {
            let key = attribution_file(d, attribution);
            let entry = by_file_map.entry(key.clone()).or_insert(FileRollup {
                source_file: key,
                decisions_total: 0,
                decisions_full_mcdc: 0,
                conditions_total: 0,
                conditions_proved: 0,
                conditions_gap: 0,
                conditions_dead: 0,
            });
            entry.decisions_total = entry.decisions_total.saturating_add(1);
            for c in &d.conditions {
                entry.conditions_total = entry.conditions_total.saturating_add(1);
                match c.status {
                    ConditionStatus::Gap => {
                        entry.conditions_gap = entry.conditions_gap.saturating_add(1);
                    }
                    ConditionStatus::Dead => {
                        entry.conditions_dead = entry.conditions_dead.saturating_add(1);
                    }
                }
            }
        }
        // Sort by decisions_total descending — the user's most-important
        // file (most decisions) lands at the top.
        let mut by_file: Vec<FileRollup> = by_file_map.into_values().collect();
        // Sort by decisions_total descending — the user's most-important
        // file (most decisions) lands at the top. Negate the key for descending.
        by_file.sort_by_key(|f| std::cmp::Reverse(f.decisions_total));

        McdcRollup {
            incomplete: r.incomplete.clone(),
            nothing_measured: r.nothing_measured.clone(),
            not_verified: r.not_verified.clone(),
            schema: format!("{MCDC_SCHEMA_URL}/rollup"),
            witness_version: r.witness_version.clone(),
            module: r.module.clone(),
            overall: r.overall.clone(),
            by_file,
            trace_health: r.trace_health.clone(),
        }
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let unseen = self.trace_health.not_measured_line();
        for why in [
            &self.incomplete,
            &unseen,
            &self.nothing_measured,
            &self.not_verified,
        ]
        .into_iter()
        .flatten()
        {
            out.push_str(&format!("{why}\n"));
        }
        out.push_str(&format!("module: {}\n", self.module));
        if self.overall.decisions_total == 0 {
            return out;
        }
        out.push_str(&format!(
            "overall: {}/{} full MC/DC{}; conditions: {} proved, {} gap, {} dead ({} total)\n",
            self.overall.decisions_full_mcdc,
            self.overall.decisions_total,
            not_measured_part(&self.trace_health),
            self.overall.conditions_proved,
            self.overall.conditions_gap,
            self.overall.conditions_dead,
            self.overall.conditions_total,
        ));
        out.push('\n');
        out.push_str(&format!(
            "{:<40} {:>10} {:>10} {:>10} {:>10} {:>10}\n",
            "source file", "decisions", "full mcdc", "proved", "gap", "dead",
        ));
        out.push_str(&format!(
            "{:-<40} {:->10} {:->10} {:->10} {:->10} {:->10}\n",
            "", "", "", "", "", "",
        ));
        for f in &self.by_file {
            out.push_str(&format!(
                "{:<40} {:>10} {:>10} {:>10} {:>10} {:>10}\n",
                truncate_left(&f.source_file, 40),
                f.decisions_total,
                f.decisions_full_mcdc,
                f.conditions_proved,
                f.conditions_gap,
                f.conditions_dead,
            ));
        }
        out
    }
}

fn truncate_left(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        // Keep the rightmost max-1 chars and prepend an ellipsis.
        let suffix: String = s.chars().rev().take(max.saturating_sub(1)).collect();
        let suffix: String = suffix.chars().rev().collect();
        format!("…{suffix}")
    }
}

pub fn rollup_from_run_file(path: &Path, attribution: Attribution) -> Result<McdcRollup> {
    let report = from_run_file(path)?;
    Ok(McdcRollup::from_report(&report, attribution))
}

fn analyse_decision(
    d: &DecisionRecord,
    branches: &[crate::run_record::BranchHit],
) -> DecisionVerdict {
    let truth_table: Vec<RowView> = d
        .rows
        .iter()
        .map(|r| RowView {
            row_id: r.row_id,
            evaluated: r.evaluated.clone(),
            outcome: r.outcome,
            inline_context: r.inline_context.clone(),
            inline_chain: r.inline_chain.clone(),
        })
        .collect();

    // #179: preserve the outermost inline frame (user code) for rollup
    // attribution. All rows of one decision share the same source call chain;
    // take the first row that carries one.
    let inline_chain = d.rows.iter().find_map(|r| r.inline_chain.clone());

    // v0.9.7 — br_table-shape decision. All conditions are
    // BrTableTarget / BrTableDefault entries that share a
    // (function, file, line) triple. There's no Boolean MC/DC to
    // prove (arms are mutually exclusive); per-arm coverage is the
    // honest measurement. Use BranchHit.hits to tell an arm that ran
    // (counter > 0) from a Dead one (counter = 0).
    let condition_kinds: Vec<crate::instrument::BranchKind> = d
        .condition_branch_ids
        .iter()
        .filter_map(|bid| branches.iter().find(|b| b.id == *bid).map(|b| b.kind))
        .collect();
    let is_br_table_decision = !condition_kinds.is_empty()
        && condition_kinds.iter().all(|k| {
            matches!(
                k,
                crate::instrument::BranchKind::BrTableTarget
                    | crate::instrument::BranchKind::BrTableDefault
            )
        });

    if is_br_table_decision {
        let conditions: Vec<ConditionVerdict> = d
            .condition_branch_ids
            .iter()
            .enumerate()
            .map(|(i, &bid)| {
                let hits = branches
                    .iter()
                    .find(|b| b.id == bid)
                    .map(|b| b.hits)
                    .unwrap_or(0);
                let (status, reason) = if hits > 0 {
                    (ConditionStatus::Gap, Some(NOT_VERIFIED_REASON.to_string()))
                } else {
                    (ConditionStatus::Dead, None)
                };
                ConditionVerdict {
                    reason,
                    index: u32::try_from(i).unwrap_or(u32::MAX),
                    branch_id: bid,
                    status,
                    gap_closure: None,
                }
            })
            .collect();
        let any_arm_ran = conditions
            .iter()
            .any(|c| matches!(c.status, ConditionStatus::Gap));
        // v0.11.5 — derive the discriminant-bit audit from the captured
        // `raw_brvals` per row. Skipped silently when pre-v0.11.5
        // instrumentation produced no raw values.
        let br_table_audit = derive_br_table_audit(d);
        let status = if any_arm_ran {
            DecisionStatus::NoWitness
        } else {
            DecisionStatus::Unreached
        };
        // br_table-shape decisions don't have boolean MC/DC pair-
        // finding to filter per context; per_context stays empty.
        return DecisionVerdict {
            status_reason: None,
            outcome_note: outcomes_derived(&truth_table, 0).then(|| OUTCOME_DERIVED.to_string()),
            unobserved_tail_conditions: 0,
            id: d.id,
            source_file: d.source_file.clone(),
            source_line: d.source_line,
            inline_context: d.inline_context.clone(),
            inline_chain: inline_chain.clone(),
            conditions,
            truth_table,
            status,
            br_table_audit,
            per_context: Vec::new(),
        };
    }

    if d.rows.is_empty() {
        return DecisionVerdict {
            status_reason: None,
            outcome_note: None,
            unobserved_tail_conditions: 0,
            id: d.id,
            source_file: d.source_file.clone(),
            source_line: d.source_line,
            inline_context: d.inline_context.clone(),
            inline_chain: inline_chain.clone(),
            conditions: d
                .condition_branch_ids
                .iter()
                .enumerate()
                .map(|(i, &bid)| ConditionVerdict {
                    reason: None,
                    index: u32::try_from(i).unwrap_or(u32::MAX),
                    branch_id: bid,
                    status: ConditionStatus::Dead,
                    gap_closure: None,
                })
                .collect(),
            truth_table,
            status: DecisionStatus::Unreached,
            br_table_audit: None,
            per_context: Vec::new(),
        };
    }

    let mut conditions: Vec<ConditionVerdict> = Vec::with_capacity(d.condition_branch_ids.len());
    let n = d.condition_branch_ids.len();
    for (idx, &branch_id) in d.condition_branch_ids.iter().enumerate() {
        let i = u32::try_from(idx).unwrap_or(u32::MAX);
        let condition_evaluated_anywhere = d.rows.iter().any(|r| r.evaluated.contains_key(&i));
        if !condition_evaluated_anywhere {
            conditions.push(ConditionVerdict {
                reason: None,
                index: i,
                branch_id,
                status: ConditionStatus::Dead,
                gap_closure: None,
            });
            continue;
        }

        match find_independent_effect_pair(&d.rows, i, n) {
            Some(_) => {
                conditions.push(ConditionVerdict {
                    reason: Some(NOT_VERIFIED_REASON.to_string()),
                    index: i,
                    branch_id,
                    status: ConditionStatus::Gap,
                    gap_closure: None,
                });
            }
            None => {
                let gap = recommend_gap_closure(&d.rows, i);
                conditions.push(ConditionVerdict {
                    reason: unverified_reason(&d.rows, i),
                    index: i,
                    branch_id,
                    status: ConditionStatus::Gap,
                    gap_closure: gap,
                });
            }
        }
    }

    // Every branch condition has its pair of rows: what is left is the doubt
    // about the source. #352 (G2) — with an unobserved trailing operand there is
    // even a known condition without a pair, so that reason comes first.
    let all_seen = !conditions.is_empty() && conditions.iter().all(ConditionVerdict::branch_seen);
    let status_reason = match (all_seen, d.unobserved_tail_conditions) {
        (false, _) => None,
        (true, 0) => Some(NOT_VERIFIED_REASON.to_string()),
        (true, _) => Some(UNOBSERVED_TAIL_REASON.to_string()),
    };

    // v0.13.0 — per-context drill-down. Filter rows by their
    // `inline_context` tag and re-run the kernel against each
    // non-trivial subset. Lets reviewers see Decision-level proof
    // breakdown by call site without losing the unified-Decision
    // headline shape.
    let per_context = derive_per_context(d, &conditions);
    let outcome_note = outcomes_derived(&truth_table, d.unobserved_tail_conditions)
        .then(|| OUTCOME_DERIVED.to_string());
    DecisionVerdict {
        status_reason,
        outcome_note,
        unobserved_tail_conditions: d.unobserved_tail_conditions,
        id: d.id,
        source_file: d.source_file.clone(),
        source_line: d.source_line,
        inline_context: d.inline_context.clone(),
        inline_chain,
        conditions,
        truth_table,
        status: DecisionStatus::NoWitness,
        per_context,
        // Boolean (non-br_table) decisions don't carry the audit
        // block. The audit layer is reserved for
        // switch-shape decisions where the source has no boolean
        // chain to find pairs over.
        br_table_audit: None,
    }
}

/// v0.11.5 — derive the discriminant-bit audit verdict for a
/// br_table-shape decision. Walks the captured `raw_brvals` per row
/// and tries to find independent-effect witness pairs across each
/// bit position. A pair (row A, row B) proves bit *i* when:
/// - A and B differ in bit *i* of their discriminant, AND
/// - the firing arm differs between A and B (because the firing
///   arm is the outcome for a switch-shape decision).
///
/// The firing arm per row is recovered by finding the unique
/// condition index in `evaluated` that the row marked as present —
/// the runner sets that on every arm fire (br_table arms get one
/// hit per row at most).
///
/// Returns `None` when the decision is reached but no row carried
/// `raw_brvals` (pre-v0.11.5 instrumentation), so consumers can
/// distinguish "audit skipped because no data" from "audit ran and
/// produced a verdict."
/// v0.13.0 — produce per-context verdict views for a Boolean (non-
/// br_table) Decision. Walks the decision's rows, groups them by
/// their `inline_context` tag, and runs the same MC/DC kernel
/// against each non-trivial group. Returns an empty Vec when:
/// - no row carries an inline_context tag (pre-v0.13 run record);
/// - every row tagged the same context (the headline already
///   covers it; per_context would just repeat the same verdict);
/// - a context has fewer than 2 rows (singletons can't prove
///   anything; surfacing them adds noise without signal).
///
/// `headline_conditions` is passed in to avoid re-deriving the
/// dead-condition-everywhere check; per-context conditions inherit
/// that property (a condition that's dead in the all-rows view is
/// dead in any subset view too).
fn derive_per_context(
    d: &DecisionRecord,
    headline_conditions: &[ConditionVerdict],
) -> Vec<PerContextVerdict> {
    use std::collections::BTreeMap;
    // v0.16.0 — chain-based bucketing. When rows carry
    // `inline_chain` (v0.14+ wire format), bucket by the *full
    // chain* rather than just the leaf inline_context. This
    // matters whenever two rows share an innermost call site but
    // arrive there from different parent paths (the same
    // predicate inlined into two distinct wrapper-inlined-into-
    // dispatcher contexts produces identical leaves but different
    // chains). Rows without `inline_chain` (pre-v0.14) fall back
    // to leaf-bucketing — preserves v0.13 behaviour bit-for-bit.
    //
    // Bucket key shape: `Option<Vec<InlineContext>>`. The chain
    // is the primary key when present; the leaf wraps as a
    // single-element Vec when chain is absent (so v0.13 and v0.14
    // rows can co-exist in one buckets map without leaking chain
    // info to leaf-only consumers).
    let mut buckets: BTreeMap<Vec<crate::instrument::InlineContext>, Vec<&DecisionRow>> =
        BTreeMap::new();
    for r in &d.rows {
        let key: Vec<crate::instrument::InlineContext> =
            if let Some(chain) = r.inline_chain.as_ref() {
                chain.clone()
            } else if let Some(ctx) = r.inline_context.as_ref() {
                vec![ctx.clone()]
            } else {
                continue;
            };
        buckets.entry(key).or_default().push(r);
    }
    // Skip if no tagged rows OR all rows landed in a single
    // bucket (the headline already captures that case).
    if buckets.is_empty() {
        return Vec::new();
    }
    if buckets.len() == 1
        && d.rows
            .iter()
            .all(|r| r.inline_chain.is_some() || r.inline_context.is_some())
    {
        return Vec::new();
    }
    let n = d.condition_branch_ids.len();
    let mut out: Vec<PerContextVerdict> = Vec::with_capacity(buckets.len());
    for (chain_key, rows) in buckets {
        if rows.len() < 2 {
            // Single-row context can't prove independent effect of
            // any condition; skip rather than produce a noisy verdict.
            continue;
        }
        // Re-run the per-condition loop against just this context's
        // rows. Reuse find_independent_effect_pair unchanged — its
        // input is &[DecisionRow], which we materialise by cloning.
        let ctx_rows: Vec<DecisionRow> = rows.iter().map(|r| (*r).clone()).collect();
        let mut conditions: Vec<ConditionVerdict> = Vec::with_capacity(n);
        let mut gap_count: u32 = 0;
        let mut dead_count: u32 = 0;
        for (idx, &branch_id) in d.condition_branch_ids.iter().enumerate() {
            let i = u32::try_from(idx).unwrap_or(u32::MAX);
            let evaluated_anywhere = ctx_rows.iter().any(|r| r.evaluated.contains_key(&i));
            if !evaluated_anywhere {
                // Inherit the headline's dead status — the condition
                // is dead in this context too (in fact dead-stricter
                // since this is a subset of headline rows).
                let _ = headline_conditions;
                conditions.push(ConditionVerdict {
                    reason: None,
                    index: i,
                    branch_id,
                    status: ConditionStatus::Dead,
                    gap_closure: None,
                });
                dead_count = dead_count.saturating_add(1);
                continue;
            }
            match find_independent_effect_pair(&ctx_rows, i, n) {
                Some(_) => {
                    conditions.push(ConditionVerdict {
                        reason: Some(NOT_VERIFIED_REASON.to_string()),
                        index: i,
                        branch_id,
                        status: ConditionStatus::Gap,
                        gap_closure: None,
                    });
                    gap_count = gap_count.saturating_add(1);
                }
                None => {
                    let gap = recommend_gap_closure(&ctx_rows, i);
                    conditions.push(ConditionVerdict {
                        reason: unverified_reason(&ctx_rows, i),
                        index: i,
                        branch_id,
                        status: ConditionStatus::Gap,
                        gap_closure: gap,
                    });
                    gap_count = gap_count.saturating_add(1);
                }
            }
        }
        let row_ids: Vec<u32> = ctx_rows.iter().map(|r| r.row_id).collect();
        // v0.16.0 — the bucket key is now the full chain
        // (`chain_key`, with single-element Vec for v0.13-leaf-only
        // rows). The bucket's `inline_context` field carries the
        // leaf (`chain.last()` semantics — innermost frame); the
        // bucket's `inline_chain` field carries the whole chain
        // when it's multi-frame. Single-element chains keep
        // inline_chain = None so v3 envelopes for v0.13-style
        // rows don't ship a redundant one-element Vec.
        // chain_key is guaranteed non-empty: we only inserted into
        // buckets when either inline_chain or inline_context was
        // Some, so the constructed Vec has >= 1 frame.
        let inline_context =
            chain_key
                .last()
                .cloned()
                .unwrap_or(crate::instrument::InlineContext {
                    call_file: None,
                    call_line: 0,
                });
        let inline_chain = if chain_key.len() > 1 {
            Some(chain_key.clone())
        } else {
            None
        };
        out.push(PerContextVerdict {
            inline_context,
            inline_chain,
            conditions,
            status: DecisionStatus::NoWitness,
            // Always 0 since v0.46.5. Kept for programs that read it.
            proved_conditions: 0,
            gap_conditions: gap_count,
            dead_conditions: dead_count,
            row_ids,
        });
    }
    out
}

fn derive_br_table_audit(d: &DecisionRecord) -> Option<BrTableAudit> {
    // Collect (row_id, discriminant, firing_arm_idx) tuples for
    // every row that recorded a discriminant. Empty raw_brvals
    // means pre-v0.11.5 instrumentation; bail out so the outer
    // verdict carries `None` rather than a misleading
    // `not_applicable` derivation.
    let mut samples: Vec<(u32, u32, u32)> = Vec::new();
    for r in &d.rows {
        // The runner records one entry in raw_brvals per condition
        // that fired this row; for br_table decisions there's at
        // most one. The condition_index is the firing arm; the
        // value is the discriminant (= arm index for target arms,
        // actual integer for default arm).
        if let Some((&arm_idx, &val)) = r.raw_brvals.iter().next() {
            // Reinterpret as unsigned for bit-decomposition. The
            // i32 → u32 reinterpret is bit-equivalent and sound
            // for any wasm-emitted i32.
            let val_u32 = u32::from_ne_bytes(val.to_ne_bytes());
            samples.push((r.row_id, val_u32, arm_idx));
        }
    }
    if samples.is_empty() {
        return None;
    }

    // Bit width = position of highest set bit + 1 across all
    // observed discriminants, clamped to ≥ 1 so the verdict has at
    // least one bit to report on. 32-bit ceiling is the wasm
    // discriminant width; anything wider would be a different
    // wasm op.
    let max_val = samples.iter().map(|(_, v, _)| *v).max().unwrap_or(0);
    let bit_width: u32 = if max_val == 0 {
        1
    } else {
        let leading = max_val.leading_zeros();
        32u32.saturating_sub(leading)
    };

    let mut bits: Vec<BrTableBitVerdict> =
        Vec::with_capacity(usize::try_from(bit_width).unwrap_or(usize::MAX));
    for bit in 0..bit_width {
        let mask: u32 = 1u32 << bit;
        // Partition rows by this bit's value.
        let mut bit_set: Vec<&(u32, u32, u32)> = Vec::new();
        let mut bit_clear: Vec<&(u32, u32, u32)> = Vec::new();
        for sample in &samples {
            if sample.1 & mask != 0 {
                bit_set.push(sample);
            } else {
                bit_clear.push(sample);
            }
        }
        if bit_set.is_empty() || bit_clear.is_empty() {
            // Bit value never varied across the observed rows —
            // no proving pair is possible, but it's not a "gap"
            // in the test corpus either; this is a Dead bit.
            bits.push(BrTableBitVerdict {
                bit,
                status: BrTableBitStatus::Dead,
            });
            continue;
        }
        bits.push(BrTableBitVerdict {
            bit,
            status: BrTableBitStatus::Gap,
        });
    }

    Some(BrTableAudit {
        bit_width,
        bits,
        status: BrTableAuditStatus::Gap,
    })
}

/// Find a pair of rows that prove condition `target_idx` independently
/// affects the decision outcome under masking MC/DC.
///
/// v0.10.0 — the search algorithm itself lives in the
/// [`witness_mcdc_checker`] crate so safety-critical adopters can audit
/// the qualifiable kernel (~70 LoC, no I/O, no DWARF, no walrus) in
/// isolation. This wrapper bridges from `DecisionRow` (the run-record
/// shape) to `witness_mcdc_checker::Row` (the kernel shape).
///
/// Pair criterion:
/// 1. Both rows have `target_idx` evaluated.
/// 2. The two rows' values for `target_idx` differ.
/// 3. For every other index `i ≠ target_idx`, if `i` is present in BOTH
///    rows' evaluated maps, the values must agree (masking allows
///    indices present in only one row to be compatible by definition).
/// 4. Both rows have `outcome = Some(_)` and outcomes differ.
///
/// Returns the two row ids. Prefers pairs whose rows evaluate every condition.
fn find_independent_effect_pair(
    rows: &[DecisionRow],
    target_idx: u32,
    total_conditions: usize,
) -> Option<(u32, u32)> {
    let kernel_rows: Vec<witness_mcdc_checker::Row> = rows
        .iter()
        .map(|r| witness_mcdc_checker::Row {
            row_id: r.row_id,
            evaluated: r.evaluated.clone(),
            outcome: r.outcome,
        })
        .collect();
    witness_mcdc_checker::find_independent_effect_pair(&kernel_rows, target_idx, total_conditions)
        .map(|(a, b, _)| (a, b))
}

/// First line of every report with a condition that isn't verified. The rows for
/// its branch are there, but a compiler can merge conditions, and then the module
/// has fewer than the source.
pub const NOT_VERIFIED: &str = "NOT VERIFIED: witness shows which branches of your module the \
     tests took, measured on an instrumented copy. It can't tell whether every condition in the \
     source was shown. That has to be measured in the compiler, before it merges conditions.";

/// Label of every outcome that witness worked out from the branches taken. The compiler
/// often turns a comparison round, and then the derived outcome is wrong (#358).
pub const OUTCOME_DERIVED: &str = "result as witness derived it from the branches; it can be wrong";

/// `reason` of a condition whose branch has its pair of rows, and `status_reason` of a
/// decision where that's true for all of them.
pub const NOT_VERIFIED_REASON: &str = "not_verified";

impl ConditionVerdict {
    /// The branch of this condition has its pair of rows. Not a proof for the source.
    #[must_use]
    pub fn branch_seen(&self) -> bool {
        self.reason.as_deref() == Some(NOT_VERIFIED_REASON)
    }
}

impl DecisionVerdict {
    /// Every branch of this decision has its pair of rows, as far as witness can see.
    #[must_use]
    pub fn all_branches_seen(&self) -> bool {
        self.status_reason.as_deref() == Some(NOT_VERIFIED_REASON)
    }

    /// Reports v1 and v2 have no field for it, so this doesn't read `outcome_note`.
    fn outcomes_derived(&self) -> bool {
        outcomes_derived(&self.truth_table, self.unobserved_tail_conditions)
    }
}

/// Only a decision with an unobserved last operand has its outcomes from the return
/// value of the function. All others are derived from the branches.
fn outcomes_derived(rows: &[RowView], unobserved_tail_conditions: u32) -> bool {
    unobserved_tail_conditions == 0 && rows.iter().any(|r| r.outcome.is_some())
}

fn count_not_verified(decisions: &[DecisionVerdict]) -> usize {
    let conditions = decisions.iter().flat_map(|d| &d.conditions);
    conditions.filter(|c| c.branch_seen()).count()
}

/// #352 — `DecisionVerdict::status_reason` value for the unobserved-tail cap.
pub const UNOBSERVED_TAIL_REASON: &str = "unobserved_tail_conditions";
/// `status_reason` of a decision in a function of `TraceHealth::not_measured`.
pub const NOT_MEASURED_REASON: &str = "not_measured";

/// For the summary line, so that `1/1 full` doesn't pass for everything.
pub(crate) fn not_measured_part(health: &TraceHealth) -> String {
    match health.not_measured.len() {
        0 => String::new(),
        n => format!(" ({n} function(s) not measured)"),
    }
}

/// #352 — `ConditionVerdict::reason` value when a would-be proving pair has
/// a row whose decision outcome was not observed.
pub const OUTCOME_UNVERIFIED_REASON: &str = "outcome_unverified";

/// #352 (G1) — `Some("outcome_unverified")` when `target_idx` has a pair of
/// rows that differs on it (masking-compatible elsewhere) but at least one
/// of the pair has no observed outcome. The pair kernel rejects such rows;
/// this only explains why, so a reader does not mistake the gap for a
/// missing test. `None` when there is no such pair.
fn unverified_reason(rows: &[DecisionRow], target_idx: u32) -> Option<String> {
    for (ai, a) in rows.iter().enumerate() {
        let Some(&av) = a.evaluated.get(&target_idx) else {
            continue;
        };
        for b in rows.iter().skip(ai.saturating_add(1)) {
            let Some(&bv) = b.evaluated.get(&target_idx) else {
                continue;
            };
            if av == bv || (a.outcome.is_some() && b.outcome.is_some()) {
                continue;
            }
            let compatible = a
                .evaluated
                .iter()
                .filter(|(k, _)| **k != target_idx)
                .all(|(k, v)| b.evaluated.get(k).is_none_or(|bv2| bv2 == v));
            if compatible {
                return Some(OUTCOME_UNVERIFIED_REASON.to_string());
            }
        }
    }
    None
}

/// When no proving pair exists, recommend a row that would close the
/// missing pair by flipping the target condition's value relative to an
/// existing row.
fn recommend_gap_closure(rows: &[DecisionRow], target_idx: u32) -> Option<GapClosure> {
    // Prefer the row with the most evaluated conditions — gives the most
    // specific recommendation (more constraints → more useful for the
    // user/agent constructing the closing test). Ties broken by latest
    // row_id so deterministic regardless of input ordering.
    let anchor = rows
        .iter()
        .filter(|r| r.evaluated.contains_key(&target_idx) && r.outcome.is_some())
        .max_by_key(|r| (r.evaluated.len(), r.row_id))?;
    let anchor_value = *anchor.evaluated.get(&target_idx)?;
    let anchor_outcome = anchor.outcome?;

    // Recommend a row with target flipped, others identical.
    let mut recommended = anchor.evaluated.clone();
    recommended.insert(target_idx, !anchor_value);

    Some(GapClosure {
        paired_with_row: anchor.row_id,
        evaluated: recommended,
        outcome_must_differ_from: Some(anchor_outcome),
    })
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
    use crate::run_record::{BranchHit, DecisionRecord, DecisionRow, RunRecord, TraceHealth};

    // #179 / REQ-065 — a decision inlined from user code into a stdlib frame must
    // attribute to the OUTERMOST frame (the user's own file), not the innermost.
    // Chain data is the real gale switch-thin branch 9: lib.rs:256 → option.rs:682.
    #[test]
    fn attributes_decision_to_outermost_inline_frame() {
        use crate::instrument::InlineContext;
        let outer = InlineContext {
            call_file: Some("lib.rs".to_string()),
            call_line: 256,
        };
        let inner = InlineContext {
            call_file: Some("option.rs".to_string()),
            call_line: 682,
        };
        let d = DecisionVerdict {
            status_reason: None,
            outcome_note: None,
            unobserved_tail_conditions: 0,
            id: 9,
            // today's (wrong) attribution: the innermost leaf file.
            source_file: Some("option.rs".to_string()),
            source_line: Some(682),
            inline_context: Some(inner.clone()),
            // chain is outermost → innermost.
            inline_chain: Some(vec![outer, inner]),
            conditions: vec![],
            truth_table: vec![],
            status: DecisionStatus::NoWitness,
            br_table_audit: None,
            per_context: vec![],
        };
        // Outermost (v0.41 default) books the decision to the user's own file.
        assert_eq!(attribution_file(&d, Attribution::Outermost), "lib.rs");
        // Innermost preserves the pre-v0.41 leaf-frame behaviour.
        assert_eq!(attribution_file(&d, Attribution::Innermost), "option.rs");
        // With no chain, both fall back to source_file (nothing to attribute up).
        let d2 = DecisionVerdict {
            status_reason: None,
            outcome_note: None,
            unobserved_tail_conditions: 0,
            inline_chain: None,
            ..d.clone()
        };
        assert_eq!(attribution_file(&d2, Attribution::Outermost), "option.rs");
    }

    fn row(id: u32, evaluated: &[(u32, bool)], outcome: Option<bool>) -> DecisionRow {
        DecisionRow {
            row_id: id,
            evaluated: evaluated.iter().copied().collect(),
            outcome,
            raw_brvals: BTreeMap::new(),
            inline_context: None,
            inline_chain: None,
        }
    }

    /// Soundness audit (2026-06): a decision that was reached (has rows)
    /// but carries ZERO conditions must not count as shown — a
    /// vacuous decision counted in the "full MC/DC" numerator overstates
    /// coverage, the same failure class as the v0.33 br_table bug. It has
    /// nothing to prove, so it is `no_witness` without a reason.
    #[test]
    fn conditionless_reached_decision_shows_nothing() {
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: Some("x.rs".to_string()),
            source_line: Some(1),
            inline_context: None,
            condition_branch_ids: vec![],
            rows: vec![row(0, &[], Some(true))],
        };
        let report = McdcReport::from_record(&record_with_decision(d));
        let dec = report.decisions.first().expect("decision");
        assert!(
            !dec.all_branches_seen(),
            "a decision without conditions shows nothing, got {:?}",
            dec.status
        );
    }

    fn record_with_decision(d: DecisionRecord) -> RunRecord {
        RunRecord {
            schema_version: "3".to_string(),
            witness_version: "test".to_string(),
            module_path: "test.wasm".to_string(),
            invoked: vec![],
            branches: vec![],
            decisions: vec![d],
            trace_health: TraceHealth::default(),
            stubbed_imports: Vec::new(),
        }
    }

    #[test]
    fn leap_year_shows_every_branch_and_is_not_verified() {
        // Decision: (c1 && c2) || c3
        // Rows from verdicts/leap_year/TRUTH-TABLE.md (4 rows, full MC/DC).
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: Some("leap_year.rs".to_string()),
            source_line: Some(20),
            inline_context: None,
            condition_branch_ids: vec![100, 101, 102],
            rows: vec![
                row(0, &[(0, false), (2, false)], Some(false)),
                row(1, &[(0, true), (1, true)], Some(true)),
                row(2, &[(0, true), (1, false), (2, false)], Some(false)),
                row(3, &[(0, true), (1, false), (2, true)], Some(true)),
            ],
        };
        let report = McdcReport::from_record(&record_with_decision(d));
        assert_eq!(report.overall.decisions_total, 1);
        assert_eq!(report.overall.decisions_full_mcdc, 0);
        assert_eq!(report.overall.conditions_total, 3);
        assert_eq!(report.overall.conditions_proved, 0);
        assert_eq!(report.overall.conditions_gap, 3);
        let v = &report.decisions[0];
        assert!(v.all_branches_seen());
        for c in &v.conditions {
            assert!(c.branch_seen());
        }
    }

    #[test]
    fn range_overlap_shows_both_branches() {
        // Decision: c1 && c2 (range_overlap)
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: None,
            source_line: None,
            inline_context: None,
            condition_branch_ids: vec![10, 11],
            rows: vec![
                row(0, &[(0, true), (1, false)], Some(false)),
                row(1, &[(0, false)], Some(false)),
                row(2, &[(0, true), (1, true)], Some(true)),
            ],
        };
        let report = McdcReport::from_record(&record_with_decision(d));
        assert!(report.decisions[0].all_branches_seen());
        assert_eq!(report.overall.conditions_gap, 2);
    }

    #[test]
    fn incomplete_suite_emits_gap() {
        // leap_year minus row 3 (the c1=T, c2=F, c3=T row).
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: None,
            source_line: None,
            inline_context: None,
            condition_branch_ids: vec![100, 101, 102],
            rows: vec![
                row(0, &[(0, false), (2, false)], Some(false)),
                row(1, &[(0, true), (1, true)], Some(true)),
                row(2, &[(0, true), (1, false), (2, false)], Some(false)),
            ],
        };
        let report = McdcReport::from_record(&record_with_decision(d));
        assert_eq!(report.overall.conditions_gap, 3);
        let v = &report.decisions[0];
        let seen: Vec<bool> = v.conditions.iter().map(|c| c.branch_seen()).collect();
        assert_eq!(seen, [true, true, false]);
        assert!(!v.all_branches_seen());
        let c3 = v.conditions.iter().find(|c| c.index == 2).unwrap();
        assert!(matches!(c3.status, ConditionStatus::Gap));
        let gap = c3.gap_closure.as_ref().unwrap();
        // Anchor is row 2 (c3 evaluated, outcome observed). Recommend
        // c1=T, c2=F, c3=T (flipped from row 2).
        assert_eq!(gap.paired_with_row, 2);
        assert_eq!(gap.evaluated.get(&2), Some(&true));
    }

    #[test]
    fn unreached_decision_marked() {
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: None,
            source_line: None,
            inline_context: None,
            condition_branch_ids: vec![10, 11],
            rows: vec![],
        };
        let report = McdcReport::from_record(&record_with_decision(d));
        assert!(matches!(
            report.decisions[0].status,
            DecisionStatus::Unreached
        ));
        for c in &report.decisions[0].conditions {
            assert!(matches!(c.status, ConditionStatus::Dead));
        }
    }

    #[test]
    fn dead_condition_when_never_evaluated() {
        // Two rows, both short-circuit before reaching c3.
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: None,
            source_line: None,
            inline_context: None,
            condition_branch_ids: vec![100, 101, 102],
            rows: vec![
                row(0, &[(0, false), (2, false)], Some(false)),
                row(1, &[(0, false), (2, true)], Some(true)),
            ],
        };
        let report = McdcReport::from_record(&record_with_decision(d));
        let c1 = report.decisions[0]
            .conditions
            .iter()
            .find(|c| c.index == 1)
            .unwrap();
        assert!(matches!(c1.status, ConditionStatus::Dead));
    }

    #[test]
    fn br_table_audit_proves_each_observed_bit() {
        // v0.11.5 — drive a 4-arm br_table (3 explicit targets + 1
        // default) with discriminants 0, 1, 2, 7. The audit layer
        // should treat the discriminant as 3 bits wide (because 7
        // sets bit 2) and find independent-effect pairs for every
        // bit position:
        //   bit 0: rows {1, 7} (set) vs {0, 2} (clear). Pair: (1, 0)
        //          → arm 1 vs arm 0; differs.
        //   bit 1: rows {2, 7} (set) vs {0, 1} (clear). Pair: (2, 0)
        //          → arm 2 vs arm 0; differs.
        //   bit 2: rows {7} (set, default-arm) vs {0,1,2} (clear,
        //          target arms). Pair: (7-row, 0-row) — arm
        //          differs.
        // To exercise this, build a DecisionRecord by hand with
        // raw_brvals populated.
        let mut rows: Vec<DecisionRow> = Vec::new();
        for (row_id, discriminant) in [(0u32, 0i32), (1, 1), (2, 2), (3, 7)] {
            // condition_index for the firing arm: target arms map
            // 1:1 (arm 0 → cond 0, arm 1 → cond 1, arm 2 → cond 2);
            // default-arm rows hit cond 3 (the default arm's
            // position in condition_branch_ids).
            let cond_idx: u32 = if discriminant < 3 {
                u32::try_from(discriminant).unwrap()
            } else {
                3
            };
            let mut evaluated = BTreeMap::new();
            evaluated.insert(cond_idx, true);
            let mut raw_brvals = BTreeMap::new();
            raw_brvals.insert(cond_idx, discriminant);
            rows.push(DecisionRow {
                row_id,
                evaluated,
                outcome: None,
                raw_brvals,
                inline_context: None,
                inline_chain: None,
            });
        }
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: Some("switch.rs".to_string()),
            source_line: Some(10),
            inline_context: None,
            condition_branch_ids: vec![10, 11, 12, 13],
            rows,
        };
        // Manifest needs br_table-shape branch entries so the
        // analysis takes the br_table path.
        let mut record = record_with_decision(d);
        record.branches = (0..3)
            .map(|i| BranchHit {
                id: 10 + i,
                function_index: 0,
                function_name: None,
                function_display: None,
                kind: BranchKind::BrTableTarget,
                instr_index: 0,
                hits: 1,
            })
            .chain(std::iter::once(BranchHit {
                id: 13,
                function_index: 0,
                function_name: None,
                function_display: None,
                kind: BranchKind::BrTableDefault,
                instr_index: 0,
                hits: 1,
            }))
            .collect();
        let report = McdcReport::from_record(&record);
        let dec = report.decisions.first().expect("decision");
        let audit = dec.br_table_audit.as_ref().expect("br_table_audit present");
        assert_eq!(audit.bit_width, 3, "discriminant 7 sets bit 2");
        assert!(
            matches!(audit.status, BrTableAuditStatus::Gap),
            "nothing is verified: {audit:?}"
        );
        for bit in &audit.bits {
            assert!(
                matches!(bit.status, BrTableBitStatus::Gap),
                "bit {} isn't verified: {bit:?}",
                bit.bit
            );
        }
    }

    /// v0.33 (DEC-041) — soundness oracle. Both arms of a 2-way
    /// br_table are hit, but the rows carry NO `raw_brvals`, so the
    /// bit-level audit cannot run (None). The pre-v0.33 verdict marked
    /// each arm "proved" (hits>0) and the decision "full" when no arm
    /// was Dead — claiming full MC/DC with zero independent-effect
    /// evidence. The verdict must follow the audit: with no audit there
    /// is no pair, so the decision doesn't get the marker.
    #[test]
    fn br_table_all_arms_hit_without_audit_is_not_full_mcdc() {
        let mut rows: Vec<DecisionRow> = Vec::new();
        // Both arms taken, but raw_brvals empty → no bit-audit possible.
        for (row_id, cond_idx) in [(0u32, 0u32), (1, 1)] {
            let mut evaluated = BTreeMap::new();
            evaluated.insert(cond_idx, true);
            rows.push(DecisionRow {
                row_id,
                evaluated,
                outcome: None,
                raw_brvals: BTreeMap::new(),
                inline_context: None,
                inline_chain: None,
            });
        }
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: Some("switch.rs".to_string()),
            source_line: Some(10),
            inline_context: None,
            condition_branch_ids: vec![10, 11],
            rows,
        };
        let mut record = record_with_decision(d);
        record.branches = vec![
            BranchHit {
                id: 10,
                function_index: 0,
                function_name: None,
                function_display: None,
                kind: BranchKind::BrTableTarget,
                instr_index: 0,
                hits: 1,
            },
            BranchHit {
                id: 11,
                function_index: 0,
                function_name: None,
                function_display: None,
                kind: BranchKind::BrTableDefault,
                instr_index: 0,
                hits: 1,
            },
        ];
        let report = McdcReport::from_record(&record);
        let dec = report.decisions.first().expect("decision");
        assert!(
            dec.br_table_audit.is_none(),
            "no raw_brvals → audit should be None: {:?}",
            dec.br_table_audit
        );
        assert!(
            !dec.all_branches_seen(),
            "both arms hit but no bit-audit — must not be marked, got {:?}",
            dec.status
        );
    }

    #[test]
    fn br_table_audit_absent_when_pre_v0_11_5_run() {
        // Pre-v0.11.5 instrumentation produces rows with empty
        // raw_brvals; the audit layer should yield None (not a
        // misleading not_applicable verdict at the bit level).
        let mut rows: Vec<DecisionRow> = Vec::new();
        for row_id in 0u32..3 {
            let mut evaluated = BTreeMap::new();
            evaluated.insert(row_id, true);
            rows.push(DecisionRow {
                row_id,
                evaluated,
                outcome: None,
                raw_brvals: BTreeMap::new(),
                inline_context: None,
                inline_chain: None,
            });
        }
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: None,
            source_line: None,
            inline_context: None,
            condition_branch_ids: vec![10, 11, 12],
            rows,
        };
        let mut record = record_with_decision(d);
        record.branches = (0..3)
            .map(|i| BranchHit {
                id: 10 + i,
                function_index: 0,
                function_name: None,
                function_display: None,
                kind: if i < 2 {
                    BranchKind::BrTableTarget
                } else {
                    BranchKind::BrTableDefault
                },
                instr_index: 0,
                hits: 1,
            })
            .collect();
        let report = McdcReport::from_record(&record);
        let dec = report.decisions.first().expect("decision");
        assert!(
            dec.br_table_audit.is_none(),
            "no raw_brvals → audit absent (got {:?})",
            dec.br_table_audit
        );
    }

    #[test]
    fn per_context_verdict_skipped_when_no_inline_tags() {
        // v0.13.0 — pre-v0.13 run records have no inline_context
        // tags; the per_context drill-down should stay empty so the
        // headline carries the verdict alone.
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: Some("lib.rs".to_string()),
            source_line: Some(1),
            inline_context: None,
            condition_branch_ids: vec![10, 11],
            rows: vec![
                row(0, &[(0, true), (1, true)], Some(true)),
                row(1, &[(0, true), (1, false)], Some(false)),
                row(2, &[(0, false), (1, false)], Some(false)),
            ],
        };
        let report =
            McdcReport::from_record_with_schema(&record_with_decision(d), McdcSchemaVersion::V2);
        let dec = report.decisions.first().expect("decision");
        assert!(
            dec.per_context.is_empty(),
            "no inline tags → empty per_context: {:?}",
            dec.per_context
        );
    }

    #[test]
    fn per_context_verdict_skipped_when_all_rows_share_one_context() {
        // v0.13.0 — every row tagged the same context: per_context
        // would just repeat the headline. Skip rather than emit
        // redundant data.
        let ctx = crate::instrument::InlineContext {
            call_file: Some("validate.rs".to_string()),
            call_line: 5,
        };
        let mk_row = |id: u32, evaluated: &[(u32, bool)], outcome: Option<bool>| DecisionRow {
            row_id: id,
            evaluated: evaluated.iter().copied().collect(),
            outcome,
            raw_brvals: BTreeMap::new(),
            inline_context: Some(ctx.clone()),
            inline_chain: None,
        };
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: Some("lib.rs".to_string()),
            source_line: Some(1),
            inline_context: Some(ctx.clone()),
            condition_branch_ids: vec![10, 11],
            rows: vec![
                mk_row(0, &[(0, true), (1, true)], Some(true)),
                mk_row(1, &[(0, true), (1, false)], Some(false)),
                mk_row(2, &[(0, false), (1, false)], Some(false)),
            ],
        };
        let report =
            McdcReport::from_record_with_schema(&record_with_decision(d), McdcSchemaVersion::V2);
        let dec = report.decisions.first().expect("decision");
        assert!(
            dec.per_context.is_empty(),
            "single-context tagging → headline covers, per_context skipped: {:?}",
            dec.per_context
        );
    }

    #[test]
    fn per_context_verdict_splits_by_call_site() {
        // v0.13.0 load-bearing: rows tagged with two distinct
        // contexts produce two per_context entries. Each runs the
        // kernel against just its own rows.
        let ctx_a = crate::instrument::InlineContext {
            call_file: Some("validate.rs".to_string()),
            call_line: 5,
        };
        let ctx_b = crate::instrument::InlineContext {
            call_file: Some("validate.rs".to_string()),
            call_line: 10,
        };
        let mk_row = |id: u32,
                      evaluated: &[(u32, bool)],
                      outcome: Option<bool>,
                      ctx: &crate::instrument::InlineContext|
         -> DecisionRow {
            DecisionRow {
                row_id: id,
                evaluated: evaluated.iter().copied().collect(),
                outcome,
                raw_brvals: BTreeMap::new(),
                inline_context: Some(ctx.clone()),
                inline_chain: None,
            }
        };
        // Decision shape: `c0 && c1` (masking MC/DC, &&-style). When
        // c0 is false, c1 is short-circuited and absent from the
        // evaluated map.
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: Some("lib.rs".to_string()),
            source_line: Some(1),
            inline_context: None,
            condition_branch_ids: vec![10, 11],
            rows: vec![
                // ctx_a: 3 rows. Proves c0 (rows 0+2 differ on c0
                // and outcome) and c1 (rows 1+2 differ on c1 and
                // outcome with c0 fixed at T).
                mk_row(0, &[(0, false)], Some(false), &ctx_a),
                mk_row(1, &[(0, true), (1, false)], Some(false), &ctx_a),
                mk_row(2, &[(0, true), (1, true)], Some(true), &ctx_a),
                // ctx_b: 2 rows that prove c0 only (c1 absent in
                // row 3 → can't pair for c1).
                mk_row(3, &[(0, false)], Some(false), &ctx_b),
                mk_row(4, &[(0, true), (1, true)], Some(true), &ctx_b),
            ],
        };
        let report =
            McdcReport::from_record_with_schema(&record_with_decision(d), McdcSchemaVersion::V3);
        let dec = report.decisions.first().expect("decision");
        assert_eq!(
            dec.per_context.len(),
            2,
            "two distinct contexts → two per_context entries (got {:?})",
            dec.per_context
        );
        let ctx_a_view = dec
            .per_context
            .iter()
            .find(|p| p.inline_context.call_line == 5)
            .expect("ctx_a present");
        let ctx_b_view = dec
            .per_context
            .iter()
            .find(|p| p.inline_context.call_line == 10)
            .expect("ctx_b present");
        // ctx_a has rows 0, 1, 2 — a pair for both branches.
        assert_eq!(ctx_a_view.row_ids, vec![0, 1, 2]);
        assert!(
            ctx_a_view
                .conditions
                .iter()
                .all(ConditionVerdict::branch_seen),
            "ctx_a shows both branches: {:?}",
            ctx_a_view.conditions
        );
        assert_eq!(
            (ctx_a_view.proved_conditions, ctx_a_view.gap_conditions),
            (0, 2)
        );
        // ctx_b has rows 3, 4 — c0 proves, c1 has no pair (only one
        // row evaluates c1).
        assert_eq!(ctx_b_view.row_ids, vec![3, 4]);
        assert!(
            ctx_b_view.conditions[0].branch_seen() && !ctx_b_view.conditions[1].branch_seen(),
            "ctx_b shows only c0: {:?}",
            ctx_b_view.conditions
        );
    }

    #[test]
    fn v3_chain_propagates_from_decision_row_to_row_view_and_per_context() {
        // v0.14.1 — synthesize a Decision with rows tagged with
        // *both* a leaf inline_context AND a chain. Build the
        // McdcReport at v3 schema; assert chain shows up on
        // RowView.inline_chain and on PerContextVerdict.inline_chain.
        // Then re-build at v2 and assert chain is stripped.
        let frame_outer = crate::instrument::InlineContext {
            call_file: Some("audit.rs".to_string()),
            call_line: 5,
        };
        let frame_inner = crate::instrument::InlineContext {
            call_file: Some("validate.rs".to_string()),
            call_line: 10,
        };
        let frame_other = crate::instrument::InlineContext {
            call_file: Some("validate.rs".to_string()),
            call_line: 20,
        };
        let chain_a = vec![frame_outer.clone(), frame_inner.clone()];
        let chain_b = vec![frame_outer.clone(), frame_other.clone()];
        let mk_row = |id: u32,
                      evaluated: &[(u32, bool)],
                      outcome: Option<bool>,
                      ctx: &crate::instrument::InlineContext,
                      chain: &Vec<crate::instrument::InlineContext>|
         -> DecisionRow {
            DecisionRow {
                row_id: id,
                evaluated: evaluated.iter().copied().collect(),
                outcome,
                raw_brvals: BTreeMap::new(),
                inline_context: Some(ctx.clone()),
                inline_chain: Some(chain.clone()),
            }
        };
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: Some("lib.rs".to_string()),
            source_line: Some(1),
            inline_context: None,
            condition_branch_ids: vec![10, 11],
            rows: vec![
                // Two contexts. ctx_a (chain_a) gets 3 rows that
                // prove c0 + c1; ctx_b (chain_b) gets 2 rows that
                // prove c0 only.
                mk_row(0, &[(0, false)], Some(false), &frame_inner, &chain_a),
                mk_row(
                    1,
                    &[(0, true), (1, false)],
                    Some(false),
                    &frame_inner,
                    &chain_a,
                ),
                mk_row(
                    2,
                    &[(0, true), (1, true)],
                    Some(true),
                    &frame_inner,
                    &chain_a,
                ),
                mk_row(3, &[(0, false)], Some(false), &frame_other, &chain_b),
                mk_row(
                    4,
                    &[(0, true), (1, true)],
                    Some(true),
                    &frame_other,
                    &chain_b,
                ),
            ],
        };
        let record = record_with_decision(d);

        // v3: chain populated everywhere.
        let report_v3 = McdcReport::from_record_with_schema(&record, McdcSchemaVersion::V3);
        let dec = report_v3.decisions.first().expect("decision");
        assert_eq!(report_v3.schema, MCDC_SCHEMA_URL_V3);
        // RowView carries the chain from DecisionRow.
        let v3_chain_count = dec
            .truth_table
            .iter()
            .filter(|r| r.inline_chain.is_some())
            .count();
        assert_eq!(v3_chain_count, 5, "every row should carry a chain in v3");
        // PerContextVerdict carries the bucket's chain.
        assert_eq!(dec.per_context.len(), 2);
        for p in &dec.per_context {
            let chain = p
                .inline_chain
                .as_ref()
                .expect("v3 per_context entry should have inline_chain");
            assert_eq!(chain.len(), 2, "outer + inner = 2 frames");
            assert_eq!(chain.first(), Some(&frame_outer));
        }

        // v2: chain stripped from RowView + PerContextVerdict.
        let report_v2 = McdcReport::from_record_with_schema(&record, McdcSchemaVersion::V2);
        assert_eq!(report_v2.schema, MCDC_SCHEMA_URL_V2);
        let dec = report_v2.decisions.first().expect("decision");
        assert!(
            dec.truth_table.iter().all(|r| r.inline_chain.is_none()),
            "v2 should strip RowView.inline_chain"
        );
        for p in &dec.per_context {
            assert!(
                p.inline_chain.is_none(),
                "v2 should strip PerContextVerdict.inline_chain"
            );
        }
        // v2 still keeps the v2-introduced fields (inline_context, per_context).
        assert!(
            dec.truth_table.iter().any(|r| r.inline_context.is_some()),
            "v2 keeps RowView.inline_context"
        );
        assert_eq!(dec.per_context.len(), 2);
    }

    #[test]
    fn per_context_buckets_by_full_chain_not_just_leaf() {
        // v0.16.0 — two rows with identical leaf inline_context but
        // distinct inline_chains (different outer frames) must
        // produce two per_context buckets, not one. Pre-v0.16
        // bucketing keyed on leaf only would have collapsed them.
        let leaf = crate::instrument::InlineContext {
            call_file: Some("predicate.rs".to_string()),
            call_line: 42,
        };
        let outer_a = crate::instrument::InlineContext {
            call_file: Some("validate.rs".to_string()),
            call_line: 5,
        };
        let outer_b = crate::instrument::InlineContext {
            call_file: Some("validate.rs".to_string()),
            call_line: 10,
        };
        let chain_a = vec![outer_a.clone(), leaf.clone()];
        let chain_b = vec![outer_b.clone(), leaf.clone()];
        let mk_row = |id: u32,
                      evaluated: &[(u32, bool)],
                      outcome: Option<bool>,
                      chain: &Vec<crate::instrument::InlineContext>|
         -> DecisionRow {
            DecisionRow {
                row_id: id,
                evaluated: evaluated.iter().copied().collect(),
                outcome,
                raw_brvals: BTreeMap::new(),
                inline_context: Some(leaf.clone()),
                inline_chain: Some(chain.clone()),
            }
        };
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: Some("predicate.rs".to_string()),
            source_line: Some(42),
            inline_context: None,
            condition_branch_ids: vec![100, 101],
            rows: vec![
                // chain_a rows — both prove c0 + c1 under masking.
                mk_row(0, &[(0, false)], Some(false), &chain_a),
                mk_row(1, &[(0, true), (1, false)], Some(false), &chain_a),
                mk_row(2, &[(0, true), (1, true)], Some(true), &chain_a),
                // chain_b rows — only 2 rows, c1 has no proving pair.
                mk_row(3, &[(0, false)], Some(false), &chain_b),
                mk_row(4, &[(0, true), (1, true)], Some(true), &chain_b),
            ],
        };
        let report =
            McdcReport::from_record_with_schema(&record_with_decision(d), McdcSchemaVersion::V3);
        let dec = report.decisions.first().expect("decision");
        assert_eq!(
            dec.per_context.len(),
            2,
            "rows with same leaf but different chains → 2 buckets (got {:?})",
            dec.per_context
        );
        // Both buckets have the same leaf inline_context.
        for p in &dec.per_context {
            assert_eq!(p.inline_context.call_line, leaf.call_line);
        }
        // Buckets differ in their inline_chain's outer frame.
        let chains: Vec<Option<u32>> = dec
            .per_context
            .iter()
            .map(|p| {
                p.inline_chain
                    .as_ref()
                    .and_then(|c| c.first())
                    .map(|f| f.call_line)
            })
            .collect();
        // BTreeMap sort order: outer_a (call_line 5) < outer_b (call_line 10)
        assert_eq!(chains, vec![Some(5), Some(10)]);
    }

    #[test]
    fn text_format_smoke() {
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 7,
            source_file: Some("x.rs".to_string()),
            source_line: Some(99),
            inline_context: None,
            condition_branch_ids: vec![1, 2],
            rows: vec![
                row(0, &[(0, true), (1, true)], Some(true)),
                row(1, &[(0, false)], Some(false)),
                row(2, &[(0, true), (1, false)], Some(false)),
            ],
        };
        let report = McdcReport::from_record(&record_with_decision(d));
        let text = report.to_text();
        assert!(text.contains("decision #7"));
        assert!(text.contains("x.rs:99"));
        assert!(text.contains("truth table"));
    }

    // #352 (G2) — with an unobserved trailing operand, that is the reason of
    // the decision, however complete its pairs are. v1/v2 envelopes drop the new fields.
    #[test]
    fn an_unobserved_tail_is_the_reason_of_the_decision() {
        let mk = |tail: u32| DecisionRecord {
            unobserved_tail_conditions: tail,
            id: 0,
            source_file: None,
            source_line: None,
            inline_context: None,
            condition_branch_ids: vec![1, 2],
            rows: vec![
                row(0, &[(0, true), (1, true)], Some(true)),
                row(1, &[(0, false)], Some(false)),
                row(2, &[(0, true), (1, false)], Some(false)),
            ],
        };
        let free = McdcReport::from_record(&record_with_decision(mk(0)));
        assert!(free.decisions[0].all_branches_seen());

        let capped = McdcReport::from_record(&record_with_decision(mk(1)));
        assert!(!capped.decisions[0].all_branches_seen());
        assert_eq!(
            capped.decisions[0].status_reason.as_deref(),
            Some(UNOBSERVED_TAIL_REASON)
        );
        assert_eq!(capped.overall.decisions_full_mcdc, 0);
        assert!(capped.to_text().contains(UNOBSERVED_TAIL_REASON));

        let v2 = McdcReport::from_record_with_schema(
            &record_with_decision(mk(1)),
            McdcSchemaVersion::V2,
        );
        assert!(matches!(v2.decisions[0].status, DecisionStatus::NoWitness));
        assert!(v2.not_verified.is_none());
        let v2 = v2.decisions[0].conditions.iter();
        assert!(v2.clone().all(|c| c.reason.is_none()));
    }

    // #352 (G1) — a pair whose rows lack an observed outcome never proves a
    // condition; the report says why.
    #[test]
    fn pair_without_observed_outcome_is_outcome_unverified() {
        let d = DecisionRecord {
            unobserved_tail_conditions: 0,
            id: 0,
            source_file: None,
            source_line: None,
            inline_context: None,
            condition_branch_ids: vec![1],
            rows: vec![
                row(0, &[(0, true)], None),
                row(1, &[(0, false)], Some(true)),
            ],
        };
        let report = McdcReport::from_record(&record_with_decision(d));
        let c = &report.decisions[0].conditions[0];
        assert!(matches!(c.status, ConditionStatus::Gap));
        assert_eq!(c.reason.as_deref(), Some(OUTCOME_UNVERIFIED_REASON));
        assert!(!report.decisions[0].all_branches_seen());
    }
}
