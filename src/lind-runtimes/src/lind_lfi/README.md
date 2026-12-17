# LFI runtime

This runtime uses LFI core contexts to execute cages. Guest memory mappings are
managed by RawPOSIX and applied through the LFI runtime's memory hooks.
It requires a rebuilt LFI library providing `lfi_box_duplicate_state_into`,
`lfi_box_duplicate_mapping`, and `lfi_box_copyfm_checked`; an older
`liblfi-linux.a` will not link.
Core requests the sandbox reservation through `do_mmap` before `init_cage`
and initializes its vmmap from the reservation and guest address width.
LFI registers its existing guard regions through 3i `mmap` with `MAP_RUNTIME`
during `init_cage`; RawPOSIX records them as runtime-owned and guest mappings
cannot replace them. Core chooses the initial heap from the remaining free
address space.
The reservation is released by `terminate_cage`, including after a failed
image load.

## Limitations

### Signals

Deliverable signals are checked when a guest syscall returns. Notifications
wake interruptible Core waits, but do not interrupt other blocked host calls
or preempt guest code that makes no syscalls. A guest handler runs on the
interrupted stack below its red zone and returns through the guest's registered
SA_RESTORER, which must invoke `rt_sigreturn`. Lind restores a supervisor-owned
frame rather than exposing the full Linux signal-frame ABI. Invalid handler,
restorer, stack, or signal-return state terminates the cage with SIGSEGV.
As in Wasm, SA_SIGINFO and default stop/continue behavior are not
implemented; stop/continue delivery is logged. Fork, vfork, clone and clone3
return ENOSYS while a signal handler is active, because its saved supervisor
frame cannot yet be duplicated. Thread exit and exit-group from a handler are
supported; sibling threads terminate cooperatively at syscall boundaries.
Nonlocal jumps out of a handler do not discard its saved runtime frame and are
not supported.

### Cage duplication

Fork captures the calling guest thread at the syscall boundary; sibling threads
can continue running. Mapping changes are serialized with the Vmmap copy, but
concurrent guest or host writes can produce a torn snapshot. LFI eagerly copies
private mappings into a reserved, aligned 4-GiB address range; this can be
expensive and requires an available destination including guards.

LFI permits shared data mappings, but never executable shared mappings.
Its box duplication API preserves shared mappings, including `PROT_NONE`
mappings and mappings whose file descriptor has been closed. Private file
backing is not preserved, as with Wasm fork. The upstream snapshot reads every
private mapped page through a descriptor opened before chroot. A mapping
extending beyond its backing file causes duplication to fail rather than
delivering SIGBUS to the supervisor.

LFI context duplication captures a syscall-return continuation, not an
arbitrarily interrupted thread. Asynchronous fork is not supported.

After duplication, copied pointers can retain the parent's high bits while
the duplicated context uses the child's base. Syscall pointer translation uses
the low 32 bits for either representation; guest-visible mapping addresses
retain the original base.

Fork-style native `clone` with a replacement stack or `CLONE_SETTLS` is not
implemented. Exec remains unsupported, so a vfork child cannot yet exec.

### Fixed mapping replacement

LFI's fixed mapping replacement can discard the existing mapping before the
new mapping is successfully installed. LFI first removes the old mapping and
its metadata, then attempts the new host mapping and any required verification.
If that attempt fails, LFI removes the new metadata but does not restore the old
mapping or its contents. RawPOSIX would still record the old mapping because
the runtime reported an error.

For example, suppose a writable guest page contains data and a guest requests
`mmap` with `MAP_FIXED` over that page. If LFI removes the old page and the new
host mapping fails, the request returns an error, but the old data may already
be lost while RawPOSIX's vmmap still describes the old page.

The runtime permits fixed replacements, including the anonymous `PROT_NONE`
remaps used to release guest mappings. If a replacement fails, it reports an
error and logs a warning that the old mapping may have been lost. Preserving
the old mapping on failure requires a change to LFI's replacement behavior.
