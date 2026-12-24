use super::host::DylinkMetadata;
use super::host::{
    cleanup_grate_handler, init_grate_pool, register_grate_handler_for_cage,
    unregister_grate_handler,
};
use super::{WasmConfig, host::HostCtx, trampoline::*};
use anyhow::{Context, Result, anyhow, bail};
use cage::signal::{lind_signal_init, signal_may_trigger};
use cfg_if::cfg_if;
use lind_if::{CageId, Errno, LindArgVec, LindError, LindInitArgs, LindInitRuntimeArgs, LindResult};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::{Arc, OnceLock};
use std::{ffi::c_void, sync::Mutex};
use sysdefs::constants::lind_platform_const::unmark_grate_handler_registered;
use sysdefs::constants::{DEFAULT_STACKSIZE, DylinkErrorCode, GUARD_SIZE, TABLE_START_INDEX};
use sysdefs::lind_debug_panic;
use sysdefs::lind_log;
use threei::threei_const;
use wasmtime::{
    AsContext, AsContextMut, Cache, Engine, Func, Instance, InstantiateType, Linker, Module,
    Precompiled, SharedMemory, Store, Val, ValType, WasmBacktraceDetails,
};
use wasmtime_lind_3i::*;
use wasmtime_lind_common::LindEnviron;
use wasmtime_lind_dylink::DynamicLoader;
use wasmtime_lind_multi_process::{LindCtx, THREAD_START_ID, attach_shared_memory, early_init_stack};
use wasmtime_lind_utils::symbol_table::SymbolMap;
use wasmtime_lind_utils::{LindCageManager, LindGOT};

static RUNTIME_CONFIG: OnceLock<LindInitRuntimeArgs> = OnceLock::new();
// Fork and exec share the initial cage's engine. Core reserves the fork child's
// memory before the runtime builds its store and linker; that memory must use
// the same engine as the parent's module and the child's store.
static RUNTIME_ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

pub(super) fn init_runtime(args: &LindInitRuntimeArgs) -> LindResult<()> {
    let mut initialized = false;
    RUNTIME_CONFIG.get_or_init(|| {
        init_wasmtime();
        initialized = true;
        args.clone()
    });
    if initialized {
        Ok(())
    } else {
        Err(LindError::Other(Errno::EBUSY))
    }
}

struct InitialWasmFailureCleanup {
    cage_id: CageId,
    manager: Arc<LindCageManager>,
    armed: bool,
}

impl Drop for InitialWasmFailureCleanup {
    fn drop(&mut self) {
        if self.armed {
            if std::thread::panicking() {
                eprintln!("[lind-wasm] initial cage {} worker panicked", self.cage_id);
            }
            if wasmtime_lind_multi_process::crashed_thread_exit(
                self.cage_id,
                THREAD_START_ID as u64,
            ) {
                self.manager.cage_exited(sysdefs::constants::EX_SOFTWARE);
            }
        }
    }
}

fn initial_strings(vector: &LindArgVec) -> LindResult<Vec<String>> {
    let LindArgVec::Host(values) = vector else {
        return Err(LindError::Other(Errno::EINVAL));
    };
    values
        .iter()
        .map(|value| {
            if value.contains(&0) {
                return Err(LindError::Other(Errno::EINVAL));
            }
            String::from_utf8(value.clone()).map_err(|_| LindError::Other(Errno::EINVAL))
        })
        .collect()
}

pub(super) fn reserve_initial() -> LindResult<(Engine, SharedMemory)> {
    let options = RUNTIME_CONFIG.get().ok_or(LindError::Other(Errno::ENODEV))?;
    (|| -> Result<_> {
        let mut shared_engine = RUNTIME_ENGINE.lock().unwrap();
        let engine = match shared_engine.as_ref() {
            Some(engine) => engine.clone(),
            None => {
                let config = make_wasmtime_config(
                    options.wasmtime_backtrace,
                    options.enable_fpcast,
                    options.internal_memory_reservation,
                );
                let engine = Engine::new(&config)?;
                *shared_engine = Some(engine.clone());
                engine
            }
        };
        drop(shared_engine);
        let memory_type = wasmtime::MemoryTypeBuilder::new()
            .shared(true).min(0).max(Some(65536)).build()?;
        let memory = SharedMemory::new(&engine, memory_type)?;
        Ok((engine, memory))
    })().map_err(|error| {
        eprintln!("[lind-wasm] failed to reserve initial memory: {error:#}");
        LindError::Other(Errno::ENOMEM)
    })
}

