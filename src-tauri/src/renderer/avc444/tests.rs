//! The GPU state against upstream's frame (task 4.1's done-when): the same
//! updates go to an [`Avc444State`] and to upstream's `Yuv444Frame`, and
//! after every update the state's every texel equals upstream's planes
//! (read through `split`) and the target's every pixel equals what upstream
//! paints, all four channels. Views come from main memory and as GPU views
//! (planar, and NV12 as a hardware decoder's import has them), with coded
//! sizes beyond the visible one whose padding must never be read.
//!
//! The GPU tests take the layer's backends (`testing::gpu`) and skip with a
//! note on a machine without a GPU; Linux CI runs them on its software GL
//! adapter, Windows CI on WARP.

use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};

use super::reference::{Painted, Rng, padded, texels, upstream_rects, upstream_view};
use super::*;
use crate::renderer::import::ImportedPlanes;
use crate::renderer::session_picture::testing;
use crate::renderer::yuv::{Chroma, YuvMatrix};

/// What a target holds before anything is painted; its alpha is never
/// painted (always 255), so it cannot pass for a converted pixel.
const FILL: [u8; 4] = [1, 2, 3, 4];

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

/// The layer's device, or `None` with a note on a machine without a GPU.
fn gpu() -> Option<Gpu> {
    let Some((device, queue)) = testing::gpu() else {
        eprintln!("skipped: no GPU");
        return None;
    };
    Some(Gpu { device, queue })
}

impl Gpu {
    fn converter(&self) -> Avc444Converter {
        Avc444Converter::new(&self.device, wgpu::TextureFormat::Rgba8Unorm)
    }

    fn state(&self, surface: (u16, u16)) -> Avc444State {
        Avc444State::new(&self.device, &self.queue, surface.0, surface.1).expect("a test surface")
    }

    /// A target of `size` holding `FILL`.
    fn target(&self, (width, height): (u32, u32)) -> wgpu::Texture {
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        self.queue.write_texture(
            texture.as_image_copy(),
            &FILL.repeat((width * height) as usize),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            size,
        );
        texture
    }

    fn read(&self, texture: &wgpu::Texture) -> Vec<u8> {
        testing::read_back(&self.device, &self.queue, texture)
    }

    /// A plane texture of `format` and `size` holding `data`, whose rows are
    /// `stride` bytes apart.
    fn plane(
        &self,
        format: wgpu::TextureFormat,
        (width, height): (u32, u32),
        data: &[u8],
        stride: u32,
    ) -> wgpu::TextureView {
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        self.queue.write_texture(
            texture.as_image_copy(),
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(height),
            },
            size,
        );
        texture.create_view(&Default::default())
    }
}

/// How a test hands a view's planes to the converter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// [`ViewPlanes::Memory`]: the converter uploads the visible planes.
    Memory,
    /// [`ViewPlanes::Gpu`]: textures of the coded size, padding included.
    Gpu,
}

/// How a view's chroma is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChromaKind {
    Planar,
    Nv12,
}

/// What a view's samples look like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Values {
    /// Any byte: the reverse filter mostly replaces the average, and the
    /// transform clamps often.
    Noise,
    /// Close to one value per plane: the reverse filter mostly keeps the
    /// average.
    Smooth,
}

