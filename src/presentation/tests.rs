use super::*;

#[path = "cut_tests.rs"]
mod cut_tests;

fn make_point(x: f32, y: f32) -> LaserPoint {
    LaserPoint::new(x, y, 65535, 0, 0, 65535)
}

#[test]
fn duration_to_points_preserves_sub_microsecond_ceil_precision() {
    assert_eq!(duration_to_points(Duration::from_nanos(1), 1), 1);
    assert_eq!(duration_to_points(Duration::from_nanos(500), 2_000_000), 1);
    assert_eq!(duration_to_points(Duration::from_nanos(501), 2_000_000), 2);
}

#[test]
fn duration_to_points_saturates_instead_of_wrapping_for_large_durations() {
    assert_eq!(duration_to_points(Duration::MAX, u32::MAX), usize::MAX);
}

// =========================================================================
// Frame tests
// =========================================================================

#[test]
fn test_authored_frame_new_and_points() {
    let pts = vec![make_point(0.0, 0.0), make_point(1.0, 1.0)];
    let frame = Frame::new(pts.clone());
    assert_eq!(frame.points().len(), 2);
    assert_eq!(frame.points()[0].x, 0.0);
    assert_eq!(frame.points()[1].x, 1.0);
}

#[test]
fn test_authored_frame_first_last_point() {
    let frame = Frame::new(vec![
        make_point(-1.0, -1.0),
        make_point(0.0, 0.0),
        make_point(1.0, 1.0),
    ]);
    assert_eq!(frame.first_point().unwrap().x, -1.0);
    assert_eq!(frame.last_point().unwrap().x, 1.0);
}

#[test]
fn test_authored_frame_empty() {
    let frame = Frame::new(vec![]);
    assert!(frame.is_empty());
    assert_eq!(frame.len(), 0);
    assert!(frame.first_point().is_none());
    assert!(frame.last_point().is_none());
}

#[test]
fn test_authored_frame_len() {
    let frame = Frame::new(vec![make_point(0.0, 0.0); 42]);
    assert_eq!(frame.len(), 42);
    assert!(!frame.is_empty());
}

#[test]
fn test_authored_frame_from_vec() {
    let pts = vec![make_point(0.5, 0.5)];
    let frame: Frame = pts.into();
    assert_eq!(frame.len(), 1);
    assert_eq!(frame.points()[0].x, 0.5);
}

#[test]
fn test_authored_frame_clone_shares_data() {
    let frame = Frame::new(vec![make_point(0.0, 0.0)]);
    let clone = frame.clone();
    // Both should point to the same Arc data
    assert_eq!(frame.len(), clone.len());
    assert_eq!(frame.points()[0].x, clone.points()[0].x);
}

// =========================================================================
// default_transition tests
// =========================================================================

/// Helper: call default transition at 30k PPS.
fn call_default_transition(from: &LaserPoint, to: &LaserPoint) -> TransitionPlan {
    let tf = default_transition();
    tf(from, to, &TransitionContext { pps: 30_000 })
}

#[test]
fn test_default_transition_scales_with_distance() {
    let near = call_default_transition(&make_point(0.0, 0.0), &make_point(0.005, 0.0));
    let far = call_default_transition(&make_point(-1.0, -1.0), &make_point(1.0, 1.0));
    let mid = call_default_transition(&make_point(0.0, 0.0), &make_point(1.0, 0.0));

    let near_pts = match near {
        TransitionPlan::Transition(pts) => pts,
        _ => panic!("near should produce Transition"),
    };
    let far_pts = match far {
        TransitionPlan::Transition(pts) => pts,
        _ => panic!("far should produce Transition"),
    };
    let mid_pts = match mid {
        TransitionPlan::Transition(pts) => pts,
        _ => panic!("mid should produce Transition"),
    };

    // All distances produce blanking (end_dwell + transit + start_dwell)
    assert!(
        near_pts.len() >= 3,
        "near should still produce blanking, got {}",
        near_pts.len()
    );
    assert!(
        far_pts.len() > mid_pts.len(),
        "far should produce more points than medium"
    );
    assert!(
        mid_pts.len() > near_pts.len(),
        "medium should produce more points than near"
    );
}

#[test]
fn test_default_transition_always_blanks() {
    // Even very close points get blanking (end dwell + start dwell)
    let result = call_default_transition(&make_point(0.0, 0.0), &make_point(0.01, 0.0));
    let pts = match result {
        TransitionPlan::Transition(pts) => pts,
        _ => panic!("should produce Transition"),
    };
    assert!(
        pts.len() >= 3,
        "even tiny distance should produce blanking, got {}",
        pts.len()
    );

    // Farther points get more (more transit points)
    let result = call_default_transition(&make_point(0.0, 0.0), &make_point(1.0, 0.0));
    let pts2 = match result {
        TransitionPlan::Transition(pts) => pts,
        _ => panic!("should produce Transition"),
    };
    assert!(pts2.len() > pts.len());
}

#[test]
fn test_default_transition_all_blanked() {
    let from = make_point(0.0, 0.0);
    let to = make_point(1.0, 1.0);
    let result = match call_default_transition(&from, &to) {
        TransitionPlan::Transition(pts) => pts,
        _ => panic!("expected Transition"),
    };
    for p in &result {
        assert_eq!(p.r, 0, "r should be 0");
        assert_eq!(p.g, 0, "g should be 0");
        assert_eq!(p.b, 0, "b should be 0");
        assert_eq!(p.intensity, 0, "intensity should be 0");
    }
}

#[test]
fn test_default_transition_three_phase_structure() {
    // At 30k PPS: end_dwell = round(100 * 30000 / 1e6) = 3 points
    //             start_dwell = round(400 * 30000 / 1e6) = 12 points
    //             transit for d_inf=1.0: ceil(32*1.0) = 32 points
    // Total: 3 + 32 + 12 = 47
    let from = make_point(0.0, 0.0);
    let to = make_point(1.0, 0.0);
    let result = match call_default_transition(&from, &to) {
        TransitionPlan::Transition(pts) => pts,
        _ => panic!("expected Transition"),
    };

    assert_eq!(
        result.len(),
        47,
        "3 end_dwell + 32 transit + 12 start_dwell"
    );

    // Phase 1: end dwell — blanked at source position
    for p in &result[..3] {
        assert_eq!(p.x, 0.0, "end dwell should be at from.x");
        assert_eq!(p.intensity, 0);
    }

    // Phase 2: transit — between source and destination
    for p in &result[3..35] {
        assert!(
            p.x > 0.0 && p.x < 1.0,
            "transit should be between from and to"
        );
        assert_eq!(p.intensity, 0);
    }

    // Phase 3: start dwell — blanked at destination position
    for p in &result[35..] {
        assert_eq!(p.x, 1.0, "start dwell should be at to.x");
        assert_eq!(p.intensity, 0);
    }
}

#[test]
fn test_default_transition_full_diagonal() {
    // Full-range diagonal (-1,-1)→(1,1): d_inf = max(2.0, 2.0) = 2.0
    // transit = ceil(32 * 2.0) = 64 (clamped max)
    // At 30k: end_dwell=3, start_dwell=12, total = 3+64+12 = 79
    let from = make_point(-1.0, -1.0);
    let to = make_point(1.0, 1.0);
    let result = match call_default_transition(&from, &to) {
        TransitionPlan::Transition(pts) => pts,
        _ => panic!("expected Transition"),
    };
    assert_eq!(result.len(), 79, "3 end + 64 transit + 12 start");
}

#[test]
fn test_default_transition_same_point() {
    // Same point: d_inf = 0, transit = 0
    // Only end_dwell + start_dwell = 3 + 12 = 15 at 30k PPS
    let p = make_point(0.5, -0.3);
    let result = match call_default_transition(&p, &p) {
        TransitionPlan::Transition(pts) => pts,
        _ => panic!("expected Transition"),
    };
    assert_eq!(result.len(), 15, "end_dwell + start_dwell, no transit");
    for pt in &result {
        assert_eq!(pt.intensity, 0);
        assert_eq!(pt.x, 0.5);
        assert_eq!(pt.y, -0.3);
    }
}

#[test]
fn test_default_transition_quintic_easing() {
    // Transit should use quintic ease-in-out, not linear.
    // Near the start it should be slower (closer to from).
    let from = make_point(0.0, 0.0);
    let to = make_point(1.0, 0.0);
    let result = match call_default_transition(&from, &to) {
        TransitionPlan::Transition(pts) => pts,
        _ => panic!("expected Transition"),
    };

    // Transit is result[3..35] (32 points for d_inf=1.0)
    let transit = &result[3..35];

    // First transit point should be closer to from (ease-in is slow)
    assert!(
        transit[0].x < 0.25,
        "first transit point should be near from, got {}",
        transit[0].x
    );
    // Last transit point should be closer to to (ease-out is slow)
    assert!(
        transit[31].x > 0.75,
        "last transit point should be near to, got {}",
        transit[31].x
    );
}

#[test]
fn test_default_transition_pps_scales_dwells() {
    // Higher PPS should produce more dwell points
    let tf_low = default_transition();
    let tf_high = default_transition();

    let from = make_point(0.0, 0.0);
    let to = make_point(0.0, 0.0); // same point, transit=0

    let low_pts = match tf_low(&from, &to, &TransitionContext { pps: 10_000 }) {
        TransitionPlan::Transition(pts) => pts,
        _ => panic!("expected Transition"),
    };
    let high_pts = match tf_high(&from, &to, &TransitionContext { pps: 60_000 }) {
        TransitionPlan::Transition(pts) => pts,
        _ => panic!("expected Transition"),
    };

    assert!(
        high_pts.len() > low_pts.len(),
        "higher PPS should produce more dwell points: {} vs {}",
        high_pts.len(),
        low_pts.len()
    );
}

#[test]
fn fifo_and_frame_swap_new_seams_observe_current_pps() {
    use std::sync::{Arc, Mutex};

    let fifo_seen = Arc::new(Mutex::new(Vec::new()));
    let fifo_seen_cb = Arc::clone(&fifo_seen);
    let mut fifo = PresentationEngine::new(Box::new(move |_, _, context| {
        fifo_seen_cb.lock().unwrap().push(context.pps);
        TransitionPlan::Transition(Vec::new())
    }));
    fifo.set_pending(Frame::new(vec![make_point(0.0, 0.0)]));
    let mut out = [LaserPoint::default(); 1];
    fifo.fill_chunk(&mut out, 1, 10_000);
    fifo.fill_chunk(&mut out, 1, 40_000);
    assert_eq!(*fifo_seen.lock().unwrap(), vec![10_000, 40_000]);

    let swap_seen = Arc::new(Mutex::new(Vec::new()));
    let swap_seen_cb = Arc::clone(&swap_seen);
    let mut swap = PresentationEngine::new(Box::new(move |_, _, context| {
        swap_seen_cb.lock().unwrap().push(context.pps);
        TransitionPlan::Transition(Vec::new())
    }));
    swap.set_pending(Frame::new(vec![make_point(0.0, 0.0)]));
    swap.compose_hardware_frame(10_000);
    swap.set_pending(Frame::new(vec![make_point(1.0, 0.0)]));
    swap.compose_hardware_frame(40_000);
    assert_eq!(*swap_seen.lock().unwrap(), vec![10_000, 40_000]);
}

#[test]
fn frame_and_stream_color_delay_defaults_are_zero() {
    assert_eq!(
        FrameSessionConfig::new(30_000).color_delay(),
        std::time::Duration::ZERO
    );
    assert_eq!(
        crate::StreamConfig::new(30_000).color_delay(),
        std::time::Duration::ZERO
    );
}

// =========================================================================
// PresentationEngine tests
// =========================================================================

/// Create an engine with a transition that produces 2 blanked interpolated points.
fn make_engine() -> PresentationEngine {
    PresentationEngine::new(Box::new(
        |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
            TransitionPlan::Transition(vec![
                LaserPoint::blanked(from.x * 0.5 + to.x * 0.5, from.y * 0.5 + to.y * 0.5),
                LaserPoint::blanked(to.x, to.y),
            ])
        },
    ))
}

/// Create an engine with zero transition points (Transition with empty vec).
fn make_engine_no_transition() -> PresentationEngine {
    PresentationEngine::new(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
        TransitionPlan::Transition(vec![])
    }))
}

/// Create an engine that always returns Coalesce.
fn make_engine_coalesce() -> PresentationEngine {
    PresentationEngine::new(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
        TransitionPlan::Coalesce
    }))
}

fn make_frame(points: Vec<LaserPoint>) -> Frame {
    Frame::new(points)
}

#[test]
fn test_engine_before_first_frame_blanks_at_origin() {
    let mut engine = make_engine();
    let mut buffer = vec![LaserPoint::default(); 10];
    let n = engine.fill_chunk(&mut buffer, 10, 30_000);
    assert_eq!(n, 10);
    for p in &buffer {
        assert_eq!(p.x, 0.0);
        assert_eq!(p.y, 0.0);
        assert_eq!(p.intensity, 0);
    }
}

#[test]
fn test_engine_set_pending_promotes_when_no_current() {
    let mut engine = make_engine_no_transition();
    let frame = make_frame(vec![make_point(1.0, 0.0), make_point(2.0, 0.0)]);
    engine.set_pending(frame);

    // Should have promoted to current
    assert!(engine.current_base.is_some());
    assert!(engine.pending_base.is_none());
}

#[test]
fn test_engine_set_pending_overwrites_existing_pending() {
    let mut engine = make_engine_no_transition();
    let frame_a = make_frame(vec![make_point(1.0, 0.0)]);
    let frame_b = make_frame(vec![make_point(2.0, 0.0)]);
    let frame_c = make_frame(vec![make_point(3.0, 0.0)]);

    engine.set_pending(frame_a); // promotes to current
    engine.set_pending(frame_b); // pending
    engine.set_pending(frame_c); // overwrites pending

    assert!(engine.pending_base.is_some());
    assert_eq!(engine.pending_base.as_ref().unwrap().points()[0].x, 3.0);
}

#[test]
fn test_engine_fill_chunk_cycles_frame() {
    let mut engine = make_engine_no_transition();
    let frame = make_frame(vec![make_point(1.0, 0.0), make_point(2.0, 0.0)]);
    engine.set_pending(frame);

    let mut buffer = vec![LaserPoint::default(); 6];
    let n = engine.fill_chunk(&mut buffer, 6, 30_000);
    assert_eq!(n, 6);
    // Frame is [1.0, 2.0], cycles: 1.0, 2.0, 1.0, 2.0, 1.0, 2.0
    assert_eq!(buffer[0].x, 1.0);
    assert_eq!(buffer[1].x, 2.0);
    assert_eq!(buffer[2].x, 1.0);
    assert_eq!(buffer[3].x, 2.0);
}

#[test]
fn test_engine_fill_chunk_self_loop_with_transition() {
    let mut engine = make_engine(); // 2-point transition
    let frame = make_frame(vec![make_point(0.0, 0.0), make_point(1.0, 0.0)]);
    engine.set_pending(frame);

    // Self-loop: drawable = [0.0, 1.0, transition_mid, transition_end]
    // (transition from last=1.0 to first=0.0: mid=0.5, end=0.0)
    let mut buffer = vec![LaserPoint::default(); 8];
    let n = engine.fill_chunk(&mut buffer, 8, 30_000);
    assert_eq!(n, 8);

    // First cycle: frame points + transition points
    assert_eq!(buffer[0].x, 0.0); // frame[0]
    assert_eq!(buffer[1].x, 1.0); // frame[1]
    assert_eq!(buffer[2].intensity, 0);
    assert_eq!(buffer[3].intensity, 0);
    // Second cycle
    assert_eq!(buffer[4].x, 0.0);
    assert_eq!(buffer[5].x, 1.0);
}

#[test]
fn test_engine_fill_chunk_frame_change_inserts_transition() {
    let mut engine = make_engine(); // 2-point transition
    let frame_a = make_frame(vec![make_point(0.0, 0.0)]);
    let frame_b = make_frame(vec![make_point(1.0, 0.0)]);

    engine.set_pending(frame_a);
    engine.set_pending(frame_b); // pending

    // A drawable = [0.0]. At seam: A→B transition directly (no stale A→A seam).
    let mut buffer = vec![LaserPoint::default(); 6];
    let n = engine.fill_chunk(&mut buffer, 6, 30_000);
    assert_eq!(n, 6);

    // A's base point
    assert_eq!(buffer[0].x, 0.0);
    assert_eq!(buffer[0].intensity, 65535);
    // A→B transition (2 blanked points)
    assert_eq!(buffer[1].intensity, 0);
    assert_eq!(buffer[2].intensity, 0);
    // B's base point
    assert_eq!(buffer[3].x, 1.0);
    assert_eq!(buffer[3].intensity, 65535);
    // B→B self-loop transition
    assert_eq!(buffer[4].intensity, 0);
    assert_eq!(buffer[5].intensity, 0);
}

#[test]
fn test_engine_fill_chunk_promotes_pending_at_frame_end() {
    let mut engine = make_engine_no_transition();
    let frame_a = make_frame(vec![make_point(1.0, 0.0)]);
    let frame_b = make_frame(vec![make_point(2.0, 0.0)]);

    engine.set_pending(frame_a);
    engine.set_pending(frame_b); // pending

    // First point is frame_a, then frame_b takes over
    let mut buffer = vec![LaserPoint::default(); 4];
    let n = engine.fill_chunk(&mut buffer, 4, 30_000);
    assert_eq!(n, 4);
    assert_eq!(buffer[0].x, 1.0); // frame_a
    assert_eq!(buffer[1].x, 2.0); // frame_b promoted
    assert_eq!(buffer[2].x, 2.0); // frame_b cycles
}

#[test]
fn test_engine_fill_chunk_frame_skip() {
    let mut engine = make_engine_no_transition();
    let frame_a = make_frame(vec![make_point(1.0, 0.0)]);
    let frame_b = make_frame(vec![make_point(2.0, 0.0)]);
    let frame_c = make_frame(vec![make_point(3.0, 0.0)]);

    engine.set_pending(frame_a);
    // B is pending, then overwritten by C
    engine.set_pending(frame_b);
    engine.set_pending(frame_c);

    let mut buffer = vec![LaserPoint::default(); 4];
    engine.fill_chunk(&mut buffer, 4, 30_000);
    // frame_a plays, then C (B was skipped)
    assert_eq!(buffer[0].x, 1.0);
    assert_eq!(buffer[1].x, 3.0);
}

#[test]
fn test_engine_fill_chunk_cursor_continuity() {
    let mut engine = make_engine_no_transition();
    let frame = make_frame(vec![
        make_point(0.0, 0.0),
        make_point(1.0, 0.0),
        make_point(2.0, 0.0),
    ]);
    engine.set_pending(frame);

    // Fill 2 points
    let mut buf1 = vec![LaserPoint::default(); 2];
    engine.fill_chunk(&mut buf1, 2, 30_000);
    assert_eq!(buf1[0].x, 0.0);
    assert_eq!(buf1[1].x, 1.0);

    // Fill 2 more — should continue from where we left off
    let mut buf2 = vec![LaserPoint::default(); 2];
    engine.fill_chunk(&mut buf2, 2, 30_000);
    assert_eq!(buf2[0].x, 2.0);
    // Next is wrap back to 0.0
    assert_eq!(buf2[1].x, 0.0);
}

#[test]
fn test_engine_compose_hardware_frame_self_loop() {
    let mut engine = make_engine(); // 2-point transition
    let frame = make_frame(vec![make_point(0.0, 0.0), make_point(1.0, 0.0)]);
    engine.set_pending(frame);

    let composed = engine.compose_hardware_frame(30_000);
    // Layout: 2 transition + 2 frame = 4
    assert_eq!(composed.len(), 4);
    // Transition points are blanked
    assert_eq!(composed[0].intensity, 0);
    assert_eq!(composed[1].intensity, 0);
    // Frame points
    assert_eq!(composed[2].x, 0.0);
    assert_eq!(composed[3].x, 1.0);
}

#[test]
fn test_engine_compose_hardware_frame_promotes_pending() {
    let mut engine = make_engine_no_transition();
    let frame_a = make_frame(vec![make_point(1.0, 0.0)]);
    let frame_b = make_frame(vec![make_point(2.0, 0.0)]);

    engine.set_pending(frame_a);
    engine.set_pending(frame_b);

    let composed = engine.compose_hardware_frame(30_000);
    // Just 1 frame point (no transition from no_transition engine)
    assert_eq!(composed.len(), 1);
    // Frame content is frame_b (promoted, latest-wins)
    assert_eq!(composed[0].x, 2.0);
}

#[test]
fn test_engine_compose_hardware_frame_empty_before_first_frame() {
    let mut engine = make_engine();
    let composed = engine.compose_hardware_frame(30_000);
    assert!(composed.is_empty());
}

#[test]
fn test_engine_compose_hardware_frame_a_to_b_transition() {
    // Verify that A→B computes transition_fn(A.last, B.first), not B self-loop.
    //
    // Use a transition that records what it was called with by encoding
    // from.x and to.x into the blanked transition point positions.
    let mut engine = PresentationEngine::new(Box::new(
        |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
            TransitionPlan::Transition(vec![LaserPoint::blanked(from.x, to.x)])
        },
    ));

    // Frame A: points at x=1.0 and x=2.0
    let frame_a = make_frame(vec![make_point(1.0, 0.0), make_point(2.0, 0.0)]);
    engine.set_pending(frame_a);
    let _ = engine.compose_hardware_frame(30_000); // promote A, self-loop

    // Frame B: points at x=5.0 and x=6.0
    let frame_b = make_frame(vec![make_point(5.0, 0.0), make_point(6.0, 0.0)]);
    engine.set_pending(frame_b);
    let composed = engine.compose_hardware_frame(30_000);

    // First point is the transition: from=A.last(2.0), to=B.first(5.0)
    assert_eq!(composed[0].x, 2.0, "transition 'from' should be A.last");
    assert_eq!(composed[0].y, 5.0, "transition 'to' should be B.first");
    // Then B's frame points
    assert_eq!(composed[1].x, 5.0);
    assert_eq!(composed[2].x, 6.0);
}

