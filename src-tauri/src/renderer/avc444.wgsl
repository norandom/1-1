// AVC444 and AVC444v2 on the GPU (spec rdp-h264-zero-copy, task 4.1): a
// surface's 4:4:4 picture as upstream's `Yuv444Frame` keeps it
// (ironrdp-egfx 0.5.0, `avc444.rs`), the two views applied to it, and its
// conversion to RGBA after the reverse chroma filter. Every value is an
// integer: a plane texel is loaded and turned back into its 8-bit sample,
// and the state is an integer texture.
//
// The state is `Rgba8Uint`, one texel per pixel of the surface padded to
// whole macroblocks, as upstream's planes are: Y in red, U in green, V in
// blue, alpha always 0. Its first pixel is the surface's first pixel.

struct Params {
    // The main view: x, y its visible width and height (upstream's
    // `Yuv420Frame::width` and `height`); z 1 when its chroma is NV12.
    main_view: vec4<u32>,
    // The auxiliary view, as `main_view`; w half of AVC444v2's view width
    // (upstream's `v2_view_width(view) / 2`).
    auxiliary_view: vec4<u32>,
    // x, y: the target pixel of the state's first pixel.
    placement: vec4<u32>,
};

// A view's planes, bound as `yuv_convert.wgsl` binds them: NV12 binds its
// one chroma view (U in red, V in green) to both chroma bindings.
@group(0) @binding(0) var luma: texture_2d<f32>;
@group(0) @binding(1) var chroma_u: texture_2d<f32>;
@group(0) @binding(2) var chroma_v: texture_2d<f32>;
@group(0) @binding(3) var<uniform> params: Params;
// The state, read by the conversion.
@group(0) @binding(4) var state: texture_2d<u32>;

// Upstream's `REVERSE_FILTER_THRESHOLD`.
const REVERSE_FILTER_THRESHOLD: i32 = 30;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    // One triangle covering the target; scissors choose the pixels.
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
}

// A plane texel (value / 255) as its 8-bit sample.
fn sample_of(texel: f32) -> u32 {
    return u32(round(texel * 255.0));
}

fn luma_at(pixel: vec2<u32>) -> u32 {
    return sample_of(textureLoad(luma, pixel, 0).r);
}

// Sample `at` of the view's U plane, or of its V plane when `v_plane`.
fn chroma_at(at: vec2<u32>, v_plane: bool, interleaved: bool) -> u32 {
    let first = textureLoad(chroma_u, at, 0);
    let second = textureLoad(chroma_v, at, 0);
    let planar = select(first.r, second.r, v_plane);
    let packed = select(first.r, first.g, v_plane);
    return sample_of(select(planar, packed, interleaved));
}

// `apply_main_view` at a state pixel: the view's luma, and its chroma
// sample for the pixel's 2x2 block. The pipeline's write mask chooses what
// is taken: everything inside a rectangle's luma area, chroma alone in the
// rest of its block area. The scissors keep every fragment inside the
// view's visible picture.
@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<u32> {
    let pixel = vec2<u32>(position.xy);
    let interleaved = params.main_view.z == 1u;
    let block = pixel / 2u;
    return vec4<u32>(
        luma_at(pixel),
        chroma_at(block, false, interleaved),
        chroma_at(block, true, interleaved),
        0u,
    );
}

// `apply_auxiliary_v1` at a state pixel of a rectangle's block area (B4 to
// B7 of MS-RDPEGFX 3.3.8.3.2). Odd rows: U and V from two luma rows of the
// view, the first and second half of the row's macroblock row. Even rows,
// odd columns: U and V from the view's chroma planes. Even rows, even
// columns keep the main view's samples. A pixel upstream finds no source
// for keeps its sample too.
@fragment
fn fs_auxiliary_v1(@builtin(position) position: vec4<f32>) -> @location(0) vec4<u32> {
    let pixel = vec2<u32>(position.xy);
    let view = params.auxiliary_view;
    if (pixel.y % 2u == 1u) {
        let within = pixel.y % 16u;
        let u_row = pixel.y - within + within / 2u;
        if (u_row + 8u >= view.y || pixel.x >= view.x) {
            discard;
        }
        return vec4<u32>(
            0u,
            luma_at(vec2<u32>(pixel.x, u_row)),
            luma_at(vec2<u32>(pixel.x, u_row + 8u)),
            0u,
        );
    }
    if (pixel.x % 2u == 0u || pixel.y / 2u >= (view.y + 1u) / 2u || pixel.x / 2u >= (view.x + 1u) / 2u) {
        discard;
    }
    let interleaved = view.z == 1u;
    let block = pixel / 2u;
    return vec4<u32>(0u, chroma_at(block, false, interleaved), chroma_at(block, true, interleaved), 0u);
}

