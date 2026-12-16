//! Error types for the laser-dac crate.

use std::error::Error as StdError;
use std::fmt;
use std::time::Duration;

// =============================================================================
// Streaming Error
// =============================================================================

/// Streaming-specific error type.
///
/// This error type is designed for the streaming API and includes variants
/// that enforce the uniform backpressure contract across all backends.
#[derive(Debug)]
pub enum Error {
    /// The device/library cannot accept more data right now.
    WouldBlock,

    /// The stream was explicitly stopped via `SessionControl::stop()`.
    Stopped,

    /// The device disconnected or became unreachable.
    Disconnected(String),

    /// The OS denied access to the device (e.g. a USB permission failure).
    ///
    /// Distinct from [`Error::Backend`] so consumers can detect a fixable
    /// setup problem — on Linux a USB laser DAC needs a udev rule granting the
    /// user access to the device node — and guide the user rather than surface
    /// a generic error. Retriable: once access is granted (udev rule installed
    /// and the device replugged/re-triggered) a later connect attempt succeeds.
    PermissionDenied(String),

    /// Invalid configuration or API misuse.
    InvalidConfig(String),

    /// Backend/protocol error (wrapped).
    Backend(Box<dyn StdError + Send + Sync>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::WouldBlock => write!(f, "would block: device cannot accept more data"),
            Error::Stopped => write!(f, "stopped: stream was explicitly stopped"),
            Error::Disconnected(msg) => write!(f, "disconnected: {}", msg),
            Error::PermissionDenied(msg) => write!(f, "permission denied: {}", msg),
            Error::InvalidConfig(msg) => write!(f, "invalid configuration: {}", msg),
            Error::Backend(e) => write!(f, "backend error: {}", e),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Error::Backend(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}

impl Error {
    /// Create a disconnected error with a message.
    pub fn disconnected(msg: impl Into<String>) -> Self {
        Error::Disconnected(msg.into())
    }

    /// Create a permission-denied error with a message.
    pub fn permission_denied(msg: impl Into<String>) -> Self {
        Error::PermissionDenied(msg.into())
    }

    /// Create a permission-denied error for a USB access failure, appending a
    /// platform-appropriate hint. On Linux, USB laser DACs are inaccessible to
    /// non-root users until a udev rule grants access to the device node, so the
    /// message points at that fix; other platforms get the bare context.
    pub fn usb_permission_denied(context: impl std::fmt::Display) -> Self {
        #[cfg(target_os = "linux")]
        let msg = format!(
            "{context}: USB access denied — this laser DAC needs a udev rule \
             granting the user access to the device node (then replug the device)"
        );
        #[cfg(not(target_os = "linux"))]
        let msg = format!("{context}: USB access denied");
        Error::PermissionDenied(msg)
    }

    /// Create an invalid config error with a message.
    pub fn invalid_config(msg: impl Into<String>) -> Self {
        Error::InvalidConfig(msg.into())
    }

    /// Create a backend error from any error type.
    pub fn backend(err: impl StdError + Send + Sync + 'static) -> Self {
        Error::Backend(Box::new(err))
    }

    /// Returns true if this is a WouldBlock error.
    pub fn is_would_block(&self) -> bool {
        matches!(self, Error::WouldBlock)
    }

    /// Returns true if this is a Disconnected error.
    pub fn is_disconnected(&self) -> bool {
        matches!(self, Error::Disconnected(_))
    }

    /// Returns true if this is a PermissionDenied error.
    ///
    /// Consumers can branch on this to guide the user through granting device
    /// access (e.g. installing a udev rule on Linux) instead of showing a
    /// generic failure.
    pub fn is_permission_denied(&self) -> bool {
        matches!(self, Error::PermissionDenied(_))
    }

    /// Returns true if this is a Stopped error.
    pub fn is_stopped(&self) -> bool {
        matches!(self, Error::Stopped)
    }

    /// Create a stall error (see [`StallError`]), wrapped as a backend error.
    pub(crate) fn stalled(kind: StallKind, waited: Duration, detail: impl Into<String>) -> Self {
        Error::Backend(Box::new(StallError::new(kind, waited, detail)))
    }

    /// The [`StallError`] inside this error, if a bounded wait in the session
    /// gave up on the device (write timeout or frame-swap stall ceiling).
    ///
    /// Returns `None` for every other error, including a transport-reported
    /// [`Error::Disconnected`].
    pub fn stall(&self) -> Option<&StallError> {
        match self {
            Error::Backend(e) => e.downcast_ref::<StallError>(),
            _ => None,
        }
    }

    /// A copy of this error for a second consumer.
    ///
    /// `Error` is not `Clone` because [`Error::Backend`] boxes an arbitrary
    /// error. The driver hands the original to the error sink (the stream's
    /// `on_error`) and this copy to `on_disconnect`. Every variant is copied
    /// exactly except an unknown boxed backend error, which keeps its message
    /// but loses its concrete type. [`StallError`] and `std::io::Error` keep
    /// their type, so [`Error::stall`] still works on the copy.
    pub(crate) fn duplicate(&self) -> Error {
        match self {
            Error::WouldBlock => Error::WouldBlock,
            Error::Stopped => Error::Stopped,
            Error::Disconnected(m) => Error::Disconnected(m.clone()),
            Error::PermissionDenied(m) => Error::PermissionDenied(m.clone()),
            Error::InvalidConfig(m) => Error::InvalidConfig(m.clone()),
            Error::Backend(e) => {
                if let Some(stall) = e.downcast_ref::<StallError>() {
                    Error::Backend(Box::new(stall.clone()))
                } else if let Some(io) = e.downcast_ref::<std::io::Error>() {
                    Error::Backend(Box::new(std::io::Error::new(io.kind(), io.to_string())))
                } else {
                    Error::Backend(Box::new(DetachedError(e.to_string())))
                }
            }
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        if err.kind() == std::io::ErrorKind::WouldBlock {
            Error::WouldBlock
        } else {
            Error::Backend(Box::new(err))
        }
    }
}

// =============================================================================
// Stall classification
// =============================================================================

/// Which bounded wait gave up on a device that never reported itself gone.
///
/// Carried by [`StallError`]. Lets an application tell a wedged device apart
/// from a pulled cable (an [`Error::Disconnected`] from the transport) when it
/// classifies the error passed to
/// [`ReconnectConfig::on_disconnect`](crate::ReconnectConfig::on_disconnect).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StallKind {
    /// A blocking transport write did not complete within its bound (for
    /// example the LaserCube USB data endpoint stopped accepting samples).
    WriteTimeout,
    /// A frame-swap device kept answering "not ready" (or `WouldBlock`) for
    /// longer than the stall ceiling derived from the frames it was playing.
    FrameReadyStall,
}

impl fmt::Display for StallKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StallKind::WriteTimeout => f.write_str("write timed out"),
            StallKind::FrameReadyStall => f.write_str("frame-swap device stalled"),
        }
    }
}

