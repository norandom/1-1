// Spec rdp-h264-zero-copy, task 2.3 (requirements 1.5 and 8.1; design
// "GfxTap", Validation and Risk): what the session does with graphics is the
// same whether the upstream client serves the graphics channel and
// `ActiveStage` drains it, or the tap serves it and the session drains it
// (`egfx::GraphicsDrain`).
//
// The same server PDUs go to two connections, each processed as the session
// loop processes them (`desktop_updates::process`). After every PDU,
// everything the loop acts on must be equal: the outputs in order (the
// replies with their bytes, the graphics regions, the window updates with
// their pixels), what the PDU drew, the graphics activity and details the
// handler reported, upstream's drop count, the image, and the plan handed to
// presentation. The actor tests at the end compare what reaches the canvas
// and the native layer's store.

use super::super::real_session_reactivation::bitmap_wire_frames;
use super::*;
use crate::rdp::codec_policy::{CopyDamage, FastPathCodec, GraphicsObservation, H264Counts};
use crate::rdp::egfx::{GraphicsChannel, GraphicsDrain};
use crate::rdp::h264::connection::{GraphicsInForce, ReadyDecoder, graphics_in_force};
use crate::rdp::h264::picture::{PictureConditions, PictureOverride};
use crate::renderer::picture::PicturePath;
use crate::store::connections::GraphicsChoice;
use ironrdp_egfx::pdu::{
    CacheToSurfacePdu, Color, DeleteSurfacePdu, MapSurfaceToWindowPdu, Point, SolidFillPdu,
    SurfaceToCachePdu, SurfaceToSurfacePdu,
};
use ironrdp_graphics::image_processing::PixelFormat as ImageFormat;
use ironrdp_pdu::Action;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageOutput};

/// Pixel bytes: compared in full, shown by length and checksum.
#[derive(PartialEq)]
struct Pixels(Vec<u8>);

impl std::fmt::Debug for Pixels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let checksum = self.0.iter().fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
        });
        write!(f, "{} bytes, FNV-1a {checksum:#010x}", self.0.len())
    }
}

/// What the graphics handler reported for one PDU (`take_graphics_activity`).
#[derive(Debug, PartialEq)]
struct Activity {
    bitmap_delivered: bool,
    copy_damage: &'static str,
    completed_paint: bool,
    output_reset: bool,
}

/// Everything the session loop acts on after one PDU.
#[derive(Debug, PartialEq)]
struct Step {
    /// Each output in order, as the loop matches on it.
    outputs: Vec<String>,
    /// The graphics regions among them, in order.
    regions: Vec<InclusiveRectangle>,
    painted: bool,
    pointer_seen: bool,
    bytes: usize,
    codecs: Vec<FastPathCodec>,
    activity: Activity,
    observation: GraphicsObservation,
    h264: H264Counts,
    dropped: Option<u64>,
    size: (u16, u16),
    image: Pixels,
    /// The plan the loop hands to presentation (`present_image_update`).
    plan: Option<frame_batch::BatchPlan>,
}

impl Step {
    fn window_updates(&self) -> usize {
        self.outputs
            .iter()
            .filter(|output| output.starts_with("WindowSurfaceUpdates"))
            .count()
    }
}

/// One connection as the session loop holds it.
struct Connection {
    stage: ActiveStage,
    drain: GraphicsDrain,
    image: DecodedImage,
    policy: Arc<CodecErrorPolicy>,
    io_channel_id: u16,
    /// The loop's `self.width`/`self.height`.
    size: (u16, u16),
    /// The loop's `delivered_surface`.
    delivered: Option<(u16, u16)>,
}

impl Connection {
    /// A connection whose graphics are `graphics`, served by `processor`, as
    /// `attempt_rdp_connection_with_share` sets it up for a session without
    /// a frame store.
    fn new(graphics: GraphicsInForce, processor: GraphicsProcessor) -> Self {
        Self::with_store(graphics, processor, None)
    }

    /// The connection of a session on the native layer with the frame store
    /// `store`, which the tap sends AVC420 pictures to (task 3.7).
    fn on_store(graphics: GraphicsInForce, store: &Arc<SharedFrame>) -> Self {
        Self::with_store(
            graphics,
            GraphicsProcessor::Tap,
            Some(Arc::downgrade(store)),
        )
    }

    fn with_store(
        graphics: GraphicsInForce,
        processor: GraphicsProcessor,
        store: Option<std::sync::Weak<SharedFrame>>,
    ) -> Self {
        let channel = GraphicsChannel::new(
            processor,
            graphics.codecs,
            graphics.decoder,
            graphics.picture,
            store,
        );
        assert_eq!(
            channel.processor(),
            processor,
            "the processor asked for serves the channel"
        );
        let policy = Arc::new(
            CodecErrorPolicy::for_codecs(graphics.codecs)
                .with_h264(graphics.h264.as_ref())
                .with_picture(channel.picture_in_effect()),
        );
        let mut result = crate::rdp::baseline::synthetic_connection_result(W, H);
        let io_channel_id = result.activation_factory.io_channel_id();
        crate::rdp::egfx::attach_to_stage_channels_with(
            &mut result.static_channels,
            DRDYNVC_CHANNEL_ID,
            &policy,
            channel,
        );
        let mut stage = crate::rdp::client::active_stage_from_connection_result(result);
        let upstream_registered = stage
            .get_svc_processor::<ironrdp_dvc::DrdynvcClient>()
            .expect("drdynvc registered")
            .has_registered_dvc::<ironrdp_egfx::client::GraphicsPipelineClient>();
        assert_eq!(
            upstream_registered,
            processor == GraphicsProcessor::Upstream,
            "the stage finds the upstream client only when it serves the channel"
        );
        Self {
            stage,
            drain: GraphicsDrain::default(),
            image: DecodedImage::new(ImageFormat::RgbA32, W, H),
            policy,
            io_channel_id,
            size: (W, H),
            delivered: None,
        }
    }

    fn process(&mut self, action: Action, frame: &[u8]) -> Step {
        let (outputs, desktop) = desktop_updates::process(
            &mut self.stage,
            &mut self.drain,
            &mut self.image,
            action,
            frame,
            self.io_channel_id,
        )
        .expect("the server PDU processes");
        let activity = self.policy.take_graphics_activity();
        let regions: Vec<_> = outputs
            .iter()
            .filter_map(|output| match output {
                ActiveStageOutput::GraphicsUpdate(region) => Some(region.clone()),
                _ => None,
            })
            .collect();
        // As the loop: a reset or a new size presents the whole surface again.
        let surface = (self.image.width(), self.image.height());
        if activity.output_reset || surface != self.size {
            self.delivered = None;
        }
        self.size = surface;
        let plan = frame_batch::plan_batch(&regions, surface, self.delivered);
        if plan.is_some() {
            self.delivered = Some(surface);
        }
        Step {
            outputs: outputs.iter().map(|output| format!("{output:?}")).collect(),
            regions,
            painted: desktop.painted,
            pointer_seen: desktop.pointer_seen,
            bytes: desktop.bytes,
            codecs: desktop.codecs,
            activity: Activity {
                bitmap_delivered: activity.bitmap_delivered,
                copy_damage: match activity.copy_damage {
                    CopyDamage::None => "none",
                    CopyDamage::WithBlankMap => "with blank map",
                    CopyDamage::Direct => "direct",
                },
                completed_paint: activity.completed_paint,
                output_reset: activity.output_reset,
            },
            observation: self.policy.observation(),
            h264: self.policy.h264_counts(),
            dropped: crate::rdp::egfx::dropped_updates(&mut self.stage),
            size: surface,
            image: Pixels(self.image.data().to_vec()),
            plan,
        }
    }

    /// What the loop writes into the session's frame store after a PDU
    /// whose plan is `plan` (without keeping a previous image): the damage
    /// with the pictures and held region of the same graphics frames, or
    /// the pictures alone (task 3.7).
    fn present(&mut self, store: &SharedFrame, plan: Option<&frame_batch::BatchPlan>) {
        let refused = match plan {
            Some(plan) => {
                let pictures = self.drain.pictures_with_damage(&mut self.stage);
                crate::rdp::session::write_store_section(
                    store,
                    &self.image,
                    Some(plan),
                    None,
                    pictures,
                )
            }
            None => self
                .drain
                .pictures_alone(&mut self.stage)
                .and_then(|pictures| {
                    crate::rdp::session::write_store_section(
                        store,
                        &self.image,
                        None,
                        None,
                        Some(pictures),
                    )
                }),
        };
        if let Some(refused) = refused {
            self.drain
                .pictures_refused(&mut self.stage, refused)
                .expect("the pay-back reaches upstream");
        }
    }
}

/// The same connection twice: served by the upstream client, and by the tap.
struct Pair {
    upstream: Connection,
    tap: Connection,
    /// The server's ZGFX compressor; it compresses where that is smaller.
    compressor: Compressor,
}

impl Pair {
    fn new(graphics: impl Fn() -> GraphicsInForce) -> Self {
        Self {
            upstream: Connection::new(graphics(), GraphicsProcessor::Upstream),
            tap: Connection::new(graphics(), GraphicsProcessor::Tap),
            compressor: Compressor::new(),
        }
    }

    /// Both connections process `frame`; asserts that the session acts the
    /// same on both and returns what it acts on.
    #[track_caller]
    fn send(&mut self, action: Action, frame: &[u8]) -> Step {
        let upstream = self.upstream.process(action, frame);
        let tap = self.tap.process(action, frame);
        assert_eq!(
            upstream, tap,
            "the tap's connection differs from upstream's"
        );
        upstream
    }

    /// One graphics message carrying `pdus`.
    #[track_caller]
    fn gfx(&mut self, pdus: &[GfxPdu]) -> Step {
        let mut buf = WriteBuf::new();
        for pdu in pdus {
            encode_buf(pdu, &mut buf).expect("GfxPdu encodes");
        }
        let wrapped =
            compress_and_wrap_egfx(buf.filled(), &mut self.compressor, CompressionMode::Auto)
                .expect("zgfx wrap");
        let frame = dvc_frame(&DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            GFX_DVC_CHANNEL_ID,
            wrapped,
        ))));
        self.send(Action::X224, &frame)
    }

    /// One graphics frame of `commands` in one message.
    #[track_caller]
    fn frame(&mut self, frame_id: u32, commands: Vec<GfxPdu>) -> Step {
        self.gfx(&framed(frame_id, commands))
    }

    /// The server opens the graphics channel and confirms `confirm`.
    #[track_caller]
    fn open(&mut self, confirm: &ironrdp_egfx::pdu::CapabilitySet) {
        let created = self.send(
            Action::X224,
            &dvc_frame(&DrdynvcServerPdu::Create(CreateRequestPdu::new(
                GFX_DVC_CHANNEL_ID,
                CHANNEL_NAME.to_owned(),
            ))),
        );
        assert!(
            created
                .outputs
                .iter()
                .any(|o| o.starts_with("ResponseFrame")),
            "the channel answers its creation: {:?}",
            created.outputs
        );
        self.gfx(&[GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(
            RawCapabilitySet::from(confirm),
        ))]);
    }

    /// A fast-path bitmap at the origin, as a host without the graphics
    /// pipeline or a server pointer sends it.
    #[track_caller]
    fn fast_path_bitmap(&mut self, width: u16, height: u16) -> Step {
        let rect = crate::rdp::baseline::full_frame_rect(width, height);
        let rows = vec![0xf8; usize::from(width) * usize::from(height) * 2];
        let mut last = None;
        for frame in bitmap_wire_frames(rect, &rows) {
            last = Some(self.send(Action::FastPath, &frame));
        }
        last.expect("one bitmap frame at least")
    }
}

/// StartFrame, `commands`, EndFrame.
fn framed(frame_id: u32, commands: Vec<GfxPdu>) -> Vec<GfxPdu> {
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
    pdus
}

fn reset(width: u16, height: u16) -> GfxPdu {
    GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: u32::from(width),
        height: u32::from(height),
        monitors: Vec::new(),
    })
}

fn create_surface(surface_id: u16, width: u16, height: u16) -> GfxPdu {
    GfxPdu::CreateSurface(CreateSurfacePdu {
        surface_id,
        width,
        height,
        pixel_format: PixelFormat::XRgb,
    })
}

fn map_to_output(surface_id: u16) -> GfxPdu {
    GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
        surface_id,
        output_origin_x: 0,
        output_origin_y: 0,
    })
}

fn rect(left: u16, top: u16, width: u16, height: u16) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

/// A planar (RDP6) update of `rgba` at `destination` on surface 1.
fn planar_wire(rgba: &[u8], destination: ExclusiveRectangle) -> GfxPdu {
    use ironrdp_graphics::rdp6::{BitmapStreamEncoder, RgbChannels};
    let (width, height) = (
        destination.right - destination.left,
        destination.bottom - destination.top,
    );
    let (pixels, _) = rgba.as_chunks::<4>();
    let rgb: Vec<u8> = pixels.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
    let mut encoded = vec![0u8; rgb.len() * 4 + 64];
    let len = BitmapStreamEncoder::new(usize::from(width), usize::from(height))
        .encode_bitmap::<RgbChannels>(&rgb, &mut encoded, true)
        .expect("planar encode");
    encoded.truncate(len);
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Planar,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: destination,
        bitmap_data: encoded,
    })
}

/// An uncompressed update of `rgba` at `destination` on `surface_id`.
fn uncompressed_wire(surface_id: u16, rgba: &[u8], destination: ExclusiveRectangle) -> GfxPdu {
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id,
        codec_id: Codec1Type::Uncompressed,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: destination,
        bitmap_data: clearcodec_bgra(rgba),
    })
}

fn solid_fill(surface_id: u16, rectangles: Vec<ExclusiveRectangle>) -> GfxPdu {
    GfxPdu::SolidFill(SolidFillPdu {
        surface_id,
        fill_pixel: Color {
            b: 30,
            g: 160,
            r: 220,
            xa: 0,
        },
        rectangles,
    })
}

fn without_avc() -> ironrdp_egfx::pdu::CapabilitySet {
    ironrdp_egfx::pdu::CapabilitySet::V10_7 {
        flags: ironrdp_egfx::pdu::CapabilitiesV107Flags::AVC_DISABLED
            | ironrdp_egfx::pdu::CapabilitiesV107Flags::SMALL_CACHE,
    }
}

