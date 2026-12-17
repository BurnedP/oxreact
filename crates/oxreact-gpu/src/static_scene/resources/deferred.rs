// SPDX-License-Identifier: MIT
//! Canvas rasters deferred to the end of a resource drain.
//!
//! A page that draws many canvases in one task submits each one in pieces:
//! the document journal seals a canvas's run of commands whenever another
//! canvas records. Excalidraw's static canvas, which blits every element's
//! cached canvas, arrives as one submit per element it had to regenerate,
//! and replaying each submit as its own Vello raster and bitmap version
//! costs a full-canvas raster per piece (hundreds per zoom change).
//!
//! So a submit replays its commands into a Vello scene and leaves the raster
//! for later. The canvas gets its new version at once, with the texture the
//! raster will fill, and the next submit to the same canvas extends the same
//! scene. Rasters run at the latest when the drain ends, or before a message
//! that follows a watermark read ([`ResourceMessage::boundary`]): only those
//! prefixes can be named by a frame or a readback, so no frame shows a
//! version whose raster has not run, or a merged version at a prefix inside
//! the merge.
//!
//! Order. A deferred version is sealed (later submits start a new version)
//! once anything samples it: a `drawImage` from it, or a resize or free of
//! its canvas. Every version that samples it then has a later last stream,
//! so finishing in the order of last streams rasters each texture before any
//! raster that reads it.
//!
//! A `drawImage` pins the source as it was at the call. Playback resolves
//! the source to the version live at that submit's prefix and registers
//! that version's own texture with Vello; no version's texture is ever
//! drawn into again, a sealed version cannot be extended, and an image a
//! pending scene registered stays registered until the scene finishes
//! (`oxreact_canvas::Renderer::forget` defers it). So a canvas that draws a
//! source, then draws it again after the source changed, in the same merged
//! scene, shows both states.
//!
//! Memory. A failed GPU allocation drops Vello (see `relieve`), and with it
//! every registration a pending scene relies on. Each deferred version keeps
//! the streams it merged, with the prefix each replayed at, and replays them
//! from its starting pixels into a fresh scene when that happens.
//!
//! [`ResourceMessage::boundary`]: oxreact_types::render::ResourceMessage::boundary

use std::sync::Arc;

use oxreact_canvas::{BatchPacker, Pending, Start, Target};
use oxreact_types::render::ResourceSeq;

use super::super::{canvas_memory::CanvasKey, effects::Effects};
use super::{CanvasInputs, Resources};
use crate::{
    Error,
    scope::{self, Failure},
    timing,
};

/// One canvas version whose last raster has not run.
pub(in crate::static_scene) struct Deferred {
    pub(super) key: CanvasKey,
    /// The sequence number of the version's first submit.
    pub(super) born: ResourceSeq,
    /// The sequence number of its last submit, which orders finishing.
    pub(super) last: ResourceSeq,
    /// Later submits to the canvas may extend it: nothing sampled it yet.
    pub(super) open: bool,
    /// The scene so far, or `None` after Vello was dropped.
    pub(super) replay: Option<Pending>,
    pub(super) chain: Chain,
    /// Canvases with deferred versions this one samples or draws over: it
    /// rasters after them, never in the same batch.
    pub(super) deps: Vec<CanvasKey>,
}

/// Deferred rasters that share one Vello render: none samples another, and
/// their cells fit one scratch texture.
#[derive(Default)]
struct Batch {
    members: Vec<Deferred>,
    keys: std::collections::HashSet<CanvasKey>,
    packer: BatchPacker,
    /// The members' image pixels, kept within one raster's share of
    /// Vello's image atlas.
    image_pixels: u64,
}

