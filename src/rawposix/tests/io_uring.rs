//! Drives the io_uring syscalls the way a wasm cage would: all buffers are in
//! cage memory, SQEs hold 32-bit guest addresses, and the rings are mapped
//! through the ring fd.

use cage::{add_cage, cagetable_init, init_vmmap, Cage, VmmapBitWidth};
use rawposix::fs_calls::{close_syscall, dup_syscall, kernel_close, mmap_syscall};
use rawposix::io_uring::{io_uring_enter_syscall, io_uring_setup_syscall};
use std::os::fd::IntoRawFd;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Once;
use sysdefs::constants::lind_platform_const::{
    FDKIND_KERNEL, RAWPOSIX_CAGEID, RUNTIME_TYPE_WASMTIME, UNUSED_ARG, UNUSED_ID, WASMTIME_CAGEID,
};
use sysdefs::constants::syscall_const::MMAP_SYSCALL;

const NOP: u8 = 0;
const READV: u8 = 1;
const WRITEV: u8 = 2;
const FSYNC: u8 = 3;
const ASYNC_CANCEL: u8 = 14;
const READ: u8 = 22;
const WRITE: u8 = 23;
const IO_LINK: u8 = 1 << 2;
const GETEVENTS: u64 = 1;

const PAGE: usize = 4096;
const CAGE_SIZE: usize = 0x2000 * PAGE;

type Syscall =
    extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> i64;

fn call(f: Syscall, cage: u64, args: &[u64]) -> i64 {
    let mut a = [(UNUSED_ARG, UNUSED_ID); 6];
    for (slot, &value) in a.iter_mut().zip(args) {
        *slot = (value, cage);
    }
    f(
        cage, a[0].0, a[0].1, a[1].0, a[1].1, a[2].0, a[2].1, a[3].0, a[3].1, a[4].0, a[4].1,
        a[5].0, a[5].1,
    )
}

/// Stands in for the runtime's mapping handler, which rawposix reaches via 3i.
extern "C" fn runtime_mmap(
    _cageid: u64,
    addr: u64,
    _: u64,
    len: u64,
    _: u64,
    prot: u64,
    _: u64,
    flags: u64,
    _: u64,
    fd: u64,
    _: u64,
    off: u64,
    _: u64,
) -> i64 {
    let ret = unsafe {
        libc::mmap(
            addr as *mut libc::c_void,
            len as usize,
            prot as i32,
            flags as i32,
            fd as i32,
            off as i64,
        )
    };
    if ret == libc::MAP_FAILED {
        -(std::io::Error::last_os_error().raw_os_error().unwrap() as i64)
    } else {
        ret as i64
    }
}

fn register_runtime_mmap() {
    let ret = threei::register_handler(
        UNUSED_ID,
        WASMTIME_CAGEID,
        RAWPOSIX_CAGEID,
        MMAP_SYSCALL as u64,
        RUNTIME_TYPE_WASMTIME,
        WASMTIME_CAGEID,
        runtime_mmap as *const () as u64,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
    );
    assert_eq!(ret, 0);
}

struct TestCage {
    id: u64,
    base: usize,
}

