use lind_if::{
    AbiDescriptor, ConstLocalBuffer, Errno, LindAbiConversion, LindArgVec, LindCloneArgs,
    LindError, LindInitArgs, LindIovecAccess, LindMmapArgs, LindMprotectArgs, LindMunmapArgs,
    LindResult, LindRuntime, LindThreadDuplicateArgs, LocalBuffer, ThreadDuplicateMode, UserPtr,
};
use lind_runtimes::{
    lind_mpk::lind_if::MpkRuntime,
    lind_wasm::lind_if::WasmRuntime,
};
use std::os::fd::AsRawFd;
use std::sync::Arc;
static WASM: WasmRuntime = WasmRuntime::new();

#[test]
fn wasm_sigaction_retains_legacy_layout() {
    let id = cage::alloc_cage_id().unwrap();
    let runtime_type = sysdefs::constants::lind_platform_const::RUNTIME_TYPE_WASMTIME;
    cage::register_runtime(runtime_type, &WASM);
    cage::add_cage(id, cage::Cage::new(id, id, "/".into(), runtime_type));

    let action = sysdefs::data::fs_struct::SigactionStruct {
        sa_handler: 42,
        sa_mask: 0x40,
        sa_flags: 0x1234,
    };
    let mut old = sysdefs::data::fs_struct::SigactionStruct::default();
    let invoke = |act, old| {
        rawposix::sys_calls::sigaction_syscall(
            id, libc::SIGUSR1 as u64, id, act, id, old, id, 0, id, 0, id, 0, id,
        )
    };
    assert_eq!(invoke(&action as *const _ as u64, 0), 0);
    assert_eq!(invoke(0, &mut old as *mut _ as u64), 0);
    assert_eq!(
        (old.sa_handler, old.sa_mask, old.sa_flags),
        (42, 0x40, 0x1234)
    );
    cage::remove_cage(id);
}

#[test]
fn mpk_sigaction_uses_native_layout() {
    let id = cage::alloc_cage_id().unwrap();
    let runtime_type = sysdefs::constants::lind_platform_const::RUNTIME_TYPE_MPK;
    cage::register_runtime(runtime_type, &MpkRuntime);
    cage::add_cage(id, cage::Cage::new(id, id, "/".into(), runtime_type));
    let core = cage::get_cage(id).unwrap();
    core.vmmap.write().set_bases(0, 0);

    let action = sysdefs::data::fs_struct::KernelSigactionStruct {
        k_sa_handler: 42,
        sa_flags: 0x04000000,
        sa_restorer: 64,
        sa_mask: 0x40,
    };
    let mut old = sysdefs::data::fs_struct::KernelSigactionStruct::default();
    let invoke = |act, old| {
        rawposix::sys_calls::sigaction_syscall(
            id, libc::SIGUSR1 as u64, id, act, id, old, id, 8, id, 0, id, 0, id,
        )
    };
    assert_eq!(invoke(&action as *const _ as u64, 0), 0);
    assert_eq!(invoke(0, &mut old as *mut _ as u64), 0);
    assert_eq!(
        (old.k_sa_handler, old.sa_flags, old.sa_restorer, old.sa_mask),
        (42, 0x04000000, 64, 0x40)
    );
    cage::remove_cage(id);
}

struct UnusedCopier;
impl lind_if::VmmapCopier for UnusedCopier {
    fn copy(&self) -> LindResult<()> {
        Err(LindError::Other(Errno::EINVAL))
    }
}

fn runtimes() -> [&'static dyn LindRuntime; 2] {
    [&WASM, &MpkRuntime]
}

fn reserve_initial(runtime: &dyn LindRuntime, cage_id: u64) -> u64 {
    let length = runtime.reservation_size().unwrap();
    let base = runtime
        .do_mmap(
            cage_id,
            &LindMmapArgs {
                address: 0,
                length,
                prot: libc::PROT_NONE,
                flags: libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                fd: -1,
                offset: 0,
            },
            true,
        )
        .unwrap();
    assert_eq!(base % 4096, 0);
    base
}

#[test]
fn runtime_mmap_strips_internal_flag_before_host_mapping() {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/zero")
        .unwrap();
    let flags = libc::MAP_SHARED_VALIDATE | sysdefs::constants::fs_const::MAP_RUNTIME as i32;
    let leaked = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            4096,
            libc::PROT_READ,
            flags,
            file.as_raw_fd(),
            0,
        )
    };
    assert_eq!(leaked, libc::MAP_FAILED);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EOPNOTSUPP)
    );
    let args = LindMmapArgs {
        address: 0,
        length: 4096,
        prot: libc::PROT_READ,
        flags,
        fd: file.as_raw_fd(),
        offset: 0,
    };
    for runtime in runtimes() {
        let address = runtime.do_mmap(1930, &args, false).unwrap();
        assert_eq!(unsafe { libc::munmap(address as *mut libc::c_void, 4096) }, 0);
    }

    if let Err(error) = lind_runtimes::lind_mpk::pkeys::init() {
        eprintln!("skipping keyed MPK mapping test: {error}");
        return;
    }
    let cage_id = 1931;
    let base = reserve_initial(&MpkRuntime, cage_id);
    assert!(lind_runtimes::lind_mpk::pkeys::reservation_key(base as usize).is_some());
    let fixed = LindMmapArgs {
        address: base,
        flags: flags | libc::MAP_FIXED,
        ..args
    };
    assert_eq!(MpkRuntime.do_mmap(cage_id, &fixed, false).unwrap(), base);
    MpkRuntime.terminate_cage(cage_id).unwrap();
}

