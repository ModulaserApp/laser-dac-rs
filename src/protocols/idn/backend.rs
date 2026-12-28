//! IDN DAC streaming backend implementation.

use crate::backend::{DacBackend, FifoBackend, WriteOutcome};
use crate::buffer_estimate::{BufferEstimator, SoftwareDecayEstimator};
use crate::device::{DacCapabilities, DacType};
use crate::error::{Error, Result};
use crate::point::LaserPoint;
use crate::protocols::idn::dac::stream::PointFormat;
use crate::protocols::idn::dac::{stream, ServerInfo, ServiceInfo};
use crate::protocols::idn::error::{CommunicationError, ResponseError};
use crate::protocols::idn::protocol::{PointExtended, PointXyrgbHighRes, PointXyrgbi};
use crossbeam_queue::ArrayQueue;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const IDN_WORKER_QUEUE_CAPACITY: usize = 8;

/// How often the worker upgrades a data send to an ACK request (or, while
/// idle, sends a ping) to prove the device is still alive.
const ACK_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// How long to wait for an ACK/ping response before counting it as a miss.
const ACK_TIMEOUT: Duration = Duration::from_millis(100);

/// How often the wait for a liveness ACK looks whether output has ended.
const ACK_POLL: Duration = Duration::from_millis(5);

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

/// The least dark time between a stop and new output on the same connection. It
/// is as long as [`DARK_CONFIRMED`], for the same reason.
///
/// This does not slow down a disarm followed by an arm: a session stays connected
/// for those and sends its own dark points, without a stop.
const DARK_BEFORE_NEW_OUTPUT: Duration = Duration::from_millis(30);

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

/// What the backend asks of the worker, which looks at it before every datagram:
/// output must end without waiting for what is still queued.
#[derive(Default)]
struct Control {
    /// How often a stop was asked for. A chunk written before the latest stop
    /// must not be sent any more.
    stops: AtomicU64,
    shutdown: AtomicBool,
}

impl Control {
    fn stops(&self) -> u64 {
        self.stops.load(Ordering::SeqCst)
    }

    fn shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    fn may_send(&self, chunk: &QueuedChunk) -> bool {
        !self.shutting_down() && self.stops() == chunk.stops
    }
}

struct WorkerRuntime {
    tx: mpsc::SyncSender<WorkerCommand>,
    control: Arc<Control>,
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

    fn position(&self, index: usize) -> Option<(i16, i16)> {
        match self {
            ChunkPoints::Xyrgbi(v) => v.get(index).map(|p| (p.x, p.y)),
            ChunkPoints::HighRes(v) => v.get(index).map(|p| (p.x, p.y)),
            ChunkPoints::Extended(v) => v.get(index).map(|p| (p.x, p.y)),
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
    /// [`Control::stops`] when the chunk was written.
    stops: u64,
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
    /// Look at [`Control`].
    Wake,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NextAck {
    /// The packet with this sequence number was accepted.
    Accepted(u16),
    /// Nothing came within the time.
    Timeout,
    /// The receiver reported an error, or cannot be reached.
    Refused,
}

trait WorkerStream {
    fn scan_speed(&self) -> u32;
    fn set_scan_speed(&mut self, pps: u32);
    fn needs_keepalive(&self) -> bool;
    fn send_keepalive(&mut self) -> bool;
    /// Send the points, asking `proceed` before every datagram.
    fn write_while(
        &mut self,
        points: &ChunkPoints,
        request_ack: bool,
        proceed: &mut dyn FnMut() -> bool,
    ) -> stream::PartialWrite;
    /// How far the timestamp of the next chunk lies in the future.
    fn ahead_of_time(&self) -> Duration;
    /// Wait for an acknowledgment of one of `seqs`.
    fn next_ack(&mut self, seqs: &[u16], timeout: Duration) -> NextAck;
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

    fn write_while(
        &mut self,
        points: &ChunkPoints,
        request_ack: bool,
        proceed: &mut dyn FnMut() -> bool,
    ) -> stream::PartialWrite {
        match points {
            ChunkPoints::Xyrgbi(v) => self.write_wave_while(v, request_ack, proceed),
            ChunkPoints::HighRes(v) => self.write_wave_while(v, request_ack, proceed),
            ChunkPoints::Extended(v) => self.write_wave_while(v, request_ack, proceed),
        }
    }

    fn ahead_of_time(&self) -> Duration {
        stream::Stream::ahead_of_time(self)
    }

    fn next_ack(&mut self, seqs: &[u16], timeout: Duration) -> NextAck {
        match self.recv_acknowledge_of(seqs, timeout) {
            Ok(seq) => NextAck::Accepted(seq),
            Err(CommunicationError::Response(ResponseError::Timeout)) => NextAck::Timeout,
            Err(_) => NextAck::Refused,
        }
    }

    fn ping(&mut self, timeout: Duration) -> bool {
        stream::Stream::ping(self, timeout).is_ok()
    }

    fn close(&mut self) {
        let _ = stream::Stream::close(self);
    }
}

/// IDN DAC backend (ILDA Digital Network).
///
/// When output ends, the backend sends dark points before it closes the session,
/// because a projector may keep showing the last point it received. `stop` starts
/// this and returns at once. `disconnect` and dropping the backend **block** until
/// it is done: about 60 ms, and about 150 ms if the projector does not answer.
/// Several backends that are disconnected or dropped one after the other block one
/// after the other. To end them together, call `stop` on all of them first.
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
            stops: self.runtime.as_ref().map_or(0, |r| r.control.stops()),
        }
    }

