//! What was made before the application changed its mind: `FrameSession::cut_to`,
//! which replaces the frame that is playing before its end, and `disarm`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::backend::{BackendKind, DacBackend, FifoBackend, FrameSwapBackend, WriteOutcome};
use crate::buffer_estimate::{BufferEstimator, SoftwareDecayEstimator};
use crate::config::IdlePolicy;
use crate::device::{DacCapabilities, DacInfo, DacType, OutputModel};
use crate::error::Result as DacResult;
use crate::point::LaserPoint;
use crate::presentation::content_source::{
    ContentSourceKind, FifoContentSource, FrameContentSource,
};
use crate::presentation::driver;
use crate::presentation::engine::PresentationEngine;
use crate::presentation::output_model::{
    for_backend, Clock, LoopCtx, OutputModelAdapter, PreciseWait, ShutterState, StepOutcome,
    SystemClock,
};
use crate::presentation::slice_pipeline::SlicePipeline;
use crate::presentation::{
    duration_to_points, Frame, FrameSession, FrameSessionConfig, FrameSessionMetrics, OutputFilter,
    OutputFilterContext, TransitionFn, TransitionPlan,
};
use crate::session::{ControlMsg, SessionControl};
use crate::stream::chunk_producer::ChunkProducer;
use crate::stream::ChunkResult;

const FULL: u16 = u16::MAX;
/// Largest distance between two points of the frames and travels used here.
const STEP: f32 = 0.05;

fn red(x: f32, y: f32) -> LaserPoint {
    LaserPoint::new(x, y, FULL, 0, 0, FULL)
}

fn green(x: f32, y: f32) -> LaserPoint {
    LaserPoint::new(x, y, 0, FULL, 0, FULL)
}

fn is_dark(p: &LaserPoint) -> bool {
    (p.r, p.g, p.b, p.intensity) == (0, 0, 0, 0)
}

fn step(a: &LaserPoint, b: &LaserPoint) -> f32 {
    (a.x - b.x).abs().max((a.y - b.y).abs())
}

/// A red line that ends far from where it starts.
fn old_frame() -> Frame {
    Frame::new((0..30).map(|i| red(-0.7 + STEP * i as f32, 0.5)).collect())
}

fn new_frame() -> Frame {
    Frame::new(
        (0..12)
            .map(|i| green(0.3, -0.6 + STEP * i as f32))
            .collect(),
    )
}

/// A travel plan of an application: it holds the last point lit, travels in
/// the dark, and holds the next point lit.
fn holding_travel() -> TransitionFn {
    Box::new(|from, to, _| {
        let steps = (step(from, to) / STEP).ceil() as usize;
        let mut points = vec![*from; 3];
        points.extend((1..steps).map(|i| {
            let t = i as f32 / steps as f32;
            LaserPoint::blanked(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t)
        }));
        points.extend([*to; 3]);
        TransitionPlan::Transition(points)
    })
}

fn joining_travel() -> TransitionFn {
    Box::new(|_, _, _| TransitionPlan::Coalesce)
}

/// Lets every point out some points later, as a smoothing filter does.
struct Late(VecDeque<LaserPoint>);

impl Late {
    fn by(points: usize) -> Self {
        Self(vec![LaserPoint::default(); points].into())
    }
}

impl OutputFilter for Late {
    fn filter(&mut self, points: &mut [LaserPoint], _: &OutputFilterContext) {
        for point in points {
            self.0.push_back(*point);
            *point = self.0.pop_front().unwrap();
        }
    }
}

fn pipeline(travel: TransitionFn, delay: Duration, filter: bool) -> SlicePipeline {
    let filter = filter.then(|| Box::new(Late::by(2)) as Box<dyn OutputFilter>);
    let idle = IdlePolicy::Park { x: 0.9, y: 0.9 };
    SlicePipeline::new(PresentationEngine::new(travel), delay, filter, idle, 0)
}

/// The next `points` points, in slices of `slice`.
fn produce(pipeline: &mut SlicePipeline, points: usize, slice: usize, pps: u32) -> Vec<LaserPoint> {
    let mut out = Vec::with_capacity(points);
    while out.len() < points {
        let size = slice.min(points - out.len());
        out.extend_from_slice(pipeline.produce_fifo_chunk(size, pps, true));
        FifoContentSource::commit_written(pipeline, size, true);
    }
    out
}

/// Cuts at every point of a line and of the travels around it, with every
/// kind of history that could still hold an old colour.
#[test]
fn nothing_old_is_lit_after_a_cut_wherever_it_falls() {
    let delays = [0, 50, 65_000].map(Duration::from_micros);
    for (pps, slice) in [
        (1_000, 7),
        (10_000, 7),
        (30_000, 64),
        (30_000, 1),
        (100_000, 500),
    ] {
        let hold = duration_to_points(Duration::from_micros(500), pps).max(8);
        for (delay, filter) in delays.into_iter().flat_map(|d| [(d, false), (d, true)]) {
            let settle = duration_to_points(delay, pps) + 200;
            for before in 1..=130 {
                let what = format!("{pps} pps, slices of {slice}, {delay:?}, {filter}, {before}");
                let mut pipeline = pipeline(holding_travel(), delay, filter);
                pipeline.set_pending(old_frame());
                let last = *produce(&mut pipeline, before, slice, pps).last().unwrap();

                pipeline.cut_to(new_frame());
                let after = produce(&mut pipeline, settle, slice, pps);

                assert!(after.iter().all(|p| p.r == 0), "old light: {what}");
                let lit = after.iter().position(|p| p.g > 0).expect(&what);
                assert!(lit >= hold, "lit after {lit} points: {what}");
                if filter && before < 3 {
                    continue; // The filter itself still jumps to its first point.
                }
                let path = std::iter::once(&last).chain(&after);
                let widest = path.clone().zip(path.skip(1)).map(|(a, b)| step(a, b));
                let widest = widest.take(settle).fold(0.0, f32::max);
                assert!(widest < 1.01 * STEP, "a jump of {widest}: {what}");
            }
        }
    }
}

#[test]
fn a_cut_holds_still_travels_and_draws_the_whole_new_frame() {
    let mut pipeline = pipeline(holding_travel(), Duration::ZERO, false);
    pipeline.set_pending(old_frame());
    let last = *produce(&mut pipeline, 10, 10, 30_000).last().unwrap();
    pipeline.cut_to(new_frame());
    let after = produce(&mut pipeline, 200, 50, 30_000);

    let still = after.iter().take_while(|p| step(p, &last) == 0.0).count();
    assert_eq!(
        still,
        15 + 3,
        "half a millisecond, then the plan's own hold"
    );
    let lit = after.iter().position(|p| !is_dark(p)).unwrap();
    assert_eq!(after[lit..lit + 12], *new_frame().points());
}

/// Joined ends are for a beam that is already there, moving along.
#[test]
fn a_cut_to_where_the_beam_is_still_holds_and_skips_nothing() {
    let mut pipeline = pipeline(joining_travel(), Duration::ZERO, false);
    pipeline.set_pending(old_frame());
    let last = *produce(&mut pipeline, 10, 10, 30_000).last().unwrap();
    let dot = Frame::new(vec![green(last.x, last.y), green(last.x + STEP, last.y)]);
    pipeline.cut_to(dot.clone());
    let after = produce(&mut pipeline, 20, 20, 30_000);
    assert!(after[..15].iter().all(is_dark));
    assert_eq!(after[15..17], *dot.points());

    let one = Frame::new(vec![green(0.0, 0.0)]);
    pipeline.cut_to(one.clone());
    assert_eq!(produce(&mut pipeline, 16, 16, 30_000)[15], one.points()[0]);
}

#[test]
fn a_cut_during_the_travel_of_a_cut_goes_on_from_there() {
    let mut pipeline = pipeline(holding_travel(), Duration::from_micros(50), true);
    pipeline.set_pending(old_frame());
    let mut path = produce(&mut pipeline, 20, 20, 30_000);
    for round in 0..50 {
        pipeline.cut_to(if round % 2 == 0 {
            new_frame()
        } else {
            old_frame()
        });
        path.extend(produce(&mut pipeline, 25, 25, 30_000));
    }
    let widest = path.windows(2).skip(2).map(|w| step(&w[0], &w[1]));
    assert!(widest.fold(0.0, f32::max) < 1.01 * STEP);
    pipeline.cut_to(new_frame());
    let after = produce(&mut pipeline, 200, 25, 30_000);
    assert!(after.iter().all(|p| p.r == 0) && after.iter().any(|p| p.g > 0));
}

#[test]
fn a_cut_to_an_empty_frame_travels_to_the_idle_point() {
    let mut pipeline = pipeline(holding_travel(), Duration::ZERO, false);
    pipeline.set_pending(old_frame());
    let last = *produce(&mut pipeline, 10, 10, 30_000).last().unwrap();
    pipeline.cut_to(Frame::new(Vec::new()));
    let after = produce(&mut pipeline, 200, 50, 30_000);
    assert!(after.iter().all(is_dark));
    let path = std::iter::once(&last).chain(&after);
    let widest = path.clone().zip(path.skip(1)).map(|(a, b)| step(a, b));
    assert!(widest.fold(0.0, f32::max) < 1.01 * STEP);
    assert_eq!((after[199].x, after[199].y), (0.9, 0.9));

    pipeline.set_pending(new_frame());
    let next = produce(&mut pipeline, 200, 50, 30_000);
    assert!(next.iter().any(|p| p.g > 0), "a frame sent later is taken");
}

