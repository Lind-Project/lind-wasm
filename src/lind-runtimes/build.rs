//! Configures optional LFI static linking and compiles the C ABI test probe.
//!
//! The feature requires matching library and header directories; default
//! builds do not need an LFI installation.

#[cfg(feature = "lfi")]
fn build_lfi() {
    use std::{env, path::PathBuf};

    for variable in ["LFI_LIB_DIR", "LFI_INCLUDE_DIR", "LFI_CORE_INCLUDE_DIR"] {
        println!("cargo:rerun-if-env-changed={variable}");
    }
    assert!(
        env::var("CARGO_CFG_TARGET_OS").unwrap() == "linux"
            && env::var("CARGO_CFG_TARGET_ARCH").unwrap() == "x86_64",
        "the lfi feature currently supports Linux x86-64 only"
    );
    let directory =
        |variable: &str| {
            PathBuf::from(env::var_os(variable).unwrap_or_else(|| {
                panic!("{variable} must be set when the lfi feature is enabled")
            }))
        };
    let library = directory("LFI_LIB_DIR");
    let include = directory("LFI_INCLUDE_DIR");
    let core_include = directory("LFI_CORE_INCLUDE_DIR");
    for file in [
        library.join("liblfi-linux.a"),
        include.join("lfi_linux.h"),
        core_include.join("lfi_core.h"),
        core_include.join("lfi_arch.h"),
    ] {
        assert!(
            file.is_file(),
            "required LFI file missing: {}",
            file.display()
        );
        println!("cargo:rerun-if-changed={}", file.display());
    }

    let probe = "src/lind_lfi/abi_probe.c";
    let invoke = "src/lind_lfi/invoke.c";
    println!("cargo:rerun-if-changed={probe}");
    println!("cargo:rerun-if-changed={invoke}");
    cc::Build::new()
        .file(probe)
        .file(invoke)
        .include(include)
        .include(core_include)
        .define("_FILE_OFFSET_BITS", "64")
        .flag_if_supported("-std=c11")
        .compile("lind_lfi_probe");

    println!("cargo:rustc-link-search=native={}", library.display());
    println!("cargo:rustc-link-lib=static=lfi-linux");
    println!("cargo:rustc-link-lib=stdc++");
    println!("cargo:rustc-link-lib=pthread");
}

fn main() {
    #[cfg(feature = "lfi")]
    build_lfi();
}
