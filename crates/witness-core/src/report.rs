//! Coverage report generation from raw run data.
//!
//! # v0.1 output
//!
//! Per-function branch-coverage summary:
//!   - total branches
//!   - covered branches (hit count > 0)
//!   - coverage ratio
//!   - list of uncovered branches with function + instruction index
//!
//! Deterministic: identical `RunRecord` input produces identical output.
//! BTreeMap keyed by `function_index` and an explicit sort on uncovered
//! branches keep HashMap iteration order from leaking into output.

use crate::Result;
use crate::instrument::BranchKind;
use crate::run_record::{BranchHit, RunRecord};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Report {
    /// REQ-079 — set, and first in every format, when part of the run is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<String>,
    /// REQ-079 — set when the report says nothing about the tests: why not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nothing_measured: Option<String>,
    /// Set when some functions have branches that are not counted here, or
    /// decisions without a result: which ones and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_measured: Option<String>,
    pub schema_version: String,
    pub witness_version: String,
    pub module: String,
    pub total_branches: u32,
    pub covered_branches: u32,
    pub per_function: Vec<FunctionReport>,
    pub uncovered: Vec<UncoveredBranch>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FunctionReport {
    pub function_index: u32,
    pub function_name: Option<String>,
    pub total: u32,
    pub covered: u32,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct UncoveredBranch {
    pub branch_id: u32,
    pub function_index: u32,
    pub function_name: Option<String>,
    pub instr_index: u32,
    pub kind: BranchKind,
}

impl Report {
    pub fn coverage_ratio(&self) -> f64 {
        if self.total_branches == 0 {
            1.0
        } else {
            f64::from(self.covered_branches) / f64::from(self.total_branches)
        }
    }

    pub fn from_record(record: &RunRecord) -> Self {
        let total = u32::try_from(record.branches.len()).unwrap_or(u32::MAX);
        let covered = u32::try_from(record.branches.iter().filter(|b| b.hits > 0).count())
            .unwrap_or(u32::MAX);

        let mut per_fn: BTreeMap<u32, (Option<String>, u32, u32)> = BTreeMap::new();
        for b in &record.branches {
            let entry = per_fn
                .entry(b.function_index)
                .or_insert_with(|| (b.display_name().map(str::to_string), 0, 0));
            // SAFETY-REVIEW: total branches per function is bounded by the
            // manifest entry count, which fits in u32 by construction.
            entry.1 = entry.1.saturating_add(1);
            if b.hits > 0 {
                entry.2 = entry.2.saturating_add(1);
            }
        }
        let per_function = per_fn
            .into_iter()
            .map(|(idx, (name, total, covered))| FunctionReport {
                function_index: idx,
                function_name: name,
                total,
                covered,
            })
            .collect();

        let mut uncovered: Vec<UncoveredBranch> = record
            .branches
            .iter()
            .filter(|b: &&BranchHit| b.hits == 0)
            .map(|b: &BranchHit| UncoveredBranch {
                branch_id: b.id,
                function_index: b.function_index,
                // v0.31 — surface the demangled display name (DEC-038).
                function_name: b.display_name().map(str::to_string),
                instr_index: b.instr_index,
                kind: b.kind,
            })
            .collect();
        uncovered.sort_by_key(|u| (u.function_index, u.instr_index, u.branch_id));

        Report {
            incomplete: record.trace_health.incomplete(),
            not_measured: record.trace_health.not_measured_line(),
            nothing_measured: if record.branches.is_empty() {
                Some(crate::measured::no_branches())
            } else {
                record.nothing_called()
            },
            schema_version: record.schema_version.clone(),
            witness_version: env!("CARGO_PKG_VERSION").to_string(),
            module: record.module_path.clone(),
            total_branches: total,
            covered_branches: covered,
            per_function,
            uncovered,
        }
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for why in [&self.incomplete, &self.not_measured, &self.nothing_measured]
            .into_iter()
            .flatten()
        {
            out.push_str(&format!("{why}\n"));
        }
        out.push_str(&format!("module: {}\n", self.module));
        // #177: the default output is branches-*reached* (≥1 hit), NOT MC/DC and
        // NOT both-outcome branch coverage. Labelling it `coverage:` led a user to
        // nearly publish a false DO-178C claim (30.6% reached vs 3/22 full MC/DC).
        // Name it for what it is and point at the MC/DC verdict.
        if self.nothing_measured.is_some() || self.total_branches == 0 {
            return out;
        }
        out.push_str(&format!(
            "branches reached: {}/{} ({:.1}%) — reached at least once, NOT MC/DC. \
             Run `--format mcdc-rollup` for the MC/DC verdict.\n",
            self.covered_branches,
            self.total_branches,
            self.coverage_ratio() * 100.0,
        ));
        if !self.per_function.is_empty() {
            out.push_str("\nper function:\n");
            for f in &self.per_function {
                let name = f.function_name.as_deref().unwrap_or("(anon)");
                let ratio = if f.total == 0 {
                    1.0
                } else {
                    f64::from(f.covered) / f64::from(f.total)
                };
                out.push_str(&format!(
                    "  fn {} ({}): {}/{} ({:.1}%)\n",
                    f.function_index,
                    name,
                    f.covered,
                    f.total,
                    ratio * 100.0,
                ));
            }
        }
        if !self.uncovered.is_empty() {
            // #177: "uncovered" over-claims — these are branches never *reached*,
            // which says nothing about both-outcome or MC/DC coverage of the ones
            // that were.
            out.push_str(&format!(
                "\nbranches never reached ({}):\n",
                self.uncovered.len()
            ));
            for b in &self.uncovered {
                let name = b.function_name.as_deref().unwrap_or("(anon)");
                out.push_str(&format!(
                    "  fn {} ({}) instr +{} [{:?}] id={}\n",
                    b.function_index, name, b.instr_index, b.kind, b.branch_id,
                ));
            }
        }
        // #177: a footer so the MC/DC verdict is never more than one line away —
        // the tool is `witness-mcdc`; its default output must not be mistaken for
        // the MC/DC result.
        out.push_str(
            "\nnote: branches-reached is not MC/DC. `witness report --format mcdc` shows the truth \
             table of each decision and its gaps, `--format mcdc-rollup` the gaps per file.\n",
        );
        out
    }
}

pub fn from_run_file(path: &Path) -> Result<Report> {
    let record = RunRecord::load(path)?;
    Ok(Report::from_record(&record))
}

#[cfg(test)]
// SAFETY-REVIEW: tests use `.unwrap()` / indexing intentionally; panic on
// failure is the desired test-signal behaviour.
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::*;
    use crate::run_record::BranchHit;

    fn hit(id: u32, hits: u64, kind: BranchKind, fn_idx: u32, fn_name: &str) -> BranchHit {
        BranchHit {
            id,
            function_index: fn_idx,
            function_name: Some(fn_name.to_string()),
            function_display: None,
            kind,
            instr_index: id,
            hits,
        }
    }

    fn sample_record() -> RunRecord {
        RunRecord {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_path: "sample.wasm".to_string(),
            invoked: vec!["f".to_string()],
            branches: vec![
                hit(0, 1, BranchKind::IfThen, 0, "f"),
                hit(1, 0, BranchKind::IfElse, 0, "f"),
                hit(2, 3, BranchKind::BrIf, 1, "g"),
                hit(3, 0, BranchKind::BrTableDefault, 1, "g"),
            ],
            decisions: vec![],
            trace_health: Default::default(),
            stubbed_imports: Vec::new(),
        }
    }

    #[test]
    fn aggregates_per_function() {
        let record = sample_record();
        let report = Report::from_record(&record);
        assert_eq!(report.total_branches, 4);
        assert_eq!(report.covered_branches, 2);
        assert_eq!(report.per_function.len(), 2);
        assert_eq!(report.per_function[0].function_index, 0);
        assert_eq!(report.per_function[0].total, 2);
        assert_eq!(report.per_function[0].covered, 1);
        assert_eq!(report.per_function[1].function_index, 1);
        assert_eq!(report.per_function[1].total, 2);
        assert_eq!(report.per_function[1].covered, 1);
    }

    #[test]
    fn lists_uncovered_deterministically() {
        let report = Report::from_record(&sample_record());
        assert_eq!(report.uncovered.len(), 2);
        assert_eq!(report.uncovered[0].branch_id, 1);
        assert_eq!(report.uncovered[1].branch_id, 3);
    }

    #[test]
    fn coverage_ratio_handles_empty_module() {
        let empty = RunRecord {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_path: "empty.wasm".to_string(),
            invoked: vec![],
            branches: vec![],
            decisions: vec![],
            trace_health: Default::default(),
            stubbed_imports: Vec::new(),
        };
        let report = Report::from_record(&empty);
        assert_eq!(report.total_branches, 0);
        assert!((report.coverage_ratio() - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn text_format_contains_headline_ratio() {
        let report = Report::from_record(&sample_record());
        let text = report.to_text();
        // #177: honest label — branches-reached, not "coverage"/MC-DC.
        assert!(text.contains("branches reached: 2/4"));
        assert!(text.contains("NOT MC/DC"));
        assert!(text.contains("branches never reached (2)"));
        // the default output must never present itself as a bare "coverage:" verdict.
        assert!(!text.contains("\ncoverage: "));
        // and the MC/DC verdict is always one line away.
        assert!(text.contains("--format mcdc-rollup"));
    }
}
