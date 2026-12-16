//! Checked CCD snapshots. Always use the non-virtual-mode-aware index layout.
use crate::{display, CaptureError};
use std::collections::HashMap;
use windows::Win32::{
    Devices::Display::*,
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID},
    Graphics::Gdi::{DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_PATH_MODE_IDX_INVALID},
};

pub(super) type Path = DISPLAYCONFIG_PATH_INFO;
pub(super) type Endpoint = (i32, u32, u32);
type Result<T> = std::result::Result<T, CaptureError>;

pub(super) fn source(p: &Path) -> Endpoint {
    let s = p.sourceInfo;
    (s.adapterId.HighPart, s.adapterId.LowPart, s.id)
}
pub(super) fn target(p: &Path) -> Endpoint {
    let t = p.targetInfo;
    (t.adapterId.HighPart, t.adapterId.LowPart, t.id)
}

// Adapter LUIDs, CCD target numbers and DXGI names are enumeration-local.
// Never infer a connector's identity from path priority or the target number.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Connector {
    pub device: String,
    pub instance: u32,
    pub technology: i32,
    pub edid: (u16, u16),
}

pub(super) fn connector(p: &Path) -> Result<Connector> {
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: header::<DISPLAYCONFIG_TARGET_DEVICE_NAME>(
            DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            p.targetInfo.adapterId,
            p.targetInfo.id,
        ),
        ..Default::default()
    };
    // SAFETY: The initialized header describes the complete writable packet.
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0 {
        return Err(CaptureError::DisplayModeChanged);
    }
    let device = display::wide(&name.monitorDevicePath);
    if device.is_empty() || !name.monitorDevicePath.contains(&0) {
        return Err(CaptureError::DisplayModeChanged);
    }
    Ok(Connector {
        device: device.to_ascii_lowercase(),
        instance: name.connectorInstance,
        technology: name.outputTechnology.0,
        edid: (name.edidManufactureId, name.edidProductCodeId),
    })
}

pub(super) fn device_instance(node: u32) -> Result<String> {
    use windows::Win32::Devices::DeviceAndDriverInstallation::{CM_Get_Device_IDW, CR_SUCCESS};
    let mut id = [0u16; 200];
    // SAFETY: The device node is from SetupAPI. The binding passes the buffer length.
    if unsafe { CM_Get_Device_IDW(node, &mut id, 0) } != CR_SUCCESS
        || id[0] == 0
        || !id.contains(&0)
    {
        return Err(CaptureError::DisplayModeChanged);
    }
    Ok(display::wide(&id).to_ascii_lowercase())
}

fn header<T>(
    kind: DISPLAYCONFIG_DEVICE_INFO_TYPE,
    adapter: LUID,
    id: u32,
) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: size_of::<T>() as u32,
        adapterId: adapter,
        id,
    }
}
pub(super) fn source_name(p: &Path) -> Result<String> {
    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: header::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            p.sourceInfo.adapterId,
            p.sourceInfo.id,
        ),
        ..Default::default()
    };
    // SAFETY: header is the initial field and describes this complete packet.
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0 {
        return Err(CaptureError::DisplayModeChanged);
    }
    let value = display::wide(&name.viewGdiDeviceName);
    if value.is_empty() {
        return Err(CaptureError::DisplayModeChanged);
    }
    Ok(value)
}

pub(super) fn adapter_node(adapter: LUID) -> Result<u32> {
    let mut name = DISPLAYCONFIG_ADAPTER_NAME {
        header: header::<DISPLAYCONFIG_ADAPTER_NAME>(
            DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            adapter,
            0,
        ),
        ..Default::default()
    };
    // SAFETY: the output packet is sized for the adapter interface name.
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0 {
        return Err(CaptureError::DisplayModeChanged);
    }
    display::interface_node(&name.adapterDevicePath)
}

pub(super) fn active_targets() -> Result<HashMap<String, Vec<Endpoint>>> {
    let config = Config::query(QDC_ONLY_ACTIVE_PATHS)?;
    let mut out = HashMap::<String, Vec<Endpoint>>::new();
    for path in &config.paths {
        out.entry(source_name(path)?)
            .or_default()
            .push(target(path));
    }
    for targets in out.values_mut() {
        targets.sort_unstable();
    }
    Ok(out)
}