pub(super) fn prepare_initial(
    cage_id: CageId,
    exe_path: &str,
    args: &LindInitArgs,
    engine: Engine,
    memory: SharedMemory,
) -> LindResult<(PreparedWasm, usize)> {
    let runtime = RUNTIME_CONFIG.get().ok_or(LindError::Other(Errno::ENODEV))?;
    let manager = &runtime.cage_manager;
    let options = args.options.as_ref().ok_or(LindError::Other(Errno::EINVAL))?;
    let argv = initial_strings(&args.argv)?;
    if argv.is_empty() || options.thread_stack_size == 0 {
        return Err(LindError::Other(Errno::EINVAL));
    }
    let vars = initial_strings(&args.envp)?.into_iter().map(|entry| {
        let (name, value) = entry.split_once('=').ok_or(LindError::Other(Errno::EINVAL))?;
        Ok((name.to_owned(), Some(value.to_owned())))
    }).collect::<LindResult<Vec<_>>>()?;
    let config = WasmConfig {
        wasmtime_backtrace: runtime.wasmtime_backtrace,
        enable_fpcast: runtime.enable_fpcast,
        lind_internal_memory_reservation: runtime.internal_memory_reservation,
        wasm_bytes: options.executable_bytes.clone(),
        args: argv,
        vars,
        preloads: options.preloads.clone(),
        thread_stack_size: options.thread_stack_size,
    };
    let stack_size = config.thread_stack_size;
    (|| -> Result<_> {
        let module = match config.wasm_bytes.as_ref() {
            Some(bytes) => read_wasm_or_cwasm_bytes(&engine, bytes, exe_path)?,
            None => read_wasm_or_cwasm(&engine, Path::new(exe_path))?,
        };
        prepare_with_lind(config, manager.clone(), engine, module, cage_id, Some(memory), true)
    })().map(|prepared| (prepared, stack_size)).map_err(|error| {
        eprintln!("[lind-wasm] failed to prepare initial image: {error:#}");
        LindError::Other(Errno::ENOEXEC)
    })
}

pub(super) fn run_initial(prepared: PreparedWasm, cage_id: CageId) {
    let mut cleanup = InitialWasmFailureCleanup {
        cage_id,
        manager: RUNTIME_CONFIG.get().expect("Wasm runtime not initialized").cage_manager.clone(),
        armed: true,
    };
    match run_prepared_wasm(prepared) {
        Ok(_) => cleanup.armed = false,
        Err(error) => eprintln!("[lind-wasm] initial cage execution failed: {error:#}"),
    }
    if wasmtime_lind_multi_process::exec_handed_off() {
        cleanup.armed = false;
    }
}

// ── Wasmtime initialization and execution ────────────────────────────────────

/// Initializes the Wasmtime runtime environment for Lind.
///
/// This function performs one-time initialization that is shared across all cages:
///
/// 1. Registers the Wasmtime grate trampoline with 3i for syscall re-entry
/// 2. Initializes the VMContext pool for runtime re-entry
///
/// This initialization is performed once at boot time. Subsequent fork() operations
/// inherit the handler table from RawPOSIX, and exec() operations reuse the existing
/// runtime infrastructure.
fn init_wasmtime() {
    let grate_cleanup_funcptr = cleanup_grate_handler as *const () as usize as u64;
    // Initialize trampoline entry function pointer for wasmtime runtime.
    // This is for grate calls to re-enter wasmtime runtime.
    threei::register_trampoline(
        threei_const::RUNTIME_TYPE_WASMTIME,
        grate_callback_trampoline,
        grate_cleanup_funcptr,
    );

    // initialize the vmctx pool for exit/exec/clone reentry into wasmtime runtime
    init_vmctx_pool();
}

/// Executes a Wasm program *within an existing Lind runtime* as part of an `exec()` path.
///
/// This function is not used for the initial launch. Instead, it is invoked only when
/// the guest issues `exec`, at which point the runtime must load a new Wasm module
/// (or the same module with different args/env) into a target cage while keeping the
/// global Lind/RawPOSIX runtime alive.
///
/// This function does not call `rawposix_start`, create the initial cage manager,
/// or register 3i handlers. The handler table is
/// already present: forked processes inherit it via RawPOSIX table cloning, and exec
/// does not require mutating it. The goal here is to perform the minimal work needed
/// to re-create a Wasmtime engine/store, attach host APIs, instantiate the module
/// inside the provided `cageid`, and transfer control to the new guest entrypoint.
///
/// `reuse_memory` carries the linear memory the target cage already owns. On the exec
/// path it is `Some`, so the new image is instantiated on the cage's existing 4 GiB
/// reservation instead of mapping a second one.
pub fn execute_with_lind(
    lind_boot: WasmConfig,
    lind_manager: Arc<LindCageManager>,
    engine: Engine,
    module: Module,
    cageid: u64,
    reuse_memory: Option<SharedMemory>,
) -> Result<Vec<Val>> {
    let image = prepare_with_lind(lind_boot, lind_manager, engine, module, cageid, reuse_memory, false)?;
    run_prepared_wasm(image)
}

pub(super) struct PreparedWasm {
    args: Vec<String>,
    store: Store<HostCtx>,
    linker: Arc<Mutex<Linker<HostCtx>>>,
    module: Module,
    modules: Vec<(String, String, Module)>,
    dylink_metadata: DylinkMetadata,
    cageid: u64,
    initial_memory_prepared: bool,
}

