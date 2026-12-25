//! DAC device discovery.
//!
//! Defines the [`Discoverer`] trait — the seam where each protocol plugs in
//! its own scanning, identity formatting, and connect-time setup — plus the
//! [`DacDiscovery`] registry that aggregates them.

use std::any::Any;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::net::IpAddr;

use crate::backend::{BackendKind, Error, Result};
use crate::device::{caps_for_dac_type, DacCapabilities, DacInfo, DacType, EnabledDacTypes};
use crate::reconnect::ReconnectTarget;

// =============================================================================
// Discoverer trait
// =============================================================================

/// A protocol-owned object that locates DACs of one [`DacType`] and produces
/// [`DiscoveredDevice`]s for them.
///
/// Built-in and external (downstream) protocols both implement the same trait.
///
/// # Example
///
/// ```ignore
/// use laser_dac::{
///     BackendKind, DacCapabilities, DacType, DiscoveredDevice,
///     DiscoveredDeviceInfo, Discoverer, Result,
/// };
/// use std::any::Any;
///
/// struct MyClosedDacDiscoverer { /* ... */ }
///
/// struct MyConnectData { /* ... */ }
///
/// impl Discoverer for MyClosedDacDiscoverer {
///     fn dac_type(&self) -> DacType {
///         DacType::Custom("MyClosedDAC".into())
///     }
///
///     fn prefix(&self) -> &str { "myclosed" }
///
///     fn scan(&mut self) -> Vec<DiscoveredDevice> {
///         // build DiscoveredDevice with stable_id and caps populated
///         vec![]
///     }
///
///     fn connect(&mut self, opaque: Box<dyn Any + Send>) -> Result<BackendKind> {
///         todo!()
///     }
/// }
/// ```
pub trait Discoverer: Send {
    /// The DAC type this discoverer handles.
    fn dac_type(&self) -> DacType;

    /// Stable-id prefix this discoverer's devices use, e.g. `"etherdream"`.
    ///
    /// Used by `open_by_id` to narrow scans to a single discoverer when the
    /// caller's id has a known prefix. Must be unique across registered
    /// discoverers; [`DacDiscovery::register`] panics on duplicates.
    fn prefix(&self) -> &str;

    /// Locate reachable DACs on the system / network.
    ///
    /// Each returned [`DiscoveredDevice`] must have its `stable_id` and `caps`
    /// populated by the implementer.
    fn scan(&mut self) -> Vec<DiscoveredDevice>;

    /// Locate the one device that answers to `id`, its `stable_id` or one of
    /// its [`legacy_ids`](DiscoveredDeviceInfo::legacy_ids).
    ///
    /// Opening by id uses this instead of [`scan`](Self::scan). The default runs
    /// a full scan. Override it when a scan waits out a fixed window, to return
    /// as soon as the device has answered. Automatic reconnection never calls
    /// it: it always runs `scan`.
    ///
    /// The result may hold other devices too, and holds no match when the
    /// device is not reachable. The match must be the same as `scan` would
    /// return, and an absent device must not take longer than `scan`.
    fn scan_for(&mut self, id: &str) -> Vec<DiscoveredDevice> {
        let _ = id;
        self.scan()
    }

    /// Open a connection to a previously-scanned device.
    ///
    /// `opaque` is the connect-time data the discoverer attached to the
    /// `DiscoveredDevice`. Implementations downcast it to their internal type.
    fn connect(&mut self, opaque: Box<dyn Any + Send>) -> Result<BackendKind>;
}

// =============================================================================
// DiscoveredDevice
// =============================================================================

/// A discovered but not-yet-connected DAC device.
///
/// Use [`DacDiscovery::connect`] to establish a connection and get a backend.
///
/// # Ownership
///
/// This is connection-bearing scan state. Some protocols attach handles or
/// other resources needed for connect-time handoff. Pass cloneable
/// [`DiscoveredDeviceInfo`] or [`DacInfo`] values to UI/control code, but keep
/// the `DiscoveredDevice` itself owned by the worker that may connect it.
/// [`DacDiscovery::connect`] and [`DacDiscovery::open_discovered`] consume the
/// device to make that ownership transfer explicit.
pub struct DiscoveredDevice {
    info: DiscoveredDeviceInfo,
    caps: DacCapabilities,
    discoverer_index: Option<usize>,
    connect_data: Box<dyn Any + Send>,
}