impl TestCage {
    fn new(id: u64) -> Self {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            let _ = sysdefs::constants::err_const::VERBOSE.set(0);
            cagetable_init();
            register_runtime_mmap();
            fdtables::register_close_handlers(FDKIND_KERNEL, fdtables::NULL_FUNC, kernel_close);
        });
        let region = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                CAGE_SIZE,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        assert_ne!(region, libc::MAP_FAILED);
        add_cage(id, Cage::new(id, id, "/".into(), RUNTIME_TYPE_WASMTIME));
        fdtables::init_empty_cage(id);
        init_vmmap(id, region as usize, 0, Some(1), VmmapBitWidth::Vmmap32Bit);
        let cage = cage::get_cage(id).unwrap();
        {
            let mut vmmap = cage.vmmap.write();
            vmmap.start_address = 1;
            vmmap.end_address = CAGE_SIZE / PAGE;
        }
        Self {
            id,
            base: region as usize,
        }
    }

    fn host<T>(&self, guest: u64) -> *mut T {
        (self.base + guest as usize) as *mut T
    }

    fn mmap(&self, len: usize, prot: i32, flags: i32, fd: i64, off: u64) -> u64 {
        let ret = call(
            mmap_syscall,
            self.id,
            &[0, len as u64, prot as u64, flags as u64, fd as u64, off],
        );
        assert!(ret > 0, "mmap failed: {ret}");
        ret as u64
    }

    fn alloc(&self, len: usize) -> u64 {
        self.mmap(
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    }

    // The slice aliases cage memory, not anything borrowed from `self`.
    #[allow(clippy::mut_from_ref)]
    fn bytes(&self, guest: u64, len: usize) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.host(guest), len) }
    }

    /// Copies `data` into fresh cage memory and returns its guest address.
    fn buffer(&self, data: &[u8]) -> u64 {
        let guest = self.alloc(data.len().max(1));
        self.bytes(guest, data.len()).copy_from_slice(data);
        guest
    }

    /// Builds a wasm32 `struct iovec` array, with garbage in the padding.
    fn iovecs(&self, entries: &[(u64, usize)]) -> u64 {
        let guest = self.alloc(entries.len() * 16);
        for (i, &(base, len)) in entries.iter().enumerate() {
            let words = [base as u32, 0xdeadbeef, len as u32, 0xdeadbeef];
            unsafe { self.host::<[u32; 4]>(guest).add(i).write(words) };
        }
        guest
    }

    /// Gives the cage a virtual fd for a host fd.
    fn install(&self, fd: i32) -> i32 {
        fdtables::get_unused_virtual_fd(self.id, FDKIND_KERNEL, fd as u64, false, 0).unwrap() as i32
    }

    fn close(&self, fd: i32) {
        assert_eq!(call(close_syscall, self.id, &[fd as u64]), 0);
    }

    /// Creates a file holding `contents` and opens it in the cage.
    fn file(&self, contents: &[u8]) -> (i32, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "lind-uring-test-{}-{}",
            std::process::id(),
            self.id
        ));
        std::fs::write(&path, contents).unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        (self.install(file.into_raw_fd()), path)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Sqe {
    opcode: u8,
    flags: u8,
    ioprio: u16,
    fd: i32,
    off: u64,
    addr: u64,
    len: u32,
    rw_flags: u32,
    user_data: u64,
    rest: [u64; 3],
}

fn sqe(opcode: u8, fd: i32, addr: u64, len: usize, off: u64, user_data: u64) -> Sqe {
    Sqe {
        opcode,
        fd,
        addr,
        len: len as u32,
        off,
        user_data,
        ..Default::default()
    }
}

/// The application's view of a ring.
struct Ring<'a> {
    cage: &'a TestCage,
    fd: i32,
    params: [u32; 30],
    sq: u64,
    cq: u64,
    sqes: u64,
}

impl<'a> Ring<'a> {
    fn try_setup(cage: &'a TestCage, entries: u32, flags: u32, cq_entries: u32) -> (i64, u64) {
        let params = cage.alloc(120);
        unsafe {
            cage.host::<u32>(params).add(1).write(cq_entries);
            cage.host::<u32>(params).add(2).write(flags);
        }
        // Pointer arguments reach rawposix already translated by glibc.
        let ret = call(
            io_uring_setup_syscall,
            cage.id,
            &[entries as u64, cage.host::<u8>(params) as u64],
        );
        (ret, params)
    }

    fn new(cage: &'a TestCage, entries: u32) -> Self {
        let (fd, params_addr) = Self::try_setup(cage, entries, 0, 0);
        assert!(fd >= 0, "setup failed: {fd}");
        let params = unsafe { cage.host::<[u32; 30]>(params_addr).read() };
        let map = |len: usize, off: u64| {
            cage.mmap(
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                fd,
                off,
            )
        };
        let sq_array = params[16] as usize;
        let cqes = params[25] as usize;
        Self {
            cage,
            fd: fd as i32,
            params,
            sq: map(sq_array + params[0] as usize * 4, 0),
            cq: map(cqes + params[1] as usize * 16, 0x800_0000),
            sqes: map(params[0] as usize * 64, 0x1000_0000),
        }
    }

