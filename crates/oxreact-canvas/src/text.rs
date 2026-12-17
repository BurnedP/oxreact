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

use crate::{BatchPacker, Error, Renderer, batch::copy_cell};

/// Encodes the document renderer's grayscale coverage transfer.
pub trait Colorize {
    /// For each `(cell, colour)`, the transfer of `masks`' white glyph
    /// coverage in that cell (`[x, y, width, height]`) in the colour
    /// (straight sRGB), into the same cell of a new texture of `masks`'
    /// size, which it returns. Pixels outside every cell are unspecified.
    fn colorize_cells(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        masks: &wgpu::Texture,
        cells: &[([u32; 4], [f32; 4])],
    ) -> wgpu::Texture;
}

/// One deferred glyph mask and the colour pass that consumes it.
pub(crate) struct TextMask {
    pub(crate) scene: Scene,
    pub(crate) size: [u32; 2],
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
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let mut cells = Vec::new();
        let mut packer = BatchPacker::default();
        for mask in &masks {
            if packer.add(mask.size) {
                cells.push(mask);
                continue;
            }
            self.colorize_masks(&mut encoder, &cells, &packer, colorize)?;
            cells.clear();
            packer = BatchPacker::default();
            if packer.add(mask.size) {
                cells.push(mask);
            } else {
                // Too large to share: a texture of its own, one cell.
                packer.cells.push([0, 0]);
                self.colorize_masks(&mut encoder, &[mask], &packer, colorize)?;
                packer = BatchPacker::default();
            }
        }
        self.colorize_masks(&mut encoder, &cells, &packer, colorize)?;
        let _colorize = crate::timing::span(crate::timing::Stage::Colorize);
        self.queue.submit([encoder.finish()]);
        Ok(())
    }

    /// Raster `masks` into the cells `packer` placed them in, then encode
    /// their colour passes and the copies into their output textures.
    fn colorize_masks(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        masks: &[&TextMask],
        packer: &BatchPacker,
        colorize: &dyn Colorize,
    ) -> Result<(), Error> {
        if masks.is_empty() {
            return Ok(());
        }
        let scenes: Vec<_> = masks.iter().map(|mask| (&mask.scene, mask.size)).collect();
        let coverage = self.raster_cells(&scenes, packer)?;
        let _colorize = crate::timing::span(crate::timing::Stage::Colorize);
        let cells: Vec<_> = masks
            .iter()
            .zip(&packer.cells)
            .map(|(mask, &[x, y])| ([x, y, mask.size[0], mask.size[1]], mask.color))
            .collect();
        let colored = colorize.colorize_cells(encoder, &coverage, &cells);
        for (mask, &origin) in masks.iter().zip(&packer.cells) {
            copy_cell(encoder, &colored, origin, mask.size, &mask.output);
        }
        Ok(())
    }
}
