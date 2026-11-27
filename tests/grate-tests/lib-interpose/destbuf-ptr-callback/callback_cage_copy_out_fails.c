// Pointer-bearing cross-cage callback: copy-out failure probe, cage side.
//
// Paired with callback_grate_ptr_copy_out_fails.c, whose adapter runs the
// callback normally (so the IN/INOUT path must still work) but then
// requests an oversized copy-out on purpose. Expects the ordinary
// GRATE_ERR sentinel, not the grate's own stale local_value (41) -- a
// checked copy must report the failure, not quietly hand back a result
// that was never genuinely written back from the callback.
//
// Compile:
//   lind-clang -s callback_cage_copy_out_fails.c -- -Wl,--export-table
#include <stdint.h>
#include <stdio.h>

#define LIND_V2_GRATE_ERR ((int32_t)(-0x1FFF0003))

static int ran = 0;

static void callback(int *value) {
    ran = 1;
    *value += 1;
}

extern int32_t library_call_ptr_callback(void (*cb)(int *));

int main(void) {
    int32_t ret = library_call_ptr_callback(callback);
    if (!ran) {
        printf("[Cage|destbuf-ptr-callback-copy-out-fails] FAIL: callback never ran in "
               "this instance\n");
        return 1;
    }
    if (ret != LIND_V2_GRATE_ERR) {
        printf("[Cage|destbuf-ptr-callback-copy-out-fails] FAIL: expected rejection, got "
               "ret=%d\n",
               ret);
        return 1;
    }
    printf("[Cage|destbuf-ptr-callback-copy-out-fails] PASS: copy-out rejected instead of "
           "returning a stale value\n");
    return 0;
}
