//! The session picture against its CPU model, pixel for pixel, on a real GPU
//! (skipped with a note on machines without one); the upload arithmetic runs
//! everywhere.

use super::model::PictureModel;
use super::testing::{
    Download, FakeSurface, Step, Writer, avc444_op, avc444_view, gpu, i420, import_by_upload, nv12,
    op, output_rect, pattern_pixel, read_back, surface_rect,
};
use super::*;
use crate::renderer::import::Opened;
use crate::renderer::shared_frame::SharedFrame;

/// Each upload gets exactly `bytes_per_row * rows` bytes of the damage, and
/// reading them as wgpu does (each row from its start, the piece's width)
/// gives the piece's pixels.
#[test]
fn piece_uploads_hand_wgpu_exactly_the_rows_of_each_piece() {
    let area = output_rect(3, 2, 13, 6);
    let data: Vec<u8> = (0..area.width() * area.height() * 4)
        .map(|i| (i % 251) as u8)
        .collect();
    let pixel = |x: u32, y: u32| {
        let at = (((y - area.top()) * area.width() + (x - area.left())) * 4) as usize;
        data[at..at + 4].to_vec()
    };
    let pieces = [
        output_rect(3, 3, 13, 5),  // full width
        output_rect(5, 2, 9, 6),   // narrower, down to the last row
        output_rect(12, 5, 13, 6), // one pixel in the last corner
        output_rect(3, 2, 4, 6),   // the left column
    ];
    for piece in pieces {
        let uploads = piece_uploads(area, piece);
        let mut got = Vec::new();
        let mut covered = 0;
        for upload in &uploads {
            assert!(upload.bytes.end <= data.len(), "{piece:?}: {upload:?}");
            assert_eq!(
                upload.bytes.len(),
                (upload.bytes_per_row * upload.rows) as usize,
                "{piece:?}: wgpu may read a whole pitch of every row"
            );
            let bytes = &data[upload.bytes.clone()];
            for row in 0..upload.rows {
                let start = (row * upload.bytes_per_row) as usize;
                got.push((
                    (upload.x, upload.y + row),
                    bytes[start..start + upload.width as usize * 4].to_vec(),
                ));
            }
            covered += upload.width * upload.rows;
        }
        assert_eq!(covered, piece.width() * piece.height(), "{piece:?}");
        for ((x, y), row) in got {
            let expected: Vec<u8> = (x..x + piece.width()).flat_map(|x| pixel(x, y)).collect();
            assert_eq!(row, expected, "{piece:?}: row {y}");
        }
    }
    assert!(piece_uploads(area, output_rect(4, 4, 4, 5)).is_empty());
}

/// The GPU and its device; `None` skips the test with a note.
struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    converters: Converters,
    /// The platform's import on the device.
    importer: Importer,
}

fn setup() -> Option<Gpu> {
    let Some((device, queue)) = gpu() else {
        eprintln!("skipped: no GPU adapter or device");
        return None;
    };
    Some(Gpu {
        device,
        queue,
        converters: Converters::default(),
        importer: Importer::new(Opened::import),
    })
}

/// `importer`'s imports, reporting to `store`.
fn imports<'a>(importer: &'a Importer, store: &'a SharedFrame) -> Imports<'a> {
    Imports { importer, store }
}

/// The picture's texture equals the model, pixel for pixel.
fn assert_matches(gpu: &Gpu, picture: &SessionPicture, model: &PictureModel, step: &str) {
    assert_eq!(picture.size(), model.size(), "{step}: size");
    let shown = read_back(&gpu.device, &gpu.queue, picture.texture());
    if shown != model.rgba() {
        let (width, _) = model.size();
        let at = shown
            .chunks(4)
            .zip(model.rgba().chunks(4))
            .position(|(gpu, cpu)| gpu != cpu)
            .expect("a differing pixel");
        let (x, y) = (at as u32 % width, at as u32 / width);
        panic!(
            "{step}: pixel ({x}, {y}) is {:?} on the GPU and {:?} in the model",
            &shown[at * 4..at * 4 + 4],
            &model.rgba()[at * 4..at * 4 + 4]
        );
    }
}

