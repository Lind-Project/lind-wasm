#![allow(dead_code)]

use cfg_if::cfg_if;

use anyhow::{Context, Result, anyhow};
use std::ffi::c_void;
use std::ptr::NonNull;
use sysdefs::constants::fs_const::O_RDONLY;
use sysdefs::constants::lind_platform_const::{
    UNUSED_ARG, UNUSED_ID, UNUSED_NAME, fork_grate_handler_flag_for_child,
    is_grate_handler_registered, unset_stack_arena_base,
};
use sysdefs::constants::syscall_const::{
    CLOSE_SYSCALL, EXEC_SYSCALL, EXIT_SYSCALL, FORK_SYSCALL, FSTAT_SYSCALL, OPEN_SYSCALL,
    READ_SYSCALL,
};
use sysdefs::data::fs_struct::StatData;
use sysdefs::constants::{Errno, MAX_SHEBANG_DEPTH, MMAP_SYSCALL, MUNMAP_SYSCALL};
use sysdefs::lind_debug_panic;
use sysdefs::lind_log;
use sysdefs::{constants::sys_const, data::sys_struct};
use threei::{threei::make_syscall, threei_const};
use wasmtime_lind_3i::*;
use wasmtime_lind_utils::{LindCageManager, LindGOT};

use std::ffi::CStr;
use std::os::raw::c_char;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Barrier, LazyLock, Mutex};
use std::thread;
use wasmtime::{
    AsContext, AsContextMut, AsyncifyState, Caller, ChildLibraryType, Engine, ExternType,
    InstanceId, InstantiateType, Linker, Module, OnCalledAction, SharedMemory, Store, StoreOpaque,
    VMContext, VMOpaqueContext, Val, ValRaw, ValType,
};

use cage::alloc_cage_id;
use cage::signal::{lind_signal_init, lind_thread_exit};
use wasmtime_environ::MemoryIndex;

use crate::shebang::{build_shebang_argv, parse_shebang};
use crate::utils::{parse_argv, parse_env, parse_path};

pub mod signal;

mod shebang;
mod utils;

pub const CAGE_START_ID: i32 = 1; // cage id starts from 1
pub const THREAD_START_ID: i32 = 1; // thread id starts from 1

const ASYNCIFY_START_UNWIND: &str = "asyncify_start_unwind";
const ASYNCIFY_STOP_UNWIND: &str = "asyncify_stop_unwind";
const ASYNCIFY_START_REWIND: &str = "asyncify_start_rewind";
const ASYNCIFY_STOP_REWIND: &str = "asyncify_stop_rewind";

// Two u32 fields: buf[0] = write/read position, buf[4] = end limit.
// Binaryen's asyncify uses 32-bit pointers regardless of host word size.
const UNWIND_METADATA_SIZE: u64 = 8;

// ---- PR #1285 port: route exec module loading through 3i instead of the host FS ----
// 3i validates every pointer argument as a guest offset against the calling
// cage's vmmap, so buffers on the runtime heap are invisible to it. All data
// for runtime-originated syscalls is marshaled through scratch space
// allocated inside the cage's own linear memory, which keeps the exec
// loader's open/read/close indistinguishable from guest syscalls: fully
// mediated and interposable by grates, with no trusted host-pointer
// convention that a guest could forge.
const EXEC_SCRATCH_SIZE: usize = 1 << 24;

fn lind_syscall(cageid: u64, syscall_num: i32, args: [(u64, u64); 6]) -> i32 {
    make_syscall(
        cageid,
        syscall_num as u64,
        0,
        cageid,
        args[0].0,
        args[0].1,
        args[1].0,
        args[1].1,
        args[2].0,
        args[2].1,
        args[3].0,
        args[3].1,
        args[4].0,
        args[4].1,
        args[5].0,
        args[5].1,
    )
}

fn syscall_errno(ret: i32) -> Option<i32> {
    if ret < 0 { Some(-ret) } else { None }
}

// mmap returns a guest address whose high bit may be set, so only values in
// (-4096, 0) are errors (Linux convention).
fn mmap_ret_to_guest_addr(ret: i32) -> Result<u32, i32> {
    if ret < 0 && ret > -4096 {
        Err(-ret)
    } else {
        Ok(ret as u32)
    }
}

/// Scratch buffer inside a cage's linear memory, allocated with an anonymous
/// mmap made on the cage's behalf (like early_init_stack) and unmapped on
/// drop so failed execs don't leak guest address space.
struct CageScratch {
    cageid: u64,
    guest_addr: u32,
    len: usize,
    host_base: *mut u8,
}

impl CageScratch {
    fn alloc(cageid: u64, host_base: *mut u8, len: usize) -> Result<Self, i32> {
        let ret = lind_syscall(
            cageid,
            MMAP_SYSCALL,
            [
                (0, cageid),
                (len as u64, cageid),
                ((typemap::PROT_READ | typemap::PROT_WRITE) as u64, cageid),
                (
                    (typemap::MAP_PRIVATE | typemap::MAP_ANONYMOUS) as u64,
                    cageid,
                ),
                (u64::MAX, cageid),
                (0, cageid),
            ],
        );
        let guest_addr = mmap_ret_to_guest_addr(ret)?;
        Ok(CageScratch {
            cageid,
            guest_addr,
            len,
            host_base,
        })
    }

    fn host_ptr(&self) -> *mut u8 {
        unsafe { self.host_base.add(self.guest_addr as usize) }
    }

    // 3i and rawposix receive pointer args pre-translated to host-absolute
    // (sys) addresses, exactly as the wasmtime trampoline does for guest
    // syscalls; check_addr_read still validates them against the cage vmmap.
    fn sys_addr(&self) -> u64 {
        self.host_base as u64 + self.guest_addr as u64
    }

    fn write_bytes(&self, data: &[u8]) {
        assert!(data.len() <= self.len);
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.host_ptr(), data.len()) };
    }

    fn append_to(&self, out: &mut Vec<u8>, n: usize) {
        assert!(n <= self.len);
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(self.host_ptr(), n) });
    }
}

impl Drop for CageScratch {
    fn drop(&mut self) {
        let _ = lind_syscall(
            self.cageid,
            MUNMAP_SYSCALL,
            [
                (self.host_base as u64 + self.guest_addr as u64, self.cageid),
                (self.len as u64, self.cageid),
                (UNUSED_ARG, UNUSED_ID),
                (UNUSED_ARG, UNUSED_ID),
                (UNUSED_ARG, UNUSED_ID),
                (UNUSED_ARG, UNUSED_ID),
            ],
        );
    }
}

fn close_via_lind_syscall(cageid: u64, fd: i32) -> Result<(), i32> {
    let ret = lind_syscall(
        cageid,
        CLOSE_SYSCALL,
        [
            (fd as u64, cageid),
            (UNUSED_ARG, UNUSED_ID),
            (UNUSED_ARG, UNUSED_ID),
            (UNUSED_ARG, UNUSED_ID),
            (UNUSED_ARG, UNUSED_ID),
            (UNUSED_ARG, UNUSED_ID),
        ],
    );
    match syscall_errno(ret) {
        Some(errno) => Err(errno),
        None => Ok(()),
    }
}

fn fstat_via_lind_syscall(cageid: u64, fd: i32, scratch: &CageScratch) -> Option<StatData> {
    let ret = lind_syscall(
        cageid,
        FSTAT_SYSCALL,
        [
            (fd as u64, cageid),
            (scratch.sys_addr(), cageid),
            (UNUSED_ARG, UNUSED_ID),
            (UNUSED_ARG, UNUSED_ID),
            (UNUSED_ARG, UNUSED_ID),
            (UNUSED_ARG, UNUSED_ID),
        ],
    );
    if ret < 0 {
        return None;
    }
    Some(unsafe { std::ptr::read_unaligned(scratch.host_ptr() as *const StatData) })
}

/// Identity of an exec'd file as fstat reports it through 3i.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ExecFileKey {
    path: String,
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (u64, u64),
    ctime: (u64, u64),
}

impl ExecFileKey {
    /// None when the file system does not version its files: with mtime and
    /// ctime both zero a rewrite of the same size looks unchanged, so such
    /// files are never cached.
    fn new(path: &str, st: &StatData) -> Option<Self> {
        if st.st_mtim == (0, 0) && st.st_ctim == (0, 0) {
            return None;
        }
        Some(ExecFileKey {
            path: path.to_string(),
            dev: st.st_dev,
            ino: st.st_ino as u64,
            size: st.st_size as u64,
            mtime: st.st_mtim,
            ctime: st.st_ctim,
        })
    }
}

/// Upper bound on the serialized size of the modules kept in
/// [`EXEC_MODULE_CACHE`]. A clang build needs clang (about 830 MB) and ld.lld
/// (about 420 MB) at once: with 1 GiB every link evicted clang.
const EXEC_MODULE_CACHE_LIMIT: usize = 2 << 30;

/// Modules of recently exec'd files, least recently used first. Reading and
/// deserializing a large precompiled module dominates exec under SGX (cc1 is
/// about 250 MB), and build tools exec the same few binaries over and over.
/// A `Module` holds only immutable compiled code, so cages can share it.
#[derive(Default)]
struct ExecModuleCache {
    entries: HashMap<ExecFileKey, (Module, usize)>,
    lru: VecDeque<ExecFileKey>,
    bytes: usize,
}

impl ExecModuleCache {
    fn get(&mut self, key: &ExecFileKey, engine: &Engine) -> Option<Module> {
        let (module, _) = self.entries.get(key)?;
        if !Engine::same(module.engine(), engine) {
            return None;
        }
        let module = module.clone();
        self.lru.retain(|k| k != key);
        self.lru.push_back(key.clone());
        Some(module)
    }

    fn insert(&mut self, key: ExecFileKey, module: Module, size: usize) {
        if size > EXEC_MODULE_CACHE_LIMIT {
            return;
        }
        if let Some((_, old)) = self.entries.insert(key.clone(), (module, size)) {
            self.bytes -= old;
            self.lru.retain(|k| k != &key);
        }
        self.bytes += size;
        self.lru.push_back(key);
        while self.bytes > EXEC_MODULE_CACHE_LIMIT {
            let Some(oldest) = self.lru.pop_front() else { break };
            if let Some((_, old)) = self.entries.remove(&oldest) {
                self.bytes -= old;
            }
        }
    }
}

static EXEC_MODULE_CACHE: LazyLock<Mutex<ExecModuleCache>> =
    LazyLock::new(|| Mutex::new(ExecModuleCache::default()));

/// What the exec loader found at a path.
enum ExecFile {
    /// A module cached from an earlier exec of the same, unchanged file.
    Cached(Module),
    /// The file's bytes, and the key to cache its module under when fstat
    /// gave the same versioned identity before and after reading.
    Read { bytes: Vec<u8>, key: Option<ExecFileKey> },
}

fn load_exec_file(
    cageid: u64,
    host_base: *mut u8,
    path: &str,
    engine: &Engine,
) -> Result<ExecFile, i32> {
    let path_bytes = path.as_bytes();
    if path_bytes.contains(&0) || path_bytes.len() + 1 > EXEC_SCRATCH_SIZE {
        return Err(Errno::EINVAL as i32);
    }

    let scratch = CageScratch::alloc(cageid, host_base, EXEC_SCRATCH_SIZE)?;

    let mut path_nul = Vec::with_capacity(path_bytes.len() + 1);
    path_nul.extend_from_slice(path_bytes);
    path_nul.push(0);
    scratch.write_bytes(&path_nul);

    let fd = lind_syscall(
        cageid,
        OPEN_SYSCALL,
        [
            (scratch.sys_addr(), cageid),
            (O_RDONLY as u64, cageid),
            (0, cageid),
            (UNUSED_ARG, UNUSED_ID),
            (UNUSED_ARG, UNUSED_ID),
            (UNUSED_ARG, UNUSED_ID),
        ],
    );
    sysdefs::lind_instrument!(
        "[instrument] exec-3i open cage={} path={} ret={}",
        cageid, path, fd
    );
    let fd = match syscall_errno(fd) {
        Some(errno) => return Err(errno),
        None => fd,
    };

    let stat = fstat_via_lind_syscall(cageid, fd, &scratch);
    let key = stat.as_ref().and_then(|st| ExecFileKey::new(path, st));
    if let Some(key) = &key {
        let cached = EXEC_MODULE_CACHE.lock().unwrap().get(key, engine);
        if let Some(module) = cached {
            sysdefs::lind_instrument!("[instrument] execve cage={} module cache hit", cageid);
            close_via_lind_syscall(cageid, fd)?;
            return Ok(ExecFile::Cached(module));
        }
    }

    // One allocation of the final size: growing the buffer would copy the
    // module several times, and under SGX every fresh page is a commit.
    let capacity = stat.as_ref().map_or(0, |st| st.st_size.min(1 << 32));
    let mut bytes = Vec::with_capacity(capacity);
    let mut read_errno = None;

    loop {
        let ret = lind_syscall(
            cageid,
            READ_SYSCALL,
            [
                (fd as u64, cageid),
                (scratch.sys_addr(), cageid),
                (scratch.len as u64, cageid),
                (UNUSED_ARG, UNUSED_ID),
                (UNUSED_ARG, UNUSED_ID),
                (UNUSED_ARG, UNUSED_ID),
            ],
        );

        if let Some(errno) = syscall_errno(ret) {
            if errno == Errno::EINTR as i32 {
                continue;
            }
            sysdefs::lind_instrument!(
                "[instrument] exec-3i read FAILED errno={} total={}",
                errno,
                bytes.len()
            );
            read_errno = Some(errno);
            break;
        }

        let n = ret as usize;
        if n == 0 {
            break;
        }
        scratch.append_to(&mut bytes, n);
    }
    sysdefs::lind_instrument!("[instrument] exec-3i read done total={} bytes", bytes.len());

    // Cache only if nothing changed the file while it was read.
    let key = key.filter(|k| {
        fstat_via_lind_syscall(cageid, fd, &scratch)
            .and_then(|st| ExecFileKey::new(path, &st))
            .as_ref()
            == Some(k)
    });

    match (read_errno, close_via_lind_syscall(cageid, fd)) {
        (Some(errno), _) => Err(errno),
        (None, Err(errno)) => Err(errno),
        (None, Ok(())) => Ok(ExecFile::Read { bytes, key }),
    }
}

// Define the trait with the required method
pub trait LindHost<T, U> {
    fn get_ctx(&self) -> LindCtx<T, U>;
    fn get_ctx_mut(&mut self) -> &mut LindCtx<T, U>;
}

