//! Suspend only drag-to-edge docking, not pulling a maximized window out of
//! its monitor, vertical resizing, keyboard shortcuts or the user's profile.
use super::scope;
#[cfg(test)]
use crate::tests::desktop::{dock_moving, set_dock_moving};
#[cfg(not(test))]
use windows::Win32::{
    Foundation::BOOL,
    UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETDOCKMOVING, SPI_SETDOCKMOVING},
};

#[cfg(not(test))]
fn dock_moving() -> windows::core::Result<bool> {
    // Save the individual flag we change, not its conjunction with the master
    // switch. The two settings can differ and must be restored independently.
    let mut enabled = BOOL::default();
    // SAFETY: The query writes one BOOL and retains no pointer.
    unsafe {
        SystemParametersInfoW(
            SPI_GETDOCKMOVING,
            0,
            Some((&raw mut enabled).cast()),
            Default::default(),
        )?;
    }
    Ok(enabled.as_bool())
}

#[cfg(not(test))]
fn set_dock_moving(enabled: bool) -> windows::core::Result<()> {
    // Windows 11 (22621) reads uiParam even though the API documents pvParam.
    // Zero uiParam silently leaves docking off on restore. Pass the same BOOL
    // in both slots without persisting or broadcasting a settings change.
    let value = enabled.then_some(std::ptr::without_provenance_mut(1));
    // SAFETY: SPI_SETDOCKMOVING consumes a BOOL by value, not a pointer to one.
    unsafe {
        SystemParametersInfoW(
            SPI_SETDOCKMOVING,
            u32::from(enabled),
            value,
            Default::default(),
        )
    }
}

// A successful SPI call need not have changed the live value. Correct a
// confirmed mismatch once, never spin or broadcast a settings change.
fn verify_write(enabled: bool) -> windows::core::Result<()> {
    if dock_moving()? != enabled {
        set_dock_moving(enabled)?;
        if dock_moving()? != enabled {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "Windows ignored the edge docking change",
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
pub(super) struct EdgeSnap {
    check_first_motion: bool,
    restore: bool,
}

impl EdgeSnap {
    // Windows can latch docking as soon as a caption starts moving, before the
    // next remote motion arrives. Hold the override through the matching UP.
    pub(super) fn before_press() -> Self {
        if !scope::active_desktop_allowed(false) {
            return Self::default();
        }
        let mut guard = Self {
            check_first_motion: true,
            restore: false,
        };
        if let Err(error) = guard.suspend(true) {
            tracing::warn!(%error, "Cannot suspend window edge docking before press");
        }
        guard
    }

    fn suspend(&mut self, refresh: bool) -> windows::core::Result<()> {
        let enabled = dock_moving()?;
        // Reassert even an initially disabled value without ever turning it on.
        if enabled || refresh {
            set_dock_moving(false)?;
            // A failed read-back must not lose the obligation to restore.
            self.restore |= enabled;
            verify_write(false)?;
        }
        Ok(())
    }

    pub(super) fn before_motion(&mut self) {
        // Catch a settings refresh or a failed initial query before the first
        // injected move. Subsequent samples do not call SystemParametersInfo.
        if std::mem::take(&mut self.check_first_motion) && scope::active_desktop_allowed(false) {
            if let Err(error) = self.suspend(false) {
                tracing::warn!(%error, "Cannot suspend window edge docking before motion");
            }
        }
    }
}

impl Drop for EdgeSnap {
    fn drop(&mut self) {
        if self.restore {
            if let Err(error) = set_dock_moving(true).and_then(|()| verify_write(true)) {
                tracing::warn!(%error, "Cannot restore window edge docking");
            }
        }
    }
}
