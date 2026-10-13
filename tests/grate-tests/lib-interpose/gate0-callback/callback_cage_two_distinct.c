// Cross-cage function-pointer callback: checked-maximum probe, cage
// side. Passes two GENUINELY DIFFERENT function pointers as the two
// parameters of `library_call_two` -- not deduplicable the way
// callback_cage_two_same.c's identical pair is. Run with
// LIND_CALLBACK_PROXY_SLOTS=1, the first parameter consumes the only
// configured slot and the second must be rejected as exhausted, not
// silently given a slot beyond the configured limit.
//
// Compile:
//   lind-clang -s callback_cage_two_distinct.c -- -Wl,--export-table
#include <stdint.h>
#include <stdio.h>

#define LIND_V2_GRATE_ERR ((int32_t)(-0x1FFF0003))

static void callback_a(int value) {
    (void)value;
}

static void callback_b(int value) {
    (void)value;
}

extern int32_t library_call_two(void (*cb1)(int), void (*cb2)(int));

int main(void) {
    int32_t ret = library_call_two(callback_a, callback_b);
    if (ret != LIND_V2_GRATE_ERR) {
        printf("[Cage|gate0-callback-two-distinct] FAIL: expected rejection under the "
               "configured slot limit, got ret=%d\n",
               ret);
        return 1;
    }
    printf("[Cage|gate0-callback-two-distinct] PASS: second distinct callback rejected (slot limit)\n");
    return 0;
}
