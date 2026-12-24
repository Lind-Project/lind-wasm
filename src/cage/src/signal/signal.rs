use crate::cage::{get_cage, SignalAction};
use crate::runtime::registered_runtime;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::Arc;
use sysdefs::constants::{SA_NODEFER, SA_RESETHAND, SIG_DFL};
use sysdefs::lind_log;

const EPOCH_NORMAL: u64 = 0;
const EPOCH_SIGNAL: u64 = 0xc0ffee;
const EPOCH_KILLED: u64 = 0xdead;

/// Wasmtime must keep its epoch pointer valid and permit cross-thread access
/// until it unregisters. Native registrations retain their atomic epoch while
/// concurrent Core operations hold the entry.
#[derive(Debug)]
pub enum EpochHandler {
    Wasm(AtomicPtr<u64>),
    Native {
        epoch: Arc<AtomicU64>,
        interrupt_host_syscalls: bool,
    },
}

impl EpochHandler {
    fn can_interrupt_host_syscalls(&self) -> bool {
        match self {
            Self::Wasm(_) => true,
            Self::Native {
                interrupt_host_syscalls,
                ..
            } => *interrupt_host_syscalls,
        }
    }

    fn get(&self) -> Option<u64> {
        match self {
            Self::Native { epoch, .. } => Some(epoch.load(Ordering::Acquire)),
            Self::Wasm(ptr) => {
                let ptr = ptr.load(Ordering::Acquire);
                if ptr.is_null() {
                    None
                } else {
                    // Wasmtime keeps its epoch memory alive until it unregisters.
                    Some(unsafe { *ptr })
                }
            }
        }
    }

