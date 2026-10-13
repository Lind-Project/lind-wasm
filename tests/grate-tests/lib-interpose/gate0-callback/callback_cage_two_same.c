// Cross-cage function-pointer callback: proxy reuse + no-repeated-
// validation probe, cage side. Passes the SAME function pointer as BOTH
// parameters of `library_call_two`. The grate's adapter then calls
// through each parameter once (effectively invoking the one, shared
// proxy twice, with different arguments each time) -- this cage checks
// both calls actually ran, in order, proving the second one was not
// silently dropped or misrouted by the dedup.
//
// Compile:
//   lind-clang -s callback_cage_two_same.c -- -Wl,--export-table
#include <stdint.h>
#include <stdio.h>

static int call_count = 0;
static int last_value = 0;

static void callback(int value) {
    call_count++;
    last_value = value;
}

extern int32_t library_call_two(void (*cb1)(int), void (*cb2)(int));

int main(void) {
    int32_t ret = library_call_two(callback, callback);
    if (ret != 0) {
        printf("[Cage|gate0-callback-two-same] FAIL: unexpected rejection (ret=%d)\n", ret);
        return 1;
    }
    if (call_count != 2) {
        printf("[Cage|gate0-callback-two-same] FAIL: callback ran %d time(s), expected 2\n",
               call_count);
        return 1;
    }
    if (last_value != 43) {
        printf("[Cage|gate0-callback-two-same] FAIL: last_value=%d, expected 43 (second call)\n",
               last_value);
        return 1;
    }
    printf("[Cage|gate0-callback-two-same] PASS: shared proxy invoked twice, in order\n");
    return 0;
}