/// A decoded view for a test: planes of `coded` size of which `visible`
/// is the picture, in `chroma` layout.
fn picture(
    rng: &mut Rng,
    visible: (u32, u32),
    coded: (u32, u32),
    chroma: ChromaKind,
    values: Values,
) -> YuvFrame {
    let (chroma_width, chroma_height) = (coded.0.div_ceil(2), coded.1.div_ceil(2));
    let mut plane = |samples: u32| -> Vec<u8> {
        let base = rng.byte();
        (0..samples)
            .map(|_| match values {
                Values::Noise => rng.byte(),
                Values::Smooth => base.saturating_add(rng.byte() % 6).saturating_sub(3),
            })
            .collect()
    };
    let y = plane(coded.0 * coded.1);
    let (u, v) = (
        plane(chroma_width * chroma_height),
        plane(chroma_width * chroma_height),
    );
    let (chroma, chroma_stride) = match chroma {
        ChromaKind::Planar => (Chroma::Planar { u, v }, chroma_width),
        ChromaKind::Nv12 => (
            Chroma::Interleaved(u.iter().zip(&v).flat_map(|(u, v)| [*u, *v]).collect()),
            chroma_width * 2,
        ),
    };
    YuvFrame {
        width: visible.0,
        height: visible.1,
        y,
        y_stride: coded.0,
        chroma,
        chroma_stride,
        // Not read for AVC444, as upstream does not.
        matrix: YuvMatrix::Bt601Limited,
    }
}

/// One view of a test update.
struct TestView {
    frame: YuvFrame,
    coded: (u32, u32),
    rects: Vec<SurfaceRect>,
    source: Source,
}

/// A view's planes as GPU textures of the coded size: planar as two R8
/// views, NV12 as a hardware decoder's import (an R8 and an RG8 view).
enum GpuPlanes {
    Planar {
        luma: wgpu::TextureView,
        u: wgpu::TextureView,
        v: wgpu::TextureView,
        visible: PictureSize,
    },
    Imported(ImportedPlanes),
}

impl GpuPlanes {
    fn new(gpu: &Gpu, view: &TestView) -> Self {
        let frame = &view.frame;
        let chroma_size = (view.coded.0.div_ceil(2), view.coded.1.div_ceil(2));
        let luma = gpu.plane(
            wgpu::TextureFormat::R8Unorm,
            view.coded,
            &frame.y,
            frame.y_stride,
        );
        let visible = frame.visible();
        match &frame.chroma {
            Chroma::Planar { u, v } => Self::Planar {
                luma,
                u: gpu.plane(
                    wgpu::TextureFormat::R8Unorm,
                    chroma_size,
                    u,
                    frame.chroma_stride,
                ),
                v: gpu.plane(
                    wgpu::TextureFormat::R8Unorm,
                    chroma_size,
                    v,
                    frame.chroma_stride,
                ),
                visible,
            },
            Chroma::Interleaved(uv) => Self::Imported(
                ImportedPlanes::new(
                    luma,
                    gpu.plane(
                        wgpu::TextureFormat::Rg8Unorm,
                        chroma_size,
                        uv,
                        frame.chroma_stride,
                    ),
                    visible,
                )
                .expect("textures of at least the visible size"),
            ),
        }
    }

    fn views(&self) -> PlaneViews<'_> {
        match self {
            Self::Planar {
                luma,
                u,
                v,
                visible,
            } => PlaneViews {
                luma,
                chroma: ChromaViews::Planar { u, v },
                matrix: YuvMatrix::Bt601Limited,
                visible: *visible,
            },
            Self::Imported(planes) => planes.views(YuvMatrix::Bt601Limited),
        }
    }
}

/// One update of a test: what upstream's `decode_avc444` would get.
struct TestUpdate {
    main: Option<TestView>,
    auxiliary: Option<(Avc444Layout, TestView)>,
}

impl TestUpdate {
    fn describe(&self) -> String {
        let view = |view: &TestView| {
            format!(
                "{}x{} coded {:?} {:?} {} rects {:?}",
                view.frame.width,
                view.frame.height,
                view.coded,
                view.source,
                match view.frame.chroma {
                    Chroma::Planar { .. } => "I420",
                    Chroma::Interleaved(_) => "NV12",
                },
                view.rects
            )
        };
        format!(
            "main [{}], auxiliary [{}]",
            self.main.as_ref().map(view).unwrap_or_default(),
            self.auxiliary
                .as_ref()
                .map(|(layout, auxiliary)| format!("{layout:?} {}", view(auxiliary)))
                .unwrap_or_default()
        )
    }
}