    fn set_signal(&self) -> bool {
        match self {
            Self::Native { epoch, .. } => {
                let _ = epoch.compare_exchange(
                    EPOCH_NORMAL,
                    EPOCH_SIGNAL,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                true
            }
            Self::Wasm(ptr) => {
                let ptr = ptr.load(Ordering::Acquire);
                if ptr.is_null() {
                    return false;
                }
                unsafe {
                    if *ptr != EPOCH_KILLED {
                        *ptr = EPOCH_SIGNAL;
                    }
                }
                true
            }
        }
    }

    fn set_killed(&self) -> bool {
        match self {
            Self::Native { epoch, .. } => epoch.store(EPOCH_KILLED, Ordering::Release),
            Self::Wasm(ptr) => {
                let ptr = ptr.load(Ordering::Acquire);
                if ptr.is_null() {
                    return false;
                }
                unsafe { *ptr = EPOCH_KILLED };
            }
        }
        true
    }

    fn reset_signal(&self) -> bool {
        match self {
            Self::Native { epoch, .. } => {
                let _ = epoch.compare_exchange(
                    EPOCH_SIGNAL,
                    EPOCH_NORMAL,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                true
            }
            Self::Wasm(ptr) => {
                let ptr = ptr.load(Ordering::Acquire);
                if ptr.is_null() {
                    return false;
                }
                unsafe {
                    if *ptr == EPOCH_SIGNAL {
                        *ptr = EPOCH_NORMAL;
                    }
                }
                true
            }
        }
    }
}

// switch the epoch of the main thread of the cage to "signal" state
// thread safety: this function could possibly be invoked by multiple threads of the same cage
pub fn signal_epoch_trigger(cageid: u64) {
    let main_threadid = match get_cage(cageid) {
        Some(cage) => *cage.main_threadid.read(),
        None => {
            lind_log!("signal_epoch_trigger: cage {} not found", cageid);

            return;
        }
    };
    signal_epoch_trigger_thread(cageid, main_threadid as u64);
}

// switch the epoch of the given thread of the cage to "signal" state
pub fn signal_epoch_trigger_thread(cageid: u64, thread_id: u64) {
    #[cfg(feature = "disable_signals")]
    return;

    #[cfg(not(feature = "disable_signals"))]
    {
        let cage = match get_cage(cageid) {
            Some(c) => c,
            None => {
                lind_log!("signal_epoch_trigger_thread: cage {} not found", cageid);

                return;
            }
        };

        let epoch_handler = match cage.epoch_handler.get(&(thread_id as i32)) {
            Some(h) => h,
            None => {
                lind_log!(
                    "signal_epoch_trigger_thread: epoch_handler for thread {} not found",
                    thread_id
                );

                return;
            }
        };
        if !epoch_handler.set_signal() {
            lind_log!(
                "signal_epoch_trigger_thread: epoch pointer for thread {} is null",
                thread_id
            );

            return;
        }
        // Release the epoch_handler guard before touching the zombies mutex so
        // we never hold them in the opposite order from waitpid (which holds
        // `zombies` while calling signal_check_trigger).
        drop(epoch_handler);

        // Wake up a thread blocked in wait() / waitpid() so it can return EINTR
        // and let the signal be handled. The lock is taken so the wake-up cannot
        // be lost between the waiter's check and its call to wait().
        let _zombies = cage.zombies.lock();
        cage.wait_cond.notify_all();
    }
}

/// Notify a thread only while an unblocked signal remains pending. The write
/// guard serializes this update with enqueueing and the delivery-side reset.
pub fn signal_epoch_refresh_thread(cageid: u64, thread_id: u64) -> bool {
    #[cfg(feature = "disable_signals")]
    {
        let _ = (cageid, thread_id);
        return false;
    }

    #[cfg(not(feature = "disable_signals"))]
    {
        let Some(cage) = get_cage(cageid) else {
            lind_log!("signal_epoch_refresh_thread: cage {} not found", cageid);
            return false;
        };
        let pending = cage.pending_signals.write();
        let blocked = cage.sigset.load(Ordering::Acquire);
        if !pending
            .iter()
            .any(|&signo| blocked & convert_signal_mask(signo) == 0)
        {
            return false;
        }
        signal_epoch_trigger_thread(cageid, thread_id);
        true
    }
}

/// Clear a handled signal without losing a concurrent enqueue or a kill.
pub fn signal_epoch_reset_if_no_pending(cageid: u64) {
    let Some(cage) = get_cage(cageid) else {
        lind_log!("signal_epoch_reset_if_no_pending: cage {} not found", cageid);
        return;
    };
    let pending = cage.pending_signals.read();
    let blocked = cage.sigset.load(Ordering::Acquire);
    if !pending
        .iter()
        .any(|&signo| blocked & convert_signal_mask(signo) == 0)
    {
        signal_epoch_reset(cageid);
    }
}

/// Claim cage-wide exit and publish its status before a competing call returns.
/// An earlier recorded status is preserved.
pub fn try_initiate_exit_group(cageid: u64, status: crate::cage::ExitStatus) -> bool {
    match get_cage(cageid) {
        Some(cage) => {
            let mut final_status = cage.final_exit_status.write();
            if cage
                .exit_group_initiated
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return false;
            }
            if final_status.is_none() {
                *final_status = Some(status);
            }
            true
        }
        None => false, // cage already gone
    }
}

// switch the epoch of all threads of the cage to "killed" state except the caller
// thread safety: this function could be invoked by any thread of the cage (e.g. exit_group)
pub fn epoch_kill_all(cageid: u64, caller_tid: i32) {
    #[cfg(feature = "disable_signals")]
    {
        let _ = (cageid, caller_tid);
        return;
    }

    #[cfg(not(feature = "disable_signals"))]
    {
        let cage = match get_cage(cageid) {
            Some(c) => c,
            None => {
                lind_log!(
                    "epoch_kill_all: cage {} not found for thread {}",
                    cageid,
                    caller_tid
                );

                return;
            }
        };

        // Set EPOCH_KILLED on every thread except the caller.
        for entry in cage.epoch_handler.iter() {
            if entry.key() == &caller_tid {
                continue;
            }
            let epoch_handler = entry.value();
            if !epoch_handler.set_killed() {
                lind_log!(
                    "epoch_kill_all: epoch pointer for thread {} is null",
                    entry.key()
                );

                continue;
            }
        }

        // Interrupt blocked host syscalls only for registrations that permit it.
        interrupt_registered_threads(&cage);

        // A thread blocked in wait() / waitpid() sleeps on a condition variable,
        // which is not interrupted by SIGUSR2. Wake it explicitly so it observes
        // EPOCH_KILLED via signal_check_trigger and unwinds.
        {
            let _zombies = cage.zombies.lock();
            cage.wait_cond.notify_all();
        }
    }
}

fn interrupt_registered_threads(cage: &crate::cage::Cage) {
    let my_tid = unsafe { libc::syscall(libc::SYS_gettid) };
    for entry in cage.os_tid_map.iter() {
        let os_tid = *entry.value();
        let can_interrupt = cage
            .epoch_handler
            .get(entry.key())
            .is_some_and(|epoch| epoch.can_interrupt_host_syscalls());
        if os_tid != my_tid && can_interrupt {
            unsafe {
                libc::syscall(libc::SYS_tkill, os_tid as i32, libc::SIGUSR2);
            }
        }
    }
}

// get the current epoch state of the thread
// thread safety: this function will only be invoked by main thread of the cage
fn get_epoch_state(cageid: u64, thread_id: u64) -> u64 {
    #[cfg(feature = "disable_signals")]
    return EPOCH_NORMAL;

    #[cfg(not(feature = "disable_signals"))]
    {
        let cage = match get_cage(cageid) {
            Some(c) => c,
            None => {
                lind_log!(
                    "get_epoch_state: cage {} not found for thread {}",
                    cageid,
                    thread_id
                );

                return EPOCH_KILLED;
            }
        };
        let epoch_handler = match cage.epoch_handler.get(&(thread_id as i32)) {
            Some(h) => h,
            None => {
                lind_log!(
                    "get_epoch_state: epoch_handler for thread {} not found",
                    thread_id
                );

                return EPOCH_KILLED;
            }
        };
        let Some(epoch) = epoch_handler.get() else {
            lind_log!(
                "get_epoch_state: epoch pointer for thread {} is null",
                thread_id
            );

            return EPOCH_KILLED;
        };
        epoch
    }
}

// check the specified thread with specified cage is in "killed" state
// thread safety: this function could possibly be invoked by multiple threads of the same cage
pub fn thread_check_killed(cageid: u64, thread_id: u64) -> bool {
    #[cfg(feature = "disable_signals")]
    return false;

    #[cfg(not(feature = "disable_signals"))]
    {
        let cage = match get_cage(cageid) {
            Some(c) => c,
            None => {
                lind_log!(
                    "thread_check_killed: cage {} not found for thread {}",
                    cageid,
                    thread_id
                );

                return true;
            }
        };
        let epoch_handler = match cage.epoch_handler.get(&(thread_id as i32)) {
            Some(h) => h,
            None => {
                lind_log!(
                    "thread_check_killed: epoch_handler for thread {} not found",
                    thread_id
                );

                return true;
            }
        };
        let Some(epoch) = epoch_handler.get() else {
            lind_log!(
                "thread_check_killed: epoch pointer for thread {} is null",
                thread_id
            );

            return true;
        };
        epoch == EPOCH_KILLED
    }
}

/// Wait until all threads in the cage except the calling thread have exited.
///
/// Used by exit_group: the exiting thread calls `epoch_kill_all` to mark all
/// other threads for death, then waits here until they've all unwound via
/// asyncify and removed themselves from `epoch_handler`.
///
/// Threads blocked in host syscalls may be interrupted if their runtime
/// registered that as safe. Cooperative threads must return on their own.
pub fn wait_all_threads_exited(cageid: u64, _except_tid: u64) {
    let cage = match get_cage(cageid) {
        Some(c) => c,
        None => {
            lind_log!(
                "wait_all_threads_exited: cage {} not found for thread {}",
                cageid,
                _except_tid
            );

            return;
        }
    };
    loop {
        if cage.epoch_handler.len() <= 1 {
            return;
        }

        // A thread might re-enter a blocking call before it sees the kill.
        interrupt_registered_threads(&cage);

        std::thread::yield_now();
    }
}

// reset the epoch of the main thread of the cage to "normal" state
// usually invoked when all the pending signals are handled for the cage
// thread safety: this function will only be invoked by main thread of the cage
pub fn signal_epoch_reset(cageid: u64) {
    #[cfg(feature = "disable_signals")]
    return;

    #[cfg(not(feature = "disable_signals"))]
    {
        let cage = match get_cage(cageid) {
            Some(c) => c,
            None => {
                lind_log!("signal_epoch_reset: cage {} not found", cageid);

                return;
            }
        };

        let threadid_guard = cage.main_threadid.read();
        let main_threadid = *threadid_guard;
        let epoch_handler = match cage.epoch_handler.get(&main_threadid) {
            Some(h) => h,
            None => {
                lind_log!(
                    "signal_epoch_reset: epoch_handler for thread {} not found",
                    main_threadid
                );

                return;
            }
        };
        if !epoch_handler.reset_signal() {
            lind_log!(
                "signal_epoch_reset: epoch pointer for thread {} is null",
                main_threadid
            );

            return;
        }
    }
}

// manually check if the epoch is not in "normal" state
// useful if we want to do our own epoch check in host
// thread safety: this function will only be invoked by main thread of the cage
pub fn signal_check_trigger(cageid: u64) -> bool {
    #[cfg(feature = "disable_signals")]
    return false;

    #[cfg(not(feature = "disable_signals"))]
    {
        let cage = match get_cage(cageid) {
            Some(c) => c,
            None => {
                lind_log!("signal_check_trigger: cage {} not found", cageid);

                return false;
            }
        };

        let threadid_guard = cage.main_threadid.read();
        let main_threadid = *threadid_guard;

        let epoch_handler = match cage.epoch_handler.get(&main_threadid) {
            Some(h) => h,
            None => {
                lind_log!(
                    "signal_check_trigger: epoch_handler for thread {} not found",
                    main_threadid
                );

                return false;
            }
        };
        let Some(epoch) = epoch_handler.get() else {
            lind_log!(
                "signal_check_trigger: epoch pointer for thread {} is null",
                main_threadid
            );

            return false;
        };
        epoch > EPOCH_NORMAL
    }
}

// check if the signal of the cage is in blocked state
// thread safety: this function will only be invoked by main thread of the cage
//                but should still work fine if accessed by multiple threads
pub fn signal_check_block(cageid: u64, signo: i32) -> bool {
    let cage = match get_cage(cageid) {
        Some(c) => c,
        None => {
            lind_log!("signal_check_block: cage {} not found", cageid);

            return false;
        }
    };
    let sigset = cage.sigset.load(Ordering::Relaxed);

    // check if the corresponding signal bit is set in sigset
    (sigset & convert_signal_mask(signo)) > 0
}

// retrieve the signal handler for the specified signal of the cage
// if the signal handler does not exist, then return SIG_DFL
// thread safety: this function will only be invoked by main thread of the cage
pub fn signal_get_handler(cageid: u64, signo: i32) -> u64 {
    let cage = match get_cage(cageid) {
        Some(c) => c,
        None => {
            lind_log!("signal_get_handler: cage {} not found", cageid);

            return SIG_DFL as u64;
        }
    };
    let handler = match cage.signalhandler.get(&signo) {
        Some(action_struct) => {
            action_struct.sa_handler // if we have a handler and its not blocked return it
        }
        None => SIG_DFL as u64, // if we dont have a handler return SIG_DFL
    };
    handler
}

// Notify the runtime executing the cage that its pending-signal queue changed:
// a signal was queued, or a queued signal may have become deliverable because
// it was unblocked. Core owns the queue and picks the thread that should
// observe it (currently the main thread). The runtime obtains and delivers
// signals itself through lind_get_first_signal; this call only informs it.
// thread safety: this function could possibly be invoked by multiple threads of the same cage
pub fn lind_notify_signal(cageid: u64) {
    let (runtime_type, main_threadid) = match get_cage(cageid) {
        Some(cage) => (
            cage.runtime_type.load(Ordering::Acquire),
            *cage.main_threadid.read(),
        ),
        None => {
            lind_log!("lind_notify_signal: cage {} not found", cageid);

            return;
        }
    };

    let Some(runtime) = registered_runtime(runtime_type) else {
        lind_log!(
            "lind_notify_signal: no runtime registered for runtime type {}",
            runtime_type
        );

        return;
    };

    if let Err(_err) = runtime.notify_signal(cageid, main_threadid as u32) {
        lind_log!(
            "lind_notify_signal: runtime failed to notify cage {}: {:?}",
            cageid,
            _err
        );
    }
}

// Interrupt the given thread of the cage with SIGUSR2. If the thread is
// blocked in a host syscall (read, write, futex, etc.), this makes the
// syscall return EINTR so the thread can observe its pending signals.
pub fn signal_interrupt_thread(cageid: u64, thread_id: u64) {
    let Some(cage) = get_cage(cageid) else {
        return;
    };
    if !cage
        .epoch_handler
        .get(&(thread_id as i32))
        .is_some_and(|epoch| epoch.can_interrupt_host_syscalls())
    {
        return;
    }
    let os_tid = cage.os_tid_map.get(&(thread_id as i32)).map(|entry| *entry);
    if let Some(os_tid) = os_tid {
        unsafe {
            libc::syscall(libc::SYS_tkill, os_tid as i32, libc::SIGUSR2);
        }
    }
}

// send specified signal to the cage, return value indicates whether the cage exists
// thread safety: this function could possibly be invoked by multiple threads of the same cage
// NOTE: signo MUST be checked to make sure it's valid before passing to this function,
//       otherwise would cause undefined behavior in release build
pub fn lind_send_signal(cageid: u64, signo: i32) -> bool {
    debug_assert!(
        signo > 0 && signo < 32,
        "invalid signal number passed to lind_send_signal"
    );

    if let Some(cage) = get_cage(cageid) {
        // From https://man7.org/linux/man-pages/man2/kill.2.html
        // If sig is 0, then no signal is sent, but existence and permission
        // checks are still performed
        if signo > 0 {
            // if the sent signal has the default disposition and its default behavior is SIG_DFL
            // let's just ignore the signal
            if signal_get_handler(cageid, signo) == SIG_DFL.try_into().unwrap()
                && sysdefs::constants::signal_default_handler_dispatcher(signo)
                    == sysdefs::constants::SignalDefaultHandler::Ignore
            {
                return true;
            }

            {
                let mut pending_signals = cage.pending_signals.write();
                // TODO: currently we are queuing the same signals instead of merging the same signal
                // this is different from linux which always merge the same signal if they havn't been handled yet
                // we queue the signals for now because our epoch based signal implementation could have much longer
                // gap for signal checkings than linux. We need to finally decide whether do the queuing or merging
                // in the future, probably based on some experimental data
                pending_signals.push(signo);
            }

            // Every queued signal is notified. The runtime decides from the
            // bookkeeping whether it is deliverable yet; blocked signals are
            // notified again when they get unblocked.
            lind_notify_signal(cageid);
        }

        true
    } else {
        false
    }
}

pub fn convert_signal_mask(signo: i32) -> u64 {
    (1 << (signo - 1)) as u64
}

/// Install a wait mask while serializing with signal enqueueing and delivery.
/// Signal masks are currently cage-wide, so only one masked wait can be active.
pub fn begin_masked_wait(cageid: u64, mask: u64) -> Result<(), sysdefs::constants::Errno> {
    use sysdefs::constants::Errno;
    let cage = get_cage(cageid).ok_or(Errno::ESRCH)?;
    let pending = cage.pending_signals.write();
    let mut saved = cage.wait_signal_mask.lock();
    if saved.is_some() {
        return Err(Errno::EBUSY);
    }
    let unmaskable = convert_signal_mask(libc::SIGKILL) | convert_signal_mask(libc::SIGSTOP);
    let mask = mask & !unmaskable;
    *saved = Some(cage.sigset.swap(mask, Ordering::AcqRel));
    let deliverable = pending.iter().any(|&signo| mask & convert_signal_mask(signo) == 0);
    drop(saved);
    drop(pending);
    signal_epoch_reset_if_no_pending(cageid);
    if deliverable {
        lind_notify_signal(cageid);
    }
    Ok(())
}

/// Restore immediately unless a pending signal must first run under the wait mask.
pub fn finish_masked_wait(cageid: u64, interrupted: bool) {
    let Some(cage) = get_cage(cageid) else {
        return;
    };
    let pending = cage.pending_signals.write();
    let mut saved = cage.wait_signal_mask.lock();
    let mask = cage.sigset.load(Ordering::Acquire);
    let deliverable = pending.iter().any(|&signo| mask & convert_signal_mask(signo) == 0);
    let restore = !(interrupted && deliverable);
    if restore {
        if let Some(old_mask) = saved.take() {
            cage.sigset.store(old_mask, Ordering::Release);
        }
    }
    drop(saved);
    drop(pending);
    if restore {
        signal_epoch_reset_if_no_pending(cageid);
        if !lind_check_no_pending_signal(cageid) {
            lind_notify_signal(cageid);
        }
    }
}

// retrieve the first unblocked signal in the pending signal list
// returns an optional tuple where the first element is the signal number
// the second element is the signal handler
// and the third element is the signal mask restore callback function
// thread safety: this function will only be invoked by main thread of the cage
pub fn lind_get_first_signal(cageid: u64) -> Option<(i32, u64, Box<dyn Fn(u64)>)> {
    let (signo, action, mask) = lind_take_signal(cageid)?;
    let restorer = Box::new(move |cageid| lind_restore_signal_mask(cageid, mask));
    Some((signo, action.sa_handler, restorer))
}

/// Take a deliverable signal, returning its handler and the mask to restore
/// after the handler returns. The saved mask can travel with a guest frame.
pub fn lind_take_signal(cageid: u64) -> Option<(i32, SignalAction, u64)> {
    let cage = get_cage(cageid)?;
    let mut pending_signals = cage.pending_signals.write();
    let sigset = cage.sigset.load(Ordering::Relaxed);

    // we iterate through signal and retrieve the first unblocked signals in the pending list
    if let Some(index) = pending_signals.iter().position(
        |&signo| (sigset & convert_signal_mask(signo)) == 0, // check if signal is blocked
    ) {
        let restore_mask = cage.wait_signal_mask.lock().take().unwrap_or(sigset);
        // retrieve the signal number
        let signo = pending_signals.remove(index);
        // retrieve the corresponding signal handler
        match cage.signalhandler.get_mut(&signo) {
            Some(mut sigaction) => {
                // if sigprocmask is called during the execution of the signal handler
                // the signal mask will not be perseved once handler is finished

                // by default, we block the same signal during its execution
                let mut mask_self = convert_signal_mask(signo);
                let action = *sigaction;
                // if SA_RESETHAND is set, we reset the signal handler to default for this signal
                if sigaction.sa_flags as u32 & SA_RESETHAND > 0 {
                    sigaction.sa_handler = SIG_DFL as u64;
                }

                // if SA_NODEFER is set, we allow the same signal to interrupt itself
                if sigaction.sa_flags as u32 & SA_NODEFER > 0 {
                    mask_self = 0;
                }
                // temporily update the signal mask
                cage.sigset
                    .fetch_or(sigaction.sa_mask | mask_self, Ordering::Relaxed);

                Some((signo, action, restore_mask))
            }
            None => {
                // retrieve the signal handler
                // if no signal handler is found, SIG_DFL will be returned
                Some((signo, SignalAction::default(), restore_mask))
            }
        }
    } else {
        // if there is no pending unblocked signal, we return None
        None
    }
}

/// Restore the signal mask saved by `lind_take_signal`.
pub fn lind_restore_signal_mask(cageid: u64, mask: u64) {
    if let Some(cage) = get_cage(cageid) {
        cage.sigset.store(mask, Ordering::Relaxed);
    }
}

// check if there is any pending unblocked signals
// return true if no pending unblocked signals are found
// thread safety: this function will only be invoked by main thread of the cage
pub fn lind_check_no_pending_signal(cageid: u64) -> bool {
    let cage = match get_cage(cageid) {
        Some(c) => c,
        None => {
            lind_log!("lind_check_no_pending_signal: cage {} not found", cageid);

            return true;
        }
    };
    let pending_signals = cage.pending_signals.read();

    // iterate through each pending signal
    if let Some(_index) = pending_signals.iter().position(
        // check if the signal is blocked
        |&signo| !signal_check_block(cageid, signo),
    ) {
        false
    } else {
        true
    }
}

// initialize the signal for a new thread
// thread safety: this function could possibly be invoked by multiple threads of the same cage
pub fn lind_signal_init(cageid: u64, epoch_handler: *mut u64, threadid: i32, is_mainthread: bool) {
    register_epoch(
        cageid,
        EpochHandler::Wasm(AtomicPtr::new(epoch_handler)),
        threadid,
        is_mainthread,
    );
}

/// Register a native runtime's epoch and retain it until the thread exits.
/// Set `interrupt_host_syscalls` only when SIGUSR2 is safe for this thread.
pub fn lind_signal_init_native(
    cageid: u64,
    epoch: Arc<AtomicU64>,
    threadid: i32,
    is_mainthread: bool,
    interrupt_host_syscalls: bool,
) {
    register_epoch(
        cageid,
        EpochHandler::Native {
            epoch,
            interrupt_host_syscalls,
        },
        threadid,
        is_mainthread,
    );
}

fn register_epoch(cageid: u64, epoch_handler: EpochHandler, threadid: i32, is_mainthread: bool) {
    let cage = match get_cage(cageid) {
        Some(c) => c,
        None => {
            lind_log!(
                "lind_signal_init: cage {} not found for thread {}",
                cageid,
                threadid
            );

            return;
        }
    };

    // if this is specified as the main thread, then replace the main_threadid field in cage
    if is_mainthread {
        let mut threadid_guard = cage.main_threadid.write();
        *threadid_guard = threadid;
    }
    cage.epoch_handler.insert(threadid, epoch_handler);

    // Store the OS thread ID so epoch_kill_all can send SIGUSR2 to interrupt
    // threads blocked in host syscalls
    let os_tid = unsafe { libc::syscall(libc::SYS_gettid) };
    cage.os_tid_map.insert(threadid, os_tid);
}

// clean up signal stuff for an exited thread
// return true if this is the last thread in the cage, otherwise return false
pub fn lind_thread_exit(cageid: u64, thread_id: u64) -> bool {
    let cage = match get_cage(cageid) {
        Some(c) => c,
        None => {
            lind_log!(
                "lind_thread_exit: cage {} not found for thread {}",
                cageid,
                thread_id
            );
            return false;
        }
    };
    // lock the main threadid until all the related fields including epoch_handler finishes its updating
    let mut threadid_guard = cage.main_threadid.write();
    let main_threadid = *threadid_guard as u64;

    // Save epoch state BEFORE removal (needed for potential migration).
    // Skipped entirely when signals are disabled since the epoch pointer is null.
    #[cfg(not(feature = "disable_signals"))]
    let saved_epoch_state = if thread_id == main_threadid {
        get_epoch_state(cageid, thread_id)
    } else {
        EPOCH_NORMAL
    };

    // Remove self FIRST so the subsequent is_empty() check is definitive:
    // after this point, our entry is gone and any remaining entries belong
    // to threads that have not yet exited.
    cage.epoch_handler.remove(&(thread_id as i32));
    cage.os_tid_map.remove(&(thread_id as i32));

    // If no more threads remain, this is the last thread.
    if cage.epoch_handler.is_empty() {
        return true;
    }

    // Not the last thread.  If this was the main thread, migrate main role.
    if thread_id == main_threadid {
        if let Some(entry) = cage.epoch_handler.iter().next() {
            let id = *entry.key();
            *threadid_guard = id;

            // Migrate epoch state to the new main thread.
            #[cfg(not(feature = "disable_signals"))]
            {
                // if the exiting thread has pending signals, migrate to the newly assigned main-thread
                // NOTE: below implementation of signal migration between threads is based on the assumption
                // that EPOCH_KILLED state will only occur when all the threads is in EPOCH_KILLED state
                // which holds true for now since EPOCH_KILLED is currently only used in epoch_kill_all
                if saved_epoch_state == EPOCH_SIGNAL {
                    if !entry.value().set_signal() {
                        lind_log!(
                            "lind_thread_exit: epoch pointer for new main thread {} is null",
                            id
                        );
                        return false;
                    }
                }
            }
        }
    }

    false
}

// trigger the epoch if pending signal list is not empty
// This function is invoked only by a newly exec-ed cage
// immediately after it completes its initialization.
// Its purpose is to handle the scenario where Linux resets
// the signal mask but preserves pending signals after exec.
// As a result, the new process may receive signals that were
// pending in the previous process right after it starts.
pub fn signal_may_trigger(cageid: u64) {
    let cage = match get_cage(cageid) {
        Some(c) => c,
        None => {
            lind_log!("signal_may_trigger: cage {} not found", cageid);

            return;
        }
    };
    let has_pending_signals = !cage.pending_signals.read().is_empty();
    if has_pending_signals {
        lind_notify_signal(cageid);
    }
}

#[cfg(all(test, not(feature = "disable_signals")))]
mod tests {
    use super::*;
    use crate::cage::{add_cage, alloc_cage_id, remove_cage, Cage};
    use std::sync::mpsc;
    use std::time::Duration;

