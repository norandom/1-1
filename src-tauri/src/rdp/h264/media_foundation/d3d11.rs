//! The decoder's D3D11 device on the render adapter: shareable NV12
//! textures, the GPU copy of a picture, the shared fence, and downloads to
//! planes in main memory.
//!
//! The device is shared: the decoder records copies on the session's task,
//! and surfaces download from the render thread and the session's task. The
//! `windows` crate marks the D3D11 interfaces `Send` and `Sync` (their
//! metadata calls them agile); that is right for the device, which is
//! free-threaded, and for the immediate context only because [`Device`]
//! turns its multithread protection on before anything else uses it (D3D11
//! then serialises every call on its own lock, which Media Foundation needs
//! too). Sequences of calls are not atomic, so each one only touches
//! resources its caller holds alone: a pool texture under its lease, a
//! staging texture taken from the cache, the shared fence that only the
//! decoder signals.

use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::sync::{Arc, Mutex, PoisonError};

use windows::Win32::Foundation::{E_POINTER, E_UNEXPECTED, GENERIC_ALL, HANDLE, HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
    D3D11_FEATURE_D3D11_OPTIONS4, D3D11_FEATURE_DATA_D3D11_OPTIONS4, D3D11_FENCE_FLAG_SHARED,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11Device5,
    ID3D11DeviceContext4, ID3D11Fence, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter1,
    IDXGIFactory4, IDXGIResource1,
};
use windows::core::{Interface, PCWSTR};

use super::Unavailable;
use super::com::Failure;
use crate::renderer::display_path::AdapterLuid;
use crate::renderer::import::dx12::{SharedFence, SharedTexture};
use crate::renderer::picture::PictureSize;
use crate::renderer::yuv::{Chroma, YuvFrame, YuvMatrix};

/// Staging textures kept for downloads; more downloads at once make their
/// own.
const KEPT_STAGING: usize = 2;

/// The part of a texture that holds a picture: where it starts and its
/// visible size. NV12 copies need even edges, so a copy takes [`Self::texels`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Area {
    pub left: u32,
    pub top: u32,
    pub visible: PictureSize,
}

impl Area {
    /// The visible size rounded up to even sides: the size of a pool
    /// texture, and of every copy and download of the picture. The extra
    /// column or row holds the decoder's padding, which nothing reads.
    pub fn texels(self) -> PictureSize {
        even(self.visible)
    }
}

/// `size` with both sides rounded up to even.
pub(super) fn even(size: PictureSize) -> PictureSize {
    PictureSize {
        width: size.width.next_multiple_of(2),
        height: size.height.next_multiple_of(2),
    }
}

/// A D3D11 device on the render adapter, with video support and its
/// immediate context multithread protected, and the staging textures its
/// downloads reuse.
#[derive(Debug)]
pub(super) struct Device {
    device: ID3D11Device,
    context: ID3D11DeviceContext4,
    adapter: String,
    staging: Mutex<Vec<(PictureSize, ID3D11Texture2D)>>,
}