/// A surface on both sides: the GPU's state and target, upstream's frame
/// and the target it paints.
struct Surface {
    surface: (u16, u16),
    state: Avc444State,
    target: wgpu::Texture,
    origin: OutputPoint,
    reference: Yuv444Frame,
    painted: Painted,
}

impl Surface {
    fn new(gpu: &Gpu, surface: (u16, u16), origin: OutputPoint, target: (u32, u32)) -> Self {
        Self {
            surface,
            state: gpu.state(surface),
            target: gpu.target(target),
            origin,
            reference: Yuv444Frame::new(surface.0, surface.1),
            painted: Painted::filled(target.0, target.1, FILL),
        }
    }

    /// A surface whose target is its own size, at the target's corner.
    fn plain(gpu: &Gpu, surface: (u16, u16)) -> Self {
        Self::new(
            gpu,
            surface,
            OutputPoint { x: 0, y: 0 },
            (u32::from(surface.0), u32::from(surface.1)),
        )
    }

    /// Applies `update` on both sides and compares the state and the
    /// target; `what` names the case in a failure.
    fn apply(
        &mut self,
        gpu: &Gpu,
        converter: &mut Avc444Converter,
        update: &TestUpdate,
        what: &str,
    ) {
        // Upstream first, in `decode_avc444`'s order.
        if let Some(main) = &update.main {
            self.reference
                .apply_main_view(&upstream_view(&main.frame), &upstream_rects(&main.rects));
        }
        if let Some((layout, auxiliary)) = &update.auxiliary {
            self.reference.apply_auxiliary_view(
                *layout,
                &upstream_view(&auxiliary.frame),
                &upstream_rects(&auxiliary.rects),
            );
        }
        let painted = update
            .main
            .iter()
            .chain(update.auxiliary.as_ref().map(|(_, auxiliary)| auxiliary))
            .flat_map(|view| view.rects.iter().copied());
        self.painted.paint(&self.reference, painted, self.origin);

        let gpu_planes =
            |view: &TestView| (view.source == Source::Gpu).then(|| GpuPlanes::new(gpu, view));
        let main_planes = update.main.as_ref().and_then(gpu_planes);
        let auxiliary_planes = update
            .auxiliary
            .as_ref()
            .and_then(|(_, view)| gpu_planes(view));
        let main = update
            .main
            .as_ref()
            .map(|view| view_update(view, main_planes.as_ref()));
        let auxiliary = update
            .auxiliary
            .as_ref()
            .map(|(layout, view)| AuxiliaryUpdate {
                layout: *layout,
                view: view_update(view, auxiliary_planes.as_ref()),
            });
        converter
            .apply(
                &gpu.device,
                &gpu.queue,
                &mut self.state,
                Avc444Update { main, auxiliary },
                self.origin,
                &self.target,
            )
            .expect("planes that hold their rows");
        self.compare(gpu, &format!("{what}: {}", update.describe()));
    }

    /// The state's texels against upstream's planes, and the target against
    /// what upstream painted.
    fn compare(&self, gpu: &Gpu, what: &str) {
        let (stride, _) = padded(self.surface.0, self.surface.1);
        let state = gpu.read(self.state.texture());
        let expected = texels(&self.reference);
        if let Some((x, y, got, want)) = first_difference(&state, &expected, stride) {
            panic!(
                "surface {:?}, {what}: state texel ({x}, {y}) is {got:?} (Y, U, V, 0), upstream's {want:?}",
                self.surface
            );
        }
        let target = gpu.read(&self.target);
        let width = self.painted.width as usize;
        if let Some((x, y, got, want)) = first_difference(&target, &self.painted.pixels, width) {
            panic!(
                "surface {:?} at {:?}, {what}: target pixel ({x}, {y}) is {got:?}, upstream painted {want:?}",
                self.surface, self.origin
            );
        }
    }
}

