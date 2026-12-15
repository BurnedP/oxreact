// SPDX-License-Identifier: MIT

mod accessibility;
mod activation;
#[cfg(target_os = "macos")]
mod apple_events;
mod context;
mod labeled;
#[cfg(target_os = "macos")]
mod macos_menu;
#[cfg(any(target_os = "macos", windows))]
pub(crate) mod native_menu;
mod registry;
mod state;
#[cfg(windows)]
mod win32_menu;

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use oxreact_assets::Pack;
use oxreact_compositor::HitSnapshots;
use oxreact_gpu::{
    BackendKind, FailureStage, GpuSelectionConfig, GraphicsError, SharedWindowRenderer,
    WindowGraphics, WindowSurface,
};
use oxreact_js::{
    DocumentShutdown,
    document::{DocumentError, DocumentTask, InputResult},
};
use oxreact_paint::HitSnapshot;
use oxreact_types::{
    Size,
    host::{AppWindowId, Input, InputTask, WindowVisibilityUpdate},
    native::{NativeDispatcher, OpenWindowReply, WindowOp, WindowOptions},
    render::{FrameTick, Viewport, WindowFrameId},
};
use serde::Deserialize;
use serde_json::json;
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::{Fullscreen, Window, WindowAttributes, WindowId},
};

pub(crate) use self::registry::WindowAddress;
use self::{registry::WindowRegistry, state::WindowState};
use crate::{
    GpuAdapter, HostError,
    canvas::PendingCanvasRequests,
    clock::{DEFAULT_REFRESH, FrameClock, FrameWake, TickChannel},
    control::{self, Call, Reply, Request, Server},
    document::{
        DocumentControl, DocumentThread, HostRuntime, desktop_media, initialize_v8,
        join_document_thread, manifest, open_pack, request_document_stop, run_packed,
    },
    failure,
    ime::CursorArea,
    menu::MenuSelection,
    native::{ModuleDialogs, NativeRuntime, WindowOpener, WindowSink},
    pipeline::{self, RenderPipeline},
    services::{
        ClipboardMode, FileDialogMode, FileDialogQueue, FullscreenMode, MemoryClipboard,
        RecordedFullscreen,
    },
    timeline::Timeline,
    window_state,
};

#[derive(Clone, Debug)]
pub struct WindowRequest {
    pub input: PathBuf,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub title: Option<String>,
    pub gpu_adapter: GpuAdapter,
    pub exit_after_first_frame: bool,
    pub test_control: Option<PathBuf>,
    /// Record the primary window's journal and frames to this file.
    pub record_journal: Option<PathBuf>,
    /// Warn when a layout read forces the engine to lay out.
    pub forced_layout: bool,
    /// The developer overlays windows start with.
    pub debug_overlays: oxreact_types::render::DebugOverlays,
    /// Whether the keyboard chord changes the overlays: off for a runtime built
    /// with developer hooks disabled.
    pub overlay_chord: bool,
    /// An app runtime's native modules.
    pub native: Option<Arc<dyn NativeDispatcher>>,
}

#[derive(Debug)]
pub(crate) enum WindowRunError {
    Host(HostError),
    Graphics {
        app_name: String,
        error: GraphicsError,
        dialog_shown: bool,
    },
}

impl From<HostError> for WindowRunError {
    fn from(error: HostError) -> Self {
        Self::Host(error)
    }
}

pub fn run_window(request: WindowRequest) -> Result<(), HostError> {
    run_window_detailed(request, Vec::new(), None, false, None).map_err(|error| match error {
        WindowRunError::Host(host) => host,
        WindowRunError::Graphics { error, .. } => failure("GpuError", error),
    })
}

pub(crate) fn run_window_detailed(
    request: WindowRequest,
    argv: Vec<std::ffi::OsString>,
    gpu_config: Option<GpuSelectionConfig>,
    show_error_dialog: bool,
    inspector: Option<crate::inspector::Inspector>,
) -> Result<(), WindowRunError> {
    crate::process_start();
    let setup_start = oxreact_gpu::StartupSpan::new("pack-v8-and-event-loop");
    let pack = Arc::new(open_pack(&request.input)?);
    let manifest = manifest(&pack)?;
    let updater = crate::updater::UpdaterService::from_manifest(manifest.as_ref());
    let Some(mut desktop) = activation::DesktopLaunches::start(
        manifest.as_ref(),
        argv,
        request.native.is_some(),
        request.test_control.is_some(),
    )?
    else {
        return Ok(());
    };
    // Only the primary instance records. A launch forwarded to it returned
    // above and must not touch the path it may share with the primary.
    let recorder = request
        .record_journal
        .as_deref()
        .map(|path| crate::journal_tap::start(path, &pack))
        .transpose()?;
    let settings = WindowSettings::load(manifest)?;
    let window_state_store = settings
        .window_state
        .then(|| oxreact_js::app_data_directory(&settings.app_id))
        .flatten()
        .map(window_state::Store::new);
    let (entry, _dev) = crate::document::document_location(&pack)?;
    initialize_v8();
    let mut builder = EventLoop::<Event>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        // AppKit key equivalents otherwise run before the document gets
        // its keydown and can bypass native close-request handlers.
        builder.with_default_menu(false);
    }
    let events = builder
        .build()
        .map_err(|error| failure("WindowError", error))?;
    #[cfg(windows)]
    {
        let proxy = events.create_proxy();
        muda::MenuEvent::set_event_handler(Some(move |event: muda::MenuEvent| {
            let _ = proxy.send_event(Event::WinMenu(event.id));
        }));
    }
    desktop.listen(events.create_proxy())?;
    let display_handle = events.owned_display_handle();
    let graphics = match gpu_config {
        Some(config) => WindowGraphics::with_config(config),
        None => WindowGraphics::new(request.gpu_adapter),
    }
    .with_display_handle(move || Box::new(display_handle.clone()));
    drop(setup_start);
    let native = request.native.clone().map(NativeRuntime::primary);
    let icon = crate::icon::load_pack_icon(&pack);
    let notifications = (request.test_control.is_none() && !(cfg!(target_os = "macos") && _dev))
        .then(|| {
            let proxy = events.create_proxy();
            crate::shell::notifications::Service::new(
                settings.app_name.clone(),
                settings.desktop_entry.clone().filter(|_| !_dev),
                pack.clone(),
                entry.clone(),
                move |event| {
                    let _ = proxy.send_event(Event::NotificationEvent(event));
                },
            )
        });
    #[cfg(target_os = "linux")]
    let shortcuts = if request.test_control.is_none() {
        use crate::shell::shortcuts::{Backend, Service};
        use winit::platform::x11::EventLoopExtX11;
        let proxy = events.create_proxy();
        // XWayland passive grabs cover only X clients. A Wayland session
        // uses the desktop portal even if winit was forced to use X11.
        let wayland_session = std::env::var("XDG_SESSION_TYPE")
            .map(|kind| kind.eq_ignore_ascii_case("wayland"))
            .unwrap_or_else(|_| std::env::var_os("WAYLAND_DISPLAY").is_some());
        let backend = if events.is_x11() && !wayland_session {
            Backend::X11
        } else {
            Backend::Portal
        };
        Service::new(backend, move |owner, event| {
            let _ = proxy.send_event(Event::Shortcut(owner, event));
        })
    } else {
        None
    };
    #[cfg(any(target_os = "macos", windows))]
    let shortcuts = if request.test_control.is_none() {
        let proxy = events.create_proxy();
        crate::shell::shortcuts::Controller::new(move |message| {
            proxy
                .send_event(Event::DesktopShortcut(message))
                .map_err(|closed| {
                    let Event::DesktopShortcut(message) = closed.0 else {
                        unreachable!()
                    };
                    message
                })
        })
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let tray = if request.test_control.is_none() {
        let proxy = events.create_proxy();
        crate::shell::tray::Service::new(
            pack.clone(),
            settings.app_name.clone(),
            move |owner, action| {
                let _ = proxy.send_event(Event::Tray(owner, action));
            },
        )
    } else {
        None
    };
    #[cfg(any(target_os = "macos", windows))]
    let tray = request.test_control.is_none().then(|| {
        let proxy = events.create_proxy();
        crate::shell::tray::Service::new(move |command| {
            if let Err(winit::event_loop::EventLoopClosed(Event::DesktopTray(command))) =
                proxy.send_event(Event::DesktopTray(command))
            {
                command.closed();
            }
        })
    });
    let mut app = App {
        shortcuts,
        tray,
        #[cfg(any(target_os = "macos", windows))]
        tray_items: Default::default(),
        notifications,
        desktop,
        relaunch: false,
        origins: Default::default(),
        #[cfg(target_os = "macos")]
        menu: macos_menu::AppMenu::new(events.create_proxy()),
        #[cfg(target_os = "linux")]
        wayland_drops: None,
        #[cfg(target_os = "linux")]
        linux_error_dialog: None,
        show_error_dialog,
        dialog_shown: false,
        memory: crate::memory::Trimmer::new(Instant::now()),
        native,
        updater,
        windows: WindowRegistry::new(),
        retiring: HashMap::new(),
        opening: HashMap::new(),
        control_renderers: Default::default(),
        graphics: Arc::new(graphics),
        proxy: events.create_proxy(),
        clipboard: MemoryClipboard::default(),
        file_dialogs: FileDialogQueue::default(),
        request,
        recorder,
        recorder_claimed: false,
        inspector,
        pack,
        icon,
        settings,
        window_state_store,
        entry,
        server: None,
        error: None,
        graphics_error: None,
    };
    let result = events
        .run_app(&mut app)
        .map_err(|error| failure("WindowError", error));
    let mut shutdown = Ok(());
    for (_, reply) in app.opening.drain() {
        reply.finish(Err(failure(
            "WindowError",
            "app stopped before first presentation",
        )));
    }
    for mut window in app.windows.drain().chain(app.retiring.into_values()) {
        window.save_state_now();
        window.detach_window_services();
        shutdown = shutdown.and(window.threads.stop());
    }
    if let Some(native) = &app.native {
        native.dispatcher.exit();
    }
    result?;
    shutdown?;
    if let Some(error) = app.graphics_error {
        return Err(WindowRunError::Graphics {
            app_name: app.settings.title,
            error,
            dialog_shown: app.dialog_shown,
        });
    }
    if let Some(error) = app.error {
        return Err(WindowRunError::Host(error));
    }
    drop(app.notifications.take());
    drop(app.shortcuts.take());
    #[cfg(any(target_os = "macos", windows))]
    drop(app.tray_items);
    drop(app.tray.take());
    drop(app.desktop);
    if app.relaunch {
        crate::relaunch().map_err(|e| failure("LaunchError", e))?;
    }
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
struct WindowManifest {
    #[serde(default)]
    distribution: WindowDistribution,
    #[serde(default)]
    shell: WindowShell,
    app_name: Option<String>,
    window: Option<WindowDefaults>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowShell {
    window_state: bool,
}

#[derive(Debug, Default, Deserialize)]
struct WindowDistribution {
    identifier: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct WindowDefaults {
    label: Option<String>,
    title: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    resizable: Option<bool>,
}

#[derive(Debug)]
struct WindowSettings {
    app_name: String,
    desktop_entry: Option<String>,
    primary_label: Option<String>,
    app_id: String,
    window_state: bool,
    title: String,
    size: LogicalSize<u32>,
    resizable: bool,
}

impl WindowSettings {
    fn load(manifest: Option<serde_json::Value>) -> Result<Self, HostError> {
        let manifest: WindowManifest = manifest
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| failure("PackError", error))?
            .unwrap_or_default();
        let window = manifest.window.unwrap_or_default();
        let app_name = manifest
            .app_name
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "oxreact-runtime".into());
        let identifier = manifest.distribution.identifier.filter(|id| !id.is_empty());
        Ok(Self {
            primary_label: window.label,
            window_state: manifest.shell.window_state,
            title: window.title.unwrap_or_else(|| app_name.clone()),
            size: LogicalSize::new(window.width.unwrap_or(800), window.height.unwrap_or(600)),
            resizable: window.resizable.unwrap_or(true),
            app_id: identifier.clone().unwrap_or_else(|| app_name.clone()),
            app_name,
            desktop_entry: identifier,
        })
    }

    fn size_for(&self, options: &WindowOptions) -> Result<LogicalSize<u32>, HostError> {
        let size = LogicalSize::new(
            options.width.unwrap_or(self.size.width),
            options.height.unwrap_or(self.size.height),
        );
        if size.width == 0 || size.height == 0 {
            return Err(failure(
                "ViewportError",
                "window dimensions must be positive",
            ));
        }
        Ok(size)
    }
}

/// The pack contains one compiled document. Serve it for its entry and
/// same-origin extensionless routes, keeping physical assets out of navigation.
fn app_location(
    entry: &url::Url,
    requested: Option<&str>,
    pack: &Pack,
) -> Result<url::Url, HostError> {
    let Some(requested) = requested else {
        return Ok(entry.clone());
    };
    let url = entry
        .join(requested)
        .map_err(|error| failure("WindowError", error))?;
    if url.origin() != entry.origin()
        || !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(failure(
            "WindowError",
            "window URL must have the app origin",
        ));
    }
    if url.path() != entry.path() && !(entry.path() == "/" && url.path() == "/index.html") {
        let path = percent_encoding::percent_decode_str(url.path())
            .decode_utf8()
            .map_err(|error| failure("WindowError", error))?;
        if path.starts_with("/__oxreact/")
            || path.contains('\\')
            || path.contains('\0')
            || path
                .rsplit('/')
                .next()
                .is_some_and(|name| name.contains('.'))
            || pack.entry_mime(&path).is_some()
        {
            return Err(failure("WindowError", "the pack cannot open this document"));
        }
    }
    Ok(url)
}

