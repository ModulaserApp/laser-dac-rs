//! PresentationEngine and ColorDelayLine — core frame lifecycle internals.

use std::time::Duration;

use crate::point::LaserPoint;

use super::{duration_to_points, Frame, TransitionContext, TransitionFn, TransitionPlan};

/// Where a cut starts, and how long the beam is held there first.
#[derive(Clone, Copy, Default)]
pub(crate) struct CutStart {
    /// `None` when nothing was put out yet: the hold is then where the new
    /// frame starts.
    pub from: Option<LaserPoint>,
    pub hold: Duration,
}

/// The shortest hold at any rate. Longer than an output filter that smooths
/// over a few points looks back.
const MIN_CUT_HOLD_POINTS: usize = 8;

// =============================================================================
// PresentationEngine
// =============================================================================

/// Core frame lifecycle manager.
///
/// Manages the current and pending frames, cursor position, and transition
/// point insertion. Provides two delivery modes:
///
/// - [`fill_chunk`](Self::fill_chunk): FIFO delivery for queue-based DACs.
///   Traverses the drawable, inserting transition points at frame boundaries.
/// - [`compose_hardware_frame`](Self::compose_hardware_frame): Frame-swap
///   delivery. Returns a complete composed frame with transition points.
#[cfg_attr(feature = "testutils", doc(hidden))]
#[cfg_attr(not(feature = "testutils"), allow(dead_code))]
pub struct PresentationEngine {
    /// The currently playing frame.
    pub(crate) current_base: Option<Frame>,
    /// The next frame to promote (latest-wins).
    pub(crate) pending_base: Option<Frame>,
    /// Working buffer: base-only frame points (FIFO) or composed frame (FrameSwap).
    drawable: Vec<LaserPoint>,
    /// Whether the drawable needs to be rebuilt from current_base.
    drawable_dirty: bool,
    /// Current read cursor within `drawable`.
    cursor: usize,
    /// Transition function for generating blanking between frames.
    transition_fn: TransitionFn,
    /// Buffer for transition points injected between frames.
    transition_buf: Vec<LaserPoint>,
    /// Read cursor within transition_buf.
    transition_cursor: usize,
    /// True when transition_buf holds self-loop points (can be discarded if
    /// a pending frame arrives before they are fully drained).
    transition_is_self_loop: bool,
    /// Length of the transition prefix in the last composed frame-swap drawable.
    frame_swap_transition_len: usize,
    /// PPS used to compose the cached frame-swap drawable. A runtime rate
    /// change invalidates steady self-loop composition after the in-flight
    /// SlicePipeline cache has been committed.
    frame_swap_composed_pps: Option<u32>,
    /// Maximum hardware frame capacity (frame-swap only). When set, composed
    /// frames are clamped by first trimming the generated transition prefix,
    /// then—only if the authored points still exceed capacity—truncating the tail.
    frame_capacity: Option<usize>,
    /// Point emitted while the engine has no drawable content — no frame yet, or
    /// an empty ("clear the display") frame. Defaults to a blanked origin point;
    /// the pipeline sets it to the configured park position under
    /// [`IdlePolicy::Park`](crate::config::IdlePolicy) so armed-but-idle output
    /// holds park instead of snapping to (0,0).
    idle_blank: LaserPoint,
    /// Set until the next chunk or hardware frame, which starts the pending
    /// frame at once.
    cut: bool,
    cut_start: CutStart,
    /// A cut to an empty frame leaves the beam at the idle point. There is no
    /// frame to loop there, so the transition function is not asked for one:
    /// an application may light what it returns.
    parked: bool,
    /// Points of a cut's hold and travel that are still to be delivered.
    cut_travel_left: usize,
    /// How many points at the start of the last delivery belonged to it.
    dark_prefix: usize,
}

impl PresentationEngine {
    /// Create a new engine with the given transition function.
    pub fn new(transition_fn: TransitionFn) -> Self {
        Self {
            current_base: None,
            pending_base: None,
            drawable: Vec::new(),
            drawable_dirty: true,
            cursor: 0,
            transition_fn,
            transition_buf: Vec::new(),
            transition_cursor: 0,
            transition_is_self_loop: false,
            frame_swap_transition_len: 0,
            frame_swap_composed_pps: None,
            frame_capacity: None,
            idle_blank: LaserPoint::blanked(0.0, 0.0),
            cut: false,
            cut_start: CutStart::default(),
            parked: false,
            cut_travel_left: 0,
            dark_prefix: 0,
        }
    }

