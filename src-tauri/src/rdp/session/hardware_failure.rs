// Spec rdp-h264-zero-copy, task 7.3 (requirements 5.2, 5.4; design, Error
// Handling, "Hardware decoder fails on an access unit"; maintainer decision
// of 5 December 2026): a session on the native layer whose host is set to
// H.264 gets the platform's hardware decoder by the Windows default (the
// conditions name Windows' defaults, so this runs the same on every system).
// The hardware decoder here is a stand-in that fails on its nth access unit,
// as the system's decoder fails (a `DecoderError` from `decode`); the
// software decoder is a stand-in too, or missing (`Script::software`). The
// session connects through the production connect function
// (`connect_through`), so whether the hardware decoder may be used on its
// host is read from the session manager's marks as in production; the test
// stands in for the attempt alone. The test is the host of every connection
// the session makes: it opens the graphics channel, sends frames, and reads
// what the session shows on the native layer (the render side is the CPU
// model, which imports the stand-in's surfaces as a working import does).

use super::*;
use crate::rdp::egfx::GraphicsChannel;
use crate::rdp::h264::connection::{ReadyDecoder, graphics_in_force_with};
use crate::rdp::h264::hardware::HostKey;
use crate::rdp::h264::picture::{
    HostDecoder, PictureConditions, PictureDecoder, PictureDefaults, PictureOutput, PictureOverride,
};
use crate::renderer::display_path::{Path, Platform, RenderAdapter};
use crate::renderer::picture::{Picture, PicturePath};
use crate::renderer::session_picture::model::{ModelImports, ModelServer, ModelSession};
use crate::renderer::session_picture::testing::{
    FakeSurface, i420, nv12, output_rect, output_region,
};
use crate::renderer::shared_frame::RectPixels;
use crate::store::connections::GraphicsChoice;
use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::pdu::{Avc420Region, Avc444BitmapStream, Encoding, QuantQuality};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The first byte of an access unit the software stand-in fails on.
const FAILING: u8 = 0xEE;

/// The text the stand-in fails with: the Windows decoder's own.
const NO_PICTURE: &str = "the hardware H.264 decoder gave no picture for the access unit";

/// Stands in for the platform's hardware decoder: each access unit gives a
/// surface of a picture that depends on the unit and the count, or planes
/// once asked for them; its `fail_on`th access unit fails, and every later
/// one decodes again (the session must not need that).
struct HardwareStandIn {
    output: PictureOutput,
    decoded: usize,
    fail_on: Option<usize>,
}

impl PictureDecoder for HardwareStandIn {
    fn decode(&mut self, access_unit: &[u8]) -> DecoderResult<Picture> {
        self.decoded += 1;
        if Some(self.decoded) == self.fail_on {
            return Err(DecoderError::msg(NO_PICTURE));
        }
        let seed = access_unit.iter().fold(
            u32::try_from(self.decoded).expect("a few access units"),
            |seed, byte| seed.wrapping_mul(31).wrapping_add(u32::from(*byte)),
        );
        let frame = i420(u32::from(W), u32::from(H), seed % 251);
        Ok(match self.output {
            PictureOutput::Surfaces => Picture::Surface(Box::new(FakeSurface::new(nv12(&frame)))),
            PictureOutput::Planes => Picture::Planes(frame),
        })
    }

    fn name(&self) -> &str {
        "Test hardware decoder"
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

/// Stands in for Cisco's decoder: planes that depend on the access unit and
/// the count; an access unit starting with [`FAILING`] fails.
#[derive(Default)]
struct SoftwareStandIn {
    pictures: usize,
}

impl H264Decoder for SoftwareStandIn {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        Err(DecoderError::msg("planes only"))
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        self.pictures += 1;
        if data.first() == Some(&FAILING) {
            return Err(DecoderError::msg("the software stand-in failed"));
        }
        let seed = data.iter().fold(self.pictures, |seed, byte| {
            seed.wrapping_mul(31).wrapping_add(usize::from(*byte))
        });
        let (w, h) = (usize::from(W), usize::from(H));
        let plane = |len: usize, step: usize| -> Vec<u8> {
            (0..len)
                .map(|i| (seed.wrapping_add(i * step) % 256) as u8)
                .collect()
        };
        Yuv420Frame::new(
            W,
            H,
            plane(w * h, 7),
            w,
            plane(w * h / 4, 13),
            plane(w * h / 4, 29),
            w / 2,
        )
    }

    fn supports_yuv420(&self) -> bool {
        true
    }
}

/// Whether the stand-in for the attempt goes by what the connect function
/// was told: `Read`, as every connection does; `Ignored`, it tries the
/// hardware decoder whatever the marks say, to hold the session to its own
/// bound (once per session).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marks {
    Read,
    Ignored,
}

/// Whether the host answers the session's connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    Always,
    /// The first only; every later one fails as a host that cannot be
    /// reached does.
    FirstOnly,
}

/// Whether the session reconnects after a lost connection (the user's
/// setting).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LostConnections {
    Reconnected,
    NotReconnected,
}

