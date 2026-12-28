//! What an IDN receiver gets when output ends: enough dark points to darken
//! it, before the session closes. Everything runs on loopback.

#![cfg(all(feature = "idn", feature = "testutils", feature = "receiver"))]

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use laser_dac::protocols::idn::ServerScanner;
use laser_dac::receiver::{
    IdnServer, ReceivedChunk, ServerBehavior, ServerConfig, ServerHandle, IDNFLG_STATUS_REALTIME,
};
use laser_dac::types::DacType;
use laser_dac::{
    BackendKind, Dac, DacBackend, DacInfo, FifoBackend, Frame, FrameSession, FrameSessionConfig,
    IdnBackend, LaserPoint, WriteOutcome,
};

const PPS: u32 = 30_000;

/// OpenIDN hands points to its output in slices of 15 ms and drops a slice
/// that is not full, so only two dark slices guarantee that the last one it
/// draws is dark.
const DARK_ENOUGH_US: u32 = 30_000;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Event {
    Lit { x: f32, y: f32 },
    Dark { us: u32, x: f32, y: f32 },
    Closed,
}

struct Recorder {
    events: Arc<Mutex<Vec<Event>>>,
    latency: Duration,
}

impl ServerBehavior for Recorder {
    fn on_chunk_received(&mut self, chunk: ReceivedChunk<'_>) {
        let Some(last) = chunk.points.last() else {
            return;
        };
        let dark = chunk
            .points
            .iter()
            .all(|p| p.r == 0.0 && p.g == 0.0 && p.b == 0.0);
        self.events.lock().unwrap().push(if dark {
            Event::Dark {
                us: chunk.duration_us,
                x: last.x,
                y: last.y,
            }
        } else {
            Event::Lit {
                x: last.x,
                y: last.y,
            }
        });
    }
    fn on_client_disconnected(&mut self) {
        self.events.lock().unwrap().push(Event::Closed);
    }
    fn should_respond(&self, _command: u8) -> bool {
        true
    }
    fn get_status_byte(&self) -> u8 {
        IDNFLG_STATUS_REALTIME
    }
    fn get_ack_result_code(&self) -> u8 {
        0
    }
    fn get_simulated_latency(&self) -> Duration {
        self.latency
    }
}

struct Projector {
    addr: SocketAddr,
    events: Arc<Mutex<Vec<Event>>>,
    server: ServerHandle,
}

impl Projector {
    fn new() -> Self {
        Self::with_latency(Duration::ZERO)
    }