    /// Set the maximum hardware frame capacity for frame-swap clamping.
    pub fn set_frame_capacity(&mut self, cap: Option<usize>) {
        self.frame_capacity = cap;
    }

    /// Set the point held while the engine has no drawable content (see
    /// [`idle_blank`](Self::idle_blank)). Preserved across [`reset`](Self::reset)
    /// like `frame_capacity`, since it is configuration rather than runtime state.
    pub fn set_idle_blank_point(&mut self, point: LaserPoint) {
        self.idle_blank = point;
    }

    /// Reset all runtime state. Preserves the transition_fn and frame_capacity.
    pub fn reset(&mut self) {
        self.current_base = None;
        self.pending_base = None;
        self.drawable.clear();
        self.drawable_dirty = true;
        self.cursor = 0;
        self.transition_buf.clear();
        self.transition_cursor = 0;
        self.transition_is_self_loop = false;
        self.frame_swap_transition_len = 0;
        self.frame_swap_composed_pps = None;
        self.cut = false;
        self.cut_start = CutStart::default();
        self.parked = false;
        self.cut_travel_left = 0;
        self.dark_prefix = 0;
    }

    /// Returns true once a logical frame has been submitted to the engine.
    pub fn has_logical_frame(&self) -> bool {
        self.current_base.is_some()
    }

    /// Submit a new frame. Latest-wins: multiple calls before consumption
    /// keep only the most recent frame.
    ///
    /// If no current frame exists, the pending is immediately promoted.
    pub fn set_pending(&mut self, frame: Frame) {
        if self.current_base.is_none() && !self.cut {
            self.current_base = Some(frame);
            self.drawable_dirty = true;
            self.cursor = 0;
        } else {
            self.pending_base = Some(frame);
            // Don't mark dirty yet — we compose on promotion
        }
    }

    /// Submit a frame that replaces the current one at the next delivery
    /// instead of at its end. A frame submitted before that takes its place.
    /// The beam is held at [`CutStart::from`], because it may be crossing it
    /// at speed, and then travels as the transition function plans. All of
    /// that is dark.
    pub(crate) fn cut_to(&mut self, frame: Frame) {
        self.pending_base = Some(frame);
        self.cut = true;
    }

    /// Where a cut in the next delivery starts. Told before each one, because
    /// a disarm can still come between the request for a cut and the cut.
    pub(crate) fn set_cut_start(&mut self, start: CutStart) {
        self.cut_start = start;
    }

    pub(crate) fn cut_is_waiting(&self) -> bool {
        self.cut
    }

    /// How many points at the start of the last chunk or hardware frame must
    /// be dark: the hold and travel of a cut, and the idle point after a cut
    /// to an empty frame.
    pub(crate) fn dark_prefix(&self) -> usize {
        self.dark_prefix
    }

    /// Take the frame of a requested cut and plan the way to it.
    fn take_cut(&mut self, context: &TransitionContext) -> Option<(Frame, Vec<LaserPoint>)> {
        if !std::mem::take(&mut self.cut) {
            return None;
        }
        let frame = self.pending_base.take()?;
        self.parked = frame.is_empty();
        let to = frame.first_point().unwrap_or(&self.idle_blank);
        let from = self.cut_start.from.unwrap_or(*to);
        let from = LaserPoint::blanked(from.x, from.y);
        let hold = duration_to_points(self.cut_start.hold, context.pps);
        let mut travel = vec![from; hold.max(MIN_CUT_HOLD_POINTS)];
        // `Coalesce` joins a frame to a beam that moves along with it. After a
        // hold it only means that there is nothing left to travel.
        if let TransitionPlan::Transition(points) = (self.transition_fn)(&from, to, context) {
            travel.extend(points.iter().map(|p| LaserPoint::blanked(p.x, p.y)));
        }
        Some((frame, travel))
    }

