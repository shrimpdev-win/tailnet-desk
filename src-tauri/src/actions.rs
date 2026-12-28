//! Client-wide viewer shortcuts and per-peer remote actions. Only a stored,
//! validated remote chord may cross the IPC boundary.
use crate::{
    state::{AppState, R},
    storage,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    sync::Mutex,
};
use tailnet_desk_protocol::{DesktopKind, KeyChordStep, EXT_QUICK_ACTION_CHORD};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};

const STORE_VERSION: u8 = 5;
const DEFAULT_MOVE_KEY: &str = "F8";
/// The viewer itself zooms a monitor with it in split view.
const RESERVED_KEY: &str = "Ctrl+Alt+KeyZ";
const MAX_ACTIONS: usize = 16;
const MAX_ICON_BASE64: usize = 32 * 1024;
// This file holds all peers, not one list. Allow over 100 full lists with
// 16 custom icons plus the legacy move-window icon and chord metadata.
const MAX_STORE_BYTES: usize = 64 * 1024 * 1024;
const ICON_SIZE: u32 = 64;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuickActionDto {
    id: String,
    label: String,
    icon: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    icon_png: Option<String>,
    keys: Vec<KeyChordStep>,
    keys_display: String,
    local_shortcut: Option<String>,
    #[serde(default)]
    double_click_confirm: bool,
}

// This local command has neither an action ID nor a remote chord. Keeping it
// separate also allows a full v1 list to retain every action and ID.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MoveWindowDto {
    position: u8,
    label: String,
    icon: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    icon_png: Option<String>,
    local_shortcut: Option<String>,
}

impl Default for MoveWindowDto {
    fn default() -> Self {
        Self {
            position: 0,
            label: "창 옮기기".into(),
            icon: "window".into(),
            icon_png: None,
            local_shortcut: Some(DEFAULT_MOVE_KEY.into()),
        }
    }
}

// The wire shape still includes these commands alongside the current peer's
// actions. On disk they live once at the client level.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ViewerShortcutsDto {
    toolbar: Option<String>,
    cycle: Option<String>,
    monitor1: Option<String>,
    monitor2: Option<String>,
    monitor3: Option<String>,
    monitor4: Option<String>,
    dock: Option<String>,
    search: Option<String>,
    /// Written only when set, so that older versions can still read the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disconnect: Option<String>,
    detach: crate::viewer::magnet::DetachKey,
}