fn whole(width: u16, height: u16) -> InclusiveRectangle {
    InclusiveRectangle {
        left: 0,
        top: 0,
        right: width - 1,
        bottom: height - 1,
    }
}

// Surface creation and mapping, ClearCodec, planar and uncompressed frames,
// solid fill, surface-to-surface and cache commands, a surface mapped to a
// RemoteApp window, a dropped update, resets to other sizes with and without
// a paint in the same message, fast-path bitmaps after a reset, and a reset
// before the channel closes.
#[test]
fn streams_without_h264_act_the_same_with_and_without_the_tap() {
    let mut pair = Pair::new(|| {
        graphics_in_force(
            GraphicsChoice::Automatic,
            || unreachable!("Automatic asks for no decoder"),
            PictureConditions::canvas(),
        )
    });
    pair.open(&without_avc());
    let setup = pair.gfx(&[reset(W, H), create_surface(1, W, H), map_to_output(1)]);
    assert!(setup.activity.output_reset);

    // The first paint after the reset covers the whole output.
    let base = expected_rgba(W, H);
    let first = pair.frame(
        1,
        vec![GfxPdu::WireToSurface1(clearcodec_wire(&base, W, H))],
    );
    assert_eq!(first.regions, vec![whole(W, H)]);
    assert_eq!(first.image, Pixels(base.clone()));
    assert!(first.plan.as_ref().is_some_and(|plan| plan.full_refresh));
    assert!(
        first.outputs.iter().any(|o| o.starts_with("ResponseFrame")),
        "the frame is acknowledged"
    );

    // Planar and uncompressed in one frame: one union region.
    let second = pair.frame(
        2,
        vec![
            planar_wire(&solid_rgba(16, 16, [9, 130, 240]), rect(8, 8, 16, 16)),
            uncompressed_wire(1, &solid_rgba(8, 8, [240, 9, 130]), rect(40, 40, 8, 8)),
        ],
    );
    assert_eq!(
        second.regions,
        vec![InclusiveRectangle {
            left: 8,
            top: 8,
            right: 47,
            bottom: 47
        }]
    );
    assert!(second.plan.as_ref().is_some_and(|plan| !plan.full_refresh));

    // Solid fill, a copy within the surface, a cache store and a cache use.
    let third = pair.frame(
        3,
        vec![
            solid_fill(1, vec![rect(0, 0, 4, 4), rect(60, 60, 4, 4)]),
            GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
                source_surface_id: 1,
                destination_surface_id: 1,
                source_rectangle: rect(8, 8, 16, 16),
                destination_points: vec![Point { x: 30, y: 2 }],
            }),
            GfxPdu::SurfaceToCache(SurfaceToCachePdu {
                surface_id: 1,
                cache_key: 0x0102_0304_0506_0708,
                cache_slot: 3,
                source_rectangle: rect(40, 40, 8, 8),
            }),
            GfxPdu::CacheToSurface(CacheToSurfacePdu {
                cache_slot: 3,
                surface_id: 1,
                destination_points: vec![Point { x: 2, y: 50 }],
            }),
        ],
    );
    assert!(!third.regions.is_empty(), "the commands change the output");
    assert_ne!(third.image, second.image);

    // A surface mapped to a RemoteApp window: its updates are window updates,
    // not part of the image.
    pair.gfx(&[
        create_surface(2, 32, 32),
        GfxPdu::MapSurfaceToWindow(MapSurfaceToWindowPdu {
            surface_id: 2,
            window_id: 42,
            mapped_width: 32,
            mapped_height: 32,
        }),
    ]);
    let window = pair.frame(
        4,
        vec![uncompressed_wire(
            2,
            &solid_rgba(32, 32, [1, 2, 3]),
            rect(0, 0, 32, 32),
        )],
    );
    assert_eq!(window.window_updates(), 1, "{:?}", window.outputs);
    assert_eq!(window.image, third.image);
    pair.gfx(&[GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 2 })]);

    // An update that does not decode is dropped and counted.
    let bad = pair.frame(
        5,
        vec![GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id: 1,
            codec_id: Codec1Type::ClearCodec,
            pixel_format: PixelFormat::XRgb,
            destination_rectangle: full_rect(W, H),
            bitmap_data: vec![0xAB; 8],
        })],
    );
    assert_eq!(bad.dropped, Some(1));

    // A reset alone: the image takes the new size and nothing is painted yet.
    let resized = pair.gfx(&[reset(96, 80)]);
    assert_eq!(resized.size, (96, 80));
    assert!(resized.activity.output_reset);
    // The next graphics update, here a fast-path bitmap, covers the whole
    // output, and the one after it only itself.
    let widened = pair.fast_path_bitmap(64, 64);
    assert_eq!(widened.regions, vec![whole(96, 80)]);
    assert!(widened.plan.as_ref().is_some_and(|plan| plan.full_refresh));
    let narrow = pair.fast_path_bitmap(64, 64);
    assert_eq!(narrow.regions, vec![whole(64, 64)]);

    // The new surface, then a reset and a paint in one message.
    pair.gfx(&[create_surface(1, 96, 80), map_to_output(1)]);
    pair.frame(
        6,
        vec![GfxPdu::WireToSurface1(sub_rect_clearcodec_wire(
            [7, 7, 7],
            4,
            4,
            8,
            8,
        ))],
    );
    let later = expected_rgba_after_resize(80, 64);
    let mut message = vec![reset(80, 64), create_surface(1, 80, 64), map_to_output(1)];
    message.extend(framed(
        7,
        vec![GfxPdu::WireToSurface1(clearcodec_wire(&later, 80, 64))],
    ));
    let repainted = pair.gfx(&message);
    assert_eq!(repainted.size, (80, 64));
    assert_eq!(repainted.regions, vec![whole(80, 64)]);
    assert_eq!(repainted.image, Pixels(later));
    let partial = pair.frame(
        8,
        vec![GfxPdu::WireToSurface1(sub_rect_clearcodec_wire(
            [200, 100, 50],
            10,
            20,
            16,
            8,
        ))],
    );
    assert_eq!(
        partial.regions,
        vec![InclusiveRectangle {
            left: 10,
            top: 20,
            right: 25,
            bottom: 27
        }]
    );

    // A reset just before the server closes the channel: the next update
    // still covers the whole output.
    pair.gfx(&[reset(W, H)]);
    let closed = pair.send(
        Action::X224,
        &dvc_frame(&DrdynvcServerPdu::Close(ironrdp_dvc::pdu::ClosePdu::new(
            GFX_DVC_CHANNEL_ID,
        ))),
    );
    assert_eq!(closed.dropped, None, "the channel is closed");
    let after_close = pair.fast_path_bitmap(32, 32);
    assert_eq!(after_close.regions, vec![whole(W, H)]);
}

/// An access unit [`StreamDecoder`] fails on: its first byte.
const FAILING: u8 = 0xEE;

/// Stands in for Cisco's decoder in a stream: each picture's samples depend
/// on the access unit and the pictures before it, as a decoder's state does;
/// an access unit starting with [`FAILING`] fails.
struct StreamDecoder {
    pictures: usize,
}

impl ironrdp_egfx::decode::H264Decoder for StreamDecoder {
    fn decode(
        &mut self,
        _data: &[u8],
    ) -> ironrdp_egfx::decode::DecoderResult<ironrdp_egfx::decode::DecodedFrame> {
        Err(ironrdp_egfx::decode::DecoderError::msg("planes only"))
    }

    fn decode_yuv420(
        &mut self,
        data: &[u8],
    ) -> ironrdp_egfx::decode::DecoderResult<ironrdp_egfx::decode::Yuv420Frame> {
        self.pictures += 1;
        if data.first() == Some(&FAILING) {
            return Err(ironrdp_egfx::decode::DecoderError::msg("fake failure"));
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
        ironrdp_egfx::decode::Yuv420Frame::new(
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

/// The graphics of a host set to AVC420 that asked for conversion on the
/// GPU, with `decoder`.
fn avc420_asking_for_the_gpu(
    decoder: impl ironrdp_egfx::decode::H264Decoder + 'static,
) -> GraphicsInForce {
    graphics_in_force(
        GraphicsChoice::Avc420,
        || {
            Ok(ReadyDecoder {
                name: "Test decoder".into(),
                decoder: Box::new(decoder),
            })
        },
        PictureConditions {
            display: crate::renderer::display_path::Path::Native,
            requested: PictureOverride::Convert,
            ..PictureConditions::canvas()
        },
    )
}

/// An AVC420 update of surface 1 carrying `unit`, with `regions`.
fn avc420_wire(regions: &[ironrdp_egfx::pdu::Avc420Region], unit: &[u8]) -> GfxPdu {
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Avc420,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: full_rect(W, H),
        bitmap_data: ironrdp_egfx::pdu::encode_avc420_bitmap_stream(regions, unit),
    })
}

// An AVC420 stream through a connection whose upstream client owns the
// decoder and one whose tap owns it (task 2.4): whole and partial pictures,
// pictures between other codecs that draw over them, a copy and the cache
// reading a picture, a decode failure in the middle of a message, and a
// graphics reset. The images, the presented regions, the details (which name
// AVC420 and the path in effect) and the counters (H.264 frames, dropped
// updates) are the same after every PDU.
#[test]
fn an_avc420_stream_acts_the_same_with_and_without_the_tap() {
    use ironrdp_egfx::pdu::Avc420Region;
    let mut pair = Pair::new(|| avc420_asking_for_the_gpu(StreamDecoder { pictures: 0 }));
    pair.open(&ironrdp_egfx::pdu::CapabilitySet::V8_1 {
        flags: ironrdp_egfx::pdu::CapabilitiesV81Flags::AVC420_ENABLED
            | ironrdp_egfx::pdu::CapabilitiesV81Flags::SMALL_CACHE,
    });
    pair.gfx(&[reset(W, H), create_surface(1, W, H), map_to_output(1)]);
    let unit = |n: u8| vec![0, 0, 0, 1, 0x65, n];

    let first = pair.frame(
        1,
        vec![avc420_wire(&[Avc420Region::full_frame(W, H, 22)], &unit(1))],
    );
    assert_eq!(first.regions, vec![whole(W, H)]);
    assert_eq!(first.dropped, Some(0));
    assert_eq!(first.observation.codecs, ["avc420"]);
    assert_eq!(
        first.observation.picture_path,
        Some(PicturePath::CpuConversion)
    );
    assert_eq!(
        first.observation.picture_path_reason.as_deref(),
        Some("the session has no frame store on the native layer")
    );
    assert_eq!(first.h264.frames(PicturePath::CpuConversion), 1);
    assert_eq!(first.h264.frames(PicturePath::GpuConversion), 0);
    assert!(first.activity.bitmap_delivered);

    let second = pair.frame(
        2,
        vec![
            GfxPdu::WireToSurface1(sub_rect_clearcodec_wire([5, 6, 7], 0, 0, 16, 16)),
            avc420_wire(
                &[
                    Avc420Region::new(8, 8, 40, 30, 22, 100),
                    Avc420Region::new(40, 40, 80, 80, 22, 100),
                ],
                &unit(2),
            ),
            uncompressed_wire(1, &solid_rgba(8, 8, [240, 9, 130]), rect(36, 36, 8, 8)),
            GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
                source_surface_id: 1,
                destination_surface_id: 1,
                source_rectangle: rect(8, 8, 16, 16),
                destination_points: vec![Point { x: 44, y: 2 }],
            }),
            GfxPdu::SurfaceToCache(SurfaceToCachePdu {
                surface_id: 1,
                cache_key: 0x1111_2222_3333_4444,
                cache_slot: 4,
                source_rectangle: rect(40, 40, 16, 16),
            }),
            GfxPdu::CacheToSurface(CacheToSurfacePdu {
                cache_slot: 4,
                surface_id: 1,
                destination_points: vec![Point { x: 0, y: 46 }],
            }),
        ],
    );
    assert_ne!(second.image, first.image);
    assert_eq!(second.h264.frames(PicturePath::CpuConversion), 2);
    assert_eq!(second.observation.codecs, ["avc420", "clearcodec"]);

    // A failing picture between two good ones, in one message: dropped and
    // counted; the frame goes on.
    let failing = pair.frame(
        3,
        vec![
            avc420_wire(&[Avc420Region::new(0, 0, 32, 32, 22, 100)], &unit(3)),
            avc420_wire(&[Avc420Region::full_frame(W, H, 22)], &[FAILING, 0, 0, 1]),
            avc420_wire(&[], &unit(4)),
        ],
    );
    assert_eq!(failing.dropped, Some(1));
    assert_eq!(failing.h264.frames(PicturePath::CpuConversion), 3);

    // A graphics reset between pictures, then pictures again.
    let mut message = vec![reset(W, H), create_surface(1, W, H), map_to_output(1)];
    message.extend(framed(4, vec![avc420_wire(&[], &unit(5))]));
    let after_reset = pair.gfx(&message);
    assert_eq!(after_reset.regions, vec![whole(W, H)]);
    let last = pair.frame(
        5,
        vec![avc420_wire(&[Avc420Region::full_frame(W, H, 22)], &unit(6))],
    );
    assert_eq!(last.h264.frames(PicturePath::CpuConversion), 5);
    assert_eq!(last.dropped, Some(1));
}

/// The graphics of a host set to AVC444 that asked for conversion on the
/// GPU, with `decoder`.
fn avc444_asking_for_the_gpu(
    decoder: impl ironrdp_egfx::decode::H264Decoder + 'static,
) -> GraphicsInForce {
    graphics_in_force(
        GraphicsChoice::Avc444,
        || {
            Ok(ReadyDecoder {
                name: "Test decoder".into(),
                decoder: Box::new(decoder),
            })
        },
        PictureConditions {
            display: crate::renderer::display_path::Path::Native,
            requested: PictureOverride::Convert,
            ..PictureConditions::canvas()
        },
    )
}

/// The views of an AVC444 update: the rectangles and the access unit of
/// each sub-stream present.
enum Views<'a> {
    Both {
        main: (&'a [ExclusiveRectangle], &'a [u8]),
        auxiliary: (&'a [ExclusiveRectangle], &'a [u8]),
    },
    Luma(&'a [ExclusiveRectangle], &'a [u8]),
    Chroma(&'a [ExclusiveRectangle], &'a [u8]),
}

