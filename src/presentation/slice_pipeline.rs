//! SlicePipeline — owns the engine, color delay, output filter, working buffer,
//! and a slice-freshness cache.
//!
//! Concentrates the "fresh slices get filtered, retained slices don't"
//! invariant in one place so adapters with retain semantics can ask for the
//! cached, already-filtered slice on `WouldBlock`.

use std::time::Duration;

use crate::config::IdlePolicy;
use crate::device::DacInfo;
use crate::point::LaserPoint;

use super::content_source::{FifoContentSource, FrameContentSource};
use super::engine::{ColorDelayLine, CutStart, PresentationEngine};
use super::{
    blank_prefix, duration_to_points, park_point, Frame, OutputFilter, OutputFilterContext,
    OutputResetReason, PresentedSliceKind,
};

/// How long the beam is held where a cut starts. The mirrors can be crossing
/// that point at full drawing speed; a fast scanner settles in about half of
/// this.
const CUT_HOLD: Duration = Duration::from_micros(500);

/// The same when the output was off since: the device may have dropped the
/// points that led there, and the mirrors can be anywhere.
const CUT_HOLD_UNKNOWN: Duration = Duration::from_millis(5);

pub(crate) struct SlicePipeline {
    engine: PresentationEngine,
    color_delay: ColorDelayLine,
    /// Desired delay duration; quantized only when fresh output is produced.
    color_delay_duration: Duration,
    output_filter: Option<Box<dyn OutputFilter>>,
    idle_policy: IdlePolicy,
    /// Working buffer. Reused across iterations; resized on demand.
    buf: Vec<LaserPoint>,
    /// Logical length of the cached slice in `buf`.
    cached_len: usize,
    /// True when `buf[..cached_len]` is a previously-filtered slice that
    /// has not yet been written.
    cached: bool,
    startup_blank_remaining: usize,
    /// Configured startup-blank duration; converted to points on each arm.
    startup_blank: Duration,
    /// Most recently submitted frame, retained so `on_reconnect` can re-prime
    /// the engine after the driver replaces the backend.
    last_pending_frame: Option<Frame>,
    last_was_cut: bool,
    /// Last point of the cached slice, as it went into the output filter: a
    /// filter may use coordinates of its own.
    cached_end: Option<LaserPoint>,
    /// The same of the last slice the device accepted.
    last_point: Option<LaserPoint>,
    /// Whether the beam went where `last_point` says.
    beam_is_known: bool,
}

impl SlicePipeline {
    #[cfg(test)]
    pub fn new(
        engine: PresentationEngine,
        color_delay: Duration,
        output_filter: Option<Box<dyn OutputFilter>>,
        idle_policy: IdlePolicy,
        initial_buf_capacity: usize,
    ) -> Self {
        Self::with_startup_blank(
            engine,
            color_delay,
            output_filter,
            idle_policy,
            initial_buf_capacity,
            Duration::ZERO,
        )
    }

    pub fn with_startup_blank(
        mut engine: PresentationEngine,
        color_delay: Duration,
        output_filter: Option<Box<dyn OutputFilter>>,
        idle_policy: IdlePolicy,
        initial_buf_capacity: usize,
        startup_blank: Duration,
    ) -> Self {
        // Under `Park`, hold the configured position whenever the engine has no
        // drawable content (no frame *or* an empty "clear the display" frame),
        // including mid-chunk promotion of an empty pending frame — otherwise the
        // engine would snap those to the origin.
        if let IdlePolicy::Park { x, y } = idle_policy {
            engine.set_idle_blank_point(LaserPoint::blanked(x, y));
        }
        Self {
            engine,
            color_delay: ColorDelayLine::new(0),
            color_delay_duration: color_delay,
            output_filter,
            idle_policy,
            buf: vec![LaserPoint::default(); initial_buf_capacity],
            cached_len: 0,
            cached: false,
            startup_blank_remaining: 0,
            startup_blank,
            last_pending_frame: None,
            last_was_cut: false,
            cached_end: None,
            last_point: None,
            beam_is_known: true,
        }
    }

    // === pass-throughs ===

    pub fn set_pending(&mut self, frame: Frame) {
        self.last_pending_frame = Some(frame.clone());
        self.last_was_cut = false;
        self.engine.set_pending(frame);
    }

    /// Replace the frame that is playing with `frame` in the next slice. From
    /// here on nothing of the old one leaves lit.
    pub fn cut_to(&mut self, frame: Frame) {
        self.blank_cached();
        self.color_delay.reset();
        self.last_pending_frame = Some(frame.clone());
        self.last_was_cut = true;
        self.engine.cut_to(frame);
    }

