# Position-Oblivious Wasm Codegen for `fork` (DeCl-style)

Status: experimental, branch `DeCl-exp`.

## Goal

Implement `fork` for lind cages **without Asyncify and without patching
pointers**. The child should be created by:

1. copying the cage's state (linear memory, and the wasm part of the native stack)
   to a new location, and
2. setting a handful of *reserved registers* (stack pointer, frame pointer, the
   pinned `vmctx` register) to the child's values before resuming.

Nothing that's been copied is ever scanned or rewritten. This is the property
DeCl calls *position-oblivious code* (POC): the program's state contains no
absolute addresses, only offsets, so the state can be moved anywhere.

Reference: Yedidia, Ramseyer, Mazières, *Deterministic Client: Enforcing
Determinism on Untrusted Machine Code*, OSDI '25, §5.2.

## How DeCl does it (in LFI)

* All sandbox state (code, data, heap, stack) lives in one 4 GiB slot.
* Absolute addresses live only in reserved registers (`x21`/base, `sp`, `x30`,
  `x18`), and those are only ever *read* through their low 32 bits
  (`mov w22, w30`, `mov w0, wsp`). PC-relative address computations zero the
  top 32 bits right away.
* On x86-64, `call` is rewritten to `lea`+`push`+`jmp` so the pushed return
  address is an offset, not an absolute address.
* The runtime never returns an absolute address to the sandbox.
* Result: `fork` = copy the slot, then set the reserved registers to the new
  base. Overhead is about 1% over LFI (SPEC 2017: 9% vs 8%).

## Mapping to Cranelift/Wasmtime

Wasm guest *values* are already position-oblivious: the guest only ever sees
linear-memory offsets and table/function indices. The absolute addresses
are in the native state of the machine code Cranelift generates:

| Absolute value                     | Where it lives today                                        | POC treatment |
|------------------------------------|-------------------------------------------------------------|---------------|
| Return addresses                   | stack                                                       | **Unchanged**: parent and child share one `Module` code mapping, so code addresses are the same in both. |
| `vmctx`                            | function param; kept in callee-saved regs / spill slots     | **Pinned register** (`r15` / `x21`). Never stored to memory by wasm code. |
| `vmctx`-derived pointers (heap base, table base, `VMStoreContext*`, import `vmctx`/func ptrs, global ptrs) | `readonly`+`can_move` loads (`func_environ.rs`), so GVN/LICM cache them across calls | Rooted at `get_pinned_reg`, which has side effects and so is never GVN'd or hoisted; every use reloads it. **Invariant: never live across a call.** |
| Frame-pointer chain (saved `rbp`)  | each frame                                                  | Self-relative encoding (`saved = caller_fp - my_fp`): the prologue does `sub %rbp,(%rbp)`, the epilogue `lea -8(%rsp,%rbp),%rbp`; `wasmtime_unwinder::decode_fp_link` decodes it. |
| `rsp`, `rbp`                       | registers                                                   | Reserved registers, set when the child resumes (as DeCl does with `sp`). |
| Stack-slot addresses (`stack_addr`) | rare in wasm code; trampolines                            | Invariant: never live across a call (checked). |
| Exception-table `Context`          | each `try_call` frame stores `caller_vmctx` in a stack slot (`func_environ.rs:2232`, read by `runtime/vm/throw.rs`) | Constant 0; `throw.rs` resolves it by PC to the store's (unique) instance of that module, and passes it to the handler in payload 2. |
| Callee-saved registers across host calls | the host (SysV) preserves `rbx`, `r12`–`r14` for wasm | Calls that can reach the host clobber every register (`try_call` with an empty exception table against a Tail-CC callee), so wasm keeps nothing in registers across them. |
| Host entry/exit frames             | same native stack as wasm                                   | Not copied: the child rebuilds the entry frame (same `entry_fp - entry_sp`); the exit trampoline + host frames are skipped. |

### Why the invariant is enough

`fork` is only ever reached from a call (the fork import). When it is
called, every wasm frame on the stack is stopped at a call site. If no
absolute pointer is live across any call, then:

* spill slots hold only wasm values (position-oblivious), and
* callee-saved save areas hold only wasm values, or *dead* pointers that are
  restored but never used.

So the wasm part of the stack is position-oblivious, except for the
frame-pointer links and the exception contexts, which are both made
position-independent as above.

### Assumption: no host frames between wasm frames

When `fork` is called, the native stack must look like this:

```
[host entry: Func::call -> array-to-wasm trampoline]   bottom: rebuilt for the child
[wasm frames ... caller of the fork import]            one unbroken run: copied verbatim
[wasm-to-host trampoline -> lind fork import]          top: the child skips it and "returns 0"
```

So `fork` from inside a signal handler is not supported, because lind's
`signal_callback` is entered from the host. The check is exact and cheap:
exactly one `CallThreadState` activation (`prev` is null). If there are more,
`fork` fails (the import returns an error).

LFI doesn't need this assumption. Its runtime runs on a separate stack, so
sandbox stacks never contain host frames. A separate per-cage wasm stack
would give us the same structure (future work).

