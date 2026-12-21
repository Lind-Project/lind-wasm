//! lind-wasm: whole-module analysis of which calls may reach a
//! position-oblivious `fork`.
//!
//! In fork-safe codegen a call that may reach `fork` must not have any
//! `vmctx`- or stack-derived pointer live across it: the child resumes on a
//! copy of the stack at a different address. Most calls can never get there
//! (a comparator passed to `qsort`, `memcpy`, `strlen`, ...), and treating
//! them as fork points makes the compiler re-derive the heap base and other
//! `vmctx` loads after each of them.
//!
//! `fork` is only reachable through a lind import other than the few in
//! [`LIND_NEVER_FORKING_IMPORTS`]. A defined function may fork if it calls,
//! directly or by a tail call, a function that may fork, or makes an indirect
//! call that may fork. A `call_indirect` of type `T` may reach any function
//! in the module that escapes (is in a table, exported, or used in
//! `ref.func`) and has type `T`. This holds only when no outside code can put
//! functions in the tables (no imported or exported tables) and there is no
//! subtyping or reference passing that could bring in other functions. Any
//! other case, and every `call_ref`, is treated as a possible fork.

use crate::error::Result;
use crate::prelude::*;
use crate::{
    EntityIndex, FuncIndex, Initializer, ModuleInternedTypeIndex, ModuleTranslation,
    ModuleTypesBuilder, TypeIndex, WasmValType,
};
use cranelift_entity::EntityRef;
use std::collections::HashSet;
use wasmparser::Operator;

/// lind imports that can never reach `fork`. The epoch callback runs a
/// signal handler in a nested activation, where `fork` is rejected, and
/// `exit` unwinds without copying. The others are simple getters.
/// `make-syscall`, the entry point of `fork`, is not listed.
pub const LIND_NEVER_FORKING_IMPORTS: &[&str] = &[
    "epoch_callback",
    "debug-panic",
    "lind-get-memory-base",
    "lind-get-cage-id",
    "args_sizes_get",
    "args_get",
    "environ_sizes_get",
    "environ_get",
];

/// Result of the analysis.
#[derive(Debug, Default)]
pub struct LindForkInfo {
    /// Indexed by `FuncIndex`: whether calling the function may reach `fork`.
    pub may_fork: Vec<bool>,
    /// The `call_indirect` types that may reach `fork`; `None` when any
    /// indirect call may.
    pub indirect_fork_types: Option<HashSet<ModuleInternedTypeIndex>>,
}

impl LindForkInfo {
    /// Whether a direct call to `f` may reach `fork`.
    pub fn call_may_fork(&self, f: FuncIndex) -> bool {
        self.may_fork.get(f.index()).copied().unwrap_or(true)
    }

    /// Whether a `call_indirect` of type `ty` may reach `fork`.
    pub fn indirect_call_may_fork(&self, ty: ModuleInternedTypeIndex) -> bool {
        self.indirect_fork_types
            .as_ref()
            .map_or(true, |set| set.contains(&ty))
    }
}

#[derive(Default)]
struct Calls {
    direct: Vec<FuncIndex>,
    indirect: Vec<ModuleInternedTypeIndex>,
    unknown: bool,
}

/// Run the analysis over a translated module.
pub fn compute(t: &ModuleTranslation<'_>, types: &ModuleTypesBuilder) -> Result<LindForkInfo> {
    let m = &t.module;
    let mut may_fork = vec![false; m.functions.len()];

    // Imported functions: only the listed lind imports cannot fork.
    for init in m.initializers.iter() {
        let Initializer::Import { name, field, index } = init;
        if let EntityIndex::Function(f) = *index {
            let never = &m.strings[*name] == "lind"
                && LIND_NEVER_FORKING_IMPORTS.contains(&&m.strings[*field]);
            may_fork[f.index()] = !never;
        }
    }

    // Can only this module's escaping functions be `call_indirect` targets,
    // matched by exact type?
    let tables_closed = m.num_imported_tables == 0
        && !m
            .exports
            .values()
            .any(|e| matches!(e, EntityIndex::Table(_)));
    let no_subtyping_or_refs = types.wasm_types().all(|(_, sub)| {
        sub.is_final
            && sub.supertype.is_none()
            && sub.composite_type.inner.as_func().map_or(true, |f| {
                !f.params()
                    .iter()
                    .chain(f.results())
                    .any(|t| matches!(t, WasmValType::Ref(_)))
            })
    });
    let indirect_by_type = tables_closed && no_subtyping_or_refs;

    let calls_of = |body: &crate::FunctionBodyData<'_>| -> Result<Calls> {
        let mut calls = Calls::default();
        let mut reader = body.body.get_operators_reader()?;
        while !reader.eof() {
            match reader.read()? {
                Operator::Call { function_index } | Operator::ReturnCall { function_index } => {
                    calls.direct.push(FuncIndex::from_u32(function_index));
                }
                Operator::CallIndirect { type_index, .. }
                | Operator::ReturnCallIndirect { type_index, .. } => {
                    match m.types[TypeIndex::from_u32(type_index)].as_module_type_index() {
                        Some(ty) => calls.indirect.push(ty),
                        None => calls.unknown = true,
                    }
                }
                Operator::CallRef { .. } | Operator::ReturnCallRef { .. } => {
                    calls.unknown = true;
                }
                _ => {}
            }
        }
        Ok(calls)
    };
    let mut bodies = Vec::with_capacity(t.function_body_inputs.len());
    for (def, body) in t.function_body_inputs.iter() {
        let mut calls = calls_of(body)?;
        if !indirect_by_type && !calls.indirect.is_empty() {
            calls.unknown = true;
        }
        bodies.push((m.func_index(def), calls));
    }

    // Grow the may-fork set to a fixpoint.
    let fork_types = |may_fork: &[bool]| -> HashSet<ModuleInternedTypeIndex> {
        m.functions
            .iter()
            .filter(|(f, ty)| ty.is_escaping() && may_fork[f.index()])
            .filter_map(|(_, ty)| ty.signature.as_module_type_index())
            .collect()
    };
    loop {
        let types_forking = fork_types(&may_fork);
        let mut changed = false;
        for (f, calls) in &bodies {
            if may_fork[f.index()] {
                continue;
            }
            if calls.unknown
                || calls.direct.iter().any(|c| may_fork[c.index()])
                || calls.indirect.iter().any(|ty| types_forking.contains(ty))
            {
                may_fork[f.index()] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let indirect_fork_types = indirect_by_type.then(|| fork_types(&may_fork));
    #[cfg(feature = "std")]
    if std::env::var_os("LIND_FORK_INFO_DEBUG").is_some() {
        let name = |f: FuncIndex| {
            t.debuginfo
                .name_section
                .func_names
                .get(&f)
                .map(|n| n.to_string())
                .unwrap_or_else(|| format!("func[{}]", f.index()))
        };
        let forking: Vec<String> = may_fork
            .iter()
            .enumerate()
            .filter(|(i, mf)| **mf && *i >= m.num_imported_funcs)
            .map(|(i, _)| name(FuncIndex::new(i)))
            .collect();
        std::eprintln!(
            "lind-may-fork: indirect_by_type={indirect_by_type} defined={} may_fork={} forking_types={:?}",
            t.function_body_inputs.len(),
            forking.len(),
            indirect_fork_types.as_ref().map(|s| s.len()),
        );
        std::eprintln!("lind-may-fork: forking: {}", forking.join(" "));
    }
    Ok(LindForkInfo {
        may_fork,
        indirect_fork_types,
    })
}
