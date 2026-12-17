# Changelog

## Unreleased

- Press **F8** to find an active remote app, including TailnetDesk or a window on another monitor. Press **Enter** to bring an off-screen window to the current display. Edit viewer shortcuts per remote PC.
- Drop a panel on a divider to insert it between two monitors. **Done** and **Enter** keep the split. If a saved display configuration changes, the viewer opens the default layout with a notice.
- Run commands from **Customize toolbar**, toggle buttons with the eye icons and adjust click-only opening and transparency from either bar. Viewer title bars follow the app theme. Light and dark settings use a compact header and the connection dialog has a smaller 24-hour checkbox.
- **File manager** stays open at the bottom left when the toolbar folds or a file is dropped. Check progress and results under **Sent**, or open the local inbox under **Received**.
- Customize the built-in move command and select local icons per host. Existing custom action slots remain available.
- Optionally remember approved devices for up to 24 hours. Control the permission on the host and forget saved access on the viewer.

## v1.0.0 — 2026-12-17

First public release of TailnetDesk for Windows 10 and 11 x64.

### Connect to a PC on your tailnet

- Verify the host's SHA-256 fingerprint on first use and connect over TLS 1.3. Approve individual sessions or configure an unattended PIN.
- Manage a scoped Windows Firewall rule from host settings. See the connected peer and disconnect from the system tray.
- Use the Windows service to reach the console after a restart. Secure desktop control and Ctrl+Alt+Del depend on local installation consent and Windows policy.

### Arrange a remote workspace

- Detach selected monitors into windows with magnetic snapping or arrange them in a split layout. Resize panels with dividers and drag monitor badges to swap screens. Double-click a badge to swap with the main panel.
- Customize the toolbar and quick-action dock. Enable **Open toolbar only on click** to keep the top edge clear while working in browser tabs.
- Add an optional MttVDD virtual monitor for a headless PC. TailnetDesk attempts to recover the picture when the host returns from idle or sleep.

### Share during a session

- Sync text and images in both directions. File selections suppress secondary clipboard formats.
- Send regular files from the viewer to the host with the picker or drag and drop. Each file can be up to 10 GiB and travels on a separate TLS 1.3 stream with SHA-256 verification.
- Use English, Korean, Simplified Chinese or Japanese with a light or dark theme.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)
