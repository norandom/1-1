//! The converter's plane views and rectangles (spec rdp-h264-zero-copy, task
//! 3.2): every converted pixel equals upstream's CPU conversion of the same
//! planes, and nothing outside the rectangles is written. The GPU tests skip
//! with a note on machines without a GPU, as the other GPU tests do; the
//! clipping arithmetic and the plane checks run everywhere.

use std::ops::Range;

use super::*;

/// What the target holds before a conversion. Its alpha is never written by
/// the conversion (always 255), so it cannot be mistaken for a picture pixel.
const FILL: [u8; 4] = [1, 2, 3, 4];

/// The byte every padding position of a plane holds (beyond the visible
/// width in a row, or below the visible rows).
const LUMA_PADDING: u8 = 0;
const CHROMA_PADDING: u8 = 255;

fn rect(left: u16, top: u16, right: u16, bottom: u16) -> SurfaceRect {
    SurfaceRect::new(left, top, right, bottom).expect("a valid rectangle")
}

fn whole(frame: &YuvFrame) -> SurfaceRect {
    rect(
        0,
        0,
        u16::try_from(frame.width).expect("a test picture"),
        u16::try_from(frame.height).expect("a test picture"),
    )
}

const ORIGIN: OutputPoint = OutputPoint { x: 0, y: 0 };

/// An I420 picture of `width` x `height` visible pixels in planes of
/// `coded` size (chroma rounded up). Visible values depend only on the
/// pixel's position and `seed`, so pictures with different coded sizes show
/// the same; padding holds `LUMA_PADDING` and `CHROMA_PADDING`.
fn i420(width: u32, height: u32, coded: (u32, u32), seed: u32) -> YuvFrame {
    let (coded_width, coded_height) = coded;
    assert!(width <= coded_width && height <= coded_height);
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let (coded_chroma_width, coded_chroma_height) =
        (coded_width.div_ceil(2), coded_height.div_ceil(2));
    let plane =
        |plane_width, plane_height, stride, rows, padding, value: &dyn Fn(u32, u32) -> u8| {
            let mut data = vec![padding; (stride * rows) as usize];
            for y in 0..plane_height {
                for x in 0..plane_width {
                    data[(y * stride + x) as usize] = value(x, y);
                }
            }
            data
        };
    let y = plane(
        width,
        height,
        coded_width,
        coded_height,
        LUMA_PADDING,
        &|x, y| ((x * 7 + y * 31 + seed * 5) % 256) as u8,
    );
    let u = plane(
        chroma_width,
        chroma_height,
        coded_chroma_width,
        coded_chroma_height,
        CHROMA_PADDING,
        &|x, y| ((x * 13 + y * 3 + seed * 11) % 256) as u8,
    );
    let v = plane(
        chroma_width,
        chroma_height,
        coded_chroma_width,
        coded_chroma_height,
        CHROMA_PADDING,
        &|x, y| (255 - (x * 29 + y * 17 + seed * 7) % 256) as u8,
    );
    YuvFrame {
        width,
        height,
        y,
        y_stride: coded_width,
        chroma: Chroma::Planar { u, v },
        chroma_stride: coded_chroma_width,
        matrix: YuvMatrix::Bt709FullRdpegfx,
    }
}

/// The same picture as NV12: U and V interleaved, padding included.
fn nv12(planar: &YuvFrame) -> YuvFrame {
    let Chroma::Planar { u, v } = &planar.chroma else {
        panic!("an I420 picture");
    };
    let uv = u.iter().zip(v).flat_map(|(u, v)| [*u, *v]).collect();
    YuvFrame {
        chroma: Chroma::Interleaved(uv),
        chroma_stride: planar.chroma_stride * 2,
        ..planar.clone()
    }
}

/// Upstream's CPU conversion of `frame`'s planes, as tight RGBA.
fn upstream(frame: &YuvFrame) -> Vec<u8> {
    let (u, v, chroma_stride) = match &frame.chroma {
        Chroma::Planar { u, v } => (u.clone(), v.clone(), frame.chroma_stride),
        Chroma::Interleaved(uv) => (
            uv.iter().step_by(2).copied().collect(),
            uv.iter().skip(1).step_by(2).copied().collect(),
            frame.chroma_stride / 2,
        ),
    };
    ironrdp_egfx::decode::Yuv420Frame::new(
        u16::try_from(frame.width).expect("a test picture"),
        u16::try_from(frame.height).expect("a test picture"),
        frame.y.clone(),
        frame.y_stride as usize,
        u,
        v,
        chroma_stride as usize,
    )
    .expect("valid planes")
    .to_rgba()
    .data()
    .to_vec()
}