#[test]
fn test_engine_compose_hardware_frame_self_loop_after_transition() {
    // After A→B transition, next call without pending should produce B self-loop.
    let mut engine = PresentationEngine::new(Box::new(
        |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
            TransitionPlan::Transition(vec![LaserPoint::blanked(from.x, to.x)])
        },
    ));

    let frame_a = make_frame(vec![make_point(1.0, 0.0)]);
    engine.set_pending(frame_a);
    let _ = engine.compose_hardware_frame(30_000); // promote A

    let frame_b = make_frame(vec![make_point(5.0, 0.0), make_point(6.0, 0.0)]);
    engine.set_pending(frame_b);
    let _ = engine.compose_hardware_frame(30_000); // A→B transition, promote B

    // No new pending: should be B self-loop
    let composed = engine.compose_hardware_frame(30_000);
    // Transition: from=B.last(6.0), to=B.first(5.0)
    assert_eq!(composed[0].x, 6.0, "self-loop 'from' should be B.last");
    assert_eq!(composed[0].y, 5.0, "self-loop 'to' should be B.first");
    assert_eq!(composed[1].x, 5.0);
    assert_eq!(composed[2].x, 6.0);
}

#[test]
fn test_engine_compose_hardware_frame_skip() {
    // A→C frame skip: B is overwritten before it plays.
    let mut engine = PresentationEngine::new(Box::new(
        |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
            TransitionPlan::Transition(vec![LaserPoint::blanked(from.x, to.x)])
        },
    ));

    let frame_a = make_frame(vec![make_point(1.0, 0.0)]);
    engine.set_pending(frame_a);
    let _ = engine.compose_hardware_frame(30_000); // promote A

    let frame_b = make_frame(vec![make_point(5.0, 0.0)]);
    engine.set_pending(frame_b);
    let frame_c = make_frame(vec![make_point(9.0, 0.0)]);
    engine.set_pending(frame_c); // overwrites B

    let composed = engine.compose_hardware_frame(30_000);
    // Transition: from=A.last(1.0), to=C.first(9.0) — B is skipped
    assert_eq!(composed[0].x, 1.0, "transition 'from' should be A.last");
    assert_eq!(
        composed[0].y, 9.0,
        "transition 'to' should be C.first (B skipped)"
    );
    assert_eq!(composed[1].x, 9.0);
}

#[test]
fn test_engine_compose_hardware_frame_empty_frame_produces_blanked_point() {
    // Submitting an empty frame should produce a single blanked origin point,
    // not an empty drawable that causes the scheduler to skip the write.
    let mut engine = make_engine_no_transition();
    let empty = make_frame(vec![]);
    engine.set_pending(empty);

    let composed = engine.compose_hardware_frame(30_000);
    assert_eq!(
        composed.len(),
        1,
        "empty frame should produce exactly 1 blanked point"
    );
    assert_eq!(composed[0].x, 0.0);
    assert_eq!(composed[0].y, 0.0);
    assert_eq!(composed[0].intensity, 0, "point should be blanked");
}

#[test]
fn test_engine_compose_hardware_frame_transition_to_empty_produces_blanked_point() {
    // Transition from a non-empty frame A to an empty frame B should still
    // produce a non-empty drawable (blanked origin), not stall on A.
    let mut engine = make_engine_no_transition();
    let frame_a = make_frame(vec![make_point(1.0, 0.0)]);
    engine.set_pending(frame_a);
    let _ = engine.compose_hardware_frame(30_000); // promote A

    let empty = make_frame(vec![]);
    engine.set_pending(empty);
    let composed = engine.compose_hardware_frame(30_000);
    assert!(
        !composed.is_empty(),
        "A→empty transition should not produce empty drawable"
    );
    // All points should be blanked (transition is empty since B has no first_point)
    for p in composed {
        assert_eq!(p.intensity, 0, "all points should be blanked");
    }
}

#[test]
fn test_engine_compose_hardware_frame_self_loop_empty_produces_blanked_point() {
    // Self-loop on an empty frame should produce a blanked point, not empty.
    let mut engine = make_engine_no_transition();
    let empty = make_frame(vec![]);
    engine.set_pending(empty);
    let _ = engine.compose_hardware_frame(30_000); // promote empty

    // Second call: self-loop on the empty frame
    let composed = engine.compose_hardware_frame(30_000);
    assert_eq!(
        composed.len(),
        1,
        "self-loop on empty should produce 1 blanked point"
    );
    assert_eq!(composed[0].intensity, 0);
}

#[test]
fn test_engine_compose_hardware_frame_clamps_to_capacity() {
    // When frame + transition exceeds capacity, the transition prefix is truncated.
    // Use a transition that always produces 10 points.
    let mut engine = PresentationEngine::new(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
        TransitionPlan::Transition(vec![LaserPoint::blanked(0.0, 0.0); 10])
    }));
    engine.set_frame_capacity(Some(8)); // capacity = 8

    // Frame with 5 points + 10 transition = 15, should clamp to 8
    let frame = make_frame(vec![
        make_point(1.0, 0.0),
        make_point(2.0, 0.0),
        make_point(3.0, 0.0),
        make_point(4.0, 0.0),
        make_point(5.0, 0.0),
    ]);
    engine.set_pending(frame);

    let composed = engine.compose_hardware_frame(30_000);
    assert!(
        composed.len() <= 8,
        "composed frame should not exceed capacity, got {}",
        composed.len()
    );
    // The 5 authored frame points should all be present (only transition trimmed)
    let frame_points: Vec<f32> = composed
        .iter()
        .filter(|p| p.intensity > 0)
        .map(|p| p.x)
        .collect();
    assert_eq!(
        frame_points,
        vec![1.0, 2.0, 3.0, 4.0, 5.0],
        "authored points must be preserved"
    );
}

#[test]
fn test_engine_compose_hardware_frame_no_truncation_under_capacity() {
    // When frame + transition fits within capacity, no truncation occurs.
    let mut engine = PresentationEngine::new(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
        TransitionPlan::Transition(vec![LaserPoint::blanked(0.0, 0.0); 3])
    }));
    engine.set_frame_capacity(Some(100)); // plenty of room

    let frame = make_frame(vec![make_point(1.0, 0.0), make_point(2.0, 0.0)]);
    engine.set_pending(frame);

    let composed = engine.compose_hardware_frame(30_000);
    // 3 transition + 2 frame = 5
    assert_eq!(composed.len(), 5, "no truncation expected");
}

#[test]
fn test_engine_compose_hardware_frame_self_loop_clamps_to_capacity() {
    // Self-loop transition should also be clamped.
    let mut engine = PresentationEngine::new(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
        TransitionPlan::Transition(vec![LaserPoint::blanked(0.0, 0.0); 20])
    }));
    engine.set_frame_capacity(Some(6));

    let frame = make_frame(vec![make_point(0.0, 0.0), make_point(1.0, 0.0)]);
    engine.set_pending(frame);
    let _ = engine.compose_hardware_frame(30_000); // promote, self-loop → dirty

    // Self-loop: 20 transition + 2 frame = 22, should clamp to 6
    let composed = engine.compose_hardware_frame(30_000);
    assert!(
        composed.len() <= 6,
        "self-loop should clamp to capacity, got {}",
        composed.len()
    );
}

#[test]
fn test_engine_fill_chunk_multiple_wraps_in_single_call() {
    let mut engine = make_engine_no_transition();
    let frame = make_frame(vec![make_point(5.0, 0.0)]);
    engine.set_pending(frame);

    // Fill 10 points from a 1-point frame — should wrap 10 times
    let mut buffer = vec![LaserPoint::default(); 10];
    let n = engine.fill_chunk(&mut buffer, 10, 30_000);
    assert_eq!(n, 10);
    for p in &buffer {
        assert_eq!(p.x, 5.0);
    }
}

// =========================================================================
// FIFO seam correctness tests
// =========================================================================

#[test]
fn test_fifo_no_stale_self_loop_seam() {
    // Key regression test: when B is pending, the seam must be A→B directly,
    // not A→A (stale self-loop) followed by A→B.
    let mut engine = PresentationEngine::new(Box::new(
        |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
            // Encode from/to into the blanked point for verification
            TransitionPlan::Transition(vec![LaserPoint::blanked(from.x, to.x)])
        },
    ));

    let frame_a = make_frame(vec![make_point(1.0, 0.0), make_point(2.0, 0.0)]);
    let frame_b = make_frame(vec![make_point(5.0, 0.0)]);

    engine.set_pending(frame_a);
    engine.set_pending(frame_b);

    let mut buffer = vec![LaserPoint::default(); 4];
    engine.fill_chunk(&mut buffer, 4, 30_000);

    // A base: 1.0, 2.0
    assert_eq!(buffer[0].x, 1.0);
    assert_eq!(buffer[0].intensity, 65535);
    assert_eq!(buffer[1].x, 2.0);
    assert_eq!(buffer[1].intensity, 65535);
    // A→B transition: from=A.last(2.0), to=B.first(5.0)
    // NOT an A→A self-loop transition (which would have to=1.0)
    assert_eq!(buffer[2].x, 2.0, "transition 'from' should be A.last");
    assert_eq!(
        buffer[2].y, 5.0,
        "transition 'to' should be B.first, not A.first"
    );
    assert_eq!(buffer[2].intensity, 0);
    // B base: 5.0
    assert_eq!(buffer[3].x, 5.0);
    assert_eq!(buffer[3].intensity, 65535);
}

#[test]
fn test_fifo_pending_at_seam_uses_latest() {
    // When multiple frames are submitted before the seam, only the latest
    // is used for the transition (B is skipped, seam goes A→C).
    let mut engine = PresentationEngine::new(Box::new(
        |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
            TransitionPlan::Transition(vec![LaserPoint::blanked(from.x, to.x)])
        },
    ));

    let frame_a = make_frame(vec![make_point(1.0, 0.0)]);
    let frame_b = make_frame(vec![make_point(5.0, 0.0)]);
    let frame_c = make_frame(vec![make_point(9.0, 0.0)]);

    engine.set_pending(frame_a);
    engine.set_pending(frame_b);
    engine.set_pending(frame_c); // overwrites B

    let mut buffer = vec![LaserPoint::default(); 4];
    engine.fill_chunk(&mut buffer, 4, 30_000);

    assert_eq!(buffer[0].x, 1.0);
    // A→C transition (B skipped)
    assert_eq!(buffer[1].x, 1.0, "transition 'from' = A.last");
    assert_eq!(buffer[1].y, 9.0, "transition 'to' = C.first, B skipped");
    assert_eq!(buffer[1].intensity, 0);
    assert_eq!(buffer[2].x, 9.0);
    assert_eq!(buffer[2].intensity, 65535);
}

#[test]
fn test_fifo_stale_self_loop_discarded_across_chunks() {
    // P1 regression: self-loop transition points queued at the end of one
    // fill_chunk call must be discarded if a pending frame arrives before
    // the next fill_chunk call drains them.
    let mut engine = PresentationEngine::new(Box::new(
        |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
            TransitionPlan::Transition(vec![
                LaserPoint::blanked(from.x, to.x),
                LaserPoint::blanked(to.x, to.y),
            ])
        },
    ));

    let frame_a = make_frame(vec![make_point(1.0, 0.0)]);
    engine.set_pending(frame_a);

    // First call: emit A's point (1.0), then at seam: self-loop queues
    // 2 transition points. Request exactly 1 point so the transition
    // points remain unconsumed in transition_buf.
    let mut buf1 = vec![LaserPoint::default(); 1];
    engine.fill_chunk(&mut buf1, 1, 30_000);
    assert_eq!(buf1[0].x, 1.0);

    // Now B arrives while stale A→A transition is queued
    let frame_b = make_frame(vec![make_point(5.0, 0.0)]);
    engine.set_pending(frame_b);

    // Second call: the stale A→A transition must be discarded.
    // We should see A→B transition then B, NOT stale A→A then A→B.
    let mut buf2 = vec![LaserPoint::default(); 4];
    engine.fill_chunk(&mut buf2, 4, 30_000);

    // A→B transition (2 points) then B(5.0) then B→B self-loop trans
    assert_eq!(
        buf2[0].intensity, 0,
        "should be A→B transition, not stale A→A"
    );
    assert_eq!(buf2[1].intensity, 0);
    assert_eq!(buf2[2].x, 5.0);
    assert_eq!(buf2[2].intensity, 65535);
}

#[test]
fn test_fifo_partial_self_loop_completes_before_promotion() {
    // P1 regression: when a self-loop transition has *partially* drained
    // (transition_cursor > 0) and a pending frame arrives, the in-flight
    // transit must finish before the A→B transition is computed.
    //
    // Discarding mid-transition would compute a fresh transition starting
    // at `current.last`, while the previously-emitted self-loop sample was
    // already heading toward `current.first` — producing a forward jump
    // back past `current.last` that downstream motion safety slew-limits.
    let mut engine = PresentationEngine::new(Box::new(
        |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
            // 4 evenly-spaced interpolation points (excluding `from`).
            let pts = (1..=4)
                .map(|i| {
                    let t = i as f32 / 4.0;
                    LaserPoint::blanked(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t)
                })
                .collect();
            TransitionPlan::Transition(pts)
        },
    ));

    let frame_a = make_frame(vec![make_point(0.0, 0.0), make_point(8.0, 0.0)]);
    engine.set_pending(frame_a);

    // First chunk: emit A's two points (0, 8), then 1 of the 4 self-loop
    // transition points (x=6, heading from A.last=8 back toward A.first=0).
    // Leaves transition_buf=[6,4,2,0] with transition_cursor=1.
    let mut buf1 = vec![LaserPoint::default(); 3];
    engine.fill_chunk(&mut buf1, 3, 30_000);
    assert_eq!(buf1[0].x, 0.0);
    assert_eq!(buf1[1].x, 8.0);
    assert_eq!(
        buf1[2].x, 6.0,
        "first self-loop transition point should head toward A.first"
    );
    assert_eq!(buf1[2].intensity, 0);

    // B arrives mid-transition.
    let frame_b = make_frame(vec![make_point(16.0, 0.0)]);
    engine.set_pending(frame_b);

    let mut buf2 = vec![LaserPoint::default(); 4];
    engine.fill_chunk(&mut buf2, 4, 30_000);

    // The next sample must continue the in-flight self-loop (x=4).
    // The buggy path would discard and emit a fresh A→B transition starting
    // at A.last=8, putting x=10 here — a forward jump from the previously
    // emitted x=6.
    assert_eq!(
        buf2[0].x, 4.0,
        "in-flight self-loop transition must finish before promotion"
    );
    assert_eq!(buf2[0].intensity, 0);
    assert_eq!(buf2[1].x, 2.0);
    assert_eq!(buf2[2].x, 0.0);
    // Self-loop done — A's drawable replays before the seam promotes to B.
    assert_eq!(buf2[3].x, 0.0);
    assert_eq!(buf2[3].intensity, 65535);
}

// =========================================================================
// FIFO Coalesce tests
// =========================================================================

#[test]
fn test_fifo_self_loop_coalesce_omits_last_point() {
    // Coalesce means last ≈ first, so self-loop skips the first point on wrap.
    let mut engine = make_engine_coalesce();
    let frame = make_frame(vec![
        make_point(0.0, 0.0),
        make_point(1.0, 0.0),
        make_point(0.0, 0.0), // same as first → will be omitted
    ]);
    engine.set_pending(frame);

    // Drawable should be [0.0, 1.0] (last point omitted).
    // Cycling: 0.0, 1.0, 0.0, 1.0, ...
    let mut buffer = vec![LaserPoint::default(); 6];
    let n = engine.fill_chunk(&mut buffer, 6, 30_000);
    assert_eq!(n, 6);

    assert_eq!(buffer[0].x, 0.0);
    assert_eq!(buffer[1].x, 1.0);
    assert_eq!(buffer[2].x, 0.0); // wrap — no duplicate
    assert_eq!(buffer[3].x, 1.0);
    // No blanked points anywhere
    for p in &buffer[..6] {
        assert_eq!(p.intensity, 65535);
    }
}

#[test]
fn test_fifo_self_loop_coalesce_single_point_preserved() {
    // Coalesce on a single-point frame must not produce zero points.
    let mut engine = make_engine_coalesce();
    let frame = make_frame(vec![make_point(5.0, 0.0)]);
    engine.set_pending(frame);

    let mut buffer = vec![LaserPoint::default(); 4];
    let n = engine.fill_chunk(&mut buffer, 4, 30_000);
    assert_eq!(n, 4);
    for p in &buffer {
        assert_eq!(p.x, 5.0);
        assert_eq!(p.intensity, 65535);
    }
}

#[test]
fn test_fifo_a_to_b_coalesce_skips_incoming_first() {
    // A→B with Coalesce: B's first point is skipped since A.last ≈ B.first.
    let mut engine = make_engine_coalesce();
    let frame_a = make_frame(vec![make_point(0.0, 0.0)]);
    let frame_b = make_frame(vec![
        make_point(0.0, 0.0), // ≈ A.last → should be skipped
        make_point(1.0, 0.0),
        make_point(2.0, 0.0),
    ]);

    engine.set_pending(frame_a);
    engine.set_pending(frame_b);

    // frame_a drawable (coalesced, 1 point) = [0.0]
    // At wrap: A→B coalesce → skip B[0], start at B[1]=1.0
    // B drawable (coalesced: last omitted since B[2]≈B[0]) = [0.0, 1.0]
    // But cursor starts at 1 in the B drawable → outputs B drawable[1]=1.0
    let mut buffer = vec![LaserPoint::default(); 6];
    engine.fill_chunk(&mut buffer, 6, 30_000);

    assert_eq!(buffer[0].x, 0.0); // frame_a
    assert_eq!(buffer[1].x, 1.0); // frame_b[1] — B[0] skipped
}

#[test]
fn test_fifo_a_to_c_skip_latest_coalesce() {
    // A→C where B is overwritten. C's first point ≈ A's last → coalesce.
    let mut engine = make_engine_coalesce();
    let frame_a = make_frame(vec![make_point(0.0, 0.0)]);
    let frame_b = make_frame(vec![make_point(5.0, 0.0)]); // will be skipped
    let frame_c = make_frame(vec![
        make_point(0.0, 0.0), // ≈ A.last
        make_point(3.0, 0.0),
    ]);

    engine.set_pending(frame_a);
    engine.set_pending(frame_b);
    engine.set_pending(frame_c); // overwrites B

    let mut buffer = vec![LaserPoint::default(); 4];
    engine.fill_chunk(&mut buffer, 4, 30_000);

    // A=[0.0], emit 0.0. At seam: pending=C, Coalesce → skip C[0].
    // C drawable=[0.0, 3.0], cursor=1 → emit 3.0.
    // Self-loop Coalesce → cursor=1 → emit 3.0 again.
    assert_eq!(buffer[0].x, 0.0);
    assert_eq!(buffer[1].x, 3.0);
    assert_eq!(buffer[2].x, 3.0);
    assert_eq!(buffer[3].x, 3.0);
}

// =========================================================================
// FrameSwap Coalesce tests
// =========================================================================

#[test]
fn test_frame_swap_self_loop_coalesce() {
    // FrameSwap self-loop with Coalesce: last base point omitted.
    let mut engine = make_engine_coalesce();
    let frame = make_frame(vec![
        make_point(0.0, 0.0),
        make_point(1.0, 0.0),
        make_point(0.0, 0.0), // same as first → omitted by Coalesce
    ]);
    engine.set_pending(frame);

    let composed = engine.compose_hardware_frame(30_000);
    // Self-loop: coalesce omits last point → [0.0, 1.0]
    assert_eq!(composed.len(), 2, "coalesce should omit last point");
    assert_eq!(composed[0].x, 0.0);
    assert_eq!(composed[1].x, 1.0);
    // All lit (no transition)
    assert_eq!(composed[0].intensity, 65535);
    assert_eq!(composed[1].intensity, 65535);
}

#[test]
fn test_frame_swap_a_to_b_coalesce() {
    // FrameSwap A→B with Coalesce: A.last ≈ B.first, so B's first point
    // is skipped to avoid a duplicate seam sample.
    let mut engine = make_engine_coalesce();
    let frame_a = make_frame(vec![make_point(0.0, 0.0)]);
    engine.set_pending(frame_a);
    let _ = engine.compose_hardware_frame(30_000); // promote A

    let frame_b = make_frame(vec![make_point(0.0, 0.0), make_point(1.0, 0.0)]);
    engine.set_pending(frame_b);

    let composed = engine.compose_hardware_frame(30_000);
    // Coalesce: B[0] skipped (≈ A.last), only B[1..] emitted
    assert_eq!(composed.len(), 1);
    assert_eq!(composed[0].x, 1.0);
    assert_eq!(composed[0].intensity, 65535);
}

// =========================================================================
// Backend parity tests
// =========================================================================

