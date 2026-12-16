//! The taskbar and the title bar query different native icon slots.
use std::sync::OnceLock;
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{BOOL, HINSTANCE, HMODULE, HWND, LPARAM, WPARAM},
        System::LibraryLoader::{EnumResourceNamesW, GetModuleHandleW},
        UI::WindowsAndMessaging::{
            CreateIconFromResourceEx, GetSystemMetrics, LoadImageW, LookupIconIdFromDirectoryEx,
            SendMessageW, SetClassLongPtrW, GCLP_HICON, GCLP_HICONSM, HICON, ICON_BIG, ICON_SMALL,
            IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, RT_GROUP_ICON, SM_CXICON, SM_CXSMICON,
            SM_CYICON, SM_CYSMICON, WM_SETICON,
        },
    },
};

const ICO: &[u8] = include_bytes!("../icons/icon.ico");

struct Group {
    width: i32,
    height: i32,
    found: Option<HICON>,
}

fn load(module: HMODULE, name: PCWSTR, width: i32, height: i32) -> Option<HICON> {
    // SAFETY: Both the module and the resource identifier belong to this EXE.
    unsafe {
        LoadImageW(
            HINSTANCE(module.0),
            name,
            IMAGE_ICON,
            width,
            height,
            LR_SHARED,
        )
    }
    .ok()
    .map(|h| HICON(h.0))
}

unsafe extern "system" fn first_group(
    module: HMODULE,
    _: PCWSTR,
    name: PCWSTR,
    param: isize,
) -> BOOL {
    // SAFETY: EnumResourceNamesW is synchronous. Use the name only inside this callback.
    let group = unsafe { &mut *(param as *mut Group) };
    group.found = load(module, name, group.width, group.height);
    BOOL(0)
}

fn resource(width: i32, height: i32) -> Option<HICON> {
    // SAFETY: A null name borrows the current executable module.
    let module = unsafe { GetModuleHandleW(None) }.ok()?;
    if let Some(icon) = load(module, PCWSTR(32512usize as _), width, height) {
        return Some(icon);
    }
    let mut group = Group {
        width,
        height,
        found: None,
    };
    // SAFETY: The stack record lives through enumeration; FALSE stops after the first group.
    unsafe {
        let _ = EnumResourceNamesW(
            module,
            RT_GROUP_ICON,
            Some(first_group),
            &mut group as *mut Group as isize,
        );
    }
    group.found
}