impl DiscoveredDevice {
    /// Build a device with capabilities derived from `info.dac_type` via
    /// [`caps_for_dac_type`]. Use [`with_caps`](Self::with_caps) when caps
    /// must be authored from runtime data (e.g., oscilloscope sample rate).
    pub fn new(info: DiscoveredDeviceInfo, connect_data: Box<dyn Any + Send>) -> Self {
        let caps = caps_for_dac_type(&info.dac_type);
        Self {
            info,
            caps,
            discoverer_index: None,
            connect_data,
        }
    }

    /// Override the auto-derived capabilities. Chainable from [`new`](Self::new).
    pub fn with_caps(mut self, caps: DacCapabilities) -> Self {
        self.caps = caps;
        self
    }

    pub fn name(&self) -> &str {
        &self.info.name
    }

    pub fn dac_type(&self) -> &DacType {
        &self.info.dac_type
    }

    pub fn caps(&self) -> &DacCapabilities {
        &self.caps
    }

    pub fn info(&self) -> &DiscoveredDeviceInfo {
        &self.info
    }

    /// Clone this scan result into lightweight DAC metadata.
    ///
    /// Unlike [`DiscoveredDevice`], the returned [`DacInfo`] is safe to clone,
    /// store, and send to UI/control code. It does not carry connect-time state.
    pub fn dac_info(&self) -> DacInfo {
        DacInfo {
            id: self.info.stable_id.clone(),
            name: self.info.name.clone(),
            kind: self.info.dac_type.clone(),
            caps: self.caps.clone(),
        }
    }
}

impl fmt::Debug for DiscoveredDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscoveredDevice")
            .field("info", &self.info)
            .field("caps", &self.caps)
            .field("discoverer_index", &self.discoverer_index)
            .field("connect_data", &"<opaque>")
            .finish()
    }
}

/// Lightweight info about a discovered device.
///
/// Cloneable and used for filtering, logging, and display without consuming
/// the original [`DiscoveredDevice`].
///
/// # Identity contract
///
/// [`PartialEq`], [`Eq`], and [`Hash`] consider only [`stable_id`](Self::stable_id);
/// the other fields (IP, MAC, hostname, …) are presentation hints that may
/// drift between scans and do not affect identity. This is sound for infos
/// produced by a registered [`Discoverer`] because [`DacDiscovery::register`]
/// guarantees [`Discoverer::prefix`] is unique, which makes the
/// `<prefix>:<rest>` namespace globally collision-free across discoverers.
///
/// If you construct a `DiscoveredDeviceInfo` manually (outside the registry)
/// you are responsible for keeping `stable_id` collision-free; otherwise two
/// distinct devices may compare equal.
#[derive(Debug, Clone)]
pub struct DiscoveredDeviceInfo {
    /// The DAC type.
    pub dac_type: DacType,
    /// Canonical, namespaced identifier set by the producing [`Discoverer`].
    pub stable_id: String,
    /// Prior-format identifiers this device also answers to.
    ///
    /// A protocol that changed its `stable_id` scheme records the old id(s)
    /// here so callers holding a saved (pre-change) id can still resolve the
    /// device without re-pairing. Does not participate in identity
    /// ([`PartialEq`]/[`Eq`]/[`Hash`] consider only `stable_id`) and is
    /// consulted only by `open_by_id`.
    pub legacy_ids: Vec<String>,
    /// Human-readable name set by the producing [`Discoverer`].
    pub name: String,
    /// IP address for network devices.
    pub ip_address: Option<IpAddr>,
    /// MAC address (Ether Dream).
    pub mac_address: Option<[u8; 6]>,
    /// Hostname (IDN).
    pub hostname: Option<String>,
    /// USB bus:address (LaserCube USB).
    pub usb_address: Option<String>,
    /// Hardware/serial name (Helios, LaserCube USB, AVB).
    pub hardware_name: Option<String>,
    /// Disambiguation index when multiple identical devices are present (AVB).
    pub device_index: Option<u16>,
}

