//! UsbFrameSwap adapter — atomic frame upload to double-buffered DACs (Helios).

use std::time::{Duration, Instant};

use crate::backend::{BackendKind, WriteOutcome};
use crate::device::{DacCapabilities, DacInfo};
use crate::error::{Error, StallKind};

use super::super::content_source::ContentSourceKind;
use super::{LoopCtx, OutputModelAdapter, StepOutcome};

/// Number of consecutive transient (non-disconnect) write errors tolerated by
/// retrying the cached frame before escalating to a full disconnect. A single
/// bulk-write hiccup (e.g. one rusb `Timeout`) should not tear down the whole
/// connection for ≥150 ms.
const MAX_TRANSIENT_WRITE_RETRIES: u32 = 3;

/// Fixed part of the frame-swap stall ceiling, on top of the play time of the
/// frames the device may still be working through (see
/// [`UsbFrameSwapAdapter::stall_ceiling`]).
///
/// It absorbs everything that is not frame play time: the USB status
/// round-trip, OS scheduling of this thread, and the device noticing the end
/// of a frame. It matches `NetworkFifoAdapter`'s `WOULDBLOCK_STALL_TIMEOUT`,
/// the crate's existing "device stopped making progress" bound.
const FRAME_STALL_MARGIN: Duration = Duration::from_secs(2);

/// Play time of one frame: `points / pps`.
///
/// `pps` is clamped into the device's advertised range first, because that is
/// the rate the backend encodes (Helios clamps to `7..=65535`): a request
/// above `pps_max` plays *slower* than requested and the unclamped rate would
/// underestimate how long the device is busy.
fn frame_play_time(points: usize, pps: u32, caps: &DacCapabilities) -> Duration {
    let lo = caps.pps_min.max(1);
    let hi = caps.pps_max.max(lo);
    Duration::from_secs_f64(points as f64 / pps.clamp(lo, hi) as f64)
}

/// Frames a device may still be working through when it refuses a new one:
/// the one playing plus two queued behind it. Helios holds one fewer; the
/// extra slot covers external `FrameSwapBackend`s (such as ShowNET) that
/// queue one deeper, whose depth the crate cannot see.
const TRACKED_FRAMES: usize = 3;

pub(crate) struct UsbFrameSwapAdapter {
    write_pending: bool,
    /// Rate the pending frame was made for. It goes out at this one, because its
    /// dark points are a time.
    pending_pps: u32,
    /// Consecutive transient write errors on the current cached frame.
    transient_retries: u32,
    /// Play time of the last [`TRACKED_FRAMES`] frames written, newest last.
    /// `None` for a slot this adapter has not filled yet. Kept across
    /// reconnects and arm/disarm: the device may still be playing them.
    recent_play: [Option<Duration>; TRACKED_FRAMES],
    /// When the current wait for "ready" (or for a `WouldBlock` write to
    /// clear) began: the last successful write, or the first unsuccessful
    /// poll since. `None` while the device is making progress.
    waiting_since: Option<Instant>,
}

impl UsbFrameSwapAdapter {
    pub fn new(_backend: &BackendKind) -> Self {
        Self {
            write_pending: false,
            pending_pps: 0,
            transient_retries: 0,
            recent_play: [None; TRACKED_FRAMES],
            waiting_since: None,
        }
    }

    /// Longest time the device may legitimately refuse a new frame.
    ///
    /// After frame N is written, a double-buffered device (Helios) becomes
    /// ready again when it starts playing N, i.e. when frame N-1 ends. A
    /// backend that queues one frame deeper is instead blocked until N-2
    /// ends, and N-2 can be far longer than the frames after it. So the
    /// ceiling is the play time of all [`TRACKED_FRAMES`] most recent frames
    /// plus [`FRAME_STALL_MARGIN`]. A frame's play time uses the rate it was
    /// written at, so a PPS change between frames is covered.
    ///
    /// A slot this adapter has not filled yet stands for a frame it knows
    /// nothing about: the device may still be playing one from before this
    /// session (Helios does not stop on open), and accepting our first frame
    /// does not mean that one has ended. Each such slot counts as a
    /// full-capacity frame at the current rate. Its real rate is unknowable;
    /// a frame left behind at a much lower rate can still trip the ceiling.
    ///
    /// Example: three 4095-point Helios frames at 7 pps play 585 s each, so
    /// the ceiling is ~1757 s; the same frames at 30 kpps give ~2.41 s.
    fn stall_ceiling(&self, caps: &DacCapabilities, frame_capacity: usize, pps: u32) -> Duration {
        let unknown = frame_play_time(frame_capacity, pps, caps);
        let busy: Duration = self
            .recent_play
            .iter()
            .map(|play| play.unwrap_or(unknown))
            .sum();
        busy + FRAME_STALL_MARGIN
    }