#[derive(Clone, Default)]
pub(super) struct Config {
    pub paths: Vec<Path>,
    pub modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Placement {
    pub source: Endpoint,
    pub target: Endpoint,
    pub mode: DISPLAYCONFIG_SOURCE_MODE,
    rotation: i32,
    scaling: i32,
    pub refresh: (u32, u32),
    scanline: DISPLAYCONFIG_SCANLINE_ORDERING,
    technology: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY,
    available: bool,
    signal: Option<Signal>,
}

// Compare fields, never padding or indices local to a single CCD query.
#[derive(Debug, PartialEq, Eq)]
struct Signal {
    pixel_rate: u64,
    horizontal: DISPLAYCONFIG_RATIONAL,
    vertical: DISPLAYCONFIG_RATIONAL,
    active: DISPLAYCONFIG_2DREGION,
    total: DISPLAYCONFIG_2DREGION,
    standard: u32,
    scanline: DISPLAYCONFIG_SCANLINE_ORDERING,
}

impl Config {
    pub fn query(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<Self> {
        for _ in 0..3 {
            let (mut np, mut nm) = (0, 0);
            // SAFETY: Counts are initialized outputs. Bound allocations even on driver errors.
            let rc = unsafe { GetDisplayConfigBufferSizes(flags, &mut np, &mut nm) };
            if rc != ERROR_SUCCESS || np > 16384 || nm > 32768 {
                return Err(CaptureError::Backend(format!(
                    "display configuration size failed ({})",
                    rc.0
                )));
            }
            if np == 0 {
                return Ok(Self::default());
            }
            nm = nm.max(1);
            let mut paths = vec![Path::default(); np as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
            // SAFETY: Both vectors have the advertised length. These queries take no topology ID.
            let rc = unsafe {
                QueryDisplayConfig(
                    flags,
                    &mut np,
                    paths.as_mut_ptr(),
                    &mut nm,
                    modes.as_mut_ptr(),
                    None,
                )
            };
            if rc == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            if rc != ERROR_SUCCESS {
                return Err(CaptureError::Backend(format!(
                    "display configuration query failed ({})",
                    rc.0
                )));
            }
            paths.truncate(np as usize);
            modes.truncate(nm as usize);
            return Ok(Self { paths, modes });
        }
        Err(CaptureError::DisplayModeChanged)
    }

    pub fn active(&self) -> impl Iterator<Item = &Path> {
        self.paths
            .iter()
            .filter(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0)
    }

    pub fn placements(&self) -> Result<Vec<Placement>> {
        self.planned_placements(None)
    }

    // Only a newly requested virtual target may have no resolved timing.
    pub fn planned_placements(&self, added: Option<Endpoint>) -> Result<Vec<Placement>> {
        let mut placements = Vec::new();
        for path in self.active() {
            // SAFETY: All our queries omit QDC_VIRTUAL_MODE_AWARE, so these are full mode indices.
            let index = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
            let mode = self
                .modes
                .get(index as usize)
                .filter(|m| {
                    m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                        && m.id == path.sourceInfo.id
                        && m.adapterId == path.sourceInfo.adapterId
                })
                .ok_or(CaptureError::DisplayModeChanged)?;
            let t = path.targetInfo;
            // SAFETY: The target uses the same non-virtual index layout as the source.
            let index = unsafe { t.Anonymous.modeInfoIdx };
            let signal =
                if index == DISPLAYCONFIG_PATH_MODE_IDX_INVALID && added == Some(target(path)) {
                    None
                } else {
                    let mode = self
                        .modes
                        .get(index as usize)
                        .filter(|m| {
                            m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET
                                && m.id == t.id
                                && m.adapterId == t.adapterId
                        })
                        .ok_or(CaptureError::DisplayModeChanged)?;
                    // SAFETY: The tag selects targetMode. videoStandard covers all 32
                    // bits of the union, including the additional signal information.
                    let s = unsafe { mode.Anonymous.targetMode.targetVideoSignalInfo };
                    Some(Signal {
                        pixel_rate: s.pixelRate,
                        horizontal: s.hSyncFreq,
                        vertical: s.vSyncFreq,
                        active: s.activeSize,
                        total: s.totalSize,
                        standard: unsafe { s.Anonymous.videoStandard },
                        scanline: s.scanLineOrdering,
                    })
                };
            placements.push(Placement {
                source: source(path),
                target: target(path),
                // SAFETY: The discriminator, ID and adapter were validated above.
                mode: unsafe { mode.Anonymous.sourceMode },
                rotation: t.rotation.0,
                scaling: t.scaling.0,
                refresh: (t.refreshRate.Numerator, t.refreshRate.Denominator),
                scanline: t.scanLineOrdering,
                technology: t.outputTechnology,
                available: t.targetAvailable.as_bool(),
                signal,
            });
        }
        // QueryDisplayConfig returns paths in display priority order.
        Ok(placements)
    }

    pub fn vacant(&self, path: &Path) -> bool {
        path.flags & DISPLAYCONFIG_PATH_ACTIVE == 0
            && path.targetInfo.targetAvailable.as_bool()
            && !self
                .active()
                .any(|a| target(a) == target(path) || source(a) == source(path))
    }

    pub fn extend(&self, mut path: Path, width: u32, height: u32, hz: u32) -> Result<Self> {
        if !self.vacant(&path) {
            return Err(CaptureError::DisplayModeChanged);
        }
        let mut next = self.clone();
        next.paths
            .retain(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0);
        let mut x = 0i64;
        for old in self.placements()? {
            x = x.max(i64::from(old.mode.position.x) + i64::from(old.mode.width));
        }
        if x + i64::from(width) > i64::from(i32::MAX) {
            return Err(CaptureError::DisplayModeChanged);
        }
        path.flags = DISPLAYCONFIG_PATH_ACTIVE;
        path.sourceInfo.Anonymous.modeInfoIdx = next.modes.len() as u32;
        path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        path.targetInfo.rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
        path.targetInfo.scaling = DISPLAYCONFIG_SCALING_PREFERRED;
        path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
            Numerator: hz,
            Denominator: 1,
        };
        path.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
        let mode = DISPLAYCONFIG_SOURCE_MODE {
            width,
            height,
            pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
            position: windows::Win32::Foundation::POINTL { x: x as i32, y: 0 },
        };
        next.modes.push(DISPLAYCONFIG_MODE_INFO {
            infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
            id: path.sourceInfo.id,
            adapterId: path.sourceInfo.adapterId,
            Anonymous: DISPLAYCONFIG_MODE_INFO_0 { sourceMode: mode },
        });
        next.paths.push(path);
        Ok(next)
    }

    pub fn without(&self, id: Endpoint) -> Result<Self> {
        let mut next = self.clone();
        next.paths
            .retain(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0 && target(p) != id);
        if next.paths.len() + 1 != self.active().count() {
            return Err(CaptureError::DisplayModeChanged);
        }
        if next.paths.is_empty() {
            return Err(CaptureError::NoActiveOutputs);
        }
        self.compact(next)
    }

    pub fn resize(&self, id: Endpoint, width: u32, height: u32, hz: u32) -> Result<Self> {
        let layout = self.placements()?;
        let selected = layout
            .iter()
            .find(|p| p.target == id)
            .ok_or(CaptureError::DisplayModeChanged)?;
        if layout
            .iter()
            .filter(|p| p.source == selected.source)
            .count()
            != 1
        {
            return Err(CaptureError::DisplayModeChanged);
        }
        let mut next = self.clone();
        next.paths
            .retain(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0);
        let path = next
            .paths
            .iter_mut()
            .find(|p| target(p) == id)
            .ok_or(CaptureError::DisplayModeChanged)?;
        path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
            Numerator: hz,
            Denominator: 1,
        };
        let mut next = self.compact(next)?;
        let mode = next
            .modes
            .iter_mut()
            .find(|m| {
                m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                    && (m.adapterId.HighPart, m.adapterId.LowPart, m.id) == selected.source
            })
            .ok_or(CaptureError::DisplayModeChanged)?;
        mode.Anonymous.sourceMode = DISPLAYCONFIG_SOURCE_MODE {
            width,
            height,
            ..selected.mode
        };
        Ok(next)
    }