/// An AVC444 update (`codec`, AVC444 or AVC444v2) of surface 1 with `views`.
fn avc444_wire(codec: Codec1Type, views: Views<'_>) -> GfxPdu {
    use ironrdp_egfx::pdu::{Avc420BitmapStream, Avc444BitmapStream, Encoding, QuantQuality};
    fn stream<'a>((rectangles, data): (&[ExclusiveRectangle], &'a [u8])) -> Avc420BitmapStream<'a> {
        Avc420BitmapStream {
            rectangles: rectangles.to_vec(),
            quant_qual_vals: rectangles
                .iter()
                .map(|_| QuantQuality {
                    quantization_parameter: 22,
                    progressive: false,
                    quality: 100,
                })
                .collect(),
            data,
        }
    }
    let bitmap = match views {
        Views::Both { main, auxiliary } => Avc444BitmapStream {
            encoding: Encoding::LUMA_AND_CHROMA,
            stream1: stream(main),
            stream2: Some(stream(auxiliary)),
        },
        Views::Luma(rectangles, data) => Avc444BitmapStream {
            encoding: Encoding::LUMA,
            stream1: stream((rectangles, data)),
            stream2: None,
        },
        Views::Chroma(rectangles, data) => Avc444BitmapStream {
            encoding: Encoding::CHROMA,
            stream1: stream((rectangles, data)),
            stream2: None,
        },
    };
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: codec,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: full_rect(W, H),
        bitmap_data: encode_vec(&bitmap).unwrap(),
    })
}

// An AVC444 stream through a connection whose upstream client owns the
// decoder and one whose tap owns it (task 2.5): combined, luma-only and
// chroma-only updates of both codecs, building on each other, between other
// codecs, read by a copy and the cache, a view that fails in the middle of a
// message, and a graphics reset. The images, the presented regions, the
// details (which name AVC444 and the path in effect) and the counters (H.264
// frames, dropped updates) are the same after every PDU.
#[test]
fn an_avc444_stream_acts_the_same_with_and_without_the_tap() {
    let mut pair = Pair::new(|| avc444_asking_for_the_gpu(StreamDecoder { pictures: 0 }));
    pair.open(&ironrdp_egfx::pdu::CapabilitySet::V10_7 {
        flags: ironrdp_egfx::pdu::CapabilitiesV107Flags::SMALL_CACHE,
    });
    pair.gfx(&[reset(W, H), create_surface(1, W, H), map_to_output(1)]);
    let unit = |n: u8| vec![0, 0, 0, 1, 0x65, n];
    let all = [full_rect(W, H)];

    let first = pair.frame(
        1,
        vec![avc444_wire(
            Codec1Type::Avc444,
            Views::Both {
                main: (&all, &unit(1)),
                auxiliary: (&all, &unit(2)),
            },
        )],
    );
    assert_eq!(first.regions, vec![whole(W, H)]);
    assert_eq!(first.dropped, Some(0));
    assert_eq!(first.observation.codecs, ["avc444"]);
    assert_eq!(
        first.observation.picture_path,
        Some(PicturePath::CpuConversion)
    );
    // The pair has no frame store: AVC444 takes the GPU like AVC420 since
    // task 4.2, so the reason is the store's absence.
    assert_eq!(
        first.observation.picture_path_reason.as_deref(),
        Some("the session has no frame store on the native layer")
    );
    assert_eq!(first.h264.frames(PicturePath::CpuConversion), 1);
    assert!(first.activity.bitmap_delivered);

    // Partial views of both codecs between other codecs, one graphics frame.
    let partial = [rect(8, 8, 32, 22), rect(40, 40, 24, 24)];
    let second = pair.frame(
        2,
        vec![
            GfxPdu::WireToSurface1(sub_rect_clearcodec_wire([5, 6, 7], 0, 0, 16, 16)),
            avc444_wire(Codec1Type::Avc444, Views::Luma(&partial, &unit(3))),
            uncompressed_wire(1, &solid_rgba(8, 8, [240, 9, 130]), rect(36, 36, 8, 8)),
            avc444_wire(
                Codec1Type::Avc444v2,
                Views::Chroma(&[rect(0, 20, 64, 20)], &unit(4)),
            ),
            GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
                source_surface_id: 1,
                destination_surface_id: 1,
                source_rectangle: rect(8, 8, 16, 16),
                destination_points: vec![Point { x: 44, y: 2 }],
            }),
            GfxPdu::SurfaceToCache(SurfaceToCachePdu {
                surface_id: 1,
                cache_key: 0x1111_2222_3333_4444,
                cache_slot: 4,
                source_rectangle: rect(40, 40, 16, 16),
            }),
            GfxPdu::CacheToSurface(CacheToSurfacePdu {
                cache_slot: 4,
                surface_id: 1,
                destination_points: vec![Point { x: 0, y: 46 }],
            }),
        ],
    );
    assert_ne!(second.image, first.image);
    assert_eq!(
        second.h264.frames(PicturePath::CpuConversion),
        2,
        "one per graphics frame"
    );
    assert_eq!(
        second.observation.codecs,
        ["avc444", "clearcodec", "avc444v2"]
    );

    // A failing main view between two good updates, in one message: dropped
    // and counted; the frame goes on.
    let failing = pair.frame(
        3,
        vec![
            avc444_wire(Codec1Type::Avc444, Views::Chroma(&all, &unit(5))),
            avc444_wire(
                Codec1Type::Avc444,
                Views::Both {
                    main: (&all, &[FAILING, 0, 0, 1]),
                    auxiliary: (&all, &unit(6)),
                },
            ),
            avc444_wire(Codec1Type::Avc444, Views::Luma(&all, &unit(7))),
        ],
    );
    assert_eq!(failing.dropped, Some(1));
    assert_eq!(failing.h264.frames(PicturePath::CpuConversion), 3);

    // A graphics reset between updates: the next chroma-only update starts
    // from a black picture.
    let mut message = vec![reset(W, H), create_surface(1, W, H), map_to_output(1)];
    message.extend(framed(
        4,
        vec![avc444_wire(
            Codec1Type::Avc444v2,
            Views::Chroma(&all, &unit(8)),
        )],
    ));
    let after_reset = pair.gfx(&message);
    assert_eq!(after_reset.regions, vec![whole(W, H)]);
    let last = pair.frame(
        5,
        vec![avc444_wire(Codec1Type::Avc444, Views::Luma(&all, &unit(9)))],
    );
    assert_eq!(last.h264.frames(PicturePath::CpuConversion), 5);
    assert_eq!(last.dropped, Some(1));
}

// H.264 the connection did not offer stays a terminal error with the same
// text through the tap: with AVC420 in force an AVC444 update is decoded and
// painted by both connections, as upstream decodes it with a decoder that
// has planes, and refused as not offered.
#[test]
fn avc444_while_avc420_is_in_force_ends_the_session_with_the_same_error_through_the_tap() {
    let mut pair = Pair::new(|| avc420_asking_for_the_gpu(StreamDecoder { pictures: 0 }));
    pair.open(&ironrdp_egfx::pdu::CapabilitySet::V8_1 {
        flags: ironrdp_egfx::pdu::CapabilitiesV81Flags::AVC420_ENABLED
            | ironrdp_egfx::pdu::CapabilitiesV81Flags::SMALL_CACHE,
    });
    pair.gfx(&[reset(W, H), create_surface(1, W, H), map_to_output(1)]);
    let all = [full_rect(W, H)];
    let refused = pair.frame(
        1,
        vec![avc444_wire(
            Codec1Type::Avc444,
            Views::Luma(&all, &[0, 0, 0, 1, 0x65, 1]),
        )],
    );
    assert_eq!(refused.dropped, Some(0), "refused, not dropped");
    let error = pair
        .upstream
        .policy
        .terminal_error()
        .expect("AVC444 is refused");
    assert!(error.contains("avc444"), "{error}");
    assert_eq!(pair.tap.policy.terminal_error(), Some(error));
}

/// What a session whose graphics channel `processor` serves shows of
/// `frames`: every canvas packet, or the native store's last picture (its
/// width and height as little-endian `u32`, then its pixels).
async fn shown(frames: Vec<Vec<u8>>, native: bool, processor: GraphicsProcessor) -> Vec<Vec<u8>> {
    let manager = SessionManager::new();
    let session = create_egfx_session_on(
        &manager,
        "tap-differential",
        frames,
        SharedFrame::new(u32::from(W), u32::from(H)),
        true,
        native,
        automatic(),
        processor,
    )
    .await;
    if native {
        wait_for_store(&session, 1).await;
    } else {
        wait_for_packets(&session, |n| n >= 1).await;
    }
    // The script is paced at a millisecond per PDU; let all of it arrive.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let shown = if native {
        let snapshot = session.shared_frame.publish().expect("a picture");
        let mut picture = vec![];
        picture.extend(snapshot.width.to_le_bytes());
        picture.extend(snapshot.height.to_le_bytes());
        picture.extend(snapshot.data.iter());
        vec![picture]
    } else {
        session.packets.lock().unwrap().clone()
    };
    disconnect_and_wait(&session).await;
    shown
}

// The canvas gets the same packets, and the native layer the same picture,
// whichever processor serves the graphics channel: a full frame, two partial
// frames, then a reset to another size and a frame at that size.
#[tokio::test(start_paused = true)]
async fn the_canvas_and_the_native_layer_show_the_same_with_and_without_the_tap() {
    let mut frames = egfx_server_frames(&expected_rgba(W, H));
    let mut compressor = Compressor::new();
    frames.extend(egfx_frame_frames(
        2,
        sub_rect_clearcodec_wire([9, 130, 240], 16, 16, 32, 32),
        &mut compressor,
    ));
    frames.extend(egfx_frame_frames(
        3,
        sub_rect_clearcodec_wire([240, 9, 130], 44, 6, 16, 16),
        &mut compressor,
    ));
    for pdu in [reset(96, 64), create_surface(1, 96, 64), map_to_output(1)] {
        frames.push(gfx_data(&pdu, &mut compressor));
    }
    frames.extend(egfx_frame_frames(
        4,
        clearcodec_wire(&expected_rgba_after_resize(96, 64), 96, 64),
        &mut compressor,
    ));
    for native in [false, true] {
        let upstream = shown(frames.clone(), native, GraphicsProcessor::Upstream).await;
        let tap = shown(frames.clone(), native, GraphicsProcessor::Tap).await;
        let last = upstream.last().expect("something is shown");
        let width = if native {
            u32::from_le_bytes([last[0], last[1], last[2], last[3]])
        } else {
            u32::from(u16::from_le_bytes([last[1], last[2]]))
        };
        assert_eq!(width, 96, "the script reached the reset (native: {native})");
        assert_eq!(
            upstream
                .iter()
                .map(|p| Pixels(p.clone()))
                .collect::<Vec<_>>(),
            tap.iter().map(|p| Pixels(p.clone())).collect::<Vec<_>>(),
            "native: {native}"
        );
    }
}

// The production rule end to end (task 3.7): a host asking for conversion
// on the GPU, on a session with a frame store on the native layer, is served
// by the tap, which sends its AVC420 pictures to the store; what the session
// shows (the render side's picture) is the decoded picture, and the details
// name conversion on the GPU. Without a store (the canvas) the same host
// converts on the CPU, and the details say why.
#[tokio::test(start_paused = true)]
async fn a_host_asking_for_the_gpu_on_the_native_layer_is_converted_on_the_gpu() {
    use crate::renderer::session_picture::model::ModelServer;
    let graphics = || {
        graphics_in_force(
            GraphicsChoice::Avc420,
            || {
                Ok(ReadyDecoder {
                    name: "Cisco OpenH264 2.7.0".into(),
                    decoder: Box::new(FixtureDecoder),
                })
            },
            PictureConditions {
                display: crate::renderer::display_path::Path::Native,
                requested: PictureOverride::Convert,
                ..PictureConditions::canvas()
            },
        )
    };
    let processor = GraphicsProcessor::for_picture(graphics().picture);
    assert_eq!(processor, GraphicsProcessor::Tap);
    let wire = WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Avc420,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: full_rect(W, H),
        bitmap_data: ironrdp_egfx::pdu::encode_avc420_bitmap_stream(
            &[ironrdp_egfx::pdu::Avc420Region::full_frame(W, H, 22)],
            &[0, 0, 0, 1, 0x65],
        ),
    };

    let manager = SessionManager::new();
    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let render = ModelServer::start(&store);
    let native = create_egfx_session_on(
        &manager,
        "tap-avc420",
        egfx_server_frames_drawing(wire.clone()),
        Arc::clone(&store),
        true,
        true,
        graphics(),
        processor,
    )
    .await;
    // The reset's section, then the frame's damage with its picture.
    wait_for_store(&native, 2).await;
    let details = graphics_with_codecs(&manager, &native).await;
    assert_eq!(details.codecs, ["avc420"]);
    assert_eq!(details.decoder.as_deref(), Some("Cisco OpenH264 2.7.0"));
    assert_eq!(details.picture_path, Some(PicturePath::GpuConversion));
    assert_eq!(
        details.picture_path_reason.as_deref(),
        Some("chosen with ONE_ONE_H264_PICTURE")
    );
    disconnect_and_wait(&native).await;
    let shown = render.stop().expect("the model takes AVC420");
    let picture = shown.picture().expect("the session's GPU picture");
    assert_eq!(
        picture.rgba(),
        fixture_rgba(),
        "the decoded picture is shown"
    );
    assert_ne!(
        store.take_full().data,
        fixture_rgba(),
        "not converted on the CPU into the store's image"
    );

    let canvas = create_egfx_session_on(
        &manager,
        "tap-avc420-canvas",
        egfx_server_frames_drawing(wire),
        SharedFrame::new(u32::from(W), u32::from(H)),
        true,
        false,
        graphics(),
        processor,
    )
    .await;
    wait_for_packets(&canvas, |n| n >= 1).await;
    let packets = canvas.packets.lock().unwrap().clone();
    assert_eq!(parse_packet(&packets[0]).pixels, fixture_rgba());
    let details = graphics_with_codecs(&manager, &canvas).await;
    assert_eq!(details.picture_path, Some(PicturePath::CpuConversion));
    assert_eq!(
        details.picture_path_reason.as_deref(),
        Some("the session has no frame store on the native layer")
    );
    disconnect_and_wait(&canvas).await;
}