/// A transition function may light what it returns. Nobody asks it for a loop
/// at the idle point, however long the beam stays there.
#[test]
fn a_cut_to_an_empty_frame_stays_dark_whatever_the_application_plans() {
    let calls = Arc::new(Mutex::new(0));
    let travel = |calls: &Arc<Mutex<usize>>| -> TransitionFn {
        let calls = Arc::clone(calls);
        Box::new(move |_, to, _| {
            *calls.lock().unwrap() += 1;
            TransitionPlan::Transition(vec![red(to.x, to.y); 5])
        })
    };
    let mut fifo = pipeline(travel(&calls), Duration::from_micros(300), true);
    fifo.set_pending(old_frame());
    produce(&mut fifo, 10, 10, 30_000);
    fifo.cut_to(Frame::new(Vec::new()));
    assert!(produce(&mut fifo, 500, 50, 30_000).iter().all(is_dark));
    fifo.set_pending(Frame::new(Vec::new()));
    assert!(produce(&mut fifo, 500, 50, 30_000).iter().all(is_dark));
    assert_eq!(*calls.lock().unwrap(), 1, "only for the way there");

    let mut swap = pipeline(travel(&calls), Duration::ZERO, false);
    swap.set_pending(old_frame());
    swap.produce_frame_swap(30_000, true);
    FrameContentSource::commit_written(&mut swap, 0, true);
    swap.cut_to(Frame::new(Vec::new()));
    for _ in 0..3 {
        assert!(swap.produce_frame_swap(30_000, true).iter().all(is_dark));
        FrameContentSource::commit_written(&mut swap, 0, true);
    }
}

/// The way out of an empty frame is planned like any other change of frame.
#[test]
fn a_frame_after_a_cut_to_an_empty_one_is_travelled_to() {
    for swap in [false, true] {
        let mut pipeline = pipeline(holding_travel(), Duration::ZERO, false);
        pipeline.set_pending(old_frame());
        produce(&mut pipeline, 10, 10, 30_000);
        pipeline.cut_to(Frame::new(Vec::new()));
        let mut path = produce(&mut pipeline, 200, 50, 30_000).split_off(199);
        pipeline.set_pending(new_frame());
        path.extend(if swap {
            pipeline.produce_frame_swap(30_000, true).to_vec()
        } else {
            produce(&mut pipeline, 60, 60, 30_000)
        });
        let widest = path.windows(2).map(|w| step(&w[0], &w[1]));
        assert!(widest.fold(0.0, f32::max) < 1.01 * STEP, "{swap}");
        assert!(path.iter().any(|p| p.g > 0), "{swap}");
    }
}

/// The travel callback is given a reference into the frame that was handed
/// over, and a dark starting point.
#[test]
fn the_travel_of_a_cut_is_planned_from_a_dark_point_to_the_frame_itself() {
    let seen: Arc<Mutex<Vec<(LaserPoint, usize)>>> = Arc::default();
    let log = Arc::clone(&seen);
    let travel: TransitionFn = Box::new(move |from, to, _| {
        log.lock().unwrap().push((*from, to as *const _ as usize));
        TransitionPlan::Transition(Vec::new())
    });
    let mut pipeline = pipeline(travel, Duration::ZERO, false);
    pipeline.set_pending(old_frame());
    produce(&mut pipeline, 10, 10, 30_000);
    let frame = new_frame();
    pipeline.cut_to(frame.clone());
    produce(&mut pipeline, 5, 5, 30_000);
    let seen = seen.lock().unwrap();
    let end = old_frame().points()[9];
    let to = &frame.points()[0] as *const _ as usize;
    assert_eq!(*seen, [(LaserPoint::blanked(end.x, end.y), to)]);
}

/// The output filter has already seen a slice that the device refused, so it
/// keeps its place in the stream and only loses its light.
#[test]
fn a_slice_that_still_waits_goes_out_dark() {
    let mut pipeline = pipeline(holding_travel(), Duration::ZERO, false);
    pipeline.set_pending(old_frame());
    let waiting = pipeline.produce_fifo_chunk(10, 30_000, true).to_vec();
    pipeline.cut_to(new_frame());
    let dark: Vec<_> = waiting
        .iter()
        .map(|p| LaserPoint::blanked(p.x, p.y))
        .collect();
    assert_eq!(pipeline.cached_slice().unwrap(), dark);
    FifoContentSource::commit_written(&mut pipeline, 10, true);
    let next = produce(&mut pipeline, 1, 1, 30_000)[0];
    assert_eq!(next, *dark.last().unwrap());
}

/// Where the mirrors are after an output was off is not known.
#[test]
fn a_cut_while_disarmed_waits_longer_before_it_lights() {
    let mut pipeline = pipeline(holding_travel(), Duration::ZERO, false);
    pipeline.set_pending(old_frame());
    produce(&mut pipeline, 10, 10, 30_000);
    FifoContentSource::on_disarm(&mut pipeline);
    pipeline.cut_to(new_frame());
    let after = produce(&mut pipeline, 400, 50, 30_000);
    assert!(after.iter().all(|p| p.r == 0));
    assert!(after.iter().position(|p| !is_dark(p)).unwrap() >= 150);
}

/// The driver takes a cut before it handles a disarm of the same moment.
#[test]
fn a_disarm_right_after_a_cut_makes_it_wait_longer_too() {
    let mut pipeline = pipeline(holding_travel(), Duration::ZERO, false);
    pipeline.set_pending(old_frame());
    produce(&mut pipeline, 10, 10, 30_000);
    pipeline.cut_to(new_frame());
    FifoContentSource::on_disarm(&mut pipeline);
    let after = produce(&mut pipeline, 400, 50, 30_000);
    assert!(after.iter().position(|p| !is_dark(p)).unwrap() >= 150);
}

/// A slice that the device never took says nothing about where the beam is.
#[test]
fn a_cut_starts_where_the_last_accepted_slice_ended() {
    let mut pipeline = pipeline(holding_travel(), Duration::ZERO, false);
    pipeline.set_pending(old_frame());
    let accepted = *produce(&mut pipeline, 5, 5, 30_000).last().unwrap();
    pipeline.produce_fifo_chunk(10, 30_000, true);
    FifoContentSource::discard_cached(&mut pipeline);
    FifoContentSource::on_disarm(&mut pipeline);
    pipeline.cut_to(new_frame());
    let after = produce(&mut pipeline, 400, 50, 30_000);
    assert_eq!(step(&accepted, &after[0]), 0.0);
    assert!(after.iter().position(|p| !is_dark(p)).unwrap() >= 150);
}

/// The first slice was refused until a disarm dropped it, and the cut comes
/// after arming again.
#[test]
fn a_cut_after_nothing_was_accepted_waits_as_for_an_unknown_beam() {
    let mut pipeline = pipeline(joining_travel(), Duration::ZERO, false);
    pipeline.set_pending(old_frame());
    pipeline.produce_fifo_chunk(10, 30_000, true);
    FifoContentSource::discard_cached(&mut pipeline);
    FifoContentSource::on_disarm(&mut pipeline);
    pipeline.produce_fifo_chunk(10, 30_000, true);
    FifoContentSource::discard_cached(&mut pipeline);
    pipeline.cut_to(new_frame());
    let after = produce(&mut pipeline, 200, 50, 30_000);
    assert_eq!(after.iter().position(|p| !is_dark(p)), Some(150));
    assert_eq!(step(&after[0], &new_frame().points()[0]), 0.0);
}

#[test]
fn a_cut_before_anything_was_shown_waits_where_the_new_frame_starts() {
    let mut pipeline = pipeline(joining_travel(), Duration::ZERO, false);
    pipeline.cut_to(new_frame());
    let after = produce(&mut pipeline, 200, 50, 30_000);
    let start = new_frame().points()[0];
    assert!(after[..150]
        .iter()
        .all(|p| is_dark(p) && step(p, &start) == 0.0));
    assert_eq!(after[150], start);
}

#[test]
fn a_frame_after_a_first_cut_takes_its_place() {
    let mut pipeline = pipeline(joining_travel(), Duration::ZERO, false);
    pipeline.cut_to(old_frame());
    pipeline.set_pending(new_frame());
    let after = produce(&mut pipeline, 400, 50, 30_000);
    assert!(after.iter().all(|p| p.r == 0) && after.iter().any(|p| p.g > 0));
}

/// Lit points of a plan would come out behind the travel, by the color delay.
#[test]
fn a_travel_plan_cannot_light_the_way_of_a_cut() {
    let lit: TransitionFn = Box::new(|_, to, _| {
        TransitionPlan::Transition(vec![LaserPoint::new(to.x, to.y, 0, 0, FULL, FULL); 30])
    });
    let mut pipeline = pipeline(lit, Duration::from_micros(300), false);
    pipeline.set_pending(old_frame());
    produce(&mut pipeline, 10, 10, 30_000);
    pipeline.cut_to(new_frame());
    let after = produce(&mut pipeline, 50, 10, 30_000);
    assert!(after.iter().all(|p| p.b == 0));
}

/// Half a millisecond is one point at this rate.
#[test]
fn a_slow_output_still_holds_longer_than_a_filter_looks_back() {
    let mut pipeline = pipeline(joining_travel(), Duration::ZERO, true);
    pipeline.set_pending(old_frame());
    produce(&mut pipeline, 10, 10, 2_000);
    pipeline.cut_to(new_frame());
    let after = produce(&mut pipeline, 100, 10, 2_000);
    assert!(after.iter().all(|p| p.r == 0));
}