/// The target as the conversion must leave it: `FILL`, and upstream's pixel
/// wherever a rectangle, clipped to the visible picture and moved to
/// `origin`, lands inside the target. A pixel-by-pixel model, independent of
/// the converter's clipping arithmetic.
fn expected(
    frame: &YuvFrame,
    rects: &[SurfaceRect],
    origin: OutputPoint,
    target: (u32, u32),
) -> Vec<u8> {
    let picture = upstream(frame);
    let (target_width, target_height) = target;
    let mut out = FILL.repeat((target_width * target_height) as usize);
    for rect in rects {
        for y in u32::from(rect.top())..u32::from(rect.bottom()) {
            for x in u32::from(rect.left())..u32::from(rect.right()) {
                if x >= frame.width || y >= frame.height {
                    continue;
                }
                let (tx, ty) = (
                    u64::from(origin.x) + u64::from(x),
                    u64::from(origin.y) + u64::from(y),
                );
                if tx >= u64::from(target_width) || ty >= u64::from(target_height) {
                    continue;
                }
                let from = ((y * frame.width + x) * 4) as usize;
                let to = ((ty * u64::from(target_width) + tx) * 4) as usize;
                out[to..to + 4].copy_from_slice(&picture[from..from + 4]);
            }
        }
    }
    out
}

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

/// A device on a real GPU, or none on a machine without one. Names the
/// adapter, so a run shows whether the GPU tests ran.
fn gpu() -> Option<Gpu> {
    let instance = wgpu::Instance::new(crate::renderer::display_path::instance_descriptor(
        wgpu::Backends::VULKAN | wgpu::Backends::GL | wgpu::Backends::METAL | wgpu::Backends::DX12,
    ));
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&Default::default())) else {
        eprintln!("skipped: no GPU adapter");
        return None;
    };
    let info = adapter.get_info();
    let Ok((device, queue)) = pollster::block_on(adapter.request_device(&Default::default()))
    else {
        eprintln!("skipped: no GPU device on {}", info.name);
        return None;
    };
    eprintln!("GPU: {} ({:?})", info.name, info.backend);
    Some(Gpu { device, queue })
}

impl Gpu {
    fn converter(&self) -> YuvConverter {
        YuvConverter::new(&self.device, wgpu::TextureFormat::Rgba8Unorm)
    }

    /// A render target of `width` x `height` holding `FILL`.
    fn target(&self, width: u32, height: u32) -> wgpu::Texture {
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

    /// A plane texture of `format` holding `data` with `stride`-byte rows.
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

    /// The texture's pixels as tight RGBA.
    fn read(&self, texture: &wgpu::Texture) -> Vec<u8> {
        let size = texture.size();
        let row = size.width * 4;
        let padded = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(padded * size.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(size.height),
                },
            },
            size,
        );
        self.queue.submit([encoder.finish()]);
        buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(std::time::Duration::from_secs(60)),
            })
            .expect("the GPU finishes the copy");
        let mapped = buffer
            .slice(..)
            .get_mapped_range()
            .expect("the read-back is mapped");
        mapped
            .chunks(padded as usize)
            .flat_map(|line| &line[..row as usize])
            .copied()
            .collect()
    }

    /// Converts `frame`'s planes into a fresh target of `target` size and
    /// reads it back.
    fn convert_planes(
        &self,
        converter: &mut YuvConverter,
        frame: &YuvFrame,
        rects: &[SurfaceRect],
        origin: OutputPoint,
        target: (u32, u32),
    ) -> Vec<u8> {
        let texture = self.target(target.0, target.1);
        converter
            .convert_planes(&self.device, &self.queue, frame, rects, origin, &texture)
            .expect("valid planes");
        self.read(&texture)
    }
}

/// Both layouts of a picture with every visible value the same.
fn layouts(planar: YuvFrame) -> [YuvFrame; 2] {
    let interleaved = nv12(&planar);
    [planar, interleaved]
}

fn layout(frame: &YuvFrame) -> &'static str {
    match frame.chroma {
        Chroma::Planar { .. } => "I420",
        Chroma::Interleaved(_) => "NV12",
    }
}

