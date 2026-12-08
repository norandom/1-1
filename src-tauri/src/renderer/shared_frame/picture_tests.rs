//! Pictures and the held region in the frame store (spec rdp-h264-zero-copy,
//! task 3.3): written with the pending damage in one section, taken with it
//! in one step.

use std::thread;

use super::*;
use crate::renderer::native_layer::Wake;
use crate::renderer::picture::{
    Avc420Op, Avc444Op, Avc444Release, Avc444Start, Avc444View, OutputPoint, OutputRect, Picture,
    PictureOp, SurfaceId, SurfaceRect,
};
use crate::renderer::region::{OutputRegion, Region};
use crate::renderer::session_picture::testing::{FakeSurface, avc420};
use crate::renderer::yuv::{Chroma, YuvFrame, YuvMatrix};

/// A picture of `width` x `height` pixels whose planes are not filled: the
/// frame store looks at the size only.
fn picture(width: u32, height: u32) -> Arc<Picture> {
    Arc::new(Picture::Planes(empty_planes(width, height)))
}

/// A decoder's surface of `width` x `height` visible pixels.
fn surface(width: u32, height: u32) -> Arc<Picture> {
    Arc::new(Picture::Surface(Box::new(FakeSurface::new(empty_planes(
        width, height,
    )))))
}

fn empty_planes(width: u32, height: u32) -> YuvFrame {
    YuvFrame {
        width,
        height,
        y: Vec::new(),
        y_stride: width,
        chroma: Chroma::Planar {
            u: Vec::new(),
            v: Vec::new(),
        },
        chroma_stride: width.div_ceil(2),
        matrix: YuvMatrix::Bt709FullRdpegfx,
    }
}

/// An operation tagged with `seq` (its one rectangle's left edge).
fn op_with(seq: u16, picture: Arc<Picture>) -> PictureOp {
    PictureOp::Avc420(Avc420Op {
        picture,
        surface_origin: OutputPoint { x: 0, y: 0 },
        rects: vec![SurfaceRect::new(seq, 0, seq + 1, 1).expect("a valid rectangle")],
    })
}

fn op(seq: u16) -> PictureOp {
    op_with(seq, picture(2, 2))
}

fn seqs(update: &Update) -> Vec<u16> {
    update
        .pictures
        .iter()
        .map(|op| avc420(op).rects[0].left())
        .collect()
}

/// An AVC444 update of surface 1 with a view of each picture given.
fn avc444(main: Option<Arc<Picture>>, auxiliary: Option<Arc<Picture>>) -> PictureOp {
    let view = |picture| Avc444View {
        picture,
        rects: Vec::new(),
    };
    PictureOp::Avc444(Avc444Op {
        surface_id: SurfaceId(1),
        surface: (2, 2),
        surface_origin: OutputPoint { x: 0, y: 0 },
        start: Avc444Start::Kept,
        main: main.map(view),
        auxiliary: auxiliary.map(|picture| (ironrdp_egfx::avc444::Avc444Layout::V2, view(picture))),
    })
}

// The queue counts decoded pictures, not operations (task 4.2): an AVC444
// update with both views counts two, one with one view one, and the end of
// 4:4:4 pictures none; a 4:4:4 picture handed over from the CPU counts its
// bytes.
#[test]
fn the_queue_counts_an_avc444_updates_views_and_handed_over_pictures() {
    let both = || avc444(Some(picture(2, 2)), Some(picture(2, 2)));
    let store = SharedFrame::new(4, 2);
    let half = MAX_QUEUED_PICTURES / 2;
    let ops: Vec<PictureOp> = (0..half).map(|_| both()).collect();
    assert!(store.has_room_for(&ops), "{half} updates of two views fit");
    let mut more = ops.clone();
    more.push(avc444(Some(picture(2, 2)), None));
    assert!(!store.has_room_for(&more), "one view more does not");
    let mut ends = ops;
    ends.extend((0..100).map(|_| PictureOp::Avc444Dropped(Avc444Release::Every)));
    assert!(
        store.has_room_for(&ends),
        "ends of 4:4:4 pictures count none"
    );

    // A large 4:4:4 picture handed over from the CPU counts its planes: it
    // goes into an empty queue, but not after anything else.
    let restored = PictureOp::Avc444(Avc444Op {
        start: Avc444Start::Restored(Arc::new(ironrdp_egfx::avc444::Yuv444Frame::new(4800, 4800))),
        ..match avc444(Some(picture(2, 2)), None) {
            PictureOp::Avc444(op) => op,
            _ => unreachable!("an AVC444 operation"),
        }
    });
    assert!(store.has_room_for(std::slice::from_ref(&restored)));
    let mut guard = store.begin_write();
    guard
        .push_pictures(vec![op(0)], OutputRegion::default())
        .expect("room");
    drop(guard);
    assert!(
        !store.has_room_for(&[restored]),
        "66 MiB of planes after another picture exceed the bytes"
    );
}