/// Takes the next update and applies it to both.
fn take_and_apply(
    gpu: &mut Gpu,
    store: &SharedFrame,
    picture: &mut SessionPicture,
    model: &mut PictureModel,
    step: &str,
) {
    let update = store.take_update();
    picture
        .apply(
            &gpu.device,
            &gpu.queue,
            &mut gpu.converters,
            imports(&gpu.importer, store),
            &update,
        )
        .expect("the GPU takes the update");
    model
        .apply(store, &update)
        .expect("the model takes the update");
    assert_matches(gpu, picture, model, step);
}

/// Interleaved RGBA and AVC420 pictures across several takes: a first
/// picture on a session that showed RGBA (with damage the shared texture
/// took while the picture waited), overlapping rectangles, odd sizes and
/// origins, damage partly inside the held region, the held region shrinking,
/// several pictures in one take, pictures beyond the frame, a resize and
/// pictures after it.
#[test]
fn a_session_picture_equals_the_model_over_a_scripted_sequence() {
    let Some(mut gpu) = setup() else { return };
    let store = SharedFrame::new(70, 45);
    let mut writer = Writer::new(70, 45);
    let stores = [store.as_ref()];

    writer.section(&stores, vec![Step::Rgba(output_rect(0, 0, 70, 45), 1)]);
    let _ = store.take_damage_received();
    writer.section(&stores, vec![Step::Rgba(output_rect(5, 5, 25, 15), 2)]);
    writer.section(
        &stores,
        vec![
            Step::Picture(op(
                i420(33, 17, 1),
                (3, 4),
                &[surface_rect(0, 0, 20, 10), surface_rect(10, 5, 33, 17)],
            )),
            Step::Rgba(output_rect(60, 40, 70, 45), 3),
        ],
    );
    // RGBA over part of the waiting picture, whose damage the shared
    // texture takes before the first take: only the whole frame has it.
    writer.section(&stores, vec![Step::Rgba(output_rect(8, 6, 12, 9), 4)]);
    let _ = store.take_damage_received();
    writer.section(
        &stores,
        vec![
            Step::Picture(op(
                nv12(&i420(21, 13, 2)),
                (30, 20),
                &[surface_rect(0, 0, 21, 13)],
            )),
            Step::Rgba(output_rect(50, 2, 55, 6), 10),
        ],
    );

    let full = store.take_full();
    let update = store.take_update();
    let damage = update.damage.as_ref().expect("the last section's damage");
    assert_eq!(
        (damage.x, damage.y, damage.width, damage.height),
        (50, 2, 5, 4),
        "the RGBA over the picture is not in the first take's damage"
    );
    let mut picture = SessionPicture::start(
        &gpu.device,
        &gpu.queue,
        &mut gpu.converters,
        imports(&gpu.importer, &store),
        &full,
        &update,
    )
    .expect("the GPU starts the picture");
    let mut model = PictureModel::start(&store, &full, &update).expect("the model starts");
    assert_ne!(model.rgba(), full.data, "the pictures show");
    assert_eq!(
        model.pixels(output_rect(69, 0, 70, 1)),
        Some(pattern_pixel(69, 0, 1).to_vec()),
        "the whole frame shows outside the pictures"
    );
    assert_eq!(
        model.pixels(output_rect(9, 7, 10, 8)),
        Some(pattern_pixel(9, 7, 4).to_vec()),
        "the RGBA written over the picture shows"
    );
    assert_matches(&gpu, &picture, &model, "the first take");

    writer.section(
        &stores,
        vec![
            Step::Picture(op(i420(15, 15, 3), (0, 0), &[surface_rect(2, 2, 15, 15)])),
            Step::Picture(op(i420(9, 31, 4), (61, 7), &[surface_rect(0, 0, 9, 31)])),
            Step::Picture(op(
                i420(40, 9, 5),
                (14, 30),
                &[surface_rect(0, 0, 40, 9), surface_rect(5, 2, 30, 7)],
            )),
        ],
    );
    take_and_apply(
        &mut gpu,
        &store,
        &mut picture,
        &mut model,
        "several pictures",
    );

    writer.section(
        &stores,
        vec![
            Step::Rgba(output_rect(0, 30, 2, 32), 5),
            Step::Rgba(output_rect(68, 0, 70, 2), 6),
        ],
    );
    take_and_apply(
        &mut gpu,
        &store,
        &mut picture,
        &mut model,
        "damage over held pixels",
    );

    writer.section(&stores, vec![Step::Rgba(output_rect(31, 21, 45, 28), 7)]);
    take_and_apply(
        &mut gpu,
        &store,
        &mut picture,
        &mut model,
        "the held region shrinks",
    );

    writer.section(
        &stores,
        vec![Step::Picture(op(
            i420(17, 11, 6),
            (60, 38),
            &[surface_rect(0, 0, 17, 11)],
        ))],
    );
    take_and_apply(
        &mut gpu,
        &store,
        &mut picture,
        &mut model,
        "beyond the frame",
    );

    writer.resize(&stores, 50, 61, 8);
    take_and_apply(&mut gpu, &store, &mut picture, &mut model, "a resize");

    writer.section(
        &stores,
        vec![
            Step::Picture(op(i420(23, 19, 7), (11, 13), &[surface_rect(1, 1, 22, 18)])),
            Step::Rgba(output_rect(0, 0, 5, 5), 9),
        ],
    );
    take_and_apply(
        &mut gpu,
        &store,
        &mut picture,
        &mut model,
        "pictures after the resize",
    );
    take_and_apply(&mut gpu, &store, &mut picture, &mut model, "an empty take");
}

