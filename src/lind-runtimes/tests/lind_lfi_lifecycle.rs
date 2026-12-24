//! LFI Lind-IF lifecycle and 3i dispatch tests using a verified static-PIE
//! guest, the real LFI archive, and Core's cage and thread bookkeeping.

#![cfg(feature = "lfi")]

use ::lind_if::{
    AbiDescriptor, Errno, LindArgVec, LindCloneArgs, LindError, LindInitArgs, LindMmapArgs,
    LindMprotectArgs, LindMunmapArgs, LindRuntime, LindThreadDuplicateArgs, ThreadDuplicateMode,
    UserPtr,
};
use cage::VmmapOps;
use lind_runtimes::lind_lfi::LfiRuntime;
use std::{
    collections::HashMap,
    io::Write,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::PathBuf,
    sync::{
        Arc, Condvar, LazyLock, Mutex, Once,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use sysdefs::constants::lind_platform_const::{RAWPOSIX_CAGEID, RUNTIME_TYPE_LFI, WASMTIME_CAGEID};
use sysdefs::constants::sys_const::{CLONE_THREAD, CLONE_VM};
use sysdefs::constants::syscall_const::{
    BRK_SYSCALL, MMAP_SYSCALL, MPROTECT_SYSCALL, MUNMAP_SYSCALL, SHMAT_SYSCALL, SIGACTION_SYSCALL,
};
use sysdefs::data::fs_struct::KernelSigactionStruct;

static RUNTIME: LfiRuntime = LfiRuntime::new();
static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
static FAIL_MMAP_CAGE: AtomicU64 = AtomicU64::new(0);
static RELEASE_MMAP_CALLS: AtomicU64 = AtomicU64::new(0);
static FORK_TEST_LOCK: Mutex<()> = Mutex::new(());
static CALLS: LazyLock<Mutex<HashMap<u64, Arc<Calls>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static MEMORY_HANDLERS: Once = Once::new();

fn memory_result(result: Result<u64, LindError>) -> i64 {
    match result {
        Ok(value) => value as i64,
        Err(LindError::Other(errno)) => -(errno as i64),
        Err(LindError::MemoryFault(_)) => -(Errno::EFAULT as i64),
    }
}

extern "C" fn mmap_handler(
    _: u64,
    address: u64,
    cage_id: u64,
    length: u64,
    _: u64,
    prot: u64,
    _: u64,
    flags: u64,
    _: u64,
    fd: u64,
    _: u64,
    offset: u64,
    _: u64,
) -> i64 {
    if FAIL_MMAP_CAGE.load(Ordering::Acquire) == cage_id {
        return -(Errno::ENOMEM as i64);
    }
    if cage_id == 1904
        && prot == libc::PROT_NONE as u64
        && flags as i32 & (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED)
            == (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED)
    {
        RELEASE_MMAP_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    memory_result(RUNTIME.do_mmap(
        cage_id,
        &LindMmapArgs {
            address,
            length,
            prot: prot as i32,
            flags: flags as i32,
            fd: fd as i32,
            offset: offset as i64,
        },
        false,
    ))
}

extern "C" fn mprotect_handler(
    _: u64,
    address: u64,
    cage_id: u64,
    length: u64,
    _: u64,
    prot: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
) -> i64 {
    memory_result(
        RUNTIME
            .do_mprotect(
                cage_id,
                &LindMprotectArgs {
                    address,
                    length,
                    prot: prot as i32,
                },
            )
            .map(|()| 0),
    )
}

extern "C" fn munmap_handler(
    _: u64,
    address: u64,
    cage_id: u64,
    length: u64,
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
    memory_result(
        RUNTIME
            .do_munmap(cage_id, &LindMunmapArgs { address, length })
            .map(|()| 0),
    )
}

const PROBE: u64 = 10000;
const EXIT: u64 = 10001;
const CLONE_THREAD_CALL: u64 = 10002;
const THREAD_EXIT: u64 = 10003;
const FORK_CALL: u64 = 10004;
const WAIT_THREAD: u64 = 10005;
const MARK_THREAD: u64 = 10006;
const SIBLING_PROBE: u64 = 0xabcdef;
const FORK_CHILD: u64 = 1916;
const THREAD: u32 = 1;
const CHILD_THREAD: u32 = 2;
const INITIAL: LindCloneArgs = LindCloneArgs {
    flags: 0,
    stack: None,
    tls: None,
};

#[derive(Default)]
struct Calls {
    args: Mutex<Vec<[u64; 12]>>,
    gate: Mutex<(bool, bool)>,
    changed: Condvar,
}

extern "C" fn probe(
    id: u64,
    a1: u64,
    c1: u64,
    a2: u64,
    c2: u64,
    a3: u64,
    c3: u64,
    a4: u64,
    c4: u64,
    a5: u64,
    c5: u64,
    a6: u64,
    c6: u64,
) -> i64 {
    let calls = CALLS.lock().unwrap().get(&id).cloned().unwrap();
    calls
        .args
        .lock()
        .unwrap()
        .push([a1, c1, a2, c2, a3, c3, a4, c4, a5, c5, a6, c6]);
    let mut gate = calls.gate.lock().unwrap();
    gate.0 = true;
    calls.changed.notify_all();
    let (_gate, timeout) = calls
        .changed
        .wait_timeout_while(gate, Duration::from_secs(5), |gate| !gate.1)
        .unwrap();
    if timeout.timed_out() {
        return -(Errno::ETIMEDOUT as i64);
    }
    -123
}

extern "C" fn wait_thread(
    id: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64,
    _: u64, _: u64, _: u64, _: u64, _: u64, _: u64,
) -> i64 {
    let calls = CALLS.lock().unwrap().get(&id).cloned().unwrap();
    let gate = calls.gate.lock().unwrap();
    let (_gate, timeout) = calls.changed
        .wait_timeout_while(gate, Duration::from_secs(5), |gate| !gate.0)
        .unwrap();
    if timeout.timed_out() { -(Errno::ETIMEDOUT as i64) } else { 0 }
}

extern "C" fn mark_thread(
    id: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64,
    _: u64, _: u64, _: u64, _: u64, _: u64, _: u64,
) -> i64 {
    let calls = CALLS.lock().unwrap().get(&id).cloned().unwrap();
    calls.gate.lock().unwrap().0 = true;
    calls.changed.notify_all();
    0
}

extern "C" fn exit(
    id: u64,
    a1: u64,
    c1: u64,
    a2: u64,
    c2: u64,
    a3: u64,
    c3: u64,
    a4: u64,
    c4: u64,
    a5: u64,
    c5: u64,
    a6: u64,
    c6: u64,
) -> i64 {
    let calls = CALLS.lock().unwrap().get(&id).cloned().unwrap();
    calls
        .args
        .lock()
        .unwrap()
        .push([a1, c1, a2, c2, a3, c3, a4, c4, a5, c5, a6, c6]);
    match RUNTIME.terminate_thread(id, THREAD, 33) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("test exit handler failed: {error:?}");
            -(Errno::EIO as i64)
        }
    }
}

extern "C" fn clone_thread(
    id: u64,
    clone_arg: u64,
    _c1: u64,
    _a2: u64,
    _c2: u64,
    _a3: u64,
    _c3: u64,
    _a4: u64,
    _c4: u64,
    _a5: u64,
    _c5: u64,
    _a6: u64,
    _c6: u64,
) -> i64 {
    let args = LindThreadDuplicateArgs {
        mode: ThreadDuplicateMode::PthreadClone,
        clone_args: UserPtr {
            address: clone_arg,
            cage_id: id,
        },
        set_parent_tid: None,
        set_child_tid: None,
        parent_result: CHILD_THREAD as i64,
        child_result: 0,
    };
    match RUNTIME.duplicate_thread(id, THREAD, id, CHILD_THREAD, &args) {
        Ok(()) => CHILD_THREAD as i64,
        Err(error) => {
            eprintln!("test clone handler failed: {error:?}");
            match error {
                LindError::Other(errno) => -(errno as i64),
                LindError::MemoryFault(_) => -(Errno::EFAULT as i64),
            }
        }
    }
}

extern "C" fn fork_thread(
    id: u64, clone_arg: u64, _: u64, _: u64, _: u64, _: u64, _: u64,
    _: u64, _: u64, _: u64, _: u64, _: u64, _: u64,
) -> i64 {
    let clone = unsafe { *(clone_arg as *const sysdefs::data::sys_struct::CloneArgStruct) };
    let args = LindThreadDuplicateArgs {
        mode: ThreadDuplicateMode::SyscallFork,
        clone_args: UserPtr { address: clone_arg, cage_id: id },
        set_parent_tid: (clone.flags & sysdefs::constants::sys_const::CLONE_PARENT_SETTID != 0)
            .then_some(clone.parent_tid),
        set_child_tid: (clone.flags & sysdefs::constants::sys_const::CLONE_CHILD_SETTID != 0)
            .then_some(clone.child_tid),
        parent_result: FORK_CHILD as i64,
        child_result: 0,
    };
    match cage::prepare_cloned_memory(id, FORK_CHILD, &RUNTIME)
        .and_then(|_| cage::vmmap_copier(id, FORK_CHILD, &RUNTIME, Box::new(|| {})))
        .and_then(|copier| RUNTIME.duplicate_cage(id, FORK_CHILD, copier)).and_then(|()| {
        RUNTIME.duplicate_thread(id, THREAD, FORK_CHILD, THREAD, &args)
    }) {
        Ok(()) => FORK_CHILD as i64,
        Err(error) => {
            eprintln!("test fork handler failed: {error:?}");
            let _ = RUNTIME.terminate_cage(FORK_CHILD);
            -(Errno::EIO as i64)
        }
    }
}

extern "C" fn fork_shim(
    _: u64, clone_arg: u64, clone_cage: u64, parent: u64, parent_tid: u64,
    child: u64, _: u64, flags: u64, _: u64, parent_addr: u64, _: u64, child_addr: u64, _: u64,
) -> i64 {
    if flags & sysdefs::constants::sys_const::CLONE_VFORK != 0 {
        cage::vfork_hold(child);
    }
    let args = LindThreadDuplicateArgs {
        mode: ThreadDuplicateMode::SyscallFork,
        clone_args: UserPtr { address: clone_arg, cage_id: clone_cage },
        set_parent_tid: (flags & sysdefs::constants::sys_const::CLONE_PARENT_SETTID != 0)
            .then_some(parent_addr),
        set_child_tid: (flags & sysdefs::constants::sys_const::CLONE_CHILD_SETTID != 0)
            .then_some(child_addr),
        parent_result: child as i64,
        child_result: 0,
    };
    match cage::prepare_cloned_memory(parent, child, &RUNTIME)
        .and_then(|_| {
            if std::env::var_os("LFI_REAL_FORK_FORCE_FAILURE").is_some() {
                Err(LindError::Other(Errno::EBUSY))
            } else {
                cage::vmmap_copier(parent, child, &RUNTIME, Box::new(move || {
                    cage::vfork_release(child);
                    RUNTIME.terminate_cage(child).expect("failed to release child reservation");
                    rawposix::sys_calls::rollback_fork(parent, child);
                }))
                    .and_then(|copier| RUNTIME.duplicate_cage(parent, child, copier))
            }
        }).and_then(|()|
        RUNTIME.duplicate_thread(parent, parent_tid as u32, child, THREAD, &args))
    {
        Ok(()) => child as i64,
        Err(LindError::Other(errno)) => {
            cage::vfork_release(child);
            let _ = RUNTIME.terminate_cage(child);
            -(errno as i64)
        }
        Err(LindError::MemoryFault(_)) => -(Errno::EFAULT as i64),
    }
}

extern "C" fn thread_exit(
    id: u64,
    thread_id: u64,
    _c1: u64,
    _a2: u64,
    _c2: u64,
    _a3: u64,
    _c3: u64,
    _a4: u64,
    _c4: u64,
    _a5: u64,
    _c5: u64,
    _a6: u64,
    _c6: u64,
) -> i64 {
    let Some(calls) = CALLS.lock().unwrap().get(&id).cloned() else {
        return -(Errno::ESRCH as i64);
    };
    calls
        .args
        .lock()
        .unwrap()
        .push([thread_id, id, 0, id, 0, id, 0, id, 0, id, 0, id]);
    match RUNTIME.terminate_thread(id, thread_id as u32, 33) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("test thread exit handler failed: {error:?}");
            -(Errno::EIO as i64)
        }
    }
}

