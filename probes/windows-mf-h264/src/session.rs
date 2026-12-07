//! What most checks share: the adapter, the decoder's D3D11 device and
//! device manager, wgpu's D3D12 device on the same adapter, one shared
//! fence, and the shareable NV12 texture a picture is copied into.

use std::cell::Cell;

use anyhow::{Context, Result};
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_FLAG, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_FLAG,
    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, ID3D11Fence, ID3D11Texture2D,
};
use windows::Win32::Graphics::Direct3D12::ID3D12Fence;
use windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::PCWSTR;

use crate::com::OwnedHandle;
use crate::d3d11::{D3d11, Video, nt_handle};
use crate::dxgi::{self, AdapterFacts};
use crate::import::{Gpu, Imported};
use crate::mf::{self, LowLatency, MfDecoder, Picture};
use crate::stream::Nv12;

/// How the D3D12 side learns that the D3D11 copy is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sync {
    /// Nothing: the copy may still sit in the D3D11 context.
    Nothing,
    /// `ID3D11DeviceContext::Flush` only.
    Flush,
    /// A shared fence: D3D11 signals after the copy and flushes, wgpu's
    /// queue waits on it (`add_wait_fence`) before the read.
    SharedFence,
    /// A D3D11 event query waited for on the CPU.
    CpuWait,
}

impl Sync {
    pub const ALL: [Self; 4] = [Self::Nothing, Self::Flush, Self::SharedFence, Self::CpuWait];

    pub fn name(self) -> &'static str {
        match self {
            Self::Nothing => "nothing",
            Self::Flush => "flush only",
            Self::SharedFence => "shared fence",
            Self::CpuWait => "event query, CPU wait",
        }
    }
}

pub struct Session {
    pub facts: AdapterFacts,
    pub d3d11: D3d11,
    pub manager: IMFDXGIDeviceManager,
    pub gpu: Gpu,
    fence11: ID3D11Fence,
    fence12: ID3D12Fence,
    _fence_handle: OwnedHandle,
    fence_value: Cell<u64>,
    event: OwnedHandle,
}

/// The default creation flags of the shared texture.
pub const SHARED_BIND: D3D11_BIND_FLAG = D3D11_BIND_SHADER_RESOURCE;
pub const SHARED_MISC: D3D11_RESOURCE_MISC_FLAG =
    D3D11_RESOURCE_MISC_FLAG(D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0);

/// A shareable NV12 texture and its import on wgpu.
pub struct SharedPicture {
    pub texture: ID3D11Texture2D,
    pub imported: Imported,
    pub size: (u32, u32),
}

/// The three versions of one picture the checks compare.
pub struct Followed {
    /// The decoder's own surface, downloaded on the D3D11 side.
    pub decoder: Nv12,
    /// The shareable texture after the copy, downloaded on the D3D11 side.
    pub shared: Nv12,
    /// What wgpu samples through the two plane views.
    pub wgpu: Nv12,
}

impl Session {
    pub fn open(adapter_index: u32) -> Result<Self> {
        let (adapter, facts) = dxgi::adapter(adapter_index)?;
        let d3d11 = D3d11::create(&adapter, Video::Support).context("D3D11 device")?;
        let manager = mf::device_manager(&d3d11.device)?;
        let gpu = Gpu::on_adapter(facts.luid)?;
        let (fence11, handle) = d3d11.shared_fence()?;
        let fence12 = gpu.open_fence(handle.0)?;
        // SAFETY: an unnamed auto-reset event, owned by the wrapper.
        let event =
            unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.context("CreateEventW")?;
        Ok(Self {
            facts,
            d3d11,
            manager,
            gpu,
            fence11,
            fence12,
            _fence_handle: handle,
            fence_value: Cell::new(0),
            event: OwnedHandle(event),
        })
    }

    /// The Microsoft decoder on this session's D3D11 device.
    pub fn decoder(&self, latency: LowLatency, size: Option<(u32, u32)>) -> Result<MfDecoder> {
        MfDecoder::new(mf::microsoft_decoder()?, Some(&self.manager), latency, size)
    }

    /// A shareable NV12 texture of `size` with the default flags, opened and
    /// wrapped on wgpu.
    pub fn shared_picture(&self, size: (u32, u32)) -> Result<SharedPicture> {
        let texture = self
            .d3d11
            .nv12_texture(size, SHARED_BIND, SHARED_MISC)
            .context("shared NV12 texture")?;
        let handle = nt_handle(&texture).context("CreateSharedHandle")?;
        let resource = self.gpu.open_resource(handle.0)?;
        let imported = self.gpu.wrap_nv12(resource, size)?;
        Ok(SharedPicture {
            texture,
            imported,
            size,
        })
    }

    /// Copies `picture` into `shared`, makes it visible to wgpu as `sync`
    /// says, reads it through wgpu, then downloads the shared texture and
    /// the decoder's surface on the D3D11 side (in that order, so that a
    /// read that came too early shows).
    pub fn follow(
        &self,
        picture: &Picture,
        shared: &SharedPicture,
        sync: Sync,
    ) -> Result<Followed> {
        let Picture::D3d11 {
            texture,
            subresource,
            desc,
            ..
        } = picture
        else {
            anyhow::bail!("the decoder gave a picture that is not a D3D11 texture");
        };
        self.d3d11
            .copy_region(&shared.texture, texture, *subresource, shared.size);
        self.make_visible(sync)?;
        let wgpu = self.gpu.read_planes(&shared.imported)?;
        let shared_planes = self
            .d3d11
            .download(&shared.texture, 0, shared.size, shared.size)?;
        let decoder = self.d3d11.download(
            texture,
            *subresource,
            (desc.Width, desc.Height),
            shared.size,
        )?;
        Ok(Followed {
            decoder,
            shared: shared_planes,
            wgpu,
        })
    }

    /// The synchronisation step between the D3D11 copy and the wgpu read.
    pub fn make_visible(&self, sync: Sync) -> Result<()> {
        match sync {
            Sync::Nothing => {}
            Sync::Flush => self.d3d11.flush(),
            Sync::SharedFence => {
                let value = self.fence_value.get() + 1;
                self.fence_value.set(value);
                self.d3d11.signal(&self.fence11, value)?;
                self.d3d11.flush();
                self.gpu.wait_on_next_submit(&self.fence12, value)?;
            }
            Sync::CpuWait => self.d3d11.finish()?,
        }
        Ok(())
    }

    /// Queues a signal of the shared fence after the recorded work, without
    /// flushing and without making wgpu wait (for timing the D3D11 side).
    pub fn signal(&self) -> Result<u64> {
        let value = self.fence_value.get() + 1;
        self.fence_value.set(value);
        self.d3d11.signal(&self.fence11, value)?;
        Ok(value)
    }

    /// Blocks (no spinning) until the shared fence reaches `value`.
    pub fn wait_on_cpu(&self, value: u64) -> Result<()> {
        // SAFETY: a live event of this session; the fence signals it once
        // it reaches `value`.
        unsafe { self.fence11.SetEventOnCompletion(value, self.event.0) }
            .context("SetEventOnCompletion")?;
        // SAFETY: waits on our own event.
        let waited = unsafe { WaitForSingleObject(self.event.0, INFINITE) };
        anyhow::ensure!(waited == WAIT_OBJECT_0, "WaitForSingleObject: {waited:?}");
        Ok(())
    }
}
