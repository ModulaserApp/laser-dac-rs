//! LaserCube USB DAC streaming backend implementation.

use crate::backend::{DacBackend, FifoBackend, WriteOutcome};
use crate::buffer_estimate::{BufferEstimator, SoftwareDecayEstimator};
use crate::device::{DacCapabilities, DacType};
use crate::error::StallKind;
use crate::error::{Error, Result};
use crate::point::LaserPoint;
use crate::protocols::lasercube_usb::dac::Stream;
use crate::protocols::lasercube_usb::error::Error as UsbError;
use crate::protocols::lasercube_usb::protocol::Sample as LaserCubeUsbSample;
use crate::protocols::lasercube_usb::{rusb, DacController};
use crate::protocols::usb_transfer::{is_fatal_rusb, UsbEndpoints};
use std::time::{Duration, Instant};

/// LaserCube USB DAC backend (LaserDock).
///
/// Sessions and streams switch the output on when they are armed. Code that
/// drives this backend directly has to call
/// [`set_shutter(true)`](DacBackend::set_shutter) after
/// [`connect`](DacBackend::connect) and before writing: connecting leaves the
/// output as it is, and the device takes no more than its buffer holds while
/// the output is off.
pub struct LaserCubeUsbBackend {
    device: Option<rusb::Device<rusb::Context>>,
    stream: Option<Stream<rusb::DeviceHandle<rusb::Context>>>,
    caps: DacCapabilities,
    /// Pre-allocated conversion buffer (avoids per-write heap allocation).
    point_buffer: Vec<LaserCubeUsbSample>,
    /// Software-only buffer estimator. Driven by `record_send` from inside
    /// `try_write_points`; not yet consulted by the adapter (Phase 1).
    estimator: SoftwareDecayEstimator,
}

impl LaserCubeUsbBackend {
    pub fn new(device: rusb::Device<rusb::Context>) -> Self {
        Self {
            device: Some(device),
            stream: None,
            caps: super::default_capabilities(),
            point_buffer: Vec::new(),
            estimator: SoftwareDecayEstimator::new(),
        }
    }

    pub fn from_stream(stream: Stream<rusb::DeviceHandle<rusb::Context>>) -> Self {
        Self {
            device: None,
            stream: Some(stream),
            caps: super::default_capabilities(),
            point_buffer: Vec::new(),
            estimator: SoftwareDecayEstimator::new(),
        }
    }

    pub fn discover_devices() -> Result<Vec<rusb::Device<rusb::Context>>> {
        let controller = DacController::new().map_err(Error::backend)?;
        controller.list_devices().map_err(Error::backend)
    }

    /// Handle a stream error by classifying it as fatal (disconnected) or
    /// transient. Fatal errors clear the stream and report `disconnected`;
    /// transient errors are surfaced as a backend error with the stream intact.
    fn handle_stream_error<R>(&mut self, err: UsbError) -> Result<R> {
        match classify_stream_error(&err) {
            StreamErrorClass::Fatal => {
                self.stream = None;
                Err(Error::disconnected(format!("USB device error: {err}")))
            }
            StreamErrorClass::Transient => Err(Error::backend(err)),
        }
    }
}

/// Whether a USB stream error means the device is gone (fatal) or the operation
/// can be retried against the same stream (transient).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamErrorClass {
    Fatal,
    Transient,
}

/// Classify a USB stream error. `NoDevice`/`Io`/`Pipe` and a not-opened stream
/// are fatal (the device is unusable); everything else — notably `Timeout` — is
/// transient. Pure and hardware-free so it can be unit-tested exhaustively.
fn classify_stream_error(err: &UsbError) -> StreamErrorClass {
    match err {
        UsbError::Usb(inner) if is_fatal_rusb(inner) => StreamErrorClass::Fatal,
        UsbError::DeviceNotOpened => StreamErrorClass::Fatal,
        _ => StreamErrorClass::Transient,
    }
}

/// Classify and map an error from a point write (`Stream::write_frame`).
///
/// A `Timeout` here means the device did not accept a transfer within its
/// bound (`bound`, from `Stream::data_write_timeout`; a control timeout while
/// setting the rate lands here too). Unlike a timeout on a lone control
/// command, it is fatal: the device stopped draining, and the chunk being sent
/// may have been partly accepted, so the ring state is unknown. Dropping the
/// stream disables output and clears the ring (`Stream`'s `Drop`), and the
/// chunk is never re-sent. It is reported as a [`StallKind::WriteTimeout`] so
/// `on_disconnect` can tell it apart from a pulled cable.
///
/// Every other error keeps the [`classify_stream_error`] classification.
fn map_write_error(err: UsbError, bound: Duration, pps: u32) -> (StreamErrorClass, Error) {
    if matches!(err, UsbError::Usb(rusb::Error::Timeout)) {
        return (
            StreamErrorClass::Fatal,
            Error::stalled(
                StallKind::WriteTimeout,
                bound,
                format!("LaserCube USB did not accept samples (data-write bound {bound:?} at {pps} pps)"),
            ),
        );
    }
    let class = classify_stream_error(&err);
    let mapped = match class {
        StreamErrorClass::Fatal => Error::disconnected(format!("USB device error: {err}")),
        StreamErrorClass::Transient => Error::backend(err),
    };
    (class, mapped)
}