enum OpenReply {
    Control(mpsc::Sender<Reply>),
    Native(OpenWindowReply),
}

impl OpenReply {
    fn finish(self, result: Result<AppWindowId, HostError>) {
        match self {
            Self::Control(reply) => {
                control::send(reply, result.map(|id| json!({"windowId": id.to_string()})))
            }
            Self::Native(reply) => reply(result.map_err(|error| error.to_string())),
        }
    }
}

enum Event {
    DocumentAccessibility(AppWindowId, accessibility::DocumentOutput),
    Shortcut(AppWindowId, oxreact_types::native::ShortcutEvent),
    #[cfg(any(target_os = "macos", windows))]
    DesktopTray(crate::shell::tray::Command),
    #[cfg(any(target_os = "macos", windows))]
    DesktopShortcut(crate::shell::shortcuts::Message),
    Tray(AppWindowId, crate::shell::tray::Delivery),
    Notification(
        oxreact_types::native::NotificationRequest,
        oxreact_types::native::ShellReply,
    ),
    NotificationEvent(oxreact_types::native::NotificationEvent),
    ModulesReady,
    DeliverActivations,
    WatchActivations(
        AppWindowId,
        std::sync::Weak<oxreact_types::host::ActivationReceiver>,
    ),
    #[cfg(windows)]
    WinMenu(muda::MenuId),
    #[cfg(target_os = "macos")]
    MacMenu(muda::MenuId),
    #[cfg(target_os = "macos")]
    MenuChecked(WindowAddress, crate::menu::MenuSelection, bool),
    #[cfg(target_os = "macos")]
    NewWindow,
    #[cfg(target_os = "linux")]
    WaylandDropComplete(crate::drop_wayland::WaylandDropComplete),
    OpenAuxiliary(context::Lease, url::Url),
    FocusWindow(AppWindowId),
    CloseAuxiliary(AppWindowId),
    OpenWindow(WindowOptions, OpenWindowReply),
    LabeledWindow(
        AppWindowId,
        labeled::Command,
        oxreact_types::native::NativeReply,
    ),
    WindowState(WindowAddress, bool, oxreact_types::native::ShellReply),
    FirstPresent(WindowAddress),
    CreateSurface(
        WindowAddress,
        BackendKind,
        mpsc::Sender<Result<WindowSurface, String>>,
    ),
    Update(WindowAddress, WindowUpdate),
    Failed(WindowAddress, HostError, Option<String>),
    GraphicsFailed(WindowAddress, GraphicsError),
    DeviceLost(String),
    RenderStopped(WindowAddress),
    RequestClose(WindowAddress),
    RequestQuit(WindowAddress),
    Control(Call),
}

#[derive(Clone)]
struct WindowProxy {
    document: crate::document::WindowDocument,
    updater: Option<Arc<crate::updater::UpdaterService>>,
    events: EventLoopProxy<Event>,
    address: WindowAddress,
}

impl WindowProxy {
    fn opener(&self, label: String) -> WindowOpener {
        let events = self.events.clone();
        let initial = self.document.context.initial_activation();
        let ready_proxy = events.clone();
        let state_events = self.events.clone();
        let state_address = self.address;
        let notifications = self.events.clone();
        WindowOpener {
            shortcuts: self.document.context.shortcut_client(),
            tray: self.document.context.tray_client(),
            notification: Box::new(move |request, reply| {
                if let Err(winit::event_loop::EventLoopClosed(Event::Notification(_, reply))) =
                    notifications.send_event(Event::Notification(request, reply))
                {
                    reply(Err(oxreact_types::native::ShellError::Unsupported));
                }
            }),
            window_state: Box::new(move |save, reply| {
                if let Err(winit::event_loop::EventLoopClosed(Event::WindowState(_, _, reply))) =
                    state_events.send_event(Event::WindowState(state_address, save, reply))
                {
                    reply(Err(oxreact_types::native::ShellError::Unsupported));
                }
            }),
            modules_ready: initial.as_ref().map(|_| {
                Arc::new(move || {
                    let _ = ready_proxy.send_event(Event::ModulesReady);
                }) as Arc<dyn Fn() + Send + Sync>
            }),
            initial,
            thread: thread::current().id(),
            label,
            open: Box::new(move |options, reply| {
                if let Err(winit::event_loop::EventLoopClosed(Event::OpenWindow(_, reply))) =
                    events.send_event(Event::OpenWindow(options, reply))
                {
                    reply(Err("the app event loop has closed".into()));
                }
            }),
        }
    }

    fn window_sink(&self) -> WindowSink {
        let proxy = self.clone();
        Arc::new(move |op| proxy.send(WindowUpdate::WindowOp(op)))
    }

    fn send(&self, update: WindowUpdate) -> bool {
        self.events
            .send_event(Event::Update(self.address, update))
            .is_ok()
    }
}

enum WindowUpdate {
    Accessibility(oxreact_types::a11y::A11yRequest),
    RequestRedraw(Instant),
    #[cfg(windows)]
    WakeRenderAt(Instant),
    Presented,
    ImeArea(Option<CursorArea>),
    Fullscreen {
        id: u32,
        enter: bool,
    },
    WindowOp(WindowOp),
    #[cfg(target_os = "linux")]
    DrawnMenuSelection(String, Vec<usize>),
    /// A shortcut the page let through.
    Shortcut(WindowAction),
}

#[derive(Debug)]
enum Command {
    CrashForTest,
    DebuggerPaused(bool),
    Viewport(Option<Viewport>),
    Redraw {
        at: Instant,
        refresh: Duration,
    },
    #[cfg(windows)]
    WakeRender,
    Occluded,
    WindowVisibility(WindowVisibilityUpdate),
    Demand,
    Input {
        task: InputTask,
        mouse: Option<PhysicalPosition<f64>>,
        snapshot: Option<Arc<HitSnapshot>>,
        reply: Option<mpsc::Sender<Reply>>,
        /// For keys that match a menu accelerator: the page's decision.
        decision: Option<mpsc::Sender<Result<InputResult, DocumentError>>>,
    },
    WaitIdle {
        frames: u32,
        reply: mpsc::Sender<Reply>,
    },
    NextPresented(PresentationProbe),
    Screenshot(Capture),
    MemorySample(mpsc::Sender<Reply>),
    ReadCanvas(crate::canvas::ReadCanvas),
    Committed,
    Stop,
}

#[derive(Default)]
struct ViewportState {
    active: Option<Viewport>,
    epoch: u64,
}

impl ViewportState {
    fn update(&mut self, size: PhysicalSize<u32>, scale: f64) -> Option<Command> {
        if size.width == 0 || size.height == 0 || !scale.is_finite() || scale <= 0.0 {
            return self.active.take().map(|_| Command::Viewport(None));
        }
        let device = [size.width, size.height];
        if self
            .active
            .is_some_and(|previous| previous.device == device && previous.scale == scale)
        {
            return None;
        }
        self.epoch += 1;
        let viewport = Viewport {
            css: Size {
                width: (f64::from(size.width) / scale) as f32,
                height: (f64::from(size.height) / scale) as f32,
            },
            device,
            scale,
            epoch: self.epoch,
        };
        self.active = Some(viewport);
        Some(Command::Viewport(Some(viewport)))
    }
}

type ControlRenderers = Arc<Mutex<HashMap<AppWindowId, mpsc::Sender<Command>>>>;