    /// Record an unsuccessful poll (not ready, or `WouldBlock`). Returns the
    /// stall error once the wait has exceeded the ceiling.
    fn check_stall(&mut self, ctx: &mut LoopCtx<'_>, what: &str) -> Option<Error> {
        let now = ctx.clock.now();
        let since = *self.waiting_since.get_or_insert(now);
        let caps = ctx.backend.caps();
        let capacity = ctx
            .backend
            .frame_capacity()
            .unwrap_or(caps.max_points_per_chunk);
        let ceiling = self.stall_ceiling(caps, capacity, ctx.pps);
        let waited = now.saturating_duration_since(since);
        if waited < ceiling {
            return None;
        }
        Some(Error::stalled(
            StallKind::FrameReadyStall,
            waited,
            format!(
                "{what} for {waited:?} (ceiling {ceiling:?}: last frames play {:?}, pps {})",
                self.recent_play, ctx.pps
            ),
        ))
    }

    /// Give up on a stalled device: fail dark (close the shutter while the
    /// device may still answer), then disconnect so reconnect engages.
    fn disconnect_stalled(&mut self, ctx: &mut LoopCtx<'_>, err: Error) -> StepOutcome {
        log::warn!("frame-swap device stalled, treating as disconnect: {err}");
        ctx.backend.abandon();
        *ctx.shutter_open = super::ShutterState::Unknown;
        self.write_pending = false;
        self.transient_retries = 0;
        self.waiting_since = None;
        (ctx.error_sink)(err);
        StepOutcome::Disconnected
    }
}

impl OutputModelAdapter for UsbFrameSwapAdapter {
    fn step(&mut self, ctx: &mut LoopCtx<'_>) -> StepOutcome {
        match ctx.backend.is_ready_for_frame() {
            Ok(true) => {}
            Ok(false) => {
                if let Some(err) = self.check_stall(ctx, "device not ready") {
                    return self.disconnect_stalled(ctx, err);
                }
                if let Err(outcome) = ctx.sleep_with_control_check(Duration::from_millis(1)) {
                    return outcome;
                }
                return StepOutcome::Continue;
            }
            Err(err) => {
                (ctx.error_sink)(err);
                return StepOutcome::Stopped;
            }
        }

        // The adapter/source pairing is validated once at construction
        // (`for_backend`); this guard keeps any future wiring mistake a
        // reported error instead of a panic.
        let source = match &mut ctx.source {
            ContentSourceKind::Frame(s) => s,
            ContentSourceKind::Fifo(_) => {
                return super::source_mismatch(ctx, "UsbFrameSwapAdapter");
            }
        };

        if !self.write_pending {
            if source.produce_frame(ctx.pps, ctx.is_armed).is_empty() {
                // Ready with nothing to send: the device is not stalled.
                self.waiting_since = None;
                ctx.sleep_and_mark_activity(Duration::from_millis(1));
                return StepOutcome::Continue;
            }
            self.write_pending = true;
            self.pending_pps = ctx.pps;
        } else if !ctx.is_armed {
            // A disarm can come after the driver last matched the armed state,
            // so that the frame is still here. It can be lit.
            source.blank_cached();
        }
        let pps = self.pending_pps;

        // Making the slice, or waiting for the device, took time in which a cut
        // can have been requested. Past this point the write is under way.
        if ctx.control.is_cut_requested() {
            source.blank_cached();
        }
        let (n, outcome) = match source.cached_slice() {
            Some(slice) => (slice.len(), ctx.backend.write_frame_after_ready(pps, slice)),
            None => {
                self.write_pending = false;
                return StepOutcome::Continue;
            }
        };

        // Expected play time of the frame just handled; used to back off status
        // polling after a successful write (the device won't be ready to swap
        // until near the end of the frame).
        let mut post_write_frame_secs: Option<f64> = None;

        match outcome {
            Ok(WriteOutcome::Written) => {
                ctx.metrics.mark_write_success();
                source.commit_written(n, ctx.is_armed);
                self.write_pending = false;
                self.transient_retries = 0;
                self.recent_play.rotate_left(1);
                self.recent_play[TRACKED_FRAMES - 1] =
                    Some(frame_play_time(n, pps, ctx.backend.caps()));
                // The stall clock restarts at each accepted frame.
                self.waiting_since = Some(ctx.clock.now());
                if pps > 0 && n > 0 {
                    post_write_frame_secs = Some(n as f64 / pps as f64);
                }
            }
            Ok(WriteOutcome::WouldBlock) => {
                if let Some(err) = self.check_stall(ctx, "frame write would block") {
                    return self.disconnect_stalled(ctx, err);
                }
                ctx.metrics.mark_loop_activity();
                ctx.sleep_and_mark_activity(Duration::from_millis(1));
            }
            Err(e) if e.is_stopped() => {
                return StepOutcome::Stopped;
            }
            Err(e) if e.is_disconnected() => return super::report_loss(ctx, e),
            Err(e) => {
                // Transient (non-disconnect) write error: retry the cached frame
                // a few times before tearing down the connection. `write_pending`
                // stays true so the same cached slice is re-sent next step.
                self.transient_retries += 1;
                if self.transient_retries <= MAX_TRANSIENT_WRITE_RETRIES {
                    log::debug!(
                        "frame write error (transient, retry {}/{MAX_TRANSIENT_WRITE_RETRIES}): {e}",
                        self.transient_retries
                    );
                    ctx.metrics.mark_loop_activity();
                    ctx.sleep_and_mark_activity(Duration::from_millis(1));
                } else {
                    log::warn!(
                        "frame write error, disconnecting backend after {MAX_TRANSIENT_WRITE_RETRIES} transient retries: {e}"
                    );
                    self.transient_retries = 0;
                    self.write_pending = false;
                    ctx.backend.abandon();
                    return super::report_loss(ctx, e);
                }
            }
        }

        // Adaptive status polling: after a successful write, sleep ~half the
        // frame's play time before resuming ~1 ms readiness polling near the
        // expected swap point. Stays stop/control responsive via the
        // control-checking sleep.
        if let Some(secs) = post_write_frame_secs {
            let half = Duration::from_secs_f64(secs / 2.0);
            if let Err(outcome) = ctx.sleep_with_control_check(half) {
                return outcome;
            }
        }

        StepOutcome::Continue
    }

