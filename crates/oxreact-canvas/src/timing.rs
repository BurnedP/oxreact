// SPDX-License-Identifier: MIT
//! Render-thread timing, for finding where a frame's time goes.
//!
//! `OXREACT_RENDER_TIMING=1` times the stages of each render-thread tick
//! (canvas replay, Vello, uploads, the window scene, present) with CPU
//! clocks and counts the canvas work. `OXREACT_RENDER_TIMING=sync` also waits
//! for the GPU after each canvas raster, window submit and present blit, so
//! the wait shows how long the GPU ran that work. Sync mode serializes the
//! CPU and the GPU: its frame times are longer than real ones, and only its
//! GPU stages are meant to be read.
//!
//! Wgpu timestamp queries cannot bracket Vello's work: Vello records and
//! submits its own command buffer inside `render_to_texture`, so a marker
//! submitted before it would also count the time the GPU sits idle while
//! the CPU encodes the scene.
//!
//! Each render thread keeps its own record in a thread local. Stages add up
//! across a tick; [`take`] returns the record and starts the next one. With
//! the variable unset every call returns after one load of a cached flag.

use std::{
    cell::RefCell,
    sync::OnceLock,
    time::{Duration, Instant},
};

/// The environment variable that turns timing on: `1` (CPU clocks) or
/// `sync` (CPU clocks plus a GPU wait after each submit).
pub const ENV: &str = "OXREACT_RENDER_TIMING";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Off,
    Cpu,
    Sync,
}

fn parse_mode(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        None | Some("" | "0") => Mode::Off,
        Some("1" | "cpu") => Mode::Cpu,
        Some("sync") => Mode::Sync,
        Some(other) => {
            eprintln!("oxreact-canvas: ignoring {ENV}={other:?}: expected 1, cpu or sync");
            Mode::Off
        }
    }
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| parse_mode(std::env::var(ENV).ok().as_deref()))
}

/// Whether render timing is on.
#[inline]
pub fn enabled() -> bool {
    mode() != Mode::Off
}

/// Whether render timing waits for the GPU after each submit.
#[inline]
pub fn sync() -> bool {
    mode() == Mode::Sync
}

/// A timed part of a render-thread tick. Nested stages are also counted in
/// their parent: `Canvas` is part of `Drain`, which is part of `Latch`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    /// The whole latch: resource drain, frame adoption, retirement.
    Latch,
    /// Applying queued resource messages (canvas submits, uploads).
    Drain,
    /// Replaying canvas command streams, everything included.
    Canvas,
    /// Decoding canvas command streams.
    Decode,
    /// Vello's `render_to_texture` on the CPU: scene resolve, buffer
    /// uploads, command recording, submit.
    Vello,
    /// Allocating canvas bitmap textures.
    Alloc,
    /// Sync mode: the GPU running one Vello raster.
    VelloGpu,
    /// Sync mode: waiting for earlier GPU work before a timed submit.
    SyncWait,
    /// Image, glyph and gradient uploads, and their submit.
    Upload,
    /// Canvas GPU budget: evicting, and restoring evicted canvases.
    Residency,
    /// Retiring freed resources (may wait for the GPU).
    Retire,
    /// Encoding the window scene: `render` on the window renderer.
    Encode,
    /// Window scene preparation on the CPU: instances, paths, canvas
    /// residency of the display list.
    Prepare,
    /// Vello raster of the frame's vector paths (SVG, CSS shapes) into
    /// the path atlas, on the CPU. Part of `Prepare`.
    Paths,
    /// Sync mode: the GPU running the path atlas raster.
    PathsGpu,
    /// Waiting for the previous window frame's GPU work before submitting.
    WindowWait,
    /// Sync mode: the GPU running the window scene.
    WindowGpu,
    /// Presenting: acquire, blit, present.
    Present,
    /// Acquiring the surface texture.
    Acquire,
    /// Sync mode: the GPU running the present blit.
    PresentGpu,
    /// Encoding and submitting the colour passes of deferred glyph masks.
    Colorize,
    /// Building the scene of a batched raster and copying its cells out
    /// (the Vello raster itself is `Vello`).
    Cells,
}

impl Stage {
    pub const ALL: [Stage; 22] = [
        Stage::Latch,
        Stage::Drain,
        Stage::Canvas,
        Stage::Decode,
        Stage::Vello,
        Stage::Alloc,
        Stage::VelloGpu,
        Stage::SyncWait,
        Stage::Upload,
        Stage::Residency,
        Stage::Retire,
        Stage::Encode,
        Stage::Prepare,
        Stage::Paths,
        Stage::PathsGpu,
        Stage::WindowWait,
        Stage::WindowGpu,
        Stage::Present,
        Stage::Acquire,
        Stage::PresentGpu,
        Stage::Colorize,
        Stage::Cells,
    ];