fn prepare_with_lind(
    lind_boot: WasmConfig,
    lind_manager: Arc<LindCageManager>,
    engine: Engine,
    module: Module,
    cageid: u64,
    reuse_memory: Option<SharedMemory>,
    initial_cage: bool,
) -> Result<PreparedWasm> {
    // Instantiation and reactor initialization may issue memory syscalls.
    threei::set_cage_runtime(cageid, threei_const::RUNTIME_TYPE_WASMTIME);

    // -- Initialize the Wasmtime execution environment --
    let args = lind_boot.args.clone();
    let host = HostCtx::default();
    let mut wstore = Store::new(&engine, host);

    // -- Attach host APIs --
    let mut linker = Arc::new(Mutex::new(Linker::new(&engine)));

    let dylink_enabled = module.dylink_meminfo().is_some();
    let mut dylink_metadata = DylinkMetadata::new(dylink_enabled);

    if dylink_metadata.dylink_enabled {
        // create Global Offset Table for dynamic loading
        dylink_metadata.got = Some(Arc::new(Mutex::new(LindGOT::new())));

        let mut linker = linker.lock().unwrap();
        // Determine the minimal table size required by the main module
        // from its table import declaration.
        let mut main_module_table_size = 0;

        for import in module.imports() {
            if let wasmtime::ExternType::Table(table) = import.ty() {
                main_module_table_size = table.minimum();
            }
        }

        // calculate the stack address for main module
        let stack_low = GUARD_SIZE as i32; // reserve first 1024 bytes for guard page
        let stack_high = stack_low + DEFAULT_STACKSIZE as i32; // 8 MB of default stack size
        let memory_base = stack_high + GUARD_SIZE as i32; // memory base starts after the stack space (plus guard)
        let table_base = TABLE_START_INDEX as i32;

        {
            lind_log!(
                DYLINK,
                "[debug] main module table size: {}",
                main_module_table_size
            );
            lind_log!(
                DYLINK,
                "main module stack pointer starts from {} to {}",
                stack_low,
                stack_high
            );
        }

        // Allocate the main module's indirect function table with
        // the minimal required size.
        let table_inner = linker
            .attach_function_table(&mut wstore, main_module_table_size as u32)
            .expect("failed to create table");
        linker
            .attach_stack_imports(&mut wstore, stack_low, stack_high)
            .expect("failed to attach stack imports");
        let _ = linker
            .attach_memory_base(&mut wstore, memory_base)
            .expect("failed to attach memory base");
        linker
            .attach_table_base(&mut wstore, table_base)
            .expect("failed to attach table base");
        linker
            .attach_asyncify(&mut wstore)
            .expect("failed to attach asyncify imports");
        let epoch = linker
            .attach_epoch(&mut wstore)
            .expect("failed to attach epoch");

        wstore.as_context_mut().set_stack_base(stack_high as u64);
        wstore.as_context_mut().set_stack_top(stack_low as u64);

        dylink_metadata.table = Some(table_inner);
        dylink_metadata.epoch_handler = Some(epoch);
    }

    // Load the preload wasm modules.
    let mut modules = Vec::new();
    modules.push((String::new(), String::new(), module.clone()));
    for (name, path) in lind_boot.preloads.iter() {
        let module = read_wasm_or_cwasm(&engine, path)?;
        modules.push((
            name.clone(),
            path.to_string_lossy().to_string(),
            module.clone(),
        ));
    }

    attach_api(
        &mut wstore,
        &mut linker,
        dylink_metadata.got.clone(),
        &modules,
        lind_manager.clone(),
        lind_boot.clone(),
        cageid as i32,
        &dylink_metadata,
        reuse_memory,
        initial_cage,
    )?;

    if initial_cage {
        if dylink_enabled {
            early_init_stack(
                cageid,
                GUARD_SIZE as i32,
                (GUARD_SIZE + DEFAULT_STACKSIZE) as i32,
            )?;
        }
        Instance::prepare_lind_initial_memory(&module, cageid, None)?;
    }

    Ok(PreparedWasm {
        args,
        store: wstore,
        linker,
        module,
        modules,
        dylink_metadata,
        cageid,
        initial_memory_prepared: initial_cage,
    })
}