impl DiscoveredDeviceInfo {
    /// Build a minimal info with all identifier hints set to `None`.
    /// Use the `with_*` chainable setters to populate the protocol-relevant
    /// fields.
    pub fn new(dac_type: DacType, stable_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            dac_type,
            stable_id: stable_id.into(),
            legacy_ids: Vec::new(),
            name: name.into(),
            ip_address: None,
            mac_address: None,
            hostname: None,
            usb_address: None,
            hardware_name: None,
            device_index: None,
        }
    }

    pub fn with_ip(mut self, ip: IpAddr) -> Self {
        self.ip_address = Some(ip);
        self
    }

    pub fn with_mac(mut self, mac: [u8; 6]) -> Self {
        self.mac_address = Some(mac);
        self
    }

    pub fn with_hostname(mut self, hostname: impl Into<String>) -> Self {
        self.hostname = Some(hostname.into());
        self
    }

    pub fn with_usb_address(mut self, addr: impl Into<String>) -> Self {
        self.usb_address = Some(addr.into());
        self
    }

    pub fn with_hardware_name(mut self, name: impl Into<String>) -> Self {
        self.hardware_name = Some(name.into());
        self
    }

    pub fn with_device_index(mut self, index: u16) -> Self {
        self.device_index = Some(index);
        self
    }

    /// Record a prior-format id this device also answers to (see
    /// [`legacy_ids`](Self::legacy_ids)). Chainable; pushes onto the list.
    pub fn with_legacy_id(mut self, id: impl Into<String>) -> Self {
        self.legacy_ids.push(id.into());
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The id is prefixed with the protocol slug (`etherdream:`, `idn:`,
    /// `helios:`, …) and is stable across IP/USB re-enumerations where the
    /// protocol can compute one.
    pub fn stable_id(&self) -> &str {
        &self.stable_id
    }

    /// Whether `id` is this device's stable id or one of its legacy ids.
    pub(crate) fn answers_to(&self, id: &str) -> bool {
        self.stable_id == id || self.legacy_ids.iter().any(|l| l == id)
    }
}

impl PartialEq for DiscoveredDeviceInfo {
    fn eq(&self, other: &Self) -> bool {
        self.stable_id == other.stable_id
    }
}

impl Eq for DiscoveredDeviceInfo {}

impl Hash for DiscoveredDeviceInfo {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.stable_id.hash(state);
    }
}

/// Downcast the connect-data box passed to [`Discoverer::connect`] back to
/// the producing protocol's concrete type.
///
/// A failure here indicates a registry invariant violation: a
/// `DiscoveredDevice` was routed to a discoverer that did not produce it.
/// This is unreachable in practice — [`DacDiscovery`] tags every scanned
/// device with the index of its producing discoverer and dispatches
/// `connect()` back to that same discoverer.
pub fn downcast_connect_data<T: 'static>(
    opaque: Box<dyn Any + Send>,
    protocol: &str,
) -> Result<Box<T>> {
    opaque.downcast::<T>().map_err(|_| {
        Error::invalid_config(format!(
            "internal: connect data for {} routed to wrong discoverer (registry invariant violation)",
            protocol
        ))
    })
}

/// Slug a free-form device name into an ASCII-safe id segment.
///
/// Used by protocols whose stable id derives from a human-readable device
/// name (AVB, Oscilloscope).
pub fn slugify_device_id(name: &str) -> String {
    let normalized = name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_ascii_lowercase();
    let mut slug = String::with_capacity(normalized.len());
    let mut prev_dash = false;

    for ch in normalized.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }

    slug.trim_matches('-').to_string()
}

// =============================================================================
// DacDiscovery — registry
// =============================================================================

fn register_builtins(_this: &mut DacDiscovery, _enabled: &EnabledDacTypes) {
    #[cfg(feature = "helios")]
    if _enabled.is_enabled(DacType::Helios) {
        if let Some(d) = crate::protocols::helios::HeliosDiscoverer::new() {
            _this.register(Box::new(d));
        }
    }
    #[cfg(feature = "ether-dream")]
    if _enabled.is_enabled(DacType::EtherDream) {
        _this.register(Box::new(
            crate::protocols::ether_dream::EtherDreamDiscoverer::new(),
        ));
    }
    #[cfg(feature = "idn")]
    if _enabled.is_enabled(DacType::Idn) {
        _this.register(Box::new(crate::protocols::idn::IdnDiscoverer::new()));
    }
    #[cfg(feature = "lasercube-network")]
    if _enabled.is_enabled(DacType::LaserCubeNetwork) {
        _this.register(Box::new(
            crate::protocols::lasercube_network::LaserCubeNetworkDiscoverer::new(),
        ));
    }
    #[cfg(feature = "lasercube-usb")]
    if _enabled.is_enabled(DacType::LaserCubeUsb) {
        if let Some(d) = crate::protocols::lasercube_usb::LaserCubeUsbDiscoverer::new() {
            _this.register(Box::new(d));
        }
    }
    #[cfg(feature = "oscilloscope")]
    if _enabled.is_enabled(DacType::Oscilloscope) {
        _this.register(Box::new(
            crate::protocols::oscilloscope::OscilloscopeDiscoverer::new(),
        ));
    }
    #[cfg(feature = "avb")]
    if _enabled.is_enabled(DacType::Avb) {
        _this.register(Box::new(crate::protocols::avb::AvbDiscoverer::new()));
    }
}

