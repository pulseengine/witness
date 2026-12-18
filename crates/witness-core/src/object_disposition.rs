//! v0.39 prep (#109, synth #396) — reconcile witness's WASM-level MC/DC
//! truth table against synth's **decision-provenance map** to produce an
//! object-code-traceable disposition per branch.
//!
//! witness measures MC/DC after the *first* lowering (source → WASM).
//! synth performs a *second* lowering (WASM → ARM/RISC-V) that changes the
//! branch set again — folding decisions to branchless predication,
//! eliminating provably-constant arms, or splitting one WASM decision into
//! several object branches. The DO-178C §6.4.4.2 / ISO 26262 source-to-object
//! obligation requires reconciling those. synth emits a provenance map keyed
//! by the WASM **(func_index, instruction_offset)** of the instrumented
//! branch; witness already carries that join key in every [`BranchEntry`]
//! (`function_index` + `byte_offset`). This module joins the two.
//!
//! The reconciler is witness-side by design — witness owns the truth table
//! and `witness-rivet-evidence-v1`. An eliminated branch needs a reference to
//! the proof that its condition is constant (synth proves these with ordeal,
//! from loom's `wsc.facts`). The map carries
//! the reference, never the proof: witness checks that it is well formed and
//! names this module and this branch ([`EvidenceRef`]), and reports it as
//! referenced, not as justified. An elimination without one is a gap (#458).
//!
//! This is the consumer half, built and tested against synth-shaped fixtures
//! ahead of synth shipping #396 — the schema here IS the proposed contract.

use crate::error::{Error, Result};
use crate::instrument::BranchEntry;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Schema tag for the map synth emits (proposed contract).
pub const PROVENANCE_SCHEMA_V1: &str = "synth-provenance-v1";
/// Schema tag for the reconciled report witness emits.
pub const DISPOSITION_SCHEMA_V2: &str = "witness-object-disposition-v2";

/// How a well-formed evidence reference is described to the reader.
pub const REFERENCED_NOT_CHECKED: &str = "referenced, not checked by witness";

/// The join key shared with synth: the WASM location of the instrumented
/// branch. Mirrors [`BranchEntry::function_index`] + [`BranchEntry::byte_offset`].
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct JoinKey {
    pub func_index: u32,
    pub instruction_offset: u32,
}

/// What synth's WASM→object lowering did to one WASM decision.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Disposition {
    /// 1:1 — the branch survives as a single object branch.
    Preserved,
    /// Case 1 — folded to branchless predication (`select`→`movCC`,
    /// compare-feeds-`br_if` fusion, if-conversion). The WASM-level
    /// obligation stays authoritative; nothing untraceable appears.
    FoldedPredication,
    /// Case 2 — a provably-constant arm was eliminated; MC/DC is infeasible
    /// if that proof holds. `scry_evidence` must be an [`EvidenceRef`];
    /// anything else leaves the elimination unjustified.
    EliminatedConstant {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scry_evidence: Option<String>,
    },
    /// Case 3 — split into N object branches (`i64` compare → `cmp;bne;cmp`,
    /// `br_table` → comparison ladder). Synth *introduces* object branches;
    /// each needs object coverage or a faithful-implementation argument.
    SplitIntoObjectBranches { count: u32 },
}

/// The bare `kind` tag as synth serialises it — a kebab-case STRING, with
/// `count` / `scry_evidence` carried as sibling fields (not nested under the
/// kind). Combined with those siblings into the rich [`Disposition`] by
/// [`ProvenanceEntry::disposition`].
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum DispositionKind {
    Preserved,
    FoldedPredication,
    EliminatedConstant,
    SplitIntoObjectBranches,
}

/// synth's decision-provenance map — the SHIPPED `synth-provenance-v1` wire
/// format (synth v0.45.0, VCR-DEC-003, synth#774). Two-level: each function
/// owns its `func_index` and its own `entries`. Witness flattens on the
/// `(func_index, instruction_offset)` join key in [`reconcile`].
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SynthProvenanceMap {
    pub schema: String,
    #[serde(default)]
    pub module: String,
    pub functions: Vec<FunctionProvenance>,
}

