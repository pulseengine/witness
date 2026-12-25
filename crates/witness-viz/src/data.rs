use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Shown wherever a condition isn't verified. The same text as in `witness report`.
pub const NOT_VERIFIED: &str = "NOT VERIFIED: witness shows which branches of your module the \
     tests took, measured on an instrumented copy. It can't tell whether every condition in the \
     source was shown. That has to be measured in the compiler, before it merges conditions.";

/// Label of every outcome that witness worked out from the branches (#358).
pub const OUTCOME_DERIVED: &str = "result as witness derived it from the branches; it can be wrong";

/// Label of the outcomes of a decision whose last operand has no branch.
pub const OUTCOME_RETURNED: &str = "the last operand has no branch, so witness never sees it; a \
     result shown here is the function's return value and can be wrong for a small array or struct";

/// `reason` of a condition whose branch the tests took both ways.
pub const NOT_VERIFIED_REASON: &str = "not_verified";

/// Shown in place of a suggested row, see [`DecisionReport::no_result_for`].
pub const NO_ADVICE: &str = "witness doesn't know the result of the decision in any row that has \
     this branch. So it can't say which row is missing, and another test usually doesn't change \
     that.";

/// A report as it is shown. Reports up to v0.46.4 say "proved" and "full"; reading one turns
/// that into a gap with a reason, so no page and no answer can repeat it.
#[derive(Deserialize, Serialize, Clone)]
#[serde(from = "FileReport")]
pub struct McdcReport {
    /// [`NOT_VERIFIED`], if a condition here has that reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_verified: Option<String>,
    pub schema: String,
    pub witness_version: String,
    pub module: String,
    pub overall: Overall,
    pub decisions: Vec<DecisionReport>,
    #[serde(default)]
    pub trace_health: Option<TraceHealth>,
}

/// The report as it is in the file.
#[derive(Deserialize)]
struct FileReport {
    schema: String,
    witness_version: String,
    module: String,
    overall: Overall,
    decisions: Vec<DecisionReport>,
    #[serde(default)]
    trace_health: Option<TraceHealth>,
}

impl From<FileReport> for McdcReport {
    fn from(file: FileReport) -> Self {
        let mut overall = file.overall;
        overall.conditions_gap = overall
            .conditions_gap
            .saturating_add(overall.conditions_proved);
        overall.conditions_proved = 0;
        overall.decisions_full_mcdc = 0;
        let mut decisions = file.decisions;
        let v3 = !(file.schema.ends_with("/v1") || file.schema.ends_with("/v2"));
        for d in &mut decisions {
            if d.status != "unreached" {
                d.status = "no_witness".to_string();
            }
            // Without the field this can't be told, so then every outcome counts as derived.
            let known = d.truth_table.iter().any(|r| r.outcome.is_some());
            d.outcome_note = match (d.unobserved_tail_conditions, known) {
                (0, false) => None,
                (0, true) => Some(OUTCOME_DERIVED.to_string()),
                _ => Some(OUTCOME_RETURNED.to_string()),
            };
            for c in &mut d.conditions {
                // v1 and v2 have no field for the reason. There a gap without a suggested row
                // is not verified, if witness knows a result for its branch or if the decision
                // is a jump table, whose rows never have a result.
                if c.status == "gap" && !v3 && c.gap_closure.is_none() {
                    let key = c.index.to_string();
                    let mut rows = d.truth_table.iter();
                    if d.br_table_audit.is_some()
                        || rows.any(|r| r.outcome.is_some() && r.evaluated.contains_key(&key))
                    {
                        c.reason = Some(NOT_VERIFIED_REASON.to_string());
                    }
                }
                // A word nobody knows is a gap as well.
                if c.status == "gap" || c.status == "dead" {
                    continue;
                }
                if c.status == "proved" {
                    c.reason = Some(NOT_VERIFIED_REASON.to_string());
                }
                c.status = "gap".to_string();
            }
        }
        let mut report = Self {
            not_verified: None,
            schema: file.schema,
            witness_version: file.witness_version,
            module: file.module,
            overall,
            decisions,
            trace_health: file.trace_health,
        };
        report.not_verified =
            (report.conditions_not_verified() > 0).then(|| NOT_VERIFIED.to_string());
        report
    }
}

impl McdcReport {
    /// How many of the gaps have the reason `not_verified`.
    #[must_use]
    pub fn conditions_not_verified(&self) -> u32 {
        let conditions = self.decisions.iter().flat_map(|d| &d.conditions);
        u32::try_from(conditions.filter(|c| c.not_verified()).count()).unwrap_or(u32::MAX)
    }
}

