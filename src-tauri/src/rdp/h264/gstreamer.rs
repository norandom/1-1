//! H.264 with VA-API through GStreamer on Linux (spec rdp-terminal-graphics,
//! requirement 6; task 10), moved from the spike `spike/h264-hw-decode`
//! (`probes/gst-h264-decode`).
//!
//! One pipeline per connection, `appsrc ! h264parse ! vah264dec ! appsink`,
//! with pictures copied to system memory. Every call pushes one access unit
//! and waits for its own picture, because AVC444 pairs its two views by call
//! order; the SPS rewrite in `sps` is what makes `vah264dec` return it at
//! once instead of holding it back (requirement 6.2).
//!
//! GStreamer is opened at run time (`ffi`), never linked: without it, or
//! without the `va` plugin or a device that decodes H.264, a connection gets
//! Cisco's decoder or none, and never fails for it (requirements 6.3, 6.4).

mod ffi;
mod sps;

use std::fmt;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::pdu::{avc_to_annex_b_into, is_avc_format};

use crate::rdp::h264::connection::ReadyDecoder;
use crate::rdp::h264::hardware::NotAvailable;
use crate::rdp::h264::picture::PictureDecoder;
use crate::renderer::display_path::RenderAdapter;

/// The decoder's name in the session details (requirement 6.3).
pub const DECODER_NAME: &str = "VA-API (GStreamer vah264dec)";

/// The `va` plugin's H.264 decoder for the first VA-API device. The legacy
/// `vaapih264dec` was not bit-exact in the spike and is not used.
const ELEMENT: &str = "vah264dec";

/// The first picture also waits for the decoder to set up its surfaces.
const FIRST_PICTURE: Duration = Duration::from_secs(5);
/// The spike's slowest picture took 46 ms (4K); this is a stalled decoder.
const PICTURE: Duration = Duration::from_secs(1);
/// Timestamps only need to increase; 60 fps spacing, as in the spike.
const FRAME_NANOS: u64 = 16_666_667;

/// Why the VA-API decoder is not used for a connection. Logged; the session
/// details then show Cisco's decoder or Cisco's reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unavailable {
    /// `libgstreamer-1.0` or `libgstapp-1.0` did not open.
    NotInstalled(String),
    /// `gst_init_check` failed.
    InitFailed(String),
    /// No `vah264dec`: the `va` plugin is missing or found no device that
    /// decodes H.264.
    NoDecoder,
    /// The pipeline did not build or start (no `h264parse`, the device did
    /// not open).
    StartFailed(String),
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInstalled(reason) => write!(f, "GStreamer not installed ({reason})"),
            Self::InitFailed(reason) => write!(f, "GStreamer did not initialise ({reason})"),
            Self::NoDecoder => write!(
                f,
                "no {ELEMENT}: GStreamer's va plugin is missing or no VA-API device decodes H.264"
            ),
            Self::StartFailed(reason) => {
                write!(f, "the {ELEMENT} pipeline did not start: {reason}")
            }
        }
    }
}

/// A started VA-API decoder for one connection. GStreamer is opened and
/// initialised once per process; a failure is kept, so installing it takes
/// a restart, as for its plugins, which GStreamer registers at start.
pub fn vaapi_decoder() -> Result<ReadyDecoder, Unavailable> {
    let started = Instant::now();
    let decoder = VaapiDecoder::start(gst()?, ELEMENT)?;
    log::info!(
        "VA-API decoder started in {} ms",
        started.elapsed().as_millis()
    );
    Ok(ReadyDecoder {
        name: DECODER_NAME.to_owned(),
        decoder: Box::new(decoder),
    })
}

/// The hook of the decoder search for step 2 of spec rdp-h264-zero-copy
/// (task 7.2): the VA-API decoder in its second output mode, which hands
/// over DMA-BUF surfaces of `adapter`'s device, the device that renders the
/// native layer, which Linux does not name yet (`RenderAdapter::Unnamed`;
/// task 10.1 decides the name, a DRM render node or the Vulkan device's
/// ids). Task 10.1 fills it in; the search then goes on to
/// [`vaapi_decoder`] with its read-back, as before.
pub fn hardware_decoder(_adapter: RenderAdapter) -> Result<Box<dyn PictureDecoder>, NotAvailable> {
    Err(NotAvailable::NotBuilt)
}