fn run_prepared_wasm(image: PreparedWasm) -> Result<Vec<Val>> {
    let PreparedWasm {
        args,
        store: mut wstore,
        mut linker,
        module,
        modules,
        mut dylink_metadata,
        cageid,
        initial_memory_prepared,
    } = image;
    //FIXME: This is still a hack
    cage::get_cage(cageid)
        .ok_or_else(|| anyhow!("cage {cageid} not found before Wasm entry"))?
        .finish_initialization();

    if dylink_metadata.dylink_enabled {
        let lind_got = dylink_metadata.got.as_ref().unwrap();

        if !initial_memory_prepared {
            early_init_stack(
                cageid,
                GUARD_SIZE as i32,
                (GUARD_SIZE + DEFAULT_STACKSIZE) as i32,
            )?;
        }

        // For each module (including the main module),
        // register its GOT imports with the shared LindGOT instance.
        //
        // This installs placeholder globals for unresolved GOT entries so that
        // the library modules can be instantiated first and have their symbols
        // patched later during relocation/export processing.
        //
        // We skip the first module because it is the main module, which was
        // already processed earlier.
        for (name, _path, module) in modules.iter() {
            let mut linker = linker.lock().unwrap();

            let mut got_guard = lind_got.lock().unwrap();
            linker.define_GOT_dispatcher(&mut wstore, &module, &mut *got_guard);
        }

        // Add the module's functions to the linker.
        for (name, path, module) in modules.iter().skip(1) {
            lind_log!(DYLINK, "link module {}.{}", name, path);
            let mut lib_linker = linker.lock().unwrap();
            let mut table_inner = dylink_metadata.table.as_mut().unwrap();

            // Read dylink metadata for this preloaded (library) module.
            // This contains the module's declared table/memory requirements.
            let dylink_info = module.dylink_meminfo();
            let dylink_info = dylink_info
                .as_ref()
                .expect("library does not contain dylink.0 section");
            // Append this library's function table region to the shared table.
            // `table_start` is the starting index of the library's reserved range
            // within the global indirect function table.
            let table_start = table_inner.size(&mut wstore) as i32;

            lind_log!(
                DYLINK,
                "[debug] library table_start: {}, grow: {}",
                table_start,
                dylink_info.table_size
            );
            // Grow the shared indirect function table by the amount requested by the
            // library (as recorded in its dylink section). New slots are initialized
            // to null funcref.
            table_inner.grow(
                &mut wstore,
                dylink_info.table_size as u64,
                wasmtime::Ref::Func(None),
            );

            // Link the library instance into the main linker namespace.
            // The linker records the module under `name` and uses `table_start`
            // to relocate/interpret the library's function references into the
            // shared table. GOT entries are patched through the shared LindGOT.
            lind_log!(DYLINK, "library {} instantiate", name);
            let mut got_guard = lind_got.lock().unwrap();
            lib_linker
                .module_with_preload(
                    &mut wstore,
                    cageid,
                    &name,
                    &module,
                    &mut table_inner,
                    table_start,
                    &got_guard,
                    path.clone(),
                )
                .map_err(anyhow::Error::from)
                .context(format!("failed to process preload `{}`", name,))?;
        }

        // Resolve any remaining unknown imports to trap stubs so the library can
        // instantiate even when it has optional/unused imports.
        let mut linker_guard = linker.lock().unwrap();
        linker_guard.define_unknown_imports_as_traps(&module);

        drop(linker_guard);

        // Emit warnings for any GOT slots that remain unresolved after processing
        // preloads and defining trap stubs.
        let mut got_guard = lind_got.lock().unwrap();
        got_guard.warning_undefined();
    }

    // -- Run the module in the cage --
    let result = wasmtime_wasi::runtime::with_ambient_tokio_runtime(|| {
        load_main_module(
            &mut wstore,
            &mut linker,
            &module,
            cageid as u64,
            &args,
            dylink_metadata,
            initial_memory_prepared,
        )
        .with_context(|| format!("failed to run main module"))
    });

    // The grate worker pool `load_main_module` registered for this cage owns one
    // `Store` (and instance) per worker, all attached to this cage's linear memory.
    // The registry is a process-wide table, so as long as the entry is there the
    // cage's 4 GiB reservation stays mapped -- for every cage that ever ran a
    // program image, for the rest of the host process's lifetime. The program has
    // now finished, so drop the registry's reference; a grate call still in flight
    // holds its own `Arc` (see `submit_grate_request`) and finishes normally.
    //
    // No handler is registered on the dylink path, so a missing entry is expected.
    let _ = unregister_grate_handler(cageid);

    result
}


/// Attaches all host-side APIs and Lind runtime contexts to the linker and store.
///
/// This function constructs the host interface that the guest expects and stores
/// it inside `HostCtx`. It wires three subsystems into the Wasmtime instance:
///
/// 1. **Lind common** — syscall dispatch, debug helpers, signal hooks, and the
///    4 argv/environ functions that glibc's `_start()` needs.
/// 2. **WASI threads** — pthread-like thread creation within the guest.
/// 3. **Lind multi-process** (`LindCtx`) — fork/exec semantics.
///
/// The `cageid` parameter allows this function to be used both for the initial
/// boot (where no cage override is needed) and for exec-ed cages (where the
/// target cage is explicitly specified).
fn attach_api(
    wstore: &mut Store<HostCtx>,
    mut linker: &mut Arc<Mutex<Linker<HostCtx>>>,
    got_table: Option<Arc<Mutex<LindGOT>>>,
    modules: &Vec<(String, String, Module)>,
    lind_manager: Arc<LindCageManager>,
    lindboot_cli: WasmConfig,
    cageid: i32,
    dylink_metadata: &DylinkMetadata,
    reuse_memory: Option<SharedMemory>,
    initial_cage: bool,
) -> Result<()> {
    // Initialize argv/environ data and attach all Lind host functions
    // (syscall dispatch, debug, signals, and argv/environ) to the linker.
    wstore.data_mut().lind_environ = Some(Arc::new(LindEnviron::new(
        &lindboot_cli.args,
        &lindboot_cli.vars,
    )));

    // Build a dynamic loader closure that reads the current cage's linker and GOT
    // at dlopen call time. This ensures the correct per-cage linker is used
    // rather than a snapshot captured at cage creation.
    let dynamic_loader = {
        if dylink_metadata.dylink_enabled {
            let dynamic_loader: DynamicLoader<HostCtx> =
                Arc::new(move |caller, cageid, library_name, mode| {
                    let lind_ctx = caller.data().lind_fork_ctx.as_ref().unwrap();
                    let linker = lind_ctx.linker.clone().unwrap();
                    let got_table = lind_ctx.got_table.clone().unwrap();

                    if lind_ctx.had_threads() {
                        lind_debug_panic!("dlopen within threads is currently not supported!");
                    }

                    load_library_module(caller, linker, got_table, cageid, library_name, mode)
                });
            Some(dynamic_loader)
        } else {
            None
        }
    };

    let mut linker_guard = linker.lock().unwrap();
    let _ = wasmtime_lind_common::add_to_linker::<HostCtx, _>(
        &mut linker_guard,
        |s: &HostCtx| {
            s.lind_environ
                .as_deref()
                .expect("lind_environ must be initialized")
        },
        dynamic_loader,
    )?;

    // attach SharedMemory to the instance
    // Pass all modules so the memory is created with limits that satisfy every
    // module's import declaration (union: max of mins, min of maxes).
    let all_modules: Vec<Module> = modules.iter().map(|(_, _, m)| m.clone()).collect();
    attach_shared_memory(
        &mut *wstore,
        &mut linker_guard,
        &all_modules,
        true,
        cageid,
        reuse_memory,
        initial_cage,
    )?;

    // Define the __c_longjmp tag for wasm EH-based setjmp/longjmp.
    // libc.so (wasm_eh_setjmp.o) and user programs both import "env"."__c_longjmp";
    // the host must supply one shared tag object so throw/catch identity matches.
    #[cfg(not(feature = "asyncify-setjmp"))]
    {
        use wasmtime::{FuncType, Tag, TagType};
        let engine = wstore.engine().clone();
        let tag_type = TagType::new(FuncType::new(&engine, [ValType::I32], []));
        let tag = Tag::new(&mut *wstore, &tag_type)?;
        linker_guard.define(&*wstore, "env", "__c_longjmp", tag)?;
    }

    // attach Lind-Multi-Process-Context to the host
    let _ = wstore.data_mut().lind_fork_ctx = Some(LindCtx::new(
        modules.clone(),
        linker_guard.clone(),
        got_table,
        lind_manager.clone(),
        lindboot_cli.clone(),
        cageid,
        lindboot_cli.thread_stack_size,
        |host| host.lind_fork_ctx.as_mut().unwrap(),
        |host, is_thread| {
            if is_thread {
                host.fork_thread()
            } else {
                host.fork()
            }
        },
        |lindboot_cli, path, args, engine, module, cageid, lind_manager, envs, cage_memory| {
            let mut new_lindboot_cli = lindboot_cli.clone();
            new_lindboot_cli.args = vec![String::from(path)];
            // new_lindboot_cli.wasm_file = path.to_string();
            if let Some(envs) = envs {
                new_lindboot_cli.vars = envs.clone();
            }
            for arg in args.iter().skip(1) {
                new_lindboot_cli.args.push(String::from(arg));
            }

            execute_with_lind(
                new_lindboot_cli,
                lind_manager.clone(),
                engine,
                module,
                cageid as u64,
                cage_memory,
            )
        },
    )?);

    drop(linker_guard);

    Ok(())
}

