// SPDX-License-Identifier: MIT

mod deferred;
mod residency;

pub use self::residency::CanvasMemoryStats;

use std::{
    collections::HashMap,
    sync::{Arc, mpsc},
};

use guillotiere::{AllocId, AtlasAllocator, size2};
use oxreact_types::{
    DocumentId, NodeId,
    render::{
        Bitmap, BitmapFormat, FontInstanceId, ImageKey, ResourceKey, ResourceMessage, ResourceSeq,
        ResourceUpdate,
    },
};
use wgpu::util::StagingBelt;

use self::deferred::{Base, Chain, Deferred};
use self::residency::{Offloaded, bitmap_bytes};
use super::{
    canvas_memory::{CanvasKey, CanvasMemory, Pool},
    effects::Effects,
};
use crate::{
    Error, extent,
    scope::{self, Failure, Next},
    timing,
};

#[derive(Clone, Debug)]
pub(super) struct Placement {
    texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub rect: [u32; 4],
    slot: Option<(usize, AllocId)>,
}

struct Page {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    allocator: AtlasAllocator,
    format: wgpu::TextureFormat,
    side: u32,
}

#[derive(Debug)]
pub(super) struct Resource {
    pub levels: Vec<Placement>,
    pub bearing: [i32; 2],
    pub coverage: bool,
    born: ResourceSeq,
    freed: Option<ResourceSeq>,
    /// A canvas version whose bitmap is not on the GPU. `levels` is empty
    /// while it is set, and the next use puts the bitmap back.
    offloaded: Option<Offloaded>,
    /// A canvas version whose texture its deferred raster has not filled
    /// yet (`deferred.rs`). Never set outside a drain.
    deferred: bool,
}

impl Resource {
    /// Whether any level lives in a shared atlas page rather than its own
    /// texture.
    fn owns_slot(&self) -> bool {
        self.levels.iter().any(|level| level.slot.is_some())
    }
}

/// Size of the staging belt's chunks, and the largest upload that goes through
/// it. A staging belt keeps every chunk it ever grew for the life of the
/// window, and a chunk is as large as the biggest upload it served, so one
/// large image would leave its full size mapped. Larger uploads go through
/// `Queue::write_texture`, whose staging memory wgpu frees after the
/// submission.
const BELT_CHUNK: u64 = 1024 * 1024;

pub(super) struct Resources {
    watermark: ResourceSeq,
    floor: ResourceSeq,
    entries: HashMap<(DocumentId, ResourceKey), Resource>,
    fonts: HashMap<(DocumentId, FontInstanceId), oxreact_canvas::Font>,
    canvases: HashMap<(DocumentId, NodeId), Vec<Resource>>,
    canvas_states: HashMap<(DocumentId, NodeId), oxreact_canvas::Context>,
    pages: Vec<Option<Page>>,
    belt: StagingBelt,
    /// Canvas failures for the page's console, oldest first.
    warnings: Vec<String>,
    /// Canvas bytes on the GPU and the order canvases were used in.
    memory: CanvasMemory,
    /// Canvas versions whose last raster waits for the end of the drain.
    deferred: Vec<Deferred>,
}

/// One atlas page as the atlas overlay shows it.
pub(super) struct AtlasPage {
    pub view: wgpu::TextureView,
    /// An R8 glyph coverage page rather than a colour page.
    pub coverage: bool,
    /// The fraction of the page's area that is allocated.
    pub used: f32,
}

impl Resources {
    pub fn atlas_pages(&self) -> Vec<AtlasPage> {
        self.pages
            .iter()
            .flatten()
            .map(|page| {
                let mut allocated = 0u64;
                page.allocator.for_each_allocated_rectangle(|_, rectangle| {
                    let size = rectangle.size();
                    allocated += size.width.max(0) as u64 * size.height.max(0) as u64;
                });
                AtlasPage {
                    view: page.view.clone(),
                    coverage: page.format == wgpu::TextureFormat::R8Unorm,
                    used: (allocated as f64 / (f64::from(page.side).powi(2))) as f32,
                }
            })
            .collect()
    }

    pub fn new(device: &wgpu::Device, pool: Arc<Pool>) -> Self {
        Self {
            watermark: ResourceSeq(0),
            floor: ResourceSeq(0),
            entries: HashMap::new(),
            fonts: HashMap::new(),
            canvases: HashMap::new(),
            canvas_states: HashMap::new(),
            pages: Vec::new(),
            belt: StagingBelt::new(device.clone(), BELT_CHUNK),
            warnings: Vec::new(),
            memory: CanvasMemory::new(pool),
            deferred: Vec::new(),
        }
    }

    pub fn watermark(&self) -> ResourceSeq {
        self.watermark
    }

    pub fn texture_bytes(&self) -> u64 {
        let atlases: u64 = self
            .pages
            .iter()
            .flatten()
            .map(|page| {
                let bytes = if page.format == wgpu::TextureFormat::R8Unorm {
                    1
                } else {
                    4
                };
                u64::from(page.side).pow(2) * bytes
            })
            .sum();
        atlases
            + self
                .entries
                .values()
                .chain(self.canvases.values().flatten())
                .map(|resource| {
                    let bytes = if resource.coverage { 1 } else { 4 };
                    resource
                        .levels
                        .iter()
                        .filter(|level| level.slot.is_none())
                        .map(|level| u64::from(level.rect[2]) * u64::from(level.rect[3]) * bytes)
                        .sum::<u64>()
                })
                .sum::<u64>()
    }

    pub fn verify_prefix(&self, prefix: ResourceSeq) -> Result<(), Error> {
        if prefix < self.floor || prefix > self.watermark {
            return Err(format!(
                "frame resource prefix {} is outside {}..={}",
                prefix.0, self.floor.0, self.watermark.0
            )
            .into());
        }
        Ok(())
    }

    pub fn get(
        &self,
        document: DocumentId,
        key: ResourceKey,
        prefix: ResourceSeq,
    ) -> Result<&Resource, Error> {
        self.entries
            .get(&(document, key))
            .filter(|value| value.born <= prefix && value.freed.is_none_or(|seq| prefix < seq))
            .ok_or_else(|| format!("missing render resource {key:?} at prefix {}", prefix.0).into())
    }

    pub fn canvas(
        &self,
        document: DocumentId,
        id: NodeId,
        prefix: ResourceSeq,
    ) -> Option<&Resource> {
        self.canvases
            .get(&(document, id))?
            .iter()
            .rev()
            .find(|version| version.born <= prefix && version.freed.is_none_or(|seq| prefix < seq))
    }

    pub fn canvas_bitmap(
        &self,
        document: DocumentId,
        id: NodeId,
        prefix: ResourceSeq,
    ) -> Option<&wgpu::Texture> {
        self.canvas(document, id, prefix)?
            .levels
            .first()
            .map(|item| &item.texture)
    }

    pub fn drain(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        effects: &Effects,
        canvas: &mut oxreact_canvas::Renderer,
        receiver: &mpsc::Receiver<ResourceMessage>,
    ) -> Result<ResourceSeq, Error> {
        self.apply(device, queue, effects, canvas, receiver.try_iter())
    }

    pub fn apply(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        effects: &Effects,
        canvas: &mut oxreact_canvas::Renderer,
        messages: impl IntoIterator<Item = ResourceMessage>,
    ) -> Result<ResourceSeq, Error> {
        let _drain = timing::span(timing::Stage::Drain);
        let mut encoder = None;
        let result = messages.into_iter().try_for_each(|message| {
            self.apply_one(device, queue, effects, canvas, &mut encoder, message)
        });
        self.flush_uploads(queue, &mut encoder);
        // Frames and readbacks see the drained prefix: every raster runs.
        let flushed = self.flush_deferred(device, queue, effects, canvas);
        let result = result.and(flushed);
        // Each drain is one step of the canvas use clock; a frame's own
        // canvases are touched after it, in the next step.
        self.memory.end_frame();
        result.map(|()| self.watermark)
    }

    fn flush_uploads(&mut self, queue: &wgpu::Queue, encoder: &mut Option<wgpu::CommandEncoder>) {
        if let Some(encoder) = encoder.take() {
            let _upload = timing::span(timing::Stage::Upload);
            self.belt.finish();
            queue.submit([encoder.finish()]);
            self.belt.recall();
        }
    }

