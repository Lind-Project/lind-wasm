//! Memory-syscall regressions for relocated cages and runtime dispatch.

use cage::{Cage, VmmapBitWidth, VmmapOps, add_cage, cagetable_init, get_cage, init_vmmap};
use rawposix::fs_calls::{
    brk_syscall, mmap_syscall, mprotect_syscall, munmap_syscall, shmat_syscall, shmdt_syscall,
};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use sysdefs::constants::fs_const::MAP_RUNTIME;
use sysdefs::constants::lind_platform_const::{
    RAWPOSIX_CAGEID, RUNTIME_TYPE_WASMTIME, WASMTIME_CAGEID,
};
use sysdefs::constants::syscall_const::{MMAP_SYSCALL, MPROTECT_SYSCALL};

static MPROTECT_CALLS: AtomicUsize = AtomicUsize::new(0);
static RUNTIME_MMAP_CALLS: AtomicUsize = AtomicUsize::new(0);
static FAIL_RUNTIME_MMAP: AtomicBool = AtomicBool::new(false);

extern "C" fn host_mmap(
    _id: u64,
    address: u64,
    _c1: u64,
    length: u64,
    _c2: u64,
    prot: u64,
    _c3: u64,
    flags: u64,
    _c4: u64,
    fd: u64,
    _c5: u64,
    offset: u64,
    _c6: u64,
) -> i64 {
    if flags as i32 & MAP_RUNTIME as i32 != 0 {
        RUNTIME_MMAP_CALLS.fetch_add(1, Ordering::Relaxed);
        if FAIL_RUNTIME_MMAP.load(Ordering::Relaxed) {
            return -(libc::ENOMEM as i64);
        }
    }
    let result = unsafe {
        libc::mmap(
            address as *mut libc::c_void,
            length as usize,
            prot as i32,
            flags as i32 & !(MAP_RUNTIME as i32),
            fd as i32,
            offset as i64,
        )
    };
    if result == libc::MAP_FAILED {
        -(std::io::Error::last_os_error().raw_os_error().unwrap() as i64)
    } else {
        result as i64
    }
}

extern "C" fn host_mprotect(
    _id: u64,
    address: u64,
    _c1: u64,
    length: u64,
    _c2: u64,
    prot: u64,
    _c3: u64,
    _a4: u64,
    _c4: u64,
    _a5: u64,
    _c5: u64,
    _a6: u64,
    _c6: u64,
) -> i64 {
    MPROTECT_CALLS.fetch_add(1, Ordering::Relaxed);
    let result =
        unsafe { libc::mprotect(address as *mut libc::c_void, length as usize, prot as i32) };
    if result < 0 {
        -(std::io::Error::last_os_error().raw_os_error().unwrap() as i64)
    } else {
        result as i64
    }
}

