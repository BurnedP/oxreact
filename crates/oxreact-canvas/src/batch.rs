// SPDX-License-Identifier: MIT
//! Many small canvas rasters in one Vello render.
//!
//! A Vello render has a fixed cost of about 0.3 ms on the CPU (resolve,
//! buffer uploads, a dozen compute dispatches, a submit) however small the
//! scene. A page that regenerates hundreds of small canvases in one task
//! (Excalidraw's element caches after a zoom) pays it hundreds of times. So
//! pending replays that do not sample each other share one render: each
//! scene goes into its own cell of a scratch texture, clipped to the cell,
//! and the cells are then copied into the canvases' textures.
//!
//! Cells start on Vello's 16-pixel tile grid, so each canvas is cut into the
//! same tiles as when it rasters alone; only the coordinates are offset.

use vello::{
    Scene,
    kurbo::{Affine, Rect},
    peniko::Fill,
};

use crate::{Colorize, Error, Pending, Renderer};

/// The scratch texture's largest side.
pub const BATCH_SIDE: u32 = 2048;
/// Vello's tile size: cells start on its grid.
const TILE: u32 = 16;

/// Places canvas cells in rows (shelves) of a texture at most
/// [`BATCH_SIDE`] square.
#[derive(Debug, Default)]
pub struct BatchPacker {
    pub(crate) cells: Vec<[u32; 2]>,
    /// The current row: its top, its height and the next free x.
    row_y: u32,
    row_height: u32,
    next_x: u32,
}

impl BatchPacker {
    /// Whether a canvas of `size` may share a render at all.
    pub fn accepts(size: [u32; 2]) -> bool {
        size.iter().all(|&side| side > 0 && side <= BATCH_SIDE / 2)
    }

    /// Place a cell of `size`; false when the texture is full.
    pub fn add(&mut self, [width, height]: [u32; 2]) -> bool {
        if !Self::accepts([width, height]) {
            return false;
        }
        let (width, height) = (width.next_multiple_of(TILE), height.next_multiple_of(TILE));
        let (mut x, mut y) = (self.next_x, self.row_y);
        if x + width > BATCH_SIDE {
            x = 0;
            y += self.row_height;
        }
        if y + height > BATCH_SIDE {
            return false;
        }
        if y != self.row_y {
            self.row_y = y;
            self.row_height = 0;
        }
        self.row_height = self.row_height.max(height);
        self.next_x = x + width;
        self.cells.push([x, y]);
        true
    }

    pub fn len(&self) -> usize {
        self.cells.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// The texture size the placed cells need.
    fn extent(&self, sizes: &[[u32; 2]]) -> [u32; 2] {
        self.cells
            .iter()
            .zip(sizes)
            .fold([1, 1], |[w, h], ([x, y], [cw, ch])| {
                [w.max(x + cw), h.max(y + ch)]
            })
    }
}

impl Renderer {
    /// Run the last rasters of `pendings` in one Vello render, as
    /// [`Renderer::finish`] would one by one. None of them may sample
    /// another's texture, and each must fit [`BatchPacker::accepts`].
    pub fn finish_many(
        &mut self,
        mut pendings: Vec<Pending>,
        colorize: &dyn Colorize,
    ) -> Result<Vec<Option<wgpu::Texture>>, Error> {
        if pendings
            .iter()
            .any(|pending| pending.generation != self.generation)
        {
            for pending in pendings {
                self.discard(pending);
            }
            return Err("a pending canvas replay outlived its Vello renderer".into());
        }
        let rasters: Vec<_> = pendings
            .iter()
            .filter(|p| p.needs_raster())
            .map(|p| p.size)
            .collect();
        let mut packer = BatchPacker::default();
        if !rasters.iter().all(|&size| packer.add(size)) {
            for pending in pendings {
                self.discard(pending);
            }
            return Err("canvas rasters do not fit one batch".into());
        }
        let masks: Vec<_> = pendings
            .iter_mut()
            .flat_map(|p| std::mem::take(&mut p.masks))
            .collect();
        let settled = self.settle(masks, colorize);
        let result = if settled.is_err() || rasters.is_empty() {
            settled
        } else {
            self.raster_pendings(&pendings, &packer)
        };
        let mut finished = Vec::with_capacity(pendings.len());
        for pending in pendings {
            let Pending {
                bitmap,
                overrides,
                changed,
                target,
                generation,
                ..
            } = pending;
            for image in overrides {
                if let Some(vello) = &mut self.vello {
                    vello.unregister_texture(image);
                }
            }
            self.end_pending(generation);
            finished.push(if target.is_some() {
                target
            } else {
                bitmap.filter(|_| changed)
            });
        }
        result.map(|()| finished)
    }