/// DAC discovery coordinator.
///
/// Owns a registry of [`Discoverer`] implementations — both built-in and
/// downstream-registered — and dispatches `scan`/`connect` across them.
///
/// Built-in discoverers are registered eagerly by [`DacDiscovery::new`] for
/// each [`DacType`] enabled in the supplied [`EnabledDacTypes`]. To replace
/// a built-in with a custom-configured one (e.g., IDN with specific scan
/// addresses for testing), construct with that type masked out and then
/// [`register`](Self::register) the custom discoverer.
pub struct DacDiscovery {
    discoverers: Vec<Box<dyn Discoverer>>,
}

impl DacDiscovery {
    /// Create a new DAC discovery instance.
    ///
    /// Eagerly registers all built-in discoverers whose [`DacType`] is in
    /// `enabled` and whose feature flag is on. USB-backed discoverers
    /// (Helios, LaserCube USB) are silently skipped if their controller
    /// fails to initialize.
    pub fn new(enabled: EnabledDacTypes) -> Self {
        let mut this = Self {
            discoverers: Vec::new(),
        };
        register_builtins(&mut this, &enabled);
        this
    }

    /// Register a discoverer.
    ///
    /// # Panics
    ///
    /// Panics if [`Discoverer::prefix`] is empty, or if another registered
    /// discoverer already uses the same prefix. Prefixes must be unique and
    /// non-empty to keep `open_by_id` dispatch deterministic — an empty
    /// prefix would otherwise capture every prefix-less id.
    pub fn register(&mut self, discoverer: Box<dyn Discoverer>) {
        let prefix = discoverer.prefix().to_string();
        assert!(
            !prefix.is_empty(),
            "DacDiscovery::register: discoverer prefix must not be empty"
        );
        if self.discoverers.iter().any(|d| d.prefix() == prefix) {
            panic!(
                "DacDiscovery::register: duplicate discoverer prefix {:?}",
                prefix
            );
        }
        self.discoverers.push(discoverer);
    }

    /// Scan for available DAC devices across all registered discoverers.
    pub fn scan(&mut self) -> Vec<DiscoveredDevice> {
        let mut out = Vec::new();
        for idx in 0..self.discoverers.len() {
            out.extend(self.scan_one(idx));
        }
        out
    }

    fn scan_one(&mut self, idx: usize) -> Vec<DiscoveredDevice> {
        let devices = self.discoverers[idx].scan();
        Self::tag(devices, idx)
    }

    fn tag(mut devices: Vec<DiscoveredDevice>, idx: usize) -> Vec<DiscoveredDevice> {
        for device in &mut devices {
            device.discoverer_index = Some(idx);
        }
        devices
    }

    /// Connect to a previously discovered device.
    ///
    /// Consumes the [`DiscoveredDevice`] so protocol-owned connect data has a
    /// single handoff path from scan to backend construction.
    pub fn connect(&mut self, device: DiscoveredDevice) -> Result<BackendKind> {
        let idx = device.discoverer_index.ok_or_else(|| {
            Error::invalid_config(
                "DiscoveredDevice has no discoverer_index — was it produced by a registry scan?",
            )
        })?;
        let stable_id = &device.info.stable_id;
        let discoverer = self.discoverers.get_mut(idx).ok_or_else(|| {
            Error::invalid_config(format!(
                "discoverer for {} not found in registry",
                stable_id
            ))
        })?;
        discoverer.connect(device.connect_data)
    }

    /// Open a previously discovered device and return a high-level
    /// [`crate::stream::Dac`].
    ///
    /// This preserves scan locality: no additional discovery scan is performed.
    /// The returned `Dac` carries a reconnect target based on the device's
    /// stable id. Reconnection still re-discovers by id because a fresh backend
    /// needs fresh protocol-owned connect data after a disconnect.
    pub fn open_discovered(&mut self, device: DiscoveredDevice) -> Result<crate::stream::Dac> {
        let mut dac_info = device.dac_info();
        let backend = self.connect(device)?;
        dac_info.caps = backend.caps().clone();

        let device_id = dac_info.id.clone();
        let mut dac = crate::stream::Dac::new(dac_info, backend);
        dac.reconnect_target = Some(ReconnectTarget {
            device_id,
            discovery_factory: None,
        });
        Ok(dac)
    }