    fn word(&self, region: u64, offset: u32) -> &AtomicU32 {
        unsafe { &*self.cage.host::<AtomicU32>(region + offset as u64) }
    }

    // Indices into `struct io_uring_params` as u32s.
    fn sq_word(&self, field: usize) -> &AtomicU32 {
        self.word(self.sq, self.params[10 + field])
    }

    fn cq_word(&self, field: usize) -> &AtomicU32 {
        self.word(self.cq, self.params[20 + field])
    }

    fn queue(&self, sqe: Sqe) {
        let tail = self.sq_word(1).load(Ordering::Relaxed);
        let slot = tail & self.sq_word(2).load(Ordering::Relaxed);
        unsafe {
            self.cage
                .host::<Sqe>(self.sqes)
                .add(slot as usize)
                .write(sqe);
        }
        self.word(self.sq, self.params[16] + slot * 4)
            .store(slot, Ordering::Relaxed);
        self.sq_word(1).store(tail + 1, Ordering::Release);
    }

    fn enter(&self, to_submit: u32, min_complete: u32) -> i64 {
        call(
            io_uring_enter_syscall,
            self.cage.id,
            &[
                self.fd as u64,
                to_submit as u64,
                min_complete as u64,
                GETEVENTS,
                0,
                0,
            ],
        )
    }

    fn pop(&self) -> Option<(u64, i32)> {
        let head = self.cq_word(0).load(Ordering::Relaxed);
        if head == self.cq_word(1).load(Ordering::Acquire) {
            return None;
        }
        let slot = head & self.cq_word(2).load(Ordering::Relaxed);
        let offset = self.params[25] + slot * 16;
        let cqe = unsafe { self.cage.host::<(u64, i32)>(self.cq + offset as u64).read() };
        self.cq_word(0).store(head + 1, Ordering::Release);
        Some(cqe)
    }

    /// Submits `sqes` and returns their results ordered by user_data.
    fn run(&self, sqes: &[Sqe]) -> Vec<i32> {
        for &sqe in sqes {
            self.queue(sqe);
        }
        let count = sqes.len() as u32;
        assert_eq!(self.enter(count, count), count as i64);
        let mut done: Vec<_> = std::iter::from_fn(|| self.pop()).collect();
        done.sort();
        assert_eq!(done.len(), sqes.len());
        done.into_iter().map(|(_, res)| res).collect()
    }
}

