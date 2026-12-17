// Copyright 2022 the Vello Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use guillotiere::{AllocId, AtlasAllocator, size2};
use peniko::ImageData;
use std::collections::HashMap;
use std::collections::hash_map::Entry;

const DEFAULT_ATLAS_SIZE: i32 = 1024;
const MAX_ATLAS_SIZE: i32 = 8192;
const EVICT_AFTER_GENERATIONS: u64 = 2;

#[derive(Default)]
pub struct Images<'a> {
    /// Width of the square image atlas texture.
    pub width: u32,
    /// Height of the square image atlas texture.
    pub height: u32,
    /// Number of resident images evicted during the current resolve pass.
    ///
    /// This is only used for renderer-side debug logging.
    pub evicted: usize,
    /// Images that must be uploaded in the current resolve pass, with atlas locations.
    pub images: &'a [(ImageData, u32, u32)],
}

#[derive(Clone)]
struct ResidentImage {
    image: ImageData,
    alloc_id: AllocId,
    x: u32,
    y: u32,
    dirty: bool,
    last_used_generation: u64,
}

pub(crate) struct ImageCache {
    atlas: AtlasAllocator,
    /// Oxreact: the side length the atlas starts at, and the smallest it
    /// shrinks back to.
    min_size: i32,
    /// Maximum side length for the square image atlas texture.
    max_size: i32,
    /// Oxreact: whether this resolve already repacked a full atlas at its
    /// maximum size.
    repacked_in_resolve: bool,
    /// Monotonic counter for resolve passes, used to track when resident images were last used.
    generation: u64,
    /// Number of resident images evicted during the current resolve pass.
    ///
    /// This is exposed through [`Images::evicted`] for renderer-side debug logging, and also
    /// prevents repeated stale-eviction scans during the same resolve pass.
    evicted_in_resolve: usize,
    /// Map from image blob id to atlas residency.
    map: HashMap<u64, ResidentImage>,
    /// Images that must be uploaded in the current resolve pass, with atlas locations.
    images: Vec<(ImageData, u32, u32)>,
}

impl Default for ImageCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageCache {
    pub(crate) fn new() -> Self {
        Self::new_with_sizes(DEFAULT_ATLAS_SIZE, MAX_ATLAS_SIZE)
    }

    fn new_with_sizes(initial_size: i32, max_size: i32) -> Self {
        Self {
            atlas: AtlasAllocator::new(size2(initial_size, initial_size)),
            min_size: initial_size,
            max_size,
            repacked_in_resolve: false,
            generation: 0,
            evicted_in_resolve: 0,
            map: HashMap::default(),
            images: Vec::default(),
        }
    }

    pub(crate) fn begin_resolve(&mut self) {
        self.shrink_to_live_set();
        self.generation = self.generation.wrapping_add(1);
        self.evicted_in_resolve = 0;
        self.repacked_in_resolve = false;
        self.images.clear();
    }