/// The hardware decoder a connection's search makes.
#[derive(Debug, Clone, Copy)]
enum Hardware {
    /// [`HardwareStandIn`], whose `fail_on`th access unit fails.
    StandIn { fail_on: Option<usize> },
    /// The system's decoder on the adapter of this LUID.
    #[cfg(windows)]
    System(crate::renderer::display_path::AdapterLuid),
}

/// Whether the test's machine has the other decoder, the one of
/// `rdp-terminal-graphics` (Cisco's), which a connection falls back to when
/// the hardware decoder is not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Software {
    Ready,
    NotInstalled,
}

/// What every connection of a hosted session gets.
#[derive(Debug, Clone, Copy)]
struct Script {
    graphics: GraphicsChoice,
    hardware: Hardware,
    software: Software,
    marks: Marks,
    reach: Reach,
}

/// One connection the session made: what its details and counters say.
struct Made {
    policy: Arc<CodecErrorPolicy>,
}

/// A session on the native layer, with the test as the host of each of its
/// connections.
struct Hosted {
    id: String,
    events: Arc<RecordedEvents>,
    events_rx: watch::Receiver<usize>,
    store: Arc<SharedFrame>,
    _render: ModelServer,
    made: Arc<StdMutex<Vec<Made>>>,
    hardware_made: Arc<AtomicUsize>,
    peers: Arc<StdMutex<VecDeque<tokio::io::DuplexStream>>>,
    peer: Option<ironrdp_tokio::TokioFramed<tokio::io::DuplexStream>>,
    compressor: Compressor,
}

impl Hosted {
    /// A session of `manager` to `config`'s host, with automatic reconnects
    /// after a lost connection off: the one reconnect for a failed hardware
    /// decoder does not depend on them.
    async fn start(manager: &SessionManager, config: ConnectionConfig, script: Script) -> Self {
        Self::start_with(manager, config, script, LostConnections::NotReconnected).await
    }

    /// [`Self::start`], automatic reconnects after a lost connection as
    /// `lost` says.
    async fn start_with(
        manager: &SessionManager,
        config: ConnectionConfig,
        script: Script,
        lost: LostConnections,
    ) -> Self {
        let store = SharedFrame::new(u32::from(W), u32::from(H));
        let render = ModelServer::serving(&store, ModelSession::importing(ModelImports::Working));
        let made = Arc::new(StdMutex::new(Vec::new()));
        let hardware_made = Arc::new(AtomicUsize::new(0));
        let peers = Arc::new(StdMutex::new(VecDeque::new()));
        let connect: ConnectFn = {
            let (made, hardware_made, peers) = (
                Arc::clone(&made),
                Arc::clone(&hardware_made),
                Arc::clone(&peers),
            );
            let attempts = AtomicUsize::new(0);
            let adapter = match script.hardware {
                Hardware::StandIn { .. } => RenderAdapter::Unnamed,
                #[cfg(windows)]
                Hardware::System(luid) => RenderAdapter::Luid(luid),
            };
            // The session's connect function as the manager makes it, so
            // every connection goes through what it looks up for an attempt:
            // the host's mark, the display path and the session's frame
            // store. Only the part that opens the connection is the test's:
            // the test is the host, and brings the decoders.
            let attempt: super::AttemptFn = Arc::new(
                move |_: &ConnectionConfig,
                      _: Option<&str>,
                      _: u32,
                      _: u32,
                      _: crate::rdp::client::ConnectionTrust,
                      _: &crate::rdp::h264::connection::DecoderSource,
                      display: crate::renderer::display_path::Showing,
                      store: Option<std::sync::Weak<SharedFrame>>,
                      hardware: HostDecoder| {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    if script.reach == Reach::FirstOnly && attempt > 1 {
                        return Box::pin(async {
                            ConnectionOutcome::Failed(
                                "TCP connection failed: no route to host".into(),
                            )
                        });
                    }
                    let (client, server) = tokio::io::duplex(EGFX_DUPLEX_CAPACITY);
                    peers.lock().unwrap().push_back(server);
                    // What the stand-in goes by. `Marks::Ignored` stands for
                    // a connect function that does not read the mark, to
                    // hold the session to its own bound (once per session).
                    let host = match script.marks {
                        Marks::Read => hardware,
                        Marks::Ignored => HostDecoder::Usable,
                    };
                    // What `attempt_rdp_connection_with_share` decides, with the
                    // Windows default on whatever system the test runs, whatever
                    // `ONE_ONE_H264_PICTURE` says in the test's environment.
                    let mut conditions =
                        PictureConditions::for_connection(display, store.as_ref(), host);
                    conditions.requested = PictureOverride::Defaults;
                    conditions.defaults = PictureDefaults::of(Platform::Windows);
                    let graphics = graphics_in_force_with(
                        script.graphics,
                        |adapter| {
                            hardware_made.fetch_add(1, Ordering::SeqCst);
                            match script.hardware {
                                Hardware::StandIn { fail_on } => {
                                    assert_eq!(adapter, RenderAdapter::Unnamed);
                                    Ok(Box::new(HardwareStandIn {
                                        output: PictureOutput::Surfaces,
                                        decoded: 0,
                                        fail_on,
                                    })
                                        as Box<dyn PictureDecoder>)
                                }
                                #[cfg(windows)]
                                Hardware::System(_) => {
                                    crate::rdp::h264::hardware::platform_decoder(adapter)
                                }
                            }
                        },
                        || match script.software {
                            Software::Ready => Ok(ReadyDecoder {
                                name: "Test software decoder".into(),
                                decoder: Box::new(SoftwareStandIn::default()),
                            }),
                            Software::NotInstalled => {
                                Err(crate::rdp::h264::connection::NotOffered::NotInstalled)
                            }
                        },
                        conditions,
                    );
                    let channel = GraphicsChannel::for_connection(
                        graphics.codecs,
                        graphics.decoder,
                        graphics.picture,
                        store,
                    );
                    let policy = Arc::new(
                        CodecErrorPolicy::for_codecs(graphics.codecs)
                            .with_h264(graphics.h264.as_ref())
                            .with_picture(channel.picture_in_effect()),
                    );
                    made.lock().unwrap().push(Made {
                        policy: Arc::clone(&policy),
                    });
                    Box::pin(async move {
                        let mut result = crate::rdp::baseline::synthetic_connection_result(W, H);
                        result.suppress_output_support = true;
                        crate::rdp::egfx::attach_to_stage_channels_with(
                            &mut result.static_channels,
                            DRDYNVC_CHANNEL_ID,
                            &policy,
                            channel,
                        );
                        ConnectionOutcome::RealSessionLocal {
                            connection_result: Box::new(result),
                            framed: Box::new(ironrdp_tokio::TokioFramed::new(client)),
                            codec_policy: policy,
                        }
                    })
                },
            );
            super::connect_through(
                Arc::new(|_| Vec::new()),
                Arc::new(|_| Ok(crate::rdp::peer_identity::SavedIdentity::None)),
                Arc::new(|| panic!("the test brings its own decoders")),
                Arc::new(move || crate::renderer::display_path::Showing {
                    path: Path::Native,
                    adapter,
                }),
                Some(Arc::downgrade(&store)),
                manager.failed_hosts(),
                attempt,
            )
        };
        let (channel, _packets) = packet_capturing_channel(manager);
        let (events, events_rx) = RecordedEvents::new();
        let id = manager
            .create_session_with_transport(
                config,
                None,
                channel,
                SessionEventSink::recorded(Arc::clone(&events)),
                lost == LostConnections::Reconnected,
                Some(Arc::clone(&store)),
                connect,
            )
            .await
            .expect("the session starts");
        let mut hosted = Self {
            id,
            events,
            events_rx,
            store,
            _render: render,
            made,
            hardware_made,
            peers,
            peer: None,
            compressor: Compressor::new(),
        };
        hosted.connected(1).await;
        hosted
    }