#[derive(Deserialize, Serialize, Clone, Copy)]
pub struct Overall {
    pub decisions_total: u32,
    pub decisions_full_mcdc: u32,
    pub conditions_total: u32,
    pub conditions_proved: u32,
    pub conditions_gap: u32,
    pub conditions_dead: u32,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct DecisionReport {
    pub id: u32,
    /// Absent in the file for a decision without debug information.
    #[serde(default = "no_source_file")]
    pub source_file: String,
    #[serde(default)]
    pub source_line: u32,
    pub conditions: Vec<ConditionReport>,
    pub truth_table: Vec<TruthRow>,
    pub status: String,
    /// Conditions without a branch. Then the outcomes are the function's return value.
    #[serde(default)]
    pub unobserved_tail_conditions: u32,
    /// [`OUTCOME_DERIVED`] or [`OUTCOME_RETURNED`]: where the outcomes in `truth_table` come from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_note: Option<String>,
    /// Only a jump table has it. Only read, to tell the gaps of v1 and v2 apart.
    #[serde(default, skip_serializing)]
    br_table_audit: Option<serde::de::IgnoredAny>,
}

impl DecisionReport {
    /// There are rows with this branch, and witness knows the result of none of them. Then no
    /// row can be suggested; `witness report` suggests none either.
    #[must_use]
    pub fn no_result_for(&self, condition: &ConditionReport) -> bool {
        let key = condition.index.to_string();
        let mut rows = self
            .truth_table
            .iter()
            .filter(|r| r.evaluated.contains_key(&key));
        let mut known = rows.clone();
        rows.next().is_some() && known.all(|r| r.outcome.is_none())
    }
}

#[derive(Deserialize, Serialize, Clone)]
pub struct ConditionReport {
    pub index: u32,
    pub branch_id: u32,
    /// `gap` or `dead`.
    pub status: String,
    /// Why it is a gap, if the report says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// A row the report suggests. Only read, to tell the gaps of v1 and v2 apart.
    #[serde(default, skip_serializing)]
    gap_closure: Option<serde::de::IgnoredAny>,
}

fn no_source_file() -> String {
    "(no source-file)".to_string()
}

impl ConditionReport {
    #[must_use]
    pub fn not_verified(&self) -> bool {
        self.reason.as_deref() == Some(NOT_VERIFIED_REASON)
    }

    /// The word a person reads.
    #[must_use]
    pub fn label(&self) -> &str {
        if self.not_verified() {
            "not verified"
        } else {
            &self.status
        }
    }
}

#[derive(Deserialize, Serialize, Clone)]
pub struct TruthRow {
    pub row_id: u32,
    pub evaluated: BTreeMap<String, bool>,
    /// `None`: the decision ran, but its result was not observed.
    #[serde(default)]
    pub outcome: Option<bool>,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct TraceHealth {
    pub overflow: bool,
    pub rows: u32,
    /// v0.10.0 — renamed from `ambiguous_rows` upstream. Accept both
    /// names on deserialise so v0.9.x reports keep loading; emit with
    /// the new name.
    #[serde(alias = "ambiguous_rows")]
    pub trace_parser_active: bool,
}

pub struct VerdictBundle {
    pub name: String,
    pub report: McdcReport,
}

pub fn load_verdicts(reports_dir: &std::path::Path) -> anyhow::Result<Vec<VerdictBundle>> {
    Ok(load_all(reports_dir)?.0)
}

/// The names of the reports that are there and can't be read. Every overview has to say so.
pub fn not_readable(reports_dir: &std::path::Path) -> Vec<String> {
    load_all(reports_dir).map_or_else(|_| Vec::new(), |(_, names)| names)
}

fn load_all(reports_dir: &std::path::Path) -> anyhow::Result<(Vec<VerdictBundle>, Vec<String>)> {
    let mut out = Vec::new();
    let mut not_readable = Vec::new();
    if !reports_dir.is_dir() {
        return Ok((out, not_readable));
    }
    let mut entries: Vec<_> = std::fs::read_dir(reports_dir)?
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let report_path = entry.path().join("report.json");
        if !report_path.is_file() {
            continue;
        }
        let bytes = std::fs::read(&report_path)?;
        let report: McdcReport = match serde_json::from_slice(&bytes) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("warning: {} is not shown: {e}", report_path.display());
                not_readable.push(entry.file_name().to_string_lossy().into_owned());
                continue;
            }
        };
        out.push(VerdictBundle {
            name: entry.file_name().to_string_lossy().into_owned(),
            report,
        });
    }
    Ok((out, not_readable))
}

/// Load a report set from a path that is *either* a verdict-evidence
/// directory (one subdir per verdict, each with `report.json`) *or* a
/// single `report.json` file. Used by `witness viz-pr-comment` where
/// `--base` / `--head` may point at either shape. A single file
/// becomes a one-element `Vec` whose verdict name is the file's parent
/// directory name (or the file stem if there's no meaningful parent).
pub fn load_report_set(path: &std::path::Path) -> anyhow::Result<Vec<VerdictBundle>> {
    if path.is_dir() {
        return load_verdicts(path);
    }
    if path.is_file() {
        let bytes = std::fs::read(path)?;
        let report: McdcReport = serde_json::from_slice(&bytes)
            .map_err(|e| anyhow::anyhow!("parsing {}: {e}", path.display()))?;
        // Name: prefer the parent dir name (verdict-evidence layout puts
        // report.json under <verdict>/), else the file stem.
        let name = path
            .parent()
            .and_then(|p| p.file_name())
            .filter(|n| *n != "." && !n.is_empty())
            .or_else(|| path.file_stem())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "report".to_string());
        return Ok(vec![VerdictBundle { name, report }]);
    }
    anyhow::bail!("{} is neither a directory nor a file", path.display())
}

