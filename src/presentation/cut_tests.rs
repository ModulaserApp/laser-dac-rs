//! `FrameSession::cut_to`: replacing the frame that is playing before its end.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::backend::{BackendKind, DacBackend, FifoBackend, FrameSwapBackend, WriteOutcome};
use crate::buffer_estimate::{BufferEstimator, SoftwareDecayEstimator};
use crate::config::IdlePolicy;
use crate::device::{DacCapabilities, DacInfo, DacType, OutputModel};
use crate::error::Result as DacResult;
use crate::point::LaserPoint;
use crate::presentation::content_source::{FifoContentSource, FrameContentSource};
use crate::presentation::driver;
use crate::presentation::engine::PresentationEngine;
use crate::presentation::slice_pipeline::SlicePipeline;
use crate::presentation::{
    duration_to_points, Frame, FrameSession, FrameSessionConfig, OutputFilter, OutputFilterContext,
    TransitionFn, TransitionPlan,
};
use crate::session::SessionControl;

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

/// Lets every point out two points later, as a smoothing filter does.
#[derive(Default)]
struct TwoLate([LaserPoint; 2]);

impl OutputFilter for TwoLate {
    fn filter(&mut self, points: &mut [LaserPoint], _: &OutputFilterContext) {
        for point in points {
            let [first, second] = self.0;
            self.0 = [second, *point];
            *point = first;
        }
    }
}

fn pipeline(travel: TransitionFn, delay: Duration, filter: bool) -> SlicePipeline {
    let filter = filter.then(|| Box::new(TwoLate::default()) as Box<dyn OutputFilter>);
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

/// A fingerprint of what the library made of random frames, rates, delays,
/// slice sizes and arm changes before it could cut (0.14.3).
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
        for _ in 0..200 {
            let pps = [7_000, 30_000, 100_000][next(3) as usize];
            match next(6) {
                0 | 1 => {
                    let len = [0, 1, 2, 60, 900][next(5) as usize];
                    let frame = (0..len).map(|_| {
                        let place = |v: u64| v as f32 / 1000.0 - 1.0;
                        red(place(next(2001)), place(next(2001)))
                    });
                    pipeline.set_pending(Frame::new(frame.collect()));
                }
                2 => pipeline.set_color_delay(Duration::from_micros(next(900))),
                3 => pipeline.arm_startup_blank(next(40) as usize),
                _ => {}
            }
            let armed = next(8) != 0;
            count(if swap {
                pipeline.produce_frame_swap(pps, armed)
            } else {
                pipeline.produce_fifo_chunk(1 + next(1200) as usize, pps, armed)
            });
            if next(10) == 0 {
                FifoContentSource::on_disarm(&mut pipeline);
            }
        }
    }
    assert_eq!(print, 6_751_075_490_386_874_752);
}

fn caps(output_model: OutputModel) -> DacCapabilities {
    DacCapabilities {
        pps_min: 1000,
        pps_max: 100_000,
        max_points_per_chunk: 4095,
        output_model,
    }
}

/// A device that takes points as fast as it plays them, and refuses red ones
/// for as long as it is told to.
struct Device {
    caps: DacCapabilities,
    estimator: SoftwareDecayEstimator,
    ready_at: Instant,
    refuses_red: Arc<AtomicBool>,
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
}

impl Device {
    fn write(&mut self, pps: u32, points: &[LaserPoint]) -> DacResult<WriteOutcome> {
        if self.refuses_red.load(Ordering::SeqCst) && points.iter().any(|p| p.r > 0) {
            return Ok(WriteOutcome::WouldBlock);
        }
        let play = Duration::from_secs_f64(points.len() as f64 / f64::from(pps));
        self.estimator
            .record_send(Instant::now(), points.len() as u64, pps);
        self.ready_at = Instant::now() + play;
        if self.caps.output_model == OutputModel::BlockingFifo {
            std::thread::sleep(play);
        }
        self.writes.lock().unwrap().push(points.to_vec());
        Ok(WriteOutcome::Written)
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
    fn try_write_points(&mut self, pps: u32, points: &[LaserPoint]) -> DacResult<WriteOutcome> {
        self.write(pps, points)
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
        Instant::now() >= self.ready_at
    }
    fn write_frame(&mut self, pps: u32, points: &[LaserPoint]) -> DacResult<WriteOutcome> {
        self.write(pps, points)
    }
}

struct Running {
    session: FrameSession,
    refuses_red: Arc<AtomicBool>,
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
}

const MODELS: [OutputModel; 4] = [
    OutputModel::NetworkFifo,
    OutputModel::UdpTimed,
    OutputModel::BlockingFifo,
    OutputModel::UsbFrameSwap,
];

impl Running {
    /// A session that draws a red frame of ten seconds.
    fn start(model: OutputModel) -> Self {
        let device = Device {
            caps: caps(model.clone()),
            estimator: SoftwareDecayEstimator::new(),
            ready_at: Instant::now(),
            refuses_red: Arc::default(),
            writes: Arc::default(),
        };
        let (refuses_red, writes) = (Arc::clone(&device.refuses_red), Arc::clone(&device.writes));
        let backend = if model == OutputModel::UsbFrameSwap {
            BackendKind::frame_swap(Box::new(device)).unwrap()
        } else {
            BackendKind::fifo(Box::new(device)).unwrap()
        };
        let config = FrameSessionConfig::new(30_000).with_transition_fn(holding_travel());
        let session = FrameSession::start(backend, config, None).unwrap();
        session.control().arm().unwrap();
        session.send_frame(Frame::new(vec![red(0.0, 0.0); 300_000]));
        let running = Self {
            session,
            refuses_red,
            writes,
        };
        running.wait_for("red", |writes| writes.iter().flatten().any(|p| p.r > 0));
        running
    }

