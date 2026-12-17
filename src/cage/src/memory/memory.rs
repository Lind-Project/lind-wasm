//! VMMAP helper functions
//!
//! This file provides helper functions related to vmmap, including address alignment,
//! initializing vmmap, helper functions for handling vmmap during a fork syscall, and
//! address translation and validation related to vmmap
use crate::cage::{get_cage, with_cage, Cage};
use crate::memory::{VmmapBitWidth, VmmapOps};
use std::sync::Arc;
use sysdefs::constants::err_const::{get_errno, Errno};
use sysdefs::constants::fs_const::{
    MAP_SHARED, MREMAP_FIXED, MREMAP_MAYMOVE, PAGESHIFT, PAGESIZE, PROT_NONE, PROT_READ, PROT_WRITE,
};
use sysdefs::{lind_debug_panic, lind_log};

// heap is placed at the very top of the memory
pub const HEAP_ENTRY_INDEX: u32 = 0;

/// Round up the address length to be multiple of pages
///
/// # Arguments
/// * `length` - length of the address
///
/// # Returns
/// * `u64` - rounded up length
pub fn round_up_page(length: usize) -> usize {
    if length % PAGESIZE as usize == 0 {
        length
    } else {
        ((length / PAGESIZE as usize) + 1) * PAGESIZE as usize
    }
}

/// Called after host memory is (re)mapped into a cage: `(cageid, sys_addr, len, prot)`.
pub type CageMapHook = fn(u64, usize, usize, i32);

static CAGE_MAP_HOOK: std::sync::OnceLock<CageMapHook> = std::sync::OnceLock::new();

/// Optionally performs a fixed cage mapping, returning the usual mmap result.
pub type CageMmapHook = unsafe fn(u64, usize, usize, i32, i32, i32, i64) -> Option<usize>;

static CAGE_MMAP_HOOK: std::sync::OnceLock<CageMmapHook> = std::sync::OnceLock::new();

/// Installs the runtime-specific implementation for fixed cage mappings.
pub fn set_cage_mmap_hook(hook: CageMmapHook) {
    let _ = CAGE_MMAP_HOOK.set(hook);
}

/// Maps cage memory, preserving the `mmap` return value and errno convention.
///
/// # Safety
/// The caller must ensure that replacing the requested address range is safe.
pub unsafe fn mmap_cage(
    cageid: u64,
    addr: usize,
    len: usize,
    prot: i32,
    flags: i32,
    fd: i32,
    offset: i64,
) -> usize {
    if let Some(hook) = CAGE_MMAP_HOOK.get() {
        if let Some(result) = unsafe { hook(cageid, addr, len, prot, flags, fd, offset) } {
            return result;
        }
    }
    unsafe { libc::mmap(addr as *mut libc::c_void, len, prot, flags, fd, offset) as usize }
}

/// Installs the hook run after cage memory is mapped. Used by the MPK runtime
/// to re-apply the cage's protection key, which a fresh `mmap` resets.
pub fn set_cage_map_hook(hook: CageMapHook) {
    let _ = CAGE_MAP_HOOK.set(hook);
}

/// Notifies the map hook, if any, that `[addr, addr + len)` was mapped with
/// `prot` for cage `cageid`. Error results of `mmap` are ignored.
pub fn notify_cage_mapping(cageid: u64, addr: usize, len: usize, prot: i32) {
    if let Some(hook) = CAGE_MAP_HOOK.get() {
        if !is_mmap_error(addr) {
            hook(cageid, addr, len, prot);
        }
    }
}

/// Check if a return value from libc::mmap indicates an error
///
/// Valid mmap addresses are always page-aligned. This function uses page alignment
/// to detect errors, as libc::mmap returns -1 (cast to usize) on error, which is
/// not page-aligned. As a defensive measure, if an unaligned value is detected that
/// falls outside the expected errno range (-1 to -PAGESIZE), the function panics.
///
/// # Arguments
/// * `ret` - return value from libc::mmap cast to usize
///
/// # Returns
/// * `bool` - true if ret indicates an error, false if it's a valid address
pub fn is_mmap_error(ret: usize) -> bool {
    // Check if page-aligned first (normal case)
    if ret % PAGESIZE as usize == 0 {
        return false; // Not an error
    }

    // If not aligned, verify it's in the valid errno range
    // Valid errno values are -1 to -PAGESIZE, which when cast to usize are:
    // usize::MAX - PAGESIZE + 1 to usize::MAX
    let min_errno = usize::MAX - (PAGESIZE as usize) + 1;
    if ret >= min_errno {
        return true; // Valid error in errno range
    }

    // Unaligned but not in errno range - this should never happen
    lind_debug_panic!(
        "mmap returned unaligned address outside errno range: 0x{:x}",
        ret
    );
    true // treat as error in LogOnly/NoAction mode
}