impl Batch {
    /// Add `deferred`'s cell if it fits and samples no member; false leaves
    /// the batch unchanged.
    fn admits(&mut self, deferred: &Deferred, size: [u32; 2]) -> bool {
        let images = deferred.replay.as_ref().map_or(0, Pending::image_pixels);
        let crowded = !self.members.is_empty()
            && self.image_pixels + images > oxreact_canvas::RASTER_IMAGE_PIXELS;
        if crowded
            || deferred.deps.iter().any(|key| self.keys.contains(key))
            || !self.packer.add(size)
        {
            return false;
        }
        self.keys.insert(deferred.key);
        self.image_pixels += images;
        true
    }
}

/// What a deferred version replays from after Vello was dropped.
#[derive(Clone)]
pub(in crate::static_scene) struct Chain {
    pub(super) base: Base,
    pub(super) context: oxreact_canvas::Context,
    /// Each stream with the resource prefix it replayed at.
    pub(super) streams: Vec<(ResourceSeq, Arc<[u8]>)>,
}

/// The pixels a deferred version's first submit drew over.
#[derive(Clone)]
pub(in crate::static_scene) enum Base {
    Bitmap(wgpu::Texture),
    Blank([u32; 2]),
}

impl Base {
    fn target(&self) -> Target<'_> {
        match self {
            Self::Bitmap(texture) => Target::Bitmap(texture),
            Self::Blank(size) => Target::Blank(*size),
        }
    }
}

impl Resources {
    /// Stop extending the canvas's open deferred version, if any: something
    /// is about to sample it.
    pub(super) fn seal(&mut self, key: CanvasKey) {
        if let Some(deferred) = self.deferred.iter_mut().find(|d| d.open && d.key == key) {
            deferred.open = false;
        }
    }

    /// The canvas's open deferred version, taken out of the list.
    pub(super) fn take_open(&mut self, key: CanvasKey) -> Option<Deferred> {
        let index = self.deferred.iter().position(|d| d.open && d.key == key)?;
        Some(self.deferred.remove(index))
    }

    /// Drop the canvas's open deferred version without its raster, because
    /// a resize or free replaces it before any frame or readback can show
    /// it: nothing sampled it, and no watermark read happened since it began.
    pub(super) fn drop_open(&mut self, canvas: &mut oxreact_canvas::Renderer, key: CanvasKey) {
        let Some(deferred) = self.take_open(key) else {
            return;
        };
        if let Some(pending) = deferred.replay {
            canvas.discard(pending);
        }
        self.set_deferred_flag(key, deferred.born, false);
    }

    /// Vello was dropped: every pending scene must be replayed.
    pub(super) fn mark_deferred_stale(&mut self) {
        for deferred in &mut self.deferred {
            // Its registrations went with the renderer; nothing to release.
            drop(deferred.replay.take());
        }
    }

    pub(super) fn set_deferred_flag(&mut self, key: CanvasKey, born: ResourceSeq, value: bool) {
        if let Some(version) = self
            .canvases
            .get_mut(&key)
            .and_then(|versions| versions.iter_mut().find(|v| v.born == born))
        {
            version.deferred = value;
        }
    }

    /// The texture a deferred version's raster fills.
    fn deferred_texture(&self, key: CanvasKey, born: ResourceSeq) -> Option<wgpu::Texture> {
        let version = self.canvases.get(&key)?.iter().find(|v| v.born == born)?;
        version.levels.first().map(|level| level.texture.clone())
    }

