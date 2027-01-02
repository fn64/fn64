use crate::pipeline_timing::PipelineDevice;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::compute::compute_gpu_timing_enabled;
use super::params::{
    ALPHA_COMPARE_PARAMS_BYTES, BLEND_PARAMS_BYTES, COMBINE_PARAMS_BYTES, COVERAGE_PARAMS_BYTES,
    MATERIAL_PARAMS_BYTES, RASTER_PARAMS_BYTES, TMEM_BYTES_BUFFER_SIZE, TMEM_VALIDITY_BUFFER_SIZE,
};
use super::{
    ComputeHotColorPlanScratch, FixtureUpload, RasterVertex, TrianglePipelineError,
    TrianglePipelineRenderer, COLOR_FORMAT, DEPTH_FORMAT, STATUS_FORMAT,
};
use crate::shader_manifest::{
    triangle_pipeline_fragment_wgsl, COMPUTE_TRIANGLE_HOT_COLOR_ENTRY_POINT,
    PRESENTATION_STATUS_REDUCE_1X_ENTRY_POINT, PRESENTATION_STATUS_REDUCE_1X_WGSL,
    PRESENTATION_STATUS_REDUCE_ENTRY_POINT, PRESENTATION_STATUS_REDUCE_WGSL,
    TRIANGLE_PIPELINE_FRAGMENT_ENTRY_POINT, TRIANGLE_PIPELINE_VERTEX_ENTRY_POINT,
    TRIANGLE_PIPELINE_VERTEX_WGSL,
};
#[cfg(all(test, feature = "host-gpu-tests"))]
use crate::shader_manifest::{
    COMPUTE_RASTER_RGBA16_ROUND_TRIP_ENTRY_POINT, COMPUTE_RASTER_RGBA16_ROUND_TRIP_WGSL,
    COMPUTE_TRIANGLE_COVERAGE_ENTRY_POINT,
};
use crate::device::pass_timing::{optional_features, optional_shared_features, GpuPassClock};
use crate::production::presentation_geometry::trace;
use crate::tmem::TILE_BINDING_PARAMS_BYTES;
use crate::{HeadlessBackend, NoAdapter};

/// Binding 9's shared dummy buffer for every fixture in a submission whose
/// `reads_framebuffer_color` is false -- wgpu requires every layout entry to
/// have a bound resource even when the shader's `has_framebuffer_color`
/// uniform flag skips reading it. One word is sufficient: never indexed.
const FRAMEBUFFER_COLOR_DUMMY_BUFFER_SIZE: u64 = 4;

pub(super) struct GpuDevice {
    pub(super) device: wgpu::Device,
    pub(super) device_token: crate::GpuDeviceToken,
    pub(super) queue: wgpu::Queue,
    pub(super) backend: wgpu::Backend,
    pub(super) device_type: wgpu::DeviceType,
    pub(super) max_anisotropy: u16,
    /// Present only while the geometry trace times this device's passes.
    pub(super) pass_clock: Option<GpuPassClock>,
    #[cfg(all(test, feature = "host-gpu-tests"))]
    adapter_info: wgpu::AdapterInfo,
    errors: Arc<BoundedErrorSink>,
}

/// Apply S10.5 floor-snap epsilon and strip unreachable presentation sprite
/// filters for the exact single-sample triangle pipeline (`allow_sprite_filter
/// == false`, so `sprite_filter` is always 0).
///
/// 1. Adds `1.0 / 256.0` (matching `presentation_host_fragment.wgsl`'s
///    `HOST_S10_5_SNAP_EPS`) before `floor(coord)` so hardware perspective
///    interpolation undershoot (`32.0 -> 31.999998` on NVIDIA Vulkan/DX12 when
///    `w = 65536000.0 / w_rdp` is non-power-of-two) does not drop a texel step.
/// 2. Drops the unreachable `SPRITE_FILTER_SMOOTH` / `SPRITE_FILTER_EDGE`
///    branches so DX12 FXC does not spend ~27 s compiling 13 dead inlined
///    TMEM/combiner taps during every `TrianglePipelineRenderer` setup.
pub(super) fn prepare_exact_triangle_fragment_wgsl(source: String) -> String {
    const SPRITE_FROM: &str = r#"        if sprite_filter == SPRITE_FILTER_SMOOTH {
            sample = sprite_bilinear(texel, color);
        } else if sprite_filter == SPRITE_FILTER_EDGE {
            sample = sprite_edge(texel, ramp, color);
        } else if is_point {"#;
    const SPRITE_TO: &str = "        if is_point {";
    let source = snap_s10_5_floor(source);
    assert_eq!(
        source.matches(SPRITE_FROM).count(),
        1,
        "exact triangle sprite filter seam must occur exactly once"
    );
    source.replacen(SPRITE_FROM, SPRITE_TO, 1)
}

