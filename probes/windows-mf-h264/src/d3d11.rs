//! The D3D11 device the decoder runs on: shareable NV12 textures, the GPU
//! copy, a shared fence, queries, and downloads for comparison.

use std::ffi::c_void;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{GENERIC_ALL, HMODULE, S_FALSE, S_OK};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_FLAG, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_FEATURE_D3D11_OPTIONS4,
    D3D11_FEATURE_DATA_D3D11_OPTIONS4, D3D11_FENCE_FLAG_SHARED, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_QUERY_DATA_TIMESTAMP_DISJOINT, D3D11_QUERY_DESC,
    D3D11_QUERY_EVENT, D3D11_QUERY_TIMESTAMP, D3D11_QUERY_TIMESTAMP_DISJOINT,
    D3D11_RESOURCE_MISC_FLAG, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11Device5, ID3D11DeviceContext,
    ID3D11DeviceContext4, ID3D11Fence, ID3D11Multithread, ID3D11Query, ID3D11Texture2D,
    ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter1, IDXGIKeyedMutex,
    IDXGIResource, IDXGIResource1,
};
use windows::core::{BOOL, GUID, Interface, PCWSTR};

use crate::com::OwnedHandle;
use crate::stream::Nv12;

/// `D3D11_DECODER_PROFILE_H264_VLD_NOFGT` (DXVA2_ModeH264_E).
pub const H264_VLD_NOFGT: GUID = GUID::from_u128(0x1b81be68_a0c7_11d3_b984_00c04f2e73c5);

/// A D3D11 device and its immediate context, multithread protected as
/// Media Foundation requires.
pub struct D3d11 {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub feature_level: D3D_FEATURE_LEVEL,
}

/// Whether the device is created with `D3D11_CREATE_DEVICE_VIDEO_SUPPORT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Video {
    Support,
    Without,
}