    /// The stage's name in timing output.
    pub fn name(self) -> &'static str {
        match self {
            Stage::Latch => "latch",
            Stage::Drain => "drain",
            Stage::Canvas => "canvas",
            Stage::Decode => "decode",
            Stage::Vello => "vello",
            Stage::Alloc => "alloc",
            Stage::VelloGpu => "velloGpu",
            Stage::SyncWait => "syncWait",
            Stage::Upload => "upload",
            Stage::Residency => "residency",
            Stage::Retire => "retire",
            Stage::Encode => "encode",
            Stage::Prepare => "prepare",
            Stage::Paths => "paths",
            Stage::PathsGpu => "pathsGpu",
            Stage::WindowWait => "windowWait",
            Stage::WindowGpu => "windowGpu",
            Stage::Present => "present",
            Stage::Acquire => "acquire",
            Stage::PresentGpu => "presentGpu",
            Stage::Colorize => "colorize",
            Stage::Cells => "cells",
        }
    }
}

/// A counted quantity of a render-thread tick.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Count {
    /// Canvas command streams replayed.
    Canvases,
    /// Replayed canvases whose every raster drew an empty scene.
    EmptyCanvases,
    /// Vello rasters (`render_to_texture` calls) from canvas replay.
    Rasters,
    /// Vello rasters of an empty scene (a cleared canvas).
    EmptyRasters,
    /// Device pixels Vello rasterized for canvases (width x height summed).
    RasterPixels,
    /// `drawImage` commands replayed.
    DrawImages,
    /// Pixels of the images those commands sample, counted once per
    /// raster: what Vello copies into its image atlas.
    ImagePixels,
    /// Strokes drawn through the CPU hairline rasterizer.
    Hairlines,
    /// Bytes of canvas command streams.
    StreamBytes,
    /// Bytes of images, glyphs and gradients uploaded.
    UploadBytes,
    /// Bytes of canvas bitmap textures allocated.
    AllocBytes,
    /// Images Vello left undrawn because its atlas was full.
    DroppedImages,
}

impl Count {
    pub const ALL: [Count; 12] = [
        Count::Canvases,
        Count::EmptyCanvases,
        Count::Rasters,
        Count::EmptyRasters,
        Count::RasterPixels,
        Count::DrawImages,
        Count::ImagePixels,
        Count::Hairlines,
        Count::StreamBytes,
        Count::UploadBytes,
        Count::AllocBytes,
        Count::DroppedImages,
    ];

    /// The count's name in timing output.
    pub fn name(self) -> &'static str {
        match self {
            Count::Canvases => "canvases",
            Count::EmptyCanvases => "emptyCanvases",
            Count::Rasters => "rasters",
            Count::EmptyRasters => "emptyRasters",
            Count::RasterPixels => "rasterPixels",
            Count::DrawImages => "drawImages",
            Count::ImagePixels => "imagePixels",
            Count::Hairlines => "hairlines",
            Count::StreamBytes => "streamBytes",
            Count::UploadBytes => "uploadBytes",
            Count::AllocBytes => "allocBytes",
            Count::DroppedImages => "droppedImages",
        }
    }
}

/// One canvas replay within a tick.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CanvasRecord {
    pub id: u64,
    pub size: [u32; 2],
    pub stream_bytes: u64,
    pub draw_images: u64,
    pub rasters: u64,
    pub empty_rasters: u64,
    /// The whole replay, Vello and GPU waits included.
    pub total: Duration,
    pub vello: Duration,
    pub vello_gpu: Duration,
}

/// Everything one render-thread tick recorded.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Split {
    pub stages: [Duration; Stage::ALL.len()],
    pub counts: [u64; Count::ALL.len()],
    pub canvases: Vec<CanvasRecord>,
}

impl Split {
    pub fn stage(&self, stage: Stage) -> Duration {
        self.stages[stage as usize]
    }

    pub fn count(&self, count: Count) -> u64 {
        self.counts[count as usize]
    }
}

#[derive(Default)]
struct Recorder {
    split: Split,
    canvas: Option<(CanvasRecord, Instant)>,
}

thread_local! {
    static RECORDER: RefCell<Recorder> = RefCell::new(Recorder::default());
}