#[test]
fn whole_pictures_equal_upstream_for_i420_and_nv12() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    for (width, height) in [(37, 21), (1, 1), (2, 17), (17, 2), (3, 3), (64, 9)] {
        for frame in layouts(i420(width, height, (width, height), 1)) {
            let rects = [whole(&frame)];
            let got = gpu.convert_planes(&mut converter, &frame, &rects, ORIGIN, (width, height));
            assert!(
                got == upstream(&frame),
                "{} {width}x{height}: differs from upstream",
                layout(&frame)
            );
        }
    }
}

#[test]
fn only_the_rectangles_are_written() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let rects = [
        rect(30, 0, 37, 5),   // touches the right edge
        rect(0, 15, 10, 21),  // touches the bottom edge
        rect(36, 20, 37, 21), // the last pixel
        rect(5, 5, 6, 6),     // 1x1 at an odd position
        rect(3, 7, 10, 12),   // odd offset, odd size
        rect(8, 8, 20, 14),   // overlaps the next one
        rect(12, 10, 25, 18), // overlaps the one before
        rect(33, 18, 50, 40), // partly outside the picture
        rect(40, 0, 45, 5),   // wholly outside the picture
        rect(4, 4, 4, 9),     // empty
        rect(0, 0, 1, 21),    // the first column
    ];
    for frame in layouts(i420(37, 21, (37, 21), 2)) {
        let got = gpu.convert_planes(&mut converter, &frame, &rects, ORIGIN, (37, 21));
        assert!(
            got == expected(&frame, &rects, ORIGIN, (37, 21)),
            "{}: wrong pixels inside or outside the rectangles",
            layout(&frame)
        );
    }
}

#[test]
fn padding_of_a_larger_coded_size_never_shows() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    for ((width, height), coded) in [
        ((37, 21), (48, 32)),
        ((30, 18), (32, 32)),
        ((1, 1), (16, 16)),
        ((64, 9), (64, 16)),
    ] {
        let tight = i420(width, height, (width, height), 3);
        let rects = [rect(0, 0, 48, 32), rect(0, 0, 1, 1)];
        for (padded, tight) in layouts(i420(width, height, coded, 3))
            .iter()
            .zip(layouts(tight))
        {
            // A target larger than the picture: padding would land in it.
            let got = gpu.convert_planes(&mut converter, padded, &rects, ORIGIN, coded);
            assert!(
                got == expected(&tight, &rects, ORIGIN, coded),
                "{} {width}x{height} coded {coded:?}: padding or wrong pixels",
                layout(padded)
            );
        }
    }
}

#[test]
fn a_picture_at_an_origin_lands_there_clipped_to_the_target() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let rects = [rect(0, 0, 37, 21), rect(2, 3, 9, 8)];
    for origin in [
        OutputPoint { x: 5, y: 7 },
        OutputPoint { x: 30, y: 30 }, // partly outside the target
        OutputPoint { x: 60, y: 0 },  // wholly outside the target
        OutputPoint { x: 0, y: 39 },  // the target's last row
        OutputPoint {
            x: u32::MAX - 1,
            y: u32::MAX,
        },
    ] {
        for frame in layouts(i420(37, 21, (48, 32), 4)) {
            let got = gpu.convert_planes(&mut converter, &frame, &rects, origin, (50, 40));
            assert!(
                got == expected(&frame, &rects, origin, (50, 40)),
                "{} at {origin:?}: wrong pixels",
                layout(&frame)
            );
        }
    }
}

