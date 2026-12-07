//! `encode`: writes the synthetic test streams (raw Annex B `.264`, one
//! access unit per frame, no B-frames) and prints what is in them.

use std::fmt::Write as _;

use anyhow::{Context, Result};

use crate::Options;
use crate::cisco::{self, CiscoStreamSettings};
use crate::mf_encode::{EncoderSettings, H264Profile, MfEncoder};
use crate::stream::{self, I420};

/// Frames per stream; an IDR at 0 and at `INTRA_PERIOD`.
pub const FRAMES: usize = 120;
pub const INTRA_PERIOD: usize = 60;

#[derive(Clone, Copy, Debug)]
enum Encoder {
    Cisco {
        slice_bytes: Option<u32>,
    },
    Microsoft {
        profile: H264Profile,
        rows_per_slice: Option<u32>,
    },
}

struct Plan {
    name: &'static str,
    size: (usize, usize),
    encoder: Encoder,
}

const PLANS: &[Plan] = &[
    Plan {
        name: "openh264-baseline-1920x1080",
        size: (1920, 1080),
        encoder: Encoder::Cisco { slice_bytes: None },
    },
    Plan {
        name: "openh264-baseline-1920x1080-slices",
        size: (1920, 1080),
        encoder: Encoder::Cisco {
            slice_bytes: Some(4000),
        },
    },
    Plan {
        name: "openh264-baseline-1428x1296",
        size: (1428, 1296),
        encoder: Encoder::Cisco { slice_bytes: None },
    },
    Plan {
        name: "openh264-baseline-1366x768",
        size: (1366, 768),
        encoder: Encoder::Cisco { slice_bytes: None },
    },
    Plan {
        name: "openh264-baseline-3840x2160",
        size: (3840, 2160),
        encoder: Encoder::Cisco { slice_bytes: None },
    },
    Plan {
        name: "mf-baseline-1920x1080",
        size: (1920, 1080),
        encoder: Encoder::Microsoft {
            profile: H264Profile::Baseline,
            rows_per_slice: None,
        },
    },
    Plan {
        name: "mf-main-1920x1080",
        size: (1920, 1080),
        encoder: Encoder::Microsoft {
            profile: H264Profile::Main,
            rows_per_slice: None,
        },
    },
    Plan {
        name: "mf-high-1920x1080-slices",
        size: (1920, 1080),
        encoder: Encoder::Microsoft {
            profile: H264Profile::High,
            rows_per_slice: Some(17),
        },
    },
    Plan {
        name: "mf-main-1428x1296",
        size: (1428, 1296),
        encoder: Encoder::Microsoft {
            profile: H264Profile::Main,
            rows_per_slice: None,
        },
    },
    Plan {
        name: "mf-main-1366x768",
        size: (1366, 768),
        encoder: Encoder::Microsoft {
            profile: H264Profile::Main,
            rows_per_slice: None,
        },
    },
    Plan {
        name: "mf-main-3840x2160",
        size: (3840, 2160),
        encoder: Encoder::Microsoft {
            profile: H264Profile::Main,
            rows_per_slice: None,
        },
    },
];

fn bitrate((width, height): (usize, usize)) -> u32 {
    // About 4 bits per pixel per second at 60 frames: a sharp picture.
    (width * height * 4).min(40_000_000) as u32
}

fn frames((width, height): (usize, usize)) -> impl Iterator<Item = I420> {
    (0..FRAMES).map(move |index| stream::synthetic(width, height, index))
}