// Closures are abused in this file, mainly because the architecture of wasmtime itself does not support
// the sub modules to directly interact with the top level runtime engine. But multi-processing, especially exec syscall,
// would heavily require to do so. So the only convenient way to break the rule and communicate with the
// top level runtime engine is abusing closures.
#[derive(Clone)]
pub struct LindCtx<T, U> {
    // linker used by the module
    pub linker: Option<Linker<T>>,

    // Global Offset Table of the process
    pub got_table: Option<Arc<Mutex<LindGOT>>>,

    // the module associated with the ctx
    modules: Vec<(String, String, Module)>,

    dlopen_modules: Vec<(String, String, Module)>,

    // cage id
    pub cageid: i32,

    // thread id
    pub tid: i32,

    // next thread id
    next_threadid: Arc<AtomicU32>,

    // used to keep track of how many active cages are running
    lind_manager: Arc<LindCageManager>,

    // from lind-boot, used for exec call
    lindboot_cli: U,

    // Optional parent-visible return value for a pending `clone`/`fork`.
    //
    // `fork` is special in the Lind/Wasmtime runtime because the guest-visible
    // return value is not necessarily the immediate return value of the first
    // hostcall. The logical fork operation is split by Asyncify:
    //
    // 1. the first normal `clone` hostcall performs the real fork setup and may
    //    return through an interposed grate;
    // 2. Wasmtime unwinds and later rewinds the guest stack;
    // 3. the guest's actual `fork()` call site receives the value returned during
    //    the rewind replay.
    //
    // This field is used to carry a grate-defined "visible" fork return value
    // from the normal hostcall path to the later parent-side rewind replay path.
    // The real child cage id is still used internally for RawPOSIX/Wasmtime
    // bookkeeping; this value only affects what the parent guest observes as the
    // return value of `fork()`.
    //
    // This must be shared state rather than a plain `Option<i32>` because the
    // host/Lind context can be cloned during fork/rewind setup. Using an
    // `Arc<Mutex<_>>` ensures that the normal path and the rewind replay path
    // observe the same pending slot.
    pending_clone_visible_retval: Arc<Mutex<Option<i32>>>,

    // host thread stack size for spawned cage/thread processes
    pub thread_stack_size: usize,

    // get LindCtx from host
    get_cx: Arc<dyn Fn(&mut T) -> &mut LindCtx<T, U> + Send + Sync + 'static>,

    // fork the host; is_thread=true for thread creation, false for process fork
    fork_host: Arc<dyn Fn(&T, bool) -> T + Send + Sync + 'static>,

    // exec the host
    exec_host: Arc<
        dyn Fn(
                &U,
                &str,
                &Vec<String>,
                Engine,
                Module,
                i32,
                &Arc<LindCageManager>,
                &Option<Vec<(String, Option<String>)>>,
            ) -> Result<Vec<Val>>
            + Send
            + Sync
            + 'static,
    >,
}