#[test]
fn test_parity_self_loop_with_transition() {
    // Both FIFO and FrameSwap: A→A with Transition([t1, t2])
    // Verify both include transition points in the self-loop.
    let transition_fn = || -> TransitionFn {
        Box::new(
            |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
                TransitionPlan::Transition(vec![
                    LaserPoint::blanked(from.x * 0.5 + to.x * 0.5, 0.0),
                    LaserPoint::blanked(to.x, to.y),
                ])
            },
        )
    };

    let frame = make_frame(vec![make_point(0.0, 0.0), make_point(1.0, 0.0)]);

    // FIFO: drawable = [frame | transition_suffix]
    let mut fifo_engine = PresentationEngine::new(transition_fn());
    fifo_engine.set_pending(frame.clone());
    let mut buffer = vec![LaserPoint::default(); 8];
    fifo_engine.fill_chunk(&mut buffer, 8, 30_000);
    // Expect: 0.0, 1.0, blank, blank, 0.0, 1.0, blank, blank
    let fifo_intensities: Vec<u16> = buffer.iter().map(|p| p.intensity).collect();
    assert_eq!(
        fifo_intensities,
        vec![65535, 65535, 0, 0, 65535, 65535, 0, 0],
        "FIFO self-loop should include transition"
    );

    // FrameSwap: drawable = [transition_prefix | frame]
    let mut swap_engine = PresentationEngine::new(transition_fn());
    swap_engine.set_pending(frame);
    let composed = swap_engine.compose_hardware_frame(30_000);
    assert_eq!(composed.len(), 4, "FrameSwap self-loop: 2 trans + 2 frame");
    assert_eq!(composed[0].intensity, 0); // transition
    assert_eq!(composed[1].intensity, 0);
    assert_eq!(composed[2].intensity, 65535); // frame
    assert_eq!(composed[3].intensity, 65535);
}

#[test]
fn test_parity_self_loop_with_coalesce() {
    // Both FIFO and FrameSwap: A→A with Coalesce.
    // Both handle the seam correctly — no duplicate at the wrap point.
    let frame = make_frame(vec![
        make_point(0.0, 0.0),
        make_point(1.0, 0.0),
        make_point(2.0, 0.0),
    ]);

    // FIFO: drawable = [0.0, 1.0, 2.0]. At seam: Coalesce → skip first on wrap.
    // First cycle: 0.0, 1.0, 2.0. Subsequent cycles start at index 1: 1.0, 2.0.
    let mut fifo_engine = make_engine_coalesce();
    fifo_engine.set_pending(frame.clone());
    let mut buffer = vec![LaserPoint::default(); 6];
    fifo_engine.fill_chunk(&mut buffer, 6, 30_000);
    assert_eq!(buffer[0].x, 0.0);
    assert_eq!(buffer[1].x, 1.0);
    assert_eq!(buffer[2].x, 2.0);
    assert_eq!(buffer[3].x, 1.0);
    assert_eq!(buffer[4].x, 2.0);
    assert_eq!(buffer[5].x, 1.0);

    // FrameSwap: Coalesce omits last base point → [0.0, 1.0]
    let mut swap_engine = make_engine_coalesce();
    swap_engine.set_pending(frame);
    let composed = swap_engine.compose_hardware_frame(30_000);
    assert_eq!(composed.len(), 2);
    assert_eq!(composed[0].x, 0.0);
    assert_eq!(composed[1].x, 1.0);
}

#[test]
fn test_parity_a_to_b_with_transition() {
    // Both backends: A→B with transition points.
    let transition_fn = || -> TransitionFn {
        Box::new(
            |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
                TransitionPlan::Transition(vec![LaserPoint::blanked(from.x, to.x)])
            },
        )
    };

    let frame_a = make_frame(vec![make_point(1.0, 0.0)]);
    let frame_b = make_frame(vec![make_point(5.0, 0.0)]);

    // FIFO: A plays, then A→B transition directly, then B
    let mut fifo_engine = PresentationEngine::new(transition_fn());
    fifo_engine.set_pending(frame_a.clone());
    fifo_engine.set_pending(frame_b.clone());
    // A drawable = [1.0]. At seam: A→B transition (no stale self-loop), then B.
    let mut buffer = vec![LaserPoint::default(); 4];
    fifo_engine.fill_chunk(&mut buffer, 4, 30_000);
    assert_eq!(buffer[0].x, 1.0);
    assert_eq!(buffer[0].intensity, 65535);
    assert_eq!(buffer[1].intensity, 0); // A→B transition
    assert_eq!(buffer[2].x, 5.0);
    assert_eq!(buffer[2].intensity, 65535);
    assert_eq!(buffer[3].intensity, 0); // B→B self-loop transition

    // FrameSwap: compose A→B = [transition | B]
    let mut swap_engine = PresentationEngine::new(transition_fn());
    swap_engine.set_pending(frame_a);
    let _ = swap_engine.compose_hardware_frame(30_000); // promote A
    swap_engine.set_pending(frame_b);
    let composed = swap_engine.compose_hardware_frame(30_000);
    // [trans(1.0→5.0) | 5.0]
    assert_eq!(composed[0].x, 1.0);
    assert_eq!(composed[0].intensity, 0);
    assert_eq!(composed[1].x, 5.0);
    assert_eq!(composed[1].intensity, 65535);
}

#[test]
fn test_parity_a_to_b_with_coalesce() {
    // Both backends: A→B with Coalesce.
    let frame_a = make_frame(vec![make_point(0.0, 0.0)]);
    let frame_b = make_frame(vec![
        make_point(0.0, 0.0), // ≈ A.last
        make_point(1.0, 0.0),
        make_point(2.0, 0.0),
    ]);

    // FIFO: A plays, then B with first point skipped
    let mut fifo_engine = make_engine_coalesce();
    fifo_engine.set_pending(frame_a.clone());
    fifo_engine.set_pending(frame_b.clone());
    let mut buffer = vec![LaserPoint::default(); 4];
    fifo_engine.fill_chunk(&mut buffer, 4, 30_000);
    assert_eq!(buffer[0].x, 0.0); // frame_a
    assert_eq!(buffer[1].x, 1.0); // frame_b[1] — B[0] skipped

    // FrameSwap: A→B with Coalesce → B[0] skipped (≈ A.last), B[1..] emitted
    let mut swap_engine = make_engine_coalesce();
    swap_engine.set_pending(frame_a);
    let _ = swap_engine.compose_hardware_frame(30_000); // promote A
    swap_engine.set_pending(frame_b);
    let composed = swap_engine.compose_hardware_frame(30_000);
    assert_eq!(composed.len(), 2);
    assert_eq!(composed[0].x, 1.0);
    assert_eq!(composed[1].x, 2.0);
}

#[test]
fn test_parity_a_to_c_skip() {
    // Both backends: A→C where B is overwritten.
    let transition_fn = || -> TransitionFn {
        Box::new(
            |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
                TransitionPlan::Transition(vec![LaserPoint::blanked(from.x, to.x)])
            },
        )
    };

    let frame_a = make_frame(vec![make_point(1.0, 0.0)]);
    let frame_b = make_frame(vec![make_point(5.0, 0.0)]); // will be skipped
    let frame_c = make_frame(vec![make_point(9.0, 0.0)]);

    // FIFO: A plays, then A→C transition directly (no stale self-loop), then C.
    let mut fifo_engine = PresentationEngine::new(transition_fn());
    fifo_engine.set_pending(frame_a.clone());
    fifo_engine.set_pending(frame_b.clone());
    fifo_engine.set_pending(frame_c.clone()); // overwrites B
    let mut buffer = vec![LaserPoint::default(); 4];
    fifo_engine.fill_chunk(&mut buffer, 4, 30_000);
    assert_eq!(buffer[0].x, 1.0);
    assert_eq!(buffer[1].intensity, 0); // A→C transition (B skipped, no stale self-loop)
    assert_eq!(buffer[2].x, 9.0);
    assert_eq!(buffer[3].intensity, 0); // C→C self-loop transition

    // FrameSwap
    let mut swap_engine = PresentationEngine::new(transition_fn());
    swap_engine.set_pending(frame_a);
    let _ = swap_engine.compose_hardware_frame(30_000);
    swap_engine.set_pending(frame_b);
    swap_engine.set_pending(frame_c); // overwrites B
    let composed = swap_engine.compose_hardware_frame(30_000);
    // trans(A→C) + C = [blanked(1.0, 9.0), 9.0]
    assert_eq!(composed[0].x, 1.0);
    assert_eq!(composed[0].intensity, 0);
    assert_eq!(composed[1].x, 9.0);
}

// =========================================================================
// FrameSession tests
// =========================================================================

use crate::backend::{BackendKind, DacBackend, FifoBackend, FrameSwapBackend};
use crate::buffer_estimate::{BufferEstimator, SoftwareDecayEstimator};
use crate::error::Result as DacResult;
use crate::session::SessionExit;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};

#[derive(Debug, Clone)]
struct RecordedFilterCall {
    points: Vec<LaserPoint>,
    ctx: OutputFilterContext,
}

#[derive(Default)]
struct FilterObservations {
    calls: AtomicUsize,
    resets: Mutex<Vec<OutputResetReason>>,
    invocations: Mutex<Vec<RecordedFilterCall>>,
}

struct RecordingFilter {
    observations: Arc<FilterObservations>,
    intensity_tag: Option<u16>,
}

impl RecordingFilter {
    fn new() -> (Self, Arc<FilterObservations>) {
        let observations = Arc::new(FilterObservations::default());
        (
            Self {
                observations: observations.clone(),
                intensity_tag: None,
            },
            observations,
        )
    }

    fn with_intensity_tag(tag: u16) -> (Self, Arc<FilterObservations>) {
        let observations = Arc::new(FilterObservations::default());
        (
            Self {
                observations: observations.clone(),
                intensity_tag: Some(tag),
            },
            observations,
        )
    }
}

impl OutputFilter for RecordingFilter {
    fn reset(&mut self, reason: OutputResetReason) {
        self.observations.resets.lock().unwrap().push(reason);
    }

    fn filter(&mut self, points: &mut [LaserPoint], ctx: &OutputFilterContext) {
        if let Some(tag) = self.intensity_tag {
            for point in points.iter_mut() {
                point.intensity = tag;
            }
        }
        self.observations.calls.fetch_add(1, Ordering::SeqCst);
        self.observations
            .invocations
            .lock()
            .unwrap()
            .push(RecordedFilterCall {
                points: points.to_vec(),
                ctx: *ctx,
            });
    }
}

struct StampingFilter {
    observations: Arc<FilterObservations>,
    next_stamp: u16,
}

impl StampingFilter {
    fn new() -> (Self, Arc<FilterObservations>) {
        let observations = Arc::new(FilterObservations::default());
        (
            Self {
                observations: observations.clone(),
                next_stamp: 1,
            },
            observations,
        )
    }
}

impl OutputFilter for StampingFilter {
    fn reset(&mut self, reason: OutputResetReason) {
        self.observations.resets.lock().unwrap().push(reason);
    }

    fn filter(&mut self, points: &mut [LaserPoint], ctx: &OutputFilterContext) {
        let stamp = self.next_stamp;
        self.next_stamp = self.next_stamp.saturating_add(1);
        for point in points.iter_mut() {
            point.intensity = stamp;
        }
        self.observations.calls.fetch_add(1, Ordering::SeqCst);
        self.observations
            .invocations
            .lock()
            .unwrap()
            .push(RecordedFilterCall {
                points: points.to_vec(),
                ctx: *ctx,
            });
    }
}

fn wait_for_filter_calls(
    observations: &Arc<FilterObservations>,
    min_len: usize,
    timeout: std::time::Duration,
) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if observations.calls.load(Ordering::SeqCst) >= min_len {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!(
        "timed out waiting for {} filter calls, got {}",
        min_len,
        observations.calls.load(Ordering::SeqCst)
    );
}

fn wait_for_filter_reset(
    observations: &Arc<FilterObservations>,
    reason: OutputResetReason,
    timeout: std::time::Duration,
) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if observations
            .resets
            .lock()
            .unwrap()
            .iter()
            .copied()
            .any(|reset| reset == reason)
        {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("timed out waiting for reset {reason:?}");
}

/// Minimal FIFO test backend for FrameSession tests.
struct FifoTestBackend {
    connected: bool,
    dac_type: crate::device::DacType,
    write_count: Arc<AtomicUsize>,
    points_written: Arc<AtomicUsize>,
    shutter_open: Arc<AtomicBool>,
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
    estimator: SoftwareDecayEstimator,
}

impl FifoTestBackend {
    fn new() -> Self {
        Self {
            connected: false,
            dac_type: crate::device::DacType::Custom("FifoTest".into()),
            write_count: Arc::new(AtomicUsize::new(0)),
            points_written: Arc::new(AtomicUsize::new(0)),
            shutter_open: Arc::new(AtomicBool::new(false)),
            writes: Arc::new(Mutex::new(Vec::new())),
            estimator: SoftwareDecayEstimator::new(),
        }
    }

    fn lasercube_network() -> Self {
        Self {
            dac_type: crate::device::DacType::LaserCubeNetwork,
            ..Self::new()
        }
    }

    fn with_dac_type(dac_type: crate::device::DacType) -> Self {
        Self {
            dac_type,
            ..Self::new()
        }
    }
}

impl DacBackend for FifoTestBackend {
    fn dac_type(&self) -> crate::device::DacType {
        self.dac_type.clone()
    }
    fn caps(&self) -> &crate::device::DacCapabilities {
        static CAPS: crate::device::DacCapabilities = crate::device::DacCapabilities {
            pps_min: 1000,
            pps_max: 100000,
            max_points_per_chunk: 1000,
            output_model: crate::device::OutputModel::NetworkFifo,
        };
        &CAPS
    }
    fn connect(&mut self) -> DacResult<()> {
        self.connected = true;
        Ok(())
    }
    fn disconnect(&mut self) -> DacResult<()> {
        self.connected = false;
        Ok(())
    }
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn stop(&mut self) -> DacResult<()> {
        Ok(())
    }
    fn set_shutter(&mut self, open: bool) -> DacResult<()> {
        self.shutter_open.store(open, Ordering::SeqCst);
        Ok(())
    }
}

impl FifoBackend for FifoTestBackend {
    fn try_write_points(
        &mut self,
        _pps: u32,
        points: &[LaserPoint],
    ) -> DacResult<crate::backend::WriteOutcome> {
        self.writes.lock().unwrap().push(points.to_vec());
        self.write_count.fetch_add(1, Ordering::SeqCst);
        self.points_written
            .fetch_add(points.len(), Ordering::SeqCst);
        Ok(crate::backend::WriteOutcome::Written)
    }

    fn estimator(&self) -> &dyn BufferEstimator {
        &self.estimator
    }
}

#[test]
fn frame_session_uses_lasercube_network_target_buffer() {
    let backend = crate::backend::BackendKind::Fifo(Box::new(FifoTestBackend::lasercube_network()));

    assert_eq!(
        super::session::target_buffer_for_backend(&backend),
        crate::config::StreamConfig::LASERCUBE_NETWORK_DEFAULT_TARGET_BUFFER
    );
}

#[test]
fn frame_session_uses_ether_dream_target_buffer() {
    let backend = crate::backend::BackendKind::Fifo(Box::new(FifoTestBackend::with_dac_type(
        crate::device::DacType::EtherDream,
    )));

    assert_eq!(
        super::session::target_buffer_for_backend(&backend),
        std::time::Duration::from_millis(80)
    );
}

#[test]
fn frame_session_uses_network_target_buffer_for_other_network_backends() {
    let backend = crate::backend::BackendKind::Fifo(Box::new(FifoTestBackend::with_dac_type(
        crate::device::DacType::Idn,
    )));

    assert_eq!(
        super::session::target_buffer_for_backend(&backend),
        std::time::Duration::from_millis(50)
    );
}

#[test]
fn frame_session_keeps_default_target_buffer_for_other_fifo_backends() {
    let backend = crate::backend::BackendKind::Fifo(Box::new(FifoTestBackend::new()));

    assert_eq!(
        super::session::target_buffer_for_backend(&backend),
        std::time::Duration::from_millis(20)
    );
}

#[test]
fn for_backend_accepts_matching_model_and_source_kind() {
    let fifo = crate::backend::BackendKind::Fifo(Box::new(FifoTestBackend::new()));
    assert!(super::output_model::for_backend(&fifo, false).is_ok());

    let swap = crate::backend::BackendKind::FrameSwap(Box::new(FrameSwapTestBackend::new()));
    assert!(super::output_model::for_backend(&swap, true).is_ok());
}

#[test]
fn for_backend_rejects_mismatched_model_and_source_kind() {
    // A FIFO output model cannot be driven from a frame content source.
    let fifo = crate::backend::BackendKind::Fifo(Box::new(FifoTestBackend::new()));
    let err = match super::output_model::for_backend(&fifo, true) {
        Err(e) => e,
        Ok(_) => panic!("FIFO model must reject a frame source"),
    };
    assert!(
        err.to_string().contains("FIFO"),
        "unexpected message: {err}"
    );

    // A frame-swap output model cannot be driven from a FIFO content source.
    let swap = crate::backend::BackendKind::FrameSwap(Box::new(FrameSwapTestBackend::new()));
    let err = match super::output_model::for_backend(&swap, false) {
        Err(e) => e,
        Ok(_) => panic!("frame-swap model must reject a FIFO source"),
    };
    assert!(
        err.to_string().contains("frame"),
        "unexpected message: {err}"
    );
}

/// Minimal FrameSwap test backend.
struct FrameSwapTestBackend {
    connected: bool,
    write_count: Arc<AtomicUsize>,
    last_frame_size: Arc<AtomicUsize>,
    shutter_open: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
    frame_capacity: usize,
}

impl FrameSwapTestBackend {
    fn new() -> Self {
        Self {
            connected: false,
            write_count: Arc::new(AtomicUsize::new(0)),
            last_frame_size: Arc::new(AtomicUsize::new(0)),
            shutter_open: Arc::new(AtomicBool::new(false)),
            ready: Arc::new(AtomicBool::new(true)),
            writes: Arc::new(Mutex::new(Vec::new())),
            frame_capacity: 4095,
        }
    }

    fn new_with_capacity(frame_capacity: usize) -> Self {
        Self {
            frame_capacity,
            ..Self::new()
        }
    }
}

impl DacBackend for FrameSwapTestBackend {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("FrameSwapTest".into())
    }
    fn caps(&self) -> &crate::device::DacCapabilities {
        static CAPS: crate::device::DacCapabilities = crate::device::DacCapabilities {
            pps_min: 1000,
            pps_max: 100000,
            max_points_per_chunk: 4095,
            output_model: crate::device::OutputModel::UsbFrameSwap,
        };
        &CAPS
    }
    fn connect(&mut self) -> DacResult<()> {
        self.connected = true;
        Ok(())
    }
    fn disconnect(&mut self) -> DacResult<()> {
        self.connected = false;
        Ok(())
    }
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn stop(&mut self) -> DacResult<()> {
        Ok(())
    }
    fn set_shutter(&mut self, open: bool) -> DacResult<()> {
        self.shutter_open.store(open, Ordering::SeqCst);
        Ok(())
    }
}

impl FrameSwapBackend for FrameSwapTestBackend {
    fn frame_capacity(&self) -> usize {
        self.frame_capacity
    }
    fn is_ready_for_frame(&mut self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }
    fn write_frame(
        &mut self,
        _pps: u32,
        points: &[LaserPoint],
    ) -> DacResult<crate::backend::WriteOutcome> {
        self.writes.lock().unwrap().push(points.to_vec());
        self.write_count.fetch_add(1, Ordering::SeqCst);
        self.last_frame_size.store(points.len(), Ordering::SeqCst);
        Ok(crate::backend::WriteOutcome::Written)
    }
}

struct RetryFifoTestBackend {
    connected: bool,
    caps: crate::device::DacCapabilities,
    shutter_open: Arc<AtomicBool>,
    block_next_writes: Arc<AtomicUsize>,
    block_next_visible_writes: Arc<AtomicUsize>,
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
    estimator: SoftwareDecayEstimator,
}

impl RetryFifoTestBackend {
    fn new() -> Self {
        Self {
            connected: false,
            caps: crate::device::DacCapabilities {
                pps_min: 1000,
                pps_max: 100000,
                max_points_per_chunk: 20,
                output_model: crate::device::OutputModel::NetworkFifo,
            },
            shutter_open: Arc::new(AtomicBool::new(false)),
            block_next_writes: Arc::new(AtomicUsize::new(0)),
            block_next_visible_writes: Arc::new(AtomicUsize::new(0)),
            writes: Arc::new(Mutex::new(Vec::new())),
            estimator: SoftwareDecayEstimator::new(),
        }
    }
}

impl DacBackend for RetryFifoTestBackend {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("RetryFifoTest".into())
    }
    fn caps(&self) -> &crate::device::DacCapabilities {
        &self.caps
    }
    fn connect(&mut self) -> DacResult<()> {
        self.connected = true;
        Ok(())
    }
    fn disconnect(&mut self) -> DacResult<()> {
        self.connected = false;
        Ok(())
    }
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn stop(&mut self) -> DacResult<()> {
        Ok(())
    }
    fn set_shutter(&mut self, open: bool) -> DacResult<()> {
        self.shutter_open.store(open, Ordering::SeqCst);
        Ok(())
    }
}

impl FifoBackend for RetryFifoTestBackend {
    fn try_write_points(
        &mut self,
        _pps: u32,
        points: &[LaserPoint],
    ) -> DacResult<crate::backend::WriteOutcome> {
        self.writes.lock().unwrap().push(points.to_vec());
        let visible = points.iter().any(|point| point.intensity != 0);
        let remaining_visible = self.block_next_visible_writes.load(Ordering::SeqCst);
        if visible && remaining_visible > 0 {
            self.block_next_visible_writes
                .store(remaining_visible - 1, Ordering::SeqCst);
            return Ok(crate::backend::WriteOutcome::WouldBlock);
        }
        let remaining = self.block_next_writes.load(Ordering::SeqCst);
        if remaining > 0 {
            self.block_next_writes
                .store(remaining - 1, Ordering::SeqCst);
            return Ok(crate::backend::WriteOutcome::WouldBlock);
        }
        Ok(crate::backend::WriteOutcome::Written)
    }

