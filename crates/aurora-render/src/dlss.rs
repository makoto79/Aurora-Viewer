//! EXPERIMENTAL (exp/dlss branch only, never merged into ozlt-main as it is):
//! NVIDIA DLSS Super Resolution in FSR's place (fsr.rs), through `dlss_wgpu`
//! (MIT OR Apache-2.0; it links NVIDIA's proprietary NGX library, and NGX
//! loads `nvngx_dlss.dll` at run time from the exe's folder or `DLSS_SDK`).
//!
//! DLSS is not a choice of its own: with FSR chosen and `dlss` asked
//! (`RenderSettings::dlss`, `AURORA_DLSS=1`), it takes FSR's place with
//! FSR's quality mode ("native AA" is DLAA). Everything FSR sets around the
//! upscale stays as it is: the world's size, the jitter and its phases, the
//! textures' mip bias, the blended faces' motion. DLSS reads:
//!
//! - the HDR colour before the tone mapping, the glow amount in alpha, which
//!   DLSS upscales too (`AlphaUpscaling`), as FSR's output carries it;
//! - the reverse-Z depth FSR reads (`InvertedDepth`);
//! - the motion vectors, made by `shaders/dlss.wgsl` at the render size in
//!   pixels from the prepass's (`LowResolutionMotionVectors`, no jitter);
//! - an exposure of 1, as FSR's.
//!
//! Its output is followed by the scene's depth at the display size, for the
//! passes after it (FSR's `display_depth`).
//!
//! DLSS records into a command buffer of its own, which must be submitted
//! right after the encoder that made its inputs: the frame does so
//! (renderer.rs, `dlss_cmd`). A card, a driver or a DLL without DLSS leaves
//! the device as it is and FSR in place.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bytemuck::{Pod, Zeroable};
use dlss_wgpu::super_resolution::{DlssSuperResolution, DlssSuperResolutionExposure, DlssSuperResolutionRenderParameters};
use dlss_wgpu::{DlssFeatureFlags, DlssPerfQualityMode, DlssSdk, FeatureSupport};
use glam::Vec2;

use crate::pipeline_cache::CachedPipelines;
use crate::types::FsrQuality;

/// NGX's application id: any fixed UUID for an engine of its own
/// (NVSDK_NGX_ENGINE_TYPE_CUSTOM). Made for this experiment.
const PROJECT_ID: uuid::Uuid = uuid::uuid!("6f1c9a52-3b7e-4d0a-9c2e-8a41d5f0b7e3");

const NVIDIA: u32 = 0x10de;
const MOTION_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rg16Float;
const OUTPUT_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// The Vulkan instance was made with NGX's extensions.
static INSTANCE_READY: AtomicBool = AtomicBool::new(false);
/// The device was opened with NGX's extensions.
static DEVICE_READY: AtomicBool = AtomicBool::new(false);

/// `AURORA_DLSS`: `0` keeps NGX out entirely (plain instance and device),
/// `1` asks DLSS in FSR's place whatever the settings say. Read once.
fn env() -> Option<bool> {
    static ENV: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    *ENV.get_or_init(|| match std::env::var("AURORA_DLSS").ok()?.trim() {
        "0" => Some(false),
        "" => None,
        _ => Some(true),
    })
}

/// Whether DLSS takes FSR's place: asked by the settings or `AURORA_DLSS=1`,
/// and `AURORA_DLSS=0` refuses it.
pub(crate) fn wanted(settings: bool) -> bool {
    env().unwrap_or(settings)
}

/// `AURORA_DLSS_JITTER`: the signs of the jitter given to DLSS, `x,y`
/// (`1,1` by default, `-1,1`, `1,-1`, `-1,-1`), to find the convention on
/// the host if the image shimmers. Read once.
fn jitter_signs() -> Vec2 {
    static SIGNS: std::sync::OnceLock<Vec2> = std::sync::OnceLock::new();
    *SIGNS.get_or_init(|| {
        let Ok(v) = std::env::var("AURORA_DLSS_JITTER") else {
            return Vec2::ONE;
        };
        let mut it = v.split(',').map(|s| if s.trim().starts_with('-') { -1.0 } else { 1.0 });
        Vec2::new(it.next().unwrap_or(1.0), it.next().unwrap_or(1.0))
    })
}

