//! Reads and writes `preferences.json` without ever losing what the user saved.
//!
//! A damaged file is copied aside and repaired value by value. A file that
//! cannot be read (locked, no permission) is left alone: defaults are used in
//! memory only, and saving is refused until the real file has been read. Settings that
//! another program has saved meanwhile are loaded and never replaced.

use crate::state::{normalize_hidden_peers, AppState, UiPreferencesDto, R};
use serde::Serialize;
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const FILE: &str = "preferences.json";
// The normalized lists hold at most 256 IDs each, aliases and presets 64
// each. Leave room for escaped strings, paths and older, formatted JSON.
pub(crate) const MAX_BYTES: usize = 4 * 1024 * 1024;
const UNREADABLE: &str =
    "[td:preferences.unreadable] The settings file cannot be read, so it was not replaced.";
pub(crate) const RELOADED: &str =
    "[td:preferences.reloaded] The saved settings were loaded again; repeat the change.";
/// Virus scanners and backup tools hold a file only briefly.
const STARTUP_ATTEMPTS: u32 = 5;
const RETRY_DELAY: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Notice {
    /// The file was damaged. A copy was kept and the valid values were restored.
    Damaged,
    /// The file could not be read. Defaults are in use and nothing is saved.
    Unreadable,
}

static NOTICES: LazyLock<Mutex<HashMap<PathBuf, Notice>>> = LazyLock::new(Mutex::default);
/// What this app last read from the file or wrote to it, `None` for no file.
static SEEN: LazyLock<Mutex<HashMap<PathBuf, Option<Vec<u8>>>>> = LazyLock::new(Mutex::default);

fn seen() -> MutexGuard<'static, HashMap<PathBuf, Option<Vec<u8>>>> {
    SEEN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether another program has put these settings into the file. Damaged ones do not count:
/// it may still be writing, and what the app has in memory is better.
fn from_others(dir: &Path, now: &[u8]) -> bool {
    let other = |seen: &Option<Vec<u8>>| seen.as_deref() != Some(now);
    seen().get(dir).is_some_and(other) && parse(now).is_ok()
}

fn notices() -> MutexGuard<'static, HashMap<PathBuf, Notice>> {
    NOTICES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn mark(dir: &Path, notice: Notice) {
    notices().insert(dir.to_path_buf(), notice);
}

pub fn notice(dir: &Path) -> Option<Notice> {
    notices().get(dir).copied()
}

fn unread(dir: &Path) -> bool {
    notice(dir) == Some(Notice::Unreadable)
}

pub fn load(dir: &Path) -> UiPreferencesDto {
    read(dir, STARTUP_ATTEMPTS).unwrap_or_default()
}

/// Reads again after a failed read, or if another program has saved the file. Returns the
/// saved preferences once they load.
pub fn reload_unread(dir: &Path) -> Option<UiPreferencesDto> {
    if unread(dir) {
        return read(dir, 1);
    }
    let now = match crate::storage::content(&dir.join(FILE), MAX_BYTES) {
        Ok(now) => now?,
        Err(error) if exceeds_budget(&error) => {
            mark(dir, Notice::Unreadable);
            return None;
        }
        Err(_) => return None,
    };
    // The very bytes that were found good, whatever becomes of the file.
    from_others(dir, &now).then(|| adopt(dir, now)).flatten()
}

/// Uses the saved preferences once a file that could not be read at startup is readable
/// again, and those that another program has saved. The caller holds `preferences_gate`.
pub fn recover(state: &AppState, dir: &Path) -> R<Option<UiPreferencesDto>> {
    let Some(mut prefs) = reload_unread(dir) else {
        return Ok(None);
    };
    prefs.auto_start_with_windows = crate::autostart::is_auto_start_enabled();
    Ok(Some(state.lock()?.commit_preferences(&prefs)))
}

pub fn ensure_readable(dir: &Path) -> R<()> {
    if unread(dir) {
        return Err(UNREADABLE.into());
    }
    Ok(())
}

pub fn store(dir: &Path, prefs: &UiPreferencesDto) -> R<()> {
    ensure_readable(dir)?;
    write(dir, prefs)
}