/// Apply S10.5 floor-snap epsilon and alpha-only `sprite_kept` compaction to
/// the presentation triangle wrapper (`presentation_triangle_fragment_wgsl`).
pub(super) fn prepare_triangle_fragment_wgsl(source: String) -> String {
    let source = snap_s10_5_floor(source);
    alpha_only_sprite_kept(source)
}

pub(super) fn snap_s10_5_floor(source: String) -> String {
    const FROM: &str = "        let raw = vec2<i32>(floor(coord));";
    const TO: &str = "        let raw = vec2<i32>(floor(coord + vec2<f32>(1.0 / 256.0)));";
    assert_eq!(
        source.matches(FROM).count(),
        1,
        "triangle pipeline S10.5 floor seam must occur exactly once"
    );
    source.replacen(FROM, TO, 1)
}

pub(super) fn alpha_only_sprite_kept(source: String) -> String {
    const FROM: &str = "    let combined = run_one_cycle(params, tap_inputs).combiner_color;\n    let alpha_u32 = u32(clamp(combined.a, 0.0, 1.0) * 255.0 + 0.5);";
    const TO: &str = "    let aa = decode_alpha(params, SLOT_A, true);\n    let ab = decode_alpha(params, SLOT_B, true);\n    let ac = decode_alpha(params, SLOT_C, true);\n    let ad = decode_alpha(params, SLOT_D, true);\n    let aa_v = resolve_alpha_input(tap_inputs, false, 0.0, aa);\n    let ab_v = resolve_alpha_input(tap_inputs, false, 0.0, ab);\n    let ac_v = resolve_alpha_input(tap_inputs, false, 0.0, ac);\n    let ad_v = resolve_alpha_input(tap_inputs, false, 0.0, ad);\n    let combined_a = wrap_clamp((aa_v - ab_v) * ac_v + ad_v);\n    let alpha_u32 = u32(clamp(combined_a, 0.0, 1.0) * 255.0 + 0.5);";
    assert_eq!(
        source.matches(FROM).count(),
        1,
        "sprite_kept alpha combiner seam must occur exactly once"
    );
    source.replacen(FROM, TO, 1)
}

fn max_anisotropy_for_downlevel(caps: wgpu::DownlevelCapabilities) -> u16 {
    if caps.flags.contains(wgpu::DownlevelFlags::ANISOTROPIC_FILTERING) {
        16
    } else {
        1
    }
}

fn fallback_downlevel_for_shared_adapter(
    adapter_info: &wgpu::AdapterInfo,
) -> wgpu::DownlevelCapabilities {
    let mut caps = wgpu::DownlevelCapabilities::default();
    let supports_aniso = matches!(
        adapter_info.backend,
        wgpu::Backend::Metal | wgpu::Backend::Vulkan | wgpu::Backend::Dx12
    ) && adapter_info.device_type != wgpu::DeviceType::Cpu;
    if !supports_aniso {
        caps.flags.remove(wgpu::DownlevelFlags::ANISOTROPIC_FILTERING);
    }
    caps
}

impl GpuDevice {
    pub(super) const fn poll_timeout(&self) -> std::time::Duration {
        crate::device::adapter_selection::poll_timeout_for_device_type(self.device_type)
    }
}

