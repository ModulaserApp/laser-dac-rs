//! IDN DAC streaming backend implementation.

use crate::backend::{DacBackend, FifoBackend, WriteOutcome};
use crate::buffer_estimate::{BufferEstimator, SoftwareDecayEstimator};
use crate::device::{DacCapabilities, DacType};
use crate::error::{Error, Result};
use crate::point::LaserPoint;
use crate::protocols::idn::dac::stream::PointFormat;
use crate::protocols::idn::dac::{stream, ServerInfo, ServiceInfo};
use crate::protocols::idn::protocol::{PointExtended, PointXyrgbHighRes, PointXyrgbi};
use crossbeam_queue::ArrayQueue;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const IDN_WORKER_QUEUE_CAPACITY: usize = 8;

/// How often the worker upgrades a data send to an ACK request (or, while
/// idle, sends a ping) to prove the device is still alive.
const ACK_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// How long to wait for an ACK/ping response before counting it as a miss.
const ACK_TIMEOUT: Duration = Duration::from_millis(100);

/// Consecutive ACK/ping misses after which the device is considered dead and
/// the backend is marked disconnected so the driver's reconnect path engages.
const MAX_CONSECUTIVE_ACK_MISSES: u32 = 4;

/// Reachability check timeout used at `connect()`.
const CONNECT_PING_TIMEOUT: Duration = Duration::from_millis(300);

/// Number of extra ping retries at `connect()` before giving up.
const CONNECT_PING_RETRIES: u32 = 2;

/// How long the worker plays dark points when output ends, before it closes the
/// session.
///
/// A receiver cannot be relied on to go dark when points run out, so the last
/// points it draws must be dark. The length covers [`DARK_CONFIRMED`] and lost
/// packets, and gives the lit points that the receiver still buffers time to
/// play before the close.
const DARK_TAIL: Duration = Duration::from_millis(60);

/// How much of the dark tail the receiver must acknowledge. OpenIDN cuts the
/// stream into slices of up to 15 ms and drops the last one if it is not full, so
/// it takes 30 ms to be sure of a whole dark slice.
const DARK_CONFIRMED: Duration = Duration::from_millis(30);

/// The dark tail goes on until [`DARK_CONFIRMED`] is reached, but once the
/// backend disconnects no longer than this.
const DARK_TAIL_MAX: Duration = Duration::from_millis(150);

/// After a stop the connection stays open, so the dark tail can go on longer.
/// A receiver that confirmed none of it by then is treated as dead.
const DARK_GIVE_UP: Duration = Duration::from_secs(2);

/// Length of one datagram of the dark tail.
const DARK_CHUNK: Duration = Duration::from_millis(5);

/// Lowest rate of the dark tail, so that the 20 samples a chunk needs at least
/// fit in [`DARK_CHUNK`]. The dark point stands still, so its rate is free.
const DARK_MIN_PPS: u32 = 5_000;

struct WorkerRuntime {
    tx: mpsc::SyncSender<WorkerCommand>,
    connected: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// A chunk of converted points in the backend's selected wire format.
enum ChunkPoints {
    Xyrgbi(Vec<PointXyrgbi>),
    HighRes(Vec<PointXyrgbHighRes>),
    Extended(Vec<PointExtended>),
}

impl ChunkPoints {
    fn len(&self) -> usize {
        match self {
            ChunkPoints::Xyrgbi(v) => v.len(),
            ChunkPoints::HighRes(v) => v.len(),
            ChunkPoints::Extended(v) => v.len(),
        }
    }

    fn last_position(&self) -> Option<(i16, i16)> {
        match self {
            ChunkPoints::Xyrgbi(v) => v.last().map(|p| (p.x, p.y)),
            ChunkPoints::HighRes(v) => v.last().map(|p| (p.x, p.y)),
            ChunkPoints::Extended(v) => v.last().map(|p| (p.x, p.y)),
        }
    }

    /// `len` dark points standing still at `(x, y)`.
    fn dark((x, y): (i16, i16), len: usize, format: PointFormat) -> Self {
        match format {
            PointFormat::Xyrgbi => ChunkPoints::Xyrgbi(vec![
                PointXyrgbi {
                    x,
                    y,
                    ..Default::default()
                };
                len
            ]),
            PointFormat::XyrgbHighRes => ChunkPoints::HighRes(vec![
                PointXyrgbHighRes {
                    x,
                    y,
                    ..Default::default()
                };
                len
            ]),
            PointFormat::Extended => ChunkPoints::Extended(vec![
                PointExtended {
                    x,
                    y,
                    ..Default::default()
                };
                len
            ]),
        }
    }
}

struct QueuedChunk {
    pps: u32,
    points: ChunkPoints,
}

/// Bounded free-list of conversion buffers shared between the scheduler
/// thread (producer) and the worker thread (consumer). The producer takes a
/// buffer, fills it, and hands it to the worker inside a [`QueuedChunk`]; the
/// worker returns the drained buffer after sending so the next chunk reuses
/// its capacity instead of growing a fresh allocation on the hot path.
struct ChunkBufferPool {
    xyrgbi: ArrayQueue<Vec<PointXyrgbi>>,
    high_res: ArrayQueue<Vec<PointXyrgbHighRes>>,
    extended: ArrayQueue<Vec<PointExtended>>,
}

impl ChunkBufferPool {
    /// Sized to cover the full worker queue plus in-flight chunks, so in the
    /// steady state buffers are always recycled rather than dropped.
    const CAPACITY: usize = 16;