fn write(dir: &Path, prefs: &UiPreferencesDto) -> R<()> {
    let mut prefs = prefs.clone();
    prefs.revision = 0;
    prefs.hidden_peer_ids = normalize_hidden_peers(&prefs.hidden_peer_ids);
    prefs.locked_peer_ids = normalize_hidden_peers(&prefs.locked_peer_ids);
    let bytes = serde_json::to_vec(&prefs).map_err(|e| e.to_string())?;
    let path = dir.join(FILE);
    let now = match crate::storage::content(&path, MAX_BYTES) {
        Ok(now) => now,
        Err(error) if exceeds_budget(&error) => {
            mark(dir, Notice::Unreadable);
            return Err(UNREADABLE.into());
        }
        // It is busy. The save waits for it, and then it has to be the one from before.
        Err(error) => {
            let before = seen().get(dir).cloned().flatten();
            Some(before.ok_or_else(|| crate::storage::settings_file_error(&path, error.into()))?)
        }
    };
    if now.as_deref().is_some_and(|now| from_others(dir, now))
        || !crate::storage::save_over(&path, now.as_deref(), &bytes, MAX_BYTES)?
    {
        return Err(RELOADED.into());
    }
    seen().insert(dir.to_path_buf(), Some(bytes));
    Ok(())
}

fn parse(bytes: &[u8]) -> Result<UiPreferencesDto, String> {
    let mut prefs = serde_json::from_slice::<UiPreferencesDto>(without_bom(bytes))
        .map_err(|e| e.to_string())?;
    prefs.validate().map_err(|e| e.to_string())?;
    Ok(prefs)
}

fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

fn exceeds_budget(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::FileTooLarge | ErrorKind::OutOfMemory
    )
}

/// `None` means that the file exists but could not be read or kept safe.
fn read(dir: &Path, attempts: u32) -> Option<UiPreferencesDto> {
    let path = dir.join(FILE);
    let mut attempt = 1;
    let bytes = loop {
        match crate::storage::content(&path, MAX_BYTES) {
            Ok(Some(bytes)) => break bytes,
            Ok(None) => {
                notices().remove(dir);
                seen().insert(dir.to_path_buf(), None);
                return Some(UiPreferencesDto::default());
            }
            Err(error) if attempt >= attempts || exceeds_budget(&error) => {
                if !unread(dir) {
                    tracing::warn!(%error, "Settings file could not be read; saving is paused");
                }
                mark(dir, Notice::Unreadable);
                return None;
            }
            Err(_) => {
                attempt += 1;
                std::thread::sleep(RETRY_DELAY);
            }
        }
    };
    adopt(dir, bytes)
}

/// Uses what was read from the file. `None` as for `read`.
fn adopt(dir: &Path, bytes: Vec<u8>) -> Option<UiPreferencesDto> {
    seen().insert(dir.to_path_buf(), Some(bytes.clone()));
    match parse(&bytes) {
        Ok(mut prefs) => {
            notices().remove(dir);
            if migrate_toolbar(&mut prefs) && write(dir, &prefs).is_err() {
                tracing::warn!("Toolbar migration could not be saved");
            }
            Some(prefs)
        }
        Err(reason) => {
            if let Err(error) = keep_copy(dir, &bytes) {
                tracing::warn!(%error, "Damaged settings file could not be copied; saving is paused");
                mark(dir, Notice::Unreadable);
                return None;
            }
            tracing::warn!(%reason, "Settings file was damaged; a copy was kept");
            let mut prefs = salvage(without_bom(&bytes));
            migrate_toolbar(&mut prefs);
            if let Err(error) = write(dir, &prefs) {
                tracing::warn!(%error, "Repaired settings could not be saved");
            }
            mark(dir, Notice::Damaged);
            Some(prefs)
        }
    }
}

fn migrate_toolbar(prefs: &mut UiPreferencesDto) -> bool {
    if prefs.toolbar_defaults_v2 {
        return false;
    }
    if prefs.hidden_toolbar_items.is_empty() {
        prefs.hidden_toolbar_items = UiPreferencesDto::default().hidden_toolbar_items;
    }
    prefs.toolbar_defaults_v2 = true;
    true
}

fn keep_copy(dir: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let mut path = dir.join(format!("preferences.damaged-{seconds}.json"));
    let mut file = match fs::File::create_new(&path) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            path = dir.join(format!(
                "preferences.damaged-{seconds}-{:08x}.json",
                rand::random::<u32>()
            ));
            fs::File::create_new(&path)?
        }
        other => other?,
    };
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if written.is_err() {
        let _ = fs::remove_file(&path);
    }
    written
}

fn accepted(fields: &Map<String, Value>) -> Option<UiPreferencesDto> {
    let mut prefs =
        serde_json::from_value::<UiPreferencesDto>(Value::Object(fields.clone())).ok()?;
    prefs.validate().ok()?;
    Some(prefs)
}

