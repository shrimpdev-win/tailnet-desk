//! Bounded NV12 GPU texture pool with strict lease-before-reuse discipline.
//!
//! Each NV12 surface is checked out via an RAII [`Nv12TextureLease`]. A slot
//! cannot be re-leased until the previous lease is dropped (i.e. after the
//! Media Foundation `IMFSample` referencing it has finished processing or been
//! flushed on an epoch transition).

use super::SlotTracker;
use crate::CaptureError;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use windows::Win32::Graphics::{
    Direct3D11::*,
    Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC},
};

/// Default pool depth required by Plan A §4.1 (3 NV12 surfaces in flight / staging).
pub const DEFAULT_NV12_POOL_SIZE: usize = 3;

static NEXT_POOL_ID: AtomicU64 = AtomicU64::new(1);

struct PoolInner {
    pool_id: u64,
    coded_width: u32,
    coded_height: u32,
    textures: Vec<ID3D11Texture2D>,
    tracker: Arc<Mutex<SlotTracker>>,
}

/// Exclusive RAII lease to one NV12 texture slot in [`Nv12TexturePool`].
///
/// Holding this lease guarantees no other frame overwrites the underlying GPU
/// texture until this lease is dropped.
pub struct Nv12TextureLease {
    texture: ID3D11Texture2D,
    tracker: Arc<Mutex<SlotTracker>>,
    pool_id: u64,
    coded_width: u32,
    coded_height: u32,
    slot_index: usize,
    epoch: u64,
}

impl Nv12TextureLease {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn slot_index(&self) -> usize {
        self.slot_index
    }

    pub fn pool_id(&self) -> u64 {
        self.pool_id
    }

    pub fn coded_width(&self) -> u32 {
        self.coded_width
    }

    pub fn coded_height(&self) -> u32 {
        self.coded_height
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl Drop for Nv12TextureLease {
    fn drop(&mut self) {
        let mut tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
        tracker.release(self.slot_index);
    }
}

/// Fixed-capacity pool of even-aligned `DXGI_FORMAT_NV12` GPU textures.
pub struct Nv12TexturePool {
    capacity: usize,
    inner: Option<PoolInner>,
}

impl Default for Nv12TexturePool {
    fn default() -> Self {
        Self::new(DEFAULT_NV12_POOL_SIZE)
    }
}

impl Nv12TexturePool {
    /// Creates an empty pool that allocates `capacity.max(DEFAULT_NV12_POOL_SIZE)`
    /// NV12 textures lazily on the first [`Self::ensure_size`] call.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(DEFAULT_NV12_POOL_SIZE),
            inner: None,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn pool_id(&self) -> Option<u64> {
        self.inner.as_ref().map(|i| i.pool_id)
    }

    pub fn dimensions(&self) -> Option<(u32, u32)> {
        self.inner.as_ref().map(|i| (i.coded_width, i.coded_height))
    }

    pub fn in_use_count(&self) -> usize {
        self.inner.as_ref().map_or(0, |i| {
            i.tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .in_use_count()
        })
    }

    /// Allocates or replaces the pool textures if `(coded_width, coded_height)`
    /// changed. Old leases retain only their own surface and the old slot tracker.
    pub fn ensure_size(
        &mut self,
        device: &ID3D11Device,
        coded_width: u32,
        coded_height: u32,
    ) -> Result<(), CaptureError> {
        validate_nv12_extent(coded_width, coded_height)?;
        if self
            .inner
            .as_ref()
            .is_some_and(|i| i.coded_width == coded_width && i.coded_height == coded_height)
        {
            return Ok(());
        }
        self.reset();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: coded_width,
            Height: coded_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            // VideoProcessorOutputView requires RENDER_TARGET on NV12 surfaces.
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut textures = Vec::new();
        crate::memory::try_reserve(&mut textures, self.capacity)?;
        for _ in 0..self.capacity {
            let mut tex = None;
            // SAFETY: desc is valid even-aligned NV12; out-pointer is local and live.
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex))? };
            let tex = tex.ok_or_else(|| {
                CaptureError::Backend("CreateTexture2D(NV12) returned null texture".into())
            })?;
            textures.push(tex);
        }
        self.inner = Some(PoolInner {
            pool_id: NEXT_POOL_ID.fetch_add(1, Ordering::Relaxed),
            coded_width,
            coded_height,
            textures,
            tracker: Arc::new(Mutex::new(SlotTracker::new(self.capacity))),
        });
        Ok(())
    }

    /// Acquires an unused NV12 surface tagged with `epoch`.
    /// Returns `None` if all slots are currently leased (prevents premature reuse).
    pub fn acquire(&self, epoch: u64) -> Option<Nv12TextureLease> {
        let inner = self.inner.as_ref()?;
        let slot_index = inner
            .tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .acquire()?;
        Some(Nv12TextureLease {
            texture: inner.textures[slot_index].clone(),
            tracker: inner.tracker.clone(),
            pool_id: inner.pool_id,
            coded_width: inner.coded_width,
            coded_height: inner.coded_height,
            slot_index,
            epoch,
        })
    }

    /// Drops the pool reference so the next frame allocates a fresh generation
    /// (for example after `DXGI_ERROR_DEVICE_REMOVED` or privacy flush).
    pub fn reset(&mut self) {
        self.inner = None;
    }
}