impl Default for ViewerShortcutsDto {
    fn default() -> Self {
        Self {
            toolbar: Some("Ctrl+Alt+Home".into()),
            cycle: Some("Ctrl+Alt+KeyM".into()),
            monitor1: Some("Ctrl+Alt+Shift+Digit1".into()),
            monitor2: Some("Ctrl+Alt+Shift+Digit2".into()),
            monitor3: Some("Ctrl+Alt+Shift+Digit3".into()),
            monitor4: Some("Ctrl+Alt+Shift+Digit4".into()),
            dock: Some("Ctrl+Alt+KeyQ".into()),
            search: Some("Ctrl+Alt+Space".into()),
            disconnect: None,
            detach: crate::viewer::magnet::DetachKey::Alt,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuickActionsConfigDto {
    mode: String,
    side: String,
    columns: u8,
    actions: Vec<QuickActionDto>,
    #[serde(default)]
    move_window: MoveWindowDto,
    #[serde(default)]
    viewer_shortcuts: ViewerShortcutsDto,
}

fn chord(keys: &[u16]) -> Vec<KeyChordStep> {
    let pressed = keys.iter().map(|&scancode| KeyChordStep {
        scancode,
        extended: matches!(scancode, 0x5b | 0x5c | 0x53),
        pressed: true,
        virtual_key: None,
    });
    pressed
        .clone()
        .chain(pressed.rev().map(|k| KeyChordStep {
            pressed: false,
            ..k
        }))
        .collect()
}

impl Default for QuickActionsConfigDto {
    fn default() -> Self {
        let presets = [
            ("desktop", "바탕화면", "Win+D", &[0x5b, 0x20][..]),
            ("switch", "창 전환", "Alt+Tab", &[0x38, 0x0f]),
            (
                "activity",
                "작업 관리자",
                "Ctrl+Shift+Esc",
                &[0x1d, 0x2a, 0x01],
            ),
            ("history", "클립보드 기록", "Win+V", &[0x5b, 0x2f]),
            ("capture", "화면 캡처", "Win+Shift+S", &[0x5b, 0x2a, 0x1f]),
            ("window-close", "창 닫기", "Alt+F4", &[0x38, 0x3e]),
        ];
        let actions = presets
            .into_iter()
            .enumerate()
            .map(|(i, (icon, label, display, keys))| QuickActionDto {
                id: icon.into(),
                label: label.into(),
                icon: icon.into(),
                icon_png: None,
                keys: chord(keys),
                keys_display: display.into(),
                local_shortcut: Some(format!("Ctrl+Alt+{}", i + 1)),
                double_click_confirm: icon == "window-close",
            })
            .collect();
        Self {
            mode: "drawer".into(),
            side: "right".into(),
            columns: 1,
            actions,
            move_window: MoveWindowDto::default(),
            viewer_shortcuts: ViewerShortcutsDto::default(),
        }
    }
}

fn valid_label(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control)
}

// Only a bounded, decoded 64x64 canvas snapshot reaches the store. Never
// interpret a caller-supplied icon value as a path, URL, or SVG.
fn valid_icon(name: &str, encoded: Option<&str>) -> bool {
    if !valid_label(name, 64)
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return false;
    }
    let Some(encoded) = encoded else { return true };
    if encoded.len() > MAX_ICON_BASE64 {
        return false;
    }
    let Ok(bytes) = STANDARD.decode(encoded) else {
        return false;
    };
    let mut cursor = Cursor::new(&bytes);
    let mut decoder = png::Decoder::new_with_limits(&mut cursor, png::Limits { bytes: 256 * 1024 });
    decoder.ignore_checksums(false);
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    let Ok(header) = decoder.read_header_info() else {
        return false;
    };
    if (header.width, header.height) != (ICON_SIZE, ICON_SIZE)
        || header.bit_depth != png::BitDepth::Eight
        || !matches!(
            header.color_type,
            png::ColorType::Rgba | png::ColorType::Rgb
        )
    {
        return false;
    }
    let Ok(mut reader) = decoder.read_info() else {
        return false;
    };
    let mut pixels = [0; (ICON_SIZE * ICON_SIZE * 4) as usize];
    if reader.info().animation_control.is_some()
        || reader.output_buffer_size().is_none_or(|n| n > pixels.len())
        || reader.next_frame(&mut pixels).is_err()
        || reader.finish().is_err()
    {
        return false;
    }
    drop(reader);
    cursor.position() == bytes.len() as u64
}

// Match quick-actions.js. These identifiers are matched in the focused viewer,
// never interpreted as remote scancodes or passed to RegisterHotKey.
fn valid_physical_code(code: &str) -> bool {
    (2..=64).contains(&code.len())
        && code.as_bytes()[0].is_ascii_uppercase()
        && code.bytes().all(|c| c.is_ascii_alphanumeric())
        && !matches!(code.as_bytes(), [b'K', b'e', b'y', b'a'..=b'z'])
        && !code
            .strip_prefix("F0")
            .is_some_and(|s| s.bytes().all(|c| c.is_ascii_digit()))
        && !matches!(
            code,
            "Unidentified"
                | "Process"
                | "Digit"
                | "ControlLeft"
                | "ControlRight"
                | "AltLeft"
                | "AltRight"
                | "ShiftLeft"
                | "ShiftRight"
                | "MetaLeft"
                | "MetaRight"
        )
}

const MODIFIERS: [&str; 4] = ["Ctrl", "Alt", "Shift", "Win"];
const INVALID: &str = "Invalid local shortcut";

/// These keys are let go after many other things. That must never end the connection.
fn modifiers_only(shortcut: &str) -> bool {
    let last = shortcut.rsplit('+').next();
    last.is_some_and(|key| MODIFIERS.contains(&key))
}

fn canonical_shortcut(raw: &str) -> R<String> {
    if raw.is_empty() || raw.len() > "Ctrl+Alt+Shift+Win+".len() + 64 {
        return Err(INVALID.into());
    }
    let mut parts: Vec<_> = raw.split('+').collect();
    let code = if parts.last().is_some_and(|s| MODIFIERS.contains(s)) {
        None // A standalone modifier or a modifier-only chord.
    } else {
        parts.pop()
    };
    let mods: Vec<_> = MODIFIERS
        .into_iter()
        .filter(|m| parts.contains(m))
        .collect();
    if mods.len() != parts.len() {
        return Err(INVALID.into());
    }
    let mut result = mods.join("+");
    if let Some(code) = code {
        // Normalize legacy aliases before checking for collisions.
        let physical = match code.as_bytes() {
            [b'A'..=b'Z'] => format!("Key{code}"),
            [b'0'..=b'9'] => format!("Digit{code}"),
            _ if valid_physical_code(code) => code.to_owned(),
            _ => return Err(INVALID.into()),
        };
        if !result.is_empty() {
            result.push('+');
        }
        result.push_str(&physical);
    }
    Ok(result)
}

impl QuickActionsConfigDto {
    fn validate(&mut self) -> R<()> {
        if !matches!(self.mode.as_str(), "drawer" | "pinned" | "hidden")
            || !matches!(self.side.as_str(), "left" | "right")
            || !matches!(self.columns, 1 | 2)
            || self.actions.len() > MAX_ACTIONS
            || usize::from(self.move_window.position) > self.actions.len()
            || !valid_label(&self.move_window.label, 64)
            || !valid_icon(&self.move_window.icon, self.move_window.icon_png.as_deref())
        {
            return Err("Invalid quick actions configuration".into());
        }
        let mut ids = HashSet::new();
        let mut shortcuts = HashSet::new();
        let keys = &mut self.viewer_shortcuts;
        if keys.disconnect.as_deref().is_some_and(modifiers_only) {
            return Err(INVALID.into());
        }
        for shortcut in [
            &mut keys.toolbar,
            &mut keys.cycle,
            &mut keys.monitor1,
            &mut keys.monitor2,
            &mut keys.monitor3,
            &mut keys.monitor4,
            &mut keys.dock,
            &mut keys.search,
            &mut keys.disconnect,
            &mut self.move_window.local_shortcut,
        ]
        .into_iter()
        .flatten()
        {
            *shortcut = canonical_shortcut(shortcut)?;
            if !shortcuts.insert(shortcut.clone()) {
                return Err("Duplicate local shortcut".into());
            }
        }
        // A client binding shadows a peer shortcut without destroying the
        // user's original binding. Each scope must be unique within itself.
        shortcuts.clear();
        for action in &mut self.actions {
            if !valid_label(&action.id, 96)
                || !ids.insert(&action.id)
                || !valid_label(&action.label, 64)
                || !valid_label(&action.keys_display, 128)
                || !valid_icon(&action.icon, action.icon_png.as_deref())
                || !crate::host::valid_action(&action.keys)
            {
                return Err("Invalid or forbidden quick action".into());
            }
            if let Some(shortcut) = &mut action.local_shortcut {
                *shortcut = canonical_shortcut(shortcut)?;
                if !shortcuts.insert(shortcut.clone()) {
                    return Err("Duplicate local shortcut".into());
                }
            }
        }
        Ok(())
    }

