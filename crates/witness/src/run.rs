//! Wasmtime-embedded runner for `witness run`.
//!
//! Witness depends on `witness-core` for the run-record types
//! ([`witness_core::run_record::RunRecord`] et al.) and adds the
//! `wasmtime`-based execution path here. The pure-data merge / load /
//! save APIs live in witness-core; only the runtime concerns stay in
//! the binary crate (which can't compile to `wasm32-wasip2` because
//! wasmtime doesn't).
//!
//! # Two execution modes (since v0.2)
//!
//! - **Embedded wasmtime** (default). Instantiate the module, invoke
//!   the user-specified exports, read each `__witness_counter_*`
//!   global, write the run JSON.
//! - **Subprocess harness** (`--harness <cmd>`). Spawn a subprocess
//!   with `WITNESS_MODULE` / `WITNESS_MANIFEST` / `WITNESS_OUTPUT` env
//!   vars set; merge its counter snapshot with the manifest.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use wasmtime::{Config, Engine, Linker, Module, Store, Val};
use wasmtime_wasi::WasiCtxBuilder;
use wasmtime_wasi::p1::WasiP1Ctx;
use witness_core::Result;
use witness_core::error::Error;
use witness_core::instrument::{
    BRCNT_EXPORT_PREFIX, BRVAL_EXPORT_PREFIX, COUNTER_EXPORT_PREFIX, ChainKind, Decision,
    InlineContext, Manifest, RETURNED_EXPORT, ROW_RESET_EXPORT, TRACE_FORMAT, TRACE_HEADER_BYTES,
    TRACE_LOST_MASK, TRACE_MEMORY_EXPORT, TRACE_RECORD_BYTES, TRACE_RESET_EXPORT,
};
use witness_core::run_record::{
    BranchHit, DecisionRecord, DecisionRow, HarnessSnapshot, RunRecord, TraceHealth,
};

/// Options for `run_module`. Constructed by the CLI layer; exposed as a
/// struct so library callers can drive witness programmatically.
pub struct RunOptions<'a> {
    pub module: &'a Path,
    pub manifest: PathBuf,
    pub output: &'a Path,
    /// Exports to invoke (embedded-runtime mode). Each export must take
    /// no parameters and return zero or one value.
    pub invoke: Vec<String>,
    /// v0.9.6 — exports to invoke with positional typed arguments.
    /// Each entry is `name:val,val,...` (values parsed against the
    /// export's param types via `func.ty()`). Eliminates the
    /// `core::hint::black_box` wrapper-export pattern users hit when
    /// exercising functions whose inputs would otherwise be folded.
    pub invoke_with_args: Vec<String>,
    /// If true, call `_start` automatically before any `invoke` entries
    /// (the WASI "command" convention). Ignored when `harness` is `Some`.
    pub call_start: bool,
    /// v0.11.3 — auto-invoke every no-arg, non-witness export the
    /// module exposes (after explicit `invoke` / `invoke_with_args`
    /// entries). Filters out `__witness_*` instrumentation exports,
    /// `_start`, `_initialize`, non-function exports, and any
    /// function whose signature has parameters. Ignored when
    /// `harness` is `Some`. Pairs with `witness new --all-exports`.
    pub invoke_all: bool,
    /// Subprocess harness command. When set, witness spawns this command
    /// instead of running the module via embedded wasmtime.
    pub harness: Option<String>,
    /// v0.38 (#110) — run an instrumented **component** through wasmtime's
    /// component model and read counters back via a coredump (the
    /// trap-snapshot backend). The artifact must be an `--in-place`
    /// instrumented component; witness injects end-of-export traps in
    /// memory. Counters-only (v1, branch coverage). The second runtime
    /// for the differential `cross-check` (REQ-058) alongside kiln.
    pub component_backend: bool,
    /// v0.41 (#180) — synthesise implementations for unsatisfied component
    /// imports (hardware seams that can't exist under wasmtime) so a driver can
    /// run to completion. `Some(Zero)` returns the zero value of each result
    /// type; `Some(Trap)` traps on first call (to prove a seam is not reached).
    /// `None` leaves imports unsatisfied (instantiation fails, as before).
    /// Only applies to the `--backend wasmtime-component` path.
    pub stub_imports: Option<StubImports>,
}

/// How to synthesise unsatisfied component imports (#180).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StubImports {
    /// Return the zero value of each result type (0 / false / "" / empty / None).
    Zero,
    /// Trap on first call — proves the seam is not reached on a given path.
    Trap,
}

/// Run the instrumented `module`, writing a `RunRecord` to `options.output`.
pub fn run_module(options: &RunOptions<'_>) -> Result<()> {
    if let Some(cmd) = options.harness.as_deref() {
        run_via_harness(options, cmd)?;
    } else if options.component_backend {
        run_via_wasmtime_component(options)?;
    } else {
        run_via_embedded(options)?;
    }
    save_and_check(&RunRecord::load(options.output)?, options.output)
}

/// v0.38 (#110, DEC-044) — run an instrumented **component** through
/// wasmtime's component model and read branch counters back from a
/// `WasmCoreDump`.
///
/// witness injects an end-of-export trap ([`inject_export_traps`]) so each
/// invoked export runs its body (firing the counters) and then traps; the
/// trap yields a coredump whose inner-core instance still holds the
/// `__witness_counter_*` globals — the only public way to read them from a
/// component run (wasmtime 45 exposes no `component::Instance` global
/// accessor). v1 is counters-only (branch coverage), no-arg exports. This
/// is the second runtime for the differential `cross-check` (REQ-058),
/// alongside the kiln harness.
/// The zero value of a component `Type` (#180) — the synthesised return of a
/// stubbed import. Primitives → 0/false/''/empty; aggregates → recurse; option →
/// none; result → ok(zero); enum/variant → first case. Resource / future / stream
/// results have no zero value; those bail with a clear message at call time.
fn zero_val(ty: &wasmtime::component::types::Type) -> anyhow::Result<wasmtime::component::Val> {
    use wasmtime::component::Val;
    use wasmtime::component::types::Type as T;
    Ok(match ty {
        T::Bool => Val::Bool(false),
        T::S8 => Val::S8(0),
        T::U8 => Val::U8(0),
        T::S16 => Val::S16(0),
        T::U16 => Val::U16(0),
        T::S32 => Val::S32(0),
        T::U32 => Val::U32(0),
        T::S64 => Val::S64(0),
        T::U64 => Val::U64(0),
        T::Float32 => Val::Float32(0.0),
        T::Float64 => Val::Float64(0.0),
        T::Char => Val::Char('\0'),
        T::String => Val::String(String::new()),
        T::List(_) => Val::List(Vec::new()),
        // wasmtime 48 — component-model fixed-length lists. Unlike `list`,
        // the length is part of the type, so the zero is `len` zeroes of
        // the element type, not an empty vec.
        T::FixedLengthList(l) => {
            let elem = zero_val(&l.ty())?;
            Val::FixedLengthList(vec![elem; usize::try_from(l.len())?])
        }
        T::Map(_) => Val::Map(Vec::new()),
        T::Flags(_) => Val::Flags(Vec::new()),
        T::Option(_) => Val::Option(None),
        T::Tuple(t) => {
            let mut vs = Vec::new();
            for et in t.types() {
                vs.push(zero_val(&et)?);
            }
            Val::Tuple(vs)
        }
        T::Record(r) => {
            let mut vs = Vec::new();
            for f in r.fields() {
                vs.push((f.name.to_string(), zero_val(&f.ty)?));
            }
            Val::Record(vs)
        }
        T::Enum(e) => {
            let first = e
                .names()
                .next()
                .ok_or_else(|| anyhow::anyhow!("cannot zero an empty enum"))?;
            Val::Enum(first.to_string())
        }
        T::Variant(v) => {
            let case = v
                .cases()
                .next()
                .ok_or_else(|| anyhow::anyhow!("cannot zero an empty variant"))?;
            let payload = match case.ty {
                Some(pt) => Some(Box::new(zero_val(&pt)?)),
                None => None,
            };
            Val::Variant(case.name.to_string(), payload)
        }
        T::Result(r) => {
            // The zero of a result is `ok`, with a zero payload if `ok` has a type.
            let payload = match r.ok() {
                Some(okt) => Some(Box::new(zero_val(&okt)?)),
                None => None,
            };
            Val::Result(Ok(payload))
        }
        T::Own(_) | T::Borrow(_) => anyhow::bail!(
            "--stub-imports cannot synthesise a zero value for a resource-typed result; \
             use --stub-imports=trap for this seam"
        ),
        T::Future(_) | T::Stream(_) | T::ErrorContext => anyhow::bail!(
            "--stub-imports cannot synthesise a zero value for an async (future/stream) result"
        ),
    })
}

