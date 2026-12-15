// SPDX-License-Identifier: MIT

//! A window’s document thread. Host messages and replies own their data.

mod a11y;
mod a11y_plane;
mod accessibility;
mod context;
#[cfg(test)]
mod context_tests;
mod frame_messages;
mod frame_viewport;
mod frames;
mod memory;
mod menu;
pub use menu::MenuDocument;
mod scheduling;
use context::{DocumentIsolate, RealmInit};
pub use frames::{ChildDocumentFactory, ChildDocumentServices};

use std::{
    collections::VecDeque,
    fmt,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};

use oxreact_types::{
    NodeId, Rect, ScrollOffset,
    engine::{
        DocumentEngine, FaceId, IntersectionEntry, MediaState, Query, QueryValue, ResizeDelivery,
        SelectMode,
    },
    host::{HostError, HostValue, InputTask, WindowVisibilityUpdate},
    pack::{DOCUMENT_HEADER_SIZE, DocumentHeader, ScriptKind},
    render::{FrameDemand, FrameFocus, FrameId, FramePainter, FrameRequest, FrameTick, Viewport},
};
use url::Url;
use v8::{Function, Global, Local, Object, PinScope, Value};

use crate::{
    DocumentShutdown,
    bindings::{get, set, with_bridge},
    context_slots::ContextKey,
    css, fonts,
    input::{self, QueuedInput},
    loader::{self, ScriptSources},
    native, network, observer, platform, scroll,
    task_loop::{MAX_IDLE_PERIOD_MS, TaskLoop, call},
    wasm, worker,
};

pub use crate::{
    css::{AnimationEvent, AnimationEventType},
    input::InputResult,
};

const MAX_TASKS: usize = 64;
const TASK_BUDGET: Duration = Duration::from_millis(4);

#[derive(Clone, Copy, Debug)]
pub struct InitialViewport {
    pub tick: FrameTick,
    pub media: MediaState,
}

impl InitialViewport {
    /// The host sends preferences before its first frame. Consume that prefix
    /// before constructing the realm, leaving later tasks on the queue.
    pub fn receive(tasks: &Receiver<DocumentTask>) -> Option<Self> {
        Self::receive_with_title(tasks).map(|(viewport, _)| viewport)
    }

    /// Window titles and media preferences can arrive in either order before
    /// the render thread issues its first tick.
    pub fn receive_with_title(tasks: &Receiver<DocumentTask>) -> Option<(Self, Option<String>)> {
        let mut media = MediaState::default();
        let mut title = None;
        loop {
            match tasks.recv().ok()? {
                DocumentTask::Media(next) => media = next,
                DocumentTask::WindowTitle(next) => title = Some(next),
                DocumentTask::Frame(tick) => return Some((Self { tick, media }, title)),
                _ => return None,
            }
        }
    }
}

impl From<FrameTick> for InitialViewport {
    fn from(tick: FrameTick) -> Self {
        Self {
            tick,
            media: MediaState::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DocumentOptions {
    pub url: String,
    pub initial_tick: FrameTick,
    pub time_origin: Instant,
    pub test_control: bool,
    pub frame_demand: FrameDemand,
}

#[derive(Debug)]
pub enum DocumentError {
    Closed,
    Setup(String),
    JavaScript(String),
    Engine(oxreact_types::engine::EngineError),
    Paint(oxreact_types::render::PaintError),
    TestControlDisabled,
}

impl fmt::Display for DocumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("document is closed"),
            Self::Setup(error) => write!(f, "document setup: {error}"),
            Self::JavaScript(error) => write!(f, "document JavaScript: {error}"),
            Self::Engine(error) => error.fmt(f),
            Self::Paint(error) => error.fmt(f),
            Self::TestControlDisabled => f.write_str("document test control is disabled"),
        }
    }
}

impl std::error::Error for DocumentError {}

/// Identifies one child document generation inside its window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildDocumentId(ContextKey);

#[derive(Debug)]
pub enum DocumentTask {
    Accessibility(oxreact_types::a11y::A11yRequest),
    Window(oxreact_types::host::WindowDelivery),
    Frame(FrameTick),
    Media(MediaState),
    ScrollSync {
        frame: FrameId,
        tick: u64,
        offsets: Box<[ScrollOffset]>,
    },
    AnimationEvent(AnimationEvent),
    ResourceLayoutChanged,
    NetworkReady,
    /// A child network, worker or native inbox has work.
    ChildReady(ChildDocumentId),
    /// A native module replied or emitted an event (coalesced).
    NativeReady,
    /// A worker posted a message, failed or closed (coalesced).
    WorkerReady,
    /// A debugger attached, disconnected or queued a command.
    InspectorReady,
    /// Fault injection from the host test-control endpoint.
    CrashForTest {
        worker: bool,
        accepted: std::sync::mpsc::Sender<bool>,
    },
    ImageResult {
        target: NodeId,
        generation: u32,
        size: Option<[u32; 2]>,
    },
    HostReply {
        request: u32,
        result: Result<HostValue, HostError>,
    },
    /// Streaming progress event emitted during an application update download.
    UpdaterEvent(oxreact_types::host::UpdaterEvent),
    /// The host left (or entered) fullscreen without a document request.
    FullscreenChanged {
        fullscreen: bool,
    },
    /// Native title for the synthetic accessibility window.
    WindowTitle(String),
    /// A renderer failure the page should see in its console, such as a
    /// canvas left blank because the GPU ran out of memory.
    RenderWarning(String),
    /// The window gained or lost focus, or was hidden (occluded, minimised)
    /// or shown.
    WindowState {
        focused: bool,
        visible: bool,
    },
    /// Native visibility for isolate memory management.
    WindowVisibility(WindowVisibilityUpdate),
    /// The user activated a menu command (`MenuItem::Command`'s id), by its
    /// item or its accelerator.
    Menu(String),
    WindowMenu(serde_json::Value),
    MenuEdit(oxreact_types::native::EditCommand),
    FontResult {
        face: FaceId,
        result: Result<(), String>,
    },
    Input {
        task: InputTask,
        coordinates: Option<Arc<dyn oxreact_types::render::InputCoordinates>>,
        reply: Option<Sender<Result<InputResult, DocumentError>>>,
    },
    HeapSample(Sender<serde_json::Value>),
    Eval {
        script: String,
        reply: Sender<Result<String, DocumentError>>,
    },
    AccessibilityDump(Sender<Result<serde_json::Value, DocumentError>>),
    QueryRect {
        selector: String,
        reply: Sender<Result<Option<Rect>, DocumentError>>,
    },
    Shutdown,
}

/// Heap observations do not wake the document or move its next deadline.
fn receive_work(
    receiver: &Receiver<DocumentTask>,
    wait: Option<Duration>,
    mut sample: impl FnMut() -> serde_json::Value,
) -> Result<DocumentTask, RecvTimeoutError> {
    let start = Instant::now();
    loop {
        let message = match wait {
            Some(wait) => receiver.recv_timeout(wait.saturating_sub(start.elapsed()))?,
            None => receiver
                .recv()
                .map_err(|_| RecvTimeoutError::Disconnected)?,
        };
        match message {
            DocumentTask::HeapSample(reply) => {
                let _ = reply.send(sample());
                if wait.is_some_and(|wait| start.elapsed() >= wait) {
                    return Err(RecvTimeoutError::Timeout);
                }
            }
            work => return Ok(work),
        }
    }
}

impl From<FrameTick> for DocumentTask {
    fn from(tick: FrameTick) -> Self {
        Self::Frame(tick)
    }
}

impl DocumentTask {
    fn reject_closed(self) {
        match self {
            Self::Input {
                reply: Some(reply), ..
            } => {
                let _ = reply.send(Err(DocumentError::Closed));
            }
            Self::Eval { reply, .. } => {
                let _ = reply.send(Err(DocumentError::Closed));
            }
            Self::AccessibilityDump(reply) => {
                let _ = reply.send(Err(DocumentError::Closed));
            }
            Self::QueryRect { reply, .. } => {
                let _ = reply.send(Err(DocumentError::Closed));
            }
            _ => {}
        }
    }
}

#[derive(Debug)]
pub struct FrameResult {
    pub frame: FrameId,
    pub resize: ResizeDelivery,
    pub intersections: Vec<IntersectionEntry>,
}

struct StartupScript {
    kind: ScriptKind,
    node: NodeId,
    source: Vec<u16>,
    base: String,
}