    /// Waits until the session's `nth` connection is up, and hosts it.
    async fn connected(&mut self, nth: usize) {
        self.status_until(&format!("connection {nth}"), |events| {
            let statuses = statuses_of(events);
            entered(&statuses, "connected") >= nth
                && statuses.last().is_some_and(|status| status == "connected")
        })
        .await;
        let peer = self
            .peers
            .lock()
            .unwrap()
            .pop_front()
            .expect("the connection's host side");
        self.peer = Some(ironrdp_tokio::TokioFramed::new(peer));
        self.compressor = Compressor::new();
    }

    async fn send(&mut self, frame: Vec<u8>) {
        use ironrdp_tokio::FramedWrite as _;
        self.peer
            .as_mut()
            .expect("a connection")
            .write_all(&frame)
            .await
            .expect("the session reads");
    }

    async fn gfx(&mut self, pdus: &[GfxPdu]) {
        let mut buf = WriteBuf::new();
        for pdu in pdus {
            encode_buf(pdu, &mut buf).expect("GfxPdu encodes");
        }
        let wrapped =
            compress_and_wrap_egfx(buf.filled(), &mut self.compressor, CompressionMode::Auto)
                .expect("zgfx wrap");
        self.send(dvc_frame(&DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(
            DataPdu::new(GFX_DVC_CHANNEL_ID, wrapped),
        ))))
        .await;
    }

    /// The graphics channel opens with the codec of `graphics` confirmed,
    /// and surface 1 (`W` x `H`) is mapped to an output of its size.
    async fn open(&mut self, graphics: GraphicsChoice) {
        self.send(dvc_frame(&DrdynvcServerPdu::Create(CreateRequestPdu::new(
            GFX_DVC_CHANNEL_ID,
            CHANNEL_NAME.to_owned(),
        ))))
        .await;
        let confirmed = match graphics {
            GraphicsChoice::Avc444 => ironrdp_egfx::pdu::CapabilitySet::V10_7 {
                flags: ironrdp_egfx::pdu::CapabilitiesV107Flags::SMALL_CACHE,
            },
            _ => ironrdp_egfx::pdu::CapabilitySet::V8_1 {
                flags: ironrdp_egfx::pdu::CapabilitiesV81Flags::AVC420_ENABLED
                    | ironrdp_egfx::pdu::CapabilitiesV81Flags::SMALL_CACHE,
            },
        };
        self.gfx(&[GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(
            RawCapabilitySet::from(&confirmed),
        ))])
        .await;
        self.gfx(&[
            GfxPdu::ResetGraphics(ResetGraphicsPdu {
                width: u32::from(W),
                height: u32::from(H),
                monitors: Vec::new(),
            }),
            GfxPdu::CreateSurface(CreateSurfacePdu {
                surface_id: 1,
                width: W,
                height: H,
                pixel_format: PixelFormat::XRgb,
            }),
            GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
                surface_id: 1,
                output_origin_x: 0,
                output_origin_y: 0,
            }),
        ])
        .await;
    }

    /// Frame `frame_id` with `commands`, as one graphics message.
    async fn frame(&mut self, frame_id: u32, commands: Vec<GfxPdu>) {
        let mut pdus = vec![GfxPdu::StartFrame(StartFramePdu {
            timestamp: Timestamp {
                milliseconds: 0,
                seconds: 0,
                minutes: 0,
                hours: 0,
            },
            frame_id,
        })];
        pdus.extend(commands);
        pdus.push(GfxPdu::EndFrame(EndFramePdu { frame_id }));
        self.gfx(&pdus).await;
    }

    /// The session's `nth` connection's counters and details (1 is the
    /// first).
    fn policy(&self, nth: usize) -> Arc<CodecErrorPolicy> {
        Arc::clone(&self.made.lock().unwrap()[nth - 1].policy)
    }

    fn connections(&self) -> usize {
        self.made.lock().unwrap().len()
    }

    fn statuses(&self) -> Vec<String> {
        statuses_of(&info_events(&self.id, &self.events))
    }

    /// The latest session info as the frontend got it.
    fn info(&self) -> serde_json::Value {
        info_events(&self.id, &self.events)
            .last()
            .map(|(_, info)| info.clone())
            .expect("an info event")
    }

    /// What the native layer shows of the whole output, read back from the
    /// render side.
    fn shown(&self) -> Vec<RectPixels> {
        self.store
            .read_back(
                &output_region(&[output_rect(0, 0, u32::from(W), u32::from(H))]),
                std::time::Duration::from_secs(10),
            )
            .expect("the render side answers")
    }

    /// Waits until the `nth` connection has counted `frames` H.264 frames.
    async fn frames_counted(&self, nth: usize, frames: u64) {
        let policy = self.policy(nth);
        until(&format!("{frames} frames on connection {nth}"), || {
            let counts = policy.h264_counts();
            [
                PicturePath::NoCopy,
                PicturePath::GpuConversion,
                PicturePath::CpuConversion,
            ]
            .into_iter()
            .map(|path| counts.frames(path))
            .sum::<u64>()
                >= frames
        })
        .await;
    }

    async fn reconnecting(&mut self) {
        self.status_until("a reconnect", |events| {
            statuses_of(events)
                .iter()
                .any(|status| status == "reconnecting")
        })
        .await;
    }

    async fn ended_in_error(&mut self) {
        self.status_until("an error", |events| {
            events
                .last()
                .is_some_and(|(_, info)| status_string(info).starts_with("error:"))
        })
        .await;
    }

    /// Waits, at most ten minutes of the test's paused time, until the
    /// session's info events satisfy `done`: a session that never gets there
    /// fails the test instead of hanging it.
    async fn status_until(
        &mut self,
        what: &str,
        done: impl Fn(&[(tokio::time::Instant, serde_json::Value)]) -> bool,
    ) {
        let (id, events) = (self.id.clone(), Arc::clone(&self.events));
        let reached = tokio::time::timeout(
            std::time::Duration::from_secs(600),
            wait_for(&id, &events, &mut self.events_rx, done),
        )
        .await;
        assert!(
            reached.is_ok(),
            "the session never showed {what}: {:?}",
            statuses_of(&info_events(&id, &events))
        );
    }
}