#[test]
fn file_write_fsync_and_read_back() {
    let cage = TestCage::new(1);
    let ring = Ring::new(&cage, 8);
    let (fd, path) = cage.file(b"");

    let data = cage.buffer(b"hello io_uring");
    assert_eq!(ring.run(&[sqe(WRITE, fd, data, 14, 0, 1)]), [14]);
    assert_eq!(std::fs::read(&path).unwrap(), b"hello io_uring");

    let back = cage.alloc(64);
    let results = ring.run(&[sqe(FSYNC, fd, 0, 0, 0, 1), sqe(READ, fd, back, 64, 6, 2)]);
    assert_eq!(results, [0, 8]);
    assert_eq!(cage.bytes(back, 8), b"io_uring");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn vectored_io_translates_every_iovec() {
    let cage = TestCage::new(2);
    let ring = Ring::new(&cage, 4);
    let (fd, path) = cage.file(b"");

    let parts = [(cage.buffer(b"abc"), 3), (cage.buffer(b"defg"), 4)];
    let write = cage.iovecs(&parts);
    assert_eq!(ring.run(&[sqe(WRITEV, fd, write, 2, 0, 1)]), [7]);
    assert_eq!(std::fs::read(&path).unwrap(), b"abcdefg");

    let (first, second) = (cage.alloc(2), cage.alloc(5));
    let read = cage.iovecs(&[(first, 2), (second, 5)]);
    assert_eq!(ring.run(&[sqe(READV, fd, read, 2, 0, 1)]), [7]);
    assert_eq!(cage.bytes(first, 2), b"ab");
    assert_eq!(cage.bytes(second, 5), b"cdefg");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn many_batches_wrap_the_rings() {
    let cage = TestCage::new(3);
    let ring = Ring::new(&cage, 4);
    let (fd, path) = cage.file(b"");
    let data: Vec<u64> = (0..4u8).map(|i| cage.buffer(&[b'a' + i])).collect();

    for round in 0..16u64 {
        let sqes: Vec<_> = (0..4)
            .map(|i| sqe(WRITE, fd, data[i], 1, round * 4 + i as u64, i as u64))
            .collect();
        assert_eq!(ring.run(&sqes), [1; 4]);
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"abcd".repeat(16));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn invalid_requests_fail_in_their_cqe() {
    let cage = TestCage::new(4);
    let ring = Ring::new(&cage, 16);
    let (fd, path) = cage.file(b"data");
    let buf = cage.alloc(16);
    let read_only = cage.mmap(
        PAGE,
        libc::PROT_READ,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
        -1,
        0,
    );
    let outside = 0x4000_0000;

    let results = ring.run(&[
        sqe(READ, 1234, buf, 4, 0, 1),
        sqe(READ, -1, buf, 4, 0, 2),
        // A ring cannot be the target of an operation.
        sqe(READ, ring.fd, buf, 4, 0, 3),
        // Host addresses are not valid guest addresses.
        sqe(READ, fd, cage.base as u64 + buf, 4, 0, 4),
        sqe(READ, fd, outside, 4, 0, 5),
        sqe(READ, fd, read_only, 4, 0, 6),
        sqe(READ, fd, buf, 1 << 20, 0, 7),
        sqe(READV, fd, cage.iovecs(&[(outside, 4)]), 1, 0, 8),
        sqe(READV, fd, outside, 1, 0, 9),
        sqe(99, fd, buf, 4, 0, 10),
        Sqe {
            ioprio: 1,
            ..sqe(NOP, -1, 0, 0, 0, 11)
        },
        sqe(WRITE, fd, read_only, 4, 0, 12),
        sqe(NOP, -1, 0, 0, 0, 13),
    ]);
    let (ebadf, efault, einval) = (-libc::EBADF, -libc::EFAULT, -libc::EINVAL);
    assert_eq!(
        results,
        [
            ebadf, ebadf, ebadf, efault, efault, efault, efault, efault, efault, einval, einval, 4,
            0
        ]
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn linked_chain_runs_in_order_or_not_at_all() {
    let cage = TestCage::new(5);
    let ring = Ring::new(&cage, 4);
    let (fd, path) = cage.file(b"");
    let linked = |mut sqe: Sqe| {
        sqe.flags |= IO_LINK;
        sqe
    };

    let data = cage.buffer(b"chain");
    let back = cage.alloc(5);
    let results = ring.run(&[
        linked(sqe(WRITE, fd, data, 5, 0, 1)),
        linked(sqe(FSYNC, fd, 0, 0, 0, 2)),
        sqe(READ, fd, back, 5, 0, 3),
    ]);
    assert_eq!(results, [5, 0, 5]);
    assert_eq!(cage.bytes(back, 5), b"chain");

    let results = ring.run(&[
        linked(sqe(WRITE, fd, data, 5, 5, 1)),
        sqe(READ, 999, back, 5, 0, 2),
    ]);
    assert_eq!(results, [-libc::ECANCELED, -libc::EBADF]);
    assert_eq!(std::fs::read(&path).unwrap(), b"chain");
    std::fs::remove_file(path).unwrap();
}

fn pipe(cage: &TestCage) -> (i32, i32) {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    (cage.install(fds[0]), cage.install(fds[1]))
}

#[test]
fn blocked_read_completes_later_and_can_be_cancelled() {
    let cage = TestCage::new(6);
    let ring = Ring::new(&cage, 4);
    let (rx, tx) = pipe(&cage);
    let buf = cage.alloc(4);

    ring.queue(sqe(READ, rx, buf, 4, u64::MAX, 7));
    assert_eq!(ring.enter(1, 0), 1);
    assert_eq!(ring.pop(), None);
    let data = cage.buffer(b"ping");
    assert_eq!(
        ring.run_alongside(sqe(WRITE, tx, data, 4, u64::MAX, 8)),
        [(7, 4), (8, 4)]
    );
    assert_eq!(cage.bytes(buf, 4), b"ping");

    ring.queue(sqe(READ, rx, buf, 4, u64::MAX, 9));
    assert_eq!(ring.enter(1, 0), 1);
    let results = ring.run_alongside(sqe(ASYNC_CANCEL, -1, 9, 0, 0, 10));
    assert_eq!(results, [(9, -libc::ECANCELED), (10, 0)]);
    assert_eq!(
        ring.run(&[sqe(ASYNC_CANCEL, -1, 9, 0, 0, 1)]),
        [-libc::ENOENT]
    );
}

impl Ring<'_> {
    /// Submits `sqe` while one other operation is in flight.
    fn run_alongside(&self, sqe: Sqe) -> Vec<(u64, i32)> {
        self.queue(sqe);
        assert_eq!(self.enter(1, 2), 1);
        let mut done: Vec<_> = std::iter::from_fn(|| self.pop()).collect();
        done.sort();
        done
    }
}

#[test]
fn full_completion_queue_keeps_every_completion() {
    let cage = TestCage::new(7);
    let (fd, params) = Ring::try_setup(&cage, 2, 1 << 3, 2);
    assert!(fd >= 0);
    assert_eq!(unsafe { cage.host::<u32>(params).add(1).read() }, 2);
    cage.close(fd as i32);

    // The default CQ holds 4. Without consuming any completion, another 4 can
    // be held back before submission is refused.
    let ring = Ring::new(&cage, 2);
    for i in 0..8 {
        ring.queue(sqe(NOP, -1, 0, 0, 0, i));
        assert_eq!(ring.enter(1, 0), 1);
    }
    ring.queue(sqe(NOP, -1, 0, 0, 0, 8));
    assert_eq!(ring.enter(1, 0), -libc::EBUSY as i64);

    let mut seen = Vec::new();
    while seen.len() < 8 {
        assert!(ring.enter(0, 1) >= 0);
        seen.extend(std::iter::from_fn(|| ring.pop()).map(|(id, _)| id));
    }
    assert_eq!(seen, (0..8).collect::<Vec<_>>());
    // The refused request is still queued.
    assert_eq!(ring.enter(1, 1), 1);
    assert_eq!(ring.pop(), Some((8, 0)));
}

#[test]
fn closing_and_duplicating_the_ring_fd() {
    let cage = TestCage::new(8);
    let mut ring = Ring::new(&cage, 4);
    let original = ring.fd;
    ring.fd = call(dup_syscall, cage.id, &[original as u64]) as i32;
    cage.close(original);
    assert_eq!(ring.run(&[sqe(NOP, -1, 0, 0, 0, 1)]), [0]);
    cage.close(ring.fd);
    assert_eq!(ring.enter(0, 0), -libc::EBADF as i64);
}

#[test]
fn teardown_cancels_operations_using_cage_memory() {
    let cage = TestCage::new(9);
    let ring = Ring::new(&cage, 4);
    let (rx, _tx) = pipe(&cage);
    ring.queue(sqe(READ, rx, cage.alloc(4), 4, u64::MAX, 1));
    assert_eq!(ring.enter(1, 0), 1);

    rawposix::io_uring::cancel_cage(cage.id);
    assert!(ring.enter(0, 1) >= 0);
    assert_eq!(ring.pop(), Some((1, -libc::ECANCELED)));
}

#[test]
fn setup_rejects_bad_parameters() {
    let cage = TestCage::new(10);
    let einval = -libc::EINVAL as i64;
    assert_eq!(Ring::try_setup(&cage, 0, 0, 0).0, einval);
    assert_eq!(Ring::try_setup(&cage, 1 << 20, 0, 0).0, einval);
    // IORING_SETUP_SQPOLL is not supported.
    assert_eq!(Ring::try_setup(&cage, 4, 1 << 1, 0).0, einval);
    assert_eq!(Ring::try_setup(&cage, 8, 1 << 3, 2).0, einval);
    // IORING_SETUP_CLAMP.
    let (fd, params) = Ring::try_setup(&cage, 1 << 20, 1 << 4, 0);
    assert!(fd >= 0);
    assert_eq!(unsafe { cage.host::<u32>(params).read() }, 4096);
    cage.close(fd as i32);
}
