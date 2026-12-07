//! The checks other than `verify`, `stale` and `timing`.

use anyhow::{Context, Result};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_FLAG, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_RESOURCE_MISC_FLAG, D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
};
use windows::Win32::Graphics::Direct3D12::{D3D12CreateDevice, ID3D12Device};
use windows::Win32::Media::MediaFoundation::{
    MFT_ENUM_FLAG, MFT_ENUM_FLAG_ALL, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
};
use windows::Win32::System::Threading::INFINITE;

use crate::Options;
use crate::com::{OwnedHandle, error_name};
use crate::compare::{self, PlaneDiff};
use crate::d3d11::{self, D3d11, H264_VLD_NOFGT, Video};
use crate::dxgi;
use crate::import::{self, Gpu};
use crate::mf::{self, FRAME_TIME, LowLatency, MfDecoder, Picture};
use crate::session::{Session, Sync};
use crate::stream::{self, Nv12};
use crate::verify::{cisco_pictures, describe_picture};

pub fn adapters() -> Result<()> {
    println!("== adapters");
    let mut all = dxgi::adapters()?;
    all.push(dxgi::warp()?);
    for (adapter, facts) in all {
        println!("{facts}");
        match D3d11::create(&adapter, Video::Support) {
            Ok(d3d11) => {
                let profiles = d3d11.decoder_profiles().unwrap_or_default();
                println!(
                    "   D3D11 with VIDEO_SUPPORT: feature level {:#x}, ExtendedNV12SharedTextureSupported {:?}, {} decoder profiles, H264_VLD_NOFGT {} (to NV12: {:?})",
                    d3d11.feature_level.0,
                    d3d11.extended_nv12_shared(),
                    profiles.len(),
                    profiles.contains(&H264_VLD_NOFGT),
                    d3d11.decodes_to_nv12(&H264_VLD_NOFGT)
                );
            }
            Err(error) => println!("   D3D11 with VIDEO_SUPPORT: {}", error_name(&error)),
        }
    }
    Ok(())
}

pub fn decoders(options: &Options) -> Result<()> {
    println!("== H.264 decoder MFTs (MFTEnumEx, input MFVideoFormat_H264)");
    let sets: [(&str, MFT_ENUM_FLAG); 3] = [
        ("MFT_ENUM_FLAG_ALL", MFT_ENUM_FLAG_ALL),
        ("HARDWARE only", MFT_ENUM_FLAG_HARDWARE),
        (
            "SYNCMFT | ASYNCMFT | HARDWARE | SORTANDFILTER (what a topology would get)",
            MFT_ENUM_FLAG(
                MFT_ENUM_FLAG_SYNCMFT.0
                    | MFT_ENUM_FLAG_ASYNCMFT.0
                    | MFT_ENUM_FLAG_HARDWARE.0
                    | MFT_ENUM_FLAG_SORTANDFILTER.0,
            ),
        ),
    ];
    for (label, flags) in sets {
        let found = mf::enumerate_decoders(flags)?;
        println!("-- {label}: {}", found.len());
        for (_, facts) in found {
            println!(
                "   {:?}: hardware URL {:?}, registration flags {:?}, MF_TRANSFORM_ASYNC {:?}, MF_SA_D3D11_AWARE {:?}, MF_SA_D3D12_AWARE {:?}",
                facts.name,
                facts.hardware_url,
                facts.registration_flags,
                facts.is_async,
                facts.d3d11_aware,
                facts.d3d12_aware
            );
        }
    }
    let (adapter, facts) = dxgi::adapter(options.adapter)?;
    let d3d11 = D3d11::create(&adapter, Video::Support)?;
    let manager = mf::device_manager(&d3d11.device)?;
    let decoder = MfDecoder::new(
        mf::microsoft_decoder()?,
        Some(&manager),
        options.latency,
        None,
    )?;
    println!(
        "-- Microsoft H.264 decoder on {}: {:?}, CODECAPI_AVDecVideoAcceleration_H264 {:?}",
        facts.name,
        decoder.setup,
        decoder.acceleration()
    );
    Ok(())
}

/// Counts of one decoding run.
struct Run {
    units: usize,
    /// Access units whose own picture came out before the next was fed.
    own_at_once: usize,
    held: Vec<usize>,
    extra: Vec<usize>,
    first_picture_at: Option<usize>,
    largest_batch: usize,
    stream_change_at: Vec<usize>,
    drained: usize,
    memory: usize,
}

