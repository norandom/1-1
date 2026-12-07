//! The DXGI adapters of the machine, for tests that make the decoder on a
//! real adapter: the hardware ones and the software one (WARP).

use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1,
    IDXGIFactory4,
};

use crate::renderer::display_path::AdapterLuid;

/// An adapter's LUID and its name.
#[derive(Debug, Clone)]
pub(crate) struct Adapter {
    pub luid: AdapterLuid,
    pub name: String,
    software: bool,
}

/// Every adapter DXGI lists, in its order.
fn adapters() -> Vec<Adapter> {
    // SAFETY: no preconditions; returns a new factory.
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory4>() }) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for index in 0.. {
        // SAFETY: EnumAdapters1 answers DXGI_ERROR_NOT_FOUND past the last.
        match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => found.extend(describe(&adapter)),
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(_) => break,
        }
    }
    found
}

fn describe(adapter: &IDXGIAdapter1) -> Option<Adapter> {
    // SAFETY: a live adapter; GetDesc1 only fills the struct it returns.
    let desc = unsafe { adapter.GetDesc1() }.ok()?;
    let end = desc
        .Description
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(desc.Description.len());
    Some(Adapter {
        luid: AdapterLuid {
            low: desc.AdapterLuid.LowPart,
            high: desc.AdapterLuid.HighPart,
        },
        name: String::from_utf16_lossy(&desc.Description[..end]),
        software: desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0.cast_unsigned() != 0,
    })
}

/// The adapters that are not software ones.
pub(crate) fn hardware_adapters() -> Vec<Adapter> {
    adapters()
        .into_iter()
        .filter(|adapter| !adapter.software)
        .collect()
}

/// The software adapter, WARP ("Microsoft Basic Render Driver"), which every
/// Windows has.
pub(crate) fn software_adapter() -> Adapter {
    // SAFETY: no preconditions; returns a new factory.
    let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory1() }.expect("a DXGI factory");
    // SAFETY: the factory is live; returns a new reference.
    let warp: IDXGIAdapter1 = unsafe { factory.EnumWarpAdapter() }.expect("the WARP adapter");
    describe(&warp).expect("WARP describes itself")
}
