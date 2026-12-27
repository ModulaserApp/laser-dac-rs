//! A Rust implementation of the ILDA Digital Network (IDN) protocol.
//!
//! IDN is a network-based protocol for communicating with laser DACs over UDP.
//! Unlike Ether Dream (which broadcasts from DAC to host), IDN uses host-initiated
//! broadcast scanning to discover devices.
//!
//! ## Example
//!
//! ```no_run
//! use laser_dac::protocols::idn::{scan_for_servers, dac::stream};
//! use std::time::Duration;
//!
//! fn main() -> std::io::Result<()> {
//!     // Discover IDN servers on the network
//!     let servers = scan_for_servers(Duration::from_secs(1))?;
//!     println!("Found {} servers", servers.len());
//!
//!     if let Some(server) = servers.into_iter().next() {
//!         // Find a laser projector service
//!         if let Some(service) = server.find_laser_projector() {
//!             println!("Connecting to {} ({})", server.hostname, service.name);
//!             // Connect and stream...
//!         }
//!     }
//!     Ok(())
//! }
//! ```

pub mod backend;
pub mod dac;
mod discovery;
#[cfg(all(test, feature = "testutils"))]
mod discovery_tests;
pub mod error;
pub mod protocol;

pub use discovery::IdnDiscoverer;

use dac::{RelayInfo, ServerInfo, ServiceInfo};
use log::debug;
use protocol::{
    PacketHeader, ReadBytes, ScanResponse, ServiceMapEntry, ServiceMapResponseHeader, SizeBytes,
    WriteBytes, IDNCMD_SCAN_REQUEST, IDNCMD_SCAN_RESPONSE, IDNCMD_SERVICEMAP_REQUEST,
    IDNCMD_SERVICEMAP_RESPONSE, IDNMSK_PKTFLAGS_GROUP, IDN_PORT,
};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

// Re-exports for convenience
pub use backend::IdnBackend;
pub use dac::{stream, Addressed, ServiceType};
pub use error::{CommunicationError, ProtocolError, ResponseError, Result};
pub use protocol::{AcknowledgeResponse, Point, PointExtended, PointXyrgbHighRes, PointXyrgbi};

use crate::device::{DacCapabilities, OutputModel};

/// Returns the default capabilities for IDN DACs.
///
/// These are conservative defaults for unknown devices. IDN has no protocol-defined
/// pps_min (rate is derived from sampleCount/chunkDuration).
pub fn default_capabilities() -> DacCapabilities {
    DacCapabilities {
        pps_min: 1,
        pps_max: 100_000,
        max_points_per_chunk: 179,
        output_model: OutputModel::UdpTimed,
    }
}

/// Default client group for IDN communication.
pub const DEFAULT_CLIENT_GROUP: u8 = 0;

/// Number of scan-request bursts spread across the scan window.
const SCAN_BURSTS: u32 = 3;

/// Number of attempts for a service-map query before giving up on a server.
const SERVICEMAP_ATTEMPTS: u32 = 3;

/// Per-attempt timeout for a service-map response.
const SERVICEMAP_TIMEOUT: Duration = Duration::from_millis(400);

/// Scan for IDN servers on the network.
///
/// This function sends broadcast SCAN_REQUEST packets to all network interfaces
/// and collects responses from IDN servers. It then queries each server for its
/// service map to discover available laser projectors and other services.
///
/// # Arguments
///
/// * `timeout` - How long to wait for responses (typically 1-2 seconds)
///
/// # Returns
///
/// A vector of discovered servers with their services populated.
pub fn scan_for_servers(timeout: Duration) -> io::Result<Vec<ServerInfo>> {
    scan_for_servers_with_group(timeout, DEFAULT_CLIENT_GROUP)
}

/// Scan for IDN servers on the network with a specific client group.
///
/// Client groups (0-15) allow multiple clients to share an IDN network.
/// Most applications should use the default group 0.
pub fn scan_for_servers_with_group(
    timeout: Duration,
    client_group: u8,
) -> io::Result<Vec<ServerInfo>> {
    let mut scanner = ServerScanner::new(client_group)?;
    scanner.scan(timeout)
}