/// Copies the memory regions from parent to child based on the provided `vmmap` memory layout.
///
/// This function is designed to replicate the parent's memory space into the child immediately after
/// a `fork_syscall` in Wasmtime. The child's `vmmap` is refreshed from the parent
/// under the same lock used for the copy, while retaining the child's host base.
/// Subsequent changes to either `vmmap` do not affect the other.
///
/// The copying behavior varies based on the type of memory region:
/// 1. **PROT_NONE regions**:
///    - No action is taken, as memory regions are already configured with `PROT_NONE` by default.
/// 2. **Shared memory regions**:
///    - The function uses the `mremap` syscall to replicate shared memory efficiently. Refer to `man 2 mremap` for details.
/// 3. **Private memory regions**:
///    - The function uses `process_vm_writev` to copy memory contents from the parent into
///      the child's address space.
///
/// # Arguments
/// * `parent_cageid` - cageid of parent
/// * `child_cageid` - caegid of child
pub fn fork_vmmap(parent_cageid: u64, child_cageid: u64) {
    let parent_cage = get_cage(parent_cageid).unwrap();
    let child_cage = get_cage(child_cageid).unwrap();
    fork_vmmap_for_cages(&parent_cage, &child_cage);
}

fn fork_vmmap_for_cages(parent_cage: &Cage, child_cage: &Cage) {
    let parent_vmmap = parent_cage.vmmap.read();
    let child_vmmap = child_cage.vmmap.read();

    // iterate through each vmmap entry
    for (_interval, entry) in parent_vmmap.entries.iter() {
        // Runtime-managed mappings are opaque; PROT_NONE mappings need no copy.
        if entry.prot == PROT_NONE
            || entry.flags & sysdefs::constants::fs_const::MAP_RUNTIME as i32 != 0
        {
            continue;
        }

        let addr_len = (entry.npages << PAGESHIFT) as usize;

        // Each cage maps the same relative page at its own host base.
        let parent_st = parent_vmmap.page_num_to_sys(entry.page_num);
        let child_st = child_vmmap.page_num_to_sys(entry.page_num);
        if entry.flags & (MAP_SHARED as i32) > 0 {
            // for shared memory, we are using mremap to fork shared memory
            // See "man 2 mremap" for description of what MREMAP_MAYMOVE does with old_size=0
            // when old_address points to a shared mapping
            unsafe {
                libc::mremap(
                    parent_st as *mut libc::c_void,
                    0,
                    addr_len,
                    (MREMAP_MAYMOVE | MREMAP_FIXED) as i32,
                    child_st as *mut libc::c_void,
                );
            };
            notify_cage_mapping(child_cage.cageid, child_st, addr_len, entry.prot);
        } else {
            unsafe {
                // temporarily enable write on child's memory region to write parent data
                libc::mprotect(
                    child_st as *mut libc::c_void,
                    addr_len,
                    PROT_READ | PROT_WRITE,
                );

                // write parent data
                let local_iov = libc::iovec {
                    iov_base: parent_st as *mut libc::c_void,
                    iov_len: addr_len,
                };
                let remote_iov = libc::iovec {
                    iov_base: child_st as *mut libc::c_void,
                    iov_len: addr_len,
                };
                let ret = libc::process_vm_writev(libc::getpid(), &local_iov, 1, &remote_iov, 1, 0);
                if ret < 0 {
                    lind_log!(
                        Default,
                        "process_vm_writev failed with errno {} (parent_st=0x{:x}, child_st=0x{:x}, len={}), falling back to copy_nonoverlapping",
                        get_errno(),
                        parent_st,
                        child_st,
                        addr_len,
                    );
                    std::ptr::copy_nonoverlapping(
                        parent_st as *const u8,
                        child_st as *mut u8,
                        addr_len,
                    );
                }

                // revert child's memory region prot
                libc::mprotect(child_st as *mut libc::c_void, addr_len, entry.prot);
            };
        }
    }

    // Install metadata from the same mapping snapshot used for the copy.
    let mut snapshot = parent_vmmap.clone();
    snapshot.host_base = child_vmmap.host_base;
    drop(child_vmmap);
    let mut child_vmmap = child_cage.vmmap.write();
    *child_vmmap = snapshot;
}

