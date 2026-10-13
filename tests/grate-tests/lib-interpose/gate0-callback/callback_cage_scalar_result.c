// Cross-cage function-pointer callback: non-void callback result probe,
// cage side. The callback returns `value + 1`; the grate's adapter
// returns that value directly as `library_call_scalar_result`'s own
// result. A correct implementation forwards the real `43` back through
// the proxy; a proxy that only forwarded void results (or silently
// dropped the real return value) would surface as an unexpected ret.
//
// Compile:
//   lind-clang -s callback_cage_scalar_result.c -- -Wl,--export-table
#include <stdint.h>
#include <stdio.h>

static int32_t callback(int32_t value) {
    return value + 1;
}

extern int32_t library_call_scalar_result(int32_t (*cb)(int32_t));

int main(void) {
    int32_t ret = library_call_scalar_result(callback);
    if (ret != 43) {
        printf("[Cage|gate0-callback-scalar-result] FAIL: ret=%d, expected 43\n", ret);
        return 1;
    }
    printf("[Cage|gate0-callback-scalar-result] PASS: callback result forwarded, ret=%d\n", ret);
    return 0;
}
