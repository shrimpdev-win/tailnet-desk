//! Checked CCD snapshots. Always use the non-virtual-mode-aware index layout.
use crate::{display, CaptureError};
use std::{collections::HashMap, fmt::Debug};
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

pub(super) fn preferred_mode(path: &Path) -> Option<DISPLAYCONFIG_TARGET_PREFERRED_MODE> {
    let target = path.targetInfo;
    let mut mode = DISPLAYCONFIG_TARGET_PREFERRED_MODE {
        header: header::<DISPLAYCONFIG_TARGET_PREFERRED_MODE>(
            DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
            target.adapterId,
            target.id,
        ),
        ..Default::default()
    };
    // SAFETY: The header is the first field and gives the size of the whole writable packet.
    (unsafe { DisplayConfigGetDeviceInfo(&mut mode.header) } == 0).then_some(mode)
}

/// The monitors that show this output, or `None` if Windows does not tell right now.
pub(super) fn monitors_on(device_name: &str) -> Option<String> {
    let config = Config::query(QDC_ONLY_ACTIVE_PATHS).ok()?;
    let mut found = Vec::new();
    for path in config.active() {
        if source_name(path).ok()?.eq_ignore_ascii_case(device_name) {
            found.push(connector(path).ok()?.device);
        }
    }
    found.sort_unstable();
    (!found.is_empty()).then(|| found.join("|"))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

// The ordered layout can outlive both ends of a CCD path. Keep the mode and
// timings, never a LUID, a source/target number, or a mode-table index.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StableMode {
    size: (u32, u32),
    position: (i32, i32),
    format: i32,
    rotation: i32,
    scaling: i32,
    refresh: (u32, u32),
    scanline: i32,
    technology: i32,
    pixel_rate: u64,
    horizontal: (u32, u32),
    vertical: (u32, u32),
    active: (u32, u32),
    total: (u32, u32),
    standard: u32,
    signal_scanline: i32,
}

impl Placement {
    pub(super) fn stable_mode(&self) -> Option<StableMode> {
        // Equivalent fractions can be reported differently after a restart.
        // Keep unspecified signal frequencies as-is; never round to whole Hz.
        fn rate(n: u32, d: u32) -> (u32, u32) {
            if d == 0 {
                return (n, d);
            }
            let (mut a, mut b) = (n, d);
            while b != 0 {
                (a, b) = (b, a % b);
            }
            (n / a, d / a)
        }

        let signal = self.signal?;
        let pos = self.mode.position;
        let freq = |r: DISPLAYCONFIG_RATIONAL| rate(r.Numerator, r.Denominator);
        (self.available && self.refresh.0 != 0 && self.refresh.1 != 0).then(|| StableMode {
            size: (self.mode.width, self.mode.height),
            position: (pos.x, pos.y),
            format: self.mode.pixelFormat.0,
            rotation: self.rotation,
            scaling: self.scaling,
            refresh: rate(self.refresh.0, self.refresh.1),
            scanline: self.scanline.0,
            technology: self.technology.0,
            pixel_rate: signal.pixel_rate,
            horizontal: freq(signal.horizontal),
            vertical: freq(signal.vertical),
            active: (signal.active.cx, signal.active.cy),
            total: (signal.total.cx, signal.total.cy),
            standard: signal.standard,
            signal_scanline: signal.scanline.0,
        })
    }

    pub(super) fn matches_signal(&self, signal: DISPLAYCONFIG_VIDEO_SIGNAL_INFO) -> bool {
        let preferred = Self {
            signal: Some(Signal::from(signal)),
            ..*self
        };
        self.stable_mode()
            .is_some_and(|live| preferred.stable_mode() == Some(live))
    }

    /// Whether the user would see the same resolution, position, rotation and rate.
    pub fn same_setting(&self, other: &Self) -> bool {
        (self.mode, self.rotation, self.refresh) == (other.mode, other.rotation, other.refresh)
    }

    /// Whether the database has this active screen exactly as it is.
    pub fn is_stored_as(&self, stored: &Self) -> bool {
        self.as_in_database(stored) == *stored
    }

