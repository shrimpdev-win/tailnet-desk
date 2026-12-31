<div align="center">

<img src="ui/assets/icon.svg" width="84" alt="TailnetDesk" />

# TailnetDesk

Choose which Windows PCs can connect over your Tailscale network and arrange their monitors side by side. No separate TailnetDesk account or relay server is required.

[![Download — shrimpdev.win](https://img.shields.io/badge/Download-shrimpdev.win-087f75)](https://shrimpdev.win/en/programs/tailnet-desk/)
[![Checks](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml/badge.svg)](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml)
[![License — GPL-3.0-only](https://img.shields.io/badge/License-GPL--3.0--only-365a92)](LICENSE)
[![Version — 1.4.4](https://img.shields.io/badge/Version-1.4.4-365a92)](https://shrimpdev.win/en/programs/tailnet-desk/)
![Stack — Tauri 2 · Rust](https://img.shields.io/badge/Stack-Tauri_2_%C2%B7_Rust-485260)
![Platform — Windows 10/11 x64](https://img.shields.io/badge/Platform-Windows_10%2F11_x64-485260)
![Languages — KO · EN · ZH · JA](https://img.shields.io/badge/Languages-KO_%C2%B7_EN_%C2%B7_ZH_%C2%B7_JA-485260)

**[Official Website & Windows Download (shrimpdev.win)](https://shrimpdev.win/en/programs/tailnet-desk/)**

**English** | [한국어](README.ko.md) | [日本語](README.ja.md) | [简体中文](README.zh.md)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/01-launcher-dark-en.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/02-launcher-light-en.png" />
  <img src="docs/screenshots/02-launcher-light-en.png" alt="TailnetDesk 1.4.4 launcher displaying Windows PCs on the same Tailscale network and their connection status" />
</picture>

</div>

## Security in TailnetDesk

Remote access starts **off by default**. You choose who can connect and how they sign in. Both Windows 10/11 Home and Pro can host or view a session.

![Six security controls: connection fingerprints, offline OTP, tag rules, settings protection, screen privacy and file transfer confirmation](docs/screenshots/sec-card-summary-en.png)

1. **Tailscale-only TLS 1.3 & TOFU fingerprint pinning.** Listens exclusively on your verified Tailscale IPv4 address (`100.64.0.0/10`, `TCP 41730`), rejecting LAN, public internet, external shared nodes, and subnet-router traffic. Every session uses strict **TLS 1.3** and pins the host's **SHA-256 certificate fingerprint** on first use (TOFU), aborting before sign-in if a fingerprint ever changes.
2. **Offline OTP 2FA & view-only one-time codes.** Choose live host approval, unattended **PIN only**, **PIN + OTP**, or **OTP only** using any standard offline authenticator app—with no cloud auth server and automatic rate-limit lockouts. Issue expiring single-use **One-time access codes** (with an optional **View only** lock) that burn immediately after sign-in and never save 24-hour grants.
3. **Tailscale tag rules.** In **Settings → Devices**, register the tags you choose and switch each rule on or off. If any allow rule is active, a PC must match at least one to appear in your list or connect in either direction. A matching block always wins. Existing approval and authentication rules still apply.
4. **Settings lock & Windows Hello owner verification.** Lock host security settings locally with your PIN or OTP, and control who can change settings during remote sessions (**Any PC**, **Trusted PCs only**, **Trusted PCs + OTP**, or **Not allowed**). Resetting protection requires **Windows Hello or your Windows password** and is blocked while any remote session is connected or reconnecting.
5. **Host screen blanking & instant privacy pause.** Blank the remote PC's physical monitors against nearby bystanders (opt-in on the host), lift blanking locally anytime with **`Ctrl+Alt+Shift+Esc`**, or pause screen video, input, clipboard, and file transfers at once with **`Ctrl+Alt+Shift+P`** while staying connected. An always-visible **Connected to this PC** banner warns immediately if a pause stays unconfirmed so you can retry or disconnect in one click.
6. **Explicit file confirmation & encrypted per-PC security log.** Auto clipboard sync and **`Ctrl+V`** never send local files silently. Review destination PC and exact filenames in **Clipboard → Send copied files** first, keep filenames and copied text off the folded toolbar, and inspect locally encrypted **Security logs** grouped **By PC** or **Timeline** with IP addresses masked by default and one-click blocking.

![Offline 6-digit OTP sign-in prompt, QR setup, and expiring view-only one-time access codes](docs/screenshots/sec-card-02-otp-auth-en.png)

![Settings → Devices: add a Tailscale tag of your choice and set its rule to allow or block](docs/screenshots/sec-card-03-tag-access-en.png)

## Multi-Monitor Workspace & Adaptive Streaming

TailnetDesk lets you arrange up to four remote monitors inside one split viewer or detach them into separate magnetically snapped windows.

![Cross-monitor window and icon drag with collapsible split monitor bars and unobstructed 1:1 scrollbars](docs/screenshots/card-01-multimonitor-en.png)

- **Cross-monitor window & icon drag.** Hold the left mouse button to drag windows and desktop icons directly between monitors on the same remote PC—across **Split view** panes or separate viewer windows. Dividers and black bars never drop the drag, and Windows Snap can stay enabled.
- **Collapsible split monitor bar.** Turn on **Collapse monitor bar** to leave only a slim click handle below each split pane (or pin **Always show monitor bar**). Split dividers stay clear of **Actual size 1:1** window scrollbars.
- **Quick Search (`Ctrl+Alt+Space`).** Keep your top toolbar minimal and launch hidden local viewer tools (**Quality**, **Zoom**, **File manager**, **Clipboard**, **Remote resolution**, **4K Magnifying Loupe**, **Move window**) straight from keyboard search—badged **Local viewer** apart from per-PC remote quick actions.
- **Per-PC quality & automatic minimized power saving.** Save the right quality profile per PC (**Remember quality for this PC**), let **Auto** adapt smoothly to network latency with automatic software H.264 fallback, and reduce streaming automatically when all viewer windows are minimized (**Reduce streaming when minimized**, on by default in **Settings → Display**).
- **Detached live performance HUD.** Pull performance metrics out of the toolbar to inspect round-trip latency (RTT), viewer queue timing, requested vs. received FPS, and video receive rate side by side.

![Per-PC quality profiles, minimized power saving, and detached live performance HUD](docs/screenshots/card-02-adaptive-perf-en.png)

### Additional Everyday Workspace Controls

- **Move the active app (`F8`).** Press **Enter** to bring the active window from another monitor without opening another video stream. **View** and **Undo** are available. You can move an active dialog without moving its parent. When connected through the Windows service, you can also move apps the signed-in user runs as administrator. View-only sessions, secure desktops, other users’ windows and capture-restricted windows are excluded.
- **Rearrange split layouts effortlessly.** Drag dividers to resize panes, drop a **monitor badge** onto a divider to insert or onto a center to swap, double-click to swap with the main panel, or right-click to **Rejoin**.
- **Precision inspection & focus.** Inspect dense displays with the on-demand **4K Magnifying Loupe**, temporarily expand one split pane with **Focus** (`Ctrl+Alt+Z`), and send click-through **Pointer ping** ripples even in view-only sessions.
- **Personalize toolbars, actions & headless hosts.** Toggle visibility and custom shortcuts in **Customize toolbar**, press **`Ctrl+Alt+Space → Edit`** for per-PC quick actions (static PNG, JPEG, WebP, or ICO up to 5 MiB and 4096 px per side, stored locally as a 64×64 PNG copy), add an optional **MttVDD** virtual display driver (installed separately) for headless hosts, and switch between Light/Dark/System themes and English, Korean, Simplified Chinese, and Japanese.

## Download and Install

Get the Windows 10/11 x64 installer exclusively from the official site in your language. *(Binary installers are distributed on `shrimpdev.win`, not attached to GitHub Releases.)*

[English](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어](https://shrimpdev.win/ko/programs/tailnet-desk/) · [简体中文](https://shrimpdev.win/zh/programs/tailnet-desk/) · [日本語](https://shrimpdev.win/ja/programs/tailnet-desk/)

1. Install Tailscale and **TailnetDesk 1.4.4** on both PCs and sign in to the same tailnet.
2. On the **host** (the PC you want to control), open **Settings → Host security** and turn on **Allow remote access** (off by default). If needed, turn on **Firewall rule** to configure a scoped Windows Firewall rule automatically via COM for the Tailscale address range and host port.
3. On the **viewer** (the PC in front of you), select the host and compare the **SHA-256 fingerprint** with the one shown on the host before trusting it. TailnetDesk pins that fingerprint (TOFU) and stops the connection if it ever changes.
4. Approve the request on the host—or configure an unattended PIN, offline TOTP 2FA, or expiring one-time access code in advance. End any session from the app or host system tray, or turn off **Allow remote access** to stop new connections.

**To restrict access by Tailscale tag**, open **Settings → Devices** and register tags already assigned to the other PCs. Turn off all the rules to pause filtering without deleting your tags. These local rules don’t assign tags in Tailscale or change what other PCs see.

### What's new in 1.4.4

- **Safer defaults.** **UAC secure desktop remote control** and **Auto clipboard sync** are now off by default. Settings you already saved are kept, so turn them on only when you need them. View-only connections can no longer pull the host clipboard, and automatic viewer sync stops while no viewer window of that session is in the foreground.
- **Host hardening.** Received files carry the Windows Mark of the Web, the optional MttVDD driver is staged from an administrator-only folder, sign-in limits, approval prompts and pre-sign-in connection slots are tracked per PC, and the service pipe and installer locks resist squatting by other local processes. Update both PCs.
- **Smoother everyday use.** **Move window** (F8) can move an active dialog or an administrator-run app through the Windows service, cancelled connection requests close their approval window right away, hardware H.264 keeps its bit budget on slow screens, **Block Snap** reliably restores your Windows setting, and image paste is no longer cancelled by an earlier cancelled transfer.

## Clipboard and Explicit File Transfers

![Quick Search launching local viewer tools and Clipboard Send copied files confirmation modal](docs/screenshots/card-03-quick-search-clipboard-en.png)

- **Controlled clipboard sync (off by default).** Turn on **Auto clipboard sync** and text and image clipboard sync works in both directions while copying files in File Explorer suppresses secondary text/image formats so file paths stay off the shared clipboard. View-only connections cannot pull the host clipboard.
- **Explicit `Send copied files` (never silent `Ctrl+V`).** To send up to **8** regular local files copied in File Explorer, open **Clipboard → Send copied files** (or Quick Search) and confirm the destination PC, file count, sizes, and exact filenames before sending. If the clipboard changes before confirmation, sending cancels automatically. Folders, symlinks/reparse points, network shares, and disguised bidirectional-control filenames are rejected.
- **Private folded toolbar.** When the viewer toolbar is collapsed during a session, it displays active transfer progress and clipboard direction (**`Copy ↑`** / **`Copy ↓`**) without ever revealing filenames or copied text.
- **File manager (`Send file` / `Get files`).** Keep the lower-left **File manager** open while working: send files by button or drag-and-drop, or click **Choose remote file** to retrieve a file from the remote desktop. Regular files up to **10 GiB** transfer over a separate **TLS 1.3** stream, reject symlinks and reparse points, verify **SHA-256** before saving, and never auto-execute. Host received notices show saved file sizes inline.

> **Permission note:** Granting remote control lets the authorized viewer send files and use the remote file picker without a separate per-file prompt. Incoming files received via the Windows service save to the `TailnetDesk` folder under the signed-in user's Downloads using the non-elevated user context. Use **View only** mode whenever control is unnecessary.

## Host Privacy, Windows Service & Memory Resilience

![Host physical monitor blanking with Ctrl+Alt+Shift+Esc local override and Ctrl+Alt+Shift+P instant privacy pause](docs/screenshots/sec-card-05-privacy-curtain-en.png)

![Explicit copied-file confirmation paired with locally encrypted By-PC security log and IP masking](docs/screenshots/sec-card-06-transfer-audit-en.png)

- **Optional 24-hour remembered access.** The default policy is **Ask every time**. To remember a device for a fixed **24 hours**, opt in on both the host (**Settings → Host security → Stay signed in for 24 hours → Allow**) and the viewer. One-time access codes never save a 24-hour grant. Windows lock and sign-in screens still require unattended authentication (PIN or OTP). Revoke any device anytime in **Settings → Devices**—revoking a grant immediately ends its active session on both Windows service and standard app hosts.
- **Auto-lock & scheduled auto-disarm.** Automatically lock Windows when the last session disconnects, schedule **Auto-disarm remote access**, or cap specific peers to **View only** in **Settings → Devices**.
- **Windows service & UAC isolation.** The native Rust Windows service (`LocalSystem` console worker) enables unattended sign-in after reboot and includes a **UAC secure desktop remote control** switch in **Settings → Host security** that is off by default (while it is off, a UAC prompt hides the screen and pauses input). View-only sessions, clipboard sync, and file transfers always stay blocked on secure desktops.
- **Optional `Ctrl+Alt+Del` (`SoftwareSASGeneration`) scope.** Enabling the optional **Ctrl+Alt+Del** Windows policy during installation allows the Session 0 Windows service to send the secure attention sequence (`SendSAS`) for an authorized control session, and allows all services on that PC to request that sequence. Review this scope before enabling it.
- **Display recovery & low-memory resilience.** TailnetDesk keeps the display awake during sessions, restores display settings and temporary virtual monitors cleanly on Windows sign-out, and adapts under memory pressure: when the host runs low on memory, it sends fewer frames or briefly pauses video until memory is available again (avoid repeated clicks while paused). Minimizing the viewer frees video memory and requests a fresh picture as soon as you restore the window.

## Anti-Abuse, Privacy & Honest Scope

Use TailnetDesk only on computers you own or have explicit permission to control. Keep the host user informed and respect their decision to disconnect. Never install it covertly or use it for surveillance.

- **Zero external accounts, zero TailnetDesk relays, zero telemetry.** TailnetDesk runs strictly over Tailscale using **TLS 1.3** and collects no usage analytics. When restrictive NATs block direct peer-to-peer connections, Tailscale may forward already-encrypted TLS 1.3 traffic through its own [DERP relays](https://tailscale.com/docs/reference/derp-servers).
- **Local-only encrypted storage & hardened runtime.** Settings, pinned fingerprints, TOTP secrets, peer policies, and the per-PC security log stay exclusively on your PC, protected by principal-scoped **Windows DPAPI**. Release builds strip `WEBVIEW2_*` override environment variables before WebView2 starts. Update checks are strictly manual (**Settings → About**)—zero background polling.
- **Honest limitations:**
  - **Windows 10/11 x64 only** (both Home and Pro supported; no macOS, Linux, mobile, or web clients).
  - **Requires Tailscale** installed and signed in on both PCs. TailnetDesk is an independent open-source project and is not affiliated with Tailscale Inc.
  - **No audio streaming**—built for productivity, development, and PC administration rather than gaming.
  - **Optional MttVDD virtual display** is installed separately rather than bundled.
  - **Code signing status:** Windows installer code signing through the SignPath Foundation free open-source program is **`SignPath planned`** (current installers are not yet code-signed).
- Read [SECURITY.md](SECURITY.md) for the full permission model and private vulnerability reporting instructions.

## Build from Source

On Windows x64, install rustup (MSVC), Visual Studio C++ Build Tools, a Windows SDK, WebView2, Node.js 22+ with npm, and Python 3.11+ for policy checks. The project selects Rust 1.101.0 via [rust-toolchain.toml](rust-toolchain.toml). The minimum supported version remains 1.92. Run from the repository root:

```powershell
npm ci --ignore-scripts
cargo test --workspace --locked
npm run build
```

`npm run build` produces the Windows service and raw NSIS installer in `target/release/bundle/nsis/` (preserved unchanged), then wraps and verifies the final modern setup in `target/release/bundle/modern/`. Run `npm run build -- -VerifyOnly` to verify existing artifacts without rebuilding. See [CONTRIBUTING.md](CONTRIBUTING.md) for verification checks and [CHANGELOG.md](CHANGELOG.md) for release history.

## License

Copyright © 2026 shrimpdev.

[GNU GPL-3.0-only](LICENSE) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
