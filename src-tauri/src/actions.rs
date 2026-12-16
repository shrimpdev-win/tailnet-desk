//! Per-peer shortcuts. Only a stored, validated chord may cross the IPC boundary.
use crate::{
    state::{AppState, R},
    storage,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};
use tailnet_desk_protocol::{DesktopKind, InputEvent, KeyChordStep, EXT_QUICK_ACTION_CHORD};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuickActionDto {
    id: String,
    label: String,
    icon: String,
    keys: Vec<KeyChordStep>,
    keys_display: String,
    local_shortcut: Option<String>,
    #[serde(default)]
    double_click_confirm: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuickActionsConfigDto {
    mode: String,
    side: String,
    columns: u8,
    actions: Vec<QuickActionDto>,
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
        }
    }
}

fn valid_label(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control)
}

fn canonical_shortcut(raw: &str) -> R<String> {
    let (mods, code) = raw.rsplit_once('+').ok_or("Invalid local shortcut")?;
    let function = matches!(
        code.as_bytes(),
        [b'F', b'1'..=b'9'] | [b'F', b'1', b'0'..=b'2']
    );
    let valid = match mods {
        "Ctrl+Alt" => {
            if matches!(code.as_bytes(), [b'1'..=b'9']) {
                return Ok(format!("{mods}+Digit{code}"));
            }
            function
                || matches!(
                    code.strip_prefix("Digit").map(str::as_bytes),
                    Some([b'1'..=b'9'])
                )
        }
        "Ctrl+Alt+Shift" => {
            function
                || matches!(
                    code.strip_prefix("Key").map(str::as_bytes),
                    Some([b'A'..=b'Z'])
                )
                || matches!(
                    code.strip_prefix("Digit").map(str::as_bytes),
                    Some([b'5'..=b'9'])
                )
        }
        "Alt+Shift" | "Ctrl+Shift" => function,
        _ => false,
    };
    valid
        .then(|| raw.to_owned())
        .ok_or_else(|| "Invalid local shortcut".into())
}