fn run_via_wasmtime_component(options: &RunOptions<'_>) -> Result<()> {
    let manifest = Manifest::load(&options.manifest)?;
    if manifest.trace_format == 0 {
        // Without the end marker every call would look aborted.
        return Err(Error::Runtime(anyhow::anyhow!(
            "this component was instrumented by witness v0.46.4 or older, and then witness can't \
             tell whether a call was aborted. Instrument it again with this version."
        )));
    }
    let comp_bytes = std::fs::read(options.module).map_err(Error::Io)?;
    let trapped = witness_core::instrument::inject_export_traps(&comp_bytes, options.module)
        .map_err(|e| Error::Runtime(anyhow::anyhow!("inject export traps: {e}")))?;

    let mut config = Config::new();
    config.coredump_on_trap(true);
    let engine = Engine::new(&config).map_err(|e| Error::Runtime(e.into()))?;
    let component = wasmtime::component::Component::from_binary(&engine, &trapped)
        .map_err(|e| Error::Runtime(e.into()))?;

    // Untyped component calls need an exactly-sized results buffer, and the
    // injected trap fires *after* the body computes its result — so size the
    // buffer per export from the component type.
    let mut result_counts: HashMap<String, usize> = HashMap::new();
    for (name, item) in component.component_type().exports(&engine) {
        // wasmtime 46 — `exports()` yields `ComponentExtern`; the item type
        // moved to its `.ty` field.
        if let wasmtime::component::types::ComponentItem::ComponentFunc(ft) = item.ty {
            result_counts.insert(name.to_string(), ft.results().len());
        }
    }

    // v0.39 (#109/#110) — supply WASI-p2 so components with `wasi:*` imports
    // instantiate and run. A bare linker fails on the first wasi import — the
    // wall for syscall-heavy / real WASI components (the embedded runtime is
    // preview1-only). wasmtime-wasi is the mature p2 host.
    struct WasiComp {
        ctx: wasmtime_wasi::WasiCtx,
        table: wasmtime_wasi::ResourceTable,
    }
    impl wasmtime_wasi::WasiView for WasiComp {
        fn ctx(&mut self) -> wasmtime_wasi::WasiCtxView<'_> {
            wasmtime_wasi::WasiCtxView {
                ctx: &mut self.ctx,
                table: &mut self.table,
            }
        }
    }
    let mut store: Store<WasiComp> = Store::new(
        &engine,
        WasiComp {
            ctx: WasiCtxBuilder::new().inherit_stdio().build(),
            table: wasmtime_wasi::ResourceTable::new(),
        },
    );
    let mut linker: wasmtime::component::Linker<WasiComp> =
        wasmtime::component::Linker::new(&engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker).map_err(|e| Error::Runtime(e.into()))?;

    // #180 — synthesise unsatisfied component imports (hardware seams that can't
    // exist under wasmtime) so a driver runs to completion. WASI is provided for
    // real above and never stubbed; only the remaining non-wasi imports are.
    let mut stubbed_imports: Vec<String> = Vec::new();
    if let Some(mode) = options.stub_imports {
        use wasmtime::component::types::ComponentItem;
        // Collect first — defining stubs borrows the linker mutably.
        let import_instances: Vec<(String, wasmtime::component::types::ComponentInstance)> =
            component
                .component_type()
                .imports(&engine)
                .filter(|(name, _)| !name.starts_with("wasi:"))
                .filter_map(|(name, ext)| {
                    // Only instance imports carry stubbable functions (bare-func /
                    // resource / type imports aren't the hardware-seam case #180 is
                    // about); leave anything else unsatisfied so it fails loudly.
                    if let ComponentItem::ComponentInstance(inst) = ext.ty {
                        Some((name.to_string(), inst))
                    } else {
                        None
                    }
                })
                .collect();
        for (iname, inst) in import_instances {
            let funcs: Vec<String> = inst
                .exports(&engine)
                .filter(|(_, e)| matches!(e.ty, ComponentItem::ComponentFunc(_)))
                .map(|(fname, _)| fname.to_string())
                .collect();
            if funcs.is_empty() {
                continue;
            }
            let mut li = linker
                .instance(&iname)
                .map_err(|e| Error::Runtime(e.into()))?;
            for fname in funcs {
                let qualified = format!("{iname}#{fname}");
                match mode {
                    StubImports::Zero => li
                        .func_new(&fname, move |_store, ft, _params, results| {
                            for (slot, ty) in results.iter_mut().zip(ft.results()) {
                                *slot = zero_val(&ty).map_err(wasmtime::Error::from_anyhow)?;
                            }
                            Ok(())
                        })
                        .map_err(|e| Error::Runtime(e.into()))?,
                    StubImports::Trap => {
                        let q = qualified.clone();
                        li.func_new(&fname, move |_store, _ft, _params, _results| {
                            Err(wasmtime::Error::msg(format!(
                                "stubbed import `{q}` was called (--stub-imports=trap)"
                            )))
                        })
                        .map_err(|e| Error::Runtime(e.into()))?
                    }
                }
                stubbed_imports.push(qualified);
            }
        }
        if !stubbed_imports.is_empty() {
            // Loud: a coverage result measured against stubbed seams is a weaker
            // claim than one against the real seams. Say so on stderr; the run
            // JSON records `stubbed_imports` as durable evidence.
            #[allow(clippy::print_stderr)]
            {
                let kind = match mode {
                    StubImports::Zero => "zero-returning",
                    StubImports::Trap => "trapping",
                };
                eprintln!(
                    "warning: --stub-imports synthesised {} unsatisfied import(s) as {kind} stubs;",
                    stubbed_imports.len(),
                );
                eprintln!(
                    "         coverage measured against stubbed seams is a weaker claim. Recorded"
                );
                eprintln!("         in the run JSON as `stubbed_imports`.");
            }
        }
    }

    let instance = linker
        .instantiate(&mut store, &component)
        .map_err(|e| Error::Runtime(e.into()))?;

    if options.invoke.is_empty() {
        return Err(Error::Runtime(anyhow::anyhow!(
            "--backend wasmtime-component needs at least one --invoke <export> \
             (v1 is no-arg, counters-only)"
        )));
    }

    let mut invoked: Vec<String> = Vec::new();
    let mut aborted_calls: Vec<String> = Vec::new();
    let mut ends_before = 0;
    let mut counter_values: HashMap<u32, u64> = HashMap::new();
    for raw in &options.invoke {
        // The component backend is no-arg (v1); drop any `=args` suffix the core
        // backend uses. Then resolve the export: a bare top-level function, or —
        // the common WIT case — a function *inside an exported interface instance*
        // named `pkg:ns/iface@ver#func` (e.g. `gust:switch/fsm@0.1.0#frame-check`).
        // #194: the old flat `get_func` never descended into the instance, so no
        // WIT-interface export ever resolved and `--stub-imports` was unreachable.
        let name = raw.split('=').next().unwrap_or(raw);
        let (func, n_res) = 'resolve: {
            if let Some(f) = instance.get_func(&mut store, name) {
                break 'resolve Some((f, result_counts.get(name).copied().unwrap_or(0)));
            }
            if let Some((iface, fname)) = name.rsplit_once('#')
                && let Some((_, iface_idx)) = instance.get_export(&mut store, None, iface)
                && let Some((item, func_idx)) =
                    instance.get_export(&mut store, Some(&iface_idx), fname)
                && let Some(f) = instance.get_func(&mut store, func_idx)
            {
                let n_res =
                    if let wasmtime::component::types::ComponentItem::ComponentFunc(ft) = item {
                        ft.results().len()
                    } else {
                        0
                    };
                break 'resolve Some((f, n_res));
            }
            None
        }
        .ok_or_else(|| {
            Error::Runtime(anyhow::anyhow!(
                "export `{name}` not found — for the component backend, name a function \
                 inside an exported interface as `pkg:ns/iface@ver#func`"
            ))
        })?;
        let mut results = vec![wasmtime::component::Val::Bool(false); n_res];
        let err = match func.call(&mut store, &[], &mut results) {
            Ok(()) => {
                return Err(Error::Runtime(anyhow::anyhow!(
                    "export `{name}` returned without trapping — the coredump backend \
                     needs the injected end-of-export trap (is `{}` an --in-place artifact?)",
                    options.module.display()
                )));
            }
            Err(e) => e,
        };
        let dump = err
            .downcast_ref::<wasmtime::WasmCoreDump>()
            .ok_or_else(|| {
                Error::Runtime(anyhow::anyhow!("trap from `{name}` carried no coredump"))
            })?;
        // The end marker goes up by one before each injected trap. One frame: the trap is the
        // invoked export's own, not that of an export it called.
        let only_frame = dump.frames().len() == 1;
        // `Instance` is Copy; collect to release the borrow on `err`/`dump`.
        let insts: Vec<wasmtime::Instance> = dump.instances().to_vec();
        invoked.push(name.to_string());
        let ends = insts
            .iter()
            .find_map(|i| i.get_global(&mut store, RETURNED_EXPORT))
            .and_then(|g| g.get(&mut store).i32())
            .unwrap_or(0);
        if ends == ends_before || !only_frame {
            aborted_calls.push(name.to_string());
        }
        ends_before = ends;
        // Counters are cumulative globals; read after each call (last wins).
        for branch in &manifest.branches {
            let gname = format!("{COUNTER_EXPORT_PREFIX}{}", branch.id);
            for inst in &insts {
                let Some(g) = inst.get_global(&mut store, &gname) else {
                    continue;
                };
                // SAFETY-REVIEW: counters are i64 by construction (v0.32),
                // initialised to 0; reinterpreting the signed value as
                // unsigned preserves magnitude for any non-wrapped counter.
                // Mirrors the embedded path's counter read.
                #[allow(
                    clippy::wildcard_enum_match_arm,
                    clippy::cast_sign_loss,
                    clippy::as_conversions
                )]
                let v = match g.get(&mut store) {
                    Val::I64(v) => v as u64,
                    Val::I32(v) => u64::from(v as u32),
                    _ => continue,
                };
                counter_values.insert(branch.id, v);
                break;
            }
        }
    }

    let mut record = build_run_record(
        &manifest,
        &counter_values,
        options.module,
        invoked,
        stubbed_imports,
    );
    record.trace_health.aborted_calls = aborted_calls;
    record.save(options.output)
}