impl Device {
    /// The device on the DXGI adapter `luid` names.
    ///
    /// # Errors
    ///
    /// The adapter is gone, has no D3D11 video device (the software adapter:
    /// `DXGI_ERROR_UNSUPPORTED`), lists no H.264 decoder that writes NV12, or
    /// cannot share NV12 textures.
    pub fn on_adapter(luid: AdapterLuid) -> Result<Self, Unavailable> {
        // SAFETY: no preconditions; returns a new factory.
        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory1() }
            .map_err(|error| Unavailable::Setup(Failure::of("CreateDXGIFactory1", &error)))?;
        let luid = LUID {
            LowPart: luid.low,
            HighPart: luid.high,
        };
        // SAFETY: the factory is live; returns a new reference or an error.
        let adapter: IDXGIAdapter1 = unsafe { factory.EnumAdapterByLuid(luid) }
            .map_err(|error| Unavailable::AdapterGone(Failure::of("EnumAdapterByLuid", &error)))?;
        // SAFETY: the adapter is live; GetDesc1 only fills the struct it
        // returns.
        let name = unsafe { adapter.GetDesc1() }.map_or_else(
            |_| "an unnamed adapter".to_owned(),
            |desc| {
                let end = desc
                    .Description
                    .iter()
                    .position(|&unit| unit == 0)
                    .unwrap_or(desc.Description.len());
                String::from_utf16_lossy(&desc.Description[..end])
            },
        );

        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let (mut device, mut context) = (None, None);
        // SAFETY: the out pointers are valid locals; an explicit adapter
        // takes D3D_DRIVER_TYPE_UNKNOWN and no software module.
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&raw mut device),
                None,
                Some(&raw mut context),
            )
        }
        .map_err(|error| Unavailable::NoVideoDevice(Failure::of("D3D11CreateDevice", &error)))?;
        let (Some(device), Some(context)) = (device, context) else {
            return Err(Unavailable::NoVideoDevice(Failure::new(
                "D3D11CreateDevice",
                E_POINTER,
            )));
        };
        let multithread: ID3D11Multithread = context.cast().map_err(setup("ID3D11Multithread"))?;
        // SAFETY: turns on the immediate context's own lock; the previous
        // state it returns is of no interest. Nothing has used the context
        // yet.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        let context: ID3D11DeviceContext4 =
            context.cast().map_err(setup("ID3D11DeviceContext4"))?;
        if !decodes_h264_to_nv12(&device) {
            return Err(Unavailable::NoH264Profile);
        }
        if !shares_nv12(&device) {
            return Err(Unavailable::NoSharedNv12);
        }
        Ok(Self {
            device,
            context,
            adapter: name,
            staging: Mutex::default(),
        })
    }

    /// The adapter's name, as DXGI describes it.
    pub fn adapter_name(&self) -> &str {
        &self.adapter
    }

    /// The device, for Media Foundation's device manager.
    pub fn raw(&self) -> &ID3D11Device {
        &self.device
    }

    /// A pool texture: NV12 of `size` (even sides), shareable through an NT
    /// handle.
    ///
    /// # Errors
    ///
    /// The texture or its handle could not be made.
    pub fn shared_texture(
        &self,
        size: PictureSize,
    ) -> Result<(ID3D11Texture2D, Arc<SharedTexture>), Failure> {
        let misc = D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0;
        let texture = self.texture(&D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0.cast_unsigned(),
            CPUAccessFlags: 0,
            MiscFlags: misc.cast_unsigned(),
            ..nv12_desc(size)
        })?;
        let resource: IDXGIResource1 = texture
            .cast()
            .map_err(|error| Failure::of("IDXGIResource1", &error))?;
        // SAFETY: a texture made shareable through an NT handle just above;
        // the handle returned is new and owned by the caller.
        let handle = unsafe {
            resource.CreateSharedHandle(
                None,
                DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                PCWSTR::null(),
            )
        }
        .map_err(|error| Failure::of("IDXGIResource1::CreateSharedHandle", &error))?;
        let handle = owned(handle, "IDXGIResource1::CreateSharedHandle")?;
        let shared = SharedTexture::new(handle, size)
            .ok_or_else(|| Failure::new("a pool texture of even size", E_UNEXPECTED))?;
        Ok((texture, Arc::new(shared)))
    }

    /// A fence the render side can open, starting at 0.
    ///
    /// # Errors
    ///
    /// The fence or its handle could not be made.
    pub fn fence(&self) -> Result<Fence, Failure> {
        let device: ID3D11Device5 = self
            .device
            .cast()
            .map_err(|error| Failure::of("ID3D11Device5", &error))?;
        let mut fence: Option<ID3D11Fence> = None;
        // SAFETY: the out pointer is a valid local.
        unsafe { device.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &raw mut fence) }
            .map_err(|error| Failure::of("ID3D11Device5::CreateFence", &error))?;
        let fence = fence.ok_or_else(|| Failure::new("ID3D11Device5::CreateFence", E_POINTER))?;
        // SAFETY: a fence made shared just above; the handle returned is new
        // and owned by the caller.
        let handle = unsafe { fence.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null()) }
            .map_err(|error| Failure::of("ID3D11Fence::CreateSharedHandle", &error))?;
        let handle = owned(handle, "ID3D11Fence::CreateSharedHandle")?;
        Ok(Fence {
            fence,
            shared: Arc::new(SharedFence::new(handle)),
            last: 0,
        })
    }

    /// Records the copy of both planes of `area` of subresource
    /// `subresource` of `source` to the origin of `target` (one
    /// `CopySubresourceRegion`: D3D11 has no plane subresources for NV12).
    ///
    /// # Errors
    ///
    /// The box is not inside `source` or has odd edges, or `target` is
    /// smaller than [`Area::texels`].
    pub fn copy(
        &self,
        target: &ID3D11Texture2D,
        source: &ID3D11Texture2D,
        subresource: u32,
        area: Area,
    ) -> Result<(), Failure> {
        let size = area.texels();
        let (width, height) = texture_size(source);
        let inside = area
            .left
            .checked_add(size.width)
            .is_some_and(|right| right <= width)
            && area
                .top
                .checked_add(size.height)
                .is_some_and(|bottom| bottom <= height);
        if !inside || !area.left.is_multiple_of(2) || !area.top.is_multiple_of(2) {
            return Err(Failure::new(
                "a copy box inside the decoder's picture, with even edges",
                E_UNEXPECTED,
            ));
        }
        let (target_width, target_height) = texture_size(target);
        if target_width < size.width || target_height < size.height {
            return Err(Failure::new(
                "a copy target as large as the picture",
                E_UNEXPECTED,
            ));
        }
        let source_box = D3D11_BOX {
            left: area.left,
            top: area.top,
            front: 0,
            right: area.left + size.width,
            bottom: area.top + size.height,
            back: 1,
        };
        // SAFETY: both textures are NV12 textures of this device; the box
        // lies inside the source subresource and has even edges, and the
        // target is at least the box's size (both checked above).
        unsafe {
            self.context.CopySubresourceRegion(
                target,
                0,
                0,
                0,
                0,
                source,
                subresource,
                Some(&raw const source_box),
            );
        }
        Ok(())
    }

    /// Records a signal of `fence` after everything recorded so far and
    /// sends the recorded work to the GPU; returns the value signalled.
    ///
    /// # Errors
    ///
    /// The signal was refused.
    pub fn signal_and_flush(&self, fence: &mut Fence) -> Result<u64, Failure> {
        let value = fence.last + 1;
        // SAFETY: a fence of this device; only the decoder signals it, with
        // values that only grow.
        unsafe { self.context.Signal(&fence.fence, value) }
            .map_err(|error| Failure::of("ID3D11DeviceContext4::Signal", &error))?;
        fence.last = value;
        // SAFETY: no preconditions.
        unsafe { self.context.Flush() };
        Ok(value)
    }

    /// `area` of subresource `subresource` of `source` as planes in main
    /// memory: NV12, exactly `area.visible` in size, in MS-RDPEGFX's
    /// BT.709 (the meaning of an AVC420 picture's samples).
    ///
    /// The copy into a staging texture is recorded on the immediate context
    /// after everything recorded before, so it reads a pool texture after
    /// the decoder's copy into it, and the map waits until it is done.
    ///
    /// Copy, map and unmap are three calls, each under D3D11's own lock, not
    /// one held across them (`ID3D11Multithread::Enter`): the system decoder,
    /// on another thread, may record its work in between. That is harmless,
    /// since the source (a leased pool texture, or the decoder's slice held
    /// by its sample) and the staging texture (taken from the cache) are this
    /// call's alone; and holding the lock through the waiting map would stop
    /// the decoder's thread for as long as the GPU takes to reach the copy.
    ///
    /// # Errors
    ///
    /// The staging texture could not be made, the copy or the map failed.
    pub fn download(
        &self,
        source: &ID3D11Texture2D,
        subresource: u32,
        area: Area,
    ) -> Result<YuvFrame, Failure> {
        let size = area.texels();
        let staging = self.take_staging(size)?;
        let frame = self
            .copy(&staging, source, subresource, area)
            .and_then(|()| self.read(&staging, area.visible, size.height));
        self.keep_staging(size, staging);
        frame
    }

    /// Maps `staging` (NV12, `texture_height` rows) and copies out the
    /// `visible` picture at its origin.
    fn read(
        &self,
        staging: &ID3D11Texture2D,
        visible: PictureSize,
        texture_height: u32,
    ) -> Result<YuvFrame, Failure> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: a staging texture of this device with CPU read access,
        // subresource 0; unmapped below on every path.
        unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
        }
        .map_err(|error| Failure::of("ID3D11DeviceContext::Map", &error))?;
        let pitch = mapped.RowPitch as usize;
        let (width, height) = (visible.width as usize, visible.height as usize);
        let (chroma_width, chroma_height) = (width.div_ceil(2) * 2, height.div_ceil(2));
        let rows = texture_height as usize;
        let frame = if pitch < chroma_width || mapped.pData.is_null() {
            Err(Failure::new(
                "a mapped NV12 row as wide as the picture",
                E_UNEXPECTED,
            ))
        } else {
            // SAFETY: the mapping of an NV12 staging texture of `rows` rows
            // (even) is `pitch * (rows + rows / 2)` bytes from `pData`: `rows`
            // luma rows, then `rows / 2` chroma rows, each `pitch` bytes, as
            // the DXGI_FORMAT documentation states for NV12 ("Direct3D 11
            // staging resources ... use (rowPitch * (height + (height / 2)))
            // bytes. The first (SysMemPitch * height) bytes are the Y plane,
            // the remaining (SysMemPitch * (height / 2)) bytes are the UV
            // plane"). (Observed on the AMD driver here: `DepthPitch` is
            // `pitch * rows`, the luma plane alone, so it is no bound.) The
            // mapping stays valid until the Unmap below, after the last use
            // of `bytes`.
            let bytes = unsafe {
                std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * (rows + rows / 2))
            };
            let plane = |offset: usize, count: usize, row_bytes: usize| -> Vec<u8> {
                let mut plane = Vec::with_capacity(count * row_bytes);
                for row in 0..count {
                    let start = offset + row * pitch;
                    plane.extend_from_slice(&bytes[start..start + row_bytes]);
                }
                plane
            };
            Ok(YuvFrame {
                width: visible.width,
                height: visible.height,
                y: plane(0, height, width),
                y_stride: visible.width,
                chroma: Chroma::Interleaved(plane(pitch * rows, chroma_height, chroma_width)),
                chroma_stride: u32::try_from(chroma_width).unwrap_or(u32::MAX),
                matrix: YuvMatrix::Bt709FullRdpegfx,
            })
        };
        // SAFETY: unmaps the subresource mapped above; `bytes` is gone.
        unsafe { self.context.Unmap(staging, 0) };
        frame
    }

    /// A staging texture of `size` from the cache, or a new one.
    fn take_staging(&self, size: PictureSize) -> Result<ID3D11Texture2D, Failure> {
        let cached = {
            let mut kept = self.staging.lock().unwrap_or_else(PoisonError::into_inner);
            kept.iter()
                .position(|(kept_size, _)| *kept_size == size)
                .map(|index| kept.swap_remove(index).1)
        };
        match cached {
            Some(texture) => Ok(texture),
            None => self.texture(&D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0.cast_unsigned(),
                MiscFlags: 0,
                ..nv12_desc(size)
            }),
        }
    }

    /// Gives a staging texture back to the cache, which keeps the latest few.
    fn keep_staging(&self, size: PictureSize, texture: ID3D11Texture2D) {
        let mut kept = self.staging.lock().unwrap_or_else(PoisonError::into_inner);
        if kept.len() >= KEPT_STAGING {
            kept.remove(0);
        }
        kept.push((size, texture));
    }

    fn texture(&self, desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D, Failure> {
        let mut texture = None;
        // SAFETY: `desc` is a complete description; no initial data; the out
        // pointer is a valid local.
        unsafe {
            self.device
                .CreateTexture2D(desc, None, Some(&raw mut texture))
        }
        .map_err(|error| Failure::of("ID3D11Device::CreateTexture2D", &error))?;
        texture.ok_or_else(|| Failure::new("ID3D11Device::CreateTexture2D", E_POINTER))
    }
}

