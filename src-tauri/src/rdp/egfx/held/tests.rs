use std::collections::BTreeSet;

use ironrdp_egfx::pdu::{
    CacheEntryMetadata, CacheImportOfferPdu, CacheImportReplyPdu, CacheToSurfacePdu,
    CapabilitiesAdvertisePdu, CapabilitiesConfirmPdu, CapabilityVersion, Codec1Type, Codec2Type,
    Color, CreateSurfacePdu, DeleteEncodingContextPdu, DeleteSurfacePdu, EndFramePdu,
    EvictCacheEntryPdu, FrameAcknowledgePdu, GfxPdu, MapSurfaceToOutputPdu,
    MapSurfaceToScaledOutputPdu, MapSurfaceToScaledWindowPdu, MapSurfaceToWindowPdu, PixelFormat,
    Point, QoeFrameAcknowledgePdu, QueueDepth, RawCapabilitySet, ResetGraphicsPdu, SolidFillPdu,
    StartFramePdu, SurfaceToCachePdu, SurfaceToSurfacePdu, Timestamp, WireToSurface1Pdu,
    WireToSurface2Pdu,
};
use ironrdp_pdu::geometry::ExclusiveRectangle;

use super::*;

/// Surface 1: 64x48, mapped unscaled at (100, 200). Surface 2: 32x32, not
/// mapped. Surface 9 never exists.
const ONE: SurfaceId = SurfaceId(1);
const TWO: SurfaceId = SurfaceId(2);
const UNKNOWN: SurfaceId = SurfaceId(9);
const ORIGIN: OutputPoint = OutputPoint { x: 100, y: 200 };

fn rect(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

fn srect(left: u16, top: u16, right: u16, bottom: u16) -> SurfaceRect {
    SurfaceRect::new(left, top, right, bottom).expect("a valid rectangle")
}

fn create(surface_id: u16, width: u16, height: u16) -> GfxPdu {
    GfxPdu::CreateSurface(CreateSurfacePdu {
        surface_id,
        width,
        height,
        pixel_format: PixelFormat::XRgb,
    })
}

fn map(surface_id: u16, x: u32, y: u32) -> GfxPdu {
    GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
        surface_id,
        output_origin_x: x,
        output_origin_y: y,
    })
}

fn wire1(surface_id: u16, codec_id: Codec1Type, destination: ExclusiveRectangle) -> GfxPdu {
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id,
        codec_id,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: destination,
        bitmap_data: vec![1, 2, 3],
    })
}

fn fill(surface_id: u16, rectangles: Vec<ExclusiveRectangle>) -> GfxPdu {
    GfxPdu::SolidFill(SolidFillPdu {
        surface_id,
        fill_pixel: Color {
            b: 1,
            g: 2,
            r: 3,
            xa: 0,
        },
        rectangles,
    })
}

fn copy(source: u16, destination: u16, from: ExclusiveRectangle, to: &[(u16, u16)]) -> GfxPdu {
    GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
        source_surface_id: source,
        destination_surface_id: destination,
        source_rectangle: from,
        destination_points: points(to),
    })
}

fn store(surface_id: u16, cache_slot: u16, source: ExclusiveRectangle) -> GfxPdu {
    GfxPdu::SurfaceToCache(SurfaceToCachePdu {
        surface_id,
        cache_key: 0x0102_0304,
        cache_slot,
        source_rectangle: source,
    })
}

fn paste(cache_slot: u16, surface_id: u16, to: &[(u16, u16)]) -> GfxPdu {
    GfxPdu::CacheToSurface(CacheToSurfacePdu {
        cache_slot,
        surface_id,
        destination_points: points(to),
    })
}

fn points(to: &[(u16, u16)]) -> Vec<Point> {
    to.iter().map(|&(x, y)| Point { x, y }).collect()
}

fn reset() -> GfxPdu {
    GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: 640,
        height: 480,
        monitors: Vec::new(),
    })
}

fn delete(surface_id: u16) -> GfxPdu {
    GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id })
}

fn evict(cache_slot: u16) -> GfxPdu {
    GfxPdu::EvictCacheEntry(EvictCacheEntryPdu { cache_slot })
}

/// Surfaces 1 and 2 as described at the top.
fn session() -> HeldRegions {
    let mut held = HeldRegions::default();
    for pdu in [create(1, 64, 48), create(2, 32, 32), map(1, 100, 200)] {
        held.apply(&pdu);
    }
    held
}

fn writes(surface: SurfaceId, rects: Vec<SurfaceRect>) -> Effect {
    Effect::Writes(Write { surface, rects })
}

fn reads(surface: SurfaceId, area: Area) -> Read {
    Read { surface, area }
}

fn pixels(rects: &[SurfaceRect]) -> BTreeSet<(u16, u16)> {
    rects
        .iter()
        .flat_map(|r| {
            (r.top()..r.bottom()).flat_map(move |y| (r.left()..r.right()).map(move |x| (x, y)))
        })
        .collect()
}