/// A broadcast endpoint bound to a specific network interface.
struct BroadcastEndpoint {
    /// UDP socket bound to the interface IP, non-blocking, broadcast enabled
    socket: UdpSocket,
    /// Subnet-directed broadcast address for this interface
    broadcast_addr: SocketAddrV4,
}

/// Scanner for discovering IDN servers on the network.
///
/// Creates one broadcast socket per network interface for subnet-directed
/// broadcasts, plus a unicast socket for limited broadcast fallback and
/// service map queries.
pub struct ServerScanner {
    /// One broadcast endpoint per network interface
    endpoints: Vec<BroadcastEndpoint>,
    /// Fallback socket for limited broadcast + service map queries
    unicast_socket: UdpSocket,
    /// Client group (0-15)
    client_group: u8,
    /// Sequence number counter
    sequence: u16,
    /// Receive buffer
    buffer: [u8; 1500],
}

impl ServerScanner {
    /// Create a new server scanner.
    ///
    /// Enumerates network interfaces and creates a broadcast socket per interface.
    /// Falls back to limited broadcast if interface enumeration fails.
    pub fn new(client_group: u8) -> io::Result<Self> {
        let client_group = client_group & IDNMSK_PKTFLAGS_GROUP;

        // Create per-interface broadcast endpoints
        let mut endpoints = Vec::new();
        if let Ok(interfaces) = crate::net_utils::get_local_interfaces() {
            for iface in &interfaces {
                match crate::net_utils::broadcast_socket_bound_to(iface.ip) {
                    Ok(socket) => {
                        endpoints.push(BroadcastEndpoint {
                            socket,
                            broadcast_addr: SocketAddrV4::new(iface.broadcast_address(), IDN_PORT),
                        });
                    }
                    Err(e) => {
                        debug!(
                            "IDN: failed to create broadcast socket for {}: {}",
                            iface.ip, e
                        );
                    }
                }
            }
        }

        // Create unicast/fallback socket bound to 0.0.0.0 (blocking by default)
        let unicast_socket = Self::create_unicast_socket()?;

        Ok(Self {
            endpoints,
            unicast_socket,
            client_group,
            sequence: 0,
            buffer: [0u8; 1500],
        })
    }