    /// Run every deferred raster, in an order that rasters each texture
    /// before any raster that samples it.
    pub(in crate::static_scene) fn flush_deferred(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        effects: &Effects,
        canvas: &mut oxreact_canvas::Renderer,
    ) -> Result<(), Error> {
        if self.deferred.is_empty() {
            return Ok(());
        }
        let mut queued = std::mem::take(&mut self.deferred);
        queued.sort_by_key(|d| d.last);
        let mut first_error = None;
        let mut note = |result: Result<(), Error>| {
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        };
        let mut batch = Batch::default();
        for deferred in queued {
            let size = deferred
                .replay
                .as_ref()
                .filter(|pending| !pending.is_stale(canvas) && pending.needs_raster())
                .map(Pending::size)
                .filter(|&size| BatchPacker::accepts(size));
            let Some(size) = size else {
                note(self.finish_batch(device, queue, effects, canvas, std::mem::take(&mut batch)));
                note(self.finish_deferred(device, queue, effects, canvas, deferred));
                continue;
            };
            if !batch.admits(&deferred, size) {
                note(self.finish_batch(device, queue, effects, canvas, std::mem::take(&mut batch)));
                if !batch.admits(&deferred, size) {
                    note(self.finish_deferred(device, queue, effects, canvas, deferred));
                    continue;
                }
            }
            batch.members.push(deferred);
        }
        note(self.finish_batch(device, queue, effects, canvas, batch));
        first_error.map_or(Ok(()), Err)
    }

    /// Finish a batch's rasters with one Vello render.
    fn finish_batch(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        effects: &Effects,
        canvas: &mut oxreact_canvas::Renderer,
        batch: Batch,
    ) -> Result<(), Error> {
        let mut members = batch.members;
        if members.len() <= 1 {
            return members.pop().map_or(Ok(()), |deferred| {
                self.finish_deferred(device, queue, effects, canvas, deferred)
            });
        }
        let textures: Vec<_> = members
            .iter()
            .map(|d| self.deferred_texture(d.key, d.born))
            .collect();
        let pendings: Vec<_> = members
            .iter_mut()
            .map(|d| d.replay.take().expect("a batched raster has a live scene"))
            .collect();
        let _record = timing::enabled().then(|| timing::canvas(0, [0, 0], 0));
        let colorizer = Colorizer { device, effects };
        let (result, failure) = scope::scoped(device, || canvas.finish_many(pendings, &colorizer));
        match scope::Next::after(failure, false) {
            scope::Next::Done => {
                let filled = match result {
                    Ok(filled) => filled,
                    Err(error) => {
                        for deferred in &members {
                            self.set_deferred_flag(deferred.key, deferred.born, false);
                        }
                        return Err(error);
                    }
                };
                for ((deferred, texture), filled) in members.iter().zip(textures).zip(filled) {
                    if let (Some(texture), Some(filled)) = (texture, filled)
                        && filled != texture
                    {
                        copy_bitmap(device, queue, &filled, &texture);
                    }
                    self.set_deferred_flag(deferred.key, deferred.born, false);
                }
                Ok(())
            }
            scope::Next::Retry(_) | scope::Next::GiveUp(_) => {
                // The scenes went with Vello: each member replays alone.
                self.relieve(device, queue, canvas, None);
                let mut first_error = None;
                for deferred in members {
                    if let Err(error) =
                        self.finish_deferred(device, queue, effects, canvas, deferred)
                    {
                        first_error.get_or_insert(error);
                    }
                }
                first_error.map_or(Ok(()), Err)
            }
            scope::Next::Fail(failure) => {
                for deferred in &members {
                    self.set_deferred_flag(deferred.key, deferred.born, false);
                }
                Err(failure.into_error())
            }
        }
    }

