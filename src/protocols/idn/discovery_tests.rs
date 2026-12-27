//! Finding one IDN device by id, against a scripted server.
//!
//! With a window of [`LONG_WINDOW`] the second scan request is due after
//! several seconds, so "exactly one scan request" means the search ended early
//! without measuring time.
//!
//! A stalled machine only ever makes an answer late. So [`SHORT_WINDOW`] is for
//! cases where nothing may be found. A test that must find something uses
//! [`SCAN_WINDOW`] when it has to wait the window out, else [`LONG_WINDOW`].
//! `search_tests` covers everything that depends on timing, in simulated time.

use super::dac::ServerInfo;
use super::protocol::{
    PacketHeader, ReadBytes, ScanResponse, ServiceMapEntry, ServiceMapResponseHeader, SizeBytes,
    WriteBytes, IDNCMD_SCAN_REQUEST, IDNCMD_SCAN_RESPONSE, IDNCMD_SERVICEMAP_REQUEST,
    IDNCMD_SERVICEMAP_RESPONSE,
};
use super::{IdnDiscoverer, ServerScanner};
use crate::device::EnabledDacTypes;
use crate::discovery::{DacDiscovery, DiscoveredDevice, Discoverer};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const LONG_WINDOW: Duration = Duration::from_secs(12);
const SCAN_WINDOW: Duration = Duration::from_secs(1);
const SHORT_WINDOW: Duration = Duration::from_millis(150);
pub(super) const LASER: u8 = 0x80;
pub(super) const DMX: u8 = 0x05;

const UNIT_A: [u8; 16] = [0xaa; 16];
const UNIT_B: [u8; 16] = [0xbb; 16];

pub(super) fn id(unit: [u8; 16], service: u8) -> String {
    let hex: String = unit.iter().map(|b| format!("{b:02x}")).collect();
    format!("idn:{hex}:{service}")
}

/// One simulated device. Every unit hears every scan request, as on a real
/// network, and answers from its own socket.
#[derive(Clone)]
pub(super) struct Unit {
    unit_id: [u8; 16],
    hostname: &'static str,
    pub(super) services: Vec<(u8, u8, &'static str)>,
    /// What to send for the latest service-map request, given the sequence
    /// numbers of all requests so far.
    reply: fn(&Unit, &[u16]) -> Vec<Vec<u8>>,
    /// Before this unit answers a service-map request, the next unit answers it
    /// too, with its own services and from its own address.
    crosstalk: bool,
    /// Precede each scan response with packets that are not one.
    garbage_first: bool,
    /// How long after a scan request its answer comes.
    scan_delay: Duration,
    /// How long the unit works on a service-map request. It handles them one
    /// after the other.
    map_time: Duration,
}

impl Unit {
    pub(super) fn new(unit_id: [u8; 16], hostname: &'static str) -> Self {
        Self {
            unit_id,
            hostname,
            services: vec![(1, LASER, "Main")],
            reply: |unit, sequences| vec![unit.service_map(*sequences.last().unwrap())],
            crosstalk: false,
            garbage_first: false,
            scan_delay: Duration::ZERO,
            map_time: Duration::ZERO,
        }
    }

    pub(super) fn scan_response(&self, sequence: u16) -> Vec<u8> {
        let mut hostname = [0u8; 20];
        hostname[..self.hostname.len()].copy_from_slice(self.hostname.as_bytes());
        let mut packet = Vec::new();
        packet
            .write_bytes(PacketHeader {
                command: IDNCMD_SCAN_RESPONSE,
                flags: 0,
                sequence,
            })
            .unwrap();
        packet
            .write_bytes(ScanResponse {
                struct_size: ScanResponse::SIZE_BYTES as u8,
                protocol_version: 0x10,
                status: 1,
                reserved: 0,
                unit_id: self.unit_id,
                hostname,
            })
            .unwrap();
        packet
    }