/// The decoder's shared fence: signalled after each copy into a pool
/// texture, waited for by the layer's submit that samples it (task 8.3).
#[derive(Debug)]
pub(super) struct Fence {
    fence: ID3D11Fence,
    shared: Arc<SharedFence>,
    last: u64,
}

impl Fence {
    /// The fence as the layer opens it.
    pub fn shared(&self) -> Arc<SharedFence> {
        Arc::clone(&self.shared)
    }
}

#[cfg(test)]
impl Device {
    /// The value `fence` has completed, opened on this device from its
    /// shared handle, as the layer opens it.
    pub fn completed(&self, fence: &SharedFence) -> Result<u64, Failure> {
        let device: ID3D11Device5 = self
            .device
            .cast()
            .map_err(|error| Failure::of("ID3D11Device5", &error))?;
        let handle = HANDLE(std::os::windows::io::AsRawHandle::as_raw_handle(
            &fence.handle(),
        ));
        let mut opened: Option<ID3D11Fence> = None;
        // SAFETY: `handle` is the live NT handle of a shared fence, borrowed
        // for the call (opening does not take it over); the out pointer is a
        // valid local.
        unsafe { device.OpenSharedFence(handle, &raw mut opened) }
            .map_err(|error| Failure::of("ID3D11Device5::OpenSharedFence", &error))?;
        let opened =
            opened.ok_or_else(|| Failure::new("ID3D11Device5::OpenSharedFence", E_POINTER))?;
        // SAFETY: reads the completed value of a live fence.
        Ok(unsafe { opened.GetCompletedValue() })
    }
}