/// How often the session entered `status`: the info is published again
/// while a status lasts.
fn entered(statuses: &[String], status: &str) -> usize {
    statuses
        .iter()
        .enumerate()
        .filter(|(at, now)| *now == status && (*at == 0 || statuses[at - 1] != status))
        .count()
}

/// Waits until `done` holds, in the test's paused time.
async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    while !done() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// An AVC420 update of the whole of surface 1 carrying `unit`.
fn avc420(unit: &[u8]) -> GfxPdu {
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Avc420,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: full_rect(W, H),
        bitmap_data: ironrdp_egfx::pdu::encode_avc420_bitmap_stream(
            &[Avc420Region::full_frame(W, H, 22)],
            unit,
        ),
    })
}

/// An AVC444 update of the whole of surface 1 with both views.
fn avc444(main: &[u8], auxiliary: &[u8]) -> GfxPdu {
    let view = |unit| ironrdp_egfx::pdu::Avc420BitmapStream {
        rectangles: vec![full_rect(W, H)],
        quant_qual_vals: vec![QuantQuality {
            quantization_parameter: 22,
            progressive: false,
            quality: 100,
        }],
        data: unit,
    };
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Avc444,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: full_rect(W, H),
        bitmap_data: encode_vec(&Avc444BitmapStream {
            encoding: Encoding::LUMA_AND_CHROMA,
            stream1: view(main),
            stream2: Some(view(auxiliary)),
        })
        .expect("encodes"),
    })
}

