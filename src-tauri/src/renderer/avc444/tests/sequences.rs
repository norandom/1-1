//! Sequences of updates: random ones with a fixed seed, compared after
//! every update; pictures of real sizes; and the state going back to
//! upstream's frame and coming from it.

use super::*;

/// A random update of `surface`: both views, luma only or chroma only;
/// either layout; views of a decoder's size, the surface's or any; each
/// view planar or NV12, noisy or smooth, from memory or on the GPU; zero to
/// four rectangles anywhere near the picture, shared by both views or not.
fn random_update(rng: &mut Rng, surface: (u16, u16)) -> TestUpdate {
    let (width, height) = (u32::from(surface.0), u32::from(surface.1));
    let visible = match rng.between(0, 3) {
        0 | 1 => coded_size(surface),
        2 => (width, height),
        _ => (rng.between(1, width + 20), rng.between(1, height + 20)),
    };
    let kind = |rng: &mut Rng| Kind {
        chroma: if rng.chance(50) {
            ChromaKind::Planar
        } else {
            ChromaKind::Nv12
        },
        values: if rng.chance(30) {
            Values::Smooth
        } else {
            Values::Noise
        },
        source: if rng.chance(50) {
            Source::Memory
        } else {
            Source::Gpu
        },
    };
    let rects = |rng: &mut Rng| -> Vec<SurfaceRect> {
        let count = rng.between(0, 4);
        (0..count).map(|_| rng.rect(surface.0, surface.1)).collect()
    };
    let layout = if rng.chance(50) {
        Avc444Layout::V1
    } else {
        Avc444Layout::V2
    };
    let main_rects = rects(rng);
    let auxiliary_rects = if rng.chance(40) {
        main_rects.clone()
    } else {
        rects(rng)
    };
    let main_kind = kind(rng);
    let auxiliary_kind = kind(rng);
    let (main, auxiliary) = match rng.between(0, 2) {
        0 => (true, true),
        1 => (true, false),
        _ => (false, true),
    };
    TestUpdate {
        main: main.then(|| view(rng, visible, main_kind, &main_rects)),
        auxiliary: auxiliary
            .then(|| (layout, view(rng, visible, auxiliary_kind, &auxiliary_rects))),
    }
}

/// A random surface size, mostly small, sometimes over several macroblocks.
fn random_surface(rng: &mut Rng) -> (u16, u16) {
    let high = if rng.chance(20) { 70 } else { 40 };
    let side = |rng: &mut Rng| u16::try_from(rng.between(1, high)).expect("small");
    (side(rng), side(rng))
}

/// A surface at a random origin of a target that may cut it or exceed it.
fn random_sides(gpu: &Gpu, rng: &mut Rng, surface: (u16, u16)) -> Surface {
    let origin = OutputPoint {
        x: rng.between(0, 6),
        y: rng.between(0, 6),
    };
    let target = (
        (origin.x + u32::from(surface.0) + rng.between(0, 8))
            .saturating_sub(4)
            .max(1),
        (origin.y + u32::from(surface.1) + rng.between(0, 8))
            .saturating_sub(4)
            .max(1),
    );
    Surface::new(gpu, surface, origin, target)
}

/// Random sequences, compared after every update.
const SEQUENCES: usize = 40;
const UPDATES: usize = 8;

// Random sequences of updates on two surfaces at once, through one
// converter (whose uniforms and uploaded planes the surfaces share), compared
// with upstream after every update.
#[test]
fn random_sequences_equal_upstream_after_every_update() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let mut rng = Rng(0x4441_0006);
    for sequence in 0..SEQUENCES {
        let first = random_surface(&mut rng);
        let second = random_surface(&mut rng);
        let mut surfaces = [
            random_sides(&gpu, &mut rng, first),
            random_sides(&gpu, &mut rng, second),
        ];
        for step in 0..UPDATES {
            let which = usize::from(rng.chance(50));
            let surface = surfaces[which].surface;
            let update = random_update(&mut rng, surface);
            surfaces[which].apply(
                &gpu,
                &mut converter,
                &update,
                &format!("sequence {sequence}, update {step}"),
            );
        }
    }
}

