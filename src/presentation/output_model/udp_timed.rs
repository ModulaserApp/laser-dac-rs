//! UdpTimed adapter — fixed-rate metronomic pacing for UDP-based DACs (e.g. IDN).

use std::time::{Duration, Instant};

use crate::backend::{BackendKind, WriteOutcome};
use crate::device::DacInfo;

use super::super::content_source::ContentSourceKind;
use super::{
    blank_and_close_shutter, drain_via_estimator, LoopCtx, OutputModelAdapter, PreciseWait,
    StepOutcome,
};

const CHUNK_SECS: f64 = 0.010;

/// After a stall, allow `next_send` to lag `now` by up to this many chunk
/// durations so lost time is made up gradually instead of discarded.
const CATCH_UP_CHUNKS: u32 = 3;

/// A wake-up later than this means that sleeping is not punctual here: other
/// work holds the cores, or the timer is coarse.
const LATE_WAKE_LIMIT: Duration = Duration::from_millis(5);

/// How long to poll after such a wake-up before sleeping is tried again.
const POLL_AFTER_LATE_WAKE: Duration = Duration::from_secs(10);

pub(crate) struct UdpTimedAdapter {
    next_send: Instant,
    /// Set after a late wake-up; waits poll until then.
    poll_until: Option<Instant>,
    chunk_points: usize,
    /// pps used to compute the current `chunk_duration`; a change here (even
    /// with the chunk size pinned at the clamp) requires a duration recompute.
    /// Also the rate a retained slice was made for.
    chunk_pps: u32,
    chunk_duration: Duration,
    /// True while a previously-filtered slice is held in `pipeline.cached_slice()`.
    has_retain: bool,
    max_points_per_chunk: usize,
}

impl UdpTimedAdapter {
    pub fn new(backend: &BackendKind) -> Self {
        let max = backend.caps().max_points_per_chunk;
        Self {
            next_send: Instant::now(),
            poll_until: None,
            chunk_points: 0,
            chunk_pps: 0,
            chunk_duration: Duration::from_secs_f64(CHUNK_SECS),
            has_retain: false,
            max_points_per_chunk: max,
        }
    }

    fn wait_mode(&self, now: Instant, system: PreciseWait) -> PreciseWait {
        match self.poll_until {
            Some(until) if now < until => PreciseWait::POLLING,
            _ => system,
        }
    }

    /// `started` tells an oversleep from a backlog, where the deadline had
    /// passed before the wait began.
    fn note_wake(&mut self, started: Instant, deadline: Instant, woke: Instant) {
        if started < deadline && woke.saturating_duration_since(deadline) > LATE_WAKE_LIMIT {
            self.poll_until = Some(woke + POLL_AFTER_LATE_WAKE);
        }
    }

    fn recompute_chunk(&mut self, pps: u32) {
        let pps_f64 = pps as f64;
        let new_chunk = ((pps_f64 * CHUNK_SECS).ceil() as usize).min(self.max_points_per_chunk);
        // Recompute the send period whenever the chunk size OR pps changes. In
        // the clamped regime (chunk pinned at `max_points_per_chunk`, e.g. IDN's
        // 179 points at pps ≥ 17.9k) a pps change leaves the chunk size the same
        // but still shifts the per-chunk duration; guarding on chunk size alone
        // would keep a stale, too-slow send period and cause continuous underrun.
        if new_chunk != self.chunk_points || pps != self.chunk_pps {
            self.chunk_points = new_chunk;
            self.chunk_pps = pps;
            self.chunk_duration = Duration::from_secs_f64(new_chunk as f64 / pps_f64.max(1.0));
        }
    }
}