struct Fixture(PathBuf);

impl Fixture {
    fn with_stack_probe() -> Self {
        let mut code = Vec::new();
        emit(&mut code, &[0x48, 0x89, 0xe7]); // mov rdi, rsp
        let mut instruction = vec![0x48, 0xc7, 0xc0];
        instruction.extend((PROBE as u32).to_le_bytes());
        emit(&mut code, &instruction);
        emit(
            &mut code,
            &[0x4c, 0x8d, 0x1d, 0x04, 0, 0, 0, 0x41, 0xff, 0x66, 0xf8],
        );
        let mut instruction = vec![0x48, 0xc7, 0xc0];
        instruction.extend((EXIT as u32).to_le_bytes());
        emit(&mut code, &instruction);
        emit(
            &mut code,
            &[0x4c, 0x8d, 0x1d, 0x04, 0, 0, 0, 0x41, 0xff, 0x66, 0xf8],
        );
        Self::from_code(code)
    }

    fn new() -> Self {
        // A minimal static-PIE image with separate header and RX segments. Runtime calls use
        // LFI's reserved r14/r11 convention; verification remains enabled.
        let mut code = Vec::new();
        for (prefix, register, value) in [
            (0x48, 0xc0, PROBE),
            (0x48, 0xc7, 11),
            (0x48, 0xc6, 22),
            (0x48, 0xc2, 33),
            (0x49, 0xc2, 44),
            (0x49, 0xc0, 55),
            (0x49, 0xc1, 66),
        ] {
            let mut instruction = vec![prefix, 0xc7, register];
            instruction.extend((value as u32).to_le_bytes());
            emit(&mut code, &instruction);
        }
        let runtime_call = [0x4c, 0x8d, 0x1d, 0x04, 0, 0, 0, 0x41, 0xff, 0x66, 0xf8];
        emit(&mut code, &runtime_call);
        emit(&mut code, &[0x48, 0x89, 0xc7]); // mov rax, rdi
        let mut instruction = vec![0x48, 0xc7, 0xc0];
        instruction.extend((EXIT as u32).to_le_bytes());
        emit(&mut code, &instruction);
        emit(&mut code, &runtime_call);

        Self::from_code(code)
    }

    fn with_thread_clone() -> Self {
        let mut code = Vec::new();
        store_rsp(&mut code, 0, (CLONE_VM | CLONE_THREAD) as u32);
        for offset in [8, 16, 24, 32] {
            store_rsp(&mut code, offset, 0);
        }
        emit(&mut code, &[0x48, 0x89, 0xe0]); // mov rax, rsp
        emit(&mut code, &[0x48, 0x2d, 0, 0, 1, 0]); // sub rax, 0x10000
        emit(&mut code, &[0x48, 0x89, 0x44, 0x24, 40]); // mov [rsp+40], rax
        store_rsp(&mut code, 48, 0x8000);
        for offset in [56, 64, 72, 80] {
            store_rsp(&mut code, offset, 0);
        }
        emit(&mut code, &[0x48, 0x89, 0xe7]); // mov rdi, rsp
        let mut instruction = vec![0x48, 0xc7, 0xc0]; // mov rax, clone syscall
        instruction.extend((CLONE_THREAD_CALL as u32).to_le_bytes());
        emit(&mut code, &instruction);
        emit(
            &mut code,
            &[0x4c, 0x8d, 0x1d, 0x04, 0, 0, 0, 0x41, 0xff, 0x66, 0xf8],
        );
        emit(&mut code, &[0x48, 0x85, 0xc0]); // test rax, rax
        let branch = emit(&mut code, &[0x74, 0]); // jz child
        for (thread_id, syscall) in [(THREAD, THREAD_EXIT), (CHILD_THREAD, THREAD_EXIT)] {
            let mut instruction = vec![0x48, 0xc7, 0xc7]; // mov rdi, thread id
            instruction.extend(thread_id.to_le_bytes());
            emit(&mut code, &instruction);
            let mut instruction = vec![0x48, 0xc7, 0xc0]; // mov rax, exit syscall
            instruction.extend((syscall as u32).to_le_bytes());
            emit(&mut code, &instruction);
            emit(
                &mut code,
                &[0x4c, 0x8d, 0x1d, 0x04, 0, 0, 0, 0x41, 0xff, 0x66, 0xf8],
            );
            if thread_id == THREAD {
                let child = code.len();
                code[branch + 1] = u8::try_from(child as isize - (branch + 2) as isize).unwrap();
            }
        }
        Self::from_code(code)
    }

    fn with_multithreaded_fork() -> Self {
        let mut code = Vec::new();
        store_rsp(&mut code, 0, (CLONE_VM | CLONE_THREAD) as u32);
        for offset in [8, 16, 24, 32] {
            store_rsp(&mut code, offset, 0);
        }
        emit(&mut code, &[0x48, 0x89, 0xe0]);
        emit(&mut code, &[0x48, 0x2d, 0, 0, 1, 0]);
        emit(&mut code, &[0x48, 0x89, 0x44, 0x24, 40]);
        store_rsp(&mut code, 48, 0x8000);
        for offset in [56, 64, 72, 80] {
            store_rsp(&mut code, offset, 0);
        }
        emit(&mut code, &[0x48, 0x89, 0xe7]);
        let runtime_call = [0x4c, 0x8d, 0x1d, 0x04, 0, 0, 0, 0x41, 0xff, 0x66, 0xf8];
        let mut clone = vec![0x48, 0xc7, 0xc0];
        clone.extend((CLONE_THREAD_CALL as u32).to_le_bytes());
        emit(&mut code, &clone);
        emit(&mut code, &runtime_call);
        emit(&mut code, &[0x48, 0x85, 0xc0]);
        let branch = emit(&mut code, &[0x0f, 0x84, 0, 0, 0, 0]);

        for syscall in [WAIT_THREAD, libc::SYS_fork as u64] {
            let mut instruction = vec![0x48, 0xc7, 0xc0];
            instruction.extend((syscall as u32).to_le_bytes());
            emit(&mut code, &instruction);
            emit(&mut code, &runtime_call);
        }
        emit(&mut code, &[0x48, 0x89, 0xc7]);
        let mut probe = vec![0x48, 0xc7, 0xc0];
        probe.extend((PROBE as u32).to_le_bytes());
        emit(&mut code, &probe);
        emit(&mut code, &runtime_call);
        let mut exit_main = vec![0x48, 0xc7, 0xc7];
        exit_main.extend(THREAD.to_le_bytes());
        emit(&mut code, &exit_main);
        let mut exit = vec![0x48, 0xc7, 0xc0];
        exit.extend((THREAD_EXIT as u32).to_le_bytes());
        emit(&mut code, &exit);
        emit(&mut code, &runtime_call);

        let sibling = code.len();
        let displacement = (sibling as i32 - (branch + 6) as i32).to_le_bytes();
        code[branch + 2..branch + 6].copy_from_slice(&displacement);
        let mut mark = vec![0x48, 0xc7, 0xc0];
        mark.extend((MARK_THREAD as u32).to_le_bytes());
        emit(&mut code, &mark);
        emit(&mut code, &runtime_call);
        emit(&mut code, &[0xb9, 0x80, 0x96, 0x98, 0x00]); // mov ecx, 10000000
        let loop_start = emit(&mut code, &[0x48, 0x83, 0x44, 0x24, 0xf8, 0x01]);
        emit(&mut code, &[0xff, 0xc9]);
        let jump = emit(&mut code, &[0x75, 0]);
        code[jump + 1] = (loop_start as i8).wrapping_sub((jump + 2) as i8) as u8;
        let mut sibling_arg = vec![0x48, 0xc7, 0xc7];
        sibling_arg.extend((SIBLING_PROBE as u32).to_le_bytes());
        emit(&mut code, &sibling_arg);
        emit(&mut code, &probe);
        emit(&mut code, &runtime_call);
        let mut exit_sibling = vec![0x48, 0xc7, 0xc7];
        exit_sibling.extend(CHILD_THREAD.to_le_bytes());
        emit(&mut code, &exit_sibling);
        emit(&mut code, &exit);
        emit(&mut code, &runtime_call);
        Self::from_code(code)
    }

