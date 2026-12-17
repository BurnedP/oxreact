// SPDX-License-Identifier: MIT
//! Document-to-render types: frames, ticks, viewports and resources.

use std::{
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicU64, Ordering},
        mpsc,
    },
    time::Instant,
};

use crate::{
    DocumentId, DocumentNode, NodeId, Point, Size,
    fragment::{FragmentTree, MirrorRead},
};

/// Inverse viewport transforms from the presentation that supplied an input hit.
pub trait InputCoordinates: fmt::Debug + Send + Sync {
    fn document_point(&self, document: DocumentId, window: Point) -> Option<Point>;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub css: Size,
    pub device: [u32; 2],
    pub scale: f64,
    pub epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameTick {
    pub sequence: u64,
    pub vsync: Instant,
    pub present_at: Instant,
    pub commit_deadline: Instant,
    pub viewport: Viewport,
}

/// A coalesced frame request. The host can retain these bits until its tick.
/// CaretBlink needs presentation; all other reasons interrupt idle waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameRequest {
    CaretBlink = 1,
    Work = 2,
    Observer = 4,
    Invalidation = 8,
    Scroll = 16,
    Animation = 32,
    AnimationFrame = 64,
    Mutation = 128,
}

/// Coalesces document redraw requests until the next tick begins.
#[derive(Clone)]
pub struct FrameDemand(Arc<Demand>);

struct Demand {
    requested: AtomicU8,
    redraw: Box<dyn Fn(FrameRequest) + Send + Sync>,
}

impl FrameDemand {
    pub fn new(redraw: impl Fn() + Send + Sync + 'static) -> Self {
        Self::with_reason(move |_| redraw())
    }

    pub fn with_reason(redraw: impl Fn(FrameRequest) + Send + Sync + 'static) -> Self {
        Self(Arc::new(Demand {
            requested: AtomicU8::new(0),
            redraw: Box::new(redraw),
        }))
    }

    pub fn request_frame(&self) {
        self.request(FrameRequest::Work);
    }

    pub fn request(&self, reason: FrameRequest) {
        // Publish the first work source, including an upgrade from a blink.
        // Further sources in the same tick do not need another wake.
        let priority = if reason == FrameRequest::CaretBlink {
            1
        } else {
            2
        };
        if self.0.requested.fetch_max(priority, Ordering::AcqRel) < priority {
            (self.0.redraw)(reason);
        }
    }

    pub fn begin_tick(&self) {
        self.0.requested.store(0, Ordering::Release);
    }
}

impl Default for FrameDemand {
    fn default() -> Self {
        Self::new(|| {})
    }
}

impl fmt::Debug for FrameDemand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameDemand")
            .field("requested", &self.0.requested.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameId(pub u64);

/// Identifies a presentation outside its window's local render pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowFrameId {
    pub window: crate::host::AppWindowId,
    pub frame: FrameId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaintError {
    MissingFragment(u64),
    InvalidFragment(u64),
    FrameIdExhausted,
}

impl fmt::Display for PaintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingFragment(id) => write!(f, "fragment {} is missing", id),
            Self::InvalidFragment(id) => write!(f, "fragment {} has invalid tree links", id),
            Self::FrameIdExhausted => f.write_str("the frame ID sequence is exhausted"),
        }
    }
}

impl std::error::Error for PaintError {}

/// Description of an active in-page drag image.
///
/// `target` identifies the dragged element in its owning document; `hotspot` is
/// the offset from that element's top-left corner to the pointer in the owning
/// document's CSS pixels; `pointer` is the current pointer position in window
/// viewport CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DragImageSpec {
    pub target: DocumentNode,
    pub hotspot: Point,
    pub pointer: Point,
    pub dpr: f64,
}

/// Resource fallback for a detached `<img>` or `<canvas>` passed to `DataTransfer.setDragImage`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DragImageFallback {
    Image {
        document: DocumentId,
        key: ImageKey,
        size: Size,
    },
    Canvas {
        id: DocumentNode,
        size: Size,
    },
}

/// Focus sampled on the document thread after rendering callbacks, for one window commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameFocus {
    pub active_document: DocumentId,
    /// Native window activation. The focused document is retained while inactive.
    pub window_active: bool,
}

impl Default for FrameFocus {
    fn default() -> Self {
        Self {
            active_document: DocumentId::ROOT,
            window_active: true,
        }
    }
}