    /// Create a blocking UDP socket with broadcast enabled, bound to 0.0.0.0.
    fn create_unicast_socket() -> io::Result<UdpSocket> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_broadcast(true)?;
        let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0);
        socket.bind(&socket2::SockAddr::from(bind_addr))?;
        Ok(UdpSocket::from(socket))
    }

    /// Perform a scan for servers with the given timeout.
    pub fn scan(&mut self, timeout: Duration) -> io::Result<Vec<ServerInfo>> {
        let start = Instant::now();

        let mut servers: HashMap<[u8; 16], ServerInfo> = HashMap::new();
        let mut addr_to_unit: HashMap<SocketAddr, [u8; 16]> = HashMap::new();

        // Resend the scan request a few times spaced across the window so a
        // single lost broadcast (common on Wi-Fi) does not hide a device.
        let burst_interval = timeout / SCAN_BURSTS.max(1);
        let mut next_burst: u32 = 1;
        self.send_broadcast_scan()?;

        // Set unicast socket to non-blocking for the polling loop
        self.unicast_socket.set_nonblocking(true)?;

        // Non-blocking polling loop across all sockets
        while start.elapsed() < timeout {
            if next_burst < SCAN_BURSTS && start.elapsed() >= burst_interval * next_burst {
                let _ = self.send_broadcast_scan();
                next_burst += 1;
            }

            let received_any = self.poll_sockets(|data, src_addr| {
                if let Some((response, src_addr)) = Self::process_scan_response(data, &src_addr) {
                    Self::record_server(&mut servers, &mut addr_to_unit, response, src_addr);
                }
            });

            if !received_any {
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        // Switch unicast socket to blocking for service map queries
        self.unicast_socket.set_nonblocking(false)?;

        // Query service maps for each discovered server
        for server in servers.values_mut() {
            if let Some(&addr) = server.addresses.first() {
                let _ = self.query_service_map(server, addr);
            }
        }

        debug!("IDN: scan complete, found {} servers", servers.len());
        Ok(servers.into_values().collect())
    }

    /// Look for one server, returning as soon as it has answered both the scan
    /// request and a service-map query.
    ///
    /// `candidate` judges a server by its scan response, before its services
    /// are known. `found` judges it with its services. With `address`, only
    /// that address is asked instead of the whole network.
    ///
    /// Service maps are requested while scan responses keep coming in, so a
    /// candidate that stays silent or turns out to be the wrong one cannot hide
    /// another. A service map counts only if it comes from the address that was
    /// asked and no later request to that server has been answered. Only a
    /// complete one ends the search.
    ///
    /// When the window closes without a match, the candidates get the same
    /// patient query as in [`scan`](Self::scan), so nothing `scan` would find is
    /// missed and an absent server takes no longer.
    fn find(
        &mut self,
        timeout: Duration,
        address: Option<SocketAddr>,
        candidate: impl Fn(&ServerInfo) -> bool,
        found: impl Fn(&ServerInfo) -> bool,
    ) -> io::Result<Option<ServerInfo>> {
        let start = Instant::now();

        let mut servers: HashMap<[u8; 16], ServerInfo> = HashMap::new();
        let mut addr_to_unit: HashMap<SocketAddr, [u8; 16]> = HashMap::new();
        let mut unanswered: Vec<ServiceMapRequest> = Vec::new();
        let mut asked_this_burst: HashSet<[u8; 16]> = HashSet::new();

        let burst_interval = timeout / SCAN_BURSTS.max(1);
        let mut next_burst: u32 = 1;
        self.send_scan(address)?;
        self.unicast_socket.set_nonblocking(true)?;

        let mut hit = None;
        while hit.is_none() && start.elapsed() < timeout {
            if next_burst < SCAN_BURSTS && start.elapsed() >= burst_interval * next_burst {
                let _ = self.send_scan(address);
                next_burst += 1;
                asked_this_burst.clear();
            }

            let received_any = self.poll_sockets(|data, src_addr| {
                if let Some((response, src_addr)) = Self::process_scan_response(data, &src_addr) {
                    Self::record_server(&mut servers, &mut addr_to_unit, response, src_addr);
                } else if let Some(map) = parse_service_map(data) {
                    let Some(unit_id) = take_answered(&mut unanswered, map.sequence, src_addr)
                    else {
                        return;
                    };
                    if let Some(server) = servers.get_mut(&unit_id) {
                        server.relays = map.relays;
                        server.services = map.services;
                        if hit.is_none() && map.complete && found(server) {
                            hit = Some(server.clone());
                        }
                    }
                }
            });

            for server in servers.values().filter(|s| candidate(s)) {
                if let Some(&addr) = server.addresses.first() {
                    if asked_this_burst.insert(server.unit_id) {
                        if let Ok(sequence) = self.request_service_map(addr) {
                            unanswered.push(ServiceMapRequest {
                                sequence,
                                address: addr,
                                unit_id: server.unit_id,
                            });
                        }
                    }
                }
            }

            if !received_any {
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        self.unicast_socket.set_nonblocking(false)?;
        if hit.is_some() {
            return Ok(hit);
        }

        for mut server in servers.into_values().filter(|s| candidate(s)) {
            if let Some(&addr) = server.addresses.first() {
                if self.query_service_map(&mut server, addr).is_ok() && found(&server) {
                    return Ok(Some(server));
                }
            }
        }
        Ok(None)
    }

    /// Read at most one datagram from each socket. Returns whether any arrived.
    fn poll_sockets(&self, mut handle: impl FnMut(&[u8], SocketAddr)) -> bool {
        let mut received_any = false;
        let mut buf = [0u8; 1500];
        let interface_sockets = self.endpoints.iter().map(|e| &e.socket);
        for socket in interface_sockets.chain([&self.unicast_socket]) {
            if let Ok((len, src_addr)) = socket.recv_from(&mut buf) {
                handle(&buf[..len], src_addr);
                received_any = true;
            }
        }
        received_any
    }

    fn send_scan(&mut self, address: Option<SocketAddr>) -> io::Result<()> {
        match address {
            Some(addr) => self.send_scan_to(addr),
            None => self.send_broadcast_scan(),
        }
    }

    /// Record a scan response into the servers map.
    ///
    /// Uses the actual source address (IP + port) from the response packet,
    /// so servers running on non-standard ports (e.g. multiple simulators on
    /// the same host) are discovered correctly.
    fn record_server(
        servers: &mut HashMap<[u8; 16], ServerInfo>,
        addr_to_unit: &mut HashMap<SocketAddr, [u8; 16]>,
        response: ScanResponse,
        src_addr: SocketAddr,
    ) {
        if let Some(unit_id) = addr_to_unit.get(&src_addr) {
            if let Some(server) = servers.get_mut(unit_id) {
                if !server.addresses.contains(&src_addr) {
                    server.addresses.push(src_addr);
                }
            }
        } else {
            let entry = servers.entry(response.unit_id).or_insert_with(|| {
                ServerInfo::new(
                    response.unit_id,
                    response.hostname_str().to_string(),
                    (
                        response.protocol_version >> 4,
                        response.protocol_version & 0x0F,
                    ),
                    response.status,
                )
            });

            if !entry.addresses.contains(&src_addr) {
                entry.addresses.push(src_addr);
            }
            addr_to_unit.insert(src_addr, response.unit_id);
        }
    }

    /// Parse a scan response from a raw packet buffer.
    fn process_scan_response(
        data: &[u8],
        src_addr: &SocketAddr,
    ) -> Option<(ScanResponse, SocketAddr)> {
        if data.len() < PacketHeader::SIZE_BYTES + ScanResponse::SIZE_BYTES {
            return None;
        }

        let mut cursor = data;
        let header: PacketHeader = cursor.read_bytes().ok()?;

        if header.command != IDNCMD_SCAN_RESPONSE {
            return None;
        }

        let response: ScanResponse = cursor.read_bytes().ok()?;

        // Only support IPv4
        if !src_addr.is_ipv4() {
            return None;
        }

        Some((response, *src_addr))
    }

    /// Send broadcast scan request on all interfaces + fallback.
    fn send_broadcast_scan(&mut self) -> io::Result<()> {
        let seq = self.next_sequence();
        let header = PacketHeader {
            command: IDNCMD_SCAN_REQUEST,
            flags: self.client_group,
            sequence: seq,
        };

        let mut packet = Vec::with_capacity(PacketHeader::SIZE_BYTES);
        packet.write_bytes(header)?;

        // Send on each per-interface socket: subnet-directed broadcast, plus a
        // limited broadcast so devices on a mismatched subnet (e.g. AP mode)
        // are still reached. Replies land on these sockets, which the scan
        // loop already polls.
        let limited_broadcast = SocketAddrV4::new(Ipv4Addr::BROADCAST, IDN_PORT);
        for endpoint in &self.endpoints {
            let _ = endpoint.socket.send_to(&packet, endpoint.broadcast_addr);
            let _ = endpoint.socket.send_to(&packet, limited_broadcast);
        }

        // Fallback: send limited broadcast on unicast socket
        let broadcast_addr = SocketAddrV4::new(Ipv4Addr::BROADCAST, IDN_PORT);
        let _ = self.unicast_socket.send_to(&packet, broadcast_addr);

        Ok(())
    }

    /// Query the service map from a server, retrying a few times.
    ///
    /// Each attempt drains any stale datagrams first, sends a fresh request,
    /// and tolerantly waits for the matching response (skipping late scan
    /// replies or other datagrams that would otherwise drop the whole server).
    fn query_service_map(&mut self, server: &mut ServerInfo, addr: SocketAddr) -> io::Result<()> {
        let mut last_err =
            io::Error::new(io::ErrorKind::TimedOut, "no service map response received");

        for attempt in 0..SERVICEMAP_ATTEMPTS {
            self.drain_unicast_socket();

            let seq = self.request_service_map(addr)?;

            match self.recv_service_map(seq, addr) {
                Ok((relays, services)) => {
                    server.relays = relays;
                    server.services = services;
                    return Ok(());
                }
                Err(e) => {
                    debug!(
                        "IDN: service map attempt {} for {} failed: {}",
                        attempt, addr, e
                    );
                    last_err = e;
                }
            }
        }

        Err(last_err)
    }

    /// Send a service-map request and return its sequence number.
    fn request_service_map(&mut self, addr: SocketAddr) -> io::Result<u16> {
        let seq = self.next_sequence();
        let header = PacketHeader {
            command: IDNCMD_SERVICEMAP_REQUEST,
            flags: self.client_group,
            sequence: seq,
        };
        let mut packet = Vec::with_capacity(PacketHeader::SIZE_BYTES);
        packet.write_bytes(header)?;
        self.unicast_socket.send_to(&packet, addr)?;
        Ok(seq)
    }

    /// Receive the service-map response matching `expected_seq` from
    /// `expected_addr`, discarding other datagrams until the per-attempt
    /// deadline.
    #[allow(clippy::type_complexity)]
    fn recv_service_map(
        &mut self,
        expected_seq: u16,
        expected_addr: SocketAddr,
    ) -> io::Result<(Vec<RelayInfo>, Vec<ServiceInfo>)> {
        let deadline = Instant::now() + SERVICEMAP_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "service map response timeout",
                ));
            }
            self.unicast_socket.set_read_timeout(Some(remaining))?;

            let (len, src_addr) = match self.unicast_socket.recv_from(&mut self.buffer) {
                Ok(received) => received,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "service map response timeout",
                    ));
                }
                Err(e) => return Err(e),
            };

            if src_addr != expected_addr {
                continue;
            }
            if let Some(map) = parse_service_map(&self.buffer[..len]) {
                if map.sequence == expected_seq {
                    return Ok((map.relays, map.services));
                }
            }
        }
    }

    /// Discard any datagrams sitting in the unicast socket's receive queue so
    /// a stale reply cannot be mistaken for the next request's response.
    fn drain_unicast_socket(&mut self) {
        if self.unicast_socket.set_nonblocking(true).is_err() {
            return;
        }
        let mut scratch = [0u8; 64];
        while self.unicast_socket.recv_from(&mut scratch).is_ok() {}
        let _ = self.unicast_socket.set_nonblocking(false);
    }

    /// Get the next sequence number.
    fn next_sequence(&mut self) -> u16 {
        let seq = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        seq
    }

    /// Scan a specific address for IDN servers.
    ///
    /// This is useful for testing with mock servers on localhost where
    /// broadcast won't work.
    ///
    /// # Arguments
    ///
    /// * `addr` - The specific address to scan
    /// * `timeout` - How long to wait for responses
    pub fn scan_address(
        &mut self,
        addr: SocketAddr,
        timeout: Duration,
    ) -> io::Result<Vec<ServerInfo>> {
        let start = Instant::now();

        let mut servers: HashMap<[u8; 16], ServerInfo> = HashMap::new();
        let mut addr_to_unit: HashMap<SocketAddr, [u8; 16]> = HashMap::new();

        // Send scan request to specific address, resending across the window.
        let burst_interval = timeout / SCAN_BURSTS.max(1);
        let mut next_burst: u32 = 1;
        self.send_scan_to(addr)?;

        // Set socket timeout for receiving
        let recv_timeout = Duration::from_millis(100);
        self.unicast_socket.set_read_timeout(Some(recv_timeout))?;

        // Collect scan responses
        while start.elapsed() < timeout {
            if next_burst < SCAN_BURSTS && start.elapsed() >= burst_interval * next_burst {
                let _ = self.send_scan_to(addr);
                next_burst += 1;
            }

            match self.recv_scan_response_with_port() {
                Ok((response, src_addr)) => {
                    Self::record_server(&mut servers, &mut addr_to_unit, response, src_addr);
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(_) => {}
            }
        }

        // Query service maps
        for server in servers.values_mut() {
            if let Some(&addr) = server.addresses.first() {
                let _ = self.query_service_map(server, addr);
            }
        }

        debug!(
            "IDN: scan_address complete, found {} servers",
            servers.len()
        );
        Ok(servers.into_values().collect())
    }

    /// Receive and parse a scan response, returning the full source address.
    fn recv_scan_response_with_port(&mut self) -> io::Result<(ScanResponse, SocketAddr)> {
        let (len, src_addr) = self.unicast_socket.recv_from(&mut self.buffer)?;

        if len < PacketHeader::SIZE_BYTES + ScanResponse::SIZE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("packet too small: {} bytes", len),
            ));
        }

        let mut cursor = &self.buffer[..len];

        let header: PacketHeader = cursor.read_bytes()?;

        if header.command != IDNCMD_SCAN_RESPONSE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected command: 0x{:02x}", header.command),
            ));
        }

        let response: ScanResponse = cursor.read_bytes()?;

        let _extra = (response.struct_size as usize).saturating_sub(ScanResponse::SIZE_BYTES);

        Ok((response, src_addr))
    }

    /// Send scan request to a specific address.
    fn send_scan_to(&mut self, addr: SocketAddr) -> io::Result<()> {
        let seq = self.next_sequence();
        let header = PacketHeader {
            command: IDNCMD_SCAN_REQUEST,
            flags: self.client_group,
            sequence: seq,
        };

        let mut packet = Vec::with_capacity(PacketHeader::SIZE_BYTES);
        packet.write_bytes(header)?;

        self.unicast_socket.send_to(&packet, addr)?;
        Ok(())
    }
}

