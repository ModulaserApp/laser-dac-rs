//! Ends IDN output at awkward moments: with chunks still queued, a long chunk
//! half sent, and acknowledgments that come late or never. Everything runs on
//! loopback, and the projector here reads the datagrams itself.

#![cfg(feature = "idn")]

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use laser_dac::protocols::idn::dac::{ServerInfo, ServiceInfo};
use laser_dac::protocols::idn::protocol::{
    IDNCMD_PING_REQUEST, IDNCMD_PING_RESPONSE, IDNCMD_RT_ACKNOWLEDGE, IDNCMD_RT_CNLMSG,
    IDNCMD_RT_CNLMSG_ACKREQ, IDNCMD_RT_CNLMSG_CLOSE, IDNFLG_CONTENTID_CONFIG_LSTFRG,
    IDNVAL_CNKTYPE_LPGRF_WAVE,
};
use laser_dac::protocols::idn::{PointXyrgbi, ServiceType};
use laser_dac::{DacBackend, FifoBackend, IdnBackend, LaserPoint, WriteOutcome};

const PPS: u32 = 30_000;

/// A dark stretch of 30 ms, less what the rounding of its durations can cost.
const DARK_US: u32 = 29_900;

/// Light that arrives this long after the end was asked for was not on its way
/// at that moment.
const LATE: Duration = Duration::from_millis(40);

/// Result code of an acknowledgment: all sessions are in use.
const REFUSED: u8 = 0xEC;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Lit,
    Dark,
    Closed,
}

#[derive(Clone, Copy, Debug)]
struct Packet {
    kind: Kind,
    /// Timestamp of the first point.
    from: u32,
    us: u32,
    last: (i16, i16),
    /// All points are at the same position.
    still: bool,
    at: Instant,
    /// The projector was not behind, so `at` is when the packet arrived.
    on_time: bool,
}

enum Answer {
    Now,
    Late(Duration),
    Never,
    /// An acknowledgment that reports an error.
    Refused,
}

struct Projector {
    addr: SocketAddr,
    packets: Arc<Mutex<Vec<Packet>>>,
    stop: Arc<AtomicBool>,
}

fn read_points(data: &[u8], at: Instant, on_time: bool) -> Option<Packet> {
    let message = data.get(4..)?;
    let content_id = u16::from_be_bytes([*message.get(2)?, *message.get(3)?]);
    if content_id as u8 != IDNVAL_CNKTYPE_LPGRF_WAVE {
        return None;
    }
    let mut offset = 8;
    if content_id & IDNFLG_CONTENTID_CONFIG_LSTFRG != 0 {
        offset += 4 + 4 * *message.get(offset)? as usize;
    }
    let header = message.get(offset..offset + 4)?;
    let points: Vec<_> = message[offset + 4..]
        .chunks_exact(8)
        .map(|p| {
            let position = (
                i16::from_be_bytes([p[0], p[1]]),
                i16::from_be_bytes([p[2], p[3]]),
            );
            (position, p[4..] != [0; 4])
        })
        .collect();
    let (last, _) = *points.last()?;
    Some(Packet {
        kind: if points.iter().any(|(_, lit)| *lit) {
            Kind::Lit
        } else {
            Kind::Dark
        },
        from: u32::from_be_bytes(message[4..8].try_into().unwrap()),
        us: u32::from_be_bytes([0, header[1], header[2], header[3]]),
        last,
        still: points.iter().all(|(position, _)| *position == last),
        at,
        on_time,
    })
}