    fn estimator(&self) -> &dyn BufferEstimator {
        &self.estimator
    }
}

struct DisconnectAfterNFrameSwapBackend {
    connected: bool,
    fail_after: usize,
    write_count: AtomicUsize,
}

impl DisconnectAfterNFrameSwapBackend {
    fn new(fail_after: usize) -> Self {
        Self {
            connected: false,
            fail_after,
            write_count: AtomicUsize::new(0),
        }
    }
}

impl DacBackend for DisconnectAfterNFrameSwapBackend {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("FilterReconnectFrameSwap".into())
    }
    fn caps(&self) -> &crate::device::DacCapabilities {
        static CAPS: crate::device::DacCapabilities = crate::device::DacCapabilities {
            pps_min: 1000,
            pps_max: 100000,
            max_points_per_chunk: 4095,
            output_model: crate::device::OutputModel::UsbFrameSwap,
        };
        &CAPS
    }
    fn connect(&mut self) -> DacResult<()> {
        self.connected = true;
        Ok(())
    }
    fn disconnect(&mut self) -> DacResult<()> {
        self.connected = false;
        Ok(())
    }
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn stop(&mut self) -> DacResult<()> {
        Ok(())
    }
    fn set_shutter(&mut self, _: bool) -> DacResult<()> {
        Ok(())
    }
}

impl FrameSwapBackend for DisconnectAfterNFrameSwapBackend {
    fn frame_capacity(&self) -> usize {
        4095
    }
    fn is_ready_for_frame(&mut self) -> bool {
        true
    }
    fn write_frame(
        &mut self,
        _pps: u32,
        _points: &[LaserPoint],
    ) -> DacResult<crate::backend::WriteOutcome> {
        let count = self.write_count.fetch_add(1, Ordering::SeqCst);
        if count >= self.fail_after {
            self.connected = false;
            Err(crate::error::Error::disconnected("simulated disconnect"))
        } else {
            Ok(crate::backend::WriteOutcome::Written)
        }
    }
}

struct ReconnectFrameSwapBackend {
    connected: bool,
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
}

impl ReconnectFrameSwapBackend {
    fn new(writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>) -> Self {
        Self {
            connected: false,
            writes,
        }
    }
}

impl DacBackend for ReconnectFrameSwapBackend {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("FilterReconnectFrameSwap".into())
    }
    fn caps(&self) -> &crate::device::DacCapabilities {
        static CAPS: crate::device::DacCapabilities = crate::device::DacCapabilities {
            pps_min: 1000,
            pps_max: 100000,
            max_points_per_chunk: 4095,
            output_model: crate::device::OutputModel::UsbFrameSwap,
        };
        &CAPS
    }
    fn connect(&mut self) -> DacResult<()> {
        self.connected = true;
        Ok(())
    }
    fn disconnect(&mut self) -> DacResult<()> {
        self.connected = false;
        Ok(())
    }
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn stop(&mut self) -> DacResult<()> {
        Ok(())
    }
    fn set_shutter(&mut self, _: bool) -> DacResult<()> {
        Ok(())
    }
}

impl FrameSwapBackend for ReconnectFrameSwapBackend {
    fn frame_capacity(&self) -> usize {
        4095
    }
    fn is_ready_for_frame(&mut self) -> bool {
        true
    }
    fn write_frame(
        &mut self,
        _pps: u32,
        points: &[LaserPoint],
    ) -> DacResult<crate::backend::WriteOutcome> {
        self.writes.lock().unwrap().push(points.to_vec());
        Ok(crate::backend::WriteOutcome::Written)
    }
}

struct FilterReconnectFrameSwapDiscoverer {
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
}

impl crate::discovery::Discoverer for FilterReconnectFrameSwapDiscoverer {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("FilterReconnectFrameSwap".into())
    }

    fn prefix(&self) -> &str {
        "filterreconnectframeswap"
    }

    fn scan(&mut self) -> Vec<crate::discovery::DiscoveredDevice> {
        let info = crate::discovery::DiscoveredDeviceInfo::new(
            crate::device::DacType::Custom("FilterReconnectFrameSwap".into()),
            "filterreconnectframeswap:10.0.0.77",
            "Filter Reconnect FrameSwap",
        )
        .with_ip("10.0.0.77".parse().unwrap())
        .with_hardware_name("Filter Reconnect FrameSwap");
        vec![crate::discovery::DiscoveredDevice::new(info, Box::new(()))]
    }

    fn connect(&mut self, _opaque: Box<dyn std::any::Any + Send>) -> DacResult<BackendKind> {
        Ok(BackendKind::FrameSwap(Box::new(
            ReconnectFrameSwapBackend::new(self.writes.clone()),
        )))
    }
}

struct DelayedReconnectFrameSwapDiscoverer {
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
    empty_scans_remaining: Arc<AtomicUsize>,
}

impl crate::discovery::Discoverer for DelayedReconnectFrameSwapDiscoverer {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("DelayedReconnectFrameSwap".into())
    }

    fn prefix(&self) -> &str {
        "delayedreconnectframeswap"
    }

    fn scan(&mut self) -> Vec<crate::discovery::DiscoveredDevice> {
        if self.empty_scans_remaining.load(Ordering::SeqCst) > 0 {
            self.empty_scans_remaining.fetch_sub(1, Ordering::SeqCst);
            return vec![];
        }

        let info = crate::discovery::DiscoveredDeviceInfo::new(
            crate::device::DacType::Custom("DelayedReconnectFrameSwap".into()),
            "delayedreconnectframeswap:10.0.0.88",
            "Delayed Reconnect FrameSwap",
        )
        .with_ip("10.0.0.88".parse().unwrap())
        .with_hardware_name("Delayed Reconnect FrameSwap");
        vec![crate::discovery::DiscoveredDevice::new(info, Box::new(()))]
    }

    fn connect(&mut self, _opaque: Box<dyn std::any::Any + Send>) -> DacResult<BackendKind> {
        Ok(BackendKind::FrameSwap(Box::new(
            ReconnectFrameSwapBackend::new(self.writes.clone()),
        )))
    }
}

struct RetryFrameSwapTestBackend {
    connected: bool,
    caps: crate::device::DacCapabilities,
    shutter_open: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    /// How often the device was found not ready.
    not_ready: Arc<AtomicUsize>,
    block_next_writes: Arc<AtomicUsize>,
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
}

