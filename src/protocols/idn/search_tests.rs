//! [`Search`] against slow, unreliable and hostile servers, in simulated time.
//!
//! The yardstick is [`full_scan`], a model of what `ServerScanner::scan` sends
//! to one server and accepts from it. A device that answers the full scan with a
//! complete map must answer the search too, and [`search`] itself checks that every search ends in
//! time and asks no server too often.
//!
//! One thing neither can promise: a service that appears or moves while the
//! search runs. It is found if it is there before the window closes.

use super::discovery::{has_id, may_have_id};
use super::discovery_tests::{cut_off, id, Unit, DMX, LASER};
use super::search::{Search, Step};
use super::{SCAN_BURSTS, SERVICEMAP_ATTEMPTS, SERVICEMAP_TIMEOUT};
use std::cell::Cell;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const HOSTNAME: &str = "shared";
const ANY: &str = "idn:shared";
const ALWAYS: u32 = u32::MAX;

/// All times are in milliseconds since the first scan request.
const WINDOW: u64 = 500;
const TIMEOUT: u64 = SERVICEMAP_TIMEOUT.as_millis() as u64;
const POLL: u64 = 5;
/// The limit that [`Search`] promises. Each of its waits may run one poll over.
const LIMIT: u64 = WINDOW + (TIMEOUT + POLL) * (SERVICEMAP_ATTEMPTS as u64 + 1) + POLL;

#[derive(Clone, Debug)]
struct Server {
    number: u8,
    /// Which service is the laser, and from when. 0 is none.
    lasers: Vec<(u64, u8)>,
    /// Delay of a scan answer that costs the server no work.
    scan_delay: u64,
    /// Work per request. Requests are handled one after the other.
    scan_work: u64,
    map_work: u64,
    /// One way.
    latency: u64,
    /// Requests that arrive between these times are lost.
    deaf: (u64, u64),
    /// This many service-map requests are lost, counted from the first.
    lost_maps: u32,
    /// How many service-map requests it answers before it falls silent.
    answers: u32,
    /// This many of its service maps are cut off, counted from the first. That
    /// hides service 2.
    cut_off: u32,
    busy_until: u64,
}

struct Answer {
    arrives: u64,
    laser: u8,
    cut_off: bool,
}

impl Server {
    fn new(number: u8) -> Self {
        Self {
            number,
            lasers: vec![(0, 1)],
            scan_delay: 0,
            scan_work: 0,
            map_work: 0,
            latency: 0,
            deaf: (0, 0),
            lost_maps: 0,
            answers: ALWAYS,
            cut_off: 0,
            busy_until: 0,
        }
    }

    fn silent(number: u8, scan_delay: u64) -> Self {
        Self {
            scan_delay,
            lost_maps: ALWAYS,
            ..Self::new(number)
        }
    }

    fn is_reliable(&self) -> bool {
        self.deaf == (0, 0) && self.lost_maps == 0 && self.answers == ALWAYS
    }

    fn address(&self) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, self.number], 7255))
    }

    fn unit_id(&self) -> [u8; 16] {
        [self.number; 16]
    }

    fn laser_at(&self, time: u64) -> u8 {
        let current = self.lasers.iter().rfind(|(from, _)| *from <= time);
        current.unwrap().1
    }

    /// The id this server offers at `time`, if it is the wanted one.
    fn wanted_id(&self, wanted: &str, laser: u8) -> Option<String> {
        let offered = id(self.unit_id(), laser);
        (laser != 0 && (wanted == ANY || wanted == offered)).then_some(offered)
    }

    fn work(&mut self, sent: u64, work: u64) -> Option<u64> {
        let arrives = sent + self.latency;
        if (self.deaf.0..self.deaf.1).contains(&arrives) {
            return None;
        }
        self.busy_until = self.busy_until.max(arrives) + work;
        Some(self.busy_until)
    }

    /// When the answer to a scan request arrives.
    fn scan(&mut self, sent: u64) -> Option<u64> {
        let done = self.work(sent, self.scan_work)?;
        Some(done + self.scan_delay + self.latency)
    }

    fn service_map(&mut self, sent: u64) -> Option<Answer> {
        if self.lost_maps > 0 {
            self.lost_maps -= 1;
            return None;
        }
        if self.answers == 0 {
            return None;
        }
        let done = self.work(sent, self.map_work)?;
        self.answers -= 1;
        let cut_off = self.cut_off > 0;
        self.cut_off = self.cut_off.saturating_sub(1);
        Some(Answer {
            arrives: done + self.latency,
            laser: self.laser_at(done),
            cut_off,
        })
    }

    fn unit(&self, laser: u8) -> Unit {
        let kind = |service| if service == laser { LASER } else { DMX };
        let mut unit = Unit::new(self.unit_id(), HOSTNAME);
        unit.services = vec![(1, kind(1), "One"), (2, kind(2), "Two")];
        unit
    }
}