/// Feeds every access unit, releasing each picture at once (the decoder's
/// sample pool would run dry otherwise when it gives several in a row).
fn count_pictures(decoder: &mut MfDecoder, units: &[&[u8]]) -> Result<Run> {
    decoder.keep_pictures = false;
    let mut run = Run {
        units: units.len(),
        own_at_once: 0,
        held: Vec::new(),
        extra: Vec::new(),
        first_picture_at: None,
        largest_batch: 0,
        stream_change_at: Vec::new(),
        drained: 0,
        memory: 0,
    };
    for (index, unit) in units.iter().enumerate() {
        let time = index as i64 * FRAME_TIME;
        let fed = decoder.decode(unit, time)?;
        run.memory += fed.in_memory;
        if fed.stream_changes > 0 {
            run.stream_change_at.push(index);
        }
        if !fed.times.is_empty() {
            run.first_picture_at.get_or_insert(index);
        }
        run.largest_batch = run.largest_batch.max(fed.times.len());
        if fed.times.contains(&time) {
            run.own_at_once += 1;
        }
        match fed.times.len() {
            0 => run.held.push(index),
            1 => {}
            _ => run.extra.push(index),
        }
    }
    run.drained = decoder.drain()?.times.len();
    Ok(run)
}

fn short(list: &[usize]) -> String {
    if list.len() <= 8 {
        format!("{list:?}")
    } else {
        format!("{:?}... ({} in all)", &list[..8], list.len())
    }
}

/// Pictures per access unit with each low-latency setting, in DXVA mode
/// and, for comparison, in software mode (no device manager).
pub fn latency(options: &Options) -> Result<()> {
    let (adapter, facts) = dxgi::adapter(options.adapter)?;
    let d3d11 = D3d11::create(&adapter, Video::Support)?;
    let manager = mf::device_manager(&d3d11.device)?;
    println!("== latency: pictures per access unit on {}", facts.name);
    for path in options.streams()? {
        let bytes = stream::read(&path)?;
        let units = stream::access_units(&bytes);
        let sps = stream::first_sps(&bytes).context("no SPS")?;
        println!(
            "-- {} (SPS max_num_reorder_frames {:?}, max_dec_frame_buffering {:?})",
            path.file_stem().unwrap_or_default().to_string_lossy(),
            sps.max_num_reorder_frames,
            sps.max_dec_frame_buffering
        );
        for mode in LowLatency::ALL {
            for (label, manager) in [("DXVA", Some(&manager)), ("software", None)] {
                if label == "software"
                    && (sps.width > 1920 || !matches!(mode, LowLatency::Off | LowLatency::Both))
                {
                    continue;
                }
                let mut decoder = MfDecoder::new(
                    mf::microsoft_decoder()?,
                    manager,
                    mode,
                    Some((sps.width, sps.height)),
                )?;
                let run = count_pictures(&mut decoder, &units)?;
                println!(
                    "   {label:8} low latency {:9}: own picture at once {}/{}, none {}, several {} (largest batch {}), first picture after AU {:?}, stream change at {:?}, drained {}{}; codecapi {:?}, attribute {:?}, read back {:?}",
                    mode.name(),
                    run.own_at_once,
                    run.units,
                    short(&run.held),
                    short(&run.extra),
                    run.largest_batch,
                    run.first_picture_at,
                    run.stream_change_at,
                    run.drained,
                    if run.memory > 0 {
                        format!(", {} in system memory", run.memory)
                    } else {
                        String::new()
                    },
                    decoder.setup.low_latency_codecapi,
                    decoder.setup.low_latency_attribute,
                    decoder.setup.low_latency_read_back
                );
            }
        }
    }
    Ok(())
}

fn planes_of(session: &Session, picture: &Picture, visible: (u32, u32)) -> Result<Nv12> {
    let Picture::D3d11 {
        texture,
        subresource,
        desc,
        ..
    } = picture
    else {
        anyhow::bail!("not a D3D11 picture");
    };
    session
        .d3d11
        .download(texture, *subresource, (desc.Width, desc.Height), visible)
}

