//! The read-back's copy plan, everywhere, and the read of a session picture
//! on a real GPU (skipped with a note on machines without one).

use super::*;
use crate::renderer::import::{Importer, Opened};
use crate::renderer::session_picture::model::PictureModel;
use crate::renderer::session_picture::testing::{
    Step, Writer, assert_read_back, gpu, i420, nv12, op, output_rect, read_back, surface_rect,
};
use crate::renderer::shared_frame::SharedFrame;
use crate::renderer::yuv::YuvConverter;

/// What the GPU writes for `plan` from a `width`-wide frame of tight RGBA
/// `image`: each copy's rows, `pitch` apart from its offset; the rest of
/// each row is left as it was (here 0xEE, so it cannot pass for pixels).
fn copied(plan: &CopyPlan, image: &[u8], width: u32) -> Vec<u8> {
    let mut buffer = vec![0xEE; plan.size as usize];
    for copy in &plan.copies {
        let row = copy.area.width() as usize * 4;
        for y in 0..copy.area.height() {
            let from = ((copy.area.top() + y) * width + copy.area.left()) as usize * 4;
            let to = (copy.offset + u64::from(y) * u64::from(copy.pitch)) as usize;
            buffer[to..to + row].copy_from_slice(&image[from..from + row]);
        }
    }
    buffer
}

/// A `width` x `height` frame whose every byte says where it is.
fn numbered(width: u32, height: u32) -> Vec<u8> {
    (0..width * height * 4).map(|i| (i % 251) as u8).collect()
}

fn assert_well_formed(plan: &CopyPlan, rects: &[OutputRect]) {
    assert_eq!(plan.sources.len(), rects.len());
    let mut end = 0;
    for copy in &plan.copies {
        assert_eq!(copy.offset % COPY_OFFSET_ALIGNMENT, 0, "{copy:?}");
        assert_eq!(
            copy.pitch % wgpu::COPY_BYTES_PER_ROW_ALIGNMENT,
            0,
            "{copy:?}"
        );
        assert!(copy.pitch >= copy.area.width() * 4, "{copy:?}");
        assert!(copy.offset >= end, "{copy:?} overlaps the copy before");
        end = copy.offset + u64::from(copy.pitch) * u64::from(copy.area.height());
    }
    assert_eq!(plan.size, end, "the buffer holds every row, no more");
    for (rect, source) in rects.iter().zip(&plan.sources) {
        match source {
            None => assert!(rect.is_empty(), "{rect:?} has no copy"),
            Some(index) => {
                let area = plan.copies[*index].area;
                assert!(
                    area.left() <= rect.left()
                        && area.top() <= rect.top()
                        && rect.right() <= area.right()
                        && rect.bottom() <= area.bottom(),
                    "{rect:?} lies in {area:?}"
                );
            }
        }
    }
}

#[test]
fn wide_rectangles_are_copied_each_on_their_own() {
    let rects = [
        output_rect(0, 0, 64, 2),
        output_rect(100, 40, 300, 41),
        output_rect(5, 90, 69, 100),
        output_rect(3, 3, 3, 9),
    ];
    let plan = CopyPlan::new(&rects);
    assert_well_formed(&plan, &rects);
    assert_eq!(plan.copies.len(), 3, "one per non-empty rectangle");
    assert_eq!(plan.sources[3], None, "the empty one");
}

#[test]
fn narrow_rectangles_are_copied_as_their_bounding_box() {
    // Every other column of a 40 x 30 area: 20 rectangles of one pixel's
    // width, each of whose rows would take 256 bytes on its own.
    let rects: Vec<OutputRect> = (0..20)
        .map(|i| output_rect(10 + 2 * i, 5, 11 + 2 * i, 35))
        .collect();
    let plan = CopyPlan::new(&rects);
    assert_well_formed(&plan, &rects);
    assert_eq!(plan.copies.len(), 1);
    assert_eq!(plan.copies[0].area, output_rect(10, 5, 49, 35));
}

#[test]
fn the_crop_gives_each_rectangle_its_pixels_from_either_layout() {
    let (width, height) = (120, 50);
    let image = numbered(width, height);
    let each = vec![
        output_rect(0, 0, 70, 3),
        output_rect(50, 1, 120, 50),
        output_rect(119, 49, 120, 50),
        output_rect(7, 7, 7, 7),
    ];
    let boxed: Vec<OutputRect> = (0..10)
        .map(|i| output_rect(3 * i, 2 * i, 3 * i + 1, 2 * i + 30))
        .collect();
    for rects in [each, boxed] {
        let plan = CopyPlan::new(&rects);
        let pixels = plan.crop(&copied(&plan, &image, width), &rects);
        assert_eq!(pixels.len(), rects.len());
        for (part, rect) in pixels.iter().zip(&rects) {
            assert_eq!(part.rect, *rect);
            let expected: Vec<u8> = (rect.top()..rect.bottom())
                .flat_map(|y| {
                    let from = (y * width + rect.left()) as usize * 4;
                    image[from..from + rect.width() as usize * 4].to_vec()
                })
                .collect();
            assert_eq!(part.rgba, expected, "{rect:?}");
        }
    }
}

#[test]
fn nothing_to_copy_makes_an_empty_plan() {
    let rects = [output_rect(4, 4, 4, 9)];
    let plan = CopyPlan::new(&rects);
    assert_eq!((plan.copies.len(), plan.size), (0, 0));
    assert_eq!(plan.sources, [None]);
    assert!(CopyPlan::new(&[]).copies.is_empty());
}

/// A GPU, its converter, and a session picture of 70 x 45 with RGBA and
/// AVC420 pictures, with its model; `None` without a GPU.
struct Shown {
    device: wgpu::Device,
    queue: wgpu::Queue,
    picture: SessionPicture,
    model: PictureModel,
}

