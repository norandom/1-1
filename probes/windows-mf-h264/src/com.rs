//! Process-wide COM and Media Foundation start, owned handles and names
//! for the HRESULTs the probe meets.

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::MediaFoundation::{
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_E_TRANSFORM_TYPE_NOT_SET, MF_E_UNSUPPORTED_D3D_TYPE, MF_VERSION, MFSTARTUP_FULL, MFStartup,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::HRESULT;

/// COM in the multithreaded apartment and Media Foundation, once per process.
pub fn start() -> Result<()> {
    // SAFETY: called once on the main thread before any COM object exists;
    // Media Foundation wants the multithreaded apartment.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .context("CoInitializeEx")?;
    // SAFETY: COM is initialised on this thread; MF_VERSION is the SDK
    // version the bindings were generated for.
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.context("MFStartup")?;
    Ok(())
}

/// An NT handle closed on drop.
#[derive(Debug)]
pub struct OwnedHandle(pub HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: the handle was returned to this wrapper by a create
            // call and is closed exactly once, here.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// The symbolic name of an HRESULT the probe expects, else its hex value
/// and the system's message.
pub fn hr_name(code: HRESULT) -> String {
    let known = [
        (
            MF_E_TRANSFORM_NEED_MORE_INPUT,
            "MF_E_TRANSFORM_NEED_MORE_INPUT",
        ),
        (MF_E_TRANSFORM_STREAM_CHANGE, "MF_E_TRANSFORM_STREAM_CHANGE"),
        (MF_E_NOTACCEPTING, "MF_E_NOTACCEPTING"),
        (MF_E_TRANSFORM_TYPE_NOT_SET, "MF_E_TRANSFORM_TYPE_NOT_SET"),
        (MF_E_UNSUPPORTED_D3D_TYPE, "MF_E_UNSUPPORTED_D3D_TYPE"),
        (windows::Win32::Foundation::E_NOINTERFACE, "E_NOINTERFACE"),
        (windows::Win32::Foundation::E_INVALIDARG, "E_INVALIDARG"),
        (windows::Win32::Foundation::E_NOTIMPL, "E_NOTIMPL"),
        (windows::Win32::Foundation::E_FAIL, "E_FAIL"),
        (windows::Win32::Foundation::E_OUTOFMEMORY, "E_OUTOFMEMORY"),
        (
            windows::Win32::Graphics::Dxgi::DXGI_ERROR_UNSUPPORTED,
            "DXGI_ERROR_UNSUPPORTED",
        ),
    ];
    match known.iter().find(|(value, _)| *value == code) {
        Some((_, name)) => format!("{name} ({:#010x})", code.0),
        None => format!("{:#010x} ({})", code.0, code.message()),
    }
}

/// `hr_name` of an error's code.
pub fn error_name(error: &windows::core::Error) -> String {
    hr_name(error.code())
}
