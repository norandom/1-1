//! Codec policy (task 9.1, Req 9.1/9.3/9.5; spec rdp-terminal-graphics
//! requirements 3.1, 4 and 8).
//!
//! Single source of truth for every graphics capability 1-1 advertises. A
//! [`CodecPolicy`] is built from the graphics choice in force for one
//! connection (design "Setting and advertisement"):
//!
//! * [`CodecPolicy::egfx_caps`] - the RDPGFX capability sets advertised when
//!   the EGFX dynamic virtual channel comes up. Automatic: V10_7/V10_6/V10_4,
//!   each with `AVC_DISABLED | SMALL_CACHE`, plus the AVC-free V8 fallback
//!   (the set proven by the task 4.1 probe, checks C1/C2/C3). AVC420: 8.1
//!   with `AVC420_ENABLED`, then V8. AVC444: the 10.x sets without
//!   `AVC_DISABLED`, then the AVC420 sets. RemoteFX: none.
//! * [`CodecPolicy::early_capability_flags`] - the codec-policy bits of the
//!   GCC client early capability flags: `WANT_32_BPP_SESSION`, plus
//!   `SUPPORT_DYN_VC_GFX_PROTOCOL` for every choice but RemoteFX.
//! * [`CodecPolicy::fastpath_bitmap`] - the fast-path bitmap configuration
//!   for sessions without EGFX: 32 bpp, lossless, and no bitmap codec except
//!   the RemoteFX one for the RemoteFX choice.
//!
//! Design-contract type resolution (design.md CodecPolicy L282-292 names were
//! illustrative; resolved against the pinned crate, nothing invented):
//!
//! * `CapsAdvertise` -> `Vec<CapabilitySet>` â€” the return type upstream's
//!   `GraphicsPipelineHandler::capabilities()` advertises (ironrdp-egfx 0.5).
//! * `EarlyCapabilityFlags` -> `ClientEarlyCapabilityFlags` (ironrdp-pdu 0.11,
//!   `ironrdp_pdu::gcc`).
//! * `BitmapCapabilitySet` -> `ironrdp_connector::BitmapConfig` â€” the type the
//!   connector's `Config.bitmap` field consumes; the wire `Bitmap` capability
//!   set is derived from it internally by the connector
//!   (connection_activation.rs, `CapabilitySet::Bitmap` construction).
//!
//! Channel selection and observed update codec are DISTINCT observations
//! (design.md "Codec routing": log channel and actual codec separately; EGFX
//! activity alone is not ClearCodec evidence). [`GraphicsChannel`] types the
//! negotiation-time observation, [`ObservedCodec`] the per-update one; the
//! EGFX adapter (task 9.2) and the error policy (task 9.3) consume both.
//!
//! This module contains NO decode logic â€” it only builds and classifies
//! capability/codec values using the pinned upstream types.

use std::collections::{HashMap, HashSet};
use std::fmt;

use ironrdp_connector::BitmapConfig;
use ironrdp_egfx::pdu::{
    CapabilitiesV8Flags, CapabilitiesV81Flags, CapabilitiesV104Flags, CapabilitiesV107Flags,
    CapabilitySet, Codec1Type, Codec2Type,
};
use ironrdp_pdu::gcc::ClientEarlyCapabilityFlags;
use ironrdp_pdu::rdp::capability_sets::{
    BitmapCodecs, CaptureFlags, Codec, CodecProperty, EntropyBits, RemoteFxContainer, RfxCaps,
    RfxCapset, RfxClientCapsContainer, RfxICap, RfxICapFlags,
};

use crate::rdp::h264::connection::H264Details;
use crate::rdp::h264::picture::PictureChoice;
use crate::renderer::picture::PicturePath;
use crate::store::connections::GraphicsChoice;

/// The graphics advertisement of one connection (task 9.1; spec
/// rdp-terminal-graphics requirement 3.1 and design "Setting and
/// advertisement").
///
/// A pure function of the graphics choice in force, so the connector config
/// builder (`rdp::client::build_connector_config_with_codecs`), the EGFX
/// handler (`rdp::egfx`) and the codec error policy share ONE source. The
/// choice in force is the host's Graphics setting, except that
/// `rdp::h264::connection::graphics_in_force` passes Automatic for an H.264
/// value when no decoder is ready: upstream's own fallback
/// (`GraphicsPipelineClient::start` drops the sets that promise H.264) would
/// leave V8 alone, which is worse than Automatic.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CodecPolicy {
    choice: GraphicsChoice,
}

impl CodecPolicy {
    /// The advertisement for `choice_in_force`.
    pub fn new(choice_in_force: GraphicsChoice) -> Self {
        Self {
            choice: choice_in_force,
        }
    }

    /// The choice in force this advertisement was built from.
    pub fn choice(self) -> GraphicsChoice {
        self.choice
    }

    /// Capability sets advertised on the EGFX channel (RDPGFX_CAPS_ADVANCE),
    /// most capable first: the server picks the most capable set it knows.
    ///
    /// [MS-RDPEGFX] 2.2.3 capability sets carry a version and flags, not a
    /// codec list; ClearCodec, planar and uncompressed come with every
    /// version, and the only codec flags are about H.264: `AVC420_ENABLED`
    /// in 8.1, `AVC_DISABLED` from 10.0 (a 10.x set without it promises
    /// AVC420 and AVC444). So:
    ///
    /// * Automatic: 10.7, 10.6, 10.4 with `AVC_DISABLED`, then V8 - exactly
    ///   what 1-1 advertised before the setting (requirement 4.2).
    /// * AVC420: 8.1 with `AVC420_ENABLED`, then V8. Not a 10.x set, since
    ///   every 10.x set without `AVC_DISABLED` also promises AVC444
    ///   (requirement 4.3).
    /// * AVC444: 10.7, 10.6, 10.4 without `AVC_DISABLED`, then the AVC420
    ///   sets for a server without 10.x.
    /// * RemoteFX: none; the session runs without the graphics pipeline
    ///   (requirement 4.4).
    ///
    /// Every set keeps `SMALL_CACHE` until tasks 1 and 2 decide the cache.
    pub fn egfx_caps(self) -> Vec<CapabilitySet> {
        let v8 = CapabilitySet::V8 {
            flags: CapabilitiesV8Flags::SMALL_CACHE,
        };
        let v8_1_avc420 = CapabilitySet::V8_1 {
            flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
        };
        match self.choice {
            GraphicsChoice::Automatic => {
                let mut caps = Self::egfx_v10(true);
                caps.push(v8);
                caps
            }
            GraphicsChoice::Avc420 => vec![v8_1_avc420, v8],
            GraphicsChoice::Avc444 => {
                let mut caps = Self::egfx_v10(false);
                caps.extend([v8_1_avc420, v8]);
                caps
            }
            GraphicsChoice::RemoteFx => Vec::new(),
        }
    }

    /// 10.7, 10.6 and 10.4 with `SMALL_CACHE`, with or without H.264.
    fn egfx_v10(avc_disabled: bool) -> Vec<CapabilitySet> {
        let (v10_7, v10_4) = if avc_disabled {
            (
                CapabilitiesV107Flags::AVC_DISABLED,
                CapabilitiesV104Flags::AVC_DISABLED,
            )
        } else {
            (
                CapabilitiesV107Flags::empty(),
                CapabilitiesV104Flags::empty(),
            )
        };
        vec![
            CapabilitySet::V10_7 {
                flags: v10_7 | CapabilitiesV107Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_6 {
                flags: v10_4 | CapabilitiesV104Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_4 {
                flags: v10_4 | CapabilitiesV104Flags::SMALL_CACHE,
            },
        ]
    }

    /// Codec-policy bits of the GCC client early capability flags (Req 9.1):
    /// a 32bpp session, and the graphics pipeline DVC unless the choice is
    /// RemoteFX.
    ///
    /// The connector ORs its own base flags and derives the same information
    /// from its config switches (`support_dyn_vc_gfx_protocol` sets
    /// `SUPPORT_DYN_VC_GFX_PROTOCOL`; `bitmap.color_depth == 32` sets
    /// `WANT_32_BPP_SESSION` - ironrdp-connector 0.12 `create_gcc_blocks`).
    pub fn early_capability_flags(self) -> ClientEarlyCapabilityFlags {
        let mut flags = ClientEarlyCapabilityFlags::WANT_32_BPP_SESSION;
        if self.choice != GraphicsChoice::RemoteFx {
            flags |= ClientEarlyCapabilityFlags::SUPPORT_DYN_VC_GFX_PROTOCOL;
        }
        flags
    }

    /// Value for the connector's `support_dyn_vc_gfx_protocol` switch - the
    /// advertisement side of [`Self::early_capability_flags`].
    pub fn support_dyn_vc_gfx_protocol(self) -> bool {
        self.early_capability_flags()
            .contains(ClientEarlyCapabilityFlags::SUPPORT_DYN_VC_GFX_PROTOCOL)
    }

    /// Fast-path bitmap configuration for sessions without EGFX (Req 9.3):
    /// 32 bpp and lossless.
    ///
    /// With an empty codec list the connector advertises no
    /// `BitmapCodecs`/`SurfaceCommands` capability sets, keeping the session
    /// on standard bitmap updates. The RemoteFX choice lists the RemoteFX
    /// codec, and the connector then adds Surface Commands and Frame
    /// Acknowledge (ironrdp-connector 0.12 `connection_activation.rs`,
    /// `enable_surface_commands`), so the server can send RemoteFX surface
    /// bits.
    pub fn fastpath_bitmap(self) -> BitmapConfig {
        let codecs = match self.choice {
            GraphicsChoice::RemoteFx => vec![Self::remotefx_codec()],
            GraphicsChoice::Automatic | GraphicsChoice::Avc420 | GraphicsChoice::Avc444 => {
                Vec::new()
            }
        };
        BitmapConfig {
            lossy_compression: false,
            color_depth: 32,
            codecs: BitmapCodecs(codecs),
        }
    }

    /// RemoteFX in the Bitmap Codecs capability set: a TS_BITMAPCODEC
    /// ([MS-RDPBCGR] 2.2.7.2.10.1.1) carrying a TS_RFX_CLNT_CAPS_CONTAINER
    /// ([MS-RDPRFX] 2.2.1.1). ironrdp-pdu has no constructor for it; the
    /// container is built as in its own tests (`bitmap_codecs/tests.rs`) and
    /// its `client_codecs_capabilities`.
    fn remotefx_codec() -> Codec {
        Codec {
            // The server tags surface bits with the codecID the client gave
            // the codec here ([MS-RDPBCGR] 2.2.7.2.10.1.1), and ironrdp-session
            // decodes only the ids it hard-codes (`fast_path.rs`,
            // `CodecId::from_u8`): 3 is its `CODEC_ID_REMOTEFX`. The field is
            // private outside ironrdp-pdu, so the value is written out and a
            // test pins it to the constant.
            id: 3,
            property: CodecProperty::RemoteFx(RemoteFxContainer::ClientContainer(
                RfxClientCapsContainer {
                    // [MS-RDPRFX] 2.2.1.1 CARDP_CAPS_CAPTURE_NON_CAC: the
                    // client takes RemoteFX mixed with the other codecs it
                    // negotiated (here uncompressed surface bits and bitmap
                    // updates, which ironrdp-session decodes too). FreeRDP
                    // sends it unless it is told RemoteFX only.
                    capture_flags: CaptureFlags::CARDP_CAPS_CAPTURE_NON_CAC,
                    caps_data: RfxCaps(RfxCapset(vec![RfxICap {
                        // [MS-RDPRFX] 2.2.1.1.1.1.1: without CODEC_MODE the
                        // decoder takes image and video mode; ironrdp-session
                        // (`rfx.rs`) reads the header blocks whenever they come.
                        flags: RfxICapFlags::empty(),
                        // RLGR3, as IronRDP's own client asks for. The server
                        // picks one TS_RFX_ICAP it supports ([MS-RDPRFX]
                        // 3.1.5.1) and names the entropy in TS_RFX_CONTEXT.
                        entropy_bits: EntropyBits::Rlgr3,
                    }])),
                },
            )),
        }
    }

    /// Whether this advertisement offered `variant`: AVC420 for the AVC420
    /// choice, all three for AVC444 (requirement 4.3), none otherwise.
    pub fn advertises_avc(self, variant: AvcVariant) -> bool {
        match self.choice {
            GraphicsChoice::Avc420 => variant == AvcVariant::Avc420,
            GraphicsChoice::Avc444 => true,
            GraphicsChoice::Automatic | GraphicsChoice::RemoteFx => false,
        }
    }

    /// Whether an update in `observed` is one this connection asked for: the
    /// supported non-AVC set always, an AVC variant only when advertised
    /// (requirement 4.6).
    pub fn accepts(self, observed: ObservedCodec) -> bool {
        match observed {
            ObservedCodec::Supported(_) => true,
            ObservedCodec::Avc(variant) => self.advertises_avc(variant),
            ObservedCodec::Other(_) => false,
        }
    }
}

/// One line for the connection log: the choice in force and what it
/// advertises.
impl fmt::Display for CodecPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "graphics {:?}: ", self.choice)?;
        if self.support_dyn_vc_gfx_protocol() {
            write!(f, "pipeline {:?}", self.egfx_caps())?;
        } else {
            f.write_str("no pipeline")?;
        }
        let codecs: Vec<&str> = self
            .fastpath_bitmap()
            .codecs
            .0
            .iter()
            .map(|codec| match codec.property {
                CodecProperty::RemoteFx(_) => "remotefx",
                _ => "other",
            })
            .collect();
        if codecs.is_empty() {
            f.write_str("; bitmap codecs none")
        } else {
            write!(f, "; bitmap codecs {}", codecs.join(", "))
        }
    }
}

