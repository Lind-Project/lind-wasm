// Cross-cage function-pointer callback: non-void callback result probe.
//
// Every other fixture in this directory declares its callback as
// `(i32) -> ()`; this one declares it `(i32) -> i32` instead, so the
// callback-proxy mechanism's result-forwarding path (empty `results` in
// every other fixture's proxy invocation) is actually exercised: the
// proxy must forward the real callback's return value back through the
// grate adapter's own return value, not just invoke it for effect.
//
// The registration descriptor "1:i:i:0@i@i@D@0@same_thread_only" marks
// parameter 0 as a callback whose own signature takes one i32 and
// RETURNS one i32 ("i@i", instead of the void-returning "i@" used
// elsewhere), during_call-scoped, non-nullable, same-thread reentry.
//
// Compile:
//   lind-clang -s --compile-grate callback_grate_scalar_result.c \
//       -- -Wl,--export-table -Wl,--growable-table
#include <lind_syscall.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>
#include <stdint.h>

__attribute__((export_name("__lind_v2_adapter_library_call_scalar_result")))
int32_t __lind_v2_adapter_library_call_scalar_result(uint64_t source_cage, uint64_t grate_cage,
                                                      int32_t callback_tableidx) {
    (void)source_cage;
    (void)grate_cage;
    int32_t (*callback)(int32_t) = (int32_t(*)(int32_t))(uintptr_t)callback_tableidx;
    return callback(42);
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
    fprintf(stderr, "[gate0-callback-grate-scalar-result] FAIL: pass_fptr_to_wt reached\n");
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
            cageid, "env", "library_call_scalar_result", grateid,
            "__lind_v2_adapter_library_call_scalar_result",
            "1:i:i:0@i@i@D@0@same_thread_only");
        if (r != 0) {
            fprintf(stderr,
                    "[gate0-callback-grate-scalar-result] register library_call_scalar_result "
                    "failed: %d\n",
                    r);
            __builtin_trap();
        }
        fprintf(stderr, "[gate0-callback-grate-scalar-result] registered 1/1 handlers\n");
        if (execv(argv[1], &argv[1]) == -1) {
            perror("execv");
            __builtin_trap();
        }
    }
    int status;
    while (wait(&status) > 0) {
    }
    int ce = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    fprintf(stderr, "[gate0-callback-grate-scalar-result] app exited %d\n", ce);
    return ce == 0 ? 0 : 1;
}
