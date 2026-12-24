#![allow(dead_code)]

use cfg_if::cfg_if;

use anyhow::{Context, Result, anyhow};
use std::ffi::c_void;
use std::ptr::NonNull;
use sysdefs::constants::fs_const::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, PROT_NONE};
use sysdefs::constants::lind_platform_const::{
    LIND_MEMORY_IMPORT_MODULE, LIND_MEMORY_IMPORT_NAME, UNUSED_ARG, UNUSED_ID, UNUSED_NAME,
    fork_grate_handler_flag_for_child, is_grate_handler_registered, unset_stack_arena_base,
};
use sysdefs::constants::syscall_const::{EXEC_SYSCALL, EXIT_SYSCALL, FORK_SYSCALL};
use sysdefs::constants::fs_const::PAGESHIFT;
use sysdefs::constants::{Errno, MAX_SHEBANG_DEPTH, MMAP_SYSCALL};
use sysdefs::lind_debug_panic;
use sysdefs::lind_log;
use sysdefs::{constants::sys_const, data::sys_struct};
use threei::{threei::make_syscall, threei_const};
use wasmtime_lind_3i::*;
use wasmtime_lind_utils::{LindCageManager, LindGOT};

use std::ffi::CStr;
use std::os::raw::c_char;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use wasmtime::{
    AsContext, AsContextMut, AsyncifyState, Caller, ChildLibraryType, ClonedMemory, Engine, ExternType,
    InstanceId, InstantiateType, Linker, Module, OnCalledAction, SharedMemory, Store, StoreOpaque,
    VMContext, VMOpaqueContext, Val, ValRaw, ValType,
};

