//! Finding one IDN server: whom to ask when, and which answers count.
//!
//! There are no sockets and no clock in here, so tests can run it in simulated
//! time.

use super::dac::ServerInfo;
use super::{
    parse_service_map, ServerScanner, SCAN_BURSTS, SERVICEMAP_ATTEMPTS, SERVICEMAP_TIMEOUT,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

type UnitId = [u8; 16];

struct ServiceMapRequest {
    unit_id: UnitId,
    address: SocketAddr,
    sequence: u16,
    sent: Instant,
}

struct Asked {
    last: Instant,
    /// Requests sent after the window closed.
    after_close: u32,
}

/// What to do next.
pub(super) enum Step {
    Send {
        /// Repeat the scan request, in case the last one was lost.
        scan: bool,
        /// Servers to ask for their service map, with [`Search::ask`].
        service_maps: Vec<(UnitId, SocketAddr)>,
    },
    /// The server was not found.
    Done,
}

/// A search for one server, meant to find whatever a full scan would.
///
/// A full scan asks for service maps only when its window closes. It then sends
/// up to [`SERVICEMAP_ATTEMPTS`] requests per server, one per
/// [`SERVICEMAP_TIMEOUT`]. The search asks as soon as a server answers the scan,
/// and keeps to these rules:
///
/// - While a request is unanswered, the next one waits [`SERVICEMAP_TIMEOUT`].
///   A slow server works on requests one after the other, so more of them would
///   only delay its answer.
/// - A request stays valid until a later one to that server is answered. So the
///   first answer of a slow server counts, however many requests followed.
/// - After the window has closed, a server still gets as many requests as in a
///   full scan. A complete answer to one of those is final. An earlier answer
///   without a match is not: the server may still have been starting up.
/// - Servers that announce themselves after the window has closed are ignored, as
///   in a full scan.
///
/// One thing it leaves to the full scan: an incomplete map that was asked for
/// before the window closed, from a server that is silent after that. It could
/// name a service that has moved since, and no server is better than a wrong one.
///
/// The search ends at most `SERVICEMAP_TIMEOUT * (SERVICEMAP_ATTEMPTS + 1)`, 1.6 s,
/// after its window closes, whatever the network sends, plus what the machine
/// itself is late. That is the time for a request that was open at that moment and
/// for the ones after it.
pub(super) struct Search<C, F> {
    /// Judges a server by its scan response, before its services are known.
    candidate: C,
    /// Judges a server with its services.
    found: F,
    start: Instant,
    burst_interval: Duration,
    bursts: u32,
    /// When the window for scan responses closes.
    close: Instant,
    /// Set by the first step after `close`, so that scan responses that arrived
    /// during a stall and are read before that step still count.
    closed: bool,
    servers: HashMap<UnitId, ServerInfo>,
    addr_to_unit: HashMap<SocketAddr, UnitId>,
    /// In the order they were sent.
    unanswered: Vec<ServiceMapRequest>,
    asked: HashMap<UnitId, Asked>,
    ruled_out: Vec<UnitId>,
}

impl<C, F> Search<C, F>
where
    C: Fn(&ServerInfo) -> bool,
    F: Fn(&ServerInfo) -> bool,
{
    /// Start a search whose first scan request goes out at `now`.
    pub(super) fn new(now: Instant, window: Duration, candidate: C, found: F) -> Self {
        Self {
            candidate,
            found,
            start: now,
            burst_interval: window / SCAN_BURSTS,
            bursts: 1,
            close: now + window,
            closed: false,
            servers: HashMap::new(),
            addr_to_unit: HashMap::new(),
            unanswered: Vec::new(),
            asked: HashMap::new(),
            ruled_out: Vec::new(),
        }
    }

    /// Take in a datagram. Returns the server if this completes the search.
    pub(super) fn receive(&mut self, data: &[u8], src_addr: SocketAddr) -> Option<ServerInfo> {
        if let Some((response, src_addr)) = ServerScanner::process_scan_response(data, &src_addr) {
            if !self.closed {
                ServerScanner::record_server(
                    &mut self.servers,
                    &mut self.addr_to_unit,
                    response,
                    src_addr,
                );
            }
            return None;
        }

        let map = parse_service_map(data)?;
        let request = self.take_answered(map.sequence, src_addr)?;
        let server = self.servers.get_mut(&request.unit_id)?;
        server.relays = map.relays;
        server.services = map.services;
        // A full scan makes do with an incomplete map, but it asks after the
        // window has closed. Ask again then, instead of trusting an earlier one.
        let is_final = request.sent >= self.close;
        if (map.complete || is_final) && (self.found)(server) {
            return Some(server.clone());
        }
        if is_final && map.complete {
            self.ruled_out.push(request.unit_id);
        }
        None
    }

    /// Decide what to do at `now`. Call this after taking in every datagram that
    /// has arrived.
    pub(super) fn step(&mut self, now: Instant) -> Step {
        self.closed = now >= self.close;
        if self.closed && self.candidates().all(|s| self.is_through(&s.unit_id, now)) {
            return Step::Done;
        }

        let scan = !self.closed
            && self.bursts < SCAN_BURSTS
            && now >= self.start + self.burst_interval * self.bursts;
        if scan {
            self.bursts += 1;
        }
        let service_maps = self
            .candidates()
            .filter(|server| self.is_due(&server.unit_id, now))
            .filter_map(|server| Some((server.unit_id, *server.addresses.first()?)))
            .collect();
        Step::Send { scan, service_maps }
    }

    /// Send the service-map requests of a step. `send` returns the sequence
    /// number it used. `clock` is read after each request has gone out, so that a
    /// slow or interrupted send does not eat into the time for its answer.
    pub(super) fn ask(
        &mut self,
        service_maps: Vec<(UnitId, SocketAddr)>,
        mut send: impl FnMut(SocketAddr) -> u16,
        clock: impl Fn() -> Instant,
    ) {
        for (unit_id, address) in service_maps {
            let sequence = send(address);
            let sent = clock();
            let asked = self.asked.entry(unit_id).or_insert(Asked {
                last: sent,
                after_close: 0,
            });
            asked.last = sent;
            asked.after_close += u32::from(sent >= self.close);
            self.unanswered.push(ServiceMapRequest {
                unit_id,
                address,
                sequence,
                sent,
            });
        }
    }

    fn candidates(&self) -> impl Iterator<Item = &ServerInfo> {
        self.servers.values().filter(move |s| (self.candidate)(s))
    }

    fn is_due(&self, unit_id: &UnitId, now: Instant) -> bool {
        let Some(asked) = self.asked.get(unit_id) else {
            return true;
        };
        if self.ruled_out.contains(unit_id) || asked.after_close == SERVICEMAP_ATTEMPTS {
            return false;
        }
        let answered = !self.unanswered.iter().any(|r| r.unit_id == *unit_id);
        now >= asked.last + SERVICEMAP_TIMEOUT || (answered && self.closed)
    }

    /// Whether there is nothing more to expect from a server.
    fn is_through(&self, unit_id: &UnitId, now: Instant) -> bool {
        self.ruled_out.contains(unit_id)
            || self.asked.get(unit_id).is_some_and(|asked| {
                asked.after_close == SERVICEMAP_ATTEMPTS && now >= asked.last + SERVICEMAP_TIMEOUT
            })
    }

    /// Match a service map to the request it answers. Forgets that request and
    /// the earlier ones to the same server, so that an older answer arriving
    /// later is not taken for the current one.
    fn take_answered(&mut self, sequence: u16, src_addr: SocketAddr) -> Option<ServiceMapRequest> {
        let answered = self
            .unanswered
            .iter()
            .position(|r| r.sequence == sequence && r.address == src_addr)?;
        let request = self.unanswered.remove(answered);
        let mut index = 0;
        self.unanswered.retain(|other| {
            let superseded = index < answered && other.unit_id == request.unit_id;
            index += 1;
            !superseded
        });
        Some(request)
    }
}