/// Which graphics channel a session uses â€” a NEGOTIATION-time observation
/// (what was advertised and confirmed), independent of the codec any single
/// update carries (design.md "Codec routing": log channel and actual codec
/// observations separately; EGFX activity alone is not ClearCodec evidence).
///
/// Production consumer is the EGFX adapter's observation logging (task 9.2);
/// until then only the policy tests exercise it.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphicsChannel {
    /// EGFX pipeline negotiated: the graphics DVC came up. `confirmed` holds
    /// the server-confirmed capability set once the RDPGFX_CAPS_CONFIRM
    /// exchange completed; `None` while that confirmation is still pending.
    Egfx {
        /// Server-confirmed RDPGFX capability set, once received.
        confirmed: Option<CapabilitySet>,
    },
    /// No EGFX: the session runs on standard/uncompressed fast-path bitmap
    /// updates (the Req 9.3 fallback â€” [`CodecPolicy::fastpath_bitmap`]).
    FastpathBitmap,
}

impl GraphicsChannel {
    /// Channel selection implied by the negotiation outcome: EGFX is in use
    /// only once the server confirmed a capability set on the graphics
    /// channel; before that â€” and whenever EGFX never comes up â€” the session
    /// stays on the fast-path bitmap route.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn from_confirmed_caps(confirmed: Option<&CapabilitySet>) -> Self {
        match confirmed {
            Some(caps) => Self::Egfx {
                confirmed: Some(caps.clone()),
            },
            None => Self::FastpathBitmap,
        }
    }
}

impl fmt::Display for GraphicsChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Egfx { confirmed } => match confirmed {
                Some(_) => f.write_str("egfx"),
                None => f.write_str("egfx(confirm-pending)"),
            },
            Self::FastpathBitmap => f.write_str("fastpath-bitmap"),
        }
    }
}

/// A codec this policy allows on the EGFX channel (design.md "Codec
/// routing"): the supported non-AVC set. "Lack of ClearCodec alone does not
/// imply lack of EGFX" â€” the server may select any of these per update.
///
/// Production consumer is the EGFX adapter's observation logging (task 9.2);
/// until then only the policy tests exercise it.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupportedCodec {
    /// Raw/uncompressed bitmap data (RDPGFX WIRE_TO_SURFACE_1 codec 0x0).
    Uncompressed,
    /// ClearCodec bitmap compression (RDPGFX WIRE_TO_SURFACE_1 codec 0x8).
    ClearCodec,
    /// Planar (RDP6) bitmap compression (codec 0xA).
    Planar,
    /// RemoteFX Progressive (RDPGFX WIRE_TO_SURFACE_2, codec 0x9).
    RemoteFxProgressive,
    /// RemoteFX (RDPGFX WIRE_TO_SURFACE_1 codec 0x3). Upstream decodes it
    /// (ironrdp-egfx 0.5 `client.rs` `decode_remotefx`) for every choice,
    /// though no capability flag asks for it (requirement 8.1).
    RemoteFx,
}

impl fmt::Display for SupportedCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SupportedCodec::Uncompressed => "uncompressed",
            SupportedCodec::ClearCodec => "clearcodec",
            SupportedCodec::Planar => "planar",
            SupportedCodec::RemoteFxProgressive => "rfx-progressive",
            SupportedCodec::RemoteFx => "remotefx",
        })
    }
}

/// An AVC (H.264) codec variant. [`CodecPolicy`] advertises AVC420 for the
/// AVC420 choice and all three for AVC444; under any other choice an arrival
/// means the server violated the negotiated capabilities and feeds the
/// terminal error policy (task 9.3, Req 9.6/9.7; requirement 4.6).
///
/// Production consumer is the EGFX adapter's observation logging (task 9.2);
/// until then only the policy tests exercise it.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvcVariant {
    /// H.264 4:2:0 (codec 0xB).
    Avc420,
    /// H.264 4:4:4 (codec 0xE).
    Avc444,
    /// H.264 4:4:4 v2 (codec 0xF).
    Avc444v2,
}

impl fmt::Display for AvcVariant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AvcVariant::Avc420 => "avc420",
            AvcVariant::Avc444 => "avc444",
            AvcVariant::Avc444v2 => "avc444v2",
        })
    }
}

/// The codec a received EGFX update actually used â€” a PER-UPDATE observation,
/// distinct from the channel selection ([`GraphicsChannel`]).
///
/// Classified against the policy's allowed set; AVC variants are kept
/// separately identifiable so an unadvertised AVC arrival can be reported
/// and made terminal (Req 9.6/9.7) instead of being conflated with the
/// supported codecs (Req 9.1/9.3).
///
/// Production consumer is the EGFX adapter's observation logging (task 9.2)
/// and the error policy (task 9.3); until then only the policy tests
/// exercise it.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservedCodec {
    /// A supported non-AVC codec this policy allows on EGFX.
    Supported(SupportedCodec),
    /// An AVC (H.264) variant: supported only when the connection's choice
    /// advertised it ([`CodecPolicy::accepts`]), terminal otherwise.
    Avc(AvcVariant),
    /// Any other wire codec id outside both sets (e.g. Alpha 0xC), carried
    /// with its raw wire value for actionable errors.
    Other(u16),
}

impl ObservedCodec {
    /// Classify a WIRE_TO_SURFACE_1 codec id (the `codec_id` of a
    /// `WireToSurface1Pdu` / decoded `BitmapUpdate`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn from_wire_codec1(codec: Codec1Type) -> Self {
        match codec {
            Codec1Type::Uncompressed => Self::Supported(SupportedCodec::Uncompressed),
            Codec1Type::ClearCodec => Self::Supported(SupportedCodec::ClearCodec),
            Codec1Type::Planar => Self::Supported(SupportedCodec::Planar),
            Codec1Type::RemoteFx => Self::Supported(SupportedCodec::RemoteFx),
            Codec1Type::Avc420 => Self::Avc(AvcVariant::Avc420),
            Codec1Type::Avc444 => Self::Avc(AvcVariant::Avc444),
            Codec1Type::Avc444v2 => Self::Avc(AvcVariant::Avc444v2),
            other => Self::Other(u16::from(other)),
        }
    }

    /// Classify a WIRE_TO_SURFACE_2 codec id (RFX Progressive arrives on
    /// `WireToSurface2Pdu`; decoded tiles surface as Uncompressed-tagged
    /// bitmap updates).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn from_wire_codec2(codec: Codec2Type) -> Self {
        match codec {
            Codec2Type::RemoteFxProgressive => Self::Supported(SupportedCodec::RemoteFxProgressive),
        }
    }

    /// True for an AVC (H.264) variant, advertised or not.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_avc(&self) -> bool {
        matches!(self, Self::Avc(_))
    }

    /// True for a codec in the policy's supported non-AVC set.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_supported_non_avc(&self) -> bool {
        matches!(self, Self::Supported(_))
    }
}

impl fmt::Display for ObservedCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Supported(codec) => write!(f, "{}", codec),
            Self::Avc(variant) => write!(f, "{}", variant),
            Self::Other(id) => write!(f, "codec-{:#04x}", id),
        }
    }
}

/// The encoding of a fast-path update in a session without the graphics
/// pipeline, read from its headers by `rdp::session::desktop_updates`:
/// ironrdp-session decodes these updates without saying which codec they
/// used (spec rdp-terminal-graphics, requirement 4.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastPathCodec {
    /// One TS_BITMAP_DATA rectangle of a bitmap update ([MS-RDPBCGR]
    /// 2.2.9.1.1.3.1.2.2).
    Bitmap { compressed: bool, bpp: u16 },
    /// TS_SURFCMD_SET_SURF_BITS / STREAM_SURF_BITS with the codecID the
    /// client gave the codec in its Bitmap Codecs set ([MS-RDPBCGR]
    /// 2.2.9.2.1.1).
    SurfaceBits(u8),
}

impl fmt::Display for FastPathCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            // ironrdp-session reads compressed 32 bpp bitmaps as RDP 6.0
            // planar and lower depths as interleaved RLE (`fast_path.rs`
            // `process_bitmap_update`).
            Self::Bitmap {
                compressed: false, ..
            } => f.write_str("uncompressed"),
            Self::Bitmap { bpp: 32, .. } => write!(f, "{}", SupportedCodec::Planar),
            Self::Bitmap { .. } => f.write_str("interleaved"),
            // CODEC_ID_NONE and the RemoteFX id `CodecPolicy::remotefx_codec`
            // advertises; any other id by number, as `ObservedCodec::Other`.
            Self::SurfaceBits(0) => write!(f, "{}", SupportedCodec::Uncompressed),
            Self::SurfaceBits(3) => write!(f, "{}", SupportedCodec::RemoteFx),
            Self::SurfaceBits(id) => write!(f, "codec-{:#04x}", id),
        }
    }
}

/// Consecutive failed-frame observations that stop the session (Req 9.7:
/// "three consecutive EGFX frames fail to decode").
pub const MAX_CONSECUTIVE_DECODE_FAILURES: u32 = 3;

/// Terminal codec/decode error policy for one session (task 9.3, Req
/// 9.6/9.7) â€” the "Codec error policy" boundary between the EGFX pipeline
/// and the session actor.
///
/// One instance per connection, shared as an [`std::sync::Arc`] between the
/// two places the pinned upstream surface makes codec fate observable
/// (dependency spike, research.md Â§"Req 9.6/9.7 hook surfaces"):
///
/// * the EGFX handler ([`crate::rdp::egfx::DriftGfxHandler`]) reports what
///   the pipeline surfaces: unsupported/AVC codec arrivals via
///   `GraphicsPipelineHandler::on_unhandled_pdu` (AVC444/AVC444v2 are
///   forwarded there WITHOUT decoding when no H.264 decoder is configured â€”
///   ironrdp-egfx 0.5.0 client.rs L1098â€“1107) and codec-tagged decoded
///   deliveries via `on_bitmap_updated`;
/// * the session loop samples the upstream decode-failure counter
///   (`GraphicsPipelineClient::dropped_updates` â€” upstream deliberately
///   CONTINUES past decode failures, counting them in `drop_update`,
///   client.rs L1211â€“1230) once per processed PDU and applies the
///   three-consecutive-strikes rule.
///
/// A terminal error is FINAL for the session: the actor publishes an error
/// status and ends without reconnecting (Req 9.6 â€” retrying the same
/// incompatible configuration would repeat the failure); only a fresh
/// Connect gesture restarts it (task 7.1 admission).
///
/// All methods are non-blocking; handler callbacks run synchronously inside
/// `ActiveStage::process`, the loop evaluates between PDUs, so a
/// [`std::sync::Mutex`] is sufficient and lock hold times are trivial.
///
/// It also carries the connection's [`CodecPolicy`]: the EGFX handler
/// advertises from it and arrivals are judged against it, so the two cannot
/// disagree.
pub struct CodecErrorPolicy {
    codecs: CodecPolicy,
    state: std::sync::Mutex<PolicyState>,
}

/// The session's graphics details. `channels` and `codecs` are observed on
/// this connection, not a list of advertised capabilities; empty lists mean
/// unknown, since some decoded callbacks do not retain wire encoding. The
/// rest is what the connection decided at connect (spec
/// rdp-terminal-graphics, requirements 4.3 and 4.7), so the setting can be
/// checked against the codecs the server uses.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GraphicsObservation {
    pub channels: Vec<String>,
    pub codecs: Vec<String>,
    /// The choice in force: the host's Graphics setting, or Automatic when
    /// H.264 could not be offered. `None` before a connection decided it.
    #[serde(default)]
    pub choice: Option<GraphicsChoice>,
    /// The H.264 decoder in use, for a host set to H.264.
    #[serde(default)]
    pub decoder: Option<String>,
    /// Why a host set to H.264 is offered no H.264 on this connection.
    #[serde(default)]
    pub h264_not_offered: Option<String>,
    /// How the H.264 pictures reach the screen; `None` without H.264 in
    /// force (spec rdp-h264-zero-copy, requirement 6.1).
    #[serde(default)]
    pub picture_path: Option<PicturePath>,
    /// Why that path was chosen (requirement 5.4).
    #[serde(default)]
    pub picture_path_reason: Option<String>,
}

/// The compositor only emits a rectangle for an effective visible copy. A
/// mapping can also emit its own rectangle of transparent allocation.
#[derive(Clone, Copy, Default, Eq, PartialEq, Ord, PartialOrd)]
pub enum CopyDamage {
    #[default]
    None,
    WithBlankMap,
    Direct,
}

pub struct GraphicsActivity {
    pub bitmap_delivered: bool,
    pub copy_damage: CopyDamage,
    pub completed_paint: bool,
    pub output_reset: bool,
}

#[derive(Default)]
struct SurfacePaint {
    size: (u16, u16),
    populated: bool,
    possible_copy: bool,
    on_desktop: bool,
}