/// Events that come from the person at the keyboard, pointer or touch surface,
/// as opposed to the window system's own bookkeeping (redraws, resizes).
fn is_user_input(event: &WindowEvent) -> bool {
    matches!(
        event,
        WindowEvent::KeyboardInput { .. }
            | WindowEvent::ModifiersChanged(_)
            | WindowEvent::Ime(_)
            | WindowEvent::CursorMoved { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::PinchGesture { .. }
            | WindowEvent::PanGesture { .. }
            | WindowEvent::Touch(_)
            | WindowEvent::HoveredFile(_)
            | WindowEvent::DroppedFile(_)
    )
}

struct App {
    #[cfg(target_os = "linux")]
    shortcuts: Option<Arc<crate::shell::shortcuts::Service>>,
    #[cfg(any(target_os = "macos", windows))]
    tray_items: crate::shell::tray::Items,
    #[cfg(any(target_os = "macos", windows))]
    shortcuts: Option<crate::shell::shortcuts::Controller>,
    tray: Option<Arc<crate::shell::tray::Service>>,
    notifications: Option<crate::shell::notifications::Service>,
    desktop: activation::DesktopLaunches,
    relaunch: bool,
    origins: oxreact_js::AppOrigins,
    #[cfg(target_os = "macos")]
    menu: macos_menu::AppMenu,
    #[cfg(target_os = "linux")]
    wayland_drops: Option<crate::drop_wayland::WaylandDrops>,
    #[cfg(target_os = "linux")]
    linux_error_dialog: Option<crate::error_dialog::LinuxCpuDialog>,
    show_error_dialog: bool,
    dialog_shown: bool,
    memory: crate::memory::Trimmer,
    request: WindowRequest,
    /// The recording; the primary window takes it, later windows only note it.
    recorder: Option<Arc<oxreact_journal::TapRecorder>>,
    recorder_claimed: bool,
    inspector: Option<crate::inspector::Inspector>,
    pack: Arc<Pack>,
    icon: Option<winit::window::Icon>,
    settings: WindowSettings,
    window_state_store: Option<window_state::Store>,
    entry: url::Url,
    native: Option<NativeRuntime>,
    updater: Option<Arc<crate::updater::UpdaterService>>,
    windows: WindowRegistry<WindowState>,
    retiring: HashMap<WindowAddress, WindowState>,
    opening: HashMap<WindowAddress, OpenReply>,
    control_renderers: ControlRenderers,
    graphics: Arc<WindowGraphics>,
    proxy: EventLoopProxy<Event>,
    clipboard: MemoryClipboard,
    file_dialogs: FileDialogQueue,
    server: Option<Server>,
    error: Option<HostError>,
    graphics_error: Option<GraphicsError>,
}

impl App {
    /// The first window records; a later one is only noted in the file.
    fn recorder_for_window(&mut self) -> Option<Arc<dyn oxreact_journal::JournalTap>> {
        let recorder = Arc::clone(self.recorder.as_ref()?);
        if std::mem::replace(&mut self.recorder_claimed, true) {
            oxreact_journal::JournalTap::note(
                &*recorder,
                oxreact_journal::tap_flags::OTHER_WINDOWS,
            );
            return None;
        }
        Some(recorder)
    }

    fn deliver_activations(&mut self) {
        self.desktop.deliver(
            &self.windows,
            self.native
                .as_ref()
                .map(|runtime| runtime.dispatcher.as_ref()),
        );
    }

    fn save_all_window_states(&mut self) {
        let addresses: Vec<_> = self
            .windows
            .ordered()
            .into_iter()
            .map(|(address, _)| *address)
            .collect();
        for address in addresses {
            if let Some(window) = self.windows.get_mut(address) {
                window.save_state_now();
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn install_menu(&mut self, owner: Option<WindowAddress>) {
        let empty = self.windows.is_empty();
        let window = owner.and_then(|owner| {
            self.windows
                .get_mut(owner)
                .map(|window| (owner, &window.menu))
        });
        if let Err(error) = self.menu.install(&self.settings.app_id, window, empty) {
            eprintln!("oxreact-runtime: could not install the app menu: {error}");
        }
    }

    #[cfg(target_os = "macos")]
    fn menu_action(&mut self, events: &ActiveEventLoop, action: macos_menu::Action) {
        use macos_menu::Action;
        use winit::platform::macos::ActiveEventLoopExtMacOS;
        match action {
            Action::Select(owner, selection) => {
                if let Some(window) = self.windows.get_mut(owner) {
                    window.select_menu_item(selection);
                }
            }
            Action::Hide => events.hide_application(),
            Action::HideOthers => events.hide_other_applications(),
            Action::New => {
                if let Err(error) =
                    self.start(events, WindowOptions::default(), self.entry.clone(), None)
                {
                    eprintln!("oxreact-runtime: New Window: {error}");
                }
            }
            Action::Quit => {
                if self.windows.allows_quit(WindowState::allows_close) {
                    events.exit();
                }
            }
        }
    }

    fn start(
        &mut self,
        events: &ActiveEventLoop,
        options: WindowOptions,
        location: url::Url,
        reserved: Option<context::Lease>,
    ) -> Result<WindowAddress, HostError> {
        let primary = self.windows.primary().is_none();
        let in_use = |label: &str| self.windows.any(|window| window.label() == label);
        let label = match options.label.as_deref() {
            Some("") => return Err(failure("WindowError", "a window label cannot be empty")),
            Some(label) if in_use(label) => {
                return Err(failure(
                    "WindowError",
                    format!("window label {label:?} is already in use"),
                ));
            }
            Some(label) => label.to_owned(),
            None if primary => "main".into(),
            None => (reserved.as_ref().map_or_else(
                || self.windows.ids.last() + 1,
                |lease| lease.handle.id.0.get(),
            )..)
                .map(|id| format!("window-{id}"))
                .find(|label| !in_use(label))
                .expect("window labels exhausted"),
        };
        let persistent = primary || options.label.is_some();
        let saved = if persistent {
            self.window_state_store.as_ref().and_then(|store| {
                store.load(&label).unwrap_or_else(|error| {
                    eprintln!(
                        "oxreact-runtime: could not read window state for {label:?}: {error}"
                    );
                    None
                })
            })
        } else {
            None
        };
        let monitors: Vec<_> = events
            .available_monitors()
            .map(|monitor| window_state::Monitor::from_handle(&monitor))
            .collect();
        let primary_monitor = events
            .primary_monitor()
            .map(|monitor| window_state::Monitor::from_handle(&monitor));
        let placement = saved.as_ref().and_then(|saved| {
            window_state::place(
                saved,
                &monitors,
                primary_monitor.as_ref(),
                window_state::RestoreMask::ALL,
                None,
            )
        });
        let system = WindowSystem::of(events);
        let title = options
            .title
            .as_ref()
            .unwrap_or(&self.settings.title)
            .clone();
        // Explicit dimensions win over the saved size; saved position and
        // state still apply.
        let explicit_size = options.width.is_some() || options.height.is_some();
        let initial_size = if !explicit_size {
            placement.and_then(|placement| placement.size)
        } else {
            None
        };
        let mut attrs = Window::default_attributes()
            .with_title(&title)
            .with_resizable(options.resizable.unwrap_or(self.settings.resizable))
            .with_visible(false);
        attrs = if let Some([width, height]) = initial_size {
            attrs.with_inner_size(PhysicalSize::new(width, height))
        } else {
            attrs.with_inner_size(self.settings.size_for(&options)?)
        };
        // Wayland leaves placement to the compositor.
        let can_place = cfg!(not(target_os = "linux")) || system.self_paced;
        if let Some([x, y]) = placement
            .and_then(|placement| placement.position)
            .filter(|_| can_place)
        {
            attrs = attrs.with_position(PhysicalPosition::new(x, y));
        }
        let attrs = crate::icon::apply_window_icon(
            system.app_id(attrs, &self.settings.app_id),
            self.icon.as_ref(),
        );
        let window_start = oxreact_gpu::StartupSpan::new("create-window");
        let window = Arc::new(
            events
                .create_window(attrs)
                .map_err(|error| failure("WindowError", error))?,
        );
        drop(window_start);
        let lease = reserved.unwrap_or_else(|| {
            let events = self.proxy.clone();
            context::Lease::new(
                self.windows.ids.reserve(),
                Arc::new(move |event| events.send_event(event).is_ok()),
                None,
                false,
            )
        });
        let mut context = context::Context::new(
            self.windows.ids.clone(),
            &lease,
            self.entry.clone(),
            self.pack.clone(),
            label.clone(),
        );
        context.window_state = self.settings.window_state;
        if let Some(service) = &self.notifications {
            context.notifications = Some(service.desktop.clone());
        }
        #[cfg(target_os = "linux")]
        {
            context.shortcuts = self.shortcuts.as_ref().map(Arc::downgrade);
        }
        context.tray = self.tray.as_ref().map(Arc::downgrade);
        #[cfg(any(target_os = "macos", windows))]
        {
            context.shortcuts = self
                .shortcuts
                .as_ref()
                .map(|ctrl| Arc::downgrade(&ctrl.service));
        }
        context.initial_activation = self.desktop.launches.as_ref().map(|l| l.initial());
        let context = Arc::new(context);
        let tap = self.recorder_for_window();
        let address = self
            .windows
            .insert_reserved(window.id(), lease.handle.id, |address| {
                let proxy = WindowProxy {
                    document: crate::document::WindowDocument {
                        context,
                        location,
                        origins: self.origins.clone(),
                    },
                    updater: self.updater.clone(),
                    events: self.proxy.clone(),
                    address,
                };
                let accessibility = accessibility::WindowAdapter::new(events, &window, {
                    let events = self.proxy.clone();
                    move |request| {
                        let _ = events.send_event(Event::Update(
                            address,
                            WindowUpdate::Accessibility(request),
                        ));
                    }
                });
                // AppKit needs a mapped window to obtain its first Metal drawable.
                // Other backends reveal the window after the first presentation.
                if !system.presents_while_hidden {
                    window.set_visible(true);
                }
                if let Some(placement) = placement {
                    if placement.fullscreen {
                        window.set_fullscreen(Some(Fullscreen::Borderless(None)));
                    } else if placement.maximized {
                        window.set_maximized(true);
                    }
                }
                let mut window_state = window_state::Tracker::new(
                    self.window_state_store.clone(),
                    label.clone(),
                    persistent,
                    can_place,
                    saved,
                );
                window_state.observe(&window, Instant::now(), false);
                let stores = ControlStores {
                    clipboard: self.clipboard.clone(),
                    file_dialogs: self.file_dialogs.clone(),
                    fullscreen: RecordedFullscreen::default(),
                };
                let native = self
                    .native
                    .as_ref()
                    .map(|root| {
                        let dialogs = if self.request.test_control.is_some() {
                            ModuleDialogs::Queued(stores.file_dialogs.clone())
                        } else {
                            ModuleDialogs::System
                        };
                        root.bind_window(
                            address.id(),
                            proxy.window_sink(),
                            dialogs,
                            proxy.opener(label.clone()),
                            self.updater.clone(),
                        )
                    })
                    .transpose()?;
                let threads = Threads::start(
                    Arc::clone(&window),
                    Arc::clone(&self.pack),
                    Arc::clone(&self.graphics),
                    native.clone(),
                    &proxy,
                    self.request.test_control.as_ref().map(|_| stores.clone()),
                    system,
                    tap,
                    self.request.forced_layout,
                    self.inspector
                        .as_ref()
                        .map(|s| (s, primary, title.as_str())),
                    self.request.debug_overlays,
                    self.request.overlay_chord,
                )
                .inspect_err(|_| {
                    if let Some(native) = &native {
                        native.dispatcher.detach();
                    }
                })?;
                Ok(WindowState::new(
                    Arc::clone(&window),
                    accessibility,
                    title,
                    threads,
                    proxy,
                    native,
                    stores,
                    lease,
                    window_state,
                ))
            })?;
        // App actions must work while the first Metal drawable is occluded.
        #[cfg(target_os = "macos")]
        if self.menu.owner.is_none() {
            self.install_menu(Some(address));
        }
        #[cfg(target_os = "linux")]
        if let Some(drops) = &mut self.wayland_drops {
            drops.register_window(address, &window);
        }
        Ok(address)
    }

    fn open(&mut self, events: &ActiveEventLoop, options: WindowOptions, reply: OpenReply) {
        let result = app_location(&self.entry, options.url.as_deref(), &self.pack)
            .and_then(|location| self.start(events, options, location, None));
        match result {
            Ok(address) => {
                self.opening.insert(address, reply);
            }
            Err(error) => reply.finish(Err(error)),
        }
    }

    fn close(&mut self, address: WindowAddress) {
        #[cfg(target_os = "linux")]
        if let Some(drops) = &mut self.wayland_drops {
            drops.unregister_window(address);
        }
        if let Some(mut window) = self.windows.remove(address) {
            if let Some(shortcuts) = &mut self.shortcuts {
                shortcuts.retire(address.id());
            }
            #[cfg(target_os = "linux")]
            if let Some(tray) = &self.tray {
                tray.retire(address.id());
            }
            #[cfg(any(target_os = "macos", windows))]
            self.tray_items.retire(address.id());
            self.control_renderers.lock().unwrap().remove(&address.id());
            if let Some(reply) = self.opening.remove(&address) {
                reply.finish(Err(failure(
                    "WindowError",
                    "window closed before first present",
                )));
            }
            window.save_state_now();
            window.retire();
            self.retiring.insert(address, window);
            #[cfg(target_os = "macos")]
            if self.menu.owner == Some(address) || self.windows.is_empty() {
                let owner = self.windows.ordered().last().map(|(address, _)| *address);
                self.install_menu(owner);
            }
        }
    }

    fn request_close(&mut self, address: WindowAddress) -> bool {
        let allowed = self
            .windows
            .get_mut(address)
            .is_some_and(|window| window.allows_close());
        if allowed {
            self.close(address);
        }
        allowed
    }

    fn control(&mut self, events: &ActiveEventLoop, call: Call) {
        match call.request {
            Request::WindowList {} => {
                let windows: Vec<_> = self.windows.ordered().into_iter().map(|(address, window)| {
                    json!({"windowId": address.id().to_string(), "label": window.label(), "focused": window.focused, "ready": window.shown})
                }).collect();
                control::send(call.reply, Ok(json!({"windows":windows})));
                return;
            }
            Request::ClipboardRead {} => {
                control::send(call.reply, Ok(control::clipboard_read(&self.clipboard)));
                return;
            }
            Request::ClipboardWrite { items } => {
                control::send(
                    call.reply,
                    Ok(control::clipboard_write(items, &self.clipboard)),
                );
                return;
            }
            Request::FileDialogQueue { kind, path } => {
                control::send(
                    call.reply,
                    Ok(control::file_dialog_queue(kind, path, &self.file_dialogs)),
                );
                return;
            }
            Request::Quit {} => {
                control::send(call.reply, Ok(json!({"ok": true})));
                events.exit();
                return;
            }
            Request::OpenWindow { url } => {
                self.open(
                    events,
                    WindowOptions {
                        url: url.clone(),
                        ..Default::default()
                    },
                    OpenReply::Control(call.reply),
                );
                return;
            }
            _ => {}
        }
        let address = match self.windows.lookup(call.window_id) {
            Ok(address) => address,
            Err(error) => {
                control::send(call.reply, Err(failure("ControlError", error)));
                return;
            }
        };
        if matches!(call.request, Request::CloseWindow {}) {
            let closed = self.request_close(address);
            control::send(call.reply, Ok(json!({"closed": closed})));
        } else if let Some(window) = self.windows.get_mut(address) {
            if window.shown {
                window.control(call);
            } else {
                control::send(
                    call.reply,
                    Err(failure("ControlError", "window has not presented")),
                );
            }
        }
    }
}

fn start_control(
    path: &Path,
    proxy: EventLoopProxy<Event>,
    primary: AppWindowId,
    renderers: ControlRenderers,
) -> Result<Server, HostError> {
    Server::start(path, control::REQUEST_TIMEOUT, move |call| {
        if matches!(call.request, Request::NextPresented(_))
            && let Some(commands) = renderers
                .lock()
                .unwrap()
                .get(&call.window_id.unwrap_or(primary))
        {
            return commands
                .send(Command::NextPresented(PresentationProbe {
                    after: call.received_at,
                    reply: call.reply,
                }))
                .is_ok();
        }
        proxy.send_event(Event::Control(call)).is_ok()
    })
    .map_err(|error| failure("ControlError", error))
}

#[derive(Debug, PartialEq, Eq)]
enum WindowAction {
    Menu(MenuSelection),
    #[cfg(target_os = "macos")]
    Quit,
    #[cfg(target_os = "macos")]
    New,
    #[cfg(target_os = "macos")]
    HideOthers,
    #[cfg(target_os = "macos")]
    Hide,
    #[cfg(target_os = "macos")]
    Minimize,
}

#[cfg(target_os = "macos")]
fn macos_window_action(task: &InputTask) -> Option<WindowAction> {
    use oxreact_types::host::{KeyKind, Modifiers};
    let Input::Key {
        kind: KeyKind::Down,
        key,
        repeat: false,
        composing: false,
        ..
    } = &task.input
    else {
        return None;
    };
    let command = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    if task.modifiers
        == (Modifiers {
            alt: true,
            ..command
        })
        && (key.eq_ignore_ascii_case("h")
            || matches!(&task.input, Input::Key {code, ..} if code == "KeyH"))
    {
        return Some(WindowAction::HideOthers);
    }
    if task.modifiers != command {
        return None;
    }
    // AppKit key equivalents follow the character produced by the current
    // keyboard layout, independent of the physical key code.
    match key.as_str() {
        "q" | "Q" => Some(WindowAction::Quit),
        "n" | "N" => Some(WindowAction::New),
        "h" | "H" => Some(WindowAction::Hide),
        "m" | "M" => Some(WindowAction::Minimize),
        _ => None,
    }
}

impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        #[cfg(target_os = "linux")]
        if self.wayland_drops.is_none() {
            let proxy = self.proxy.clone();
            self.wayland_drops = crate::drop_wayland::WaylandDrops::attach(events, move |done| {
                let _ = proxy.send_event(Event::WaylandDropComplete(done));
            });
        }
        if self.windows.primary().is_none()
            && let Err(error) = self.start(
                events,
                WindowOptions {
                    label: self.settings.primary_label.clone(),
                    title: self.request.title.clone(),
                    width: self.request.width,
                    height: self.request.height,
                    ..Default::default()
                },
                self.entry.clone(),
                None,
            )
        {
            self.error = Some(error);
            events.exit();
        }
    }

    fn window_event(&mut self, events: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        #[cfg(target_os = "linux")]
        if let Some(dialog) = &mut self.linux_error_dialog
            && dialog.window_id() == id
        {
            dialog.window_event(events, event);
            return;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = events;
        if is_user_input(&event) {
            self.memory.input(Instant::now());
        } else {
            self.memory.activity();
        }
        if let Some(window) = self.windows.by_native_id(id) {
            #[cfg(target_os = "macos")]
            let focused = matches!(event, WindowEvent::Focused(true)).then(|| window.address());
            window.window_event(event);
            #[cfg(target_os = "macos")]
            if let Some(owner) = focused
                && self.menu.owner != Some(owner)
            {
                self.install_menu(Some(owner));
            }
        }
    }

    fn user_event(&mut self, events: &ActiveEventLoop, event: Event) {
        // A test-control command stands in for a person at the keyboard.
        if matches!(event, Event::Control(_)) {
            self.memory.input(Instant::now());
        } else {
            self.memory.activity();
        }
        match event {
            #[cfg(any(target_os = "macos", windows))]
            Event::DesktopShortcut(message) => {
                if let Some(controller) = &mut self.shortcuts {
                    let events = &self.proxy;
                    controller.handle(message, |window, event| {
                        let _ = events.send_event(Event::Shortcut(window, event));
                    });
                }
            }
            Event::DocumentAccessibility(id, output) => {
                if let Ok(address) = self.windows.lookup(Some(id))
                    && let Some(window) = self.windows.get_mut(address)
                {
                    window.accessibility_output(output);
                }
            }
            Event::Shortcut(owner, event) => {
                if let Ok(address) = self.windows.lookup(Some(owner))
                    && let Some(window) = self.windows.get_mut(address)
                {
                    window.shell_event(oxreact_types::native::ShellEvent::Shortcut(event));
                }
            }
            #[cfg(any(target_os = "macos", windows))]
            Event::DesktopTray(cmd) => {
                let proxy = self.proxy.clone();
                self.tray_items.command(
                    cmd,
                    &self.pack,
                    Arc::new(move |owner, action| {
                        let _ = proxy.send_event(Event::Tray(owner, action));
                    }),
                );
            }
            Event::Tray(owner, action) => {
                if let Ok(address) = self.windows.lookup(Some(owner))
                    && let Some(window) = self.windows.get_mut(address)
                {
                    window.tray_action(action);
                }
            }
            Event::Notification(request, reply) => {
                if let Some(service) = &mut self.notifications {
                    service.request(request, reply);
                } else {
                    reply(Err(oxreact_types::native::ShellError::Unsupported));
                }
            }
            Event::NotificationEvent(event) => {
                if let Some(native) = &self.native {
                    native
                        .dispatcher
                        .shell_event(&oxreact_types::native::ShellEvent::Notification(event));
                }
            }
            Event::WatchActivations(id, observer) => {
                self.desktop.watch(id, observer);
                self.deliver_activations();
            }
            Event::ModulesReady => {
                self.desktop.modules_ready = true;
                self.deliver_activations();
            }
            Event::DeliverActivations => self.deliver_activations(),
            Event::Update(address, WindowUpdate::WindowOp(WindowOp::Relaunch)) => {
                if self.windows.get_mut(address).is_some() {
                    self.save_all_window_states();
                    self.relaunch = true;
                    events.exit();
                }
            }
            #[cfg(windows)]
            Event::WinMenu(id) => {
                if self.tray_items.menu_event(&id) {
                    return;
                }
                let selected = self
                    .windows
                    .ordered()
                    .into_iter()
                    .find_map(|(owner, window)| {
                        Some((*owner, window.native_menu.as_ref()?.action(&id)?))
                    });
                if let Some((owner, item)) = selected
                    && let Some(window) = self.windows.get_mut(owner)
                {
                    window.select_menu_item(item);
                }
            }
            #[cfg(target_os = "macos")]
            Event::MenuChecked(owner, selection, checked) => {
                self.menu.set_checked(owner, &selection, checked)
            }
            #[cfg(target_os = "macos")]
            Event::MacMenu(id) => {
                if self.tray_items.menu_event(&id) {
                    return;
                }
                if let Some(action) = self.menu.action(&id) {
                    self.menu_action(events, action);
                }
            }
            #[cfg(target_os = "macos")]
            Event::NewWindow => self.menu_action(events, macos_menu::Action::New),
            #[cfg(target_os = "linux")]
            Event::WaylandDropComplete(done) => {
                if let Some(drops) = &mut self.wayland_drops {
                    drops.finish_drop(done.offer_id, !done.files.is_empty());
                }
                if let Some(window) = self.windows.get_mut(done.address) {
                    window.wayland_drop_complete(done.logical, done.files);
                }
            }
            Event::OpenAuxiliary(lease, location) => {
                if let Err(error) =
                    self.start(events, WindowOptions::default(), location, Some(lease))
                {
                    eprintln!("oxreact-runtime: opening auxiliary window: {error}");
                }
            }
            Event::FocusWindow(id) => {
                if let Ok(address) = self.windows.lookup(Some(id))
                    && let Some(window) = self.windows.get_mut(address)
                {
                    window.focus();
                }
            }
            Event::CloseAuxiliary(id) => {
                if let Ok(address) = self.windows.lookup(Some(id)) {
                    self.request_close(address);
                }
            }
            Event::LabeledWindow(source, command, reply) => {
                self.labeled_window(events, source, command, reply);
            }
            Event::WindowState(address, save, reply) => {
                let result = match self.windows.get_mut(address) {
                    Some(window) if save => window.save_state_request(),
                    Some(window) => {
                        window.restore_state_request(events, crate::window_state::RestoreMask::ALL)
                    }
                    None => Err(oxreact_types::native::ShellError::Unsupported),
                };
                reply(result);
            }
            Event::OpenWindow(options, reply) => {
                self.open(events, options, OpenReply::Native(reply))
            }
            Event::FirstPresent(address) => {
                self.graphics.mark_presented();
                let _window_map = oxreact_gpu::StartupSpan::new("show-window");
                let primary = self.windows.primary() == Some(address);
                let Some(window) = self.windows.get_mut(address) else {
                    return;
                };
                if self.request.test_control.is_some() {
                    self.control_renderers
                        .lock()
                        .unwrap()
                        .insert(address.id(), window.threads.commands.clone());
                }
                if primary && let Some(path) = &self.request.test_control {
                    match start_control(
                        path,
                        self.proxy.clone(),
                        address.id(),
                        self.control_renderers.clone(),
                    ) {
                        Ok(server) => self.server = Some(server),
                        Err(error) => {
                            self.error = Some(error);
                            events.exit();
                            return;
                        }
                    }
                }
                window.show();
                crate::crash_monitor::after_first_frame();
                if let Some(reply) = self.opening.remove(&address) {
                    reply.finish(Ok(address.id()));
                }
                if self.request.exit_after_first_frame {
                    events.exit();
                }
            }
            Event::CreateSurface(address, backend, reply) => {
                let result = if let Some(window) = self.windows.get_mut(address) {
                    self.graphics
                        .surface_for_backend(backend, Arc::clone(&window.window))
                        .map_err(|error| error.to_string())
                } else {
                    Err("window closed before surface creation".to_owned())
                };
                let _ = reply.send(result);
            }
            Event::Update(address, WindowUpdate::WindowOp(WindowOp::RequestClose)) => {
                self.request_close(address);
            }
            Event::Update(address, WindowUpdate::WindowOp(WindowOp::Close)) => self.close(address),
            Event::Update(address, update) => {
                if let Some(window) = self.windows.get_mut(address) {
                    #[cfg(target_os = "macos")]
                    let changed = matches!(update, WindowUpdate::WindowOp(WindowOp::SetMenu(_)));
                    window.update(events, update);
                    #[cfg(target_os = "macos")]
                    if changed && self.menu.owner == Some(address) {
                        self.install_menu(Some(address));
                    }
                }
            }
            Event::Control(call) => self.control(events, call),
            Event::RequestClose(address) => {
                self.request_close(address);
            }
            Event::RequestQuit(address) => {
                if self.windows.get_mut(address).is_some()
                    && self.windows.allows_quit(WindowState::allows_close)
                {
                    self.save_all_window_states();
                    events.exit();
                }
            }
            Event::Failed(address, error, report) => {
                if let Some(reply) = self.opening.remove(&address) {
                    reply.finish(Err(error));
                    self.close(address);
                } else if self.windows.get_mut(address).is_some() {
                    self.close(address);
                    if self.windows.is_empty() {
                        self.error = Some(error);
                        events.exit();
                    } else {
                        eprintln!("oxreact-runtime: window {}: {error}", address.id());
                    }
                }
                if !self.windows.is_empty() {
                    oxreact_native::crash::mark_recovered(report);
                }
            }
            Event::GraphicsFailed(address, error) => {
                if let Some(reply) = self.opening.remove(&address) {
                    reply.finish(Err(failure("GpuError", &error)));
                    self.close(address);
                } else if self.windows.get_mut(address).is_some() {
                    self.close(address);
                    if self.windows.is_empty() {
                        #[cfg(target_os = "linux")]
                        if self.show_error_dialog {
                            eprintln!("{}", error.diagnostic_report(&self.settings.title));
                            let content =
                                crate::error_dialog::ErrorDialogContent::from_graphics_error(
                                    &self.settings.title,
                                    &error,
                                );
                            if crate::error_dialog::try_external_linux_dialog(&content).is_some() {
                                self.dialog_shown = true;
                                self.graphics_error = Some(error);
                                events.exit();
                                return;
                            }
                            if let Some(dialog) =
                                crate::error_dialog::LinuxCpuDialog::open(events, content)
                            {
                                self.dialog_shown = true;
                                self.graphics_error = Some(error);
                                self.linux_error_dialog = Some(dialog);
                                return;
                            }
                        }
                        let _ = self.show_error_dialog;
                        self.graphics_error = Some(error);
                        events.exit();
                    } else {
                        eprintln!("oxreact-runtime: window {}: {error}", address.id());
                    }
                }
            }
            Event::DeviceLost(reason) => {
                self.error = Some(failure(
                    "GpuError",
                    format_args!("graphics device lost: {reason}"),
                ));
                events.exit();
            }
            Event::RenderStopped(address) => {
                self.close(address);
                if let Some(window) = self.retiring.remove(&address)
                    && let Err(error) = window.threads.stop()
                {
                    self.error = Some(error);
                    events.exit();
                }
                #[cfg(target_os = "linux")]
                let error_dialog_open = self.linux_error_dialog.is_some();
                #[cfg(not(target_os = "linux"))]
                let error_dialog_open = false;
                if self.windows.is_empty()
                    && self.retiring.is_empty()
                    && !error_dialog_open
                    && !cfg!(target_os = "macos")
                {
                    events.exit();
                }
            }
        }
    }

    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        #[cfg(target_os = "linux")]
        if let Some(drops) = &mut self.wayland_drops {
            for event in drops.dispatch_pending() {
                match event {
                    crate::drop_wayland::WaylandDropEvent::Hover { address, logical } => {
                        if let Some(window) = self.windows.get_mut(address) {
                            window.wayland_drop_hover(logical);
                        }
                    }
                    crate::drop_wayland::WaylandDropEvent::Leave { address } => {
                        if let Some(window) = self.windows.get_mut(address) {
                            window.wayland_drop_leave();
                        }
                    }
                }
            }
        }
        let now = Instant::now();
        let next = self.windows.before_wait(|window| window.before_wait(now));
        let next = [next, self.memory.poll(now)].into_iter().flatten().min();
        events.set_control_flow(next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn exiting(&mut self, _events: &ActiveEventLoop) {
        self.save_all_window_states();
        if let Some(recorder) = self.recorder.take()
            && let Err(error) = recorder.finish()
        {
            eprintln!("oxreact: the journal recording failed: {error}");
        }
        #[cfg(target_os = "linux")]
        {
            self.wayland_drops = None;
            self.linux_error_dialog = None;
        }
    }
}

/// What test control reads and changes in place of the desktop.
#[derive(Clone)]
struct ControlStores {
    clipboard: MemoryClipboard,
    file_dialogs: FileDialogQueue,
    fullscreen: RecordedFullscreen,
}

struct Threads {
    media: oxreact_types::engine::MediaState,
    commands: mpsc::Sender<Command>,
    hits: Arc<HitSnapshots>,
    tasks: mpsc::Sender<DocumentTask>,
    shutdown: DocumentShutdown,
    pending_canvas: Arc<PendingCanvasRequests>,
    document: DocumentThread,
    render: JoinHandle<()>,
    overlays: crate::overlay_control::OverlayControl,
}

/// What the window system does for the host, decided once per event loop.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WindowSystem {
    /// No compositor frame callbacks pace presentation (X11, macOS and
    /// Windows), so the frame clock paces redraws from observed presents.
    self_paced: bool,
    /// The window system places the IME candidate window at the cursor
    /// area the host reports (everywhere but X11).
    ime_cursor_area: bool,
    /// A hidden window can present, so the host maps the window only once
    /// its first frame is on screen and never shows an empty one. Not on
    /// macOS: wgpu's Metal backend acquires no drawable for a window that
    /// isn't visible, so the window maps before its first frame.
    presents_while_hidden: bool,
}

impl WindowSystem {
    #[cfg(target_os = "linux")]
    fn of(events: &ActiveEventLoop) -> Self {
        use winit::platform::x11::ActiveEventLoopExtX11;
        let x11 = events.is_x11();
        Self {
            self_paced: x11,
            ime_cursor_area: !x11,
            presents_while_hidden: true,
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn of(_events: &ActiveEventLoop) -> Self {
        Self {
            self_paced: true,
            ime_cursor_area: true,
            presents_while_hidden: !cfg!(target_os = "macos"),
        }
    }

    /// Sets the Wayland app ID, which compositors use to match the window
    /// to its desktop entry. Other window systems have no equivalent.
    #[cfg(target_os = "linux")]
    fn app_id(self, attrs: WindowAttributes, app_id: &str) -> WindowAttributes {
        use winit::platform::{wayland::WindowAttributesExtWayland, x11::WindowAttributesExtX11};
        // On Linux only X11 paces itself; the other window system is Wayland.
        let wayland = !self.self_paced;
        if wayland {
            WindowAttributesExtWayland::with_name(attrs, app_id, "")
        } else {
            WindowAttributesExtX11::with_name(attrs, app_id, app_id)
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn app_id(self, attrs: WindowAttributes, _app_id: &str) -> WindowAttributes {
        attrs
    }
}

impl Threads {
    #[allow(clippy::too_many_arguments)]
    fn start(
        window: Arc<Window>,
        pack: Arc<Pack>,
        graphics: Arc<WindowGraphics>,
        native: Option<NativeRuntime>,
        proxy: &WindowProxy,
        stores: Option<ControlStores>,
        system: WindowSystem,
        tap: Option<Arc<dyn oxreact_journal::JournalTap>>,
        forced_layout: bool,
        inspector: Option<(&crate::inspector::Inspector, bool, &str)>,
        debug_overlays: oxreact_types::render::DebugOverlays,
        overlay_chord: bool,
    ) -> Result<Self, HostError> {
        // macOS and winit's Windows backend hand out the window's native
        // handle only on the main thread. Eagerly try the primary backend's
        // surface here on the happy path; if it fails or a fallback backend
        // is needed, run_render requests a surface via Event::CreateSurface.
        let surface = if cfg!(any(target_os = "macos", windows)) {
            graphics
                .primary_backend()
                .and_then(|backend| graphics.surface_for_backend(backend, window.clone()).ok())
        } else {
            None
        };
        let overlay_state = Arc::new(oxreact_types::render::DebugOverlayState::new(
            debug_overlays,
        ));
        let (document, render, hits) = pipeline::connect_with(
            pipeline::StartupReplay::UntilFirstPresent,
            Arc::clone(&overlay_state),
        );
        let pending_canvas = document.pending_canvas();
        let shutdown = DocumentShutdown::default();
        let document_thread = Arc::new(Mutex::new(None));
        let (commands, requests) = mpsc::channel();
        let (tasks, document_tasks) = mpsc::channel();
        let inspector = inspector
            .map(|(service, primary, title)| {
                let pause = commands.clone();
                service.window(
                    primary,
                    title,
                    &proxy.document.location,
                    &tasks,
                    move |paused| {
                        let _ = pause.send(Command::DebuggerPaused(paused));
                    },
                )
            })
            .transpose()?;
        let media = desktop_media(window.theme());
        tasks
            .send(DocumentTask::Media(media))
            .map_err(|error| failure("ThreadError", error))?;
        let signal = commands.clone();
        let (wake, demand) = FrameWake::pair(move || {
            let _ = signal.send(Command::Demand);
        });

        let overlays = crate::overlay_control::OverlayControl::new(overlay_state, demand.clone())
            .with_chord(overlay_chord);
        let canvas = commands.clone();
        let document =
            document.with_canvas(move |request| canvas.send(Command::ReadCanvas(request)).is_ok());
        let test_control = stores.is_some();
        let (clipboard, file_dialogs, fullscreen) = match stores {
            Some(stores) => (
                ClipboardMode::Memory(stores.clipboard),
                FileDialogMode::Queued(stores.file_dialogs),
                FullscreenMode::Recorded(stores.fullscreen),
            ),
            None => {
                let proxy = proxy.clone();
                (
                    ClipboardMode::System,
                    FileDialogMode::System,
                    FullscreenMode::Window(Box::new(move |id, enter| {
                        proxy.send(WindowUpdate::Fullscreen { id, enter })
                    })),
                )
            }
        };
        let window_sink = proxy.window_sink();
        #[cfg(target_os = "linux")]
        let activate = {
            let proxy = proxy.clone();
            Box::new(move |generation, path| {
                proxy.send(WindowUpdate::DrawnMenuSelection(generation, path));
            })
        };
        let root_document = proxy.document.clone();
        let updater = proxy.updater.clone();
        let replies = commands.clone();
        let wake_tasks = tasks.clone();
        let document_shutdown = shutdown.clone();
        let document = spawn(Worker::Document, proxy, move |_| {
            run_packed(
                pack,
                (document_tasks, wake_tasks),
                document,
                HostRuntime {
                    #[cfg(target_os = "linux")]
                    menu_activate: Some(activate),
                    document: Some(root_document),
                    test_control,
                    clipboard,
                    file_dialogs,
                    fullscreen,
                    window: window_sink,
                    native,
                    updater,
                    tap,
                    forced_layout,
                    inspector,
                },
                DocumentControl {
                    frame_demand: demand,
                    shutdown: document_shutdown,
                },
                Instant::now,
                || {
                    let _ = replies.send(Command::Committed);
                },
            )
            .map_err(WorkerError::Host)
        })?;
        *document_thread.lock().unwrap() = Some(document);
        let channel = TickChannel::new(tasks.clone(), wake);
        let render_services = RenderServices {
            document: Arc::clone(&document_thread),
            shutdown: shutdown.clone(),
            tasks: tasks.clone(),
            pending_canvas: Arc::clone(&pending_canvas),
            pipeline: render,
            gpu: None,
            surface,
            initial_refresh: refresh_interval(&window),
        };
        let render = spawn(Worker::Render, proxy, move |proxy| {
            run_render(
                window,
                graphics,
                requests,
                channel,
                render_services,
                proxy,
                system,
            )
        });
        match render {
            Ok(render) => Ok(Self {
                media,
                commands,
                hits,
                tasks,
                shutdown,
                pending_canvas,
                document: document_thread,
                render,
                overlays,
            }),
            Err(error) => {
                request_document_stop(&shutdown, &tasks, &pending_canvas);
                let _ = join_document_thread(&document_thread);
                Err(error)
            }
        }
    }

    fn begin_stop(&self) {
        request_document_stop(&self.shutdown, &self.tasks, &self.pending_canvas);
        let _ = self.commands.send(Command::Stop);
    }

    fn stop(self) -> Result<(), HostError> {
        request_document_stop(&self.shutdown, &self.tasks, &self.pending_canvas);
        let document = join_document_thread(&self.document);
        let _ = self.commands.send(Command::Stop);
        let render = self.render.join();
        if render.is_err() {
            return Err(failure("ThreadError", "a runtime worker panicked"));
        }
        document
    }
}

struct RenderServices {
    document: DocumentThread,
    shutdown: DocumentShutdown,
    tasks: mpsc::Sender<DocumentTask>,
    pending_canvas: Arc<PendingCanvasRequests>,
    pipeline: RenderPipeline,
    gpu: Option<SharedWindowRenderer>,
    /// A surface made on the main thread, for window systems that need it
    /// made there. The render thread makes one otherwise.
    surface: Option<WindowSurface>,
    initial_refresh: Duration,
}

impl Drop for RenderServices {
    fn drop(&mut self) {
        request_document_stop(&self.shutdown, &self.tasks, &self.pending_canvas);
        if join_document_thread(&self.document).is_err() {
            eprintln!("oxreact-runtime: document thread failed while stopping render services");
        }
    }
}

enum Worker {
    Document,
    Render,
}

enum WorkerError {
    Host(HostError),
    Graphics(GraphicsError),
}

impl From<HostError> for WorkerError {
    fn from(error: HostError) -> Self {
        Self::Host(error)
    }
}

fn spawn(
    worker: Worker,
    proxy: &WindowProxy,
    work: impl FnOnce(&WindowProxy) -> Result<(), WorkerError> + Send + 'static,
) -> Result<JoinHandle<()>, HostError> {
    let proxy = proxy.clone();
    let name = match worker {
        Worker::Document => "oxreact-document",
        Worker::Render => "oxreact",
    };
    thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let mut report = None;
            let error =
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&proxy))) {
                    Ok(result) => result.err(),
                    Err(_) => {
                        report = oxreact_native::crash::take_panic_id();
                        Some(WorkerError::Host(failure(
                            "ThreadError",
                            format_args!("{name} panicked"),
                        )))
                    }
                };
            if let Some(error) = error {
                match error {
                    WorkerError::Host(error) => {
                        let _ =
                            proxy
                                .events
                                .send_event(Event::Failed(proxy.address, error, report));
                    }
                    WorkerError::Graphics(error) => {
                        let _ = proxy
                            .events
                            .send_event(Event::GraphicsFailed(proxy.address, error));
                    }
                }
            }
            if matches!(worker, Worker::Render) {
                let _ = proxy.events.send_event(Event::RenderStopped(proxy.address));
            }
        })
        .map_err(|error| failure("ThreadError", error))
}

fn refresh_interval(window: &Window) -> Duration {
    window
        .current_monitor()
        .and_then(|monitor| monitor.refresh_rate_millihertz())
        .filter(|&millihertz| millihertz != 0)
        .map_or(DEFAULT_REFRESH, |millihertz| {
            Duration::from_secs_f64(1000.0 / f64::from(millihertz))
        })
}

fn run_render(
    window: Arc<Window>,
    graphics: Arc<WindowGraphics>,
    requests: mpsc::Receiver<Command>,
    mut channel: TickChannel,
    mut services: RenderServices,
    proxy: &WindowProxy,
    system: WindowSystem,
) -> Result<(), WorkerError> {
    let mut clock = FrameClock::new(system.self_paced);
    // AppKit redraws arrive after our timer fires. Submission intervals
    // include that delay and feeding them back into the clock compounds it.
    #[cfg(target_os = "macos")]
    clock.use_nominal_pacing();
    let mut timeline = Timeline::new();
    clock.limit_refresh(timeline.cadence_limit()?);
    clock.refresh(services.initial_refresh);

    // The document can bootstrap as soon as it knows the viewport. Canvas
    // reads can queue on this thread until the device is ready to service them.
    let Some(first) = start_first_tick(&requests, &mut channel, &mut clock) else {
        return Ok(());
    };
    let mut initial_surface = services.surface.take();
    let mut create_surface = |backend: BackendKind| -> Result<WindowSurface, String> {
        if cfg!(any(target_os = "macos", windows)) {
            let (reply_tx, reply_rx) = mpsc::channel();
            proxy
                .events
                .send_event(Event::CreateSurface(proxy.address, backend, reply_tx))
                .map_err(|_| "the app event loop has closed".to_owned())?;
            reply_rx
                .recv()
                .map_err(|_| "window closed while creating graphics surface".to_owned())?
        } else {
            graphics
                .surface_for_backend(backend, Arc::clone(&window))
                .map_err(|error| error.to_string())
        }
    };
    let mut acquire_renderer = |pipeline: &RenderPipeline,
                                size: [u32; 2],
                                timeline: &mut Timeline|
     -> Result<SharedWindowRenderer, WorkerError> {
        loop {
            let events = proxy.events.clone();
            let mut renderer = graphics
                .startup_renderer(
                    initial_surface.take(),
                    &mut create_surface,
                    size,
                    move |reason| {
                        let _ = events.send_event(Event::DeviceLost(reason));
                    },
                )
                .map_err(WorkerError::Graphics)?;
            renderer.with_scene(|scene| timeline.set_adapter(scene.adapter_name()));
            match renderer.with_scene(|scene| pipeline.replay_startup_resources(scene)) {
                Ok(()) => return Ok(renderer),
                Err(error) => {
                    if !graphics.report_first_frame_failure(
                        renderer,
                        FailureStage::FirstFrame,
                        error.to_string(),
                    ) {
                        return Err(WorkerError::Host(error));
                    }
                }
            }
        }
    };
    let RenderServices { pipeline, gpu, .. } = &mut services;
    *gpu = Some(acquire_renderer(
        pipeline,
        first.viewport.device,
        &mut timeline,
    )?);
    let mut pending = Some(first);
    let mut last_tick = pending;
    let mut viewport = Some(first.viewport);
    let mut rendered = None;
    let mut rendered_animating = false;
    // Whether the surface already shows the scene last rendered.
    let mut on_screen = false;
    let mut presented = false;
    let mut retry_start = None;
    let mut document_redraw = false;
    let mut debugger_paused = false;
    let mut memory_visibility = WindowVisibilityUpdate::default();
    let mut wake_after_latch = false;
    let mut idle = None;
    let mut presentations: VecDeque<PresentedFrame> = VecDeque::new();
    let mut probes: Vec<PresentationProbe> = Vec::new();
    let mut capture: Option<Capture> = None;
    let mut last_ime_area = None;
    let mut idle_trim = crate::idle_trim::IdleTrim::new(Instant::now());
    #[cfg(windows)]
    let mut scheduled_deadline = None;
    loop {
        if idle_trim.due(Instant::now())
            && let Some(gpu) = gpu.as_mut()
        {
            gpu.with_scene(|scene| scene.trim(oxreact_gpu::Trim::All));
        }
        if capture.is_some() {
            // A paused document produces no frame ticks; the overlay mask may
            // have changed since the last one.
            pipeline.latch_debug(Instant::now());
        }
        if capture.as_mut().is_some_and(|capture| {
            capture.complete(
                current_viewport_frame(pipeline, viewport),
                gpu.as_mut().unwrap(),
            )
        }) {
            capture = None;
        }
        let wake = [
            retry_start.filter(|_| !debugger_paused),
            pending
                .filter(|_| presented && !debugger_paused)
                .map(|tick| tick.commit_deadline),
            capture.as_ref().map(|capture| capture.deadline),
            idle_trim.deadline(),
        ]
        .into_iter()
        .flatten()
        .min();
        let request = match wake {
            Some(at) => requests.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => requests
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        let mut request_frame = false;
        let committed = matches!(&request, Ok(Command::Committed));
        #[cfg(windows)]
        let deadline_wake = matches!(&request, Ok(Command::WakeRender));
        match request {
            Ok(Command::CrashForTest) => oxreact_native::crash::panic_for_test(),
            Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(Command::DebuggerPaused(paused)) => {
                debugger_paused = paused;
                if !paused && let Some(viewport) = viewport {
                    clock.reset();
                    let tick = clock.tick(Instant::now(), viewport);
                    pending = Some(tick);
                    last_tick = pending;
                    if !channel.offer(tick) {
                        break;
                    }
                    request_frame = true;
                }
            }
            Ok(Command::Viewport(next)) => {
                on_screen = false;
                retry_start = None;
                document_redraw = false;
                wake_after_latch = false;
                viewport = next;
                clock.reset();
                pending = next
                    .filter(|_| !debugger_paused)
                    .map(|viewport| clock.tick(Instant::now(), viewport));
                last_tick = pending;
                channel.discard_pending();
                if pending.is_some_and(|tick| !channel.offer(tick)) {
                    break;
                }
            }
            Ok(Command::WindowVisibility(update)) => {
                let before = memory_visibility.visibility;
                memory_visibility.receive(update);
                if memory_visibility.visibility != before
                    && let Some(level) =
                        idle_trim.visibility(Instant::now(), memory_visibility.visibility)
                    && let Some(gpu) = gpu.as_mut()
                {
                    gpu.with_scene(|scene| scene.trim(level));
                }
            }
            Ok(Command::Occluded) => {
                on_screen = false;
                retry_start = None;
                wake_after_latch = false;
                clock.reset();
                pending = None;
                channel.discard_pending();
            }
            Ok(Command::Redraw { at, refresh }) => {
                clock.refresh(refresh);
                if !debugger_paused
                    && let Some(viewport) = viewport
                    && pending.is_none()
                {
                    let tick = clock.tick(at, viewport);
                    pending = Some(tick);
                    last_tick = pending;
                    // A redraw can be needed just to present a late commit.
                    // Ticking the document for that redraw can perpetuate a
                    // missed deadline even when nothing changed in the DOM.
                    let tick_document = std::mem::take(&mut document_redraw)
                        || channel.wake.requested()
                        || current_viewport_frame(pipeline, Some(viewport)).is_none();
                    if tick_document && !channel.offer(tick) {
                        break;
                    }
                }
            }
            Ok(Command::Demand) => {
                // A blink arriving during a pending presentation can wake the
                // next redraw after latching without resetting an idle probe.
                request_frame = if pending.is_some() {
                    channel.wake.work_requested()
                } else {
                    channel.wake.requested()
                };
            }
            Ok(Command::Input {
                task,
                mouse,
                snapshot,
                reply,
                decision,
            }) => {
                if matches!(&task.input, Input::Wheel { .. }) {
                    timeline.wheel(task.time);
                }
                timeline.input(&task, channel.sent_sequence());
                let result =
                    pipeline.dispatch_input(channel.sender(), task, mouse, snapshot, decision);
                request_frame = result.is_ok();
                if let Some(reply) = reply {
                    control::send(reply, result.map(|()| json!({ "ok": true })));
                }
            }
            Ok(Command::WaitIdle { frames, reply }) => {
                if frames == 0
                    && let Some(frame) = pipeline.current()
                {
                    control::send(reply, Ok(json!({ "frameId": frame.id.0 })));
                } else {
                    idle = Some(IdleFrames::new(frames.max(1), reply));
                    request_frame = !channel.busy();
                }
            }
            Ok(Command::NextPresented(probe)) => {
                let now = Instant::now();
                if !probe.complete(presentations.iter(), now) {
                    probes.push(probe);
                    request_frame = !channel.busy();
                }
            }
            Ok(Command::MemorySample(reply)) => gpu
                .as_mut()
                .unwrap()
                .with_scene(|scene| control::memory_sample(scene, channel.sender(), reply)),
            Ok(Command::Screenshot(next)) => {
                request_frame = current_viewport_frame(pipeline, viewport).is_none();
                capture = Some(next);
            }
            Ok(Command::ReadCanvas(request)) => gpu
                .as_mut()
                .unwrap()
                .with_scene(|scene| pipeline.read_canvas(scene, request)),
            Ok(Command::Committed) => {
                if !channel.committed() {
                    break;
                }
                if !debugger_paused
                    && pending.is_none()
                    && let Some(tick) = last_tick
                    && !wake_window(proxy, &clock, tick)
                {
                    break;
                }
            }
            #[cfg(windows)]
            Ok(Command::WakeRender) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        request_frame |= pipeline.input.poll();
        if debugger_paused {
            continue;
        }
        if request_frame {
            wake_after_latch = pending.is_some();
            if !wake_after_latch && let Some(tick) = last_tick {
                document_redraw = true;
                if !wake_window(proxy, &clock, tick) {
                    break;
                }
            }
        }
        let Some(tick) = pending else { continue };
        let ready = if presented {
            // Latch as soon as the document has committed this tick's
            // frame. Waiting for the deadline (present time minus the last
            // encode time) left no room for present and the compositor:
            // most frames missed their vsync and showed one later, 30 Hz.
            Instant::now() >= tick.commit_deadline || (committed && channel.answered(tick))
        } else {
            committed || retry_start.is_some_and(|at| Instant::now() >= at)
        };
        if !ready {
            // Windows channel timeouts can overshoot a whole frame. Winit's
            // WaitUntil uses a high-resolution timer and can wake the renderer
            // at the deadline while its channel remains responsive to input.
            #[cfg(windows)]
            if presented && scheduled_deadline != Some(tick.commit_deadline) {
                if !proxy.send(WindowUpdate::WakeRenderAt(tick.commit_deadline)) {
                    break;
                }
                scheduled_deadline = Some(tick.commit_deadline);
            }
            continue;
        }
        let start = Instant::now();
        let mut trace = timeline.latch(tick);
        #[cfg(windows)]
        if let Some(sample) = &mut trace {
            sample.deadline_wake = deadline_wake;
        }
        // Canvas failures from the last drain and render reach the page's
        // console; the renderer already printed them to stderr.
        for warning in gpu
            .as_mut()
            .unwrap()
            .with_scene(oxreact_gpu::StaticRenderer::take_warnings)
        {
            let _ = channel.sender().send(DocumentTask::RenderWarning(warning));
        }
        let adopt_result = {
            let _startup = (!presented)
                .then(|| oxreact_gpu::StartupSpan::new("first-resource-drain-and-latch"));
            #[cfg(debug_assertions)]
            puffin::profile_scope!("latch and resolve properties");
            let _latch = oxreact_gpu::timing::span(oxreact_gpu::timing::Stage::Latch);
            gpu.as_mut()
                .unwrap()
                .with_scene(|scene| pipeline.adopt(scene, tick, presented))
        };
        let latched = match adopt_result {
            Ok(latched) => latched,
            Err(error) if !presented => {
                timeline.finish_frame(trace, false);
                let failed = gpu.take().unwrap();
                if graphics.report_first_frame_failure(
                    failed,
                    FailureStage::FirstFrame,
                    error.to_string(),
                ) {
                    *gpu = Some(acquire_renderer(
                        pipeline,
                        tick.viewport.device,
                        &mut timeline,
                    )?);
                    pending = Some(tick);
                    retry_start = Some(Instant::now());
                    rendered = None;
                    on_screen = false;
                    continue;
                }
                return Err(WorkerError::Host(error));
            }
            Err(error) => return Err(WorkerError::Host(error)),
        };
        let Some(latched) = latched else {
            timeline.finish_frame(trace, false);
            if presented {
                pending = None;
            }
            continue;
        };
        let frame = latched.frame;
        let publication = frame.publication;
        let frame_id = frame.id;
        let ime_area = if !system.ime_cursor_area {
            None
        } else {
            frame
                .frame
                .window_ime_area()
                .and_then(|rect| CursorArea::new(rect, frame.viewport.scale))
        };
        timeline.frame(&mut trace, frame);
        let animating = latched.animating;
        pending = None;
        retry_start = None;
        let mut encoded = false;
        let mut fallback_failure: Option<(FailureStage, String)> = None;
        if rendered != Some(frame.id) || latched.changed {
            // An rAF loop that changes nothing still commits each tick. Its
            // frame keeps the scene already encoded for the previous one.
            if !latched.shows_rendered(rendered, rendered_animating) {
                let _startup =
                    (!presented).then(|| oxreact_gpu::StartupSpan::new("first-render-encode"));
                #[cfg(debug_assertions)]
                puffin::profile_scope!("prepare and encode scene");
                let encode = oxreact_gpu::timing::span(oxreact_gpu::timing::Stage::Encode);
                let result = gpu.as_mut().unwrap().render(frame);
                drop(encode);
                match result {
                    Ok(()) => {
                        on_screen = false;
                        encoded = true;
                    }
                    Err(error) if !presented => {
                        fallback_failure = Some((FailureStage::FirstFrame, error.to_string()));
                    }
                    Err(error) => return Err(WorkerError::Host(failure("GpuError", error))),
                }
            }
            if fallback_failure.is_none() {
                rendered = Some(frame.id);
                rendered_animating = animating;
            }
        }
        let encode = start.elapsed();
        timeline.encoded(&mut trace, encoded);
        // Ticks alone do not count: an app's rAF loop keeps them coming while
        // nothing on screen changes.
        idle_trim.frame(Instant::now(), encoded);
        // A frame whose pixels are already on screen presents nothing, so an
        // idle rAF loop does not make the compositor redraw the window.
        // Test control still sees presentations while it waits for them.
        let skip =
            presented && on_screen && probes.is_empty() && idle.is_none() && capture.is_none();
        let submitted = if fallback_failure.is_some() {
            false
        } else if skip {
            true
        } else {
            let _startup =
                (!presented).then(|| oxreact_gpu::StartupSpan::new("first-surface-present"));
            #[cfg(debug_assertions)]
            puffin::profile_scope!("blit and present");
            let compositor_paced = clock.compositor_paced();
            let present = oxreact_gpu::timing::span(oxreact_gpu::timing::Stage::Present);
            let result = gpu.as_mut().unwrap().present(tick.viewport.device, || {
                // AppKit's implementation is a no-op, but winit calls it
                // synchronously on the main thread. The render thread must
                // be able to finish even after the window event loop exits.
                if compositor_paced && !cfg!(target_os = "macos") {
                    window.pre_present_notify();
                }
            });
            drop(present);
            match result {
                Ok(submitted) => submitted,
                Err(error) if !presented => {
                    fallback_failure = Some((FailureStage::FirstFrame, error.to_string()));
                    false
                }
                Err(error) => return Err(WorkerError::Host(failure("GpuError", error))),
            }
        };
        if let Some((stage, reason)) = fallback_failure {
            timeline.finish_frame(trace, false);
            let failed = gpu.take().unwrap();
            if graphics.report_first_frame_failure(failed, stage, reason.clone()) {
                *gpu = Some(acquire_renderer(
                    pipeline,
                    tick.viewport.device,
                    &mut timeline,
                )?);
                pending = Some(tick);
                retry_start = Some(Instant::now());
                rendered = None;
                on_screen = false;
                continue;
            }
            return Err(WorkerError::Host(failure("GpuError", reason)));
        }
        timeline.finish_frame(trace, submitted && !skip);
        if !submitted {
            clock.reset();
            let retry = Instant::now() + DEFAULT_REFRESH;
            if !presented {
                pending = Some(tick);
                retry_start = Some(retry);
                continue;
            }
            if !proxy.send(WindowUpdate::RequestRedraw(retry)) {
                break;
            }
            continue;
        }
        let presented_at = Instant::now();
        if skip {
            clock.skipped_present();
        } else {
            clock.presented(presented_at, encode);
            on_screen = true;
        }
        if !skip
            && let Some(publication) = publication
            && presentations
                .back()
                .is_none_or(|previous| previous.frame.frame != frame_id)
        {
            while presentations.front().is_some_and(|frame| {
                presented_at.saturating_duration_since(frame.presented_at)
                    > control::REQUEST_TIMEOUT
            }) {
                presentations.pop_front();
            }
            presentations.push_back(PresentedFrame {
                frame: WindowFrameId {
                    window: proxy.address.id(),
                    frame: frame_id,
                },
                committed_at: publication.committed,
                presented_at,
            });
        }
        let presentation =
            pipeline.mark_presented(tick.sequence, presented_at, channel.sender())?;
        if last_ime_area != ime_area {
            last_ime_area = ime_area;
            if !proxy.send(WindowUpdate::ImeArea(ime_area)) {
                break;
            }
        }
        probes.retain(|probe| !probe.complete(presentations.back(), presented_at));
        let mut request_frame = std::mem::take(&mut wake_after_latch)
            || presentation.scrolled
            || presentation.boundary_updated
            || animating
            || (!channel.busy() && !probes.is_empty());
        if let Some(wait) = &mut idle {
            let quiet =
                !request_frame && !pipeline.input.pending() && !channel.wake.work_requested();
            // Reusing a scene while an idle-probe tick is in flight does not
            // interrupt a run of quiet commits.
            if wait.presented(presentation.published_hits && !channel.busy(), quiet) {
                let wait = idle.take().unwrap();
                let outcome = if wait.remaining == 0 {
                    Ok(json!({ "frameId": rendered.unwrap().0 }))
                } else {
                    Err(failure("ControlError", "timed out waiting for idle frames"))
                };
                control::send(wait.reply, outcome);
            } else {
                request_frame |= !channel.busy();
            }
        }
        if !presented {
            presented = true;
            graphics.mark_presented();
            pipeline.clear_startup_resources();
            if proxy
                .events
                .send_event(Event::FirstPresent(proxy.address))
                .is_err()
            {
                break;
            }
        } else if presentation.published_hits && !proxy.send(WindowUpdate::Presented) {
            break;
        }
        if request_frame || channel.wake.requested() {
            document_redraw = true;
            if !wake_window(proxy, &clock, tick) {
                break;
            }
        }
    }
    timeline.write().map_err(WorkerError::Host)
}

fn start_first_tick(
    requests: &mpsc::Receiver<Command>,
    channel: &mut TickChannel,
    clock: &mut FrameClock,
) -> Option<FrameTick> {
    while let Ok(request) = requests.recv() {
        match request {
            Command::Viewport(Some(viewport)) => {
                let _startup = oxreact_gpu::StartupSpan::new("initial-frame-tick");
                let tick = clock.tick(Instant::now(), viewport);
                return channel.offer(tick).then_some(tick);
            }
            Command::Redraw { refresh, .. } => clock.refresh(refresh),
            Command::Stop => return None,
            // Input and test control open after the first presentation.
            _ => {}
        }
    }
    None
}

fn current_viewport_frame(
    pipeline: &RenderPipeline,
    viewport: Option<Viewport>,
) -> Option<&oxreact_paint::CommittedFrame> {
    pipeline
        .current()
        .filter(|frame| Some(frame.viewport) == viewport)
}

#[derive(Debug)]
struct Capture {
    path: Option<PathBuf>,
    reply: mpsc::Sender<Reply>,
    deadline: Instant,
}

impl Capture {
    fn complete(
        &mut self,
        frame: Option<&oxreact_paint::CommittedFrame>,
        gpu: &mut SharedWindowRenderer,
    ) -> bool {
        let reply = if let Some(frame) = frame {
            match gpu.with_scene(|scene| scene.render_rgba(frame)) {
                Ok(rgba) => Reply::Screenshot {
                    size: frame.viewport.device,
                    rgba,
                    path: self.path.take(),
                },
                Err(error) => Reply::Json(Err(failure("GpuError", error))),
            }
        } else if Instant::now() >= self.deadline {
            Reply::Json(Err(failure(
                "ControlError",
                "timed out waiting for a frame at the current viewport",
            )))
        } else {
            return false;
        };
        let _ = self.reply.send(reply);
        true
    }
}

#[derive(Clone, Copy)]
struct PresentedFrame {
    frame: WindowFrameId,
    committed_at: Instant,
    presented_at: Instant,
}

#[derive(Debug)]
struct PresentationProbe {
    after: Instant,
    reply: mpsc::Sender<Reply>,
}

impl PresentationProbe {
    fn complete<'a>(
        &self,
        frames: impl IntoIterator<Item = &'a PresentedFrame>,
        now: Instant,
    ) -> bool {
        let result = if let Some(frame) = frames.into_iter().find(|f| f.committed_at > self.after) {
            Ok(control::presented(frame.frame, frame.presented_at))
        } else if now.saturating_duration_since(self.after) >= control::REQUEST_TIMEOUT {
            Err(failure(
                "ControlError",
                "timed out waiting for a new presentation",
            ))
        } else {
            return false;
        };
        let _ = self.reply.send(Reply::Json(result));
        true
    }
}

struct IdleFrames {
    frames: u32,
    remaining: u32,
    deadline: Instant,
    reply: mpsc::Sender<Reply>,
}

impl IdleFrames {
    fn new(frames: u32, reply: mpsc::Sender<Reply>) -> Self {
        Self {
            frames,
            remaining: frames,
            deadline: Instant::now() + control::REQUEST_TIMEOUT,
            reply,
        }
    }

    fn presented(&mut self, new_frame: bool, quiet: bool) -> bool {
        if !quiet {
            self.remaining = self.frames;
        } else if new_frame {
            self.remaining -= 1;
        }
        self.remaining == 0 || Instant::now() >= self.deadline
    }
}

fn wake_window(proxy: &WindowProxy, clock: &FrameClock, tick: FrameTick) -> bool {
    proxy.send(WindowUpdate::RequestRedraw(
        clock.next_redraw(tick, Instant::now()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxreact_types::render::FrameId;

    /// A second launch of a single-instance app hands its arguments to the
    /// primary and exits. It must not start a recording first: with the
    /// primary's `OXREACT_RECORD_JOURNAL` inherited, that would be the
    /// primary's file.
    #[test]
    fn a_forwarded_launch_starts_no_recording() {
        use crate::shell::{
            activation::Launch,
            instance::{Election, elect},
        };
        let pack = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/runtime-single-instance.oxpak");
        // The identity the pack's manifest gives the app.
        let identity = "app\0org.oxreact.SingleInstanceProbe";
        let launch = Launch {
            argv: Vec::new(),
            cwd: std::env::current_dir().unwrap(),
        };
        let Election::Primary(primary) = elect(identity, &launch).unwrap() else {
            panic!("another process holds this test's instance lock");
        };
        let server = primary.serve(|_| true).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let sentinel = directory.path().join("never-recorded.oxjtap");
        let result = run_window_detailed(
            WindowRequest {
                input: pack,
                width: None,
                height: None,
                title: None,
                gpu_adapter: GpuAdapter::Auto,
                exit_after_first_frame: false,
                test_control: None,
                record_journal: Some(sentinel.clone()),
                forced_layout: false,
                debug_overlays: Default::default(),
                overlay_chord: false,
                native: None,
            },
            Vec::new(),
            None,
            false,
            None,
        );
        drop(server);
        assert!(result.is_ok(), "{result:?}");
        assert!(
            !sentinel.exists(),
            "a launch that was forwarded to the primary created a recording"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn window_shortcut_queue_keeps_menu_hide_and_minimize_in_key_order() {
        let (send, received) = mpsc::channel();
        let decisions = crate::menu::KeyDecisions::start(move |action| send.send(action).is_ok());
        let mut menu = crate::menu::MenuState::default();
        menu.set(Some(oxreact_types::native::Menu {
            items: vec![oxreact_types::native::MenuItem::command("save", "Save")],
        }));
        let item = menu.command("save").unwrap();
        let command = decisions.watch(WindowAction::Menu(item.clone()));
        let hide = decisions.watch(WindowAction::Hide);
        let minimize = decisions.watch(WindowAction::Minimize);

        for (request, decision) in [(3, minimize), (2, hide), (1, command)] {
            decision
                .send(Ok(InputResult {
                    request,
                    default_prevented: false,
                }))
                .unwrap();
        }

        let timeout = Duration::from_secs(5);
        assert_eq!(received.recv_timeout(timeout), Ok(WindowAction::Menu(item)));
        assert_eq!(received.recv_timeout(timeout), Ok(WindowAction::Hide));
        assert_eq!(received.recv_timeout(timeout), Ok(WindowAction::Minimize));
    }

    #[test]
    fn window_manifest_supplies_app_identity_and_individually_overridable_defaults() {
        let legacy = WindowSettings::load(None).unwrap();
        assert_eq!(legacy.title, "oxreact-runtime");
        assert_eq!(legacy.size, LogicalSize::new(800, 600));
        assert!(legacy.resizable);

        let old_pack = WindowSettings::load(Some(json!({ "window": { "width": 960 } }))).unwrap();
        assert!(old_pack.resizable);

        let manifest = json!({
            "app_name": "workbench",
            "window": { "label": "notes", "title": "My Workbench", "width": 1200, "height": 700, "resizable": false },
        });
        let defaults = WindowSettings::load(Some(manifest)).unwrap();
        assert_eq!(defaults.app_id, "workbench");
        assert_eq!(defaults.title, "My Workbench");
        assert_eq!(defaults.primary_label.as_deref(), Some("notes"));
        assert_eq!(defaults.size, LogicalSize::new(1200, 700));
        assert!(!defaults.resizable);
        assert!(!defaults.window_state);

        let stateful = WindowSettings::load(Some(json!({
            "shell": {"windowState": true},
        })))
        .unwrap();
        assert!(stateful.window_state);

        let distributed = WindowSettings::load(Some(json!({
            "app_name": "workbench", "distribution": {"identifier": "org.example.Workbench"}
        })))
        .unwrap();
        assert_eq!(distributed.app_id, "org.example.Workbench");
        assert_eq!(distributed.title, "workbench");
        #[cfg(target_os = "linux")]
        {
            assert_eq!(distributed.app_name, "workbench");
            assert_eq!(
                distributed.desktop_entry.as_deref(),
                Some("org.example.Workbench")
            );
            assert_eq!(defaults.desktop_entry, None);
        }

        let options = WindowOptions {
            width: Some(500),
            ..Default::default()
        };
        assert_eq!(
            defaults.size_for(&options).unwrap(),
            LogicalSize::new(500, 700)
        );
        assert!(
            defaults
                .size_for(&WindowOptions {
                    height: Some(0),
                    ..options
                })
                .is_err()
        );
    }

    #[test]
    fn presentation_probe_ignores_older_commits_even_if_they_present_later() {
        let after = crate::process_start() + Duration::from_millis(20);
        let (reply, response) = mpsc::channel();
        let probe = PresentationProbe { after, reply };
        let old = PresentedFrame {
            frame: WindowFrameId {
                window: AppWindowId::PRIMARY,
                frame: FrameId(13),
            },
            committed_at: after - Duration::from_millis(1),
            presented_at: after + Duration::from_millis(2),
        };
        assert!(!probe.complete([&old], old.presented_at));
        assert!(response.try_recv().is_err());
        let next = PresentedFrame {
            frame: WindowFrameId {
                window: AppWindowId::PRIMARY,
                frame: FrameId(14),
            },
            committed_at: after + Duration::from_millis(1),
            presented_at: after + Duration::from_millis(5),
        };
        let later = PresentedFrame {
            frame: WindowFrameId {
                window: AppWindowId::PRIMARY,
                frame: FrameId(15),
            },
            committed_at: after + Duration::from_millis(6),
            presented_at: after + Duration::from_millis(9),
        };
        assert!(probe.complete([&old, &next, &later], later.presented_at));
        let Reply::Json(Ok(result)) = response.try_recv().unwrap() else {
            panic!("expected a successful presentation");
        };
        assert_eq!(result["frameId"], 14);
        assert_eq!(result["presentedAtMs"], 25.0);
    }

    #[test]
    fn viewport_changes_advance_the_epoch_for_pixel_size_and_dpr() {
        let mut view = ViewportState::default();
        let pixels = PhysicalSize::new(640, 480);
        assert!(matches!(
            view.update(pixels, 1.0),
            Some(Command::Viewport(Some(Viewport { epoch: 1, .. })))
        ));
        assert!(view.update(pixels, 1.0).is_none());
        let Some(Command::Viewport(Some(resized))) = view.update(pixels, 2.0) else {
            panic!("a new scale requires layout");
        };
        assert_eq!(
            resized.css,
            Size {
                width: 320.0,
                height: 240.0
            }
        );
        assert_eq!(resized.epoch, 2);
        assert!(matches!(
            view.update(PhysicalSize::new(0, 0), 2.0),
            Some(Command::Viewport(None))
        ));
        assert!(matches!(
            view.update(pixels, 2.0),
            Some(Command::Viewport(Some(Viewport { epoch: 3, .. })))
        ));
    }

    #[test]
    fn retina_scale_change_preserves_css_size_and_dedupes_following_resize() {
        let mut view = ViewportState::default();
        let Some(Command::Viewport(Some(one_x))) = view.update(PhysicalSize::new(800, 600), 1.0)
        else {
            panic!("initial 1x viewport");
        };
        assert_eq!(one_x.device, [800, 600]);
        assert_eq!(
            one_x.css,
            Size {
                width: 800.0,
                height: 600.0
            }
        );
        assert_eq!(one_x.scale, 1.0);

        // Moving onto a 2x Retina display fires ScaleFactorChanged with the
        // new physical size followed immediately by WindowEvent::Resized.
        let Some(Command::Viewport(Some(retina))) = view.update(PhysicalSize::new(1600, 1200), 2.0)
        else {
            panic!("2x scale change must update device pixels and scale");
        };
        assert_eq!(retina.device, [1600, 1200]);
        assert_eq!(
            retina.css,
            Size {
                width: 800.0,
                height: 600.0
            }
        );
        assert_eq!(retina.scale, 2.0);
        assert_eq!(retina.epoch, 2);
        assert!(view.update(PhysicalSize::new(1600, 1200), 2.0).is_none());
    }
}
