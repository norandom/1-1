//! Media Foundation's platform library, `mfplat.dll`, loaded at run time.
//!
//! Every other system call of the decoder is in a DLL every Windows has
//! (COM, DXGI, D3D11). Media Foundation is not: Windows N and KN editions
//! without the Media Feature Pack, and Windows Server without its Media
//! Foundation feature, have no `mfplat.dll`. Imported statically, its
//! absence would keep the app from starting there; loaded here, it is one
//! more reason the hardware decoder is not available. The library is loaded
//! from System32 once and never unloaded, so the functions taken from it
//! stay valid for the life of the process.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Foundation::{E_POINTER, ERROR_PROC_NOT_FOUND, HMODULE};
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample, MF_VERSION, MFSTARTUP_FULL,
    MFT_REGISTER_TYPE_INFO,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{GUID, HRESULT, Interface, PCSTR, PWSTR, s, w};

use super::com::Failure;

/// An export as `GetProcAddress` gives it, before it is given its type.
type Export = unsafe extern "system" fn() -> isize;

/// `MFStartup`.
type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;
/// `MFCreateDXGIDeviceManager`.
type CreateDeviceManager = unsafe extern "system" fn(*mut u32, *mut *mut c_void) -> HRESULT;
/// `MFCreateMediaType` and `MFCreateSample`: one new object out.
type CreateObject = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
/// `MFCreateMemoryBuffer`.
type CreateMemoryBuffer = unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT;
/// `MFTGetInfo`.
type GetInfo = unsafe extern "system" fn(
    GUID,
    *mut PWSTR,
    *mut *mut MFT_REGISTER_TYPE_INFO,
    *mut u32,
    *mut *mut MFT_REGISTER_TYPE_INFO,
    *mut u32,
    *mut *mut c_void,
) -> HRESULT;

/// The functions of `mfplat.dll` the decoder calls.
#[derive(Debug)]
pub(super) struct MfPlat {
    startup: Startup,
    create_device_manager: CreateDeviceManager,
    create_media_type: CreateObject,
    create_memory_buffer: CreateMemoryBuffer,
    create_sample: CreateObject,
    get_info: GetInfo,
}