#[test]
fn a_reconnect_after_a_cut_starts_with_the_new_frame() {
    let mut pipeline = pipeline(holding_travel(), Duration::from_micros(50), false);
    pipeline.set_pending(old_frame());
    produce(&mut pipeline, 10, 10, 30_000);
    pipeline.cut_to(new_frame());
    let info = DacInfo {
        id: "test".into(),
        name: "test".into(),
        kind: DacType::Custom("test".into()),
        caps: caps(OutputModel::NetworkFifo),
    };
    FifoContentSource::on_reconnect(&mut pipeline, &info);
    let after = produce(&mut pipeline, 200, 50, 30_000);
    assert!(after.iter().all(|p| p.r == 0));
    assert!(after[..150].iter().all(is_dark) && after[150..].iter().any(|p| p.g > 0));

    pipeline.cut_to(Frame::new(Vec::new()));
    produce(&mut pipeline, 100, 50, 30_000);
    FifoContentSource::on_reconnect(&mut pipeline, &info);
    assert!(produce(&mut pipeline, 300, 50, 30_000).iter().all(is_dark));
    pipeline.set_pending(new_frame());
    let next = produce(&mut pipeline, 300, 50, 30_000);
    assert!(next.iter().any(|p| p.g > 0), "it is not stuck on nothing");

    // Disarmed, a device takes nothing, so the cut still waits behind a frame
    // that was submitted after it.
    pipeline.cut_to(old_frame());
    pipeline.set_pending(new_frame());
    FifoContentSource::on_reconnect(&mut pipeline, &info);
    let after = produce(&mut pipeline, 200, 50, 30_000);
    assert!(after.iter().all(|p| p.r == 0));
    assert!(after[..150].iter().all(is_dark) && after[150..].iter().any(|p| p.g > 0));
}

#[test]
fn a_frame_swap_cut_lets_go_of_old_colours_and_holds() {
    let mut pipeline = pipeline(holding_travel(), Duration::from_micros(300), true);
    pipeline.set_pending(old_frame());
    let last = *pipeline.produce_frame_swap(30_000, true).last().unwrap();
    pipeline.cut_to(new_frame());
    assert!(pipeline.cached_slice().unwrap().iter().all(is_dark));
    FrameContentSource::commit_written(&mut pipeline, 0, true);
    let next = pipeline.produce_frame_swap(30_000, true).to_vec();
    assert!(next.iter().all(|p| p.r == 0));
    assert!(next.iter().position(|p| !is_dark(p)).unwrap() >= 15);
    assert!(
        step(&last, &next[2]) < 2.01 * STEP,
        "it starts where it was"
    );
    FrameContentSource::commit_written(&mut pipeline, 0, true);
    let loops = pipeline.produce_frame_swap(30_000, true).to_vec();
    assert!(loops[..15].iter().any(|p| !is_dark(p)), "one cut, one hold");
}

/// A frame as large as the device takes leaves no room for the way to it.
#[test]
fn a_frame_swap_cut_to_a_full_size_frame_is_dark_for_as_long() {
    let mut pipeline = pipeline(holding_travel(), Duration::ZERO, true);
    pipeline.set_frame_capacity(Some(60));
    pipeline.set_pending(old_frame());
    pipeline.produce_frame_swap(30_000, true);
    FrameContentSource::commit_written(&mut pipeline, 0, true);
    pipeline.cut_to(Frame::new(vec![green(0.3, -0.6); 60]));
    let next = pipeline.produce_frame_swap(30_000, true).to_vec();
    assert_eq!(next.len(), 60);
    assert!(next.iter().all(|p| p.r == 0));
    assert!(next.iter().take_while(|p| is_dark(p)).count() >= 15);
}

/// The way of a cut can be longer than a hardware frame, and a filter longer
/// than what is left of it.
#[test]
fn small_hardware_frames_stay_dark_until_the_old_colours_are_gone() {
    for (late, new) in [
        (7, Frame::new(Vec::new())),
        (30, Frame::new(Vec::new())),
        (7, new_frame()),
    ] {
        let mut pipeline = SlicePipeline::new(
            PresentationEngine::new(joining_travel()),
            Duration::ZERO,
            Some(Box::new(Late::by(late))),
            IdlePolicy::Blank,
            0,
        );
        pipeline.set_frame_capacity(Some(4));
        pipeline.set_pending(old_frame());
        for _ in 0..12 {
            pipeline.produce_frame_swap(30_000, true);
            FrameContentSource::commit_written(&mut pipeline, 0, true);
        }
        pipeline.cut_to(new);
        for _ in 0..20 {
            let frame = pipeline.produce_frame_swap(30_000, true);
            assert!(frame.iter().all(|p| p.r == 0), "a filter of {late}");
            FrameContentSource::commit_written(&mut pipeline, 0, true);
        }
    }
}

#[test]
fn a_parked_chunk_is_dark_whatever_the_filter_still_holds() {
    let mut pipeline = SlicePipeline::new(
        PresentationEngine::new(joining_travel()),
        Duration::ZERO,
        Some(Box::new(Late::by(200))),
        IdlePolicy::Blank,
        0,
    );
    pipeline.set_pending(old_frame());
    produce(&mut pipeline, 300, 50, 30_000);
    pipeline.cut_to(Frame::new(Vec::new()));
    assert!(produce(&mut pipeline, 600, 50, 30_000).iter().all(is_dark));
}

/// A fingerprint of what the library made of random frames, rates, delays,
/// slice sizes and arm changes before it could cut (0.14.3). Of points that
/// have to be dark, while disarmed and right after an arm, only the path counts:
/// 0.14.3 could let light into them.
#[test]
fn output_without_a_cut_is_what_it_always_was() {
    let mut random = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move |below: u64| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random % below
    };
    let mut print = 0xcbf2_9ce4_8422_2325_u64;
    let mut count = |points: &[LaserPoint]| {
        for p in points {
            let color = u64::from(p.r) << 32 | u64::from(p.g) << 16 | u64::from(p.b);
            for word in [
                u64::from(p.x.to_bits()),
                u64::from(p.y.to_bits()),
                color ^ u64::from(p.intensity) << 48,
            ] {
                print = (print ^ word).wrapping_mul(0x0100_0000_01b3);
            }
        }
    };
    for round in 0..400 {
        let travel = match round % 3 {
            0 => holding_travel(),
            1 => joining_travel(),
            _ => super::default_transition(),
        };
        let mut pipeline = pipeline(travel, Duration::ZERO, round % 2 == 0);
        let swap = round % 4 == 0;
        let mut startup = 0;
        for _ in 0..200 {
            let pps = [7_000, 30_000, 100_000][next(3) as usize];
            match next(6) {
                0 | 1 => {
                    let len = [0, 1, 2, 60, 900][next(5) as usize];
                    let frame = (0..len).map(|_| {
                        let place = |v: u64| v as f32 / 1000.0 - 1.0;
                        let (x, y) = (place(next(2001)), place(next(2001)));
                        let mut color = || next(65_536) as u16;
                        LaserPoint::new(x, y, color(), color(), color(), color())
                    });
                    pipeline.set_pending(Frame::new(frame.collect()));
                }
                2 => pipeline.set_color_delay(Duration::from_micros(next(900))),
                3 => {
                    startup = next(40) as usize;
                    pipeline.arm_startup_blank(startup);
                }
                _ => {}
            }
            let armed = next(8) != 0;
            let made = if swap {
                pipeline.produce_frame_swap(pps, armed)
            } else {
                pipeline.produce_fifo_chunk(1 + next(1200) as usize, pps, armed)
            };
            let dark = if armed {
                startup.min(made.len())
            } else {
                made.len()
            };
            startup -= if armed { dark } else { 0 };
            let path = made[..dark].iter().map(|p| LaserPoint::blanked(p.x, p.y));
            count(&path.collect::<Vec<_>>());
            count(&made[dark..]);
            if next(10) == 0 {
                FifoContentSource::on_disarm(&mut pipeline);
            }
        }
    }
    assert_eq!(print, 14_264_513_667_055_815_574);
}

fn caps(output_model: OutputModel) -> DacCapabilities {
    DacCapabilities {
        pps_min: 1000,
        pps_max: 100_000,
        max_points_per_chunk: 4095,
        output_model,
    }
}

/// Where a session stands still until the test answers.
#[derive(Debug, PartialEq)]
enum At {
    /// A frame-swap device is asked whether it is ready.
    Ready,
    /// The slice is made and about to be written.
    Composed,
    /// The device is given these points. The answer is whether it takes them.
    Write(Vec<LaserPoint>),
}

#[derive(Clone)]
struct Stops {
    reached: mpsc::Sender<At>,
    answers: Arc<Mutex<mpsc::Receiver<bool>>>,
}

impl Stops {
    fn at(&self, place: At) -> bool {
        // The test is over once it no longer answers.
        self.reached.send(place).is_err() || self.answers.lock().unwrap().recv().unwrap_or(true)
    }
}

/// It does not forget the points that it holds back at a reset, which a filter
/// should.
struct SteppedFilter(Stops, Late);

impl OutputFilter for SteppedFilter {
    fn filter(&mut self, points: &mut [LaserPoint], context: &OutputFilterContext) {
        self.1.filter(points, context);
        self.0.at(At::Composed);
    }
}