struct ServiceMapRequest {
    sequence: u16,
    address: SocketAddr,
    unit_id: [u8; 16],
}

/// Match a service map to the request it answers and return the server that was
/// asked. Forgets that request and the earlier ones to the same server, so that
/// an older answer arriving later is not taken for the current one.
///
/// `unanswered` is in the order the requests were sent.
fn take_answered(
    unanswered: &mut Vec<ServiceMapRequest>,
    sequence: u16,
    src_addr: SocketAddr,
) -> Option<[u8; 16]> {
    let answered = unanswered
        .iter()
        .position(|r| r.sequence == sequence && r.address == src_addr)?;
    let unit_id = unanswered[answered].unit_id;
    let mut index = 0;
    unanswered.retain(|request| {
        let superseded = index <= answered && request.unit_id == unit_id;
        index += 1;
        !superseded
    });
    Some(unit_id)
}

struct ServiceMap {
    sequence: u16,
    relays: Vec<RelayInfo>,
    services: Vec<ServiceInfo>,
    /// Whether every entry the header announces was there in full.
    complete: bool,
}

/// Parse a service-map response. `None` for any other packet.
fn parse_service_map(data: &[u8]) -> Option<ServiceMap> {
    let mut cursor = data;
    let header: PacketHeader = cursor.read_bytes().ok()?;
    if header.command != IDNCMD_SERVICEMAP_RESPONSE {
        return None;
    }

    let map_header: ServiceMapResponseHeader = cursor.read_bytes().ok()?;
    let header_extra =
        (map_header.struct_size as usize).saturating_sub(ServiceMapResponseHeader::SIZE_BYTES);
    let header_fits = cursor.len() >= header_extra;
    if header_fits {
        cursor = &cursor[header_extra..];
    }

    let entry_size = map_header.entry_size as usize;
    let relays = parse_service_map_entries(
        &mut cursor,
        map_header.relay_entry_count,
        entry_size,
        RelayInfo::from_entry,
    )
    .ok()?;
    let services = parse_service_map_entries(
        &mut cursor,
        map_header.service_entry_count,
        entry_size,
        ServiceInfo::from_entry,
    )
    .ok()?;
    let complete = header_fits
        && entry_size >= ServiceMapEntry::SIZE_BYTES
        && relays.len() == map_header.relay_entry_count as usize
        && services.len() == map_header.service_entry_count as usize;
    Some(ServiceMap {
        sequence: header.sequence,
        relays,
        services,
        complete,
    })
}

/// Parse a sequence of service map entries from a cursor, advancing it past each entry.
fn parse_service_map_entries<T>(
    cursor: &mut &[u8],
    count: u8,
    entry_size: usize,
    convert: fn(&ServiceMapEntry) -> T,
) -> io::Result<Vec<T>> {
    let mut result = Vec::with_capacity(count as usize);
    for _ in 0..count {
        if cursor.len() < entry_size {
            break;
        }
        let read_bytes = entry_size.min(ServiceMapEntry::SIZE_BYTES);
        let mut entry_buf = [0u8; ServiceMapEntry::SIZE_BYTES];
        entry_buf[..read_bytes].copy_from_slice(&cursor[..read_bytes]);
        let entry: ServiceMapEntry = (&entry_buf[..]).read_bytes()?;
        result.push(convert(&entry));
        *cursor = &cursor[entry_size..];
    }
    Ok(result)
}
