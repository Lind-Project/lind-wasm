// Destination-buffer-allocation Stage 3: a SECOND, independent requester
// grate for the nested/sequential-reservation test, registering
// `library_call_ptr_callback_second` (local_value 77) against the same
// destination cage `destbuf-ptr-callback/callback_grate_ptr.c` (local_value
// 41, registered as `library_call_ptr_callback`) already targets.
//
// Kept as its OWN grate process (its own cage id), deliberately not
// combined with the first requester's registration inside one grate: the
// nested-reservation test calls this handler from INSIDE the first
// requester's still-executing callback, and dispatching that nested call
// into a SECOND process with its own backup-VMContext slot, rather than
// back into the first requester's own grate instance, avoids relying on
// same-grate re-entrancy -- a separate, narrower mechanism than the
// cross-grate nesting this plan's callback transport already supports
// (see the callback plan's Gate 3 A-to-B-to-C forwarding tests).
//
// Shares the exact checked-copy adapter body
// (`destbuf-ptr-callback/ptr_callback_adapter.h`) the first requester
// uses, varying only `local_value`.
//
// Compile:
//   lind-clang -s --compile-grate callback_grate_ptr_second.c \
//       -- -Wl,--export-table -Wl,--growable-table -I..
#include <lind_syscall.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>
#include <stdint.h>

#include "destbuf-ptr-callback/ptr_callback_adapter.h"

__attribute__((export_name("__lind_v2_adapter_library_call_ptr_callback_second")))
int32_t __lind_v2_adapter_library_call_ptr_callback_second(uint64_t source_cage,
                                                             uint64_t grate_cage,
                                                             int32_t callback_tableidx) {
    return destbuf_ptr_callback_adapter(source_cage, grate_cage, callback_tableidx,
                                         sizeof(int), sizeof(int), 77);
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
    fprintf(stderr,
            "[gate-destbuf-nested-reservations-second-grate] FAIL: pass_fptr_to_wt reached\n");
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
            cageid, "env", "library_call_ptr_callback_second", grateid,
            "__lind_v2_adapter_library_call_ptr_callback_second",
            "1:i:i:0@i@@D@0@same_thread_only");
        if (r != 0) {
            fprintf(stderr,
                    "[gate-destbuf-nested-reservations-second-grate] register failed: %d\n", r);
            __builtin_trap();
        }
        fprintf(stderr,
                "[gate-destbuf-nested-reservations-second-grate] registered 1/1 handlers\n");
        if (execv(argv[1], &argv[1]) == -1) {
            perror("execv");
            __builtin_trap();
        }
    }
    int status;
    while (wait(&status) > 0) {
    }
    int ce = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    fprintf(stderr, "[gate-destbuf-nested-reservations-second-grate] app exited %d\n", ce);
    return ce == 0 ? 0 : 1;
}
