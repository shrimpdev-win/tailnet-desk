//! Terminal transfers are process-local. Only the public DTO may cross IPC.
use super::{disk, mpsc, same_link, AppState, FileTransferDto, WireMessage, R};
use std::{collections::VecDeque, path::PathBuf, sync::Arc};
use tailnet_desk_protocol::sanitize_transfer_filename;

const HISTORY_LIMIT: usize = 64;

pub(super) struct Entry {
    dto: FileTransferDto,
    local_path: Option<PathBuf>,
    root_dir: Option<disk::Root>,
    // Keep the identity of the authenticated upload link, never its lifetime.
    sent_by: Option<mpsc::WeakSender<WireMessage>>,
}

#[derive(Default)]
pub(super) struct TransferHistory(VecDeque<Arc<Entry>>);

impl TransferHistory {
    pub(super) fn reveal_entry(&self, session: &str, id: &str, host: bool) -> Option<&Arc<Entry>> {
        self.0.iter().find(|entry| {
            let dto = &entry.dto;
            dto.transfer_id == id
                && dto.session_id == session
                && dto.state == "done"
                && dto.is_host == host
                && dto.direction == if host { "receive" } else { "send" }
        })
    }

    // A transfer ID can be reused after eviction, even on the same connection.
    pub(super) fn retains(&self, receipt: &Arc<Entry>) -> bool {
        self.0.iter().any(|entry| Arc::ptr_eq(entry, receipt))
    }

    pub fn contains(&self, id: &str) -> bool {
        self.0.iter().any(|entry| entry.dto.transfer_id == id)
    }

    pub fn recent<'a>(
        &'a self,
        id: &'a str,
        current: Option<&'a mpsc::Sender<WireMessage>>,
    ) -> impl Iterator<Item = FileTransferDto> + 'a {
        self.0
            .iter()
            .rev()
            .filter(move |entry| entry.dto.session_id == id)
            .take(20)
            .map(move |entry| {
                let mut dto = entry.dto.clone();
                dto.remote_expired = entry.remote_expired(current);
                dto
            })
    }

    // Snapshot only names published into this exact directory. The caller
    // checks the files after releasing the registry lock.
    pub fn received_in(&self, root: &disk::Root) -> Vec<(String, u64)> {
        self.0
            .iter()
            .rev()
            .filter_map(|entry| {
                let dto = &entry.dto;
                let name = dto.saved_name.as_ref()?;
                (dto.direction == "receive"
                    && dto.state == "done"
                    && entry.root_dir.as_ref() == Some(root)
                    && entry.local_path.as_ref()? == &root.path.join(name))
                    .then(|| (name.clone(), dto.total_bytes))
            })
            .collect()
    }

    pub fn push(
        &mut self,
        dto: FileTransferDto,
        local_path: Option<PathBuf>,
        root_dir: Option<disk::Root>,
        sent_by: Option<mpsc::WeakSender<WireMessage>>,
    ) {
        if self.0.len() == HISTORY_LIMIT {
            self.0.pop_front();
        }
        self.0.push_back(Arc::new(Entry {
            dto,
            local_path,
            root_dir,
            sent_by,
        }));
    }
}

fn entry(state: &AppState, label: &str, id: &str) -> R<Arc<Entry>> {
    let record = state
        .transfers
        .0
        .lock()
        .map_err(|_| "Transfer history unavailable")?
        .history
        .0
        .iter()
        .find(|entry| entry.dto.transfer_id == id)
        .cloned()
        .ok_or("Unknown transfer")?;
    // The launcher retains access after teardown. Viewer labels are checked
    // against the live window registry, including the session of this record.
    if label != "main" {
        state.lock()?.check_viewer(label, &record.dto.session_id)?;
    }
    if record.dto.state != "done" {
        return Err("Transfer not completed".into());
    }
    Ok(record)
}

impl Entry {
    pub(super) fn session_id(&self) -> &str {
        &self.dto.session_id
    }

    pub(super) fn remote_expired(&self, current: Option<&mpsc::Sender<WireMessage>>) -> bool {
        self.dto.sent_to_host()
            && self
                .sent_by
                .as_ref()
                .and_then(mpsc::WeakSender::upgrade)
                .is_none_or(|origin| !same_link(&origin, current))
    }

    pub(super) fn target(&self) -> R<disk::RevealTarget> {
        let path = self
            .local_path
            .as_deref()
            .ok_or("Local transfer file unavailable")?;
        let (name, root) = match self.dto.direction {
            "send" => (self.dto.file_name.as_str(), None),
            "receive" => (
                self.dto
                    .saved_name
                    .as_deref()
                    .ok_or("Missing download name")?,
                Some(self.root_dir.as_ref().ok_or("Missing download folder")?),
            ),
            _ => return Err("Invalid transfer direction".into()),
        };
        if path.file_name().and_then(|s| s.to_str()) != Some(name) {
            return Err("Transfer file name changed".into());
        }
        disk::recheck(path, root)
    }

    fn remote_label(&self) -> R<String> {
        if self.dto.direction != "send" {
            return Err("Download no longer exists".into());
        }
        let saved = self
            .dto
            .saved_name
            .as_deref()
            .ok_or("Missing remote saved name")?;
        sanitize_transfer_filename(saved).map_err(|_| "Unsafe remote saved name".into())
    }
}