fn shown() -> Option<Shown> {
    let Some((device, queue)) = gpu() else {
        eprintln!("skipped: no GPU adapter or device");
        return None;
    };
    let mut converter = YuvConverter::new(&device, super::super::FORMAT);
    let store = SharedFrame::new(70, 45);
    let mut writer = Writer::new(70, 45);
    writer.section(
        &[&store],
        vec![
            Step::Rgba(output_rect(0, 0, 70, 45), 1),
            Step::Picture(op(i420(33, 17, 1), (3, 4), &[surface_rect(0, 0, 33, 17)])),
            Step::Picture(op(
                nv12(&i420(21, 13, 2)),
                (49, 32),
                &[surface_rect(0, 0, 21, 13)],
            )),
            Step::Rgba(output_rect(10, 8, 20, 12), 2),
        ],
    );
    let full = store.take_full();
    let update = store.take_update();
    let importer = Importer::new(Opened::import);
    let imports = super::super::Imports {
        importer: &importer,
        store: &store,
    };
    let picture = SessionPicture::start(&device, &queue, &mut converter, imports, &full, &update)
        .expect("the GPU starts the picture");
    let model = PictureModel::start(&store, &full, &update).expect("the model starts");
    Some(Shown {
        device,
        queue,
        picture,
        model,
    })
}

/// Both layouts on the GPU: the answer is the picture's pixels, which are
/// the model's.
#[test]
fn a_picture_reads_back_exactly_what_it_holds() {
    let Some(shown) = shown() else { return };
    let size = shown.model.size();
    assert_eq!(
        read_back(&shown.device, &shown.queue, shown.picture.texture()),
        shown.model.rgba(),
        "the picture is the model"
    );
    let each = vec![
        output_rect(0, 0, 1, 1),
        output_rect(69, 44, 70, 45),
        output_rect(0, 40, 70, 45),
        output_rect(60, 0, 70, 45),
        output_rect(2, 3, 40, 22),
    ];
    let boxed: Vec<OutputRect> = (0..12)
        .map(|i| output_rect(5 * i, 2 * i, 5 * i + 1, 2 * i + 20))
        .collect();
    for (rects, copies) in [(each, 5), (boxed, 1)] {
        assert_eq!(CopyPlan::new(&rects).copies.len(), copies, "the layout");
        let answer = shown
            .picture
            .read(&shown.device, &shown.queue, &rects, wait_for_gpu)
            .expect("the GPU reads back");
        assert_eq!(
            answer.iter().map(|part| part.rect).collect::<Vec<_>>(),
            rects,
            "one answer per rectangle, in order"
        );
        for part in &answer {
            assert_eq!(
                Some(&part.rgba),
                shown.model.pixels(part.rect).as_ref(),
                "{:?}",
                part.rect
            );
        }
    }
    let whole = [output_rect(0, 0, size.0, size.1)];
    let answer = shown
        .picture
        .read(&shown.device, &shown.queue, &whole, wait_for_gpu)
        .expect("the GPU reads back the whole picture");
    assert_read_back(&answer, &whole, size, shown.model.rgba(), "whole");
}

#[test]
fn a_rectangle_beyond_the_picture_is_refused() {
    let Some(shown) = shown() else { return };
    let answer = shown.picture.read(
        &shown.device,
        &shown.queue,
        &[output_rect(0, 0, 1, 1), output_rect(60, 40, 71, 45)],
        wait_for_gpu,
    );
    let Err(ReadFailure::Refused(reason)) = answer else {
        panic!("refused: {answer:?}");
    };
    assert!(reason.contains("70x45"), "{reason}");
}

/// A copy from a destroyed texture fails in the GPU's validation: the
/// answer says so, the device goes on, and nothing escapes to the device's
/// error handler (which panics in tests).
#[test]
fn a_copy_the_gpu_refuses_is_refused_not_a_lost_device() {
    let Some(shown) = shown() else { return };
    shown.picture.texture().destroy();
    let answer = shown.picture.read(
        &shown.device,
        &shown.queue,
        &[output_rect(0, 0, 8, 8)],
        wait_for_gpu,
    );
    assert!(
        matches!(&answer, Err(ReadFailure::Refused(_))),
        "a GPU refusal: {answer:?}"
    );
}

/// A wait that panics, as wgpu's `Device::poll` does on a lost device (24 to 31),
/// is contained and named a lost device, with the panic's message; one
/// that returns is fine.
#[test]
fn a_panicking_wait_is_a_lost_device() {
    assert_eq!(contained(|| {}), Ok(()));
    let lost = contained(|| std::panic::resume_unwind(Box::new("Parent device is lost")));
    let Err(ReadFailure::DeviceLost(reason)) = lost else {
        panic!("a lost device: {lost:?}");
    };
    assert!(reason.contains("Parent device is lost"), "{reason}");
    let formatted = contained(|| std::panic::resume_unwind(Box::new(String::from("lost"))));
    assert!(
        matches!(&formatted, Err(ReadFailure::DeviceLost(reason)) if reason.contains("lost")),
        "{formatted:?}"
    );
}

/// The read that waits on such a device says so, and asks nothing more of
/// it after the wait.
#[test]
fn a_read_whose_wait_panics_is_a_lost_device() {
    let Some(shown) = shown() else { return };
    let answer = shown.picture.read(
        &shown.device,
        &shown.queue,
        &[output_rect(0, 0, 8, 8)],
        |_| std::panic::resume_unwind(Box::new("Parent device is lost")),
    );
    assert!(
        matches!(&answer, Err(ReadFailure::DeviceLost(_))),
        "a lost device: {answer:?}"
    );
}
