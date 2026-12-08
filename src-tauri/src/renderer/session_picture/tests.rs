//! The session picture against its CPU model, pixel for pixel, on a real GPU
//! (skipped with a note on machines without one); the upload arithmetic runs
//! everywhere.

use super::model::PictureModel;
use super::testing::{
    Step, Writer, gpu, i420, nv12, op, output_rect, pattern_pixel, read_back, surface_rect,
};
use super::*;
use crate::renderer::import::Opened;
use crate::renderer::shared_frame::SharedFrame;
use crate::renderer::yuv::YuvConverter;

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
    converter: YuvConverter,
    /// The platform's import on the device.
    importer: Importer,
}

fn setup() -> Option<Gpu> {
    let Some((device, queue)) = gpu() else {
        eprintln!("skipped: no GPU adapter or device");
        return None;
    };
    let converter = YuvConverter::new(&device, FORMAT);
    Some(Gpu {
        device,
        queue,
        converter,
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
            &mut gpu.converter,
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
        &mut gpu.converter,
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

#[test]
fn an_avc444_view_fails_and_nothing_is_drawn() {
    let Some(mut gpu) = setup() else { return };
    let store = SharedFrame::new(16, 8);
    let mut writer = Writer::new(16, 8);
    writer.section(
        &[&store],
        vec![
            Step::Rgba(output_rect(0, 0, 16, 8), 1),
            Step::Picture(op(i420(8, 8, 1), (0, 0), &[surface_rect(0, 0, 8, 8)])),
        ],
    );
    let full = store.take_full();
    let update = store.take_update();
    let mut picture = SessionPicture::start(
        &gpu.device,
        &gpu.queue,
        &mut gpu.converter,
        imports(&gpu.importer, &store),
        &full,
        &update,
    )
    .expect("an AVC420 picture");
    let before = read_back(&gpu.device, &gpu.queue, picture.texture());
    for view in [
        View::Avc444Main,
        View::Avc444Auxiliary(ironrdp_egfx::avc444::Avc444Layout::V2),
    ] {
        let mut avc444 = op(i420(8, 8, 2), (8, 0), &[surface_rect(0, 0, 8, 8)]);
        avc444.view = view;
        writer.section(
            &[&store],
            vec![
                Step::Rgba(output_rect(8, 0, 16, 8), 2),
                Step::Picture(op(i420(8, 8, 3), (0, 0), &[surface_rect(0, 0, 8, 8)])),
                Step::Picture(avc444),
            ],
        );
        let update = store.take_update();
        assert_eq!(
            picture.apply(
                &gpu.device,
                &gpu.queue,
                &mut gpu.converter,
                imports(&gpu.importer, &store),
                &update
            ),
            Err(SessionPictureError::View(view))
        );
        assert_eq!(
            read_back(&gpu.device, &gpu.queue, picture.texture()),
            before,
            "{view:?}: nothing drawn"
        );
    }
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
        &mut gpu.converter,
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
            &mut gpu.converter,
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
        &mut gpu.converter,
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
            &mut gpu.converter,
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