/// `view` for the converter: its GPU textures when it has them, its planes
/// in memory otherwise.
fn view_update<'a>(view: &'a TestView, on_gpu: Option<&'a GpuPlanes>) -> ViewUpdate<'a> {
    ViewUpdate {
        planes: match on_gpu {
            Some(planes) => ViewPlanes::Gpu(planes.views()),
            None => ViewPlanes::Memory(&view.frame),
        },
        rects: &view.rects,
    }
}

/// The first texel where `got` and `want` (four bytes a texel, `width`
/// texels a row) differ, with both values.
fn first_difference(
    got: &[u8],
    want: &[u8],
    width: usize,
) -> Option<(usize, usize, [u8; 4], [u8; 4])> {
    assert_eq!(got.len(), want.len(), "the read-back's size");
    let (got, _) = got.as_chunks::<4>();
    let (want, _) = want.as_chunks::<4>();
    got.iter()
        .zip(want)
        .position(|(got, want)| got != want)
        .map(|at| (at % width, at / width, got[at], want[at]))
}

fn rect(left: u16, top: u16, right: u16, bottom: u16) -> SurfaceRect {
    SurfaceRect::new(left, top, right, bottom).expect("an ordered rectangle")
}

fn whole(surface: (u16, u16)) -> SurfaceRect {
    rect(0, 0, surface.0, surface.1)
}

/// The size of the picture a decoder gives for `surface`: whole
/// macroblocks.
fn coded_size(surface: (u16, u16)) -> (u32, u32) {
    (
        u32::from(surface.0).next_multiple_of(16),
        u32::from(surface.1).next_multiple_of(16),
    )
}

/// How a test view is made: its picture's layout, values and source.
#[derive(Debug, Clone, Copy)]
struct Kind {
    chroma: ChromaKind,
    values: Values,
    source: Source,
}

impl Kind {
    /// Every combination of chroma layout and source, with noise.
    fn all() -> [Self; 4] {
        let kind = |chroma, source| Self {
            chroma,
            values: Values::Noise,
            source,
        };
        [
            kind(ChromaKind::Planar, Source::Memory),
            kind(ChromaKind::Nv12, Source::Memory),
            kind(ChromaKind::Planar, Source::Gpu),
            kind(ChromaKind::Nv12, Source::Gpu),
        ]
    }

    fn smooth(self) -> Self {
        Self {
            values: Values::Smooth,
            ..self
        }
    }
}

/// A view of `visible` size whose planes are a few texels larger (the
/// padding holds noise, which must never show), covering `rects`.
fn view(rng: &mut Rng, visible: (u32, u32), kind: Kind, rects: &[SurfaceRect]) -> TestView {
    let coded = (visible.0 + rng.between(0, 3), visible.1 + rng.between(0, 3));
    TestView {
        frame: picture(rng, visible, coded, kind.chroma, kind.values),
        coded,
        rects: rects.to_vec(),
        source: kind.source,
    }
}

/// Both views, of a decoder's size for `surface`, over `rects`.
fn both(
    rng: &mut Rng,
    surface: (u16, u16),
    layout: Avc444Layout,
    kind: Kind,
    rects: &[SurfaceRect],
) -> TestUpdate {
    let visible = coded_size(surface);
    TestUpdate {
        main: Some(view(rng, visible, kind, rects)),
        auxiliary: Some((layout, view(rng, visible, kind, rects))),
    }
}

/// A luma-only update: the main view alone.
fn luma_only(rng: &mut Rng, surface: (u16, u16), kind: Kind, rects: &[SurfaceRect]) -> TestUpdate {
    TestUpdate {
        main: Some(view(rng, coded_size(surface), kind, rects)),
        auxiliary: None,
    }
}

/// A chroma-only update: the auxiliary view alone.
fn chroma_only(
    rng: &mut Rng,
    surface: (u16, u16),
    layout: Avc444Layout,
    kind: Kind,
    rects: &[SurfaceRect],
) -> TestUpdate {
    TestUpdate {
        main: None,
        auxiliary: Some((layout, view(rng, coded_size(surface), kind, rects))),
    }
}