/// The render side of a session's store for the synchronous GPU test: the
/// CPU model, taking on every ring of the store's wake on a thread of its
/// own and answering read-backs, and checking after every take that it
/// shows `expected`, the image upstream alone shows for what the store was
/// given so far.
struct CheckedModel {
    state: Arc<StdMutex<Checked>>,
    wake: Arc<crate::renderer::native_layer::Wake>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Checked {
    session: crate::renderer::session_picture::model::ModelSession,
    expected: Vec<u8>,
    takes: usize,
    /// The takes that showed something else.
    mismatches: Vec<usize>,
}

impl Checked {
    fn take(&mut self, store: &SharedFrame) {
        self.session.take(store).expect("the model takes AVC420");
        self.takes += 1;
        let shown = match self.session.picture() {
            Some(picture) => picture.rgba().to_vec(),
            None => store.take_full().data,
        };
        if shown != self.expected {
            self.mismatches.push(self.takes);
        }
    }
}

impl CheckedModel {
    fn start(store: &Arc<SharedFrame>, expected: Vec<u8>) -> Self {
        let wake = Arc::new(crate::renderer::native_layer::Wake::default());
        store.set_wake(Arc::clone(&wake));
        let state = Arc::new(StdMutex::new(Checked {
            session: Default::default(),
            expected,
            takes: 0,
            mismatches: Vec::new(),
        }));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread = {
            let (store, wake, stop, state) = (
                Arc::clone(store),
                Arc::clone(&wake),
                Arc::clone(&stop),
                Arc::clone(&state),
            );
            std::thread::spawn(move || {
                let mut seen = 0;
                while !stop.load(Ordering::Acquire) {
                    state.lock().unwrap().take(&store);
                    seen = wake.wait(seen, std::time::Duration::from_millis(20));
                }
            })
        };
        Self {
            state,
            wake,
            stop,
            thread: Some(thread),
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.notify();
        if let Some(thread) = self.thread.take() {
            thread.join().expect("the model's thread does not panic");
        }
    }
}

impl Drop for CheckedModel {
    fn drop(&mut self) {
        if self.thread.is_some() && !std::thread::panicking() {
            self.stop();
        }
    }
}

/// A connection whose upstream client serves the graphics channel and one of
/// a session on the native layer whose tap sends AVC420 pictures to its
/// frame store, rendered by [`CheckedModel`].
struct GpuPair {
    upstream: Connection,
    gpu: Connection,
    store: Arc<SharedFrame>,
    model: CheckedModel,
    compressor: Compressor,
}

impl GpuPair {
    fn new(graphics: impl Fn() -> GraphicsInForce) -> Self {
        let store = SharedFrame::new(u32::from(W), u32::from(H));
        let upstream = Connection::new(graphics(), GraphicsProcessor::Upstream);
        let model = CheckedModel::start(&store, store.take_full().data);
        Self {
            upstream,
            gpu: Connection::on_store(graphics(), &store),
            store,
            model,
            compressor: Compressor::new(),
        }
    }

    /// Both connections process `frame`; the native session writes its
    /// store as the loop does, and the render side, taking now and whenever
    /// it is woken, shows upstream's image. The replies are the same.
    #[track_caller]
    fn send(&mut self, action: Action, frame: &[u8]) -> (Step, Step) {
        let upstream = self.upstream.process(action, frame);
        let gpu = self.gpu.process(action, frame);
        let replies = |step: &Step| -> Vec<String> {
            step.outputs
                .iter()
                .filter(|output| output.starts_with("ResponseFrame"))
                .cloned()
                .collect()
        };
        assert_eq!(replies(&upstream), replies(&gpu));
        assert_eq!(upstream.dropped, gpu.dropped);
        // No take between the section and the image it must show.
        let mut checked = self.model.state.lock().unwrap();
        self.gpu.present(&self.store, gpu.plan.as_ref());
        checked.expected = upstream.image.0.clone();
        checked.take(&self.store);
        assert_eq!(
            checked.mismatches,
            Vec::<usize>::new(),
            "the session shows upstream's image after every take"
        );
        drop(checked);
        (upstream, gpu)
    }

    #[track_caller]
    fn gfx(&mut self, pdus: &[GfxPdu]) -> (Step, Step) {
        let mut buf = WriteBuf::new();
        for pdu in pdus {
            encode_buf(pdu, &mut buf).expect("GfxPdu encodes");
        }
        let wrapped =
            compress_and_wrap_egfx(buf.filled(), &mut self.compressor, CompressionMode::Auto)
                .expect("zgfx wrap");
        let frame = dvc_frame(&DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            GFX_DVC_CHANNEL_ID,
            wrapped,
        ))));
        self.send(Action::X224, &frame)
    }

    #[track_caller]
    fn frame(&mut self, frame_id: u32, commands: Vec<GfxPdu>) -> (Step, Step) {
        self.gfx(&framed(frame_id, commands))
    }

    #[track_caller]
    fn open(&mut self, confirm: &ironrdp_egfx::pdu::CapabilitySet) {
        self.send(
            Action::X224,
            &dvc_frame(&DrdynvcServerPdu::Create(CreateRequestPdu::new(
                GFX_DVC_CHANNEL_ID,
                CHANNEL_NAME.to_owned(),
            ))),
        );
        self.gfx(&[GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(
            RawCapabilitySet::from(confirm),
        ))]);
    }
}

// Task 3.7 at the session: on the native layer with `convert`, AVC420
// pictures go to the GPU. After every PDU, and at every take of the render
// side in between, the session shows upstream alone's image: the store got
// each graphics frame's damage, pictures and held region in one section.
// The details name conversion on the GPU; the summary counts the frames
// under the path they took and the read-backs; after a reader paid the
// pixels back, the session's own image is upstream's.
#[test]
fn an_avc420_stream_on_the_native_layer_is_shown_from_the_gpu_as_upstream_shows_it() {
    use ironrdp_egfx::pdu::Avc420Region;
    let mut pair = GpuPair::new(|| avc420_asking_for_the_gpu(StreamDecoder { pictures: 0 }));
    assert_eq!(
        pair.gpu.policy.observation().picture_path,
        Some(PicturePath::GpuConversion)
    );
    assert_eq!(
        pair.upstream.policy.observation().picture_path,
        Some(PicturePath::CpuConversion)
    );
    pair.open(&ironrdp_egfx::pdu::CapabilitySet::V8_1 {
        flags: ironrdp_egfx::pdu::CapabilitiesV81Flags::AVC420_ENABLED
            | ironrdp_egfx::pdu::CapabilitiesV81Flags::SMALL_CACHE,
    });
    pair.gfx(&[reset(W, H), create_surface(1, W, H), map_to_output(1)]);
    let unit = |n: u8| vec![0, 0, 0, 1, 0x65, n];

    let (upstream, gpu) = pair.frame(
        1,
        vec![avc420_wire(&[Avc420Region::full_frame(W, H, 22)], &unit(1))],
    );
    assert_eq!(upstream.regions, vec![whole(W, H)]);
    assert_eq!(gpu.observation.codecs, ["avc420"]);
    assert_eq!(gpu.h264.frames(PicturePath::GpuConversion), 1);
    assert_eq!(gpu.h264.frames(PicturePath::CpuConversion), 0);
    assert!(gpu.activity.bitmap_delivered, "a decoded picture");
    assert!(gpu.activity.completed_paint, "the desktop painted");

    // Other codecs over and beside the pictures, one frame.
    pair.frame(
        2,
        vec![
            GfxPdu::WireToSurface1(sub_rect_clearcodec_wire([5, 6, 7], 0, 0, 16, 16)),
            avc420_wire(
                &[
                    Avc420Region::new(8, 8, 40, 30, 22, 100),
                    Avc420Region::new(40, 40, 64, 64, 22, 100),
                ],
                &unit(2),
            ),
            uncompressed_wire(1, &solid_rgba(8, 8, [240, 9, 130]), rect(36, 36, 8, 8)),
        ],
    );
    // A frame with pictures only: no damage, a section of its own.
    let (_, gpu) = pair.frame(
        3,
        vec![avc420_wire(
            &[Avc420Region::new(0, 0, 32, 32, 22, 100)],
            &unit(3),
        )],
    );
    assert_eq!(gpu.plan, None, "nothing upstream composited");
    assert_eq!(gpu.h264.frames(PicturePath::GpuConversion), 3);

    // A reader of pictures the store has: read back, counted, and the
    // session's own image is upstream's once the frame ends.
    let (upstream, gpu) = pair.frame(
        4,
        vec![GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
            source_surface_id: 1,
            destination_surface_id: 1,
            source_rectangle: rect(8, 8, 16, 16),
            destination_points: vec![Point { x: 44, y: 2 }],
        })],
    );
    assert_eq!(gpu.h264.read_backs(), 1);
    assert_eq!(gpu.image, upstream.image, "every held pixel was paid back");

    // A picture read by the cache in its own frame: converted on the CPU for
    // the pay-back, nothing read back.
    let (_, gpu) = pair.frame(
        5,
        vec![
            avc420_wire(&[Avc420Region::full_frame(W, H, 22)], &unit(4)),
            GfxPdu::SurfaceToCache(SurfaceToCachePdu {
                surface_id: 1,
                cache_key: 0x1111_2222_3333_4444,
                cache_slot: 4,
                source_rectangle: rect(40, 40, 16, 16),
            }),
            GfxPdu::CacheToSurface(CacheToSurfacePdu {
                cache_slot: 4,
                surface_id: 1,
                destination_points: vec![Point { x: 0, y: 46 }],
            }),
        ],
    );
    assert_eq!(gpu.h264.read_backs(), 1);
    assert_eq!(gpu.h264.frames(PicturePath::GpuConversion), 4);

    // A frame with a picture that does not decode, and a reset.
    pair.frame(
        6,
        vec![
            avc420_wire(&[Avc420Region::full_frame(W, H, 22)], &[FAILING, 0, 0, 1]),
            avc420_wire(&[Avc420Region::new(16, 16, 48, 48, 22, 100)], &unit(5)),
        ],
    );
    let mut message = vec![reset(W, H), create_surface(1, W, H), map_to_output(1)];
    message.extend(framed(7, vec![avc420_wire(&[], &unit(6))]));
    pair.gfx(&message);
    let (_, gpu) = pair.frame(
        8,
        vec![avc420_wire(&[Avc420Region::full_frame(W, H, 22)], &unit(7))],
    );
    assert_eq!(gpu.dropped, Some(1));
    assert_eq!(gpu.h264.frames(PicturePath::GpuConversion), 7);
    assert_eq!(gpu.h264.frames(PicturePath::CpuConversion), 0);
    assert_eq!(
        gpu.observation.picture_path,
        Some(PicturePath::GpuConversion),
        "still on the GPU"
    );

    pair.model.stop();
    let checked = pair.model.state.lock().unwrap();
    assert!(checked.takes >= 10, "{} takes", checked.takes);
    assert_eq!(checked.mismatches, Vec::<usize>::new());
}

// Task 4.2 at the session: a host set to AVC444 asking for the GPU on the
// native layer. Both views of every update go to the GPU together, the
// session shows upstream alone's image after every PDU and at every take of
// the render side, the details name AVC444 and conversion on the GPU, and
// the summary counts the frames under that path; a frame with an update the
// GPU declines (too many rectangles) counts under the CPU, and the next
// one under the GPU again, the 4:4:4 picture handed over both ways.
#[test]
fn an_avc444_stream_on_the_native_layer_is_shown_from_the_gpu_as_upstream_shows_it() {
    let mut pair = GpuPair::new(|| avc444_asking_for_the_gpu(StreamDecoder { pictures: 0 }));
    assert_eq!(
        pair.gpu.policy.observation().picture_path,
        Some(PicturePath::GpuConversion)
    );
    assert_eq!(
        pair.gpu.policy.observation().picture_path_reason.as_deref(),
        Some("chosen with ONE_ONE_H264_PICTURE")
    );
    pair.open(&ironrdp_egfx::pdu::CapabilitySet::V10_7 {
        flags: ironrdp_egfx::pdu::CapabilitiesV107Flags::SMALL_CACHE,
    });
    pair.gfx(&[reset(W, H), create_surface(1, W, H), map_to_output(1)]);
    let unit = |n: u8| vec![0, 0, 0, 1, 0x65, n];
    let all = [full_rect(W, H)];

    let (upstream, gpu) = pair.frame(
        1,
        vec![avc444_wire(
            Codec1Type::Avc444v2,
            Views::Both {
                main: (&all, &unit(1)),
                auxiliary: (&all, &unit(2)),
            },
        )],
    );
    assert_eq!(upstream.regions, vec![whole(W, H)]);
    assert_eq!(gpu.observation.codecs, ["avc444v2"]);
    assert_eq!(gpu.h264.frames(PicturePath::GpuConversion), 1);
    assert_eq!(gpu.h264.frames(PicturePath::CpuConversion), 0);
    assert!(gpu.activity.bitmap_delivered, "a decoded picture");

    let partial = [rect(8, 8, 32, 22), rect(40, 40, 24, 24)];
    pair.frame(
        2,
        vec![
            GfxPdu::WireToSurface1(sub_rect_clearcodec_wire([5, 6, 7], 0, 0, 16, 16)),
            avc444_wire(Codec1Type::Avc444v2, Views::Luma(&partial, &unit(3))),
            uncompressed_wire(1, &solid_rgba(8, 8, [240, 9, 130]), rect(36, 36, 8, 8)),
            avc444_wire(
                Codec1Type::Avc444v2,
                Views::Chroma(&[rect(0, 20, 64, 20)], &unit(4)),
            ),
        ],
    );
    // A reader of what the store has: read back.
    let (upstream, gpu) = pair.frame(
        3,
        vec![GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
            source_surface_id: 1,
            destination_surface_id: 1,
            source_rectangle: rect(8, 8, 16, 16),
            destination_points: vec![Point { x: 44, y: 2 }],
        })],
    );
    assert_eq!(gpu.h264.read_backs(), 1);
    assert_eq!(gpu.image, upstream.image, "every held pixel was paid back");
    assert_eq!(gpu.h264.frames(PicturePath::GpuConversion), 2);

    // An update the GPU declines: the 4:4:4 picture comes back (one more
    // read-back), the frame counts under the CPU with its reason (task 4.2
    // fix round), and the details name it; the next goes back.
    let count = u16::try_from(crate::rdp::egfx::MAX_PICTURE_RECTS + 1).expect("small");
    let many: Vec<ExclusiveRectangle> = (0..count)
        .map(|i| {
            let (x, y) = ((i % 8) * 8, (i / 8 % 8) * 8);
            rect(x, y, 5, 3)
        })
        .collect();
    let (_, gpu) = pair.frame(
        4,
        vec![avc444_wire(
            Codec1Type::Avc444v2,
            Views::Both {
                main: (&many, &unit(5)),
                auxiliary: (&many, &unit(6)),
            },
        )],
    );
    assert_eq!(gpu.h264.read_backs(), 2, "the 4:4:4 picture read back");
    assert_eq!(gpu.h264.frames(PicturePath::CpuConversion), 1);
    assert_eq!(
        gpu.h264.cpu_reasons(),
        [("too many region rectangles", 1)],
        "the frame counts with its reason"
    );
    assert_eq!(
        gpu.observation.picture_path_reason.as_deref(),
        Some("chosen with ONE_ONE_H264_PICTURE; some on the CPU: too many region rectangles")
    );
    let (_, gpu) = pair.frame(
        5,
        vec![avc444_wire(
            Codec1Type::Avc444v2,
            Views::Both {
                main: (&partial, &unit(7)),
                auxiliary: (&all, &unit(8)),
            },
        )],
    );
    assert_eq!(gpu.h264.frames(PicturePath::GpuConversion), 3);
    assert_eq!(
        gpu.observation.picture_path,
        Some(PicturePath::GpuConversion),
        "still on the GPU"
    );

    pair.model.stop();
    let checked = pair.model.state.lock().unwrap();
    assert!(checked.takes >= 6, "{} takes", checked.takes);
    assert_eq!(checked.mismatches, Vec::<usize>::new());
}

