//! The path of a connection's H.264 pictures (spec rdp-h264-zero-copy,
//! requirement 4; design "Picture path") and the decoder seam that yields
//! them (design "PictureDecoder").
//!
//! The choice is a pure function of facts known when the connection's
//! graphics are decided, so every combination is tested without a GPU or a
//! host. It is made after the codec policy and only reads it: no path ever
//! changes what is advertised (requirement 4.4).
//!
//! The seam gives one picture per access unit whatever the decoder;
//! `PlanesDecoder` makes any upstream decoder one (requirements 2.2, 7.1).

use std::fmt;

use ironrdp_egfx::decode::{DecoderError, DecoderResult, H264Decoder, Yuv420Frame};

use crate::rdp::codec_policy::CodecPolicy;
use crate::rdp::h264::connection::ReadyDecoder;
use crate::renderer::display_path::{self, Platform};
use crate::renderer::picture::{Picture, PicturePath};
use crate::renderer::yuv::{Chroma, YuvFrame, YuvMatrix};
use crate::store::connections::GraphicsChoice;

/// The environment variable that overrides the platform's defaults, so the
/// paths can be measured against each other on one machine (requirement
/// 4.3).
pub const PICTURE_ENV: &str = "ONE_ONE_H264_PICTURE";

/// `ONE_ONE_H264_PICTURE`: unset lets the platform's defaults decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureOverride {
    /// Unset: the platform's defaults decide.
    Defaults,
    /// `cpu`: today's path.
    Cpu,
    /// `convert`: step 1 without step 2.
    Convert,
    /// `nocopy`: step 2, then step 1, whatever the defaults say.
    NoCopy,
}

impl PictureOverride {
    /// Parses the variable; an unknown value is ignored with a warning.
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            None | Some("") => Self::Defaults,
            Some("cpu") => Self::Cpu,
            Some("convert") => Self::Convert,
            Some("nocopy") => Self::NoCopy,
            Some(other) => {
                log::warn!(
                    "{PICTURE_ENV}={other} is not cpu, convert or nocopy; the defaults decide"
                );
                Self::Defaults
            }
        }
    }

    /// The variable as the process sees it now.
    pub fn from_env() -> Self {
        Self::parse(std::env::var(PICTURE_ENV).ok().as_deref())
    }
}

/// The H.264 codec in force on a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264Codec {
    Avc420,
    Avc444,
}

impl H264Codec {
    /// The H.264 codec `codecs` advertises; `None` without H.264, where no
    /// picture path is chosen.
    pub fn in_force(codecs: CodecPolicy) -> Option<Self> {
        match codecs.choice() {
            GraphicsChoice::Avc420 => Some(Self::Avc420),
            GraphicsChoice::Avc444 => Some(Self::Avc444),
            GraphicsChoice::Automatic | GraphicsChoice::RemoteFx => None,
        }
    }
}

impl fmt::Display for H264Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Avc420 => "AVC420",
            Self::Avc444 => "AVC444",
        })
    }
}

/// What a decoder hands over (design "PictureDecoder").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureOutput {
    /// Planes in main memory: the software decoder, or a hardware decoder
    /// with read-back.
    Planes,
    /// Surfaces of a hardware decoder, on the GPU.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the hardware decoders of step 2 yield surfaces")
    )]
    Surfaces,
}

/// An H.264 decoder as the graphics tap uses it.
pub trait PictureDecoder: Send {
    /// One picture for one access unit; never holds a picture back.
    fn decode(&mut self, access_unit: &[u8]) -> DecoderResult<Picture>;

