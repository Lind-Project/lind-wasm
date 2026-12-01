// Destination-buffer-allocation Stage 3: proves that this cage's own
// pre-existing local marshalling arena (`lind_marshal.h`'s
// `_lind_marshal_arena`, the shadow scratch any lind_marshal.h-based
// grate uses for its own copy-in/copy-out) and the NEW destination arena
// (used when this cage is the target of a SEPARATE grate's
// `reserve_destination_buffer` call) occupy disjoint memory -- section
// 3's "two arenas in a library" requirement.
//
// `destbuf-ptr-callback/callback_grate_ptr.c` (reused unmodified) reserves
// storage here and invokes `ptr_callback` through it, exactly as in that
// directory's own tests; `ptr_callback` records the address so this cage
// -- which owns that memory, being its own destination -- can read it
// back directly later. In between, this cage repeatedly allocates and
// resets its OWN local arena directly, through the exact same
// `_lind_marshal_alloc`/`_lind_marshal_reset` primitives a real
// lind_marshal.h-based grate's generated dispatch uses internally (see
// that header's own module doc: this arena is guest-owned, reset at
// every dispatch boundary, and must never share a cursor or address
// range with the destination arena).
//
// This cage calls those primitives directly rather than registering a
// real `lind_marshal.h` handler for a third, innermost cage: doing so
// would need both `register_lib_handler` and an ordinary interposed
// outgoing call in the same build, a combination the current toolchain
// does not yet support (see local notes on the destination-buffer
// allocation plan). Calling the arena primitives directly still
// exercises the real local arena and the real destination arena
// together in one cage, which is what the disjointness claim is
// actually about.
#include <stdint.h>
#include <stdio.h>

#include "../lind_marshal.h"

static uint32_t g_dest_addr;

static void ptr_callback(int *value) {
    g_dest_addr = (uint32_t)(uintptr_t)value;
    *value += 1;
}

extern int32_t library_call_ptr_callback(void (*cb)(int *));

int main(void) {
    int32_t ret = library_call_ptr_callback(ptr_callback);
    if (ret != 42) {
        fprintf(stderr,
                "[Cage|destbuf-library-dest] FAIL: library_call_ptr_callback returned "
                "%d, expected 42\n",
                ret);
        return 1;
    }

    for (int round = 0; round < 8; round++) {
        _lind_marshal_reset();
        unsigned char *shadow = _lind_marshal_alloc(64);
        if (!shadow) {
            fprintf(stderr,
                    "[Cage|destbuf-library-dest] FAIL: local arena allocation failed in "
                    "round %d\n",
                    round);
            return 1;
        }
        for (int i = 0; i < 64; i++)
            shadow[i] = (unsigned char)(round * 7 + i);
        for (int i = 0; i < 64; i++) {
            if (shadow[i] != (unsigned char)(round * 7 + i)) {
                fprintf(stderr,
                        "[Cage|destbuf-library-dest] FAIL: local arena byte %d corrupted "
                        "in round %d\n",
                        i, round);
                return 1;
            }
        }
    }

    // Re-read the destination-arena byte directly: this cage IS its own
    // destination, so the address ptr_callback recorded is valid here the
    // same as any other local pointer. Eight rounds of resetting and
    // reusing the local arena above must not have touched it.
    int32_t observed = *(int32_t *)(uintptr_t)g_dest_addr;
    if (observed != 42) {
        fprintf(stderr,
                "[Cage|destbuf-library-dest] FAIL: destination-arena byte reads back %d "
                "after exercising the local arena, expected 42\n",
                observed);
        return 1;
    }

    printf("[Cage|destbuf-library-dest] PASS: destination arena and local stub arena "
           "stayed disjoint\n");
    return 0;
}