fn held_pixels(held: &HeldRegions, surface: SurfaceId) -> BTreeSet<(u16, u16)> {
    held.region(surface)
        .map(|region| pixels(region.rects()))
        .unwrap_or_default()
}

// --- What each command does ---

#[test]
fn wire_to_surface1_of_a_codec_that_paints_its_destination_writes_it() {
    let held = session();
    for codec in [
        Codec1Type::Uncompressed,
        Codec1Type::Planar,
        Codec1Type::ClearCodec,
    ] {
        assert_eq!(
            held.effect(&wire1(1, codec, rect(2, 3, 12, 13))),
            writes(ONE, vec![srect(2, 3, 12, 13)]),
            "{codec:?}"
        );
    }
}

#[test]
fn wire_to_surface1_whose_pixels_are_not_known_here_writes_within_its_destination() {
    let held = session();
    for codec in [Codec1Type::RemoteFx, Codec1Type::Alpha] {
        assert_eq!(
            held.effect(&wire1(1, codec, rect(2, 3, 12, 13))),
            Effect::WritesWithin(reads(ONE, Area::Rect(srect(2, 3, 12, 13)))),
            "{codec:?}"
        );
    }
}

/// Upstream paints each region rectangle of an H.264 update clipped only to
/// the surface and the picture, not to the destination rectangle
/// (`decode_avc420`; `decode_avc444` never sees the destination).
#[test]
fn an_h264_update_forwarded_to_upstream_writes_within_the_whole_surface() {
    let held = session();
    for codec in [Codec1Type::Avc420, Codec1Type::Avc444, Codec1Type::Avc444v2] {
        assert_eq!(
            held.effect(&wire1(1, codec, rect(2, 3, 12, 13))),
            Effect::WritesWithin(reads(ONE, Area::Whole)),
            "{codec:?}"
        );
        // A destination outside the surface does not stop the regions.
        assert_eq!(
            held.effect(&wire1(1, codec, rect(70, 50, 80, 60))),
            Effect::WritesWithin(reads(ONE, Area::Whole)),
            "{codec:?}"
        );
        // An inverted destination is refused by upstream.
        assert_eq!(
            held.effect(&wire1(1, codec, rect(9, 0, 4, 4))),
            Effect::Nothing,
            "{codec:?}"
        );
    }
}

#[test]
fn held_pixels_outside_an_h264_destination_are_paid_back_first() {
    let mut held = session();
    held.hold(ONE, &[srect(40, 30, 50, 40)]);
    for codec in [Codec1Type::Avc420, Codec1Type::Avc444, Codec1Type::Avc444v2] {
        let update = wire1(1, codec, rect(0, 0, 8, 8));
        assert_eq!(
            held.pay_back_first(&held.effect(&update)),
            vec![ONE],
            "{codec:?}"
        );
    }
}

#[test]
fn wire_to_surface1_destinations_are_clipped_to_the_surface() {
    let held = session();
    let effect = |destination| held.effect(&wire1(1, Codec1Type::Planar, destination));
    assert_eq!(
        effect(rect(60, 40, 80, 60)),
        writes(ONE, vec![srect(60, 40, 64, 48)])
    );
    assert_eq!(effect(rect(64, 0, 70, 10)), Effect::Nothing);
    assert_eq!(effect(rect(5, 5, 5, 9)), Effect::Nothing);
    assert_eq!(effect(rect(9, 5, 5, 9)), Effect::Nothing);
    assert_eq!(
        held.effect(&wire1(9, Codec1Type::Planar, rect(0, 0, 4, 4))),
        Effect::Nothing
    );
    assert_eq!(
        held.effect(&wire1(1, Codec1Type::RemoteFx, rect(70, 0, 80, 4))),
        Effect::Nothing
    );
}

#[test]
fn wire_to_surface2_writes_within_the_whole_surface() {
    let held = session();
    let progressive = |surface_id| {
        GfxPdu::WireToSurface2(WireToSurface2Pdu {
            surface_id,
            codec_id: Codec2Type::RemoteFxProgressive,
            codec_context_id: 7,
            pixel_format: PixelFormat::XRgb,
            bitmap_data: vec![1, 2, 3],
        })
    };
    assert_eq!(
        held.effect(&progressive(1)),
        Effect::WritesWithin(reads(ONE, Area::Whole))
    );
    assert_eq!(held.effect(&progressive(9)), Effect::Nothing);
}

