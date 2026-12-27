//! What an emulated cube is told after a session has lost it.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::mock::{full_info_status, wait_until};
use super::*;
use crate::backend::BackendKind;
use crate::config::{ReconnectConfig, StreamConfig};
use crate::device::{DacInfo, EnabledDacTypes};
use crate::discovery::{DacDiscovery, DiscoveredDevice, DiscoveredDeviceInfo, Discoverer};
use crate::presentation::{Frame, FrameSession, FrameSessionConfig};
use crate::protocols::lasercube_network::profiles::ConnectionType;
use crate::protocols::lasercube_network::protocol::{
    CMD_GET_FULL_INFO, CMD_GET_RINGBUFFER_EMPTY, CMD_SAMPLE_DATA, CMD_SET_OUTPUT,
};
use crate::protocols::lasercube_network::status::LaserCubeNetworkStatus;
use crate::session::SessionControl;
use crate::stream::{ChunkRequest, ChunkResult, Dac};

const ID: &str = "emulated-cube:1";
const SOON: Duration = Duration::from_secs(5);
const SERIAL: [u8; 6] = [1, 2, 3, 4, 5, 6];
/// Longer than the 2.5 s between two status polls with output on.
const A_FULL_POLL: Duration = Duration::from_millis(3_200);

#[derive(Default)]
struct CubeState {
    away: AtomicBool,
    output: AtomicBool,
    /// Another cube has taken over the address.
    replaced: AtomicBool,
    /// Answers a status request only after 100 ms.
    slow: AtomicBool,
    enabled_at: Mutex<Vec<Instant>>,
    lit_at: Mutex<Vec<Instant>>,
    heard: Mutex<Vec<(Instant, Vec<u8>)>>,
    /// Rounds since the last packet in which both sockets were empty.
    quiet_rounds: AtomicU32,
}

/// Answers like a cube and obeys output commands. While `away`, nothing
/// reaches it and nothing leaves it.
struct Cube {
    cmd_port: u16,
    data_port: u16,
    state: Arc<CubeState>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Cube {
    fn start() -> Self {
        let bind = || {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_millis(1)))
                .unwrap();
            socket
        };
        let (cmd, data) = (bind(), bind());
        let port = |socket: &UdpSocket| socket.local_addr().unwrap().port();
        let (cmd_port, data_port) = (port(&cmd), port(&data));
        let state = Arc::new(CubeState::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_state, thread_stop) = (state.clone(), stop.clone());
        let join = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                let served = [serve(&cmd, &thread_state), serve(&data, &thread_state)];
                if served == [false, false] {
                    thread_state.quiet_rounds.fetch_add(1, Ordering::SeqCst);
                } else {
                    thread_state.quiet_rounds.store(0, Ordering::SeqCst);
                }
            }
        });
        Self {
            cmd_port,
            data_port,
            state,
            stop,
            join: Some(join),
        }
    }

    fn addressed(&self) -> AddressedDevice {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let mut status = LaserCubeNetworkStatus::minimal(ip);
        status.point_rate_max = 30_000;
        status.serial_number = "010203040506".into();
        AddressedDevice {
            source_addr: SocketAddr::new(ip, self.cmd_port),
            status,
            profile: ConnectionProfile::for_connection(ConnectionType::WifiServer, 6000),
            cmd_port: self.cmd_port,
            data_port: self.data_port,
        }
    }

    /// The real silence lasts seconds, so nothing sent before it may be left
    /// for the cube to read when it returns.
    fn drain(&self) {
        self.state.quiet_rounds.store(0, Ordering::SeqCst);
        let quiet = || self.state.quiet_rounds.load(Ordering::SeqCst) >= 5;
        assert!(wait_until(SOON, quiet));
    }

    fn output(&self) -> bool {
        self.state.output.load(Ordering::SeqCst)
    }

    fn reboot(&self) {
        self.state.output.store(false, Ordering::SeqCst);
    }

    fn set_away(&self, away: bool) {
        self.state.away.store(away, Ordering::SeqCst);
    }

    fn enabled_since(&self, since: Instant) -> bool {
        let enabled = self.state.enabled_at.lock().unwrap();
        enabled.iter().any(|at| *at >= since)
    }

    fn lit_since(&self, since: Instant) -> bool {
        let lit = self.state.lit_at.lock().unwrap();
        lit.iter().any(|at| *at >= since)
    }

    fn heard_since(&self, since: Instant) -> Vec<Vec<u8>> {
        let heard = self.state.heard.lock().unwrap();
        heard
            .iter()
            .filter(|(at, _)| *at >= since)
            .map(|(_, packet)| packet[..packet.len().min(2)].to_vec())
            .collect()
    }
}

