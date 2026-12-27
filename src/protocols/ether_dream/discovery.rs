//! Ether Dream network DAC discovery.

use std::any::Any;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use crate::backend::{BackendKind, EtherDreamBackend, Result};
use crate::device::DacType;
use crate::discovery::{downcast_connect_data, DiscoveredDevice, DiscoveredDeviceInfo, Discoverer};
use crate::protocols::ether_dream::backend::caps_for;
use crate::protocols::ether_dream::protocol::DacBroadcast;
use crate::protocols::ether_dream::{recv_dac_broadcasts, RecvDacBroadcasts};

const PREFIX: &str = "etherdream";

struct ConnectData {
    broadcast: DacBroadcast,
    ip: IpAddr,
}

pub struct EtherDreamDiscoverer {
    timeout: Duration,
}

impl EtherDreamDiscoverer {
    pub fn new() -> Self {
        Self {
            // Ether Dream DACs broadcast once per second; allow ~1.5s to
            // reliably catch a broadcast.
            timeout: Duration::from_millis(1500),
        }
    }
}

impl Default for EtherDreamDiscoverer {
    fn default() -> Self {
        Self::new()
    }
}

fn format_mac(mac: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

/// A scan result for one broadcast. Caps come from what the DAC advertises,
/// exactly as the backend computes them after connecting.
fn discovered_device(broadcast: DacBroadcast, ip: IpAddr) -> DiscoveredDevice {
    let device_mac = broadcast.mac_address;
    let stable_id = format!("{}:{}", PREFIX, format_mac(device_mac));
    let info = DiscoveredDeviceInfo::new(DacType::EtherDream, stable_id, ip.to_string())
        .with_ip(ip)
        .with_mac(device_mac);
    let caps = caps_for(broadcast.buffer_capacity, broadcast.max_point_rate);
    DiscoveredDevice::new(info, Box::new(ConnectData { broadcast, ip })).with_caps(caps)
}

impl Discoverer for EtherDreamDiscoverer {
    fn dac_type(&self) -> DacType {
        DacType::EtherDream
    }

    fn prefix(&self) -> &str {
        PREFIX
    }

    fn scan(&mut self) -> Vec<DiscoveredDevice> {
        self.listen(None)
    }

    fn scan_for(&mut self, id: &str) -> Vec<DiscoveredDevice> {
        self.listen(Some(id))
    }

    fn connect(&mut self, opaque: Box<dyn Any + Send>) -> Result<BackendKind> {
        let data = downcast_connect_data::<ConnectData>(opaque, "EtherDream")?;
        BackendKind::fifo(Box::new(EtherDreamBackend::new(data.broadcast, data.ip)))
    }
}

impl EtherDreamDiscoverer {
    fn listen(&self, wanted: Option<&str>) -> Vec<DiscoveredDevice> {
        let mut rx = match recv_dac_broadcasts() {
            Ok(rx) => rx,
            Err(e) => {
                log::warn!("Ether Dream discovery: failed to bind UDP broadcast socket: {e}");
                return Vec::new();
            }
        };
        // Short per-recv timeout so the loop can poll until the overall deadline
        // rather than blocking on a single broadcast.
        if let Err(e) = rx.set_timeout(Some(Duration::from_millis(200))) {
            log::warn!("Ether Dream discovery: failed to set socket timeout: {e}");
            return Vec::new();
        }

        collect(&mut rx, Instant::now() + self.timeout, wanted)
    }
}

/// Read broadcasts until `deadline`, or until the device with the id `wanted`
/// has been heard.
fn collect(
    rx: &mut RecvDacBroadcasts,
    deadline: Instant,
    wanted: Option<&str>,
) -> Vec<DiscoveredDevice> {
    let mut discovered = Vec::new();
    let mut seen_macs = std::collections::HashSet::new();

    // Keep reading datagrams until the scan window closes; each DAC
    // broadcasts ~once per second, so a fixed small cap could miss devices.
    while Instant::now() < deadline {
        let (broadcast, source_addr) = match rx.next_broadcast() {
            Ok(b) => b,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                // No datagram this interval; keep polling until the deadline.
                continue;
            }
            Err(e) => {
                // A malformed/short datagram shouldn't abort the whole scan.
                log::warn!("Ether Dream discovery: recv error: {e}");
                continue;
            }
        };

        if !seen_macs.insert(broadcast.mac_address) {
            continue;
        }
        let device = discovered_device(broadcast, source_addr.ip());
        let found = wanted.is_some_and(|id| device.info().answers_to(id));
        discovered.push(device);
        if found {
            break;
        }
    }
    discovered
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocols::ether_dream::protocol::DacStatus;

    fn idle_status() -> DacStatus {
        DacStatus {
            protocol: 0,
            light_engine_state: 0,
            playback_state: 0,
            source: 0,
            light_engine_flags: 0,
            playback_flags: 0,
            source_flags: 0,
            buffer_fullness: 0,
            point_rate: 0,
            point_count: 0,
        }
    }

    #[test]
    fn etherdream_stable_id_uses_mac() {
        let mac = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab];
        assert_eq!(format_mac(mac), "01:23:45:67:89:ab");
        let info = DiscoveredDeviceInfo::new(
            DacType::EtherDream,
            format!("{}:{}", PREFIX, format_mac(mac)),
            "192.168.1.100",
        )
        .with_ip("192.168.1.100".parse().unwrap())
        .with_mac(mac);
        assert_eq!(info.stable_id(), "etherdream:01:23:45:67:89:ab");
    }

    #[test]
    fn collect_stops_at_the_wanted_device() {
        use crate::protocols::ether_dream::protocol::{SizeBytes, WriteBytes};
        use crate::protocols::ether_dream::FirmwareProfile;
        use std::net::UdpSocket;

        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.connect(socket.local_addr().unwrap()).unwrap();
        let mut rx = RecvDacBroadcasts {
            udp_socket: socket,
            buffer: [0; RecvDacBroadcasts::BUFFER_LEN],
        };
        rx.set_timeout(Some(Duration::from_millis(20))).unwrap();

        let send = |last_mac_byte: u8| {
            let broadcast = DacBroadcast {
                mac_address: [2, 0, 0, 0, 0, last_mac_byte],
                hw_revision: 2,
                sw_revision: 2,
                buffer_capacity: FirmwareProfile::ed2_r331().buffer_capacity,
                max_point_rate: 50_000,
                dac_status: idle_status(),
            };
            let mut packet = Vec::with_capacity(DacBroadcast::SIZE_BYTES);
            packet.write_bytes(broadcast).unwrap();
            sender.send(&packet).unwrap();
        };
        let send_all = || {
            sender.send(&[2, 0, 0]).unwrap();
            (1..=4).for_each(send);
        };
        let macs = |devices: Vec<DiscoveredDevice>| -> Vec<u8> {
            devices
                .iter()
                .map(|d| d.info().mac_address.unwrap()[5])
                .collect()
        };

        send_all();
        let far = Instant::now() + Duration::from_secs(10);
        let found = collect(&mut rx, far, Some("etherdream:02:00:00:00:00:03"));
        assert_eq!(found[2].caps().max_points_per_chunk, 3899);
        assert_eq!(found[2].info().ip_address, Some([127, 0, 0, 1].into()));
        assert_eq!(macs(found), [1, 2, 3]);

        // An absent device uses the whole window, like a full scan.
        send_all();
        let near = Instant::now() + Duration::from_millis(500);
        let rest = collect(&mut rx, near, Some("etherdream:02:00:00:00:00:09"));
        assert_eq!(macs(rest), [4, 1, 2, 3]);
        assert!(Instant::now() >= near);
    }

    /// The id and the address come from the same datagram, so the only way to
    /// pick a different device than a full scan is to pick a different datagram.
    #[test]
    fn collect_picks_the_same_broadcast_as_a_full_scan() {
        use crate::protocols::ether_dream::protocol::WriteBytes;
        use std::net::UdpSocket;

        let mut state = 7u64;
        let mut below = |n: u64| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) % n
        };
        for _ in 0..4 {
            // Several broadcasts per id, told apart by their buffer capacity.
            let packets: Vec<Vec<u8>> = (0..12u16)
                .map(|n| {
                    let mut packet = Vec::new();
                    packet
                        .write_bytes(DacBroadcast {
                            mac_address: [2, 0, 0, 0, 0, below(4) as u8],
                            hw_revision: 2,
                            sw_revision: 2,
                            buffer_capacity: 1000 + n,
                            max_point_rate: 50_000,
                            dac_status: idle_status(),
                        })
                        .unwrap();
                    if below(5) == 0 {
                        packet.truncate(20);
                    }
                    packet
                })
                .collect();
            let run = |window: Duration, wanted: Option<&str>| {
                let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
                let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
                sender.connect(socket.local_addr().unwrap()).unwrap();
                let mut rx = RecvDacBroadcasts {
                    udp_socket: socket,
                    buffer: [0; RecvDacBroadcasts::BUFFER_LEN],
                };
                rx.set_timeout(Some(Duration::from_millis(20))).unwrap();
                for packet in &packets {
                    sender.send(packet).unwrap();
                }
                collect(&mut rx, Instant::now() + window, wanted)
            };
            let full = run(Duration::from_millis(400), None);
            for device in &full {
                let id = device.info().stable_id();
                let found = run(Duration::from_secs(10), Some(id));
                let found = found.iter().find(|d| d.info().answers_to(id)).unwrap();
                assert_eq!(format!("{device:?}"), format!("{found:?}"));
            }
        }
    }

    /// Regression: scan results reported the 1799-point default instead of
    /// the capacity and rate the DAC advertised.
    #[test]
    fn scan_caps_come_from_the_broadcast() {
        let broadcast = DacBroadcast {
            mac_address: [0x01, 0x23, 0x45, 0x67, 0x89, 0xab],
            hw_revision: 2,
            sw_revision: 2,
            buffer_capacity: 3899,
            max_point_rate: 50_000,
            dac_status: idle_status(),
        };
        let ip: IpAddr = "192.168.1.100".parse().unwrap();
        let device = discovered_device(broadcast, ip);
        assert_eq!(device.caps().max_points_per_chunk, 3899);
        assert_eq!(device.caps().pps_max, 50_000);
        assert_eq!(device.dac_info().caps.max_points_per_chunk, 3899);
        assert_eq!(device.info().stable_id(), "etherdream:01:23:45:67:89:ab");
    }
}