/// Planes uploaded by the converter and plane views made elsewhere (as a
/// hardware decoder's surface will be) take the same call and give the same
/// pixels, also for coded-size textures larger than the picture.
#[test]
fn plane_views_and_uploaded_planes_give_the_same_picture() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let (coded_width, coded_height) = (48, 32);
    let chroma_size = (coded_width / 2, coded_height / 2);
    let rects = [rect(0, 0, 37, 21), rect(3, 5, 4, 6)];
    let origin = OutputPoint { x: 3, y: 2 };
    for matrix in [YuvMatrix::Bt709FullRdpegfx, YuvMatrix::Bt601Limited] {
        let planar = YuvFrame {
            matrix,
            ..i420(37, 21, (coded_width, coded_height), 5)
        };
        for frame in layouts(planar) {
            let luma = gpu.plane(
                wgpu::TextureFormat::R8Unorm,
                (coded_width, coded_height),
                &frame.y,
                frame.y_stride,
            );
            let (u, v);
            let chroma = match &frame.chroma {
                Chroma::Planar {
                    u: u_plane,
                    v: v_plane,
                } => {
                    u = gpu.plane(
                        wgpu::TextureFormat::R8Unorm,
                        chroma_size,
                        u_plane,
                        frame.chroma_stride,
                    );
                    v = gpu.plane(
                        wgpu::TextureFormat::R8Unorm,
                        chroma_size,
                        v_plane,
                        frame.chroma_stride,
                    );
                    ChromaViews::Planar { u: &u, v: &v }
                }
                Chroma::Interleaved(uv) => {
                    u = gpu.plane(
                        wgpu::TextureFormat::Rg8Unorm,
                        chroma_size,
                        uv,
                        frame.chroma_stride,
                    );
                    ChromaViews::Interleaved(&u)
                }
            };
            let views = PlaneViews {
                luma: &luma,
                chroma,
                matrix,
                visible: PictureSize {
                    width: 37,
                    height: 21,
                },
            };
            let target = gpu.target(50, 40);
            converter.convert_views(&gpu.device, &gpu.queue, &views, &rects, origin, &target);
            let from_views = gpu.read(&target);
            let from_planes = gpu.convert_planes(&mut converter, &frame, &rects, origin, (50, 40));
            assert!(
                from_views == from_planes,
                "{} {matrix:?}: views and planes differ",
                layout(&frame)
            );
            if matrix == YuvMatrix::Bt709FullRdpegfx {
                assert!(
                    from_views == expected(&frame, &rects, origin, (50, 40)),
                    "{}: differs from upstream",
                    layout(&frame)
                );
            }
        }
    }
}

/// The converter keeps its plane textures between pictures; a picture of
/// another size or layout replaces them. Every picture is still exact.
#[test]
fn consecutive_pictures_each_convert_exactly() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let pictures = [
        nv12(&i420(37, 21, (37, 21), 6)),
        nv12(&i420(37, 21, (37, 21), 7)),
        i420(37, 21, (37, 21), 8),
        i420(20, 10, (32, 16), 9),
        i420(37, 21, (48, 32), 10),
        nv12(&i420(37, 21, (37, 21), 11)),
    ];
    for (index, frame) in pictures.iter().enumerate() {
        let rects = [whole(frame)];
        let got = gpu.convert_planes(&mut converter, frame, &rects, ORIGIN, (37, 21));
        assert!(
            got == expected(frame, &rects, ORIGIN, (37, 21)),
            "picture {index} ({}): differs from upstream",
            layout(frame)
        );
    }
}

#[test]
fn malformed_planes_are_refused_without_drawing() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    let mut frame = i420(37, 21, (37, 21), 12);
    frame.y.truncate(10);
    let target = gpu.target(37, 21);
    let rects = [whole(&frame)];
    let result = converter.convert_planes(&gpu.device, &gpu.queue, &frame, &rects, ORIGIN, &target);
    assert!(
        matches!(result, Err(PlaneError::Malformed { plane: "Y" })),
        "{result:?}"
    );
    assert!(
        gpu.read(&target) == FILL.repeat(37 * 21),
        "the target was written"
    );
}

/// `frame` with every plane cut right after its last visible row: rows are
/// `stride` apart, but the last one ends at the visible width.
fn short_last_rows(frame: &YuvFrame) -> YuvFrame {
    let cut = |data: &[u8], row_bytes: u32, stride: u32, rows: u32| {
        data[..(stride * (rows - 1) + row_bytes) as usize].to_vec()
    };
    let (chroma_width, chroma_height) = frame.chroma_size();
    let stride = frame.chroma_stride;
    YuvFrame {
        y: cut(&frame.y, frame.width, frame.y_stride, frame.height),
        chroma: match &frame.chroma {
            Chroma::Planar { u, v } => Chroma::Planar {
                u: cut(u, chroma_width, stride, chroma_height),
                v: cut(v, chroma_width, stride, chroma_height),
            },
            Chroma::Interleaved(uv) => {
                Chroma::Interleaved(cut(uv, chroma_width * 2, stride, chroma_height))
            }
        },
        ..frame.clone()
    }
}