    /// Scan for a device by stable ID, connect, and return a `Dac`.
    ///
    /// When the ID carries a protocol prefix (`prefix:rest`), only that
    /// protocol's discoverer is asked, through [`Discoverer::scan_for`]. If the prefix matches no registered
    /// discoverer, the call fails fast without scanning. A prefix-less id
    /// falls back to scanning every registered discoverer.
    ///
    /// A device matches when `id` equals its current `stable_id` **or** any of
    /// its [`legacy_ids`](DiscoveredDeviceInfo::legacy_ids), so ids saved before
    /// a protocol changed its id scheme still resolve without re-pairing. Legacy
    /// ids keep the same prefix, so prefix dispatch is unaffected.
    pub(crate) fn open_by_id(&mut self, id: &str) -> Result<crate::stream::Dac> {
        self.open_matching(id, |discoverer| discoverer.scan_for(id))
    }

    /// Like [`open_by_id`](Self::open_by_id), but always with a full scan. For
    /// automatic reconnection, where the session may still be armed: output must
    /// not resume sooner after a dropout than a scan takes, and a device that
    /// announces itself while still starting up gets the rest of the window.
    pub(crate) fn reopen_by_id(&mut self, id: &str) -> Result<crate::stream::Dac> {
        self.open_matching(id, |discoverer| discoverer.scan())
    }

    fn open_matching(
        &mut self,
        id: &str,
        locate: impl FnOnce(&mut dyn Discoverer) -> Vec<DiscoveredDevice>,
    ) -> Result<crate::stream::Dac> {
        let (id_prefix, has_prefix) = match id.split_once(':') {
            Some((p, _)) => (p, true),
            None => ("", false),
        };
        let matching = self
            .discoverers
            .iter()
            .position(|d| d.prefix() == id_prefix);
        let discovered = match (matching, has_prefix) {
            (Some(idx), _) => Self::tag(locate(self.discoverers[idx].as_mut()), idx),
            (None, true) => {
                return Err(Error::disconnected(format!(
                    "DAC not found: {} (no discoverer registered for prefix {:?})",
                    id, id_prefix
                )));
            }
            (None, false) => self.scan(),
        };

        let device = discovered
            .into_iter()
            .find(|d| d.info.answers_to(id))
            .ok_or_else(|| Error::disconnected(format!("DAC not found: {}", id)))?;

        self.open_discovered(device)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::backend::{BackendKind, DacBackend, FifoBackend};
    use crate::device::DacCapabilities;
    use crate::point::LaserPoint;
    use crate::WriteOutcome;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    // -------------------------------------------------------------------------
    // Mock discoverer for registry tests + canonical example for downstream.
    // -------------------------------------------------------------------------

    #[derive(Debug, Clone)]
    struct MockConnectionInfo {
        _device_id: u32,
    }

    struct MockBackend {
        connected: bool,
        estimator: crate::buffer_estimate::SoftwareDecayEstimator,
    }

    impl DacBackend for MockBackend {
        fn dac_type(&self) -> DacType {
            DacType::Custom("MockDAC".into())
        }

        fn caps(&self) -> &DacCapabilities {
            static CAPS: DacCapabilities = DacCapabilities {
                pps_min: 1,
                pps_max: 100_000,
                max_points_per_chunk: 4096,
                output_model: crate::device::OutputModel::NetworkFifo,
            };
            &CAPS
        }

        fn connect(&mut self) -> Result<()> {
            self.connected = true;
            Ok(())
        }

        fn disconnect(&mut self) -> Result<()> {
            self.connected = false;
            Ok(())
        }

        fn is_connected(&self) -> bool {
            self.connected
        }

        fn stop(&mut self) -> Result<()> {
            Ok(())
        }

        fn set_shutter(&mut self, _open: bool) -> Result<()> {
            Ok(())
        }
    }

    impl FifoBackend for MockBackend {
        fn try_write_points(&mut self, _pps: u32, _points: &[LaserPoint]) -> Result<WriteOutcome> {
            Ok(WriteOutcome::Written)
        }

        fn estimator(&self) -> &dyn crate::buffer_estimate::BufferEstimator {
            &self.estimator
        }
    }

    struct MockDiscoverer {
        scan_count: Arc<AtomicUsize>,
        connect_called: Arc<AtomicBool>,
        prefix: String,
        devices_to_return: Vec<(u32, Option<IpAddr>)>,
        /// Legacy id attached to every scanned device (prefixed with `prefix`).
        legacy_id: Option<String>,
    }

    impl MockDiscoverer {
        fn new(devices: Vec<(u32, Option<IpAddr>)>) -> Self {
            Self {
                scan_count: Arc::new(AtomicUsize::new(0)),
                connect_called: Arc::new(AtomicBool::new(false)),
                prefix: "mockdac".to_string(),
                devices_to_return: devices,
                legacy_id: None,
            }
        }

        fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
            self.prefix = prefix.into();
            self
        }

        fn with_legacy_id(mut self, id: impl Into<String>) -> Self {
            self.legacy_id = Some(id.into());
            self
        }
    }