### Scope limits for v1

* x86-64 first; aarch64 should work the same way (`x21` pinned; PAC already
  uses a zero modifier for the `tail` calling convention, see
  `aarch64/abi.rs:1293`).
* Static (single-instance) cages only. Cross-instance wasm-to-wasm calls
  (dylink) would leave the caller's pinned `vmctx` wrong after the call returns.
* Wasm frames must not hold `funcref` values live across calls
  (`VMFuncRef*` is absolute).

## Implementation

### Codegen (`Config::lind_fork_safe`, x86-64)

* Cranelift setting `lind_vmctx_in_pinned_reg`: the legalizer expands the
  `vmctx` global value to `get_pinned_reg` instead of the vmctx parameter.
  Every wasm function starts with `set_pinned_reg(vmctx_param)`; direct and
  indirect calls take `caller_vmctx` from the pinned register.
* The array-to-wasm trampoline saves the host's pinned register and
  restores it on both the normal and the exceptional return path. The host
  ABI treats `r15` as callee-saved, but pinned-mode Cranelift code doesn't.
* Cranelift setting `lind_self_relative_fp`: self-relative FP links (above).
  The DWARF CFI follows suit: right after `sub %rbp,(%rbp)` the prologue
  emits `UnwindInst::LindSelfRelativeFp`, which becomes
  `DW_CFA_val_expression(rbp, CFA-16 + [CFA-16])`. Native unwinders (Rust
  panic backtraces, gdb, perf) can then walk through wasm frames.
* Calls to imports (and indirect calls / `call_ref` when the module imports
  tables or escaping functions) are emitted as `try_call` with an empty
  exception table, which clobbers every register.
* Exceptions: exception-table contexts are 0; the runtime passes the
  handler frame's `vmctx` in payload 2, and each handler landing block runs
  `set_pinned_reg(payload2)`.
* **POC checker** (`cranelift/codegen/src/lind_poc_check.rs`, a DeCl-style
  verifier at the IR level): after optimization, compute liveness and reject
  (compile error) any pointer derived from `vmctx` or the stack that is live
  across a call. `LIND_POC_DUMP=<dir>` dumps offending functions (path inside
  lindfs). The whole static libc + test programs pass it.

### Runtime fork (`runtime/lind_poc.rs`, `lind-multi-process` `fork_call`)

1. In the `fork` import, `Caller::lind_poc_capture_fork_stack` checks for a
   single activation and copies `[S, entry_sp)`, where `S` is the import
   caller's SP at the call (`last_wasm_exit_trampoline_fp + 16`) and
   `entry_sp` is `last_wasm_entry_sp`. It records offsets (from `S`) of the
   caller's FP and the post-return SP. The post-return SP is `S` plus the
   callee-popped stack-argument size: Tail-CC callees `ret N`, and the caller
   then runs `sub $N,%rsp`, which the capture decodes at the return address.
   It also records `entry_fp - entry_sp`.
2. The child thread is set up as before (new `Store`, instance of the same
   module, memory and globals copied, under the barrier). The parent then
   returns `child_cageid` from the import, with no unwind and no rewind.
3. The child calls `lind_poc_resume_forked`, which enters
   `lind_poc_resume_trampoline` (assembly) under
   `invoke_wasm_and_catch_traps`. It builds an entry frame with the
   parent's `entry_fp - entry_sp`, registers it as the activation's entry
   (`last_wasm_entry_fp/sp/trap_handler`), keeps the host's callee-saved
   registers in a heap context, copies the image right below `entry_sp`, sets
   only `rsp`, `rbp`, `r15 = child vmctx` and `rax = 0`, and jumps to the
   return address.
4. A child's `_start` never returns: it ends in `exit`.

### `exit` without Asyncify

`exit_call` installs the usual teardown callback (`lind_thread_exit`,
`cage_finalize`, `rm_vmctx_thread`, `lind_manager.decrement`) as
`on_called`, and sets a store flag. When the `make-syscall` /
`epoch_callback` import returns, it sees the flag and returns the
`LindPocUnwind` error. Wasmtime unwinds the activation to its entry
(`Func::call` for the main cage, the resume trampoline's landing pad for a
forked child), runs the callback, and reports success with the exit code.
An `exit` inside a nested activation (a signal handler entered from the host)
keeps unwinding: a nested `Func::call` and `signal_handler` pass
`LindPocUnwind` through, so only the outermost activation runs the callback.

### Pipeline

`lind_compile -s --poc` (or `LIND_POC=1`) runs `lind-wasm-opt --static
--without-asyncify`. `lind-boot` treats a module with no
`asyncify_start_unwind` export as fork-safe, both when precompiling and when
running. `--lind-fork-safe` forces fork-safe mode.

## Status / not yet supported in POC mode

Fork and exit work. Still Asyncify-only: `pthread_create`, `execve`, signal
delivery that needs unwinding, asyncify-setjmp, dylink, grates; aarch64.

