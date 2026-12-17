use super::*;
use sysdefs::constants::lind_platform_const::WASMTIME_CAGEID;
use cage::SignalAction;

const ID: u64 = 1890;
const START: u64 = 10020;
const HANDLER: u64 = 10021;
const FINISH: u64 = 10022;
static EVENTS: Mutex<Vec<(u64, i64)>> = Mutex::new(Vec::new());
static QUEUED: AtomicBool = AtomicBool::new(false);
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn start(
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
) -> i64 {
    cage::get_cage(ID)
        .unwrap()
        .pending_signals
        .write()
        .push(libc::SIGUSR1);
    if INTERRUPTED.load(Ordering::Acquire) {
        -(libc::EINTR as i64)
    } else {
        42
    }
}

extern "C" fn handler(
    _: u64,
    signo: u64,
    _: u64,
    fork_result: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
) -> i64 {
    EVENTS.lock().unwrap().push((signo, fork_result as i64));
    if signo == libc::SIGUSR1 as u64 && !QUEUED.swap(true, Ordering::AcqRel) {
        let core = cage::get_cage(ID).unwrap();
        let mut pending = core.pending_signals.write();
        pending.push(libc::SIGUSR1);
        pending.push(libc::SIGUSR2);
    }
    99
}

extern "C" fn exit(
    _: u64,
    status: u64,
    _: u64,
    thread: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
) -> i64 {
    EVENTS.lock().unwrap().push((status, thread as i64));
    cage::get_cage(ID)
        .unwrap()
        .pending_signals
        .write()
        .push(libc::SIGUSR1);
    ACTIVE.with(|active| {
        *active
            .borrow()
            .as_ref()
            .unwrap()
            .thread
            .requested_exit_status
            .lock()
            .unwrap() = Some(7);
    });
    0
}

extern "C" fn finish(
    _: u64,
    result: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
) -> i64 {
    EVENTS.lock().unwrap().push((0, result as i64));
    ACTIVE.with(|active| {
        *active
            .borrow()
            .as_ref()
            .unwrap()
            .thread
            .requested_exit_status
            .lock()
            .unwrap() = Some(7);
    });
    0
}

fn emit(code: &mut Vec<u8>, instruction: &[u8]) {
    while code.len() % 32 + instruction.len() > 32 {
        code.push(0x90);
    }
    code.extend_from_slice(instruction);
}

