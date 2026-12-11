use crate::cli::CliOptions;
use lind_runtimes::lind_wasm::{WasmConfig, execute};

pub fn precompile_module(cli: &CliOptions) -> anyhow::Result<()> {
    execute::precompile_module(&WasmConfig::from(cli))
}
