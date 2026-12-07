//! Tests of the Windows decoder (task 8.2).
//!
//! Those that need the hardware decoder make it on the first hardware
//! adapter that has one, and print a "skipped:" line and pass only where the
//! machine has none (`testing::no_decoder_here`): CI's Windows runners have
//! only the software adapter, so there they prove nothing. Any other reason
//! the decoder is not made fails them, and `ONE_ONE_REQUIRE_HW_H264=1` turns
//! every skip into a failure. The others (the software adapter, unnamed
//! adapters, the seats, the pool's bookkeeping, the import table) run
//! everywhere on Windows.
//!
//! The seat counts (`live_decoders`) are per process, and several tests
//! assert them: they rely on nextest running each test in a process of its
//! own, the gate here. Under `cargo test`, which runs tests on threads of
//! one process, a decoder of a test running beside them can move the counts.
//!
//! Fixtures, so that these run without any recorded stream: two small
//! Annex B streams made with Cisco's OpenH264 2.7.0 encoder (screen content,
//! real time, constrained baseline, no skipped frames) from synthetic frames
//! that all differ: `tiny-136x88.264`, 8 access units with IDR pictures at 0
//! and 4, coded 144x96 and cropped; `tiny-96x64.264`, 4 access units with an
//! IDR picture at 0. The hashes are those of the pictures Cisco's 2.7.0
//! decoder gives for them (FNV-1a, 64 bits, over the Y, then U, then V rows
//! of the visible size).

use std::path::PathBuf;
use std::sync::Barrier;
use std::time::Instant;

use ironrdp_egfx::decode::Yuv420Frame;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_UNSUPPORTED;

use super::*;
use crate::rdp::h264::connection::tests::access_units;
use crate::renderer::picture::{DecoderSurface, SurfaceHandle, checked_download};
use crate::renderer::yuv::{Chroma, YuvFrame, YuvMatrix};

const TINY: &[u8] = include_bytes!("fixtures/tiny-136x88.264");
const TINY_SIZE: PictureSize = PictureSize {
    width: 136,
    height: 88,
};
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

const SMALL: &[u8] = include_bytes!("fixtures/tiny-96x64.264");
const SMALL_SIZE: PictureSize = PictureSize {
    width: 96,
    height: 64,
};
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