impl RetryFrameSwapTestBackend {
    fn new() -> Self {
        Self {
            connected: false,
            caps: crate::device::DacCapabilities {
                pps_min: 1000,
                pps_max: 100000,
                max_points_per_chunk: 4095,
                output_model: crate::device::OutputModel::UsbFrameSwap,
            },
            shutter_open: Arc::new(AtomicBool::new(false)),
            ready: Arc::new(AtomicBool::new(true)),
            not_ready: Arc::default(),
            block_next_writes: Arc::new(AtomicUsize::new(0)),
            writes: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl DacBackend for RetryFrameSwapTestBackend {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("RetryFrameSwapTest".into())
    }
    fn caps(&self) -> &crate::device::DacCapabilities {
        &self.caps
    }
    fn connect(&mut self) -> DacResult<()> {
        self.connected = true;
        Ok(())
    }
    fn disconnect(&mut self) -> DacResult<()> {
        self.connected = false;
        Ok(())
    }
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn stop(&mut self) -> DacResult<()> {
        Ok(())
    }
    fn set_shutter(&mut self, open: bool) -> DacResult<()> {
        self.shutter_open.store(open, Ordering::SeqCst);
        Ok(())
    }
}

impl FrameSwapBackend for RetryFrameSwapTestBackend {
    fn frame_capacity(&self) -> usize {
        self.caps.max_points_per_chunk
    }
    fn is_ready_for_frame(&mut self) -> bool {
        let ready = self.ready.load(Ordering::SeqCst);
        self.not_ready
            .fetch_add(usize::from(!ready), Ordering::SeqCst);
        ready
    }
    fn write_frame(
        &mut self,
        _pps: u32,
        points: &[LaserPoint],
    ) -> DacResult<crate::backend::WriteOutcome> {
        self.writes.lock().unwrap().push(points.to_vec());
        // A test can end the refusals at any moment. Then the count has changed,
        // and the old one must not be written back.
        let left = self.block_next_writes.load(Ordering::SeqCst);
        let refuses = left > 0
            && self
                .block_next_writes
                .compare_exchange(left, left - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok();
        Ok(if refuses {
            crate::backend::WriteOutcome::WouldBlock
        } else {
            crate::backend::WriteOutcome::Written
        })
    }
}

struct RetryUdpTimedTestBackend {
    connected: bool,
    caps: crate::device::DacCapabilities,
    shutter_open: Arc<AtomicBool>,
    block_next_writes: Arc<AtomicUsize>,
    block_next_visible_writes: Arc<AtomicUsize>,
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
    estimator: SoftwareDecayEstimator,
}

impl RetryUdpTimedTestBackend {
    fn new() -> Self {
        Self {
            connected: false,
            caps: crate::device::DacCapabilities {
                pps_min: 1000,
                pps_max: 100000,
                max_points_per_chunk: 3,
                output_model: crate::device::OutputModel::UdpTimed,
            },
            shutter_open: Arc::new(AtomicBool::new(false)),
            block_next_writes: Arc::new(AtomicUsize::new(0)),
            block_next_visible_writes: Arc::new(AtomicUsize::new(0)),
            writes: Arc::new(Mutex::new(Vec::new())),
            estimator: SoftwareDecayEstimator::new(),
        }
    }
}

impl DacBackend for RetryUdpTimedTestBackend {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("RetryUdpTimedTest".into())
    }
    fn caps(&self) -> &crate::device::DacCapabilities {
        &self.caps
    }
    fn connect(&mut self) -> DacResult<()> {
        self.connected = true;
        Ok(())
    }
    fn disconnect(&mut self) -> DacResult<()> {
        self.connected = false;
        Ok(())
    }
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn stop(&mut self) -> DacResult<()> {
        Ok(())
    }
    fn set_shutter(&mut self, open: bool) -> DacResult<()> {
        self.shutter_open.store(open, Ordering::SeqCst);
        Ok(())
    }
}

impl FifoBackend for RetryUdpTimedTestBackend {
    fn try_write_points(
        &mut self,
        _pps: u32,
        points: &[LaserPoint],
    ) -> DacResult<crate::backend::WriteOutcome> {
        self.writes.lock().unwrap().push(points.to_vec());
        let visible = points.iter().any(|point| point.intensity != 0);
        let remaining_visible = self.block_next_visible_writes.load(Ordering::SeqCst);
        if visible && remaining_visible > 0 {
            self.block_next_visible_writes
                .store(remaining_visible - 1, Ordering::SeqCst);
            return Ok(crate::backend::WriteOutcome::WouldBlock);
        }
        let remaining = self.block_next_writes.load(Ordering::SeqCst);
        if remaining > 0 {
            self.block_next_writes
                .store(remaining - 1, Ordering::SeqCst);
            return Ok(crate::backend::WriteOutcome::WouldBlock);
        }
        Ok(crate::backend::WriteOutcome::Written)
    }

    fn estimator(&self) -> &dyn BufferEstimator {
        &self.estimator
    }
}

/// Session-level BlockingFifo backend for FrameSession/driver tests. Unlike the
/// inline `FakeBlockingFifo` in `output_model/blocking_fifo.rs` (which always
/// returns `Written`), this can be forced to return `WouldBlock` for the next N
/// writes via `block_next_writes`, exercising the branch the inline fake never
/// reaches. `max_points_per_chunk` is 128 so an emitted chunk is
/// `min(CHUNK_POINTS=512, 128) = 128` — proving both the fixed-chunk model and
/// the clamp without importing the private `CHUNK_POINTS`.
struct BlockingFifoTestBackend {
    connected: bool,
    dac_type: crate::device::DacType,
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
    resets: Arc<AtomicUsize>,
    shutter_open: Arc<AtomicBool>,
    block_next_writes: Arc<AtomicUsize>,
    estimator: SoftwareDecayEstimator,
}

impl BlockingFifoTestBackend {
    fn new() -> Self {
        Self {
            connected: false,
            dac_type: crate::device::DacType::Custom("BlockingFifoTest".into()),
            writes: Arc::new(Mutex::new(Vec::new())),
            resets: Arc::new(AtomicUsize::new(0)),
            shutter_open: Arc::new(AtomicBool::new(false)),
            block_next_writes: Arc::new(AtomicUsize::new(0)),
            estimator: SoftwareDecayEstimator::new(),
        }
    }
}

impl DacBackend for BlockingFifoTestBackend {
    fn dac_type(&self) -> crate::device::DacType {
        self.dac_type.clone()
    }
    fn caps(&self) -> &crate::device::DacCapabilities {
        static CAPS: crate::device::DacCapabilities = crate::device::DacCapabilities {
            pps_min: 1,
            pps_max: 100000,
            max_points_per_chunk: 128,
            output_model: crate::device::OutputModel::BlockingFifo,
        };
        &CAPS
    }
    fn connect(&mut self) -> DacResult<()> {
        self.connected = true;
        Ok(())
    }
    fn disconnect(&mut self) -> DacResult<()> {
        self.connected = false;
        Ok(())
    }
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn stop(&mut self) -> DacResult<()> {
        Ok(())
    }
    fn set_shutter(&mut self, open: bool) -> DacResult<()> {
        self.shutter_open.store(open, Ordering::SeqCst);
        Ok(())
    }
}

impl FifoBackend for BlockingFifoTestBackend {
    fn try_write_points(
        &mut self,
        _pps: u32,
        points: &[LaserPoint],
    ) -> DacResult<crate::backend::WriteOutcome> {
        let remaining = self.block_next_writes.load(Ordering::SeqCst);
        if remaining > 0 {
            self.block_next_writes
                .store(remaining - 1, Ordering::SeqCst);
            return Ok(crate::backend::WriteOutcome::WouldBlock);
        }
        self.writes.lock().unwrap().push(points.to_vec());
        Ok(crate::backend::WriteOutcome::Written)
    }

    fn estimator(&self) -> &dyn BufferEstimator {
        &self.estimator
    }

    fn reset_device_buffer(&mut self) -> DacResult<()> {
        self.resets.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// BlockingFifo backend that errors with a disconnect after `fail_after` writes,
/// used to drive the reconnect path end-to-end.
struct DisconnectAfterNBlockingFifoBackend {
    connected: bool,
    fail_after: usize,
    write_count: AtomicUsize,
    estimator: SoftwareDecayEstimator,
}

impl DisconnectAfterNBlockingFifoBackend {
    fn new(fail_after: usize) -> Self {
        Self {
            connected: false,
            fail_after,
            write_count: AtomicUsize::new(0),
            estimator: SoftwareDecayEstimator::new(),
        }
    }
}

impl DacBackend for DisconnectAfterNBlockingFifoBackend {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("ReconnectBlockingFifo".into())
    }
    fn caps(&self) -> &crate::device::DacCapabilities {
        static CAPS: crate::device::DacCapabilities = crate::device::DacCapabilities {
            pps_min: 1,
            pps_max: 100000,
            max_points_per_chunk: 128,
            output_model: crate::device::OutputModel::BlockingFifo,
        };
        &CAPS
    }
    fn connect(&mut self) -> DacResult<()> {
        self.connected = true;
        Ok(())
    }
    fn disconnect(&mut self) -> DacResult<()> {
        self.connected = false;
        Ok(())
    }
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn stop(&mut self) -> DacResult<()> {
        Ok(())
    }
    fn set_shutter(&mut self, _: bool) -> DacResult<()> {
        Ok(())
    }
}

impl FifoBackend for DisconnectAfterNBlockingFifoBackend {
    fn try_write_points(
        &mut self,
        _pps: u32,
        _points: &[LaserPoint],
    ) -> DacResult<crate::backend::WriteOutcome> {
        let count = self.write_count.fetch_add(1, Ordering::SeqCst);
        if count >= self.fail_after {
            self.connected = false;
            Err(crate::error::Error::disconnected("simulated disconnect"))
        } else {
            Ok(crate::backend::WriteOutcome::Written)
        }
    }

    fn estimator(&self) -> &dyn BufferEstimator {
        &self.estimator
    }
}

/// The BlockingFifo backend a reconnect resolves to. Holds shared `writes` and
/// `resets` Arcs so the test can observe the post-reconnect ring clear (driven
/// through the adapter's `on_reconnect` rising-edge path).
struct ReconnectBlockingFifoBackend {
    connected: bool,
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
    resets: Arc<AtomicUsize>,
    estimator: SoftwareDecayEstimator,
}

impl ReconnectBlockingFifoBackend {
    fn new(writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>, resets: Arc<AtomicUsize>) -> Self {
        Self {
            connected: false,
            writes,
            resets,
            estimator: SoftwareDecayEstimator::new(),
        }
    }
}

impl DacBackend for ReconnectBlockingFifoBackend {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("ReconnectBlockingFifo".into())
    }
    fn caps(&self) -> &crate::device::DacCapabilities {
        static CAPS: crate::device::DacCapabilities = crate::device::DacCapabilities {
            pps_min: 1,
            pps_max: 100000,
            max_points_per_chunk: 128,
            output_model: crate::device::OutputModel::BlockingFifo,
        };
        &CAPS
    }
    fn connect(&mut self) -> DacResult<()> {
        self.connected = true;
        Ok(())
    }
    fn disconnect(&mut self) -> DacResult<()> {
        self.connected = false;
        Ok(())
    }
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn stop(&mut self) -> DacResult<()> {
        Ok(())
    }
    fn set_shutter(&mut self, _: bool) -> DacResult<()> {
        Ok(())
    }
}

impl FifoBackend for ReconnectBlockingFifoBackend {
    fn try_write_points(
        &mut self,
        _pps: u32,
        points: &[LaserPoint],
    ) -> DacResult<crate::backend::WriteOutcome> {
        self.writes.lock().unwrap().push(points.to_vec());
        Ok(crate::backend::WriteOutcome::Written)
    }

    fn estimator(&self) -> &dyn BufferEstimator {
        &self.estimator
    }

    fn reset_device_buffer(&mut self) -> DacResult<()> {
        self.resets.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct ReconnectBlockingFifoDiscoverer {
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
    resets: Arc<AtomicUsize>,
}

impl crate::discovery::Discoverer for ReconnectBlockingFifoDiscoverer {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("ReconnectBlockingFifo".into())
    }

    fn prefix(&self) -> &str {
        "reconnectblockingfifo"
    }

    fn scan(&mut self) -> Vec<crate::discovery::DiscoveredDevice> {
        let info = crate::discovery::DiscoveredDeviceInfo::new(
            crate::device::DacType::Custom("ReconnectBlockingFifo".into()),
            "reconnectblockingfifo:10.0.0.99",
            "Reconnect BlockingFifo",
        )
        .with_ip("10.0.0.99".parse().unwrap())
        .with_hardware_name("Reconnect BlockingFifo");
        vec![crate::discovery::DiscoveredDevice::new(info, Box::new(()))]
    }

    fn connect(&mut self, _opaque: Box<dyn std::any::Any + Send>) -> DacResult<BackendKind> {
        Ok(BackendKind::Fifo(Box::new(
            ReconnectBlockingFifoBackend::new(self.writes.clone(), self.resets.clone()),
        )))
    }
}

fn wait_for_writes(
    writes: &Arc<Mutex<Vec<Vec<LaserPoint>>>>,
    min_len: usize,
    timeout: std::time::Duration,
) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if writes.lock().unwrap().len() >= min_len {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!(
        "timed out waiting for {} writes, got {}",
        min_len,
        writes.lock().unwrap().len()
    );
}

fn wait_for_loop_activity_after(
    metrics: &FrameSessionMetrics,
    after: std::time::Instant,
    timeout: std::time::Duration,
) -> std::time::Instant {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if let Some(activity) = metrics.last_loop_activity() {
            if activity > after {
                return activity;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("timed out waiting for loop activity after {after:?}");
}

fn wait_for_write_success(
    metrics: &FrameSessionMetrics,
    timeout: std::time::Duration,
) -> std::time::Instant {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if let Some(write_success) = metrics.last_write_success() {
            return write_success;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("timed out waiting for write success");
}

fn wait_for_write_success_after(
    metrics: &FrameSessionMetrics,
    after: std::time::Instant,
    timeout: std::time::Duration,
) -> std::time::Instant {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if let Some(write_success) = metrics.last_write_success() {
            if write_success > after {
                return write_success;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("timed out waiting for write success after {after:?}");
}

fn encode_transition() -> TransitionFn {
    Box::new(
        |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
            TransitionPlan::Transition(vec![LaserPoint::blanked(from.x, to.x)])
        },
    )
}

fn is_encoded_frame_swap_transition(points: &[LaserPoint], from_x: f32, to_x: f32) -> bool {
    points.len() == 2
        && points[0].x == from_x
        && points[0].y == to_x
        && points[0].intensity == 0
        && points[1].x == to_x
        && points[1].intensity == 65535
}

fn is_transition_bearing_udp_chunk(points: &[LaserPoint]) -> bool {
    points.iter().any(|p| p.intensity == 0) && points.iter().any(|p| p.intensity != 0)
}

#[test]
fn test_frame_session_fifo_submit_frame_writes_points() {
    let backend = FifoTestBackend::new();
    let points_written = backend.points_written.clone();
    let backend_kind = BackendKind::Fifo(Box::new(backend));

    let config = FrameSessionConfig::new(30000).with_startup_blank(std::time::Duration::ZERO);
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![
        LaserPoint::new(0.0, 0.0, 65535, 0, 0, 65535),
        LaserPoint::new(1.0, 0.0, 0, 65535, 0, 65535),
    ]));

    // Give the scheduler time to process
    std::thread::sleep(std::time::Duration::from_millis(50));

    assert!(
        points_written.load(Ordering::SeqCst) > 0,
        "Should have written points"
    );

    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for FIFO frame session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_frame_swap_writes_frames() {
    let backend = FrameSwapTestBackend::new();
    let write_count = backend.write_count.clone();
    let last_frame_size = backend.last_frame_size.clone();
    let backend_kind = BackendKind::FrameSwap(Box::new(backend));

    let config = FrameSessionConfig::new(30000).with_startup_blank(std::time::Duration::ZERO);
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![
        LaserPoint::new(0.0, 0.0, 65535, 0, 0, 65535),
        LaserPoint::new(1.0, 0.0, 0, 65535, 0, 65535),
    ]));

    std::thread::sleep(std::time::Duration::from_millis(50));

    assert!(
        write_count.load(Ordering::SeqCst) > 0,
        "Should have written frames"
    );
    // Frame size = 8 transition + 2 base = 10 (with default transition)
    assert!(
        last_frame_size.load(Ordering::SeqCst) > 0,
        "Frame should have points"
    );

    session.control().stop().unwrap();
    let exit = session.join().unwrap();
    assert_eq!(exit, SessionExit::Stopped);
}

#[test]
fn test_frame_session_frame_swap_retries_same_inflight_frame_on_wouldblock() {
    let backend = RetryFrameSwapTestBackend::new();
    let writes = backend.writes.clone();
    let ready = backend.ready.clone();
    let block_next_writes = backend.block_next_writes.clone();
    let backend_kind = BackendKind::FrameSwap(Box::new(backend));

    let config = FrameSessionConfig::new(30_000)
        .with_transition_fn(encode_transition())
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO);
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));
    wait_for_writes(&writes, 1, std::time::Duration::from_millis(200));

    ready.store(false, Ordering::SeqCst);
    std::thread::sleep(std::time::Duration::from_millis(10));
    let before = writes.lock().unwrap().len();
    block_next_writes.store(1, Ordering::SeqCst);
    session.send_frame(Frame::new(vec![make_point(5.0, 0.0)]));
    ready.store(true, Ordering::SeqCst);
    wait_for_writes(&writes, before + 2, std::time::Duration::from_millis(200));

    let writes = writes.lock().unwrap();
    let first = &writes[before];
    let second = &writes[before + 1];
    assert_eq!(
        first, second,
        "inflight A→B frame should be retried verbatim"
    );
    assert!(
        is_encoded_frame_swap_transition(first, 1.0, 5.0),
        "expected encoded A→B frame, got {:?}",
        first
    );

    drop(writes);
    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for UDP-timed session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_frame_swap_inflight_frame_stays_sticky_until_accepted() {
    let backend = RetryFrameSwapTestBackend::new();
    let writes = backend.writes.clone();
    let ready = backend.ready.clone();
    let block_next_writes = backend.block_next_writes.clone();
    let not_ready = backend.not_ready.clone();
    let backend_kind = BackendKind::FrameSwap(Box::new(backend));

    let config = FrameSessionConfig::new(30_000)
        .with_transition_fn(encode_transition())
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO);
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));
    wait_for_writes(&writes, 1, std::time::Duration::from_millis(200));

    // Not ready once, so no write is under way any more.
    ready.store(false, Ordering::SeqCst);
    let polls = not_ready.load(Ordering::SeqCst);
    while not_ready.load(Ordering::SeqCst) == polls {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let before = writes.lock().unwrap().len();
    // Refused until frame C is handed over, however long that takes.
    block_next_writes.store(usize::MAX, Ordering::SeqCst);
    session.send_frame(Frame::new(vec![make_point(5.0, 0.0)]));
    ready.store(true, Ordering::SeqCst);
    wait_for_writes(&writes, before + 2, std::time::Duration::from_secs(10));
    session.send_frame(Frame::new(vec![make_point(9.0, 0.0)]));
    let refused = writes.lock().unwrap().len();
    block_next_writes.store(0, Ordering::SeqCst);
    wait_for_writes(&writes, refused + 3, std::time::Duration::from_secs(10));

    let writes = writes.lock().unwrap();
    let is_a_to_b = |write: &[LaserPoint]| is_encoded_frame_swap_transition(write, 1.0, 5.0);
    let attempts = writes[before..]
        .iter()
        .take_while(|write| is_a_to_b(write))
        .count();
    assert!(
        attempts >= 2,
        "expected sticky A→B frame, got {:?}",
        &writes[before..]
    );
    let next = &writes[before + attempts];
    assert!(
        is_encoded_frame_swap_transition(next, 5.0, 9.0),
        "expected B→C after A→B was accepted, got {:?}",
        next
    );

    drop(writes);
    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for UDP-timed session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_udp_timed_retries_same_transition_chunk_on_wouldblock() {
    let backend = RetryUdpTimedTestBackend::new();
    let writes = backend.writes.clone();
    let block_next_visible_writes = backend.block_next_visible_writes.clone();
    let backend_kind = BackendKind::Fifo(Box::new(backend));

    let config = FrameSessionConfig::new(1_000)
        .with_transition_fn(encode_transition())
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO);
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));
    wait_for_writes(&writes, 1, std::time::Duration::from_millis(200));

    let before = writes.lock().unwrap().len();
    block_next_visible_writes.store(1, Ordering::SeqCst);
    session.send_frame(Frame::new(vec![make_point(5.0, 0.0)]));
    wait_for_writes(&writes, before + 8, std::time::Duration::from_millis(400));

    let writes = writes.lock().unwrap();
    let retry_idx = writes[before..]
        .windows(2)
        .position(|window| window[0] == window[1] && is_transition_bearing_udp_chunk(&window[0]))
        .unwrap_or_else(|| {
            panic!(
                "expected a retried transition-bearing UDP chunk, got {:?}",
                &writes[before..]
            )
        });
    let first = &writes[before + retry_idx];
    assert!(
        is_transition_bearing_udp_chunk(first),
        "expected a transition-bearing UDP chunk, got {:?}",
        first
    );
    if before + retry_idx + 2 < writes.len() {
        assert_ne!(
            first,
            &writes[before + retry_idx + 2],
            "retry should preserve one specific chunk, not collapse the whole output into a constant pattern"
        );
    }

    drop(writes);
    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for UDP-timed session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_fifo_output_filter_skips_keepalives_and_sees_color_delay() {
    let backend = RetryUdpTimedTestBackend::new();
    let writes = backend.writes.clone();
    let backend_kind = BackendKind::Fifo(Box::new(backend));
    let (filter, observations) = RecordingFilter::new();

    let config = FrameSessionConfig::new(1_000)
        .with_transition_fn(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
            TransitionPlan::Transition(vec![])
        }))
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::from_micros(1))
        .with_output_filter(Box::new(filter));
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.control().arm().unwrap();
    wait_for_writes(&writes, 1, std::time::Duration::from_millis(200));
    assert_eq!(
        observations.calls.load(Ordering::SeqCst),
        0,
        "pre-first-frame FIFO keepalives must not invoke the output filter"
    );

    session.send_frame(Frame::new(vec![
        LaserPoint::new(0.0, 0.0, 100, 200, 300, 400),
        LaserPoint::new(0.5, 0.0, 500, 600, 700, 800),
        LaserPoint::new(1.0, 0.0, 900, 1000, 1100, 1200),
    ]));
    wait_for_filter_calls(&observations, 1, std::time::Duration::from_millis(200));

    let call = observations.invocations.lock().unwrap()[0].clone();
    assert_eq!(call.ctx.kind, PresentedSliceKind::FifoChunk);
    assert!(!call.ctx.is_cyclic);
    assert_eq!(call.points.len(), 3);
    assert_eq!(call.points[0].r, 0);
    assert_eq!(call.points[0].g, 0);
    assert_eq!(call.points[0].b, 0);
    assert_eq!(call.points[0].intensity, 0);
    assert_eq!(call.points[1].r, 100);
    assert_eq!(call.points[1].g, 200);
    assert_eq!(call.points[1].b, 300);
    assert_eq!(call.points[1].intensity, 400);
    assert_eq!(call.points[2].r, 500);
    assert_eq!(call.points[2].g, 600);
    assert_eq!(call.points[2].b, 700);
    assert_eq!(call.points[2].intensity, 800);
    assert!(
        writes.lock().unwrap().contains(&call.points),
        "backend should receive the same filtered FIFO chunk"
    );

    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for UDP-timed session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_frame_swap_output_filter_sees_post_clamp_cyclic_frame() {
    let backend = FrameSwapTestBackend::new_with_capacity(3);
    let writes = backend.writes.clone();
    let write_count = backend.write_count.clone();
    let backend_kind = BackendKind::FrameSwap(Box::new(backend));
    let (filter, observations) = RecordingFilter::with_intensity_tag(1234);

    let config = FrameSessionConfig::new(30_000)
        .with_transition_fn(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
            TransitionPlan::Transition(vec![
                LaserPoint::blanked(10.0, 0.0),
                LaserPoint::blanked(20.0, 0.0),
            ])
        }))
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO)
        .with_output_filter(Box::new(filter));
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));
    wait_for_filter_calls(&observations, 1, std::time::Duration::from_millis(200));

    let before_writes = write_count.load(Ordering::SeqCst);
    session.send_frame(Frame::new(vec![
        make_point(30.0, 0.0),
        make_point(40.0, 0.0),
    ]));
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    let call = loop {
        if let Some(call) = observations
            .invocations
            .lock()
            .unwrap()
            .iter()
            .find(|call| call.points.len() == 3 && call.points[1].x == 30.0)
            .cloned()
        {
            break call;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for the clamped A->B frame"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    while write_count.load(Ordering::SeqCst) <= before_writes {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    assert_eq!(call.ctx.kind, PresentedSliceKind::FrameSwapFrame);
    assert!(call.ctx.is_cyclic);
    assert_eq!(call.points.len(), 3);
    assert_eq!(
        call.points[0].x, 20.0,
        "clamp should trim the first transition point"
    );
    assert_eq!(call.points[1].x, 30.0);
    assert_eq!(call.points[2].x, 40.0);
    assert!(call.points.iter().all(|point| point.intensity == 1234));
    assert!(
        writes.lock().unwrap().contains(&call.points),
        "backend should receive the filtered frame-swap buffer verbatim"
    );

    session.control().stop().unwrap();
    session.join().unwrap();
}

#[test]
fn test_frame_session_output_filter_resets_on_arm_and_disarm_and_sees_blanking() {
    let backend = FrameSwapTestBackend::new();
    let backend_kind = BackendKind::FrameSwap(Box::new(backend));
    let (filter, observations) = RecordingFilter::new();

    let config = FrameSessionConfig::new(1_000)
        .with_transition_fn(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
            TransitionPlan::Transition(vec![])
        }))
        .with_startup_blank(std::time::Duration::from_millis(2))
        .with_color_delay(std::time::Duration::ZERO)
        .with_output_filter(Box::new(filter));
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.send_frame(Frame::new(vec![
        make_point(1.0, 0.0),
        make_point(2.0, 0.0),
        make_point(3.0, 0.0),
    ]));
    wait_for_filter_calls(&observations, 1, std::time::Duration::from_millis(200));
    assert_eq!(
        observations.resets.lock().unwrap().as_slice(),
        &[OutputResetReason::SessionStart]
    );

    let before_arm = observations.calls.load(Ordering::SeqCst);
    session.control().arm().unwrap();
    wait_for_filter_reset(
        &observations,
        OutputResetReason::Arm,
        std::time::Duration::from_millis(200),
    );
    let armed_deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    let armed = loop {
        if let Some(call) = observations
            .invocations
            .lock()
            .unwrap()
            .iter()
            .skip(before_arm)
            .find(|call| {
                call.points.len() >= 3
                    && call.points[0].intensity == 0
                    && call.points[1].intensity == 0
                    && call.points[2].intensity != 0
            })
            .cloned()
        {
            break call;
        }
        assert!(
            std::time::Instant::now() < armed_deadline,
            "timed out waiting for post-arm startup blanking output"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    assert_eq!(armed.points[0].intensity, 0);
    assert_eq!(armed.points[1].intensity, 0);
    assert_eq!(armed.points[2].intensity, 65535);

    let before_disarm = observations.calls.load(Ordering::SeqCst);
    session.control().disarm().unwrap();
    wait_for_filter_reset(
        &observations,
        OutputResetReason::Disarm,
        std::time::Duration::from_millis(200),
    );
    let disarmed_deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    let disarmed = loop {
        if let Some(call) = observations
            .invocations
            .lock()
            .unwrap()
            .iter()
            .skip(before_disarm)
            .find(|call| call.points.iter().all(|point| point.intensity == 0))
            .cloned()
        {
            break call;
        }
        assert!(
            std::time::Instant::now() < disarmed_deadline,
            "timed out waiting for disarmed blank output"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    assert!(disarmed.points.iter().all(|point| point.intensity == 0));

    let before_rearm = observations.calls.load(Ordering::SeqCst);
    session.control().arm().unwrap();
    let rearmed_deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    let rearmed = loop {
        if let Some(call) = observations
            .invocations
            .lock()
            .unwrap()
            .iter()
            .skip(before_rearm)
            .find(|call| {
                call.points.len() >= 3
                    && call.points[0].intensity == 0
                    && call.points[1].intensity == 0
                    && call.points[2].intensity != 0
            })
            .cloned()
        {
            break call;
        }
        assert!(
            std::time::Instant::now() < rearmed_deadline,
            "timed out waiting for post-rearm startup blanking output"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    assert_eq!(rearmed.points[0].intensity, 0);
    assert_eq!(rearmed.points[1].intensity, 0);
    assert_eq!(rearmed.points[2].intensity, 65535);
    assert_eq!(
        observations.resets.lock().unwrap().as_slice(),
        &[
            OutputResetReason::SessionStart,
            OutputResetReason::Arm,
            OutputResetReason::Disarm,
            OutputResetReason::Arm,
        ]
    );

    session.control().stop().unwrap();
    session.join().unwrap();
}

#[test]
fn test_frame_session_frame_swap_output_filter_not_rerun_for_retry() {
    let backend = RetryFrameSwapTestBackend::new();
    let writes = backend.writes.clone();
    let ready = backend.ready.clone();
    let block_next_writes = backend.block_next_writes.clone();
    let backend_kind = BackendKind::FrameSwap(Box::new(backend));
    let (filter, observations) = RecordingFilter::new();

    let config = FrameSessionConfig::new(30_000)
        .with_transition_fn(encode_transition())
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO)
        .with_output_filter(Box::new(filter));
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));
    wait_for_writes(&writes, 1, std::time::Duration::from_millis(200));
    wait_for_filter_calls(&observations, 1, std::time::Duration::from_millis(200));

    ready.store(false, Ordering::SeqCst);
    std::thread::sleep(std::time::Duration::from_millis(10));
    let before_writes = writes.lock().unwrap().len();
    block_next_writes.store(1, Ordering::SeqCst);
    session.send_frame(Frame::new(vec![make_point(5.0, 0.0)]));
    ready.store(true, Ordering::SeqCst);
    wait_for_writes(
        &writes,
        before_writes + 2,
        std::time::Duration::from_millis(200),
    );

    let retried_frame = {
        let writes = writes.lock().unwrap();
        writes[before_writes].clone()
    };
    assert_eq!(
        observations
            .invocations
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.points == retried_frame)
            .count(),
        1,
        "retrying the same frame-swap write must not rerun the filter for that frame"
    );

    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for frame-swap session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_fifo_output_filter_not_rerun_for_inner_retry() {
    let backend = RetryFifoTestBackend::new();
    let writes = backend.writes.clone();
    let block_next_visible_writes = backend.block_next_visible_writes.clone();
    let backend_kind = BackendKind::Fifo(Box::new(backend));
    let (filter, observations) = StampingFilter::new();

    let config = FrameSessionConfig::new(1_000)
        .with_transition_fn(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
            TransitionPlan::Transition(vec![])
        }))
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO)
        .with_output_filter(Box::new(filter));
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.control().arm().unwrap();
    block_next_visible_writes.store(1, Ordering::SeqCst);
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));
    wait_for_filter_calls(&observations, 1, std::time::Duration::from_millis(200));

    let retried_chunk = observations.invocations.lock().unwrap()[0].points.clone();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    while std::time::Instant::now() < deadline {
        let duplicated = writes
            .lock()
            .unwrap()
            .iter()
            .filter(|write| **write == retried_chunk)
            .count();
        if duplicated >= 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(
        writes
            .lock()
            .unwrap()
            .iter()
            .filter(|write| **write == retried_chunk)
            .count()
            >= 2,
        "expected the same stamped FIFO chunk to be written twice after WouldBlock"
    );

    let stamp = retried_chunk[0].intensity;
    assert_eq!(
        observations
            .invocations
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.points[0].intensity == stamp)
            .count(),
        1,
        "inner WouldBlock retry must reuse the already-filtered FIFO chunk"
    );
    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for FIFO session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_arm_disarm() {
    let backend = FifoTestBackend::new();
    let shutter = backend.shutter_open.clone();
    let backend_kind = BackendKind::Fifo(Box::new(backend));

    let config = FrameSessionConfig::new(30000);
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    assert!(!session.control().is_armed());

    session.control().arm().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(shutter.load(Ordering::SeqCst));

    session.control().disarm().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(!shutter.load(Ordering::SeqCst));

    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for arm/disarm session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_stop() {
    let backend = FifoTestBackend::new();
    let backend_kind = BackendKind::Fifo(Box::new(backend));

    let config = FrameSessionConfig::new(30000);
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.control().stop().unwrap();
    let exit = session.join().unwrap();
    assert_eq!(exit, SessionExit::Stopped);
}

#[test]
fn test_frame_session_metrics_available_and_disconnect_after_stop() {
    let backend = FifoTestBackend::new();
    let backend_kind = BackendKind::Fifo(Box::new(backend));
    let config = FrameSessionConfig::new(30_000);
    let session = FrameSession::start(backend_kind, config, None).unwrap();
    let metrics = session.metrics();

    assert!(metrics.connected());
    assert!(metrics.last_loop_activity().is_some());
    let write_success = wait_for_write_success(&metrics, std::time::Duration::from_millis(200));
    assert!(write_success <= metrics.last_write_success().unwrap());

    session.control().stop().unwrap();
    session.join().unwrap();

    assert!(!metrics.connected());
}

#[test]
fn test_frame_session_fifo_metrics_advance_while_sleeping_with_healthy_buffer() {
    let backend = FifoTestBackend::new();
    let backend_kind = BackendKind::Fifo(Box::new(backend));
    let config = FrameSessionConfig::new(30).with_startup_blank(std::time::Duration::ZERO);
    let session = FrameSession::start(backend_kind, config, None).unwrap();
    let metrics = session.metrics();

    let first_write = wait_for_write_success(&metrics, std::time::Duration::from_millis(200));
    let later_activity =
        wait_for_loop_activity_after(&metrics, first_write, std::time::Duration::from_millis(200));

    assert!(later_activity > first_write);

    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for FIFO session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_udp_timed_metrics_advance_while_retrying_same_chunk() {
    let backend = RetryUdpTimedTestBackend::new();
    let writes = backend.writes.clone();
    let block_next_writes = backend.block_next_writes.clone();
    let backend_kind = BackendKind::Fifo(Box::new(backend));

    let config = FrameSessionConfig::new(1_000)
        .with_transition_fn(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
            TransitionPlan::Transition(vec![])
        }))
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO);
    let session = FrameSession::start(backend_kind, config, None).unwrap();
    let metrics = session.metrics();

    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));
    let baseline_write = wait_for_write_success(&metrics, std::time::Duration::from_millis(200));
    let before_writes = writes.lock().unwrap().len();
    let before_activity = metrics.last_loop_activity().unwrap();

    block_next_writes.store(20, Ordering::SeqCst);
    wait_for_writes(
        &writes,
        before_writes + 2,
        std::time::Duration::from_millis(200),
    );

    assert!(
        metrics.last_loop_activity().unwrap() > before_activity,
        "loop activity should advance while retrying a WouldBlock UDP chunk"
    );
    assert_eq!(
        metrics.last_write_success(),
        Some(baseline_write),
        "write-success timestamp must not advance on WouldBlock retries"
    );

    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for UDP-timed session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_frame_swap_metrics_advance_while_waiting_for_readiness() {
    let backend = RetryFrameSwapTestBackend::new();
    let ready = backend.ready.clone();
    let backend_kind = BackendKind::FrameSwap(Box::new(backend));
    let config = FrameSessionConfig::new(30_000).with_startup_blank(std::time::Duration::ZERO);
    ready.store(false, Ordering::SeqCst);

    let session = FrameSession::start(backend_kind, config, None).unwrap();
    let metrics = session.metrics();
    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));

    let before = metrics.last_loop_activity().unwrap();
    let after =
        wait_for_loop_activity_after(&metrics, before, std::time::Duration::from_millis(200));

    assert!(after > before);
    assert_eq!(metrics.last_write_success(), None);

    session.control().stop().unwrap();
    session.join().unwrap();
}