fn embedded(width: i32, height: i32) -> Option<HICON> {
    if ICO.get(..4)? != [0, 0, 1, 0] {
        return None;
    }
    let count = u16::from_le_bytes(ICO.get(4..6)?.try_into().ok()?);
    let directory = ICO.get(6..6 + usize::from(count) * 16)?;
    // GRPICONDIR uses a 16-bit resource ID instead of the ICO file's 32-bit offset.
    let mut group = ICO[..6].to_vec();
    let mut images = Vec::new();
    for (id, entry) in (1..=count).zip(directory.as_chunks::<16>().0) {
        let offset = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
        let size = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
        if size == 0 || offset < 6 + directory.len() {
            return None;
        }
        images.push(ICO.get(offset..offset.checked_add(size)?)?);
        group.extend_from_slice(&entry[..12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    if images.is_empty() {
        return None;
    }
    // SAFETY: The group has exactly count packed entries referencing the validated slices.
    let id = unsafe {
        LookupIconIdFromDirectoryEx(group.as_ptr(), true, width, height, LR_DEFAULTCOLOR)
    };
    let image = images.get(usize::try_from(id).ok()?.checked_sub(1)?)?;
    // ICO image offsets need not be DWORD-aligned.
    let mut storage = vec![0u32; image.len().div_ceil(4)];
    // SAFETY: The buffer has at least image.len() writable bytes and DWORD alignment.
    let aligned =
        unsafe { std::slice::from_raw_parts_mut(storage.as_mut_ptr().cast::<u8>(), image.len()) };
    aligned.copy_from_slice(image);
    // SAFETY: Only the embedded, bounds-checked ICO resource is decoded.
    unsafe { CreateIconFromResourceEx(aligned, true, 0x0003_0000, width, height, LR_DEFAULTCOLOR) }
        .ok()
}

fn icons() -> &'static [isize; 2] {
    // Class icons outlive individual windows. Keep both handles for the process lifetime.
    static ICONS: OnceLock<[isize; 2]> = OnceLock::new();
    ICONS.get_or_init(|| {
        // SAFETY: These metrics require no caller-owned buffers.
        let (w, h, sw, sh) = unsafe {
            (
                GetSystemMetrics(SM_CXICON),
                GetSystemMetrics(SM_CYICON),
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
            )
        };
        let big = resource(w, h).or_else(|| embedded(w, h));
        // LR_SHARED may return the same cached handle for both requested sizes.
        let small = resource(sw, sh)
            .filter(|s| Some(*s) != big || (w, h) == (sw, sh))
            .or_else(|| embedded(sw, sh));
        [big.or(small), small.or(big)].map(|icon| icon.map_or(0, |h| h.0 as isize))
    })
}

pub(super) fn apply(hwnd: HWND) {
    for ((kind, slot), &icon) in [(ICON_BIG, GCLP_HICON), (ICON_SMALL, GCLP_HICONSM)]
        .into_iter()
        .zip(icons())
    {
        if icon != 0 {
            // SAFETY: This is our live top-level window. Neither replaced handle is ours to destroy.
            unsafe {
                SetClassLongPtrW(hwnd, slot, icon);
                SendMessageW(hwnd, WM_SETICON, WPARAM(kind as usize), LPARAM(icon));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;

    #[test]
    fn hidden_window_exposes_both_message_and_class_icons() {
        use windows::{
            core::w,
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, GetClassLongPtrW, RegisterClassW,
                UnregisterClassW, WM_GETICON, WNDCLASSW, WS_OVERLAPPED,
            },
        };
        unsafe extern "system" fn window_proc(
            hwnd: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> windows::Win32::Foundation::LRESULT {
            // SAFETY: Forward the unmodified message from the OS to its default handler.
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }

        // SAFETY: This private class and hidden window exist only on this test thread.
        unsafe {
            let class = w!("TailnetDeskIconTest");
            let module = HINSTANCE(GetModuleHandleW(None).unwrap().0);
            let atom = RegisterClassW(&WNDCLASSW {
                hInstance: module,
                lpszClassName: class,
                lpfnWndProc: Some(window_proc),
                ..Default::default()
            });
            assert_ne!(atom, 0);
            let hwnd = CreateWindowExW(
                Default::default(),
                class,
                None,
                WS_OVERLAPPED,
                0,
                0,
                1,
                1,
                None,
                None,
                module,
                None,
            )
            .unwrap();
            apply(hwnd);
            let observed =
                [(ICON_BIG, GCLP_HICON), (ICON_SMALL, GCLP_HICONSM)].map(|(kind, slot)| {
                    (
                        SendMessageW(hwnd, WM_GETICON, WPARAM(kind as usize), LPARAM(0)).0,
                        GetClassLongPtrW(hwnd, slot) as isize,
                    )
                });
            DestroyWindow(hwnd).unwrap();
            UnregisterClassW(class, module).unwrap();
            for ((message, class), &expected) in observed.into_iter().zip(icons()) {
                assert_ne!(expected, 0);
                assert_eq!((message, class), (expected, expected));
            }
        }
    }

    #[test]
    fn embedded_ico_decodes_both_sizes_and_cache_is_stable() {
        assert_eq!(&ICO[..4], &[0, 0, 1, 0]);
        for size in [16, 32] {
            let icon = embedded(size, size).expect("bundled icon");
            // SAFETY: Only the test's private, non-shared icon is destroyed.
            unsafe { DestroyIcon(icon) }.unwrap();
        }
        assert!(icons().iter().all(|h| *h != 0));
        assert!(std::ptr::eq(icons(), icons()));
    }
}