#[test]
fn solid_fill_writes_each_rectangle_inside_the_surface() {
    let held = session();
    let pdu = fill(
        1,
        vec![
            rect(0, 0, 4, 4),
            rect(10, 20, 14, 30),
            rect(60, 44, 70, 50),
            rect(64, 48, 70, 50),
            rect(3, 3, 3, 8),
        ],
    );
    assert_eq!(
        held.effect(&pdu),
        writes(
            ONE,
            vec![
                srect(0, 0, 4, 4),
                srect(10, 20, 14, 30),
                srect(60, 44, 64, 48)
            ]
        )
    );
    assert_eq!(
        held.effect(&fill(1, vec![rect(70, 0, 80, 4)])),
        Effect::Nothing
    );
    assert_eq!(
        held.effect(&fill(9, vec![rect(0, 0, 4, 4)])),
        Effect::Nothing
    );
}

#[test]
fn surface_to_surface_within_one_surface_reads_the_source_and_writes_each_point() {
    let held = session();
    assert_eq!(
        held.effect(&copy(1, 1, rect(0, 0, 10, 10), &[(20, 20), (60, 40)])),
        Effect::Copies {
            read: reads(ONE, Area::Rect(srect(0, 0, 10, 10))),
            write: Write {
                surface: ONE,
                rects: vec![srect(20, 20, 30, 30), srect(60, 40, 64, 48)],
            },
        }
    );
}

#[test]
fn surface_to_surface_between_two_surfaces_reads_one_and_writes_the_other() {
    let held = session();
    assert_eq!(
        held.effect(&copy(
            1,
            2,
            rect(5, 5, 15, 25),
            &[(0, 0), (30, 30), (40, 0)]
        )),
        Effect::Copies {
            read: reads(ONE, Area::Rect(srect(5, 5, 15, 25))),
            write: Write {
                surface: TWO,
                rects: vec![srect(0, 0, 10, 20), srect(30, 30, 32, 32)],
            },
        }
    );
}

#[test]
fn surface_to_surface_copies_only_the_source_inside_its_surface_as_upstream() {
    let held = session();
    // Upstream clamps the tile to the source surface (`compositor.rs`,
    // `surface_to_surface`): 4x8 pixels here, not 10x10.
    assert_eq!(
        held.effect(&copy(1, 2, rect(60, 40, 70, 50), &[(0, 0)])),
        Effect::Copies {
            read: reads(ONE, Area::Rect(srect(60, 40, 64, 48))),
            write: Write {
                surface: TWO,
                rects: vec![srect(0, 0, 4, 8)],
            },
        }
    );
    assert_eq!(
        held.effect(&copy(1, 2, rect(64, 0, 70, 4), &[(0, 0)])),
        Effect::Nothing
    );
    assert_eq!(
        held.effect(&copy(1, 2, rect(4, 4, 4, 9), &[(0, 0)])),
        Effect::Nothing
    );
    assert_eq!(
        held.effect(&copy(1, 2, rect(9, 4, 4, 9), &[(0, 0)])),
        Effect::Nothing
    );
    assert_eq!(
        held.effect(&copy(9, 1, rect(0, 0, 4, 4), &[(0, 0)])),
        Effect::Nothing
    );
    assert_eq!(
        held.effect(&copy(1, 9, rect(0, 0, 4, 4), &[(0, 0)])),
        Effect::Nothing
    );
}

#[test]
fn surface_to_cache_reads_the_source_and_cache_to_surface_writes_its_size_at_each_point() {
    let mut held = session();
    let stored = store(1, 5, rect(10, 10, 26, 18));
    assert_eq!(
        held.effect(&stored),
        Effect::Reads(reads(ONE, Area::Rect(srect(10, 10, 26, 18))))
    );
    held.apply(&stored);
    assert_eq!(
        held.effect(&paste(5, 2, &[(0, 0), (8, 20), (30, 31)])),
        writes(
            TWO,
            vec![
                srect(0, 0, 16, 8),
                srect(8, 20, 24, 28),
                srect(30, 31, 32, 32)
            ]
        )
    );
    assert_eq!(held.effect(&paste(5, 9, &[(0, 0)])), Effect::Nothing);
}

#[test]
fn surface_to_cache_stores_the_size_upstream_clamps_to() {
    let mut held = session();
    held.apply(&store(1, 5, rect(60, 40, 80, 60)));
    assert_eq!(
        held.effect(&paste(5, 1, &[(0, 0)])),
        writes(ONE, vec![srect(0, 0, 4, 8)])
    );
    // An empty source leaves the slot as it was (upstream returns early).
    held.apply(&store(1, 5, rect(70, 0, 80, 10)));
    assert_eq!(
        held.effect(&store(1, 5, rect(70, 0, 80, 10))),
        Effect::Nothing
    );
    assert_eq!(
        held.effect(&paste(5, 1, &[(0, 0)])),
        writes(ONE, vec![srect(0, 0, 4, 8)])
    );
    assert_eq!(held.effect(&store(9, 5, rect(0, 0, 4, 4))), Effect::Nothing);
}

#[test]
fn cache_to_surface_of_a_slot_of_unknown_size_writes_within_the_whole_surface() {
    let held = session();
    assert_eq!(
        held.effect(&paste(6, 1, &[(0, 0)])),
        Effect::WritesWithin(reads(ONE, Area::Whole))
    );
}