    /// Oxreact: the atlas a resolve without image patches reports: the
    /// current one, unchanged, with nothing to upload.
    ///
    /// Upstream reports a 0x0 atlas, so the renderer replaces its atlas
    /// texture with a 1x1 one; the next scene with images allocates the
    /// full atlas again, and the images resident in this cache are missing
    /// from it unless the caller marks them dirty. Keeping the size keeps
    /// the texture and its contents. An empty cache still reports 0x0.
    pub(crate) fn unchanged(&self) -> Images<'_> {
        if self.map.is_empty() {
            return Images::default();
        }
        Images {
            width: self.atlas.size().width as u32,
            height: self.atlas.size().height as u32,
            evicted: 0,
            images: &[],
        }
    }

    /// Oxreact: bound the atlas by what recent resolves used. When the
    /// images used in the last [`EVICT_AFTER_GENERATIONS`] resolves would
    /// fill at most a quarter of an atlas half the size, evict the rest and
    /// repack into the smallest such size (at least the initial one). The
    /// quarter leaves room to grow before the next bump, so the size does
    /// not oscillate. Upstream only grows the atlas, up to `max_size`.
    fn shrink_to_live_set(&mut self) {
        let size = self.atlas.size().width;
        if size <= self.min_size {
            return;
        }
        let recent = self.generation.saturating_sub(EVICT_AFTER_GENERATIONS - 1);
        let live: i64 = self
            .map
            .values()
            .filter(|resident| resident.last_used_generation >= recent)
            .map(|resident| i64::from(resident.image.width) * i64::from(resident.image.height))
            .sum();
        let fits = |side: i32| live * 4 <= i64::from(side) * i64::from(side);
        let mut target = size;
        while target / 2 >= self.min_size && fits(target / 2) {
            target /= 2;
        }
        if target == size {
            return;
        }
        for (_id, resident) in self
            .map
            .extract_if(|_, resident| resident.last_used_generation < recent)
        {
            self.atlas.deallocate(resident.alloc_id);
        }
        while target < size && !self.repack_to_size(target) {
            target *= 2;
        }
    }

    pub(crate) fn restart_resolve_pass(&mut self) {
        self.images.clear();
        let previous_generation = self.generation.wrapping_sub(1);
        for resident in self.map.values_mut() {
            if resident.last_used_generation == self.generation {
                resident.last_used_generation = previous_generation;
            }
        }
    }

    pub(crate) fn images(&self) -> Images<'_> {
        Images {
            width: self.atlas.size().width as u32,
            height: self.atlas.size().height as u32,
            evicted: self.evicted_in_resolve,
            images: &self.images,
        }
    }

    pub(crate) fn bump_size(&mut self) -> bool {
        let mut new_size = self.atlas.size().width * 2;
        while new_size <= self.max_size {
            if self.repack_to_size(new_size) {
                self.images.clear();
                return true;
            }
            new_size *= 2;
        }
        // Oxreact: at the maximum size, the images may fit once packed
        // again without the holes evictions left. Try that once per
        // resolve before an image is dropped.
        if !self.repacked_in_resolve {
            self.repacked_in_resolve = true;
            if self.repack_to_size(self.atlas.size().width) {
                self.images.clear();
                return true;
            }
        }
        false
    }

    pub(crate) fn get_or_insert(&mut self, image: &ImageData) -> Option<(u32, u32)> {
        match self.map.entry(image.data.id()) {
            Entry::Occupied(mut occupied) => {
                let resident = occupied.get_mut();
                let xy = (resident.x, resident.y);
                if resident.last_used_generation != self.generation {
                    resident.last_used_generation = self.generation;
                    if resident.dirty {
                        self.images
                            .push((resident.image.clone(), resident.x, resident.y));
                    }
                }
                Some(xy)
            }
            Entry::Vacant(vacant) => {
                let alloc = self
                    .atlas
                    .allocate(size2(image.width as _, image.height as _))?;
                let x = alloc.rectangle.min.x as u32;
                let y = alloc.rectangle.min.y as u32;
                let resident = ResidentImage {
                    image: image.clone(),
                    alloc_id: alloc.id,
                    x,
                    y,
                    dirty: true,
                    last_used_generation: self.generation,
                };
                self.images.push((image.clone(), x, y));
                vacant.insert(resident);
                Some((x, y))
            }
        }
    }

    pub(crate) fn finish_resolve(&mut self) {
        for resident in self.map.values_mut() {
            if resident.last_used_generation == self.generation {
                resident.dirty = false;
            }
        }
    }

    pub(crate) fn mark_dirty(&mut self, image: &ImageData) {
        if let Some(resident) = self.map.get_mut(&image.data.id()) {
            resident.dirty = true;
        }
    }

    pub(crate) fn can_fit_image(&self, image: &ImageData) -> bool {
        image.width <= self.atlas.size().width as u32
            && image.height <= self.atlas.size().height as u32
    }

    pub(crate) fn evict_stale_entries(&mut self) -> bool {
        if self.evicted_in_resolve != 0 {
            return false;
        }
        let Some(stale_before) = self.generation.checked_sub(EVICT_AFTER_GENERATIONS) else {
            return false;
        };
        for (_id, resident) in self
            .map
            .extract_if(|_, resident| resident.last_used_generation < stale_before)
        {
            self.atlas.deallocate(resident.alloc_id);
            self.evicted_in_resolve += 1;
        }
        self.evicted_in_resolve != 0
    }

    /// Oxreact: start the atlas over, empty, at its current size. The
    /// resolve then places every image it needs again, largest first
    /// ([`crate::Resolver`]), instead of dropping one that the holes and
    /// insertion order of a full atlas left no room for.
    pub(crate) fn could_hold(&self, pixels: u64) -> bool {
        let side = u64::try_from(self.max_size).unwrap_or(0);
        self.atlas.size().width == self.max_size && pixels <= side * side
    }

    pub(crate) fn evict_all(&mut self) {
        self.evicted_in_resolve += self.map.len();
        self.map.clear();
        self.atlas = AtlasAllocator::new(self.atlas.size());
        self.images.clear();
    }

    fn repack_to_size(&mut self, size: i32) -> bool {
        let mut atlas = AtlasAllocator::new(size2(size, size));
        let mut entries: Vec<_> = self.map.iter().collect();
        // Oxreact: largest first, which packs far tighter than insertion
        // (id) order when a few images are much wider than the rest.
        entries.sort_by_key(|(id, resident)| {
            let area = u64::from(resident.image.width) * u64::from(resident.image.height);
            (std::cmp::Reverse(area), **id)
        });
        let mut map = HashMap::with_capacity(self.map.len());
        for (id, resident) in entries {
            let Some(alloc) =
                atlas.allocate(size2(resident.image.width as _, resident.image.height as _))
            else {
                return false;
            };
            let mut resident = resident.clone();
            resident.alloc_id = alloc.id;
            resident.x = alloc.rectangle.min.x as u32;
            resident.y = alloc.rectangle.min.y as u32;
            resident.dirty = true;
            map.insert(*id, resident);
        }
        self.atlas = atlas;
        self.map = map;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use peniko::{Blob, ImageAlphaType, ImageFormat};
    use std::sync::Arc;

    fn image(id_byte: u8, width: u32, height: u32) -> ImageData {
        let len = (width * height * 4) as usize;
        ImageData {
            data: Blob::new(Arc::new(vec![id_byte; len])),
            format: ImageFormat::Rgba8,
            width,
            height,
            alpha_type: ImageAlphaType::Alpha,
        }
    }

    #[test]
    fn atlas_size_persists_after_growth() {
        // Oxreact: while the images in use need it. See the shrink tests.
        let mut cache = ImageCache::new_with_sizes(16, 64);
        assert_eq!(cache.atlas.size().width, 16);
        cache.begin_resolve();
        assert!(cache.bump_size());
        assert_eq!(cache.atlas.size().width, 32);
        assert!(cache.get_or_insert(&image(1, 20, 20)).is_some());
        cache.finish_resolve();
        cache.begin_resolve();
        assert_eq!(cache.atlas.size().width, 32);
    }

    #[test]
    fn a_resolve_without_images_reports_the_atlas_unchanged() {
        let mut cache = ImageCache::new_with_sizes(16, 64);
        assert_eq!(cache.unchanged().width, 0, "an empty cache has no atlas");
        let picture = image(1, 20, 20);
        cache.begin_resolve();
        assert!(cache.get_or_insert(&picture).is_none());
        assert!(cache.bump_size());
        let xy = cache.get_or_insert(&picture).unwrap();
        cache.finish_resolve();
        let unchanged = cache.unchanged();
        assert_eq!((unchanged.width, unchanged.height), (32, 32));
        assert!(unchanged.images.is_empty());
        // The image stays resident and clean: nothing to upload again.
        cache.begin_resolve();
        assert_eq!(cache.get_or_insert(&picture), Some(xy));
        assert!(cache.images.is_empty());
    }

    #[test]
    fn the_atlas_shrinks_to_the_images_recent_resolves_used() {
        let mut cache = ImageCache::new_with_sizes(16, 128);
        let large = image(1, 100, 100);
        let small = image(2, 8, 8);
        cache.begin_resolve();
        while cache.get_or_insert(&large).is_none() {
            assert!(cache.bump_size());
        }
        assert!(cache.get_or_insert(&small).is_some());
        cache.finish_resolve();
        assert_eq!(cache.atlas.size().width, 128);
        // The large image is still recent for one more resolve.
        cache.begin_resolve();
        assert!(cache.get_or_insert(&small).is_some());
        cache.finish_resolve();
        assert_eq!(cache.atlas.size().width, 128);
        cache.begin_resolve();
        assert!(cache.get_or_insert(&small).is_some());
        cache.finish_resolve();
        cache.begin_resolve();
        // 64 px of 8x8 fits a quarter of 16x16: back to the initial size,
        // the stale large image evicted, the small one re-uploaded.
        assert_eq!(cache.atlas.size().width, 16);
        assert!(!cache.map.contains_key(&large.data.id()));
        assert!(cache.get_or_insert(&small).is_some());
        assert_eq!(cache.images.len(), 1);
    }

    #[test]
    fn the_atlas_keeps_room_to_grow_after_shrinking() {
        let mut cache = ImageCache::new_with_sizes(16, 128);
        // 40x40 = 1600 px: a quarter of 64x64 is 1024, of 128x128 4096.
        let image_a = image(1, 40, 40);
        cache.begin_resolve();
        while cache.get_or_insert(&image_a).is_none() {
            assert!(cache.bump_size());
        }
        assert_eq!(cache.atlas.size().width, 64);
        cache.finish_resolve();
        for _ in 0..4 {
            cache.begin_resolve();
            assert!(cache.get_or_insert(&image_a).is_some());
            cache.finish_resolve();
        }
        assert_eq!(
            cache.atlas.size().width,
            64,
            "1600 px does not fit a quarter of 32x32"
        );
    }

    #[test]
    fn a_repack_places_the_largest_images_first() {
        // Three 4x4 images then an 8x8 one (in id order): largest first,
        // the 8x8 takes the corner and the small ones fill around it.
        let mut cache = ImageCache::new_with_sizes(12, 12);
        cache.begin_resolve();
        let small: Vec<_> = (1..=3).map(|n| image(n, 4, 4)).collect();
        let large = image(9, 8, 8);
        for image in small.iter().chain([&large]) {
            cache.map.insert(
                image.data.id(),
                ResidentImage {
                    image: image.clone(),
                    alloc_id: cache.atlas.allocate(size2(1, 1)).unwrap().id,
                    x: 0,
                    y: 0,
                    dirty: false,
                    last_used_generation: cache.generation,
                },
            );
        }
        assert!(cache.repack_to_size(12));
        let placed = &cache.map[&large.data.id()];
        assert_eq!((placed.x, placed.y), (0, 0), "the largest image goes first");
    }

    #[test]
    fn evicting_everything_leaves_an_empty_atlas_of_the_same_size() {
        let mut cache = ImageCache::new_with_sizes(16, 16);
        cache.begin_resolve();
        assert!(cache.get_or_insert(&image(1, 12, 12)).is_some());
        cache.evict_all();
        assert!(cache.map.is_empty());
        assert_eq!(cache.atlas.size().width, 16);
        assert!(cache.get_or_insert(&image(2, 16, 16)).is_some());
    }

    #[test]
    fn a_full_atlas_is_repacked_once_per_resolve_before_an_image_is_dropped() {
        let mut cache = ImageCache::new_with_sizes(16, 16);
        cache.begin_resolve();
        assert!(cache.get_or_insert(&image(1, 12, 12)).is_some());
        assert!(cache.bump_size(), "repack at the maximum size");
        assert_eq!(cache.atlas.size().width, 16);
        assert!(!cache.bump_size(), "only once per resolve");
        cache.finish_resolve();
        cache.begin_resolve();
        assert!(cache.bump_size(), "again in the next resolve");
    }

    #[test]
    fn resident_entries_are_reused_across_resolves() {
        let mut cache = ImageCache::new_with_sizes(32, 64);
        let image = image(7, 8, 8);

        cache.begin_resolve();
        let first = cache.get_or_insert(&image).unwrap();
        assert_eq!(cache.images.len(), 1);
        cache.finish_resolve();

        cache.begin_resolve();
        let second = cache.get_or_insert(&image).unwrap();
        assert_eq!(first, second);
        assert_eq!(cache.images.len(), 0);
        assert_eq!(cache.map.len(), 1);
    }

    #[test]
    fn marked_dirty_resident_entries_are_uploaded_again() {
        let mut cache = ImageCache::new_with_sizes(32, 64);
        let image = image(7, 8, 8);

        cache.begin_resolve();
        let first = cache.get_or_insert(&image).unwrap();
        cache.finish_resolve();

        cache.mark_dirty(&image);
        cache.begin_resolve();
        let second = cache.get_or_insert(&image).unwrap();
        assert_eq!(first, second);
        assert_eq!(cache.images.len(), 1);
        assert_eq!(cache.images[0].0.data.id(), image.data.id());
        assert_eq!((cache.images[0].1, cache.images[0].2), first);
        cache.finish_resolve();

        cache.begin_resolve();
        assert_eq!(cache.get_or_insert(&image), Some(first));
        assert_eq!(cache.images.len(), 0);
    }

    #[test]
    fn marked_dirty_unused_entries_stay_dirty() {
        let mut cache = ImageCache::new_with_sizes(32, 64);
        let image = image(7, 8, 8);

        cache.begin_resolve();
        let xy = cache.get_or_insert(&image).unwrap();
        cache.finish_resolve();

        cache.mark_dirty(&image);
        cache.begin_resolve();
        cache.finish_resolve();

        cache.begin_resolve();
        assert_eq!(cache.get_or_insert(&image), Some(xy));
        assert_eq!(cache.images.len(), 1);
    }

    #[test]
    fn stale_entries_can_be_evicted_under_pressure() {
        let mut cache = ImageCache::new_with_sizes(16, 16);
        let image_a = image(1, 10, 10);
        let image_b = image(2, 10, 10);

        cache.begin_resolve();
        assert!(cache.get_or_insert(&image_a).is_some());

        cache.begin_resolve();

        cache.begin_resolve();
        cache.begin_resolve();
        assert!(cache.get_or_insert(&image_b).is_none());
        assert!(cache.evict_stale_entries());
        assert!(cache.get_or_insert(&image_b).is_some());
        assert!(!cache.map.contains_key(&image_a.data.id()));
    }

    #[test]
    fn stale_entries_are_evicted_at_most_once_per_resolve() {
        let mut cache = ImageCache::new_with_sizes(32, 32);
        let image_a = image(1, 8, 8);
        let image_b = image(2, 8, 8);

        cache.begin_resolve();
        assert!(cache.get_or_insert(&image_a).is_some());
        cache.finish_resolve();

        cache.begin_resolve();
        assert!(cache.get_or_insert(&image_b).is_some());
        cache.finish_resolve();

        cache.begin_resolve();
        cache.begin_resolve();
        cache.begin_resolve();

        assert!(cache.evict_stale_entries());
        assert!(!cache.evict_stale_entries());
    }

    #[test]
    fn failed_repack_leaves_existing_residency_unchanged() {
        let mut cache = ImageCache::new_with_sizes(16, 16);
        let image = image(1, 12, 12);

        cache.begin_resolve();
        let xy = cache.get_or_insert(&image).unwrap();

        assert!(!cache.repack_to_size(8));
        assert_eq!(cache.atlas.size().width, 16);
        assert_eq!(cache.get_or_insert(&image), Some(xy));
        assert_eq!(cache.map.len(), 1);
    }
}
