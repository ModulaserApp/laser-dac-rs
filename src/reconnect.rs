//! Reconnection policy and helpers for automatic reconnection.
//!
//! Provides [`ReconnectTarget`] (device identity) and [`ReconnectPolicy`]
//! (composed behavior) used internally by [`Stream`] and [`FrameSession`]
//! when reconnection is configured via [`ReconnectConfig`].
//!
//! [`Stream`]: crate::stream::Stream
//! [`FrameSession`]: crate::presentation::FrameSession
//! [`ReconnectConfig`]: crate::config::ReconnectConfig

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::backend::{BackendKind, Error, Result};
use crate::config::ReconnectConfig;
use crate::device::{DacInfo, EnabledDacTypes};
use crate::discovery::DacDiscovery;
use crate::session::SessionExit;
use crate::stream::Dac;

type DisconnectCallback = Box<dyn FnMut(&Error) + Send + 'static>;
type ReconnectCallback = Box<dyn FnMut(&DacInfo) + Send + 'static>;
pub(crate) type DiscoveryFactory = Box<dyn Fn() -> DacDiscovery + Send + 'static>;

// =============================================================================
// ReconnectTarget
// =============================================================================

/// How to reopen a device. Populated by [`DacDiscovery::open_discovered`]
/// (and [`Dac::with_discovery_factory`]), carried by `Dac`.
pub(crate) struct ReconnectTarget {
    pub device_id: String,
    pub discovery_factory: Option<DiscoveryFactory>,
}

impl ReconnectTarget {
    /// Open a device using the configured discovery method.
    pub fn open_device(&self) -> Result<Dac> {
        let mut discovery = if let Some(factory) = &self.discovery_factory {
            factory()
        } else {
            DacDiscovery::new(EnabledDacTypes::all())
        };
        discovery.reopen_by_id(&self.device_id)
    }
}

// =============================================================================
// ReconnectPolicy
// =============================================================================

/// Composed policy: target (identity) + config (behavior).
///
/// Lives on the Stream/scheduler thread. Created from a [`ReconnectConfig`]
/// and a [`ReconnectTarget`].
pub(crate) struct ReconnectPolicy {
    pub target: ReconnectTarget,
    pub max_retries: Option<u32>,
    pub backoff: Duration,
    pub on_disconnect: Arc<Mutex<Option<DisconnectCallback>>>,
    pub on_reconnect: Arc<Mutex<Option<ReconnectCallback>>>,
}

impl ReconnectPolicy {
    /// Compose a reconnect policy from user config and device target.
    pub fn new(config: ReconnectConfig, target: ReconnectTarget) -> Self {
        Self {
            target,
            max_retries: config.max_retries,
            backoff: config.backoff,
            on_disconnect: Arc::new(Mutex::new(config.on_disconnect)),
            on_reconnect: Arc::new(Mutex::new(config.on_reconnect)),
        }
    }

    /// Check if an error is retriable (not a config or stop error).
    pub fn is_retriable(err: &Error) -> bool {
        !matches!(err, Error::InvalidConfig(_) | Error::Stopped)
    }

    /// Sleep for a duration, checking for stop requests periodically.
    ///
    /// Returns `true` if stop was requested during sleep.
    pub fn sleep_with_stop<FStop, FProgress>(
        duration: Duration,
        is_stopped: FStop,
        on_progress: &mut FProgress,
    ) -> bool
    where
        FStop: Fn() -> bool,
        FProgress: FnMut(),
    {
        const SLICE: Duration = Duration::from_millis(50);
        // Absolute deadline rather than decrementing by the nominal slice, so a
        // coarse OS timer can't stretch the total backoff far beyond `duration`.
        let deadline = Instant::now() + duration;
        loop {
            if is_stopped() {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(SLICE));
            on_progress();
        }
        is_stopped()
    }
}

