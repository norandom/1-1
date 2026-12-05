//! The H.264 decoder of one connection and the graphics choice in force
//! (spec rdp-terminal-graphics, requirements 4.3 and 5.1; task 8).
//!
//! A host set to H.264 gets H.264 only when a decoder is ready for the
//! connection. Otherwise the connection advertises Automatic and the session
//! details say why; the connection never fails for it. Upstream's own
//! fallback is not used: `GraphicsPipelineClient::start` drops the sets that
//! promise H.264 when no decoder is ready, which for AVC420 leaves V8 alone
//! instead of Automatic's 10.x sets.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use ironrdp_egfx::decode::{DecoderResult, H264Decoder};

use crate::rdp::codec_policy::CodecPolicy;
use crate::rdp::h264::cisco::Status;
use crate::rdp::h264::picture::{
    H264Codec, PictureChoice, PictureConditions, PictureOutput, choose_picture_path,
};
use crate::store::connections::GraphicsChoice;

/// A decoder created for one connection, with the name the session details
/// show.
pub struct ReadyDecoder {
    pub name: String,
    pub decoder: Box<dyn H264Decoder>,
}

/// Why a host set to H.264 is offered no H.264 on this connection
/// (requirement 4.3). The text is what the session details show after
/// "H.264 not offered: ".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotOffered {
    /// 1-1 pins no Cisco library for this OS and architecture.
    Unavailable,
    /// The user has not downloaded the library.
    NotInstalled,
    /// The file on disk is not the pinned release; it is never loaded.
    Mismatch,
    /// The verified library did not load or the decoder did not start.
    LoadFailed(String),
}

/// Without a decoder: on Linux, GStreamer's VA plugin is the other way to
/// H.264 (requirement 6.1), so the reason names both.
#[cfg(all(target_os = "linux", feature = "vaapi"))]
pub const NOT_INSTALLED: &str = "no decoder — install GStreamer's VA plugin (gstreamer1.0-plugins-bad) \
     or download Cisco's decoder in Settings";
#[cfg(not(all(target_os = "linux", feature = "vaapi")))]
pub const NOT_INSTALLED: &str = "decoder not installed — download it in Settings";

impl fmt::Display for NotOffered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("no Cisco OpenH264 decoder for this platform"),
            Self::NotInstalled => f.write_str(NOT_INSTALLED),
            Self::Mismatch => f.write_str(
                "the decoder file does not match the pinned release — remove it and \
                 download it again in Settings",
            ),
            Self::LoadFailed(reason) => write!(f, "decoder failed to load: {reason}"),
        }
    }
}

/// Finds the decoder for one connection attempt.
pub type FindDecoder = dyn Fn() -> Result<ReadyDecoder, NotOffered> + Send + Sync;

/// Where a connection attempt finds its decoder. Asked on every attempt of
/// a host set to H.264, so a reconnect sees a decoder installed or removed
/// in the meantime.
pub type DecoderSource = Arc<FindDecoder>;

/// What the session details say about H.264 (requirements 4.3, 4.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum H264Details {
    /// The decoder in use.
    Decoder(String),
    /// Why H.264 is not offered.
    NotOffered(NotOffered),
}

/// The graphics of one connection.
pub struct GraphicsInForce {
    /// What the connection advertises: the host's setting, or Automatic when
    /// no decoder is ready for an H.264 value.
    pub codecs: CodecPolicy,
    /// Handed to `GraphicsPipelineClient::new`; only for an H.264 choice in
    /// force.
    pub decoder: Option<Box<dyn H264Decoder>>,
    /// `None` for a host not set to H.264.
    pub h264: Option<H264Details>,
    /// The path of the H.264 pictures (spec rdp-h264-zero-copy, requirement
    /// 4); `None` while no H.264 is in force.
    pub picture: Option<PictureChoice>,
}

