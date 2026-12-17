use super::{CaptureError, MonitorInfo, VirtualDisplayStatus};
use std::collections::{HashMap, HashSet};
use windows::{
    core::PCWSTR,
    Win32::{
        Devices::DeviceAndDriverInstallation::{
            CM_Get_DevNode_Status, SetupDiCreateDeviceInfoList, SetupDiDestroyDeviceInfoList,
            SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
            SetupDiGetDeviceRegistryPropertyW, SetupDiOpenDeviceInterfaceW, CM_PROB_NEED_RESTART,
            CR_SUCCESS, DIGCF_PRESENT, DN_HAS_PROBLEM, DN_NEED_RESTART, DN_STARTED,
            GUID_DEVCLASS_DISPLAY, HDEVINFO, SPDRP_HARDWAREID, SP_DEVICE_INTERFACE_DATA,
            SP_DEVINFO_DATA,
        },
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_DATA, ERROR_NO_MORE_ITEMS, RECT},
        Graphics::{
            Dxgi::{
                CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, DXGI_ERROR_NOT_FOUND,
            },
            Gdi::{
                EnumDisplayDevicesW, GetMonitorInfoW, DISPLAY_DEVICEW,
                DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_MIRRORING_DRIVER, MONITORINFO,
            },
        },
        UI::{
            HiDpi::{
                GetDpiForMonitor, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
            },
            WindowsAndMessaging::MONITORINFOF_PRIMARY,
        },
    },
};

pub(super) fn wide(value: &[u16]) -> String {
    let end = value.iter().position(|&c| c == 0).unwrap_or(value.len());
    String::from_utf16_lossy(&value[..end])
}

// IDD/IddCx also drive physical USB displays. Only label explicit virtual
// adapters, never infer ownership from these hints (see driver() below).
fn virtual_adapter(description: &str, device_id: &str) -> bool {
    let id = device_id.trim().to_ascii_lowercase();
    if id.starts_with("pci\\") || id.starts_with("usb\\") {
        return false;
    }
    let driver = id.strip_prefix("root\\").unwrap_or(&id);
    let name = description.trim().to_ascii_lowercase();
    let known = |value: &str| {
        matches!(
            value,
            "mttvdd" | "parsecvda" | "sudovda" | "iddsampledriver" | "virtualdisplaydriver"
        )
    };
    driver.split('\\').next().is_some_and(known)
        || known(&name)
        || name == "virtual display driver"
        || name == "virtual display adapter"
        || name.ends_with(" virtual display driver")
        || name.ends_with(" virtual display adapter")
}

#[derive(Default)]
struct Displays {
    virtual_by_name: HashMap<String, bool>,
    excluded: HashSet<String>,
}

fn display_adapters() -> impl Iterator<Item = DISPLAY_DEVICEW> {
    (0..).map_while(|i| {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: A null parent requests adapters only. cb describes the output.
        unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &mut device, 0) }
            .as_bool()
            .then_some(device)
    })
}

fn basic(name: &str) -> bool {
    name.eq_ignore_ascii_case("Microsoft Basic Display Adapter")
        || name.eq_ignore_ascii_case("Microsoft Basic Render Driver")
}

fn displays(adapters: impl IntoIterator<Item = DISPLAY_DEVICEW>) -> Displays {
    let mut result = Displays::default();
    for adapter in adapters {
        if adapter.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP == 0 {
            continue;
        }
        let name = wide(&adapter.DeviceName);
        let description = wide(&adapter.DeviceString);
        if basic(&description) || adapter.StateFlags & DISPLAY_DEVICE_MIRRORING_DRIVER != 0 {
            result.excluded.insert(name);
            continue;
        }
        // An ambiguous GDI name must never promote a physical output to VDD.
        let is_virtual = virtual_adapter(&description, &wide(&adapter.DeviceID));
        result
            .virtual_by_name
            .entry(name)
            .and_modify(|previous| *previous &= is_virtual)
            .or_insert(is_virtual);
    }
    result
}

// The signed MttVDD.inf lists these two IDs. Generic virtual adapter names
// are useful for MonitorInfo but are not proof of a VirtualDrivers installation.
fn has_mtt_id(bytes: &[u8]) -> bool {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect();
    units.split(|&u| u == 0).any(|id| {
        let id = String::from_utf16_lossy(id);
        id.eq_ignore_ascii_case(r"Root\MttVDD") || id.eq_ignore_ascii_case("MttVDD")
    })
}

struct DeviceList(HDEVINFO);

