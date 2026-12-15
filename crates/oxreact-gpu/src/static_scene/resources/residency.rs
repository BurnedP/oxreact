// SPDX-License-Identifier: MIT
//! Canvas bitmaps that are not on the GPU, and how they come back.
//!
//! A canvas version loses its texture when allocating or drawing it ran the
//! device out of memory. The version then stays [`Offloaded::Blank`] until
//! its next use allocates a transparent bitmap again.

use oxreact_types::{DocumentId, NodeId, render::ResourceSeq};

use super::{Placement, Resource, Resources, texture};
use crate::scope::{self, Next};

pub(in crate::static_scene) type CanvasKey = (DocumentId, NodeId);

/// The most canvas failures kept for the page console between two reads.
const MAX_WARNINGS: usize = 32;

#[derive(Debug)]
pub(in crate::static_scene) enum Offloaded {
    /// A transparent bitmap of this size, allocated on next use.
    Blank([u32; 2]),
}

impl Offloaded {
    fn size(&self) -> [u32; 2] {
        match self {
            Self::Blank(size) => *size,
        }
    }
}

impl Resource {
    fn live_at(&self, prefix: ResourceSeq) -> bool {
        self.born <= prefix && self.freed.is_none_or(|seq| prefix < seq)
    }
}

impl Resources {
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

    /// Mark the canvas's newest version as a blank bitmap of `size`.
    pub(super) fn mark_blank(&mut self, key: CanvasKey, size: [u32; 2]) {
        if let Some(version) = self.canvases.get_mut(&key).and_then(|v| v.last_mut()) {
            version.levels.clear();
            version.offloaded = Some(Offloaded::Blank(size));
        }
    }

    /// Put back what a submit to `key` draws onto. Returns an error only for
    /// a malformed stream.
    pub(super) fn prepare_submit(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        canvas: &mut oxreact_canvas::Renderer,
        key: CanvasKey,
        _stream: &[u8],
    ) -> Result<(), crate::Error> {
        let prefix = self.watermark;
        if !self.ensure_canvas(device, queue, canvas, key, prefix) {
            self.warn(format!(
                "canvas {} left blank: no GPU memory for its bitmap",
                key.1.raw()
            ));
        }
        Ok(())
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
        let Some(size) = self.offloaded_size(key, prefix) else {
            return true;
        };
        for retried in [false, true] {
            let (bitmap, failure) =
                scope::scoped(device, || texture(device, size, crate::SCENE_FORMAT));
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

    fn offloaded_size(&self, key: CanvasKey, prefix: ResourceSeq) -> Option<[u32; 2]> {
        self.canvases
            .get(&key)?
            .iter()
            .rev()
            .find(|version| version.live_at(prefix))?
            .offloaded
            .as_ref()
            .map(Offloaded::size)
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
    }

    /// Give back GPU memory after an allocation for `keep` failed: Vello's
    /// pooled buffers, which an out-of-memory error may also have left
    /// invalid, and every resource that was waiting for a submission.
    pub(in crate::static_scene) fn relieve(
        &mut self,
        device: &wgpu::Device,
        _queue: &wgpu::Queue,
        canvas: &mut oxreact_canvas::Renderer,
        _keep: Option<CanvasKey>,
    ) {
        canvas.release_vello();
        let _ = device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(crate::submission_timeout(device.adapter_info().device_type)),
        });
    }
}