/// Exercise relocated mappings, initialization-only executable protection,
/// heap growth/shrink, and shared-memory attachment and detachment.
#[test]
fn memory_syscalls_use_the_guest_base_of_a_relocated_cage() {
    sysdefs::constants::err_const::VERBOSE.set(0).unwrap();
    const ID: u64 = 1;
    let page = sysdefs::constants::fs_const::PAGESIZE as usize;
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
    let region = unsafe { libc::mmap(ptr::null_mut(), 4 * page, libc::PROT_NONE, flags, -1, 0) };
    assert_ne!(region, libc::MAP_FAILED);
    let host = region as usize;
    let guest = 0x2_0000_0000usize;
    cagetable_init();
    for (number, handler) in [
        (MMAP_SYSCALL, host_mmap as threei::RawCallFunc),
        (MPROTECT_SYSCALL, host_mprotect as threei::RawCallFunc),
    ] {
        assert_eq!(
            threei::register_handler(
                ID,
                WASMTIME_CAGEID,
                RAWPOSIX_CAGEID,
                number as u64,
                RUNTIME_TYPE_WASMTIME,
                WASMTIME_CAGEID,
                handler as *const () as u64,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ),
            0
        );
    }
    add_cage(ID, Cage::new(ID, ID, "/".into(), RUNTIME_TYPE_WASMTIME));
    init_vmmap(ID, host, guest, Some(1), VmmapBitWidth::Vmmap64Bit);
    let cage = get_cage(ID).unwrap();
    assert!(cage.is_initializing.load(Ordering::Acquire));
    {
        let mut map = cage.vmmap.write();
        map.end_address = 4;
    }

    let runtime_flags = (flags | libc::MAP_FIXED | MAP_RUNTIME as i32) as u64;
    let runtime_map = |address, length| {
        mmap_syscall(
            ID, address, ID, length, ID, libc::PROT_READ as u64, ID, runtime_flags, ID,
            u64::MAX, ID, 0, ID,
        )
    };
    assert_eq!(runtime_map(guest as u64, 0), -(libc::EINVAL as i64));
    assert_eq!(RUNTIME_MMAP_CALLS.load(Ordering::Relaxed), 0);
    FAIL_RUNTIME_MMAP.store(true, Ordering::Relaxed);
    assert_eq!(runtime_map(guest as u64, page as u64), -(libc::ENOMEM as i64));
    assert!(cage.vmmap.read().find_page(0).is_none());
    FAIL_RUNTIME_MMAP.store(false, Ordering::Relaxed);
    assert_eq!(runtime_map(guest as u64, page as u64), guest as i64);
    {
        let map = cage.vmmap.read();
        let entry = map.find_page(0).unwrap();
        assert_ne!(entry.flags & MAP_RUNTIME as i32, 0);
        assert_eq!(entry.prot, libc::PROT_READ);
        assert_eq!(entry.backing, cage::MemoryBackingType::Anonymous);
    }
    assert_eq!(RUNTIME_MMAP_CALLS.load(Ordering::Relaxed), 2);

    let addr = (guest + 3 * page) as u64;
    assert_eq!(
        mmap_syscall(
            ID,
            addr,
            ID,
            page as u64,
            ID,
            libc::PROT_READ as u64,
            ID,
            (flags | libc::MAP_FIXED) as u64,
            ID,
            u64::MAX,
            ID,
            0,
            ID
        ),
        addr as i64
    );
    assert_eq!(
        mprotect_syscall(
            ID,
            addr,
            ID,
            page as u64,
            ID,
            (libc::PROT_READ | libc::PROT_EXEC) as u64,
            ID,
            0,
            0,
            0,
            0,
            0,
            0,
        ),
        0
    );
    cage.finish_initialization();
    assert!(!cage.is_initializing.load(Ordering::Acquire));
    assert_eq!(
        runtime_map((guest + 2 * page) as u64, page as u64),
        -(libc::EINVAL as i64)
    );
    assert_eq!(RUNTIME_MMAP_CALLS.load(Ordering::Relaxed), 2);
    assert!(cage.vmmap.read().find_page(2).is_none());
    assert_eq!(
        mprotect_syscall(
            ID,
            addr,
            ID,
            page as u64,
            ID,
            (libc::PROT_READ | libc::PROT_EXEC) as u64,
            ID,
            0,
            0,
            0,
            0,
            0,
            0,
        ),
        -(libc::EINVAL as i64)
    );
    assert_eq!(
        mprotect_syscall(
            ID,
            addr,
            ID,
            page as u64,
            ID,
            libc::PROT_WRITE as u64,
            ID,
            0,
            0,
            0,
            0,
            0,
            0
        ),
        0
    );
    assert_eq!(
        cage.vmmap.read().find_page(3).unwrap().prot,
        libc::PROT_WRITE
    );
    assert_eq!(
        munmap_syscall(ID, addr, ID, page as u64, ID, 0, 0, 0, 0, 0, 0, 0, 0),
        0
    );
    assert!(cage.vmmap.read().find_page(3).is_none());

    let protect = |start, length, prot| {
        mprotect_syscall(ID, start, ID, length, ID, prot, ID, 0, 0, 0, 0, 0, 0)
    };
    assert_eq!(
        protect(addr, page as u64, libc::PROT_READ as u64),
        -(libc::ENOMEM as i64)
    );
    assert_eq!(
        protect(addr + 1, page as u64, libc::PROT_READ as u64),
        -(libc::EINVAL as i64)
    );
    for (offset, prot) in [(1, libc::PROT_NONE), (3, libc::PROT_READ)] {
        assert_eq!(
            mmap_syscall(
                ID,
                (guest + offset * page) as u64,
                ID,
                page as u64,
                ID,
                prot as u64,
                ID,
                (flags | libc::MAP_FIXED) as u64,
                ID,
                u64::MAX,
                ID,
                0,
                ID,
            ),
            (guest + offset * page) as i64
        );
    }
    let first = (guest + page) as u64;
    assert_eq!(protect(first, page as u64, libc::PROT_READ as u64), 0);
    let calls = MPROTECT_CALLS.load(Ordering::Relaxed);
    assert_eq!(
        protect(guest as u64, 2 * page as u64, libc::PROT_WRITE as u64),
        -(libc::EINVAL as i64)
    );
    assert_eq!(
        munmap_syscall(ID, guest as u64, ID, 2 * page as u64, ID, 0, 0, 0, 0, 0, 0, 0, 0),
        -(libc::EINVAL as i64)
    );
    assert_eq!(
        mmap_syscall(
            ID, guest as u64, ID, 2 * page as u64, ID, libc::PROT_READ as u64, ID,
            (flags | libc::MAP_FIXED) as u64, ID, u64::MAX, ID, 0, ID,
        ),
        -(libc::EINVAL as i64)
    );
    assert_eq!(MPROTECT_CALLS.load(Ordering::Relaxed), calls);
    assert_eq!(cage.vmmap.read().find_page(1).unwrap().prot, libc::PROT_READ);
    assert_eq!(
        protect(first, 3 * page as u64, libc::PROT_WRITE as u64),
        -(libc::ENOMEM as i64)
    );
    assert_eq!(MPROTECT_CALLS.load(Ordering::Relaxed), calls);
    assert_eq!(cage.vmmap.read().find_page(1).unwrap().prot, libc::PROT_READ);
    assert_eq!(cage.vmmap.read().find_page(3).unwrap().prot, libc::PROT_READ);
    assert_eq!(
        mmap_syscall(
            ID,
            (guest + 2 * page) as u64,
            ID,
            page as u64,
            ID,
            libc::PROT_NONE as u64,
            ID,
            (flags | libc::MAP_FIXED) as u64,
            ID,
            u64::MAX,
            ID,
            0,
            ID,
        ),
        (guest + 2 * page) as i64
    );
    assert_eq!(
        protect(first, 3 * page as u64, libc::PROT_WRITE as u64),
        0
    );
    assert_eq!(
        munmap_syscall(ID, first, ID, 3 * page as u64, ID, 0, 0, 0, 0, 0, 0, 0, 0),
        0
    );

    for hint in [0, (guest + page) as u64] {
        let selected = mmap_syscall(
            ID,
            hint,
            ID,
            page as u64,
            ID,
            libc::PROT_READ as u64,
            ID,
            flags as u64,
            ID,
            u64::MAX,
            ID,
            0,
            ID,
        );
        assert!(
            selected >= guest as i64 && selected < (guest + 4 * page) as i64,
            "mmap hint {hint:#x} returned {selected:#x}"
        );
        assert!(
            cage.vmmap
                .read()
                .find_page((selected as usize - guest) / page)
                .is_some()
        );
        assert_eq!(
            munmap_syscall(
                ID,
                selected as u64,
                ID,
                page as u64,
                ID,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0
            ),
            0
        );
    }

    let brk = |addr| brk_syscall(ID, addr, ID, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    assert_eq!(brk(0), (guest + page) as i64);
    assert_eq!(brk((guest + 2 * page) as u64), (guest + 2 * page) as i64);
    assert_eq!(brk((guest + page) as u64), (guest + page) as i64);
    assert_eq!(brk(0), (guest + page) as i64);
    assert!(cage.vmmap.read().find_page(1).is_none());

    let shmid = cage::SHM_METADATA.new_keyid();
    let segment = cage::new_shm_segment(std::process::id() as i32, page, ID as u32, 0, 0, 0o600);
    cage::SHM_METADATA.shmtable.insert(shmid, segment);
    let attached = shmat_syscall(ID, shmid as u64, ID, 0, ID, 0, ID, 0, 0, 0, 0, 0, 0);
    assert!(attached >= guest as i64 && attached < (guest + 4 * page) as i64);
    let attached_page = (attached as usize - guest) / page;
    assert!(matches!(
        cage.vmmap.read().find_page(attached_page).unwrap().backing,
        cage::MemoryBackingType::SharedMemory(id) if id == shmid as u64
    ));
    unsafe { ptr::write_volatile((host + attached_page * page) as *mut u8, 42) };
    assert_eq!(
        shmdt_syscall(ID, attached as u64, ID, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0),
        0
    );
    assert!(cage.vmmap.read().find_page(attached_page).is_none());
    cage::SHM_METADATA.shmtable.remove(&shmid).unwrap();
    assert_eq!(unsafe { libc::munmap(region, 4 * page) }, 0);
}