impl<T: Clone + Send + 'static + std::marker::Sync, U: Clone + Send + 'static + std::marker::Sync>
    LindCtx<T, U>
{
    // create a new LindContext
    // Function Argument:
    // * module: wasmtime module object, used to fork a new instance
    // * linker: wasmtime function linker. Used to link the imported functions
    // * lind_manager: global lind cage counter. Used to make sure the wasmtime runtime would only exit after all cages have exited
    // * lindboot_cli: used by exec closure below.
    // * cageid: cageid associated with the context
    // * get_cx: get lindContext from Host object
    // * fork_host: closure to fork a host
    // * exec: closure for the exec syscall entry
    pub fn new(
        modules: Vec<(String, String, Module)>,
        linker: Linker<T>,
        got_table: Option<Arc<Mutex<LindGOT>>>,
        lind_manager: Arc<LindCageManager>,
        lindboot_cli: U,
        cageid: i32,
        thread_stack_size: usize,
        get_cx: impl Fn(&mut T) -> &mut LindCtx<T, U> + Send + Sync + 'static,
        fork_host: impl Fn(&T, bool) -> T + Send + Sync + 'static,
        exec: impl Fn(
            &U,
            &str,
            &Vec<String>,
            Engine,
            Module,
            i32,
            &Arc<LindCageManager>,
            &Option<Vec<(String, Option<String>)>>,
        ) -> Result<Vec<Val>>
        + Send
        + Sync
        + 'static,
    ) -> Result<Self> {
        // this method should only be called once from run.rs, other instances of LindCtx
        // are supposed to be created from fork() method

        let get_cx = Arc::new(get_cx);
        let fork_host = Arc::new(fork_host);
        let exec_host = Arc::new(exec);

        let tid = THREAD_START_ID;
        let next_threadid = Arc::new(AtomicU32::new(THREAD_START_ID as u32)); // cageid starts from 1
        Ok(Self {
            linker: Some(linker),
            got_table,
            modules: modules.clone(),
            dlopen_modules: vec![],
            cageid,
            tid,
            next_threadid,
            lind_manager: lind_manager.clone(),
            lindboot_cli,
            pending_clone_visible_retval: Arc::new(Mutex::new(None)),
            thread_stack_size,
            get_cx,
            fork_host,
            exec_host,
        })
    }

    pub fn attach_linker(&mut self, linker: Linker<T>) {
        self.linker = Some(linker);
    }

    // Attach a LindGOT (Global Offset Table) to this context, wrapping it in
    // Arc<Mutex<>> for shared, thread-safe access. The GOT maps symbol names to
    // the addresses of their GOT cells; it is shared across all modules within
    // a cage so that cross-library indirect calls resolve to the correct target.
    pub fn attach_got_table(&mut self, got_table: Option<LindGOT>) {
        if let Some(got) = got_table {
            self.got_table = Some(Arc::new(Mutex::new(got)));
        }
    }

    // Record a dynamically loaded module (from dlopen) into this cage's module
    // list. During fork() and pthread_create(), every entry in dlopen_modules
    // is re-instantiated into the child/thread store so that the child inherits
    // access to all libraries the parent opened at runtime.
    pub fn append_module(&mut self, path: String, module: Module) {
        self.dlopen_modules.push(("env".to_string(), path, module));
    }

    // The way multi-processing works depends on Asyncify from Binaryen. Asyncify marks the process into 3 states:
    // normal state, unwind state and rewind state.
    // During the normal state, the process continues its execution as normal.
    // During the unwind state, the process is undergoing quick callstack unwind and the function context are saved.
    // During the rewind state, the process is restoring the callstack it saved.
    // Asyncify is a 2nd stage compilation that adds on top of the 1st stage compilation. After asyncify, the function
    // logic would become something like this:
    // ```
    // function A() {
    //     if current state == rewind {
    //         restore_function_context();
    //     }
    //     if current state == normal {
    //         ... some user code ...
    //         B();
    //     }
    //     if current state == unwind {
    //         save_function_context();
    //         return;
    //     }
    //     if current state == normal {
    //         ... some user code ...
    //     }
    // }
    // function B() {
    //     if current state == rewind {
    //         restore_function_context();
    //     }
    //     if current state == normal {
    //         ... some user code ...
    //         asyncify_start_unwind();
    //     }
    //     if current state == unwind {
    //         save_function_context();
    //         return;
    //     }
    //     if current state == normal {
    //         ... some user code ...
    //     }
    // }
    // ```
    // In this example, function B serves as the function that starts the callstack unwind. After calling
    // asyncify_start_unwind() in function B, it will returns immediately from function B, then function A,
    // with the context of each function saved.
    // There are four Asyncify functions to control the global asyncify state:
    // asyncify_start_unwind: start the callstack unwind. Essentially set the global state to unwind and return
    // asyncify_stop_unwind: stop the callstack unwind. Essentially set the global state to normal and return
    // asyncify_start_rewind: start the callstack rewind. Essentially set the global state to rewind and return
    // asyncify_stop_rewind: stop the callstack rewind. Essentially set the global state to normal and return
    // asyncify_start_unwind and asyncify_start_rewind also take an argument that specifies where to store/retrieve
    // the saved function context

    // check if current process is in rewind state
    // if yes, stop the rewind and return the clone syscall result
    pub fn catch_rewind(&self, mut caller: &mut Caller<'_, T>) -> Option<i32> {
        if let AsyncifyState::Rewind(retval) = caller.as_context().get_asyncify_state() {
            // stop the rewind
            let asyncify_stop_rewind_func = caller.get_asyncify_stop_rewind().unwrap();
            let _res = asyncify_stop_rewind_func.call(&mut caller, ());

            // set asyncify state to normal
            caller
                .as_context_mut()
                .set_asyncify_state(AsyncifyState::Normal);

            return Some(retval);
        }

        None
    }

    // fork syscall. Create a child wasm process that copied memory from parent. It works as follows:
    // 1. fork a wasmtime host
    // 2. call fork_syscall from rawposix to create a forked cage object
    // 3. unwind the parent callstack and save the function context (unwind context)
    // 4. create a new wasm instance from same module
    // 5. fork the memory region to child (including saved unwind context)
    // 6. start the rewind for both parent and child
    pub fn fork_call(&self, mut caller: &mut Caller<'_, T>, child_cageid: u64) -> Result<i32> {
        // fork copies the caller's stack, which takes Asyncify.
        if caller.get_export(ASYNCIFY_START_UNWIND).is_none() {
            return Ok(-(Errno::ENOSYS as i32));
        }
        sysdefs::lind_instrument!(
            "[instrument] fork_call entered, parent_cage={}, child_cage={}",
            self.cageid, child_cageid
        );
        if let Some(status) = sysdefs::logging::instrument_proc_status() {
            for line in status.lines() {
                if line.starts_with("VmRSS:")
                    || line.starts_with("VmHWM:")
                    || line.starts_with("VmSize:")
                {
                    sysdefs::lind_instrument!(
                        "[instrument] fork_call mem parent_cage={} child_cage={} {}",
                        self.cageid, child_cageid, line
                    );
                }
            }
        }
        // get the base address of the memory
        let address = get_memory_base(&mut caller) as *mut u8;

        // main module is the first module in the module list
        let main_module = &self.modules.get(0).unwrap().2;

        // detect if dynamic loading is enabled
        let dylink_enabled = main_module.dylink_meminfo().is_some();

        // get the stack pointer global
        let stack_pointer = caller.get_stack_pointer().unwrap();

        // get the wasm stack top address
        let stack_low_usr = caller.as_context().get_stack_top();

        // we store the unwind at the top of the user stack
        let unwind_data_start_usr = stack_low_usr;
        let unwind_data_start_sys = address as u64 + unwind_data_start_usr;

        // start unwind
        let asyncify_start_unwind_func = caller.get_asyncify_start_unwind().unwrap();

        // store the parameter at the top of the stack
        // we need to tell two parameters to Asyncify:
        // unwind_data_start: the start address to store the unwind data.
        // unwind_data_end: the end address of the avaliable space Asyncify could work with
        // These two parameters are usually stored on the top of the unwind data.
        // Below is a graph describing the entire user's stack layout
        // -------------------------- <----- unwind_data_start_usr (stack low)
        // |    unwind arguments    | stores where to start and where is the end (16 bytes)
        // -------------------------- <----- unwind_data_start
        // |         .....          | |
        // |   actual unwind data   | | unwind data grow direction
        // |         .....          | V
        // -------------------------- <----- unwind_data_end (user's current stack pointer)
        // |         .....          | ^
        // |         .....          | |
        // |       stack data       | | user's stack grow direction
        // |         .....          | |
        // |         .....          | |
        // -------------------------- <----- stack high
        unsafe {
            // Write buf[0] (start) and buf[4] (end) as u32 to match the 32-bit
            // asyncify data structure.  A u64 write would zero buf[4] (the high
            // word), making start > end and firing the bounds-check ud2 every time.
            *(unwind_data_start_sys as *mut u32) =
                (unwind_data_start_usr + UNWIND_METADATA_SIZE) as u32;
            *((unwind_data_start_sys + 4) as *mut u32) = stack_pointer as u32;
        }

        let get_cx = self.get_cx.clone();
        // retrieve the child host
        let mut child_host = (self.fork_host)(caller.data(), false);

        let mut snapshot = {
            let mut parent_host = caller.data_mut();
            let parent_ctx = get_cx(&mut parent_host);
            // has to clone to prevent double mutable reference of caller
            // TODO: may worth a refactor in the future for performance
            let mut parent_linker = parent_ctx.linker.clone().unwrap();

            let snapshot = parent_linker.get_linker_snapshot_for_child(&mut caller, false);

            snapshot
        };

        let global_snapshots = caller.as_context_mut().get_global_snapshot();

        // mark the start of unwind
        let _res = asyncify_start_unwind_func.call(&mut caller, unwind_data_start_usr as i32);

        // get the asyncify_stop_unwind and asyncify_start_rewind, which will later
        // be used when the unwind process finished
        let asyncify_stop_unwind_func = caller.get_asyncify_stop_unwind().unwrap();
        let asyncify_start_rewind_func = caller.get_asyncify_start_rewind().unwrap();

        // we want to send this address to child thread
        let _cloned_address = address as u64;

        let parent_cageid = self.cageid;
        let thread_stack_size = self.thread_stack_size;

        // use the same engine for parent and child
        let engine = main_module.engine().clone();

        let parent_stack_snapshots = caller.as_context_mut().get_stack_snapshots();
        let parent_stack_low = caller.as_context().get_stack_top();
        let parent_stack_high = caller.as_context().get_stack_base();

        let symbol_table = caller.get_library_symbol_table().clone();

        // set up unwind callback function
        let store = caller.as_context_mut().0;
        let signal_asyncify_data = store.get_signal_asyncify_data();
        let syscall_asyncify_data = store.get_syscall_asyncify_data();
        let is_parent_thread = store.is_thread();

        store.set_on_called(Box::new(move |mut store| {
            sysdefs::lind_instrument!(
                "[instrument] fork on_called fired, child_cage={}",
                child_cageid
            );
            // unwind finished and we need to stop the unwind
            let _res = asyncify_stop_unwind_func.call(&mut store, ());
            sysdefs::lind_instrument!(
                "[instrument] fork asyncify_stop_unwind done, child_cage={}",
                child_cageid
            );

            // use a barrier to make sure the child has fully copied parent's memory before parent
            // resumes its execution
            let barrier = Arc::new(Barrier::new(2));
            let barrier_clone = Arc::clone(&barrier);

            sysdefs::lind_instrument!(
                "[instrument] fork about to spawn thread, child_cage={}",
                child_cageid
            );
            // Deterministic schedule: the parent holds the turn here, so the
            // child's place in the ready queue is fixed by the fork itself
            // and not by when the host starts the child's thread.
            let sched_ticket = sysdefs::sched::register(child_cageid);
            let builder = thread::Builder::new()
                .name(format!("lind-fork-{}", child_cageid))
                .stack_size(thread_stack_size);
            builder
                .spawn(move || {
                    sysdefs::lind_instrument!(
                        "[instrument] fork spawned thread entered, child_cage={}",
                        child_cageid
                    );
                    // create a new instance
                    let store_inner = Store::<T>::new_inner(&engine, symbol_table)
                        .expect("failed to create store inner");

                    // get child context
                    let child_ctx = get_cx(&mut child_host);
                    child_ctx.cageid = child_cageid as i32;

                    // main module is the first module in the module list
                    let mut main_module = &mut child_ctx.modules.get_mut(0).unwrap().2;

                    let lind_manager = child_ctx.lind_manager.clone();
                    let module = main_module.clone();
                    let modules = child_ctx.modules.clone();
                    let dlopen_modules = child_ctx.dlopen_modules.clone();

                    let mut child_got = if dylink_enabled {
                        let got = child_ctx.got_table.as_ref().unwrap();
                        let got_guard = got.lock().unwrap();
                        Some(got_guard.clone_with_cache())
                    } else {
                        None
                    };

                    let mut store = Store::new_with_inner(&engine, child_host, store_inner)
                        .expect("failed to create store");

                    sysdefs::lind_instrument!(
                        "[instrument] fork calling new_child_linker, child_cage={}",
                        child_cageid
                    );
                    let (mut linker, memory_base_table, epoch_handler, child_memory_base) =
                        Linker::new_child_linker(
                            &mut store,
                            &engine,
                            &mut child_got,
                            &snapshot.0,
                            &snapshot.1,
                            &snapshot.2,
                        )
                        .expect("failed to create child linker");
                    sysdefs::lind_instrument!(
                        "[instrument] fork new_child_linker returned, child_cage={}",
                        child_cageid
                    );

                    // early init vmmap
                    cage::init_vmmap(child_cageid, child_memory_base.unwrap() as usize, None);

                    // update the linker for the child instance, since new linker contains some child-specific defines
                    // e.g. __stack_pointer, __indirect_function_table, etc.

                    let child_table = if dylink_enabled {
                        let mut table_size: u64 = 0;
                        for import in module.imports() {
                            if let wasmtime::ExternType::Table(table) = import.ty() {
                                table_size = table.minimum();
                            }
                        }
                        let mut child_table = linker
                            .attach_function_table(&mut store, table_size as u32)
                            .unwrap();

                        linker.attach_asyncify(&mut store).unwrap();

                        for (name, path, module) in modules.iter().skip(1) {
                            // Read dylink metadata for this preloaded (library) module.
                            // This contains the module's declared table/memory requirements.
                            let dylink_info = module.dylink_meminfo();
                            let dylink_info = dylink_info.as_ref().unwrap();
                            // Append this library's function table region to the shared table.
                            // `table_start` is the starting index of the library's reserved range
                            // within the global indirect function table.
                            let table_start = child_table.size(&mut store) as i32;

                            lind_log!(
                                DYLINK,
                                "[debug] library table_start: {}, grow: {}",
                                table_start,
                                dylink_info.table_size
                            );
                            // Grow the shared indirect function table by the amount requested by the
                            // library (as recorded in its dylink section). New slots are initialized
                            // to null funcref.
                            child_table
                                .grow(
                                    &mut store,
                                    dylink_info.table_size as u64,
                                    wasmtime::Ref::Func(None),
                                )
                                .unwrap();

                            let module_name = module.name().unwrap_or_else(|| {
                                lind_debug_panic!("module has no name");
                                "" // best-effort fallback in LogOnly/NoAction mode
                            });
                            let module_memory_base = *memory_base_table
                                .get(module_name)
                                .expect("memory base not found for library");

                            linker.allow_shadowing(true);
                            // Link the library instance into the main linker namespace.
                            // The linker records the module under `name` and uses `table_start`
                            // to relocate/interpret the library's function references into the
                            // shared table. GOT entries are patched through the shared LindGOT.
                            let module_name = module.name().unwrap_or_else(|| {
                                lind_debug_panic!("module has no name");
                                "" // best-effort fallback in LogOnly/NoAction mode
                            });
                            linker
                                .module_with_child(
                                    &mut store,
                                    child_cageid,
                                    &name,
                                    &module,
                                    &mut child_table,
                                    table_start,
                                    module_memory_base,
                                    ChildLibraryType::Process,
                                    global_snapshots
                                        .get(module_name)
                                        .map(Vec::as_slice)
                                        .unwrap_or(&[]),
                                )
                                .unwrap();
                            linker.allow_shadowing(false);
                        }

                        Some(child_table)
                    } else {
                        None
                    };

                    store.set_stack_snapshots(parent_stack_snapshots);

                    // if parent is a thread, so does the child
                    if is_parent_thread {
                        store.set_is_thread(true);
                    }

                    // don't use child's stack_arena_base since it is not initialized yet, use parent's stack_arena_base instead
                    sysdefs::lind_instrument!(
                        "[instrument] fork calling instantiate_with_lind (child), child_cage={}",
                        child_cageid
                    );
                    let (instance, _, grate_instanceid) = linker
                        .instantiate_with_lind(
                            &mut store,
                            &module,
                            InstantiateType::InstantiateChild {
                                parent_cageid: parent_cageid as u64,
                                child_cageid: child_cageid,
                            },
                        )
                        .unwrap();
                    sysdefs::lind_instrument!(
                        "[instrument] fork instantiate_with_lind (child) returned, child_cage={}",
                        child_cageid
                    );

                    // Global snapshot workflow:
                    // 1. register_named_instance: record the child's main module instance under
                    //    its wasm intrinsic name so that get_global_snapshot (called at the top of
                    //    this fork path) could locate it. Also used for name-collision detection.
                    // 2. apply_global_snapshots: restore the parent's Wasm globals (GOT cell
                    //    addresses, stack pointer, memory base pointers) into the child instance.
                    //    This ensures the child starts with a consistent view of all symbol
                    //    addresses rather than the zero-initialized defaults from instantiation.
                    //    Snapshots are looked up by module name from the HashMap captured before
                    //    the unwind; backup instances are never registered so they are naturally
                    //    excluded from the snapshot map.
                    let main_module_name = module.name().unwrap_or_else(|| {
                        lind_debug_panic!("module has no name");
                        "" // best-effort fallback in LogOnly/NoAction mode
                    });
                    store
                        .as_context_mut()
                        .register_named_instance(main_module_name.to_string(), grate_instanceid);
                    instance.apply_global_snapshots(
                        &mut store,
                        global_snapshots
                            .get(main_module_name)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]),
                    );

                    if dylink_enabled {
                        let mut child_table = child_table.unwrap();
                        let fpcast_enabled = engine.fpcast_enabled();
                        instance.apply_GOT_relocs(
                            &mut store,
                            None,
                            &child_table,
                            None,
                            fpcast_enabled,
                        );

                        linker
                            .instance_dylink(&mut store, "env", instance, vec!["signal_callback"])
                            .unwrap();

                        for (name, _path, module) in dlopen_modules.iter() {
                            // Read dylink metadata for this dlopen'd module.
                            // This contains the module's declared table/memory requirements.
                            let dylink_info = module.dylink_meminfo();
                            let dylink_info = dylink_info.as_ref().unwrap();
                            // Append this library's function table region to the shared table.
                            // `table_start` is the starting index of the library's reserved range
                            // within the global indirect function table.
                            let table_start = child_table.size(&mut store) as i32;

                            lind_log!(
                                DYLINK,
                                "[debug] library table_start: {}, grow: {}",
                                table_start,
                                dylink_info.table_size
                            );
                            // Grow the shared indirect function table by the amount requested by the
                            // library (as recorded in its dylink section). New slots are initialized
                            // to null funcref.
                            child_table
                                .grow(
                                    &mut store,
                                    dylink_info.table_size as u64,
                                    wasmtime::Ref::Func(None),
                                )
                                .unwrap();

                            let module_name = module.name().unwrap_or_else(|| {
                                lind_debug_panic!("module has no name");
                                "" // best-effort fallback in LogOnly/NoAction mode
                            });
                            let module_memory_base = *memory_base_table
                                .get(module_name)
                                .expect("memory base not found for library");

                            linker.allow_shadowing(true);
                            // Link the library instance into the main linker namespace.
                            // The linker records the module under `name` and uses `table_start`
                            // to relocate/interpret the library's function references into the
                            // shared table. GOT entries are patched through the shared LindGOT.
                            linker
                                .module_with_child(
                                    &mut store,
                                    child_cageid,
                                    &name,
                                    &module,
                                    &mut child_table,
                                    table_start,
                                    module_memory_base,
                                    ChildLibraryType::Process,
                                    global_snapshots
                                        .get(module_name)
                                        .map(Vec::as_slice)
                                        .unwrap_or(&[]),
                                )
                                .unwrap();
                            linker.allow_shadowing(false);
                        }
                    }

                    let epoch_pointer = if epoch_handler.is_some() {
                        epoch_handler.unwrap() as *mut u64
                    } else {
                        cfg_if! {
                            // The disable_signals feature allows Wasmtime to run Lind binaries without inserting an epoch.
                            // It sets the signal pointer to 0, so any signals will trigger a fault in RawPOSIX.
                            // This is intended for debugging only and should not be used in production.
                            if #[cfg(feature = "disable_signals")] {
                                &mut 0
                            } else {
                                // retrieve the epoch global
                                let lind_epoch = instance
                                    .get_export(&mut store, "epoch")
                                    .and_then(|export| export.into_global())
                                    .expect("Failed to find epoch global export!");

                                // retrieve the handler (underlying pointer) for the epoch global
                                lind_epoch.get_handler_as_u64(&mut store)
                            }
                        }
                    };

                    // initialize the signal for the main thread of forked cage
                    lind_signal_init(
                        child_cageid,
                        epoch_pointer,
                        THREAD_START_ID,
                        true, /* this is the main thread */
                    );

                    // new cage created, increment the cage counter
                    lind_manager.increment();

                    // Notify threei of the cage runtime type
                    threei::set_cage_runtime(child_cageid, threei_const::RUNTIME_TYPE_WASMTIME);

                    barrier_clone.wait();

                    // Up to here the child ran while its parent waited at the
                    // barrier. From here on it runs only when it has the turn,
                    // and gives the turn up when this closure returns.
                    let _sched_turn = sched_ticket.start();

                    // update the linker for the child instance, since new linker contains some child-specific defines
                    let mut new_child_host = store.data_mut();
                    let new_child_ctx = get_cx(&mut new_child_host);
                    let cloned_linker = linker.clone();
                    new_child_ctx.attach_linker(linker);
                    new_child_ctx.attach_got_table(child_got);

                    let grate_storeopaque = store.inner_mut();
                    let grate_instancehandler = grate_storeopaque.instance(grate_instanceid);
                    let vmctx_ptr: *mut c_void = grate_instancehandler.vmctx().as_ptr().cast();

                    // 2) Extract vmctx pointer and put in a Send+Sync wrapper
                    let vmctx_wrapper = VmCtxWrapper {
                        vmctx: NonNull::new(vmctx_ptr).unwrap(),
                    };

                    // 3) Store the vmctx wrapper in the global table for later retrieval during syscalls
                    let rc = set_vmctx_thread(child_cageid, THREAD_START_ID as u64, vmctx_wrapper);

                    // Only rebuild a worker pool for the child if the parent actually
                    // registered a grate handler; skips the fork_vmmap copy cost for
                    // the common non-grate case instead of just deferring it.
                    if !dylink_enabled && is_grate_handler_registered(parent_cageid as usize) {
                        let grate_template = GrateTemplate {
                            engine: module.engine().clone(),
                            module: module.clone(),
                            linker: cloned_linker,
                        };

                        // register grate workers for this cage
                        create_handler_for_cage(
                            &grate_template,
                            store.data().clone(),
                            child_cageid,
                            ConcurrencyMode::Parallel,
                        )
                        .with_context(|| {
                            format!("failed to register grate workers for cage {}", child_cageid)
                        })
                        .expect("create_handler_for_cage failed");

                        fork_grate_handler_flag_for_child(
                            parent_cageid as usize,
                            child_cageid as usize,
                        );
                    }

                    // get the asyncify_rewind_start and module start function
                    let child_rewind_start;

                    match instance.get_typed_func::<i32, ()>(&mut store, ASYNCIFY_START_REWIND) {
                        Ok(func) => {
                            child_rewind_start = func;
                        }
                        Err(_error) => {
                            return -1;
                        }
                    };

                    // mark the child to rewind state
                    let _ = child_rewind_start.call(&mut store, unwind_data_start_usr as i32);

                    // set up rewind state and fork return value for child
                    store
                        .as_context_mut()
                        .set_asyncify_state(AsyncifyState::Rewind(0));

                    if store.is_thread() {
                        // fork inside a thread is currently not supported
                        return -1;
                    } else {
                        // main thread calls fork, then we just call _start function
                        let child_start_func = instance
                            .get_func(&mut store, "_start")
                            .ok_or_else(|| anyhow!("no func export named `_start` found"))
                            .unwrap();

                        let ty = child_start_func.ty(&store);

                        let values = Vec::new();
                        let mut results = vec![Val::null_func_ref(); ty.results().len()];

                        store.as_context_mut().set_stack_top(parent_stack_low);
                        store.as_context_mut().set_stack_base(parent_stack_high);
                        store
                            .as_context_mut()
                            .set_signal_asyncify_data(signal_asyncify_data);
                        store
                            .as_context_mut()
                            .set_syscall_asyncify_data(syscall_asyncify_data);

                        sysdefs::lind_instrument!(
                            "[instrument] fork child _start invoked, child_cage={}",
                            child_cageid
                        );
                        let invoke_res = child_start_func.call(&mut store, &values, &mut results);
                        // Wasm instance crashed — perform the same cleanup
                        // as the signal-handler error path so the parent
                        // sees a proper zombie and resources are freed.
                        if let Err(err) = invoke_res {
                            lind_log!(Default, "Child Error: {:?}", err);
                            cage::cage_record_exit_status(
                                child_cageid,
                                cage::ExitStatus::Exited(1),
                            );
                            if let Some(c) = cage::get_cage(child_cageid) {
                                c.is_dead.store(true, std::sync::atomic::Ordering::Release);
                            }
                            threei::EXITING_TABLE.insert(child_cageid);
                            threei::handler_table::_rm_grate_from_handler(child_cageid);
                            cage::signal::lind_thread_exit(child_cageid, THREAD_START_ID as u64);
                            cage::cage_finalize(child_cageid);
                            if !rm_vmctx_thread(child_cageid, 0) {
                                lind_log!(
                                    Default,
                                    "[wasmtime|fork-crash] Failed to remove VMContext for cage {}",
                                    child_cageid
                                );
                            }
                            lind_manager.decrement();
                            return 0;
                        }

                        // get the exit code of the module
                        let exit_code = results
                            .get(0)
                            .expect("_start function does not have a return value");
                        match exit_code {
                            Val::I32(val) => {}
                            _ => {
                                lind_log!(Default, "unexpected _start function return type!");
                            }
                        }
                    }

                    return 0;
                })
                .unwrap();

            // wait until child has fully copied the memory
            barrier.wait();

            // mark the parent to rewind state
            let _ = asyncify_start_rewind_func.call(&mut store, unwind_data_start_usr as i32);

            // set up asyncify state and fork return value for parent
            store.set_asyncify_state(AsyncifyState::Rewind(child_cageid as i32));

            // return InvokeAgain here would make parent re-invoke main
            return Ok(OnCalledAction::InvokeAgain);
        }));

        // set asyncify state to unwind
        store.set_asyncify_state(AsyncifyState::Unwind);

        // The "dual" return from fork is handled directly in the wasm modules through asyncify.
        // We return the newly forked child_cageid so that callers invoking this path through
        // `make_threei_call` are aware of the cageid of the forked process.
        return Ok(child_cageid as i32);
    }

    // shared-memory version of fork syscall, used to create a new thread
    // This is very similar to normal fork syscall, except the memory is not copied
    // and the saved unwind context need to be carefully copied and managed since parent
    // and child are operating two copies to unwind data in the same memory
    // Function Argument:
    // * stack_addr: child's base stack address
    // * stack_size: child's stack size
    // * child_tid: the address of the child's thread id. This should be set by wasmtime
    pub fn pthread_create_call(
        &self,
        mut caller: &mut Caller<'_, T>,
        mut stack_addr: u32,
        stack_size: u32,
        child_tid: u64,
    ) -> Result<i32> {
        // A new thread starts from a copy of the caller's stack (Asyncify).
        if caller.get_export(ASYNCIFY_START_UNWIND).is_none() {
            return Ok(-(Errno::ENOSYS as i32));
        }
        // get the base address and size of the memory
        let (mem_base_u64, mem_size) = get_memory_base_and_size(&mut caller);
        let parent_address = mem_base_u64 as *mut u8;

        // main module is the first module in the module list
        let main_module = self.modules.get(0).unwrap().2.clone();

        // detect if dynamic loading is enabled
        let dylink_enabled = main_module.dylink_meminfo().is_some();

        // get the wasm stack top address
        let parent_stack_low_usr = caller.as_context().get_stack_top();

        // we store the unwind at the top of the user stack
        let parent_unwind_data_start_usr = parent_stack_low_usr;
        let parent_unwind_data_start_sys = parent_address as u64 + parent_unwind_data_start_usr;

        // get the current stack pointer
        let stack_pointer = caller.get_stack_pointer().unwrap();

        let asyncify_start_unwind_func = caller.get_asyncify_start_unwind().unwrap();

        // store the parameter at the top of the stack
        // reference comments in fork_call
        unsafe {
            *(parent_unwind_data_start_sys as *mut u32) =
                (parent_unwind_data_start_usr + UNWIND_METADATA_SIZE) as u32;
            *((parent_unwind_data_start_sys + 4) as *mut u32) = stack_pointer as u32;
        }

        // set up child_tid
        let next_tid = match self.next_thread_id() {
            Some(val) => val,
            None => {
                lind_log!(Default, "running out of thread id!");
                0
            }
        };
        // Validate the child thread stack region. stack_addr is the high address
        // (stack grows down), so the region is [stack_addr - stack_size, stack_addr).
        // Both values are WASM linear-memory offsets (u32), so we check:
        //   stack_size <= stack_addr          (no underflow)
        //   stack_addr <= mem_size            (high end within memory)
        let mem_base_usize = mem_base_u64 as usize;
        if (stack_size as usize) > (stack_addr as usize) || (stack_addr as usize) > mem_size {
            return Err(anyhow!("thread stack region out of guest memory bounds"));
        }

        // Validate child_tid before writing: it is read from the CloneArgStruct
        // (guest memory) and was not validated by sc_convert, so we must check
        // that the 4-byte write target lies within the guest linear memory region.
        let child_tid_usize = child_tid as usize;
        match child_tid_usize.checked_add(std::mem::size_of::<u32>()) {
            Some(end) if child_tid_usize >= mem_base_usize && end <= mem_base_usize + mem_size => {}
            _ => return Err(anyhow!("child_tid pointer out of guest memory bounds")),
        }
        let child_tid = child_tid as *mut u32;
        unsafe {
            *child_tid = next_tid;
        }

        let get_cx = self.get_cx.clone();

        // retrieve the child host
        let mut child_host = (self.fork_host)(caller.data(), true);

        // retrieve a snapshot of the Globals defined in the main module, which will be used to initialize the Globals in child instance.
        let mut snapshot = {
            let mut parent_host = caller.data_mut();
            let parent_ctx = get_cx(&mut parent_host);
            // has to clone to prevent double mutable reference of caller
            // TODO: may worth a refactor in the future for performance
            let mut parent_linker = parent_ctx.linker.clone().unwrap();

            let snapshot = parent_linker.get_linker_snapshot_for_child(&mut caller, true);

            snapshot
        };

        let global_snapshots = caller.as_context_mut().get_global_snapshot();

        // mark the start of unwind
        let _res =
            asyncify_start_unwind_func.call(&mut caller, parent_unwind_data_start_usr as i32);

        // get the asyncify_stop_unwind and asyncify_start_rewind, which will later
        // be used when the unwind process finished
        let asyncify_stop_unwind_func = caller.get_asyncify_stop_unwind().unwrap();
        let asyncify_start_rewind_func = caller.get_asyncify_start_rewind().unwrap();

        // we want to send this address to child thread
        let parent_address_u64 = parent_address as u64;
        let parent_stack_high_usr = caller.as_context().get_stack_base();

        let symbol_table = caller.get_library_symbol_table().clone();

        // get current cageid, child should have the same cageid
        let child_cageid = self.cageid;
        let thread_stack_size = self.thread_stack_size;

        // use the same engine for parent and child
        let engine = main_module.engine().clone();

        // set up unwind callback function
        let store = caller.as_context_mut().0;
        store.set_on_called(Box::new(move |mut store| {
            // once unwind is finished, buf[0] (u32) holds the final write position
            let parent_unwind_data_end_usr =
                unsafe { *(parent_unwind_data_start_sys as *mut u32) } as u64;

            // unwind finished and we need to stop the unwind
            let _res = asyncify_stop_unwind_func.call(&mut store, ());

            // child's stack low = stack_high - stack_size
            let child_stack_low_usr = stack_addr as u64 - stack_size as u64;
            let child_unwind_data_start_usr = child_stack_low_usr;

            let child_unwind_data_start_sys =
                (parent_address_u64 + child_unwind_data_start_usr) as *mut u8;
            let rewind_total_size =
                (parent_unwind_data_end_usr - parent_unwind_data_start_usr) as usize;

            // copy the unwind data to child stack
            unsafe {
                std::ptr::copy_nonoverlapping(
                    parent_unwind_data_start_sys as *const u8,
                    child_unwind_data_start_sys,
                    rewind_total_size,
                );
            }
            // manage child's unwind context. The unwind context is consumed when the process uses it to rewind the callstack
            // so a seperate copy is needed for child. The unwind context also contains some absolute address that is relative to parent
            // hence we also need to translate it to be relative to child's stack
            unsafe {
                // buf[0] (u32): backward read starts at the end of the copied data.
                // buf[4] (u32): set equal to buf[0] so the bounds check (start > end)
                //               does not fire on asyncify_start_rewind.
                let child_rewind_end =
                    (child_unwind_data_start_usr + rewind_total_size as u64) as u32;
                *(child_unwind_data_start_sys as *mut u32) = child_rewind_end;
                *((child_unwind_data_start_sys as usize + 4) as *mut u32) = child_rewind_end;
            }

            // Deterministic schedule: see fork_call. A new thread shares its
            // cage's state from the start, so it waits for the turn before
            // it does anything.
            let sched_ticket = sysdefs::sched::register(child_cageid as u64);
            let builder = thread::Builder::new()
                .name(format!("lind-thread-{}", next_tid))
                .stack_size(thread_stack_size);
            builder
                .spawn(move || {
                    let _sched_turn = sched_ticket.start();
                    // create a new instance
                    let store_inner = Store::<T>::new_inner(&engine, symbol_table)
                        .expect("failed to create store inner");

                    // get child context
                    let child_ctx = get_cx(&mut child_host);
                    // set up child cageid
                    child_ctx.cageid = child_cageid;
                    child_ctx.tid = next_tid as i32;

                    // main module is the first module in the module list
                    let mut main_module = &mut child_ctx.modules.get_mut(0).unwrap().2;
                    let lind_manager = child_ctx.lind_manager.clone();

                    let module = main_module.clone();
                    let modules = child_ctx.modules.clone();
                    let dlopen_modules = child_ctx.dlopen_modules.clone();

                    let mut store = Store::new_with_inner(&engine, child_host, store_inner)
                        .expect("failed to create store");

                    let mut child_got = if dylink_enabled {
                        Some(LindGOT::new())
                    } else {
                        None
                    };

                    let (mut linker, memory_base_table, epoch_handler, _) =
                        Linker::new_child_linker(
                            &mut store,
                            &engine,
                            &mut child_got,
                            &snapshot.0,
                            &snapshot.1,
                            &snapshot.2,
                        )
                        .expect("failed to create child linker");

                    let child_table = if dylink_enabled {
                        let mut table_size: u64 = 0;
                        for import in module.imports() {
                            if let wasmtime::ExternType::Table(table) = import.ty() {
                                table_size = table.minimum();
                            }
                        }
                        let mut child_table = linker
                            .attach_function_table(&mut store, table_size as u32)
                            .unwrap();

                        linker.attach_asyncify(&mut store).unwrap();

                        for (name, path, module) in modules.iter().skip(1) {
                            // Read dylink metadata for this preloaded (library) module.
                            // This contains the module's declared table/memory requirements.
                            let dylink_info = module.dylink_meminfo();
                            let dylink_info = dylink_info.as_ref().unwrap();
                            // Append this library's function table region to the shared table.
                            // `table_start` is the starting index of the library's reserved range
                            // within the global indirect function table.
                            let table_start = child_table.size(&mut store) as i32;

                            lind_log!(
                                DYLINK,
                                "[debug] library table_start: {}, grow: {}",
                                table_start,
                                dylink_info.table_size
                            );
                            // Grow the shared indirect function table by the amount requested by the
                            // library (as recorded in its dylink section). New slots are initialized
                            // to null funcref.
                            child_table
                                .grow(
                                    &mut store,
                                    dylink_info.table_size as u64,
                                    wasmtime::Ref::Func(None),
                                )
                                .unwrap();

                            let module_name = module.name().unwrap_or_else(|| {
                                lind_debug_panic!("module has no name");
                                "" // best-effort fallback in LogOnly/NoAction mode
                            });
                            let module_memory_base = *memory_base_table
                                .get(module_name)
                                .expect("memory base not found for library");

                            linker.allow_shadowing(true);
                            // Link the library instance into the main linker namespace.
                            // The linker records the module under `name` and uses `table_start`
                            // to relocate/interpret the library's function references into the
                            // shared table. GOT entries are patched through the shared LindGOT.
                            let module_name = module.name().unwrap_or_else(|| {
                                lind_debug_panic!("module has no name");
                                "" // best-effort fallback in LogOnly/NoAction mode
                            });
                            linker
                                .module_with_child(
                                    &mut store,
                                    child_cageid as u64,
                                    &name,
                                    &module,
                                    &mut child_table,
                                    table_start,
                                    module_memory_base,
                                    ChildLibraryType::Thread(&mut stack_addr),
                                    global_snapshots
                                        .get(module_name)
                                        .map(Vec::as_slice)
                                        .unwrap_or(&[]),
                                )
                                .unwrap();
                            linker.allow_shadowing(false);
                        }

                        Some(child_table)
                    } else {
                        None
                    };

                    // mark as thread
                    store.set_is_thread(true);

                    // instantiate the module
                    let (instance, _, grate_instanceid) = linker
                        .instantiate_with_lind_thread(&mut store, &module, false)
                        .unwrap();

                    // Global snapshot workflow:
                    // 1. register_named_instance: record the thread's main module instance under
                    //    its wasm intrinsic name so that get_global_snapshot (called at the top of
                    //    this thread creation path) could locate it. Also used for name-collision detection.
                    // 2. apply_global_snapshots: restore the parent's Wasm globals (GOT cell
                    //    addresses, stack pointer, memory base pointers) into the thread instance.
                    //    Threads share the cage's linear memory but each have their own Wasmtime
                    //    Store/Instance, so globals must be explicitly synced from the parent's
                    //    snapshot. Snapshots are looked up by module name; backup instances are
                    //    never registered and are therefore naturally excluded.
                    let main_module_name = module.name().unwrap_or_else(|| {
                        lind_debug_panic!("module has no name");
                        "" // best-effort fallback in LogOnly/NoAction mode
                    });
                    store
                        .as_context_mut()
                        .register_named_instance(main_module_name.to_string(), grate_instanceid);
                    instance.apply_global_snapshots(
                        &mut store,
                        global_snapshots
                            .get(main_module_name)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]),
                    );

                    if dylink_enabled {
                        let mut child_table = child_table.unwrap();
                        let fpcast_enabled = engine.fpcast_enabled();
                        instance.apply_GOT_relocs(
                            &mut store,
                            None,
                            &child_table,
                            None,
                            fpcast_enabled,
                        );

                        linker
                            .instance_dylink(&mut store, "env", instance, vec!["signal_callback"])
                            .unwrap();

                        for (name, _path, module) in dlopen_modules.iter() {
                            let dylink_info = module.dylink_meminfo();
                            let dylink_info = dylink_info.as_ref().unwrap();
                            let table_start = child_table.size(&mut store) as i32;

                            lind_log!(
                                DYLINK,
                                "[debug] dlopen library table_start: {}, grow: {}",
                                table_start,
                                dylink_info.table_size
                            );
                            child_table
                                .grow(
                                    &mut store,
                                    dylink_info.table_size as u64,
                                    wasmtime::Ref::Func(None),
                                )
                                .unwrap();

                            let module_name = module.name().unwrap_or_else(|| {
                                lind_debug_panic!("module has no name");
                                "" // best-effort fallback in LogOnly/NoAction mode
                            });
                            let module_memory_base = *memory_base_table
                                .get(module_name)
                                .expect("memory base not found for library");

                            linker.allow_shadowing(true);
                            linker
                                .module_with_child(
                                    &mut store,
                                    child_cageid as u64,
                                    &name,
                                    &module,
                                    &mut child_table,
                                    table_start,
                                    module_memory_base,
                                    ChildLibraryType::Thread(&mut stack_addr),
                                    global_snapshots
                                        .get(module_name)
                                        .map(Vec::as_slice)
                                        .unwrap_or(&[]),
                                )
                                .unwrap();
                            linker.allow_shadowing(false);
                        }
                    }

                    if let Ok(init_tls) = instance
                        .get_typed_func::<i32, ()>(store.as_context_mut(), "__wasm_init_tls")
                    {
                        let get_tls_size = instance
                            .get_typed_func::<(), i32>(
                                store.as_context_mut(),
                                "__get_aligned_tls_size",
                            )
                            .unwrap();

                        let tls_size = get_tls_size.call(store.as_context_mut(), ()).unwrap();
                        stack_addr -= tls_size as u32;
                        let _ = init_tls
                            .call(store.as_context_mut(), stack_addr as i32)
                            .unwrap();
                    }

                    // we might also want to perserve the offset of current stack pointer to stack bottom
                    // not very sure if this is required, but just keep everything the same from parent seems to be good
                    let offset = parent_stack_high_usr as u32 - stack_pointer;
                    instance
                        .set_stack_pointer(&mut store, (stack_addr - offset) as i32)
                        .unwrap();
                    // TODO: set up __stack_low and __stack_high
                    // TODO: should share the imported wasm global

                    let epoch_pointer = if epoch_handler.is_some() {
                        epoch_handler.unwrap() as *mut u64
                    } else {
                        cfg_if! {
                            // The disable_signals feature allows Wasmtime to run Lind binaries without inserting an epoch.
                            // It sets the signal pointer to 0, so any signals will trigger a fault in RawPOSIX.
                            // This is intended for debugging only and should not be used in production.
                            if #[cfg(feature = "disable_signals")] {
                                &mut 0
                            } else {
                                // retrieve the epoch global
                                let lind_epoch = instance
                                    .get_export(&mut store, "epoch")
                                    .and_then(|export| export.into_global())
                                    .expect("Failed to find epoch global export!");

                                // retrieve the handler (underlying pointer) for the epoch global
                                lind_epoch.get_handler_as_u64(&mut store)
                            }
                        }
                    };

                    // initialize the signal for the thread of the cage
                    lind_signal_init(
                        child_cageid as u64,
                        epoch_pointer,
                        next_tid as i32,
                        false, /* this is not the main thread */
                    );

                    // The main challenge in enabling dynamic syscall interposition between grates and 3i lies in Rust’s
                    // strict lifetime and ownership system, which makes retrieving the Wasmtime runtime context across
                    // instance boundaries particularly difficult. To overcome this, the design employs low-level context
                    // capture by extracting and storing vmctx pointers from Wasmtime’s internal `StoreOpaque` and `InstanceHandler`
                    // structures. See more details in [lind-3i/src/lib.rs]
                    // 1) Get StoreOpaque & InstanceHandler to extract vmctx pointer
                    let grate_storeopaque = store.inner_mut();
                    let grate_instancehandler = grate_storeopaque.instance(grate_instanceid);
                    let vmctx_ptr: *mut c_void = grate_instancehandler.vmctx().as_ptr().cast();

                    // 2) Extract vmctx pointer and put in a Send+Sync wrapper
                    let vmctx_wrapper = VmCtxWrapper {
                        vmctx: NonNull::new(vmctx_ptr).unwrap(),
                    };

                    // 3) Store the vmctx wrapper in the global table for later retrieval during syscalls
                    let rc = set_vmctx_thread(child_cageid as u64, next_tid as u64, vmctx_wrapper);

                    // update the linker for the child instance, since new linker contains some child-specific defines
                    let mut new_child_host = store.data_mut();
                    let new_child_ctx = get_cx(&mut new_child_host);
                    new_child_ctx.attach_linker(linker);
                    new_child_ctx.attach_got_table(child_got);

                    // get the asyncify_rewind_start and module start function
                    let child_rewind_start;

                    match instance.get_typed_func::<i32, ()>(&mut store, ASYNCIFY_START_REWIND) {
                        Ok(func) => {
                            child_rewind_start = func;
                        }
                        Err(_error) => {
                            return -1;
                        }
                    };

                    // mark the child to rewind state
                    let _ = child_rewind_start.call(&mut store, child_stack_low_usr as i32);

                    // set up asyncify state and thread return value for child
                    store
                        .as_context_mut()
                        .set_asyncify_state(AsyncifyState::Rewind(0));

                    // store stack low and stack high for child
                    store.as_context_mut().set_stack_top(child_stack_low_usr);
                    store.as_context_mut().set_stack_base(stack_addr as u64);

                    // main thread calls fork, then we calls from _start function
                    let child_start_func = instance
                        .get_func(&mut store, "_start")
                        .ok_or_else(|| anyhow!("no func export named `_start` found"))
                        .unwrap();

                    let ty = child_start_func.ty(&store);

                    let values = Vec::new();
                    let mut results = vec![Val::null_func_ref(); ty.results().len()];

                    let invoke_res = child_start_func.call(&mut store, &values, &mut results);

                    // print errors if any when running the thread
                    if let Err(err) = invoke_res {
                        lind_log!(Default, "Error: {:?}", err);
                        return 0;
                    }

                    // get the exit code of the module
                    let exit_code = results
                        .get(0)
                        .expect("_start function does not have a return value");
                    match exit_code {
                        Val::I32(val) => {
                            // we don't check the status here, since might be removed by group exit
                            rm_vmctx_thread(child_cageid as u64, next_tid as u64);
                        }
                        _ => {
                            lind_log!(
                                Default,
                                "unexpected _start function return type: {:?}",
                                exit_code
                            );
                        }
                    }

                    return 0;
                })
                .unwrap();

            // loop {}
            // mark the parent to rewind state
            let _ =
                asyncify_start_rewind_func.call(&mut store, parent_unwind_data_start_usr as i32);

            // set up asyncify state and thread return value for parent
            store.set_asyncify_state(AsyncifyState::Rewind(next_tid as i32));

            // return InvokeAgain here would make parent re-invoke main
            return Ok(OnCalledAction::InvokeAgain);
        }));

        // set asyncify state to unwind for parent
        store.set_asyncify_state(AsyncifyState::Unwind);

        // after returning from here, unwind process should start
        return Ok(0);
    }

    // execve syscall
    // Function Argument:
    // * path: the address of the path string in wasm memory
    // * argv: the address of the argument list in wasm memory
    // * envs: the address of the environment variable list in wasm memory
    pub fn execve_call(
        &self,
        mut caller: &mut Caller<'_, T>,
        path: String,
        argv: Vec<String>,
        environs: Option<Vec<(String, Option<String>)>>,
        recursion_depth: i32,
    ) -> Result<i32> {
        // linux limits the maximum recursion depth of shebang
        // it's typical value is 4, so let's use the same value
        sysdefs::lind_instrument!("[instrument] execve_call entered cage={}", self.cageid);
        if recursion_depth > MAX_SHEBANG_DEPTH {
            return Ok(-(Errno::ELOOP as i32));
        }
        // exec unwinds the caller's stack before the new program starts.
        if caller.get_export(ASYNCIFY_START_UNWIND).is_none() {
            return Ok(-(Errno::ENOSYS as i32));
        }

        // enarx edits:
        // start
        sysdefs::lind_instrument!(
            "execve called with path: {}, argv: {:?}, envs: {:?}",
            path, argv, environs
        );
        // if the file to exec does not exist
        // if !std::path::Path::new(&path).exists() {
        //     // return ENOENT
        //     return Ok(-(Errno::ENOENT as i32));
        // }

        // println!("execve: file exists, continue to exec");
        // parse the wasm module as soon as possible to catch the error before unwinding, which is hard to unwind back if exec file has some problems
        let mut main_module = &self.modules.get(0).unwrap().2;

        // detect if dynamic loading is enabled
        let dylink_enabled = main_module.dylink_meminfo().is_some();

        let engine = main_module.engine().clone();

        let exec_file_path = Path::new(&path);
        sysdefs::lind_instrument!(
            "[instrument] execve cage={} opening exec file {} (via 3i)",
            self.cageid, path
        );
        sysdefs::lind_instrument!(
            "[instrument] execve cage={} reading exec file to end",
            self.cageid
        );
        let exec_memory_base = get_memory_base(&mut caller) as *mut u8;
        let exec_file =
            match load_exec_file(self.cageid as u64, exec_memory_base, &path, &engine) {
                Ok(file) => file,
                Err(errno) => {
                    sysdefs::lind_instrument!(
                        "[instrument] execve cage={} 3i read FAILED errno={}",
                        self.cageid, errno
                    );
                    return Ok(-errno);
                }
            };

        // let detected = Engine::detect_precompiled_file(exec_file_path);
        // println!("detect_precompiled_file: {:?}", detected);

        let exec_module = match exec_file {
            ExecFile::Cached(module) => Ok(module),
            ExecFile::Read { bytes, key } => {
                sysdefs::lind_instrument!(
                    "[instrument] execve cage={} read {} bytes, deserializing module",
                    self.cageid,
                    bytes.len()
                );
                if let Some(status) = sysdefs::logging::instrument_proc_status() {
                    for line in status.lines() {
                        if line.starts_with("VmRSS:")
                            || line.starts_with("VmHWM:")
                            || line.starts_with("VmSize:")
                        {
                            sysdefs::lind_instrument!(
                                "[instrument] execve mem cage={} {}",
                                self.cageid,
                                line
                            );
                        }
                    }
                }
                let precompiled = Engine::detect_precompiled(&bytes);
                let module = match wasmtime_lind_utils::admission::check(
                    &bytes,
                    precompiled.is_some(),
                    &path,
                ) {
                    Err(e) => Err(wasmtime::Error::msg(format!("{e:#}"))),
                    Ok(()) => match precompiled {
                        Some(_) => unsafe { Module::deserialize(&engine, &bytes) },
                        None => Module::from_binary(&engine, &bytes),
                    },
                };
                sysdefs::lind_instrument!(
                    "[instrument] execve cage={} module deserialize/from_binary returned, ok={}",
                    self.cageid,
                    module.is_ok()
                );
                if let (Ok(module), Some(key)) = (&module, key) {
                    EXEC_MODULE_CACHE
                        .lock()
                        .unwrap()
                        .insert(key, module.clone(), bytes.len());
                }
                module
            }
        };

        // let exec_module = match detected {
        //     Ok(Some(_)) => unsafe { Module::deserialize_file(&engine, exec_file_path) },
        //     Ok(None) => Module::from_file(&engine, exec_file_path),
        //     Err(e) => {
        //         println!("failed to inspect exec file: {e:#}");
        //         return Ok(-(Errno::ENOENT as i32));
        //     }
        // };

        if let Err(ref e) = exec_module {
            println!("failed to load exec module: {e:#}");
            return Ok(-(Errno::ENOENT as i32));
        }
        // end
        if exec_module.is_err() {
            let shebang_res = parse_shebang(exec_file_path);

            if shebang_res.is_err() {
                return Ok(-(Errno::ENOEXEC as i32));
            }

            let shebang_opt = shebang_res.unwrap();
            if shebang_opt.is_none() {
                return Ok(-(Errno::ENOEXEC as i32));
            }

            // if shebang is present, we reconstruct the argv and path and call execve again with the interpreter specified by shebang
            let shebang = shebang_opt.unwrap();

            let new_argv = match build_shebang_argv(&shebang, &argv) {
                Ok(args) => args,
                Err(_) => return Ok(-(Errno::ENOEXEC as i32)),
            };
            // it's safe to unwrap here since above build_shebang_argv already checks if the interpreter path is valid
            let new_path = shebang.interpreter.to_str().unwrap().to_string();

            return self.execve_call(caller, new_path, new_argv, environs, recursion_depth + 1);
        }
        let exec_module = exec_module.unwrap();

        // get the base address of the memory
        let address = get_memory_base(&mut caller);

        // get the wasm stack top address
        let parent_stack_low_usr = caller.as_context().get_stack_top();

        // we store the unwind at the top of the user stack
        let parent_unwind_data_start_usr = parent_stack_low_usr;
        let parent_unwind_data_start_sys = address as u64 + parent_unwind_data_start_usr;

        // get the current stack pointer
        let stack_pointer = caller.get_stack_pointer().unwrap();

        // start unwind
        let asyncify_start_unwind_func = caller.get_asyncify_start_unwind().unwrap();

        // store the parameter at the top of the stack
        // reference comments in fork_call
        unsafe {
            *(parent_unwind_data_start_sys as *mut u32) =
                (parent_unwind_data_start_usr + UNWIND_METADATA_SIZE) as u32;
            *((parent_unwind_data_start_sys + 4) as *mut u32) = stack_pointer as u32;
        }

        // mark the start of unwind
        sysdefs::lind_instrument!(
            "[instrument] execve calling asyncify_start_unwind, cage={}",
            self.cageid
        );
        let _res =
            asyncify_start_unwind_func.call(&mut caller, parent_unwind_data_start_usr as i32);
        sysdefs::lind_instrument!(
            "[instrument] execve asyncify_start_unwind returned, cage={}",
            self.cageid
        );

        // get the asyncify_stop_unwind and asyncify_start_rewind, which will later
        // be used when the unwind process finished
        let asyncify_stop_unwind_func = caller.get_asyncify_stop_unwind().unwrap();

        let store = caller.as_context_mut().0;

        let cloned_lindboot_cli = self.lindboot_cli.clone();
        let cloned_lind_manager = self.lind_manager.clone();
        let cloned_cageid = self.cageid;

        let exec_call = self.exec_host.clone();

        store.set_on_called(Box::new(move |mut store| {
            sysdefs::lind_instrument!(
                "[instrument] execve on_called fired, cage={}",
                cloned_cageid
            );
            // unwind finished and we need to stop the unwind
            let _res = asyncify_stop_unwind_func.call(&mut store, ());
            sysdefs::lind_instrument!(
                "[instrument] execve asyncify_stop_unwind done, cage={}",
                cloned_cageid
            );

            // for exec, we do not need to do rewind after unwinding is done
            store.set_asyncify_state(AsyncifyState::Normal);

            // Unset original vmctx for the grate, since the exec-ed module will have a new vmctx.
            if !rm_vmctx_thread(cloned_cageid as u64, 0) {
                panic!(
                    "[wasmtime|run] Failed to remove existing VMContext for cage_id {}",
                    cloned_cageid
                );
            }

            // Grate calls only supports static linking for now, so we only register
            // grate workers when dylink is not enabled.
            if !dylink_enabled {
                // Unset original stack arena base for the grate, since the exec-ed module might have different memory layout
                unset_stack_arena_base(cloned_cageid as usize).unwrap_or_else(|e| {
                    panic!(
                        "failed to unset stack arena base for grate {}: {}",
                        cloned_cageid, e
                    )
                });
            }

            sysdefs::lind_instrument!(
                "[instrument] cage={} calling exec_call/execute_with_lind",
                cloned_cageid
            );
            let ret = exec_call(
                &cloned_lindboot_cli,
                &path,
                &argv,
                engine,
                exec_module,
                cloned_cageid,
                &cloned_lind_manager,
                &environs,
            );

            // If the exec'd module crashed (wasm trap, unreachable, etc.) rather
            // than exiting cleanly, we must still finalize the cage so the parent's
            // waitpid() unblocks.  Without this, the parent hangs forever because
            // cage_finalize (which records the zombie and sends SIGCHLD) is never
            // called.  Mirror the fork-crash cleanup path (see fork_call error
            // handling) exactly.
            if let Err(ref _e) = ret {
                cage::cage_record_exit_status(cloned_cageid as u64, cage::ExitStatus::Exited(1));
                if let Some(c) = cage::get_cage(cloned_cageid as u64) {
                    c.is_dead.store(true, std::sync::atomic::Ordering::Release);
                }
                threei::EXITING_TABLE.insert(cloned_cageid as u64);
                threei::handler_table::_rm_grate_from_handler(cloned_cageid as u64);
                cage::signal::lind_thread_exit(cloned_cageid as u64, THREAD_START_ID as u64);
                cage::cage_finalize(cloned_cageid as u64);
                cloned_lind_manager.decrement();
                return Ok(OnCalledAction::Finish(vec![Val::I32(1)]));
            }

            return Ok(OnCalledAction::Finish(ret.unwrap()));
        }));

        // set asyncify state to unwind
        store.set_asyncify_state(AsyncifyState::Unwind);

        // after returning from here, unwind process should start
        // we use 0 to tell upstream (e.g. rawposix) that exec is successful
        // so that they are safe to execute their own cleanup mechanisms
        return Ok(0);
    }

    // exit syscall
    // actual exit syscall that would kill other threads is not supported yet
    // TODO: exit_call should be switched to epoch interrupt method later
    pub fn exit_call(&self, mut caller: &mut Caller<'_, T>, code: i32, _is_last_thread: u64) {
        sysdefs::lind_instrument!("[instrument] exit_call cage={} code={}", self.cageid, code);
        // Capture values for the deferred OnCalledAction closure.
        // Every thread defers lind_thread_exit to OnCalledAction so that
        // the epoch_handler entry stays alive until the asyncify unwind
        // fully completes.  The actual last thread to finish handles
        // cage_finalize (zombie, SIGCHLD, rm_vmctx, cage removal).
        let deferred_cageid = self.cageid as u64;
        let deferred_tid = self.tid as u64;
        let deferred_lind_manager = self.lind_manager.clone();
        // get the base address of the memory
        let address = get_memory_base(&mut caller) as *mut u8;

        // get the wasm stack top address
        let parent_stack_low_usr = caller.as_context().get_stack_top();

        // we store the unwind at the top of the user stack
        let parent_unwind_data_start_usr = parent_stack_low_usr;
        let parent_unwind_data_start_sys = address as u64 + parent_unwind_data_start_usr;

        // get the stack pointer global
        let stack_pointer = caller.get_stack_pointer().unwrap();

        // A module without Asyncify cannot unwind: register the same exit
        // and have the host function return a trap (see `take_exit_trap`).
        if caller.get_export(ASYNCIFY_START_UNWIND).is_none() {
            let store = caller.as_context_mut().0;
            store.set_on_called(Box::new(move |_store| {
                let is_last = cage::signal::lind_thread_exit(deferred_cageid, deferred_tid);
                if is_last {
                    cage::cage_finalize(deferred_cageid);
                    if !rm_vmctx_thread(deferred_cageid, 0) {
                        lind_log!(
                            Default,
                            "[wasmtime|exit] Failed to remove VMContext for cage_id {}",
                            deferred_cageid
                        );
                    }
                    deferred_lind_manager.decrement();
                }
                Ok(OnCalledAction::Finish(vec![Val::I32(code)]))
            }));
            EXIT_TRAP.with(|t| t.set(Some((deferred_cageid, code))));
            return;
        }
        let asyncify_start_unwind_func = caller.get_asyncify_start_unwind().unwrap();

        // store the parameter at the top of the stack
        // reference comments in fork_call
        unsafe {
            *(parent_unwind_data_start_sys as *mut u32) =
                (parent_unwind_data_start_usr + UNWIND_METADATA_SIZE) as u32;
            *((parent_unwind_data_start_sys + 4) as *mut u32) = stack_pointer as u32;
        }

        // mark the start of unwind
        let _res =
            asyncify_start_unwind_func.call(&mut caller, parent_unwind_data_start_usr as i32);

        // get the asyncify_stop_unwind, which will later
        // be used when the unwind process finished
        let asyncify_stop_unwind_func = caller.get_asyncify_stop_unwind().unwrap();

        let store = caller.as_context_mut().0;

        store.set_on_called(Box::new(move |mut store| {
            // unwind finished and we need to stop the unwind
            let _res = asyncify_stop_unwind_func.call(&mut store, ());

            // Remove this thread from epoch_handler.  If this was the
            // actual last thread in the cage, lind_thread_exit returns
            // true and we handle full cage teardown.
            let is_last = cage::signal::lind_thread_exit(deferred_cageid, deferred_tid);
            if is_last {
                // cage_finalize waits for grate_inflight to drain,
                // records zombie/SIGCHLD, removes fdtable + cage.
                cage::cage_finalize(deferred_cageid);

                // Remove the VMContext pool
                if !rm_vmctx_thread(deferred_cageid, 0) {
                    lind_log!(
                        Default,
                        "[wasmtime|exit] Failed to remove VMContext for cage_id {}",
                        deferred_cageid
                    );
                }

                // Decrement the global cage count.
                deferred_lind_manager.decrement();
            }

            return Ok(OnCalledAction::Finish(vec![Val::I32(code)]));
        }));

        // set asyncify state to unwind
        store.set_asyncify_state(AsyncifyState::Unwind);
        // after returning from here, unwind process should start
    }

    // setjmp call
    // Basically do an unwind and rewind to the current process, and store the unwind_data into a hashmap
    // with the hash of the unwind_data as the key. The hash of the unwind_data also serves as the jmp_buf data.
    // When longjmp is called, the hash in the jmp_buf is retrieved and the unwind_data is obtained from the hashmap
    // Then perform an unwind on the current process, but then replace the unwind_data with the saved unwind_data
    // retrieved from hashmap, and continue the rewind. This approach allows the wasm process to restore to its
    // previous state
    pub fn setjmp_call(&self, mut caller: &mut Caller<'_, T>, jmp_buf: u32) -> Result<i32> {
        // get the base address of the memory
        let address = get_memory_base(&mut caller);

        // get the wasm stack top address
        let stack_low_usr = caller.as_context().get_stack_top();

        // we store the unwind at the top of the user stack
        let unwind_data_start_usr = stack_low_usr;
        let unwind_data_start_sys = address as u64 + unwind_data_start_usr;

        // get the stack pointer global
        let stack_pointer = caller.get_stack_pointer().unwrap();

        // start unwind
        let asyncify_start_unwind_func = caller.get_asyncify_start_unwind().unwrap();

        // store the parameter at the top of the stack
        // reference comments in fork_call
        unsafe {
            *(unwind_data_start_sys as *mut u32) =
                (unwind_data_start_usr + UNWIND_METADATA_SIZE) as u32;
            *((unwind_data_start_sys + 4) as *mut u32) = stack_pointer as u32;
        }

        // mark the start of unwind
        let _res = asyncify_start_unwind_func.call(&mut caller, unwind_data_start_usr as i32);

        // get the asyncify_stop_unwind and asyncify_start_rewind, which will later
        // be used when the unwind process finished
        let asyncify_stop_unwind_func = caller.get_asyncify_stop_unwind().unwrap();
        let asyncify_start_rewind_func = caller.get_asyncify_start_rewind().unwrap();

        // we want to send this address to the thread
        let cloned_address = address as u64;

        // set up unwind callback function
        let store = caller.as_context_mut().0;
        store.set_on_called(Box::new(move |mut store| {
            // once unwind is finished, buf[0] (u32) holds the final write position
            let unwind_data_end_usr = unsafe { *(unwind_data_start_sys as *mut u32) } as u64;

            // unwind finished and we need to stop the unwind
            let _res = asyncify_stop_unwind_func.call(&mut store, ());

            let rewind_total_size = (unwind_data_end_usr - unwind_data_start_usr) as usize;

            // store the unwind data
            let hash =
                store.store_unwind_data(unwind_data_start_sys as *const u8, rewind_total_size);
            unsafe {
                std::ptr::write_unaligned((cloned_address + jmp_buf as u64) as *mut u64, hash);
            }

            // mark the parent to rewind state
            let _ = asyncify_start_rewind_func.call(&mut store, unwind_data_start_usr as i32);

            // set up asyncify state and return value
            store.set_asyncify_state(AsyncifyState::Rewind(0));

            // return InvokeAgain here would make parent re-invoke main
            return Ok(OnCalledAction::InvokeAgain);
        }));

        // set asyncify state to unwind
        store.set_asyncify_state(AsyncifyState::Unwind);

        // after returning from here, unwind process should start
        return Ok(0);
    }

    // longjmp call
    // See comment above `setjmp_call`
    pub fn longjmp_call(
        &self,
        mut caller: &mut Caller<'_, T>,
        jmp_buf: u32,
        retval: i32,
    ) -> Result<i32> {
        // get the base address of the memory
        let address = get_memory_base(&mut caller);

        // get the wasm stack top address
        let stack_low_usr = caller.as_context().get_stack_top();

        // we store the unwind at the top of the user stack
        let unwind_data_start_usr = stack_low_usr;
        let unwind_data_start_sys = address as u64 + unwind_data_start_usr;

        // get the stack pointer global
        let stack_pointer = caller.get_stack_pointer().unwrap();

        // start unwind
        let asyncify_start_unwind_func = caller.get_asyncify_start_unwind().unwrap();

        // store the parameter at the top of the stack
        // reference comments in fork_call
        unsafe {
            *(unwind_data_start_sys as *mut u32) =
                (unwind_data_start_usr + UNWIND_METADATA_SIZE) as u32;
            *((unwind_data_start_sys + 4) as *mut u32) = stack_pointer as u32;
        }

        // mark the start of unwind
        let _res = asyncify_start_unwind_func.call(&mut caller, unwind_data_start_usr as i32);

        // get the asyncify_stop_unwind and asyncify_start_rewind, which will later
        // be used when the unwind process finished
        let asyncify_stop_unwind_func = caller.get_asyncify_stop_unwind().unwrap();
        let asyncify_start_rewind_func = caller.get_asyncify_start_rewind().unwrap();

        // we want to send this address to the thread
        let cloned_address = address as u64;

        // set up unwind callback function
        let store = caller.as_context_mut().0;
        store.set_on_called(Box::new(move |mut store| {
            // unwind finished and we need to stop the unwind
            let _res = asyncify_stop_unwind_func.call(&mut store, ());

            let hash =
                unsafe { std::ptr::read_unaligned((cloned_address + jmp_buf as u64) as *mut u64) };
            // retrieve the unwind data
            let data = store.retrieve_unwind_data(hash);

            let result = retval;

            if let Some(unwind_data) = data {
                // replace the unwind data
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        unwind_data.as_ptr(),
                        unwind_data_start_sys as *mut u8,
                        unwind_data.len(),
                    );
                }
            } else {
                // if the hash does not exist
                // according to standard, calling longjmp with invalid jmp_buf would
                // cause undefined behavior and may lead to crash. Since invalid jmp_buf is not able to be detected,
                // it will not return any kind of error.
                // However, our approach of using Asyncify to implement longjmp is able to detect it
                // and return an error if we want. But let's just follow the standard and just crash the program
                panic!("invalid longjmp jmp_buf!");
            }

            // mark the parent to rewind state
            let _ = asyncify_start_rewind_func.call(&mut store, unwind_data_start_usr as i32);

            // set up asyncify state and return value
            store.set_asyncify_state(AsyncifyState::Rewind(result));

            // return InvokeAgain here would make parent re-invoke main
            return Ok(OnCalledAction::InvokeAgain);
        }));

        // set asyncify state to unwind
        store.set_asyncify_state(AsyncifyState::Unwind);

        // after returning from here, unwind process should start
        return Ok(0);
    }

    // Get the cageid associated with the context.
    pub fn this_cageid(&self) -> i32 {
        self.cageid
    }

    // get the next thread id
    fn next_thread_id(&self) -> Option<u32> {
        match self
            .next_threadid
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| match v {
                ..=0x1ffffffe => Some(v + 1),
                _ => None,
            }) {
            Ok(v) => Some(v + 1),
            Err(_) => None,
        }
    }

    // return true if the lind process had thread before
    pub fn had_threads(&self) -> bool {
        // if next_threadid had incremented, that means the process
        // created some threads before
        if self.next_threadid.load(Ordering::Relaxed) != 1 {
            true
        } else {
            false
        }
    }

    // fork the state for new process
    pub fn fork_process(&self) -> Self {
        let cloned_got = if let Some(got) = self.got_table.as_ref() {
            let got_guard = got.lock().unwrap();
            Some(Arc::new(Mutex::new(got_guard.clone_with_cache())))
        } else {
            None
        };

        let forked_ctx = Self {
            linker: None,          // Linker is explicitly set up by the caller
            got_table: cloned_got, // use GOT with cloned cache, GOT entries will be constructed later
            modules: self.modules.clone(),
            dlopen_modules: self.dlopen_modules.clone(),
            cageid: 0,                                  // cageid is managed by lind-common
            tid: 1,                                     // thread id starts from 1
            next_threadid: Arc::new(AtomicU32::new(1)), // thread id starts from 1
            lind_manager: self.lind_manager.clone(),
            lindboot_cli: self.lindboot_cli.clone(),
            // A new process gets its own slot: the value set by a fork of this process must not
            // be taken (or overwritten) by a fork of another process that runs at the same time.
            pending_clone_visible_retval: Arc::new(Mutex::new(None)),
            thread_stack_size: self.thread_stack_size,
            get_cx: self.get_cx.clone(),
            fork_host: self.fork_host.clone(),
            exec_host: self.exec_host.clone(),
        };

        return forked_ctx;
    }

    // fork the state for new thread
    pub fn fork_thread(&self) -> Self {
        let cloned_got = if let Some(got) = self.got_table.as_ref() {
            let got_guard = got.lock().unwrap();
            Some(Arc::new(Mutex::new(got_guard.clone_with_cache())))
        } else {
            None
        };

        let forked_ctx = Self {
            linker: None,          // Linker is explicitly set up by the caller
            got_table: cloned_got, // use GOT with cloned cache, GOT entries will be constructed later
            modules: self.modules.clone(),
            dlopen_modules: self.dlopen_modules.clone(),
            cageid: self.cageid,
            tid: self.tid,
            next_threadid: self.next_threadid.clone(),
            lind_manager: self.lind_manager.clone(),
            lindboot_cli: self.lindboot_cli.clone(),
            pending_clone_visible_retval: self.pending_clone_visible_retval.clone(),
            thread_stack_size: self.thread_stack_size,
            get_cx: self.get_cx.clone(),
            fork_host: self.fork_host.clone(),
            exec_host: self.exec_host.clone(),
        };

        return forked_ctx;
    }
}