impl Drop for Cube {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Handle one packet. Returns whether there was one.
fn serve(socket: &UdpSocket, state: &CubeState) -> bool {
    let mut buf = [0u8; 1500];
    let Ok((len, src)) = socket.recv_from(&mut buf) else {
        return false;
    };
    if state.away.load(Ordering::SeqCst) {
        return true;
    }
    let now = Instant::now();
    state.heard.lock().unwrap().push((now, buf[..len].to_vec()));
    match buf[0] {
        CMD_GET_FULL_INFO => {
            let mut info = full_info_status();
            info[5] = u8::from(state.output.load(Ordering::SeqCst));
            info[25] = 1;
            info[26..32].copy_from_slice(&SERIAL);
            if state.replaced.load(Ordering::SeqCst) {
                info[26] = 0xAA;
            }
            if state.slow.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(100));
            }
            let _ = socket.send_to(&info, src);
        }
        CMD_SET_OUTPUT => {
            let on = buf[1] != 0;
            if on {
                state.enabled_at.lock().unwrap().push(now);
            }
            state.output.store(on, Ordering::SeqCst);
        }
        CMD_SAMPLE_DATA => {
            let has_colour = buf[4..len]
                .chunks_exact(10)
                .any(|sample| sample[4..].iter().any(|byte| *byte != 0));
            if has_colour && state.output.load(Ordering::SeqCst) {
                state.lit_at.lock().unwrap().push(now);
            }
            let _ = socket.send_to(&[CMD_GET_RINGBUFFER_EMPTY, buf[2], 0xB8, 0x0B], src);
        }
        _ => {}
    }
    true
}

struct CubeDiscoverer {
    addressed: AddressedDevice,
    discoverable: Arc<AtomicBool>,
}

impl Discoverer for CubeDiscoverer {
    fn dac_type(&self) -> DacType {
        DacType::LaserCubeNetwork
    }
    fn prefix(&self) -> &str {
        "emulated-cube"
    }
    fn scan(&mut self) -> Vec<DiscoveredDevice> {
        if !self.discoverable.load(Ordering::SeqCst) {
            return Vec::new();
        }
        let info = DiscoveredDeviceInfo::new(self.dac_type(), ID, "Emulated cube");
        vec![DiscoveredDevice::new(info, Box::new(()))]
    }
    fn connect(&mut self, _: Box<dyn std::any::Any + Send>) -> Result<BackendKind> {
        BackendKind::fifo(Box::new(LaserCubeNetworkBackend::new(
            self.addressed.clone(),
        )))
    }
}

/// An armed session that plays a lit frame on an emulated cube.
struct Show {
    session: FrameSession,
    cube: Cube,
    transport: SharedTransportState,
    discoverable: Arc<AtomicBool>,
}

/// A connected `Dac` for the cube that finds it again once `discoverable`.
fn connected_dac(cube: &Cube, discoverable: &Arc<AtomicBool>) -> (Dac, SharedTransportState) {
    let mut backend = LaserCubeNetworkBackend::new(cube.addressed());
    backend.connect().unwrap();
    let transport = backend.transport.as_ref().unwrap().state().clone();
    let (addressed, found) = (cube.addressed(), discoverable.clone());
    let caps = backend.caps().clone();
    let info = DacInfo::new(ID, "Emulated cube", DacType::LaserCubeNetwork, caps);
    let dac = Dac::new(info, BackendKind::fifo(Box::new(backend)).unwrap()).with_discovery_factory(
        move || {
            let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
            discovery.register(Box::new(CubeDiscoverer {
                addressed: addressed.clone(),
                discoverable: found.clone(),
            }));
            discovery
        },
    );
    (dac, transport)
}

fn quick_reconnect() -> ReconnectConfig {
    ReconnectConfig::new().backoff(Duration::from_millis(50))
}

impl Show {
    fn start() -> Self {
        Self::start_with(quick_reconnect())
    }