    fn new() -> Self {
        Self {
            xyrgbi: ArrayQueue::new(Self::CAPACITY),
            high_res: ArrayQueue::new(Self::CAPACITY),
            extended: ArrayQueue::new(Self::CAPACITY),
        }
    }

    fn take_xyrgbi(&self) -> Vec<PointXyrgbi> {
        self.xyrgbi.pop().unwrap_or_default()
    }

    fn take_high_res(&self) -> Vec<PointXyrgbHighRes> {
        self.high_res.pop().unwrap_or_default()
    }

    fn take_extended(&self) -> Vec<PointExtended> {
        self.extended.pop().unwrap_or_default()
    }

    /// Return a sent chunk's backing buffer to the pool. Dropping it when the
    /// pool is full is fine: that allocation is simply recreated on a later
    /// take.
    fn recycle(&self, points: &mut ChunkPoints) {
        match points {
            ChunkPoints::Xyrgbi(v) => {
                v.clear();
                let _ = self.xyrgbi.push(std::mem::take(v));
            }
            ChunkPoints::HighRes(v) => {
                v.clear();
                let _ = self.high_res.push(std::mem::take(v));
            }
            ChunkPoints::Extended(v) => {
                v.clear();
                let _ = self.extended.push(std::mem::take(v));
            }
        }
    }
}

enum WorkerCommand {
    Chunk(QueuedChunk),
    Stop,
    Shutdown,
}

trait WorkerStream {
    fn scan_speed(&self) -> u32;
    fn set_scan_speed(&mut self, pps: u32);
    fn needs_keepalive(&self) -> bool;
    fn send_keepalive(&mut self) -> bool;
    fn write_frame(&mut self, points: &ChunkPoints) -> bool;
    /// Send the frame requesting an acknowledgment; returns whether the ACK
    /// was received within `timeout` (used for liveness detection).
    fn write_frame_with_ack(&mut self, points: &ChunkPoints, timeout: Duration) -> bool;
    /// Send the frame requesting an acknowledgment, without waiting for it.
    /// Returns the sequence number to pass to `next_ack`.
    fn write_frame_requesting_ack(&mut self, points: &ChunkPoints) -> Option<u16>;
    /// Wait for an acknowledgment of one of `seqs` and return which one it was.
    fn next_ack(&mut self, seqs: &[u16], timeout: Duration) -> Option<u16>;
    /// Send a ping and report whether a response arrived within `timeout`.
    fn ping(&mut self, timeout: Duration) -> bool;
    fn close(&mut self);
}

impl WorkerStream for stream::Stream {
    fn scan_speed(&self) -> u32 {
        stream::Stream::scan_speed(self)
    }

    fn set_scan_speed(&mut self, pps: u32) {
        stream::Stream::set_scan_speed(self, pps);
    }

    fn needs_keepalive(&self) -> bool {
        stream::Stream::needs_keepalive(self)
    }

    fn send_keepalive(&mut self) -> bool {
        stream::Stream::send_keepalive(self).is_ok()
    }

    fn write_frame(&mut self, points: &ChunkPoints) -> bool {
        match points {
            ChunkPoints::Xyrgbi(v) => stream::Stream::write_frame(self, v).is_ok(),
            ChunkPoints::HighRes(v) => stream::Stream::write_frame(self, v).is_ok(),
            ChunkPoints::Extended(v) => stream::Stream::write_frame(self, v).is_ok(),
        }
    }

    fn write_frame_with_ack(&mut self, points: &ChunkPoints, timeout: Duration) -> bool {
        match points {
            ChunkPoints::Xyrgbi(v) => {
                stream::Stream::write_frame_with_ack(self, v, timeout).is_ok()
            }
            ChunkPoints::HighRes(v) => {
                stream::Stream::write_frame_with_ack(self, v, timeout).is_ok()
            }
            ChunkPoints::Extended(v) => {
                stream::Stream::write_frame_with_ack(self, v, timeout).is_ok()
            }
        }
    }

    fn write_frame_requesting_ack(&mut self, points: &ChunkPoints) -> Option<u16> {
        match points {
            ChunkPoints::Xyrgbi(v) => stream::Stream::write_frame_requesting_ack(self, v).ok(),
            ChunkPoints::HighRes(v) => stream::Stream::write_frame_requesting_ack(self, v).ok(),
            ChunkPoints::Extended(v) => stream::Stream::write_frame_requesting_ack(self, v).ok(),
        }
    }

    fn next_ack(&mut self, seqs: &[u16], timeout: Duration) -> Option<u16> {
        stream::Stream::recv_acknowledge_of(self, seqs, timeout).ok()
    }

    fn ping(&mut self, timeout: Duration) -> bool {
        stream::Stream::ping(self, timeout).is_ok()
    }

    fn close(&mut self) {
        let _ = stream::Stream::close(self);
    }
}

/// IDN DAC backend (ILDA Digital Network).
pub struct IdnBackend {
    server: ServerInfo,
    service: ServiceInfo,
    runtime: Option<WorkerRuntime>,
    caps: DacCapabilities,
    /// Free-list of conversion buffers recycled with the worker thread; see
    /// [`ChunkBufferPool`]. Keeps the per-chunk write path allocation-free in
    /// the steady state for every point format.
    pool: Arc<ChunkBufferPool>,
    /// Software-only buffer estimator. Driven by `record_send` from inside
    /// `try_write_points`; not yet consulted by the adapter (Phase 1).
    estimator: SoftwareDecayEstimator,
    /// Wire point format. Defaults to [`PointFormat::Xyrgbi`] (8-bit colour);
    /// callers can opt into a 16-bit format via [`IdnBackend::set_point_format`]
    /// before connecting.
    point_format: PointFormat,
}

impl IdnBackend {
    pub fn new(server: ServerInfo, service: ServiceInfo) -> Self {
        Self {
            server,
            service,
            runtime: None,
            caps: super::default_capabilities(),
            pool: Arc::new(ChunkBufferPool::new()),
            estimator: SoftwareDecayEstimator::new(),
            point_format: PointFormat::Xyrgbi,
        }
    }

