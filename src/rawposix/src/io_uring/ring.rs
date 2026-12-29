//! The lind <-> cage half of a ring: memory shared with cages.
//!
//! Everything in these mappings can be modified by a cage at any time, so the
//! supervisor keeps its own copies of the indices it owns and only reads the
//! cage-owned ones.

use super::abi::*;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicU32, Ordering};

struct Mapping {
    ptr: *mut u8,
    len: usize,
}

impl Mapping {
    fn new(fd: RawFd, offset: u64, len: usize) -> io::Result<Self> {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            ptr: ptr.cast(),
            len,
        })
    }

    fn word(&self, offset: usize) -> &AtomicU32 {
        assert!(offset + 4 <= self.len && offset.is_multiple_of(4));
        unsafe { &*self.ptr.add(offset).cast::<AtomicU32>() }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

pub struct CageRing {
    memfd: OwnedFd,
    sq: Mapping,
    cq: Mapping,
    sqes: Mapping,
    pub sq_entries: u32,
    pub cq_entries: u32,
}

// The mappings are only accessed through atomics and volatile copies.
unsafe impl Send for CageRing {}
unsafe impl Sync for CageRing {}

impl CageRing {
    /// Creates the memory a cage maps through its ring fd. Entry counts must be
    /// powers of two.
    pub fn new(sq_entries: u32, cq_entries: u32) -> io::Result<Self> {
        let page = sysdefs::constants::fs_const::PAGESIZE as usize;
        let sq_len = (SQ_ARRAY + sq_entries as usize * 4).next_multiple_of(page);
        let cq_len = (CQ_CQES + cq_entries as usize * 16).next_multiple_of(page);
        let sqes_len = (sq_entries as usize * 64).next_multiple_of(page);

        let fd = unsafe {
            libc::memfd_create(
                c"lind-io_uring".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let memfd = unsafe { OwnedFd::from_raw_fd(fd) };
        // Sealing the size keeps a cage from truncating the file under the
        // supervisor's mappings.
        if unsafe { libc::ftruncate(fd, (OFF_SQES as usize + sqes_len) as libc::off_t) } != 0
            || unsafe {
                libc::fcntl(
                    fd,
                    libc::F_ADD_SEALS,
                    libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
                )
            } != 0
        {
            return Err(io::Error::last_os_error());
        }

        let ring = Self {
            sq: Mapping::new(fd, OFF_SQ_RING, sq_len)?,
            cq: Mapping::new(fd, OFF_CQ_RING, cq_len)?,
            sqes: Mapping::new(fd, OFF_SQES, sqes_len)?,
            memfd,
            sq_entries,
            cq_entries,
        };
        ring.sq
            .word(SQ_RING_MASK)
            .store(sq_entries - 1, Ordering::Relaxed);
        ring.sq
            .word(SQ_RING_ENTRIES)
            .store(sq_entries, Ordering::Relaxed);
        ring.cq
            .word(CQ_RING_MASK)
            .store(cq_entries - 1, Ordering::Relaxed);
        ring.cq
            .word(CQ_RING_ENTRIES)
            .store(cq_entries, Ordering::Release);
        Ok(ring)
    }

    pub fn fd(&self) -> RawFd {
        self.memfd.as_raw_fd()
    }

    /// Number of submissions queued after `head`.
    pub fn sq_pending(&self, head: u32) -> u32 {
        let tail = self.sq.word(SQ_TAIL).load(Ordering::Acquire);
        tail.wrapping_sub(head).min(self.sq_entries)
    }

    /// Copies the SQE queued at ring position `head`, or `None` if the cage put
    /// an out of range index in the SQ array.
    pub fn sqe(&self, head: u32) -> Option<Sqe> {
        let slot = (head & (self.sq_entries - 1)) as usize;
        let index = self.sq.word(SQ_ARRAY + slot * 4).load(Ordering::Relaxed);
        if index >= self.sq_entries {
            return None;
        }
        Some(unsafe { std::ptr::read_volatile(self.sqes.ptr.cast::<Sqe>().add(index as usize)) })
    }

    pub fn set_sq_head(&self, head: u32) {
        self.sq.word(SQ_HEAD).store(head, Ordering::Release);
    }

    pub fn add_dropped(&self) {
        self.sq.word(SQ_DROPPED).fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_overflow_flag(&self, overflow: bool) {
        let flags = self.sq.word(SQ_FLAGS);
        if overflow {
            flags.fetch_or(SQ_CQ_OVERFLOW, Ordering::Release);
        } else {
            flags.fetch_and(!SQ_CQ_OVERFLOW, Ordering::Release);
        }
    }

    /// Number of completions the cage has not consumed yet.
    pub fn cq_ready(&self) -> u32 {
        let head = self.cq.word(CQ_HEAD).load(Ordering::Acquire);
        let tail = self.cq.word(CQ_TAIL).load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }

    /// Appends a completion at `tail`, returning false if the CQ is full.
    pub fn post(&self, tail: &mut u32, cqe: Cqe) -> bool {
        let head = self.cq.word(CQ_HEAD).load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= self.cq_entries {
            return false;
        }
        let slot = (*tail & (self.cq_entries - 1)) as usize;
        unsafe {
            let cqes = self.cq.ptr.add(CQ_CQES).cast::<Cqe>();
            std::ptr::write_volatile(cqes.add(slot), cqe);
        }
        *tail = tail.wrapping_add(1);
        self.cq.word(CQ_TAIL).store(*tail, Ordering::Release);
        true
    }
}
