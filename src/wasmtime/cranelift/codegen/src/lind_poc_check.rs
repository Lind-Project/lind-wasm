//! lind-wasm: position-oblivious code (POC) checker.
//!
//! With `lind_vmctx_in_pinned_reg`, the embedder (Wasmtime with
//! `lind_fork_safe`) relies on this invariant to copy a cage's wasm stack
//! verbatim on `fork`:
//!
//! > No absolute address (a pointer derived from `vmctx` or from the native
//! > stack) is live across a call.
//!
//! When `fork` is called, every wasm frame is stopped at a call site, so under
//! this invariant spill slots and callee-saved save areas hold only wasm
//! values (which are position-oblivious) or dead pointers. This pass checks
//! the invariant on optimized CLIF, the same role the static verifier plays
//! in DeCl (OSDI '25, section 5.2). See `docs/internal/decl-poc-fork.md` in
//! lind-wasm.
//!
//! Loads through a tainted pointer yield a pointer only when they carry no
//! alias region, i.e. Wasmtime's own `vmctx`/runtime-structure fields (heap
//! base, `VMStoreContext*`, import pointers). Loads in the `heap` region
//! (linear memory) and the `table` region (wasm globals and table elements,
//! which Wasmtime puts in the same region) yield wasm-level values. Known
//! blind spot: a `funcref` table element (`VMFuncRef*`) held live across a
//! call is not flagged.
//!
//! Exception-table dynamic contexts are reported separately: they are a known
//! gap (Phase 1b) rather than a codegen bug.

use crate::ir::{self, ArgumentPurpose, Function, Inst, InstructionData, Opcode, Value};
use crate::isa::TargetIsa;
use crate::{CodegenError, CodegenResult};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use cranelift_entity::{EntitySet, SecondaryMap};

/// The POC checker's findings for one function.
#[derive(Default, Debug)]
pub struct PocReport {
    /// Tainted values live across a call: `(call inst, value)`.
    pub violations: Vec<(Inst, Value)>,
    /// Tainted values used as exception-table dynamic contexts: `(call, value)`.
    pub exception_contexts: Vec<(Inst, Value)>,
}

fn is_taint_source(func: &Function, inst: Inst) -> bool {
    matches!(
        func.dfg.insts[inst].opcode(),
        Opcode::GetPinnedReg
            | Opcode::StackAddr
            | Opcode::DynamicStackAddr
            | Opcode::GetStackPointer
            | Opcode::GetFramePointer
    )
}

/// Does `inst` propagate taint from a tainted argument to its result?
fn propagates_taint(func: &Function, inst: Inst) -> bool {
    let op = func.dfg.insts[inst].opcode();
    if op.is_call() || op.can_store() {
        return false;
    }
    if op.can_load() {
        // A load *through* a tainted pointer yields a pointer only if it is
        // a runtime-structure field (no alias region); `heap`/`table` loads
        // yield wasm values.
        return match func.dfg.insts[inst] {
            InstructionData::Load { flags, .. } => flags.alias_region().is_none(),
            _ => false,
        };
    }
    true
}