    fn start_with(reconnect: ReconnectConfig) -> Self {
        let cube = Cube::start();
        let discoverable = Arc::new(AtomicBool::new(false));
        let (dac, transport) = connected_dac(&cube, &discoverable);
        let (session, _) = dac
            .start_frame_session(FrameSessionConfig::new(30_000).with_reconnect(reconnect))
            .unwrap();
        session.send_frame(Frame::new(vec![
            LaserPoint::new(
                0.5, 0.5, 65535, 0, 0, 65535
            );
            300
        ]));
        let start = Instant::now();
        session.control().arm().unwrap();
        assert!(wait_until(SOON, || cube.lit_since(start)), "never lit");
        Self {
            session,
            cube,
            transport,
            discoverable,
        }
    }

    /// The cube goes silent for so long that the session counts it as lost.
    fn lose(&self) {
        self.cube.set_away(true);
        assert!(
            wait_until(SOON, || {
                self.transport.expire_comms();
                !self.session.metrics().connected()
            }),
            "the loss was never noticed"
        );
        self.cube.drain();
    }

    fn disarm(&self) -> Instant {
        self.session.control().disarm().unwrap();
        Instant::now()
    }

    fn make_discoverable(&self) {
        self.discoverable.store(true, Ordering::SeqCst);
    }
}

#[test]
fn rebooted_cube_stays_dark_after_a_disarm_during_the_loss() {
    let show = Show::start();
    show.lose();
    let disarmed = show.disarm();
    show.cube.reboot();
    show.cube.set_away(false);

    let enabled = wait_until(A_FULL_POLL, || show.cube.enabled_since(disarmed));
    assert!(!enabled, "a disarmed cube was told to switch its output on");
    assert!(!show.cube.lit_since(disarmed));
    // Samples or a point rate would come from a transport that carries on.
    let heard = show.cube.heard_since(disarmed);
    assert!(heard.contains(&vec![CMD_SET_OUTPUT, 0]));
    assert!(
        heard
            .iter()
            .all(|packet| packet == &[CMD_SET_OUTPUT, 0] || packet == &[CMD_GET_FULL_INFO]),
        "the cube was told more than to go dark: {heard:02x?}"
    );
}

#[test]
fn cube_that_kept_its_output_on_is_switched_off_before_it_is_found_again() {
    let show = Show::start();
    show.lose();
    show.disarm();
    assert!(show.cube.output());
    show.cube.set_away(false);
    assert!(
        wait_until(SOON, || !show.cube.output()),
        "nothing told the returned cube to go dark"
    );
}

#[test]
fn stopping_right_after_the_cube_returned_switches_it_off() {
    let show = Show::start();
    show.lose();
    show.cube.set_away(false);
    show.session.control().stop().unwrap();
    show.session.join().unwrap();
    assert!(
        wait_until(SOON, || !show.cube.output()),
        "output left on after the session ended"
    );
}

#[test]
fn no_order_of_disarm_return_and_reconnect_lights_the_cube() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Step {
        Disarm,
        Return,
        Find,
    }
    use Step::*;
    let orders = [
        [Disarm, Return, Find],
        [Disarm, Find, Return],
        [Return, Disarm, Find],
        [Return, Find, Disarm],
        [Find, Disarm, Return],
        [Find, Return, Disarm],
    ];
    let play = |order: [Step; 3], reboot: bool| {
        let show = Show::start();
        show.lose();
        let mut disarmed = None;
        for step in order {
            match step {
                Disarm => disarmed = Some(show.disarm()),
                Return => {
                    if reboot {
                        show.cube.reboot();
                    }
                    show.cube.set_away(false);
                }
                Find => show.make_discoverable(),
            }
            thread::sleep(Duration::from_millis(150));
        }
        assert!(wait_until(SOON, || show.session.metrics().connected()));
        assert!(
            wait_until(SOON, || !show.cube.output()),
            "{order:?}, reboot {reboot}: output still on"
        );
        // A busy machine may take a while to carry out the disarm itself.
        thread::sleep(Duration::from_millis(500).saturating_sub(disarmed.unwrap().elapsed()));
        let settled = Instant::now();
        thread::sleep(Duration::from_millis(500));
        assert!(
            !show.cube.enabled_since(settled) && !show.cube.lit_since(settled),
            "{order:?}, reboot {reboot}: light after the disarm"
        );
        drop(show.session);
        assert!(!show.cube.output());
    };
    thread::scope(|scope| {
        for order in orders {
            for reboot in [false, true] {
                scope.spawn(move || play(order, reboot));
            }
        }
    });
}