impl Projector {
    fn new(mut answer: impl FnMut(Kind) -> Answer + Send + 'static) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(1)))
            .unwrap();
        let addr = socket.local_addr().unwrap();
        let packets = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (log, stopped) = (Arc::clone(&packets), Arc::clone(&stop));
        thread::spawn(move || {
            let mut buf = [0; 2048];
            let mut answers: Vec<(Instant, SocketAddr, Vec<u8>)> = Vec::new();
            let mut awake = Instant::now();
            let mut behind = false;
            while !stopped.load(Ordering::SeqCst) {
                answers.retain(|(due, to, reply)| {
                    let waiting = *due > Instant::now();
                    if !waiting {
                        let _ = socket.send_to(reply, to);
                    }
                    waiting
                });
                let received = socket.recv_from(&mut buf);
                let now = Instant::now();
                behind |= now - awake > LATE / 4;
                awake = now;
                let Ok((len, from)) = received else {
                    behind = false;
                    continue;
                };
                let data = &buf[..len];
                match data[0] {
                    IDNCMD_PING_REQUEST => {
                        let mut reply = data.to_vec();
                        reply[0] = IDNCMD_PING_RESPONSE;
                        let _ = socket.send_to(&reply, from);
                    }
                    IDNCMD_RT_CNLMSG | IDNCMD_RT_CNLMSG_ACKREQ => {
                        let Some(packet) = read_points(data, now, !behind) else {
                            continue;
                        };
                        log.lock().unwrap().push(packet);
                        if data[0] == IDNCMD_RT_CNLMSG_ACKREQ {
                            let (due, result) = match answer(packet.kind) {
                                Answer::Now => (now, 0),
                                Answer::Late(delay) => (now + delay, 0),
                                Answer::Never => continue,
                                Answer::Refused => (now, REFUSED),
                            };
                            let mut reply = vec![IDNCMD_RT_ACKNOWLEDGE, data[1], data[2], data[3]];
                            reply.extend([12, result, 0, 0, 0, 0, 0, 255, 0, 0, 0, 0]);
                            answers.push((due, from, reply));
                        }
                    }
                    IDNCMD_RT_CNLMSG_CLOSE => log.lock().unwrap().push(Packet {
                        kind: Kind::Closed,
                        from: 0,
                        us: 0,
                        last: (0, 0),
                        still: true,
                        at: now,
                        on_time: !behind,
                    }),
                    _ => {}
                }
            }
        });
        Self {
            addr,
            packets,
            stop,
        }
    }

    fn connect(&self) -> IdnBackend {
        let mut server = ServerInfo::new([7; 16], "order".into(), (1, 0), 0);
        server.addresses.push(self.addr);
        let service = ServiceInfo {
            service_id: 1,
            service_type: ServiceType::LaserProjector,
            name: "laser".into(),
            flags: 0,
            relay_number: 0,
        };
        server.services.push(service.clone());
        let mut backend = IdnBackend::new(server, service);
        backend.connect().unwrap();
        backend
    }

