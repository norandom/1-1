//! Attribute decoded damage to the wire update that produced it. A software cursor
//! and even a surface frame marker can produce GraphicsUpdate without desktop pixels.
use ironrdp_core::{ReadCursor, decode_cursor, encode_vec};
use ironrdp_pdu::Action;
use ironrdp_pdu::fast_path::{
    FastPathHeader, FastPathUpdate, FastPathUpdatePdu, Fragmentation, UpdateCode,
};
use ironrdp_pdu::geometry::{InclusiveRectangle, Rectangle as _};
use ironrdp_pdu::rdp::headers::CompressionFlags;
use ironrdp_pdu::surface_commands::SurfaceCommand;
use ironrdp_session::{
    ActiveStage, ActiveStageOutput, SessionError, SessionErrorExt as _, SessionResult,
    image::DecodedImage,
};

use crate::rdp::codec_policy::FastPathCodec;
use crate::rdp::egfx::GraphicsDrain;

/// A new output begins as transparent zero. Check completed copies for actual
/// pixels. A software cursor preserves destination alpha, except its invert
/// mask turns transparent zero into opaque white.
pub(super) fn has_drawn_pixels(
    image: &DecodedImage,
    rect: &InclusiveRectangle,
    cursor_possible: bool,
) -> bool {
    let row_bytes = usize::from(rect.width()) * 4;
    let stride = image.stride();
    // The actor's batch plan has already clipped this rectangle to the image.
    (rect.top..=rect.bottom).any(|y| {
        let offset = usize::from(y) * stride + usize::from(rect.left) * 4;
        image.data()[offset..offset + row_bytes]
            .as_chunks::<4>()
            .0
            .iter()
            .any(|rgba| rgba[3] != 0 && (!cursor_possible || *rgba != [255; 4]))
    })
}