fn run_via_embedded(options: &RunOptions<'_>) -> Result<()> {
    let manifest = Manifest::load(&options.manifest)?;

    let mut config = Config::new();
    config.wasm_component_model(false);
    let engine = Engine::new(&config).map_err(|e| Error::Runtime(e.into()))?;

    let wasm_bytes = std::fs::read(options.module).map_err(Error::Io)?;
    let module = Module::from_binary(&engine, &wasm_bytes).map_err(|e| Error::Runtime(e.into()))?;

    let wasi = WasiCtxBuilder::new().inherit_stdio().build_p1();
    let mut store: Store<WasiP1Ctx> = Store::new(&engine, wasi);

    let mut linker: Linker<WasiP1Ctx> = Linker::new(&engine);
    wasmtime_wasi::p1::add_to_linker_sync(&mut linker, |cx| cx)
        .map_err(|e| Error::Runtime(e.into()))?;

    let instance = linker
        .instantiate(&mut store, &module)
        .map_err(|e| Error::Runtime(e.into()))?;

    let mut invoked: Vec<String> = Vec::new();
    if options.call_start
        && let Some(start) = instance.get_func(&mut store, "_start")
    {
        start
            .call(&mut store, &[], &mut [])
            .map_err(|e| Error::Runtime(e.into()))?;
        invoked.push("_start".to_string());
    }

    // v0.6.1: per-row capture. For each invoked export, reset the per-row
    // globals, run the export, capture its return value as the decision
    // outcome, and read the per-condition (brval, brcnt) pairs.
    let row_reset = instance.get_func(&mut store, ROW_RESET_EXPORT);
    // v0.7.2: trace-buffer reset/inspection. If the module exports the
    // trace memory + reset helper (= post-v0.7.2 instrumentation), call
    // reset before each row and read the cursor watermark after.
    let trace_reset = instance.get_func(&mut store, TRACE_RESET_EXPORT);
    let trace_memory = instance.get_memory(&mut store, TRACE_MEMORY_EXPORT);
    let mut rows_per_decision: BTreeMap<u32, Vec<DecisionRow>> = BTreeMap::new();
    for d in &manifest.decisions {
        rows_per_decision.insert(d.id, Vec::new());
    }
    let mut trace_bytes_total: u64 = 0;
    let mut missing = Missing::default();
    let mut next_row_id: u32 = 0;

    // v0.7.3: build branch_id → (decision_id, condition_index) lookup
    // for the trace-record parser. One entry per condition of every
    // reconstructed decision in the manifest.
    let mut branch_to_decision: HashMap<u32, (u32, u32)> = HashMap::new();
    for d in manifest
        .decisions
        .iter()
        .filter(|d| manifest.is_measured(d))
    {
        for (idx, &bid) in d.conditions.iter().enumerate() {
            let cond_idx_u32 = u32::try_from(idx).unwrap_or(u32::MAX);
            branch_to_decision.insert(bid, (d.id, cond_idx_u32));
        }
    }
    // v0.7.4: build function_index → list of decision_ids in that
    // function. When a kind=2 trace record arrives with a function
    // index, all in-flight iterations of decisions in that function
    // are finalised with the captured return value as the outcome.
    let mut function_to_decisions: HashMap<u32, Vec<u32>> = HashMap::new();
    for d in &manifest.decisions {
        // Look up the function via the first condition's branch entry.
        if let Some(&first_bid) = d.conditions.first()
            && let Some(branch) = manifest.branches.iter().find(|b| b.id == first_bid)
        {
            function_to_decisions
                .entry(branch.function_index)
                .or_default()
                .push(d.id);
        }
    }
    // v0.8: per-decision chain_kind lookup. Used by parse_trace_records
    // to derive outcomes from condition values for And/Or chains
    // (where outcome = value of the LAST evaluated condition under
    // short-circuit semantics).
    let chain_kinds: HashMap<u32, ChainKind> = manifest
        .decisions
        .iter()
        .map(|d| (d.id, d.chain_kind))
        .collect();
    // #352: decisions whose last operand is an unobserved value tail. For
    // these, condition values cannot determine the outcome, so the
    // chain-derived outcome is never used (see `parse_trace_records`).
    let indirect_decisions: std::collections::HashSet<u32> = manifest
        .decisions
        .iter()
        .filter(|d| d.unobserved_tail_indirect)
        .map(|d| d.id)
        .collect();
    let tail_decisions: std::collections::HashSet<u32> = manifest
        .decisions
        .iter()
        .filter(|d| d.unobserved_tail_conditions > 0)
        .map(|d| d.id)
        .collect();
    // v0.13.0 — per-decision lookup from condition_index → branch_id
    // → InlineContext. Built once up front so the per-row tagger in
    // both the trace path and the per-row-globals fallback can hit
    // it without re-walking the manifest. Empty when the manifest
    // came from pre-v0.13 instrumentation (then per-row tags stay
    // None, and the mcdc-v2 reporter no-ops the per_context view —
    // graceful fallback to v1 shape).
    let branch_inline_contexts = &manifest.branch_inline_contexts;
    // v0.14.0 — same lookup but for full chains. Populated alongside
    // branch_inline_contexts by the v0.14 instrument flow; pre-v0.14
    // manifests have an empty chains map → row inline_chain stays None.
    let branch_inline_chains = &manifest.branch_inline_chains;

    // v0.9.6 — combine no-arg `--invoke` entries with typed
    // `--invoke-with-args` specs into a single ordered invocation list.
    // No-arg entries first (in order given), then typed entries.
    enum Invocation {
        NoArgs(String),
        Typed { name: String, raw: String },
    }
    let mut invocations: Vec<Invocation> = Vec::new();
    for n in &options.invoke {
        invocations.push(Invocation::NoArgs(n.clone()));
    }
    for spec in &options.invoke_with_args {
        let (name, _) = parse_invoke_spec(spec)?;
        invocations.push(Invocation::Typed {
            name: name.to_string(),
            raw: spec.clone(),
        });
    }
    // v0.11.3 — `--invoke-all` auto-discovery. Walk the module's
    // exports and add every no-arg function that isn't a witness
    // instrumentation hook. Discovered exports are appended in
    // module-export order so the row sequence stays deterministic
    // across re-runs.
    if options.invoke_all {
        let already: std::collections::HashSet<String> = invocations
            .iter()
            .map(|i| match i {
                Invocation::NoArgs(n) => n.clone(),
                Invocation::Typed { name, .. } => name.clone(),
            })
            .collect();
        let mut discovered: Vec<String> = Vec::new();
        for export in module.exports() {
            let name = export.name();
            if name.starts_with("__witness_")
                || name == "_start"
                || name == "_initialize"
                || already.contains(name)
            {
                continue;
            }
            let wasmtime::ExternType::Func(func_ty) = export.ty() else {
                continue;
            };
            if func_ty.params().len() != 0 {
                continue;
            }
            discovered.push(name.to_string());
        }
        if discovered.is_empty() && options.invoke.is_empty() && options.invoke_with_args.is_empty()
        {
            return Err(Error::Runtime(anyhow::anyhow!(
                "--invoke-all found no auto-invocable exports (only `__witness_*` hooks, \
                 _start/_initialize, or non-zero-arg functions). Add explicit \
                 `--invoke <name>` or `--invoke-with-args 'name:val,...'` entries."
            )));
        }
        for n in discovered {
            invocations.push(Invocation::NoArgs(n));
        }
    }

    for inv in &invocations {
        if let Some(reset) = row_reset {
            reset
                .call(&mut store, &[], &mut [])
                .map_err(|e| Error::Runtime(e.into()))?;
        }
        if let Some(treset) = trace_reset {
            treset
                .call(&mut store, &[], &mut [])
                .map_err(|e| Error::Runtime(e.into()))?;
        }

        // v0.11.0 — record the full invocation spec (typed-args
        // form: `is_leap:2024`) instead of bare export name, so the
        // RunRecord.invoked list — and the predicate.measurement.
        // test_cases derived from it — preserves the input that
        // produced each row. Reviewers can map row 2 of a truth
        // table back to "year=2100" instead of just "is_leap".
        let (export_name, args, invocation_label): (&str, Vec<Val>, String) = match inv {
            Invocation::NoArgs(n) => (n.as_str(), Vec::new(), n.clone()),
            Invocation::Typed { name, raw } => {
                let func = instance.get_func(&mut store, name).ok_or_else(|| {
                    Error::Runtime(anyhow::anyhow!(
                        "export `{name}` not found in instrumented module"
                    ))
                })?;
                let ty = func.ty(&store);
                let parsed = build_typed_args(raw, &ty)?;
                (name.as_str(), parsed, raw.clone())
            }
        };
        let name = export_name;
        let func = instance.get_func(&mut store, name).ok_or_else(|| {
            Error::Runtime(anyhow::anyhow!(
                "export `{name}` not found in instrumented module"
            ))
        })?;
        let ty = func.ty(&store);
        let mut results: Vec<Val> = ty.results().map(|_| Val::I32(0)).collect();
        func.call(&mut store, &args, &mut results)
            .map_err(|e| Error::Runtime(e.into()))?;
        invoked.push(invocation_label);

        let (brvals, brcnts) = read_per_row_globals(&mut store, &instance)?;

        // v0.7.2: read the trace memory header to learn how many record
        // bytes were written this row. v0.7.3 walks the records and
        // emits one DecisionRow per iteration when trace data is
        // present; falls back to per-row-globals when not. v0.7.4
        // augments the per-iteration entries with per-function-call
        // outcomes from kind=2 records.
        type IterEntry = (BTreeMap<u32, bool>, Option<bool>);
        let mut trace_iterations: BTreeMap<u32, Vec<IterEntry>> = BTreeMap::new();
        let mut cut = false;
        if let Some(mem) = trace_memory {
            let data = mem.data(&mut store);
            if let Some(head) = read_trace_header(data) {
                let cursor = head.cursor;
                let bytes_this_row = cursor.saturating_sub(TRACE_HEADER_BYTES);
                trace_bytes_total = trace_bytes_total.saturating_add(u64::from(bytes_this_row));
                cut = head.cut;
                missing.overflow |= head.cut;
                missing.old |= head.old;
                missing.records_lost = missing.records_lost.saturating_add(head.lost);
                if bytes_this_row > 0 {
                    trace_iterations = parse_trace_records(
                        data,
                        cursor,
                        cut,
                        &branch_to_decision,
                        &function_to_decisions,
                        &chain_kinds,
                        &tail_decisions,
                    );
                }
            }
        }

        if !trace_iterations.is_empty() {
            // v0.7.3 / v0.7.4 — use per-iteration trace data. Each
            // iteration becomes its own DecisionRow. The outcome comes from
            // the conditions or from the return record of the decision's own
            // function. The result of the exported call is no substitute: it
            // can be the value of something else.
            for (dec_id, iters) in trace_iterations {
                let dec_lookup: Option<&Decision> =
                    manifest.decisions.iter().find(|d| d.id == dec_id);
                for (evaluated, iter_outcome) in iters {
                    // #352: an indirect value tail means the function result is NOT
                    // the decision's value; record no outcome at all.
                    let row_outcome = if indirect_decisions.contains(&dec_id) {
                        None
                    } else {
                        iter_outcome
                    };
                    // v0.13.0 — tag each row with its modal inline
                    // context. Falls out to None for pre-v0.13
                    // manifests (empty branch_inline_contexts) or
                    // tied modal counts.
                    let row_ctx = dec_lookup
                        .map(|d| row_modal_context(&evaluated, d, branch_inline_contexts))
                        .unwrap_or(None);
                    let row_chain = dec_lookup
                        .map(|d| row_modal_chain(&evaluated, d, branch_inline_chains))
                        .unwrap_or(None);
                    rows_per_decision
                        .entry(dec_id)
                        .or_default()
                        .push(DecisionRow {
                            row_id: next_row_id,
                            evaluated,
                            outcome: row_outcome,
                            // Trace-buffer parser path produces
                            // per-iteration condition vectors but
                            // doesn't carry raw integer brvals
                            // (the trace records are kind=0/2 only).
                            // Empty map → audit layer no-ops for
                            // these rows.
                            raw_brvals: BTreeMap::new(),
                            inline_context: row_ctx,
                            inline_chain: row_chain,
                        });
                    next_row_id = next_row_id.saturating_add(1);
                }
            }
        } else if !cut {
            // Fallback: v0.6.1 per-row-globals path.
            let row_id = next_row_id;
            next_row_id = next_row_id.saturating_add(1);
            for d in manifest
                .decisions
                .iter()
                .filter(|d| manifest.is_measured(d))
            {
                let mut evaluated: BTreeMap<u32, bool> = BTreeMap::new();
                let mut raw_brvals: BTreeMap<u32, i32> = BTreeMap::new();
                for (cond_idx, branch_id) in d.conditions.iter().enumerate() {
                    let cnt = brcnts.get(branch_id).copied().unwrap_or(0);
                    if cnt > 0 {
                        let val = brvals.get(branch_id).copied().unwrap_or(0);
                        let cond_idx_u32 = u32::try_from(cond_idx).unwrap_or(u32::MAX);
                        evaluated.insert(cond_idx_u32, val != 0);
                        // v0.11.5 — preserve the raw integer for the
                        // audit layer. Branch may be a br_table arm
                        // (where val carries the discriminant when
                        // default arm fired) or a br_if (where val is
                        // 0/1 and redundant with `evaluated`).
                        raw_brvals.insert(cond_idx_u32, val);
                    }
                }
                let Some(outcome) = outcome_without_trace(d, &evaluated, &brcnts) else {
                    continue;
                };
                let row_ctx = row_modal_context(&evaluated, d, branch_inline_contexts);
                let row_chain = row_modal_chain(&evaluated, d, branch_inline_chains);
                rows_per_decision
                    .entry(d.id)
                    .or_default()
                    .push(DecisionRow {
                        row_id,
                        evaluated,
                        outcome,
                        raw_brvals,
                        inline_context: row_ctx,
                        inline_chain: row_chain,
                    });
            }
        }
    }

    let counter_values = read_counter_globals(&mut store, &instance)?;
    let mut record = build_run_record(
        &manifest,
        &counter_values,
        options.module,
        invoked,
        Vec::new(),
    );

    // v0.6.1: attach per-decision row tables and trace health.
    // v0.12.0: also propagate `inline_context` from the manifest so
    // reporters can attribute split decisions to their call sites.
    let mut decisions: Vec<DecisionRecord> = Vec::with_capacity(manifest.decisions.len());
    for d in &manifest.decisions {
        let rows = rows_per_decision.remove(&d.id).unwrap_or_default();
        decisions.push(DecisionRecord {
            unobserved_tail_conditions: d.unobserved_tail_conditions,
            id: d.id,
            source_file: d.source_file.clone(),
            source_line: d.source_line,
            inline_context: d.inline_context.clone(),
            condition_branch_ids: d.conditions.clone(),
            rows,
        });
    }
    let row_total = u64::try_from(options.invoke.len()).unwrap_or(u64::MAX);
    record.decisions = decisions;
    // v0.9.8 — read the trace memory's page count from the host so it
    // ends up in TraceHealth. The runner asked the wasm engine for the
    // memory above; size_in_pages is its current allocation.
    let pages_allocated = trace_memory
        .map(|m| u32::try_from(m.size(&store)).unwrap_or(0))
        .unwrap_or(0);
    record.trace_health = TraceHealth {
        overflow: missing.overflow,
        records_lost: missing.records_lost,
        aborted_calls: missing.aborted_calls,
        trace_format: if missing.old {
            0
        } else {
            manifest.trace_format
        },
        rows: row_total,
        // v0.10.0 — field renamed from `ambiguous_rows`. Same meaning
        // (trace-buffer parser produced per-iteration rows), clearer
        // name. v0.9.x run.json files still load via serde alias.
        trace_parser_active: trace_bytes_total > 0,
        not_measured: manifest.not_measured(),
        bytes_used: trace_bytes_total,
        pages_allocated,
    };
    // v0.9.8 — keep the legacy invoked-list note for tooling that has
    // not yet upgraded to the v0.9.8 schema fields.
    if trace_bytes_total > 0 {
        record
            .invoked
            .push(format!("__witness_trace_bytes={trace_bytes_total}"));
    }
    record.save(options.output)
}

/// v0.7.3 — parse the trace memory's records into per-iteration
/// condition-vector maps grouped by decision_id, with per-function-
/// call outcomes attached when a `kind=2` record names the function
/// the decision belongs to.
///
/// Walk records in order:
/// - `kind=0` (condition): append `(cond_idx, value)` to the
///   decision's current iteration; duplicate cond_idx finalises the
///   iteration with no outcome (yet).
/// - `kind=2` (function outcome) v0.7.4: the record's `branch_id`
///   slot carries a `function_index`; finalise every in-flight
///   iteration of every decision in that function with the outcome
///   value.
type IterationEntry = (BTreeMap<u32, bool>, Option<bool>);
type IterationsByDecision = BTreeMap<u32, Vec<IterationEntry>>;

/// v0.8 — derive a decision's outcome from its iteration's condition
/// values, using the wasm-classified chain direction.
///
/// Under Rust short-circuit semantics:
/// - For an `&&` chain, the iteration's outcome equals the LAST
///   evaluated condition's value: F means short-circuit (outcome=F),
///   T (when last=N-1) means all-T-fall-through (outcome=T).
/// - For an `||` chain, symmetrically: T means short-circuit
///   (outcome=T), F (when last=N-1) means all-F-fall-through
///   (outcome=F).
/// - For Mixed/Unknown: can't derive, so there is no outcome.
fn derive_outcome(chain_kind: ChainKind, evaluated: &BTreeMap<u32, bool>) -> Option<bool> {
    match chain_kind {
        ChainKind::And | ChainKind::Or => evaluated.values().next_back().copied(),
        ChainKind::Mixed | ChainKind::Unknown => None,
    }
}

/// The outcome of a decision in a row without trace records. There are only the
/// globals, which keep the last value of each condition: `None` (no row at all) if
/// the decision ran more than once, because the values can come from different runs.
/// `Some(None)` if the conditions don't determine the outcome. The result of the
/// exported call is not used; nothing says that it is the value of this decision.
fn outcome_without_trace<N: Copy + Into<i64>>(
    d: &Decision,
    evaluated: &BTreeMap<u32, bool>,
    counts: &HashMap<u32, N>,
) -> Option<Option<bool>> {
    if d.conditions
        .iter()
        .any(|b| counts.get(b).is_some_and(|n| (*n).into() > 1))
    {
        return None;
    }
    if d.unobserved_tail_conditions > 0 || d.unobserved_tail_indirect {
        return Some(None);
    }
    Some(derive_outcome(d.chain_kind, evaluated))
}

/// v0.13.0 — pick the modal `InlineContext` across the row's
/// evaluated conditions. For each condition_index in `evaluated`,
/// look up the corresponding branch_id in the decision's
/// `condition_branch_ids` and resolve to an `InlineContext` via
/// the manifest's `branch_inline_contexts` map. Whichever context
/// wins the count (strict majority) becomes the row's headline
/// tag; ties resolve to `None` so reporters can route the row to
/// the headline (all-rows) verdict view rather than misattributing
/// it to one context.
///
/// Empty `branch_inline_contexts` (pre-v0.13 instrumentation) →
/// always returns `None`. Empty `evaluated` (degenerate row) →
/// returns `None`.
/// v0.14.0 — chain-modal counterpart to `row_modal_context`. Pulls
/// each evaluated condition's branch_id, looks up its full
/// `Vec<InlineContext>` chain in `branch_inline_chains`, and picks
/// the modal *whole chain*. Returns `None` when no chain wins
/// outright (ties resolve conservative).
fn row_modal_chain(
    evaluated: &BTreeMap<u32, bool>,
    decision: &Decision,
    branch_inline_chains: &BTreeMap<u32, Vec<InlineContext>>,
) -> Option<Vec<InlineContext>> {
    if branch_inline_chains.is_empty() || evaluated.is_empty() {
        return None;
    }
    let mut counts: BTreeMap<Option<Vec<InlineContext>>, u32> = BTreeMap::new();
    for &cond_idx in evaluated.keys() {
        let Some(&branch_id) = decision
            .conditions
            .get(usize::try_from(cond_idx).unwrap_or(usize::MAX))
        else {
            continue;
        };
        let key = branch_inline_chains.get(&branch_id).cloned();
        let entry = counts.entry(key).or_insert(0);
        *entry = entry.saturating_add(1);
    }
    if counts.is_empty() {
        return None;
    }
    let max_count = counts.values().copied().max().unwrap_or(0);
    let winners: Vec<&Option<Vec<InlineContext>>> = counts
        .iter()
        .filter(|(_, c)| **c == max_count)
        .map(|(k, _)| k)
        .collect();
    if winners.len() == 1 {
        winners.first().cloned().cloned().unwrap_or(None)
    } else {
        None
    }
}