/// The Vulkan instance, with NGX's instance extensions when NGX has them;
/// a plain one otherwise (or under `AURORA_DLSS=0`).
pub(crate) fn instance(desc: wgpu::InstanceDescriptor) -> wgpu::Instance {
    INSTANCE_READY.store(false, Ordering::Release);
    if env() == Some(false) {
        log::info!("DLSS: off (AURORA_DLSS=0)");
        return wgpu::Instance::new(desc);
    }
    let mut support = FeatureSupport::default();
    match dlss_wgpu::create_instance(PROJECT_ID, &desc, &mut support) {
        Ok(instance) => {
            INSTANCE_READY.store(support.super_resolution_supported, Ordering::Release);
            log::info!(
                "DLSS: Vulkan instance made through NGX, super resolution {}",
                if support.super_resolution_supported {
                    "possible"
                } else {
                    "not supported"
                }
            );
            instance
        }
        Err(e) => {
            log::warn!("DLSS: no Vulkan instance through NGX ({e}): a plain one, no DLSS");
            wgpu::Instance::new(desc)
        }
    }
}

/// The device opened with NGX's device extensions, on an NVIDIA card of an
/// instance made by `instance`; none (the caller opens it as usual) on any
/// other card, or when NGX cannot.
pub(crate) fn request_device(adapter: &wgpu::Adapter, desc: &wgpu::DeviceDescriptor) -> Option<(wgpu::Device, wgpu::Queue)> {
    DEVICE_READY.store(false, Ordering::Release);
    let info = adapter.get_info();
    if !INSTANCE_READY.load(Ordering::Acquire) || info.backend != wgpu::Backend::Vulkan || info.vendor != NVIDIA {
        return None;
    }
    let mut support = FeatureSupport::default();
    match dlss_wgpu::request_device(PROJECT_ID, adapter, desc, &mut support, Some(desc.required_limits.clone())) {
        Ok(opened) => {
            DEVICE_READY.store(support.super_resolution_supported, Ordering::Release);
            log::info!(
                "DLSS: GPU device opened through NGX on {}, super resolution {}",
                info.name,
                if support.super_resolution_supported {
                    "possible"
                } else {
                    "not supported"
                }
            );
            Some(opened)
        }
        Err(e) => {
            log::warn!("DLSS: the GPU device does not open through NGX ({e}): opened as usual, no DLSS");
            None
        }
    }
}

/// NGX for this device, once per device; none where the device was not
/// opened by `request_device` or NGX finds no DLSS (no `nvngx_dlss.dll`
/// beside the exe, an old driver).
pub(crate) fn sdk(device: &wgpu::Device) -> Option<Arc<Mutex<DlssSdk>>> {
    if !DEVICE_READY.load(Ordering::Acquire) {
        return None;
    }
    match DlssSdk::new(PROJECT_ID, device.clone()) {
        Ok(sdk) => {
            log::info!("DLSS: NGX ready");
            Some(sdk)
        }
        Err(e) => {
            log::warn!("DLSS: NGX does not start ({e}): FSR stays (is nvngx_dlss.dll beside the exe?)");
            None
        }
    }
}

/// The world's size for DLSS in FSR's `quality` mode: the display times
/// DLSS's scale for the mode, rounded to the nearest pixel, as
/// NGX_DLSS_GET_OPTIMAL_SETTINGS gives it (3440x1369: Performance
/// 1720x685, Ultra Performance 1147x456). FSR's own `fsr::render_size`
/// rounds down, which DLSS refuses (684 against 685), and its Balanced is
/// 1/1.7 where DLSS's is 0.58.
pub(crate) fn render_size(display: (u32, u32), quality: FsrQuality) -> (u32, u32) {
    let scale = match quality {
        FsrQuality::NativeAa => return display,
        FsrQuality::Quality => 2.0 / 3.0,
        FsrQuality::Balanced => 0.58,
        FsrQuality::Performance => 0.5,
        FsrQuality::UltraPerformance => 1.0 / 3.0,
    };
    let side = |n: u32| ((n as f64 * scale).round() as u32).max(1);
    (side(display.0), side(display.1))
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct DlssU {
    motion_reproj: [[f32; 4]; 4],
    render_size: [f32; 2],
    display_size: [f32; 2],
    jitter: [f32; 2],
    motion_on: f32,
    pad: f32,
}

/// What the frame gives DLSS (FSR's `FrameInputs`).
pub(crate) struct FrameInputs {
    pub motion_reproj: [[f32; 4]; 4],
    /// In pixels, y down: where the jitter moved the image.
    pub jitter: Vec2,
    /// The history starts again (first frame, camera cut).
    pub reset: bool,
    pub motion_on: bool,
}

/// The shared inputs, made by the renderer (FSR's `Inputs`).
pub(crate) struct Inputs<'a> {
    pub color: &'a wgpu::TextureView,
    pub depth: &'a wgpu::TextureView,
    pub motion: &'a wgpu::TextureView,
}