pub fn find_verdict(
    reports_dir: &std::path::Path,
    name: &str,
) -> anyhow::Result<Option<VerdictBundle>> {
    let safe = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.');
    if !safe {
        return Ok(None);
    }
    let dir = reports_dir.join(name);
    if !dir.is_dir() {
        return Ok(None);
    }
    let report_path = dir.join("report.json");
    if !report_path.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(&report_path)?;
    let report: McdcReport = serde_json::from_slice(&bytes)
        .map_err(|e| anyhow::anyhow!("the report of {name} can't be read: {e}"))?;
    Ok(Some(VerdictBundle {
        name: name.to_string(),
        report,
    }))
}

/// Branches per-verdict — read manifest.json if present, fall back to the
/// number of unique condition branch_ids in the report.
pub fn branch_count(reports_dir: &std::path::Path, verdict: &VerdictBundle) -> u32 {
    if let Some(n) = manifest_branch_count(reports_dir, &verdict.name) {
        return n;
    }
    // Fallback: count unique branch_ids.
    let mut ids = std::collections::BTreeSet::new();
    for d in &verdict.report.decisions {
        for c in &d.conditions {
            ids.insert(c.branch_id);
        }
    }
    u32::try_from(ids.len()).unwrap_or(0)
}

fn manifest_branch_count(reports_dir: &std::path::Path, name: &str) -> Option<u32> {
    let manifest = reports_dir.join(name).join("manifest.json");
    let bytes = std::fs::read(&manifest).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let branches = value.get("branches")?.as_array()?;
    u32::try_from(branches.len()).ok()
}

/// One frame of a DWARF inline call chain: where the inlined branch
/// was called from. v0.27.
#[derive(Debug, Clone)]
pub struct InlineFrame {
    pub call_file: String,
    pub call_line: u32,
}

/// Per-branch provenance, joined from `manifest.json` by branch id
/// (== the report condition's `branch_id`). v0.27 — explains *why* a
/// condition exists: which function it lives in, whether it's a
/// `br_if` or a `br_table` arm, and (rarely) its inline call chain.
#[derive(Debug, Clone, Default)]
pub struct BranchProvenance {
    /// Demangled function name the branch lives in (e.g.
    /// `verdict_json_lite::parse_primitive`).
    pub function: String,
    /// Branch kind from the manifest: `br_if`, `br_table_target`,
    /// `br_table_default`, …
    pub kind: String,
    /// DWARF inline call chain, outermost (call site) first. Empty
    /// for the common non-inlined case.
    pub inline_chain: Vec<InlineFrame>,
}

/// Load per-branch provenance for a verdict from its `manifest.json`.
/// Returns `branch_id → BranchProvenance`. Empty map when the
/// manifest is absent or unparseable (the Decision page degrades to
/// no provenance, same as pre-v0.27). v0.27.
pub fn load_branch_provenance(
    reports_dir: &std::path::Path,
    name: &str,
) -> BTreeMap<u32, BranchProvenance> {
    let mut out = BTreeMap::new();
    let manifest = reports_dir.join(name).join("manifest.json");
    let Ok(bytes) = std::fs::read(&manifest) else {
        return out;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return out;
    };

    // branches[] → function_name + kind, keyed by `id`.
    if let Some(branches) = value.get("branches").and_then(|b| b.as_array()) {
        for b in branches {
            let Some(id) = b.get("id").and_then(serde_json::Value::as_u64) else {
                continue;
            };
            let id = u32::try_from(id).unwrap_or(u32::MAX);
            let raw_fn = b
                .get("function_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // `{:#}` drops the trailing `::h<hash>` disambiguator.
            let function = format!("{:#}", rustc_demangle::demangle(raw_fn));
            let kind = b
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            out.insert(
                id,
                BranchProvenance {
                    function,
                    kind,
                    inline_chain: Vec::new(),
                },
            );
        }
    }

    // branch_inline_chains: { "<id>": [{call_file, call_line}, …] }.
    // Merge onto the entries already built from branches[].
    if let Some(chains) = value
        .get("branch_inline_chains")
        .and_then(|c| c.as_object())
    {
        for (k, frames_v) in chains {
            let Ok(id) = k.parse::<u32>() else { continue };
            let frames: Vec<InlineFrame> = frames_v
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|f| {
                            Some(InlineFrame {
                                call_file: f.get("call_file")?.as_str()?.to_string(),
                                call_line: u32::try_from(f.get("call_line")?.as_u64().unwrap_or(0))
                                    .unwrap_or(0),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            out.entry(id).or_default().inline_chain = frames;
        }
    }

    out
}
