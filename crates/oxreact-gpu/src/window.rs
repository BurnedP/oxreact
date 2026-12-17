// SPDX-License-Identifier: MIT

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, Ordering},
};

use oxreact_paint::{CommittedFrame, display_items::Frame};
use wgpu::CurrentSurfaceTexture as Current;

use crate::{
    AdapterPreference, AdapterSource, AdapterSummary, BackendAttempt, BackendKind,
    EnumeratedAdapters, Error, FailureStage, GpuSelectionConfig, GraphicsError, Renderer,
    StageError, StaticRenderer, TargetPlatform, candidate_plan, instance_for_backend,
    log_selection, native_instance, resolve_selection_config, select_adapter, select_with_source,
    validate_extent,
};

#[derive(Debug)]
pub struct WindowRenderer {
    presenter: SurfacePresenter,
    renderer: Renderer,
    scene: wgpu::TextureView,
}

impl WindowRenderer {
    pub async fn new(
        window: impl Into<wgpu::SurfaceTarget<'static>>,
        frame: &Frame,
        scene_size: [u32; 2],
    ) -> Result<Self, Error> {
        Self::with_surface(WindowSurface::new(window)?, frame, scene_size).await
    }

    pub async fn with_surface(
        WindowSurface {
            instance, surface, ..
        }: WindowSurface,
        frame: &Frame,
        scene_size: [u32; 2],
    ) -> Result<Self, Error> {
        let adapter = Renderer::adapter(&instance, Some(&surface)).await?;
        let renderer = Renderer::new(&adapter).await?;
        let presenter = SurfacePresenter::new(surface, &adapter, &renderer.device, scene_size)?;
        let scene = presenter.view(&renderer.render_scene(frame, scene_size));
        Ok(Self {
            presenter,
            renderer,
            scene,
        })
    }

    pub fn adapter_name(&self) -> &str {
        self.renderer.adapter_name()
    }

    /// Return true when a frame was submitted to the surface.
    pub fn present(
        &mut self,
        size: [u32; 2],
        before_present: impl FnOnce(),
    ) -> Result<bool, Error> {
        self.presenter.present(
            &self.renderer.device,
            &self.renderer.queue,
            size,
            &self.scene,
            before_present,
        )
    }
}

/// A window's surface and the instance that owns it.
///
/// Create it where the window system allows. macOS hands out a window's
/// native handle only on the main thread, so a host makes the surface there
/// and moves it to its render thread; elsewhere the render thread can make
/// it, off the startup path.
#[derive(Debug)]
pub struct WindowSurface {
    backend: BackendKind,
    instance: wgpu::Instance,
    surface: wgpu::Surface<'static>,
}

impl WindowSurface {
    pub fn new(window: impl Into<wgpu::SurfaceTarget<'static>>) -> Result<Self, Error> {
        let _span = crate::StartupSpan::new("instance-and-surface");
        let backend = candidate_plan(TargetPlatform::current(), GpuSelectionConfig::default())
            .into_iter()
            .next()
            .map_or(BackendKind::Vulkan, |spec| spec.backend);
        let instance = native_instance();
        let surface = instance.create_surface(window)?;
        Ok(Self {
            backend,
            instance,
            surface,
        })
    }

    pub fn backend(&self) -> BackendKind {
        self.backend
    }
}

type DisplayHandleFactory = Arc<dyn Fn() -> Box<dyn wgpu::wgt::WgpuHasDisplayHandle> + Send + Sync>;

/// The instance and device shared by the windows of one application. The first
/// render thread selects the adapter against its surface after the initial tick,
/// falling back across backends and adapters when startup fails.
pub struct WindowGraphics {
    config: Result<GpuSelectionConfig, GraphicsError>,
    display_factory: Option<DisplayHandleFactory>,
    state: Mutex<GraphicsState>,
    locked_for_app: Arc<AtomicBool>,
    submissions: Arc<RwLock<()>>,
}