    fn on_reconnect(&mut self, _info: &DacInfo, _backend: &mut BackendKind) {
        self.write_pending = false;
        self.transient_retries = 0;
        // A fresh connection starts a fresh wait. `recent_play` is kept: the
        // device may still be playing the frames written before the drop.
        self.waiting_since = None;
    }

    fn on_state_change(&mut self, _armed: bool) {
        self.write_pending = false;
        self.transient_retries = 0;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};

    use crate::backend::{BackendKind, DacBackend, FrameSwapBackend, WriteOutcome};
    use crate::config::IdlePolicy;
    use crate::device::{DacCapabilities, DacType, OutputModel};
    use crate::error::{Error, Result as DacResult};
    use crate::point::LaserPoint;
    use crate::presentation::content_source::{ContentSourceKind, FrameContentSource};
    use crate::presentation::engine::PresentationEngine;
    use crate::presentation::output_model::{
        LoopCtx, OutputModelAdapter, StepOutcome, SystemClock,
    };
    use crate::presentation::session::FrameSessionMetrics;
    use crate::presentation::slice_pipeline::SlicePipeline;
    use crate::presentation::{Frame, TransitionPlan};
    use crate::session::{ControlMsg, SessionControl};

    use super::{UsbFrameSwapAdapter, MAX_TRANSIENT_WRITE_RETRIES};

    struct FakeFrameSwap {
        caps: DacCapabilities,
        ready: Arc<AtomicBool>,
        ready_checks: Arc<AtomicUsize>,
        writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
        outcomes: Arc<Mutex<Vec<DacResult<WriteOutcome>>>>,
        disconnects: Arc<AtomicUsize>,
    }

