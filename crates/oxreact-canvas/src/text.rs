// SPDX-License-Identifier: MIT
//! Glyph coverage masks whose raster waits for the canvas's last raster.
//!
//! Text in a solid colour draws in three steps: Vello rasters the glyphs in
//! white into a coverage mask, the document renderer's coverage transfer
//! turns the mask into colour ([`Colorize`]), and the canvas scene draws the
//! result as an image. Each `fillText` used to pay a Vello render of its
//! own, about 0.3 ms however short the text. Now the playback only records
//! the mask's scene and allocates both textures; the masks of every canvas
//! finished together raster in shared Vello renders (`batch.rs`), and their
//! colour passes go out in one submit, before the canvas rasters that sample
//! them.

use vello::Scene;

use crate::{BatchPacker, Error, Renderer};

/// Encodes the document renderer's grayscale coverage transfer: `mask`
/// (white glyph coverage) in `color` (straight sRGB) into `target`, a
/// texture from [`crate::Inputs::text_target`] of the same size.
pub trait Colorize {
    fn colorize_into(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        mask: &wgpu::Texture,
        color: [f32; 4],
        target: &wgpu::Texture,
    );
}

/// One deferred glyph mask and the colour pass that consumes it.
pub(crate) struct TextMask {
    pub(crate) scene: Scene,
    pub(crate) size: [u32; 2],
    /// Where Vello rasters the coverage.
    pub(crate) mask: wgpu::Texture,
    pub(crate) color: [f32; 4],
    /// What the canvas scene samples, filled by the colour pass.
    pub(crate) output: wgpu::Texture,
}

impl Renderer {
    /// Raster `masks` and encode their colour passes, all submitted before
    /// any later raster.
    pub(crate) fn settle(
        &mut self,
        masks: Vec<TextMask>,
        colorize: &dyn Colorize,
    ) -> Result<(), Error> {
        if masks.is_empty() {
            return Ok(());
        }
        let mut cells = Vec::new();
        let mut packer = BatchPacker::default();
        for mask in &masks {
            if packer.add(mask.size) {
                cells.push(mask);
                continue;
            }
            if BatchPacker::accepts(mask.size) {
                self.raster_into_cells(&cells, &packer)?;
                cells.clear();
                packer = BatchPacker::default();
                packer.add(mask.size);
                cells.push(mask);
            } else {
                self.raster(&mask.scene, mask.size, &mask.mask)?;
            }
        }
        self.raster_into_cells(&cells, &packer)?;
        let _colorize = crate::timing::span(crate::timing::Stage::Colorize);
        let mut encoder = self.device.create_command_encoder(&Default::default());
        for mask in &masks {
            colorize.colorize_into(&mut encoder, &mask.mask, mask.color, &mask.output);
        }
        self.queue.submit([encoder.finish()]);
        Ok(())
    }

    fn raster_into_cells(
        &mut self,
        masks: &[&TextMask],
        packer: &BatchPacker,
    ) -> Result<(), Error> {
        match masks {
            [] => Ok(()),
            [mask] => self.raster(&mask.scene, mask.size, &mask.mask),
            _ => {
                let jobs: Vec<_> = masks
                    .iter()
                    .map(|mask| (&mask.scene, mask.size, &mask.mask))
                    .collect();
                self.raster_jobs(&jobs, packer)
            }
        }
    }
}