#[test]
fn mpk_reservation_can_be_released_before_image_loading() {
    if let Err(error) = lind_runtimes::lind_mpk::pkeys::init() {
        eprintln!("skipping MPK reservation test: {error}");
        return;
    }
    let cage_id = 1910;
    reserve_initial(&MpkRuntime, cage_id);
    assert_eq!(MpkRuntime.guest_address_bits().unwrap(), 64);
    MpkRuntime.terminate_cage(cage_id).unwrap();
    reserve_initial(&MpkRuntime, cage_id);
    MpkRuntime.terminate_cage(cage_id).unwrap();
}

#[test]
fn mpk_reservations_are_atomic_and_reusable_after_failed_preparation() {
    if let Err(error) = lind_runtimes::lind_mpk::pkeys::init() {
        eprintln!("skipping MPK reservation test: {error}");
        return;
    }
    let cage_id = 1911;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let args = LindMmapArgs {
                    address: 0,
                    length: MpkRuntime.reservation_size().unwrap(),
                    prot: libc::PROT_NONE,
                    flags: libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    fd: -1,
                    offset: 0,
                };
                barrier.wait();
                MpkRuntime.do_mmap(cage_id, &args, true)
            })
        })
        .collect();
    let results: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| **result == Err(LindError::Other(Errno::EBUSY)))
            .count(),
        3
    );
    let args = LindInitArgs {
        argv: LindArgVec::Host(vec![b"unused".to_vec()]),
        envp: LindArgVec::Host(vec![]),
        options: None,
    };
    assert!(MpkRuntime.init_cage(cage_id, "/nonexistent-mpk-image", &args, false).is_err());
    MpkRuntime.terminate_cage(cage_id).unwrap();
    reserve_initial(&MpkRuntime, cage_id);
    MpkRuntime.terminate_cage(cage_id).unwrap();
}

fn assert_unimplemented<T: std::fmt::Debug>(result: LindResult<T>) {
    assert!(
        matches!(&result, Err(LindError::Other(Errno::ENOSYS))),
        "expected ENOSYS, got {result:?}"
    );
}

#[test]
fn unmigrated_lifecycle_and_reservation_operations_fail_explicitly() {
    let init = LindInitArgs {
        argv: LindArgVec::Host(vec![]),
        envp: LindArgVec::Host(vec![]),
        options: None,
    };
    let clone = LindCloneArgs {
        flags: 0,
        stack: None,
        tls: None,
    };
    let mmap = LindMmapArgs {
        address: 0,
        length: 4096,
        prot: 0,
        flags: 0,
        fd: -1,
        offset: 0,
    };

    for runtime in runtimes() {
        assert_unimplemented(runtime.belongs_to_runtime("program"));
        assert_unimplemented(runtime.get_host_address(1, 0x1000));
        assert_eq!(runtime.get_cage_abi(1), Err(LindError::Other(Errno::ENOENT)));
        assert_unimplemented(runtime.init_cage(2, "program", &init, true));
        assert_eq!(
            runtime.do_mmap(1, &mmap, true),
            Err(LindError::Other(Errno::EINVAL))
        );
    }
    assert_eq!(WASM.create_thread(1, 1, &clone), Err(LindError::Other(Errno::ENOENT)));
    assert_unimplemented(MpkRuntime.create_thread(1, 1, &clone));
    assert_eq!(WASM.init_cage(1, "program", &init, false), Err(LindError::Other(Errno::ENOENT)));
    // MPK supports initial preparation but rejects an empty argv.
    assert_eq!(
        MpkRuntime.init_cage(1, "program", &init, false),
        Err(LindError::Other(Errno::EINVAL))
    );
}

#[test]
fn staging_operations_reject_unstaged_cages() {
    let clone = LindCloneArgs {
        flags: 0,
        stack: None,
        tls: None,
    };
    for runtime in runtimes() {
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = Arc::clone(&called);
        assert!(matches!(
            runtime.apply_staging_cage(
                2,
                1,
                Box::new(move || observed.store(true, std::sync::atomic::Ordering::SeqCst)),
            ),
            Err(LindError::Other(Errno::EINVAL))
        ));
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
        assert!(matches!(
            runtime.create_thread(1, 2, &clone),
            Err(LindError::Other(Errno::EINVAL))
        ));
    }
}

