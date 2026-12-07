//! The decoder on wgpu's own `ID3D12Device`: its output resources wrapped
//! as wgpu textures directly, with no copy, ordered through the sync object
//! Media Foundation attaches to each D3D12 output buffer.

use std::time::Instant;

use anyhow::{Context, Result};
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Media::MediaFoundation::{
    IMFD3D12SynchronizationObjectCommands, IMFDXGIBuffer, IMFSample,
    MF_D3D12_SYNCHRONIZATION_OBJECT,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::{Interface, PCWSTR};

use crate::Options;
use crate::cisco::CiscoDecoder;
use crate::com::OwnedHandle;
use crate::compare::{self, PlaneDiff, Spread};
use crate::dxgi;
use crate::import::Gpu;
use crate::mf::{self, FRAME_TIME, MfDecoder, Picture};
use crate::stream::{self, Nv12};

/// The sync object of a D3D12 output sample's first buffer.
fn sync_object(sample: &IMFSample) -> Option<IMFD3D12SynchronizationObjectCommands> {
    // SAFETY: returns a new reference to the sample's first buffer.
    let buffer = unsafe { sample.GetBufferByIndex(0) }.ok()?;
    let dxgi: IMFDXGIBuffer = buffer.cast().ok()?;
    let mut raw = std::ptr::null_mut();
    // SAFETY: GetUnknown writes an AddRef'ed pointer of the requested
    // interface, which `from_raw` takes over.
    unsafe {
        dxgi.GetUnknown(
            &MF_D3D12_SYNCHRONIZATION_OBJECT,
            &IMFD3D12SynchronizationObjectCommands::IID,
            &mut raw,
        )
        .ok()?;
        (!raw.is_null()).then(|| IMFD3D12SynchronizationObjectCommands::from_raw(raw))
    }
}

fn event() -> Result<OwnedHandle> {
    // SAFETY: an unnamed auto-reset event, owned by the wrapper.
    let handle =
        unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.context("CreateEventW")?;
    Ok(OwnedHandle(handle))
}

fn crop(picture: &Nv12, (width, height): (usize, usize)) -> Nv12 {
    let rows = |plane: &[u8], count: usize| -> Vec<u8> {
        (0..count)
            .flat_map(|row| {
                plane[row * picture.width..row * picture.width + width]
                    .iter()
                    .copied()
            })
            .collect()
    };
    Nv12 {
        width,
        height,
        y: rows(&picture.y, height),
        uv: rows(&picture.uv, height / 2),
    }
}

/// Per access unit on wgpu's D3D12 device: the decode call and the time
/// until Media Foundation reports the resource ready. No import, no
/// read-back.
pub fn timing(options: &Options, parts: &[&str]) -> Result<()> {
    let (_, facts) = dxgi::adapter(options.adapter)?;
    let gpu = Gpu::on_adapter(facts.luid)?;
    let manager = mf::device_manager(&gpu.raw_device()?)?;
    println!("-- the decoder on wgpu's ID3D12Device (no copy)");
    for part in parts {
        let path = options.stream_named(part)?;
        let bytes = stream::read(&path)?;
        let units = stream::access_units(&bytes);
        let sps = stream::first_sps(&bytes).context("no SPS")?;
        let mut decoder = MfDecoder::new(
            mf::microsoft_decoder()?,
            Some(&manager),
            options.latency,
            Some((sps.width, sps.height)),
        )?;
        let ready = event()?;
        let (mut decode_ms, mut ready_ms) = (Vec::new(), Vec::new());
        let cpu_start = crate::verify::process_cpu_ms();
        for (index, unit) in units.iter().enumerate() {
            let start = Instant::now();
            let fed = decoder.decode(unit, index as i64 * FRAME_TIME)?;
            let decoded = Instant::now();
            for picture in fed.pictures {
                let Picture::D3d12 { sample, .. } = picture else {
                    continue;
                };
                let Some(sync) = sync_object(&sample) else {
                    continue;
                };
                // SAFETY: a live event handle; the call only signals it.
                unsafe { sync.SignalEventOnResourceReady(ready.0) }
                    .context("SignalEventOnResourceReady")?;
                // SAFETY: waits on our own event.
                let waited = unsafe { WaitForSingleObject(ready.0, INFINITE) };
                if waited == WAIT_OBJECT_0 && index > 0 {
                    decode_ms.push((decoded - start).as_secs_f64() * 1000.0);
                    ready_ms.push(start.elapsed().as_secs_f64() * 1000.0);
                }
            }
        }
        println!(
            "   {} ({}x{}): decode call {}; until ready {}; process CPU per AU, mean over the stream {:.2} ms",
            path.file_stem().unwrap_or_default().to_string_lossy(),
            sps.width,
            sps.height,
            Spread::of(&decode_ms),
            Spread::of(&ready_ms),
            (crate::verify::process_cpu_ms() - cpu_start) / units.len() as f64
        );
    }
    Ok(())
}

/// Decodes every stream (or the `--stream` ones) on wgpu's D3D12 device
/// and compares what wgpu samples with Cisco's picture.
pub fn run(options: &Options) -> Result<()> {
    let (_, facts) = dxgi::adapter(options.adapter)?;
    let gpu = Gpu::on_adapter(facts.luid)?;
    let manager = mf::device_manager(&gpu.raw_device()?)?;
    let queue = gpu.raw_queue()?;
    println!("-- the decoder on wgpu's own ID3D12Device, output wrapped without a copy");
    for path in options.streams()? {
        let bytes = stream::read(&path)?;
        let units = stream::access_units(&bytes);
        let sps = stream::first_sps(&bytes).context("no SPS")?;
        let visible = (sps.width as usize, sps.height as usize);
        let mut decoder = MfDecoder::new(
            mf::microsoft_decoder()?,
            Some(&manager),
            options.latency,
            Some((sps.width, sps.height)),
        )?;
        let mut cisco = CiscoDecoder::load()?;
        let ready = event()?;
        let (mut at_once, mut equal, mut compared, mut with_sync) = (0, 0, 0, 0);
        let (mut decode_ms, mut ready_ms) = (Vec::new(), Vec::new());
        let (mut first, mut problems) = (None, Vec::new());
        for (index, unit) in units.iter().enumerate() {
            let start = Instant::now();
            let fed = decoder.decode(unit, index as i64 * FRAME_TIME)?;
            let decoded = Instant::now();
            at_once += usize::from(fed.pictures.len() == 1);
            let (mut reference, mut cisco_fed) = (None, false);
            for picture in fed.pictures {
                let Picture::D3d12 {
                    resource,
                    desc,
                    sample,
                    ..
                } = picture
                else {
                    problems.push(format!("AU {index}: not a D3D12 picture"));
                    continue;
                };
                first.get_or_insert_with(|| crate::import::describe_resource(&desc));
                let sync = sync_object(&sample);
                if let Some(sync) = &sync {
                    with_sync += 1;
                    // SAFETY: a live event handle; the call only signals it.
                    unsafe { sync.SignalEventOnResourceReady(ready.0) }
                        .context("SignalEventOnResourceReady")?;
                    // SAFETY: waits on our own event.
                    if unsafe { WaitForSingleObject(ready.0, INFINITE) } == WAIT_OBJECT_0
                        && index > 0
                    {
                        decode_ms.push((decoded - start).as_secs_f64() * 1000.0);
                        ready_ms.push(start.elapsed().as_secs_f64() * 1000.0);
                    }
                    // SAFETY: wgpu's queue; the wait is queued before the
                    // read's submit (D3D12 queues run in order).
                    unsafe { sync.EnqueueResourceReadyWait(&queue) }
                        .context("EnqueueResourceReadyWait")?;
                }
                // Cisco's picture, after the timing above, once per AU.
                if !cisco_fed {
                    reference = cisco.decode(unit)?;
                    cisco_fed = true;
                }
                let size = (desc.Width as u32, desc.Height);
                let imported = gpu.wrap_nv12(resource, size)?;
                let sampled = crop(&gpu.read_planes(&imported)?, visible);
                if let Some(sync) = &sync {
                    // SAFETY: wgpu's queue, after the read was submitted.
                    unsafe { sync.EnqueueResourceRelease(&queue) }
                        .context("EnqueueResourceRelease")?;
                }
                drop(sample);
                if let Some(reference) = &reference {
                    compared += 1;
                    let diff = compare::nv12_against_i420(&sampled, reference);
                    if diff.iter().all(PlaneDiff::equal) {
                        equal += 1;
                    } else if problems.len() < 4 {
                        problems.push(format!(
                            "AU {index}: {} / {} / {}",
                            diff[0], diff[1], diff[2]
                        ));
                    }
                }
            }
            if !cisco_fed {
                cisco.decode(unit)?;
            }
        }
        let drained = decoder.drain()?.pictures.len();
        println!(
            "   {}: {at_once}/{} at once, drained {drained}; sync object on {with_sync}; wgpu samples equal to Cisco {equal}/{compared}; first output {:?}; acceleration {:?}",
            path.file_stem().unwrap_or_default().to_string_lossy(),
            units.len(),
            first,
            decoder.acceleration()
        );
        println!(
            "      decode call {}; until the resource is ready (SignalEventOnResourceReady) {}",
            Spread::of(&decode_ms),
            Spread::of(&ready_ms)
        );
        for problem in problems {
            println!("      ! {problem}");
        }
    }
    Ok(())
}