impl MfPlat {
    /// The library, loaded on first use; later calls give the first answer.
    ///
    /// # Errors
    ///
    /// `mfplat.dll` is not in System32, or lacks one of the functions.
    pub fn get() -> Result<&'static Self, Failure> {
        static LOADED: OnceLock<Result<MfPlat, Failure>> = OnceLock::new();
        LOADED
            .get_or_init(Self::load)
            .as_ref()
            .map_err(|failure| *failure)
    }

    fn load() -> Result<Self, Failure> {
        // SAFETY: loads a system DLL by name from System32 only (no search
        // of the application's or the current directory); the module is
        // never freed, so what is taken from it stays valid.
        let module =
            unsafe { LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map_err(|error| Failure::of("LoadLibraryExW(mfplat.dll)", &error))?;
        let startup = export(module, s!("MFStartup"), "MFStartup")?;
        let create_device_manager = export(
            module,
            s!("MFCreateDXGIDeviceManager"),
            "MFCreateDXGIDeviceManager",
        )?;
        let create_media_type = export(module, s!("MFCreateMediaType"), "MFCreateMediaType")?;
        let create_memory_buffer =
            export(module, s!("MFCreateMemoryBuffer"), "MFCreateMemoryBuffer")?;
        let create_sample = export(module, s!("MFCreateSample"), "MFCreateSample")?;
        let get_info = export(module, s!("MFTGetInfo"), "MFTGetInfo")?;
        // SAFETY (each transmute): a function pointer to a function pointer
        // of the same size; each export of mfplat.dll has the signature its
        // type states (mfapi.h and mftransform.h, as the `windows` crate binds
        // them for its static imports).
        unsafe {
            Ok(Self {
                startup: std::mem::transmute::<Export, Startup>(startup),
                create_device_manager: std::mem::transmute::<Export, CreateDeviceManager>(
                    create_device_manager,
                ),
                create_media_type: std::mem::transmute::<Export, CreateObject>(create_media_type),
                create_memory_buffer: std::mem::transmute::<Export, CreateMemoryBuffer>(
                    create_memory_buffer,
                ),
                create_sample: std::mem::transmute::<Export, CreateObject>(create_sample),
                get_info: std::mem::transmute::<Export, GetInfo>(get_info),
            })
        }
    }

    /// `MFStartup(MF_VERSION, MFSTARTUP_FULL)`. Media Foundation counts its
    /// start-ups; this one is never matched by `MFShutdown`.
    ///
    /// # Errors
    ///
    /// Media Foundation did not start.
    pub fn startup(&self) -> Result<(), Failure> {
        // SAFETY: the export's own signature; `MF_VERSION` is the SDK version
        // of these bindings. COM is started for the process (`com::start`).
        unsafe { (self.startup)(MF_VERSION, MFSTARTUP_FULL) }
            .ok()
            .map_err(|error| Failure::of("MFStartup", &error))
    }

    /// A DXGI device manager and its reset token.
    ///
    /// # Errors
    ///
    /// The manager was not made.
    pub fn device_manager(&self) -> Result<(IMFDXGIDeviceManager, u32), Failure> {
        let (mut token, mut raw) = (0u32, std::ptr::null_mut());
        // SAFETY: both out pointers are valid locals for the call.
        let result = unsafe { (self.create_device_manager)(&raw mut token, &raw mut raw) };
        let manager = created("MFCreateDXGIDeviceManager", result, raw)?;
        Ok((manager, token))
    }

    /// A new, empty media type.
    ///
    /// # Errors
    ///
    /// The type was not made.
    pub fn media_type(&self) -> Result<IMFMediaType, Failure> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: the out pointer is a valid local for the call.
        let result = unsafe { (self.create_media_type)(&raw mut raw) };
        created("MFCreateMediaType", result, raw)
    }

    /// A memory buffer of at least `length` bytes.
    ///
    /// # Errors
    ///
    /// The buffer was not made.
    pub fn memory_buffer(&self, length: u32) -> Result<IMFMediaBuffer, Failure> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: the out pointer is a valid local for the call.
        let result = unsafe { (self.create_memory_buffer)(length, &raw mut raw) };
        created("MFCreateMemoryBuffer", result, raw)
    }

    /// A new, empty sample.
    ///
    /// # Errors
    ///
    /// The sample was not made.
    pub fn sample(&self) -> Result<IMFSample, Failure> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: the out pointer is a valid local for the call.
        let result = unsafe { (self.create_sample)(&raw mut raw) };
        created("MFCreateSample", result, raw)
    }

    /// The name the system registers for the MFT `clsid`, if it has one.
    pub fn transform_name(&self, clsid: GUID) -> Option<String> {
        let mut name = PWSTR::null();
        // SAFETY: only the name is asked for (every other out pointer may be
        // null); the call allocates it with CoTaskMemAlloc.
        let result = unsafe {
            (self.get_info)(
                clsid,
                &raw mut name,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if result.is_err() || name.is_null() {
            return None;
        }
        // SAFETY: a NUL-terminated string the call returned, read once and
        // then freed with CoTaskMemFree, as MFTGetInfo's contract says.
        unsafe {
            let text = name.to_string().ok();
            CoTaskMemFree(Some(name.0.cast_const().cast()));
            text
        }
    }
}

/// The export `symbol` of `module`; `name` for the error.
fn export(module: HMODULE, symbol: PCSTR, name: &'static str) -> Result<Export, Failure> {
    // SAFETY: `module` is loaded and never freed; `symbol` is a
    // NUL-terminated ASCII literal.
    unsafe { GetProcAddress(module, symbol) }
        .ok_or_else(|| Failure::new(name, HRESULT::from_win32(ERROR_PROC_NOT_FOUND.0)))
}

/// The object an `MFCreate…` call made, of interface `T`.
fn created<T: Interface>(
    step: &'static str,
    result: HRESULT,
    raw: *mut c_void,
) -> Result<T, Failure> {
    result.ok().map_err(|error| Failure::of(step, &error))?;
    if raw.is_null() {
        return Err(Failure::new(step, E_POINTER));
    }
    // SAFETY: the call succeeded and wrote a new reference to an object of
    // interface `T` (the one its documentation names), which `from_raw`
    // takes over exactly once.
    Ok(unsafe { T::from_raw(raw) })
}