pub fn run(options: &Options) -> Result<()> {
    println!(
        "== encode: synthetic streams into {}",
        options.streams_dir().display()
    );
    for plan in PLANS {
        if options
            .filter
            .as_ref()
            .is_some_and(|filter| !plan.name.contains(filter.as_str()))
        {
            continue;
        }
        let (units, notes) = match plan.encoder {
            Encoder::Cisco { slice_bytes } => (
                cisco::encode(
                    frames(plan.size),
                    CiscoStreamSettings {
                        intra_period: INTRA_PERIOD as u32,
                        max_slice_bytes: slice_bytes,
                        bitrate_bps: bitrate(plan.size),
                    },
                )
                .with_context(|| plan.name)?,
                vec!["Cisco OpenH264 2.7.0, screen content real time, rate control bitrate, no skipped frames".to_owned()],
            ),
            Encoder::Microsoft {
                profile,
                rows_per_slice,
            } => encode_microsoft(plan, profile, rows_per_slice).with_context(|| plan.name)?,
        };
        let stream: Vec<u8> = units.concat();
        let path = options.streams_dir().join(format!("{}.264", plan.name));
        std::fs::write(&path, &stream).with_context(|| format!("write {}", path.display()))?;
        let line = describe(plan.name, &stream, units.len(), &notes);
        println!("{line}");
        std::fs::write(path.with_extension("txt"), &line)?;
    }
    // The manifest lists every stream in the directory, also those written
    // by an earlier, filtered run.
    let mut manifest = String::new();
    let mut notes: Vec<_> = std::fs::read_dir(options.streams_dir())?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension().is_some_and(|extension| extension == "txt")
                && path.file_stem().is_some_and(|stem| stem != "manifest")
        })
        .collect();
    notes.sort();
    for path in notes {
        writeln!(manifest, "{}", std::fs::read_to_string(&path)?.trim_end())?;
    }
    std::fs::write(options.streams_dir().join("manifest.txt"), manifest)?;
    Ok(())
}

fn encode_microsoft(
    plan: &Plan,
    profile: H264Profile,
    rows_per_slice: Option<u32>,
) -> Result<(Vec<Vec<u8>>, Vec<String>)> {
    let (width, height) = plan.size;
    let mut encoder = MfEncoder::new(
        (width as u32, height as u32),
        EncoderSettings {
            profile,
            bitrate_bps: bitrate(plan.size),
            gop: INTRA_PERIOD as u32,
            rows_per_slice,
        },
    )?;
    let mut units = Vec::new();
    for (index, frame) in frames(plan.size).enumerate() {
        if index > 0 && index % INTRA_PERIOD == 0 {
            encoder.force_key_frame();
        }
        units.extend(encoder.encode(&frame.to_nv12_bytes(), index)?);
    }
    units.extend(encoder.drain()?);
    let mut notes = vec![format!(
        "Microsoft H.264 encoder MFT (software), {}",
        profile.name()
    )];
    notes.extend(encoder.notes);
    Ok((units, notes))
}

/// One line per stream for the manifest and the report.
pub fn describe(name: &str, stream: &[u8], encoder_outputs: usize, notes: &[String]) -> String {
    let units = stream::access_units(stream);
    let idr: Vec<usize> = units
        .iter()
        .enumerate()
        .filter(|(_, unit)| stream::is_idr(unit))
        .map(|(index, _)| index)
        .collect();
    let slices: Vec<usize> = units.iter().map(|unit| stream::slice_count(unit)).collect();
    let sps = stream::first_sps(stream);
    let sps_text = sps.map_or_else(
        || "no SPS".to_owned(),
        |sps| {
            format!(
                "{} level {} {}x{} (coded {}x{}), refs {}, poc type {}, VUI {}, max_num_reorder_frames {:?}, max_dec_frame_buffering {:?}",
                sps.profile_name(),
                sps.level_idc,
                sps.width,
                sps.height,
                sps.coded_width,
                sps.coded_height,
                sps.max_num_ref_frames,
                sps.pic_order_cnt_type,
                sps.vui,
                sps.max_num_reorder_frames,
                sps.max_dec_frame_buffering
            )
        },
    );
    format!(
        "{name}: {} bytes, {} access units ({} encoder outputs), IDR at {:?}, slices per AU {}..{}, first AU NAL types {:?}; {sps_text}; {}",
        stream.len(),
        units.len(),
        encoder_outputs,
        idr,
        slices.iter().min().copied().unwrap_or(0),
        slices.iter().max().copied().unwrap_or(0),
        units
            .first()
            .map(|unit| stream::nal_types(unit))
            .unwrap_or_default(),
        notes.join("; ")
    )
}