/// Each AVC444 surface's 4:4:4 picture on the GPU equals the model's,
/// texel for texel, and the GPU holds a picture for exactly the surfaces
/// the model does.
fn assert_states_match(gpu: &Gpu, picture: &SessionPicture, model: &PictureModel, step: &str) {
    assert_eq!(
        picture.avc444_surfaces(),
        model.avc444_surfaces(),
        "{step}: surfaces with a 4:4:4 picture"
    );
    for surface in model.avc444_surfaces() {
        let gpu_texels = picture
            .read_avc444(&gpu.device, &gpu.queue, surface, wait_for_gpu)
            .expect("read back")
            .expect("held");
        assert_eq!(
            Some(gpu_texels),
            model.avc444_texels(surface),
            "{step}: the 4:4:4 picture of surface {}",
            surface.0
        );
    }
}

/// [`take_and_apply`] and [`assert_states_match`].
fn take_and_apply_avc444(
    gpu: &mut Gpu,
    store: &SharedFrame,
    picture: &mut SessionPicture,
    model: &mut PictureModel,
    step: &str,
) {
    take_and_apply(gpu, store, picture, model, step);
    assert_states_match(gpu, picture, model, step);
}

/// A decoder's surface of `frame` as NV12, imported or downloaded as the
/// test's importer does; its download fails when `download` says so.
fn decoder_surface(frame: &YuvFrame, download: Download) -> Picture {
    Picture::Surface(Box::new(
        FakeSurface::new(nv12(frame)).with_download(download),
    ))
}