    /// FIFO delivery: fill `buffer[..max_points]` from the current frame.
    ///
    /// Traverses the base frame points cyclically. At each seam (cursor
    /// wrap), the transition function is called dynamically against the
    /// latest pending frame (if any) or the current frame (self-loop).
    /// This ensures the seam always reflects the most recent state — no
    /// stale self-loop transition is emitted before a real frame change.
    ///
    /// Returns the number of points written (always `max_points` if a
    /// frame is available, 0 if no frame has been submitted).
    pub fn fill_chunk(&mut self, buffer: &mut [LaserPoint], max_points: usize, pps: u32) -> usize {
        let max_points = max_points.min(buffer.len());
        let transition_context = TransitionContext { pps };

        if let Some((frame, travel)) = self.take_cut(&transition_context) {
            self.current_base = Some(frame);
            self.drawable_dirty = true;
            self.cursor = 0;
            self.cut_travel_left = travel.len();
            self.transition_buf = travel;
            self.transition_cursor = 0;
            self.transition_is_self_loop = false;
        }
        self.dark_prefix = self.cut_travel_left.min(max_points);
        self.cut_travel_left -= self.dark_prefix;

        // Rebuild drawable if dirty (no-op when current_base is None)
        if self.drawable_dirty {
            self.refresh_drawable();
        }

        // No frame yet or empty frame: hold the idle-blank point (origin by
        // default, or the configured park position).
        if self.current_base.is_none() || (self.drawable.is_empty() && !self.parked) {
            buffer[..max_points].fill(self.idle_blank);
            return max_points;
        }

        let mut written = 0;
        while written < max_points {
            // Drain pending transition points — but if they are stale
            // self-loop points and a pending frame has arrived, discard
            // them and promote immediately. Only safe when nothing has been
            // emitted yet (cursor == 0); a partial emission has already
            // started moving toward `current.last`'s self-loop destination,
            // and promoting now would compute a fresh transition starting
            // at `current.last` — creating a backward jump in the output
            // stream that downstream motion safety will slew-limit.
            if self.transition_cursor < self.transition_buf.len() {
                if self.transition_is_self_loop
                    && self.pending_base.is_some()
                    && self.transition_cursor == 0
                {
                    self.transition_buf.clear();
                    self.transition_is_self_loop = false;
                    self.promote_pending(&transition_context);

                    if self.drawable.is_empty() {
                        buffer[written..max_points].fill(self.idle_blank);
                        return max_points;
                    }
                    continue;
                }

                // Batch-drain as many transition points as fit in the output.
                let src = &self.transition_buf[self.transition_cursor..];
                let n = src.len().min(max_points - written);
                buffer[written..written + n].copy_from_slice(&src[..n]);
                written += n;
                self.transition_cursor += n;
                continue;
            }

            if self.parked {
                if self.pending_base.as_ref().is_none_or(Frame::is_empty) {
                    self.pending_base = None;
                    // Also what a filter still holds from before, however long.
                    self.dark_prefix = max_points;
                    buffer[written..max_points].fill(self.idle_blank);
                    return max_points;
                }
                self.promote_pending(&transition_context);
                continue;
            }

            // Batch-copy drawable points until the next seam or buffer full.
            let src = &self.drawable[self.cursor..];
            let n = src.len().min(max_points - written);
            buffer[written..written + n].copy_from_slice(&src[..n]);
            written += n;
            self.cursor += n;

            // At the seam: compute transition dynamically against pending or self
            if self.cursor >= self.drawable.len() {
                if self.pending_base.is_some() {
                    self.promote_pending(&transition_context);

                    if self.drawable.is_empty() {
                        buffer[written..max_points].fill(self.idle_blank);
                        return max_points;
                    }
                } else {
                    // Self-loop: compute seam dynamically using drawable first/last.
                    // drawable is non-empty here (checked above) and is always a
                    // direct copy of current_base.points(), so these unwraps are safe.
                    let last = self.drawable.last().unwrap();
                    let first = self.drawable.first().unwrap();
                    match (self.transition_fn)(last, first, &transition_context) {
                        TransitionPlan::Transition(points) => {
                            self.transition_buf = points;
                            self.transition_cursor = 0;
                            self.transition_is_self_loop = true;
                            self.cursor = 0;
                        }
                        TransitionPlan::Coalesce => {
                            self.cursor = if self.drawable.len() > 1 { 1 } else { 0 };
                        }
                    }
                }
            }
        }

        written
    }