/// One function's provenance: its WASM `func_index` and per-decision entries.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FunctionProvenance {
    pub func_index: u32,
    #[serde(default)]
    pub name: String,
    pub entries: Vec<ProvenanceEntry>,
    /// synth's object-side conditional branches (its reconciliation gate's
    /// carrier, incl. `resolved: false` object branches synth could not tie
    /// back to a source op). Accepted and surfaced; not required by v1.
    #[serde(default)]
    pub object_cond_branches: Vec<ObjectCondBranch>,
}

/// One source-WASM decision and how synth lowered it. Mirrors synth's
/// `ProvEntry`: `kind` is a bare string with `count` / `scry_evidence` as
/// siblings, plus diagnostic fields the reconciler accepts and ignores.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ProvenanceEntry {
    /// Absolute WASM byte offset of the source op — the join key (same origin
    /// as witness `BranchEntry::byte_offset` / walrus `InstrLocId`).
    pub instruction_offset: u32,
    pub kind: DispositionKind,
    /// Object-branch count for `split-into-object-branches`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    /// Proof reference for `eliminated-constant`, see [`EvidenceRef`]. Named for
    /// scry in the v1 wire format; the reference itself names the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scry_evidence: Option<String>,
    // Diagnostic fields synth emits; accepted and ignored by the reconciler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasm_op_index: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub object_pcs: Vec<u32>,
}

impl ProvenanceEntry {
    /// Assemble the rich internal disposition from the flat wire fields.
    fn disposition(&self) -> Disposition {
        match self.kind {
            DispositionKind::Preserved => Disposition::Preserved,
            DispositionKind::FoldedPredication => Disposition::FoldedPredication,
            DispositionKind::EliminatedConstant => Disposition::EliminatedConstant {
                scry_evidence: self.scry_evidence.clone(),
            },
            DispositionKind::SplitIntoObjectBranches => Disposition::SplitIntoObjectBranches {
                count: self.count.unwrap_or(0),
            },
        }
    }
}

/// synth's object-side conditional-branch record. Consumed opaquely in v1 —
/// surfaced (esp. `resolved: false`), not required by the reconciler.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ObjectCondBranch {
    pub pc: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasm_op_index: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_offset: Option<u32>,
    pub resolved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A reference to a proof about one branch instruction. The wire format is
/// agreed with synth, which provides the map; the field keeps its v1 name
/// `scry_evidence`:
///
/// `<tool>@<major.minor.patch>;module-sha256=<hex>;func=<n>;offset=<n>[;premises-sha256=<hex>]`
///
/// `module-sha256` is the hash of the input bytes `func` and `offset` index,
/// before any rewrite. `func` and `offset` are the entry's own join key, so a
/// reference cannot excuse another branch. `premises-sha256` hashes the
/// `wsc.facts` section the proof assumes; synth must give it when the proof
/// used facts. The reference identifies a proof. It does not show that the
/// proof or its premises hold.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct EvidenceRef {
    pub tool: String,
    pub version: String,
    pub module_sha256: String,
    pub func_index: u32,
    pub instruction_offset: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub premises_sha256: Option<String>,
}

/// Tools whose reference names a proof. `synth@` is not one: a plain constant
/// fold has no proof, only the compiler's own word.
/// scry is not listed: no producer emits a scry reference yet.
const PROVERS: [&str; 1] = ["ordeal"];

