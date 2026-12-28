//! ContentSource — the seam where points enter the [`OutputModelAdapter`].
//!
//! Two flavours: [`FifoContentSource`] produces variable-sized chunks for
//! `NetworkFifo` / `UdpTimed` adapters; [`FrameContentSource`] produces whole
//! frames for `UsbFrameSwap`. [`SlicePipeline`](super::slice_pipeline::SlicePipeline)
//! implements both today; [`ChunkProducer`](#) (phase 4) will implement
//! `FifoContentSource` only.
//!
//! ## Cache contract
//!
//! Both traits expose a single-slot cache. After `produce_*` returns a non-empty
//! slice, the source caches it; [`cached_slice`] returns it back to the adapter
//! (used for retain-on-`WouldBlock`). On a successful write, the adapter MUST
//! call [`commit_written`] exactly once. Cache disposal on the explicit reset
//! path is owned by the shared driver, which calls [`discard_cached`] on arm
//! and disarm before resetting the rest of the source lifecycle. Reconnect also
//! resets the source via [`on_reconnect`]. Neither path records a write. Neither disposal path is a synonym for
//! [`commit_written`]: implementations with per-write derived state
//! (`ChunkProducer`'s `RepeatLast`, `current_instant`, stats) advance only in
//! [`commit_written`].
//!
//! [`cached_slice`]: FifoContentSource::cached_slice
//! [`commit_written`]: FifoContentSource::commit_written
//! [`discard_cached`]: FifoContentSource::discard_cached

use crate::device::DacInfo;
use crate::error::Error;
use crate::point::LaserPoint;

use super::{Frame, OutputResetReason};

/// Variable-chunk source. Implemented by `SlicePipeline` and (phase 4)
/// `ChunkProducer`. Used by `NetworkFifoAdapter` and `UdpTimedAdapter`.
pub(crate) trait FifoContentSource: Send {
    /// Produce up to `target_points` points for the next chunk. Returns `&[]`
    /// when no work is currently available. On a non-empty return the slice is
    /// cached and `cached_slice` returns the same bytes until `commit_written`
    /// or `discard_cached` is called.
    fn produce_chunk(&mut self, target_points: usize, pps: u32, is_armed: bool) -> &[LaserPoint];

    /// The previously-produced slice if not yet retired.
    fn cached_slice(&self) -> Option<&[LaserPoint]>;

    /// Record a successful write of `n` points from the cached slice and clear
    /// the cache. MUST be called exactly once after a successful `try_write`.
    fn commit_written(&mut self, n: usize, is_armed: bool);

    /// Drop the cache without recording a write. NOT a synonym for
    /// `commit_written`. Used by shared arm/disarm lifecycle handling.
    fn discard_cached(&mut self);

    /// Take the light out of the cached slice, which stays cached. See
    /// [`write_cached`](super::output_model::write_cached).
    fn blank_cached(&mut self);

    /// Reserve working-buffer capacity for `n` points.
    fn reserve_buf(&mut self, n: usize);

    /// Reset derived state on reconnect. Implementations that have a logical
    /// frame to replay re-prime it here.
    fn on_reconnect(&mut self, info: &DacInfo);

    /// Producer requested graceful shutdown; the driver should drain and exit.
    /// Wired up by the unified driver in phase 4.
    #[allow(dead_code)]
    fn is_ended(&self) -> bool;

    /// Submit a frame for replay. No-op for sources that don't compose frames
    /// (e.g. `ChunkProducer`).
    #[allow(dead_code)]
    fn submit_frame(&mut self, _frame: Frame) {}

    /// Replace the frame that is playing at the next slice, not at its end,
    /// and take the light out of a cached slice. No-op as for `submit_frame`.
    #[allow(dead_code)]
    fn cut_to(&mut self, _frame: Frame) {}

    /// Re-arm the startup-blank window using the current pps. No-op for
    /// sources that don't track startup blanking.
    #[allow(dead_code)]
    fn arm_startup_blank(&mut self, _pps: u32) {}

    /// Disarm-edge hook; sources that hold per-write state (color delay
    /// line) clear it here.
    #[allow(dead_code)]
    fn on_disarm(&mut self) {}