const LAYOUTS: [Avc444Layout; 2] = [Avc444Layout::V1, Avc444Layout::V2];

/// Surfaces with odd and even sides, sides below a macroblock and sides of
/// several, square and not.
const SIZES: [(u16, u16); 7] = [
    (1, 1),
    (3, 5),
    (17, 9),
    (16, 16),
    (2, 33),
    (33, 47),
    (64, 18),
];

// A new state holds what upstream's new frame holds: Y 0, U and V 128 in
// every padded texel.
#[test]
fn a_new_state_is_upstreams_new_frame() {
    let Some(gpu) = gpu() else { return };
    for surface in SIZES {
        Surface::plain(&gpu, surface).compare(&gpu, "new");
    }
}

// A surface without a pixel, or beyond the GPU's largest texture once
// padded, gets no state.
#[test]
fn a_state_needs_a_texture_of_the_padded_size() {
    let Some(gpu) = gpu() else { return };
    let max = gpu.device.limits().max_texture_dimension_2d;
    let refused = |width, height| {
        Avc444State::new(&gpu.device, &gpu.queue, width, height).expect_err("no state")
    };
    assert_eq!(
        refused(0, 5),
        StateSizeError::Empty {
            width: 0,
            height: 5
        }
    );
    assert_eq!(
        refused(7, 0),
        StateSizeError::Empty {
            width: 7,
            height: 0
        }
    );
    assert!(refused(0, 5).to_string().contains("no pixel"));
    // The largest the GPU takes is a multiple of 16; one pixel more pads to
    // the next macroblock.
    if let Ok(beyond) = u16::try_from(max + 1) {
        assert_eq!(
            refused(beyond, 1),
            StateSizeError::TooLarge {
                width: beyond,
                height: 1,
                max
            }
        );
    }
    let state = gpu.state((17, 9));
    assert_eq!(state.surface(), (17, 9));
    let size = state.texture().size();
    assert_eq!((size.width, size.height), (32, 16), "padded to macroblocks");
}

// Both views in one update over the whole surface, for both layouts, every
// size, planar and NV12 chroma, from memory and as GPU views; then a second
// update over the first, with smooth values.
#[test]
fn both_views_in_one_update_equal_upstream() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let mut rng = Rng(0x4441_0001);
    for layout in LAYOUTS {
        for kind in Kind::all() {
            for surface in SIZES {
                let mut sides = Surface::plain(&gpu, surface);
                let rects = [whole(surface)];
                let what = format!("{layout:?}, {kind:?}");
                let first = both(&mut rng, surface, layout, kind, &rects);
                sides.apply(&gpu, &mut converter, &first, &what);
                let second = both(&mut rng, surface, layout, kind.smooth(), &rects);
                sides.apply(&gpu, &mut converter, &second, &what);
            }
        }
    }
}

// Luma-only then chroma-only, and chroma-only then luma-only, starting from
// a new state (whose chroma the first chroma-only update meets) and over
// earlier updates, whole and in parts.
#[test]
fn luma_only_and_chroma_only_updates_combine_with_what_is_there() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let mut rng = Rng(0x4441_0002);
    for layout in LAYOUTS {
        for kind in Kind::all() {
            for surface in [(17, 9), (33, 47), (1, 1)] {
                let all = [whole(surface)];
                let part = [rect(1, 2, 12, 7)];
                let other = [rect(4, 0, 9, 3), rect(0, 5, 3, 9)];
                let what = format!("{layout:?}, {kind:?}");

                let mut luma_first = Surface::plain(&gpu, surface);
                for update in [
                    luma_only(&mut rng, surface, kind, &all),
                    chroma_only(&mut rng, surface, layout, kind, &all),
                    luma_only(&mut rng, surface, kind.smooth(), &part),
                    chroma_only(&mut rng, surface, layout, kind, &other),
                    both(&mut rng, surface, layout, kind, &part),
                    chroma_only(&mut rng, surface, layout, kind.smooth(), &all),
                ] {
                    luma_first.apply(&gpu, &mut converter, &update, &what);
                }

                let mut chroma_first = Surface::plain(&gpu, surface);
                for update in [
                    chroma_only(&mut rng, surface, layout, kind, &part),
                    chroma_only(&mut rng, surface, layout, kind.smooth(), &all),
                    luma_only(&mut rng, surface, kind, &other),
                    luma_only(&mut rng, surface, kind, &all),
                    chroma_only(&mut rng, surface, layout, kind, &other),
                ] {
                    chroma_first.apply(&gpu, &mut converter, &update, &what);
                }
            }
        }
    }
}

