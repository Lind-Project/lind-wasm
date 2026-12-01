// Destination-buffer-allocation Stage 4: lifecycle behavior of a
// destination cage's own arena across repeated use, a trapping callback,
// fork, and exec. Reuses destbuf-ptr-callback/callback_grate_ptr.c (G1,
// pointer-bearing) and gate0-callback/callback_grate_scalar_result.c (G2,
// scalar-only) unmodified as the two requester grates chained ahead of
// this cage; each fixed-size reservation G1 makes is exactly
// sizeof(int) bytes, so a mode that needs to distinguish a fresh arena
// from a stale one sizes LIND_DESTINATION_ARENA_CAPACITY (set per mode by
// run_tests.sh) against a known number of sizeof(int)-sized calls rather
// than requesting an arbitrary size directly.
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#define TAG "[Cage|destbuf-lifecycle]"

// Mirrors threei_const::GRATE_ERR -- see
// destbuf-ptr-callback/ptr_callback_adapter.h's own copy of this sentinel.
#define LIND_V2_GRATE_ERR ((int32_t)(-0x1FFF0003))

extern int32_t library_call_ptr_callback(void (*cb)(int *));
extern int32_t library_call_scalar_result(int32_t (*cb)(int32_t));

// ---------------------------------------------------------------------------
// repeated: many sequential reservations stay monotonic and disjoint.
// run_tests.sh sizes LIND_DESTINATION_ARENA_CAPACITY to exactly
// REPEATED_ROUNDS sizeof(int32_t) slots, so a round beyond that is a
// decisive exhaustion
// check, not just an unbounded allocator that happens not to collide.
// ---------------------------------------------------------------------------

#define REPEATED_ROUNDS 5
static uint32_t g_repeated_addr[REPEATED_ROUNDS];
static int g_repeated_round;

static void repeated_cb(int *value) {
    g_repeated_addr[g_repeated_round] = (uint32_t)(uintptr_t)value;
    *value = 1000 + g_repeated_round;
}

static int run_repeated(void) {
    for (int i = 0; i < REPEATED_ROUNDS; i++) {
        g_repeated_round = i;
        int32_t ret = library_call_ptr_callback(repeated_cb);
        if (ret != 1000 + i) {
            fprintf(stderr, TAG " FAIL: repeated round %d returned %d, expected %d\n",
                    i, ret, 1000 + i);
            return 1;
        }
        // "Predictable monotonic consumption" (section 9) means each
        // address advances by EXACTLY one sizeof(int32_t) slot -- not just
        // any increase, which would also accept extra, unaccounted-for
        // padding or consumption between rounds.
        if (i > 0 && g_repeated_addr[i] != g_repeated_addr[i - 1] + sizeof(int32_t)) {
            fprintf(stderr,
                    TAG " FAIL: round %d's address %u is not exactly round %d's %u "
                    "plus %zu bytes\n",
                    i, g_repeated_addr[i], i - 1, g_repeated_addr[i - 1], sizeof(int32_t));
            return 1;
        }
        // Every earlier round's byte must still read back correctly: a
        // non-monotonic or colliding allocator would show up here as an
        // earlier round's value changing once a later round reserves.
        for (int j = 0; j <= i; j++) {
            int32_t observed = *(int32_t *)(uintptr_t)g_repeated_addr[j];
            if (observed != 1000 + j) {
                fprintf(stderr,
                        TAG " FAIL: after round %d, round %d's byte reads %d, expected %d\n",
                        i, j, observed, 1000 + j);
                return 1;
            }
        }
    }
    // REPEATED_ROUNDS slots exactly fill the configured capacity; one more
    // must be rejected, proving the cursor and capacity are both the real
    // ones in force, not an unbounded or mismatched arena.
    int32_t overflow = library_call_ptr_callback(repeated_cb);
    if (overflow != LIND_V2_GRATE_ERR) {
        fprintf(stderr,
                TAG " FAIL: repeated: round %d (beyond configured capacity) returned %d, "
                "expected GRATE_ERR\n",
                REPEATED_ROUNDS, overflow);
        return 1;
    }
    printf(TAG " PASS: repeated\n");
    return 0;
}