// get the base address of the wasm process
pub fn get_memory_base<T: Clone + Send + 'static + std::marker::Sync>(
    mut caller: &mut Caller<'_, T>,
) -> u64 {
    let em = caller
        .as_context_mut()
        .0
        .all_memories()
        .next()
        .expect("no defined memory found");
    if let Some(base) = em.shared_base_ptr() {
        base as usize as u64
    } else {
        em.unshared()
            .expect("expected memory")
            .data_ptr(caller.as_context()) as usize as u64
    }
}

/// Returns `(base_ptr_as_u64, data_size_in_bytes)` for the first guest linear
/// memory. Use this instead of `get_memory_base` whenever bounds checks are
/// needed before accessing guest memory.
pub fn get_memory_base_and_size<T: Clone + Send + 'static + std::marker::Sync>(
    mut caller: &mut Caller<'_, T>,
) -> (u64, usize) {
    let em = caller
        .as_context_mut()
        .0
        .all_memories()
        .next()
        .expect("no defined memory found");
    if let Some(base) = em.shared_base_ptr() {
        let size = unsafe {
            let vm = em.shared().expect("shared memory");
            (*vm.vmmemory_ptr().as_ptr())
                .current_length
                .load(std::sync::atomic::Ordering::SeqCst)
        };
        (base as usize as u64, size)
    } else {
        let m = em.unshared().expect("expected memory");
        let base = m.data_ptr(caller.as_context()) as usize as u64;
        let size = m.data_size(caller.as_context());
        (base, size)
    }
}