/// The whole frame of a store made `width` x `height`. Not asked of the
/// store: tests call it while they hold the write guard.
fn frame(width: u32, height: u32) -> OutputRect {
    OutputRect::new(0, 0, width, height).expect("a valid rectangle")
}

/// The frame of the 4 x 2 stores most tests use.
fn small() -> OutputRect {
    frame(4, 2)
}

/// The held region of the one output pixel (`x`, `y`).
fn held_pixel(frame: OutputRect, x: u32, y: u32) -> OutputRegion {
    let mut one = Region::default();
    one.add(SurfaceRect::new(0, 0, 1, 1).expect("a valid rectangle"));
    OutputRegion::from_surfaces(frame, [(OutputPoint { x, y }, &one)])
}

fn holds(held: &OutputRegion, x: u32, y: u32) -> bool {
    let pixel = OutputRect::new(x, y, x + 1, y + 1).expect("a valid rectangle");
    held.outside(pixel).is_empty()
}

/// How many pixels of the frame the region holds.
fn held_area(frame: OutputRect, held: &OutputRegion) -> u64 {
    let area = |r: &OutputRect| u64::from(r.width()) * u64::from(r.height());
    area(&frame) - held.outside(frame).iter().map(area).sum::<u64>()
}

fn generation(wake: &Wake) -> u64 {
    // Returns at once: the generation is never `u64::MAX` here.
    wake.wait(u64::MAX, Duration::ZERO)
}

#[test]
fn take_update_gives_damage_pictures_and_held_region_in_one_step() {
    let sf = SharedFrame::new(4, 2);
    let at = Instant::now();
    let mut guard = sf.begin_write();
    guard.update_rect(1, 0, 2, 1, &[7; 8], 8);
    guard
        .push_pictures(vec![op(1), op(2)], held_pixel(small(), 3, 1))
        .expect("room");
    guard.note_received(at);
    drop(guard);
    sf.mark_dirty();

    let update = sf.take_update();
    let damage = update.damage.as_ref().expect("damage");
    assert_eq!(
        (damage.x, damage.y, damage.width, damage.height),
        (1, 0, 2, 1)
    );
    assert_eq!(damage.data, vec![7; 8]);
    assert_eq!(update.received, Some(at));
    assert_eq!(seqs(&update), vec![1, 2], "arrival order");
    assert!(holds(&update.held, 3, 1));
    assert_eq!(held_area(small(), &update.held), 1);

    // Taken: the held region stays, the rest is gone.
    let again = sf.take_update();
    assert!(again.damage.is_none());
    assert!(again.received.is_none());
    assert!(again.pictures.is_empty());
    assert!(holds(&again.held, 3, 1));
}