    fn wait_for(&self, what: &str, done: impl Fn(&[Vec<LaserPoint>]) -> bool) {
        let started = Instant::now();
        while !done(&self.writes.lock().unwrap()) {
            assert!(started.elapsed() < Duration::from_secs(5), "no {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[test]
fn a_session_cuts_a_long_frame_on_every_kind_of_dac() {
    for model in MODELS {
        let running = Running::start(model.clone());
        let before = running.writes.lock().unwrap().len();
        running.session.cut_to(new_frame());
        running.wait_for("green", |writes| writes.iter().flatten().any(|p| p.g > 0));
        let writes = running.writes.lock().unwrap();
        let late = &writes[before..];
        let red_writes = late.iter().filter(|w| w.iter().any(|p| p.r > 0)).count();
        assert!(red_writes <= 1, "{model:?}: {red_writes} writes still red");
        let points = late.concat();
        if let Some(last_red) = points.iter().rposition(|p| p.r > 0) {
            let dark = points[last_red + 1..].iter().take_while(|p| is_dark(p));
            assert!(dark.count() >= 15, "{model:?}");
        }
    }
}

/// The scheduler waits for the time to send, and makes a slice only then.
#[test]
fn a_cut_during_the_wait_for_a_timed_packet_is_in_that_packet() {
    let running = Running::start(OutputModel::UdpTimed);
    let mut late = 0;
    for _ in 0..20 {
        let before = running.writes.lock().unwrap().len();
        running.session.cut_to(new_frame());
        running.wait_for("green", |writes| {
            writes[before..].iter().flatten().any(|p| p.g > 0)
        });
        let old = |w: &Vec<LaserPoint>| w.iter().any(|p| p.r > 0);
        late += usize::from(running.writes.lock().unwrap()[before..].iter().any(old));
        let before = running.writes.lock().unwrap().len();
        let long = Frame::new(vec![red(0.0, 0.0); 300_000]);
        running.session.cut_to(long);
        running.wait_for("red", |writes| {
            writes[before..].iter().flatten().any(|p| p.r > 0)
        });
    }
    assert!(late <= 10, "{late} of 20 cuts missed the next packet");
}

/// A device can refuse a slice for seconds. The cut reaches that slice too,
/// so the old light in it never goes out.
#[test]
fn a_session_does_not_wait_to_send_old_light_that_was_refused() {
    for model in MODELS {
        let running = Running::start(model.clone());
        running.refuses_red.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        let before = running.writes.lock().unwrap().len();
        running.session.cut_to(new_frame());
        let cut = Instant::now();
        running.wait_for("green", |writes| writes.iter().flatten().any(|p| p.g > 0));
        assert!(cut.elapsed() < Duration::from_secs(1), "{model:?}");
        running.refuses_red.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        let writes = running.writes.lock().unwrap();
        assert!(writes[before..].iter().flatten().all(|p| p.r == 0));
    }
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

#[test]
fn a_frame_sent_right_after_a_cut_still_cuts() {
    for model in MODELS {
        let running = Running::start(model.clone());
        let before = running.writes.lock().unwrap().len();
        running.session.cut_to(Frame::new(vec![red(0.5, 0.5)]));
        running.session.send_frame(new_frame());
        running.wait_for("green", |writes| writes.iter().flatten().any(|p| p.g > 0));
        let writes = running.writes.lock().unwrap();
        let red_writes = writes[before..]
            .iter()
            .filter(|w| w.iter().any(|p| p.r > 0));
        assert!(red_writes.count() <= 2, "{model:?}");
    }
}