    fn compact(&self, mut next: Self) -> Result<Self> {
        // Compact both mode tables, preserving shared source indices for clone groups.
        next.modes.clear();
        let mut remap = HashMap::new();
        for p in &mut next.paths {
            // SAFETY: This is the same non-virtual-mode-aware representation as in placements().
            for idx in unsafe {
                [
                    &mut p.sourceInfo.Anonymous.modeInfoIdx,
                    &mut p.targetInfo.Anonymous.modeInfoIdx,
                ]
            } {
                if *idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID {
                    continue;
                }
                let old = self
                    .modes
                    .get(*idx as usize)
                    .ok_or(CaptureError::DisplayModeChanged)?;
                *idx = *remap.entry(*idx).or_insert_with(|| {
                    next.modes.push(*old);
                    next.modes.len() as u32 - 1
                });
            }
        }
        Ok(next)
    }

    pub fn validate(&self) -> Result<()> {
        self.submit(SDC_VALIDATE)
    }

    pub fn validate_pending(&self) -> Result<()> {
        self.submit(SDC_VALIDATE | SDC_ALLOW_CHANGES)
    }

    pub fn preview_allow_changes(&self, pending: Endpoint) -> Result<()> {
        let layout = self.planned_placements(Some(pending))?;
        if !layout
            .iter()
            .any(|p| p.target == pending && p.signal.is_none())
        {
            return Err(CaptureError::DisplayModeChanged);
        }
        self.set(SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_APPLY | SDC_ALLOW_CHANGES)
    }