    fn new_cage() -> (u64, Arc<crate::cage::Cage>, Arc<AtomicU64>) {
        let id = alloc_cage_id().unwrap();
        add_cage(id, Cage::new(id, id, "/".into(), 0));
        let cage = get_cage(id).unwrap();
        let epoch = Arc::new(AtomicU64::new(EPOCH_NORMAL));
        lind_signal_init_native(id, epoch.clone(), 1, true, false);
        (id, cage, epoch)
    }

    #[test]
    fn native_epochs_are_independent_and_preserve_kill() {
        let (first, cage, epoch) = new_cage();
        let (second, _, other_epoch) = new_cage();
        let signo = libc::SIGUSR1;
        let mask = convert_signal_mask(signo);
        cage.pending_signals.write().push(signo);
        cage.sigset.store(mask, Ordering::Release);
        epoch.store(EPOCH_SIGNAL, Ordering::Release);
        assert!(!signal_epoch_refresh_thread(first, 1));
        signal_epoch_reset_if_no_pending(first);
        assert!(!signal_check_trigger(first));

        cage.sigset.store(0, Ordering::Release);
        assert!(signal_epoch_refresh_thread(first, 1));
        assert!(signal_check_trigger(first));
        assert!(!signal_check_trigger(second));
        signal_epoch_reset_if_no_pending(first);
        assert!(signal_check_trigger(first));
        cage.pending_signals.write().clear();
        signal_epoch_reset_if_no_pending(first);
        assert!(!signal_check_trigger(first));

        epoch.store(EPOCH_KILLED, Ordering::Release);
        cage.pending_signals.write().push(signo);
        assert!(signal_epoch_refresh_thread(first, 1));
        cage.pending_signals.write().clear();
        signal_epoch_reset_if_no_pending(first);
        assert_eq!(epoch.load(Ordering::Acquire), EPOCH_KILLED);
        assert_eq!(other_epoch.load(Ordering::Acquire), EPOCH_NORMAL);
        remove_cage(first);
        remove_cage(second);
    }