/// The encodings named by the headers at the start of a fast-path Bitmap or
/// Surface Commands update (spec rdp-terminal-graphics, requirement 4.7).
///
/// ironrdp-session decodes these updates without saying which codec they
/// used, so the headers are read here, as far as `data` holds them whole:
/// the first fragment of a large RemoteFX update names its codec too.
pub(super) fn wire_codecs(update_code: UpdateCode, data: &[u8]) -> Vec<FastPathCodec> {
    // [MS-RDPBCGR] 2.2.9.1.1.3.1.2.2 TS_BITMAP_DATA flags.
    const BITMAP_COMPRESSION: u16 = 0x0001;
    // [MS-RDPBCGR] 2.2.9.1.2.1.10.1 TS_SURFCMD cmdType values.
    const SET_SURFACE_BITS: u16 = 0x0001;
    const FRAME_MARKER: u16 = 0x0004;
    const STREAM_SURFACE_BITS: u16 = 0x0006;
    // [MS-RDPBCGR] 2.2.9.2.1.1 TS_BITMAP_DATA_EX flags.
    const EX_COMPRESSED_BITMAP_HEADER_PRESENT: u8 = 0x01;

    let u16_at = |at: usize| {
        data.get(at..at.checked_add(2)?)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let mut codecs = Vec::new();
    let mut note = |codec| {
        if !codecs.contains(&codec) {
            codecs.push(codec);
        }
    };
    match update_code {
        UpdateCode::Bitmap => {
            // TS_UPDATE_BITMAP_DATA: updateType, numberRectangles, then each
            // TS_BITMAP_DATA: destination (8), width, height, bitsPerPixel,
            // flags, bitmapLength, and bitmapLength bytes.
            let mut at = 4;
            for _ in 0..u16_at(2).unwrap_or(0) {
                let (Some(bpp), Some(flags), Some(len)) =
                    (u16_at(at + 12), u16_at(at + 14), u16_at(at + 16))
                else {
                    break;
                };
                note(FastPathCodec::Bitmap {
                    compressed: flags & BITMAP_COMPRESSION != 0,
                    bpp,
                });
                at += 18 + usize::from(len);
            }
        }
        UpdateCode::SurfaceCommands => {
            let mut at = 0usize;
            loop {
                match u16_at(at) {
                    // cmdType, destination (8), then TS_BITMAP_DATA_EX: bpp,
                    // flags, reserved, codecID, width, height,
                    // bitmapDataLength (u32), the optional 24-byte
                    // TS_COMPRESSED_BITMAP_HEADER_EX, and the data.
                    Some(SET_SURFACE_BITS | STREAM_SURFACE_BITS) => {
                        let Some(ex) = data.get(at + 10..at + 22) else {
                            break;
                        };
                        note(FastPathCodec::SurfaceBits(ex[3]));
                        let header = if ex[1] & EX_COMPRESSED_BITMAP_HEADER_PRESENT != 0 {
                            24
                        } else {
                            0
                        };
                        let len = u32::from_le_bytes([ex[8], ex[9], ex[10], ex[11]]);
                        match usize::try_from(len)
                            .ok()
                            .and_then(|len| (at + 22 + header).checked_add(len))
                        {
                            Some(next) => at = next,
                            None => break,
                        }
                    }
                    Some(FRAME_MARKER) => at += 8,
                    _ => break,
                }
            }
        }
        _ => {}
    }
    codecs
}

#[derive(Default)]
pub(super) struct DesktopUpdate {
    pub(super) bytes: usize,
    pub(super) painted: bool,
    pub(super) pointer_seen: bool,
    /// Encodings of this PDU's bitmap and surface-bits updates, where their
    /// headers are readable (requirement 4.7).
    pub(super) codecs: Vec<FastPathCodec>,
}

impl DesktopUpdate {
    fn observe_fast_path(&mut self, update: &FastPathUpdatePdu<'_>, outputs: &[ActiveStageOutput]) {
        self.pointer_seen |= matches!(
            update.update_code,
            UpdateCode::ColorPointer
                | UpdateCode::NewPointer
                | UpdateCode::LargePointer
                | UpdateCode::CachedPointer
        );
        if !matches!(
            update.update_code,
            UpdateCode::Bitmap | UpdateCode::SurfaceCommands
        ) {
            return;
        }
        self.bytes += update.data.len();
        // Headers are at the start of the whole update, so only a single or
        // first fragment shows them; bulk-compressed data would need a second
        // decompressor with the stage's history, so it stays unnamed.
        if matches!(
            update.fragmentation,
            Fragmentation::Single | Fragmentation::First
        ) && update
            .compression_flags
            .is_none_or(|flags| !flags.contains(CompressionFlags::COMPRESSED))
        {
            for codec in wire_codecs(update.update_code, update.data) {
                if !self.codecs.contains(&codec) {
                    self.codecs.push(codec);
                }
            }
        }
        if !matches!(
            update.fragmentation,
            Fragmentation::Last | Fragmentation::Single
        ) {
            return;
        }
        let mut regions = outputs.iter().filter_map(|out| match out {
            ActiveStageOutput::GraphicsUpdate(rect) => Some(rect),
            _ => None,
        });
        if update.update_code == UpdateCode::Bitmap {
            self.painted |= regions.next().is_some();
            return;
        }
        // The pinned surface-command processor uses the origin rectangle as a
        // sentinel for marker-only or unsupported updates. Accept an origin
        // pixel only when its uncompressed command actually supplies one.
        let plain = update.fragmentation == Fragmentation::Single
            && update
                .compression_flags
                .is_none_or(|flags| flags.is_empty());
        let mut origin_pixel = false;
        if plain {
            let Ok(FastPathUpdate::SurfaceCommands(commands)) =
                FastPathUpdate::decode_with_code(update.data, update.update_code)
            else {
                return;
            };
            let mut has_bits = false;
            for command in commands {
                if let SurfaceCommand::SetSurfaceBits(bits)
                | SurfaceCommand::StreamSurfaceBits(bits) = command
                {
                    has_bits = true;
                    origin_pixel |= bits.destination.left == 0
                        && bits.destination.top == 0
                        && bits.destination.right == 1
                        && bits.destination.bottom == 1
                        && bits.extended_bitmap_data.codec_id == 0
                        && bits.extended_bitmap_data.data.len()
                            >= usize::from(bits.extended_bitmap_data.bpp).div_ceil(8)
                        && matches!(bits.extended_bitmap_data.bpp, 15 | 16 | 24 | 32);
                }
            }
            if !has_bits {
                return;
            }
        }
        self.painted |= regions.any(|rect| origin_pixel || *rect != InclusiveRectangle::empty());
    }
}

/// Log the first data on each static channel, so the app log shows which
/// channels the server actually uses (folder sharing diagnosis).
fn first_on_channel(channel_id: u16, bytes: usize) {
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<std::collections::HashSet<u16>>> = OnceLock::new();
    let mut seen = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if seen.insert(channel_id) {
        log::info!("First data on static channel {channel_id} ({bytes} bytes)");
    }
}

fn process_x224(
    stage: &mut ActiveStage,
    drain: &mut GraphicsDrain,
    image: &mut DecodedImage,
    payload: &[u8],
    io_channel_id: u16,
) -> SessionResult<(Vec<ActiveStageOutput>, DesktopUpdate)> {
    use ironrdp_pdu::mcs::{McsMessage, SendDataIndication, decode_send_data_indication};
    use ironrdp_pdu::rdp::headers::{ShareControlPduType, ShareDataPduType};
    use ironrdp_pdu::x224::X224;
    let mut desktop = DesktopUpdate::default();
    if let Ok(ctx) = decode_send_data_indication(payload)
        && ctx.channel_id != io_channel_id
    {
        first_on_channel(ctx.channel_id, ctx.user_data.len());
    }
    let Some(ctx) = decode_send_data_indication(payload)
        .ok()
        .filter(|ctx| ctx.channel_id == io_channel_id)
    else {
        return Ok((drain.process(stage, image, Action::X224, payload)?, desktop));
    };
    // MS-RDPBCGR TS_SHAREDATAHEADER. The uncompressed pduType2 at offset 14
    // distinguishes an Update from a software Pointer even under bulk compression.
    let observe = |part: &[u8], outputs: &[ActiveStageOutput], desktop: &mut DesktopUpdate| {
        desktop.pointer_seen |= part.get(14) == Some(&(ShareDataPduType::Pointer as u8));
        if part
            .get(2)
            .is_some_and(|kind| u16::from(*kind & 0xf) == ShareControlPduType::DataPdu as u16)
            && part.get(14) == Some(&(ShareDataPduType::Update as u8))
            && outputs
                .iter()
                .any(|out| matches!(out, ActiveStageOutput::GraphicsUpdate(_)))
        {
            desktop.bytes += part.len();
            desktop.painted = true;
        }
    };
    let part_len = |bytes: &[u8]| {
        let len = usize::from(u16::from_le_bytes(bytes.first_chunk::<2>().copied()?));
        (len >= 6 && len <= bytes.len()).then_some(len)
    };
    let mut remaining = ctx.user_data;
    if part_len(remaining).is_none_or(|len| len == remaining.len())
        || remaining.get(2..4) == Some(&[0, 0])
    {
        let outputs = drain.process(stage, image, Action::X224, payload)?;
        observe(remaining, &outputs, &mut desktop);
        return Ok((outputs, desktop));
    }
    // Concatenated Share Control PDUs can also mix a pointer with a rejected
    // bitmap. Keep each decoded region paired with its own share header.
    let mut outputs = Vec::new();
    while !remaining.is_empty() {
        let len = part_len(remaining).unwrap_or(remaining.len());
        let (part, rest) = remaining.split_at(len);
        let frame = encode_vec(&X224(McsMessage::SendDataIndication(SendDataIndication {
            initiator_id: ctx.initiator_id,
            channel_id: ctx.channel_id,
            user_data: part.into(),
        })))
        .map_err(SessionError::encode)?;
        let part_outputs = drain.process(stage, image, Action::X224, &frame)?;
        observe(part, &part_outputs, &mut desktop);
        outputs.extend(part_outputs);
        remaining = rest;
    }
    Ok((outputs, desktop))
}

/// Processes one server PDU through `stage`, and through `drain` for the
/// graphics pipeline when the tap serves the graphics channel.
pub(super) fn process(
    stage: &mut ActiveStage,
    drain: &mut GraphicsDrain,
    image: &mut DecodedImage,
    action: Action,
    payload: &[u8],
    io_channel_id: u16,
) -> SessionResult<(Vec<ActiveStageOutput>, DesktopUpdate)> {
    let mut desktop = DesktopUpdate::default();
    if action != Action::FastPath {
        return process_x224(stage, drain, image, payload, io_channel_id);
    }
    let mut cursor = ReadCursor::new(payload);
    let header = decode_cursor::<FastPathHeader>(&mut cursor).map_err(SessionError::decode)?;
    let first = cursor.remaining();
    let parsed = decode_cursor::<FastPathUpdatePdu>(&mut cursor);
    if cursor.is_empty() || parsed.is_err() {
        let outputs = drain.process(stage, image, action, payload)?;
        if let Ok(update) = parsed {
            desktop.observe_fast_path(&update, &outputs);
        }
        return Ok((outputs, desktop));
    }
    // A dropped bitmap and a software cursor in one transport frame otherwise
    // look exactly like a successful bitmap. Process packed updates in order
    // through the same decoder (including fragment and compression history).
    let mut outputs = Vec::new();
    let mut cursor = ReadCursor::new(first);
    while !cursor.is_empty() {
        let start = cursor.remaining();
        let parsed = decode_cursor::<FastPathUpdatePdu>(&mut cursor);
        let len = if parsed.is_ok() {
            start.len() - cursor.len()
        } else {
            start.len()
        };
        let mut frame =
            encode_vec(&FastPathHeader::new(header.flags, len)).map_err(SessionError::encode)?;
        frame.extend_from_slice(&start[..len]);
        let part = drain.process(stage, image, action, &frame)?;
        if let Ok(update) = parsed {
            desktop.observe_fast_path(&update, &part);
            outputs.extend(part);
        } else {
            outputs.extend(part);
            break;
        }
    }
    Ok((outputs, desktop))
}

/// One 64x64 RemoteFX tile with all-zero coefficients (mid gray), the tile of
/// the graphics pipeline test in `rdp::egfx`, as a RemoteFX message in
/// surface bits: outside the graphics pipeline ironrdp-session (`rfx.rs`)
/// needs the header messages first ([MS-RDPRFX] 2.2.2.1).
#[cfg(test)]
pub(super) fn remotefx_gray_tile_message(width: u16, height: u16) -> Vec<u8> {
    use ironrdp_pdu::codecs::rfx::{
        Block, ChannelsPdu, CodecChannel, CodecVersionsPdu, ContextPdu, EntropyAlgorithm,
        FrameBeginPdu, FrameEndPdu, OperatingMode, Quant, RegionPdu, RfxChannel, RfxRectangle,
        SyncPdu, Tile, TileSetPdu,
    };

    let mut component = vec![0u8; 4096];
    let len = ironrdp_graphics::rlgr::encode(EntropyAlgorithm::Rlgr3, &[0; 4096], &mut component)
        .expect("zero coefficients encode");
    component.truncate(len);
    let tile = Tile {
        y_quant_index: 0,
        cb_quant_index: 0,
        cr_quant_index: 0,
        x: 0,
        y: 0,
        y_data: &component,
        cb_data: &component,
        cr_data: &component,
    };
    [
        Block::Sync(SyncPdu),
        Block::CodecVersions(CodecVersionsPdu),
        Block::Channels(ChannelsPdu(vec![RfxChannel {
            width: i16::try_from(width).unwrap(),
            height: i16::try_from(height).unwrap(),
        }])),
        Block::CodecChannel(CodecChannel::Context(ContextPdu {
            flags: OperatingMode::IMAGE_MODE,
            entropy_algorithm: EntropyAlgorithm::Rlgr3,
        })),
        Block::CodecChannel(CodecChannel::FrameBegin(FrameBeginPdu {
            index: 0,
            number_of_regions: 1,
        })),
        Block::CodecChannel(CodecChannel::Region(RegionPdu {
            rectangles: vec![RfxRectangle {
                x: 0,
                y: 0,
                width,
                height,
            }],
        })),
        Block::CodecChannel(CodecChannel::TileSet(TileSetPdu {
            entropy_algorithm: EntropyAlgorithm::Rlgr3,
            quants: vec![Quant::default()],
            tiles: vec![tile],
        })),
        Block::CodecChannel(CodecChannel::FrameEnd(FrameEndPdu)),
    ]
    .iter()
    .flat_map(|block| encode_vec(block).expect("RemoteFX block encodes"))
    .collect()
}

/// Surface Commands data: a frame begin marker, one SetSurfaceBits with
/// `codec_id` over `width`x`height`, and the frame end marker, as a server
/// sends a RemoteFX frame ([MS-RDPBCGR] 2.2.9.2.1, 2.2.9.2.3).
#[cfg(test)]
pub(super) fn surface_frame(codec_id: u8, width: u16, height: u16, data: &[u8]) -> Vec<u8> {
    use ironrdp_pdu::geometry::ExclusiveRectangle;
    use ironrdp_pdu::surface_commands::{
        ExtendedBitmapDataPdu, FrameAction, FrameMarkerPdu, SurfaceBitsPdu,
    };
    let marker = |frame_action| {
        SurfaceCommand::FrameMarker(FrameMarkerPdu {
            frame_action,
            frame_id: Some(1),
        })
    };
    [
        marker(FrameAction::Begin),
        SurfaceCommand::SetSurfaceBits(SurfaceBitsPdu {
            destination: ExclusiveRectangle {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            },
            extended_bitmap_data: ExtendedBitmapDataPdu {
                bpp: 32,
                codec_id,
                width,
                height,
                header: None,
                data,
            },
        }),
        marker(FrameAction::End),
    ]
    .iter()
    .flat_map(|command| encode_vec(command).expect("surface command encodes"))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_graphics::image_processing::PixelFormat;
    use ironrdp_pdu::bitmap::{BitmapData, BitmapUpdateData, Compression};
    use ironrdp_pdu::fast_path::EncryptionFlags;
    use ironrdp_pdu::surface_commands::{BitmapDataHeader, ExtendedBitmapDataPdu, SurfaceBitsPdu};

    const W: u16 = 64;
    const H: u16 = 64;
    const REMOTEFX: FastPathCodec = FastPathCodec::SurfaceBits(3);

    fn update(
        fragmentation: Fragmentation,
        code: UpdateCode,
        data: &[u8],
    ) -> FastPathUpdatePdu<'_> {
        FastPathUpdatePdu {
            fragmentation,
            update_code: code,
            compression_flags: None,
            compression_type: None,
            data,
        }
    }

    fn wire(update: &FastPathUpdatePdu<'_>) -> Vec<u8> {
        let body = encode_vec(update).unwrap();
        let mut bytes =
            encode_vec(&FastPathHeader::new(EncryptionFlags::empty(), body.len())).unwrap();
        bytes.extend(body);
        bytes
    }

    // Requirement 4.7 with the RemoteFX choice: a RemoteFX frame in surface
    // bits, split into fragments as a full screen is, reaches the image, and
    // its first fragment names the codec.
    #[test]
    fn remotefx_surface_bits_in_fragments_reach_the_image_and_name_remotefx() {
        let mut stage = crate::rdp::client::active_stage_from_connection_result(
            crate::rdp::baseline::synthetic_connection_result(W, H),
        );
        let mut drain = GraphicsDrain::default();
        let mut image = DecodedImage::new(PixelFormat::RgbA32, W, H);
        let frame = surface_frame(3, W, H, &remotefx_gray_tile_message(W, H));
        // The first fragment ends inside the RemoteFX data, past the header.
        let (first, rest) = frame.split_at(40);
        let (next, last) = rest.split_at(rest.len() / 2);

        let mut codecs = Vec::new();
        let mut painted = false;
        let mut regions = Vec::new();
        for (fragmentation, data) in [
            (Fragmentation::First, first),
            (Fragmentation::Next, next),
            (Fragmentation::Last, last),
        ] {
            let (outputs, desktop) = process(
                &mut stage,
                &mut drain,
                &mut image,
                Action::FastPath,
                &wire(&update(fragmentation, UpdateCode::SurfaceCommands, data)),
                1003,
            )
            .expect("every fragment is processed without a decode error");
            codecs.push(desktop.codecs);
            painted |= desktop.painted;
            regions.extend(outputs.into_iter().filter_map(|out| match out {
                ActiveStageOutput::GraphicsUpdate(rect) => Some(rect),
                _ => None,
            }));
        }

        assert_eq!(codecs, [vec![REMOTEFX], vec![], vec![]]);
        assert!(painted, "the last fragment paints the desktop");
        assert!(
            regions
                .iter()
                .any(|rect| *rect != InclusiveRectangle::empty()),
            "the tile reaches the session output: {regions:?}"
        );
        let (pixels, _) = image.data().as_chunks::<4>();
        assert!(
            pixels.iter().all(|p| p == &pixels[0]),
            "one gray tile over the whole image"
        );
        let gray = pixels[0];
        assert!(
            gray[0] == gray[1]
                && gray[1] == gray[2]
                && gray[3] == 255
                && (100..=156).contains(&gray[0]),
            "mid gray: {gray:?}"
        );
    }

    #[test]
    fn wire_codecs_reads_every_surface_header_it_holds_whole() {
        let data = [0u8; 16];
        let mut commands = surface_frame(0, 4, 1, &data);
        commands.extend(
            encode_vec(&SurfaceCommand::StreamSurfaceBits(SurfaceBitsPdu {
                destination: ironrdp_pdu::geometry::ExclusiveRectangle {
                    left: 0,
                    top: 0,
                    right: 4,
                    bottom: 1,
                },
                extended_bitmap_data: ExtendedBitmapDataPdu {
                    bpp: 32,
                    codec_id: 3,
                    width: 4,
                    height: 1,
                    header: Some(BitmapDataHeader {
                        high_unique_id: 0,
                        low_unique_id: 0,
                        tm_milliseconds: 0,
                        tm_seconds: 0,
                    }),
                    data: &data,
                },
            }))
            .unwrap(),
        );
        commands.extend(surface_frame(0x0a, 4, 1, &data));
        assert_eq!(
            wire_codecs(UpdateCode::SurfaceCommands, &commands),
            [
                FastPathCodec::SurfaceBits(0),
                REMOTEFX,
                FastPathCodec::SurfaceBits(0x0a)
            ],
            "markers and the optional bitmap header are stepped over; repeats once"
        );

        // A fragment that ends inside the first header names nothing; one that
        // ends inside its data names it.
        let frame = surface_frame(3, W, H, &[0; 64]);
        assert_eq!(
            wire_codecs(UpdateCode::SurfaceCommands, &frame[..8 + 13]),
            []
        );
        assert_eq!(
            wire_codecs(UpdateCode::SurfaceCommands, &frame[..8 + 22]),
            [REMOTEFX]
        );
        assert_eq!(wire_codecs(UpdateCode::SurfaceCommands, &[]), []);
        assert_eq!(wire_codecs(UpdateCode::Orders, &frame), []);
    }

    #[test]
    fn wire_codecs_names_each_bitmap_rectangle_encoding() {
        let rect = |bits_per_pixel, compression_flags| BitmapData {
            rectangle: InclusiveRectangle {
                left: 0,
                top: 0,
                right: 1,
                bottom: 0,
            },
            width: 2,
            height: 1,
            bits_per_pixel,
            compression_flags,
            compressed_data_header: None,
            bitmap_data: &[0; 8],
        };
        let compressed = Compression::BITMAP_COMPRESSION | Compression::NO_BITMAP_COMPRESSION_HDR;
        let data = encode_vec(&BitmapUpdateData {
            rectangles: vec![
                rect(32, compressed),
                rect(16, compressed),
                rect(32, Compression::empty()),
                rect(32, compressed),
            ],
        })
        .unwrap();
        let bitmap = |compressed, bpp| FastPathCodec::Bitmap { compressed, bpp };
        assert_eq!(
            wire_codecs(UpdateCode::Bitmap, &data),
            [bitmap(true, 32), bitmap(true, 16), bitmap(false, 32)]
        );
        // Only the rectangles whose header is whole.
        assert_eq!(
            wire_codecs(UpdateCode::Bitmap, &data[..4 + 18]),
            [bitmap(true, 32)]
        );
        assert_eq!(wire_codecs(UpdateCode::Bitmap, &data[..4 + 17]), []);
    }

    // Bulk-compressed data and later fragments carry no readable header;
    // flushed but uncompressed data is plain.
    #[test]
    fn only_plain_single_or_first_fragments_are_read() {
        let frame = surface_frame(3, W, H, &[0; 64]);
        let observe = |fragmentation, flags: Option<CompressionFlags>| {
            let mut desktop = DesktopUpdate::default();
            let mut pdu = update(fragmentation, UpdateCode::SurfaceCommands, &frame);
            pdu.compression_flags = flags;
            desktop.observe_fast_path(&pdu, &[]);
            desktop.codecs
        };
        assert_eq!(observe(Fragmentation::Single, None), [REMOTEFX]);
        assert_eq!(observe(Fragmentation::First, None), [REMOTEFX]);
        assert_eq!(observe(Fragmentation::Next, None), []);
        assert_eq!(observe(Fragmentation::Last, None), []);
        assert_eq!(
            observe(Fragmentation::Single, Some(CompressionFlags::FLUSHED)),
            [REMOTEFX]
        );
        assert_eq!(
            observe(Fragmentation::Single, Some(CompressionFlags::COMPRESSED)),
            []
        );
    }
}
