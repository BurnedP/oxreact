// SPDX-License-Identifier: MIT
//! Canvas bitmaps that are not on the GPU, and how they come back.
//!
//! A canvas version loses its texture in two ways:
//!
//! - Eviction. While the process's canvas bytes exceed the budget
//!   (`canvas_memory`), the least recently used canvases the current frame
//!   has not used are read back into host memory ([`Offloaded::Host`]) and
//!   their textures dropped. A canvas is a bitmap that later draws build on,
//!   and the runtime keeps no recording of how it was drawn, so a host copy
//!   is the only exact way back.
//! - It never had one ([`Offloaded::Blank`]): a resized canvas is
//!   transparent and gets a texture from its first draw, and a draw that
//!   ran the device out of memory leaves its canvas blank.
//!
//! The next use of an evicted canvas (a frame that shows it, a draw into
//! it, a `drawImage` from it, a readback) uploads the bitmap again, byte for
//! byte. A blank canvas needs a texture only for a readback.

use std::sync::mpsc;

use oxreact_paint::{CommittedFrame, ImageSource, Primitive};
use oxreact_types::render::ResourceSeq;

use super::super::{
    canvas_memory::{CanvasKey, eviction_need},
    spill::HostBitmap,
};
use super::{Placement, Resource, Resources, texture};
use crate::{
    scope::{self, Next},
    timing,
};

/// The most canvas failures kept for the page console between two reads.
const MAX_WARNINGS: usize = 32;
/// The most staging memory one eviction batch reads back through.
const SPILL_BATCH: u64 = 64 << 20;

#[derive(Debug)]
pub(in crate::static_scene) enum Offloaded {
    /// The bitmap, kept in host memory.
    Host(HostBitmap),
    /// A transparent bitmap of this size.
    Blank([u32; 2]),
}

impl Offloaded {
    fn size(&self) -> [u32; 2] {
        match self {
            Self::Host(bitmap) => bitmap.size(),
            Self::Blank(size) => *size,
        }
    }
}

/// Bytes of an RGBA8 canvas texture.
pub(super) fn bitmap_bytes(texture: &wgpu::Texture) -> u64 {
    u64::from(texture.width()) * u64::from(texture.height()) * 4
}

impl Resource {
    fn live_at(&self, prefix: ResourceSeq) -> bool {
        self.born <= prefix && self.freed.is_none_or(|seq| prefix < seq)
    }

    /// The size of a blank version, which has no texture yet.
    pub(super) fn blank_size(&self) -> Option<[u32; 2]> {
        match self.offloaded {
            Some(Offloaded::Blank(size)) => Some(size),
            _ => None,
        }
    }

    /// Bytes of this canvas version's textures on the GPU.
    pub(super) fn canvas_bytes(&self) -> u64 {
        self.levels
            .iter()
            .filter(|level| level.slot.is_none())
            .map(|level| bitmap_bytes(&level.texture))
            .sum()
    }
}

/// Where a window's canvas bitmaps are, for memory reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CanvasMemoryStats {
    /// This window's canvas texture bytes on the GPU.
    pub resident_bytes: u64,
    /// Canvas texture bytes on the GPU across the process.
    pub process_bytes: u64,
    /// The process's canvas budget.
    pub budget_bytes: u64,
    /// This window's canvas versions held in host memory.
    pub evicted: usize,
    /// Host memory those evicted bitmaps take.
    pub host_bytes: u64,
    /// This window's canvas versions with no bitmap after a failed allocation.
    pub blank: usize,
}

impl Resources {
    pub fn canvas_stats(&self) -> CanvasMemoryStats {
        let pool = self.memory.pool();
        let mut stats = CanvasMemoryStats {
            resident_bytes: self.memory.resident(),
            process_bytes: pool.used(),
            budget_bytes: pool.budget(),
            ..Default::default()
        };
        for version in self.canvases.values().flatten() {
            match &version.offloaded {
                Some(Offloaded::Host(host)) => {
                    stats.evicted += 1;
                    stats.host_bytes += host.host_bytes() as u64;
                }
                Some(Offloaded::Blank(_)) => stats.blank += 1,
                None => {}
            }
        }
        stats
    }

