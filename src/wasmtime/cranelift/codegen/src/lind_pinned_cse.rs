//! lind-wasm: reuse `get_pinned_reg` results within call-free regions.
//!
//! With `lind_vmctx_in_pinned_reg`, every use of the `vmctx` global value
//! is legalized to its own `get_pinned_reg`. That instruction has side
//! effects, so the e-graph never merges or hoists it, and every chain
//! derived from it (`vmctx -> memory definition -> heap base`, ...) is a
//! fresh SSA value at each use. The `readonly` + `can_move` loads in those
//! chains could otherwise be merged (GVN) and hoisted out of loops (LICM),
//! as they are in normal codegen.
//!
//! The position-oblivious invariant only forbids a `vmctx`-derived pointer
//! being live across a call (see `lind_poc_check`). So a `get_pinned_reg`
//! can reuse an earlier one when no call (and no `set_pinned_reg`) lies on
//! any path between them. This pass computes that with a forward dataflow:
//! at each point, the value of the pinned register that is "available",
//! meaning defined on every path to here with no call since. Then it
//! replaces every `get_pinned_reg` where a value is available by that value.
//!
//! After this pass, GVN and LICM work on the derived loads as usual within
//! each call-free region. Their results can't escape the region: they depend
//! on the region's `get_pinned_reg` value, and that value never reaches past
//! a call. `lind_poc_check` still verifies the final code.

use crate::FxHashSet;
use crate::cursor::{Cursor, FuncCursor};
use crate::dominator_tree::DominatorTree;
use crate::flowgraph::ControlFlowGraph;
use crate::ir::{Block, Function, Inst, InstBuilder, Opcode, Value};
use alloc::vec::Vec;
use cranelift_entity::SecondaryMap;

/// The pinned-register value available at a program point.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Avail {
    /// Not computed yet (optimistic start of the fixpoint).
    #[default]
    Top,
    /// No value available: a call or `set_pinned_reg` may intervene.
    None,
    /// This `get_pinned_reg` result is valid on every path to here.
    Val(Value),
}

fn meet(a: Avail, b: Avail) -> Avail {
    match (a, b) {
        (Avail::Top, x) | (x, Avail::Top) => x,
        (Avail::Val(x), Avail::Val(y)) if x == y => Avail::Val(x),
        _ => Avail::None,
    }
}

/// Does `inst` invalidate the available pinned-register value? Calls do,
/// except those known never to reach `fork` (`lind_nonforking_calls`): they
/// preserve the pinned register, and no stack copy can happen during them.
fn kills(func: &Function, nonforking: &FxHashSet<Inst>, inst: Inst) -> bool {
    let op = func.dfg.insts[inst].opcode();
    (op.is_call() && !nonforking.contains(&inst))
        || op == Opcode::SetPinnedReg
        || op == Opcode::StackSwitch
}

/// The state at the end of `block`, given the state at its start.
fn transfer(
    func: &Function,
    nonforking: &FxHashSet<Inst>,
    block: Block,
    mut state: Avail,
) -> Avail {
    for inst in func.layout.block_insts(block) {
        if kills(func, nonforking, inst) {
            state = Avail::None;
        } else if func.dfg.insts[inst].opcode() == Opcode::GetPinnedReg {
            if !matches!(state, Avail::Val(_)) {
                state = Avail::Val(func.dfg.first_result(inst));
            }
        }
    }
    state
}