    /// Frame-swap delivery: compose and return a complete hardware frame.
    ///
    /// On frame change (A→B): computes `transition_fn(A.last, B.first)`,
    /// composes `[transition | B_points]`, then promotes B to current.
    /// The next call without a pending frame will recompute the self-loop.
    ///
    /// On self-loop (no pending): computes `transition_fn(A.last, A.first)`,
    /// composes `[transition | A_points]` (or coalesced).
    pub fn compose_hardware_frame(&mut self, pps: u32) -> &[LaserPoint] {
        self.compose_drawable(pps);
        // A small frame, or one that fills the device, has no room for all of a
        // cut's travel. The rest of the darkness goes to the frames after it.
        let dark = self.cut_travel_left.min(self.drawable.len());
        self.cut_travel_left -= dark;
        self.dark_prefix = if self.parked {
            self.drawable.len()
        } else {
            dark
        };
        &self.drawable
    }

    fn compose_drawable(&mut self, pps: u32) {
        let transition_context = TransitionContext { pps };
        if let Some((frame, travel)) = self.take_cut(&transition_context) {
            self.drawable.clear();
            self.drawable.extend_from_slice(&travel);
            self.drawable.extend_from_slice(frame.points());
            if self.parked {
                self.drawable.push(self.idle_blank);
            }
            self.frame_swap_transition_len = travel.len();
            self.clamp_to_capacity();
            self.cut_travel_left = travel.len();
            self.frame_swap_composed_pps = Some(pps);
            self.current_base = Some(frame);
            self.drawable_dirty = true;
            return;
        }
        if let Some(pending) = self.pending_base.take() {
            // Frame change: A→B transition.
            // Compute transition from current (A) to pending (B) BEFORE promoting.
            let plan = match (self.end_of_current(), pending.first_point()) {
                (Some(last), Some(first)) => (self.transition_fn)(last, first, &transition_context),
                _ => TransitionPlan::Transition(vec![]),
            };

            self.drawable.clear();
            match plan {
                TransitionPlan::Transition(transition) => {
                    self.frame_swap_transition_len = transition.len();
                    self.drawable.extend_from_slice(&transition);
                    self.drawable.extend_from_slice(pending.points());
                }
                TransitionPlan::Coalesce => {
                    self.frame_swap_transition_len = 0;
                    // A.last ≈ B.first — skip B's first point to avoid a
                    // duplicate logical seam sample in the hardware frame.
                    let pts = pending.points();
                    self.drawable
                        .extend_from_slice(if pts.len() > 1 { &pts[1..] } else { pts });
                }
            }

            // Empty frame submitted: send the idle-blank point to clear the display
            if self.drawable.is_empty() {
                self.drawable.push(self.idle_blank);
            }

            self.clamp_to_capacity();
            self.frame_swap_composed_pps = Some(pps);

            self.parked &= pending.is_empty();
            // Promote B to current. Mark dirty so next call builds self-loop.
            self.current_base = Some(pending);
            self.drawable_dirty = true;

            return;
        }

        // No pending: self-loop for current frame. Runtime PPS participates in
        // composition because transition dwell counts may depend on it.
        if self.drawable_dirty || self.frame_swap_composed_pps != Some(pps) {
            self.refresh_drawable_for_frame_swap(&transition_context);
        }
    }

    /// Rebuild drawable for frame-swap: includes self-loop transition.
    ///
    /// Frame-swap DACs send the entire drawable as one atomic frame, so the
    /// transition from last→first point is included for clean looping.
    /// For nearly-closed shapes (circles), `Coalesce` omits the last base
    /// point so the frame loops seamlessly without a duplicate seam point.
    fn refresh_drawable_for_frame_swap(&mut self, transition_context: &TransitionContext) {
        self.drawable.clear();
        self.drawable_dirty = false;
        self.frame_swap_transition_len = 0;
        self.frame_swap_composed_pps = Some(transition_context.pps);

        let Some(current) = &self.current_base else {
            return;
        };

        if current.is_empty() {
            self.drawable.push(self.idle_blank);
            return;
        }

        let points = current.points();
        self.frame_swap_transition_len = build_self_loop_drawable(
            &self.transition_fn,
            points,
            &mut self.drawable,
            transition_context,
        );
        self.clamp_to_capacity();
    }

