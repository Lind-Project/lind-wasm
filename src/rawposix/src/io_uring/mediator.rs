//! The thread that sits between a cage-facing ring and a host kernel ring.
//!
//! It takes SQEs from the cage ring, checks them, translates virtual fds and
//! guest addresses, and submits them to the kernel ring. Kernel completions are
//! moved back to the cage ring as they arrive.

use super::abi::*;
use super::ring::CageRing;
use super::Shared;
use cage::signal::signal::lind_send_signal;
use io_uring::{opcode, squeue, types, IoUring};
use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use sysdefs::constants::lind_platform_const::FDKIND_KERNEL;
use sysdefs::constants::Errno;

/// Upper bound on the number of iovecs in one operation (`UIO_MAXIOV`).
const MAX_IOV: u32 = 1024;
/// Marks the kernel user_data of cancellations issued by the mediator itself.
const INTERNAL: u64 = 1 << 63;
/// Poll period while completions are waiting for room in the cage's CQ.
const BACKLOG_POLL_MS: i32 = 2;
/// Read/write flags cages may pass through: HIPRI, DSYNC, SYNC, NOWAIT, APPEND.
const RWF_SUPPORTED: u32 = 0x1f;

pub enum Command {
    /// Consume up to `to_submit` SQEs on behalf of `cageid`.
    Submit {
        cageid: u64,
        to_submit: u32,
        reply: Sender<Result<u32, Errno>>,
    },
    /// Move any backlogged completions into the cage's CQ.
    Flush { reply: Sender<()> },
    /// Cancel and wait for everything that uses the memory of `cageid`.
    CancelCage { cageid: u64, reply: Sender<()> },
    /// The last fd referring to the ring was closed.
    Shutdown,
}

struct Op {
    cageid: u64,
    user_data: u64,
    opcode: u8,
    // Host iovecs of vectored operations; the kernel may read them until the
    // operation completes.
    _iovecs: Vec<libc::iovec>,
}

// SAFETY: the iovecs are only pointers into cage memory, which the mediator
// never dereferences; an `Op` can move to the mediator thread with its ring.
unsafe impl Send for Op {}

/// A validated SQE, ready for the kernel ring.
struct Prepared {
    entry: squeue::Entry,
    op: Op,
}

pub struct Mediator {
    shared: Arc<Shared>,
    kernel: IoUring,
    commands: Receiver<Command>,
    sq_head: u32,
    cq_tail: u32,
    next_id: u64,
    inflight: HashMap<u64, Op>,
    backlog: VecDeque<Cqe>,
}

impl Mediator {
    pub fn new(shared: Arc<Shared>, commands: Receiver<Command>) -> std::io::Result<Self> {
        // The kernel CQ has room for every in-flight operation plus the
        // mediator's own cancellations, so it never overflows.
        let kernel = IoUring::builder()
            .setup_cqsize(shared.ring.cq_entries * 2)
            .build(shared.ring.sq_entries)?;
        Ok(Self {
            shared,
            kernel,
            commands,
            sq_head: 0,
            cq_tail: 0,
            next_id: 1,
            inflight: HashMap::new(),
            backlog: VecDeque::new(),
        })
    }

    fn ring(&self) -> &CageRing {
        &self.shared.ring
    }

    pub fn run(mut self) {
        let kernel_fd = self.kernel.as_raw_fd();
        let doorbell = self.shared.doorbell.as_raw_fd();
        loop {
            let timeout = if self.backlog.is_empty() {
                -1
            } else {
                BACKLOG_POLL_MS
            };
            wait_readable(&[doorbell, kernel_fd], timeout);
            let mut value = 0u64;
            unsafe { libc::read(doorbell, (&mut value as *mut u64).cast(), 8) };

            self.reap();
            while let Ok(command) = self.commands.try_recv() {
                match command {
                    Command::Submit {
                        cageid,
                        to_submit,
                        reply,
                    } => {
                        let result = self.submit(cageid, to_submit);
                        // Operations that completed inline are visible to the
                        // cage before its io_uring_enter returns.
                        self.reap();
                        let _ = reply.send(result);
                    }
                    Command::Flush { reply } => {
                        self.reap();
                        let _ = reply.send(());
                    }
                    Command::CancelCage { cageid, reply } => {
                        self.cancel(|op| op.cageid == cageid);
                        let _ = reply.send(());
                    }
                    Command::Shutdown => {
                        self.cancel(|_| true);
                        super::unregister(self.ring().fd());
                        // Anyone still waiting on a reply sees it dropped;
                        // nothing is in flight anymore.
                        return;
                    }
                }
            }
        }
    }