    fn apply_one(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        effects: &Effects,
        canvas: &mut oxreact_canvas::Renderer,
        encoder: &mut Option<wgpu::CommandEncoder>,
        message: ResourceMessage,
    ) -> Result<(), Error> {
        let ResourceMessage {
            document,
            seq,
            update,
            boundary,
        } = message;
        if self.watermark.0.checked_add(1) != Some(seq.0) {
            return Err(format!(
                "resource queue gap after {}, received {}",
                self.watermark.0, seq.0
            )
            .into());
        }
        let flushed = if boundary || matches!(update, ResourceUpdate::RetireDocument) {
            // A frame or readback may name the prefix before this message.
            self.flush_uploads(queue, encoder);
            self.flush_deferred(device, queue, effects, canvas)
        } else {
            Ok(())
        };
        // A failed flush still applies the message, so the queue has no gap.
        let applied = self.apply_update(
            device,
            queue,
            effects,
            canvas,
            encoder,
            (document, seq, update),
        );
        applied.and(flushed)
    }

    fn apply_update(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        effects: &Effects,
        canvas: &mut oxreact_canvas::Renderer,
        encoder: &mut Option<wgpu::CommandEncoder>,
        (document, seq, update): (DocumentId, ResourceSeq, ResourceUpdate),
    ) -> Result<(), Error> {
        let (key, bitmap, bearing) = match update {
            ResourceUpdate::RetireDocument => {
                for ((owner, _), resource) in &mut self.entries {
                    if *owner == document {
                        resource.freed.get_or_insert(seq);
                    }
                }
                for ((owner, _), versions) in &mut self.canvases {
                    if *owner == document
                        && let Some(latest) = versions.last_mut()
                    {
                        latest.freed.get_or_insert(seq);
                    }
                }
                self.canvas_states
                    .retain(|(owner, _), _| *owner != document);
                self.fonts.retain(|(owner, _), _| *owner != document);
                canvas.retire_document(document);
                self.watermark = seq;
                return Ok(());
            }
            ResourceUpdate::PutFont {
                id,
                bytes,
                index,
                size_bits,
                coords,
            } => {
                if self.fonts.contains_key(&(document, id)) {
                    return Err(format!("duplicate immutable canvas font {id:?}").into());
                }
                let font =
                    oxreact_canvas::Font::new(bytes, index, f32::from_bits(size_bits), coords)?;
                self.fonts.insert((document, id), font);
                self.watermark = seq;
                return Ok(());
            }
            ResourceUpdate::PutGlyph {
                key,
                bitmap,
                bearing,
            } => (ResourceKey::Glyph(key), bitmap, bearing),
            ResourceUpdate::PutImage { key, bitmap } => (ResourceKey::Image(key), bitmap, [0, 0]),
            ResourceUpdate::PutGradient { key, ramp } => (ResourceKey::Gradient(key), ramp, [0, 0]),
            ResourceUpdate::Free {
                key: ResourceKey::Canvas(id),
            } => {
                self.drop_open(canvas, (document, id));
                if let Some(version) = self
                    .canvases
                    .get_mut(&(document, id))
                    .and_then(|items| items.last_mut())
                    && version.freed.is_none()
                {
                    version.freed = Some(seq);
                }
                self.canvas_states.remove(&(document, id));
                canvas.forget(document, oxreact_canvas::Source::Canvas(id));
                self.watermark = seq;
                return Ok(());
            }
            ResourceUpdate::Free { key } => {
                let value = self
                    .entries
                    .get_mut(&(document, key))
                    .filter(|value| value.freed.is_none())
                    .ok_or_else(|| format!("free of missing render resource {key:?}"))?;
                value.freed = Some(seq);
                if let ResourceKey::Image(key) = key
                    && let Ok(id) = u32::try_from(key.0)
                {
                    canvas.forget(document, oxreact_canvas::Source::Decoded(id));
                }
                self.watermark = seq;
                return Ok(());
            }
            ResourceUpdate::ResizeCanvas { id, size } => {
                self.drop_open(canvas, (document, id));
                self.resize_canvas(device, canvas, document, id, size, seq);
                self.watermark = seq;
                self.enforce_budget(device, queue, canvas);
                return Ok(());
            }
            ResourceUpdate::SubmitCanvas { id, stream } => {
                // Images uploaded earlier in the prefix must reach the GPU
                // before the canvas samples them.
                self.flush_uploads(queue, encoder);
                let _canvas = timing::enabled().then(|| {
                    let key = (document, id);
                    let blank = || self.canvases.get(&key)?.last()?.blank_size();
                    let size = self.current_size(key).or_else(blank).unwrap_or_default();
                    timing::canvas(u64::from(id.raw()), size, stream.len() as u64)
                });
                self.submit_canvas(device, queue, effects, canvas, (document, id, seq), &stream)?;
                self.watermark = seq;
                self.enforce_budget(device, queue, canvas);
                return Ok(());
            }
        };
        if self.entries.contains_key(&(document, key)) {
            return Err(format!("duplicate immutable render resource {key:?}").into());
        }
        let glyph = matches!(key, ResourceKey::Glyph(_));
        let coverage = bitmap.format == BitmapFormat::R8Coverage;
        let gradient = matches!(key, ResourceKey::Gradient(_));
        if (!glyph && coverage) || (gradient && bitmap.size[1] != 1) {
            return Err(format!("invalid bitmap format or size for {key:?}").into());
        }
        validate_bitmap(device, &bitmap, glyph)?;
        let _upload = timing::span(timing::Stage::Upload);
        timing::count(timing::Count::UploadBytes, bitmap.pixels.len() as u64);
        let mut levels = Vec::new();
        if !bitmap.size.contains(&0) {
            let encoder =
                encoder.get_or_insert_with(|| device.create_command_encoder(&Default::default()));
            let max_page = if glyph { 2048 } else { 4096 };
            let mut bitmap = bitmap;
            loop {
                let atlas = glyph || gradient || bitmap.size.iter().all(|&n| n <= 512);
                match self.upload(device, queue, encoder, &bitmap, atlas.then_some(max_page)) {
                    Ok(place) => levels.push(place),
                    Err(err) => {
                        self.release(levels);
                        return Err(err);
                    }
                }
                if glyph || gradient || bitmap.size == [1, 1] {
                    break;
                }
                bitmap = half_size(&bitmap);
            }
        }
        self.entries.insert(
            (document, key),
            Resource {
                levels,
                bearing,
                coverage,
                born: seq,
                freed: None,
                offloaded: None,
                deferred: false,
            },
        );
        self.watermark = seq;
        Ok(())
    }

    /// A resized canvas is transparent, so its version holds no texture
    /// until something draws into it ([`oxreact_canvas::Target::Blank`]).
    /// Allocating one here would double the memory of every new canvas until
    /// its first draw's version retires it, which a page that creates
    /// hundreds of canvases in one task (Excalidraw on a zoom change) pays
    /// all at once.
    fn resize_canvas(
        &mut self,
        device: &wgpu::Device,
        canvas: &mut oxreact_canvas::Renderer,
        document: DocumentId,
        id: NodeId,
        size: [u32; 2],
        seq: ResourceSeq,
    ) {
        self.canvas_states
            .insert((document, id), oxreact_canvas::Context::default());
        self.add_canvas_version(canvas, document, id, seq, None);
        if crate::validate_extent(device, size).is_ok() {
            self.mark_blank((document, id), size);
        }
    }

    fn add_canvas_version(
        &mut self,
        canvas: &mut oxreact_canvas::Renderer,
        document: DocumentId,
        id: NodeId,
        seq: ResourceSeq,
        bitmap: Option<wgpu::Texture>,
    ) {
        canvas.forget(document, oxreact_canvas::Source::Canvas(id));
        self.memory.touch((document, id));
        if let Some(texture) = &bitmap {
            self.memory.add(bitmap_bytes(texture));
        }
        let versions = self.canvases.entry((document, id)).or_default();
        if let Some(previous) = versions.last_mut().filter(|v| v.freed.is_none()) {
            previous.freed = Some(seq);
        }
        let levels = bitmap
            .map(|texture| Placement {
                view: texture.create_view(&Default::default()),
                rect: [0, 0, texture.width(), texture.height()],
                texture,
                slot: None,
            })
            .into_iter()
            .collect();
        versions.push(Resource {
            levels,
            bearing: [0, 0],
            coverage: false,
            born: seq,
            freed: None,
            offloaded: None,
            deferred: false,
        });
    }

