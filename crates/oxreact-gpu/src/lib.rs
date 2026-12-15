// SPDX-License-Identifier: MIT
//! GPU rendering, presentation and readback through one native wgpu backend
//! per platform: Vulkan on Linux, Metal on macOS, Direct3D 12 on Windows.

mod primitives;
mod scope;
mod selection;
mod startup;
mod static_scene;
mod window;

use std::{sync::mpsc, time::Duration};

/// Render-thread timing (`OXREACT_RENDER_TIMING`).
pub use oxreact_canvas::timing;
use oxreact_paint::display_items::Frame;
use primitives::Primitives;
pub use scope::{OutOfMemory, is_out_of_memory};
pub use selection::{
    AdapterCapabilities, AdapterSource, AdapterSummary, AdapterTier, BackendAttempt, BackendKind,
    BackendOverride, CandidateSpec, EnumeratedAdapters, FailureStage, GpuSelectionConfig,
    GraphicsError, SelectedAdapter, StageError, TargetPlatform, candidate_plan,
    format_selection_log, log_selection, select_with_source,
};
pub use startup::StartupSpan;
pub use static_scene::{CanvasMemoryStats, CanvasPixels, StaticRenderer, TileStats, Trim};
pub use window::{
    SharedWindowRenderer, StaticWindowRenderer, WindowGraphics, WindowRenderer, WindowSurface,
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// WGSL source for `text_coverage(mask, srgb)`, shared by text renderers.
pub const TEXT_COVERAGE_WGSL: &str = include_str!("../shaders/text_coverage.wgsl");

const SCENE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// The backend Oxreact renders through on this platform. Cargo.toml
/// enables the matching wgpu feature.
const fn native_backend() -> wgpu::Backends {
    if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else if cfg!(windows) {
        wgpu::Backends::DX12
    } else {
        wgpu::Backends::VULKAN
    }
}

/// Human-readable name of [`native_backend`], for errors and logs.
pub const fn native_backend_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "Metal"
    } else if cfg!(windows) {
        "Direct3D 12"
    } else {
        "Vulkan"
    }
}

pub(crate) fn instance_for_backend(
    backend: BackendKind,
    display: Option<Box<dyn wgpu::wgt::WgpuHasDisplayHandle>>,
) -> wgpu::Instance {
    let mut descriptor = match display {
        Some(handle) => wgpu::InstanceDescriptor::new_with_display_handle(handle),
        None => wgpu::InstanceDescriptor::new_without_display_handle(),
    };
    descriptor.backends = backend.to_wgpu();
    wgpu::Instance::new(descriptor)
}

fn native_instance() -> wgpu::Instance {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = native_backend();
    wgpu::Instance::new(descriptor)
}

pub(crate) fn resolve_selection_config(
    preference: AdapterPreference,
) -> Result<GpuSelectionConfig, GraphicsError> {
    let cli = (preference != AdapterPreference::Auto).then_some(preference);
    GpuSelectionConfig::from_env(cli).map_err(|reason| GraphicsError {
        platform: TargetPlatform::current(),
        config: GpuSelectionConfig::new(preference),
        attempts: vec![BackendAttempt {
            backend: None,
            tier: None,
            adapter_name: None,
            device_type: None,
            driver: None,
            stage: FailureStage::Config,
            reason,
        }],
    })
}

pub(crate) async fn select_headless_renderer(
    config: GpuSelectionConfig,
) -> Result<StaticRenderer, GraphicsError> {
    struct HeadlessSource;

    impl AdapterSource for HeadlessSource {
        type Handle = wgpu::Adapter;
        type Activated = StaticRenderer;

        fn enumerate(
            &mut self,
            backend: BackendKind,
        ) -> Result<EnumeratedAdapters<Self::Handle>, StageError> {
            let instance = instance_for_backend(backend, None);
            let adapters = pollster::block_on(instance.enumerate_adapters(backend.to_wgpu()));
            Ok(adapters
                .into_iter()
                .map(|adapter| (AdapterSummary::from_adapter(&adapter, None), adapter))
                .collect())
        }

        fn activate(
            &mut self,
            _summary: &AdapterSummary,
            adapter: Self::Handle,
            is_fallback: bool,
        ) -> Result<Self::Activated, StageError> {
            let device_start = crate::StartupSpan::new("device");
            let (device, queue) = pollster::block_on(connect(&adapter))
                .map_err(|error| (FailureStage::Device, error.to_string()))?;
            drop(device_start);
            StaticRenderer::with_validated_device(&adapter, device, queue, is_fallback)
        }
    }

    let mut source = HeadlessSource;
    let selected = select_with_source(TargetPlatform::current(), config, false, &mut source)?;
    log_selection(&selected);
    Ok(selected.activated)
}

