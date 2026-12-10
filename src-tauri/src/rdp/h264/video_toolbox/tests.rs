//! Tests of the macOS decoder (task 9.2).
//!
//! Those that need the hardware decoder make it through the hook, as the
//! connection does. VideoToolbox is part of macOS and picks its GPU
//! itself, so they run wherever the app does; the "skipped:" line of
//! `testing` is for a layer without a GPU device, which no test here
//! meets, and `ONE_ONE_REQUIRE_HW_H264=1` keeps the meaning it has on
//! Windows.
//!
//! Fixtures, so that these run without any recorded stream: the Windows
//! decoder's two small Annex B streams, made with Cisco's OpenH264 2.7.0
//! encoder (screen content, real time, constrained baseline, no skipped
//! frames) from synthetic frames that all differ. The probe of task 9.1
//! decoded both bit for bit as Cisco's decoder, so the hashes are the
//! same as the Windows decoder's (FNV-1a, 64 bits, over the Y, then U,
//! then V rows of the visible size).

use std::path::PathBuf;
use std::time::Instant;

use ironrdp_egfx::decode::{DecoderResult, Yuv420Frame};

use super::*;
use crate::rdp::h264::connection::tests::access_units;
use crate::renderer::picture::{DecoderSurface, SurfaceHandle, checked_download};
use crate::renderer::yuv::{Chroma, YuvFrame, YuvMatrix};

use testing::{SMALL, SMALL_SIZE, TINY, TINY_SIZE};

const TINY_HASHES: [u64; 8] = [
    0x9697_dec2_5530_61b3,
    0xc767_6344_4914_f8f4,
    0x41e4_886a_31b6_5bb0,
    0xc8a7_58be_e936_f544,
    0xd83f_d512_36c2_6148,
    0x1456_bfc8_7d9a_0e3d,
    0xa462_e788_1886_5ad8,
    0xb361_a3d6_ff1b_9ca8,
];

const SMALL_HASHES: [u64; 4] = [
    0x9534_ec8f_1bb3_5535,
    0xadcc_1a02_18b5_5118,
    0xd79b_4fbf_a7ab_ea06,
    0x809d_e756_5f6c_a2c4,
];

