// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The entry point for the underhill environment.

#![cfg(target_os = "linux")]

// Use mimalloc instead of the system malloc for performance.
// For memory profiling, DHAT allocator is needed.
#[global_allocator]
#[cfg(not(feature = "mem-profile-tracing"))]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
#[global_allocator]
#[cfg(feature = "mem-profile-tracing")]
static GLOBAL: dhat::Alloc = dhat::Alloc;

/// Gives memory that mimalloc keeps after it is freed back to the kernel.
#[cfg(not(feature = "mem-profile-tracing"))]
// UNSAFETY: Calling a mimalloc C function.
#[expect(unsafe_code)]
fn collect_mimalloc() {
    unsafe extern "C" {
        // Provided by the mimalloc library linked for the global allocator.
        fn mi_collect(force: bool);
    }
    // SAFETY: mi_collect has no preconditions and is safe to call from any
    // thread.
    unsafe { mi_collect(true) };
}

// musl's memcpy implementation is slow on x86_64, so we use memcpy crate to
// provide an optimized implementation.
//
// xtask-fmt allow-target-arch sys-crate
#[cfg(target_arch = "x86_64")]
use fast_memcpy as _;

/// Entry point into the underhill multi-binary, dispatching between various
/// entrypoints based on argv0.
pub fn underhill_main() -> anyhow::Result<()> {
    let argv0 = std::path::PathBuf::from(std::env::args_os().next().unwrap());
    match argv0.file_name().unwrap().to_str().unwrap() {
        "underhill-init" => underhill_init::main(),
        "underhill-crash" => underhill_crash::main(),
        "underhill-dump" => underhill_dump::main(),
        _ => {
            #[cfg(not(feature = "mem-profile-tracing"))]
            underhill_core::set_allocator_collect_hook(collect_mimalloc);
            underhill_core::main()
        }
    }
}