/// The choice in force for a host whose Graphics setting is `host`.
/// `find_decoder` runs only for an H.264 value, so Automatic and RemoteFX
/// never touch the library. The picture path is chosen from `conditions`
/// after the codecs are decided and never changes them (requirement 4.4 of
/// rdp-h264-zero-copy).
pub fn graphics_in_force(
    host: GraphicsChoice,
    find_decoder: impl FnOnce() -> Result<ReadyDecoder, NotOffered>,
    conditions: PictureConditions,
) -> GraphicsInForce {
    let (codecs, decoder, h264) = codecs_in_force(host, find_decoder);
    // Every decoder of today hands over planes in main memory.
    let picture = H264Codec::in_force(codecs)
        .map(|codec| choose_picture_path(&conditions.facts(codec, PictureOutput::Planes)));
    GraphicsInForce {
        codecs,
        decoder,
        h264,
        picture,
    }
}

/// What is advertised, the decoder handed over and the details, for `host`.
fn codecs_in_force(
    host: GraphicsChoice,
    find_decoder: impl FnOnce() -> Result<ReadyDecoder, NotOffered>,
) -> (
    CodecPolicy,
    Option<Box<dyn H264Decoder>>,
    Option<H264Details>,
) {
    if !matches!(host, GraphicsChoice::Avc420 | GraphicsChoice::Avc444) {
        return (CodecPolicy::new(host), None, None);
    }
    match find_decoder() {
        Ok(ReadyDecoder { name, decoder }) => {
            // AVC444 recombines YUV planes; a decoder that returns only RGBA
            // can serve AVC420 alone (upstream drops the AVC444 sets for it).
            let choice = if host == GraphicsChoice::Avc444 && !decoder.supports_yuv420() {
                GraphicsChoice::Avc420
            } else {
                host
            };
            (
                CodecPolicy::new(choice),
                Some(decoder),
                Some(H264Details::Decoder(name)),
            )
        }
        Err(reason) => (
            CodecPolicy::new(GraphicsChoice::Automatic),
            None,
            Some(H264Details::NotOffered(reason)),
        ),
    }
}

/// Cisco's library for one connection. `load` sees only the path `status`
/// reported as installed, that is checksum verified against the pinned
/// release (requirement 5.3); every other state is a reason not to offer
/// H.264.
pub fn cisco_decoder(
    status: Status,
    load: impl FnOnce(&Path) -> DecoderResult<Box<dyn H264Decoder>>,
) -> Result<ReadyDecoder, NotOffered> {
    match status {
        Status::Installed { release, path } => match load(&path) {
            Ok(decoder) => Ok(ReadyDecoder {
                name: format!("Cisco OpenH264 {release}"),
                decoder,
            }),
            Err(error) => {
                let error = error.to_string();
                let reason = error.strip_prefix("decoder error: ").unwrap_or(&error);
                Err(NotOffered::LoadFailed(reason.to_owned()))
            }
        },
        Status::NotInstalled { .. } => Err(NotOffered::NotInstalled),
        Status::Mismatch { .. } => Err(NotOffered::Mismatch),
        Status::Unavailable => Err(NotOffered::Unavailable),
    }
}

/// The decoder of one connection attempt: VA-API through GStreamer on Linux
/// when it starts (requirement 6.1, task 10), otherwise Cisco's library from
/// the path `cisco_status` has just verified.
pub fn find_decoder(cisco_status: impl FnOnce() -> Status) -> Result<ReadyDecoder, NotOffered> {
    let cisco = || cisco_decoder(cisco_status(), load_openh264);
    #[cfg(all(feature = "vaapi", target_os = "linux"))]
    {
        hardware_or_cisco(super::gstreamer::vaapi_decoder, cisco)
    }
    #[cfg(not(all(feature = "vaapi", target_os = "linux")))]
    {
        cisco()
    }
}