impl QuickActionsConfigDto {
    fn validate(&mut self) -> R<()> {
        if !matches!(self.mode.as_str(), "drawer" | "pinned" | "hidden")
            || !matches!(self.side.as_str(), "left" | "right")
            || !matches!(self.columns, 1 | 2)
            || self.actions.len() > 16
        {
            return Err("Invalid quick actions configuration".into());
        }
        let mut ids = HashSet::new();
        let mut shortcuts = HashSet::new();
        for action in &mut self.actions {
            if !valid_label(&action.id, 96)
                || !ids.insert(&action.id)
                || !valid_label(&action.label, 64)
                || !valid_label(&action.keys_display, 128)
                || !valid_label(&action.icon, 64)
                || !action
                    .icon
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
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
}

#[derive(Serialize, Deserialize)]
struct Store {
    version: u8,
    peers: BTreeMap<String, QuickActionsConfigDto>,
}

struct Snapshot {
    peer: String,
    label: String,
    digest: [u8; 32],
}

enum Access {
    Read,
    Save(QuickActionsConfigDto),
    Run,
}

// Bound stale labels left by destroyed windows. An evicted window must reload.
const MAX_SNAPSHOTS: usize = 64;
const RELOAD: &str =
    "빠른 액션 설정이 변경되었거나 만료되었습니다. 창을 새로고침한 후 다시 시도하세요.";
static SNAPSHOTS: Mutex<VecDeque<Snapshot>> = Mutex::new(VecDeque::new());

fn digest(config: &QuickActionsConfigDto) -> R<[u8; 32]> {
    let bytes = serde_json::to_vec(config).map_err(|e| e.to_string())?;
    Ok(Sha256::digest(bytes).into())
}

fn path(app: &AppHandle) -> R<PathBuf> {
    let dir = app
        .path()
        .local_data_dir()
        .map_err(|e| e.to_string())?
        .join("TailnetDesk");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("quick-actions.json"))
}

fn config_at(path: &Path, peer: &str, label: &str, access: Access) -> R<QuickActionsConfigDto> {
    let mut snapshots = SNAPSHOTS.lock().map_err(|_| "Quick actions unavailable")?;
    let mut store: Store = match fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Store {
            version: 1,
            peers: BTreeMap::new(),
        },
        Err(e) => return Err(e.to_string()),
        Ok(data) => serde_json::from_slice(&data).map_err(|_| "Unreadable quick actions file")?,
    };
    if store.version != 1 {
        return Err("Unsupported quick actions version".into());
    }
    let mut config = store.peers.remove(peer).unwrap_or_default();
    config.validate()?;
    let previous = snapshots
        .iter()
        .position(|s| s.peer == peer && s.label == label);
    let mut hash = digest(&config)?;
    if !matches!(access, Access::Read) && previous.is_none_or(|i| snapshots[i].digest != hash) {
        return Err(RELOAD.into());
    }
    if let Access::Save(update) = access {
        config = update;
        config.validate()?;
        hash = digest(&config)?;
        store.peers.insert(peer.to_owned(), config);
        storage::save(
            path,
            &serde_json::to_vec(&store).map_err(|e| e.to_string())?,
        )?;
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

#[tauri::command(async)]
pub fn get_quick_actions(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    peer_id: String,
) -> R<QuickActionsConfigDto> {
    let key = peer_key(&state, window.label(), &peer_id)?;
    config_at(&path(&app)?, &key, window.label(), Access::Read)
}

#[tauri::command(async)]
pub fn save_quick_actions(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    peer_id: String,
    config: QuickActionsConfigDto,
) -> R<QuickActionsConfigDto> {
    let key = peer_key(&state, window.label(), &peer_id)?;
    let saved = config_at(&path(&app)?, &key, window.label(), Access::Save(config))?;
    let mut targets = vec![String::from("main")];
    if let Ok(inner) = state.lock() {
        for session in inner.viewers.values() {
            if session.peer.as_ref().is_some_and(|peer| {
                peer.peer_id == peer_id && storage::key(&peer.tailnet_name, &peer.peer_id) == key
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
}

#[tauri::command(async)]
pub fn run_quick_action(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    action_id: String,
) -> R<bool> {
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
    if !window.is_focused().map_err(|e| e.to_string())? {
        return Err("Focused viewer required".into());
    }
    state.lock()?.check_viewer(window.label(), &session_id)?;
    state.input(&session_id, InputEvent::KeyChord { steps: action.keys })
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn shortcuts_are_canonical_and_reserved_keys_are_not_bindable() {
        for key in [
            "Ctrl+Alt+F12",
            "Ctrl+Alt+Digit9",
            "Ctrl+Alt+Shift+KeyZ",
            "Ctrl+Alt+Shift+Digit5",
            "Ctrl+Alt+Shift+F1",
            "Ctrl+Shift+F10",
            "Alt+Shift+F2",
        ] {
            assert_eq!(canonical_shortcut(key).unwrap(), key);
        }
        for key in [
            "Ctrl+Alt+KeyA",
            "Ctrl+Alt+M",
            "Ctrl+Alt+Q",
            "Ctrl+Alt+Home",
            "Ctrl+Alt+Space",
            "Ctrl+Alt+Shift+Digit4",
            "Ctrl+Alt+Shift+1",
            "Ctrl+Alt+Delete",
            "Ctrl+Alt+Tab",
            "Ctrl+Alt+End",
            "Win+F1",
            "F3",
            "Ctrl+Alt+F13",
            "Ctrl+Shift+F01",
            "Ctrl+Alt+Digit0",
            "Ctrl+Alt+Shift+Keya",
            "Alt+Shift+KeyF",
            "Ctrl+Shift+Alt+F1",
        ] {
            assert!(canonical_shortcut(key).is_err(), "{key}");
        }
        let mut config = QuickActionsConfigDto::default();
        config.actions[1].local_shortcut = Some("Ctrl+Alt+Digit1".into());
        assert!(config.validate().is_err());
    }

    #[test]
    fn saved_settings_are_scoped_and_invalid_changes_are_atomic() {
        let path =
            std::env::temp_dir().join(format!("tnd-actions-{}.json", rand::random::<u128>()));
        let first = storage::key("tailnet-a", "pc1");
        let second = storage::key("tailnet-b", "pc1");
        let mut config = config_at(&path, &first, "main", Access::Read).unwrap();
        assert!(!path.exists());
        config.columns = 2;
        config.actions.clear();
        config_at(&path, &first, "main", Access::Save(config)).unwrap();
        let other = config_at(&path, &second, "main", Access::Read).unwrap();
        config_at(&path, &second, "main", Access::Save(other)).unwrap();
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
        first_config.columns = 3;
        assert!(config_at(&path, &first, "main", Access::Save(first_config)).is_err());
        assert_eq!(fs::read(&path).unwrap(), data);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn stale_window_must_reload_before_saving_or_running_the_same_action_id() {
        let path =
            std::env::temp_dir().join(format!("tnd-actions-{}.json", rand::random::<u128>()));
        let peer = storage::key("tailnet", "shared-pc");
        let access = |label, op| config_at(&path, &peer, label, op);
        let stale = access("viewer-a-w0", Access::Read).unwrap();
        let mut revised = access("viewer-a-w1", Access::Read).unwrap();
        revised.actions[0].keys = chord(&[0x38, 0x0f]);
        access("viewer-a-w1", Access::Save(revised)).unwrap();
        assert!(access("viewer-a-w1", Access::Run).is_ok());
        assert!(matches!(access("viewer-a-w0", Access::Run), Err(e) if e == RELOAD));
        assert!(matches!(access("viewer-a-w0", Access::Save(stale)), Err(e) if e == RELOAD));
        assert!(matches!(access("unread", Access::Run), Err(e) if e == RELOAD));
        let fresh = access("viewer-a-w0", Access::Read).unwrap();
        assert_eq!(fresh.actions[0].keys, chord(&[0x38, 0x0f]));
        assert!(access("viewer-a-w0", Access::Run).is_ok());
        assert!(access("viewer-a-w0", Access::Save(fresh)).is_ok());
        fs::remove_file(path).unwrap();
    }
}