/// The process's GStreamer, opened and initialised on first use.
fn gst() -> Result<&'static ffi::Gst, Unavailable> {
    static GST: OnceLock<Result<ffi::Gst, Unavailable>> = OnceLock::new();
    GST.get_or_init(|| load(&ffi::LIBRARIES))
        .as_ref()
        .map_err(Unavailable::clone)
}

fn load(libraries: &ffi::Libraries) -> Result<ffi::Gst, Unavailable> {
    let gst = ffi::Gst::open(libraries).map_err(Unavailable::NotInstalled)?;
    if let Err(reason) = gst.init() {
        // Never unloaded once initialisation has run: it may have started
        // threads in the libraries.
        std::mem::forget(gst);
        return Err(Unavailable::InitFailed(reason));
    }
    Ok(gst)
}

/// `appsrc ! h264parse ! vah264dec ! appsink` in system memory, as the spike
/// measured it: `compliance=flexible` lets the decoder output early.
pub struct VaapiDecoder {
    pipeline: ffi::Pipeline,
    /// Access units pushed so far; also the next unit's timestamp.
    units: u64,
    /// Late pictures of earlier calls that were dropped.
    late: u64,
    annex_b: Vec<u8>,
}

impl VaapiDecoder {
    /// Builds the pipeline around `element` and starts it, which opens the
    /// VA-API device.
    fn start(gst: &'static ffi::Gst, element: &str) -> Result<Self, Unavailable> {
        if !gst.has_element(element) {
            return Err(Unavailable::NoDecoder);
        }
        let description = format!(
            "appsrc name=src is-live=true format=time \
               caps=video/x-h264,stream-format=byte-stream,alignment=au \
             ! h264parse ! {element} compliance=flexible \
             ! appsink name=sink sync=false max-buffers=8 \
               caps=video/x-raw,format={{NV12,I420}}"
        );
        let pipeline =
            ffi::Pipeline::launch(gst, &description).map_err(Unavailable::StartFailed)?;
        pipeline.play().map_err(Unavailable::StartFailed)?;
        Ok(Self {
            pipeline,
            units: 0,
            late: 0,
            annex_b: Vec::new(),
        })
    }

    /// The picture of the unit pushed with timestamp `pts`. A picture with
    /// an earlier timestamp belongs to an earlier call that gave up on it;
    /// it is dropped so this call still returns its own.
    fn pull(&mut self, pts: u64, timeout: Duration) -> DecoderResult<Yuv420Frame> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(sample) = self.pipeline.pull(left) else {
                return Err(DecoderError::msg(match self.pipeline.error() {
                    Some(error) => format!("{ELEMENT}: {error}"),
                    None => format!("{ELEMENT} returned no picture within {timeout:?}"),
                }));
            };
            if sample.pts().is_some_and(|picture| picture < pts) {
                self.late += 1;
                log::warn!("{ELEMENT}: dropped a late picture of an earlier access unit");
                continue;
            }
            let (format, width, height) = sample
                .video()
                .ok_or_else(|| DecoderError::msg("picture without video caps"))?;
            let layout = Layout::new(&format, width, height)?;
            return sample
                .with_data(|data| layout.picture(data))
                .ok_or_else(|| DecoderError::msg("picture not readable"))?;
        }
    }
}

impl H264Decoder for VaapiDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        Ok(self.decode_yuv420(data)?.to_rgba())
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        // MS-RDPEGFX sends Annex B; some servers send length prefixes.
        let data = if is_avc_format(data) {
            avc_to_annex_b_into(data, &mut self.annex_b);
            &self.annex_b[..]
        } else {
            data
        };
        let rewritten = sps::rewrite_annex_b(data);
        let pts = self.units * FRAME_NANOS;
        let timeout = if self.units == 0 {
            FIRST_PICTURE
        } else {
            PICTURE
        };
        self.units += 1;
        self.pipeline
            .push(rewritten.as_deref().unwrap_or(data), pts)
            .map_err(|error| DecoderError::msg(format!("{ELEMENT}: {error}")))?;
        self.pull(pts, timeout)
    }

    fn supports_yuv420(&self) -> bool {
        true
    }

    /// The pipeline started when the decoder was made; this only reports an
    /// error an element has posted since, so the graphics pipeline then
    /// advertises no H.264 instead of failing on the first picture.
    fn wait_until_ready(&mut self) -> bool {
        match self.pipeline.error() {
            Some(error) => {
                log::warn!("VA-API decoder failed after it started: {error}");
                false
            }
            None => true,
        }
    }

    // `reset` keeps the default: each call takes its own picture, so nothing
    // is queued, and the decoder restarts at the IDR picture a server sends
    // after a reset, as Cisco's does.
}

