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

## Arrange your monitors

Detach selected monitors into separate windows and snap their edges together. To keep them in one viewer, choose a split template such as one large panel beside two stacked panels, one above three columns, or a 2×2 grid.

Drag a divider to resize the panels. **Drag a monitor badge onto another badge's panel to swap screens without changing panel sizes.** Double-click a badge to swap its screen with the main panel.

![Split viewer with draggable monitor badges and adjustable dividers](docs/screenshots/tailnet-desk-viewer-split.png)

- **Stay clear of browser tabs.** In **Customize toolbar**, enable **Open toolbar only on click**. The frosted toolbar stays closed when the pointer reaches the top edge. Click the top-center handle or press **Ctrl+Alt+Home** to open it.
- **Keep common actions nearby.** Use the quick-action dock for shortcuts such as switching windows or opening Task Manager.
- **Work without a physical display.** An optional MttVDD virtual monitor can provide a desktop on a headless host. The driver requires a separate local installation.
- Choose light or dark mode and switch between English, Korean, Simplified Chinese and Japanese.

## Share text, images and files

When enabled, clipboard sync works in both directions for text and images. Copying files in Explorer suppresses secondary text and image formats so file paths stay off the shared clipboard.

To send a file from the viewer to the host, click **Send file** to open the picker or drag a file into the viewer. Each regular file can be up to **10 GiB**. Transfers use a separate TLS 1.3 stream. TailnetDesk rejects symbolic links and reparse points and verifies SHA-256 before saving the completed file.

**Granting control lets the viewer send files without a second approval prompt.** By default, files go into the TailnetDesk folder under the host user's Downloads. Received files do not run automatically. Use view-only mode when control is unnecessary.

## Host and service settings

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