/// The decoder on this machine's hardware, or `None` with a "skipped:" line
/// where it has none ([`testing::hardware_decoder_or_skip`]: any other
/// reason fails the test, and so does a skip with `ONE_ONE_REQUIRE_HW_H264=1`).
fn decoder_or_skip() -> Option<Decoder> {
    let (_, decoder) = testing::hardware_decoder_or_skip()?;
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

// Done-when of task 8.2: creation fails cleanly on the software adapter.
// WARP makes no D3D11 device with video support (DXGI_ERROR_UNSUPPORTED in
// the probe); should it make one, it lists no H.264 profile. Either way the
// hook says "not available" with a reason and keeps no seat. Runs in CI.
#[test]
fn creation_fails_cleanly_on_the_software_adapter() {
    let warp = testing::software_adapter();
    let before = live_decoders();
    let why = match hardware_decoder(RenderAdapter::Luid(warp.luid)) {
        Ok(decoder) => panic!("{} made a decoder: {}", warp.name, decoder.name()),
        Err(NotAvailable::MediaFoundation(why)) => why,
        Err(other) => panic!("not the Windows decoder's answer: {other:?}"),
    };
    eprintln!("{}: {why}", warp.name);
    assert!(
        matches!(why, Unavailable::NoVideoDevice(failure) if failure.code() == DXGI_ERROR_UNSUPPORTED)
            || why == Unavailable::NoH264Profile,
        "{why:?}"
    );
    assert!(
        why.to_string().starts_with("the render adapter has no"),
        "{why}"
    );
    assert_eq!(live_decoders(), before, "the seat is free again");
}

// Without an adapter the layer could name, nothing is made.
#[test]
fn without_a_named_adapter_nothing_is_made() {
    for (adapter, expected, text) in [
        (
            RenderAdapter::NotYet,
            Unavailable::NoAdapter,
            "the native layer has no GPU device yet",
        ),
        (
            RenderAdapter::Unnamed,
            Unavailable::UnnamedAdapter,
            "the render adapter's LUID is not known",
        ),
    ] {
        let why = hardware_decoder(adapter).err();
        assert_eq!(
            why,
            Some(NotAvailable::MediaFoundation(expected)),
            "{adapter:?}"
        );
        assert_eq!(expected.to_string(), text);
        assert_eq!(live_decoders(), 0, "{adapter:?}");
    }
}

// "None free": past the maximum no decoder is made, before any device; a
// seat given back is taken again.
#[test]
fn no_decoder_is_free_once_every_seat_is_taken() {
    static TWO: Seats = Seats::new(2);
    let first = TWO.take().expect("a first seat");
    let second = TWO.take().expect("a second seat");
    assert!(TWO.take().is_none(), "two at most");
    drop(first);
    let third = TWO.take().expect("the seat given back");
    assert_eq!(TWO.taken(), 2);
    drop((second, third));
    assert_eq!(TWO.taken(), 0);

    let taken: Vec<Seat> = (0..MAX_DECODERS).map_while(|_| SEATS.take()).collect();
    assert_eq!(taken.len(), MAX_DECODERS);
    let warp = testing::software_adapter();
    assert_eq!(
        hardware_decoder(RenderAdapter::Luid(warp.luid)).err(),
        Some(NotAvailable::MediaFoundation(Unavailable::NoneFree))
    );
    drop(taken);
    assert_eq!(live_decoders(), 0);
    assert_eq!(
        Unavailable::NoneFree.to_string(),
        "8 hardware H.264 decoders are in use already"
    );
}

// Done-when of task 8.2 on the fixtures: one picture per access unit, each
// a surface of the pool with the shared handle, announced as 136x88 in
// MS-RDPEGFX's BT.709, whose download equals Cisco's picture.
#[test]
fn one_picture_per_access_unit_each_equal_to_ciscos() {
    let Some(mut decoder) = decoder_or_skip() else {
        return;
    };
    assert!(decoder.name().contains("(hardware, "), "{}", decoder.name());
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
            matches!(surface.handle(), Some(SurfaceHandle::SharedNv12(_))),
            "#{index}"
        );
        assert_eq!(surface.visible_size(), TINY_SIZE, "#{index}");
        assert_eq!(surface.matrix(), YuvMatrix::Bt709FullRdpegfx, "#{index}");
        assert_eq!(downloaded(surface.as_ref()), TINY_HASHES[index], "#{index}");
        kept.push(surface);
    }
    // All still held: each picture has a texture of its own.
    assert_eq!(decoder.pool_counts(), Some((units.len(), units.len())));
    for (index, surface) in kept.iter().enumerate() {
        assert_eq!(
            downloaded(surface.as_ref()),
            TINY_HASHES[index],
            "#{index} again"
        );
    }
    drop(kept);
    assert_eq!(decoder.pool_counts(), Some((units.len(), 0)), "all back");
}

// Each surface waits for the next value of the decoder's one shared fence,
// signalled after its copy: 1, 2, 3, … one per picture copied. The fence,
// opened from the surface's shared handle as the layer will open it, has
// completed that value once the picture downloads (the download comes after
// the signal on the same device), and never more than the last one
// signalled.
#[test]
fn each_surface_waits_for_the_next_value_of_one_shared_fence() {
    let Some(mut decoder) = decoder_or_skip() else {
        return;
    };
    let units = access_units(TINY);
    let mut values = Vec::new();
    let mut kept = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        let surface = surface(decoder.decode(unit).expect("a picture"));
        let Some(SurfaceHandle::SharedNv12(shared)) = surface.handle() else {
            panic!("#{index}: a shared NV12 handle");
        };
        let ready = shared.ready();
        assert_eq!(downloaded(surface.as_ref()), TINY_HASHES[index], "#{index}");
        let completed = decoder
            .device
            .completed(ready.fence())
            .expect("the shared fence opens");
        assert!(
            (ready.value()..=index as u64 + 1).contains(&completed),
            "#{index}: completed {completed}, the picture waits for {}",
            ready.value()
        );
        values.push(ready.value());
        kept.push(surface);
    }
    let expected: Vec<u64> = (1..=units.len() as u64).collect();
    assert_eq!(values, expected, "one more per picture");
    let fence = |surface: &dyn DecoderSurface| match surface.handle() {
        Some(SurfaceHandle::SharedNv12(shared)) => std::ptr::from_ref(shared.ready().fence()),
        _ => std::ptr::null(),
    };
    assert!(
        kept.iter()
            .all(|surface| fence(surface.as_ref()) == fence(kept[0].as_ref())),
        "one fence for every picture"
    );
}

