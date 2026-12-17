//! Keep native captions and the shared WebView2 profile on the same theme.
use crate::state::AppState;
use tauri::{AppHandle, Manager, Theme, WebviewWindow};
use windows::Win32::{
    Foundation::HWND,
    Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_COLOR_DEFAULT, DWMWA_TEXT_COLOR,
    },
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        WindowsAndMessaging::{SystemParametersInfoW, SPI_GETHIGHCONTRAST},
    },
};

pub(crate) fn preferred(value: &str) -> Option<Theme> {
    match value {
        "dark" => Some(Theme::Dark),
        "light" => Some(Theme::Light),
        // None clears the per-window override so Windows changes keep working.
        _ => None,
    }
}

pub(crate) fn refresh(app: &AppHandle) -> tauri::Result<()> {
    let target = app.clone();
    app.run_on_main_thread(move || {
        // Read at dispatch time so delayed updates cannot restore an old theme.
        let theme = {
            let state = target.state::<AppState>();
            let Ok(inner) = state.lock() else { return };
            preferred(&inner.prefs.theme)
        };
        let colors = caption_colors(theme, theme.is_some() && high_contrast());
        for (label, window) in target.webview_windows() {
            let _ = window.set_theme(theme);
            if label.starts_with("viewer-") {
                set_caption(&window, colors);
            }
        }
    })
}

fn high_contrast() -> bool {
    let mut info = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: The read-only query receives a correctly sized stack buffer.
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            info.cbSize,
            Some(std::ptr::from_mut(&mut info).cast()),
            Default::default(),
        )
    };
    result.is_err() || info.dwFlags.contains(HCF_HIGHCONTRASTON)
}

fn caption_colors(theme: Option<Theme>, high_contrast: bool) -> (u32, u32) {
    // The opaque --mat-chrome and --fg channels from ui/styles/tokens.css.
    let rgb = |r, g, b| u32::from_le_bytes([r, g, b, 0]);
    match theme {
        Some(Theme::Dark) if !high_contrast => (rgb(24, 26, 31), rgb(245, 245, 247)),
        Some(Theme::Light) if !high_contrast => (rgb(246, 246, 248), rgb(29, 29, 31)),
        _ => (DWMWA_COLOR_DEFAULT, DWMWA_COLOR_DEFAULT),
    }
}

fn set_caption(window: &WebviewWindow, (background, text): (u32, u32)) {
    let Ok(hwnd) = window.hwnd() else { return };
    // Windows 11 accent colors can override the immersive title bar. Older
    // systems reject these attributes and keep the native theme set by Tao.
    for (attribute, color) in [(DWMWA_CAPTION_COLOR, background), (DWMWA_TEXT_COLOR, text)] {
        // SAFETY: This runs on the owning UI thread. DWM copies the COLORREF
        // during the call, while the stack value and window handle are valid.
        unsafe {
            let _ = DwmSetWindowAttribute(
                HWND(hwnd.0),
                attribute,
                std::ptr::from_ref(&color).cast(),
                size_of::<u32>() as u32,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_releases_the_override_instead_of_forcing_a_snapshot() {
        assert_eq!(preferred("dark"), Some(Theme::Dark));
        assert_eq!(preferred("light"), Some(Theme::Light));
        assert_eq!(preferred("system"), None);
        assert_eq!(preferred(""), None);
    }

    #[test]
    fn explicit_caption_colors_use_windows_colorref_order() {
        assert_eq!(
            caption_colors(preferred("dark"), false),
            (0x1f1a18, 0xf7f5f5)
        );
        assert_eq!(
            caption_colors(preferred("light"), false),
            (0xf8f6f6, 0x1f1d1d)
        );
    }

    #[test]
    fn system_and_high_contrast_clear_both_caption_attributes() {
        let defaults = (DWMWA_COLOR_DEFAULT, DWMWA_COLOR_DEFAULT);
        assert_eq!(caption_colors(preferred("system"), false), defaults);
        for mode in ["light", "dark", "system"] {
            assert_eq!(caption_colors(preferred(mode), true), defaults);
        }
    }
}