    fn with_fork(native: bool, tids: bool, vfork: bool) -> Self {
        let mut code = Vec::new();
        for offset in (0..=80).step_by(8) {
            store_rsp(&mut code, offset, 0);
        }
        store_rsp(&mut code, 120, 0x1234);
        if native {
            // Preserve a word in the adapter's temporary stack region.
            emit(&mut code, &[0x48, 0xc7, 0x84, 0x24, 0x20, 0xff, 0xff, 0xff, 0x78, 0x56, 0x34, 0x12]);
            let mut clone_flags = 17u32;
            if tids {
                clone_flags |= (sysdefs::constants::sys_const::CLONE_PARENT_SETTID
                    | sysdefs::constants::sys_const::CLONE_CHILD_SETTID
                    | sysdefs::constants::sys_const::CLONE_CHILD_CLEARTID) as u32;
            }
            let mut instruction = vec![0x48, 0xc7, 0xc7];
            instruction.extend(clone_flags.to_le_bytes());
            emit(&mut code, &instruction);
            for instruction in [
                &[0x48, 0x31, 0xf6][..], &[0x48, 0x31, 0xd2],
                &[0x4d, 0x31, 0xd2], &[0x4d, 0x31, 0xc0],
            ] {
                emit(&mut code, instruction);
            }
            if tids {
                emit(&mut code, &[0x48, 0x8d, 0x54, 0x24, 24]); // lea rdx, [rsp+24]
                emit(&mut code, &[0x4c, 0x8d, 0x54, 0x24, 16]); // lea r10, [rsp+16]
            }
        } else {
            emit(&mut code, &[0x48, 0x89, 0xe7]); // mov rdi, rsp
        }
        let mut instruction = vec![0x48, 0xc7, 0xc0];
        instruction.extend((if vfork {
            libc::SYS_vfork as u32
        } else if native {
            libc::SYS_clone as u32
        } else {
            FORK_CALL as u32
        }).to_le_bytes());
        emit(&mut code, &instruction);
        let runtime_call = [0x4c, 0x8d, 0x1d, 0x04, 0, 0, 0, 0x41, 0xff, 0x66, 0xf8];
        emit(&mut code, &runtime_call);
        emit(&mut code, &[0x48, 0x89, 0xc7]); // mov rdi, rax
        emit(&mut code, &[0x48, 0x89, 0xe6]); // mov rsi, rsp
        let mut instruction = vec![0x48, 0xc7, 0xc0];
        instruction.extend((PROBE as u32).to_le_bytes());
        emit(&mut code, &instruction);
        emit(&mut code, &runtime_call);
        let mut instruction = vec![0x48, 0xc7, 0xc0];
        instruction.extend((EXIT as u32).to_le_bytes());
        emit(&mut code, &instruction);
        emit(&mut code, &runtime_call);
        Self::from_code(code)
    }

    fn from_code(code: Vec<u8>) -> Self {
        let mut image = vec![0u8; 8192];
        image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        image[16..18].copy_from_slice(&3u16.to_le_bytes());
        image[18..20].copy_from_slice(&62u16.to_le_bytes());
        image[20..24].copy_from_slice(&1u32.to_le_bytes());
        image[24..32].copy_from_slice(&4096u64.to_le_bytes());
        image[32..40].copy_from_slice(&64u64.to_le_bytes());
        image[52..54].copy_from_slice(&64u16.to_le_bytes());
        image[54..56].copy_from_slice(&56u16.to_le_bytes());
        image[56..58].copy_from_slice(&2u16.to_le_bytes());
        image[64..68].copy_from_slice(&1u32.to_le_bytes());
        image[68..72].copy_from_slice(&5u32.to_le_bytes());
        for offset in [72, 80, 96, 104, 112] {
            image[offset..offset + 8].copy_from_slice(&4096u64.to_le_bytes());
        }
        image[120..124].copy_from_slice(&1u32.to_le_bytes());
        image[124..128].copy_from_slice(&4u32.to_le_bytes());
        for offset in [152, 160, 168] {
            image[offset..offset + 8].copy_from_slice(&4096u64.to_le_bytes());
        }
        image[4096..].fill(0xcc);
        image[4096..4096 + code.len()].copy_from_slice(&code);
        let path = std::env::temp_dir().join(format!(
            "lind-lfi-guest-{}-{}.elf",
            std::process::id(),
            NEXT_FILE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap()
            .write_all(&image)
            .unwrap();
        Self(path)
    }
}

fn store_rsp(code: &mut Vec<u8>, offset: u8, value: u32) {
    let mut instruction = if offset == 0 {
        vec![0x48, 0xc7, 0x04, 0x24]
    } else {
        vec![0x48, 0xc7, 0x44, 0x24, offset]
    };
    instruction.extend(value.to_le_bytes());
    emit(code, &instruction);
}

fn emit(code: &mut Vec<u8>, instruction: &[u8]) -> usize {
    // LFI forbids instructions spanning a 32-byte verification bundle.
    while code.len() % 32 + instruction.len() > 32 {
        code.push(0x90);
    }
    let offset = code.len();
    code.extend_from_slice(instruction);
    offset
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0) {
            eprintln!("cannot remove test ELF {}: {error}", self.0.display());
        }
    }
}

struct TestCage {
    id: u64,
    core: Arc<cage::Cage>,
    calls: Arc<Calls>,
}

