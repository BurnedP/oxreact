// SPDX-License-Identifier: MIT

use std::time::{Duration, Instant};

use oxreact_js::document::DocumentTask;
use oxreact_types::render::{FrameDemand, FrameRequest, FrameTick, Viewport};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
    mpsc::Sender,
};

pub(crate) const DEFAULT_REFRESH: Duration = Duration::from_nanos(16_666_667);

/// Experiment, not a setting: a fixed commit lead in milliseconds, in place
/// of the measured encode time clamped to half an interval. A lead longer
/// than the document needs to commit makes the render thread take the
/// previous tick's frame, one frame behind.
pub(crate) const COMMIT_LEAD_ENV: &str = "OXREACT_COMMIT_LEAD_MS";

fn commit_lead(value: Option<&str>) -> Option<Duration> {
    let ms = value?.trim().parse::<f64>().ok()?;
    (ms.is_finite() && ms > 0.0 && ms < 1000.0).then(|| Duration::from_secs_f64(ms / 1000.0))
}

pub(crate) struct FrameClock {
    /// Redraws wait for the clock's next present time instead of the
    /// compositor's frame callback (X11, macOS and Windows).
    self_paced: bool,
    /// Use the monitor's reported cadence rather than estimating it from
    /// successive submissions on a platform whose redraws already use our timer.
    nominal_pacing: bool,
    nominal: Duration,
    interval: Duration,
    encode: Duration,
    last_present: Option<Instant>,
    last_vsync: Option<Instant>,
    last_target: Option<Instant>,
    minimum_interval: Option<Duration>,
    /// The last tick presented nothing, so no compositor frame callback
    /// will pace the next one.
    unpresented: bool,
    sequence: u64,
    /// [`COMMIT_LEAD_ENV`].
    lead: Option<Duration>,
}

impl FrameClock {
    pub fn new(self_paced: bool) -> Self {
        Self {
            self_paced,
            nominal_pacing: false,
            nominal: DEFAULT_REFRESH,
            interval: DEFAULT_REFRESH,
            encode: Duration::from_millis(2),
            last_present: None,
            last_vsync: None,
            last_target: None,
            minimum_interval: None,
            unpresented: false,
            sequence: 0,
            lead: commit_lead(std::env::var(COMMIT_LEAD_ENV).ok().as_deref()),
        }
    }

    #[cfg(any(target_os = "macos", test))]
    pub fn use_nominal_pacing(&mut self) {
        self.nominal_pacing = true;
    }

    pub fn refresh(&mut self, nominal: Duration) {
        let nominal = nominal.max(self.minimum_interval.unwrap_or_default());
        if nominal != self.nominal {
            self.nominal = nominal;
            self.reset();
        }
    }

    pub fn limit_refresh(&mut self, interval: Option<Duration>) {
        self.minimum_interval = interval;
    }

    /// Whether the compositor's frame callbacks pace redraws. A capped
    /// cadence paces itself with a timer. Waiting there for the callback of
    /// the commit just presented only delays each tick until the compositor's
    /// next repaint, up to a display refresh, and a tick that slips past half
    /// an interval restarts the cadence and loses a period.
    pub fn compositor_paced(&self) -> bool {
        self.minimum_interval.is_none()
    }

    pub fn reset(&mut self) {
        self.interval = self.nominal;
        self.last_present = None;
        self.last_target = None;
    }

    pub fn tick(&mut self, vsync: Instant, viewport: Viewport) -> FrameTick {
        self.sequence += 1;
        let vsync = self.last_vsync.map_or(vsync, |last| last.max(vsync));
        self.last_vsync = Some(vsync);
        let interval = if self.unpresented {
            self.nominal
        } else {
            self.interval
        };
        let mut present_at = vsync + interval;
        if self.nominal_pacing || self.minimum_interval.is_some() || self.unpresented {
            // Keep the cadence anchored across ordinary event-loop jitter,
            // while starting a fresh interval after a stall or an idle gap.
            if let Some(previous) = self.last_target
                && vsync >= previous
                && vsync - previous < interval / 2
            {
                present_at = previous + interval;
            }
        }
        self.last_target = Some(present_at);
        let lead = match self.lead {
            Some(lead) => lead.clamp(interval / 8, interval * 15 / 16),
            None => self.encode.clamp(interval / 8, interval / 2),
        };
        FrameTick {
            sequence: self.sequence,
            vsync,
            present_at,
            commit_deadline: present_at - lead,
            viewport,
        }
    }

    /// A tick whose frame was already on screen skipped its present.
    pub fn skipped_present(&mut self) {
        self.unpresented = true;
        self.last_present = None;
    }