#[test]
fn evicting_a_slot_forgets_its_size() {
    let mut held = session();
    held.apply(&store(1, 5, rect(0, 0, 8, 8)));
    assert_eq!(held.effect(&evict(5)), Effect::Nothing);
    held.apply(&evict(5));
    assert_eq!(
        held.effect(&paste(5, 1, &[(0, 0)])),
        Effect::WritesWithin(reads(ONE, Area::Whole))
    );
}

#[test]
fn a_cache_import_forgets_the_sizes_of_the_slots_it_fills() {
    let mut held = session();
    held.apply(&store(1, 5, rect(0, 0, 8, 8)));
    held.apply(&store(1, 6, rect(0, 0, 8, 8)));
    let reply = GfxPdu::CacheImportReply(CacheImportReplyPdu {
        cache_slots: vec![5],
    });
    assert_eq!(held.effect(&reply), Effect::Nothing);
    held.apply(&reply);
    assert_eq!(
        held.effect(&paste(5, 1, &[(0, 0)])),
        Effect::WritesWithin(reads(ONE, Area::Whole))
    );
    assert_eq!(
        held.effect(&paste(6, 1, &[(0, 0)])),
        writes(ONE, vec![srect(0, 0, 8, 8)])
    );
}

#[test]
fn the_cache_survives_a_graphics_reset_as_upstream_keeps_it() {
    let mut held = session();
    held.apply(&store(1, 5, rect(0, 0, 8, 8)));
    held.apply(&reset());
    held.apply(&create(1, 64, 48));
    assert_eq!(
        held.effect(&paste(5, 1, &[(0, 0)])),
        writes(ONE, vec![srect(0, 0, 8, 8)])
    );
}

#[test]
fn delete_create_and_reset_empty_surfaces() {
    let held = session();
    assert_eq!(
        held.effect(&delete(1)),
        Effect::Empties(Emptied::Surface(ONE))
    );
    assert_eq!(held.effect(&delete(9)), Effect::Nothing);
    assert_eq!(
        held.effect(&create(1, 10, 10)),
        Effect::Empties(Emptied::Surface(ONE))
    );
    assert_eq!(
        held.effect(&create(3, 10, 10)),
        Effect::Empties(Emptied::Surface(SurfaceId(3)))
    );
    // Upstream ignores a surface without area (`handle_create_surface`).
    assert_eq!(held.effect(&create(1, 0, 10)), Effect::Nothing);
    assert_eq!(held.effect(&reset()), Effect::Empties(Emptied::All));
}

#[test]
fn every_mapping_reads_the_whole_surface() {
    let held = session();
    let mappings = |surface_id| {
        [
            map(surface_id, 5, 6),
            GfxPdu::MapSurfaceToScaledOutput(MapSurfaceToScaledOutputPdu {
                surface_id,
                output_origin_x: 5,
                output_origin_y: 6,
                target_width: 128,
                target_height: 96,
            }),
            GfxPdu::MapSurfaceToWindow(MapSurfaceToWindowPdu {
                surface_id,
                window_id: 77,
                mapped_width: 64,
                mapped_height: 48,
            }),
            GfxPdu::MapSurfaceToScaledWindow(MapSurfaceToScaledWindowPdu {
                surface_id,
                window_id: 77,
                mapped_width: 64,
                mapped_height: 48,
                target_width: 128,
                target_height: 96,
            }),
        ]
    };
    for pdu in mappings(1) {
        assert_eq!(
            held.effect(&pdu),
            Effect::Reads(reads(ONE, Area::Whole)),
            "{pdu:?}"
        );
    }
    for pdu in mappings(9) {
        assert_eq!(held.effect(&pdu), Effect::Nothing, "{pdu:?}");
    }
}

#[test]
fn frame_markers_capabilities_and_the_rest_do_nothing() {
    let held = session();
    let others = [
        GfxPdu::StartFrame(StartFramePdu {
            timestamp: Timestamp {
                milliseconds: 0,
                seconds: 0,
                minutes: 0,
                hours: 0,
            },
            frame_id: 1,
        }),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }),
        GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
            queue_depth: QueueDepth::Unavailable,
            frame_id: 1,
            total_frames_decoded: 1,
        }),
        GfxPdu::QoeFrameAcknowledge(QoeFrameAcknowledgePdu {
            frame_id: 1,
            timestamp: 0,
            time_diff_se: 0,
            time_diff_dr: 0,
        }),
        GfxPdu::CacheImportOffer(CacheImportOfferPdu {
            cache_entries: vec![CacheEntryMetadata {
                cache_key: 1,
                bitmap_len: 16,
            }],
        }),
        GfxPdu::CacheImportReply(CacheImportReplyPdu {
            cache_slots: vec![1],
        }),
        GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu(Vec::new())),
        GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(RawCapabilitySet {
            version: CapabilityVersion(0x000A_0700),
            data: vec![0; 4],
        })),
        GfxPdu::DeleteEncodingContext(DeleteEncodingContextPdu {
            surface_id: 1,
            codec_context_id: 7,
        }),
        evict(1),
    ];
    for pdu in others {
        assert_eq!(held.effect(&pdu), Effect::Nothing, "{pdu:?}");
    }
}

