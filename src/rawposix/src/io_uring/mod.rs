//! io_uring for cages.
//!
//! Each ring a cage creates is made of two pairs of queues and a thread:
//!
//! ```text
//!   cage  <-- SQ/CQ in a memfd -->  mediator thread  <-- SQ/CQ -->  host kernel
//! ```
//!
//! The cage never sees the kernel ring. Its ring has the Linux ABI, so programs
//! map the ring fd and use it as usual, but every SQE is checked and translated
//! (virtual fd, guest addresses) by the mediator before it reaches the kernel.

mod abi;
mod mediator;
mod ring;

use abi::*;
use cage::signal::signal::thread_check_trigger;
use mediator::{Command, Mediator};
use parking_lot::{Condvar, Mutex};
use ring::CageRing;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, LazyLock, Once};
use std::time::Duration;
use sysdefs::constants::err_const::{syscall_error, Errno};
use sysdefs::constants::lind_platform_const::FDKIND_IOURING;
use typemap::datatype_conversion::*;

const MAX_SQ_ENTRIES: u32 = 4096;
const MAX_CQ_ENTRIES: u32 = 2 * MAX_SQ_ENTRIES;
/// Rings that may exist at once across all cages; each costs a host thread.
const MAX_RINGS: usize = 256;

/// State shared between a ring's mediator thread and the cages using it.
pub(crate) struct Shared {
    ring: CageRing,
    /// eventfd that wakes the mediator when a command is queued.
    doorbell: OwnedFd,
    lock: Mutex<()>,
    /// Signalled when completions are posted.
    completed: Condvar,
}

#[derive(Clone)]
struct Handle {
    shared: Arc<Shared>,
    commands: Sender<Command>,
}

impl Handle {
    /// Queues a command. Fails if the ring has shut down.
    fn send(&self, command: Command) -> Result<(), Errno> {
        self.commands.send(command).map_err(|_| Errno::EBADF)?;
        let one = 1u64;
        unsafe {
            libc::write(
                self.shared.doorbell.as_raw_fd(),
                (&one as *const u64).cast(),
                8,
            )
        };
        Ok(())
    }
}

/// Live rings, keyed by the fd of their memfd (the `underfd` in fdtables).
static RINGS: LazyLock<Mutex<HashMap<RawFd, Handle>>> = LazyLock::new(Default::default);

fn unregister(underfd: RawFd) {
    RINGS.lock().remove(&underfd);
}

fn lookup(underfd: u64) -> Option<Handle> {
    RINGS.lock().get(&(underfd as RawFd)).cloned()
}

/// Runs when the last virtual fd referring to a ring is closed. This can be
/// called with fdtables locks held, so it must not wait for the mediator.
fn close_ring(entry: fdtables::FDTableEntry, _count: u64) -> Result<(), i32> {
    if let Some(handle) = lookup(entry.underfd) {
        let _ = handle.send(Command::Shutdown);
    }
    Ok(())
}

/// Cancels the operations that use the memory of `cageid` and waits until the
/// kernel is done with them. Must be called before that memory is released.
pub fn cancel_cage(cageid: u64) {
    let handles: Vec<Handle> = RINGS.lock().values().cloned().collect();
    for handle in handles {
        let (reply, done) = channel();
        if handle.send(Command::CancelCage { cageid, reply }).is_ok() {
            // An error means the ring shut down, which cancels everything.
            let _ = done.recv();
        }
    }
}

fn install_hooks() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        fdtables::register_close_handlers(FDKIND_IOURING, fdtables::NULL_FUNC, close_ring);
        cage::set_cage_teardown_hook(cancel_cage);
    });
}