/// Re-open, validate, and connect a backend using the policy retry loop.
///
/// This is the shared reconnect scaffolding used by stream and frame schedulers.
/// Scheduler-specific state reset and callback timing remain local to the caller.
///
/// `last_reconnect` is the instant the *previous* reconnect cycle completed
/// successfully (or `None` on the first ever call). It gates the immediate
/// first attempt: if the last reconnect was less than `backoff` ago the device
/// is flapping (accepts the connection, then dies immediately), so we back off
/// before even the first attempt instead of spinning disconnect→reopen→disconnect
/// with zero delay. A genuine one-off disconnect (old or absent `last_reconnect`)
/// still recovers instantly.
///
/// `cause` is the error that ended the previous connection. It is what
/// `on_disconnect` receives, so an application can tell a pulled cable
/// ([`Error::Disconnected`] from the transport) from a write timeout or a
/// stall ceiling ([`Error::stall`]).
pub(crate) fn reconnect_backend_with_retry<FStop, FValidate, FProgress>(
    policy: &ReconnectPolicy,
    cause: &Error,
    last_reconnect: Option<Instant>,
    is_stopped: FStop,
    validate: FValidate,
    mut on_progress: FProgress,
) -> std::result::Result<(DacInfo, BackendKind), SessionExit>
where
    FStop: Fn() -> bool,
    FValidate: Fn(&DacInfo, &BackendKind) -> std::result::Result<(), SessionExit>,
    FProgress: FnMut(),
{
    // Crate poisoning policy: user callbacks are invoked without holding any
    // lock, and the callback slot itself recovers from poisoning via
    // `into_inner` so a panic inside a callback cannot cascade into every
    // later reconnect cycle.
    let mut cb = policy
        .on_disconnect
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(cb) = cb.as_mut() {
        cb(cause);
    }
    if cb.is_some() {
        *policy
            .on_disconnect
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = cb;
    }

    // Flapping guard: back off before the first attempt when the previous
    // reconnect completed less than a full backoff ago.
    let flapping = is_flapping(last_reconnect, policy.backoff);

    let mut retries = 0u32;
    loop {
        on_progress();
        if is_stopped() {
            return Err(SessionExit::Stopped);
        }

        if let Some(max) = policy.max_retries {
            if retries >= max {
                return Err(SessionExit::Disconnected);
            }
        }

        // Attempt immediately on the first try; back off only *between* attempts
        // so an instantly-recoverable disconnect doesn't blank output for a full
        // backoff period before we even try to reopen. The exception is a
        // flapping device (see `flapping` above): there we back off even before
        // the first attempt so rapid connect/die cycles can't busy-loop.
        if (retries > 0 || flapping)
            && ReconnectPolicy::sleep_with_stop(policy.backoff, &is_stopped, &mut on_progress)
        {
            return Err(SessionExit::Stopped);
        }

        on_progress();
        log::info!(
            "'{}' reconnect attempt {} ...",
            policy.target.device_id,
            retries + 1
        );

        let device = match policy.target.open_device() {
            Ok(d) => d,
            Err(err) => {
                if !ReconnectPolicy::is_retriable(&err) {
                    log::error!("'{}' non-retriable error: {}", policy.target.device_id, err);
                    return Err(SessionExit::Disconnected);
                }
                log::warn!("'{}' open_device failed: {}", policy.target.device_id, err);
                retries = retries.saturating_add(1);
                continue;
            }
        };

        let mut info = device.info().clone();
        let mut backend = match device.into_backend() {
            Some(b) => b,
            None => {
                retries = retries.saturating_add(1);
                continue;
            }
        };

        if let Err(exit) = validate(&info, &backend) {
            // A discoverer may hand back an already-connected backend. Never
            // reject it without first making a best-effort safe handoff.
            backend.close_and_disconnect();
            return Err(exit);
        }

        if !backend.is_connected() {
            match backend.connect() {
                Ok(()) => {}
                Err(err) => {
                    // A failed connect does not prove the transport stayed
                    // disconnected or that output remained disabled. Preserve
                    // an output-model invariant failure as a deterministic
                    // replacement incompatibility rather than a transport loss.
                    let incompatible_output_model = backend.validate_output_model().is_err();
                    backend.close_and_disconnect();
                    if incompatible_output_model {
                        log::error!(
                            "'{}' replacement backend changed to an incompatible output model: {}",
                            policy.target.device_id,
                            err
                        );
                        return Err(SessionExit::IncompatibleDevice);
                    }
                    if !ReconnectPolicy::is_retriable(&err) {
                        log::error!("'{}' non-retriable error: {}", policy.target.device_id, err);
                        return Err(SessionExit::Disconnected);
                    }
                    log::warn!("'{}' connect failed: {}", policy.target.device_id, err);
                    retries = retries.saturating_add(1);
                    continue;
                }
            }
        }

        // A device may still have its output on from before, or a custom
        // backend may enable it while connecting. Closure is part of
        // establishing a usable connection, and a failed close is retried like
        // any other transport failure.
        if let Err(err) = backend.set_shutter(false) {
            log::warn!(
                "'{}' initial shutter close failed: {}",
                policy.target.device_id,
                err
            );
            backend.close_and_disconnect();
            retries = retries.saturating_add(1);
            continue;
        }

        // Connect may discover tighter live capabilities or even a different
        // live output model than scanning did. Refresh the public snapshot and
        // rerun the same validator before accepting the connected backend.
        info.caps = backend.caps().clone();
        if let Err(exit) = validate(&info, &backend) {
            // Repeat closure as part of the rejected-backend teardown; a
            // successful earlier command is not a substitute for explicitly
            // handing the rejected connection back in a safe state.
            backend.close_and_disconnect();
            return Err(exit);
        }

        log::info!("'{}' reconnected successfully", policy.target.device_id);
        return Ok((info, backend));
    }
}