impl D3d11 {
    pub fn create(adapter: &IDXGIAdapter1, video: Video) -> windows::core::Result<Self> {
        let mut flags: D3D11_CREATE_DEVICE_FLAG = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        if video == Video::Support {
            flags |= D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        }
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let (mut device, mut context, mut level) = (None, None, D3D_FEATURE_LEVEL::default());
        // SAFETY: the out pointers are valid; an explicit adapter needs
        // D3D_DRIVER_TYPE_UNKNOWN and no software module.
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut level),
                Some(&mut context),
            )
        }?;
        let (Some(device), Some(context)) = (device, context) else {
            return Err(windows::Win32::Foundation::E_POINTER.into());
        };
        let multithread: ID3D11Multithread = context.cast()?;
        // SAFETY: turns on the context's internal lock; no other effect.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        Ok(Self {
            device,
            context,
            feature_level: level,
        })
    }

    /// `D3D11_FEATURE_D3D11_OPTIONS4.ExtendedNV12SharedTextureSupported`.
    pub fn extended_nv12_shared(&self) -> Option<bool> {
        let mut data = D3D11_FEATURE_DATA_D3D11_OPTIONS4::default();
        // SAFETY: `data` is the struct this feature fills, with its size.
        unsafe {
            self.device.CheckFeatureSupport(
                D3D11_FEATURE_D3D11_OPTIONS4,
                (&mut data as *mut D3D11_FEATURE_DATA_D3D11_OPTIONS4).cast::<c_void>(),
                std::mem::size_of::<D3D11_FEATURE_DATA_D3D11_OPTIONS4>() as u32,
            )
        }
        .ok()?;
        Some(data.ExtendedNV12SharedTextureSupported.as_bool())
    }

    /// The decoder profiles the video device lists.
    pub fn decoder_profiles(&self) -> Result<Vec<GUID>> {
        let video: ID3D11VideoDevice = self.device.cast().context("ID3D11VideoDevice")?;
        // SAFETY: reads a count, then each index below it.
        let count = unsafe { video.GetVideoDecoderProfileCount() };
        (0..count)
            // SAFETY: `index` is below the count.
            .map(|index| unsafe { video.GetVideoDecoderProfile(index) }.context("profile"))
            .collect()
    }

    /// Whether the video device decodes `profile` to NV12.
    pub fn decodes_to_nv12(&self, profile: &GUID) -> Option<bool> {
        let video: ID3D11VideoDevice = self.device.cast().ok()?;
        // SAFETY: reads a capability.
        unsafe { video.CheckVideoDecoderFormat(profile, DXGI_FORMAT_NV12) }
            .ok()
            .map(|supported| supported.as_bool())
    }

    /// An NV12 texture with the given bind and misc flags.
    pub fn nv12_texture(
        &self,
        (width, height): (u32, u32),
        bind: D3D11_BIND_FLAG,
        misc: D3D11_RESOURCE_MISC_FLAG,
    ) -> windows::core::Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: misc.0 as u32,
        };
        self.texture(&desc)
    }

    /// An NV12 staging texture the CPU can read.
    pub fn nv12_staging(
        &self,
        (width, height): (u32, u32),
    ) -> windows::core::Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        self.texture(&desc)
    }

    fn texture(&self, desc: &D3D11_TEXTURE2D_DESC) -> windows::core::Result<ID3D11Texture2D> {
        let mut texture = None;
        // SAFETY: `desc` is a complete description; no initial data.
        unsafe { self.device.CreateTexture2D(desc, None, Some(&mut texture)) }?;
        texture.ok_or_else(|| windows::Win32::Foundation::E_POINTER.into())
    }

    /// Both planes of `width` x `height` from subresource `index` of `source`
    /// to subresource 0 of `target`, at the origin: one
    /// `CopySubresourceRegion` with a box (D3D11 has no plane subresources).
    pub fn copy_region(
        &self,
        target: &ID3D11Texture2D,
        source: &ID3D11Texture2D,
        index: u32,
        (width, height): (u32, u32),
    ) {
        let area = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: width,
            bottom: height,
            back: 1,
        };
        // SAFETY: both textures are NV12 on this device; the box lies
        // inside the source subresource and has even edges.
        unsafe {
            self.context
                .CopySubresourceRegion(target, 0, 0, 0, 0, source, index, Some(&area))
        };
    }

    /// The whole subresource `index` of `source` into subresource 0 of
    /// `target` (same size), no box.
    pub fn copy_whole(&self, target: &ID3D11Texture2D, source: &ID3D11Texture2D, index: u32) {
        // SAFETY: both textures are NV12 on this device with equal sizes.
        unsafe {
            self.context
                .CopySubresourceRegion(target, 0, 0, 0, 0, source, index, None)
        };
    }

    /// Maps an NV12 staging texture of `texture_height` rows and copies
    /// out the `width` x `height` picture at its origin.
    pub fn read_staging(
        &self,
        staging: &ID3D11Texture2D,
        (width, height): (usize, usize),
        texture_height: usize,
    ) -> Result<Nv12> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: a staging texture with CPU read access, subresource 0.
        unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .context("Map")?;
        let pitch = mapped.RowPitch as usize;
        if pitch < width {
            // SAFETY: unmaps the subresource mapped above.
            unsafe { self.context.Unmap(staging, 0) };
            bail!("row pitch {pitch} below width {width}");
        }
        // SAFETY: an NV12 mapping is `texture_height` luma rows followed by
        // `texture_height / 2` chroma rows, each `pitch` bytes; the slice
        // ends before Unmap.
        let bytes = unsafe {
            std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * texture_height * 3 / 2)
        };
        let rows = |offset: usize, count: usize| -> Vec<u8> {
            (0..count)
                .flat_map(|row| {
                    bytes[offset + row * pitch..offset + row * pitch + width]
                        .iter()
                        .copied()
                })
                .collect()
        };
        let picture = Nv12 {
            width,
            height,
            y: rows(0, height),
            uv: rows(pitch * texture_height, height / 2),
        };
        // SAFETY: unmaps the subresource mapped above; `bytes` is not used
        // after this.
        unsafe { self.context.Unmap(staging, 0) };
        Ok(picture)
    }

    /// Downloads subresource `index` of `source` (`size` its subresource
    /// size) and crops it to `visible`.
    pub fn download(
        &self,
        source: &ID3D11Texture2D,
        index: u32,
        size: (u32, u32),
        visible: (u32, u32),
    ) -> Result<Nv12> {
        let staging = self.nv12_staging(size).context("staging texture")?;
        self.copy_whole(&staging, source, index);
        self.read_staging(
            &staging,
            (visible.0 as usize, visible.1 as usize),
            size.1 as usize,
        )
    }

    /// A fence shared through an NT handle.
    pub fn shared_fence(&self) -> Result<(ID3D11Fence, OwnedHandle)> {
        let device: ID3D11Device5 = self.device.cast().context("ID3D11Device5")?;
        let mut fence: Option<ID3D11Fence> = None;
        // SAFETY: the out pointer is valid.
        unsafe { device.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence) }
            .context("CreateFence")?;
        let fence = fence.context("no fence")?;
        // SAFETY: a shared fence; the handle is owned by the wrapper.
        let handle = unsafe { fence.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null()) }
            .context("ID3D11Fence::CreateSharedHandle")?;
        Ok((fence, OwnedHandle(handle)))
    }

    /// Queues a signal of `fence` to `value` after the work recorded so far.
    pub fn signal(&self, fence: &ID3D11Fence, value: u64) -> Result<()> {
        let context: ID3D11DeviceContext4 = self.context.cast().context("ID3D11DeviceContext4")?;
        // SAFETY: a fence of this device.
        unsafe { context.Signal(fence, value) }.context("Signal")
    }

    /// Sends the queued commands to the GPU.
    pub fn flush(&self) {
        // SAFETY: no preconditions.
        unsafe { self.context.Flush() };
    }

    pub fn query(
        &self,
        kind: windows::Win32::Graphics::Direct3D11::D3D11_QUERY,
    ) -> Result<ID3D11Query> {
        let desc = D3D11_QUERY_DESC {
            Query: kind,
            MiscFlags: 0,
        };
        let mut query = None;
        // SAFETY: a complete description; the out pointer is valid.
        unsafe { self.device.CreateQuery(&desc, Some(&mut query)) }.context("CreateQuery")?;
        query.context("no query")
    }

    /// An event query ended after the work recorded so far.
    pub fn event(&self) -> Result<ID3D11Query> {
        let query = self.query(D3D11_QUERY_EVENT)?;
        // SAFETY: ends a query of this device.
        unsafe { self.context.End(&query) };
        Ok(query)
    }

    /// Spins until `query`'s data of type `T` is available. Calls GetData
    /// through the vtable because the wrapper folds S_FALSE ("not ready")
    /// into `Ok`.
    pub fn wait_data<T: Default>(&self, query: &ID3D11Query) -> Result<T> {
        let mut data = T::default();
        loop {
            // SAFETY: the context's own GetData entry with its own `this`;
            // `query` is a live query of this device and `data` has the size
            // its type returns.
            let code = unsafe {
                (Interface::vtable(&self.context).GetData)(
                    Interface::as_raw(&self.context),
                    query.as_raw(),
                    (&mut data as *mut T).cast::<c_void>(),
                    std::mem::size_of::<T>() as u32,
                    0,
                )
            };
            if code == S_OK {
                return Ok(data);
            }
            if code != S_FALSE {
                return Err(windows::core::Error::from(code)).context("GetData");
            }
            std::hint::spin_loop();
        }
    }

    /// Waits on the CPU until an event query ended now has passed.
    pub fn finish(&self) -> Result<()> {
        let query = self.event()?;
        let done: BOOL = self.wait_data(&query)?;
        if done.as_bool() {
            Ok(())
        } else {
            bail!("event query returned FALSE")
        }
    }

    /// Starts a GPU timing.
    pub fn timer(&self) -> Result<GpuTimer> {
        let timer = GpuTimer {
            disjoint: self.query(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
            start: self.query(D3D11_QUERY_TIMESTAMP)?,
            end: self.query(D3D11_QUERY_TIMESTAMP)?,
        };
        // SAFETY: queries of this device, begun and ended in order.
        unsafe {
            self.context.Begin(&timer.disjoint);
            self.context.End(&timer.start);
        }
        Ok(timer)
    }

    pub fn stop(&self, timer: &GpuTimer) {
        // SAFETY: queries of this device, begun by `timer`.
        unsafe {
            self.context.End(&timer.end);
            self.context.End(&timer.disjoint);
        }
    }

    /// Milliseconds between the timer's two stamps; `None` if disjoint.
    pub fn elapsed(&self, timer: &GpuTimer) -> Result<Option<f64>> {
        let disjoint: D3D11_QUERY_DATA_TIMESTAMP_DISJOINT = self.wait_data(&timer.disjoint)?;
        let start: u64 = self.wait_data(&timer.start)?;
        let end: u64 = self.wait_data(&timer.end)?;
        if disjoint.Disjoint.as_bool() || disjoint.Frequency == 0 {
            return Ok(None);
        }
        Ok(Some(
            end.saturating_sub(start) as f64 * 1000.0 / disjoint.Frequency as f64,
        ))
    }
}