#[derive(Default)]
struct DesktopPaints {
    surfaces: HashMap<u16, SurfacePaint>,
    visible_changes: HashSet<u16>,
    // A map itself emits damage, even when it exposes only transparent allocation.
    blank_map: bool,
    possible_visible_copy: bool,
    bounds: Option<(u32, u32)>,
}

impl DesktopPaints {
    fn draw(&mut self, id: u16) {
        if let Some(surface) = self.surfaces.get_mut(&id) {
            surface.populated = true;
            if surface.on_desktop {
                self.visible_changes.insert(id);
            }
        }
    }

    fn copy(&mut self, id: u16, points: &[ironrdp_egfx::pdu::Point]) {
        if let Some(surface) = self.surfaces.get_mut(&id)
            && points
                .iter()
                .any(|p| p.x < surface.size.0 && p.y < surface.size.1)
        {
            // The handler receives requests even for an evicted cache slot or refused
            // compositor allocation. Only completed output can confirm the copy.
            surface.possible_copy = true;
            self.possible_visible_copy |= surface.on_desktop;
        }
    }

    fn intersects(&self, id: u16, rect: &ironrdp_pdu::geometry::ExclusiveRectangle) -> bool {
        self.surfaces.get(&id).is_some_and(|surface| {
            rect.left < rect.right.min(surface.size.0) && rect.top < rect.bottom.min(surface.size.1)
        })
    }

    fn end_frame(&mut self) -> (bool, CopyDamage) {
        let copy = match (self.possible_visible_copy, self.blank_map) {
            (false, _) => CopyDamage::None,
            (true, true) => CopyDamage::WithBlankMap,
            (true, false) => CopyDamage::Direct,
        };
        let painted = !self.visible_changes.is_empty();
        self.visible_changes.clear();
        self.blank_map = false;
        self.possible_visible_copy = false;
        (painted, copy)
    }

    fn map(&mut self, id: u16, origin: Option<(u32, u32)>) {
        if let Some(surface) = self.surfaces.get_mut(&id) {
            surface.on_desktop =
                origin.is_some_and(|(x, y)| self.bounds.is_none_or(|(w, h)| x < w && y < h));
            self.blank_map |= surface.on_desktop && !surface.populated;
            self.possible_visible_copy |= surface.on_desktop && surface.possible_copy;
            if surface.on_desktop && surface.populated {
                self.visible_changes.insert(id);
            } else {
                self.visible_changes.remove(&id);
            }
        }
    }
}

struct PolicyState {
    observation: GraphicsObservation,
    paints: DesktopPaints,
    copy_damage: CopyDamage,
    completed_paint: bool,
    output_reset: bool,
    /// First terminal error wins; later observations cannot soften it.
    terminal: Option<String>,
    /// Decoded-bitmap deliveries since the loop's last evaluation â€” the
    /// "successfully decoded frame" signal that resets the strike counter.
    delivered_bitmaps_since_sample: u32,
    /// Upstream `dropped_updates()` at the previous evaluation; `None`
    /// until the first sample established the baseline.
    dropped_baseline: Option<u64>,
    /// Consecutive failure observations (Req 9.7).
    consecutive_failures: u32,
    /// The picture path of the graphics frame in progress once it carried
    /// H.264; counted when the frame completes.
    h264_frame: Option<PicturePath>,
    /// Why the first H.264 update of the frame in progress that the
    /// graphics tap converted on the CPU went there, as the tap noted it.
    h264_frame_reason: Option<String>,
    h264: H264Counts,
    /// Why the path in effect was chosen, as the details had it before any
    /// frame went to the CPU against it.
    chosen_reason: Option<String>,
    /// The reasons noted so far why H.264 updates went to the CPU although
    /// the path in effect sends them to the GPU, in the order first met.
    cpu_noted: Vec<String>,
    /// The reasons logged once for frames converted on the CPU without a
    /// reason the tap noted.
    cpu_logged: Vec<String>,
}

/// The H.264 work of one connection, for its summary line (spec
/// rdp-h264-zero-copy, requirements 9.1 and 9.2).
///
/// A frame is a completed graphics frame (StartFrame to EndFrame) that
/// carried at least one H.264 update, counted under the picture path in
/// force. Upstream reports one update per region rectangle of a picture, so
/// updates would overcount pictures; a frame normally carries one picture
/// per surface.
///
/// A frame converted on the CPU is counted with its reason: the first
/// reason the graphics tap noted for an update of the frame it converted
/// on the CPU, or else the reason of the path in effect.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct H264Counts {
    no_copy: u64,
    gpu_conversion: u64,
    cpu_conversion: u64,
    /// The frames converted on the CPU for each reason, in the order first
    /// met; they add up to `cpu_conversion`.
    cpu_reasons: Vec<(String, u64)>,
    read_backs: u64,
    /// Read-backs of an AVC444 surface's 4:4:4 picture that an update the
    /// frame store's full picture queue sent to the CPU asked for.
    full_queue_read_backs: u64,
}

impl H264Counts {
    /// Frames with H.264 shown through `path`.
    pub fn frames(&self, path: PicturePath) -> u64 {
        match path {
            PicturePath::NoCopy => self.no_copy,
            PicturePath::GpuConversion => self.gpu_conversion,
            PicturePath::CpuConversion => self.cpu_conversion,
        }
    }

    /// Counts a frame shown through `path`; one converted on the CPU
    /// without a reason.
    pub fn add_frame(&mut self, path: PicturePath) {
        let count = match path {
            PicturePath::NoCopy => &mut self.no_copy,
            PicturePath::GpuConversion => &mut self.gpu_conversion,
            PicturePath::CpuConversion => &mut self.cpu_conversion,
        };
        *count += 1;
    }

    /// Counts a frame converted on the CPU for `reason`.
    pub fn add_cpu_frame(&mut self, reason: &str) {
        self.cpu_conversion += 1;
        match self
            .cpu_reasons
            .iter_mut()
            .find(|(known, _)| known == reason)
        {
            Some((_, frames)) => *frames += 1,
            None => self.cpu_reasons.push((reason.to_owned(), 1)),
        }
    }

    /// Why frames were converted on the CPU: each reason with its frames,
    /// the most frames first (in the order first met among equals).
    pub fn cpu_reasons(&self) -> Vec<(&str, u64)> {
        let mut reasons: Vec<(&str, u64)> = self
            .cpu_reasons
            .iter()
            .map(|(reason, frames)| (reason.as_str(), *frames))
            .collect();
        reasons.sort_by_key(|&(_, frames)| std::cmp::Reverse(frames));
        reasons
    }

    /// Pictures copied from the GPU back into main memory; none on today's
    /// path.
    pub fn read_backs(&self) -> u64 {
        self.read_backs
    }

    /// Of [`Self::read_backs`], those an AVC444 update asked for because
    /// the frame store's picture queue was full (task 4.2; for task 4.3).
    pub fn full_queue_read_backs(&self) -> u64 {
        self.full_queue_read_backs
    }
}

/// The details' reason of the picture path in effect: why it was chosen,
/// and, while it sends pictures to the GPU, each reason why updates went to
/// the CPU all the same (task 4.2 fix round).
fn picture_reason(state: &PolicyState) -> Option<String> {
    let chosen = state.chosen_reason.clone()?;
    let on_gpu = state
        .observation
        .picture_path
        .is_some_and(|path| path != PicturePath::CpuConversion);
    if !on_gpu || state.cpu_noted.is_empty() {
        return Some(chosen);
    }
    Some(format!(
        "{chosen}; some on the CPU: {}",
        state.cpu_noted.join(", ")
    ))
}

/// Why a frame was converted on the CPU when the graphics tap noted no
/// reason: the path in effect's own when it is conversion on the CPU (no
/// GPU mode, upstream's client, or the tap left the GPU), else none known.
fn unnoted_cpu_reason(observation: &GraphicsObservation) -> String {
    match (observation.picture_path, &observation.picture_path_reason) {
        (Some(PicturePath::CpuConversion), Some(reason)) => reason.clone(),
        _ => "no reason recorded".to_owned(),
    }
}

/// The path of a graphics frame so far (`frame`) with one more H.264 update
/// that took `update`: the one that cost the CPU more.
fn costlier(frame: Option<PicturePath>, update: PicturePath) -> PicturePath {
    let cost = |path| match path {
        PicturePath::NoCopy => 0,
        PicturePath::GpuConversion => 1,
        PicturePath::CpuConversion => 2,
    };
    match frame {
        Some(frame) if cost(frame) > cost(update) => frame,
        _ => update,
    }
}

impl Default for CodecErrorPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl CodecErrorPolicy {
    /// The policy of a connection with the Automatic choice.
    pub fn new() -> Self {
        Self::for_codecs(CodecPolicy::default())
    }

    /// The policy of a connection that advertises `codecs`.
    pub fn for_codecs(codecs: CodecPolicy) -> Self {
        Self {
            codecs,
            state: std::sync::Mutex::new(PolicyState {
                observation: GraphicsObservation {
                    choice: Some(codecs.choice()),
                    ..GraphicsObservation::default()
                },
                paints: DesktopPaints::default(),
                copy_damage: CopyDamage::None,
                completed_paint: false,
                output_reset: false,
                terminal: None,
                delivered_bitmaps_since_sample: 0,
                dropped_baseline: None,
                consecutive_failures: 0,
                h264_frame: None,
                h264_frame_reason: None,
                h264: H264Counts::default(),
                chosen_reason: None,
                cpu_noted: Vec::new(),
                cpu_logged: Vec::new(),
            }),
        }
    }

    /// The session details name the H.264 decoder in use, or why a host set
    /// to H.264 is offered none (requirement 4.3).
    pub fn with_h264(self, details: Option<&H264Details>) -> Self {
        {
            let mut state = self.state.lock().unwrap();
            match details {
                Some(H264Details::Decoder(name)) => state.observation.decoder = Some(name.clone()),
                Some(H264Details::NotOffered(reason)) => {
                    state.observation.h264_not_offered = Some(reason.to_string());
                }
                None => {}
            }
        }
        self
    }

    /// The session details name the picture path of H.264 and why it was
    /// chosen (requirements 5.4 and 6.1).
    pub fn with_picture(self, choice: Option<PictureChoice>) -> Self {
        if let Some(choice) = choice {
            self.note_picture_path(choice);
        }
        self
    }

    /// The picture path in effect changed while the connection runs (the
    /// graphics tap left the GPU): the details show `choice` from now on
    /// (requirement 5.4).
    pub fn note_picture_path(&self, choice: PictureChoice) {
        let mut state = self.state.lock().unwrap();
        state.observation.picture_path = Some(choice.path);
        state.chosen_reason = Some(choice.reason.to_string());
        state.observation.picture_path_reason = picture_reason(&state);
    }

    /// The graphics tap converted an H.264 update on the CPU for `reason`
    /// although the path in effect would send it to the GPU (task 4.2 fix
    /// round): its graphics frame, if it counts under conversion on the
    /// CPU, counts with the first such reason, and the details name each
    /// reason once after the path's own.
    pub fn note_cpu_update(&self, reason: &str) {
        let mut state = self.state.lock().unwrap();
        if state.h264_frame_reason.is_none() {
            state.h264_frame_reason = Some(reason.to_owned());
        }
        if !state.cpu_noted.iter().any(|noted| noted == reason) {
            state.cpu_noted.push(reason.to_owned());
            state.observation.picture_path_reason = picture_reason(&state);
        }
    }

    /// A read-back of an AVC444 surface's 4:4:4 picture that an update the
    /// frame store's full picture queue sent to the CPU asked for (counted
    /// among the read-backs too, [`Self::note_read_back`]).
    pub fn note_full_queue_read_back(&self) {
        self.state.lock().unwrap().h264.full_queue_read_backs += 1;
    }

    /// What this connection advertises.
    pub fn codecs(&self) -> CodecPolicy {
        self.codecs
    }

    pub fn observation(&self) -> GraphicsObservation {
        self.state.lock().unwrap().observation.clone()
    }

    /// The H.264 frames and read-backs of this connection so far.
    pub fn h264_counts(&self) -> H264Counts {
        self.state.lock().unwrap().h264.clone()
    }

    /// A picture was copied from the GPU back into main memory. Nothing
    /// reads back on today's path; the graphics tap counts each read-back
    /// that gave pixels (task 3.7).
    pub fn note_read_back(&self) {
        self.state.lock().unwrap().h264.read_backs += 1;
    }

    pub fn note_graphics_channel(&self, channel: &str) {
        let mut state = self.state.lock().unwrap();
        if !state.observation.channels.iter().any(|v| v == channel) {
            state.observation.channels.push(channel.to_string());
        }
    }

    pub fn note_progressive_wire(&self) {
        self.note_observed_codec("rfx-progressive");
    }

    /// Loop-side: the encoding of a fast-path bitmap or surface-bits update,
    /// so a session without the graphics pipeline (the RemoteFX choice, or a
    /// server that does not open it) names what the server sends
    /// (requirement 4.7).
    pub fn note_fast_path_codec(&self, codec: FastPathCodec) {
        self.note_observed_codec(&codec.to_string());
    }

    fn note_observed_codec(&self, codec: &str) {
        let mut state = self.state.lock().unwrap();
        if !state.observation.codecs.iter().any(|v| v == codec) {
            state.observation.codecs.push(codec.to_string());
        }
    }