// ---------------------------------------------------------------------------
// scalar: a scalar-only callback never creates or consumes the arena.
// ---------------------------------------------------------------------------

static int32_t scalar_cb(int32_t v) {
    return v + 1;
}

static void scalar_followup_cb(int *value) {
    *value += 1;
}

static int run_scalar(void) {
    // run_tests.sh sizes LIND_DESTINATION_ARENA_CAPACITY to exactly one
    // sizeof(int32_t) reservation (4 bytes): even the SMALLEST possible
    // leak -- one placeholder byte from a single scalar call, aligned up
    // to 4 before the real reservation below adds its own 4 -- already
    // exceeds that capacity. A looser capacity would let a small
    // per-call leak hide under 10 rounds without ever being caught.
    for (int i = 0; i < 10; i++) {
        int32_t ret = library_call_scalar_result(scalar_cb);
        if (ret != 43) {
            fprintf(stderr, TAG " FAIL: scalar round %d returned %d, expected 43\n", i, ret);
            return 1;
        }
    }
    int32_t ret = library_call_ptr_callback(scalar_followup_cb);
    if (ret != 42) {
        fprintf(stderr,
                TAG " FAIL: scalar: real reservation after 10 scalar-only calls "
                "returned %d, expected 42 (a scalar call must not have consumed "
                "the arena's small configured capacity)\n",
                ret);
        return 1;
    }
    printf(TAG " PASS: scalar\n");
    return 0;
}

// ---------------------------------------------------------------------------
// trap: a callback that traps must not corrupt an earlier successful
// reservation's bytes, and a later call must still succeed afterward.
// run_tests.sh sizes LIND_DESTINATION_ARENA_CAPACITY to exactly three
// sizeof(int32_t) slots (before, the trapping call itself, after): a
// fourth reservation failing afterward proves the trapping call's own
// reservation was never rolled back (section 8: "monotonic allocation...
// Reservations are never reclaimed, including after successful callbacks
// or traps") -- without that check, a bug that incorrectly released the
// trapped call's slot would be invisible to this test.
// ---------------------------------------------------------------------------

static uint32_t g_trap_addr_before, g_trap_addr_after;

static void trap_before_cb(int *value) {
    g_trap_addr_before = (uint32_t)(uintptr_t)value;
    *value = 7001;
}

// Set immediately before trapping, and checked after the call returns:
// without this, a REJECTION that never reaches the callback at all (e.g.
// an exhausted reservation) would satisfy the same "returned GRATE_ERR"
// assertion as an actual trap, without ever proving the callback ran.
static volatile int g_trap_cb_ran;

static void trap_cb(int *value) {
    (void)value;
    g_trap_cb_ran = 1;
    __builtin_trap();
}

static void trap_after_cb(int *value) {
    g_trap_addr_after = (uint32_t)(uintptr_t)value;
    *value = 7002;
}

