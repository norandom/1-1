//! `verify`: every stream through the VideoToolbox session, against
//! Cisco's decoder, and both planes of the decoded picture sampled through
//! wgpu: the answers of task 9.1.

use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, bail};

use crate::Options;
use crate::cisco::CiscoDecoder;
use crate::compare::{self, PlaneDiff, Spread};
use crate::metal;
use crate::stream;
use crate::vt::Session;

/// The fixtures the app's decoder tests use, relative to the probe.
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../src-tauri/src/rdp/h264/media_foundation/fixtures"
);

/// The streams of the stream directory and the git fixtures, one report
/// each.
///
/// # Errors
///
/// When no GPU is there or a stream cannot be read.
pub fn run(options: &Options) -> Result<()> {
    let gpu = metal::gpu()?;
    let streams = options.streams()?;
    if streams.is_empty() {
        println!(
            "== verify: no streams in {}, the fixtures only",
            options.streams_dir().display()
        );
    }
    for path in streams {
        verify(&path, &gpu, options.full_range)?;
    }
    let fixtures = Path::new(FIXTURES);
    for name in ["tiny-96x64.264", "tiny-136x88.264"] {
        let path = fixtures.join(name);
        if path.exists() {
            verify(&path, &gpu, options.full_range)?;
        } else {
            println!("== {name}: not found at {}", path.display());
        }
    }
    Ok(())
}