fn create(mut params: Params) -> Result<(Handle, Params), Errno> {
    let Params {
        sq_entries,
        cq_entries,
        flags,
        ..
    } = params;
    if flags & !(SETUP_CQSIZE | SETUP_CLAMP) != 0 || params.resv != [0; 3] || sq_entries == 0 {
        return Err(Errno::EINVAL);
    }
    let clamp = |entries: u32, max: u32| {
        if entries > max && flags & SETUP_CLAMP == 0 {
            Err(Errno::EINVAL)
        } else {
            Ok(entries.min(max).next_power_of_two())
        }
    };
    let sq_entries = clamp(sq_entries, MAX_SQ_ENTRIES)?;
    let cq_entries = if flags & SETUP_CQSIZE != 0 {
        if cq_entries == 0 {
            return Err(Errno::EINVAL);
        }
        clamp(cq_entries, MAX_CQ_ENTRIES)?
    } else {
        sq_entries * 2
    };
    if cq_entries < sq_entries {
        return Err(Errno::EINVAL);
    }

    let ring = CageRing::new(sq_entries, cq_entries).map_err(|_| Errno::ENOMEM)?;
    let doorbell = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if doorbell < 0 {
        return Err(Errno::EMFILE);
    }
    let shared = Arc::new(Shared {
        ring,
        doorbell: unsafe { OwnedFd::from_raw_fd(doorbell) },
        lock: Mutex::new(()),
        completed: Condvar::new(),
    });
    let (commands, receiver) = channel();
    let handle = Handle {
        shared: shared.clone(),
        commands,
    };

    // Held while spawning so that the limit cannot be exceeded.
    let mut rings = RINGS.lock();
    if rings.len() >= MAX_RINGS {
        return Err(Errno::ENOMEM);
    }
    // ENOSYS here means the host kernel has io_uring disabled.
    let mediator = Mediator::new(shared, receiver).map_err(|e| match e.raw_os_error() {
        Some(libc::ENOSYS) | Some(libc::EPERM) => Errno::ENOSYS,
        _ => Errno::ENOMEM,
    })?;
    std::thread::Builder::new()
        .name("lind-io_uring".into())
        .spawn(move || mediator.run())
        .map_err(|_| Errno::EAGAIN)?;
    rings.insert(handle.shared.ring.fd(), handle.clone());

    params = Params {
        sq_entries,
        cq_entries,
        flags,
        features: FEAT_NODROP | FEAT_SUBMIT_STABLE | FEAT_RW_CUR_POS,
        sq_off: SqRingOffsets {
            head: SQ_HEAD as u32,
            tail: SQ_TAIL as u32,
            ring_mask: SQ_RING_MASK as u32,
            ring_entries: SQ_RING_ENTRIES as u32,
            flags: SQ_FLAGS as u32,
            dropped: SQ_DROPPED as u32,
            array: SQ_ARRAY as u32,
            ..Default::default()
        },
        cq_off: CqRingOffsets {
            head: CQ_HEAD as u32,
            tail: CQ_TAIL as u32,
            ring_mask: CQ_RING_MASK as u32,
            ring_entries: CQ_RING_ENTRIES as u32,
            overflow: CQ_OVERFLOW as u32,
            cqes: CQ_CQES as u32,
            flags: CQ_FLAGS as u32,
            ..Default::default()
        },
        ..params
    };
    Ok((handle, params))
}

/// Linux reference: https://man7.org/linux/man-pages/man2/io_uring_setup.2.html
///
/// Only `IORING_SETUP_CQSIZE` and `IORING_SETUP_CLAMP` are supported.
///
/// ## Returns
/// A new ring file descriptor (close-on-exec), or a negative errno.
pub extern "C" fn io_uring_setup_syscall(
    cageid: u64,
    entries_arg: u64,
    entries_cageid: u64,
    params_arg: u64,
    params_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!("io_uring_setup_syscall: unused arguments contain unexpected values -- security violation");
    }
    let error = |errno| syscall_error(errno, "io_uring_setup", "failed") as i64;

    let entries = sc_convert_sysarg_to_u32(entries_arg, entries_cageid, cageid);
    if params_arg == 0 {
        return error(Errno::EFAULT);
    }
    let user_params = sc_convert_buf(params_arg, params_cageid, cageid) as *mut Params;
    let mut params = unsafe { user_params.read_unaligned() };
    params.sq_entries = entries;

    install_hooks();
    let (handle, params) = match create(params) {
        Ok(created) => created,
        Err(errno) => return error(errno),
    };
    let underfd = handle.shared.ring.fd() as u64;
    match fdtables::get_unused_virtual_fd(cageid, FDKIND_IOURING, underfd, true, 0) {
        Ok(vfd) => {
            unsafe { user_params.write_unaligned(params) };
            vfd as i64
        }
        Err(_) => {
            let _ = handle.send(Command::Shutdown);
            error(Errno::EMFILE)
        }
    }
}