    pub(super) fn service_map(&self, sequence: u16) -> Vec<u8> {
        let mut packet = Vec::new();
        packet
            .write_bytes(PacketHeader {
                command: IDNCMD_SERVICEMAP_RESPONSE,
                flags: 0,
                sequence,
            })
            .unwrap();
        packet
            .write_bytes(ServiceMapResponseHeader {
                struct_size: ServiceMapResponseHeader::SIZE_BYTES as u8,
                entry_size: ServiceMapEntry::SIZE_BYTES as u8,
                relay_entry_count: 0,
                service_entry_count: self.services.len() as u8,
            })
            .unwrap();
        for &(service_id, service_type, label) in &self.services {
            let mut name = [0u8; 20];
            name[..label.len()].copy_from_slice(label.as_bytes());
            packet
                .write_bytes(ServiceMapEntry {
                    service_id,
                    service_type,
                    flags: 0,
                    relay_number: 0,
                    name,
                })
                .unwrap();
        }
        packet
    }
}

/// Cut off the last entry, as when a datagram arrives incomplete.
pub(super) fn cut_off(mut map: Vec<u8>) -> Vec<u8> {
    map.truncate(map.len() - 4);
    map
}

struct Network {
    /// Where scan requests go. Unit `i` answers from `addresses[i]`.
    addresses: Vec<SocketAddr>,
    scans: Arc<AtomicUsize>,
    maps: Arc<Vec<AtomicUsize>>,
    online: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Network {
    fn start(units: Vec<Unit>) -> Self {
        let sockets: Vec<UdpSocket> = units
            .iter()
            .map(|_| {
                let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
                socket.set_nonblocking(true).unwrap();
                socket
            })
            .collect();
        let addresses = sockets.iter().map(|s| s.local_addr().unwrap()).collect();
        let scans = Arc::new(AtomicUsize::new(0));
        let maps: Arc<Vec<_>> = Arc::new(units.iter().map(|_| AtomicUsize::new(0)).collect());
        let online = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));

        let thread = thread::spawn({
            let (scans, maps) = (scans.clone(), maps.clone());
            let (online, stop) = (online.clone(), stop.clone());
            move || {
                let mut buf = [0u8; 1500];
                let mut sequences = vec![Vec::new(); units.len()];
                let mut busy_until = vec![Instant::now(); units.len()];
                let mut outbox: Vec<(Instant, usize, SocketAddr, Vec<u8>)> = Vec::new();
                while !stop.load(Ordering::SeqCst) {
                    for (i, socket) in sockets.iter().enumerate() {
                        let Ok((len, client)) = socket.recv_from(&mut buf) else {
                            continue;
                        };
                        let header: PacketHeader = (&buf[..len]).read_bytes().unwrap();
                        if header.command == IDNCMD_SCAN_REQUEST {
                            scans.fetch_add(1, Ordering::SeqCst);
                        }
                        if !online.load(Ordering::SeqCst) {
                            continue;
                        }
                        match header.command {
                            IDNCMD_SCAN_REQUEST => {
                                for (i, (unit, socket)) in units.iter().zip(&sockets).enumerate() {
                                    let response = unit.scan_response(header.sequence);
                                    if unit.garbage_first {
                                        socket.send_to(&[0xff; 3], client).unwrap();
                                        socket.send_to(&response[..20], client).unwrap();
                                    }
                                    let due = Instant::now() + unit.scan_delay;
                                    outbox.push((due, i, client, response));
                                }
                            }
                            IDNCMD_SERVICEMAP_REQUEST => {
                                let unit = &units[i];
                                maps[i].fetch_add(1, Ordering::SeqCst);
                                sequences[i].push(header.sequence);
                                if unit.crosstalk {
                                    let next = (i + 1) % units.len();
                                    let map = units[next].service_map(header.sequence);
                                    sockets[next].send_to(&map, client).unwrap();
                                }
                                busy_until[i] = busy_until[i].max(Instant::now()) + unit.map_time;
                                for map in (unit.reply)(unit, &sequences[i]) {
                                    outbox.push((busy_until[i], i, client, map));
                                }
                            }
                            _ => {}
                        }
                    }
                    outbox.retain(|(due, i, client, packet)| {
                        let waits = *due > Instant::now();
                        if !waits {
                            sockets[*i].send_to(packet, client).unwrap();
                        }
                        waits
                    });
                    thread::sleep(Duration::from_millis(2));
                }
            }
        });

        Self {
            addresses,
            scans,
            maps,
            online,
            stop,
            thread: Some(thread),
        }
    }

    fn discoverer(&self, window: Duration) -> IdnDiscoverer {
        IdnDiscoverer::with_scan_addresses(vec![self.addresses[0]]).with_scan_timeout(window)
    }

    fn scans(&self) -> usize {
        self.scans.load(Ordering::SeqCst)
    }