/// Map an error from opening the USB stream into the public error type.
///
/// A `rusb::Error::Access` means the OS denied access to the device — on Linux
/// the LaserCube/LaserDock needs a udev rule granting the user access to the
/// device node. Surfacing it as [`Error::PermissionDenied`] (rather than a
/// generic backend error) lets consumers guide the user to the fix. Every other
/// open failure stays a backend error.
fn map_open_error(err: UsbError) -> Error {
    if matches!(err, UsbError::Usb(rusb::Error::Access)) {
        Error::usb_permission_denied("laser-cube usb")
    } else {
        Error::backend(err)
    }
}

/// Everything `connect` does with a claimed device. Output is left alone: the
/// ring may still hold samples from before, and only `set_shutter` may light
/// them.
fn connect_claimed<H: UsbEndpoints>(handle: H, caps: &mut DacCapabilities) -> Result<Stream<H>> {
    let stream = Stream::initialize(handle).map_err(map_open_error)?;
    if stream.info().max_dac_rate > 0 {
        caps.pps_max = stream.info().max_dac_rate;
    }
    Ok(stream)
}

impl DacBackend for LaserCubeUsbBackend {
    fn dac_type(&self) -> DacType {
        DacType::LaserCubeUsb
    }

    fn caps(&self) -> &DacCapabilities {
        &self.caps
    }

    fn connect(&mut self) -> Result<()> {
        if self.stream.is_some() {
            return Ok(());
        }

        let device = self
            .device
            .take()
            .ok_or_else(|| Error::disconnected("No device available"))?;

        let handle = Stream::claim(device).map_err(map_open_error)?;
        self.stream = Some(connect_claimed(handle, &mut self.caps)?);
        Ok(())
    }

    fn disconnect(&mut self) -> Result<()> {
        if let Some(stream) = &mut self.stream {
            let _ = stream.stop();
        }
        self.stream = None;
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    fn stop(&mut self) -> Result<()> {
        let Some(stream) = &mut self.stream else {
            return Ok(());
        };
        match stream.stop() {
            Ok(()) => Ok(()),
            Err(e) => self.handle_stream_error(e),
        }
    }

    fn set_shutter(&mut self, open: bool) -> Result<()> {
        let Some(stream) = &mut self.stream else {
            return Ok(());
        };
        let result = if open {
            stream.enable_output()
        } else {
            stream.disable_output()
        };
        match result {
            Ok(()) => Ok(()),
            Err(e) => self.handle_stream_error(e),
        }
    }
}

impl FifoBackend for LaserCubeUsbBackend {
    fn try_write_points(&mut self, pps: u32, points: &[LaserPoint]) -> Result<WriteOutcome> {
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| Error::disconnected("Not connected"))?;

        self.point_buffer.clear();
        self.point_buffer
            .extend(points.iter().map(LaserCubeUsbSample::from));

        let n = self.point_buffer.len();
        match stream.write_frame(&self.point_buffer, pps) {
            // `write_frame` clamps the requested pps to the device max and
            // returns the rate it actually programmed. Feed the estimator that
            // effective rate, not the caller's request — otherwise, whenever
            // `pps > max_dac_rate`, the software buffer model drains faster than
            // the hardware and can blank the tail of a frame early.
            Ok(effective_pps) => {
                self.estimator
                    .record_send(Instant::now(), n as u64, effective_pps);
                Ok(WriteOutcome::Written)
            }
            Err(e) => {
                let rate = stream.info().current_rate;
                let bound =
                    stream.data_write_timeout(stream.info().bulk_packet_sample_count as usize);
                let (class, err) = map_write_error(e, bound, rate);
                if class == StreamErrorClass::Fatal {
                    // Drop runs `Stream::stop`: output off, then ring cleared.
                    self.stream = None;
                }
                Err(err)
            }
        }
    }

    fn estimator(&self) -> &dyn BufferEstimator {
        &self.estimator
    }

