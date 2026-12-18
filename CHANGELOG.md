# Changelog

## [1.0.1] - 2026-12-18

### Native Windows service installer and uninstaller

- Replaced the PowerShell service installation, upgrade and uninstall scripts with a native Rust GUI-subsystem manager built into `tailnet-desk-svc.exe` (`--manage-service`), compiled with `windows_subsystem = "windows"` and `LOAD_LIBRARY_SEARCH_SYSTEM32` (`DependentLoadFlags = 0x800`).
- Eliminated PowerShell window popups and runtime C# (`Add-Type`) compilation during installation, upgrades and uninstallation, reducing install time and improving compatibility with Windows Defender and third-party antivirus software.
- Preserved full security and reliability parity in pure Win32/COM: Program Files staging with reparse-point checks and SDDL verification, zero-TOCTOU SHA-256 verified binary copy, protected two-phase `SYSTEM`/`Administrators` ACLs on `%ProgramData%\TailnetDesk\host`, SCM lifecycle management with automatic rollback and `3010` reboot propagation, 64-bit UAC/SAS policy preservation, and COM Windows Firewall rule ownership checks.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## v1.0.0 — 2026-12-18

First public release of TailnetDesk for Windows 10 and 11 x64.

### Connect to a PC on your tailnet

- Verify the host's SHA-256 fingerprint on first use and connect over TLS 1.3. Approve individual sessions, configure an unattended PIN, or optionally remember approved devices for up to 24 hours (with per-device host revocation and viewer forget).
- Manage a scoped Windows Firewall rule from host settings. See the connected peer and disconnect from the system tray.
- Use the Windows service to reach the console after a restart. UAC secure desktop remote control is enabled by default when the Windows service is installed and can be toggled ON or OFF anytime under **Settings → Host security** (view-only sessions, clipboard sync and file transfers remain blocked on secure desktops; optional Ctrl+Alt+Del policy requires explicit opt-in during installation).

### Arrange a remote workspace

- Detach selected monitors into windows with magnetic snapping or arrange them in a split layout. Resize panels with dividers, drop a monitor badge on a divider to insert it between screens, or drop/double-click a badge to swap screens. **Done** and **Enter** keep the split; changed display layouts fall back to the default view with a notice.
- Press **F8** to find an active remote app — including a window on another monitor — and press **Enter** to bring an off-screen window to the current display, with **View** and **Undo** actions.
- Customize the toolbar, shortcuts and per-host quick-action dock (including custom local icons). Toggle buttons with eye icons, run hidden commands directly from **Customize toolbar**, and share **Open only on click** and **Background transparency** across both bars.
- Accelerated capture and input pipeline with AVX2 incremental NV12 conversion, recycled multi-resolution BGRA pools, Win32 frame pacing and `pointerrawupdate` high-precision mouse tracking.
- Add an optional MttVDD virtual monitor for a headless PC. TailnetDesk attempts to recover the picture when the host returns from idle or sleep.

### Share during a session

- Sync text and images in both directions. File selections suppress secondary clipboard formats.
- Send regular files from the viewer to the host (picker or drag-and-drop) or retrieve a file chosen on the remote PC via the persistent lower-left **File manager** (**Received** / **Sent** tabs, session-bound remote folder reveal on host, local inbox link). Each file can be up to 10 GiB over a separate TLS 1.3 stream with SHA-256 verification.
- Monochrome light and dark themes across launcher, viewer title bars and settings, in English, Korean, Simplified Chinese and Japanese.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)