/// An active iframe generation and its layout snapshot at the window commit.
pub struct EmbeddedDocument<'a> {
    pub id: DocumentId,
    pub owner: crate::DocumentNode,
    pub fragments: &'a FragmentTree,
    pub mirror: &'a dyn MirrorRead,
}

impl fmt::Debug for EmbeddedDocument<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmbeddedDocument")
            .field("id", &self.id)
            .field("owner", &self.owner)
            .field("generation", &self.fragments.generation)
            .finish_non_exhaustive()
    }
}

/// Additional documents painted in one window presentation. Iframes paint
/// at their DOM owners. The private menu paints last in window coordinates.
#[derive(Clone, Copy, Default, Debug)]
pub struct WindowDocuments<'a> {
    pub children: &'a [EmbeddedDocument<'a>],
    pub menu: Option<MenuSnapshot<'a>>,
}

#[derive(Clone, Copy)]
pub struct MenuSnapshot<'a> {
    pub active: bool,
    pub id: DocumentId,
    pub fragments: &'a FragmentTree,
    pub mirror: &'a dyn MirrorRead,
    /// App viewport below the measured bar, in window CSS pixels.
    pub app_viewport: crate::Rect,
}

impl fmt::Debug for MenuSnapshot<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MenuSnapshot")
            .field("id", &self.id)
            .field("app_viewport", &self.app_viewport)
            .finish_non_exhaustive()
    }
}

/// Document-thread paint hooks. Only the render-side crates see the resulting frame.
pub trait FramePainter {
    fn document_id(&self) -> DocumentId {
        DocumentId::ROOT
    }

    /// Map window CSS coordinates into this document using its presented transform.
    fn presented_document_point(&self, _window: Point) -> Option<Point> {
        None
    }

    fn commit(
        &mut self,
        tick: &FrameTick,
        fragments: &FragmentTree,
        mirror: &dyn MirrorRead,
    ) -> Result<FrameId, PaintError>;

    fn commit_documents(
        &mut self,
        tick: &FrameTick,
        fragments: &FragmentTree,
        mirror: &dyn MirrorRead,
        _documents: WindowDocuments<'_>,
        _focus: FrameFocus,
    ) -> Result<FrameId, PaintError> {
        self.commit(tick, fragments, mirror)
    }

    /// The next document-thread wake needed for a visible insertion caret.
    fn next_caret_blink(&self) -> Option<Instant> {
        None
    }

    /// Suspend while the native window is hidden; restart on activation.
    fn reset_caret_blink(&mut self, _visible: bool) {}

    fn hit_test(
        &self,
        fragments: &FragmentTree,
        mirror: &dyn MirrorRead,
        point: Point,
    ) -> Option<NodeId>;

    /// Every element under the point, topmost first (`elementsFromPoint`).
    /// Elements with `pointer-events: none` are not listed.
    fn hit_test_all(
        &self,
        fragments: &FragmentTree,
        mirror: &dyn MirrorRead,
        point: Point,
    ) -> Vec<NodeId>;

    /// Snapshot or clear the active in-page drag image overlay.
    fn set_drag_image(
        &mut self,
        _fragments: &FragmentTree,
        _mirror: &dyn MirrorRead,
        _spec: Option<DragImageSpec>,
        _fallback: Option<DragImageFallback>,
    ) {
    }

    /// Update the pointer position of the active drag image overlay, in viewport CSS pixels.
    fn move_drag_image(&mut self, _pointer: Point) {}
}

/// A position in the ordered resource stream. Zero denotes an empty prefix.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ResourceSeq(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FontInstanceId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub font: FontInstanceId,
    pub glyph_id: u32,
    /// X and Y offsets in quarter raster pixels within the anchor pixel.
    pub phase: [u8; 2],
    pub scale: u32,
}

impl GlyphKey {
    /// Raster DPR in units of 1/1024. The phase is one of four bins per axis
    /// within the containing device pixel, including at negative positions.
    pub fn for_position(font: FontInstanceId, glyph_id: u32, point: Point, dpr: f64) -> Self {
        let scale = ((dpr * 1024.0).round() as u32).max(1);
        let phase = [point.x, point.y].map(|coordinate| {
            let device = f64::from(coordinate) * f64::from(scale) / 1024.0;
            ((device - device.floor()) * 4.0) as u8
        });
        Self {
            font,
            glyph_id,
            phase,
            scale,
        }
    }

