//! Saves the diagnostics summary to a text file that the user picks in the
//! native Save dialog. The text never touches the clipboard, and the webview
//! only learns a short label of the destination, not a path it could reuse.
use crate::state::R;
use serde::Serialize;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};
use tailnet_desk_protocol::DesktopKind;
use tailnet_desk_service::query_active_input_desktop;
use tauri::WebviewWindow;
use tokio::sync::{oneshot, Mutex};
use windows::{
    core::{w, HRESULT},
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND},
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        },
        UI::Shell::{
            Common::COMDLG_FILTERSPEC, FileSaveDialog, IFileSaveDialog, FOS_DONTADDTORECENT,
            FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_NOREADONLYRETURN, FOS_OVERWRITEPROMPT,
            FOS_PATHMUSTEXIST, FOS_STRICTFILETYPES, SIGDN_FILESYSPATH,
        },
    },
};

const UNAVAILABLE: &str = "[td:diag.exportUnavailable] Cannot open the save dialog";
const BUSY: &str = "[td:diag.exportBusy] The save dialog is already open";
const WRONG_TYPE: &str = "[td:diag.exportType] Save the summary as a .txt file";
const WRITE_FAILED: &str = "[td:diag.exportFailed] Could not save the diagnostics summary";
static DIALOG: Mutex<()> = Mutex::const_new(());
/// The preview is no longer known, so nobody can tell that it came from here.
const STALE: &str = "[td:diag.exportStale] Open the diagnostics summary again before saving it";
pub(crate) static PREVIEW: Preview = Preview(std::sync::Mutex::new(VecDeque::new()));

/// The summaries that the launcher was given, the newest last. The user checked one of them,
/// so that one gets saved, although there may be newer entries.
pub(crate) struct Preview(std::sync::Mutex<VecDeque<String>>);

impl Preview {
    const KEPT: usize = 8;

    pub(crate) fn show(&self, text: &str) {
        let mut shown = self.0.lock().unwrap_or_else(|e| e.into_inner());
        shown.retain(|earlier| earlier != text);
        if shown.len() == Self::KEPT {
            shown.pop_front();
        }
        shown.push_back(text.to_owned());
    }

    /// The text to save. The security page reads the summary as well, so a launcher that has a
    /// preview open says which text is in it. Only a text from here is accepted.
    pub(crate) fn text(&self, preview: Option<String>, current: String) -> R<String> {
        let shown = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match preview {
            Some(text) if shown.contains(&text) => Ok(text),
            Some(_) => Err(STALE.into()),
            None => Ok(shown.back().cloned().unwrap_or(current)),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiagExportResult {
    pub saved_path_label: Option<String>,
    pub cancelled: bool,
}

fn owner(window: &WebviewWindow) -> R<usize> {
    if window.label() != "main" || query_active_input_desktop().ok() != Some(DesktopKind::Default) {
        return Err(UNAVAILABLE.into());
    }
    let value = window.hwnd().map_err(|_| UNAVAILABLE)?.0 as usize;
    if value == 0 || !crate::focus::hwnd_is_foreground(value) {
        return Err(UNAVAILABLE.into());
    }
    Ok(value)
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: Created only after successful initialization on this thread.
        unsafe { CoUninitialize() }
    }
}

fn choose(owner: usize) -> R<Option<PathBuf>> {
    // SAFETY: A dedicated STA owns the dialog until it is released. The window
    // handle is borrowed only as a modal owner, and every string is static.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(|_| UNAVAILABLE)?;
        let _apartment = Apartment;
        let dialog: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)
            .map_err(|_| UNAVAILABLE)?;
        let options = dialog.GetOptions().map_err(|_| UNAVAILABLE)?
            | FOS_FORCEFILESYSTEM
            | FOS_PATHMUSTEXIST
            | FOS_NOCHANGEDIR
            | FOS_DONTADDTORECENT
            | FOS_OVERWRITEPROMPT
            | FOS_NOREADONLYRETURN
            | FOS_STRICTFILETYPES;
        dialog.SetOptions(options).map_err(|_| UNAVAILABLE)?;
        dialog
            .SetFileTypes(&[COMDLG_FILTERSPEC {
                pszName: w!("Text (*.txt)"),
                pszSpec: w!("*.txt"),
            }])
            .map_err(|_| UNAVAILABLE)?;
        dialog.SetFileTypeIndex(1).map_err(|_| UNAVAILABLE)?;
        dialog
            .SetDefaultExtension(w!("txt"))
            .map_err(|_| UNAVAILABLE)?;
        dialog
            .SetFileName(w!("tailnetdesk-diag-summary.txt"))
            .map_err(|_| UNAVAILABLE)?;
        if let Err(error) = dialog.Show(HWND(owner as *mut _)) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(UNAVAILABLE.into());
        }
        let item = dialog.GetResult().map_err(|_| UNAVAILABLE)?;
        let raw = item
            .GetDisplayName(SIGDN_FILESYSPATH)
            .map_err(|_| UNAVAILABLE)?;
        let value = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        value
            .map(|path| Some(PathBuf::from(path)))
            .map_err(|_| UNAVAILABLE.into())
    }
}