/// Linux reference: https://man7.org/linux/man-pages/man2/io_uring_enter.2.html
///
/// Only `IORING_ENTER_GETEVENTS` is supported, without a signal mask.
///
/// ## Returns
/// The number of SQEs consumed, or a negative errno.
pub extern "C" fn io_uring_enter_syscall(
    cageid: u64,
    fd_arg: u64,
    _fd_cageid: u64,
    to_submit_arg: u64,
    to_submit_cageid: u64,
    min_complete_arg: u64,
    min_complete_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    sig_arg: u64,
    _sig_cageid: u64,
    _sigsz_arg: u64,
    _sigsz_cageid: u64,
) -> i64 {
    let error = |errno| syscall_error(errno, "io_uring_enter", "failed") as i64;
    let to_submit = sc_convert_sysarg_to_u32(to_submit_arg, to_submit_cageid, cageid);
    let min_complete = sc_convert_sysarg_to_u32(min_complete_arg, min_complete_cageid, cageid);
    let flags = sc_convert_sysarg_to_u32(flags_arg, flags_cageid, cageid);

    let handle = match fdtables::translate_virtual_fd(cageid, fd_arg) {
        Ok(entry) if entry.fdkind == FDKIND_IOURING => lookup(entry.underfd),
        Ok(_) => return error(Errno::EOPNOTSUPP),
        Err(_) => None,
    };
    let Some(handle) = handle else {
        return error(Errno::EBADF);
    };
    if flags & !ENTER_GETEVENTS != 0 || sig_arg != 0 {
        return error(Errno::EINVAL);
    }

    let mut submitted = 0;
    if to_submit > 0 {
        let (reply, result) = channel();
        let command = Command::Submit {
            cageid,
            to_submit,
            reply,
        };
        match handle
            .send(command)
            .and_then(|_| result.recv().map_err(|_| Errno::EBADF))
        {
            Ok(Ok(count)) => submitted = count,
            Ok(Err(errno)) | Err(errno) => return error(errno),
        }
    }

    if flags & ENTER_GETEVENTS != 0 && submitted == to_submit {
        let (reply, flushed) = channel();
        if handle.send(Command::Flush { reply }).is_ok() {
            let _ = flushed.recv();
        }
        let shared = &handle.shared;
        let wanted = min_complete.min(shared.ring.cq_entries);
        let mut guard = shared.lock.lock();
        while shared.ring.cq_ready() < wanted {
            // Another thread may close the ring, after which nothing completes.
            if lookup(shared.ring.fd() as u64).is_none() {
                break;
            }
            if thread_check_trigger(cageid) {
                if submitted == 0 {
                    return error(Errno::EINTR);
                }
                break;
            }
            // The timeout bounds how long a signal goes unnoticed.
            shared
                .completed
                .wait_for(&mut guard, Duration::from_millis(5));
        }
    }
    submitted as i64
}

/// Registered buffers, files and the like are not supported.
pub extern "C" fn io_uring_register_syscall(
    _cageid: u64,
    _fd_arg: u64,
    _fd_cageid: u64,
    _opcode_arg: u64,
    _opcode_cageid: u64,
    _arg_arg: u64,
    _arg_cageid: u64,
    _nr_args_arg: u64,
    _nr_args_cageid: u64,
    _arg5: u64,
    _arg5_cageid: u64,
    _arg6: u64,
    _arg6_cageid: u64,
) -> i64 {
    syscall_error(Errno::EINVAL, "io_uring_register", "not supported") as i64
}