    fn tell_cut_start(&mut self) {
        let hold = if self.beam_is_known && self.last_point.is_some() {
            CUT_HOLD
        } else {
            CUT_HOLD_UNKNOWN
        };
        self.engine.set_cut_start(CutStart {
            from: self.last_point,
            hold,
        });
    }

    /// Take the light out of a slice that still waits for the device. It goes
    /// out all the same: the output filter has seen it, so what follows must
    /// continue from its end.
    pub fn blank_cached(&mut self) {
        blank_prefix(&mut self.buf[..self.cached_len]);
    }

    #[allow(dead_code)]
    pub fn has_logical_frame(&self) -> bool {
        self.engine.has_logical_frame()
    }

    pub fn reset_engine(&mut self) {
        self.engine.reset();
        self.invalidate();
    }

    pub fn set_frame_capacity(&mut self, cap: Option<usize>) {
        self.engine.set_frame_capacity(cap);
    }

    pub fn set_color_delay(&mut self, delay: Duration) {
        self.color_delay_duration = delay;
    }

    pub fn reset_color_delay(&mut self) {
        self.color_delay.reset();
    }

    pub fn reset_output_filter(&mut self, reason: OutputResetReason) {
        if let Some(f) = self.output_filter.as_deref_mut() {
            f.reset(reason);
        }
    }

    pub fn arm_startup_blank(&mut self, points: usize) {
        self.startup_blank_remaining = points;
    }

    /// Ensure the working buffer can hold at least `n` points without realloc.
    pub fn reserve_buf(&mut self, n: usize) {
        if self.buf.len() < n {
            self.buf.resize(n, LaserPoint::default());
        }
    }

    // === slice production ===

    /// Produce a fresh FIFO chunk. Returns `&[]` if no logical frame and no
    /// startup-blank work is needed. Otherwise returns the filtered slice.
    /// Sets the cache.
    pub fn produce_fifo_chunk(
        &mut self,
        target_points: usize,
        pps: u32,
        is_armed: bool,
    ) -> &[LaserPoint] {
        self.reserve_buf(target_points);
        self.tell_cut_start();
        let n = self.engine.fill_chunk(&mut self.buf, target_points, pps);
        if n == 0 {
            self.invalidate();
            return &[];
        }

        // When the engine has no drawable content it fills the configured
        // idle-blank point (park position under `IdlePolicy::Park`, origin
        // otherwise) — see `PresentationEngine::idle_blank`. No extra handling
        // needed here.
        let blanked = apply_blanking(
            is_armed,
            &mut self.startup_blank_remaining,
            &mut self.buf[..n],
            &self.idle_policy,
        );
        self.cached_end = Some(self.buf[n - 1]);

        self.color_delay
            .resize(duration_to_points(self.color_delay_duration, pps));
        self.color_delay.apply(&mut self.buf[..n]);

        if self.engine.has_logical_frame() {
            if let Some(f) = self.output_filter.as_deref_mut() {
                f.filter(
                    &mut self.buf[..n],
                    &OutputFilterContext {
                        pps,
                        kind: PresentedSliceKind::FifoChunk,
                        is_cyclic: false,
                    },
                );
            }
        }
        self.keep_dark(blanked);

        self.cached_len = n;
        self.cached = true;
        &self.buf[..n]
    }

    /// Last of all: the color delay and the output filter may carry light over
    /// from the slice before, into the way of a cut or into the points that
    /// were `blanked`.
    fn keep_dark(&mut self, blanked: usize) {
        let dark = blanked.max(self.engine.dark_prefix());
        blank_prefix(&mut self.buf[..dark]);
    }

    /// Produce a fresh frame-swap frame. Returns `&[]` if no logical frame.
    /// Sets the cache.
    pub fn produce_frame_swap(&mut self, pps: u32, is_armed: bool) -> &[LaserPoint] {
        self.tell_cut_start();
        let n = {
            let composed = self.engine.compose_hardware_frame(pps);
            if composed.is_empty() {
                self.invalidate();
                return &[];
            }
            let n = composed.len();
            // `reserve_buf` would reborrow `self` and invalidate `composed`;
            // inline the resize here to keep the borrow live for the copy below.
            if self.buf.len() < n {
                self.buf.resize(n, LaserPoint::default());
            }
            self.buf[..n].copy_from_slice(composed);
            n
        };

        let blanked = apply_blanking(
            is_armed,
            &mut self.startup_blank_remaining,
            &mut self.buf[..n],
            &self.idle_policy,
        );
        self.cached_end = Some(self.buf[n - 1]);

        self.color_delay
            .resize(duration_to_points(self.color_delay_duration, pps));
        self.color_delay.apply(&mut self.buf[..n]);

        if let Some(f) = self.output_filter.as_deref_mut() {
            f.filter(
                &mut self.buf[..n],
                &OutputFilterContext {
                    pps,
                    kind: PresentedSliceKind::FrameSwapFrame,
                    is_cyclic: true,
                },
            );
        }
        self.keep_dark(blanked);

        self.cached_len = n;
        self.cached = true;
        &self.buf[..n]
    }

