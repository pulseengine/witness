//! REQ-079 — does a result say anything about the tests?
//!
//! One rule for every command that hands a result on (`report`, `all`,
//! `predicate`, `attest`, `recheck`): a run that was cut off is never accepted,
//! and a run without anything to measure only when the caller says so.

use crate::mcdc_report::{DecisionVerdict, McdcReport};
use crate::predicate::{
    MCDC_PREDICATE_TYPE, MCDC_PREDICATE_TYPE_V2, MCDC_PREDICATE_TYPE_V3, PREDICATE_TYPE, Statement,
};
use crate::report::Report;

/// Why a result must not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// Part of the recording is missing.
    Incomplete(String),
    /// Nothing was measured.
    Empty(String),
    /// The predicate body does not have the shape its type promises.
    Unreadable(String),
    /// It says "proved" or "full", as versions up to v0.46.4 did.
    Claims(String),
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Incomplete(m) | Self::Empty(m) | Self::Unreadable(m) | Self::Claims(m)) = self;
        f.write_str(m)
    }
}

const WHY_EMPTY: &str = "Compilers can turn decisions into arithmetic without branches (rustc 1.99 \
     and later do). If this module really has none, pass --allow-empty.";

/// Why a report without branches says nothing.
pub(crate) fn no_branches() -> String {
    format!("nothing was measured: no branches found. {WHY_EMPTY}")
}

/// Why this MC/DC report says nothing; `None` when a decision was executed.
/// `total` is the number of decisions without the jump tables.
pub(crate) fn no_decisions(total: u32, decisions: &[DecisionVerdict]) -> Option<String> {
    if total == 0 {
        let tables = match decisions.len() {
            0 => String::new(),
            n => format!(" The report lists only jump tables ({n}); MC/DC does not apply to them."),
        };
        return Some(format!(
            "nothing was measured: no decisions found.{tables} {WHY_EMPTY}"
        ));
    }
    decisions
        .iter()
        .all(|d| d.truth_table.iter().all(|r| r.evaluated.is_empty()) || d.br_table_audit.is_some())
        .then(|| {
            format!(
                "nothing was measured: none of the {total} decision(s) was recorded in this run."
            )
        })
}

/// Check a branch report (`text`, `json`, the coverage predicate).
pub fn check_branches(r: &Report, allow_empty: bool) -> Result<(), Problem> {
    if let Some(m) = &r.incomplete {
        return Err(Problem::Incomplete(m.clone()));
    }
    // The count as well: a report written by an older witness has only that.
    let empty = (r.total_branches == 0).then(no_branches);
    match r.nothing_measured.clone().or(empty) {
        Some(m) if !allow_empty => Err(Problem::Empty(m)),
        _ => Ok(()),
    }
}

/// Check an MC/DC report.
pub fn check_mcdc(r: &McdcReport, allow_empty: bool) -> Result<(), Problem> {
    // `trace_health` as well: a report written by an older witness has only that.
    let health = &r.trace_health;
    let why = r.incomplete.clone().or_else(|| health.incomplete());
    if let Some(m) = why.or_else(|| health.old_rows()) {
        return Err(Problem::Incomplete(m));
    }
    match no_decisions(r.overall.decisions_total, &r.decisions) {
        Some(m) if !allow_empty => Err(Problem::Empty(m)),
        _ => Ok(()),
    }
}

/// Check the result inside an in-toto statement. A predicate type that is not
/// witness's own is not judged.
pub fn check_statement(s: &Statement, allow_empty: bool) -> Result<(), Problem> {
    let unreadable = |e: crate::Error| {
        Problem::Unreadable(format!("the predicate is not a {}: {e}", s.predicate_type))
    };
    match s.predicate_type.as_str() {
        PREDICATE_TYPE => {
            let p = s.coverage_predicate().map_err(unreadable)?;
            check_branches(&p.coverage, allow_empty)
        }
        MCDC_PREDICATE_TYPE | MCDC_PREDICATE_TYPE_V2 | MCDC_PREDICATE_TYPE_V3 => {
            let p = s.mcdc_predicate().map_err(unreadable)?;
            check_mcdc(&p.report, allow_empty)?;
            // The counters as they are in the file: reading it turns the words into gaps.
            let o = &p.report.overall;
            if o.conditions_proved > 0 || o.decisions_full_mcdc > 0 {
                return Err(Problem::Claims(format!(
                    "it was made by witness {} and counts {} condition(s) as proved and {} \
                     decision(s) as full MC/DC, which is not verified. Make it again with this \
                     version.",
                    p.report.witness_version, o.conditions_proved, o.decisions_full_mcdc
                )));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