    /// Terminal error for an unsupported observed codec: names the codec,
    /// says why it is refused, and what to change before connecting again
    /// (design "Error Handling": actionable, not a raw protocol code). H.264
    /// is decoded only when the connection offered it (requirement 4.6).
    fn unsupported_codec_error(&self, observed: &ObservedCodec) -> String {
        match observed {
            ObservedCodec::Avc(variant) => {
                let not_offered = self
                    .state
                    .lock()
                    .unwrap()
                    .observation
                    .h264_not_offered
                    .clone();
                match not_offered {
                    Some(reason) => format!(
                        "H.264 graphics ({variant}) arrived although this connection did not \
                         offer H.264: {reason}. Check the server's graphics settings and \
                         connect again."
                    ),
                    None => {
                        let setting = match variant {
                            AvcVariant::Avc420 => "H.264 AVC420",
                            AvcVariant::Avc444 | AvcVariant::Avc444v2 => "H.264 AVC444",
                        };
                        format!(
                            "H.264 graphics ({variant}) arrived although this host's Graphics \
                             setting did not offer {variant}. Set the host's Graphics to \
                             {setting}, or check the server's graphics settings, and connect \
                             again."
                        )
                    }
                }
            }
            other => format!(
                "Unsupported graphics codec {other} arrived on the graphics pipeline; the \
                 advertised set is ClearCodec, Planar, Uncompressed, RemoteFX or RFX \
                 Progressive. \
                 Enable one of those on the server and connect again."
            ),
        }
    }

    /// Terminal error for the three-consecutive decode failures (Req 9.7).
    fn decode_failure_error() -> String {
        format!(
            "{MAX_CONSECUTIVE_DECODE_FAILURES} consecutive graphics frames failed to decode; \
             the session was stopped because reconnecting would repeat the same failure. \
             Check the server's graphics codec settings and connect again."
        )
    }

    /// Record a terminal error; the first one wins (an earlier, more
    /// precise codec identity is not overwritten by later observations).
    fn set_terminal(&self, error: String) {
        let mut state = self.state.lock().unwrap();
        state.terminal.get_or_insert(error);
    }

    /// Handler-side: a bitmap the pipeline decoded and delivered, tagged
    /// with the codec the server used for it.
    ///
    /// A codec the connection accepts marks decode success (the Req 9.7
    /// reset signal). Anything else - an AVC variant the choice did not
    /// advertise, or a codec outside the policy's set - is terminal: the
    /// server is violating the negotiated capabilities, and design.md L207
    /// requires a terminal actionable error rather than rendering foreign
    /// pixels (Req 9.6, requirement 4.6).
    ///
    /// Every bitmap that reaches the handler went through upstream's surface,
    /// so H.264 among them was converted on the CPU: by the upstream client,
    /// or by the graphics tap in its CPU mode. Pictures the tap sends to the
    /// GPU are reported with [`Self::note_gpu_picture`].
    pub fn note_bitmap_delivered(&self, codec: Codec1Type) {
        self.note_delivered(codec, PicturePath::CpuConversion);
    }

    /// The graphics tap sent an H.264 update of `codec` to the GPU (spec
    /// rdp-h264-zero-copy, task 3.7): what the handler reports for a bitmap
    /// upstream decoded (the codec for the details and the overlay, the
    /// decode-success signal, the drawn rectangles `rects` of surface
    /// `surface_id`), with its graphics frame counted under `path`:
    /// conversion on the GPU for planes, no copy for a hardware decoder's
    /// surface (task 7.2).
    pub fn note_gpu_picture(
        &self,
        codec: Codec1Type,
        path: PicturePath,
        surface_id: u16,
        rects: &[ironrdp_pdu::geometry::ExclusiveRectangle],
    ) {
        self.note_delivered(codec, path);
        self.note_surface_draw(surface_id, rects);
    }

    /// A bitmap of `codec` was delivered; H.264 took `path`.
    ///
    /// A graphics frame counts once, under the path that cost the most CPU
    /// among its H.264 updates: a frame whose pictures all went to the GPU
    /// counts under conversion on the GPU, one with any picture converted on
    /// the CPU (a mixed frame included) under conversion on the CPU. Without
    /// a picture path in force (no H.264 offered) nothing is counted.
    fn note_delivered(&self, codec: Codec1Type, path: PicturePath) {
        self.note_graphics_channel("egfx");
        let observed = ObservedCodec::from_wire_codec1(codec);
        // Uncompressed is ambiguous: upstream uses it for decoded progressive
        // tiles too. Only the wire-to-surface2 callback identifies progressive.
        // AVC variants are named so the setting can be checked against what
        // the server sends (requirement 4.7).
        match observed {
            ObservedCodec::Supported(SupportedCodec::Uncompressed) | ObservedCodec::Other(_) => {}
            named => self.note_observed_codec(&named.to_string()),
        }
        if self.codecs.accepts(observed) {
            let mut state = self.state.lock().unwrap();
            state.delivered_bitmaps_since_sample += 1;
            if matches!(observed, ObservedCodec::Avc(_)) && state.observation.picture_path.is_some()
            {
                state.h264_frame = Some(costlier(state.h264_frame, path));
            }
        } else {
            self.set_terminal(self.unsupported_codec_error(&observed));
        }
    }

    /// Handler-side: a PDU the pipeline could not handle. For
    /// `WireToSurface1` this is the spike-proven AVC444/AVC444v2 arrival
    /// path â€” forwarded BEFORE decode when no H.264 decoder is configured
    /// â€” so the terminal fires without any decode attempt (Req 9.6
    /// "without decoding it"). Non-bitmap PDUs are not codec arrivals and
    /// stay non-terminal (no false session kills on benign oddities such
    /// as a server-side QoE acknowledge).
    ///
    /// An advertised AVC444 never lands here: the choice in force is AVC444
    /// only with a decoder that returns YUV planes
    /// (`rdp::h264::connection::graphics_in_force`), so the same rule as for
    /// delivered bitmaps applies.
    pub fn note_unhandled_pdu(&self, pdu: &ironrdp_egfx::pdu::GfxPdu) {
        if let ironrdp_egfx::pdu::GfxPdu::WireToSurface1(wire) = pdu {
            let observed = ObservedCodec::from_wire_codec1(wire.codec_id);
            if !self.codecs.accepts(observed) {
                self.set_terminal(self.unsupported_codec_error(&observed));
            }
        }
    }

    pub fn create_surface(&self, id: u16, size: (u16, u16)) {
        let mut state = self.state.lock().unwrap();
        state.paints.visible_changes.remove(&id);
        state.paints.surfaces.insert(
            id,
            SurfacePaint {
                size,
                ..Default::default()
            },
        );
    }

    pub fn delete_surface(&self, id: u16) {
        let mut state = self.state.lock().unwrap();
        state.paints.visible_changes.remove(&id);
        state.paints.surfaces.remove(&id);
    }

    pub fn note_surface_draw(&self, id: u16, rects: &[ironrdp_pdu::geometry::ExclusiveRectangle]) {
        let mut state = self.state.lock().unwrap();
        if rects.iter().any(|r| state.paints.intersects(id, r)) {
            state.paints.draw(id);
        }
    }

    pub fn note_surface_copy(&self, pdu: &ironrdp_egfx::pdu::SurfaceToSurfacePdu) {
        let mut state = self.state.lock().unwrap();
        if state
            .paints
            .intersects(pdu.source_surface_id, &pdu.source_rectangle)
        {
            state
                .paints
                .copy(pdu.destination_surface_id, &pdu.destination_points);
        }
    }

    pub fn note_cached_copy(&self, pdu: &ironrdp_egfx::pdu::CacheToSurfacePdu) {
        self.state
            .lock()
            .unwrap()
            .paints
            .copy(pdu.surface_id, &pdu.destination_points);
    }

    pub fn map_surface(&self, id: u16, desktop_origin: Option<(u32, u32)>) {
        self.state.lock().unwrap().paints.map(id, desktop_origin);
    }

    pub fn note_frame_complete(&self) {
        let mut state = self.state.lock().unwrap();
        // EndFrame materializes dirty surfaces using their mapping at completion.
        // A surface can be populated several frames before it is mapped.
        let (painted, copy) = state.paints.end_frame();
        state.completed_paint |= painted;
        state.copy_damage = state.copy_damage.max(copy);
        let noted = state.h264_frame_reason.take();
        match state.h264_frame.take() {
            Some(PicturePath::CpuConversion) => {
                // The tap logs the reasons it notes, with their facts; this
                // one is logged here, once.
                let reason = noted.unwrap_or_else(|| {
                    let reason = unnoted_cpu_reason(&state.observation);
                    if !state.cpu_logged.contains(&reason) {
                        log::info!("H.264 frames are converted on the CPU: {reason}");
                        state.cpu_logged.push(reason.clone());
                    }
                    reason
                });
                state.h264.add_cpu_frame(&reason);
            }
            Some(path) => state.h264.add_frame(path),
            None => {}
        }
    }

    pub fn discard_incomplete_frame(&self) {
        let mut state = self.state.lock().unwrap();
        state.paints.end_frame();
        state.h264_frame = None;
        state.h264_frame_reason = None;
    }

    pub fn close_graphics(&self) {
        let mut state = self.state.lock().unwrap();
        state.h264_frame = None;
        state.h264_frame_reason = None;
        state.paints = DesktopPaints::default();
        state.copy_damage = CopyDamage::None;
        state.completed_paint = false;
    }

    pub fn note_output_reset(&self, width: u32, height: u32) {
        let mut state = self.state.lock().unwrap();
        state.output_reset = true;
        state.h264_frame = None;
        state.h264_frame_reason = None;
        state.copy_damage = CopyDamage::None;
        state.paints = DesktopPaints {
            bounds: Some((width, height)),
            ..Default::default()
        };
        state.completed_paint = false;
    }

    /// A bitmap can arrive in one PDU and composite only at a later EndFrame.
    pub fn take_graphics_activity(&self) -> GraphicsActivity {
        let mut state = self.state.lock().unwrap();
        GraphicsActivity {
            copy_damage: std::mem::take(&mut state.copy_damage),
            bitmap_delivered: state.delivered_bitmaps_since_sample > 0,
            completed_paint: std::mem::take(&mut state.completed_paint),
            output_reset: std::mem::take(&mut state.output_reset),
        }
    }

    /// Loop-side: evaluate the decode outcome of the PDU batch the session
    /// loop just processed, using the upstream failure counter, and return
    /// the terminal error once the policy trips.
    ///
    /// Semantics (Req 9.7, "three consecutive"):
    /// * first sample establishes the baseline (neutral);
    /// * a rising counter means at least one update in the batch failed to
    ///   decode â€” one failure observation (a mixed batch with any drop
    ///   counts as failed, not as success);
    /// * an unchanged counter WITH at least one decoded delivery is a
    ///   successfully decoded frame â€” the strike counter resets;
    /// * an unchanged counter with no EGFX delivery (frame boundaries,
    ///   cache/surface commands, non-graphics PDUs) is neutral;
    /// * three consecutive failure observations are terminal.
    ///
    /// `dropped_updates` is `None` while no graphics pipeline DVC is
    /// attached (fast-path-only sessions) â€” then only an already-set
    /// handler terminal can surface.
    pub fn evaluate_decode_outcome(&self, dropped_updates: Option<u64>) -> Option<String> {
        let mut state = self.state.lock().unwrap();

        if let Some(terminal) = state.terminal.clone() {
            return Some(terminal);
        }

        if let Some(dropped) = dropped_updates {
            let delta = match state.dropped_baseline.replace(dropped) {
                Some(previous) => dropped.saturating_sub(previous),
                None => {
                    // First sample: baseline only.
                    state.delivered_bitmaps_since_sample = 0;
                    return None;
                }
            };

            if delta > 0 {
                state.consecutive_failures += 1;
                if state.consecutive_failures >= MAX_CONSECUTIVE_DECODE_FAILURES {
                    let error = Self::decode_failure_error();
                    state.terminal = Some(error.clone());
                    return Some(error);
                }
            } else if state.delivered_bitmaps_since_sample > 0 {
                state.consecutive_failures = 0;
            }
        }

        state.delivered_bitmaps_since_sample = 0;
        state.terminal.clone()
    }

    /// The terminal error, if the policy has tripped (first error wins).
    ///
    /// Consumed by the EGFX adapter's stage-level tests (task 9.3); the
    /// session loop goes through [`Self::evaluate_decode_outcome`], which
    /// surfaces the same terminal as part of its per-PDU evaluation.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn terminal_error(&self) -> Option<String> {
        self.state.lock().unwrap().terminal.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use ironrdp_core::{ReadCursor, WriteBuf, encode_buf};
    use ironrdp_dvc::DvcProcessor;
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
    use ironrdp_egfx::pdu::{
        CapabilitiesAdvertisePdu, CapabilitiesConfirmPdu, CapabilitiesV10Flags,
        CapabilitiesV103Flags, GfxPdu, RawCapabilitySet,
    };
    use ironrdp_graphics::zgfx::{CompressionMode, Compressor, compress_and_wrap_egfx};
    use ironrdp_pdu::decode_cursor;

    const CHANNEL_ID: u32 = 7;

    const CHOICES: [GraphicsChoice; 4] = [
        GraphicsChoice::Automatic,
        GraphicsChoice::Avc420,
        GraphicsChoice::Avc444,
        GraphicsChoice::RemoteFx,
    ];