impl Drop for DeviceList {
    fn drop(&mut self) {
        // SAFETY: This wrapper owns the device information set and destroys it once.
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

#[derive(Default)]
pub(super) struct Driver {
    pub ready_nodes: HashSet<u32>,
    pub restart: bool,
}

pub(super) fn driver() -> Result<Driver, CaptureError> {
    // SAFETY: The class GUID is valid for the call; DeviceList owns the resulting handle.
    let list = DeviceList(unsafe {
        SetupDiGetClassDevsW(Some(&GUID_DEVCLASS_DISPLAY), None, None, DIGCF_PRESENT)?
    });
    let mut driver = Driver::default();
    for index in 0.. {
        let mut data = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        // SAFETY: The device information set outlives every property lookup.
        if let Err(e) = unsafe { SetupDiEnumDeviceInfo(list.0, index, &mut data) } {
            if e.code() == ERROR_NO_MORE_ITEMS.to_hresult() {
                break;
            }
            return Err(e.into());
        }
        let mut size = 0;
        // SAFETY: A zero-sized query only writes the required byte count.
        if let Err(e) = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                list.0,
                &data,
                SPDRP_HARDWAREID,
                None,
                None,
                Some(&mut size),
            )
        } {
            if e.code() == ERROR_INVALID_DATA.to_hresult() {
                continue;
            }
            if e.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
                return Err(e.into());
            }
        }
        if !(2..=64 * 1024).contains(&size) || !size.is_multiple_of(2) {
            return Err(CaptureError::Backend(
                "invalid display device ID length".into(),
            ));
        }
        let mut bytes = vec![0; size as usize];
        // SAFETY: The binding checks the actual slice length, including on device changes.
        unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                list.0,
                &data,
                SPDRP_HARDWAREID,
                None,
                Some(&mut bytes),
                None,
            )?;
        }
        if !has_mtt_id(&bytes) {
            continue;
        }
        let (mut flags, mut problem) = (Default::default(), Default::default());
        // SAFETY: Both outputs are live and the devnode came from SetupAPI.
        if unsafe { CM_Get_DevNode_Status(&mut flags, &mut problem, data.DevInst, 0) } != CR_SUCCESS
        {
            return Err(CaptureError::Backend(
                "cannot query MttVDD device state".into(),
            ));
        }
        if flags.contains(DN_STARTED)
            && flags.0 & (DN_HAS_PROBLEM.0 | DN_NEED_RESTART.0) == 0
            && problem != CM_PROB_NEED_RESTART
        {
            driver.ready_nodes.insert(data.DevInst);
        } else {
            driver.restart = true;
        }
    }
    Ok(driver)
}

// Resolve the actual adapter interface to its PnP devnode. HDMI, GDI names and
// friendly strings cannot prove ownership (MttVDD itself can advertise HDMI).
pub(super) fn interface_node(path: &[u16]) -> Result<u32, CaptureError> {
    if path.first() == Some(&0) || !path.contains(&0) {
        return Err(CaptureError::DisplayModeChanged);
    }
    let mut interface = SP_DEVICE_INTERFACE_DATA {
        cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
        ..Default::default()
    };
    let mut device = SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    };
    // SAFETY: The interface path is terminated. SetupAPI fills device even on
    // the documented insufficient-buffer result of the detail size query.
    unsafe {
        let list = DeviceList(SetupDiCreateDeviceInfoList(None, None)?);
        SetupDiOpenDeviceInterfaceW(list.0, PCWSTR(path.as_ptr()), 0, Some(&mut interface))?;
        let mut needed = 0;
        if let Err(e) = SetupDiGetDeviceInterfaceDetailW(
            list.0,
            &interface,
            None,
            0,
            Some(&mut needed),
            Some(&mut device),
        ) {
            if e.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
                return Err(e.into());
            }
        }
    }
    if device.DevInst == 0 {
        return Err(CaptureError::DisplayModeChanged);
    }
    Ok(device.DevInst)
}

pub(super) fn status(detected: bool, count: u32) -> VirtualDisplayStatus {
    let url = "https://github.com/VirtualDrivers/Virtual-Display-Driver";
    VirtualDisplayStatus {
        detected,
        driver_name: detected.then(|| "Virtual Display Driver (MttVDD)".to_string()),
        display_count: count,
        headless_detected: count == 0,
        install_guide_url: url.into(),
        install_guidance_url: url.into(),
        physical_count: count,
        virtual_count: 0,
        driver_state: if detected { "ready" } else { "notInstalled" }.into(),
        managed_monitor_ids: Vec::new(),
        presets: [
            "1280x720@60",
            "1920x1080@60",
            "2560x1440@60",
            "3840x2160@60",
        ]
        .map(String::from)
        .into(),
        can_manage: false,
    }
}

