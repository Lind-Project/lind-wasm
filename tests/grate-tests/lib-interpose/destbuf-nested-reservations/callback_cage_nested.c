// Destination-buffer-allocation Stage 3: proves that two independent
// requester grates reserving into THIS cage's destination arena never
// alias each other's bytes, both when their reservations are fully
// sequential and when the second is made while the first is still open
// (nested).
//
// Each callback records the address it was given so this cage -- which
// owns that memory, since it IS the reservation's destination -- can read
// it back directly afterward, the same way any of its own local variables
// would be read.
#include <stdint.h>
#include <stdio.h>

static uint32_t g_r1_addr;
static uint32_t g_r2_addr;

extern int32_t library_call_ptr_callback(void (*cb)(int *));
extern int32_t library_call_ptr_callback_second(void (*cb)(int *));

// Plain requester: no nested call, used for the sequential phase.
static void callback1_sequential(int *value) {
    g_r1_addr = (uint32_t)(uintptr_t)value;
    *value += 1;
}

static void callback2(int *value) {
    g_r2_addr = (uint32_t)(uintptr_t)value;
    *value += 1;
}

// Nested requester: makes the second reservation from inside its own
// body, before its own copy-back, so the second reservation's write lands
// while the first reservation's bytes are still "in flight" (copied in,
// not yet copied back out). Re-reading its own byte immediately
// afterward, before writing it, is what actually catches an aliasing bug:
// if the second reservation overlapped the first, this read would observe
// 77 or 78 instead of the 41 the first reservation's own copy-in put
// there, even though the eventual copy-back would overwrite the evidence
// a moment later.
static void callback1_nested(int *value) {
    g_r1_addr = (uint32_t)(uintptr_t)value;
    int32_t pre = *value;

    int32_t inner_ret = library_call_ptr_callback_second(callback2);
    if (inner_ret != 78) {
        fprintf(stderr,
                "[Cage|destbuf-nested-reservations] FAIL: nested call returned %d, "
                "expected 78\n",
                inner_ret);
        __builtin_trap();
    }

    int32_t post = *value;
    if (post != pre) {
        fprintf(stderr,
                "[Cage|destbuf-nested-reservations] FAIL: outer reservation's byte "
                "changed from %d to %d during the nested reservation\n",
                pre, post);
        __builtin_trap();
    }

    *value = pre + 1;
}

int main(void) {
    // Phase 1: sequential. The first reservation fully completes
    // (including copy-back) before the second is made.
    int32_t r1 = library_call_ptr_callback(callback1_sequential);
    if (r1 != 42) {
        fprintf(stderr, "[Cage|destbuf-nested-reservations] FAIL: sequential r1 = %d\n", r1);
        return 1;
    }
    int32_t r2 = library_call_ptr_callback_second(callback2);
    if (r2 != 78) {
        fprintf(stderr, "[Cage|destbuf-nested-reservations] FAIL: sequential r2 = %d\n", r2);
        return 1;
    }
    // Re-read the first reservation's own memory directly: this cage IS
    // its destination, so the address is valid here the same as any other
    // local pointer. A second reservation that aliased the first would
    // have overwritten this by now.
    int32_t observed_r1 = *(int32_t *)(uintptr_t)g_r1_addr;
    if (observed_r1 != 42) {
        fprintf(stderr,
                "[Cage|destbuf-nested-reservations] FAIL: sequential phase, r1's "
                "reservation reads back %d, expected 42 (second reservation aliased it)\n",
                observed_r1);
        return 1;
    }

    // Phase 2: nested. callback1_nested's own body makes the second
    // reservation before returning, overlapping the first.
    int32_t r3 = library_call_ptr_callback(callback1_nested);
    if (r3 != 42) {
        fprintf(stderr, "[Cage|destbuf-nested-reservations] FAIL: nested r3 = %d\n", r3);
        return 1;
    }
    int32_t observed_r1_after_nesting = *(int32_t *)(uintptr_t)g_r1_addr;
    if (observed_r1_after_nesting != 42) {
        fprintf(stderr,
                "[Cage|destbuf-nested-reservations] FAIL: nested phase, r1's reservation "
                "reads back %d, expected 42\n",
                observed_r1_after_nesting);
        return 1;
    }

    printf("[Cage|destbuf-nested-reservations] PASS: sequential and nested reservations "
           "stayed disjoint\n");
    return 0;
}