struct Outcome {
    /// Id of the device that was found.
    found: Option<String>,
    ended: u64,
    /// When each service-map request was sent, and to which server.
    asked: Vec<(u8, u64)>,
    /// Whether the service map it was found with was cut off.
    cut_off: bool,
}

/// What a full scan learns from one server.
fn full_scan(mut server: Server, wanted: &str) -> Outcome {
    let answers: Vec<Option<u64>> = (0..SCAN_BURSTS as u64)
        .map(|burst| (burst * WINDOW).div_ceil(SCAN_BURSTS as u64))
        .map(|sent| server.scan(sent.next_multiple_of(POLL)))
        .collect();
    let mut outcome = Outcome {
        found: None,
        ended: WINDOW,
        asked: Vec::new(),
        cut_off: false,
    };
    if !answers.into_iter().flatten().any(|at| at < WINDOW) {
        return outcome;
    }
    for _ in 0..SERVICEMAP_ATTEMPTS {
        let sent = outcome.ended;
        outcome.asked.push((server.number, sent));
        outcome.ended = sent + TIMEOUT;
        if let Some(answer) = server.service_map(sent) {
            if answer.arrives < sent + TIMEOUT {
                outcome.ended = answer.arrives;
                outcome.cut_off = answer.cut_off;
                if !(answer.cut_off && answer.laser == 2) {
                    outcome.found = server.wanted_id(wanted, answer.laser);
                }
                break;
            }
        }
    }
    outcome
}

struct InFlight {
    arrives: u64,
    from: SocketAddr,
    /// Sequence number, for a service map.
    answers: Option<u16>,
    packet: Vec<u8>,
}

/// How the network misbehaves on top of what its servers do.
#[derive(Clone, Copy, Default)]
struct Trouble {
    /// The searching process stands still between these times.
    stall: Option<(u64, u64)>,
    /// How long the searching process takes to send a service-map request.
    slow_send: u64,
    /// Each service-map request is answered by the next server too, at once.
    crosstalk: bool,
}

/// Run the real search.
fn search(mut servers: Vec<Server>, wanted: &str, trouble: Trouble) -> Outcome {
    let start = Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let mut search = Search::new(
        start,
        Duration::from_millis(WINDOW),
        |server| may_have_id(server, wanted),
        |server| has_id(server, wanted),
    );
    let mut in_flight: Vec<InFlight> = Vec::new();
    // Service-map requests without an answer: address, sequence number, time.
    let mut open: Vec<(SocketAddr, u16, u64)> = Vec::new();
    let mut sequence = 0u16;
    let mut asked = Vec::new();
    let mut now = 0;
    // Time that the process itself has lost.
    let mut late = 0;

    let found = 'search: loop {
        in_flight.sort_by_key(|datagram| datagram.arrives);
        let later = in_flight.split_off(in_flight.partition_point(|d| d.arrives <= now));
        for datagram in std::mem::replace(&mut in_flight, later) {
            open.retain(|(address, sequence, _)| {
                (*address, Some(*sequence)) != (datagram.from, datagram.answers)
            });
            let hit = search.receive(&datagram.packet, datagram.from);
            if hit.is_some() {
                break 'search hit;
            }
        }

        let (mut scan, service_maps) = match search.step(at(now)) {
            Step::Done => break None,
            Step::Send { scan, service_maps } => (scan, service_maps),
        };
        scan |= now == 0;
        if scan {
            for server in &mut servers {
                if let Some(arrives) = server.scan(now) {
                    in_flight.push(InFlight {
                        arrives,
                        from: server.address(),
                        answers: None,
                        packet: server.unit(0).scan_response(0),
                    });
                }
            }
        }
        let clock = Cell::new(now);
        let send = |address: SocketAddr| {
            clock.set(clock.get() + trouble.slow_send);
            late += trouble.slow_send;
            let now = clock.get();
            assert!(
                !open
                    .iter()
                    .any(|(to, _, sent)| *to == address && now < sent + TIMEOUT),
                "asked {address} again at {now} ms, before its last request had its time"
            );
            open.push((address, sequence, now));

            let index = servers.iter().position(|s| s.address() == address).unwrap();
            asked.push((servers[index].number, now));
            if trouble.crosstalk && servers.len() > 1 {
                let other = &servers[(index + 1) % servers.len()];
                in_flight.push(InFlight {
                    arrives: now,
                    from: other.address(),
                    answers: Some(sequence),
                    packet: other.unit(other.laser_at(now)).service_map(sequence),
                });
            }
            let server = &mut servers[index];
            if let Some(answer) = server.service_map(now) {
                let map = server.unit(answer.laser).service_map(sequence);
                in_flight.push(InFlight {
                    arrives: answer.arrives,
                    from: address,
                    answers: Some(sequence),
                    packet: if answer.cut_off { cut_off(map) } else { map },
                });
            }
            sequence += 1;
            sequence - 1
        };
        search.ask(service_maps, send, || at(clock.get()));

        now = clock.get() + POLL;
        if let Some((_, until)) = trouble
            .stall
            .filter(|(from, to)| (from..to).contains(&&now))
        {
            late += until - now;
            now = until;
        }
        assert!(now <= LIMIT + late, "the search goes on after {LIMIT} ms");
    };

    Outcome {
        found: found.map(|server| {
            let laser = server.find_laser_projector().unwrap();
            id(server.unit_id, laser.service_id)
        }),
        ended: now,
        asked,
        cut_off: false,
    }
}