// --- Sequences ---

#[test]
fn a_writer_over_half_of_the_held_area_leaves_the_other_half() {
    let mut held = session();
    held.hold(ONE, &[srect(0, 0, 20, 10)]);
    let fill_left = fill(1, vec![rect(0, 0, 10, 10)]);
    assert_eq!(held.pay_back_first(&held.effect(&fill_left)), Vec::new());
    held.apply(&fill_left);
    assert_eq!(held_pixels(&held, ONE), pixels(&[srect(10, 0, 20, 10)]));
}

#[test]
fn a_reader_of_the_held_area_pays_it_all_back_first() {
    let mut held = session();
    held.hold(ONE, &[srect(0, 0, 20, 10)]);
    held.apply(&fill(1, vec![rect(0, 0, 10, 10)]));
    let scroll = copy(1, 1, rect(15, 0, 16, 1), &[(40, 40)]);
    assert_eq!(held.pay_back_first(&held.effect(&scroll)), vec![ONE]);
    held.paid_back(ONE);
    assert!(held.region(ONE).is_some_and(Region::is_empty));
    assert_eq!(held.read_backs(), 1);
    assert_eq!(held.pay_back_first(&held.effect(&scroll)), Vec::new());
}

#[test]
fn a_reader_beside_the_held_area_needs_nothing() {
    let mut held = session();
    held.hold(ONE, &[srect(0, 0, 20, 10)]);
    for pdu in [
        store(1, 5, rect(30, 30, 40, 40)),
        copy(1, 2, rect(20, 0, 30, 10), &[(0, 0)]),
    ] {
        assert_eq!(
            held.pay_back_first(&held.effect(&pdu)),
            Vec::new(),
            "{pdu:?}"
        );
    }
    let to_cache = store(1, 5, rect(19, 9, 21, 11));
    assert_eq!(held.pay_back_first(&held.effect(&to_cache)), vec![ONE]);
}

#[test]
fn a_copy_onto_the_held_area_from_elsewhere_shrinks_it() {
    let mut held = session();
    held.hold(ONE, &[srect(0, 0, 20, 10)]);
    let onto = copy(2, 1, rect(0, 0, 10, 10), &[(10, 0)]);
    assert_eq!(held.pay_back_first(&held.effect(&onto)), Vec::new());
    held.apply(&onto);
    assert_eq!(held_pixels(&held, ONE), pixels(&[srect(0, 0, 10, 10)]));
}

#[test]
fn a_paste_onto_the_held_area_shrinks_it_by_the_slot_size() {
    let mut held = session();
    held.apply(&store(2, 3, rect(0, 0, 5, 5)));
    held.hold(ONE, &[srect(0, 0, 20, 10)]);
    held.apply(&paste(3, 1, &[(0, 0), (15, 5)]));
    let expected: BTreeSet<_> = pixels(&[srect(0, 0, 20, 10)])
        .difference(&pixels(&[srect(0, 0, 5, 5), srect(15, 5, 20, 10)]))
        .copied()
        .collect();
    assert_eq!(held_pixels(&held, ONE), expected);
}

#[test]
fn a_writer_within_an_unknown_area_pays_back_and_subtracts_nothing() {
    let mut held = session();
    held.hold(ONE, &[srect(0, 0, 20, 10)]);
    let remotefx = wire1(1, Codec1Type::RemoteFx, rect(30, 30, 40, 40));
    assert_eq!(held.pay_back_first(&held.effect(&remotefx)), Vec::new());
    let over = wire1(1, Codec1Type::RemoteFx, rect(0, 0, 10, 10));
    assert_eq!(held.pay_back_first(&held.effect(&over)), vec![ONE]);
    held.apply(&over);
    assert_eq!(held_pixels(&held, ONE), pixels(&[srect(0, 0, 20, 10)]));
    assert_eq!(
        held.pay_back_first(&held.effect(&paste(6, 1, &[(40, 40)]))),
        vec![ONE]
    );
}

#[test]
fn mapping_a_surface_with_held_pixels_pays_them_back_first() {
    let mut held = session();
    held.hold(ONE, &[srect(0, 0, 4, 4)]);
    assert_eq!(held.pay_back_first(&held.effect(&map(1, 0, 0))), vec![ONE]);
    assert_eq!(held.pay_back_first(&held.effect(&map(2, 0, 0))), Vec::new());
}