    pub fn raster_scale(self) -> f32 {
        self.scale as f32 / 1024.0
    }

    /// Unshifted device-pixel anchor. The bitmap raster incorporates the phase.
    pub fn device_origin(self, point: Point) -> [f32; 2] {
        let dpr = f64::from(self.scale) / 1024.0;
        [point.x, point.y].map(|coordinate| (f64::from(coordinate) * dpr).floor() as f32)
    }
}

/// An immutable, generation-qualified decoded image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageKey(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GradientKey(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResourceKey {
    Glyph(GlyphKey),
    Image(ImageKey),
    Gradient(GradientKey),
    Canvas(NodeId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitmapFormat {
    R8Coverage,
    Rgba8SrgbPremultiplied,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bitmap {
    pub size: [u32; 2],
    /// Bytes per row. Rows are top down and may include trailing padding.
    pub stride: u32,
    pub format: BitmapFormat,
    pub pixels: Arc<[u8]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceUpdate {
    /// Stop using the document at this prefix. Earlier frames retain their versions.
    RetireDocument,
    /// An immutable font instance used by shaped Canvas 2D runs. Publish
    /// it before the first canvas submission that references its ID.
    PutFont {
        id: FontInstanceId,
        bytes: Arc<[u8]>,
        index: u32,
        size_bits: u32,
        coords: Arc<[i16]>,
    },
    PutGlyph {
        key: GlyphKey,
        bitmap: Bitmap,
        /// Bitmap origin measured rightward and upward from the device-pixel anchor.
        bearing: [i32; 2],
    },
    PutImage {
        key: ImageKey,
        bitmap: Bitmap,
    },
    PutGradient {
        key: GradientKey,
        ramp: Bitmap,
    },
    Free {
        key: ResourceKey,
    },
    ResizeCanvas {
        id: NodeId,
        size: [u32; 2],
    },
    SubmitCanvas {
        id: NodeId,
        stream: Arc<[u8]>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceMessage {
    pub document: DocumentId,
    pub seq: ResourceSeq,
    pub update: ResourceUpdate,
    /// The stream's watermark was read after the previous message was sent,
    /// so a frame or a readback may show the prefix that ends just before
    /// this message. The render thread may defer and merge canvas rasters
    /// only between two such boundaries.
    pub boundary: bool,
}

/// Clones share one ordered stream. The document thread sends worker
/// results through this stream before committing a dependent frame.
#[derive(Clone, Debug)]
pub struct ResourceSender(Arc<DocumentResources>);

#[derive(Debug)]
struct DocumentResources {
    document: DocumentId,
    stream: Arc<ResourceStream>,
}

#[derive(Debug)]
struct ResourceStream {
    sender: mpsc::Sender<ResourceMessage>,
    state: Mutex<StreamState>,
}

#[derive(Debug, Default)]
struct StreamState {
    seq: ResourceSeq,
    last_document: u64,
    /// The watermark was read since the last message was sent.
    observed: bool,
}

impl Drop for DocumentResources {
    fn drop(&mut self) {
        if self.document != DocumentId::ROOT {
            let _ = self
                .stream
                .send(self.document, ResourceUpdate::RetireDocument);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceSendError {
    Disconnected,
    SequenceExhausted,
}

impl fmt::Display for ResourceSendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disconnected => "the render resource receiver has disconnected",
            Self::SequenceExhausted => "the render resource sequence is exhausted",
        })
    }
}

impl std::error::Error for ResourceSendError {}

pub fn resource_channel() -> (ResourceSender, mpsc::Receiver<ResourceMessage>) {
    let (sender, receiver) = mpsc::channel();
    (ResourceSender::root(sender), receiver)
}

impl ResourceStream {
    fn send(
        &self,
        document: DocumentId,
        update: ResourceUpdate,
    ) -> Result<ResourceSeq, ResourceSendError> {
        let mut state = self.state.lock().expect("resource sequence lock poisoned");
        let seq = ResourceSeq(
            state
                .seq
                .0
                .checked_add(1)
                .ok_or(ResourceSendError::SequenceExhausted)?,
        );
        self.sender
            .send(ResourceMessage {
                document,
                seq,
                update,
                boundary: state.observed,
            })
            .map_err(|_| ResourceSendError::Disconnected)?;
        state.seq = seq;
        state.observed = false;
        Ok(seq)
    }
}

impl ResourceSender {
    fn root(sender: mpsc::Sender<ResourceMessage>) -> Self {
        Self(Arc::new(DocumentResources {
            document: DocumentId::ROOT,
            stream: Arc::new(ResourceStream {
                sender,
                state: Default::default(),
            }),
        }))
    }

    /// Allocate a fresh resource owner on the same ordered window queue.
    pub fn child_document(&self) -> Result<Self, ResourceSendError> {
        let stream = &self.0.stream;
        let mut state = stream
            .state
            .lock()
            .expect("resource sequence lock poisoned");
        state.last_document = state
            .last_document
            .checked_add(1)
            .ok_or(ResourceSendError::SequenceExhausted)?;
        Ok(Self(Arc::new(DocumentResources {
            document: DocumentId(state.last_document),
            stream: stream.clone(),
        })))
    }

    pub fn document(&self) -> DocumentId {
        self.0.document
    }

    pub fn send(&self, update: ResourceUpdate) -> Result<ResourceSeq, ResourceSendError> {
        self.0.stream.send(self.document(), update)
    }

    /// The last sequence number sent. Every prefix a frame or a readback
    /// names comes from here, so reading it also marks the next message as a
    /// boundary ([`ResourceMessage::boundary`]).
    pub fn watermark(&self) -> ResourceSeq {
        let mut state = self
            .0
            .stream
            .state
            .lock()
            .expect("resource sequence lock poisoned");
        state.observed = true;
        state.seq
    }
}

/// The developer overlays a window can draw over its content. They are a
/// debugging aid: nothing here reaches the page, the display list, hit testing
/// or damage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DebugOverlays(u8);

impl DebugOverlays {
    pub const NONE: Self = Self(0);
    /// The CSS box model of the hovered element.
    pub const LAYOUT: Self = Self(1);
    /// An outline of every fragment's border box.
    pub const LAYOUT_ALL: Self = Self(1 << 1);
    /// The rects each frame damaged, fading out.
    pub const PAINT_FLASH: Self = Self(1 << 2);
    /// Scroll frames and effect groups.
    pub const LAYERS: Self = Self(1 << 3);
    /// The tile grid and the tiles re-rastered this frame.
    pub const TILES: Self = Self(1 << 4);
    /// How many times each pixel was drawn.
    pub const OVERDRAW: Self = Self(1 << 5);
    /// The glyph and image atlas pages.
    pub const ATLAS: Self = Self(1 << 6);
    pub const ALL: Self = Self(0x7f);

    /// Every overlay with its name, in the order the keyboard chord numbers
    /// them: the chord's digit `n` toggles entry `n - 1`.
    pub const NAMED: [(&'static str, Self); 7] = [
        ("layout", Self::LAYOUT),
        ("layout-all", Self::LAYOUT_ALL),
        ("paint-flash", Self::PAINT_FLASH),
        ("layers", Self::LAYERS),
        ("tiles", Self::TILES),
        ("overdraw", Self::OVERDRAW),
        ("atlas", Self::ATLAS),
    ];

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub const fn toggled(self, other: Self) -> Self {
        Self(self.0 ^ other.0)
    }

    /// Parses a comma list such as `layout,tiles`. `all` and `none` are
    /// accepted as whole values, the empty string is `none`, and an unknown
    /// name is an error that lists the valid ones.
    pub fn parse(text: &str) -> Result<Self, ParseDebugOverlaysError> {
        let text = text.trim();
        match text {
            "" | "none" => return Ok(Self::NONE),
            "all" => return Ok(Self::ALL),
            _ => {}
        }
        let mut mask = Self::NONE;
        for name in text.split(',').map(str::trim) {
            let Some((_, overlay)) = Self::NAMED.iter().find(|(known, _)| *known == name) else {
                return Err(ParseDebugOverlaysError(name.to_owned()));
            };
            mask = mask.union(*overlay);
        }
        Ok(mask)
    }

    /// The names of the overlays that are on, in chord order.
    pub fn names(self) -> impl Iterator<Item = &'static str> {
        Self::NAMED
            .into_iter()
            .filter(move |(_, overlay)| self.contains(*overlay))
            .map(|(name, _)| name)
    }
}

impl fmt::Display for DebugOverlays {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("none");
        }
        for (index, name) in self.names().enumerate() {
            if index > 0 {
                f.write_str(",")?;
            }
            f.write_str(name)?;
        }
        Ok(())
    }
}

impl std::str::FromStr for DebugOverlays {
    type Err = ParseDebugOverlaysError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

/// An overlay name that is not one of [`DebugOverlays::NAMED`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseDebugOverlaysError(String);

impl fmt::Display for ParseDebugOverlaysError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown overlay `{}`; use a comma list of {}, or all or none",
            self.0,
            DebugOverlays::NAMED.map(|(name, _)| name).join(", ")
        )
    }
}

