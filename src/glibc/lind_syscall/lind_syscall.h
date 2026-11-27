#ifndef _LIND_SYSCALL_H
#define _LIND_SYSCALL_H

/*
 * lind_syscall.h
 *
 * Public threei / grate interface header.
 *
 * This header exposes the minimal C API that user code (grates and other
 * interposition components) can rely on when running inside the lind-wasm
 * sysroot.  It is intended to be installed into the sysroot include path and
 * used by grate authors to:
 *
 *   - Invoke threei style syscalls via make_threei_call().
 *   - Register or deregister grate-level syscall handlers via register_handler().
 *   - Copy data between cages in a controlled way via copy_data_between_cages().
 */

#include <stdint.h> // For uint64_t definition

/*
 * Flag to mark an argcageid as pointing into the grate's own linear memory
 * rather than the calling cage's memory. OR this with the cageid when passing
 * a pointer that lives in the grate's address space.
 *
 * Example: arg2cageid = my_cageid | GRATE_MEMORY_FLAG
 */
#define GRATE_MEMORY_FLAG ((uint64_t)1 << 63)

int make_threei_call (unsigned int callnumber, 
    uint64_t callname, 
    uint64_t self_cageid, uint64_t target_cageid,
    uint64_t arg1, uint64_t arg1cageid,
    uint64_t arg2, uint64_t arg2cageid,
    uint64_t arg3, uint64_t arg3cageid,
    uint64_t arg4, uint64_t arg4cageid,
    uint64_t arg5, uint64_t arg5cageid,
    uint64_t arg6, uint64_t arg6cageid,
    int translate_errno);

int register_handler(uint64_t targetcage, 
    uint64_t targetcallnum, 
    uint64_t this_grate_id,
    uint64_t in_grate_fn_ptr_u64);
    
int copy_data_between_cages(uint64_t thiscage, uint64_t targetcage, 
    uint64_t srcaddr, uint64_t srccage, 
    uint64_t destaddr, uint64_t destcage, 
    uint64_t len, uint64_t copytype);

int copy_handler_table_to_cage(uint64_t srccage, uint64_t targetcage);

int register_lib_handler(uint64_t target_cage,
    const char *lib_name,
    const char *symbol_name,
    uint64_t handler_cage,
    uint64_t handler_fn);

int register_lib_handler_v2(uint64_t target_cage,
    const char *lib_name,
    const char *symbol_name,
    uint64_t handler_cage,
    const char *adapter_export,
    const char *signature_desc);

// Reserves `bytes` (aligned to `alignment`) of readable/writable, non-
// executable storage inside `target_cage`'s own destination arena, for a
// stub that needs to copy pointer-bearing data into that cage before
// invoking a function there with pointers valid in it. `alignment` must
// be a power of two, at most the host page size. Returns the reserved
// wasm32 address inside `target_cage`'s own address space, or 0 on any
// failure.
uint32_t reserve_destination_buffer(uint64_t target_cage,
    uint64_t bytes,
    uint64_t alignment);

#endif // _LIND_SYSCALL_H