/// Maps a draw's `(Z_CMP, Z_UPD)` enable bits
/// (`OtherMode::depth_compare_enabled()`/`depth_update_enabled()`) to the
/// index of its precreated `TrianglePipelineRenderer::pipelines` variant.
/// Exact four-row truth table (production depth-slice task card §3):
///
/// | `Z_CMP` | `Z_UPD` | index | `depth_compare` | `depth_write_enabled` |
/// |---|---|---|---|---|
/// | set | set | 0 | `Less` | `true` |
/// | set | clear | 1 | `Less` | `false` |
/// | clear | set | 2 | `Always` | `true` |
/// | clear | clear | 3 | `Always` | `false` |
///
/// Index 0 (`(true, true)`) is the pipeline's prior sole state, so existing
/// callers that always set both bits select the same `Less`/write-always
/// behavior as before this slice, bit-identical.
pub(crate) const fn depth_pipeline_index(
    depth_compare_enabled: bool,
    depth_update_enabled: bool,
) -> usize {
    match (depth_compare_enabled, depth_update_enabled) {
        (true, true) => 0,
        (true, false) => 1,
        (false, true) => 2,
        (false, false) => 3,
    }
}

/// The four `(depth_compare, depth_write_enabled)` pairs `request()` builds
/// its precreated pipelines from, indexed identically to
/// [`depth_pipeline_index`] -- one source of truth for both pipeline
/// construction and draw-time selection so the two cannot drift apart.
pub(super) const DEPTH_STENCIL_VARIANTS: [(wgpu::CompareFunction, bool); 4] = [
    (wgpu::CompareFunction::Less, true),
    (wgpu::CompareFunction::Less, false),
    (wgpu::CompareFunction::Always, true),
    (wgpu::CompareFunction::Always, false),
];

pub enum TrianglePipelineDeviceOutcome {
    Ready(Box<TrianglePipelineRenderer>),
    NoAdapter(NoAdapter),
}

pub struct UninitializedTrianglePipeline {
    backend: HeadlessBackend,
}

impl UninitializedTrianglePipeline {
    pub const fn new(backend: HeadlessBackend) -> Self {
        Self { backend }
    }

    pub async fn request(self) -> Result<TrianglePipelineDeviceOutcome, TrianglePipelineError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: self.backend.wgpu_backends(),
            flags: wgpu::InstanceFlags::VALIDATION,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = match instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                force_fallback_adapter: false,
                compatible_surface: None,
                apply_limit_buckets: false,
            })
            .await
        {
            Ok(adapter) => adapter,
            Err(wgpu::RequestAdapterError::NotFound { .. }) => {
                return Ok(TrianglePipelineDeviceOutcome::NoAdapter(NoAdapter::new(
                    self.backend,
                )));
            }
            Err(error) => return Err(TrianglePipelineError::RequestAdapter(error.to_string())),
        };
        crate::device::adapter_selection::assert_expected_adapter(&adapter);
        let required_features = if compute_gpu_timing_enabled() {
            let feature = wgpu::Features::TIMESTAMP_QUERY;
            if !adapter.features().contains(feature) {
                return Err(TrianglePipelineError::TimestampQueryUnsupported {
                    adapter: adapter.get_info().name,
                });
            }
            feature
        } else {
            wgpu::Features::empty()
        } | optional_features(adapter.features(), trace::armed());
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("fn64-triangle-pipeline"),
                required_features,
                required_limits: wgpu::Limits::default(),
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                trace: wgpu::Trace::Off,
            })
            .await
            .map_err(|error| TrianglePipelineError::RequestDevice(error.to_string()))?;

        let errors = Arc::new(BoundedErrorSink::default());
        let uncaptured = Arc::clone(&errors);
        device.on_uncaptured_error(Arc::new(move |error| {
            uncaptured.record(error.to_string());
        }));

        let adapter_info = adapter.get_info();
        let max_anisotropy = max_anisotropy_for_downlevel(adapter.get_downlevel_capabilities());
        let pass_clock = GpuPassClock::from_trace(&device, &queue);
        let gpu = GpuDevice {
            device,
            device_token: crate::GpuDeviceToken::mint(),
            queue,
            backend: adapter_info.backend,
            device_type: adapter_info.device_type,
            max_anisotropy,
            pass_clock,
            #[cfg(all(test, feature = "host-gpu-tests"))]
            adapter_info,
            errors,
        };
        TrianglePipelineRenderer::assemble(Some(instance), gpu)
            .map(TrianglePipelineDeviceOutcome::Ready)
    }
}