#[test]
fn duplicate_rejects_unsupported_and_inconsistent_requests() {
    let duplicate = |mode| LindThreadDuplicateArgs {
        mode,
        clone_args: UserPtr {
            address: 0,
            cage_id: 1,
        },
        set_parent_tid: None,
        set_child_tid: None,
        parent_result: 0,
        child_result: 0,
    };
    let einval = |result: LindResult<()>| {
        assert!(
            matches!(result, Err(LindError::Other(Errno::EINVAL))),
            "expected EINVAL, got {result:?}"
        )
    };

    for runtime in runtimes() {
        einval(runtime.duplicate_cage(1, 1, Arc::new(UnusedCopier)));
        assert_unimplemented(runtime.duplicate_thread(
            1,
            1,
            2,
            1,
            &duplicate(ThreadDuplicateMode::RawInterrupted),
        ));
        einval(runtime.duplicate_thread(1, 1, 1, 1, &duplicate(ThreadDuplicateMode::SyscallFork)));
        einval(runtime.duplicate_thread(1, 1, 2, 0, &duplicate(ThreadDuplicateMode::PthreadClone)));
    }
}

#[test]
fn runtime_mappings_apply_host_operations_and_report_errors() {
    for runtime in runtimes() {
        let mut args = LindMmapArgs {
            address: 0,
            length: 4096,
            prot: libc::PROT_READ | libc::PROT_WRITE,
            flags: libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            fd: -1,
            offset: 0,
        };
        let address = runtime.do_mmap(1, &args, false).unwrap();
        unsafe { *(address as *mut u8) = 0xa5 };
        runtime
            .do_mprotect(
                1,
                &LindMprotectArgs {
                    address,
                    length: args.length,
                    prot: libc::PROT_READ,
                },
            )
            .unwrap();
        assert_eq!(unsafe { *(address as *const u8) }, 0xa5);

        assert!(matches!(
            runtime.do_mprotect(
                1,
                &LindMprotectArgs {
                    address: address + 1,
                    length: args.length,
                    prot: libc::PROT_READ,
                }
            ),
            Err(LindError::Other(Errno::EINVAL))
        ));
        assert!(matches!(
            runtime.do_munmap(
                1,
                &LindMunmapArgs {
                    address: address + 1,
                    length: args.length,
                }
            ),
            Err(LindError::Other(Errno::EINVAL))
        ));
        runtime
            .do_munmap(
                1,
                &LindMunmapArgs {
                    address,
                    length: args.length,
                },
            )
            .unwrap();

        args.length = 0;
        assert!(matches!(
            runtime.do_mmap(1, &args, false),
            Err(LindError::Other(Errno::EINVAL))
        ));
    }
}

fn check_unavailable_accessors(
    conversion: &dyn LindAbiConversion<u64>,
    iovec: &dyn LindIovecAccess,
    abi: AbiDescriptor,
) {
    let mut output = [0x5a; 16];
    let local = LocalBuffer {
        address: output.as_mut_ptr(),
        len: output.len(),
    };
    let input = ConstLocalBuffer {
        address: std::ptr::null(),
        len: 8,
    };

    assert_unimplemented(conversion.get_runtime_from_lind(abi, std::ptr::null(), local));
    assert_unimplemented(conversion.get_lind_from_runtime(abi, input, std::ptr::null_mut()));
    assert_unimplemented(iovec.set_iovec_base(abi, local, 0, 0x1000));
    assert_unimplemented(iovec.set_guest_iovec_base(abi, 1, 0x2000, 0, 0x1000));
    assert_eq!(output, [0x5a; 16]);
}

#[test]
fn unmigrated_conversions_reject_untrusted_pointers_without_touching_memory() {
    check_unavailable_accessors(&WASM, &WASM, AbiDescriptor::Wasm32);
    check_unavailable_accessors(&MpkRuntime, &MpkRuntime, AbiDescriptor::LinuxX86_64);
}

#[test]
fn runtime_mmap_uses_host_fd_offset_and_shared_backing() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let fd = unsafe { libc::memfd_create(c"lind-if-map".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0);
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), 8192) }, 0);
    for runtime in runtimes() {
        let value = 0x42u8;
        assert_eq!(
            unsafe { libc::pwrite(fd.as_raw_fd(), (&value as *const u8).cast(), 1, 4096) },
            1
        );
        let mut args = LindMmapArgs {
            address: 0,
            length: 4096,
            prot: libc::PROT_READ | libc::PROT_WRITE,
            flags: libc::MAP_SHARED,
            fd: fd.as_raw_fd(),
            offset: 4096,
        };
        let address = runtime.do_mmap(1, &args, false).unwrap();
        assert_eq!(unsafe { *(address as *const u8) }, value);
        unsafe { *(address as *mut u8) = 0x7b };
        let mut stored = 0u8;
        assert_eq!(
            unsafe { libc::pread(fd.as_raw_fd(), (&mut stored as *mut u8).cast(), 1, 4096) },
            1
        );
        assert_eq!(stored, 0x7b);
        assert_eq!(
            unsafe { libc::munmap(address as *mut libc::c_void, 4096) },
            0
        );
        args.fd = -1;
        assert!(matches!(
            runtime.do_mmap(1, &args, false),
            Err(LindError::Other(Errno::EBADF))
        ));
    }
}