pub(crate) fn adapter_supports_view_formats(adapter: &wgpu::Adapter) -> bool {
    adapter
        .get_downlevel_capabilities()
        .flags
        .contains(wgpu::DownlevelFlags::VIEW_FORMATS)
}

pub(crate) fn scene_view_formats(supports_view_formats: bool) -> &'static [wgpu::TextureFormat] {
    if supports_view_formats {
        &[wgpu::TextureFormat::Rgba8UnormSrgb]
    } else {
        &[]
    }
}

#[derive(Debug)]
pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    primitives: Primitives,
    adapter_info: wgpu::AdapterInfo,
    supports_view_formats: bool,
}

impl Renderer {
    pub async fn headless() -> Result<Self, Error> {
        let config = resolve_selection_config(AdapterPreference::Auto)?;
        struct PrimitivesSource;

        impl AdapterSource for PrimitivesSource {
            type Handle = wgpu::Adapter;
            type Activated = Renderer;

            fn enumerate(
                &mut self,
                backend: BackendKind,
            ) -> Result<EnumeratedAdapters<Self::Handle>, StageError> {
                let instance = instance_for_backend(backend, None);
                let adapters = pollster::block_on(instance.enumerate_adapters(backend.to_wgpu()));
                Ok(adapters
                    .into_iter()
                    .map(|adapter| (AdapterSummary::from_adapter(&adapter, None), adapter))
                    .collect())
            }

            fn activate(
                &mut self,
                _summary: &AdapterSummary,
                adapter: Self::Handle,
                _is_fallback: bool,
            ) -> Result<Self::Activated, StageError> {
                pollster::block_on(Renderer::new(&adapter))
                    .map_err(|error| (FailureStage::Device, error.to_string()))
            }
        }

        let mut source = PrimitivesSource;
        let selected = select_with_source(TargetPlatform::current(), config, false, &mut source)?;
        log_selection(&selected);
        Ok(selected.activated)
    }

    async fn adapter(
        instance: &wgpu::Instance,
        surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<wgpu::Adapter, Error> {
        Ok(instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                compatible_surface: surface,
                ..Default::default()
            })
            .await?)
    }

    async fn new(adapter: &wgpu::Adapter) -> Result<Self, Error> {
        let (device, queue) = connect(adapter).await?;
        let primitives = Primitives::new(&device);
        Ok(Self {
            device,
            queue,
            primitives,
            adapter_info: adapter.get_info(),
            supports_view_formats: adapter_supports_view_formats(adapter),
        })
    }

    pub fn adapter_name(&self) -> &str {
        &self.adapter_info.name
    }

    fn render_scene(&self, frame: &Frame, [width, height]: [u32; 2]) -> wgpu::Texture {
        let scene = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("oxreact scene"),
            size: extent(width, height),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: SCENE_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: scene_view_formats(self.supports_view_formats),
        });

        let mut encoder = self.device.create_command_encoder(&Default::default());
        self.primitives.draw(
            &self.device,
            &self.queue,
            &mut encoder,
            &scene.create_view(&Default::default()),
            frame,
            [width, height],
        );
        self.queue.submit([encoder.finish()]);
        scene
    }

    /// Draw an opaque display-item frame and return top-down, tightly packed RGBA8.
    pub fn render_rgba(&self, frame: &Frame, size: [u32; 2]) -> Result<Vec<u8>, Error> {
        validate_extent(&self.device, size)?;
        let scene = self.render_scene(frame, size);
        readback_rgba(&self.device, &self.queue, &scene)
    }
}

/// Sets the device memory block size, in MiB, that wgpu sub-allocates
/// textures and buffers from (4 to 256), or `auto` for wgpu's own sizing.
pub const MEMBLOCK_ENV: &str = "OXREACT_GPU_MEMBLOCK_MB";

/// Device memory blocks are 4 MiB unless [`MEMBLOCK_ENV`] says otherwise.
const DEFAULT_MEMBLOCK_MIB: u64 = 4;

/// The device every renderer asks for, with the memory hint from
/// [`memory_hints`]. Metal and OpenGL ES ignore the hint.
fn device_descriptor() -> wgpu::DeviceDescriptor<'static> {
    wgpu::DeviceDescriptor {
        memory_hints: memory_hints(std::env::var(MEMBLOCK_ENV).ok().as_deref()),
        ..Default::default()
    }
}

