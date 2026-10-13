// Cross-cage function-pointer callback: two-callback-parameter probe.
//
// `library_call_two` takes two function-pointer parameters, both declared
// as callbacks with the identical `(i32) -> ()` signature. Used for two
// separate scenarios, selected by which cage calls it (not by anything in
// this grate):
//
//   - both parameters receive the SAME function pointer: proves
//     GrateWorker::install_callback_proxies reuses the already-installed
//     proxy for the second parameter instead of installing a redundant
//     second one, and that invoking that one proxy twice (once per
//     parameter here) never repeats the resolve/ABI-validation work --
//     see callback_cage_two_same.c.
//   - the two parameters receive DIFFERENT function pointers under a
//     configured slot limit of 1 (LIND_CALLBACK_PROXY_SLOTS=1): proves
//     the checked maximum rejects the second, genuinely-distinct
//     endpoint cleanly -- see callback_cage_two_distinct.c.
//
// Compile:
//   lind-clang -s --compile-grate callback_grate_two.c \
//       -- -Wl,--export-table -Wl,--growable-table
#include <lind_syscall.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>
#include <stdint.h>

__attribute__((export_name("__lind_v2_adapter_library_call_two")))
int32_t __lind_v2_adapter_library_call_two(uint64_t source_cage, uint64_t grate_cage,
                                            int32_t cb1_idx, int32_t cb2_idx) {
    (void)source_cage;
    (void)grate_cage;
    void (*cb1)(int) = (void (*)(int))(uintptr_t)cb1_idx;
    void (*cb2)(int) = (void (*)(int))(uintptr_t)cb2_idx;
    cb1(42);
    cb2(43);
    return 0;
}

__attribute__((export_name("__lind_v2_manifest_version")))
int __lind_v2_manifest_version(void) {
    return 1;
}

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
    fprintf(stderr, "[gate0-callback-grate-two] FAIL: pass_fptr_to_wt reached\n");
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
            cageid, "env", "library_call_two", grateid,
            "__lind_v2_adapter_library_call_two",
            "1:ii:i:0@i@@D@0@same_thread_only,1@i@@D@0@same_thread_only");
        if (r != 0) {
            fprintf(stderr, "[gate0-callback-grate-two] register library_call_two failed: %d\n", r);
            __builtin_trap();
        }
        fprintf(stderr, "[gate0-callback-grate-two] registered 1/1 handlers\n");
        if (execv(argv[1], &argv[1]) == -1) {
            perror("execv");
            __builtin_trap();
        }
    }
    int status;
    while (wait(&status) > 0) {
    }
    int ce = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    fprintf(stderr, "[gate0-callback-grate-two] app exited %d\n", ce);
    return ce == 0 ? 0 : 1;
}