    #[test]
    fn signal_frame_restores_the_original_mask() {
        let (id, cage, _) = new_cage();
        let initial_mask = convert_signal_mask(libc::SIGUSR2);
        let handler_mask = convert_signal_mask(libc::SIGALRM);
        cage.sigset.store(initial_mask, Ordering::Release);
        cage.signalhandler.insert(
            libc::SIGUSR1,
            SignalAction {
                sa_handler: 42,
                sa_mask: handler_mask,
                sa_flags: 0,
                sa_restorer: 0,
            },
        );
        cage.pending_signals.write().push(libc::SIGUSR1);
        let (signo, action, saved_mask) = lind_take_signal(id).unwrap();
        assert_eq!((signo, action.sa_handler, saved_mask), (libc::SIGUSR1, 42, initial_mask));
        assert_eq!(
            cage.sigset.load(Ordering::Acquire),
            initial_mask | handler_mask | convert_signal_mask(libc::SIGUSR1)
        );
        lind_restore_signal_mask(id, saved_mask);
        assert_eq!(cage.sigset.load(Ordering::Acquire), initial_mask);
        remove_cage(id);
    }

    #[test]
    fn masked_wait_restores_the_original_mask_after_delivery_or_timeout() {
        let (id, cage, _) = new_cage();
        let original = convert_signal_mask(libc::SIGUSR1);
        let temporary = convert_signal_mask(libc::SIGUSR2);
        cage.sigset.store(original, Ordering::Release);
        cage.pending_signals.write().push(libc::SIGUSR1);

        begin_masked_wait(id, temporary | convert_signal_mask(libc::SIGKILL)).unwrap();
        assert_eq!(cage.sigset.load(Ordering::Acquire), temporary);
        assert_eq!(begin_masked_wait(id, 0), Err(sysdefs::constants::Errno::EBUSY));
        finish_masked_wait(id, true);
        let (_, _, saved) = lind_take_signal(id).unwrap();
        assert_eq!(saved, original);
        lind_restore_signal_mask(id, saved);
        assert_eq!(cage.sigset.load(Ordering::Acquire), original);

        begin_masked_wait(id, temporary).unwrap();
        finish_masked_wait(id, false);
        assert_eq!(cage.sigset.load(Ordering::Acquire), original);
        assert_eq!(*cage.wait_signal_mask.lock(), None);
        remove_cage(id);
    }