// entry point of fork syscall
pub fn lind_fork<
    T: LindHost<T, U> + Clone + Send + 'static + std::marker::Sync,
    U: Clone + Send + 'static + std::marker::Sync,
>(
    caller: &mut Caller<'_, T>,
    child_cageid: u64,
) -> Result<i32> {
    let host = caller.data().clone();
    let ctx = host.get_ctx();
    ctx.fork_call(caller, child_cageid)
}

// entry point of pthread_create syscall
pub fn lind_pthread_create<
    T: LindHost<T, U> + Clone + Send + 'static + std::marker::Sync,
    U: Clone + Send + 'static + std::marker::Sync,
>(
    caller: &mut Caller<'_, T>,
    stack_addr: u32,
    stack_size: u32,
    child_tid: u64,
) -> Result<i32> {
    let host = caller.data().clone();
    let ctx = host.get_ctx();
    ctx.pthread_create_call(caller, stack_addr, stack_size, child_tid)
}

// entry point of catch_rewind
pub fn catch_rewind<
    T: LindHost<T, U> + Clone + Send + 'static + std::marker::Sync,
    U: Clone + Send + 'static + std::marker::Sync,
>(
    caller: &mut Caller<'_, T>,
) -> Option<i32> {
    let host = caller.data().clone();
    let ctx = host.get_ctx();
    ctx.catch_rewind(caller)
}