fn equal_text(diff: &[PlaneDiff]) -> String {
    if diff.iter().all(PlaneDiff::equal) {
        "equal to Cisco".to_owned()
    } else {
        diff.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Feeds `units` (each with its visible size and time index) and reports
/// the access units in `watch`.
fn feed_and_watch(
    session: &Session,
    options: &Options,
    units: &[(&[u8], (u32, u32), usize)],
    watch: &[usize],
) -> Result<()> {
    let plain: Vec<&[u8]> = units.iter().map(|(unit, _, _)| *unit).collect();
    let reference = cisco_pictures(&plain)?;
    let mut decoder = session.decoder(options.latency, Some(units[0].1))?;
    let (mut at_once, mut held, mut equal, mut compared) = (0, Vec::new(), 0, 0);
    for (position, (unit, visible, index)) in units.iter().enumerate() {
        let fed = decoder.decode(unit, *index as i64 * FRAME_TIME)?;
        if fed.pictures.len() == 1 {
            at_once += 1;
        } else {
            held.push(position);
        }
        for picture in &fed.pictures {
            let planes = planes_of(session, picture, *visible)?;
            if let Some(reference) = &reference[position] {
                compared += 1;
                let diff = compare::nv12_against_i420(&planes, reference);
                if diff.iter().all(PlaneDiff::equal) {
                    equal += 1;
                }
                if watch.contains(&position) {
                    println!(
                        "   AU {position} (stream frame {index}, {}x{}, NAL types {:?}): {} picture(s), stream changes {}, sample time {} (fed {}), {}; output type {:?}; {}",
                        visible.0,
                        visible.1,
                        stream::nal_types(unit),
                        fed.pictures.len(),
                        fed.stream_changes,
                        picture.time(),
                        *index as i64 * FRAME_TIME,
                        describe_picture(picture),
                        decoder.format,
                        equal_text(&diff)
                    );
                }
            }
        }
        if fed.pictures.is_empty() && watch.contains(&position) {
            println!(
                "   AU {position} (stream frame {index}): no picture, stream changes {}",
                fed.stream_changes
            );
        }
    }
    let drained = decoder.drain()?.pictures.len();
    println!(
        "   all: {at_once}/{} returned at once, without one {held:?}, drained {drained}, equal to Cisco {equal}/{compared}",
        units.len()
    );
    Ok(())
}

/// The first access unit, a resolution change mid-stream, an IDR after a
/// gap, and the drain.
pub fn sequences(options: &Options) -> Result<()> {
    let session = Session::open(options.adapter)?;
    println!("== sequences on {}", session.facts.name);

    let full_hd = stream::read(&options.stream_named("openh264-baseline-1920x1080.")?)?;
    let first = stream::access_units(&full_hd)[0];
    for (label, size) in [
        ("without a frame size", None),
        ("with MF_MT_FRAME_SIZE", Some((1920, 1080))),
    ] {
        let mut decoder = session.decoder(options.latency, size)?;
        let format_before = decoder.format;
        let fed = decoder.decode(first, 0)?;
        println!(
            "-- first AU, input type {label}: output type before {:?}; {} picture(s), {} stream change(s) (MF_E_TRANSFORM_STREAM_CHANGE), output type after {:?}",
            format_before,
            fed.pictures.len(),
            fed.stream_changes,
            decoder.format
        );
    }

    for (a, b) in [
        (
            "openh264-baseline-1920x1080.",
            "openh264-baseline-1428x1296.",
        ),
        ("mf-main-1920x1080.", "mf-main-1366x768."),
        ("mf-main-1366x768.", "mf-main-3840x2160."),
    ] {
        let first = stream::read(&options.stream_named(a)?)?;
        let second = stream::read(&options.stream_named(b)?)?;
        let (size_a, size_b) = (sizes(&first)?, sizes(&second)?);
        let units_a = stream::access_units(&first);
        let units_b = stream::access_units(&second);
        let mut units = Vec::new();
        units.extend(units_a.iter().enumerate().map(|(i, u)| (*u, size_a, i)));
        units.extend(
            units_b
                .iter()
                .enumerate()
                .map(|(i, u)| (*u, size_b, units_a.len() + i)),
        );
        let boundary = units_a.len();
        println!(
            "-- resolution change: {a} ({}x{}) then {b} ({}x{}) at AU {boundary}",
            size_a.0, size_a.1, size_b.0, size_b.1
        );
        feed_and_watch(
            &session,
            options,
            &units,
            &[boundary - 1, boundary, boundary + 1],
        )?;
    }

    for name in ["openh264-baseline-1920x1080.", "mf-main-1920x1080."] {
        let bytes = stream::read(&options.stream_named(name)?)?;
        let size = sizes(&bytes)?;
        let all = stream::access_units(&bytes);
        let idr: Vec<usize> = (1..all.len()).filter(|&i| stream::is_idr(all[i])).collect();
        let Some(&next_idr) = idr.first() else {
            println!("-- IDR after a gap: {name} has no second IDR");
            continue;
        };
        let units: Vec<_> = all
            .iter()
            .enumerate()
            .filter(|(i, _)| *i <= 20 || *i >= next_idr)
            .map(|(i, u)| (*u, size, i))
            .collect();
        println!(
            "-- IDR after a gap: {name}, AUs 0..=20, then from the IDR at {next_idr} (sample times jump by {} frames)",
            next_idr - 21
        );
        feed_and_watch(&session, options, &units, &[20, 21, 22])?;
    }
    Ok(())
}

fn sizes(bytes: &[u8]) -> Result<(u32, u32)> {
    let sps = stream::first_sps(bytes).context("no SPS")?;
    Ok((sps.width, sps.height))
}

#[derive(Clone, Copy)]
enum HandleKind {
    Nt,
    Kmt,
}

/// Creation flags of the shareable texture, opening on wgpu's D3D12 device,
/// wrapping, and sampling.
pub fn sharing(options: &Options) -> Result<()> {
    let session = Session::open(options.adapter)?;
    println!(
        "== sharing on {}: ExtendedNV12SharedTextureSupported {:?}",
        session.facts.name,
        session.d3d11.extended_nv12_shared()
    );
    let bytes = stream::read(&options.stream_named("openh264-baseline-1920x1080.")?)?;
    let size = sizes(&bytes)?;
    let mut decoder = session.decoder(options.latency, Some(size))?;
    let picture = decoder
        .decode(stream::access_units(&bytes)[0], 0)?
        .pictures
        .pop()
        .context("no picture for the first AU")?;
    let decoded = planes_of(&session, &picture, size)?;
    let Picture::D3d11 {
        texture: source,
        subresource,
        ..
    } = &picture
    else {
        anyhow::bail!("not a D3D11 picture");
    };

    let nt = D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0;
    let variants: [(&str, D3D11_BIND_FLAG, i32, HandleKind); 6] = [
        (
            "SHARED | SHARED_NTHANDLE, bind SHADER_RESOURCE",
            D3D11_BIND_SHADER_RESOURCE,
            D3D11_RESOURCE_MISC_SHARED.0 | nt,
            HandleKind::Nt,
        ),
        (
            "SHARED | SHARED_NTHANDLE, bind SHADER_RESOURCE | RENDER_TARGET",
            D3D11_BIND_FLAG(D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0),
            D3D11_RESOURCE_MISC_SHARED.0 | nt,
            HandleKind::Nt,
        ),
        (
            "SHARED | SHARED_NTHANDLE, no bind flags",
            D3D11_BIND_FLAG(0),
            D3D11_RESOURCE_MISC_SHARED.0 | nt,
            HandleKind::Nt,
        ),
        (
            "SHARED_KEYEDMUTEX | SHARED_NTHANDLE, bind SHADER_RESOURCE",
            D3D11_BIND_SHADER_RESOURCE,
            D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 | nt,
            HandleKind::Nt,
        ),
        (
            "SHARED_NTHANDLE alone, bind SHADER_RESOURCE",
            D3D11_BIND_SHADER_RESOURCE,
            nt,
            HandleKind::Nt,
        ),
        (
            "SHARED (legacy KMT handle), bind SHADER_RESOURCE",
            D3D11_BIND_SHADER_RESOURCE,
            D3D11_RESOURCE_MISC_SHARED.0,
            HandleKind::Kmt,
        ),
    ];
    for (label, bind, misc, kind) in variants {
        print!("-- {label}: ");
        let texture = match session
            .d3d11
            .nv12_texture(size, bind, D3D11_RESOURCE_MISC_FLAG(misc))
        {
            Ok(texture) => texture,
            Err(error) => {
                println!("CreateTexture2D {}", error_name(&error));
                continue;
            }
        };
        let (raw_handle, _owned): (_, Option<OwnedHandle>) = match kind {
            HandleKind::Nt => match d3d11::nt_handle(&texture) {
                Ok(handle) => (handle.0, Some(handle)),
                Err(error) => {
                    println!("CreateSharedHandle {}", error_name(&error));
                    continue;
                }
            },
            HandleKind::Kmt => match d3d11::kmt_handle(&texture) {
                Ok(handle) => (handle, None),
                Err(error) => {
                    println!("GetSharedHandle {}", error_name(&error));
                    continue;
                }
            },
        };
        let resource = match session.gpu.open_resource(raw_handle) {
            Ok(resource) => resource,
            Err(error) => {
                println!("{error:#}");
                continue;
            }
        };
        // SAFETY: reads the description of a live resource.
        let desc = unsafe { resource.GetDesc() };
        print!(
            "opens: {}; {}; ",
            import::describe_resource(&desc),
            import::heap_of(&resource).unwrap_or_default()
        );
        let imported = match session.gpu.wrap_nv12(resource, size) {
            Ok(imported) => imported,
            Err(error) => {
                println!("wrap: {error:#}");
                continue;
            }
        };
        let keyed = (misc & D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 != 0)
            .then(|| d3d11::keyed_mutex(&texture))
            .transpose()?;
        if let Some(mutex) = &keyed {
            // SAFETY: key 0 on a keyed-mutex texture of this device.
            if let Err(error) = unsafe { mutex.AcquireSync(0, INFINITE) } {
                print!("AcquireSync {}; ", error_name(&error));
            }
        }
        session
            .d3d11
            .copy_region(&texture, source, *subresource, size);
        if let Some(mutex) = &keyed {
            // SAFETY: releases the key acquired above.
            if let Err(error) = unsafe { mutex.ReleaseSync(0) } {
                print!("ReleaseSync {}; ", error_name(&error));
            }
        }
        session.make_visible(Sync::SharedFence)?;
        let sampled = session.gpu.read_planes(&imported)?;
        let diff = compare::nv12_against_nv12(&sampled, &decoded);
        println!(
            "wraps as a wgpu texture of format {:?}, {:?}, with Plane0/Plane1 views; sampled {}",
            imported.texture.format(),
            imported.texture.size(),
            if diff.iter().all(PlaneDiff::equal) {
                "equal to the decoder's planes".to_owned()
            } else {
                format!("{} / {}", diff[0], diff[1])
            }
        );
    }

    print!("-- default flags, wrapped as two single-plane textures (with_plane_slice): ");
    let texture = session.d3d11.nv12_texture(
        size,
        crate::session::SHARED_BIND,
        crate::session::SHARED_MISC,
    )?;
    let handle = d3d11::nt_handle(&texture)?;
    let resource = session.gpu.open_resource(handle.0)?;
    match session.gpu.wrap_planes_separately(resource, size) {
        Ok((_luma, _chroma, imported)) => {
            session
                .d3d11
                .copy_region(&texture, source, *subresource, size);
            session.make_visible(Sync::SharedFence)?;
            let sampled = session.gpu.read_planes(&imported)?;
            let diff = compare::nv12_against_nv12(&sampled, &decoded);
            println!(
                "sampled {}",
                if diff.iter().all(PlaneDiff::equal) {
                    "equal to the decoder's planes".to_owned()
                } else {
                    format!("{} / {}", diff[0], diff[1])
                }
            );
        }
        Err(error) => println!("{error:#}"),
    }

    print!(
        "-- copy without a box into a texture of the coded size, then the visible part sampled: "
    );
    let Picture::D3d11 { desc, .. } = &picture else {
        anyhow::bail!("not a D3D11 picture");
    };
    let coded = (desc.Width, desc.Height);
    let texture = session.d3d11.nv12_texture(
        coded,
        crate::session::SHARED_BIND,
        crate::session::SHARED_MISC,
    )?;
    session.d3d11.copy_whole(&texture, source, *subresource);
    let staged = session.d3d11.download(&texture, 0, coded, size)?;
    let diff = compare::nv12_against_nv12(&staged, &decoded);
    println!(
        "{}x{}: {}",
        coded.0,
        coded.1,
        if diff.iter().all(PlaneDiff::equal) {
            "equal".to_owned()
        } else {
            format!("{} / {}", diff[0], diff[1])
        }
    );
    Ok(())
}

/// Whether the decoder's own surfaces can be made shareable
/// (`MF_SA_D3D11_SHARED_WITHOUT_MUTEX`) and opened on wgpu's device: the
/// other way to skip the copy. Run last: on this machine the open removes
/// wgpu's device.
pub fn decoder_surfaces(options: &Options) -> Result<()> {
    use windows::Win32::Graphics::Direct3D11::D3D11_BIND_DECODER;
    use windows::Win32::Media::MediaFoundation::{
        MF_SA_D3D11_BINDFLAGS, MF_SA_D3D11_SHARED_WITHOUT_MUTEX,
    };
    let session = Session::open(options.adapter)?;
    let bytes = stream::read(&options.stream_named("openh264-baseline-1920x1080.")?)?;
    let size = sizes(&bytes)?;
    let session = &session;
    let bytes = &bytes[..];
    println!(
        "== decoder surfaces shared directly on {}",
        session.facts.name
    );
    print!(
        "-- decoder surfaces with MF_SA_D3D11_SHARED_WITHOUT_MUTEX and BINDFLAGS DECODER | SHADER_RESOURCE: "
    );
    let outcome = (|| -> Result<String> {
        let mut decoder = MfDecoder::with_output_attributes(
            mf::microsoft_decoder()?,
            Some(&session.manager),
            options.latency,
            Some(size),
            &[
                (MF_SA_D3D11_SHARED_WITHOUT_MUTEX, 1),
                (
                    MF_SA_D3D11_BINDFLAGS,
                    (D3D11_BIND_DECODER.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                ),
            ],
        )?;
        let picture = decoder
            .decode(stream::access_units(bytes)[0], 0)?
            .pictures
            .pop()
            .context("no picture")?;
        let Picture::D3d11 { texture, .. } = &picture else {
            anyhow::bail!("not a D3D11 picture");
        };
        let mut text = describe_picture(&picture);
        let removed = || -> String {
            let reason = session
                .gpu
                .raw_device()
                // SAFETY: reads the device's state.
                .map(|device| unsafe { device.GetDeviceRemovedReason() });
            match reason {
                Ok(Ok(())) => "S_OK".to_owned(),
                Ok(Err(error)) => error_name(&error),
                Err(error) => format!("{error:#}"),
            }
        };
        text.push_str(&format!("; wgpu's device before the open: {}", removed()));
        let opened = match d3d11::nt_handle(texture) {
            Ok(handle) => session
                .gpu
                .open_resource(handle.0)
                .map(|resource| ("NT", resource)),
            Err(_) => d3d11::kmt_handle(texture)
                .map_err(|error| anyhow::anyhow!("no shared handle: {}", error_name(&error)))
                .and_then(|handle| {
                    session
                        .gpu
                        .open_resource(handle)
                        .map(|resource| ("KMT", resource))
                }),
        };
        match opened {
            Ok((kind, resource)) => {
                // SAFETY: reads the description of a live resource.
                let desc = unsafe { resource.GetDesc() };
                text.push_str(&format!(
                    "; {kind} handle opens on wgpu's device: {}",
                    import::describe_resource(&desc)
                ));
            }
            Err(error) => text.push_str(&format!("; {error:#}")),
        }
        text.push_str(&format!("; wgpu's device after: {}", removed()));
        Ok(text)
    })();
    match outcome {
        Ok(text) => println!("{text}"),
        Err(error) => println!("{error:#}"),
    }
    Ok(())
}

/// Whether the decoder takes a device manager backed by a D3D12 device:
/// first on a D3D12 device of the probe's own, then (in `d3d12_direct`) on
/// wgpu's device.
pub fn d3d12_aware(options: &Options) -> Result<()> {
    let accepted = d3d12_own_device(options)?;
    if accepted {
        crate::d3d12_direct::run(options)?;
    }
    Ok(())
}

/// The first wgpu instance of the process, made after the decoder ran on a
/// D3D12 device of the probe's own (run as its own command, in a fresh
/// process).
pub fn d3d12_order(options: &Options) -> Result<()> {
    let (adapter, facts) = dxgi::adapter(options.adapter)?;
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: the out pointer is valid; an explicit adapter.
    unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device) }
        .context("D3D12CreateDevice")?;
    let device = device.context("no D3D12 device")?;
    let manager = mf::device_manager(&device)?;
    let bytes = stream::read(&options.stream_named("openh264-baseline-1920x1080.")?)?;
    let size = sizes(&bytes)?;
    let mut decoder = MfDecoder::new(
        mf::microsoft_decoder()?,
        Some(&manager),
        options.latency,
        Some(size),
    )?;
    for (index, unit) in stream::access_units(&bytes).iter().enumerate() {
        decoder.decode(unit, index as i64 * FRAME_TIME)?;
    }
    println!(
        "== the first wgpu instance, made after the decoder ran on the probe's own D3D12 device (still alive): {}",
        match Gpu::on_adapter(facts.luid) {
            Ok(gpu) => format!("exposed ({})", gpu.info.name),
            Err(error) => format!("{error:#}"),
        }
    );
    drop(decoder);
    drop(manager);
    drop(device);
    println!(
        "   another wgpu instance after the decoder, its manager and the device are released: {}",
        match Gpu::on_adapter(facts.luid) {
            Ok(gpu) => format!("exposed ({})", gpu.info.name),
            Err(error) => format!("{error:#}"),
        }
    );
    Ok(())
}

/// Whether wgpu exposes an adapter while a D3D12 device made with
/// `D3D12CreateDevice` on it is alive in the process.
fn wgpu_beside_own_device(
    adapter: &windows::Win32::Graphics::Dxgi::IDXGIAdapter1,
    luid: dxgi::Luid,
) -> Result<()> {
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: the out pointer is valid; an explicit adapter.
    unsafe { D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, &mut device) }
        .context("D3D12CreateDevice")?;
    let device = device.context("no D3D12 device")?;
    let outcome = Gpu::on_adapter(luid);
    let shared = match (&outcome, device_of(&outcome)) {
        (Ok(_), Some(wgpu_device)) => format!(
            "exposed; wgpu's ID3D12Device is the same object as ours: {}",
            wgpu_device == device
        ),
        (Ok(_), None) => "exposed".to_owned(),
        (Err(error), _) => format!("{error:#}"),
    };
    println!("-- wgpu while a plain D3D12 device of the probe is alive on the adapter: {shared}");
    Ok(())
}