// AVC444 updates (task 4.2) drawn on the GPU equal the CPU model, which
// applies them with upstream's own `Yuv444Frame`: the session's picture
// pixel for pixel and each surface's 4:4:4 picture texel for texel, after
// every take. The sequence: a new picture with both views (AVC444), luma
// only, chroma only (AVC444v2) on an odd-sized surface off the origin;
// views as planes, as decoder surfaces imported (by upload) or drawn from
// their download, one of each in the same update; a view whose surface
// gives no planes (left out, the area reported as lost); AVC420 and RGBA
// over and under; a second surface; the end of one surface's picture and a
// picture handed over from the CPU (restored); the end of every picture;
// a resize of the session's picture, which keeps the 4:4:4 pictures.
#[test]
fn avc444_updates_equal_the_model_pixel_for_pixel_and_texel_for_texel() {
    use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};

    use crate::renderer::picture::{Avc444Release, Avc444Start};

    for importing in [Importing::Fails, Importing::Works] {
        let Some(mut gpu) = setup() else { return };
        if importing == Importing::Works {
            gpu.importer = Importer::new(import_by_upload);
        }
        let step = |what: &str| format!("{importing:?}: {what}");
        let failing = match importing {
            Importing::Fails => Download::Fails,
            Importing::Works => Download::Works,
        };
        let (width, height) = (48, 40);
        let store = SharedFrame::new(width, height);
        let mut writer = Writer::new(width, height);
        let surface = (37, 29);
        let origin = (5, 3);
        let rects = |list: &[(u16, u16, u16, u16)]| -> Vec<SurfaceRect> {
            list.iter()
                .map(|&(l, t, r, b)| surface_rect(l, t, r, b))
                .collect()
        };
        let whole = rects(&[(0, 0, 37, 29)]);
        writer.section(
            &[&store],
            vec![
                Step::Rgba(output_rect(0, 0, width, height), 1),
                Step::Picture(avc444_op(
                    1,
                    surface,
                    origin,
                    Avc444Start::New,
                    Some(avc444_view(Picture::Planes(i420(48, 32, 2)), &whole)),
                    Some((
                        Avc444Layout::V1,
                        avc444_view(decoder_surface(&i420(48, 32, 3), Download::Works), &whole),
                    )),
                )),
            ],
        );
        let full = store.take_full();
        let update = store.take_update();
        let mut picture = SessionPicture::start(
            &gpu.device,
            &gpu.queue,
            &mut gpu.converters,
            imports(&gpu.importer, &store),
            &full,
            &update,
        )
        .expect("the GPU takes the first update");
        let mut model = PictureModel::start(&store, &full, &update).expect("the model too");
        assert_matches(&gpu, &picture, &model, &step("a new picture"));
        assert_states_match(&gpu, &picture, &model, &step("a new picture"));

        // Luma only with odd and empty rectangles, an AVC420 picture under
        // and RGBA over part of it.
        writer.section(
            &[&store],
            vec![
                Step::Picture(op(i420(16, 16, 4), (0, 0), &[surface_rect(0, 0, 16, 16)])),
                Step::Picture(avc444_op(
                    1,
                    surface,
                    origin,
                    Avc444Start::Kept,
                    Some(avc444_view(
                        decoder_surface(&i420(37, 29, 5), Download::Works),
                        &rects(&[(1, 3, 20, 14), (7, 7, 7, 12), (30, 20, 40, 40)]),
                    )),
                    None,
                )),
                Step::Rgba(output_rect(20, 10, 30, 14), 6),
            ],
        );
        take_and_apply_avc444(
            &mut gpu,
            &store,
            &mut picture,
            &mut model,
            &step("luma only"),
        );

        // Chroma only, AVC444v2, then both views where one is planes and
        // the other a surface, and a view whose download fails.
        writer.section(
            &[&store],
            vec![Step::Picture(avc444_op(
                1,
                surface,
                origin,
                Avc444Start::Kept,
                None,
                Some((
                    Avc444Layout::V2,
                    avc444_view(
                        Picture::Planes(i420(48, 32, 7)),
                        &rects(&[(3, 5, 29, 21), (0, 26, 37, 29)]),
                    ),
                )),
            ))],
        );
        take_and_apply_avc444(
            &mut gpu,
            &store,
            &mut picture,
            &mut model,
            &step("chroma only"),
        );
        writer.section(
            &[&store],
            vec![Step::Picture(avc444_op(
                1,
                surface,
                origin,
                Avc444Start::Kept,
                Some(avc444_view(
                    decoder_surface(&i420(37, 29, 8), Download::Works),
                    &rects(&[(9, 1, 33, 17)]),
                )),
                Some((
                    Avc444Layout::V2,
                    avc444_view(
                        // The import by upload downloads too, so it works.
                        decoder_surface(&i420(37, 29, 9), failing),
                        &rects(&[(2, 2, 12, 28)]),
                    ),
                )),
            ))],
        );
        take_and_apply_avc444(&mut gpu, &store, &mut picture, &mut model, &step("mixed"));
        if importing == Importing::Fails {
            assert!(
                store.take_lost_pixels().is_some(),
                "a view without planes is lost pixels"
            );
        }

        // A second surface; the first one's picture ends and comes back from
        // the CPU; then every picture ends, and a resize keeps none of the
        // session's picture but the 4:4:4 pictures of what follows.
        let mut handed = Yuv444Frame::new(37, 29);
        let source: Vec<u8> = (0..37 * 29 * 4).map(|i| (i * 37 % 251) as u8).collect();
        if let Some(frame) = Yuv444Frame::from_rgba(&source, 37, 29) {
            handed = frame;
        }
        writer.section(
            &[&store],
            vec![
                Step::Picture(avc444_op(
                    2,
                    (11, 9),
                    (30, 30),
                    Avc444Start::New,
                    Some(avc444_view(
                        Picture::Planes(i420(16, 16, 10)),
                        &rects(&[(0, 0, 11, 9)]),
                    )),
                    Some((
                        Avc444Layout::V1,
                        avc444_view(Picture::Planes(i420(16, 16, 11)), &rects(&[(0, 0, 11, 9)])),
                    )),
                )),
                Step::Picture(PictureOp::Avc444Dropped(Avc444Release::Surfaces(vec![
                    SurfaceId(1),
                ]))),
                Step::Picture(avc444_op(
                    1,
                    surface,
                    origin,
                    Avc444Start::Restored(Arc::new(handed)),
                    Some(avc444_view(
                        Picture::Planes(i420(37, 29, 12)),
                        &rects(&[(4, 4, 8, 8)]),
                    )),
                    None,
                )),
            ],
        );
        take_and_apply_avc444(
            &mut gpu,
            &store,
            &mut picture,
            &mut model,
            &step("a second surface, an end and a hand-over"),
        );
        writer.section(
            &[&store],
            vec![
                Step::Picture(PictureOp::Avc444Dropped(Avc444Release::Every)),
                Step::Picture(avc444_op(
                    2,
                    (11, 9),
                    (30, 30),
                    Avc444Start::New,
                    None,
                    Some((
                        Avc444Layout::V2,
                        avc444_view(Picture::Planes(i420(16, 16, 13)), &rects(&[(1, 1, 5, 5)])),
                    )),
                )),
            ],
        );
        take_and_apply_avc444(
            &mut gpu,
            &store,
            &mut picture,
            &mut model,
            &step("every end"),
        );
        writer.resize(&[&store], 40, 36, 15);
        take_and_apply_avc444(
            &mut gpu,
            &store,
            &mut picture,
            &mut model,
            &step("a resize"),
        );
        writer.section(
            &[&store],
            vec![Step::Picture(avc444_op(
                2,
                (11, 9),
                (30, 20),
                Avc444Start::Kept,
                Some(avc444_view(
                    Picture::Planes(i420(11, 9, 14)),
                    &rects(&[(0, 0, 11, 9)]),
                )),
                None,
            ))],
        );
        take_and_apply_avc444(
            &mut gpu,
            &store,
            &mut picture,
            &mut model,
            &step("kept across the resize"),
        );
    }
}

