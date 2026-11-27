// Pointer-bearing cross-cage callback: OUT copy-back probe, cage side.
//
// Unlike callback_cage_inout_ptr.c, this callback's write is unrelated to
// whatever IN value it was given -- it unconditionally sets the int to
// 1337, ignoring the grate's own local value of 41 entirely. The grate's
// adapter (callback_grate_ptr.c, shared with the INOUT fixture) is
// unchanged: it still copies its local value IN before the call and
// copies whatever ends up in the reserved storage back OUT afterward.
//
// This isolates the OUT copy-back path specifically: if the grate's
// "copy back out" step were broken -- echoing its own stale local buffer
// instead of genuinely reading back what this cage's callback wrote --
// the adapter would still return 41 (the value it sent IN, never
// overwritten by a real round trip), not 1337. Seeing 1337 is only
// possible if the grate's post-call copy genuinely read this cage's own
// memory after the callback ran.
//
// Compile:
//   lind-clang -s callback_cage_out_ptr.c -- -Wl,--export-table
#include <stdint.h>
#include <stdio.h>

static int ran = 0;

static void callback(int *value) {
    ran = 1;
    *value = 1337;
}

extern int32_t library_call_ptr_callback(void (*cb)(int *));

int main(void) {
    int32_t ret = library_call_ptr_callback(callback);
    if (!ran) {
        printf("[Cage|destbuf-ptr-callback-out] FAIL: callback never ran in this instance\n");
        return 1;
    }
    if (ret != 1337) {
        printf("[Cage|destbuf-ptr-callback-out] FAIL: ret=%d, expected 1337\n", ret);
        return 1;
    }
    printf("[Cage|destbuf-ptr-callback-out] PASS: OUT write copied back, ret=%d\n", ret);
    return 0;
}