    pub fn preview(&self) -> Result<()> {
        self.submit(SDC_APPLY)
    }

    pub fn persist(&self) -> Result<()> {
        self.submit(SDC_APPLY | SDC_SAVE_TO_DATABASE)
    }

    fn submit(&self, operation: SET_DISPLAY_CONFIG_FLAGS) -> Result<()> {
        self.set(submission_flags(operation)?)
    }

    fn set(&self, flags: SET_DISPLAY_CONFIG_FLAGS) -> Result<()> {
        if self.paths.is_empty() {
            return Err(CaptureError::NoActiveOutputs);
        }
        // SAFETY: The immutable arrays and their referenced mode indices are from a checked plan.
        let rc = unsafe { SetDisplayConfig(Some(&self.paths), Some(&self.modes), flags) };
        if rc != 0 {
            let operation = if flags.contains(SDC_APPLY) {
                "apply"
            } else {
                "validation"
            };
            return Err(CaptureError::Backend(format!(
                "display {operation} failed ({rc})"
            )));
        }
        Ok(())
    }
}

fn submission_flags(operation: SET_DISPLAY_CONFIG_FLAGS) -> Result<SET_DISPLAY_CONFIG_FLAGS> {
    // The pending timing preview is the only exception and has its own entry point.
    if operation.contains(SDC_ALLOW_CHANGES) && operation != (SDC_VALIDATE | SDC_ALLOW_CHANGES) {
        return Err(CaptureError::DisplayModeChanged);
    }
    Ok(SDC_USE_SUPPLIED_DISPLAY_CONFIG | operation)
}

#[test]
fn apply_and_save_cannot_relax_supplied_modes() {
    assert!(submission_flags(SDC_VALIDATE | SDC_ALLOW_CHANGES).is_ok());
    for operation in [SDC_APPLY, SDC_APPLY | SDC_SAVE_TO_DATABASE] {
        assert_eq!(
            submission_flags(operation).unwrap(),
            SDC_USE_SUPPLIED_DISPLAY_CONFIG | operation
        );
        assert!(submission_flags(operation | SDC_ALLOW_CHANGES).is_err());
    }
}