/// Re-entering Wasmtime trampoline for `clone` semantics (fork / pthread_create).
///
/// This function is the **Wasmtime re-entry trampoline** used by the Lind to
/// complete cloning semantics that must be implemented inside the runtime.
///
/// Conceptually, the execution flow is:
///   Wasm
///     -> Wasmtime lind-common trampoline
///     -> 3i dispatch with grateid=RAWPOSIX
///     -> RawPOSIX syscall handling (decides fork vs thread)
///     -> 3i dispatch with grateid=WASMTIME
///     -> **back to Wasmtime (this function)**
///         -> lind_fork / lind_pthread_create
///
/// During `lind-boot` initialization, this function is extracted as a raw `u64`
/// function pointer and registered into the **3i handler table**, so RawPOSIX
/// can dispatch back into Wasmtime when it needs runtime support.
///
/// ## fork vs pthread_create
///
/// The decision is encoded in the `CloneArgStruct.flags`:
/// - If `CLONE_VM` is **not** set： treat as **cage(process) clone** (fork-like)
///     and call `lind_fork`.
/// - If `CLONE_VM` **is** set： treat as **thread clone** (pthread_create-like)
///     and call `lind_pthread_create`.
///
/// ## VMContext resolution
///
/// We must re-enter the correct Wasmtime instance/thread, so we resolve the
/// appropriate `VMContext` using the parent cage and the parent tid from the active
/// per-thread VMContext table. See more details on [lind-3i/src/lib.rs].
pub fn clone_syscall<T, U>(
    cageid: u64,
    clone_arg: u64,
    clone_arg_cageid: u64,
    parent_cageid: u64,
    parent_tid: u64,
    child_cageid: u64,
    _arg3_cageid: u64,
    _arg4: u64,
    _arg4_cageid: u64,
    _arg5: u64,
    _arg5_cageid: u64,
    _arg6: u64,
    _arg6_cageid: u64,
) -> i32
where
    T: LindHost<T, U> + Clone + Send + Sync + 'static,
    U: Clone + Send + Sync + 'static,
{
    unsafe {
        // Resolve the correct VMContext wrapper to re-enter Wasmtime.
        //
        // For fork-like clones we always use cage-level VMContext.
        // For thread clones we use the per-thread VMContext of `parent_tid`,
        // except that `parent_tid == 1` uses cage-level VMContext.
        let vmctx_wrapper: VmCtxWrapper = match get_vmctx_thread(parent_cageid, parent_tid) {
            Some(v) => v,
            None => {
                panic!("no VMContext found for cage_id {}", parent_cageid);
            }
        };

        // Convert back to VMContext
        let opaque: *mut VMOpaqueContext = vmctx_wrapper.as_ptr() as *mut VMOpaqueContext;
        let vmctx_raw: *mut VMContext =
            unsafe { VMContext::from_opaque(NonNull::new_unchecked(opaque)).as_ptr() };

        let ret = Caller::with(vmctx_raw, |mut caller: Caller<'_, T>| {
            // Validate clone_arg inside Caller::with where memory bounds are available.
            // clone_arg is a host address (memory_base + guest_offset) and bypasses the
            // normal sc_convert validation path, so we must check it explicitly.
            let (mem_base, mem_size) = get_memory_base_and_size(&mut caller);
            let struct_size = std::mem::size_of::<sys_struct::CloneArgStruct>();
            let clone_arg_usize = clone_arg as usize;
            let mem_base_usize = mem_base as usize;
            match clone_arg_usize.checked_add(struct_size) {
                Some(end)
                    if clone_arg_usize >= mem_base_usize && end <= mem_base_usize + mem_size => {}
                _ => return -(Errno::EFAULT as i32),
            }

            // `clone_arg` points to a shared ABI struct carrying clone flags and
            // thread creation parameters (stack, tid pointer, etc.).
            let args = &mut *(clone_arg as *mut sys_struct::CloneArgStruct);
            // Determine whether this clone request represents:
            // if CLONE_VM is set, we are creating a new thread (i.e. pthread_create)
            // otherwise, we are creating a process (i.e. fork)
            let isthread = args.flags & sys_const::CLONE_VM;

            if isthread == 0 {
                // fork
                match lind_fork(&mut caller, child_cageid) {
                    Ok(res) => res,
                    Err(_e) => -1,
                }
            } else {
                // pthread_create
                match lind_pthread_create(
                    &mut caller,
                    args.stack as u32,
                    args.stack_size as u32,
                    args.child_tid,
                ) {
                    Ok(res) => res,
                    Err(_e) => -1,
                }
            }
        });

        set_vmctx_thread(parent_cageid, parent_tid, vmctx_wrapper);
        return ret;
    }
}

