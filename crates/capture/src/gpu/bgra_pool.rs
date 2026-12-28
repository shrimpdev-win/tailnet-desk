//! Bounded BGRA GPU texture pool with non-blocking fallback and RAII lease tracking.
//!
//! Ensures the capture session's private `clean_bgra` surface is never handed out
//! directly to downstream encoders while every [`super::GpuCapturedFrame`] owns an
//! exclusive BGRA texture slot until every clone of that frame has been dropped
//! (e.g. after `VideoProcessorBlt` or `readback_bgra` finishes).
//!
//! If all pooled slots are currently leased (for example under a transient encoder
//! stall), [`BgraPool::acquire`] allows one standalone texture when memory permits.
//! Further frames must wait for the next capture tick, not accumulate more textures.

use super::{processor::BgraInputViews, SlotTracker};
use crate::{memory, CaptureError};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, Weak,
};
use windows::Win32::Graphics::{
    Direct3D11::*,
    Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
};

/// Default depth of the per-session BGRA output pool (capture + queued slot + encoder + spare).
pub const DEFAULT_BGRA_POOL_SIZE: usize = 4;

static NEXT_BGRA_POOL_ID: AtomicU64 = AtomicU64::new(1);

struct BgraPoolInner {
    pool_id: u64,
    width: u32,
    height: u32,
    textures: Vec<ID3D11Texture2D>,
    // A processor input view retains its texture. Only this generation may own the cache.
    input_views: Arc<BgraInputViews>,
    tracker: Arc<Mutex<SlotTracker>>,
    spill: Mutex<Weak<()>>,
}

struct BgraSlotGuard {
    pool_id: u64,
    slot_index: usize,
    input_views: Weak<BgraInputViews>,
    tracker: Arc<Mutex<SlotTracker>>,
}

impl Drop for BgraSlotGuard {
    fn drop(&mut self) {
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tracker.release(self.slot_index);
    }
}

/// RAII lease to an owned GPU BGRA texture from [`BgraPool`] (or a standalone
/// fallback texture when all pool slots were busy).
///
/// Cloning a `BgraLease` shares ownership of the same slot lease; the underlying
/// pool slot is only returned to [`BgraPool`] once the **last** clone drops.
///
/// Field drop order ensures `texture` releases its COM reference before `slot`
/// marks the pool slot available for reuse.
#[derive(Clone)]
pub struct BgraLease {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    slot: Option<Arc<BgraSlotGuard>>,
    // The one permitted spill remains occupied until the last frame clone drops.
    _spill: Option<Arc<()>>,
}

impl BgraLease {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Pool slot index when backed by [`BgraPool`], or `None` for a standalone fallback texture.
    pub fn slot_index(&self) -> Option<usize> {
        self.slot.as_ref().map(|g| g.slot_index)
    }

    /// Pool generation identifier when backed by [`BgraPool`], or `None` for a fallback texture.
    pub fn pool_id(&self) -> Option<u64> {
        self.slot.as_ref().map(|g| g.pool_id)
    }

    pub(super) fn input_slot(&self) -> Option<(&Weak<BgraInputViews>, usize)> {
        let slot = self.slot.as_ref()?;
        Some((&slot.input_views, slot.slot_index))
    }

    /// Returns `true` if this lease is backed by a pooled slot.
    pub fn is_pooled(&self) -> bool {
        self.slot.is_some()
    }

    /// Returns `true` if this lease dynamically fell back to a standalone texture
    /// because all pool slots were currently in use.
    pub fn is_fallback(&self) -> bool {
        self.slot.is_none()
    }
}

/// Bounded pool of `D3D11_USAGE_DEFAULT` `DXGI_FORMAT_B8G8R8A8_UNORM` textures
/// with non-blocking dynamic fallback when all slots are leased.
pub struct BgraPool {
    capacity: usize,
    inner: Option<BgraPoolInner>,
}

impl Default for BgraPool {
    fn default() -> Self {
        Self::new(DEFAULT_BGRA_POOL_SIZE)
    }
}

