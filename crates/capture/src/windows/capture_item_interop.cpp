#include <windows.h>
#include <windows.graphics.capture.interop.h>

#include <new>

namespace {
HRESULT exception_hresult() noexcept {
    // Windows Graphics Capture on affected Windows 10 builds throws a native C++ exception
    // instead of returning an HRESULT. Do not let that exception cross into Rust, where it
    // terminates the process with "Rust cannot catch foreign exceptions" (0xC0000409).
    return HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED);
}

void clear_result(void** result) noexcept {
    if (result != nullptr) {
        *result = nullptr;
    }
}
}  // namespace

extern "C" HRESULT __stdcall cliprs_wgc_create_for_monitor(
    IGraphicsCaptureItemInterop* interop,
    HMONITOR monitor,
    REFIID riid,
    void** result) noexcept {
    if (result == nullptr || interop == nullptr) {
        return E_POINTER;
    }
    clear_result(result);

    try {
        return interop->CreateForMonitor(monitor, riid, result);
    } catch (const std::bad_alloc&) {
        clear_result(result);
        return E_OUTOFMEMORY;
    } catch (...) {
        clear_result(result);
        return exception_hresult();
    }
}

extern "C" HRESULT __stdcall cliprs_wgc_create_for_window(
    IGraphicsCaptureItemInterop* interop,
    HWND window,
    REFIID riid,
    void** result) noexcept {
    if (result == nullptr || interop == nullptr) {
        return E_POINTER;
    }
    clear_result(result);

    try {
        return interop->CreateForWindow(window, riid, result);
    } catch (const std::bad_alloc&) {
        clear_result(result);
        return E_OUTOFMEMORY;
    } catch (...) {
        clear_result(result);
        return exception_hresult();
    }
}