#[test]
fn take_update_with_only_damage_keeps_the_held_region() {
    let sf = SharedFrame::new(4, 2);
    let mut guard = sf.begin_write();
    guard
        .push_pictures(Vec::new(), held_pixel(small(), 0, 1))
        .expect("an empty push always fits");
    drop(guard);
    let _ = sf.take_update();

    let mut guard = sf.begin_write();
    guard.update_rect(2, 0, 2, 1, &[3; 8], 8);
    drop(guard);
    sf.mark_dirty();

    let update = sf.take_update();
    let damage = update.damage.expect("damage");
    assert_eq!((damage.x, damage.width), (2, 2));
    assert!(update.pictures.is_empty());
    assert!(holds(&update.held, 0, 1));
    assert_eq!(held_area(small(), &update.held), 1);
}

#[test]
fn take_update_with_only_pictures_has_no_damage() {
    let sf = SharedFrame::new(4, 2);
    let mut guard = sf.begin_write();
    guard
        .push_pictures(vec![op(5)], held_pixel(small(), 2, 0))
        .expect("room");
    drop(guard);
    sf.mark_dirty();

    let update = sf.take_update();
    assert!(update.damage.is_none());
    assert_eq!(seqs(&update), vec![5]);
    assert!(holds(&update.held, 2, 0));
}

#[test]
fn take_update_with_only_a_changed_held_region() {
    let sf = SharedFrame::new(4, 2);
    let mut guard = sf.begin_write();
    guard
        .push_pictures(vec![op(1)], held_pixel(small(), 2, 0))
        .expect("room");
    drop(guard);
    let _ = sf.take_update();

    let mut guard = sf.begin_write();
    guard
        .push_pictures(Vec::new(), held_pixel(small(), 3, 1))
        .expect("an empty push always fits");
    drop(guard);

    let update = sf.take_update();
    assert!(update.damage.is_none());
    assert!(update.pictures.is_empty());
    assert!(holds(&update.held, 3, 1));
    assert!(!holds(&update.held, 2, 0), "replaced, not added");
}

#[test]
fn take_update_with_nothing_pending() {
    let sf = SharedFrame::new(4, 2);
    let update = sf.take_update();
    assert!(update.damage.is_none());
    assert!(update.received.is_none());
    assert!(update.pictures.is_empty());
    assert!(update.held.is_empty());
}

#[test]
fn take_update_takes_the_same_damage_and_time_as_take_damage_received() {
    let write = |sf: &SharedFrame, at: Instant| {
        let mut guard = sf.begin_write();
        guard.update_rect(0, 0, 2, 1, &[1; 8], 8);
        guard.update_rect(1, 1, 2, 1, &[2; 8], 8);
        guard.note_received(at);
        drop(guard);
        sf.mark_dirty();
    };
    let at = Instant::now();
    let (old, new) = (SharedFrame::new(4, 2), SharedFrame::new(4, 2));
    write(&old, at);
    write(&new, at);
    let (damage, received) = old.take_damage_received().expect("damage");
    let update = new.take_update();
    assert_eq!(update.damage, Some(damage));
    assert_eq!(update.received, received);
    assert_eq!(received, Some(at));
}

#[test]
fn the_older_calls_leave_pictures_and_held_region_for_take_update() {
    let sf = SharedFrame::new(4, 2);
    let mut guard = sf.begin_write();
    guard.update_rect(0, 0, 2, 1, &[9; 8], 8);
    guard
        .push_pictures(vec![op(1), op(2)], held_pixel(small(), 1, 1))
        .expect("room");
    drop(guard);
    sf.mark_dirty();

    let full = sf.take_full();
    assert!(full.full);
    let damage = sf.take_damage().expect("the damage is still pending");
    assert_eq!((damage.x, damage.width), (0, 2));
    assert_eq!(sf.take_damage(), None);

    let update = sf.take_update();
    assert!(update.damage.is_none(), "taken by take_damage");
    assert_eq!(seqs(&update), vec![1, 2], "not dropped");
    assert!(holds(&update.held, 1, 1));
}

#[test]
fn a_picture_only_update_keeps_its_receipt_time_for_take_update() {
    let sf = SharedFrame::new(4, 2);
    let at = Instant::now();
    let mut guard = sf.begin_write();
    guard
        .push_pictures(vec![op(1)], held_pixel(small(), 0, 0))
        .expect("room");
    guard.note_received(at);
    drop(guard);
    sf.mark_dirty();

    assert_eq!(sf.take_damage_received(), None, "no damage");
    let update = sf.take_update();
    assert_eq!(
        update.received,
        Some(at),
        "the time stayed with the picture"
    );
    assert_eq!(seqs(&update), vec![1]);
}

