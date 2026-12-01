// Pointer-bearing cross-cage callback: copy-out failure probe, grate side.
//
// Calls the exact same shared adapter as callback_grate_ptr.c
// (ptr_callback_adapter.h), but with a deliberately oversized copy-out
// length, so copy_data_between_cages rejects it after the callback has
// already run. Sharing the adapter body (rather than a second
// hand-copied implementation) means this probe exercises the production
// adapter's real checked-copy logic, not a duplicate of it: a regression
// that drops the copy-out check fails this test too, by returning the
// adapter's own stale local_value as if it were the callback's real
// result instead of reporting GRATE_ERR.
//
// Compile:
//   lind-clang -s --compile-grate callback_grate_ptr_copy_out_fails.c \
//       -- -Wl,--export-table -Wl,--growable-table
#include <lind_syscall.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>
#include <stdint.h>

#include "ptr_callback_adapter.h"

// Deliberately exceeds both the cage's reserved destination block and the
// grate's own 4-byte local_value, so the destination-range check inside
// copy_data_between_cages rejects it.
#define BOGUS_COPY_LEN (1u << 30)

__attribute__((export_name("__lind_v2_adapter_library_call_ptr_callback")))
int32_t __lind_v2_adapter_library_call_ptr_callback(uint64_t source_cage, uint64_t grate_cage,
                                                     int32_t callback_tableidx) {
    return destbuf_ptr_callback_adapter(source_cage, grate_cage, callback_tableidx,
                                         sizeof(int), BOGUS_COPY_LEN, 41);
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
            "[gate-destbuf-ptr-callback-copy-out-fails-grate] FAIL: pass_fptr_to_wt reached\n");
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
                    "[gate-destbuf-ptr-callback-copy-out-fails-grate] "
                    "register library_call_ptr_callback failed: %d\n",
                    r);
            __builtin_trap();
        }
        fprintf(stderr,
                "[gate-destbuf-ptr-callback-copy-out-fails-grate] registered 1/1 handlers\n");
        if (execv(argv[1], &argv[1]) == -1) {
            perror("execv");
            __builtin_trap();
        }
    }
    int status;
    while (wait(&status) > 0) {
    }
    int ce = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    fprintf(stderr, "[gate-destbuf-ptr-callback-copy-out-fails-grate] app exited %d\n", ce);
    return ce == 0 ? 0 : 1;
}
