//! Registry of Lind-IF runtimes, keyed by `RUNTIME_TYPE_*`.
//!
//! Runtimes register themselves at boot so Core can call into them (e.g. to
//! notify a signal) without depending on their implementations.

use crate::cage::get_cage;
pub use lind_if::AbiDescriptor;
use lind_if::{CageId, LindCore, LindRuntime, ThreadId};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

static RUNTIMES: RwLock<Vec<(u64, &'static dyn LindRuntime)>> = RwLock::new(Vec::new());

/// Registers `runtime` for `runtime_type`, replacing any previous registration.
pub fn register_runtime(runtime_type: u64, runtime: &'static dyn LindRuntime) {
    let mut runtimes = RUNTIMES.write().unwrap();
    match runtimes.iter_mut().find(|(ty, _)| *ty == runtime_type) {
        Some(entry) => entry.1 = runtime,
        None => runtimes.push((runtime_type, runtime)),
    }
}

pub fn registered_runtime(runtime_type: u64) -> Option<&'static dyn LindRuntime> {
    RUNTIMES
        .read()
        .unwrap()
        .iter()
        .find(|(ty, _)| *ty == runtime_type)
        .map(|(_, runtime)| *runtime)
}

/// Returns the registered runtime currently executing `cageid`.
pub fn cage_runtime(cageid: u64) -> Option<&'static dyn LindRuntime> {
    let cage = get_cage(cageid)?;
    registered_runtime(cage.runtime_type.load(Ordering::Acquire))
}

/// Core's Lind-IF services (section 8). Boot registers [`CORE`] with
/// `lind_if::register_core`.
pub struct CageCore;

pub static CORE: CageCore = CageCore;

/// Reserve fork memory and initialize the child's address translation.
pub fn prepare_cloned_memory(
    parent_id: CageId,
    child_id: CageId,
    runtime: &dyn LindRuntime,
) -> lind_if::LindResult<()> {
    use lind_if::{Errno, LindError, LindMmapArgs};
    let parent = get_cage(parent_id).ok_or(LindError::Other(Errno::ENOENT))?;
    let child = get_cage(child_id).ok_or(LindError::Other(Errno::ENOENT))?;
    let length = runtime.reservation_size()?;
    let base = runtime.do_mmap(
        child_id,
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
    if let Err(error) = crate::initialize_cloned_vmmap(&parent, &child, base, length) {
        if let Err(cleanup) = runtime.terminate_cage(child_id) {
            eprintln!("fork reservation cleanup failed for cage {child_id}: {cleanup:?}");
        }
        return Err(error);
    }
    Ok(())
}

struct CageVmmapCopier {
    parent: Arc<crate::cage::Cage>,
    child: Arc<crate::cage::Cage>,
    runtime: &'static dyn LindRuntime,
    started: AtomicBool,
    failed: AtomicBool,
    rollback: Box<dyn Fn() + Send + Sync>,
}

impl lind_if::VmmapCopier for CageVmmapCopier {
    fn copy(&self) -> lind_if::LindResult<()> {
        if self.started.swap(true, Ordering::AcqRel) {
            return Err(lind_if::LindError::Other(lind_if::Errno::EBUSY));
        }
        let result = crate::memory::memory::copy_cloned_vmmap(&self.parent, &self.child, |args| {
            self.runtime.do_duplicate_mapping(args)
        });
        if result.is_err() {
            self.failed.store(true, Ordering::Release);
        }
        result
    }
}

impl Drop for CageVmmapCopier {
    fn drop(&mut self) {
        if self.failed.load(Ordering::Acquire) {
            (self.rollback)();
        }
    }
}

/// Create a single-use Core-owned copier for a reserved fork child.
pub fn vmmap_copier(
    parent_id: CageId,
    child_id: CageId,
    runtime: &'static dyn LindRuntime,
    rollback: Box<dyn Fn() + Send + Sync>,
) -> lind_if::LindResult<Arc<dyn lind_if::VmmapCopier>> {
    let parent = get_cage(parent_id).ok_or(lind_if::LindError::Other(lind_if::Errno::ENOENT))?;
    let child = get_cage(child_id).ok_or(lind_if::LindError::Other(lind_if::Errno::ENOENT))?;
    Ok(Arc::new(CageVmmapCopier {
        parent,
        child,
        runtime,
        started: AtomicBool::new(false),
        failed: AtomicBool::new(false),
        rollback,
    }))
}

impl LindCore for CageCore {
    /// Completes a thread exit (Lind-IF section 5, Completion and teardown).
    fn thread_exited(&self, cage_id: CageId, thread_id: ThreadId) -> bool {
        let is_last = crate::signal::lind_thread_exit(cage_id, thread_id as u64);
        if is_last {
            if let Some(cage) = get_cage(cage_id) {
                while cage.grate_inflight.load(Ordering::Acquire) > 0 {
                    std::hint::spin_loop();
                }
            }
            if let Some(runtime) = cage_runtime(cage_id) {
                // The cage is finalized regardless; a runtime that cannot
                // release its metadata leaks it.
                let _ = runtime.terminate_cage(cage_id);
            }
            crate::cage::cage_finalize(cage_id);
        }
        is_last
    }
}
