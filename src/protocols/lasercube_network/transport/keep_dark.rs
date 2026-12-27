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
///
/// `another` tells whether a device with another serial number was the last to
/// answer. Such a device is left alone until ours is known to be back.
pub(super) fn keep_dark(
    device: &AddressedDevice,
    commands: &Receiver<PriorityCommand>,
    mut another: bool,
) {
    let mut asked_before: Option<UdpSocket> = None;
    let mut ended = false;
    loop {
        match ask_who_is_there(device) {
            Ok(socket) => {
                ended = ended || told_to_end(commands, IDENTIFY_WAIT);
                // Wi-Fi can be slower than the wait, so an answer to the
                // previous question counts too. Until someone else has
                // answered, silence is taken for ours.
                another = answered_by_another(&socket, device)
                    .or_else(|| answered_by_another(asked_before.as_ref()?, device))
                    .unwrap_or(another);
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
/// `None` without an answer that tells.
fn answered_by_another(socket: &UdpSocket, device: &AddressedDevice) -> Option<bool> {
    let mut buffer = [0u8; 1500];
    while let Ok(len) = socket.recv(&mut buffer) {
        if let Ok(status) = LaserCubeNetworkStatus::parse(&buffer[..len], device.ip()) {
            return device.is_another(&status);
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

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::mpsc;
    use std::thread;

    use super::super::super::profiles::ConnectionProfile;
    use super::super::super::protocol::{CMD_GET_FULL_INFO, CMD_SET_OUTPUT};
    use super::*;

    const OURS: Option<[u8; 6]> = Some([1, 2, 3, 4, 5, 6]);
    const ANOTHER: Option<[u8; 6]> = Some([9, 9, 9, 9, 9, 9]);
    const NO_SERIAL: Option<[u8; 6]> = Some([0; 6]);
    const LOST_PACKET: Option<[u8; 6]> = None;

    /// Play a device that answers one question after the other with these
    /// serial numbers, and end the transport at the last question. Returns how
    /// often it was told to go dark after each question.
    fn offs_after_each_question(answers: &[Option<[u8; 6]>]) -> Vec<usize> {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        let mut status = LaserCubeNetworkStatus::minimal(Ipv4Addr::LOCALHOST.into());
        status.serial_number = "010203040506".into();
        let device = AddressedDevice {
            source_addr: SocketAddr::new(addr.ip(), addr.port()),
            status,
            profile: ConnectionProfile::unknown_conservative(6000),
            cmd_port: addr.port(),
            data_port: addr.port(),
        };
        let (commands, rx) = mpsc::channel();
        let transport = thread::spawn(move || keep_dark(&device, &rx, false));

        let mut offs = Vec::new();
        let mut packet = [0u8; 64];
        let count = |packet: &[u8], offs: &mut Vec<usize>| {
            assert_eq!(packet, [CMD_SET_OUTPUT, 0]);
            *offs.last_mut().unwrap() += 1;
        };
        while offs.len() < answers.len() {
            let (len, from) = socket.recv_from(&mut packet).unwrap();
            if packet[..len] != [CMD_GET_FULL_INFO] {
                count(&packet[..len], &mut offs);
                continue;
            }
            if let Some(serial) = answers[offs.len()] {
                let mut info = [0u8; 64];
                info[0] = CMD_GET_FULL_INFO;
                info[26..32].copy_from_slice(&serial);
                socket.send_to(&info, from).unwrap();
            }
            offs.push(0);
        }
        commands
            .send(PriorityCommand::Shutdown { generation: 1 })
            .unwrap();
        transport.join().unwrap();
        socket.set_nonblocking(true).unwrap();
        while let Ok(len) = socket.recv(&mut packet) {
            count(&packet[..len], &mut offs);
        }
        offs
    }

    // The first question is never checked: on a busy machine the answer may
    // come too late for it, and then the device is told to go dark once.

    #[test]
    fn a_recognised_stranger_is_left_alone_without_new_answers_and_at_the_end() {
        let offs = offs_after_each_question(&[ANOTHER, LOST_PACKET, LOST_PACKET]);
        assert_eq!(offs[1..], [0, 0]);
    }

    #[test]
    fn an_answer_without_a_serial_does_not_clear_a_stranger() {
        let offs = offs_after_each_question(&[ANOTHER, NO_SERIAL, LOST_PACKET]);
        assert_eq!(offs[1..], [0, 0]);
    }

    #[test]
    fn our_device_is_told_again_once_it_is_back() {
        let offs = offs_after_each_question(&[ANOTHER, OURS, LOST_PACKET]);
        assert_eq!(offs[2], 2);
    }

    #[test]
    fn a_device_that_never_answers_is_told_until_the_end() {
        let offs = offs_after_each_question(&[LOST_PACKET, LOST_PACKET]);
        assert_eq!(offs, [2, 2]);
    }
}