impl fmt::Debug for WindowGraphics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowGraphics")
            .field("config", &self.config)
            .field("has_display_factory", &self.display_factory.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct GraphicsState {
    instances: HashMap<BackendKind, wgpu::Instance>,
    device: Option<WindowDevice>,
    failed_adapters: HashSet<(BackendKind, String)>,
    startup_failures: Vec<BackendAttempt>,
}

#[derive(Clone, Debug)]
struct WindowDevice {
    backend: BackendKind,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
}

impl WindowDevice {
    fn scene(&self) -> StaticRenderer {
        StaticRenderer::with_device(&self.adapter, self.device.clone(), self.queue.clone())
    }
}

impl WindowGraphics {
    pub fn new(preference: AdapterPreference) -> Self {
        Self {
            config: resolve_selection_config(preference),
            display_factory: None,
            state: Mutex::default(),
            locked_for_app: Arc::new(AtomicBool::new(false)),
            submissions: Arc::default(),
        }
    }

    pub fn with_config(config: GpuSelectionConfig) -> Self {
        Self {
            config: Ok(config),
            display_factory: None,
            state: Mutex::default(),
            locked_for_app: Arc::new(AtomicBool::new(false)),
            submissions: Arc::default(),
        }
    }

    /// Supply the window system's display handle so EGL/GLES instances can
    /// present to native Wayland and X11 surfaces instead of surfaceless EGL.
    pub fn with_display_handle(
        mut self,
        factory: impl Fn() -> Box<dyn wgpu::wgt::WgpuHasDisplayHandle> + Send + Sync + 'static,
    ) -> Self {
        self.display_factory = Some(Arc::new(factory));
        self
    }

    pub fn config(&self) -> Result<GpuSelectionConfig, GraphicsError> {
        self.config.clone()
    }

    /// The first backend this graphics configuration will try, or `None` if
    /// already locked to a backend (returns that locked backend) or disabled.
    pub fn primary_backend(&self) -> Option<BackendKind> {
        let state = self.state.lock().unwrap();
        if let Some(device) = &state.device {
            return Some(device.backend);
        }
        drop(state);
        let config = self.config.as_ref().ok()?;
        candidate_plan(TargetPlatform::current(), *config)
            .into_iter()
            .next()
            .map(|spec| spec.backend)
    }

    fn instance_for(&self, backend: BackendKind) -> wgpu::Instance {
        let mut state = self.state.lock().unwrap();
        state
            .instances
            .entry(backend)
            .or_insert_with(|| {
                let display = self.display_factory.as_ref().map(|make| make());
                instance_for_backend(backend, display)
            })
            .clone()
    }

    pub fn surface_for_backend(
        &self,
        backend: BackendKind,
        window: impl Into<wgpu::SurfaceTarget<'static>>,
    ) -> Result<WindowSurface, Error> {
        let _span = crate::StartupSpan::new("instance-and-surface");
        let instance = self.instance_for(backend);
        let surface = instance.create_surface(window)?;
        Ok(WindowSurface {
            backend,
            instance,
            surface,
        })
    }

    pub fn surface(
        &self,
        window: impl Into<wgpu::SurfaceTarget<'static>>,
    ) -> Result<WindowSurface, Error> {
        let backend = self.primary_backend().ok_or_else(|| {
            self.config
                .as_ref()
                .err()
                .cloned()
                .unwrap_or_else(|| self.finish_startup_error())
        })?;
        self.surface_for_backend(backend, window)
    }

    /// Lock in the active backend once the app's first window has presented.
    pub fn mark_presented(&self) {
        self.locked_for_app.store(true, Ordering::Release);
    }

    /// Record a pre-first-present failure on `renderer`, release the tentative
    /// device so another candidate can be tried, and return `true` if the
    /// startup fallback loop should retry.
    pub fn report_first_frame_failure(
        &self,
        renderer: SharedWindowRenderer,
        stage: FailureStage,
        reason: String,
    ) -> bool {
        let info = renderer.window.renderer.adapter_info().clone();
        let backend = BackendKind::from_wgpu(info.backend);
        drop(renderer);
        let mut state = self.state.lock().unwrap();
        if self.locked_for_app.load(Ordering::Acquire) {
            return false;
        }
        if let Some(backend) = backend {
            state.failed_adapters.insert((backend, info.name.clone()));
        }
        let driver = match (info.driver.is_empty(), info.driver_info.is_empty()) {
            (true, true) => None,
            (false, true) => Some(info.driver),
            (true, false) => Some(info.driver_info),
            (false, false) => Some(format!("{} ({})", info.driver, info.driver_info)),
        };
        state.startup_failures.push(BackendAttempt {
            backend,
            tier: None,
            adapter_name: Some(info.name),
            device_type: Some(info.device_type),
            driver,
            stage,
            reason,
        });
        state.device = None;
        true
    }

    /// Build a complete `GraphicsError` combining all recorded startup failures.
    pub fn finish_startup_error(&self) -> GraphicsError {
        let config = match &self.config {
            Ok(config) => *config,
            Err(error) => return error.clone(),
        };
        let mut attempts = self.state.lock().unwrap().startup_failures.clone();
        if attempts.is_empty() && config.backend == crate::BackendOverride::None {
            attempts.push(BackendAttempt {
                backend: None,
                tier: None,
                adapter_name: None,
                device_type: None,
                driver: None,
                stage: FailureStage::Config,
                reason: "GPU backends disabled by configuration (none)".to_owned(),
            });
        }
        GraphicsError {
            platform: TargetPlatform::current(),
            config,
            attempts,
        }
    }

    /// Create a renderer for a window, falling back across every configured
    /// backend and adapter until one initializes its pipelines and configures
    /// the window surface cleanly.
    pub fn startup_renderer<F>(
        &self,
        mut initial_surface: Option<WindowSurface>,
        mut create_surface: F,
        size: [u32; 2],
        on_device_lost: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<SharedWindowRenderer, GraphicsError>
    where
        F: FnMut(BackendKind) -> Result<WindowSurface, String>,
    {
        let config = self.config.clone()?;
        let existing = self.state.lock().unwrap().device.clone();
        if let Some(device) = existing {
            let surface = match initial_surface.take() {
                Some(surface) if surface.backend == device.backend => surface,
                _ => create_surface(device.backend).map_err(|reason| GraphicsError {
                    platform: TargetPlatform::current(),
                    config,
                    attempts: vec![BackendAttempt {
                        backend: Some(device.backend),
                        tier: None,
                        adapter_name: Some(device.adapter.get_info().name),
                        device_type: Some(device.adapter.get_info().device_type),
                        driver: None,
                        stage: FailureStage::Surface,
                        reason,
                    }],
                })?,
            };
            if !device.adapter.is_surface_supported(&surface.surface) {
                return Err(GraphicsError {
                    platform: TargetPlatform::current(),
                    config,
                    attempts: vec![BackendAttempt {
                        backend: Some(device.backend),
                        tier: None,
                        adapter_name: Some(device.adapter.get_info().name),
                        device_type: Some(device.adapter.get_info().device_type),
                        driver: None,
                        stage: FailureStage::Surface,
                        reason: "the app's graphics adapter cannot present to this window".into(),
                    }],
                });
            }
            let _submitting = self.submissions.read().unwrap();
            let renderer = device.scene();
            let window = StaticWindowRenderer::with_renderer(
                surface.surface,
                &device.adapter,
                size,
                renderer,
            )
            .map_err(|error| GraphicsError {
                platform: TargetPlatform::current(),
                config,
                attempts: vec![BackendAttempt {
                    backend: Some(device.backend),
                    tier: None,
                    adapter_name: Some(device.adapter.get_info().name),
                    device_type: Some(device.adapter.get_info().device_type),
                    driver: None,
                    stage: FailureStage::SurfaceConfig,
                    reason: error.to_string(),
                }],
            })?;
            return Ok(SharedWindowRenderer {
                window,
                submissions: self.submissions.clone(),
            });
        }

        let failed_adapters = self.state.lock().unwrap().failed_adapters.clone();
        let on_device_lost: Arc<dyn Fn(String) + Send + Sync> = Arc::new(on_device_lost);

        struct WindowSource<'a, F> {
            initial_surface: Option<WindowSurface>,
            create_surface: F,
            surfaces: HashMap<BackendKind, WindowSurface>,
            size: [u32; 2],
            failed_adapters: HashSet<(BackendKind, String)>,
            locked_for_app: &'a Arc<AtomicBool>,
            on_device_lost: Arc<dyn Fn(String) + Send + Sync>,
        }

        impl<F> AdapterSource for WindowSource<'_, F>
        where
            F: FnMut(BackendKind) -> Result<WindowSurface, String>,
        {
            type Handle = wgpu::Adapter;
            type Activated = (WindowDevice, StaticWindowRenderer);

            fn enumerate(
                &mut self,
                backend: BackendKind,
            ) -> Result<EnumeratedAdapters<Self::Handle>, StageError> {
                if !self.surfaces.contains_key(&backend) {
                    let surface = if self
                        .initial_surface
                        .as_ref()
                        .is_some_and(|s| s.backend == backend)
                    {
                        self.initial_surface.take().unwrap()
                    } else {
                        (self.create_surface)(backend)
                            .map_err(|reason| (FailureStage::Surface, reason))?
                    };
                    self.surfaces.insert(backend, surface);
                }
                let surface = self.surfaces.get(&backend).expect("surface inserted");
                let adapters =
                    pollster::block_on(surface.instance.enumerate_adapters(backend.to_wgpu()));
                Ok(adapters
                    .into_iter()
                    .filter(|adapter| {
                        !self
                            .failed_adapters
                            .contains(&(backend, adapter.get_info().name))
                    })
                    .map(|adapter| {
                        (
                            AdapterSummary::from_adapter(&adapter, Some(&surface.surface)),
                            adapter,
                        )
                    })
                    .collect())
            }

            fn activate(
                &mut self,
                summary: &AdapterSummary,
                adapter: Self::Handle,
                is_fallback: bool,
            ) -> Result<Self::Activated, StageError> {
                let device_start = crate::StartupSpan::new("device");
                let (device, queue) = pollster::block_on(crate::connect(&adapter))
                    .map_err(|error| (FailureStage::Device, error.to_string()))?;
                drop(device_start);
                let on_lost = Arc::clone(&self.on_device_lost);
                let locked = Arc::clone(self.locked_for_app);
                device.set_device_lost_callback(move |reason, message| {
                    // Before the first frame presents, a broken driver losing
                    // its device must let startup fall through to the next
                    // candidate instead of aborting the app early.
                    if reason == wgpu::DeviceLostReason::Unknown && locked.load(Ordering::Acquire) {
                        on_lost(message);
                    }
                });
                let renderer = StaticRenderer::with_validated_device(
                    &adapter,
                    device.clone(),
                    queue.clone(),
                    is_fallback,
                )?;
                let surface = match self.surfaces.remove(&summary.backend) {
                    Some(surface) => surface,
                    None => (self.create_surface)(summary.backend)
                        .map_err(|reason| (FailureStage::Surface, reason))?,
                };
                let mut window = StaticWindowRenderer::with_renderer(
                    surface.surface,
                    &adapter,
                    self.size,
                    renderer,
                )
                .map_err(|error| (FailureStage::SurfaceConfig, error.to_string()))?;
                if !self.size.contains(&0) {
                    let val_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
                    let int_scope = device.push_error_scope(wgpu::ErrorFilter::Internal);
                    let config_res = window.presenter.configure(&device, self.size);
                    let int_err = pollster::block_on(int_scope.pop());
                    let val_err = pollster::block_on(val_scope.pop());
                    config_res.map_err(|error| (FailureStage::SurfaceConfig, error.to_string()))?;
                    if let Some(err) = int_err {
                        return Err((
                            FailureStage::SurfaceConfig,
                            format!("surface configuration internal error: {err}"),
                        ));
                    }
                    if let Some(err) = val_err {
                        return Err((
                            FailureStage::SurfaceConfig,
                            format!("surface configuration validation error: {err}"),
                        ));
                    }
                }
                let window_device = WindowDevice {
                    backend: summary.backend,
                    adapter,
                    device,
                    queue,
                };
                Ok((window_device, window))
            }
        }

        let mut source = WindowSource {
            initial_surface,
            create_surface,
            surfaces: HashMap::new(),
            size,
            failed_adapters,
            locked_for_app: &self.locked_for_app,
            on_device_lost,
        };

        let adapter_start = crate::StartupSpan::new("adapter");
        let outcome = select_with_source(TargetPlatform::current(), config, true, &mut source);
        drop(adapter_start);

        match outcome {
            Ok(mut selected) => {
                let mut state = self.state.lock().unwrap();
                if !state.startup_failures.is_empty() {
                    let mut combined = state.startup_failures.clone();
                    combined.extend(selected.prior_attempts);
                    selected.prior_attempts = combined;
                    selected.fallback_used = true;
                }
                state.startup_failures = selected.prior_attempts.clone();
                let (window_device, window) = selected.activated;
                state.device = Some(window_device);
                drop(state);
                let log_selected = crate::SelectedAdapter {
                    summary: selected.summary,
                    activated: (),
                    fallback_used: selected.fallback_used,
                    prior_attempts: selected.prior_attempts,
                };
                log_selection(&log_selected);
                Ok(SharedWindowRenderer {
                    window,
                    submissions: self.submissions.clone(),
                })
            }
            Err(mut error) => {
                let state = self.state.lock().unwrap();
                if !state.startup_failures.is_empty() {
                    let mut combined = state.startup_failures.clone();
                    combined.extend(error.attempts);
                    error.attempts = combined;
                }
                Err(error)
            }
        }
    }

    #[cfg(test)]
    fn device(
        &self,
        surface: Option<&wgpu::Surface<'_>>,
        on_device_lost: impl Fn(String) + Send + 'static,
    ) -> Result<WindowDevice, Error> {
        let mut state = self.state.lock().unwrap();
        if let Some(device) = state.device.as_ref() {
            return Ok(device.clone());
        }
        let config = self.config.clone()?;
        let backend = candidate_plan(TargetPlatform::current(), config)
            .into_iter()
            .next()
            .map_or(BackendKind::Vulkan, |spec| spec.backend);
        let instance = state
            .instances
            .entry(backend)
            .or_insert_with(|| instance_for_backend(backend, None))
            .clone();
        drop(state);
        let adapter = pollster::block_on(select_adapter(&instance, surface, config.preference))?;
        let (device, queue) = pollster::block_on(crate::connect(&adapter))?;
        device.set_device_lost_callback(move |reason, message| {
            if reason == wgpu::DeviceLostReason::Unknown {
                on_device_lost(message);
            }
        });
        let device = WindowDevice {
            backend,
            adapter,
            device,
            queue,
        };
        self.state.lock().unwrap().device = Some(device.clone());
        Ok(device)
    }

    pub fn renderer(
        &self,
        surface: WindowSurface,
        size: [u32; 2],
        on_device_lost: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<SharedWindowRenderer, Error> {
        self.startup_renderer(
            Some(surface),
            |backend| {
                Err(format!(
                    "no surface factory provided for fallback backend {}",
                    backend.name()
                ))
            },
            size,
            on_device_lost,
        )
        .map_err(Into::into)
    }
}

/// Independent scene resources and surface on the app's shared queue.
#[derive(Debug)]
pub struct SharedWindowRenderer {
    window: StaticWindowRenderer,
    submissions: Arc<RwLock<()>>,
}

impl SharedWindowRenderer {
    pub fn with_scene<T>(&mut self, work: impl FnOnce(&mut StaticRenderer) -> T) -> T {
        let _submitting = self.submissions.read().unwrap();
        work(self.window.renderer_mut())
    }

    pub fn render(&mut self, frame: &CommittedFrame) -> Result<(), Error> {
        let _submitting = self.submissions.read().unwrap();
        self.window.render(frame)
    }

    pub fn present(
        &mut self,
        size: [u32; 2],
        before_present: impl FnOnce(),
    ) -> Result<bool, Error> {
        // wgpu waits for an empty device queue when it configures a surface.
        // A submission from another render thread during that wait can fail validation.
        if self.window.presenter.needs_configuration(size)
            && !size.contains(&0)
            && self.window.scene.is_some()
        {
            let _exclusive = self.submissions.write().unwrap();
            self.window
                .presenter
                .configure(self.window.renderer.device(), size)?;
        }
        let _submitting = self.submissions.read().unwrap();
        self.window.present(size, before_present)
    }
}

#[derive(Debug)]
pub struct StaticWindowRenderer {
    presenter: SurfacePresenter,
    renderer: StaticRenderer,
    scene: Option<wgpu::TextureView>,
}

impl StaticWindowRenderer {
    pub async fn new(
        WindowSurface {
            instance, surface, ..
        }: WindowSurface,
        size: [u32; 2],
        preference: AdapterPreference,
    ) -> Result<Self, Error> {
        let adapter_start = crate::StartupSpan::new("adapter");
        let adapter = select_adapter(&instance, Some(&surface), preference).await?;
        drop(adapter_start);
        let renderer = StaticRenderer::new(&adapter).await?;
        Self::with_renderer(surface, &adapter, size, renderer)
    }

    fn with_renderer(
        surface: wgpu::Surface<'static>,
        adapter: &wgpu::Adapter,
        size: [u32; 2],
        renderer: StaticRenderer,
    ) -> Result<Self, Error> {
        let _presenter = crate::StartupSpan::new("surface-pipeline");
        let presenter = SurfacePresenter::new(surface, adapter, renderer.device(), size)?;
        Ok(Self {
            presenter,
            renderer,
            scene: None,
        })
    }

    pub fn renderer_mut(&mut self) -> &mut StaticRenderer {
        &mut self.renderer
    }

    /// Encode `frame`. A frame the device has no memory for leaves the
    /// previous scene on screen, so the window and the process stay up; the
    /// next frame tries again.
    pub fn render(&mut self, frame: &CommittedFrame) -> Result<(), Error> {
        match self.renderer.render_cached(frame) {
            Ok(scene) => {
                self.scene = Some(self.presenter.view(&scene));
                Ok(())
            }
            Err(error) if self.scene.is_some() && crate::is_out_of_memory(error.as_ref()) => {
                eprintln!("oxreact-gpu: kept the previous frame on screen: {error}");
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub fn present(
        &mut self,
        size: [u32; 2],
        before_present: impl FnOnce(),
    ) -> Result<bool, Error> {
        let Some(scene) = &self.scene else {
            return Ok(false);
        };
        self.presenter.present(
            self.renderer.device(),
            self.renderer.queue(),
            size,
            scene,
            before_present,
        )
    }
}

#[derive(Debug)]
struct SurfacePresenter {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    blitter: wgpu::util::TextureBlitter,
    needs_configure: bool,
}

/// Overrides the surface present mode: `fifo` (default), `mailbox` or
/// `immediate`.
pub const PRESENT_MODE_ENV: &str = "OXREACT_PRESENT_MODE";

/// Fifo, or the mode [`PRESENT_MODE_ENV`] names when the surface offers it.
/// On Wayland, NVIDIA's Fifo commits wait on wp_fifo_v1 barriers that the
/// compositor clears when it presents; the override lets a session where a
/// barrier is never cleared (the window stops receiving frame callbacks)
/// present without one.
fn present_mode(value: Option<&str>, available: &[wgpu::PresentMode]) -> wgpu::PresentMode {
    let requested = match value.map(str::trim).unwrap_or("") {
        "" | "fifo" => return wgpu::PresentMode::Fifo,
        "mailbox" => wgpu::PresentMode::Mailbox,
        "immediate" => wgpu::PresentMode::Immediate,
        other => {
            eprintln!(
                "oxreact-gpu: ignoring {PRESENT_MODE_ENV}={other:?}: expected fifo, mailbox or immediate"
            );
            return wgpu::PresentMode::Fifo;
        }
    };
    if available.contains(&requested) {
        requested
    } else {
        eprintln!("oxreact-gpu: the surface does not offer {requested:?}; presenting with Fifo");
        wgpu::PresentMode::Fifo
    }
}

impl SurfacePresenter {
    fn new(
        surface: wgpu::Surface<'static>,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        [width, height]: [u32; 2],
    ) -> Result<Self, Error> {
        let mut config = surface
            .get_default_config(adapter, width.max(1), height.max(1))
            .ok_or("surface has no default format")?;
        let capabilities = surface.get_capabilities(adapter);
        if let Some(format) = capabilities.formats.iter().find(|format| {
            matches!(
                format,
                wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
            )
        }) {
            config.format = *format;
        }
        if config.format.is_srgb() && !crate::adapter_supports_view_formats(adapter) {
            return Err(
                "surface only offers sRGB formats, which require DownlevelFlags::VIEW_FORMATS"
                    .into(),
            );
        }
        config.present_mode = present_mode(
            std::env::var(PRESENT_MODE_ENV).ok().as_deref(),
            &capabilities.present_modes,
        );
        let blitter = wgpu::util::TextureBlitterBuilder::new(device, config.format)
            .sample_type(wgpu::FilterMode::Linear)
            .build();
        Ok(Self {
            surface,
            config,
            blitter,
            needs_configure: true,
        })
    }

    fn view(&self, scene: &wgpu::Texture) -> wgpu::TextureView {
        // If the surface encodes on write, sample through a decoding view.
        scene.create_view(&wgpu::TextureViewDescriptor {
            format: self
                .config
                .format
                .is_srgb()
                .then_some(wgpu::TextureFormat::Rgba8UnormSrgb),
            usage: Some(wgpu::TextureUsages::TEXTURE_BINDING),
            ..Default::default()
        })
    }

    fn needs_configuration(&self, size: [u32; 2]) -> bool {
        self.needs_configure || [self.config.width, self.config.height] != size
    }

    fn configure(&mut self, device: &wgpu::Device, size: [u32; 2]) -> Result<(), Error> {
        validate_extent(device, size)?;
        [self.config.width, self.config.height] = size;
        self.surface.configure(device, &self.config);
        self.needs_configure = false;
        Ok(())
    }

    fn present(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        [width, height]: [u32; 2],
        scene: &wgpu::TextureView,
        before_present: impl FnOnce(),
    ) -> Result<bool, Error> {
        if width == 0 || height == 0 {
            return Ok(false);
        }
        if self.needs_configuration([width, height]) {
            self.configure(device, [width, height])?;
        }

        let acquire = crate::timing::span(crate::timing::Stage::Acquire);
        let current = self.surface.get_current_texture();
        drop(acquire);
        let output = match current {
            Current::Success(output) => output,
            Current::Suboptimal(output) => {
                self.needs_configure = true;
                output
            }
            Current::Timeout | Current::Occluded => return Ok(false),
            Current::Outdated | Current::Lost => {
                self.needs_configure = true;
                return Ok(false);
            }
            Current::Validation => {
                return Err("surface acquisition failed validation".into());
            }
        };
        let target = output.texture.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        self.blitter.copy(device, &mut encoder, scene, &target);
        crate::timing::gpu_wait(device, crate::timing::Stage::SyncWait);
        queue.submit([encoder.finish()]);
        crate::timing::gpu_wait(device, crate::timing::Stage::PresentGpu);
        before_present();
        queue.present(output);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxreact_types::{
        NodeId,
        render::{ResourceMessage, ResourceSeq, ResourceUpdate},
    };

    #[test]
    fn the_present_mode_is_fifo_unless_overridden_with_an_offered_mode() {
        use wgpu::PresentMode::{Fifo, Immediate, Mailbox};
        let offered = [Fifo, Mailbox];
        for value in [
            None,
            Some(""),
            Some("fifo"),
            Some("vsync"),
            Some("immediate"),
        ] {
            assert_eq!(present_mode(value, &offered), Fifo, "{value:?}");
        }
        assert_eq!(present_mode(Some("mailbox"), &offered), Mailbox);
        assert_eq!(
            present_mode(Some(" immediate "), &[Fifo, Immediate]),
            Immediate
        );
    }

    #[test]
    fn windows_share_a_device_but_own_their_canvas_versions() {
        if std::env::var("OXREACT_GPU_TESTS").as_deref() != Ok("1") {
            return;
        }
        let graphics = WindowGraphics::new(AdapterPreference::Auto);
        let left = graphics.device(None, |_| {}).unwrap();
        let right = graphics.device(None, |_| {}).unwrap();
        assert_eq!(left.device, right.device);
        assert_eq!(left.queue, right.queue);

        let mut left = left.scene();
        let mut right = right.scene();
        let id = NodeId::new(1, 0).unwrap();
        let resize = |scene: &mut StaticRenderer, seq, size| {
            scene
                .apply_resources([ResourceMessage {
                    document: oxreact_types::DocumentId::ROOT,
                    boundary: true,
                    seq: ResourceSeq(seq),
                    update: ResourceUpdate::ResizeCanvas { id, size },
                }])
                .unwrap();
        };
        resize(&mut left, 1, [3, 2]);
        resize(&mut right, 1, [2, 4]);
        resize(&mut left, 2, [1, 1]);
        assert_eq!(
            left.read_canvas(id, ResourceSeq(2), None).unwrap().size,
            [1, 1]
        );
        drop(left);
        let pixels = right.read_canvas(id, ResourceSeq(1), None).unwrap();
        assert_eq!(pixels.size, [2, 4]);
        assert_eq!(pixels.rgba, [0; 32]);
    }

    #[test]
    fn headless_with_none_backend_returns_structured_graphics_error() {
        let config = GpuSelectionConfig {
            preference: AdapterPreference::Auto,
            backend: crate::BackendOverride::None,
        };
        let err = pollster::block_on(StaticRenderer::headless_with(config))
            .expect_err("none backend must fail");
        assert_eq!(err.attempts.len(), 1);
        assert_eq!(err.attempts[0].stage, FailureStage::Config);
        assert!(err.diagnostic_report("TestApp").contains("TestApp"));
    }

    #[test]
    fn window_graphics_none_backend_fails_without_creating_surface() {
        let config = GpuSelectionConfig {
            preference: AdapterPreference::Auto,
            backend: crate::BackendOverride::None,
        };
        let graphics = WindowGraphics::with_config(config);
        assert_eq!(graphics.primary_backend(), None);
        let mut called = false;
        let err = graphics
            .startup_renderer(
                None,
                |_| {
                    called = true;
                    Err("should not be called".into())
                },
                [640, 480],
                |_| {},
            )
            .expect_err("none backend must fail");
        assert!(!called, "create_surface must not run when backend is none");
        assert_eq!(err.attempts.len(), 1);
        assert_eq!(err.attempts[0].stage, FailureStage::Config);
        let finished = graphics.finish_startup_error();
        assert_eq!(finished.attempts.len(), 1);
        assert_eq!(finished.attempts[0].stage, FailureStage::Config);
    }

    #[test]
    fn measure_primary_vello_validation_when_gpu_tests_enabled() {
        if std::env::var("OXREACT_GPU_TESTS").as_deref() != Ok("1") {
            return;
        }
        let config = GpuSelectionConfig::new(AdapterPreference::Auto);
        let renderer = pollster::block_on(StaticRenderer::headless_with(config))
            .expect("primary headless renderer");
        let start = std::time::Instant::now();
        let vello = vello::Renderer::new(
            renderer.device(),
            oxreact_canvas::vello_options(renderer.device()),
        )
        .expect("vello renderer initializes on primary adapter");
        let elapsed = start.elapsed();
        drop(vello);
        let _ = renderer.adapter_name();
        if std::env::var("OXREACT_STARTUP_PROFILE").is_ok() {
            eprintln!(
                "vello-primary-init: {:.2}ms on {} ({:?})",
                elapsed.as_secs_f64() * 1000.0,
                renderer.adapter_name(),
                renderer.backend()
            );
        }
    }
}