/// Three queries around GPU work.
pub struct GpuTimer {
    disjoint: ID3D11Query,
    start: ID3D11Query,
    end: ID3D11Query,
}

/// An NT handle for a texture created with `SHARED_NTHANDLE`.
pub fn nt_handle(texture: &ID3D11Texture2D) -> windows::core::Result<OwnedHandle> {
    let resource: IDXGIResource1 = texture.cast()?;
    // SAFETY: a texture created shareable; the handle is owned by the
    // wrapper and closed once.
    let handle = unsafe {
        resource.CreateSharedHandle(
            None,
            DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
            PCWSTR::null(),
        )
    }?;
    Ok(OwnedHandle(handle))
}

/// The legacy (KMT) shared handle of a texture created with `SHARED`.
/// Not an NT handle: it must not be closed.
pub fn kmt_handle(
    texture: &ID3D11Texture2D,
) -> windows::core::Result<windows::Win32::Foundation::HANDLE> {
    let resource: IDXGIResource = texture.cast()?;
    // SAFETY: reads the shared handle of a shared texture.
    unsafe { resource.GetSharedHandle() }
}

/// Acquires or releases a keyed mutex (key 0) on the D3D11 side.
pub fn keyed_mutex(texture: &ID3D11Texture2D) -> windows::core::Result<IDXGIKeyedMutex> {
    texture.cast()
}