#[test]
fn test_frame_session_metrics_write_success_only_advances_on_successful_write() {
    let backend = RetryFrameSwapTestBackend::new();
    let writes = backend.writes.clone();
    let ready = backend.ready.clone();
    let block_next_writes = backend.block_next_writes.clone();
    let backend_kind = BackendKind::FrameSwap(Box::new(backend));

    let config = FrameSessionConfig::new(30_000)
        .with_transition_fn(encode_transition())
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO);
    let session = FrameSession::start(backend_kind, config, None).unwrap();
    let metrics = session.metrics();

    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));
    let first_write = wait_for_write_success(&metrics, std::time::Duration::from_millis(200));
    assert!(first_write <= metrics.last_write_success().unwrap());

    ready.store(false, Ordering::SeqCst);
    std::thread::sleep(std::time::Duration::from_millis(10));
    let baseline_write = metrics.last_write_success().unwrap();
    let before_writes = writes.lock().unwrap().len();
    block_next_writes.store(3, Ordering::SeqCst);
    session.send_frame(Frame::new(vec![make_point(5.0, 0.0)]));
    ready.store(true, Ordering::SeqCst);

    wait_for_writes(
        &writes,
        before_writes + 2,
        std::time::Duration::from_millis(200),
    );
    assert_eq!(
        metrics.last_write_success(),
        Some(baseline_write),
        "WouldBlock retries must not look like successful writes"
    );

    let next_write = wait_for_write_success_after(
        &metrics,
        baseline_write,
        std::time::Duration::from_millis(200),
    );
    assert!(next_write > baseline_write);

    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for frame-swap session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_blocking_fifo_writes_fixed_chunk_when_armed() {
    let backend = BlockingFifoTestBackend::new();
    let writes = backend.writes.clone();
    let backend_kind = BackendKind::Fifo(Box::new(backend));

    let config = FrameSessionConfig::new(30_000)
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO);
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.control().arm().unwrap();
    // A ~300-point frame is larger than the 128 max-chunk, so every emitted
    // chunk must be the fixed CHUNK size clamped to max_points_per_chunk (128),
    // not an estimator-derived trickle.
    session.send_frame(Frame::new(
        (0..300)
            .map(|i| make_point(i as f32 * 0.001, 0.0))
            .collect(),
    ));
    wait_for_writes(&writes, 1, std::time::Duration::from_millis(500));

    let recorded = writes.lock().unwrap().clone();
    for chunk in &recorded {
        assert_eq!(
            chunk.len(),
            128,
            "every blocking write is the fixed chunk clamped to max_points_per_chunk (128), not an estimator trickle"
        );
    }

    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for BlockingFifo session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_blocking_fifo_no_writes_while_disarmed() {
    let backend = BlockingFifoTestBackend::new();
    let writes = backend.writes.clone();
    let shutter = backend.shutter_open.clone();
    let backend_kind = BackendKind::Fifo(Box::new(backend));

    let config = FrameSessionConfig::new(30_000)
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO);
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    // Never armed: a frame is available but the disarmed BlockingFifo must not
    // write (a blocking write to a disabled device would wedge).
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(
        writes.lock().unwrap().is_empty(),
        "disarmed BlockingFifo must issue no writes"
    );
    assert!(
        !shutter.load(Ordering::SeqCst),
        "shutter stays closed while disarmed"
    );

    // Arm → writes resume.
    session.control().arm().unwrap();
    wait_for_writes(&writes, 1, std::time::Duration::from_millis(500));

    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for BlockingFifo session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_blocking_fifo_arm_disarm_clears_ring_on_each_rearm() {
    let backend = BlockingFifoTestBackend::new();
    let writes = backend.writes.clone();
    let resets = backend.resets.clone();
    let shutter = backend.shutter_open.clone();
    let backend_kind = BackendKind::Fifo(Box::new(backend));

    let config = FrameSessionConfig::new(30_000)
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO);
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));
    session.control().arm().unwrap();
    wait_for_writes(&writes, 1, std::time::Duration::from_millis(500));

    // Rising arm edge cleared the ring exactly once (a write only happens after
    // the clear, and nothing re-clears while continuously armed).
    assert!(shutter.load(Ordering::SeqCst), "shutter open once armed");
    assert_eq!(
        resets.load(Ordering::SeqCst),
        1,
        "ring cleared once on the first rising arm edge"
    );

    // Disarm: shutter closes and writes stop advancing.
    session.control().disarm().unwrap();
    let disarm_deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while shutter.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < disarm_deadline,
            "timed out waiting for disarm to close the shutter"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let writes_at_disarm = writes.lock().unwrap().len();
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(
        writes.lock().unwrap().len(),
        writes_at_disarm,
        "no writes advance while disarmed"
    );
    assert_eq!(
        resets.load(Ordering::SeqCst),
        1,
        "disarm itself does not clear the ring"
    );

    // Re-arm: a second ring clear on the new rising edge.
    session.control().arm().unwrap();
    let rearm_deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while resets.load(Ordering::SeqCst) < 2 {
        assert!(
            std::time::Instant::now() < rearm_deadline,
            "timed out waiting for the re-arm ring clear"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(
        resets.load(Ordering::SeqCst),
        2,
        "exactly one clear per rising arm edge, driven end-to-end"
    );

    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for BlockingFifo session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_blocking_fifo_output_filter_applied() {
    let backend = BlockingFifoTestBackend::new();
    let writes = backend.writes.clone();
    let backend_kind = BackendKind::Fifo(Box::new(backend));
    let (filter, observations) = RecordingFilter::new();

    let config = FrameSessionConfig::new(30_000)
        .with_transition_fn(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
            TransitionPlan::Transition(vec![])
        }))
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::from_micros(1))
        .with_output_filter(Box::new(filter));
    let session = FrameSession::start(backend_kind, config, None).unwrap();

    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![
        make_point(0.0, 0.0),
        make_point(0.5, 0.0),
        make_point(1.0, 0.0),
    ]));
    wait_for_filter_calls(&observations, 1, std::time::Duration::from_millis(500));

    let call = observations.invocations.lock().unwrap()[0].clone();
    assert_eq!(call.ctx.kind, PresentedSliceKind::FifoChunk);
    assert!(!call.ctx.is_cyclic);

    // The backend must receive the exact filtered chunk (filter not bypassed on
    // the BlockingFifo write path).
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while !writes.lock().unwrap().contains(&call.points) {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for the filtered chunk to be written"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for BlockingFifo session, got {exit:?}"
    );
}

#[test]
fn test_frame_session_blocking_fifo_metrics_write_success_only_on_write() {
    let backend = BlockingFifoTestBackend::new();
    let block_next_writes = backend.block_next_writes.clone();
    let backend_kind = BackendKind::Fifo(Box::new(backend));

    let config = FrameSessionConfig::new(30_000)
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO);
    let session = FrameSession::start(backend_kind, config, None).unwrap();
    let metrics = session.metrics();

    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));
    wait_for_write_success(&metrics, std::time::Duration::from_millis(500));

    // Disarm: the loop idles (marking activity) but records no writes.
    session.control().disarm().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let baseline = metrics.last_write_success().unwrap();
    let before_idle = metrics.last_loop_activity().unwrap();
    let after_idle =
        wait_for_loop_activity_after(&metrics, before_idle, std::time::Duration::from_millis(500));
    assert!(
        after_idle > before_idle,
        "disarmed idle marks loop activity"
    );
    assert_eq!(
        metrics.last_write_success(),
        Some(baseline),
        "write-success must not advance while disarmed/idle"
    );

    // Re-arm with every write forced to WouldBlock: the loop stays live (100µs
    // backoff marks activity) but no write completes, so write-success stays
    // frozen. This covers the WouldBlock branch the always-Written inline fake
    // never reaches.
    block_next_writes.store(1_000_000, Ordering::SeqCst);
    session.control().arm().unwrap();
    let before_block = metrics.last_loop_activity().unwrap();
    let after_block = wait_for_loop_activity_after(
        &metrics,
        before_block,
        std::time::Duration::from_millis(500),
    );
    assert!(
        after_block > before_block,
        "WouldBlock retry still marks loop activity"
    );
    assert_eq!(
        metrics.last_write_success(),
        Some(baseline),
        "WouldBlock retries must not advance write-success"
    );

    session.control().stop().unwrap();
    let exit = session.join();
    assert!(
        matches!(
            exit,
            Ok(SessionExit::Stopped) | Err(crate::error::Error::Stopped)
        ),
        "expected clean stop for BlockingFifo session, got {exit:?}"
    );
}

#[test]
fn test_color_delay_line_carries_across_chunks() {
    use super::ColorDelayLine;

    let mut delay_line = ColorDelayLine::new(1);

    // First chunk: [A, B, C]
    let mut chunk1 = vec![
        LaserPoint::new(0.0, 0.0, 100, 200, 300, 400),
        LaserPoint::new(1.0, 0.0, 500, 600, 700, 800),
        LaserPoint::new(2.0, 0.0, 900, 1000, 1100, 1200),
    ];
    delay_line.apply(&mut chunk1);

    // First point blanked (no prior), rest shifted by 1
    assert_eq!(chunk1[0].r, 0);
    assert_eq!(chunk1[1].r, 100);
    assert_eq!(chunk1[2].r, 500);

    // Second chunk: [D, E] — first point should get C's colors (carried over)
    let mut chunk2 = vec![
        LaserPoint::new(3.0, 0.0, 1300, 1400, 1500, 1600),
        LaserPoint::new(4.0, 0.0, 1700, 1800, 1900, 2000),
    ];
    delay_line.apply(&mut chunk2);

    // First point gets C's original colors (900, 1000, 1100, 1200) — NOT blanked!
    assert_eq!(chunk2[0].r, 900);
    assert_eq!(chunk2[0].g, 1000);
    assert_eq!(chunk2[0].b, 1100);
    assert_eq!(chunk2[0].intensity, 1200);
    // Second point gets D's original colors
    assert_eq!(chunk2[1].r, 1300);

    // XY unchanged
    assert_eq!(chunk2[0].x, 3.0);
    assert_eq!(chunk2[1].x, 4.0);
}

#[test]
fn test_color_delay_line_zero_delay_is_noop() {
    use super::ColorDelayLine;

    let mut delay_line = ColorDelayLine::new(0);
    let mut points = vec![LaserPoint::new(0.0, 0.0, 100, 200, 300, 400)];
    delay_line.apply(&mut points);

    assert_eq!(points[0].r, 100);
    assert_eq!(points[0].g, 200);
}

#[test]
fn test_engine_empty_transition_result() {
    let mut engine = make_engine_no_transition();
    let frame = make_frame(vec![make_point(1.0, 0.0), make_point(2.0, 0.0)]);
    engine.set_pending(frame);

    let mut buffer = vec![LaserPoint::default(); 4];
    engine.fill_chunk(&mut buffer, 4, 30_000);
    // No transition points, just frame cycling: 1, 2, 1, 2
    assert_eq!(buffer[0].x, 1.0);
    assert_eq!(buffer[1].x, 2.0);
    assert_eq!(buffer[2].x, 1.0);
    assert_eq!(buffer[3].x, 2.0);
}

// =========================================================================
// Frame-swap padding invariants
// =========================================================================
//
// Hardware frame-swap DACs loop a fixed-size frame buffer. Two tempting
// strategies for filling remaining capacity are WRONG:
//
//   1. Cycling [transition | frame] to fill capacity reintroduces a
//      frame.last → transition.start galvo jump inside the hardware loop.
//   2. Padding short frames with held blank points collapses brightness
//      because the content duty cycle shrinks to content_len / capacity.
//
// The correct rule: compose_hardware_frame returns exactly
// transition_len + frame_len points. The hardware loops at that natural
// length.

#[test]
fn test_compose_hardware_frame_natural_length_no_padding() {
    // A 5-point frame with a 2-point transition should produce exactly 7
    // points — not padded to any larger capacity.
    let mut engine = make_engine(); // 2-point transition
    let frame = make_frame(vec![
        make_point(0.0, 0.0),
        make_point(0.2, 0.0),
        make_point(0.4, 0.0),
        make_point(0.6, 0.0),
        make_point(0.8, 0.0),
    ]);
    engine.set_pending(frame);

    let composed = engine.compose_hardware_frame(30_000);
    // Self-loop: transition(last→first) + frame = 2 + 5 = 7
    assert_eq!(
        composed.len(),
        7,
        "frame should be at natural length, not padded"
    );
}

#[test]
fn test_compose_hardware_frame_content_not_cycled() {
    // Verify that frame points appear exactly once — no cycling to fill
    // capacity. If the composed frame were cycled, we'd see frame points
    // repeating beyond position [transition_len + frame_len].
    let mut engine = PresentationEngine::new(Box::new(
        |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
            TransitionPlan::Transition(vec![LaserPoint::blanked(from.x, to.x)])
        },
    ));
    let frame = make_frame(vec![
        make_point(1.0, 0.0),
        make_point(2.0, 0.0),
        make_point(3.0, 0.0),
    ]);
    engine.set_pending(frame);

    let composed = engine.compose_hardware_frame(30_000);
    // 1 transition + 3 frame = 4 total, no more
    assert_eq!(composed.len(), 4);
    // Frame content appears exactly once
    assert_eq!(composed[1].x, 1.0);
    assert_eq!(composed[2].x, 2.0);
    assert_eq!(composed[3].x, 3.0);
}

#[test]
fn test_compose_hardware_frame_short_frame_preserves_duty_cycle() {
    // A 2-point frame must NOT be padded with blank points. Every
    // non-transition point should carry the authored intensity.
    let mut engine = make_engine(); // 2-point transition
    let frame = make_frame(vec![make_point(0.5, 0.0), make_point(-0.5, 0.0)]);
    engine.set_pending(frame);

    let composed = engine.compose_hardware_frame(30_000);
    // 2 transition (blanked) + 2 frame (lit) = 4 total
    assert_eq!(composed.len(), 4, "no extra padding points");

    // Transition points are blanked
    assert_eq!(composed[0].intensity, 0);
    assert_eq!(composed[1].intensity, 0);
    // Frame points preserve full intensity
    assert_eq!(composed[2].intensity, 65535);
    assert_eq!(composed[3].intensity, 65535);
    // Content duty cycle = 2/4 = 50%, not collapsed by padding
}

#[test]
fn test_compose_hardware_frame_a_to_b_no_cycling_artifact() {
    // After A→B transition, the composed frame must be [transition(A→B) | B].
    // If it were cycled to fill capacity, cycling back to transition.start
    // would produce a B.last → A.last galvo jump (the "from" of the transition).
    let mut engine = PresentationEngine::new(Box::new(
        |from: &LaserPoint, to: &LaserPoint, _context: &TransitionContext| {
            // Encode from/to into transition so we can verify no repetition
            TransitionPlan::Transition(vec![
                LaserPoint::blanked(from.x, from.y),
                LaserPoint::blanked(to.x, to.y),
            ])
        },
    ));

    let frame_a = make_frame(vec![make_point(-1.0, 0.0)]);
    engine.set_pending(frame_a);
    let _ = engine.compose_hardware_frame(30_000); // promote A

    let frame_b = make_frame(vec![make_point(1.0, 0.0), make_point(1.0, 1.0)]);
    engine.set_pending(frame_b);
    let composed = engine.compose_hardware_frame(30_000);

    // Expected: [trans_from(-1,0), trans_to(1,0), B(1,0), B(1,1)] = 4 points
    assert_eq!(composed.len(), 4, "no cycling beyond transition + frame");
    // Last point is B.last
    assert_eq!(composed[3].x, 1.0);
    assert_eq!(composed[3].y, 1.0);
    // If cycled, there would be a 5th point jumping back to trans_from(-1,0).
    // The length assertion above proves this doesn't happen.
}

// =========================================================================
// Reconnect-related tests
// =========================================================================

#[test]
fn test_frame_session_output_filter_resets_on_reconnect_and_replays_last_frame() {
    use crate::config::ReconnectConfig;
    use crate::device::{DacInfo, DacType};
    use crate::stream::Dac;

    let reconnect_writes = Arc::new(Mutex::new(Vec::new()));
    let reconnect_writes_factory = reconnect_writes.clone();
    let initial_backend = DisconnectAfterNFrameSwapBackend::new(1);
    let info = DacInfo {
        id: "filterreconnectframeswap:10.0.0.77".to_string(),
        name: "Filter Reconnect FrameSwap".to_string(),
        kind: DacType::Custom("FilterReconnectFrameSwap".to_string()),
        caps: initial_backend.caps().clone(),
    };
    let device = Dac::new(info, BackendKind::FrameSwap(Box::new(initial_backend)))
        .with_discovery_factory(move || {
            let mut discovery =
                crate::discovery::DacDiscovery::new(crate::device::EnabledDacTypes::none());
            discovery.register(Box::new(FilterReconnectFrameSwapDiscoverer {
                writes: reconnect_writes_factory.clone(),
            }));
            discovery
        });

    let (filter, observations) = RecordingFilter::new();
    let config = FrameSessionConfig::new(1_000)
        .with_transition_fn(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
            TransitionPlan::Transition(vec![])
        }))
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO)
        .with_output_filter(Box::new(filter))
        .with_reconnect(
            ReconnectConfig::new()
                .max_retries(3)
                .backoff(std::time::Duration::from_millis(20)),
        );

    let (session, _info) = device.start_frame_session(config).unwrap();
    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0), make_point(2.0, 0.0)]));

    wait_for_filter_reset(
        &observations,
        OutputResetReason::Reconnect,
        std::time::Duration::from_millis(500),
    );
    wait_for_filter_calls(&observations, 2, std::time::Duration::from_millis(500));

    let resets = observations.resets.lock().unwrap().clone();
    assert_eq!(resets[0], OutputResetReason::SessionStart);
    assert!(resets.contains(&OutputResetReason::Arm));
    assert!(resets.contains(&OutputResetReason::Reconnect));

    let invocations = observations.invocations.lock().unwrap().clone();
    let first = &invocations[0].points;
    assert!(
        invocations[1..].iter().any(|call| call.points == *first),
        "replayed last frame should flow through the filter again after reconnect"
    );
    assert!(
        !reconnect_writes.lock().unwrap().is_empty(),
        "reconnected backend should receive replayed output"
    );

    drop(session);
}

#[test]
fn test_frame_session_metrics_advance_during_reconnect_backoff() {
    use crate::config::ReconnectConfig;
    use crate::device::{DacInfo, DacType};
    use crate::stream::Dac;

    let reconnect_writes = Arc::new(Mutex::new(Vec::new()));
    let reconnect_writes_factory = reconnect_writes.clone();
    let empty_scans_remaining = Arc::new(AtomicUsize::new(3));
    let empty_scans_remaining_factory = empty_scans_remaining.clone();
    let initial_backend = DisconnectAfterNFrameSwapBackend::new(0);
    let info = DacInfo {
        id: "delayedreconnectframeswap:10.0.0.88".to_string(),
        name: "Delayed Reconnect FrameSwap".to_string(),
        kind: DacType::Custom("DelayedReconnectFrameSwap".to_string()),
        caps: initial_backend.caps().clone(),
    };
    let device = Dac::new(info, BackendKind::FrameSwap(Box::new(initial_backend)))
        .with_discovery_factory(move || {
            let mut discovery =
                crate::discovery::DacDiscovery::new(crate::device::EnabledDacTypes::none());
            discovery.register(Box::new(DelayedReconnectFrameSwapDiscoverer {
                writes: reconnect_writes_factory.clone(),
                empty_scans_remaining: empty_scans_remaining_factory.clone(),
            }));
            discovery
        });

    let config = FrameSessionConfig::new(1_000)
        .with_transition_fn(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
            TransitionPlan::Transition(vec![])
        }))
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO)
        .with_reconnect(
            ReconnectConfig::new()
                .max_retries(10)
                .backoff(std::time::Duration::from_millis(20)),
        );

    let (session, _info) = device.start_frame_session(config).unwrap();
    let metrics = session.metrics();
    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));

    let disconnect_deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    while metrics.connected() {
        assert!(
            std::time::Instant::now() < disconnect_deadline,
            "timed out waiting for reconnect state"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    let before = metrics.last_loop_activity().unwrap();
    let progress_deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    loop {
        let activity = metrics.last_loop_activity().unwrap();
        if activity > before {
            break;
        }
        assert!(
            !metrics.connected(),
            "reconnect should still be in progress while checking liveness"
        );
        assert!(
            std::time::Instant::now() < progress_deadline,
            "timed out waiting for reconnect liveness progress"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    drop(session);
}

#[test]
fn test_frame_session_blocking_fifo_reconnect_clears_ring() {
    use crate::config::ReconnectConfig;
    use crate::device::{DacInfo, DacType};
    use crate::stream::Dac;

    let reconnect_writes = Arc::new(Mutex::new(Vec::new()));
    let reconnect_resets = Arc::new(AtomicUsize::new(0));
    let writes_factory = reconnect_writes.clone();
    let resets_factory = reconnect_resets.clone();

    // Initial backend disconnects after its first write, forcing a reconnect.
    let initial_backend = DisconnectAfterNBlockingFifoBackend::new(1);
    let info = DacInfo {
        id: "reconnectblockingfifo:10.0.0.99".to_string(),
        name: "Reconnect BlockingFifo".to_string(),
        kind: DacType::Custom("ReconnectBlockingFifo".to_string()),
        caps: initial_backend.caps().clone(),
    };
    let device = Dac::new(info, BackendKind::Fifo(Box::new(initial_backend)))
        .with_discovery_factory(move || {
            let mut discovery =
                crate::discovery::DacDiscovery::new(crate::device::EnabledDacTypes::none());
            discovery.register(Box::new(ReconnectBlockingFifoDiscoverer {
                writes: writes_factory.clone(),
                resets: resets_factory.clone(),
            }));
            discovery
        });

    let config = FrameSessionConfig::new(30_000)
        .with_transition_fn(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
            TransitionPlan::Transition(vec![])
        }))
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO)
        .with_reconnect(
            ReconnectConfig::new()
                .max_retries(5)
                .backoff(std::time::Duration::from_millis(20)),
        );

    let (session, _info) = device.start_frame_session(config).unwrap();
    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0), make_point(2.0, 0.0)]));

    // After reconnect, the adapter's `on_reconnect` forces the armed edge to
    // re-fire, so the next armed step clears the ring on the reconnected backend
    // and then resumes writing. Both are observed on the shared Arcs.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1000);
    loop {
        let cleared = reconnect_resets.load(Ordering::SeqCst) >= 1;
        let wrote = !reconnect_writes.lock().unwrap().is_empty();
        if cleared && wrote {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for post-reconnect ring clear + write (resets={}, writes={})",
            reconnect_resets.load(Ordering::SeqCst),
            reconnect_writes.lock().unwrap().len()
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    assert!(
        reconnect_resets.load(Ordering::SeqCst) >= 1,
        "ring must be cleared through the on_reconnect rising-edge path after reconnect"
    );
    assert!(
        !reconnect_writes.lock().unwrap().is_empty(),
        "reconnected BlockingFifo backend should receive writes"
    );

    drop(session);
}

/// Discoverer that hands back a FIFO backend with a *different* output model
/// (NetworkFifo) than the original device (BlockingFifo) but a fully
/// compatible PPS range — used to prove the frame session rejects an
/// output-model swap on reconnect instead of silently re-pacing through the
/// old adapter.
struct ModelSwapDiscoverer;

impl crate::discovery::Discoverer for ModelSwapDiscoverer {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("ModelSwapFifo".into())
    }

    fn prefix(&self) -> &str {
        "modelswapfifo"
    }

    fn scan(&mut self) -> Vec<crate::discovery::DiscoveredDevice> {
        let info = crate::discovery::DiscoveredDeviceInfo::new(
            crate::device::DacType::Custom("ModelSwapFifo".into()),
            "modelswapfifo:10.0.0.101",
            "Model Swap Fifo",
        );
        vec![crate::discovery::DiscoveredDevice::new(info, Box::new(()))]
    }

    fn connect(&mut self, _opaque: Box<dyn std::any::Any + Send>) -> DacResult<BackendKind> {
        // FifoTestBackend exposes NetworkFifo caps with pps range
        // [1000, 100000] — compatible PPS, incompatible output model.
        Ok(BackendKind::Fifo(Box::new(FifoTestBackend::new())))
    }
}