static int run_trap(void) {
    int32_t before = library_call_ptr_callback(trap_before_cb);
    if (before != 7001) {
        fprintf(stderr, TAG " FAIL: trap: before-call returned %d, expected 7001\n", before);
        return 1;
    }

    g_trap_cb_ran = 0;
    int32_t trapped = library_call_ptr_callback(trap_cb);
    if (trapped != LIND_V2_GRATE_ERR) {
        fprintf(stderr, TAG " FAIL: trap: trapping call returned %d, expected GRATE_ERR\n",
                trapped);
        return 1;
    }
    if (!g_trap_cb_ran) {
        fprintf(stderr,
                TAG " FAIL: trap: GRATE_ERR returned without the trapping callback ever "
                "running -- a rejection before the call, not an actual trap\n");
        return 1;
    }

    int32_t before_byte = *(int32_t *)(uintptr_t)g_trap_addr_before;
    if (before_byte != 7001) {
        fprintf(stderr,
                TAG " FAIL: trap: before-call's byte reads %d right after the trap, "
                "expected 7001\n",
                before_byte);
        return 1;
    }

    int32_t after = library_call_ptr_callback(trap_after_cb);
    if (after != 7002) {
        fprintf(stderr, TAG " FAIL: trap: after-call returned %d, expected 7002\n", after);
        return 1;
    }

    before_byte = *(int32_t *)(uintptr_t)g_trap_addr_before;
    if (before_byte != 7001) {
        fprintf(stderr,
                TAG " FAIL: trap: before-call's byte reads %d after a later successful "
                "call, expected 7001\n",
                before_byte);
        return 1;
    }
    if (g_trap_addr_after == g_trap_addr_before) {
        fprintf(stderr, TAG " FAIL: trap: after-call reused the before-call's address\n");
        return 1;
    }

    int32_t overflow = library_call_ptr_callback(trap_after_cb);
    if (overflow != LIND_V2_GRATE_ERR) {
        fprintf(stderr,
                TAG " FAIL: trap: a fourth reservation (beyond configured capacity) "
                "returned %d, expected GRATE_ERR -- the trapping call's own reservation "
                "was not counted against capacity\n",
                overflow);
        return 1;
    }

    printf(TAG " PASS: trap\n");
    return 0;
}

// fork: see destbuf-lifecycle/fork_probe.c, a dedicated statically-compiled
// probe. It needs reserve_destination_buffer resolved directly (self-
// targeting), which -- like register_lib_handler -- only works from a
// STATIC build; this cage is compiled dynamically for library_call_ptr_
// callback's ordinary import, so it cannot exercise that path itself.

// ---------------------------------------------------------------------------
// exec: the old image's arena record must not survive into the new image.
// run_tests.sh sizes LIND_DESTINATION_ARENA_CAPACITY so that the pre-exec
// reservation plus the FIRST post-exec reservation would already exhaust a
// stale, carried-over record; the second post-exec reservation only fits
// against a fresh, post-exec arena.
// ---------------------------------------------------------------------------

static void exec_pre_cb(int *value) {
    *value = 9001;
}

static int run_exec(void) {
    int32_t ret = library_call_ptr_callback(exec_pre_cb);
    if (ret != 9001) {
        fprintf(stderr, TAG " FAIL: exec[pre]: returned %d, expected 9001\n", ret);
        return 1;
    }
    printf(TAG " about to exec self\n");
    fflush(stdout);
    char *new_argv[] = { (char *)"/lifecycle_cage.cwasm", (char *)"postexec", NULL };
    execv("/lifecycle_cage.cwasm", new_argv);
    perror("execv");
    fprintf(stderr, TAG " FAIL: execv failed\n");
    return 1;
}

static void exec_post_cb_a(int *value) {
    *value = 9002;
}

static void exec_post_cb_b(int *value) {
    *value = 9003;
}

static int run_postexec(void) {
    int32_t a = library_call_ptr_callback(exec_post_cb_a);
    if (a != 9002) {
        fprintf(stderr, TAG " FAIL: postexec[a]: returned %d, expected 9002\n", a);
        return 1;
    }
    int32_t b = library_call_ptr_callback(exec_post_cb_b);
    if (b != 9003) {
        fprintf(stderr,
                TAG " FAIL: postexec[b]: returned %d, expected 9003 (the pre-exec "
                "arena record was not discarded, or exec's fresh arena is smaller "
                "than configured)\n",
                b);
        return 1;
    }
    printf(TAG " PASS: exec\n");
    return 0;
}

int main(int argc, char *argv[]) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s <mode>\n", argv[0]);
        return 2;
    }
    const char *mode = argv[1];
    if (strcmp(mode, "repeated") == 0) return run_repeated();
    if (strcmp(mode, "scalar") == 0) return run_scalar();
    if (strcmp(mode, "trap") == 0) return run_trap();
    if (strcmp(mode, "exec") == 0) return run_exec();
    if (strcmp(mode, "postexec") == 0) return run_postexec();
    fprintf(stderr, "unknown mode: %s\n", mode);
    return 2;
}