    impl DacBackend for FakeFrameSwap {
        fn dac_type(&self) -> DacType {
            DacType::Custom("FakeFrameSwap".into())
        }
        fn caps(&self) -> &DacCapabilities {
            &self.caps
        }
        fn connect(&mut self) -> DacResult<()> {
            Ok(())
        }
        fn disconnect(&mut self) -> DacResult<()> {
            self.disconnects.fetch_add(1, Ordering::SeqCst);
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

    impl FrameSwapBackend for FakeFrameSwap {
        fn frame_capacity(&self) -> usize {
            self.caps.max_points_per_chunk
        }
        fn is_ready_for_frame(&mut self) -> bool {
            self.ready_checks.fetch_add(1, Ordering::SeqCst);
            self.ready.load(Ordering::SeqCst)
        }
        fn write_frame(&mut self, _pps: u32, points: &[LaserPoint]) -> DacResult<WriteOutcome> {
            self.write_frame_after_ready(_pps, points)
        }
        fn write_frame_after_ready(
            &mut self,
            _pps: u32,
            points: &[LaserPoint],
        ) -> DacResult<WriteOutcome> {
            self.writes.lock().unwrap().push(points.to_vec());
            self.outcomes.lock().unwrap().remove(0)
        }
    }

    #[test]
    fn ready_check_transition_false_to_true_produces_a_frame() {
        let ready = Arc::new(AtomicBool::new(false));
        let ready_checks = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(Mutex::new(Vec::new()));
        let backend = FakeFrameSwap {
            caps: DacCapabilities {
                pps_min: 1_000,
                pps_max: 100_000,
                max_points_per_chunk: 4_095,
                output_model: OutputModel::UsbFrameSwap,
            },
            ready: Arc::clone(&ready),
            ready_checks: Arc::clone(&ready_checks),
            writes: Arc::clone(&writes),
            outcomes: Arc::new(Mutex::new(vec![Ok(WriteOutcome::Written)])),
            disconnects: Arc::new(AtomicUsize::new(0)),
        };
        let mut backend = BackendKind::FrameSwap(Box::new(backend));

        let mut engine =
            PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new())));
        engine.set_frame_capacity(Some(4_095));
        let pts: Vec<LaserPoint> = (0..16)
            .map(|i| LaserPoint::new(i as f32 * 0.01, 0.0, 1000, 1000, 1000, 1000))
            .collect();
        engine.set_pending(Frame::new(pts));
        let mut pipeline = SlicePipeline::new(
            engine,
            std::time::Duration::ZERO,
            None,
            IdlePolicy::Blank,
            0,
        );

        let mut adapter = UsbFrameSwapAdapter::new(&backend);

        let (tx, rx) = mpsc::channel::<ControlMsg>();
        let control = SessionControl::new(tx, std::time::Duration::ZERO, 30_000);
        let metrics = FrameSessionMetrics::new(true);
        let mut shutter = crate::presentation::output_model::ShutterState::Closed;