/// This function takes a compiled module, instantiates it with the current store and linker,
/// and executes its entry point. This is the point where the Wasm "process" actually starts
/// executing.
fn load_main_module(
    mut store: &mut Store<HostCtx>,
    linker: &mut Arc<Mutex<Linker<HostCtx>>>,
    module: &Module,
    cageid: u64,
    args: &[String],
    mut dylink_metadata: DylinkMetadata,
    initial_memory_prepared: bool,
) -> Result<Vec<Val>> {
    let mut linker_guard = linker.lock().unwrap();

    // todo:
    // I don't setup `epoch_handler` since it seems not being used by our previous implementation.
    // Not sure if this is related to our thread exit problem
    let (instance, stack_arena_base, cage_instanceid) = linker_guard
        .instantiate_with_lind(
            &mut *store,
            &module,
            if initial_memory_prepared {
                InstantiateType::InstantiatePrepared(cageid)
            } else {
                InstantiateType::InstantiateFirst(cageid)
            },
        )
        .map_err(anyhow::Error::from)
        .context(format!("failed to instantiate"))?;

    // Register the main module so get_global_snapshot can find it by name.
    if let Some(name) = module.name() {
        store
            .as_context_mut()
            .register_named_instance(name.to_string(), cage_instanceid);
    }

    // If `_initialize` is present, meaning a reactor, then invoke
    // the function.
    if let Some(func) = instance.get_func(&mut *store, "_initialize") {
        func.typed::<(), ()>(&store)?.call(&mut *store, ())?;
    }

    // Look for the specific function provided or otherwise look for
    // "" or "_start" exports to run as a "main" function.
    let func = instance
        .get_func(&mut *store, "")
        .or_else(|| instance.get_func(&mut *store, "_start"));

    if !dylink_metadata.dylink_enabled {
        let stack_low = instance.get_stack_low(store.as_context_mut()).unwrap();
        let stack_pointer = instance.get_stack_pointer(store.as_context_mut()).unwrap();
        store.as_context_mut().set_stack_base(stack_pointer as u64);
        store.as_context_mut().set_stack_top(stack_low as u64);
    }

    // apply the relocations for the main module if dylink is enable
    if dylink_metadata.dylink_enabled {
        let got = dylink_metadata.got.as_mut().unwrap();
        let mut got_guard = got.lock().unwrap();
        let table = dylink_metadata.table.as_ref().unwrap();
        let memory_base = GUARD_SIZE + DEFAULT_STACKSIZE + GUARD_SIZE;
        let fpcast_enabled = linker_guard.engine().fpcast_enabled();
        instance.apply_GOT_relocs(
            &mut store,
            Some(&got_guard),
            table,
            Some(memory_base),
            fpcast_enabled,
        );

        // expose main module's exported symbol to linker
        // skip `signal_callback` since this is not supposed to by exposed by main module
        linker_guard
            .instance_dylink(&mut store, "env", instance, vec!["signal_callback"])
            .unwrap();

        // after all preloaded library are attached to the linker, update the linker in LindCtx
        // so that newly forked cage could use the Linker with necessary library loaded
        let mut ctx = store.data_mut().lind_fork_ctx.as_mut().unwrap();
        ctx.attach_linker(linker_guard.clone());
    }

    cfg_if! {
        // The disable_signals feature allows Wasmtime to run Lind binaries without inserting an epoch.
        // It sets the signal pointer to 0, so any signals will trigger a fault in RawPOSIX.
        // This is intended for debugging only and should not be used in production.
        if #[cfg(feature = "disable_signals")] {
            let epoch_handler = 0;
        } else {
            let epoch_handler = if dylink_metadata.dylink_enabled {
                dylink_metadata.epoch_handler.unwrap()
            } else {
                let lind_epoch = instance
                    .get_export(&mut *store, "epoch")
                    .and_then(|export| export.into_global())
                    .expect("Failed to find epoch global export!");

                // retrieve the handler (underlying pointer) for the epoch global
                lind_epoch.get_handler_as_u64(&mut *store) as u64
            };
        }
    }

    // initialize the signal for the main thread of the cage
    lind_signal_init(
        cageid,
        epoch_handler as *mut u64,
        THREAD_START_ID,
        true, /* this is the main thread */
    );

    // see comments at signal_may_trigger for more details
    signal_may_trigger(cageid);

    // See more details in [lind-3i/src/lib.rs]
    // 1) Get StoreOpaque & InstanceHandler to extract vmctx pointer
    let cage_storeopaque = store.inner_mut();
    let cage_instancehandler = cage_storeopaque.instance(cage_instanceid);
    let vmctx_ptr: *mut c_void = cage_instancehandler.vmctx().as_ptr().cast();

    // 2) Extract vmctx pointer and put in a Send+Sync wrapper
    let vmctx_wrapper = VmCtxWrapper {
        vmctx: NonNull::new(vmctx_ptr).ok_or_else(|| anyhow!("null vmctx"))?,
    };

    // 3) Store the vmctx wrapper in the global table for later retrieval during grate calls or other syscalls
    // This function will be called at either the first cage or exec-ed cages.
    set_vmctx_thread(cageid, THREAD_START_ID as u64, vmctx_wrapper);

    // Cheap and idempotent, so unconditional; building the actual worker
    // pool below is the expensive part and stays gated.
    init_grate_pool();

    // Grate calls only support static linking, and only modules built with
    // --compile-grate (exporting pass_fptr_to_wt) ever use a worker pool.
    // Building it eagerly for every static cage made fork very expensive
    // (fork_vmmap copies every worker's stack slot), so gate on actual need.
    // Drop any handler from the cage's previous image unconditionally -- exec
    // can transition a cage from grate-using to non-grate-using, and a stale
    // handler would otherwise keep 32 Stores tied to the replaced module and
    // linear memory alive, with grate calls dispatching into invalid state.
    unregister_grate_handler(cageid);

    if !dylink_metadata.dylink_enabled && module.get_export("pass_fptr_to_wt").is_some() {
        // 4) register grate workers for this cage
        let grate_template = GrateTemplate {
            engine: module.engine().clone(),
            module: module.clone(),
            linker: linker_guard.clone(),
        };
        let host = store.data().clone();

        register_grate_handler_for_cage(&grate_template, host, cageid)
            .with_context(|| format!("failed to register grate workers for cage {}", cageid))?;
    } else {
        unmark_grate_handler_registered(cageid as usize);
    }

    let mut linker = linker_guard.clone();
    linker.define_weak_imports_as_traps(&module);

    // must drop linker before jump into wasm
    drop(linker);
    drop(linker_guard);

    let ret = match func {
        Some(func) => invoke_func(store, func, &args),
        None => Ok(vec![]),
    };

    ret
}

