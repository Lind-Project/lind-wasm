//! Wasmtime unwinder.
//!
//! > **⚠️ Warning ⚠️**: this crate is an internal-only crate for the Wasmtime
//! > project and is not intended for general use. APIs are not strictly
//! > reviewed for safety and usage outside of Wasmtime may have bugs. If
//! > you're interested in using this feel free to file an issue on the
//! > Wasmtime repository to start a discussion about doing so, but otherwise
//! > be aware that your usage of this crate is not supported.

#![doc = include_str!("../README.md")]
#![no_std]

extern crate alloc;

mod stackwalk;
pub use stackwalk::*;
mod arch;
#[allow(
    unused_imports,
    reason = "`arch` is intentionally an empty module on some platforms"
)]
pub use arch::*;
mod exception_table;
pub use exception_table::*;
mod throw;
pub use throw::*;

/// lind-wasm: whether compiled code stores frame-pointer links
/// self-relative (`caller_fp - fp`, Cranelift's `lind_self_relative_fp`),
/// as position-oblivious ("fork-safe") code does. Process-wide: set once
/// when a fork-safe engine is created.
pub static LIND_SELF_RELATIVE_FP: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// lind-wasm: decode the frame-pointer link `raw` stored at `fp` in a
/// Cranelift-compiled frame into the caller's absolute frame pointer.
#[inline]
pub fn decode_fp_link(fp: usize, raw: usize) -> usize {
    if LIND_SELF_RELATIVE_FP.load(core::sync::atomic::Ordering::Relaxed) {
        fp.wrapping_add(raw)
    } else {
        raw
    }
}