/// Initialize the host and guest addresses of page zero and the guest address width.
pub fn init_vmmap(
    cageid: u64,
    host_base: usize,
    guest_base: usize,
    heap_start: Option<usize>,
    user_addr_bit_width: VmmapBitWidth,
) {
    let cage = get_cage(cageid).unwrap();
    let mut vmmap = cage.vmmap.write();
    vmmap.set_bases(host_base, guest_base);
    if heap_start.is_some() {
        vmmap.set_heap_start(heap_start.unwrap());
    }
    vmmap.set_user_addr_bit_width(user_addr_bit_width);
}

/// Restores a cage's vmmap if startup fails before its initial thread starts.
/// The caller must ensure that no guest thread is running in this cage.
/// //FIXME: I call bullshit, for exec we have the planned staging cage mechanism. That will also handle restoring the vmmap if the exec fails.
pub struct VmmapCheckpoint {
    cage: Arc<Cage>,
    previous: Option<crate::memory::Vmmap>,
}

impl VmmapCheckpoint {
    pub fn new(cage: Arc<Cage>) -> Self {
        let previous = cage.vmmap.read().clone();
        Self {
            cage,
            previous: Some(previous),
        }
    }

    pub fn commit(mut self) {
        self.previous = None;
    }
}

impl Drop for VmmapCheckpoint {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            *self.cage.vmmap.write() = previous;
        }
    }
}

/// Initialize Core's empty vmmap from the runtime-owned reservation.
pub fn initialize_reserved_vmmap(
    cage: &Cage,
    host_base: u64,
    length: u64,
    address_bits: u8,
    pointer_translation: Option<lind_if::SyscallPointerTranslation>,
) -> lind_if::LindResult<()> {
    use lind_if::{Errno, LindError};
    let invalid = || LindError::Other(Errno::EINVAL);
    let host = usize::try_from(host_base).map_err(|_| invalid())?;
    let end = usize::try_from(length).map_err(|_| invalid())?;
    if end == 0
        || end % PAGESIZE as usize != 0
        || host % PAGESIZE as usize != 0
        || host.checked_add(end).is_none()
    {
        return Err(invalid());
    }
    let (bit_width, guest) = match address_bits {
        32 if length <= 1u64 << 32 => (VmmapBitWidth::Vmmap32Bit, 0),
        64 => (VmmapBitWidth::Vmmap64Bit, host),
        _ => return Err(invalid()),
    };
    let mut vmmap = cage.vmmap.write();
    vmmap.clear();
    vmmap.set_bases(host, guest);
    vmmap.start_address = 0;
    vmmap.end_address = end >> PAGESHIFT;
    vmmap.set_user_addr_bit_width(bit_width);
    if let Some(translation) = pointer_translation {
        vmmap.syscall_pointer_translation = translation;
    }
    Ok(())
}

/// Initialize address translation for a reserved child before its capture.
pub fn initialize_cloned_vmmap(
    parent: &Cage,
    child: &Cage,
    host_base: u64,
    length: u64,
) -> lind_if::LindResult<()> {
    use lind_if::{Errno, LindError, SyscallPointerTranslation};
    let invalid = || LindError::Other(Errno::EINVAL);
    let base = usize::try_from(host_base).map_err(|_| invalid())?;
    let length = usize::try_from(length).map_err(|_| invalid())?;
    let parent_map = parent.vmmap.read();
    let size = parent_map.end_address.checked_shl(PAGESHIFT).ok_or_else(invalid)?;
    if parent_map.host_base.is_none()
        || size == 0
        || length < size
        || base % PAGESIZE as usize != 0
        || base.checked_add(length).is_none()
        || (parent_map.syscall_pointer_translation == SyscallPointerTranslation::Low32Offset
            && base & u32::MAX as usize != 0)
    {
        return Err(invalid());
    }
    let mut map = crate::memory::Vmmap::new();
    map.host_base = Some(base);
    map.guest_base = parent_map.guest_base;
    map.start_address = parent_map.start_address;
    map.end_address = parent_map.end_address;
    map.heap_start = parent_map.heap_start;
    map.user_addr_bit_width = parent_map.user_addr_bit_width;
    map.syscall_pointer_translation = parent_map.syscall_pointer_translation;
    *child.vmmap.write() = map;
    Ok(())
}

