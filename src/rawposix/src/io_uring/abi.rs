//! The parts of the Linux io_uring ABI shared with cages, and the layout of the
//! cage-facing ring memory. See `include/uapi/linux/io_uring.h`.

pub const SETUP_CQSIZE: u32 = 1 << 3;
pub const SETUP_CLAMP: u32 = 1 << 4;

pub const ENTER_GETEVENTS: u32 = 1 << 0;

pub const FEAT_NODROP: u32 = 1 << 1;
pub const FEAT_SUBMIT_STABLE: u32 = 1 << 2;
pub const FEAT_RW_CUR_POS: u32 = 1 << 3;

pub const SQ_CQ_OVERFLOW: u32 = 1 << 1;

pub const OP_NOP: u8 = 0;
pub const OP_READV: u8 = 1;
pub const OP_WRITEV: u8 = 2;
pub const OP_FSYNC: u8 = 3;
pub const OP_ASYNC_CANCEL: u8 = 14;
pub const OP_READ: u8 = 22;
pub const OP_WRITE: u8 = 23;

pub const SQE_IO_DRAIN: u8 = 1 << 1;
pub const SQE_IO_LINK: u8 = 1 << 2;
pub const SQE_IO_HARDLINK: u8 = 1 << 3;
pub const SQE_ASYNC: u8 = 1 << 4;
pub const SQE_SUPPORTED_FLAGS: u8 = SQE_IO_DRAIN | SQE_IO_LINK | SQE_IO_HARDLINK | SQE_ASYNC;

pub const FSYNC_DATASYNC: u32 = 1 << 0;

/// `mmap` offsets of the three regions of a ring fd.
pub const OFF_SQ_RING: u64 = 0;
pub const OFF_CQ_RING: u64 = 0x800_0000;
pub const OFF_SQES: u64 = 0x1000_0000;

// Offsets of the fields within the SQ ring region.
pub const SQ_HEAD: usize = 0;
pub const SQ_TAIL: usize = 64;
pub const SQ_RING_MASK: usize = 128;
pub const SQ_RING_ENTRIES: usize = 132;
pub const SQ_FLAGS: usize = 136;
pub const SQ_DROPPED: usize = 140;
pub const SQ_ARRAY: usize = 192;

// Offsets of the fields within the CQ ring region.
pub const CQ_HEAD: usize = 0;
pub const CQ_TAIL: usize = 64;
pub const CQ_RING_MASK: usize = 128;
pub const CQ_RING_ENTRIES: usize = 132;
pub const CQ_OVERFLOW: usize = 136;
pub const CQ_FLAGS: usize = 140;
pub const CQ_CQES: usize = 192;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Sqe {
    pub opcode: u8,
    pub flags: u8,
    pub ioprio: u16,
    pub fd: i32,
    pub off: u64,
    pub addr: u64,
    pub len: u32,
    pub rw_flags: u32,
    pub user_data: u64,
    pub buf_index: u16,
    pub personality: u16,
    pub splice_fd_in: i32,
    pub pad: [u64; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Cqe {
    pub user_data: u64,
    pub res: i32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SqRingOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    pub flags: u32,
    pub dropped: u32,
    pub array: u32,
    pub resv1: u32,
    pub user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CqRingOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    pub overflow: u32,
    pub cqes: u32,
    pub flags: u32,
    pub resv1: u32,
    pub user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Params {
    pub sq_entries: u32,
    pub cq_entries: u32,
    pub flags: u32,
    pub sq_thread_cpu: u32,
    pub sq_thread_idle: u32,
    pub features: u32,
    pub wq_fd: u32,
    pub resv: [u32; 3],
    pub sq_off: SqRingOffsets,
    pub cq_off: CqRingOffsets,
}

const _: () = assert!(std::mem::size_of::<Sqe>() == 64);
const _: () = assert!(std::mem::size_of::<Cqe>() == 16);
const _: () = assert!(std::mem::size_of::<Params>() == 120);