impl BgraPool {
    /// Creates an empty pool that lazily allocates `capacity.max(1)` BGRA textures
    /// on the first [`Self::ensure_size`] call.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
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
        self.inner.as_ref().map(|i| (i.width, i.height))
    }

    pub fn in_use_count(&self) -> usize {
        self.inner
            .as_ref()
            .map(|i| {
                i.tracker
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .in_use_count()
            })
            .unwrap_or(0)
    }

    /// Allocates or replaces the pooled BGRA textures if `(width, height)` changed.
    /// Existing [`BgraLease`] instances keep only their own textures and the old
    /// slot tracker alive, without interfering with the new pool.
    pub fn ensure_size(
        &mut self,
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<(), CaptureError> {
        validate_bgra_extent(width, height)?;
        if self
            .inner
            .as_ref()
            .is_some_and(|i| i.width == width && i.height == height)
        {
            return Ok(());
        }
        // Leases own their textures. Do not overlap two generations of idle surfaces.
        self.reset();
        let mut textures = Vec::new();
        crate::memory::try_reserve(&mut textures, self.capacity)?;
        for _ in 0..self.capacity {
            textures.push(create_default_bgra_texture(device, width, height)?);
        }
        self.inner = Some(BgraPoolInner {
            pool_id: NEXT_BGRA_POOL_ID.fetch_add(1, Ordering::Relaxed),
            width,
            height,
            textures,
            input_views: Arc::default(),
            tracker: Arc::new(Mutex::new(SlotTracker::new(self.capacity))),
            spill: Mutex::default(),
        });
        Ok(())
    }

    /// Attempts to lease a free pooled slot without allocating a fallback texture.
    /// Returns `None` if the pool is uninitialized or all slots are currently leased.
    pub fn try_acquire(&self) -> Option<BgraLease> {
        let inner = self.inner.as_ref()?;
        let slot_index = inner
            .tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .acquire()?;
        let texture = inner.textures[slot_index].clone();
        let width = inner.width;
        let height = inner.height;
        Some(BgraLease {
            texture,
            width,
            height,
            _spill: None,
            slot: Some(Arc::new(BgraSlotGuard {
                pool_id: inner.pool_id,
                slot_index,
                input_views: Arc::downgrade(&inner.input_views),
                tracker: inner.tracker.clone(),
            })),
        })
    }

    /// Fall back to at most one standalone surface. Reject a saturated frame
    /// without blocking or allocating another full desktop under memory pressure.
    pub fn acquire(&self, device: &ID3D11Device) -> Result<BgraLease, CaptureError> {
        self.acquire_with_pressure(device, memory::pressure)
    }

    pub(crate) fn acquire_with_pressure(
        &self,
        device: &ID3D11Device,
        pressure: impl FnOnce() -> memory::Pressure,
    ) -> Result<BgraLease, CaptureError> {
        if let Some(lease) = self.try_acquire() {
            return Ok(lease);
        }
        let inner = self
            .inner
            .as_ref()
            .ok_or_else(|| CaptureError::Backend("BgraPool used before ensure_size".into()))?;
        let spill = {
            let mut current = inner.spill.lock().unwrap_or_else(|e| e.into_inner());
            if current.strong_count() != 0 || pressure().is_low() {
                // No allocation was attempted. Wait for a lease on this output only.
                return Err(CaptureError::OutputBusy);
            }
            let token = Arc::new(());
            *current = Arc::downgrade(&token);
            token
        };
        tracing::debug!(
            pool_id = inner.pool_id,
            capacity = self.capacity,
            width = inner.width,
            height = inner.height,
            "BGRA output pool saturated; allocating standalone fallback texture"
        );
        let texture = create_default_bgra_texture(device, inner.width, inner.height)?;
        Ok(BgraLease {
            texture,
            width: inner.width,
            height: inner.height,
            slot: None,
            _spill: Some(spill),
        })
    }

    /// Ensures the pool matches `(width, height)` and immediately acquires a lease
    /// (with non-blocking standalone fallback if saturated).
    pub fn acquire_for_size(
        &mut self,
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<BgraLease, CaptureError> {
        self.ensure_size(device, width, height)?;
        self.acquire(device)
    }

    /// Drops the pool reference so the next frame allocates a fresh generation.
    /// Any already-leased [`BgraLease`] instances stay valid until dropped.
    pub fn reset(&mut self) {
        self.inner = None;
    }
}

pub(crate) fn validate_bgra_extent(width: u32, height: u32) -> Result<(), CaptureError> {
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return Err(CaptureError::Backend(format!(
            "invalid BGRA texture dimensions: {width}x{height}"
        )));
    }
    Ok(())
}