    /// The name the session details show.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the details take the name from the connection")
    )]
    fn name(&self) -> &str;

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the hardware decoders of step 2 yield surfaces")
    )]
    fn output(&self) -> PictureOutput;

    /// Asks for planes from now on; a decoder that only has planes ignores
    /// it.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the hardware decoders of step 2 yield surfaces")
    )]
    fn use_planes(&mut self);

    /// Finishes starting the decoder and says whether it can decode, as
    /// upstream's `H264Decoder::wait_until_ready`. Called once when the
    /// graphics channel opens, before any H.264 capability is advertised
    /// (the upstream client behind the tap calls it where it calls its own
    /// decoder's); with `false` no H.264 is advertised.
    fn wait_until_ready(&mut self) -> bool;

    /// Drops the decoder's stream state, as upstream's `H264Decoder::reset`.
    /// Called where upstream resets its own decoder: on a graphics reset
    /// (`ResetGraphics`) and a protocol reset; the host then starts again
    /// with an IDR picture.
    fn reset(&mut self);
}

/// Any upstream decoder that returns planes (Cisco's, VA-API with
/// read-back) as a picture decoder.
pub struct PlanesDecoder {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the details take the name from the connection")
    )]
    name: String,
    decoder: Box<dyn H264Decoder>,
}

/// A decoder that returns only RGBA, handed back: planes cannot be made
/// from RGBA, so it stays with the upstream client on today's path.
pub struct RgbaOnly(pub ReadyDecoder);

impl fmt::Debug for RgbaOnly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RgbaOnly").field(&self.0.name).finish()
    }
}

impl fmt::Display for RgbaOnly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} returns RGBA only, no YUV planes", self.0.name)
    }
}

impl std::error::Error for RgbaOnly {}

impl PlanesDecoder {
    /// Wraps the decoder `find_decoder` returned. A decoder whose
    /// `supports_yuv420()` is false is handed back in [`RgbaOnly`].
    pub fn new(ready: ReadyDecoder) -> Result<Self, RgbaOnly> {
        if !ready.decoder.supports_yuv420() {
            return Err(RgbaOnly(ready));
        }
        let ReadyDecoder { name, decoder } = ready;
        Ok(Self { name, decoder })
    }
}

impl PictureDecoder for PlanesDecoder {
    fn decode(&mut self, access_unit: &[u8]) -> DecoderResult<Picture> {
        let frame = self.decoder.decode_yuv420(access_unit)?;
        Ok(Picture::Planes(i420(&frame)?))
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn output(&self) -> PictureOutput {
        PictureOutput::Planes
    }

    fn use_planes(&mut self) {}

    fn wait_until_ready(&mut self) -> bool {
        self.decoder.wait_until_ready()
    }

    fn reset(&mut self) {
        self.decoder.reset();
    }
}

/// `frame`'s planes as tight I420: rows exactly as wide as the picture
/// (chroma rounded up), whatever the decoder's strides were. AVC420 streams
/// convert with MS-RDPEGFX's full-range BT.709, as upstream's `to_rgba`.
fn i420(frame: &Yuv420Frame) -> DecoderResult<YuvFrame> {
    let (width, height) = (frame.width(), frame.height());
    let (luma_rows, chroma_rows) = (usize::from(height), usize::from(height.div_ceil(2)));
    Ok(YuvFrame {
        width: u32::from(width),
        height: u32::from(height),
        y: rows(luma_rows, |row| frame.luma_row(row))?,
        y_stride: u32::from(width),
        chroma: Chroma::Planar {
            u: rows(chroma_rows, |row| frame.u_row(row))?,
            v: rows(chroma_rows, |row| frame.v_row(row))?,
        },
        chroma_stride: u32::from(width.div_ceil(2)),
        matrix: YuvMatrix::Bt709FullRdpegfx,
    })
}

/// Rows `0..count` of a plane, back to back.
fn rows<'a>(count: usize, row: impl Fn(usize) -> Option<&'a [u8]>) -> DecoderResult<Vec<u8>> {
    let mut plane = Vec::new();
    for index in 0..count {
        let bytes = row(index).ok_or_else(|| DecoderError::msg("YUV 4:2:0 row missing"))?;
        plane.extend_from_slice(bytes);
    }
    Ok(plane)
}

/// Whether measurement made a step the default for a codec on a platform
/// (requirements 9.3, 9.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adoption {
    /// Measured: less CPU time per session and no longer time to the shown
    /// picture.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "a step becomes a default only after measurement")
    )]
    Adopted,
    /// Not measured, or not better: today's path stays the default.
    NotAdopted,
}