impl TrianglePipelineRenderer {
    /// The features and limits [`Self::from_shared_device_with_token`] requires, which a
    /// presenter requests when it creates the device it will share.
    /// An armed geometry trace adds timestamps to the request, not to the requirement.
    pub fn shared_device_requirements() -> (wgpu::Features, wgpu::Limits) {
        let (required, limits) = Self::shared_device_minimum();
        (required | optional_shared_features(), limits)
    }

    fn shared_device_minimum() -> (wgpu::Features, wgpu::Limits) {
        let features = if compute_gpu_timing_enabled() {
            wgpu::Features::TIMESTAMP_QUERY
        } else {
            wgpu::Features::empty()
        };
        (features, wgpu::Limits::default())
    }

    /// Build the renderer on a device its owner already created, so its
    /// textures can be sampled by that owner's other pipelines without a
    /// host round trip. The device must meet [`Self::shared_device_minimum`].
    ///
    /// Uncaptured errors on the shared device are recorded by the renderer
    /// and logged for the device owner.
    pub(crate) fn from_shared_device_with_token(
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_info: wgpu::AdapterInfo,
        device_token: crate::GpuDeviceToken,
    ) -> Result<Box<Self>, TrianglePipelineError> {
        let downlevel = fallback_downlevel_for_shared_adapter(&adapter_info);
        Self::from_shared_device_with_downlevel_and_token(
            device,
            queue,
            adapter_info,
            downlevel,
            device_token,
        )
    }

    /// Like [`Self::from_shared_device_with_token`], passing the owning adapter's exact
    /// [`wgpu::DownlevelCapabilities`] so `DownlevelFlags::ANISOTROPIC_FILTERING`
    /// gates sampler and shader anisotropy directly.
    pub(crate) fn from_shared_device_with_downlevel_and_token(
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_info: wgpu::AdapterInfo,
        downlevel: wgpu::DownlevelCapabilities,
        device_token: crate::GpuDeviceToken,
    ) -> Result<Box<Self>, TrianglePipelineError> {
        let (features, limits) = Self::shared_device_minimum();
        if !limits.check_limits(&device.limits()) {
            return Err(TrianglePipelineError::SharedDeviceLimits {
                adapter: adapter_info.name,
            });
        }
        if !device.features().contains(features) {
            return Err(TrianglePipelineError::TimestampQueryUnsupported {
                adapter: adapter_info.name,
            });
        }
        let errors = Arc::new(BoundedErrorSink::default());
        let uncaptured = Arc::clone(&errors);
        device.on_uncaptured_error(Arc::new(move |error| {
            uncaptured.record(error.to_string());
            eprintln!("wgpu uncaptured error on the shared presentation device: {error}");
        }));
        let max_anisotropy = max_anisotropy_for_downlevel(downlevel);
        let pass_clock = GpuPassClock::from_trace(&device, &queue);
        let gpu = GpuDevice {
            device,
            device_token,
            queue,
            backend: adapter_info.backend,
            device_type: adapter_info.device_type,
            max_anisotropy,
            pass_clock,
            #[cfg(all(test, feature = "host-gpu-tests"))]
            adapter_info,
            errors,
        };
        Self::assemble(None, gpu)
    }

