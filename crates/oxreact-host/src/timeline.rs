// SPDX-License-Identifier: MIT

use std::{
    env,
    fs::File,
    io::{BufWriter, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

use oxreact_paint::CommittedFrame;
use oxreact_types::{
    host::{Input, InputTask, KeyKind, PointerKind},
    render::FrameTick,
};
use serde::Serialize;

use crate::{HostError, failure};

const MAX_SAMPLES: usize = 8192;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FrameSample {
    sequence: u64,
    epoch: u64,
    vsync_ns: u64,
    deadline_ns: u64,
    present_at_ns: u64,
    latch_ns: u64,
    /// A Windows winit alarm woke the renderer for this commit deadline.
    #[cfg(windows)]
    pub deadline_wake: bool,
    frame_id: Option<u64>,
    commit_sequence: Option<u64>,
    paint_start_ns: Option<u64>,
    commit_ns: Option<u64>,
    encode_end_ns: Option<u64>,
    submit_ns: Option<u64>,
    /// This latch encoded a new scene, so its present shows new pixels.
    rendered: bool,
    /// Where the render thread spent this tick (`OXREACT_RENDER_TIMING`).
    #[serde(skip_serializing_if = "Option::is_none")]
    split: Option<serde_json::Value>,
}

/// One input as the render thread hands it to the document. A frame whose
/// `commitSequence` is greater than `afterTick` was committed after the
/// document dispatched this input, its default action and its microtasks.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InputSample {
    /// The host's input number (`InputTask::request`), 0 for a boundary update.
    request: u32,
    kind: &'static str,
    /// When the main thread received the OS or test-control event.
    received_ns: u64,
    /// When the render thread queued it for the document.
    dispatched_ns: u64,
    /// The last frame tick queued for the document before this input.
    after_tick: u64,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Recording {
    adapter: String,
    frames: Vec<FrameSample>,
    wheel_ns: Vec<u64>,
    inputs: Vec<InputSample>,
    dropped: usize,
}

pub(crate) struct Timeline {
    start: Instant,
    path: Option<PathBuf>,
    samples: Recording,
    #[cfg(debug_assertions)]
    puffin: Option<(PathBuf, puffin::GlobalFrameView)>,
}

impl Timeline {
    pub fn new() -> Self {
        Self::recording(env::var_os("OXREACT_FRAME_TIMELINE").map(PathBuf::from))
    }

    fn recording(path: Option<PathBuf>) -> Self {
        Self {
            start: Instant::now(),
            path,
            samples: Recording::default(),
            #[cfg(debug_assertions)]
            puffin: env::var_os("OXREACT_PUFFIN_TRACE").map(|path| {
                let view = puffin::GlobalFrameView::default();
                {
                    let mut view = view.lock();
                    view.set_max_recent(MAX_SAMPLES);
                    view.set_pack_frames(false);
                }
                puffin::set_scopes_on(true);
                (PathBuf::from(path), view)
            }),
        }
    }

    pub fn set_adapter(&mut self, adapter: &str) {
        self.samples.adapter = adapter.into();
    }

    pub fn cadence_limit(&self) -> Result<Option<Duration>, HostError> {
        let Some(rate) = self
            .path
            .as_ref()
            .and_then(|_| env::var_os("OXREACT_FRAME_TIMELINE_HZ"))
        else {
            return Ok(None);
        };
        let hz = rate
            .to_str()
            .and_then(|rate| rate.parse::<u32>().ok())
            .filter(|hz| (1..=1000).contains(hz))
            .ok_or_else(|| {
                failure(
                    "FrameTimelineError",
                    "OXREACT_FRAME_TIMELINE_HZ must be 1–1000",
                )
            })?;
        Ok(Some(Duration::from_secs_f64(1.0 / f64::from(hz))))
    }

    fn ns(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.start)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64
    }

    pub fn wheel(&mut self, at: Instant) {
        if self.path.is_some() && self.samples.wheel_ns.len() < MAX_SAMPLES {
            self.samples.wheel_ns.push(self.ns(at));
        }
    }

    /// Record an input the render thread is about to queue for the document,
    /// after the tick `after_tick`.
    pub fn input(&mut self, task: &InputTask, after_tick: u64) {
        if self.path.is_none() {
            return;
        }
        if self.samples.inputs.len() == MAX_SAMPLES {
            self.samples.dropped += 1;
            return;
        }
        self.samples.inputs.push(InputSample {
            request: task.request,
            kind: input_kind(&task.input),
            received_ns: self.ns(task.time),
            dispatched_ns: self.ns(Instant::now()),
            after_tick,
        });
    }

    pub fn latch(&self, tick: FrameTick) -> Option<FrameSample> {
        #[cfg(debug_assertions)]
        if self.puffin.is_some() {
            puffin::GlobalProfiler::lock().new_frame();
        }
        self.path.as_ref().map(|_| FrameSample {
            sequence: tick.sequence,
            epoch: tick.viewport.epoch,
            vsync_ns: self.ns(tick.vsync),
            deadline_ns: self.ns(tick.commit_deadline),
            present_at_ns: self.ns(tick.present_at),
            latch_ns: self.ns(Instant::now()),
            #[cfg(windows)]
            deadline_wake: false,
            frame_id: None,
            commit_sequence: None,
            paint_start_ns: None,
            commit_ns: None,
            encode_end_ns: None,
            submit_ns: None,
            rendered: false,
            split: None,
        })
    }

    pub fn frame(&self, sample: &mut Option<FrameSample>, frame: &CommittedFrame) {
        if let Some(sample) = sample {
            sample.frame_id = Some(frame.id.0);
            if let Some(commit) = frame.publication {
                sample.commit_sequence = Some(commit.sequence);
                sample.paint_start_ns = Some(self.ns(commit.paint_started));
                sample.commit_ns = Some(self.ns(commit.committed));
            }
        }
    }

    pub fn encoded(&self, sample: &mut Option<FrameSample>, rendered: bool) {
        if let Some(sample) = sample {
            sample.encode_end_ns = Some(self.ns(Instant::now()));
            sample.rendered = rendered;
        }
    }

    pub fn finish_frame(&mut self, sample: Option<FrameSample>, submitted: bool) {
        // Taken on every tick, so a tick's record never carries over.
        let split = oxreact_gpu::timing::take();
        if let Some(mut sample) = sample {
            sample.split = split.map(split_json);
            if self.samples.frames.len() == MAX_SAMPLES {
                self.samples.dropped += 1;
                return;
            }
            sample.submit_ns = submitted.then(|| self.ns(Instant::now()));
            self.samples.frames.push(sample);
        }
    }

    pub fn write(self) -> Result<(), HostError> {
        let error = |error: &dyn std::fmt::Display| failure("FrameTimelineError", error);
        if let Some(path) = self.path {
            let mut file = BufWriter::new(File::create(path).map_err(|err| error(&err))?);
            serde_json::to_writer(&mut file, &self.samples).map_err(|err| error(&err))?;
            file.flush().map_err(|err| error(&err))?;
        }
        #[cfg(debug_assertions)]
        if let Some((path, view)) = self.puffin {
            puffin::GlobalProfiler::lock().new_frame();
            puffin::set_scopes_on(false);
            let mut file = BufWriter::new(File::create(path).map_err(|err| error(&err))?);
            view.lock().write(&mut file).map_err(|err| error(&err))?;
            file.flush().map_err(|err| error(&err))?;
        }
        Ok(())
    }
}

/// A tick's render timing as JSON: stage times in microseconds, counts, and
/// one entry per replayed canvas.
fn split_json(split: oxreact_gpu::timing::Split) -> serde_json::Value {
    use oxreact_gpu::timing::{Count, Stage};
    let micros = |duration: Duration| duration.as_micros().min(u128::from(u64::MAX)) as u64;
    let stages: serde_json::Map<_, _> = Stage::ALL
        .iter()
        .map(|&stage| (stage.name().into(), micros(split.stage(stage)).into()))
        .collect();
    let counts: serde_json::Map<_, _> = Count::ALL
        .iter()
        .map(|&count| (count.name().into(), split.count(count).into()))
        .collect();
    let canvases: Vec<_> = split
        .canvases
        .iter()
        .map(|canvas| {
            serde_json::json!({
                "id": canvas.id,
                "w": canvas.size[0],
                "h": canvas.size[1],
                "bytes": canvas.stream_bytes,
                "images": canvas.draw_images,
                "rasters": canvas.rasters,
                "emptyRasters": canvas.empty_rasters,
                "us": micros(canvas.total),
                "velloUs": micros(canvas.vello),
                "gpuUs": micros(canvas.vello_gpu),
            })
        })
        .collect();
    serde_json::json!({ "us": stages, "counts": counts, "canvases": canvases })
}

fn input_kind(input: &Input) -> &'static str {
    match input {
        Input::Pointer { kind, .. } => match kind {
            PointerKind::Down => "pointerdown",
            PointerKind::Move => "pointermove",
            PointerKind::Up => "pointerup",
            PointerKind::Cancel => "pointercancel",
        },
        Input::Wheel { .. } => "wheel",
        Input::Key {
            kind: KeyKind::Down,
            ..
        } => "keydown",
        Input::Key {
            kind: KeyKind::Up, ..
        } => "keyup",
        Input::Ime { .. } => "ime",
        Input::Drop(oxreact_types::host::DropInput::Hover { .. }) => "drophover",
        Input::Drop(oxreact_types::host::DropInput::Leave { .. }) => "dropleave",
        Input::Drop(oxreact_types::host::DropInput::Drop { .. }) => "drop",
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use oxreact_types::{
        NodeId, Point, Size,
        host::{DeltaMode, ImeKind, Modifiers, PointerType},
        render::Viewport,
    };

    use super::*;

    fn tick(sequence: u64, vsync: Instant) -> FrameTick {
        FrameTick {
            sequence,
            vsync,
            present_at: vsync + Duration::from_millis(16),
            commit_deadline: vsync + Duration::from_millis(12),
            viewport: Viewport {
                css: Size {
                    width: 80.0,
                    height: 60.0,
                },
                device: [80, 60],
                scale: 1.0,
                epoch: 1,
            },
        }
    }

    fn task(request: u32, time: Instant, input: Input) -> InputTask {
        InputTask {
            document: oxreact_types::DocumentId::ROOT,
            request,
            target: NodeId::NONE,
            related: NodeId::NONE,
            time,
            modifiers: Modifiers::default(),
            input,
        }
    }

    fn key(kind: KeyKind) -> Input {
        Input::Key {
            kind,
            key: "a".into(),
            code: "KeyA".into(),
            location: 0,
            repeat: false,
            composing: false,
        }
    }

    #[test]
    fn inputs_record_their_receipt_and_the_last_tick_sent_before_them() {
        let mut timeline = Timeline::recording(Some(PathBuf::from("unused.json")));
        // The main thread received the input 5 ms into the recording, which
        // the render thread dispatches some time after.
        timeline.start = Instant::now()
            .checked_sub(Duration::from_millis(50))
            .unwrap();
        let received = timeline.start + Duration::from_millis(5);
        timeline.input(&task(7, received, key(KeyKind::Down)), 3);
        timeline.input(&task(8, received, key(KeyKind::Up)), 3);
        let wheel = Input::Wheel {
            css: Point { x: 1.0, y: 2.0 },
            delta: [0.0, 10.0, 0.0],
            mode: DeltaMode::Pixel,
        };
        timeline.input(&task(9, received, wheel), 4);
        let mut sample = timeline.latch(tick(4, received));
        timeline.encoded(&mut sample, true);
        timeline.finish_frame(sample, true);
        let mut reused = timeline.latch(tick(5, received));
        timeline.encoded(&mut reused, false);
        timeline.finish_frame(reused, true);

        let recording = serde_json::to_value(&timeline.samples).unwrap();
        let inputs = recording["inputs"].as_array().unwrap();
        assert_eq!(inputs.len(), 3);
        assert_eq!(inputs[0]["request"], 7);
        assert_eq!(inputs[0]["kind"], "keydown");
        assert_eq!(inputs[1]["kind"], "keyup");
        assert_eq!(inputs[2]["kind"], "wheel");
        assert_eq!(inputs[0]["receivedNs"], 5_000_000);
        assert_eq!(inputs[0]["afterTick"], 3);
        assert_eq!(inputs[2]["afterTick"], 4);
        assert!(inputs[0]["dispatchedNs"].as_u64().unwrap() >= 5_000_000);
        let frames = recording["frames"].as_array().unwrap();
        assert_eq!(frames[0]["rendered"], true);
        assert_eq!(frames[1]["rendered"], false);
        assert!(frames[1]["submitNs"].is_u64());
    }

    #[test]
    fn a_timeline_without_a_path_records_no_inputs() {
        let mut timeline = Timeline::recording(None);
        timeline.input(&task(1, Instant::now(), key(KeyKind::Down)), 0);
        assert!(timeline.samples.inputs.is_empty());
        assert!(timeline.latch(tick(1, Instant::now())).is_none());
    }

    #[test]
    fn input_kinds_name_the_dom_event_they_start() {
        let pointer = |kind| Input::Pointer {
            kind,
            boundary_update: false,
            scrollbar: false,
            click_count: None,
            id: 1,
            device: PointerType::Mouse,
            primary: true,
            css: Point { x: 0.0, y: 0.0 },
            pressure: 0.0,
            button: 0,
            buttons: 0,
            samples: Box::new([]),
        };
        assert_eq!(input_kind(&pointer(PointerKind::Down)), "pointerdown");
        assert_eq!(input_kind(&pointer(PointerKind::Move)), "pointermove");
        assert_eq!(input_kind(&pointer(PointerKind::Up)), "pointerup");
        assert_eq!(input_kind(&pointer(PointerKind::Cancel)), "pointercancel");
        let ime = Input::Ime {
            kind: ImeKind::Commit,
            text: "日本".into(),
            selection_utf16: None,
        };
        assert_eq!(input_kind(&ime), "ime");
    }
}