/// Entry point for `execve` after RawPOSIX-side processing.
///
/// This function represents the *return-to-Wasmtime* boundary after RawPOSIX
/// has finished its syscall-level work for `execve`.
///
/// Conceptually, the execution flow is:
///   Wasm
///     -> Wasmtime lind-common trampoline
///     -> 3i dispatch with grateid=RAWPOSIX
///     -> RawPOSIX syscall handling
///     -> 3i dispatch with grateid=WASMTIME
///     -> **back to Wasmtime**
///
/// `exec_syscall` is the point where we re-enter Wasmtime execution and
/// continue with Wasmtime-specific logic (e.g., instantiating the new module,
/// updating the caller context, and transferring control).
///
/// The function pointer of `exec_syscall` is registered into the 3i handler
/// table during lind-boot initialization (see `lind-boot/execute.rs` for the
/// detailed registration logic).
///
/// From that point on, 3i may invoke this function as a callback when an
/// `execve` syscall requires Wasmtime-side continuation.
///
/// ---
///
/// Cage ID semantics:
///
/// Due to the presence of *grates*, the cage that *issues* the syscall is not
/// necessarily the cage whose Wasmtime instance must be resumed.
///
/// In particular, path-related arguments may originate from a different cage
/// than `cageid`. Therefore, we explicitly use `path_cageid` as the *source
/// cage ID* when retrieving the `VMContext`.
///
/// This reflects the logical ownership of the address space that contains
/// the `path` argument. For the conceptual model behind this separation,
/// see the Grate/API documentation.
pub fn exec_syscall<T, U>(
    cageid: u64,
    path: u64,
    path_cageid: u64,
    argv: u64,
    argv_cageid: u64,
    envs: u64,
    envs_cageid: u64,
    _arg4: u64,
    _arg4_cageid: u64,
    _arg5: u64,
    _arg5_cageid: u64,
    _arg6: u64,
    _arg6_cageid: u64,
) -> i32
where
    T: LindHost<T, U> + Clone + Send + Sync + 'static,
    U: Clone + Send + Sync + 'static,
{
    unsafe {
        let vmctx_wrapper: VmCtxWrapper =
            match get_vmctx_thread(path_cageid, THREAD_START_ID as u64) {
                Some(v) => v,
                None => {
                    panic!("no VMContext found for cage_id {}", path_cageid);
                }
            };
        // Convert back to VMContext
        let opaque: *mut VMOpaqueContext = vmctx_wrapper.as_ptr() as *mut VMOpaqueContext;

        let vmctx_raw: *mut VMContext =
            unsafe { VMContext::from_opaque(NonNull::new_unchecked(opaque)).as_ptr() };

        Caller::with(vmctx_raw, |mut caller: Caller<'_, T>| {
            let host = caller.data().clone();
            let ctx = host.get_ctx();

            // parse the arguments from the caller's memory space
            let path = match parse_path(path) {
                Ok(path) => path,
                Err(_) => return -(Errno::EFAULT as i32),
            };

            let argv = match parse_argv(argv) {
                Ok(argv) => argv,
                Err(_) => return -(Errno::EFAULT as i32),
            };

            let envs = match parse_env(envs) {
                Ok(envs) => envs,
                Err(_) => return -(Errno::EFAULT as i32),
            };

            // exec depth starts from 1
            match ctx.execve_call(&mut caller, path, argv, envs, 1) {
                Ok(ret) => ret,
                Err(e) => {
                    log::error!("failed to exec: {}", e);
                    -1
                }
            }
        })
    }
}