    fn submit_canvas(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        effects: &Effects,
        canvas: &mut oxreact_canvas::Renderer,
        owner: (DocumentId, NodeId, ResourceSeq),
        stream: &Arc<[u8]>,
    ) -> Result<(), Error> {
        let (document, id, seq) = owner;
        let key = (document, id);
        // A canvas this stream samples keeps the pixels it has now: later
        // submits to it start a new version, and this one rasters after it.
        let mut deps = Vec::new();
        for source in oxreact_canvas::canvas_sources(stream)? {
            let source = (document, source);
            if source != key && self.deferred.iter().any(|d| d.key == source) {
                self.seal(source);
                deps.push(source);
            }
        }
        let before = self.canvas_states.get(&key).cloned().unwrap_or_default();
        if oxreact_canvas::reads_canvas_pixels(&before, id, stream)? {
            self.flush_deferred(device, queue, effects, canvas)?;
        }
        self.prepare_submit(device, queue, canvas, key, stream)?;
        let mut open = self.take_open(key);
        if let Some(deferred) = open.take_if(|d| self.overfills(d, document, stream)) {
            // Its images would overflow Vello's atlas in one raster: this
            // submit starts a new version over it instead.
            self.deferred.push(Deferred {
                open: false,
                ..deferred
            });
        }
        if open.is_none() && self.deferred.iter().any(|d| d.key == key) {
            // It draws over a deferred version of its own canvas.
            deps.push(key);
        }
        let prefix = self.watermark;
        let base = self.base_of(key);
        let mut retried = false;
        loop {
            let (result, failure) = self.try_submit(
                device,
                queue,
                effects,
                canvas,
                (key, stream),
                open.as_mut(),
                base.as_ref(),
            );
            let message = match Next::after(failure, retried) {
                Next::Done => {
                    let pending = match result {
                        Ok(pending) => pending,
                        Err(error) => {
                            // The merged streams before this one still
                            // stand: the flush replays them.
                            self.deferred.extend(open);
                            return Err(error);
                        }
                    };
                    let chain = Chain {
                        base: base.unwrap_or(Base::Blank([0, 0])),
                        context: before,
                        streams: vec![(prefix, stream.clone())],
                    };
                    let colorizer = deferred::Colorizer { device, effects };
                    return self.keep_submit(
                        canvas,
                        owner,
                        open,
                        pending,
                        (chain, deps),
                        &colorizer,
                    );
                }
                Next::Fail(failure) => {
                    if let Ok(Some(pending)) = result {
                        canvas.discard(pending);
                    }
                    self.deferred.extend(open);
                    return Err(failure.into_error());
                }
                Next::Retry(_) => {
                    // The playback ran to the end against resources that do
                    // not exist: drop its bitmap and the context it advanced.
                    if let Ok(Some(pending)) = result {
                        canvas.discard(pending);
                    }
                    self.canvas_states.insert(key, before.clone());
                    self.relieve(device, queue, canvas, Some(key));
                    retried = true;
                    continue;
                }
                Next::GiveUp(message) => {
                    if let Ok(Some(pending)) = result {
                        canvas.discard(pending);
                    }
                    message
                }
            };
            if let Some(deferred) = open {
                if let Some(pending) = deferred.replay {
                    canvas.discard(pending);
                }
                self.set_deferred_flag(key, deferred.born, false);
            }
            self.canvas_states.insert(key, before);
            canvas.release_vello();
            self.mark_deferred_stale();
            let size = self.current_size(key);
            self.add_canvas_version(canvas, document, id, seq, None);
            if let Some(size) = size {
                self.mark_blank(key, size);
            }
            self.warn(format!(
                "canvas {} left blank: drawing it ran the GPU out of memory: {message}",
                id.raw()
            ));
            return Ok(());
        }
    }

    /// Record a replayed submit: extend the canvas's open deferred version,
    /// or start a new version whose raster waits for the end of the drain.
    fn keep_submit(
        &mut self,
        canvas: &mut oxreact_canvas::Renderer,
        (document, id, seq): (DocumentId, NodeId, ResourceSeq),
        open: Option<Deferred>,
        pending: Option<oxreact_canvas::Pending>,
        (chain, deps): (Chain, Vec<CanvasKey>),
        colorize: &dyn oxreact_canvas::Colorize,
    ) -> Result<(), Error> {
        let key = (document, id);
        let Some(pending) = pending else {
            // A zero-sized canvas, or a bitmap that could not come back.
            if let Some(deferred) = open {
                self.deferred.push(deferred);
            }
            return Ok(());
        };
        if let Some(mut deferred) = open {
            deferred.replay = Some(pending);
            deferred.last = seq;
            deferred.chain.streams.extend(chain.streams);
            deferred.deps.extend(deps);
            self.deferred.push(deferred);
            return Ok(());
        }
        if !pending.needs_raster() {
            // A state-only submit, or one whose pixels are already final.
            // No raster left, so no glyph mask either.
            if let Some(texture) = canvas.finish(pending, colorize)? {
                self.add_canvas_version(canvas, document, id, seq, Some(texture));
            }
            return Ok(());
        }
        let texture = pending
            .texture()
            .cloned()
            .ok_or("a canvas raster has no target")?;
        self.add_canvas_version(canvas, document, id, seq, Some(texture));
        self.set_deferred_flag(key, seq, true);
        self.deferred.push(Deferred {
            key,
            born: seq,
            last: seq,
            open: true,
            replay: Some(pending),
            chain,
            deps,
        });
        Ok(())
    }

    /// Whether `deferred`'s scene plus the canvases `stream` samples would
    /// sample more image pixels than one raster should.
    fn overfills(&self, deferred: &Deferred, document: DocumentId, stream: &[u8]) -> bool {
        // A scene Vello dropped cannot be measured: start a new version.
        let Some(pending) = &deferred.replay else {
            return true;
        };
        let source_size = |source| match source {
            oxreact_canvas::Source::Canvas(id) => self.current_size((document, id)),
            oxreact_canvas::Source::Decoded(id) => {
                let key = (document, ResourceKey::Image(ImageKey(u64::from(id))));
                let level = self.entries.get(&key)?.levels.first()?;
                Some([level.rect[2], level.rect[3]])
            }
        };
        let added = oxreact_canvas::stream_image_pixels(stream, pending.size(), source_size);
        pending.image_pixels() + added > oxreact_canvas::RASTER_IMAGE_PIXELS
    }

    /// The pixels a submit to `key` draws over now.
    fn base_of(&self, (document, id): CanvasKey) -> Option<Base> {
        let version = self.canvas(document, id, self.watermark)?;
        match (version.levels.first(), version.blank_size()) {
            (Some(level), _) => Some(Base::Bitmap(level.texture.clone())),
            (None, Some(size)) => Some(Base::Blank(size)),
            // A zero-sized canvas, or a bitmap that could not come back.
            (None, None) => None,
        }
    }

    /// One playback of `stream` onto the canvas inside an error scope,
    /// extending `open` when the canvas has an open deferred version.
    #[allow(clippy::too_many_arguments)]
    fn try_submit(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        effects: &Effects,
        canvas: &mut oxreact_canvas::Renderer,
        ((document, id), stream): (CanvasKey, &[u8]),
        open: Option<&mut Deferred>,
        base: Option<&Base>,
    ) -> (
        Result<Option<oxreact_canvas::Pending>, Error>,
        Option<Failure>,
    ) {
        let start = match open {
            Some(deferred) => {
                let live = deferred
                    .replay
                    .take()
                    .filter(|pending| !pending.is_stale(canvas));
                let pending = match live {
                    Some(pending) => pending,
                    None => match self.rebuild(device, queue, effects, canvas, deferred) {
                        Ok(pending) => pending,
                        Err(deferred::Rebuild::Gpu(failure)) => return (Ok(None), Some(failure)),
                        Err(deferred::Rebuild::Error(error)) => return (Err(error), None),
                    },
                };
                oxreact_canvas::Start::Continue(Box::new(pending))
            }
            None => match base {
                Some(Base::Bitmap(bitmap)) => {
                    oxreact_canvas::Start::Fresh(oxreact_canvas::Target::Bitmap(bitmap))
                }
                Some(Base::Blank(size)) => {
                    oxreact_canvas::Start::Fresh(oxreact_canvas::Target::Blank(*size))
                }
                None => return (Ok(None), None),
            },
        };
        let inputs = CanvasInputs {
            document,
            entries: &self.entries,
            fonts: &self.fonts,
            canvases: &self.canvases,
            prefix: self.watermark,
            device,
            queue,
            effects,
        };
        let state = self.canvas_states.entry((document, id)).or_default();
        scope::scoped(device, || {
            canvas
                .play(document, id, state, start, stream, &inputs)
                .map(Some)
        })
    }

    fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        bitmap: &Bitmap,
        page: Option<u32>,
    ) -> Result<Placement, Error> {
        let format = match bitmap.format {
            BitmapFormat::R8Coverage => wgpu::TextureFormat::R8Unorm,
            BitmapFormat::Rgba8SrgbPremultiplied => crate::SCENE_FORMAT,
        };
        let [width, height] = bitmap.size;
        let limit = device.limits().max_texture_dimension_2d;
        let atlas_side = page
            .map(|side| side.min(limit))
            .filter(|&side| width <= side && height <= side);
        let (texture, placement) = if let Some(side) = atlas_side {
            self.place(device, format, bitmap.size, side)?
        } else {
            let texture = texture(device, bitmap.size, format);
            let view = texture.create_view(&Default::default());
            (
                texture.clone(),
                Placement {
                    texture,
                    view,
                    rect: [0, 0, width, height],
                    slot: None,
                },
            )
        };
        let bytes = width * bytes_per_pixel(bitmap.format);
        let stride = bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let length = u64::from(stride) * u64::from(height);
        if length > device.limits().max_buffer_size {
            self.release([placement]);
            return Err("bitmap exceeds the GPU staging buffer limit".into());
        }
        let [x, y, ..] = placement.rect;
        if !fits_belt(length) {
            // The data is queued ahead of the next submission, which is also
            // where the encoder's own copies run; no placement overlaps another.
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                &bitmap.pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bitmap.stride),
                    rows_per_image: Some(height),
                },
                extent(width, height),
            );
            return Ok(placement);
        }
        let slice = self.belt.allocate(
            wgpu::BufferSize::new(length).expect("non-empty bitmap"),
            wgpu::BufferSize::new(u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)).unwrap(),
        );
        {
            let mut mapped = slice.get_mapped_range_mut()?;
            for row in 0..height as usize {
                let src = row * bitmap.stride as usize;
                let dst = row * stride as usize;
                mapped
                    .slice(dst..dst + bytes as usize)
                    .copy_from_slice(&bitmap.pixels[src..src + bytes as usize]);
            }
        }
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: slice.buffer(),
                layout: wgpu::TexelCopyBufferLayout {
                    offset: slice.offset(),
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(height),
                },
            },
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            extent(width, height),
        );
        Ok(placement)
    }

    fn place(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        [width, height]: [u32; 2],
        max_side: u32,
    ) -> Result<(wgpu::Texture, Placement), Error> {
        let size = size2(width as i32, height as i32);
        let mut candidates: Vec<(u32, usize)> = self
            .pages
            .iter()
            .enumerate()
            .filter_map(|(index, page)| {
                page.as_ref().and_then(|page| {
                    (page.format == format && page.side >= width && page.side >= height)
                        .then_some((page.side, index))
                })
            })
            .collect();
        candidates.sort_unstable_by_key(|(side, _)| *side);
        for (_, index) in candidates {
            let Some(page) = self.pages[index].as_mut() else {
                continue;
            };
            let Some(allocation) = page.allocator.allocate(size) else {
                continue;
            };
            let origin = allocation.rectangle.min;
            return Ok((
                page.texture.clone(),
                Placement {
                    texture: page.texture.clone(),
                    view: page.view.clone(),
                    rect: [origin.x as u32, origin.y as u32, width, height],
                    slot: Some((index, allocation.id)),
                },
            ));
        }

        let side = page_side(width, height, max_side);
        if side < width || side < height {
            return Err("atlas entry exceeds its page".into());
        }
        let texture = texture(device, [side, side], format);
        let view = texture.create_view(&Default::default());
        let mut allocator = AtlasAllocator::new(size2(side as i32, side as i32));
        let allocation = allocator
            .allocate(size)
            .ok_or("atlas entry exceeds its page")?;
        let origin = allocation.rectangle.min;
        let index = self
            .pages
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.pages.len());
        let page_texture = texture.clone();
        let page_view = view.clone();
        let page = Page {
            texture,
            view,
            allocator,
            format,
            side,
        };
        if index == self.pages.len() {
            self.pages.push(Some(page));
        } else {
            self.pages[index] = Some(page);
        }
        Ok((
            page_texture.clone(),
            Placement {
                texture: page_texture,
                view: page_view,
                rect: [origin.x as u32, origin.y as u32, width, height],
                slot: Some((index, allocation.id)),
            },
        ))
    }

    fn release(&mut self, placements: impl IntoIterator<Item = Placement>) {
        for placement in placements {
            if let Some((page, slot)) = placement.slot
                && let Some(Some(page)) = self.pages.get_mut(page)
            {
                page.allocator.deallocate(slot);
            }
        }
    }

    fn drop_empty_pages(&mut self) {
        for page in &mut self.pages {
            if page.as_ref().is_some_and(|page| page.allocator.is_empty()) {
                *page = None;
            }
        }
    }

    /// Drop the resources freed at or before `watermark`.
    ///
    /// Only an atlas slot can be reused while the GPU still reads it, so the
    /// call waits, and only for `last_submission` (the newest frame, which
    /// every earlier one precedes), when a freed resource owns a slot. A freed
    /// stand-alone texture needs no wait: wgpu keeps it alive until the work
    /// that uses it has finished.
    pub fn retire_before(
        &mut self,
        device: &wgpu::Device,
        watermark: ResourceSeq,
        last_submission: Option<&wgpu::SubmissionIndex>,
    ) -> Result<(), Error> {
        self.verify_prefix(watermark)?;
        let keys: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, value)| value.freed.is_some_and(|seq| seq <= watermark))
            .map(|(key, _)| *key)
            .collect();
        if needs_wait(keys.iter().map(|key| self.entries[key].owns_slot()))
            && let Some(submission) = last_submission
        {
            device.poll(wgpu::PollType::Wait {
                submission_index: Some(submission.clone()),
                timeout: Some(crate::submission_timeout(device.adapter_info().device_type)),
            })?;
        }
        for key in keys {
            let resource = self.entries.remove(&key).expect("retired key is present");
            self.release(resource.levels);
        }
        let memory = &mut self.memory;
        self.canvases.retain(|key, versions| {
            versions.retain(|version| {
                let keep = version.freed.is_none_or(|seq| watermark < seq);
                if !keep {
                    memory.sub(version.canvas_bytes());
                }
                keep
            });
            if versions.is_empty() {
                memory.forget(*key);
            }
            !versions.is_empty()
        });
        self.floor = watermark;
        self.drop_empty_pages();
        Ok(())
    }
}

/// Whether an upload of `length` staged bytes goes through the staging belt.
fn fits_belt(length: u64) -> bool {
    length <= BELT_CHUNK
}

/// Whether retiring resources must wait for the GPU, given for each whether
/// it owns an atlas slot.
fn needs_wait(owns_slot: impl IntoIterator<Item = bool>) -> bool {
    owns_slot.into_iter().any(|owns| owns)
}

/// The smallest power-of-two page side that can hold `width`×`height`,
/// never below 1024 or above `max_side`.
fn page_side(width: u32, height: u32, max_side: u32) -> u32 {
    width
        .max(height)
        .max(1024)
        .checked_next_power_of_two()
        .unwrap_or(max_side)
        .min(max_side)
}

