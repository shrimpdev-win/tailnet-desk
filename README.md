<div align="center">

<img src="ui/assets/icon.svg" width="84" alt="TailnetDesk" />

# TailnetDesk

**Three remote monitors. One laptop screen.**

Connect to a Windows PC over Tailscale. Arrange its displays side by side or bring just one window into view.

[![Download — shrimpdev.win](https://img.shields.io/badge/Download-shrimpdev.win-087f75)](https://shrimpdev.win/en/programs/tailnet-desk/)
[![Checks](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml/badge.svg)](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml)
[![License — GPL-3.0-only](https://img.shields.io/badge/License-GPL--3.0--only-365a92)](LICENSE)
[![Version — 1.4.0](https://img.shields.io/badge/Version-1.4.0-365a92)](https://shrimpdev.win/en/programs/tailnet-desk/)
![Stack — Tauri 2 · Rust](https://img.shields.io/badge/Stack-Tauri_2_%C2%B7_Rust-485260)
![Platform — Windows 10/11 x64](https://img.shields.io/badge/Platform-Windows_10%2F11_x64-485260)
![Languages — KO · EN · ZH · JA](https://img.shields.io/badge/Languages-KO_%C2%B7_EN_%C2%B7_ZH_%C2%B7_JA-485260)

**[Official Website & Windows Download (shrimpdev.win)](https://shrimpdev.win/en/programs/tailnet-desk/)**

**English** | [한국어](README.ko.md) | [日本語](README.ja.md) | [简体中文](README.zh.md)

<img src="docs/screenshots/tailnet-desk-launcher-dark.png" alt="TailnetDesk launcher with PCs on the tailnet and their connection status" />

</div>

## Did your window open on monitor 3?

While viewing monitor 1, press **F8** to check the window title, then **Enter**. The active window moves to your screen without starting a video stream for monitor 3.

![The F8 picker shows VS Code on monitor 3 and highlights monitor 1 as the destination](docs/screenshots/tailnet-desk-f8.png)

## What's new in 1.4.0

- **Move windows and desktop icons between remote monitors.** Drag across split panes or separate viewer windows on the same PC. Full-screen and enlarged views leave room for the Windows taskbar.
- **Paste an image as soon as you connect.** You no longer need to copy text first. Clipboard sync no longer shows a badge over the remote screen. Open **Clipboard** to see the last transfer.
- **Choose which PCs can connect.** Register Tailscale tags one at a time. Turn a rule off to keep it for later. A trusted PC must still pass the tag check.
- **Recover from low memory.** The host slows or pauses video when memory runs low. If the connection stays open, it sends a fresh picture when memory becomes available again.

## Download and install

Get the Windows 10/11 x64 installer from the official site in your language.

[English](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어](https://shrimpdev.win/ko/programs/tailnet-desk/) · [简体中文](https://shrimpdev.win/zh/programs/tailnet-desk/) · [日本語](https://shrimpdev.win/ja/programs/tailnet-desk/)

1. Install Tailscale and TailnetDesk on both PCs. Sign in to the same tailnet.
2. On the **host** (the PC you want to control), open **Settings → Host security** and turn on **Allow remote access**. Hosting is off by default. If needed, turn on **Firewall rule** to configure Windows Firewall automatically through COM for the Tailscale address range and host port.
3. On the **viewer** (the PC in front of you), select the host. Compare the SHA-256 fingerprint with the one displayed on the host before trusting it. TailnetDesk pins that fingerprint on first use (TOFU) and stops the connection if it changes.
4. Approve the request on the host. For unattended access, the host owner can also configure a PIN (with optional offline TOTP 2FA) or issue an expiring one-time access code in advance. End a session from the app or the host's system tray. Turn off remote access to prevent new connections.

**To limit access**, open **Settings → Devices** and register tags already assigned to other PCs, such as `tag:office`. When any allow rule is active, a PC must match at least one to appear in this PC’s list or connect in either direction. An active block always wins. While filtering, unverifiable tag information is rejected. Turning off every rule pauses filtering without deleting your tags.

A tag match does not override a device block, connection lock, approval, PIN or view-only rule. Windows may ask you to approve just the change through User Account Control (UAC). This setting neither assigns tags in Tailscale nor changes what other PCs see on the network.

## Move the active app to a different monitor

1. Press **F8** in the viewer to find the active app on the remote PC, including an app on a monitor outside your view.
2. Check the title and click a destination. Press **Enter** to bring an off-screen app to the monitor you are viewing. You can also select a destination with a number key or the arrow keys. Press **Esc** to cancel.
3. The app moves and the viewer stays on the current screen. Choose **View** to follow it or **Undo** to restore its position while the window and displays are unchanged.

To move a separate chat window, click it first and press **F8**. The main app window stays in place. Menus, tool windows and dialogs that block the main window are excluded.

Choose **Move window** from the toolbar or a monitor menu. You can bring a window into view without opening another video stream. Title-bar drags still work normally. Update both PCs to find a window on another monitor. View-only sessions, secure desktops, elevated apps and windows that restrict capture are excluded.

## Arrange your monitors

Detach selected monitors into separate windows and snap their edges together. To keep them in one viewer, choose a split template such as one large panel beside two stacked panels, one above three columns, or a 2×2 grid.

To move a window or folder icon between monitors on the same remote PC, hold the left mouse button and drag it onto the other screen. This works across split panes and separate viewer windows. Dividers and black bars do not release the button. You can leave Windows Snap enabled.

Drag a divider to resize panels. Drop a **monitor badge** onto a divider to insert it between screens. The blue line and preview indicate where it will go. Drop it in the center of another panel to swap screens or double-click to swap with the main panel. Right-click for more actions, including **Rejoin**. Monitor numbers stay with the screens.

Choose **Done** or press **Enter** to close the editor and keep the layout. **End split view** keeps only the active monitor in this viewer. When you reconnect with **Last** and the display configuration has changed, the viewer opens the default layout and shows a brief notice.

![Split viewer with draggable monitor badges and adjustable dividers](docs/screenshots/tailnet-desk-viewer-split.png)

- **Move and pin the toolbar.** Hover over the arrow that appears near its folded position or press **Ctrl+Alt+Home**. Drag the PC name or a gap to reposition the toolbar. Drag the detached performance numbers to either edge.
- **Customize toolbar** lists commands you can run directly, even when hidden. Click the check mark to hide a button or the plus to show it. Open **Shortcuts** at the bottom, choose a command, press a key or combination and save. These bindings apply to every remote PC on this client. Some shortcuts are handled by Windows before they reach the viewer.
- **Hide the monitor controls** with **Customize toolbar → Collapse monitor bar**. Hover over the left handle or click it if **Open only on click** is on. Drag either side handle up or down. When open, drag the monitor’s **More** button or the **Quick Actions** settings button. Each PC remembers its own positions.
- The toolbar and quick actions share **Background transparency**, which also applies to the performance readout.
- **Reopen quick actions.** Move the pointer near the saved position on the selected edge. If the dock is hidden, use the toolbar’s quick actions button or **Ctrl+Alt+Q**.
- **Customize actions per PC.** Press **Ctrl+Alt+Space** and choose **Edit** to change the shortcut, label, order or icon of a personal action. Shared viewer shortcuts take priority if a key is used in both places. Use the file picker for a static PNG, JPEG, WebP or ICO up to 5 MiB and 4096 pixels per side. The viewer saves a 64×64 PNG copy locally.
- **Work without a physical display.** An optional MttVDD virtual monitor can provide a desktop on a headless host. The driver requires a separate local installation.
- Choose light or dark mode and switch between English, Korean, Simplified Chinese and Japanese.

## Share text, images and files

When enabled, clipboard sync works in both directions for text and images. Copying files in Explorer suppresses secondary text and image formats so file paths stay off the shared clipboard.

The **File manager** stays open at the lower left while you select files or use the remote desktop. The tabs describe transfers from this PC’s perspective. The arrow in the header shows the direction.

- **Send file** shows transfers to the remote PC. Click **Send file** or drag files from Explorer into the manager or viewer.
- **Get files** shows transfers to this PC. Click **Choose remote file** to open a dialog on the remote desktop. Select one file there to transfer it to this PC. Both PCs must support this feature. The folder button opens the local inbox.

Both tabs show only the current session. Each regular file can be up to **10 GiB**. Transfers use a separate TLS 1.3 connection. TailnetDesk rejects symbolic links and reparse points and verifies SHA-256 before saving the completed file.

**Granting control lets the viewer send files and use the remote picker to retrieve files without a separate approval prompt.** The Windows service saves incoming files in the TailnetDesk folder under the signed-in user’s Downloads. Received files do not run automatically. Use view-only mode when control is unnecessary.

## Host and service settings

The default is **Ask every time**. To remember a connection for up to 24 hours, follow these steps.

1. Enable remote access on the host and select **Settings → Host security → Stay signed in for 24 hours → Allow**.
2. On the viewer, select **Stay signed in for 24 hours** in the connection dialog.
3. For interactive approval, the host must also select **Allow this device to stay signed in for 24 hours**. For unattended connections, the grant is saved only after unattended authentication (PIN or OTP) succeeds. One-time access codes never save a 24-hour grant.

The Windows lock and sign-in screens still require unattended authentication (PIN or OTP). If you select **Stay signed in for 24 hours** there, finish signing in to Windows within 15 minutes on the same connection. Access is saved or renewed for the signed-in account for 24 hours from enrollment. If the connection drops before sign-in, authenticate again to save access.

Restarts and remembered reconnects keep the original deadline. To renew access on an unlocked desktop, select **Authenticate again** and check the box when entering the PIN or OTP. View-only approval stays view-only.

The host can revoke a device in **Settings → Devices**. On a Windows service host, revoking a specific grant also ends the session using it. Returning to the default policy, turning off remote access, or changing or removing the PIN clears all grants. Forgetting the local copy on the viewer leaves the connection open.

The Windows service runs a LocalSystem worker for the active console. With unattended access configured, you can connect after a restart. When the Windows service is installed, remote control of UAC prompts is enabled by default for authorized control sessions and can be turned ON or OFF anytime under **Settings → Host security → UAC secure desktop remote control**. Turning it off hides the screen and pauses input whenever a UAC prompt opens. View-only sessions, clipboard sync and file transfers always stay blocked on secure desktops.

**Review optional Windows policies before enabling them.** Enabling the optional **Ctrl+Alt+Del** policy (`SoftwareSASGeneration`) during installation lets the Session 0 Windows service send the secure attention sequence on behalf of an authorized control session, and allows all services on the PC to request that key sequence, including services from other apps.

![Host access, authentication and security settings](docs/screenshots/tailnet-desk-settings.png)

![Security log grouped by PC](docs/screenshots/tailnet-desk-security-log.png)

TailnetDesk keeps the display awake during a session and tries to restore the picture after idle periods or sleep. The host must be awake and reachable on Tailscale.

When the host runs low on memory, it sends fewer frames. If memory becomes critically low, it pauses video. If the connection stays open, the host sends a fresh picture as soon as memory is available again. Avoid repeated clicks while the picture is frozen. Minimizing the viewer frees some video memory; restoring the window requests a fresh picture.

## Anti-Abuse & Privacy

Use TailnetDesk only on computers you own or have explicit permission to control. Keep the host user informed and respect their decision to disconnect. Never install it covertly or use it for surveillance.

- TailnetDesk uses TLS 1.3 over Tailscale. It collects no telemetry and operates no external relay. Tailscale may forward encrypted traffic through its own [DERP relays](https://tailscale.com/docs/reference/derp-servers).
- Settings, trusted fingerprints, quick actions and the encrypted security log stay on the local PC. Windows DPAPI protects stored host identity material, TOTP secrets and security logs, and release builds strip `WEBVIEW2_*` override environment variables before WebView2 initializes. Share clipboard data only with a trusted peer.
- Read the [security policy](SECURITY.md) for the permission model and private reporting instructions.

## Build from source

On Windows x64, install Rust 1.92+ with the MSVC toolchain, Visual Studio C++ Build Tools, a Windows SDK, WebView2, Node.js 22+ with npm, and Python 3.11+ for policy checks. Run these commands from the repository root.

```powershell
npm ci --ignore-scripts
cargo test --workspace --locked
npm run build
```

`npm run build` builds the service and raw NSIS installer in `target/release/bundle/nsis/` (kept unchanged), then wraps and verifies the final modern setup in `target/release/bundle/modern/`. Run `npm run build -- -VerifyOnly` to verify existing artifacts without rebuilding. See [Contributing](CONTRIBUTING.md) for all checks and the [changelog](CHANGELOG.md) for release notes.

## License

Copyright © 2026 shrimpdev.

[GNU GPL-3.0-only](LICENSE) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