fn fnv(hash: &mut u64, bytes: impl IntoIterator<Item = u8>) {
    for byte in bytes {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

/// The fixtures' hash of a picture: Y, then U, then V, rows of the visible
/// width.
fn hash(frame: &YuvFrame) -> u64 {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let (y_stride, chroma_stride) = (frame.y_stride as usize, frame.chroma_stride as usize);
    let mut hash = 0xcbf2_9ce4_8422_2325;
    for row in 0..height {
        fnv(
            &mut hash,
            frame.y[row * y_stride..][..width].iter().copied(),
        );
    }
    match &frame.chroma {
        Chroma::Interleaved(uv) => {
            for plane in 0..2 {
                for row in 0..chroma_height {
                    let line = &uv[row * chroma_stride..][..chroma_width * 2];
                    fnv(&mut hash, line.iter().skip(plane).step_by(2).copied());
                }
            }
        }
        Chroma::Planar { u, v } => {
            for plane in [u, v] {
                for row in 0..chroma_height {
                    fnv(
                        &mut hash,
                        plane[row * chroma_stride..][..chroma_width].iter().copied(),
                    );
                }
            }
        }
    }
    hash
}

/// The decoder on this machine, made through the hook as the connection
/// makes it, or `None` with a "skipped:" line where it has none
/// ([`testing::hardware_decoder_or_skip`]).
fn decoder_or_skip() -> Option<Box<dyn PictureDecoder>> {
    let decoder = testing::hardware_decoder_or_skip()?;
    eprintln!("decoder: {}", decoder.name());
    Some(decoder)
}

/// `picture`, which must be a surface.
fn surface(picture: Picture) -> Box<dyn DecoderSurface> {
    match picture {
        Picture::Surface(surface) => surface,
        Picture::Planes(_) => panic!("a surface, not planes"),
    }
}

/// `picture`, which must be planes.
fn planes(picture: Picture) -> YuvFrame {
    match picture {
        Picture::Planes(frame) => frame,
        Picture::Surface(_) => panic!("planes, not a surface"),
    }
}

/// The hash of `surface`'s download, held to its contract.
fn downloaded(surface: &dyn DecoderSurface) -> u64 {
    hash(&checked_download(surface).expect("the surface downloads as announced"))
}

// The decision of task 9.2: the adapter is not named, and the decoder is
// made anyway, through the hook the search calls.
#[test]
fn without_a_device_no_decoder_is_made() {
    let why = match hardware_decoder(RenderAdapter::NotYet) {
        Ok(decoder) => panic!("a decoder without a device: {}", decoder.name()),
        Err(NotAvailable::VideoToolbox(why)) => why,
        Err(other) => panic!("not the macOS decoder's answer: {other:?}"),
    };
    assert_eq!(why, Unavailable::NoAdapter);
    assert_eq!(why.to_string(), "the native layer has no GPU device yet");
    // The skip rule is the hook's one reason; `ONE_ONE_REQUIRE_HW_H264=1`
    // turns every skip into a failure.
    assert!(testing::no_decoder_here(&why));
    testing::WithoutDecoder::Skip.skip("a reason");
    let required = std::panic::catch_unwind(|| testing::WithoutDecoder::Fail.skip("a reason"));
    assert!(
        required.is_err(),
        "ONE_ONE_REQUIRE_HW_H264=1 fails the skip"
    );
}

// Done-when of task 9.2 on the fixtures: one picture per access unit, each
// a surface with its IOSurface handle, announced as 136x88 in MS-RDPEGFX's
// BT.709, whose download equals Cisco's picture. All pictures held at
// once still download what they held: a retained pixel buffer is not
// recycled while its picture is alive.
#[test]
fn one_picture_per_access_unit_each_equal_to_ciscos() {
    let Some(mut decoder) = decoder_or_skip() else {
        return;
    };
    assert_eq!(decoder.name(), "VideoToolbox H.264 (hardware)");
    assert!(decoder.wait_until_ready());
    assert_eq!(decoder.output(), PictureOutput::Surfaces);
    let units = access_units(TINY);
    assert_eq!(units.len(), TINY_HASHES.len());
    let mut kept = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        let picture = decoder
            .decode(unit)
            .unwrap_or_else(|error| panic!("#{index}: {error}"));
        let surface = surface(picture);
        assert!(
            matches!(surface.handle(), Some(SurfaceHandle::IoSurface(_))),
            "#{index}"
        );
        assert_eq!(surface.visible_size(), TINY_SIZE, "#{index}");
        assert_eq!(surface.matrix(), YuvMatrix::Bt709FullRdpegfx, "#{index}");
        assert_eq!(downloaded(surface.as_ref()), TINY_HASHES[index], "#{index}");
        kept.push(surface);
    }
    // All still held: each picture keeps its own pixel buffer.
    for (index, surface) in kept.iter().enumerate() {
        assert_eq!(
            downloaded(surface.as_ref()),
            TINY_HASHES[index],
            "#{index} again"
        );
    }
}

// A resolution change sends other parameter sets: the session is made
// anew for them, and the pictures of the old one live on with their pixel
// buffers, which still download what they held. Back at the first size,
// its first access unit makes the session anew again.
#[test]
fn a_resolution_change_remakes_the_session_and_the_old_pictures_live_on() {
    let Some(mut decoder) = decoder_or_skip() else {
        return;
    };
    let (tiny, small) = (access_units(TINY), access_units(SMALL));
    let before: Vec<_> = tiny[..4]
        .iter()
        .map(|unit| surface(decoder.decode(unit).expect("a picture")))
        .collect();
    let after: Vec<_> = small
        .iter()
        .map(|unit| surface(decoder.decode(unit).expect("a picture")))
        .collect();
    for (index, surface) in after.iter().enumerate() {
        assert_eq!(surface.visible_size(), SMALL_SIZE, "#{index}");
        assert_eq!(
            downloaded(surface.as_ref()),
            SMALL_HASHES[index],
            "#{index}"
        );
    }
    for (index, surface) in before.iter().enumerate() {
        assert_eq!(surface.visible_size(), TINY_SIZE, "old #{index}");
        assert_eq!(
            downloaded(surface.as_ref()),
            TINY_HASHES[index],
            "old #{index}"
        );
    }
    let again = surface(decoder.decode(tiny[0]).expect("a picture"));
    assert_eq!(downloaded(again.as_ref()), TINY_HASHES[0]);
}

// `use_planes` answers planes, and the decoder hands over planes from then
// on, also after a reset. The reset ends the session: the host starts
// again with an IDR picture, so a P picture before it, whose access unit
// carries no parameter sets, is an error; from the next IDR picture on,
// one picture per access unit again. A surface handed over before still
// downloads.
#[test]
fn planes_for_good_after_use_planes_and_across_a_reset() {
    let Some(mut decoder) = decoder_or_skip() else {
        return;
    };
    let units = access_units(TINY);
    let first = surface(decoder.decode(units[0]).expect("a picture"));
    assert_eq!(decoder.use_planes(), PictureOutput::Planes);
    assert_eq!(decoder.output(), PictureOutput::Planes);
    for (index, unit) in units.iter().enumerate().take(3).skip(1) {
        let frame = planes(decoder.decode(unit).expect("a picture"));
        assert_eq!(frame.matrix, YuvMatrix::Bt709FullRdpegfx);
        assert_eq!(frame.visible(), TINY_SIZE);
        assert_eq!(hash(&frame), TINY_HASHES[index], "#{index}");
    }
    decoder.reset();
    assert_eq!(decoder.output(), PictureOutput::Planes, "after the reset");
    assert!(decoder.wait_until_ready());
    match decoder.decode(units[3]) {
        Ok(_) => {
            panic!("#3, a P picture, decoded after the reset: the decoder kept its parameter sets")
        }
        Err(error) => assert!(
            error
                .to_string()
                .contains("no parameter sets before the first picture"),
            "{error}"
        ),
    }
    for (index, unit) in units.iter().enumerate().skip(4) {
        let frame = planes(decoder.decode(unit).expect("a picture"));
        assert_eq!(hash(&frame), TINY_HASHES[index], "#{index} after the reset");
    }
    assert_eq!(downloaded(first.as_ref()), TINY_HASHES[0]);
}

// An access unit that yields no picture is a decoder failure, never a
// silent skip: an empty access unit (after which the decoder goes on with
// the next one), and the parameter sets of an IDR picture without its
// slices.
#[test]
fn an_access_unit_without_a_picture_is_an_error() {
    let Some(mut decoder) = decoder_or_skip() else {
        return;
    };
    let no_picture = |result: DecoderResult<Picture>| match result {
        Ok(_) => panic!("a picture"),
        Err(error) => error.to_string(),
    };
    let units = access_units(TINY);
    let picture = surface(decoder.decode(units[0]).expect("the IDR picture"));
    assert_eq!(downloaded(picture.as_ref()), TINY_HASHES[0]);
    let error = no_picture(decoder.decode(&[]));
    assert!(error.contains("the hardware H.264 decode"), "{error}");
    let frame = surface(decoder.decode(units[1]).expect("a picture"));
    assert_eq!(
        downloaded(frame.as_ref()),
        TINY_HASHES[1],
        "the decoder goes on"
    );

    let idr = units[0];
    let slice = (0..idr.len() - 4)
        .find(|&at| idr[at..at + 3] == [0, 0, 1] && idr[at + 3] & 0x1f == 5)
        .expect("an IDR slice");
    let error = no_picture(decoder.decode(&idr[..slice]));
    assert!(error.contains("no picture for the access unit"), "{error}");
}

// A surface keeps what it needs: after its decoder is gone it still
// downloads, on another thread, and is dropped there, as the render
// thread drops pictures.
#[test]
fn a_surface_outlives_its_decoder() {
    let Some(mut decoder) = decoder_or_skip() else {
        return;
    };
    let surfaces: Vec<_> = access_units(TINY)[..3]
        .iter()
        .map(|unit| surface(decoder.decode(unit).expect("a picture")))
        .collect();
    drop(decoder);
    let hashes = std::thread::spawn(move || {
        let hashes: Vec<u64> = surfaces
            .iter()
            .map(|surface| downloaded(surface.as_ref()))
            .collect();
        drop(surfaces);
        hashes
    })
    .join()
    .expect("the other thread downloads");
    assert_eq!(hashes, TINY_HASHES[..3]);
}

/// The first plane of `frame` that differs from `reference`, `None` when
/// they are equal on every plane.
fn difference(frame: &YuvFrame, reference: &Yuv420Frame) -> Option<String> {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let y_stride = frame.y_stride as usize;
    for row in 0..height {
        if reference.luma_row(row) != Some(&frame.y[row * y_stride..][..width]) {
            return Some(format!("luma row {row}"));
        }
    }
    let Chroma::Interleaved(uv) = &frame.chroma else {
        return Some("planar chroma".to_owned());
    };
    let chroma_width = width.div_ceil(2);
    for row in 0..height.div_ceil(2) {
        let line = &uv[row * frame.chroma_stride as usize..][..chroma_width * 2];
        let u: Vec<u8> = line.iter().step_by(2).copied().collect();
        let v: Vec<u8> = line.iter().skip(1).step_by(2).copied().collect();
        if reference.u_row(row) != Some(&u[..]) {
            return Some(format!("U row {row}"));
        }
        if reference.v_row(row) != Some(&v[..]) {
            return Some(format!("V row {row}"));
        }
    }
    None
}

/// Done-when of task 9.2 on streams: every `.264` file in
/// `ONE_ONE_H264_STREAMS` (raw Annex B, one access unit per frame, no
/// B-frames), or the file `ONE_ONE_H264_STREAM`, decodes one picture per
/// access unit, each equal to Cisco's picture for the same access unit on
/// every plane: the first half as surfaces through their download, the
/// second half as planes after `use_planes`. Cisco's library is the one
/// installed for the app (Settings), or in `ONE_ONE_APP_DATA`'s `openh264`
/// folder, as the Windows decoder's stream test finds it. The probe of
/// task 9.1 wrote such streams with its `encode` command.
#[test]
#[ignore = "needs Cisco's library and H.264 streams"]
fn every_picture_of_the_streams_equals_ciscos() {
    use crate::rdp::h264::cisco::CiscoOpenH264;
    use crate::rdp::h264::connection::{cisco_decoder, load_openh264};

    let mut streams = Vec::new();
    if let Ok(file) = std::env::var("ONE_ONE_H264_STREAM") {
        streams.push(PathBuf::from(file));
    }
    if let Ok(directory) = std::env::var("ONE_ONE_H264_STREAMS") {
        let mut found: Vec<_> = std::fs::read_dir(&directory)
            .expect("stream directory")
            .map(|entry| entry.expect("a directory entry").path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "264"))
            .collect();
        found.sort();
        streams.extend(found);
    }
    assert!(!streams.is_empty(), "no stream given");
    let app_data = std::env::var_os("ONE_ONE_APP_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::data_dir().expect("data dir").join("com.drift.app"));
    let median = |mut times: Vec<f64>| {
        times.sort_by(f64::total_cmp);
        times[times.len() / 2]
    };

    for path in streams {
        let name = path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let stream = std::fs::read(&path).expect("a readable stream");
        let units = access_units(&stream);
        let mut decoder = testing::hardware_decoder_or_skip().expect("the system decoder");
        let mut cisco = cisco_decoder(CiscoOpenH264::for_app(&app_data).status(), load_openh264)
            .expect("Cisco's library installed for the app")
            .decoder;
        let half = units.len() / 2;
        let (mut surfaces, mut planes_given, mut equal) = (0, 0, 0);
        let mut first_difference = None;
        let (mut decode_ms, mut download_ms, mut size) = (Vec::new(), Vec::new(), (0, 0));
        for (index, unit) in units.iter().enumerate() {
            if index == half {
                assert_eq!(decoder.use_planes(), PictureOutput::Planes);
            }
            let started = Instant::now();
            let picture = decoder
                .decode(unit)
                .unwrap_or_else(|error| panic!("{name} #{index}: {error}"));
            decode_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            let frame = match picture {
                Picture::Surface(surface) => {
                    surfaces += 1;
                    let started = Instant::now();
                    let frame = checked_download(surface.as_ref())
                        .unwrap_or_else(|error| panic!("{name} #{index}: {error}"));
                    download_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                    frame
                }
                Picture::Planes(frame) => {
                    planes_given += 1;
                    frame
                }
            };
            size = (frame.width, frame.height);
            let reference = cisco
                .decode_yuv420(unit)
                .unwrap_or_else(|error| panic!("{name} #{index}: Cisco: {error}"));
            match difference(&frame, &reference) {
                None => equal += 1,
                Some(difference) => {
                    first_difference.get_or_insert(format!("#{index}: {difference}"));
                }
            }
        }
        let pictures = surfaces + planes_given;
        eprintln!(
            "{name}: {}x{}, {} access units, {pictures} pictures ({surfaces} surfaces, \
             {planes_given} planes), {equal} equal to Cisco{}; first decode {:.1} ms, p50 \
             decode {:.2} ms, p50 download {:.2} ms",
            size.0,
            size.1,
            units.len(),
            first_difference
                .as_deref()
                .map_or(String::new(), |first| format!(", first difference {first}")),
            decode_ms[0],
            median(decode_ms.clone()),
            median(download_ms),
        );
        assert_eq!(pictures, units.len(), "{name}: one picture per access unit");
        assert_eq!(equal, units.len(), "{name}: {first_difference:?}");
    }
}