pub fn detect_virtual_display() -> VirtualDisplayStatus {
    crate::probe_display_inventory()
}

fn adapters() -> Result<Vec<IDXGIAdapter1>, CaptureError> {
    // SAFETY: IDXGIFactory1 supplies its own IID and windows-rs owns the returned COM reference.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut adapters = Vec::new();
    for i in 0.. {
        // SAFETY: Valid factory, monotonically increasing index, stop at NOT_FOUND.
        match unsafe { factory.EnumAdapters1(i) } {
            Ok(adapter) => adapters.push(adapter),
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(adapters)
}

fn vendor_name(id: u32) -> Option<&'static str> {
    match id {
        0x10de => Some("NVIDIA"),
        0x8086 => Some("Intel"),
        0x1002 => Some("AMD"),
        _ => None,
    }
}

pub(super) fn vendor() -> Option<String> {
    adapters().ok()?.iter().find_map(|adapter| {
        // SAFETY: The adapter reference remains alive for the descriptor query.
        vendor_name(unsafe { adapter.GetDesc1() }.ok()?.VendorId).map(str::to_owned)
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct OutputKey {
    adapter: (i32, u32),
    name: String,
    targets: Vec<crate::topology::Endpoint>,
}

#[derive(Default)]
pub(super) struct OutputIds {
    active: HashMap<OutputKey, u32>,
    next_id: u32,
}

impl OutputIds {
    fn assign(&mut self, keys: impl Iterator<Item = OutputKey>) -> Result<Vec<u32>, CaptureError> {
        let mut next = HashMap::new();
        let mut ids = Vec::new();
        for key in keys {
            let id = if let Some(id) = self.active.get(&key) {
                *id
            } else {
                let id = self.next_id;
                self.next_id = self
                    .next_id
                    .checked_add(1)
                    .ok_or_else(|| CaptureError::Backend("monitor ID space exhausted".into()))?;
                id
            };
            if next.insert(key, id).is_some() {
                return Err(CaptureError::Backend("ambiguous monitor identity".into()));
            }
            ids.push(id);
        }
        // A removed key loses its old ID, even if the same connector returns later.
        self.active = next;
        Ok(ids)
    }

    pub(super) fn contains(&self, id: u32) -> bool {
        self.active.values().any(|&active| active == id)
    }

    pub(super) fn outputs(&mut self) -> Result<Vec<Output>, CaptureError> {
        // All capture sessions and VDD APIs share an ID namespace. Serialize
        // enumeration with assignment so an older snapshot cannot retire new IDs.
        static IDS: std::sync::Mutex<Option<OutputIds>> = std::sync::Mutex::new(None);
        let mut shared = IDS
            .lock()
            .map_err(|_| CaptureError::Backend("monitor registry unavailable".into()))?;
        let registry = shared.get_or_insert_with(OutputIds::default);
        let mut outputs = enumerate()?;
        let mut keys = Vec::with_capacity(outputs.len());
        if !outputs.is_empty() {
            let targets = crate::topology::active_targets()?;
            for o in &outputs {
                keys.push(OutputKey {
                    adapter: o.luid,
                    name: o.info.name.clone(),
                    targets: targets
                        .get(&o.info.name)
                        .ok_or(CaptureError::DisplayModeChanged)?
                        .clone(),
                });
            }
        }
        let ids = registry.assign(keys.into_iter())?;
        self.active.clone_from(&registry.active);
        for (output, id) in outputs.iter_mut().zip(ids) {
            output.info.id = id;
        }
        Ok(outputs)
    }
}

#[derive(Clone)]
pub(super) struct Output {
    luid: (i32, u32),
    pub info: MonitorInfo,
    pub adapter: IDXGIAdapter1,
    pub output: IDXGIOutput,
}

pub(super) struct DpiGuard(DPI_AWARENESS_CONTEXT);
impl Drop for DpiGuard {
    fn drop(&mut self) {
        let previous = self.0;
        if !previous.0.is_null() {
            // SAFETY: Restore the previous thread context, including the valid -1 (unaware) context.
            unsafe { SetThreadDpiAwarenessContext(previous) };
        }
    }
}

pub(super) fn physical_dpi() -> Result<DpiGuard, CaptureError> {
    // SAFETY: This synchronous function restores the context on this same thread via DpiGuard.
    let previous =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if previous.0.is_null() {
        return Err(CaptureError::Backend(format!(
            "Cannot establish physical PerMonitorV2 coordinates: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(DpiGuard(previous))
}

#[derive(Default)]
struct DesktopSources(HashMap<((i32, u32), String), RECT>);

impl DesktopSources {
    fn first(&mut self, luid: (i32, u32), name: &str, bounds: RECT) -> Result<bool, CaptureError> {
        // Cloned targets share one desktop source. Conflicting coordinates
        // indicate an ambiguous snapshot, not a second copy of the same image.
        match self.0.insert((luid, name.to_owned()), bounds) {
            None => Ok(true),
            Some(previous) if previous == bounds => Ok(false),
            Some(_) => Err(CaptureError::Backend("ambiguous monitor identity".into())),
        }
    }
}

fn enumerate() -> Result<Vec<Output>, CaptureError> {
    let _guard = physical_dpi()?;
    let gdi = displays(display_adapters());
    let mut outputs = Vec::new();
    let mut sources = DesktopSources::default();
    for adapter in adapters()? {
        // SAFETY: The enumerated COM adapter remains live for this iteration.
        let desc = unsafe { adapter.GetDesc1()? };
        let luid = (desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart);
        let description = wide(&desc.Description);
        if basic(&description) || (desc.VendorId == 0x1414 && desc.DeviceId == 0x8c) {
            continue;
        }
        for index in 0.. {
            // SAFETY: The valid adapter is enumerated until it reports no more outputs.
            let output = match unsafe { adapter.EnumOutputs(index) } {
                Ok(output) => output,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e.into()),
            };
            // SAFETY: windows-rs returns an owned descriptor from the live output.
            let d = unsafe { output.GetDesc()? };
            if !d.AttachedToDesktop.as_bool() {
                continue;
            }
            let r = d.DesktopCoordinates;
            if r.right <= r.left || r.bottom <= r.top {
                continue;
            }
            let name = wide(&d.DeviceName);
            if gdi.excluded.contains(&name) || !sources.first(luid, &name, r)? {
                continue;
            }
            let mut mi = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let (mut x, mut y) = (96, 96);
            // SAFETY: Both APIs use the attached output's HMONITOR with initialized, writable outputs.
            let (has_info, has_dpi) = unsafe {
                (
                    GetMonitorInfoW(d.Monitor, &mut mi).as_bool(),
                    GetDpiForMonitor(d.Monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_ok(),
                )
            };
            let info = MonitorInfo {
                id: 0,
                // Physical and indirect outputs can share a DXGI render GPU.
                is_virtual: gdi.virtual_by_name.get(&name) == Some(&true),
                name,
                origin_x: r.left,
                origin_y: r.top,
                width: r.right.abs_diff(r.left),
                height: r.bottom.abs_diff(r.top),
                dpi_scale_percent: if has_dpi {
                    ((x * 100 + 48) / 96) as u16
                } else {
                    100
                },
                is_primary: if has_info {
                    mi.dwFlags & MONITORINFOF_PRIMARY != 0
                } else {
                    r.left == 0 && r.top == 0
                },
            };
            outputs.push(Output {
                luid,
                info,
                adapter: adapter.clone(),
                output,
            });
        }
    }
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloned_targets_share_one_source_without_hiding_identity_conflicts() {
        let mut sources = DesktopSources::default();
        let bounds = RECT {
            right: 1920,
            bottom: 1080,
            ..Default::default()
        };
        let name = r"\\.\DISPLAY1";
        assert!(sources.first((0, 1), name, bounds).unwrap());
        assert!(!sources.first((0, 1), name, bounds).unwrap());
        assert!(sources.first((0, 2), name, bounds).unwrap());
        assert!(sources.first((0, 1), r"\\.\DISPLAY2", bounds).unwrap());
        assert!(sources
            .first((0, 1), name, RECT { left: 10, ..bounds })
            .is_err());
    }

    #[test]
    fn output_ids_survive_reordering_and_retire_after_removal() {
        let mut ids = OutputIds::default();
        let assign = |ids: &mut OutputIds, keys: &[(u32, &str)]| {
            ids.assign(keys.iter().map(|(low, name)| OutputKey {
                adapter: (0, *low),
                name: name.to_string(),
                targets: vec![],
            }))
            .unwrap()
        };
        assert_eq!(assign(&mut ids, &[(1, "A"), (1, "B"), (1, "C")]), [0, 1, 2]);
        assert_eq!(assign(&mut ids, &[(1, "B"), (1, "C")]), [1, 2]);
        assert!(!ids.contains(0));
        assert_eq!(assign(&mut ids, &[(1, "C"), (1, "B"), (1, "A")]), [2, 1, 3]);
        assert_eq!(assign(&mut ids, &[(2, "B")]), [4]);
        assert!(!ids.contains(1));
    }

    #[test]
    fn headless_depends_on_usable_outputs_not_installation() {
        for (installed, adapters, count) in [
            (false, vec![], 0),
            (false, vec!["Microsoft Basic Display Adapter"], 0),
            (true, vec!["Virtual Display Driver"], 1),
            (true, vec!["AMD", "Virtual Display Driver"], 2),
            (true, vec![], 0),
        ] {
            let result = status(
                installed,
                adapters.into_iter().filter(|d| !basic(d)).count() as u32,
            );
            assert_eq!(result.detected, installed);
            assert_eq!(result.display_count, count);
            assert_eq!(result.headless_detected, count == 0);
        }
        let encoded = |text: &str| {
            text.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        assert!(has_mtt_id(&encoded("other\0ROOT\\MTTVDD\0\0")));
        assert!(has_mtt_id(&encoded("MttVDD\0\0")));
        assert!(!has_mtt_id(&encoded("MttVDD-other\0\0")));
        assert!(!has_mtt_id(&encoded("Virtual Display Driver\0\0")));
    }

    #[test]
    fn explicit_virtual_drivers_only() {
        for (name, id) in [
            ("IddSampleDriver", ""),
            ("MttVDD", ""),
            ("Virtual Display Driver", ""),
            ("Parsec Virtual Display Adapter", r"Root\Parsec"),
            ("SudoMaker Virtual Display Adapter", ""),
            ("Localized", r"ROOT\MTTVDD\0001"),
            ("Localized", r"Root\ParsecVDA"),
            ("Localized", r"Root\SudoVDA"),
        ] {
            assert!(virtual_adapter(name, id), "{name}");
        }
        for (name, id) in [
            ("Microsoft Remote Display Adapter", ""),
            ("IddCx device", r"Root\IddCx"),
            ("DisplayLink Indirect Display", r"USB\VID_17E9"),
            ("Miracast Virtual Display", ""),
            ("Generic PnP Monitor", r"MONITOR\MttVDD"),
            ("Generic", r"Root\MttVDD-other"),
            ("Virtual Display Driver", r"PCI\VEN_1002"),
            ("Virtual Display Adapter", r"USB\VID_17E9"),
            ("VMware SVGA 3D", ""),
        ] {
            assert!(!virtual_adapter(name, id), "{name}");
        }
    }

    #[test]
    fn inactive_or_conflicting_adapters_cannot_relabel_active_outputs() {
        fn adapter(description: &str, active: bool) -> DISPLAY_DEVICEW {
            let mut device = DISPLAY_DEVICEW::default();
            for (buf, text) in [
                (&mut device.DeviceName[..], r"\\.\DISPLAY1"),
                (&mut device.DeviceString[..], description),
                (&mut device.DeviceKey[..], r"Root\MttVDD"),
            ] {
                for (unit, value) in buf.iter_mut().zip(text.encode_utf16()) {
                    *unit = value;
                }
            }
            if active {
                device.StateFlags = DISPLAY_DEVICE_ATTACHED_TO_DESKTOP;
            }
            device
        }
        let gpu = adapter("AMD Radeon 780M Graphics", true);
        let parsec = adapter("Parsec Virtual Display Adapter", true);
        let inactive = adapter("Parsec Virtual Display Adapter", false);
        let name = r"\\.\DISPLAY1";
        assert!(displays([inactive]).virtual_by_name.is_empty());
        assert!(displays([parsec]).virtual_by_name[name]);
        for pair in [[gpu, inactive], [parsec, gpu], [gpu, parsec]] {
            assert!(!displays(pair).virtual_by_name[name]);
        }
        assert!(
            displays([gpu, adapter("Microsoft Basic Display Adapter", false)])
                .excluded
                .is_empty()
        );
    }

    #[test]
    fn vendor_ids() {
        assert_eq!(vendor_name(0x10de), Some("NVIDIA"));
        assert_eq!(vendor_name(0x8086), Some("Intel"));
        assert_eq!(vendor_name(0x1002), Some("AMD"));
        assert_eq!(vendor_name(0), None);
    }
}