/// How the test's importer takes decoder surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Importing {
    /// As the platform does with a surface without a handle: they are drawn
    /// from their download.
    Fails,
    /// By upload, as a working import.
    Works,
}

// An AVC444 update that keeps a 4:4:4 picture the GPU does not hold is a
// broken contract of the tap: the layer ends, and the model refuses it too.
#[test]
fn keeping_a_four_four_four_picture_the_gpu_does_not_hold_fails() {
    use ironrdp_egfx::avc444::Avc444Layout;

    use super::model::ModelError;
    use crate::renderer::picture::Avc444Start;

    let Some(mut gpu) = setup() else { return };
    let store = SharedFrame::new(16, 8);
    let mut writer = Writer::new(16, 8);
    writer.section(
        &[&store],
        vec![
            Step::Rgba(output_rect(0, 0, 16, 8), 1),
            Step::Picture(avc444_op(
                3,
                (8, 8),
                (0, 0),
                Avc444Start::Kept,
                None,
                Some((
                    Avc444Layout::V1,
                    avc444_view(
                        Picture::Planes(i420(16, 16, 2)),
                        &[surface_rect(0, 0, 8, 8)],
                    ),
                )),
            )),
        ],
    );
    let full = store.take_full();
    let update = store.take_update();
    let started = SessionPicture::start(
        &gpu.device,
        &gpu.queue,
        &mut gpu.converters,
        imports(&gpu.importer, &store),
        &full,
        &update,
    );
    assert!(
        matches!(started, Err(SessionPictureError::Avc444 { surface: 3, .. })),
        "{:?}",
        started.err()
    );
    assert_eq!(
        PictureModel::start(&store, &full, &update).err(),
        Some(ModelError::Avc444(3))
    );
}

