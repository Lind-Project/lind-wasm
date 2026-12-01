// Pointer-bearing cross-cage callback: reverse-stub probe, grate side.
//
// Exercises the destination-buffer-allocation primitive
// (`reserve_destination_buffer`) end to end, for a callback whose own
// parameter is a pointer (`void (*)(int*)`) rather than a plain scalar --
// everything Gate 0-2 of the callback plan already built (typed
// destination proxies, re-entry) is reused completely unmodified: a
// pointer argument is still just an i32 at the wasm32-lowered level the
// proxy mechanism already understands, so install_callback_proxies needs
// no changes at all. The only new work is here, in hand-written reverse-
// marshalling code: before invoking the real callback, copy this grate's
// OWN local data into newly reserved storage inside the SOURCE cage (the
// one that owns the callback and will actually dereference the pointer),
// then copy any result back out once the callback returns.
//
// `local_value` starts at 41 regardless of which cage this is run
// against; the two cage fixtures in this directory differ only in what
// their own callback does with the pointer, which is what distinguishes
// an IN+INOUT transfer from an OUT-only one (see each cage fixture's own
// doc).
//
// The registration descriptor "1:i:i:0@i@@D@0@same_thread_only" is
// identical to Gate 0's own scalar callback descriptor -- a pointer
// argument is indistinguishable from a plain i32 scalar at this level;
// what makes it "pointer-bearing" is entirely in the shared adapter's own
// reserve/copy-in/copy-out logic, not in the registered contract.
//
// The adapter body itself lives in ptr_callback_adapter.h, shared with
// this directory's copy-in-fails/copy-out-fails probes, so that a
// regression in its checked-copy handling fails those probes too instead
// of only ever being exercised by this file's own two happy-path tests.
//
// Compile:
//   lind-clang -s --compile-grate callback_grate_ptr.c \
//       -- -Wl,--export-table -Wl,--growable-table
#include <lind_syscall.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>
#include <stdint.h>

#include "ptr_callback_adapter.h"

__attribute__((export_name("__lind_v2_adapter_library_call_ptr_callback")))
int32_t __lind_v2_adapter_library_call_ptr_callback(uint64_t source_cage, uint64_t grate_cage,
                                                     int32_t callback_tableidx) {
    return destbuf_ptr_callback_adapter(source_cage, grate_cage, callback_tableidx,
                                         sizeof(int), sizeof(int), 41);
}

__attribute__((export_name("__lind_v2_manifest_version")))
int __lind_v2_manifest_version(void) {
    return 1;
}

// --compile-grate unconditionally requires a pass_fptr_to_wt export even
// when the grate registers no V1 handler. Unreachable here.
int64_t pass_fptr_to_wt(uint64_t fn_ptr_uint, uint64_t cageid, uint64_t arg1,
                         uint64_t arg1cage, uint64_t arg2, uint64_t arg2cage,
                         uint64_t arg3, uint64_t arg3cage, uint64_t arg4,
                         uint64_t arg4cage, uint64_t arg5, uint64_t arg5cage,
                         uint64_t arg6, uint64_t arg6cage) {
    (void)fn_ptr_uint;
    (void)cageid;
    (void)arg1;
    (void)arg1cage;
    (void)arg2;
    (void)arg2cage;
    (void)arg3;
    (void)arg3cage;
    (void)arg4;
    (void)arg4cage;
    (void)arg5;
    (void)arg5cage;
    (void)arg6;
    (void)arg6cage;
    fprintf(stderr, "[gate-destbuf-ptr-callback-grate] FAIL: pass_fptr_to_wt reached\n");
    __builtin_trap();
}

int main(int argc, char *argv[]) {
    if (argc < 2) {
        fprintf(stderr, "Usage: %s <app> [args...]\n", argv[0]);
        __builtin_trap();
    }
    int grateid = getpid();
    pid_t pid = fork();
    if (pid < 0) {
        perror("fork");
        __builtin_trap();
    }
    if (pid == 0) {
        int cageid = getpid();
        int r = register_lib_handler_v2(
            cageid, "env", "library_call_ptr_callback", grateid,
            "__lind_v2_adapter_library_call_ptr_callback",
            "1:i:i:0@i@@D@0@same_thread_only");
        if (r != 0) {
            fprintf(stderr,
                    "[gate-destbuf-ptr-callback-grate] register library_call_ptr_callback "
                    "failed: %d\n",
                    r);
            __builtin_trap();
        }
        fprintf(stderr, "[gate-destbuf-ptr-callback-grate] registered 1/1 handlers\n");
        if (execv(argv[1], &argv[1]) == -1) {
            perror("execv");
            __builtin_trap();
        }
    }
    int status;
    while (wait(&status) > 0) {
    }
    int ce = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    fprintf(stderr, "[gate-destbuf-ptr-callback-grate] app exited %d\n", ce);
    return ce == 0 ? 0 : 1;
}
