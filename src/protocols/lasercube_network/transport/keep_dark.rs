//! What a transport does once its connection counts as lost: nothing but
//! telling the device to go dark, until it is told to end.
//!
//! The device may have kept running through a dropout with its output on, and
//! may be back before the session finds it again. This runs on the transport's
//! own thread, so neither application callbacks nor a slow search for the
//! device can hold it up.

use std::io;
use std::net::UdpSocket;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use super::super::command;
use super::super::status::LaserCubeNetworkStatus;
use super::{send_repeated, AddressedDevice, PriorityCommand};

const REPEAT_INTERVAL: Duration = Duration::from_millis(500);
/// Time for the device to say who it is before it is told to go dark.
const IDENTIFY_WAIT: Duration = Duration::from_millis(30);

/// Returns when the transport is shut down, after a last "off".
pub(super) fn keep_dark(device: &AddressedDevice, commands: &Receiver<PriorityCommand>) {
    let mut asked_before: Option<UdpSocket> = None;
    let mut ended = false;
    loop {
        match ask_who_is_there(device) {
            Ok(socket) => {
                ended = ended || told_to_end(commands, IDENTIFY_WAIT);
                // Wi-Fi can be slower than the wait, so an answer to the
                // previous question counts too. Without any answer the device
                // is taken for ours: better one "off" too many.
                let another = answered_by_another(&socket, device)
                    .or_else(|| answered_by_another(asked_before.as_ref()?, device))
                    .unwrap_or(false);
                if !another {
                    let _ = send_repeated(&socket, &command::set_output(false));
                }
                asked_before = Some(socket);
            }
            // Expected while this computer's own network is down.
            Err(e) => log::debug!("cannot reach a lost LaserCube: {e}"),
        }
        if ended {
            return;
        }
        ended = told_to_end(commands, REPEAT_INTERVAL);
    }
}

/// A new socket each time, because this computer's address may have changed.
fn ask_who_is_there(device: &AddressedDevice) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.set_nonblocking(true)?;
    socket.connect(device.cmd_addr())?;
    socket.send(&command::get_full_info())?;
    Ok(socket)
}

/// Whether the address now belongs to a device with another serial number.
/// `None` without an answer.
fn answered_by_another(socket: &UdpSocket, device: &AddressedDevice) -> Option<bool> {
    let mut buffer = [0u8; 1500];
    while let Ok(len) = socket.recv(&mut buffer) {
        if let Ok(status) = LaserCubeNetworkStatus::parse(&buffer[..len], device.ip()) {
            return Some(device.is_another(&status));
        }
    }
    None
}

/// Wait, but not past the end of the transport. Every other command is moot:
/// the output is off and stays off.
fn told_to_end(commands: &Receiver<PriorityCommand>, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        match commands.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(PriorityCommand::Shutdown { .. }) | Err(RecvTimeoutError::Disconnected) => {
                return true
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => return false,
        }
    }
}