/// Whether the first reconnect attempt should back off instead of firing
/// immediately: true when the previous reconnect completed less than `backoff`
/// ago (a flapping device that accepts the connection then dies immediately).
/// `None` (first ever reconnect) never delays.
fn is_flapping(last_reconnect: Option<Instant>, backoff: Duration) -> bool {
    last_reconnect
        .map(|t| t.elapsed() < backoff)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use crate::backend::{BackendKind, DacBackend, FifoBackend, WriteOutcome};
    use crate::buffer_estimate::{BufferEstimator, SoftwareDecayEstimator};
    use crate::device::{DacCapabilities, DacType, EnabledDacTypes, OutputModel};
    use crate::discovery::{DacDiscovery, DiscoveredDevice, DiscoveredDeviceInfo, Discoverer};
    use crate::point::LaserPoint;

    const MOCK_ID: &str = "reconmock:1";

    // -------------------------------------------------------------------------
    // ReconnectPolicy::is_retriable
    // -------------------------------------------------------------------------

    #[test]
    fn is_retriable_true_for_transient_errors() {
        assert!(ReconnectPolicy::is_retriable(&Error::disconnected("gone")));
        assert!(ReconnectPolicy::is_retriable(&Error::backend(
            std::io::Error::new(std::io::ErrorKind::TimedOut, "usb timeout")
        )));
    }

    #[test]
    fn is_retriable_false_for_config_and_stop() {
        assert!(!ReconnectPolicy::is_retriable(&Error::invalid_config(
            "bad pps"
        )));
        assert!(!ReconnectPolicy::is_retriable(&Error::Stopped));
    }

    // -------------------------------------------------------------------------
    // ReconnectPolicy::sleep_with_stop
    // -------------------------------------------------------------------------

    #[test]
    fn sleep_with_stop_completes_and_ticks_progress() {
        let ticks = Cell::new(0u32);
        let mut on_progress = || ticks.set(ticks.get() + 1);

        let start = std::time::Instant::now();
        let stopped =
            ReconnectPolicy::sleep_with_stop(Duration::from_millis(10), || false, &mut on_progress);

        assert!(!stopped, "not stopped when the stop closure stays false");
        assert!(
            ticks.get() >= 1,
            "progress callback should tick at least once"
        );
        assert!(start.elapsed() >= Duration::from_millis(10));
    }

    #[test]
    fn sleep_with_stop_returns_early_when_stopped() {
        let mut on_progress = || {};
        let start = std::time::Instant::now();
        let stopped =
            ReconnectPolicy::sleep_with_stop(Duration::from_secs(10), || true, &mut on_progress);

        assert!(stopped);
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "should not actually sleep the full duration"
        );
    }

    // -------------------------------------------------------------------------
    // Mock backend + discoverer for reconnect_backend_with_retry
    // -------------------------------------------------------------------------

    struct MockFifo {
        connected: bool,
        estimator: SoftwareDecayEstimator,
        shutter_close_count: Arc<AtomicUsize>,
        disconnect_count: Arc<AtomicUsize>,
        caps: DacCapabilities,
        live_pps_max: Option<u32>,
        change_output_model_on_connect: bool,
    }

    impl MockFifo {
        fn new(
            shutter_close_count: Arc<AtomicUsize>,
            disconnect_count: Arc<AtomicUsize>,
            live_pps_max: Option<u32>,
            change_output_model_on_connect: bool,
        ) -> Self {
            Self {
                connected: false,
                estimator: SoftwareDecayEstimator::new(),
                shutter_close_count,
                disconnect_count,
                caps: DacCapabilities {
                    pps_min: 1000,
                    pps_max: 100_000,
                    max_points_per_chunk: 1000,
                    output_model: OutputModel::NetworkFifo,
                },
                live_pps_max,
                change_output_model_on_connect,
            }
        }
    }

    impl DacBackend for MockFifo {
        fn dac_type(&self) -> DacType {
            DacType::Custom("ReconMock".into())
        }
        fn caps(&self) -> &DacCapabilities {
            &self.caps
        }
        fn connect(&mut self) -> Result<()> {
            self.connected = true;
            if let Some(max) = self.live_pps_max {
                self.caps.pps_max = max;
            }
            if self.change_output_model_on_connect {
                self.caps.output_model = OutputModel::UsbFrameSwap;
            }
            Ok(())
        }
        fn disconnect(&mut self) -> Result<()> {
            self.connected = false;
            self.disconnect_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn is_connected(&self) -> bool {
            self.connected
        }
        fn stop(&mut self) -> Result<()> {
            Ok(())
        }
        fn set_shutter(&mut self, open: bool) -> Result<()> {
            if !open {
                self.shutter_close_count.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    impl FifoBackend for MockFifo {
        fn try_write_points(&mut self, _pps: u32, _points: &[LaserPoint]) -> Result<WriteOutcome> {
            Ok(WriteOutcome::Written)
        }
        fn estimator(&self) -> &dyn BufferEstimator {
            &self.estimator
        }
    }

    #[derive(Clone, Copy)]
    enum ConnectBehavior {
        Ok,
        LivePpsMax(u32),
        OutputModelMismatch,
        InvalidConfig,
    }

    struct ReconMockDiscoverer {
        return_device: bool,
        connect: ConnectBehavior,
        connect_count: Arc<AtomicUsize>,
        shutter_close_count: Arc<AtomicUsize>,
        disconnect_count: Arc<AtomicUsize>,
    }

    impl Discoverer for ReconMockDiscoverer {
        fn dac_type(&self) -> DacType {
            DacType::Custom("ReconMock".into())
        }
        fn prefix(&self) -> &str {
            "reconmock"
        }
        fn scan(&mut self) -> Vec<DiscoveredDevice> {
            if !self.return_device {
                return vec![];
            }
            let info = DiscoveredDeviceInfo::new(
                DacType::Custom("ReconMock".into()),
                MOCK_ID,
                "Recon Mock Device",
            );
            vec![DiscoveredDevice::new(info, Box::new(()))]
        }
        fn scan_for(&mut self, _id: &str) -> Vec<DiscoveredDevice> {
            panic!("automatic reconnection must run the full scan");
        }
        fn connect(&mut self, _opaque: Box<dyn std::any::Any + Send>) -> Result<BackendKind> {
            self.connect_count.fetch_add(1, Ordering::SeqCst);
            match self.connect {
                ConnectBehavior::Ok => Ok(BackendKind::Fifo(Box::new(MockFifo::new(
                    self.shutter_close_count.clone(),
                    self.disconnect_count.clone(),
                    None,
                    false,
                )))),
                ConnectBehavior::LivePpsMax(max) => Ok(BackendKind::Fifo(Box::new(MockFifo::new(
                    self.shutter_close_count.clone(),
                    self.disconnect_count.clone(),
                    Some(max),
                    false,
                )))),
                ConnectBehavior::OutputModelMismatch => {
                    Ok(BackendKind::Fifo(Box::new(MockFifo::new(
                        self.shutter_close_count.clone(),
                        self.disconnect_count.clone(),
                        None,
                        true,
                    ))))
                }
                ConnectBehavior::InvalidConfig => Err(Error::invalid_config("mock connect reject")),
            }
        }
    }

    /// Build a policy that re-opens `MOCK_ID` via a fresh `ReconMockDiscoverer`.
    fn make_policy(
        config: ReconnectConfig,
        return_device: bool,
        connect_behavior: ConnectBehavior,
        connect_count: Arc<AtomicUsize>,
    ) -> (ReconnectPolicy, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let shutter_close_count = Arc::new(AtomicUsize::new(0));
        let disconnect_count = Arc::new(AtomicUsize::new(0));
        let factory_close_count = shutter_close_count.clone();
        let factory_disconnect_count = disconnect_count.clone();
        let factory = move || {
            let mut d = DacDiscovery::new(EnabledDacTypes::none());
            d.register(Box::new(ReconMockDiscoverer {
                return_device,
                connect: connect_behavior,
                connect_count: connect_count.clone(),
                shutter_close_count: factory_close_count.clone(),
                disconnect_count: factory_disconnect_count.clone(),
            }));
            d
        };
        let target = ReconnectTarget {
            device_id: MOCK_ID.to_string(),
            discovery_factory: Some(Box::new(factory)),
        };
        (
            ReconnectPolicy::new(config, target),
            shutter_close_count,
            disconnect_count,
        )
    }

    fn accept(_info: &DacInfo, _backend: &BackendKind) -> std::result::Result<(), SessionExit> {
        Ok(())
    }

    fn test_cause() -> Error {
        Error::disconnected("test cause")
    }

    // -------------------------------------------------------------------------
    // reconnect_backend_with_retry edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn retry_succeeds_and_fires_on_disconnect() {
        let disconnected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let disconnected_cb = disconnected.clone();
        let config = ReconnectConfig::new()
            .backoff(Duration::from_millis(1))
            .on_disconnect(move |_err| disconnected_cb.store(true, Ordering::SeqCst));
        let connect_count = Arc::new(AtomicUsize::new(0));
        let (policy, shutter_close_count, _disconnect_count) =
            make_policy(config, true, ConnectBehavior::Ok, connect_count.clone());

        let result =
            reconnect_backend_with_retry(&policy, &test_cause(), None, || false, accept, || {});

        let (info, backend) = result.expect("should reconnect");
        assert_eq!(info.id, MOCK_ID);
        assert!(
            backend.is_connected(),
            "backend should be connected on return"
        );
        assert!(
            disconnected.load(Ordering::SeqCst),
            "on_disconnect callback should fire once at the start"
        );
        assert_eq!(connect_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            shutter_close_count.load(Ordering::SeqCst),
            1,
            "reconnect must confirm shutter closure before returning"
        );
    }

    /// `on_disconnect` must see the error that actually ended the session, not
    /// a fixed placeholder, so applications can classify field disconnects.
    #[test]
    fn on_disconnect_receives_the_triggering_error() {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let seen_cb = seen.clone();
        let config = ReconnectConfig::new()
            .max_retries(0)
            .on_disconnect(move |err| seen_cb.lock().unwrap().push(err.to_string()));
        let (policy, _, _) = make_policy(
            config,
            true,
            ConnectBehavior::Ok,
            Arc::new(AtomicUsize::new(0)),
        );

        let cause = Error::disconnected("USB device error: No such device");
        let result = reconnect_backend_with_retry(&policy, &cause, None, || false, accept, || {});

        assert!(matches!(result, Err(SessionExit::Disconnected)));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![cause.to_string()],
            "on_disconnect must receive the triggering error"
        );
    }

    /// A panic while holding the on_disconnect slot's lock poisons the mutex.
    /// The retry helper must recover from the poisoning (via `into_inner`) and
    /// still invoke the stored callback exactly once — a panicked user callback
    /// must not silently disable disconnect notifications forever.
    #[test]
    fn poisoned_on_disconnect_slot_recovers_and_still_fires() {
        let fired = Arc::new(AtomicUsize::new(0));
        let fired_cb = fired.clone();
        let config = ReconnectConfig::new()
            .backoff(Duration::from_millis(1))
            .on_disconnect(move |_err| {
                fired_cb.fetch_add(1, Ordering::SeqCst);
            });
        let connect_count = Arc::new(AtomicUsize::new(0));
        let (policy, _shutter_close_count, _disconnect_count) =
            make_policy(config, true, ConnectBehavior::Ok, connect_count.clone());

        // Panic while holding the slot's lock so the mutex is left poisoned
        // with the callback still stored inside.
        let slot = policy.on_disconnect.clone();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = slot.lock().unwrap();
            panic!("poisoning the on_disconnect slot");
        }));
        assert!(panicked.is_err(), "the scoped panic must have happened");

        let result =
            reconnect_backend_with_retry(&policy, &test_cause(), None, || false, accept, || {});
        assert!(result.is_ok(), "reconnect must survive the poisoned slot");
        assert_eq!(
            fired.load(Ordering::SeqCst),
            1,
            "stored on_disconnect callback must fire exactly once after recovery"
        );
    }

    #[test]
    fn retry_exhausts_max_retries_to_disconnected() {
        // Discoverer returns no matching device → open_by_id fails (retriable).
        let config = ReconnectConfig::new()
            .max_retries(2)
            .backoff(Duration::from_millis(1));
        let connect_count = Arc::new(AtomicUsize::new(0));
        let (policy, _shutter_close_count, _disconnect_count) =
            make_policy(config, false, ConnectBehavior::Ok, connect_count.clone());

        let result =
            reconnect_backend_with_retry(&policy, &test_cause(), None, || false, accept, || {});
        assert_eq!(result.err(), Some(SessionExit::Disconnected));
        assert_eq!(
            connect_count.load(Ordering::SeqCst),
            0,
            "connect is never reached when the device is not discoverable"
        );
    }

    #[test]
    fn retry_stops_during_backoff() {
        // The first attempt is normally immediate, so drive the backoff via the
        // flapping path: a recent `last_reconnect` forces a backoff *before* the
        // first attempt. is_stopped is false on the first (top-of-loop) check and
        // true afterwards — i.e. inside the backoff sleep — so we must bail with
        // Stopped before opening.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_stop = calls.clone();
        let is_stopped = move || calls_stop.fetch_add(1, Ordering::SeqCst) >= 1;

        let config = ReconnectConfig::new().backoff(Duration::from_millis(20));
        let connect_count = Arc::new(AtomicUsize::new(0));
        let (policy, _shutter_close_count, _disconnect_count) =
            make_policy(config, true, ConnectBehavior::Ok, connect_count.clone());

        let result = reconnect_backend_with_retry(
            &policy,
            &test_cause(),
            Some(Instant::now()),
            is_stopped,
            accept,
            || {},
        );
        assert_eq!(result.err(), Some(SessionExit::Stopped));
        assert_eq!(
            connect_count.load(Ordering::SeqCst),
            0,
            "open should not run after a stop during backoff"
        );
    }

    #[test]
    fn retry_non_retriable_open_error_to_disconnected() {
        // Device is discoverable but connect() returns a non-retriable config error.
        let config = ReconnectConfig::new().backoff(Duration::from_millis(1));
        let connect_count = Arc::new(AtomicUsize::new(0));
        let (policy, _shutter_close_count, _disconnect_count) = make_policy(
            config,
            true,
            ConnectBehavior::InvalidConfig,
            connect_count.clone(),
        );

        let result =
            reconnect_backend_with_retry(&policy, &test_cause(), None, || false, accept, || {});
        assert_eq!(result.err(), Some(SessionExit::Disconnected));
        assert_eq!(
            connect_count.load(Ordering::SeqCst),
            1,
            "connect is attempted exactly once before the non-retriable bail-out"
        );
    }

    #[test]
    fn retry_reports_live_output_model_invariant_failure_as_incompatible() {
        let config = ReconnectConfig::new().backoff(Duration::from_millis(1));
        let connect_count = Arc::new(AtomicUsize::new(0));
        let (policy, shutter_close_count, disconnect_count) = make_policy(
            config,
            true,
            ConnectBehavior::OutputModelMismatch,
            connect_count.clone(),
        );

        let result =
            reconnect_backend_with_retry(&policy, &test_cause(), None, || false, accept, || {});
        assert_eq!(result.err(), Some(SessionExit::IncompatibleDevice));
        assert_eq!(connect_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            shutter_close_count.load(Ordering::SeqCst),
            1,
            "incompatible live output model must be explicitly closed"
        );
        assert_eq!(
            disconnect_count.load(Ordering::SeqCst),
            2,
            "BackendKind and reconnect teardown must both attempt disconnect"
        );
    }

    #[test]
    fn retry_revalidates_tightened_live_caps_after_connect() {
        let config = ReconnectConfig::new().backoff(Duration::from_millis(1));
        let connect_count = Arc::new(AtomicUsize::new(0));
        let (policy, shutter_close_count, disconnect_count) = make_policy(
            config,
            true,
            ConnectBehavior::LivePpsMax(20_000),
            connect_count.clone(),
        );

        let validations = Arc::new(AtomicUsize::new(0));
        let validations_cb = validations.clone();
        let validate = move |info: &DacInfo, backend: &BackendKind| {
            validations_cb.fetch_add(1, Ordering::SeqCst);
            assert_eq!(info.caps.pps_max, backend.caps().pps_max);
            if backend.caps().pps_max < 30_000 {
                Err(SessionExit::Disconnected)
            } else {
                Ok(())
            }
        };

        let result =
            reconnect_backend_with_retry(&policy, &test_cause(), None, || false, validate, || {});
        assert_eq!(result.err(), Some(SessionExit::Disconnected));
        assert_eq!(validations.load(Ordering::SeqCst), 2);
        assert_eq!(connect_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            shutter_close_count.load(Ordering::SeqCst),
            2,
            "live-cap rejection must repeat closure during explicit teardown"
        );
        assert_eq!(
            disconnect_count.load(Ordering::SeqCst),
            1,
            "a live-cap-rejected backend must be disconnected"
        );
    }

    #[test]
    fn retry_validate_rejection_propagates() {
        let config = ReconnectConfig::new().backoff(Duration::from_millis(1));
        let connect_count = Arc::new(AtomicUsize::new(0));
        let (policy, _shutter_close_count, _disconnect_count) =
            make_policy(config, true, ConnectBehavior::Ok, connect_count.clone());

        let validated = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let validated_cb = validated.clone();
        let reject = move |_info: &DacInfo, _backend: &BackendKind| {
            validated_cb.store(true, Ordering::SeqCst);
            Err(SessionExit::IncompatibleDevice)
        };

        let result =
            reconnect_backend_with_retry(&policy, &test_cause(), None, || false, reject, || {});
        assert_eq!(result.err(), Some(SessionExit::IncompatibleDevice));
        assert!(
            validated.load(Ordering::SeqCst),
            "validate closure should have run on the opened device"
        );
    }

    // -------------------------------------------------------------------------
    // is_flapping (first-attempt backoff floor)
    // -------------------------------------------------------------------------

    #[test]
    fn first_ever_reconnect_does_not_delay() {
        assert!(!is_flapping(None, Duration::from_millis(100)));
    }

    #[test]
    fn recent_reconnect_flaps_and_delays() {
        // Previous reconnect just completed → within backoff → must back off.
        assert!(is_flapping(
            Some(Instant::now()),
            Duration::from_millis(100)
        ));
    }

    #[test]
    fn old_reconnect_does_not_delay() {
        // A genuine one-off disconnect long after the last reconnect recovers
        // instantly.
        let long_ago = Instant::now() - Duration::from_secs(5);
        assert!(!is_flapping(Some(long_ago), Duration::from_millis(100)));
    }
}