/// Fixed device memory blocks of [`DEFAULT_MEMBLOCK_MIB`], or what
/// [`MEMBLOCK_ENV`] asks for. A block stays reserved while any allocation
/// in it lives, and wgpu's MemoryUsage hint grows blocks to 64 MiB, so a
/// page that churns many small textures (one per Excalidraw element and zoom
/// level) leaves a few live ones in each of many large blocks. On an RTX
/// 3070, zooming a 5,000-element drawing out to fit reserved 3.4 GiB with
/// MemoryUsage and 2.0 GiB with 4 MiB blocks, for the same 230 to 800 MiB
/// allocated. Allocations larger than a block get their own.
fn memory_hints(value: Option<&str>) -> wgpu::MemoryHints {
    let fixed = |mib: u64| wgpu::MemoryHints::Manual {
        suballocated_device_memory_block_size: mib << 20..mib << 20,
    };
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return fixed(DEFAULT_MEMBLOCK_MIB);
    };
    if value == "auto" {
        return wgpu::MemoryHints::MemoryUsage;
    }
    match value.parse::<u64>() {
        Ok(mib @ 4..=256) => fixed(mib),
        _ => {
            eprintln!(
                "oxreact-gpu: ignoring {MEMBLOCK_ENV}={value:?}: expected 4 to 256 MiB or auto"
            );
            fixed(DEFAULT_MEMBLOCK_MIB)
        }
    }
}

async fn connect(adapter: &wgpu::Adapter) -> Result<(wgpu::Device, wgpu::Queue), Error> {
    Ok(adapter.request_device(&device_descriptor()).await?)
}

fn validate_extent(device: &wgpu::Device, [width, height]: [u32; 2]) -> Result<(), Error> {
    let limit = device.limits().max_texture_dimension_2d;
    if width == 0 || height == 0 || width > limit || height > limit {
        return Err(format!("invalid render extent {width}×{height} (limit {limit})").into());
    }
    Ok(())
}

// WARP and lavapipe execute submissions on the CPU. Bound a slow software
// submission separately from a stalled hardware queue.
fn submission_timeout(device_type: wgpu::DeviceType) -> Duration {
    if device_type == wgpu::DeviceType::Cpu {
        Duration::from_secs(45)
    } else {
        Duration::from_secs(10)
    }
}

fn readback_rgba(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    scene: &wgpu::Texture,
) -> Result<Vec<u8>, Error> {
    readback_region(
        device,
        queue,
        scene,
        [0, 0],
        [scene.width(), scene.height()],
    )
}

fn readback_region(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    [x, y]: [u32; 2],
    [width, height]: [u32; 2],
) -> Result<Vec<u8>, Error> {
    let row_bytes = width * 4;
    let padded_row = row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer_size = u64::from(padded_row) * u64::from(height);
    if buffer_size > device.limits().max_buffer_size {
        return Err("readback exceeds the GPU staging buffer limit".into());
    }
    let (staging, failure) = scope::scoped(device, || {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("oxreact readback"),
            size: buffer_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        })
    });
    if let Some(failure) = failure {
        return Err(failure.into_error());
    }

    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            origin: wgpu::Origin3d { x, y, z: 0 },
            ..texture.as_image_copy()
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &staging,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_row),
                rows_per_image: Some(height),
            },
        },
        extent(width, height),
    );

    let submission = queue.submit([encoder.finish()]);
    let (sender, receiver) = mpsc::channel();
    let slice = staging.slice(..);
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = sender.send(result);
    });
    let timeout = submission_timeout(device.adapter_info().device_type);
    device.poll(wgpu::PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(timeout),
    })?;
    receiver.recv_timeout(timeout)??;

    let mapped = slice.get_mapped_range()?;
    let mut rgba = Vec::with_capacity(row_bytes as usize * height as usize);
    for row in mapped.chunks_exact(padded_row as usize) {
        rgba.extend_from_slice(&row[..row_bytes as usize]);
    }
    drop(mapped);
    staging.unmap();
    Ok(rgba)
}