/// Dynamically load and instantiate a library module into a running main module.
///
/// This function implements Lind's runtime dynamic loading path (subroutine of `dlopen`).
/// It loads the library using the same engine as the main module, reserves space in
/// the shared indirect function table, installs GOT placeholders for symbol resolution,
/// and then instantiates the library in the context of the running instance.
///
/// The library's functions are appended to the shared table, and relocations are
/// resolved relative to the current table size and shared memory base.
///
/// Returns an integer handle representing the identifier of the loaded library instance,
/// which is used by dlsym symbol lookup
fn load_library_module(
    mut main_module: &mut wasmtime::Caller<HostCtx>,
    mut linker: Linker<HostCtx>,
    mut lind_got: Arc<Mutex<LindGOT>>,
    cageid: i32,
    library_name: &str,
    dlopen_mode: i32,
) -> i32 {
    // Use the same wasmtime engine as the main module so that
    // the library shares compilation configuration and runtime state.
    let engine = main_module.engine();

    let library_path = Path::new(library_name);

    // retrieve inode of the file as the unique identifier of the library
    // TODO: should redirect to threei
    let metadata = match std::fs::metadata(library_path) {
        Ok(data) => data,
        Err(_) => return -(DylinkErrorCode::EOPEN as i32),
    };
    let inode = metadata.ino();

    if let Some(handler) = main_module.check_library_loaded(inode) {
        return handler;
    }

    // Load and compile the library module (either wasm or cwasm format).
    let lib_module = match read_wasm_or_cwasm(&engine, Path::new(library_path)) {
        Ok(module) => module,
        Err(_) => return -(DylinkErrorCode::ETYPE as i32), // library is not a valid wasm module
    };

    // Extract dylink metadata from the library.
    // This includes table and memory requirements declared by the toolchain.
    let dylink_info = match lib_module.dylink_meminfo() {
        Some(info) => info,
        None => return -(DylinkErrorCode::EDYLINKINFO as i32), // dylink section is not found
    };

    // Look up the shared indirect function table from the linker.
    // Instance::get_table only finds *exported* items; the main module imports
    // __indirect_function_table from env but does not re-export it.
    let table = linker
        .get(&mut *main_module, "env", "__indirect_function_table")
        .ok()
        .and_then(|e| {
            if let wasmtime::Extern::Table(t) = e {
                Some(t)
            } else {
                None
            }
        });

    let table_size = table
        .as_ref()
        .map_or(0, |t| t.size(main_module.as_context()) as u32);

    if dylink_info.table_size > 0 {
        match table {
            Some(t) => {
                if t.grow(
                    main_module.as_context_mut(),
                    dylink_info.table_size as u64,
                    wasmtime::Ref::Func(None),
                )
                .is_err()
                {
                    return -(DylinkErrorCode::EINTERNAL as i32);
                }
            }
            None => {
                lind_log!(
                    DYLINK,
                    "[debug] no __indirect_function_table in linker; cannot load library"
                );
                return -(DylinkErrorCode::EINTERNAL as i32);
            }
        }
    }

    // Grow the shared function table to reserve space for this library's
    // function entries, as declared in its dylink section.
    let mut got_guard = lind_got.lock().unwrap();

    // Install placeholder GOT globals for this library's imports.
    // These placeholders allow instantiation to succeed before
    // relocations are applied and symbols are fully resolved.
    linker.define_GOT_dispatcher(&mut main_module, &lib_module, &mut *got_guard);

    let mut symbol_map = SymbolMap::new(dlopen_mode, inode);

    // Instantiate the library module in the context of the running main module.
    // `table_size` is passed as the base index into the shared table so that
    // the library's function references can be relocated correctly.
    //
    // The GOT is used to patch symbol addresses/indices after instantiation.
    let ret = match linker.module_with_caller(
        &mut main_module,
        cageid as u64,
        library_name,
        &lib_module,
        table_size as i32,
        &*got_guard,
        symbol_map,
        library_name.to_string(),
    ) {
        Ok(handle) => handle as i32,
        Err(e) => {
            lind_log!(
                DYLINK,
                "failed to process library `{}`: {:?}",
                library_name,
                e
            );
            -(DylinkErrorCode::EINTERNAL as i32) // consider as internal error for now
        }
    };

    let lind_ctx = main_module.data_mut().lind_fork_ctx.as_mut().unwrap();
    lind_ctx.attach_linker(linker);
    lind_ctx.append_module(library_name.to_string(), lib_module);

    ret
}

