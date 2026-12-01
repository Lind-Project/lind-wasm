use cage::{add_cage, cagetable_init, get_cage, init_vmmap, Cage, VmmapBitWidth, VmmapOps};
use rawposix::fs_calls::{brk_syscall, mmap_syscall, mprotect_syscall, munmap_syscall};
use std::ptr;
use sysdefs::constants::lind_platform_const::RUNTIME_TYPE_WASMTIME;

#[test]
fn memory_syscalls_use_the_guest_base_of_a_relocated_cage() {
    const ID: u64 = 1;
    let page = sysdefs::constants::fs_const::PAGESIZE as usize;
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
    let region = unsafe { libc::mmap(ptr::null_mut(), 4 * page, libc::PROT_NONE, flags, -1, 0) };
    assert_ne!(region, libc::MAP_FAILED);
    let host = region as usize;
    let guest = 0x2_0000_0000usize;
    cagetable_init();
    add_cage(ID, Cage::new(ID, ID, "/".into(), RUNTIME_TYPE_WASMTIME));
    init_vmmap(ID, host, guest, Some(1), VmmapBitWidth::Vmmap64Bit);
    let cage = get_cage(ID).unwrap();
    {
        let mut map = cage.vmmap.write();
        map.end_address = 4;
    }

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

    let brk = |addr| brk_syscall(ID, addr, ID, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    assert_eq!(brk(0), (guest + page) as i64);
    assert_eq!(brk((guest + 2 * page) as u64), (guest + 2 * page) as i64);
    assert_eq!(unsafe { libc::munmap(region, 4 * page) }, 0);
}