    /// Canvas failures since the last call, for the page console.
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    pub(super) fn warn(&mut self, message: String) {
        eprintln!("oxreact-gpu: {message}");
        if self.warnings.len() < MAX_WARNINGS {
            self.warnings.push(message);
        }
    }

    /// The bitmap size of the canvas's newest version.
    pub(super) fn current_size(&self, key: CanvasKey) -> Option<[u32; 2]> {
        let version = self.canvases.get(&key)?.last()?;
        match (&version.offloaded, version.levels.first()) {
            (Some(offloaded), _) => Some(offloaded.size()),
            (None, Some(level)) => Some([level.rect[2], level.rect[3]]),
            (None, None) => None,
        }
    }

    /// Mark the canvas's newest version, which has no texture, as a blank
    /// bitmap of `size`.
    pub(super) fn mark_blank(&mut self, key: CanvasKey, size: [u32; 2]) {
        if let Some(version) = self.canvases.get_mut(&key).and_then(|v| v.last_mut()) {
            version.offloaded = Some(Offloaded::Blank(size));
        }
    }

    /// Put back what a submit to `key` draws onto and samples. Returns an
    /// error only for a malformed stream.
    pub(super) fn prepare_submit(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        canvas: &mut oxreact_canvas::Renderer,
        key: CanvasKey,
        stream: &[u8],
    ) -> Result<(), crate::Error> {
        let (document, id) = key;
        let sources = oxreact_canvas::canvas_sources(stream)?;
        self.memory.touch(key);
        for &source in &sources {
            self.memory.touch((document, source));
        }
        let prefix = self.watermark;
        // A blank target or source needs no texture: playback starts from
        // transparent pixels, and a blank source draws nothing.
        if self.is_in_host_memory(key, prefix)
            && !self.ensure_canvas(device, queue, canvas, key, prefix)
        {
            self.warn(format!(
                "canvas {} skipped a draw: no GPU memory to restore its bitmap",
                id.raw()
            ));
        }
        for source in sources.into_iter().filter(|&source| source != id) {
            let source = (document, source);
            if self.is_in_host_memory(source, prefix)
                && !self.ensure_canvas(device, queue, canvas, source, prefix)
            {
                self.warn(format!(
                    "canvas {} drew nothing from canvas {}: no GPU memory for it",
                    id.raw(),
                    source.1.raw()
                ));
            }
        }
        Ok(())
    }

