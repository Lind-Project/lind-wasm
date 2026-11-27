// Pointer-bearing cross-cage callback: copy-in failure probe, cage side.
//
// Paired with callback_grate_ptr_copy_in_fails.c, whose adapter requests
// an oversized copy-in on purpose. Expects the ordinary GRATE_ERR
// sentinel (not a trap, and not a successful-looking return value) and
// the callback itself to never run -- a checked copy must stop before
// invoking it, not invoke it against stale or uninitialized memory and
// let the mismatch surface only in the returned bytes.
//
// Compile:
//   lind-clang -s callback_cage_copy_in_fails.c -- -Wl,--export-table
#include <stdint.h>
#include <stdio.h>

#define LIND_V2_GRATE_ERR ((int32_t)(-0x1FFF0003))

static int ran = 0;

static void callback(int *value) {
    ran = 1;
    *value += 1;
    printf("[Cage|destbuf-ptr-callback-copy-in-fails] FAIL: callback invoked despite "
           "copy-in failure\n");
}

extern int32_t library_call_ptr_callback(void (*cb)(int *));

int main(void) {
    int32_t ret = library_call_ptr_callback(callback);
    if (ran) {
        return 1;
    }
    if (ret != LIND_V2_GRATE_ERR) {
        printf("[Cage|destbuf-ptr-callback-copy-in-fails] FAIL: expected rejection, got "
               "ret=%d\n",
               ret);
        return 1;
    }
    printf("[Cage|destbuf-ptr-callback-copy-in-fails] PASS: copy-in rejected, callback "
           "never ran\n");
    return 0;
}
