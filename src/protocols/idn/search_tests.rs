//! [`Search`] against slow and unreliable servers, in simulated time.
//!
//! The yardstick is [`full_scan`], a model of what `ServerScanner::scan` sends
//! and accepts. Whatever answers the full scan must answer the search too.
//!
//! One thing neither can promise: a server that starts to offer its laser while
//! it is being searched for. It is found if it is asked late enough, and a full
//! scan may ask late by chance, because it questions one server at a time.

use super::discovery_tests::{cut_off, Unit, DMX, LASER};
use super::search::Search;
use super::{SCAN_BURSTS, SERVICEMAP_ATTEMPTS, SERVICEMAP_TIMEOUT};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const HOSTNAME: &str = "wanted";
const POLL: u64 = 5;

/// All times are in milliseconds since the first scan request.
#[derive(Clone, Debug, Default)]
struct Server {
    number: u8,
    /// Delay of a scan answer that costs the server no work.
    scan_delay: u64,
    /// Work per request. Requests are handled one after the other.
    scan_work: u64,
    map_work: u64,
    /// One way.
    latency: u64,
    /// Requests that arrive earlier are lost.
    deaf_until: u64,
    /// This many service-map requests are lost, counted from the first.
    lost_maps: u32,
    /// Until then the server lists no laser service.
    laser_from: u64,
    cuts_off_maps: bool,
    busy_until: u64,
}