fn search_calmly(servers: Vec<Server>, wanted: &str) -> Outcome {
    search(servers, wanted, Trouble::default())
}

#[test]
fn slow_server_is_asked_once_and_found_before_a_full_scan_would() {
    let server = Server {
        scan_delay: 300,
        map_work: 360,
        ..Server::new(1)
    };

    assert_eq!(full_scan(server.clone(), ANY).ended, 860);

    let outcome = search_calmly(vec![server], ANY);
    assert_eq!(outcome.found, Some(id([1; 16], 1)));
    assert_eq!(outcome.asked, [(1, 300)]);
    assert_eq!(outcome.ended, 660);
}

#[test]
fn as_many_lost_service_maps_are_survived_as_in_a_full_scan() {
    for scan_delay in (0..WINDOW).step_by(10) {
        let server = Server {
            scan_delay,
            map_work: 380,
            lost_maps: SERVICEMAP_ATTEMPTS - 1,
            ..Server::new(1)
        };
        assert!(full_scan(server.clone(), ANY).found.is_some());
        let outcome = search_calmly(vec![server], ANY);
        assert!(outcome.found.is_some(), "scan answer after {scan_delay} ms");
    }
}

#[test]
fn server_that_drops_out_is_asked_as_late_as_in_a_full_scan() {
    for back_at in [900, 1100, 1300] {
        for scan_delay in (10..WINDOW).step_by(10) {
            let server = Server {
                scan_delay,
                // Hears the first scan request and nothing else for a while.
                deaf: (1, back_at),
                ..Server::new(1)
            };
            assert!(full_scan(server.clone(), ANY).found.is_some());
            let outcome = search_calmly(vec![server], ANY);
            assert!(
                outcome.found.is_some(),
                "{scan_delay} ms, back at {back_at} ms"
            );
        }
    }
}

#[test]
fn incomplete_map_does_not_rule_a_server_out() {
    // One request before the window closes, one repeat, and the first one after.
    let server = Server {
        lasers: vec![(0, 2)],
        cut_off: 3,
        ..Server::new(1)
    };
    let outcome = search_calmly(vec![server], ANY);
    assert_eq!(outcome.found, Some(id([1; 16], 2)));
}

#[test]
fn stall_between_requests_costs_no_attempt() {
    for scan_delay in (0..WINDOW).step_by(10) {
        for from in (5..1500).step_by(15) {
            let server = Server {
                scan_delay,
                lost_maps: SERVICEMAP_ATTEMPTS - 1,
                ..Server::new(1)
            };
            let trouble = Trouble {
                stall: Some((from, from + 85)),
                ..Trouble::default()
            };
            let outcome = search(vec![server], ANY, trouble);
            assert!(
                outcome.found.is_some(),
                "scan answer after {scan_delay} ms, stall at {from} ms"
            );
        }
    }
}

#[test]
fn answers_that_arrive_during_a_stall_count() {
    let server = Server {
        map_work: 100,
        ..Server::new(1)
    };
    for from in (5..300).step_by(5) {
        let trouble = Trouble {
            stall: Some((from, 10_000)),
            ..Trouble::default()
        };
        assert!(search(vec![server.clone()], ANY, trouble).found.is_some());
    }
}

#[test]
fn servers_that_keep_appearing_do_not_keep_the_search_going() {
    // One every 300 ms. None of them ever sends its service map.
    let servers = (0..200)
        .map(|n| Server::silent(n + 1, n as u64 * 300))
        .collect();

    let outcome = search_calmly(servers, ANY);

    assert_eq!(outcome.found, None);
    assert!(outcome.asked.iter().all(|(number, _)| *number <= 2));
}

#[test]
fn service_that_moves_before_the_window_closes_is_followed() {
    let server = Server {
        scan_delay: 300,
        map_work: 250,
        // The answer to the request of 300 ms was put together before this.
        lasers: vec![(0, 1), (560, 2)],
        cut_off: 1,
        ..Server::new(1)
    };
    let outcome = search_calmly(vec![server], ANY);
    assert_eq!(outcome.asked, [(1, 300), (1, 550)]);
    assert_eq!(outcome.found, Some(id([1; 16], 2)));
}

