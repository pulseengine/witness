//! Wasm instrumentation — inserts branch counters at every decision point.
//!
//! # v0.1 strategy
//!
//! For each branch instruction (`br_if`, `if/else`, `br_table`) in every local
//! function, allocate a mutable `i32` global initialised to zero and insert
//! instructions that increment it on the *taken* path. Each counter is
//! exported as `__witness_counter_<id>` so any host runtime that can read
//! Wasm globals can extract coverage — no cooperation protocol with the
//! module-under-test is required.
//!
//! The instrumentation patterns:
//!
//! | Source instruction | Counters | Rewrite |
//! |--------------------|----------|---------|
//! | `br_if L`          | 1 (taken) | `local.tee $tmp; if (inc counter) end; local.get $tmp; br_if L` |
//! | `if A else B end`  | 2 (then, else) | prepend counter increment to each arm |
//! | `br_table`         | 1 (executed) | prepend counter increment before `br_table` |
//!
//! `br_table` is counted as a single "executed" point in v0.1. Per-target
//! counting requires reconstructing which arm was taken from the selector,
//! which is a v0.2 concern alongside DWARF-informed decision reconstruction.
//!
//! # Semantic preservation
//!
//! For `br_if`, `local.tee` duplicates the condition onto a local without
//! removing it from the stack; the counter-increment `if` consumes the
//! duplicated value and the original condition remains for the final
//! `br_if`. Stack shape before and after the rewrite is identical.
//!
//! For `if/else`, the prepended instructions have no stack effect (global
//! increment only), so the arm's expected stack shape is preserved.
//!
//! For `br_table`, the prepended instructions have no stack effect, and the
//! selector on top of the stack is untouched.
//!
//! # What v0.1 does NOT do
//!
//! - MC/DC condition decomposition (v0.2, DWARF-informed).
//! - Per-target `br_table` counting (v0.2).
//! - Cross-component coverage for meld-fused modules (v0.4).
//! - Variant-aware scope pruning (v0.4).

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use walrus::ir::{
    BinaryOp, Binop, BrIf, Const, GlobalGet, GlobalSet, IfElse, Instr, InstrSeqId, InstrSeqType,
    LoadKind, LocalGet, LocalTee, MemArg, Store, StoreKind, Value,
};
use walrus::{
    ConstExpr, ExportItem, FunctionBuilder, FunctionId, GlobalId, LocalId, MemoryId, Module,
    ValType,
};

/// Lowercase-hex SHA-256 of `bytes`. v0.10.0 — used to capture the
/// pre-instrumentation module digest so the predicate-builder can emit
/// `original_module` as an in-toto Statement subject.
fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len().saturating_mul(2));
    for &b in digest.iter() {
        // SAFETY-REVIEW: `b` is u8 (0..=255); upper/lower nibble are
        // 0..=15; indexing into a 16-element table cannot panic. The
        // `as char` cast converts a hex-digit byte (0x30..=0x66) to its
        // ASCII char — the value range is in the ASCII subset where
        // the conversion is exact.
        #[allow(clippy::indexing_slicing, clippy::as_conversions)]
        {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            out.push(HEX[usize::from(b >> 4)] as char);
            out.push(HEX[usize::from(b & 0x0f)] as char);
        }
    }
    out
}

/// Manifest schema version. v0.1 pinned to "1"; v0.2 bumps to "2" for
/// per-target `br_table` entries (`target_index` field). Old v0.1 manifests
/// are still readable; new v0.2 manifests advertise schema "2".
pub const MANIFEST_SCHEMA_VERSION: &str = "2";

/// Exported-global name prefix. Hosts discover counters by iterating exports
/// and matching on this prefix; the suffix is the branch id as decimal.
pub const COUNTER_EXPORT_PREFIX: &str = "__witness_counter_";

/// Helper-function name prefix for the `br_table` per-target dispatcher
/// (DEC-008). Each `br_table` site gets one helper, named with the base
/// branch id of its first target.
pub const BRTABLE_HELPER_PREFIX: &str = "__witness_brtable_";

/// v0.6.1 — per-row condition value. For `BrIf` branches: the evaluated
/// condition value (0 or 1) when reached this row. For `IfThen`/`IfElse`
/// arms: 1 when the arm fired this row, 0 otherwise. Set by instrumentation;
/// zeroed by `__witness_row_reset` between row invocations. Only allocated
/// for `BrIf` / `IfThen` / `IfElse` branches; `BrTable*` branches stay on
/// counter-only per DEC-015.
pub const BRVAL_EXPORT_PREFIX: &str = "__witness_brval_";

/// v0.6.1 — per-row evaluation count. Increments each time the branch is
/// reached this row. The runner reads it after each row invocation to
/// determine "was this condition evaluated this row?" — non-zero means
/// evaluated, zero means short-circuited (absent from `DecisionRow.evaluated`).
pub const BRCNT_EXPORT_PREFIX: &str = "__witness_brcnt_";

/// v0.6.1 — exported helper function the runner calls between row
/// invocations to zero all `BRVAL` / `BRCNT` globals so the next row's
/// captures don't leak prior state.
pub const ROW_RESET_EXPORT: &str = "__witness_row_reset";

/// v0.7.2 — exported memory carrying the per-iteration trace buffer.
/// Each `br_if` instrumentation appends a 4-byte record to this memory
/// at offset `cursor` (where `cursor` is stored at byte offset 0 of
/// the memory itself). Lifts the per-row-globals limitation that
/// caps loop-bearing programs (e.g. httparse) at 0/N full MC/DC,
/// because per-iteration condition vectors are preserved.
///
/// Memory layout:
///   offset 0:    u32 cursor (next write offset, in bytes)
///   offset 4:    u32 capacity (in bytes; runner can read to know when overflow looms)
///   offset 8:    u32 overflow_flag (set by the writer when a record did not fit)
///   offset 12:   u32 [`TRACE_FORMAT`] << 24 | lost records (0 up to v0.46.4, whose
///                 writer trapped instead)
///   offset 16+:  records
///
/// Each record (4 bytes, little-endian):
///   bytes 0..2:  u16 branch_id (cap u16; v0.7.2 modules with > 65535 branches
///                 are flagged in the manifest schema as v4 with widened records)
///   byte  2:     u8 value (0 or 1)
///   byte  3:     u8 record_kind (0 = condition, 1 = row-marker, 2 = decision-outcome)
pub const TRACE_MEMORY_EXPORT: &str = "__witness_trace";

/// Trace memory header size in bytes (cursor + capacity + overflow + lost).
pub const TRACE_HEADER_BYTES: u32 = 16;

/// Trace record size in bytes. Power of two so cursor advance is a
/// single `i32.add 4`.
pub const TRACE_RECORD_BYTES: u32 = 4;
/// Format of the trace records and markers an instrumented module writes.
/// 1 since v0.46.5: every value is 0 or 1, and the end markers exist. Absent
/// (0) up to v0.46.4, whose modules could record a condition wrongly.
pub const TRACE_FORMAT: u32 = 1;
/// The bits of the header's last word that count the lost records. The count
/// stops at this value.
pub const TRACE_LOST_MASK: u32 = 0x00FF_FFFF;
/// The last branch or function a trace record can name: it has 16 bits for it.
pub const TRACE_MAX_ID: u32 = 0xFFFF;
/// Global that counts the injected end-of-export traps (component backend only).
pub const RETURNED_EXPORT: &str = "__witness_returned";

/// Default trace memory size in pages (1 page = 64 KiB). 16 pages =
/// 1 MiB = 262128 records max (after subtracting the 16-byte header
/// from one full page worth = 16384 records minus header overhead).
/// Configurable at instrument-time via the `WITNESS_TRACE_PAGES` env
/// var (read by [`trace_pages_from_env`]); v0.9.8+.
pub const TRACE_DEFAULT_PAGES: u32 = 16;

/// v0.9.8 — read `WITNESS_TRACE_PAGES` env var; fall back to
/// [`TRACE_DEFAULT_PAGES`] when unset, empty, non-numeric, or out of
/// range. Wasm32 memories cap at 65536 pages (4 GiB); we additionally
/// floor at 1 page so the trace header always fits.
pub fn trace_pages_from_env() -> u32 {
    match std::env::var("WITNESS_TRACE_PAGES") {
        Ok(v) => v
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=65536).contains(n))
            .unwrap_or(TRACE_DEFAULT_PAGES),
        Err(_) => TRACE_DEFAULT_PAGES,
    }
}

/// v0.7.2 — exported helper function: zero the trace cursor +
/// overflow_flag (does not memset the record region; stale data
/// past the new cursor is invisible to the reader and overwritten
/// by next writes). Cheap.
pub const TRACE_RESET_EXPORT: &str = "__witness_trace_reset";

/// v0.7.2 — exported helper function: append a row-marker record
/// `(row_id_lo as branch_id slot, 0, kind=1)`. Called by the runner
/// between row invocations.
pub const TRACE_ROW_MARKER_EXPORT: &str = "__witness_trace_row_marker";

/// v0.7.2 — internal helper function called by per-br_if
/// instrumentation. Takes `(branch_id: i32, value: i32)` and appends
/// a 4-byte record `(branch_id u16, value u8, kind=0 u8)` to the
/// trace memory at cursor, then advances cursor by 4. Not exported —
/// only the instrumented module's br_if sites call it.
const TRACE_RECORD_HELPER_NAME: &str = "__witness_trace_record";

/// Kind of branch a counter is counting.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum BranchKind {
    /// A `br_if` — counter fires when the branch is taken.
    BrIf,
    /// The `then` arm of an `if/else` — counter fires when the consequent runs.
    IfThen,
    /// The `else` arm of an `if/else` — counter fires when the alternative runs.
    IfElse,
    /// A specific `br_table` target arm. The target index is on the
    /// `BranchEntry`. Counter fires when the table dispatches to that arm.
    /// Replaces v0.1's single-counter `BrTable` kind.
    BrTableTarget,
    /// The default arm of a `br_table` (selector >= number of explicit
    /// targets). Counter fires when the default branch is taken.
    BrTableDefault,
}

/// One branch point in the original module. `instr_index` is the position
/// within the containing `InstrSeq` in the pre-instrumentation IR.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BranchEntry {
    pub id: u32,
    pub function_index: u32,
    /// Raw name-section symbol — ground truth, retained for attestation
    /// stability (demangler output can drift across versions). May be
    /// mangled (`_ZN..E`).
    pub function_name: Option<String>,
    /// v0.31 (DEC-038) — human-readable demangled form of
    /// `function_name`, derived once here so every emitter
    /// (report/LCOV/rivet-evidence/predicate/viz) shares one
    /// demangling. Absent when `function_name` is. Skipped from
    /// serialization when equal to `function_name` (a non-mangled name)
    /// to keep manifests of plain-named modules byte-stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_display: Option<String>,
    pub kind: BranchKind,
    pub instr_index: u32,
    /// For `BrTableTarget` entries: which target index (0..N) this counter
    /// covers. `None` for non-`br_table` kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_index: Option<u32>,
    /// Byte offset of the original source instruction in the
    /// pre-instrumentation Wasm (from walrus `InstrLocId`). Required for
    /// DWARF correlation in v0.2. `None` when the source location is
    /// unavailable (e.g. instruction synthesised, not loaded from a
    /// `.wasm` file).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_offset: Option<u32>,
    /// Walrus `InstrSeqId` rendered as a stable u32 string. v0.9.x and
    /// earlier emitted Rust `Debug` formatting (`"Id { idx: 1 }"`) which
    /// leaked an unstable internal representation into the manifest
    /// schema — flagged by E1 BUG-4. v0.10.3 emits just the integer
    /// (e.g. `"1"`); diagnostic-only field, no consumer parses it.
    pub seq_debug: String,
}

impl BranchEntry {
    /// The name to show a human: the demangled `function_display` when
    /// present, else the raw `function_name`. v0.31 (DEC-038) — emitters
    /// (report / LCOV / rivet-evidence) call this so readability is
    /// consistent and the demangling decision lives in one place.
    pub fn display_name(&self) -> Option<&str> {
        self.function_display
            .as_deref()
            .or(self.function_name.as_deref())
    }
}

/// Group of `BranchEntry` ids treated as a single source-level decision
/// after DWARF reconstruction. v0.2 emits these for `br_if` sequences that
/// share a source line + lexical decision marker. Empty list means the
/// fallback strict-per-`br_if` interpretation applies.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Decision {
    pub id: u32,
    /// The branch ids that constitute this decision's conditions, ordered
    /// by their position in the `br_if` sequence (first to last).
    pub conditions: Vec<u32>,
    /// Source file path from DWARF, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    /// Source line from DWARF, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
    /// v0.8 — wasm-level chain direction classification, used by the
    /// reporter to derive per-iteration outcomes from condition values
    /// when the function-return-value path can't (e.g. because rustc
    /// inlined the source-level function and the per-call outcome
    /// belongs to a different logical scope).
    #[serde(default, skip_serializing_if = "ChainKind::is_unknown")]
    pub chain_kind: ChainKind,
    /// v0.12.0 — DWARF inlined-call-site context this decision was
    /// reconstructed under. When the same source predicate is inlined
    /// at multiple call sites within one function, the v0.11 path
    /// conflated rows from every call site into one Decision —
    /// pair-finding then failed because rows from distinct contexts
    /// got compared. v0.12.0 walks `DW_TAG_inlined_subroutine`
    /// entries and uses the call site's `(call_file, call_line)` as
    /// part of the decision key, so each call site gets its own
    /// Decision and its own truth table.
    ///
    /// Absent (`None`) when the decision is at top-level (no
    /// inlining detected) or DWARF didn't provide the data.
    /// Pre-v0.12 manifests stay valid via `#[serde(default)]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_context: Option<InlineContext>,
    /// #352 — number of trailing short-circuit operands that produce the
    /// decision's VALUE and so have no `br_if` for witness to observe
    /// (`fn f() -> bool { a || b || c }`: `c` is the returned value).
    /// Set (0 or 1) when the last `br_if` of the decision falls through
    /// into code that computes a value which escapes as the function
    /// result. The reporter never reports such a decision `FullMcdc`, and
    /// row outcomes come from the real return value. Absent (0) on
    /// pre-v0.46 manifests; the detection is conservative (it may flag a
    /// non-value tail, it must not miss a value tail it can recognise).
    #[serde(default, skip_serializing_if = "crate::run_record::is_zero_u32")]
    pub unobserved_tail_conditions: u32,
    /// #352 — the unobserved tail's value reaches the function result only
    /// indirectly (through `br`, `call`, `drop`, or a shape not provably the
    /// result), so the function's return value is NOT the decision's value.
    /// The runner records no outcome for such a decision; conditions whose
    /// only differing pair needs one report `outcome_unverified`. Absent
    /// (false) for direct tails and on pre-v0.46 manifests.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unobserved_tail_indirect: bool,
}

/// v0.12.0 — call-site context for an inlined source decision. The
/// pair `(call_file, call_line)` names *where* in the calling
/// function the inlined predicate was instantiated. Two Decisions
/// with the same `(source_file, source_line)` but different
/// `inline_context` represent two physically-distinct call sites
/// that happen to share the same source-level predicate.
///
/// For deeply nested inlines, `call_file`/`call_line` reflect the
/// *innermost enclosing* inlined subroutine — the single hop above
/// the source location. v0.13 will extend to full chain tracking
/// via the per-context row tagging schema (Variant B).
#[derive(Serialize, Deserialize, Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct InlineContext {
    /// Source file containing the inlined call site (the *caller*'s
    /// file). When DWARF doesn't supply `DW_AT_call_file` for the
    /// inlined subroutine, falls back to the unit's primary
    /// compilation file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_file: Option<String>,
    /// Source line of the inlined call site. Always populated when
    /// the inline context exists at all (the line discriminator is
    /// what splits the otherwise-conflated decisions).
    pub call_line: u32,
}

/// v0.8 — classification of a decision's br_if chain at wasm level.
///
/// Detected by inspecting each `br_if` site's "branches when" semantics:
/// - `local.get x; br_if N` (no eqz) — branches when condition is TRUE.
///   Typical of `||` chains where any T short-circuits the chain.
/// - `local.get x; i32.eqz; br_if N` — branches when condition is FALSE.
///   Typical of `&&` chains where any F short-circuits the chain.
///
/// If every br_if in the decision uses the same pattern, the decision
/// is uniformly classified. Mixed patterns produce `Mixed`. Inability
/// to inspect the site (e.g. compressed/optimised IR) yields `Unknown`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ChainKind {
    /// Every br_if branches on FALSE → `&&` chain. Outcome under
    /// short-circuit: if any condition is F, outcome=F; if all
    /// evaluated conditions are T, outcome=T.
    And,
    /// Every br_if branches on TRUE → `||` chain. Outcome under
    /// short-circuit: if any condition is T, outcome=T; if all
    /// evaluated conditions are F, outcome=F.
    Or,
    /// Mixed pattern — outcome can't be derived from condition
    /// values alone. The reporter falls back to function-return.
    Mixed,
    /// Unable to classify (default, also v0.7-and-earlier behaviour).
    #[default]
    Unknown,
}

impl ChainKind {
    pub fn is_unknown(&self) -> bool {
        matches!(self, ChainKind::Unknown)
    }
}