struct CanvasInputs<'a> {
    document: DocumentId,
    entries: &'a HashMap<(DocumentId, ResourceKey), Resource>,
    fonts: &'a HashMap<(DocumentId, FontInstanceId), oxreact_canvas::Font>,
    canvases: &'a HashMap<(DocumentId, NodeId), Vec<Resource>>,
    prefix: ResourceSeq,
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    effects: &'a Effects,
}

impl CanvasInputs<'_> {
    fn version(&self, id: NodeId) -> Option<&Resource> {
        self.canvases
            .get(&(self.document, id))?
            .iter()
            .rev()
            .find(|version| self.live(version))
    }

    fn canvas(&self, id: NodeId) -> Option<&Placement> {
        self.version(id)?.levels.first()
    }

    fn live(&self, version: &Resource) -> bool {
        version.born <= self.prefix && version.freed.is_none_or(|seq| self.prefix < seq)
    }
}

impl oxreact_canvas::Colorize for CanvasInputs<'_> {
    fn colorize_cells(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        masks: &wgpu::Texture,
        cells: &[([u32; 4], [f32; 4])],
    ) -> wgpu::Texture {
        self.effects
            .canvas_text_cells(self.device, encoder, masks, cells)
    }
}

impl oxreact_canvas::Inputs for CanvasInputs<'_> {
    fn text_target(&self, size: [u32; 2]) -> wgpu::Texture {
        Effects::canvas_text_target(self.device, size)
    }

    fn font(&self, id: FontInstanceId) -> Option<oxreact_canvas::Font> {
        self.fonts.get(&(self.document, id)).cloned()
    }

    fn image(&self, source: oxreact_canvas::Source) -> Option<oxreact_canvas::Image> {
        let (placed, premultiplied) = match source {
            oxreact_canvas::Source::Canvas(id) => (self.canvas(id)?, false),
            oxreact_canvas::Source::Decoded(id) => {
                let entry = self
                    .entries
                    .get(&(self.document, ResourceKey::Image(ImageKey(u64::from(id)))))?;
                if !self.live(entry) {
                    return None;
                }
                (entry.levels.first()?, true)
            }
        };
        let [x, y, width, height] = placed.rect;
        Some(oxreact_canvas::Image {
            texture: placed.texture.clone(),
            origin: [x, y],
            size: [width, height],
            premultiplied,
        })
    }

    fn colorize_text(
        &self,
        mask: wgpu::Texture,
        paint: oxreact_canvas::TextPaint,
    ) -> wgpu::Texture {
        self.effects
            .canvas_text_coverage(self.device, self.queue, mask, paint)
    }

    fn filter(
        &self,
        source: wgpu::Texture,
        filters: &[oxreact_types::fragment::Filter],
    ) -> wgpu::Texture {
        self.effects
            .canvas_filter(self.device, self.queue, source, filters)
    }
}

fn bytes_per_pixel(format: BitmapFormat) -> u32 {
    match format {
        BitmapFormat::R8Coverage => 1,
        BitmapFormat::Rgba8SrgbPremultiplied => 4,
    }
}

fn validate_bitmap(device: &wgpu::Device, bitmap: &Bitmap, allow_empty: bool) -> Result<(), Error> {
    let [width, height] = bitmap.size;
    let limit = device.limits().max_texture_dimension_2d;
    if width > limit
        || height > limit
        || (bitmap.size.contains(&0) && !(allow_empty && bitmap.pixels.is_empty()))
    {
        return Err(format!("invalid bitmap dimensions {width}×{height}").into());
    }
    if bitmap.size.contains(&0) {
        return Ok(());
    }
    let row = width * bytes_per_pixel(bitmap.format);
    let required = u64::from(height - 1) * u64::from(bitmap.stride) + u64::from(row);
    if bitmap.stride < row || (bitmap.pixels.len() as u64) < required {
        return Err("bitmap stride or storage is too short".into());
    }
    Ok(())
}

