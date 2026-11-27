// Pointer-bearing cross-cage callback: IN + INOUT probe, cage side.
//
// The callback increments the int it is given through the pointer
// (`*value += 1`). The grate's own local value is 41 (see
// callback_grate_ptr.c); if this callback genuinely received 41 through
// a pointer valid in THIS cage's own address space, dereferenced it, and
// its write was genuinely copied back out to the grate, the grate's
// adapter returns 42 -- not 41 (which would mean the callback never ran
// or never saw real IN bytes) and not some other value (which would mean
// the callback ran against stale or foreign memory).
//
// `ran` is set only by this cage's OWN callback body: reaching it,
// combined with the real `library_call_ptr_callback` ret, rules out a
// silent fallback to the real (never-executed) stub library or an extra
// Store running a copy of this code -- a fallback would never touch this
// cage's own global.
//
// Compile:
//   lind-clang -s callback_cage_inout_ptr.c -- -Wl,--export-table
#include <stdint.h>
#include <stdio.h>

static int ran = 0;

static void callback(int *value) {
    ran = 1;
    *value += 1;
}

extern int32_t library_call_ptr_callback(void (*cb)(int *));

int main(void) {
    int32_t ret = library_call_ptr_callback(callback);
    if (!ran) {
        printf("[Cage|destbuf-ptr-callback] FAIL: callback never ran in this instance\n");
        return 1;
    }
    if (ret != 42) {
        printf("[Cage|destbuf-ptr-callback] FAIL: ret=%d, expected 42\n", ret);
        return 1;
    }
    printf("[Cage|destbuf-ptr-callback] PASS: IN byte seen and INOUT update returned, "
           "ret=%d\n",
           ret);
    return 0;
}
