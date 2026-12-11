pub mod lind_if;
pub mod execute;
pub mod host;
pub mod trampoline;

/// Wasm execution configuration, independent of the boot CLI parser.
#[derive(Debug, Clone)]
pub struct WasmConfig {
    pub wasmtime_backtrace: bool,
    pub enable_fpcast: bool,
    pub lind_internal_memory_reservation: u64,
    pub wasm_bytes: Option<Vec<u8>>,
    pub args: Vec<String>,
    pub vars: Vec<(String, Option<String>)>,
    pub preloads: Vec<(String, std::path::PathBuf)>,
    pub thread_stack_size: usize,
}

impl WasmConfig {
    pub fn wasm_file(&self) -> &str {
        &self.args[0]
    }
}
