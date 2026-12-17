//! Syscall-boundary signal delivery without nesting an LFI invocation.

use super::*;
use sysdefs::constants::{SIG_DFL, SIG_IGN, SignalDefaultHandler};

#[cfg(all(test, not(feature = "disable_signals")))]
#[path = "signal_tests.rs"]
mod tests;

const SA_RESTORER: u32 = 0x04000000;

pub(super) struct SignalFrame {
    regs: LFIRegs,
    stack_after_return: u64,
    mask: u64,
}

pub(super) fn exit_status(cage_id: CageId) -> i32 {
    cage::get_cage(cage_id)
        .and_then(|cage| *cage.final_exit_status.read())
        .map(|status| match status {
            cage::ExitStatus::Exited(code) => code,
            cage::ExitStatus::Signaled(signo, _) => 128 + signo,
        })
        .unwrap_or_else(|| {
            eprintln!("[lind-lfi] cage {cage_id} has no recorded exit status");
            1
        })
}

pub(super) fn fatal(cage_id: CageId, thread_id: ThreadId, signo: i32) -> i32 {
    if cage::try_initiate_exit_group(cage_id, cage::ExitStatus::Signaled(signo, false)) {
        if let Some(core) = cage::get_cage(cage_id) {
            core.is_dead.store(true, Ordering::Release);
        }
        threei::EXITING_TABLE.insert(cage_id);
        cage::epoch_kill_all(cage_id, thread_id as i32);
        threei::handler_table::_rm_grate_from_handler(cage_id);
    }
    exit_status(cage_id)
}

pub(super) fn restore(ctx: *mut LFIContext, active: &ActiveThread) -> Result<(), ()> {
    let regs = unsafe { &mut *lfi_ctx_regs(ctx) };
    let mut frames = active.thread.signal_frames.lock().unwrap();
    let Some(frame) = frames.last() else {
        return Err(());
    };
    if regs.rsp != frame.stack_after_return {
        return Err(());
    }
    let frame = frames.pop().unwrap();
    *regs = frame.regs;
    drop(frames);
    cage::lind_restore_signal_mask(active.cage_id, frame.mask);
    Ok(())
}

pub(super) fn discard_frames(cage_id: CageId, thread_id: ThreadId, thread: &LindLfiThread) {
    let frames = std::mem::take(&mut *thread.signal_frames.lock().unwrap());
    let had_frames = !frames.is_empty();
    for frame in frames.into_iter().rev() {
        cage::lind_restore_signal_mask(cage_id, frame.mask);
    }
    if had_frames {
        cage::signal_epoch_refresh_thread(cage_id, u64::from(thread_id));
    }
}

pub(super) fn deliver(ctx: *mut LFIContext) -> Option<i32> {
    #[cfg(feature = "disable_signals")]
    {
        let _ = ctx;
        return None;
    }
    #[cfg(not(feature = "disable_signals"))]
    ACTIVE.with(|active| {
        let active = active.borrow();
        let active = active.as_ref().expect("LFI signal outside its worker");
        let cage_id = active.cage_id;
        if cage::thread_check_killed(cage_id, u64::from(active.thread_id)) {
            return Some(exit_status(cage_id));
        }

        let core = cage::get_cage(cage_id).expect("LFI cage disappeared during signal delivery");
        if *core.main_threadid.read() != active.thread_id as i32 {
            return None;
        }
        loop {
            let Some((signo, action, mask)) = cage::lind_take_signal(cage_id) else {
                cage::signal_epoch_reset_if_no_pending(cage_id);
                return None;
            };
            cage::signal_epoch_reset_if_no_pending(cage_id);
            if action.sa_handler == SIG_IGN as u64 {
                cage::lind_restore_signal_mask(cage_id, mask);
                continue;
            }
            if action.sa_handler == SIG_DFL as u64 {
                match sysdefs::constants::signal_default_handler_dispatcher(signo) {
                    SignalDefaultHandler::Terminate => {
                        return Some(fatal(cage_id, active.thread_id, signo));
                    }
                    SignalDefaultHandler::Ignore => {
                        cage::lind_restore_signal_mask(cage_id, mask);
                        continue;
                    }
                    SignalDefaultHandler::Stop | SignalDefaultHandler::Continue => {
                        // Match Wasm's current explicit limitation.
                        eprintln!("[lind-lfi] default stop/continue signal {signo} is unsupported");
                        cage::lind_restore_signal_mask(cage_id, mask);
                        continue;
                    }
                    SignalDefaultHandler::NONEXIST => {
                        return Some(fatal(cage_id, active.thread_id, libc::SIGSEGV));
                    }
                }
            }

            let sandbox = unsafe { lfi_ctx_box(ctx) };
            let handler = sandbox_address(sandbox, action.sa_handler);
            let return_address = sandbox_address(sandbox, action.sa_restorer);
            let regs = unsafe { &mut *lfi_ctx_regs(ctx) };
            let saved = *regs;
            let stack = (regs.rsp as usize)
                .checked_sub(128)
                .map(|sp| sp & !15)
                .and_then(|sp| sp.checked_sub(size_of::<u64>()));
            let Some(stack) = stack else {
                return Some(fatal(cage_id, active.thread_id, libc::SIGSEGV));
            };
            if action.sa_flags as u32 & SA_RESTORER == 0
                || return_address == 0
                || return_address & 31 != 0
                || !range_has_protection(sandbox, return_address, 1, LFI_PROT_EXEC)
                || handler & 31 != 0
                || !range_has_protection(sandbox, handler, 1, LFI_PROT_EXEC)
                || !range_has_protection(sandbox, stack, size_of::<u64>(), LFI_PROT_WRITE)
                || !unsafe {
                    lfi_box_copyto_checked(
                        sandbox,
                        stack,
                        (&return_address as *const usize).cast(),
                        size_of::<usize>(),
                    )
                }
            {
                return Some(fatal(cage_id, active.thread_id, libc::SIGSEGV));
            }
            active
                .thread
                .signal_frames
                .lock()
                .unwrap()
                .push(SignalFrame {
                    regs: saved,
                    stack_after_return: (stack + size_of::<u64>()) as u64,
                    mask,
                });
            regs.rsp = stack as u64;
            regs.rdi = signo as u64;
            regs.r11 = handler as u64;
            return None;
        }
    })
}