fn unit(n: u8) -> Vec<u8> {
    vec![0, 0, 0, 1, 0x65, n]
}

/// A config of host `host`, port `port`, for connection `tag`, set to
/// `graphics`.
fn config(tag: &str, host: &str, port: u16, graphics: GraphicsChoice) -> ConnectionConfig {
    let mut config = test_config(tag);
    config.host = host.to_owned();
    config.port = port;
    config.host_profile.graphics = graphics;
    config
}

const HOST: &str = "Desk.Example";

/// The reason the details give for a connection to a host whose hardware
/// decoder failed earlier.
const FAILED_EARLIER: &str = "the hardware decoder failed earlier on this host";

// Task 7.3, done-when: the hardware decoder fails on its third access unit
// (a non-H.264 update of the same message after it). The session marks the
// host, shows nothing more of the failing connection (the native layer keeps
// the picture as last shown), and reconnects once by itself, with automatic
// reconnects after a lost connection off, saying why. The new connection
// gets the software decoder, today's path (conversion on the CPU, the
// Windows default's fallback), and the details give the reason. A failure of
// the software decoder after it is dropped as today: no second reconnect,
// and the session goes on.
#[tokio::test(start_paused = true)]
async fn a_failing_hardware_decoder_reconnects_once_to_the_software_decoder() {
    let manager = SessionManager::new();
    let graphics = GraphicsChoice::Avc420;
    let mut session = Hosted::start(
        &manager,
        config("failing", HOST, 3389, graphics),
        Script {
            graphics,
            hardware: Hardware::StandIn { fail_on: Some(3) },
            software: Software::Ready,
            marks: Marks::Read,
            reach: Reach::Always,
        },
    )
    .await;
    assert_eq!(session.hardware_made.load(Ordering::SeqCst), 1);
    let first = session.policy(1).observation();
    assert_eq!(first.decoder.as_deref(), Some("Test hardware decoder"));
    assert_eq!(first.picture_path, Some(PicturePath::NoCopy));
    assert_eq!(
        first.picture_path_reason.as_deref(),
        Some("the default for AVC420 on this platform")
    );

    session.open(graphics).await;
    session.frame(1, vec![avc420(&unit(1))]).await;
    session.frame(2, vec![avc420(&unit(2))]).await;
    session.frames_counted(1, 2).await;
    assert_eq!(
        session.policy(1).h264_counts().frames(PicturePath::NoCopy),
        2
    );
    let before = session.shown();

    // The third access unit fails; a ClearCodec update follows it in the
    // same message.
    session
        .frame(
            3,
            vec![
                avc420(&unit(3)),
                GfxPdu::WireToSurface1(sub_rect_clearcodec_wire([250, 4, 9], 0, 0, 16, 16)),
            ],
        )
        .await;
    session.reconnecting().await;
    let host = HostKey::new(HOST, 3389);
    assert_eq!(
        manager.failed_hosts().decoder_on(&host),
        HostDecoder::FailedEarlier
    );
    let info = session.info();
    assert_eq!(status_string(&info), "reconnecting");
    assert_eq!(info["reconnectAttempts"], 1);
    assert_eq!(
        info["lastError"],
        format!(
            "The hardware H.264 decoder failed (Test hardware decoder failed: {NO_PICTURE}); \
             reconnecting without it"
        )
    );
    assert_eq!(
        session.shown(),
        before,
        "the picture stays as last shown: nothing of the failing message"
    );

    // One reconnect, to the software decoder, today's path, saying why.
    session.connected(2).await;
    assert_eq!(session.connections(), 2);
    assert_eq!(
        session.hardware_made.load(Ordering::SeqCst),
        1,
        "not tried again"
    );
    let second = session.policy(2).observation();
    assert_eq!(second.decoder.as_deref(), Some("Test software decoder"));
    assert_eq!(second.picture_path, Some(PicturePath::CpuConversion));
    assert_eq!(second.picture_path_reason.as_deref(), Some(FAILED_EARLIER));
    session.open(graphics).await;
    session.frame(1, vec![avc420(&unit(4))]).await;
    session.frames_counted(2, 1).await;
    // The details the frontend gets say so too, once the session published
    // them.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let details = manager
        .get_session_info(&session.id)
        .await
        .expect("the session")
        .graphics;
    assert_eq!(details.decoder.as_deref(), Some("Test software decoder"));
    assert_eq!(details.picture_path_reason.as_deref(), Some(FAILED_EARLIER));
    assert_ne!(
        session.shown(),
        before,
        "the new connection shows its picture"
    );
    assert_eq!(session.info()["lastError"], serde_json::Value::Null);

    // A further failure, now of the software decoder: dropped as today.
    session.frame(2, vec![avc420(&[FAILING, 1])]).await;
    session.frame(3, vec![avc420(&unit(5))]).await;
    session.frames_counted(2, 2).await;
    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    assert_eq!(session.connections(), 2, "no second reconnect");
    let statuses = session.statuses();
    assert_eq!(entered(&statuses, "reconnecting"), 1, "{statuses:?}");
    assert_eq!(entered(&statuses, "connected"), 2, "{statuses:?}");
    assert_eq!(statuses.last().map(String::as_str), Some("connected"));

    // Automatic reconnects after a lost connection stay off: the host
    // hanging up now ends the session, as it would have before.
    drop(session.peer.take());
    session.ended_in_error().await;
    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    assert_eq!(
        session.connections(),
        2,
        "no reconnect after the lost connection"
    );
    assert_eq!(entered(&session.statuses(), "reconnecting"), 1);
}

