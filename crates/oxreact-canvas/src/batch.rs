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

use crate::{Error, Pending, Renderer};

/// The scratch texture's largest side.
pub const BATCH_SIDE: u32 = 2048;
/// Vello's tile size: cells start on its grid.
const TILE: u32 = 16;

/// Places canvas cells in rows (shelves) of a texture at most
/// [`BATCH_SIDE`] square.
#[derive(Debug, Default)]
pub struct BatchPacker {
    cells: Vec<[u32; 2]>,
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
        pendings: Vec<Pending>,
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
        let result = if rasters.is_empty() {
            Ok(())
        } else {
            self.raster_cells(&pendings, &packer, &rasters)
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

    fn raster_cells(
        &mut self,
        pendings: &[Pending],
        packer: &BatchPacker,
        sizes: &[[u32; 2]],
    ) -> Result<(), Error> {
        let rastered: Vec<_> = pendings.iter().filter(|p| p.needs_raster()).collect();
        let mut scene = Scene::new();
        for (pending, &[x, y]) in rastered.iter().zip(&packer.cells) {
            let [width, height] = pending.size;
            let [x, y, width, height] = [x, y, width, height].map(f64::from);
            scene.push_clip_layer(
                Fill::NonZero,
                Affine::IDENTITY,
                &Rect::new(x, y, x + width, y + height),
            );
            scene.append(&pending.batch.scene, Some(Affine::translate((x, y))));
            scene.pop_layer();
        }
        let extent = packer.extent(sizes);
        let cells = self.allocate(extent);
        self.raster(&scene, extent, &cells)?;
        let mut encoder = self.device.create_command_encoder(&Default::default());
        for (pending, &[x, y]) in rastered.iter().zip(&packer.cells) {
            let target = pending
                .target
                .as_ref()
                .expect("a pending raster has a target");
            let [width, height] = pending.size;
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &cells,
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
        self.queue.submit([encoder.finish()]);
        Ok(())
    }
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