/// An access unit of a picture [`StreamDecoder`] decodes.
fn unit(n: u8) -> Vec<u8> {
    vec![0, 0, 0, 1, 0x65, n]
}

// Spec rdp-h264-zero-copy, task 8.3, Windows, the highest level short of a
// host: a session on the native layer whose host is set to AVC420, started
// with `ONE_ONE_H264_PICTURE=nocopy`, on a machine with a hardware H.264
// decoder. The connection's search makes the system's decoder on the
// layer's adapter (`graphics_in_force`, as the connection does), the tap
// owns it and sends its surfaces to the session's frame store, and the
// render thread's passes, on a device of that adapter, import them. After
// every frame the details say "no copy" and name the hardware decoder, no
// import failed, the frames count under no copy, and the session's picture,
// read back from the GPU, is what the decoder's planes convert to on the
// CPU (upstream's conversion). Skipped only where the machine has no
// hardware decoder (`ONE_ONE_REQUIRE_HW_H264=1` fails then).
#[cfg(windows)]
#[test]
fn a_hardware_decoders_pictures_go_without_a_copy_and_the_details_say_so() {
    use crate::rdp::h264::connection::tests::access_units;
    use crate::rdp::h264::connection::{H264Details, NotOffered};
    use crate::rdp::h264::media_foundation::testing::{TINY, TINY_SIZE, hardware_decoder_or_skip};
    use crate::rdp::h264::picture::{FrameStore, PictureDecoder};
    use crate::renderer::display_path::{Path, RenderAdapter};
    use crate::renderer::gpu::stand_in::{GpuImports, GpuServer};
    use crate::renderer::picture::Picture;
    use crate::renderer::session_picture::model::upstream_rgba;
    use crate::renderer::session_picture::testing::{
        assert_read_back, gpu_on, output_rect, output_region,
    };
    use ironrdp_egfx::pdu::Avc420Region;

    let Some((adapter, mut reference)) = hardware_decoder_or_skip() else {
        return;
    };
    let name = reference.name().to_owned();
    reference.use_planes();
    let graphics = graphics_in_force(
        GraphicsChoice::Avc420,
        || Err(NotOffered::NotInstalled),
        PictureConditions {
            display: Path::Native,
            requested: PictureOverride::NoCopy,
            adapter: RenderAdapter::Luid(adapter.luid),
            store: FrameStore::Present,
            ..PictureConditions::canvas()
        },
    );
    assert_eq!(
        graphics.h264,
        Some(H264Details::Decoder(name.clone())),
        "the search made the hardware decoder"
    );
    // The store at the size the host resets the output to: the tap sends a
    // picture to it only when the two agree.
    let store = SharedFrame::new(TINY_SIZE.width, TINY_SIZE.height);
    let (device, queue) = gpu_on(adapter.luid);
    let render = GpuServer::on_device(&store, GpuImports::AsThePlatform, device, queue);
    let mut connection = Connection::on_store(graphics, &store);
    let observation = connection.policy.observation();
    assert_eq!(observation.picture_path, Some(PicturePath::NoCopy));
    assert_eq!(observation.decoder.as_deref(), Some(name.as_str()));

    let mut compressor = Compressor::new();
    let mut send = |connection: &mut Connection, pdus: &[GfxPdu]| -> Step {
        let mut buf = WriteBuf::new();
        for pdu in pdus {
            encode_buf(pdu, &mut buf).expect("GfxPdu encodes");
        }
        let wrapped = compress_and_wrap_egfx(buf.filled(), &mut compressor, CompressionMode::Auto)
            .expect("zgfx wrap");
        let frame = dvc_frame(&DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            GFX_DVC_CHANNEL_ID,
            wrapped,
        ))));
        let step = connection.process(Action::X224, &frame);
        connection.present(&store, step.plan.as_ref());
        step
    };
    connection.process(
        Action::X224,
        &dvc_frame(&DrdynvcServerPdu::Create(CreateRequestPdu::new(
            GFX_DVC_CHANNEL_ID,
            CHANNEL_NAME.to_owned(),
        ))),
    );
    send(
        &mut connection,
        &[GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(
            RawCapabilitySet::from(&ironrdp_egfx::pdu::CapabilitySet::V8_1 {
                flags: ironrdp_egfx::pdu::CapabilitiesV81Flags::AVC420_ENABLED
                    | ironrdp_egfx::pdu::CapabilitiesV81Flags::SMALL_CACHE,
            }),
        ))],
    );
    let (width, height) = (
        u16::try_from(TINY_SIZE.width).expect("16 bits"),
        u16::try_from(TINY_SIZE.height).expect("16 bits"),
    );
    send(
        &mut connection,
        &[
            reset(width, height),
            create_surface(1, width, height),
            map_to_output(1),
        ],
    );

    let whole = [output_rect(0, 0, TINY_SIZE.width, TINY_SIZE.height)];
    let units = access_units(TINY);
    for (index, access_unit) in units.iter().enumerate() {
        let frame_id = u32::try_from(index).expect("a few frames") + 1;
        let wire = GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id: 1,
            codec_id: Codec1Type::Avc420,
            pixel_format: PixelFormat::XRgb,
            destination_rectangle: rect(0, 0, width, height),
            bitmap_data: ironrdp_egfx::pdu::encode_avc420_bitmap_stream(
                &[Avc420Region::full_frame(width, height, 22)],
                access_unit,
            ),
        });
        let step = send(&mut connection, &framed(frame_id, vec![wire]));
        let step_name = format!("frame {frame_id}");
        assert_eq!(
            step.observation.picture_path,
            Some(PicturePath::NoCopy),
            "{step_name}"
        );
        assert_eq!(
            step.observation.decoder.as_deref(),
            Some(name.as_str()),
            "{step_name}"
        );
        assert_eq!(
            step.h264.frames(PicturePath::NoCopy),
            u64::from(frame_id),
            "{step_name}"
        );
        let Picture::Planes(planes) = reference.decode(access_unit).expect("a picture") else {
            panic!("{step_name}: the reference hands over planes");
        };
        let expected = upstream_rgba(&planes).expect("upstream converts the planes");
        let shown = store
            .read_back(&output_region(&whole), std::time::Duration::from_secs(10))
            .unwrap_or_else(|error| panic!("{step_name}: read back: {error}"));
        assert_read_back(
            &shown,
            &whole,
            (TINY_SIZE.width, TINY_SIZE.height),
            &expected,
            &step_name,
        );
        assert_eq!(store.import_failure(), None, "{step_name}: imported");
    }
    let observation = connection.policy.observation();
    assert_eq!(observation.picture_path, Some(PicturePath::NoCopy));
    assert_eq!(
        observation.picture_path_reason.as_deref(),
        Some("chosen with ONE_ONE_H264_PICTURE")
    );
    assert_eq!(connection.policy.h264_counts().read_backs(), 0);
    drop(render);
}

/// Upstream's H.264 decoder of planes made of a picture decoder that hands
/// over planes (the hardware decoder after `use_planes`), for a reference
/// connection that upstream alone serves (task 4.2).
#[cfg(windows)]
struct PlanesAsH264(Box<dyn crate::rdp::h264::picture::PictureDecoder>);

#[cfg(windows)]
impl ironrdp_egfx::decode::H264Decoder for PlanesAsH264 {
    fn decode(
        &mut self,
        _data: &[u8],
    ) -> ironrdp_egfx::decode::DecoderResult<ironrdp_egfx::decode::DecodedFrame> {
        Err(ironrdp_egfx::decode::DecoderError::msg("planes only"))
    }

    fn decode_yuv420(
        &mut self,
        data: &[u8],
    ) -> ironrdp_egfx::decode::DecoderResult<ironrdp_egfx::decode::Yuv420Frame> {
        match self.0.decode(data)? {
            crate::renderer::picture::Picture::Planes(frame) => {
                crate::renderer::session_picture::model::upstream_view(&frame)
                    .map_err(|error| ironrdp_egfx::decode::DecoderError::msg(error.to_string()))
            }
            crate::renderer::picture::Picture::Surface(_) => Err(
                ironrdp_egfx::decode::DecoderError::msg("a surface, planes expected"),
            ),
        }
    }

    fn supports_yuv420(&self) -> bool {
        true
    }

    fn reset(&mut self) {
        self.0.reset();
    }
}