    fn reset_device_buffer(&mut self) -> Result<()> {
        let Some(stream) = &mut self.stream else {
            return Ok(());
        };
        match stream.clear_ringbuffer() {
            Ok(()) => {
                // The hardware ring is now empty; drop the software estimate so
                // it agrees with the device rather than replaying pre-disarm
                // fullness.
                self.estimator.reset(Instant::now());
                Ok(())
            }
            Err(e) => self.handle_stream_error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify_stream_error, connect_claimed, map_open_error, map_write_error, StreamErrorClass,
        UsbEndpoints,
    };
    use crate::error::Error;
    use crate::error::StallKind;
    use crate::protocols::lasercube_usb::error::Error as UsbError;
    use crate::protocols::lasercube_usb::protocol::{CMD_GET_MAX_DAC_RATE, CMD_SET_OUTPUT};
    use crate::protocols::lasercube_usb::rusb;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// A device with a maximum rate of 40 kpps that records what it is sent.
    #[derive(Clone, Default)]
    struct RecordingUsb(Arc<Mutex<Vec<Vec<u8>>>>);

    impl UsbEndpoints for RecordingUsb {
        fn write_bulk(&self, _: u8, buf: &[u8], _: Duration) -> rusb::Result<usize> {
            self.0.lock().unwrap().push(buf.to_vec());
            Ok(buf.len())
        }
        fn read_bulk(&self, _: u8, buf: &mut [u8], _: Duration) -> rusb::Result<usize> {
            buf.fill(0);
            if self.0.lock().unwrap().last().map(Vec::as_slice) == Some(&[CMD_GET_MAX_DAC_RATE]) {
                buf[2..6].copy_from_slice(&40_000u32.to_le_bytes());
            }
            Ok(buf.len())
        }
        fn write_interrupt(&self, _: u8, buf: &[u8], _: Duration) -> rusb::Result<usize> {
            Ok(buf.len())
        }
        fn read_interrupt(&self, _: u8, _: &mut [u8], _: Duration) -> rusb::Result<usize> {
            Ok(0)
        }
        fn clear_halt(&self, _: u8) -> rusb::Result<()> {
            Ok(())
        }
        fn release_interface(&self, _: u8) -> rusb::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn connecting_takes_the_rate_limit_and_leaves_the_output_alone() {
        let usb = RecordingUsb::default();
        let mut caps = crate::protocols::lasercube_usb::default_capabilities();

        let stream = connect_claimed(usb.clone(), &mut caps).unwrap();

        assert_eq!(caps.pps_max, 40_000);
        let sent = usb.0.lock().unwrap().clone();
        assert!(sent.len() > 10, "the whole sequence ran");
        assert!(sent.iter().all(|command| command[0] != CMD_SET_OUTPUT));
        drop(stream);
    }

    #[test]
    fn classify_stream_error_covers_every_variant() {
        use StreamErrorClass::{Fatal, Transient};
        let cases = [
            (UsbError::Usb(rusb::Error::NoDevice), Fatal),
            (UsbError::Usb(rusb::Error::Io), Fatal),
            (UsbError::Usb(rusb::Error::Pipe), Fatal),
            (UsbError::DeviceNotOpened, Fatal),
            (UsbError::Usb(rusb::Error::Timeout), Transient),
            (UsbError::Usb(rusb::Error::Busy), Transient),
            (UsbError::Usb(rusb::Error::Access), Transient),
            (UsbError::Usb(rusb::Error::Other), Transient),
            (UsbError::InvalidResponse, Transient),
        ];
        for (err, expected) in cases {
            assert_eq!(
                classify_stream_error(&err),
                expected,
                "classification of {err:?}"
            );
        }
    }

    #[test]
    fn map_open_error_access_is_permission_denied() {
        // A denied open (no udev rule on Linux) surfaces as PermissionDenied so
        // the consumer can guide the user, not a generic backend error.
        let err = map_open_error(UsbError::Usb(rusb::Error::Access));
        assert!(err.is_permission_denied());
        assert!(!matches!(err, Error::Backend(_)));
    }

    #[test]
    fn map_open_error_other_stays_backend() {
        let err = map_open_error(UsbError::Usb(rusb::Error::Timeout));
        assert!(!err.is_permission_denied());
        assert!(matches!(err, Error::Backend(_)));
    }

    #[test]
    fn write_timeout_is_fatal_and_reported_as_a_stall() {
        let bound = Duration::from_millis(1055);
        let (class, err) = map_write_error(UsbError::Usb(rusb::Error::Timeout), bound, 30_000);
        assert_eq!(
            class,
            StreamErrorClass::Fatal,
            "a timed-out data write leaves the ring in an unknown state: drop the stream"
        );
        let stall = err.stall().expect("write timeout is a StallError");
        assert_eq!(stall.kind(), StallKind::WriteTimeout);
        assert_eq!(stall.waited(), bound);
    }

    #[test]
    fn fatal_usb_write_error_stays_a_plain_disconnect() {
        let (class, err) = map_write_error(
            UsbError::Usb(rusb::Error::NoDevice),
            Duration::from_secs(1),
            30_000,
        );
        assert_eq!(class, StreamErrorClass::Fatal);
        assert!(err.is_disconnected());
        assert!(err.stall().is_none(), "a pulled cable is not a stall");
    }

    #[test]
    fn transient_write_error_is_unchanged() {
        let (class, err) = map_write_error(
            UsbError::Usb(rusb::Error::Busy),
            Duration::from_secs(1),
            30_000,
        );
        assert_eq!(class, StreamErrorClass::Transient);
        assert!(matches!(err, Error::Backend(_)));
        assert!(err.stall().is_none());
    }
}