/// Where the planes of a picture are: GStreamer's default layout for the
/// format (`gst_video_info_set_format`), which the decoder must use because
/// the appsink does not accept `GstVideoMeta`.
#[derive(Debug)]
struct Layout {
    nv12: bool,
    width: usize,
    height: usize,
}

impl Layout {
    fn new(format: &str, width: u32, height: u32) -> DecoderResult<Self> {
        let nv12 = match format {
            "NV12" => true,
            "I420" => false,
            other => {
                return Err(DecoderError::msg(format!(
                    "unexpected picture format {other}"
                )));
            }
        };
        let size = |n: u32| {
            usize::try_from(n)
                .ok()
                .filter(|&n| n > 0 && n <= usize::from(u16::MAX))
                .ok_or_else(|| DecoderError::msg("picture size out of range"))
        };
        Ok(Self {
            nv12,
            width: size(width)?,
            height: size(height)?,
        })
    }

    /// Copies the planes out of `data`: luma rows padded to four bytes,
    /// chroma after an even number of luma rows; NV12's interleaved chroma
    /// is split into U and V.
    fn picture(&self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let short = || DecoderError::msg("picture buffer shorter than its layout");
        let (width, height) = (self.width, self.height);
        let (chroma_width, chroma_rows) = (width.div_ceil(2), height.div_ceil(2));
        let luma_stride = width.next_multiple_of(4);
        let chroma_start = luma_stride * height.next_multiple_of(2);
        let y = data.get(..luma_stride * height).ok_or_else(short)?.to_vec();
        let (u, v, chroma_stride) = if self.nv12 {
            let uv = data
                .get(chroma_start..chroma_start + luma_stride * chroma_rows)
                .ok_or_else(short)?;
            let mut u = Vec::with_capacity(chroma_width * chroma_rows);
            let mut v = Vec::with_capacity(chroma_width * chroma_rows);
            for row in uv.chunks_exact(luma_stride) {
                for &[cb, cr] in row[..chroma_width * 2].as_chunks::<2>().0 {
                    u.push(cb);
                    v.push(cr);
                }
            }
            (u, v, chroma_width)
        } else {
            let stride = chroma_width.next_multiple_of(4);
            let plane = |start: usize| {
                data.get(start..start + stride * chroma_rows)
                    .map(<[u8]>::to_vec)
                    .ok_or_else(short)
            };
            let u = plane(chroma_start)?;
            let v = plane(chroma_start + stride * chroma_rows)?;
            (u, v, stride)
        };
        // `new` checked both sizes against u16.
        Yuv420Frame::new(
            width as u16,
            height as u16,
            y,
            luma_stride,
            u,
            v,
            chroma_stride,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rdp::codec_policy::CodecPolicy;
    use crate::rdp::h264::connection::{
        GraphicsInForce, H264Details, NotOffered, graphics_in_force, hardware_or_cisco,
    };
    use crate::rdp::h264::picture::PictureConditions;
    use crate::store::connections::GraphicsChoice;

    /// A picture of `width`×`height` in GStreamer's default layout, every
    /// byte numbered by plane and position, padding 0xEE.
    fn default_layout(nv12: bool, width: usize, height: usize) -> Vec<u8> {
        let luma_stride = width.next_multiple_of(4);
        let (chroma_width, chroma_rows) = (width.div_ceil(2), height.div_ceil(2));
        let mut data = vec![0xEE; luma_stride * height.next_multiple_of(2)];
        for row in 0..height {
            for col in 0..width {
                data[row * luma_stride + col] = (row * 16 + col) as u8;
            }
        }
        if nv12 {
            let mut uv = vec![0xEE; luma_stride * chroma_rows];
            for row in 0..chroma_rows {
                for col in 0..chroma_width {
                    uv[row * luma_stride + 2 * col] = 0x80 | (row * 8 + col) as u8;
                    uv[row * luma_stride + 2 * col + 1] = 0xC0 | (row * 8 + col) as u8;
                }
            }
            data.extend(uv);
        } else {
            let stride = chroma_width.next_multiple_of(4);
            for tag in [0x80, 0xC0] {
                let mut plane = vec![0xEE; stride * chroma_rows];
                for row in 0..chroma_rows {
                    for col in 0..chroma_width {
                        plane[row * stride + col] = tag | (row * 8 + col) as u8;
                    }
                }
                data.extend(plane);
            }
        }
        data
    }

    #[test]
    fn planes_come_out_of_the_default_layout() {
        // Widths that pad luma or chroma rows, an odd and an even height.
        for (width, height) in [(6, 3), (8, 4), (5, 2), (1366, 768)] {
            for nv12 in [true, false] {
                let data = default_layout(nv12, width, height);
                let format = if nv12 { "NV12" } else { "I420" };
                let layout = Layout::new(format, width as u32, height as u32).unwrap();
                let picture = layout.picture(&data).unwrap();
                assert_eq!(
                    (usize::from(picture.width()), usize::from(picture.height())),
                    (width, height)
                );
                for row in 0..height {
                    let expected: Vec<u8> = (0..width).map(|col| (row * 16 + col) as u8).collect();
                    assert_eq!(
                        picture.luma_row(row).unwrap(),
                        expected,
                        "{format} {width}x{height}"
                    );
                }
                for row in 0..height.div_ceil(2) {
                    let expected = |tag: usize| -> Vec<u8> {
                        (0..width.div_ceil(2))
                            .map(|col| (tag | (row * 8 + col)) as u8)
                            .collect()
                    };
                    assert_eq!(picture.u_row(row).unwrap(), expected(0x80), "{format} U");
                    assert_eq!(picture.v_row(row).unwrap(), expected(0xC0), "{format} V");
                }
            }
        }
    }

    #[test]
    fn a_short_buffer_or_another_format_is_an_error() {
        let data = default_layout(true, 8, 4);
        let layout = Layout::new("NV12", 8, 4).unwrap();
        assert!(layout.picture(&data[..data.len() - 1]).is_err());
        assert!(
            Layout::new("I420", 8, 4)
                .unwrap()
                .picture(&data[..20])
                .is_err()
        );
        assert!(Layout::new("P010_10LE", 8, 4).is_err());
        assert!(Layout::new("NV12", 0, 4).is_err());
        assert!(Layout::new("NV12", 70_000, 4).is_err());
    }

    /// A decoder that decodes nothing.
    struct Fake;

    impl H264Decoder for Fake {
        fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
            Err(DecoderError::msg("fake decoder"))
        }

        fn supports_yuv420(&self) -> bool {
            true
        }
    }

    fn ready(name: &str) -> ReadyDecoder {
        ReadyDecoder {
            name: name.to_owned(),
            decoder: Box::new(Fake),
        }
    }

    const CISCO: &str = "Cisco OpenH264 2.7.0";

    /// The connection's choice for a host set to AVC444, with VA-API
    /// `vaapi` and Cisco's library installed or not; also whether Cisco's
    /// status was asked for (it hashes the file).
    fn choose(vaapi: Result<(), Unavailable>, cisco_installed: bool) -> (GraphicsInForce, bool) {
        let mut asked = false;
        let in_force = graphics_in_force(
            GraphicsChoice::Avc444,
            || {
                hardware_or_cisco(
                    || vaapi.map(|()| ready(DECODER_NAME)),
                    || {
                        asked = true;
                        if cisco_installed {
                            Ok(ready(CISCO))
                        } else {
                            Err(NotOffered::NotInstalled)
                        }
                    },
                )
            },
            PictureConditions::canvas(),
        );
        (in_force, asked)
    }

    // Requirement 6.1, 6.3: VA-API when it starts, else Cisco, else no
    // H.264 with Cisco's reason (download it in Settings); a missing
    // GStreamer or plugin never fails the connection.
    #[test]
    fn vaapi_first_then_cisco_then_none() {
        let vaapi_cases = [
            Ok(()),
            Err(Unavailable::NotInstalled(
                "libgstreamer-1.0.so.0: cannot open shared object file".into(),
            )),
            Err(Unavailable::InitFailed("no registry".into())),
            Err(Unavailable::NoDecoder),
            Err(Unavailable::StartFailed("no h264parse".into())),
        ];
        for vaapi in vaapi_cases {
            for cisco_installed in [true, false] {
                let (in_force, asked) = choose(vaapi.clone(), cisco_installed);
                let case = format!("{vaapi:?}, Cisco installed: {cisco_installed}");
                let (choice, details) = match (&vaapi, cisco_installed) {
                    (Ok(()), _) => (
                        GraphicsChoice::Avc444,
                        H264Details::Decoder(DECODER_NAME.into()),
                    ),
                    (Err(_), true) => (GraphicsChoice::Avc444, H264Details::Decoder(CISCO.into())),
                    (Err(_), false) => (
                        GraphicsChoice::Automatic,
                        H264Details::NotOffered(NotOffered::NotInstalled),
                    ),
                };
                assert_eq!(in_force.codecs, CodecPolicy::new(choice), "{case}");
                assert_eq!(in_force.h264, Some(details), "{case}");
                assert_eq!(
                    in_force.decoder.is_some(),
                    choice != GraphicsChoice::Automatic
                );
                assert_eq!(
                    asked,
                    vaapi.is_err(),
                    "Cisco is checked only without VA-API: {case}"
                );
            }
        }
        assert!(NotOffered::NotInstalled.to_string().contains("GStreamer"));
    }

    // Requirement 6.4: the decoder choice of a system without GStreamer, by
    // the same path as `vaapi_decoder` with library paths that do not exist.
    #[test]
    fn without_gstreamer_a_connection_gets_cisco_or_a_reason() {
        let missing = ffi::Libraries {
            core: "/nonexistent/libgstreamer-1.0.so.0",
            app: "/nonexistent/libgstapp-1.0.so.0",
        };
        let vaapi = || {
            load(&missing).and_then(|gst| VaapiDecoder::start(Box::leak(Box::new(gst)), ELEMENT))
        };
        let unavailable = vaapi().err().expect("no GStreamer");
        assert!(
            matches!(&unavailable, Unavailable::NotInstalled(reason) if reason.contains("/nonexistent/")),
            "{unavailable}"
        );

        let with_cisco = graphics_in_force(
            GraphicsChoice::Avc420,
            || hardware_or_cisco(|| vaapi().map(|_| ready(DECODER_NAME)), || Ok(ready(CISCO))),
            PictureConditions::canvas(),
        );
        assert_eq!(with_cisco.codecs, CodecPolicy::new(GraphicsChoice::Avc420));
        assert_eq!(with_cisco.h264, Some(H264Details::Decoder(CISCO.into())));

        let without = graphics_in_force(
            GraphicsChoice::Avc420,
            || {
                hardware_or_cisco(
                    || vaapi().map(|_| ready(DECODER_NAME)),
                    || Err(NotOffered::NotInstalled),
                )
            },
            PictureConditions::canvas(),
        );
        assert_eq!(without.codecs, CodecPolicy::new(GraphicsChoice::Automatic));
        assert!(without.decoder.is_none());
    }

    #[test]
    fn the_reasons_name_what_is_missing() {
        assert!(Unavailable::NoDecoder.to_string().contains("va plugin"));
        assert!(
            Unavailable::NotInstalled("x".into())
                .to_string()
                .starts_with("GStreamer not installed")
        );
    }

    // ---- With GStreamer, the va plugin and a VA-API device (run by hand) ----

    /// A plugin that is not installed is reported as such, with GStreamer
    /// itself present.
    #[test]
    #[ignore = "needs GStreamer"]
    fn a_missing_decoder_element_is_reported() {
        assert_eq!(
            VaapiDecoder::start(gst().expect("GStreamer"), "nonexistenth264dec").err(),
            Some(Unavailable::NoDecoder)
        );
    }

    /// Requirement 6.2: every stream in the directory `ONE_ONE_H264_STREAMS`
    /// (raw Annex B `.264` files without B-frames) decodes with VA-API one
    /// picture per access unit, each equal to Cisco's picture for the same
    /// call. Cisco's library is the one installed for the app (Settings), or
    /// in `ONE_ONE_APP_DATA`'s `openh264` folder.
    ///
    /// Streams as in the spike: GStreamer's `openh264enc` and `vah264lpenc
    /// b-frames=0`, or `ffmpeg -f lavfi -i testsrc2=size=1920x1080:rate=60
    /// -frames:v 120 -c:v libx264 -bf 0 -g 120 x264.264`.
    #[test]
    #[ignore = "needs GStreamer with the va plugin, a VA-API device, Cisco's library and streams"]
    fn vaapi_returns_every_picture_and_matches_cisco() {
        use crate::rdp::h264::cisco::CiscoOpenH264;
        use crate::rdp::h264::connection::{cisco_decoder, load_openh264, tests::access_units};

        let directory = std::env::var("ONE_ONE_H264_STREAMS").expect("ONE_ONE_H264_STREAMS");
        let app_data = std::env::var_os("ONE_ONE_APP_DATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| dirs::data_dir().expect("data dir").join("com.drift.app"));
        let mut streams: Vec<_> = std::fs::read_dir(&directory)
            .expect("stream directory")
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "264"))
            .collect();
        streams.sort();
        assert!(!streams.is_empty(), "no .264 files in {directory}");

        let median = |mut times: Vec<f64>| {
            times.sort_by(f64::total_cmp);
            times[times.len() / 2]
        };
        assert_eq!(vaapi_decoder().expect("VA-API decoder").name, DECODER_NAME);
        for path in streams {
            let stream = std::fs::read(&path).unwrap();
            let units = access_units(&stream);
            let started = Instant::now();
            let mut vaapi = VaapiDecoder::start(gst().unwrap(), ELEMENT).expect("VA-API decoder");
            let start_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert!(vaapi.wait_until_ready());
            let mut cisco =
                cisco_decoder(CiscoOpenH264::for_app(&app_data).status(), load_openh264)
                    .expect("Cisco's library installed for the app")
                    .decoder;

            let (mut pictures, mut compared, mut exact, mut size) = (0, 0, 0, (0, 0));
            let (mut vaapi_ms, mut cisco_ms) = (Vec::new(), Vec::new());
            let mut cisco_failed = None;
            for (index, unit) in units.iter().enumerate() {
                let started = Instant::now();
                let picture = vaapi.decode_yuv420(unit);
                vaapi_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                let picture = picture.unwrap_or_else(|error| panic!("{path:?} #{index}: {error}"));
                pictures += 1;
                size = (picture.width(), picture.height());
                // Cisco's decoder does not decode every profile; once it
                // fails, its later pictures are not a reference.
                if cisco_failed.is_some() {
                    continue;
                }
                let started = Instant::now();
                let reference = cisco.decode_yuv420(unit);
                cisco_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                let reference = match reference {
                    Ok(reference) => reference,
                    Err(error) => {
                        cisco_failed = Some(format!("Cisco failed at #{index}: {error}"));
                        continue;
                    }
                };
                compared += 1;
                let same = picture.width() == reference.width()
                    && picture.height() == reference.height()
                    && (0..usize::from(picture.height()))
                        .all(|row| picture.luma_row(row) == reference.luma_row(row))
                    && (0..usize::from(picture.height().div_ceil(2))).all(|row| {
                        picture.u_row(row) == reference.u_row(row)
                            && picture.v_row(row) == reference.v_row(row)
                    });
                exact += usize::from(same);
            }
            eprintln!(
                "{}: {}x{}, VA-API {pictures}/{} pictures, {exact}/{compared} equal to Cisco{}; \
                 p50 VA-API {:.2} ms, Cisco {:.2} ms per picture; started in {start_ms:.0} ms",
                path.file_name().unwrap().to_string_lossy(),
                size.0,
                size.1,
                units.len(),
                cisco_failed
                    .as_deref()
                    .map_or(String::new(), |failure| format!(" ({failure})")),
                median(vaapi_ms),
                median(cisco_ms),
            );
            assert_eq!(pictures, units.len(), "{path:?}: one picture per call");
            assert_eq!(vaapi.late, 0, "{path:?}: no picture came after its call");
            assert!(
                compared > 0,
                "{path:?}: Cisco decoded nothing to compare with"
            );
            assert_eq!(exact, compared, "{path:?}: equal to Cisco's pictures");
        }
    }
}