fn syscall(code: &mut Vec<u8>, number: u64) {
    let mut mov = vec![0x48, 0xc7, 0xc0];
    mov.extend_from_slice(&(number as u32).to_le_bytes());
    emit(code, &mov);
    emit(
        code,
        &[0x4c, 0x8d, 0x1d, 0x04, 0, 0, 0, 0x41, 0xff, 0x66, 0xf8],
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Invalid {
    None,
    Handler,
    Restorer,
    EarlyReturn,
    HandlerStack,
}

fn run_guest(exit_in_handler: bool, invalid: Invalid, interrupted: bool, exit_group: bool) {
    QUEUED.store(false, Ordering::Release);
    INTERRUPTED.store(interrupted, Ordering::Release);
    EVENTS.lock().unwrap().clear();
    cage::add_cage(ID, cage::Cage::new(ID, ID, "/".into(), RUNTIME_TYPE_LFI));
    let core = cage::get_cage(ID).unwrap();
    threei::set_cage_runtime(ID, RUNTIME_TYPE_LFI);
    for (number, function) in [
        (START, start as threei::RawCallFunc),
        (HANDLER, handler as threei::RawCallFunc),
        (FINISH, finish as threei::RawCallFunc),
        (libc::SYS_exit as u64, exit as threei::RawCallFunc),
    ] {
        assert_eq!(
            threei::register_handler(
                ID,
                ID,
                ID,
                number,
                RUNTIME_TYPE_LFI,
                RAWPOSIX_CAGEID,
                function as *const () as u64,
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
    if exit_group {
        assert_eq!(
            threei::register_handler(
                ID,
                ID,
                ID,
                libc::SYS_exit_group as u64,
                RUNTIME_TYPE_LFI,
                RAWPOSIX_CAGEID,
                rawposix::sys_calls::exit_group_syscall as *const () as u64,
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
        assert_eq!(
            threei::register_handler(
                UNUSED_ID,
                WASMTIME_CAGEID,
                RAWPOSIX_CAGEID,
                libc::SYS_exit as u64,
                sysdefs::constants::lind_platform_const::RUNTIME_TYPE_WASMTIME,
                WASMTIME_CAGEID,
                exit_group_shim as *const () as u64,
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
        cage::cage_record_exit_status(ID, cage::ExitStatus::Exited(37));
    }
    unsafe {
        let page = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let engine = lfi_new(
            LFIOptions {
                pagesize: page,
                boxsize: 1usize << 32,
                no_init_sigaltstack: true,
                ..Default::default()
            },
            1,
        );
        assert!(!engine.is_null());
        lfi_sys_handler(engine, Some(syscall_handler));
        let sandbox = lfi_box_new(engine);
        assert!(!sandbox.is_null());
        let code_address = lfi_box_mapany(
            sandbox,
            page,
            LFI_PROT_READ | LFI_PROT_WRITE,
            LFI_MAP_PRIVATE | LFI_MAP_ANONYMOUS | LFI_MAP_EXECUTABLE,
            -1,
            0,
        );
        let stack = lfi_box_mapany(
            sandbox,
            page * 4,
            LFI_PROT_READ | LFI_PROT_WRITE,
            LFI_MAP_PRIVATE | LFI_MAP_ANONYMOUS,
            -1,
            0,
        );
        assert_ne!(code_address, usize::MAX);
        assert_ne!(stack, usize::MAX);

        let mut code = Vec::new();
        if invalid == Invalid::EarlyReturn {
            syscall(&mut code, libc::SYS_rt_sigreturn as u64);
        }
        syscall(&mut code, START);
        emit(&mut code, &[0x48, 0x89, 0xc7]); // rdi = interrupted result
        syscall(&mut code, FINISH);
        while code.len() % 32 != 0 {
            code.push(0xcc);
        }
        let handler_address = code_address + code.len();
        syscall(&mut code, libc::SYS_fork as u64);
        if exit_group {
            syscall(&mut code, libc::SYS_exit_group as u64);
        } else if exit_in_handler {
            syscall(&mut code, libc::SYS_exit as u64);
        } else {
            emit(&mut code, &[0x48, 0x89, 0xc6]); // rsi = fork result
            syscall(&mut code, HANDLER);
        }
        if invalid == Invalid::HandlerStack {
            syscall(&mut code, libc::SYS_rt_sigreturn as u64);
        }
        emit(
            &mut code,
            &[
                0x41, 0x5b, 0x41, 0x83, 0xe3, 0xe0, 0x4d, 0x09, 0xf3, 0x41, 0xff, 0xe3,
            ],
        );
        while code.len() % 32 != 0 {
            code.push(0xcc);
        }
        let restorer_address = code_address + code.len();
        syscall(&mut code, libc::SYS_rt_sigreturn as u64);
        code.resize(page, 0xcc);
        assert!(lfi_box_copyto_checked(
            sandbox,
            code_address,
            code.as_ptr().cast(),
            page
        ));
        assert_eq!(
            lfi_box_mprotect(sandbox, code_address, page, LFI_PROT_READ | LFI_PROT_EXEC),
            0
        );
        for signo in [libc::SIGUSR1, libc::SIGUSR2] {
            core.signalhandler.insert(
                signo,
                SignalAction {
                    sa_handler: if invalid == Invalid::Handler {
                        0x40
                    } else {
                        handler_address as u64
                    },
                    sa_mask: 0,
                    sa_flags: SA_RESTORER as i32,
                    sa_restorer: if invalid == Invalid::Restorer {
                        0x40
                    } else {
                        restorer_address as u64
                    },
                },
            );
        }
        let context = NonNull::new(lfi_ctx_new(sandbox, std::ptr::null_mut())).unwrap();
        (*lfi_ctx_regs(context.as_ptr())).rsp = (stack + page * 4) as u64;
        let thread = LindLfiThread::new(context, code_address, None);
        cage::lind_signal_init_native(ID, thread.epoch.clone(), 1, true, false);
        let sibling = if invalid != Invalid::None || exit_group {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (stop_tx, stop_rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                if exit_group {
                    let mut mask: libc::sigset_t = std::mem::zeroed();
                    assert_eq!(libc::sigemptyset(&mut mask), 0);
                    assert_eq!(libc::sigaddset(&mut mask, libc::SIGUSR2), 0);
                    assert_eq!(
                        libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut()),
                        0
                    );
                }
                let epoch = Arc::new(AtomicU64::new(0));
                cage::lind_signal_init_native(ID, epoch, 2, false, false);
                ready_tx.send(()).unwrap();
                stop_rx.recv().unwrap();
                assert!(cage::thread_check_killed(ID, 2));
                cage::lind_thread_exit(ID, 2);
            });
            ready_rx.recv().unwrap();
            Some((stop_tx, handle))
        } else {
            None
        };
        ACTIVE.with(|active| {
            *active.borrow_mut() = Some(ActiveThread {
                cage_id: ID,
                thread_id: 1,
                thread: thread.clone(),
            })
        });
        if exit_group {
            let mut action: libc::sigaction = std::mem::zeroed();
            assert_eq!(
                libc::sigaction(libc::SIGUSR2, std::ptr::null(), &mut action),
                0
            );
            assert_eq!(action.sa_sigaction, libc::SIG_DFL);
        }
        assert_eq!(
            thread.run(),
            if exit_group {
                37
            } else if invalid != Invalid::None {
                128 + libc::SIGSEGV
            } else {
                7
            }
        );
        discard_frames(ID, 1, &thread);
        assert!(thread.signal_frames.lock().unwrap().is_empty());
        if exit_group {
            assert!(matches!(
                *core.final_exit_status.read(),
                Some(cage::ExitStatus::Exited(37))
            ));
            assert_eq!(*EVENTS.lock().unwrap(), vec![(37, 1)]);
        } else if invalid != Invalid::None {
            assert!(matches!(
                *core.final_exit_status.read(),
                Some(cage::ExitStatus::Signaled(libc::SIGSEGV, false))
            ));
            if invalid != Invalid::HandlerStack {
                assert!(EVENTS.lock().unwrap().is_empty());
            }
        } else if exit_in_handler {
            assert_eq!(core.sigset.load(Ordering::Acquire), 0);
            assert_ne!(thread.epoch.load(Ordering::Acquire), 0);
            assert_eq!(*core.pending_signals.read(), vec![libc::SIGUSR1]);
            assert_eq!(*EVENTS.lock().unwrap(), vec![(libc::SIGUSR1 as u64, 1),]);
        } else {
            assert_eq!(core.sigset.load(Ordering::Acquire), 0);
            assert_eq!(
                *EVENTS.lock().unwrap(),
                vec![
                    (libc::SIGUSR1 as u64, -(libc::ENOSYS as i64)),
                    (libc::SIGUSR2 as u64, -(libc::ENOSYS as i64)),
                    (libc::SIGUSR1 as u64, -(libc::ENOSYS as i64)),
                    (
                        0,
                        if interrupted {
                            -(libc::EINTR as i64)
                        } else {
                            42
                        }
                    ),
                ]
            );
        }
        ACTIVE.with(|active| *active.borrow_mut() = None);
        if let Some((stop, handle)) = sibling {
            stop.send(()).unwrap();
            handle.join().unwrap();
        }
        cage::lind_thread_exit(ID, 1);
        drop(thread);
        lfi_box_free(sandbox);
        lfi_free(engine);
    }
    threei::handler_table::_rm_cage_from_handler(ID);
    threei::remove_cage_runtime(ID);
    threei::EXITING_TABLE.remove(&ID);
    cage::remove_cage(ID);
}

#[test]
fn guest_signal_frames_nest_restore_syscall_result_reject_fork_and_allow_exit() {
    run_guest(false, Invalid::None, false, false);
    run_guest(false, Invalid::None, true, false);
    run_guest(true, Invalid::None, false, false);
    for invalid in [Invalid::Handler, Invalid::Restorer, Invalid::EarlyReturn, Invalid::HandlerStack] {
        run_guest(false, invalid, false, false);
    }
}

extern "C" fn exit_group_shim(
    _: u64,
    status: u64,
    _: u64,
    tid: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
) -> i64 {
    EVENTS.lock().unwrap().push((status, tid as i64));
    ACTIVE.with(|active| {
        *active
            .borrow()
            .as_ref()
            .unwrap()
            .thread
            .requested_exit_status
            .lock()
            .unwrap() = Some(status as i32);
    });
    0
}

#[test]
fn exit_group_from_handler_kills_sibling_and_preserves_canonical_status() {
    const CHILD: &str = "LIND_LFI_EXIT_GROUP_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lind_lfi::lind_if::signal::tests::exit_group_from_handler_kills_sibling_and_preserves_canonical_status",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("1 passed;"),
            "exit-group child failed: {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    unsafe { libc::signal(libc::SIGUSR2, libc::SIG_DFL) };
    run_guest(false, Invalid::None, false, true);
}

#[test]
fn fatal_signal_preserves_an_in_progress_exit_group_status() {
    let id = cage::alloc_cage_id().unwrap();
    cage::add_cage(id, cage::Cage::new(id, id, "/".into(), RUNTIME_TYPE_LFI));
    assert!(cage::try_initiate_exit_group(id, cage::ExitStatus::Exited(37)));
    assert_eq!(fatal(id, 1, libc::SIGSEGV), 37);
    cage::remove_cage(id);
}

#[test]
fn notification_respects_mask_without_requiring_a_host_signal_handler() {
    const CAGE: u64 = 1891;
    cage::add_cage(
        CAGE,
        cage::Cage::new(CAGE, CAGE, "/".into(), RUNTIME_TYPE_LFI),
    );
    let core = cage::get_cage(CAGE).unwrap();
    let runtime = LfiRuntime::new();
    runtime
        .do_mmap(
            CAGE,
            &LindMmapArgs {
                address: 0,
                length: 1u64 << 32,
                prot: libc::PROT_NONE,
                flags: libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                fd: -1,
                offset: 0,
            },
            true,
        )
        .unwrap();
    let epoch = Arc::new(AtomicU64::new(0));
    core.pending_signals.write().push(libc::SIGUSR1);
    runtime.notify_signal(CAGE, 1).unwrap();
    cage::lind_signal_init_native(CAGE, epoch.clone(), 1, true, false);
    cage::signal_epoch_refresh_thread(CAGE, 1);
    assert_ne!(epoch.load(Ordering::Acquire), 0);
    core.pending_signals.write().clear();
    cage::signal_epoch_reset_if_no_pending(CAGE);
    core.sigset
        .store(cage::convert_signal_mask(libc::SIGUSR1), Ordering::Release);
    core.pending_signals.write().push(libc::SIGUSR1);
    runtime.notify_signal(CAGE, 1).unwrap();
    assert_eq!(epoch.load(Ordering::Acquire), 0);
    core.sigset.store(0, Ordering::Release);
    runtime.notify_signal(CAGE, 1).unwrap();
    assert_ne!(epoch.load(Ordering::Acquire), 0);
    core.pending_signals.write().clear();
    cage::signal_epoch_reset_if_no_pending(CAGE);
    assert_eq!(epoch.load(Ordering::Acquire), 0);
    cage::lind_thread_exit(CAGE, 1);
    runtime.terminate_cage(CAGE).unwrap();
    cage::remove_cage(CAGE);
}
