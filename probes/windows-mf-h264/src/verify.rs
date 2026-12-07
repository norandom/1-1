//! `verify`: every stream through the system decoder, one access unit at a
//! time, each picture copied into the shareable texture, read through
//! wgpu's plane views and compared with Cisco's picture. `stale`: the same
//! path with each synchronisation in turn. `timing`: decode and copy costs.

use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

use crate::Options;
use crate::cisco::CiscoDecoder;
use crate::compare::{self, Spread};
use crate::mf::{FRAME_TIME, Picture};
use crate::session::{Session, SharedPicture, Sync};
use crate::stream::{self, I420};

/// Tally of one stream.
#[derive(Default)]
struct Tally {
    units: usize,
    at_once: usize,
    held: Vec<usize>,
    extra: Vec<usize>,
    stream_changes: Vec<(usize, usize)>,
    wrong_time: Vec<usize>,
    drained: usize,
    cisco_compared: usize,
    cisco_equal: usize,
    cisco_missing: usize,
    copy_equal: usize,
    wgpu_equal: usize,
    followed: usize,
    first_problems: Vec<String>,
}

impl Tally {
    fn problem(&mut self, text: String) {
        if self.first_problems.len() < 6 {
            self.first_problems.push(text);
        }
    }
}

fn picture_size(stream: &[u8]) -> Result<(u32, u32)> {
    let sps = stream::first_sps(stream).context("stream has no SPS")?;
    Ok((sps.width, sps.height))
}

pub fn run(options: &Options) -> Result<()> {
    let session = Session::open(options.adapter)?;
    println!(
        "== verify on {} (wgpu: {} / {:?}), low latency {}",
        session.facts,
        session.gpu.info.name,
        session.gpu.info.backend,
        options.latency.name()
    );
    for path in options.streams()? {
        verify_stream(&session, options, &path).with_context(|| format!("{}", path.display()))?;
    }
    Ok(())
}

fn verify_stream(session: &Session, options: &Options, path: &Path) -> Result<()> {
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let bytes = stream::read(path)?;
    let mut units = stream::access_units(&bytes);
    if let Some(limit) = options.frames {
        units.truncate(limit);
    }
    let size = picture_size(&bytes)?;
    let mut decoder = session.decoder(options.latency, Some(size))?;
    let mut cisco = CiscoDecoder::load()?;
    let mut shared: Option<SharedPicture> = None;
    let mut tally = Tally {
        units: units.len(),
        ..Tally::default()
    };
    let mut texture_text = String::new();
    let synthetic = name.starts_with("openh264-") || name.starts_with("mf-");
    let checkpoints = [0, units.len() / 2, units.len().saturating_sub(1)];
    let mut source_psnr = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        let time = index as i64 * FRAME_TIME;
        let fed = decoder.decode(unit, time)?;
        let reference = cisco.decode(unit)?;
        if fed.stream_changes > 0 {
            tally.stream_changes.push((index, fed.stream_changes));
        }
        match fed.pictures.len() {
            0 => tally.held.push(index),
            1 => tally.at_once += 1,
            _ => tally.extra.push(index),
        }
        for picture in &fed.pictures {
            if picture.time() != time {
                tally.wrong_time.push(index);
            }
            if texture_text.is_empty() {
                texture_text = describe_picture(picture);
            }
            if shared.as_ref().is_none_or(|shared| shared.size != size) {
                shared = Some(session.shared_picture(size)?);
            }
            let Some(shared) = shared.as_ref() else {
                continue;
            };
            let followed = session.follow(picture, shared, Sync::SharedFence)?;
            tally.followed += 1;
            if synthetic && checkpoints.contains(&index) {
                let source = stream::synthetic(size.0 as usize, size.1 as usize, index);
                let chroma = followed
                    .decoder
                    .uv
                    .iter()
                    .step_by(2)
                    .copied()
                    .collect::<Vec<_>>();
                source_psnr.push(format!(
                    "AU {index}: Y {:.1} dB, Cb {:.1} dB",
                    compare::psnr(&followed.decoder.y, &source.y),
                    compare::psnr(&chroma, &source.u)
                ));
            }
            let copy = compare::nv12_against_nv12(&followed.shared, &followed.decoder);
            if copy.iter().all(compare::PlaneDiff::equal) {
                tally.copy_equal += 1;
            } else {
                tally.problem(format!("AU {index}: copy: {} / {}", copy[0], copy[1]));
            }
            let sampled = compare::nv12_against_nv12(&followed.wgpu, &followed.shared);
            if sampled.iter().all(compare::PlaneDiff::equal) {
                tally.wgpu_equal += 1;
            } else {
                tally.problem(format!("AU {index}: wgpu: {} / {}", sampled[0], sampled[1]));
            }
            match &reference {
                Some(reference) => {
                    tally.cisco_compared += 1;
                    let diff = compare::nv12_against_i420(&followed.decoder, reference);
                    if diff.iter().all(compare::PlaneDiff::equal) {
                        tally.cisco_equal += 1;
                    } else {
                        tally.problem(format!(
                            "AU {index}: Cisco: {} / {} / {}",
                            diff[0], diff[1], diff[2]
                        ));
                    }
                }
                None => tally.cisco_missing += 1,
            }
        }
    }
    let drained = decoder.drain()?;
    tally.drained = drained.pictures.len();

    println!("-- {name}: {}x{}", size.0, size.1);
    println!(
        "   decoder: {:?}; acceleration (CODECAPI_AVDecVideoAcceleration_H264) {:?}",
        decoder.setup,
        decoder.acceleration()
    );
    println!(
        "   output type: frame size {:?}, minimum display aperture {:?}, default stride {:?}",
        decoder.format.frame_size, decoder.format.aperture, decoder.format.default_stride
    );
    println!("   first picture: {texture_text}");
    println!(
        "   pictures per access unit: {} of {} returned their picture before the next was fed; held {:?}; more than one {:?}; drained at the end {}; wrong sample time {:?}; stream changes (AU, count) {:?}",
        tally.at_once,
        tally.units,
        tally.held,
        tally.extra,
        tally.drained,
        tally.wrong_time,
        tally.stream_changes
    );
    println!(
        "   GPU copy equal to the decoder's surface: {}/{}; wgpu plane views equal to the shared texture: {}/{}; decoder equal to Cisco: {}/{} (Cisco gave no picture for {})",
        tally.copy_equal,
        tally.followed,
        tally.wgpu_equal,
        tally.followed,
        tally.cisco_equal,
        tally.cisco_compared,
        tally.cisco_missing
    );
    if !source_psnr.is_empty() {
        println!(
            "   decoder against the synthetic source frames (lossy encode, a sanity check): {}",
            source_psnr.join("; ")
        );
    }
    for problem in &tally.first_problems {
        println!("   ! {problem}");
    }
    Ok(())
}

