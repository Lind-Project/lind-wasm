#ifndef LIND_DESTBUF_PTR_CALLBACK_ADAPTER_H
#define LIND_DESTBUF_PTR_CALLBACK_ADAPTER_H

#include <lind_syscall.h>
#include <stdint.h>
#include <stdio.h>

// Shared adapter body for every destbuf-ptr-callback grate in this
// directory. A header (rather than a duplicated function body per file)
// is deliberate: the production adapter and its deliberately-misbehaving
// copy-in-fails/copy-out-fails siblings must run the exact same
// checked-copy logic, parameterized only by which copy length to use, so
// that a regression in that logic fails the negative tests too instead
// of being invisible to them.
//
// Mirrors threei_const::GRATE_ERR, cast down to i32 (it fits the V2
// adapter's own i32 result slot) -- see gate0-callback/callback_grate.c's
// own copy of this sentinel for the reasoning: an outer i32 result lets a
// rejection surface as an ordinary return value instead of a wasm trap,
// so the calling cage can observe the failure and keep running.
#define LIND_V2_GRATE_ERR ((int32_t)(-0x1FFF0003))
// Mirrors threei_const::ELINDAPIABORTED: the one sentinel
// copy_data_between_cages returns on every rejection path.
#define LIND_COPY_FAILED ((int32_t)0xE0010001)

// Reserves `sizeof(int)` bytes inside the source cage's destination
// arena, copies this grate's own `local_value` into it using
// `copy_in_len` bytes, invokes the real callback through the reserved
// pointer, copies the (possibly callback-modified) value back out using
// `copy_out_len` bytes, and returns it. The production adapter passes
// `sizeof(int)` for both lengths and 41 for `local_value`; the
// copy-in-fails/copy-out-fails probes pass a deliberately oversized
// length for one of the two, to force a genuine rejection through this
// same logic rather than simulating one. A distinct `local_value` lets
// several grates share this one adapter body while still reserving into
// the same destination cage with values that stay distinguishable if a
// reservation ever aliases another's.
static inline int32_t destbuf_ptr_callback_adapter(uint64_t source_cage, uint64_t grate_cage,
                                                     int32_t callback_tableidx,
                                                     uint64_t copy_in_len, uint64_t copy_out_len,
                                                     int32_t local_value) {
    uint32_t dest_addr = reserve_destination_buffer(source_cage, sizeof(local_value),
                                                      sizeof(local_value));
    if (dest_addr == 0) {
        fprintf(stderr, "[destbuf-ptr-callback-adapter] reserve_destination_buffer failed\n");
        __builtin_trap();
    }

    // Copy this grate's own local value INTO the newly reserved storage
    // inside the source cage, so the real callback (which runs in that
    // cage) dereferences a pointer valid in its own address space. A
    // failed copy-in must not reach the callback with stale or
    // uninitialized destination memory.
    int32_t copy_in = copy_data_between_cages(grate_cage, grate_cage,
                                               (uint64_t)(uintptr_t)&local_value, grate_cage,
                                               (uint64_t)dest_addr, source_cage,
                                               copy_in_len, 0);
    if (copy_in == LIND_COPY_FAILED) {
        fprintf(stderr, "[destbuf-ptr-callback-adapter] copy-in failed\n");
        return LIND_V2_GRATE_ERR;
    }

    void (*callback)(int *) = (void (*)(int *))(uintptr_t)callback_tableidx;
    callback((int *)(uintptr_t)dest_addr);

    // Copy the (possibly callback-modified) value back out of the source
    // cage's reserved storage into this grate's own local buffer. A
    // failed copy-out must not let the caller see this grate's stale
    // local_value as if it were the callback's real result.
    int32_t copy_out = copy_data_between_cages(grate_cage, grate_cage,
                                                (uint64_t)dest_addr, source_cage,
                                                (uint64_t)(uintptr_t)&local_value, grate_cage,
                                                copy_out_len, 0);
    if (copy_out == LIND_COPY_FAILED) {
        fprintf(stderr, "[destbuf-ptr-callback-adapter] copy-out failed\n");
        return LIND_V2_GRATE_ERR;
    }

    return local_value;
}

#endif // LIND_DESTBUF_PTR_CALLBACK_ADAPTER_H