/// Re-entering Wasmtime trampoline for the `exit` syscall.
///
/// This function serves as the **Wasmtime re-entry trampoline** for `exit`,
/// bridging execution back from the Lind / RawPOSIX world into Wasmtime.
///
/// Conceptually, the execution flow is:
///   Wasm
///     -> Wasmtime lind-common trampoline
///     -> 3i dispatch with grateid=RAWPOSIX
///     -> RawPOSIX syscall handling
///     -> 3i dispatch with grateid=WASMTIME
///     -> **back to Wasmtime**
///
/// During `lind-boot` initialization, this function is extracted as a raw
/// `u64` function pointer and registered into the **3i handler table**.
/// All subsequent `exit` syscalls are routed through this trampoline.
///
/// ## Thread exit vs. Cage (process) exit
///
/// The `exit` syscall must distinguish between **Thread exit** (non-last thread)
/// and **Cage / process exit** (or last thread exit) This distinction is resolved
/// in RawPOSIX, which determines whether the exiting thread is the last live
/// thread in the cage. The result is passed back through the `is_last_thread`
/// flag:
///
/// - `0`: not the last thread
/// - `1`: last thread (entire cage must be torn down)
///
/// Resource cleanup for the entire cage is triggered only when
/// `is_last_thread == 1` in exit_call implementation.
///
/// ## VMContext resolution
///
/// Since each thread owns a distinct `VMContext`, we must use `tid` to
/// resolve the correct context:
/// - `tid == 1`: main thread VMContext
/// - otherwise: per-thread VMContext
///
/// This VMContext is then used to re-enter Wasmtime and invoke
/// `ctx.exit_call`, completing the control transfer.
pub fn exit_syscall<T, U>(
    cageid: u64,
    exit_code: u64,
    exit_code_cageid: u64,
    tid: u64,
    is_last_thread: u64,
    _arg3: u64,
    _arg3_cageid: u64,
    _arg4: u64,
    _arg4_cageid: u64,
    _arg5: u64,
    _arg5_cageid: u64,
    _arg6: u64,
    _arg6_cageid: u64,
) -> i32
where
    T: LindHost<T, U> + Clone + Send + Sync + 'static,
    U: Clone + Send + Sync + 'static,
{
    unsafe {
        // Resolve the correct VMContext wrapper based on thread id.
        // Since `exit` is thread-specific, we always use `tid` to resolve the context,
        // even for the main thread (`tid == 1`).
        let vmctx_wrapper: VmCtxWrapper = match get_vmctx_thread(exit_code_cageid, tid) {
            Some(v) => v,
            None => {
                panic!("no VMContext found for cage_id {}", exit_code_cageid);
            }
        };

        // Convert the stored opaque pointer back into a concrete VMContext
        // so that we can safely re-enter Wasmtime execution.
        let opaque: *mut VMOpaqueContext = vmctx_wrapper.as_ptr() as *mut VMOpaqueContext;
        let vmctx_raw: *mut VMContext =
            unsafe { VMContext::from_opaque(NonNull::new_unchecked(opaque)).as_ptr() };

        // Re-enter Wasmtime with the recovered VMContext.
        Caller::with(vmctx_raw, |mut caller: Caller<'_, T>| {
            let host = caller.data().clone();
            let ctx = host.get_ctx();

            // Delegate exit handling back to Wasmtime.
            // `is_last_thread` determines whether this is a thread exit
            // or a full cage (process) exit.
            ctx.exit_call(&mut caller, exit_code as i32, is_last_thread);

            // `exit` syscall is not expected to fail.
            0
        })
    }
}

pub fn setjmp_call<
    T: LindHost<T, U> + Clone + Send + 'static + std::marker::Sync,
    U: Clone + Send + 'static + std::marker::Sync,
>(
    caller: &mut Caller<'_, T>,
    jmp_buf: u32,
) -> i32 {
    // first let's check if the process is currently in rewind state
    let rewind_res = catch_rewind(caller);
    if rewind_res.is_some() {
        return rewind_res.unwrap();
    }

    let host = caller.data().clone();
    let ctx = host.get_ctx();

    ctx.setjmp_call(caller, jmp_buf).unwrap()
}

pub fn longjmp_call<
    T: LindHost<T, U> + Clone + Send + 'static + std::marker::Sync,
    U: Clone + Send + 'static + std::marker::Sync,
>(
    caller: &mut Caller<'_, T>,
    jmp_buf: u32,
    retval: i32,
) -> i32 {
    let host = caller.data().clone();
    let ctx = host.get_ctx();

    let _res = ctx.longjmp_call(caller, jmp_buf, retval);

    0
}

pub fn current_cageid<
    T: LindHost<T, U> + Clone + Send + 'static + std::marker::Sync,
    U: Clone + Send + 'static + std::marker::Sync,
>(
    caller: &mut Caller<'_, T>,
) -> i32 {
    // Read it in place: cloning the host context to get at it would clone
    // the whole lind context (linker, module lists, lind-boot options), and
    // make-syscall asks for it on every syscall.
    caller.data_mut().get_ctx_mut().this_cageid()
}

// Get thread id of current caller
pub fn current_tid<T, U>(caller: &mut Caller<'_, T>) -> i32
where
    T: LindHost<T, U> + Clone + Send + Sync + 'static,
    U: Clone + Send + Sync + 'static,
{
    caller.data().get_ctx().tid as i32
}

// attach a new SharedMemory to the Linker for multi-threading usage
// Warning: only set need_init to true for first cage initialization
//
// `all_modules` should include the main module plus all preload library modules.
// The shared memory is created with limits that satisfy every module's import
// declaration: min = max(all declared mins), max = min(all declared maxes).
pub fn attach_shared_memory<
    T: LindHost<T, U> + Clone + Send + Sync + 'static,
    U: Clone + Send + Sync + 'static,
>(
    store: impl AsContext<Data = T>,
    mut linker: &mut Linker<T>,
    all_modules: &[Module],
    need_init: bool,
    cageid: i32,
) -> Result<()> {
    // Find the shared memory import in the first module (main module) to get
    // the import namespace / name under which to register the memory.
    let main_module = all_modules
        .first()
        .ok_or_else(|| anyhow!("no modules provided"))?;

    let mut import_module_name = "";
    let mut import_name = "";
    let mut found = false;
    for import in main_module.imports() {
        if let Some(m) = import.ty().memory() {
            if m.is_shared() {
                import_module_name = import.module();
                import_name = import.name();
                found = true;
                break;
            }
        }
    }
    if !found {
        return Err(anyhow!("Main Module does not contain a shared memory"));
    }

    // In lind-wasm the linear memory is always a fixed 4 GiB physical
    // reservation (MmapMemory overrides max to MAX_MEMORY_SIZE = 4 GiB).
    // The wasm modules may declare a smaller `max` (e.g. 1024 pages = 64 MiB)
    // but that is a compiler artifact — the runtime must honour the full 4 GiB.
    // We therefore always create the shared memory with max = 65536 pages (4 GiB)
    // and grow to that size immediately, so that `current_length` reflects the
    // true accessible extent.  The max-limit type check in matching.rs is
    // relaxed for shared memories to allow this.
    //
    // We still compute combined_min (= max of all declared mins) to satisfy
    // every module's minimum requirement.
    let mut combined_min: u64 = 0;
    for module in all_modules.iter() {
        for import in module.imports() {
            if let Some(m) = import.ty().memory() {
                if m.is_shared() {
                    combined_min = combined_min.max(m.minimum());
                    break;
                }
            }
        }
    }

    // Always use 65536 pages (4 GiB) as the declared maximum so that
    // current_length can be grown to the full physical reservation.
    const LIND_MAX_PAGES: u64 = 65536;

    let mem_type = wasmtime::MemoryTypeBuilder::new()
        .shared(true)
        .min(combined_min)
        .max(Some(LIND_MAX_PAGES))
        .build()
        .map_err(anyhow::Error::from)?;

    let mem = SharedMemory::new(main_module.engine(), mem_type)?;

    // Grow to the full 4 GiB so that every wasm address in [0, 4GiB) passes
    // the current_length bounds check.  The physical pages are already reserved
    // by MmapMemory; this just makes them PROT_READ|PROT_WRITE and updates
    // current_length atomically.
    let delta = LIND_MAX_PAGES.saturating_sub(combined_min);
    if delta > 0 {
        mem.grow(delta)
            .map_err(anyhow::Error::from)
            .context("failed to grow shared memory to 4 GiB")?;
    }

    if need_init {
        let memory_base = mem.get_memory_base();

        // The modules' initial memory (data, stack, start of the heap) is
        // written as soon as they are instantiated: say so, so that a
        // runtime that commits memory on first touch (an SGX enclave,
        // through an exception) can commit it now instead.
        unsafe {
            libc::madvise(
                memory_base as *mut libc::c_void,
                (combined_min as usize) << 16,
                libc::MADV_WILLNEED,
            );
        }

        // lind-wasm: reset the entire 4 GiB wasm linear memory to PROT_NONE
        // before handing it to rawposix. rawposix vmmap is solely responsible
        // for promoting pages to PROT_READ|PROT_WRITE as the guest accesses
        // them. early_init_stack (dylink) and the make_syscall in
        // new_started_impl_with_lind re-establish the required initial regions
        // before any wasm code runs.
        unsafe {
            libc::mprotect(
                memory_base as *mut libc::c_void,
                1usize << 32,
                libc::PROT_NONE,
            );
        }

        cage::init_vmmap(cageid as u64, memory_base as usize, None);
    }
    linker.define(&store, import_module_name, import_name, mem.clone())?;

    Ok(())
}

pub fn early_init_stack(cageid: u64, stack_start: i32, stack_end: i32) -> Result<()> {
    // TODO: currently we explicitly allocate first guard page (0-stack_start)
    // due to a known issue. This should be fixed in the future and only allocate
    // the actual stack space (stack_start-stack_end)

    let ret = make_syscall(
        cageid,                // self cageid
        (MMAP_SYSCALL) as u64, // syscall num
        0, // since wasmtime operates with lower level memory, it always interacts with underlying os
        cageid, // target cageid (should be same)
        0, // map from address 0 (includes the leading guard page per the TODO above)
        cageid,
        stack_end as u64, // length: guard page + stack
        cageid,
        // PROT_READ | PROT_WRITE: stack needs both read and write access
        (typemap::PROT_READ | typemap::PROT_WRITE) as u64,
        cageid,
        // MAP_PRIVATE: changes are not shared; MAP_ANONYMOUS: not file-backed;
        // MAP_FIXED: must map at the exact address (address 0 for guard page + stack region)
        (typemap::MAP_PRIVATE | typemap::MAP_ANONYMOUS | typemap::MAP_FIXED) as u64,
        cageid,
        u64::MAX, // fd: -1 (required for MAP_ANONYMOUS mappings)
        cageid,
        0,
        cageid,
    );

    if ret < 0 {
        return Err(anyhow!("failed to allocate stack"));
    }

    Ok(())
}

/// The exit of a cage whose module was built without Asyncify (one that
/// never forks, execs or starts threads, such as a compiler pass): it cannot
/// unwind its stack, so the host function that handles its exit syscall
/// returns this error instead, which Wasmtime raises as a trap and unwinds
/// natively. The `OnCalledAction` that `exit_call` registered then finishes
/// the exit as it does after an Asyncify unwind.
#[derive(Debug)]
pub struct ExitWithoutAsyncify {
    pub cageid: u64,
    pub code: i32,
}

impl std::fmt::Display for ExitWithoutAsyncify {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cage {} exited with {}", self.cageid, self.code)
    }
}

impl std::error::Error for ExitWithoutAsyncify {}

thread_local! {
    /// Set by `exit_call` for a module without Asyncify: the cage that
    /// exited and its exit code, until the host function the cage called
    /// takes it (see [`take_exit_trap`]).
    static EXIT_TRAP: std::cell::Cell<Option<(u64, i32)>> = const { std::cell::Cell::new(None) };
}

/// The trap that ends cage `cageid`, if it just exited without Asyncify.
/// A host function called by that cage returns it as its error. Only that
/// cage's call takes it: an exit routed through a grate returns through the
/// grate's own host calls first, which must not trap.
pub fn take_exit_trap(cageid: u64) -> Option<wasmtime::Error> {
    EXIT_TRAP.with(|t| match t.get() {
        Some((cage, code)) if cage == cageid => {
            t.set(None);
            Some(wasmtime::Error::new(ExitWithoutAsyncify { cageid, code }))
        }
        _ => None,
    })
}

// check if the module has the necessary exported Asyncify functions
fn support_asyncify(module: &Module) -> bool {
    module.get_export(ASYNCIFY_START_UNWIND).is_some()
        && module.get_export(ASYNCIFY_STOP_UNWIND).is_some()
        && module.get_export(ASYNCIFY_START_REWIND).is_some()
        && module.get_export(ASYNCIFY_STOP_REWIND).is_some()
}

// check if each exported Asyncify function has correct signature
fn has_correct_signature(module: &Module) -> bool {
    if !match module.get_export(ASYNCIFY_START_UNWIND) {
        Some(ExternType::Func(ty)) => {
            ty.params().len() == 1
                && ty.params().nth(0).unwrap().is_i32()
                && ty.results().len() == 0
        }
        _ => false,
    } {
        return false;
    }
    if !match module.get_export(ASYNCIFY_STOP_UNWIND) {
        Some(ExternType::Func(ty)) => ty.params().len() == 0 && ty.results().len() == 0,
        _ => false,
    } {
        return false;
    }
    if !match module.get_export(ASYNCIFY_START_REWIND) {
        Some(ExternType::Func(ty)) => {
            ty.params().len() == 1
                && ty.params().nth(0).unwrap().is_i32()
                && ty.results().len() == 0
        }
        _ => false,
    } {
        return false;
    }
    if !match module.get_export(ASYNCIFY_STOP_REWIND) {
        Some(ExternType::Func(ty)) => ty.params().len() == 0 && ty.results().len() == 0,
        _ => false,
    } {
        return false;
    }

    true
}

/// Stores a pending parent-visible return value for the current logical
/// `clone`/`fork`.
///
/// This should be called on the first, non-rewind execution path after the
/// syscall/interposition layer has produced the value that should be exposed
/// to the parent guest. For example, a grate may perform the real fork but
/// return a spoofed value that should later be returned from the guest's
/// `fork()` call site.
///
/// The value is not returned to the guest immediately here. Instead, it is
/// saved until the parent-side Asyncify rewind replay reaches the same
/// `make-syscall` import again. At that point, `take_pending_clone_visible_retval`
/// consumes this value and uses it to override the positive real child cage id.
///
/// The slot is protected by a mutex and stored behind an `Arc` so that it
/// survives `HostCtx`/`LindCtx` cloning across fork setup.
pub fn set_pending_clone_visible_retval<
    T: LindHost<T, U> + Clone + Send + 'static + std::marker::Sync,
    U: Clone + Send + 'static + std::marker::Sync,
>(
    caller: &mut Caller<'_, T>,
    retval: i32,
) -> Result<()> {
    let ctx = caller.data_mut().get_ctx_mut();

    let mut slot = ctx.pending_clone_visible_retval.lock().unwrap();

    *slot = Some(retval);

    Ok(())
}

/// Consumes the pending parent-visible `clone`/`fork` return value, if any.
///
/// This is intended to be called from the `CLONE_SYSCALL` rewind replay path,
/// after `catch_rewind` returns a positive `rewind_res`. A positive rewind
/// result means we are replaying the parent side of `fork`, where the default
/// return value would be the real child cage id.
///
/// If a pending visible value exists, this function returns it and clears the
/// slot, so the override applies to exactly one logical fork. If no pending
/// value exists, the caller should fall back to the original `rewind_res`.
///
/// Child-side fork replay should not use this override: the child must still
/// observe `fork()` returning 0.
pub fn take_pending_clone_visible_retval<
    T: LindHost<T, U> + Clone + Send + 'static + std::marker::Sync,
    U: Clone + Send + 'static + std::marker::Sync,
>(
    caller: &mut Caller<'_, T>,
) -> Option<i32> {
    let ctx = caller.data_mut().get_ctx_mut();

    let mut slot = ctx.pending_clone_visible_retval.lock().unwrap();
    let ret = slot.take();

    ret
}