#[test]
fn session_that_stays_armed_resumes_and_a_disarmed_one_can_be_armed_again() {
    let show = Show::start();
    show.lose();
    show.make_discoverable();
    let returned = Instant::now();
    show.cube.reboot();
    show.cube.set_away(false);
    assert!(wait_until(SOON, || show.cube.lit_since(returned)));

    show.disarm();
    assert!(wait_until(SOON, || !show.cube.output()));
    let armed = Instant::now();
    show.session.control().arm().unwrap();
    assert!(wait_until(SOON, || show.cube.lit_since(armed)));
}

#[test]
fn a_stalled_transport_still_switches_the_cube_off() {
    let show = Show::start();
    show.transport.refuse_points();
    thread::sleep(Duration::from_millis(500));
    show.cube.set_away(true);
    assert!(wait_until(SOON, || !show.session.metrics().connected()));
    show.cube.drain();
    assert!(show.cube.output());
    show.cube.set_away(false);
    assert!(
        wait_until(SOON, || !show.cube.output()),
        "nothing told the cube to go dark after the stall"
    );
}

#[test]
fn a_blocking_disconnect_callback_does_not_keep_the_cube_lit() {
    let (release, blocked) = mpsc::channel::<()>();
    let show = Show::start_with(quick_reconnect().on_disconnect(move |_| {
        let _ = blocked.recv();
    }));
    show.lose();
    show.cube.set_away(false);
    let dark = wait_until(SOON, || !show.cube.output());
    drop(release);
    assert!(dark, "no off while the application's callback was running");
}