pub(crate) struct Dlss {
    sr: DlssSuperResolution,
    size: (u32, u32),
    display: (u32, u32),
    buffer: wgpu::Buffer,
    motion_pipeline: wgpu::RenderPipeline,
    depth_pipeline: wgpu::RenderPipeline,
    group: wgpu::BindGroup,
    color: wgpu::TextureView,
    depth: wgpu::TextureView,
    motion: wgpu::TextureView,
    exposure: wgpu::TextureView,
    output: wgpu::TextureView,
    display_depth: Option<wgpu::TextureView>,
    reset: bool,
}

impl Dlss {
    /// DLSS from the render `size` to the `display` size in `quality`'s
    /// mode (DLAA at the same size), reading `inputs`; `depth_format` is
    /// the scene depth's, which `display_depth` takes. An error leaves FSR.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        sdk: &Arc<Mutex<DlssSdk>>,
        size: (u32, u32),
        display: (u32, u32),
        quality: FsrQuality,
        depth_format: wgpu::TextureFormat,
        inputs: &Inputs,
    ) -> Result<Dlss, String> {
        let mode = if display == size {
            DlssPerfQualityMode::Dlaa
        } else {
            match quality {
                FsrQuality::NativeAa => DlssPerfQualityMode::Dlaa,
                FsrQuality::Quality => DlssPerfQualityMode::Quality,
                FsrQuality::Balanced => DlssPerfQualityMode::Balanced,
                FsrQuality::Performance => DlssPerfQualityMode::Performance,
                FsrQuality::UltraPerformance => DlssPerfQualityMode::UltraPerformance,
            }
        };
        let flags = DlssFeatureFlags::HighDynamicRange
            | DlssFeatureFlags::LowResolutionMotionVectors
            | DlssFeatureFlags::InvertedDepth
            | DlssFeatureFlags::AlphaUpscaling;
        let sr = DlssSuperResolution::new([display.0, display.1], mode, flags, Arc::clone(sdk), device, queue)
            .map_err(|e| format!("DLSS {mode:?} at {}x{}: {e}", display.0, display.1))?;
        // the world's size is FSR's for the mode (fsr::render_size): DLSS
        // takes it as a part of its input as long as it is in its range
        let range = sr.render_resolution_range();
        let (lo, hi) = (*range.start(), *range.end());
        if size.0 < lo[0] || size.1 < lo[1] || size.0 > hi[0] || size.1 > hi[1] {
            return Err(format!(
                "DLSS {mode:?}: the world's {}x{} is outside its {}x{} to {}x{}",
                size.0, size.1, lo[0], lo[1], hi[0], hi[1]
            ));
        }
        log::info!(
            "DLSS: {mode:?}, world {}x{} (DLSS's own {}x{}) to {}x{}",
            size.0,
            size.1,
            sr.render_resolution()[0],
            sr.render_resolution()[1],
            display.0,
            display.1
        );
        let usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
        let motion = crate::renderer::make_view(device, "dlss motion", size.0, size.1, MOTION_FORMAT, 1, usage).1;
        let output = crate::renderer::make_view(
            device,
            "dlss output",
            display.0,
            display.1,
            OUTPUT_FORMAT,
            1,
            usage | wgpu::TextureUsages::STORAGE_BINDING,
        )
        .1;
        let display_depth = (display != size).then(|| {
            crate::renderer::make_view(
                device,
                "dlss display depth",
                display.0,
                display.1,
                depth_format,
                1,
                usage | wgpu::TextureUsages::COPY_SRC,
            )
            .1
        });
        // an exposure of 1, as FSR's (the HDR values as they are)
        let (exposure_tex, exposure) = crate::renderer::make_view(
            device,
            "dlss exposure",
            1,
            1,
            wgpu::TextureFormat::R32Float,
            1,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &exposure_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytemuck::bytes_of(&1.0f32),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dlss params"),
            size: std::mem::size_of::<DlssU>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("dlss"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("dlss"),
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(inputs.depth),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(inputs.motion),
                },
            ],
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("dlss"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/dlss.wgsl").into()),
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("dlss"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = |label: &str, entry: &str, color: Option<wgpu::TextureFormat>, depth: Option<wgpu::TextureFormat>| {
            let targets: Vec<Option<wgpu::ColorTargetState>> = color
                .map(|format| wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })
                .into_iter()
                .map(Some)
                .collect();
            device.create_render_pipeline_cached(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&pl),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_dlss"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &targets,
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: depth.map(|format| wgpu::DepthStencilState {
                    format,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(wgpu::CompareFunction::Always),
                    stencil: wgpu::StencilState::default(),
                    bias: wgpu::DepthBiasState::default(),
                }),
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let motion_pipeline = pipeline("dlss motion", "fs_motion", Some(MOTION_FORMAT), None);
        let depth_pipeline = pipeline("dlss display depth", "fs_display_depth", None, Some(depth_format));
        Ok(Dlss {
            sr,
            size,
            display,
            buffer,
            motion_pipeline,
            depth_pipeline,
            group,
            color: inputs.color.clone(),
            depth: inputs.depth.clone(),
            motion,
            exposure,
            output,
            display_depth,
            reset: true,
        })
    }

    /// DLSS's output size, the display's.
    pub(crate) fn display_size(&self) -> (u32, u32) {
        self.display
    }

    /// The scene's depth at the display size, for the passes after DLSS;
    /// none at native size, where the scene's own depth is that.
    pub(crate) fn display_depth(&self) -> Option<&wgpu::TextureView> {
        self.display_depth.as_ref()
    }

    /// The upscaled HDR image, the glow amount of the frame in alpha, as
    /// FSR's output: what the post passes read.
    pub(crate) fn output(&self) -> &wgpu::TextureView {
        &self.output
    }

    /// Records DLSS's inputs into `encoder` (the scene's, still open), then
    /// DLSS itself into a command buffer of its own, returned: it is
    /// submitted right after `encoder`. None when NGX refuses the frame
    /// (logged), the output then keeps the last frame.
    pub(crate) fn encode(
        &mut self,
        queue: &wgpu::Queue,
        adapter: &wgpu::Adapter,
        encoder: &mut wgpu::CommandEncoder,
        f: &FrameInputs,
    ) -> Option<wgpu::CommandBuffer> {
        let u = DlssU {
            motion_reproj: f.motion_reproj,
            render_size: [self.size.0 as f32, self.size.1 as f32],
            display_size: [self.display.0 as f32, self.display.1 as f32],
            jitter: f.jitter.to_array(),
            motion_on: if f.motion_on { 1.0 } else { 0.0 },
            pad: 0.0,
        };
        queue.write_buffer(&self.buffer, 0, bytemuck::bytes_of(&u));
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("dlss motion"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.motion,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.motion_pipeline);
            pass.set_bind_group(0, &self.group, &[]);
            pass.draw(0..3, 0..1);
        }
        let reset = f.reset || self.reset;
        self.reset = false;
        let params = DlssSuperResolutionRenderParameters {
            color: &self.color,
            depth: &self.depth,
            motion_vectors: &self.motion,
            exposure: DlssSuperResolutionExposure::Manual {
                exposure: &self.exposure,
                exposure_scale: None,
                pre_exposure: None,
            },
            bias: None,
            dlss_output: &self.output,
            reset,
            jitter_offset: (f.jitter * jitter_signs()).to_array(),
            partial_texture_size: Some([self.size.0, self.size.1]),
            motion_vector_scale: None,
        };
        match self.sr.render(params, encoder, adapter) {
            Ok(cmd) => Some(cmd),
            Err(e) => {
                log::warn!("DLSS: frame refused ({e})");
                self.reset = true;
                None
            }
        }
    }

    /// Records the passes after DLSS that read its output's size: the
    /// display depth.
    pub(crate) fn encode_after(&self, encoder: &mut wgpu::CommandEncoder) {
        let Some(depth) = &self.display_depth else {
            return;
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("dlss display depth"),
            color_attachments: &[],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: depth,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.depth_pipeline);
        pass.set_bind_group(0, &self.group, &[]);
        pass.draw(0..3, 0..1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_world_takes_the_size_ngx_asks_for() {
        // the ranges NGX gave on an RTX 5070 at 3440x1369 (2026-11-28)
        let display = (3440, 1369);
        assert_eq!(render_size(display, FsrQuality::Performance), (1720, 685));
        assert_eq!(render_size(display, FsrQuality::UltraPerformance), (1147, 456));
        assert_eq!(render_size(display, FsrQuality::NativeAa), display);
        assert_eq!(render_size((1, 1), FsrQuality::UltraPerformance), (1, 1));
    }

    #[test]
    fn the_uniform_matches_the_shader_layout() {
        // mat4 (64) + 3 vec2 (24) + 2 f32 (8): a multiple of 16, as WGSL's
        // uniform struct
        assert_eq!(std::mem::size_of::<DlssU>(), 96);
    }
}