impl OutputModelAdapter for UdpTimedAdapter {
    fn step(&mut self, ctx: &mut LoopCtx<'_>) -> StepOutcome {
        let started = Instant::now();
        let wait = self.wait_mode(started, ctx.clock.precise_wait());
        if let Err(stopped) = ctx.sleep_until_precise(self.next_send, wait) {
            return stopped;
        }
        let now = Instant::now();
        self.note_wake(started, self.next_send, now);
        // pps may have changed during the sleep — re-read from control. A slice
        // that was refused still goes out at the rate it was made for, because
        // its dark points are a time. The packet after it is due when the one
        // sent now has played, whichever of the two that is.
        if !self.has_retain {
            self.recompute_chunk(ctx.control.pps());
        }
        let pps = self.chunk_pps;
        self.next_send += self.chunk_duration;
        // Bounded catch-up: after a stall (long sleep, backpressure) `next_send`
        // may be far behind `now`. Rather than hard-clamping to `now` — which
        // discards the lost time and permanently drains the device buffer — let
        // `next_send` lag `now` by up to `CATCH_UP_CHUNKS` chunk durations so the
        // backlog is worked off over the next few sends. Clamp only beyond that
        // window to avoid an unbounded send burst.
        let max_lag = self.chunk_duration.saturating_mul(CATCH_UP_CHUNKS);
        let min_next = now.checked_sub(max_lag).unwrap_or(now);
        if self.next_send < min_next {
            self.next_send = min_next;
        }

        // The adapter/source pairing is validated once at construction
        // (`for_backend`); this guard keeps any future wiring mistake a
        // reported error instead of a panic.
        let source = match &mut ctx.source {
            ContentSourceKind::Fifo(s) => s,
            ContentSourceKind::Frame(_) => {
                return super::source_mismatch(ctx, "UdpTimedAdapter");
            }
        };
        source.reserve_buf(self.chunk_points);

        if !self.has_retain {
            if source
                .produce_chunk(self.chunk_points, pps, ctx.is_armed)
                .is_empty()
            {
                return StepOutcome::Continue;
            }
            self.has_retain = true;
        } else if !ctx.is_armed {
            // A disarm can come after the driver last matched the armed state,
            // so that the slice is still here. It can be lit.
            source.blank_cached();
        }

        // Making the slice, or waiting for the device, took time in which a cut
        // can have been requested. Past this point the write is under way.
        if ctx.control.is_cut_requested() {
            source.blank_cached();
        }
        let (n, outcome) = match source.cached_slice() {
            Some(slice) => (slice.len(), ctx.backend.try_write(pps, slice)),
            None => {
                self.has_retain = false;
                return StepOutcome::Continue;
            }
        };

        match outcome {
            Ok(WriteOutcome::Written) => {
                ctx.metrics.mark_write_success();
                source.commit_written(n, ctx.is_armed);
                self.has_retain = false;
            }
            Ok(WriteOutcome::WouldBlock) => {
                ctx.metrics.mark_loop_activity();
                // leave cache; retry on next deadline
            }
            Err(e) if e.is_stopped() => {
                return StepOutcome::Stopped;
            }
            Err(e) if e.is_disconnected() => return super::report_loss(ctx, e),
            Err(e) => {
                log::warn!("write error, disconnecting backend: {e}");
                ctx.backend.abandon();
                return super::report_loss(ctx, e);
            }
        }
        StepOutcome::Continue
    }

    fn on_reconnect(&mut self, info: &DacInfo, _backend: &mut BackendKind) {
        self.next_send = Instant::now();
        self.has_retain = false;
        self.max_points_per_chunk = info.caps.max_points_per_chunk;
        // Force a recompute on next step.
        self.chunk_points = 0;
    }

    fn on_state_change(&mut self, _armed: bool) {
        self.has_retain = false;
    }