    fn wait_for(&self, done: impl Fn(&[Packet]) -> bool) -> Vec<Packet> {
        let give_up = Instant::now() + Duration::from_secs(5);
        loop {
            let packets = self.packets.lock().unwrap().clone();
            if done(&packets) {
                return packets;
            }
            assert!(Instant::now() < give_up, "timed out: {}", brief(&packets));
            thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for Projector {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn brief(packets: &[Packet]) -> String {
    packets
        .iter()
        .map(|p| match p.kind {
            Kind::Lit => 'L',
            Kind::Dark => 'd',
            Kind::Closed => 'C',
        })
        .collect()
}

fn count(packets: &[Packet], kind: Kind) -> usize {
    packets.iter().filter(|p| p.kind == kind).count()
}

fn dark_us(packets: &[Packet]) -> u32 {
    let dark = packets.iter().filter(|p| p.kind == Kind::Dark);
    dark.map(|p| p.us).sum()
}

/// `n` lit points from left to right.
fn sweep(n: usize, y: f32) -> Vec<LaserPoint> {
    (0..n)
        .map(|i| {
            let x = -0.9 + 1.8 * i as f32 / n as f32;
            LaserPoint::new(x, y, 65535, 65535, 65535, 65535)
        })
        .collect()
}

fn write(backend: &mut IdnBackend, points: &[LaserPoint]) {
    let written = backend.try_write_points(PPS, points).unwrap();
    assert_eq!(written, WriteOutcome::Written);
}

/// Answers dark packets at once, and lit ones as `lit` says.
fn answer_lit(mut lit: impl FnMut() -> Answer) -> impl FnMut(Kind) -> Answer {
    move |kind| match kind {
        Kind::Lit => lit(),
        _ => Answer::Now,
    }
}

#[test]
fn an_empty_write_does_not_cancel_a_stop() {
    let late = || Answer::Late(Duration::from_millis(40));
    let projector = Projector::new(answer_lit(late));
    let mut backend = projector.connect();
    write(&mut backend, &sweep(40, 0.0));
    projector.wait_for(|p| count(p, Kind::Lit) > 0);
    backend.stop().unwrap();
    write(&mut backend, &[]);
    projector.wait_for(|p| dark_us(p) >= DARK_US);
}

#[test]
fn new_output_after_a_stop_follows_dark_points() {
    let late = || Answer::Late(Duration::from_millis(40));
    let projector = Projector::new(answer_lit(late));
    let mut backend = projector.connect();
    write(&mut backend, &sweep(40, 0.0));
    projector.wait_for(|p| count(p, Kind::Lit) == 1);
    backend.stop().unwrap();
    write(&mut backend, &sweep(40, 0.5));
    let packets = projector.wait_for(|p| count(p, Kind::Lit) == 2);
    assert!(dark_us(&packets) >= DARK_US, "{}", brief(&packets));
}

fn assert_times_go_forward(packets: &[Packet], context: &str) {
    for pair in packets.windows(2) {
        let (before, after) = (&pair[0], &pair[1]);
        assert!(
            after.from >= before.from + before.us,
            "{context}: {:?} at {} us after {:?} until {} us",
            after.kind,
            after.from,
            before.kind,
            before.from + before.us
        );
    }
}

/// 3,000 points at 15,000 per second take 200 ms, but leave at once. The end
/// comes while the projector still has most of them to draw.
#[test]
fn dark_points_come_after_light_that_was_sent_ahead() {
    for disconnect in [false, true] {
        let projector = Projector::new(|_| Answer::Now);
        let mut backend = projector.connect();
        let written = backend.try_write_points(15_000, &sweep(3_000, 0.0));
        assert_eq!(written.unwrap(), WriteOutcome::Written);
        projector.wait_for(|p| p.iter().map(|p| p.us).sum::<u32>() >= 199_000);
        thread::sleep(Duration::from_millis(80));
        if disconnect {
            backend.disconnect().unwrap();
        } else {
            backend.stop().unwrap();
        }
        let packets = projector.wait_for(|p| dark_us(p) >= DARK_US);
        let points: Vec<_> = packets
            .into_iter()
            .filter(|p| p.kind != Kind::Closed)
            .collect();
        assert_times_go_forward(&points, &format!("disconnect={disconnect}"));
    }
}

/// A projector that refuses the points has answered: there is nothing to wait
/// for.
#[test]
fn a_refusal_counts_as_a_missed_answer_at_once() {
    let mut fastest = Duration::MAX;
    for _ in 0..5 {
        let projector = Projector::new(|_| Answer::Refused);
        let mut backend = projector.connect();
        let begin = Instant::now();
        while backend.try_write_points(PPS, &sweep(20, 0.0)).is_ok() {
            assert!(begin.elapsed() < Duration::from_secs(5), "still connected");
            thread::sleep(Duration::from_millis(1));
        }
        fastest = fastest.min(begin.elapsed());
    }
    // Four missed answers take 400 ms.
    assert!(fastest < Duration::from_millis(200), "took {fastest:?}");
}

fn late_light(packets: &[Packet], asked: Instant) -> usize {
    packets
        .iter()
        .filter(|p| p.kind == Kind::Lit && p.on_time && p.at > asked + LATE)
        .count()
}

#[test]
fn disconnect_skips_queued_light() {
    let mut late = 0;
    let mut fastest = Duration::MAX;
    for _ in 0..5 {
        let projector = Projector::new(|_| Answer::Never);
        let mut backend = projector.connect();
        write(&mut backend, &sweep(179, 0.0));
        projector.wait_for(|p| count(p, Kind::Lit) > 0);
        for _ in 0..8 {
            let _ = backend.try_write_points(PPS, &sweep(179, 0.5)).unwrap();
        }
        let asked = Instant::now();
        backend.disconnect().unwrap();
        fastest = fastest.min(asked.elapsed());
        let packets = projector.wait_for(|p| count(p, Kind::Closed) > 0);
        late += late_light(&packets, asked);
    }
    // A datagram that was being sent can be held up on a busy machine.
    assert!(late <= 1, "{late} lit packets after the disconnect");
    assert!(fastest < Duration::from_millis(250), "took {fastest:?}");
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

/// How many stops came before the chunk that a lit packet belongs to.
fn stops_before(chunks: &[(i16, usize)], packet: &Packet) -> usize {
    let chunk = chunks.iter().find(|(y, _)| *y == packet.last.1);
    chunk.expect("light that was never written").1
}

/// One backend, written to and stopped in a random order. Returns how long the
/// final disconnect or drop took if the projector never answered.
fn random_order(seed: u64) -> Option<Duration> {
    let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let dead = random.below(4) == 0;
    let (lost, delayed) = (random.below(4), random.below(4));
    let mut answers = Random(random.0.rotate_left(23) | 1);
    let projector = Projector::new(move |_| {
        if dead || answers.below(4) < lost {
            Answer::Never
        } else if answers.below(4) < delayed {
            Answer::Late(Duration::from_millis(answers.below(130)))
        } else {
            Answer::Now
        }
    });
    let mut backend = projector.connect();

    // The height of every accepted chunk on the wire, and the stops before it.
    let mut chunks: Vec<(i16, usize)> = Vec::new();
    let mut stops: Vec<Instant> = Vec::new();
    for step in 0..3 + random.below(12) {
        match random.below(10) {
            0..=5 => {
                const SIZES: [usize; 11] = [0, 0, 1, 19, 20, 100, 176, 179, 180, 500, 3_000];
                let size = SIZES[random.below(SIZES.len() as u64) as usize];
                let points = sweep(size, -0.9 + 0.1 * step as f32);
                match backend.try_write_points(PPS, &points) {
                    Ok(WriteOutcome::Written) => {
                        let height = points.first().map(|p| PointXyrgbi::from(p).y);
                        chunks.extend(height.map(|y| (y, stops.len())));
                    }
                    Ok(WriteOutcome::WouldBlock) => {}
                    // The backend gave up on a projector that does not answer.
                    Err(_) => break,
                }
            }
            6 | 7 => thread::sleep(Duration::from_millis(random.below(13))),
            _ => {
                backend.stop().unwrap();
                stops.push(Instant::now());
            }
        }
    }
    let ended = Instant::now();
    if random.below(2) == 0 {
        backend.disconnect().unwrap();
    } else {
        drop(backend);
    }
    let took = ended.elapsed();

    let mut packets = projector.wait_for(|p| count(p, Kind::Closed) > 0);
    let closed = packets.iter().position(|p| p.kind == Kind::Closed);
    packets.truncate(closed.unwrap());
    let context = format!("seed {seed}: {}", brief(&packets));
    assert_times_go_forward(&packets, &context);

    let mut light: Option<Packet> = None;
    let mut dark = 0;
    for packet in &packets {
        match packet.kind {
            Kind::Lit => {
                let now = stops_before(&chunks, packet);
                if let Some(before) = light.map(|light| stops_before(&chunks, &light)) {
                    assert!(now >= before, "{context}: light from before a stop");
                    if now > before {
                        assert!(dark >= DARK_US, "{context}: only {dark} us between");
                    } else {
                        assert_eq!(dark, 0, "{context}: light goes on after a stop");
                    }
                }
                light = Some(*packet);
                dark = 0;
            }
            _ => {
                let light = light.unwrap_or_else(|| panic!("{context}: dark points first"));
                assert!(packet.still, "{context}: dark points move");
                assert_eq!(packet.last, light.last, "{context}: dark points jumped");
                dark += packet.us;
            }
        }
    }
    assert!(light.is_none() || dark > 0, "{context}: ends lit");

    for (index, asked) in stops.iter().chain([&ended]).enumerate() {
        let old: Vec<_> = packets
            .iter()
            .filter(|p| p.kind == Kind::Lit && stops_before(&chunks, p) <= index)
            .copied()
            .collect();
        let late = late_light(&old, *asked);
        assert!(late <= 1, "{context}: {late} lit packets after end {index}");
    }
    (dead && !packets.is_empty()).then_some(took)
}

/// After a stop or the end no more light leaves, except the datagram being sent.
/// Dark points stand where the last light was, separate the light before and
/// after a stop, and are the last thing before the close.
#[test]
fn output_ends_dark_in_any_order() {
    let workers: Vec<_> = (0..8)
        .map(|worker| {
            thread::spawn(move || {
                (0..25)
                    .filter_map(|i| random_order(1 + worker + 8 * i))
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let mut unanswered: Vec<Duration> = Vec::new();
    for worker in workers {
        unanswered.extend(worker.join().unwrap());
    }
    // The middle one, because a busy machine can hold up single rounds.
    unanswered.sort();
    let middle = unanswered[unanswered.len() / 2];
    assert!(middle < Duration::from_millis(250), "took {middle:?}");
}