    /// Collects kernel completions and publishes as many as fit to the cage.
    fn reap(&mut self) {
        loop {
            let next = self.kernel.completion().next();
            let Some(cqe) = next else { break };
            let Some(op) = self.inflight.remove(&cqe.user_data()) else {
                continue;
            };
            let res = cqe.result();
            if res == -libc::EPIPE && matches!(op.opcode, OP_WRITE | OP_WRITEV) {
                lind_send_signal(op.cageid, libc::SIGPIPE);
            }
            self.complete(op.user_data, res);
        }
        self.publish();
    }

    fn complete(&mut self, user_data: u64, res: i32) {
        self.backlog.push_back(Cqe {
            user_data,
            res,
            flags: 0,
        });
    }

    fn publish(&mut self) {
        let mut posted = false;
        while let Some(&cqe) = self.backlog.front() {
            if !self.shared.ring.post(&mut self.cq_tail, cqe) {
                break;
            }
            self.backlog.pop_front();
            posted = true;
        }
        self.ring().set_overflow_flag(!self.backlog.is_empty());
        if posted {
            let _guard = self.shared.lock.lock();
            self.shared.completed.notify_all();
        }
    }

    fn submit(&mut self, cageid: u64, to_submit: u32) -> Result<u32, Errno> {
        let available = self.ring().sq_pending(self.sq_head).min(to_submit);
        let mut consumed = 0;
        while consumed < available {
            // A chain of linked SQEs is submitted as a unit.
            let mut chain = Vec::new();
            let mut taken = 0;
            while consumed + taken < available {
                let sqe = self.ring().sqe(self.sq_head.wrapping_add(taken));
                taken += 1;
                let Some(sqe) = sqe else {
                    self.ring().add_dropped();
                    break;
                };
                chain.push(sqe);
                if sqe.flags & (SQE_IO_LINK | SQE_IO_HARDLINK) == 0 {
                    break;
                }
            }

            // Stop while the cage is not keeping up with completions.
            let pending = self.inflight.len() + self.backlog.len();
            if pending > 0 && pending + chain.len() > self.ring().cq_entries as usize {
                if consumed == 0 {
                    return Err(Errno::EBUSY);
                }
                break;
            }

            self.submit_chain(cageid, &chain);
            consumed += taken;
            self.sq_head = self.sq_head.wrapping_add(taken);
            self.ring().set_sq_head(self.sq_head);
        }
        Ok(consumed)
    }

    fn submit_chain(&mut self, cageid: u64, chain: &[Sqe]) {
        let prepared: Vec<Result<Prepared, Errno>> =
            chain.iter().map(|sqe| self.prepare(cageid, sqe)).collect();

        // One bad member fails the whole chain before any of it runs.
        if prepared.iter().any(Result::is_err) {
            for (sqe, result) in chain.iter().zip(prepared) {
                let errno = result.err().unwrap_or(Errno::ECANCELED);
                self.complete(sqe.user_data, -(errno as i32));
            }
            return;
        }

        let mut entries = Vec::with_capacity(chain.len());
        let mut ids = Vec::with_capacity(chain.len());
        for Prepared { entry, op } in prepared.into_iter().flatten() {
            let id = self.next_id;
            self.next_id += 1;
            entries.push(entry.user_data(id));
            ids.push(id);
            self.inflight.insert(id, op);
        }
        if self.push(&entries).is_err() {
            for id in ids {
                if let Some(op) = self.inflight.remove(&id) {
                    self.complete(op.user_data, -(Errno::EAGAIN as i32));
                }
            }
        }
    }