pub(crate) fn validate_nv12_extent(width: u32, height: u32) -> Result<(), CaptureError> {
    if width == 0
        || height == 0
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
        || width > 16_384
        || height > 16_384
        || u64::from(width) * u64::from(height) > 8192 * 4320
    {
        return Err(CaptureError::EncodeFailed(format!(
            "NV12 dimensions must be positive even integers within 8K bounds, got {width}x{height}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_tracker_forbids_reuse_until_released() {
        let mut tracker = SlotTracker::new(DEFAULT_NV12_POOL_SIZE);
        assert_eq!(tracker.in_use_count(), 0);

        let s0 = tracker.acquire().unwrap();
        let s1 = tracker.acquire().unwrap();
        let s2 = tracker.acquire().unwrap();
        assert_eq!([s0, s1, s2], [0, 1, 2]);
        assert_eq!(tracker.in_use_count(), 3);
        assert!(tracker.acquire().is_none());

        tracker.release(s1);
        assert_eq!(tracker.in_use_count(), 2);
        assert_eq!(tracker.acquire(), Some(1));
        assert!(tracker.acquire().is_none());

        tracker.release(s0);
        tracker.release(s1);
        tracker.release(s2);
        assert_eq!(tracker.in_use_count(), 0);
    }

    #[test]
    fn nv12_extent_validation_rejects_odd_and_oversized_dimensions() {
        assert!(validate_nv12_extent(1920, 1080).is_ok());
        assert!(validate_nv12_extent(3840, 2160).is_ok());
        assert!(validate_nv12_extent(2, 2).is_ok());

        for (w, h) in [
            (0, 1080),
            (1920, 0),
            (1919, 1080),
            (1920, 1079),
            (1919, 1079),
            (16_386, 2),
            (8192, 4322),
        ] {
            assert!(validate_nv12_extent(w, h).is_err(), "{w}x{h} should fail");
        }
    }

    #[test]
    fn nv12_lease_survives_resize_without_releasing_a_slot_in_the_new_pool() {
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(false) else {
            return;
        };
        let mut pool = Nv12TexturePool::default();
        if pool.ensure_size(gpu.device(), 64, 64).is_err() {
            // Older WARP devices do not support NV12 render targets.
            return;
        }
        let old = pool.acquire(1).unwrap();
        pool.ensure_size(gpu.device(), 128, 64).unwrap();
        let current = pool.acquire(2).unwrap();
        assert_ne!(old.pool_id(), current.pool_id());
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: An old lease must still own the original 64x64 surface.
        unsafe { old.texture().GetDesc(&mut desc) };
        assert_eq!((desc.Width, desc.Height), (64, 64));
        drop(old);
        assert_eq!(pool.in_use_count(), 1);
        drop(current);
        assert_eq!(pool.in_use_count(), 0);
    }

    #[test]
    fn pool_enforces_minimum_three_slot_depth() {
        let pool = Nv12TexturePool::new(1);
        assert_eq!(pool.capacity(), DEFAULT_NV12_POOL_SIZE);
        assert!(pool.acquire(1).is_none());
    }

    #[test]
    fn slot_tracker_cycles_round_robin_on_repeated_acquire_release() {
        let mut tracker = SlotTracker::new(DEFAULT_NV12_POOL_SIZE);
        let mut observed = Vec::new();
        for _ in 0..4 {
            let slot = tracker.acquire().unwrap();
            observed.push(slot);
            tracker.release(slot);
        }
        assert_eq!(
            observed,
            vec![0, 1, 2, 0],
            "NV12 pool must cycle slots round-robin instead of hammering slot 0 every frame"
        );
    }
}