/// The defaults of both steps for one codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepDefaults {
    /// Step 2.
    pub no_copy: Adoption,
    /// Step 1.
    pub conversion: Adoption,
}

/// A platform's defaults per step and per codec. AVC420 can become a
/// default before AVC444 is measured (maintainer, 5 December 2026).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureDefaults {
    pub avc420: StepDefaults,
    pub avc444: StepDefaults,
}

impl PictureDefaults {
    /// Neither step adopted for either codec.
    const TODAY: Self = Self {
        avc420: StepDefaults {
            no_copy: Adoption::NotAdopted,
            conversion: Adoption::NotAdopted,
        },
        avc444: StepDefaults {
            no_copy: Adoption::NotAdopted,
            conversion: Adoption::NotAdopted,
        },
    };

    /// The defaults on `platform`. Each line changes only with a
    /// measurement on that platform recorded in `measurements.md`
    /// (requirements 7.3, 9.3, 9.4).
    pub const fn of(platform: Platform) -> Self {
        match platform {
            Platform::Windows => Self::TODAY,
            Platform::MacOs => Self::TODAY,
            Platform::Linux => Self::TODAY,
            Platform::Other => Self::TODAY,
        }
    }

    fn for_codec(self, codec: H264Codec) -> StepDefaults {
        match codec {
            H264Codec::Avc420 => self.avc420,
            H264Codec::Avc444 => self.avc444,
        }
    }
}

/// Everything the picture path is chosen from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureFacts {
    /// The display path in force for the session.
    pub display: display_path::Path,
    pub codec: H264Codec,
    /// What the connection's decoder hands over.
    pub output: PictureOutput,
    pub defaults: PictureDefaults,
    pub requested: PictureOverride,
}

/// The facts of a connection that do not depend on its graphics: known
/// before the codec policy is decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureConditions {
    pub display: display_path::Path,
    pub requested: PictureOverride,
    pub defaults: PictureDefaults,
}

impl PictureConditions {
    /// The conditions of a connection shown by `display` on this platform,
    /// with `ONE_ONE_H264_PICTURE` as it is now.
    pub fn for_connection(display: display_path::Path) -> Self {
        Self {
            display,
            requested: PictureOverride::from_env(),
            defaults: PictureDefaults::of(Platform::current()),
        }
    }

    /// The canvas with this platform's defaults and no override.
    #[cfg(test)]
    pub fn canvas() -> Self {
        Self {
            display: display_path::Path::Canvas,
            requested: PictureOverride::Defaults,
            defaults: PictureDefaults::of(Platform::current()),
        }
    }

    pub fn facts(self, codec: H264Codec, output: PictureOutput) -> PictureFacts {
        PictureFacts {
            display: self.display,
            codec,
            output,
            defaults: self.defaults,
            requested: self.requested,
        }
    }
}

/// Why a path was chosen; the text fills the session details' reason
/// (requirement 5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureReason {
    /// The canvas shows the session: today's path (requirement 2.4).
    Canvas,
    /// `ONE_ONE_H264_PICTURE` asks for this path.
    Requested,
    /// No copy was asked for or is the default, but the decoder hands over
    /// planes in main memory.
    NoDecoderSurfaces,
    /// The platform's default for this codec.
    PlatformDefault(H264Codec),
    /// This path was chosen, but 1-1 cannot take it yet: the pictures are
    /// converted on the CPU.
    NotBuilt(PicturePath),
    /// This path was chosen, but 1-1 cannot take it for this codec yet: the
    /// upstream client converts its pictures on the CPU.
    NotBuiltFor(PicturePath, H264Codec),
    /// The decoder returns RGBA, from which no path but today's can start.
    RgbaOnly,
}