fn row_modal_context(
    evaluated: &BTreeMap<u32, bool>,
    decision: &Decision,
    branch_inline_contexts: &BTreeMap<u32, InlineContext>,
) -> Option<InlineContext> {
    if branch_inline_contexts.is_empty() || evaluated.is_empty() {
        return None;
    }
    let mut counts: BTreeMap<Option<InlineContext>, u32> = BTreeMap::new();
    for &cond_idx in evaluated.keys() {
        let Some(&branch_id) = decision
            .conditions
            .get(usize::try_from(cond_idx).unwrap_or(usize::MAX))
        else {
            continue;
        };
        let key = branch_inline_contexts.get(&branch_id).cloned();
        let entry = counts.entry(key).or_insert(0);
        *entry = entry.saturating_add(1);
    }
    if counts.is_empty() {
        return None;
    }
    let max_count = counts.values().copied().max().unwrap_or(0);
    let winners: Vec<&Option<InlineContext>> = counts
        .iter()
        .filter(|(_, c)| **c == max_count)
        .map(|(k, _)| k)
        .collect();
    if winners.len() == 1 {
        winners.first().cloned().cloned().unwrap_or(None)
    } else {
        None
    }
}

/// The trace memory's header after one invocation.
struct TraceHeader {
    cursor: u32,
    /// Records are missing: the writer said so, the memory is full to the last
    /// byte (a module from v0.46 or older traps there and sets no flag), or the
    /// harness handed over less than was written.
    cut: bool,
    lost: u64,
    /// Records of a module from v0.46.4 or older. The module that ran says so here,
    /// whatever manifest came with it: a harness can have loaded an old copy.
    old: bool,
}

fn read_trace_header(data: &[u8]) -> Option<TraceHeader> {
    let mut words = data
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b));
    let (cursor, capacity, flag, lost) =
        (words.next()?, words.next()?, words.next()?, words.next());
    let shipped = u32::try_from(data.len()).unwrap_or(u32::MAX);
    let not_shipped = cursor.saturating_sub(shipped) / TRACE_RECORD_BYTES;
    Some(TraceHeader {
        cursor,
        cut: flag != 0
            || (capacity != 0 && cursor >= capacity.saturating_add(TRACE_HEADER_BYTES))
            || cursor > shipped,
        lost: match lost.unwrap_or(0) & TRACE_LOST_MASK {
            TRACE_LOST_MASK => 0, // the count stopped: not known
            n => u64::from(n).saturating_add(u64::from(not_shipped)),
        },
        old: cursor > TRACE_HEADER_BYTES && lost.unwrap_or(0) >> 24 < TRACE_FORMAT,
    })
}

/// REQ-079 — what is missing from a run, collected over its invocations.
#[derive(Default)]
struct Missing {
    overflow: bool,
    records_lost: u64,
    aborted_calls: Vec<String>,
    old: bool,
}

/// The run record is on disk; fail if part of the run is missing from it, or all of it.
fn save_and_check(record: &RunRecord, output: &Path) -> Result<()> {
    record.save(output)?;
    let why = record
        .trace_health
        .incomplete()
        .or_else(|| record.trace_health.old_rows())
        .or_else(|| record.nothing_called());
    match why {
        None => Ok(()),
        Some(why) => Err(Error::Runtime(anyhow::anyhow!(
            "{why} The run record is in {}.",
            output.display()
        ))),
    }
}

/// A decision was started in a function that records every return, and the
/// record is missing: the call was aborted.
fn call_was_aborted(
    data: &[u8],
    cursor: u32,
    branch_to_decision: &HashMap<u32, (u32, u32)>,
    function_to_decisions: &HashMap<u32, Vec<u32>>,
    returns_recorded: &std::collections::BTreeSet<u32>,
) -> bool {
    let mut open: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    let end = usize::try_from(cursor)
        .unwrap_or(usize::MAX)
        .min(data.len());
    let start = usize::try_from(TRACE_HEADER_BYTES).unwrap_or(usize::MAX);
    for b in data.get(start..end).unwrap_or_default().as_chunks::<4>().0 {
        let word = u32::from_le_bytes(*b);
        let (id, kind) = (word & 0xFFFF, word >> 24);
        match kind {
            0 => open.extend(branch_to_decision.get(&id).map(|&(dec, _)| dec)),
            2 => {
                for dec in function_to_decisions.get(&id).into_iter().flatten() {
                    open.remove(dec);
                }
            }
            _ => {}
        }
    }
    function_to_decisions
        .iter()
        .filter(|(f, _)| returns_recorded.contains(f))
        .any(|(_, decs)| decs.iter().any(|d| open.contains(d)))
}

#[allow(clippy::type_complexity)]
fn parse_trace_records(
    data: &[u8],
    cursor: u32,
    // The end is missing: an unfinished iteration has no outcome, so drop it.
    cut: bool,
    branch_to_decision: &HashMap<u32, (u32, u32)>,
    function_to_decisions: &HashMap<u32, Vec<u32>>,
    chain_kinds: &HashMap<u32, ChainKind>,
    tail_decisions: &std::collections::HashSet<u32>,
) -> IterationsByDecision {
    use witness_core::instrument::{TRACE_HEADER_BYTES, TRACE_RECORD_BYTES};
    let mut current: BTreeMap<u32, BTreeMap<u32, bool>> = BTreeMap::new();
    let mut completed: IterationsByDecision = BTreeMap::new();

    let header_usize = usize::try_from(TRACE_HEADER_BYTES).unwrap_or(usize::MAX);
    let record_usize = usize::try_from(TRACE_RECORD_BYTES).unwrap_or(4);
    let cursor_usize = usize::try_from(cursor).unwrap_or(usize::MAX);
    let mut offset = header_usize;
    let end = cursor_usize.min(data.len());

    while offset.saturating_add(record_usize) <= end {
        // SAFETY-REVIEW: bounded by `offset + record_usize <= end`.
        // The 4 explicit indexes below cover bytes[0..4]; that range is
        // exactly the slice we just took, so the indexes are in-bounds.
        #[allow(clippy::indexing_slicing)]
        let (branch_id, value, kind) = {
            let bytes = &data[offset..offset.saturating_add(record_usize)];
            (
                u32::from(u16::from_le_bytes([bytes[0], bytes[1]])),
                bytes[2],
                bytes[3],
            )
        };
        offset = offset.saturating_add(record_usize);

        match kind {
            0 => {
                // Condition record.
                let Some(&(dec_id, cond_idx)) = branch_to_decision.get(&branch_id) else {
                    continue;
                };
                let entry = current.entry(dec_id).or_default();
                if entry.contains_key(&cond_idx) {
                    let finished = std::mem::take(entry);
                    // v0.8: derive outcome from chain direction when
                    // possible — captures inlined-decision outcomes
                    // that the per-function-call path can't.
                    let kind = chain_kinds.get(&dec_id).copied().unwrap_or_default();
                    let derived = if tail_decisions.contains(&dec_id) {
                        // #352: the last operand is unobserved, so the last
                        // observed condition is NOT the outcome, and no return
                        // record belongs to this iteration.
                        None
                    } else {
                        derive_outcome(kind, &finished)
                    };
                    completed
                        .entry(dec_id)
                        .or_default()
                        .push((finished, derived));
                }
                current
                    .entry(dec_id)
                    .or_default()
                    .insert(cond_idx, value != 0);
            }
            2 => {
                // v0.7.4 outcome: branch_id slot is the function index;
                // value is the function's return value. Finalise every
                // in-flight iteration of every decision in that function.
                let function_idx = branch_id;
                // The value of a decision is 0 or 1. Anything else is not its value.
                let value = match value {
                    0 => Some(false),
                    1 => Some(true),
                    _ => None,
                };
                let Some(decision_ids) = function_to_decisions.get(&function_idx) else {
                    continue;
                };
                for &dec_id in decision_ids {
                    if let Some(iter_map) = current.remove(&dec_id)
                        && !iter_map.is_empty()
                    {
                        // v0.8: prefer chain-derived outcome over
                        // function-return when chain_kind is And/Or
                        // (more accurate for inlined decisions).
                        let kind = chain_kinds.get(&dec_id).copied().unwrap_or_default();
                        // #352: with an unobserved value tail, the ACTUAL
                        // return value is the outcome; the derived one
                        // (last observed condition) is wrong whenever the
                        // chain falls through into the tail.
                        // Without one, nothing says that the function returns
                        // the value of this decision, so it isn't used.
                        let outcome = if tail_decisions.contains(&dec_id) {
                            value
                        } else {
                            derive_outcome(kind, &iter_map)
                        };
                        completed
                            .entry(dec_id)
                            .or_default()
                            .push((iter_map, outcome));
                    }
                }
            }
            _ => {
                // row-marker / reserved — skip.
            }
        }
    }

    // Flush trailing in-progress iterations (no kind=2 outcome — but
    // we may still derive one from chain direction).
    for (dec_id, iter_map) in current {
        if !cut && !iter_map.is_empty() {
            let kind = chain_kinds.get(&dec_id).copied().unwrap_or_default();
            let derived = if tail_decisions.contains(&dec_id) {
                None
            } else {
                derive_outcome(kind, &iter_map)
            };
            completed
                .entry(dec_id)
                .or_default()
                .push((iter_map, derived));
        }
    }

    completed
}

/// Read the per-row `__witness_brval_<id>` and `__witness_brcnt_<id>`
/// globals into two maps keyed by branch id. v0.11.5 — br_table arms
/// now also have these globals (the audit layer derives discriminant-
/// bit independent-effect from them); pre-v0.11.5 instrumentation
/// left them unset for `BrTable*` arms, in which case those entries
/// are simply absent from the maps and the audit layer no-ops.
fn read_per_row_globals(
    store: &mut Store<WasiP1Ctx>,
    instance: &wasmtime::Instance,
) -> Result<(HashMap<u32, i32>, HashMap<u32, i32>)> {
    let mut brvals: HashMap<u32, i32> = HashMap::new();
    let mut brcnts: HashMap<u32, i32> = HashMap::new();
    let names: Vec<String> = instance
        .exports(&mut *store)
        .map(|e| e.name().to_string())
        .collect();
    for name in names {
        let (target, prefix): (&mut HashMap<u32, i32>, &str) =
            if name.starts_with(BRVAL_EXPORT_PREFIX) {
                (&mut brvals, BRVAL_EXPORT_PREFIX)
            } else if name.starts_with(BRCNT_EXPORT_PREFIX) {
                (&mut brcnts, BRCNT_EXPORT_PREFIX)
            } else {
                continue;
            };
        let Some(id_str) = name.strip_prefix(prefix) else {
            continue;
        };
        let Ok(id) = id_str.parse::<u32>() else {
            continue;
        };
        let Some(global) = instance.get_global(&mut *store, &name) else {
            continue;
        };
        // SAFETY-REVIEW: brval/brcnt globals are i32 by construction
        // (instrument.rs allocates them as `ValType::I32`). Any other
        // type at runtime is a tampering signal; skip and continue.
        #[allow(clippy::wildcard_enum_match_arm)]
        if let Val::I32(v) = global.get(&mut *store) {
            target.insert(id, v);
        }
    }
    Ok((brvals, brcnts))
}