struct Realm {
    document_id: oxreact_types::DocumentId,
    key: ContextKey,
    context: Global<v8::Context>,
    navigation: Option<Global<Function>>,
    tasks: TaskLoop,
    flush: Global<Function>,
    finish: Global<Function>,
    resize: Global<Function>,
    sync_scroll: Global<Function>,
    dispatch_scroll: Global<Function>,
    media: Global<Function>,
    animation: Global<Function>,
    deliver_resize: Global<Function>,
    focus_fixup: Global<Function>,
    queue_intersections: Global<Function>,
    pending_records: Global<Function>,
    network: Global<Function>,
    load_script: Global<Function>,
    font_resource: Global<Function>,
    image_resource: Global<Function>,
    host_reply: Global<Function>,
    fullscreen_change: Global<Function>,
    focused_document: Global<Function>,
    window_state: Global<Function>,
    updater_event: Global<Function>,
    drain_indexed_db: Global<Function>,
    flush_local_storage: Global<Function>,
    network_queued: Arc<AtomicBool>,
    native: Option<Global<Function>>,
    native_queued: Arc<AtomicBool>,
    workers: Option<Global<Function>>,
    worker_queued: Arc<AtomicBool>,
    demand: FrameDemand,
    media_changed: bool,
    in_frame: bool,
    input: Global<Function>,
    viewport_changed: bool,
    document: Global<Object>,
    scripts: VecDeque<StartupScript>,
    pending: Option<Global<v8::Promise>>,
    started: bool,
    document_node: NodeId,
    origin: Instant,
    clock: Rc<dyn Fn() -> Instant>,
    test_control: bool,
}

pub struct DocumentRunner<'engine> {
    accessibility: a11y::Accessibility,
    menu: Option<menu::WindowMenu<'engine>>,
    window_viewport: InitialViewport,
    origins: crate::AppOrigins,
    blobs: crate::BlobRegistry,
    session: Arc<oxreact_types::host::WindowSession>,
    realm: Realm,
    children: Vec<Realm>,
    pointer_documents: std::collections::HashMap<i32, oxreact_types::DocumentId>,
    drop_document: Option<oxreact_types::DocumentId>,
    window_active: bool,
    window_visible: bool,
    memory_visibility: WindowVisibilityUpdate,
    next_caret_blink: Option<Instant>,
    next_turn: usize,
    wake_sender: Option<Sender<DocumentTask>>,
    shutdown: DocumentShutdown,
    // Realm handles drop before their isolate.
    isolate: DocumentIsolate<'engine>,
}

impl fmt::Debug for DocumentRunner<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DocumentRunner")
            .field("document_id", &self.realm.document_id)
            .field("started", &self.realm.started)
            .finish_non_exhaustive()
    }
}

impl<'engine> DocumentRunner<'engine> {
    /// Read the root ID when constructing the engine for this document.
    pub fn document_id(packed: &[u8]) -> Result<NodeId, DocumentError> {
        let (header, _) = packed
            .split_first_chunk::<DOCUMENT_HEADER_SIZE>()
            .ok_or_else(|| setup("truncated document.bin header"))?;
        Ok(DocumentHeader::decode(header)
            .map_err(setup)?
            .document_node_id)
    }

    /// Creates the isolate on the calling thread. The host initializes the V8
    /// platform once and supplies an engine that has replayed the packed batches.
    pub fn new(
        options: DocumentOptions,
        packed: &[u8],
        sources: ScriptSources,
        engine: Box<dyn DocumentEngine + 'engine>,
        painter: Box<dyn FramePainter + 'engine>,
        clock: impl Fn() -> Instant + 'static,
    ) -> Result<Self, DocumentError> {
        Self::new_with_media(
            options,
            packed,
            sources,
            engine,
            painter,
            clock,
            MediaState::default(),
        )
    }

    pub fn new_with_media(
        options: DocumentOptions,
        packed: &[u8],
        sources: ScriptSources,
        engine: Box<dyn DocumentEngine + 'engine>,
        painter: Box<dyn FramePainter + 'engine>,
        clock: impl Fn() -> Instant + 'static,
        initial_media: MediaState,
    ) -> Result<Self, DocumentError> {
        Self::new_with_frame_factory(
            options,
            packed,
            sources,
            engine,
            painter,
            clock,
            initial_media,
            None,
        )
    }