// `apply_auxiliary_v2` at a state pixel of a rectangle's block area (B4 to
// B9 of MS-RDPEGFX 3.3.8.3.3). Odd columns: U from the left half of the
// view's luma row, V from the right half, which starts at half the view
// width W. Odd rows, even columns: from the view's U plane at columns that
// are multiples of four, from its V plane at the others, U from the left
// half of the chroma row and V from the right. Even rows, even columns keep
// the main view's samples, and so does a pixel upstream finds no source for.
@fragment
fn fs_auxiliary_v2(@builtin(position) position: vec4<f32>) -> @location(0) vec4<u32> {
    let pixel = vec2<u32>(position.xy);
    let view = params.auxiliary_view;
    let half_width = view.w;
    if (pixel.x % 2u == 1u) {
        let column = pixel.x / 2u;
        if (pixel.y >= view.y || half_width + column >= view.x) {
            discard;
        }
        return vec4<u32>(
            0u,
            luma_at(vec2<u32>(column, pixel.y)),
            luma_at(vec2<u32>(half_width + column, pixel.y)),
            0u,
        );
    }
    let quarter_width = half_width / 2u;
    let at = vec2<u32>(pixel.x / 4u, pixel.y / 2u);
    if (pixel.y % 2u == 0u || at.y >= (view.y + 1u) / 2u || quarter_width + at.x >= (view.x + 1u) / 2u) {
        discard;
    }
    let interleaved = view.z == 1u;
    let v_plane = pixel.x % 4u != 0u;
    return vec4<u32>(
        0u,
        chroma_at(at, v_plane, interleaved),
        chroma_at(vec2<u32>(quarter_width + at.x, at.y), v_plane, interleaved),
        0u,
    );
}

fn clamp_channel(value: i32) -> i32 {
    return clamp(value, 0, 255);
}

// Upstream's `reverse_filter`: the even-row, even-column sample back from
// its 2x2 block's average and the block's other three samples; a change
// below the threshold keeps the average.
fn reverse_filter(average: i32, right: i32, below: i32, diagonal: i32) -> i32 {
    let reversed = clamp_channel(4 * average - right - below - diagonal);
    return select(reversed, average, abs(reversed - average) < REVERSE_FILTER_THRESHOLD);
}

// Upstream's `to_rgba` at a target pixel: the state pixel under it, with the
// reverse filter on even-row, even-column chroma, through upstream's
// `yuv_to_rgba`. The scissors keep every fragment on a pixel of the
// surface, so the state pixel and its block's other three exist.
@fragment
fn fs_convert(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let pixel = vec2<u32>(position.xy) - params.placement.xy;
    let here = vec3<i32>(textureLoad(state, pixel, 0).xyz);
    var u = here.y;
    var v = here.z;
    if (pixel.x % 2u == 0u && pixel.y % 2u == 0u) {
        let right = vec3<i32>(textureLoad(state, pixel + vec2<u32>(1u, 0u), 0).xyz);
        let below = vec3<i32>(textureLoad(state, pixel + vec2<u32>(0u, 1u), 0).xyz);
        let diagonal = vec3<i32>(textureLoad(state, pixel + vec2<u32>(1u, 1u), 0).xyz);
        u = reverse_filter(u, right.y, below.y, diagonal.y);
        v = reverse_filter(v, right.z, below.z, diagonal.z);
    }
    let luma_term = 256 * here.x;
    let cu = u - 128;
    let cv = v - 128;
    let rgb = vec3<i32>(
        clamp_channel((luma_term + 403 * cv) >> 8u),
        clamp_channel((luma_term - 48 * cu - 120 * cv) >> 8u),
        clamp_channel((luma_term + 475 * cu) >> 8u),
    );
    return vec4<f32>(vec3<f32>(rgb) / 255.0, 1.0);
}