// The only reasons a hardware test may skip for are those that say the
// machine has no hardware decoder; `ONE_ONE_REQUIRE_HW_H264=1` fails even
// those.
#[test]
fn hardware_tests_skip_only_where_there_is_no_hardware_decoder() {
    use windows::Win32::Foundation::E_FAIL;

    let failure = |code| com::Failure::new("a step", code);
    for skips in [
        Unavailable::NoVideoDevice(failure(DXGI_ERROR_UNSUPPORTED)),
        Unavailable::NoH264Profile,
        Unavailable::NoSharedNv12,
        Unavailable::NoDecoder(failure(E_FAIL)),
        Unavailable::NoMediaFoundation(failure(E_FAIL)),
    ] {
        assert!(testing::no_decoder_here(&skips), "{skips:?}");
    }
    for fails in [
        Unavailable::NoVideoDevice(failure(E_FAIL)),
        Unavailable::LowLatency,
        Unavailable::DeviceRefused(failure(E_FAIL)),
        Unavailable::NotAccelerated,
        Unavailable::Asynchronous,
        Unavailable::Setup(failure(E_FAIL)),
        Unavailable::Startup(failure(E_FAIL)),
        Unavailable::NoneFree,
        Unavailable::Apartment,
        Unavailable::AdapterGone(failure(E_FAIL)),
    ] {
        assert!(!testing::no_decoder_here(&fails), "{fails:?}");
    }
    testing::WithoutDecoder::Skip.skip("a reason");
    let required = std::panic::catch_unwind(|| testing::WithoutDecoder::Fail.skip("a reason"));
    assert!(
        required.is_err(),
        "ONE_ONE_REQUIRE_HW_H264=1 fails the skip"
    );
}

// A resolution change makes a new pool; the old one lives on with its
// surfaces, which still download what they held.
#[test]
fn a_new_size_makes_a_new_pool_and_the_old_lives_with_its_surfaces() {
    let Some(mut decoder) = decoder_or_skip() else {
        return;
    };
    let (tiny, small) = (access_units(TINY), access_units(SMALL));
    let before: Vec<_> = tiny[..4]
        .iter()
        .map(|unit| surface(decoder.decode(unit).expect("a picture")))
        .collect();
    assert_eq!(decoder.pool_counts(), Some((4, 4)));
    let after: Vec<_> = small
        .iter()
        .map(|unit| surface(decoder.decode(unit).expect("a picture")))
        .collect();
    assert_eq!(decoder.pool_counts(), Some((4, 4)), "the new pool's counts");
    for (index, surface) in after.iter().enumerate() {
        assert_eq!(surface.visible_size(), SMALL_SIZE);
        assert_eq!(
            downloaded(surface.as_ref()),
            SMALL_HASHES[index],
            "#{index}"
        );
    }
    for (index, surface) in before.iter().enumerate() {
        assert_eq!(surface.visible_size(), TINY_SIZE);
        assert_eq!(
            downloaded(surface.as_ref()),
            TINY_HASHES[index],
            "old #{index}"
        );
    }
    // Back to the first size from its first access unit.
    let again = surface(decoder.decode(tiny[0]).expect("a picture"));
    assert_eq!(downloaded(again.as_ref()), TINY_HASHES[0]);
    assert_eq!(
        decoder.pool_counts(),
        Some((1, 1)),
        "a pool of its own again"
    );
}

// The decided behaviour of a full pool: no wait and no failure, the picture
// goes as planes; a dropped surface's texture is lent again without making
// another.
#[test]
fn a_full_pool_hands_over_planes_and_takes_back_dropped_surfaces() {
    let Some(mut decoder) = decoder_or_skip() else {
        return;
    };
    let units = access_units(TINY);
    let mut held = Vec::new();
    // The fixture over and over: it starts with an IDR picture.
    for count in 0..pool::MAX_TEXTURES {
        let index = count % units.len();
        let surface = surface(decoder.decode(units[index]).expect("a picture"));
        assert_eq!(downloaded(surface.as_ref()), TINY_HASHES[index], "#{count}");
        held.push(surface);
    }
    let full = (pool::MAX_TEXTURES, pool::MAX_TEXTURES);
    assert_eq!(decoder.pool_counts(), Some(full));

    let index = pool::MAX_TEXTURES % units.len();
    let frame = planes(decoder.decode(units[index]).expect("a picture"));
    assert_eq!(
        hash(&frame),
        TINY_HASHES[index],
        "the planes of a full pool"
    );
    assert_eq!(frame.visible(), TINY_SIZE);
    assert_eq!(
        decoder.pool_misses,
        PoolMisses {
            full: 1,
            failed: 0,
            paused: 0
        }
    );
    assert_eq!(decoder.pool_counts(), Some(full));

    drop(held.remove(0));
    assert_eq!(
        decoder.pool_counts(),
        Some((pool::MAX_TEXTURES, pool::MAX_TEXTURES - 1))
    );
    let index = (index + 1) % units.len();
    let next = surface(decoder.decode(units[index]).expect("a picture"));
    assert_eq!(downloaded(next.as_ref()), TINY_HASHES[index]);
    assert_eq!(decoder.pool_counts(), Some(full), "no texture made");
    drop((held, next));
    assert_eq!(
        decoder.pool_counts(),
        Some((pool::MAX_TEXTURES, 0)),
        "all back"
    );
    assert_eq!(
        decoder.pool_misses,
        PoolMisses {
            full: 1,
            failed: 0,
            paused: 0
        }
    );
}

