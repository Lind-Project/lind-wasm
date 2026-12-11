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
    path::PathBuf,
    sync::{
        Arc, Condvar, LazyLock, Mutex, Once,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use sysdefs::constants::lind_platform_const::{RAWPOSIX_CAGEID, RUNTIME_TYPE_LFI, WASMTIME_CAGEID};
use sysdefs::constants::sys_const::{CLONE_THREAD, CLONE_VM};
use sysdefs::constants::syscall_const::{
    BRK_SYSCALL, MMAP_SYSCALL, MPROTECT_SYSCALL, MUNMAP_SYSCALL, SHMAT_SYSCALL,
};

static RUNTIME: LfiRuntime = LfiRuntime::new();
static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
static FAIL_MMAP_CAGE: AtomicU64 = AtomicU64::new(0);
static RELEASE_MMAP_CALLS: AtomicU64 = AtomicU64::new(0);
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
            cage::initialize_reserved_vmmap(&self.core, base, length, RUNTIME.guest_address_bits()?)?;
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
    assert_eq!(
        memory_syscall(
            cage.id,
            MMAP_SYSCALL,
            [
                0,
                page,
                libc::PROT_READ as u64,
                (libc::MAP_SHARED | libc::MAP_ANONYMOUS) as u64,
                u64::MAX,
                0
            ]
        ),
        -(Errno::ENOSYS as i64)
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