impl TestCage {
    fn new(id: u64) -> Self {
        RUNTIME.register();
        MEMORY_HANDLERS.call_once(|| {
            sysdefs::constants::err_const::VERBOSE.get_or_init(|| 0);
            for (number, handler) in [
                (MMAP_SYSCALL as u64, mmap_handler as threei::RawCallFunc),
                (
                    MPROTECT_SYSCALL as u64,
                    mprotect_handler as threei::RawCallFunc,
                ),
                (MUNMAP_SYSCALL as u64, munmap_handler as threei::RawCallFunc),
            ] {
                assert_eq!(
                    threei::register_handler(
                        0,
                        WASMTIME_CAGEID,
                        RAWPOSIX_CAGEID,
                        number,
                        RUNTIME_TYPE_LFI,
                        WASMTIME_CAGEID,
                        handler as *const () as u64,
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
        });
        cage::add_cage(id, cage::Cage::new(id, id, "/".into(), RUNTIME_TYPE_LFI));
        let core = cage::get_cage(id).unwrap();
        rawposix::init::register_rawposix_syscall(id);
        let calls = Arc::new(Calls::default());
        CALLS.lock().unwrap().insert(id, calls.clone());
        for (number, handler) in [
            (PROBE, probe as threei::RawCallFunc),
            (EXIT, exit as threei::RawCallFunc),
            (CLONE_THREAD_CALL, clone_thread as threei::RawCallFunc),
            (THREAD_EXIT, thread_exit as threei::RawCallFunc),
            (FORK_CALL, fork_thread as threei::RawCallFunc),
            (WAIT_THREAD, wait_thread as threei::RawCallFunc),
            (MARK_THREAD, mark_thread as threei::RawCallFunc),
        ] {
            assert_eq!(
                threei::register_handler(
                    id,
                    id,
                    id,
                    number,
                    RUNTIME_TYPE_LFI,
                    RAWPOSIX_CAGEID,
                    handler as *const () as u64,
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
        Self { id, core, calls }
    }

    fn try_load(&self, fixture: &Fixture) -> Result<(), LindError> {
        let checkpoint = cage::VmmapCheckpoint::new(self.core.clone());
        let old_runtime = threei::get_cage_runtime(self.id);
        let length = RUNTIME.reservation_size()?;
        let base = RUNTIME.do_mmap(
            self.id,
            &LindMmapArgs {
                address: 0,
                length,
                prot: libc::PROT_NONE,
                flags: libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                fd: -1,
                offset: 0,
            },
            true,
        )?;
        let result = (|| {
            cage::initialize_reserved_vmmap(
                &self.core, base, length, RUNTIME.guest_address_bits()?,
                RUNTIME.syscall_pointer_translation(),
            )?;
            threei::set_cage_runtime(self.id, RUNTIME_TYPE_LFI);
            RUNTIME.init_cage(self.id, fixture.0.to_str().unwrap(), &args(), false)?;
            cage::initialize_heap(&self.core)?;
            Ok(())
        })();
        if result.is_ok() {
            checkpoint.commit();
        } else {
            RUNTIME.terminate_cage(self.id).unwrap();
            if let Some(previous) = old_runtime {
                threei::set_cage_runtime(self.id, previous);
            }
        }
        result
    }

    fn load(&self, fixture: &Fixture) {
        self.try_load(fixture).unwrap();
    }

    fn release(&self) {
        self.calls.gate.lock().unwrap().1 = true;
        self.calls.changed.notify_all();
    }

    fn wait_for_exit(&self, status: i32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while cage::get_cage(self.id).is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            cage::get_cage(self.id).is_none(),
            "LFI worker did not retire"
        );
        assert!(
            matches!(*self.core.final_exit_status.read(), Some(cage::ExitStatus::Exited(value)) if value == status)
        );
        assert!(self.core.epoch_handler.is_empty());
        assert_eq!(threei::get_cage_runtime(self.id), None);
        assert_eq!(
            RUNTIME.get_cage_abi(self.id),
            Err(LindError::Other(Errno::ENOENT))
        );
    }
}

impl Drop for TestCage {
    fn drop(&mut self) {
        self.release();
        if let Err(error) = RUNTIME.terminate_cage(self.id)
            && error != LindError::Other(Errno::ENOENT)
        {
            eprintln!("test cage {} cleanup: {error:?}", self.id);
            return;
        }
        cage::remove_cage(self.id);
        CALLS.lock().unwrap().remove(&self.id);
    }
}

fn args() -> LindInitArgs {
    LindInitArgs {
        argv: LindArgVec::Host(vec![b"test".to_vec()]),
        envp: LindArgVec::Host(vec![b"LFI_TEST=1".to_vec()]),
        options: None,
    }
}

fn memory_syscall(id: u64, number: i32, args: [u64; 6]) -> i64 {
    threei::make_syscall(
        id,
        number as u64,
        0,
        id,
        args[0],
        id,
        args[1],
        id,
        args[2],
        id,
        args[3],
        id,
        args[4],
        id,
        args[5],
        id,
    )
}

/// The real 3i -> RawPOSIX -> LFI path records mappings, verifies code,
/// restores writable pages after failed verification, removes unmapped pages,
/// and preserves heap bookkeeping on overlapping or failed growth.
#[test]
fn memory_dispatch_tracks_and_verifies_guest_mappings() {
    let cage = TestCage::new(1904);
    cage.load(&Fixture::new());
    let page = 4096u64;
    let addr = memory_syscall(
        cage.id,
        MMAP_SYSCALL,
        [
            0,
            page,
            (libc::PROT_READ | libc::PROT_WRITE) as u64,
            (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as u64,
            u64::MAX,
            0,
        ],
    );
    assert!(addr > 0);
    let addr = addr as u64;
    let protection = || {
        let map = cage.core.vmmap.read();
        map.find_page(map.user_to_page_num(addr as usize))
            .map(|entry| entry.prot)
    };
    assert_eq!(protection(), Some(libc::PROT_READ | libc::PROT_WRITE));
    let ptr = RUNTIME.get_host_address(cage.id, addr).unwrap() as *mut u8;
    unsafe { ptr.write(42) };
    assert_eq!(
        memory_syscall(
            cage.id,
            MMAP_SYSCALL,
            [
                addr,
                page,
                (libc::PROT_READ | libc::PROT_WRITE) as u64,
                (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED) as u64,
                u64::MAX,
                0,
            ],
        ),
        addr as i64
    );
    assert_eq!(unsafe { ptr.read() }, 0);
    assert_eq!(
        memory_syscall(
            cage.id,
            MMAP_SYSCALL,
            [
                addr,
                page,
                (libc::PROT_READ | libc::PROT_EXEC) as u64,
                (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED) as u64,
                u64::MAX,
                0,
            ],
        ),
        -(Errno::EACCES as i64)
    );
    assert_eq!(protection(), Some(libc::PROT_READ | libc::PROT_WRITE));
    unsafe {
        std::ptr::write_bytes(ptr, 0xcc, page as usize);
        ptr.write(0x0f);
        ptr.add(1).write(0x05);
    }
    let rx = (libc::PROT_READ | libc::PROT_EXEC) as u64;
    assert!(memory_syscall(cage.id, MPROTECT_SYSCALL, [addr, page, rx, 0, 0, 0]) < 0);
    assert_eq!(protection(), Some(libc::PROT_READ | libc::PROT_WRITE));
    unsafe {
        ptr.write(0xcc);
        ptr.add(1).write(0xcc);
    }
    assert_eq!(
        memory_syscall(cage.id, MPROTECT_SYSCALL, [addr, page, rx, 0, 0, 0]),
        0
    );
    assert_eq!(protection(), Some(rx as i32));
    cage.core.finish_initialization();
    assert_eq!(
        memory_syscall(cage.id, MPROTECT_SYSCALL, [addr, page, rx, 0, 0, 0]),
        -(Errno::EINVAL as i64)
    );
    FAIL_MMAP_CAGE.store(cage.id, Ordering::Release);
    assert_eq!(
        memory_syscall(cage.id, MUNMAP_SYSCALL, [addr, page, 0, 0, 0, 0]),
        -(Errno::ENOMEM as i64)
    );
    FAIL_MMAP_CAGE.store(0, Ordering::Release);
    assert_eq!(protection(), Some(rx as i32));
    let release_calls = RELEASE_MMAP_CALLS.load(Ordering::Relaxed);
    assert_eq!(
        memory_syscall(cage.id, MUNMAP_SYSCALL, [addr, page, 0, 0, 0, 0]),
        0
    );
    assert_eq!(
        RELEASE_MMAP_CALLS.load(Ordering::Relaxed),
        release_calls + 1
    );
    assert_eq!(protection(), None);
    assert_eq!(
        memory_syscall(
            cage.id,
            MPROTECT_SYSCALL,
            [addr, page, libc::PROT_READ as u64, 0, 0, 0]
        ),
        -(Errno::ENOMEM as i64)
    );
    assert_eq!(
        memory_syscall(
            cage.id,
            MMAP_SYSCALL,
            [
                addr,
                page,
                libc::PROT_NONE as u64,
                (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED) as u64,
                u64::MAX,
                0,
            ],
        ),
        addr as i64
    );
    assert_eq!(
        memory_syscall(
            cage.id,
            MPROTECT_SYSCALL,
            [addr, page, libc::PROT_READ as u64, 0, 0, 0]
        ),
        0
    );
    assert_eq!(unsafe { ptr.read() }, 0);
    assert_eq!(
        memory_syscall(cage.id, MUNMAP_SYSCALL, [addr, page, 0, 0, 0, 0]),
        0
    );
    let shared = memory_syscall(
        cage.id,
        MMAP_SYSCALL,
        [
            0,
            page,
            (libc::PROT_READ | libc::PROT_WRITE) as u64,
            (libc::MAP_SHARED | libc::MAP_ANONYMOUS) as u64,
            u64::MAX,
            0,
        ],
    );
    assert!(shared > 0);
    assert_eq!(
        RUNTIME.do_mprotect(
            cage.id,
            &LindMprotectArgs {
                address: shared as u64,
                length: page,
                prot: rx as i32,
            },
        ),
        Err(LindError::Other(Errno::EACCES))
    );
    assert_eq!(
        memory_syscall(cage.id, MUNMAP_SYSCALL, [shared as u64, page, 0, 0, 0, 0]),
        0
    );
    assert_eq!(
        memory_syscall(cage.id, SHMAT_SYSCALL, [0, 0, 0, 0, 0, 0]),
        -(Errno::ENOSYS as i64)
    );
    let heap = memory_syscall(cage.id, BRK_SYSCALL, [0; 6]) as u64;
    let flags = (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED) as u64;
    let rw = (libc::PROT_READ | libc::PROT_WRITE) as u64;
    assert_eq!(
        memory_syscall(
            cage.id,
            MMAP_SYSCALL,
            [heap + page, page, rw, flags, u64::MAX, 0]
        ),
        (heap + page) as i64
    );
    assert!(memory_syscall(cage.id, BRK_SYSCALL, [heap + 2 * page, 0, 0, 0, 0, 0]) < 0);
    assert_eq!(memory_syscall(cage.id, BRK_SYSCALL, [0; 6]), heap as i64);
    assert_eq!(
        memory_syscall(cage.id, MUNMAP_SYSCALL, [heap + page, page, 0, 0, 0, 0]),
        0
    );
    FAIL_MMAP_CAGE.store(cage.id, Ordering::Release);
    let failed = memory_syscall(cage.id, BRK_SYSCALL, [heap + page, 0, 0, 0, 0, 0]);
    FAIL_MMAP_CAGE.store(0, Ordering::Release);
    assert_eq!(failed, -(Errno::ENOMEM as i64));
    assert_eq!(memory_syscall(cage.id, BRK_SYSCALL, [0; 6]), heap as i64);
    assert_eq!(
        memory_syscall(cage.id, BRK_SYSCALL, [heap + page, 0, 0, 0, 0, 0]),
        (heap + page) as i64
    );
    {
        let map = cage.core.vmmap.read();
        assert_eq!(
            map.find_page(map.user_to_page_num(heap as usize))
                .unwrap()
                .prot,
            rw as i32
        );
    }
    assert_eq!(
        memory_syscall(cage.id, BRK_SYSCALL, [heap, 0, 0, 0, 0, 0]),
        heap as i64
    );
}

#[test]
fn shared_file_mappings_keep_their_backing_and_cannot_be_executable() {
    let cage = TestCage::new(1912);
    cage.load(&Fixture::new());
    let page = 4096u64;
    let fd = unsafe { libc::memfd_create(c"lfi-shared-test".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0);
    let file = unsafe { OwnedFd::from_raw_fd(fd) };
    assert_eq!(unsafe { libc::ftruncate(file.as_raw_fd(), (2 * page) as i64) }, 0);

    let map_file = || {
        let address = memory_syscall(
            cage.id,
            MMAP_SYSCALL,
            [
                0,
                page,
                (libc::PROT_READ | libc::PROT_WRITE) as u64,
                (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as u64,
                u64::MAX,
                0,
            ],
        );
        assert!(address > 0);
        assert_eq!(
            RUNTIME.do_mmap(
                cage.id,
                &LindMmapArgs {
                    address: address as u64,
                    length: page,
                    prot: libc::PROT_READ | libc::PROT_WRITE,
                    flags: libc::MAP_SHARED | libc::MAP_FIXED,
                    fd: file.as_raw_fd(),
                    offset: page as i64,
                },
                false,
            ),
            Ok(address as u64)
        );
        address as u64
    };
    let first = map_file();
    let second = map_file();
    let first_ptr = RUNTIME.get_host_address(cage.id, first).unwrap() as *mut u8;
    let second_ptr = RUNTIME.get_host_address(cage.id, second).unwrap() as *mut u8;
    unsafe { first_ptr.write(0x5a) };
    assert_eq!(unsafe { second_ptr.read() }, 0x5a);
    let mut byte = 0u8;
    assert_eq!(
        unsafe {
            libc::pread(file.as_raw_fd(), (&mut byte as *mut u8).cast(), 1, page as i64)
        },
        1
    );
    assert_eq!(byte, 0x5a);
    assert_eq!(
        RUNTIME.do_mprotect(
            cage.id,
            &LindMprotectArgs {
                address: second,
                length: page,
                prot: libc::PROT_READ | libc::PROT_EXEC,
            },
        ),
        Err(LindError::Other(Errno::EACCES))
    );
    drop(file);
    unsafe { second_ptr.write(0xa5) };
    assert_eq!(unsafe { first_ptr.read() }, 0xa5);
}

/// A failed LFI replacement can discard the old host mapping while Core still
/// records it; the runtime reports the failure and warns about this limitation.
#[test]
fn failed_fixed_replacement_reports_error() {
    let cage = TestCage::new(1906);
    cage.load(&Fixture::new());
    let page = 4096u64;
    let addr = memory_syscall(
        cage.id,
        MMAP_SYSCALL,
        [
            0,
            page,
            (libc::PROT_READ | libc::PROT_WRITE) as u64,
            (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as u64,
            u64::MAX,
            0,
        ],
    );
    assert!(addr > 0);
    let host = RUNTIME.get_host_address(cage.id, addr as u64).unwrap();
    assert!(
        RUNTIME
            .do_mmap(
                cage.id,
                &LindMmapArgs {
                    address: host,
                    length: page,
                    prot: libc::PROT_READ,
                    flags: libc::MAP_PRIVATE | libc::MAP_FIXED,
                    fd: -1,
                    offset: 0,
                },
                false,
            )
            .is_err()
    );
    let map = cage.core.vmmap.read();
    assert!(map.find_page(map.user_to_page_num(addr as usize)).is_some());
    drop(map);
    assert!(
        RUNTIME
            .do_mprotect(
                cage.id,
                &LindMprotectArgs {
                    address: host,
                    length: page,
                    prot: libc::PROT_READ,
                },
            )
            .is_err()
    );
}

/// A core-context main thread receives a Linux-aligned argv/envp/auxv stack,
/// and both its stack and the executable image appear in Core's vmmap. The
/// load bias honors large segment alignment, and guest entry ends executable
/// protection changes.
#[test]
fn core_context_has_linux_startup_stack_and_tracked_image() {
    let fixture = Fixture::with_stack_probe();
    let mut image = std::fs::read(&fixture.0).unwrap();
    for offset in [112, 168] {
        image[offset..offset + 8].copy_from_slice(&(2u64 * 1024 * 1024).to_le_bytes());
    }
    std::fs::write(&fixture.0, image).unwrap();
    let cage = TestCage::new(1905);
    assert!(cage.core.is_initializing.load(Ordering::Acquire));
    cage.load(&fixture);
    assert!(cage.core.is_initializing.load(Ordering::Acquire));
    RUNTIME.create_thread(cage.id, THREAD, &INITIAL).unwrap();
    let gate = cage.calls.gate.lock().unwrap();
    let (gate, timeout) = cage
        .calls
        .changed
        .wait_timeout_while(gate, Duration::from_secs(5), |gate| !gate.0)
        .unwrap();
    assert!(!timeout.timed_out());
    drop(gate);
    assert!(!cage.core.is_initializing.load(Ordering::Acquire));
    let sp = cage.calls.args.lock().unwrap()[0][0] as usize;
    assert_eq!(sp % 16, 0);
    assert_eq!(
        memory_syscall(
            cage.id,
            MPROTECT_SYSCALL,
            [
                (sp & !4095) as u64,
                4096,
                (libc::PROT_READ | libc::PROT_EXEC) as u64,
                0,
                0,
                0,
            ],
        ),
        -(Errno::EINVAL as i64)
    );
    let words = unsafe { std::slice::from_raw_parts(sp as *const usize, 40) };
    assert_eq!(words[0], 1);
    assert_eq!(
        unsafe { std::ffi::CStr::from_ptr(words[1] as *const i8) }.to_bytes(),
        b"test"
    );
    assert_eq!(words[2], 0);
    assert_eq!(
        unsafe { std::ffi::CStr::from_ptr(words[3] as *const i8) }.to_bytes(),
        b"LFI_TEST=1"
    );
    assert_eq!(words[4], 0);
    let aux = words[5..]
        .chunks_exact(2)
        .take_while(|pair| pair[0] != 0)
        .map(|pair| (pair[0], pair[1]))
        .collect::<HashMap<_, _>>();
    assert_eq!(aux[&(libc::AT_PHNUM as usize)], 2);
    assert_eq!(aux[&(libc::AT_PAGESZ as usize)], 4096);
    assert_eq!(aux[&(libc::AT_PHDR as usize)] % (2 * 1024 * 1024), 64);
    let map = cage.core.vmmap.read();
    let page_for = |address: usize| map.find_page(map.user_to_page_num(address)).unwrap().prot;
    assert_eq!(page_for(sp), libc::PROT_READ | libc::PROT_WRITE);
    assert_eq!(page_for(aux[&(libc::AT_PHDR as usize)]), libc::PROT_READ);
    assert_eq!(
        page_for(aux[&(libc::AT_ENTRY as usize)]),
        libc::PROT_READ | libc::PROT_EXEC
    );
    drop(map);
    cage.release();
    cage.wait_for_exit(33);
}

/// Reject thread creation before initialization, staging, invalid arguments
/// and unverified code; verify duplicate initialization and teardown.
#[test]
fn reservation_exists_before_image_and_is_released_without_initialization() {
    let cage = TestCage::new(1908);
    let fixture = Fixture::new();
    assert_eq!(
        RUNTIME.init_cage(cage.id, fixture.0.to_str().unwrap(), &args(), false),
        Err(LindError::Other(Errno::ENOENT))
    );
    let length = RUNTIME.reservation_size().unwrap();
    let request = LindMmapArgs {
        address: 0,
        length,
        prot: libc::PROT_NONE,
        flags: libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
        fd: -1,
        offset: 0,
    };
    let base = RUNTIME.do_mmap(cage.id, &request, true).unwrap();
    assert_eq!(base % 4096, 0);
    assert_eq!(RUNTIME.guest_address_bits().unwrap(), 64);
    assert_eq!(
        RUNTIME.do_mmap(cage.id, &request, true),
        Err(LindError::Other(Errno::EBUSY))
    );
    assert_eq!(
        RUNTIME.create_thread(cage.id, THREAD, &INITIAL),
        Err(LindError::Other(Errno::EINVAL))
    );
    RUNTIME.terminate_cage(cage.id).unwrap();
}

#[test]
fn lfi_guards_are_recorded_and_guest_operations_cannot_remove_them() {
    let fixture = Fixture::new();
    let cage = TestCage::new(1911);
    cage.load(&fixture);
    let (base, length, image_page, image_prot) = {
        let map = cage.core.vmmap.read();
        let guards: Vec<_> = map
            .double_ended_iter()
            .filter(|(_, entry)| {
                entry.flags & sysdefs::constants::fs_const::MAP_RUNTIME as i32 != 0
            })
            .map(|(_, entry)| (entry.page_num, entry.npages))
            .collect();
        assert_eq!(guards.len(), 2);
        assert_eq!(guards[0], (0, 128 * 1024 / 4096));
        assert_eq!(guards[1].0 + guards[1].1, map.end_address);
        let image = map
            .double_ended_iter()
            .find(|(_, entry)| entry.prot & libc::PROT_EXEC != 0)
            .unwrap()
            .1;
        (
            map.guest_base as u64,
            (map.end_address * 4096) as u64,
            image.page_num,
            image.prot,
        )
    };
    cage.core.finish_initialization();
    assert_eq!(
        memory_syscall(
            cage.id,
            MMAP_SYSCALL,
            [
                0,
                4096,
                libc::PROT_NONE as u64,
                (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS
                    | sysdefs::constants::fs_const::MAP_RUNTIME as i32) as u64,
                u64::MAX,
                0,
            ]
        ),
        -(Errno::EINVAL as i64)
    );
    assert_eq!(
        memory_syscall(cage.id, MUNMAP_SYSCALL, [base, length, 0, 0, 0, 0]),
        -(Errno::EINVAL as i64)
    );
    let image_address = base + image_page as u64 * 4096;
    assert_eq!(
        memory_syscall(
            cage.id,
            MUNMAP_SYSCALL,
            [image_address, base + length - image_address, 0, 0, 0, 0,]
        ),
        -(Errno::EINVAL as i64)
    );
    assert_eq!(
        memory_syscall(
            cage.id,
            MPROTECT_SYSCALL,
            [base, 4096, libc::PROT_READ as u64, 0, 0, 0]
        ),
        -(Errno::EINVAL as i64)
    );
    assert_eq!(
        memory_syscall(
            cage.id,
            MMAP_SYSCALL,
            [
                base,
                4096,
                libc::PROT_NONE as u64,
                (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED) as u64,
                u64::MAX,
                0,
            ]
        ),
        -(Errno::EINVAL as i64)
    );
    let map = cage.core.vmmap.read();
    assert_eq!(map.find_page(image_page).unwrap().prot, image_prot);
    for page in [0, map.end_address - 1] {
        let guard = map.find_page(page).unwrap();
        assert_ne!(guard.flags & sysdefs::constants::fs_const::MAP_RUNTIME as i32, 0);
        assert_eq!(guard.backing, cage::MemoryBackingType::Anonymous);
    }
}

#[test]
fn image_lifecycle_and_setup_errors() {
    let fixture = Fixture::new();
    let cage = TestCage::new(1900);
    assert_eq!(
        RUNTIME.create_thread(cage.id, THREAD, &INITIAL),
        Err(LindError::Other(Errno::ENOENT))
    );
    assert_eq!(
        RUNTIME.init_cage(cage.id, fixture.0.to_str().unwrap(), &args(), true),
        Err(LindError::Other(Errno::ENOSYS))
    );
    let invalid = LindInitArgs {
        argv: LindArgVec::Host(vec![b"bad\0arg".to_vec()]),
        ..args()
    };
    assert_eq!(
        RUNTIME.init_cage(cage.id, fixture.0.to_str().unwrap(), &invalid, false),
        Err(LindError::Other(Errno::EINVAL))
    );
    let invalid = LindInitArgs {
        argv: LindArgVec::Host(vec![vec![b'a'; 1025]]),
        ..args()
    };
    assert_eq!(
        RUNTIME.init_cage(cage.id, fixture.0.to_str().unwrap(), &invalid, false),
        Err(LindError::Other(Errno::EBIG))
    );
    let unverified = Fixture::new();
    let mut image = std::fs::read(&unverified.0).unwrap();
    image[4096..4098].copy_from_slice(&[0x0f, 0x05]); // unrewritten syscall
    std::fs::write(&unverified.0, image).unwrap();
    {
        let mut map = cage.core.vmmap.write();
        map.set_bases(0x100000, 0);
        map.start_address = 3;
        map.end_address = 200;
        map.heap_start = 100;
    }
    assert_eq!(
        cage.try_load(&unverified),
        Err(LindError::Other(Errno::ENOEXEC))
    );
    assert_eq!(
        RUNTIME.get_cage_abi(cage.id),
        Err(LindError::Other(Errno::ENOENT))
    );
    {
        let map = cage.core.vmmap.read();
        assert!(map.first_entry().is_none());
        assert_eq!(map.host_base, Some(0x100000));
        assert_eq!(map.guest_base, 0);
        assert_eq!(map.start_address, 3);
        assert_eq!(map.end_address, 200);
        assert_eq!(map.heap_start, 100);
        assert_eq!(map.user_addr_bit_width, cage::VmmapBitWidth::Vmmap32Bit);
    }
    let overlap = Fixture::new();
    let mut image = std::fs::read(&overlap.0).unwrap();
    image[128..136].copy_from_slice(&4096u64.to_le_bytes());
    image[136..144].copy_from_slice(&4096u64.to_le_bytes());
    std::fs::write(&overlap.0, image).unwrap();
    assert_eq!(
        cage.try_load(&overlap),
        Err(LindError::Other(Errno::ENOEXEC))
    );
    assert!(cage.core.vmmap.read().first_entry().is_none());
    cage.load(&fixture);
    {
        let map = cage.core.vmmap.read();
        assert_eq!(map.user_addr_bit_width, cage::VmmapBitWidth::Vmmap64Bit);
        assert_eq!(map.host_base, Some(map.guest_base));
        assert!(map.start_address < map.heap_start);
        assert!(map.heap_start < map.end_address);
    }
    assert_eq!(
        RUNTIME.get_cage_abi(cage.id),
        Ok(AbiDescriptor::LinuxX86_64)
    );
    assert_eq!(
        RUNTIME.init_cage(cage.id, fixture.0.to_str().unwrap(), &args(), false),
        Err(LindError::Other(Errno::EBUSY))
    );
    assert_eq!(
        RUNTIME.terminate_thread(cage.id, THREAD, 0),
        Err(LindError::Other(Errno::ESRCH))
    );
    RUNTIME.terminate_cage(cage.id).unwrap();
    assert_eq!(
        RUNTIME.terminate_cage(cage.id),
        Err(LindError::Other(Errno::ENOENT))
    );
    cage.load(&fixture);
    RUNTIME.terminate_cage(cage.id).unwrap();
}

/// A running guest forwards six arguments and their cage IDs through 3i,
/// receives a negative result, then self-terminates after handler unwind.
#[test]
fn guest_syscalls_dispatch_to_threei_and_self_exit_after_unwind() {
    let fixture = Fixture::new();
    let cage = TestCage::new(1901);
    cage.load(&fixture);
    cage.release();
    RUNTIME.create_thread(cage.id, THREAD, &INITIAL).unwrap();
    cage.wait_for_exit(33);
    let calls = cage.calls.args.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0],
        [
            11, cage.id, 22, cage.id, 33, cage.id, 44, cage.id, 55, cage.id, 66, cage.id
        ]
    );
    assert_eq!(calls[1][0] as i64, -123);
    assert_eq!(calls[1][1], cage.id);
}

fn compile_musl_guest(source: &str, defines: &[String]) -> Fixture {
    let compiler = std::env::var_os("LFI_CC").expect("LFI_CC must name the LFI musl compiler");
    let path = std::env::temp_dir().join(format!(
        "lind-lfi-musl-{}-{}.lfi",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join(source);
    let status = std::process::Command::new(compiler)
        .args(["-static-pie", "-O2"])
        .args(defines)
        .arg(source)
        .arg("-o")
        .arg(&path)
        .status()
        .expect("failed to run the LFI musl compiler");
    assert!(status.success(), "LFI musl guest compilation failed");
    Fixture(path)
}

#[test]
#[ignore = "requires LFI_CC and the LFI musl cross-compiler"]
fn musl_signal_handlers_return_through_rt_sigreturn() {
    let fixture = compile_musl_guest("lfi_signal_return.c", &[]);
    let cage = TestCage::new(1939);
    cage.load(&fixture);
    cage.release();
    RUNTIME.create_thread(cage.id, THREAD, &INITIAL).unwrap();
    cage.wait_for_exit(0);
}

/// A real 3i call from another cage enters the LFI grate's handler with all
/// 13 arguments, lets it make nested syscalls as the grate, returns through
/// the guest's `_lfi_ret`, and supports concurrent invocations.
#[test]
#[ignore = "requires LFI_CC and the LFI musl cross-compiler"]
fn musl_grate_handlers_run_and_return_through_lfi_ret() {
    const GRATE: u64 = 1941;
    const TARGET: u64 = 1942;
    const CALL: u64 = 20000;
    let fixture = compile_musl_guest(
        "lfi_grate_handler.c",
        &[
            format!("-DGRATE_CAGE={GRATE}"),
            format!("-DTARGET_CAGE={TARGET}"),
            format!("-DTARGET_CALL={CALL}"),
        ],
    );
    let grate = TestCage::new(GRATE);
    let _target = TestCage::new(TARGET);
    // Only the init cage registers 3i's control calls; children inherit them.
    assert_eq!(rawposix::init::register_threei_syscall(GRATE), 0);
    grate.load(&fixture);
    RUNTIME.create_thread(GRATE, THREAD, &INITIAL).unwrap();
    let timed_out = {
        let gate = grate.calls.gate.lock().unwrap();
        grate
            .calls
            .changed
            .wait_timeout_while(gate, Duration::from_secs(5), |gate| !gate.0)
            .unwrap()
            .1
            .timed_out()
    };
    assert!(!timed_out, "grate did not register its handler");

    let invoke = |args: [u64; 12]| {
        threei::make_syscall(
            TARGET, CALL, 0, TARGET, args[0], args[1], args[2], args[3], args[4], args[5],
            args[6], args[7], args[8], args[9], args[10], args[11],
        )
    };
    let expected = |args: [u64; 12]| {
        // Handlers receive the grate's cage ID first, as on Wasm and MPK.
        let values = std::iter::once(GRATE).chain(args);
        let sum = values
            .enumerate()
            .fold(GRATE << 48, |sum, (index, value)| {
                sum.wrapping_add(value.wrapping_mul(index as u64 + 1))
            });
        sum as i64
    };
    let workers: Vec<_> = (0..2u64)
        .map(|worker| {
            std::thread::spawn(move || {
                for round in 0..50u64 {
                    let args: [u64; 12] =
                        std::array::from_fn(|index| worker << 32 | round << 8 | index as u64 + 1);
                    assert_eq!(invoke(args), expected(args));
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    let mut forbidden = [0; 12];
    forbidden[0] = 0xdead;
    assert_eq!(invoke(forbidden), -(Errno::ENOSYS as i64));

    grate.release();
    grate.wait_for_exit(0);
}

#[test]
fn native_sigaction_preserves_restorer_and_checks_arguments() {
    let cage = TestCage::new(1938);
    cage.load(&Fixture::new());
    let address = memory_syscall(
        cage.id,
        MMAP_SYSCALL,
        [
            0,
            4096,
            (libc::PROT_READ | libc::PROT_WRITE) as u64,
            (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as u64,
            u64::MAX,
            0,
        ],
    );
    assert!(address > 0);
    let address = address as u64;
    let ptr = RUNTIME.get_host_address(cage.id, address).unwrap() as *mut KernelSigactionStruct;
    let first = KernelSigactionStruct {
        k_sa_handler: 0x2000,
        sa_flags: 0x04000000,
        sa_restorer: 0x3000,
        sa_mask: 0x40,
    };
    unsafe { ptr.write(first) };
    let call = |act, old, size| {
        memory_syscall(
            cage.id,
            SIGACTION_SYSCALL,
            [libc::SIGUSR1 as u64, act, old, size, 0, 0],
        )
    };
    assert_eq!(call(address, 0, 8), 0);
    let second = KernelSigactionStruct {
        k_sa_handler: 0x4000,
        sa_restorer: 0x5000,
        ..first
    };
    unsafe { ptr.write(second) };
    assert_eq!(call(address, address, 8), 0);
    let old = unsafe { ptr.read() };
    assert_eq!(
        (old.k_sa_handler, old.sa_flags, old.sa_restorer, old.sa_mask),
        (0x2000, 0x04000000, 0x3000, 0x40)
    );
    assert_eq!(call(address, 0, 4), -(libc::EINVAL as i64));
    assert_eq!(call(1, 0, 8), -(libc::EFAULT as i64));
    assert_eq!(call(address, 1, 8), -(libc::EFAULT as i64));
    let action = cage.core.signalhandler.get(&libc::SIGUSR1).unwrap();
    assert_eq!((action.sa_handler, action.sa_restorer), (0x4000, 0x5000));
}

/// While a guest is inside a blocked handler, reject conflicting lifecycle
/// operations and defer external termination until the handler returns,
/// discarding its result without re-entering guest code.
#[test]
fn external_termination_discards_handler_result_and_prevents_guest_reentry() {
    let fixture = Fixture::new();
    let cage = TestCage::new(1902);
    cage.load(&fixture);
    RUNTIME.create_thread(cage.id, THREAD, &INITIAL).unwrap();
    let gate = cage.calls.gate.lock().unwrap();
    let (gate, timeout) = cage
        .calls
        .changed
        .wait_timeout_while(gate, Duration::from_secs(5), |gate| !gate.0)
        .unwrap();
    assert!(
        !timeout.timed_out(),
        "guest did not enter its syscall handler"
    );
    drop(gate);
    assert_eq!(
        RUNTIME.terminate_cage(cage.id),
        Err(LindError::Other(Errno::EBUSY))
    );
    assert_eq!(
        RUNTIME.create_thread(cage.id, THREAD + 1, &INITIAL),
        Err(LindError::Other(Errno::EBUSY))
    );
    assert_eq!(
        RUNTIME.terminate_thread(cage.id, THREAD + 1, 77),
        Err(LindError::Other(Errno::ESRCH))
    );
    RUNTIME.terminate_thread(cage.id, THREAD, 77).unwrap();
    cage.release();
    cage.wait_for_exit(77);
    assert_eq!(cage.calls.args.lock().unwrap().len(), 1);
}

/// Clone a guest continuation into a second LFI worker; verify both thread IDs
/// dispatch through 3i and Core retires the cage only after both threads exit.
#[test]
fn pthread_clone_runs_and_retires_both_threads() {
    let fixture = Fixture::with_thread_clone();
    let cage = TestCage::new(1903);
    cage.load(&fixture);
    RUNTIME.create_thread(cage.id, THREAD, &INITIAL).unwrap();
    cage.wait_for_exit(33);
    let mut exited = cage
        .calls
        .args
        .lock()
        .unwrap()
        .iter()
        .map(|call| call[0] as u32)
        .collect::<Vec<_>>();
    exited.sort_unstable();
    assert_eq!(exited, [THREAD, CHILD_THREAD]);
}

#[test]
fn fork_resumes_both_contexts_and_rebases_private_memory() {
    let _fork_guard = FORK_TEST_LOCK.lock().unwrap();
    let parent = TestCage::new(1915);
    let child = TestCage::new(FORK_CHILD);
    parent.load(&Fixture::with_fork(true, true, false));
    assert_eq!(
        threei::register_handler(
            parent.id, parent.id, parent.id,
            sysdefs::constants::syscall_const::CLONE3_SYSCALL as u64,
            RUNTIME_TYPE_LFI, RAWPOSIX_CAGEID, fork_thread as *const () as u64,
            0, 0, 0, 0, 0, 0, 0,
        ),
        0,
    );
    let private = memory_syscall(parent.id, MMAP_SYSCALL, [
        0, 4096, (libc::PROT_READ | libc::PROT_WRITE) as u64,
        (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as u64, u64::MAX, 0,
    ]);
    assert!(private > 0);
    let page = 4096u64;
    let file = unsafe { libc::memfd_create(c"lfi-fork-shared".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(file >= 0);
    let file = unsafe { OwnedFd::from_raw_fd(file) };
    assert_eq!(unsafe { libc::ftruncate(file.as_raw_fd(), (2 * page) as i64) }, 0);
    let reader = unsafe { libc::dup(file.as_raw_fd()) };
    assert!(reader >= 0);
    let reader = unsafe { OwnedFd::from_raw_fd(reader) };
    let shared = memory_syscall(parent.id, MMAP_SYSCALL, [
        0, page * 2, (libc::PROT_READ | libc::PROT_WRITE) as u64,
        (libc::MAP_SHARED | libc::MAP_ANONYMOUS) as u64, u64::MAX, 0,
    ]);
    assert!(shared > 0);
    let shared = shared as u64;
    RUNTIME.do_mmap(parent.id, &LindMmapArgs {
        address: shared, length: page * 2, prot: libc::PROT_READ | libc::PROT_WRITE,
        flags: libc::MAP_SHARED | libc::MAP_FIXED, fd: file.as_raw_fd(), offset: 0,
    }, false).unwrap();
    {
        let mut map = parent.core.vmmap.write();
        let start = map.user_to_page_num(shared as usize);
        map.add_entry_with_overwrite(
            start, 2, libc::PROT_READ | libc::PROT_WRITE, libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_FIXED, cage::MemoryBackingType::FileDescriptor(0),
            0, (page * 2) as i64, parent.id,
        ).unwrap();
    }

    unsafe { (shared as *mut u8).write(0x41) };
    assert_eq!(
        memory_syscall(parent.id, MPROTECT_SYSCALL,
            [shared + page, page, libc::PROT_NONE as u64, 0, 0, 0]),
        0,
    );
    drop(file);
    *child.core.vmmap.write() = parent.core.vmmap.read().clone();
    RUNTIME.create_thread(parent.id, THREAD, &INITIAL).unwrap();
    for cage in [&parent, &child] {
        let gate = cage.calls.gate.lock().unwrap();
        let (_gate, timeout) = cage.calls.changed
            .wait_timeout_while(gate, Duration::from_secs(5), |gate| !gate.0)
            .unwrap();
        assert!(!timeout.timed_out(), "cage {} did not reach probe", cage.id);
    }
    let parent_call = parent.calls.args.lock().unwrap()[0];
    let child_call = child.calls.args.lock().unwrap()[0];
    assert_eq!(parent_call[0], child.id);
    assert_eq!(child_call[0], 0);
    assert_ne!(parent_call[2], child_call[2]);
    let original_stack = parent_call[2];
    let child_stack = RUNTIME.get_host_address(child.id, original_stack).unwrap();
    let child_shared = RUNTIME.get_host_address(child.id, shared).unwrap();
    assert_eq!(child_stack, child_call[2]);
    assert_eq!(RUNTIME.get_guest_address(child.id, child_stack), Ok(original_stack));
    unsafe {
        assert_eq!(*(child_stack as *const u64).add(15), 0x1234);
        assert_eq!(*((original_stack + 24) as *const i32), child.id as i32);
        assert_eq!(*((child_stack + 16) as *const i32), child.id as i32);
        assert_eq!(*((child_stack - 224) as *const u64), 0x12345678);
        assert_eq!(*((original_stack - 224) as *const u64), 0x12345678);
        *(child_stack as *mut u64).add(15) = 0x5678;
        assert_eq!(*(original_stack as *const u64).add(15), 0x1234);
        assert_eq!(*(child_shared as *const u8), 0x41);
        *(child_shared as *mut u8) = 0x42;
        assert_eq!(*(shared as *const u8), 0x42);
    }
    let mut byte = 0u8;
    assert_eq!(unsafe { libc::pread(reader.as_raw_fd(), (&mut byte as *mut u8).cast(), 1, 0) }, 1);
    assert_eq!(byte, 0x42);
    assert_eq!(
        memory_syscall(child.id, MPROTECT_SYSCALL,
            [shared + page, page, (libc::PROT_READ | libc::PROT_WRITE) as u64, 0, 0, 0]),
        0,
    );
    let child_private = RUNTIME.get_host_address(child.id, private as u64).unwrap();
    assert_eq!(
        memory_syscall(child.id, MMAP_SYSCALL, [
            child_private, page, (libc::PROT_READ | libc::PROT_WRITE) as u64,
            (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED) as u64,
            u64::MAX, 0,
        ]),
        child_private as i64,
    );
    unsafe { *((child_shared + page) as *mut u8) = 0x43 };
    assert_eq!(unsafe { libc::pread(reader.as_raw_fd(), (&mut byte as *mut u8).cast(), 1, page as i64) }, 1);
    assert_eq!(byte, 0x43);
    parent.release();
    parent.wait_for_exit(33);
    unsafe { assert_eq!(*(child_stack as *const u64).add(15), 0x5678) };
    child.release();
    child.wait_for_exit(33);
}

#[test]
fn native_fork_restores_scratch_on_shared_stack() {
    let _fork_guard = FORK_TEST_LOCK.lock().unwrap();
    let parent = TestCage::new(1920);
    let child = TestCage::new(FORK_CHILD);
    parent.load(&Fixture::with_fork(true, false, false));
    assert_eq!(
        threei::register_handler(
            parent.id, parent.id, parent.id,
            sysdefs::constants::syscall_const::CLONE3_SYSCALL as u64,
            RUNTIME_TYPE_LFI, RAWPOSIX_CAGEID, fork_thread as *const () as u64,
            0, 0, 0, 0, 0, 0, 0,
        ),
        0,
    );
    let (stack, length) = {
        let map = parent.core.vmmap.read();
        let (_, entry) = map.entries.iter().find(|(_, entry)| {
            entry.npages * 4096 == 2 * 1024 * 1024
                && entry.prot == libc::PROT_READ | libc::PROT_WRITE
        }).expect("initial stack mapping");
        (map.page_num_to_user(entry.page_num) as u64, entry.npages * 4096)
    };
    let saved = unsafe { std::slice::from_raw_parts(stack as *const u8, length) }.to_vec();
    assert_eq!(
        memory_syscall(parent.id, MMAP_SYSCALL, [
            stack, length as u64, (libc::PROT_READ | libc::PROT_WRITE) as u64,
            (libc::MAP_SHARED | libc::MAP_ANONYMOUS | libc::MAP_FIXED) as u64, u64::MAX, 0,
        ]),
        stack as i64,
    );
    unsafe { std::ptr::copy_nonoverlapping(saved.as_ptr(), stack as *mut u8, length) };
    RUNTIME.create_thread(parent.id, THREAD, &INITIAL).unwrap();
    for cage in [&parent, &child] {
        let gate = cage.calls.gate.lock().unwrap();
        let (_gate, timeout) = cage.calls.changed
            .wait_timeout_while(gate, Duration::from_secs(5), |gate| !gate.0)
            .unwrap();
        assert!(!timeout.timed_out());
    }
    let parent_call = parent.calls.args.lock().unwrap()[0];
    let child_call = child.calls.args.lock().unwrap()[0];
    assert_eq!(parent_call[0], child.id);
    assert_eq!(child_call[0], 0);
    unsafe {
        assert_eq!(*((parent_call[2] - 224) as *const u64), 0x12345678);
        assert_eq!(*((child_call[2] - 224) as *const u64), 0x12345678);
    }
    parent.release();
    child.release();
    parent.wait_for_exit(33);
    child.wait_for_exit(33);
}

#[test]
fn native_fork_passes_through_rawposix_and_copies_handler_table() {
    const CHILD: u64 = 2;
    if std::env::var_os("LFI_REAL_FORK_TEST_CHILD").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "native_fork_passes_through_rawposix_and_copies_handler_table", "--nocapture"])
            .env("LFI_REAL_FORK_TEST_CHILD", "1")
            .status().unwrap();
        assert!(status.success());
        return;
    }
    rawposix::init::rawposix_start(0);
    let parent = TestCage::new(1);
    let child_calls = Arc::new(Calls::default());
    CALLS.lock().unwrap().insert(CHILD, child_calls.clone());
    assert_eq!(
        threei::register_handler(
            0, WASMTIME_CAGEID, RAWPOSIX_CAGEID,
            sysdefs::constants::syscall_const::CLONE3_SYSCALL as u64,
            RUNTIME_TYPE_LFI, WASMTIME_CAGEID, fork_shim as *const () as u64,
            0, 0, 0, 0, 0, 0, 0,
        ),
        0,
    );
    let vfork = std::env::var_os("LFI_REAL_VFORK_TEST").is_some();
    let multithreaded = std::env::var_os("LFI_MULTITHREADED_FORK_TEST").is_some();
    let fixture = if multithreaded {
        Fixture::with_multithreaded_fork()
    } else {
        Fixture::with_fork(true, false, vfork)
    };
    parent.load(&fixture);
    let changing = if multithreaded {
        let address = memory_syscall(parent.id, MMAP_SYSCALL, [
            0, 4096, (libc::PROT_READ | libc::PROT_WRITE) as u64,
            (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as u64, u64::MAX, 0,
        ]);
        assert!(address > 0);
        let running = Arc::new(AtomicBool::new(true));
        let thread_running = running.clone();
        let id = parent.id;
        let worker = std::thread::spawn(move || {
            while thread_running.load(Ordering::Acquire) {
                for prot in [libc::PROT_READ, libc::PROT_READ | libc::PROT_WRITE] {
                    assert_eq!(memory_syscall(id, MPROTECT_SYSCALL, [
                        address as u64, 4096, prot as u64, 0, 0, 0,
                    ]), 0);
                }
            }
        });
        Some((running, worker))
    } else {
        None
    };
    let copy_failure = std::env::var_os("LFI_REAL_FORK_COPY_FAILURE").is_some();
    if copy_failure {
        let address = memory_syscall(parent.id, libc::SYS_mmap as i32, [
            0, 4096, libc::PROT_NONE as u64,
            (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as u64, u64::MAX, 0,
        ]);
        assert!(address > 0);
        let fd = unsafe { libc::memfd_create(c"lfi-fork-copy-failure".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        RUNTIME.do_mmap(parent.id, &LindMmapArgs {
            address: address as u64,
            length: 4096,
            prot: libc::PROT_NONE,
            flags: libc::MAP_FIXED | libc::MAP_PRIVATE,
            fd,
            offset: 0,
        }, false).unwrap();
        assert_eq!(unsafe { libc::close(fd) }, 0);
    }
    RUNTIME.create_thread(parent.id, THREAD, &INITIAL).unwrap();
    if let Some((running, worker)) = changing {
        for calls in [&parent.calls, &child_calls] {
            let gate = calls.gate.lock().unwrap();
            let (_gate, timeout) = calls.changed.wait_timeout_while(gate, Duration::from_secs(5), |_| {
                let count = calls.args.lock().unwrap().len();
                count < if Arc::ptr_eq(calls, &parent.calls) { 2 } else { 1 }
            }).unwrap();
            assert!(!timeout.timed_out(), "multithreaded fork did not reach both continuations");
        }
        running.store(false, Ordering::Release);
        worker.join().unwrap();
        let parent_calls = parent.calls.args.lock().unwrap();
        assert!(parent_calls.iter().any(|call| call[0] == SIBLING_PROBE));
        assert!(parent_calls.iter().any(|call| call[0] == CHILD));
        drop(parent_calls);
        assert_eq!(child_calls.args.lock().unwrap()[0][0], 0);
        parent.release();
        child_calls.gate.lock().unwrap().1 = true;
        child_calls.changed.notify_all();
        parent.wait_for_exit(33);
        let deadline = Instant::now() + Duration::from_secs(5);
        while cage::get_cage(CHILD).is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(cage::get_cage(CHILD).is_none());
        CALLS.lock().unwrap().remove(&CHILD);
        return;
    }
    if std::env::var_os("LFI_REAL_FORK_FORCE_FAILURE").is_some() || copy_failure {
        let gate = parent.calls.gate.lock().unwrap();
        let (gate, timeout) = parent.calls.changed
            .wait_timeout_while(gate, Duration::from_secs(5), |gate| !gate.0)
            .unwrap();
        assert!(!timeout.timed_out());
        drop(gate);
        let expected = if copy_failure { Errno::EIO } else { Errno::EBUSY };
        assert_eq!(parent.calls.args.lock().unwrap()[0][0] as i64, -(expected as i64));
        assert!(cage::get_cage(CHILD).is_none());
        assert_eq!(parent.core.child_num.load(Ordering::Acquire), 0);
        assert_eq!(threei::get_cage_runtime(CHILD), None);
        RUNTIME.do_mmap(CHILD, &LindMmapArgs {
            address: 0,
            length: RUNTIME.reservation_size().unwrap(),
            prot: libc::PROT_NONE,
            flags: libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            fd: -1,
            offset: 0,
        }, true).unwrap();
        RUNTIME.terminate_cage(CHILD).unwrap();
        parent.release();
        parent.wait_for_exit(33);
        return;
    }
    if vfork {
        let gate = child_calls.gate.lock().unwrap();
        let (gate, timeout) = child_calls.changed
            .wait_timeout_while(gate, Duration::from_secs(5), |gate| !gate.0)
            .unwrap();
        assert!(!timeout.timed_out());
        drop(gate);
        assert!(parent.calls.args.lock().unwrap().is_empty());
        child_calls.gate.lock().unwrap().1 = true;
        child_calls.changed.notify_all();
    }
    for calls in [&parent.calls, &child_calls] {
        let gate = calls.gate.lock().unwrap();
        let (_gate, timeout) = calls.changed
            .wait_timeout_while(gate, Duration::from_secs(5), |gate| !gate.0)
            .unwrap();
        assert!(!timeout.timed_out(), "fork did not reach both continuations");
    }
    assert_eq!(parent.calls.args.lock().unwrap()[0][0], CHILD);
    assert_eq!(child_calls.args.lock().unwrap()[0][0], 0);
    let child = cage::get_cage(CHILD);
    parent.release();
    parent.wait_for_exit(33);
    child_calls.gate.lock().unwrap().1 = true;
    child_calls.changed.notify_all();
    let deadline = Instant::now() + Duration::from_secs(5);
    while cage::get_cage(CHILD).is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(cage::get_cage(CHILD).is_none());
    if let Some(child) = child {
        assert!(matches!(*child.final_exit_status.read(), Some(cage::ExitStatus::Exited(33))));
    }
    CALLS.lock().unwrap().remove(&CHILD);
}

#[test]
fn failed_fork_rolls_back_rawposix_child() {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "native_fork_passes_through_rawposix_and_copies_handler_table", "--nocapture"])
        .env("LFI_REAL_FORK_TEST_CHILD", "1")
        .env("LFI_REAL_FORK_FORCE_FAILURE", "1")
        .status().unwrap();
    assert!(status.success());
}

#[test]
fn failed_mapping_copy_rolls_back_rawposix_child() {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "native_fork_passes_through_rawposix_and_copies_handler_table", "--nocapture"])
        .env("LFI_REAL_FORK_TEST_CHILD", "1")
        .env("LFI_REAL_FORK_COPY_FAILURE", "1")
        .status().unwrap();
    assert!(status.success());
}

#[test]
fn multithreaded_fork_copies_during_mapping_changes() {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "native_fork_passes_through_rawposix_and_copies_handler_table", "--nocapture"])
        .env("LFI_REAL_FORK_TEST_CHILD", "1")
        .env("LFI_MULTITHREADED_FORK_TEST", "1")
        .status().unwrap();
    assert!(status.success());
}

#[test]
fn vfork_waits_for_child_exit_after_syscall_unwind() {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "native_fork_passes_through_rawposix_and_copies_handler_table", "--nocapture"])
        .env("LFI_REAL_FORK_TEST_CHILD", "1")
        .env("LFI_REAL_VFORK_TEST", "1")
        .status().unwrap();
    assert!(status.success());
}