/// AOT-compile a `.wasm` file to a `.cwasm` artifact on disk.
///
/// This only needs a Wasmtime `Engine` — no runtime, cages, or 3i. The output
/// path is the input path with the extension replaced by `.cwasm`.
pub fn precompile_module(cli: &WasmConfig) -> Result<()> {
    let wasm_path = Path::new(cli.wasm_file());
    let cwasm_path = wasm_path.with_extension("cwasm");

    let wt_config = make_wasmtime_config(
        cli.wasmtime_backtrace,
        false,
        cli.lind_internal_memory_reservation,
    );
    let engine = Engine::new(&wt_config)
        .map_err(anyhow::Error::from)
        .context("failed to create engine")?;
    let wasm_bytes = std::fs::read(wasm_path)
        .with_context(|| format!("failed to read {}", wasm_path.display()))?;
    let cwasm_bytes = engine
        .precompile_module(&wasm_bytes)
        .map_err(anyhow::Error::from)
        .with_context(|| format!("failed to precompile module {}", wasm_path.display()))?;
    std::fs::write(&cwasm_path, cwasm_bytes)
        .with_context(|| format!("failed to write {}", cwasm_path.display()))?;

    eprintln!("OK: {}", cwasm_path.display());
    Ok(())
}

/// Load a Wasm module from raw bytes, supporting both `.wasm` and precompiled `.cwasm` bytes.
pub(crate) fn read_wasm_or_cwasm_bytes(
    engine: &Engine,
    bytes: &[u8],
    source_name: &str,
) -> Result<Module> {
    match Engine::detect_precompiled(bytes) {
        Some(Precompiled::Module) => unsafe { Module::deserialize(engine, bytes) }
            .map_err(anyhow::Error::from)
            .with_context(|| format!("failed to deserialize precompiled module {source_name}")),
        Some(Precompiled::Component) => bail!(
            "failed to load {source_name}: precompiled components are not supported as Lind modules"
        ),
        None => Module::from_binary(engine, bytes)
            .map_err(anyhow::Error::from)
            .with_context(|| format!("failed to compile module {source_name}")),
    }
}