/// A `Stream` whose producer and error callback can be made to block.
struct Streaming {
    cube: Cube,
    transport: SharedTransportState,
    control: SessionControl,
    /// Lose the connection between a producer call and the write after it, so
    /// that the write is what notices.
    lose_before_write: Arc<AtomicBool>,
    hold_producer: Arc<AtomicBool>,
    producer_held: Arc<AtomicBool>,
    error_reported: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Streaming {
    fn start() -> Self {
        let flag = || Arc::new(AtomicBool::new(false));
        let cube = Cube::start();
        let (dac, transport) = connected_dac(&cube, &flag());
        let config = StreamConfig::new(30_000).with_reconnect(quick_reconnect());
        let (stream, _) = dac.start_stream(config).unwrap();
        let control = stream.control();
        let (hold_producer, producer_held, error_reported, release) =
            (flag(), flag(), flag(), flag());
        let lose_before_write = flag();

        let wait_for = |release: &Arc<AtomicBool>| {
            let release = release.clone();
            move || {
                while !release.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        };
        let (hold, held, wait) = (
            hold_producer.clone(),
            producer_held.clone(),
            wait_for(&release),
        );
        let (lose, state) = (lose_before_write.clone(), transport.clone());
        let producer = move |req: &ChunkRequest, out: &mut [LaserPoint]| {
            if lose.load(Ordering::SeqCst) {
                state.expire_comms();
            }
            if hold.load(Ordering::SeqCst) {
                held.store(true, Ordering::SeqCst);
                wait();
            }
            out[..req.target_points].fill(LaserPoint::new(0.5, 0.5, 65535, 0, 0, 65535));
            ChunkResult::Filled(req.target_points)
        };
        let (reported, disarm, wait) =
            (error_reported.clone(), control.clone(), wait_for(&release));
        let on_error = move |_| {
            let _ = disarm.disarm();
            reported.store(true, Ordering::SeqCst);
            wait();
        };
        let thread = thread::spawn(move || {
            let _ = stream.run(producer, on_error);
        });

        let start = Instant::now();
        control.arm().unwrap();
        assert!(wait_until(SOON, || cube.lit_since(start)), "never lit");
        Self {
            cube,
            transport,
            control,
            lose_before_write,
            hold_producer,
            producer_held,
            error_reported,
            release,
            thread: Some(thread),
        }
    }
}

impl Drop for Streaming {
    fn drop(&mut self) {
        self.release.store(true, Ordering::SeqCst);
        let _ = self.control.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[test]
fn an_error_callback_that_disarms_and_blocks_cannot_be_undone_by_the_worker() {
    let show = Streaming::start();
    show.cube.set_away(true);
    show.lose_before_write.store(true, Ordering::SeqCst);
    let reported = || show.error_reported.load(Ordering::SeqCst);
    assert!(wait_until(SOON, reported));
    let disarmed = Instant::now();
    show.cube.drain();
    show.cube.reboot();
    show.cube.set_away(false);
    let enabled = wait_until(A_FULL_POLL, || show.cube.enabled_since(disarmed));
    assert!(!enabled, "a disarmed cube was told to switch its output on");
}

#[test]
fn a_loss_nobody_notices_behind_a_blocking_producer_ends_dark() {
    let show = Streaming::start();
    show.hold_producer.store(true, Ordering::SeqCst);
    assert!(wait_until(SOON, || show
        .producer_held
        .load(Ordering::SeqCst)));
    show.cube.set_away(true);
    show.cube.drain();
    show.transport.expire_comms();
    // The transport has to notice by itself before the cube is back.
    thread::sleep(Duration::from_millis(100));
    let returned = Instant::now();
    show.cube.set_away(false);
    assert!(
        wait_until(SOON, || !show.cube.output()),
        "output left on while the producer was blocking"
    );
    assert!(!show.cube.enabled_since(returned));
}

#[test]
fn a_new_connection_is_not_switched_off_by_the_lost_one() {
    let show = Show::start();
    show.lose();
    show.make_discoverable();
    let returned = Instant::now();
    show.cube.set_away(false);
    assert!(wait_until(SOON, || show.cube.enabled_since(returned)));
    let playing = Instant::now();
    thread::sleep(Duration::from_millis(1_200));
    let heard = show.cube.heard_since(playing);
    assert!(!heard.contains(&vec![CMD_SET_OUTPUT, 0]), "{heard:02x?}");
    assert!(show.cube.output());
}

#[test]
fn another_cube_at_the_same_address_is_left_alone() {
    let show = Show::start();
    show.lose();
    show.cube.state.replaced.store(true, Ordering::SeqCst);
    let returned = Instant::now();
    show.cube.set_away(false);
    thread::sleep(Duration::from_millis(1_100));
    let known = Instant::now();
    thread::sleep(Duration::from_millis(1_100));
    let heard = show.cube.heard_since(known);
    assert!(!show.cube.heard_since(returned).is_empty());
    assert!(!heard.contains(&vec![CMD_SET_OUTPUT, 0]), "{heard:02x?}");
}

#[test]
fn a_slow_answer_from_another_cube_still_counts() {
    let show = Show::start();
    show.lose();
    show.cube.state.replaced.store(true, Ordering::SeqCst);
    show.cube.state.slow.store(true, Ordering::SeqCst);
    show.cube.set_away(false);
    thread::sleep(Duration::from_millis(1_300));
    let known = Instant::now();
    thread::sleep(Duration::from_millis(1_300));
    let heard = show.cube.heard_since(known);
    assert!(heard.contains(&vec![CMD_GET_FULL_INFO]));
    assert!(!heard.contains(&vec![CMD_SET_OUTPUT, 0]), "{heard:02x?}");
}

#[test]
fn another_cube_that_takes_over_unnoticed_is_not_switched_on() {
    let show = Show::start();
    show.cube.state.replaced.store(true, Ordering::SeqCst);
    show.cube.reboot();
    let replaced = Instant::now();
    assert!(wait_until(SOON, || !show.session.metrics().connected()));
    assert!(!show.cube.enabled_since(replaced));
    assert!(!show.cube.output());
}

#[test]
fn ending_a_lost_connection_does_not_wait_for_the_next_off() {
    let cube = Cube::start();
    let mut waited = Duration::ZERO;
    for _ in 0..10 {
        let mut backend = LaserCubeNetworkBackend::new(cube.addressed());
        backend.connect().unwrap();
        let state = backend.transport.as_ref().unwrap().state().clone();
        assert!(wait_until(SOON, || {
            state.expire_comms();
            !backend.is_connected()
        }));
        backend.set_shutter(false).unwrap();
        thread::sleep(Duration::from_millis(50));
        let start = Instant::now();
        drop(backend);
        waited += start.elapsed();
    }
    assert!(waited < Duration::from_secs(2), "{waited:?} for ten");
}