    fn maps(&self, unit: usize) -> usize {
        self.maps[unit].load(Ordering::SeqCst)
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.thread.take().unwrap().join();
    }
}

fn pick(devices: Vec<DiscoveredDevice>, id: &str) -> Option<DiscoveredDevice> {
    devices.into_iter().find(|d| d.info().answers_to(id))
}

fn registry(discoverer: IdnDiscoverer) -> DacDiscovery {
    let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
    discovery.register(Box::new(discoverer));
    discovery
}

#[test]
fn opening_by_id_ends_the_scan_when_the_device_answers() {
    let network = Network::start(vec![Unit::new(UNIT_A, "a"), Unit::new(UNIT_B, "b")]);
    let mut discovery = registry(network.discoverer(LONG_WINDOW));

    let dac = discovery.open_by_id(&id(UNIT_B, 1)).unwrap();

    assert_eq!(dac.id(), id(UNIT_B, 1));
    assert_eq!(network.scans(), 1);
    assert_eq!(network.maps(0), 0, "only the wanted server is queried");
}

#[test]
fn early_result_equals_the_full_scan_result() {
    let mut unit = Unit::new(UNIT_A, "dual");
    unit.services = vec![(1, LASER, "Left"), (2, LASER, "Right"), (3, DMX, "Fog")];
    let network = Network::start(vec![unit]);

    let scanned: Vec<ServerInfo> = ServerScanner::new(0)
        .unwrap()
        .scan_address(network.addresses[0], SCAN_WINDOW)
        .unwrap();
    let found = ServerScanner::new(0)
        .unwrap()
        .find(LONG_WINDOW, Some(network.addresses[0]), |_| true, |_| true)
        .unwrap();
    assert_eq!(scanned, [found.unwrap()]);

    let all = network.discoverer(SCAN_WINDOW).scan();
    for wanted in [id(UNIT_A, 2), "idn:dual".to_string()] {
        let full = all.iter().find(|d| d.info().answers_to(&wanted)).unwrap();
        let early = pick(network.discoverer(LONG_WINDOW).scan_for(&wanted), &wanted).unwrap();
        assert_eq!(
            format!("{:?} {:?}", full.info(), full.caps()),
            format!("{:?} {:?}", early.info(), early.caps())
        );
    }
}

#[test]
fn absent_device_uses_the_window_and_fails_as_before() {
    let network = Network::start(vec![Unit::new(UNIT_A, "a")]);

    // Unknown unit, unknown hostname, and a service this unit does not have.
    for wanted in [id(UNIT_B, 1), "idn:b".to_string(), id(UNIT_A, 9)] {
        let started = Instant::now();
        let error = registry(network.discoverer(SHORT_WINDOW))
            .open_by_id(&wanted)
            .err()
            .expect("must not open");
        assert!(error
            .to_string()
            .contains(&format!("DAC not found: {wanted}")));
        assert!(started.elapsed() >= SHORT_WINDOW);
    }
}

#[test]
fn device_that_disappears_and_returns_is_found_again() {
    let network = Network::start(vec![Unit::new(UNIT_A, "a")]);
    let open = |window| registry(network.discoverer(window)).open_by_id(&id(UNIT_A, 1));

    assert!(open(LONG_WINDOW).is_ok());
    network.online.store(false, Ordering::SeqCst);
    assert!(open(SHORT_WINDOW).is_err());
    network.online.store(true, Ordering::SeqCst);
    assert!(open(LONG_WINDOW).is_ok());
}

#[test]
fn shared_hostname_does_not_stop_at_a_server_that_cannot_match() {
    let mut without_laser = Unit::new(UNIT_A, "factory");
    without_laser.services = vec![(1, DMX, "Fog")];
    let mut silent = Unit::new([0xcc; 16], "factory");
    silent.reply = |_, _| Vec::new();
    let network = Network::start(vec![without_laser, silent, Unit::new(UNIT_B, "factory")]);

    let devices = network.discoverer(LONG_WINDOW).scan_for("idn:factory");

    assert_eq!(
        pick(devices, "idn:factory").unwrap().info().stable_id(),
        id(UNIT_B, 1)
    );
    assert_eq!(network.scans(), 1);
}