fn device_of(gpu: &Result<Gpu>) -> Option<ID3D12Device> {
    gpu.as_ref().ok().and_then(|gpu| gpu.raw_device().ok())
}

fn d3d12_own_device(options: &Options) -> Result<bool> {
    let (adapter, facts) = dxgi::adapter(options.adapter)?;
    println!("== D3D12-aware on {}", facts.name);
    wgpu_beside_own_device(&adapter, facts.luid)?;
    let transform = mf::microsoft_decoder()?;
    let attributes = mf::transform_attributes(&transform);
    println!(
        "-- attributes of the Microsoft decoder: MF_SA_D3D12_AWARE {:?}, MF_SA_D3D11_AWARE {:?}",
        attributes
            .as_ref()
            .and_then(|a| mf::uint32(a, &mf::MF_SA_D3D12_AWARE)),
        attributes.as_ref().and_then(|a| mf::uint32(
            a,
            &windows::Win32::Media::MediaFoundation::MF_SA_D3D11_AWARE
        )),
    );
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: the out pointer is valid; an explicit adapter.
    unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device) }
        .context("D3D12CreateDevice")?;
    let device = device.context("no D3D12 device")?;
    let manager = match mf::device_manager(&device) {
        Ok(manager) => {
            println!("-- IMFDXGIDeviceManager::ResetDevice(ID3D12Device): accepted");
            manager
        }
        Err(error) => {
            println!("-- IMFDXGIDeviceManager::ResetDevice(ID3D12Device): {error:#}");
            return Ok(false);
        }
    };
    let bytes = stream::read(&options.stream_named("openh264-baseline-1920x1080.")?)?;
    let size = sizes(&bytes)?;
    match MfDecoder::new(transform, Some(&manager), options.latency, Some(size)) {
        Ok(mut decoder) => {
            println!(
                "-- MFT_MESSAGE_SET_D3D_MANAGER with the D3D12 manager: {:?}",
                decoder.setup.set_d3d_manager
            );
            let units = stream::access_units(&bytes);
            let mut first = None;
            let (mut at_once, mut total) = (0, 0);
            for (index, unit) in units.iter().enumerate() {
                match decoder.decode(unit, index as i64 * FRAME_TIME) {
                    Ok(fed) => {
                        total += fed.pictures.len();
                        at_once += usize::from(fed.pictures.len() == 1);
                        if first.is_none() {
                            first = fed.pictures.first().map(describe_picture);
                        }
                    }
                    Err(error) => {
                        println!("   AU {index}: {error:#}");
                        break;
                    }
                }
            }
            println!(
                "   decoded {total} pictures, {at_once}/{} at once; first: {:?}",
                units.len(),
                first
            );
            // SAFETY: reads the device's state.
            let removed = unsafe { device.GetDeviceRemovedReason() };
            println!(
                "   the D3D12 device afterwards: GetDeviceRemovedReason {}",
                match removed {
                    Ok(()) => "S_OK".to_owned(),
                    Err(error) => error_name(&error),
                }
            );
            println!(
                "   wgpu created while this decoder (on the probe's own D3D12 device) is alive: {}",
                match Gpu::on_adapter(facts.luid) {
                    Ok(gpu) => format!("exposed ({})", gpu.info.name),
                    Err(error) => format!("{error:#}"),
                }
            );
        }
        Err(error) => {
            println!("-- MFT_MESSAGE_SET_D3D_MANAGER with the D3D12 manager: {error:#}");
            return Ok(false);
        }
    }
    Ok(true)
}

