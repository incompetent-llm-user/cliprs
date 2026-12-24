fn main() {
    println!("cargo:rerun-if-changed=src/macos_sck.m");
    println!("cargo:rerun-if-changed=src/windows/capture_item_interop.cpp");
    println!("cargo::rustc-check-cfg=cfg(cliprs_wgc_exception_guard)");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let host = std::env::var("HOST").unwrap_or_default();

    match target_os.as_str() {
        "macos" => {
            // Build scripts compile for the host, so `cc` must be available on every platform;
            // this target-OS check keeps the Objective-C bridge macOS-only.
            cc::Build::new()
                .file("src/macos_sck.m")
                .flag("-fobjc-arc")
                .flag("-Wall")
                .flag("-Wextra")
                .compile("cliprs_macos_capture_sck");

            println!("cargo:rustc-link-lib=framework=ScreenCaptureKit");
            println!("cargo:rustc-link-lib=framework=CoreMedia");
            println!("cargo:rustc-link-lib=framework=CoreVideo");
            println!("cargo:rustc-link-lib=framework=CoreGraphics");
            println!("cargo:rustc-link-lib=framework=Foundation");
            println!("cargo:rustc-link-lib=framework=AppKit");
        }
        "windows" if host.contains("windows") => {
            // Older Windows 10 builds can throw a native C++ exception from
            // IGraphicsCaptureItemInterop instead of returning an HRESULT. Rust cannot unwind
            // that foreign exception, so the process is aborted with 0xC0000409 before any
            // `Result` handling runs. Keep this tiny exception boundary in C++.
            cc::Build::new()
                .cpp(true)
                .file("src/windows/capture_item_interop.cpp")
                .flag_if_supported("/EHsc")
                .flag_if_supported("-fexceptions")
                .compile("cliprs_windows_capture_item_interop");
            println!("cargo:rustc-cfg=cliprs_wgc_exception_guard");
        }
        "windows" => {
            // Preserve the documented macOS/Linux -> Windows MSVC `cargo check` workflow. A
            // cross-built binary needs a Windows host to compile the exception guard; native
            // Windows builds (including CI and releases) always take the guarded path above.
            println!(
                "cargo:warning=Windows capture exception guard requires a Windows host; using direct interop calls for this cross-check"
            );
        }
        _ => {}
    }
}