#[test]
fn two_servers_with_one_unit_id_resolve_to_the_first_that_answered() {
    let network = Network::start(vec![Unit::new(UNIT_A, "one"), Unit::new(UNIT_A, "two")]);
    let wanted = id(UNIT_A, 1);

    for devices in [
        network.discoverer(SCAN_WINDOW).scan(),
        network.discoverer(LONG_WINDOW).scan_for(&wanted),
    ] {
        let device = pick(devices, &wanted).unwrap();
        assert_eq!(device.info().hostname.as_deref(), Some("one"));
    }
    assert_eq!(network.maps(1), 0);
}

#[test]
fn malformed_and_truncated_answers_do_not_end_the_search() {
    let mut unit = Unit::new(UNIT_A, "dual");
    unit.services = vec![(1, LASER, "Left"), (2, LASER, "Right")];
    unit.garbage_first = true;
    unit.reply = |unit, sequences| match sequences {
        [first] => vec![cut_off(unit.service_map(*first))],
        _ => vec![unit.service_map(*sequences.last().unwrap())],
    };

    // Service 1 is readable in the cut-off list, service 2 is not.
    for (service, name) in [(1, "127.0.0.1 (Left)"), (2, "127.0.0.1 (Right)")] {
        let network = Network::start(vec![unit.clone()]);
        let wanted = id(UNIT_A, service);
        let device = pick(network.discoverer(LONG_WINDOW).scan_for(&wanted), &wanted).unwrap();
        assert_eq!(device.name(), name);
    }
}

/// IDN-Hello 4.2.2: the header's own size is at least 4.
#[test]
fn service_map_with_a_damaged_header_does_not_end_the_search() {
    let mut unit = Unit::new(UNIT_A, "dual");
    unit.services = vec![(1, LASER, "Left"), (2, LASER, "Right")];
    unit.reply = |unit, sequences| match sequences {
        [first] => {
            let mut map = Unit::new(unit.unit_id, unit.hostname).service_map(*first);
            map[PacketHeader::SIZE_BYTES] = 3;
            vec![map]
        }
        _ => vec![unit.service_map(*sequences.last().unwrap())],
    };
    let network = Network::start(vec![unit]);

    let wanted = id(UNIT_A, 1);
    let device = pick(network.discoverer(LONG_WINDOW).scan_for(&wanted), &wanted).unwrap();

    assert_eq!(device.name(), "127.0.0.1 (Left)");
}

/// A full scan asks this unit once, at 500 ms, and has its answer at 860 ms.
#[test]
fn slow_server_that_works_one_after_the_other_is_found() {
    let mut unit = Unit::new(UNIT_A, "slow");
    unit.scan_delay = Duration::from_millis(300);
    unit.map_time = Duration::from_millis(360);
    let network = Network::start(vec![unit]);

    let wanted = id(UNIT_A, 1);
    let devices = network
        .discoverer(Duration::from_millis(500))
        .scan_for(&wanted);

    assert!(pick(devices, &wanted).is_some());
}

#[test]
fn service_list_that_is_always_cut_off_gives_the_full_scan_result() {
    let mut unit = Unit::new(UNIT_A, "dual");
    unit.services = vec![(1, LASER, "Left"), (2, LASER, "Right")];
    unit.reply = |unit, sequences| vec![cut_off(unit.service_map(*sequences.last().unwrap()))];
    let network = Network::start(vec![unit]);

    let wanted = id(UNIT_A, 1);
    let full = pick(network.discoverer(SCAN_WINDOW).scan(), &wanted).unwrap();
    let found = pick(network.discoverer(SCAN_WINDOW).scan_for(&wanted), &wanted).unwrap();
    assert_eq!(format!("{:?}", full.info()), format!("{:?}", found.info()));
}

#[test]
fn service_map_from_another_address_is_ignored() {
    let mut without_laser = Unit::new(UNIT_A, "factory");
    without_laser.services = vec![(1, DMX, "Fog")];
    without_laser.crosstalk = true;
    let network = Network::start(vec![without_laser, Unit::new(UNIT_B, "factory")]);

    let wrong = id(UNIT_A, 1);
    assert!(pick(network.discoverer(SHORT_WINDOW).scan(), &wrong).is_none());
    assert!(pick(network.discoverer(SHORT_WINDOW).scan_for(&wrong), &wrong).is_none());

    for devices in [
        network.discoverer(SCAN_WINDOW).scan(),
        network.discoverer(LONG_WINDOW).scan_for("idn:factory"),
    ] {
        let device = pick(devices, "idn:factory").unwrap();
        assert_eq!(device.info().stable_id(), id(UNIT_B, 1));
    }
}