/// Keeps every saved value that is still valid; the rest falls back to defaults.
fn salvage(text: &[u8]) -> UiPreferencesDto {
    let defaults = UiPreferencesDto::default();
    let (Ok(Value::Object(saved)), Ok(Value::Object(mut fields))) = (
        serde_json::from_slice(text),
        serde_json::to_value(&defaults),
    ) else {
        return defaults;
    };
    // An older file has no marker, and still needs the toolbar migration.
    if !saved.contains_key("toolbarDefaultsV2") {
        fields.insert("toolbarDefaultsV2".into(), false.into());
    }
    for (key, value) in saved {
        if try_field(&mut fields, &key, value.clone()) {
            continue;
        }
        match value {
            Value::Object(entries) => {
                for (name, entry) in entries {
                    let mut partial = match fields.get(&key) {
                        Some(Value::Object(current)) => current.clone(),
                        _ => Map::new(),
                    };
                    partial.insert(name, entry);
                    try_field(&mut fields, &key, Value::Object(partial));
                }
            }
            Value::Array(items) => {
                let mut partial = Vec::new();
                for item in items {
                    partial.push(item);
                    if !try_field(&mut fields, &key, Value::Array(partial.clone())) {
                        partial.pop();
                    }
                }
            }
            _ => {}
        }
    }
    accepted(&fields).unwrap_or(defaults)
}

/// Sets one field, and puts the old value back if the result is not valid.
fn try_field(fields: &mut Map<String, Value>, key: &str, value: Value) -> bool {
    let previous = fields.insert(key.to_owned(), value);
    if accepted(fields).is_some() {
        return true;
    }
    match previous {
        Some(previous) => fields.insert(key.to_owned(), previous),
        None => fields.remove(key),
    };
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bom_toolbar_migration_and_salvage_preserve_valid_settings() {
        // UTF-8 BOM is stripped once; partial BOM prefix is left intact.
        assert_eq!(without_bom(b"\xEF\xBB\xBF{}"), b"{}");
        assert_eq!(without_bom(b"\xEF\xBB{}"), b"\xEF\xBB{}");
        assert_eq!(without_bom(b"{}"), b"{}");

        let mut with_bom = b"\xEF\xBB\xBF".to_vec();
        with_bom.extend_from_slice(
            serde_json::to_vec(&UiPreferencesDto {
                theme: "dark".into(),
                language: "ko".into(),
                ..Default::default()
            })
            .unwrap()
            .as_slice(),
        );
        let parsed = parse(&with_bom).unwrap();
        assert_eq!(parsed.theme, "dark");
        assert_eq!(parsed.language, "ko");

        // v2 migration fills empty legacy lists, keeps explicit custom lists, and skips v2 files.
        let default_hidden = UiPreferencesDto::default().hidden_toolbar_items;
        let mut already_v2 = UiPreferencesDto {
            toolbar_defaults_v2: true,
            hidden_toolbar_items: Vec::new(),
            ..Default::default()
        };
        assert!(!migrate_toolbar(&mut already_v2));
        assert!(already_v2.hidden_toolbar_items.is_empty());

        let mut legacy_empty = UiPreferencesDto {
            toolbar_defaults_v2: false,
            hidden_toolbar_items: Vec::new(),
            ..Default::default()
        };
        assert!(migrate_toolbar(&mut legacy_empty));
        assert!(legacy_empty.toolbar_defaults_v2);
        assert_eq!(legacy_empty.hidden_toolbar_items, default_hidden);

        let mut legacy_custom = UiPreferencesDto {
            toolbar_defaults_v2: false,
            hidden_toolbar_items: vec!["sas".into()],
            ..Default::default()
        };
        assert!(migrate_toolbar(&mut legacy_custom));
        assert!(legacy_custom.toolbar_defaults_v2);
        assert_eq!(legacy_custom.hidden_toolbar_items, ["sas"]);

        // salvage keeps valid scalar/object/array items and marks legacy files for migration.
        let damaged = br#"{
            "theme": "neon",
            "language": "en",
            "hiddenToolbarItems": [],
            "peerAliases": { "good": " Desk ", "bad": "" },
            "lockedPeerIds": ["ok-peer", 42]
        }"#;
        let mut salvaged = salvage(damaged);
        assert_eq!(salvaged.theme, "system");
        assert_eq!(salvaged.language, "en");
        assert_eq!(
            salvaged.peer_aliases.get("good").map(String::as_str),
            Some("Desk")
        );
        assert!(!salvaged.peer_aliases.contains_key("bad"));
        assert_eq!(salvaged.locked_peer_ids, ["ok-peer"]);
        assert!(!salvaged.toolbar_defaults_v2);
        assert!(salvaged.hidden_toolbar_items.is_empty());
        assert!(migrate_toolbar(&mut salvaged));
        assert_eq!(salvaged.hidden_toolbar_items, default_hidden);

        // Non-object or truncated JSON falls back cleanly to defaults.
        assert!(salvage(b"{not json") == UiPreferencesDto::default());
        assert!(salvage(b"[1, 2]") == UiPreferencesDto::default());
    }
}