impl EvidenceRef {
    /// Parse a reference and require it to name `module_sha256`, the manifest's
    /// pre-instrumentation module, and the branch instruction `key`. The error
    /// is the reason shown in the report.
    fn parse(
        reference: Option<&str>,
        module_sha256: Option<&str>,
        key: JoinKey,
    ) -> std::result::Result<Self, String> {
        let text = reference.ok_or("no evidence reference")?;
        let mut parts = text.split(';');
        let (tool, version) = parts
            .next()
            .and_then(|p| p.split_once('@'))
            .ok_or("reference does not start with <tool>@<version>")?;
        if tool == "synth" {
            return Err("reference is the compiler's own claim, not a proof".to_string());
        }
        if !PROVERS.contains(&tool) {
            return Err(format!("unknown proof tool {tool:?}"));
        }
        if !is_version(version) {
            return Err("tool version is not major.minor.patch".to_string());
        }
        let hash = parts
            .next()
            .and_then(|p| p.strip_prefix("module-sha256="))
            .ok_or("reference has no module-sha256")?;
        if !is_sha256(hash) {
            return Err("module-sha256 is not 64 lowercase hex digits".to_string());
        }
        let func_index = index_field(parts.next(), "func=").ok_or("reference has no func")?;
        let instruction_offset =
            index_field(parts.next(), "offset=").ok_or("reference has no offset")?;
        let premises_sha256 = match parts.next() {
            None => None,
            Some(p) => Some(
                p.strip_prefix("premises-sha256=")
                    .filter(|h| is_sha256(h))
                    .ok_or("field after offset is not premises-sha256=<64 lowercase hex>")?
                    .to_string(),
            ),
        };
        if parts.next().is_some() {
            return Err("unknown field after premises-sha256".to_string());
        }
        let ours = module_sha256.ok_or("manifest records no original_module_sha256")?;
        if hash != ours {
            return Err("module-sha256 names a different module".to_string());
        }
        if func_index != key.func_index || instruction_offset != key.instruction_offset {
            return Err("reference is about a different branch".to_string());
        }
        Ok(Self {
            tool: tool.to_string(),
            version: version.to_string(),
            module_sha256: hash.to_string(),
            func_index,
            instruction_offset,
            premises_sha256,
        })
    }
}