pub(crate) fn create_default_bgra_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, CaptureError> {
    validate_bgra_extent(width, height)?;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        // D3D11 CreateVideoProcessorInputView accepts BindFlags=0 for DEFAULT BGRA textures.
        BindFlags: 0,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: desc is valid and texture out-pointer is live for this call.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture
        .ok_or_else(|| CaptureError::Backend("CreateTexture2D(BGRA) returned null texture".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{device::warp_device_for_tests, GpuCapturedFrame};
    use windows::{core::Interface, Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION_IDENTITY};

    #[test]
    fn bgra_slot_tracker_forbids_reuse_until_released() {
        let mut tracker = SlotTracker::new(DEFAULT_BGRA_POOL_SIZE);
        assert_eq!(tracker.in_use_count(), 0);
        let slots: Vec<usize> = (0..DEFAULT_BGRA_POOL_SIZE)
            .map(|_| tracker.acquire().unwrap())
            .collect();
        assert_eq!(slots, vec![0, 1, 2, 3]);
        assert_eq!(tracker.in_use_count(), DEFAULT_BGRA_POOL_SIZE);
        assert!(tracker.acquire().is_none());

        tracker.release(2);
        assert_eq!(tracker.in_use_count(), DEFAULT_BGRA_POOL_SIZE - 1);
        assert_eq!(tracker.acquire(), Some(2));
        assert!(tracker.acquire().is_none());

        for idx in slots {
            tracker.release(idx);
        }
        assert_eq!(tracker.in_use_count(), 0);
    }

    #[test]
    fn bgra_slot_tracker_cycles_round_robin_on_repeated_acquire_release() {
        let mut tracker = SlotTracker::new(DEFAULT_BGRA_POOL_SIZE);
        let mut observed = Vec::new();
        for _ in 0..DEFAULT_BGRA_POOL_SIZE + 1 {
            let slot = tracker.acquire().unwrap();
            observed.push(slot);
            tracker.release(slot);
        }
        assert_eq!(observed, vec![0, 1, 2, 3, 0]);
    }

    #[test]
    fn bgra_pool_leases_reuses_falls_back_and_survives_pool_drop() {
        let Some(gpu) = warp_device_for_tests(false) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };

        let mut pool = BgraPool::default();
        assert_eq!(pool.capacity(), DEFAULT_BGRA_POOL_SIZE);
        assert!(pool.try_acquire().is_none());
        assert!(pool.acquire(gpu.device()).is_err());

        // BGRA supports odd dimensions (unlike NV12).
        pool.ensure_size(gpu.device(), 129, 73).unwrap();
        assert_eq!(pool.dimensions(), Some((129, 73)));
        let first_pool_id = pool.pool_id().unwrap();

        // Lease all pooled slots and verify distinct slot indices + COM texture pointers.
        let mut leases = Vec::new();
        for expected_slot in 0..DEFAULT_BGRA_POOL_SIZE {
            let lease = pool.acquire(gpu.device()).unwrap();
            assert!(lease.is_pooled());
            assert!(!lease.is_fallback());
            assert_eq!(lease.slot_index(), Some(expected_slot));
            assert_eq!(lease.pool_id(), Some(first_pool_id));
            assert_eq!((lease.width(), lease.height()), (129, 73));
            leases.push(lease);
        }
        assert_eq!(pool.in_use_count(), DEFAULT_BGRA_POOL_SIZE);
        assert!(pool.try_acquire().is_none());

        let ptrs: Vec<*mut std::ffi::c_void> =
            leases.iter().map(|l| l.texture().as_raw()).collect();
        for (i, a) in ptrs.iter().enumerate() {
            for (j, b) in ptrs.iter().enumerate() {
                if i != j {
                    assert_ne!(a, b, "distinct pool slots must not alias textures");
                }
            }
        }

        // A low budget suppresses the spill, but is not a failed allocation.
        let acquire = |level| pool.acquire_with_pressure(gpu.device(), || level);
        for level in [memory::Pressure::Low, memory::Pressure::Critical] {
            assert!(matches!(acquire(level), Err(CaptureError::OutputBusy)));
        }
        let fallback = acquire(memory::Pressure::Normal).unwrap();
        assert!(fallback.is_fallback());
        assert!(!fallback.is_pooled());
        assert_eq!(fallback.slot_index(), None);
        assert_eq!(fallback.pool_id(), None);
        assert_eq!(pool.in_use_count(), DEFAULT_BGRA_POOL_SIZE);
        assert!(!ptrs.contains(&fallback.texture().as_raw()));
        let queued = fallback.clone();
        drop(fallback);
        assert!(matches!(
            acquire(memory::Pressure::Normal),
            Err(CaptureError::OutputBusy)
        ));
        drop(queued);
        assert!(acquire(memory::Pressure::Normal).unwrap().is_fallback());
        assert_eq!(pool.in_use_count(), DEFAULT_BGRA_POOL_SIZE);

        // Cloned lease (e.g. cloned GpuCapturedFrame) keeps the slot busy until ALL clones drop.
        let leased_slot1_ptr = leases[1].texture().as_raw();
        let frame = GpuCapturedFrame::from_lease(
            0,
            1,
            1,
            DXGI_MODE_ROTATION_IDENTITY,
            gpu.adapter_luid(),
            leases.remove(1),
        );
        let frame_clone = frame.clone();
        drop(frame);
        assert_eq!(
            pool.in_use_count(),
            DEFAULT_BGRA_POOL_SIZE,
            "slot must remain leased while a frame clone is still alive"
        );
        assert!(pool.try_acquire().is_none());

        // Dropping the last clone returns slot 1 for reuse with the exact same texture.
        drop(frame_clone);
        assert_eq!(pool.in_use_count(), DEFAULT_BGRA_POOL_SIZE - 1);
        let reused = acquire(memory::Pressure::Low).unwrap();
        assert!(reused.is_pooled());
        assert_eq!(reused.slot_index(), Some(1));
        assert_eq!(reused.texture().as_raw(), leased_slot1_ptr);
        assert_eq!(pool.in_use_count(), DEFAULT_BGRA_POOL_SIZE);

        // Even a frame still in flight must not retain the old generation's view cache.
        let (old_views, _) = reused.input_slot().unwrap();
        assert!(old_views.upgrade().is_some());
        pool.ensure_size(gpu.device(), 160, 90).unwrap();
        assert!(old_views.upgrade().is_none());
        assert_eq!(reused.pool_id(), Some(first_pool_id));
        let second_pool_id = pool.pool_id().unwrap();
        assert_ne!(second_pool_id, first_pool_id);
        assert_eq!(pool.in_use_count(), 0);
        let new_lease = pool.acquire(gpu.device()).unwrap();
        assert_eq!(new_lease.pool_id(), Some(second_pool_id));
        assert_eq!(pool.in_use_count(), 1);

        // Dropping old leases must NOT touch the new pool's slot tracker.
        drop(reused);
        drop(leases);
        assert_eq!(pool.in_use_count(), 1);

        // Dropping the pool itself while a lease is still held must be completely safe.
        drop(pool);
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        assert!(new_lease.input_slot().unwrap().0.upgrade().is_none());
        // SAFETY: The lease owns a COM reference to its texture after pool drop.
        unsafe { new_lease.texture().GetDesc(&mut desc) };
        assert_eq!((desc.Width, desc.Height), (160, 90));
        drop(new_lease);
    }
}
