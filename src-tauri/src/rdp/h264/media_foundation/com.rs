//! COM and Media Foundation for the decoder, started once per process, and
//! the failures of the system calls as values the log can show.
//!
//! The decoder lives in the process's multithreaded apartment (MTA). It is
//! made on a tokio worker and used by the session's task, which may move
//! between workers, and its surfaces are used and dropped on the render
//! thread: threads that come and go and never initialise COM themselves. So
//! no thread calls `CoInitializeEx` for the decoder, and nothing is to be
//! balanced per thread: `CoIncrementMTAUsage` keeps the MTA for the life of
//! the process, and every thread that has not initialised COM belongs to it
//! (the implicit MTA). `MFStartup` runs once, after it, and is never undone
//! either; Media Foundation counts its own start-ups. Its library is loaded
//! at run time (`mfplat`).

use std::fmt;
use std::sync::OnceLock;

use windows::Win32::System::Com::{
    APTTYPE, APTTYPE_MTA, APTTYPEQUALIFIER, CoGetApartmentType, CoIncrementMTAUsage,
};
use windows::core::HRESULT;

use super::Unavailable;
use super::mfplat::MfPlat;

/// A system call that failed: what was called and the code it returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Failure {
    step: &'static str,
    code: HRESULT,
}

impl Failure {
    pub(super) fn new(step: &'static str, code: HRESULT) -> Self {
        Self { step, code }
    }

    /// The failure of `step` that `error` reports.
    pub(super) fn of(step: &'static str, error: &windows::core::Error) -> Self {
        Self::new(step, error.code())
    }

    #[cfg(test)]
    pub(super) fn code(self) -> HRESULT {
        self.code
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The bit pattern of the HRESULT, as Windows documents its codes.
        let code = self.code.0.cast_unsigned();
        let message = self.code.message();
        let message = message.trim();
        if message.is_empty() {
            write!(f, "{} failed with {code:#010x}", self.step)
        } else {
            write!(f, "{} failed with {code:#010x} ({message})", self.step)
        }
    }
}

impl std::error::Error for Failure {}

/// Starts COM's multithreaded apartment for the process and Media
/// Foundation, once; later calls give the first call's answer.
///
/// # Errors
///
/// What failed the first time: no Media Foundation (`mfplat.dll` missing),
/// or a start-up call.
pub(super) fn start() -> Result<(), Unavailable> {
    static STARTED: OnceLock<Result<(), Unavailable>> = OnceLock::new();
    *STARTED.get_or_init(|| {
        // SAFETY: no preconditions. The cookie is deliberately never handed
        // to `CoDecrementMTAUsage`: the MTA stays for the process's life.
        let _cookie = unsafe { CoIncrementMTAUsage() }
            .map_err(|error| Unavailable::Startup(Failure::of("CoIncrementMTAUsage", &error)))?;
        // The process has an MTA now; Media Foundation starts in it and is
        // never shut down, like the MTA.
        MfPlat::get()
            .map_err(Unavailable::NoMediaFoundation)?
            .startup()
            .map_err(Unavailable::Startup)
    })
}

/// The COM apartment of the calling thread, as far as the decoder cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Apartment {
    /// The process's MTA, explicitly or implicitly: the decoder's objects can
    /// be called directly.
    Multithreaded,
    /// A single-threaded apartment (the UI thread of the app, for one), or no
    /// COM at all: the decoder is not used from here.
    Other,
}

/// The apartment of the calling thread.
pub(super) fn apartment() -> Apartment {
    let (mut kind, mut qualifier) = (APTTYPE::default(), APTTYPEQUALIFIER::default());
    // SAFETY: both out pointers are valid locals for the call.
    match unsafe { CoGetApartmentType(&raw mut kind, &raw mut qualifier) } {
        Ok(()) if kind == APTTYPE_MTA => Apartment::Multithreaded,
        Ok(()) | Err(_) => Apartment::Other,
    }
}