impl Server {
    fn address(&self) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, self.number], 7255))
    }

    fn work(&mut self, sent: u64, work: u64) -> Option<u64> {
        let arrives = sent + self.latency;
        if arrives < self.deaf_until {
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

    /// When the answer to a service-map request arrives, and if it lists a laser.
    fn service_map(&mut self, sent: u64) -> Option<(u64, bool)> {
        if self.lost_maps > 0 {
            self.lost_maps -= 1;
            return None;
        }
        let done = self.work(sent, self.map_work)?;
        Some((done + self.latency, done >= self.laser_from))
    }

    fn unit(&self, laser: bool) -> Unit {
        let mut unit = Unit::new([self.number; 16], HOSTNAME);
        // The part that is cut off is the second service.
        unit.services = vec![
            (1, if laser { LASER } else { DMX }, "Main"),
            (2, DMX, "Fog"),
        ];
        unit
    }
}

struct Outcome {
    /// Number of the server that was found.
    found: Option<u8>,
    ended: u64,
    /// When each service-map request was sent, and to which server.
    asked: Vec<(u8, u64)>,
}

fn millis(duration: Duration) -> u64 {
    duration.as_millis() as u64
}

/// What a full scan followed by picking the wanted device does.
fn full_scan(mut servers: Vec<Server>, window: u64) -> Outcome {
    let timeout = millis(SERVICEMAP_TIMEOUT);
    let mut heard = Vec::new();
    for server in &mut servers {
        let answers: Vec<Option<u64>> = (0..SCAN_BURSTS as u64)
            .map(|burst| (burst * window).div_ceil(SCAN_BURSTS as u64))
            .map(|sent| server.scan(sent.next_multiple_of(POLL)))
            .collect();
        if answers.into_iter().flatten().any(|at| at < window) {
            heard.push(server);
        }
    }

    let mut outcome = Outcome {
        found: None,
        ended: window,
        asked: Vec::new(),
    };
    for server in heard {
        for _ in 0..SERVICEMAP_ATTEMPTS {
            let sent = outcome.ended;
            outcome.asked.push((server.number, sent));
            outcome.ended = sent + timeout;
            if let Some((at, laser)) = server.service_map(sent) {
                if at < sent + timeout {
                    outcome.ended = at;
                    if laser {
                        outcome.found = outcome.found.or(Some(server.number));
                    }
                    break;
                }
            }
        }
    }
    outcome
}

/// Run the real search. `stall` makes the process miss everything in between.
fn search(mut servers: Vec<Server>, window: u64, stall: Option<(u64, u64)>) -> Outcome {
    let start = Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let mut search = Search::new(
        start,
        Duration::from_millis(window),
        |server| server.hostname == HOSTNAME,
        |server| server.find_laser_projector().is_some(),
    );
    let mut in_flight: Vec<(u64, SocketAddr, Vec<u8>)> = Vec::new();
    let mut sequence = 0u16;
    let mut asked = Vec::new();
    let mut now = 0;

    loop {
        in_flight.sort_by_key(|(arrives, ..)| *arrives);
        let later = in_flight.split_off(in_flight.partition_point(|(arrives, ..)| *arrives <= now));
        for (_, address, packet) in std::mem::replace(&mut in_flight, later) {
            if let Some(server) = search.receive(at(now), &packet, address) {
                return Outcome {
                    found: Some(server.unit_id[0]),
                    ended: now,
                    asked,
                };
            }
        }

        if search.is_over(at(now)) {
            return Outcome {
                found: None,
                ended: now,
                asked,
            };
        }
        if now == 0 || search.repeat_scan(at(now)) {
            for server in &mut servers {
                if let Some(arrives) = server.scan(now) {
                    let packet = server.unit(true).scan_response(0);
                    in_flight.push((arrives, server.address(), packet));
                }
            }
        }
        for (unit_id, address) in search.service_maps_due(at(now)) {
            let server = servers.iter_mut().find(|s| s.number == unit_id[0]).unwrap();
            asked.push((server.number, now));
            search.requested(at(now), unit_id, address, sequence);
            if let Some((arrives, laser)) = server.service_map(now) {
                let mut packet = server.unit(laser).service_map(sequence);
                if server.cuts_off_maps {
                    packet = cut_off(packet);
                }
                in_flight.push((arrives, address, packet));
            }
            sequence += 1;
        }

        now += POLL;
        if let Some((_, until)) = stall.filter(|&(from, until)| (from..until).contains(&now)) {
            now = until;
        }
        assert!(now < 60_000, "the search never ends");
    }
}

/// Only for servers that leave no request answered but unsatisfied: those may be
/// asked again at once.
fn gaps_respect_the_timeout(outcome: &Outcome) -> bool {
    outcome.asked.iter().enumerate().all(|(i, (number, sent))| {
        let next = outcome.asked[i + 1..].iter().find(|(n, _)| n == number);
        next.is_none_or(|(_, next)| next - sent >= millis(SERVICEMAP_TIMEOUT))
    })
}

#[test]
fn slow_server_is_asked_once_and_found_before_a_full_scan_would() {
    let server = Server {
        number: 1,
        scan_delay: 300,
        map_work: 360,
        ..Server::default()
    };

    assert_eq!(full_scan(vec![server.clone()], 500).ended, 860);

    let outcome = search(vec![server], 500, None);
    assert_eq!(outcome.found, Some(1));
    assert_eq!(outcome.asked, [(1, 300)]);
    assert_eq!(outcome.ended, 660);
}

#[test]
fn as_many_lost_service_maps_are_survived_as_in_a_full_scan() {
    for scan_delay in (0..500).step_by(5) {
        let server = Server {
            number: 1,
            scan_delay,
            map_work: 380,
            lost_maps: SERVICEMAP_ATTEMPTS - 1,
            ..Server::default()
        };
        assert_eq!(full_scan(vec![server.clone()], 500).found, Some(1));
        let outcome = search(vec![server], 500, None);
        assert_eq!(outcome.found, Some(1), "scan answer after {scan_delay} ms");
    }
}

#[test]
fn services_that_appear_before_the_window_closes_are_seen() {
    for scan_delay in (0..500).step_by(20) {
        for laser_from in (0..=500).step_by(20) {
            for map_work in [0, 100, 390] {
                let server = Server {
                    number: 1,
                    scan_delay,
                    map_work,
                    laser_from,
                    ..Server::default()
                };
                assert_eq!(full_scan(vec![server.clone()], 500).found, Some(1));
                let outcome = search(vec![server.clone()], 500, None);
                assert_eq!(outcome.found, Some(1), "{server:?}");
            }
        }
    }
}

#[test]
fn silent_and_unsuitable_servers_take_no_longer_than_in_a_full_scan() {
    let silent = Server {
        number: 1,
        lost_maps: u32::MAX,
        ..Server::default()
    };
    let unsuitable = Server {
        number: 2,
        laser_from: u64::MAX,
        ..Server::default()
    };
    for scan_delay in (0..500).step_by(5) {
        for server in [&silent, &unsuitable] {
            let server = Server {
                scan_delay,
                ..server.clone()
            };
            let full = full_scan(vec![server.clone()], 500);
            let outcome = search(vec![server], 500, None);
            assert_eq!((full.found, outcome.found), (None, None));
            // The last request may wait for the one before it to have its time.
            assert!(outcome.ended <= full.ended + 50 + 2 * POLL);
        }
    }
    assert_eq!(search(Vec::new(), 500, None).ended, 500);
}

#[test]
fn answers_that_arrive_during_a_stall_count() {
    let server = Server {
        number: 1,
        map_work: 100,
        ..Server::default()
    };
    for from in (5..300).step_by(5) {
        let stall = Some((from, 10_000));
        assert_eq!(search(vec![server.clone()], 500, stall).found, Some(1));
    }
}

#[test]
fn whatever_answers_a_full_scan_answers_the_search() {
    let mut state = 1u64;
    let mut below = |n: u64| {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) % n
    };
    let (mut found, mut slow, mut missed_by_full_scan) = (0, 0, 0);
    for round in 0..5_000 {
        let servers: Vec<Server> = (1..=1 + below(3) as u8)
            .map(|number| {
                let mut server = Server {
                    number,
                    scan_delay: below(2) * below(520),
                    scan_work: below(2) * below(200),
                    map_work: below(450),
                    latency: below(2) * below(120),
                    cuts_off_maps: below(5) == 0,
                    ..Server::default()
                };
                match below(5) {
                    0 => server.deaf_until = below(1500),
                    1 => server.lost_maps = below(4) as u32,
                    2 => server.laser_from = u64::MAX,
                    _ => {}
                }
                server
            })
            .collect();

        let answers_full_scan = servers
            .iter()
            .any(|server| full_scan(vec![server.clone()], 500).found.is_some());
        let outcome = search(servers.clone(), 500, None);

        assert!(
            !answers_full_scan || outcome.found.is_some(),
            "round {round}: only a full scan finds one of {servers:#?}"
        );
        assert!(
            gaps_respect_the_timeout(&outcome)
                || servers.iter().any(|s| s.laser_from > 0 || s.cuts_off_maps),
            "round {round}: {:?} asked too often: {servers:#?}",
            outcome.asked
        );
        found += answers_full_scan as u32;
        slow += (answers_full_scan && servers.iter().all(|s| s.map_work > 200)) as u32;
        missed_by_full_scan += (!answers_full_scan && outcome.found.is_some()) as u32;
    }
    // The rounds must be about something.
    assert!(found > 1_500 && slow > 200 && missed_by_full_scan > 200);
}