// Task 7.3 (review of the Windows default, 8 December 2026; requirement
// 5.4): without Cisco's library the hardware decoder is what lets a host set
// to H.264 be offered H.264 at all. After its failure the reconnect is told
// so, offers no H.264 (Automatic, as for any host without a decoder), and
// the details say why neither decoder is there: the failure that turned the
// hardware one off is not lost with the path.
#[tokio::test(start_paused = true)]
async fn without_the_software_decoder_the_reconnect_still_says_why_the_hardware_one_is_off() {
    let manager = SessionManager::new();
    let graphics = GraphicsChoice::Avc420;
    let mut session = Hosted::start(
        &manager,
        config("no-cisco", HOST, 3389, graphics),
        Script {
            graphics,
            hardware: Hardware::StandIn { fail_on: Some(3) },
            software: Software::NotInstalled,
            marks: Marks::Read,
            reach: Reach::Always,
        },
    )
    .await;
    let first = session.policy(1).observation();
    assert_eq!(first.decoder.as_deref(), Some("Test hardware decoder"));
    assert_eq!(first.picture_path, Some(PicturePath::NoCopy));

    session.open(graphics).await;
    session.frame(1, vec![avc420(&unit(1))]).await;
    session.frame(2, vec![avc420(&unit(2))]).await;
    session.frames_counted(1, 2).await;
    session.frame(3, vec![avc420(&unit(3))]).await;
    session.reconnecting().await;
    assert_eq!(
        manager.failed_hosts().decoder_on(&HostKey::new(HOST, 3389)),
        HostDecoder::FailedEarlier
    );
    assert_eq!(
        session.info()["lastError"],
        format!(
            "The hardware H.264 decoder failed (Test hardware decoder failed: {NO_PICTURE}); \
             reconnecting without it"
        )
    );

    // The reconnect: H.264 is not offered, and the details give both reasons.
    session.connected(2).await;
    assert_eq!(
        session.hardware_made.load(Ordering::SeqCst),
        1,
        "not tried again"
    );
    let second = session.policy(2).observation();
    assert_eq!(second.choice, Some(GraphicsChoice::Automatic));
    assert_eq!(second.decoder, None);
    assert_eq!(second.picture_path, None, "no path without H.264");
    let said = format!(
        "{}; {FAILED_EARLIER}",
        crate::rdp::h264::connection::NOT_INSTALLED
    );
    assert_eq!(second.h264_not_offered.as_deref(), Some(said.as_str()));

    // What the frontend is told, once the session published its details.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let details = manager
        .get_session_info(&session.id)
        .await
        .expect("the session")
        .graphics;
    assert_eq!(details.h264_not_offered.as_deref(), Some(said.as_str()));
    assert_eq!(details.choice, Some(GraphicsChoice::Automatic));
    assert_eq!(session.info()["lastError"], serde_json::Value::Null);
}

// Task 7.3: with automatic reconnects on, a session that reconnected after a
// lost connection, and whose hardware decoder fails afterwards, reconnects
// once more, by itself, to the software decoder.
#[tokio::test(start_paused = true)]
async fn after_a_lost_connection_a_failing_hardware_decoder_still_reconnects_once() {
    let manager = SessionManager::new();
    let graphics = GraphicsChoice::Avc420;
    let mut session = Hosted::start_with(
        &manager,
        config("lost", HOST, 3389, graphics),
        Script {
            graphics,
            hardware: Hardware::StandIn { fail_on: Some(2) },
            software: Software::Ready,
            marks: Marks::Read,
            reach: Reach::Always,
        },
        LostConnections::Reconnected,
    )
    .await;
    session.open(graphics).await;
    session.frame(1, vec![avc420(&unit(1))]).await;
    session.frames_counted(1, 1).await;
    drop(session.peer.take());
    session.reconnecting().await;
    session.connected(2).await;
    assert_eq!(
        session.policy(2).observation().decoder.as_deref(),
        Some("Test hardware decoder"),
        "the host was not marked"
    );
    session.open(graphics).await;
    session.frame(1, vec![avc420(&unit(2))]).await;
    session.frame(2, vec![avc420(&unit(3))]).await;
    session.connected(3).await;
    let third = session.policy(3).observation();
    assert_eq!(third.decoder.as_deref(), Some("Test software decoder"));
    assert_eq!(third.picture_path_reason.as_deref(), Some(FAILED_EARLIER));
    assert_eq!(session.hardware_made.load(Ordering::SeqCst), 2);
    assert_eq!(entered(&session.statuses(), "reconnecting"), 2);
}

