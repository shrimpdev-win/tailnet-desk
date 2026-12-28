//! Native single-use selections. No filesystem capability is granted to JS.
use super::{interactive, Downloads, Root, MAX_ACTIVE, R};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tauri::WebviewWindow;
use tokio::sync::{oneshot, Mutex};
use windows::{
    core::HRESULT,
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND},
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        },
        UI::Shell::{
            FileOpenDialog, IFileOpenDialog, IShellItem, FOS_ALLOWMULTISELECT, FOS_DONTADDTORECENT,
            FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_NODEREFERENCELINKS,
            FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
        },
    },
};

const UNAVAILABLE: &str = "[td:file.pickerUnavailable] Cannot open file picker";
const EXPIRED: &str = "[td:file.receiveDirExpired] Choose the folder again";
const TTL: Duration = Duration::from_secs(60);
static DIALOG: Mutex<()> = Mutex::const_new(());

pub(super) struct Candidate {
    owner: usize,
    selected: Instant,
    root: Root,
}

impl Candidate {
    pub fn new(owner: usize, root: Root) -> Self {
        Self {
            owner,
            selected: Instant::now(),
            root,
        }
    }

    pub fn consume(slot: &mut Option<Self>, owner: usize, dir: Option<&str>) -> R<Option<Root>> {
        let previous = slot.take();
        let Some(dir) = dir else { return Ok(None) };
        let selected = previous.ok_or(EXPIRED)?;
        if owner != selected.owner
            || selected.selected.elapsed() >= TTL
            || selected.root.path.to_str() != Some(dir)
        {
            return Err(EXPIRED.into());
        }
        Ok(Some(selected.root))
    }
}

/// The folder, once it is known that files can be written there. A change that is not
/// `allowed` writes nothing.
pub(super) fn checked_root(path: Option<&Path>, allowed: impl FnOnce() -> R<()>) -> R<Downloads> {
    allowed()?;
    let downloads = Downloads::open_configured(path)?;
    downloads.root.probe()?;
    Ok(downloads)
}

pub(super) fn owner(window: &WebviewWindow, main: bool) -> R<usize> {
    if (window.label() == "main") != main || !interactive() {
        return Err(UNAVAILABLE.into());
    }
    let value = window.hwnd().map_err(|_| UNAVAILABLE)?.0 as usize;
    if value == 0 {
        return Err(UNAVAILABLE.into());
    }
    Ok(value)
}

fn path(item: &IShellItem) -> R<PathBuf> {
    // SAFETY: The shell returns a CoTaskMem-allocated terminated UTF-16 path.
    unsafe {
        let raw = item
            .GetDisplayName(SIGDN_FILESYSPATH)
            .map_err(|_| UNAVAILABLE)?;
        let value = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        value.map(PathBuf::from).map_err(|_| UNAVAILABLE.into())
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: Created only after successful initialization on this thread.
        unsafe { CoUninitialize() }
    }
}

fn select(owner: usize, folder: bool) -> R<Vec<PathBuf>> {
    // SAFETY: A dedicated STA owns all shell objects until they are released.
    // The window handle is borrowed only as a modal owner, never destroyed.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(|_| UNAVAILABLE)?;
        let _apartment = Apartment;
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
            .map_err(|_| UNAVAILABLE)?;
        let options = dialog.GetOptions().map_err(|_| UNAVAILABLE)?
            | FOS_FORCEFILESYSTEM
            | FOS_PATHMUSTEXIST
            | FOS_NOCHANGEDIR
            | FOS_DONTADDTORECENT;
        let options = if folder {
            (options & !FOS_ALLOWMULTISELECT) | FOS_PICKFOLDERS
        } else {
            options | FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST | FOS_NODEREFERENCELINKS
        };
        dialog.SetOptions(options).map_err(|_| UNAVAILABLE)?;
        if let Err(error) = dialog.Show(HWND(owner as *mut _)) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(Vec::new());
            }
            return Err(UNAVAILABLE.into());
        }
        if folder {
            return Ok(vec![path(&dialog.GetResult().map_err(|_| UNAVAILABLE)?)?]);
        }
        let items = dialog.GetResults().map_err(|_| UNAVAILABLE)?;
        let count = items.GetCount().map_err(|_| UNAVAILABLE)?;
        if !(1..=MAX_ACTIVE as u32).contains(&count) {
            return Err("[td:file.tooMany] Select up to eight files".into());
        }
        let mut paths = Vec::with_capacity(count as usize);
        for index in 0..count {
            paths.push(path(&items.GetItemAt(index).map_err(|_| UNAVAILABLE)?)?);
        }
        Ok(paths)
    }
}

pub(super) async fn pick(window: &WebviewWindow, folder: bool) -> R<(usize, Vec<PathBuf>)> {
    let hwnd = owner(window, folder)?;
    if !crate::focus::hwnd_is_foreground(hwnd) {
        return Err(UNAVAILABLE.into());
    }
    let guard = DIALOG.try_lock().map_err(|_| "File picker already open")?;
    let (sender, result) = oneshot::channel();
    std::thread::Builder::new()
        .name("file-picker".into())
        .spawn(move || {
            let _guard = guard;
            let _ = sender.send(select(hwnd, folder));
        })
        .map_err(|_| UNAVAILABLE)?;
    let paths = result.await.map_err(|_| UNAVAILABLE)??;
    if owner(window, folder)? != hwnd {
        return Err(UNAVAILABLE.into());
    }
    Ok((hwnd, paths))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_folder_choice_is_owned_expiring_and_single_use() {
        let path = std::env::temp_dir().components().collect::<PathBuf>();
        let downloads = Downloads::open_configured(Some(&path)).unwrap();
        let choose = || Some(Candidate::new(7, downloads.root.clone()));
        let mut slot = choose();
        assert!(Candidate::consume(&mut slot, 7, path.to_str())
            .unwrap()
            .is_some());
        assert!(Candidate::consume(&mut slot, 7, path.to_str()).is_err());
        assert!(Candidate::consume(&mut choose(), 8, path.to_str()).is_err());
        assert!(Candidate::consume(&mut choose(), 7, Some("")).is_err());
        let mut stale = choose();
        stale.as_mut().unwrap().selected -= TTL;
        assert!(Candidate::consume(&mut stale, 7, path.to_str()).is_err());
        let mut reset = choose();
        assert!(Candidate::consume(&mut reset, 7, None).unwrap().is_none());
        assert!(reset.is_none());
    }
}