impl fmt::Display for PictureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canvas => f.write_str("the canvas shows the session"),
            Self::Requested => write!(f, "chosen with {PICTURE_ENV}"),
            Self::NoDecoderSurfaces => f.write_str("the decoder hands over planes in main memory"),
            Self::PlatformDefault(codec) => write!(f, "the default for {codec} on this platform"),
            Self::NotBuilt(chosen) => write!(f, "{chosen} is not built yet"),
            Self::NotBuiltFor(chosen, codec) => write!(f, "{chosen} is not built yet for {codec}"),
            Self::RgbaOnly => f.write_str("the decoder returns RGBA only"),
        }
    }
}

/// Why the graphics tap does not take a connection's pictures although its
/// path asks for the tap (task 2.4): the upstream client keeps the decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapRefusal {
    /// The tap does not decode this codec yet.
    Codec(H264Codec),
    /// The decoder returns RGBA only.
    RgbaOnly,
}

/// The path chosen for a connection and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureChoice {
    pub path: PicturePath,
    pub reason: PictureReason,
}

impl PictureChoice {
    /// The path the pictures take while only conversion on the CPU is
    /// built. The session's details and the summary's counts report this
    /// path (requirement 6.1); the graphics channel is set up for the path
    /// chosen (`egfx::GraphicsProcessor::for_picture`).
    pub fn in_effect(self) -> Self {
        match self.path {
            PicturePath::CpuConversion => self,
            chosen @ (PicturePath::GpuConversion | PicturePath::NoCopy) => Self {
                path: PicturePath::CpuConversion,
                reason: PictureReason::NotBuilt(chosen),
            },
        }
    }

    /// The path the pictures take in effect when the tap does not take them
    /// for `refusal`: conversion on the CPU by the upstream client, saying
    /// why, unless conversion on the CPU was chosen anyway.
    pub fn without_tap(self, refusal: TapRefusal) -> Self {
        let chosen = match self.path {
            PicturePath::CpuConversion => return self,
            chosen @ (PicturePath::GpuConversion | PicturePath::NoCopy) => chosen,
        };
        Self {
            path: PicturePath::CpuConversion,
            reason: match refusal {
                TapRefusal::Codec(codec) => PictureReason::NotBuiltFor(chosen, codec),
                TapRefusal::RgbaOnly => PictureReason::RgbaOnly,
            },
        }
    }
}

impl fmt::Display for PictureChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.path, self.reason)
    }
}

/// The picture path for these facts: no copy, then conversion on the GPU,
/// then today's path (requirement 4.1). The canvas always keeps today's
/// path (requirement 2.4); on the native layer `ONE_ONE_H264_PICTURE`
/// decides when set, otherwise the codec's defaults on this platform.
pub fn choose_picture_path(facts: &PictureFacts) -> PictureChoice {
    let choice = |path, reason| PictureChoice { path, reason };
    if facts.display == display_path::Path::Canvas {
        return choice(PicturePath::CpuConversion, PictureReason::Canvas);
    }
    match (facts.requested, facts.output) {
        (PictureOverride::Cpu, _) => choice(PicturePath::CpuConversion, PictureReason::Requested),
        (PictureOverride::Convert, _) => {
            choice(PicturePath::GpuConversion, PictureReason::Requested)
        }
        (PictureOverride::NoCopy, PictureOutput::Surfaces) => {
            choice(PicturePath::NoCopy, PictureReason::Requested)
        }
        (PictureOverride::NoCopy, PictureOutput::Planes) => {
            choice(PicturePath::GpuConversion, PictureReason::NoDecoderSurfaces)
        }
        (PictureOverride::Defaults, output) => {
            let steps = facts.defaults.for_codec(facts.codec);
            // Why the path is not no copy, when it is not.
            let reason = match (steps.no_copy, output) {
                (Adoption::Adopted, PictureOutput::Surfaces) => {
                    return choice(
                        PicturePath::NoCopy,
                        PictureReason::PlatformDefault(facts.codec),
                    );
                }
                (Adoption::Adopted, PictureOutput::Planes) => PictureReason::NoDecoderSurfaces,
                (Adoption::NotAdopted, _) => PictureReason::PlatformDefault(facts.codec),
            };
            match steps.conversion {
                Adoption::Adopted => choice(PicturePath::GpuConversion, reason),
                Adoption::NotAdopted => choice(PicturePath::CpuConversion, reason),
            }
        }
    }
}