pub(super) fn texture(
    device: &wgpu::Device,
    [w, h]: [u32; 2],
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("oxreact resource texture"),
        size: extent(w, h),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

fn half_size(bitmap: &Bitmap) -> Bitmap {
    let [width, height] = bitmap.size;
    let [w, h] = [(width / 2).max(1), (height / 2).max(1)];
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let mut sum = [0u32; 4];
            let mut count = 0;
            for sy in y * height / h..(y + 1) * height / h {
                for sx in x * width / w..(x + 1) * width / w {
                    let at = sy as usize * bitmap.stride as usize + sx as usize * 4;
                    for (sum, value) in sum.iter_mut().zip(&bitmap.pixels[at..at + 4]) {
                        *sum += u32::from(*value);
                    }
                    count += 1;
                }
            }
            pixels.extend(sum.map(|value| ((value + count / 2) / count) as u8));
        }
    }
    Bitmap {
        size: [w, h],
        stride: w * 4,
        format: bitmap.format,
        pixels: pixels.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StaticRenderer, readback_rgba};
    use std::sync::Arc;

    fn shaped_draw(mode: u32) -> Arc<[u8]> {
        let mut stream = Vec::from(b"JCV1");
        stream.extend(60u32.to_le_bytes());
        stream.extend(1u32.to_le_bytes());
        stream.extend([24u8, 0, 0, 0]);
        stream.extend(40u32.to_le_bytes());
        stream.extend(mode.to_le_bytes());
        stream.extend(1u32.to_le_bytes());
        stream.extend(1u64.to_le_bytes());
        stream.extend(1u32.to_le_bytes());
        stream.extend(36u32.to_le_bytes()); // 'A' in Liberation Mono.
        stream.extend(8.0f64.to_le_bytes());
        stream.extend(32.0f64.to_le_bytes());
        stream.into()
    }

    #[test]
    fn only_uploads_that_fit_one_chunk_use_the_staging_belt() {
        assert!(fits_belt(1));
        assert!(fits_belt(BELT_CHUNK));
        assert!(!fits_belt(BELT_CHUNK + 1));
    }

    #[test]
    fn retiring_waits_only_when_a_freed_resource_owns_an_atlas_slot() {
        assert!(!needs_wait([]));
        assert!(!needs_wait([false, false]));
        assert!(needs_wait([false, true]));
    }

    #[test]
    fn page_sides_start_at_1024_and_stay_within_the_maximum() {
        assert_eq!(page_side(1, 1, 4096), 1024);
        assert_eq!(page_side(512, 512, 4096), 1024);
        assert_eq!(page_side(1024, 1024, 4096), 1024);
        assert_eq!(page_side(1025, 1, 4096), 2048);
        assert_eq!(page_side(2048, 2048, 2048), 2048);
        assert_eq!(page_side(3000, 1, 2048), 2048);
    }

    #[test]
    fn atlas_pages_start_at_1024_and_drop_empty_pages() {
        if std::env::var("OXREACT_GPU_TESTS").as_deref() != Ok("1") {
            return;
        }
        let mut gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
        let (sender, receiver) = oxreact_types::render::resource_channel();
        let key = ImageKey(91);
        let side = 512;
        sender
            .send(ResourceUpdate::PutImage {
                key,
                bitmap: Bitmap {
                    size: [side, side],
                    stride: side * 4,
                    format: BitmapFormat::Rgba8SrgbPremultiplied,
                    pixels: vec![0u8; (side * side * 4) as usize].into(),
                },
            })
            .unwrap();
        gpu.drain_resources(&receiver).unwrap();
        assert_eq!(gpu.resources.texture_bytes(), 4 * 1024 * 1024);
        assert!(
            gpu.resources
                .pages
                .iter()
                .flatten()
                .all(|page| page.side == 1024)
        );

        sender
            .send(ResourceUpdate::Free {
                key: ResourceKey::Image(key),
            })
            .unwrap();
        let prefix = gpu.drain_resources(&receiver).unwrap();
        gpu.retire_resources(prefix).unwrap();
        assert_eq!(gpu.resources.texture_bytes(), 0);
        assert!(gpu.resources.pages.iter().all(Option::is_none));
    }

    #[test]
    fn canvas_fills_and_strokes_glyphs_from_a_published_font() {
        if std::env::var("OXREACT_GPU_TESTS").as_deref() != Ok("1") {
            return;
        }
        let mut gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
        let canvas = NodeId::new(1, 0).unwrap();
        let (sender, updates) = oxreact_types::render::resource_channel();
        sender
            .send(ResourceUpdate::PutFont {
                id: FontInstanceId(1),
                bytes: Arc::from(include_bytes!(
                    "../../../../tests/reftests/cases/r1/_assets/fonts/LiberationMono-Regular.ttf"
                ).as_slice()),
                index: 0,
                size_bits: 36.0f32.to_bits(),
                coords: Arc::new([]),
            })
            .unwrap();
        let render = |gpu: &mut StaticRenderer, mode| {
            sender
                .send(ResourceUpdate::ResizeCanvas {
                    id: canvas,
                    size: [40, 40],
                })
                .unwrap();
            let prefix = sender
                .send(ResourceUpdate::SubmitCanvas {
                    id: canvas,
                    stream: shaped_draw(mode),
                })
                .unwrap();
            assert_eq!(gpu.drain_resources(&updates).unwrap(), prefix);
            let drawn = &gpu
                .resources
                .canvas(DocumentId::ROOT, canvas, prefix)
                .unwrap()
                .levels[0]
                .texture;
            readback_rgba(gpu.device(), gpu.queue(), drawn).unwrap()
        };
        let fill = render(&mut gpu, 0);
        let stroke = render(&mut gpu, 1);
        let interior = |pixels: &[u8]| {
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[3] == 255)
                .count()
        };
        let edges = |pixels: &[u8]| {
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| (1..255).contains(&p[3]))
                .count()
        };
        assert!(edges(&fill) > 20 && edges(&stroke) > 20);
        assert!(interior(&fill) > interior(&stroke) + 20);
    }

    fn jcv1(records: &[(u8, Vec<u8>)]) -> Arc<[u8]> {
        let mut body = Vec::new();
        for (opcode, payload) in records {
            body.extend([*opcode, 0, 0, 0]);
            body.extend((payload.len() as u32).to_le_bytes());
            body.extend(payload);
            body.resize(body.len().next_multiple_of(8), 0);
        }
        let mut stream = b"JCV1".to_vec();
        stream.extend(((12 + body.len()) as u32).to_le_bytes());
        stream.extend((records.len() as u32).to_le_bytes());
        stream.extend(body);
        stream.into()
    }

    /// putImageData of an opaque gradient over the whole `size` canvas.
    fn put_pattern([width, height]: [u32; 2], seed: u8) -> Arc<[u8]> {
        let mut payload = Vec::new();
        payload.extend(0i32.to_le_bytes());
        payload.extend(0i32.to_le_bytes());
        payload.extend(width.to_le_bytes());
        payload.extend(height.to_le_bytes());
        for y in 0..height {
            for x in 0..width {
                payload.extend([x as u8 ^ seed, y as u8, seed, 255]);
            }
        }
        jcv1(&[(25, payload)])
    }

    /// drawImage of all of `source` at the origin.
    fn draw_canvas(source: NodeId, [width, height]: [u32; 2]) -> Arc<[u8]> {
        let mut payload = Vec::new();
        payload.extend(1u32.to_le_bytes());
        payload.extend(source.raw().to_le_bytes());
        let rect = [0.0, 0.0, f64::from(width), f64::from(height)];
        for value in rect.iter().chain(&rect) {
            payload.extend(value.to_le_bytes());
        }
        jcv1(&[(23, payload)])
    }

    #[test]
    fn evicted_canvases_come_back_with_the_same_pixels() {
        if std::env::var("OXREACT_GPU_TESTS").as_deref() != Ok("1") {
            return;
        }
        let mut gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
        // A one-byte budget: every canvas outside the last two frames goes.
        gpu.resources.memory = CanvasMemory::new(Arc::new(Pool::new(1)));
        let (sender, updates) = oxreact_types::render::resource_channel();
        let size = [48, 20];
        let [a, b, c] = [1, 2, 3].map(|slot| NodeId::new(slot, 0).unwrap());
        let draw = |gpu: &mut StaticRenderer, id, stream| {
            sender
                .send(ResourceUpdate::ResizeCanvas { id, size })
                .unwrap();
            let prefix = sender
                .send(ResourceUpdate::SubmitCanvas { id, stream })
                .unwrap();
            assert_eq!(gpu.drain_resources(&updates).unwrap(), prefix);
            prefix
        };
        let drawn = draw(&mut gpu, a, put_pattern(size, 7));
        let before = gpu.read_canvas(a, drawn, None).unwrap().rgba;
        assert_eq!(gpu.canvas_memory().evicted, 0);
        for _ in 0..3 {
            gpu.drain_resources(&updates).unwrap();
        }
        let later = draw(&mut gpu, b, put_pattern(size, 99));
        let stats = gpu.canvas_memory();
        assert_eq!(stats.evicted, 1, "{stats:?}");
        // The gradient has no runs: one literal header over its pixels.
        assert_eq!(stats.host_bytes, u64::from(size[0] * size[1] * 4) + 4);
        assert!(
            gpu.resources
                .canvas(DocumentId::ROOT, a, later)
                .unwrap()
                .levels
                .is_empty()
        );

        // A readback puts the bitmap back as it was.
        assert_eq!(gpu.read_canvas(a, later, None).unwrap().rgba, before);
        assert_eq!(gpu.canvas_memory().evicted, 0);

        // So does a drawImage from it, after it was evicted again.
        for _ in 0..3 {
            gpu.drain_resources(&updates).unwrap();
        }
        let copied = draw(&mut gpu, c, draw_canvas(a, size));
        assert_eq!(gpu.read_canvas(c, copied, None).unwrap().rgba, before);
        assert_eq!(gpu.read_canvas(a, copied, None).unwrap().rgba, before);
    }

    #[test]
    fn a_resized_canvas_has_no_texture_until_something_draws_into_it() {
        if std::env::var("OXREACT_GPU_TESTS").as_deref() != Ok("1") {
            return;
        }
        let mut gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
        let (sender, updates) = oxreact_types::render::resource_channel();
        let size = [24, 10];
        let [blank, painted] = [1, 2].map(|slot| NodeId::new(slot, 0).unwrap());
        for id in [blank, painted] {
            sender
                .send(ResourceUpdate::ResizeCanvas { id, size })
                .unwrap();
        }
        let resized = gpu.drain_resources(&updates).unwrap();
        assert_eq!(gpu.canvas_memory().resident_bytes, 0);
        assert!(
            gpu.resources
                .canvas(DocumentId::ROOT, blank, resized)
                .unwrap()
                .levels
                .is_empty()
        );

        // Drawing from a blank canvas draws nothing, and drawing over a blank
        // bitmap starts from transparent pixels.
        sender
            .send(ResourceUpdate::SubmitCanvas {
                id: painted,
                stream: draw_canvas(blank, size),
            })
            .unwrap();
        let prefix = sender
            .send(ResourceUpdate::SubmitCanvas {
                id: painted,
                stream: put_pattern([8, 4], 5),
            })
            .unwrap();
        assert_eq!(gpu.drain_resources(&updates).unwrap(), prefix);
        let pixels = gpu.read_canvas(painted, prefix, None).unwrap();
        assert_eq!(pixels.size, size);
        for (index, pixel) in pixels.rgba.as_chunks::<4>().0.iter().enumerate() {
            let [x, y] = [index as u32 % size[0], index as u32 / size[0]];
            if x < 8 && y < 4 {
                assert_eq!(*pixel, [x as u8 ^ 5, y as u8, 5, 255], "({x}, {y})");
            } else {
                assert_eq!(*pixel, [0; 4], "({x}, {y})");
            }
        }

        // A readback of a blank canvas allocates it: transparent, full size.
        let read = gpu.read_canvas(blank, prefix, None).unwrap();
        assert_eq!(read.size, size);
        assert!(read.rgba.iter().all(|&byte| byte == 0));
    }

    /// putImageData of a `size` gradient at `origin`.
    fn put_at(origin: [i32; 2], [width, height]: [u32; 2], seed: u8) -> Arc<[u8]> {
        let mut payload = Vec::new();
        payload.extend(origin[0].to_le_bytes());
        payload.extend(origin[1].to_le_bytes());
        payload.extend(width.to_le_bytes());
        payload.extend(height.to_le_bytes());
        for y in 0..height {
            for x in 0..width {
                payload.extend([x as u8 ^ seed, y as u8, seed, 255]);
            }
        }
        jcv1(&[(25, payload)])
    }

    /// The pixel `put_at` writes at canvas position `[x, y]`.
    fn put_pixel(origin: [i32; 2], [x, y]: [u32; 2], seed: u8) -> [u8; 4] {
        let [dx, dy] = [x as i32 - origin[0], y as i32 - origin[1]];
        [dx as u8 ^ seed, dy as u8, seed, 255]
    }

    fn gpu_tests() -> bool {
        std::env::var("OXREACT_GPU_TESTS").as_deref() == Ok("1")
    }

    fn versions(gpu: &StaticRenderer, id: NodeId) -> usize {
        gpu.resources.canvases[&(DocumentId::ROOT, id)].len()
    }

    /// Left half seeded `left`, right half `right` (0 = transparent).
    fn halves(size: [u32; 2], left: u8, right: u8) -> Vec<u8> {
        let half = size[0] / 2;
        let mut rgba = Vec::new();
        for y in 0..size[1] {
            for x in 0..size[0] {
                rgba.extend(match (x < half, left, right) {
                    (true, 0, _) | (false, _, 0) => [0; 4],
                    (true, seed, _) => put_pixel([0, 0], [x, y], seed),
                    (false, _, seed) => put_pixel([half as i32, 0], [x, y], seed),
                });
            }
        }
        rgba
    }

    #[test]
    fn submits_to_one_canvas_in_one_drain_make_one_version() {
        if !gpu_tests() {
            return;
        }
        let mut gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
        let (sender, updates) = oxreact_types::render::resource_channel();
        let size = [16, 8];
        let id = NodeId::new(1, 0).unwrap();
        sender
            .send(ResourceUpdate::ResizeCanvas { id, size })
            .unwrap();
        for (x, seed) in [(0, 3), (8, 40)] {
            sender
                .send(ResourceUpdate::SubmitCanvas {
                    id,
                    stream: put_at([x, 0], [8, 8], seed),
                })
                .unwrap();
        }
        let prefix = gpu.drain_resources(&updates).unwrap();
        assert_eq!(
            versions(&gpu, id),
            2,
            "the blank resize and one drawn version"
        );
        assert!(gpu.resources.deferred.is_empty());
        assert_eq!(
            gpu.read_canvas(id, prefix, None).unwrap().rgba,
            halves(size, 3, 40)
        );
    }

    #[test]
    fn a_watermark_read_keeps_the_prefix_before_it_drawn() {
        if !gpu_tests() {
            return;
        }
        let mut gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
        let (sender, updates) = oxreact_types::render::resource_channel();
        let size = [16, 8];
        let id = NodeId::new(1, 0).unwrap();
        sender
            .send(ResourceUpdate::ResizeCanvas { id, size })
            .unwrap();
        sender
            .send(ResourceUpdate::SubmitCanvas {
                id,
                stream: put_at([0, 0], [8, 8], 3),
            })
            .unwrap();
        // A frame commit reads the watermark: its prefix must show the left half only.
        let framed = sender.watermark();
        sender
            .send(ResourceUpdate::SubmitCanvas {
                id,
                stream: put_at([8, 0], [8, 8], 40),
            })
            .unwrap();
        let prefix = gpu.drain_resources(&updates).unwrap();
        assert_eq!(versions(&gpu, id), 3);
        assert_eq!(
            gpu.read_canvas(id, framed, None).unwrap().rgba,
            halves(size, 3, 0)
        );
        assert_eq!(
            gpu.read_canvas(id, prefix, None).unwrap().rgba,
            halves(size, 3, 40)
        );
    }

    #[test]
    fn a_sampled_canvas_keeps_its_pixels_for_the_canvas_that_sampled_it() {
        if !gpu_tests() {
            return;
        }
        let mut gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
        let (sender, updates) = oxreact_types::render::resource_channel();
        let size = [16, 8];
        let [source, copy] = [1, 2].map(|slot| NodeId::new(slot, 0).unwrap());
        for id in [source, copy] {
            sender
                .send(ResourceUpdate::ResizeCanvas { id, size })
                .unwrap();
        }
        let submit = |id, stream| {
            sender
                .send(ResourceUpdate::SubmitCanvas { id, stream })
                .unwrap()
        };
        submit(source, put_at([0, 0], [8, 8], 3));
        submit(copy, draw_canvas(source, size));
        // Both rasters run after this: the copy must still get the first pixels.
        submit(source, put_at([8, 0], [8, 8], 40));
        let prefix = gpu.drain_resources(&updates).unwrap();
        assert_eq!(
            versions(&gpu, source),
            3,
            "sampling sealed the first version"
        );
        assert_eq!(
            gpu.read_canvas(source, prefix, None).unwrap().rgba,
            halves(size, 3, 40)
        );
        assert_eq!(
            gpu.read_canvas(copy, prefix, None).unwrap().rgba,
            halves(size, 3, 0)
        );
    }

    #[test]
    fn a_pending_scene_replays_after_vello_is_dropped() {
        if !gpu_tests() {
            return;
        }
        let mut gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
        let (sender, updates) = oxreact_types::render::resource_channel();
        let size = [16, 8];
        let [source, copy] = [1, 2].map(|slot| NodeId::new(slot, 0).unwrap());
        for id in [source, copy] {
            sender
                .send(ResourceUpdate::ResizeCanvas { id, size })
                .unwrap();
        }
        let submit = |id, stream| {
            sender
                .send(ResourceUpdate::SubmitCanvas { id, stream })
                .unwrap()
        };
        submit(source, put_at([0, 0], [8, 8], 3));
        submit(copy, put_at([8, 0], [8, 8], 40));
        submit(copy, draw_canvas(source, size));
        let messages: Vec<_> = updates.try_iter().collect();
        let StaticRenderer {
            device,
            queue,
            effects,
            resources,
            canvas,
            ..
        } = &mut gpu;
        let mut encoder = None;
        let (first, last) = messages.split_at(4);
        for message in first.iter().cloned() {
            resources
                .apply_one(device, queue, effects, canvas, &mut encoder, message)
                .unwrap();
        }
        assert_eq!(resources.deferred.len(), 2);
        // What a failed allocation does mid-drain.
        canvas.release_vello();
        resources.mark_deferred_stale();
        for message in last.iter().cloned() {
            resources
                .apply_one(device, queue, effects, canvas, &mut encoder, message)
                .unwrap();
        }
        resources.flush_uploads(queue, &mut encoder);
        resources
            .flush_deferred(device, queue, effects, canvas)
            .unwrap();
        let prefix = resources.watermark;
        assert_eq!(
            gpu.read_canvas(source, prefix, None).unwrap().rgba,
            halves(size, 3, 0)
        );
        assert_eq!(
            gpu.read_canvas(copy, prefix, None).unwrap().rgba,
            halves(size, 3, 40)
        );
    }

    /// An anti-aliased fill of fractional rectangles in `color`.
    fn fill_rects(color: [u8; 4], rects: &[[f64; 4]]) -> Arc<[u8]> {
        let mut paint = 1u32.to_le_bytes().to_vec();
        paint.extend(0u32.to_le_bytes());
        paint.extend(color);
        let mut records = vec![(20, paint), (18, 1u32.to_le_bytes().to_vec())];
        for rect in rects {
            records.push((14, rect.iter().flat_map(|v| v.to_le_bytes()).collect()));
        }
        jcv1(&records)
    }

    #[test]
    fn batched_rasters_match_rasters_alone() {
        if !gpu_tests() {
            return;
        }
        let mut gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
        let (sender, updates) = oxreact_types::render::resource_channel();
        let shapes = |seed: f64| {
            fill_rects(
                [30, 120, 200, 180],
                &[
                    [0.3 + seed, 0.7, 10.6, 5.2],
                    [3.25, 2.5 + seed, 17.75, 9.125],
                ],
            )
        };
        let size = [21, 13];
        let alone: Vec<_> = (0..3)
            .map(|index| {
                let id = NodeId::new(100 + index, 0).unwrap();
                sender
                    .send(ResourceUpdate::ResizeCanvas { id, size })
                    .unwrap();
                sender
                    .send(ResourceUpdate::SubmitCanvas {
                        id,
                        stream: shapes(f64::from(index) * 0.37),
                    })
                    .unwrap();
                let prefix = gpu.drain_resources(&updates).unwrap();
                gpu.read_canvas(id, prefix, None).unwrap().rgba
            })
            .collect();
        // Many canvases in one drain, of mixed sizes, with one that samples
        // two of them and so rasters in a later batch.
        let ids: Vec<_> = (0..40)
            .map(|slot| NodeId::new(slot + 1, 0).unwrap())
            .collect();
        for (index, &id) in ids.iter().enumerate() {
            let size = if index % 3 == 0 {
                size
            } else {
                [5 + index as u32 * 7, 9]
            };
            sender
                .send(ResourceUpdate::ResizeCanvas { id, size })
                .unwrap();
            let stream = if index % 3 == 0 {
                shapes(f64::from(index as u32 / 3 % 3) * 0.37)
            } else {
                put_at([0, 0], size, index as u8)
            };
            sender
                .send(ResourceUpdate::SubmitCanvas { id, stream })
                .unwrap();
        }
        let copy = NodeId::new(90, 0).unwrap();
        sender
            .send(ResourceUpdate::ResizeCanvas {
                id: copy,
                size: [12, 9],
            })
            .unwrap();
        sender
            .send(ResourceUpdate::SubmitCanvas {
                id: copy,
                stream: draw_canvas(ids[1], [12, 9]),
            })
            .unwrap();
        let prefix = gpu.drain_resources(&updates).unwrap();
        for (index, &id) in ids.iter().enumerate() {
            let pixels = gpu.read_canvas(id, prefix, None).unwrap().rgba;
            if index % 3 == 0 {
                assert_eq!(pixels, alone[index / 3 % 3], "canvas {index}");
            } else {
                let size = [5 + index as u32 * 7, 9];
                let expected: Vec<u8> = (0..size[1])
                    .flat_map(|y| (0..size[0]).map(move |x| [x, y]))
                    .flat_map(|xy| put_pixel([0, 0], xy, index as u8))
                    .collect();
                assert_eq!(pixels, expected, "canvas {index}");
            }
        }
        let copied = gpu.read_canvas(copy, prefix, None).unwrap().rgba;
        let expected: Vec<u8> = (0..9)
            .flat_map(|y| (0..12).map(move |x| [x, y]))
            .flat_map(|xy| put_pixel([0, 0], xy, 1))
            .collect();
        assert_eq!(copied, expected);
    }

    #[test]
    fn batched_glyph_masks_match_a_canvas_drawn_alone() {
        if !gpu_tests() {
            return;
        }
        let mut gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
        let (sender, updates) = oxreact_types::render::resource_channel();
        sender
            .send(ResourceUpdate::PutFont {
                id: FontInstanceId(1),
                bytes: Arc::from(include_bytes!(
                    "../../../../tests/reftests/cases/r1/_assets/fonts/LiberationMono-Regular.ttf"
                ).as_slice()),
                index: 0,
                size_bits: 36.0f32.to_bits(),
                coords: Arc::new([]),
            })
            .unwrap();
        let draw = |gpu: &mut StaticRenderer, ids: &[NodeId]| {
            for &id in ids {
                sender
                    .send(ResourceUpdate::ResizeCanvas { id, size: [40, 40] })
                    .unwrap();
                for mode in [0, 1] {
                    sender
                        .send(ResourceUpdate::SubmitCanvas {
                            id,
                            stream: shaped_draw(mode),
                        })
                        .unwrap();
                }
            }
            let prefix = gpu.drain_resources(&updates).unwrap();
            ids.iter()
                .map(|&id| gpu.read_canvas(id, prefix, None).unwrap().rgba)
                .collect::<Vec<_>>()
        };
        let alone = draw(&mut gpu, &[NodeId::new(1, 0).unwrap()]).remove(0);
        assert!(alone.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
        let ids: Vec<_> = (2..30).map(|slot| NodeId::new(slot, 0).unwrap()).collect();
        // A cell's offset changes f32 rounding of glyph outlines, which can
        // move an edge pixel's coverage by one 8-bit level, never more.
        for (index, pixels) in draw(&mut gpu, &ids).iter().enumerate() {
            let diffs: Vec<_> = pixels
                .iter()
                .zip(&alone)
                .filter(|(a, b)| a != b)
                .map(|(a, b)| a.abs_diff(*b))
                .collect();
            assert!(
                diffs.iter().all(|&d| d <= 1) && diffs.len() * 100 <= alone.len(),
                "canvas {index}: {diffs:?}"
            );
        }
    }

    #[test]
    fn a_merge_stops_before_its_images_would_overflow_one_raster() {
        if !gpu_tests() {
            return;
        }
        let mut gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
        let (sender, updates) = oxreact_types::render::resource_channel();
        sender
            .send(ResourceUpdate::PutFont {
                id: FontInstanceId(1),
                bytes: Arc::from(include_bytes!(
                    "../../../../tests/reftests/cases/r1/_assets/fonts/LiberationMono-Regular.ttf"
                ).as_slice()),
                index: 0,
                size_bits: 36.0f32.to_bits(),
                coords: Arc::new([]),
            })
            .unwrap();
        // Each glyph run adds a full-canvas coloured mask: 3.1 Mpx here, so
        // ten merge and the eleventh would pass half an 8192x8192 atlas.
        let id = NodeId::new(1, 0).unwrap();
        sender
            .send(ResourceUpdate::ResizeCanvas {
                id,
                size: [2048, 1536],
            })
            .unwrap();
        for _ in 0..12 {
            sender
                .send(ResourceUpdate::SubmitCanvas {
                    id,
                    stream: shaped_draw(0),
                })
                .unwrap();
        }
        let prefix = gpu.drain_resources(&updates).unwrap();
        assert_eq!(
            versions(&gpu, id),
            3,
            "blank, ten merged submits, the last two"
        );
        let pixels = gpu.read_canvas(id, prefix, None).unwrap().rgba;
        assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
    }

    /// drawImage of `source` from `src` to `dst` (x, y, width, height).
    fn draw_canvas_at(source: NodeId, src: [f64; 4], dst: [f64; 4]) -> Arc<[u8]> {
        let mut payload = Vec::new();
        payload.extend(1u32.to_le_bytes());
        payload.extend(source.raw().to_le_bytes());
        for value in src.iter().chain(&dst) {
            payload.extend(value.to_le_bytes());
        }
        jcv1(&[(23, payload)])
    }

    #[test]
    fn a_merged_canvas_keeps_each_state_of_a_source_it_drew_twice() {
        if !gpu_tests() {
            return;
        }
        let mut gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
        let (sender, updates) = oxreact_types::render::resource_channel();
        let [source, sink] = [1, 2].map(|slot| NodeId::new(slot, 0).unwrap());
        sender
            .send(ResourceUpdate::ResizeCanvas {
                id: source,
                size: [8, 8],
            })
            .unwrap();
        sender
            .send(ResourceUpdate::ResizeCanvas {
                id: sink,
                size: [16, 8],
            })
            .unwrap();
        let submit = |id, stream| {
            sender
                .send(ResourceUpdate::SubmitCanvas { id, stream })
                .unwrap()
        };
        let tile = [0.0, 0.0, 8.0, 8.0];
        // One drain, no watermark read: both submits to the sink merge into
        // one scene that rasters after the source has changed.
        submit(source, put_at([0, 0], [8, 8], 3));
        submit(sink, draw_canvas_at(source, tile, tile));
        submit(source, put_at([0, 0], [8, 8], 40));
        submit(sink, draw_canvas_at(source, tile, [8.0, 0.0, 8.0, 8.0]));
        let prefix = gpu.drain_resources(&updates).unwrap();
        assert_eq!(versions(&gpu, sink), 2, "blank, and one merged version");
        assert_eq!(versions(&gpu, source), 3, "the drawn version stays apart");
        let pixels = gpu.read_canvas(sink, prefix, None).unwrap().rgba;
        assert_eq!(
            pixels,
            halves([16, 8], 3, 40),
            "the first draw keeps the first state"
        );
    }
}