    /// Select the wire point format for streaming.
    ///
    /// Defaults to [`PointFormat::Xyrgbi`] (8-bit RGBI). Selecting
    /// [`PointFormat::XyrgbHighRes`] or [`PointFormat::Extended`] streams the
    /// crate's full 16-bit colour depth end-to-end, at the cost of larger
    /// samples (10 or 20 bytes vs 8) and therefore more packets per frame.
    ///
    /// Only receivers that advertise support for the chosen descriptors will
    /// render hi-res formats correctly, so the default is left at the
    /// universally understood XYRGBI format. Must be called **before**
    /// [`connect`](crate::backend::DacBackend::connect); changing it on a live
    /// connection has no effect until the next connect.
    pub fn set_point_format(&mut self, format: PointFormat) {
        self.point_format = format;
        self.caps.max_points_per_chunk = max_points_per_chunk_for(format);
    }

    /// The currently selected wire point format.
    pub fn point_format(&self) -> PointFormat {
        self.point_format
    }

    /// Convert `points` into the selected wire format, reusing a pooled buffer
    /// when one is available, and defensively clamp `pps` to the device's
    /// supported rate range. [`SessionControl::set_pps`](crate::SessionControl::set_pps)
    /// validates runtime changes; this backend boundary remains a final guard
    /// for direct/internal callers (mirroring the other backends' clamping).
    fn build_chunk(&self, pps: u32, points: &[LaserPoint]) -> QueuedChunk {
        // Mirror `clamp_point_rate` in the lasercube-network backend: floor at
        // the device minimum (at least 1) as well as capping at the maximum.
        let pps = pps.clamp(self.caps.pps_min.max(1), self.caps.pps_max);
        let chunk_points = match self.point_format {
            PointFormat::Xyrgbi => {
                let mut buf = self.pool.take_xyrgbi();
                buf.clear();
                buf.extend(points.iter().map(PointXyrgbi::from));
                ChunkPoints::Xyrgbi(buf)
            }
            PointFormat::XyrgbHighRes => {
                let mut buf = self.pool.take_high_res();
                buf.clear();
                buf.extend(points.iter().map(PointXyrgbHighRes::from));
                ChunkPoints::HighRes(buf)
            }
            PointFormat::Extended => {
                let mut buf = self.pool.take_extended();
                buf.clear();
                buf.extend(points.iter().map(PointExtended::from));
                ChunkPoints::Extended(buf)
            }
        };
        QueuedChunk {
            pps,
            points: chunk_points,
        }
    }
}

/// Points that fit in one MTU-sized datagram (without a config header) for a
/// given format, used to keep the scheduler's chunk sizing aligned with the
/// sample size.
fn max_points_per_chunk_for(format: PointFormat) -> usize {
    use crate::protocols::idn::protocol::{
        ChannelMessageHeader, PacketHeader, SampleChunkHeader, SizeBytes, MAX_UDP_PAYLOAD,
    };
    let header =
        PacketHeader::SIZE_BYTES + ChannelMessageHeader::SIZE_BYTES + SampleChunkHeader::SIZE_BYTES;
    (MAX_UDP_PAYLOAD - header) / format.size_bytes()
}

impl DacBackend for IdnBackend {
    fn dac_type(&self) -> DacType {
        DacType::Idn
    }

    fn caps(&self) -> &DacCapabilities {
        &self.caps
    }

    fn connect(&mut self) -> Result<()> {
        if self.runtime.is_some() {
            return Ok(());
        }

        let mut stream =
            stream::connect(&self.server, self.service.service_id).map_err(Error::backend)?;
        stream.set_frame_mode(stream::FrameMode::Wave);
        stream.set_point_format(self.point_format);

        // Validate reachability before committing: a plain UDP connect always
        // "succeeds", so without this a dead address would appear connected and
        // stream into the void. A ping (short timeout, a couple of retries)
        // confirms the server is actually answering.
        let mut reachable = false;
        for attempt in 0..=CONNECT_PING_RETRIES {
            match stream.ping(CONNECT_PING_TIMEOUT) {
                Ok(_) => {
                    reachable = true;
                    break;
                }
                Err(e) => log::debug!("idn connect: ping attempt {} failed: {}", attempt, e),
            }
        }
        if !reachable {
            return Err(Error::disconnected(
                "IDN server did not respond to ping at connect",
            ));
        }

        // Fresh session: reset the estimator so stale decay state from a prior
        // connection does not bias admission.
        self.estimator.reset(Instant::now());

        let (tx, rx) = mpsc::sync_channel(IDN_WORKER_QUEUE_CAPACITY);
        let connected = Arc::new(AtomicBool::new(true));
        let worker_connected = Arc::clone(&connected);
        let point_format = self.point_format;
        let pool = Arc::clone(&self.pool);
        let handle =
            thread::spawn(move || worker_loop(stream, rx, worker_connected, point_format, pool));

        self.runtime = Some(WorkerRuntime {
            tx,
            connected,
            handle: Some(handle),
        });
        Ok(())
    }