/// Run the pass. Returns the number of `get_pinned_reg`s removed.
pub fn run(func: &mut Function, cfg: &ControlFlowGraph, domtree: &DominatorTree) -> usize {
    let rpo: Vec<Block> = domtree.cfg_rpo().copied().collect();
    let nonforking: FxHashSet<Inst> = func.stencil.lind_nonforking_calls.iter().copied().collect();
    let Some(&entry) = rpo.first() else {
        return 0;
    };

    // Seed a `get_pinned_reg` right after every kill that falls through
    // (calls that may fork, `set_pinned_reg`). Otherwise the first read after,
    // say, a call before a loop sits inside the loop header, so values derived
    // from it are not loop-invariant and LICM cannot hoist them. Seeds that end
    // up unused are deleted by `remat`.
    let pinned_ty = rpo.iter().find_map(|&b| {
        func.layout
            .block_insts(b)
            .find(|&i| func.dfg.insts[i].opcode() == Opcode::GetPinnedReg)
            .map(|i| func.dfg.value_type(func.dfg.first_result(i)))
    });
    let Some(pinned_ty) = pinned_ty else {
        return 0;
    };
    let seed_after: Vec<Inst> = rpo
        .iter()
        .flat_map(|&b| func.layout.block_insts(b))
        .filter(|&i| kills(func, &nonforking, i) && !func.dfg.insts[i].opcode().is_terminator())
        .collect();
    let mut pos = FuncCursor::new(func);
    for inst in seed_after {
        pos.goto_after_inst(inst);
        pos.ins().get_pinned_reg(pinned_ty);
    }
    let func = pos.func;

    // Forward dataflow to a fixpoint over the reachable blocks.
    let mut entry_state: SecondaryMap<Block, Avail> = SecondaryMap::new();
    let mut exit_state: SecondaryMap<Block, Avail> = SecondaryMap::new();
    let mut changed = true;
    while changed {
        changed = false;
        for &block in &rpo {
            // The entry block may also be a loop header, but nothing is
            // available on entry to the function.
            let input = if block == entry {
                Avail::None
            } else {
                cfg.pred_iter(block)
                    .fold(Avail::Top, |acc, pred| meet(acc, exit_state[pred.block]))
            };
            let output = transfer(func, &nonforking, block, input);
            if entry_state[block] != input || exit_state[block] != output {
                entry_state[block] = input;
                exit_state[block] = output;
                changed = true;
            }
        }
    }

    // Replace redundant `get_pinned_reg`s by the available value.
    let mut removed = 0;
    let mut pos = FuncCursor::new(func);
    for &block in &rpo {
        let mut state = match entry_state[block] {
            Avail::Top => Avail::None,
            s => s,
        };
        pos.goto_top(block);
        while let Some(inst) = pos.next_inst() {
            if kills(pos.func, &nonforking, inst) {
                state = Avail::None;
                continue;
            }
            if pos.func.dfg.insts[inst].opcode() != Opcode::GetPinnedReg {
                continue;
            }
            let result = pos.func.dfg.first_result(inst);
            match state {
                Avail::Val(v) => {
                    pos.remove_inst_and_step_back();
                    pos.func.dfg.change_to_alias(result, v);
                    removed += 1;
                }
                _ => state = Avail::Val(result),
            }
        }
    }
    if removed > 0 {
        func.dfg.resolve_all_aliases();
    }
    removed
}

fn is_pinned_read(func: &Function, v: Value) -> bool {
    match func.dfg.value_def(v) {
        crate::ir::ValueDef::Result(inst, _) => {
            func.dfg.insts[inst].opcode() == Opcode::GetPinnedReg
        }
        _ => false,
    }
}

/// Run after the e-graph: give every use of a `get_pinned_reg` result its own
/// `get_pinned_reg` right before it, and drop the originals.
///
/// `run` (before the e-graph) merges `get_pinned_reg`s so that values
/// derived from them can be merged and hoisted. That leaves the root itself
/// with long live ranges, which the register allocator may spill to the
/// stack, even though the value is always available for free in the pinned
/// register. Rematerializing the root per use keeps the merged/hoisted
/// derived values and makes every root live for a single instruction.
/// Returns the number of uses rewritten.
pub fn remat(func: &mut Function) -> usize {
    let mut rewritten = 0;
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for block in blocks {
        let mut next = func.layout.first_inst(block);
        while let Some(inst) = next {
            next = func.layout.next_inst(inst);
            if func.dfg.insts[inst].opcode() == Opcode::GetPinnedReg {
                continue;
            }
            let mut pinned: smallvec::SmallVec<[(Value, Value); 2]> = smallvec::SmallVec::new();
            for v in func.dfg.inst_values(inst) {
                if is_pinned_read(func, v) && !pinned.iter().any(|(old, _)| *old == v) {
                    pinned.push((v, v));
                }
            }
            if pinned.is_empty() {
                continue;
            }
            let mut pos = FuncCursor::new(func).at_inst(inst);
            for (old, new) in pinned.iter_mut() {
                let ty = pos.func.dfg.value_type(*old);
                *new = pos.ins().get_pinned_reg(ty);
            }
            func.dfg.map_inst_values(inst, |v| {
                pinned
                    .iter()
                    .find(|(old, _)| *old == v)
                    .map_or(v, |(_, new)| *new)
            });
            rewritten += pinned.len();
        }
    }

    // Drop `get_pinned_reg`s that no longer have uses (they are side-effecting,
    // so nothing else removes them).
    let mut used: FxHashSet<Value> = FxHashSet::default();
    for block in func.layout.blocks() {
        for inst in func.layout.block_insts(block) {
            used.extend(func.dfg.inst_values(inst));
        }
    }
    let mut pos = FuncCursor::new(func);
    while let Some(_block) = pos.next_block() {
        while let Some(inst) = pos.next_inst() {
            if pos.func.dfg.insts[inst].opcode() == Opcode::GetPinnedReg
                && !used.contains(&pos.func.dfg.first_result(inst))
            {
                pos.remove_inst_and_step_back();
            }
        }
    }
    rewritten
}
