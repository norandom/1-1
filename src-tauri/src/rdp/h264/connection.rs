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
use crate::rdp::h264::hardware::{self, NotAvailable};
use crate::rdp::h264::picture::{
    H264Codec, HardwareAbsent, HardwareSearch, ImportFallback, PictureChoice, PictureConditions,
    PictureDecoder, PictureOutput, Skipped, choose_picture_path,
};
use crate::renderer::display_path::RenderAdapter;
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
    /// Neither decoder is there (task 7.3): the hardware one for `hardware`,
    /// the other one for `software`. Said as one reason, the hardware one
    /// last, so a failure that led here is not lost (requirement 5.4).
    Neither {
        software: Box<Self>,
        hardware: HardwareAbsent,
    },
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
            Self::Neither { software, hardware } => write!(f, "{software}; {hardware}"),
        }
    }
}

impl NotOffered {
    /// This reason with the hardware decoder's added: neither decoder is
    /// there (task 7.3).
    pub fn without_hardware(self, hardware: HardwareAbsent) -> Self {
        Self::Neither {
            software: Box::new(self),
            hardware,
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

/// The H.264 decoder a connection hands to its graphics channel.
pub enum DecoderInForce {
    /// A decoder of `rdp-terminal-graphics` (Cisco's, VA-API with
    /// read-back), as every connection had before step 2 of spec
    /// rdp-h264-zero-copy: the upstream client or the graphics tap owns it.
    Ready(ReadyDecoder),
    /// The platform's hardware decoder (step 2, task 7.2): only the graphics
    /// tap can own it. A decode failure makes the session reconnect without
    /// it (task 7.3); once the layer could not import its pictures, they
    /// take `after_import_failure`.
    Hardware {
        decoder: Box<dyn PictureDecoder>,
        after_import_failure: ImportFallback,
    },
}

/// The graphics of one connection.
pub struct GraphicsInForce {
    /// What the connection advertises: the host's setting, or Automatic when
    /// no decoder is ready for an H.264 value.
    pub codecs: CodecPolicy,
    /// Handed to `GraphicsPipelineClient::new`, or to the graphics tap (spec
    /// rdp-h264-zero-copy); only for an H.264 choice in force.
    pub decoder: Option<DecoderInForce>,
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
///
/// Where `conditions` make no copy the path, the platform's hardware decoder
/// is tried first (spec rdp-h264-zero-copy, task 7.2;
/// [`PictureConditions::hardware_search`]); when it cannot be made, or the
/// search does not try it there, the search is the one before step 2, and so
/// is its result, except that the picture path's reason says why there is
/// no hardware decoder (task 7.3), and that the details of a connection with
/// no decoder at all say why neither is there.
pub fn graphics_in_force(
    host: GraphicsChoice,
    find_decoder: impl FnOnce() -> Result<ReadyDecoder, NotOffered>,
    conditions: PictureConditions,
) -> GraphicsInForce {
    graphics_in_force_with(host, hardware::platform_decoder, find_decoder, conditions)
}

/// [`graphics_in_force`] with `hardware` as the platform's hardware decoder.
pub fn graphics_in_force_with(
    host: GraphicsChoice,
    hardware: impl FnOnce(RenderAdapter) -> Result<Box<dyn PictureDecoder>, NotAvailable>,
    find_decoder: impl FnOnce() -> Result<ReadyDecoder, NotOffered>,
    conditions: PictureConditions,
) -> GraphicsInForce {
    let search = H264Codec::in_force(CodecPolicy::new(host))
        .map(|codec| conditions.hardware_search(codec))
        .unwrap_or(HardwareSearch::Skip(Skipped::NotChosen));
    let found = match search {
        HardwareSearch::Try(adapter) => hardware(adapter).map_err(|why| {
            log::info!("Hardware H.264 decoder not used: {why}");
            Some(HardwareAbsent::NotMade(why))
        }),
        HardwareSearch::Skip(Skipped::NotChosen) => Err(None),
        HardwareSearch::Skip(why) => {
            log::info!("Hardware H.264 decoder not tried: {why}");
            Err(Some(HardwareAbsent::NotTried(why)))
        }
    };
    match found {
        Ok(decoder) => hardware_in_force(host, decoder, conditions),
        Err(absent) => {
            let mut in_force = software_in_force(host, find_decoder, conditions);
            if let Some(why) = absent {
                in_force.picture = in_force.picture.map(|choice| choice.without_hardware(why));
                in_force.h264 = in_force.h264.map(|details| match details {
                    H264Details::NotOffered(reason) => {
                        H264Details::NotOffered(reason.without_hardware(why))
                    }
                    details => details,
                });
            }
            in_force
        }
    }
}

/// The graphics of a connection whose hardware decoder was made: the host's
/// H.264 codec is advertised, exactly as with the software decoder (AVC420,
/// or AVC444 since task 4.2), the details name the decoder, and the picture
/// path follows what it hands over.
fn hardware_in_force(
    host: GraphicsChoice,
    decoder: Box<dyn PictureDecoder>,
    conditions: PictureConditions,
) -> GraphicsInForce {
    let codecs = CodecPolicy::new(host);
    let codec = H264Codec::in_force(codecs);
    let picture =
        codec.map(|codec| choose_picture_path(&conditions.facts(codec, decoder.output())));
    // The decoder is made only for a codec in force; without one nothing is
    // decoded, and nothing is imported.
    let after_import_failure = codec.map_or(ImportFallback::GpuConversion, |codec| {
        conditions.after_import_failure(codec)
    });
    GraphicsInForce {
        codecs,
        h264: Some(H264Details::Decoder(decoder.name().to_owned())),
        decoder: Some(DecoderInForce::Hardware {
            decoder,
            after_import_failure,
        }),
        picture,
    }
}

/// The search of `rdp-terminal-graphics`, as before step 2: the decoder
/// `find_decoder` gives, which hands over planes in main memory.
fn software_in_force(
    host: GraphicsChoice,
    find_decoder: impl FnOnce() -> Result<ReadyDecoder, NotOffered>,
    conditions: PictureConditions,
) -> GraphicsInForce {
    let (codecs, decoder, h264) = codecs_in_force(host, find_decoder);
    let picture = H264Codec::in_force(codecs)
        .map(|codec| choose_picture_path(&conditions.facts(codec, PictureOutput::Planes)));
    GraphicsInForce {
        codecs,
        decoder: decoder.map(DecoderInForce::Ready),
        h264,
        picture,
    }
}

/// What is advertised, the decoder handed over and the details, for `host`.
fn codecs_in_force(
    host: GraphicsChoice,
    find_decoder: impl FnOnce() -> Result<ReadyDecoder, NotOffered>,
) -> (CodecPolicy, Option<ReadyDecoder>, Option<H264Details>) {
    if !matches!(host, GraphicsChoice::Avc420 | GraphicsChoice::Avc444) {
        return (CodecPolicy::new(host), None, None);
    }
    match find_decoder() {
        Ok(ready) => {
            // AVC444 recombines YUV planes; a decoder that returns only RGBA
            // can serve AVC420 alone (upstream drops the AVC444 sets for it).
            let choice = if host == GraphicsChoice::Avc444 && !ready.decoder.supports_yuv420() {
                GraphicsChoice::Avc420
            } else {
                host
            };
            let details = H264Details::Decoder(ready.name.clone());
            (CodecPolicy::new(choice), Some(ready), Some(details))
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
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;

    use ironrdp_egfx::decode::{DecodedFrame, DecoderError};

    use super::*;
    use crate::rdp::h264::cisco::{HOST, RELEASE};
    use crate::rdp::h264::picture::{
        FrameStore, HostDecoder, Imports, PictureDefaults, PictureOverride, PictureReason,
    };
    use crate::renderer::display_path::Platform;
    use crate::renderer::import::ImportError;
    use crate::renderer::picture::{Picture, PicturePath};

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

    /// The native layer, without a frame store or an adapter, with
    /// `requested`, on a platform where no step is a default (Windows':
    /// `the_windows_default_is_no_copy_and_falls_back_to_todays_path`).
    fn native(requested: PictureOverride) -> PictureConditions {
        PictureConditions {
            display: crate::renderer::display_path::Path::Native,
            requested,
            defaults: PictureDefaults::of(Platform::Linux),
            ..PictureConditions::canvas()
        }
    }

    /// The details without a reason the native layer adds for a hardware
    /// decoder that is not there (task 7.3): what is the same on either
    /// display path.
    fn advertised_alike(details: Option<H264Details>) -> Option<H264Details> {
        details.map(|details| match details {
            H264Details::NotOffered(NotOffered::Neither { software, .. }) => {
                H264Details::NotOffered(*software)
            }
            details => details,
        })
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
                        // The details name the same decoder, or give the same
                        // reason for having none. Where no copy would have
                        // been the path they add why there is no hardware
                        // decoder (task 7.3), which is the picture path's
                        // business, not the advertised one.
                        assert_eq!(
                            advertised_alike(in_force.h264.clone()),
                            advertised_alike(baseline.h264.clone()),
                            "{case}"
                        );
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
        // conversion on the GPU, and the canvas keeps today's path. Without
        // a frame store the hardware decoder is not tried, which the reason
        // says (task 7.3).
        let picture = |conditions| {
            decide_with(GraphicsChoice::Avc420, Library::Loads, conditions)
                .0
                .picture
        };
        assert_eq!(
            picture(native(PictureOverride::NoCopy)),
            Some(PictureChoice {
                path: PicturePath::GpuConversion,
                reason: PictureReason::NoHardwareDecoder(HardwareAbsent::NotTried(
                    Skipped::NoFrameStore
                )),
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

    /// A hardware decoder that decodes nothing and hands over `output`.
    struct FakeHardware {
        output: PictureOutput,
    }

    impl PictureDecoder for FakeHardware {
        fn decode(&mut self, _access_unit: &[u8]) -> DecoderResult<Picture> {
            Err(DecoderError::msg("fake hardware decoder"))
        }

        fn name(&self) -> &str {
            "Fake hardware decoder"
        }

        fn output(&self) -> PictureOutput {
            self.output
        }

        fn use_planes(&mut self) -> PictureOutput {
            self.output = PictureOutput::Planes;
            self.output
        }

        fn wait_until_ready(&mut self) -> bool {
            true
        }

        fn reset(&mut self) {}
    }

    /// Cisco's decoder as `library` gives it, recording the paths loaded.
    fn cisco(
        library: Library,
        loaded: &RefCell<Vec<PathBuf>>,
    ) -> impl FnOnce() -> Result<ReadyDecoder, NotOffered> + '_ {
        move || {
            cisco_decoder(status(library), |path| {
                loaded.borrow_mut().push(path.to_owned());
                match library {
                    Library::LoadFails => Err(DecoderError::msg("failed to load OpenH264 library")),
                    Library::LoadsWithoutYuv => Ok(Box::new(FakeDecoder { yuv: false })),
                    _ => Ok(Box::new(FakeDecoder { yuv: true })),
                }
            })
        }
    }

    /// What a decision advertises, hands over (the kind of decoder and its
    /// name) and shows.
    type Summary = (
        CodecPolicy,
        Option<(&'static str, String)>,
        Option<H264Details>,
        Option<PictureChoice>,
    );

    /// What a decision hands over and shows, comparable.
    fn summary(in_force: &GraphicsInForce) -> Summary {
        let decoder = in_force.decoder.as_ref().map(|decoder| match decoder {
            DecoderInForce::Ready(ready) => ("ready", ready.name.clone()),
            DecoderInForce::Hardware { decoder, .. } => ("hardware", decoder.name().to_owned()),
        });
        (
            in_force.codecs,
            decoder,
            in_force.h264.clone(),
            in_force.picture,
        )
    }

    /// Every combination of conditions: display, override, adapter, frame
    /// store and imports.
    fn every_condition() -> Vec<PictureConditions> {
        use crate::renderer::display_path::Path;
        let mut all = Vec::new();
        for display in [Path::Native, Path::Canvas] {
            for requested in [
                PictureOverride::Defaults,
                PictureOverride::Cpu,
                PictureOverride::Convert,
                PictureOverride::NoCopy,
            ] {
                for adapter in [RenderAdapter::NotYet, RenderAdapter::Unnamed] {
                    for store in [FrameStore::Absent, FrameStore::Present] {
                        for imports in [
                            Imports::NoneFailed,
                            Imports::Failed(ImportError::NotSupported),
                        ] {
                            all.push(PictureConditions {
                                display,
                                requested,
                                adapter,
                                store,
                                imports,
                                ..PictureConditions::canvas()
                            });
                        }
                    }
                }
            }
        }
        all
    }

    /// `before`, the search before step 2, with the reason a connection
    /// whose hardware decoder is absent for `why` gives (task 7.3): the
    /// picture path's reason and, with no decoder at all, the details.
    fn as_before(before: &GraphicsInForce, why: Option<HardwareAbsent>) -> Summary {
        let (codecs, decoder, h264, picture) = summary(before);
        let picture = picture.map(|choice| why.map_or(choice, |why| choice.without_hardware(why)));
        (codecs, decoder, with_hardware(h264, why), picture)
    }

    /// The details of a connection whose hardware decoder is absent for
    /// `why`: with no decoder at all, they say why neither is there.
    fn with_hardware(
        details: Option<H264Details>,
        why: Option<HardwareAbsent>,
    ) -> Option<H264Details> {
        details.map(|details| match (details, why) {
            (H264Details::NotOffered(reason), Some(why)) => {
                H264Details::NotOffered(reason.without_hardware(why))
            }
            (details, _) => details,
        })
    }

    /// Why a connection under `conditions` with `codec` has no hardware
    /// decoder, when its hook answers `made` for the adapter it is asked
    /// for; `None` where no copy is not the path.
    fn absent(
        conditions: PictureConditions,
        codec: Option<H264Codec>,
        made: impl FnOnce(RenderAdapter) -> NotAvailable,
    ) -> Option<HardwareAbsent> {
        match codec.map(|codec| conditions.hardware_search(codec))? {
            HardwareSearch::Try(adapter) => Some(HardwareAbsent::NotMade(made(adapter))),
            HardwareSearch::Skip(Skipped::NotChosen) => None,
            HardwareSearch::Skip(why) => Some(HardwareAbsent::NotTried(why)),
        }
    }

    // rdp-h264-zero-copy task 7.2 (requirements 3.4, 5.1, 7.2): with the
    // platform's hook, which reports "not available" for these adapters
    // (none, or an unnamed one; on Linux for every named one, and for the
    // unnamed one where GStreamer or a VA-API device is missing, task
    // 10.1), and with any hook that cannot make a decoder, the search
    // gives what the search before step 2 gives, for every host, library
    // and condition: the same codecs, decoder, details and picture path.
    // Where the platform makes one (macOS's VideoToolbox decoder, task
    // 9.2; Linux's VA-API decoder, task 10.1, for an unnamed adapter),
    // the search takes the hardware path instead. Task 7.3: where no
    // copy would have been the path, the reason says why there is no
    // hardware decoder, and with no other decoder either the details say
    // why neither is there. The hook is asked exactly where the
    // conditions make no copy the path. Windows with a named adapter:
    // the next test.
    /// The name the platform's decoder in force reports, where its hook
    /// makes one for the unnamed adapter: the VideoToolbox decoder on
    /// macOS (task 9.2), the VA-API surfaces decoder on Linux where
    /// GStreamer and a VA-API device that exports DMA-BUF are (task
    /// 10.1). Where the hook makes no decoder for it — Windows answers
    /// named adapters, the next test — the string is not read.
    #[cfg(target_os = "macos")]
    const PLATFORM_DECODER: &str = "VideoToolbox H.264 (hardware)";
    #[cfg(all(target_os = "linux", feature = "vaapi"))]
    const PLATFORM_DECODER: &str = crate::rdp::h264::gstreamer::SURFACES_NAME;
    #[cfg(not(any(target_os = "macos", all(target_os = "linux", feature = "vaapi"))))]
    const PLATFORM_DECODER: &str = "no decoder for an unnamed adapter";
    #[test]
    fn a_hardware_decoder_that_cannot_be_made_leaves_the_search_as_before() {
        let mut tried = 0;
        for host in HOSTS {
            for library in LIBRARIES {
                for conditions in every_condition() {
                    let case = format!("{host:?} {library:?} {conditions:?}");
                    let codec = H264Codec::in_force(CodecPolicy::new(host));
                    let loaded = RefCell::new(Vec::new());
                    let before = software_in_force(host, cisco(library, &loaded), conditions);
                    let with_platform =
                        graphics_in_force(host, cisco(library, &loaded), conditions);
                    let asked = RefCell::new(Vec::new());
                    let unavailable = graphics_in_force_with(
                        host,
                        |adapter| {
                            asked.borrow_mut().push(adapter);
                            Err(NotAvailable::NotBuilt)
                        },
                        cisco(library, &loaded),
                        conditions,
                    );
                    // The platform's hook as this build answers it: "not
                    // available" for an adapter it cannot find a decoder
                    // for, or a decoder for an unnamed adapter (macOS's
                    // VideoToolbox decoder, task 9.2; Linux's VA-API
                    // decoder, task 10.1, where GStreamer and a VA-API
                    // device are). Where it cannot make one, the search
                    // is as before; where it makes one, the search takes
                    // the hardware path, the platform's decoder in force.
                    let platform = |adapter| hardware::platform_decoder(adapter).err();
                    match codec.map(|codec| conditions.hardware_search(codec)) {
                        Some(HardwareSearch::Try(adapter)) if platform(adapter).is_none() => {
                            let hardware = summary(&with_platform);
                            assert_eq!(
                                hardware
                                    .1
                                    .as_ref()
                                    .map(|(kind, name)| (*kind, name.clone())),
                                Some(("hardware", PLATFORM_DECODER.to_owned())),
                                "{case}, the platform's decoder in force"
                            );
                            assert_eq!(hardware.0, CodecPolicy::new(host), "{case}");
                            assert_eq!(
                                hardware.2,
                                Some(H264Details::Decoder(PLATFORM_DECODER.to_owned())),
                                "{case}"
                            );
                        }
                        _ => assert_eq!(
                            summary(&with_platform),
                            as_before(
                                &before,
                                absent(conditions, codec, |adapter| {
                                    platform(adapter).expect("no decoder for these adapters")
                                })
                            ),
                            "{case}"
                        ),
                    }
                    assert_eq!(
                        summary(&unavailable),
                        as_before(
                            &before,
                            absent(conditions, codec, |_| NotAvailable::NotBuilt)
                        ),
                        "{case}"
                    );
                    let expected: Vec<RenderAdapter> = codec
                        .map(|codec| conditions.hardware_search(codec))
                        .and_then(|search| match search {
                            HardwareSearch::Try(adapter) => Some(adapter),
                            HardwareSearch::Skip(_) => None,
                        })
                        .into_iter()
                        .collect();
                    assert_eq!(*asked.borrow(), expected, "{case}");
                    tried += asked.borrow().len();
                }
            }
        }
        assert!(tried > 0, "some conditions ask for the hardware decoder");
        assert_eq!(
            NotAvailable::NotBuilt.to_string(),
            "no hardware decoder is built for this platform"
        );
    }

    // Task 7.3 (review of the Windows default, 8 December 2026; requirement
    // 5.4): where the hardware decoder is not used and the other one is
    // missing too, H.264 is not offered, and the details say why neither is
    // there, the hardware decoder's reason last. So the failure that turned
    // the hardware decoder off for the host is not lost after the reconnect
    // that follows it. With the other decoder there, the details are as
    // before: it names the decoder, and the picture path's reason says why
    // there is no hardware decoder.
    #[test]
    fn without_either_decoder_the_details_say_why_both_are_missing() {
        let neither = |software: NotOffered, hardware: HardwareAbsent| {
            Some(H264Details::NotOffered(NotOffered::Neither {
                software: Box::new(software),
                hardware,
            }))
        };
        let cases = [
            // The host's hardware decoder failed earlier in this run of the app.
            (
                HostDecoder::FailedEarlier,
                None,
                HardwareAbsent::NotTried(Skipped::FailedOnHost),
            ),
            // It could not be made.
            (
                HostDecoder::Usable,
                Some(NotAvailable::NotBuilt),
                HardwareAbsent::NotMade(NotAvailable::NotBuilt),
            ),
        ];
        for host in [GraphicsChoice::Avc420, GraphicsChoice::Avc444] {
            for (host_decoder, not_made, absent) in cases {
                let mut conditions = asking_for_no_copy();
                conditions.host = host_decoder;
                let in_force = graphics_in_force_with(
                    host,
                    |adapter| match not_made {
                        Some(why) => Err(why),
                        None => panic!("not tried on a host where it failed: {adapter:?}"),
                    },
                    || Err(NotOffered::NotInstalled),
                    conditions,
                );
                assert_eq!(in_force.codecs, CodecPolicy::new(GraphicsChoice::Automatic));
                assert!(in_force.decoder.is_none(), "{host:?}");
                assert!(in_force.picture.is_none(), "{host:?}");
                assert_eq!(
                    in_force.h264,
                    neither(NotOffered::NotInstalled, absent),
                    "{host:?}"
                );

                // The other decoder there: as before.
                let loaded = RefCell::new(Vec::new());
                let mut conditions = asking_for_no_copy();
                conditions.host = host_decoder;
                let in_force = graphics_in_force_with(
                    host,
                    |adapter| match not_made {
                        Some(why) => Err(why),
                        None => panic!("not tried on a host where it failed: {adapter:?}"),
                    },
                    cisco(Library::Loads, &loaded),
                    conditions,
                );
                assert_eq!(in_force.codecs, CodecPolicy::new(host));
                assert_eq!(
                    in_force.h264,
                    Some(H264Details::Decoder("Cisco OpenH264 2.7.0".to_owned())),
                    "{host:?}"
                );
                assert_eq!(
                    in_force.picture.map(|choice| choice.reason),
                    Some(PictureReason::NoHardwareDecoder(absent)),
                    "{host:?}"
                );
            }
        }
        // One sentence, the software decoder's reason first.
        assert_eq!(
            NotOffered::Neither {
                software: Box::new(NotOffered::NotInstalled),
                hardware: HardwareAbsent::NotTried(Skipped::FailedOnHost),
            }
            .to_string(),
            format!("{NOT_INSTALLED}; {}", Skipped::FailedOnHost),
        );
    }

    // Task 8.2 (requirements 3.1, 3.4, 4.1), with the Windows default (task
    // 7.3): with the Windows hook real and the adapters of this machine named
    // by their LUIDs, (a) where no copy is not the path (`cpu`, `convert`)
    // the hook is not asked and no hardware decoder exists afterwards, and
    // the search is the one before step 2; (b) with `nocopy`, and unset (the
    // Windows default), on the software adapter (a virtual machine, a
    // session over RDP itself) the hook is asked, says "not available", and
    // the search is again the one before, converting on the CPU by default
    // with the reason; (c) with `nocopy`, and unset, on the native layer with
    // AVC420 and a hardware adapter, the search takes the system's decoder,
    // H.264 is offered with it, Cisco's library is not touched, and the path
    // is no copy. (c) skips with a printed reason only where no adapter has a
    // hardware decoder (CI), by the rule of
    // `media_foundation::testing::hardware_decoder_or_skip`.
    #[cfg(windows)]
    #[test]
    fn on_windows_only_nocopy_makes_the_system_decoder() {
        use crate::rdp::h264::media_foundation::{live_decoders, testing};
        use crate::renderer::display_path::Path;

        let software = testing::software_adapter();
        let hardware = testing::hardware_adapters();
        let named = |luid| PictureConditions {
            display: Path::Native,
            adapter: RenderAdapter::Luid(luid),
            store: FrameStore::Present,
            defaults: PictureDefaults::of(Platform::Windows),
            ..PictureConditions::canvas()
        };
        let every_adapter = hardware
            .iter()
            .map(|adapter| adapter.luid)
            .chain([software.luid]);
        for luid in every_adapter {
            for requested in [PictureOverride::Cpu, PictureOverride::Convert] {
                for host in HOSTS {
                    let conditions = PictureConditions {
                        requested,
                        ..named(luid)
                    };
                    let case = format!("{host:?} {conditions:?}");
                    let asked = RefCell::new(0);
                    let loaded = RefCell::new(Vec::new());
                    let in_force = graphics_in_force_with(
                        host,
                        |adapter| {
                            *asked.borrow_mut() += 1;
                            hardware::platform_decoder(adapter)
                        },
                        cisco(Library::Loads, &loaded),
                        conditions,
                    );
                    assert_eq!(*asked.borrow(), 0, "{case}");
                    assert_eq!(live_decoders(), 0, "none made: {case}");
                    let before =
                        software_in_force(host, cisco(Library::Loads, &loaded), conditions);
                    assert_eq!(summary(&in_force), summary(&before), "{case}");
                }
            }
        }

        for (requested, path) in [
            (PictureOverride::NoCopy, PicturePath::GpuConversion),
            (PictureOverride::Defaults, PicturePath::CpuConversion),
        ] {
            let conditions = PictureConditions {
                requested,
                ..named(software.luid)
            };
            let loaded = RefCell::new(Vec::new());
            let in_force = graphics_in_force(
                GraphicsChoice::Avc420,
                cisco(Library::Loads, &loaded),
                conditions,
            );
            let case = format!("{} {requested:?}", software.name);
            let (codecs, decoder, h264, picture) = summary(&in_force);
            let (before_codecs, before_decoder, before_h264, _) = summary(&software_in_force(
                GraphicsChoice::Avc420,
                cisco(Library::Loads, &loaded),
                conditions,
            ));
            assert_eq!(
                (codecs, decoder, h264),
                (before_codecs, before_decoder, before_h264),
                "{case}"
            );
            let picture = picture.expect("H.264 in force");
            assert_eq!(picture.path, path, "{case}");
            let PictureReason::NoHardwareDecoder(HardwareAbsent::NotMade(why)) = picture.reason
            else {
                panic!("{case}: no reason why there is no hardware decoder: {picture}");
            };
            assert_eq!(
                picture.reason.to_string(),
                format!("no hardware decoder: {why}"),
                "{case}"
            );
            assert_eq!(live_decoders(), 0, "{case}");
        }

        // The adapter whose system decoder can be made; the shared rule of the
        // hardware tests decides when there is none (skip) and when that is a
        // failure (any reason but "no hardware decoder here", or
        // `ONE_ONE_REQUIRE_HW_H264=1`).
        let Some((adapter, probe)) = testing::hardware_decoder_or_skip() else {
            return;
        };
        drop(probe);
        assert_eq!(live_decoders(), 0);
        for (requested, reason) in [
            (PictureOverride::NoCopy, PictureReason::Requested),
            (
                PictureOverride::Defaults,
                PictureReason::PlatformDefault(H264Codec::Avc420),
            ),
        ] {
            let loaded = RefCell::new(Vec::new());
            let conditions = PictureConditions {
                requested,
                ..named(adapter.luid)
            };
            let in_force = graphics_in_force(
                GraphicsChoice::Avc420,
                cisco(Library::Loads, &loaded),
                conditions,
            );
            let Some(DecoderInForce::Hardware {
                decoder,
                after_import_failure,
            }) = &in_force.decoder
            else {
                panic!(
                    "{} makes the system decoder, but the search took {:?}",
                    adapter.name,
                    summary(&in_force).1
                );
            };
            let name = decoder.name().to_owned();
            assert!(name.contains("(hardware, "), "{name}");
            assert_eq!(live_decoders(), 1);
            assert!(loaded.borrow().is_empty(), "Cisco's untouched");
            assert_eq!(
                *after_import_failure,
                match requested {
                    PictureOverride::NoCopy => ImportFallback::GpuConversion,
                    _ => ImportFallback::CpuConversion,
                },
                "{requested:?}"
            );
            assert_eq!(
                summary(&in_force),
                (
                    CodecPolicy::new(GraphicsChoice::Avc420),
                    Some(("hardware", name.clone())),
                    Some(H264Details::Decoder(name)),
                    Some(PictureChoice {
                        path: PicturePath::NoCopy,
                        reason,
                    }),
                )
            );
            drop(in_force);
            assert_eq!(live_decoders(), 0);
        }
    }

    /// Conditions under which the search tries the hardware decoder: the
    /// native layer, `nocopy`, an adapter and a frame store.
    fn asking_for_no_copy() -> PictureConditions {
        PictureConditions {
            display: crate::renderer::display_path::Path::Native,
            requested: PictureOverride::NoCopy,
            adapter: RenderAdapter::Unnamed,
            store: FrameStore::Present,
            ..PictureConditions::canvas()
        }
    }

    // Task 7.2 (requirements 3.1, 4.1): where no copy is the path, the
    // hardware decoder is tried first and, made, is the connection's
    // decoder: H.264 is offered with it, Cisco's library is not touched,
    // the details name it, and the choice is no copy for a decoder of
    // surfaces (conversion on the GPU for one of planes).
    #[test]
    fn the_hardware_decoder_is_tried_first_where_no_copy_is_the_path() {
        for library in LIBRARIES {
            for (output, picture) in [
                (
                    PictureOutput::Surfaces,
                    PictureChoice {
                        path: PicturePath::NoCopy,
                        reason: PictureReason::Requested,
                    },
                ),
                (
                    PictureOutput::Planes,
                    PictureChoice {
                        path: PicturePath::GpuConversion,
                        reason: PictureReason::NoDecoderSurfaces,
                    },
                ),
            ] {
                let loaded = RefCell::new(Vec::new());
                let asked = RefCell::new(Vec::new());
                let in_force = graphics_in_force_with(
                    GraphicsChoice::Avc420,
                    |adapter| {
                        asked.borrow_mut().push(adapter);
                        Ok(Box::new(FakeHardware { output }) as Box<dyn PictureDecoder>)
                    },
                    cisco(library, &loaded),
                    asking_for_no_copy(),
                );
                let case = format!("{library:?} {output:?}");
                assert_eq!(*asked.borrow(), [RenderAdapter::Unnamed], "{case}");
                assert!(loaded.borrow().is_empty(), "Cisco's untouched: {case}");
                assert_eq!(
                    summary(&in_force),
                    (
                        CodecPolicy::new(GraphicsChoice::Avc420),
                        Some(("hardware", "Fake hardware decoder".to_owned())),
                        Some(H264Details::Decoder("Fake hardware decoder".into())),
                        Some(picture),
                    ),
                    "{case}"
                );
            }
        }
    }

    // The Windows default (maintainer, 8 December 2026), on every platform
    // the test runs on: unset, a host set to H.264 on the native layer gets
    // the hardware decoder first, for AVC420 and AVC444, and its path is no
    // copy, by default. Where the decoder cannot be made (none on the
    // adapter, as on the software adapter of a virtual machine; none free;
    // no Media Foundation), is not tried (no device yet, no frame store, or
    // it failed on the host), the session is today's default exactly: the
    // same codecs, decoder and details, conversion on the CPU (never on the
    // GPU, which is no default), with a reason that says why there is no
    // hardware decoder. The canvas and `cpu` never ask for it.
    #[test]
    fn the_windows_default_is_no_copy_and_falls_back_to_todays_path() {
        let windows = PictureConditions {
            display: crate::renderer::display_path::Path::Native,
            requested: PictureOverride::Defaults,
            defaults: PictureDefaults::of(Platform::Windows),
            adapter: RenderAdapter::Unnamed,
            store: FrameStore::Present,
            ..PictureConditions::canvas()
        };
        let today = |conditions: PictureConditions| PictureConditions {
            defaults: PictureDefaults::of(Platform::Linux),
            ..conditions
        };
        #[cfg(windows)]
        let unavailable = {
            use crate::rdp::h264::media_foundation::Unavailable;
            vec![
                NotAvailable::NotBuilt,
                NotAvailable::MediaFoundation(Unavailable::NoneFree),
                NotAvailable::MediaFoundation(Unavailable::NoAdapter),
                NotAvailable::MediaFoundation(Unavailable::NoH264Profile),
            ]
        };
        #[cfg(not(windows))]
        let unavailable = [NotAvailable::NotBuilt];
        for host in [GraphicsChoice::Avc420, GraphicsChoice::Avc444] {
            let codec = H264Codec::in_force(CodecPolicy::new(host)).expect("H.264");
            for library in LIBRARIES {
                let case = format!("{host:?} {library:?}");
                // Made: no copy, by default, whatever Cisco's library does.
                let loaded = RefCell::new(Vec::new());
                let made = graphics_in_force_with(
                    host,
                    |_| {
                        Ok(Box::new(FakeHardware {
                            output: PictureOutput::Surfaces,
                        }) as Box<dyn PictureDecoder>)
                    },
                    cisco(library, &loaded),
                    windows,
                );
                assert!(loaded.borrow().is_empty(), "Cisco's untouched: {case}");
                assert_eq!(
                    summary(&made),
                    (
                        CodecPolicy::new(host),
                        Some(("hardware", "Fake hardware decoder".to_owned())),
                        Some(H264Details::Decoder("Fake hardware decoder".into())),
                        Some(PictureChoice {
                            path: PicturePath::NoCopy,
                            reason: PictureReason::PlatformDefault(codec),
                        }),
                    ),
                    "{case}"
                );
                let Some(DecoderInForce::Hardware {
                    after_import_failure,
                    ..
                }) = made.decoder
                else {
                    panic!("{case}: the hardware decoder in force");
                };
                assert_eq!(
                    after_import_failure,
                    ImportFallback::CpuConversion,
                    "{case}: a failed import leads to today's path"
                );

                // Not made, or not tried: today's default, saying why.
                let mut cases: Vec<(PictureConditions, Option<NotAvailable>, HardwareAbsent)> =
                    unavailable
                        .iter()
                        .map(|why| (windows, Some(*why), HardwareAbsent::NotMade(*why)))
                        .collect();
                cases.extend([
                    (
                        PictureConditions {
                            adapter: RenderAdapter::NotYet,
                            ..windows
                        },
                        None,
                        HardwareAbsent::NotTried(Skipped::NoAdapter),
                    ),
                    (
                        PictureConditions {
                            store: FrameStore::Absent,
                            ..windows
                        },
                        None,
                        HardwareAbsent::NotTried(Skipped::NoFrameStore),
                    ),
                    (
                        PictureConditions {
                            host: HostDecoder::FailedEarlier,
                            ..windows
                        },
                        None,
                        HardwareAbsent::NotTried(Skipped::FailedOnHost),
                    ),
                ]);
                for (conditions, answer, why) in cases {
                    let case = format!("{case} {conditions:?} {answer:?}");
                    let asked = RefCell::new(0);
                    let in_force = graphics_in_force_with(
                        host,
                        |_| {
                            *asked.borrow_mut() += 1;
                            Err(answer.expect("asked only where it is tried"))
                        },
                        cisco(library, &RefCell::new(Vec::new())),
                        conditions,
                    );
                    assert_eq!(*asked.borrow(), usize::from(answer.is_some()), "{case}");
                    let today = software_in_force(
                        host,
                        cisco(library, &RefCell::new(Vec::new())),
                        today(conditions),
                    );
                    let (codecs, decoder, h264, picture) = summary(&in_force);
                    let (today_codecs, today_decoder, today_h264, today_picture) = summary(&today);
                    assert_eq!(
                        (codecs, decoder, h264),
                        (
                            today_codecs,
                            today_decoder,
                            with_hardware(today_h264, Some(why))
                        ),
                        "{case}"
                    );
                    assert_eq!(
                        picture.map(|choice| choice.path),
                        today_picture.map(|choice| choice.path),
                        "{case}"
                    );
                    if let Some(picture) = picture {
                        assert_eq!(
                            picture,
                            PictureChoice {
                                path: PicturePath::CpuConversion,
                                reason: PictureReason::NoHardwareDecoder(why),
                            },
                            "{case}"
                        );
                    }
                }
            }
        }

        // The canvas and `cpu`: never asked, today's path for today's reason.
        for (conditions, reason) in [
            (
                PictureConditions {
                    display: crate::renderer::display_path::Path::Canvas,
                    ..windows
                },
                PictureReason::Canvas,
            ),
            (
                PictureConditions {
                    requested: PictureOverride::Cpu,
                    ..windows
                },
                PictureReason::Requested,
            ),
        ] {
            let in_force = graphics_in_force_with(
                GraphicsChoice::Avc444,
                |_| panic!("not asked for {conditions:?}"),
                cisco(Library::Loads, &RefCell::new(Vec::new())),
                conditions,
            );
            assert_eq!(
                in_force.picture,
                Some(PictureChoice {
                    path: PicturePath::CpuConversion,
                    reason,
                })
            );
        }
    }

    // Task 4.2: a host set to AVC444 gets the hardware decoder exactly where
    // one set to AVC420 does (no copy the path, a frame store, an adapter),
    // and the connection offers AVC444, the user's choice, as it does with
    // Cisco's decoder: the client never offers a mode the user did not
    // choose. Everywhere else, the default included, the search and its
    // result are the ones before step 2.
    #[test]
    fn a_host_set_to_avc444_gets_the_hardware_decoder_where_no_copy_is_the_path() {
        for library in LIBRARIES {
            for conditions in [asking_for_no_copy()].into_iter().chain(every_condition()) {
                let loaded = RefCell::new(Vec::new());
                let asked = RefCell::new(0);
                let in_force = graphics_in_force_with(
                    GraphicsChoice::Avc444,
                    |_| {
                        *asked.borrow_mut() += 1;
                        Ok(Box::new(FakeHardware {
                            output: PictureOutput::Surfaces,
                        }) as Box<dyn PictureDecoder>)
                    },
                    cisco(library, &loaded),
                    conditions,
                );
                let case = format!("{library:?} {conditions:?}");
                let before = software_in_force(
                    GraphicsChoice::Avc444,
                    cisco(library, &RefCell::new(Vec::new())),
                    conditions,
                );
                match conditions.hardware_search(H264Codec::Avc444) {
                    HardwareSearch::Try(_) => {
                        assert_eq!(*asked.borrow(), 1, "{case}");
                        assert!(loaded.borrow().is_empty(), "Cisco's untouched: {case}");
                        assert_eq!(
                            summary(&in_force),
                            (
                                CodecPolicy::new(GraphicsChoice::Avc444),
                                Some(("hardware", "Fake hardware decoder".to_owned())),
                                Some(H264Details::Decoder("Fake hardware decoder".into())),
                                Some(choose_picture_path(
                                    &conditions.facts(H264Codec::Avc444, PictureOutput::Surfaces)
                                )),
                            ),
                            "{case}"
                        );
                        assert_eq!(
                            in_force.picture.map(|picture| picture.path),
                            Some(PicturePath::NoCopy),
                            "{case}"
                        );
                    }
                    HardwareSearch::Skip(why) => {
                        assert_eq!(*asked.borrow(), 0, "{case}");
                        let why =
                            (why != Skipped::NotChosen).then_some(HardwareAbsent::NotTried(why));
                        assert_eq!(summary(&in_force), as_before(&before, why), "{case}");
                    }
                }
            }
        }
        assert_eq!(
            asking_for_no_copy().hardware_search(H264Codec::Avc444),
            HardwareSearch::Try(RenderAdapter::Unnamed)
        );
    }

    // Task 7.2 (requirement 3.5): once the layer failed to import a surface
    // of the session, a connection (a reconnect on the same session) does
    // not try the hardware decoder: it decodes with today's decoder and
    // converts on the GPU, and the details say why. Before the layer has an
    // adapter, or without a frame store, or (task 7.3) once it failed on the
    // host, the hardware decoder is not tried either, the choice is today's,
    // and the details say why.
    #[test]
    fn after_a_failed_import_the_search_starts_on_planes_with_the_reason() {
        fn hook(
            asked: &RefCell<usize>,
        ) -> impl FnOnce(RenderAdapter) -> Result<Box<dyn PictureDecoder>, NotAvailable> + '_
        {
            move |_| {
                *asked.borrow_mut() += 1;
                Ok(Box::new(FakeHardware {
                    output: PictureOutput::Surfaces,
                }))
            }
        }
        let cases = [
            (
                PictureConditions {
                    imports: Imports::Failed(ImportError::NoHandle),
                    ..asking_for_no_copy()
                },
                PictureReason::ImportFailed(ImportError::NoHandle),
            ),
            (
                PictureConditions {
                    adapter: RenderAdapter::NotYet,
                    ..asking_for_no_copy()
                },
                PictureReason::NoHardwareDecoder(HardwareAbsent::NotTried(Skipped::NoAdapter)),
            ),
            (
                PictureConditions {
                    store: FrameStore::Absent,
                    ..asking_for_no_copy()
                },
                PictureReason::NoHardwareDecoder(HardwareAbsent::NotTried(Skipped::NoFrameStore)),
            ),
            (
                PictureConditions {
                    host: HostDecoder::FailedEarlier,
                    ..asking_for_no_copy()
                },
                PictureReason::NoHardwareDecoder(HardwareAbsent::NotTried(Skipped::FailedOnHost)),
            ),
        ];
        for (conditions, reason) in cases {
            let (asked, loaded) = (RefCell::new(0), RefCell::new(Vec::new()));
            let in_force = graphics_in_force_with(
                GraphicsChoice::Avc420,
                hook(&asked),
                cisco(Library::Loads, &loaded),
                conditions,
            );
            assert_eq!(*asked.borrow(), 0, "{conditions:?}");
            assert_eq!(
                summary(&in_force),
                (
                    CodecPolicy::new(GraphicsChoice::Avc420),
                    Some(("ready", "Cisco OpenH264 2.7.0".to_owned())),
                    Some(H264Details::Decoder("Cisco OpenH264 2.7.0".into())),
                    Some(PictureChoice {
                        path: PicturePath::GpuConversion,
                        reason,
                    }),
                ),
                "{conditions:?}"
            );
        }
        assert_eq!(
            PictureChoice {
                path: PicturePath::GpuConversion,
                reason: PictureReason::ImportFailed(ImportError::NoHandle),
            }
            .to_string(),
            "conversion on the GPU (the layer could not import the decoder's pictures (the \
             decoder's picture has no handle the layer can open))"
        );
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
        let Some(DecoderInForce::Ready(ready)) = in_force.decoder else {
            panic!("Cisco's library loads");
        };
        let mut decoder = ready.decoder;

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
    pub(crate) fn access_units(stream: &[u8]) -> Vec<&[u8]> {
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
