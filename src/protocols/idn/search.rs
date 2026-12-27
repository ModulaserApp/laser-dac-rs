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
/// - A server that has not answered by then is asked again no sooner than a full
///   scan would ask for the last time.
/// - An answer without a match is final only if it was asked for after the window
///   closed, as in a full scan. The server may still have been starting up.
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
    /// When a full scan sends its last service-map request.
    last_call: Instant,
    servers: HashMap<UnitId, ServerInfo>,
    addr_to_unit: HashMap<SocketAddr, UnitId>,
    /// In the order they were sent.
    unanswered: Vec<ServiceMapRequest>,
    last_request: HashMap<UnitId, Instant>,
    ruled_out: Vec<UnitId>,
}

impl<C, F> Search<C, F>
where
    C: Fn(&ServerInfo) -> bool,
    F: Fn(&ServerInfo) -> bool,
{
    /// Start a search whose first scan request goes out at `now`.
    pub(super) fn new(now: Instant, window: Duration, candidate: C, found: F) -> Self {
        let close = now + window;
        Self {
            candidate,
            found,
            start: now,
            burst_interval: window / SCAN_BURSTS,
            bursts: 1,
            close,
            last_call: close + SERVICEMAP_TIMEOUT * (SERVICEMAP_ATTEMPTS - 1),
            servers: HashMap::new(),
            addr_to_unit: HashMap::new(),
            unanswered: Vec::new(),
            last_request: HashMap::new(),
            ruled_out: Vec::new(),
        }
    }

    /// Whether to repeat the scan request now, in case the last one was lost.
    pub(super) fn repeat_scan(&mut self, now: Instant) -> bool {
        let due = self.bursts < SCAN_BURSTS
            && now >= self.start + self.burst_interval * self.bursts
            && now < self.close;
        if due {
            self.bursts += 1;
        }
        due
    }

    /// Take in a datagram. Returns the server if this completes the search.
    pub(super) fn receive(
        &mut self,
        now: Instant,
        data: &[u8],
        src_addr: SocketAddr,
    ) -> Option<ServerInfo> {
        if let Some((response, src_addr)) = ServerScanner::process_scan_response(data, &src_addr) {
            ServerScanner::record_server(
                &mut self.servers,
                &mut self.addr_to_unit,
                response,
                src_addr,
            );
            return None;
        }

        let map = parse_service_map(data)?;
        let request = self.take_answered(map.sequence, src_addr)?;
        let server = self.servers.get_mut(&request.unit_id)?;
        server.relays = map.relays;
        server.services = map.services;
        // A full scan makes do with an incomplete map. Hope for a better one
        // while there is time.
        if (map.complete || now >= self.close) && (self.found)(server) {
            return Some(server.clone());
        }
        if request.sent >= self.close {
            self.ruled_out.push(request.unit_id);
        }
        None
    }

    /// Servers to ask for their service map now. Report each with
    /// [`requested`](Self::requested).
    pub(super) fn service_maps_due(&self, now: Instant) -> Vec<(UnitId, SocketAddr)> {
        self.candidates()
            .filter(|server| self.is_due(&server.unit_id, now))
            .filter_map(|server| Some((server.unit_id, *server.addresses.first()?)))
            .collect()
    }

    pub(super) fn requested(
        &mut self,
        now: Instant,
        unit_id: UnitId,
        address: SocketAddr,
        sequence: u16,
    ) {
        self.last_request.insert(unit_id, now);
        self.unanswered.push(ServiceMapRequest {
            unit_id,
            address,
            sequence,
            sent: now,
        });
    }

    /// Whether there is nothing left to wait for.
    pub(super) fn is_over(&self, now: Instant) -> bool {
        now >= self.close
            && self.candidates().all(|server| {
                self.ruled_out.contains(&server.unit_id)
                    || self.last_request.get(&server.unit_id).is_some_and(|&sent| {
                        sent >= self.last_call && now >= sent + SERVICEMAP_TIMEOUT
                    })
            })
    }

    fn candidates(&self) -> impl Iterator<Item = &ServerInfo> {
        self.servers.values().filter(move |s| (self.candidate)(s))
    }

    fn is_due(&self, unit_id: &UnitId, now: Instant) -> bool {
        let Some(&sent) = self.last_request.get(unit_id) else {
            return true;
        };
        if self.ruled_out.contains(unit_id) || sent >= self.last_call {
            return false;
        }
        let had_its_time = now >= sent + SERVICEMAP_TIMEOUT;
        if self.unanswered.iter().any(|r| r.unit_id == *unit_id) {
            // Leave room for the last request to go out on time. A little less
            // than the full timeout, so that being a few milliseconds late does
            // not cost an attempt.
            let room = SERVICEMAP_TIMEOUT * 7 / 8;
            had_its_time && (now >= self.last_call || now + room <= self.last_call)
        } else {
            had_its_time || now >= self.close
        }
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