#[test]
fn incomplete_map_is_used_if_the_server_never_sends_a_complete_one() {
    let server = Server {
        cut_off: ALWAYS,
        ..Server::new(1)
    };
    let expected = Some(id([1; 16], 1));
    assert_eq!(full_scan(server.clone(), ANY).found, expected);
    assert_eq!(search_calmly(vec![server], ANY).found, expected);
}

#[test]
fn early_incomplete_map_of_a_server_that_falls_silent_is_not_used() {
    let server = Server {
        lasers: vec![(0, 1), (490, 2)],
        cut_off: 1,
        answers: 1,
        ..Server::new(1)
    };
    assert_eq!(search_calmly(vec![server], ANY).found, None);
}

#[test]
fn time_for_an_answer_starts_when_the_request_has_gone_out() {
    let server = Server {
        map_work: 390,
        ..Server::new(1)
    };
    let trouble = Trouble {
        slow_send: 300,
        ..Trouble::default()
    };
    let outcome = search(vec![server], ANY, trouble);
    assert_eq!(outcome.asked, [(1, 305)]);
    assert_eq!(outcome.found, Some(id([1; 16], 1)));
}

#[test]
fn services_that_appear_before_the_window_closes_are_seen() {
    for scan_delay in (0..WINDOW).step_by(20) {
        for from in (0..=WINDOW).step_by(20) {
            for map_work in [0, 100, 390] {
                let server = Server {
                    scan_delay,
                    map_work,
                    lasers: vec![(0, 0), (from, 1)],
                    ..Server::new(1)
                };
                assert!(full_scan(server.clone(), ANY).found.is_some());
                let outcome = search_calmly(vec![server.clone()], ANY);
                assert!(outcome.found.is_some(), "{server:?}");
            }
        }
    }
}

#[test]
fn search_without_candidates_ends_with_the_window() {
    assert_eq!(search_calmly(Vec::new(), ANY).ended, WINDOW);
    let other = id([2; 16], 1);
    assert_eq!(search_calmly(vec![Server::new(1)], &other).ended, WINDOW);
    // The unit is there but lacks the service.
    let missing = id([1; 16], 9);
    let outcome = search_calmly(vec![Server::new(1)], &missing);
    assert!(outcome.ended <= WINDOW + POLL);
}

#[test]
fn random_networks_give_the_device_a_full_scan_gives() {
    let mut state = 1u64;
    let mut below = |n: u64| {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) % n
    };
    let (mut found, mut slow, mut one_right_answer) = (0, 0, 0);
    for round in 0..5_000 {
        let servers: Vec<Server> = (1..=1 + below(3) as u8)
            .map(|number| {
                let mut server = Server {
                    lasers: vec![(0, below(3) as u8)],
                    scan_delay: below(2) * below(520),
                    scan_work: below(2) * below(200),
                    map_work: below(450),
                    latency: below(2) * below(120),
                    cut_off: [0, 0, 1, ALWAYS][below(4) as usize],
                    ..Server::new(number)
                };
                match below(5) {
                    0 => {
                        let from = below(600);
                        server.deaf = (from, from + below(1300));
                    }
                    1 => server.lost_maps = below(4) as u32,
                    2 => server.answers = 1,
                    _ => {}
                }
                server
            })
            .collect();
        let wanted = match below(2) {
            0 => ANY.to_string(),
            _ => id([1; 16], 1 + below(2) as u8),
        };
        let trouble = Trouble {
            crosstalk: below(2) == 0,
            ..Trouble::default()
        };

        let right: Vec<String> = servers
            .iter()
            .filter_map(|server| server.wanted_id(&wanted, server.laser_at(0)))
            .collect();
        // An unreliable server that only has an incomplete map to give may be
        // left to the full scan.
        let answers_full_scan = servers.iter().any(|server| {
            let full = full_scan(server.clone(), &wanted);
            full.found.is_some() && (!full.cut_off || server.is_reliable())
        });
        let outcome = search(servers.clone(), &wanted, trouble);

        match &outcome.found {
            Some(device) => assert!(
                right.contains(device),
                "round {round}: {device} is not {wanted}, which is one of {right:?}: {servers:#?}"
            ),
            None => assert!(
                !answers_full_scan,
                "round {round}: only a full scan finds {wanted} in {servers:#?}"
            ),
        }
        found += answers_full_scan as u32;
        slow += (answers_full_scan && servers.iter().all(|s| s.map_work > 200)) as u32;
        one_right_answer += (outcome.found.is_some() && right.len() == 1) as u32;
    }
    // The rounds must be about something.
    assert!(found > 1_000 && slow > 100 && one_right_answer > 1_000);
}