/// Never full as far as the pacing can tell, so that every step makes a slice.
struct Device {
    caps: DacCapabilities,
    estimator: SoftwareDecayEstimator,
    stops: Stops,
}

impl Device {
    fn write(&mut self, points: &[LaserPoint]) -> DacResult<WriteOutcome> {
        Ok(if self.stops.at(At::Write(points.to_vec())) {
            WriteOutcome::Written
        } else {
            WriteOutcome::WouldBlock
        })
    }
}

impl DacBackend for Device {
    fn dac_type(&self) -> DacType {
        DacType::Custom("Cut".into())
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

impl FifoBackend for Device {
    fn try_write_points(&mut self, _pps: u32, points: &[LaserPoint]) -> DacResult<WriteOutcome> {
        self.write(points)
    }
    fn estimator(&self) -> &dyn BufferEstimator {
        &self.estimator
    }
}

impl FrameSwapBackend for Device {
    fn frame_capacity(&self) -> usize {
        4095
    }
    fn is_ready_for_frame(&mut self) -> bool {
        self.stops.at(At::Ready);
        true
    }
    fn write_frame(&mut self, _pps: u32, points: &[LaserPoint]) -> DacResult<WriteOutcome> {
        self.write(points)
    }
}

/// A real session that the test takes from one [`At`] to the next. Between two
/// of them the test runs and the session does not.
struct Stepped {
    // Dropped first, so that a session that stands still runs on and ends.
    answers: mpsc::Sender<bool>,
    reached: mpsc::Receiver<At>,
    session: FrameSession,
}

const MODELS: [OutputModel; 4] = [
    OutputModel::NetworkFifo,
    OutputModel::UdpTimed,
    OutputModel::BlockingFifo,
    OutputModel::UsbFrameSwap,
];

impl Stepped {
    /// Slices are 20 points, less than a hold and a travel.
    fn start(model: &OutputModel) -> Self {
        let (reached_tx, reached) = mpsc::channel();
        let (answers, answers_rx) = mpsc::channel();
        let stops = Stops {
            reached: reached_tx,
            answers: Arc::new(Mutex::new(answers_rx)),
        };
        let device = Device {
            caps: DacCapabilities {
                max_points_per_chunk: 20,
                ..caps(model.clone())
            },
            estimator: SoftwareDecayEstimator::new(),
            stops: stops.clone(),
        };
        let backend = if *model == OutputModel::UsbFrameSwap {
            BackendKind::frame_swap(Box::new(device)).unwrap()
        } else {
            BackendKind::fifo(Box::new(device)).unwrap()
        };
        let config = FrameSessionConfig::new(30_000)
            .with_transition_fn(holding_travel())
            .with_color_delay(Duration::from_micros(100))
            .with_output_filter(Box::new(SteppedFilter(stops, Late::by(2))));
        let session = FrameSession::start(backend, config, None).unwrap();
        session.control().arm().unwrap();
        Self {
            answers,
            reached,
            session,
        }
    }

    fn next(&self) -> At {
        let place = self.reached.recv_timeout(Duration::from_secs(10));
        place.expect("the session goes on")
    }

    fn answer(&self, takes_it: bool) {
        self.answers.send(takes_it).unwrap();
    }

    /// Goes on until `found`, and stays there.
    fn run_to(&self, found: impl Fn(&At) -> bool) -> At {
        for _ in 0..2_000 {
            let place = self.next();
            if found(&place) {
                return place;
            }
            self.answer(true);
        }
        panic!("it never gets there");
    }

    /// The points of the next writes, all taken.
    fn writes(&self, count: usize) -> Vec<LaserPoint> {
        let mut points = Vec::new();
        for _ in 0..count {
            let At::Write(written) = self.run_to(|at| matches!(at, At::Write(_))) else {
                unreachable!()
            };
            points.extend(written);
            self.answer(true);
        }
        points
    }
}

/// A line drawn to and fro for `points` points, in a red of its own.
fn to_and_fro(points: usize, y: f32, red: u16) -> Frame {
    let place = |i: usize| (i % 56).min(56 - i % 56);
    Frame::new(
        (0..points)
            .map(|i| LaserPoint::new(STEP * place(i) as f32 - 0.7, y, red, 0, 0, red))
            .collect(),
    )
}

/// Longer than the startup blanking and many slices, so that what follows the
/// first red write is red as well.
fn long_red_frame() -> Frame {
    to_and_fro(2_000, 0.5, FULL)
}

fn is_red_write(at: &At) -> bool {
    matches!(at, At::Write(points) if points.iter().any(|p| p.r > 0))
}

#[test]
fn a_cut_shows_the_new_frame_after_the_hold_on_every_kind_of_dac() {
    for model in MODELS {
        let session = Stepped::start(&model);
        session.session.send_frame(long_red_frame());
        session.run_to(is_red_write);
        session.session.cut_to(new_frame());
        session.answer(true);
        let after = session.writes(20);
        assert!(after.iter().all(|p| p.r == 0), "{model:?}");
        let lit = after.iter().position(|p| p.g > 0).expect("the new frame");
        assert!(lit >= 15, "{model:?}: lit after {lit}");
    }
}

/// The driver has looked for a new frame and found none. Whatever the session
/// does until it writes, the write is dark.
#[test]
fn a_cut_reaches_the_very_next_write_from_anywhere_before_it() {
    for model in MODELS {
        for place in [At::Ready, At::Composed] {
            if place == At::Ready && model != OutputModel::UsbFrameSwap {
                continue;
            }
            let session = Stepped::start(&model);
            session.session.send_frame(long_red_frame());
            session.run_to(is_red_write);
            session.answer(true);
            session.run_to(|at| *at == place);
            session.session.cut_to(Frame::new(Vec::new()));
            session.answer(true);
            let after = session.writes(20);
            assert!(after.iter().all(is_dark), "{model:?} at {place:?}");
        }
    }
}

#[test]
fn a_slice_that_was_refused_goes_out_dark_after_a_cut() {
    for model in MODELS {
        let session = Stepped::start(&model);
        session.session.send_frame(long_red_frame());
        session.run_to(is_red_write);
        session.answer(false);
        session.run_to(is_red_write);
        session.session.cut_to(new_frame());
        session.answer(false);
        let after = session.writes(20);
        assert!(after.iter().all(|p| p.r == 0), "{model:?}");
        assert!(after.iter().any(|p| p.g > 0), "{model:?}");
    }
}

/// `arm()` on an armed session wakes the scheduler and changes nothing. The
/// refused slice holds the start of the way to the new frame.
#[test]
fn an_arm_while_armed_does_not_lose_a_refused_slice() {
    for model in MODELS {
        let session = Stepped::start(&model);
        session.session.send_frame(long_red_frame());
        session.run_to(is_red_write);
        session.session.cut_to(new_frame());
        session.answer(true);
        let refused = session.run_to(|at| matches!(at, At::Write(_)));
        session.session.control().arm().unwrap();
        session.answer(false);
        let next = session.run_to(|at| matches!(at, At::Write(_)));
        assert_eq!(next, refused, "{model:?}");
    }
}

#[test]
fn a_frame_sent_right_after_a_cut_still_cuts() {
    for model in MODELS {
        let session = Stepped::start(&model);
        session.session.send_frame(long_red_frame());
        session.run_to(is_red_write);
        session.session.cut_to(Frame::new(vec![red(0.5, 0.5)]));
        session.session.send_frame(new_frame());
        session.answer(true);
        let after = session.writes(20);
        assert!(after.iter().all(|p| p.r == 0), "{model:?}");
        assert!(after.iter().any(|p| p.g > 0), "{model:?}");
    }
}

/// Points as they were written, each time with their rate.
type Writes = Arc<Mutex<Vec<(u32, Vec<LaserPoint>)>>>;

/// A DAC that refuses the first write, during which the application uses the
/// control handle. The test takes the place of the driver.
struct RefusedOnce {
    backend: BackendKind,
    adapter: Box<dyn OutputModelAdapter>,
    pipeline: SlicePipeline,
    control: SessionControl,
    control_rx: mpsc::Receiver<ControlMsg>,
    /// The refused write, then the taken ones.
    writes: Writes,
    forgot: Arc<AtomicUsize>,
}

type Answer = Box<dyn FnMut(u32, &[LaserPoint]) -> WriteOutcome + Send>;

/// Answers every write as the test says.
struct Scripted {
    caps: DacCapabilities,
    estimator: SoftwareDecayEstimator,
    answer: Answer,
    shutter: Box<dyn FnMut(bool) -> DacResult<()> + Send>,
    /// How often it was told to forget the last color.
    forgot: Arc<AtomicUsize>,
}

impl Scripted {
    fn backend(
        caps: DacCapabilities,
        answer: impl FnMut(u32, &[LaserPoint]) -> WriteOutcome + Send + 'static,
    ) -> BackendKind {
        Self::new(caps, answer).into_backend()
    }

    fn new(
        caps: DacCapabilities,
        answer: impl FnMut(u32, &[LaserPoint]) -> WriteOutcome + Send + 'static,
    ) -> Self {
        Self {
            caps,
            estimator: SoftwareDecayEstimator::new(),
            answer: Box::new(answer),
            shutter: Box::new(|_| Ok(())),
            forgot: Arc::default(),
        }
    }

    fn into_backend(self) -> BackendKind {
        if self.caps.output_model == OutputModel::UsbFrameSwap {
            BackendKind::frame_swap(Box::new(self)).unwrap()
        } else {
            BackendKind::fifo(Box::new(self)).unwrap()
        }
    }
}

impl DacBackend for Scripted {
    fn dac_type(&self) -> DacType {
        DacType::Custom("Scripted".into())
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
    fn set_shutter(&mut self, open: bool) -> DacResult<()> {
        (self.shutter)(open)
    }
}

impl FifoBackend for Scripted {
    fn try_write_points(&mut self, pps: u32, points: &[LaserPoint]) -> DacResult<WriteOutcome> {
        Ok((self.answer)(pps, points))
    }
    fn estimator(&self) -> &dyn BufferEstimator {
        &self.estimator
    }
    fn forget_color(&mut self) {
        self.forgot.fetch_add(1, Ordering::SeqCst);
    }
}

impl FrameSwapBackend for Scripted {
    fn frame_capacity(&self) -> usize {
        4095
    }
    fn is_ready_for_frame(&mut self) -> bool {
        true
    }
    fn write_frame(&mut self, pps: u32, points: &[LaserPoint]) -> DacResult<WriteOutcome> {
        Ok((self.answer)(pps, points))
    }
}

impl RefusedOnce {
    fn new(model: OutputModel, is_armed: bool, meanwhile: fn(&SessionControl)) -> Self {
        let (control_tx, control_rx) = mpsc::channel();
        let control = SessionControl::new(control_tx, Duration::ZERO, 30_000);
        if is_armed {
            control.arm().unwrap();
        }
        control.mark_handled(control.desired_state());
        while control_rx.try_recv().is_ok() {}
        let writes = Writes::default();
        let (handle, log) = (control.clone(), Arc::clone(&writes));
        let mut meanwhile = Some(meanwhile);
        let device = Scripted::new(caps(model), move |pps, points| {
            log.lock().unwrap().push((pps, points.to_vec()));
            match meanwhile.take() {
                Some(meanwhile) => {
                    meanwhile(&handle);
                    WriteOutcome::WouldBlock
                }
                None => WriteOutcome::Written,
            }
        });
        let forgot = Arc::clone(&device.forgot);
        let backend = device.into_backend();
        // The delay and the filter both hold light back from slice to slice.
        let mut pipeline = pipeline(holding_travel(), Duration::from_micros(300), true);
        pipeline.set_pending(long_red_frame());
        Self {
            adapter: for_backend(&backend, backend.is_frame_swap()).unwrap(),
            backend,
            pipeline,
            control,
            control_rx,
            writes,
            forgot,
        }
    }

    /// One step with the rate and the arming the driver has just read.
    fn step(&mut self, pps: u32, is_armed: bool) {
        self.step_on(pps, is_armed, &SystemClock);
    }

    fn step_on(&mut self, pps: u32, is_armed: bool, clock: &dyn Clock) {
        self.control.set_pps(pps).unwrap();
        let source = if self.backend.is_frame_swap() {
            ContentSourceKind::Frame(&mut self.pipeline)
        } else {
            ContentSourceKind::Fifo(&mut self.pipeline)
        };
        let mut context = LoopCtx {
            backend: &mut self.backend,
            source,
            control: &self.control,
            control_rx: &self.control_rx,
            metrics: &FrameSessionMetrics::new(true),
            shutter_open: &mut ShutterState::Open,
            error_sink: &mut |_| {},
            target_buffer: Duration::from_millis(20),
            pps,
            is_armed,
            clock,
        };
        self.adapter.step(&mut context);
    }
}

/// Only a network DAC waits for a write to be taken, and an `arm()` ends that
/// wait. The other outputs try again at the next step.
fn refuse(model: &OutputModel) -> fn(&SessionControl) {
    match model {
        OutputModel::NetworkFifo => |control| control.arm().unwrap(),
        _ => |_| {},
    }
}

/// A disarm, and one with an arm right after it: the session is armed all the
/// time as far as anybody can see who only looks at that.
const DISARMS: [fn(&SessionControl); 2] = [
    |control| control.disarm().unwrap(),
    |control| {
        control.disarm().unwrap();
        control.arm().unwrap();
    },
];

/// The driver has just carried out what was asked. What is asked after that is
/// only seen right before the write.
#[test]
fn a_refused_slice_does_not_go_out_lit_after_a_disarm() {
    for model in MODELS {
        for disarm in DISARMS {
            let mut dac = RefusedOnce::new(model.clone(), true, refuse(&model));
            dac.step(30_000, true);
            disarm(&dac.control);
            // The disarm ends the wait for a timed packet, unless it is late.
            std::thread::sleep(Duration::from_millis(20));
            dac.step(30_000, true);
            assert_second_write_is_dark(&dac.writes, &format!("{model:?}"));
            // A frame-swap device plays what it is given and nothing between.
            let forgot = usize::from(model != OutputModel::UsbFrameSwap);
            assert_eq!(dac.forgot.load(Ordering::SeqCst), forgot, "{model:?}");
        }
    }
}

/// The second write is the first one again, without its light.
fn assert_second_write_is_dark(writes: &Writes, what: &str) {
    let writes = writes.lock().unwrap();
    assert!(writes[0].1.iter().any(|p| p.r > 0), "{what}");
    let dark = writes[0].1.iter().map(|p| LaserPoint::blanked(p.x, p.y));
    assert_eq!(writes.len(), 2, "{what}");
    assert!(writes[1].1.iter().copied().eq(dark), "{what}: it is lit");
}

/// Uses the control handle during the first sleep.
struct WhileAsleep(SessionControl, Mutex<Option<fn(&SessionControl)>>);

impl Clock for WhileAsleep {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn sleep(&self, _: Duration) {
        if let Some(act) = self.1.lock().unwrap().take() {
            act(&self.0);
        }
    }
}

/// A network DAC is asked again after a short sleep within the same step.
#[test]
fn a_disarm_while_a_network_dac_is_not_asked_reaches_the_next_try() {
    for disarm in DISARMS {
        let mut dac = RefusedOnce::new(OutputModel::NetworkFifo, true, |_| {});
        let clock = WhileAsleep(dac.control.clone(), Mutex::new(Some(disarm)));
        dac.step_on(30_000, true, &clock);
        assert_second_write_is_dark(&dac.writes, "network");
    }
}

/// The same for an application that makes the points itself.
#[test]
fn a_refused_chunk_of_a_stream_does_not_go_out_lit_after_a_disarm() {
    for model in &MODELS[..3] {
        for disarm in DISARMS {
            let (control_tx, control_rx) = mpsc::channel();
            let control = SessionControl::new(control_tx, Duration::ZERO, 30_000);
            control.arm().unwrap();
            control.mark_handled(control.desired_state());
            while control_rx.try_recv().is_ok() {}
            let writes = Writes::default();
            let (handle, log) = (control.clone(), Arc::clone(&writes));
            let mut backend = Scripted::backend(caps(model.clone()), move |pps, points| {
                let mut log = log.lock().unwrap();
                log.push((pps, points.to_vec()));
                if log.len() > 1 {
                    return WriteOutcome::Written;
                }
                disarm(&handle);
                WriteOutcome::WouldBlock
            });
            let mut adapter = for_backend(&backend, false).unwrap();
            let mut stream = red_stream(&control);
            for _ in 0..2 {
                adapter.step(&mut LoopCtx {
                    backend: &mut backend,
                    source: ContentSourceKind::Fifo(&mut stream),
                    control: &control,
                    control_rx: &control_rx,
                    metrics: &FrameSessionMetrics::new(true),
                    shutter_open: &mut ShutterState::Open,
                    error_sink: &mut |_| {},
                    target_buffer: Duration::from_millis(20),
                    pps: 30_000,
                    is_armed: true,
                    clock: &SystemClock,
                });
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_second_write_is_dark(&writes, &format!("{model:?}"));
        }
    }
}

fn red_stream(control: &SessionControl) -> ChunkProducer {
    ChunkProducer::new(
        |_, points| {
            points.fill(red(0.5, 0.5));
            ChunkResult::Filled(points.len())
        },
        control.clone(),
        IdlePolicy::Blank,
        Duration::ZERO,
        0,
        Arc::default(),
    )
}

/// A chunk that was made and never written leaves its last colours in the delay
/// line. They must not come out at the place where the mirrors are parked.
#[test]
fn a_parked_chunk_of_a_stream_is_dark_whatever_the_delay_still_holds() {
    let (control_tx, _control_rx) = mpsc::channel();
    let control = SessionControl::new(control_tx, Duration::from_micros(300), 30_000);
    let mut stream = red_stream(&control);
    let refused = stream.produce_chunk(100, 30_000, true);
    assert_eq!(refused.iter().filter(|p| p.r > 0).count(), 91);
    stream.discard_cached();
    let parked = stream.produce_chunk(100, 30_000, false);
    assert!(parked
        .iter()
        .all(|p| is_dark(p) && (p.x, p.y) == (0.0, 0.0)));
}

/// What an application gave before a disarm is not what it wants after the arm.
#[test]
fn a_stream_does_not_repeat_points_from_before_a_disarm() {
    let (control_tx, _control_rx) = mpsc::channel();
    let control = SessionControl::new(control_tx, Duration::ZERO, 30_000);
    let mut is_first = true;
    let mut stream = ChunkProducer::new(
        move |_, points| {
            points.fill(red(0.5, 0.5));
            match std::mem::take(&mut is_first) {
                true => ChunkResult::Filled(points.len()),
                false => ChunkResult::Starved,
            }
        },
        control,
        IdlePolicy::RepeatLast,
        Duration::ZERO,
        0,
        Arc::default(),
    );
    for _ in 0..2 {
        assert!(!stream.produce_chunk(20, 30_000, true).iter().any(is_dark));
        stream.commit_written(20, true);
    }
    stream.on_disarm();
    assert!(stream.produce_chunk(20, 30_000, true).iter().all(is_dark));
}

/// The ring of this output takes nothing while the output is off, so a write
/// would wait there until it is given up. The application changes its mind once
/// more while the driver closes or opens the output.
#[test]
fn a_blocking_output_is_only_written_to_while_it_is_on() {
    for (at_open, act, first_open_fails) in [
        (false, DISARMS[0], false),
        (false, DISARMS[1], false),
        (true, DISARMS[0], false),
        (true, DISARMS[1], false),
        (true, DISARMS[0], true),
    ] {
        let control: Arc<OnceLock<SessionControl>> = Arc::default();
        let is_on = Arc::new(AtomicBool::new(false));
        let (on, off) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        // A write, in which it disarms and arms; then the command; then done.
        let acts = Arc::new(AtomicUsize::new(0));

        let (handle, open, asked) = (control.clone(), is_on.clone(), acts.clone());
        let (while_on, while_off) = (on.clone(), off.clone());
        let mut device = Scripted::new(caps(OutputModel::BlockingFifo), move |_, _| {
            let count = match open.load(Ordering::SeqCst) {
                true => &while_on,
                false => &while_off,
            };
            count.fetch_add(1, Ordering::SeqCst);
            if asked.load(Ordering::SeqCst) == 0 {
                asked.store(1, Ordering::SeqCst);
                DISARMS[1](handle.get().unwrap());
            }
            WriteOutcome::Written
        });
        let (handle, open, asked) = (control.clone(), is_on.clone(), acts.clone());
        let mut fails = first_open_fails;
        device.shutter = Box::new(move |opens| {
            if opens && std::mem::take(&mut fails) {
                return Err(crate::error::Error::invalid_config("it stays off"));
            }
            open.fetch_and(opens, Ordering::SeqCst);
            if opens == at_open && asked.load(Ordering::SeqCst) == 1 {
                asked.store(2, Ordering::SeqCst);
                act(handle.get().unwrap());
            }
            open.store(opens, Ordering::SeqCst);
            Ok(())
        });

        let config = FrameSessionConfig::new(30_000);
        let session = FrameSession::start(device.into_backend(), config, None).unwrap();
        assert!(control.set(session.control()).is_ok());
        session.send_frame(new_frame());
        session.control().arm().unwrap();
        wait_for(|| acts.load(Ordering::SeqCst) == 2);
        session.control().arm().unwrap();
        let before = on.load(Ordering::SeqCst);
        wait_for(|| on.load(Ordering::SeqCst) > before);
        let off = off.load(Ordering::SeqCst);
        assert_eq!(
            off, 0,
            "during open: {at_open}, first fails: {first_open_fails}"
        );
    }
}

/// An output of which `opens` says for the first, second and every later command
/// to open it whether that succeeds. With the count of those commands, and of the
/// writes while it is on and off.
fn unwilling_output(
    model: OutputModel,
    opens: impl Fn(usize) -> bool + Send + 'static,
) -> (Scripted, [Arc<AtomicUsize>; 3]) {
    let is_on = Arc::new(AtomicBool::new(false));
    let counts: [Arc<AtomicUsize>; 3] = Default::default();
    let [commands, on, off] = counts.clone();
    let open = Arc::clone(&is_on);
    let mut device = Scripted::new(caps(model), move |_, _| {
        let count = if open.load(Ordering::SeqCst) {
            &on
        } else {
            &off
        };
        count.fetch_add(1, Ordering::SeqCst);
        WriteOutcome::Written
    });
    device.shutter = Box::new(move |wanted| {
        let succeeds = !wanted || opens(commands.fetch_add(1, Ordering::SeqCst) + 1);
        is_on.store(wanted && succeeds, Ordering::SeqCst);
        if succeeds {
            Ok(())
        } else {
            Err(crate::error::Error::invalid_config("it stays off"))
        }
    });
    (device, counts)
}

fn wait_for(done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(10), "it goes on");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Nothing is written to it, so no write can find out that it is stuck.
#[test]
fn a_blocking_output_that_will_not_open_is_connected_anew() {
    let (device, [commands, on, off]) = unwilling_output(OutputModel::BlockingFifo, |_| false);
    let info = DacInfo {
        id: "reconnectblockingfifo:10.0.0.99".into(),
        name: "Unwilling".into(),
        kind: device.dac_type(),
        caps: device.caps.clone(),
    };
    let (writes, resets) = (Arc::new(Mutex::new(Vec::new())), Arc::default());
    let new_writes = Arc::clone(&writes);
    let dac =
        crate::stream::Dac::new(info, device.into_backend()).with_discovery_factory(move || {
            let none = crate::device::EnabledDacTypes::none();
            let mut discovery = crate::discovery::DacDiscovery::new(none);
            discovery.register(Box::new(super::ReconnectBlockingFifoDiscoverer {
                writes: Arc::clone(&new_writes),
                resets: Arc::clone(&resets),
            }));
            discovery
        });
    let causes = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&causes);
    let reconnect = crate::config::ReconnectConfig::new()
        .backoff(Duration::from_millis(20))
        .on_disconnect(move |cause| log.lock().unwrap().push(cause.to_string()));
    let config = FrameSessionConfig::new(30_000).with_reconnect(reconnect);
    let (session, _) = dac.start_frame_session(config).unwrap();
    session.send_frame(new_frame());
    session.control().arm().unwrap();

    let is_lit = |points: &Vec<LaserPoint>| points.iter().any(|p| p.g > 0);
    wait_for(|| writes.lock().unwrap().iter().any(is_lit));
    assert_eq!(commands.load(Ordering::SeqCst), 3);
    assert_eq!(on.load(Ordering::SeqCst) + off.load(Ordering::SeqCst), 0);
    let causes = causes.lock().unwrap();
    assert!(
        causes.len() == 1 && causes[0].contains("it stays off"),
        "{causes:?}"
    );
}

/// Twice in a row is not enough, however often it happens.
#[test]
fn a_blocking_output_that_opens_late_is_kept() {
    let every_third = |count| count % 3 == 0;
    let (device, [commands, on, off]) = unwilling_output(OutputModel::BlockingFifo, every_third);
    let config = FrameSessionConfig::new(30_000);
    let session = FrameSession::start(device.into_backend(), config, None).unwrap();
    session.send_frame(new_frame());
    for round in 1..=3 {
        session.control().arm().unwrap();
        wait_for(|| commands.load(Ordering::SeqCst) == 3 * round);
        let before = on.load(Ordering::SeqCst);
        wait_for(|| on.load(Ordering::SeqCst) > before);
        session.control().disarm().unwrap();
    }
    assert_eq!(off.load(Ordering::SeqCst), 0);
}

/// The others are written to in any case, as they always were.
#[test]
fn only_a_blocking_output_is_given_up_when_it_does_not_open() {
    for model in MODELS {
        if model == OutputModel::BlockingFifo {
            continue;
        }
        let (device, [commands, _, off]) = unwilling_output(model, |_| false);
        let config = FrameSessionConfig::new(30_000);
        let session = FrameSession::start(device.into_backend(), config, None).unwrap();
        session.send_frame(new_frame());
        session.control().arm().unwrap();
        wait_for(|| commands.load(Ordering::SeqCst) > 5);
        let before = off.load(Ordering::SeqCst);
        wait_for(|| off.load(Ordering::SeqCst) > before);
    }
}

/// Every place where a session can be between the moment it read the armed
/// state and the write.
#[test]
fn a_disarm_reaches_the_very_next_write_from_anywhere_before_it() {
    std::thread::scope(|scope| {
        for model in MODELS {
            for disarm in DISARMS {
                for place in [At::Composed, At::Ready] {
                    for refused in [false, true] {
                        let model = model.clone();
                        let place = match &place {
                            At::Composed => At::Composed,
                            _ => At::Ready,
                        };
                        // Only a frame-swap device is asked whether it is
                        // ready, and a refused slice is not made again.
                        let is_swap = model == OutputModel::UsbFrameSwap;
                        if (place == At::Ready && !is_swap) || (place == At::Composed && refused) {
                            continue;
                        }
                        scope.spawn(move || disarmed_at(&model, disarm, &place, refused));
                    }
                }
            }
        }
    });
}

fn disarmed_at(model: &OutputModel, disarm: fn(&SessionControl), place: &At, refused: bool) {
    let what = format!("{model:?} at {place:?}, refused before: {refused}");
    let session = Stepped::start(model);
    let control = session.session.control();
    session.session.send_frame(long_red_frame());
    session.run_to(is_red_write);
    session.answer(!refused);
    session.run_to(|at| at == place);
    disarm(&control);
    session.answer(true);
    if control.is_armed() {
        let after = session.writes(20);
        let lit = after.iter().position(|p| !is_dark(p)).expect(&what);
        assert!(lit >= 30, "{what}: lit after {lit} points");
    } else if *model == OutputModel::BlockingFifo {
        // Its device takes nothing while its output is off.
        while let Ok(at) = session.reached.recv_timeout(Duration::from_millis(100)) {
            assert!(!is_red_write(&at), "{what}");
            session.answer(true);
        }
    } else {
        assert!(session.writes(20).iter().all(is_dark), "{what}");
    }
}

/// Disarms and arms at random moments, with refused writes. The light only
/// comes back after the startup blanking, a millisecond.
#[test]
fn no_order_of_disarms_and_refusals_lets_old_light_out() {
    std::thread::scope(|scope| {
        for model in MODELS {
            for seed in 1..=4 {
                let model = model.clone();
                scope.spawn(move || random_disarms(&model, seed));
            }
        }
    });
}

fn random_disarms(model: &OutputModel, seed: u64) {
    let what = format!("{model:?}, seed {seed}");
    let mut dice = Dice::new(seed);
    let session = Stepped::start(model);
    let control = session.session.control();
    session.session.send_frame(long_red_frame());
    // Dark points that were taken since the last arm, until there is light.
    let mut dark = Some(0);
    let (mut lit_writes, mut edges) = (0, 0);
    for _ in 0..900 {
        let waits = *model == OutputModel::BlockingFifo && !control.is_armed();
        let patience = Duration::from_millis(if waits { 20 } else { 10_000 });
        let at = match session.reached.recv_timeout(patience) {
            Ok(at) => at,
            Err(_) => {
                assert!(waits, "{what}: the session goes on");
                control.arm().unwrap();
                dark = Some(0);
                continue;
            }
        };
        let taken = dice.roll(3) != 0;
        if let At::Write(points) = &at {
            let lit = points.iter().position(|p| !is_dark(p));
            if let Some(lit) = lit {
                assert!(control.is_armed(), "{what}: lit while disarmed");
                if let Some(dark) = dark {
                    assert!(dark + lit >= 30, "{what}: lit after {}", dark + lit);
                }
                lit_writes += 1;
            }
            if taken {
                dark = match lit {
                    Some(_) => None,
                    None => dark.map(|dark| dark + points.len()),
                };
            }
        }
        let act = dice.roll(24);
        if act < 3 {
            edges += 1;
            DISARMS[act as usize % 2](&control);
            dark = Some(0);
        } else if act < 8 && !control.is_armed() {
            control.arm().unwrap();
            dark = Some(0);
        }
        session.answer(taken);
    }
    assert!(
        lit_writes > 50 && edges > 50,
        "{what}: {lit_writes} {edges}"
    );
}

/// A slice that is out of date is not held back but written dark, so the
/// mirrors keep getting points.
#[test]
fn an_application_that_disarms_and_arms_all_the_time_gets_dark_points() {
    for model in MODELS {
        let session = Stepped::start(&model);
        let control = session.session.control();
        session.session.send_frame(long_red_frame());
        session.run_to(is_red_write);
        let mut writes = 0;
        while writes < 20 {
            DISARMS[1](&control);
            session.answer(true);
            if let At::Write(points) = session.next() {
                assert!(points.iter().all(is_dark), "{model:?}");
                writes += 1;
            }
        }
    }
}

/// The same from a thread that never pauses. A blocking output is left alone
/// while it is off, and may be off all the time then.
#[test]
fn a_storm_of_disarms_and_arms_does_not_stop_the_writes() {
    for model in MODELS {
        if model == OutputModel::BlockingFifo {
            continue;
        }
        let writes = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&writes);
        let backend = Scripted::backend(caps(model.clone()), move |_, _| {
            count.fetch_add(1, Ordering::SeqCst);
            WriteOutcome::Written
        });
        let session = FrameSession::start(backend, FrameSessionConfig::new(30_000), None).unwrap();
        let control = session.control();
        session.send_frame(new_frame());
        let started = Instant::now();
        while writes.load(Ordering::SeqCst) < 20 {
            assert!(started.elapsed() < Duration::from_secs(10), "{model:?}");
            DISARMS[1](&control);
        }
    }
}

/// What keeps the light of an outdated slice in is in `write_cached`. An output
/// that writes by itself would go without.
#[test]
fn every_output_writes_through_the_last_look() {
    let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/src/presentation/output_model");
    let mut outputs = 0;
    for file in std::fs::read_dir(folder).unwrap() {
        let path = file.unwrap().path();
        if path.ends_with("mod.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let code = text.split("#[cfg(test)]").next().unwrap();
        for write in [".try_write(", ".write_frame_after_ready("] {
            assert!(!code.contains(write), "{path:?} has {write}");
        }
        outputs += usize::from(code.contains("write_cached("));
    }
    assert_eq!(outputs, MODELS.len());
}

/// Dark points are a time: at a higher rate it gets too short. Lit ones stay on
/// for too long at a lower one.
#[test]
fn a_refused_slice_keeps_the_rate_it_was_made_for() {
    for model in MODELS {
        for new_rate in [5_000, 100_000] {
            let mut dac = RefusedOnce::new(model.clone(), true, refuse(&model));
            dac.step(30_000, true);
            dac.step(new_rate, true);
            dac.step(new_rate, true);
            let writes = dac.writes.lock().unwrap();
            assert_eq!(writes[0].0, 30_000);
            assert!(writes[1] == writes[0], "{model:?} at {}", writes[1].0);
            assert_eq!(writes[2].0, new_rate, "{model:?}: the next one");
        }
    }
}

/// The driver resets the color delay on a disarm. A slice can be made before
/// that, and a filter need not reset at all.
#[test]
fn a_slice_for_a_disarmed_session_is_dark_after_the_delay_and_the_filter() {
    for swap in [false, true] {
        let mut pipeline = SlicePipeline::new(
            PresentationEngine::new(holding_travel()),
            Duration::from_micros(300),
            Some(Box::new(Late::by(25))),
            IdlePolicy::Blank,
            0,
        );
        pipeline.set_pending(long_red_frame());
        let mut make = |is_armed| {
            let made = if swap {
                pipeline.produce_frame_swap(30_000, is_armed).to_vec()
            } else {
                pipeline.produce_fifo_chunk(100, 30_000, is_armed).to_vec()
            };
            FifoContentSource::commit_written(&mut pipeline, 0, is_armed);
            made
        };
        assert!(make(true).iter().any(|p| p.r > 0));
        assert!(make(false).iter().all(is_dark), "frame swap: {swap}");
        assert!(make(false).iter().all(is_dark), "frame swap: {swap}");
    }
}

/// The filter still holds the last two points of the old picture, and lets them
/// out at the start of what comes after the arm.
#[test]
fn the_startup_blanking_is_dark_after_the_filter_too() {
    for (swap, slice) in [(false, 20), (false, 100), (true, 0)] {
        let mut pipeline = pipeline(holding_travel(), Duration::ZERO, true);
        pipeline.set_pending(long_red_frame());
        let mut make = |startup: Option<usize>| {
            if let Some(points) = startup {
                FifoContentSource::on_disarm(&mut pipeline);
                pipeline.arm_startup_blank(points);
            }
            let made = if swap {
                pipeline.produce_frame_swap(30_000, true).to_vec()
            } else {
                pipeline.produce_fifo_chunk(slice, 30_000, true).to_vec()
            };
            FifoContentSource::commit_written(&mut pipeline, 0, true);
            made
        };
        make(None);
        assert!(make(None).last().unwrap().r > 0);
        let mut after = make(Some(30));
        after.extend(make(None));
        let lit = after.iter().position(|p| !is_dark(p));
        // Two later than the blanking ends, because of the filter.
        assert_eq!(lit, Some(32), "frame swap: {swap}, slices of {slice}");
    }
}

/// Nothing depends on a slice that was made while disarmed.
#[test]
fn a_repeated_disarm_makes_a_new_slice_as_it_always_did() {
    let mut dac = RefusedOnce::new(OutputModel::NetworkFifo, false, |control| {
        control.disarm().unwrap()
    });
    dac.step(30_000, false);
    dac.step(1_000, false);
    let writes = dac.writes.lock().unwrap();
    assert_eq!((writes[0].0, writes[1].0), (30_000, 1_000));
}

/// Cuts, frames and repeated arms at random moments, with refused writes.
/// Every frame has a colour of its own, so old light is recognised.
#[test]
fn no_order_of_cuts_and_refusals_lets_old_light_out_or_loses_the_way() {
    std::thread::scope(|scope| {
        for model in MODELS {
            for seed in 1..=4 {
                let model = model.clone();
                scope.spawn(move || random_session(&model, seed));
            }
        }
    });
}

fn random_session(model: &OutputModel, seed: u64) {
    let what = format!("{model:?}, seed {seed}");
    let mut state = 0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed);
    let mut random = move |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % below
    };
    let line = |id: u16, random: &mut dyn FnMut(u64) -> u64| {
        let length = [1, 3, 30, 120][random(4) as usize];
        let y = random(1_800) as f32 / 1_000.0 - 0.9;
        to_and_fro(length, y, id)
    };
    let session = Stepped::start(model);
    session.session.send_frame(line(1, &mut random));
    session.run_to(is_red_write);
    // The filter jumps to its first point, so the path counts from here.
    session.answer(true);
    let mut at = session.next();

    let mut newest = 1;
    // Set by a cut: no older frame may show, and the way to the first light.
    let mut oldest_allowed = 1;
    let mut dark_way: Option<usize> = None;
    let mut last: Option<LaserPoint> = None;
    let mut cuts = 0;
    for _ in 0..900 {
        // Before the answer, so that what comes next has to reckon with it.
        let mut cut = false;
        for _ in 0..1 + random(2) {
            match random(7) {
                0 => {
                    newest += 1;
                    let frame = line(newest, &mut random);
                    let empty = random(4) == 0;
                    session
                        .session
                        .cut_to(if empty { Frame::new(Vec::new()) } else { frame });
                    cut = true;
                }
                1 => {
                    newest += 1;
                    session.session.send_frame(line(newest, &mut random));
                }
                2 => session.session.control().arm().unwrap(),
                _ => {}
            }
            if cut {
                oldest_allowed = newest;
            }
        }
        let taken = random(3) != 0;
        if let (At::Write(points), true) = (&at, taken) {
            for point in points {
                if let Some(last) = last {
                    let wide = step(&last, point);
                    assert!(wide < 1.01 * STEP, "{what}: a jump of {wide}");
                }
                last = Some(*point);
                if is_dark(point) {
                    dark_way = dark_way.map(|dark| dark + 1);
                } else if let Some(dark) = dark_way.take() {
                    assert!(dark >= 15, "{what}: lit after {dark} points");
                }
            }
        }
        if cut {
            cuts += 1;
            dark_way = Some(0);
        }
        session.answer(taken);
        at = session.next();
        if let At::Write(points) = &at {
            let old = points.iter().find(|p| p.r > 0 && p.r < oldest_allowed);
            assert!(
                old.is_none(),
                "{what}: {old:?} after a cut to {oldest_allowed}"
            );
        }
    }
    assert!(cuts > 50, "{what}: only {cuts} cuts");
}

/// The wait for the time to send a packet ends for a cut. The slice made after
/// it would only draw the old frame on, in the dark.
#[test]
fn a_cut_ends_the_wait_for_a_timed_packet() {
    let (reached, _places) = mpsc::channel();
    let device = Device {
        caps: caps(OutputModel::UdpTimed),
        estimator: SoftwareDecayEstimator::new(),
        stops: Stops {
            reached,
            answers: Arc::new(Mutex::new(mpsc::channel().1)),
        },
    };
    let mut pipeline = pipeline(holding_travel(), Duration::ZERO, false);
    let (control_tx, control_rx) = mpsc::channel();
    let control = SessionControl::new(control_tx, Duration::ZERO, 30_000);
    control.request_cut();
    let mut context = LoopCtx {
        backend: &mut BackendKind::fifo(Box::new(device)).unwrap(),
        source: ContentSourceKind::Fifo(&mut pipeline),
        control: &control,
        control_rx: &control_rx,
        metrics: &FrameSessionMetrics::new(true),
        shutter_open: &mut ShutterState::Open,
        error_sink: &mut |_| {},
        target_buffer: Duration::ZERO,
        pps: 30_000,
        is_armed: true,
        clock: &SystemClock,
    };
    let far_away = Instant::now() + Duration::from_secs(5);
    let ended = context.sleep_until_precise(far_away, PreciseWait::POLLING);
    assert!(matches!(ended, Err(StepOutcome::StateChanged)));
}

/// A request that outlives its frame would darken the first slice of the new
/// one, which on some devices is a tenth of a second.
#[test]
fn a_cut_request_never_outlives_the_frame_it_came_with() {
    let slot = driver::PendingFrame::default();
    let control = SessionControl::new(std::sync::mpsc::channel().0, Duration::ZERO, 30_000);
    let rounds = 50_000;
    let (taken, waiting) = (AtomicUsize::new(0), AtomicUsize::new(0));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for round in 1..=rounds {
                while waiting.load(Ordering::SeqCst) < round {
                    std::hint::spin_loop();
                }
                while driver::take_submitted(&slot, &control).is_none() {
                    std::hint::spin_loop();
                }
                taken.store(round, Ordering::SeqCst);
            }
        });
        let frame = new_frame();
        let mut outlived = 0;
        for round in 1..=rounds {
            waiting.store(round, Ordering::SeqCst);
            driver::submit_frame(&slot, &control, frame.clone(), true);
            while taken.load(Ordering::SeqCst) < round {
                std::hint::spin_loop();
            }
            outlived += usize::from(control.is_cut_requested());
        }
        assert_eq!(outlived, 0, "of {rounds} requests");
    });
}