fn run_via_harness(options: &RunOptions<'_>, harness_cmd: &str) -> Result<()> {
    let manifest = Manifest::load(&options.manifest)?;

    let snapshot_dir = tempfile::tempdir().map_err(Error::Io)?;
    let snapshot_path = snapshot_dir.path().join("witness-harness-snapshot.json");

    let module_abs = options
        .module
        .canonicalize()
        .map_err(Error::Io)?
        .to_string_lossy()
        .into_owned();
    let manifest_abs = options
        .manifest
        .canonicalize()
        .map_err(Error::Io)?
        .to_string_lossy()
        .into_owned();
    let snapshot_str = snapshot_path.to_string_lossy().into_owned();

    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(harness_cmd)
        .env("WITNESS_MODULE", &module_abs)
        .env("WITNESS_MANIFEST", &manifest_abs)
        .env("WITNESS_OUTPUT", &snapshot_str)
        .status()
        .map_err(Error::Io)?;

    if !status.success() {
        return Err(Error::Harness {
            command: harness_cmd.to_string(),
            code: status.code(),
            stderr: String::new(),
        });
    }

    if !snapshot_path.exists() {
        return Err(Error::Runtime(anyhow::anyhow!(
            "harness completed but did not write a snapshot to WITNESS_OUTPUT ({})",
            snapshot_str
        )));
    }

    let mut snapshot = HarnessSnapshot::load(&snapshot_path)?;
    match snapshot.schema.as_str() {
        HarnessSnapshot::SCHEMA_V1 | HarnessSnapshot::SCHEMA_V2 if snapshot.aborted.is_none() => {
            Err(Error::Runtime(anyhow::anyhow!(
                "the harness result has no field \"aborted\", so no run record was written. \
                 A call that didn't return leaves coverage out, and witness can't see that from \
                 the other fields. If every call returned, add this line to the result: \
                 \"aborted\": [], and otherwise name the calls that didn't: \"aborted\": [\"step\"],"
            )))
        }
        s if s == HarnessSnapshot::SCHEMA_V1 => {
            // Counters only — branch coverage, no MC/DC. Existing
            // pre-v0.9.5 behaviour, kept verbatim for compatibility.
            let aborted_calls = snapshot.aborted.take().unwrap_or_default();
            let counter_values = snapshot.into_id_map()?;
            let mut record = build_run_record(
                &manifest,
                &counter_values,
                options.module,
                vec![],
                Vec::new(),
            );
            record.trace_health.aborted_calls = aborted_calls;
            record.save(options.output)
        }
        s if s == HarnessSnapshot::SCHEMA_V2 => {
            harness_v2_to_run_record(snapshot, &manifest, options.module, options.output)
        }
        other => Err(Error::Runtime(anyhow::anyhow!(
            "harness snapshot schema unsupported: expected `{}` or `{}`, got `{other}`",
            HarnessSnapshot::SCHEMA_V1,
            HarnessSnapshot::SCHEMA_V2
        ))),
    }
}

/// v0.9.5 — assemble a full run record from a v2 harness snapshot.
///
/// The harness's per-row data mirrors what `run_via_embedded` would have
/// captured itself: between each row it must call
/// `__witness_trace_reset` + `__witness_row_reset` so each [`HarnessRow`]
/// carries the post-invocation state in isolation. We then parse each
/// row's trace memory exactly the same way embedded mode does, so the
/// resulting run record is byte-for-byte identical to what wasmtime
/// would have produced for the same harness — modulo the per-row
/// `outcome` field, which the harness must capture and ship.
fn harness_v2_to_run_record(
    snapshot: HarnessSnapshot,
    manifest: &Manifest,
    module_path: &Path,
    output_path: &Path,
) -> Result<()> {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as B64_STANDARD;

    let counter_values = snapshot.counters_as_id_map()?;
    let snapshot_aborted = snapshot.aborted.unwrap_or_default();
    let rows = snapshot.rows.unwrap_or_default();

    // Pre-build the lookup tables that `parse_trace_records` needs.
    // Same construction as `run_via_embedded`.
    let mut branch_to_decision: HashMap<u32, (u32, u32)> = HashMap::new();
    for d in manifest
        .decisions
        .iter()
        .filter(|d| manifest.is_measured(d))
    {
        for (idx, &bid) in d.conditions.iter().enumerate() {
            let cond_idx_u32 = u32::try_from(idx).unwrap_or(u32::MAX);
            branch_to_decision.insert(bid, (d.id, cond_idx_u32));
        }
    }
    let mut function_to_decisions: HashMap<u32, Vec<u32>> = HashMap::new();
    for d in &manifest.decisions {
        if let Some(&first_bid) = d.conditions.first()
            && let Some(branch) = manifest.branches.iter().find(|b| b.id == first_bid)
        {
            function_to_decisions
                .entry(branch.function_index)
                .or_default()
                .push(d.id);
        }
    }
    let chain_kinds: HashMap<u32, ChainKind> = manifest
        .decisions
        .iter()
        .map(|d| (d.id, d.chain_kind))
        .collect();
    // #352: decisions whose last operand is an unobserved value tail. For
    // these, condition values cannot determine the outcome, so the
    // chain-derived outcome is never used (see `parse_trace_records`).
    let indirect_decisions: std::collections::HashSet<u32> = manifest
        .decisions
        .iter()
        .filter(|d| d.unobserved_tail_indirect)
        .map(|d| d.id)
        .collect();
    let tail_decisions: std::collections::HashSet<u32> = manifest
        .decisions
        .iter()
        .filter(|d| d.unobserved_tail_conditions > 0)
        .map(|d| d.id)
        .collect();
    // v0.13.0 — same per-row tagging substrate as run_via_embedded.
    let branch_inline_contexts = &manifest.branch_inline_contexts;
    // v0.14.0 — chain substrate.
    let branch_inline_chains = &manifest.branch_inline_chains;

    let mut rows_per_decision: BTreeMap<u32, Vec<DecisionRow>> = BTreeMap::new();
    for d in &manifest.decisions {
        rows_per_decision.insert(d.id, Vec::new());
    }

    let mut invoked: Vec<String> = Vec::with_capacity(rows.len());
    let mut next_row_id: u32 = 0;
    let mut trace_bytes_total: u64 = 0;
    let mut missing = Missing {
        aborted_calls: snapshot_aborted,
        ..Missing::default()
    };

    for row in &rows {
        invoked.push(row.name.clone());

        let trace_bytes = if row.trace_b64.is_empty() {
            Vec::new()
        } else {
            B64_STANDARD.decode(row.trace_b64.as_bytes()).map_err(|e| {
                Error::Runtime(anyhow::anyhow!(
                    "harness row '{}' trace_b64 not valid base64: {e}",
                    row.name
                ))
            })?
        };

        let mut trace_iterations: IterationsByDecision = BTreeMap::new();
        let named = missing.aborted_calls.contains(&row.name);
        let mut cut = named;
        if let Some(head) = read_trace_header(&trace_bytes) {
            let cursor = head.cursor;
            let bytes_this_row = cursor.saturating_sub(TRACE_HEADER_BYTES);
            trace_bytes_total = trace_bytes_total.saturating_add(u64::from(bytes_this_row));
            missing.overflow |= head.cut;
            missing.old |= head.old;
            missing.records_lost = missing.records_lost.saturating_add(head.lost);
            let aborted = named
                || call_was_aborted(
                    &trace_bytes,
                    cursor,
                    &branch_to_decision,
                    &function_to_decisions,
                    &manifest.returns_recorded,
                );
            // A full memory explains a missing return record; name the call only otherwise.
            if aborted && !head.cut && !named {
                missing.aborted_calls.push(row.name.clone());
            }
            cut = head.cut || aborted;
            if bytes_this_row > 0 {
                trace_iterations = parse_trace_records(
                    &trace_bytes,
                    cursor,
                    cut,
                    &branch_to_decision,
                    &function_to_decisions,
                    &chain_kinds,
                    &tail_decisions,
                );
            }
        }

        if !trace_iterations.is_empty() {
            for (dec_id, iters) in trace_iterations {
                let dec_lookup: Option<&Decision> =
                    manifest.decisions.iter().find(|d| d.id == dec_id);
                for (evaluated, iter_outcome) in iters {
                    // #352: an indirect value tail means the function result is NOT
                    // the decision's value; record no outcome at all.
                    let row_outcome = if indirect_decisions.contains(&dec_id) {
                        None
                    } else {
                        iter_outcome
                    };
                    let row_ctx = dec_lookup
                        .map(|d| row_modal_context(&evaluated, d, branch_inline_contexts))
                        .unwrap_or(None);
                    let row_chain = dec_lookup
                        .map(|d| row_modal_chain(&evaluated, d, branch_inline_chains))
                        .unwrap_or(None);
                    rows_per_decision
                        .entry(dec_id)
                        .or_default()
                        .push(DecisionRow {
                            row_id: next_row_id,
                            evaluated,
                            outcome: row_outcome,
                            raw_brvals: BTreeMap::new(),
                            inline_context: row_ctx,
                            inline_chain: row_chain,
                        });
                    next_row_id = next_row_id.saturating_add(1);
                }
            }
        } else if !cut {
            // Per-row-globals fallback (no trace data shipped, or
            // chain_kind=Unknown decisions). Same code-path as
            // run_via_embedded.
            let row_id = next_row_id;
            next_row_id = next_row_id.saturating_add(1);

            let brvals_by_id = string_map_to_id_map(&row.brvals)?;
            let brcnts_by_id = string_map_to_id_map(&row.brcnts)?;

            for d in manifest
                .decisions
                .iter()
                .filter(|d| manifest.is_measured(d))
            {
                let mut evaluated: BTreeMap<u32, bool> = BTreeMap::new();
                let mut raw_brvals: BTreeMap<u32, i32> = BTreeMap::new();
                for (cond_idx, branch_id) in d.conditions.iter().enumerate() {
                    let cnt = brcnts_by_id.get(branch_id).copied().unwrap_or(0);
                    if cnt > 0 {
                        let val_u32 = brvals_by_id.get(branch_id).copied().unwrap_or(0);
                        let cond_idx_u32 = u32::try_from(cond_idx).unwrap_or(u32::MAX);
                        evaluated.insert(cond_idx_u32, val_u32 != 0);
                        // Harness ships brval as u32; reinterpret the
                        // bits as i32 so the audit-layer types line up
                        // with the embedded runner's i32 wasmtime
                        // globals. Bit-equivalent for any value the
                        // instrumentation emits.
                        let val_i32 = i32::try_from(val_u32).unwrap_or(i32::MAX);
                        raw_brvals.insert(cond_idx_u32, val_i32);
                    }
                }
                let Some(outcome) = outcome_without_trace(d, &evaluated, &brcnts_by_id) else {
                    continue;
                };
                let row_ctx = row_modal_context(&evaluated, d, branch_inline_contexts);
                let row_chain = row_modal_chain(&evaluated, d, branch_inline_chains);
                rows_per_decision
                    .entry(d.id)
                    .or_default()
                    .push(DecisionRow {
                        row_id,
                        evaluated,
                        outcome,
                        raw_brvals,
                        inline_context: row_ctx,
                        inline_chain: row_chain,
                    });
            }
        }
    }

    let mut record = build_run_record(manifest, &counter_values, module_path, invoked, Vec::new());

    let mut decisions: Vec<DecisionRecord> = Vec::with_capacity(manifest.decisions.len());
    for d in &manifest.decisions {
        let drs = rows_per_decision.remove(&d.id).unwrap_or_default();
        decisions.push(DecisionRecord {
            unobserved_tail_conditions: d.unobserved_tail_conditions,
            id: d.id,
            source_file: d.source_file.clone(),
            source_line: d.source_line,
            inline_context: d.inline_context.clone(),
            condition_branch_ids: d.conditions.clone(),
            rows: drs,
        });
    }
    let row_total = u64::try_from(rows.len()).unwrap_or(u64::MAX);
    record.decisions = decisions;
    record.trace_health = TraceHealth {
        overflow: missing.overflow,
        records_lost: missing.records_lost,
        aborted_calls: missing.aborted_calls,
        trace_format: if missing.old {
            0
        } else {
            manifest.trace_format
        },
        rows: row_total,
        trace_parser_active: trace_bytes_total > 0,
        not_measured: manifest.not_measured(),
        bytes_used: trace_bytes_total,
        // v0.9.8 — harness mode can't directly query the wasm memory;
        // we'd need the harness to ship pages explicitly in v3 of the
        // schema. For now, leave at 0 so consumers can tell embedded
        // (>0) from harness-v2 (=0) provenance at a glance.
        pages_allocated: 0,
    };
    if trace_bytes_total > 0 {
        record
            .invoked
            .push(format!("__witness_trace_bytes={trace_bytes_total}"));
    }
    record.save(output_path)
}

/// Parse a `HashMap<String, u32>` whose keys are decimal branch ids
/// into a `HashMap<u32, u32>`. Reuses the v1 error message style.
fn string_map_to_id_map(input: &HashMap<String, u32>) -> Result<HashMap<u32, u32>> {
    let mut out = HashMap::with_capacity(input.len());
    for (k, v) in input {
        let id = k.parse::<u32>().map_err(|_| {
            Error::Runtime(anyhow::anyhow!(
                "harness snapshot row contains non-numeric branch id `{k}`"
            ))
        })?;
        out.insert(id, *v);
    }
    Ok(out)
}

/// v0.9.6 — split a `--invoke-with-args` spec into the export name
/// and the comma-separated value list (raw strings).
fn parse_invoke_spec(spec: &str) -> Result<(&str, Vec<&str>)> {
    // v0.35 (DEC-043, issue #107) — separate name from args on '=' when
    // present, else on ':'. A WIT / canonical-ABI export name
    // (`namespace:package/iface@ver#func`) always contains ':', so the
    // legacy first-':' split could not address it; '=' cannot appear in
    // a WIT name, so it disambiguates while ':' keeps `is_leap:2024`
    // working. No-arg WIT exports are addressable via `--invoke`.
    let (name, rest) = spec
        .split_once('=')
        .or_else(|| spec.split_once(':'))
        .ok_or_else(|| {
            Error::Runtime(anyhow::anyhow!(
                "--invoke-with-args spec must be 'name=val[,val...]' \
             (or legacy 'name:val[,val...]'), got '{spec}'"
            ))
        })?;
    let values: Vec<&str> = if rest.is_empty() {
        Vec::new()
    } else {
        rest.split(',').collect()
    };
    Ok((name, values))
}

