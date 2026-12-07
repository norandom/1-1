//! DXGI adapters: the hardware ones in enumeration order and WARP.

use std::fmt;

use anyhow::{Context, Result};
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
    IDXGIAdapter1, IDXGIDevice, IDXGIFactory4,
};
use windows::core::Interface;

/// What the report says about an adapter.
#[derive(Clone, Debug)]
pub struct AdapterFacts {
    pub index: Option<u32>,
    pub name: String,
    pub luid: Luid,
    pub vendor: u32,
    pub device: u32,
    pub software: bool,
    pub dedicated_video_memory: usize,
    pub umd_version: Option<String>,
}

/// An adapter LUID, comparable and printable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Luid {
    pub high: i32,
    pub low: u32,
}

impl From<LUID> for Luid {
    fn from(luid: LUID) -> Self {
        Self {
            high: luid.HighPart,
            low: luid.LowPart,
        }
    }
}

impl fmt::Display for Luid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:08x}:{:08x}", self.high, self.low)
    }
}

impl fmt::Display for AdapterFacts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let index = self
            .index
            .map_or_else(|| "warp".to_owned(), |index| index.to_string());
        write!(
            f,
            "[{index}] {} (vendor {:04x}, device {:04x}, LUID {}, {} MiB dedicated{}, UMD {})",
            self.name,
            self.vendor,
            self.device,
            self.luid,
            self.dedicated_video_memory / (1024 * 1024),
            if self.software { ", software" } else { "" },
            self.umd_version.as_deref().unwrap_or("unknown"),
        )
    }
}

fn factory() -> Result<IDXGIFactory4> {
    // SAFETY: no preconditions beyond COM, which `com::start` set up.
    unsafe { CreateDXGIFactory1::<IDXGIFactory4>() }.context("CreateDXGIFactory1")
}

fn describe(adapter: &IDXGIAdapter1, index: Option<u32>) -> Result<AdapterFacts> {
    // SAFETY: `adapter` is a live adapter; GetDesc1 only fills a struct.
    let desc: DXGI_ADAPTER_DESC1 = unsafe { adapter.GetDesc1() }.context("GetDesc1")?;
    let end = desc
        .Description
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(desc.Description.len());
    // SAFETY: CheckInterfaceSupport only reads the IID and writes the
    // user-mode driver version it returns.
    let umd = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }
        .ok()
        .map(|version| {
            let version = version as u64;
            format!(
                "{}.{}.{}.{}",
                version >> 48,
                (version >> 32) & 0xffff,
                (version >> 16) & 0xffff,
                version & 0xffff
            )
        });
    Ok(AdapterFacts {
        index,
        name: String::from_utf16_lossy(&desc.Description[..end]),
        luid: desc.AdapterLuid.into(),
        vendor: desc.VendorId,
        device: desc.DeviceId,
        software: (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0,
        dedicated_video_memory: desc.DedicatedVideoMemory,
        umd_version: umd,
    })
}

/// Every adapter DXGI lists, in its order (the software one included).
pub fn adapters() -> Result<Vec<(IDXGIAdapter1, AdapterFacts)>> {
    let factory = factory()?;
    let mut found = Vec::new();
    for index in 0.. {
        // SAFETY: EnumAdapters1 returns DXGI_ERROR_NOT_FOUND past the end,
        // which ends the loop.
        match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => {
                let facts = describe(&adapter, Some(index))?;
                found.push((adapter, facts));
            }
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(error).context("EnumAdapters1"),
        }
    }
    Ok(found)
}

/// The adapter at `index` in DXGI's order.
pub fn adapter(index: u32) -> Result<(IDXGIAdapter1, AdapterFacts)> {
    adapters()?
        .into_iter()
        .find(|(_, facts)| facts.index == Some(index))
        .with_context(|| format!("no adapter {index}"))
}

/// The WARP adapter ("Microsoft Basic Render Driver").
pub fn warp() -> Result<(IDXGIAdapter1, AdapterFacts)> {
    let factory = factory()?;
    // SAFETY: no preconditions; the factory is live.
    let adapter: IDXGIAdapter1 =
        unsafe { factory.EnumWarpAdapter::<IDXGIAdapter1>() }.context("EnumWarpAdapter")?;
    let facts = describe(&adapter, None)?;
    Ok((adapter, facts))
}