/// Spec rdp-h264-zero-copy, task 4.2, Windows, the highest level short of a
/// host, as `a_hardware_decoders_pictures_go_without_a_copy_and_the_details_say_so`
/// for AVC420: a session on the native layer whose host is set to AVC444,
/// started with `ONE_ONE_H264_PICTURE=nocopy`, on a machine with a hardware
/// H.264 decoder, gets `stream` (AVC444 or AVC444v2, both views, luma only
/// and chroma only, made with Cisco's encoder). The connection's search
/// makes the system's decoder on the layer's adapter and advertises AVC444,
/// the user's choice; the tap owns the decoder, which decodes both views of
/// every update, and sends both surfaces of an update to the session's frame
/// store; the render thread's passes import them and apply them to the
/// surface's 4:4:4 picture. After every frame the details say "no copy" and
/// name the hardware decoder, no import failed, the frames count under no
/// copy, and the session's picture, read back from the GPU, is byte for byte
/// what upstream alone paints with the same decoder's planes (which equal
/// Cisco's, `media_foundation::avc444_tests`). Skipped only where the
/// machine has no hardware decoder (`ONE_ONE_REQUIRE_HW_H264=1` fails then).
#[cfg(windows)]
fn a_hardware_decoders_avc444_session_shows_upstreams_picture(
    stream: &crate::rdp::h264::media_foundation::avc444_streams::Stream,
    name: &str,
    host: HostLayout,
) {
    use crate::rdp::codec_policy::CodecPolicy;
    use crate::rdp::h264::connection::{H264Details, NotOffered, ReadyDecoder};
    use crate::rdp::h264::media_foundation::testing::hardware_decoder_or_skip;
    use crate::rdp::h264::picture::{FrameStore, PictureDecoder};
    use crate::renderer::display_path::{Path, RenderAdapter};
    use crate::renderer::gpu::stand_in::{GpuImports, GpuServer};
    use crate::renderer::session_picture::testing::{
        assert_read_back, gpu_on, output_rect, output_region,
    };

    let Some((adapter, mut reference_decoder)) = hardware_decoder_or_skip() else {
        return;
    };
    let hardware = reference_decoder.name().to_owned();
    reference_decoder.use_planes();
    let graphics = graphics_in_force(
        GraphicsChoice::Avc444,
        || Err(NotOffered::NotInstalled),
        PictureConditions {
            display: Path::Native,
            requested: PictureOverride::NoCopy,
            adapter: RenderAdapter::Luid(adapter.luid),
            store: FrameStore::Present,
            ..PictureConditions::canvas()
        },
    );
    assert_eq!(
        graphics.h264,
        Some(H264Details::Decoder(hardware.clone())),
        "{name}: the search made the hardware decoder"
    );
    assert_eq!(
        graphics.codecs,
        CodecPolicy::new(GraphicsChoice::Avc444),
        "{name}: AVC444 advertised, the user's choice"
    );
    let reference_graphics = graphics_in_force(
        GraphicsChoice::Avc444,
        || {
            Ok(ReadyDecoder {
                name: "reference".into(),
                decoder: Box::new(PlanesAsH264(Box::new(reference_decoder))),
            })
        },
        PictureConditions::canvas(),
    );
    let (width, height) = stream.surface;
    let name = &format!("{name}, {host:?}");
    let (store_width, store_height) = host.store.unwrap_or(stream.surface);
    let store = SharedFrame::new(u32::from(store_width), u32::from(store_height));
    let (device, queue) = gpu_on(adapter.luid);
    let render = GpuServer::on_device(&store, GpuImports::AsThePlatform, device, queue);
    let mut connection = Connection::on_store(graphics, &store);
    let mut reference = Connection::new(reference_graphics, GraphicsProcessor::Upstream);
    let observation = connection.policy.observation();
    assert_eq!(
        observation.picture_path,
        Some(PicturePath::NoCopy),
        "{name}"
    );
    assert_eq!(observation.decoder.as_deref(), Some(hardware.as_str()));

    let (mut compressor, mut reference_compressor) = (Compressor::new(), Compressor::new());
    // The frames of one graphics message: a large one (an IDR picture of a
    // large surface) goes in pieces, `DataFirst` then `Data`, as a host
    // sends it, each piece in a frame of its own, within the 16 KiB an MCS
    // length takes without fragments.
    let message = |compressor: &mut Compressor, pdus: &[GfxPdu]| -> Vec<Vec<u8>> {
        const PIECE: usize = 15 * 1024;
        let mut buf = WriteBuf::new();
        for pdu in pdus {
            encode_buf(pdu, &mut buf).expect("GfxPdu encodes");
        }
        let wrapped = compress_and_wrap_egfx(buf.filled(), compressor, CompressionMode::Auto)
            .expect("zgfx wrap");
        if wrapped.len() <= PIECE {
            return vec![dvc_frame(&DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(
                DataPdu::new(GFX_DVC_CHANNEL_ID, wrapped),
            )))];
        }
        let total = u32::try_from(wrapped.len()).expect("a message within 4 GiB");
        wrapped
            .chunks(PIECE)
            .enumerate()
            .map(|(index, piece)| {
                let data = match index {
                    0 => DrdynvcDataPdu::DataFirst(ironrdp_dvc::pdu::DataFirstPdu::new(
                        GFX_DVC_CHANNEL_ID,
                        total,
                        piece.to_vec(),
                    )),
                    _ => DrdynvcDataPdu::Data(DataPdu::new(GFX_DVC_CHANNEL_ID, piece.to_vec())),
                };
                dvc_frame(&DrdynvcServerPdu::Data(data))
            })
            .collect()
    };
    let mut send = |connection: &mut Connection, reference: &mut Connection, pdus: &[GfxPdu]| {
        let frames = message(&mut compressor, pdus);
        let mut steps = frames
            .iter()
            .map(|frame| {
                let step = connection.process(Action::X224, frame);
                connection.present(&store, step.plan.as_ref());
                step
            })
            .collect::<Vec<_>>();
        let reference_frames = message(&mut reference_compressor, pdus);
        let mut reference_steps = reference_frames
            .iter()
            .map(|frame| reference.process(Action::X224, frame))
            .collect::<Vec<_>>();
        (
            steps.pop().expect("a frame"),
            reference_steps.pop().expect("a frame"),
        )
    };
    let create = dvc_frame(&DrdynvcServerPdu::Create(CreateRequestPdu::new(
        GFX_DVC_CHANNEL_ID,
        CHANNEL_NAME.to_owned(),
    )));
    connection.process(Action::X224, &create);
    reference.process(Action::X224, &create);
    send(
        &mut connection,
        &mut reference,
        &[GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(
            RawCapabilitySet::from(&ironrdp_egfx::pdu::CapabilitySet::V10_7 {
                flags: ironrdp_egfx::pdu::CapabilitiesV107Flags::SMALL_CACHE,
            }),
        ))],
    );
    let mapping = if host.scaled_map {
        GfxPdu::MapSurfaceToScaledOutput(ironrdp_egfx::pdu::MapSurfaceToScaledOutputPdu {
            surface_id: host.surface_id,
            output_origin_x: 0,
            output_origin_y: 0,
            target_width: u32::from(width),
            target_height: u32::from(height),
        })
    } else {
        map_to_output(host.surface_id)
    };
    send(
        &mut connection,
        &mut reference,
        &[
            reset(width, height),
            create_surface(host.surface_id, width, height),
            mapping,
        ],
    );

    let whole = [output_rect(0, 0, u32::from(width), u32::from(height))];
    for (index, update) in stream.updates.iter().enumerate() {
        let frame_id = u32::try_from(index).expect("a few frames") + 1;
        // The same access units; the region rectangles cut into tiles as
        // the host's layout says, which paint the same pixels.
        let mut update = update.clone();
        if let Some(side) = host.tile {
            for view in update.main.iter_mut().chain(update.auxiliary.iter_mut()) {
                view.rects = view.rects.iter().flat_map(|r| tiles_of(r, side)).collect();
            }
        }
        let wire = GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id: host.surface_id,
            codec_id: stream.codec,
            pixel_format: PixelFormat::XRgb,
            destination_rectangle: rect(0, 0, width, height),
            bitmap_data: update.bitmap(),
        });
        let (step, reference_step) = send(
            &mut connection,
            &mut reference,
            &framed(frame_id, vec![wire]),
        );
        let step_name = format!("{name}, frame {frame_id}");
        assert_eq!(
            step.observation.picture_path,
            Some(PicturePath::NoCopy),
            "{step_name}"
        );
        assert_eq!(
            step.observation.decoder.as_deref(),
            Some(hardware.as_str()),
            "{step_name}"
        );
        assert_eq!(
            step.h264.frames(PicturePath::NoCopy),
            u64::from(frame_id),
            "{step_name}: every frame without a copy"
        );
        assert_eq!(step.dropped, Some(0), "{step_name}");
        assert_eq!(reference_step.dropped, Some(0), "{step_name}");
        let shown = store
            .read_back(&output_region(&whole), std::time::Duration::from_secs(10))
            .unwrap_or_else(|error| panic!("{step_name}: read back: {error}"));
        assert_read_back(
            &shown,
            &whole,
            (u32::from(width), u32::from(height)),
            &reference_step.image.0,
            &step_name,
        );
        assert_eq!(store.import_failure(), None, "{step_name}: imported");
    }
    let observation = connection.policy.observation();
    assert_eq!(observation.picture_path, Some(PicturePath::NoCopy));
    assert_eq!(
        observation.picture_path_reason.as_deref(),
        Some("chosen with ONE_ONE_H264_PICTURE")
    );
    assert_eq!(
        observation.codecs,
        [match stream.codec {
            Codec1Type::Avc444 => "avc444",
            _ => "avc444v2",
        }]
    );
    // Every frame was read back by the test, none by the tap.
    assert_eq!(connection.policy.h264_counts().read_backs(), 0);
    drop(render);
}

/// How the host lays its surface out for
/// [`a_hardware_decoders_avc444_session_shows_upstreams_picture`].
#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
struct HostLayout {
    surface_id: u16,
    /// `MapSurfaceToScaledOutput` at the surface's own size, else
    /// `MapSurfaceToOutput`.
    scaled_map: bool,
    /// Each view's region rectangles cut into tiles of this side.
    tile: Option<u16>,
    /// The store's size before the first picture (a window's), else the
    /// surface's.
    store: Option<(u16, u16)>,
}

/// The layout the fixtures were recorded with.
#[cfg(windows)]
const AS_RECORDED: HostLayout = HostLayout {
    surface_id: 1,
    scaled_map: false,
    tile: None,
    store: None,
};

/// A layout as a Windows host's is guessed to be (task 4.2 fix round,
/// `tap::gpu_declines_streams`): surface 0, mapped scaled to its own size,
/// a rectangle per 16x16 tile, and a store of the window's size until the
/// first picture.
#[cfg(windows)]
const WINDOWS_LIKE: HostLayout = HostLayout {
    surface_id: 0,
    scaled_map: true,
    tile: Some(16),
    store: Some((64, 48)),
};

/// `rect` cut into `side` x `side` tiles, the edge ones clipped to it.
#[cfg(windows)]
fn tiles_of(rect: &ExclusiveRectangle, side: u16) -> Vec<ExclusiveRectangle> {
    (rect.top..rect.bottom)
        .step_by(usize::from(side))
        .flat_map(|top| {
            (rect.left..rect.right)
                .step_by(usize::from(side))
                .map(move |left| ExclusiveRectangle {
                    left,
                    top,
                    right: left.saturating_add(side).min(rect.right),
                    bottom: top.saturating_add(side).min(rect.bottom),
                })
        })
        .collect()
}

// The two fixtures: AVC444 at 70x50 (views of the padded size) and AVC444v2
// at 74x42 (views cropped to the surface); each as recorded and laid out as
// a Windows host's is guessed to be (task 4.2 fix round), whose first
// picture comes before the store has the output's size.
#[cfg(windows)]
#[test]
fn a_hardware_decoders_avc444_pictures_go_without_a_copy_and_the_details_say_so() {
    use crate::rdp::h264::media_foundation::avc444_streams::{
        AVC444_70X50, AVC444V2_74X42, Stream,
    };
    for host in [AS_RECORDED, WINDOWS_LIKE] {
        a_hardware_decoders_avc444_session_shows_upstreams_picture(
            &Stream::parse(AVC444_70X50),
            "avc444-70x50",
            host,
        );
        a_hardware_decoders_avc444_session_shows_upstreams_picture(
            &Stream::parse(AVC444V2_74X42),
            "avc444v2-74x42",
            host,
        );
    }
}

// The larger streams in `ONE_ONE_AVC444_STREAMS`: the user's session size
// (3150x1305, AVC444v2) and 1920x1080 with views of 1080 and 1088 rows.
#[cfg(windows)]
#[test]
#[ignore = "needs ONE_ONE_AVC444_STREAMS, the larger streams of the scratch tool"]
fn a_hardware_decoders_avc444_pictures_of_the_larger_streams_show_upstreams_picture() {
    use crate::rdp::h264::media_foundation::avc444_streams::{STREAMS_ENV, Stream};
    let dir = std::env::var_os(STREAMS_ENV).expect("ONE_ONE_AVC444_STREAMS names the streams");
    let mut tested = 0;
    for entry in std::fs::read_dir(dir).expect("a directory") {
        let path = entry.expect("an entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("a444") {
            continue;
        }
        let stream = Stream::parse(&std::fs::read(&path).expect("readable"));
        for host in [
            AS_RECORDED,
            HostLayout {
                tile: Some(64),
                ..WINDOWS_LIKE
            },
        ] {
            a_hardware_decoders_avc444_session_shows_upstreams_picture(
                &stream,
                &path.display().to_string(),
                host,
            );
        }
        tested += 1;
    }
    assert!(tested > 0, "streams found");
}

/// A session on the native layer whose host is set to AVC420 and asks for
/// conversion on the GPU, run by the session loop over an in-memory
/// connection (task 3.8): the test is the host, sending graphics messages
/// and reading what the client writes. Everything the host sends also goes
/// to `reference`, a connection the upstream client serves alone: the
/// reference stream's image.
struct HostedSession {
    manager: SessionManager,
    id: String,
    peer: ironrdp_tokio::TokioFramed<tokio::io::DuplexStream>,
    store: Arc<SharedFrame>,
    policy: Arc<CodecErrorPolicy>,
    connects: Arc<AtomicUsize>,
    packets: CapturedPackets,
    reference: Connection,
    compressor: Compressor,
}

impl HostedSession {
    async fn start(tag: &str) -> Self {
        Self::start_with(tag, |channel| channel).await
    }