impl std::error::Error for ParseDebugOverlaysError {}

/// The overlays a window currently shows, shared between the host that
/// changes them and the threads that draw them. Reading is one relaxed atomic
/// load; every change bumps a generation so a consumer that caches work can
/// tell the mask moved.
#[derive(Debug, Default)]
pub struct DebugOverlayState {
    mask: AtomicU8,
    generation: AtomicU64,
}

impl DebugOverlayState {
    pub fn new(initial: DebugOverlays) -> Self {
        Self {
            mask: AtomicU8::new(initial.bits()),
            generation: AtomicU64::new(0),
        }
    }

    pub fn get(&self) -> DebugOverlays {
        DebugOverlays(self.mask.load(Ordering::Relaxed))
    }

    /// The mask and the number of changes made so far.
    pub fn snapshot(&self) -> (DebugOverlays, u64) {
        // The generation is bumped after the mask, so a reader that sees a
        // generation also sees that mask or a later one.
        let generation = self.generation.load(Ordering::Acquire);
        (self.get(), generation)
    }

    /// Sets the mask; returns whether it changed.
    pub fn set(&self, mask: DebugOverlays) -> bool {
        let previous = self.mask.swap(mask.bits(), Ordering::Relaxed);
        if previous == mask.bits() {
            return false;
        }
        self.generation.fetch_add(1, Ordering::Release);
        true
    }