/// The hardware decoder when it starts, otherwise Cisco's. Why the hardware
/// one is not used goes to the log; the session details give Cisco's
/// decoder or Cisco's reason, which says what the user can do. `cisco` runs
/// only without the hardware decoder, so a connection that has one does not
/// hash Cisco's file.
#[cfg(all(feature = "vaapi", target_os = "linux"))]
pub fn hardware_or_cisco<E: fmt::Display>(
    hardware: impl FnOnce() -> Result<ReadyDecoder, E>,
    cisco: impl FnOnce() -> Result<ReadyDecoder, NotOffered>,
) -> Result<ReadyDecoder, NotOffered> {
    hardware().or_else(|reason| {
        log::info!("VA-API decoder not used: {reason}");
        cisco()
    })
}

/// Loads Cisco's library at run time (requirement 5.1). `openh264`'s checked
/// loader hashes the file again against the releases its bindings know
/// before it opens it.
pub fn load_openh264(path: &Path) -> DecoderResult<Box<dyn H264Decoder>> {
    Ok(Box::new(
        ironrdp_egfx::decode::OpenH264Decoder::from_library_path(path)?,
    ))
}

#[cfg(test)]
pub(super) mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;

    use ironrdp_egfx::decode::{DecodedFrame, DecoderError};

    use super::*;
    use crate::rdp::h264::cisco::{HOST, RELEASE};
    use crate::rdp::h264::picture::{PictureOverride, PictureReason};
    use crate::renderer::picture::PicturePath;

    /// A decoder that decodes nothing; `yuv` says whether it returns planes.
    struct FakeDecoder {
        yuv: bool,
    }

    impl H264Decoder for FakeDecoder {
        fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
            Err(DecoderError::msg("fake decoder"))
        }

        fn supports_yuv420(&self) -> bool {
            self.yuv
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum Library {
        Loads,
        LoadFails,
        LoadsWithoutYuv,
        NotInstalled,
        Mismatch,
        Unavailable,
    }

    fn installed_path() -> PathBuf {
        PathBuf::from("/data/openh264/2.7.0/libopenh264-2.7.0-linux64.8.so")
    }

    fn status(library: Library) -> Status {
        match library {
            Library::Loads | Library::LoadFails | Library::LoadsWithoutYuv => Status::Installed {
                release: RELEASE,
                path: installed_path(),
            },
            Library::NotInstalled => Status::NotInstalled {
                release: RELEASE,
                host: HOST,
                url: "https://ciscobinary.openh264.org/x.bz2",
                download_bytes: 1,
            },
            Library::Mismatch => Status::Mismatch {
                release: RELEASE,
                path: installed_path(),
            },
            Library::Unavailable => Status::Unavailable,
        }
    }

    /// The decision for `host` with `library`, and the paths loaded.
    fn decide(host: GraphicsChoice, library: Library) -> (GraphicsInForce, Vec<PathBuf>) {
        decide_with(host, library, PictureConditions::canvas())
    }

    fn decide_with(
        host: GraphicsChoice,
        library: Library,
        conditions: PictureConditions,
    ) -> (GraphicsInForce, Vec<PathBuf>) {
        let loaded = RefCell::new(Vec::new());
        let in_force = graphics_in_force(
            host,
            || {
                cisco_decoder(status(library), |path| {
                    loaded.borrow_mut().push(path.to_owned());
                    match library {
                        Library::LoadFails => {
                            Err(DecoderError::msg("failed to load OpenH264 library"))
                        }
                        Library::LoadsWithoutYuv => Ok(Box::new(FakeDecoder { yuv: false })),
                        _ => Ok(Box::new(FakeDecoder { yuv: true })),
                    }
                })
            },
            conditions,
        );
        (in_force, loaded.into_inner())
    }

    const LIBRARIES: [Library; 6] = [
        Library::Loads,
        Library::LoadFails,
        Library::LoadsWithoutYuv,
        Library::NotInstalled,
        Library::Mismatch,
        Library::Unavailable,
    ];

    const HOSTS: [GraphicsChoice; 4] = [
        GraphicsChoice::Automatic,
        GraphicsChoice::RemoteFx,
        GraphicsChoice::Avc420,
        GraphicsChoice::Avc444,
    ];

    fn native(requested: PictureOverride) -> PictureConditions {
        PictureConditions {
            display: crate::renderer::display_path::Path::Native,
            requested,
            ..PictureConditions::canvas()
        }
    }

    // rdp-h264-zero-copy requirement 4.4: whatever `ONE_ONE_H264_PICTURE`
    // says, and on either display path, a connection advertises the same
    // capabilities and hands over the same decoder.
    #[test]
    fn the_picture_variable_never_changes_what_is_advertised() {
        use crate::renderer::display_path::Path;
        let values = [
            None,
            Some("cpu"),
            Some("convert"),
            Some("nocopy"),
            Some("anything"),
        ];
        for host in HOSTS {
            for library in LIBRARIES {
                let (baseline, _) = decide(host, library);
                for value in values {
                    for display in [Path::Native, Path::Canvas] {
                        let conditions = PictureConditions {
                            display,
                            requested: PictureOverride::parse(value),
                            ..PictureConditions::canvas()
                        };
                        let (in_force, _) = decide_with(host, library, conditions);
                        let case = format!("{host:?} {library:?} {value:?} {display:?}");
                        assert_eq!(in_force.codecs, baseline.codecs, "{case}");
                        assert_eq!(
                            in_force.codecs.egfx_caps(),
                            baseline.codecs.egfx_caps(),
                            "{case}"
                        );
                        assert_eq!(
                            in_force.codecs.fastpath_bitmap().codecs,
                            baseline.codecs.fastpath_bitmap().codecs,
                            "{case}"
                        );
                        assert_eq!(
                            in_force.decoder.is_some(),
                            baseline.decoder.is_some(),
                            "{case}"
                        );
                        assert_eq!(in_force.h264, baseline.h264, "{case}");
                    }
                }
            }
        }
    }

    // rdp-h264-zero-copy requirement 4: a picture path exactly when H.264 is
    // in force, chosen for the codec the policy settled on.
    #[test]
    fn the_picture_path_follows_the_codec_in_force() {
        let cpu_by_default = |codec| {
            Some(PictureChoice {
                path: PicturePath::CpuConversion,
                reason: PictureReason::PlatformDefault(codec),
            })
        };
        let native_auto = native(PictureOverride::Defaults);
        // (host, library) -> picture path on the native layer, unset variable
        let table = [
            (
                GraphicsChoice::Avc420,
                Library::Loads,
                cpu_by_default(H264Codec::Avc420),
            ),
            (
                GraphicsChoice::Avc444,
                Library::Loads,
                cpu_by_default(H264Codec::Avc444),
            ),
            // The policy falls back to AVC420; the path follows it.
            (
                GraphicsChoice::Avc444,
                Library::LoadsWithoutYuv,
                cpu_by_default(H264Codec::Avc420),
            ),
            (GraphicsChoice::Avc420, Library::NotInstalled, None),
            (GraphicsChoice::Avc444, Library::LoadFails, None),
            (GraphicsChoice::Automatic, Library::Loads, None),
            (GraphicsChoice::RemoteFx, Library::Loads, None),
        ];
        for (host, library, picture) in table {
            let (in_force, _) = decide_with(host, library, native_auto);
            assert_eq!(in_force.picture, picture, "{host:?} {library:?}");
        }

        // Every decoder of today hands over planes: `nocopy` goes on to
        // conversion on the GPU, and the canvas keeps today's path.
        let picture = |conditions| {
            decide_with(GraphicsChoice::Avc420, Library::Loads, conditions)
                .0
                .picture
        };
        assert_eq!(
            picture(native(PictureOverride::NoCopy)),
            Some(PictureChoice {
                path: PicturePath::GpuConversion,
                reason: PictureReason::NoDecoderSurfaces,
            })
        );
        assert_eq!(
            picture(native(PictureOverride::Convert)),
            Some(PictureChoice {
                path: PicturePath::GpuConversion,
                reason: PictureReason::Requested,
            })
        );
        assert_eq!(
            picture(PictureConditions {
                requested: PictureOverride::Convert,
                ..PictureConditions::canvas()
            }),
            Some(PictureChoice {
                path: PicturePath::CpuConversion,
                reason: PictureReason::Canvas,
            })
        );
    }

    // Requirement 4.3: the choice in force per host value and decoder state.
    // H.264 is advertised only with a decoder; otherwise Automatic, with the
    // reason in the details, and the library is loaded only from the path a
    // verified status names.
    #[test]
    fn the_choice_in_force_per_host_value_and_decoder_state() {
        use GraphicsChoice::{Automatic, Avc420, Avc444, RemoteFx};
        let decoder = || Some(H264Details::Decoder("Cisco OpenH264 2.7.0".into()));
        let not_offered = |reason| Some(H264Details::NotOffered(reason));
        let load_failed = || {
            not_offered(NotOffered::LoadFailed(
                "failed to load OpenH264 library".into(),
            ))
        };
        for library in LIBRARIES {
            for host in [Automatic, RemoteFx] {
                let (in_force, loaded) = decide(host, library);
                assert_eq!(
                    in_force.codecs,
                    CodecPolicy::new(host),
                    "{host:?} {library:?}"
                );
                assert!(in_force.decoder.is_none(), "{host:?} {library:?}");
                assert_eq!(in_force.h264, None, "{host:?} {library:?}");
                assert!(loaded.is_empty(), "{host:?} never loads the library");
            }
        }

        // (host, library) -> (choice in force, decoder handed over, details)
        let table = [
            (Avc420, Library::Loads, Avc420, true, decoder()),
            (Avc444, Library::Loads, Avc444, true, decoder()),
            (Avc420, Library::LoadsWithoutYuv, Avc420, true, decoder()),
            (Avc444, Library::LoadsWithoutYuv, Avc420, true, decoder()),
            (Avc420, Library::LoadFails, Automatic, false, load_failed()),
            (Avc444, Library::LoadFails, Automatic, false, load_failed()),
            (
                Avc420,
                Library::NotInstalled,
                Automatic,
                false,
                not_offered(NotOffered::NotInstalled),
            ),
            (
                Avc444,
                Library::NotInstalled,
                Automatic,
                false,
                not_offered(NotOffered::NotInstalled),
            ),
            (
                Avc420,
                Library::Mismatch,
                Automatic,
                false,
                not_offered(NotOffered::Mismatch),
            ),
            (
                Avc444,
                Library::Mismatch,
                Automatic,
                false,
                not_offered(NotOffered::Mismatch),
            ),
            (
                Avc420,
                Library::Unavailable,
                Automatic,
                false,
                not_offered(NotOffered::Unavailable),
            ),
            (
                Avc444,
                Library::Unavailable,
                Automatic,
                false,
                not_offered(NotOffered::Unavailable),
            ),
        ];
        for (host, library, choice, handed_over, details) in table {
            let (in_force, loaded) = decide(host, library);
            assert_eq!(
                in_force.codecs,
                CodecPolicy::new(choice),
                "{host:?} {library:?}"
            );
            assert_eq!(
                in_force.decoder.is_some(),
                handed_over,
                "{host:?} {library:?}"
            );
            assert_eq!(in_force.h264, details, "{host:?} {library:?}");
            let verified = matches!(
                library,
                Library::Loads | Library::LoadFails | Library::LoadsWithoutYuv
            );
            assert_eq!(
                loaded,
                if verified {
                    vec![installed_path()]
                } else {
                    vec![]
                },
                "only a verified path is loaded ({host:?} {library:?})"
            );
        }
    }

    #[test]
    fn the_reasons_say_what_to_do() {
        assert!(NotOffered::NotInstalled.to_string().contains("Settings"));
        assert!(
            NotOffered::Mismatch
                .to_string()
                .contains("download it again in Settings")
        );
        assert_eq!(
            NotOffered::LoadFailed("bad ELF".into()).to_string(),
            "decoder failed to load: bad ELF"
        );
        assert!(NotOffered::Unavailable.to_string().contains("platform"));
    }

    /// The app's path with Cisco's real library: install the `.bz2` (pinned
    /// checksum), take the decoder a connection would get, and decode a
    /// stream with it, one picture per call. Ignored: needs Cisco's `.bz2`
    /// for this target at `ONE_ONE_OPENH264_BZ2` and a raw Annex B stream
    /// without B-frames at `ONE_ONE_H264_STREAM`.
    #[test]
    #[ignore = "needs Cisco's library and an H.264 stream on disk"]
    fn cisco_openh264_loads_and_decodes() {
        let read = |variable: &str| {
            std::fs::read(std::env::var(variable).expect(variable)).expect("readable")
        };
        let (compressed, stream) = (read("ONE_ONE_OPENH264_BZ2"), read("ONE_ONE_H264_STREAM"));
        let data = tempfile::tempdir().unwrap();
        let cisco = crate::rdp::h264::cisco::CiscoOpenH264::for_app(data.path());
        cisco.install(&compressed).expect("the pinned release");

        let in_force = graphics_in_force(
            GraphicsChoice::Avc444,
            || cisco_decoder(cisco.status(), load_openh264),
            PictureConditions::canvas(),
        );
        assert_eq!(in_force.codecs, CodecPolicy::new(GraphicsChoice::Avc444));
        assert_eq!(
            in_force.h264,
            Some(H264Details::Decoder(format!("Cisco OpenH264 {RELEASE}")))
        );
        let mut decoder = in_force.decoder.expect("Cisco's library loads");

        // One access unit per call, as the graphics pipeline passes them;
        // AVC444 needs each call's own picture back.
        let units = access_units(&stream);
        let mut sizes = Vec::new();
        for unit in &units {
            let picture = decoder.decode_yuv420(unit).expect("a picture per unit");
            sizes.push((picture.width(), picture.height()));
        }
        eprintln!(
            "decoded {} pictures from {} access units, first {:?}",
            sizes.len(),
            units.len(),
            sizes.first()
        );
        assert!(!sizes.is_empty());
        assert!(sizes.iter().all(|size| *size == sizes[0]));
    }

    /// Splits an Annex B stream before each NAL unit that starts a new
    /// picture (an IDR or non-IDR slice), keeping SPS and PPS with it.
    pub(in crate::rdp::h264) fn access_units(stream: &[u8]) -> Vec<&[u8]> {
        let starts: Vec<usize> = (0..stream.len().saturating_sub(3))
            .filter(|&i| stream[i..i + 3] == [0, 0, 1])
            .collect();
        let mut cuts = vec![0];
        let mut seen_slice = false;
        for &start in &starts {
            let kind = stream.get(start + 3).map_or(0, |byte| byte & 0x1f);
            let first_in_picture = matches!(kind, 1 | 5) && {
                // first_mb_in_slice == 0: the first bit of the slice header is 1.
                stream.get(start + 4).is_some_and(|byte| byte & 0x80 != 0)
            };
            if (first_in_picture || matches!(kind, 7 | 9)) && seen_slice {
                let cut = if start > 0 && stream[start - 1] == 0 {
                    start - 1
                } else {
                    start
                };
                if cut > *cuts.last().unwrap() {
                    cuts.push(cut);
                }
                seen_slice = false;
            }
            seen_slice |= matches!(kind, 1 | 5);
        }
        cuts.push(stream.len());
        cuts.windows(2).map(|w| &stream[w[0]..w[1]]).collect()
    }
}