    fn finish_deferred(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        effects: &Effects,
        canvas: &mut oxreact_canvas::Renderer,
        mut deferred: Deferred,
    ) -> Result<(), Error> {
        let key = deferred.key;
        let Some(texture) = self.deferred_texture(key, deferred.born) else {
            // Evicted or retired meanwhile: nothing left to fill.
            if let Some(pending) = deferred.replay.take() {
                canvas.discard(pending);
            }
            return Ok(());
        };
        let _record = timing::enabled().then(|| {
            timing::canvas(
                u64::from(key.1.raw()),
                [texture.width(), texture.height()],
                0,
            )
        });
        for retried in [false, true] {
            let live = deferred
                .replay
                .take()
                .filter(|pending| !pending.is_stale(canvas));
            let pending = match live {
                Some(pending) => Ok(pending),
                None => self.rebuild(device, queue, effects, canvas, &deferred),
            };
            let (result, failure) = match pending {
                Ok(pending) => {
                    let colorizer = Colorizer { device, effects };
                    scope::scoped(device, || canvas.finish(pending, &colorizer))
                }
                Err(Rebuild::Gpu(failure)) => (Ok(None), Some(failure)),
                Err(Rebuild::Error(error)) => (Err(error), None),
            };
            match scope::Next::after(failure, retried) {
                scope::Next::Done => {
                    // Done with its raster either way: never left marked.
                    self.set_deferred_flag(key, deferred.born, false);
                    let filled = result?;
                    if let Some(filled) = filled.filter(|filled| *filled != texture) {
                        copy_bitmap(device, queue, &filled, &texture);
                    }
                    return Ok(());
                }
                scope::Next::Retry(_) => {
                    self.relieve(device, queue, canvas, Some(key));
                }
                scope::Next::GiveUp(message) => {
                    self.set_deferred_flag(key, deferred.born, false);
                    self.warn(format!(
                        "canvas {} left incomplete: drawing it ran the GPU out of memory: {message}",
                        key.1.raw()
                    ));
                    return Ok(());
                }
                scope::Next::Fail(failure) => {
                    self.set_deferred_flag(key, deferred.born, false);
                    return Err(failure.into_error());
                }
            }
        }
        Ok(())
    }

    /// Replay a deferred version's streams into a new scene, each at the
    /// prefix it first replayed at.
    pub(super) fn rebuild(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        effects: &Effects,
        canvas: &mut oxreact_canvas::Renderer,
        deferred: &Deferred,
    ) -> Result<Pending, Rebuild> {
        let (document, id) = deferred.key;
        for (prefix, stream) in &deferred.chain.streams {
            let sources = oxreact_canvas::canvas_sources(stream).map_err(Rebuild::Error)?;
            for source in sources {
                if self.is_in_host_memory((document, source), *prefix) {
                    self.ensure_canvas(device, queue, canvas, (document, source), *prefix);
                }
            }
        }
        let (result, failure) = scope::scoped(device, || {
            let mut context = deferred.chain.context.clone();
            let mut start = Start::Fresh(deferred.chain.base.target());
            for (prefix, stream) in &deferred.chain.streams {
                let inputs = CanvasInputs {
                    document,
                    entries: &self.entries,
                    fonts: &self.fonts,
                    canvases: &self.canvases,
                    prefix: *prefix,
                    device,
                    queue,
                    effects,
                };
                let pending = canvas.play(document, id, &mut context, start, stream, &inputs)?;
                start = Start::Continue(Box::new(pending));
            }
            match start {
                Start::Continue(pending) => Ok(*pending),
                Start::Fresh(_) => Err::<Pending, Error>("a deferred canvas has no streams".into()),
            }
        });
        match (result, failure) {
            (Ok(pending), None) => Ok(pending),
            (Err(error), None) => Err(Rebuild::Error(error)),
            (result, Some(failure)) => {
                if let Ok(pending) = result {
                    canvas.discard(pending);
                }
                Err(Rebuild::Gpu(failure))
            }
        }
    }
}

/// Why a deferred version could not be replayed.
pub(super) enum Rebuild {
    /// The GPU ran out of memory or reported a validation error.
    Gpu(Failure),
    Error(Error),
}

/// The text colour pass, for rasters that run after their playback.
pub(super) struct Colorizer<'a> {
    pub(super) device: &'a wgpu::Device,
    pub(super) effects: &'a Effects,
}

impl oxreact_canvas::Colorize for Colorizer<'_> {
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

/// Copy all of `from` into `to`, which has the same size.
fn copy_bitmap(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    from: &wgpu::Texture,
    to: &wgpu::Texture,
) {
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_texture(from.as_image_copy(), to.as_image_copy(), from.size());
    queue.submit([encoder.finish()]);
}