    fn assemble(
        instance: Option<wgpu::Instance>,
        gpu: GpuDevice,
    ) -> Result<Box<Self>, TrianglePipelineError> {
        let device = &gpu.device;
        let presentation_status_reduce_shader =
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("fn64-presentation-status-reduce"),
                source: wgpu::ShaderSource::Wgsl(PRESENTATION_STATUS_REDUCE_WGSL.into()),
            });
        let presentation_status_reduce_pipeline =
            device.recorded_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("fn64-presentation-status-reduce"),
                layout: None,
                module: &presentation_status_reduce_shader,
                entry_point: Some(PRESENTATION_STATUS_REDUCE_ENTRY_POINT),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            });
        let presentation_status_reduce_1x_shader =
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("fn64-presentation-status-reduce-1x"),
                source: wgpu::ShaderSource::Wgsl(PRESENTATION_STATUS_REDUCE_1X_WGSL.into()),
            });
        let presentation_status_reduce_1x_pipeline =
            device.recorded_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("fn64-presentation-status-reduce-1x"),
                layout: None,
                module: &presentation_status_reduce_1x_shader,
                entry_point: Some(PRESENTATION_STATUS_REDUCE_1X_ENTRY_POINT),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            });
        let vertex_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fn64-triangle-pipeline-vertex"),
            source: wgpu::ShaderSource::Wgsl(TRIANGLE_PIPELINE_VERTEX_WGSL.into()),
        });
        let fragment_source =
            prepare_exact_triangle_fragment_wgsl(triangle_pipeline_fragment_wgsl());
        let fragment_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fn64-triangle-pipeline-fragment"),
            source: wgpu::ShaderSource::Wgsl(fragment_source.into()),
        });

        let raster_params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-raster-params"),
            size: RASTER_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let combine_params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-combine-params"),
            size: COMBINE_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let tmem_bytes_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-tmem-bytes"),
            size: TMEM_BYTES_BUFFER_SIZE,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let tmem_validity_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-tmem-validity"),
            size: TMEM_VALIDITY_BUFFER_SIZE,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let tile_binding_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-tile-binding"),
            size: TILE_BINDING_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let alpha_compare_params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-alpha-compare-params"),
            size: ALPHA_COMPARE_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let coverage_params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-coverage-params"),
            size: COVERAGE_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let material_params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-material-params"),
            size: MATERIAL_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let blend_params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-blend-params"),
            size: BLEND_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let framebuffer_color_dummy_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-framebuffer-color-dummy"),
            size: FRAMEBUFFER_COLOR_DUMMY_BUFFER_SIZE,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64-triangle-pipeline-bind-group-layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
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
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                // Published committed-TMEM textured-draw card §2/§3
                // (Option B, mandatory): the committed TMEM byte image and
                // its parallel validity bitmap, read-only storage buffers
                // (the storage-buffer convention carried over from the retired
                // standalone direct-texel / three-nearest prototypes -- not
                // `texture_2d`/`sampler`, which Option A would have used
                // and which this card explicitly rejects), plus the bound
                // tile's `TileBindingParams` uniform.
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                // Alpha-compare production card §3b: `FragmentAlphaCompareParams`,
                // the real post-combiner discard gate's mode/threshold uniform.
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                // Production coverage node 1: `FragmentCoverageParams`, the
                // real per-fragment `cvg_dst`/coverage-alpha uniform.
                wgpu::BindGroupLayoutEntry {
                    binding: 6,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                // Production literal combiner Slice B: `FragmentMaterialParams`,
                // the real per-triangle PRIMITIVE/ENVIRONMENT/PRIM_LOD_FRAC
                // combiner-input uniform.
                wgpu::BindGroupLayoutEntry {
                    binding: 7,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                // Production blend wiring slice 1: `FragmentBlendParams`,
                // the admitted-subset resolved blend-cycle uniform.
                wgpu::BindGroupLayoutEntry {
                    binding: 8,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                // Framebuffer-blend Slice B: the per-draw destination-color
                // snapshot, read-only storage (this crate's TMEM
                // storage-buffer convention, bindings 2/3). A fixture whose
                // `reads_framebuffer_color` is false still binds SOME buffer
                // here (wgpu requires every layout entry to have a bound
                // resource) -- a single always-allocated dummy buffer shared
                // across every non-reading fixture in a submission.
                wgpu::BindGroupLayoutEntry {
                    binding: 9,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        // Prewarm-only bind group: exercised once here so a bind-group-layout
        // mismatch surfaces at `request()` time (the `errors.count()` check
        // below), not on the first real `submit_triangles` call. Each real
        // draw builds its own bind group over its own per-draw uniform
        // buffers (see `submit_triangles`) -- this prewarm instance and its
        // buffers are not retained on the renderer.
        let prewarm_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-triangle-pipeline-prewarm-bind-group"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: raster_params_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: combine_params_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: tmem_bytes_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: tmem_validity_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: tile_binding_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: alpha_compare_params_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: coverage_params_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: material_params_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: blend_params_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 9,
                    resource: framebuffer_color_dummy_buffer.as_entire_binding(),
                },
            ],
        });
        let _ = &prewarm_bind_group;
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("fn64-triangle-pipeline-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        // Four precreated `Z_CMP`x`Z_UPD` pipeline variants (production
        // depth-slice task card §3/RT64's own eight-PSO ubershader
        // precedent, module doc above): identical vertex/fragment modules,
        // identical `primitive`/`multisample`/`targets` state across all
        // four, varying only `depth_stencil.depth_compare`/
        // `depth_write_enabled` per [`DEPTH_STENCIL_VARIANTS`] -- matching
        // RT64's own upfront-precreation shape, nothing compiled on the draw
        // path. Index order matches [`depth_pipeline_index`] exactly.
        let pipelines = create_triangle_pipelines(
            device,
            &pipeline_layout,
            &vertex_shader,
            &fragment_shader,
            1,
            STATUS_FORMAT,
        );

        let _ = device.poll(wgpu::PollType::Poll);
        if gpu.errors.count() != 0 {
            return Err(TrianglePipelineError::PipelinePrewarm(
                gpu.errors
                    .first()
                    .unwrap_or_else(|| "uncaptured validation error".into()),
            ));
        }

        Ok(Box::new(TrianglePipelineRenderer {
            _instance: instance,
            gpu,
            pipelines,
            bind_group_layout,
            #[cfg(all(test, feature = "host-gpu-tests"))]
            compute_raster_round_trip_pipeline: OnceLock::new(),
            #[cfg(all(test, feature = "host-gpu-tests"))]
            compute_triangle_coverage_pipeline: OnceLock::new(),
            compute_triangle_color_pipeline: OnceLock::new(),
            framebuffer_color_dummy_buffer,
            geometry_span: None,
            retained_span_targets: None,
            presentation_resources: None,
            presentation_status_reduce_pipeline,
            presentation_status_reduce_1x_pipeline,
            presentation_pipelines: None,
            fixture_upload: FixtureUpload::new(),
            compute_hot_color_buffers: Vec::new(),
            compute_hot_color_chain_status_readback: None,
            compute_hot_color_plan_scratch: ComputeHotColorPlanScratch::default(),
            compute_hot_color_resource_generations: 0,
            compute_hot_color_chain_groups: Vec::new(),
            compute_hot_color_chain_groups_generation: u64::MAX,
            readback_pool: None,
            sync_wait_count: 0,
            vi_scanout_pass: None,
        }))
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(super) fn compute_raster_round_trip_pipeline(&self) -> &wgpu::ComputePipeline {
        self.compute_raster_round_trip_pipeline.get_or_init(|| {
            let shader = self
                .gpu
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("fn64-compute-raster-rgba16-round-trip"),
                    source: wgpu::ShaderSource::Wgsl(COMPUTE_RASTER_RGBA16_ROUND_TRIP_WGSL.into()),
                });
            self.gpu
                .device
                .recorded_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("fn64-compute-raster-rgba16-round-trip"),
                    layout: None,
                    module: &shader,
                    entry_point: Some(COMPUTE_RASTER_RGBA16_ROUND_TRIP_ENTRY_POINT),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    cache: None,
                })
        })
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(super) fn compute_triangle_coverage_pipeline(&self) -> &wgpu::ComputePipeline {
        self.compute_triangle_coverage_pipeline.get_or_init(|| {
            let shader = self
                .gpu
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("fn64-compute-triangle-coverage"),
                    source: wgpu::ShaderSource::Wgsl(
                        crate::shader_manifest::compute_triangle_color_wgsl().into(),
                    ),
                });
            self.gpu
                .device
                .recorded_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("fn64-compute-triangle-coverage"),
                    layout: None,
                    module: &shader,
                    entry_point: Some(COMPUTE_TRIANGLE_COVERAGE_ENTRY_POINT),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    cache: None,
                })
        })
    }

    pub(super) fn compute_triangle_color_pipeline(&self) -> &wgpu::ComputePipeline {
        self.compute_triangle_color_pipeline.get_or_init(|| {
            let shader = self
                .gpu
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("fn64-compute-triangle-hot-color"),
                    source: wgpu::ShaderSource::Wgsl(
                        crate::shader_manifest::compute_triangle_color_wgsl().into(),
                    ),
                });
            self.gpu
                .device
                .recorded_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("fn64-compute-triangle-hot-color"),
                    layout: None,
                    module: &shader,
                    entry_point: Some(COMPUTE_TRIANGLE_HOT_COLOR_ENTRY_POINT),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    cache: None,
                })
        })
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub const fn adapter_info(&self) -> &wgpu::AdapterInfo {
        &self.gpu.adapter_info
    }

    pub(crate) fn device(&self) -> &wgpu::Device {
        &self.gpu.device
    }

    pub(crate) const fn device_token(&self) -> crate::GpuDeviceToken {
        self.gpu.device_token
    }

    pub(crate) fn queue(&self) -> &wgpu::Queue {
        &self.gpu.queue
    }

    pub(crate) const fn poll_timeout(&self) -> std::time::Duration {
        self.gpu.poll_timeout()
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn set_pass_clock(&mut self, clock: Option<GpuPassClock>) {
        self.gpu.pass_clock = clock;
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) const fn has_pass_clock(&self) -> bool {
        self.gpu.pass_clock.is_some()
    }

    /// Total synchronous `device.poll(Wait)` stalls issued by this renderer.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) const fn sync_wait_count(&self) -> u64 {
        self.sync_wait_count
    }

    /// Uncaptured device errors recorded since construction, with the first message.
    pub(crate) fn poisoned(&self) -> Option<TrianglePipelineError> {
        let count = self.gpu.errors.count();
        (count != 0).then(|| TrianglePipelineError::DevicePoisoned {
            count,
            first: self.gpu.errors.first(),
        })
    }
}