    /// Put back every canvas `frame` shows and mark them used by it. A
    /// canvas that cannot come back stays in host memory and shows nothing.
    pub(in crate::static_scene) fn prepare_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        canvas: &mut oxreact_canvas::Renderer,
        frame: &CommittedFrame,
    ) {
        let prefix = frame.frame.resource_updates;
        for item in frame.frame.display_list.iter() {
            let Primitive::Image(image) = &item.primitive else {
                continue;
            };
            let ImageSource::Canvas { id, .. } = image.source else {
                continue;
            };
            let key = (item.document, id);
            self.memory.touch(key);
            if self.is_in_host_memory(key, prefix)
                && !self.ensure_canvas(device, queue, canvas, key, prefix)
            {
                self.warn(format!(
                    "canvas {} is not shown: no GPU memory for its bitmap",
                    id.raw()
                ));
            }
        }
    }

    /// Make the canvas version live at `prefix` resident. False when it is
    /// still off the GPU.
    pub(in crate::static_scene) fn ensure_canvas(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        canvas: &mut oxreact_canvas::Renderer,
        key: CanvasKey,
        prefix: ResourceSeq,
    ) -> bool {
        let Some(size) = self.offloaded(key, prefix).map(Offloaded::size) else {
            return true;
        };
        let _residency = timing::span(timing::Stage::Residency);
        for retried in [false, true] {
            let (bitmap, failure) = scope::scoped(device, || {
                let bitmap = texture(device, size, crate::SCENE_FORMAT);
                if let Some(Offloaded::Host(host)) = self.offloaded(key, prefix) {
                    upload(queue, &bitmap, host);
                }
                bitmap
            });
            match Next::after(failure, retried) {
                Next::Done => {
                    self.install(key, prefix, bitmap);
                    return true;
                }
                Next::Retry(_) => self.relieve(device, queue, canvas, Some(key)),
                Next::GiveUp(_) => return false,
                Next::Fail(failure) => {
                    self.warn(format!(
                        "canvas {} restore failed: {failure:?}",
                        key.1.raw()
                    ));
                    return false;
                }
            }
        }
        false
    }

    pub(super) fn is_in_host_memory(&self, key: CanvasKey, prefix: ResourceSeq) -> bool {
        matches!(self.offloaded(key, prefix), Some(Offloaded::Host(_)))
    }

    fn offloaded(&self, key: CanvasKey, prefix: ResourceSeq) -> Option<&Offloaded> {
        self.canvases
            .get(&key)?
            .iter()
            .rev()
            .find(|version| version.live_at(prefix))?
            .offloaded
            .as_ref()
    }

    fn install(&mut self, key: CanvasKey, prefix: ResourceSeq, bitmap: wgpu::Texture) {
        let Some(version) = self
            .canvases
            .get_mut(&key)
            .and_then(|versions| versions.iter_mut().rev().find(|v| v.live_at(prefix)))
        else {
            return;
        };
        version.offloaded = None;
        version.levels = vec![Placement {
            view: bitmap.create_view(&Default::default()),
            rect: [0, 0, bitmap.width(), bitmap.height()],
            texture: bitmap,
            slot: None,
        }];
        let bytes = version.canvas_bytes();
        self.memory.add(bytes);
    }

    /// Evict canvases while the process is over its canvas budget.
    pub(in crate::static_scene) fn enforce_budget(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        canvas: &mut oxreact_canvas::Renderer,
    ) {
        if let Some(need) = self.memory.need() {
            self.evict(device, queue, canvas, need);
        }
    }

    /// Give back GPU memory after an allocation failed: Vello's pooled
    /// buffers, which the failure may also have left invalid, and the
    /// canvases the current frame has not used, after lowering the budget to
    /// what the device could hold. `keep` stays resident.
    pub(in crate::static_scene) fn relieve(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        canvas: &mut oxreact_canvas::Renderer,
        keep: Option<CanvasKey>,
    ) {
        canvas.release_vello();
        self.mark_deferred_stale();
        let pool = self.memory.pool();
        let used = pool.used();
        let budget = pool.lower_after_failure(used);
        eprintln!(
            "oxreact-gpu: canvas GPU budget now {} MiB ({} MiB of canvases were on the GPU)",
            budget >> 20,
            used >> 20
        );
        if let Some(key) = keep {
            self.memory.touch(key);
        }
        if let Some(need) = eviction_need(used, budget) {
            self.evict(device, queue, canvas, need);
        }
        let _ = device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(crate::submission_timeout(device.adapter_info().device_type)),
        });
    }

    fn evict(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        canvas: &mut oxreact_canvas::Renderer,
        need: u64,
    ) {
        let _residency = timing::span(timing::Stage::Residency);
        let candidates: Vec<_> = self
            .canvases
            .iter()
            .filter_map(|(key, versions)| {
                // A deferred version's texture is not drawn yet.
                let version = versions
                    .last()
                    .filter(|v| v.freed.is_none() && !v.deferred)?;
                let bytes = version.canvas_bytes();
                (bytes > 0).then_some((*key, bytes))
            })
            .collect();
        let victims = self.memory.plan(candidates, need);
        let mut batch = Vec::new();
        let mut staged = 0;
        for key in victims {
            let Some(version) = self.canvases.get_mut(&key).and_then(|v| v.last_mut()) else {
                continue;
            };
            let Some(level) = version.levels.first() else {
                continue;
            };
            let texture = level.texture.clone();
            staged += bitmap_bytes(&texture);
            batch.push((key, texture));
            if staged >= SPILL_BATCH {
                if !self.spill(device, queue, canvas, std::mem::take(&mut batch)) {
                    return;
                }
                staged = 0;
            }
        }
        if !batch.is_empty() {
            self.spill(device, queue, canvas, batch);
        }
    }

    /// Read `batch` back into host memory and drop the textures. False when
    /// the staging memory could not be allocated or the readback failed.
    fn spill(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        canvas: &mut oxreact_canvas::Renderer,
        batch: Vec<(CanvasKey, wgpu::Texture)>,
    ) -> bool {
        let textures: Vec<_> = batch.iter().map(|(_, texture)| texture).collect();
        match read_back(device, queue, &textures) {
            Ok(pixels) => {
                for ((key, texture), rgba) in batch.iter().zip(pixels) {
                    let size = [texture.width(), texture.height()];
                    let host = HostBitmap::encode(size, &rgba);
                    self.offload(canvas, *key, Offloaded::Host(host));
                }
                true
            }
            Err(error) => {
                eprintln!("oxreact-gpu: canvas eviction stopped: {error}");
                false
            }
        }
    }

    /// Drop the newest version's texture, keeping `offloaded` in its place.
    fn offload(
        &mut self,
        canvas: &mut oxreact_canvas::Renderer,
        key: CanvasKey,
        offloaded: Offloaded,
    ) {
        let Some(version) = self.canvases.get_mut(&key).and_then(|v| v.last_mut()) else {
            return;
        };
        let bytes = version.canvas_bytes();
        version.levels.clear();
        version.offloaded = Some(offloaded);
        self.memory.sub(bytes);
        // Vello holds a registered copy of every canvas a drawImage sampled.
        canvas.forget(key.0, oxreact_canvas::Source::Canvas(key.1));
    }
}