    #[test]
    fn native_registration_retains_epoch_until_thread_exit() {
        let (id, _, epoch) = new_cage();
        let weak = Arc::downgrade(&epoch);
        drop(epoch);
        assert!(weak.upgrade().is_some());
        assert!(lind_thread_exit(id, 1));
        assert!(weak.upgrade().is_none());
        remove_cage(id);
    }

    #[test]
    fn migrating_main_thread_preserves_killed_epoch() {
        let (id, _, main_epoch) = new_cage();
        let next_epoch = Arc::new(AtomicU64::new(EPOCH_KILLED));
        lind_signal_init_native(id, next_epoch.clone(), 2, false, false);
        signal_epoch_trigger_thread(id, 1);
        assert_eq!(main_epoch.load(Ordering::Acquire), EPOCH_SIGNAL);
        assert!(!lind_thread_exit(id, 1));
        assert_eq!(next_epoch.load(Ordering::Acquire), EPOCH_KILLED);
        assert!(lind_thread_exit(id, 2));
        remove_cage(id);
    }

    #[test]
    fn killing_sibling_does_not_change_main_epoch() {
        let (id, _, main_epoch) = new_cage();
        let sibling_epoch = Arc::new(AtomicU64::new(EPOCH_NORMAL));
        lind_signal_init_native(id, sibling_epoch.clone(), 2, false, false);
        epoch_kill_all(id, 1);
        assert_eq!(main_epoch.load(Ordering::Acquire), EPOCH_NORMAL);
        assert_eq!(sibling_epoch.load(Ordering::Acquire), EPOCH_KILLED);
        assert!(!lind_thread_exit(id, 2));
        assert!(lind_thread_exit(id, 1));
        remove_cage(id);
    }

