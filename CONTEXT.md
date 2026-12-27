# Project Context

This document defines load-bearing terms used in `laser-dac-rs`. Names matter: the same idea should not appear under multiple names, and unrelated ideas should not collide. Update this file when a term is sharpened during design or review.

## Domain terms

### DAC
A physical (or virtual) laser projector endpoint that consumes a stream of [Points](#point) and drives galvos/lasers. Examples: Helios, Ether Dream, IDN-capable projector, LaserCube, AVB audio device, oscilloscope in XY mode.

A `DacType` value identifies the *kind* of DAC; an individual DAC instance is a [DiscoveredDevice](#discovereddevice) once located on the system or network.

### Protocol
The wire format and discovery mechanism a particular [DAC](#dac) uses. Each protocol lives in its own module under `src/protocols/<name>/` and is feature-gated. Examples: `helios`, `ether_dream`, `idn`, `lasercube_usb`, `lasercube_wifi`, `avb`, `oscilloscope`.

A protocol owns its wire encoding, its [Backend](#backend), and its [Discoverer](#discoverer).

### Point
A single laser sample: normalized `(x, y)` plus 16-bit RGB and intensity. The crate's neutral type is `LaserPoint` in `src/types.rs`. Each [Protocol](#protocol) converts `LaserPoint` to its own wire format inside its own module — `LaserPoint` itself does not know about wire formats.

### Frame
An ordered sequence of [Points](#point) representing one logical image. `Frame` (in `src/presentation/`) wraps an `Arc<Vec<LaserPoint>>` and is cheap to clone.

### Cut
Replacing the [Frame](#frame) that is playing before its end (`FrameSession::cut_to`), where a frame otherwise plays to its end first. The next slice holds the beam where the last one ended, travels to the new frame, and is dark until it gets there. Points the [DAC](#dac) already has still play. Not the same as a disarm: the output stays open and the session keeps drawing.

### Backend
The runtime object that holds a connection to a single [DAC](#dac) and accepts writes. A backend implements `DacBackend` plus exactly one of `FifoBackend` (stream-of-points model) or `FrameSwapBackend` (whole-frame ping-pong model).

`BackendKind` is a type-erased wrapper with a private runtime variant. Its fallible constructors ensure the wrapped sub-trait agrees with the backend's advertised output model.

### OutputModel
The scheduler-relevant pacing model of a [Backend](#backend). Determines how the presentation scheduler drives writes — pacing, slice sizing, backpressure, and reconnect-state reset. Three variants live in `src/device.rs`:

- `UsbFrameSwap` — limited-depth double-buffered DACs (e.g. Helios). The scheduler waits for a "ready" signal and writes whole composed frames.
- `NetworkFifo` — FIFO-buffered DACs with a queryable queue depth (e.g. Ether Dream, LaserCube WiFi, AVB). The scheduler estimates outstanding points and tops up to a target buffer.
- `UdpTimed` — DACs paced by timed UDP chunks where OS send time, not hardware position, is the clock (e.g. IDN). The scheduler emits fixed-duration chunks against a precise deadline.

`OutputModel` is the discriminant for the per-loop scheduler strategy inside `FrameSession`: each variant has its own adapter owning pacing, slice planning, backpressure, and reconnect-state reset, while the rest of the loop body (frame intake, arm/disarm, blanking, color delay, output filter, reconnect orchestration) is shared.

### ContentSource
The seam where [Points](#point) enter the per-[OutputModel](#outputmodel) adapter. Two flavours live in `src/presentation/content_source.rs`:

- `FifoContentSource` — produces variable-sized chunks for `NetworkFifo` and `UdpTimed` adapters.
- `FrameContentSource` — produces whole frames for `UsbFrameSwap`.

`SlicePipeline` (frame-mode, in `src/presentation/slice_pipeline.rs`) implements both today. The shared cache contract is: after `produce_*` returns a non-empty slice the source caches it; on a successful write the adapter calls `commit_written` exactly once; on an explicit lifecycle reset (arm, disarm, reconnect, stop) the driver calls `discard_cached`. Sources with per-write derived state advance only in `commit_written`.

### Discoverer
A protocol-owned object that locates [DACs](#dac) of one [DacType](#dac) on the local system or network and produces [DiscoveredDevices](#discovereddevice) for them.

A `Discoverer` is responsible for:
- enumerating reachable DACs of its type (`scan`),
- locating one DAC by [stable_id](#stable_id) (`scan_for`), used to open by id. It may return as soon as that DAC answers and falls back to `scan`. Automatic reconnection always uses `scan`,
- formatting [stable_id](#stable_id) values for them,
- accepting opaque per-device data back at connect time and producing a [Backend](#backend).

The `Discoverer` trait is the seam between the discovery registry and any individual protocol. Built-in protocols and external (downstream) protocols both implement the same trait — there is no second-class "external discoverer."

### DiscoveredDevice
A located but not-yet-connected [DAC](#dac). Carries:
- a [DiscoveredDeviceInfo](#discovereddeviceinfo) (cloneable, hashable identity record),
- the [Backend](#backend) capabilities (`DacCapabilities`) snapshotted at scan time,
- opaque per-protocol connect data that the producing [Discoverer](#discoverer) accepts back.

### DiscoveredDeviceInfo
A small, cloneable, hashable identity record for a [DiscoveredDevice](#discovereddevice). Carries the [DacType](#dac), a human-readable `name`, an immutable [stable_id](#stable_id), and protocol-agnostic identifier hints (IP, MAC, hostname, USB address) that the [Discoverer](#discoverer) populates at scan time.

`DiscoveredDeviceInfo` is the right type to filter, log, or display devices without holding the connection-bearing `DiscoveredDevice`.

### stable_id
A canonical, namespaced string identifier for a [DiscoveredDevice](#discovereddevice), formatted by the producing [Discoverer](#discoverer) at scan time. The id is stable across IP changes, USB re-enumerations, and process restarts where possible (e.g. EtherDream uses MAC; IDN uses mDNS hostname; Helios uses USB serial).

`stable_id` is the canonical key for tracking, deduplication, and `open_device(id)` lookup. Each protocol prefixes its ids with its own protocol slug (`etherdream:`, `idn:`, `helios:`, …) by convention.

### Firmware profile
A record of what one Ether Dream firmware advertises (buffer capacity, max point rate, revisions, flag bits, `'v'` build string) and how it reacts to edge cases (NAK-Full, `begin` while idle, `'v'` support). `FirmwareProfile` presets cover ED1 through ED4. Each carries a `Provenance` that says whether its facts were probed on hardware, read from firmware source, or guessed.

Profiles drive the [Ether Dream simulator](#ether-dream-simulator) and test parametrisation. The backend never branches on a profile. It reacts only to what the DAC reports, and treats unknown firmware like ED2.

### Ether Dream simulator
The `sim` module, available with the `ether-dream` and `testutils` features. `EtherDreamModel` is a pure, time-driven state machine that answers Ether Dream commands as a given [Firmware profile](#firmware-profile) would. `SimServer` serves that model over real TCP and UDP sockets, with fault knobs such as dropped connections, short replies and delays. Replay tests check the model against wire captures from real hardware in `tests/fixtures/ether_dream/`.

## Architectural terms

These come from the `improve-codebase-architecture` workflow. Use them when discussing structural changes:

- **Module** — anything with an interface and an implementation.
- **Interface** — everything a caller must know to use a module: types, invariants, error modes, ordering, config.
- **Seam** — where an interface lives; a place behaviour can be altered without editing in place.
- **Adapter** — a concrete implementation of an interface at a seam.
- **Deep / shallow** — depth describes leverage at the interface. Deep = a lot of behaviour behind a small interface. Shallow = the interface is nearly as complex as the implementation.