    /// Submits `entries`, which must fit in the (otherwise empty) kernel SQ.
    fn push(&mut self, entries: &[squeue::Entry]) -> std::io::Result<()> {
        // SAFETY: buffers and iovecs referenced by the entries stay alive until
        // completion; see `Op` and `cancel`.
        unsafe { self.kernel.submission().push_multiple(entries) }
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EAGAIN))?;
        loop {
            match self.kernel.submit() {
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => continue,
                result => return result.map(drop),
            }
        }
    }

    fn prepare(&self, cageid: u64, sqe: &Sqe) -> Result<Prepared, Errno> {
        if sqe.flags & !SQE_SUPPORTED_FLAGS != 0
            || sqe.ioprio != 0
            || sqe.buf_index != 0
            || sqe.personality != 0
            || sqe.splice_fd_in != 0
        {
            return Err(Errno::EINVAL);
        }
        let mut iovecs = Vec::new();
        let entry = match sqe.opcode {
            OP_NOP => opcode::Nop::new().build(),
            OP_READ | OP_WRITE => {
                if sqe.rw_flags & !RWF_SUPPORTED != 0 {
                    return Err(Errno::EINVAL);
                }
                let fd = target_fd(cageid, sqe.fd)?;
                let prot = buffer_prot(sqe.opcode);
                let buf = translate(cageid, sqe.addr, sqe.len as usize, prot)?;
                if sqe.opcode == OP_READ {
                    opcode::Read::new(fd, buf as *mut u8, sqe.len)
                        .offset(sqe.off)
                        .rw_flags(sqe.rw_flags as _)
                        .build()
                } else {
                    opcode::Write::new(fd, buf as *const u8, sqe.len)
                        .offset(sqe.off)
                        .rw_flags(sqe.rw_flags as _)
                        .build()
                }
            }
            OP_READV | OP_WRITEV => {
                if sqe.rw_flags & !RWF_SUPPORTED != 0 || sqe.len > MAX_IOV {
                    return Err(Errno::EINVAL);
                }
                let fd = target_fd(cageid, sqe.fd)?;
                iovecs = translate_iovecs(cageid, sqe.addr, sqe.len, buffer_prot(sqe.opcode))?;
                // The heap buffer of `iovecs` does not move when it is stored in `Op`.
                let ptr = iovecs.as_ptr();
                if sqe.opcode == OP_READV {
                    opcode::Readv::new(fd, ptr, sqe.len)
                        .offset(sqe.off)
                        .rw_flags(sqe.rw_flags as _)
                        .build()
                } else {
                    opcode::Writev::new(fd, ptr, sqe.len)
                        .offset(sqe.off)
                        .rw_flags(sqe.rw_flags as _)
                        .build()
                }
            }
            OP_FSYNC => {
                if sqe.rw_flags & !FSYNC_DATASYNC != 0 {
                    return Err(Errno::EINVAL);
                }
                let mut flags = types::FsyncFlags::empty();
                if sqe.rw_flags & FSYNC_DATASYNC != 0 {
                    flags = types::FsyncFlags::DATASYNC;
                }
                opcode::Fsync::new(target_fd(cageid, sqe.fd)?)
                    .flags(flags)
                    .build()
            }
            OP_ASYNC_CANCEL => {
                if sqe.rw_flags != 0 {
                    return Err(Errno::EINVAL);
                }
                // `addr` names the target by the cage's user_data. The kernel
                // only knows our ids; 0 is never used, giving ENOENT.
                let target = self
                    .inflight
                    .iter()
                    .find(|(_, op)| op.user_data == sqe.addr)
                    .map_or(0, |(id, _)| *id);
                opcode::AsyncCancel::new(target).build()
            }
            _ => return Err(Errno::EINVAL),
        };

        let mut flags = squeue::Flags::empty();
        if sqe.flags & SQE_IO_DRAIN != 0 {
            flags |= squeue::Flags::IO_DRAIN;
        }
        if sqe.flags & SQE_IO_LINK != 0 {
            flags |= squeue::Flags::IO_LINK;
        }
        if sqe.flags & SQE_IO_HARDLINK != 0 {
            flags |= squeue::Flags::IO_HARDLINK;
        }
        if sqe.flags & SQE_ASYNC != 0 {
            flags |= squeue::Flags::ASYNC;
        }
        Ok(Prepared {
            entry: entry.flags(flags),
            op: Op {
                cageid,
                user_data: sqe.user_data,
                opcode: sqe.opcode,
                _iovecs: iovecs,
            },
        })
    }

    /// Cancels the matching operations and waits until the kernel is done with
    /// them, so that their buffers can be released.
    fn cancel(&mut self, matches: impl Fn(&Op) -> bool) {
        let kernel_fd = self.kernel.as_raw_fd();
        let mut rounds = 0u32;
        loop {
            self.reap();
            let ids: Vec<u64> = self
                .inflight
                .iter()
                .filter(|(_, op)| matches(op))
                .map(|(id, _)| *id)
                .collect();
            if ids.is_empty() {
                return;
            }
            // Retried periodically: an operation can be uncancellable for a
            // moment while a kernel worker picks it up.
            if rounds.is_multiple_of(10) {
                for id in ids.iter().take(self.ring().sq_entries as usize) {
                    let entry = opcode::AsyncCancel::new(*id)
                        .build()
                        .user_data(INTERNAL | id);
                    let _ = self.push(&[entry]);
                }
            }
            rounds = rounds.wrapping_add(1);
            wait_readable(&[kernel_fd], 10);
        }
    }
}