    #[test]
    fn exit_group_winner_publishes_its_status() {
        let (id, cage, _) = new_cage();
        let start = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                start.wait();
                try_initiate_exit_group(id, crate::cage::ExitStatus::Exited(11))
            });
            let second = scope.spawn(|| {
                start.wait();
                try_initiate_exit_group(id, crate::cage::ExitStatus::Exited(22))
            });
            start.wait();
            let first_won = first.join().unwrap();
            let second_won = second.join().unwrap();
            assert_ne!(first_won, second_won);
            assert!(matches!(
                *cage.final_exit_status.read(),
                Some(crate::cage::ExitStatus::Exited(code))
                    if code == if first_won { 11 } else { 22 }
            ));
        });
        lind_thread_exit(id, 1);
        remove_cage(id);
    }

    #[test]
    fn native_host_interrupts_follow_registration_policy() {
        for interrupt_host_syscalls in [false, true] {
            let (id, _, _) = new_cage();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
                unsafe {
                    assert_eq!(libc::sigemptyset(&mut set), 0);
                    assert_eq!(libc::sigaddset(&mut set, libc::SIGUSR2), 0);
                    assert_eq!(
                        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()),
                        0
                    );
                }
                let epoch = Arc::new(AtomicU64::new(EPOCH_NORMAL));
                lind_signal_init_native(id, epoch.clone(), 2, false, interrupt_host_syscalls);
                ready_tx.send(()).unwrap();
                done_rx.recv().unwrap();
                assert_eq!(epoch.load(Ordering::Acquire), EPOCH_KILLED);
                unsafe {
                    let mut pending: libc::sigset_t = std::mem::zeroed();
                    assert_eq!(libc::sigpending(&mut pending), 0);
                    assert_eq!(
                        libc::sigismember(&pending, libc::SIGUSR2),
                        i32::from(interrupt_host_syscalls)
                    );
                    if interrupt_host_syscalls {
                        let mut signal = 0;
                        assert_eq!(libc::sigwait(&set, &mut signal), 0);
                        assert_eq!(signal, libc::SIGUSR2);
                    }
                }
                lind_thread_exit(id, 2);
            });
            ready_rx.recv().unwrap();
            epoch_kill_all(id, 1);
            signal_interrupt_thread(id, 2);
            done_tx.send(()).unwrap();
            worker.join().unwrap();
            lind_thread_exit(id, 1);
            remove_cage(id);
        }
    }

    #[test]
    fn native_notification_wakes_waiter() {
        let (id, cage, _) = new_cage();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let waiter_cage = cage.clone();
        let waiter = std::thread::spawn(move || {
            let mut zombies = waiter_cage.zombies.lock();
            ready_tx.send(()).unwrap();
            while !signal_check_trigger(id) {
                waiter_cage.wait_cond.wait(&mut zombies);
            }
            done_tx.send(()).unwrap();
        });
        ready_rx.recv().unwrap();
        cage.pending_signals.write().push(libc::SIGUSR1);
        assert!(signal_epoch_refresh_thread(id, 1));
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        waiter.join().unwrap();
        remove_cage(id);
    }

    #[test]
    fn concurrent_reset_does_not_lose_notification() {
        let (id, cage, epoch) = new_cage();
        let start = std::sync::Barrier::new(3);
        let done = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..500 {
                    start.wait();
                    signal_epoch_reset_if_no_pending(id);
                    done.wait();
                }
            });
            scope.spawn(|| {
                for _ in 0..500 {
                    start.wait();
                    cage.pending_signals.write().push(libc::SIGUSR1);
                    assert!(signal_epoch_refresh_thread(id, 1));
                    done.wait();
                }
            });
            for _ in 0..500 {
                cage.pending_signals.write().clear();
                epoch.store(EPOCH_SIGNAL, Ordering::Release);
                start.wait();
                done.wait();
                assert!(signal_check_trigger(id));
            }
        });
        remove_cage(id);
    }

    #[test]
    fn blocking_a_signal_racing_notification_clears_the_epoch() {
        let (id, cage, epoch) = new_cage();
        cage.pending_signals.write().push(libc::SIGUSR1);
        let mask = convert_signal_mask(libc::SIGUSR1);
        let start = std::sync::Barrier::new(3);
        let done = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..500 {
                    start.wait();
                    cage.sigset.store(mask, Ordering::Release);
                    signal_epoch_reset_if_no_pending(id);
                    done.wait();
                }
            });
            scope.spawn(|| {
                for _ in 0..500 {
                    start.wait();
                    signal_epoch_refresh_thread(id, 1);
                    done.wait();
                }
            });
            for _ in 0..500 {
                cage.sigset.store(0, Ordering::Release);
                epoch.store(EPOCH_NORMAL, Ordering::Release);
                start.wait();
                done.wait();
                assert!(!signal_check_trigger(id));
            }
        });
        remove_cage(id);
    }
}
