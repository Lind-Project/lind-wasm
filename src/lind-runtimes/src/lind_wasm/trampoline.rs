use super::host::submit_grate_request;
use super::lind_if::WasmRuntime;
use lind_if::{CageId, HandlerReturn, LindError, LindHandlerCall, LindResult, LindRuntime};
use sysdefs::constants::Errno;
use threei::threei_const;
use wasmtime_lind_3i::*;

/// The callback function registered with 3i uses a unified Wasm entry
/// function as the single re-entry point into the Wasm executable.
///
/// This function receives an address inside grate that identifies the target handler.
/// When invoked, the callback submits the request to lower layer, passing this address
/// as an argument. The entry function then dispatches control to the corresponding
/// per-syscall implementation based on the address provided by `register_handler`.
pub extern "C" fn grate_callback_trampoline(
    in_grate_fn_ptr_u64: u64,
    cageid: u64,
    arg1: u64,
    arg1cageid: u64,
    arg2: u64,
    arg2cageid: u64,
    arg3: u64,
    arg3cageid: u64,
    arg4: u64,
    arg4cageid: u64,
    arg5: u64,
    arg5cageid: u64,
    arg6: u64,
    arg6cageid: u64,
) -> i64 {
    let call = LindHandlerCall::from_3i(in_grate_fn_ptr_u64, [
        (arg1, arg1cageid),
        (arg2, arg2cageid),
        (arg3, arg3cageid),
        (arg4, arg4cageid),
        (arg5, arg5cageid),
        (arg6, arg6cageid),
    ]);
    WasmRuntime::new().run_handler(cageid, &call).unwrap_or(threei_const::GRATE_ERR)
}

pub(super) fn run_handler(cageid: CageId, call: &LindHandlerCall) -> LindResult<HandlerReturn> {
    let [a, b, c, d, e, f] = call.args;
    let req = GrateRequest {
        handler_addr: call.handler,
        cageid,
        arg1: a.value,
        arg1cageid: a.owner_cage_id,
        arg2: b.value,
        arg2cageid: b.owner_cage_id,
        arg3: c.value,
        arg3cageid: c.owner_cage_id,
        arg4: d.value,
        arg4cageid: d.owner_cage_id,
        arg5: e.value,
        arg5cageid: e.owner_cage_id,
        arg6: f.value,
        arg6cageid: f.owner_cage_id,
    };

    submit_grate_request(cageid, req).map_err(|error| {
        eprintln!("[lind-wasm] grate call in cage {cageid} failed: {error:#}");
        LindError::Other(Errno::EIO)
    })
}
