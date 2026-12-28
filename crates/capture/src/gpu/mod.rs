//! D3D11 GPU Zero-Copy surface management: device, cursor overlay, NV12 VideoProcessor, and texture pool.

pub mod bgra_pool;
pub mod cursor;
pub mod device;
pub mod pool;
pub mod processor;

pub use bgra_pool::{BgraLease, BgraPool, DEFAULT_BGRA_POOL_SIZE};
pub use cursor::{CursorOverlay, GpuCursorCompositor, PointerShapeData, PointerShapeKind};
pub use device::{AdapterLuid, ContextLockGuard, GpuDevice, GpuVendor};
pub use pool::{Nv12TextureLease, Nv12TexturePool, DEFAULT_NV12_POOL_SIZE};
pub use processor::{FrameExtent, Nv12VideoProcessor};

use std::time::{Duration, Instant};

// A single CPU picture (e.g. a snapshot) is not a mode change. Count only
// consecutive CPU use, never elapsed time since the last desktop present.
pub(crate) const CPU_FALLBACK_GRACE: Duration = Duration::from_secs(5);

pub(crate) fn sustained_cpu_use(since: &mut Option<Instant>, now: Instant) -> bool {
    now.saturating_duration_since(*since.get_or_insert(now)) >= CPU_FALLBACK_GRACE
}

/// Round-robin slot occupancy tracker shared by [`BgraPool`] and [`Nv12TexturePool`].
#[derive(Debug)]
struct SlotTracker {
    in_use: Vec<bool>,
    next: usize,
}

impl SlotTracker {
    fn new(capacity: usize) -> Self {
        Self {
            in_use: vec![false; capacity],
            next: 0,
        }
    }

    fn acquire(&mut self) -> Option<usize> {
        let len = self.in_use.len();
        for offset in 0..len {
            let idx = (self.next + offset) % len;
            if !self.in_use[idx] {
                self.in_use[idx] = true;
                self.next = (idx + 1) % len;
                return Some(idx);
            }
        }
        None
    }

    fn release(&mut self, index: usize) {
        if let Some(slot) = self.in_use.get_mut(index) {
            debug_assert!(*slot, "double release of GPU pool slot {index}");
            *slot = false;
        }
    }

    fn in_use_count(&self) -> usize {
        self.in_use.iter().filter(|&&busy| busy).count()
    }
}

use crate::{CursorState, RectHint};
use windows::Win32::Graphics::{
    Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC},
    Dxgi::Common::DXGI_MODE_ROTATION,
};

/// A GPU-resident desktop frame captured from DXGI without full-frame CPU readback.
///
/// The `bgra_texture` is backed by a per-frame [`BgraLease`] from [`BgraPool`]
/// (never the capture thread's private `clean_bgra` texture) and already has the
/// DXGI hardware pointer composited onto it when `capture_cursor` is enabled.
/// The underlying pool slot is released automatically once every clone of this
/// frame has been dropped (e.g. after `VideoProcessorBlt` or `readback_bgra`).
///
/// `GpuCapturedFrame` is `Send`: the texture belongs to a D3D11 device created
/// with `SetMultithreadProtected(TRUE)`, so the encoder may consume it from a
/// different thread (e.g. `tokio::task::spawn_blocking`).
#[derive(Clone)]
pub struct GpuCapturedFrame {
    pub sequence: u64,
    /// Privacy/session media epoch in effect when the frame was captured
    /// (see `invalidate_epoch`). Encoders discard frames from older epochs.
    pub epoch: u64,
    pub monitor_id: u32,
    /// Upright visible width (after rotation).
    pub width: u32,
    /// Upright visible height (after rotation).
    pub height: u32,
    /// Native (pre-rotation) texture width.
    pub native_width: u32,
    /// Native (pre-rotation) texture height.
    pub native_height: u32,
    pub rotation: DXGI_MODE_ROTATION,
    pub timestamp_ms: u64,
    pub adapter_luid: AdapterLuid,
    pub cursor: Option<CursorState>,
    pub cursor_rect: Option<RectHint>,
    pub bgra_texture: ID3D11Texture2D,
    /// RAII lease tying `bgra_texture` to a [`BgraPool`] slot until every clone
    /// of this frame drops. Declared after `bgra_texture` so the texture ref
    /// drops before returning the pool slot.
    _bgra_lease: Option<BgraLease>,
}

impl GpuCapturedFrame {
    /// Builds a [`GpuCapturedFrame`] backed by a [`BgraLease`], computing upright
    /// `(width, height)` from `(lease.width(), lease.height(), rotation)`.
    pub fn from_lease(
        monitor_id: u32,
        sequence: u64,
        epoch: u64,
        rotation: DXGI_MODE_ROTATION,
        adapter_luid: AdapterLuid,
        lease: BgraLease,
    ) -> Self {
        let native_width = lease.width();
        let native_height = lease.height();
        let (width, height) = cursor::upright_dimensions(native_width, native_height, rotation);
        let bgra_texture = lease.texture().clone();
        Self {
            sequence,
            epoch,
            monitor_id,
            width,
            height,
            native_width,
            native_height,
            rotation,
            timestamp_ms: 0,
            adapter_luid,
            cursor: None,
            cursor_rect: None,
            bgra_texture,
            _bgra_lease: Some(lease),
        }
    }

    /// Builds a standalone [`GpuCapturedFrame`] from an owned BGRA texture
    /// (not backed by a [`BgraPool`] lease). Reads native dimensions directly
    /// from `bgra_texture` and computes upright `(width, height)` for `rotation`.
    pub fn from_texture(
        monitor_id: u32,
        sequence: u64,
        epoch: u64,
        rotation: DXGI_MODE_ROTATION,
        adapter_luid: AdapterLuid,
        bgra_texture: ID3D11Texture2D,
    ) -> Self {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Valid D3D11 texture; `desc` is an exclusive local out-parameter.
        unsafe { bgra_texture.GetDesc(&mut desc) };
        let native_width = desc.Width;
        let native_height = desc.Height;
        let (width, height) = cursor::upright_dimensions(native_width, native_height, rotation);
        Self {
            sequence,
            epoch,
            monitor_id,
            width,
            height,
            native_width,
            native_height,
            rotation,
            timestamp_ms: 0,
            adapter_luid,
            cursor: None,
            cursor_rect: None,
            bgra_texture,
            _bgra_lease: None,
        }
    }

    /// Returns the attached [`BgraLease`] if this frame came from a [`BgraPool`].
    pub fn bgra_lease(&self) -> Option<&BgraLease> {
        self._bgra_lease.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn assert_send<T: Send>() {}
    const fn assert_sync<T: Sync>() {}

    #[test]
    fn gpu_frame_and_device_are_send() {
        const _: () = assert_send::<GpuCapturedFrame>();
        const _: () = assert_send::<GpuDevice>();
        const _: () = assert_sync::<GpuDevice>();
        const _: () = assert_send::<BgraPool>();
        const _: () = assert_send::<BgraLease>();
        const _: () = assert_send::<Nv12TexturePool>();
    }
}