/// A bounded wait inside the session gave up, so the session treated the
/// device as disconnected.
///
/// Reported wrapped in [`Error::Backend`]; use [`Error::stall`] to get at it.
/// The device was still enumerated/reachable, so this is distinct from an
/// [`Error::Disconnected`] raised by the transport itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StallError {
    kind: StallKind,
    waited: Duration,
    detail: String,
}

impl StallError {
    pub(crate) fn new(kind: StallKind, waited: Duration, detail: impl Into<String>) -> Self {
        Self {
            kind,
            waited,
            detail: detail.into(),
        }
    }

    /// Which bounded wait tripped.
    pub fn kind(&self) -> StallKind {
        self.kind
    }

    /// How long the session waited before giving up (the bound that tripped).
    pub fn waited(&self) -> Duration {
        self.waited
    }

    /// Human-readable context (device, rate, frame size, ...).
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for StallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} after {:?}: {}", self.kind, self.waited, self.detail)
    }
}

impl StdError for StallError {}

/// Message-only stand-in for a boxed backend error that cannot be cloned.
/// Used by [`Error::duplicate`] so the copy keeps the original's text.
#[derive(Debug)]
struct DetachedError(String);

impl fmt::Display for DetachedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for DetachedError {}

/// Result type for streaming operations.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_denied_is_detected_and_distinct_from_backend() {
        let err = Error::permission_denied("no access");
        assert!(err.is_permission_denied());
        assert!(!err.is_disconnected());
        assert!(!matches!(err, Error::Backend(_)));
    }

    #[test]
    fn usb_permission_denied_carries_context() {
        let err = Error::usb_permission_denied("helios open");
        assert!(err.is_permission_denied());
        let msg = err.to_string();
        assert!(
            msg.contains("helios open"),
            "message keeps the context: {msg}"
        );
        // On Linux the message must point at the udev-rule fix so a consumer can
        // relay actionable guidance; elsewhere it is just the bare access note.
        #[cfg(target_os = "linux")]
        assert!(
            msg.contains("udev"),
            "linux message names the udev fix: {msg}"
        );
    }

    #[test]
    fn stall_error_is_reachable_and_distinct_from_disconnected() {
        let err = Error::stalled(
            StallKind::WriteTimeout,
            Duration::from_millis(1500),
            "lasercube usb data write",
        );
        let stall = err.stall().expect("stall accessor finds the StallError");
        assert_eq!(stall.kind(), StallKind::WriteTimeout);
        assert_eq!(stall.waited(), Duration::from_millis(1500));
        assert!(!err.is_disconnected());
        assert!(err.to_string().contains("write timed out"));
        assert!(Error::disconnected("USB device error").stall().is_none());
    }

    #[test]
    fn duplicate_preserves_variant_message_and_stall_kind() {
        let stall = Error::stalled(StallKind::FrameReadyStall, Duration::from_secs(3), "x");
        let copy = stall.duplicate();
        assert_eq!(copy.stall(), stall.stall());

        let gone = Error::disconnected("USB device error: No such device");
        let copy = gone.duplicate();
        assert!(copy.is_disconnected());
        assert_eq!(copy.to_string(), gone.to_string());

        let io = Error::backend(std::io::Error::new(std::io::ErrorKind::TimedOut, "t"));
        let copy = io.duplicate();
        assert_eq!(copy.to_string(), io.to_string());

        #[derive(Debug)]
        struct Opaque;
        impl fmt::Display for Opaque {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("opaque failure")
            }
        }
        impl StdError for Opaque {}
        let opaque = Error::backend(Opaque);
        assert_eq!(opaque.duplicate().to_string(), opaque.to_string());
    }
}