/// Planes whose rows are wider than the picture and whose last row stops at
/// the visible width convert exactly, through both upload entries.
#[test]
fn planes_with_a_wider_stride_and_a_short_last_row_convert_exactly() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    for ((width, height), coded) in [
        ((37, 21), (48, 32)),
        ((5, 1), (16, 1)),
        ((2, 17), (16, 17)),
        ((1, 1), (16, 16)),
        ((64, 9), (300, 9)),
    ] {
        for full in layouts(i420(width, height, coded, 13)) {
            let short = short_last_rows(&full);
            assert!(short.y.len() < full.y.len(), "the luma plane is cut");
            let rects = [whole(&full)];
            let got = gpu.convert_planes(&mut converter, &short, &rects, ORIGIN, (width, height));
            assert!(
                got == upstream(&full),
                "{} {width}x{height} stride {}: convert_planes differs from upstream",
                layout(&full),
                coded.0
            );
            let target = gpu.target(width, height);
            converter.convert(&gpu.device, &gpu.queue, &short, &target);
            assert!(
                gpu.read(&target) == upstream(&full),
                "{} {width}x{height} stride {}: convert differs from upstream",
                layout(&full),
                coded.0
            );
        }
    }
}

// --- Without a GPU ---

fn upload(bytes: Range<usize>, first_row: u32, rows: u32, bytes_per_row: u32) -> RowUpload {
    RowUpload {
        bytes,
        first_row,
        rows,
        bytes_per_row,
    }
}

#[test]
fn a_short_last_row_is_uploaded_on_its_own() {
    // 37 visible bytes per row, rows 48 apart, the last row cut at 37.
    assert_eq!(
        row_uploads(48 * 20 + 37, 37, 48, 21),
        vec![upload(0..48 * 20, 0, 20, 48), upload(960..997, 20, 1, 37)]
    );
}

#[test]
fn a_plane_with_a_full_last_row_takes_one_upload() {
    assert_eq!(
        row_uploads(48 * 21, 37, 48, 21),
        vec![upload(0..48 * 21, 0, 21, 48)]
    );
    // Bytes beyond the last row are not handed over.
    assert_eq!(
        row_uploads(48 * 32, 37, 48, 21),
        vec![upload(0..48 * 21, 0, 21, 48)]
    );
}

#[test]
fn single_and_zero_row_planes_are_uploaded_within_their_bytes() {
    assert_eq!(row_uploads(37, 37, 48, 1), vec![upload(0..37, 0, 1, 37)]);
    assert_eq!(row_uploads(48, 37, 48, 1), vec![upload(0..48, 0, 1, 48)]);
    assert_eq!(row_uploads(0, 37, 48, 0), vec![]);
    assert_eq!(row_uploads(100, 37, 48, 0), vec![]);
}

/// wgpu-core 24 may read `bytes_per_row` bytes of every row of an upload,
/// the last one included, so no upload may need more bytes than it gets
/// (31 reads only the row's width; see `row_uploads`).
#[test]
fn no_upload_can_be_read_past_its_plane() {
    for row_bytes in [1, 2, 37, 256] {
        for stride in [row_bytes, row_bytes + 1, 256, 300] {
            if stride < row_bytes {
                continue;
            }
            for rows in 1..6 {
                let shortest = (stride * (rows - 1) + row_bytes) as usize;
                for len in [
                    shortest,
                    shortest + 1,
                    (stride * rows) as usize,
                    (stride * rows + 7) as usize,
                ] {
                    let uploads = row_uploads(len, row_bytes, stride, rows);
                    let mut next_row = 0;
                    for each in &uploads {
                        let case = format!(
                            "{row_bytes} bytes, stride {stride}, {rows} rows, {len} bytes: {each:?}"
                        );
                        assert!(each.bytes.end <= len, "past the plane: {case}");
                        assert_eq!(
                            each.bytes.len(),
                            (each.bytes_per_row * each.rows) as usize,
                            "wgpu may read more than it gets: {case}"
                        );
                        assert!(each.bytes_per_row >= row_bytes, "{case}");
                        assert_eq!(each.first_row, next_row, "{case}");
                        assert_eq!(
                            each.bytes.start,
                            (stride * each.first_row) as usize,
                            "{case}"
                        );
                        next_row += each.rows;
                    }
                    assert_eq!(next_row, rows, "every row once");
                }
            }
        }
    }
}

fn extent(width: u32, height: u32) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

fn scissor(x: u32, y: u32, width: u32, height: u32) -> Scissor {
    Scissor {
        x,
        y,
        width,
        height,
    }
}

const PICTURE: PictureSize = PictureSize {
    width: 37,
    height: 21,
};

#[test]
fn a_rectangle_inside_lands_unchanged_at_the_origin() {
    let at = |x, y| OutputPoint { x, y };
    assert_eq!(
        scissors(&[rect(3, 7, 10, 12)], PICTURE, at(0, 0), extent(37, 21)),
        vec![scissor(3, 7, 7, 5)]
    );
    assert_eq!(
        scissors(&[rect(3, 7, 10, 12)], PICTURE, at(5, 9), extent(100, 100)),
        vec![scissor(8, 16, 7, 5)]
    );
}

