// SPDX-License-Identifier: MIT
//! Canvas bitmaps kept in host memory while their textures are evicted.
//!
//! Canvas bitmaps are mostly runs of one pixel: element caches are largely
//! transparent around their strokes, and fills are flat. Runs of identical
//! pixels are stored once, so an evicted canvas costs host memory in
//! proportion to its detail rather than its area. The encoding is lossless:
//! a restored texture holds the bytes the evicted one held.

/// A header word's low bit: set for a run, clear for literal pixels.
const RUN: u32 = 1;
/// Shorter repeats are cheaper as literals.
const MIN_RUN: usize = 3;
/// A header stores its count in 31 bits.
const MAX_COUNT: usize = (u32::MAX >> 1) as usize;

/// An RGBA8 bitmap's pixels, run-length encoded as 32-bit words: a header
/// `count << 1 | 1` then one pixel for a run, or `count << 1` then `count`
/// pixels for literals.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct HostBitmap {
    size: [u32; 2],
    words: Box<[u32]>,
}

impl HostBitmap {
    /// Encode tightly packed RGBA8 rows of a `size` bitmap.
    pub fn encode(size: [u32; 2], rgba: &[u8]) -> Self {
        assert_eq!(
            rgba.len() as u64,
            u64::from(size[0]) * u64::from(size[1]) * 4,
            "bitmap bytes match its size"
        );
        let pixels: Vec<u32> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| u32::from_ne_bytes(*pixel))
            .collect();
        let mut words = Vec::new();
        let mut literal_start = 0;
        let mut at = 0;
        while at < pixels.len() {
            let pixel = pixels[at];
            let run = pixels[at..]
                .iter()
                .take(MAX_COUNT)
                .take_while(|&&next| next == pixel)
                .count();
            if run >= MIN_RUN {
                push_literals(&mut words, &pixels[literal_start..at]);
                words.extend([header(run) | RUN, pixel]);
                at += run;
                literal_start = at;
            } else {
                at += run;
            }
        }
        push_literals(&mut words, &pixels[literal_start..]);
        Self {
            size,
            words: words.into(),
        }
    }

    pub fn size(&self) -> [u32; 2] {
        self.size
    }

    /// Host memory the encoded pixels take.
    pub fn host_bytes(&self) -> usize {
        self.words.len() * 4
    }

    /// Tightly packed RGBA8 rows, as given to [`HostBitmap::encode`].
    pub fn decode(&self) -> Vec<u8> {
        let [width, height] = self.size.map(|n| n as usize);
        let mut rgba = Vec::with_capacity(width * height * 4);
        let mut words = self.words.iter().copied();
        while let Some(head) = words.next() {
            let count = (head >> 1) as usize;
            if head & RUN == RUN {
                let pixel = words.next().unwrap_or(0).to_ne_bytes();
                for _ in 0..count {
                    rgba.extend_from_slice(&pixel);
                }
            } else {
                for pixel in words.by_ref().take(count) {
                    rgba.extend_from_slice(&pixel.to_ne_bytes());
                }
            }
        }
        rgba
    }
}

fn header(count: usize) -> u32 {
    (count as u32) << 1
}

fn push_literals(words: &mut Vec<u32>, literals: &[u32]) {
    for chunk in literals.chunks(MAX_COUNT) {
        words.push(header(chunk.len()));
        words.extend_from_slice(chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(size: [u32; 2], rgba: &[u8]) -> HostBitmap {
        let bitmap = HostBitmap::encode(size, rgba);
        assert_eq!(bitmap.decode(), rgba, "size {size:?}");
        assert_eq!(bitmap.size(), size);
        bitmap
    }

    #[test]
    fn a_transparent_bitmap_is_one_run() {
        let bitmap = round_trip([1000, 700], &vec![0; 1000 * 700 * 4]);
        assert_eq!(bitmap.host_bytes(), 8);
    }

    #[test]
    fn noise_survives_and_costs_one_header_word() {
        let mut state = 0x2545_f491_u32;
        let rgba: Vec<u8> = (0..64 * 48 * 4)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let bitmap = round_trip([64, 48], &rgba);
        assert_eq!(bitmap.host_bytes(), rgba.len() + 4);
    }

    #[test]
    fn strokes_on_transparency_keep_every_byte() {
        // A 1 px antialiased outline on a transparent 300x200 element cache.
        let [w, h] = [300usize, 200];
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let edge = x == 10 || x == w - 11 || y == 10 || y == h - 11;
                let halo = x == 9 || x == w - 10 || y == 9 || y == h - 10;
                let at = (y * w + x) * 4;
                if edge {
                    rgba[at..at + 4].copy_from_slice(&[30, 30, 30, 255]);
                } else if halo {
                    rgba[at..at + 4].copy_from_slice(&[30, 30, 30, (x % 7 * 30) as u8]);
                }
            }
        }
        let bitmap = round_trip([w as u32, h as u32], &rgba);
        assert!(
            bitmap.host_bytes() < rgba.len() / 10,
            "{}",
            bitmap.host_bytes()
        );
    }

    #[test]
    fn short_repeats_stay_literal_and_long_ones_become_runs() {
        let a = [1, 2, 3, 4];
        let b = [5, 6, 7, 8];
        let pixels = [a, a, b, b, b, a, b, a, a, a, a];
        let rgba = pixels.concat();
        let bitmap = round_trip([pixels.len() as u32, 1], &rgba);
        let word = |p: [u8; 4]| u32::from_ne_bytes(p);
        assert_eq!(
            &*bitmap.words,
            [
                header(2),
                word(a),
                word(a),
                header(3) | RUN,
                word(b),
                header(2),
                word(a),
                word(b),
                header(4) | RUN,
                word(a),
            ]
        );
    }

    #[test]
    fn empty_and_single_pixel_bitmaps_round_trip() {
        round_trip([0, 0], &[]);
        round_trip([1, 1], &[9, 8, 7, 6]);
        round_trip([2, 1], &[9, 8, 7, 6, 9, 8, 7, 6]);
    }
}