/// Decoder instances at once, the software adapter, another adapter's
/// handle.
pub fn limits(options: &Options) -> Result<()> {
    const MAX_INSTANCES: usize = 64;
    let session = Session::open(options.adapter)?;
    println!("== limits on {}", session.facts.name);
    let bytes = stream::read(&options.stream_named("openh264-baseline-1920x1080.")?)?;
    let size = sizes(&bytes)?;
    let units = stream::access_units(&bytes);
    let mut alive = Vec::new();
    let mut bind_flags = std::collections::BTreeMap::new();
    let mut failure = None;
    for count in 1..=MAX_INSTANCES {
        let attempt = (|| -> Result<(MfDecoder, Picture)> {
            let mut decoder = session.decoder(options.latency, Some(size))?;
            let picture = decoder
                .decode(units[0], 0)?
                .pictures
                .pop()
                .context("no picture")?;
            Ok((decoder, picture))
        })();
        match attempt {
            Ok((decoder, picture)) => {
                let key = match &picture {
                    Picture::D3d11 { desc, .. } => format!(
                        "D3D11 {}x{} array {} bind {:#x}",
                        desc.Width, desc.Height, desc.ArraySize, desc.BindFlags
                    ),
                    other => describe_picture(other),
                };
                *bind_flags.entry(key).or_insert(0) += 1;
                alive.push(decoder);
            }
            Err(error) => {
                failure = Some(format!("instance {count}: {error:#}"));
                break;
            }
        }
    }
    println!(
        "-- {} decoder instances decoding a 1920x1080 IDR at once (cap {MAX_INSTANCES}); failure: {}; output surfaces: {bind_flags:?}",
        alive.len(),
        failure.as_deref().unwrap_or("none")
    );
    // Each instance keeps decoding: one more access unit through all of them.
    let mut still = 0;
    for decoder in &mut alive {
        if decoder
            .decode(units[1], FRAME_TIME)
            .is_ok_and(|fed| fed.pictures.len() == 1)
        {
            still += 1;
        }
    }
    println!(
        "   the second AU through every instance: {still}/{} gave a picture at once",
        alive.len()
    );
    for decoder in alive {
        decoder.shut_down();
    }

    // One decoder at a time, each gone before the next is made: shut down
    // first, then (last, as it may leave decoders behind) only released.
    for shut_down in [true, false] {
        let mut made = 0;
        let mut failure = None;
        let mut steps = Vec::new();
        for count in 1..=MAX_INSTANCES {
            let attempt = (|| -> Result<MfDecoder> {
                let mut decoder = session.decoder(options.latency, Some(size))?;
                let fed = decoder.decode(units[0], 0)?;
                anyhow::ensure!(fed.pictures.len() == 1, "no picture");
                Ok(decoder)
            })();
            match attempt {
                Ok(decoder) => {
                    made += 1;
                    if shut_down {
                        steps = decoder.shut_down();
                    }
                }
                Err(error) => {
                    failure = Some(format!("decoder {count}: {error:#}"));
                    break;
                }
            }
        }
        println!(
            "-- one after another, {}: {made} made and released (cap {MAX_INSTANCES}); failure: {}{}",
            if shut_down {
                "each shut down first"
            } else {
                "each only released"
            },
            failure.as_deref().unwrap_or("none"),
            if steps.is_empty() {
                String::new()
            } else {
                format!("; shut-down steps {steps:?}")
            }
        );
    }

    let (warp, warp_facts) = dxgi::warp()?;
    println!("-- software adapter: {warp_facts}");
    match D3d11::create(&warp, Video::Support) {
        Ok(_) => println!("   D3D11 with VIDEO_SUPPORT: created"),
        Err(error) => println!("   D3D11 with VIDEO_SUPPORT: {}", error_name(&error)),
    }
    match D3d11::create(&warp, Video::Without) {
        Ok(d3d11) => {
            println!("   D3D11 without VIDEO_SUPPORT: created");
            let outcome = mf::device_manager(&d3d11.device).and_then(|manager| {
                let mut decoder = MfDecoder::new(
                    mf::microsoft_decoder()?,
                    Some(&manager),
                    options.latency,
                    Some(size),
                )?;
                let fed = decoder.decode(units[0], 0)?;
                Ok((
                    decoder.setup.set_d3d_manager.clone(),
                    fed.pictures.first().map(describe_picture),
                ))
            });
            match outcome {
                Ok((accepted, picture)) => println!(
                    "   decoder with that device: SET_D3D_MANAGER {accepted:?}, first picture {picture:?}"
                ),
                Err(error) => println!("   decoder with that device: {error:#}"),
            }
        }
        Err(error) => println!("   D3D11 without VIDEO_SUPPORT: {}", error_name(&error)),
    }
    match Gpu::on_adapter(warp_facts.luid) {
        Ok(warp_gpu) => {
            let texture = session.d3d11.nv12_texture(
                size,
                crate::session::SHARED_BIND,
                crate::session::SHARED_MISC,
            )?;
            let handle = d3d11::nt_handle(&texture)?;
            match warp_gpu.open_resource(handle.0) {
                Ok(_) => println!(
                    "   a {} shared NV12 handle opened on wgpu's WARP device: opens",
                    session.facts.name
                ),
                Err(error) => println!(
                    "   a {} shared NV12 handle opened on wgpu's WARP device: {error:#}",
                    session.facts.name
                ),
            }
        }
        Err(error) => println!("   wgpu on WARP: {error:#}"),
    }
    Ok(())
}