#[test]
fn an_unrecognized_command_pays_back_every_surface() {
    let mut held = session();
    held.apply(&map(2, 0, 0));
    held.hold(ONE, &[srect(0, 0, 4, 4)]);
    held.hold(TWO, &[srect(0, 0, 4, 4)]);
    assert_eq!(held.pay_back_first(&Effect::Unrecognized), vec![ONE, TWO]);
}

#[test]
fn delete_empties_the_surface_and_forgets_it() {
    let mut held = session();
    held.hold(ONE, &[srect(0, 0, 4, 4)]);
    held.apply(&delete(1));
    assert!(held.region(ONE).is_none());
    assert_eq!(held.held().count(), 0);
}

#[test]
fn create_over_an_existing_surface_empties_and_unmaps_it() {
    let mut held = session();
    held.hold(ONE, &[srect(0, 0, 4, 4)]);
    held.apply(&create(1, 64, 48));
    assert!(held.region(ONE).is_some_and(Region::is_empty));
    assert_eq!(
        held.eligibility(ONE, GpuPicture::Present),
        Eligibility::Ineligible(Ineligible::NotMapped)
    );
    // A surface without area is ignored, as upstream does.
    held.hold(ONE, &[srect(0, 0, 4, 4)]);
    held.apply(&create(1, 0, 0));
    assert_eq!(held_pixels(&held, ONE), pixels(&[srect(0, 0, 4, 4)]));
}

#[test]
fn reset_empties_every_surface() {
    let mut held = session();
    held.hold(ONE, &[srect(0, 0, 4, 4)]);
    held.hold(TWO, &[srect(0, 0, 4, 4)]);
    held.apply(&reset());
    assert!(held.region(ONE).is_none());
    assert!(held.region(TWO).is_none());
    assert_eq!(held.held().count(), 0);
}

#[test]
fn a_protocol_reset_forgets_surfaces_and_the_cache() {
    let mut held = session();
    held.apply(&store(1, 5, rect(0, 0, 8, 8)));
    held.hold(ONE, &[srect(0, 0, 4, 4)]);
    held.reset_protocol();
    assert!(held.region(ONE).is_none());
    held.apply(&create(1, 64, 48));
    assert_eq!(
        held.effect(&paste(5, 1, &[(0, 0)])),
        Effect::WritesWithin(reads(ONE, Area::Whole))
    );
}

#[test]
fn hold_clips_to_the_surface_and_ignores_unknown_surfaces() {
    let mut held = session();
    held.hold(
        ONE,
        &[
            srect(60, 40, 70, 50),
            srect(64, 0, 70, 4),
            srect(2, 2, 2, 9),
        ],
    );
    assert_eq!(held_pixels(&held, ONE), pixels(&[srect(60, 40, 64, 48)]));
    held.hold(UNKNOWN, &[srect(0, 0, 4, 4)]);
    assert!(held.region(UNKNOWN).is_none());
    assert_eq!(
        held.pay_back_first(&Effect::Reads(reads(UNKNOWN, Area::Whole))),
        Vec::new()
    );
}

#[test]
fn held_lists_only_surfaces_with_held_pixels() {
    let mut held = session();
    held.hold(TWO, &[srect(0, 0, 4, 4)]);
    let listed: Vec<SurfaceId> = held.held().map(|(surface, _)| surface).collect();
    assert_eq!(listed, vec![TWO]);
}

#[test]
fn paying_back_nothing_is_not_a_read_back() {
    let mut held = session();
    held.paid_back(ONE);
    held.paid_back(UNKNOWN);
    assert_eq!(held.read_backs(), 0);
}

// --- Eligibility ---

#[test]
fn a_surface_mapped_unscaled_to_the_output_is_eligible_at_its_origin() {
    let held = session();
    assert_eq!(
        held.eligibility(ONE, GpuPicture::Present),
        Eligibility::Eligible { origin: ORIGIN }
    );
}

#[test]
fn without_a_gpu_picture_nothing_is_eligible() {
    let held = session();
    assert_eq!(
        held.eligibility(ONE, GpuPicture::Absent),
        Eligibility::Ineligible(Ineligible::NoGpuPicture)
    );
}

#[test]
fn an_unmapped_or_unknown_surface_is_not_eligible() {
    let held = session();
    assert_eq!(
        held.eligibility(TWO, GpuPicture::Present),
        Eligibility::Ineligible(Ineligible::NotMapped)
    );
    assert_eq!(
        held.eligibility(UNKNOWN, GpuPicture::Present),
        Eligibility::Ineligible(Ineligible::UnknownSurface)
    );
}

#[test]
fn a_scaled_mapping_is_not_eligible() {
    let mut held = session();
    held.apply(&GfxPdu::MapSurfaceToScaledOutput(
        MapSurfaceToScaledOutputPdu {
            surface_id: 1,
            output_origin_x: 0,
            output_origin_y: 0,
            target_width: 128,
            target_height: 96,
        },
    ));
    assert_eq!(
        held.eligibility(ONE, GpuPicture::Present),
        Eligibility::Ineligible(Ineligible::MappedScaled)
    );
}