fn is_sha256(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The decimal value of a `<prefix><digits>` field.
fn index_field(part: Option<&str>, prefix: &str) -> Option<u32> {
    let digits = part?.strip_prefix(prefix)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// `major.minor.patch`, digits only.
fn is_version(v: &str) -> bool {
    v.split('.').count() == 3
        && v.split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// The object-traceable verdict for one witness branch.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "verdict", rename_all = "kebab-case")]
pub enum ObjectVerdict {
    /// Preserved or folded — keep the WASM-level MC/DC obligation as the
    /// authoritative one (no new object obligation).
    ObligationStands,
    /// Eliminated-constant with a well-formed reference to a proof about this
    /// module. witness has not checked the proof, so this is not a
    /// justification; `status` says so in the JSON report.
    EliminatedReferenced {
        evidence: EvidenceRef,
        status: String,
    },
    /// Eliminated-constant without a usable reference — a gap. `reason` says
    /// what is wrong with the reference, `scry_evidence` echoes what was given.
    EliminatedUnjustified {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scry_evidence: Option<String>,
    },
    /// Split — flag for object coverage: `object_branches` new branches that
    /// the WASM decision's vectors must cover (or argue faithful).
    NeedsObjectCoverage { object_branches: u32 },
    /// The branch has no entry in synth's map (and no byte_offset to join on,
    /// or synth didn't report it) — provenance unknown, surfaced not hidden.
    NoProvenance,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BranchDisposition {
    pub branch_id: u32,
    pub func_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_offset: Option<u32>,
    #[serde(flatten)]
    pub verdict: ObjectVerdict,
}

/// The reconciled report: one disposition per witness branch, plus any synth
/// entries that don't join to a witness branch (a divergence — synth reports
/// an object branch witness never instrumented).
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ObjectDispositionReport {
    pub schema: String,
    pub branches: Vec<BranchDisposition>,
    pub only_in_synth: Vec<JoinKey>,
}

impl ObjectDispositionReport {
    /// Count of branches whose object obligation needs separate coverage
    /// (the split case) — the actionable, non-hidden risk surface.
    pub fn needs_object_coverage(&self) -> usize {
        self.branches
            .iter()
            .filter(|b| matches!(b.verdict, ObjectVerdict::NeedsObjectCoverage { .. }))
            .count()
    }

    /// Count of eliminated branches without a usable evidence reference. Non-zero
    /// is a gap: the CLI exits 1.
    pub fn unjustified_eliminations(&self) -> usize {
        self.branches
            .iter()
            .filter(|b| matches!(b.verdict, ObjectVerdict::EliminatedUnjustified { .. }))
            .count()
    }

    /// Human-readable summary. Surfaces every split (new object obligation),
    /// every elimination and every divergence — a source-to-object report that hides where the
    /// object branch set diverges is worse than useless.
    pub fn to_text(&self) -> String {
        let count =
            |f: fn(&ObjectVerdict) -> bool| self.branches.iter().filter(|b| f(&b.verdict)).count();
        let stands = count(|v| matches!(v, ObjectVerdict::ObligationStands));
        let referenced = count(|v| matches!(v, ObjectVerdict::EliminatedReferenced { .. }));
        let no_prov = count(|v| matches!(v, ObjectVerdict::NoProvenance));
        let mut out = format!(
            "object-disposition: {} branches — {stands} obligation-stands, {} \
             eliminated-unjustified, {referenced} eliminated-referenced, \
             {} needs-object-coverage, {no_prov} no-provenance; {} only-in-synth\n",
            self.branches.len(),
            self.unjustified_eliminations(),
            self.needs_object_coverage(),
            self.only_in_synth.len(),
        );
        for b in &self.branches {
            let at = format!(
                "branch {} (func {}, off {:?})",
                b.branch_id, b.func_index, b.instruction_offset
            );
            match &b.verdict {
                ObjectVerdict::NeedsObjectCoverage { object_branches } => out.push_str(&format!(
                    "  SPLIT {at}: {object_branches} object branches need coverage\n"
                )),
                ObjectVerdict::EliminatedUnjustified { reason, .. } => {
                    out.push_str(&format!("  GAP {at}: eliminated by synth, {reason}\n"));
                }
                ObjectVerdict::EliminatedReferenced { evidence, status } => {
                    let premises = match evidence.premises_sha256 {
                        Some(_) => "rests on premises, also not checked",
                        None => "names no premises",
                    };
                    out.push_str(&format!(
                        "  ELIMINATED {at}: {} {} proof {status}; {premises}\n",
                        evidence.tool, evidence.version
                    ));
                }
                ObjectVerdict::ObligationStands | ObjectVerdict::NoProvenance => {}
            }
        }
        for k in &self.only_in_synth {
            out.push_str(&format!(
                "  DIVERGENCE only-in-synth: func {} off {} (object branch witness never instrumented)\n",
                k.func_index, k.instruction_offset
            ));
        }
        out
    }
}

/// Reconcile witness's manifest branches against synth's provenance map by
/// the shared `(func_index, instruction_offset)` join key. Branches with no
/// `byte_offset` (synthetic / no source map) or no matching synth entry get
/// `NoProvenance`; synth entries with no matching branch become `only_in_synth`.
///
/// `module_sha256` is the manifest's `original_module_sha256`; an evidence
/// reference must name it. A map with a schema tag other than
/// [`PROVENANCE_SCHEMA_V1`] is an error.
pub fn reconcile(
    branches: &[BranchEntry],
    map: &SynthProvenanceMap,
    module_sha256: Option<&str>,
) -> Result<ObjectDispositionReport> {
    if map.schema != PROVENANCE_SCHEMA_V1 {
        return Err(Error::ProvenanceSchema {
            found: map.schema.clone(),
            expected: PROVENANCE_SCHEMA_V1,
        });
    }
    // Flatten synth's two-level map (functions[] → entries[]) onto the shared
    // (func_index, instruction_offset) join key. func_index comes from the
    // enclosing function; instruction_offset from the entry.
    let mut by_key: BTreeMap<JoinKey, Disposition> = BTreeMap::new();
    for f in &map.functions {
        for e in &f.entries {
            by_key.insert(
                JoinKey {
                    func_index: f.func_index,
                    instruction_offset: e.instruction_offset,
                },
                e.disposition(),
            );
        }
    }

    let mut matched_keys: std::collections::BTreeSet<JoinKey> = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(branches.len());
    for b in branches {
        let key = b.byte_offset.map(|off| JoinKey {
            func_index: b.function_index,
            instruction_offset: off,
        });
        let verdict = match key.and_then(|k| by_key.get(&k).map(|d| (k, d))) {
            Some((k, disp)) => {
                matched_keys.insert(k);
                match disp {
                    Disposition::Preserved | Disposition::FoldedPredication => {
                        ObjectVerdict::ObligationStands
                    }
                    Disposition::EliminatedConstant { scry_evidence } => {
                        match EvidenceRef::parse(scry_evidence.as_deref(), module_sha256, k) {
                            Ok(evidence) => ObjectVerdict::EliminatedReferenced {
                                evidence,
                                status: REFERENCED_NOT_CHECKED.to_string(),
                            },
                            Err(reason) => ObjectVerdict::EliminatedUnjustified {
                                reason,
                                scry_evidence: scry_evidence.clone(),
                            },
                        }
                    }
                    Disposition::SplitIntoObjectBranches { count } => {
                        ObjectVerdict::NeedsObjectCoverage {
                            object_branches: *count,
                        }
                    }
                }
            }
            None => ObjectVerdict::NoProvenance,
        };
        out.push(BranchDisposition {
            branch_id: b.id,
            func_index: b.function_index,
            instruction_offset: b.byte_offset,
            verdict,
        });
    }

    let only_in_synth: Vec<JoinKey> = by_key
        .keys()
        .filter(|k| !matched_keys.contains(*k))
        .copied()
        .collect();

    Ok(ObjectDispositionReport {
        schema: DISPOSITION_SCHEMA_V2.to_string(),
        branches: out,
        only_in_synth,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::instrument::BranchKind;

    fn branch(id: u32, func: u32, off: Option<u32>) -> BranchEntry {
        BranchEntry {
            id,
            function_index: func,
            function_name: None,
            function_display: None,
            kind: BranchKind::BrIf,
            instr_index: id,
            target_index: None,
            byte_offset: off,
            seq_debug: String::new(),
        }
    }

    fn pentry(
        off: u32,
        kind: DispositionKind,
        count: Option<u32>,
        scry: Option<String>,
    ) -> ProvenanceEntry {
        ProvenanceEntry {
            instruction_offset: off,
            kind,
            count,
            scry_evidence: scry,
            op: None,
            wasm_op_index: None,
            object_pcs: Vec::new(),
        }
    }

    const MODULE: &str = "14cce7d99e6c71ba4398d35b02de806d6dccfb5ffadfada4d27925a8c429a5aa";

    /// A usable reference for the branch at func 0, `offset`.
    fn good_ref(offset: u32) -> String {
        format!("ordeal@0.38.1;module-sha256={MODULE};func=0;offset={offset}")
    }

    fn map1(func: u32, entries: Vec<ProvenanceEntry>) -> SynthProvenanceMap {
        SynthProvenanceMap {
            schema: PROVENANCE_SCHEMA_V1.to_string(),
            module: "test".to_string(),
            functions: vec![FunctionProvenance {
                func_index: func,
                name: String::new(),
                entries,
                object_cond_branches: Vec::new(),
            }],
        }
    }

    #[test]
    fn maps_each_disposition_to_its_verdict() {
        let branches = vec![
            branch(0, 0, Some(10)),
            branch(1, 0, Some(20)),
            branch(2, 0, Some(30)),
            branch(3, 0, Some(40)),
        ];
        let map = map1(
            0,
            vec![
                pentry(10, DispositionKind::Preserved, None, None),
                pentry(20, DispositionKind::FoldedPredication, None, None),
                pentry(
                    30,
                    DispositionKind::EliminatedConstant,
                    None,
                    Some(good_ref(30)),
                ),
                pentry(40, DispositionKind::SplitIntoObjectBranches, Some(3), None),
            ],
        );
        let r = reconcile(&branches, &map, Some(MODULE)).unwrap();
        assert_eq!(r.branches[0].verdict, ObjectVerdict::ObligationStands);
        assert_eq!(r.branches[1].verdict, ObjectVerdict::ObligationStands);
        assert_eq!(
            r.branches[2].verdict,
            ObjectVerdict::EliminatedReferenced {
                evidence: EvidenceRef {
                    tool: "ordeal".to_string(),
                    version: "0.38.1".to_string(),
                    module_sha256: MODULE.to_string(),
                    func_index: 0,
                    instruction_offset: 30,
                    premises_sha256: None,
                },
                status: REFERENCED_NOT_CHECKED.to_string(),
            }
        );
        assert_eq!(
            r.branches[3].verdict,
            ObjectVerdict::NeedsObjectCoverage { object_branches: 3 }
        );
        assert_eq!(r.needs_object_coverage(), 1);
        assert!(r.only_in_synth.is_empty());
        assert!(r.to_text().contains("SPLIT branch 3"));
    }

    /// Every reference that is missing, malformed or about another module is a
    /// gap, and the text report names the branch (#458).
    #[test]
    fn elimination_without_usable_reference_is_a_gap() {
        let other = "0".repeat(64);
        let base = format!("module-sha256={MODULE}");
        let cases: Vec<(Option<String>, &str)> = vec![
            (None, "no evidence reference"),
            (Some(String::new()), "does not start with <tool>@"),
            (
                Some("not a proof".to_string()),
                "does not start with <tool>@",
            ),
            (
                Some(format!("@0.38.1;{base};func=0;offset=10")),
                "unknown proof tool",
            ),
            (
                Some(format!("magic@1.0.0;{base};func=0;offset=10")),
                "unknown proof tool",
            ),
            (
                Some(format!("scry@3.2.4;{base};func=0;offset=10")),
                "unknown proof tool",
            ),
            (
                Some(format!("synth@0.92.0;{base};func=0;offset=10")),
                "compiler's own claim",
            ),
            (
                Some(format!("ordeal@;{base};func=0;offset=10")),
                "not major.minor.patch",
            ),
            (
                Some(format!("ordeal@0.38;{base};func=0;offset=10")),
                "not major.minor.patch",
            ),
            (Some("ordeal@0.38.1".to_string()), "no module-sha256"),
            (
                Some("ordeal@0.38.1;module-sha256=14cc;func=0;offset=10".to_string()),
                "not 64 lowercase hex",
            ),
            (
                Some(good_ref(10).replace(MODULE, &MODULE.to_uppercase())),
                "not 64 lowercase hex",
            ),
            (
                Some(good_ref(10).replace(MODULE, &other)),
                "different module",
            ),
            (Some(format!("ordeal@0.38.1;{base}")), "has no func"),
            (
                Some(format!("ordeal@0.38.1;{base};func=0")),
                "has no offset",
            ),
            (
                Some(format!("ordeal@0.38.1;{base};func=+0;offset=10")),
                "has no func",
            ),
            (
                Some(format!("ordeal@0.38.1;{base};func=;offset=10")),
                "has no func",
            ),
            (
                Some(format!("ordeal@0.38.1;{base};func=1;offset=10")),
                "different branch",
            ),
            (Some(good_ref(11)), "different branch"),
            (
                Some(format!("{};x=1", good_ref(10))),
                "is not premises-sha256",
            ),
            (
                Some(format!("{};premises-sha256=14cc", good_ref(10))),
                "is not premises-sha256",
            ),
            (
                Some(format!("{};premises-sha256={other};x=1", good_ref(10))),
                "unknown field",
            ),
        ];
        for (given, want) in cases {
            let map = map1(
                0,
                vec![pentry(
                    10,
                    DispositionKind::EliminatedConstant,
                    None,
                    given.clone(),
                )],
            );
            let r = reconcile(&[branch(0, 0, Some(10))], &map, Some(MODULE)).unwrap();
            assert_eq!(r.unjustified_eliminations(), 1, "{given:?}");
            let text = r.to_text();
            assert!(text.contains("GAP branch 0"), "{given:?}: {text}");
            assert!(text.contains(want), "{given:?}: {text}");
            assert!(!text.contains("justified-infeasible"), "{text}");
        }
    }

    #[test]
    fn reference_without_a_manifest_hash_is_a_gap() {
        let map = map1(
            0,
            vec![pentry(
                10,
                DispositionKind::EliminatedConstant,
                None,
                Some(good_ref(10)),
            )],
        );
        let r = reconcile(&[branch(0, 0, Some(10))], &map, None).unwrap();
        assert_eq!(r.unjustified_eliminations(), 1);
    }

    #[test]
    fn valid_reference_is_reported_as_not_checked() {
        let given = good_ref(10);
        let map = map1(
            0,
            vec![pentry(
                10,
                DispositionKind::EliminatedConstant,
                None,
                Some(given),
            )],
        );
        let r = reconcile(&[branch(0, 0, Some(10))], &map, Some(MODULE)).unwrap();
        assert_eq!(r.unjustified_eliminations(), 0);
        assert!(r.to_text().contains(REFERENCED_NOT_CHECKED));
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains(REFERENCED_NOT_CHECKED), "{json}");
        assert!(json.contains("\"instruction_offset\":10"), "{json}");
        let back: ObjectDispositionReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back.branches[0].verdict, r.branches[0].verdict);
    }

    #[test]
    fn premises_are_reported_as_not_checked() {
        let facts = "a".repeat(64);
        let given = format!("{};premises-sha256={facts}", good_ref(10));
        let map = map1(
            0,
            vec![pentry(
                10,
                DispositionKind::EliminatedConstant,
                None,
                Some(given),
            )],
        );
        let r = reconcile(&[branch(0, 0, Some(10))], &map, Some(MODULE)).unwrap();
        assert_eq!(r.unjustified_eliminations(), 0);
        assert!(r.to_text().contains("rests on premises, also not checked"));
        assert!(serde_json::to_string(&r).unwrap().contains(&facts));
    }

    /// One reference copied onto two eliminated branches covers only its own.
    #[test]
    fn one_reference_does_not_cover_another_branch() {
        let entry = |off| {
            pentry(
                off,
                DispositionKind::EliminatedConstant,
                None,
                Some(good_ref(10)),
            )
        };
        let map = map1(0, vec![entry(10), entry(20)]);
        let branches = [branch(0, 0, Some(10)), branch(1, 0, Some(20))];
        let r = reconcile(&branches, &map, Some(MODULE)).unwrap();
        assert_eq!(r.unjustified_eliminations(), 1);
        assert!(r.to_text().contains("GAP branch 1"), "{}", r.to_text());
    }

    #[test]
    fn unknown_schema_tag_is_rejected() {
        let mut map = map1(0, vec![]);
        map.schema = "anything".to_string();
        let err = reconcile(&[], &map, Some(MODULE)).unwrap_err().to_string();
        assert!(err.contains("anything"), "{err}");
        assert!(err.contains(PROVENANCE_SCHEMA_V1), "{err}");
    }

    #[test]
    fn unmatched_branch_is_no_provenance_and_synth_extra_diverges() {
        // branch with no byte_offset can't join; a synth entry with no branch.
        let branches = vec![branch(0, 0, None), branch(1, 0, Some(10))];
        let map = map1(
            0,
            vec![
                pentry(10, DispositionKind::Preserved, None, None),
                pentry(99, DispositionKind::Preserved, None, None), // no witness branch here
            ],
        );
        let r = reconcile(&branches, &map, Some(MODULE)).unwrap();
        assert_eq!(r.branches[0].verdict, ObjectVerdict::NoProvenance);
        assert_eq!(r.branches[1].verdict, ObjectVerdict::ObligationStands);
        assert_eq!(
            r.only_in_synth,
            vec![JoinKey {
                func_index: 0,
                instruction_offset: 99
            }]
        );
        assert!(r.to_text().contains("DIVERGENCE"));
    }

    #[test]
    fn map_round_trips_via_json() {
        let map = map1(
            1,
            vec![
                pentry(5, DispositionKind::FoldedPredication, None, None),
                pentry(9, DispositionKind::SplitIntoObjectBranches, Some(2), None),
            ],
        );
        let json = serde_json::to_string(&map).unwrap();
        let back: SynthProvenanceMap = serde_json::from_str(&json).unwrap();
        assert_eq!(back.functions[0].entries.len(), 2);
        assert_eq!(
            back.functions[0].entries[1].kind,
            DispositionKind::SplitIntoObjectBranches
        );
        assert_eq!(back.functions[0].entries[1].count, Some(2));
    }
}