    /// Start a window with an optional factory for connected iframe owners.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_frame_factory(
        options: DocumentOptions,
        packed: &[u8],
        sources: ScriptSources,
        engine: Box<dyn DocumentEngine + 'engine>,
        painter: Box<dyn FramePainter + 'engine>,
        clock: impl Fn() -> Instant + 'static,
        initial_media: MediaState,
        factory: Option<Box<ChildDocumentFactory<'engine>>>,
    ) -> Result<Self, DocumentError> {
        let shutdown = sources.shutdown.clone();
        shutdown.check()?;
        let mut sources = sources;
        if let Some(window) = &sources.window_context {
            sources.session = window.session();
        }
        let session = sources.session.clone();
        let origins = sources.origins.clone();
        let blobs = sources.blobs.clone();
        let mut isolate = DocumentIsolate::new();
        let mut break_on_start = false;
        if let Some((target, wait)) = sources.inspector.take() {
            sources.add_script_error_observer(Arc::new(crate::inspector::ExceptionObserver));
            shutdown.watch_inspector(&target);
            isolate.inspect(target);
            break_on_start = wait;
        }
        let clock: Rc<dyn Fn() -> Instant> = Rc::new(clock);
        isolate.frames = factory.map(|factory| {
            Box::new(frames::FrameTree::new(
                factory,
                &sources,
                &options,
                clock.clone(),
            ))
        });
        let window_viewport = InitialViewport {
            tick: options.initial_tick,
            media: initial_media,
        };
        let mut realm = isolate.bootstrap(RealmInit {
            options,
            packed,
            sources,
            engine,
            painter,
            clock,
            initial_media,
        })?;
        shutdown.attach(isolate.handle())?;
        isolate.enter(&mut realm, |scope, realm| {
            if break_on_start
                && let Some(inspector) = crate::inspector::InspectorSession::current(scope)
            {
                inspector.wait_for_start(scope);
                shutdown.check()?;
            }
            let startup = realm.advance_startup(scope);
            if !shutdown.is_closed() {
                startup?;
                realm.request_frame_if_needed(scope);
            }
            Ok(())
        })?;
        Ok(Self {
            accessibility: Default::default(),
            menu: None,
            window_viewport,
            origins,
            blobs,
            session,
            children: Vec::new(),
            pointer_documents: Default::default(),
            drop_document: None,
            window_active: true,
            window_visible: true,
            memory_visibility: WindowVisibilityUpdate::default(),
            next_caret_blink: None,
            next_turn: 0,
            wake_sender: None,
            realm,
            shutdown,
            isolate,
        })
    }

    /// Wake the document queue when oxreact-net delivers a packet. The owner
    /// must send Shutdown even if its other document senders are dropped.
    pub fn set_network_wakeup(&mut self, sender: Sender<DocumentTask>) {
        self.with_realm(|scope, _| crate::windows::listen(scope, sender.clone()));
        self.wake_sender = Some(sender.clone());
        self.with_realm(|scope, realm| realm.set_wakers(scope, &sender, None));
        for child in &mut self.children {
            self.isolate.enter(child, |scope, realm| {
                realm.set_wakers(scope, &sender, Some(ChildDocumentId(realm.key)))
            });
        }
    }

    /// Receive frame ticks and test-control work on the document thread. A
    /// producer can close the channel, or send Shutdown for an explicit stop.
    pub fn run(
        mut self,
        receiver: Receiver<DocumentTask>,
        mut committed: impl FnMut(FrameResult),
    ) -> Result<(), DocumentError> {
        let mut messages = VecDeque::new();
        let result = self.run_queue(&receiver, &mut messages, &mut committed);
        self.shutdown.close();
        for realm in &mut self.children {
            self.isolate.enter(realm, |scope, _| {
                native::close(scope);
                worker::close_all(scope);
            });
        }
        self.with_realm(|scope, _| {
            native::close(scope);
            worker::close_all(scope);
        });
        messages
            .into_iter()
            .chain(receiver.try_iter())
            .for_each(DocumentTask::reject_closed);
        if matches!(result, Ok(()) | Err(DocumentError::Closed)) {
            self.finish_indexed_db();
        }
        match result {
            Err(DocumentError::Closed) => Ok(()),
            result => result,
        }
    }

    fn finish_indexed_db(&mut self) {
        let Some(deadline) = self.shutdown.deadline() else {
            return;
        };
        if Instant::now() >= deadline {
            return;
        }
        // Run only trusted storage drains. Explicit microtask policy keeps
        // the page's tasks, event handlers and promises suspended.
        let isolate = self.isolate.handle();
        isolate.cancel_terminate_execution();
        let (done, finished) = std::sync::mpsc::channel::<()>();
        let Ok(watchdog) = std::thread::Builder::new()
            .name("oxreact-idb-shutdown".into())
            .spawn(move || {
                if matches!(
                    finished.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                    Err(RecvTimeoutError::Timeout)
                ) {
                    isolate.terminate_execution();
                }
            })
        else {
            return;
        };
        for realm in std::iter::once(&mut self.realm).chain(&mut self.children) {
            self.isolate.enter(realm, |scope, realm| {
                let drain = Local::new(scope, &realm.drain_indexed_db);
                let _ = call(scope, drain, &[]);
                let flush = Local::new(scope, &realm.flush_local_storage);
                let _ = call(scope, flush, &[]);
            });
        }
        drop(done);
        let _ = watchdog.join();
    }

    fn run_queue(
        &mut self,
        receiver: &Receiver<DocumentTask>,
        messages: &mut VecDeque<DocumentTask>,
        committed: &mut impl FnMut(FrameResult),
    ) -> Result<(), DocumentError> {
        let mut idle_pumps = memory::IdlePumps::after(Instant::now());
        let mut last_sequence = None;
        let mut pending: Option<QueuedInput> = None;
        loop {
            self.shutdown.check()?;
            let app_wait = self.next_wakeup();
            let before_wait = Instant::now();
            let wait = app_wait
                .into_iter()
                .chain(idle_pumps.wait(before_wait))
                .min();
            let first = receive_work(receiver, wait, || self.isolate.heap_sample());
            match first {
                Ok(message) => {
                    messages.push_back(message);
                    messages.extend(receiver.try_iter().take(MAX_TASKS - 1));
                }
                // A sample may have arrived just as the deadline expired.
                // Deliver queued input and shutdown ahead of maintenance.
                Err(RecvTimeoutError::Timeout) => {
                    messages.extend(receiver.try_iter().take(MAX_TASKS))
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            if messages
                .iter()
                .any(|task| matches!(task, DocumentTask::Shutdown))
            {
                return Ok(());
            }
            self.shutdown.check()?;
            let tick = messages
                .iter()
                .filter_map(|message| match message {
                    DocumentTask::Frame(tick)
                        if last_sequence.is_none_or(|last| last < tick.sequence) =>
                    {
                        Some(*tick)
                    }
                    _ => None,
                })
                .max_by_key(|tick| tick.sequence);
            let media = messages.iter().rev().find_map(|message| match message {
                DocumentTask::Media(media) => Some(*media),
                _ => None,
            });
            if tick.is_some() || media.is_some() {
                self.update_viewport(tick, media)?;
            }
            let mut only_hints = true;
            let mut accessibility_action = false;
            while !messages.is_empty() {
                self.shutdown.check()?;
                let message = messages.pop_front().unwrap();
                if let DocumentTask::HeapSample(reply) = message {
                    let _ = reply.send(self.isolate.heap_sample());
                    continue;
                }
                if let DocumentTask::WindowVisibility(update) = message {
                    if let Some(level) =
                        memory::visibility_pressure(&mut self.memory_visibility, update)
                    {
                        self.isolate.memory_pressure(level);
                        // A pressure change can post marking work on a previously quiet window.
                        idle_pumps = memory::IdlePumps::after(Instant::now());
                    }
                    continue;
                }
                only_hints = false;
                if let DocumentTask::Input {
                    task,
                    reply,
                    coordinates,
                } = message
                {
                    let mut next = QueuedInput::new(task, reply, coordinates);
                    if pending
                        .as_mut()
                        .is_some_and(|previous| previous.coalesce(&mut next))
                    {
                        continue;
                    }
                    if let Some(previous) = pending.take() {
                        self.deliver_input(previous);
                    }
                    if next.is_deferred_move() {
                        pending = Some(next);
                    } else {
                        self.deliver_input(next);
                    }
                    continue;
                }
                if let Some(previous) = pending.take() {
                    self.deliver_input(previous);
                }
                match message {
                    DocumentTask::Frame(_) | DocumentTask::Media(_) => {}
                    DocumentTask::ScrollSync {
                        frame,
                        tick,
                        offsets,
                    } => self.scroll_sync(frame, tick, &offsets)?,
                    DocumentTask::AnimationEvent(event) => self.animation_event(event)?,
                    DocumentTask::ResourceLayoutChanged => self.resource_layout_changed(),
                    DocumentTask::ChildReady(id) => {
                        if let Some(child) = self.children.iter().find(|realm| realm.key == id.0) {
                            child.network_queued.store(false, Ordering::Release);
                            child.worker_queued.store(false, Ordering::Release);
                            child.native_queued.store(false, Ordering::Release);
                        }
                    }
                    DocumentTask::NetworkReady => {
                        self.realm.network_queued.store(false, Ordering::Release)
                    }
                    DocumentTask::NativeReady => {
                        self.realm.native_queued.store(false, Ordering::Release)
                    }
                    DocumentTask::CrashForTest { worker, accepted } => {
                        if !worker {
                            oxreact_native::crash::panic_for_test();
                        }
                        let sent = self.with_realm(|scope, _| crate::worker::panic_for_test(scope));
                        let _ = accepted.send(sent);
                    }
                    DocumentTask::InspectorReady => self.with_realm(|scope, _| {
                        if let Some(inspector) = crate::inspector::InspectorSession::current(scope)
                        {
                            inspector.pump(scope);
                        }
                    }),
                    DocumentTask::WorkerReady => {
                        self.realm.worker_queued.store(false, Ordering::Release)
                    }
                    DocumentTask::ImageResult {
                        target,
                        generation,
                        size,
                    } => self.image_result(target, generation, size)?,
                    DocumentTask::HostReply { request, result } => {
                        self.host_reply(request, result)?
                    }
                    DocumentTask::UpdaterEvent(event) => self.updater_event(&event)?,
                    DocumentTask::FullscreenChanged { fullscreen } => {
                        self.fullscreen_changed(fullscreen)?
                    }
                    DocumentTask::WindowTitle(title) => self.set_accessibility_title(title),
                    DocumentTask::RenderWarning(message) => self.render_warning(&message)?,
                    DocumentTask::WindowState { focused, visible } => {
                        self.window_state(focused, visible)?
                    }
                    DocumentTask::Window(delivery) => self.enter(|scope, realm| {
                        if let Some(dispatch) = &realm.navigation {
                            let dispatch = Local::new(scope, dispatch);
                            crate::windows::deliver(scope, dispatch, delivery)?;
                            realm.tasks.checkpoint_after_startup(scope);
                            realm.request_frame_if_needed(scope);
                        }
                        Ok(())
                    })?,
                    DocumentTask::WindowMenu(model) => self.update_window_menu(model)?,
                    DocumentTask::Menu(id) => {
                        self.menu(&id)?;
                        accessibility_action = true;
                    }
                    DocumentTask::MenuEdit(edit) => {
                        self.menu_message("edit", edit.as_str())?;
                        accessibility_action = true;
                    }
                    DocumentTask::FontResult { face, result } => self.font_result(face, result)?,
                    DocumentTask::Eval { script, reply } => {
                        let _ = reply.send(self.eval(&script));
                    }
                    DocumentTask::Accessibility(request) => {
                        accessibility_action |= self.accessibility_request(request)?;
                    }
                    DocumentTask::AccessibilityDump(reply) => {
                        self.request_accessibility_dump(reply)
                    }
                    DocumentTask::QueryRect { selector, reply } => {
                        let _ = reply.send(self.query_rect(&selector));
                    }
                    DocumentTask::Shutdown
                    | DocumentTask::Input { .. }
                    | DocumentTask::HeapSample(_)
                    | DocumentTask::WindowVisibility(_) => unreachable!(),
                }
            }
            if let Some(tick) = tick {
                if let Some(previous) = pending.take() {
                    self.deliver_input(previous);
                }
                committed(self.commit_frame(tick)?);
                if last_sequence.is_none() && !self.shutdown.is_closed() {
                    self.with_realm(|scope, _| loader::persist_startup_cache(scope));
                }
                last_sequence = Some(tick.sequence);
            } else if only_hints && app_wait.is_none_or(|wait| before_wait.elapsed() < wait) {
                if idle_pumps.take_due(Instant::now()) {
                    self.pump_idle_v8()?;
                }
                continue;
            } else {
                if pending.is_some() {
                    self.realm.demand.request_frame();
                }
                self.run_ready()?;
                if accessibility_action && self.accessibility.requested() {
                    self.flush_accessibility_actions()?;
                }
            }
            idle_pumps = memory::IdlePumps::after(Instant::now());
        }
    }

    /// A bounded timer and posted-task turn, also used between frames. With
    /// nothing else ready it ends in an idle period, kept to the task budget
    /// while a frame is wanted so that idle callbacks cannot delay it.
    pub fn run_ready(&mut self) -> Result<(), DocumentError> {
        let now = (self.realm.clock)();
        if self
            .next_caret_blink
            .is_some_and(|deadline| now >= deadline)
        {
            self.next_caret_blink = None;
            self.realm.demand.request(FrameRequest::CaretBlink);
        }
        self.run_tasks(now + TASK_BUDGET)?;
        self.run_idle()
    }

    fn update_viewport(
        &mut self,
        tick: Option<FrameTick>,
        media: Option<MediaState>,
    ) -> Result<(), DocumentError> {
        self.shutdown.check()?;
        if let Some(t) = tick {
            self.window_viewport.tick = t;
        }
        if let Some(m) = media {
            self.window_viewport.media = m;
        }
        if tick.is_some() {
            self.realm.demand.begin_tick();
        }
        let app = tick.map(|t| self.app_tick(t));
        let menu = self.live_menu().map(|(handle, _)| handle.0);
        self.with_realm(|scope, realm| realm.update_viewport(scope, app, media, true))?;
        for child in &mut self.children {
            self.isolate.enter(child, |scope, realm| {
                realm.update_viewport(scope, tick, media, Some(realm.key) == menu)
            })?;
        }
        self.shutdown.check()
    }

    pub fn scroll_sync(
        &mut self,
        frame: FrameId,
        tick: u64,
        offsets: &[ScrollOffset],
    ) -> Result<(), DocumentError> {
        self.shutdown.check()?;
        self.sync_frame_tree();
        let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
        for &sample in offsets {
            groups
                .entry(sample.owner.document)
                .or_default()
                .push(sample);
        }
        for realm in std::iter::once(&mut self.realm).chain(&mut self.children) {
            let Some(samples) = groups.remove(&realm.document_id) else {
                continue;
            };
            self.isolate.enter(realm, |scope, realm| {
                if !realm.is_active(scope) {
                    return Ok(());
                }
                realm.flush(scope)?;
                with_bridge(scope, |bridge| {
                    bridge.update_scroll()?;
                    bridge
                        .scroll_delivery
                        .extend(bridge.input.scroll.update(frame, tick, &samples));
                    Ok(())
                })?;
                if realm.deliver_scroll_offsets(scope)? && !realm.in_frame {
                    realm.demand.request_frame();
                }
                Ok(())
            })?;
        }
        self.sync_frame_tree();
        self.shutdown.check()
    }

    pub fn image_result(
        &mut self,
        target: NodeId,
        generation: u32,
        size: Option<[u32; 2]>,
    ) -> Result<(), DocumentError> {
        self.enter(|scope, realm| {
            if realm.dispatch_image_result(scope, target, generation, size)? {
                with_bridge(scope, |bridge| bridge.dirty = true);
            }
            realm.tasks.checkpoint_after_startup(scope);
            realm.request_frame_if_needed(scope);
            Ok(())
        })
    }

    pub fn host_reply(
        &mut self,
        request: u32,
        result: Result<HostValue, HostError>,
    ) -> Result<(), DocumentError> {
        self.enter(|scope, realm| {
            let dispatch = Local::new(scope, &realm.host_reply);
            let args = platform::reply(scope, request, result)
                .ok_or_else(|| setup("cannot encode host service reply"))?;
            call(scope, dispatch, &args).map_err(js_error)?;
            realm.tasks.checkpoint_after_startup(scope);
            realm.request_frame_if_needed(scope);
            Ok(())
        })
    }

    /// Deliver a download progress event to the callback of the request that
    /// started the download.
    pub fn updater_event(
        &mut self,
        event: &oxreact_types::host::UpdaterEvent,
    ) -> Result<(), DocumentError> {
        self.enter(|scope, realm| {
            let dispatch = Local::new(scope, &realm.updater_event);
            let (request, event) = platform::updater_event(scope, event)
                .ok_or_else(|| setup("cannot encode updater event"))?;
            let global = scope.get_current_context().global(scope);
            call(scope, dispatch, &[global.into(), request, event]).map_err(js_error)?;
            realm.tasks.checkpoint_after_startup(scope);
            realm.request_frame_if_needed(scope);
            Ok(())
        })
    }

    /// Tell the page's native API listeners that a menu command ran.
    pub fn menu(&mut self, id: &str) -> Result<(), DocumentError> {
        self.menu_message("menu", id)
    }

    fn menu_message(&mut self, kind: &str, id: &str) -> Result<(), DocumentError> {
        self.enter(|scope, realm| {
            let Some(dispatch) = &realm.native else {
                return Ok(());
            };
            let dispatch = Local::new(scope, dispatch);
            let (Some(kind), Some(id)) = (v8::String::new(scope, kind), v8::String::new(scope, id))
            else {
                return Err(DocumentError::JavaScript("menu id too long".into()));
            };
            let message = v8::Array::new_with_elements(scope, &[kind.into(), id.into()]);
            call(scope, dispatch, &[message.into()]).map_err(js_error)?;
            realm.tasks.checkpoint_after_startup(scope);
            realm.request_frame_if_needed(scope);
            Ok(())
        })
    }

    /// Apply the window's focus and visibility (window focus/blur and
    /// visibilitychange events).
    /// Report a renderer failure through the page's `console.error`, where
    /// an attached inspector and the stderr mirror see it.
    pub fn render_warning(&mut self, message: &str) -> Result<(), DocumentError> {
        self.enter(|scope, _realm| {
            let global = scope.get_current_context().global(scope);
            let Some(console) =
                get(scope, global, "console").and_then(|value| value.to_object(scope))
            else {
                return Ok(());
            };
            let Some(error) = get(scope, console, "error")
                .and_then(|value| Local::<Function>::try_from(value).ok())
            else {
                return Ok(());
            };
            let Some(text) = v8::String::new(scope, &format!("oxreact: {message}")) else {
                return Ok(());
            };
            v8::tc_scope!(let scope, scope);
            // A console the page replaced may throw; the warning is advisory.
            let _ = error.call(scope, console.into(), &[text.into()]);
            Ok(())
        })
    }

    pub fn window_state(&mut self, focused: bool, visible: bool) -> Result<(), DocumentError> {
        if !focused {
            self.dismiss_menu()?;
        }
        if self.window_active != focused || self.window_visible != visible {
            self.window_active = focused;
            self.window_visible = visible;
            self.next_caret_blink = None;
            self.isolate.reset_caret_blink(self.realm.key, visible);
            self.realm.demand.request_frame();
        }
        self.enter(|scope, realm| {
            let dispatch = Local::new(scope, &realm.window_state);
            let document = Local::new(scope, &realm.document);
            let focused = v8::Boolean::new(scope, focused);
            let visible = v8::Boolean::new(scope, visible);
            call(
                scope,
                dispatch,
                &[document.into(), focused.into(), visible.into()],
            )
            .map_err(js_error)?;
            realm.tasks.checkpoint_after_startup(scope);
            realm.request_frame_if_needed(scope);
            Ok(())
        })
    }

    /// Apply a fullscreen change the host made without a document request.
    pub fn fullscreen_changed(&mut self, fullscreen: bool) -> Result<(), DocumentError> {
        self.enter(|scope, realm| {
            let dispatch = Local::new(scope, &realm.fullscreen_change);
            let document = Local::new(scope, &realm.document);
            let fullscreen = v8::Boolean::new(scope, fullscreen);
            call(scope, dispatch, &[document.into(), fullscreen.into()]).map_err(js_error)?;
            realm.tasks.checkpoint_after_startup(scope);
            realm.request_frame_if_needed(scope);
            Ok(())
        })
    }

    /// Deliver a font completion from the resource queue on the document thread.
    pub fn font_result(
        &mut self,
        face: FaceId,
        result: Result<(), String>,
    ) -> Result<(), DocumentError> {
        self.enter(|scope, realm| {
            realm.dispatch_font_resource(scope, face, Some(result))?;
            realm.request_frame_if_needed(scope);
            Ok(())
        })
    }

    pub fn resource_layout_changed(&mut self) {
        if self.shutdown.is_closed() {
            return;
        }
        self.with_realm(|scope, realm| {
            with_bridge(scope, |bridge| bridge.dirty = true);
            if !realm.in_frame {
                realm.demand.request_frame();
            }
        });
    }

    pub fn animation_event(&mut self, event: AnimationEvent) -> Result<(), DocumentError> {
        self.enter(|scope, realm| {
            realm.dispatch_animation_event(scope, event)?;
            realm.tasks.checkpoint_after_startup(scope);
            realm.advance_startup(scope)?;
            realm.request_frame_if_needed(scope);
            Ok(())
        })
    }

    /// Dispatch one host task and resolve its default-action decision.
    pub fn input(&mut self, task: &InputTask) -> Result<InputResult, DocumentError> {
        self.route_input(task, true, None)
    }

    fn route_input(
        &mut self,
        task: &InputTask,
        cancelable: bool,
        coordinates: Option<&dyn oxreact_types::render::InputCoordinates>,
    ) -> Result<InputResult, DocumentError> {
        if self.menu.is_some() {
            self.menu_input(task, cancelable, coordinates)
        } else {
            self.dispatch_input(task, cancelable, coordinates)
        }
    }

    fn dispatch_input(
        &mut self,
        task: &InputTask,
        cancelable: bool,
        coordinates: Option<&dyn oxreact_types::render::InputCoordinates>,
    ) -> Result<InputResult, DocumentError> {
        self.shutdown.check()?;
        self.sync_frame_tree();
        use oxreact_types::host::{DropInput, Input, PointerKind, PointerType};
        if matches!(task.input, Input::Key { .. } | Input::Ime { .. })
            && !self.children.is_empty()
            && task.document == self.realm.document_id
        {
            let focused = self.active_document()?;
            if focused != self.realm.document_id {
                let mut addressed = task.clone();
                addressed.document = focused;
                addressed.target = NodeId::NONE;
                addressed.related = NodeId::NONE;
                return self.input_in_document(&addressed, cancelable, coordinates);
            }
        }
        if let Input::Drop(drop) = &task.input {
            let can_deliver = |runner: &Self, doc: oxreact_types::DocumentId, css| {
                runner.is_live_document(doc)
                    && coordinates.is_none_or(|view| view.document_point(doc, css).is_some())
            };
            return match drop {
                DropInput::Leave { css } => {
                    let target_doc = self.drop_document.take().unwrap_or(task.document);
                    if !self.is_live_document(target_doc) {
                        return Ok(InputResult::discarded(task.request));
                    }
                    let mut leave = task.clone();
                    leave.document = target_doc;
                    leave.target = NodeId::NONE;
                    leave.related = NodeId::NONE;
                    let leave_coords =
                        coordinates.filter(|view| view.document_point(target_doc, *css).is_some());
                    self.input_in_document(&leave, cancelable, leave_coords)
                }
                DropInput::Hover { css, .. } => {
                    if !can_deliver(self, task.document, *css) {
                        return Ok(InputResult::discarded(task.request));
                    }
                    let previous = self
                        .drop_document
                        .replace(task.document)
                        .filter(|&doc| doc != task.document && self.is_live_document(doc));
                    if previous.is_none() && task.document == self.realm.document_id {
                        return self.input_in_document(task, cancelable, coordinates);
                    }
                    // Chromium / HTML DnD order across frames (and for child frames
                    // that may retire themselves inside dragenter): dragenter on the
                    // new document, dragleave on the previous document if any, then
                    // dragover on the new document, rechecking liveness after each.
                    self.input_in_document_with_phase(
                        task,
                        false,
                        coordinates,
                        input::DropHoverPhase::Enter,
                    )?;
                    if let Some(previous) = previous
                        && self.is_live_document(previous)
                    {
                        let mut leave = task.clone();
                        leave.document = previous;
                        leave.target = NodeId::NONE;
                        leave.related = NodeId::NONE;
                        leave.input = Input::Drop(DropInput::Leave { css: *css });
                        let leave_coords = coordinates
                            .filter(|view| view.document_point(previous, *css).is_some());
                        self.input_in_document(&leave, false, leave_coords)?;
                    }
                    if !self.is_live_document(task.document) {
                        if self.drop_document == Some(task.document) {
                            self.drop_document = None;
                        }
                        return Ok(InputResult::discarded(task.request));
                    }
                    self.input_in_document_with_phase(
                        task,
                        cancelable,
                        coordinates,
                        input::DropHoverPhase::Over,
                    )
                }
                DropInput::Drop { css, files } => {
                    if !can_deliver(self, task.document, *css) {
                        return Ok(InputResult::discarded(task.request));
                    }
                    let previous = self.drop_document.take();
                    if previous != Some(task.document) {
                        let leave_doc = previous
                            .filter(|&doc| doc != task.document && self.is_live_document(doc));
                        let mimes: Box<[String]> =
                            files.iter().map(|file| file.mime.clone()).collect();
                        let mut hover = task.clone();
                        hover.input = Input::Drop(DropInput::Hover { css: *css, mimes });
                        self.input_in_document_with_phase(
                            &hover,
                            false,
                            coordinates,
                            input::DropHoverPhase::Enter,
                        )?;
                        if let Some(previous) = leave_doc
                            && self.is_live_document(previous)
                        {
                            let mut leave = task.clone();
                            leave.document = previous;
                            leave.target = NodeId::NONE;
                            leave.related = NodeId::NONE;
                            leave.input = Input::Drop(DropInput::Leave { css: *css });
                            let leave_coords = coordinates
                                .filter(|view| view.document_point(previous, *css).is_some());
                            self.input_in_document(&leave, false, leave_coords)?;
                        }
                        if !self.is_live_document(task.document) {
                            return Ok(InputResult::discarded(task.request));
                        }
                        self.input_in_document_with_phase(
                            &hover,
                            false,
                            coordinates,
                            input::DropHoverPhase::Over,
                        )?;
                        if !self.is_live_document(task.document) {
                            return Ok(InputResult::discarded(task.request));
                        }
                    }
                    self.input_in_document(task, cancelable, coordinates)
                }
            };
        }
        let Input::Pointer {
            id, kind, device, ..
        } = task.input
        else {
            return self.input_in_document(task, cancelable, coordinates);
        };
        // A queued hit can outlive its document. Discard it before changing hover
        // or delivering the event to a live pointer capture in another document.
        if task.document != self.realm.document_id
            && !self
                .children
                .iter()
                .any(|realm| realm.document_id == task.document)
        {
            return Ok(InputResult::discarded(task.request));
        }
        let previous = self.pointer_documents.get(&id).copied();
        if kind == PointerKind::Cancel || (device == PointerType::Touch && kind == PointerKind::Up)
        {
            self.pointer_documents.remove(&id);
        } else {
            self.pointer_documents.insert(id, task.document);
        }
        if let Some(previous) = previous.filter(|&doc| doc != task.document)
            && let Some(realm) = std::iter::once(&mut self.realm)
                .chain(&mut self.children)
                .find(|realm| realm.document_id == previous)
        {
            let captured = self.isolate.enter(realm, |scope, realm| {
                let dispatcher = Local::new(scope, &realm.input);
                let query = function(scope, dispatcher.into(), "capturesPointer")?;
                let id = v8::Integer::new(scope, id);
                call(scope, query, &[id.into()])
                    .map(|v| v.is_true())
                    .map_err(js_error)
            })?;
            let mut old = task.clone();
            old.document = previous;
            old.target = NodeId::NONE;
            old.related = NodeId::NONE;
            if captured {
                if !matches!(kind, PointerKind::Cancel | PointerKind::Up) {
                    self.pointer_documents.insert(id, previous);
                }
                return self.input_in_document(&old, cancelable, coordinates);
            }
            if let Input::Pointer {
                kind,
                boundary_update,
                samples,
                ..
            } = &mut old.input
            {
                *kind = PointerKind::Move;
                *boundary_update = true;
                *samples = Box::default();
            }
            self.input_in_document(&old, false, coordinates)?;
        }
        self.input_in_document(task, cancelable, coordinates)
    }

    fn active_document(&mut self) -> Result<oxreact_types::DocumentId, DocumentError> {
        if self.children.is_empty() {
            return Ok(self.realm.document_id);
        }
        self.isolate.enter(&mut self.realm, |scope, realm| {
            let query = Local::new(scope, &realm.focused_document);
            let doc = Local::new(scope, &realm.document);
            let focused = call(scope, query, &[doc.into()]).map_err(js_error)?;
            let focused = Local::<Object>::try_from(focused).map_err(setup)?;
            Ok(self
                .children
                .iter()
                .find(|child| Local::new(scope, &child.document) == focused)
                .map_or(realm.document_id, |child| child.document_id))
        })
    }

    fn is_live_document(&self, document: oxreact_types::DocumentId) -> bool {
        document == self.realm.document_id
            || self
                .children
                .iter()
                .any(|realm| realm.document_id == document)
    }

    fn input_in_document(
        &mut self,
        task: &InputTask,
        cancelable: bool,
        coordinates: Option<&dyn oxreact_types::render::InputCoordinates>,
    ) -> Result<InputResult, DocumentError> {
        self.input_in_document_with_phase(
            task,
            cancelable,
            coordinates,
            input::DropHoverPhase::Combined,
        )
    }

    fn input_in_document_with_phase(
        &mut self,
        task: &InputTask,
        cancelable: bool,
        coordinates: Option<&dyn oxreact_types::render::InputCoordinates>,
        drop_phase: input::DropHoverPhase,
    ) -> Result<InputResult, DocumentError> {
        let stale = InputResult::discarded(task.request);
        if let Some(view) = coordinates
            && let Some(window) = input::position(&task.input)
            && view.document_point(task.document, window).is_none()
        {
            return Ok(stale);
        }
        let Some(realm) = std::iter::once(&mut self.realm)
            .chain(&mut self.children)
            .find(|realm| realm.document_id == task.document)
        else {
            return Ok(stale);
        };
        let result = self.isolate.enter(realm, |scope, realm| {
            if !realm.is_active(scope) {
                return Ok(stale);
            }
            let dispatcher = Local::new(scope, &realm.input);
            let decision = input::dispatch(
                scope,
                dispatcher,
                task,
                cancelable,
                realm.origin,
                coordinates,
                drop_phase,
            );
            if !realm.is_active(scope) {
                return Ok(stale);
            }
            realm.tasks.checkpoint_after_startup(scope);
            realm.advance_startup(scope)?;
            realm.request_frame_if_needed(scope);
            decision
        });
        self.sync_frame_tree();
        self.shutdown.check()?;
        result
    }

    fn deliver_input(&mut self, mut queued: QueuedInput) {
        queued.finish();
        let outcome = self.route_input(
            &queued.task,
            queued.reply.is_some(),
            queued.coordinates.as_deref(),
        );
        if let Some(reply) = queued.reply {
            let _ = reply.send(outcome);
        } else if let Err(error) = outcome
            && !matches!(error, DocumentError::Closed)
        {
            self.with_realm(|scope, _| report_message(scope, &error.to_string()));
        }
    }

    pub fn frame(&mut self, tick: FrameTick) -> Result<FrameResult, DocumentError> {
        self.update_viewport(Some(tick), None)?;
        self.commit_frame(tick)
    }

    fn commit_frame(&mut self, tick: FrameTick) -> Result<FrameResult, DocumentError> {
        self.run_tasks(tick.commit_deadline.min((self.realm.clock)() + TASK_BUDGET))?;
        self.animation_callbacks(tick)?;
        let resize = self.enter(|scope, realm| realm.prepare_render(scope))?;
        let had_children = !self.children.is_empty();
        for child in &mut self.children {
            self.isolate
                .enter(child, |scope, realm| realm.prepare_render(scope))?;
            self.shutdown.check()?;
        }
        self.sync_frame_tree();
        // An observer in a child can change its owner or a sibling that has
        // already laid out. Flush those writes before sampling intersections.
        let intersections = self.enter(|scope, realm| {
            if had_children {
                realm.layout(scope)?;
            }
            Ok(realm.intersections(scope, tick.vsync))
        })?;
        let mut child_entries = Vec::with_capacity(self.children.len());
        for child in &mut self.children {
            let entries = self.isolate.enter(child, |scope, realm| {
                realm.layout(scope)?;
                Ok(realm.intersections(scope, tick.vsync))
            })?;
            child_entries.push(entries);
        }
        self.shutdown.check()?;
        let focus = FrameFocus {
            active_document: self.active_document()?,
            window_active: self.window_active,
        };
        let menu = self.live_menu().map(|(handle, _)| {
            let h = self.bar_height();
            (
                handle.0,
                self.menu_active(),
                Rect::new(0., h, tick.viewport.css.width, tick.viewport.css.height - h),
            )
        });
        if self.accessibility.requested() {
            self.accessibility_checkpoint(&tick, focus.active_document)?;
        }
        let (frame, deadline) = self
            .isolate
            .commit_window(self.realm.key, &tick, focus, menu)?;
        self.next_caret_blink = deadline;
        for (child, entries) in self.children.iter_mut().zip(child_entries) {
            self.isolate
                .enter(child, |scope, realm| realm.finish_render(scope, entries))?;
        }
        self.enter(|scope, realm| {
            realm.finish_render(scope, intersections.clone())?;
            Ok(FrameResult {
                frame,
                resize,
                intersections,
            })
        })
    }

    pub fn eval(&mut self, script: &str) -> Result<String, DocumentError> {
        self.enter(|scope, realm| {
            realm.check_test_control()?;
            let outcome = {
                v8::tc_scope!(let scope, scope);
                (|| {
                    let source = v8::String::new(scope, script)?;
                    let value = loader::classic(scope, source, "<dom.eval>")?;
                    if value.is_undefined() {
                        return Some("null".into());
                    }
                    Some(v8::json::stringify(scope, value)?.to_rust_string_lossy(scope))
                })()
                .ok_or_else(|| exception(scope.exception(), scope))
            };
            realm.tasks.checkpoint_after_startup(scope);
            realm.advance_startup(scope)?;
            realm.request_frame_if_needed(scope);
            outcome
        })
    }

    pub fn query_rect(&mut self, selector: &str) -> Result<Option<Rect>, DocumentError> {
        // Test-control pointer coordinates are relative to the native window.
        let inset = self.bar_height();
        self.enter(|scope, realm| {
            realm.check_test_control()?;
            realm.flush(scope)?;
            let result = with_bridge(scope, |bridge| {
                let node = bridge.query(Query::Selector {
                    scope: realm.document_node,
                    selector,
                    mode: SelectMode::First,
                })?;
                match node {
                    QueryValue::Node(None) => Ok(None),
                    QueryValue::Node(Some(node)) => {
                        match bridge.query(Query::BoundingRect(node))? {
                            QueryValue::Rect(mut rect) => {
                                rect.origin.y += inset;
                                Ok(Some(rect))
                            }
                            _ => Err(setup(
                                "engine returned a different kind of result for BoundingRect",
                            )),
                        }
                    }
                    _ => Err(setup(
                        "engine returned a different kind of result for Selector",
                    )),
                }
            });
            realm.request_frame_if_needed(scope);
            result
        })
    }

    fn next_wakeup(&mut self) -> Option<Duration> {
        let blink = self
            .next_caret_blink
            .map(|at| at.saturating_duration_since((self.realm.clock)()));
        self.realms_wakeup(true).into_iter().chain(blink).min()
    }

    fn enter<T>(
        &mut self,
        run: impl FnOnce(&mut PinScope<'_, '_>, &mut Realm) -> Result<T, DocumentError>,
    ) -> Result<T, DocumentError> {
        self.shutdown.check()?;
        let result = self.with_realm(run);
        self.shutdown.check()?;
        result
    }

    fn with_realm<T>(&mut self, run: impl FnOnce(&mut PinScope<'_, '_>, &mut Realm) -> T) -> T {
        let value = self.isolate.enter(&mut self.realm, run);
        self.sync_frame_tree();
        value
    }
}

impl Realm {
    fn dispatch_image_result(
        &self,
        scope: &mut PinScope<'_, '_>,
        target: NodeId,
        generation: u32,
        size: Option<[u32; 2]>,
    ) -> Result<bool, DocumentError> {
        let dispatch = Local::new(scope, &self.image_resource);
        let document = Local::new(scope, &self.document);
        let id = v8::Integer::new_from_unsigned(scope, target.raw());
        let generation = v8::Integer::new_from_unsigned(scope, generation);
        let dimensions = if let Some([width, height]) = size {
            let width = v8::Integer::new_from_unsigned(scope, width);
            let height = v8::Integer::new_from_unsigned(scope, height);
            v8::Array::new_with_elements(scope, &[width.into(), height.into()]).into()
        } else {
            v8::null(scope).into()
        };
        let accepted = call(
            scope,
            dispatch,
            &[document.into(), id.into(), generation.into(), dimensions],
        )
        .map_err(js_error)?;
        Ok(accepted.is_true())
    }

    fn advance_startup(&mut self, scope: &mut PinScope<'_, '_>) -> Result<(), DocumentError> {
        while !self.started {
            if let Some(promise) = &self.pending {
                let promise = Local::new(scope, promise);
                match promise.state() {
                    v8::PromiseState::Pending => break,
                    v8::PromiseState::Rejected => {
                        let error = promise.result(scope);
                        report(scope, error, None);
                    }
                    v8::PromiseState::Fulfilled => {}
                }
                self.pending = None;
            }
            if let Some(script) = self.scripts.pop_front() {
                self.pending = self.start_script(scope, script)?;
            } else {
                let finish = Local::new(scope, &self.finish);
                let document = Local::new(scope, &self.document);
                call(scope, finish, &[document.into()]).map_err(js_error)?;
                self.started = true;
            }
            self.tasks.checkpoint_after_startup(scope);
        }
        Ok(())
    }

    fn start_script(
        &self,
        scope: &mut PinScope<'_, '_>,
        script: StartupScript,
    ) -> Result<Option<Global<v8::Promise>>, DocumentError> {
        if script.kind == ScriptKind::ExternalModule
            && loader::can_fetch_dev_script(scope, &script.source)
        {
            return Ok(execute_script(scope, script));
        }
        if matches!(
            script.kind,
            ScriptKind::ExternalClassic | ScriptKind::ExternalModule
        ) && !loader::has_packed_script(scope, &script.source)
        {
            let load = Local::new(scope, &self.load_script);
            let node = v8::Integer::new_from_unsigned(scope, script.node.raw());
            let src =
                v8::String::new_from_two_byte(scope, &script.source, v8::NewStringType::Normal)
                    .ok_or_else(|| setup("could not decode script URL"))?;
            let module = v8::Boolean::new(scope, script.kind == ScriptKind::ExternalModule);
            let result =
                call(scope, load, &[node.into(), src.into(), module.into()]).map_err(js_error)?;
            let promise = Local::<v8::Promise>::try_from(result).map_err(setup)?;
            promise.mark_as_handled();
            Ok(Some(Global::new(scope, promise)))
        } else {
            Ok(execute_script(scope, script))
        }
    }

    fn ready(
        &mut self,
        scope: &mut PinScope<'_, '_>,
        deadline: Instant,
        limit: usize,
    ) -> Result<(), DocumentError> {
        for _ in 0..limit {
            if !self.is_active(scope) {
                return Ok(());
            }
            if !crate::broadcast::dispatch(scope) {
                break;
            }
            self.tasks.checkpoint_after_startup(scope);
            if (self.clock)() >= deadline {
                break;
            }
        }
        for _ in 0..limit {
            if !self.is_active(scope) {
                return Ok(());
            }
            let Some(event) = network::next(scope) else {
                break;
            };
            let dispatch = Local::new(scope, &self.network);
            crate::errors::call_reporting(scope, dispatch, &[event]);
            self.tasks.checkpoint_after_startup(scope);
            if (self.clock)() >= deadline {
                break;
            }
        }
        if let Some(dispatch) = &self.native {
            let dispatch = Local::new(scope, dispatch);
            for _ in 0..limit {
                let Some(message) = native::next(scope) else {
                    break;
                };
                crate::errors::call_reporting(scope, dispatch, &[message]);
                self.tasks.checkpoint_after_startup(scope);
                if (self.clock)() >= deadline {
                    break;
                }
            }
        }
        if let Some(dispatch) = &self.workers {
            let dispatch = Local::new(scope, dispatch);
            for _ in 0..limit {
                if !self.is_active(scope) {
                    return Ok(());
                }
                let Some(packet) = worker::next(scope) else {
                    break;
                };
                crate::errors::call_reporting(scope, dispatch, &[packet]);
                self.tasks.checkpoint_after_startup(scope);
                if (self.clock)() >= deadline {
                    break;
                }
            }
        }
        let deadline = millis(deadline, self.origin);
        if let Err(error) = self.tasks.run_ready(scope, deadline, limit) {
            report_message(scope, &error.to_string());
        }
        if loader::advance_dev(scope) {
            self.tasks.checkpoint_after_startup(scope);
        }
        self.advance_startup(scope)
    }

    fn flush(&self, scope: &mut PinScope<'_, '_>) -> Result<(), DocumentError> {
        let flush = Local::new(scope, &self.flush);
        let document = Local::new(scope, &self.document);
        call(scope, flush, &[document.into()]).map_err(js_error)?;
        Ok(())
    }

    fn deliver_scroll_offsets(&self, scope: &mut PinScope<'_, '_>) -> Result<bool, DocumentError> {
        let accepted = with_bridge(scope, |bridge| std::mem::take(&mut bridge.scroll_delivery));
        if accepted.is_empty() {
            return Ok(false);
        }
        let sync = Local::new(scope, &self.sync_scroll);
        let samples = scroll::samples(scope, accepted)
            .ok_or_else(|| setup("cannot encode scroll samples"))?;
        call(scope, sync, &[samples]).map_err(js_error)?;
        Ok(true)
    }

    fn dispatch_media(&mut self, scope: &mut PinScope<'_, '_>) -> Result<(), DocumentError> {
        if std::mem::take(&mut self.media_changed) {
            let media = Local::new(scope, &self.media);
            call(scope, media, &[]).map_err(js_error)?;
            self.tasks.checkpoint_after_startup(scope);
        }
        Ok(())
    }

    /// Requests a frame when the document has something to show, and tells
    /// whether a frame is underway or wanted.
    fn request_frame_if_needed(&self, scope: &mut PinScope<'_, '_>) -> bool {
        if self.in_frame {
            return true;
        }
        // Report the first source that would request this frame. Keep the
        // short circuit so diagnostics add no extra JS or engine queries.
        let reason = if observer::pending(scope) {
            Some(FrameRequest::Observer)
        } else {
            with_bridge(scope, |bridge| {
                if bridge.dirty || bridge.overlay_dirty {
                    Some(FrameRequest::Invalidation)
                } else if !bridge.scroll_delivery.is_empty() {
                    Some(FrameRequest::Scroll)
                } else if bridge.engine.has_running_animations() {
                    Some(FrameRequest::Animation)
                } else {
                    None
                }
            })
        };
        if let Some(reason) = reason {
            self.demand.request(reason);
            return true;
        }
        if self.tasks.has_animation_callbacks(scope) {
            self.demand.request(FrameRequest::AnimationFrame);
            return true;
        }
        let check = Local::new(scope, &self.pending_records);
        let document = Local::new(scope, &self.document);
        let pending = call(scope, check, &[document.into()]).is_ok_and(|value| value.is_true());
        if pending {
            self.demand.request(FrameRequest::Mutation);
        }
        pending
    }

    fn update_viewport(
        &mut self,
        scope: &mut PinScope<'_, '_>,
        tick: Option<FrameTick>,
        media: Option<MediaState>,
        root: bool,
    ) -> Result<(), DocumentError> {
        if tick.is_some() {
            self.in_frame = true;
        }
        frame_viewport::sync(scope)?;
        let embedded_resize = frame_viewport::take_resize(scope);
        let (viewport, resized, preference_changed) = with_bridge(scope, |bridge| {
            let previous = bridge.input.tick.viewport;
            let old_media = bridge.input.media;
            if let Some(tick) = tick {
                bridge.input.tick = if root {
                    tick
                } else {
                    FrameTick {
                        viewport: previous,
                        ..tick
                    }
                };
            }
            if let Some(media) = media {
                bridge.input.media = media;
            }
            let viewport = bridge.input.tick.viewport;
            let preference_changed = old_media != bridge.input.media;
            let resized =
                embedded_resize || previous.css != viewport.css || previous.scale != viewport.scale;
            if previous != viewport || preference_changed {
                bridge
                    .engine
                    .set_media_state(&viewport, &bridge.input.media);
            }
            bridge.dirty |= preference_changed;
            (viewport, resized, preference_changed)
        });
        self.viewport_changed |= resized;
        self.media_changed |= resized || preference_changed;
        let global = scope.get_current_context().global(scope);
        set_viewport(scope, global, viewport)
    }

    fn is_active(&self, scope: &PinScope<'_, '_>) -> bool {
        ContextKey::current(scope) == Some(self.key) && !frames::retired(scope)
    }

    fn prepare_render(
        &self,
        scope: &mut PinScope<'_, '_>,
    ) -> Result<ResizeDelivery, DocumentError> {
        if !self.is_active(scope) {
            return Ok(ResizeDelivery::default());
        }
        self.layout(scope)?;
        let resize = self.deliver_resize_observers(scope)?;
        if self.is_active(scope) {
            self.run_focus_fixup(scope)?;
        }
        Ok(resize)
    }

    fn intersections(
        &self,
        scope: &mut PinScope<'_, '_>,
        vsync: Instant,
    ) -> Vec<IntersectionEntry> {
        if !self.is_active(scope) {
            return Vec::new();
        }
        let mut ancestors = Vec::new();
        if frame_viewport::is_embedded(scope)
            && with_bridge(scope, |bridge| bridge.engine.observes_outer_viewport())
        {
            frame_viewport::intersection_ancestors(scope, &mut ancestors);
        }
        with_bridge(scope, |bridge| {
            bridge
                .engine
                .embedded_intersections(self.origin, vsync, &ancestors)
        })
    }

    fn finish_render(
        &mut self,
        scope: &mut PinScope<'_, '_>,
        intersections: Vec<IntersectionEntry>,
    ) -> Result<(), DocumentError> {
        if !self.is_active(scope) {
            return Ok(());
        }
        with_bridge(scope, |bridge| bridge.overlay_dirty = false);
        if !intersections.is_empty() {
            let dispatch = Local::new(scope, &self.queue_intersections);
            let entries = observer::intersection_entries(scope, intersections)
                .ok_or_else(|| setup("cannot encode intersection entries"))?;
            call(scope, dispatch, &[entries]).map_err(js_error)?;
        }
        let animation_events = with_bridge(scope, |bridge| bridge.engine.take_animation_events());
        if !animation_events.is_empty() {
            for event in animation_events {
                self.dispatch_animation_event(scope, event)?;
            }
            self.tasks.checkpoint_after_startup(scope);
        }
        let image_events = with_bridge(scope, |bridge| bridge.engine.take_image_events());
        if !image_events.is_empty() {
            for event in image_events {
                self.dispatch_image_result(scope, event.target, event.id, event.natural_size)?;
            }
            self.tasks.checkpoint_after_startup(scope);
            self.advance_startup(scope)?;
        }
        let (font_starts, font_completions) = with_bridge(scope, |bridge| {
            (
                bridge.engine.take_font_load_starts(),
                bridge.engine.take_font_completions(),
            )
        });
        for face in font_starts {
            self.dispatch_font_resource(scope, face, None)?;
        }
        if !font_completions.is_empty() {
            for completion in font_completions {
                self.dispatch_font_resource(scope, completion.face, Some(completion.result))?;
            }
            self.advance_startup(scope)?;
        }
        self.in_frame = false;
        self.request_frame_if_needed(scope);
        Ok(())
    }

    fn layout(&self, scope: &mut PinScope<'_, '_>) -> Result<(), DocumentError> {
        if !self.is_active(scope) {
            return Ok(());
        }
        frame_viewport::sync(scope)?;
        self.flush(scope)?;
        observer::apply_registrations(scope);
        with_bridge(scope, |bridge| {
            bridge.layout()?;
            bridge.dirty = false;
            Ok(())
        })
    }

    fn dispatch_animation_event(
        &self,
        scope: &mut PinScope<'_, '_>,
        event: AnimationEvent,
    ) -> Result<(), DocumentError> {
        let dispatch = Local::new(scope, &self.animation);
        let document = Local::new(scope, &self.document);
        let event =
            css::animation(scope, event).ok_or_else(|| setup("cannot encode animation event"))?;
        call(scope, dispatch, &[document.into(), event]).map_err(js_error)?;
        Ok(())
    }

    fn dispatch_font_resource(
        &self,
        scope: &mut PinScope<'_, '_>,
        face: FaceId,
        result: Option<Result<(), String>>,
    ) -> Result<(), DocumentError> {
        if matches!(result.as_ref(), Some(Ok(()))) {
            with_bridge(scope, |bridge| bridge.dirty = true);
        }
        let dispatch = Local::new(scope, &self.font_resource);
        let args = fonts::resource(scope, face, result.as_ref())
            .ok_or_else(|| setup("cannot encode font resource task"))?;
        call(scope, dispatch, &args).map_err(js_error)?;
        self.tasks.checkpoint_after_startup(scope);
        Ok(())
    }

    /// HTML's focus fixup rule, after layout and resize observers: a focused
    /// element that stopped being focusable is blurred. Blur handlers may
    /// change the DOM, so the frame lays out again when focus moved.
    fn run_focus_fixup(&self, scope: &mut PinScope<'_, '_>) -> Result<(), DocumentError> {
        let fixup = Local::new(scope, &self.focus_fixup);
        let document = Local::new(scope, &self.document);
        let moved = call(scope, fixup, &[document.into()]).map_err(js_error)?;
        if moved.is_true() {
            self.tasks.checkpoint_after_startup(scope);
            self.layout(scope)?;
        }
        Ok(())
    }

    fn deliver_resize_observers(
        &self,
        scope: &mut PinScope<'_, '_>,
    ) -> Result<ResizeDelivery, DocumentError> {
        let mut delivered = ResizeDelivery::default();
        while self.is_active(scope) {
            let depth = delivered.next_depth;
            let ResizeDelivery {
                entries,
                next_depth,
                skipped,
            } = with_bridge(scope, |bridge| bridge.engine.resize_entries(depth));
            if entries.is_empty() {
                delivered.skipped = skipped;
                break;
            }
            let dispatch = Local::new(scope, &self.deliver_resize);
            delivered.entries.extend(entries.iter().cloned());
            let entries = observer::resize_entries(scope, entries)
                .ok_or_else(|| setup("cannot encode resize entries"))?;
            call(scope, dispatch, &[entries]).map_err(js_error)?;
            self.tasks.checkpoint_after_startup(scope);
            self.layout(scope)?;
            if next_depth <= depth {
                delivered.skipped = true;
                break;
            }
            delivered.next_depth = next_depth;
        }
        if delivered.skipped {
            report_message(
                scope,
                "ResizeObserver loop completed with undelivered notifications.",
            );
            self.tasks.checkpoint_after_startup(scope);
        }
        Ok(delivered)
    }

    fn check_test_control(&self) -> Result<(), DocumentError> {
        if self.test_control {
            Ok(())
        } else {
            Err(DocumentError::TestControlDisabled)
        }
    }
}

fn execute_script(
    scope: &mut PinScope<'_, '_>,
    script: StartupScript,
) -> Option<Global<v8::Promise>> {
    let (pending, error) = {
        v8::tc_scope!(let scope, scope);
        let evaluation = loader::execute(
            scope,
            script.kind,
            script.node.raw(),
            &script.source,
            &script.base,
        );
        match evaluation {
            Some(value) => (
                value.map(|promise| {
                    promise.mark_as_handled();
                    Global::new(scope, promise)
                }),
                None,
            ),
            None => (
                None,
                scope.exception().map(|error| (error, scope.message())),
            ),
        }
    };
    if let Some((error, message)) = error {
        report(scope, error, message);
    }
    pending
}

fn report_message(scope: &mut PinScope<'_, '_>, message: &str) {
    if scope.is_execution_terminating() {
        return;
    }
    let (Some(text), Some(empty)) = (v8::String::new(scope, message), v8::String::new(scope, ""))
    else {
        return;
    };
    let error = v8::Exception::error(scope, text);
    let zero = v8::Integer::new_from_unsigned(scope, 0);
    let global = scope.get_current_context().global(scope);
    if let Some(host) =
        get(scope, global, "__oxreact").and_then(|host| Local::<Object>::try_from(host).ok())
        && let Ok(report) = function(scope, host, "reportScriptError")
    {
        // A failure of the runtime's own: `message` is its whole text.
        crate::errors::call_reporting(
            scope,
            report,
            &[error, empty.into(), zero.into(), zero.into(), text.into()],
        );
    }
}

fn report<'s>(
    scope: &mut PinScope<'s, '_>,
    error: Local<'s, Value>,
    message: Option<Local<'s, v8::Message>>,
) {
    crate::errors::report_caught(scope, error, message);
}