    /// Clamp the composed drawable to `frame_capacity`.
    ///
    /// Trims the leading transition prefix first (it is generated filler, safe
    /// to shorten). If the *authored* frame points alone still exceed capacity,
    /// truncate the tail as a last resort — an oversized frame is rejected by
    /// some encoders (the Helios SDK refuses > 4095 points) and undefined on
    /// others, so a clamped frame is strictly safer than an oversized one.
    ///
    /// Note: `current_base` retains the full authored frame, so the subsequent
    /// self-loop seam is still computed from the authored last point even after
    /// a tail truncation — the seam then launches from a point that isn't
    /// displayed. This is cosmetic and only reachable in the already-pathological
    /// oversized-frame case, so it is accepted rather than special-cased.
    fn clamp_to_capacity(&mut self) {
        if let Some(cap) = self.frame_capacity {
            if self.drawable.len() > cap {
                let excess = self.drawable.len() - cap;
                let trim = excess.min(self.frame_swap_transition_len);
                self.drawable.drain(..trim);
                self.frame_swap_transition_len -= trim;

                if self.drawable.len() > cap {
                    warn_oversized_frame(self.drawable.len(), cap);
                    self.drawable.truncate(cap);
                }
            }
        }
    }

    /// Where the beam is when the current frame ends.
    fn end_of_current(&self) -> Option<&LaserPoint> {
        if self.parked {
            return Some(&self.idle_blank);
        }
        self.current_base.as_ref().and_then(Frame::last_point)
    }

    /// Promote pending frame to current for FIFO delivery.
    ///
    /// Computes the A→B transition, promotes the pending frame, rebuilds
    /// the drawable, and sets the cursor appropriately.
    fn promote_pending(&mut self, transition_context: &TransitionContext) {
        let pending = self.pending_base.take().unwrap();

        let plan = match (self.end_of_current(), pending.first_point()) {
            (Some(last), Some(first)) => (self.transition_fn)(last, first, transition_context),
            _ => TransitionPlan::Transition(vec![]),
        };

        self.parked = false;
        self.current_base = Some(pending);
        self.refresh_drawable();

        match plan {
            TransitionPlan::Transition(points) => {
                self.transition_buf = points;
                self.transition_cursor = 0;
                self.transition_is_self_loop = false;
                self.cursor = 0;
            }
            TransitionPlan::Coalesce => {
                self.cursor = if self.drawable.len() > 1 { 1 } else { 0 };
            }
        }
    }

    /// Rebuild the FIFO drawable from the current base frame.
    ///
    /// Contains only the base frame points. Transition points are computed
    /// dynamically at seam time in `fill_chunk`.
    fn refresh_drawable(&mut self) {
        self.drawable.clear();
        self.drawable_dirty = false;

        let Some(current) = &self.current_base else {
            return;
        };

        if current.is_empty() {
            return;
        }

        self.drawable.extend_from_slice(current.points());
    }
}

/// Rate-limited (≤ once/sec) warning that an authored frame exceeded the
/// hardware frame capacity and was truncated. Runs on the single scheduler
/// thread, so a `thread_local` last-warn timestamp is sufficient.
fn warn_oversized_frame(len: usize, cap: usize) {
    use std::cell::Cell;
    use std::time::{Duration, Instant};
    thread_local! {
        static LAST_WARN: Cell<Option<Instant>> = const { Cell::new(None) };
    }
    LAST_WARN.with(|last| {
        let now = Instant::now();
        let emit = match last.get() {
            Some(t) => now.duration_since(t) >= Duration::from_secs(1),
            None => true,
        };
        if emit {
            last.set(Some(now));
            log::warn!(
                "authored frame has {len} points, exceeding hardware frame_capacity {cap}; truncating tail"
            );
        }
    });
}

/// Build a seam-adjusted drawable for a self-loop, applying the transition
/// function to the seam between the frame's last and first points.
///
/// For `Transition(points)`: places the transition as a prefix before the
/// base frame points (used by frame-swap delivery).
///
/// For `Coalesce`: omits the last base point so the loop represents the
/// seam point once. Single-point frames are kept unchanged.
///
/// Returns the number of transition points in the drawable.
fn build_self_loop_drawable(
    transition_fn: &TransitionFn,
    base: &[LaserPoint],
    drawable: &mut Vec<LaserPoint>,
    transition_context: &TransitionContext,
) -> usize {
    let last = base.last().unwrap();
    let first = base.first().unwrap();
    let plan = transition_fn(last, first, transition_context);

    match plan {
        TransitionPlan::Transition(pts) => {
            let transition_len = pts.len();
            drawable.extend_from_slice(&pts);
            drawable.extend_from_slice(base);
            transition_len
        }
        TransitionPlan::Coalesce => {
            // Omit the last base point for len > 1 — on wrap, cursor returns to
            // first which is the same logical point.
            let end = if base.len() > 1 {
                base.len() - 1
            } else {
                base.len()
            };
            drawable.extend_from_slice(&base[..end]);
            0
        }
    }
}