// Task 7.3: the bound is the session's own. Were a later connection to get
// the hardware decoder again (here the script ignores the marked host), its
// failure would not make the session reconnect a second time: the update is
// dropped, as any decoder's, and the session goes on.
#[tokio::test(start_paused = true)]
async fn a_session_reconnects_for_a_failed_hardware_decoder_only_once() {
    let manager = SessionManager::new();
    let graphics = GraphicsChoice::Avc420;
    let mut session = Hosted::start(
        &manager,
        config("bound", HOST, 3389, graphics),
        Script {
            graphics,
            hardware: Hardware::StandIn { fail_on: Some(2) },
            software: Software::Ready,
            marks: Marks::Ignored,
            reach: Reach::Always,
        },
    )
    .await;
    session.open(graphics).await;
    session.frame(1, vec![avc420(&unit(1))]).await;
    session.frame(2, vec![avc420(&unit(2))]).await;
    session.reconnecting().await;
    session.connected(2).await;
    assert_eq!(session.hardware_made.load(Ordering::SeqCst), 2);
    assert_eq!(
        session.policy(2).observation().decoder.as_deref(),
        Some("Test hardware decoder")
    );
    session.open(graphics).await;
    session.frame(1, vec![avc420(&unit(3))]).await;
    session.frame(2, vec![avc420(&unit(4))]).await;
    session.frame(3, vec![avc420(&unit(5))]).await;
    session.frames_counted(2, 2).await;
    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    assert_eq!(session.connections(), 2, "no second reconnect");
    assert_eq!(
        session.statuses().last().map(String::as_str),
        Some("connected")
    );
    assert_eq!(
        session.policy(2).h264_counts().frames(PicturePath::NoCopy),
        2,
        "the frames before and after the dropped update"
    );
}

// Task 7.3: failures on the very first access unit (AVC420) and, from task
// 4.2, on the auxiliary view of an AVC444 update after its main view
// decoded (the fourth access unit: the second update's second view): one
// reconnect, to the software decoder, with the reason.
#[tokio::test(start_paused = true)]
async fn the_first_access_unit_and_an_auxiliary_view_fail_alike() {
    for (graphics, fail_on, updates) in [
        (GraphicsChoice::Avc420, 1, vec![avc420(&unit(1))]),
        (
            GraphicsChoice::Avc444,
            4,
            vec![avc444(&unit(1), &unit(2)), avc444(&unit(3), &unit(4))],
        ),
    ] {
        let manager = SessionManager::new();
        let mut session = Hosted::start(
            &manager,
            config("views", HOST, 3389, graphics),
            Script {
                graphics,
                hardware: Hardware::StandIn {
                    fail_on: Some(fail_on),
                },
                software: Software::Ready,
                marks: Marks::Read,
                reach: Reach::Always,
            },
        )
        .await;
        session.open(graphics).await;
        for (frame_id, update) in (1..).zip(updates) {
            session.frame(frame_id, vec![update]).await;
        }
        session.reconnecting().await;
        session.connected(2).await;
        let second = session.policy(2).observation();
        assert_eq!(
            second.decoder.as_deref(),
            Some("Test software decoder"),
            "{graphics:?}"
        );
        assert_eq!(second.picture_path, Some(PicturePath::CpuConversion));
        assert_eq!(second.picture_path_reason.as_deref(), Some(FAILED_EARLIER));
        assert_eq!(
            second.choice,
            Some(graphics),
            "the same codec is offered: never one the user did not choose"
        );
    }
}

// Task 7.3, decided here: two sessions to the same host, each with its own
// hardware decoder. When one fails, that session reconnects to the
// software decoder; the other keeps its working decoder (a stream cannot
// change decoders mid-way, and it did not fail) until it fails itself.
// Every new connection to that host, of any session, gets the software
// decoder until the app restarts; a session to another host (another port
// of the same name) is not affected.
#[tokio::test(start_paused = true)]
async fn one_sessions_failure_turns_the_hardware_decoder_off_for_new_connections_to_its_host() {
    let manager = SessionManager::new();
    let graphics = GraphicsChoice::Avc420;
    let script = |fail_on| Script {
        graphics,
        hardware: Hardware::StandIn { fail_on },
        software: Software::Ready,
        marks: Marks::Read,
        reach: Reach::Always,
    };
    let mut failing = Hosted::start(
        &manager,
        config("first", HOST, 3389, graphics),
        script(Some(1)),
    )
    .await;
    let mut working = Hosted::start(
        &manager,
        config("second", "desk.example", 3389, graphics),
        script(None),
    )
    .await;
    working.open(graphics).await;
    working.frame(1, vec![avc420(&unit(1))]).await;
    working.frames_counted(1, 1).await;

    failing.open(graphics).await;
    failing.frame(1, vec![avc420(&unit(1))]).await;
    failing.reconnecting().await;
    failing.connected(2).await;
    assert_eq!(
        failing.policy(2).observation().decoder.as_deref(),
        Some("Test software decoder")
    );

    // The other session goes on with its hardware decoder, without a copy.
    working.frame(2, vec![avc420(&unit(2))]).await;
    working.frames_counted(1, 2).await;
    assert_eq!(
        working.policy(1).h264_counts().frames(PicturePath::NoCopy),
        2
    );
    assert_eq!(working.connections(), 1);
    assert!(
        !working
            .statuses()
            .iter()
            .any(|status| status == "reconnecting")
    );

    // A new session to that host: the software decoder, with the reason.
    let later = Hosted::start(
        &manager,
        config("third", HOST, 3389, graphics),
        script(None),
    )
    .await;
    assert_eq!(later.hardware_made.load(Ordering::SeqCst), 0);
    let observation = later.policy(1).observation();
    assert_eq!(
        observation.decoder.as_deref(),
        Some("Test software decoder")
    );
    assert_eq!(
        observation.picture_path_reason.as_deref(),
        Some(FAILED_EARLIER)
    );

    // Another host: the hardware decoder, no copy.
    let elsewhere = Hosted::start(
        &manager,
        config("fourth", HOST, 3390, graphics),
        script(None),
    )
    .await;
    assert_eq!(elsewhere.hardware_made.load(Ordering::SeqCst), 1);
    assert_eq!(
        elsewhere.policy(1).observation().picture_path,
        Some(PicturePath::NoCopy)
    );
}