    impl Discoverer for MockDiscoverer {
        fn dac_type(&self) -> DacType {
            DacType::Custom("MockDAC".into())
        }

        fn prefix(&self) -> &str {
            &self.prefix
        }

        fn scan(&mut self) -> Vec<DiscoveredDevice> {
            self.scan_count.fetch_add(1, Ordering::SeqCst);
            self.devices_to_return
                .iter()
                .map(|(id, ip)| {
                    let hardware_name = format!("Mock Device {}", id);
                    let stable_id = match ip {
                        Some(addr) => format!("{}:{}", self.prefix, addr),
                        None => format!("{}:{}", self.prefix, id),
                    };
                    let mut info = DiscoveredDeviceInfo::new(
                        DacType::Custom("MockDAC".into()),
                        stable_id,
                        &hardware_name,
                    )
                    .with_hardware_name(hardware_name);
                    if let Some(addr) = ip {
                        info = info.with_ip(*addr);
                    }
                    if let Some(legacy) = &self.legacy_id {
                        info = info.with_legacy_id(legacy.clone());
                    }
                    DiscoveredDevice::new(info, Box::new(MockConnectionInfo { _device_id: *id }))
                })
                .collect()
        }

        fn connect(&mut self, opaque: Box<dyn Any + Send>) -> Result<BackendKind> {
            self.connect_called.store(true, Ordering::SeqCst);
            let _ = downcast_connect_data::<MockConnectionInfo>(opaque, "MockDAC")?;
            Ok(BackendKind::Fifo(Box::new(MockBackend {
                connected: false,
                estimator: crate::buffer_estimate::SoftwareDecayEstimator::new(),
            })))
        }
    }

    #[test]
    fn slugify_collapses_whitespace_and_punctuation() {
        assert_eq!(slugify_device_id("MOTU AVB Main"), "motu-avb-main");
        assert_eq!(slugify_device_id("  Hello, World!  "), "hello-world");
        assert_eq!(slugify_device_id("Built-in Output"), "built-in-output");
    }

    #[test]
    fn discoverer_scan_is_called() {
        let discoverer = MockDiscoverer::new(vec![(1, Some("10.0.0.1".parse().unwrap()))]);
        let scan_count = discoverer.scan_count.clone();

        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(discoverer));