// =============================================================================
// ColorDelayLine
// =============================================================================

/// Stateful color delay that carries across chunk boundaries.
///
/// For FIFO DACs, color delay is applied per-chunk. Without carry-over state,
/// the first `delay` points of every chunk get blanked, causing periodic
/// micro-brightness drops at chunk boundaries. This struct maintains a ring
/// buffer of the last `delay` color values so they carry into the next chunk.
pub(crate) struct ColorDelayLine {
    delay: usize,
    /// Ring buffer of the last `delay` colors from the previous chunk.
    carry: Vec<(u16, u16, u16, u16)>,
    /// Pre-allocated buffer for the chunk tail the in-place shift overwrites.
    scratch: Vec<(u16, u16, u16, u16)>,
}

impl ColorDelayLine {
    pub fn new(delay: usize) -> Self {
        Self {
            delay,
            carry: vec![(0, 0, 0, 0); delay],
            scratch: Vec::new(),
        }
    }

    /// Current delay in points.
    #[allow(dead_code)]
    pub fn delay(&self) -> usize {
        self.delay
    }

    /// Reset the carry buffer (e.g., after reconnect).
    pub fn reset(&mut self) {
        self.carry.fill((0, 0, 0, 0));
    }

    /// Resize the delay line to a new point count.
    ///
    /// - **Grow**: pads the front of the carry buffer with black (oldest slots).
    /// - **Shrink**: keeps the most recent entries (trims from the front).
    /// - **Equal**: no-op.
    pub fn resize(&mut self, new_delay: usize) {
        if new_delay == self.delay {
            return;
        }
        if new_delay == 0 {
            self.delay = 0;
            self.carry.clear();
            return;
        }
        if new_delay > self.delay {
            // Grow: prepend black entries, keep existing carry at the end
            let extra = new_delay - self.delay;
            let mut new_carry = vec![(0, 0, 0, 0); extra];
            new_carry.extend_from_slice(&self.carry);
            self.carry = new_carry;
        } else {
            // Shrink: keep only the most recent (tail) entries
            self.carry.drain(..self.delay - new_delay);
        }
        self.delay = new_delay;
    }

    /// Apply color delay to a chunk, using carried state from the previous chunk.
    pub fn apply(&mut self, points: &mut [LaserPoint]) {
        if self.delay == 0 || points.is_empty() {
            return;
        }

        let n = points.len();
        let delay = self.delay;
        // Tail colors that shift past the end of this chunk and into the next.
        let keep = delay.min(n);

        self.scratch.clear();
        self.scratch.extend(
            points[n - keep..]
                .iter()
                .map(|p| (p.r, p.g, p.b, p.intensity)),
        );

        // Back-to-front so each source is read before it is overwritten.
        for i in (delay..n).rev() {
            let src = points[i - delay];
            let dst = &mut points[i];
            (dst.r, dst.g, dst.b, dst.intensity) = (src.r, src.g, src.b, src.intensity);
        }

        // `carry` holds `delay` entries, so this fills exactly the vacated `keep` head.
        for (point, &(r, g, b, intensity)) in points.iter_mut().zip(&self.carry) {
            (point.r, point.g, point.b, point.intensity) = (r, g, b, intensity);
        }

        // Roll `carry` forward by `keep`.
        if keep == delay {
            self.carry.copy_from_slice(&self.scratch);
        } else {
            self.carry.copy_within(keep.., 0);
            self.carry[delay - keep..].copy_from_slice(&self.scratch);
        }
        debug_assert_eq!(self.carry.len(), self.delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::TransitionPlan;

    fn frame_of(n: usize) -> Frame {
        let pts: Vec<LaserPoint> = (0..n)
            .map(|i| LaserPoint::new(i as f32 * 0.0001, 0.0, 1000, 1000, 1000, 1000))
            .collect();
        Frame::new(pts)
    }

    /// An authored frame whose points alone exceed `frame_capacity` must be
    /// truncated (not sent oversized) once the transition prefix is exhausted.
    #[test]
    fn oversized_authored_frame_is_truncated_to_capacity() {
        const CAP: usize = 4_095;
        // Transition function returns a 10-point prefix.
        let mut engine = PresentationEngine::new(Box::new(|_, _, _| {
            TransitionPlan::Transition(vec![LaserPoint::blanked(0.0, 0.0); 10])
        }));
        engine.set_frame_capacity(Some(CAP));

        // Prime a current frame so the swap computes an A->B transition.
        engine.set_pending(frame_of(4));
        let _ = engine.compose_hardware_frame(30_000);

        // Now swap in an over-capacity authored frame.
        engine.set_pending(frame_of(5_000));
        let composed = engine.compose_hardware_frame(30_000);
        assert_eq!(
            composed.len(),
            CAP,
            "authored frame must be clamped to capacity"
        );
    }

    /// The configured idle-blank point is used both before any frame and for an
    /// empty ("clear the display") frame, including when an empty pending frame
    /// is promoted at the seam mid-chunk.
    #[test]
    fn idle_blank_point_used_for_no_content_and_empty_frame() {
        let mut engine =
            PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new())));
        let park = LaserPoint::blanked(0.25, -0.5);
        engine.set_idle_blank_point(park);