// Pictures of a laptop's and of this machine's session size: a whole
// update in AVC444v2 from NV12 surfaces, then luma-only and chroma-only
// updates in parts, in both layouts.
#[test]
fn pictures_of_real_sizes_equal_upstream() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let mut rng = Rng(0x4441_0007);
    let imported = Kind {
        chroma: ChromaKind::Nv12,
        values: Values::Noise,
        source: Source::Gpu,
    };
    let uploaded = Kind {
        chroma: ChromaKind::Planar,
        values: Values::Smooth,
        source: Source::Memory,
    };
    for surface @ (width, height) in [(1366u16, 768u16), (1428, 1296)] {
        let mut sides = Surface::plain(&gpu, surface);
        let lines = [
            rect(100, 50, 700, 400),
            rect(width - 66, height - 68, width, height),
        ];
        let cursor = [rect(0, 0, width, 1), rect(683, 383, 900, 501)];
        for update in [
            both(
                &mut rng,
                surface,
                Avc444Layout::V2,
                imported,
                &[whole(surface)],
            ),
            luma_only(&mut rng, surface, uploaded, &lines),
            chroma_only(&mut rng, surface, Avc444Layout::V2, imported, &cursor),
            both(&mut rng, surface, Avc444Layout::V1, uploaded, &lines),
            chroma_only(
                &mut rng,
                surface,
                Avc444Layout::V1,
                imported,
                &[whole(surface)],
            ),
        ] {
            sides.apply(&gpu, &mut converter, &update, "real size");
        }
    }
}

// The state read back becomes upstream's frame with the same planes, and
// upstream's frame restores a new state to the same planes; a restored
// state then takes updates as upstream's frame does.
#[test]
fn the_state_goes_back_to_upstream_and_comes_from_it() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let mut rng = Rng(0x4441_0008);
    for surface in [(17, 9), (33, 47), (64, 18), (1, 1), (35, 3)] {
        let mut sides = Surface::plain(&gpu, surface);
        for _ in 0..4 {
            let update = random_update(&mut rng, surface);
            sides.apply(&gpu, &mut converter, &update, "before the hand-over");
        }
        let expected = texels(&sides.reference);

        let read = sides
            .state
            .read(
                &gpu.device,
                &gpu.queue,
                crate::renderer::session_picture::wait_for_gpu,
            )
            .expect("read back");
        assert_eq!(read.surface, surface);
        assert!(
            read.texels == gpu.read(sides.state.texture()),
            "the texture's texels"
        );
        let back = upstream_frame(&read).expect("the texture's texels");
        assert!(
            texels(&back) == expected,
            "{surface:?}: the frame from the GPU's state has upstream's planes"
        );
        let short = Avc444Texels {
            surface,
            texels: read.texels[4..].to_vec(),
        };
        assert!(
            matches!(upstream_frame(&short), Err(HandOverError::Length { .. })),
            "texels of another size"
        );

        // Restored into a state that had updates of its own: the frame's
        // picture replaces them all.
        let mut overwritten = Surface::plain(&gpu, surface);
        for _ in 0..3 {
            let update = random_update(&mut rng, surface);
            overwritten.apply(&gpu, &mut converter, &update, "before a restore over it");
        }
        converter
            .restore(
                &gpu.device,
                &gpu.queue,
                &mut overwritten.state,
                &sides.reference,
            )
            .expect("a frame of the surface's size");
        overwritten.reference = sides.reference.clone();
        overwritten.compare(&gpu, "restored over updates");
        let update = random_update(&mut rng, surface);
        overwritten.apply(
            &gpu,
            &mut converter,
            &update,
            "after a restore over updates",
        );

        let mut restored = Surface::plain(&gpu, surface);
        converter
            .restore(
                &gpu.device,
                &gpu.queue,
                &mut restored.state,
                &sides.reference,
            )
            .expect("a frame of the surface's size");
        restored.reference = sides.reference.clone();
        restored.compare(&gpu, "restored");
        for _ in 0..3 {
            let update = random_update(&mut rng, surface);
            restored.apply(&gpu, &mut converter, &update, "after the restore");
        }

        let other = Yuv444Frame::new(surface.0 + 1, surface.1);
        let refused = converter.restore(&gpu.device, &gpu.queue, &mut restored.state, &other);
        assert!(
            matches!(refused, Err(RestoreError::Size { frame, state }) if frame == (surface.0 + 1, surface.1) && state == surface),
            "{refused:?}"
        );
        restored.compare(&gpu, "after a refused restore");
    }
}