fn wait_readable(fds: &[RawFd], timeout_ms: i32) {
    let mut pollfds: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // EINTR and spurious wakeups are handled by the callers' loops.
    unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as _, timeout_ms) };
}

fn target_fd(cageid: u64, vfd: i32) -> Result<types::Fd, Errno> {
    let vfd = u64::try_from(vfd).map_err(|_| Errno::EBADF)?;
    match fdtables::translate_virtual_fd(cageid, vfd) {
        Ok(entry) if entry.fdkind == FDKIND_KERNEL => Ok(types::Fd(entry.underfd as i32)),
        _ => Err(Errno::EBADF),
    }
}

/// Access the buffer of an operation needs: reads write into it.
fn buffer_prot(opcode: u8) -> i32 {
    if matches!(opcode, OP_READ | OP_READV) {
        libc::PROT_WRITE
    } else {
        libc::PROT_READ
    }
}

/// Converts a guest buffer to a host address, checking that the cage has it
/// mapped with `prot`.
fn translate(cageid: u64, addr: u64, len: usize, prot: i32) -> Result<u64, Errno> {
    if len == 0 {
        return Ok(0);
    }
    // Wasm linear memory is mapped from address 0, but NULL is still a fault.
    if addr == 0 {
        return Err(Errno::EFAULT);
    }
    cage::check_and_convert_addr_ext(cageid, addr, len, prot)
}

fn translate_iovecs(
    cageid: u64,
    addr: u64,
    count: u32,
    prot: i32,
) -> Result<Vec<libc::iovec>, Errno> {
    if count == 0 {
        return Ok(Vec::new());
    }
    // `struct iovec` is 16 bytes in both ABIs. In wasm32 the pointer and the
    // length are 4 bytes each, followed by 4 bytes of padding.
    let wide = cage::get_cage(cageid)
        .map(|c| c.vmmap.read().user_addr_bit_width == cage::VmmapBitWidth::Vmmap64Bit)
        .ok_or(Errno::EFAULT)?;
    let array = translate(cageid, addr, count as usize * 16, libc::PROT_READ)? as *const u8;
    (0..count as usize)
        .map(|i| {
            // SAFETY: the array was just checked to be readable.
            let (base, len) = unsafe {
                let entry = array.add(i * 16);
                if wide {
                    (
                        entry.cast::<u64>().read_unaligned(),
                        entry.add(8).cast::<u64>().read_unaligned(),
                    )
                } else {
                    (
                        entry.cast::<u32>().read_unaligned() as u64,
                        entry.add(8).cast::<u32>().read_unaligned() as u64,
                    )
                }
            };
            let len = usize::try_from(len).map_err(|_| Errno::EINVAL)?;
            Ok(libc::iovec {
                iov_base: translate(cageid, base, len, prot)? as *mut libc::c_void,
                iov_len: len,
            })
        })
        .collect()
}