/// A fingerprint of what every output wrote in 0.14.3, with writes refused at
/// random, while the application changed nothing but its points and armed and
/// disarmed as the driver sees it. A filter could let light into a slice for a
/// disarmed session then, so with one only the path of such a slice counts.
#[test]
fn outputs_that_are_left_alone_write_what_they_always_did() {
    let mut print = 0xcbf2_9ce4_8422_2325_u64;
    for (index, model) in MODELS.into_iter().enumerate() {
        for (is_stream, has_filter) in [(false, true), (false, false), (true, false)] {
            if is_stream && model == OutputModel::UsbFrameSwap {
                continue;
            }
            for word in written_when_left_alone(&model, index as u64, is_stream, has_filter) {
                print = (print ^ word).wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    assert_eq!(print, 5_050_142_571_717_849_605);
}

fn written_when_left_alone(
    model: &OutputModel,
    seed: u64,
    is_stream: bool,
    has_filter: bool,
) -> Vec<u64> {
    let writes = Writes::default();
    let log = Arc::clone(&writes);
    let mut refusals = Dice::new(1 + seed);
    let caps = DacCapabilities {
        max_points_per_chunk: 100,
        ..caps(model.clone())
    };
    let mut backend = Scripted::backend(caps, move |pps, points| {
        log.lock().unwrap().push((pps, points.to_vec()));
        match refusals.roll(3) {
            0 => WriteOutcome::WouldBlock,
            _ => WriteOutcome::Written,
        }
    });
    let is_frame = backend.is_frame_swap();
    let mut adapter = for_backend(&backend, is_frame).unwrap();
    let delay = Duration::from_micros(50);
    let (control_tx, control_rx) = mpsc::channel();
    let control = SessionControl::new(control_tx, delay, 100_000);
    let mut pipeline = pipeline(holding_travel(), delay, has_filter);
    let mut colors = Dice::new(17 + seed);
    // Without one, 0.14.3 repeated points from before the last disarm.
    let gives_a_chunk = Arc::new(AtomicBool::new(true));
    let must_give = Arc::clone(&gives_a_chunk);
    let mut stream = ChunkProducer::new(
        move |_, points| {
            let is_first = must_give.swap(false, Ordering::SeqCst);
            let missing = colors.roll(4) as usize;
            let made = points.len() - if is_first { 0 } else { missing };
            for (i, point) in points[..made].iter_mut().enumerate() {
                *point = colors.point(i);
            }
            match colors.roll(9) {
                0 if !is_first => ChunkResult::Starved,
                _ => ChunkResult::Filled(made),
            }
        },
        control.clone(),
        IdlePolicy::RepeatLast,
        Duration::from_micros(300),
        0,
        Arc::default(),
    );
    let mut dice = Dice::new(9 + seed);
    let mut is_armed = false;
    let mut words = Vec::new();
    for step in 0..600 {
        if step % 40 == 0 {
            is_armed = !is_armed;
            gives_a_chunk.store(true, Ordering::SeqCst);
            let source: &mut dyn FifoContentSource = match is_stream {
                true => &mut stream,
                false => &mut pipeline,
            };
            source.discard_cached();
            adapter.on_state_change(is_armed);
            if is_armed {
                control.arm().unwrap();
                source.arm_startup_blank(100_000);
            } else {
                control.disarm().unwrap();
                source.on_disarm();
            }
            control.mark_handled(control.desired_state());
            while control_rx.try_recv().is_ok() {}
        }
        if dice.roll(6) == 0 {
            let length = 1 + dice.roll(60) as usize;
            pipeline.set_pending(Frame::new((0..length).map(|i| dice.point(i)).collect()));
        }
        let source = match (is_frame, is_stream) {
            (true, _) => ContentSourceKind::Frame(&mut pipeline),
            (_, true) => ContentSourceKind::Fifo(&mut stream),
            _ => ContentSourceKind::Fifo(&mut pipeline),
        };
        adapter.step(&mut LoopCtx {
            backend: &mut backend,
            source,
            control: &control,
            control_rx: &control_rx,
            metrics: &FrameSessionMetrics::new(true),
            shutter_open: &mut ShutterState::Open,
            error_sink: &mut |_| {},
            target_buffer: Duration::from_millis(20),
            pps: 100_000,
            is_armed,
            clock: &SystemClock,
        });
        for (pps, points) in writes.lock().unwrap().drain(..) {
            words.extend([u64::from(pps), points.len() as u64]);
            for p in points {
                words.push(u64::from(p.x.to_bits()) << 32 | u64::from(p.y.to_bits()));
                if is_armed || !has_filter {
                    let color = [p.r, p.g, p.b, p.intensity].map(u64::from);
                    words.push(color.iter().fold(0, |all, one| all << 16 | one));
                }
            }
        }
    }
    words
}

struct Dice(u64);

impl Dice {
    fn new(seed: u64) -> Self {
        Self(0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed))
    }

    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }

    /// A point of a line, in a colour of its own.
    fn point(&mut self, i: usize) -> LaserPoint {
        let mut color = || self.roll(65_536) as u16;
        LaserPoint::new(0.01 * i as f32, 0.2, color(), color(), color(), color())
    }
}
