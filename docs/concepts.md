# witness — concepts

A single page that names every term you'll meet in a witness report
and walks one fixture row by row. Read this before the quickstart
if the truth-table block on first run looks like jargon, or after
the quickstart if you understand `./run.sh` but not its output.

The register is "Go/Python developer who has never read DO-178C."
No prior MC/DC theory required; aerospace context arrives in
section 7 only.

## 1. The 60-second pitch

witness shows which branches of your module the tests took, measured on an
instrumented copy. It can't tell whether every condition in the source was
shown. That has to be measured in the compiler, before it merges conditions.

You give `witness` a WebAssembly module. It adds counters to a copy, runs your
tests on that copy, and writes a **truth table** for each decision: which
branches every test took, and the result, if witness knows it. Every branch that
was reached is a gap, and the report suggests a row if one seems to be missing.
The result is often derived from the branches and can be wrong.

It measures the module after the compiler is done. The compiler may have merged
conditions, removed some, or turned a decision into arithmetic without a branch.
The module doesn't show that, so no result of witness says "every condition was
shown". Up to v0.46.4 it did say so ("proved", "full MC/DC"), and that could be
wrong ([#358](https://github.com/pulseengine/witness/issues/358)).

A run produces three artefacts: a JSON report, an LCOV file for
codecov, and a sigstore-compatible DSSE envelope. The signature shows
that the report wasn't changed, not that it is complete.

## 2. Vocabulary

Every term is defined here, with the version it landed and a
one-line example. Cross-reference back here whenever a report
field looks like jargon.

| Term | Plain-English definition | Example | Landed |
|------|-------------------------|---------|--------|
| **decision** | A complete Boolean expression the program evaluates to one outcome — typically the controlling expression of an `if`, `while`, or `match` arm guard. In a report, branches of one function that are at most 10 source lines apart count as **one** decision, so two short `if` below each other can be one. | `(year % 4 == 0 && year % 100 != 0) \|\| year % 400 == 0` is one decision with three conditions. | v0.6.0 |
| **condition** | One Boolean operand inside a decision. Counted per surviving operand *after rustc optimisation* — that may be fewer than the source has. | In the leap-year predicate the report shows two conditions; the `% 400 == 0` check gets no branch of its own, so witness does not measure it. | v0.6.0 |
| **branch** | A single Wasm `br_if` (or `if/else` arm, or `br_table` arm) the instrumenter inserted a counter at. One branch entry per surviving short-circuit jump. Numbered globally in the manifest as `branch 0`, `branch 1`, … | A two-condition `&&` chain compiles to two `br_if`s → two branches. | v0.1.0 |
| **row / truth table** | One execution of the decision recorded as a `(condition values, outcome)` tuple. The truth table is the union of rows seen across the run. Row ids start at 0. | `row 0: {c0=F} -> F` — one execution that short-circuited at the first condition. | v0.6.0 (schema), v0.6.1 (real captures) |
| **outcome** | The result of the decision on that row: `T`, `F`, or `?` (not known). witness mostly derives it from the branches, and then it **can be wrong** for `&&` and `\|\|`, because the compiler turns comparisons round. The report says so above the table; in JSON v3 it's the field `outcome_note`. | `row 1: {c0=T, c1=T} -> T`. | v0.6.0 |
| **interpretation** | Gone since v0.46.5. Up to v0.46.4 it said how a condition was "proved": `unique-cause` (both rows evaluated every condition), `masking` (a row skipped another condition) or `br-table-arm` (the arm was taken). | Only in older reports. | v0.6.0 to v0.46.4 |
| **`br_table` arm** | The decision is a Wasm `br_table` (jump table), and each "condition" is an arm. witness counts whether the arm was taken: `gap` with the reason `not_verified` if it was, `dead` if not. | `match` over an integer compiles to `br_table`. | v0.9.7 |
| **short-circuit** | Rust's `&&` and `\|\|` stop evaluating after the outcome is determined. The remaining conditions never run. Witness records this as a `*` (don't-care) in the row's evaluated map — the row only carries values for conditions that actually executed. | `false && expensive()` — `expensive()` never runs; only `c0=F` is recorded. | v0.6.0 |
| **don't-care (`*`)** | A condition that did not execute on this row, displayed as `*` or simply omitted from the row's `evaluated` map. NOT "we don't know" — "the runtime never reached it." | `row 0: {c0=F} -> F` — c1 short-circuited, no `*` printed because the table only lists evaluated cells. | v0.6.0 |
| **proved** | Status in reports up to v0.46.4. It could be wrong (#358). witness no longer writes it; read it as a gap. The field `conditions_proved` stays and is always 0. | Only in older reports. | v0.6.0 to v0.46.4 |
| **not verified** | Reason for a gap (`not_verified`): your tests took this branch both ways, as far as witness can tell with different results, but it can't tell whether every condition in the source was shown. For a `br_table` arm: they took it. | `c0 (branch 0): GAP, not verified`. | v0.46.5 |
| **gap** | Status: the condition was evaluated, but nothing shows that it decided the result. Either a row seems to be missing, and the report suggests one, or the reason is `not_verified`. | `c1 (branch 1): GAP — try a row {c0=T, c1=T} (outcome must differ from row 4)`. | v0.6.0 |
| **dead** | Status: condition was never evaluated in any row. Either the runtime never reached it, or it's permanently short-circuited by upstream conditions in the rows you ran. | `c2 (branch 11): DEAD — never evaluated in any row`. | v0.6.0 |
| **chain_kind** | Wasm-level classification of a decision's `br_if` chain. `And` = every br_if branches on FALSE (the standard `&&` lowering); `Or` = every br_if branches on TRUE (the `\|\|` lowering); `Mixed` = both patterns; `Unknown` = couldn't classify. The runner uses this to derive per-row outcomes from condition values. | A four-condition `&&` chain → `chain_kind: And`. | v0.8.0 |
| **BrTableTarget / BrTableDefault** | Branch kinds for `br_table` (Wasm jump tables, used by `match` on integers). `BrTableTarget` covers one arm of the table; `BrTableDefault` covers the fall-through. Per-arm counters live separately from `BrIf` counters. | `match x { 0 => …, 1 => …, _ => … }` → 2 `BrTableTarget` + 1 `BrTableDefault`. | v0.9.7 |
| **trace_health.ambiguous_rows** | Header field on every report. `true` means the trace parser engaged — i.e. real rows were captured from the trace memory and reconciled into a truth table. **Not** "the rows are ambiguous." Misnamed; v0.10.0 will rename to `trace_parser_active`. | `"trace_health": {"ambiguous_rows": true, "rows": 5, ...}` is the success state. | v0.6.0 (field), v0.10.0 (rename pending) |
| **trace_health.overflow** | True if the trace memory was full, so records are missing. `witness run` then exits with 1, and every report starts with `INCOMPLETE`, exits with 1 and counts no decision as full. Instrument again with a higher `WITNESS_TRACE_PAGES`. Up to v0.46.4 no real run set it: the instrumented program aborted instead. | `"overflow": false` on a complete run. | v0.6.0, set since v0.46.5 |
| **WITNESS_TRACE_PAGES** | Env var honoured at `witness instrument` time. Each Wasm page is 64 KiB; default 16 = 1 MiB of trace memory. Bump for fuzz harnesses. | `WITNESS_TRACE_PAGES=64 witness instrument …` | v0.9.8 |
| **DSSE envelope** | Dead Simple Signing Envelope — sigstore-format JSON wrapping a signed payload. Witness emits one envelope per run; payload is the in-toto Statement. | `envelope.json`. Verifies under `cosign verify-blob` from v0.10.0 onward. | v0.6.4 |
| **in-toto Statement** | The unsigned JSON inside the DSSE envelope. Standard supply-chain provenance shape: a `subject` (the wasm file's sha256), a `predicateType` (the schema URL), a `predicate` body. | `predicate type: https://pulseengine.eu/witness-coverage/v1`. | v0.6.3 (unsigned), v0.6.4 (signed) |
| **predicateType `witness-coverage/v1`** | The branch-coverage Statement: total branches, covered branches, per-function tallies, uncovered list. Suitable for codecov-style consumers. Truth table is **not** signed — only the branch summary is. | The default `witness predicate` output through v0.9.x. | v0.6.4 |
| **predicateType `witness-mcdc/v1`** | The Statement with the truth tables: every decision with its rows, and a sha256 of the canonical JSON. `/v2` and `/v3` add fields. | `witness predicate --kind mcdc`. | v0.10.0 |
| **ambiguous_rows** | See trace_health.ambiguous_rows above. Same field, two callsites. Rename to `trace_parser_active` is in v0.10.0 scope. | (see above) | v0.6.0 |
| **interpretation_polarity** | New v0.10.0 report-header field. Documents whether condition values are "wasm-level early-exit-fired" (today's behaviour) or "source-level Boolean value" (the post-v0.10 default if normalisation lands). Lets a downstream consumer detect the inversion. | `"interpretation_polarity": "wasm-early-exit"`. | v0.10.0 (planned) |

## 3. The leap-year fixture, walked row by row

`witness new my-fixture` scaffolds a Rust crate exporting a single
`is_leap` function. The predicate is the textbook leap-year rule:

```rust
#[inline(never)]
fn is_leap_year(year: u32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn is_leap(year: i32) -> i32 {
    is_leap_year(year as u32) as i32
}
```

Source has three conditions: `year % 4 == 0`, `year % 100 != 0`,
and `year % 400 == 0`. The third gets no branch of its own in the
compiled module, so witness reports two conditions and does not measure
the third.

The scaffolded `run.sh` invokes five years:

| Year | Source-level evaluation | What rustc-compiled wasm sees |
|------|-------------------------|--------------------------------|
| 2001 | `2001 % 4 == 0` is **F** → short-circuits at the first `&&` arm; whole decision is F | one branch fires: c0 (the early-exit) |
| 2004 | `2004 % 4 == 0` is T; `2004 % 100 != 0` is T; outcome T (the `\|\|` doesn't need to look at `% 400`) | c0 doesn't fire (no early exit); c1 fires and jumps to "leap year"; outcome T |
| 2100 | `2100 % 4 == 0` is T; `2100 % 100 != 0` is **F** → short-circuits the `&&`; checks `% 400 == 0` → F → outcome F | neither c0 nor c1 fires; the `% 400` check has no branch, it is the function's return value; outcome F |
| 2000 | T, F, T → outcome T | neither c0 nor c1 fires; the `% 400` check gives T |
| 1900 | T, F, F → outcome F | the same as 2100, in a row of its own |

Output of `witness report --format mcdc` with v0.46.5:

```
NOT VERIFIED: witness shows which branches of your module the tests took, measured on an instrumented copy. It can't tell whether every condition in the source was shown. That has to be measured in the compiler, before it merges conditions.
module: i.wasm
decisions: 0/1 full MC/DC; conditions: 0 proved, 2 gap, 0 dead
not verified: 2 of the conditions counted as gap

decision #0 src/lib.rs:33: NoWitness
  NOTE: 1 trailing operand(s) of this decision produce its value and have no branch, so witness never observes them (reason: unobserved_tail_conditions). Row outcomes come from the real return value, never inferred from conditions; they can be wrong for a small array or struct.
  truth table:
    row 0: {c0=T} -> F
    row 1: {c0=F, c1=T} -> T
    row 2: {c0=F, c1=F} -> F
    row 3: {c0=F, c1=F} -> T
    row 4: {c0=F, c1=F} -> F
  conditions:
    c0 (branch 0): GAP, not verified
    c1 (branch 1): GAP, not verified
```

What the lines mean:

**`NOT VERIFIED`** stands at the top whenever a condition has that reason.

**`conditions: 0 proved, 2 gap, 0 dead`**: nothing is ever proved. Both
conditions count as a gap. The next line says for how many of them your tests
took the branch both ways.

**The note about the last operand**: here witness noticed that `% 400 == 0` has
no branch. It doesn't always notice (#358).

**`row 0: {c0=T} -> F`** is year 2001. `c0=T` means that the branch was taken,
not that `year % 4 == 0` was true: the branch leaves the decision when the
condition is false. Section 4 explains that. `c1` is missing because it was
never evaluated.

**`row 1: {c0=F, c1=T} -> T`** is year 2004: divisible by 4, not by 100.

**`row 2` and `row 3`** are the years 2100 and 2000. Both have
`{c0=F, c1=F}`, but one result is F and the other T. The third condition,
which has no column, made the difference.

**`row 4`** is year 1900, the same as 2100.

**`c0 (branch 0): GAP, not verified`**: your tests took this branch both ways.
It still isn't proof: witness can't tell which conditions of the source it
doesn't see.

Here the results come from the return value of the function. For most decisions
witness derives them from the branches instead, and the report then says
"truth table (result as witness derived it from the branches; it can be wrong)". The
compiler often turns a comparison round, for example `b > 5` into `b <= 5`, and
witness doesn't notice.

## 4. The polarity inversion, named explicitly

This is the single biggest gotcha in reading a witness report and
the v0.10.0 proposal flags it as the load-bearing reviewer-trust
finding. Read this section before you publish a truth table to a
DER (Designated Engineering Representative).

**The mechanic.** When rustc lowers `if a { ... }` to Wasm, it
emits roughly:

```
local.get $a   ;; push a's value
i32.eqz        ;; invert — push !a
br_if N        ;; branch if top-of-stack is true (i.e. if !a)
;; ... `then` body here, only reached when a was TRUE
```

Witness instruments the `br_if` and counts when it fires. The
br_if fires when `!a`, i.e. when `a` is false. Witness records
that as the **condition value** for c-N.

**The consequence.** In the truth table column `c0=T`, the `T`
records "the br_if fired" — which means the early-exit was taken,
which (for an `&&`-chain `br_if` that branches on FALSE) means the
*source condition was FALSE*. The polarities are inverted relative
to what a fresh reader assumes.

**Worked example.** Consider an `&&`-chain decision `a && b`:

- **Source level**: `a=T, b=F → outcome F`.
- **Wasm level** (rustc lowering): a's br_if branches when !a; b's
  br_if branches when !b. For `a=T, b=F`: a's br_if doesn't fire
  (a was T, !a is F); b's br_if fires (b was F, !b is T).
- **Witness records**: `c0=F` (a's br_if didn't fire), `c1=T` (b's
  br_if did fire), outcome F.
- **Reader expectation**: `c0=T, c1=F → outcome F` (matching the
  source values).

The two are exact inverses, condition by condition.

**The same in the leap-year example.** Section 3 shows
`row 1: {c0=F, c1=T} -> T` for the year 2004. In the source both
conditions are true: 2004 is divisible by 4 and not by 100. `c0=F` means
that the first branch, which leaves the decision for years not divisible
by 4, was not taken. `c1=T` means that the second one was taken: it jumps
to "leap year". So one column is inverted and the other isn't. The letters
alone don't tell you which.

**Why witness records the wasm value, not the source value.** Two
reasons. First, witness measures what runs — and what runs is the
`br_if`. Second, MC/DC's independent-effect criterion cares about
*changes* in condition values, not absolute polarity: if you flip
every column in every row, the proving pairs are still proving
pairs. So polarity doesn't change which rows form a pair.

**Why a reviewer should still read this section.** The truth table
cells mislead anyone assuming source polarity. v0.10.0 ships the explainer (this page) plus a
new report-header field, `interpretation_polarity:
"wasm-early-exit"`, so a downstream consumer can detect the
inversion and either show source-equivalent values or present the
table with a polarity note. (v0.10.0 proposal item 4. Behind a
`--wasm-polarity` flag for backward compat.)

Until that field lands, treat the truth-table column header as
"the br_if fired" rather than "the source condition was true".

## 5. The MC/DC criterion, in plain language

MC/DC = Modified Condition / Decision Coverage. The criterion has
one sentence at its core:

> Every condition in a decision has been shown to *independently*
> affect the decision's outcome.

Operationally: for each condition c, find two rows in the truth
table such that

1. c has a different value in row A versus row B, and
2. all other evaluated conditions are unchanged (or, under masking,
   short-circuited and provably masked), and
3. the outcome differs between row A and row B.

witness doesn't report such pairs. The criterion asks for a pair for every
condition of the *decision in the source*, and witness doesn't know how many
there were. It can also be wrong about the outcome of a row.

Worked example, two conditions, four rows.

Decision `a && b`, hypothetical Boolean a, b:

```
row 0: {a=F}        -> F     (short-circuit on a=F)
row 1: {a=T, b=T}   -> T
row 2: {a=T, b=F}   -> F
row 3: {a=F}        -> F     (duplicate of row 0; ignored for proofs)
```

(Here we use **source-level** Boolean values for clarity; the wasm
report inverts them per section 4.)

**Pair for a:** row 0 vs row 1.
- a flips: F → T.
- Outcome flips: F → T.
- Other condition (b): not evaluated in row 0 (short-circuited);
  evaluated as T in row 1. Under unique-cause MC/DC this pair
  doesn't qualify (b isn't held constant — it's missing in one
  row). Under **masking MC/DC** the pair *does* qualify, because
  the short-circuit in row 0 logically masks b's effect. DO-178C
  accepts masking.

**Pair for b:** row 1 vs row 2.
- b flips: T → F.
- Outcome flips: T → F.
- a is held at T in both rows. Strict — both rows fully evaluated
  both conditions.

If you know that the decision has only these two conditions, that is MC/DC.
witness can't know it. The leap-year decision in section 3 has a third one.

What the criterion **does not** require:

- That every combination of condition values runs (that's `MC/DC^*`
  / multiple-condition coverage, a stricter criterion).
- That conditions evaluate in any particular order.
- That outcomes match a specification (MC/DC is structural, not
  functional — "did each condition flip the outcome?", not "did
  the function compute the right answer?"). You still need
  property tests / requirement-driven tests on top.

## 6. What is signed

`witness predicate` builds an in-toto Statement, `witness attest` signs it as a
DSSE envelope, and `witness verify` checks it against the public key.

- `--kind coverage` (default, `witness-coverage/v1`): total and covered
  branches, the counts per function, and the branches never taken.
- `--kind mcdc` (`witness-mcdc/v1`, `/v2` or `/v3`): the truth tables and the
  status of every condition, with a sha256 over the canonical JSON.
  `witness verify --check-content` compares the two.

The signature shows that nobody changed the statement. It doesn't make a gap
smaller: a signed report has the same limits as an unsigned one. Envelopes from
older versions stay valid, and so do their "proved" results, which can be wrong.
`witness attest` refuses to sign a predicate that still claims them.

The JSON Schemas are in `docs/schemas/`.

## 7. Where this comes from — DO-178C and post-preprocessor C

DO-178C is the airworthiness software standard. Its 1992 predecessor
DO-178B introduced MC/DC for Level A software (catastrophic
failure consequence). The 2002 DO-178C revision and its companion
DO-330 / DO-332 stayed compatible. Here's the one piece of context
that matters for understanding witness's positioning.

**The post-preprocessor C precedent.** When DO-178B accepted MC/DC
for C code, the natural question was: which form of the source do
you measure? The C preprocessor expands macros, includes headers,
runs `#if` directives — by the time the compiler sees code, it's
not what the developer wrote. DO-178B accepted measuring
**post-preprocessor C** because that's what the compiler actually
compiles. Coverage of the macro-expanded text is meaningful;
coverage of the un-expanded text is a fiction. The community
litigated this and converged.

**Why witness doesn't inherit it.** The preprocessor keeps the conditions of a
decision. A compiler doesn't have to: it can merge `x == 77 || c > 5` into one
comparison, or compute the whole decision without a branch. Then the module has
fewer conditions than the source, and nothing in it says so. That is why witness
reports branches of the module, and why MC/DC of the source has to be measured
in the compiler, before it merges conditions. For Rust,
[rustc's MC/DC work](https://github.com/rust-lang/rust/issues/124144) is the
place to look.

---

That's the whole concepts page. If you came here from the
quickstart's truth-table block, sections 2 (vocabulary) and 3
(walkthrough) are enough to read your first report. If you came
here as a reviewer, sections 4 (polarity), 6 (signed evidence),
and 7 (DO-178C lineage) are the load-bearing additions on top.