    /// Return the previously-cached filtered slice, if one is set.
    /// Adapters MUST handle `None` rather than `unwrap()`.
    pub fn cached_slice(&self) -> Option<&[LaserPoint]> {
        if self.cached {
            Some(&self.buf[..self.cached_len])
        } else {
            None
        }
    }

    /// Drop the cache. Adapters call this after a successful `Written`.
    pub fn invalidate(&mut self) {
        self.cached = false;
        self.cached_len = 0;
        self.cached_end = None;
    }

    /// The device accepted the cached slice, so the beam goes to its end.
    fn commit(&mut self) {
        if let Some(end) = self.cached_end {
            self.last_point = Some(end);
            self.beam_is_known = true;
        }
        self.invalidate();
    }

    /// Shared body for `on_reconnect` across both [`FifoContentSource`] and
    /// [`FrameContentSource`] impls: reset engine + color delay + cache,
    /// re-pend the most recent frame, fire the filter `Reconnect` reset.
    fn replay_after_reconnect(&mut self) {
        // Also one that waits behind a frame submitted after it.
        let cut = self.last_was_cut || self.engine.cut_is_waiting();
        self.reset_engine();
        self.reset_color_delay();
        self.last_point = None;
        if let Some(frame) = self.last_pending_frame.clone() {
            if cut {
                self.engine.cut_to(frame);
            } else {
                self.engine.set_pending(frame);
            }
        }
        self.reset_output_filter(OutputResetReason::Reconnect);
    }
}

impl FifoContentSource for SlicePipeline {
    fn produce_chunk(&mut self, target_points: usize, pps: u32, is_armed: bool) -> &[LaserPoint] {
        self.produce_fifo_chunk(target_points, pps, is_armed)
    }

    fn cached_slice(&self) -> Option<&[LaserPoint]> {
        SlicePipeline::cached_slice(self)
    }

    fn commit_written(&mut self, _n: usize, _is_armed: bool) {
        self.commit();
    }

    fn discard_cached(&mut self) {
        self.invalidate();
    }

    fn blank_cached(&mut self) {
        SlicePipeline::blank_cached(self);
    }

    fn reserve_buf(&mut self, n: usize) {
        SlicePipeline::reserve_buf(self, n);
    }

    fn on_reconnect(&mut self, _info: &DacInfo) {
        self.replay_after_reconnect();
    }

    fn is_ended(&self) -> bool {
        // Frame intake never ends from the source side.
        false
    }

    fn submit_frame(&mut self, frame: Frame) {
        self.set_pending(frame);
    }

    fn cut_to(&mut self, frame: Frame) {
        SlicePipeline::cut_to(self, frame);
    }

    fn arm_startup_blank(&mut self, pps: u32) {
        let points = duration_to_points(self.startup_blank, pps);
        SlicePipeline::arm_startup_blank(self, points);
    }

    fn reset_output_filter(&mut self, reason: OutputResetReason) {
        SlicePipeline::reset_output_filter(self, reason);
    }

    fn set_color_delay(&mut self, delay: Duration) {
        SlicePipeline::set_color_delay(self, delay);
    }

    fn on_disarm(&mut self) {
        self.reset_color_delay();
        self.beam_is_known = false;
    }
}

impl FrameContentSource for SlicePipeline {
    fn produce_frame(&mut self, pps: u32, is_armed: bool) -> &[LaserPoint] {
        self.produce_frame_swap(pps, is_armed)
    }

    fn cached_slice(&self) -> Option<&[LaserPoint]> {
        SlicePipeline::cached_slice(self)
    }

    fn commit_written(&mut self, _n: usize, _is_armed: bool) {
        self.commit();
    }

    fn discard_cached(&mut self) {
        self.invalidate();
    }

    fn blank_cached(&mut self) {
        SlicePipeline::blank_cached(self);
    }

    fn on_reconnect(&mut self, _info: &DacInfo) {
        self.replay_after_reconnect();
    }