/// One stream: pictures per access unit, equality with Cisco, the planes
/// sampled through wgpu, the IOSurface IDs, the decode times.
///
/// # Errors
///
/// When the session cannot be made or a decode fails.
fn verify(path: &Path, gpu: &metal::Gpu, full_range: bool) -> Result<()> {
    let bytes = stream::read(path)?;
    let units = stream::access_units(&bytes);
    let Some(sps) = stream::first_sps(&bytes) else {
        bail!("{}: no SPS", path.display());
    };
    println!(
        "== {}: {} access units, {} level {} {}x{} (coded {}x{})",
        path.file_name().unwrap_or_default().to_string_lossy(),
        units.len(),
        sps.profile_name(),
        sps.level_idc,
        sps.width,
        sps.height,
        sps.coded_width,
        sps.coded_height
    );
    let Some(first) = units.first().copied() else {
        bail!("no access units");
    };
    let mut session = Session::new(first, full_range).context("the session")?;
    let mut cisco = CiscoDecoder::load().context("Cisco's decoder")?;
    let visible = (sps.width as usize, sps.height as usize);
    let mut decode_times: Vec<f64> = Vec::new();
    let mut pictures_per_au: Vec<u64> = Vec::new();
    let mut undelivered = 0usize;
    let mut surface_ids: Vec<Option<u32>> = Vec::new();
    let mut formats = HashSet::new();
    let mut coded_sizes = HashSet::new();
    let mut first_descriptors = None;
    let mut cisco_differing: [PlaneDiff; 3] = Default::default();
    let mut cisco_missing = 0usize;
    let mut cisco_compared = 0usize;
    let mut luma_differing = PlaneDiff::default();
    let mut chroma_differing = PlaneDiff::default();
    let mut sampled_compared = 0usize;
    let mut callback_status = 0usize;
    let mut asynchronous = 0usize;
    for (index, unit) in units.iter().enumerate() {
        let start = Instant::now();
        let decoded = session
            .decode(unit)
            .with_context(|| format!("access unit {index}"))?;
        decode_times.push(start.elapsed().as_secs_f64() * 1000.0);
        // `kVTDecodeInfo_Asynchronous`: the picture was not delivered
        // within the call.
        if decoded.info_flags & 0x4 != 0 {
            asynchronous += 1;
        }
        if decoded.status != 0 {
            callback_status += 1;
        }
        let Some(picture) = decoded.picture else {
            pictures_per_au.push(0);
            undelivered += 1;
            continue;
        };
        pictures_per_au.push(decoded.delivered);
        formats.insert(picture.pixel_format());
        coded_sizes.insert(picture.coded_size());
        // The download is the picture as bytes, what a layer that cannot
        // import it would convert.
        let downloaded = picture
            .download(visible)
            .with_context(|| format!("access unit {index}: the download"))?;
        // Cisco's picture for the same access unit.
        let cisco_picture = cisco
            .decode(unit)
            .with_context(|| format!("access unit {index}: Cisco's decode"))?;
        let Some(cisco_picture) = cisco_picture else {
            cisco_missing += 1;
            continue;
        };
        cisco_compared += 1;
        let diffs = compare::nv12_against_i420(&downloaded, &cisco_picture);
        for (whole, diff) in cisco_differing.iter_mut().zip(diffs) {
            merge(whole, &diff);
        }
        // Both planes through wgpu: what the GPU samples, against the same
        // picture's bytes.
        let (imported, report) = gpu
            .import(&picture, visible)
            .with_context(|| format!("access unit {index}: the import"))?;
        let sampled = gpu
            .sample(&imported, visible)
            .with_context(|| format!("access unit {index}: the sampling"))?;
        surface_ids.push(report.io_surface_id);
        first_descriptors.get_or_insert(report);
        let (luma, chroma) = metal::sampled_against_downloaded(&sampled, &downloaded);
        merge(&mut luma_differing, &luma);
        merge(&mut chroma_differing, &chroma);
        sampled_compared += 1;
    }
    gpu.finish();

    // Pictures per access unit.
    let with_picture = pictures_per_au.iter().filter(|count| **count > 0).count();
    let extras: u64 = pictures_per_au
        .iter()
        .map(|count| count.saturating_sub(1))
        .sum();
    println!(
        "   pictures: {with_picture} of {} access units had one in their decode call{}",
        units.len(),
        if extras > 0 {
            format!(", {extras} extra deliveries during a later call")
        } else {
            String::new()
        }
    );
    if undelivered > 0 {
        println!("   no picture for {undelivered} access units");
    }
    if asynchronous > 0 || callback_status > 0 {
        println!(
            "   decode: {asynchronous} calls flagged asynchronous, {callback_status} callbacks with a status"
        );
    }

    // What the session and the buffers say about themselves.
    println!(
        "   pixel format: session made for {}, buffers say {}",
        fourcc(session.pixel_format),
        formats
            .iter()
            .map(|format| fourcc(*format))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let sizes = coded_sizes
        .iter()
        .map(|(width, height)| format!("{width}x{height}"))
        .collect::<Vec<_>>()
        .join(", ");
    println!("   coded size: {sizes}");

    // Equality with Cisco.
    if cisco_compared == 0 {
        println!("   Cisco: decoded no picture ({} missing)", cisco_missing);
    } else {
        for plane in &cisco_differing {
            if plane.equal() {
                println!("   vs Cisco: {plane}");
            } else {
                println!("   vs Cisco: {plane} (PSNR {:.1} dB)", plane.psnr());
            }
        }
        println!(
            "   vs Cisco: {} of {cisco_compared} pictures compared, {} planes in all differ",
            cisco_compared,
            cisco_differing
                .iter()
                .filter(|plane| !plane.equal())
                .count()
        );
    }

    // The planes through wgpu.
    if sampled_compared == 0 {
        println!("   through wgpu: no picture sampled");
    } else {
        println!("   through wgpu: {luma_differing}");
        println!("   through wgpu: {chroma_differing}");
        if let Some(report) = first_descriptors
            && let Some([luma, chroma]) = report.planes
        {
            println!(
                "   plane textures: 0 = {} {}x{}, 1 = {} {}x{}, storage {}",
                luma.pixel_format,
                luma.width,
                luma.height,
                chroma.pixel_format,
                chroma.width,
                chroma.height,
                report.storage_mode
            );
        }
        let ids: HashSet<_> = surface_ids.iter().filter_map(|id| *id).collect();
        let named = surface_ids.len();
        println!(
            "   IOSurface IDs: {} distinct on {named} pictures {}",
            ids.len(),
            if ids.len() == named {
                "(one per picture, no pool)"
            } else if ids.len() < 8 {
                "(a small pool)"
            } else {
                "(a pool)"
            }
        );
    }
    println!("   decode calls: {}", Spread::of(&decode_times));
    println!();
    Ok(())
}

/// A four-character code as text: `'f420'`.
fn fourcc(value: u32) -> String {
    value
        .to_be_bytes()
        .iter()
        .map(|byte| (*byte as char).to_string())
        .collect()
}

/// Folds one picture's comparison into the stream's.
fn merge(whole: &mut PlaneDiff, diff: &PlaneDiff) {
    whole.plane = diff.plane;
    whole.samples += diff.samples;
    whole.differing += diff.differing;
    whole.max_abs = whole.max_abs.max(diff.max_abs);
    whole.squares += diff.squares;
    if let Some(first) = diff.first {
        whole.first.get_or_insert(first);
    }
}