#[test]
fn older_service_map_does_not_replace_a_newer_one() {
    let mut unit = Unit::new(UNIT_A, "factory");
    unit.services = vec![(1, DMX, "Fog")];
    // The answer to the first request, when the unit still offered a laser,
    // arrives after the answer to the second.
    unit.reply = |unit, sequences| match sequences {
        [_] => Vec::new(),
        [old, new] => vec![
            unit.service_map(*new),
            Unit::new(unit.unit_id, unit.hostname).service_map(*old),
        ],
        _ => vec![unit.service_map(*sequences.last().unwrap())],
    };
    let network = Network::start(vec![unit]);

    // Long enough to still be listening when the older answer comes in.
    let devices = network.discoverer(SCAN_WINDOW).scan_for("idn:factory");

    assert!(pick(devices, "idn:factory").is_none());
}

#[test]
fn answer_that_comes_after_the_next_request_is_still_used() {
    let mut unit = Unit::new(UNIT_A, "a");
    unit.reply = |unit, sequences| match sequences {
        [.., earlier, _] => vec![unit.service_map(*earlier)],
        _ => Vec::new(),
    };
    let network = Network::start(vec![unit]);

    let wanted = id(UNIT_A, 1);
    let devices = network.discoverer(LONG_WINDOW).scan_for(&wanted);

    assert!(pick(devices, &wanted).is_some());
}

#[test]
fn address_restricted_search_tries_each_address_in_order() {
    let first = Network::start(vec![Unit::new(UNIT_A, "a")]);
    let second = Network::start(vec![Unit::new(UNIT_B, "b")]);
    let third = Network::start(vec![Unit::new(UNIT_B, "b")]);
    let mut discoverer = IdnDiscoverer::with_scan_addresses(vec![
        first.addresses[0],
        second.addresses[0],
        third.addresses[0],
    ])
    .with_scan_timeout(SCAN_WINDOW);

    let wanted = id(UNIT_B, 1);
    assert!(pick(discoverer.scan_for(&wanted), &wanted).is_some());
    assert!(first.scans() >= 1);
    assert_eq!(third.scans(), 0);
}

/// Pseudo-random networks: shared unit ids and hostnames, any mix of services,
/// garbage before answers, units answering for each other. Every id must resolve as a full scan resolves it.
#[test]
fn random_networks_resolve_like_a_full_scan() {
    fn check(seed: u64) {
        let mut state = seed;
        let mut pick_below = |n: u64| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) % n
        };
        let hostnames = ["left", "right", "factory"];
        let units: Vec<Unit> = (0..1 + pick_below(5))
            .map(|_| {
                let mut unit = Unit::new(
                    [0xa0 + pick_below(4) as u8; 16],
                    hostnames[pick_below(3) as usize],
                );
                unit.services = (1..=pick_below(4) as u8)
                    .map(|id| (id, [LASER, DMX][pick_below(2) as usize], "Out"))
                    .collect();
                unit.garbage_first = pick_below(2) == 0;
                unit.crosstalk = pick_below(2) == 0;
                unit
            })
            .collect();
        let label = format!("seed {seed}");
        let network = Network::start(units);

        let full = network.discoverer(SCAN_WINDOW).scan();
        let mut ids: Vec<String> = hostnames.iter().map(|h| format!("idn:{h}")).collect();
        ids.extend(full.iter().map(|d| d.info().stable_id().to_string()));
        ids.push(id([0xa0; 16], 4));

        for wanted in ids {
            let found = pick(network.discoverer(SCAN_WINDOW).scan_for(&wanted), &wanted);
            // A hostname can match several servers; a full scan picks any.
            let expected = full.iter().filter(|d| d.info().answers_to(&wanted));
            match found {
                None => assert_eq!(expected.count(), 0, "{label}: missed {wanted}"),
                Some(found) => assert!(
                    expected
                        .map(|d| format!("{:?}", d.info()))
                        .any(|info| info == format!("{:?}", found.info())),
                    "{label}: {wanted} gave {:?}, not in the full scan",
                    found.info()
                ),
            }
        }
    }

    thread::scope(|scope| {
        // Few at a time: other tests in this binary depend on real time.
        for worker in 0..4 {
            scope.spawn(move || (0..2).for_each(|n| check(worker * 2 + n)));
        }
    });
}