/// v0.9.6 — coerce one positional value string against the declared
/// Wasm parameter type. Wasmtime's `Val::F32` / `Val::F64` carry the
/// IEEE-754 *bits* (u32 / u64), so we parse to f32/f64 then `to_bits()`.
/// Reference types (FuncRef / ExternRef) and v128 are not supported
/// from the CLI — pass via a wrapper export instead.
fn build_typed_args(spec: &str, ty: &wasmtime::FuncType) -> Result<Vec<Val>> {
    use wasmtime::ValType;
    let (_, value_strs) = parse_invoke_spec(spec)?;
    let param_types: Vec<ValType> = ty.params().collect();
    if value_strs.len() != param_types.len() {
        return Err(Error::Runtime(anyhow::anyhow!(
            "spec '{spec}' has {} values but the export declares {} params",
            value_strs.len(),
            param_types.len()
        )));
    }
    let mut out: Vec<Val> = Vec::with_capacity(param_types.len());
    for (i, (vs, vt)) in value_strs.iter().zip(param_types.iter()).enumerate() {
        // SAFETY-REVIEW: numeric Wasm types covered explicitly. v128
        // and reference types (FuncRef/ExternRef) take the wildcard arm
        // — they have no obvious CLI textual encoding, so the user
        // gets an explanatory error.
        #[allow(clippy::wildcard_enum_match_arm)]
        let val = match vt {
            ValType::I32 => vs
                .parse::<i32>()
                .map(Val::I32)
                .map_err(|e| arg_err(spec, i, "i32", vs, &e))?,
            ValType::I64 => vs
                .parse::<i64>()
                .map(Val::I64)
                .map_err(|e| arg_err(spec, i, "i64", vs, &e))?,
            ValType::F32 => vs
                .parse::<f32>()
                .map(|f| Val::F32(f.to_bits()))
                .map_err(|e| arg_err(spec, i, "f32", vs, &e))?,
            ValType::F64 => vs
                .parse::<f64>()
                .map(|f| Val::F64(f.to_bits()))
                .map_err(|e| arg_err(spec, i, "f64", vs, &e))?,
            other => {
                return Err(Error::Runtime(anyhow::anyhow!(
                    "spec '{spec}' param {i}: type {other:?} is not supported by --invoke-with-args (use a no-arg wrapper export with core::hint::black_box for v128 or reference types)"
                )));
            }
        };
        out.push(val);
    }
    Ok(out)
}

fn arg_err(
    spec: &str,
    idx: usize,
    type_name: &str,
    value: &str,
    err: &dyn std::fmt::Display,
) -> Error {
    Error::Runtime(anyhow::anyhow!(
        "spec '{spec}' param {idx}: cannot parse '{value}' as {type_name} ({err})"
    ))
}

fn build_run_record(
    manifest: &Manifest,
    counter_values: &HashMap<u32, u64>,
    module_path: &Path,
    invoked: Vec<String>,
    stubbed_imports: Vec<String>,
) -> RunRecord {
    let entries_by_id: HashMap<u32, &witness_core::instrument::BranchEntry> =
        manifest.branches.iter().map(|b| (b.id, b)).collect();
    let mut branches: Vec<BranchHit> = manifest
        .branches
        .iter()
        .map(|b| {
            let hits = counter_values.get(&b.id).copied().unwrap_or(0);
            BranchHit {
                id: b.id,
                function_index: b.function_index,
                function_name: entries_by_id
                    .get(&b.id)
                    .and_then(|e| e.function_name.clone()),
                function_display: entries_by_id
                    .get(&b.id)
                    .and_then(|e| e.function_display.clone()),
                kind: b.kind,
                instr_index: b.instr_index,
                hits,
            }
        })
        .collect();
    branches.sort_by_key(|b| b.id);

    RunRecord {
        schema_version: manifest.schema_version.clone(),
        witness_version: env!("CARGO_PKG_VERSION").to_string(),
        module_path: module_path.to_string_lossy().into_owned(),
        invoked,
        branches,
        decisions: vec![],
        trace_health: TraceHealth {
            not_measured: manifest.not_measured(),
            ..TraceHealth::default()
        },
        stubbed_imports,
    }
}