#[cfg(test)]
mod decoder_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::display_path::Path;

    const DISPLAYS: [Path; 2] = [Path::Native, Path::Canvas];
    const CODECS: [H264Codec; 2] = [H264Codec::Avc420, H264Codec::Avc444];
    const OUTPUTS: [PictureOutput; 2] = [PictureOutput::Planes, PictureOutput::Surfaces];
    const OVERRIDES: [PictureOverride; 4] = [
        PictureOverride::Defaults,
        PictureOverride::Cpu,
        PictureOverride::Convert,
        PictureOverride::NoCopy,
    ];
    const ADOPTIONS: [Adoption; 2] = [Adoption::Adopted, Adoption::NotAdopted];

    fn flipped(adoption: Adoption) -> Adoption {
        match adoption {
            Adoption::Adopted => Adoption::NotAdopted,
            Adoption::NotAdopted => Adoption::Adopted,
        }
    }

    /// Defaults with `steps` for `codec` and the opposite for the other
    /// codec, so a choice that reads the wrong codec's defaults shows.
    fn defaults(codec: H264Codec, steps: StepDefaults) -> PictureDefaults {
        let other = StepDefaults {
            no_copy: flipped(steps.no_copy),
            conversion: flipped(steps.conversion),
        };
        match codec {
            H264Codec::Avc420 => PictureDefaults {
                avc420: steps,
                avc444: other,
            },
            H264Codec::Avc444 => PictureDefaults {
                avc420: other,
                avc444: steps,
            },
        }
    }

    fn all_step_defaults() -> impl Iterator<Item = StepDefaults> {
        ADOPTIONS.into_iter().flat_map(|no_copy| {
            ADOPTIONS.into_iter().map(move |conversion| StepDefaults {
                no_copy,
                conversion,
            })
        })
    }

    /// Every combination of facts and override.
    fn all_facts() -> Vec<PictureFacts> {
        let mut all = Vec::new();
        for display in DISPLAYS {
            for codec in CODECS {
                for output in OUTPUTS {
                    for requested in OVERRIDES {
                        for steps in all_step_defaults() {
                            all.push(PictureFacts {
                                display,
                                codec,
                                output,
                                defaults: defaults(codec, steps),
                                requested,
                            });
                        }
                    }
                }
            }
        }
        all
    }

    fn choice(path: PicturePath, reason: PictureReason) -> PictureChoice {
        PictureChoice { path, reason }
    }

    // Requirement 2.4: the canvas keeps today's path, whatever is asked for.
    #[test]
    fn the_canvas_always_converts_on_the_cpu() {
        for facts in all_facts()
            .into_iter()
            .filter(|f| f.display == Path::Canvas)
        {
            assert_eq!(
                choose_picture_path(&facts),
                choice(PicturePath::CpuConversion, PictureReason::Canvas),
                "{facts:?}"
            );
        }
    }

    // Requirement 4.3: on the native layer the variable decides over the
    // defaults; `nocopy` goes on to step 1 without surfaces.
    #[test]
    fn on_the_native_layer_the_variable_wins_over_the_defaults() {
        let native = all_facts()
            .into_iter()
            .filter(|f| f.display == Path::Native);
        for facts in native {
            let expected = match (facts.requested, facts.output) {
                (PictureOverride::Defaults, _) => continue,
                (PictureOverride::Cpu, _) => {
                    choice(PicturePath::CpuConversion, PictureReason::Requested)
                }
                (PictureOverride::Convert, _) => {
                    choice(PicturePath::GpuConversion, PictureReason::Requested)
                }
                (PictureOverride::NoCopy, PictureOutput::Surfaces) => {
                    choice(PicturePath::NoCopy, PictureReason::Requested)
                }
                (PictureOverride::NoCopy, PictureOutput::Planes) => {
                    choice(PicturePath::GpuConversion, PictureReason::NoDecoderSurfaces)
                }
            };
            assert_eq!(choose_picture_path(&facts), expected, "{facts:?}");
        }
    }

    // Requirements 4.1, 9.3, 9.4: unset, the codec's defaults decide in the
    // order no copy, conversion on the GPU, conversion on the CPU.
    #[test]
    fn unset_the_defaults_of_the_codec_decide_in_order() {
        use Adoption::{Adopted, NotAdopted};
        use PictureOutput::{Planes, Surfaces};
        use PicturePath::{CpuConversion, GpuConversion, NoCopy};
        // (output, no copy, conversion) -> (path, the default decided)
        let table = [
            (Surfaces, Adopted, Adopted, NoCopy, true),
            (Surfaces, Adopted, NotAdopted, NoCopy, true),
            (Surfaces, NotAdopted, Adopted, GpuConversion, true),
            (Surfaces, NotAdopted, NotAdopted, CpuConversion, true),
            (Planes, Adopted, Adopted, GpuConversion, false),
            (Planes, Adopted, NotAdopted, CpuConversion, false),
            (Planes, NotAdopted, Adopted, GpuConversion, true),
            (Planes, NotAdopted, NotAdopted, CpuConversion, true),
        ];
        for codec in CODECS {
            for (output, no_copy, conversion, path, by_default) in table {
                let facts = PictureFacts {
                    display: Path::Native,
                    codec,
                    output,
                    defaults: defaults(
                        codec,
                        StepDefaults {
                            no_copy,
                            conversion,
                        },
                    ),
                    requested: PictureOverride::Defaults,
                };
                let reason = if by_default {
                    PictureReason::PlatformDefault(codec)
                } else {
                    PictureReason::NoDecoderSurfaces
                };
                assert_eq!(
                    choose_picture_path(&facts),
                    choice(path, reason),
                    "{facts:?}"
                );
            }
        }
    }

    // Requirement 9.4: no step is a default anywhere yet, so every platform
    // keeps today's path whatever the decoder hands over.
    #[test]
    fn every_default_is_conversion_on_the_cpu() {
        let platforms = [
            Platform::Windows,
            Platform::MacOs,
            Platform::Linux,
            Platform::Other,
        ];
        for platform in platforms {
            for codec in CODECS {
                for output in OUTPUTS {
                    let facts = PictureFacts {
                        display: Path::Native,
                        codec,
                        output,
                        defaults: PictureDefaults::of(platform),
                        requested: PictureOverride::Defaults,
                    };
                    assert_eq!(
                        choose_picture_path(&facts),
                        choice(
                            PicturePath::CpuConversion,
                            PictureReason::PlatformDefault(codec)
                        ),
                        "{platform:?} {codec:?} {output:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_variable_takes_three_values_and_otherwise_leaves_it_to_the_defaults() {
        let cases = [
            (None, PictureOverride::Defaults),
            (Some(""), PictureOverride::Defaults),
            (Some("  "), PictureOverride::Defaults),
            (Some("cpu"), PictureOverride::Cpu),
            (Some(" CPU "), PictureOverride::Cpu),
            (Some("convert"), PictureOverride::Convert),
            (Some("nocopy"), PictureOverride::NoCopy),
            (Some("NoCopy"), PictureOverride::NoCopy),
            (Some("gpu"), PictureOverride::Defaults),
            (Some("no-copy"), PictureOverride::Defaults),
        ];
        for (value, expected) in cases {
            assert_eq!(PictureOverride::parse(value), expected, "{value:?}");
        }
    }

    // No picture path without H.264 in force (requirement 4.4: it follows
    // the policy, it does not make it).
    #[test]
    fn only_an_h264_choice_in_force_has_a_codec() {
        let cases = [
            (GraphicsChoice::Automatic, None),
            (GraphicsChoice::RemoteFx, None),
            (GraphicsChoice::Avc420, Some(H264Codec::Avc420)),
            (GraphicsChoice::Avc444, Some(H264Codec::Avc444)),
        ];
        for (choice, codec) in cases {
            assert_eq!(
                H264Codec::in_force(CodecPolicy::new(choice)),
                codec,
                "{choice:?}"
            );
        }
    }

    #[test]
    fn the_log_line_names_the_path_and_the_reason() {
        let cases = [
            (
                choice(
                    PicturePath::CpuConversion,
                    PictureReason::PlatformDefault(H264Codec::Avc444),
                ),
                "conversion on the CPU (the default for AVC444 on this platform)",
            ),
            (
                choice(PicturePath::CpuConversion, PictureReason::Canvas),
                "conversion on the CPU (the canvas shows the session)",
            ),
            (
                choice(PicturePath::GpuConversion, PictureReason::Requested),
                "conversion on the GPU (chosen with ONE_ONE_H264_PICTURE)",
            ),
            (
                choice(PicturePath::GpuConversion, PictureReason::NoDecoderSurfaces),
                "conversion on the GPU (the decoder hands over planes in main memory)",
            ),
            (
                choice(PicturePath::NoCopy, PictureReason::Requested),
                "no copy (chosen with ONE_ONE_H264_PICTURE)",
            ),
        ];
        for (choice, line) in cases {
            assert_eq!(choice.to_string(), line);
        }
    }

    // Requirement 6.1 (task 2.3): until a GPU path is built, every choice
    // takes conversion on the CPU in effect, and says what was chosen.
    #[test]
    fn in_effect_the_pictures_are_converted_on_the_cpu_whatever_was_chosen() {
        let reasons = [
            PictureReason::Canvas,
            PictureReason::Requested,
            PictureReason::NoDecoderSurfaces,
            PictureReason::PlatformDefault(H264Codec::Avc420),
        ];
        for reason in reasons {
            let cpu = choice(PicturePath::CpuConversion, reason);
            assert_eq!(cpu.in_effect(), cpu, "{cpu}");
            for chosen in [PicturePath::GpuConversion, PicturePath::NoCopy] {
                assert_eq!(
                    choice(chosen, reason).in_effect(),
                    choice(PicturePath::CpuConversion, PictureReason::NotBuilt(chosen)),
                    "{chosen} ({reason})"
                );
            }
        }
        assert_eq!(
            choice(PicturePath::GpuConversion, PictureReason::Requested)
                .in_effect()
                .to_string(),
            "conversion on the CPU (conversion on the GPU is not built yet)"
        );
        assert_eq!(
            choice(PicturePath::NoCopy, PictureReason::Requested)
                .in_effect()
                .to_string(),
            "conversion on the CPU (no copy is not built yet)"
        );
    }

    // Task 2.4: when the tap does not take the pictures, the upstream client
    // converts them on the CPU and the reason says why; a choice of today's
    // path keeps its own reason.
    #[test]
    fn without_the_tap_the_reason_says_why_the_cpu_converts() {
        let avc444 = TapRefusal::Codec(H264Codec::Avc444);
        for refusal in [avc444, TapRefusal::RgbaOnly] {
            let today = choice(PicturePath::CpuConversion, PictureReason::Canvas);
            assert_eq!(today.without_tap(refusal), today);
        }
        for chosen in [PicturePath::GpuConversion, PicturePath::NoCopy] {
            let asked = choice(chosen, PictureReason::Requested);
            assert_eq!(
                asked.without_tap(avc444),
                choice(
                    PicturePath::CpuConversion,
                    PictureReason::NotBuiltFor(chosen, H264Codec::Avc444)
                )
            );
            assert_eq!(
                asked.without_tap(TapRefusal::RgbaOnly),
                choice(PicturePath::CpuConversion, PictureReason::RgbaOnly)
            );
        }
        assert_eq!(
            choice(PicturePath::NoCopy, PictureReason::Requested)
                .without_tap(avc444)
                .to_string(),
            "conversion on the CPU (no copy is not built yet for AVC444)"
        );
        assert_eq!(
            choice(PicturePath::GpuConversion, PictureReason::Requested)
                .without_tap(TapRefusal::RgbaOnly)
                .to_string(),
            "conversion on the CPU (the decoder returns RGBA only)"
        );
    }
}