pub(crate) fn runtime_module<'s>(
    scope: &mut PinScope<'s, '_>,
    name: &'static str,
) -> Result<Local<'s, Object>, DocumentError> {
    v8::tc_scope!(let scope, scope);
    let module = loader::load(scope, Url::parse(name).unwrap())
        .ok_or_else(|| exception(scope.exception(), scope))?;
    let promise =
        loader::evaluate(scope, module).ok_or_else(|| exception(scope.exception(), scope))?;
    match promise.state() {
        v8::PromiseState::Fulfilled => {
            Local::try_from(module.get_module_namespace()).map_err(setup)
        }
        v8::PromiseState::Rejected => {
            let error = promise.result(scope);
            Err(setup(error.to_rust_string_lossy(scope)))
        }
        v8::PromiseState::Pending => Err(setup(
            "oxreact-dom runtime module must evaluate synchronously",
        )),
    }
}

fn document_base_changed(
    scope: &mut PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _: v8::ReturnValue<'_>,
) {
    if let Some(url) = crate::bindings::string(scope, args.get(0)) {
        with_bridge(scope, |b| {
            b.dirty |= b.engine.set_document_fallback_base(&url)
        });
    }
}

fn document_url_changed(
    scope: &mut PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _: v8::ReturnValue<'_>,
) {
    if let Some(url) = crate::bindings::string(scope, args.get(0)) {
        oxreact_native::crash::update_window_url(&url);
    }
}