fn read_counter_globals(
    store: &mut Store<WasiP1Ctx>,
    instance: &wasmtime::Instance,
) -> Result<HashMap<u32, u64>> {
    let mut out: HashMap<u32, u64> = HashMap::new();
    let names: Vec<String> = instance
        .exports(&mut *store)
        .map(|e| e.name().to_string())
        .collect();
    for name in names {
        let Some(id_str) = name.strip_prefix(COUNTER_EXPORT_PREFIX) else {
            continue;
        };
        let Ok(id) = id_str.parse::<u32>() else {
            continue;
        };
        let Some(global) = instance.get_global(&mut *store, &name) else {
            continue;
        };
        let value = global.get(&mut *store);
        // SAFETY-REVIEW: counters initialised to 0; reinterpreting the
        // signed two's-complement value as unsigned preserves magnitude
        // for any non-wrapped counter.
        #[allow(
            clippy::wildcard_enum_match_arm,
            clippy::cast_sign_loss,
            clippy::as_conversions
        )]
        let hits = match value {
            Val::I32(v) => u64::from(v as u32),
            Val::I64(v) => v as u64,
            other => {
                return Err(Error::Runtime(anyhow::anyhow!(
                    "counter `{name}` has unexpected type {other:?}"
                )));
            }
        };
        out.insert(id, hits);
    }
    Ok(out)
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
    use tempfile::tempdir;
    use witness_core::instrument::{BranchKind, instrument_module};

    // #180 — the synthesised return for a stubbed import is the zero value of each
    // result type. Primitive `Type` variants are unit-constructible; aggregates come
    // from a real component so are exercised by the live path.
    #[test]
    fn zero_val_of_primitives() {
        use wasmtime::component::Val;
        use wasmtime::component::types::Type as T;
        assert!(matches!(zero_val(&T::Bool).unwrap(), Val::Bool(false)));
        assert!(matches!(zero_val(&T::U8).unwrap(), Val::U8(0)));
        assert!(matches!(zero_val(&T::S32).unwrap(), Val::S32(0)));
        assert!(matches!(zero_val(&T::U64).unwrap(), Val::U64(0)));
        assert!(matches!(zero_val(&T::Float64).unwrap(), Val::Float64(f) if f == 0.0));
        assert!(matches!(zero_val(&T::Char).unwrap(), Val::Char('\0')));
        assert!(matches!(zero_val(&T::String).unwrap(), Val::String(s) if s.is_empty()));
    }

    /// v0.38 (#110, DEC-044) — end-to-end: instrument a leaf component
    /// in place, run it through the wasmtime-component backend, and read
    /// the branch counter back via the coredump trap-snapshot path.
    #[test]
    fn wasmtime_component_backend_reads_counters_via_coredump() {
        let comp_wat = r#"
            (component
              (core module $m
                (global $g (mut i32) (i32.const 1))
                (func (export "run") (result i32)
                  global.get $g
                  if (result i32) i32.const 10 else i32.const 20 end))
              (core instance $i (instantiate $m))
              (func (export "run") (result s32) (canon lift (core func $i "run")))
            )
        "#;
        let comp = wat::parse_str(comp_wat).expect("valid component wat");
        let dir = tempdir().unwrap();
        let src = dir.path().join("c.wasm");
        let inst = dir.path().join("c-inst.wasm");
        let out = dir.path().join("run.json");
        std::fs::write(&src, &comp).unwrap();
        witness_core::instrument::instrument_file_in_place(&src, &inst)
            .expect("instrument --in-place");

        let manifest = witness_core::instrument::Manifest::path_for(&inst);
        let options = RunOptions {
            module: &inst,
            manifest,
            output: &out,
            invoke: vec!["run".to_string()],
            invoke_with_args: vec![],
            call_start: false,
            invoke_all: false,
            harness: None,
            component_backend: true,
            stub_imports: None,
        };
        run_module(&options).expect("wasmtime-component backend run");

        let record = RunRecord::load(&out).unwrap();
        assert!(!record.branches.is_empty(), "manifest had branches");
        let total: u64 = record.branches.iter().map(|b| b.hits).sum();
        assert!(
            total >= 1,
            "the taken branch arm must register a hit via the coredump (got {total})"
        );
    }

    /// REQ-079 — a component that ends by itself, before the injected trap, is not complete:
    /// at `unreachable`, or inside an export that another export called.
    #[test]
    fn component_backend_notices_a_trap_of_the_program() {
        for (body, complete) in [
            ("(if (global.get $g) (then nop))", true),
            ("(if (global.get $g) (then unreachable))", false),
            ("(if (global.get $g) (then (drop (call $inner))))", false),
        ] {
            let comp = wat::parse_str(format!(
                r#"(component
                  (core module $m
                    (global $g (mut i32) (i32.const 1))
                    (func $inner (export "inner") (result i32) i32.const 3)
                    (func (export "run") (result i32) {body}
                      (if (result i32) (global.get $g) (then i32.const 10) (else i32.const 20))))
                  (core instance $i (instantiate $m))
                  (func (export "run") (result s32) (canon lift (core func $i "run"))))"#
            ))
            .unwrap();
            let dir = tempdir().unwrap();
            let [src, inst, out] = ["c.wasm", "i.wasm", "run.json"].map(|n| dir.path().join(n));
            std::fs::write(&src, &comp).unwrap();
            witness_core::instrument::instrument_file_in_place(&src, &inst).unwrap();
            let ran = run_module(&RunOptions {
                module: &inst,
                manifest: witness_core::instrument::Manifest::path_for(&inst),
                output: &out,
                invoke: vec!["run".to_string()],
                invoke_with_args: vec![],
                call_start: false,
                invoke_all: false,
                harness: None,
                component_backend: true,
                stub_imports: None,
            });
            assert_eq!(ran.is_ok(), complete, "{body}: {ran:?}");
            if let Err(e) = ran {
                assert!(
                    format!("{e}").contains("1 call(s) did not return"),
                    "{body}: {e}"
                );
            }
        }
    }

    // #194 — the real WIT shape: functions live inside an *exported interface
    // instance* (`export test:pkg/iface@1.0.0`), not at the top level. The flat
    // `get_func` never descended into the instance, so `--invoke
    // 'pkg:ns/iface@ver#func'` returned "export not found" and `--stub-imports`
    // was unreachable. This asserts the descent resolves and counters flow.
    #[test]
    fn component_backend_resolves_func_inside_exported_instance() {
        let comp_wat = r#"
            (component
              (core module $m
                (global $g (mut i32) (i32.const 1))
                (func (export "run") (result i32)
                  global.get $g
                  if (result i32) i32.const 1 else i32.const 0 end))
              (core instance $mi (instantiate $m))
              (func $run (result u32) (canon lift (core func $mi "run")))
              (instance $iface (export "run" (func $run)))
              (export "test:pkg/iface@1.0.0" (instance $iface))
            )
        "#;
        let comp = wat::parse_str(comp_wat).expect("valid component wat");
        let dir = tempdir().unwrap();
        let src = dir.path().join("c.wasm");
        let inst = dir.path().join("c-inst.wasm");
        let out = dir.path().join("run.json");
        std::fs::write(&src, &comp).unwrap();
        witness_core::instrument::instrument_file_in_place(&src, &inst)
            .expect("instrument --in-place");

        let manifest = witness_core::instrument::Manifest::path_for(&inst);
        let options = RunOptions {
            module: &inst,
            manifest,
            output: &out,
            // The func is inside the exported instance — addressed via `iface#func`.
            invoke: vec!["test:pkg/iface@1.0.0#run".to_string()],
            invoke_with_args: vec![],
            call_start: false,
            invoke_all: false,
            harness: None,
            component_backend: true,
            stub_imports: None,
        };
        run_module(&options).expect("component backend must resolve iface#func, not error");

        let record = RunRecord::load(&out).unwrap();
        assert_eq!(record.invoked, vec!["test:pkg/iface@1.0.0#run".to_string()]);
        let total: u64 = record.branches.iter().map(|b| b.hits).sum();
        assert!(
            total >= 1,
            "the branch inside the exported instance must count"
        );
    }

    /// Issue #107 (DEC-043) — `--invoke-with-args` must address WIT-style
    /// export names, which always contain ':'. The spec separates name
    /// from args on '=' when present (WIT-safe), else on ':' (legacy).
    #[test]
    fn invoke_spec_wit_name_uses_equals_separator() {
        // A WIT/canonical-ABI export name with typed args after '='.
        let (name, args) = parse_invoke_spec("relay:flight/cascade@1.0.0#monitor=2.0").unwrap();
        assert_eq!(name, "relay:flight/cascade@1.0.0#monitor");
        assert_eq!(args, vec!["2.0"]);
    }

    #[test]
    fn invoke_spec_legacy_colon_still_works() {
        let (name, args) = parse_invoke_spec("is_leap:2024").unwrap();
        assert_eq!(name, "is_leap");
        assert_eq!(args, vec!["2024"]);
        // Multiple args, legacy form.
        let (n2, a2) = parse_invoke_spec("parse:0,12,3.14").unwrap();
        assert_eq!(n2, "parse");
        assert_eq!(a2, vec!["0", "12", "3.14"]);
    }

    #[test]
    fn invoke_spec_equals_takes_precedence_over_colon() {
        // The '=' wins even though ':' appears earlier in the WIT name —
        // this is the exact case the old first-':' split mangled.
        let (name, args) = parse_invoke_spec("wasi:cli/run@0.2.0#run=1,2").unwrap();
        assert_eq!(name, "wasi:cli/run@0.2.0#run");
        assert_eq!(args, vec!["1", "2"]);
    }

    #[test]
    fn invoke_spec_equals_empty_args() {
        let (name, args) = parse_invoke_spec("ns:pkg/i@1.0.0#f=").unwrap();
        assert_eq!(name, "ns:pkg/i@1.0.0#f");
        assert!(args.is_empty());
    }

    fn instrument_and_emit(
        wat_src: &str,
        out_path: &Path,
    ) -> Vec<witness_core::instrument::BranchEntry> {
        let wasm = wat::parse_str(wat_src).unwrap();
        let mut module = walrus::Module::from_buffer(&wasm).unwrap();
        let entries = instrument_module(&mut module, "test").unwrap();
        std::fs::write(out_path, module.emit_wasm()).unwrap();
        entries
    }

    #[test]
    fn round_trip_if_else_then_arm() {
        let wat_src = r#"
            (module
              (func $choose (param i32) (result i32)
                local.get 0
                if (result i32)
                  i32.const 42
                else
                  i32.const 99
                end)
              (func (export "hit_then") (result i32)
                i32.const 1
                call $choose)
              (func (export "hit_else") (result i32)
                i32.const 0
                call $choose))
        "#;
        let dir = tempdir().unwrap();
        let wasm_path = dir.path().join("prog.wasm");
        let manifest_path = dir.path().join("prog.wasm.witness.json");
        let run_path = dir.path().join("run.json");
        let entries = instrument_and_emit(wat_src, &wasm_path);
        let manifest = Manifest {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_source: wasm_path.to_string_lossy().into_owned(),
            original_module_sha256: None,
            returns_recorded: Default::default(),
            hidden_branches: Default::default(),
            trace_format: witness_core::instrument::TRACE_FORMAT,
            branches: entries,
            decisions: vec![],
            branch_inline_contexts: std::collections::BTreeMap::new(),
            branch_inline_chains: std::collections::BTreeMap::new(),

            attribution_source: Default::default(),
            clamped_branches: 0,
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

        let options = RunOptions {
            module: &wasm_path,
            manifest: manifest_path,
            output: &run_path,
            invoke: vec!["hit_then".to_string()],
            call_start: false,
            invoke_with_args: vec![],
            invoke_all: false,
            harness: None,
            component_backend: false,
            stub_imports: None,
        };
        run_module(&options).unwrap();

        let record = RunRecord::load(&run_path).unwrap();
        let then_hit = record
            .branches
            .iter()
            .find(|b| b.kind == BranchKind::IfThen)
            .expect("then branch");
        let else_hit = record
            .branches
            .iter()
            .find(|b| b.kind == BranchKind::IfElse)
            .expect("else branch");
        assert_eq!(then_hit.hits, 1, "then arm should fire once");
        assert_eq!(else_hit.hits, 0, "else arm should not fire");
    }

    #[test]
    fn round_trip_br_if_taken() {
        let dir = tempdir().unwrap();
        let wasm_path = dir.path().join("prog.wasm");
        let manifest_path = dir.path().join("prog.wasm.witness.json");
        let run_path = dir.path().join("run.json");
        let wat_src = r#"
            (module
              (func (export "take_branch") (result i32)
                (block $exit (result i32)
                  i32.const 42
                  i32.const 1
                  br_if $exit
                  drop
                  i32.const 99)))
        "#;
        let entries = instrument_and_emit(wat_src, &wasm_path);
        let manifest = Manifest {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_source: wasm_path.to_string_lossy().into_owned(),
            original_module_sha256: None,
            returns_recorded: Default::default(),
            hidden_branches: Default::default(),
            trace_format: witness_core::instrument::TRACE_FORMAT,
            branches: entries,
            decisions: vec![],
            branch_inline_contexts: std::collections::BTreeMap::new(),
            branch_inline_chains: std::collections::BTreeMap::new(),

            attribution_source: Default::default(),
            clamped_branches: 0,
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        let options = RunOptions {
            module: &wasm_path,
            manifest: manifest_path,
            output: &run_path,
            invoke: vec!["take_branch".to_string()],
            call_start: false,
            invoke_with_args: vec![],
            invoke_all: false,
            harness: None,
            component_backend: false,
            stub_imports: None,
        };
        run_module(&options).unwrap();
        let record = RunRecord::load(&run_path).unwrap();
        let brif_hit = record
            .branches
            .iter()
            .find(|b| b.kind == BranchKind::BrIf)
            .expect("br_if branch");
        assert_eq!(brif_hit.hits, 1, "br_if taken path should fire once");
    }

    #[test]
    fn harness_subprocess_round_trip() {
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
        let dir = tempdir().unwrap();
        let wasm_path = dir.path().join("prog.wasm");
        let manifest_path = dir.path().join("prog.wasm.witness.json");
        let run_path = dir.path().join("run.json");
        let entries = instrument_and_emit(wat_src, &wasm_path);
        let manifest = Manifest {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_source: wasm_path.to_string_lossy().into_owned(),
            original_module_sha256: None,
            returns_recorded: Default::default(),
            hidden_branches: Default::default(),
            trace_format: witness_core::instrument::TRACE_FORMAT,
            branches: entries,
            decisions: vec![],
            branch_inline_contexts: std::collections::BTreeMap::new(),
            branch_inline_chains: std::collections::BTreeMap::new(),

            attribution_source: Default::default(),
            clamped_branches: 0,
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        let harness_cmd = r#"cat > "$WITNESS_OUTPUT" <<'EOF'
{
  "schema": "witness-harness-v1",
  "counters": { "0": 7 },
  "aborted": []
}
EOF"#;
        let options = RunOptions {
            module: &wasm_path,
            manifest: manifest_path,
            output: &run_path,
            invoke: vec![],
            call_start: false,
            invoke_with_args: vec![],
            invoke_all: false,
            harness: Some(harness_cmd.to_string()),
            component_backend: false,
            stub_imports: None,
        };
        run_module(&options).unwrap();
        let record = RunRecord::load(&run_path).unwrap();
        let then_hit = record
            .branches
            .iter()
            .find(|b| b.kind == BranchKind::IfThen)
            .expect("then branch");
        assert_eq!(then_hit.hits, 7);
    }

    /// v0.9.6 — `--invoke-with-args` parses positional values against
    /// `func.ty()`. The 1-arg `if/else` export takes an i32 selector,
    /// so spec `take_branch:1` should call with `Val::I32(1)` and hit
    /// the then-branch counter.
    #[test]
    fn invoke_with_args_positional_typed_call() {
        let wat_src = r#"
            (module
              (func (export "take_branch") (param i32) (result i32)
                local.get 0
                if (result i32)
                  i32.const 1
                else
                  i32.const 0
                end))
        "#;
        let dir = tempdir().unwrap();
        let wasm_path = dir.path().join("prog.wasm");
        let manifest_path = dir.path().join("prog.wasm.witness.json");
        let run_path = dir.path().join("run.json");
        let entries = instrument_and_emit(wat_src, &wasm_path);
        let manifest = Manifest {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_source: wasm_path.to_string_lossy().into_owned(),
            original_module_sha256: None,
            returns_recorded: Default::default(),
            hidden_branches: Default::default(),
            trace_format: witness_core::instrument::TRACE_FORMAT,
            branches: entries,
            decisions: vec![],
            branch_inline_contexts: std::collections::BTreeMap::new(),
            branch_inline_chains: std::collections::BTreeMap::new(),

            attribution_source: Default::default(),
            clamped_branches: 0,
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        let options = RunOptions {
            module: &wasm_path,
            manifest: manifest_path,
            output: &run_path,
            invoke: vec![],
            invoke_with_args: vec!["take_branch:1".to_string()],
            call_start: false,
            invoke_all: false,
            harness: None,
            component_backend: false,
            stub_imports: None,
        };
        run_module(&options).unwrap();
        let record = RunRecord::load(&run_path).unwrap();
        let then_hit = record
            .branches
            .iter()
            .find(|b| b.kind == BranchKind::IfThen)
            .expect("then branch");
        assert_eq!(then_hit.hits, 1, "i32=1 should pick the then branch");
        // v0.11.0: invoked list preserves the full typed-args spec
        // (was bare "take_branch" pre-v0.11) so a reviewer can map
        // each row in the truth table back to the input that
        // produced it. Used by predicate.measurement.test_cases.
        assert_eq!(
            record.invoked.first().map(String::as_str),
            Some("take_branch:1")
        );
    }

    /// v0.9.6 — wrong arg count returns the explanatory error.
    #[test]
    fn invoke_with_args_arity_mismatch_errors() {
        let wat_src = r#"
            (module
              (func (export "two_args") (param i32) (param i32) (result i32)
                local.get 0))
        "#;
        let dir = tempdir().unwrap();
        let wasm_path = dir.path().join("prog.wasm");
        let manifest_path = dir.path().join("prog.wasm.witness.json");
        let run_path = dir.path().join("run.json");
        let entries = instrument_and_emit(wat_src, &wasm_path);
        let manifest = Manifest {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_source: wasm_path.to_string_lossy().into_owned(),
            original_module_sha256: None,
            returns_recorded: Default::default(),
            hidden_branches: Default::default(),
            trace_format: witness_core::instrument::TRACE_FORMAT,
            branches: entries,
            decisions: vec![],
            branch_inline_contexts: std::collections::BTreeMap::new(),
            branch_inline_chains: std::collections::BTreeMap::new(),

            attribution_source: Default::default(),
            clamped_branches: 0,
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        let options = RunOptions {
            module: &wasm_path,
            manifest: manifest_path,
            output: &run_path,
            invoke: vec![],
            invoke_with_args: vec!["two_args:42".to_string()], // missing the second arg
            call_start: false,
            invoke_all: false,
            harness: None,
            component_backend: false,
            stub_imports: None,
        };
        let err = run_module(&options).expect_err("arity mismatch must error");
        let msg = format!("{err}");
        assert!(msg.contains("1 values"), "{msg}");
        assert!(msg.contains("2 params"), "{msg}");
    }

    /// v0.9.5 — round-trip test for harness mode v2. Builds a minimal
    /// instrumented module, runs it once via embedded mode, captures the
    /// per-row state, then synthesises a `witness-harness-v2` snapshot
    /// from that captured state and feeds it through `--harness`. The
    /// resulting record must match the embedded one byte-for-byte modulo
    /// volatile fields (witness_version, module_path).
    #[test]
    fn harness_v2_full_mcdc_round_trip() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as B64;

        let wat_src = r#"
            (module
              (func (export "row_takes_then") (param i32) (result i32)
                local.get 0
                if (result i32)
                  i32.const 1
                else
                  i32.const 0
                end))
        "#;
        // Note: this WAT compiles to an `if/else` branch which witness
        // counts as IfThen + IfElse. That is enough to exercise the
        // schema fields end-to-end without a full br_if-chain decision.
        let dir = tempdir().unwrap();
        let wasm_path = dir.path().join("prog.wasm");
        let manifest_path = dir.path().join("prog.wasm.witness.json");
        let run_path_v1 = dir.path().join("run-v1.json");
        let entries = instrument_and_emit(wat_src, &wasm_path);
        let manifest = Manifest {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_source: wasm_path.to_string_lossy().into_owned(),
            original_module_sha256: None,
            returns_recorded: Default::default(),
            hidden_branches: Default::default(),
            trace_format: witness_core::instrument::TRACE_FORMAT,
            branches: entries,
            decisions: vec![],
            branch_inline_contexts: std::collections::BTreeMap::new(),
            branch_inline_chains: std::collections::BTreeMap::new(),

            attribution_source: Default::default(),
            clamped_branches: 0,
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

        // Synthesise a v2 snapshot the same way a Node WASI harness would:
        // one row, taking the if/then branch (counter id 0).
        let trace_bytes = vec![0u8; 16]; // header only, no records
        let trace_b64 = B64.encode(&trace_bytes);
        let v2_snapshot = format!(
            r#"{{
              "schema": "witness-harness-v2",
              "counters": {{ "0": 1, "1": 0 }},
              "rows": [
                {{
                  "name": "row_takes_then",
                  "outcome": 1,
                  "brvals": {{}},
                  "brcnts": {{}},
                  "trace_b64": "{trace_b64}"
                }}
              ],
              "aborted": []
            }}"#
        );
        let harness_cmd = format!(
            r#"cat > "$WITNESS_OUTPUT" <<'EOF'
{v2_snapshot}
EOF"#
        );
        let options = RunOptions {
            module: &wasm_path,
            manifest: manifest_path.clone(),
            output: &run_path_v1,
            invoke: vec![],
            call_start: false,
            invoke_with_args: vec![],
            invoke_all: false,
            harness: Some(harness_cmd),
            component_backend: false,
            stub_imports: None,
        };
        run_module(&options).unwrap();

        let record = RunRecord::load(&run_path_v1).unwrap();
        let then_hit = record
            .branches
            .iter()
            .find(|b| b.kind == BranchKind::IfThen)
            .expect("then branch");
        assert_eq!(then_hit.hits, 1, "v2 counters wired through the same as v1");
        // The v2 path attaches per-row decisions data (empty here because
        // the manifest has no decisions, but the schema is populated).
        assert_eq!(record.trace_health.rows, 1);
        assert!(
            record.invoked.first().map(String::as_str).unwrap_or("") == "row_takes_then",
            "v2 invoked list should pick up the row name"
        );
    }

    /// v0.9.5 — schema rejection: an unknown schema string returns the
    /// new error message naming both supported versions.
    #[test]
    fn harness_unknown_schema_is_rejected() {
        let wat_src = r#"(module (func (export "f") (result i32) i32.const 0))"#;
        let dir = tempdir().unwrap();
        let wasm_path = dir.path().join("prog.wasm");
        let manifest_path = dir.path().join("prog.wasm.witness.json");
        let run_path = dir.path().join("run.json");
        let entries = instrument_and_emit(wat_src, &wasm_path);
        let manifest = Manifest {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_source: wasm_path.to_string_lossy().into_owned(),
            original_module_sha256: None,
            returns_recorded: Default::default(),
            hidden_branches: Default::default(),
            trace_format: witness_core::instrument::TRACE_FORMAT,
            branches: entries,
            decisions: vec![],
            branch_inline_contexts: std::collections::BTreeMap::new(),
            branch_inline_chains: std::collections::BTreeMap::new(),

            attribution_source: Default::default(),
            clamped_branches: 0,
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

        let harness_cmd = r#"cat > "$WITNESS_OUTPUT" <<'EOF'
{
  "schema": "witness-harness-vfuture",
  "counters": {}
}
EOF"#;
        let options = RunOptions {
            module: &wasm_path,
            manifest: manifest_path,
            output: &run_path,
            invoke: vec![],
            call_start: false,
            invoke_with_args: vec![],
            invoke_all: false,
            harness: Some(harness_cmd.to_string()),
            component_backend: false,
            stub_imports: None,
        };
        let err = run_module(&options).expect_err("unknown schema must error");
        let msg = format!("{err}");
        assert!(msg.contains("witness-harness-v1"), "{msg}");
        assert!(msg.contains("witness-harness-v2"), "{msg}");
        assert!(msg.contains("witness-harness-vfuture"), "{msg}");
    }

    #[test]
    fn invoke_all_discovers_and_filters_exports() {
        // v0.11.3 — `--invoke-all` should auto-invoke every no-arg
        // non-`__witness_*` export. Module here exposes:
        //   - `hit_then` and `hit_else` (no-arg, expected to fire)
        //   - `with_args` (one i32 param, must be skipped — would
        //     otherwise crash with "expected 1 arg, got 0")
        // Witness instrumentation also adds its own `__witness_*`
        // exports which must be skipped silently.
        let wat_src = r#"
            (module
              (func $choose (param i32) (result i32)
                local.get 0
                if (result i32)
                  i32.const 42
                else
                  i32.const 99
                end)
              (func (export "hit_then") (result i32)
                i32.const 1
                call $choose)
              (func (export "hit_else") (result i32)
                i32.const 0
                call $choose)
              (func (export "with_args") (param i32) (result i32)
                local.get 0
                call $choose))
        "#;
        let dir = tempdir().unwrap();
        let wasm_path = dir.path().join("prog.wasm");
        let manifest_path = dir.path().join("prog.wasm.witness.json");
        let run_path = dir.path().join("run.json");
        let entries = instrument_and_emit(wat_src, &wasm_path);
        let manifest = Manifest {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_source: wasm_path.to_string_lossy().into_owned(),
            original_module_sha256: None,
            returns_recorded: Default::default(),
            hidden_branches: Default::default(),
            trace_format: witness_core::instrument::TRACE_FORMAT,
            branches: entries,
            decisions: vec![],
            branch_inline_contexts: std::collections::BTreeMap::new(),
            branch_inline_chains: std::collections::BTreeMap::new(),

            attribution_source: Default::default(),
            clamped_branches: 0,
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

        let options = RunOptions {
            module: &wasm_path,
            manifest: manifest_path,
            output: &run_path,
            invoke: vec![],
            call_start: false,
            invoke_with_args: vec![],
            invoke_all: true,
            harness: None,
            component_backend: false,
            stub_imports: None,
        };
        run_module(&options).unwrap();

        let record = RunRecord::load(&run_path).unwrap();
        // Both no-arg exports should appear in `invoked` (in module
        // export order); `with_args` must NOT, and no `__witness_*`
        // export should leak through either.
        let invoked: Vec<&str> = record
            .invoked
            .iter()
            .filter(|s| !s.starts_with("__witness_trace_bytes="))
            .map(String::as_str)
            .collect();
        assert!(
            invoked.contains(&"hit_then"),
            "auto-discovery missed hit_then: {invoked:?}"
        );
        assert!(
            invoked.contains(&"hit_else"),
            "auto-discovery missed hit_else: {invoked:?}"
        );
        assert!(
            !invoked.contains(&"with_args"),
            "auto-discovery should skip param-having exports: {invoked:?}"
        );
        assert!(
            !invoked.iter().any(|s| s.starts_with("__witness_")),
            "auto-discovery leaked witness instrumentation export: {invoked:?}"
        );
        // Both then and else arms should now have been hit.
        let then_hit = record
            .branches
            .iter()
            .find(|b| b.kind == BranchKind::IfThen)
            .expect("then branch");
        let else_hit = record
            .branches
            .iter()
            .find(|b| b.kind == BranchKind::IfElse)
            .expect("else branch");
        assert_eq!(then_hit.hits, 1, "then arm should fire from hit_then");
        assert_eq!(else_hit.hits, 1, "else arm should fire from hit_else");
    }

    #[test]
    fn br_table_records_brval_and_brcnt_per_arm() {
        // v0.11.5 — drive a br_table with three different
        // selectors across three rows; confirm that for each row
        // the firing arm's brval == discriminant value and brcnt
        // == 1, while the non-firing arms' brval/brcnt stay
        // zero (cleared by row_reset between rows).
        // br_table 0 1 2 means: 2 explicit targets + default
        // (selector 0 → arm 0; selector 1 → arm 1; selector >= 2
        // → default).
        let wat_src = r#"
            (module
              (func (export "fire") (param i32)
                block
                  block
                    block
                      local.get 0
                      br_table 0 1 2
                    end
                  end
                end))
        "#;
        let dir = tempdir().unwrap();
        let wasm_path = dir.path().join("prog.wasm");
        let manifest_path = dir.path().join("prog.wasm.witness.json");
        let run_path = dir.path().join("run.json");
        let entries = instrument_and_emit(wat_src, &wasm_path);
        let manifest = Manifest {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_source: wasm_path.to_string_lossy().into_owned(),
            original_module_sha256: None,
            returns_recorded: Default::default(),
            hidden_branches: Default::default(),
            trace_format: witness_core::instrument::TRACE_FORMAT,
            branches: entries.clone(),
            decisions: vec![],
            branch_inline_contexts: std::collections::BTreeMap::new(),
            branch_inline_chains: std::collections::BTreeMap::new(),

            attribution_source: Default::default(),
            clamped_branches: 0,
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

        // Three rows: one per arm. Use --invoke-with-args to drive
        // the i32 selector (the v0.9.6 typed-args path).
        let options = RunOptions {
            module: &wasm_path,
            manifest: manifest_path,
            output: &run_path,
            invoke: vec![],
            invoke_with_args: vec![
                "fire:0".to_string(),
                "fire:1".to_string(),
                "fire:7".to_string(),
            ],
            call_start: false,
            invoke_all: false,
            harness: None,
            component_backend: false,
            stub_imports: None,
        };
        run_module(&options).unwrap();

        let record = RunRecord::load(&run_path).unwrap();
        // Locate each arm's branch id by target_index / kind.
        let arm0_id = entries
            .iter()
            .find(|e| e.kind == BranchKind::BrTableTarget && e.target_index == Some(0))
            .expect("arm0")
            .id;
        let arm1_id = entries
            .iter()
            .find(|e| e.kind == BranchKind::BrTableTarget && e.target_index == Some(1))
            .expect("arm1")
            .id;
        let default_id = entries
            .iter()
            .find(|e| e.kind == BranchKind::BrTableDefault)
            .expect("default")
            .id;

        // Pull rows for the (single) reconstructed decision. With no
        // user-supplied decisions in the manifest (decisions: vec![]),
        // the runner's per-decision rows machinery produces nothing —
        // we instead inspect the per-row decisions in the run record.
        // The br_table arm hit counts must match the input pattern.
        let arm0_hits = record
            .branches
            .iter()
            .find(|b| b.id == arm0_id)
            .expect("arm0 hits")
            .hits;
        let arm1_hits = record
            .branches
            .iter()
            .find(|b| b.id == arm1_id)
            .expect("arm1 hits")
            .hits;
        let default_hits = record
            .branches
            .iter()
            .find(|b| b.id == default_id)
            .expect("default hits")
            .hits;
        assert_eq!(arm0_hits, 1, "arm 0 should fire once (selector=0)");
        assert_eq!(arm1_hits, 1, "arm 1 should fire once (selector=1)");
        assert_eq!(
            default_hits, 1,
            "default should fire once (selector=7 → ≥ 2)"
        );
    }

    #[test]
    fn invoke_all_with_no_invocable_exports_errors() {
        // Module with only a parameterised export. `--invoke-all`
        // alone (no explicit `--invoke`) must surface a helpful
        // error rather than silently produce a zero-row run record.
        let wat_src = r#"
            (module
              (func (export "with_args") (param i32) (result i32)
                local.get 0
                drop
                i32.const 0))
        "#;
        let dir = tempdir().unwrap();
        let wasm_path = dir.path().join("prog.wasm");
        let manifest_path = dir.path().join("prog.wasm.witness.json");
        let run_path = dir.path().join("run.json");
        let entries = instrument_and_emit(wat_src, &wasm_path);
        let manifest = Manifest {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_source: wasm_path.to_string_lossy().into_owned(),
            original_module_sha256: None,
            returns_recorded: Default::default(),
            hidden_branches: Default::default(),
            trace_format: witness_core::instrument::TRACE_FORMAT,
            branches: entries,
            decisions: vec![],
            branch_inline_contexts: std::collections::BTreeMap::new(),
            branch_inline_chains: std::collections::BTreeMap::new(),

            attribution_source: Default::default(),
            clamped_branches: 0,
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

        let options = RunOptions {
            module: &wasm_path,
            manifest: manifest_path,
            output: &run_path,
            invoke: vec![],
            call_start: false,
            invoke_with_args: vec![],
            invoke_all: true,
            harness: None,
            component_backend: false,
            stub_imports: None,
        };
        let err = run_module(&options).expect_err("--invoke-all with nothing to invoke must error");
        let msg = format!("{err}");
        assert!(
            msg.contains("--invoke-all"),
            "error should mention the flag: {msg}"
        );
    }

    #[test]
    fn harness_subprocess_failure_propagates() {
        let dir = tempdir().unwrap();
        let manifest = Manifest {
            schema_version: "1".to_string(),
            witness_version: "test".to_string(),
            module_source: "fake".to_string(),
            original_module_sha256: None,
            returns_recorded: Default::default(),
            hidden_branches: Default::default(),
            trace_format: witness_core::instrument::TRACE_FORMAT,
            branches: vec![],
            decisions: vec![],
            branch_inline_contexts: std::collections::BTreeMap::new(),
            branch_inline_chains: std::collections::BTreeMap::new(),

            attribution_source: Default::default(),
            clamped_branches: 0,
        };
        let manifest_path = dir.path().join("manifest.json");
        let module_path = dir.path().join("prog.wasm");
        let run_path = dir.path().join("run.json");
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        std::fs::write(&module_path, b"\x00asm\x01\x00\x00\x00").unwrap();
        let options = RunOptions {
            module: &module_path,
            manifest: manifest_path,
            output: &run_path,
            invoke: vec![],
            call_start: false,
            invoke_with_args: vec![],
            invoke_all: false,
            harness: Some("exit 1".to_string()),
            component_backend: false,
            stub_imports: None,
        };
        let result = run_module(&options);
        assert!(matches!(result, Err(Error::Harness { .. })));
    }
}
