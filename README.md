<div align="center">

<img src="ui/assets/icon.svg" width="84" alt="TailnetDesk" />

# TailnetDesk

Control Windows PCs on your Tailscale network and arrange their monitors around the way you work.

[![Download — shrimpdev.win](https://img.shields.io/badge/Download-shrimpdev.win-087f75)](https://shrimpdev.win/en/programs/tailnet-desk/)
[![Checks](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml/badge.svg)](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml)
[![License — GPL-3.0-only](https://img.shields.io/badge/License-GPL--3.0--only-365a92)](LICENSE)
[![Version — 1.0.0](https://img.shields.io/badge/Version-1.0.0-365a92)](https://shrimpdev.win/en/programs/tailnet-desk/)
![Stack — Tauri 2 · Rust](https://img.shields.io/badge/Stack-Tauri_2_%C2%B7_Rust-485260)
![Platform — Windows 10/11 x64](https://img.shields.io/badge/Platform-Windows_10%2F11_x64-485260)
![Languages — KO · EN · ZH · JA](https://img.shields.io/badge/Languages-KO_%C2%B7_EN_%C2%B7_ZH_%C2%B7_JA-485260)

**[Official Website & Windows Download (shrimpdev.win)](https://shrimpdev.win/en/programs/tailnet-desk/)**

**English** | [한국어](README.ko.md)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/tailnet-desk-launcher-dark.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/tailnet-desk-launcher-light.png" />
  <img src="docs/screenshots/tailnet-desk-launcher-light.png" alt="TailnetDesk launcher with PCs on the tailnet and their connection status" />
</picture>

</div>

## Download and install

Get the Windows 10/11 x64 installer from the official site in your language.

[English](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어](https://shrimpdev.win/ko/programs/tailnet-desk/) · [简体中文](https://shrimpdev.win/zh/programs/tailnet-desk/) · [日本語](https://shrimpdev.win/ja/programs/tailnet-desk/)

1. Install Tailscale and TailnetDesk on both PCs. Sign in to the same tailnet.
2. On the **host** (the PC you want to control), open **Settings → Host security** and turn on **Allow remote access**. Hosting is off by default. If needed, turn on **Firewall rule** to configure Windows Firewall automatically through COM for the Tailscale address range and host port.
3. On the **viewer** (the PC in front of you), select the host. Compare the SHA-256 fingerprint with the one displayed on the host before trusting it. TailnetDesk pins that fingerprint on first use (TOFU) and stops the connection if it changes.
4. Approve the request on the host. For unattended access, the host owner can also set a PIN in advance. End a session from the app or the host's system tray. Turn off remote access to prevent new connections.

## Move the active app to a different monitor

1. Click the app on the remote PC to make it active. Press **F8** in the viewer. You can release the key or hold it while pointing to a screen.
2. Check the window title and click the destination. A number key, or the arrow keys followed by **Enter**, also works. **Esc** cancels.
3. The app moves and the viewer stays on the current screen. Choose **View** to follow it or **Undo** to restore its position while the window and displays are unchanged.

You can also choose **Move window** from the toolbar or quick actions. When viewing one of several screens, click its selected number in the toolbar to open the monitor menu. In split view, use each screen’s badge menu. Hidden monitors are available without starting additional video streams. Dragging a title bar still works normally. View-only sessions, protected windows and secure desktops cannot use this command. Both PCs must support the feature.

## Arrange your monitors

Detach selected monitors into separate windows and snap their edges together. To keep them in one viewer, choose a split template such as one large panel beside two stacked panels, one above three columns, or a 2×2 grid.

Drag a divider to resize panels. **Drag a monitor badge** to the center of a panel to swap screens, to its left or top edge to insert before it, or to its right or bottom edge to insert after it. Double-click to swap with the main panel. Right-click a badge for more actions, including **Rejoin**. The badge number stays with the monitor. When you reconnect, saved layouts use the host and display configuration to match monitors. Old layouts with only numeric IDs keep the viewing mode and screen count, using the current monitor order.

![Split viewer with draggable monitor badges and adjustable dividers](docs/screenshots/tailnet-desk-viewer-split.png)

- **Move and pin the toolbar.** Move the pointer to the top edge or press **Ctrl+Alt+Home**. Drag the PC name or a gap to reposition the toolbar. With **Open toolbar only on click** enabled, move near the folded location and click the arrow. Drag the detached performance numbers to either edge.
- **Customize toolbar** lists commands you can run directly, even when hidden. Click an eye to show or hide a toolbar button. Open the shortcut list at the bottom. **Background transparency** applies to the toolbar, quick actions and the performance readout.
- **Reopen quick actions.** Move the pointer near the middle of the configured screen edge. If the dock is hidden, use the toolbar’s quick actions button or **Ctrl+Alt+Q**.
- **Customize actions per PC.** Press **Ctrl+Alt+Space** and choose **Edit**. Change the local shortcut, label, position or icon of **Move window** without using a custom action slot. Use the file picker for a static PNG, JPEG, WebP or ICO up to 5 MiB and 4096 pixels per side. The viewer saves a 64×64 PNG copy locally.
- **Work without a physical display.** An optional MttVDD virtual monitor can provide a desktop on a headless host. The driver requires a separate local installation.
- Choose light or dark mode and switch between English, Korean, Simplified Chinese and Japanese.

## Share text, images and files

When enabled, clipboard sync works in both directions for text and images. Copying files in Explorer suppresses secondary text and image formats so file paths stay off the shared clipboard.

To send a file from the viewer to the host, choose **File manager → Sent → Send file** to open the picker or drag a file into the viewer. Each regular file can be up to **10 GiB**. Transfers use a separate TLS 1.3 stream. TailnetDesk rejects symbolic links and reparse points and verifies SHA-256 before saving the completed file.

**File manager → Received** shows up to 20 recent files in this PC’s dedicated inbox and lets you open the folder. A custom folder shows only files received there during this app run.

**Granting control lets the viewer send files without a second approval prompt.** By default, files go into the TailnetDesk folder under the host user's Downloads. Received files do not run automatically. Use view-only mode when control is unnecessary.

## Host and service settings

The default is **Ask every time**. To remember a connection for up to 24 hours, follow these steps.

1. Enable remote access on the host and select **Settings → Host security → Stay signed in for 24 hours → Allow**.
2. On the viewer, select **Stay signed in for 24 hours** in the connection dialog.
3. For interactive approval, the host must also select **Allow this device to stay signed in for 24 hours**. For unattended connections, the grant is saved only after PIN authentication succeeds.

The original deadline stays fixed across restarts and reconnects. View-only approval stays view-only. The host can revoke one device or clear all grants by returning to the default policy, turning off remote access, or changing or removing the PIN. The viewer can forget its local copy. Disconnect separately to end a live session.

The Windows service runs a LocalSystem worker for the active console. With unattended access configured, you can connect after a restart. Control of the sign-in or lock screen (Winlogon) and UAC prompts requires permission during installation. Clipboard and file transfers stop on secure desktops.

**Review the service permissions before enabling them.** The optional Windows policy for **Ctrl+Alt+Del** allows all services on the PC to request that key sequence, including services from other apps.

![Host access, authentication and security settings](docs/screenshots/tailnet-desk-settings.png)

TailnetDesk keeps the display awake during a session and tries to restore the picture after idle periods or sleep. The host must be awake and reachable on Tailscale.

## Anti-Abuse & Privacy

Use TailnetDesk only on computers you own or have explicit permission to control. Keep the host user informed and respect their decision to disconnect. Never install it covertly or use it for surveillance.

- TailnetDesk uses TLS 1.3 over Tailscale. It collects no telemetry and operates no external relay. Tailscale may forward encrypted traffic through its own [DERP relays](https://tailscale.com/docs/reference/derp-servers).
- Settings, trusted fingerprints and quick actions stay on the local PC. Windows DPAPI protects stored host identity material. Share clipboard data only with a trusted peer.
- Read the [security policy](SECURITY.md) for the permission model and private reporting instructions.

## Build from source

On Windows x64, install Rust 1.92+ with the MSVC toolchain, Visual Studio C++ Build Tools, a Windows SDK, WebView2, Node.js 22+ with npm, and Python 3.11+ for policy checks. Run these commands from the repository root.

```powershell
npm ci --ignore-scripts
cargo test --workspace --locked
npm run tauri -- build --bundles nsis
```

The Tauri build hook compiles the service. Find the local installer in `target/release/bundle/nsis/`. See [Contributing](CONTRIBUTING.md) for all checks and the [changelog](CHANGELOG.md) for release notes.

## License

Copyright © 2026 shrimpdev.

[GNU GPL-3.0-only](LICENSE) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