    /// Only for a newly identified secondary that will be removed, not saved.
    /// On hotplug MttVDD can report identity for a smaller source while Windows
    /// records aspect-fit for the same signal. Every surviving path stays strict.
    pub(super) fn matches_for_detach(&self, stored: &Self) -> bool {
        let mut live = self.as_in_database(stored);
        if live.scaling == DISPLAYCONFIG_SCALING_IDENTITY.0
            && stored.scaling == DISPLAYCONFIG_SCALING_ASPECTRATIOCENTEREDMAX.0
            && live.rotation == DISPLAYCONFIG_ROTATION_IDENTITY.0
            && live.signal.is_some_and(|signal| {
                live.mode.width <= signal.active.cx && live.mode.height <= signal.active.cy
            })
        {
            live.scaling = stored.scaling;
        }
        live == *stored
    }

    // Writes what is the same in both in the way of the database. It keeps no total size of
    // the signal, and it keeps the scaling for a screen that needs none right now.
    fn as_in_database(&self, stored: &Self) -> Self {
        let same_rate = |a: (u32, u32), b: (u32, u32)| {
            a.1 != 0
                && b.1 != 0
                && u64::from(a.0) * u64::from(b.1) == u64::from(b.0) * u64::from(a.1)
        };
        let ratio = |r: DISPLAYCONFIG_RATIONAL| (r.Numerator, r.Denominator);
        let mut now = *self;
        if same_rate(now.refresh, stored.refresh) {
            now.refresh = stored.refresh;
        }
        if let (Some(a), Some(b)) = (&mut now.signal, &stored.signal) {
            if same_rate(ratio(a.vertical), ratio(b.vertical)) {
                a.vertical = b.vertical;
            }
            if b.total == DISPLAYCONFIG_2DREGION::default() {
                a.total = b.total;
            }
            let turned = [
                DISPLAYCONFIG_ROTATION_ROTATE90,
                DISPLAYCONFIG_ROTATION_ROTATE270,
            ]
            .contains(&DISPLAYCONFIG_ROTATION(now.rotation));
            let size = if turned {
                (now.mode.height, now.mode.width)
            } else {
                (now.mode.width, now.mode.height)
            };
            if now.scaling == DISPLAYCONFIG_SCALING_IDENTITY.0
                && a.active == b.active
                && (a.active.cx, a.active.cy) == size
            {
                now.scaling = stored.scaling;
            }
        }
        now
    }

    /// The first field that is not as in the database, for the log.
    pub fn difference(&self, stored: &Self) -> Option<String> {
        let now = self.as_in_database(stored);
        let fields: [(&str, &dyn Debug, &dyn Debug); 10] = [
            ("source", &now.source, &stored.source),
            ("target", &now.target, &stored.target),
            ("mode", &now.mode, &stored.mode),
            ("rotation", &now.rotation, &stored.rotation),
            ("scaling", &now.scaling, &stored.scaling),
            ("refresh", &now.refresh, &stored.refresh),
            ("scanline", &now.scanline, &stored.scanline),
            ("technology", &now.technology, &stored.technology),
            ("available", &now.available, &stored.available),
            ("signal", &now.signal, &stored.signal),
        ];
        fields.iter().find_map(|(name, now, stored)| {
            let (now, stored) = (format!("{now:?}"), format!("{stored:?}"));
            (now != stored).then(|| format!("{name} {now}, stored {stored}"))
        })
    }
}

// Compare fields, never padding or indices local to a single CCD query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Signal {
    pixel_rate: u64,
    horizontal: DISPLAYCONFIG_RATIONAL,
    vertical: DISPLAYCONFIG_RATIONAL,
    active: DISPLAYCONFIG_2DREGION,
    total: DISPLAYCONFIG_2DREGION,
    standard: u32,
    scanline: DISPLAYCONFIG_SCANLINE_ORDERING,
}