#[test]
fn the_writer_asks_before_pushing_and_the_queue_takes_more_after_a_take() {
    let sf = SharedFrame::new(4, 2);
    let mut seq = 0;
    while sf.has_room_for(&[op(seq)]) {
        let mut guard = sf.begin_write();
        guard
            .push_pictures(vec![op(seq)], held_pixel(small(), 0, 0))
            .expect("the frame said there was room");
        seq += 1;
        assert!(usize::from(seq) <= MAX_QUEUED_PICTURES, "bounded");
    }
    assert_eq!(usize::from(seq), MAX_QUEUED_PICTURES);

    // At the bound: refused as a whole, nothing changes, all comes back.
    let mut guard = sf.begin_write();
    let refused = guard
        .push_pictures(vec![op(100)], held_pixel(small(), 3, 1))
        .expect_err("full");
    assert_eq!(refused.ops.len(), 1);
    assert_eq!(avc420(&refused.ops[0]).rects[0].left(), 100);
    assert!(holds(&refused.held, 3, 1));
    // An empty push still replaces the held region.
    guard
        .push_pictures(Vec::new(), held_pixel(small(), 2, 1))
        .expect("an empty push always fits");
    drop(guard);

    let update = sf.take_update();
    assert_eq!(update.pictures.len(), MAX_QUEUED_PICTURES);
    assert!(holds(&update.held, 2, 1));
    assert!(
        !holds(&update.held, 3, 1),
        "the refused region was not kept"
    );

    assert!(sf.has_room_for(&[op(101)]));
    let mut guard = sf.begin_write();
    guard
        .push_pictures(vec![op(101)], held_pixel(small(), 0, 0))
        .expect("room again");
}

#[test]
fn the_byte_bound_refuses_large_pictures_once_the_queue_holds_any() {
    let sf = SharedFrame::new(4, 2);
    // About 96 MiB of planes: above the byte bound, yet an empty queue
    // takes it, or such a session could never use the GPU.
    let huge = || op_with(1, picture(8192, 8192));
    assert!(sf.has_room_for(&[huge()]));
    let mut guard = sf.begin_write();
    guard
        .push_pictures(vec![huge()], held_pixel(small(), 0, 0))
        .expect("an empty queue takes one large update");
    assert!(
        guard
            .push_pictures(vec![op(2)], OutputRegion::default())
            .is_err()
    );
    drop(guard);
    assert!(!sf.has_room_for(&[op(2)]));

    let _ = sf.take_update();
    // Two pictures that fit alone but not together.
    let half = || op_with(3, picture(4096, 4096)); // about 24 MiB each
    let mut guard = sf.begin_write();
    guard
        .push_pictures(vec![half(), half()], OutputRegion::default())
        .expect("48 MiB fit");
    assert!(
        guard
            .push_pictures(vec![half()], OutputRegion::default())
            .is_err()
    );
}

/// A decoder's surface counts as the planes of its visible size (task 7.1):
/// the decoder's memory waits with it, and as much main memory when the
/// layer downloads it.
#[test]
fn a_decoder_surface_counts_as_the_planes_of_its_visible_size() {
    let sf = SharedFrame::new(4, 2);
    let half = || op_with(3, surface(4096, 4096)); // about 24 MiB each
    let mut guard = sf.begin_write();
    guard
        .push_pictures(vec![half(), half()], OutputRegion::default())
        .expect("48 MiB fit");
    assert!(
        guard
            .push_pictures(
                vec![op_with(4, picture(4096, 4096))],
                OutputRegion::default()
            )
            .is_err(),
        "planes of the same size do not fit beside them"
    );
    drop(guard);
    assert!(!sf.has_room_for(&[half()]));
    assert!(sf.has_room_for(&[op_with(5, surface(2, 2))]));
}