/// Duplicate mappings and publish matching child metadata under one parent lock.
pub(crate) fn copy_cloned_vmmap(
    parent: &Cage,
    child: &Cage,
    mut duplicate: impl FnMut(&lind_if::LindDuplicateMappingArgs) -> lind_if::LindResult<()>,
) -> lind_if::LindResult<()> {
    use lind_if::{Errno, LindDuplicateMappingArgs, LindError};
    let invalid = || LindError::Other(Errno::EINVAL);
    let parent_map = parent.vmmap.read();
    let source_base = parent_map.host_base.ok_or_else(invalid)?;
    let child_base = child.vmmap.read().host_base.ok_or_else(invalid)?;

    for (_, entry) in parent_map.entries.iter() {
        if entry.removed || entry.npages == 0
            || entry.flags & sysdefs::constants::fs_const::MAP_RUNTIME as i32 != 0
        {
            continue;
        }
        let offset = entry.page_num.checked_mul(PAGESIZE as usize).ok_or_else(invalid)?;
        let length = entry.npages.checked_mul(PAGESIZE as usize).ok_or_else(invalid)?;
        let source = source_base.checked_add(offset).ok_or_else(invalid)?;
        let destination = child_base.checked_add(offset).ok_or_else(invalid)?;
        source.checked_add(length).ok_or_else(invalid)?;
        destination.checked_add(length).ok_or_else(invalid)?;
        duplicate(&LindDuplicateMappingArgs {
            source_cage_id: parent.cageid,
            source_address: source as u64,
            destination_cage_id: child.cageid,
            destination_address: destination as u64,
            length: length as u64,
            prot: entry.prot,
            flags: entry.flags,
        })?;
    }

    let mut snapshot = parent_map.clone();
    snapshot.host_base = Some(child_base);
    *child.vmmap.write() = snapshot;
    Ok(())
}

/// Choose the initial heap from the gaps left by the loaded image and its
/// reserved regions. A zero address is not a usable initial program break.
pub fn initialize_heap(cage: &Cage) -> lind_if::LindResult<()> {
    let mut vmmap = cage.vmmap.write();
    let mut next = vmmap.start_address.max(1);
    let mut best = (0, 0);
    for (_, entry) in vmmap.double_ended_iter() {
        let start = entry.page_num.min(vmmap.end_address);
        if start > next && start - next > best.1 {
            best = (next, start - next);
        }
        next = next.max(entry.page_num.saturating_add(entry.npages));
    }
    if vmmap.end_address.saturating_sub(next) > best.1 {
        best = (next, vmmap.end_address - next);
    }
    if best.1 == 0 {
        return Err(lind_if::LindError::Other(lind_if::Errno::ENOMEM));
    }
    vmmap.set_heap_start(best.0);
    Ok(())
}

#[cfg(test)]
mod reservation_tests {
    use super::*;
    use crate::memory::MemoryBackingType;
    use lind_if::{Errno, LindError};