    fn drain_and_blank(&mut self, ctx: &mut LoopCtx<'_>, timeout: Duration) {
        drain_via_estimator(ctx, timeout);
        blank_and_close_shutter(ctx);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::backend::{BackendKind, DacBackend, FifoBackend, WriteOutcome};
    use crate::buffer_estimate::{BufferEstimator, SoftwareDecayEstimator};
    use crate::config::IdlePolicy;
    use crate::device::{DacCapabilities, DacType, OutputModel};
    use crate::error::Result as DacResult;
    use crate::point::LaserPoint;
    use crate::presentation::content_source::{ContentSourceKind, FifoContentSource};
    use crate::presentation::engine::PresentationEngine;
    use crate::presentation::output_model::{
        Clock, FakeClock, LoopCtx, OutputModelAdapter, PreciseWait, ShutterState, StepOutcome,
        SystemClock,
    };
    use crate::presentation::session::FrameSessionMetrics;
    use crate::presentation::slice_pipeline::SlicePipeline;
    use crate::presentation::{Frame, TransitionPlan};
    use crate::session::{ControlMsg, SessionControl};

    use super::{UdpTimedAdapter, LATE_WAKE_LIMIT, POLL_AFTER_LATE_WAKE};

    struct FakeFifo {
        caps: DacCapabilities,
        next_outcomes: Arc<Mutex<Vec<WriteOutcome>>>,
        writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
        estimator: SoftwareDecayEstimator,
    }

    impl DacBackend for FakeFifo {
        fn dac_type(&self) -> DacType {
            DacType::Custom("FakeFifo".into())
        }
        fn caps(&self) -> &DacCapabilities {
            &self.caps
        }
        fn connect(&mut self) -> DacResult<()> {
            Ok(())
        }
        fn disconnect(&mut self) -> DacResult<()> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn stop(&mut self) -> DacResult<()> {
            Ok(())
        }
        fn set_shutter(&mut self, _open: bool) -> DacResult<()> {
            Ok(())
        }
    }

    impl FifoBackend for FakeFifo {
        fn try_write_points(
            &mut self,
            _pps: u32,
            points: &[LaserPoint],
        ) -> DacResult<WriteOutcome> {
            let outcome = {
                let mut q = self.next_outcomes.lock().unwrap();
                if q.is_empty() {
                    WriteOutcome::Written
                } else {
                    q.remove(0)
                }
            };
            if outcome == WriteOutcome::Written {
                self.writes.lock().unwrap().push(points.to_vec());
            }
            Ok(outcome)
        }

        fn estimator(&self) -> &dyn BufferEstimator {
            &self.estimator
        }
    }

    fn frame_with_points(n: usize) -> Frame {
        let pts: Vec<LaserPoint> = (0..n)
            .map(|i| LaserPoint::new(i as f32 * 0.001, 0.0, 1000, 1000, 1000, 1000))
            .collect();
        Frame::new(pts)
    }

    #[test]
    fn pps_change_mid_retain_writes_original_chunk_size() {
        const PPS_INITIAL: u32 = 20_000;
        const PPS_AFTER: u32 = 5_000;
        // chunk = ceil(pps * 0.010): 200 then 50.
        let expected_initial_chunk = 200;

        let mut engine =
            PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new())));
        engine.set_pending(frame_with_points(400));
        let mut pipeline = SlicePipeline::new(
            engine,
            std::time::Duration::ZERO,
            None,
            IdlePolicy::Blank,
            0,
        );

        let outcomes = Arc::new(Mutex::new(vec![WriteOutcome::WouldBlock]));
        let writes = Arc::new(Mutex::new(Vec::new()));
        let backend = FakeFifo {
            caps: DacCapabilities {
                pps_min: 1_000,
                pps_max: 100_000,
                max_points_per_chunk: 1_000,
                output_model: OutputModel::UdpTimed,
            },
            next_outcomes: Arc::clone(&outcomes),
            writes: Arc::clone(&writes),
            estimator: SoftwareDecayEstimator::new(),
        };
        let mut backend = BackendKind::Fifo(Box::new(backend));
        let mut adapter = UdpTimedAdapter::new(&backend);

        let (tx, rx) = mpsc::channel::<ControlMsg>();
        let control = SessionControl::new(tx, std::time::Duration::ZERO, PPS_INITIAL);
        let metrics = FrameSessionMetrics::new(true);
        let mut shutter = crate::presentation::output_model::ShutterState::Closed;

        {
            let source = ContentSourceKind::Fifo(&mut pipeline as &mut dyn FifoContentSource);
            let mut ctx = LoopCtx {
                backend: &mut backend,
                source,
                control: &control,
                control_rx: &rx,
                metrics: &metrics,
                shutter_open: &mut shutter,
                error_sink: &mut |_| {},
                target_buffer: std::time::Duration::from_millis(20),
                pps: PPS_INITIAL,
                is_armed: true,
                clock: &SystemClock,
            };
            assert!(matches!(adapter.step(&mut ctx), StepOutcome::Continue));
        }
        // WouldBlock: nothing was written yet, but the cache is retained.
        assert_eq!(writes.lock().unwrap().len(), 0);
        assert!(pipeline.cached_slice().is_some());
        assert_eq!(
            pipeline.cached_slice().unwrap().len(),
            expected_initial_chunk
        );

        // Drop pps so a fresh produce would yield a smaller chunk; queue Written next.
        control.set_pps(PPS_AFTER).unwrap();
        {
            let source = ContentSourceKind::Fifo(&mut pipeline as &mut dyn FifoContentSource);
            let mut ctx = LoopCtx {
                backend: &mut backend,
                source,
                control: &control,
                control_rx: &rx,
                metrics: &metrics,
                shutter_open: &mut shutter,
                error_sink: &mut |_| {},
                target_buffer: std::time::Duration::from_millis(20),
                pps: PPS_AFTER,
                is_armed: true,
                clock: &SystemClock,
            };
            assert!(matches!(adapter.step(&mut ctx), StepOutcome::Continue));
        }

        // The cached buffer (sized for the original pps) is what gets written.
        let writes_v = writes.lock().unwrap();
        assert_eq!(writes_v.len(), 1);
        assert_eq!(writes_v[0].len(), expected_initial_chunk);
    }

    /// Packets of one point that last half a second or a whole one, so that a
    /// slow machine is never late enough for the catch-up to move a deadline.
    #[test]
    fn the_next_packet_is_due_when_the_one_sent_now_has_played() {
        for (old, new) in [(1, 2), (2, 1)] {
            let mut pipeline = SlicePipeline::new(
                PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new()))),
                Duration::ZERO,
                None,
                IdlePolicy::Blank,
                0,
            );
            let mut backend = BackendKind::Fifo(Box::new(FakeFifo {
                caps: DacCapabilities {
                    pps_min: 1,
                    pps_max: 100_000,
                    max_points_per_chunk: 179,
                    output_model: OutputModel::UdpTimed,
                },
                next_outcomes: Arc::new(Mutex::new(vec![
                    WriteOutcome::Written,
                    WriteOutcome::WouldBlock,
                ])),
                writes: Arc::default(),
                estimator: SoftwareDecayEstimator::new(),
            }));
            let mut adapter = UdpTimedAdapter::new(&backend);
            let (tx, rx) = mpsc::channel::<ControlMsg>();
            let control = SessionControl::new(tx, Duration::ZERO, old);
            let mut due_after = |pps: u32| {
                control.set_pps(pps).unwrap();
                let sent = Instant::now();
                adapter.next_send = sent;
                adapter.step(&mut LoopCtx {
                    backend: &mut backend,
                    source: ContentSourceKind::Fifo(&mut pipeline),
                    control: &control,
                    control_rx: &rx,
                    metrics: &FrameSessionMetrics::new(true),
                    shutter_open: &mut ShutterState::Closed,
                    error_sink: &mut |_| {},
                    target_buffer: Duration::from_millis(20),
                    pps,
                    is_armed: true,
                    clock: &SystemClock,
                });
                adapter.next_send - sent
            };
            let one_point_at = |pps| Duration::from_secs(1) / pps;
            let first = due_after(old);
            assert_eq!(due_after(old), one_point_at(old), "refused");
            assert_eq!(due_after(new), one_point_at(old), "the same one again");
            assert_eq!(due_after(new), one_point_at(new), "the first new one");
            assert_eq!(first, one_point_at(old), "the very first");
        }
    }

    /// Regression for the clamped-regime pps change: when the chunk size stays
    /// pinned at `max_points_per_chunk` (IDN's 179 points at pps ≥ 17.9k), a pps
    /// change must still recompute `chunk_duration` — otherwise the send period
    /// is stale and the device is fed at the wrong rate.
    #[test]
    fn pps_change_in_clamped_band_changes_chunk_duration() {
        const MAX: usize = 179; // IDN clamp
        let caps = DacCapabilities {
            pps_min: 1_000,
            pps_max: 100_000,
            max_points_per_chunk: MAX,
            output_model: OutputModel::UdpTimed,
        };
        let backend = FakeFifo {
            caps,
            next_outcomes: Arc::new(Mutex::new(Vec::new())),
            writes: Arc::new(Mutex::new(Vec::new())),
            estimator: SoftwareDecayEstimator::new(),
        };
        let backend = BackendKind::Fifo(Box::new(backend));
        let mut adapter = UdpTimedAdapter::new(&backend);

        // Both pps values are in the clamped band (ceil(pps*0.01) ≥ 179).
        adapter.recompute_chunk(18_000);
        let d1 = adapter.chunk_duration;
        assert_eq!(adapter.chunk_points, MAX);

        adapter.recompute_chunk(30_000);
        let d2 = adapter.chunk_duration;
        assert_eq!(adapter.chunk_points, MAX, "still clamped");

        assert_ne!(
            d1, d2,
            "chunk_duration must change with pps even while chunk size is clamped"
        );
        // 179 / 30000 < 179 / 18000
        assert!(d2 < d1);
    }

    /// After a long stall, `next_send` must be allowed to lag `now` (bounded
    /// catch-up) rather than being hard-clamped to `now`, so lost time is made
    /// up over the next few sends instead of permanently draining the buffer.
    #[test]
    fn stall_allows_bounded_catchup() {
        let mut engine =
            PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new())));
        engine.set_pending(frame_with_points(4_000));
        let mut pipeline = SlicePipeline::new(
            engine,
            std::time::Duration::ZERO,
            None,
            IdlePolicy::Blank,
            0,
        );

        let backend = FakeFifo {
            caps: DacCapabilities {
                pps_min: 1_000,
                pps_max: 100_000,
                max_points_per_chunk: 4_096,
                output_model: OutputModel::UdpTimed,
            },
            next_outcomes: Arc::new(Mutex::new(Vec::new())),
            writes: Arc::new(Mutex::new(Vec::new())),
            estimator: SoftwareDecayEstimator::new(),
        };
        let mut backend = BackendKind::Fifo(Box::new(backend));
        let mut adapter = UdpTimedAdapter::new(&backend);
        // chunk_duration is 10ms by default; catch-up window is 30ms.
        // Simulate a 1s stall: next_send far in the past.
        adapter.next_send = std::time::Instant::now() - std::time::Duration::from_secs(1);

        let (tx, rx) = mpsc::channel::<ControlMsg>();
        let control = SessionControl::new(tx, std::time::Duration::ZERO, 30_000);
        let metrics = FrameSessionMetrics::new(true);
        let mut shutter = crate::presentation::output_model::ShutterState::Closed;
        {
            let source = ContentSourceKind::Fifo(&mut pipeline as &mut dyn FifoContentSource);
            let mut ctx = LoopCtx {
                backend: &mut backend,
                source,
                control: &control,
                control_rx: &rx,
                metrics: &metrics,
                shutter_open: &mut shutter,
                error_sink: &mut |_| {},
                target_buffer: std::time::Duration::from_millis(20),
                pps: 30_000,
                is_armed: true,
                clock: &SystemClock,
            };
            assert!(matches!(adapter.step(&mut ctx), StepOutcome::Continue));
        }

        // Hard-clamp (old behavior) would leave next_send ≈ now (gap ~0). Bounded
        // catch-up keeps it ~30ms (3 × 10ms chunks) behind, so the lag survives.
        //
        // The lag is computed against a fresh `Instant::now()`, so any scheduling
        // delay between the clamp inside `step` and this read only inflates it —
        // the lower bound is what proves the catch-up window was retained. The
        // upper bound only guards against the *unbounded* burst (a regression
        // would leave the full ~1s stall), so it is generous to avoid flaking on
        // a preemption-heavy runner.
        let lag = std::time::Instant::now().saturating_duration_since(adapter.next_send);
        assert!(
            lag >= std::time::Duration::from_millis(20),
            "expected retained catch-up lag, got {lag:?}"
        );
        assert!(
            lag <= std::time::Duration::from_millis(250),
            "catch-up lag must stay bounded, got {lag:?}"
        );
    }

    /// Phase 4 lock-in: UdpTimed produces fixed 10ms slices sized
    /// `ceil(pps * 0.010)` and clamped to `max_points_per_chunk`. Asserted
    /// across both small-MTU (140-point) and large-MTU (IDN-shaped: 4096)
    /// caps so the unification is auditable for either device class.
    #[test]
    fn chunk_size_is_ten_millis_clamped_to_max() {
        for (pps, max, expected) in [
            (30_000_u32, 140_usize, 140_usize), // small-MTU shape: clamped
            (30_000, 4_096, 300),               // IDN shape: ceil(30k*0.010)
            (20_000, 4_096, 200),
            (60_000, 4_096, 600),
        ] {
            let mut engine =
                PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new())));
            engine.set_pending(frame_with_points(8_000));
            let mut pipeline = SlicePipeline::new(
                engine,
                std::time::Duration::ZERO,
                None,
                IdlePolicy::Blank,
                0,
            );

            let writes = Arc::new(Mutex::new(Vec::new()));
            let backend = FakeFifo {
                caps: DacCapabilities {
                    pps_min: 1_000,
                    pps_max: 100_000,
                    max_points_per_chunk: max,
                    output_model: OutputModel::UdpTimed,
                },
                next_outcomes: Arc::new(Mutex::new(Vec::new())),
                writes: Arc::clone(&writes),
                estimator: SoftwareDecayEstimator::new(),
            };
            let mut backend = BackendKind::Fifo(Box::new(backend));
            let mut adapter = UdpTimedAdapter::new(&backend);

            let (tx, rx) = mpsc::channel::<ControlMsg>();
            let control = SessionControl::new(tx, std::time::Duration::ZERO, pps);
            let metrics = FrameSessionMetrics::new(true);
            let mut shutter = crate::presentation::output_model::ShutterState::Closed;

            // Two steps so the second produces a fresh chunk after the first
            // commits its retain.
            for _ in 0..2 {
                let source = ContentSourceKind::Fifo(&mut pipeline as &mut dyn FifoContentSource);
                let mut ctx = LoopCtx {
                    backend: &mut backend,
                    source,
                    control: &control,
                    control_rx: &rx,
                    metrics: &metrics,
                    shutter_open: &mut shutter,
                    error_sink: &mut |_| {},
                    target_buffer: std::time::Duration::from_millis(20),
                    pps,
                    is_armed: true,
                    clock: &SystemClock,
                };
                assert!(matches!(adapter.step(&mut ctx), StepOutcome::Continue));
            }

            let writes_v = writes.lock().unwrap();
            assert!(!writes_v.is_empty(), "no writes for pps={pps} max={max}");
            for chunk in writes_v.iter() {
                assert_eq!(
                    chunk.len(),
                    expected,
                    "pps={pps} max={max}: expected {expected}-point slice"
                );
            }
        }
    }

    fn silent_backend() -> BackendKind {
        BackendKind::Fifo(Box::new(FakeFifo {
            caps: DacCapabilities {
                pps_min: 1_000,
                pps_max: 100_000,
                max_points_per_chunk: 179,
                output_model: OutputModel::UdpTimed,
            },
            next_outcomes: Arc::new(Mutex::new(Vec::new())),
            writes: Arc::new(Mutex::new(Vec::new())),
            estimator: SoftwareDecayEstimator::new(),
        }))
    }

    fn with_ctx<R>(
        clock: &dyn Clock,
        control: &SessionControl,
        control_rx: &mpsc::Receiver<ControlMsg>,
        shutter: &mut ShutterState,
        run: impl FnOnce(&mut LoopCtx<'_>) -> R,
    ) -> R {
        let mut backend = silent_backend();
        let mut pipeline = SlicePipeline::new(
            PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new()))),
            std::time::Duration::ZERO,
            None,
            IdlePolicy::Blank,
            0,
        );
        run(&mut LoopCtx {
            backend: &mut backend,
            source: ContentSourceKind::Fifo(&mut pipeline as &mut dyn FifoContentSource),
            control,
            control_rx,
            metrics: &FrameSessionMetrics::new(true),
            shutter_open: shutter,
            error_sink: &mut |_| {},
            target_buffer: std::time::Duration::from_millis(20),
            pps: 30_000,
            is_armed: true,
            clock,
        })
    }

    /// Virtual clock where each read takes 1 us, so the time not slept is the
    /// time polled. Records every sleep.
    struct TraceClock {
        clock: FakeClock,
        polled: Mutex<std::time::Duration>,
        sleeps: Mutex<Vec<std::time::Duration>>,
    }

    impl TraceClock {
        fn new() -> Self {
            Self {
                clock: FakeClock::new(),
                polled: Mutex::new(std::time::Duration::ZERO),
                sleeps: Mutex::new(Vec::new()),
            }
        }
    }

    impl Clock for TraceClock {
        fn now(&self) -> std::time::Instant {
            let mut polled = self.polled.lock().unwrap();
            *polled += std::time::Duration::from_micros(1);
            self.clock.now() + *polled
        }
        fn sleep(&self, dur: std::time::Duration) {
            self.sleeps.lock().unwrap().push(dur);
            self.clock.sleep(dur);
        }
    }

    fn trace_wait(length: std::time::Duration, wait: PreciseWait) -> TraceClock {
        let clock = TraceClock::new();
        let (tx, rx) = mpsc::channel();
        let control = SessionControl::new(tx, std::time::Duration::ZERO, 30_000);
        let deadline = clock.now() + length;
        let result = with_ctx(&clock, &control, &rx, &mut ShutterState::Closed, |ctx| {
            ctx.sleep_until_precise(deadline, wait)
        });
        assert!(result.is_ok());
        assert!(clock.now() >= deadline, "must not send early");
        clock
    }

    /// Linux with cores to spare must sleep nearly the whole wait. Everything
    /// else keeps polling the last 500 us.
    #[test]
    fn waiting_for_a_chunk_polls_only_where_sleeping_is_not_punctual() {
        use std::time::Duration;

        for cores in [1, 2, 3, 4, 32] {
            let clock = trace_wait(Duration::from_millis(6), PreciseWait::for_system(cores));
            let polled = clock.polled.into_inner().unwrap();
            if cfg!(target_os = "linux") && cores >= 4 {
                assert!(polled <= Duration::from_micros(100), "{cores}: {polled:?}");
            } else {
                assert!(polled >= Duration::from_micros(490), "{cores}: {polled:?}");
            }
        }
    }

    /// The polling wait is the only one on Windows, macOS and small machines.
    /// It must make the same sleeps as the loop it replaced.
    #[test]
    fn polling_wait_sleeps_exactly_like_the_original_loop() {
        use std::time::Duration;

        fn original(clock: &TraceClock, deadline: std::time::Instant) {
            loop {
                let now = clock.now();
                if now >= deadline {
                    return;
                }
                let remaining = deadline.duration_since(now);
                if remaining > Duration::from_micros(500) {
                    clock.sleep(
                        remaining
                            .saturating_sub(Duration::from_micros(500))
                            .min(Duration::from_millis(1)),
                    );
                }
            }
        }

        let mut random = 0x9E37_79B9_7F4A_7C15_u64;
        for _ in 0..2_000 {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            let length = Duration::from_nanos(random % 40_000_000);

            let old = TraceClock::new();
            let deadline = old.now() + length;
            original(&old, deadline);
            let new = trace_wait(length, PreciseWait::POLLING);

            assert_eq!(
                *new.sleeps.lock().unwrap(),
                *old.sleeps.lock().unwrap(),
                "{length:?}"
            );
        }
    }

    #[test]
    fn late_wake_up_polls_for_a_while_and_then_sleeps_again() {
        use std::time::Duration;

        let mut adapter = UdpTimedAdapter::new(&silent_backend());
        let system = PreciseWait::for_system(32);
        let start = std::time::Instant::now();
        let deadline = start + Duration::from_millis(6);

        adapter.note_wake(start, deadline, deadline + LATE_WAKE_LIMIT);
        assert_eq!(adapter.wait_mode(deadline, system), system, "within limit");

        let backlog = deadline + Duration::from_secs(1);
        adapter.note_wake(backlog, deadline, backlog);
        assert_eq!(adapter.wait_mode(backlog, system), system, "no oversleep");

        let woke = deadline + LATE_WAKE_LIMIT + Duration::from_nanos(1);
        adapter.note_wake(start, deadline, woke);
        let end = woke + POLL_AFTER_LATE_WAKE;
        assert_eq!(adapter.wait_mode(woke, system), PreciseWait::POLLING);
        let last = end - Duration::from_nanos(1);
        assert_eq!(adapter.wait_mode(last, system), PreciseWait::POLLING);
        assert_eq!(adapter.wait_mode(end, system), system);
    }

    /// The same through `step`: after an oversleep, the next wait stops
    /// sleeping 500 us before its deadline.
    #[test]
    fn step_polls_after_it_overslept() {
        use std::time::{Duration, Instant};

        struct SleepsUntil {
            wake: Option<Instant>,
            last_read: Mutex<Instant>,
            latest_end: Mutex<Option<Instant>>,
        }
        impl Clock for SleepsUntil {
            fn now(&self) -> Instant {
                let now = Instant::now();
                *self.last_read.lock().unwrap() = now;
                now
            }
            fn sleep(&self, dur: Duration) {
                let end = *self.last_read.lock().unwrap() + dur;
                *self.latest_end.lock().unwrap() = Some(end);
                let wake = self.wake.unwrap_or(end);
                std::thread::sleep(wake.saturating_duration_since(Instant::now()));
            }
        }

        let (tx, rx) = mpsc::channel();
        let control = SessionControl::new(tx, Duration::ZERO, 30_000);
        let mut adapter = UdpTimedAdapter::new(&silent_backend());
        let mut step = |late: Option<Duration>| {
            let deadline = Instant::now() + Duration::from_millis(100);
            let clock = SleepsUntil {
                wake: late.map(|late| deadline + late),
                last_read: Mutex::new(deadline),
                latest_end: Mutex::new(None),
            };
            adapter.next_send = deadline;
            with_ctx(&clock, &control, &rx, &mut ShutterState::Closed, |ctx| {
                assert!(matches!(adapter.step(ctx), StepOutcome::Continue));
            });
            let latest_end = clock.latest_end.into_inner().unwrap();
            (deadline, latest_end, adapter.poll_until)
        };

        let (_, _, poll_until) = step(Some(LATE_WAKE_LIMIT + Duration::from_millis(1)));
        assert!(poll_until.is_some(), "oversleep must be noticed");
        let (deadline, latest_end, _) = step(None);
        assert!(latest_end.unwrap() <= deadline - Duration::from_micros(500));
    }

    /// Disarm and stop must be noticed within one slice, also when they arrive
    /// in the last stretch before the deadline.
    #[test]
    fn disarm_and_stop_are_noticed_within_one_slice_of_the_wait() {
        use std::time::Duration;

        struct ActAt<'a> {
            clock: FakeClock,
            at: std::time::Instant,
            act: &'a (dyn Fn() + Sync),
        }
        impl Clock for ActAt<'_> {
            fn now(&self) -> std::time::Instant {
                self.clock.now()
            }
            fn sleep(&self, dur: Duration) {
                let before = self.clock.now();
                self.clock.sleep(dur);
                if before < self.at && self.clock.now() >= self.at {
                    (self.act)();
                }
            }
        }

        for at_us in [100, 2_500, 4_999, 5_600, 5_990] {
            for stop in [false, true] {
                let (tx, rx) = mpsc::channel();
                let control = SessionControl::new(tx, Duration::ZERO, 30_000);
                control.arm().unwrap();
                while rx.try_recv().is_ok() {}
                let act = || {
                    if stop {
                        control.stop().unwrap();
                    } else {
                        control.disarm().unwrap();
                    }
                };
                let clock = FakeClock::new();
                let start = clock.now();
                let at = start + Duration::from_micros(at_us);
                let clock = ActAt {
                    clock,
                    at,
                    act: &act,
                };
                let mut shutter = ShutterState::Open;

                let wait = clock.precise_wait();
                let result = with_ctx(&clock, &control, &rx, &mut shutter, |ctx| {
                    ctx.sleep_until_precise(start + Duration::from_millis(6), wait)
                });

                let reaction = clock.now() - at;
                assert!(
                    reaction <= wait.sleep_slice,
                    "stop={stop} at {at_us} us took {reaction:?}"
                );
                if stop {
                    assert!(matches!(result, Err(StepOutcome::Stopped)));
                } else {
                    assert!(matches!(result, Err(StepOutcome::StateChanged)));
                    assert_eq!(shutter, ShutterState::Closed);
                }
            }
        }
    }
}