    fn raster_pendings(&mut self, pendings: &[Pending], packer: &BatchPacker) -> Result<(), Error> {
        let jobs: Vec<_> = pendings
            .iter()
            .filter(|p| p.needs_raster())
            .map(|p| {
                let target = p.target.as_ref().expect("a pending raster has a target");
                (&p.batch.scene, p.size, target)
            })
            .collect();
        self.raster_jobs(&jobs, packer)
    }

    /// Raster each `(scene, size, target)` into the cell `packer` placed it
    /// in (in order), with one Vello render, then copy the cells out.
    pub(crate) fn raster_jobs(
        &mut self,
        jobs: &[(&Scene, [u32; 2], &wgpu::Texture)],
        packer: &BatchPacker,
    ) -> Result<(), Error> {
        let scenes: Vec<_> = jobs.iter().map(|&(scene, size, _)| (scene, size)).collect();
        let cells = self.raster_cells(&scenes, packer)?;
        let _cells = crate::timing::span(crate::timing::Stage::Cells);
        let mut encoder = self.device.create_command_encoder(&Default::default());
        for (&(_, size, target), &origin) in jobs.iter().zip(&packer.cells) {
            copy_cell(&mut encoder, &cells, origin, size, target);
        }
        self.queue.submit([encoder.finish()]);
        Ok(())
    }

    /// Raster each `(scene, size)` into the cell `packer` placed it in (in
    /// order), with one Vello render, and return the texture of cells.
    pub(crate) fn raster_cells(
        &mut self,
        scenes: &[(&Scene, [u32; 2])],
        packer: &BatchPacker,
    ) -> Result<wgpu::Texture, Error> {
        let cells_span = crate::timing::span(crate::timing::Stage::Cells);
        let mut scene = Scene::new();
        for (&(job, size), &[x, y]) in scenes.iter().zip(&packer.cells) {
            let [x, y, width, height] = [x, y, size[0], size[1]].map(f64::from);
            scene.push_clip_layer(
                Fill::NonZero,
                Affine::IDENTITY,
                &Rect::new(x, y, x + width, y + height),
            );
            scene.append(job, Some(Affine::translate((x, y))));
            scene.pop_layer();
        }
        let sizes: Vec<_> = scenes.iter().map(|&(_, size)| size).collect();
        let extent = packer.extent(&sizes);
        let cells = self.allocate(extent);
        drop(cells_span);
        self.raster(&scene, extent, &cells)?;
        Ok(cells)
    }
}

/// Copy the `size` cell at `origin` of `cells` to the corner of `target`.
pub(crate) fn copy_cell(
    encoder: &mut wgpu::CommandEncoder,
    cells: &wgpu::Texture,
    [x, y]: [u32; 2],
    [width, height]: [u32; 2],
    target: &wgpu::Texture,
) {
    encoder.copy_texture_to_texture(
        wgpu::TexelCopyTextureInfo {
            texture: cells,
            mip_level: 0,
            origin: wgpu::Origin3d { x, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        },
        target.as_image_copy(),
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_fill_rows_on_the_tile_grid_and_stop_when_full() {
        let mut packer = BatchPacker::default();
        let sizes = [[10, 5], [1000, 40], [1000, 8], [100, 10]];
        for size in sizes {
            assert!(packer.add(size));
        }
        // The last cell no longer fits the first row (2032 + 112 > 2048).
        assert_eq!(packer.cells, [[0, 0], [16, 0], [1024, 0], [0, 48]]);
        assert_eq!(packer.extent(&sizes), [2024, 58]);
        assert!(!BatchPacker::accepts([BATCH_SIDE / 2 + 1, 1]));
        assert!(!BatchPacker::accepts([0, 4]));
        let mut full = BatchPacker::default();
        let side = BATCH_SIDE / 2;
        for _ in 0..4 {
            assert!(full.add([side, side]));
        }
        assert!(!full.add([1, 1]));
        assert_eq!(full.len(), 4);
    }
}
