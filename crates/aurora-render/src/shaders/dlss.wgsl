// EXPERIMENTAL (exp/dlss): the inputs DLSS Super Resolution reads in the
// form it wants them (dlss.rs), from the same inputs as FSR.
//
// fs_motion: the motion vectors at the render size, in pixels, DLSS's sign
// (previous = current + motion, as FSR's), without the jitter. The prepass
// writes them in uv into the zw of its normals target (object.wgsl
// depth_normal); where it wrote none (the sky, water, what did not move)
// the camera alone moves the pixel through its depth, as FSR's
// load_input_motion_vector (shaders/fsr/prepare_inputs.wgsl) does.
//
// fs_display_depth: the scene's depth at the display size, the render pixel
// under each display pixel, for the passes after the upscale (FSR's
// fs_display_depth).

struct DlssU {
    motion_reproj: mat4x4<f32>,
    // render width and height, then the display's
    render_size: vec2<f32>,
    display_size: vec2<f32>,
    // in pixels, y down: where the jitter moved the image
    jitter: vec2<f32>,
    // > 0.5: the prepass's own motion is read
    motion_on: f32,
    pad: f32,
};

@group(0) @binding(0) var<uniform> u: DlssU;
@group(0) @binding(1) var depth_tex: texture_depth_2d;
@group(0) @binding(2) var motion_tex: texture_2d<f32>;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
};

@vertex
fn vs_dlss(@builtin(vertex_index) i: u32) -> VsOut {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: VsOut;
    o.clip = vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
    return o;
}

fn render_px(p: vec2<i32>) -> vec2<i32> {
    return clamp(p, vec2<i32>(0), vec2<i32>(u.render_size) - vec2<i32>(1));
}

fn camera_motion(uv: vec2<f32>, depth: f32, jitter_uv: vec2<f32>) -> vec2<f32> {
    // both ends of the motion vector exclude the current raster jitter
    let cur_uv = uv - jitter_uv;
    let ndc = vec2<f32>(cur_uv.x * 2.0 - 1.0, 1.0 - cur_uv.y * 2.0);
    let pp = u.motion_reproj * vec4<f32>(ndc, max(depth, 1e-7), 1.0);
    if (pp.w <= 0.0) {
        return vec2<f32>(2.0);
    }
    let prev_uv = vec2<f32>(pp.x / pp.w * 0.5 + 0.5, 0.5 - pp.y / pp.w * 0.5);
    return prev_uv - cur_uv;
}

@fragment
fn fs_motion(in: VsOut) -> @location(0) vec4<f32> {
    let p = render_px(vec2<i32>(in.clip.xy));
    let motion = textureLoad(motion_tex, p, 0).zw;
    let depth = textureLoad(depth_tex, p, 0);
    var mv: vec2<f32>;
    if (u.motion_on > 0.5 && depth > 0.0 && any(motion != vec2<f32>(0.0))) {
        mv = -motion;
    } else {
        let uv = (vec2<f32>(p) + 0.5) / u.render_size;
        mv = camera_motion(uv, depth, u.jitter / u.render_size);
    }
    return vec4<f32>(mv * u.render_size, 0.0, 0.0);
}

@fragment
fn fs_display_depth(in: VsOut) -> @builtin(frag_depth) f32 {
    let p = vec2<i32>(in.clip.xy * (u.render_size / u.display_size));
    return textureLoad(depth_tex, render_px(p), 0);
}