// `use_planes` answers planes, and the decoder hands over planes from then
// on, also after a reset. The reset flushes the decoder: it drops its
// reference pictures, so the P picture that follows the ones decoded before
// gives no picture (an error), where without the flush it decodes as
// Cisco's; from the next IDR picture on, one picture per access unit again.
// A surface handed over before still downloads.
#[test]
fn planes_for_good_after_use_planes_and_across_a_reset() {
    let Some(mut decoder) = decoder_or_skip() else {
        return;
    };
    let units = access_units(TINY);
    let first = surface(decoder.decode(units[0]).expect("a picture"));
    assert_eq!(decoder.use_planes(), PictureOutput::Planes);
    assert_eq!(decoder.output(), PictureOutput::Planes);
    assert_eq!(decoder.pool_counts(), None, "no pool for planes");
    for (index, unit) in units.iter().enumerate().take(3).skip(1) {
        let frame = planes(decoder.decode(unit).expect("a picture"));
        assert_eq!(frame.matrix, YuvMatrix::Bt709FullRdpegfx);
        assert_eq!(hash(&frame), TINY_HASHES[index], "#{index}");
    }
    decoder.reset();
    assert_eq!(decoder.output(), PictureOutput::Planes, "after the reset");
    assert!(decoder.wait_until_ready());
    match decoder.decode(units[3]) {
        Ok(_) => {
            panic!("#3, a P picture, decoded after the reset: the decoder kept its references")
        }
        Err(error) => assert!(
            error.to_string().contains("no picture for the access unit"),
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
// slices. (After the latter this decoder gave no picture for the IDR access
// unit that followed either, then one per access unit again; RDP sends no
// update without a picture.)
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
    let error = no_picture(decoder.decode(&[]));
    assert!(error.contains("no picture for the access unit"), "{error}");
    let idr = units[0];
    let picture = surface(decoder.decode(idr).expect("the IDR picture"));
    assert_eq!(downloaded(picture.as_ref()), TINY_HASHES[0]);

    let slice = (0..idr.len() - 4)
        .find(|&at| idr[at..at + 3] == [0, 0, 1] && idr[at + 3] & 0x1f == 5)
        .expect("an IDR slice");
    let error = no_picture(decoder.decode(&idr[..slice]));
    assert!(error.contains("no picture for the access unit"), "{error}");
}

// A surface keeps what it needs: after its decoder is gone (its seat free
// again) it still downloads, on another thread, and is dropped there, as
// the render thread drops pictures.
#[test]
fn a_surface_outlives_its_decoder() {
    let Some(mut decoder) = decoder_or_skip() else {
        return;
    };
    let surfaces: Vec<_> = access_units(TINY)[..3]
        .iter()
        .map(|unit| surface(decoder.decode(unit).expect("a picture")))
        .collect();
    assert_eq!(live_decoders(), 1);
    drop(decoder);
    assert_eq!(live_decoders(), 0, "the decoder is gone");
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

// A download on one thread while the decoder, moved to another, decodes
// into other textures of the same pool and device: every picture is
// Cisco's. Nothing here depends on how the two threads interleave; each
// does all its work whatever the other does.
#[test]
fn a_download_on_one_thread_while_another_decodes() {
    let Some(mut decoder) = decoder_or_skip() else {
        return;
    };
    let units = access_units(TINY);
    let first = surface(decoder.decode(units[0]).expect("a picture"));
    let start = Barrier::new(2);
    let (downloads, decoded) = std::thread::scope(|scope| {
        let decoding = scope.spawn(|| {
            start.wait();
            let mut decoded = Vec::new();
            for _ in 0..4 {
                for (index, unit) in units.iter().enumerate() {
                    let surface = surface(decoder.decode(unit).expect("a picture"));
                    decoded.push((index, downloaded(surface.as_ref())));
                }
            }
            decoded
        });
        start.wait();
        let downloads: Vec<u64> = (0..32).map(|_| downloaded(first.as_ref())).collect();
        (downloads, decoding.join().expect("the decoding thread"))
    });
    assert!(downloads.iter().all(|&hash| hash == TINY_HASHES[0]));
    assert_eq!(decoded.len(), 4 * units.len());
    for (index, hash) in decoded {
        assert_eq!(hash, TINY_HASHES[index], "#{index}");
    }
}

/// The DLLs the PE image `image` imports at load time, lower case; `None`
/// when it is not a PE32+ image this reads.
fn imported_dlls(image: &[u8]) -> Option<Vec<String>> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(image.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(image.get(at..at + 4)?.try_into().ok()?));
    let pe = u32_at(0x3c)? as usize;
    if image.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let sections = usize::from(u16_at(pe + 6)?);
    let optional = pe + 24;
    if u16_at(optional)? != 0x20b {
        return None;
    }
    let imports = u32_at(optional + 120)?;
    let table = optional + usize::from(u16_at(pe + 20)?);
    let offset = |rva: u32| -> Option<usize> {
        (0..sections).find_map(|index| {
            let section = table + index * 40;
            let (size, address) = (u32_at(section + 8)?, u32_at(section + 12)?);
            let (raw_size, raw) = (u32_at(section + 16)?, u32_at(section + 20)?);
            (address..address + size.max(raw_size))
                .contains(&rva)
                .then(|| (rva - address + raw) as usize)
        })
    };
    let mut names = Vec::new();
    let mut descriptor = offset(imports)?;
    while let Some(name) = u32_at(descriptor + 12).filter(|&name| name != 0) {
        let start = offset(name)?;
        let end = start + image.get(start..)?.iter().position(|&byte| byte == 0)?;
        names.push(String::from_utf8_lossy(&image[start..end]).to_ascii_lowercase());
        descriptor += 20;
    }
    Some(names)
}

// Media Foundation is loaded at run time (`mfplat`), never imported: a
// Windows without it (N editions without the Media Feature Pack, Server
// without Media Foundation) must still start the app, and only find the
// hardware decoder "not available". This test binary holds the decoder's
// code as the app does. Runs in CI.
#[test]
fn media_foundation_is_loaded_at_run_time_never_imported() {
    let image = std::fs::read(std::env::current_exe().expect("the test binary")).expect("readable");
    let dlls = imported_dlls(&image).expect("a PE32+ image");
    assert!(dlls.iter().any(|dll| dll == "d3d11.dll"), "{dlls:?}");
    assert!(!dlls.iter().any(|dll| dll == "mfplat.dll"), "{dlls:?}");
}

/// Where `frame` (the hardware decoder's) differs from Cisco's `reference`:
/// the first plane and row, or the sizes.
fn difference(frame: &YuvFrame, reference: &Yuv420Frame) -> Option<String> {
    let (width, height) = (
        usize::from(reference.width()),
        usize::from(reference.height()),
    );
    if (frame.width as usize, frame.height as usize) != (width, height) {
        return Some(format!(
            "size {}x{}, Cisco's {width}x{height}",
            frame.width, frame.height
        ));
    }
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

/// Done-when of task 8.2 on streams: every `.264` file in
/// `ONE_ONE_H264_STREAMS` (raw Annex B, one access unit per frame, no
/// B-frames), or the file `ONE_ONE_H264_STREAM`, decodes one picture per
/// access unit, each equal to Cisco's picture for the same access unit on
/// every plane: the first half as surfaces through their download, the
/// second half as planes after `use_planes`. Cisco's library is the one
/// installed for the app (Settings), or in `ONE_ONE_APP_DATA`'s `openh264`
/// folder, as `vaapi_returns_every_picture_and_matches_cisco` finds it. The
/// probe of task 8.1 wrote such streams with its `encode` command.
#[test]
#[ignore = "needs a hardware H.264 decoder, Cisco's library and H.264 streams"]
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
        let (_, mut decoder) =
            testing::hardware_decoder_or_skip().expect("a hardware H.264 decoder");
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
