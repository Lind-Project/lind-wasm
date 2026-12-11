/*
 * C-side ABI and symbol probe for the LFI Rust integration tests.
 * The layout data comes from the configured LFI headers, and the symbol
 * references verify that the selected archive supplies the Linux API.
 */
#include <sys/types.h>
#include "lfi_linux.h"
#include "lfi_arch.h"
#include <stddef.h>

#define LAYOUT(type) sizeof(struct type), _Alignof(struct type)
#define FIELD(type, field) offsetof(struct type, field)

const size_t *
lind_lfi_abi(size_t *count)
{
    static const size_t layout[] = {
        LAYOUT(LFIOptions),
        FIELD(LFIOptions, pagesize), FIELD(LFIOptions, boxsize),
        FIELD(LFIOptions, verbose), FIELD(LFIOptions, stores_only),
        FIELD(LFIOptions, no_verify), FIELD(LFIOptions, allow_wx),
        FIELD(LFIOptions, no_aslr), FIELD(LFIOptions, no_init_sigaltstack),
        FIELD(LFIOptions, ctxreg_rtcalls),
        LAYOUT(LFILinuxOptions),
        FIELD(LFILinuxOptions, stacksize), FIELD(LFILinuxOptions, verbose),
        FIELD(LFILinuxOptions, perf), FIELD(LFILinuxOptions, exit_unknown_syscalls),
        FIELD(LFILinuxOptions, sys_passthrough), FIELD(LFILinuxOptions, debug),
        FIELD(LFILinuxOptions, brk_control), FIELD(LFILinuxOptions, brk_size),
        LAYOUT(LFIBoxInfo),
        FIELD(LFIBoxInfo, base), FIELD(LFIBoxInfo, size),
        FIELD(LFIBoxInfo, min), FIELD(LFIBoxInfo, max), FIELD(LFIBoxInfo, max_exec),
        LAYOUT(LFIMapInfo),
        FIELD(LFIMapInfo, prot), FIELD(LFIMapInfo, flags),
        FIELD(LFIMapInfo, fd), FIELD(LFIMapInfo, offset),
        LAYOUT(LFIInvokeInfo),
        FIELD(LFIInvokeInfo, ctx), FIELD(LFIInvokeInfo, targetfn),
        FIELD(LFIInvokeInfo, box), FIELD(LFIInvokeInfo, gs_base),
        LAYOUT(LFIRegs),
        FIELD(LFIRegs, host_sp), FIELD(LFIRegs, retaddr), FIELD(LFIRegs, pkey),
        FIELD(LFIRegs, rsp), FIELD(LFIRegs, rax), FIELD(LFIRegs, rcx),
        FIELD(LFIRegs, rdx), FIELD(LFIRegs, rbx), FIELD(LFIRegs, rbp),
        FIELD(LFIRegs, rsi), FIELD(LFIRegs, rdi), FIELD(LFIRegs, r8),
        FIELD(LFIRegs, r9), FIELD(LFIRegs, r10), FIELD(LFIRegs, r11),
        FIELD(LFIRegs, r12), FIELD(LFIRegs, r13), FIELD(LFIRegs, r14),
        FIELD(LFIRegs, r15), FIELD(LFIRegs, fcw), FIELD(LFIRegs, mxcsr),
        FIELD(LFIRegs, host_fcw), FIELD(LFIRegs, host_mxcsr),
        FIELD(LFIRegs, _pad), FIELD(LFIRegs, xmm),
    };
    *count = sizeof(layout) / sizeof(layout[0]);
    return layout;
}

size_t
lind_lfi_linux_symbols(void)
{
    /* Volatile reads keep real relocations to every API, including APIs that
       require a guest image and cannot be called by the smoke tests. */
    void (*volatile functions[])(void) = {
        (void (*)(void)) lfi_linux_new,
        (void (*)(void)) lfi_linux_lib_init,
        (void (*)(void)) lfi_linux_lib_engine,
        (void (*)(void)) lfi_linux_lib_free,
        (void (*)(void)) lfi_linux_free,
        (void (*)(void)) lfi_proc_new,
        (void (*)(void)) lfi_proc_box,
        (void (*)(void)) lfi_proc_load,
        (void (*)(void)) lfi_proc_load_fd,
        (void (*)(void)) lfi_proc_load_remap,
        (void (*)(void)) lfi_proc_load_file,
        (void (*)(void)) lfi_proc_sym,
        (void (*)(void)) lfi_proc_exited,
        (void (*)(void)) lfi_proc_free,
        (void (*)(void)) lfi_thread_new,
        (void (*)(void)) lfi_thread_run,
        (void (*)(void)) lfi_thread_free,
        (void (*)(void)) lfi_thread_ctxp,
        (void (*)(void)) lfi_linux_init_clone,
        (void (*)(void)) lfi_linux_detach_thread,
        (void (*)(void)) lfi_lib_malloc,
        (void (*)(void)) lfi_lib_realloc,
        (void (*)(void)) lfi_lib_calloc,
        (void (*)(void)) lfi_lib_free,
        (void (*)(void)) lfi_lib_setjmp,
    };
    size_t count = sizeof(functions) / sizeof(functions[0]);
    for (size_t i = 0; i < count; i++) {
        if (functions[i] == NULL)
            return 0;
    }
    return count;
}