/// The decoder's output surface, for the report.
pub fn describe_picture(picture: &Picture) -> String {
    match picture {
        Picture::D3d11 {
            subresource, desc, ..
        } => format!(
            "ID3D11Texture2D {}x{}, array size {}, subresource {}, format {}, usage {}, bind flags {:#x}, misc flags {:#x}, CPU access {:#x}",
            desc.Width,
            desc.Height,
            desc.ArraySize,
            subresource,
            desc.Format.0,
            desc.Usage.0,
            desc.BindFlags,
            desc.MiscFlags,
            desc.CPUAccessFlags
        ),
        Picture::D3d12 {
            subresource, desc, ..
        } => format!(
            "ID3D12Resource, subresource {subresource}, {}",
            crate::import::describe_resource(desc)
        ),
        Picture::Memory { bytes, .. } => format!("system memory, {} bytes", bytes.len()),
    }
}

/// `stale`: one stream with each synchronisation; counts reads through
/// wgpu that do not equal the copy that preceded them.
pub fn stale(options: &Options) -> Result<()> {
    let session = Session::open(options.adapter)?;
    let path = options.stream_named("openh264-baseline-1920x1080.")?;
    let bytes = stream::read(&path)?;
    let units = stream::access_units(&bytes);
    let size = picture_size(&bytes)?;
    println!("== stale: {} through each synchronisation", path.display());
    for sync in Sync::ALL {
        let mut decoder = session.decoder(options.latency, Some(size))?;
        let shared = session.shared_picture(size)?;
        let (mut stale, mut equal, mut first) = (0, 0, None);
        for (index, unit) in units.iter().enumerate() {
            let fed = decoder.decode(unit, index as i64 * FRAME_TIME)?;
            for picture in &fed.pictures {
                let followed = session.follow(picture, &shared, sync)?;
                let diff = compare::nv12_against_nv12(&followed.wgpu, &followed.shared);
                if diff.iter().all(compare::PlaneDiff::equal) {
                    equal += 1;
                } else {
                    stale += 1;
                    first.get_or_insert(format!("AU {index}: {} / {}", diff[0], diff[1]));
                }
            }
        }
        println!(
            "-- {}: {equal} reads equal to the copy, {stale} not{}",
            sync.name(),
            first
                .map(|text| format!("; first: {text}"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

/// CPU time of this process so far, all threads, in milliseconds.
pub fn process_cpu_ms() -> f64 {
    let (mut creation, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: the pseudo handle of this process and four valid out pointers.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    if ok.is_err() {
        return 0.0;
    }
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    (ticks(kernel) + ticks(user)) as f64 / 10_000.0
}

/// `timing`: per access unit, the decoder call, the D3D11 copy (GPU
/// timestamps), and the time until the copy has finished on the GPU, on
/// the streams at full HD, 1428x1296 and 4K. No read-backs in the loop.
pub fn timing(options: &Options) -> Result<()> {
    let session = Session::open(options.adapter)?;
    println!(
        "== timing on {} ({} build), low latency {}",
        session.facts.name,
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        options.latency.name()
    );
    const PARTS: [&str; 6] = [
        "openh264-baseline-1920x1080.",
        "mf-main-1920x1080.",
        "openh264-baseline-1428x1296.",
        "mf-main-1428x1296.",
        "openh264-baseline-3840x2160.",
        "mf-main-3840x2160.",
    ];
    println!("-- the decoder on a D3D11 device, one copy into the shareable texture");
    for part in PARTS {
        let path = options.stream_named(part)?;
        let bytes = stream::read(&path)?;
        let units = stream::access_units(&bytes);
        let size = picture_size(&bytes)?;
        let mut decoder = session.decoder(options.latency, Some(size))?;
        let shared = session.shared_picture(size)?;
        let (mut decode, mut copy_gpu, mut copy_cpu, mut ready) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut decoded_on_gpu = Vec::new();
        let mut first = None;
        let cpu_start = process_cpu_ms();
        for (index, unit) in units.iter().enumerate() {
            let start = Instant::now();
            let fed = decoder.decode(unit, index as i64 * FRAME_TIME)?;
            let decoded = Instant::now();
            for picture in &fed.pictures {
                let Picture::D3d11 {
                    texture,
                    subresource,
                    ..
                } = picture
                else {
                    continue;
                };
                // The shared fence is signalled after the decode and after
                // the copy; the CPU then waits on each value with an event.
                let decoded_value = session.signal()?;
                let timer = session.d3d11.timer()?;
                session
                    .d3d11
                    .copy_region(&shared.texture, texture, *subresource, size);
                session.d3d11.stop(&timer);
                let copied_value = session.signal()?;
                session.d3d11.flush();
                let submitted = Instant::now();
                session.wait_on_cpu(decoded_value)?;
                let decode_done = Instant::now();
                session.wait_on_cpu(copied_value)?;
                let done = Instant::now();
                let ms = |a: Instant, b: Instant| (b - a).as_secs_f64() * 1000.0;
                if index == 0 {
                    first = Some((ms(start, decoded), ms(start, done)));
                    continue;
                }
                decoded_on_gpu.push(ms(start, decode_done));
                decode.push(ms(start, decoded));
                copy_cpu.push(ms(decoded, submitted));
                ready.push(ms(start, done));
                if let Some(gpu_ms) = session.d3d11.elapsed(&timer)? {
                    copy_gpu.push(gpu_ms);
                }
            }
        }
        println!(
            "-- {} ({}x{}, {} AUs; first AU: decode call {:.2} ms, ready {:.2} ms, not counted)",
            path.file_stem().unwrap_or_default().to_string_lossy(),
            size.0,
            size.1,
            units.len(),
            first.map_or(0.0, |f| f.0),
            first.map_or(0.0, |f| f.1)
        );
        println!(
            "   decode call (ProcessInput + ProcessOutput): {}",
            Spread::of(&decode)
        );
        println!(
            "   from feeding the AU to the decode finished on the GPU: {}",
            Spread::of(&decoded_on_gpu)
        );
        println!(
            "   copy on the GPU (D3D11 timestamps): {}",
            Spread::of(&copy_gpu)
        );
        println!(
            "   copy + signal + flush on the CPU: {}",
            Spread::of(&copy_cpu)
        );
        println!(
            "   from feeding the AU to the copy finished on the GPU: {}",
            Spread::of(&ready)
        );
        println!(
            "   process CPU time (all threads, includes the probe's waits) per AU, mean over the stream: {:.2} ms",
            (process_cpu_ms() - cpu_start) / units.len() as f64
        );
    }
    drop(session);
    crate::d3d12_direct::timing(options, &PARTS)
}

/// Cisco's pictures for a sequence of access units, `None` where it gave
/// none.
pub fn cisco_pictures(units: &[&[u8]]) -> Result<Vec<Option<I420>>> {
    let mut cisco = CiscoDecoder::load()?;
    units.iter().map(|unit| cisco.decode(unit)).collect()
}