// Task 7.3: a reconnect that cannot reach the host follows the reconnect
// loop's own handling (attempts with growing waits, then an error the user
// sees); the host stays marked.
#[tokio::test(start_paused = true)]
async fn a_reconnect_that_cannot_reach_the_host_ends_as_reconnects_do() {
    let manager = SessionManager::new();
    let graphics = GraphicsChoice::Avc420;
    let mut session = Hosted::start(
        &manager,
        config("unreachable", HOST, 3389, graphics),
        Script {
            graphics,
            hardware: Hardware::StandIn { fail_on: Some(1) },
            software: Software::Ready,
            marks: Marks::Read,
            reach: Reach::FirstOnly,
        },
    )
    .await;
    session.open(graphics).await;
    session.frame(1, vec![avc420(&unit(1))]).await;
    session.reconnecting().await;
    session.ended_in_error().await;
    let info = session.info();
    assert_eq!(
        status_string(&info),
        "error:Reconnection failed after 5 attempts: TCP connection failed: no route to host"
    );
    assert_eq!(entered(&session.statuses(), "connected"), 1);
    assert_eq!(session.connections(), 1, "no connection after the first");
    assert_eq!(
        manager.failed_hosts().decoder_on(&HostKey::new(HOST, 3389)),
        HostDecoder::FailedEarlier
    );
}

// Task 7.3 with the system's decoder (Windows), failing honestly: the
// parameter sets of an IDR picture without its slices give no picture,
// which the decoder reports as a failure of the access unit (task 8.2). The
// session reconnects once, to the software decoder, and says why. Skipped
// only where the machine has no hardware decoder (`ONE_ONE_REQUIRE_HW_H264=1`
// fails then).
#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn the_systems_decoder_failing_on_an_access_unit_reconnects_once() {
    use crate::rdp::h264::connection::tests::access_units;
    use crate::rdp::h264::media_foundation::live_decoders;
    use crate::rdp::h264::media_foundation::testing::{SMALL, hardware_decoder_or_skip};

    let Some((adapter, probe)) = hardware_decoder_or_skip() else {
        return;
    };
    drop(probe);
    let manager = SessionManager::new();
    let graphics = GraphicsChoice::Avc420;
    let mut session = Hosted::start(
        &manager,
        config("system", HOST, 3389, graphics),
        Script {
            graphics,
            hardware: Hardware::System(adapter.luid),
            software: Software::Ready,
            marks: Marks::Read,
            reach: Reach::Always,
        },
    )
    .await;
    let first = session.policy(1).observation();
    let name = first.decoder.clone().unwrap_or_default();
    assert!(name.contains("(hardware, "), "the system's decoder: {name}");
    assert_eq!(first.picture_path, Some(PicturePath::NoCopy));
    assert_eq!(live_decoders(), 1);

    session.open(graphics).await;
    let units = access_units(SMALL);
    session.frame(1, vec![avc420(units[0])]).await;
    session.frame(2, vec![avc420(units[1])]).await;
    session.frames_counted(1, 2).await;
    let idr = units[0];
    let slice = (0..idr.len() - 4)
        .find(|&at| idr[at..at + 3] == [0, 0, 1] && idr[at + 3] & 0x1f == 5)
        .expect("an IDR slice");
    session.frame(3, vec![avc420(&idr[..slice])]).await;
    session.reconnecting().await;
    let error = session.info()["lastError"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        error.starts_with(&format!(
            "The hardware H.264 decoder failed ({name} failed: "
        )),
        "{error}"
    );
    assert!(error.contains("no picture for the access unit"), "{error}");

    session.connected(2).await;
    let second = session.policy(2).observation();
    assert_eq!(second.decoder.as_deref(), Some("Test software decoder"));
    assert_eq!(second.picture_path, Some(PicturePath::CpuConversion));
    assert_eq!(second.picture_path_reason.as_deref(), Some(FAILED_EARLIER));
    assert_eq!(session.hardware_made.load(Ordering::SeqCst), 1);
    assert_eq!(live_decoders(), 0, "the failed decoder is gone");
}