fn is_text_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("txt"))
}

/// `Documents\tailnetdesk-diag-summary.txt`: enough to find the file again
/// without handing the user's profile path to the webview.
fn label(path: &Path) -> Option<String> {
    let file = path.file_name()?.to_str()?;
    Some(
        match path
            .parent()
            .and_then(Path::file_name)
            .and_then(|p| p.to_str())
        {
            Some(parent) => format!("{parent}\\{file}"),
            None => file.to_owned(),
        },
    )
}

fn write(path: &Path, text: &str) -> R<String> {
    if !is_text_file(path) {
        return Err(WRONG_TYPE.into());
    }
    std::fs::write(path, text).map_err(|_| WRITE_FAILED)?;
    Ok(label(path).unwrap_or_default())
}

/// Ask where to save, then write `text` there. A dismissed dialog is not an error.
pub(crate) async fn save(window: &WebviewWindow, text: String) -> R<DiagExportResult> {
    let hwnd = owner(window)?;
    let guard = DIALOG.try_lock().map_err(|_| BUSY)?;
    let (sender, result) = oneshot::channel();
    std::thread::Builder::new()
        .name("diag-export".into())
        .spawn(move || {
            let _guard = guard;
            let _ = sender.send(choose(hwnd).and_then(|path| match path {
                Some(path) => write(&path, &text).map(Some),
                None => Ok(None),
            }));
        })
        .map_err(|_| UNAVAILABLE)?;
    let saved = result.await.map_err(|_| UNAVAILABLE)??;
    Ok(DiagExportResult {
        cancelled: saved.is_none(),
        saved_path_label: saved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_is_written_only_to_a_text_file_and_reported_by_a_short_label() {
        let dir = std::env::temp_dir().join(format!("td-diag-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tailnetdesk-diag-summary.TXT");
        let saved = write(&path, "gpu: ok\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "gpu: ok\n");
        assert_eq!(
            saved,
            format!(
                "{}\\tailnetdesk-diag-summary.TXT",
                dir.file_name().unwrap().to_str().unwrap()
            )
        );
        assert!(!saved.contains(':'));
        let other = dir.join("summary.log");
        assert_eq!(write(&other, "gpu: ok\n").unwrap_err(), WRONG_TYPE);
        assert!(!other.exists());
        assert_eq!(write(&dir.join("txt"), "x").unwrap_err(), WRONG_TYPE);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_was_shown_is_saved_although_there_are_newer_entries() {
        let preview = Preview(std::sync::Mutex::default());
        let text = |opened: Option<&str>, current: &str| {
            preview.text(opened.map(str::to_owned), current.into())
        };
        assert_eq!(text(None, "one").unwrap(), "one", "nothing was shown");
        preview.show("one");
        assert_eq!(text(None, "one, two").unwrap(), "one");
        // The security page reads the summary again while the preview stays open.
        preview.show("one, two");
        assert_eq!(text(None, "one, two, three").unwrap(), "one, two");
        assert_eq!(text(Some("one"), "one, two, three").unwrap(), "one");
        // Nothing else can be written with this.
        assert_eq!(text(Some("made up"), "one"), Err(STALE.to_owned()));
        for n in 0..Preview::KEPT {
            preview.show(&n.to_string());
        }
        assert_eq!(text(Some("one"), "one"), Err(STALE.to_owned()));
        assert_eq!(preview.0.lock().unwrap().len(), Preview::KEPT);
    }

    #[test]
    fn a_cancelled_export_serializes_without_a_path() {
        let cancelled = DiagExportResult {
            saved_path_label: None,
            cancelled: true,
        };
        assert_eq!(
            serde_json::to_value(&cancelled).unwrap(),
            serde_json::json!({ "savedPathLabel": null, "cancelled": true })
        );
    }
}