    /// Flips the given overlays; returns the new mask.
    pub fn toggle(&self, overlays: DebugOverlays) -> DebugOverlays {
        let previous = self.mask.fetch_xor(overlays.bits(), Ordering::Relaxed);
        self.generation.fetch_add(1, Ordering::Release);
        DebugOverlays(previous ^ overlays.bits())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_resources_retire_once_after_the_last_sender_in_queue_order() {
        let (root, incoming) = resource_channel();
        let child = root.child_document().unwrap();
        let last = child.clone();
        let sibling = root.child_document().unwrap();
        let id = child.document();
        let update = ResourceUpdate::ResizeCanvas {
            id: NodeId::from_raw(7),
            size: [2, 3],
        };
        child.send(update.clone()).unwrap();
        drop(child);
        sibling.send(update).unwrap();
        drop(last);
        let messages: Vec<_> = incoming.try_iter().collect();
        assert_eq!(
            messages
                .iter()
                .map(|m| (m.document, m.seq.0))
                .collect::<Vec<_>>(),
            [(id, 1), (sibling.document(), 2), (id, 3)]
        );
        assert_eq!(messages[2].update, ResourceUpdate::RetireDocument);
        assert_ne!(id, sibling.document());
        assert_eq!(root.watermark(), ResourceSeq(3));
    }

    #[test]
    fn a_watermark_read_marks_only_the_next_message_as_a_boundary() {
        let (sender, receiver) = resource_channel();
        let child = sender.child_document().unwrap();
        let update = || ResourceUpdate::ResizeCanvas {
            id: NodeId::from_raw(7),
            size: [2, 3],
        };
        sender.send(update()).unwrap();
        sender.send(update()).unwrap();
        assert_eq!(sender.watermark(), ResourceSeq(2));
        // Documents share one stream: a read through either marks it.
        child.send(update()).unwrap();
        sender.send(update()).unwrap();
        assert_eq!(child.watermark(), ResourceSeq(4));
        assert_eq!(child.watermark(), ResourceSeq(4));
        sender.send(update()).unwrap();
        let boundaries: Vec<_> = receiver.try_iter().map(|m| m.boundary).collect();
        assert_eq!(boundaries, [false, false, true, false, true]);
    }

    #[test]
    fn glyph_keys_share_device_phase_and_an_integer_raster_anchor() {
        let point = Point { x: -1.0, y: 4.5 };
        let key = GlyphKey::for_position(FontInstanceId(17), 9, point, 1.5);
        assert_eq!(key.raster_scale(), 1.5);
        assert_eq!(key.phase, [2, 3]);
        assert_eq!(key.device_origin(point), [-2.0, 6.0]);
        assert_eq!(
            key,
            GlyphKey::for_position(FontInstanceId(17), 9, Point { x: 1.0, y: 6.5 }, 1.5),
        );
    }

    #[test]
    fn resource_sequence_follows_queue_order_and_publishes_only_success() {
        let (sender, receiver) = resource_channel();
        assert_eq!(sender.watermark(), ResourceSeq(0));
        std::thread::scope(|scope| {
            for generation in [0, 1] {
                let sender = sender.clone();
                scope.spawn(move || {
                    let id = NodeId::new(1, generation).unwrap();
                    for _ in 0..10 {
                        sender
                            .send(ResourceUpdate::ResizeCanvas { id, size: [10, 20] })
                            .unwrap();
                    }
                });
            }
        });
        for i in 1..=20 {
            assert_eq!(receiver.try_recv().unwrap().seq, ResourceSeq(i));
        }
        assert_eq!(sender.watermark(), ResourceSeq(20));

        drop(receiver);
        assert_eq!(
            sender.send(ResourceUpdate::Free {
                key: ResourceKey::Image(ImageKey(1))
            }),
            Err(ResourceSendError::Disconnected),
        );
        assert_eq!(sender.watermark(), ResourceSeq(20));
    }

    #[test]
    fn debug_overlays_parse_display_and_round_trip() {
        assert_eq!(DebugOverlays::parse("").unwrap(), DebugOverlays::NONE);
        assert_eq!(DebugOverlays::parse("none").unwrap(), DebugOverlays::NONE);
        assert_eq!(DebugOverlays::parse("all").unwrap(), DebugOverlays::ALL);
        let mask = DebugOverlays::parse(" tiles , layout ").unwrap();
        assert_eq!(mask, DebugOverlays::LAYOUT.union(DebugOverlays::TILES));
        // Display is in chord order and parses back to the same mask.
        assert_eq!(mask.to_string(), "layout,tiles");
        assert_eq!(mask.to_string().parse::<DebugOverlays>().unwrap(), mask);
        assert_eq!(DebugOverlays::NONE.to_string(), "none");
        for (name, overlay) in DebugOverlays::NAMED {
            assert_eq!(DebugOverlays::parse(name).unwrap(), overlay);
            assert_eq!(overlay.to_string(), name);
            assert_eq!(overlay.bits().count_ones(), 1, "{name} is one bit");
        }
        assert_eq!(
            DebugOverlays::ALL
                .to_string()
                .parse::<DebugOverlays>()
                .unwrap(),
            DebugOverlays::ALL
        );
        assert_eq!(
            DebugOverlays::NAMED
                .iter()
                .fold(DebugOverlays::NONE, |all, (_, o)| all.union(*o)),
            DebugOverlays::ALL
        );
    }

    #[test]
    fn debug_overlays_reject_unknown_names_and_say_which() {
        for bad in [
            "layuot",
            "layout,",
            "layout,,tiles",
            "all,layout",
            "None",
            "layout tiles",
        ] {
            let error = DebugOverlays::parse(bad).unwrap_err().to_string();
            assert!(error.contains("unknown overlay"), "{bad}: {error}");
            assert!(
                error.contains("paint-flash"),
                "the message lists the valid names: {error}"
            );
        }
        assert!(
            DebugOverlays::parse("layuot")
                .unwrap_err()
                .to_string()
                .contains("`layuot`")
        );
    }

    #[test]
    fn debug_overlay_state_counts_only_real_changes() {
        let state = DebugOverlayState::default();
        assert_eq!(state.snapshot(), (DebugOverlays::NONE, 0));
        assert!(
            !state.set(DebugOverlays::NONE),
            "setting the same mask is not a change"
        );
        assert!(state.set(DebugOverlays::TILES));
        assert_eq!(state.snapshot(), (DebugOverlays::TILES, 1));
        assert!(!state.set(DebugOverlays::TILES));
        assert_eq!(
            state.toggle(DebugOverlays::LAYOUT),
            DebugOverlays::TILES.union(DebugOverlays::LAYOUT)
        );
        assert_eq!(state.toggle(DebugOverlays::TILES), DebugOverlays::LAYOUT);
        assert_eq!(state.snapshot(), (DebugOverlays::LAYOUT, 3));
        assert_eq!(
            DebugOverlayState::new(DebugOverlays::ATLAS).get(),
            DebugOverlays::ATLAS
        );
    }
}