    /// Blocks while the worker plays the dark tail: 60 ms normally, 150 ms if
    /// the receiver does not answer, plus 100 ms if a liveness check is running.
    /// To end several outputs at once, `stop` them all first; their dark tails
    /// then play at the same time.
    fn disconnect(&mut self) -> Result<()> {
        if let Some(mut runtime) = self.runtime.take() {
            let _ = runtime.tx.send(WorkerCommand::Shutdown);
            if let Some(handle) = runtime.handle.take() {
                let _ = handle.join();
            }
        }
        self.estimator.reset(Instant::now());
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.runtime
            .as_ref()
            .map(|runtime| runtime.connected.load(Ordering::Acquire))
            .unwrap_or(false)
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(runtime) = &self.runtime {
            let _ = runtime.tx.send(WorkerCommand::Stop);
        }
        self.estimator.reset(Instant::now());
        Ok(())
    }

    fn set_shutter(&mut self, _open: bool) -> Result<()> {
        Ok(())
    }
}

impl Drop for IdnBackend {
    /// Waits for the worker, so a program that exits right away does not cut the
    /// dark tail short.
    fn drop(&mut self) {
        let _ = self.disconnect();
    }
}

impl FifoBackend for IdnBackend {
    fn try_write_points(&mut self, pps: u32, points: &[LaserPoint]) -> Result<WriteOutcome> {
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| Error::disconnected("Not connected"))?;

        if !runtime.connected.load(Ordering::Acquire) {
            return Err(Error::disconnected("IDN sender thread disconnected"));
        }

        let n = points.len();
        let chunk = self.build_chunk(pps, points);

        match runtime.tx.try_send(WorkerCommand::Chunk(chunk)) {
            Ok(()) => {
                self.estimator.record_send(Instant::now(), n as u64, pps);
                Ok(WriteOutcome::Written)
            }
            Err(mpsc::TrySendError::Full(_)) => {
                log::debug!("idn worker queue full, back-pressuring scheduler");
                Ok(WriteOutcome::WouldBlock)
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                Err(Error::disconnected("IDN sender thread disconnected"))
            }
        }
    }

    fn estimator(&self) -> &dyn BufferEstimator {
        &self.estimator
    }
}

/// Commands taken from the scheduler that the worker still has to carry out.
#[derive(Default)]
struct Pending {
    chunks: VecDeque<QueuedChunk>,
    go_dark: bool,
    shutdown: bool,
}

impl Pending {
    fn apply(&mut self, cmd: WorkerCommand) {
        match cmd {
            WorkerCommand::Chunk(chunk) => {
                self.chunks.push_back(chunk);
                self.go_dark = false;
            }
            WorkerCommand::Stop => {
                self.chunks.clear();
                self.go_dark = true;
            }
            WorkerCommand::Shutdown => self.shutdown = true,
        }
    }