#[test]
fn rectangles_are_clipped_to_the_visible_picture() {
    let origin = OutputPoint { x: 0, y: 0 };
    let got = scissors(
        &[
            rect(33, 18, 50, 40),
            rect(0, 0, 48, 32),
            rect(37, 0, 40, 5),
            rect(0, 21, 5, 22),
        ],
        PICTURE,
        origin,
        extent(100, 100),
    );
    assert_eq!(got, vec![scissor(33, 18, 4, 3), scissor(0, 0, 37, 21)]);
}

#[test]
fn rectangles_are_clipped_to_the_target() {
    let got = scissors(
        &[rect(0, 0, 37, 21)],
        PICTURE,
        OutputPoint { x: 30, y: 30 },
        extent(50, 40),
    );
    assert_eq!(got, vec![scissor(30, 30, 20, 10)]);
    let beyond = scissors(
        &[rect(0, 0, 37, 21)],
        PICTURE,
        OutputPoint { x: 50, y: 0 },
        extent(50, 40),
    );
    assert_eq!(beyond, vec![]);
}

#[test]
fn empty_rectangles_and_pictures_give_nothing() {
    let origin = OutputPoint { x: 0, y: 0 };
    assert_eq!(
        scissors(&[rect(4, 4, 4, 9)], PICTURE, origin, extent(50, 40)),
        vec![]
    );
    assert_eq!(scissors(&[], PICTURE, origin, extent(50, 40)), vec![]);
    let nothing = PictureSize {
        width: 0,
        height: 0,
    };
    assert_eq!(
        scissors(&[rect(0, 0, 5, 5)], nothing, origin, extent(50, 40)),
        vec![]
    );
    assert_eq!(
        scissors(&[rect(0, 0, 5, 5)], PICTURE, origin, extent(0, 0)),
        vec![]
    );
}

#[test]
fn origins_at_the_end_of_the_coordinate_range_do_not_overflow() {
    let all = extent(u32::MAX, u32::MAX);
    let got = scissors(
        &[rect(0, 0, 5, 5), rect(3, 3, 4, 4)],
        PICTURE,
        OutputPoint {
            x: u32::MAX - 2,
            y: u32::MAX - 1,
        },
        all,
    );
    assert_eq!(got, vec![scissor(u32::MAX - 2, u32::MAX - 1, 2, 1)]);
    let past = scissors(
        &[rect(3, 3, 4, 4)],
        PICTURE,
        OutputPoint {
            x: u32::MAX,
            y: u32::MAX,
        },
        all,
    );
    assert_eq!(past, vec![]);
}

#[test]
fn well_formed_planes_pass_the_check() {
    for frame in layouts(i420(37, 21, (48, 32), 1)) {
        assert_eq!(check_planes(&frame, 8192), Ok(()), "{}", layout(&frame));
    }
    // Rows stop at the picture's width in the last row: nothing beyond it is
    // needed.
    let mut tight = i420(37, 21, (48, 21), 1);
    tight.y.truncate(48 * 20 + 37);
    assert_eq!(check_planes(&tight, 8192), Ok(()));
}

#[test]
fn malformed_planes_fail_the_check() {
    let planar = i420(37, 21, (37, 21), 1);
    let mut short_luma = planar.clone();
    short_luma.y.pop();
    assert_eq!(
        check_planes(&short_luma, 8192),
        Err(PlaneError::Malformed { plane: "Y" })
    );
    let narrow_luma = YuvFrame {
        y_stride: 36,
        ..planar.clone()
    };
    assert_eq!(
        check_planes(&narrow_luma, 8192),
        Err(PlaneError::Malformed { plane: "Y" })
    );
    let mut short_v = planar.clone();
    if let Chroma::Planar { v, .. } = &mut short_v.chroma {
        v.pop();
    }
    assert_eq!(
        check_planes(&short_v, 8192),
        Err(PlaneError::Malformed { plane: "V" })
    );
    let narrow_uv = YuvFrame {
        chroma_stride: 37,
        ..nv12(&planar)
    };
    assert_eq!(
        check_planes(&narrow_uv, 8192),
        Err(PlaneError::Malformed { plane: "UV" })
    );
    assert_eq!(
        check_planes(&planar, 36),
        Err(PlaneError::TooLarge {
            width: 37,
            height: 21,
            max: 36
        })
    );
}