pub(super) fn explorer_path() -> R<PathBuf> {
    let root = disk::known_folder(&windows::Win32::UI::Shell::FOLDERID_Windows)
        .map_err(|_| "Windows directory unavailable")?;
    let path = root.join("explorer.exe");
    if !path.is_absolute() || !path.is_file() {
        return Err("Explorer unavailable".into());
    }
    Ok(path)
}

pub(super) fn reveal(state: &AppState, label: &str, id: &str) -> R<bool> {
    let target = entry(state, label, id)?.target()?;
    super::explorer(&target.path, target.select)
}

/// A finished download that is still in place, ready to be dragged out.
pub(super) fn received(state: &AppState, label: &str, id: &str) -> R<disk::RevealTarget> {
    let entry = entry(state, label, id)?;
    if entry.dto.direction != "receive" {
        return Err("Invalid transfer direction".into());
    }
    let target = entry.target()?;
    if !target.select {
        return Err(tailnet_desk_protocol::transfer_reason::FILE_MISSING.into());
    }
    Ok(target)
}

pub(super) fn copy(state: &AppState, label: &str, id: &str) -> R<bool> {
    let entry = entry(state, label, id)?;
    let target = entry.target()?;
    if target.select {
        super::copy_local_text(target.path.to_str().ok_or("Invalid path encoding")?)
    } else {
        // A remote label is clipboard text only. Never pass it to Explorer.
        super::copy_local_text(&entry.remote_label()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_lookup_failures_prevent_launch_and_use_the_folder_error() {
        let path = std::path::Path::new("report.txt");
        for error in ["Windows directory unavailable", "Explorer unavailable"] {
            for select in [false, true] {
                let result = super::super::explorer_command(Err(error.into()), path, select);
                assert_eq!(result.unwrap_err(), "Cannot open transfer folder");
            }
        }
    }

    #[test]
    fn explorer_uses_the_known_windows_folder() {
        let path = explorer_path().unwrap();
        assert!(path.is_absolute());
        assert_eq!(path.file_name().unwrap(), "explorer.exe");
        assert_eq!(
            path.parent().unwrap(),
            disk::known_folder(&windows::Win32::UI::Shell::FOLDERID_Windows).unwrap()
        );
    }

    fn dto(id: &str) -> FileTransferDto {
        FileTransferDto {
            transfer_id: id.into(),
            session_id: "session-a".into(),
            is_host: false,
            direction: "send",
            file_name: "report.txt".into(),
            bytes_sent: 12,
            total_bytes: 12,
            bytes_per_sec: 0,
            state: "done",
            saved_name: Some("report (1).txt".into()),
            error: None,
            diag: None,
            path_copied: false,
            remote_expired: false,
        }
    }

    #[test]
    fn remote_reveal_requires_matching_session_role_direction_and_completion() {
        for host in [false, true] {
            for direction in ["send", "receive"] {
                for state in ["failed", "done"] {
                    let mut history = TransferHistory::default();
                    let mut item = dto("id");
                    item.is_host = host;
                    item.direction = direction;
                    item.state = state;
                    history.push(item, None, None, None);
                    assert_eq!(
                        history.reveal_entry("session-a", "id", true).is_some(),
                        host && direction == "receive" && state == "done"
                    );
                    assert_eq!(
                        history.reveal_entry("session-a", "id", false).is_some(),
                        !host && direction == "send" && state == "done"
                    );
                    assert!(history.reveal_entry("other", "id", host).is_none());
                    assert!(history.reveal_entry("session-a", "other", host).is_none());
                }
            }
        }
    }

    #[test]
    fn history_is_bounded_and_not_serialized_or_persisted() {
        let state = AppState::default();
        {
            let mut registry = state.transfers.0.lock().unwrap();
            for n in 0..65 {
                registry.history.push(
                    dto(&n.to_string()),
                    Some(r"C:\private\report.txt".into()),
                    None,
                    None,
                );
            }
            assert_eq!(registry.history.0.len(), 64);
            assert!(!registry.history.contains("0"));
            assert!(registry.history.contains("1"));
        }
        state.transfers.stop_session("session-a");
        let record = entry(&state, "main", "64").unwrap();
        assert_eq!(record.dto.total_bytes, 12);
        assert!(!serde_json::to_string(&record.dto)
            .unwrap()
            .contains("private"));
        assert!(entry(&state, "viewer-session-b-w0", "64").is_err());
        assert!(entry(&state, "viewer-session-a-w0", "64").is_err());
        assert!(entry(&AppState::default(), "main", "64").is_err());
    }

    #[test]
    fn rejects_failed_transfers_and_untrusted_remote_paths() {
        let state = AppState::default();
        let mut failed = dto("failed");
        failed.state = "failed";
        state
            .transfers
            .0
            .lock()
            .unwrap()
            .history
            .push(failed, None, None, None);
        assert!(entry(&state, "main", "failed").is_err());
        let mut record = Entry {
            dto: dto("test"),
            local_path: None,
            root_dir: None,
            sent_by: None,
        };
        assert!(record.target().is_err());
        assert_eq!(record.remote_label().unwrap(), "report (1).txt");
        record.dto.saved_name = Some(r"..\report.txt".into());
        assert!(record.remote_label().is_err());
        record.dto.direction = "receive";
        record.dto.saved_name = Some("report.txt".into());
        record.local_path = Some(r"C:\outside\report.txt".into());
        assert!(record.target().is_err());
        assert!(record.remote_label().is_err());
    }
}