fn set_viewport(
    scope: &mut PinScope<'_, '_>,
    global: Local<'_, Object>,
    viewport: Viewport,
) -> Result<(), DocumentError> {
    for (name, value) in [
        ("innerWidth", viewport.css.width.into()),
        ("innerHeight", viewport.css.height.into()),
        ("devicePixelRatio", viewport.scale),
    ] {
        if frame_viewport::is_embedded(scope) && name != "devicePixelRatio" {
            continue;
        }
        let value = v8::Number::new(scope, value);
        set(scope, global, name, value.into())
            .ok_or_else(|| setup("could not install viewport"))?;
    }
    Ok(())
}

fn function<'s>(
    scope: &mut PinScope<'s, '_>,
    object: Local<'_, Object>,
    name: &str,
) -> Result<Local<'s, Function>, DocumentError> {
    get(scope, object, name)
        .and_then(|value| Local::try_from(value).ok())
        .ok_or_else(|| setup(format!("missing function {name}")))
}

pub(crate) fn millis(instant: Instant, origin: Instant) -> f64 {
    instant.saturating_duration_since(origin).as_secs_f64() * 1000.0
}

fn setup(error: impl fmt::Display) -> DocumentError {
    DocumentError::Setup(error.to_string())
}

fn js_error(error: impl fmt::Display) -> DocumentError {
    DocumentError::JavaScript(error.to_string())
}

fn exception(value: Option<Local<'_, Value>>, scope: &mut PinScope<'_, '_>) -> DocumentError {
    js_error(value.map_or_else(
        || "execution stopped".into(),
        |exception| exception.to_rust_string_lossy(scope),
    ))
}