#[test]
fn a_window_mapping_is_not_eligible() {
    let mut held = session();
    held.apply(&GfxPdu::MapSurfaceToWindow(MapSurfaceToWindowPdu {
        surface_id: 1,
        window_id: 77,
        mapped_width: 64,
        mapped_height: 48,
    }));
    assert_eq!(
        held.eligibility(ONE, GpuPicture::Present),
        Eligibility::Ineligible(Ineligible::MappedToWindow)
    );
    held.apply(&GfxPdu::MapSurfaceToScaledWindow(
        MapSurfaceToScaledWindowPdu {
            surface_id: 2,
            window_id: 78,
            mapped_width: 32,
            mapped_height: 32,
            target_width: 64,
            target_height: 64,
        },
    ));
    assert_eq!(
        held.eligibility(TWO, GpuPicture::Present),
        Eligibility::Ineligible(Ineligible::MappedToWindow)
    );
}

#[test]
fn a_later_mapping_replaces_an_earlier_one() {
    let mut held = session();
    held.apply(&GfxPdu::MapSurfaceToWindow(MapSurfaceToWindowPdu {
        surface_id: 1,
        window_id: 77,
        mapped_width: 64,
        mapped_height: 48,
    }));
    held.apply(&map(1, 7, 8));
    assert_eq!(
        held.eligibility(ONE, GpuPicture::Present),
        Eligibility::Eligible {
            origin: OutputPoint { x: 7, y: 8 }
        }
    );
}

#[test]
fn read_backs_up_to_the_limit_stay_eligible_and_one_more_does_not() {
    let mut held = session();
    held.read_backs = MAX_READ_BACKS;
    assert_eq!(
        held.eligibility(ONE, GpuPicture::Present),
        Eligibility::Eligible { origin: ORIGIN }
    );
    held.hold(ONE, &[srect(0, 0, 4, 4)]);
    held.paid_back(ONE);
    assert_eq!(held.read_backs(), MAX_READ_BACKS + 1);
    assert_eq!(
        held.eligibility(ONE, GpuPicture::Present),
        Eligibility::Ineligible(Ineligible::TooManyReadBacks)
    );
}

/// LeftGpu, then NoGpuPicture, then TooManyReadBacks, then UnknownSurface,
/// then the mapping: each pair below has the earlier reason win.
#[test]
fn the_first_reason_that_applies_is_given() {
    let ineligible = |held: &HeldRegions, surface, picture| match held.eligibility(surface, picture)
    {
        Eligibility::Ineligible(why) => why,
        Eligibility::Eligible { origin } => panic!("eligible at {origin:?}"),
    };
    let mut held = session();
    held.read_backs = MAX_READ_BACKS + 1;
    assert_eq!(
        ineligible(&held, TWO, GpuPicture::Present),
        Ineligible::TooManyReadBacks
    );
    assert_eq!(
        ineligible(&held, UNKNOWN, GpuPicture::Present),
        Ineligible::TooManyReadBacks
    );
    assert_eq!(
        ineligible(&held, ONE, GpuPicture::Absent),
        Ineligible::NoGpuPicture
    );
    held.leave_gpu();
    assert_eq!(
        ineligible(&held, ONE, GpuPicture::Absent),
        Ineligible::LeftGpu
    );
    let fresh = session();
    assert_eq!(
        ineligible(&fresh, UNKNOWN, GpuPicture::Present),
        Ineligible::UnknownSurface
    );
    assert_eq!(
        ineligible(&fresh, TWO, GpuPicture::Present),
        Ineligible::NotMapped
    );
}

#[test]
fn after_leaving_the_gpu_nothing_is_eligible() {
    let mut held = session();
    held.leave_gpu();
    assert_eq!(
        held.eligibility(ONE, GpuPicture::Present),
        Eligibility::Ineligible(Ineligible::LeftGpu)
    );
    held.apply(&reset());
    held.apply(&create(1, 64, 48));
    held.apply(&map(1, 0, 0));
    assert_eq!(
        held.eligibility(ONE, GpuPicture::Present),
        Eligibility::Ineligible(Ineligible::LeftGpu)
    );
}

fn out(left: u32, top: u32, right: u32, bottom: u32) -> OutputRect {
    OutputRect::new(left, top, right, bottom).expect("a valid rectangle")
}

fn scaled(surface_id: u16, x: u32, y: u32, width: u32, height: u32) -> GfxPdu {
    GfxPdu::MapSurfaceToScaledOutput(MapSurfaceToScaledOutputPdu {
        surface_id,
        output_origin_x: x,
        output_origin_y: y,
        target_width: width,
        target_height: height,
    })
}