    fn start_worker<S: WorkerStream + Send + 'static>(&mut self, stream: S) {
        let (tx, rx) = mpsc::sync_channel(IDN_WORKER_QUEUE_CAPACITY);
        let control = Arc::new(Control::default());
        let connected = Arc::new(AtomicBool::new(true));
        let inbox = Inbox {
            rx,
            control: Arc::clone(&control),
            pool: Arc::clone(&self.pool),
            next: None,
            abandoned: false,
        };
        let worker_connected = Arc::clone(&connected);
        let point_format = self.point_format;
        let handle =
            thread::spawn(move || worker_loop(stream, inbox, worker_connected, point_format));

        self.runtime = Some(WorkerRuntime {
            tx,
            control,
            connected,
            handle: Some(handle),
        });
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

        self.start_worker(stream);
        Ok(())
    }

    /// Blocks until the dark points are sent; see [`IdnBackend`].
    fn disconnect(&mut self) -> Result<()> {
        if let Some(mut runtime) = self.runtime.take() {
            runtime.control.shutdown.store(true, Ordering::SeqCst);
            // Closing the channel wakes the worker.
            drop(runtime.tx);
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
            runtime.control.stops.fetch_add(1, Ordering::SeqCst);
            // With a full queue the worker is not waiting, so it needs no waking.
            let _ = runtime.tx.try_send(WorkerCommand::Wake);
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

        // Nothing to draw. Queued after a stop it would look like new output.
        if points.is_empty() {
            return Ok(WriteOutcome::Written);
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

/// The worker's side of the queue. It drops chunks that must not be sent any more.
struct Inbox {
    rx: mpsc::Receiver<WorkerCommand>,
    control: Arc<Control>,
    pool: Arc<ChunkBufferPool>,
    /// The next chunk to send.
    next: Option<QueuedChunk>,
    /// The backend is gone.
    abandoned: bool,
}

impl Inbox {
    fn shutting_down(&self) -> bool {
        self.abandoned || self.control.shutting_down()
    }

    fn receive(&mut self, cmd: WorkerCommand) {
        if let WorkerCommand::Chunk(mut chunk) = cmd {
            if self.control.may_send(&chunk) {
                self.next = Some(chunk);
            } else {
                self.pool.recycle(&mut chunk.points);
            }
        }
    }

    /// Look for the next chunk without waiting.
    fn poll(&mut self) {
        if let Some(chunk) = self.next.take() {
            self.receive(WorkerCommand::Chunk(chunk));
        }
        while self.next.is_none() {
            match self.rx.try_recv() {
                Ok(cmd) => self.receive(cmd),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.abandoned = true;
                    break;
                }
            }
        }
    }

    /// Wait for something to do. Returns false if nothing came within `timeout`.
    ///
    /// `stops` is how many stops the worker has dealt with. A later one can come
    /// in just before this, and looking for a chunk takes its wake-up out of the
    /// queue.
    fn wait(&mut self, stops: u64, timeout: Duration) -> bool {
        self.poll();
        if self.next.is_some() || self.shutting_down() || self.control.stops() != stops {
            return true;
        }
        match self.rx.recv_timeout(timeout) {
            Ok(cmd) => self.receive(cmd),
            Err(mpsc::RecvTimeoutError::Timeout) => return false,
            Err(mpsc::RecvTimeoutError::Disconnected) => self.abandoned = true,
        }
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DarkTail {
    /// The receiver acknowledged enough of it.
    Confirmed,
    /// The time limit passed first.
    Unconfirmed,
    /// New output arrived, written after this many stops. The receiver may have
    /// `answered` some of the dark points before that.
    NewOutput { stops: u64, answered: bool },
}

/// Play dark points at `position` in real time, until the receiver acknowledged
/// enough of them, new output has waited for [`DARK_BEFORE_NEW_OUTPUT`] or the
/// time limit passes. With `closing` there is no new output, and the limit is
/// [`DARK_TAIL_MAX`], as it is once the backend disconnects.
///
/// Every datagram carries new points, so a lost one is made up for by the next
/// instead of being sent again: receivers reject a repeated timestamp.
fn play_dark_tail<S: WorkerStream>(
    stream: &mut S,
    position: (i16, i16),
    format: PointFormat,
    inbox: &mut Inbox,
    closing: bool,
) -> DarkTail {
    let pps = stream.scan_speed().max(DARK_MIN_PPS);
    stream.set_scan_speed(pps);
    // A datagram that also carries the channel configuration holds less.
    const CONFIG_POINTS: usize = 10;
    let len = ((pps as f64 * DARK_CHUNK.as_secs_f64()) as usize)
        .min(max_points_per_chunk_for(format) - CONFIG_POINTS);
    let chunk = ChunkPoints::dark(position, len, format);
    let chunk_time = Duration::from_secs_f64(len as f64 / pps as f64);

    let limit = |shutting_down: bool| {
        if closing || shutting_down {
            DARK_TAIL_MAX
        } else {
            DARK_GIVE_UP
        }
    };
    // The light before it may have been sent ahead of time. The dark points must
    // not wait for that, but they do not run further ahead either.
    let lead = stream.ahead_of_time();
    let start = Instant::now();
    let mut next = start;
    let mut sent = Duration::ZERO;
    let mut unacknowledged = Vec::new();
    let mut acknowledged = Duration::ZERO;
    loop {
        // A failed send is not final: on UDP it often reports that an earlier
        // datagram was refused.
        if let Some(seq) = stream.write_while(&chunk, true, &mut || true).first_seq {
            unacknowledged.push(seq);
            sent += chunk_time;
        }

        next += chunk_time;
        let ahead = stream.ahead_of_time().saturating_sub(lead);
        let wake = next
            .max(Instant::now() + ahead)
            .min(start + limit(inbox.shutting_down()));
        while acknowledged < DARK_CONFIRMED {
            let timeout = wake.saturating_duration_since(Instant::now());
            let NextAck::Accepted(seq) = stream.next_ack(&unacknowledged, timeout) else {
                break;
            };
            unacknowledged.retain(|s| *s != seq);
            acknowledged += chunk_time;
        }
        thread::sleep(wake.saturating_duration_since(Instant::now()));

        inbox.poll();
        let played = start.elapsed();
        if played >= DARK_TAIL && acknowledged >= DARK_CONFIRMED {
            return DarkTail::Confirmed;
        }
        if let (Some(chunk), false) = (&inbox.next, closing) {
            if sent >= DARK_BEFORE_NEW_OUTPUT {
                return DarkTail::NewOutput {
                    stops: chunk.stops,
                    answered: acknowledged > Duration::ZERO,
                };
            }
        }
        if played >= limit(inbox.shutting_down()) {
            return DarkTail::Unconfirmed;
        }
    }
}

/// Wait for the acknowledgment of `seq`. An error is an answer too: waiting on
/// would not change it. `None` if output ended meanwhile.
fn wait_for_ack<S: WorkerStream>(
    stream: &mut S,
    seq: u16,
    wanted: impl Fn() -> bool,
) -> Option<bool> {
    let deadline = Instant::now() + ACK_TIMEOUT;
    while wanted() {
        let now = Instant::now();
        if now >= deadline {
            return Some(false);
        }
        match stream.next_ack(&[seq], ACK_POLL.min(deadline - now)) {
            NextAck::Accepted(_) => return Some(true),
            NextAck::Refused => return Some(false),
            NextAck::Timeout => {}
        }
    }
    None
}

fn worker_loop<S: WorkerStream>(
    mut stream: S,
    mut inbox: Inbox,
    connected: Arc<AtomicBool>,
    point_format: PointFormat,
) {
    let control = Arc::clone(&inbox.control);
    // Where the last sent datagram left the mirrors, until a dark tail followed.
    let mut maybe_lit: Option<(i16, i16)> = None;
    // Stops that the output so far has taken into account.
    let mut stops = 0;

    // Liveness tracking. Data sends are periodically upgraded to ACK requests
    // (and idle intervals send a ping); after `MAX_CONSECUTIVE_ACK_MISSES`
    // consecutive misses the device is treated as dead so the worker exits and
    // the backend is marked disconnected (triggering the driver's reconnect).
    let mut last_ack_check: Option<Instant> = None;
    let mut misses: u32 = 0;

    while !inbox.shutting_down() {
        if control.stops() != stops {
            stops = control.stops();
            if let Some(position) = maybe_lit {
                match play_dark_tail(&mut stream, position, point_format, &mut inbox, false) {
                    DarkTail::Confirmed => {
                        maybe_lit = None;
                        misses = 0;
                    }
                    DarkTail::NewOutput {
                        stops: seen,
                        answered,
                    } => {
                        stops = seen;
                        if answered {
                            misses = 0;
                        }
                    }
                    DarkTail::Unconfirmed => {
                        maybe_lit = None;
                        log::warn!("idn worker: no answer to the dark points; closing");
                        break;
                    }
                }
            }
            continue;
        }

        if !inbox.wait(stops, stream::KEEPALIVE_INTERVAL) {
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
            continue;
        }

        let Some(mut chunk) = inbox.next.take() else {
            continue;
        };
        if chunk.stops != stops {
            // Written after a stop that came in just now: dark points go first.
            inbox.next = Some(chunk);
            continue;
        }

        log::trace!("idn worker: sending {} pts", chunk.points.len());
        stream.set_scan_speed(chunk.pps);
        let now = Instant::now();
        let check = liveness_check_due(last_ack_check, misses, now);
        let write = stream.write_while(&chunk.points, check, &mut || control.may_send(&chunk));
        if let Some(last) = write.points.checked_sub(1) {
            maybe_lit = chunk.points.position(last).or(maybe_lit);
        }
        if check {
            last_ack_check = Some(now);
            let answered = match write.first_seq {
                Some(seq) if write.ok => {
                    wait_for_ack(&mut stream, seq, || control.may_send(&chunk))
                }
                _ if write.ok => None,
                _ => Some(false),
            };
            match answered {
                Some(true) => misses = 0,
                Some(false) => {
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
                None => {}
            }
        } else if !write.ok {
            break;
        }
        // Return the drained conversion buffer so the producer can reuse
        // its capacity on the next chunk.
        inbox.pool.recycle(&mut chunk.points);
    }

    connected.store(false, Ordering::Release);
    if let Some(position) = maybe_lit {
        play_dark_tail(&mut stream, position, point_format, &mut inbox, true);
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
        ChunkBufferPool, ChunkPoints, Control, IdnBackend, Inbox, NextAck, QueuedChunk,
        WorkerCommand, WorkerStream, ACK_TIMEOUT, DARK_BEFORE_NEW_OUTPUT, DARK_CHUNK,
        DARK_CONFIRMED, DARK_GIVE_UP, DARK_TAIL, DARK_TAIL_MAX, MAX_CONSECUTIVE_ACK_MISSES,
    };
    use crate::backend::{DacBackend, FifoBackend, WriteOutcome};
    use crate::point::LaserPoint;
    use crate::protocols::idn::dac::stream::{self, PartialWrite, PointFormat, Stream};
    use crate::protocols::idn::dac::{ServerInfo, ServiceInfo, ServiceType};
    use crate::protocols::idn::protocol::PointXyrgbi;
    use std::net::UdpSocket;
    use std::sync::atomic::Ordering;
    use std::sync::{mpsc, Arc, Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    /// Points per datagram of [`FakeStream`].
    const DATAGRAM: usize = 179;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Sent {
        Lit(i16),
        Dark(Duration, i16),
        Closed,
    }

    type AfterDatagram = Box<dyn FnMut(&[Sent]) + Send>;

    #[derive(Default)]
    struct Network {
        /// What was sent, with the x of the last point of each datagram.
        log: Vec<Sent>,
        sent_at: Vec<Instant>,
        dead: bool,
        dark_sends_fail: bool,
        ahead: Duration,
        /// Called with the log after every datagram.
        after: Option<AfterDatagram>,
    }

    /// A stream whose acknowledgments arrive at once, or never if it is `dead`.
    struct FakeStream {
        scan_speed: u32,
        network: Arc<Mutex<Network>>,
    }

    impl FakeStream {
        fn send(&self, sent: Sent) -> bool {
            let mut after = {
                let mut network = self.network.lock().unwrap();
                network.log.push(sent);
                network.sent_at.push(Instant::now());
                network.after.take()
            };
            // Without the lock: it may block, like a stalled thread.
            if let Some(after) = &mut after {
                let log = self.network.lock().unwrap().log.clone();
                after(&log);
            }
            let mut network = self.network.lock().unwrap();
            if network.after.is_none() {
                network.after = after;
            }
            !(network.dark_sends_fail && matches!(sent, Sent::Dark(..)))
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
            true
        }
        fn send_keepalive(&mut self) -> bool {
            true
        }
        fn write_while(
            &mut self,
            points: &ChunkPoints,
            _request_ack: bool,
            proceed: &mut dyn FnMut() -> bool,
        ) -> PartialWrite {
            let mut write = PartialWrite {
                first_seq: None,
                points: 0,
                ok: true,
            };
            while write.ok && write.points < points.len() && proceed() {
                let end = points.len().min(write.points + DATAGRAM);
                let time =
                    Duration::from_secs_f64((end - write.points) as f64 / self.scan_speed as f64);
                let (x, _) = points.position(end - 1).unwrap();
                write.ok = self.send(if is_dark(points) {
                    Sent::Dark(time, x)
                } else {
                    Sent::Lit(x)
                });
                if write.ok {
                    let seq = self.network.lock().unwrap().log.len() as u16;
                    write.first_seq.get_or_insert(seq);
                    write.points = end;
                }
            }
            write
        }
        fn ahead_of_time(&self) -> Duration {
            self.network.lock().unwrap().ahead
        }
        fn next_ack(&mut self, seqs: &[u16], timeout: Duration) -> NextAck {
            let dead = self.network.lock().unwrap().dead;
            match seqs.first() {
                Some(seq) if !dead => NextAck::Accepted(*seq),
                _ => {
                    thread::sleep(timeout);
                    NextAck::Timeout
                }
            }
        }
        fn ping(&mut self, _timeout: Duration) -> bool {
            !self.network.lock().unwrap().dead
        }
        fn close(&mut self) {
            self.send(Sent::Closed);
        }
    }

    fn is_dark(points: &ChunkPoints) -> bool {
        match points {
            ChunkPoints::Xyrgbi(v) => v.iter().all(|p| (p.r, p.g, p.b, p.i) == (0, 0, 0, 0)),
            ChunkPoints::HighRes(v) => v.iter().all(|p| (p.r, p.g, p.b) == (0, 0, 0)),
            ChunkPoints::Extended(v) => v
                .iter()
                .all(|p| (p.r, p.g, p.b, p.i, p.u1, p.u2, p.u3, p.u4) == (0, 0, 0, 0, 0, 0, 0, 0)),
        }
    }

    /// `n` lit points moving to the right.
    fn lit(n: usize) -> Vec<LaserPoint> {
        (0..n)
            .map(|i| {
                let x = -0.9 + 1.8 * i as f32 / n as f32;
                LaserPoint::new(x, 0.5, 65535, 65535, 65535, 65535)
            })
            .collect()
    }

    fn start(format: PointFormat, network: Network) -> (IdnBackend, Arc<Mutex<Network>>) {
        let network = Arc::new(Mutex::new(network));
        let mut backend = test_backend();
        backend.set_point_format(format);
        backend.start_worker(FakeStream {
            scan_speed: 30_000,
            network: Arc::clone(&network),
        });
        (backend, network)
    }

    fn write(backend: &mut IdnBackend, pps: u32, points: &[LaserPoint]) {
        let written = backend.try_write_points(pps, points).unwrap();
        assert_eq!(written, WriteOutcome::Written);
    }

    fn wait_for(network: &Mutex<Network>, done: impl Fn(&[Sent]) -> bool) -> Vec<Sent> {
        let give_up = Instant::now() + Duration::from_secs(20);
        loop {
            let log = network.lock().unwrap().log.clone();
            if done(&log) {
                return log;
            }
            assert!(Instant::now() < give_up, "timed out: {log:?}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn lit_count(log: &[Sent]) -> usize {
        log.iter().filter(|s| matches!(s, Sent::Lit(_))).count()
    }

    fn dark_time(log: &[Sent]) -> Duration {
        log.iter()
            .map(|s| match s {
                Sent::Dark(time, _) => *time,
                _ => Duration::ZERO,
            })
            .sum()
    }

    /// Checks that `log` is light, then dark points where the light ended, then
    /// the close, and returns the dark time.
    fn dark_before_close(log: &[Sent]) -> Duration {
        let lit = lit_count(log);
        assert!(
            log[..lit].iter().all(|s| matches!(s, Sent::Lit(_))),
            "{log:?}"
        );
        let Sent::Lit(last_x) = log[lit - 1] else {
            unreachable!()
        };
        let (closed, dark) = log[lit..].split_last().unwrap();
        assert_eq!(*closed, Sent::Closed);
        assert!(
            dark.iter()
                .all(|s| matches!(s, Sent::Dark(_, x) if *x == last_x)),
            "{log:?}"
        );
        dark_time(dark)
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
                let (mut backend, network) = start(format, Network::default());
                write(&mut backend, pps, &lit(40));
                wait_for(&network, |log| lit_count(log) == 1);
                let begin = Instant::now();
                backend.disconnect().unwrap();
                assert!(begin.elapsed() >= DARK_TAIL);
                let dark = dark_before_close(&network.lock().unwrap().log);
                assert!(
                    dark >= DARK_CONFIRMED && dark <= DARK_TAIL + DARK_CHUNK,
                    "{format:?} at {pps} pps: {dark:?}"
                );
            }
        }
    }

    #[test]
    fn dark_tail_without_acknowledgment_is_longer_but_bounded() {
        for dark_sends_fail in [true, false] {
            let network = Network {
                dead: true,
                dark_sends_fail,
                ..Network::default()
            };
            let (mut backend, network) = start(PointFormat::Xyrgbi, network);
            write(&mut backend, 30_000, &lit(40));
            wait_for(&network, |log| lit_count(log) == 1);
            let begin = Instant::now();
            backend.disconnect().unwrap();
            assert!(begin.elapsed() >= DARK_TAIL_MAX);
            let dark = dark_before_close(&network.lock().unwrap().log);
            assert!(dark <= DARK_TAIL_MAX + DARK_CHUNK, "{dark:?}");
        }
    }

    /// A thread that did not run for a while must not make up for it: the limit
    /// is real time, not the number of dark points.
    #[test]
    fn time_limit_includes_a_stall() {
        let network = Network {
            dead: true,
            after: Some(Box::new(|log: &[Sent]| {
                if matches!(log, [.., Sent::Lit(_), Sent::Dark(..)]) {
                    thread::sleep(DARK_TAIL_MAX);
                }
            })),
            ..Network::default()
        };
        let (mut backend, network) = start(PointFormat::Xyrgbi, network);
        write(&mut backend, 30_000, &lit(40));
        wait_for(&network, |log| lit_count(log) == 1);
        backend.disconnect().unwrap();
        let dark = dark_before_close(&network.lock().unwrap().log);
        assert!(dark <= DARK_CHUNK * 2, "{dark:?} after the stall");
    }

    #[test]
    fn dark_points_wait_for_their_timestamps() {
        const AHEAD: Duration = Duration::from_millis(25);
        let (mut backend, network) = start(PointFormat::Xyrgbi, Network::default());
        let shared = Arc::clone(&network);
        network.lock().unwrap().after = Some(Box::new(move |log: &[Sent]| {
            // After a gap the stream moves its timestamps forward.
            let jumped = matches!(log, [Sent::Lit(_), Sent::Dark(..)]);
            shared.lock().unwrap().ahead = if jumped { AHEAD } else { Duration::ZERO };
        }));
        write(&mut backend, 30_000, &lit(40));
        wait_for(&network, |log| lit_count(log) == 1);
        backend.disconnect().unwrap();
        let network = network.lock().unwrap();
        dark_before_close(&network.log);
        let gap = network.sent_at[2] - network.sent_at[1];
        assert!(gap >= AHEAD, "next dark points after {gap:?}");
    }

    /// Outputs that are stopped together and then disconnected one by one must
    /// not each wait for a dead receiver again.
    #[test]
    fn disconnect_after_an_unanswered_stop_does_not_start_over() {
        let network = Network {
            dead: true,
            ..Network::default()
        };
        let (mut backend, network) = start(PointFormat::Xyrgbi, network);
        write(&mut backend, 30_000, &lit(40));
        wait_for(&network, |log| lit_count(log) == 1);
        backend.stop().unwrap();
        wait_for(&network, |log| dark_time(log) > Duration::ZERO);
        thread::sleep(DARK_TAIL_MAX + DARK_CHUNK);
        let before = dark_time(&network.lock().unwrap().log);
        backend.disconnect().unwrap();
        let more = dark_before_close(&network.lock().unwrap().log) - before;
        assert!(more < DARK_TAIL_MAX / 2, "played {more:?} more");
    }

    #[test]
    fn stop_gives_up_on_a_receiver_that_never_answers() {
        let network = Network {
            dead: true,
            ..Network::default()
        };
        let (mut backend, network) = start(PointFormat::Xyrgbi, network);
        write(&mut backend, 30_000, &lit(40));
        wait_for(&network, |log| lit_count(log) == 1);
        let begin = Instant::now();
        backend.stop().unwrap();
        let log = wait_for(&network, |log| log.last() == Some(&Sent::Closed));
        assert!(begin.elapsed() >= DARK_GIVE_UP);
        assert!(dark_before_close(&log) <= DARK_GIVE_UP + DARK_CHUNK);
        assert!(!backend.is_connected());
    }

    #[test]
    fn closing_without_output_sends_no_points() {
        for stop in [false, true] {
            let (mut backend, network) = start(PointFormat::Xyrgbi, Network::default());
            if stop {
                backend.stop().unwrap();
            }
            backend.disconnect().unwrap();
            assert_eq!(network.lock().unwrap().log, [Sent::Closed]);
        }
    }

    /// Ends the output from inside the network, right after the third datagram
    /// of a long chunk.
    #[test]
    fn a_long_chunk_ends_at_the_datagram_being_sent() {
        for shutdown in [false, true] {
            let (mut backend, network) = start(PointFormat::Xyrgbi, Network::default());
            let control = Arc::clone(&backend.runtime.as_ref().unwrap().control);
            network.lock().unwrap().after = Some(Box::new(move |log: &[Sent]| {
                if log.len() == 3 {
                    if shutdown {
                        control.shutdown.store(true, Ordering::SeqCst);
                    } else {
                        control.stops.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }));
            write(&mut backend, 30_000, &lit(3_000));
            wait_for(&network, |log| log.len() > 3);
            backend.disconnect().unwrap();
            let log = network.lock().unwrap().log.clone();
            assert_eq!(lit_count(&log), 3, "shutdown={shutdown}: {log:?}");
            dark_before_close(&log);
        }
    }

    /// Neither a full queue nor a liveness check that waits for an answer may
    /// delay the end of the output.
    #[test]
    fn stop_and_disconnect_skip_what_is_queued() {
        for stop in [false, true] {
            let mut fastest = Duration::MAX;
            for _ in 0..5 {
                let network = Network {
                    dead: true,
                    ..Network::default()
                };
                let (mut backend, network) = start(PointFormat::Xyrgbi, network);
                write(&mut backend, 30_000, &lit(40));
                wait_for(&network, |log| lit_count(log) == 1);
                for _ in 0..8 {
                    let _ = backend.try_write_points(30_000, &lit(40)).unwrap();
                }
                let before = lit_count(&network.lock().unwrap().log);
                let begin = Instant::now();
                if stop {
                    backend.stop().unwrap();
                    wait_for(&network, |log| dark_time(log) > Duration::ZERO);
                } else {
                    backend.disconnect().unwrap();
                }
                fastest = fastest.min(begin.elapsed());
                let after = lit_count(&network.lock().unwrap().log);
                // One more could be on its way when the end was asked for.
                assert!(after <= before + 1, "{before} lit, then {after}");
            }
            let limit = if stop { Duration::ZERO } else { DARK_TAIL_MAX };
            assert!(
                fastest < limit + ACK_TIMEOUT / 2,
                "stop={stop} took {fastest:?}"
            );
        }
    }

    #[test]
    fn an_empty_write_does_not_cancel_a_stop() {
        let (mut backend, network) = start(PointFormat::Xyrgbi, Network::default());
        write(&mut backend, 30_000, &lit(40));
        wait_for(&network, |log| lit_count(log) == 1);
        backend.stop().unwrap();
        for _ in 0..20 {
            write(&mut backend, 30_000, &[]);
        }
        wait_for(&network, |log| dark_time(log) >= DARK_TAIL - DARK_CHUNK);
    }

    #[test]
    fn new_output_after_a_stop_waits_for_dark_points() {
        for stops in [1, 2] {
            let (mut backend, network) = start(PointFormat::Xyrgbi, Network::default());
            write(&mut backend, 30_000, &lit(40));
            wait_for(&network, |log| lit_count(log) == 1);
            for _ in 0..stops {
                backend.stop().unwrap();
            }
            write(&mut backend, 30_000, &lit(40));
            let log = wait_for(&network, |log| lit_count(log) == 2);
            assert!(dark_time(&log) >= DARK_BEFORE_NEW_OUTPUT, "{log:?}");
        }
    }

    fn inbox() -> (mpsc::SyncSender<WorkerCommand>, Inbox) {
        let (tx, rx) = mpsc::sync_channel(4);
        let inbox = Inbox {
            rx,
            control: Arc::new(Control::default()),
            pool: Arc::new(ChunkBufferPool::new()),
            next: None,
            abandoned: false,
        };
        (tx, inbox)
    }

    fn chunk(stops: u64) -> WorkerCommand {
        WorkerCommand::Chunk(QueuedChunk {
            pps: 30_000,
            points: ChunkPoints::Xyrgbi(vec![PointXyrgbi::default(); 20]),
            stops,
        })
    }

    /// The stop comes after the worker looked for one and before it waits. Looking
    /// for a chunk takes the wake-up out of the queue.
    #[test]
    fn waiting_ends_at_once_if_a_stop_is_pending() {
        for stale_chunks in [0, 2] {
            let (tx, mut inbox) = inbox();
            for _ in 0..stale_chunks {
                tx.send(chunk(0)).unwrap();
            }
            inbox.control.stops.fetch_add(1, Ordering::SeqCst);
            tx.send(WorkerCommand::Wake).unwrap();

            let begin = Instant::now();
            assert!(
                inbox.wait(0, Duration::from_secs(10)),
                "slept through a stop"
            );
            assert!(begin.elapsed() < Duration::from_secs(5));
            assert!(inbox.next.is_none());
        }
    }

    #[test]
    fn inbox_drops_what_was_written_before_the_latest_stop() {
        let (tx, mut inbox) = inbox();
        tx.send(chunk(0)).unwrap();
        tx.send(chunk(0)).unwrap();
        inbox.poll();
        assert!(inbox.next.is_some());

        inbox.control.stops.fetch_add(1, Ordering::SeqCst);
        tx.send(chunk(1)).unwrap();
        inbox.poll();
        assert_eq!(inbox.next.as_ref().map(|c| c.stops), Some(1));

        inbox.control.shutdown.store(true, Ordering::SeqCst);
        inbox.poll();
        assert!(inbox.next.is_none());
    }

    #[test]
    fn worker_bursts_backlog_without_realtime_delay() {
        let (mut backend, network) = start(PointFormat::Xyrgbi, Network::default());
        // Each chunk lasts 179 seconds.
        write(&mut backend, 1, &lit(DATAGRAM));
        write(&mut backend, 1, &lit(DATAGRAM));
        wait_for(&network, |log| lit_count(log) == 2);
        backend.disconnect().unwrap();
        assert!(!backend.is_connected());
    }

    /// A receiver that answers the dark points is alive, whatever it missed
    /// before.
    #[test]
    fn answered_dark_points_clear_missed_answers() {
        for new_output_at_once in [false, true] {
            let network = Network {
                dead: true,
                ..Network::default()
            };
            let (mut backend, network) = start(PointFormat::Xyrgbi, network);
            const MISSES: usize = MAX_CONSECUTIVE_ACK_MISSES as usize - 1;
            for _ in 0..MISSES {
                write(&mut backend, 30_000, &lit(20));
            }
            wait_for(&network, |log| lit_count(log) == MISSES);
            thread::sleep(ACK_TIMEOUT * 3 / 2);

            // It answers again until the next light, and misses that.
            let shared = Arc::clone(&network);
            {
                let mut network = network.lock().unwrap();
                network.dead = false;
                network.after = Some(Box::new(move |log: &[Sent]| {
                    if lit_count(log) > MISSES {
                        shared.lock().unwrap().dead = true;
                    }
                }));
            }
            backend.stop().unwrap();
            if !new_output_at_once {
                wait_for(&network, |log| dark_time(log) >= DARK_TAIL - DARK_CHUNK);
                thread::sleep(DARK_CHUNK * 4);
            }
            write(&mut backend, 30_000, &lit(20));
            wait_for(&network, |log| lit_count(log) == MISSES + 1);
            thread::sleep(ACK_TIMEOUT * 3 / 2);
            assert!(
                backend.is_connected(),
                "one missed answer ended it, new_output_at_once={new_output_at_once}"
            );
        }
    }

    /// Ends the output from between two datagrams of a long chunk, on a real
    /// socket.
    struct EndsBetweenDatagrams {
        stream: Stream,
        control: Arc<OnceLock<Arc<Control>>>,
        shutdown: bool,
    }

    /// How many datagrams of the chunk are sent before the end.
    const SENT_BEFORE_THE_END: usize = 3;

    impl WorkerStream for EndsBetweenDatagrams {
        fn scan_speed(&self) -> u32 {
            self.stream.scan_speed()
        }
        fn set_scan_speed(&mut self, pps: u32) {
            self.stream.set_scan_speed(pps);
        }
        fn needs_keepalive(&self) -> bool {
            false
        }
        fn send_keepalive(&mut self) -> bool {
            true
        }
        fn write_while(
            &mut self,
            points: &ChunkPoints,
            request_ack: bool,
            proceed: &mut dyn FnMut() -> bool,
        ) -> PartialWrite {
            let long = points.len() > SENT_BEFORE_THE_END * DATAGRAM;
            let mut asked = 0;
            let (control, shutdown) = (&self.control, self.shutdown);
            WorkerStream::write_while(&mut self.stream, points, request_ack, &mut || {
                if long && asked == SENT_BEFORE_THE_END {
                    let control = loop {
                        if let Some(control) = control.get() {
                            break control;
                        }
                        thread::yield_now();
                    };
                    if shutdown {
                        control.shutdown.store(true, Ordering::SeqCst);
                    } else {
                        control.stops.fetch_add(1, Ordering::SeqCst);
                    }
                }
                asked += 1;
                proceed()
            })
        }
        fn ahead_of_time(&self) -> Duration {
            self.stream.ahead_of_time()
        }
        fn next_ack(&mut self, seqs: &[u16], timeout: Duration) -> NextAck {
            WorkerStream::next_ack(&mut self.stream, seqs, timeout)
        }
        fn ping(&mut self, _timeout: Duration) -> bool {
            true
        }
        fn close(&mut self) {
            WorkerStream::close(&mut self.stream);
        }
    }

    #[test]
    fn a_partly_sent_chunk_goes_dark_where_it_ended() {
        for shutdown in [false, true] {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            receiver
                .set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let mut backend = test_backend();
            backend
                .server
                .addresses
                .push(receiver.local_addr().unwrap());
            backend.server.services.push(backend.service.clone());
            let stream = stream::connect(&backend.server, 0).unwrap();
            let control = Arc::new(OnceLock::new());
            backend.start_worker(EndsBetweenDatagrams {
                stream,
                control: Arc::clone(&control),
                shutdown,
            });
            let _ = control.set(Arc::clone(&backend.runtime.as_ref().unwrap().control));
            write(&mut backend, 30_000, &lit(3_000));

            // The last point of every datagram with points: x, y and the colours.
            let mut points: Vec<[u8; 8]> = Vec::new();
            let mut buf = [0; 2048];
            while let Ok(len) = receiver.recv(&mut buf) {
                // Longer than a close message or an empty packet.
                if len > 100 {
                    points.push(buf[len - 8..len].try_into().unwrap());
                }
                if points.len() == SENT_BEFORE_THE_END + 8 {
                    break;
                }
            }
            backend.disconnect().unwrap();

            let lit = points.iter().take_while(|p| p[4..] != [0; 4]).count();
            assert_eq!(lit, SENT_BEFORE_THE_END, "shutdown={shutdown}");
            let end = &points[lit - 1][..4];
            assert_eq!(points.len(), lit + 8);
            for dark in &points[lit..] {
                assert_eq!(dark[4..], [0; 4]);
                assert_eq!(&dark[..4], end, "shutdown={shutdown}");
            }
        }
    }

    #[test]
    fn worker_disconnects_after_consecutive_ack_misses() {
        let network = Network {
            dead: true,
            ..Network::default()
        };
        let (mut backend, network) = start(PointFormat::Xyrgbi, network);
        for _ in 0..MAX_CONSECUTIVE_ACK_MISSES {
            write(&mut backend, 30_000, &lit(20));
        }
        let log = wait_for(&network, |log| log.last() == Some(&Sent::Closed));
        assert_eq!(lit_count(&log), MAX_CONSECUTIVE_ACK_MISSES as usize);
        assert!(!backend.is_connected());
    }

    fn test_backend() -> IdnBackend {
        let server = ServerInfo::new([0u8; 16], "test".to_string(), (1, 0), 0);
        let service = ServiceInfo {
            service_id: 0,
            service_type: ServiceType::LaserProjector,
            name: "test".to_string(),
            flags: 0,
            relay_number: 0,
        };
        IdnBackend::new(server, service)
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