#[test]
fn frames_and_planes_no_texture_takes_fail_without_a_panic() {
    let Some(mut gpu) = setup() else { return };
    let empty = SharedFrame::new(0, 0);
    let mut writer = Writer::new(0, 0);
    writer.section(
        &[&empty],
        vec![Step::Picture(op(
            i420(4, 4, 1),
            (0, 0),
            &[surface_rect(0, 0, 4, 4)],
        ))],
    );
    let (full, update) = (empty.take_full(), empty.take_update());
    let refused = SessionPicture::start(
        &gpu.device,
        &gpu.queue,
        &mut gpu.converters,
        imports(&gpu.importer, &empty),
        &full,
        &update,
    );
    assert!(
        matches!(
            refused,
            Err(SessionPictureError::Size {
                width: 0,
                height: 0,
                ..
            })
        ),
        "{:?}",
        refused.err()
    );

    let store = SharedFrame::new(8, 8);
    let mut writer = Writer::new(8, 8);
    let mut short = i420(4, 4, 1);
    short.y.clear();
    writer.section(
        &[&store],
        vec![Step::Picture(op(
            short,
            (0, 0),
            &[surface_rect(0, 0, 4, 4)],
        ))],
    );
    let (full, update) = (store.take_full(), store.take_update());
    assert_eq!(
        SessionPicture::start(
            &gpu.device,
            &gpu.queue,
            &mut gpu.converters,
            imports(&gpu.importer, &store),
            &full,
            &update
        )
        .err(),
        Some(SessionPictureError::Planes(PlaneError::Malformed {
            plane: "Y"
        }))
    );

    writer.section(
        &[&store],
        vec![Step::Picture(op(
            i420(4, 4, 1),
            (0, 0),
            &[surface_rect(0, 0, 4, 4)],
        ))],
    );
    let (full, update) = (store.take_full(), store.take_update());
    let mut picture = SessionPicture::start(
        &gpu.device,
        &gpu.queue,
        &mut gpu.converters,
        imports(&gpu.importer, &store),
        &full,
        &update,
    )
    .expect("an AVC420 picture");
    let resized = Update {
        damage: Some(Damage {
            frame_width: 9,
            frame_height: 8,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            full: false,
            data: vec![9; 4],
        }),
        received: None,
        pictures: Vec::new(),
        held: OutputRegion::default(),
    };
    assert_eq!(
        picture.apply(
            &gpu.device,
            &gpu.queue,
            &mut gpu.converters,
            imports(&gpu.importer, &store),
            &resized
        ),
        Err(SessionPictureError::PartialResize {
            width: 8,
            height: 8,
            damage_width: 9,
            damage_height: 8,
        })
    );
}