// Rectangles at every edge and corner, single pixels, rectangles across the
// picture's edges and beyond them, empty ones at odd positions (upstream
// widens those to chroma blocks too), each alone and with the other view
// elsewhere; the surface at an origin of a target that cuts it.
#[test]
fn rectangles_at_every_edge_and_corner_equal_upstream() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let mut rng = Rng(0x4441_0003);
    for surface @ (width, height) in [(17u16, 9u16), (32, 16), (5, 5)] {
        let (w, h) = (width, height);
        let rects = [
            rect(0, 0, w, 1),     // the top row
            rect(0, h - 1, w, h), // the bottom row
            rect(0, 0, 1, h),     // the left column
            rect(w - 1, 0, w, h), // the right column
            rect(0, 0, 1, 1),     // each corner pixel
            rect(w - 1, 0, w, 1),
            rect(0, h - 1, 1, h),
            rect(w - 1, h - 1, w, h),
            rect(1, 1, 2, 2),                 // a pixel at odd coordinates
            rect(2, 1, 3, 4),                 // odd top, even left
            rect(1, 2, 4, 3),                 // odd left, even top
            rect(w / 2, h / 2, w + 9, h + 9), // across the bottom-right corner
            rect(w, 0, w + 4, h),             // just right of the picture
            rect(0, h, w, h + 3),             // just below it
            rect(w + 1, h + 1, w + 3, h + 3), // beyond both
            rect(3, 3, 3, 3),                 // empty, at odd coordinates
            rect(1, 0, 1, h),                 // no width, odd column
            rect(0, 3, w, 3),                 // no height, odd row
            rect(0, 0, 0, 0),                 // empty at the corner
            whole(surface),
        ];
        let origins = [
            (OutputPoint { x: 0, y: 0 }, (u32::from(w), u32::from(h))),
            // The target cuts the surface's right and bottom.
            (OutputPoint { x: 3, y: 2 }, (u32::from(w) + 1, u32::from(h))),
            // A target larger than the surface: nothing lands outside it.
            (
                OutputPoint { x: 1, y: 4 },
                (u32::from(w) + 9, u32::from(h) + 7),
            ),
        ];
        for layout in LAYOUTS {
            for (origin, target) in origins {
                let what = format!("{layout:?} at {origin:?} in {target:?}");
                let mut sides = Surface::new(&gpu, surface, origin, target);
                let kinds = Kind::all();
                for (index, each) in rects.iter().enumerate() {
                    let kind = kinds[index % kinds.len()];
                    let elsewhere = rects[(index * 7 + 3) % rects.len()];
                    for update in [
                        both(&mut rng, surface, layout, kind, &[*each]),
                        luma_only(&mut rng, surface, kind, &[*each]),
                        chroma_only(&mut rng, surface, layout, kind, &[*each]),
                        TestUpdate {
                            main: Some(view(&mut rng, coded_size(surface), kind, &[*each])),
                            auxiliary: Some((
                                layout,
                                view(&mut rng, coded_size(surface), kind, &[elsewhere]),
                            )),
                        },
                    ] {
                        sides.apply(&gpu, &mut converter, &update, &what);
                    }
                }
            }
        }
    }
}