    /// Handler exactly as the EGFX adapter consumes the policy:
    /// `capabilities()` returns the CodecPolicy set (the probe's C1 shape).
    struct PolicyCapsHandler(CodecPolicy);

    #[test]
    fn completed_paints_follow_the_surface_through_mapping_and_id_reuse() {
        let policy = CodecErrorPolicy::new();
        let end = || {
            policy.note_frame_complete();
            policy.take_graphics_activity().completed_paint
        };
        let pixel = ironrdp_pdu::geometry::ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        };
        policy.note_output_reset(32, 32);
        policy.create_surface(1, (32, 32));
        policy.note_surface_draw(1, std::slice::from_ref(&pixel));
        assert!(!end());
        policy.map_surface(1, Some((64, 0)));
        assert!(!end());
        policy.map_surface(1, Some((0, 0)));
        assert!(end());
        policy.map_surface(1, None); // RemoteApp window.
        policy.note_surface_draw(1, std::slice::from_ref(&pixel));
        assert!(!end());
        policy.map_surface(1, Some((0, 0)));
        policy.create_surface(1, (32, 32)); // ID reused before presentation.
        policy.map_surface(1, Some((0, 0)));
        assert!(!end());
        policy.note_surface_draw(1, std::slice::from_ref(&pixel));
        policy.delete_surface(1);
        assert!(!end());
        policy.create_surface(1, (32, 32));
        policy.note_surface_draw(1, std::slice::from_ref(&pixel));
        policy.note_output_reset(16, 16);
        policy.map_surface(1, Some((0, 0)));
        assert!(!end());
    }

    impl GraphicsPipelineHandler for PolicyCapsHandler {
        fn capabilities(&self) -> Vec<CapabilitySet> {
            self.0.egfx_caps()
        }
    }

    /// Would this capability set let the server pick an AVC codec? Mirrors
    /// upstream `CodecCapabilities::from_capability_set` (ironrdp-egfx
    /// client.rs) and the advertisement-time filter in `start()` â€” the same
    /// semantics the task 4.1 probe used for check C1b.
    fn implies_avc(cap: &CapabilitySet) -> bool {
        match cap {
            CapabilitySet::V8 { .. } => false,
            CapabilitySet::V8_1 { flags } => flags.contains(CapabilitiesV81Flags::AVC420_ENABLED),
            CapabilitySet::V10_1 => true,
            CapabilitySet::V10 { flags } | CapabilitySet::V10_2 { flags } => {
                !flags.contains(CapabilitiesV10Flags::AVC_DISABLED)
            }
            CapabilitySet::V10_3 { flags } => !flags.contains(CapabilitiesV103Flags::AVC_DISABLED),
            CapabilitySet::V10_4 { flags }
            | CapabilitySet::V10_5 { flags }
            | CapabilitySet::V10_6 { flags }
            | CapabilitySet::V10_6Err { flags } => {
                !flags.contains(CapabilitiesV104Flags::AVC_DISABLED)
            }
            CapabilitySet::V10_7 { flags } => !flags.contains(CapabilitiesV107Flags::AVC_DISABLED),
        }
    }

    /// Drive the advertisement exchange exactly like the task 4.1 probe: the
    /// client's `start()` messages encode, decode back off the wire, and the
    /// advertised capability sets are returned (probe `advertised_sets`).
    fn advertised_sets(client: &mut GraphicsPipelineClient) -> Vec<CapabilitySet> {
        let messages = client.start(CHANNEL_ID).expect("start");
        let mut sets = Vec::new();
        for message in &messages {
            let mut buf = WriteBuf::new();
            encode_buf(message.as_ref(), &mut buf).expect("advertised PDU encode");
            let mut cursor = ReadCursor::new(buf.filled());
            if let GfxPdu::CapabilitiesAdvertise(advertise) =
                decode_cursor::<GfxPdu>(&mut cursor).expect("advertised PDU decode")
            {
                for raw in &advertise.0 {
                    if let Some(parsed) = raw.parsed().expect("capability set parse") {
                        sets.push(parsed);
                    }
                }
            }
        }
        sets
    }

    /// Wrap a GfxPdu the way the server transport delivers it (zfg framing,
    /// no compression â€” probe `pdu_to_wire`).
    fn wrap_for_channel(pdu: &GfxPdu, compressor: &mut Compressor) -> Vec<u8> {
        let mut buf = WriteBuf::new();
        encode_buf(pdu, &mut buf).expect("GfxPdu encode");
        compress_and_wrap_egfx(buf.filled(), compressor, CompressionMode::Never).expect("zgfx wrap")
    }

    // Req 9.1: the advertised set is exactly the proven policy set â€” modern
    // versions with AVC disabled plus the AVC-free V8 fallback â€” and no set
    // implies any AVC variant.
    #[test]
    fn egfx_caps_advertise_supported_codecs_without_avc() {
        let caps = CodecPolicy::default().egfx_caps();

        assert_eq!(
            caps.len(),
            4,
            "policy advertises exactly four capability sets"
        );
        assert_eq!(
            caps.first(),
            Some(&CapabilitySet::V10_7 {
                flags: CapabilitiesV107Flags::AVC_DISABLED | CapabilitiesV107Flags::SMALL_CACHE,
            }),
            "the most capable set leads (the server picks the most capable advertised set)"
        );
        assert!(
            caps.contains(&CapabilitySet::V10_6 {
                flags: CapabilitiesV104Flags::AVC_DISABLED | CapabilitiesV104Flags::SMALL_CACHE,
            }),
            "V10_6 must be advertised with AVC disabled"
        );
        assert!(
            caps.contains(&CapabilitySet::V10_4 {
                flags: CapabilitiesV104Flags::AVC_DISABLED | CapabilitiesV104Flags::SMALL_CACHE,
            }),
            "V10_4 must be advertised with AVC disabled"
        );
        assert!(
            caps.contains(&CapabilitySet::V8 {
                flags: CapabilitiesV8Flags::SMALL_CACHE,
            }),
            "the AVC-free V8 fallback must be advertised for older servers"
        );
        assert!(
            caps.iter().all(|cap| !implies_avc(cap)),
            "no advertised set may let the server pick an AVC codec (Req 9.1/9.5)"
        );
    }

    /// RDPGFX_CAPS_ADVERTISE as 1-1 sent it before the Graphics setting
    /// existed, captured from that code on 5 December 2026 (little-endian).
    const ADVERTISED_BEFORE_THE_SETTING: [u8; 58] = [
        0x12, 0x00, 0x00, 0x00, 0x3a, 0x00, 0x00, 0x00, // RDPGFX_HEADER, pduLength 58
        0x04, 0x00, // capsSetCount
        0x01, 0x07, 0x0a, 0x00, 0x04, 0x00, 0x00, 0x00, 0x22, 0x00, 0x00, 0x00, // 10.7
        0x00, 0x06, 0x0a, 0x00, 0x04, 0x00, 0x00, 0x00, 0x22, 0x00, 0x00, 0x00, // 10.6
        0x00, 0x04, 0x0a, 0x00, 0x04, 0x00, 0x00, 0x00, 0x22, 0x00, 0x00, 0x00, // 10.4
        0x04, 0x00, 0x08, 0x00, 0x04, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, // 8
    ];

    fn advertise_bytes(codecs: CodecPolicy) -> Vec<u8> {
        ironrdp_core::encode_vec(&GfxPdu::CapabilitiesAdvertise(
            CapabilitiesAdvertisePdu::from_typed(&codecs.egfx_caps()),
        ))
        .expect("advertise encodes")
    }

    /// Color depth, lossy switch and codec list of the no-EGFX bitmap config.
    fn bitmap_of(codecs: CodecPolicy) -> (u32, bool, BitmapCodecs) {
        let bitmap = codecs.fastpath_bitmap();
        (bitmap.color_depth, bitmap.lossy_compression, bitmap.codecs)
    }

    const GFX_AND_32BPP: ClientEarlyCapabilityFlags =
        ClientEarlyCapabilityFlags::WANT_32_BPP_SESSION
            .union(ClientEarlyCapabilityFlags::SUPPORT_DYN_VC_GFX_PROTOCOL);

    // Requirements 4.1 and 4.2: Automatic is the default and advertises byte
    // for byte what 1-1 advertised before the setting existed.
    #[test]
    fn automatic_is_byte_for_byte_the_advertisement_before_the_setting() {
        let automatic = CodecPolicy::new(GraphicsChoice::Automatic);
        assert_eq!(automatic, CodecPolicy::default());
        assert_eq!(advertise_bytes(automatic), ADVERTISED_BEFORE_THE_SETTING);
        assert_eq!(automatic.early_capability_flags(), GFX_AND_32BPP);
        assert!(automatic.support_dyn_vc_gfx_protocol());
        assert_eq!(bitmap_of(automatic), (32, false, BitmapCodecs(Vec::new())));
    }

    // Requirement 4.3: AVC420 is 8.1 with AVC420_ENABLED, then V8. No 10.x
    // set: without AVC_DISABLED those promise AVC444 too.
    #[test]
    fn avc420_advertises_8_1_with_avc420_then_8() {
        let avc420 = CodecPolicy::new(GraphicsChoice::Avc420);
        assert_eq!(
            avc420.egfx_caps(),
            [
                CapabilitySet::V8_1 {
                    flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
                },
                CapabilitySet::V8 {
                    flags: CapabilitiesV8Flags::SMALL_CACHE,
                },
            ]
        );
        assert_eq!(avc420.early_capability_flags(), GFX_AND_32BPP);
        assert!(avc420.support_dyn_vc_gfx_protocol());
        assert_eq!(bitmap_of(avc420), (32, false, BitmapCodecs(Vec::new())));
    }

    // Requirement 4.3: AVC444 is 10.7, 10.6 and 10.4 without AVC_DISABLED,
    // then the AVC420 sets for a server without 10.x.
    #[test]
    fn avc444_advertises_10x_with_h264_then_the_avc420_sets() {
        let avc444 = CodecPolicy::new(GraphicsChoice::Avc444);
        assert_eq!(
            avc444.egfx_caps(),
            [
                CapabilitySet::V10_7 {
                    flags: CapabilitiesV107Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_6 {
                    flags: CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V10_4 {
                    flags: CapabilitiesV104Flags::SMALL_CACHE,
                },
                CapabilitySet::V8_1 {
                    flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
                },
                CapabilitySet::V8 {
                    flags: CapabilitiesV8Flags::SMALL_CACHE,
                },
            ]
        );
        assert_eq!(avc444.early_capability_flags(), GFX_AND_32BPP);
        assert!(avc444.support_dyn_vc_gfx_protocol());
        assert_eq!(bitmap_of(avc444), (32, false, BitmapCodecs(Vec::new())));
    }

    // Requirement 4.4: RemoteFX connects without the graphics pipeline and
    // lists RemoteFX among the bitmap codecs, with the codec id
    // ironrdp-session decodes as RemoteFX.
    #[test]
    fn remotefx_advertises_no_pipeline_and_the_remotefx_bitmap_codec() {
        use ironrdp_pdu::rdp::capability_sets::{CODEC_ID_REMOTEFX, CodecId};

        let remotefx = CodecPolicy::new(GraphicsChoice::RemoteFx);
        assert!(remotefx.egfx_caps().is_empty());
        assert!(!remotefx.support_dyn_vc_gfx_protocol());
        assert_eq!(
            remotefx.early_capability_flags(),
            ClientEarlyCapabilityFlags::WANT_32_BPP_SESSION
        );

        let (depth, lossy, codecs) = bitmap_of(remotefx);
        assert_eq!((depth, lossy), (32, false));
        let [codec] = codecs.0.as_slice() else {
            panic!("exactly one bitmap codec: {codecs:?}");
        };
        assert!(
            CodecId::from_u8(codec.id) == Some(CODEC_ID_REMOTEFX),
            "surface bits tagged with this id are decoded as RemoteFX by ironrdp-session"
        );
        let CodecProperty::RemoteFx(RemoteFxContainer::ClientContainer(container)) =
            &codec.property
        else {
            panic!("a RemoteFX client container: {:?}", codec.property);
        };
        // [MS-RDPRFX] 2.2.1.1 TS_RFX_CLNT_CAPS_CONTAINER around TS_RFX_CAPS
        // (2.2.1.1.1), one TS_RFX_CAPSET (2.2.1.1.1.1) and one TS_RFX_ICAP
        // (2.2.1.1.1.1.1).
        assert_eq!(
            ironrdp_core::encode_vec(container).expect("container encodes"),
            [
                0x29, 0x00, 0x00, 0x00, // length 41
                0x01, 0x00, 0x00, 0x00, // captureFlags CARDP_CAPS_CAPTURE_NON_CAC
                0x1d, 0x00, 0x00, 0x00, // capsLength 29
                0xc0, 0xcb, 0x08, 0x00, 0x00, 0x00, 0x01, 0x00, // CBY_CAPS, 8, one capset
                0xc1, 0xcb, 0x15, 0x00, 0x00, 0x00, // CBY_CAPSET, blockLen 21
                0x01, 0xc0, 0xcf, 0x01, 0x00, 0x08,
                0x00, // codecId 1, CLY_CAPSET, one icap of 8
                0x00, 0x01, 0x40, 0x00, // CLW_VERSION_1_0, CT_TILE_64x64
                0x00, 0x01, 0x01, 0x04, // no CODEC_MODE, ICT, DWT 5/3, CLW_ENTROPY_RLGR3
            ]
        );
        // The capability set as the connector sends it reads back unchanged.
        let encoded = ironrdp_core::encode_vec(&codecs).expect("bitmap codecs encode");
        assert_eq!(
            ironrdp_core::decode::<BitmapCodecs>(&encoded).expect("bitmap codecs decode"),
            codecs
        );
    }

    /// What upstream reads from `cap` once the server confirms it
    /// (`GraphicsPipelineClient::codec_capabilities`: avc420, avc444,
    /// small_cache).
    fn upstream_reading(cap: &CapabilitySet) -> (bool, bool, bool) {
        let mut client =
            GraphicsPipelineClient::new(Box::new(PolicyCapsHandler(CodecPolicy::default())), None);
        client.start(CHANNEL_ID).expect("start");
        let payload = wrap_for_channel(
            &GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(RawCapabilitySet::from(cap))),
            &mut Compressor::new(),
        );
        client
            .process(CHANNEL_ID, &payload)
            .expect("capabilities confirm processed");
        let caps = client.codec_capabilities();
        (caps.avc420, caps.avc444, caps.small_cache)
    }

    // Requirement 4.3 as upstream reads it (`CodecCapabilities` from the
    // confirmed set): the AVC420 sets offer AVC420 and never AVC444, the
    // AVC444 choice's 10.x sets offer both, and every set keeps the small
    // cache.
    #[test]
    fn upstream_reads_each_set_as_the_choice_intends() {
        let readings = |choice| {
            CodecPolicy::new(choice)
                .egfx_caps()
                .iter()
                .map(upstream_reading)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            readings(GraphicsChoice::Automatic),
            [(false, false, true); 4]
        );
        assert_eq!(
            readings(GraphicsChoice::Avc420),
            [(true, false, true), (false, false, true)]
        );
        assert_eq!(
            readings(GraphicsChoice::Avc444),
            [
                (true, true, true),
                (true, true, true),
                (true, true, true),
                (true, false, true),
                (false, false, true),
            ]
        );
    }

    /// A ready decoder that decodes nothing, in place of the one task 8
    /// hands to the graphics pipeline.
    struct ReadyDecoder;

    impl ironrdp_egfx::decode::H264Decoder for ReadyDecoder {
        fn decode(
            &mut self,
            _data: &[u8],
        ) -> ironrdp_egfx::decode::DecoderResult<ironrdp_egfx::decode::DecodedFrame> {
            Err(ironrdp_egfx::decode::DecoderError::msg("test decoder"))
        }

        fn supports_yuv420(&self) -> bool {
            true
        }
    }

    // Upstream advertises the H.264 sets unchanged with a ready decoder and
    // drops them without one, which would leave V8 alone. That is why the
    // choice in force becomes Automatic when no decoder is ready (task 8).
    #[test]
    fn upstream_keeps_the_h264_sets_only_with_a_ready_decoder() {
        for choice in [GraphicsChoice::Avc420, GraphicsChoice::Avc444] {
            let codecs = CodecPolicy::new(choice);
            let mut ready = GraphicsPipelineClient::new(
                Box::new(PolicyCapsHandler(codecs)),
                Some(Box::new(ReadyDecoder)),
            );
            assert_eq!(
                advertised_sets(&mut ready),
                codecs.egfx_caps(),
                "{choice:?}"
            );
            let mut without =
                GraphicsPipelineClient::new(Box::new(PolicyCapsHandler(codecs)), None);
            assert_eq!(
                advertised_sets(&mut without),
                [CapabilitySet::V8 {
                    flags: CapabilitiesV8Flags::SMALL_CACHE,
                }],
                "{choice:?}"
            );
        }
    }

    // The connection log names the choice in force and what it advertises.
    #[test]
    fn the_log_line_names_the_choice_and_its_advertisement() {
        let automatic = CodecPolicy::default().to_string();
        assert!(
            automatic.starts_with("graphics Automatic: pipeline [V10_7")
                && automatic.contains("AVC_DISABLED")
                && automatic.ends_with("; bitmap codecs none"),
            "{automatic}"
        );
        assert_eq!(
            CodecPolicy::new(GraphicsChoice::RemoteFx).to_string(),
            "graphics RemoteFx: no pipeline; bitmap codecs remotefx"
        );
    }

    // Req 9.1: through the REAL upstream client, with no H.264 decoder
    // configured, the policy advertisement survives the wire round-trip and
    // a server capability confirm yields non-AVC negotiated codec
    // capabilities (probe checks C1/C3 â€” ClearCodec, Planar, Uncompressed
    // and RFX Progressive stay selectable with AVC off).
    #[test]
    fn egfx_caps_advertise_and_confirm_without_avc_through_upstream_client() {
        // Automatic hands no decoder to the graphics pipeline.
        let mut client =
            GraphicsPipelineClient::new(Box::new(PolicyCapsHandler(CodecPolicy::default())), None);

        let sets = advertised_sets(&mut client);
        assert_eq!(
            sets,
            CodecPolicy::default().egfx_caps(),
            "the advertisement must carry the policy sets unchanged over the wire"
        );
        assert!(
            sets.iter().all(|cap| !implies_avc(cap)),
            "upstream advertisement (with its no-decoder AVC filter) must contain no AVC set"
        );

        // Server confirms the leading set; negotiation must resolve with
        // every AVC capability off.
        let confirm = CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::AVC_DISABLED | CapabilitiesV107Flags::SMALL_CACHE,
        };
        let mut compressor = Compressor::new();
        let payload = wrap_for_channel(
            &GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(RawCapabilitySet::from(&confirm))),
            &mut compressor,
        );
        client
            .process(CHANNEL_ID, &payload)
            .expect("capabilities confirm processed");

        assert!(
            client.negotiated_capabilities().is_some(),
            "negotiated_capabilities() must resolve after the server confirm"
        );
        let caps = client.codec_capabilities();
        assert!(
            !caps.avc420 && !caps.avc444,
            "negotiated codec capabilities must have avc420=false and avc444=false (Req 9.1)"
        );
    }

    // Req 9.1: early capability flags request the graphics pipeline and a
    // 32bpp session, and the connector switch mirrors the GFX bit.
    #[test]
    fn early_flags_request_gfx_protocol_and_32bpp() {
        let flags = CodecPolicy::default().early_capability_flags();
        assert!(
            flags.contains(ClientEarlyCapabilityFlags::SUPPORT_DYN_VC_GFX_PROTOCOL),
            "early flags must request the EGFX dynamic virtual channel (Req 9.1)"
        );
        assert!(
            flags.contains(ClientEarlyCapabilityFlags::WANT_32_BPP_SESSION),
            "early flags must request a 32bpp session"
        );
        assert!(
            CodecPolicy::default().support_dyn_vc_gfx_protocol(),
            "the connector GFX switch must be derived from (and ON in) the policy flags"
        );
    }

    // Req 9.3: the no-EGFX fallback is a 32bpp lossless fast-path bitmap
    // config with no bitmap-codec advertisement â€” standard/uncompressed
    // bitmap updates only.
    #[test]
    fn fastpath_bitmap_is_the_no_egfx_fallback() {
        let bitmap = CodecPolicy::default().fastpath_bitmap();
        assert_eq!(
            bitmap.color_depth, 32,
            "fallback must prefer 32bpp (drives WANT_32_BPP_SESSION in the connector)"
        );
        assert!(
            !bitmap.lossy_compression,
            "fallback must not request lossy compression (no color subsampling)"
        );
        assert!(
            bitmap.codecs.0.is_empty(),
            "fallback must advertise no bitmap codec: no SurfaceCommands/BitmapCodecs caps, standard bitmap updates only (Req 9.3)"
        );
    }

    // Design "Codec routing": channel selection and observed codec are
    // separate observations. The channel is chosen at negotiation; the codec
    // is observed per update. EGFX activity alone is not ClearCodec evidence.
    #[test]
    fn channel_selection_and_observed_codec_are_distinct_observations() {
        // Channel selection: no confirmed EGFX caps -> fast-path bitmap route.
        assert_eq!(
            GraphicsChannel::from_confirmed_caps(None),
            GraphicsChannel::FastpathBitmap,
            "without an EGFX confirmation the session runs on fast-path bitmaps (Req 9.3)"
        );
        let confirmed = CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::AVC_DISABLED | CapabilitiesV107Flags::SMALL_CACHE,
        };
        let egfx = GraphicsChannel::from_confirmed_caps(Some(&confirmed));
        assert_eq!(
            egfx,
            GraphicsChannel::Egfx {
                confirmed: Some(confirmed.clone()),
            },
            "a confirmed capability set selects the EGFX channel and is retained for logging"
        );
        assert_ne!(
            egfx,
            GraphicsChannel::FastpathBitmap,
            "channel states must be distinguishable"
        );

        // Observed codec: per-update classification of the supported non-AVC
        // set (Req 9.3 "server may use another supported non-AVC EGFX codec").
        for (wire, expected) in [
            (Codec1Type::Uncompressed, SupportedCodec::Uncompressed),
            (Codec1Type::ClearCodec, SupportedCodec::ClearCodec),
            (Codec1Type::Planar, SupportedCodec::Planar),
            // Requirement 8.1: upstream decodes RemoteFX inside EGFX.
            (Codec1Type::RemoteFx, SupportedCodec::RemoteFx),
        ] {
            let observed = ObservedCodec::from_wire_codec1(wire);
            assert_eq!(
                observed,
                ObservedCodec::Supported(expected),
                "{wire:?} must classify as a supported non-AVC codec"
            );
            assert!(observed.is_supported_non_avc() && !observed.is_avc());
        }
        assert_eq!(
            ObservedCodec::from_wire_codec2(Codec2Type::RemoteFxProgressive),
            ObservedCodec::Supported(SupportedCodec::RemoteFxProgressive),
            "RFX Progressive (WireToSurface2) is part of the supported set"
        );

        // AVC variants: classified distinctly so an unadvertised arrival is
        // actionable (Req 9.6/9.7 error policy, requirement 4.6).
        for wire in [Codec1Type::Avc420, Codec1Type::Avc444, Codec1Type::Avc444v2] {
            let observed = ObservedCodec::from_wire_codec1(wire);
            assert!(observed.is_avc(), "{wire:?} must classify as AVC");
            assert!(!observed.is_supported_non_avc());
        }

        // Codecs outside both sets keep their wire id for actionable errors.
        let other = ObservedCodec::from_wire_codec1(Codec1Type::Alpha);
        assert_eq!(other, ObservedCodec::Other(0xc));
        assert!(!other.is_supported_non_avc() && !other.is_avc());
        assert!(
            CHOICES
                .iter()
                .all(|&choice| !CodecPolicy::new(choice).accepts(other)),
            "no choice accepts a codec outside both sets"
        );

        // The two observations render to separate log fields (design: "log
        // channel/actual codec observations separately").
        assert_ne!(
            format!("{egfx}"),
            format!(
                "{}",
                ObservedCodec::from_wire_codec1(Codec1Type::ClearCodec)
            ),
            "channel selection and observed codec must render distinctly in logs"
        );
    }

    // Requirement 4.7: without the graphics pipeline the session details name
    // fast-path encodings with the same labels as the pipeline's, so RemoteFX
    // reads "remotefx" either way; the RemoteFX surface-bits id is the one
    // `fastpath_bitmap()` advertises.
    #[test]
    fn fast_path_codecs_are_labelled_like_the_pipeline_codecs() {
        let label = |codec: FastPathCodec| codec.to_string();
        let remotefx_id = CodecPolicy::new(GraphicsChoice::RemoteFx)
            .fastpath_bitmap()
            .codecs
            .0[0]
            .id;
        assert_eq!(label(FastPathCodec::SurfaceBits(remotefx_id)), "remotefx");
        assert_eq!(
            label(FastPathCodec::SurfaceBits(remotefx_id)),
            ObservedCodec::from_wire_codec1(Codec1Type::RemoteFx).to_string()
        );
        assert_eq!(label(FastPathCodec::SurfaceBits(0)), "uncompressed");
        assert_eq!(label(FastPathCodec::SurfaceBits(0x0a)), "codec-0x0a");
        let bitmap = |compressed, bpp| label(FastPathCodec::Bitmap { compressed, bpp });
        assert_eq!(bitmap(true, 32), "planar");
        assert_eq!(bitmap(true, 16), "interleaved");
        assert_eq!(bitmap(false, 32), "uncompressed");

        let policy = CodecErrorPolicy::for_codecs(CodecPolicy::new(GraphicsChoice::RemoteFx));
        policy.note_fast_path_codec(FastPathCodec::SurfaceBits(remotefx_id));
        policy.note_fast_path_codec(FastPathCodec::SurfaceBits(remotefx_id));
        policy.note_fast_path_codec(FastPathCodec::Bitmap {
            compressed: true,
            bpp: 32,
        });
        let observation = policy.observation();
        assert_eq!(observation.codecs, ["remotefx", "planar"]);
        assert_eq!(observation.choice, Some(GraphicsChoice::RemoteFx));
        assert_eq!(
            policy.terminal_error(),
            None,
            "an observation, not a verdict"
        );
    }

    // Spec rdp-terminal-graphics requirement 5.1: OpenH264 is loaded at run
    // time and never compiled into 1-1. The locked graph (Cargo.lock is
    // committed and lists only activated dependencies) has the bindings with
    // `libloading` and without the C build `source` brings (`cc`, `nasm-rs`),
    // and no H.264 encoder crate.
    #[test]
    fn openh264_is_loaded_at_run_time_and_never_compiled_in() {
        let lock_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.lock");
        let lock = std::fs::read_to_string(&lock_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", lock_path.display()))
            // A Windows checkout may have CRLF line ends.
            .replace("\r\n", "\n");
        let package = |name: &str| {
            lock.split("[[package]]")
                .find(|entry| entry.contains(&format!("name = \"{name}\"\n")))
                .unwrap_or_else(|| panic!("{name} is locked"))
                .to_owned()
        };

        let sys = package("openh264-sys2");
        assert!(sys.contains("version = \"0.9.10\""), "{sys}");
        assert!(sys.contains("\"libloading"), "loaded at run time: {sys}");
        for compiler in ["\"cc", "\"nasm-rs", "\"walkdir"] {
            assert!(!sys.contains(compiler), "OpenH264 is not compiled: {sys}");
        }
        assert!(package("openh264").contains("version = \"0.9.10\""));
        for banned in ["nasm-rs", "openh264-bundled", "x264", "x264-sys"] {
            assert!(
                !lock.contains(&format!("name = \"{banned}\"")),
                "'{banned}' must never enter the locked build"
            );
        }
    }

    // ------------------------------------------------------------------
    // Task 9.3 (Req 9.6/9.7): terminal codec/decode error policy
    // ------------------------------------------------------------------

    use ironrdp_egfx::pdu::{EndFramePdu, WireToSurface1Pdu};

    fn avc_wire_pdu(codec: Codec1Type) -> WireToSurface1Pdu {
        WireToSurface1Pdu {
            surface_id: 1,
            codec_id: codec,
            pixel_format: ironrdp_egfx::pdu::PixelFormat::XRgb,
            destination_rectangle: ironrdp_pdu::geometry::ExclusiveRectangle {
                left: 0,
                top: 0,
                right: 64,
                bottom: 64,
            },
            bitmap_data: vec![0; 16],
        }
    }

    /// Req 9.6: an AVC arrival the pipeline forwards un-decoded is terminal
    /// with an actionable error naming the variant and the remediation.
    #[test]
    fn avc_arrival_is_terminal_with_actionable_error() {
        for (codec, name) in [
            (Codec1Type::Avc444, "avc444"),
            (Codec1Type::Avc444v2, "avc444v2"),
            (Codec1Type::Avc420, "avc420"),
        ] {
            let policy = CodecErrorPolicy::new();
            policy.note_unhandled_pdu(&GfxPdu::WireToSurface1(avc_wire_pdu(codec)));
            let terminal = policy.terminal_error().expect("{name} arrival is terminal");
            assert!(
                terminal.contains(name),
                "error names the variant: {terminal}"
            );
            assert!(
                terminal.to_lowercase().contains("h.264"),
                "error says what the codec is: {terminal}"
            );
            assert!(
                terminal.to_lowercase().contains("connect again"),
                "error says what to do: {terminal}"
            );
        }
    }

    /// Req 9.6 ("unsupported codec including AVC"): a non-AVC codec outside
    /// the advertised set is terminal too, with its wire id in the message.
    #[test]
    fn unsupported_non_avc_codec_classification_is_terminal() {
        let policy = CodecErrorPolicy::new();
        policy.note_unhandled_pdu(&GfxPdu::WireToSurface1(avc_wire_pdu(Codec1Type::Alpha)));
        let terminal = policy
            .terminal_error()
            .expect("unsupported non-AVC codec arrival is terminal (Req 9.6)");
        assert!(
            terminal.contains("codec-0x0c"),
            "error carries the observed codec id: {terminal}"
        );
        assert!(
            terminal.to_lowercase().contains("connect again"),
            "error is actionable: {terminal}"
        );
    }

    // Requirement 4.6: an AVC variant is accepted only when the choice in
    // force advertised it, whether upstream decoded it or forwarded it;
    // otherwise it stays terminal with the existing message.
    #[test]
    fn avc_arrival_is_terminal_unless_the_choice_advertised_it() {
        for choice in CHOICES {
            for (codec, variant) in [
                (Codec1Type::Avc420, AvcVariant::Avc420),
                (Codec1Type::Avc444, AvcVariant::Avc444),
                (Codec1Type::Avc444v2, AvcVariant::Avc444v2),
            ] {
                let advertised = matches!(
                    (choice, variant),
                    (GraphicsChoice::Avc420, AvcVariant::Avc420) | (GraphicsChoice::Avc444, _)
                );
                assert_eq!(
                    CodecPolicy::new(choice).advertises_avc(variant),
                    advertised,
                    "{choice:?} {variant}"
                );
                let delivered = CodecErrorPolicy::for_codecs(CodecPolicy::new(choice));
                delivered.note_bitmap_delivered(codec);
                let forwarded = CodecErrorPolicy::for_codecs(CodecPolicy::new(choice));
                forwarded.note_unhandled_pdu(&GfxPdu::WireToSurface1(avc_wire_pdu(codec)));
                for policy in [&delivered, &forwarded] {
                    match policy.terminal_error() {
                        None => assert!(advertised, "{choice:?} did not advertise {variant}"),
                        Some(error) => {
                            assert!(!advertised, "{choice:?} advertised {variant}: {error}");
                            assert!(
                                error.contains(&variant.to_string()) && error.contains("H.264"),
                                "{error}"
                            );
                        }
                    }
                }
                assert_eq!(
                    delivered.take_graphics_activity().bitmap_delivered,
                    advertised,
                    "an accepted AVC delivery is a decode success ({choice:?} {variant})"
                );
            }
        }
    }

    // Requirement 8.1: RemoteFX (codec 0x3) inside the graphics pipeline is
    // supported for every choice; the delivery is a decode success and the
    // observation names it.
    #[test]
    fn remotefx_in_the_pipeline_is_supported_for_every_choice() {
        for choice in CHOICES {
            let policy = CodecErrorPolicy::for_codecs(CodecPolicy::new(choice));
            assert_eq!(policy.codecs(), CodecPolicy::new(choice));
            policy.note_bitmap_delivered(Codec1Type::RemoteFx);
            policy.note_unhandled_pdu(&GfxPdu::WireToSurface1(avc_wire_pdu(Codec1Type::RemoteFx)));
            assert!(policy.terminal_error().is_none(), "{choice:?}");
            assert!(
                policy.take_graphics_activity().bitmap_delivered,
                "{choice:?}"
            );
            assert_eq!(policy.observation().codecs, ["remotefx"], "{choice:?}");
        }
    }

    // Requirement 4.7: accepted AVC arrivals are named in the observation,
    // so the setting can be checked against what the server sends.
    #[test]
    fn accepted_avc_arrivals_are_named() {
        let policy = CodecErrorPolicy::for_codecs(CodecPolicy::new(GraphicsChoice::Avc444));
        for codec in [
            Codec1Type::Avc420,
            Codec1Type::Avc444,
            Codec1Type::Avc444v2,
            Codec1Type::Avc444,
        ] {
            policy.note_bitmap_delivered(codec);
        }
        assert_eq!(policy.terminal_error(), None);
        assert_eq!(
            policy.observation().codecs,
            ["avc420", "avc444", "avc444v2"]
        );
    }

    // Requirements 4.3 and 4.7: the details carry the choice in force and,
    // for a host set to H.264, the decoder in use or why H.264 is not offered.
    #[test]
    fn the_details_name_the_choice_in_force_and_the_decoder() {
        use crate::rdp::h264::connection::NotOffered;
        let observation = |choice, details: Option<H264Details>| {
            CodecErrorPolicy::for_codecs(CodecPolicy::new(choice))
                .with_h264(details.as_ref())
                .observation()
        };
        assert_eq!(
            observation(GraphicsChoice::Automatic, None),
            GraphicsObservation {
                choice: Some(GraphicsChoice::Automatic),
                ..Default::default()
            }
        );
        assert_eq!(
            observation(
                GraphicsChoice::Avc444,
                Some(H264Details::Decoder("Cisco OpenH264 2.7.0".into()))
            ),
            GraphicsObservation {
                choice: Some(GraphicsChoice::Avc444),
                decoder: Some("Cisco OpenH264 2.7.0".into()),
                ..Default::default()
            }
        );
        assert_eq!(
            observation(
                GraphicsChoice::Automatic,
                Some(H264Details::NotOffered(NotOffered::NotInstalled))
            ),
            GraphicsObservation {
                choice: Some(GraphicsChoice::Automatic),
                h264_not_offered: Some(crate::rdp::h264::connection::NOT_INSTALLED.into()),
                ..Default::default()
            }
        );
        // The UI reads camelCase; details absent before this change still read.
        let json = serde_json::to_value(observation(
            GraphicsChoice::Automatic,
            Some(H264Details::NotOffered(NotOffered::Mismatch)),
        ))
        .unwrap();
        assert_eq!(json["choice"], "automatic");
        assert!(
            json["h264NotOffered"]
                .as_str()
                .unwrap()
                .contains("does not match")
        );
        let old: GraphicsObservation =
            serde_json::from_value(serde_json::json!({"channels": [], "codecs": []})).unwrap();
        assert_eq!(old, GraphicsObservation::default());
    }

    // Requirements 5.4 and 6.1: the details carry the picture path and why.
    #[test]
    fn the_details_name_the_picture_path_and_its_reason() {
        use crate::rdp::h264::picture::{PictureChoice, PictureReason};
        use crate::renderer::picture::PicturePath;
        let policy = || CodecErrorPolicy::for_codecs(CodecPolicy::new(GraphicsChoice::Avc444));

        // Without H.264 in force there is no picture path.
        assert_eq!(policy().with_picture(None).observation().picture_path, None);

        let observation = policy()
            .with_picture(Some(PictureChoice {
                path: PicturePath::CpuConversion,
                reason: PictureReason::Canvas,
            }))
            .observation();
        assert_eq!(observation.picture_path, Some(PicturePath::CpuConversion));
        assert_eq!(
            observation.picture_path_reason.as_deref(),
            Some("the canvas shows the session")
        );

        let json = serde_json::to_value(&observation).unwrap();
        assert_eq!(json["picturePath"], "cpuConversion");
        assert_eq!(json["picturePathReason"], "the canvas shows the session");
        for (path, wire) in [
            (PicturePath::NoCopy, "noCopy"),
            (PicturePath::GpuConversion, "gpuConversion"),
            (PicturePath::CpuConversion, "cpuConversion"),
        ] {
            assert_eq!(serde_json::to_value(path).unwrap(), wire);
        }
        let old: GraphicsObservation =
            serde_json::from_value(serde_json::json!({"channels": [], "codecs": []})).unwrap();
        assert_eq!(old.picture_path, None);
        let round: GraphicsObservation = serde_json::from_value(json).unwrap();
        assert_eq!(round, observation);
    }

    // Requirement 4.6: an H.264 arrival the connection did not offer says
    // whether the host's setting or the missing decoder kept H.264 off.
    #[test]
    fn an_unoffered_h264_arrival_says_what_kept_it_off() {
        use crate::rdp::h264::connection::NotOffered;
        let arrival = |choice, details: Option<H264Details>, codec| {
            let policy =
                CodecErrorPolicy::for_codecs(CodecPolicy::new(choice)).with_h264(details.as_ref());
            policy.note_unhandled_pdu(&GfxPdu::WireToSurface1(avc_wire_pdu(codec)));
            policy.terminal_error().expect("terminal")
        };

        let setting = arrival(GraphicsChoice::Automatic, None, Codec1Type::Avc444);
        assert!(
            setting.contains("Graphics setting did not offer avc444")
                && setting.contains("Set the host's Graphics to H.264 AVC444")
                && setting.contains("connect again"),
            "{setting}"
        );
        let only_420 = arrival(GraphicsChoice::Avc420, None, Codec1Type::Avc444v2);
        assert!(only_420.contains("H.264 AVC444"), "{only_420}");
        let avc420 = arrival(GraphicsChoice::RemoteFx, None, Codec1Type::Avc420);
        assert!(avc420.contains("H.264 AVC420"), "{avc420}");

        let decoder = arrival(
            GraphicsChoice::Automatic,
            Some(H264Details::NotOffered(NotOffered::NotInstalled)),
            Codec1Type::Avc420,
        );
        assert!(
            decoder.contains(&format!(
                "this connection did not offer H.264: {}",
                crate::rdp::h264::connection::NOT_INSTALLED
            )) && decoder.contains("connect again"),
            "{decoder}"
        );
        for message in [setting, decoder] {
            assert!(!message.contains("does not decode"), "{message}");
        }
    }

    /// Req 9.6 exactness: only UNSUPPORTED classifications terminate. A
    /// supported delivery is a decode success (the 9.7 reset signal), and
    /// non-bitmap unhandled PDUs (e.g. a server-side frame acknowledge)
    /// never kill the session.
    #[test]
    fn supported_delivery_and_non_bitmap_pdus_stay_non_terminal() {
        let policy = CodecErrorPolicy::new();
        policy.note_bitmap_delivered(Codec1Type::ClearCodec);
        policy.note_bitmap_delivered(Codec1Type::Uncompressed);
        policy.note_bitmap_delivered(Codec1Type::Planar);
        policy.note_unhandled_pdu(&GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }));
        assert!(
            policy.terminal_error().is_none(),
            "supported decodes and non-bitmap PDUs are not codec errors"
        );
        assert!(
            policy.evaluate_decode_outcome(Some(0)).is_none(),
            "an unchanged failure counter with successful decodes is not terminal"
        );
    }

    /// Req 9.7: three consecutive failure observations terminate; a decoded
    /// frame between failures resets the counter (fail, fail, success, fail,
    /// fail stays alive; the third CONSECUTIVE failure terminates).
    #[test]
    fn three_consecutive_decode_failures_terminate_and_success_resets() {
        let policy = CodecErrorPolicy::new();
        // Baseline sample (channel setup, nothing decoded yet).
        assert!(policy.evaluate_decode_outcome(Some(0)).is_none());

        let strike =
            |policy: &CodecErrorPolicy, dropped: u64| policy.evaluate_decode_outcome(Some(dropped));

        // Two consecutive failures: alive.
        assert!(
            strike(&policy, 1).is_none(),
            "first failure is not terminal"
        );
        assert!(
            strike(&policy, 2).is_none(),
            "second consecutive failure is not terminal"
        );

        // A successfully decoded frame resets the counter.
        policy.note_bitmap_delivered(Codec1Type::ClearCodec);
        assert!(
            strike(&policy, 2).is_none(),
            "a successful decode resets the failure counter"
        );

        // Two more failures after the reset: still alive (Req 9.7 â€” only
        // CONSECUTIVE failures count).
        assert!(strike(&policy, 3).is_none());
        assert!(strike(&policy, 4).is_none());

        // Third consecutive failure: terminal, actionable.
        let terminal = strike(&policy, 5).expect("third consecutive failure is terminal");
        assert!(
            terminal.contains("decode"),
            "decode error says what failed: {terminal}"
        );
        assert!(
            terminal.to_lowercase().contains("connect again"),
            "decode error is actionable: {terminal}"
        );

        // Terminal is final: further samples cannot revive or replace it.
        policy.note_bitmap_delivered(Codec1Type::ClearCodec);
        let after = strike(&policy, 4).expect("terminal is sticky");
        assert_eq!(after, terminal, "the first terminal error wins");
    }

    /// Neutral windows (frame boundaries, non-graphics PDUs, non-rising
    /// counter without deliveries) neither strike nor reset.
    #[test]
    fn neutral_windows_preserve_the_strike_counter() {
        let policy = CodecErrorPolicy::new();
        assert!(policy.evaluate_decode_outcome(Some(0)).is_none()); // baseline
        assert!(policy.evaluate_decode_outcome(Some(1)).is_none()); // strike 1
        assert!(
            policy.evaluate_decode_outcome(Some(1)).is_none(),
            "EndFrame-only window is neutral, not a reset"
        );
        assert!(
            policy.evaluate_decode_outcome(Some(1)).is_none(),
            "neutral windows do not strike"
        );
        assert!(
            policy.evaluate_decode_outcome(Some(2)).is_none(),
            "strike 2 after neutrals"
        );
        assert!(
            policy.evaluate_decode_outcome(Some(3)).is_some(),
            "strike 3 (the frame after the neutral windows) is terminal â€” \
             neutrals preserved strikes 1 and 2"
        );
    }

    /// Without an attached graphics pipeline DVC there is nothing to
    /// sample; only an already-reported handler terminal can surface.
    #[test]
    fn evaluate_without_graphics_pipeline_reports_handler_terminal_only() {
        let policy = CodecErrorPolicy::new();
        assert!(
            policy.evaluate_decode_outcome(None).is_none(),
            "fast-path-only sessions never trip the EGFX decode policy"
        );
        policy.note_unhandled_pdu(&GfxPdu::WireToSurface1(avc_wire_pdu(Codec1Type::Avc444)));
        assert!(
            policy.evaluate_decode_outcome(None).is_some(),
            "a handler-reported terminal surfaces even without a counter sample"
        );
    }

    // Spec rdp-h264-zero-copy 9.1: the summary counts graphics frames with
    // H.264 under the picture path in force, and read-backs.
    #[test]
    fn a_graphics_frame_with_h264_counts_once_under_the_path_in_force() {
        use crate::rdp::h264::picture::{PictureChoice, PictureReason};
        use crate::renderer::picture::PicturePath;
        let policy = CodecErrorPolicy::for_codecs(CodecPolicy::new(GraphicsChoice::Avc420))
            .with_picture(Some(PictureChoice {
                path: PicturePath::CpuConversion,
                reason: PictureReason::Canvas,
            }));
        // One frame: three region rectangles of one picture and a ClearCodec tile.
        for codec in [
            Codec1Type::Avc420,
            Codec1Type::Avc420,
            Codec1Type::ClearCodec,
            Codec1Type::Avc420,
        ] {
            policy.note_bitmap_delivered(codec);
        }
        policy.note_frame_complete();
        // A frame without H.264, and an empty frame.
        policy.note_bitmap_delivered(Codec1Type::ClearCodec);
        policy.note_frame_complete();
        policy.note_frame_complete();
        // A frame that never completes, then a reset in the middle of one.
        policy.note_bitmap_delivered(Codec1Type::Avc420);
        policy.discard_incomplete_frame();
        policy.note_frame_complete();
        policy.note_bitmap_delivered(Codec1Type::Avc420);
        policy.note_output_reset(64, 64);
        policy.note_frame_complete();

        let counts = policy.h264_counts();
        assert_eq!(counts.frames(PicturePath::CpuConversion), 1);
        assert_eq!(counts.frames(PicturePath::GpuConversion), 0);
        assert_eq!(counts.frames(PicturePath::NoCopy), 0);
        assert_eq!(counts.read_backs(), 0, "today's path reads nothing back");

        policy.note_read_back();
        policy.note_read_back();
        assert_eq!(policy.h264_counts().read_backs(), 2);
    }

    // Task 3.7: a frame whose H.264 pictures all went to the GPU counts under
    // conversion on the GPU; a frame with any picture converted on the CPU,
    // a mixed one included, under conversion on the CPU. A GPU picture is
    // reported as a delivered AVC420 bitmap with its drawn rectangles, and
    // the details follow a change of the path.
    #[test]
    fn a_graphics_frame_counts_under_the_path_its_pictures_took() {
        use crate::rdp::h264::picture::{GpuExit, PictureChoice, PictureReason};
        use crate::renderer::picture::PicturePath;
        let rect = ironrdp_pdu::geometry::ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 8,
            bottom: 8,
        };
        let policy = CodecErrorPolicy::for_codecs(CodecPolicy::new(GraphicsChoice::Avc420))
            .with_picture(Some(PictureChoice {
                path: PicturePath::GpuConversion,
                reason: PictureReason::Requested,
            }));
        let gpu = |path| {
            policy.note_gpu_picture(Codec1Type::Avc420, path, 1, std::slice::from_ref(&rect));
        };
        // All on the GPU.
        gpu(PicturePath::GpuConversion);
        gpu(PicturePath::GpuConversion);
        policy.note_frame_complete();
        // Mixed, in both orders.
        gpu(PicturePath::GpuConversion);
        policy.note_bitmap_delivered(Codec1Type::Avc420);
        policy.note_frame_complete();
        policy.note_bitmap_delivered(Codec1Type::Avc420);
        gpu(PicturePath::GpuConversion);
        policy.note_frame_complete();
        // All on the CPU, and a frame with a GPU picture besides ClearCodec.
        policy.note_bitmap_delivered(Codec1Type::Avc420);
        policy.note_frame_complete();
        policy.note_bitmap_delivered(Codec1Type::ClearCodec);
        gpu(PicturePath::GpuConversion);
        policy.note_frame_complete();
        // Task 7.2: a hardware decoder's surfaces count under no copy, unless
        // a picture of the frame cost more.
        gpu(PicturePath::NoCopy);
        gpu(PicturePath::NoCopy);
        policy.note_frame_complete();
        gpu(PicturePath::NoCopy);
        gpu(PicturePath::GpuConversion);
        policy.note_frame_complete();
        gpu(PicturePath::NoCopy);
        policy.note_bitmap_delivered(Codec1Type::Avc420);
        policy.note_frame_complete();

        let counts = policy.h264_counts();
        assert_eq!(counts.frames(PicturePath::GpuConversion), 3);
        assert_eq!(counts.frames(PicturePath::CpuConversion), 4);
        assert_eq!(counts.frames(PicturePath::NoCopy), 1);
        let activity = policy.take_graphics_activity();
        assert!(
            activity.bitmap_delivered,
            "a GPU picture is a decoded update"
        );
        assert_eq!(policy.observation().codecs, ["avc420", "clearcodec"]);

        policy.note_picture_path(PictureChoice::left_gpu(GpuExit::TooManyReadBacks));
        let observation = policy.observation();
        assert_eq!(observation.picture_path, Some(PicturePath::CpuConversion));
        assert_eq!(
            observation.picture_path_reason.as_deref(),
            Some("left the GPU: too many read-backs")
        );
    }

    // Task 4.2 fix round: a frame converted on the CPU counts with the first
    // reason the tap noted for one of its updates; a frame on the GPU drops
    // the reasons its updates noted; without a noted reason a frame counts
    // with the reason of the path in effect when that is conversion on the
    // CPU, and as "no reason recorded" otherwise. While the path in effect
    // sends pictures to the GPU, the details name each reason once after
    // the path's own.
    #[test]
    fn frames_on_the_cpu_count_with_their_reasons_and_the_details_name_them() {
        use crate::rdp::h264::picture::{GpuExit, PictureChoice, PictureReason};
        use crate::renderer::picture::PicturePath;
        let rect = ironrdp_pdu::geometry::ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 8,
            bottom: 8,
        };
        let policy = CodecErrorPolicy::for_codecs(CodecPolicy::new(GraphicsChoice::Avc444))
            .with_picture(Some(PictureChoice {
                path: PicturePath::NoCopy,
                reason: PictureReason::Requested,
            }));
        let chosen = policy.observation().picture_path_reason.expect("a reason");
        let cpu = |reason: Option<&str>| {
            if let Some(reason) = reason {
                policy.note_cpu_update(reason);
            }
            policy.note_bitmap_delivered(Codec1Type::Avc444v2);
        };
        let gpu = || {
            policy.note_gpu_picture(
                Codec1Type::Avc444v2,
                PicturePath::NoCopy,
                1,
                std::slice::from_ref(&rect),
            );
        };
        // Two reasons in one frame: the first counts.
        cpu(Some("surface mapped scaled"));
        cpu(Some("surface not mapped"));
        policy.note_frame_complete();
        cpu(Some("surface mapped scaled"));
        gpu();
        policy.note_frame_complete();
        // Noted, but the frame went to the GPU: nothing counts.
        policy.note_cpu_update("frame store queue full");
        gpu();
        policy.note_frame_complete();
        // Noted in a frame that never completed: forgotten.
        cpu(Some("surface not mapped"));
        policy.discard_incomplete_frame();
        cpu(None);
        policy.note_frame_complete();
        let counts = policy.h264_counts();
        assert_eq!(counts.frames(PicturePath::CpuConversion), 3);
        assert_eq!(counts.frames(PicturePath::NoCopy), 1);
        assert_eq!(
            counts.cpu_reasons(),
            [("surface mapped scaled", 2), ("no reason recorded", 1)]
        );
        assert_eq!(
            policy.observation().picture_path_reason.as_deref(),
            Some(
                format!(
                    "{chosen}; some on the CPU: surface mapped scaled, surface not mapped, \
                     frame store queue full"
                )
                .as_str()
            )
        );

        // Once the tap left the GPU, the path in effect gives the reason.
        policy.note_picture_path(PictureChoice::left_gpu(GpuExit::TooManyReadBacks));
        cpu(None);
        policy.note_frame_complete();
        assert_eq!(
            policy.h264_counts().cpu_reasons(),
            [
                ("surface mapped scaled", 2),
                ("no reason recorded", 1),
                ("left the GPU: too many read-backs", 1)
            ]
        );
        assert_eq!(
            policy.observation().picture_path_reason.as_deref(),
            Some("left the GPU: too many read-backs"),
            "the path in effect is the CPU's: no reasons after it"
        );
    }

    #[test]
    fn frames_count_per_path_and_never_without_one() {
        use crate::renderer::picture::PicturePath;
        let mut counts = H264Counts::default();
        counts.add_frame(PicturePath::NoCopy);
        counts.add_frame(PicturePath::GpuConversion);
        counts.add_frame(PicturePath::GpuConversion);
        assert_eq!(counts.frames(PicturePath::NoCopy), 1);
        assert_eq!(counts.frames(PicturePath::GpuConversion), 2);
        assert_eq!(counts.frames(PicturePath::CpuConversion), 0);

        // No picture path is in force without H.264: nothing to count under.
        let policy = CodecErrorPolicy::for_codecs(CodecPolicy::new(GraphicsChoice::Avc420));
        policy.note_bitmap_delivered(Codec1Type::Avc420);
        policy.note_frame_complete();
        assert_eq!(policy.h264_counts(), H264Counts::default());
    }
}