        assert_eq!(scan_count.load(Ordering::SeqCst), 0);
        let devices = discovery.scan();
        assert_eq!(scan_count.load(Ordering::SeqCst), 1);
        assert_eq!(devices.len(), 1);
    }

    #[test]
    fn discoverer_device_info_is_populated() {
        let discoverer = MockDiscoverer::new(vec![(42, Some("192.168.1.100".parse().unwrap()))]);

        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(discoverer));

        let devices = discovery.scan();
        assert_eq!(devices.len(), 1);

        let device = &devices[0];
        assert_eq!(device.dac_type(), &DacType::Custom("MockDAC".into()));
        assert_eq!(
            device.info().ip_address,
            Some("192.168.1.100".parse().unwrap())
        );
        assert_eq!(device.info().hardware_name, Some("Mock Device 42".into()));
        assert_eq!(device.info().stable_id, "mockdac:192.168.1.100");
    }

    #[test]
    fn discoverer_connect_dispatches_to_owning_registry() {
        let discoverer = MockDiscoverer::new(vec![(99, None)]);
        let connect_called = discoverer.connect_called.clone();

        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(discoverer));

        let devices = discovery.scan();
        assert_eq!(devices.len(), 1);
        assert!(!connect_called.load(Ordering::SeqCst));

        let backend = discovery.connect(devices.into_iter().next().unwrap());
        assert!(backend.is_ok());
        assert!(connect_called.load(Ordering::SeqCst));

        let backend = backend.unwrap();
        assert_eq!(backend.dac_type(), DacType::Custom("MockDAC".into()));
    }

    #[test]
    fn discovered_device_clones_to_dac_info_without_consuming_connect_state() {
        let discoverer = MockDiscoverer::new(vec![(7, None)]);

        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(discoverer));

        let device = discovery.scan().into_iter().next().unwrap();
        let info = device.dac_info();

        assert_eq!(info.id, "mockdac:7");
        assert_eq!(info.name, "Mock Device 7");
        assert_eq!(info.kind, DacType::Custom("MockDAC".into()));
        assert_eq!(
            info.caps.max_points_per_chunk,
            device.caps().max_points_per_chunk
        );

        let backend = discovery.connect(device);
        assert!(backend.is_ok());
    }

    #[test]
    fn open_discovered_consumes_scan_result_without_rescanning() {
        let discoverer = MockDiscoverer::new(vec![(11, None)]);
        let scan_count = discoverer.scan_count.clone();
        let connect_called = discoverer.connect_called.clone();

        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(discoverer));

        let device = discovery.scan().into_iter().next().unwrap();
        assert_eq!(scan_count.load(Ordering::SeqCst), 1);

        let dac = discovery.open_discovered(device).unwrap();

        assert_eq!(scan_count.load(Ordering::SeqCst), 1);
        assert!(connect_called.load(Ordering::SeqCst));
        assert_eq!(dac.id(), "mockdac:11");
        assert!(dac.has_backend());

        let reconnect_target = dac.reconnect_target.as_ref().unwrap();
        assert_eq!(reconnect_target.device_id, "mockdac:11");
        assert!(reconnect_target.discovery_factory.is_none());
    }

    #[test]
    fn open_discovered_can_compose_factory_for_reconnect_without_calling_it() {
        let discoverer = MockDiscoverer::new(vec![(12, None)]);
        let factory_count = Arc::new(AtomicUsize::new(0));
        let factory_count_for_closure = factory_count.clone();

        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(discoverer));

        let device = discovery.scan().into_iter().next().unwrap();
        let dac = discovery
            .open_discovered(device)
            .unwrap()
            .with_discovery_factory(move || {
                factory_count_for_closure.fetch_add(1, Ordering::SeqCst);
                DacDiscovery::new(EnabledDacTypes::none())
            });

        assert_eq!(factory_count.load(Ordering::SeqCst), 0);
        let reconnect_target = dac.reconnect_target.as_ref().unwrap();
        assert_eq!(reconnect_target.device_id, "mockdac:12");
        assert!(reconnect_target.discovery_factory.is_some());
    }

    #[test]
    fn multiple_discoverers_with_distinct_prefixes() {
        let discoverer1 = MockDiscoverer::new(vec![(1, None)]).with_prefix("mock-a");
        let discoverer2 = MockDiscoverer::new(vec![(2, None), (3, None)]).with_prefix("mock-b");

        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(discoverer1));
        discovery.register(Box::new(discoverer2));

        let devices = discovery.scan();
        assert_eq!(devices.len(), 3);
    }

    #[test]
    #[should_panic(expected = "duplicate discoverer prefix")]
    fn registering_duplicate_prefix_panics() {
        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(MockDiscoverer::new(vec![]).with_prefix("dup")));
        discovery.register(Box::new(MockDiscoverer::new(vec![]).with_prefix("dup")));
    }

    #[test]
    #[should_panic(expected = "prefix must not be empty")]
    fn registering_empty_prefix_panics() {
        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(MockDiscoverer::new(vec![]).with_prefix("")));
    }

    #[test]
    fn open_by_id_resolves_via_legacy_id() {
        // Device's primary id is the IP form; it also answers to a legacy id.
        let discoverer = MockDiscoverer::new(vec![(1, Some("10.0.0.1".parse().unwrap()))])
            .with_prefix("mockdac")
            .with_legacy_id("mockdac:old-saved-id");

        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(discoverer));

        // Querying by the legacy id resolves the same device...
        let dac = discovery.open_by_id("mockdac:old-saved-id").unwrap();
        // ...but the returned Dac carries the *new* (primary) id.
        assert_eq!(dac.id(), "mockdac:10.0.0.1");
    }

    #[test]
    fn open_by_id_still_resolves_via_primary_id_when_legacy_present() {
        let discoverer = MockDiscoverer::new(vec![(1, Some("10.0.0.1".parse().unwrap()))])
            .with_prefix("mockdac")
            .with_legacy_id("mockdac:old-saved-id");

        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(discoverer));

        let dac = discovery.open_by_id("mockdac:10.0.0.1").unwrap();
        assert_eq!(dac.id(), "mockdac:10.0.0.1");
    }

    #[test]
    fn open_by_id_unknown_id_with_known_prefix_still_fails() {
        let discoverer = MockDiscoverer::new(vec![(1, Some("10.0.0.1".parse().unwrap()))])
            .with_prefix("mockdac")
            .with_legacy_id("mockdac:old-saved-id");

        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(discoverer));

        // Neither primary nor legacy — must not resolve.
        assert!(discovery.open_by_id("mockdac:nope").is_err());
    }

    struct TargetedDiscoverer {
        inner: MockDiscoverer,
        calls: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Discoverer for TargetedDiscoverer {
        fn dac_type(&self) -> DacType {
            self.inner.dac_type()
        }

        fn prefix(&self) -> &str {
            self.inner.prefix()
        }

        fn scan(&mut self) -> Vec<DiscoveredDevice> {
            self.calls.lock().unwrap().push("scan".to_string());
            self.inner.scan()
        }

        fn scan_for(&mut self, id: &str) -> Vec<DiscoveredDevice> {
            self.calls.lock().unwrap().push(format!("scan_for {id}"));
            self.inner.scan()
        }

        fn connect(&mut self, opaque: Box<dyn Any + Send>) -> Result<BackendKind> {
            self.inner.connect(opaque)
        }
    }

    #[test]
    fn opening_searches_for_the_device_and_reconnecting_runs_a_full_scan() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let other = MockDiscoverer::new(vec![(1, None)]).with_prefix("other");
        let other_scans = other.scan_count.clone();

        let mut discovery = DacDiscovery::new(EnabledDacTypes::none());
        discovery.register(Box::new(other));
        discovery.register(Box::new(TargetedDiscoverer {
            inner: MockDiscoverer::new(vec![(6, None), (7, None)]),
            calls: calls.clone(),
        }));

        let dac = discovery.open_by_id("mockdac:7").unwrap();

        assert_eq!(dac.id(), "mockdac:7");
        assert_eq!(*calls.lock().unwrap(), ["scan_for mockdac:7"]);

        calls.lock().unwrap().clear();
        let dac = discovery.reopen_by_id("mockdac:7").unwrap();
        assert_eq!(dac.id(), "mockdac:7");
        assert_eq!(*calls.lock().unwrap(), ["scan"]);
        assert_eq!(other_scans.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn legacy_ids_do_not_affect_identity() {
        let a = DiscoveredDeviceInfo::new(DacType::Custom("X".into()), "x:1", "a")
            .with_legacy_id("x:old");
        let b = DiscoveredDeviceInfo::new(DacType::Custom("X".into()), "x:1", "b");
        // Same stable_id, differing legacy_ids → still equal + same hash.
        assert_eq!(a, b);

        use std::collections::hash_map::DefaultHasher;
        let mut h1 = DefaultHasher::new();
        a.hash(&mut h1);
        let mut h2 = DefaultHasher::new();
        b.hash(&mut h2);
        assert_eq!(h1.finish(), h2.finish());
    }

    #[test]
    fn info_eq_and_hash_use_only_stable_id() {
        let mut a = DiscoveredDeviceInfo::new(DacType::Custom("X".into()), "x:1", "first")
            .with_ip("10.0.0.1".parse().unwrap());
        let mut b = a.clone();
        b.name = "second".into();
        b.ip_address = Some("10.0.0.2".parse().unwrap());
        assert_eq!(a, b);

        b.stable_id = "x:2".into();
        assert_ne!(a, b);

        use std::collections::hash_map::DefaultHasher;
        a.ip_address = Some("172.16.0.1".parse().unwrap());
        b.stable_id = a.stable_id.clone();
        let mut h1 = DefaultHasher::new();
        a.hash(&mut h1);
        let mut h2 = DefaultHasher::new();
        b.hash(&mut h2);
        assert_eq!(h1.finish(), h2.finish());
    }
}