// Views of another size than the surface: smaller (upstream stops at the
// view's last row and column, and AVC444's odd rows need a row eight below),
// larger, and widths that are not whole macroblocks (AVC444v2 places V at
// half the width rounded up to a macroblock).
#[test]
fn views_of_other_sizes_than_the_surface_equal_upstream() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let mut rng = Rng(0x4441_0004);
    let surface = (40, 40);
    let visibles = [
        (24, 17),
        (40, 40),
        (20, 20),
        (33, 25),
        (1, 1),
        (7, 9),
        (48, 48),
        (64, 9),
        (17, 64),
    ];
    for layout in LAYOUTS {
        for (index, visible) in visibles.into_iter().enumerate() {
            let kind = Kind::all()[index % 4];
            let what = format!("{layout:?}, {kind:?}, views {visible:?}");
            let mut sides = Surface::plain(&gpu, surface);
            let all = [whole(surface)];
            let parts = [rect(3, 5, 29, 21), rect(15, 15, 40, 40)];
            for update in [
                TestUpdate {
                    main: Some(view(&mut rng, visible, kind, &all)),
                    auxiliary: Some((layout, view(&mut rng, visible, kind, &all))),
                },
                TestUpdate {
                    main: None,
                    auxiliary: Some((layout, view(&mut rng, visible, kind.smooth(), &parts))),
                },
                TestUpdate {
                    main: Some(view(&mut rng, visible, kind, &parts)),
                    auxiliary: None,
                },
            ] {
                sides.apply(&gpu, &mut converter, &update, &what);
            }
        }
    }
}

// Planes in memory that do not hold their rows are refused before anything
// is drawn: neither the state nor the target changes.
#[test]
fn refused_planes_change_nothing() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let mut rng = Rng(0x4441_0005);
    let surface = (17, 9);
    let kind = Kind::all()[0];
    let mut sides = Surface::plain(&gpu, surface);
    sides.apply(
        &gpu,
        &mut converter,
        &both(&mut rng, surface, Avc444Layout::V2, kind, &[whole(surface)]),
        "before",
    );
    let good = view(&mut rng, coded_size(surface), kind, &[whole(surface)]);
    let mut short = view(&mut rng, coded_size(surface), kind, &[whole(surface)]);
    short.frame.y.truncate(10);
    let refused = converter.apply(
        &gpu.device,
        &gpu.queue,
        &mut sides.state,
        Avc444Update {
            main: Some(view_update(&good, None)),
            auxiliary: Some(AuxiliaryUpdate {
                layout: Avc444Layout::V1,
                view: view_update(&short, None),
            }),
        },
        sides.origin,
        &sides.target,
    );
    assert_eq!(refused, Err(PlaneError::Malformed { plane: "Y" }));
    sides.compare(&gpu, "after a refused update");
}

// A view without a pixel (no decoder gives one, but the render thread must
// not fail on it): upstream takes nothing from it and still paints its
// rectangles.
#[test]
fn a_view_without_a_pixel_writes_nothing_and_its_rectangles_are_painted() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let mut rng = Rng(0x4441_0009);
    let surface = (17, 9);
    let kind = Kind::all()[0];
    for layout in LAYOUTS {
        let mut sides = Surface::plain(&gpu, surface);
        let first = both(&mut rng, surface, layout, kind, &[whole(surface)]);
        sides.apply(&gpu, &mut converter, &first, "before");
        for (main, auxiliary) in [((0, 0), (32, 16)), ((32, 16), (0, 9)), ((5, 0), (0, 0))] {
            let update = TestUpdate {
                main: Some(view(&mut rng, main, kind, &[rect(2, 1, 9, 6)])),
                auxiliary: Some((
                    layout,
                    view(&mut rng, auxiliary, kind, &[rect(8, 3, 17, 9)]),
                )),
            };
            sides.apply(
                &gpu,
                &mut converter,
                &update,
                &format!("{layout:?}, empty views"),
            );
        }
    }
}

mod limits;
mod sequences;