    #[test]
    fn checked_cage_copies_use_host_permissions_not_vmmap_entries() {
        const ID: u64 = 2047;
        let address = unsafe {
            libc::mmap(std::ptr::null_mut(), 8192, libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0)
        };
        assert_ne!(address, libc::MAP_FAILED);
        let cage = Cage::new(ID, ID, "/".into(), 0);
        initialize_reserved_vmmap(&cage, address as u64, 4096, 64, None).unwrap();
        cage.vmmap.write().add_entry(crate::memory::VmmapEntry::new(
            0, 1, PROT_NONE, PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | sysdefs::constants::fs_const::MAP_RUNTIME as i32, false, 0, 0, 1,
            MemoryBackingType::Anonymous,
        ));
        crate::add_cage(ID, cage);
        assert_eq!(copy_to_cage(ID, address as u64, b"abc"), Ok(()));
        let mut bytes = [0; 3];
        assert_eq!(copy_from_cage(ID, address as u64, &mut bytes), Ok(()));
        assert_eq!(&bytes, b"abc");
        assert_eq!(copy_to_cage(ID, address as u64 + 4096, b"def"), Ok(()));
        assert_eq!(copy_from_cage(ID, address as u64 + 4096, &mut bytes), Ok(()));
        assert_eq!(&bytes, b"def");
        assert_eq!(copy_from_cage(ID, u64::MAX, &mut bytes), Err(Errno::EFAULT));

        let guest_base = (address as usize).wrapping_sub(0x10000);
        crate::get_cage(ID).unwrap().vmmap.write().set_bases(address as usize, guest_base);
        assert_eq!(copy_to_cage(ID, guest_base as u64, b"xyz"), Ok(()));
        assert_eq!(copy_from_cage(ID, guest_base as u64, &mut bytes), Ok(()));
        assert_eq!(&bytes, b"xyz");
        crate::get_cage(ID).unwrap().vmmap.write().set_bases(address as usize, address as usize);
        {
            let cage = crate::get_cage(ID).unwrap();
            cage.vmmap.write().syscall_pointer_translation = lind_if::SyscallPointerTranslation::Low32Offset;
            assert_eq!(
                cage.vmmap.read().checked_guest_ptr_to_sys(u32::MAX as usize, 2),
                None
            );
            cage.vmmap.write().syscall_pointer_translation = lind_if::SyscallPointerTranslation::AlreadyHost;
        }

        assert_eq!(unsafe { libc::mprotect(address, 4096, libc::PROT_NONE) }, 0);
        assert_eq!(copy_from_cage(ID, address as u64, &mut bytes), Err(Errno::EFAULT));
        assert_eq!(copy_to_cage(ID, address as u64, b"abc"), Err(Errno::EFAULT));
        let fd = unsafe { libc::memfd_create(c"copy-fault".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        assert_eq!(unsafe {
            libc::mmap(address, 4096, libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_FIXED | libc::MAP_PRIVATE, fd, 0)
        }, address);
        assert_eq!(copy_from_cage(ID, address as u64, &mut bytes), Err(Errno::EFAULT));
        assert_eq!(copy_to_cage(ID, address as u64, b"abc"), Err(Errno::EFAULT));
        assert_eq!(unsafe { libc::close(fd) }, 0);
        crate::remove_cage(ID);
        assert_eq!(unsafe { libc::munmap(address, 8192) }, 0);
    }

    #[test]
    fn invalid_reservation_does_not_change_vmmap() {
        let cage = Cage::new(1, 1, "/".into(), 0);
        let original = cage.vmmap.read().clone();
        for (base, length, bits) in [
            (1, 4096, 32),
            (0x100000, (1u64 << 32) + 4096, 32),
            (0x100000, 0, 32),
            (0x100000, 4096, 48),
        ] {
            assert_eq!(
                initialize_reserved_vmmap(&cage, base, length, bits, None),
                Err(LindError::Other(Errno::EINVAL))
            );
            assert_eq!(*cage.vmmap.read(), original);
        }
        initialize_reserved_vmmap(&cage, 0x100000, 1u64 << 32, 32, None).unwrap();
        let map = cage.vmmap.read();
        assert_eq!(map.host_base, Some(0x100000));
        assert_eq!(map.guest_base, 0);
        assert_eq!(map.end_address, (1usize << (32 - PAGESHIFT)));
        assert_eq!(map.user_addr_bit_width, VmmapBitWidth::Vmmap32Bit);
    }

    #[test]
    fn cloned_vmmap_uses_reserved_child_base() {
        let parent = Cage::new(1, 1, "/".into(), 0);
        let child = Cage::new(2, 1, "/".into(), 0);
        initialize_reserved_vmmap(
            &parent, 0x1_0000_0000, 1u64 << 32, 64,
            Some(lind_if::SyscallPointerTranslation::Low32Offset),
        ).unwrap();
        let original = child.vmmap.read().clone();
        assert_eq!(
            initialize_cloned_vmmap(&parent, &child, 0x2_0000_1000, 1u64 << 32),
            Err(LindError::Other(Errno::EINVAL))
        );
        assert_eq!(*child.vmmap.read(), original);
        initialize_cloned_vmmap(&parent, &child, 0x2_0000_0000, 1u64 << 32).unwrap();
        let map = child.vmmap.read();
        assert_eq!(map.host_base, Some(0x2_0000_0000));
        assert_eq!(map.guest_base, 0x1_0000_0000);
        assert_eq!(map.guest_ptr_to_sys(0x1_0000_1234), 0x2_0000_1234);
    }

    #[test]
    fn fork_vmmap_uses_mapping_metadata_from_capture_point() {
        let parent = Cage::new(1, 1, "/".into(), 0);
        let child = Cage::new(2, 1, "/".into(), 0);
        let allocate = || unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                PROT_READ | PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        let parent_base = allocate();
        let child_base = allocate();
        assert_ne!(parent_base, libc::MAP_FAILED);
        assert_ne!(child_base, libc::MAP_FAILED);
        initialize_reserved_vmmap(&parent, parent_base as u64, 4096, 32, None).unwrap();
        initialize_cloned_vmmap(&parent, &child, child_base as u64, 4096).unwrap();
        unsafe {
            *(parent_base as *mut u8) = 42;
            assert_eq!(libc::mprotect(parent_base, 4096, PROT_READ), 0);
        }

        parent.vmmap.write().add_entry(crate::memory::VmmapEntry::new(
            0, 1, PROT_READ, PROT_READ, libc::MAP_PRIVATE, false, 0, 0, 1,
            MemoryBackingType::Anonymous,
        ));
        fork_vmmap_for_cages(&parent, &child);

        let parent_map = parent.vmmap.read();
        let child_map = child.vmmap.read();
        assert_eq!(child_map.entries, parent_map.entries);
        assert_eq!(child_map.host_base, Some(child_base as usize));
        assert_eq!(unsafe { *(child_base as *const u8) }, 42);
        unsafe {
            assert_eq!(libc::munmap(parent_base, 4096), 0);
            assert_eq!(libc::munmap(child_base, 4096), 0);
        }
    }

    #[test]
    fn copier_publishes_metadata_only_after_all_mappings_succeed() {
        let parent = Cage::new(1, 1, "/".into(), 0);
        let child = Cage::new(2, 1, "/".into(), 0);
        initialize_reserved_vmmap(&parent, 0x100000, 16384, 32, None).unwrap();
        initialize_cloned_vmmap(&parent, &child, 0x200000, 16384).unwrap();
        for page in [1, 3] {
            parent.vmmap.write().add_entry(crate::memory::VmmapEntry::new(
                page, 1, PROT_READ, PROT_READ, libc::MAP_PRIVATE, false, 0, 0, 1,
                MemoryBackingType::Anonymous,
            ));
        }
        parent.vmmap.write().add_entry(crate::memory::VmmapEntry::new(
            2, 1, PROT_NONE, PROT_NONE,
            libc::MAP_PRIVATE | sysdefs::constants::fs_const::MAP_RUNTIME as i32,
            false, 0, 0, 1, MemoryBackingType::Anonymous,
        ));
        let before = child.vmmap.read().clone();
        let mut copied = 0;
        let fail = copy_cloned_vmmap(&parent, &child, |args| {
            assert!(parent.vmmap.try_write().is_none());
            copied += 1;
            assert_eq!(args.destination_address - args.source_address, 0x100000);
            if copied == 2 {
                Err(LindError::Other(Errno::EIO))
            } else {
                Ok(())
            }
        });
        assert_eq!(fail, Err(LindError::Other(Errno::EIO)));
        assert_eq!(copied, 2);
        assert_eq!(*child.vmmap.read(), before);
        let mut count = 0;
        copy_cloned_vmmap(&parent, &child, |_| {
            count += 1;
            Ok(())
        }).unwrap();
        assert_eq!(count, 2);
        assert_eq!(child.vmmap.read().entries, parent.vmmap.read().entries);
        assert_eq!(child.vmmap.read().host_base, Some(0x200000));
    }

    #[test]
    fn heap_uses_largest_free_gap_not_the_top_of_the_stack() {
        let cage = Cage::new(1, 1, "/".into(), 0);
        initialize_reserved_vmmap(&cage, 0x100000, 100 * 4096, 64, None).unwrap();
        {
            let mut map = cage.vmmap.write();
            assert_eq!(map.guest_base, 0x100000);
            for (page, count) in [(0, 1), (10, 10), (90, 10)] {
                map.add_entry(crate::memory::VmmapEntry::new(
                    page,
                    count,
                    PROT_NONE,
                    PROT_NONE,
                    0,
                    false,
                    0,
                    0,
                    1,
                    MemoryBackingType::Anonymous,
                ));
            }
        }
        initialize_heap(&cage).unwrap();
        assert_eq!(cage.vmmap.read().heap_start, 20);
    }

    #[test]
    fn full_reservation_has_no_heap_space() {
        let cage = Cage::new(1, 1, "/".into(), 0);
        initialize_reserved_vmmap(&cage, 0x100000, 4096, 32, None).unwrap();
        assert_eq!(initialize_heap(&cage), Err(LindError::Other(Errno::ENOMEM)));
    }
}

/// Validates and converts a virtual memory address to a physical address with protection checks
///
/// This function performs several critical memory management operations:
/// 1. Validates that the requested memory region is properly mapped
/// 2. Checks protection flags match the requested access
/// 3. Converts virtual addresses to physical addresses
///
/// # Arguments
/// * `cage` - Reference to the memory cage containing the virtual memory map
/// * `arg` - Virtual memory address to check and convert
/// * `length` - Length of the memory region being accessed
/// * `prot` - Protection flags to validate (read/write/execute)
///
/// # Returns
/// * `Ok(u64)` - Physical memory address if validation succeeds
/// * `Err(Errno)` - EFAULT if memory access would be invalid
///
/// # Memory Safety
/// This is a critical security function that prevents invalid memory accesses by:
/// - Ensuring addresses are properly aligned to pages
/// - Validating all pages in the region are mapped with correct permissions
/// - Preventing access outside of allocated memory regions
pub fn check_and_convert_addr_ext(
    cageid: u64,
    arg: u64,
    length: usize,
    prot: i32,
) -> Result<u64, Errno> {
    // search from the table and get the item from
    let cage = get_cage(cageid).unwrap();

    // Get read lock on virtual memory map
    let mut vmmap = cage.vmmap.write();

    // Calculate page numbers for start and end of region
    let host = vmmap
        .checked_user_to_sys(arg as usize)
        .ok_or(Errno::EFAULT)?;
    let (page_num, npages) = vmmap
        .calculate_page_range(host as u64, length)
        .ok_or(Errno::EFAULT)?;

    // Validate memory mapping and permissions
    if vmmap.check_addr_mapping(page_num, npages, prot).is_none() {
        return Err(Errno::EFAULT); // Return error if mapping invalid
    }

    // Return the host address validated above.
    Ok(host as u64)
}

/// Translate a guest virtual address according to this cage's address model.
///
/// # Arguments
/// * `cage` - Reference to the memory cage containing the virtual memory map
/// * `arg` - Virtual memory address to translate
///
/// # Returns
/// * `Ok(u64)` - Translated physical memory address

pub fn translate_vmmap_addr(cage: &Cage, arg: u64) -> Result<u64, Errno> {
    // Get read lock on virtual memory map
    let vmmap = cage.vmmap.read();
    vmmap
        .checked_user_to_sys(arg as usize)
        .map(|addr| addr as u64)
        .ok_or(Errno::EFAULT)
}

/// Checks if a given address range is readable for a specific cage
///
/// This is a high-level wrapper that retrieves the cage's vmmap and checks
/// if the specified memory range has read permissions.
///
/// # Arguments
/// * `cageid` - The cage identifier
/// * `addr` - Virtual memory address to check
/// * `length` - Length of the memory region in bytes
///
/// # Returns
/// * `Ok(true)` - If the entire range is mapped and readable
/// * `Err(Errno::EINVAL)` - If the cage does not exist
/// * `Err(Errno::EFAULT)` - If any part of the range is unmapped or not readable
pub fn check_addr_read(cageid: u64, addr: u64, length: usize) -> Result<bool, Errno> {
    match with_cage(cageid, |cage| {
        cage.vmmap.read().check_addr_read(addr as usize, length)
    }) {
        Some(true) => Ok(true),
        Some(false) => Err(Errno::EFAULT),
        None => Err(Errno::EINVAL),
    }
}

/// Checks if a given address range is writable for a specific cage
///
/// This is a high-level wrapper that retrieves the cage's vmmap and checks
/// if the specified memory range has write permissions.
///
/// # Arguments
/// * `cageid` - The cage identifier
/// * `addr` - Virtual memory address to check
/// * `length` - Length of the memory region in bytes
///
/// # Returns
/// * `Ok(true)` - If the entire range is mapped and writable
/// * `Err(Errno::EINVAL)` - If the cage does not exist
/// * `Err(Errno::EFAULT)` - If any part of the range is unmapped or not writable
pub fn check_addr_write(cageid: u64, addr: u64, length: usize) -> Result<bool, Errno> {
    match with_cage(cageid, |cage| {
        cage.vmmap.read().check_addr_write(addr as usize, length)
    }) {
        Some(true) => Ok(true),
        Some(false) => Err(Errno::EFAULT),
        None => Err(Errno::EINVAL),
    }
}

/// Checks if a given address range is readable and writable for a specific cage
///
/// This is a high-level wrapper that retrieves the cage's vmmap and checks
/// if the specified memory range has both read and write permissions.
///
/// # Arguments
/// * `cageid` - The cage identifier
/// * `addr` - Virtual memory address to check
/// * `length` - Length of the memory region in bytes
///
/// # Returns
/// * `Ok(true)` - If the entire range is mapped with both read and write permissions
/// * `Err(Errno::EINVAL)` - If the cage does not exist
/// * `Err(Errno::EFAULT)` - If any part of the range is unmapped or lacks read/write permissions
pub fn check_addr_rw(cageid: u64, addr: u64, length: usize) -> Result<bool, Errno> {
    match with_cage(cageid, |cage| cage.vmmap.read().check_addr_rw(addr as usize, length)) {
        Some(true) => Ok(true),
        Some(false) => Err(Errno::EFAULT),
        None => Err(Errno::EINVAL),
    }
}

/// Copy from a translated cage address without faulting the supervisor.
/// This does not establish ownership of the host mapping.
pub fn copy_from_cage(cageid: u64, addr: u64, destination: &mut [u8]) -> Result<(), Errno> {
    let cage = get_cage(cageid).ok_or(Errno::EFAULT)?;
    let guest = usize::try_from(addr).map_err(|_| Errno::EFAULT)?;
    let host = cage
        .vmmap
        .read()
        .checked_guest_ptr_to_sys(guest, destination.len())
        .ok_or(Errno::EFAULT)?;
    let local = libc::iovec {
        iov_base: destination.as_mut_ptr().cast(),
        iov_len: destination.len(),
    };
    let remote = libc::iovec {
        iov_base: host as *mut libc::c_void,
        iov_len: destination.len(),
    };
    let copied = unsafe { libc::process_vm_readv(libc::getpid(), &local, 1, &remote, 1, 0) };
    if copied == destination.len() as isize {
        Ok(())
    } else {
        Err(Errno::EFAULT)
    }
}

/// Copy into a translated cage address without faulting the supervisor.
/// This does not establish ownership of the host mapping.
pub fn copy_to_cage(cageid: u64, addr: u64, source: &[u8]) -> Result<(), Errno> {
    let cage = get_cage(cageid).ok_or(Errno::EFAULT)?;
    let guest = usize::try_from(addr).map_err(|_| Errno::EFAULT)?;
    let host = cage
        .vmmap
        .read()
        .checked_guest_ptr_to_sys(guest, source.len())
        .ok_or(Errno::EFAULT)?;
    let local = libc::iovec {
        iov_base: source.as_ptr() as *mut libc::c_void,
        iov_len: source.len(),
    };
    let remote = libc::iovec {
        iov_base: host as *mut libc::c_void,
        iov_len: source.len(),
    };
    let copied = unsafe { libc::process_vm_writev(libc::getpid(), &local, 1, &remote, 1, 0) };
    if copied == source.len() as isize {
        Ok(())
    } else {
        Err(Errno::EFAULT)
    }
}