#[test]
fn test_frame_session_rejects_output_model_swap_on_reconnect() {
    use crate::config::ReconnectConfig;
    use crate::device::{DacInfo, DacType};
    use crate::stream::Dac;

    // Initial BlockingFifo backend disconnects after its first write, forcing
    // a reconnect to the ModelSwapDiscoverer replacement.
    let initial_backend = DisconnectAfterNBlockingFifoBackend::new(1);
    let info = DacInfo {
        id: "modelswapfifo:10.0.0.101".to_string(),
        name: "Model Swap Fifo".to_string(),
        kind: DacType::Custom("ModelSwapFifo".to_string()),
        caps: initial_backend.caps().clone(),
    };
    let device = Dac::new(info, BackendKind::Fifo(Box::new(initial_backend)))
        .with_discovery_factory(move || {
            let mut discovery =
                crate::discovery::DacDiscovery::new(crate::device::EnabledDacTypes::none());
            discovery.register(Box::new(ModelSwapDiscoverer));
            discovery
        });

    let config = FrameSessionConfig::new(30_000)
        .with_transition_fn(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
            TransitionPlan::Transition(vec![])
        }))
        .with_startup_blank(std::time::Duration::ZERO)
        .with_color_delay(std::time::Duration::ZERO)
        .with_reconnect(
            ReconnectConfig::new()
                .max_retries(3)
                .backoff(std::time::Duration::from_millis(20)),
        );

    let (session, _info) = device.start_frame_session(config).unwrap();
    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(1.0, 0.0)]));

    // The replacement's PPS range covers the 30 kpps config, so the only
    // reason to reject it is the output-model change - same terminal
    // IncompatibleDevice exit as every other rejected swap.
    let exit = session.join().unwrap();
    assert_eq!(
        exit,
        SessionExit::IncompatibleDevice,
        "a FIFO replacement with a different OutputModel must be rejected even \
         when its PPS range is compatible"
    );
}

#[test]
fn test_engine_reset_clears_state() {
    use super::engine::PresentationEngine;

    let mut engine = PresentationEngine::new(default_transition());

    // Set a frame and advance cursor
    let frame = Frame::new(vec![make_point(1.0, 0.0), make_point(2.0, 0.0)]);
    engine.set_pending(frame);

    let mut buffer = vec![LaserPoint::default(); 3];
    engine.fill_chunk(&mut buffer, 3, 30_000);

    // Engine should have state now
    assert!(engine.current_base.is_some());

    // Reset should clear everything
    engine.reset();
    assert!(engine.current_base.is_none());
    assert!(engine.pending_base.is_none());

    // After reset, fill_chunk should return blanks at origin
    let mut buffer2 = vec![LaserPoint::default(); 2];
    let n = engine.fill_chunk(&mut buffer2, 2, 30_000);
    assert_eq!(n, 2);
    assert_eq!(buffer2[0].r, 0);
    assert_eq!(buffer2[0].g, 0);
}

#[test]
fn test_engine_reset_then_replay_frame() {
    use super::engine::PresentationEngine;

    let mut engine = PresentationEngine::new(Box::new(|_: &LaserPoint, _: &LaserPoint, _| {
        TransitionPlan::Transition(vec![])
    }));

    // Play a frame
    let frame = Frame::new(vec![make_point(1.0, 0.0)]);
    engine.set_pending(frame.clone());
    let mut buffer = vec![LaserPoint::default(); 2];
    engine.fill_chunk(&mut buffer, 2, 30_000);

    // Reset then replay same frame
    engine.reset();
    engine.set_pending(frame);

    let mut buffer2 = vec![LaserPoint::default(); 2];
    let n = engine.fill_chunk(&mut buffer2, 2, 30_000);
    assert_eq!(n, 2);
    assert_eq!(buffer2[0].x, 1.0);
}

#[test]
fn test_color_delay_reset_clears_carry() {
    use super::engine::ColorDelayLine;

    let mut delay = ColorDelayLine::new(3);

    // Apply some points so carry buffer has non-zero values
    let mut points = vec![
        LaserPoint::new(0.0, 0.0, 65535, 0, 0, 65535),
        LaserPoint::new(0.1, 0.0, 32000, 0, 0, 32000),
        LaserPoint::new(0.2, 0.0, 16000, 0, 0, 16000),
    ];
    delay.apply(&mut points);

    // Carry buffer should now have color values from the chunk
    // Reset should clear it back to zeros
    delay.reset();

    // Apply new points — first 3 should get zero colors from the reset carry
    let mut points2 = vec![
        LaserPoint::new(0.0, 0.0, 65535, 0, 0, 65535),
        LaserPoint::new(0.1, 0.0, 65535, 0, 0, 65535),
        LaserPoint::new(0.2, 0.0, 65535, 0, 0, 65535),
    ];
    delay.apply(&mut points2);

    // After reset, the first 3 points should have zero colors (from the zeroed carry)
    assert_eq!(points2[0].r, 0);
    assert_eq!(points2[0].intensity, 0);
    assert_eq!(points2[1].r, 0);
    assert_eq!(points2[2].r, 0);
}

#[test]
fn test_frame_session_config_with_reconnect() {
    let config = FrameSessionConfig::new(30_000)
        .with_reconnect(crate::config::ReconnectConfig::new().max_retries(3));

    assert!(config.reconnect().is_some());
    assert_eq!(config.reconnect().unwrap().max_retries, Some(3));
}

#[test]
fn test_frame_session_start_frame_session_rejects_invalid_pps_with_reconnect() {
    use crate::backend::BackendKind;
    use crate::device::{DacCapabilities, DacInfo, DacType, OutputModel};
    use crate::stream::Dac;

    // Create a Dac with reconnect target
    let caps = DacCapabilities {
        pps_min: 1000,
        pps_max: 100_000,
        max_points_per_chunk: 1000,
        output_model: OutputModel::NetworkFifo,
    };

    struct MinimalBackend {
        caps: DacCapabilities,
        connected: bool,
        estimator: SoftwareDecayEstimator,
    }
    impl crate::backend::DacBackend for MinimalBackend {
        fn dac_type(&self) -> DacType {
            DacType::Custom("Test".into())
        }
        fn caps(&self) -> &DacCapabilities {
            &self.caps
        }
        fn connect(&mut self) -> crate::backend::Result<()> {
            self.connected = true;
            Ok(())
        }
        fn disconnect(&mut self) -> crate::backend::Result<()> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            self.connected
        }
        fn stop(&mut self) -> crate::backend::Result<()> {
            Ok(())
        }
        fn set_shutter(&mut self, _: bool) -> crate::backend::Result<()> {
            Ok(())
        }
    }
    impl crate::backend::FifoBackend for MinimalBackend {
        fn try_write_points(
            &mut self,
            _: u32,
            _: &[LaserPoint],
        ) -> crate::backend::Result<crate::backend::WriteOutcome> {
            Ok(crate::backend::WriteOutcome::Written)
        }
        fn estimator(&self) -> &dyn BufferEstimator {
            &self.estimator
        }
    }

    let backend = MinimalBackend {
        caps: caps.clone(),
        connected: false,
        estimator: SoftwareDecayEstimator::new(),
    };
    let info = DacInfo::new("test", "Test", DacType::Custom("Test".into()), caps);
    let mut device = Dac::new(info, BackendKind::Fifo(Box::new(backend)));
    device.reconnect_target = Some(crate::reconnect::ReconnectTarget {
        device_id: "test".to_string(),
        discovery_factory: None,
    });

    // PPS 500 is below pps_min=1000 — should be rejected even with reconnect
    let config = FrameSessionConfig::new(500).with_reconnect(crate::config::ReconnectConfig::new());
    let result = device.start_frame_session(config);
    assert!(result.is_err());
}

// =========================================================================
// ColorDelayLine::resize tests
// =========================================================================

#[test]
fn test_color_delay_line_resize_grow() {
    // Start with delay=1, apply a chunk, then grow to delay=3.
    // After resize, the carry buffer should be padded with black at the front
    // and the new delay should be applied.
    let mut cdl = ColorDelayLine::new(1);

    // Apply a 3-point chunk so carry holds the last 1 color = (3,3,3,3)
    let mut points = vec![
        LaserPoint::new(0.0, 0.0, 1, 1, 1, 1),
        LaserPoint::new(0.0, 0.0, 2, 2, 2, 2),
        LaserPoint::new(0.0, 0.0, 3, 3, 3, 3),
    ];
    cdl.apply(&mut points);

    // Grow to delay=3
    cdl.resize(3);
    assert_eq!(cdl.delay(), 3);

    // Apply another 3-point chunk with known colors
    let mut points2 = vec![
        LaserPoint::new(0.0, 0.0, 10, 10, 10, 10),
        LaserPoint::new(0.0, 0.0, 20, 20, 20, 20),
        LaserPoint::new(0.0, 0.0, 30, 30, 30, 30),
    ];
    cdl.apply(&mut points2);

    // With delay=3, the first 3 points should get the carry buffer colors.
    // Carry after resize(3) = [(0,0,0,0), (0,0,0,0), (3,3,3,3)]
    // So point0 gets (0,0,0,0), point1 gets (0,0,0,0), point2 gets (3,3,3,3)
    assert_eq!(
        (
            points2[0].r,
            points2[0].g,
            points2[0].b,
            points2[0].intensity
        ),
        (0, 0, 0, 0)
    );
    assert_eq!(
        (
            points2[1].r,
            points2[1].g,
            points2[1].b,
            points2[1].intensity
        ),
        (0, 0, 0, 0)
    );
    assert_eq!(
        (
            points2[2].r,
            points2[2].g,
            points2[2].b,
            points2[2].intensity
        ),
        (3, 3, 3, 3)
    );
}

#[test]
fn test_color_delay_line_resize_shrink() {
    // Start with delay=3, apply a chunk, then shrink to delay=1.
    let mut cdl = ColorDelayLine::new(3);

    let mut points = vec![
        LaserPoint::new(0.0, 0.0, 1, 1, 1, 1),
        LaserPoint::new(0.0, 0.0, 2, 2, 2, 2),
        LaserPoint::new(0.0, 0.0, 3, 3, 3, 3),
        LaserPoint::new(0.0, 0.0, 4, 4, 4, 4),
    ];
    cdl.apply(&mut points);
    // carry = [(2,2,2,2), (3,3,3,3), (4,4,4,4)]

    // Shrink to delay=1 — keep only the most recent 1 entry = (4,4,4,4)
    cdl.resize(1);
    assert_eq!(cdl.delay(), 1);

    let mut points2 = vec![
        LaserPoint::new(0.0, 0.0, 10, 10, 10, 10),
        LaserPoint::new(0.0, 0.0, 20, 20, 20, 20),
    ];
    cdl.apply(&mut points2);

    // With delay=1, point0 gets carry[0] = (4,4,4,4), point1 gets scratch[0] = (10,10,10,10)
    assert_eq!(
        (
            points2[0].r,
            points2[0].g,
            points2[0].b,
            points2[0].intensity
        ),
        (4, 4, 4, 4)
    );
    assert_eq!(
        (
            points2[1].r,
            points2[1].g,
            points2[1].b,
            points2[1].intensity
        ),
        (10, 10, 10, 10)
    );
}

#[test]
fn test_color_delay_line_resize_to_zero() {
    let mut cdl = ColorDelayLine::new(2);

    let mut points = vec![
        LaserPoint::new(0.0, 0.0, 1, 1, 1, 1),
        LaserPoint::new(0.0, 0.0, 2, 2, 2, 2),
        LaserPoint::new(0.0, 0.0, 3, 3, 3, 3),
    ];
    cdl.apply(&mut points);

    cdl.resize(0);
    assert_eq!(cdl.delay(), 0);

    // With delay=0, apply should be a no-op — colors pass through unchanged
    let mut points2 = vec![
        LaserPoint::new(0.0, 0.0, 10, 10, 10, 10),
        LaserPoint::new(0.0, 0.0, 20, 20, 20, 20),
    ];
    cdl.apply(&mut points2);
    assert_eq!((points2[0].r, points2[0].g), (10, 10));
    assert_eq!((points2[1].r, points2[1].g), (20, 20));
}

#[test]
fn test_color_delay_line_resize_same_is_noop() {
    let mut cdl = ColorDelayLine::new(2);

    let mut points = vec![
        LaserPoint::new(0.0, 0.0, 1, 1, 1, 1),
        LaserPoint::new(0.0, 0.0, 2, 2, 2, 2),
        LaserPoint::new(0.0, 0.0, 3, 3, 3, 3),
    ];
    cdl.apply(&mut points);
    // carry = [(2,2,2,2), (3,3,3,3)]

    cdl.resize(2);

    let mut points2 = vec![
        LaserPoint::new(0.0, 0.0, 10, 10, 10, 10),
        LaserPoint::new(0.0, 0.0, 20, 20, 20, 20),
        LaserPoint::new(0.0, 0.0, 30, 30, 30, 30),
    ];
    cdl.apply(&mut points2);

    // delay=2 unchanged, point0 = carry[0] = (2,2,2,2), point1 = carry[1] = (3,3,3,3)
    assert_eq!(
        (
            points2[0].r,
            points2[0].g,
            points2[0].b,
            points2[0].intensity
        ),
        (2, 2, 2, 2)
    );
    assert_eq!(
        (
            points2[1].r,
            points2[1].g,
            points2[1].b,
            points2[1].intensity
        ),
        (3, 3, 3, 3)
    );
    assert_eq!(
        (
            points2[2].r,
            points2[2].g,
            points2[2].b,
            points2[2].intensity
        ),
        (10, 10, 10, 10)
    );
}

#[test]
fn test_color_delay_line_resize_from_zero() {
    let mut cdl = ColorDelayLine::new(0);

    // Apply with delay=0 — no-op
    let mut points = vec![LaserPoint::new(0.0, 0.0, 5, 5, 5, 5)];
    cdl.apply(&mut points);
    assert_eq!(points[0].r, 5);

    // Grow from 0 to 2
    cdl.resize(2);
    assert_eq!(cdl.delay(), 2);

    let mut points2 = vec![
        LaserPoint::new(0.0, 0.0, 10, 10, 10, 10),
        LaserPoint::new(0.0, 0.0, 20, 20, 20, 20),
        LaserPoint::new(0.0, 0.0, 30, 30, 30, 30),
    ];
    cdl.apply(&mut points2);

    // carry was empty, resize to 2 fills with black
    assert_eq!((points2[0].r, points2[0].g), (0, 0));
    assert_eq!((points2[1].r, points2[1].g), (0, 0));
    assert_eq!((points2[2].r, points2[2].g), (10, 10));
}

/// The delay is a property of the stream, not of how it is cut into chunks:
/// point `i` must carry the colour authored at `i - delay`, blacked out before
/// the stream starts. Chunk sizes straddle the delay in both directions — the
/// three regimes the carry state has to bridge.
#[test]
fn test_color_delay_line_shifts_stream_by_delay_regardless_of_chunking() {
    const DELAY: usize = 3;

    for chunk_sizes in [
        vec![1, 1, 1, 1, 1, 1, 1, 1],
        vec![2, 5, 1, 8],
        vec![3, 3, 3, 3],
        vec![16],
        vec![7, 2, 4, 1, 2],
    ] {
        let total: usize = chunk_sizes.iter().sum();
        // Distinct, non-zero authored colours so a misplaced one is visible.
        let authored: Vec<LaserPoint> = (0..total)
            .map(|i| {
                let c = (i + 1) as u16;
                LaserPoint::new(i as f32 * 0.01, 0.0, c, c * 2, c * 3, c * 4)
            })
            .collect();

        let mut cdl = ColorDelayLine::new(DELAY);
        let mut got: Vec<LaserPoint> = Vec::with_capacity(total);
        let mut offset = 0;
        for size in &chunk_sizes {
            let mut chunk = authored[offset..offset + size].to_vec();
            cdl.apply(&mut chunk);
            got.extend_from_slice(&chunk);
            offset += size;
        }

        for (i, point) in got.iter().enumerate() {
            // Positions are never delayed, only colours.
            assert_eq!(
                point.x, authored[i].x,
                "chunking {chunk_sizes:?}, point {i}"
            );

            let expected = if i < DELAY {
                (0, 0, 0, 0)
            } else {
                let src = &authored[i - DELAY];
                (src.r, src.g, src.b, src.intensity)
            };
            assert_eq!(
                (point.r, point.g, point.b, point.intensity),
                expected,
                "chunking {chunk_sizes:?}, point {i}"
            );
        }
    }
}

// =========================================================================
// driver::run with an injected virtual clock (audit finding #6)
//
// Realizes the injectable-`Clock` seam end-to-end: drives the shared
// `driver::run` loop with a virtual clock so its pacing sleeps advance
// deterministically with zero wall-clock delay. Targets a `BlockingFifo`
// backend on purpose: its pacing goes only through the clock-driven
// `sleep_*` helpers, never `sleep_until_precise`, whose deadlines come from
// the real `Instant::now()`.
// =========================================================================
mod driver_run_virtual_clock {
    use std::cell::Cell;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::backend::{BackendKind, DacBackend, FifoBackend, WriteOutcome};
    use crate::buffer_estimate::{BufferEstimator, SoftwareDecayEstimator};
    use crate::device::{DacCapabilities, DacInfo, DacType, OutputModel};
    use crate::error::{Error, Result as DacResult};
    use crate::point::LaserPoint;
    use crate::presentation::content_source::FifoContentSource;
    use crate::presentation::driver::{self, DriverInputs, SourceOwned};
    use crate::presentation::output_model::Clock;
    use crate::presentation::session::FrameSessionMetrics;
    use crate::session::{ControlMsg, SessionControl, SessionExit};

    /// A `Clock` whose `sleep` advances a shared virtual `now` instantly and
    /// tallies total virtual time slept. Its counters live behind `Arc` (unlike
    /// the crate-internal `FakeClock`) so the test can still observe them after
    /// the clock is boxed into `DriverInputs` and consumed by `driver::run`.
    struct SharedVirtualClock {
        now: Arc<Mutex<Instant>>,
        slept: Arc<Mutex<Duration>>,
    }

    impl Clock for SharedVirtualClock {
        fn now(&self) -> Instant {
            *self.now.lock().unwrap()
        }
        fn sleep(&self, dur: Duration) {
            *self.now.lock().unwrap() += dur;
            *self.slept.lock().unwrap() += dur;
        }
    }

    /// Minimal connected BlockingFifo backend: accepts writes, empty estimator.
    struct FakeBlockingBackend {
        caps: DacCapabilities,
        estimator: SoftwareDecayEstimator,
    }