    /// [`Self::start`], with the graphics channel `channel` makes of the
    /// one the connection would have.
    async fn start_with(
        tag: &str,
        channel: impl FnOnce(GraphicsChannel) -> GraphicsChannel,
    ) -> Self {
        let manager = SessionManager::new();
        let store = SharedFrame::new(u32::from(W), u32::from(H));
        let graphics = avc420_asking_for_the_gpu(StreamDecoder { pictures: 0 });
        let channel = channel(GraphicsChannel::new(
            GraphicsProcessor::Tap,
            graphics.codecs,
            graphics.decoder,
            graphics.picture,
            Some(Arc::downgrade(&store)),
        ));
        let policy = Arc::new(
            CodecErrorPolicy::for_codecs(graphics.codecs)
                .with_h264(graphics.h264.as_ref())
                .with_picture(channel.picture_in_effect()),
        );
        let (client, peer) = tokio::io::duplex(EGFX_DUPLEX_CAPACITY);
        let connects = Arc::new(AtomicUsize::new(0));
        let once = StdMutex::new(Some((client, channel, Arc::clone(&policy))));
        let calls = Arc::clone(&connects);
        let connect: ConnectFn = Arc::new(move |_, _, _, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            let scripted = once.lock().unwrap().take();
            Box::pin(async move {
                let Some((client, channel, policy)) = scripted else {
                    return ConnectionOutcome::Failed("the hosted session connects once".into());
                };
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
        });
        let (channel, packets) = packet_capturing_channel(&manager);
        let (events, mut events_rx) = RecordedEvents::new();
        let id = manager
            .create_session_with_transport(
                test_config(tag),
                None,
                channel,
                SessionEventSink::recorded(Arc::clone(&events)),
                true,
                Some(Arc::clone(&store)),
                connect,
            )
            .await
            .expect("the session starts");
        wait_for(&id, &events, &mut events_rx, |events| {
            events
                .last()
                .is_some_and(|(_, v)| status_string(v) == "connected")
        })
        .await;
        Self {
            manager,
            id,
            peer: ironrdp_tokio::TokioFramed::new(peer),
            store,
            policy,
            connects,
            packets,
            reference: Connection::new(
                avc420_asking_for_the_gpu(StreamDecoder { pictures: 0 }),
                GraphicsProcessor::Upstream,
            ),
            compressor: Compressor::new(),
        }
    }

    /// The host sends `frame`; the reference connection gets it too.
    async fn send(&mut self, frame: Vec<u8>) {
        use ironrdp_tokio::FramedWrite as _;
        self.reference.process(Action::X224, &frame);
        self.peer
            .write_all(&frame)
            .await
            .expect("the session reads");
    }

    /// The host sends `pdus` as one graphics message.
    async fn gfx(&mut self, pdus: &[GfxPdu]) {
        let mut buf = WriteBuf::new();
        for pdu in pdus {
            encode_buf(pdu, &mut buf).expect("GfxPdu encodes");
        }
        let wrapped =
            compress_and_wrap_egfx(buf.filled(), &mut self.compressor, CompressionMode::Auto)
                .expect("zgfx wrap");
        let frame = dvc_frame(&DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            GFX_DVC_CHANNEL_ID,
            wrapped,
        ))));
        self.send(frame).await;
    }

    async fn frame(&mut self, frame_id: u32, commands: Vec<GfxPdu>) {
        self.gfx(&framed(frame_id, commands)).await;
    }

    /// The graphics channel opens with AVC420 confirmed, and surface 1 (`W`
    /// x `H`) is mapped to an output of its size.
    async fn open(&mut self) {
        self.send(dvc_frame(&DrdynvcServerPdu::Create(CreateRequestPdu::new(
            GFX_DVC_CHANNEL_ID,
            CHANNEL_NAME.to_owned(),
        ))))
        .await;
        self.gfx(&[GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(
            RawCapabilitySet::from(&ironrdp_egfx::pdu::CapabilitySet::V8_1 {
                flags: ironrdp_egfx::pdu::CapabilitiesV81Flags::AVC420_ENABLED
                    | ironrdp_egfx::pdu::CapabilitiesV81Flags::SMALL_CACHE,
            }),
        ))])
        .await;
        self.gfx(&[reset(W, H), create_surface(1, W, H), map_to_output(1)])
            .await;
    }

    /// What the client wrote since the last call, once it wrote nothing for
    /// a while: by then the session handled everything the host sent.
    async fn written(&mut self) -> Vec<Vec<u8>> {
        let mut written = Vec::new();
        while let Ok(Ok((_, frame))) =
            tokio::time::timeout(std::time::Duration::from_millis(200), self.peer.read_pdu()).await
        {
            written.push(frame.to_vec());
        }
        written
    }

    /// The requests to draw the picture again among `written`: the resume
    /// path's Suppress Output allowing the whole desktop.
    fn repaint_requests(written: &[Vec<u8>]) -> usize {
        let stage = crate::rdp::client::active_stage_from_connection_result(
            crate::rdp::baseline::synthetic_connection_result(W, H),
        );
        let allow = encode_action(&stage, DisplayAction::Allow, W, H).expect("encodes");
        written.iter().filter(|frame| **frame == allow).count()
    }

    /// The session's details once `done` holds for them.
    async fn details_when(
        &self,
        what: &str,
        done: impl Fn(&GraphicsObservation) -> bool,
    ) -> GraphicsObservation {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
        loop {
            let info = self
                .manager
                .get_session_info(&self.id)
                .await
                .expect("the session");
            if done(&info.graphics) {
                return info.graphics;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the details never showed {what}: {:?}",
                info.graphics
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// What the canvas shows: every packet it got, applied in order.
    fn canvas(&self) -> Pixels {
        let mut image = vec![0u8; usize::from(W) * usize::from(H) * 4];
        for packet in self.packets.lock().unwrap().iter() {
            let parsed = parse_packet(packet);
            assert_eq!((parsed.width, parsed.height), (W, H));
            let mut at = 0;
            for (left, top, width, height) in parsed.rects {
                let row = usize::from(width) * 4;
                for y in top..top + height {
                    let to = (usize::from(y) * usize::from(W) + usize::from(left)) * 4;
                    image[to..to + row].copy_from_slice(&parsed.pixels[at..at + row]);
                    at += row;
                }
            }
        }
        Pixels(image)
    }

    /// The reference stream's image.
    fn reference_image(&self) -> Pixels {
        Pixels(self.reference.image.data().to_vec())
    }

    /// The session connected once and is still connected: nothing made it
    /// reconnect.
    async fn assert_never_reconnected(&self) {
        assert_eq!(self.connects.load(Ordering::SeqCst), 1, "no reconnect");
        let info = self
            .manager
            .get_session_info(&self.id)
            .await
            .expect("the session");
        let info = serde_json::to_value(&info).expect("serializes");
        assert_eq!(status_string(&info), "connected");
    }

    async fn end(self) {
        let sender = self
            .manager
            .get_cmd_sender(&self.id)
            .await
            .expect("the session runs");
        sender
            .send(SessionCommand::Disconnect)
            .await
            .expect("disconnect accepted");
    }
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

// Task 3.8 (requirements 5.2, 5.3): the injected failure of the native layer
// (`ONE_ONE_RENDERER_FAIL_AFTER`; here what it causes, run as at runtime: the
// render thread ends, the fallback ends the read-backs of the layer's stores
// and moves every session to the canvas) while H.264 pixels are held on the
// GPU. The session leaves the GPU, cannot read the pixels back (the renderer
// took them along), shows the rest on the canvas at once and asks the host,
// once, to draw the picture again; once it has, the canvas shows the
// reference stream's image. No reconnect; the details say conversion on the
// CPU, and why.
#[tokio::test(start_paused = true)]
async fn the_layer_failing_with_held_pixels_ends_on_the_canvas_with_the_reference_image() {
    use crate::renderer::display_path::{DisplayPathState, Path, Reason};
    use crate::renderer::session_picture::model::ModelServer;
    use ironrdp_egfx::pdu::Avc420Region;
    let mut host = HostedSession::start("layer-fails").await;
    let display = DisplayPathState::new(Path::Native, Reason::Available);
    assert!(display.register(&host.id, &host.store));
    let render = ModelServer::start(&host.store);
    host.open().await;
    host.frame(
        1,
        vec![GfxPdu::WireToSurface1(sub_rect_clearcodec_wire(
            [5, 6, 7],
            0,
            0,
            W,
            H,
        ))],
    )
    .await;
    host.frame(
        2,
        vec![
            avc420_wire(&[Avc420Region::new(8, 8, 40, 40, 22, 100)], &unit(1)),
            uncompressed_wire(1, &solid_rgba(8, 8, [240, 9, 130]), rect(44, 44, 8, 8)),
        ],
    )
    .await;
    assert_eq!(HostedSession::repaint_requests(&host.written().await), 0);
    let counts = host.policy.h264_counts();
    assert_eq!(counts.frames(PicturePath::GpuConversion), 1, "on the GPU");
    assert_eq!(counts.frames(PicturePath::CpuConversion), 0);

    // The layer fails as at runtime.
    render.stop().expect("the model takes AVC420");
    display.fall_back(Reason::RuntimeFailure(
        "injected by ONE_ONE_RENDERER_FAIL_AFTER".into(),
    ));
    assert_eq!(host.manager.use_canvas_everywhere().await, 1);
    let written = host.written().await;
    assert_eq!(
        HostedSession::repaint_requests(&written),
        1,
        "the host is asked once to draw the picture again"
    );
    until("the canvas", || !host.packets.lock().unwrap().is_empty()).await;
    let details = host
        .details_when("conversion on the CPU", |details| {
            details.picture_path == Some(PicturePath::CpuConversion)
        })
        .await;
    assert_eq!(
        details.picture_path_reason.as_deref(),
        Some("left the GPU: the canvas shows the session")
    );
    assert_ne!(
        host.canvas(),
        host.reference_image(),
        "the held pixels went with the renderer"
    );

    // The host draws the picture again.
    host.frame(
        3,
        vec![avc420_wire(
            &[Avc420Region::new(8, 8, 40, 40, 22, 100)],
            &unit(2),
        )],
    )
    .await;
    assert_eq!(HostedSession::repaint_requests(&host.written().await), 0);
    until("the picture on the CPU", || {
        host.policy.h264_counts().frames(PicturePath::CpuConversion) == 1
    })
    .await;
    until("the canvas shows the reference image", || {
        host.canvas() == host.reference_image()
    })
    .await;
    host.assert_never_reconnected().await;
    host.end().await;
}

// Task 3.8 (requirements 5.2, 5.3, 5.4): a read-back that fails while the
// session stays on the native layer (the renderer gone, `NoRenderer`; one
// that does not answer in time, `TimedOut`; a GPU that fails the copy,
// `Gpu`) leaves the GPU without a reconnect: the host is asked once to draw
// the picture again, the details give the reason, and the session keeps
// updating on the CPU; once the host drew the picture again, the session's
// image is the reference stream's.
#[tokio::test(start_paused = true)]
async fn a_failed_read_back_asks_the_host_once_and_the_session_keeps_updating() {
    use crate::rdp::h264::picture::ReadBackFailure;
    use crate::renderer::session_picture::model::{ModelServer, ModelSession};
    use ironrdp_egfx::pdu::Avc420Region;
    for failure in [
        ReadBackFailure::NoRenderer,
        ReadBackFailure::TimedOut,
        ReadBackFailure::Gpu,
    ] {
        let mut host = HostedSession::start(&format!("read-back-{failure:?}")).await;
        let render = match failure {
            ReadBackFailure::TimedOut => {
                // A renderer that never takes: nothing answers.
                host.store
                    .set_wake(Arc::new(crate::renderer::native_layer::Wake::default()));
                None
            }
            ReadBackFailure::Gpu => Some(ModelServer::serving(
                &host.store,
                ModelSession::failing_read_backs(),
            )),
            ReadBackFailure::NoRenderer | ReadBackFailure::NoPicture => {
                Some(ModelServer::start(&host.store))
            }
        };
        host.open().await;
        host.frame(
            1,
            vec![GfxPdu::WireToSurface1(sub_rect_clearcodec_wire(
                [5, 6, 7],
                0,
                0,
                W,
                H,
            ))],
        )
        .await;
        host.frame(
            2,
            vec![avc420_wire(
                &[Avc420Region::new(8, 8, 40, 40, 22, 100)],
                &unit(1),
            )],
        )
        .await;
        assert_eq!(HostedSession::repaint_requests(&host.written().await), 0);
        let counts = host.policy.h264_counts();
        assert_eq!(counts.frames(PicturePath::GpuConversion), 1, "{failure:?}");
        assert_eq!(counts.frames(PicturePath::CpuConversion), 0, "{failure:?}");
        let render = match (failure, render) {
            (ReadBackFailure::NoRenderer, Some(render)) => {
                render.stop().expect("the model takes AVC420");
                None
            }
            (_, render) => render,
        };

        // A copy reads the held pixels.
        let copy = GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
            source_surface_id: 1,
            destination_surface_id: 1,
            source_rectangle: rect(8, 8, 16, 16),
            destination_points: vec![Point { x: 44, y: 2 }],
        });
        host.frame(3, vec![copy.clone()]).await;
        assert_eq!(
            HostedSession::repaint_requests(&host.written().await),
            1,
            "{failure:?}: the host is asked once"
        );
        let details = host
            .details_when("conversion on the CPU", |details| {
                details.picture_path == Some(PicturePath::CpuConversion)
            })
            .await;
        assert_eq!(
            details.picture_path_reason,
            Some(format!("left the GPU: a read-back failed ({failure})"))
        );

        // The host draws the picture again; the session goes on.
        host.frame(
            4,
            vec![
                avc420_wire(&[Avc420Region::new(8, 8, 40, 40, 22, 100)], &unit(2)),
                copy,
            ],
        )
        .await;
        host.frame(
            5,
            vec![GfxPdu::WireToSurface1(sub_rect_clearcodec_wire(
                [9, 130, 240],
                48,
                48,
                16,
                16,
            ))],
        )
        .await;
        assert_eq!(
            HostedSession::repaint_requests(&host.written().await),
            0,
            "{failure:?}: asked once in all"
        );
        assert_eq!(
            host.policy.h264_counts().frames(PicturePath::CpuConversion),
            1,
            "{failure:?}"
        );
        if let Some(render) = render {
            render.stop().expect("the model takes AVC420");
        }
        assert_eq!(
            Pixels(host.store.take_full().data),
            host.reference_image(),
            "{failure:?}: the session's image is the reference stream's"
        );
        host.assert_never_reconnected().await;
        host.end().await;
    }
}

// Task 3.8: a session whose connection chose conversion on the GPU (its
// first attempt read the native path) is sent to the canvas with nothing
// held: the details follow the switch, the canvas shows the reference image
// at once, the host is asked for nothing, and later pictures are converted
// on the CPU.
#[tokio::test(start_paused = true)]
async fn a_session_sent_to_the_canvas_with_nothing_held_follows_with_its_path() {
    use ironrdp_egfx::pdu::Avc420Region;
    let mut host = HostedSession::start("canvas-nothing-held").await;
    host.open().await;
    host.frame(
        1,
        vec![GfxPdu::WireToSurface1(sub_rect_clearcodec_wire(
            [5, 6, 7],
            0,
            0,
            W,
            H,
        ))],
    )
    .await;
    host.written().await;
    let details = host
        .details_when("the codec", |details| !details.codecs.is_empty())
        .await;
    assert_eq!(details.picture_path, Some(PicturePath::GpuConversion));
    assert_eq!(host.manager.use_canvas_everywhere().await, 1);
    assert_eq!(HostedSession::repaint_requests(&host.written().await), 0);
    until("the canvas", || !host.packets.lock().unwrap().is_empty()).await;
    assert_eq!(host.canvas(), host.reference_image());
    let details = host
        .details_when("conversion on the CPU", |details| {
            details.picture_path == Some(PicturePath::CpuConversion)
        })
        .await;
    assert_eq!(
        details.picture_path_reason.as_deref(),
        Some("left the GPU: the canvas shows the session")
    );
    host.frame(
        2,
        vec![avc420_wire(
            &[Avc420Region::new(8, 8, 40, 40, 22, 100)],
            &unit(1),
        )],
    )
    .await;
    assert_eq!(HostedSession::repaint_requests(&host.written().await), 0);
    until("the picture on the CPU", || {
        host.policy.h264_counts().frames(PicturePath::CpuConversion) == 1
    })
    .await;
    assert_eq!(
        host.policy.h264_counts().frames(PicturePath::GpuConversion),
        0
    );
    until("the canvas shows the reference image", || {
        host.canvas() == host.reference_image()
    })
    .await;
    host.assert_never_reconnected().await;
    host.end().await;
}

/// The StartFrame of frame `frame_id`, for a frame the host has not ended.
fn start_frame(frame_id: u32) -> GfxPdu {
    GfxPdu::StartFrame(StartFramePdu {
        timestamp: Timestamp {
            milliseconds: 0,
            seconds: 0,
            minutes: 0,
            hours: 0,
        },
        frame_id,
    })
}

// Task 3.8 review: a switch to the canvas while the renderer still answers,
// pixels are held and a graphics frame is open: the held pixels are read
// back, once, and painted into the session's image, so the canvas shows the
// reference image at once and the host is asked for nothing; once the frame
// ends, the canvas shows the reference image still.
#[tokio::test(start_paused = true)]
async fn a_switch_to_the_canvas_with_the_renderer_answering_paints_held_pixels_at_once() {
    use crate::renderer::session_picture::model::ModelServer;
    use ironrdp_egfx::pdu::Avc420Region;
    let mut host = HostedSession::start("canvas-renderer-answers").await;
    let render = ModelServer::start(&host.store);
    host.open().await;
    host.frame(
        1,
        vec![GfxPdu::WireToSurface1(sub_rect_clearcodec_wire(
            [5, 6, 7],
            0,
            0,
            W,
            H,
        ))],
    )
    .await;
    host.frame(
        2,
        vec![avc420_wire(
            &[Avc420Region::new(8, 8, 40, 40, 22, 100)],
            &unit(1),
        )],
    )
    .await;
    // A frame the host has not ended: an update beside the held pixels.
    host.gfx(&[
        start_frame(3),
        GfxPdu::WireToSurface1(sub_rect_clearcodec_wire([9, 130, 240], 48, 48, 16, 16)),
    ])
    .await;
    assert_eq!(HostedSession::repaint_requests(&host.written().await), 0);
    let counts = host.policy.h264_counts();
    assert_eq!(counts.frames(PicturePath::GpuConversion), 1, "on the GPU");
    assert_eq!(counts.frames(PicturePath::CpuConversion), 0);
    assert_eq!(counts.read_backs(), 0);

    assert_eq!(host.manager.use_canvas_everywhere().await, 1);
    assert_eq!(
        HostedSession::repaint_requests(&host.written().await),
        0,
        "nothing to ask the host for"
    );
    until("the canvas", || !host.packets.lock().unwrap().is_empty()).await;
    assert_eq!(
        host.canvas(),
        host.reference_image(),
        "the canvas shows the reference image at once"
    );
    assert_eq!(host.policy.h264_counts().read_backs(), 1, "read back once");

    host.gfx(&[GfxPdu::EndFrame(EndFramePdu { frame_id: 3 })])
        .await;
    assert_eq!(HostedSession::repaint_requests(&host.written().await), 0);
    until("the canvas shows the reference image", || {
        host.canvas() == host.reference_image()
    })
    .await;
    render.stop().expect("the model takes AVC420");
    host.assert_never_reconnected().await;
    host.end().await;
}

// Task 3.8 review: paying back at a switch to the canvas fails (a refusal
// no host can cause today, forced here): the session still moves to the
// canvas, without a reconnect, and asks the host once to draw the picture
// again; once it has, the canvas shows the reference image.
#[tokio::test(start_paused = true)]
async fn a_pay_back_that_fails_at_the_switch_to_the_canvas_asks_the_host_instead() {
    use crate::renderer::session_picture::model::ModelServer;
    use ironrdp_egfx::pdu::Avc420Region;
    let mut host =
        HostedSession::start_with("canvas-pay-back-fails", GraphicsChannel::refusing_pay_backs)
            .await;
    let render = ModelServer::start(&host.store);
    host.open().await;
    host.frame(
        1,
        vec![GfxPdu::WireToSurface1(sub_rect_clearcodec_wire(
            [5, 6, 7],
            0,
            0,
            W,
            H,
        ))],
    )
    .await;
    host.frame(
        2,
        vec![avc420_wire(
            &[Avc420Region::new(8, 8, 40, 40, 22, 100)],
            &unit(1),
        )],
    )
    .await;
    assert_eq!(HostedSession::repaint_requests(&host.written().await), 0);
    assert_eq!(
        host.policy.h264_counts().frames(PicturePath::GpuConversion),
        1,
        "on the GPU"
    );

    assert_eq!(host.manager.use_canvas_everywhere().await, 1);
    assert_eq!(
        HostedSession::repaint_requests(&host.written().await),
        1,
        "the host is asked once to draw the picture again"
    );
    until("the canvas", || !host.packets.lock().unwrap().is_empty()).await;
    host.details_when("conversion on the CPU", |details| {
        details.picture_path == Some(PicturePath::CpuConversion)
    })
    .await;

    host.frame(
        3,
        vec![avc420_wire(
            &[Avc420Region::new(8, 8, 40, 40, 22, 100)],
            &unit(2),
        )],
    )
    .await;
    assert_eq!(HostedSession::repaint_requests(&host.written().await), 0);
    until("the canvas shows the reference image", || {
        host.canvas() == host.reference_image()
    })
    .await;
    render.stop().expect("the model takes AVC420");
    host.assert_never_reconnected().await;
    host.end().await;
}

// Task 3.8 follow-up (maintainer decision): of the eight requests to draw the
// picture again, reports made while the tap is on the GPU use at most seven;
// the last is kept for leaving it. Each round holds a picture on the GPU,
// deletes its surface (the held pixels become orphans) and overwrites them
// with a fill of more rectangles than the tap tells apart one by one: given
// up and reported while on the GPU. Seven rounds ask the host, an eighth does
// not; a switch to the canvas whose pay-back fails still asks it once.
#[tokio::test(start_paused = true)]
async fn the_last_request_to_draw_again_is_kept_for_leaving_the_gpu() {
    use crate::rdp::session::repaint::{REPAINT_REQUESTS_ON_GPU, REPAINT_SPACING};
    use crate::renderer::session_picture::model::ModelServer;
    use ironrdp_egfx::pdu::Avc420Region;
    let mut host =
        HostedSession::start_with("kept-repaint", GraphicsChannel::refusing_pay_backs).await;
    let render = ModelServer::start(&host.store);
    host.open().await;
    let picture_on = |surface_id: u16, n: u8| match avc420_wire(
        &[Avc420Region::new(8, 8, 40, 40, 22, 100)],
        &unit(n),
    ) {
        GfxPdu::WireToSurface1(pdu) => {
            GfxPdu::WireToSurface1(WireToSurface1Pdu { surface_id, ..pdu })
        }
        other => other,
    };
    // 65 rectangles whose bounds cover the picture.
    let mut lines: Vec<_> = (0..W).map(|x| rect(x, 0, 1, 1)).collect();
    lines.push(rect(0, 0, 1, H));
    let mut frame_id = 1;
    let mut round = async |host: &mut HostedSession, n: u8| {
        let (held, other) = if n.is_multiple_of(2) { (1, 2) } else { (2, 1) };
        host.frame(frame_id, vec![picture_on(held, n)]).await;
        host.frame(
            frame_id + 1,
            vec![
                create_surface(other, W, H),
                map_to_output(other),
                GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: held }),
                solid_fill(other, lines.clone()),
            ],
        )
        .await;
        frame_id += 2;
        let requests = HostedSession::repaint_requests(&host.written().await);
        tokio::time::sleep(REPAINT_SPACING).await;
        requests
    };
    for n in 0..REPAINT_REQUESTS_ON_GPU {
        let n = u8::try_from(n).expect("small");
        assert_eq!(round(&mut host, n).await, 1, "round {n} asks the host");
    }
    assert_eq!(
        host.policy.h264_counts().frames(PicturePath::CpuConversion),
        0,
        "still on the GPU"
    );
    let n = u8::try_from(REPAINT_REQUESTS_ON_GPU).expect("small");
    assert_eq!(
        round(&mut host, n).await,
        0,
        "the eighth is not for reports made on the GPU"
    );

    assert_eq!(host.manager.use_canvas_everywhere().await, 1);
    assert_eq!(
        HostedSession::repaint_requests(&host.written().await),
        1,
        "the kept request: leaving the GPU asks the host"
    );
    host.details_when("conversion on the CPU", |details| {
        details.picture_path == Some(PicturePath::CpuConversion)
    })
    .await;
    render.stop().expect("the model takes AVC420");
    host.assert_never_reconnected().await;
    host.end().await;
}

