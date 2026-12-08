//! The Windows decoder on AVC444 and AVC444v2 streams (spec
//! rdp-h264-zero-copy, task 4.2): both views of every update decoded by the
//! one decoder, main then auxiliary, as upstream decodes them. One picture
//! per access unit of such a stream, whose pictures alternate between the
//! views and refer to each other; each the size Cisco's decoder gives (the
//! visible size, which the 4:4:4 picture's last macroblock row depends on)
//! and equal to Cisco's bit for bit, as a surface's download and as planes.
//! Skipped only where the machine has no hardware decoder
//! (`testing::hardware_decoder_or_skip`).

use super::avc444_streams::{AVC444_70X50, AVC444V2_74X42, STREAMS_ENV, Stream, plane_hash};
use super::*;
use crate::renderer::picture::checked_download;

/// The decoder on this machine's hardware, or `None` with a "skipped:" line
/// where it has none.
fn decoder_or_skip() -> Option<Decoder> {
    let (_, decoder) = testing::hardware_decoder_or_skip()?;
    Some(decoder)
}

/// Decodes every access unit of `stream` with `decoder`: the first `surfaces`
/// pictures as surfaces (their visible size and download checked), the rest
/// as planes after `use_planes`; each must be Cisco's.
fn decodes_as_cisco(decoder: &mut Decoder, stream: &Stream, surfaces: usize, name: &str) {
    let units = stream.units();
    assert_eq!(
        units.len(),
        stream.cisco.len(),
        "{name}: a picture per unit"
    );
    for (index, (unit, (size, cisco))) in units.iter().zip(&stream.cisco).enumerate() {
        if index == surfaces {
            assert_eq!(decoder.use_planes(), PictureOutput::Planes);
        }
        let picture = decoder
            .decode(unit)
            .unwrap_or_else(|error| panic!("{name} #{index}: {error}"));
        let frame = match picture {
            Picture::Surface(surface) => {
                assert!(index < surfaces, "{name} #{index}: planes asked for");
                assert_eq!(
                    surface.visible_size(),
                    *size,
                    "{name} #{index}: the surface's visible size is Cisco's"
                );
                checked_download(surface.as_ref())
                    .unwrap_or_else(|error| panic!("{name} #{index}: download: {error}"))
            }
            Picture::Planes(frame) => {
                assert!(index >= surfaces, "{name} #{index}: a surface expected");
                frame
            }
        };
        assert_eq!(frame.visible(), *size, "{name} #{index}: Cisco's size");
        assert_eq!(
            (size.width, size.height),
            (u32::from(stream.view.0), u32::from(stream.view.1)),
            "{name} #{index}: the size the views were encoded at"
        );
        assert_eq!(
            plane_hash(&frame),
            *cisco,
            "{name} #{index}: Cisco's picture, bit for bit"
        );
    }
}

// The two fixtures (AVC444 at 70x50 with views of the padded 80x64,
// AVC444v2 at 74x42 with cropped views), through one decoder each: the
// first half as surfaces, the second as planes.
#[test]
fn avc444_streams_give_one_picture_per_access_unit_equal_to_ciscos() {
    for (name, bytes) in [
        ("avc444-70x50", AVC444_70X50),
        ("avc444v2-74x42", AVC444V2_74X42),
    ] {
        let Some(mut decoder) = decoder_or_skip() else {
            return;
        };
        let stream = Stream::parse(bytes);
        assert!(
            stream
                .updates
                .iter()
                .any(|update| update.main.is_none() || update.auxiliary.is_none()),
            "{name}: luma-only or chroma-only updates too"
        );
        decodes_as_cisco(&mut decoder, &stream, stream.cisco.len() / 2, name);
    }
}

// The larger streams the scratch tool writes into `ONE_ONE_AVC444_STREAMS`:
// the user's session size (3150x1305, AVC444v2, views of 3152x1312) and
// 1920x1080 with views of 1080 rows (AVC444) and of 1088 rows (AVC444v2).
// Ignored: they are not in the repository, and decoding them takes a while.
#[test]
#[ignore = "needs ONE_ONE_AVC444_STREAMS, the larger streams of the scratch tool"]
fn every_picture_of_the_larger_avc444_streams_equals_ciscos() {
    let dir = std::env::var_os(STREAMS_ENV).expect("ONE_ONE_AVC444_STREAMS names the streams");
    let mut tested = 0;
    for entry in std::fs::read_dir(dir).expect("a directory") {
        let path = entry.expect("an entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("a444") {
            continue;
        }
        let Some(mut decoder) = decoder_or_skip() else {
            return;
        };
        let stream = Stream::parse(&std::fs::read(&path).expect("readable"));
        let name = path.display().to_string();
        decodes_as_cisco(&mut decoder, &stream, stream.cisco.len() / 2, &name);
        eprintln!("{name}: {} pictures equal Cisco's", stream.cisco.len());
        tested += 1;
    }
    assert!(tested > 0, "streams found");
}