fn extent(width: u32, height: u32) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn memory_blocks_are_4_mib_unless_the_environment_says_otherwise() {
        use wgpu::MemoryHints;
        let block = |value| match super::memory_hints(value) {
            MemoryHints::Manual {
                suballocated_device_memory_block_size: size,
            } => {
                assert_eq!(size.start, size.end);
                Some(size.start >> 20)
            }
            _ => None,
        };
        for unset in [None, Some(""), Some("  ")] {
            assert_eq!(block(unset), Some(4));
        }
        assert_eq!(block(Some(" 16\n")), Some(16));
        assert_eq!(block(Some("256")), Some(256));
        assert!(matches!(
            super::memory_hints(Some("auto")),
            MemoryHints::MemoryUsage
        ));
        for bad in ["3", "257", "0", "-4", "8.5", "big"] {
            assert_eq!(block(Some(bad)), Some(4), "{bad}");
        }
    }

    #[test]
    fn only_cpu_adapters_get_the_longer_submission_wait() {
        use wgpu::DeviceType::*;

        for device in [DiscreteGpu, IntegratedGpu, VirtualGpu, Other] {
            assert_eq!(super::submission_timeout(device).as_secs(), 10);
        }
        assert_eq!(super::submission_timeout(Cpu).as_secs(), 45);
    }

    #[test]
    fn vello_accepts_our_wgpu_device() {
        let _make_renderer =
            |device: &wgpu::Device| vello::Renderer::new(device, vello::RendererOptions::default());
    }

    #[test]
    fn scene_view_formats_requires_downlevel_view_formats_support() {
        assert_eq!(
            super::scene_view_formats(true),
            &[wgpu::TextureFormat::Rgba8UnormSrgb]
        );
        assert!(super::scene_view_formats(false).is_empty());
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    #[test]
    fn gles_runs_vello_and_static_scene_when_available() {
        if std::env::var("OXREACT_GPU_TESTS").as_deref() != Ok("1") {
            return;
        }
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::GL;
        let instance = wgpu::Instance::new(descriptor);
        let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::GL));
        let Some(adapter) = adapters.into_iter().next() else {
            return;
        };
        let Ok((device, queue)) = pollster::block_on(crate::connect(&adapter)) else {
            // Some surfaceless EGL drivers (such as NVIDIA without a display
            // handle) reject headless device creation; windowed fallback uses
            // the event loop's display handle.
            return;
        };

        let scope_val = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let scope_int = device.push_error_scope(wgpu::ErrorFilter::Internal);
        let mut vello = vello::Renderer::new(&device, oxreact_canvas::vello_options(&device))
            .expect("vello::Renderer::new failed on GL");
        let mut scene = vello::Scene::new();
        scene.fill(
            vello::peniko::Fill::NonZero,
            vello::kurbo::Affine::IDENTITY,
            vello::peniko::Color::from_rgba8(255, 0, 0, 255),
            None,
            &vello::kurbo::Rect::new(0.0, 0.0, 32.0, 32.0),
        );
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("gles vello probe"),
            size: crate::extent(32, 32),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&Default::default());
        vello
            .render_to_texture(
                &device,
                &queue,
                &scene,
                &view,
                &vello::RenderParams {
                    base_color: vello::peniko::Color::TRANSPARENT,
                    width: 32,
                    height: 32,
                    antialiasing_method: vello::AaConfig::Area,
                },
            )
            .expect("vello render_to_texture failed on GL");
        let rgba = crate::readback_rgba(&device, &queue, &target).expect("readback failed");
        let _canvas = oxreact_canvas::Renderer::new(&device, &queue)
            .expect("oxreact_canvas::Renderer::new failed on GL");
        let _static_renderer =
            crate::StaticRenderer::with_device(&adapter, device.clone(), queue.clone());
        let err_int = pollster::block_on(scope_int.pop());
        let err_val = pollster::block_on(scope_val.pop());
        assert!(err_int.is_none(), "GL internal error: {err_int:?}");
        assert!(err_val.is_none(), "GL validation error: {err_val:?}");
        assert_eq!(
            &rgba[(16 * 32 + 16) * 4..(16 * 32 + 16) * 4 + 4],
            &[255, 0, 0, 255]
        );
    }
}

/// Selection among the native-backend adapters visible to the runtime.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AdapterPreference {
    #[default]
    Auto,
    Software,
    Hardware,
}

impl std::str::FromStr for AdapterPreference {
    type Err = &'static str;

    fn from_str(mode: &str) -> Result<Self, Self::Err> {
        match mode {
            "auto" => Ok(Self::Auto),
            "software" => Ok(Self::Software),
            "hardware" => Ok(Self::Hardware),
            _ => Err("expected auto, software, or hardware"),
        }
    }
}

async fn select_adapter(
    instance: &wgpu::Instance,
    surface: Option<&wgpu::Surface<'_>>,
    preference: AdapterPreference,
) -> Result<wgpu::Adapter, Error> {
    if preference == AdapterPreference::Auto {
        return Renderer::adapter(instance, surface).await;
    }
    use wgpu::DeviceType as Device;
    let adapters = instance.enumerate_adapters(native_backend()).await;
    adapters
        .into_iter()
        .filter(|adapter| surface.is_none_or(|surface| adapter.is_surface_supported(surface)))
        .filter_map(|adapter| {
            let priority = match (preference, adapter.get_info().device_type) {
                (AdapterPreference::Software, Device::Cpu) => 0,
                (AdapterPreference::Hardware, Device::DiscreteGpu) => 0,
                (AdapterPreference::Hardware, Device::IntegratedGpu) => 1,
                (AdapterPreference::Hardware, Device::VirtualGpu) => 2,
                _ => return None,
            };
            Some((priority, adapter))
        })
        .min_by_key(|(priority, _)| *priority)
        .map(|(_, adapter)| adapter)
        .ok_or_else(|| {
            format!(
                "no compatible {preference:?} {} adapter",
                native_backend_name()
            )
            .into()
        })
}