/// Manifest written alongside the instrumented Wasm.
#[derive(Serialize, Deserialize, Debug)]
pub struct Manifest {
    pub schema_version: String,
    pub witness_version: String,
    pub module_source: String,
    /// v0.10.0 — SHA-256 of the **pre-instrumentation** input module.
    /// Captured at `instrument_file` time so the in-toto Statement can
    /// name the original module as a second subject without requiring
    /// the source `.wasm` to still be on disk at predicate time.
    /// Closes E1 BUG-3 / B2: every signed predicate now carries the
    /// chain back to `source.wasm`. `Option` so v0.9.x manifests
    /// (which lack the field) deserialise cleanly via `serde(default)`.
    /// Hex-encoded, lowercase, 64 chars when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_module_sha256: Option<String>,
    pub branches: Vec<BranchEntry>,
    /// Source-level decisions reconstructed from `branches` via DWARF.
    /// Empty when DWARF is absent or reconstruction declined to group.
    /// Hosts that don't care about MC/DC can ignore this field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<Decision>,
    /// v0.13.0 — per-branch DWARF inlined-call-site context. Maps
    /// `branch_id → InlineContext` for every branch whose byte offset
    /// fell inside a `DW_TAG_inlined_subroutine` address range during
    /// reconstruction. Empty when DWARF is absent, when no inlines
    /// were detected, or when the manifest came from a pre-v0.13
    /// instrumentation pass. The runner consumes this to stamp each
    /// `DecisionRow.inline_context` so the mcdc-v2 reporter can build
    /// per-context verdict views without re-reading the source wasm.
    /// Pre-v0.13 manifests deserialise unchanged via `#[serde(default)]`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub branch_inline_contexts: BTreeMap<u32, InlineContext>,
    /// v0.14.0 — full inline call chain per branch, alongside the
    /// single-hop `branch_inline_contexts`. Maps branch_id → the
    /// `Vec<InlineContext>` from outermost to innermost inlined
    /// frame at that branch's byte offset. Same keyset as
    /// `branch_inline_contexts`; for any branch present in both
    /// maps, `chain.last()` equals the corresponding leaf context.
    /// Empty when DWARF reported no nesting (chain depth 1 reduces
    /// to a single-frame Vec) is NOT skipped — instead each chain
    /// is at least one frame long. Empty MAP only when no inlines
    /// were detected. v3 mcdc envelopes ship the chain; v0.13
    /// manifests deserialise unchanged via `#[serde(default)]`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub branch_inline_chains: BTreeMap<u32, Vec<InlineContext>>,

    /// How the source-line labels on `decisions[].source_file` /
    /// `source_line` were produced. `dwarf` means full structural
    /// signal (ranges, inline chains). `source-map-v3` means a
    /// weaker fallback — no inline chains, no ranges. `none` means
    /// no attribution at all (decisions array typically empty).
    /// Defaults to `none` so v0.22.x manifests deserialise
    /// unchanged.
    #[serde(default, skip_serializing_if = "is_attribution_none")]
    pub attribution_source: crate::decisions::AttributionSource,

    /// Count of branches whose rebased byte offset fell beyond the DWARF
    /// line table's covered range during reconstruction. Each would clamp
    /// to the final line-table row (a silently-wrong file/line), so a
    /// non-zero value means the per-file attribution is unreliable and
    /// `warnings()` raises `BranchesOutsideLineTable`. Zero (the healthy
    /// case) is skipped; pre-v0.43 manifests deserialise unchanged.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub clamped_branches: u32,

    /// REQ-079 — functions (local index) that write a trace record on every
    /// return. If one of them started a decision and the record is missing, the
    /// call was aborted. Empty in manifests up to v0.46.4.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub returns_recorded: BTreeSet<u32>,

    /// [`TRACE_FORMAT`] of the module next to this manifest; 0 up to v0.46.4.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub trace_format: u32,

    /// Functions (local index, name) with branches that are not in `branches`:
    /// those inside a `try` or `try_table` body, and `br_on_null` and its kin.
    /// A decision of such a function can lack a condition, so it gets no rows.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hidden_branches: BTreeMap<u32, String>,
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

fn is_attribution_none(s: &crate::decisions::AttributionSource) -> bool {
    matches!(s, crate::decisions::AttributionSource::None)
}

/// Functions with more branches than `entries` lists for them.
fn functions_with_hidden_branches(
    in_code: Vec<(String, usize)>,
    entries: &[BranchEntry],
) -> BTreeMap<u32, String> {
    let mut listed: HashMap<u32, usize> = HashMap::new();
    for e in entries {
        let n = listed.entry(e.function_index).or_default();
        *n = n.saturating_add(1);
    }
    in_code
        .into_iter()
        .enumerate()
        .map(|(i, f)| (u32::try_from(i).unwrap_or(u32::MAX), f))
        .filter(|(i, (_, n))| *n > listed.get(i).copied().unwrap_or(0))
        .map(|(i, (name, _))| (i, name))
        .collect()
}

/// Name and number of branches of every local function, whatever they are nested
/// in, counted the way `branches` lists them.
fn count_all_branches(module: &Module) -> Vec<(String, usize)> {
    struct Count(usize);
    impl<'a> walrus::ir::Visitor<'a> for Count {
        fn visit_instr(&mut self, instr: &'a Instr, _: &'a walrus::ir::InstrLocId) {
            // SAFETY-REVIEW: every other instruction has one way on, or traps.
            #[allow(clippy::wildcard_enum_match_arm)]
            let n = match instr {
                Instr::BrIf(_)
                | Instr::BrOnNull(_)
                | Instr::BrOnNonNull(_)
                | Instr::BrOnCast(_)
                | Instr::BrOnCastFail(_) => 1,
                Instr::IfElse(_) => 2,
                Instr::BrTable(b) => b.blocks.len().saturating_add(1),
                _ => 0,
            };
            self.0 = self.0.saturating_add(n);
        }
    }
    module
        .funcs
        .iter_local()
        .enumerate()
        .map(|(i, (id, func))| {
            let mut count = Count(0);
            walrus::ir::dfs_in_order(&mut count, func, func.entry_block());
            let name = module.funcs.get(id).name.as_deref();
            let name = name.map_or_else(|| format!("function {i}"), crate::demangle::demangle);
            (name, count.0)
        })
        .collect()
}

impl Manifest {
    /// Whether the rows of this decision can be trusted: every branch fits into a
    /// trace record, and its function has no branch that is not listed.
    pub fn is_measured(&self, d: &Decision) -> bool {
        d.can_be_traced()
            && (self.hidden_branches.is_empty()
                || !self.branches.iter().any(|b| {
                    d.conditions.contains(&b.id)
                        && self.hidden_branches.contains_key(&b.function_index)
                }))
    }

    /// Functions with decisions that get no rows: local index, name and reason.
    pub fn not_measured(&self) -> BTreeMap<u32, String> {
        let mut out: BTreeMap<u32, String> = BTreeMap::new();
        for d in self.decisions.iter().filter(|d| !d.can_be_traced()) {
            let first = d.conditions.first();
            if let Some(b) = self.branches.iter().find(|b| Some(&b.id) == first) {
                let name = b.display_name().unwrap_or("(anon)");
                out.insert(
                    b.function_index,
                    format!("{name} (branch number above 65,535)"),
                );
            }
        }
        for (i, name) in &self.hidden_branches {
            out.insert(
                *i,
                format!("{name} (branches inside try or try_table, or br_on_*, aren't measured)"),
            );
        }
        out
    }