    fn with_latency(latency: Duration) -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let server = IdnServer::new(
            ServerConfig::new("dark").with_link_timeout(Duration::from_secs(60)),
            Recorder {
                events: Arc::clone(&events),
                latency,
            },
        )
        .unwrap()
        .spawn();
        Self {
            addr: server.addr,
            events,
            server,
        }
    }

    /// Wait until the last events satisfy `done`; the receiver runs on its own
    /// thread.
    fn wait_for(&self, done: impl Fn(&[Event]) -> bool) -> Vec<Event> {
        let give_up = Instant::now() + Duration::from_secs(10);
        loop {
            let events = self.events.lock().unwrap().clone();
            if done(&events) {
                return events;
            }
            assert!(
                Instant::now() < give_up,
                "timed out; last events: {:?}",
                &events[events.len().saturating_sub(30)..]
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn assert_dark_then_closed(&self) {
        let events = self.wait_for(|e| e.last() == Some(&Event::Closed));
        let dark = dark_us_at_end(&events[..events.len() - 1]);
        assert!(
            dark >= DARK_ENOUGH_US,
            "only {dark} us of dark points before the close"
        );
    }
}

impl Drop for Projector {
    fn drop(&mut self) {
        self.server.stop();
    }
}

/// Dark time received since the last lit chunk.
fn dark_us_at_end(events: &[Event]) -> u32 {
    events
        .iter()
        .rev()
        .map_while(|e| match e {
            Event::Dark { us, .. } => Some(us),
            _ => None,
        })
        .sum()
}

/// Forwards datagrams between one sender and a projector, and drops the
/// sender's datagrams that `lost` picks once `armed` is set.
struct Link {
    addr: SocketAddr,
    armed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Link {
    fn new(to: SocketAddr, mut lost: impl FnMut(Duration) -> bool + Send + 'static) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let addr = socket.local_addr().unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (is_armed, is_stopped) = (Arc::clone(&armed), Arc::clone(&stop));
        thread::spawn(move || {
            let mut sender = None;
            let mut armed_at = None;
            let mut buf = [0; 2048];
            while !is_stopped.load(Ordering::SeqCst) {
                let Ok((len, from)) = socket.recv_from(&mut buf) else {
                    continue;
                };
                if from == to {
                    if let Some(sender) = sender {
                        let _ = socket.send_to(&buf[..len], sender);
                    }
                    continue;
                }
                sender = Some(from);
                if is_armed.load(Ordering::SeqCst)
                    && lost(armed_at.get_or_insert_with(Instant::now).elapsed())
                {
                    continue;
                }
                let _ = socket.send_to(&buf[..len], to);
            }
        });
        Self { addr, armed, stop }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn backend_for(addr: SocketAddr) -> IdnBackend {
    for _ in 0..10 {
        let found = ServerScanner::new(0)
            .unwrap()
            .scan_address(addr, Duration::from_millis(500))
            .unwrap();
        if let Some(server) = found.into_iter().next() {
            let service = server.services[0].clone();
            return IdnBackend::new(server, service);
        }
    }
    panic!("projector at {addr} did not answer a scan");
}

fn lit(n: usize) -> Vec<LaserPoint> {
    vec![LaserPoint::new(0.5, -0.25, 65535, 65535, 65535, 65535); n]
}

/// Write until the backend takes the points.
fn write(backend: &mut IdnBackend, points: &[LaserPoint]) {
    let give_up = Instant::now() + Duration::from_secs(10);
    while backend.try_write_points(PPS, points).unwrap() == WriteOutcome::WouldBlock {
        assert!(Instant::now() < give_up, "the backend took no points");
        thread::sleep(Duration::from_millis(1));
    }
}

fn write_lit(backend: &mut IdnBackend, chunks: usize) {
    for _ in 0..chunks {
        write(backend, &lit(179));
        thread::sleep(Duration::from_millis(6));
    }
}

fn count_lit(events: &[Event]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, Event::Lit { .. }))
        .count()
}

/// A backend at `addr` whose light has reached `projector`.
fn playing(addr: SocketAddr, projector: &Projector) -> IdnBackend {
    let mut backend = backend_for(addr);
    backend.connect().unwrap();
    write_lit(&mut backend, 5);
    projector.wait_for(|e| count_lit(e) >= 5);
    backend
}

#[test]
fn stop_then_disconnect_goes_dark_before_the_close() {
    let projector = Projector::new();
    let mut backend = playing(projector.addr, &projector);
    backend.stop().unwrap();
    backend.disconnect().unwrap();
    projector.assert_dark_then_closed();
}

#[test]
fn disconnect_without_stop_goes_dark_before_the_close() {
    let projector = Projector::new();
    let mut backend = playing(projector.addr, &projector);
    backend.disconnect().unwrap();
    projector.assert_dark_then_closed();
}

#[test]
fn drop_goes_dark_before_it_returns() {
    let projector = Projector::new();
    drop(playing(projector.addr, &projector));
    projector.assert_dark_then_closed();
}

/// A program may exit right after dropping the backend, so the dark points must
/// not depend on a thread that outlives it.
#[test]
fn drop_waits_until_the_projector_confirmed_dark() {
    let projector = Projector::new();
    drop(playing(projector.addr, &projector));
    let events = projector.events.lock().unwrap().clone();
    let dark = dark_us_at_end(events.strip_suffix(&[Event::Closed]).unwrap_or(&events));
    assert!(dark >= DARK_ENOUGH_US, "only {dark} us when drop returned");
}

/// An armed session whose light, a line drawn from left to right, has reached
/// the projector.
fn playing_session(projector: &Projector) -> FrameSession {
    let backend = backend_for(projector.addr);
    let info = DacInfo::new("idn:dark", "dark", DacType::Idn, backend.caps().clone());
    let dac = Dac::new(info, BackendKind::fifo(Box::new(backend)).unwrap());
    let (session, _) = dac
        .start_frame_session(FrameSessionConfig::new(PPS))
        .unwrap();
    session.send_frame(line(-0.25));
    session.control().arm().unwrap();
    projector.wait_for(|e| count_lit(e) > 10);
    session
}

fn line(y: f32) -> Frame {
    let point = |i| LaserPoint::new(-0.9 + 0.0036 * i as f32, y, 65535, 65535, 65535, 65535);
    Frame::new((0..500).map(point).collect::<Vec<_>>())
}

fn position(event: &Event) -> Option<(f32, f32)> {
    match *event {
        Event::Lit { x, y } | Event::Dark { x, y, .. } => Some((x, y)),
        Event::Closed => None,
    }
}

/// Duration of a datagram of the dark points at the end. The session's own slices
/// have other lengths, so these can be told apart.
const CLOSING_US: u32 = 5_000;

/// Checks that dark points of the backend itself come right before the close,
/// and stand where the datagram before them ended. Returns that datagram.
fn before_the_closing_points(events: &[Event]) -> Event {
    let (closed, points) = events.split_last().unwrap();
    assert_eq!(*closed, Event::Closed);
    let closing = points
        .iter()
        .rev()
        .take_while(|e| matches!(e, Event::Dark { us, .. } if *us == CLOSING_US))
        .count();
    let (session, closing) = points.split_at(points.len() - closing);
    assert!(dark_us_at_end(closing) >= DARK_ENOUGH_US);
    let last = *session.last().unwrap();
    for event in closing {
        assert_eq!(position(event), position(&last), "the dark points jumped");
    }
    last
}

#[test]
fn ending_a_frame_session_goes_dark_before_the_close() {
    let projector = Projector::new();
    let session = playing_session(&projector);
    session.control().stop().unwrap();
    session.join().unwrap();
    let events = projector.wait_for(|e| e.last() == Some(&Event::Closed));
    let last = before_the_closing_points(&events);
    assert!(matches!(last, Event::Lit { .. }), "{last:?}");
}

/// A disarmed session parks the mirrors with dark points of its own. The ones at
/// the end stay there, and do not go back to where the light was.
#[test]
fn ending_a_disarmed_session_stays_dark_where_it_parked() {
    let projector = Projector::new();
    let session = playing_session(&projector);
    session.control().disarm().unwrap();
    let disarmed = projector.wait_for(|e| dark_us_at_end(e) >= DARK_ENOUGH_US);
    session.control().stop().unwrap();
    session.join().unwrap();
    let events = projector.wait_for(|e| e.last() == Some(&Event::Closed));
    assert_eq!(count_lit(&events[disarmed.len()..]), 0);
    let last = before_the_closing_points(&events);
    assert_eq!(position(&last), position(disarmed.last().unwrap()));
}

/// The session ends as soon as light of the frame that was cut to arrives.
#[test]
fn ending_a_session_right_after_a_cut_goes_dark_in_the_new_frame() {
    let projector = Projector::new();
    let session = playing_session(&projector);
    // The wire format turns the picture over.
    let in_new_frame = |e: &Event| matches!(e, Event::Lit { y, .. } if (y + 0.5).abs() < 0.001);
    session.cut_to(line(0.5));
    projector.wait_for(|e| e.iter().any(in_new_frame));
    session.control().stop().unwrap();
    session.join().unwrap();
    let events = projector.wait_for(|e| e.last() == Some(&Event::Closed));
    let last = before_the_closing_points(&events);
    assert!(in_new_frame(&last), "{last:?}");
}

#[test]
fn stop_alone_goes_dark_and_output_can_resume() {
    let projector = Projector::new();
    let mut backend = playing(projector.addr, &projector);
    backend.stop().unwrap();
    projector.wait_for(|e| dark_us_at_end(e) >= DARK_ENOUGH_US);
    write_lit(&mut backend, 3);
    let events = projector.wait_for(|e| matches!(e.last(), Some(Event::Lit { .. })));
    assert!(!events.contains(&Event::Closed));
}

/// The mirrors stay put while the diodes switch off, so a projector that blanks
/// late draws no line.
#[test]
fn dark_points_stay_at_the_last_position() {
    let projector = Projector::new();
    let mut backend = playing(projector.addr, &projector);
    backend.disconnect().unwrap();
    let events = projector.wait_for(|e| e.last() == Some(&Event::Closed));
    let mut lit_at = None;
    for event in &events {
        match *event {
            Event::Lit { x, y } => lit_at = Some((x, y)),
            Event::Dark { x, y, .. } => assert_eq!(Some((x, y)), lit_at),
            Event::Closed => {}
        }
    }
    assert!(lit_at.is_some_and(|at| at != (0.0, 0.0)));
    assert!(dark_us_at_end(&events[..events.len() - 1]) > 0);
}

/// One long chunk leaves as several datagrams. Whatever part got out, dark
/// points follow it.
#[test]
fn disconnect_while_a_long_chunk_is_being_sent_goes_dark() {
    let projector = Projector::new();
    let mut backend = playing(projector.addr, &projector);
    let before = count_lit(&projector.events.lock().unwrap());
    write(&mut backend, &lit(3_000));
    projector.wait_for(|e| count_lit(e) > before);
    backend.disconnect().unwrap();
    projector.assert_dark_then_closed();
}

#[test]
fn reconnect_right_after_disconnect_plays_again() {
    let projector = Projector::new();
    let mut backend = playing(projector.addr, &projector);
    backend.disconnect().unwrap();
    projector.assert_dark_then_closed();
    backend.connect().unwrap();
    write_lit(&mut backend, 3);
    projector.wait_for(|e| matches!(e.last(), Some(Event::Lit { .. })));
    backend.disconnect().unwrap();
    projector.assert_dark_then_closed();
}

#[test]
fn several_outputs_all_go_dark() {
    let projectors: Vec<_> = (0..8).map(|_| Projector::new()).collect();
    let mut backends: Vec<_> = projectors.iter().map(|p| playing(p.addr, p)).collect();
    for backend in &mut backends {
        backend.stop().unwrap();
    }
    for backend in &mut backends {
        backend.disconnect().unwrap();
    }
    for projector in &projectors {
        projector.assert_dark_then_closed();
    }
}

/// A Wi-Fi gap longer than the normal dark tail: only the missing
/// acknowledgments tell the sender to go on.
///
/// The time limit leaves 70 ms after the gap. A busy machine can use that up, so
/// the best of a few attempts counts.
#[test]
fn dark_points_outlast_a_gap_in_the_link() {
    let mut most = 0;
    for _ in 0..5 {
        let projector = Projector::new();
        let link = Link::new(projector.addr, |t| t < Duration::from_millis(80));
        let mut backend = playing(link.addr, &projector);
        link.armed.store(true, Ordering::SeqCst);
        backend.stop().unwrap();
        backend.disconnect().unwrap();
        let events = projector.wait_for(|e| e.last() == Some(&Event::Closed));
        most = most.max(dark_us_at_end(&events[..events.len() - 1]));
        if most >= DARK_ENOUGH_US {
            return;
        }
    }
    panic!("at most {most} us of dark points before the close");
}

/// After a stop the connection stays open, so the dark points can go on longer
/// than before a close.
#[test]
fn stop_keeps_sending_dark_points_until_the_projector_answers() {
    let projector = Projector::new();
    let link = Link::new(projector.addr, |t| t < Duration::from_millis(400));
    let mut backend = playing(link.addr, &projector);
    link.armed.store(true, Ordering::SeqCst);
    backend.stop().unwrap();
    projector.wait_for(|e| dark_us_at_end(e) >= DARK_ENOUGH_US);
}

/// The bound is 0.25 s. The assertion leaves room for a busy test machine.
#[test]
fn closing_does_not_hang_on_a_dead_or_slow_projector() {
    let dead = Projector::new();
    let link = Link::new(dead.addr, |_| true);
    let mut backend = playing(link.addr, &dead);
    link.armed.store(true, Ordering::SeqCst);
    let start = Instant::now();
    backend.stop().unwrap();
    backend.disconnect().unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));

    let slow = Projector::with_latency(Duration::from_millis(40));
    let mut backend = backend_for(slow.addr);
    backend.connect().unwrap();
    write_lit(&mut backend, 3);
    let start = Instant::now();
    backend.stop().unwrap();
    backend.disconnect().unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
    slow.assert_dark_then_closed();
}