        // No frame yet: fill holds the idle-blank point.
        let mut buf = vec![LaserPoint::default(); 4];
        assert_eq!(engine.fill_chunk(&mut buf, 4, 30_000), 4);
        assert!(buf.iter().all(|p| p.x == park.x && p.y == park.y));

        // Empty frame ("clear the display") reports a logical frame but no
        // drawable content, so it also holds the idle-blank point.
        engine.set_pending(Frame::new(Vec::new()));
        assert!(engine.has_logical_frame());
        let mut buf = vec![LaserPoint::default(); 4];
        assert_eq!(engine.fill_chunk(&mut buf, 4, 30_000), 4);
        assert!(buf.iter().all(|p| p.x == park.x && p.y == park.y));
    }

    /// A pending empty frame promoted at the seam mid-chunk fills the remainder
    /// with the idle-blank point rather than the origin.
    #[test]
    fn idle_blank_point_used_for_midchunk_empty_promotion() {
        let mut engine = PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Coalesce));
        let park = LaserPoint::blanked(0.1, 0.2);
        engine.set_idle_blank_point(park);

        // Prime a 2-point frame, then queue an empty frame to promote at the seam.
        engine.set_pending(frame_of(2));
        engine.set_pending(Frame::new(Vec::new()));

        // Ask for more points than the current frame holds so the seam is hit
        // and the empty pending frame is promoted, blanking the tail to park.
        let mut buf = vec![LaserPoint::default(); 8];
        assert_eq!(engine.fill_chunk(&mut buf, 8, 30_000), 8);
        // The tail (after the current frame drains) must be the idle-blank point.
        assert!(buf[2..].iter().all(|p| p.x == park.x && p.y == park.y));
    }

    #[test]
    fn frame_swap_self_loop_recomposes_when_runtime_pps_changes() {
        let mut engine = PresentationEngine::new(Box::new(|_, _, context| {
            TransitionPlan::Transition(vec![
                LaserPoint::blanked(0.0, 0.0);
                (context.pps / 1_000) as usize
            ])
        }));
        engine.set_pending(frame_of(2));

        let at_one_kpps = engine.compose_hardware_frame(1_000).to_vec();
        assert_eq!(at_one_kpps.len(), 3);

        // No pending frame: a newly produced steady self-loop must still use
        // the new runtime rate when composing transition dwell points.
        let at_two_kpps = engine.compose_hardware_frame(2_000).to_vec();
        assert_eq!(at_two_kpps.len(), 4);
        assert_ne!(at_one_kpps, at_two_kpps);
    }

    /// The self-loop (no pending) refresh path must also clamp an over-capacity
    /// authored frame.
    #[test]
    fn oversized_self_loop_frame_is_truncated_to_capacity() {
        const CAP: usize = 4_095;
        let mut engine = PresentationEngine::new(Box::new(|_, _, _| {
            TransitionPlan::Transition(vec![LaserPoint::blanked(0.0, 0.0); 10])
        }));
        engine.set_frame_capacity(Some(CAP));

        engine.set_pending(frame_of(5_000));
        let _ = engine.compose_hardware_frame(30_000); // frame-change path
        let composed = engine.compose_hardware_frame(30_000); // self-loop refresh
        assert_eq!(composed.len(), CAP);
    }
}