/// Load a Wasm module from disk, supporting both `.wasm` and precompiled `.cwasm` files.
///
/// The function probes the file header via `Engine::detect_precompiled_file`.
/// If the file is a precompiled module it is deserialized directly (skipping
/// compilation). Otherwise it is compiled from source via `Module::from_file`.
fn read_wasm_or_cwasm(engine: &Engine, path: &Path) -> Result<Module> {
    // `detect_precompiled_file` *expects* input to already be an ELF file. It is used to detect
    // whether this ELF matches the current host architecture.
    //
    // When passing in a .wasm file, the ELF parsing unwinds early. (`ElfFile64::parse(&read_cache)?;`)
    // We can therefore not call .context()? on this function since that would unwind and not run the Module::from_file()
    match Engine::detect_precompiled_file(path) {
        Ok(_) => match unsafe { Module::deserialize_file(engine, path) } {
            Ok(module) => Ok(module),
            // SGX enclaves refuse file-backed mmap with ENOTSUP.
            Err(e) if e.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOTSUP) => {
                let bytes = std::fs::read(path)
                    .with_context(|| format!("failed to read module {}", path.display()))?;
                read_wasm_or_cwasm_bytes(engine, &bytes, &path.display().to_string())
            }
            Err(e) => Err(anyhow::Error::from(e)).with_context(|| {
                format!(
                    "failed to deserialize precompiled module {}",
                    path.display()
                )
            }),
        },
        Err(_) => Module::from_file(engine, path)
            .map_err(anyhow::Error::from)
            .with_context(|| format!("failed to compile module {}", path.display())),
    }
}

/// This function takes a Wasm function (Func) and a list of string arguments, parses the
/// arguments into Wasm values based on expected types (ValType), and invokes the function
fn invoke_func(store: &mut Store<HostCtx>, func: Func, args: &[String]) -> Result<Vec<Val>> {
    let ty = func.ty(&store);
    if ty.params().len() > 0 {
        eprintln!(
            "warning: using `--invoke` with a function that takes arguments \
                is experimental and may break in the future"
        );
    }
    let mut args = args.iter();
    let mut values = Vec::new();
    for ty in ty.params() {
        let val_str = args
            .next()
            .ok_or_else(|| anyhow!("not enough arguments for invoke"))?;
        let val = match ty {
            ValType::I32 => Val::I32(val_str.parse()?),
            ValType::I64 => Val::I64(val_str.parse()?),
            ValType::F32 => Val::F32(val_str.parse::<f32>()?.to_bits()),
            ValType::F64 => Val::F64(val_str.parse::<f64>()?.to_bits()),
            _ => bail!("unsupported argument type {:?}", ty),
        };
        values.push(val);
    }

    // Invoke the function and then afterwards print all the results that came
    // out, if there are any.
    let mut results = vec![Val::null_func_ref(); ty.results().len()];

    // Unwind in case of an error, this allows us to pretty-print the WasmBacktrace context when option
    // is enabled.
    func.call(&mut *store, &values, &mut results)
        .map_err(anyhow::Error::from)
        .with_context(|| format!("failed to invoke command default"))?;

    Ok(results)
}

/// Generates a wasmtime config based on the whether or not the --wasmtime-backtrace flag was
/// provided to lind-boot.
fn make_wasmtime_config(
    backtrace: bool,
    enable_fpcast: bool,
    lind_internal_memory_reservation: u64,
) -> wasmtime::Config {
    let mut wt_config = wasmtime::Config::new();
    wt_config.wasm_backtrace(backtrace);
    wt_config.fpcast_enabled(enable_fpcast);
    wt_config.wasm_threads(true);
    wt_config.shared_memory(true);
    wt_config.lind_internal_memory_reservation(lind_internal_memory_reservation);
    // wasm-opt --translate-to-exnref converts clang 18's legacy EH to the standard proposal.
    // The standard EXCEPTIONS proposal is supported by Cranelift; the legacy proposal is not.
    #[cfg(not(feature = "asyncify-setjmp"))]
    wt_config.wasm_exceptions(true);

    let details = if backtrace {
        WasmBacktraceDetails::Enable
    } else {
        WasmBacktraceDetails::Disable
    };

    wt_config.wasm_backtrace_details(details);

    // Disable AVX-512 lanes so the precompiled .cwasm is portable across
    // GitHub Actions runners.  Cranelift's default is to auto-detect the
    // host CPU and bake whatever features it has into the artifact; if a
    // build runner has avx512bitalg but a runtime runner doesn't, the
    // .cwasm fails to load with "compilation setting 'has_avx512bitalg'
    // is enabled, but not available on the host".  AVX2 is universally
    // available on x86-64 GHA runners, so capping at AVX2 is safe.
    unsafe {
        for flag in [
            "has_avx512bitalg",
            "has_avx512dq",
            "has_avx512f",
            "has_avx512vbmi",
            "has_avx512vl",
        ] {
            wt_config.cranelift_flag_set(flag, "false");
        }
    }

    // Enable compilation cache — compiled .wasm artifacts are stored on disk
    // so subsequent runs skip compilation. Best-effort: if config loading
    // fails (e.g. no home dir), caching is simply disabled.
    match Cache::from_file(None) {
        Ok(cache) => {
            wt_config.cache(Some(cache));
        }
        Err(e) => {
            eprintln!("[lind-boot] warning: failed to enable wasm cache: {e}");
        }
    }

    wt_config
}