    /// Forward an `OutputResetReason` to any installed output filter. No-op
    /// for sources without a filter.
    #[allow(dead_code)]
    fn reset_output_filter(&mut self, _reason: OutputResetReason) {}

    /// Update the desired color-delay duration. Sources quantize it only when
    /// producing fresh output, never while retrying a retained slice.
    #[allow(dead_code)]
    fn set_color_delay(&mut self, _delay: std::time::Duration) {}

    /// If the source ended because of `IdlePolicy::Stop`, return the
    /// matching error so the driver can propagate it as `Err(Error::Stopped)`
    /// rather than a graceful `Ok(SessionExit::ProducerEnded)`.
    #[allow(dead_code)]
    fn take_stop_error(&mut self) -> Option<Error> {
        None
    }
}

/// Whole-frame source. Implemented by `SlicePipeline`. Used by
/// `UsbFrameSwapAdapter`.
pub(crate) trait FrameContentSource: Send {
    /// Produce a complete frame for atomic upload. Returns `&[]` when no
    /// frame is currently available.
    fn produce_frame(&mut self, pps: u32, is_armed: bool) -> &[LaserPoint];

    /// The previously-produced frame if not yet retired.
    fn cached_slice(&self) -> Option<&[LaserPoint]>;

    /// Record a successful write of `n` points and clear the cache.
    fn commit_written(&mut self, n: usize, is_armed: bool);

    /// Drop the cache without recording a write. Used by shared arm/disarm
    /// lifecycle handling.
    fn discard_cached(&mut self);

    /// Take the light out of the cached slice, which stays cached. See
    /// [`write_cached`](super::output_model::write_cached).
    fn blank_cached(&mut self);

    /// Reset derived state on reconnect.
    fn on_reconnect(&mut self, info: &DacInfo);

    /// Update the frame capacity hint after reconnect. Default no-op for
    /// sources that don't compose hardware frames.
    #[allow(dead_code)]
    fn set_frame_capacity(&mut self, _cap: Option<usize>) {}

    /// Submit a frame for replay.
    #[allow(dead_code)]
    fn submit_frame(&mut self, _frame: Frame) {}

    /// Replace the frame that is playing at the next slice, not at its end,
    /// and take the light out of a cached slice. No-op as for `submit_frame`.
    #[allow(dead_code)]
    fn cut_to(&mut self, _frame: Frame) {}

    /// Re-arm the startup-blank window.
    #[allow(dead_code)]
    fn arm_startup_blank(&mut self, _pps: u32) {}

    /// Disarm-edge hook.
    #[allow(dead_code)]
    fn on_disarm(&mut self) {}

    /// Forward an `OutputResetReason` to any installed output filter.
    #[allow(dead_code)]
    fn reset_output_filter(&mut self, _reason: OutputResetReason) {}

    /// Update the desired color-delay duration.
    #[allow(dead_code)]
    fn set_color_delay(&mut self, _delay: std::time::Duration) {}
}

/// Erased borrow of a source for the per-iteration loop context. Adapters
/// destructure to the variant they expect.
pub(crate) enum ContentSourceKind<'a> {
    Fifo(&'a mut dyn FifoContentSource),
    Frame(&'a mut dyn FrameContentSource),
}

impl ContentSourceKind<'_> {
    pub fn cached_slice(&self) -> Option<&[LaserPoint]> {
        match self {
            Self::Fifo(source) => source.cached_slice(),
            Self::Frame(source) => source.cached_slice(),
        }
    }

    pub fn blank_cached(&mut self) {
        match self {
            Self::Fifo(source) => source.blank_cached(),
            Self::Frame(source) => source.blank_cached(),
        }
    }

    pub fn discard_cached(&mut self) {
        match self {
            Self::Fifo(source) => source.discard_cached(),
            Self::Frame(source) => source.discard_cached(),
        }
    }

    pub fn commit_written(&mut self, n: usize, is_armed: bool) {
        match self {
            Self::Fifo(source) => source.commit_written(n, is_armed),
            Self::Frame(source) => source.commit_written(n, is_armed),
        }
    }
}
