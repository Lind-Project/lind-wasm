//! Runtime implementations of the draft Lind-IF.
//!
//! Memory operations, signal notification, clone (`duplicate_cage` and
//! `duplicate_thread`), exec (`init_cage` staging, `create_thread`,
//! `apply_staging_cage`) and exit (`terminate_thread`, `terminate_cage`) are
//! active for the MPK runtime (`lind_mpk`) and the Wasm runtime built on
//! Wasmtime's multi-process support (`lind_wasm`).
//!
//! The opt-in LFI runtime (`lind_lfi`) supports static-PIE images, same-cage
//! pthread clones, cooperative thread exit, and syscall dispatch through 3i.

mod cage_table;
mod image;
#[cfg(feature = "lfi")]
pub mod lind_lfi;
pub mod lind_mpk;
pub mod lind_wasm;
mod memory;
mod signal;
mod staging;

use lind_if::{Errno, LindError, LindResult};

/// Open the process-memory snapshot descriptor before entering a chroot.
pub fn prepare_memory_snapshot() -> std::io::Result<()> {
    memory::snapshot_mem_fd().map(|_| ())
}

pub fn unsupported<T>() -> LindResult<T> {
    Err(LindError::Other(Errno::ENOSYS))
}