/// Run the taint analysis, then liveness, and report tainted values live
/// across calls.
pub fn check(func: &Function, isa: &dyn TargetIsa) -> PocReport {
    let ptr_ty = isa.pointer_type();
    let mut tainted: EntitySet<Value> = EntitySet::new();

    if let Some(vmctx) = func.special_param(ArgumentPurpose::VMContext) {
        tainted.insert(vmctx);
    }

    // Forward taint to a fixpoint (block params pick up taint from incoming
    // branch arguments, which can arrive along back-edges).
    let mut changed = true;
    while changed {
        changed = false;
        for block in func.layout.blocks() {
            for inst in func.layout.block_insts(block) {
                let results = func.dfg.inst_results(inst);
                if results.len() == 1 && func.dfg.value_type(results[0]) == ptr_ty {
                    let r = results[0];
                    if !tainted.contains(r)
                        && (is_taint_source(func, inst)
                            || (propagates_taint(func, inst)
                                && func
                                    .dfg
                                    .inst_args(inst)
                                    .iter()
                                    .any(|a| tainted.contains(*a))))
                    {
                        tainted.insert(r);
                        changed = true;
                    }
                }
                for bc in func.dfg.insts[inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    let dest = bc.block(&func.dfg.value_lists);
                    let params = func.dfg.block_params(dest);
                    for (i, arg) in bc.args(&func.dfg.value_lists).enumerate() {
                        if let Some(v) = arg.as_value() {
                            if tainted.contains(v) && !tainted.contains(params[i]) {
                                tainted.insert(params[i]);
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
    }

    // Backward liveness: live_in(B) = uses(B) U (live_out(B) - defs(B)).
    let mut live_in: SecondaryMap<ir::Block, Vec<Value>> = SecondaryMap::new();
    let succs = |inst: Inst| -> Vec<ir::Block> {
        func.dfg.insts[inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .map(|bc| bc.block(&func.dfg.value_lists))
            .collect()
    };
    let live_out_of = |live_in: &SecondaryMap<ir::Block, Vec<Value>>, block: ir::Block| {
        let mut out: EntitySet<Value> = EntitySet::new();
        if let Some(term) = func.layout.last_inst(block) {
            for s in succs(term) {
                for v in &live_in[s] {
                    out.insert(*v);
                }
            }
        }
        out
    };
    let blocks: Vec<ir::Block> = func.layout.blocks().collect();
    let mut changed = true;
    while changed {
        changed = false;
        for &block in blocks.iter().rev() {
            let mut live = live_out_of(&live_in, block);
            for inst in func.layout.block_insts(block).rev() {
                for r in func.dfg.inst_results(inst) {
                    live.remove(*r);
                }
                for v in func.dfg.inst_values(inst) {
                    live.insert(v);
                }
            }
            for p in func.dfg.block_params(block) {
                live.remove(*p);
            }
            let mut v: Vec<Value> = live.iter().collect();
            v.sort();
            if v != live_in[block] {
                live_in[block] = v;
                changed = true;
            }
        }
    }

    // At each call site, everything live after the call (other than its
    // results) is held across it.
    let mut report = PocReport::default();
    for &block in &blocks {
        let mut live = live_out_of(&live_in, block);
        for inst in func.layout.block_insts(block).rev() {
            let data = &func.dfg.insts[inst];
            let op = data.opcode();
            // Calls known never to reach `fork` are not stack-copy points.
            if op.is_call()
                && !op.is_return()
                && !func.stencil.lind_nonforking_calls.contains(&inst)
            {
                let mut after = live.clone();
                // `try_call`'s normal-return/handler arguments are used after
                // the call returns.
                for bc in data.branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    for arg in bc.args(&func.dfg.value_lists) {
                        if let Some(v) = arg.as_value() {
                            after.insert(v);
                        }
                    }
                }
                for r in func.dfg.inst_results(inst) {
                    after.remove(*r);
                }
                for v in after.iter() {
                    if tainted.contains(v) {
                        report.violations.push((inst, v));
                    }
                }
                if let Some(et) = data.exception_table() {
                    for ctx in func.dfg.exception_tables[et].contexts() {
                        if tainted.contains(ctx) {
                            report.exception_contexts.push((inst, ctx));
                        }
                    }
                }
            }
            for r in func.dfg.inst_results(inst) {
                live.remove(*r);
            }
            for v in func.dfg.inst_values(inst) {
                live.insert(v);
            }
        }
    }
    report
}

fn describe(func: &Function, call: Inst, v: Value) -> String {
    let def = match func.dfg.value_def(v) {
        ir::ValueDef::Result(i, _) => format!("{}", func.dfg.display_inst(i)),
        ir::ValueDef::Param(b, n) => format!("param {n} of {b}"),
        other => format!("{other:?}"),
    };
    format!(
        "  {v} (defined by `{def}`) is live across `{}`",
        func.dfg.display_inst(call)
    )
}

/// Run the checker and turn violations into a compile error.
pub fn verify(func: &Function, isa: &dyn TargetIsa) -> CodegenResult<()> {
    let report = check(func, isa);
    if !report.exception_contexts.is_empty() {
        log::debug!(
            "lind POC: {}: {} exception-table vmctx context(s) stored in frame (known gap)",
            func.name,
            report.exception_contexts.len()
        );
    }
    if report.violations.is_empty() {
        return Ok(());
    }
    let mut msg = format!(
        "lind POC check failed in {}: {} absolute pointer(s) live across calls\n",
        func.name,
        report.violations.len()
    );
    for (call, v) in report.violations.iter().take(16) {
        msg.push_str(&describe(func, *call, *v));
        msg.push('\n');
    }
    // Debugging aid: `LIND_POC_DUMP=<dir>` writes the offending function's
    // optimized CLIF to `<dir>/<name>.clif`.
    #[cfg(feature = "std")]
    if let Some(dir) = std::env::var_os("LIND_POC_DUMP") {
        let mut path = std::path::PathBuf::from(dir);
        path.push(format!("{}.clif", func.name).replace(':', "_"));
        let _ = std::fs::write(&path, format!("{}", func.display()));
    }
    Err(CodegenError::Unsupported(msg))
}
