//! Suspend only drag-to-edge docking, not pulling a maximized window out of
//! its monitor, vertical resizing, keyboard shortcuts or the user's profile.
use super::scope;
#[cfg(test)]
use crate::tests::desktop::{dock_moving, set_dock_moving};
#[cfg(not(test))]
use windows::Win32::{
    Foundation::BOOL,
    UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETDOCKMOVING, SPI_GETWINARRANGING, SPI_SETDOCKMOVING,
    },
};

#[cfg(not(test))]
fn dock_moving() -> windows::core::Result<bool> {
    for action in [SPI_GETWINARRANGING, SPI_GETDOCKMOVING] {
        let mut enabled = BOOL::default();
        // SAFETY: Both queries write one BOOL and retain no pointer.
        unsafe {
            SystemParametersInfoW(
                action,
                0,
                Some((&raw mut enabled).cast()),
                Default::default(),
            )?;
        }
        if !enabled.as_bool() {
            return Ok(false);
        }
    }
    Ok(true)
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

#[derive(Debug, Default)]
pub(super) enum EdgeSnap {
    #[default]
    Idle,
    Armed,
    Paused,
}

impl EdgeSnap {
    pub(super) fn arm(&mut self) {
        if matches!(self, Self::Idle) {
            *self = Self::Armed;
        }
    }

    // The press has reached Windows. Wait for movement so plain clicks never
    // touch system parameters. Do not query Windows on subsequent samples.
    pub(super) fn before_motion(&mut self) {
        if !matches!(self, Self::Armed) {
            return;
        }
        *self = Self::Idle;
        if !scope::active_desktop_allowed(false) {
            return;
        }
        match dock_moving() {
            Ok(false) => (),
            Ok(true) => match set_dock_moving(false) {
                Ok(()) => *self = Self::Paused,
                Err(error) => tracing::warn!(%error, "Cannot suspend window edge docking"),
            },
            Err(error) => tracing::warn!(%error, "Cannot query window edge docking"),
        }
    }
}

impl Drop for EdgeSnap {
    fn drop(&mut self) {
        if matches!(self, Self::Paused) {
            if let Err(error) = set_dock_moving(true) {
                tracing::warn!(%error, "Cannot restore window edge docking");
            }
        }
    }
}