    pub fn presented(&mut self, at: Instant, encode: Duration) {
        self.unpresented = false;
        self.encode = (self.encode * 3 + encode) / 4;
        let previous = self.last_present.replace(at);
        if self.self_paced
            && !self.nominal_pacing
            && self.minimum_interval.is_none()
            && let Some(previous) = previous
        {
            let observed = at.saturating_duration_since(previous);
            if (self.nominal / 2..=self.nominal * 3 / 2).contains(&observed) {
                self.interval = (self.interval * 7 + observed) / 8;
            }
        }
    }

    pub fn next_redraw(&self, tick: FrameTick, now: Instant) -> Instant {
        if self.self_paced || self.minimum_interval.is_some() || self.unpresented {
            tick.present_at.max(now)
        } else {
            now
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct FrameWake(Arc<AtomicU8>);

impl FrameWake {
    pub fn pair(notify: impl Fn() + Send + Sync + 'static) -> (Self, FrameDemand) {
        let wake = Self::default();
        let pending = Arc::clone(&wake.0);
        let demand = FrameDemand::with_reason(move |reason| {
            pending.fetch_or(reason as u8, Ordering::Release);
            notify();
        });
        (wake, demand)
    }

    pub fn requested(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }

    pub fn work_requested(&self) -> bool {
        self.pending_reasons() & !(FrameRequest::CaretBlink as u8) != 0
    }

    pub fn pending_reasons(&self) -> u8 {
        self.0.load(Ordering::Acquire)
    }

    pub fn require_tick(&self) {
        self.0.fetch_or(FrameRequest::Work as u8, Ordering::Release);
    }

    pub fn begin_tick(&self) {
        self.0.store(0, Ordering::Release);
    }
}

/// Keep at most one tick in the runner's channel while it is executing JS.
/// A resize or redraw replaces any follow-up tick still on the render thread.
pub(crate) struct TickChannel {
    sender: Sender<DocumentTask>,
    pub wake: FrameWake,
    busy: bool,
    latest: Option<FrameTick>,
    /// The sequence of the last tick sent to the document, 0 before the first.
    sent: u64,
}

impl TickChannel {
    pub fn new(sender: Sender<DocumentTask>, wake: FrameWake) -> Self {
        Self {
            sender,
            wake,
            busy: false,
            latest: None,
            sent: 0,
        }
    }

    pub fn sender(&self) -> &Sender<DocumentTask> {
        &self.sender
    }

    pub fn busy(&self) -> bool {
        self.busy
    }

    /// The last tick sent to the document. Inputs and ticks share the
    /// document's queue, so the document dispatches an input sent after this
    /// tick before it commits any later one.
    pub fn sent_sequence(&self) -> u64 {
        self.sent
    }

    pub fn offer(&mut self, tick: FrameTick) -> bool {
        self.latest = Some(tick);
        self.send_ready()
    }

    pub fn committed(&mut self) -> bool {
        self.busy = false;
        self.send_ready()
    }

    pub fn discard_pending(&mut self) {
        self.latest = None;
    }

    fn send_ready(&mut self) -> bool {
        if !self.busy
            && let Some(tick) = self.latest.take()
        {
            self.wake.begin_tick();
            self.busy = self.sender.send(tick.into()).is_ok();
            if self.busy {
                self.sent = tick.sequence;
            }
            return self.busy;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxreact_types::Size;
    use std::sync::mpsc;

    fn viewport(epoch: u64) -> Viewport {
        Viewport {
            css: Size {
                width: 320.0,
                height: 240.0,
            },
            device: [320, 240],
            scale: 1.0,
            epoch,
        }
    }

    #[test]
    fn a_fixed_commit_lead_replaces_the_encode_estimate() {
        assert_eq!(commit_lead(None), None);
        assert_eq!(commit_lead(Some("x")), None);
        assert_eq!(commit_lead(Some("0")), None);
        assert_eq!(commit_lead(Some(" 15 ")), Some(Duration::from_millis(15)));
        let mut clock = FrameClock::new(true);
        clock.lead = Some(Duration::from_millis(15));
        let vsync = Instant::now();
        let tick = clock.tick(vsync, viewport(1));
        assert_eq!(
            tick.present_at - tick.commit_deadline,
            Duration::from_millis(15)
        );
        clock.lead = Some(Duration::from_millis(40));
        let tick = clock.tick(vsync + DEFAULT_REFRESH, viewport(1));
        assert_eq!(
            tick.present_at - tick.commit_deadline,
            DEFAULT_REFRESH * 15 / 16
        );
    }

    #[test]
    fn blink_requests_a_tick_but_only_app_work_interrupts_idle() {
        let (wake, demand) = FrameWake::pair(|| {});
        demand.request(FrameRequest::CaretBlink);
        assert!(wake.requested());
        assert!(!wake.work_requested());

        demand.request(FrameRequest::Mutation);
        assert!(wake.work_requested());
        assert_eq!(
            wake.pending_reasons(),
            FrameRequest::CaretBlink as u8 | FrameRequest::Mutation as u8
        );
        wake.begin_tick();
        demand.begin_tick();
        assert!(!wake.requested());

        demand.request_frame();
        demand.request(FrameRequest::CaretBlink);
        assert!(wake.work_requested());
    }

    #[test]
    fn x11_uses_refresh_and_fifo_samples_with_a_deadline_before_present() {
        let now = Instant::now();
        let mut clock = FrameClock::new(true);
        clock.refresh(Duration::from_millis(10));
        let first = clock.tick(now, viewport(1));
        assert_eq!(first.vsync, now);
        assert_eq!(first.present_at, now + Duration::from_millis(10));
        assert!(first.vsync < first.commit_deadline && first.commit_deadline < first.present_at);
        assert_eq!(
            clock.next_redraw(first, first.commit_deadline),
            first.present_at
        );
        clock.presented(first.present_at, Duration::from_millis(1));
        let present = first.present_at + Duration::from_millis(12);
        clock.presented(present, Duration::from_millis(1));
        let next = clock.tick(present, viewport(2));
        assert_eq!(next.sequence, 2);
        assert_eq!(next.present_at - present, Duration::from_micros(10_250));
        clock.reset();
        assert_eq!(
            clock.tick(present, viewport(2)).present_at - present,
            Duration::from_millis(10)
        );
        assert_eq!(FrameClock::new(false).next_redraw(first, now), now);
    }

    #[test]
    fn a_skipped_present_paces_the_next_redraw_by_the_clock() {
        let now = Instant::now();
        let mut clock = FrameClock::new(false);
        let tick = clock.tick(now, viewport(1));
        assert_eq!(clock.next_redraw(tick, now), now);
        clock.skipped_present();
        assert_eq!(clock.next_redraw(tick, now), tick.present_at);
        assert_eq!(
            clock.next_redraw(tick, tick.present_at + DEFAULT_REFRESH),
            tick.present_at + DEFAULT_REFRESH
        );
        clock.presented(now, Duration::from_millis(1));
        assert_eq!(clock.next_redraw(tick, now), now);
    }

    #[test]
    fn skipped_presents_keep_display_cadence_across_redraw_jitter() {
        let start = Instant::now();
        let refresh = Duration::from_nanos(8_333_333);
        let mut clock = FrameClock::new(true);
        clock.refresh(refresh);
        clock.presented(start, Duration::from_millis(1));
        clock.presented(start + Duration::from_millis(9), Duration::from_millis(1));
        let first = clock.tick(start + Duration::from_millis(9), viewport(1));
        clock.skipped_present();

        for step in 1..=5 {
            let previous_target = first.present_at + refresh * (step - 1);
            let wake = previous_target + Duration::from_micros(600);
            let tick = clock.tick(wake, viewport(1));
            assert_eq!(tick.present_at, previous_target + refresh);
            assert_eq!(clock.next_redraw(tick, wake), tick.present_at);
            clock.skipped_present();
        }

        let wake = start + Duration::from_secs(1);
        let after_idle = clock.tick(wake, viewport(1));
        assert_eq!(after_idle.present_at, wake + refresh);

        clock.reset();
        let wake = after_idle.present_at + Duration::from_micros(200);
        assert_eq!(clock.tick(wake, viewport(2)).present_at, wake + refresh);
    }

    #[test]
    fn nominal_pacing_keeps_real_presents_in_phase_across_redraw_jitter() {
        let start = Instant::now();
        let refresh = Duration::from_nanos(8_333_333);
        let encode = Duration::from_millis(1);
        let mut clock = FrameClock::new(true);
        clock.use_nominal_pacing();
        clock.refresh(refresh);

        // The gap includes the cost of delivering our own redraw. It must
        // not become the estimate of the display's refresh period.
        clock.presented(start, encode);
        let last_present = start + Duration::from_millis(11);
        clock.presented(last_present, encode);
        let first = clock.tick(last_present, viewport(1));
        assert_eq!(first.present_at - first.vsync, refresh);

        for step in 1..=5 {
            let previous_target = first.present_at + refresh * (step - 1);
            let wake = previous_target + Duration::from_micros(1800);
            let tick = clock.tick(wake, viewport(1));
            assert_eq!(tick.present_at, previous_target + refresh);
            assert_eq!(clock.next_redraw(tick, wake), tick.present_at);
            clock.presented(tick.commit_deadline + encode, encode);
        }

        let slower = Duration::from_nanos(16_666_667);
        clock.refresh(slower);
        let resized = start + Duration::from_millis(100);
        assert_eq!(
            clock.tick(resized, viewport(2)).present_at,
            resized + slower
        );
    }

    #[test]
    fn only_an_uncapped_cadence_waits_for_compositor_frame_callbacks() {
        let mut clock = FrameClock::new(false);
        assert!(clock.compositor_paced());
        clock.limit_refresh(Some(DEFAULT_REFRESH));
        assert!(!clock.compositor_paced());
        clock.limit_refresh(None);
        assert!(clock.compositor_paced());
    }

    #[test]
    fn capped_presents_keep_their_phase_across_redraw_jitter() {
        let start = Instant::now();
        let mut clock = FrameClock::new(true);
        clock.limit_refresh(Some(DEFAULT_REFRESH));
        let first = clock.tick(start, viewport(1));
        let actual = first.present_at + Duration::from_millis(2);
        clock.presented(start, Duration::from_millis(1));
        clock.presented(actual, Duration::from_millis(1));
        let next = clock.tick(actual, viewport(1));
        assert_eq!(next.vsync, actual);
        assert_eq!(next.present_at, first.present_at + DEFAULT_REFRESH);
        let after_idle = start + Duration::from_secs(1);
        assert_eq!(
            clock.tick(after_idle, viewport(1)).present_at,
            after_idle + DEFAULT_REFRESH
        );
    }

    #[test]
    fn a_slow_document_gets_only_the_newest_queued_tick() {
        let now = Instant::now();
        let mut clock = FrameClock::new(false);
        let (send, receive) = mpsc::channel();
        let mut channel = TickChannel::new(send, FrameWake::default());
        assert_eq!(channel.sent_sequence(), 0);
        for epoch in 1..=3 {
            assert!(channel.offer(clock.tick(now, viewport(epoch))));
        }
        let event = receive.try_recv().unwrap();
        assert!(matches!(
            event,
            DocumentTask::Frame(FrameTick { sequence: 1, .. })
        ));
        assert!(receive.try_recv().is_err());
        assert_eq!(channel.sent_sequence(), 1, "held ticks are not sent yet");
        assert!(channel.committed());
        assert_eq!(channel.sent_sequence(), 3);
        let event = receive.try_recv().unwrap();
        assert!(matches!(
            event,
            DocumentTask::Frame(FrameTick {
                sequence: 3,
                viewport: Viewport { epoch: 3, .. },
                ..
            })
        ));
    }

    #[test]
    fn an_input_reaches_the_document_before_every_tick_after_the_last_sent() {
        use oxreact_types::{
            NodeId,
            host::{Input, InputTask, KeyKind},
        };

        let now = Instant::now();
        let mut clock = FrameClock::new(false);
        let (send, receive) = mpsc::channel();
        let mut channel = TickChannel::new(send, FrameWake::default());
        assert!(channel.offer(clock.tick(now, viewport(1))));
        assert!(channel.offer(clock.tick(now, viewport(1))));
        let after = channel.sent_sequence();
        assert_eq!(after, 1);
        channel
            .sender()
            .send(DocumentTask::Input {
                coordinates: None,
                task: InputTask {
                    document: oxreact_types::DocumentId::ROOT,
                    request: 7,
                    target: NodeId::NONE,
                    related: NodeId::NONE,
                    time: now,
                    modifiers: Default::default(),
                    input: Input::Key {
                        kind: KeyKind::Down,
                        key: "a".into(),
                        code: "KeyA".into(),
                        location: 0,
                        repeat: false,
                        composing: false,
                    },
                },
                reply: None,
            })
            .unwrap();
        assert!(channel.committed());
        let order: Vec<_> = receive
            .try_iter()
            .map(|task| match task {
                DocumentTask::Frame(tick) => Some(tick.sequence),
                DocumentTask::Input { .. } => None,
                _ => unreachable!(),
            })
            .collect();
        // The tick held while the document was busy goes out after the input,
        // so its commit, and any later one, includes the input's changes.
        assert_eq!(order, [Some(1), None, Some(2)]);
        assert!(channel.sent_sequence() > after);
    }
}