/// An NV12 description of `size`, one mip, one sample; usage and flags are
/// the caller's.
fn nv12_desc(size: PictureSize) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: size.width,
        Height: size.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        ..D3D11_TEXTURE2D_DESC::default()
    }
}

/// The width and height of `texture`.
fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: fills a local struct from a live texture.
    unsafe { texture.GetDesc(&raw mut desc) };
    (desc.Width, desc.Height)
}

/// `handle`, just returned by a create call, as an owned handle.
fn owned(handle: HANDLE, step: &'static str) -> Result<OwnedHandle, Failure> {
    if handle.is_invalid() {
        return Err(Failure::new(step, E_UNEXPECTED));
    }
    // SAFETY: a valid NT handle that the create call returned to this
    // function and that nothing else owns or closes.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

/// Whether the device's video decoder lists DXVA's H.264 profile and can
/// write it as NV12: the adapter decodes H.264 in hardware.
fn decodes_h264_to_nv12(device: &ID3D11Device) -> bool {
    let Ok(video) = device.cast::<ID3D11VideoDevice>() else {
        return false;
    };
    // SAFETY: reads a count of a live video device.
    let count = unsafe { video.GetVideoDecoderProfileCount() };
    let listed = (0..count).any(|index| {
        // SAFETY: `index` is below the count read above.
        unsafe { video.GetVideoDecoderProfile(index) }
            .is_ok_and(|profile| profile == D3D11_DECODER_PROFILE_H264_VLD_NOFGT)
    });
    listed
        // SAFETY: reads a capability of a profile the device lists.
        && unsafe {
            video.CheckVideoDecoderFormat(&D3D11_DECODER_PROFILE_H264_VLD_NOFGT, DXGI_FORMAT_NV12)
        }
        .is_ok_and(|supported| supported.as_bool())
}

/// Whether the device can share NV12 textures with another device
/// (`ExtendedNV12SharedTextureSupported`).
fn shares_nv12(device: &ID3D11Device) -> bool {
    let mut data = D3D11_FEATURE_DATA_D3D11_OPTIONS4::default();
    let size = u32::try_from(size_of::<D3D11_FEATURE_DATA_D3D11_OPTIONS4>()).unwrap_or(0);
    // SAFETY: `data` is the struct this feature fills, of the size given.
    unsafe {
        device.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS4,
            (&raw mut data).cast::<std::ffi::c_void>(),
            size,
        )
    }
    .is_ok_and(|()| data.ExtendedNV12SharedTextureSupported.as_bool())
}

/// The error of a setup step that failed with `error`.
fn setup(step: &'static str) -> impl Fn(windows::core::Error) -> Unavailable {
    move |error| Unavailable::Setup(Failure::of(step, &error))
}