thread_local! {
    /// Set once this host thread handed its cage to another runtime
    /// (cross-runtime exec). The cage then no longer belongs to the thread's
    /// failure cleanup.
    static EXEC_HANDED_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the calling host thread handed its cage to another runtime.
pub fn exec_handed_off() -> bool {
    EXEC_HANDED_OFF.with(|handed_off| handed_off.get())
}

fn fail_fork_child(child: &Arc<cage::Cage>, manager: &LindCageManager) {
    if exec_handed_off() {
        return;
    }
    if cage::get_cage(child.cageid).is_some_and(|current| Arc::ptr_eq(&current, child)) {
        eprintln!("[lind-wasm] fork child {} exited during startup or execution", child.cageid);
        if crashed_thread_exit(child.cageid, THREAD_START_ID as u64) {
            manager.child_exited();
        }
    }
}

struct ForkChildGuard {
    child: Arc<cage::Cage>,
    manager: Arc<LindCageManager>,
}

impl Drop for ForkChildGuard {
    fn drop(&mut self) {
        fail_fork_child(&self.child, &self.manager);
    }
}

use cage::{VmmapBitWidth, alloc_cage_id};
use cage::signal::lind_signal_init;
use wasmtime_environ::MemoryIndex;

use crate::shebang::{build_shebang_argv, parse_shebang};
use crate::utils::{parse_argv, parse_env};

pub mod signal;

mod shebang;
mod utils;

pub const CAGE_START_ID: i32 = 1; // cage id starts from 1
pub const THREAD_START_ID: i32 = 1; // thread id starts from 1

const LIND_MAX_WASM_PAGES: u64 = 65_536;

const ASYNCIFY_START_UNWIND: &str = "asyncify_start_unwind";
const ASYNCIFY_STOP_UNWIND: &str = "asyncify_stop_unwind";
const ASYNCIFY_START_REWIND: &str = "asyncify_start_rewind";
const ASYNCIFY_STOP_REWIND: &str = "asyncify_stop_rewind";

// Two u32 fields: buf[0] = write/read position, buf[4] = end limit.
// Binaryen's asyncify uses 32-bit pointers regardless of host word size.
const UNWIND_METADATA_SIZE: u64 = 8;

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
    //
    // The `Option<SharedMemory>` argument is the linear memory the exec-ed image
    // should be instantiated on. `execve` replaces the program of an existing cage,
    // so the cage's current 4 GiB reservation is passed here and reused rather than
    // mapping a second one; `None` falls back to allocating a fresh reservation.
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
                Option<SharedMemory>,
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
            Option<SharedMemory>,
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

        if let Some((_, _, module)) = modules.first() {
            EXEC_ENGINE.get_or_init(|| module.engine().clone());
        }

        let tid = THREAD_START_ID;
        Ok(Self {
            linker: Some(linker),
            got_table,
            modules: modules.clone(),
            dlopen_modules: vec![],
            cageid,
            tid,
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
    pub fn fork_call(
        &self,
        mut caller: &mut Caller<'_, T>,
        child_cageid: u64,
        parent_result: i32,
        child_result: i32,
        child_memory: SharedMemory,
        copier: Arc<dyn lind_if::VmmapCopier>,
    ) -> Result<i32> {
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

        let Some((_, _, memory)) = snapshot.2.as_mut() else {
            return Err(anyhow!("forked Wasm image has no shared memory"));
        };
        if !matches!(memory, ClonedMemory::New(_)) {
            return Err(anyhow!("forked Wasm image did not request a private memory"));
        }
        let delta = LIND_MAX_WASM_PAGES.saturating_sub(child_memory.size());
        if delta > 0 {
            child_memory.grow(delta).map_err(anyhow::Error::from)
                .context("grow fork reservation")?;
        }
        let child_base = child_memory.get_memory_base();
        if unsafe { libc::mprotect(child_base as *mut c_void, 1usize << 32, libc::PROT_NONE) } != 0 {
            return Err(std::io::Error::last_os_error()).context("protect fork reservation");
        }
        *memory = ClonedMemory::Thread(child_memory);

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
        let parent_lind_manager = self.lind_manager.clone();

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
            // unwind finished and we need to stop the unwind
            let _res = asyncify_stop_unwind_func.call(&mut store, ());

            let result = copier.copy();
            drop(copier);
            if let Err(error) = result {
                eprintln!("[lind-wasm] fork mapping copy failed: {error:?}");
                let errno = match error {
                    lind_if::LindError::Other(errno) => errno,
                    lind_if::LindError::MemoryFault(_) => Errno::EFAULT,
                };
                asyncify_start_rewind_func.call(&mut store, unwind_data_start_usr as i32)?;
                store.set_asyncify_state(AsyncifyState::Rewind(-(errno as i32)));
                return Ok(OnCalledAction::InvokeAgain);
            }

            let child = cage::get_cage(child_cageid)
                .expect("forked cage disappeared during Wasm fork");
            let worker_child = Arc::clone(&child);
            let worker_manager = Arc::clone(&parent_lind_manager);
            let (ready_sender, ready_receiver) = mpsc::channel();
            parent_lind_manager.increment();

            let builder = thread::Builder::new()
                .name(format!("lind-fork-{}", child_cageid))
                .stack_size(thread_stack_size);
            let worker = builder
                .spawn(move || {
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
                    // This guard must be dropped before `store`: the signal
                    // epoch pointer may refer to memory owned by the store.
                    let _child_guard = ForkChildGuard {
                        child: worker_child,
                        manager: worker_manager,
                    };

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

                    let child = cage::get_cage(child_cageid)
                        .expect("forked cage disappeared during Wasm fork");
                    let child_memory_base =
                        child_memory_base.expect("missing reserved Wasm memory");
                    assert_eq!(
                        child.vmmap.read().host_base,
                        Some(child_memory_base as usize),
                        "Wasm fork memory does not match Core's reservation",
                    );
                    child.finish_initialization();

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

                    // Notify threei of the cage runtime type
                    threei::set_cage_runtime(child_cageid, threei_const::RUNTIME_TYPE_WASMTIME);

                    if ready_sender.send(()).is_err() {
                        eprintln!("[lind-wasm] fork parent disappeared before child startup");
                        return -1;
                    }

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
                            eprintln!("[lind-wasm] fork child has no Asyncify rewind function");
                            return -1;
                        }
                    };

                    // mark the child to rewind state
                    let _ = child_rewind_start.call(&mut store, unwind_data_start_usr as i32);

                    // set up rewind state and fork return value for child
                    store
                        .as_context_mut()
                        .set_asyncify_state(AsyncifyState::Rewind(child_result));

                    if store.is_thread() {
                        // fork inside a thread is currently not supported
                        eprintln!("[lind-wasm] fork child cannot resume as a Wasm thread");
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

                        let invoke_res = child_start_func.call(&mut store, &values, &mut results);
                        // Wasm instance crashed — perform the same cleanup
                        // as the signal-handler error path so the parent
                        // sees a proper zombie and resources are freed.
                        if let Err(err) = invoke_res {
                            lind_log!(Default, "Child Error: {:?}", err);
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
                });

            match worker {
                Ok(worker) => {
                    if ready_receiver.recv().is_err() {
                        if let Err(error) = worker.join() {
                            eprintln!("[lind-wasm] fork child startup panicked: {error:?}");
                        }
                        fail_fork_child(&child, &parent_lind_manager);
                    }
                }
                Err(error) => {
                    eprintln!("[lind-wasm] cannot start fork child {child_cageid}: {error}");
                    fail_fork_child(&child, &parent_lind_manager);
                }
            }

            // CLONE_VFORK: hold the parent until the child execs or exits
            // (no-op unless Core registered the child with `vfork_hold`).
            cage::vfork_wait(child_cageid);

            // mark the parent to rewind state
            let _ = asyncify_start_rewind_func.call(&mut store, unwind_data_start_usr as i32);

            // set up asyncify state and fork return value for parent
            store.set_asyncify_state(AsyncifyState::Rewind(parent_result));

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
    // * next_tid: the thread id allocated by Core for the new thread
    // * parent_result/child_result: the clone results of the two continuations
    pub fn pthread_create_call(
        &self,
        mut caller: &mut Caller<'_, T>,
        mut stack_addr: u32,
        stack_size: u32,
        child_tid: u64,
        next_tid: u32,
        parent_result: i32,
        child_result: i32,
    ) -> Result<i32> {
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

            let builder = thread::Builder::new()
                .name(format!("lind-thread-{}", next_tid))
                .stack_size(thread_stack_size);
            let (ready_sender, ready_receiver) = std::sync::mpsc::channel();
            builder
                .spawn(move || {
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

                    // The creator may exit as soon as clone returns. Keep it
                    // alive until Core can see this thread, or cage completion
                    // could be reported while this worker is still starting.
                    if ready_sender.send(()).is_err() {
                        lind_log!(Default, "thread creator disappeared during startup");
                        return -1;
                    }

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
                        .set_asyncify_state(AsyncifyState::Rewind(child_result));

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

            ready_receiver
                .recv()
                .map_err(|error| anyhow!("new thread failed before registration: {error}"))?;

            // mark the parent to rewind state
            let _ =
                asyncify_start_rewind_func.call(&mut store, parent_unwind_data_start_usr as i32);

            // set up asyncify state and thread return value for parent
            store.set_asyncify_state(AsyncifyState::Rewind(parent_result));

            // return InvokeAgain here would make parent re-invoke main
            return Ok(OnCalledAction::InvokeAgain);
        }));

        // set asyncify state to unwind for parent
        store.set_asyncify_state(AsyncifyState::Unwind);

        // after returning from here, unwind process should start
        return Ok(0);
    }

    // Second half of exec: replace this cage's image with `prepared`. This is
    // the point of no return: the old image is unwound and, once the unwind
    // finished, the new module runs on this host thread. Returns 0, which
    // tells RawPOSIX that the exec succeeded.
    pub fn apply_exec(
        &self,
        mut caller: &mut Caller<'_, T>,
        prepared: PreparedExec,
        commit: lind_if::ExecCommit,
    ) -> Result<i32> {
        let PreparedExec {
            path,
            argv,
            environs,
            module: exec_module,
        } = prepared;

        // detect if dynamic loading is enabled
        let dylink_enabled = self.modules.get(0).unwrap().2.dylink_meminfo().is_some();
        let engine = exec_module.engine().clone();

        // exec replaces the program image but keeps the cage, so the 4 GiB linear
        // memory this cage already owns is handed to the new image instead of
        // mapping a second reservation. It is looked up under the same fixed name
        // `attach_shared_memory` defined it under in this cage's linker.
        //
        // If the lookup fails we simply fall back to a fresh reservation, which is
        // the pre-existing behaviour, so exec keeps working either way.
        let cage_memory = self.linker.as_ref().and_then(|linker| {
            linker
                .get(
                    &mut *caller,
                    LIND_MEMORY_IMPORT_MODULE,
                    LIND_MEMORY_IMPORT_NAME,
                )
                .ok()
                .and_then(|ext| ext.into_shared_memory())
        });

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
        let _res =
            asyncify_start_unwind_func.call(&mut caller, parent_unwind_data_start_usr as i32);

        // get the asyncify_stop_unwind and asyncify_start_rewind, which will later
        // be used when the unwind process finished
        let asyncify_stop_unwind_func = caller.get_asyncify_stop_unwind().unwrap();

        let store = caller.as_context_mut().0;

        let cloned_lindboot_cli = self.lindboot_cli.clone();
        let cloned_lind_manager = self.lind_manager.clone();
        let cloned_cageid = self.cageid;

        let exec_call = self.exec_host.clone();

        store.set_on_called(Box::new(move |mut store| {
            // unwind finished and we need to stop the unwind
            let _res = asyncify_stop_unwind_func.call(&mut store, ());

            // for exec, we do not need to do rewind after unwinding is done
            store.set_asyncify_state(AsyncifyState::Normal);

            commit();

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

            let ret = exec_call(
                &cloned_lindboot_cli,
                &path,
                &argv,
                engine,
                exec_module,
                cloned_cageid,
                &cloned_lind_manager,
                &environs,
                cage_memory,
            );

            // If the exec'd module crashed (wasm trap, unreachable, etc.) rather
            // than exiting cleanly, we must still finalize the cage so the parent's
            // waitpid() unblocks.  crashed_thread_exit reports it to Core's
            // ThreadExited (Lind-IF TerminateCage + cage_finalize),
            // mirroring the fork-crash cleanup path in fork_call.
            if let Err(ref _e) = ret {
                if crashed_thread_exit(cloned_cageid as u64, THREAD_START_ID as u64) {
                    cloned_lind_manager.cage_exited(1);
                }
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
    pub fn exit_call(&self, mut caller: &mut Caller<'_, T>, code: i32) {
        // Capture values for the deferred OnCalledAction closure.
        // Every thread defers Core's ThreadExited to OnCalledAction so that
        // the epoch_handler entry stays alive until the asyncify unwind fully
        // completes.  The last thread to finish runs Lind-IF
        // TerminateCage and cage_finalize (zombie, SIGCHLD, cage removal).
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
        let _res =
            asyncify_start_unwind_func.call(&mut caller, parent_unwind_data_start_usr as i32);

        // get the asyncify_stop_unwind, which will later
        // be used when the unwind process finished
        let asyncify_stop_unwind_func = caller.get_asyncify_stop_unwind().unwrap();

        let store = caller.as_context_mut().0;

        store.set_on_called(Box::new(move |mut store| {
            // unwind finished and we need to stop the unwind
            let _res = asyncify_stop_unwind_func.call(&mut store, ());

            // Scheduling point: the thread runs no more guest code, so it is
            // retired with Core. For the last thread, Core has the runtime
            // release the cage's VMContexts (Lind-IF TerminateCage) and
            // finalizes the cage (zombie, SIGCHLD).
            if lind_if::core().thread_exited(deferred_cageid, deferred_tid as lind_if::ThreadId) {
                // Decrement the global cage count.
                deferred_lind_manager.cage_exited(code);
            }

            return Ok(OnCalledAction::Finish(vec![Val::I32(code)]));
        }));

        // set asyncify state to unwind
        store.set_asyncify_state(AsyncifyState::Unwind);
        // after returning from here, unwind process should start
    }

    /// Cross-runtime exec (Lind-IF `ReleaseExecImage`): unwinds the calling
    /// thread like `exit_call`. Once the unwind finished, the cage's
    /// VMContexts and stack arena are released and `handoff` runs in place
    /// of Core's `ThreadExited`; the host thread then returns.
    pub fn release_exec(
        &self,
        mut caller: &mut Caller<'_, T>,
        handoff: Box<dyn FnOnce(lind_if::ThreadId) -> lind_if::ExecHandoffResult + Send>,
    ) {
        let cageid = self.cageid as u64;
        let tid = self.tid as lind_if::ThreadId;
        let lind_manager = self.lind_manager.clone();
        let dylink_enabled = self.modules.get(0).unwrap().2.dylink_meminfo().is_some();
        let address = get_memory_base(&mut caller) as *mut u8;
        let parent_stack_low_usr = caller.as_context().get_stack_top();
        let parent_unwind_data_start_usr = parent_stack_low_usr;
        let parent_unwind_data_start_sys = address as u64 + parent_unwind_data_start_usr;
        let stack_pointer = caller.get_stack_pointer().unwrap();
        let asyncify_start_unwind_func = caller.get_asyncify_start_unwind().unwrap();
        // reference comments in fork_call
        unsafe {
            *(parent_unwind_data_start_sys as *mut u32) =
                (parent_unwind_data_start_usr + UNWIND_METADATA_SIZE) as u32;
            *((parent_unwind_data_start_sys + 4) as *mut u32) = stack_pointer as u32;
        }
        let _res =
            asyncify_start_unwind_func.call(&mut caller, parent_unwind_data_start_usr as i32);
        let asyncify_stop_unwind_func = caller.get_asyncify_stop_unwind().unwrap();

        // `on_called` callbacks must be `Sync`.
        let handoff = std::sync::Mutex::new(Some(handoff));
        let store = caller.as_context_mut().0;
        store.set_on_called(Box::new(move |mut store| {
            let _res = asyncify_stop_unwind_func.call(&mut store, ());
            store.set_asyncify_state(AsyncifyState::Normal);
            let handoff = handoff.lock().unwrap().take().expect("exec handoff runs once");

            // Scheduling point: the thread runs no more guest code. Release
            // the runtime state other cages and runtimes could observe before
            // the cage changes hands; the store itself (and with it the
            // linear memory) is dropped when this host thread returns.
            rm_vmctx_thread(cageid, 0);
            if !dylink_enabled && sysdefs::constants::lind_platform_const::get_stack_arena_base(cageid as usize).is_some() {
                let _ = unset_stack_arena_base(cageid as usize);
            }
            match handoff(tid) {
                lind_if::ExecHandoffResult::HandedOff => {
                    EXEC_HANDED_OFF.with(|handed_off| handed_off.set(true));
                    Ok(OnCalledAction::Finish(vec![Val::I32(0)]))
                }
                lind_if::ExecHandoffResult::Exited(code) => {
                    // Core already retired the thread and finalized the cage.
                    EXEC_HANDED_OFF.with(|handed_off| handed_off.set(true));
                    lind_manager.cage_exited(code);
                    Ok(OnCalledAction::Finish(vec![Val::I32(code)]))
                }
            }
        }));
        store.set_asyncify_state(AsyncifyState::Unwind);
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

    // return true if the lind process had thread before (Core allocates
    // thread IDs)
    pub fn had_threads(&self) -> bool {
        cage::cage_had_threads(self.cageid as u64)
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
            lind_manager: self.lind_manager.clone(),
            lindboot_cli: self.lindboot_cli.clone(),
            // Per thread: the slot carries one clone3 result across that
            // thread's own unwind/rewind, so it must not be shared.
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
            lind_manager: self.lind_manager.clone(),
            lindboot_cli: self.lindboot_cli.clone(),
            // Per thread: the slot carries one clone3 result across that
            // thread's own unwind/rewind, so it must not be shared.
            pending_clone_visible_retval: Arc::new(Mutex::new(None)),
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
    parent_result: i32,
    child_result: i32,
    child_memory: SharedMemory,
    copier: Arc<dyn lind_if::VmmapCopier>,
) -> Result<i32> {
    let host = caller.data().clone();
    let ctx = host.get_ctx();
    ctx.fork_call(caller, child_cageid, parent_result, child_result, child_memory, copier)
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
    next_tid: u32,
    parent_result: i32,
    child_result: i32,
) -> Result<i32> {
    let host = caller.data().clone();
    let ctx = host.get_ctx();
    ctx.pthread_create_call(
        caller,
        stack_addr,
        stack_size,
        child_tid,
        next_tid,
        parent_result,
        child_result,
    )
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

/// Clone (fork / pthread_create) for Lind-IF `DuplicateThread`.
///
/// Re-enters the Wasmtime instance of `parent_tid` (Core blocked it in the
/// clone syscall) and starts the fork or thread creation; both continuations
/// resume on the Asyncify rewind with `parent_result` and `child_result`.
///
/// ## fork vs pthread_create
///
/// The decision is encoded in the `CloneArgStruct.flags`:
/// - If `CLONE_VM` is **not** set： treat as **cage(process) clone** (fork-like)
///     and call `lind_fork`. The child's initial thread is `THREAD_START_ID`.
/// - If `CLONE_VM` **is** set： treat as **thread clone** (pthread_create-like)
///     and call `lind_pthread_create` with the Core-allocated `new_tid`.
///
/// ## VMContext resolution
///
/// We must re-enter the correct Wasmtime instance/thread, so we resolve the
/// appropriate `VMContext` using the parent cage and the parent tid from the active
/// per-thread VMContext table. See more details on [lind-3i/src/lib.rs].
pub fn clone_syscall<T, U>(
    clone_arg: u64,
    parent_cageid: u64,
    parent_tid: u64,
    child_cageid: u64,
    new_tid: u32,
    parent_result: i32,
    child_result: i32,
    child_memory: Option<SharedMemory>,
    copier: Option<Arc<dyn lind_if::VmmapCopier>>,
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
                let Some(child_memory) = child_memory else {
                    eprintln!("[lind-wasm] fork has no child memory reservation");
                    return -(Errno::EINVAL as i32);
                };
                let Some(copier) = copier else {
                    eprintln!("[lind-wasm] fork has no Vmmap copier");
                    return -(Errno::EINVAL as i32);
                };
                match lind_fork(&mut caller, child_cageid, parent_result, child_result, child_memory, copier) {
                    Ok(res) => res,
                    Err(error) => {
                        eprintln!("[lind-wasm] fork preparation failed: {error:#}");
                        -(Errno::EIO as i32)
                    }
                }
            } else {
                // pthread_create
                match lind_pthread_create(
                    &mut caller,
                    args.stack as u32,
                    args.stack_size as u32,
                    args.child_tid,
                    new_tid,
                    parent_result,
                    child_result,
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

/// An exec image staged by [`prepare_exec`] for [`exec_apply`].
pub struct PreparedExec {
    path: String,
    argv: Vec<String>,
    environs: Option<Vec<(String, Option<String>)>>,
    module: Module,
}

/// The engine of the running modules; exec loads new modules into it.
static EXEC_ENGINE: std::sync::OnceLock<Engine> = std::sync::OnceLock::new();

/// Fallible first half of exec, which leaves the calling image untouched.
///
/// `argv` and `envs` are host addresses of NULL-terminated arrays of host
/// string addresses. Checks that `path` exists and loads its module, following
/// shebang interpreters. Errors are positive errnos.
pub fn prepare_exec(
    path: String,
    argv: u64,
    envs: u64,
) -> std::result::Result<PreparedExec, i32> {
    let argv = parse_argv(argv).map_err(|_| Errno::EFAULT as i32)?;
    let environs = parse_env(envs).map_err(|_| Errno::EFAULT as i32)?;
    // exec depth starts from 1
    load_exec_image(path, argv, environs, 1)
}

fn load_exec_image(
    path: String,
    argv: Vec<String>,
    environs: Option<Vec<(String, Option<String>)>>,
    recursion_depth: i32,
) -> std::result::Result<PreparedExec, i32> {
    // linux limits the maximum recursion depth of shebang
    // it's typical value is 4, so let's use the same value
    if recursion_depth > MAX_SHEBANG_DEPTH {
        return Err(Errno::ELOOP as i32);
    }

    if !std::path::Path::new(&path).exists() {
        return Err(Errno::ENOENT as i32);
    }

    let Some(engine) = EXEC_ENGINE.get() else {
        return Err(Errno::ENOEXEC as i32);
    };

    // parse the wasm module before unwinding, which is hard to undo if the
    // exec file has some problems
    let exec_file_path = Path::new(&path);
    let exec_module = match Engine::detect_precompiled_file(exec_file_path) {
        Ok(_) => unsafe { Module::deserialize_file(engine, exec_file_path) },
        Err(_) => Module::from_file(engine, exec_file_path),
    };
    if let Ok(module) = exec_module {
        return Ok(PreparedExec {
            path,
            argv,
            environs,
            module,
        });
    }

    // if shebang is present, we reconstruct the argv and path and exec the
    // interpreter specified by shebang
    let shebang = match parse_shebang(exec_file_path) {
        Ok(Some(shebang)) => shebang,
        _ => return Err(Errno::ENOEXEC as i32),
    };
    let new_argv = build_shebang_argv(&shebang, &argv).map_err(|_| Errno::ENOEXEC as i32)?;
    // it's safe to unwrap here since above build_shebang_argv already checks if the interpreter path is valid
    let new_path = shebang.interpreter.to_str().unwrap().to_string();
    load_exec_image(new_path, new_argv, environs, recursion_depth + 1)
}

/// Re-enters Wasmtime through the main thread VMContext of `cageid` and
/// replaces its image with `prepared` (see [`LindCtx::apply_exec`]).
pub fn exec_apply<T, U>(cageid: u64, prepared: PreparedExec, commit: lind_if::ExecCommit) -> i32
where
    T: LindHost<T, U> + Clone + Send + Sync + 'static,
    U: Clone + Send + Sync + 'static,
{
    unsafe {
        let vmctx_wrapper: VmCtxWrapper = match get_vmctx_thread(cageid, THREAD_START_ID as u64) {
            Some(v) => v,
            None => {
                panic!("no VMContext found for cage_id {}", cageid);
            }
        };
        // Convert back to VMContext
        let opaque: *mut VMOpaqueContext = vmctx_wrapper.as_ptr() as *mut VMOpaqueContext;

        let vmctx_raw: *mut VMContext =
            unsafe { VMContext::from_opaque(NonNull::new_unchecked(opaque)).as_ptr() };

        Caller::with(vmctx_raw, |mut caller: Caller<'_, T>| {
            let host = caller.data().clone();
            let ctx = host.get_ctx();

            match ctx.apply_exec(&mut caller, prepared, commit) {
                Ok(ret) => ret,
                Err(e) => {
                    log::error!("failed to exec: {}", e);
                    -1
                }
            }
        })
    }
}

/// Terminates the calling thread `tid` of `cageid` with `exit_code`.
///
/// Re-enters Wasmtime through the thread's own VMContext and starts an
/// Asyncify unwind; once it finished, the thread completes its exit with Core
/// (see [`LindCtx::exit_call`]) and its host thread returns `exit_code`.
pub fn exit_thread<T, U>(cageid: u64, tid: u64, exit_code: i32) -> i32
where
    T: LindHost<T, U> + Clone + Send + Sync + 'static,
    U: Clone + Send + Sync + 'static,
{
    unsafe {
        let vmctx_wrapper: VmCtxWrapper = match get_vmctx_thread(cageid, tid) {
            Some(v) => v,
            None => {
                panic!("no VMContext found for cage_id {} tid {}", cageid, tid);
            }
        };

        // Convert the stored opaque pointer back into a concrete VMContext
        // so that we can safely re-enter Wasmtime execution.
        let opaque: *mut VMOpaqueContext = vmctx_wrapper.as_ptr() as *mut VMOpaqueContext;
        let vmctx_raw: *mut VMContext =
            unsafe { VMContext::from_opaque(NonNull::new_unchecked(opaque)).as_ptr() };

        Caller::with(vmctx_raw, |mut caller: Caller<'_, T>| {
            let host = caller.data().clone();
            let ctx = host.get_ctx();
            ctx.exit_call(&mut caller, exit_code);
            0
        })
    }
}

/// Releases the image of `cageid` for a cross-runtime exec on its calling
/// thread `tid` (see [`LindCtx::release_exec`]).
pub fn exec_release<T, U>(cageid: u64, tid: u64, handoff: lind_if::ExecHandoff) -> i32
where
    T: LindHost<T, U> + Clone + Send + Sync + 'static,
    U: Clone + Send + Sync + 'static,
{
    let Some(vmctx_wrapper) = get_vmctx_thread(cageid, tid) else {
        return -(Errno::ESRCH as i32);
    };
    unsafe {
        let opaque: *mut VMOpaqueContext = vmctx_wrapper.as_ptr() as *mut VMOpaqueContext;
        let vmctx_raw: *mut VMContext =
            VMContext::from_opaque(NonNull::new_unchecked(opaque)).as_ptr();
        Caller::with(vmctx_raw, |mut caller: Caller<'_, T>| {
            let host = caller.data().clone();
            let ctx = host.get_ctx();
            ctx.release_exec(&mut caller, handoff);
            0
        })
    }
}

/// Exit of a thread whose Wasm code trapped (crashed instance), as an
/// exit_group with status 1.
///
/// Marks the cage as exiting the way RawPOSIX's exit_group and the fatal
/// signal path do, stops its other threads, and retires this thread with
/// Core's `ThreadExited`, which for the last thread releases the cage through
/// Lind-IF `TerminateCage` and finalizes it.
/// Must be called once the thread runs no more guest code. Returns whether
/// this was the cage's last thread.
pub fn crashed_thread_exit(cageid: u64, tid: u64) -> bool {
    cage::cage_record_exit_status(cageid, cage::ExitStatus::Exited(1));
    if let Some(c) = cage::get_cage(cageid) {
        c.is_dead.store(true, std::sync::atomic::Ordering::Release);
    }
    threei::EXITING_TABLE.insert(cageid);
    cage::signal::epoch_kill_all(cageid, tid as i32);
    threei::handler_table::_rm_grate_from_handler(cageid);
    lind_if::core().thread_exited(cageid, tid as lind_if::ThreadId)
}

/// Releases all VMContexts registered for `cageid`. Returns whether any
/// existed.
pub fn release_cage_contexts(cageid: u64) -> bool {
    rm_vmctx_thread(cageid, 0)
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
    let host = caller.data().clone();
    let ctx = host.get_ctx();
    ctx.this_cageid()
}

// Get thread id of current caller
pub fn current_tid<T, U>(caller: &mut Caller<'_, T>) -> i32
where
    T: LindHost<T, U> + Clone + Send + Sync + 'static,
    U: Clone + Send + Sync + 'static,
{
    caller.data().get_ctx().tid as i32
}

// attach a SharedMemory to the Linker for multi-threading usage
// Warning: only set need_init to true for first cage initialization
//
// `all_modules` should include the main module plus all preload library modules.
// The shared memory is created with limits that satisfy every module's import
// declaration: min = max(all declared mins), max = min(all declared maxes).
//
// `existing_memory` is the `exec` path: `execve` replaces the program image of a
// cage that already owns a 4 GiB linear-memory reservation, so the reservation is
// reused instead of mapping a second one (the old one would otherwise stay mapped
// until the exec-ed program finishes, since the pre-exec `Store` is still alive
// further down the host call stack). When reusing, the region is re-mapped fresh
// and anonymous so the new image starts from zeroed pages, exactly like a newly
// mmap-ed reservation would.
//
// Note that reusing the reservation means the pre-exec image's memory really is
// gone once exec succeeds, so a sibling thread that outlives exec would keep
// running against a linear memory whose contents have been discarded. POSIX
// requires exec to terminate every other thread in the cage first; rawposix's
// `exec_syscall` documents that as its job but does not do it yet, so multi-
// threaded exec is not safe on this path. No lind application exercises it today
// (exec is only reached from a cage's main thread) -- tracked separately.
pub fn attach_shared_memory<
    T: LindHost<T, U> + Clone + Send + Sync + 'static,
    U: Clone + Send + Sync + 'static,
>(
    store: impl AsContext<Data = T>,
    mut linker: &mut Linker<T>,
    all_modules: &[Module],
    need_init: bool,
    cageid: i32,
    existing_memory: Option<SharedMemory>,
    initial_cage: bool,
) -> Result<()> {
    // The main module is only needed for its engine; the import name the memory is
    // registered under is fixed (see LIND_MEMORY_IMPORT_MODULE / _NAME).
    let main_module = all_modules
        .first()
        .ok_or_else(|| anyhow!("no modules provided"))?;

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

    let reused = existing_memory.is_some();
    let mem = match existing_memory {
        // exec: keep the cage's current reservation instead of mapping a new one.
        Some(mem) => mem,
        None => {
            let mem_type = wasmtime::MemoryTypeBuilder::new()
                .shared(true)
                .min(combined_min)
                .max(Some(LIND_MAX_WASM_PAGES))
                .build()
                .map_err(anyhow::Error::from)?;

            SharedMemory::new(main_module.engine(), mem_type)?
        }
    };

    // Grow to the full 4 GiB so that every wasm address in [0, 4GiB) passes
    // the current_length bounds check.  The physical pages are already reserved
    // by MmapMemory; this just makes them PROT_READ|PROT_WRITE and updates
    // current_length atomically.
    //
    // A reused memory was already grown to LIND_MAX_WASM_PAGES by the cage's previous
    // image, so `mem.size()` (not `combined_min`) decides what is still missing.
    let delta = LIND_MAX_WASM_PAGES.saturating_sub(mem.size());
    if delta > 0 {
        mem.grow(delta)
            .map_err(anyhow::Error::from)
            .context("failed to grow shared memory to 4 GiB")?;
    }

    if need_init {
        let memory_base = mem.get_memory_base();

        // lind-wasm: reset the entire 4 GiB wasm linear memory to PROT_NONE
        // before handing it to rawposix. rawposix vmmap is solely responsible
        // for promoting pages to PROT_READ|PROT_WRITE as the guest accesses
        // them. early_init_stack (dylink) and the make_syscall in
        // new_started_impl_with_lind re-establish the required initial regions
        // before any wasm code runs.
        if reused && !initial_cage {
            // A reused reservation still carries the previous image's mappings,
            // and `mprotect` alone would only change their permissions: the old
            // pages stay, so the new image would see stale bytes wherever nothing
            // writes over them -- .bss above all, which is never written and is
            // simply assumed to be zero.
            //
            // Nor is MADV_DONTNEED enough. The region is not uniformly private and
            // anonymous: rawposix maps files into it with MAP_FIXED (`mmap_inner`)
            // and attaches SysV shm with MAP_SHARED|MAP_FIXED (`cage::shmat`).
            // MADV_DONTNEED only zero-fills on the private anonymous parts; over a
            // file-backed or shared range it just drops the cached pages and the
            // contents come straight back on the next access, with the old VMA type
            // still in place.
            //
            // So re-establish a fresh anonymous mapping over the whole region, the
            // same way rawposix's own `munmap` releases a range. This replaces any
            // leftover file/shm mapping, discards every page (the next touch faults
            // in a zero page), and returns the old program's RSS -- while keeping
            // the address range reserved, since MAP_FIXED lands inside the
            // reservation Wasmtime's `MmapMemory` already owns.
            let mapped = unsafe {
                libc::mmap(
                    memory_base as *mut libc::c_void,
                    1usize << 32,
                    PROT_NONE,
                    (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED) as i32,
                    -1,
                    0,
                )
            };
            if mapped != memory_base as *mut libc::c_void {
                return Err(anyhow!(
                    "failed to reset linear memory of cage {} for exec: mmap returned {:p}, expected {:p}",
                    cageid,
                    mapped,
                    memory_base as *mut libc::c_void,
                ));
            }
        } else {
            if unsafe {
                libc::mprotect(memory_base as *mut libc::c_void, 1usize << 32, PROT_NONE)
            } != 0 {
                return Err(anyhow!(
                    "failed to protect linear memory of cage {}: {}",
                    cageid,
                    std::io::Error::last_os_error(),
                ));
            }
        }

        if !initial_cage {
            cage::init_vmmap(
                cageid as u64,
                memory_base as usize,
                0,
                None,
                VmmapBitWidth::Vmmap32Bit,
            );
        }
    }
    linker.define(
        &store,
        LIND_MEMORY_IMPORT_MODULE,
        LIND_MEMORY_IMPORT_NAME,
        mem.clone(),
    )?;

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
/// survives `HostCtx`/`LindCtx` cloning across fork setup. Each forked
/// process and thread gets its own slot (see `fork_process`/`fork_thread`);
/// a shared slot let a thread's clone3 result leak into another cage's
/// fork return.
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

/// Consumes the pending parent-visible `clone3`/`fork` return value, if any.
///
/// This is intended to be called from the `CLONE3_SYSCALL` rewind replay path,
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