    impl DacBackend for FakeBlockingBackend {
        fn dac_type(&self) -> DacType {
            DacType::Custom("FakeBlocking".into())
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

    impl FifoBackend for FakeBlockingBackend {
        fn try_write_points(
            &mut self,
            _pps: u32,
            _points: &[LaserPoint],
        ) -> DacResult<WriteOutcome> {
            Ok(WriteOutcome::Written)
        }
        fn estimator(&self) -> &dyn BufferEstimator {
            &self.estimator
        }
    }

    /// Fifo source that never produces content and reports `is_ended` after a
    /// fixed number of driver iterations, so `driver::run` terminates cleanly
    /// with `ProducerEnded`. (`is_ended` takes `&self`, so the poll counter uses
    /// a `Cell`.)
    struct EndAfter {
        polls: Cell<usize>,
        limit: usize,
        empty: Vec<LaserPoint>,
    }

    impl FifoContentSource for EndAfter {
        fn produce_chunk(&mut self, _target: usize, _pps: u32, _armed: bool) -> &[LaserPoint] {
            &self.empty
        }
        fn cached_slice(&self) -> Option<&[LaserPoint]> {
            None
        }
        fn commit_written(&mut self, _n: usize, _armed: bool) {}
        fn discard_cached(&mut self) {}
        fn reserve_buf(&mut self, _n: usize) {}
        fn on_reconnect(&mut self, _info: &DacInfo) {}
        fn is_ended(&self) -> bool {
            let n = self.polls.get() + 1;
            self.polls.set(n);
            n >= self.limit
        }
    }

    // ---------------------------------------------------------------------
    // Issue #49: bounded waits end in a disconnect, stop/disarm are honoured
    // within the bound, and `on_disconnect` receives the triggering error.
    // ---------------------------------------------------------------------

    use crate::backend::FrameSwapBackend;
    use crate::config::{IdlePolicy, ReconnectConfig};
    use crate::device::EnabledDacTypes;
    use crate::discovery::DacDiscovery;
    use crate::error::StallKind;
    use crate::presentation::content_source::FrameContentSource;
    use crate::presentation::engine::PresentationEngine;
    use crate::presentation::slice_pipeline::SlicePipeline;
    use crate::presentation::{Frame, TransitionPlan};
    use crate::reconnect::{ReconnectPolicy, ReconnectTarget};

    /// The LaserCube USB data-write bound at 30 kpps with the measured
    /// 768-sample ring and 64-sample packet: 2 x 832 / 30 000 s + 1 s.
    fn lasercube_bound_30k() -> Duration {
        Duration::from_secs_f64(2.0 * 832.0 / 30_000.0) + Duration::from_secs(1)
    }

    /// What a write on a wedged device does: blocks until the bound (advancing
    /// the shared virtual clock, running `during_block` meanwhile, as an
    /// application thread would), then fails the way the backend reports it.
    struct WedgedBlockingBackend {
        caps: DacCapabilities,
        estimator: SoftwareDecayEstimator,
        now: Arc<Mutex<Instant>>,
        bound: Duration,
        failure: Box<dyn Fn(Duration) -> Error + Send>,
        during_block: Box<dyn FnMut() + Send>,
        connected: bool,
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    impl DacBackend for WedgedBlockingBackend {
        fn dac_type(&self) -> DacType {
            DacType::Custom("Wedged".into())
        }
        fn caps(&self) -> &DacCapabilities {
            &self.caps
        }
        fn connect(&mut self) -> DacResult<()> {
            Ok(())
        }
        fn disconnect(&mut self) -> DacResult<()> {
            self.connected = false;
            Ok(())
        }
        fn is_connected(&self) -> bool {
            self.connected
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

    impl FifoBackend for WedgedBlockingBackend {
        fn try_write_points(
            &mut self,
            _pps: u32,
            _points: &[LaserPoint],
        ) -> DacResult<WriteOutcome> {
            self.events.lock().unwrap().push("write");
            (self.during_block)();
            *self.now.lock().unwrap() += self.bound;
            // Like the LaserCube backend: a timed-out stream is dropped, which
            // disables output and clears the ring.
            self.connected = false;
            self.events.lock().unwrap().push("dark");
            Err((self.failure)(self.bound))
        }
        fn estimator(&self) -> &dyn BufferEstimator {
            &self.estimator
        }
    }

    fn lasercube_write_timeout(bound: Duration) -> Error {
        Error::stalled(StallKind::WriteTimeout, bound, "LaserCube USB data write")
    }

    /// A reconnect policy that records every `on_disconnect` error and never
    /// reopens (no retries), so the session ends right after the callback.
    fn recording_policy() -> (ReconnectPolicy, Arc<Mutex<Vec<Error>>>) {
        let seen: Arc<Mutex<Vec<Error>>> = Arc::default();
        let seen_cb = seen.clone();
        let config = ReconnectConfig::new()
            .max_retries(0)
            .on_disconnect(move |e| seen_cb.lock().unwrap().push(e.duplicate()));
        let target = ReconnectTarget {
            device_id: "wedged:1".into(),
            discovery_factory: Some(Box::new(|| DacDiscovery::new(EnabledDacTypes::none()))),
        };
        (ReconnectPolicy::new(config, target), seen)
    }

    fn pipeline_with_frame(points: usize) -> SlicePipeline {
        let mut engine =
            PresentationEngine::new(Box::new(|_, _, _| TransitionPlan::Transition(Vec::new())));
        engine.set_frame_capacity(Some(4_095));
        let pts: Vec<LaserPoint> = (0..points)
            .map(|i| LaserPoint::new((i % 100) as f32 * 0.01, 0.0, 1000, 1000, 1000, 1000))
            .collect();
        engine.set_pending(Frame::new(pts));
        SlicePipeline::new(engine, Duration::ZERO, None, IdlePolicy::Blank, 0)
    }

    struct WedgedRun {
        exit: SessionExit,
        virtual_elapsed: Duration,
        disconnect_errors: Vec<Error>,
        events: Vec<&'static str>,
    }

    /// Run an armed BlockingFifo session against a wedged backend.
    fn run_wedged(
        failure: Box<dyn Fn(Duration) -> Error + Send>,
        during_block: impl Fn(&SessionControl) + Send + 'static,
    ) -> WedgedRun {
        let start = Instant::now();
        let now = Arc::new(Mutex::new(start));
        let clock = SharedVirtualClock {
            now: Arc::clone(&now),
            slept: Arc::new(Mutex::new(Duration::ZERO)),
        };
        let (tx, control_rx) = mpsc::channel::<ControlMsg>();
        let control = SessionControl::new(tx, Duration::ZERO, 30_000);
        control.arm().unwrap();
        let app_control = control.clone();
        let events = Arc::new(Mutex::new(Vec::new()));
        let backend = BackendKind::Fifo(Box::new(WedgedBlockingBackend {
            caps: DacCapabilities {
                pps_min: 1,
                pps_max: 35_000,
                max_points_per_chunk: 4096,
                output_model: OutputModel::BlockingFifo,
            },
            estimator: SoftwareDecayEstimator::new(),
            now: Arc::clone(&now),
            bound: lasercube_bound_30k(),
            failure,
            during_block: Box::new(move || during_block(&app_control)),
            connected: true,
            events: Arc::clone(&events),
        }));
        let (policy, seen) = recording_policy();
        let inputs = DriverInputs {
            backend,
            source: SourceOwned::Fifo(Box::new(pipeline_with_frame(600))),
            control,
            control_rx,
            metrics: FrameSessionMetrics::new(true),
            reconnect_policy: Some(policy),
            validator: Box::new(|_: &DacInfo, _: &BackendKind, _: u32| Ok(())),
            error_sink: Box::new(|_: Error| {}),
            target_buffer: Duration::from_millis(20),
            drain_timeout: Duration::ZERO,
            pending_frame: None,
            clock: Box::new(clock),
        };
        let exit = driver::run(inputs).expect("driver exits cleanly");
        let virtual_elapsed = *now.lock().unwrap() - start;
        let disconnect_errors = std::mem::take(&mut *seen.lock().unwrap());
        let events = events.lock().unwrap().clone();
        WedgedRun {
            exit,
            virtual_elapsed,
            disconnect_errors,
            events,
        }
    }

    /// Slack for the driver's own sleeps around the blocked write.
    const LOOP_SLACK: Duration = Duration::from_millis(50);

    #[test]
    fn wedged_lasercube_write_disconnects_within_the_bound() {
        let run = run_wedged(Box::new(lasercube_write_timeout), |_| {});
        assert_eq!(run.exit, SessionExit::Disconnected);
        assert!(
            run.virtual_elapsed <= lasercube_bound_30k() + LOOP_SLACK,
            "took {:?}",
            run.virtual_elapsed
        );
        assert_eq!(
            run.events.iter().filter(|e| **e == "write").count(),
            1,
            "nothing re-sent after the timed-out write: {:?}",
            run.events
        );
        assert_eq!(run.disconnect_errors.len(), 1);
        let stall = run.disconnect_errors[0].stall().expect("a StallError");
        assert_eq!(stall.kind(), StallKind::WriteTimeout);
    }

    #[test]
    fn stop_requested_during_a_wedged_write_is_honoured_within_the_bound() {
        let run = run_wedged(Box::new(lasercube_write_timeout), |c| {
            c.stop().unwrap();
        });
        assert_eq!(run.exit, SessionExit::Stopped);
        assert!(
            run.virtual_elapsed <= lasercube_bound_30k() + LOOP_SLACK,
            "took {:?}",
            run.virtual_elapsed
        );
    }

    #[test]
    fn disarm_requested_during_a_wedged_write_goes_dark_within_the_bound() {
        let run = run_wedged(Box::new(lasercube_write_timeout), |c| {
            c.disarm().unwrap();
        });
        assert!(
            run.virtual_elapsed <= lasercube_bound_30k() + LOOP_SLACK,
            "took {:?}",
            run.virtual_elapsed
        );
        let write = run.events.iter().position(|e| *e == "write").unwrap();
        let dark = run.events.iter().position(|e| *e == "dark").unwrap();
        assert!(dark > write, "device made dark when the bound tripped");
        assert!(
            !run.events[dark..].contains(&"open"),
            "nothing may re-open output after the disarm: {:?}",
            run.events
        );
        assert_eq!(run.events.iter().filter(|e| **e == "write").count(), 1);
    }

    /// Frame-swap backend that is never ready.
    struct NeverReadyFrameSwap {
        caps: DacCapabilities,
        connected: bool,
    }

    impl DacBackend for NeverReadyFrameSwap {
        fn dac_type(&self) -> DacType {
            DacType::Custom("NeverReady".into())
        }
        fn caps(&self) -> &DacCapabilities {
            &self.caps
        }
        fn connect(&mut self) -> DacResult<()> {
            Ok(())
        }
        fn disconnect(&mut self) -> DacResult<()> {
            self.connected = false;
            Ok(())
        }
        fn is_connected(&self) -> bool {
            self.connected
        }
        fn stop(&mut self) -> DacResult<()> {
            Ok(())
        }
        fn set_shutter(&mut self, _open: bool) -> DacResult<()> {
            Ok(())
        }
    }

    impl FrameSwapBackend for NeverReadyFrameSwap {
        fn frame_capacity(&self) -> usize {
            4_095
        }
        fn is_ready_for_frame(&mut self) -> bool {
            false
        }
        fn write_frame(&mut self, _pps: u32, _points: &[LaserPoint]) -> DacResult<WriteOutcome> {
            Ok(WriteOutcome::WouldBlock)
        }
    }

    fn run_never_ready_frame_swap() -> Vec<Error> {
        let clock = SharedVirtualClock {
            now: Arc::new(Mutex::new(Instant::now())),
            slept: Arc::new(Mutex::new(Duration::ZERO)),
        };
        let (tx, control_rx) = mpsc::channel::<ControlMsg>();
        let control = SessionControl::new(tx, Duration::ZERO, 30_000);
        control.arm().unwrap();
        let backend = BackendKind::FrameSwap(Box::new(NeverReadyFrameSwap {
            caps: DacCapabilities {
                pps_min: 7,
                pps_max: 65_535,
                max_points_per_chunk: 4_095,
                output_model: OutputModel::UsbFrameSwap,
            },
            connected: true,
        }));
        let (policy, seen) = recording_policy();
        let source: Box<dyn FrameContentSource> = Box::new(pipeline_with_frame(600));
        let inputs = DriverInputs {
            backend,
            source: SourceOwned::Frame(source),
            control,
            control_rx,
            metrics: FrameSessionMetrics::new(true),
            reconnect_policy: Some(policy),
            validator: Box::new(|_: &DacInfo, _: &BackendKind, _: u32| Ok(())),
            error_sink: Box::new(|_: Error| {}),
            target_buffer: Duration::from_millis(20),
            drain_timeout: Duration::ZERO,
            pending_frame: None,
            clock: Box::new(clock),
        };
        let exit = driver::run(inputs).expect("driver exits cleanly");
        assert_eq!(exit, SessionExit::Disconnected);
        let errors = std::mem::take(&mut *seen.lock().unwrap());
        errors
    }

    #[test]
    fn on_disconnect_receives_distinguishable_triggering_errors() {
        // Write timeout (LaserCube USB data endpoint stopped draining).
        let timeout = run_wedged(Box::new(lasercube_write_timeout), |_| {}).disconnect_errors;
        // Stall ceiling (frame-swap device never ready).
        let stall = run_never_ready_frame_swap();
        // Fatal USB error (cable pulled), as the LaserCube backend maps
        // `rusb::Error::NoDevice`.
        let fatal = run_wedged(
            Box::new(|_| {
                Error::disconnected(
                    "USB device error: No such device (it may have been disconnected)",
                )
            }),
            |_| {},
        )
        .disconnect_errors;

        assert_eq!((timeout.len(), stall.len(), fatal.len()), (1, 1, 1));
        let (timeout, stall, fatal) = (&timeout[0], &stall[0], &fatal[0]);

        assert_eq!(
            timeout.stall().map(|s| s.kind()),
            Some(StallKind::WriteTimeout),
            "{timeout}"
        );
        assert_eq!(
            stall.stall().map(|s| s.kind()),
            Some(StallKind::FrameReadyStall),
            "{stall}"
        );
        assert!(
            fatal.stall().is_none() && fatal.is_disconnected(),
            "{fatal}"
        );
        assert!(
            fatal.to_string().contains("No such device"),
            "the real error text reaches on_disconnect, not a placeholder: {fatal}"
        );
        assert!(!timeout.is_disconnected() && !stall.is_disconnected());
    }

    #[test]
    fn driver_run_paces_deterministically_under_virtual_clock() {
        const IDLE_STEPS: usize = 3;
        // BlockingFifo idles disarmed via `sleep_with_control_check(IDLE_SLEEP)`;
        // IDLE_SLEEP is 2ms, so each idle iteration advances the virtual clock
        // by exactly 2ms.
        const IDLE_SLEEP: Duration = Duration::from_millis(2);

        let now = Arc::new(Mutex::new(Instant::now()));
        let slept = Arc::new(Mutex::new(Duration::ZERO));
        let clock = SharedVirtualClock {
            now: Arc::clone(&now),
            slept: Arc::clone(&slept),
        };

        let backend = BackendKind::Fifo(Box::new(FakeBlockingBackend {
            caps: DacCapabilities {
                pps_min: 1,
                pps_max: 35_000,
                max_points_per_chunk: 4096,
                output_model: OutputModel::BlockingFifo,
            },
            estimator: SoftwareDecayEstimator::new(),
        }));

        let source = SourceOwned::Fifo(Box::new(EndAfter {
            polls: Cell::new(0),
            limit: IDLE_STEPS,
            empty: Vec::new(),
        }));

        let (tx, control_rx) = mpsc::channel::<ControlMsg>();
        let control = SessionControl::new(tx, Duration::ZERO, 30_000); // disarmed by default
        let metrics = FrameSessionMetrics::new(true);

        let inputs = DriverInputs {
            backend,
            source,
            control,
            control_rx,
            metrics,
            reconnect_policy: None,
            validator: Box::new(|_: &DacInfo, _: &BackendKind, _: u32| Ok(())),
            error_sink: Box::new(|_: Error| {}),
            target_buffer: Duration::from_millis(20),
            drain_timeout: Duration::ZERO,
            pending_frame: None,
            clock: Box::new(clock),
        };

        let wall_start = Instant::now();
        let exit = driver::run(inputs).expect("driver::run should exit cleanly");
        let wall_elapsed = wall_start.elapsed();

        assert_eq!(
            exit,
            SessionExit::ProducerEnded,
            "source ended, so the driver should drain-and-blank then exit"
        );
        // The seam is realized: the loop's pacing ran entirely on virtual time.
        assert_eq!(
            *slept.lock().unwrap(),
            IDLE_SLEEP * IDLE_STEPS as u32,
            "each of the {IDLE_STEPS} idle iterations must advance the virtual \
             clock by exactly one IDLE_SLEEP"
        );
        // And it cost effectively no real wall-clock time (no real sleeps).
        assert!(
            wall_elapsed < Duration::from_millis(500),
            "virtual-clock pacing must not block on the real clock, took {wall_elapsed:?}"
        );
    }
}

/// Connected when `start` looks, gone when the scheduler thread does, as a
/// network or audio thread of the backend can make it.
struct GoneAtFirstLookBackend {
    connected: AtomicBool,
    /// Tells the test that the scheduler thread looks, and waits for its answer.
    first_look: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    writes: Arc<Mutex<Vec<Vec<LaserPoint>>>>,
    estimator: SoftwareDecayEstimator,
}

impl DacBackend for GoneAtFirstLookBackend {
    fn dac_type(&self) -> crate::device::DacType {
        crate::device::DacType::Custom("ReconnectBlockingFifo".into())
    }
    fn caps(&self) -> &crate::device::DacCapabilities {
        static CAPS: crate::device::DacCapabilities = crate::device::DacCapabilities {
            pps_min: 1,
            pps_max: 100000,
            max_points_per_chunk: 128,
            output_model: crate::device::OutputModel::BlockingFifo,
        };
        &CAPS
    }
    fn connect(&mut self) -> DacResult<()> {
        self.connected.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn disconnect(&mut self) -> DacResult<()> {
        self.connected.store(false, Ordering::SeqCst);
        Ok(())
    }
    fn is_connected(&self) -> bool {
        if std::thread::current().name() == Some("laser-frame-scheduler") {
            if let Some((looks, go_on)) = self.first_look.lock().unwrap().take() {
                looks.send(()).unwrap();
                let _ = go_on.recv();
                self.connected.store(false, Ordering::SeqCst);
            }
        }
        self.connected.load(Ordering::SeqCst)
    }
    fn stop(&mut self) -> DacResult<()> {
        Ok(())
    }
    fn set_shutter(&mut self, _: bool) -> DacResult<()> {
        Ok(())
    }
}

impl FifoBackend for GoneAtFirstLookBackend {
    fn try_write_points(
        &mut self,
        _pps: u32,
        points: &[LaserPoint],
    ) -> DacResult<crate::backend::WriteOutcome> {
        self.writes.lock().unwrap().push(points.to_vec());
        Ok(crate::backend::WriteOutcome::Written)
    }

    fn estimator(&self) -> &dyn BufferEstimator {
        &self.estimator
    }
}

type Writes = Arc<Mutex<Vec<Vec<LaserPoint>>>>;

/// Starts a session whose backend is gone when the scheduler thread first
/// looks, and arms it just before.
fn start_gone_at_first_look(config: FrameSessionConfig) -> (FrameSession, Writes) {
    use crate::device::{DacInfo, DacType};

    let (looks, is_looking) = mpsc::channel();
    let (go_on, wait) = mpsc::channel();
    let writes: Writes = Arc::default();
    let backend = GoneAtFirstLookBackend {
        connected: false.into(),
        first_look: Mutex::new(Some((looks, wait))),
        writes: writes.clone(),
        estimator: SoftwareDecayEstimator::new(),
    };
    let info = DacInfo {
        id: "reconnectblockingfifo:10.0.0.99".to_string(),
        name: "Reconnect BlockingFifo".to_string(),
        kind: DacType::Custom("ReconnectBlockingFifo".to_string()),
        caps: backend.caps().clone(),
    };
    let writes_of_replacement = writes.clone();
    let device = crate::stream::Dac::new(info, BackendKind::Fifo(Box::new(backend)))
        .with_discovery_factory(move || {
            let mut discovery =
                crate::discovery::DacDiscovery::new(crate::device::EnabledDacTypes::none());
            discovery.register(Box::new(ReconnectBlockingFifoDiscoverer {
                writes: writes_of_replacement.clone(),
                resets: Arc::default(),
            }));
            discovery
        });

    let (session, _info) = device.start_frame_session(config).unwrap();
    is_looking.recv_timeout(Duration::from_secs(5)).unwrap();
    session.control().arm().unwrap();
    session.send_frame(Frame::new(vec![make_point(0.5, 0.0); 64]));
    go_on.send(()).unwrap();
    (session, writes)
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A connection that is lost before the scheduler thread has looked at it is
/// lost like any other: the application hears of the loss and the return. The
/// arm was for the lost connection, so nothing is written until it arms again.
#[test]
fn a_connection_lost_before_the_first_look_is_reported_and_comes_back_disarmed() {
    let (events_tx, events) = mpsc::channel();
    let lost = events_tx.clone();
    let config = FrameSessionConfig::new(30_000).with_reconnect(
        crate::config::ReconnectConfig::new()
            .backoff(Duration::from_millis(5))
            .on_disconnect(move |_| lost.send("lost").unwrap())
            .on_reconnect(move |_| events_tx.send("back").unwrap()),
    );
    let (session, writes) = start_gone_at_first_look(config);

    for expected in ["lost", "back"] {
        assert_eq!(events.recv_timeout(Duration::from_secs(5)), Ok(expected));
    }
    let metrics = session.metrics();
    wait_until("the session is connected", || metrics.connected());
    assert!(!session.control().is_armed());
    let looked_at = metrics.last_loop_activity();
    wait_until("the scheduler goes round", || {
        metrics.last_loop_activity() > looked_at
    });
    std::thread::sleep(Duration::from_millis(30));
    assert!(writes.lock().unwrap().is_empty(), "it played by itself");

    session.control().arm().unwrap();
    wait_until("an arm from now on plays", || {
        !writes.lock().unwrap().is_empty()
    });
}

#[test]
fn a_connection_lost_before_the_first_look_ends_a_session_without_reconnect() {
    let (session, writes) = start_gone_at_first_look(FrameSessionConfig::new(30_000));

    wait_until("the session ends", || session.is_finished());
    assert!(!session.metrics().connected());
    assert_eq!(session.join().unwrap(), SessionExit::Disconnected);
    assert!(writes.lock().unwrap().is_empty());
}