// Task 7.1 review: pictures the render thread never took when the layer
// falls back (no render thread served the store yet; a failed pass leaves
// the sessions after the failing one so) are dropped with the fallback, a
// decoder's surface among them going back to its decoder; their pixels are
// lost, and the session asks the host, once, to draw the picture again when
// it moves to the canvas. No reconnect.
#[tokio::test(start_paused = true)]
async fn pictures_still_queued_when_the_layer_falls_back_are_dropped_and_asked_for() {
    use crate::renderer::display_path::{DisplayPathState, Path, Reason};
    use ironrdp_egfx::pdu::Avc420Region;
    let mut host = HostedSession::start("queued-at-fallback").await;
    let display = DisplayPathState::new(Path::Native, Reason::Available);
    assert!(display.register(&host.id, &host.store));
    host.open().await;
    host.frame(
        1,
        vec![GfxPdu::WireToSurface1(sub_rect_clearcodec_wire(
            [5, 6, 7],
            0,
            0,
            W,
            H,
        ))],
    )
    .await;
    host.frame(
        2,
        vec![avc420_wire(
            &[Avc420Region::new(8, 8, 40, 40, 22, 100)],
            &unit(1),
        )],
    )
    .await;
    assert_eq!(HostedSession::repaint_requests(&host.written().await), 0);
    assert_eq!(
        host.policy.h264_counts().frames(PicturePath::GpuConversion),
        1
    );
    assert!(host.store.has_queued_pictures(), "nothing took the picture");

    display.fall_back(Reason::RuntimeFailure("injected".into()));
    assert!(
        !host.store.has_queued_pictures(),
        "dropped with the fallback"
    );
    assert_eq!(host.manager.use_canvas_everywhere().await, 1);
    assert_eq!(
        HostedSession::repaint_requests(&host.written().await),
        1,
        "the host is asked once for the dropped picture's pixels"
    );
    host.frame(
        3,
        vec![avc420_wire(
            &[Avc420Region::new(8, 8, 40, 40, 22, 100)],
            &unit(2),
        )],
    )
    .await;
    until("the canvas shows the reference image", || {
        host.canvas() == host.reference_image()
    })
    .await;
    host.assert_never_reconnected().await;
    host.end().await;
}

// Task 7.1 review: pixels the render thread could not draw (a decoder's
// picture neither imported nor downloaded) are reported through the store;
// the session asks the host to draw the picture again, as for the tap's own
// reports: while the tap stays on the GPU, and at a switch to the canvas,
// which takes the store away. The layer and the tap go on; no reconnect.
#[tokio::test(start_paused = true)]
async fn pixels_the_render_thread_lost_are_asked_for() {
    use crate::renderer::picture::OutputRect;
    use crate::renderer::session_picture::model::ModelServer;
    use ironrdp_egfx::pdu::Avc420Region;
    let lost = OutputRect::new(8, 8, 48, 48).expect("a valid rectangle");
    let mut host = HostedSession::start("lost-pixels").await;
    let render = ModelServer::start(&host.store);
    host.open().await;
    host.frame(
        1,
        vec![GfxPdu::WireToSurface1(sub_rect_clearcodec_wire(
            [5, 6, 7],
            0,
            0,
            W,
            H,
        ))],
    )
    .await;
    host.frame(
        2,
        vec![avc420_wire(
            &[Avc420Region::new(8, 8, 40, 40, 22, 100)],
            &unit(1),
        )],
    )
    .await;
    assert_eq!(HostedSession::repaint_requests(&host.written().await), 0);

    // What the render thread does when it cannot draw a picture.
    host.store.note_lost_pixels(lost);
    host.frame(
        3,
        vec![GfxPdu::WireToSurface1(sub_rect_clearcodec_wire(
            [9, 130, 240],
            48,
            48,
            16,
            16,
        ))],
    )
    .await;
    assert_eq!(
        HostedSession::repaint_requests(&host.written().await),
        1,
        "asked once while on the GPU"
    );
    assert_eq!(host.store.take_lost_pixels(), None, "the session took it");
    assert_eq!(
        host.policy.h264_counts().frames(PicturePath::CpuConversion),
        0,
        "the tap stays on the GPU"
    );

    // Requests are spaced; then pixels are lost just before a switch.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    host.store.note_lost_pixels(lost);
    assert_eq!(host.manager.use_canvas_everywhere().await, 1);
    assert_eq!(
        HostedSession::repaint_requests(&host.written().await),
        1,
        "asked once at the switch"
    );
    render.stop().expect("the model takes AVC420");
    host.assert_never_reconnected().await;
    host.end().await;
}

// Task 7.2, from the 7.1 review: pixels the render thread lost while the
// host sends nothing are asked for on the session's metrics tick, not only
// after the host's next message.
#[tokio::test(start_paused = true)]
async fn pixels_the_render_thread_lost_on_an_idle_host_are_asked_for() {
    use crate::renderer::picture::OutputRect;
    use crate::renderer::session_picture::model::ModelServer;
    use ironrdp_egfx::pdu::Avc420Region;
    let lost = OutputRect::new(8, 8, 48, 48).expect("a valid rectangle");
    let mut host = HostedSession::start("lost-pixels-idle").await;
    let render = ModelServer::start(&host.store);
    host.open().await;
    host.frame(
        1,
        vec![GfxPdu::WireToSurface1(sub_rect_clearcodec_wire(
            [5, 6, 7],
            0,
            0,
            W,
            H,
        ))],
    )
    .await;
    host.frame(
        2,
        vec![avc420_wire(
            &[Avc420Region::new(8, 8, 40, 40, 22, 100)],
            &unit(1),
        )],
    )
    .await;
    assert_eq!(HostedSession::repaint_requests(&host.written().await), 0);

    // The render thread loses pixels; the host sends nothing more.
    host.store.note_lost_pixels(lost);
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert_eq!(
        HostedSession::repaint_requests(&host.written().await),
        1,
        "asked on the metrics tick"
    );
    assert_eq!(host.store.take_lost_pixels(), None, "the session took it");
    render.stop().expect("the model takes AVC420");
    host.assert_never_reconnected().await;
    host.end().await;
}

// Task 3.8, from the 3.7 review: a push the store refuses is a broken
// contract, asserted in debug builds; the assertion fires after the write
// section ends, so the store's lock is not poisoned and the store stays
// usable.
#[test]
fn a_refused_push_leaves_the_store_usable() {
    use crate::renderer::picture::{Avc420Op, OutputPoint, Picture, PictureOp};
    use crate::renderer::session_picture::testing::{i420, surface_rect};
    use crate::renderer::shared_frame::MAX_QUEUED_PICTURES;
    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let image = DecodedImage::new(ImageFormat::RgbA32, W, H);
    let picture = Arc::new(Picture::Planes(i420(u32::from(W), u32::from(H), 1)));
    let ops = (0..=MAX_QUEUED_PICTURES)
        .map(|_| {
            PictureOp::Avc420(Avc420Op {
                picture: Arc::clone(&picture),
                surface_origin: OutputPoint { x: 0, y: 0 },
                rects: vec![surface_rect(0, 0, 8, 8)],
            })
        })
        .collect();
    let pictures = crate::rdp::egfx::StorePictures {
        ops,
        held: crate::renderer::region::OutputRegion::default(),
    };
    let written = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::rdp::session::write_store_section(&store, &image, None, None, Some(pictures))
    }));
    assert_eq!(
        written.is_err(),
        cfg!(debug_assertions),
        "asserted in debug builds only"
    );
    // The lock is not poisoned: the store keeps working.
    assert_eq!(store.dimensions(), (u32::from(W), u32::from(H)));
    drop(store.begin_write());
}