        // Step 1: not ready → 1ms sleep, no produce/write.
        {
            let source = ContentSourceKind::Frame(&mut pipeline as &mut dyn FrameContentSource);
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
        assert_eq!(writes.lock().unwrap().len(), 0);
        assert!(pipeline.cached_slice().is_none());

        // Flip ready true. Step 2: produces and writes.
        ready.store(true, Ordering::SeqCst);
        {
            let source = ContentSourceKind::Frame(&mut pipeline as &mut dyn FrameContentSource);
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

        let writes_v = writes.lock().unwrap();
        assert_eq!(writes_v.len(), 1);
        assert!(!writes_v[0].is_empty());
        assert_eq!(ready_checks.load(Ordering::SeqCst), 2);
        // Cache cleared after successful Written.
        assert!(pipeline.cached_slice().is_none());
    }

    #[test]
    fn pending_write_rechecks_readiness_before_retry() {
        let ready = Arc::new(AtomicBool::new(true));
        let ready_checks = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(Mutex::new(Vec::new()));
        let backend = FakeFrameSwap {
            caps: DacCapabilities {
                pps_min: 1_000,
                pps_max: 100_000,
                max_points_per_chunk: 4_095,
                output_model: OutputModel::UsbFrameSwap,
            },
            ready: Arc::clone(&ready),
            ready_checks: Arc::clone(&ready_checks),
            writes: Arc::clone(&writes),
            outcomes: Arc::new(Mutex::new(vec![
                Ok(WriteOutcome::WouldBlock),
                Ok(WriteOutcome::Written),
            ])),
            disconnects: Arc::new(AtomicUsize::new(0)),
        };
        let mut backend = BackendKind::FrameSwap(Box::new(backend));

        let mut engine =
            PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new())));
        engine.set_frame_capacity(Some(4_095));
        let pts: Vec<LaserPoint> = (0..16)
            .map(|i| LaserPoint::new(i as f32 * 0.01, 0.0, 1000, 1000, 1000, 1000))
            .collect();
        engine.set_pending(Frame::new(pts));
        let mut pipeline = SlicePipeline::new(
            engine,
            std::time::Duration::ZERO,
            None,
            IdlePolicy::Blank,
            0,
        );

        let mut adapter = UsbFrameSwapAdapter::new(&backend);
        let (tx, rx) = mpsc::channel::<ControlMsg>();
        let control = SessionControl::new(tx, std::time::Duration::ZERO, 30_000);
        let metrics = FrameSessionMetrics::new(true);
        let mut shutter = crate::presentation::output_model::ShutterState::Closed;

        {
            let source = ContentSourceKind::Frame(&mut pipeline as &mut dyn FrameContentSource);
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
        assert_eq!(writes.lock().unwrap().len(), 1);

        ready.store(false, Ordering::SeqCst);
        {
            let source = ContentSourceKind::Frame(&mut pipeline as &mut dyn FrameContentSource);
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
        assert_eq!(writes.lock().unwrap().len(), 1);

        ready.store(true, Ordering::SeqCst);
        {
            let source = ContentSourceKind::Frame(&mut pipeline as &mut dyn FrameContentSource);
            let mut ctx = LoopCtx {
                backend: &mut backend,
                source,
                control: &control,
                control_rx: &rx,
                metrics: &metrics,
                shutter_open: &mut shutter,
                error_sink: &mut |_| {},
                target_buffer: std::time::Duration::from_millis(20),
                pps: 60_000,
                is_armed: true,
                clock: &SystemClock,
            };
            assert!(matches!(adapter.step(&mut ctx), StepOutcome::Continue));
        }

        let writes = writes.lock().unwrap();
        assert_eq!(writes.len(), 2);
        assert_eq!(
            writes[0], writes[1],
            "a PPS change must not mutate an in-flight WouldBlock retry"
        );
        assert!(pipeline.cached_slice().is_none());
        assert_eq!(ready_checks.load(Ordering::SeqCst), 3);
    }

    /// Build a `FakeFrameSwap` (ready = true) with the given queued outcomes.
    fn fake_ready_backend(
        outcomes: Vec<DacResult<WriteOutcome>>,
        writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
        disconnects: Arc<AtomicUsize>,
    ) -> BackendKind {
        BackendKind::FrameSwap(Box::new(FakeFrameSwap {
            caps: DacCapabilities {
                pps_min: 1_000,
                pps_max: 100_000,
                max_points_per_chunk: 4_095,
                output_model: OutputModel::UsbFrameSwap,
            },
            ready: Arc::new(AtomicBool::new(true)),
            ready_checks: Arc::new(AtomicUsize::new(0)),
            writes,
            outcomes: Arc::new(Mutex::new(outcomes)),
            disconnects,
        }))
    }

    #[test]
    fn transient_write_error_retries_then_succeeds_without_disconnect() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let disconnects = Arc::new(AtomicUsize::new(0));
        // One transient (non-disconnect) error, then success.
        let mut backend = fake_ready_backend(
            vec![
                Err(Error::backend(std::io::Error::other("transient timeout"))),
                Ok(WriteOutcome::Written),
            ],
            Arc::clone(&writes),
            Arc::clone(&disconnects),
        );

        let mut engine =
            PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new())));
        engine.set_frame_capacity(Some(4_095));
        let pts: Vec<LaserPoint> = (0..16)
            .map(|i| LaserPoint::new(i as f32 * 0.01, 0.0, 1000, 1000, 1000, 1000))
            .collect();
        engine.set_pending(Frame::new(pts));
        let mut pipeline = SlicePipeline::new(
            engine,
            std::time::Duration::ZERO,
            None,
            IdlePolicy::Blank,
            0,
        );

        let mut adapter = UsbFrameSwapAdapter::new(&backend);
        let (tx, rx) = mpsc::channel::<ControlMsg>();
        let control = SessionControl::new(tx, std::time::Duration::ZERO, 30_000);
        let metrics = FrameSessionMetrics::new(true);
        let mut shutter = crate::presentation::output_model::ShutterState::Closed;

        // Step 1: transient error — retried, cached frame kept, no disconnect.
        {
            let source = ContentSourceKind::Frame(&mut pipeline as &mut dyn FrameContentSource);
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
        assert_eq!(writes.lock().unwrap().len(), 1);
        assert_eq!(disconnects.load(Ordering::SeqCst), 0);
        assert!(
            pipeline.cached_slice().is_some(),
            "cached frame kept for retry"
        );

        // Step 2: retry succeeds.
        {
            let source = ContentSourceKind::Frame(&mut pipeline as &mut dyn FrameContentSource);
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
        assert_eq!(writes.lock().unwrap().len(), 2);
        assert_eq!(disconnects.load(Ordering::SeqCst), 0);
        assert!(pipeline.cached_slice().is_none());
    }

    #[test]
    fn persistent_transient_write_error_escalates_to_disconnect() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let disconnects = Arc::new(AtomicUsize::new(0));
        // More than MAX_TRANSIENT_WRITE_RETRIES failures in a row.
        let outcomes: Vec<DacResult<WriteOutcome>> = (0..MAX_TRANSIENT_WRITE_RETRIES + 1)
            .map(|_| Err(Error::backend(std::io::Error::other("transient timeout"))))
            .collect();
        let mut backend =
            fake_ready_backend(outcomes, Arc::clone(&writes), Arc::clone(&disconnects));

        let mut engine =
            PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new())));
        engine.set_frame_capacity(Some(4_095));
        let pts: Vec<LaserPoint> = (0..16)
            .map(|i| LaserPoint::new(i as f32 * 0.01, 0.0, 1000, 1000, 1000, 1000))
            .collect();
        engine.set_pending(Frame::new(pts));
        let mut pipeline = SlicePipeline::new(
            engine,
            std::time::Duration::ZERO,
            None,
            IdlePolicy::Blank,
            0,
        );

        let mut adapter = UsbFrameSwapAdapter::new(&backend);
        let (tx, rx) = mpsc::channel::<ControlMsg>();
        let control = SessionControl::new(tx, std::time::Duration::ZERO, 30_000);
        let metrics = FrameSessionMetrics::new(true);
        let mut shutter = crate::presentation::output_model::ShutterState::Closed;

        let mut last = StepOutcome::Continue;
        for _ in 0..(MAX_TRANSIENT_WRITE_RETRIES + 1) {
            let source = ContentSourceKind::Frame(&mut pipeline as &mut dyn FrameContentSource);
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
            last = adapter.step(&mut ctx);
            if matches!(last, StepOutcome::Disconnected) {
                break;
            }
        }

        assert!(matches!(last, StepOutcome::Disconnected));
        assert_eq!(disconnects.load(Ordering::SeqCst), 1);
        // Retried MAX times, then one more failing write escalated.
        assert_eq!(
            writes.lock().unwrap().len() as u32,
            MAX_TRANSIENT_WRITE_RETRIES + 1
        );
    }

    // -------------------------------------------------------------------------
    // Stall ceiling (issue #49): a device that never becomes ready, or keeps
    // answering WouldBlock, must end in a disconnect; a long frame at low PPS
    // must not.
    // -------------------------------------------------------------------------

    use crate::error::StallKind;
    use crate::presentation::output_model::FakeClock;
    use std::time::Duration;

    /// Scripted frame-swap backend for stall tests. `ready` and `write_outcome`
    /// are read on every call, so "not ready forever" needs no queue.
    struct StallBackend {
        caps: DacCapabilities,
        ready: Arc<AtomicBool>,
        would_block: Arc<AtomicBool>,
        writes: Arc<Mutex<Vec<usize>>>,
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    impl DacBackend for StallBackend {
        fn dac_type(&self) -> DacType {
            DacType::Custom("StallFrameSwap".into())
        }
        fn caps(&self) -> &DacCapabilities {
            &self.caps
        }
        fn connect(&mut self) -> DacResult<()> {
            Ok(())
        }
        fn disconnect(&mut self) -> DacResult<()> {
            self.events.lock().unwrap().push("disconnect");
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn stop(&mut self) -> DacResult<()> {
            Ok(())
        }
        fn set_shutter(&mut self, open: bool) -> DacResult<()> {
            self.events
                .lock()
                .unwrap()
                .push(if open { "open" } else { "close" });
            Ok(())
        }
    }

    impl FrameSwapBackend for StallBackend {
        fn frame_capacity(&self) -> usize {
            self.caps.max_points_per_chunk
        }
        fn is_ready_for_frame(&mut self) -> bool {
            self.ready.load(Ordering::SeqCst)
        }
        fn write_frame(&mut self, _pps: u32, points: &[LaserPoint]) -> DacResult<WriteOutcome> {
            if self.would_block.load(Ordering::SeqCst) {
                return Ok(WriteOutcome::WouldBlock);
            }
            self.writes.lock().unwrap().push(points.len());
            Ok(WriteOutcome::Written)
        }
    }

    /// Helios-like limits: 7..65535 pps, 4095-point frames.
    fn helios_caps() -> DacCapabilities {
        DacCapabilities {
            pps_min: 7,
            pps_max: 65_535,
            max_points_per_chunk: 4_095,
            output_model: OutputModel::UsbFrameSwap,
        }
    }

    struct StallHarness {
        backend: BackendKind,
        adapter: UsbFrameSwapAdapter,
        pipeline: SlicePipeline,
        control: SessionControl,
        rx: mpsc::Receiver<ControlMsg>,
        metrics: FrameSessionMetrics,
        shutter: crate::presentation::output_model::ShutterState,
        clock: FakeClock,
        ready: Arc<AtomicBool>,
        would_block: Arc<AtomicBool>,
        writes: Arc<Mutex<Vec<usize>>>,
        events: Arc<Mutex<Vec<&'static str>>>,
        errors: Vec<Error>,
        pps: u32,
    }

    impl StallHarness {
        fn new(frame_points: usize, pps: u32) -> Self {
            let ready = Arc::new(AtomicBool::new(true));
            let would_block = Arc::new(AtomicBool::new(false));
            let writes = Arc::new(Mutex::new(Vec::new()));
            let events = Arc::new(Mutex::new(Vec::new()));
            let backend = BackendKind::FrameSwap(Box::new(StallBackend {
                caps: helios_caps(),
                ready: Arc::clone(&ready),
                would_block: Arc::clone(&would_block),
                writes: Arc::clone(&writes),
                events: Arc::clone(&events),
            }));
            let mut engine =
                PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new())));
            engine.set_frame_capacity(Some(4_095));
            let pts: Vec<LaserPoint> = (0..frame_points)
                .map(|i| LaserPoint::new((i % 100) as f32 * 0.01, 0.0, 1000, 1000, 1000, 1000))
                .collect();
            engine.set_pending(Frame::new(pts));
            let pipeline = SlicePipeline::new(
                engine,
                std::time::Duration::ZERO,
                None,
                IdlePolicy::Blank,
                0,
            );
            let adapter = UsbFrameSwapAdapter::new(&backend);
            let (tx, rx) = mpsc::channel::<ControlMsg>();
            let control = SessionControl::new(tx, std::time::Duration::ZERO, pps);
            Self {
                backend,
                adapter,
                pipeline,
                control,
                rx,
                metrics: FrameSessionMetrics::new(true),
                shutter: crate::presentation::output_model::ShutterState::Closed,
                clock: FakeClock::new(),
                ready,
                would_block,
                writes,
                events,
                errors: Vec::new(),
                pps,
            }
        }

        fn step(&mut self) -> StepOutcome {
            let source =
                ContentSourceKind::Frame(&mut self.pipeline as &mut dyn FrameContentSource);
            let errors = &mut self.errors;
            let mut sink = |e: Error| errors.push(e);
            let mut ctx = LoopCtx {
                backend: &mut self.backend,
                source,
                control: &self.control,
                control_rx: &self.rx,
                metrics: &self.metrics,
                shutter_open: &mut self.shutter,
                error_sink: &mut sink,
                target_buffer: std::time::Duration::from_millis(20),
                pps: self.pps,
                is_armed: true,
                clock: &self.clock,
            };
            self.adapter.step(&mut ctx)
        }

        /// Step until the adapter returns `Disconnected` or `limit` of virtual
        /// time passes. Returns the virtual time elapsed and whether it
        /// disconnected.
        fn run_until_disconnect(&mut self, limit: Duration) -> (Duration, bool) {
            let start = self.clock.now();
            while self.clock.now() - start < limit {
                if let StepOutcome::Disconnected = self.step() {
                    return (self.clock.now() - start, true);
                }
            }
            (self.clock.now() - start, false)
        }
    }

    use crate::presentation::output_model::Clock;

    fn assert_frame_ready_stall(errors: &[Error]) {
        let stall = errors
            .iter()
            .find_map(Error::stall)
            .expect("stall disconnect must report a StallError");
        assert_eq!(stall.kind(), StallKind::FrameReadyStall);
    }

    #[test]
    fn not_ready_forever_from_connect_ends_in_disconnect() {
        // Nothing written yet: the device answers "not ready" from the start.
        let mut h = StallHarness::new(1_000, 30_000);
        h.ready.store(false, Ordering::SeqCst);

        let (elapsed, disconnected) = h.run_until_disconnect(Duration::from_secs(60));

        assert!(disconnected, "a device that is never ready must disconnect");
        assert!(
            elapsed <= Duration::from_secs(5),
            "stall must be detected promptly at 30 kpps, took {elapsed:?}"
        );
        assert_eq!(h.writes.lock().unwrap().len(), 0);
        assert_frame_ready_stall(&h.errors);
        let events = h.events.lock().unwrap();
        let close = events.iter().position(|e| *e == "close");
        let disc = events.iter().position(|e| *e == "disconnect");
        assert!(
            matches!((close, disc), (Some(c), Some(d)) if c < d),
            "stall must close the shutter, then disconnect: {events:?}"
        );
    }

    #[test]
    fn not_ready_forever_after_a_frame_ends_in_disconnect() {
        let mut h = StallHarness::new(1_000, 30_000);
        assert!(matches!(h.step(), StepOutcome::Continue));
        assert_eq!(h.writes.lock().unwrap().len(), 1);
        h.ready.store(false, Ordering::SeqCst);

        let (elapsed, disconnected) = h.run_until_disconnect(Duration::from_secs(60));

        assert!(disconnected, "device stuck not-ready must disconnect");
        assert!(elapsed <= Duration::from_secs(5), "took {elapsed:?}");
        assert_frame_ready_stall(&h.errors);
    }

    #[test]
    fn would_block_forever_ends_in_disconnect() {
        let mut h = StallHarness::new(1_000, 30_000);
        h.would_block.store(true, Ordering::SeqCst);

        let (elapsed, disconnected) = h.run_until_disconnect(Duration::from_secs(60));

        assert!(disconnected, "continuous WouldBlock must disconnect");
        assert!(elapsed <= Duration::from_secs(5), "took {elapsed:?}");
        assert_frame_ready_stall(&h.errors);
    }

    #[test]
    fn dense_frame_at_low_pps_does_not_trip_the_ceiling() {
        // 4095 points at Helios' minimum 7 pps plays for 585 s. The device is
        // legitimately not ready for that long after the next frame is queued.
        const POINTS: usize = 4_095;
        const PPS: u32 = 7;
        let play = Duration::from_secs_f64(POINTS as f64 / PPS as f64);
        let mut h = StallHarness::new(POINTS, PPS);

        // Two frames queued back to back (device playing #1, #2 waiting).
        assert!(matches!(h.step(), StepOutcome::Continue));
        assert!(matches!(h.step(), StepOutcome::Continue));
        assert_eq!(h.writes.lock().unwrap().len(), 2);

        h.ready.store(false, Ordering::SeqCst);
        let (_, disconnected) = h.run_until_disconnect(play);
        assert!(
            !disconnected,
            "not-ready for one frame's play time ({play:?}) is legitimate"
        );
        assert!(h.errors.is_empty(), "no error expected: {:?}", h.errors);

        // The device frees its buffer; playback continues normally.
        h.ready.store(true, Ordering::SeqCst);
        assert!(matches!(h.step(), StepOutcome::Continue));
        assert_eq!(h.writes.lock().unwrap().len(), 3);
    }

    #[test]
    fn long_frame_two_writes_back_is_still_covered() {
        // A backend that queues one frame deeper than Helios is blocked by the
        // frame written two writes ago. A is long (4000 points at 1 kpps = 4 s);
        // B and C are short (0.1 s each at 40 kpps).
        let mut h = StallHarness::new(4_000, 1_000);
        assert!(matches!(h.step(), StepOutcome::Continue));
        h.pps = 40_000;
        assert!(matches!(h.step(), StepOutcome::Continue));
        assert!(matches!(h.step(), StepOutcome::Continue));
        assert_eq!(h.writes.lock().unwrap().len(), 3);

        h.ready.store(false, Ordering::SeqCst);
        let (_, disconnected) = h.run_until_disconnect(Duration::from_secs(4));

        assert!(
            !disconnected,
            "not-ready while the long frame plays out is legitimate: {:?}",
            h.errors
        );
    }

    #[test]
    fn unknown_frame_from_before_connect_is_covered_after_the_first_write() {
        // The device was ready, so the first frame is accepted while a frame
        // from before this session (up to full capacity) is still playing.
        const PPS: u32 = 1_000;
        let unknown_frame = Duration::from_secs_f64(4_095.0 / PPS as f64);
        let mut h = StallHarness::new(100, PPS);
        assert!(matches!(h.step(), StepOutcome::Continue));
        assert_eq!(h.writes.lock().unwrap().len(), 1);

        h.ready.store(false, Ordering::SeqCst);
        let (_, disconnected) = h.run_until_disconnect(unknown_frame);

        assert!(
            !disconnected,
            "not-ready while an earlier frame plays out is legitimate: {:?}",
            h.errors
        );
    }

    #[test]
    fn dense_frame_at_low_pps_still_has_a_ceiling() {
        const POINTS: usize = 4_095;
        const PPS: u32 = 7;
        let play = Duration::from_secs_f64(POINTS as f64 / PPS as f64);
        let mut h = StallHarness::new(POINTS, PPS);
        let written_at = h.clock.now();
        assert!(matches!(h.step(), StepOutcome::Continue));
        h.ready.store(false, Ordering::SeqCst);

        let (_, disconnected) = h.run_until_disconnect(play * 4);
        let since_write = h.clock.now() - written_at;

        assert!(disconnected, "a stuck device must still trip eventually");
        assert!(
            since_write >= play,
            "must not trip before the frame plays out ({since_write:?} < {play:?})"
        );
        // One written frame plus two unfilled slots, each a full-capacity
        // frame at this rate.
        assert!(
            since_write <= play * 3 + Duration::from_secs(3),
            "ceiling must stay near the derived bound, took {since_write:?}"
        );
        assert_frame_ready_stall(&h.errors);
    }
}