/// The four depth-variant triangle pipelines for one attachment shape.
pub(super) fn create_triangle_pipelines(
    device: &wgpu::Device,
    pipeline_layout: &wgpu::PipelineLayout,
    vertex_shader: &wgpu::ShaderModule,
    fragment_shader: &wgpu::ShaderModule,
    sample_count: u32,
    status_format: wgpu::TextureFormat,
) -> [wgpu::RenderPipeline; 4] {
    DEPTH_STENCIL_VARIANTS.map(|(depth_compare, depth_write_enabled)| {
        device.recorded_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("fn64-triangle-pipeline"),
            layout: Some(pipeline_layout),
            vertex: wgpu::VertexState {
                module: vertex_shader,
                entry_point: Some(TRIANGLE_PIPELINE_VERTEX_ENTRY_POINT),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Some(RasterVertex::layout())],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: Some(depth_write_enabled),
                depth_compare: Some(depth_compare),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: sample_count,
                ..wgpu::MultisampleState::default()
            },
            fragment: Some(wgpu::FragmentState {
                module: fragment_shader,
                entry_point: Some(TRIANGLE_PIPELINE_FRAGMENT_ENTRY_POINT),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                // Second attachment (card audit repair: "observable shader
                // failure status"): `fs_main`'s own `FragmentOutput::
                // tmem_sample_status`, one `TMEM_SAMPLE_STATUS_*` code per
                // fragment -- read back and checked by
                // `production.rs`'s draw-completion path, never silently
                // discarded.
                targets: &[
                    Some(wgpu::ColorTargetState {
                        format: COLOR_FORMAT,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    }),
                    Some(wgpu::ColorTargetState {
                        format: status_format,
                        // Later successful draws cannot erase a sampling failure
                        // before the field's single readback.
                        blend: Some(wgpu::BlendState {
                            color: wgpu::BlendComponent {
                                operation: wgpu::BlendOperation::Max,
                                src_factor: wgpu::BlendFactor::One,
                                dst_factor: wgpu::BlendFactor::One,
                            },
                            alpha: wgpu::BlendComponent::REPLACE,
                        }),
                        write_mask: wgpu::ColorWrites::RED,
                    }),
                ],
            }),
            multiview_mask: None,
            cache: None,
        })
    })
}

#[derive(Default)]
struct BoundedErrorSink {
    count: AtomicUsize,
    first: Mutex<Option<String>>,
}

impl BoundedErrorSink {
    fn record(&self, error: String) {
        let _ = self
            .count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                count.checked_add(1)
            });
        let mut first = self.first.lock().expect("wgpu error sink poisoned");
        if first.is_none() {
            *first = Some(error);
        }
    }

    fn count(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    fn first(&self) -> Option<String> {
        self.first.lock().expect("wgpu error sink poisoned").clone()
    }
}