// Task 3.7: a surface's output area is its rectangle at its origin, or the
// rectangle it is scaled into; one not on the output has none.
#[test]
fn a_surface_on_the_output_has_an_output_area() {
    let mut held = session();
    assert_eq!(held.output_area(ONE), Some(out(100, 200, 164, 248)));
    assert_eq!(held.output_area(TWO), None, "not mapped");
    assert_eq!(held.output_area(UNKNOWN), None);
    held.apply(&scaled(2, 10, 20, 50, 60));
    assert_eq!(held.output_area(TWO), Some(out(10, 20, 60, 80)));
    held.apply(&GfxPdu::MapSurfaceToWindow(MapSurfaceToWindowPdu {
        surface_id: 2,
        window_id: 5,
        mapped_width: 32,
        mapped_height: 32,
    }));
    assert_eq!(held.output_area(TWO), None, "in a window");
}

// Task 3.7: surfaces whose output areas share a pixel share the output;
// touching edges and surfaces off the output do not.
#[test]
fn surfaces_whose_output_areas_overlap_share_the_output() {
    let mut held = session();
    assert!(!held.shares_output(ONE), "the other surface is not mapped");
    held.apply(&map(2, 164, 200));
    assert!(!held.shares_output(ONE), "edges touch");
    assert!(!held.shares_output(TWO));
    held.apply(&map(2, 163, 247));
    assert!(held.shares_output(ONE));
    assert!(held.shares_output(TWO));
    held.apply(&scaled(2, 0, 0, 100, 200));
    assert!(!held.shares_output(ONE), "scaled beside it");
    held.apply(&scaled(2, 0, 0, 101, 201));
    assert!(held.shares_output(ONE), "scaled over its corner");
    assert!(!held.shares_output(UNKNOWN));
}

// Task 3.7: a mapping gives its surface an output area; the other surfaces
// whose held pixels lie there are paid back first, those whose held pixels
// lie elsewhere are not, and the mapped surface itself is a reader of its
// own (`pay_back_first`).
#[test]
fn a_mapping_over_held_pixels_of_another_surface_names_that_surface() {
    let mut held = session();
    held.apply(&map(2, 0, 0));
    held.hold(ONE, &[srect(10, 10, 20, 20)]);
    held.hold(TWO, &[srect(0, 0, 4, 4)]);
    // Surface 1's held pixels are at (110, 210)..(120, 220).
    let over = map(2, 100, 200);
    assert_eq!(
        held.mapped_area(&over),
        Some((TWO, out(100, 200, 132, 232)))
    );
    assert_eq!(held.covered_by_mapping(&over), vec![ONE]);
    assert_eq!(held.covered_by_mapping(&map(2, 120, 220)), Vec::new());
    assert_eq!(held.covered_by_mapping(&map(2, 89, 179)), vec![ONE]);
    assert_eq!(held.covered_by_mapping(&map(2, 88, 178)), Vec::new());
    assert_eq!(
        held.covered_by_mapping(&scaled(2, 115, 215, 1, 1)),
        vec![ONE]
    );
    assert_eq!(
        held.mapped_area(&scaled(2, 115, 215, 1, 1)),
        Some((TWO, out(115, 215, 116, 216)))
    );
    // Surface 1 moved over surface 2's held pixels; the mapped surface's own
    // held pixels never count; an unknown surface, other commands.
    assert_eq!(held.covered_by_mapping(&map(1, 0, 0)), vec![TWO]);
    assert_eq!(held.covered_by_mapping(&map(1, 105, 205)), Vec::new());
    assert_eq!(held.covered_by_mapping(&map(9, 100, 200)), Vec::new());
    assert_eq!(held.mapped_area(&map(9, 100, 200)), None);
    assert_eq!(held.covered_by_mapping(&reset()), Vec::new());
    assert_eq!(held.mapped_area(&delete(1)), None);
}

// Task 3.7: the held pixels of the output are those of surfaces mapped
// unscaled, at their origins.
#[test]
fn the_placed_held_regions_are_those_of_surfaces_on_the_output() {
    let mut held = session();
    held.hold(ONE, &[srect(0, 0, 4, 4)]);
    held.hold(TWO, &[srect(0, 0, 4, 4)]);
    let placed: Vec<_> = held
        .placed()
        .map(|(surface, origin, region)| (surface, origin, pixels(region.rects())))
        .collect();
    assert_eq!(
        placed,
        vec![(ONE, ORIGIN, pixels(&[srect(0, 0, 4, 4)]))],
        "surface 2 is not mapped"
    );
    assert_eq!(
        placed_rect(ORIGIN, srect(1, 2, 3, 4)),
        Some(out(101, 202, 103, 204))
    );
    assert!(meets(out(0, 0, 2, 2), out(1, 1, 3, 3)));
    assert!(!meets(out(0, 0, 2, 2), out(2, 0, 3, 3)));
}