/// Copy tightly packed RGBA8 rows into `bitmap`.
fn upload(queue: &wgpu::Queue, bitmap: &wgpu::Texture, host: &HostBitmap) {
    let [width, height] = host.size();
    queue.write_texture(
        bitmap.as_image_copy(),
        &host.decode(),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        crate::extent(width, height),
    );
}

/// Read each texture back as tightly packed RGBA8 rows, through one
/// submission and one wait.
fn read_back(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    textures: &[&wgpu::Texture],
) -> Result<Vec<Vec<u8>>, crate::Error> {
    let rows = |texture: &wgpu::Texture| {
        let row = texture.width() * 4;
        (
            row,
            row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT),
        )
    };
    let ((buffers, submission), failure) = scope::scoped(device, || {
        let mut encoder = device.create_command_encoder(&Default::default());
        let buffers: Vec<_> = textures
            .iter()
            .map(|texture| {
                let (_, padded) = rows(texture);
                let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("oxreact canvas eviction"),
                    size: u64::from(padded) * u64::from(texture.height()),
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                });
                encoder.copy_texture_to_buffer(
                    texture.as_image_copy(),
                    wgpu::TexelCopyBufferInfo {
                        buffer: &buffer,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(padded),
                            rows_per_image: Some(texture.height()),
                        },
                    },
                    texture.size(),
                );
                buffer
            })
            .collect();
        (buffers, queue.submit([encoder.finish()]))
    });
    if let Some(failure) = failure {
        return Err(failure.into_error());
    }
    let (sender, receiver) = mpsc::channel();
    for buffer in &buffers {
        let sender = sender.clone();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
    }
    let timeout = crate::submission_timeout(device.adapter_info().device_type);
    device.poll(wgpu::PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(timeout),
    })?;
    for _ in &buffers {
        receiver.recv_timeout(timeout)??;
    }
    buffers
        .iter()
        .zip(textures)
        .map(|(buffer, texture)| {
            let (row, padded) = rows(texture);
            let mapped = buffer.slice(..).get_mapped_range()?;
            let mut rgba = Vec::with_capacity(row as usize * texture.height() as usize);
            for line in mapped.chunks_exact(padded as usize) {
                rgba.extend_from_slice(&line[..row as usize]);
            }
            Ok(rgba)
        })
        .collect()
}