    fn take_from(&mut self, rx: &mpsc::Receiver<WorkerCommand>) {
        while !self.shutdown {
            match rx.try_recv() {
                Ok(cmd) => self.apply(cmd),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => self.shutdown = true,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DarkTail {
    /// The receiver acknowledged enough of it.
    Confirmed,
    /// The time limit passed first.
    Unconfirmed,
    /// New output arrived.
    Interrupted,
}

/// Play dark points at `position` in real time, until the receiver acknowledged
/// enough of them, new output arrives or the time limit passes.
///
/// It takes commands meanwhile: a shutdown does not cut the tail short, but
/// lowers its limit from [`DARK_GIVE_UP`] to [`DARK_TAIL_MAX`].
///
/// Every datagram carries new points, so a lost one is made up for by the next
/// instead of being sent again: receivers reject a repeated timestamp.
fn play_dark_tail<S: WorkerStream>(
    stream: &mut S,
    position: (i16, i16),
    format: PointFormat,
    pending: &mut Pending,
    rx: &mpsc::Receiver<WorkerCommand>,
) -> DarkTail {
    let pps = stream.scan_speed().max(DARK_MIN_PPS);
    stream.set_scan_speed(pps);
    // A datagram that also carries the channel configuration holds less.
    const CONFIG_POINTS: usize = 10;
    let len = ((pps as f64 * DARK_CHUNK.as_secs_f64()) as usize)
        .min(max_points_per_chunk_for(format) - CONFIG_POINTS);
    let chunk = ChunkPoints::dark(position, len, format);
    let chunk_time = Duration::from_secs_f64(len as f64 / pps as f64);

    let start = Instant::now();
    let mut played = Duration::ZERO;
    let mut unacknowledged = Vec::new();
    let mut acknowledged = Duration::ZERO;
    loop {
        pending.take_from(rx);
        let limit = if pending.shutdown {
            DARK_TAIL_MAX
        } else if pending.chunks.is_empty() {
            DARK_GIVE_UP
        } else {
            return DarkTail::Interrupted;
        };
        if played >= DARK_TAIL && acknowledged >= DARK_CONFIRMED {
            return DarkTail::Confirmed;
        }
        if played >= limit {
            return DarkTail::Unconfirmed;
        }
        // A failed send is not final: on UDP it often reports that an earlier
        // datagram was refused.
        unacknowledged.extend(stream.write_frame_requesting_ack(&chunk));
        played += chunk_time;

        let next = start + played;
        while acknowledged < DARK_CONFIRMED {
            let timeout = next.saturating_duration_since(Instant::now());
            let Some(seq) = stream.next_ack(&unacknowledged, timeout) else {
                break;
            };
            unacknowledged.retain(|s| *s != seq);
            acknowledged += chunk_time;
        }
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
}

fn worker_loop<S: WorkerStream>(
    mut stream: S,
    rx: mpsc::Receiver<WorkerCommand>,
    connected: Arc<AtomicBool>,
    point_format: PointFormat,
    pool: Arc<ChunkBufferPool>,
) {
    let mut pending = Pending::default();
    // Where the last chunk left the mirrors, until a dark tail followed it.
    let mut maybe_lit: Option<(i16, i16)> = None;

    // Liveness tracking. Data sends are periodically upgraded to ACK requests
    // (and idle intervals send a ping); after `MAX_CONSECUTIVE_ACK_MISSES`
    // consecutive misses the device is treated as dead so the worker exits and
    // the backend is marked disconnected (triggering the driver's reconnect).
    let mut last_ack_check: Option<Instant> = None;
    let mut misses: u32 = 0;

    loop {
        pending.take_from(&rx);
        if pending.shutdown {
            break;
        }

        if std::mem::take(&mut pending.go_dark) {
            if let Some(position) = maybe_lit {
                match play_dark_tail(&mut stream, position, point_format, &mut pending, &rx) {
                    DarkTail::Confirmed => maybe_lit = None,
                    DarkTail::Interrupted => {}
                    DarkTail::Unconfirmed => {
                        maybe_lit = None;
                        log::warn!("idn worker: no answer to the dark points; closing");
                        break;
                    }
                }
                continue;
            }
        }

        if let Some(mut chunk) = pending.chunks.pop_front() {
            let remaining = pending.chunks.len();
            log::trace!(
                "idn worker: sending {} pts, {} queued behind",
                chunk.points.len(),
                remaining,
            );
            maybe_lit = chunk.points.last_position().or(maybe_lit);
            stream.set_scan_speed(chunk.pps);

            let now = Instant::now();
            if liveness_check_due(last_ack_check, misses, now) {
                last_ack_check = Some(now);
                if stream.write_frame_with_ack(&chunk.points, ACK_TIMEOUT) {
                    misses = 0;
                } else {
                    misses += 1;
                    log::debug!(
                        "idn worker: liveness ACK miss {}/{}",
                        misses,
                        MAX_CONSECUTIVE_ACK_MISSES
                    );
                    if misses >= MAX_CONSECUTIVE_ACK_MISSES {
                        log::warn!(
                            "idn worker: {} consecutive ACK misses; marking disconnected",
                            misses
                        );
                        break;
                    }
                }
            } else if !stream.write_frame(&chunk.points) {
                break;
            }
            // Return the drained conversion buffer so the producer can reuse
            // its capacity on the next chunk.
            pool.recycle(&mut chunk.points);
            continue;
        }

        match rx.recv_timeout(stream::KEEPALIVE_INTERVAL) {
            Ok(cmd) => pending.apply(cmd),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if stream.needs_keepalive() && !stream.send_keepalive() {
                    break;
                }
                // Detect a device that dies while idle: ping periodically.
                let now = Instant::now();
                if liveness_check_due(last_ack_check, misses, now) {
                    last_ack_check = Some(now);
                    if stream.ping(ACK_TIMEOUT) {
                        misses = 0;
                    } else {
                        misses += 1;
                        if misses >= MAX_CONSECUTIVE_ACK_MISSES {
                            log::warn!(
                                "idn worker: {} consecutive ping misses while idle; \
                                 marking disconnected",
                                misses
                            );
                            break;
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    connected.store(false, Ordering::Release);
    if let Some(position) = maybe_lit {
        pending.shutdown = true;
        play_dark_tail(&mut stream, position, point_format, &mut pending, &rx);
    }
    stream.close();
}

/// Whether a liveness (ACK/ping) check is due: once we start missing we probe
/// on every opportunity so a dead device is detected quickly; otherwise we
/// probe at most once per `ACK_CHECK_INTERVAL`.
fn liveness_check_due(last_ack_check: Option<Instant>, misses: u32, now: Instant) -> bool {
    misses > 0
        || match last_ack_check {
            None => true,
            Some(t) => now.duration_since(t) >= ACK_CHECK_INTERVAL,
        }
}

#[cfg(test)]
mod tests {
    use super::{
        worker_loop, ChunkBufferPool, ChunkPoints, Pending, QueuedChunk, WorkerCommand,
        WorkerStream, DARK_CHUNK, DARK_GIVE_UP, DARK_TAIL, DARK_TAIL_MAX,
        MAX_CONSECUTIVE_ACK_MISSES,
    };
    use crate::point::LaserPoint;
    use crate::protocols::idn::dac::stream::PointFormat;
    use crate::protocols::idn::dac::{ServerInfo, ServiceInfo, ServiceType};
    use crate::protocols::idn::protocol::PointXyrgbi;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread;
    use std::time::{Duration, Instant};

    struct FakeStream {
        scan_speed: u32,
        writes: Arc<AtomicUsize>,
        /// Whether ACK/ping probes succeed (false simulates a dead device).
        ack_ok: Arc<AtomicBool>,
    }

    impl FakeStream {
        fn new(writes: Arc<AtomicUsize>) -> Self {
            Self {
                scan_speed: 30_000,
                writes,
                ack_ok: Arc::new(AtomicBool::new(true)),
            }
        }

        fn with_ack(writes: Arc<AtomicUsize>, ack_ok: Arc<AtomicBool>) -> Self {
            Self {
                scan_speed: 30_000,
                writes,
                ack_ok,
            }
        }
    }

    impl WorkerStream for FakeStream {
        fn scan_speed(&self) -> u32 {
            self.scan_speed
        }

        fn set_scan_speed(&mut self, pps: u32) {
            self.scan_speed = pps;
        }

        fn needs_keepalive(&self) -> bool {
            false
        }

        fn send_keepalive(&mut self) -> bool {
            true
        }

        fn write_frame(&mut self, _points: &ChunkPoints) -> bool {
            self.writes.fetch_add(1, Ordering::Acquire);
            true
        }

        fn write_frame_with_ack(&mut self, _points: &ChunkPoints, _timeout: Duration) -> bool {
            self.writes.fetch_add(1, Ordering::Acquire);
            self.ack_ok.load(Ordering::Acquire)
        }

        fn write_frame_requesting_ack(&mut self, _points: &ChunkPoints) -> Option<u16> {
            Some(self.writes.fetch_add(1, Ordering::Acquire) as u16)
        }

        fn next_ack(&mut self, seqs: &[u16], _timeout: Duration) -> Option<u16> {
            let first = seqs.first().copied();
            first.filter(|_| self.ack_ok.load(Ordering::Acquire))
        }

        fn ping(&mut self, _timeout: Duration) -> bool {
            self.ack_ok.load(Ordering::Acquire)
        }

        fn close(&mut self) {}
    }

    fn test_chunk(pps: u32, point_count: usize) -> QueuedChunk {
        QueuedChunk {
            pps,
            points: ChunkPoints::Xyrgbi(vec![PointXyrgbi::new(0, 0, 0, 0, 0, 0); point_count]),
        }
    }

    fn wait_for_writes(writes: &AtomicUsize, target: usize, timeout: Duration) -> usize {
        let start = Instant::now();
        loop {
            let count = writes.load(Ordering::Acquire);
            if count >= target || start.elapsed() >= timeout {
                return count;
            }
            thread::yield_now();
        }
    }

    #[test]
    fn stop_discards_queued_chunks() {
        let mut pending = Pending::default();
        pending.apply(WorkerCommand::Chunk(test_chunk(30_000, 179)));
        pending.apply(WorkerCommand::Chunk(test_chunk(30_000, 179)));
        pending.apply(WorkerCommand::Stop);
        assert!(pending.chunks.is_empty());
        assert!(pending.go_dark);

        pending.apply(WorkerCommand::Chunk(test_chunk(30_000, 179)));
        assert_eq!(pending.chunks.len(), 1);
        assert!(!pending.go_dark, "new output replaces the dark tail");
    }

    #[derive(Clone, Debug, PartialEq)]
    enum Sent {
        Lit,
        Dark(Duration),
        Closed,
    }

    /// Logs what the worker sends. Every packet is acknowledged, or none is.
    struct LogStream {
        scan_speed: u32,
        log: Arc<std::sync::Mutex<Vec<Sent>>>,
        ack_ok: bool,
        send_ok: bool,
    }

    impl LogStream {
        fn log(&self, points: &ChunkPoints) -> bool {
            let dark = match points {
                ChunkPoints::Xyrgbi(v) => v.iter().all(|p| (p.r, p.g, p.b, p.i) == (0, 0, 0, 0)),
                ChunkPoints::HighRes(v) => v.iter().all(|p| (p.r, p.g, p.b) == (0, 0, 0)),
                ChunkPoints::Extended(v) => v.iter().all(|p| {
                    (p.r, p.g, p.b, p.i, p.u1, p.u2, p.u3, p.u4) == (0, 0, 0, 0, 0, 0, 0, 0)
                }),
            };
            let time = Duration::from_secs_f64(points.len() as f64 / self.scan_speed as f64);
            self.log
                .lock()
                .unwrap()
                .push(if dark { Sent::Dark(time) } else { Sent::Lit });
            self.send_ok || !dark
        }
    }

    impl WorkerStream for LogStream {
        fn scan_speed(&self) -> u32 {
            self.scan_speed
        }
        fn set_scan_speed(&mut self, pps: u32) {
            self.scan_speed = pps;
        }
        fn needs_keepalive(&self) -> bool {
            true
        }
        fn send_keepalive(&mut self) -> bool {
            true
        }
        fn write_frame(&mut self, points: &ChunkPoints) -> bool {
            self.log(points)
        }
        fn write_frame_with_ack(&mut self, points: &ChunkPoints, _timeout: Duration) -> bool {
            self.log(points) && self.ack_ok
        }
        fn write_frame_requesting_ack(&mut self, points: &ChunkPoints) -> Option<u16> {
            let seq = self.log.lock().unwrap().len() as u16;
            self.log(points).then_some(seq)
        }
        fn next_ack(&mut self, seqs: &[u16], _timeout: Duration) -> Option<u16> {
            seqs.first().copied().filter(|_| self.ack_ok)
        }
        fn ping(&mut self, _timeout: Duration) -> bool {
            self.ack_ok
        }
        fn close(&mut self) {
            self.log.lock().unwrap().push(Sent::Closed);
        }
    }

    /// Run the worker over commands that are all waiting when it starts.
    fn run_worker(
        commands: Vec<WorkerCommand>,
        format: PointFormat,
        ack_ok: bool,
        send_ok: bool,
    ) -> Vec<Sent> {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::sync_channel(commands.len());
        for command in commands {
            tx.send(command).unwrap();
        }
        drop(tx);
        worker_loop(
            LogStream {
                scan_speed: 30_000,
                log: Arc::clone(&log),
                ack_ok,
                send_ok,
            },
            rx,
            Arc::new(AtomicBool::new(true)),
            format,
            Arc::new(ChunkBufferPool::new()),
        );
        let sent = log.lock().unwrap().clone();
        sent
    }

    fn lit_chunk(pps: u32, format: PointFormat) -> WorkerCommand {
        let mut backend = test_backend();
        backend.set_point_format(format);
        let points = [LaserPoint::new(0.5, 0.5, 65535, 65535, 65535, 65535); 40];
        WorkerCommand::Chunk(backend.build_chunk(pps, &points))
    }

    /// Run the worker on one lit chunk, then let `end` finish the output once
    /// that chunk is sent.
    fn run_lit_then(
        pps: u32,
        format: PointFormat,
        ack_ok: bool,
        send_ok: bool,
        end: impl FnOnce(mpsc::SyncSender<WorkerCommand>, &std::sync::Mutex<Vec<Sent>>),
    ) -> Vec<Sent> {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream = LogStream {
            scan_speed: 30_000,
            log: Arc::clone(&log),
            ack_ok,
            send_ok,
        };
        let (tx, rx) = mpsc::sync_channel(8);
        let worker = thread::spawn(move || {
            worker_loop(
                stream,
                rx,
                Arc::new(AtomicBool::new(true)),
                format,
                Arc::new(ChunkBufferPool::new()),
            )
        });
        tx.send(lit_chunk(pps, format)).unwrap();
        while log.lock().unwrap().is_empty() {
            thread::yield_now();
        }
        end(tx, &log);
        worker.join().unwrap();
        let sent = log.lock().unwrap().clone();
        sent
    }

    fn dark_time(sent: &[Sent]) -> Duration {
        let [Sent::Lit, dark @ .., Sent::Closed] = sent else {
            panic!("expected lit, dark, close: {sent:?}");
        };
        dark.iter()
            .map(|s| match s {
                Sent::Dark(time) => *time,
                other => panic!("{other:?} in the dark tail"),
            })
            .sum()
    }

    /// The dark tail has the same length at every rate and in every format,
    /// also at rates where 20 points would last for seconds.
    #[test]
    fn dark_tail_length_does_not_depend_on_rate_or_format() {
        for format in [
            PointFormat::Xyrgbi,
            PointFormat::XyrgbHighRes,
            PointFormat::Extended,
        ] {
            for pps in [1, 1_000, 30_000, 100_000] {
                let sent = run_lit_then(pps, format, true, true, |tx, _| drop(tx));
                let dark = dark_time(&sent);
                assert!(
                    dark >= DARK_TAIL && dark <= DARK_TAIL + DARK_CHUNK,
                    "{format:?} at {pps} pps: {dark:?}"
                );
            }
        }
    }

    #[test]
    fn dark_tail_without_acknowledgment_is_longer_but_bounded() {
        for send_ok in [true, false] {
            let sent = run_lit_then(30_000, PointFormat::Xyrgbi, false, send_ok, |tx, _| {
                drop(tx)
            });
            let dark = dark_time(&sent);
            assert!(
                dark >= DARK_TAIL_MAX && dark <= DARK_TAIL_MAX + DARK_CHUNK,
                "send_ok={send_ok}: {dark:?}"
            );
        }
    }

    /// Outputs that are stopped together and then disconnected one by one must
    /// not each wait for a dead receiver again.
    #[test]
    fn disconnect_after_an_unanswered_stop_does_not_start_over() {
        let mut before = 0;
        let sent = run_lit_then(30_000, PointFormat::Xyrgbi, false, true, |tx, log| {
            tx.send(WorkerCommand::Stop).unwrap();
            let played = |log: &std::sync::Mutex<Vec<Sent>>| {
                DARK_CHUNK * (log.lock().unwrap().len() as u32 - 1)
            };
            while played(log) < DARK_TAIL_MAX {
                thread::sleep(DARK_CHUNK);
            }
            before = log.lock().unwrap().len();
            tx.send(WorkerCommand::Shutdown).unwrap();
        });
        let after = DARK_CHUNK * (sent.len() - before) as u32;
        assert!(after < DARK_TAIL_MAX / 2, "played {after:?} more");
    }

    #[test]
    fn stop_gives_up_on_a_receiver_that_never_answers() {
        let mut keep = None;
        let sent = run_lit_then(30_000, PointFormat::Xyrgbi, false, true, |tx, _| {
            tx.send(WorkerCommand::Stop).unwrap();
            keep = Some(tx);
        });
        let dark = dark_time(&sent);
        assert!(
            dark >= DARK_GIVE_UP && dark <= DARK_GIVE_UP + DARK_CHUNK,
            "{dark:?}"
        );
    }

    #[test]
    fn closing_without_output_sends_no_points() {
        let format = PointFormat::Xyrgbi;
        assert_eq!(
            run_worker(vec![WorkerCommand::Shutdown], format, true, true),
            [Sent::Closed]
        );
        let commands = vec![WorkerCommand::Stop, WorkerCommand::Shutdown];
        assert_eq!(run_worker(commands, format, true, true), [Sent::Closed]);
    }

    #[test]
    fn chunks_still_queued_at_shutdown_are_not_sent() {
        let format = PointFormat::Xyrgbi;
        let commands = vec![lit_chunk(30_000, format), WorkerCommand::Shutdown];
        assert_eq!(run_worker(commands, format, true, true), [Sent::Closed]);
    }

    #[test]
    fn worker_loop_bursts_backlog_without_realtime_delay() {
        let writes = Arc::new(AtomicUsize::new(0));
        let fake_stream = FakeStream::new(Arc::clone(&writes));
        let (tx, rx) = mpsc::sync_channel(4);
        let connected = Arc::new(AtomicBool::new(true));
        let worker_connected = Arc::clone(&connected);

        let handle = thread::spawn(move || {
            worker_loop(
                fake_stream,
                rx,
                worker_connected,
                PointFormat::Xyrgbi,
                Arc::new(ChunkBufferPool::new()),
            )
        });

        tx.send(WorkerCommand::Chunk(test_chunk(1_000, 179)))
            .unwrap();
        tx.send(WorkerCommand::Chunk(test_chunk(1_000, 179)))
            .unwrap();

        let count = wait_for_writes(&writes, 2, Duration::from_millis(20));

        tx.send(WorkerCommand::Shutdown).unwrap();
        handle.join().unwrap();

        assert_eq!(
            count, 2,
            "worker should drain backlog immediately to build timestamp lead"
        );
        assert!(!connected.load(Ordering::Acquire));
    }

    #[test]
    fn worker_disconnects_after_consecutive_ack_misses() {
        let writes = Arc::new(AtomicUsize::new(0));
        // A dead device: ACK/ping probes never succeed.
        let ack_ok = Arc::new(AtomicBool::new(false));
        let fake_stream = FakeStream::with_ack(Arc::clone(&writes), Arc::clone(&ack_ok));
        let (tx, rx) = mpsc::sync_channel(8);
        let connected = Arc::new(AtomicBool::new(true));
        let worker_connected = Arc::clone(&connected);

        let handle = thread::spawn(move || {
            worker_loop(
                fake_stream,
                rx,
                worker_connected,
                PointFormat::Xyrgbi,
                Arc::new(ChunkBufferPool::new()),
            )
        });

        // Feed more chunks than the miss threshold; the first send is always an
        // ACK request (last_ack_check == None), and once misses start every
        // subsequent send is probed, so the worker gives up quickly.
        for _ in 0..10 {
            let _ = tx.send(WorkerCommand::Chunk(test_chunk(30_000, 20)));
        }

        handle.join().unwrap();

        assert!(
            !connected.load(Ordering::Acquire),
            "worker should mark disconnected after consecutive ACK misses"
        );
        assert!(
            writes.load(Ordering::Acquire) >= MAX_CONSECUTIVE_ACK_MISSES as usize,
            "worker should have attempted the frames before giving up"
        );
    }

    fn test_backend() -> super::IdnBackend {
        let server = ServerInfo::new([0u8; 16], "test".to_string(), (1, 0), 0);
        let service = ServiceInfo {
            service_id: 0,
            service_type: ServiceType::LaserProjector,
            name: "test".to_string(),
            flags: 0,
            relay_number: 0,
        };
        super::IdnBackend::new(server, service)
    }

    /// Chunk construction remains a defensive final checkpoint: an
    /// out-of-range rate supplied directly to the backend must never reach the
    /// worker (and from there the device).
    #[test]
    fn build_chunk_clamps_pps_to_device_maximum() {
        let backend = test_backend();
        let pps_max = super::super::default_capabilities().pps_max;
        assert_eq!(pps_max, 100_000);

        for requested in [u32::MAX, pps_max + 1, 1_000_000] {
            let chunk = backend.build_chunk(requested, &[LaserPoint::blanked(0.0, 0.0)]);
            assert_eq!(
                chunk.pps, pps_max,
                "requested {requested} must clamp to pps_max"
            );
        }

        let in_range = backend.build_chunk(30_000, &[LaserPoint::blanked(0.0, 0.0)]);
        assert_eq!(in_range.pps, 30_000);
    }

    /// The lower end of the range is clamped too: a zero (or sub-minimum) rate
    /// supplied directly to the backend must never reach the worker as an
    /// invalid device rate (mirroring the lasercube-network clamp).
    #[test]
    fn build_chunk_clamps_below_device_minimum() {
        let backend = test_backend();
        let caps = super::super::default_capabilities();
        assert_eq!(caps.pps_min, 1);

        for requested in [0, u32::MAX] {
            let chunk = backend.build_chunk(requested, &[LaserPoint::blanked(0.0, 0.0)]);
            // Zero clamps up to pps_min; u32::MAX still clamps down to pps_max.
            let expected = requested.clamp(caps.pps_min.max(1), caps.pps_max);
            assert_eq!(
                chunk.pps,
                expected,
                "requested {requested} must clamp into [{}, {}]",
                caps.pps_min.max(1),
                caps.pps_max
            );
        }
    }

    #[test]
    fn chunk_buffer_pool_recycles_capacity() {
        let pool = ChunkBufferPool::new();

        let mut buf = pool.take_xyrgbi();
        assert_eq!(buf.capacity(), 0, "empty pool hands out fresh buffers");
        buf.extend((0..179).map(|_| PointXyrgbi::new(0, 0, 0, 0, 0, 0)));

        // Simulate the worker returning a sent chunk's buffer.
        let mut chunk_points = ChunkPoints::Xyrgbi(buf);
        pool.recycle(&mut chunk_points);
        assert_eq!(chunk_points.len(), 0);

        let recycled = pool.take_xyrgbi();
        assert_eq!(recycled.len(), 0);
        assert_eq!(recycled.capacity(), 179, "capacity must survive recycling");
    }
}