    /// Whether `before`, the stored settings, already gave the reserved key to the same
    /// commands. Such settings still load and save; only a new assignment is refused.
    fn adds_reserved_key(&self, before: &Self) -> bool {
        let has = |key: &Option<String>| key.as_deref() == Some(RESERVED_KEY);
        let shared = |config: &Self| {
            let keys = &config.viewer_shortcuts;
            [
                has(&keys.toolbar),
                has(&keys.cycle),
                has(&keys.monitor1),
                has(&keys.monitor2),
                has(&keys.monitor3),
                has(&keys.monitor4),
                has(&keys.dock),
                has(&keys.search),
                has(&keys.disconnect),
                has(&config.move_window.local_shortcut),
            ]
        };
        let had = |id: &str| {
            let mut stored = before.actions.iter();
            stored.any(|a| a.id == id && has(&a.local_shortcut))
        };
        shared(self)
            .into_iter()
            .zip(shared(before))
            .any(|(now, before)| now && !before)
            || self
                .actions
                .iter()
                .any(|a| has(&a.local_shortcut) && !had(&a.id))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClientShortcuts {
    viewer: ViewerShortcutsDto,
    move_key: Option<String>,
}

impl Default for ClientShortcuts {
    fn default() -> Self {
        Self {
            viewer: ViewerShortcutsDto::default(),
            move_key: Some(DEFAULT_MOVE_KEY.into()),
        }
    }
}

impl ClientShortcuts {
    fn from_config(config: &QuickActionsConfigDto) -> Self {
        Self {
            viewer: config.viewer_shortcuts.clone(),
            move_key: config.move_window.local_shortcut.clone(),
        }
    }

    fn apply(&self, config: &mut QuickActionsConfigDto) {
        config.viewer_shortcuts.clone_from(&self.viewer);
        config.move_window.local_shortcut.clone_from(&self.move_key);
    }
}

#[derive(Serialize, Deserialize)]
struct Store {
    version: u8,
    #[serde(default)]
    shortcuts: Option<ClientShortcuts>,
    #[serde(serialize_with = "write_peer_actions")]
    peers: BTreeMap<String, QuickActionsConfigDto>,
}

// The live DTO contains both scopes for optimistic concurrency. Omit the
// client bindings from every peer record and retain old icon metadata only.
fn write_peer_actions<S: serde::Serializer>(
    peers: &BTreeMap<String, QuickActionsConfigDto>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Peer<'a> {
        mode: &'a str,
        side: &'a str,
        columns: u8,
        actions: &'a [QuickActionDto],
        #[serde(skip_serializing_if = "Option::is_none")]
        move_window: Option<MoveWindowDto>,
    }
    let mut map = serializer.serialize_map(Some(peers.len()))?;
    for (key, config) in peers {
        let legacy = &config.move_window;
        let move_window = (legacy.position != 0
            || legacy.label != "창 옮기기"
            || legacy.icon != "window"
            || legacy.icon_png.is_some())
        .then(|| MoveWindowDto {
            local_shortcut: None,
            ..legacy.clone()
        });
        map.serialize_entry(
            key,
            &Peer {
                mode: &config.mode,
                side: &config.side,
                columns: config.columns,
                actions: &config.actions,
                move_window,
            },
        )?;
    }
    map.end()
}

impl Store {
    fn upgrade(&mut self) -> R<()> {
        match self.version {
            STORE_VERSION if self.shortcuts.is_some() => return Ok(()),
            1..=4 => {}
            _ => return Err("Unsupported quick actions version".into()),
        }
        // Legacy stores have no modification dates. Prefer the first customized
        // set in stable peer-key order, independent of which viewer opens first.
        let defaults = ClientShortcuts::default();
        let mut shared = defaults.clone();
        for config in self.peers.values() {
            let mut candidate = ClientShortcuts::from_config(config);
            if self.version < 3
                && matches!(
                    candidate.move_key.as_deref(),
                    Some("Ctrl+Alt+KeyG" | "Ctrl+Alt+G")
                )
            {
                candidate.move_key.clone_from(&defaults.move_key);
            }
            if candidate != defaults {
                // Invalid data in an unrelated legacy record must not disable
                // all shortcuts or require decoding that peer's custom icons.
                let mut check = QuickActionsConfigDto::default();
                candidate.apply(&mut check);
                if check.validate().is_ok() {
                    shared = ClientShortcuts::from_config(&check);
                    break;
                }
            }
        }
        self.shortcuts = Some(shared);
        self.version = STORE_VERSION;
        Ok(())
    }
}

struct Snapshot {
    peer: String,
    label: String,
    digest: [u8; 32],
}

enum Access {
    Read,
    Save(Box<QuickActionsConfigDto>, [u8; 32]),
    Run,
}

// Bound stale labels left by destroyed windows. An evicted window must reload.
const MAX_SNAPSHOTS: usize = 64;
const RELOAD: &str =
    "빠른 액션 설정이 변경되었거나 만료되었습니다. 창을 새로고침한 후 다시 시도하세요.";
const FILE_FAILED: &str = "[td:actions.fileFailed] Quick actions file cannot be read or written";
static SNAPSHOTS: Mutex<VecDeque<Snapshot>> = Mutex::new(VecDeque::new());

#[cfg(test)]
pub(crate) fn lock_detach_binding_for_test() -> impl Drop {
    SNAPSHOTS.lock().unwrap()
}

fn digest(config: &QuickActionsConfigDto) -> R<[u8; 32]> {
    let bytes = serde_json::to_vec(config).map_err(|e| e.to_string())?;
    Ok(Sha256::digest(bytes).into())
}

/// The text of Windows is for the log. The page has a sentence of its own.
fn file_failed(error: impl std::fmt::Display) -> String {
    tracing::warn!(%error, "cannot use the quick actions file");
    FILE_FAILED.into()
}

fn path(app: &AppHandle) -> R<PathBuf> {
    let dir = app
        .path()
        .local_data_dir()
        .map_err(file_failed)?
        .join("TailnetDesk");
    fs::create_dir_all(&dir).map_err(file_failed)?;
    Ok(dir.join("quick-actions.json"))
}

fn config_at(path: &Path, peer: &str, label: &str, access: Access) -> R<QuickActionsConfigDto> {
    let mut snapshots = SNAPSHOTS.lock().map_err(|_| "Quick actions unavailable")?;
    let read = storage::content(path, MAX_STORE_BYTES).map_err(file_failed)?;
    let mut store: Store = match &read {
        None => Store {
            version: STORE_VERSION,
            shortcuts: Some(ClientShortcuts::default()),
            peers: BTreeMap::new(),
        },
        Some(data) => serde_json::from_slice(data).map_err(|_| "Unreadable quick actions file")?,
    };
    // Keep reads side-effect free. Migration is committed with the next save.
    store.upgrade()?;
    let mut config = store.peers.remove(peer).unwrap_or_default();
    store
        .shortcuts
        .as_ref()
        .ok_or("Missing client shortcuts")?
        .apply(&mut config);
    // An earlier version has saved it. The page reads it as none too, and both have to agree.
    config
        .viewer_shortcuts
        .disconnect
        .take_if(|key| modifiers_only(key));
    config.validate()?;
    let previous = snapshots
        .iter()
        .position(|s| s.peer == peer && s.label == label);
    let mut hash = digest(&config)?;
    if !matches!(access, Access::Read) && previous.is_none_or(|i| snapshots[i].digest != hash) {
        return Err(RELOAD.into());
    }
    if let Access::Save(update, expected) = access {
        // A background read may already have advanced this window's snapshot.
        // The editor must still be based on what was on disk when editing began.
        if expected != hash {
            return Err(RELOAD.into());
        }
        let before = std::mem::replace(&mut config, *update);
        config.validate()?;
        if config.adds_reserved_key(&before) {
            return Err("[td:actions.reservedKey] Reserved local shortcut".into());
        }
        hash = digest(&config)?;
        store.shortcuts = Some(ClientShortcuts::from_config(&config));
        store.peers.insert(peer.to_owned(), config);
        let bytes = serde_json::to_vec(&store).map_err(|e| e.to_string())?;
        if !storage::save_over(path, read.as_deref(), &bytes, MAX_STORE_BYTES)
            .map_err(file_failed)?
        {
            return Err(RELOAD.into());
        }
        config = store.peers.remove(peer).ok_or("Missing quick actions")?;
    }
    if let Some(index) = previous {
        snapshots.remove(index);
    } else if snapshots.len() >= MAX_SNAPSHOTS {
        snapshots.pop_front();
    }
    snapshots.push_back(Snapshot {
        peer: peer.into(),
        label: label.into(),
        digest: hash,
    });
    // Keep the native binding in the same order as reads and saves of the shared config.
    crate::viewer::magnet::set_detach_key(config.viewer_shortcuts.detach);
    Ok(config)
}

fn peer_key(state: &AppState, label: &str, peer_id: &str) -> R<String> {
    if label == "main" {
        return storage::known_peer_key(peer_id);
    }
    let guard = state.lock()?;
    for (id, session) in &guard.viewers {
        if let Some(peer) = &session.peer {
            if peer.peer_id == peer_id && guard.check_viewer(label, id).is_ok() {
                return Ok(storage::key(&peer.tailnet_name, &peer.peer_id));
            }
        }
    }
    Err("Wrong viewer".into())
}

#[tauri::command]
pub async fn get_quick_actions(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    peer_id: String,
) -> R<QuickActionsConfigDto> {
    let state = state.inner().clone();
    crate::transport::blocking(move || {
        let key = peer_key(&state, window.label(), &peer_id)?;
        config_at(&path(&app)?, &key, window.label(), Access::Read)
    })
    .await
}

#[tauri::command]
pub async fn save_quick_actions(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    peer_id: String,
    config: QuickActionsConfigDto,
    expected: QuickActionsConfigDto,
) -> R<QuickActionsConfigDto> {
    let state = state.inner().clone();
    crate::transport::blocking(move || {
        let key = peer_key(&state, window.label(), &peer_id)?;
        let mut expected = expected;
        expected.validate()?;
        let saved = config_at(
            &path(&app)?,
            &key,
            window.label(),
            Access::Save(Box::new(config), digest(&expected)?),
        )?;
        if ClientShortcuts::from_config(&expected) != ClientShortcuts::from_config(&saved) {
            // Each viewer reloads only its own peer data. No peer ID or binding
            // values are shared between connections in this notification.
            let _ = app.emit(
                "tailnet://quick-actions-changed",
                serde_json::json!({ "shared": true }),
            );
            return Ok(saved);
        }
        let mut targets = vec![String::from("main")];
        if let Ok(inner) = state.lock() {
            for session in inner.viewers.values() {
                if session.peer.as_ref().is_some_and(|peer| {
                    peer.peer_id == peer_id
                        && storage::key(&peer.tailnet_name, &peer.peer_id) == key
                }) {
                    targets.extend(session.window_monitors.keys().cloned());
                }
            }
        }
        // A window closing after the commit must not turn a successful save into an error.
        let payload = serde_json::json!({ "peerId": peer_id });
        for label in targets {
            let _ = app.emit_to(label, "tailnet://quick-actions-changed", &payload);
        }
        Ok(saved)
    })
    .await
}

#[tauri::command]
pub async fn run_quick_action(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    action_id: String,
) -> R<bool> {
    let state = state.inner().clone();
    crate::transport::blocking(move || {
        let key = {
            let guard = state.lock()?;
            guard.check_viewer(window.label(), &session_id)?;
            let session = guard.viewer(&session_id)?;
            if !session.allows_input() || session.info.active_desktop != DesktopKind::Default {
                return Err("Remote control unavailable".into());
            }
            if !session
                .info
                .capabilities
                .iter()
                .any(|c| c == EXT_QUICK_ACTION_CHORD)
            {
                return Err("Host does not support quick actions".into());
            }
            let peer = session.peer.as_ref().ok_or("Missing verified peer")?;
            storage::key(&peer.tailnet_name, &peer.peer_id)
        };
        let action = config_at(&path(&app)?, &key, window.label(), Access::Run)?
            .actions
            .into_iter()
            .find(|item| item.id == action_id)
            .ok_or("Unknown quick action")?;
        let Some(hwnd) = crate::focus::window_hwnd_if_focused(&window) else {
            return Err("Focused viewer required".into());
        };
        state.quick_action(window.label(), &session_id, action.keys, || {
            crate::focus::hwnd_is_foreground(hwnd)
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn icon_png(width: u32, height: u32) -> String {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&vec![42; (width * height * 4) as usize])
            .unwrap();
        writer.finish().unwrap();
        STANDARD.encode(bytes)
    }

    #[test]
    fn custom_icons_are_static_bounded_png_copies() {
        let png = icon_png(64, 64);
        assert!(valid_icon("desktop", Some(&png)));
        assert!(!valid_icon("desktop", Some(&icon_png(63, 64))));
        assert!(!valid_icon("desktop", Some(&icon_png(64, 65))));
        assert!(!valid_icon("desktop", Some("file:///icon.png")));
        assert!(!valid_icon(
            "desktop",
            Some(&"a".repeat(MAX_ICON_BASE64 + 1))
        ));
        assert!(!valid_icon("../desktop", None));
        let mut corrupted = STANDARD.decode(&png).unwrap();
        corrupted.push(0);
        assert!(!valid_icon("desktop", Some(&STANDARD.encode(&corrupted))));
        corrupted.truncate(corrupted.len() - 16);
        assert!(!valid_icon("desktop", Some(&STANDARD.encode(&corrupted))));
        let mut damaged = STANDARD.decode(&png).unwrap();
        damaged[42] ^= 0x80;
        assert!(!valid_icon("desktop", Some(&STANDARD.encode(damaged))));
    }

    #[test]
    fn move_shortcut_is_local_unique_and_editable() {
        let mut config = QuickActionsConfigDto::default();
        assert_eq!(config.move_window.local_shortcut.as_deref(), Some("F8"));
        config.actions[0].local_shortcut = Some("F8".into());
        config.validate().unwrap(); // Client shortcut takes precedence.
        config.move_window.local_shortcut = None;
        config.validate().unwrap();
        config.actions[0].local_shortcut = Some("Ctrl+Alt+G".into());
        config.move_window.local_shortcut = Some("Ctrl+Alt+KeyG".into());
        config.validate().unwrap();
        config.move_window.local_shortcut = None;
        config.validate().unwrap();
        assert_eq!(
            config.actions[0].local_shortcut.as_deref(),
            Some("Ctrl+Alt+KeyG")
        );
        config.move_window.local_shortcut = Some("Ctrl+Alt+Home".into());
        assert!(config.validate().is_err());
        config.move_window.local_shortcut = Some("Ctrl+Alt+F10".into());
        config.validate().unwrap();
        config.move_window.position = 7;
        assert!(config.validate().is_err());
        let mut forged = serde_json::to_value(&config.move_window).unwrap();
        forged["keys"] = serde_json::json!([]);
        assert!(serde_json::from_value::<MoveWindowDto>(forged).is_err());
    }

    #[test]
    fn v1_full_list_is_upgraded_losslessly_and_only_on_save() {
        let path =
            std::env::temp_dir().join(format!("tnd-actions-{}.json", rand::random::<u128>()));
        let mut old = serde_json::to_value(QuickActionsConfigDto::default()).unwrap();
        old.as_object_mut().unwrap().remove("moveWindow");
        let mut legacy_action = old["actions"][0].clone();
        legacy_action["localShortcut"] = serde_json::Value::Null;
        old["actions"] = serde_json::Value::Array(
            (0..16)
                .map(|i| {
                    legacy_action["id"] = format!("legacy-{i}").into();
                    legacy_action.clone()
                })
                .collect(),
        );
        let disk = serde_json::to_vec(&serde_json::json!({
            "version": 1, "peers": { "a": old, "b": old }
        }))
        .unwrap();
        fs::write(&path, &disk).unwrap();
        let access = |peer, op| config_at(&path, peer, "viewer-legacy", op);
        let mut a = access("a", Access::Read).unwrap();
        let original = digest(&a).unwrap();
        assert_eq!(a.actions.len(), MAX_ACTIONS);
        assert_eq!(a.move_window.local_shortcut.as_deref(), Some("F8"));
        assert_eq!(serde_json::to_value(&a.actions).unwrap(), old["actions"]);
        assert_eq!(fs::read(&path).unwrap(), disk);
        a.move_window.position = 16;
        a.move_window.local_shortcut = None;
        a.move_window.icon_png = Some(icon_png(64, 64));
        a.actions[15].icon_png = Some(icon_png(64, 64));
        access("a", Access::Save(Box::new(a), original)).unwrap();
        let saved = fs::read(&path).unwrap();
        assert_eq!(
            serde_json::from_slice::<Store>(&saved).unwrap().version,
            STORE_VERSION
        );
        let b = access("b", Access::Read).unwrap();
        assert_eq!(serde_json::to_value(&b.actions).unwrap(), old["actions"]);
        assert_eq!(b.move_window.position, 0);
        assert!(b.move_window.icon_png.is_none());
        let mut a = access("a", Access::Read).unwrap();
        let original = digest(&a).unwrap();
        assert_eq!(a.move_window.position, 16);
        assert!(a.move_window.local_shortcut.is_none());
        assert!(a.move_window.icon_png.is_some());
        assert!(a.actions[15].icon_png.take().is_some());
        assert_eq!(serde_json::to_value(&a.actions).unwrap(), old["actions"]);
        a.move_window.icon_png = Some("damaged".into());
        assert!(access("a", Access::Save(Box::new(a), original)).is_err());
        assert_eq!(fs::read(&path).unwrap(), saved);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn v2_upgrades_only_the_move_default_across_viewers_and_peers() {
        let path =
            std::env::temp_dir().join(format!("tnd-actions-{}.json", rand::random::<u128>()));
        let mut preset = QuickActionsConfigDto::default();
        preset.validate().unwrap();
        let mut old = serde_json::to_value(preset).unwrap();
        old["moveWindow"]["localShortcut"] = "Ctrl+Alt+KeyG".into();
        old["moveWindow"]["label"] = "Personal label".into();
        old["moveWindow"]["position"] = 2.into();
        old["moveWindow"]["iconPng"] = icon_png(64, 64).into();
        old["mode"] = "hidden".into();
        old["side"] = "left".into();
        old["columns"] = 2.into();
        let mut alias = old.clone();
        alias["moveWindow"]["localShortcut"] = "Ctrl+Alt+G".into();
        let disk = serde_json::to_vec(&serde_json::json!({
            "version": 2, "peers": { "a": old, "b": alias }
        }))
        .unwrap();
        fs::write(&path, &disk).unwrap();
        let access = |peer, label, op| config_at(&path, peer, label, op);
        let mut a = access("a", "v2-a", Access::Read).unwrap();
        let b = access("b", "v2-b", Access::Read).unwrap();
        let revision = digest(&a).unwrap();
        old["moveWindow"]["localShortcut"] = "F8".into();
        assert_eq!(serde_json::to_value(&a).unwrap(), old);
        assert_eq!(serde_json::to_value(&b).unwrap(), old);
        access("a", "v2-stale", Access::Read).unwrap();
        assert_eq!(fs::read(&path).unwrap(), disk);

        // Explicitly setting the former default after migration must survive reload.
        a.move_window.local_shortcut = Some("Ctrl+Alt+KeyG".into());
        access("a", "v2-a", Access::Save(Box::new(a), revision)).unwrap();
        assert!(matches!(access("a", "v2-stale", Access::Run), Err(e) if e == RELOAD));
        assert!(
            matches!(access("b", "v2-b", Access::Save(Box::new(b), revision)), Err(e) if e == RELOAD)
        );
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], STORE_VERSION);
        assert_eq!(saved["shortcuts"]["moveKey"], "Ctrl+Alt+KeyG");
        assert!(saved["peers"]["b"].get("viewerShortcuts").is_none());
        assert_eq!(saved["peers"]["b"]["actions"], old["actions"]);
        assert_eq!(
            saved["peers"]["a"]["moveWindow"]["iconPng"],
            old["moveWindow"]["iconPng"]
        );
        let a = access("a", "v2-a", Access::Read).unwrap();
        assert_eq!(
            a.move_window.local_shortcut.as_deref(),
            Some("Ctrl+Alt+KeyG")
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn default_presets_and_forbidden_chords() {
        let mut config = QuickActionsConfigDto::default();
        config.validate().unwrap();
        assert_eq!(config.actions.len(), 6);
        assert!(config.actions[5].double_click_confirm);
        assert_eq!(config.actions[0].keys[0].scancode, 0x5b);
        assert!(config.actions[0].keys[0].extended);
        for keys in [chord(&[0x1d, 0x38, 0x53]), chord(&[0x5b, 0x26]), vec![]] {
            config.actions[0].keys = keys;
            assert!(config.validate().is_err());
        }
        config.actions[0].keys = chord(&[0x5b, 0x20]);
        config.actions[0].local_shortcut = Some("Ctrl+Alt+2".into());
        assert!(config.validate().is_err());
    }

    #[test]
    fn viewer_shortcuts_are_unique_but_can_shadow_peer_actions() {
        let mut config = QuickActionsConfigDto::default();
        config.viewer_shortcuts.search = Some("Ctrl+Alt+KeyQ".into());
        assert!(config.validate().is_err());
        config.viewer_shortcuts.dock = None;
        config.validate().unwrap();
        config.viewer_shortcuts.monitor3 = Some("F8".into());
        assert!(config.validate().is_err());
        config.viewer_shortcuts.monitor3 = Some("Ctrl+Alt+1".into());
        config.validate().unwrap();
        assert_eq!(
            config.actions[0].local_shortcut,
            config.viewer_shortcuts.monitor3
        );
        config.viewer_shortcuts.monitor3 = Some("Ctrl+Alt+Digit0".into());
        config.validate().unwrap();
        let mut saved = serde_json::to_value(config).unwrap();
        saved["viewerShortcuts"]["detach"] = "Win".into();
        assert!(serde_json::from_value::<QuickActionsConfigDto>(saved).is_err());
    }

    #[test]
    fn the_disconnect_shortcut_is_optional_unique_and_unknown_to_older_files() {
        let mut config = QuickActionsConfigDto::default();
        assert_eq!(config.viewer_shortcuts.disconnect, None);
        config.viewer_shortcuts.disconnect = Some("Ctrl+Alt+KeyQ".into());
        assert_eq!(config.validate().unwrap_err(), "Duplicate local shortcut");
        config.viewer_shortcuts.disconnect = Some("Ctrl+Alt+End".into());
        config.validate().unwrap();

        // What an older version has saved, and can read again.
        let saved = serde_json::json!({
            "version": STORE_VERSION,
            "peers": {},
            "shortcuts": {"moveKey": null, "viewer": {
                "toolbar": "Ctrl+Alt+Home", "cycle": null, "monitor1": null,
                "monitor2": null, "monitor3": null, "monitor4": null,
                "dock": null, "search": null, "detach": "Ctrl"
            }}
        });
        let mut store: Store = serde_json::from_value(saved.clone()).unwrap();
        store.upgrade().unwrap();
        assert_eq!(serde_json::to_value(&store).unwrap(), saved);
        let shortcuts = store.shortcuts.as_mut().unwrap();
        assert_eq!(shortcuts.viewer.disconnect, None);

        shortcuts.viewer.disconnect = Some("Ctrl+Alt+End".into());
        let saved = serde_json::to_vec(&store).unwrap();
        let store: Store = serde_json::from_slice(&saved).unwrap();
        let viewer = store.shortcuts.unwrap().viewer;
        assert_eq!(viewer.disconnect.as_deref(), Some("Ctrl+Alt+End"));
    }

    #[test]
    fn a_disconnect_shortcut_of_modifiers_only_is_read_as_none_and_never_saved() {
        let path = std::env::temp_dir().join(format!(
            "tnd-actions-disconnect-{:032x}.json",
            rand::random::<u128>()
        ));
        let access = |op| config_at(&path, "peer", "disconnect-modifiers", op);
        for stored in ["Alt", "Ctrl+Shift"] {
            // As an earlier version saved it.
            let mut shortcuts = ClientShortcuts::default();
            shortcuts.viewer.disconnect = Some(stored.into());
            let store = Store {
                version: STORE_VERSION,
                shortcuts: Some(shortcuts),
                peers: BTreeMap::new(),
            };
            fs::write(&path, serde_json::to_vec(&store).unwrap()).unwrap();

            // The page sends back what it has read. Any other change must be possible.
            let mut config = access(Access::Read).unwrap();
            assert_eq!(config.viewer_shortcuts.disconnect, None);
            let before = digest(&config).unwrap();
            config.viewer_shortcuts.toolbar = Some("F2".into());
            let saved = access(Access::Save(Box::new(config), before)).unwrap();
            assert!(!fs::read_to_string(&path).unwrap().contains("disconnect"));

            let mut config = access(Access::Read).unwrap();
            config.viewer_shortcuts.disconnect = Some(stored.into());
            let before = digest(&saved).unwrap();
            let refused = access(Access::Save(Box::new(config), before));
            assert_eq!(refused.err().unwrap(), "Invalid local shortcut");
        }
        // Other commands may still have such a key.
        let mut config = QuickActionsConfigDto::default();
        config.viewer_shortcuts.cycle = Some("Alt".into());
        config.validate().unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn v3_custom_move_survives_and_viewer_defaults_work_without_a_store_rewrite() {
        let mut old = serde_json::to_value(QuickActionsConfigDto::default()).unwrap();
        old.as_object_mut().unwrap().remove("viewerShortcuts");
        old["moveWindow"]["localShortcut"] = "Ctrl+Alt+KeyG".into();
        let mut store: Store = serde_json::from_value(serde_json::json!({
            "version": 3, "peers": {"a": old}
        }))
        .unwrap();
        store.upgrade().unwrap();
        assert_eq!(
            store.shortcuts.as_ref().unwrap().move_key.as_deref(),
            Some("Ctrl+Alt+KeyG")
        );
        let cfg = store.peers.get_mut("a").unwrap();
        cfg.validate().unwrap();
        assert_eq!(
            cfg.move_window.local_shortcut.as_deref(),
            Some("Ctrl+Alt+KeyG")
        );
        assert_eq!(
            cfg.viewer_shortcuts.toolbar.as_deref(),
            Some("Ctrl+Alt+Home")
        );
        assert_eq!(
            cfg.viewer_shortcuts.monitor4.as_deref(),
            Some("Ctrl+Alt+Shift+Digit4")
        );
        assert_eq!(store.version, STORE_VERSION);
    }

    #[test]
    fn shared_keys_migrate_independently_of_first_viewer_and_invalidate_stale_peers() {
        let path =
            std::env::temp_dir().join(format!("tnd-actions-{}.json", rand::random::<u128>()));
        let mut a = QuickActionsConfigDto::default();
        a.validate().unwrap();
        let mut b = QuickActionsConfigDto::default();
        b.viewer_shortcuts.detach = crate::viewer::magnet::DetachKey::Shift;
        b.viewer_shortcuts.cycle = Some("Shift+ArrowRight".into());
        b.move_window.local_shortcut = None;
        b.actions[0].label = "B only".into();
        b.side = "left".into();
        b.validate().unwrap();
        let mut c = QuickActionsConfigDto::default();
        c.move_window.local_shortcut = Some("F9".into());
        let disk = serde_json::to_vec(&serde_json::json!({
            "version": 4, "peers": { "c": c, "a": a, "b": b }
        }))
        .unwrap();
        fs::write(&path, &disk).unwrap();
        let access = |peer, op| config_at(&path, peer, "client-bindings", op);
        let stale = access("c", Access::Read).unwrap();
        let old_hash = digest(&stale).unwrap();
        let mut fresh = access("new-peer", Access::Read).unwrap();
        assert!(fresh.move_window.local_shortcut.is_none());
        assert!(fresh.viewer_shortcuts.detach == crate::viewer::magnet::DetachKey::Shift);
        assert_eq!(
            fresh.viewer_shortcuts.cycle.as_deref(),
            Some("Shift+ArrowRight")
        );
        assert!(fresh.viewer_shortcuts == stale.viewer_shortcuts);
        assert_eq!(fs::read(&path).unwrap(), disk);
        let hash = digest(&fresh).unwrap();
        fresh.move_window.local_shortcut = Some("Ctrl+Alt+1".into());
        fresh.viewer_shortcuts.detach = crate::viewer::magnet::DetachKey::Ctrl;
        access("new-peer", Access::Save(Box::new(fresh), hash)).unwrap();
        assert!(matches!(access("c", Access::Run), Err(e) if e == RELOAD));
        assert!(
            matches!(access("c", Access::Save(Box::new(stale), old_hash)), Err(e) if e == RELOAD)
        );
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["shortcuts"]["moveKey"], "Ctrl+Alt+Digit1");
        assert_eq!(saved["shortcuts"]["viewer"]["detach"], "Ctrl");
        for id in ["a", "b", "c", "new-peer"] {
            let cfg = access(id, Access::Read).unwrap();
            assert_eq!(
                cfg.move_window.local_shortcut.as_deref(),
                Some("Ctrl+Alt+Digit1")
            );
            assert_eq!(
                cfg.actions[0].local_shortcut,
                cfg.move_window.local_shortcut
            );
            assert!(cfg.viewer_shortcuts.detach == crate::viewer::magnet::DetachKey::Ctrl);
            assert_eq!(cfg.side == "left", id == "b");
            assert_eq!(cfg.actions[0].label == "B only", id == "b");
            assert!(saved["peers"][id].get("viewerShortcuts").is_none());
            assert!(saved["peers"][id].get("moveWindow").is_none());
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn local_shortcuts_accept_physical_keys_and_arbitrary_modifiers() {
        for f in 1..=24 {
            let key = format!("F{f}");
            assert_eq!(canonical_shortcut(&key).unwrap(), key);
        }
        for key in [
            "Ctrl+Alt+F12",
            "Ctrl+Alt+KeyA",
            "Ctrl+Alt+Home",
            "Ctrl+Alt+Space",
            "Ctrl+Alt+Shift+Digit4",
            "Ctrl+Alt+Digit0",
            "Ctrl+F2",
            "Alt+F5",
            "Ctrl+Alt+Digit9",
            "Ctrl+Alt+Shift+KeyZ",
            "Ctrl+Alt+Shift+Digit5",
            "Ctrl+Alt+Shift+F1",
            "Ctrl+Shift+F10",
            "Alt+Shift+F2",
            "Alt+Shift+KeyF",
            "KeyG",
            "Digit0",
            "Lang1",
            "Lang2",
            "Numpad7",
            "Escape",
            "Backspace",
            "Delete",
            "Tab",
            "Ctrl",
            "Alt+Shift",
            "Ctrl+ArrowLeft",
            "Shift+Slash",
            "Alt+NumpadAdd",
            "Win+Semicolon",
            "Ctrl+Alt+Shift+Win+MediaPlayPause",
            "Alt+F4",
            "Ctrl+F4",
            "Ctrl+Alt+Delete",
            "Ctrl+Alt+Tab",
            "Ctrl+Alt+End",
            "Win+F1",
            "Ctrl+Alt+F13",
        ] {
            assert_eq!(canonical_shortcut(key).unwrap(), key);
        }
        for (alias, expected) in [
            ("G", "KeyG"),
            ("0", "Digit0"),
            ("Ctrl+Alt+G", "Ctrl+Alt+KeyG"),
            ("Ctrl+Alt+1", "Ctrl+Alt+Digit1"),
            ("Shift+Alt", "Alt+Shift"),
            ("Win+Shift+Ctrl+Z", "Ctrl+Shift+Win+KeyZ"),
        ] {
            assert_eq!(canonical_shortcut(alias).unwrap(), expected);
        }
    }

    #[test]
    fn malformed_or_aliased_duplicate_shortcuts_are_rejected() {
        for key in [
            "",
            "F0",
            "F01",
            "+F8",
            "Ctrl+",
            "Shift++KeyF",
            "Ctrl+Ctrl",
            "Alt+Alt+KeyG",
            "NotAModifier+KeyA",
            "KeyA+KeyB",
            "Ctrl+ Alt+Tab",
            "Unidentified",
            "Process",
            "ControlLeft",
            "Shift+MetaRight",
            "Alt+KeyA\n",
            "Ctrl+Shift+F01",
            "Ctrl+Alt+Shift+Keya",
        ] {
            assert!(canonical_shortcut(key).is_err(), "{key}");
        }
        assert!(canonical_shortcut(&"A".repeat(65)).is_err());
        let mut config = QuickActionsConfigDto::default();
        config.actions[1].local_shortcut = Some("Ctrl+Alt+Digit1".into());
        assert!(config.validate().is_err());
        config.actions[1].local_shortcut = Some("Alt+Ctrl+3".into());
        assert!(config.validate().is_err());
        config.actions[1].local_shortcut = Some("Shift+Win".into());
        config.actions[2].local_shortcut = Some("Win+Shift".into());
        assert!(config.validate().is_err());
    }

    #[test]
    fn saved_settings_are_scoped_and_invalid_changes_are_atomic() {
        let path =
            std::env::temp_dir().join(format!("tnd-actions-{}.json", rand::random::<u128>()));
        let first = storage::key("tailnet-a", "pc1");
        let second = storage::key("tailnet-b", "pc1");
        let mut config = config_at(&path, &first, "main", Access::Read).unwrap();
        let original = digest(&config).unwrap();
        assert!(!path.exists());
        config.columns = 2;
        config.actions.clear();
        config_at(
            &path,
            &first,
            "main",
            Access::Save(Box::new(config), original),
        )
        .unwrap();
        let other = config_at(&path, &second, "main", Access::Read).unwrap();
        config_at(
            &path,
            &second,
            "main",
            Access::Save(Box::new(other), original),
        )
        .unwrap();
        let mut first_config = config_at(&path, &first, "main", Access::Read).unwrap();
        assert_eq!(first_config.columns, 2);
        assert!(first_config.actions.is_empty());
        assert_eq!(
            config_at(&path, &second, "main", Access::Read)
                .unwrap()
                .columns,
            1
        );
        let data = fs::read(&path).unwrap();
        let original = digest(&first_config).unwrap();
        first_config.columns = 3;
        assert!(config_at(
            &path,
            &first,
            "main",
            Access::Save(Box::new(first_config), original)
        )
        .is_err());
        assert_eq!(fs::read(&path).unwrap(), data);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn oversized_quick_actions_refuse_reads_runs_and_stale_saves_until_restored() {
        let path =
            std::env::temp_dir().join(format!("tnd-large-actions-{:032x}", rand::random::<u128>()));
        let access = |op| config_at(&path, "peer", "main-large-file", op);
        let mut config = access(Access::Read).unwrap();
        let original = digest(&config).unwrap();
        config.columns = 2;
        let saved = access(Access::Save(Box::new(config), original)).unwrap();
        let before = digest(&saved).unwrap();
        let bytes = fs::read(&path).unwrap();
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_STORE_BYTES as u64 + 1)
            .unwrap();
        for operation in [
            Access::Read,
            Access::Run,
            Access::Save(Box::new(saved), before),
        ] {
            assert_eq!(access(operation).map(drop), Err(FILE_FAILED.into()));
        }
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            MAX_STORE_BYTES as u64 + 1
        );
        fs::write(&path, bytes).unwrap();
        assert_eq!(access(Access::Read).unwrap().columns, 2);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_file_that_another_program_holds_is_named_without_the_text_of_windows() {
        use std::os::windows::fs::OpenOptionsExt;
        const SHARE_READ_WRITE: u32 = 3;
        let path = std::env::temp_dir().join(format!("tnd-held-{:032x}", rand::random::<u128>()));
        let label = "main-held-file";
        let access = |op| config_at(&path, "peer", label, op).map(|config| config.columns);
        let save = |columns| {
            let mut config = config_at(&path, "peer", label, Access::Read).unwrap();
            let before = digest(&config).unwrap();
            config.columns = columns;
            access(Access::Save(Box::new(config), before))
        };
        let hold = |share| {
            let mut open = fs::OpenOptions::new();
            open.read(true).share_mode(share).open(&path).unwrap()
        };
        assert_eq!(save(2), Ok(2));
        // It can be read, but not replaced.
        let held = hold(SHARE_READ_WRITE);
        assert_eq!(save(1), Err(FILE_FAILED.into()));
        drop(held);
        let held = hold(0);
        assert_eq!(access(Access::Read), Err(FILE_FAILED.into()));
        drop(held);
        assert_eq!(access(Access::Read), Ok(2));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_newer_version_saved_by_the_program_that_held_the_file_stays() {
        use std::os::windows::fs::OpenOptionsExt;
        const SHARE_READ_WRITE: u32 = 3;
        let dir = std::env::temp_dir().join(format!("td-newer-{:032x}", rand::random::<u128>()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("quick-actions.json");
        let label = "main-newer-file";
        let load = || config_at(&path, "peer", label, Access::Read);
        let save = |columns| {
            let mut config = load().unwrap();
            let before = digest(&config).unwrap();
            config.columns = columns;
            let access = Access::Save(Box::new(config), before);
            config_at(&path, "peer", label, access).map(|config| config.columns)
        };
        let hold = || {
            let mut open = fs::OpenOptions::new();
            let open = open.read(true).share_mode(SHARE_READ_WRITE);
            open.open(&path).unwrap()
        };
        assert_eq!(save(2), Ok(2));
        // Held for a moment, but not changed.
        let held = hold();
        storage::refused::then(move || drop(held));
        assert_eq!(save(1), Ok(1));
        let old = fs::read_to_string(&path).unwrap();
        let newer = old.replace("\"columns\":1", "\"columns\":2");
        assert_ne!(newer, old);

        let (held, at, text) = (hold(), path.clone(), newer.clone());
        storage::refused::then(move || {
            drop(held);
            fs::write(at, text).unwrap();
        });
        assert_eq!(save(1), Err(RELOAD.into()));
        assert!(!storage::refused::is_waiting());
        assert_eq!(fs::read_to_string(&path).unwrap(), newer);
        assert_eq!(load().unwrap().columns, 2);
        // After that it can be saved again.
        assert_eq!(save(1), Ok(1));

        // A file that is there now but was not, and the other way round.
        let now = fs::read(&path).unwrap();
        assert_eq!(
            storage::save_over(&path, None, b"x", MAX_STORE_BYTES),
            Ok(false)
        );
        assert_eq!(fs::read(&path).unwrap(), now);
        fs::remove_file(&path).unwrap();
        assert_eq!(
            storage::save_over(&path, Some(&now), b"x", MAX_STORE_BYTES),
            Ok(false)
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "a file was left");
        assert_eq!(
            storage::save_over(&path, None, b"x", MAX_STORE_BYTES),
            Ok(true)
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_zoom_key_of_the_viewer_cannot_be_assigned_but_stored_ones_still_load() {
        let dir = std::env::temp_dir().join(format!("td-zoom-key-{:032x}", rand::random::<u128>()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("quick-actions.json");
        let label = "main-zoom-key";
        let load = || config_at(&path, "peer", label, Access::Read);
        let save = |config: QuickActionsConfigDto| {
            let before = digest(&load().unwrap()).unwrap();
            config_at(&path, "peer", label, Access::Save(Box::new(config), before))
        };
        type Assign = fn(&mut QuickActionsConfigDto, &str);
        let places: [Assign; 3] = [
            |c, key| c.actions[1].local_shortcut = Some(key.into()),
            |c, key| c.move_window.local_shortcut = Some(key.into()),
            |c, key| c.viewer_shortcuts.search = Some(key.into()),
        ];
        for assign in places {
            // The old spelling of the same key as well.
            for key in ["Ctrl+Alt+Z", RESERVED_KEY] {
                let mut config = load().unwrap();
                assign(&mut config, key);
                let error = save(config).err().unwrap();
                assert!(error.starts_with("[td:actions.reservedKey]"), "{error}");
            }
        }
        // A file of an earlier version that has it.
        save(load().unwrap()).unwrap();
        let stored = fs::read_to_string(&path).unwrap();
        let old = stored.replace("\"Ctrl+Alt+Digit2\"", "\"Ctrl+Alt+KeyZ\"");
        assert_ne!(old, stored);
        fs::write(&path, old).unwrap();
        let mut config = load().unwrap();
        assert_eq!(
            config.actions[1].local_shortcut.as_deref(),
            Some(RESERVED_KEY)
        );
        // Other changes can still be saved, also when the actions change places.
        config.actions.swap(1, 2);
        config.columns = 2;
        let mut config = save(config).unwrap();
        config.actions[2].local_shortcut = None;
        config.actions[1].local_shortcut = Some(RESERVED_KEY.into());
        assert!(save(config).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_window_must_reload_before_saving_or_running_the_same_action_id() {
        let path =
            std::env::temp_dir().join(format!("tnd-actions-{}.json", rand::random::<u128>()));
        let peer = storage::key("tailnet", "shared-pc");
        let access = |label, op| config_at(&path, &peer, label, op);
        let stale = access("viewer-a-w0", Access::Read).unwrap();
        let original = digest(&stale).unwrap();
        let mut revised = access("viewer-a-w1", Access::Read).unwrap();
        revised.actions[0].keys = chord(&[0x38, 0x0f]);
        access("viewer-a-w1", Access::Save(Box::new(revised), original)).unwrap();
        assert!(access("viewer-a-w1", Access::Run).is_ok());
        assert!(matches!(access("viewer-a-w0", Access::Run), Err(e) if e == RELOAD));
        assert!(matches!(access("unread", Access::Run), Err(e) if e == RELOAD));
        let fresh = access("viewer-a-w0", Access::Read).unwrap();
        // Simulate a change notification winning the race against a stale save.
        assert!(
            matches!(access("viewer-a-w0", Access::Save(Box::new(stale), original)), Err(e) if e == RELOAD)
        );
        let revision = digest(&fresh).unwrap();
        assert_eq!(fresh.actions[0].keys, chord(&[0x38, 0x0f]));
        assert!(access("viewer-a-w0", Access::Run).is_ok());
        assert!(access("viewer-a-w0", Access::Save(Box::new(fresh), revision)).is_ok());
        fs::remove_file(path).unwrap();
    }
}