impl From<DISPLAYCONFIG_VIDEO_SIGNAL_INFO> for Signal {
    fn from(s: DISPLAYCONFIG_VIDEO_SIGNAL_INFO) -> Self {
        Self {
            pixel_rate: s.pixelRate,
            horizontal: s.hSyncFreq,
            vertical: s.vSyncFreq,
            active: s.activeSize,
            total: s.totalSize,
            // SAFETY: videoStandard covers all 32 bits, including additional signal information.
            standard: unsafe { s.Anonymous.videoStandard },
            scanline: s.scanLineOrdering,
        }
    }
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
            // Only a query for the stored layout has a topology ID, and it fails without one.
            let mut topology = DISPLAYCONFIG_TOPOLOGY_ID::default();
            let topology = (flags == QDC_DATABASE_CURRENT).then_some(&raw mut topology);
            // SAFETY: Both vectors have the advertised length, and `topology` outlives the call.
            let rc = unsafe {
                QueryDisplayConfig(
                    flags,
                    &mut np,
                    paths.as_mut_ptr(),
                    &mut nm,
                    modes.as_mut_ptr(),
                    topology,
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
                    // SAFETY: The checked tag selects targetMode.
                    let s = unsafe { mode.Anonymous.targetMode.targetVideoSignalInfo };
                    Some(Signal::from(s))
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

    /// Takes over what `live` has for one screen. The source must be the same, so the
    /// indices stay, also those of a clone group.
    pub fn adopt(&mut self, live: &Self, id: Endpoint) -> Result<()> {
        let find = |config: &Self| {
            config
                .paths
                .iter()
                .position(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0 && target(p) == id)
                .ok_or(CaptureError::DisplayModeChanged)
        };
        let from = live.paths[find(live)?];
        let index = find(self)?;
        let to = &mut self.paths[index];
        if source(&from) != source(to) {
            return Err(CaptureError::DisplayModeChanged);
        }
        // SAFETY: This is the same non-virtual-mode-aware representation as in placements().
        let pairs = unsafe {
            [
                (
                    from.sourceInfo.Anonymous.modeInfoIdx,
                    to.sourceInfo.Anonymous.modeInfoIdx,
                ),
                (
                    from.targetInfo.Anonymous.modeInfoIdx,
                    to.targetInfo.Anonymous.modeInfoIdx,
                ),
            ]
        };
        for (old, new) in pairs {
            if old as usize >= live.modes.len() || new as usize >= self.modes.len() {
                return Err(CaptureError::DisplayModeChanged);
            }
        }
        let indices = to.targetInfo.Anonymous;
        to.targetInfo = from.targetInfo;
        to.targetInfo.Anonymous = indices;
        for (old, new) in pairs {
            self.modes[new as usize] = live.modes[old as usize];
        }
        Ok(())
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

#[test]
fn adopt_is_atomic_when_mode_index_is_invalid() {
    let make_path = |src_idx, dst_idx, hz| {
        let mut path = DISPLAYCONFIG_PATH_INFO {
            flags: DISPLAYCONFIG_PATH_ACTIVE,
            ..Default::default()
        };
        path.sourceInfo.id = 1;
        path.targetInfo.id = 2;
        path.sourceInfo.Anonymous.modeInfoIdx = src_idx;
        path.targetInfo.Anonymous.modeInfoIdx = dst_idx;
        path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
            Numerator: hz,
            Denominator: 1,
        };
        path
    };
    let make_mode = |id| DISPLAYCONFIG_MODE_INFO {
        infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
        id,
        ..Default::default()
    };

    let mut base = Config {
        paths: vec![make_path(0, 1, 60)],
        modes: vec![make_mode(10), make_mode(20)],
    };
    let endpoint = target(&base.paths[0]);

    let broken = Config {
        paths: vec![make_path(0, DISPLAYCONFIG_PATH_MODE_IDX_INVALID, 144)],
        modes: vec![make_mode(99)],
    };
    assert!(matches!(
        base.adopt(&broken, endpoint),
        Err(CaptureError::DisplayModeChanged)
    ));
    assert_eq!(base.paths[0].targetInfo.refreshRate.Numerator, 60);
    assert_eq!(base.modes[0].id, 10);
    assert_eq!(base.modes[1].id, 20);

    let valid = Config {
        paths: vec![make_path(0, 1, 144)],
        modes: vec![make_mode(99), make_mode(88)],
    };
    base.adopt(&valid, endpoint).unwrap();
    assert_eq!(base.paths[0].targetInfo.refreshRate.Numerator, 144);
    assert_eq!(base.modes[0].id, 99);
    assert_eq!(base.modes[1].id, 88);
}

#[test]
fn placement_database_normalization_and_detach_rules() {
    let signal = Signal {
        pixel_rate: 148_500_000,
        horizontal: DISPLAYCONFIG_RATIONAL {
            Numerator: 67_500,
            Denominator: 1,
        },
        vertical: DISPLAYCONFIG_RATIONAL {
            Numerator: 60_000,
            Denominator: 1_000,
        },
        active: DISPLAYCONFIG_2DREGION { cx: 1920, cy: 1080 },
        total: DISPLAYCONFIG_2DREGION { cx: 2200, cy: 1125 },
        standard: 1,
        scanline: DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE,
    };
    let stored = Placement {
        source: (0, 1, 0),
        target: (0, 1, 10),
        mode: DISPLAYCONFIG_SOURCE_MODE {
            width: 1920,
            height: 1080,
            pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
            position: windows::Win32::Foundation::POINTL { x: 0, y: 0 },
        },
        rotation: DISPLAYCONFIG_ROTATION_IDENTITY.0,
        scaling: DISPLAYCONFIG_SCALING_ASPECTRATIOCENTEREDMAX.0,
        refresh: (60, 1),
        scanline: DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE,
        technology: DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED,
        available: true,
        signal: Some(Signal {
            vertical: DISPLAYCONFIG_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            total: DISPLAYCONFIG_2DREGION::default(),
            ..signal
        }),
    };

    // Equivalent rational rates, zero stored total, and native identity scaling all normalize.
    let live = Placement {
        scaling: DISPLAYCONFIG_SCALING_IDENTITY.0,
        refresh: (60_000, 1_000),
        signal: Some(signal),
        ..stored
    };
    assert!(live.is_stored_as(&stored));
    assert_eq!(live.difference(&stored), None);

    // Zero denominator is never treated as equal to a valid refresh rate.
    let zero_denom = Placement {
        refresh: (60, 0),
        ..live
    };
    assert!(!zero_denom.is_stored_as(&stored));
    assert!(zero_denom
        .difference(&stored)
        .is_some_and(|d| d.starts_with("refresh ")));

    // 90-degree rotation swaps mode width/height when checking native active dimensions.
    let mut rotated_stored = stored;
    rotated_stored.rotation = DISPLAYCONFIG_ROTATION_ROTATE90.0;
    rotated_stored.mode.width = 1080;
    rotated_stored.mode.height = 1920;
    let rotated_live = Placement {
        scaling: DISPLAYCONFIG_SCALING_IDENTITY.0,
        signal: Some(signal),
        ..rotated_stored
    };
    assert!(rotated_live.is_stored_as(&rotated_stored));

    // Smaller source with identity scaling fails strict storage match but allows detach match.
    let mut small_stored = stored;
    small_stored.mode.width = 1280;
    small_stored.mode.height = 720;
    let small_live = Placement {
        scaling: DISPLAYCONFIG_SCALING_IDENTITY.0,
        signal: Some(signal),
        ..small_stored
    };
    assert!(!small_live.is_stored_as(&small_stored));
    assert!(small_live
        .difference(&small_stored)
        .is_some_and(|d| d.starts_with("scaling ")));
    assert!(small_live.matches_for_detach(&small_stored));

    // Detach relaxation rejects rotated or larger-than-active sources.
    let mut rotated_small_stored = small_stored;
    rotated_small_stored.rotation = DISPLAYCONFIG_ROTATION_ROTATE90.0;
    let rotated_small_live = Placement {
        scaling: DISPLAYCONFIG_SCALING_IDENTITY.0,
        signal: Some(signal),
        ..rotated_small_stored
    };
    assert!(!rotated_small_live.matches_for_detach(&rotated_small_stored));
}

#[test]
fn config_vacant_extend_without_and_compact_preserve_clone_groups() {
    let make_path = |active, avail: bool, src_id, dst_id, src_idx, dst_idx| {
        let mut path = DISPLAYCONFIG_PATH_INFO {
            flags: if active { DISPLAYCONFIG_PATH_ACTIVE } else { 0 },
            ..Default::default()
        };
        path.sourceInfo.id = src_id;
        path.targetInfo.id = dst_id;
        path.targetInfo.targetAvailable = avail.into();
        path.sourceInfo.Anonymous.modeInfoIdx = src_idx;
        path.targetInfo.Anonymous.modeInfoIdx = dst_idx;
        path
    };
    let make_src = |id, x, width, height| DISPLAYCONFIG_MODE_INFO {
        infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
        id,
        Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
            sourceMode: DISPLAYCONFIG_SOURCE_MODE {
                width,
                height,
                pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
                position: windows::Win32::Foundation::POINTL { x, y: 0 },
            },
        },
        ..Default::default()
    };
    let make_dst = |id| DISPLAYCONFIG_MODE_INFO {
        infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
        id,
        Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
            targetMode: DISPLAYCONFIG_TARGET_MODE::default(),
        },
        ..Default::default()
    };

    // Paths 0 and 1 share source mode 0 (clone group); path 2 is independent; path 3 is vacant.
    let vacant = make_path(false, true, 9, 90, 99, 99);
    let config = Config {
        paths: vec![
            make_path(true, true, 1, 10, 0, 1),
            make_path(true, true, 1, 11, 0, 2),
            make_path(true, true, 2, 20, 3, 4),
            vacant,
        ],
        modes: vec![
            make_src(1, 0, 1920, 1080),
            make_dst(10),
            make_dst(11),
            make_src(2, 1920, 1280, 720),
            make_dst(20),
        ],
    };

    assert!(config.vacant(&vacant));
    assert!(!config.vacant(&config.paths[0]));
    assert!(!config.vacant(&make_path(false, false, 9, 90, 99, 99)));
    assert!(!config.vacant(&make_path(false, true, 1, 90, 99, 99)));
    assert!(!config.vacant(&make_path(false, true, 9, 10, 99, 99)));

    // extend places the new virtual monitor to the right of all active monitors.
    let added = target(&vacant);
    let extended = config.extend(vacant, 1600, 900, 75).unwrap();
    let planned = extended.planned_placements(Some(added)).unwrap();
    let new_screen = planned.iter().find(|p| p.target == added).unwrap();
    assert_eq!(new_screen.mode.position.x, 3200);
    assert_eq!((new_screen.mode.width, new_screen.mode.height), (1600, 900));
    assert_eq!(new_screen.refresh, (75, 1));
    assert_eq!(new_screen.signal, None);

    // Non-vacant path and x + width > i32::MAX both fail with DisplayModeChanged.
    assert!(matches!(
        config.extend(config.paths[0], 1920, 1080, 60),
        Err(CaptureError::DisplayModeChanged)
    ));
    let near_edge = Config {
        paths: vec![make_path(true, true, 1, 10, 0, 1)],
        modes: vec![make_src(1, i32::MAX - 10, 5, 100), make_dst(10)],
    };
    assert!(matches!(
        near_edge.extend(vacant, 20, 100, 60),
        Err(CaptureError::DisplayModeChanged)
    ));

    // Removing the last active output fails with NoActiveOutputs; unknown id fails cleanly.
    assert!(matches!(
        near_edge.without(target(&near_edge.paths[0])),
        Err(CaptureError::NoActiveOutputs)
    ));
    assert!(matches!(
        config.without((0, 0, 999)),
        Err(CaptureError::DisplayModeChanged)
    ));

    // Removing path 2 compacts modes from 5 to 3 while preserving the shared clone source mode.
    let shrunk = config.without(target(&config.paths[2])).unwrap();
    assert_eq!(shrunk.paths.len(), 2);
    assert_eq!(shrunk.modes.len(), 3);
    let remaining = shrunk.placements().unwrap();
    assert_eq!(remaining.len(), 2);
    assert_eq!(remaining[0].source, remaining[1].source);
    assert_eq!(remaining[0].mode.width, 1920);
}