/// The render thread records every failed import of a session's surfaces;
/// the store keeps the first for its life, readable as often as asked (a
/// later connection's tap asks too), and says "first" once, so the render
/// thread logs once (task 7.1 review).
#[test]
fn the_first_failed_import_stays_readable_and_is_logged_once() {
    let sf = SharedFrame::new(4, 2);
    assert_eq!(sf.import_failure(), None, "nothing failed yet");
    assert_eq!(
        sf.record_import_failure(ImportError::NoHandle),
        Recorded::First
    );
    for read in 0..3 {
        assert_eq!(
            sf.import_failure(),
            Some(ImportError::NoHandle),
            "read {read}: reading keeps it"
        );
    }
    assert_eq!(
        sf.record_import_failure(ImportError::NotSupported),
        Recorded::Again,
        "logged once"
    );
    assert_eq!(
        sf.import_failure(),
        Some(ImportError::NoHandle),
        "the first stays"
    );
}

/// Lost pixels (task 7.1 review): every lost picture joins one report, the
/// rectangle around them all and their count, until the session takes it;
/// bounded whatever the count. "First" once per store, for the log.
#[test]
fn lost_pixels_join_one_report_until_the_session_takes_it() {
    let sf = SharedFrame::new(40, 30);
    assert_eq!(sf.take_lost_pixels(), None);
    let rect = |l, t, r, b| OutputRect::new(l, t, r, b).expect("a valid rectangle");
    assert_eq!(sf.note_lost_pixels(rect(4, 3, 10, 8)), Recorded::First);
    for _ in 0..1000 {
        assert_eq!(sf.note_lost_pixels(rect(20, 1, 25, 2)), Recorded::Again);
    }
    assert_eq!(
        sf.take_lost_pixels(),
        Some(LostPixels {
            around: rect(4, 1, 25, 8),
            pictures: 1001,
        })
    );
    assert_eq!(sf.take_lost_pixels(), None, "taken");
    assert_eq!(sf.note_lost_pixels(rect(0, 0, 1, 1)), Recorded::Again);
    assert_eq!(
        sf.take_lost_pixels(),
        Some(LostPixels {
            around: rect(0, 0, 1, 1),
            pictures: 1,
        })
    );
}

/// Once the render side let go of a store (task 7.1 review), its queued
/// pictures are dropped at once, a decoder surface among them goes back,
/// later pushes are dropped as they come with the held region kept, the
/// queue has no room, and a read-back gets "no renderer" at once although
/// the store's wake still rings.
#[test]
fn after_the_let_go_no_picture_stays_in_the_queue() {
    let sf = SharedFrame::new(4, 2);
    sf.set_wake(Arc::new(Wake::default()));
    let queued = op_with(1, surface(2, 2));
    let released = Arc::downgrade(&avc420(&queued).picture);
    let mut guard = sf.begin_write();
    guard.note_received(Instant::now());
    guard
        .push_pictures(vec![queued], held_pixel(small(), 0, 0))
        .expect("room");
    guard.note_received(Instant::now());
    drop(guard);
    assert!(sf.has_queued_pictures());

    sf.let_go();
    assert!(released.upgrade().is_none(), "the queued surface went back");
    assert!(!sf.has_queued_pictures());
    assert!(!sf.has_room_for(&[op(2)]), "no room once let go");

    let late = op_with(3, surface(2, 2));
    let late_released = Arc::downgrade(&avc420(&late).picture);
    let mut guard = sf.begin_write();
    guard
        .push_pictures(vec![late], held_pixel(small(), 1, 1))
        .expect("not refused: the writer asked before the let go");
    drop(guard);
    assert!(late_released.upgrade().is_none(), "dropped as it came");
    let update = sf.take_update();
    assert!(update.pictures.is_empty());
    assert!(holds(&update.held, 1, 1), "the held region is kept");
    assert_eq!(update.received, None, "nothing waits to be timed");
    assert_eq!(
        sf.read_back(&held_pixel(small(), 1, 1), Duration::from_secs(30)),
        Err(ReadBackError::NoRenderer)
    );
}