    fn set_frame_capacity(&mut self, cap: Option<usize>) {
        SlicePipeline::set_frame_capacity(self, cap);
    }

    fn submit_frame(&mut self, frame: Frame) {
        self.set_pending(frame);
    }

    fn cut_to(&mut self, frame: Frame) {
        SlicePipeline::cut_to(self, frame);
    }

    fn arm_startup_blank(&mut self, pps: u32) {
        let points = duration_to_points(self.startup_blank, pps);
        SlicePipeline::arm_startup_blank(self, points);
    }

    fn reset_output_filter(&mut self, reason: OutputResetReason) {
        SlicePipeline::reset_output_filter(self, reason);
    }

    fn set_color_delay(&mut self, delay: Duration) {
        SlicePipeline::set_color_delay(self, delay);
    }

    fn on_disarm(&mut self) {
        self.reset_color_delay();
        self.beam_is_known = false;
    }
}

/// Apply disarm blanking and startup blanking to a buffer.
/// Returns how many points it made dark, from the start.
fn apply_blanking(
    is_armed: bool,
    startup_blank_remaining: &mut usize,
    buffer: &mut [LaserPoint],
    idle_policy: &IdlePolicy,
) -> usize {
    if !is_armed {
        buffer.fill(park_point(idle_policy));
        return buffer.len();
    }
    let blank_count = buffer.len().min(*startup_blank_remaining);
    blank_prefix(&mut buffer[..blank_count]);
    *startup_blank_remaining -= blank_count;
    blank_count
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::presentation::engine::PresentationEngine;
    use crate::presentation::{Frame, TransitionPlan};

    fn lit_point(x: f32) -> LaserPoint {
        LaserPoint::new(x, 0.0, 1000, 1000, 1000, 1000)
    }

    fn make_engine() -> PresentationEngine {
        PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new())))
    }

    fn make_pipeline(initial_cap: usize) -> SlicePipeline {
        SlicePipeline::new(
            make_engine(),
            std::time::Duration::ZERO,
            None,
            IdlePolicy::Blank,
            initial_cap,
        )
    }

    #[test]
    fn frame_delay_rescales_with_pps_and_carry_resets_on_disarm() {
        let mut pipeline = SlicePipeline::new(
            make_engine(),
            Duration::from_millis(1),
            None,
            IdlePolicy::Blank,
            0,
        );
        pipeline.set_pending(Frame::new(vec![lit_point(0.0), lit_point(1.0)]));

        let first = pipeline.produce_fifo_chunk(2, 1_000, true).to_vec();
        assert_eq!(pipeline.color_delay.delay(), 1);
        assert_eq!(first[0].intensity, 0);
        FifoContentSource::commit_written(&mut pipeline, 2, true);

        FifoContentSource::on_disarm(&mut pipeline);
        let second = pipeline.produce_fifo_chunk(2, 2_000, true).to_vec();
        assert_eq!(pipeline.color_delay.delay(), 2);
        assert!(second.iter().all(|point| point.intensity == 0));
    }

    #[test]
    fn armed_no_frame_honors_idle_policy_park() {
        // Armed but no frame submitted yet: output should hold the configured
        // park position, not blank at the origin.
        let mut pipeline = SlicePipeline::new(
            make_engine(),
            std::time::Duration::ZERO,
            None,
            IdlePolicy::Park { x: 0.25, y: -0.5 },
            0,
        );
        let chunk: Vec<LaserPoint> = pipeline.produce_fifo_chunk(4, 30_000, true).to_vec();
        assert_eq!(chunk.len(), 4);
        let park = LaserPoint::blanked(0.25, -0.5);
        for p in &chunk {
            assert_eq!(p.x, park.x);
            assert_eq!(p.y, park.y);
            assert_eq!((p.r, p.g, p.b, p.intensity), (0, 0, 0, 0));
        }
    }

    #[test]
    fn armed_empty_frame_honors_idle_policy_park() {
        // An empty ("clear the display") frame reports `has_logical_frame() ==
        // true` but has no drawable content, so the engine fills the idle-blank
        // point. Under `Park` that must be the configured position, not (0,0).
        let mut pipeline = SlicePipeline::new(
            make_engine(),
            std::time::Duration::ZERO,
            None,
            IdlePolicy::Park { x: 0.25, y: -0.5 },
            0,
        );
        pipeline.set_pending(Frame::new(Vec::new()));
        let chunk: Vec<LaserPoint> = pipeline.produce_fifo_chunk(4, 30_000, true).to_vec();
        assert_eq!(chunk.len(), 4);
        let park = LaserPoint::blanked(0.25, -0.5);
        for p in &chunk {
            assert_eq!(p.x, park.x);
            assert_eq!(p.y, park.y);
            assert_eq!((p.r, p.g, p.b, p.intensity), (0, 0, 0, 0));
        }
    }

    #[test]
    fn produce_frame_swap_no_frame_returns_empty_and_no_cache() {
        // Frame-swap before any frame: empty composed → empty slice and no cache.
        let mut pipeline = make_pipeline(8);
        let slice = pipeline.produce_frame_swap(30_000, true);
        assert!(slice.is_empty());
        assert!(pipeline.cached_slice().is_none());
    }

    #[test]
    fn produce_fifo_then_cached_returns_same_bytes() {
        let mut pipeline = make_pipeline(0);
        pipeline.set_pending(Frame::new(vec![lit_point(0.0), lit_point(0.5)]));
        let produced: Vec<LaserPoint> = pipeline.produce_fifo_chunk(8, 30_000, true).to_vec();
        assert!(!produced.is_empty());
        let cached = pipeline.cached_slice().expect("cache set after produce");
        assert_eq!(cached, produced.as_slice());
    }

    #[test]
    fn invalidate_clears_cache() {
        let mut pipeline = make_pipeline(0);
        pipeline.set_pending(Frame::new(vec![lit_point(0.0)]));
        let _ = pipeline.produce_fifo_chunk(4, 30_000, true);
        assert!(pipeline.cached_slice().is_some());
        pipeline.invalidate();
        assert!(pipeline.cached_slice().is_none());
    }

    #[test]
    fn arm_startup_blank_decrements_across_calls() {
        // Use idle_policy::Blank and an empty filter; arm 6 startup-blank points
        // and produce two 4-point chunks. The first must come back fully blanked
        // (lit input → zeroed colors), the second only the first 2 points blanked.
        let frame: Vec<LaserPoint> = (0..8).map(|i| lit_point(i as f32 * 0.1)).collect();
        let mut pipeline = make_pipeline(0);
        pipeline.set_pending(Frame::new(frame));
        pipeline.arm_startup_blank(6);

        let chunk1: Vec<LaserPoint> = pipeline.produce_fifo_chunk(4, 30_000, true).to_vec();
        assert_eq!(chunk1.len(), 4);
        for p in &chunk1 {
            assert_eq!((p.r, p.g, p.b, p.intensity), (0, 0, 0, 0));
        }

        let chunk2: Vec<LaserPoint> = pipeline.produce_fifo_chunk(4, 30_000, true).to_vec();
        assert_eq!(chunk2.len(), 4);
        // First 2 points consume the remaining startup-blank budget.
        for p in &chunk2[..2] {
            assert_eq!((p.r, p.g, p.b, p.intensity), (0, 0, 0, 0));
        }
        // Remaining points retain their lit colors.
        for p in &chunk2[2..] {
            assert!(p.intensity > 0);
        }
    }

    #[test]
    fn reset_engine_invalidates_cache() {
        let mut pipeline = make_pipeline(0);
        pipeline.set_pending(Frame::new(vec![lit_point(0.0)]));
        let _ = pipeline.produce_fifo_chunk(4, 30_000, true);
        assert!(pipeline.cached_slice().is_some());
        pipeline.reset_engine();
        assert!(pipeline.cached_slice().is_none());
    }

    /// Output filter that records reset reasons.
    struct RecordingFilter {
        resets: Arc<Mutex<Vec<OutputResetReason>>>,
    }
    impl OutputFilter for RecordingFilter {
        fn reset(&mut self, reason: OutputResetReason) {
            self.resets.lock().unwrap().push(reason);
        }
        fn filter(&mut self, _points: &mut [LaserPoint], _ctx: &OutputFilterContext) {}
    }

    #[test]
    fn reset_output_filter_is_wired() {
        let resets = Arc::new(Mutex::new(Vec::new()));
        let filter = Box::new(RecordingFilter {
            resets: Arc::clone(&resets),
        });
        let mut pipeline = SlicePipeline::new(
            make_engine(),
            std::time::Duration::ZERO,
            Some(filter),
            IdlePolicy::Blank,
            0,
        );
        pipeline.reset_output_filter(OutputResetReason::SessionStart);
        pipeline.reset_output_filter(OutputResetReason::Reconnect);
        assert_eq!(
            *resets.lock().unwrap(),
            vec![
                OutputResetReason::SessionStart,
                OutputResetReason::Reconnect
            ]
        );
    }
}