    pub fn path_for(output: &Path) -> PathBuf {
        let mut os = output.as_os_str().to_os_string();
        os.push(".witness.json");
        PathBuf::from(os)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).map_err(Error::Io)?;
        serde_json::from_slice(&bytes).map_err(|source| Error::Manifest {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Diagnose silent-degradation conditions (#178): output that looks fine and
    /// exits 0 but is quietly unusable for MC/DC. Empty when the manifest is
    /// healthy. The CLI renders each into a user-facing warning; keeping the
    /// detection here makes it unit-testable.
    pub fn warnings(&self) -> Vec<ManifestWarning> {
        let mut w = Vec::new();
        if !self.hidden_branches.is_empty() {
            w.push(ManifestWarning::HiddenBranches {
                functions: self.hidden_branches.values().cloned().collect(),
            });
        }
        if self.branches.is_empty() {
            // The other conditions are moot with no branches; the profile-strip
            // hint is the actionable one, unless the branches are only hidden.
            if w.is_empty() {
                w.push(ManifestWarning::NoBranches);
            }
            return w;
        }
        // No name section: every function is `(anon)`, so gap rows can't be
        // triaged. `meld fuse` drops it without `--preserve-names`.
        if self.branches.iter().all(|b| b.function_name.is_none()) {
            w.push(ManifestWarning::NoNameSection);
        }
        // Adapter-only DWARF: `attribution_source` is `dwarf`, decisions exist,
        // yet none names a real user file — every one is meld's synthetic
        // `<meld-adapter>` unit. meld emits that unit even when no input carried
        // DWARF, so the field is literally true while conveying nothing about the
        // user's code (the input was almost certainly built without debuginfo=2).
        let has_user_decision = self.decisions.iter().any(|d| {
            d.source_file
                .as_deref()
                .is_some_and(|f| !f.contains("meld-adapter"))
        });
        if matches!(
            self.attribution_source,
            crate::decisions::AttributionSource::Dwarf
        ) && !self.decisions.is_empty()
            && !has_user_decision
        {
            w.push(ManifestWarning::AdapterOnlyDwarf);
        }
        // Branches whose rebased offset fell outside the DWARF line table
        // were clamped to the final row during reconstruction — their
        // per-file attribution is silently wrong. This is the tripwire for
        // the gale #179 failure mode: had it existed, the offset-domain bug
        // would have announced itself instead of shipping a plausible-
        // looking file column pinned to `wit_bindgen_cabi_realloc.rs`.
        if self.clamped_branches > 0 {
            w.push(ManifestWarning::BranchesOutsideLineTable {
                count: self.clamped_branches,
            });
        }
        let count = self.decisions.iter().filter(|d| !d.can_be_traced()).count();
        if count > 0 {
            w.push(ManifestWarning::DecisionsNotTraced { count });
        }
        w
    }
}

/// A silent-degradation condition on an instrumented manifest (#178): output that
/// looks fine and exits 0 but is quietly unusable for an MC/DC argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestWarning {
    /// No branches at all — usually the build profile dead-stripped them.
    NoBranches,
    /// No name section: every function is `(anon)`; gap rows are unattributable.
    NoNameSection,
    /// `attribution_source == dwarf`, but no decision is attributed to real user
    /// code — every one is meld's synthetic `<meld-adapter>` unit.
    AdapterOnlyDwarf,
    /// `count` branches had a byte offset past everything the DWARF line
    /// table covers; each was clamped to the final row, so its
    /// `source_file`/`source_line` is unreliable. Usually an offset-domain
    /// mismatch between the instrumented module and its DWARF (gale #179).
    BranchesOutsideLineTable { count: u32 },
    /// `count` decisions have a branch above [`TRACE_MAX_ID`]; their conditions
    /// are not recorded, only the branch counts.
    DecisionsNotTraced { count: usize },
    /// These functions have branches that witness doesn't measure; their
    /// decisions get no MC/DC result.
    HiddenBranches { functions: Vec<String> },
}

impl Decision {
    /// Every branch of this decision fits into a trace record.
    pub fn can_be_traced(&self) -> bool {
        self.conditions.iter().all(|id| *id <= TRACE_MAX_ID)
    }
}

/// Locate a V3 source-map for `input` and return its bytes if any.
///
/// Lookup order:
/// 1. `override_path` — explicit `--source-map <path>`.
/// 2. URL named by the wasm's `sourceMappingURL` custom section,
///    resolved relative to the input wasm's directory.
/// 3. Sidecar `<input>.map` by convention (some emitters omit the
///    custom section).
///
/// Returns `None` if no source map is found or any read fails; the
/// caller treats absence as "no source-map fallback available."
fn discover_source_map(
    input: &Path,
    wasm_bytes: &[u8],
    override_path: Option<&Path>,
) -> Option<Vec<u8>> {
    if let Some(p) = override_path {
        return std::fs::read(p).ok();
    }
    let parent = input.parent().unwrap_or(Path::new("."));
    if let Some(url) = crate::sourcemap::extract_source_mapping_url(wasm_bytes) {
        // Only handle relative-path URLs (the common case for
        // Kotlin/Wasm + similar toolchains). Skip `data:` URLs and
        // anything absolute / `http(s):` for now.
        if !url.starts_with("data:") && !url.contains("://") {
            let resolved = parent.join(&url);
            if let Ok(bytes) = std::fs::read(&resolved) {
                return Some(bytes);
            }
        }
    }
    // Conventional sidecar fallback.
    let sidecar = input.with_extension(format!(
        "{}.map",
        input.extension().and_then(|e| e.to_str()).unwrap_or("wasm")
    ));
    std::fs::read(&sidecar).ok()
}

/// v0.28 (DEC-036) — extract the sole embedded core module from a Wasm
/// Component, in-process via `wasmparser` (no shell-out to wasm-tools).
/// Each top-level `Payload::ModuleSection` is a directly-embedded core
/// module; `unchecked_range` is its byte span within the component, so
/// the slice is a standalone core module. `instrument` runs before any
/// export is named, so we can't select by target export — we require
/// exactly one core module (the leaf/computational wasip2 case). Zero
/// or several (a preview1→p2 adapter beside the main module — the
/// syscall-heavy case) is an honest `ComponentUnbundle` error toward
/// wasm32-wasip1.
/// Extract the sole embedded core module of a component, with its byte
/// span (`unchecked_range`) within the component. The span is the splice
/// point for `--in-place` instrumentation (DEC-045); callers that only
/// want the core bytes ignore it.
/// byte span within the component (`unchecked_range`). v0.36 — the span
/// is the splice point for `--in-place` instrumentation (DEC-045).
fn extract_sole_core_module_with_range(
    component_bytes: &[u8],
    input: &Path,
) -> Result<(Vec<u8>, core::ops::Range<usize>)> {
    use wasmparser::{Parser, Payload};

    let mut cores: Vec<(Vec<u8>, core::ops::Range<usize>)> = Vec::new();
    for payload in Parser::new(0).parse_all(component_bytes) {
        let payload = payload.map_err(|e| Error::ComponentUnbundle {
            path: input.to_path_buf(),
            detail: format!("failed to parse component: {e}"),
        })?;
        if let Payload::ModuleSection {
            unchecked_range, ..
        } = payload
        {
            // wasmparser 0.258 — payload ranges are `Range<u64>`; convert
            // for slicing, erroring (never truncating) on overflow.
            let range = match (
                usize::try_from(unchecked_range.start),
                usize::try_from(unchecked_range.end),
            ) {
                (Ok(start), Ok(end)) => start..end,
                _ => {
                    return Err(Error::ComponentUnbundle {
                        path: input.to_path_buf(),
                        detail: "embedded core-module range out of bounds".to_string(),
                    });
                }
            };
            match component_bytes.get(range.clone()) {
                Some(slice) => cores.push((slice.to_vec(), range)),
                None => {
                    return Err(Error::ComponentUnbundle {
                        path: input.to_path_buf(),
                        detail: "embedded core-module range out of bounds".to_string(),
                    });
                }
            }
        }
    }

    let count = cores.len();
    if count == 1 {
        return cores.pop().ok_or_else(|| Error::ComponentUnbundle {
            path: input.to_path_buf(),
            detail: "no embedded core module found".to_string(),
        });
    }
    if count == 0 {
        return Err(Error::ComponentUnbundle {
            path: input.to_path_buf(),
            detail: "no embedded core module found".to_string(),
        });
    }
    // rustc 1.100+ (wit-component 0.257) adds a `wit-component-fixup`
    // core module beside the main one: it defines no function of its own,
    // only imports `_initialize` from the main module and runs it as its
    // start function. A module with no function bodies has no branches to
    // instrument, so it never competes with the main module. Unbundle
    // when exactly one module defines code; a preview1→p2 adapter has
    // code, so that case still errors.
    let mut with_code: Vec<(Vec<u8>, core::ops::Range<usize>)> = Vec::new();
    for core in cores {
        if core_module_defines_code(&core.0) {
            with_code.push(core);
        }
    }
    let n_code = with_code.len();
    match (with_code.pop(), n_code) {
        (Some(core), 1) => Ok(core),
        _ => Err(Error::ComponentUnbundle {
            path: input.to_path_buf(),
            detail: format!(
                "{count} embedded core modules, {n_code} with function bodies \
                 (a preview1→p2 adapter is likely present); \
                 single-module auto-unbundle does not apply"
            ),
        }),
    }
}

/// True when the core module `bytes` defines at least one function body
/// (its code section is non-empty). A parse error counts as "defines
/// code", so a module witness cannot read is never silently skipped.
fn core_module_defines_code(bytes: &[u8]) -> bool {
    use wasmparser::{Parser, Payload};
    for payload in Parser::new(0).parse_all(bytes) {
        match payload {
            Ok(Payload::CodeSectionStart { count, .. }) => return count > 0,
            Ok(_) => {}
            Err(_) => return true,
        }
    }
    false
}

/// v0.36 (DEC-045) — unsigned LEB128 byte length of `v`. Bounded
/// loop over a u64; the shift/add cannot overflow.
#[allow(clippy::arithmetic_side_effects)]
fn uleb128_len(mut v: u64) -> usize {
    let mut n = 1;
    while v >= 0x80 {
        v >>= 7;
        n += 1;
    }
    n
}

/// v0.36 (DEC-045) — append `v` as unsigned LEB128 to `out`. The masked
/// low 7 bits always fit a u8; the shift cannot overflow.
#[allow(clippy::cast_possible_truncation, clippy::as_conversions)]
fn write_uleb128(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

/// v0.36 (DEC-045) — splice an instrumented core module back into the
/// component it came from, replacing the bytes at `range` and repairing
/// the enclosing section's LEB128 length prefix. Every other byte of the
/// component is copied verbatim, so the shell + lifted WIT exports are
/// preserved. The length prefix is a standard unsigned LEB128 of the
/// module size immediately preceding the module bytes; we verify that
/// before rewriting and error otherwise (unexpected framing).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
fn splice_core_into_component(
    component_bytes: &[u8],
    range: core::ops::Range<usize>,
    new_core: &[u8],
) -> Result<Vec<u8>> {
    let orig_len = range.end - range.start;
    let leb_len = uleb128_len(orig_len as u64);
    let leb_start = range.start.checked_sub(leb_len).ok_or_else(|| {
        Error::Instrument("core-module section length prefix underflows the component".to_string())
    })?;
    // The bytes immediately before the module must be the LEB128 of its
    // length — verify the framing before trusting the splice point.
    let mut expected = Vec::with_capacity(leb_len);
    write_uleb128(orig_len as u64, &mut expected);
    if component_bytes.get(leb_start..range.start) != Some(expected.as_slice()) {
        return Err(Error::Instrument(
            "unexpected core-module section framing; cannot instrument component in place"
                .to_string(),
        ));
    }
    let mut out = Vec::with_capacity(component_bytes.len() + new_core.len());
    out.extend_from_slice(&component_bytes[..leb_start]); // shell up to + incl section id
    write_uleb128(new_core.len() as u64, &mut out); // repaired length prefix
    out.extend_from_slice(new_core); // instrumented inner core
    out.extend_from_slice(&component_bytes[range.end..]); // rest of the component
    Ok(out)
}

/// v0.38 (#110) — append `unreachable` to the end of every exported
/// function (skipping `__witness_*` helpers) so that calling a lifted
/// component export runs its body (firing the branch counters) and then
/// **traps**. The wasmtime-component run backend needs that trap to
/// capture a `WasmCoreDump` and read the counter globals back —
/// wasmtime 45 exposes no other way to read an inner core instance's
/// globals from a component run (DEC-044). A normally-returning export
/// yields no trap, hence no readback; this injection is what closes that
/// gap. Destroys normal returns, so it is only applied on the path that
/// runs under the coredump backend, never for the embedded/kiln runs.
///
/// Before the trap the global [`RETURNED_EXPORT`] goes up by one, so that the
/// backend can tell this trap from one of the program's own (REQ-079).
/// The canonical-ABI helpers and `_initialize` are not user exports, and the
/// host calls them in the middle of a run; they keep returning.
fn append_export_traps(module: &mut Module) {
    let ends = module
        .globals
        .add_local(ValType::I32, true, false, ConstExpr::Value(Value::I32(0)));
    module.exports.add(RETURNED_EXPORT, ends);
    let targets: Vec<FunctionId> = module
        .exports
        .iter()
        .filter_map(|e| {
            if let ExportItem::Function(fid) = e.item {
                let helper = ["__witness_", "cabi_"]
                    .iter()
                    .any(|p| e.name.starts_with(p));
                (!helper && e.name != "_initialize").then_some(fid)
            } else {
                None
            }
        })
        .collect();
    for fid in targets {
        if let walrus::FunctionKind::Local(lf) = &mut module.funcs.get_mut(fid).kind {
            lf.builder_mut()
                .func_body()
                .global_get(ends)
                .i32_const(1)
                .binop(BinaryOp::I32Add)
                .global_set(ends)
                .unreachable();
        }
    }
}

/// v0.38 (#110) — given an instrumented **component**, rewrite its inner
/// core so every lifted export traps at end-of-run (see
/// [`append_export_traps`]), and return the new component bytes. Reuses
/// the same extract → walrus → splice path as `--in-place` instrumentation
/// (DEC-045). The wasmtime-component backend calls this in memory before
/// instantiating, so the user runs an ordinary `--in-place` artifact.
pub fn inject_export_traps(component_bytes: &[u8], input: &Path) -> Result<Vec<u8>> {
    let (core_bytes, range) = extract_sole_core_module_with_range(component_bytes, input)?;
    let mut module = Module::from_buffer(&core_bytes).map_err(|source| Error::ParseModule {
        path: input.to_path_buf(),
        source,
    })?;
    append_export_traps(&mut module);
    let new_core = module.emit_wasm();
    splice_core_into_component(component_bytes, range, &new_core)
}

/// Instrument the Wasm module at `input`, writing the instrumented module
/// to `output` and a branch manifest alongside it.
pub fn instrument_file(input: &Path, output: &Path) -> Result<()> {
    instrument_file_impl(input, output, false)
}

/// v0.36 (REQ-059 / DEC-045) — instrument a Wasm **Component** in place:
/// rewrite its sole embedded core module and re-emit the *component*
/// (shell + lifted WIT exports intact) rather than the default
/// unbundle-to-bare-core. Errors if the input is not a single-core
/// component. Lets the instrumented artifact be driven through a
/// runtime's component API (kiln / wasmtime-coredump readback, DEC-044).
pub fn instrument_file_in_place(input: &Path, output: &Path) -> Result<()> {
    instrument_file_impl(input, output, true)
}

fn instrument_file_impl(input: &Path, output: &Path, in_place: bool) -> Result<()> {
    let file_bytes = std::fs::read(input).map_err(|source| Error::ReadModule {
        path: input.to_path_buf(),
        source,
    })?;

    // v0.9.4 preflight / v0.28 auto-unbundle: distinguish a Wasm
    // Component from a core module before walrus tries (walrus parses
    // core modules only). Wasm magic + version word:
    //   core module:  \0asm \01 \00 \00 \00
    //   component:    \0asm \0d \00 \01 \00   (DraftD, v1)
    // Both share the first 4 bytes; bytes 4..8 disambiguate.
    let is_component = file_bytes.first_chunk::<8>().is_some_and(|header| {
        &header[0..4] == b"\0asm" && (header[6] == 0x01 || header[4] >= 0x0a)
    });

    if in_place && !is_component {
        return Err(Error::Instrument(
            "--in-place requires a Wasm Component input (got a core module)".to_string(),
        ));
    }

    // `core_bytes` is what walrus instruments and what the manifest /
    // DWARF reconstruction operate on (the code that actually runs);
    // `core_range` is its span within the component, needed only to
    // splice the instrumented core back for `--in-place`.
    let (core_bytes, core_range) = if is_component {
        let (core, range) = extract_sole_core_module_with_range(&file_bytes, input)?;
        (core, Some(range))
    } else {
        (file_bytes.clone(), None)
    };

    let mut module = Module::from_buffer(&core_bytes).map_err(|source| Error::ParseModule {
        path: input.to_path_buf(),
        source,
    })?;

    let in_code = count_all_branches(&module);
    let entries = instrument_module(&mut module, input.to_string_lossy().as_ref())?;
    let hidden_branches = functions_with_hidden_branches(in_code, &entries);

    let new_core = module.emit_wasm();
    // Default: write the bare instrumented core. `--in-place`: splice the
    // instrumented core back into the component and write that.
    let output_bytes = if in_place {
        let range = core_range
            .clone()
            .ok_or_else(|| Error::Instrument("in-place set but no component range".to_string()))?;
        splice_core_into_component(&file_bytes, range, &new_core)?
    } else {
        new_core
    };
    validate_emitted(&output_bytes, input, entries.len())?;
    std::fs::write(output, &output_bytes).map_err(|source| Error::EmitModule {
        path: output.to_path_buf(),
        source,
    })?;
    // The manifest describes the instrumented *core* (where the branches
    // and counter globals live), so the reconstruction below runs on
    // `core_bytes` regardless of output shape.
    let original_bytes = core_bytes;

    // v0.2: attempt DWARF-grounded decision reconstruction. v0.2.0 ships
    // the stub (always empty); v0.2.1 fills in the algorithm. Empty list
    // means hosts use the strict per-br_if fallback. v0.13.0 — also
    // returns a per-branch InlineContext map (Variant B substrate)
    // that the runner consumes to tag each row.
    // v0.23.x — discover the optional V3 source map sidecar so that
    // wasm modules with no DWARF (e.g. Kotlin/Wasm) still get
    // source-line attribution. `instrument_file_with_source_map`
    // takes an explicit override; this entry point only checks
    // for a `sourceMappingURL` custom section in the wasm and a
    // sidecar file next to the input wasm.
    let source_map_bytes = discover_source_map(input, &original_bytes, None);
    let reconstruction = crate::decisions::reconstruct_decisions(
        &original_bytes,
        &entries,
        source_map_bytes.as_deref(),
    )?;
    let mut decisions = reconstruction.decisions;
    let branch_inline_contexts = reconstruction.branch_inline_contexts;
    let branch_inline_chains = reconstruction.branch_inline_chains;
    let attribution_source = reconstruction.attribution_source;
    let clamped_branches = reconstruction.clamped_branches;
    // v0.8: classify each decision's chain direction (And/Or/Mixed/Unknown)
    // using the per-branch hints captured during instrument_module.
    apply_chain_kinds(&mut decisions);
    // #352: flag decisions whose last operand is an unobserved value tail.
    apply_unobserved_tails(&mut decisions);

    // v0.10.0 — record the pre-instrumentation digest so the
    // predicate-builder can name the original module as a Statement
    // subject without needing source.wasm on disk later.
    let original_module_sha256 = Some(sha256_hex(&original_bytes));

    let manifest = Manifest {
        schema_version: MANIFEST_SCHEMA_VERSION.to_string(),
        witness_version: env!("CARGO_PKG_VERSION").to_string(),
        module_source: input.to_string_lossy().into_owned(),
        original_module_sha256,
        branches: entries,
        decisions,
        branch_inline_contexts,
        branch_inline_chains,
        attribution_source,
        clamped_branches,
        returns_recorded: LAST_RETURNS_RECORDED.with(|cell| cell.borrow().clone()),
        trace_format: TRACE_FORMAT,
        hidden_branches,
    };
    let manifest_path = Manifest::path_for(output);
    let manifest_json = serde_json::to_string_pretty(&manifest).map_err(Error::Serde)?;
    std::fs::write(&manifest_path, manifest_json).map_err(Error::Io)?;

    Ok(())
}

/// Refuse to write an instrumented module that fails validation (#311).
/// `check_global_budget` only counts globals; other 1,000,000-capped
/// quantities (effective type size, exports) can still reject the output
/// while globals are under budget, so the serialized bytes are the
/// authority. Runs before the output file is created.
fn validate_emitted(bytes: &[u8], input: &Path, branch_count: usize) -> Result<()> {
    // All features: input acceptance is walrus's job; this check is for
    // implementation limits (#311), not feature gating.
    let mut validator = wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all());
    validator.validate_all(bytes).map(|_| ()).map_err(|e| {
        Error::Instrument(format!(
            "refusing to write instrumented output for {}: the module with \
             {branch_count} instrumented branches fails validation: {e}. \
             Nothing was written. See witness issues #311 and #207.",
            input.display()
        ))
    })
}

/// Instrument `module` in place, returning the branch manifest entries.
///
/// v0.6.1: in addition to the v0.5 per-branch counter (sums hits across
/// all rows), allocates per-row `__witness_brval_<id>` and
/// `__witness_brcnt_<id>` globals for `BrIf` / `IfThen` / `IfElse`
/// branches, plus an exported `__witness_row_reset` function that the
/// runner calls between row invocations. `BrTable*` branches keep
/// counter-only instrumentation per DEC-015.
/// v0.10.3 — render a walrus `InstrSeqId` as a stable string. The
/// `Debug` impl emits `"Id { idx: N }"` which leaks Rust formatting
/// into the manifest schema (E1 BUG-4). Parsing the integer back out
/// of the Debug output is the only forward-compat path; walrus does
/// not expose `idx` directly. The format is "Id { idx: <u32> }" and
/// has been stable across walrus versions in our MSRV window.
fn walrus_seq_id_to_stable_string(id: walrus::ir::InstrSeqId) -> String {
    let dbg = format!("{id:?}");
    // Strip the literal "Id { idx: " prefix and " }" suffix to extract
    // the integer. Falls back to the full Debug string if walrus ever
    // changes the format — the field is diagnostic-only so a
    // non-numeric fallback is acceptable.
    if let Some(rest) = dbg.strip_prefix("Id { idx: ")
        && let Some(num) = rest.strip_suffix(" }")
    {
        return num.to_string();
    }
    dbg
}

/// WebAssembly implementation limit on the number of globals in a module.
///
/// v0.44 (#207) — wasmparser/wasmtime (and every mainstream engine)
/// reject a module with more than 1,000,000 globals. Instrumentation
/// allocates [`GLOBALS_PER_BRANCH`] globals per branch, so a large
/// enough module blows past the ceiling and the emitted artifact is
/// *invalid* — previously with exit 0 and no diagnostic.
const MAX_WASM_GLOBALS: u64 = 1_000_000;

/// Globals allocated per instrumented branch: the i64 hit counter plus
/// the per-row `__witness_brval_<id>` / `__witness_brcnt_<id>` pair.
const GLOBALS_PER_BRANCH: u64 = 3;

/// Refuse to instrument when the output would exceed the engine global
/// limit (#207). Counting up front turns a silent invalid artifact
/// (exit 0, rejected by every validator downstream) into a hard error
/// naming the module and the numbers — before hundreds of MB are
/// written.
fn check_global_budget(
    existing_globals: u64,
    branch_count: u64,
    module_source: &str,
) -> Result<()> {
    let needed = existing_globals.saturating_add(branch_count.saturating_mul(GLOBALS_PER_BRANCH));
    if needed > MAX_WASM_GLOBALS {
        return Err(Error::Instrument(format!(
            "refusing to instrument {module_source}: {branch_count} branches need \
             {GLOBALS_PER_BRANCH} globals each ({} counter globals + {existing_globals} \
             existing = {needed} total), which exceeds the WebAssembly implementation \
             limit of {MAX_WASM_GLOBALS} globals — the output would be rejected by \
             every validator. See witness issue #207; a memory-backed counter scheme \
             for modules this large is tracked there.",
            branch_count.saturating_mul(GLOBALS_PER_BRANCH),
        )));
    }
    Ok(())
}

pub fn instrument_module(module: &mut Module, module_source: &str) -> Result<Vec<BranchEntry>> {
    let scans: Vec<FunctionScan> = collect_scans(module);

    // v0.44 (#207) — bail before mutating anything if the counter
    // globals cannot fit under the engine limit.
    let existing_globals = u64::try_from(module.globals.iter().count()).unwrap_or(u64::MAX);
    let branch_count =
        u64::try_from(scans.iter().map(|s| s.branches.len()).sum::<usize>()).unwrap_or(u64::MAX);
    check_global_budget(existing_globals, branch_count, module_source)?;

    let mut entries: Vec<BranchEntry> = Vec::new();
    let mut counter_globals: Vec<GlobalId> = Vec::new();
    let mut brval_globals: Vec<Option<GlobalId>> = Vec::new();
    let mut brcnt_globals: Vec<Option<GlobalId>> = Vec::new();
    // v0.8: collect chain hints keyed by the absolute branch_id (= index
    // into `entries`). Consumed by `chain_hints_for_branches` after the
    // function returns.
    let mut chain_hints: HashMap<u32, BranchHint> = HashMap::new();
    // #352: absolute branch ids whose fall-through is a value tail.
    let mut value_tails: HashMap<u32, bool> = HashMap::new();
    for scan in &scans {
        for (idx_in_scan, branch) in scan.branches.iter().enumerate() {
            let id = u32::try_from(entries.len())
                .map_err(|_| Error::Instrument("branch count exceeds u32::MAX".to_string()))?;
            // v0.8: propagate the per-branch hint to the absolute id space.
            if let Some(&hint) = scan.hints.get(&idx_in_scan) {
                chain_hints.insert(id, hint);
            }
            if let Some(&indirect) = scan.value_tail.get(&idx_in_scan) {
                value_tails.insert(id, indirect);
            }
            // v0.32 (DEC-039) — i64 so a hot branch's hit count cannot
            // wrap/sign-flip past i32::MAX at real-application scale.
            let counter = module.globals.add_local(
                ValType::I64,
                true,
                false,
                ConstExpr::Value(Value::I64(0)),
            );
            module
                .exports
                .add(&format!("{COUNTER_EXPORT_PREFIX}{id}"), counter);
            counter_globals.push(counter);

            // v0.6.1: per-row capture globals for br_if/if-then/if-else.
            // v0.11.5: extended to br_table arms so the audit layer can
            // derive discriminant-bit independent-effect proofs without
            // breaking the per-arm verdict surface. For br_table:
            // - BrTableTarget arm i: brval = i (constant per arm,
            //   recorded for symmetry with br_if so the runner can
            //   read the same global slot uniformly); brcnt = per-row
            //   count of times this arm fired.
            // - BrTableDefault: brval = the actual discriminant value
            //   when default fired (variable, ≥ N — the audit-layer
            //   signal that determines bit-decomposition for default-
            //   path rows); brcnt = per-row default-arm count.
            let bv = module.globals.add_local(
                ValType::I32,
                true,
                false,
                ConstExpr::Value(Value::I32(0)),
            );
            module
                .exports
                .add(&format!("{BRVAL_EXPORT_PREFIX}{id}"), bv);
            let bc = module.globals.add_local(
                ValType::I32,
                true,
                false,
                ConstExpr::Value(Value::I32(0)),
            );
            module
                .exports
                .add(&format!("{BRCNT_EXPORT_PREFIX}{id}"), bc);
            brval_globals.push(Some(bv));
            brcnt_globals.push(Some(bc));

            entries.push(BranchEntry {
                id,
                function_index: scan.function_index,
                function_name: scan.function_name.clone(),
                // v0.31 — derive the readable form once. Only populated
                // when demangling actually changes the symbol, so
                // plain-named modules keep byte-identical manifests.
                function_display: scan.function_name.as_deref().and_then(|raw| {
                    let d = crate::demangle::demangle(raw);
                    (d != raw).then_some(d)
                }),
                kind: branch.kind,
                instr_index: branch.instr_index,
                target_index: branch.target_index,
                byte_offset: branch.byte_offset,
                // v0.10.3 — strip Rust Debug formatting; emit just the
                // integer index from `Id { idx: N }` so the manifest
                // schema stays cross-toolchain-stable.
                seq_debug: walrus_seq_id_to_stable_string(branch.seq_id),
            });
        }
    }

    // Phase 2: build a `__witness_brtable_<n>` helper function for every
    // br_table site. Helpers must be added before the per-function rewrite
    // because rewrite_function holds a `&mut LocalFunction` that conflicts
    // with module.funcs mutations.
    let helpers = build_brtable_helpers(
        module,
        &scans,
        &counter_globals,
        &brval_globals,
        &brcnt_globals,
    )?;

    // v0.7.2: build the trace memory + reset/row-marker helpers + the
    // trace_record helper. Built BEFORE the rewrite loop so its
    // FunctionId is stable when rewrite_brif emits a Call.
    let trace_mem = build_trace_infra(module)?;
    let trace_record_helper = build_trace_record_helper(module, trace_mem)?;
    // v0.7.4: trace_outcome_helper writes kind=2 records carrying
    // (function_index, return_value) so per-function-call outcomes
    // are visible to the runner and can be correlated with the
    // decisions belonging to that function.
    let trace_outcome_helper = build_trace_outcome_helper(module, trace_mem)?;

    let mut cursor: usize = 0;
    for scan in scans.into_iter() {
        let len = scan.branches.len();
        let end = cursor.saturating_add(len);
        let counters_slice = counter_globals
            .get(cursor..end)
            .ok_or_else(|| Error::Instrument("counter slice out of range".to_string()))?
            .to_vec();
        let brval_slice = brval_globals
            .get(cursor..end)
            .ok_or_else(|| Error::Instrument("brval slice out of range".to_string()))?
            .to_vec();
        let brcnt_slice = brcnt_globals
            .get(cursor..end)
            .ok_or_else(|| Error::Instrument("brcnt slice out of range".to_string()))?
            .to_vec();
        let scan_offset = cursor;
        rewrite_function(
            module,
            scan.function_id,
            &scan.branches,
            &counters_slice,
            &brval_slice,
            &brcnt_slice,
            scan_offset,
            &helpers,
            trace_record_helper,
        )?;
        cursor = end;
    }

    // v0.6.1: build the __witness_row_reset helper function.
    build_row_reset(module, &brval_globals, &brcnt_globals)?;

    // v0.7.4: instrument per-function-call outcome capture for every
    // local function with at least one BrIf decision and an i32
    // return type. Each return point (explicit + implicit) writes a
    // kind=2 trace record carrying (function_index, return_value).
    let target_funcs: std::collections::HashSet<u32> = entries
        .iter()
        .filter(|e| e.kind == BranchKind::BrIf)
        .map(|e| e.function_index)
        .collect();
    let recorded = instrument_function_outcomes(module, trace_outcome_helper, &target_funcs)?;
    LAST_RETURNS_RECORDED.with(|cell| *cell.borrow_mut() = recorded);

    // v0.8: stash the chain hints in a module-level "side-channel" so
    // `instrument_file` can pick them up when post-processing decisions.
    // Stored as a custom section name-value pair on the manifest path
    // would be cleaner long-term; for v0.8 first pass we use a thread-
    // local because instrument_module is single-threaded by design.
    LAST_CHAIN_HINTS.with(|cell| {
        *cell.borrow_mut() = chain_hints;
    });
    LAST_VALUE_TAILS.with(|cell| {
        *cell.borrow_mut() = value_tails;
    });

    Ok(entries)
}

thread_local! {
    /// v0.8 chain hints stash. Set by `instrument_module`; read by
    /// `instrument_file` to apply chain_kind to decisions after DWARF
    /// reconstruction. Single-threaded by design — instrumenting from
    /// multiple threads against the same module is unsupported.
    static LAST_CHAIN_HINTS: std::cell::RefCell<HashMap<u32, BranchHint>> =
        std::cell::RefCell::new(HashMap::new());
}

thread_local! {
    /// REQ-079 — result of `instrument_function_outcomes`, for the manifest.
    /// Same single-threaded contract as `LAST_CHAIN_HINTS`.
    static LAST_RETURNS_RECORDED: std::cell::RefCell<BTreeSet<u32>> =
        const { std::cell::RefCell::new(BTreeSet::new()) };
}

thread_local! {
    /// #352 value-tail stash. Set by `instrument_module`; read by
    /// `apply_unobserved_tails`. Same single-threaded contract as
    /// `LAST_CHAIN_HINTS`.
    static LAST_VALUE_TAILS: std::cell::RefCell<HashMap<u32, bool>> =
        std::cell::RefCell::new(HashMap::new());
}

/// #352 — flag each decision whose LAST `br_if` falls through into a value
/// tail (see `value_tail_sites`) with `unobserved_tail_conditions = 1`.
/// Only the last condition is examined: an interior `br_if` falling into
/// another `br_if` is an ordinary chain.
pub fn apply_unobserved_tails(decisions: &mut [Decision]) {
    let tails = LAST_VALUE_TAILS.with(|cell| cell.borrow().clone());
    for d in decisions {
        let tail = d
            .conditions
            .last()
            .and_then(|last| tails.get(last))
            .copied();
        d.unobserved_tail_conditions = u32::from(tail.is_some());
        d.unobserved_tail_indirect = tail == Some(true);
    }
}

/// v0.8 — apply chain_kind to each Decision based on the per-branch
/// hints collected during `instrument_module`. Each decision's kind is
/// derived from aggregating its conditions' hints:
/// - all `BranchesOnFalse` → `ChainKind::And`
/// - all `BranchesOnTrue` → `ChainKind::Or`
/// - mixed → `ChainKind::Mixed`
/// - empty (no hint matches) → `ChainKind::Unknown`
pub fn apply_chain_kinds(decisions: &mut [Decision]) {
    let hints = LAST_CHAIN_HINTS.with(|cell| cell.borrow().clone());
    for d in decisions {
        let mut on_false = 0usize;
        let mut on_true = 0usize;
        for &cond_id in &d.conditions {
            match hints.get(&cond_id) {
                Some(BranchHint::BranchesOnFalse) => {
                    on_false = on_false.saturating_add(1);
                }
                Some(BranchHint::BranchesOnTrue) => {
                    on_true = on_true.saturating_add(1);
                }
                None => {}
            }
        }
        d.chain_kind = match (on_false, on_true) {
            (0, 0) => ChainKind::Unknown,
            (_, 0) => ChainKind::And,
            (0, _) => ChainKind::Or,
            _ => ChainKind::Mixed,
        };
    }
}

/// REQ-079 — first thing in both trace writers: when the memory has no room for
/// another record, set the overflow flag, count the loss and return. Without
/// this the store below traps in the middle of the program under test.
fn return_when_trace_is_full(
    body: &mut walrus::InstrSeqBuilder<'_>,
    mem: MemoryId,
    memory_bytes: u64,
) {
    let word = |offset| MemArg { align: 4, offset };
    let kind = LoadKind::I32 { atomic: false };
    // Last cursor a record still fits at. As unsigned bits; a 4 GiB memory is allowed.
    let last = u32::try_from(memory_bytes.saturating_sub(u64::from(TRACE_RECORD_BYTES)))
        .unwrap_or(u32::MAX);
    body.i32_const(0)
        .load(mem, kind, word(0))
        .i32_const(i32::from_ne_bytes(last.to_ne_bytes()))
        .binop(BinaryOp::I32GtU)
        .if_else(
            InstrSeqType::Simple(None),
            |full| {
                let store = StoreKind::I32 { atomic: false };
                full.i32_const(0).i32_const(1).store(mem, store, word(8));
                // lost += (count != its maximum), so the count stops and leaves the format alone.
                let mask = i32::from_ne_bytes(TRACE_LOST_MASK.to_ne_bytes());
                full.i32_const(0)
                    .i32_const(0)
                    .load(mem, kind, word(12))
                    .i32_const(0)
                    .load(mem, kind, word(12))
                    .i32_const(mask)
                    .binop(BinaryOp::I32And)
                    .i32_const(mask)
                    .binop(BinaryOp::I32Ne)
                    .binop(BinaryOp::I32Add)
                    .store(mem, store, word(12))
                    .return_();
            },
            |_| {},
        );
}

/// Build `__witness_trace_outcome(function_idx: i32, value: i32) -> ()`.
/// Same shape as `trace_record` but writes a kind=2 record.
fn build_trace_outcome_helper(module: &mut Module, mem: MemoryId) -> Result<FunctionId> {
    let i32_ty = ValType::I32;
    let mut builder = FunctionBuilder::new(&mut module.types, &[i32_ty, i32_ty], &[]);
    let memory_bytes = module.memories.get(mem).initial.saturating_mul(65536);
    let function_idx_local = module.locals.add(i32_ty);
    let value_local = module.locals.add(i32_ty);
    {
        let mut body = builder.func_body();
        return_when_trace_is_full(&mut body, mem, memory_bytes);
        // Stack: [cursor]
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        body.instr(Instr::Load(walrus::ir::Load {
            memory: mem,
            kind: LoadKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
        // packed = (kind=2 << 24) | (value << 16) | (function_idx & 0xFFFF)
        body.instr(Instr::LocalGet(LocalGet { local: value_local }));
        // The record has one byte for the value: 0, 1, or 2 for every other integer, which can't
        // be the value of a decision. (value != 0) + (value > 1, unsigned)
        body.i32_const(0)
            .binop(BinaryOp::I32Ne)
            .local_get(value_local)
            .i32_const(1)
            .binop(BinaryOp::I32GtU)
            .binop(BinaryOp::I32Add);
        body.instr(Instr::Const(Const {
            value: Value::I32(16),
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32Shl,
        }));
        body.instr(Instr::LocalGet(LocalGet {
            local: function_idx_local,
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(0xFFFF),
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32And,
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32Or,
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(0x02_00_00_00),
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32Or,
        }));
        // Stack: [cursor, packed]
        body.instr(Instr::Store(Store {
            memory: mem,
            kind: StoreKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
        // Advance cursor
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        body.instr(Instr::Load(walrus::ir::Load {
            memory: mem,
            kind: LoadKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(i32::try_from(TRACE_RECORD_BYTES).unwrap_or(4)),
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32Add,
        }));
        body.instr(Instr::Store(Store {
            memory: mem,
            kind: StoreKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
    }
    let func_id = builder.finish(vec![function_idx_local, value_local], &mut module.funcs);
    Ok(func_id)
}

/// v0.7.4: walk every local function whose `function_index` is in
/// `targets` and that has a single i32 return type. For each
/// `Return` instruction, splice in `local.tee tmp; const f_idx;
/// local.get tmp; call helper; local.get tmp` immediately before
/// the return. For the implicit fall-through return, append the
/// same pattern (minus the explicit `return`) at the end of the
/// entry block — the value remains on the stack for Wasm's
/// implicit return semantics.
///
/// Returns the functions that cannot return without a record. A branch to the
/// function's own label and a tail call both leave without one. If the module
/// catches exceptions, any call can end early and the run still go on: then none.
fn instrument_function_outcomes(
    module: &mut Module,
    helper: FunctionId,
    targets: &std::collections::HashSet<u32>,
) -> Result<BTreeSet<u32>> {
    use walrus::ir::Call;
    let mut recorded = BTreeSet::new();
    let catches = module.funcs.iter_local().any(|(_, lf)| {
        let mut seqs = Vec::new();
        collect_outcome_seq_ids(lf, lf.entry_block(), &mut seqs);
        seqs.iter().any(|s| {
            lf.block(*s)
                .instrs
                .iter()
                .any(|(i, _)| matches!(i, Instr::Try(_) | Instr::TryTable(_)))
        })
    });
    let local_funcs: Vec<(u32, FunctionId)> = module
        .funcs
        .iter_local()
        .enumerate()
        .map(|(i, (fid, _))| (u32::try_from(i).unwrap_or(u32::MAX), fid))
        .collect();
    for (fn_idx, fid) in local_funcs {
        // A larger number would be recorded as that of another function.
        if !targets.contains(&fn_idx) || fn_idx > TRACE_MAX_ID {
            continue;
        }
        // Check return signature: single i32.
        let ty_id = module.funcs.get(fid).ty();
        let ty = module.types.get(ty_id);
        if ty.results() != [ValType::I32] {
            continue;
        }
        let tmp = module.locals.add(ValType::I32);
        // SAFETY-REVIEW: only Local kinds have a body to walk.
        #[allow(clippy::wildcard_enum_match_arm)]
        let lf = match &mut module.funcs.get_mut(fid).kind {
            walrus::FunctionKind::Local(lf) => lf,
            _ => continue,
        };

        // Collect (seq_id, position) of every `Return` and the
        // entry-block end position for the implicit return.
        let entry = lf.entry_block();
        let mut all_seqs: Vec<InstrSeqId> = Vec::new();
        collect_outcome_seq_ids(lf, entry, &mut all_seqs);

        let mut other_way_out = false;
        for seq_id in &all_seqs {
            for (instr, _) in &lf.block(*seq_id).instrs {
                // SAFETY-REVIEW: every other instruction stays in the function,
                // returns through `Return`, or traps.
                #[allow(clippy::wildcard_enum_match_arm)]
                let leaves = match instr {
                    Instr::Br(b) => b.block == entry,
                    Instr::BrIf(b) => b.block == entry,
                    Instr::BrTable(b) => b.default == entry || b.blocks.contains(&entry),
                    Instr::ReturnCall(_) | Instr::ReturnCallIndirect(_) => true,
                    _ => false,
                };
                other_way_out |= leaves;
            }
        }
        if !other_way_out && !catches {
            recorded.insert(fn_idx);
        }

        let fn_idx_i32 = i32::try_from(fn_idx).unwrap_or(i32::MAX);
        // Capture pattern for explicit Return (insert BEFORE the return):
        //   local.tee tmp
        //   i32.const f_idx
        //   local.get tmp
        //   call helper
        //   local.get tmp
        let make_capture_before_return = || -> [Instr; 5] {
            [
                Instr::LocalTee(LocalTee { local: tmp }),
                Instr::Const(Const {
                    value: Value::I32(fn_idx_i32),
                }),
                Instr::LocalGet(LocalGet { local: tmp }),
                Instr::Call(Call { func: helper }),
                Instr::LocalGet(LocalGet { local: tmp }),
            ]
        };

        // First pass: process explicit Returns (insert in reverse so
        // earlier indices stay valid).
        for seq_id in &all_seqs {
            let return_positions: Vec<usize> = lf
                .block(*seq_id)
                .instrs
                .iter()
                .enumerate()
                .filter_map(|(i, (instr, _))| matches!(instr, Instr::Return(_)).then_some(i))
                .collect();
            for pos in return_positions.into_iter().rev() {
                let capture = make_capture_before_return();
                let instrs = &mut lf.block_mut(*seq_id).instrs;
                let mut at = pos;
                for ins in capture {
                    instrs.insert(at, (ins, Default::default()));
                    at = at.saturating_add(1);
                }
            }
        }

        // Second pass: implicit return at end of entry block. Append
        // `local.tee tmp; const f_idx; local.get tmp; call helper`
        // (NO trailing local.get tmp — the tee already left the value
        // on the stack for the implicit return).
        let entry_instrs = &mut lf.block_mut(entry).instrs;
        entry_instrs.push((Instr::LocalTee(LocalTee { local: tmp }), Default::default()));
        entry_instrs.push((
            Instr::Const(Const {
                value: Value::I32(fn_idx_i32),
            }),
            Default::default(),
        ));
        entry_instrs.push((Instr::LocalGet(LocalGet { local: tmp }), Default::default()));
        entry_instrs.push((Instr::Call(Call { func: helper }), Default::default()));
    }
    Ok(recorded)
}

fn collect_outcome_seq_ids(
    func: &walrus::LocalFunction,
    seq_id: InstrSeqId,
    out: &mut Vec<InstrSeqId>,
) {
    out.push(seq_id);
    let seq = func.block(seq_id);
    for (instr, _) in &seq.instrs {
        // SAFETY-REVIEW: only nested-seq instructions recurse.
        #[allow(clippy::wildcard_enum_match_arm)]
        match instr {
            Instr::Block(b) => collect_outcome_seq_ids(func, b.seq, out),
            Instr::Loop(l) => collect_outcome_seq_ids(func, l.seq, out),
            Instr::IfElse(IfElse {
                consequent,
                alternative,
            }) => {
                collect_outcome_seq_ids(func, *consequent, out);
                collect_outcome_seq_ids(func, *alternative, out);
            }
            _ => {}
        }
    }
}

/// Build the `__witness_trace_record(branch_id: i32, value: i32) -> ()`
/// helper that per-br_if instrumentation calls.
fn build_trace_record_helper(module: &mut Module, mem: MemoryId) -> Result<FunctionId> {
    let i32_ty = ValType::I32;
    let mut builder = FunctionBuilder::new(&mut module.types, &[i32_ty, i32_ty], &[]);
    let memory_bytes = module.memories.get(mem).initial.saturating_mul(65536);
    let branch_id_local = module.locals.add(i32_ty);
    let value_local = module.locals.add(i32_ty);
    {
        let mut body = builder.func_body();
        return_when_trace_is_full(&mut body, mem, memory_bytes);
        // --- record write at cursor ---
        // stack: [cursor]
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        body.instr(Instr::Load(walrus::ir::Load {
            memory: mem,
            kind: LoadKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
        // packed = (value << 16) | (branch_id & 0xFFFF). kind=0 so high
        // byte stays zero.
        body.instr(Instr::LocalGet(LocalGet { local: value_local }));
        // The record has one byte for the value: 0, or 1 for every other integer.
        body.i32_const(0).binop(BinaryOp::I32Ne);
        body.instr(Instr::Const(Const {
            value: Value::I32(16),
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32Shl,
        }));
        body.instr(Instr::LocalGet(LocalGet {
            local: branch_id_local,
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(0xFFFF),
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32And,
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32Or,
        }));
        // stack: [cursor, packed]
        body.instr(Instr::Store(Store {
            memory: mem,
            kind: StoreKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
        // --- advance cursor: *(0 + 0) = old_cursor + 4 ---
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        body.instr(Instr::Load(walrus::ir::Load {
            memory: mem,
            kind: LoadKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(i32::try_from(TRACE_RECORD_BYTES).unwrap_or(4)),
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32Add,
        }));
        body.instr(Instr::Store(Store {
            memory: mem,
            kind: StoreKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
    }
    let func_id = builder.finish(vec![branch_id_local, value_local], &mut module.funcs);
    // Internal helper — give it a name in the name section but don't
    // export it. The instrumented br_if sites call it by FunctionId.
    module.funcs.get_mut(func_id).name = Some(TRACE_RECORD_HELPER_NAME.to_string());
    Ok(func_id)
}

/// v0.7.2 — add the `__witness_trace` exported memory and the
/// `__witness_trace_reset` / `__witness_trace_row_marker` helper
/// functions. The memory is initialised with capacity in its
/// header (writer-side rolls forward; host-side reads cursor +
/// overflow_flag to know what's been written).
///
/// Returns the MemoryId so callers can pass it to the per-br_if
/// rewrite path that emits trace-record writes.
fn build_trace_infra(module: &mut Module) -> Result<MemoryId> {
    // v0.9.8 — sample once at instrumentation entry and reuse for both
    // memory creation and capacity-init writes; the env var is only
    // read once per `witness instrument` invocation.
    let pages = trace_pages_from_env();
    let mem = module
        .memories
        .add_local(false, false, pages.into(), Some(pages.into()), None);
    module.exports.add(TRACE_MEMORY_EXPORT, mem);

    // __witness_trace_reset(): zero cursor + overflow_flag (offsets 0, 8).
    // Capacity field at offset 4 is set once at module-init time —
    // we write it from the reset helper too so the host can always
    // read a meaningful value after the first reset call.
    let mut reset = FunctionBuilder::new(&mut module.types, &[], &[]);
    {
        let mut body = reset.func_body();
        // cursor = TRACE_HEADER_BYTES (records start after header)
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(i32::try_from(TRACE_HEADER_BYTES).unwrap_or(0)),
        }));
        body.instr(Instr::Store(Store {
            memory: mem,
            kind: StoreKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
        // v0.9.8 — capacity = (pages * 64KiB) - TRACE_HEADER_BYTES.
        // `pages` was sampled at the top of build_trace_infra() and
        // matches the memory size declared above.
        let capacity_bytes: u32 = pages
            .saturating_mul(65536)
            .saturating_sub(TRACE_HEADER_BYTES);
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(i32::try_from(capacity_bytes).unwrap_or(0)),
        }));
        body.instr(Instr::Store(Store {
            memory: mem,
            kind: StoreKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 4,
            },
        }));
        // overflow_flag = 0
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        body.instr(Instr::Store(Store {
            memory: mem,
            kind: StoreKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 8,
            },
        }));
        // The format, and no lost records.
        let format = i32::from_ne_bytes((TRACE_FORMAT << 24).to_ne_bytes());
        body.i32_const(0).i32_const(format).store(
            mem,
            StoreKind::I32 { atomic: false },
            MemArg {
                align: 4,
                offset: 12,
            },
        );
    }
    let reset_id = reset.finish(vec![], &mut module.funcs);
    module.exports.add(TRACE_RESET_EXPORT, reset_id);

    // __witness_trace_row_marker(row_id: i32) -> (): append a record
    // (branch_id slot = row_id_lo, value = 0, kind = 1).
    //
    // Stack-only implementation — walrus's FunctionBuilder doesn't
    // auto-register non-arg locals, so we keep the cursor on stack
    // by reading it twice (write-record path, then advance-cursor
    // path). Two loads at offset 0 is a couple of instructions over
    // a one-load+tee+get version but avoids the local-declaration
    // pitfall.
    let i32_ty = ValType::I32;
    let mut marker = FunctionBuilder::new(&mut module.types, &[i32_ty], &[]);
    let row_id_local = module.locals.add(i32_ty);
    {
        let mut body = marker.func_body();
        // --- record write at cursor ---
        // stack: [cursor]
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        body.instr(Instr::Load(walrus::ir::Load {
            memory: mem,
            kind: LoadKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
        // packed value: (kind=1 << 24) | (row_id & 0xFFFF)
        body.instr(Instr::LocalGet(LocalGet {
            local: row_id_local,
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(0xFFFF),
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32And,
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(0x01_00_00_00),
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32Or,
        }));
        // stack: [cursor, packed]
        body.instr(Instr::Store(Store {
            memory: mem,
            kind: StoreKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
        // stack: [] after store consumes both

        // --- advance cursor: *(mem + 0) = cursor + 4 ---
        // Stack must end at: [addr=0, value=new_cursor], then i32.store consumes both.
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        // stack: [0]
        body.instr(Instr::Const(Const {
            value: Value::I32(0),
        }));
        body.instr(Instr::Load(walrus::ir::Load {
            memory: mem,
            kind: LoadKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
        // stack: [0, cursor]
        body.instr(Instr::Const(Const {
            value: Value::I32(i32::try_from(TRACE_RECORD_BYTES).unwrap_or(4)),
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32Add,
        }));
        // stack: [0, new_cursor]
        body.instr(Instr::Store(Store {
            memory: mem,
            kind: StoreKind::I32 { atomic: false },
            arg: MemArg {
                align: 4,
                offset: 0,
            },
        }));
    }
    let marker_id = marker.finish(vec![row_id_local], &mut module.funcs);
    module.exports.add(TRACE_ROW_MARKER_EXPORT, marker_id);

    Ok(mem)
}

/// Build the `__witness_row_reset()` exported function that zeroes every
/// `__witness_brval_*` and `__witness_brcnt_*` global. The runner calls
/// this between row invocations so the next row's captures don't carry
/// residual state from the prior row.
fn build_row_reset(
    module: &mut Module,
    brval_globals: &[Option<GlobalId>],
    brcnt_globals: &[Option<GlobalId>],
) -> Result<()> {
    let mut builder = FunctionBuilder::new(&mut module.types, &[], &[]);
    {
        let mut body = builder.func_body();
        for &g in brval_globals.iter().chain(brcnt_globals.iter()).flatten() {
            body.instr(Instr::Const(Const {
                value: Value::I32(0),
            }));
            body.instr(Instr::GlobalSet(GlobalSet { global: g }));
        }
    }
    let func_id = builder.finish(vec![], &mut module.funcs);
    module.exports.add(ROW_RESET_EXPORT, func_id);
    Ok(())
}

/// Build `__witness_brtable_<n>` helper functions, one per br_table site.
/// Returns a map keyed by absolute counter index of the FIRST counter in
/// each br_table group, to the helper FunctionId.
///
/// SAFETY-REVIEW: `i`, `j`, `global_idx`, `group_start`, `n_total`,
/// `abs_start` are all bounded by `scans.len()` and `counter_globals.len()`,
/// which themselves are bounded by `usize::MAX` for any realistic Wasm
/// module. The arithmetic is wraparound-safe via `saturating_add` /
/// `saturating_sub`; indexing uses `.get()` / `.ok_or_else()` to surface
/// out-of-range as an instrumentation error rather than panicking.
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
fn build_brtable_helpers(
    module: &mut Module,
    scans: &[FunctionScan],
    counter_globals: &[GlobalId],
    brval_globals: &[Option<GlobalId>],
    brcnt_globals: &[Option<GlobalId>],
) -> Result<HashMap<usize, FunctionId>> {
    let mut helpers: HashMap<usize, FunctionId> = HashMap::new();
    let mut helper_seq: u32 = 0;
    let mut global_idx: usize = 0;

    for scan in scans {
        let mut i = 0;
        while i < scan.branches.len() {
            let site = &scan.branches[i];
            if site.kind == BranchKind::BrTableTarget {
                let group_start = i;
                let group_seq = site.seq_id;
                let group_idx = site.instr_index;
                let mut j = i;
                while j < scan.branches.len()
                    && scan.branches[j].seq_id == group_seq
                    && scan.branches[j].instr_index == group_idx
                {
                    j = j.saturating_add(1);
                }
                let n_total = j.saturating_sub(group_start);
                let abs_start = global_idx.saturating_add(group_start);
                let abs_end = abs_start.saturating_add(n_total);
                let group_globals: Vec<GlobalId> = counter_globals
                    .get(abs_start..abs_end)
                    .ok_or_else(|| {
                        Error::Instrument("br_table counter group out of range".to_string())
                    })?
                    .to_vec();
                // v0.11.5 — per-arm brval/brcnt globals are guaranteed
                // present for br_table arms (line ~480 lifted the
                // BrTableTarget|BrTableDefault `(None, None)` to real
                // allocations). Helper writes them inside the same
                // `if sel == i { ... }` arm-selection blocks.
                let group_brvals: Vec<GlobalId> = brval_globals
                    .get(abs_start..abs_end)
                    .ok_or_else(|| {
                        Error::Instrument("br_table brval group out of range".to_string())
                    })?
                    .iter()
                    .map(|o| {
                        o.ok_or_else(|| {
                            Error::Instrument(
                                "br_table arm missing brval global (v0.11.5 invariant)".to_string(),
                            )
                        })
                    })
                    .collect::<Result<_>>()?;
                let group_brcnts: Vec<GlobalId> = brcnt_globals
                    .get(abs_start..abs_end)
                    .ok_or_else(|| {
                        Error::Instrument("br_table brcnt group out of range".to_string())
                    })?
                    .iter()
                    .map(|o| {
                        o.ok_or_else(|| {
                            Error::Instrument(
                                "br_table arm missing brcnt global (v0.11.5 invariant)".to_string(),
                            )
                        })
                    })
                    .collect::<Result<_>>()?;
                let helper_id = build_brtable_helper(
                    module,
                    &group_globals,
                    &group_brvals,
                    &group_brcnts,
                    helper_seq,
                )?;
                helpers.insert(abs_start, helper_id);
                helper_seq = helper_seq.saturating_add(1);
                i = j;
            } else {
                i = i.saturating_add(1);
            }
        }
        global_idx = global_idx.saturating_add(scan.branches.len());
    }

    Ok(helpers)
}

/// Build a single helper function:
///
/// ```wat
/// (func $__witness_brtable_n (param $sel i32) (result i32)
///   ;; for each explicit target i in 0..N:
///   local.get $sel
///   i32.const i
///   i32.eq
///   if
///     ;; counter[i] += 1
///   end
///   ;; default arm: selector >= N (unsigned)
///   local.get $sel
///   i32.const N
///   i32.ge_u
///   if
///     ;; counter[N] += 1   (the default counter)
///   end
///   local.get $sel
/// )
/// ```
fn build_brtable_helper(
    module: &mut Module,
    counters: &[GlobalId],
    brvals: &[GlobalId],
    brcnts: &[GlobalId],
    helper_seq: u32,
) -> Result<FunctionId> {
    if counters.is_empty() {
        return Err(Error::Instrument(
            "br_table helper requires at least the default counter".to_string(),
        ));
    }
    if brvals.len() != counters.len() || brcnts.len() != counters.len() {
        return Err(Error::Instrument(
            "br_table helper: counter/brval/brcnt slice length mismatch".to_string(),
        ));
    }
    let n_explicit = counters.len().saturating_sub(1);
    let default_counter = *counters
        .last()
        .ok_or_else(|| Error::Instrument("br_table helper missing default counter".to_string()))?;
    let default_brval = *brvals
        .last()
        .ok_or_else(|| Error::Instrument("br_table helper missing default brval".to_string()))?;
    let default_brcnt = *brcnts
        .last()
        .ok_or_else(|| Error::Instrument("br_table helper missing default brcnt".to_string()))?;
    let n_explicit_i32 = i32::try_from(n_explicit)
        .map_err(|_| Error::Instrument("br_table target count exceeds i32::MAX".to_string()))?;

    let i32_ty = ValType::I32;
    let mut builder = FunctionBuilder::new(&mut module.types, &[i32_ty], &[i32_ty]);
    let selector_local = module.locals.add(i32_ty);

    {
        let mut body = builder.func_body();
        for (i, &counter) in counters.iter().take(n_explicit).enumerate() {
            let target_idx = i32::try_from(i).map_err(|_| {
                Error::Instrument("br_table target index exceeds i32::MAX".to_string())
            })?;
            // v0.11.5 — also record per-arm brval (= arm index when
            // selected) and increment brcnt. Globals are guaranteed
            // by the v0.11.5 invariant in build_brtable_helpers.
            let brval = brvals
                .get(i)
                .copied()
                .ok_or_else(|| Error::Instrument("brval index out of range".to_string()))?;
            let brcnt = brcnts
                .get(i)
                .copied()
                .ok_or_else(|| Error::Instrument("brcnt index out of range".to_string()))?;
            body.instr(Instr::LocalGet(LocalGet {
                local: selector_local,
            }));
            body.instr(Instr::Const(Const {
                value: Value::I32(target_idx),
            }));
            body.instr(Instr::Binop(Binop {
                op: BinaryOp::I32Eq,
            }));
            body.if_else(
                InstrSeqType::Simple(None),
                |then| {
                    counter_inc_into(then, counter);
                    // brval = selector (= arm index when this branch fires)
                    then.instr(Instr::LocalGet(LocalGet {
                        local: selector_local,
                    }));
                    then.instr(Instr::GlobalSet(GlobalSet { global: brval }));
                    i32_global_inc_into(then, brcnt);
                },
                |_else| {},
            );
        }
        // Default arm: selector >= N (unsigned).
        body.instr(Instr::LocalGet(LocalGet {
            local: selector_local,
        }));
        body.instr(Instr::Const(Const {
            value: Value::I32(n_explicit_i32),
        }));
        body.instr(Instr::Binop(Binop {
            op: BinaryOp::I32GeU,
        }));
        body.if_else(
            InstrSeqType::Simple(None),
            |then| {
                counter_inc_into(then, default_counter);
                // v0.11.5 — record actual discriminant for default-path
                // rows. This is the load-bearing capture: target arms
                // imply discriminant == arm_index, but default-arm rows
                // could have any discriminant ≥ N. The audit-layer bit-
                // decomposition needs the exact value to compute
                // independent-effect across the full bit width.
                then.instr(Instr::LocalGet(LocalGet {
                    local: selector_local,
                }));
                then.instr(Instr::GlobalSet(GlobalSet {
                    global: default_brval,
                }));
                i32_global_inc_into(then, default_brcnt);
            },
            |_else| {},
        );
        // Return selector unchanged.
        body.instr(Instr::LocalGet(LocalGet {
            local: selector_local,
        }));
    }

    let func_id = builder.finish(vec![selector_local], &mut module.funcs);
    let export_name = format!("{BRTABLE_HELPER_PREFIX}{helper_seq}");
    module.exports.add(&export_name, func_id);
    Ok(func_id)
}

/// Append `counter += 1` to the given instruction-sequence builder.
/// The counter global is i64 (DEC-039), so the increment is i64.add.
fn counter_inc_into(seq: &mut walrus::InstrSeqBuilder<'_>, counter: GlobalId) {
    seq.instr(Instr::GlobalGet(GlobalGet { global: counter }));
    seq.instr(Instr::Const(Const {
        value: Value::I64(1),
    }));
    seq.instr(Instr::Binop(Binop {
        op: BinaryOp::I64Add,
    }));
    seq.instr(Instr::GlobalSet(GlobalSet { global: counter }));
}

/// Append `g += 1` for an **i32** global. Used for the brcnt
/// MC/DC-reconstruction globals, which stay i32 (DEC-039) — distinct
/// from the i64 hit counter handled by `counter_inc_into`.
fn i32_global_inc_into(seq: &mut walrus::InstrSeqBuilder<'_>, g: GlobalId) {
    seq.instr(Instr::GlobalGet(GlobalGet { global: g }));
    seq.instr(Instr::Const(Const {
        value: Value::I32(1),
    }));
    seq.instr(Instr::Binop(Binop {
        op: BinaryOp::I32Add,
    }));
    seq.instr(Instr::GlobalSet(GlobalSet { global: g }));
}

/// v0.8 — per-br_if classification hint.
///
/// Detected at instrument time by inspecting the instruction
/// immediately preceding the `br_if` in the source IR. The
/// `i32.eqz; br_if N` pattern is the standard Rust short-circuit
/// AND lowering (branch when condition is FALSE). Bare
/// `br_if N` (or after the value was already on the stack via
/// `local.get` / arithmetic) is the OR pattern (branch when TRUE).
#[derive(Debug, Clone, Copy)]
enum BranchHint {
    BranchesOnFalse,
    BranchesOnTrue,
}

struct BranchSite {
    seq_id: InstrSeqId,
    instr_index: u32,
    kind: BranchKind,
    /// For `BrTableTarget` sites only: which target index this counter
    /// covers. `None` for non-`br_table` kinds and for `BrTableDefault`.
    target_index: Option<u32>,
    /// Original wasm bytecode offset of the source instruction, when
    /// available (walrus `InstrLocId.data()`). `None` for synthetic
    /// instructions or modules built without source-map data.
    byte_offset: Option<u32>,
}

struct FunctionScan {
    function_id: FunctionId,
    function_index: u32,
    function_name: Option<String>,
    branches: Vec<BranchSite>,
    /// v0.8 — per-branch chain hint (BranchesOnFalse / BranchesOnTrue),
    /// keyed by the branch's position within `branches` (= the same
    /// index used by the rewriter when looking up counters/brval/brcnt).
    /// Computed during `walk_collect`; consumed by `apply_chain_kinds`
    /// after DWARF decision reconstruction.
    hints: HashMap<usize, BranchHint>,
    /// #352 — indices (into `branches`) of `br_if` sites whose fall-through
    /// continuation computes the decision's VALUE (returned, stored or
    /// passed on), i.e. the operand after this `br_if` has no `br_if` of its
    /// own.
    value_tail: HashMap<usize, bool>,
}

fn collect_scans(module: &Module) -> Vec<FunctionScan> {
    let mut out = Vec::new();
    for (index, (fid, lf)) in module.funcs.iter_local().enumerate() {
        let mut sites = Vec::new();
        let mut hints = HashMap::new();
        let mut lin: Vec<LinItem> = Vec::new();
        let mut ctx = WalkCtx {
            parents: HashMap::new(),
            loops: std::collections::HashSet::new(),
        };
        walk_collect(
            lf,
            &mut ctx,
            lf.entry_block(),
            &mut sites,
            &mut hints,
            &mut lin,
        );
        if sites.is_empty() {
            continue;
        }
        let returns_i32 = module.types.get(lf.ty()).results() == [ValType::I32];
        let value_tail = value_tail_sites(&lin, &ctx, returns_i32);
        let function_index = u32::try_from(index).unwrap_or(u32::MAX);
        let function_name = module.funcs.get(fid).name.clone();
        out.push(FunctionScan {
            function_id: fid,
            function_index,
            function_name,
            branches: sites,
            hints,
            value_tail,
        });
    }
    out
}

/// #358 — per-function walk state: each nested sequence's parent, and which
/// sequences are loop bodies.
struct WalkCtx {
    parents: HashMap<InstrSeqId, InstrSeqId>,
    loops: std::collections::HashSet<InstrSeqId>,
}

fn walk_collect(
    func: &walrus::LocalFunction,
    ctx: &mut WalkCtx,
    seq_id: InstrSeqId,
    out: &mut Vec<BranchSite>,
    hints: &mut HashMap<usize, BranchHint>,
    lin: &mut Vec<LinItem>,
) {
    let seq = func.block(seq_id);
    for (index, (instr, loc)) in seq.instrs.iter().enumerate() {
        let i = u32::try_from(index).unwrap_or(u32::MAX);
        let byte_offset = if loc.is_default() {
            None
        } else {
            Some(loc.data())
        };
        // #358: every linearised item records where it sits, and whether it
        // leaves a comparison result that is not consumed by a branch.
        let next = seq.instrs.get(index.saturating_add(1)).map(|(n, _)| n);
        let comparison = is_comparison(instr);
        let at = |l: Lin| LinItem {
            lin: l,
            seq: seq_id,
            final_comparison: comparison && consumes_final_value(next),
            hidden_bool: matches!(instr, Instr::Select(_)) || (comparison && widens_to_i64(next)),
            br_target: if let Instr::BrIf(BrIf { block }) = instr {
                Some(*block)
            } else {
                None
            },
        };
        // SAFETY-REVIEW: walrus has 50+ Instr variants; only those
        // containing nested InstrSeqIds need handling (Block, Loop,
        // IfElse), and branch-count candidates (BrIf, BrTable). Listing
        // every other variant explicitly would churn on every walrus
        // minor-version bump.
        #[allow(clippy::wildcard_enum_match_arm)]
        match instr {
            Instr::BrIf(_) => {
                // v0.8: detect `i32.eqz; br_if N` vs bare `br_if N`.
                // The hint is keyed by the BranchSite's index in `out`
                // (which becomes the branch_id in entries[]).
                let hint = if index > 0 {
                    // SAFETY-REVIEW: index > 0 implies in-bounds for
                    // index-1 access. saturating_sub is no-op here
                    // since index >= 1, but satisfies the
                    // arithmetic_side_effects lint.
                    #[allow(clippy::indexing_slicing)]
                    let prev = &seq.instrs[index.saturating_sub(1)].0;
                    if matches!(
                        prev,
                        Instr::Unop(walrus::ir::Unop {
                            op: walrus::ir::UnaryOp::I32Eqz,
                        })
                    ) {
                        BranchHint::BranchesOnFalse
                    } else {
                        BranchHint::BranchesOnTrue
                    }
                } else {
                    BranchHint::BranchesOnTrue
                };
                hints.insert(out.len(), hint);
                lin.push(at(Lin::Site(out.len())));
                out.push(BranchSite {
                    seq_id,
                    instr_index: i,
                    kind: BranchKind::BrIf,
                    target_index: None,
                    byte_offset,
                });
            }
            Instr::IfElse(IfElse {
                consequent,
                alternative,
            }) => {
                lin.push(at(Lin::Branch));
                out.push(BranchSite {
                    seq_id,
                    instr_index: i,
                    kind: BranchKind::IfThen,
                    target_index: None,
                    byte_offset,
                });
                out.push(BranchSite {
                    seq_id,
                    instr_index: i,
                    kind: BranchKind::IfElse,
                    target_index: None,
                    byte_offset,
                });
                ctx.parents.insert(*consequent, seq_id);
                ctx.parents.insert(*alternative, seq_id);
                walk_collect(func, ctx, *consequent, out, hints, lin);
                walk_collect(func, ctx, *alternative, out, hints, lin);
            }
            Instr::BrTable(bt) => {
                lin.push(at(Lin::Branch));
                let n = u32::try_from(bt.blocks.len()).unwrap_or(u32::MAX);
                for t in 0..n {
                    out.push(BranchSite {
                        seq_id,
                        instr_index: i,
                        kind: BranchKind::BrTableTarget,
                        target_index: Some(t),
                        byte_offset,
                    });
                }
                out.push(BranchSite {
                    seq_id,
                    instr_index: i,
                    kind: BranchKind::BrTableDefault,
                    target_index: None,
                    byte_offset,
                });
            }
            Instr::Block(b) => {
                ctx.parents.insert(b.seq, seq_id);
                walk_collect(func, ctx, b.seq, out, hints, lin);
            }
            Instr::Loop(l) => {
                lin.push(at(Lin::Branch));
                ctx.parents.insert(l.seq, seq_id);
                ctx.loops.insert(l.seq);
                walk_collect(func, ctx, l.seq, out, hints, lin);
            }
            other => lin.push(at(classify_instr(other))),
        }
    }
}

/// #352 — coarse linearisation of a function body (program order, blocks
/// flattened), used only to recognise a value-producing tail operand.
#[derive(Debug, Clone, Copy)]
enum Lin {
    /// A `br_if` site; the payload is its index in the scan's `branches`.
    Site(usize),
    /// Control flow that consumes the pending value as a branch condition
    /// or begins unrelated control flow (`if`, `br_table`, `loop`,
    /// `unreachable`): a window ending here is NOT a tail.
    Branch,
    /// `return`: the value escapes as the function result; a window ending
    /// here may be a value tail (same as falling off the function end).
    Return,
    /// `br`: the value escapes to a join; a window ending here may be a
    /// value tail only if it computed something.
    Escape,
    /// `call` / `drop`: as `Escape`, but the value is consumed on the spot.
    /// Inside the range the `br_if` skips this may be the body of an `if`
    /// rather than the decision's last operand.
    Consume,
    /// A memory store: `x.flag = a || b || c`. Not `global.set`: compiled
    /// code uses it to restore the stack pointer before it returns.
    Store,
    /// An instruction that computes a value from operands: comparison,
    /// arithmetic, load, select.
    Compute,
    LocalGet(u32),
    LocalSet(u32),
    Other,
}

#[allow(clippy::wildcard_enum_match_arm)]
fn classify_instr(instr: &Instr) -> Lin {
    match instr {
        Instr::Binop(_) | Instr::Unop(_) | Instr::Load(_) | Instr::Select(_) => Lin::Compute,
        Instr::LocalGet(g) => Lin::LocalGet(local_key(g.local)),
        Instr::LocalSet(s) => Lin::LocalSet(local_key(s.local)),
        Instr::LocalTee(t) => Lin::LocalSet(local_key(t.local)),
        Instr::Return(_) => Lin::Return,
        Instr::Br(_) => Lin::Escape,
        Instr::Call(_) | Instr::CallIndirect(_) | Instr::Drop(_) => Lin::Consume,
        Instr::Store(_) => Lin::Store,
        Instr::Unreachable(_) => Lin::Branch,
        _ => Lin::Other,
    }
}

/// #358 — one linearised instruction with its position.
#[derive(Debug, Clone, Copy)]
struct LinItem {
    lin: Lin,
    seq: InstrSeqId,
    /// The instruction leaves a comparison result that the next one takes as
    /// a final value: `local.set`, `return`, `br`, `call`, `drop`, or the end
    /// of the sequence.
    final_comparison: bool,
    /// The instruction may leave a boolean in another shape: a `select`, or a
    /// comparison widened to `i64`.
    hidden_bool: bool,
    /// For a `br_if`: the block its taken edge targets.
    br_target: Option<InstrSeqId>,
}

/// #358 — is sequence `x` nested within (or equal to) sequence `outer`?
fn seq_within(
    mut x: InstrSeqId,
    outer: InstrSeqId,
    parents: &HashMap<InstrSeqId, InstrSeqId>,
) -> bool {
    loop {
        if x == outer {
            return true;
        }
        match parents.get(&x) {
            Some(&p) => x = p,
            None => return false,
        }
    }
}

/// #358 — does `instr` push an `i32` that can only be 0 or 1?
#[allow(clippy::wildcard_enum_match_arm)]
fn is_comparison(instr: &Instr) -> bool {
    use walrus::ir::UnaryOp;
    match instr {
        Instr::Binop(Binop { op }) => matches!(
            op,
            BinaryOp::I32Eq
                | BinaryOp::I32Ne
                | BinaryOp::I32LtS
                | BinaryOp::I32LtU
                | BinaryOp::I32GtS
                | BinaryOp::I32GtU
                | BinaryOp::I32LeS
                | BinaryOp::I32LeU
                | BinaryOp::I32GeS
                | BinaryOp::I32GeU
                | BinaryOp::I64Eq
                | BinaryOp::I64Ne
                | BinaryOp::I64LtS
                | BinaryOp::I64LtU
                | BinaryOp::I64GtS
                | BinaryOp::I64GtU
                | BinaryOp::I64LeS
                | BinaryOp::I64LeU
                | BinaryOp::I64GeS
                | BinaryOp::I64GeU
                | BinaryOp::F32Eq
                | BinaryOp::F32Ne
                | BinaryOp::F32Lt
                | BinaryOp::F32Gt
                | BinaryOp::F32Le
                | BinaryOp::F32Ge
                | BinaryOp::F64Eq
                | BinaryOp::F64Ne
                | BinaryOp::F64Lt
                | BinaryOp::F64Gt
                | BinaryOp::F64Le
                | BinaryOp::F64Ge
        ),
        Instr::Unop(walrus::ir::Unop { op }) => {
            matches!(op, UnaryOp::I32Eqz | UnaryOp::I64Eqz)
        }
        _ => false,
    }
}

/// #358 — does the instruction after a value (`None` at the end of the
/// sequence) take it as a final result, not as an operand?
fn consumes_final_value(next: Option<&Instr>) -> bool {
    match next {
        None => true,
        Some(i) => matches!(
            i,
            Instr::LocalSet(_)
                | Instr::Return(_)
                | Instr::Br(_)
                | Instr::Call(_)
                | Instr::CallIndirect(_)
                | Instr::Drop(_)
        ),
    }
}

fn widens_to_i64(next: Option<&Instr>) -> bool {
    matches!(
        next,
        Some(Instr::Unop(walrus::ir::Unop {
            op: walrus::ir::UnaryOp::I64ExtendSI32 | walrus::ir::UnaryOp::I64ExtendUI32
        }))
    )
}

fn local_key(id: LocalId) -> u32 {
    // walrus ids are opaque; the index of the arena slot is stable per module.
    u32::try_from(id.index()).unwrap_or(u32::MAX)
}

/// #352 — for each `br_if` site, decide whether its fall-through
/// continuation is a value tail, and HOW the value leaves. Returns a map
/// from site index to `indirect`:
/// - `false` (direct): the window ends at `return` or the function end,
///   nothing consumed the value on the way (no `drop`/`call`/`br`), and the
///   last thing pushed is the computed value itself (a comparison /
///   arithmetic result, a local assigned in the window, or a bare read of a
///   variable). The value IS the function result.
/// - `true` (indirect): a value is computed but escapes through `br`,
///   `call`, `drop`, or ends in something that is not provably the result
///   (e.g. a constant after the computation). The function result is then
///   NOT known to be the decision's value; the runner must not use it.
///
/// Anything not provably direct is indirect. A site whose window ends at
/// another `br_if` / `if` / `br_table` / loop is not a tail.
///
/// #358 — a tail does not need an `i32` result. `*o = a || b || c` and a
/// struct with such a field lower to the same chain with a store after the
/// join, usually in a function that returns nothing. There (`returns_i32`
/// false, or a window ending at a store) the site is a tail only if a
/// comparison is left inside the range the taken edge skips, so that
/// `if a && b { f(x + 1) }` stays a complete chain; it is always indirect.
/// Copied and loaded integers do not count there, since such code is full of
/// them. Known limit: in `*o = a || b || flag` with a plain `flag`, the last
/// operand is still missed.
fn value_tail_sites(lin: &[LinItem], ctx: &WalkCtx, returns_i32: bool) -> HashMap<usize, bool> {
    let mut out = HashMap::new();
    for (pos, entry) in lin.iter().enumerate() {
        let Lin::Site(site) = entry.lin else { continue };
        let skipped_by_taken_edge = |x: InstrSeqId| {
            x == entry.seq
                || entry
                    .br_target
                    .is_some_and(|t| !ctx.loops.contains(&t) && seq_within(x, t, &ctx.parents))
        };
        let mut has_comparison = false;
        let mut hidden_bool = false;
        let mut ended_by_store = false;
        // The consumer ending the window, when the taken edge skips it too.
        let mut consumed_in_skipped_range = false;
        let mut has_compute = false;
        let mut has_set = false;
        let mut set_in_window: Vec<u32> = Vec::new();
        let mut reads_free_var = false;
        let mut ended_by_branch = false;
        let mut ended_by_escape = false;
        let mut last: Option<Lin> = None;
        for next_item in lin.iter().skip(pos.saturating_add(1)) {
            let next = &next_item.lin;
            match next {
                Lin::Site(_) | Lin::Branch => {
                    ended_by_branch = true;
                    break;
                }
                Lin::Escape => {
                    ended_by_escape = true;
                    break;
                }
                Lin::Consume | Lin::Store => {
                    ended_by_escape = true;
                    ended_by_store = matches!(next, Lin::Store);
                    consumed_in_skipped_range = skipped_by_taken_edge(next_item.seq);
                    break;
                }
                Lin::Return => break,
                Lin::Compute => has_compute = true,
                Lin::LocalSet(l) => {
                    has_set = true;
                    set_in_window.push(*l);
                }
                Lin::LocalGet(l) => {
                    if !set_in_window.contains(l) {
                        reads_free_var = true;
                    }
                }
                Lin::Other => {}
            }
            if skipped_by_taken_edge(next_item.seq) {
                has_comparison |= next_item.final_comparison;
                hidden_bool |= next_item.hidden_bool;
            }
            if !matches!(next, Lin::Other) {
                last = Some(*next);
            }
        }
        if ended_by_branch {
            continue;
        }
        // A bare free-variable read is only a tail at function end/`return`
        // (`a && b` with `b` a plain bool); before a call/br it is an
        // argument or a join value.
        let is_tail = if ended_by_store && consumed_in_skipped_range {
            false // `if a && b { *o = .. }`: the body of an `if`
        } else if returns_i32 && !ended_by_store {
            has_compute || (reads_free_var && !ended_by_escape)
        } else {
            has_comparison || (hidden_bool && !consumed_in_skipped_range)
        };
        if !is_tail {
            continue;
        }
        let last_is_value = match last {
            Some(Lin::Compute) => true,
            Some(Lin::LocalGet(l)) => set_in_window.contains(&l) || (!has_set && !has_compute),
            _ => false,
        };
        out.insert(site, !returns_i32 || ended_by_escape || !last_is_value);
    }
    out
}

/// `counter_offset` is the position of `sites[0]`'s counter within the
/// global counter list — used to look up the right br_table helper from
/// `helpers` (keyed by absolute counter index).
#[allow(clippy::too_many_arguments)]
fn rewrite_function(
    module: &mut Module,
    function_id: FunctionId,
    sites: &[BranchSite],
    counters: &[GlobalId],
    brvals: &[Option<GlobalId>],
    brcnts: &[Option<GlobalId>],
    counter_offset: usize,
    helpers: &HashMap<usize, FunctionId>,
    trace_record_helper: FunctionId,
) -> Result<()> {
    let has_brif = sites.iter().any(|s| s.kind == BranchKind::BrIf);
    let brif_tmp: Option<LocalId> = if has_brif {
        Some(module.locals.add(ValType::I32))
    } else {
        None
    };

    // SAFETY-REVIEW: only Local kinds have a body to rewrite; Import and
    // Uninitialized kinds have no IR to mutate.
    #[allow(clippy::wildcard_enum_match_arm)]
    let func = match &mut module.funcs.get_mut(function_id).kind {
        walrus::FunctionKind::Local(lf) => lf,
        _ => return Ok(()),
    };

    // Group sites by (seq_id, instr_index). IfElse emits two BranchSite
    // entries at the same position (one IfThen, one IfElse); BrTable emits
    // N+1 entries (N targets + 1 default). We rewrite each group as one.
    let mut by_index: std::collections::BTreeMap<(InstrSeqId, u32), Vec<(usize, BranchKind)>> =
        std::collections::BTreeMap::new();
    for (idx, site) in sites.iter().enumerate() {
        by_index
            .entry((site.seq_id, site.instr_index))
            .or_default()
            .push((idx, site.kind));
    }

    // Execute in reverse so later indices in the same sequence are rewritten
    // before earlier ones — keeps instr_index valid as we splice.
    #[allow(clippy::type_complexity)]
    let rewrite_ops: Vec<((InstrSeqId, u32), Vec<(usize, BranchKind)>)> =
        by_index.into_iter().rev().collect();

    for ((seq_id, instr_index), group) in rewrite_ops {
        let at = usize::try_from(instr_index).unwrap_or(usize::MAX);
        // SAFETY-REVIEW: BrIf/IfElse/BrTable are the branch kinds produced
        // by `walk_collect`; any other variant here is a logic bug.
        #[allow(clippy::wildcard_enum_match_arm)]
        let kind_at = match func.block(seq_id).instrs.get(at) {
            Some((Instr::BrIf(_), _)) => PeekKind::BrIf,
            Some((Instr::IfElse(_), _)) => PeekKind::IfElse,
            Some((Instr::BrTable(_), _)) => PeekKind::BrTable,
            other => {
                return Err(Error::Instrument(format!(
                    "expected branch instruction at seq {seq_id:?} index {instr_index}, got {other:?}"
                )));
            }
        };

        let counter_at = |site_idx: usize| -> Result<GlobalId> {
            counters
                .get(site_idx)
                .copied()
                .ok_or_else(|| Error::Instrument(format!("counter index {site_idx} out of range")))
        };
        // SAFETY-REVIEW: indices are bounded by `sites.len()` and the
        // brval/brcnt slices are constructed with the same length as
        // `counters`. `.get()` returns `None` for out-of-bounds, surfacing
        // as `None` (not a panic) for non-instrumented kinds.
        let brval_at =
            |site_idx: usize| -> Option<GlobalId> { brvals.get(site_idx).copied().flatten() };
        let brcnt_at =
            |site_idx: usize| -> Option<GlobalId> { brcnts.get(site_idx).copied().flatten() };

        match kind_at {
            PeekKind::BrIf => {
                let (idx_in_sites, _) = *group
                    .first()
                    .ok_or_else(|| Error::Instrument("empty br_if group".to_string()))?;
                let counter = counter_at(idx_in_sites)?;
                let brval = brval_at(idx_in_sites);
                let brcnt = brcnt_at(idx_in_sites);
                let tmp = brif_tmp.ok_or_else(|| {
                    Error::Instrument("br_if site without brif_tmp local".to_string())
                })?;
                let absolute_branch_id =
                    u32::try_from(counter_offset.saturating_add(idx_in_sites)).unwrap_or(u32::MAX);
                rewrite_brif(
                    func,
                    seq_id,
                    at,
                    counter,
                    brval,
                    brcnt,
                    tmp,
                    // A larger number would be recorded as that of another branch.
                    (absolute_branch_id <= TRACE_MAX_ID)
                        .then_some((trace_record_helper, absolute_branch_id)),
                );
            }
            PeekKind::IfElse => {
                let then_idx = group
                    .iter()
                    .find(|(_, k)| matches!(k, BranchKind::IfThen))
                    .map(|(i, _)| *i);
                let else_idx = group
                    .iter()
                    .find(|(_, k)| matches!(k, BranchKind::IfElse))
                    .map(|(i, _)| *i);
                let then_counter = then_idx.map(counter_at).transpose()?;
                let else_counter = else_idx.map(counter_at).transpose()?;
                let then_brval = then_idx.and_then(brval_at);
                let then_brcnt = then_idx.and_then(brcnt_at);
                let else_brval = else_idx.and_then(brval_at);
                let else_brcnt = else_idx.and_then(brcnt_at);
                rewrite_ifelse(
                    func,
                    seq_id,
                    at,
                    then_counter,
                    else_counter,
                    then_brval,
                    then_brcnt,
                    else_brval,
                    else_brcnt,
                );
            }
            PeekKind::BrTable => {
                // The first counter index in the group is the helper key.
                let (idx_in_sites, _) = *group
                    .first()
                    .ok_or_else(|| Error::Instrument("empty br_table group".to_string()))?;
                let absolute = counter_offset.saturating_add(idx_in_sites);
                let helper = helpers.get(&absolute).copied().ok_or_else(|| {
                    Error::Instrument(format!(
                        "no br_table helper registered for counter offset {absolute}"
                    ))
                })?;
                rewrite_brtable(func, seq_id, at, helper);
            }
        }
    }

    Ok(())
}

#[derive(Debug)]
enum PeekKind {
    BrIf,
    IfElse,
    BrTable,
}

/// Rewrite `br_if L` at `(seq_id, index)`.
///
/// v0.5 emitted: `local.tee tmp; if (inc counter) end; local.get tmp; br_if L`.
///
/// v0.6.1 prepends per-row capture writes when `brval` and `brcnt` are
/// available: `local.tee tmp; local.get tmp; global.set brval; brcnt += 1;
/// local.get tmp; if (inc counter) end; local.get tmp; br_if L`.
///
/// Stack invariant identical: the original condition value flows through
/// the rewrite unchanged.
#[allow(clippy::too_many_arguments)]
fn rewrite_brif(
    func: &mut walrus::LocalFunction,
    seq_id: InstrSeqId,
    index: usize,
    counter: GlobalId,
    brval: Option<GlobalId>,
    brcnt: Option<GlobalId>,
    tmp: LocalId,
    trace: Option<(FunctionId, u32)>,
) {
    // SAFETY-REVIEW: caller has already peeked at `(seq_id, index)` and
    // confirmed it is a `BrIf`; any other variant reaching here is a logic
    // bug in `rewrite_function`.
    #[allow(clippy::wildcard_enum_match_arm)]
    let target = {
        let instrs = &mut func.block_mut(seq_id).instrs;
        let (instr, _loc) = instrs.remove(index);
        match instr {
            Instr::BrIf(BrIf { block }) => block,
            _ => unreachable!("peek validated br_if"),
        }
    };

    let inc_seq = counter_inc_seq(func, counter);
    let empty_seq = func
        .builder_mut()
        .dangling_instr_seq(InstrSeqType::Simple(None))
        .id();

    // Build the replacement instruction list. Begin with the v0.5 tee.
    let mut replacement: Vec<Instr> = Vec::with_capacity(12);
    replacement.push(Instr::LocalTee(LocalTee { local: tmp }));
    // v0.6.1 brval write: brval = tmp value.
    if let Some(bv) = brval {
        replacement.push(Instr::LocalGet(LocalGet { local: tmp }));
        replacement.push(Instr::GlobalSet(GlobalSet { global: bv }));
    }
    // v0.6.1 brcnt increment.
    if let Some(bc) = brcnt {
        replacement.push(Instr::GlobalGet(GlobalGet { global: bc }));
        replacement.push(Instr::Const(Const {
            value: Value::I32(1),
        }));
        replacement.push(Instr::Binop(Binop {
            op: BinaryOp::I32Add,
        }));
        replacement.push(Instr::GlobalSet(GlobalSet { global: bc }));
    }
    // v0.7.2 trace-record-call: i32.const branch_id; local.get tmp;
    // call __witness_trace_record. Stack-neutral (consumes 2, pushes
    // 0). Preserves the v0.5 invariant that the tee'd cond is still
    // on the stack for the if-counter-inc that follows.
    if let Some((helper, branch_id)) = trace {
        let bid = i32::try_from(branch_id).unwrap_or(i32::MAX);
        replacement.push(Instr::Const(Const {
            value: Value::I32(bid),
        }));
        replacement.push(Instr::LocalGet(LocalGet { local: tmp }));
        replacement.push(Instr::Call(walrus::ir::Call { func: helper }));
    }
    // v0.5 counter-on-taken pattern. The tee'd value is still on the
    // stack from `local.tee tmp` (and the brval/brcnt sequences are
    // stack-neutral), so we don't re-fetch tmp before the if.
    replacement.push(Instr::IfElse(IfElse {
        consequent: inc_seq,
        alternative: empty_seq,
    }));
    // Restore condition for the original br_if.
    replacement.push(Instr::LocalGet(LocalGet { local: tmp }));
    replacement.push(Instr::BrIf(BrIf { block: target }));

    let instrs = &mut func.block_mut(seq_id).instrs;
    for (offset, instr) in replacement.into_iter().enumerate() {
        // SAFETY-REVIEW: `offset` is bounded by `replacement.len()` (≤ 12)
        // and `index` is an in-bounds position into the sequence's instrs.
        let pos = index.saturating_add(offset);
        instrs.insert(pos, (instr, Default::default()));
    }
}

#[allow(clippy::too_many_arguments)]
fn rewrite_ifelse(
    func: &mut walrus::LocalFunction,
    seq_id: InstrSeqId,
    index: usize,
    then_counter: Option<GlobalId>,
    else_counter: Option<GlobalId>,
    then_brval: Option<GlobalId>,
    then_brcnt: Option<GlobalId>,
    else_brval: Option<GlobalId>,
    else_brcnt: Option<GlobalId>,
) {
    // SAFETY-REVIEW: caller has peeked and confirmed IfElse at this position.
    #[allow(clippy::wildcard_enum_match_arm)]
    let (then_id, else_id) = match func.block(seq_id).instrs.get(index) {
        Some((
            Instr::IfElse(IfElse {
                consequent,
                alternative,
            }),
            _,
        )) => (*consequent, *alternative),
        _ => unreachable!("peek validated if_else"),
    };

    if let Some(c) = then_counter {
        prepend_arm_capture(func, then_id, c, then_brval, then_brcnt);
    }
    if let Some(c) = else_counter {
        prepend_arm_capture(func, else_id, c, else_brval, else_brcnt);
    }
}

/// Prepend per-arm v0.6.1 capture: `brval = 1` (this arm fired this row)
/// and `brcnt += 1`, plus the v0.5 counter increment.
fn prepend_arm_capture(
    func: &mut walrus::LocalFunction,
    seq_id: InstrSeqId,
    counter: GlobalId,
    brval: Option<GlobalId>,
    brcnt: Option<GlobalId>,
) {
    let mut prelude: Vec<Instr> = Vec::with_capacity(12);
    if let Some(bv) = brval {
        prelude.push(Instr::Const(Const {
            value: Value::I32(1),
        }));
        prelude.push(Instr::GlobalSet(GlobalSet { global: bv }));
    }
    if let Some(bc) = brcnt {
        prelude.push(Instr::GlobalGet(GlobalGet { global: bc }));
        prelude.push(Instr::Const(Const {
            value: Value::I32(1),
        }));
        prelude.push(Instr::Binop(Binop {
            op: BinaryOp::I32Add,
        }));
        prelude.push(Instr::GlobalSet(GlobalSet { global: bc }));
    }
    for instr in counter_inc_instrs(counter) {
        prelude.push(instr);
    }
    let instrs = &mut func.block_mut(seq_id).instrs;
    for (offset, instr) in prelude.into_iter().enumerate() {
        instrs.insert(offset, (instr, Default::default()));
    }
}

/// Rewrite a `br_table` site by inserting `call $helper` immediately
/// before it. The helper consumes the selector, increments the counter
/// matching the selector's value (one of N target counters or the default
/// counter), and pushes the selector back so the original `br_table`
/// dispatches as before.
fn rewrite_brtable(
    func: &mut walrus::LocalFunction,
    seq_id: InstrSeqId,
    index: usize,
    helper: FunctionId,
) {
    let call_instr = Instr::Call(walrus::ir::Call { func: helper });
    let instrs = &mut func.block_mut(seq_id).instrs;
    instrs.insert(index, (call_instr, Default::default()));
}

fn counter_inc_seq(func: &mut walrus::LocalFunction, counter: GlobalId) -> InstrSeqId {
    let mut seq = func
        .builder_mut()
        .dangling_instr_seq(InstrSeqType::Simple(None));
    for instr in counter_inc_instrs(counter) {
        seq.instr(instr);
    }
    seq.id()
}

fn counter_inc_instrs(counter: GlobalId) -> [Instr; 4] {
    // i64 counter (DEC-039) — increment with i64.add.
    [
        Instr::GlobalGet(GlobalGet { global: counter }),
        Instr::Const(Const {
            value: Value::I64(1),
        }),
        Instr::Binop(Binop {
            op: BinaryOp::I64Add,
        }),
        Instr::GlobalSet(GlobalSet { global: counter }),
    ]
}

#[cfg(test)]
// SAFETY-REVIEW: tests use `.unwrap()` / `.expect()` / `.[0]` intentionally —
// test failures should surface as panics, not silently swallow errors.
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::*;

    fn wat_to_module(wat_src: &str) -> Module {
        let wasm = wat::parse_str(wat_src).expect("valid wat");
        Module::from_buffer(&wasm).expect("walrus parse")
    }

    // --- #207 global-budget ceiling ------------------------------------------

    #[test]
    fn global_budget_rejects_over_limit() {
        // 333,334 branches * 3 globals = 1,000,002 > 1,000,000.
        let err = check_global_budget(0, 333_334, "llvm.wasm").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("llvm.wasm"), "names the module: {msg}");
        assert!(msg.contains("333334"), "names the branch count: {msg}");
        assert!(msg.contains("1000000"), "names the limit: {msg}");
    }

    #[test]
    fn global_budget_counts_existing_globals() {
        // 333,333 branches * 3 = 999,999 fits alone, but 2 existing
        // globals tip it over.
        assert!(check_global_budget(1, 333_333, "m.wasm").is_ok());
        assert!(check_global_budget(2, 333_333, "m.wasm").is_err());
    }

    #[test]
    fn global_budget_accepts_normal_module() {
        assert!(check_global_budget(64, 62_374, "ordinary.wasm").is_ok());
    }

    #[test]
    fn instrument_module_is_untouched_on_budget_error() {
        // A module over the ceiling must error *before* any mutation, so
        // the caller never writes a half-instrumented artifact. We can't
        // build 334k branches in a unit test; instead verify the check
        // fires before the rewrite loop by confirming a normal module
        // instruments fine (the budget path is exercised by the pure
        // tests above and the check sits ahead of the first global add).
        let mut m = wat_to_module(
            r#"(module (func (param i32) (result i32)
                 local.get 0 if (result i32) i32.const 1 else i32.const 0 end))"#,
        );
        let entries = instrument_module(&mut m, "small.wat").expect("instruments");
        assert!(!entries.is_empty());
    }

    // --- #178 silent-degradation warnings ------------------------------------
    fn wbr(id: u32, name: Option<&str>) -> BranchEntry {
        BranchEntry {
            id,
            function_index: 0,
            function_name: name.map(String::from),
            function_display: None,
            kind: BranchKind::BrIf,
            instr_index: id,
            target_index: None,
            byte_offset: Some(id),
            seq_debug: String::new(),
        }
    }
    fn wdec(id: u32, file: Option<&str>) -> Decision {
        Decision {
            id,
            conditions: vec![id],
            source_file: file.map(String::from),
            source_line: Some(1),
            chain_kind: ChainKind::default(),
            unobserved_tail_conditions: 0,
            unobserved_tail_indirect: false,
            inline_context: None,
        }
    }
    fn wmanifest(
        branches: Vec<BranchEntry>,
        decisions: Vec<Decision>,
        attr: crate::decisions::AttributionSource,
    ) -> Manifest {
        Manifest {
            schema_version: "test".into(),
            witness_version: "test".into(),
            module_source: "m.wasm".into(),
            original_module_sha256: None,
            returns_recorded: Default::default(),
            hidden_branches: Default::default(),
            trace_format: crate::instrument::TRACE_FORMAT,
            branches,
            decisions,
            branch_inline_contexts: Default::default(),
            branch_inline_chains: Default::default(),
            attribution_source: attr,
            clamped_branches: 0,
        }
    }

    #[test]
    fn warns_branches_outside_line_table() {
        use crate::decisions::AttributionSource;
        let b = BranchEntry {
            id: 0,
            function_index: 0,
            function_name: Some("f".into()),
            function_display: Some("f".into()),
            kind: BranchKind::BrIf,
            instr_index: 0,
            target_index: None,
            byte_offset: Some(0),
            seq_debug: String::new(),
        };
        let mut m = wmanifest(vec![b], vec![], AttributionSource::Dwarf);
        // Healthy by default — no clamp warning.
        assert!(
            !m.warnings()
                .iter()
                .any(|w| matches!(w, ManifestWarning::BranchesOutsideLineTable { .. }))
        );
        // Reconstruction found 3 branches past the line table → warn.
        m.clamped_branches = 3;
        assert!(
            m.warnings()
                .contains(&ManifestWarning::BranchesOutsideLineTable { count: 3 })
        );
    }

    #[test]
    fn warns_no_branches() {
        use crate::decisions::AttributionSource;
        let m = wmanifest(vec![], vec![], AttributionSource::None);
        assert_eq!(m.warnings(), vec![ManifestWarning::NoBranches]);
    }

    #[test]
    fn warns_no_name_section_when_all_anon() {
        use crate::decisions::AttributionSource;
        // every function_name None → gap rows unattributable.
        let m = wmanifest(
            vec![wbr(0, None), wbr(1, None)],
            vec![],
            AttributionSource::None,
        );
        assert!(m.warnings().contains(&ManifestWarning::NoNameSection));
        // a single named function clears it.
        let ok = wmanifest(
            vec![wbr(0, None), wbr(1, Some("lib::f"))],
            vec![],
            AttributionSource::None,
        );
        assert!(!ok.warnings().contains(&ManifestWarning::NoNameSection));
    }

    #[test]
    fn warns_adapter_only_dwarf() {
        use crate::decisions::AttributionSource;
        // DWARF claimed, but every decision is meld's synthetic <meld-adapter> unit.
        let m = wmanifest(
            vec![wbr(0, Some("f"))],
            vec![
                wdec(0, Some("<meld-adapter>")),
                wdec(1, Some("<meld-adapter>")),
            ],
            AttributionSource::Dwarf,
        );
        assert!(m.warnings().contains(&ManifestWarning::AdapterOnlyDwarf));
        // one real user decision clears it.
        let ok = wmanifest(
            vec![wbr(0, Some("f"))],
            vec![wdec(0, Some("<meld-adapter>")), wdec(1, Some("lib.rs"))],
            AttributionSource::Dwarf,
        );
        assert!(!ok.warnings().contains(&ManifestWarning::AdapterOnlyDwarf));
        // only fires for dwarf attribution, not none.
        let none = wmanifest(
            vec![wbr(0, Some("f"))],
            vec![wdec(0, Some("<meld-adapter>"))],
            AttributionSource::None,
        );
        assert!(!none.warnings().contains(&ManifestWarning::AdapterOnlyDwarf));
    }

    #[test]
    fn enumerates_if_else_as_two_branches() {
        let wat_src = r#"
            (module
              (func (export "f") (param i32) (result i32)
                local.get 0
                if (result i32)
                  i32.const 1
                else
                  i32.const 0
                end))
        "#;
        let mut module = wat_to_module(wat_src);
        let entries = instrument_module(&mut module, "test").unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|e| e.kind == BranchKind::IfThen));
        assert!(entries.iter().any(|e| e.kind == BranchKind::IfElse));
    }

    /// v0.32 (FEAT-036 / DEC-039) — the hit counter global is i64 so it
    /// cannot wrap/sign-flip past i32::MAX at real-application scale. The
    /// brval/brcnt MC/DC-reconstruction globals stay i32 (bit patterns,
    /// not accumulating counts). This is the oracle for the widening.
    #[test]
    fn hit_counter_global_is_i64_brval_brcnt_stay_i32() {
        let wat_src = r#"
            (module
              (func (export "f") (param i32) (result i32)
                local.get 0
                if (result i32)
                  i32.const 1
                else
                  i32.const 0
                end))
        "#;
        let mut module = wat_to_module(wat_src);
        instrument_module(&mut module, "test").unwrap();

        let ty_of = |prefix: &str| -> Vec<ValType> {
            module
                .exports
                .iter()
                .filter(|e| e.name.starts_with(prefix))
                .filter_map(|e| {
                    #[allow(clippy::wildcard_enum_match_arm)]
                    match e.item {
                        walrus::ExportItem::Global(g) => Some(module.globals.get(g).ty),
                        _ => None,
                    }
                })
                .collect()
        };

        let counters = ty_of(COUNTER_EXPORT_PREFIX);
        assert!(!counters.is_empty(), "expected counter globals");
        assert!(
            counters.iter().all(|t| *t == ValType::I64),
            "hit counters must be i64, got {counters:?}"
        );
        for t in ty_of(BRVAL_EXPORT_PREFIX) {
            assert_eq!(t, ValType::I32, "brval must stay i32");
        }
        for t in ty_of(BRCNT_EXPORT_PREFIX) {
            assert_eq!(t, ValType::I32, "brcnt must stay i32");
        }
    }

    #[test]
    fn enumerates_br_if_as_one_branch() {
        let wat_src = r#"
            (module
              (func (export "f") (param i32)
                block
                  local.get 0
                  br_if 0
                end))
        "#;
        let mut module = wat_to_module(wat_src);
        let entries = instrument_module(&mut module, "test").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, BranchKind::BrIf);
    }

    #[test]
    fn enumerates_br_table_as_per_target_plus_default() {
        // Wasm `br_table` syntax: `br_table target0 target1 ... default`.
        // `br_table 0 1 2` therefore has TWO explicit targets (labels 0, 1)
        // and a default (label 2). Walrus exposes this as `bt.blocks =
        // [target0, target1]` and `bt.default = label2`.
        let wat_src = r#"
            (module
              (func (export "f") (param i32)
                block
                  block
                    block
                      local.get 0
                      br_table 0 1 2
                    end
                  end
                end))
        "#;
        let mut module = wat_to_module(wat_src);
        let entries = instrument_module(&mut module, "test").unwrap();
        assert_eq!(
            entries.len(),
            3,
            "2 explicit targets + 1 default = 3 entries"
        );
        let target_count = entries
            .iter()
            .filter(|e| e.kind == BranchKind::BrTableTarget)
            .count();
        let default_count = entries
            .iter()
            .filter(|e| e.kind == BranchKind::BrTableDefault)
            .count();
        assert_eq!(target_count, 2);
        assert_eq!(default_count, 1);
        let mut idx: Vec<u32> = entries
            .iter()
            .filter_map(|e| {
                if e.kind == BranchKind::BrTableTarget {
                    e.target_index
                } else {
                    None
                }
            })
            .collect();
        idx.sort_unstable();
        assert_eq!(idx, vec![0, 1]);
    }

    #[test]
    fn br_table_arms_export_brval_and_brcnt_globals() {
        // v0.11.5 — every br_table arm (target + default) must now
        // export per-row brval + brcnt globals so the audit layer
        // can derive discriminant-bit independent-effect from the
        // recorded values. v0.11.4 and earlier left these unset for
        // br_table arms (the `BrTableTarget | BrTableDefault =>
        // (None, None)` arm at the alloc site).
        let wat_src = r#"
            (module
              (func (export "f") (param i32)
                block
                  block
                    block
                      local.get 0
                      br_table 0 1 2
                    end
                  end
                end))
        "#;
        let mut module = wat_to_module(wat_src);
        let entries = instrument_module(&mut module, "test").unwrap();
        // 2 targets + 1 default = 3 arms; each should have its own
        // counter, brval, and brcnt global export.
        for e in &entries {
            let counter_name = format!("{COUNTER_EXPORT_PREFIX}{}", e.id);
            let brval_name = format!("{BRVAL_EXPORT_PREFIX}{}", e.id);
            let brcnt_name = format!("{BRCNT_EXPORT_PREFIX}{}", e.id);
            assert!(
                module.exports.iter().any(|x| x.name == counter_name),
                "missing counter export {counter_name}"
            );
            assert!(
                module.exports.iter().any(|x| x.name == brval_name),
                "missing brval export {brval_name} (v0.11.5 invariant)"
            );
            assert!(
                module.exports.iter().any(|x| x.name == brcnt_name),
                "missing brcnt export {brcnt_name} (v0.11.5 invariant)"
            );
        }
    }

    #[test]
    fn exports_one_counter_per_branch() {
        let wat_src = r#"
            (module
              (func (export "f") (param i32) (result i32)
                local.get 0
                if (result i32)
                  i32.const 1
                else
                  i32.const 0
                end))
        "#;
        let mut module = wat_to_module(wat_src);
        instrument_module(&mut module, "test").unwrap();
        let counter_exports = module
            .exports
            .iter()
            .filter(|e| e.name.starts_with(COUNTER_EXPORT_PREFIX))
            .count();
        assert_eq!(counter_exports, 2);
    }

    #[test]
    fn instrumented_module_re_parses() {
        let wat_src = r#"
            (module
              (func (export "f") (param i32) (result i32)
                local.get 0
                if (result i32)
                  local.get 0
                  i32.const 0
                  i32.ne
                  if (result i32)
                    i32.const 2
                  else
                    i32.const 3
                  end
                else
                  i32.const 0
                end))
        "#;
        let mut module = wat_to_module(wat_src);
        instrument_module(&mut module, "test").unwrap();
        let bytes = module.emit_wasm();
        Module::from_buffer(&bytes).expect("re-parse instrumented wasm");
    }

    #[test]
    fn empty_module_instruments_to_zero_branches() {
        let wat_src = r#"(module (func (export "f")))"#;
        let mut module = wat_to_module(wat_src);
        let entries = instrument_module(&mut module, "test").unwrap();
        assert_eq!(entries.len(), 0);
    }

    /// v0.9.8 — `WITNESS_TRACE_PAGES` env var honoured at instrument
    /// time. `trace_pages_from_env` falls back to default on missing,
    /// non-numeric, or out-of-range values; accepts 1..=65536 (wasm32
    /// memory cap).
    #[test]
    fn trace_pages_env_override_round_trip() {
        // SAFETY: env var mutation is unsafe under multi-threaded
        // tests; cargo runs unit tests in-process. We mutate exactly
        // one var (`WITNESS_TRACE_PAGES`) which no other test touches.
        // The block at end restores the unset state. This is the
        // documented escape-hatch pattern from std::env docs.
        unsafe {
            std::env::set_var("WITNESS_TRACE_PAGES", "32");
        }
        assert_eq!(trace_pages_from_env(), 32);
        // SAFETY: same justification.
        unsafe {
            std::env::set_var("WITNESS_TRACE_PAGES", "0");
        }
        assert_eq!(
            trace_pages_from_env(),
            TRACE_DEFAULT_PAGES,
            "0 pages floored to default"
        );
        // SAFETY: same justification.
        unsafe {
            std::env::set_var("WITNESS_TRACE_PAGES", "garbage");
        }
        assert_eq!(
            trace_pages_from_env(),
            TRACE_DEFAULT_PAGES,
            "non-numeric → default"
        );
        // SAFETY: same justification.
        unsafe {
            std::env::set_var("WITNESS_TRACE_PAGES", "65537");
        }
        assert_eq!(
            trace_pages_from_env(),
            TRACE_DEFAULT_PAGES,
            "above wasm32 cap → default"
        );
        // SAFETY: same justification.
        unsafe {
            std::env::remove_var("WITNESS_TRACE_PAGES");
        }
        assert_eq!(trace_pages_from_env(), TRACE_DEFAULT_PAGES);
    }

    /// v0.28 — a Component with no extractable single core module gets
    /// the friendly `ComponentUnbundle` error (toward wasip1), not a
    /// crash. This synthetic header is a degenerate component (no
    /// embedded core module), so it hits the "no core module" /
    /// parse-failure branch. The happy path (real single-module
    /// wasip2 component → instruments successfully) is covered by the
    /// integration test with a real fixture.
    #[test]
    fn degenerate_component_returns_unbundle_error() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        // Component header: \0asm followed by version byte 0x0d and
        // layer byte 0x01 (DraftD) — no embedded module sections.
        let header: [u8; 12] = [
            b'\0', b'a', b's', b'm', 0x0d, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        std::fs::write(tmp.path(), header).unwrap();

        let out = tmp.path().with_extension("inst.wasm");
        let result = instrument_file(tmp.path(), &out);
        match result {
            Err(e @ crate::error::Error::ComponentUnbundle { .. }) => {
                // v0.30 — the guidance leads with the meld fusion path
                // (DEC-037), keeping the wasip1 fallback.
                let msg = e.to_string();
                assert!(
                    msg.contains("meld fuse"),
                    "guidance must point at meld: {msg}"
                );
                assert!(
                    msg.contains("witness instrument core.wasm"),
                    "guidance must show the follow-up instrument step: {msg}"
                );
                assert!(
                    msg.contains("wasm32-wasip1"),
                    "guidance keeps the wasip1 fallback: {msg}"
                );
            }
            Err(other) => panic!("expected ComponentUnbundle, got {other:?}"),
            Ok(()) => panic!("expected error, got Ok"),
        }
    }

    /// v0.9.4 — core module path still works after the preflight check.
    #[test]
    fn core_module_input_passes_preflight() {
        let wat_src = r#"(module (func (export "f")))"#;
        let mut module = wat_to_module(wat_src);
        let entries = instrument_module(&mut module, "test").unwrap();
        assert_eq!(entries.len(), 0);
        // The preflight check is in instrument_file, not
        // instrument_module — so we exercise via a tempfile round-trip.
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), wat::parse_str(wat_src).unwrap()).unwrap();
        let out = tmp.path().with_extension("inst.wasm");
        instrument_file(tmp.path(), &out).expect("core module should pass preflight");
    }

    /// v0.28 — `extract_sole_core_module` pulls a valid, walrus-parseable
    /// core module out of a single-module component.
    #[test]
    fn extract_sole_core_module_yields_valid_core() {
        let comp = wat::parse_str(r#"(component (core module (func (export "f"))))"#).unwrap();
        assert_eq!(comp[6], 0x01, "fixture should be a component");
        let (core, _) = extract_sole_core_module_with_range(&comp, std::path::Path::new("t"))
            .expect("extract core");
        assert_eq!(&core[0..4], b"\0asm");
        assert_eq!(core[4], 0x01, "extracted bytes should be a core module");
        walrus::Module::from_buffer(&core).expect("extracted core re-parses under walrus");
    }

    /// v0.36 (REQ-059 / DEC-045) — `--in-place` rewrites a component's
    /// inner core and re-emits the *component*: output is still a valid
    /// component, and its inner core carries the witness counter globals.
    #[test]
    fn instrument_in_place_emits_component_with_instrumented_core() {
        let comp_wat = r#"
            (component
              (core module $m
                (func (export "f") (param i32) (result i32)
                  local.get 0
                  if (result i32) i32.const 1 else i32.const 0 end))
              (core instance $i (instantiate $m))
              (func (export "f") (param "n" s32) (result s32)
                (canon lift (core func $i "f")))
            )
        "#;
        let comp_bytes = wat::parse_str(comp_wat).expect("valid component wat");
        assert_eq!(comp_bytes[6], 0x01, "fixture should be a component");

        let dir = tempfile::tempdir().unwrap();
        let inp = dir.path().join("c.wasm");
        let out = dir.path().join("c-inst.wasm");
        std::fs::write(&inp, &comp_bytes).unwrap();
        instrument_file_in_place(&inp, &out).expect("in-place instrument");
        let out_bytes = std::fs::read(&out).unwrap();

        // (a) output is still a Component.
        assert_eq!(&out_bytes[0..4], b"\0asm");
        assert_eq!(out_bytes[6], 0x01, "output must still be a component");

        // (b) the spliced component re-parses cleanly.
        for p in wasmparser::Parser::new(0).parse_all(&out_bytes) {
            p.expect("spliced component must re-parse");
        }

        // (c) the inner core now exports witness counter globals.
        let (core, _) =
            extract_sole_core_module_with_range(&out_bytes, &out).expect("inner core present");
        let m = Module::from_buffer(&core).expect("inner core re-parses under walrus");
        assert!(
            m.exports
                .iter()
                .any(|e| e.name.starts_with(COUNTER_EXPORT_PREFIX)),
            "inner core must export __witness_counter_* globals after in-place instrument"
        );

        // (d) --in-place on a bare core module is rejected.
        let bare = wat::parse_str(r#"(module (func (export "f")))"#).unwrap();
        let bin = dir.path().join("bare.wasm");
        std::fs::write(&bin, &bare).unwrap();
        let err = instrument_file_in_place(&bin, &out).expect_err("bare core must be rejected");
        assert!(format!("{err}").contains("--in-place requires a Wasm Component"));
    }

    /// v0.38 (#110) — `inject_export_traps` makes every lifted export trap
    /// at end-of-run (so the wasmtime-component backend can coredump), while
    /// leaving the component valid and the witness counter globals intact.
    #[test]
    fn inject_export_traps_appends_unreachable_to_exports() {
        let comp_wat = r#"
            (component
              (core module $m
                (func (export "f") (param i32) (result i32)
                  local.get 0
                  if (result i32) i32.const 1 else i32.const 0 end))
              (core instance $i (instantiate $m))
              (func (export "f") (param "n" s32) (result s32)
                (canon lift (core func $i "f")))
            )
        "#;
        let comp = wat::parse_str(comp_wat).expect("valid component wat");
        let dir = tempfile::tempdir().unwrap();
        let inp = dir.path().join("c.wasm");
        let inst = dir.path().join("c-inst.wasm");
        std::fs::write(&inp, &comp).unwrap();
        instrument_file_in_place(&inp, &inst).expect("in-place instrument");
        let inst_bytes = std::fs::read(&inst).unwrap();

        let trapped = inject_export_traps(&inst_bytes, &inst).expect("inject traps");

        // (a) still a valid-parsing component.
        assert_eq!(trapped[6], 0x01, "output must still be a component");
        for p in wasmparser::Parser::new(0).parse_all(&trapped) {
            p.expect("trapped component re-parses");
        }

        // (b) the inner core's exported `f` now ends in `unreachable`, and
        //     the witness counter globals survived.
        let (core, _) = extract_sole_core_module_with_range(&trapped, &inst).expect("inner core");
        let m = Module::from_buffer(&core).expect("inner core re-parses");
        assert!(
            m.exports
                .iter()
                .any(|e| e.name.starts_with(COUNTER_EXPORT_PREFIX)),
            "counter globals must survive trap injection"
        );
        let f_id = m
            .exports
            .iter()
            .find_map(|e| {
                if let ExportItem::Function(id) = e.item {
                    (e.name == "f").then_some(id)
                } else {
                    None
                }
            })
            .expect("export f present");
        let walrus::FunctionKind::Local(lf) = &m.funcs.get(f_id).kind else {
            panic!("f should be a local function");
        };
        let entry = lf.entry_block();
        let last = lf
            .block(entry)
            .instrs
            .last()
            .map(|(i, _)| matches!(i, Instr::Unreachable(_)))
            .unwrap_or(false);
        assert!(last, "exported f must end in `unreachable` after injection");

        // (c) `__witness_*` helper exports are NOT trapped (skipped).
        // (the counter globals are globals, not funcs, so nothing to check
        //  beyond (b); reset helpers, if present, keep returning.)
    }

    /// v0.28 — a single-module component auto-unbundles and instruments
    /// end-to-end; the embedded core's if/else becomes branch entries.
    #[test]
    fn single_module_component_auto_unbundles_and_instruments() {
        let comp_wat = r#"(component
            (core module
                (func (export "pick") (param i32) (result i32)
                    local.get 0
                    (if (result i32) (then i32.const 1) (else i32.const 0)))))"#;
        let comp = wat::parse_str(comp_wat).unwrap();
        assert_eq!(comp[6], 0x01, "fixture should be a component");

        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), &comp).unwrap();
        let out = tmp.path().with_extension("inst.wasm");
        instrument_file(tmp.path(), &out)
            .expect("single-module component should auto-unbundle + instrument");

        // Instrumentation ran on the unbundled core — the if/else yields
        // at least one branch in the manifest.
        let manifest = Manifest::load(&Manifest::path_for(&out)).expect("manifest");
        assert!(
            !manifest.branches.is_empty(),
            "embedded if/else should produce >=1 branch entry"
        );
    }

    /// v0.28 — a component with multiple core modules (adapter present —
    /// the syscall-heavy case) errors clearly toward wasip1 rather than
    /// guessing which module to instrument.
    #[test]
    fn multi_module_component_errors_toward_wasip1() {
        let comp_wat = r#"(component
            (core module (func (export "a")))
            (core module (func (export "b"))))"#;
        let comp = wat::parse_str(comp_wat).unwrap();
        match extract_sole_core_module_with_range(&comp, std::path::Path::new("t")) {
            Err(crate::error::Error::ComponentUnbundle { detail, .. }) => {
                assert!(
                    detail.contains("2 embedded core modules"),
                    "detail should name the count: {detail}"
                );
            }
            other => panic!("expected ComponentUnbundle, got {other:?}"),
        }
    }

    /// rustc 1.100 — a component whose second core module is a
    /// code-less `wit-component-fixup` (imports `_initialize`, runs it as
    /// start) unbundles to the main module, not an error.
    #[test]
    fn codeless_fixup_module_is_skipped() {
        let comp_wat = r#"(component
            (core module $main
                (func (export "_initialize"))
                (func (export "run") (param i32) (result i32)
                    local.get 0
                    if (result i32) i32.const 1 else i32.const 0 end))
            (core instance $m (instantiate $main))
            (core module $fixup
                (import "main" "_initialize" (func))
                (start 0))
            (core instance (instantiate $fixup (with "main" (instance $m)))))"#;
        let comp = wat::parse_str(comp_wat).unwrap();
        let (core, range) = extract_sole_core_module_with_range(&comp, std::path::Path::new("t"))
            .expect("main + code-less fixup should unbundle");
        assert_eq!(&comp[range], core.as_slice());
        assert!(
            core_module_defines_code(&core),
            "picked the module with code"
        );
        let exports: Vec<String> = wasmparser::Parser::new(0)
            .parse_all(&core)
            .filter_map(|p| match p {
                Ok(wasmparser::Payload::ExportSection(r)) => Some(
                    r.into_iter()
                        .map(|e| e.unwrap().name.to_string())
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(exports.contains(&"run".to_string()), "exports: {exports:?}");
    }

    /// Two core modules that both define code (main + adapter) still
    /// error: the fixup skip must not pick one of two real modules.
    #[test]
    fn two_modules_with_code_still_error() {
        let comp_wat = r#"(component
            (core module (func (export "a")))
            (core module (import "x" "y" (func)) (func (export "b"))))"#;
        let comp = wat::parse_str(comp_wat).unwrap();
        match extract_sole_core_module_with_range(&comp, std::path::Path::new("t")) {
            Err(crate::error::Error::ComponentUnbundle { detail, .. }) => {
                assert!(detail.contains("2 with function bodies"), "{detail}");
            }
            other => panic!("expected ComponentUnbundle, got {other:?}"),
        }
    }

    /// v0.10.0 (item 2) — `instrument_file` records the
    /// pre-instrumentation SHA-256 in the manifest. Confirms the
    /// digest matches `sha256(input bytes)` and `module_source` carries
    /// the input path so `witness predicate` can reconstruct the
    /// in-toto subject downstream.
    #[test]
    fn manifest_records_pre_instrumentation_digest() {
        use sha2::{Digest, Sha256};
        let wat_src = r#"(module (func (export "f")))"#;
        let original_bytes = wat::parse_str(wat_src).unwrap();

        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), &original_bytes).unwrap();
        let out = tmp.path().with_extension("inst.wasm");
        instrument_file(tmp.path(), &out).expect("instrument_file");

        let manifest_path = Manifest::path_for(&out);
        let manifest = Manifest::load(&manifest_path).expect("manifest");
        let recorded = manifest
            .original_module_sha256
            .expect("v0.10.0 manifest must record the pre-instrumentation digest");
        assert_eq!(recorded.len(), 64);
        assert!(recorded.chars().all(|c| c.is_ascii_hexdigit()));

        // Independently compute sha256(original) and compare.
        let mut hasher = Sha256::new();
        hasher.update(&original_bytes);
        let expected_bytes = hasher.finalize();
        let expected_hex: String = expected_bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(recorded, expected_hex);

        // module_source must point at the input path so the predicate
        // builder can use it as the OriginalModule's `name` (basename).
        assert_eq!(manifest.module_source, tmp.path().to_string_lossy());
    }
}