#[test]
fn a_write_section_wakes_the_render_thread_once() {
    let sf = SharedFrame::new(4, 2);
    let wake = Arc::new(Wake::default());
    sf.set_wake(Arc::clone(&wake));
    let before = generation(&wake);

    let mut guard = sf.begin_write();
    guard.update_rect(0, 0, 2, 1, &[1; 8], 8);
    guard
        .push_pictures(vec![op(1), op(2), op(3)], held_pixel(small(), 0, 0))
        .expect("room");
    drop(guard);
    assert_eq!(generation(&wake), before, "pushing alone does not wake");
    sf.mark_dirty();
    assert_eq!(generation(&wake), before + 1, "one wake for the section");
}

#[test]
fn queued_pictures_are_released_with_the_frame() {
    let sf = SharedFrame::new(4, 2);
    let shared = picture(2, 2);
    let mut guard = sf.begin_write();
    guard
        .push_pictures(
            vec![op_with(1, Arc::clone(&shared))],
            OutputRegion::default(),
        )
        .expect("room");
    drop(guard);
    assert_eq!(Arc::strong_count(&shared), 2);
    drop(sf);
    assert_eq!(Arc::strong_count(&shared), 1);
}

/// Damage, pictures and the held region are always taken as of one point
/// in the writer's sections. Section `seq` writes pixel `seq` (row-major)
/// with a value of its own, queues a picture tagged `seq` and holds exactly
/// that pixel.
#[test]
fn damage_pictures_and_held_region_are_taken_consistently_under_concurrent_writes() {
    const SIDE: u32 = 64;
    const SECTIONS: u16 = 3000; // below SIDE * SIDE: every section has its pixel
    let pixel = |seq: u16| (u32::from(seq) % SIDE, u32::from(seq) / SIDE);
    let value = |seq: u16| (u32::from(seq) + 1).to_le_bytes();

    let sf = SharedFrame::new(SIDE, SIDE);
    let writer = {
        let sf = Arc::clone(&sf);
        thread::spawn(move || {
            let mut refusals = 0_u32;
            for seq in 0..SECTIONS {
                let (x, y) = pixel(seq);
                loop {
                    let mut guard = sf.begin_write();
                    match guard.push_pictures(vec![op(seq)], held_pixel(frame(SIDE, SIDE), x, y)) {
                        Ok(()) => {
                            let (x16, y16) = (
                                u16::try_from(x).expect("small"),
                                u16::try_from(y).expect("small"),
                            );
                            guard.update_rect(x16, y16, 1, 1, &value(seq), 4);
                            break;
                        }
                        Err(_) => {
                            drop(guard);
                            refusals += 1;
                            thread::yield_now();
                        }
                    }
                }
                sf.mark_dirty();
            }
            refusals
        })
    };

    let mut next: u16 = 0;
    let mut last: Option<u16> = None;
    let mut takes = 0_u32;
    while next < SECTIONS {
        let update = sf.take_update();
        takes += 1;
        let got = seqs(&update);
        let expected: Vec<u16> = (next..next + u16::try_from(got.len()).expect("few")).collect();
        assert_eq!(got, expected, "in order, no gaps, no duplicates");

        if let Some(&newest) = got.last() {
            last = Some(newest);
            let damage = update.damage.as_ref().expect("a section left damage");
            for seq in next..=newest {
                let (x, y) = pixel(seq);
                assert!(
                    (damage.x..damage.x + damage.width).contains(&x)
                        && (damage.y..damage.y + damage.height).contains(&y),
                    "section {seq} is in the damage {damage:?}"
                );
            }
            for dy in 0..damage.height {
                for dx in 0..damage.width {
                    let (x, y) = (damage.x + dx, damage.y + dy);
                    let seq = y * SIDE + x;
                    let at = ((dy * damage.width + dx) * 4) as usize;
                    let shown = &damage.data[at..at + 4];
                    if seq <= u32::from(newest) {
                        let seq = u16::try_from(seq).expect("small");
                        assert_eq!(shown, value(seq), "section {seq} written");
                    } else {
                        assert_eq!(shown, [0; 4], "pixel {seq} from a later section");
                    }
                }
            }
            next = newest + 1;
        } else {
            assert!(update.damage.is_none(), "damage without its picture");
        }

        match last {
            Some(newest) => {
                let (x, y) = pixel(newest);
                assert!(holds(&update.held, x, y), "held region of section {newest}");
                assert_eq!(held_area(frame(SIDE, SIDE), &update.held), 1);
            }
            None => assert!(update.held.is_empty()),
        }
    }
    let refusals = writer.join().expect("the writer finishes");

    let rest = sf.take_update();
    assert!(
        rest.damage.is_none() && rest.pictures.is_empty(),
        "nothing lost"
    );
    let (x, y) = pixel(SECTIONS - 1);
    assert!(holds(&rest.held, x, y));
    // Not an assertion (scheduling decides): shows whether the bound was hit.
    println!("{takes} takes, {refusals} refused pushes");
}