/// Add `elapsed` to `stage`, and to the canvas being replayed.
pub fn add(stage: Stage, elapsed: Duration) {
    if !enabled() {
        return;
    }
    RECORDER.with_borrow_mut(|recorder| {
        recorder.split.stages[stage as usize] += elapsed;
        if let Some((canvas, _)) = &mut recorder.canvas {
            match stage {
                Stage::Vello => canvas.vello += elapsed,
                Stage::VelloGpu => canvas.vello_gpu += elapsed,
                _ => {}
            }
        }
    });
}

/// Add `amount` to `count`, and to the canvas being replayed.
pub fn count(count: Count, amount: u64) {
    if !enabled() {
        return;
    }
    RECORDER.with_borrow_mut(|recorder| {
        recorder.split.counts[count as usize] += amount;
        if let Some((canvas, _)) = &mut recorder.canvas {
            match count {
                Count::DrawImages => canvas.draw_images += amount,
                Count::Rasters => canvas.rasters += amount,
                Count::EmptyRasters => canvas.empty_rasters += amount,
                _ => {}
            }
        }
    });
}

/// Times a stage from its creation until it is dropped.
#[derive(Debug)]
#[must_use = "a span times until it is dropped"]
pub struct Span {
    stage: Stage,
    start: Option<Instant>,
}

/// Start timing `stage`; the time is added when the span drops.
#[inline]
pub fn span(stage: Stage) -> Span {
    Span {
        stage,
        start: enabled().then(Instant::now),
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some(start) = self.start {
            add(self.stage, start.elapsed());
        }
    }
}

/// Times one canvas replay; ends the canvas record when dropped.
#[derive(Debug)]
#[must_use = "a canvas span records until it is dropped"]
pub struct CanvasSpan {
    active: bool,
}

/// Start the record of replaying canvas `id` (`size` device pixels) from a
/// stream of `stream_bytes`.
pub fn canvas(id: u64, size: [u32; 2], stream_bytes: u64) -> CanvasSpan {
    if !enabled() {
        return CanvasSpan { active: false };
    }
    RECORDER.with_borrow_mut(|recorder| {
        let record = CanvasRecord {
            id,
            size,
            stream_bytes,
            ..CanvasRecord::default()
        };
        recorder.canvas = Some((record, Instant::now()));
    });
    count(Count::Canvases, 1);
    count(Count::StreamBytes, stream_bytes);
    CanvasSpan { active: true }
}

impl Drop for CanvasSpan {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        RECORDER.with_borrow_mut(|recorder| {
            let Some((mut record, start)) = recorder.canvas.take() else {
                return;
            };
            record.total = start.elapsed();
            recorder.split.stages[Stage::Canvas as usize] += record.total;
            if record.rasters > 0 && record.rasters == record.empty_rasters {
                recorder.split.counts[Count::EmptyCanvases as usize] += 1;
            }
            recorder.split.canvases.push(record);
        });
    }
}

/// Wait for the GPU to finish everything submitted so far, adding the wait
/// to `stage`. Does nothing outside sync mode.
pub fn gpu_wait(device: &wgpu::Device, stage: Stage) {
    if !sync() {
        return;
    }
    let start = Instant::now();
    let _ = device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(Duration::from_secs(5)),
    });
    add(stage, start.elapsed());
}

/// The record of this thread since the last call, or `None` while timing
/// is off.
pub fn take() -> Option<Split> {
    if !enabled() {
        return None;
    }
    Some(RECORDER.with_borrow_mut(|recorder| std::mem::take(&mut recorder.split)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mode_comes_from_the_variable() {
        assert_eq!(parse_mode(None), Mode::Off);
        assert_eq!(parse_mode(Some("")), Mode::Off);
        assert_eq!(parse_mode(Some("0")), Mode::Off);
        assert_eq!(parse_mode(Some("1")), Mode::Cpu);
        assert_eq!(parse_mode(Some(" cpu ")), Mode::Cpu);
        assert_eq!(parse_mode(Some("sync")), Mode::Sync);
        assert_eq!(parse_mode(Some("yes")), Mode::Off);
    }

    #[test]
    fn stage_and_count_tables_follow_the_enum_order() {
        for (index, stage) in Stage::ALL.iter().enumerate() {
            assert_eq!(*stage as usize, index, "{}", stage.name());
        }
        for (index, count) in Count::ALL.iter().enumerate() {
            assert_eq!(*count as usize, index, "{}", count.name());
        }
    }
}