/// A refused push changes nothing of its section: the damage written before
/// it is taken, with the held region the queue last took (task 3.3 review).
#[test]
fn a_refused_push_leaves_the_sections_damage_with_the_old_held_region() {
    let sf = SharedFrame::new(4, 2);
    let mut guard = sf.begin_write();
    let full_queue = (0..MAX_QUEUED_PICTURES)
        .map(|seq| op(u16::try_from(seq).expect("a small bound")))
        .collect();
    guard
        .push_pictures(full_queue, held_pixel(small(), 0, 0))
        .expect("an empty queue takes the bound");
    drop(guard);
    sf.mark_dirty();

    let mut guard = sf.begin_write();
    guard.update_rect(2, 1, 2, 1, &[6; 8], 8);
    let refused = guard
        .push_pictures(vec![op(99)], held_pixel(small(), 3, 1))
        .expect_err("the queue is full");
    drop(guard);
    sf.mark_dirty();
    assert_eq!(refused.ops.len(), 1);
    assert!(holds(&refused.held, 3, 1), "the refused region comes back");

    let update = sf.take_update();
    let damage = update.damage.expect("the section's damage");
    assert_eq!(
        (damage.x, damage.y, damage.width, damage.height),
        (2, 1, 2, 1)
    );
    assert_eq!(damage.data, vec![6; 8]);
    assert_eq!(
        update.pictures.len(),
        MAX_QUEUED_PICTURES,
        "the refused picture was not queued"
    );
    assert!(holds(&update.held, 0, 0), "the old held region");
    assert_eq!(held_area(small(), &update.held), 1);
}

/// The render thread asks whether pictures wait before it touches a store
/// without a GPU picture; only `take_update` takes them.
#[test]
fn queued_pictures_are_seen_until_take_update_takes_them() {
    let sf = SharedFrame::new(4, 2);
    assert!(!sf.has_queued_pictures());
    let mut guard = sf.begin_write();
    guard.update_rect(0, 0, 1, 1, &[1; 4], 4);
    guard
        .push_pictures(Vec::new(), held_pixel(small(), 1, 0))
        .expect("an empty push always fits");
    drop(guard);
    sf.mark_dirty();
    assert!(!sf.has_queued_pictures(), "a held region is not a picture");

    let mut guard = sf.begin_write();
    guard
        .push_pictures(vec![op(1)], held_pixel(small(), 1, 0))
        .expect("room");
    drop(guard);
    sf.mark_dirty();
    assert!(sf.has_queued_pictures());
    assert!(sf.has_pending_damage());
    let _ = sf.take_full();
    let _ = sf.take_damage_received();
    assert!(sf.has_queued_pictures(), "the older calls leave pictures");
    assert!(!sf.has_pending_damage());
    let update = sf.take_update();
    assert_eq!(seqs(&update), vec![1]);
    assert!(!sf.has_queued_pictures());
}
