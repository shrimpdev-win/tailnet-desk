# Changelog

## [1.4.4] - 2026-12-31

- **Safer defaults (security audit).** **UAC secure desktop remote control** and **Auto clipboard sync** (viewer and host sharing) are now **off by default**. Settings you already saved are kept; turn them on only if you need them. Turning on the optional **Ctrl+Alt+Del** policy during installation no longer switches UAC control on by itself.
- **Clipboard isolation.** View-only connections can no longer pull the host clipboard, and automatic viewer clipboard sync stops as soon as no viewer window of that session is in the foreground. Update both PCs.
- **Received files are marked as downloaded.** Files received over the connection now carry the Windows Mark of the Web (`Zone.Identifier`), so Windows treats them as coming from outside your PC when you open them.
- **Safer virtual display setup.** The optional MttVDD driver installer is no longer downloaded into or launched elevated from your user-writable temp folder. It is now downloaded, verified (size, SHA-256 and signature) and run only from an administrator-only folder.
- **Hardened against local and pre-sign-in abuse.** Sign-in rate limits, approval prompts and pre-authentication connection slots are now tracked per PC, so one peer can no longer lock out or crowd out others. The Windows service pipe and the installer locks can no longer be squatted on by another local process to block the service or an install.
- **Move window** (F8) can now move an active dialog without moving its parent. Through the Windows service, it can also move apps the signed-in user runs as administrator. Update the PC you control. Secure prompts and capture-restricted windows remain protected.
- When someone cancels a connection request, the approval window on the receiving PC now closes without waiting for you to switch windows or for the request to time out.
- Hardware H.264 encoding now keeps its per-frame bit budget when the host screen updates slowly, so the picture stays sharp at low frame rates and recovers cleanly after a pause or a resolution change.
- Under critical memory pressure, the host now rechecks free memory as soon as its protective hold ends instead of acting on a stale reading, and it releases every queued video frame it drops so the memory is freed immediately.
- **Block Snap** now restores your previous Windows docking setting even when the first read of that setting failed or when you release after the last move. Pasting an image is no longer cancelled by an earlier transfer that was cancelled.
- **Settings protection & unlock hardening.** Remote settings access gating and self-trust escalation guards remain enforced throughout the 30-second `"reconnecting"` grace window, settings unlock checks snapshot a pre-wait baseline (invalidation generations and active console session) across lock waits and PBKDF2 verification and unify combined PIN + OTP failure errors, relaxing the default inbound policy holds `peer-policy.lock` across grant revocation and save, and pre-login host ownership is enforced across all host permission toggles (including host privacy curtain, HEVC, ghost pointer, auto-lock, and auto-disarm).
- **Viewer WebCodecs validation & resilient fallback.** Viewer decoding now enforces Annex-B `rect_count == 0` and bounds both decoded display and coded surface (`codedWidth`/`codedHeight`) dimensions against negotiated frame dimensions, enforces saturated decoder recreate and resize cooldowns across codec switches, and preserves codec backoff and fallback state across interleaved raw/zlib frames or codec switches.
- Fixed a settings UI regression where enabling local settings lock or hitting a save error after the settings sheet closed could suppress the saved or error toast notification.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.4.3] - 2026-12-29

- Fixed a timing issue that could let Windows snap a window on the first remote drag even with **Block Snap** turned on. Update the PC you control. TailnetDesk restores its previous docking setting when the gesture or connection ends.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.4.2] - 2026-12-29

- Fixed an issue where moving a maximized window to another monitor with **Move window** (F8) could leave the app blank or unresponsive. Moving and undoing a move now account for differences in display scaling and minimum window size.
- Turn on **Block Snap** in **Customize toolbar** to keep remote windows from snapping to screen edges while dragging. The viewer remembers this choice per supported PC without changing the saved Windows setting. Update both PCs to use this option.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.4.1] - 2026-12-28

- Tag changes save without confirmation or success messages. If a save fails after Settings closes, the Settings icon marks the problem and Devices shows the error.
- Windows no longer asks for administrator approval to edit tags, change clipboard sharing or virtual display options, or revoke a one-time code. The settings lock still applies.
- New tags on a shared host stay shared. On a host set up for access before sign-in by a particular Windows account, other standard accounts cannot change its tags, clipboard sharing or virtual display policies.
- Clipboard and virtual display changes made in quick succession save in order without overwriting changes made elsewhere.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.4.0] - 2026-12-27

### Installation and reliability

- Upgrades no longer remove the app before you confirm installation. If the Windows service cannot start, setup keeps the previous app and uninstaller, or removes the files from a failed first installation.
- Reconnecting keeps windows on the same surviving displays when Windows renumbers them. A removed display no longer gets the last drag movement.
- A failed image transfer no longer pastes older content. You can retry the image without first copying text.
- Settings windows report conflicting saves instead of silently replacing another window's changes.
- Expired approval requests are distinguished from refusals. An interrupted control request cannot restore access after a pause or desktop switch.

### Viewer

- Drag windows and desktop icons between monitors on the same remote PC, across split panes or separate viewer windows.
- **Move window** waits for delayed placement and small adjustments by Windows. A late confirmation keeps Undo available instead of asking you to check a window that already moved. A timed-out request is never sent a second time.
- Move a separate chat window without moving the main app. If the selected window is a menu or a tool, repeated attempts no longer stack identical notices.
- Move the monitor bar and Quick Actions independently along their edges. Each PC remembers the positions. Folded handles stay aligned with the open controls. Full-screen and enlarged panes leave room for the Windows taskbar without lifting the controls in ordinary split view. Split dividers no longer cover scrollbars at actual size.
- Find tools such as quality, scale and file management in Quick Search (`Ctrl+Alt+Space` by default), even if their toolbar buttons are hidden. Local tools are labeled separately from actions run on the remote PC.
- Choose **Remember quality for this PC** to start future connections with that PC’s quality profile. Other PCs still use the default.
- When all windows of a connection stay minimized for three seconds, the viewer limits the stream to 1 fps. Restoring one window requests a fresh picture at the active rate. You can turn this off in settings.
- Automatic quality adjusts to sustained changes in connection latency without changing the quality saved for the PC. The quality menu shows the active limit.
- With Automatic quality on H.264, a burst of screen changes can trigger one fresh picture after the screen settles. A still screen does not keep refreshing.
- On Windows, a slow hardware encoder can fall back to software H.264 instead of holding up the first picture for several seconds.
- Open the detached performance display to compare the frame rate limit with the selected monitor’s incoming frame rate and video data rate. Round-trip time and time spent in the viewer queue are shown separately.
- The folded toolbar shows file transfer progress without filenames. Clipboard updates no longer cover the remote screen. Open the Clipboard menu to see the last transfer.
- Send up to eight local files copied in Windows Explorer from the viewer's Clipboard menu. Review the destination, names and sizes before sending. Files are never sent by automatic clipboard sync or by pressing Paste.
- When connecting or changing monitors, the viewer waits for the new screen to be acknowledged before sending a copied image. Moving the mouse no longer lets the image get ahead of that acknowledgment.
- Fixed a Windows clipboard issue that shifted some pasted pictures three pixels to the right and cut off the end of the image.
- Pictures copied by apps that provide only the Windows `image/png` clipboard format can now be pasted remotely without copying text first.
- Turning clipboard sync off and back on no longer accepts the rest of an image from before the change. The viewer also reports when Windows cannot put a received image on the clipboard.
- A direct connection releases held keys even when a slow connection prevents the host from replying to a clipboard request.
- Fixed a virtual monitor sometimes appearing even though the app said a change was still in progress when the driver had to add a new display slot.

### Host

- Register individual Tailscale tags and turn them on or off without losing the list. Blocked tags take priority. Matching an allowed tag never bypasses a device block, approval, sign-in or view-only rule, and a trusted PC must still pass the tag check.
- Approve a protected settings change in Windows User Account Control (UAC) without restarting the whole app as administrator.
- Under memory pressure, the host reduces the frame rate or pauses video. If the connection stays open, it sends a fresh frame when memory recovers.
- If a pause request remains unconfirmed for four seconds, the connected PC banner warns that the other person may still see your screen. You can retry or disconnect.
- The file received notice shows the saved file’s size without having to hover over the name.
- Signing out of Windows gives the host time to restore display settings and remove temporary monitors. Direct connections also track monitors still being added.
- Clipboard sharing through the Windows service picks up a new copy right after the first screen becomes available. It does not automatically send the item already on the clipboard when sharing began.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.3.9] - 2026-12-26

### New

- Pin PCs to the top of the list.
- Search the help. Its first topic is how to make the first connection.
- An optional keyboard shortcut disconnects from the remote PC.
- The quality menu shows the codec of each open monitor.
- The enlarged split view closes only on a quick double Esc, so a single Esc reaches the remote PC.
- The app and the Windows service keep their warnings in small log files.

### Connection & sign-in

- The PC list and the connect window say why the other PC refused or a connection failed.
- A locked PC asks for the OTP when it cannot take an approval.
- The PC list says when it is only the last known one, and a PC whose Tailscale key has expired is shown as offline.
- Windows restarts the background service after it stops with an error.

### Access & settings

- A connected PC can no longer loosen the default access rule or clear rules of other tailnets on its own.
- Settings saved by another program are no longer overwritten, and a file that is only busy is not treated as missing or damaged.
- A state that could not be read, such as remote access or sign-in before Windows, is shown as unknown instead of off.
- Pause and Resume act only on the pause that was on screen.

### Picture & input

- With H.264 encoding on the CPU, text stays readable while the PC is too busy to send many pictures.
- Capture and encoding fall back to the CPU when the GPU keeps failing, and 6K and 8K monitors work in every position.
- Fewer cases in which a key or mouse button stays pressed on the remote PC.
- A click meant for a UAC prompt no longer lands on the window behind it.

### Virtual displays & windows

- Removing a virtual monitor no longer restarts the display driver.
- An original resolution is restored only to the monitor it belongs to.
- Undo of a moved window still works after the window settles near where it was put.

### Files & clipboard

- Files cut off by a crash or power loss are cleaned up. A partial file that someone changed is never removed.
- The app says when it is not known whether a file arrived, and does not paste old content when the clipboard did not arrive.

### Installation

- Choosing Ctrl+Alt+Del again no longer turns UAC control back on after you turned it off.
- Access before sign-in works again after an uninstall with 1.3.7 or 1.3.8.
- Setup says when a newer version is already installed, and removal deletes this PC's settings only when you ask for it.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.3.8] - 2026-12-24

### Installation

- Setup works on a new Windows that has no Visual C++ runtime. Before, the setup wizard did not start there and the background service could not run. The runtime is now part of both programs.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.3.7] - 2026-12-24

### Privacy screen

- The privacy screen counts as on only while every connected screen is really covered. When a screen is added, removed or resized it covers again or reports that it is off, on both PCs.
- The local shortcut, a lost connection or a changed permission ends the cover at once and also cancels a request that is still waiting.
- Turning the cover on again right after it ended can show the real screen for a moment. Both PCs show it as off during that time.

### Connection

- A session is no longer dropped because the settings file, the device list, the clipboard or a display driver is busy for a moment.
- Reconnecting brings back the picture, pointer, monitors and window layout more reliably. A sign-in approved after the reconnect grace time is accepted.
- The host says that a session has ended only when that is certain. If the state cannot be read it says so, and disconnect and pause stay available.
- Pause and the tray menu act only on what they show. An old click never resumes sharing or turns hosting off.

### Access & approval

- Turning remote access off, its timer and a removed unattended PIN stay in effect when another setting changes or a save fails.
- While settings are locked, changes to blocked PCs, view-only access and other access rules also ask for the PIN or OTP, in the PC list too.
- Removing a remembered device ends its session. The app says why a connection was refused or why a device has to sign in again.
- Failed policy changes and records that could not be read are reported instead of being shown as saved or empty.

### Picture & input

- Clicks land on the remote pixel under the pointer when the display is scaled, and keys no longer stay pressed after a secure screen.
- A failing GPU encoder or full GPU memory switches to the CPU for that codec only, and other monitors keep streaming.
- The pointer is no longer missing, doubled or left behind on another monitor.

### Files & clipboard

- A finished file is no longer deleted, and a good download folder no longer refused, because another program has a file open for a moment.
- The newest clipboard item is sent once the clipboard is free, and the paste key is not sent when the content did not arrive.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.3.6] - 2026-12-23

### Video

- Hardware HEVC and H.264 encoding works again on PCs where Windows refuses to start the AMD encoder although the driver is fine. The app now creates the encoder directly in that case, so no restart or driver reinstall is needed. Before, such a PC sent CPU-encoded H.264.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.3.5] - 2026-12-23

### Video

- HEVC can come back during a session. The session starts on H.264 and switches once the background encoder check succeeds, instead of staying on H.264 because the first check was slow or failed. The viewer says which PC lacks HEVC.

### Connection & approval

- PCs whose Tailscale key never expires, including tagged devices, can connect and be connected to.
- The approval dialog always shows what it grants, and settings show the whole security fingerprint in the same format as the first-connection prompt.
- A disconnect you make yourself is no longer reported as a lost connection, and a failed Ctrl+Alt+Del blames the Windows policy only when that policy is off.
- A clipboard item that was not fully sent is sent again when you copy it again.
- Temporary virtual displays that could not be removed yet no longer disturb the next session, and uninstalling finishes even if the firewall step fails.

### File manager

- Sent files have a button that copies their path on the remote PC, to the left of the folder button. Both PCs need this version.
- Drag a finished file out of the list. A received file drops into any app on this PC, and a sent file drops into the window you point at on the remote screen.

### Viewer polish

- The toolbar unfolds on the first three connections and says how to reopen it. Its status text and popups are easier to read.
- The "return to split" button uses the same color as the buttons next to it.
- A tooltip no longer repeats text that is already fully visible, and the quick action editor has a slimmer scrollbar.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.3.4] - 2026-12-23

### Connection stability

- When WebView2 dies on the viewing PC, for example because Windows ran out of memory, the app now replaces its windows in place and keeps the remote session. Before, the viewer stayed black while the other PC still showed a live connection. If WebView2 keeps failing, the app ends the session, explains why and closes.

### Settings protection

- Resetting settings protection now asks Windows to confirm the signed-in user (password or Windows Hello) first, so a passer-by at an unlocked PC cannot reset it. The check stops with an explanation when the Windows account is locked out.
- Recovery is blocked with the reason before any password or UAC prompt while a remote PC is connected. Local settings authentication can no longer be turned on or strengthened during a remote control session.
- Added the settings protection, pre-login, display privacy, paste order, update check and v1.3 UI tests to `npm run test:workspace`, so CI runs them.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.3.3] - 2026-12-23

### Steadier connections

- A session no longer ends because Tailscale answers slowly on a busy PC. It continues for up to five minutes after the last successful check, and the launcher keeps showing the last known status instead of reporting that Tailscale is stopped.
- The Windows service keeps the picture moving while the remote PC is under full CPU load.
- The in-app host waits for Tailscale to come back and listens again, instead of turning hosting off.
- A changed screen layout no longer stops running file transfers.

### Settings, sign-in & records

- Damaged or unreadable settings are no longer silently replaced with defaults. TailnetDesk recovers what it can, keeps the original file and tells you.
- A failed PIN or sign-in change keeps the previous PIN and remembered devices.
- One-time codes and authenticator codes stay within the Windows account that created them, and a sign-in that the current screen cannot accept no longer uses up a code.
- The in-app host checks one settings unlock at a time, so parallel guesses cannot pass the attempt limit.
- The PC is locked as configured when a waiting session ends without a new one, and that end is recorded.

### Clipboard, display & setup

- New app icon with two linked screens, in the app, the setup and the taskbar.
- Copying the same item again reaches the other PC, an older waiting item no longer replaces a newer one, and a manual clipboard request says why it brought nothing.
- Temporary virtual displays are removed even if the PC is locked right after a disconnect.
- The firewall port can be closed while the service is stopped, and uninstalling finishes its cleanup more reliably.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.3.2] - 2026-12-22

### UI layout stability & settings polish

- Stabilized the launcher titlebar across all desktop window sizes (`720px` and wider): locked the search input width (`152px`), fixed left brand/IP chip positions and right toolbar spacing, and reserved filter button min-width so resizing the window or toggling active filters never shifts icons or resizes the search field.
- Eliminated settings row wrapping and active/inactive size shifts by moving verbose redundant sub-descriptions into hover tooltips (`data-tip`), keeping inline notes strictly single-line, keeping the `+1h` auto-disarm button slot fixed, and replacing the wide active `Unlock` text button in **Settings → Devices** with a `28×28` lock toggle icon button aligned in a fixed 3-column control grid.
- Aligned the **Settings → Security log** top header (`top: 13px`, `left: 20px`) to match every other Settings tab with `0px` vertical jump, removed segmented-control bold jitter on active switches, and applied `scrollbar-gutter: stable` to the settings pane, security log list, one-time code list, and launcher peer list so growing content never changes component widths.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.3.1] - 2026-12-21

### Security & authentication hardening

- Unified offline TOTP implementation in `HostStore`, replacing duplicate enrollment/verification code across the service and in-app host, and switched `confirm_totp_enrollment` to an atomic single-write update so a mistyped code or storage error never corrupts an existing configured authenticator.
- Aligned service and in-app unattended authentication parity (`PinOnly` rejects unnegotiated OTP payloads, one-time codes merge `view_only` with `|=`, shared 64-byte token bounds, and storage errors fail closed without inflating rate-limiter lockout counters).
- Hardened release builds to strip `WEBVIEW2_*` override environment variables (`WEBVIEW2_USER_DATA_FOLDER`, `WEBVIEW2_BROWSER_EXECUTABLE_FOLDER`, `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS`, `WEBVIEW2_WAIT_FOR_SCRIPT_DEBUGGER`, `WEBVIEW2_PIPE_FOR_SCRIPT_DEBUGGER`) before WebView2 initialization and documented Tailscale ACL and virtual display guidance in `SECURITY.md`.
- Expanded CI security policy checks (`check-policy.py`) for secret field logging, `#[instrument]`, CSP regression, and DOM XSS sinks, and made `Reservation::drop` poison-safe.

### Security log grouping, cursor sync & UI polish

- Added backward-compatible **Remote OS Cursor Shape Sync** over `HostCursorState` (syncing live Windows resize arrows, text I-beam, hand pointer, wait, crosshair, and move cursors during control sessions without consuming a new protocol extension slot).
- Fixed remote **Ctrl+Alt+Del (`SendSAS`)** by delegating `SendSAS(FALSE)` from the interactive-session `--host-worker` to the Session 0 `TailnetDeskSvc` over the verified SYSTEM pipe, and surfaced clear localized alerts when `SoftwareSASGeneration` is disabled on the host.
- Separated local policy events (`policy` queue) and persistent `last_cleared` markers from remote access logs, added fair per-peer eviction (protecting the newest entries per PC), alert `last_seen_unix` tracking, and redacted `session_id` recording with seamless v1.3.0 log migration.
- Redesigned **Settings → Security records** with a **By PC ↔ Timeline** toggle (defaulting to per-PC grouping), unified its header to the same 12px `.set-ghrow` style as the other Settings tabs, removed the duplicate `Revoke all` button from Security records (kept in Devices), and added a single-scroll raw timeline modal per PC with live active-session block warnings.
- Unified and simplified user-facing terminology across all 4 locales (`ko/en/zh/ja`) — unifying `View only`, distinguishing `Pause sharing` from `Blank remote monitor`, renaming auto-disarm default to `Off`, purifying technical jargon, and verifying zero text-wrapping/overflow across all 4 locales × light/dark × minimum window sizes.
- Fixed 19 spacing, alignment, and clipping issues across Settings (`#host-auth-mount` margins, one-time code list scrollbar alignment, scheduled disarm wrapping), Launcher titlebar/filter strip, Auth modals, 4K Loupe bottom-docked toolbar placement/crosshair snap, and Split Zen Focus fixed badge.

### Viewer & launcher performance

- Eliminated synchronous forced reflows, idle 60fps redraws, and live-canvas `backdrop-filter` overhead in the 4K Magnifying Loupe (on-demand `rAF` + `notifyFrame` redraws and cached layout geometry).
- Added idle backoff to the viewer frame watchdog (~90% fewer idle `poll_viewer_frame` IPCs while waking immediately on errors/recovery), fixed `BigInt` frame sequence tracking (`lastGoodSeq`), added O(1) launcher peer/IPC lookups with unchanged-list render skipping, and cleaned up listeners and `ResizeObserver` instances on `pagehide`.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.3.0] - 2026-12-21

### Viewer focus, loupe & ghost pointer

- Added a **4K Magnifying Loupe** in the viewer (configurable square/rounded/circle shape, size and 1.5×–4× zoom) that samples the hovered split pane accurately without modifying the remote screen.
- Added **Zen Focus** on split panes to expand a single remote monitor to full view and jump straight back to your split arrangement without closing other streams.
- Added **Ghost Pointer** (`ghostPointer` extension, host opt-in under **Settings → Host security**): click-to-ping highlights a transient ripple overlay directly on the remote Windows desktop, including during view-only collaboration.
- Added **baked host cursor detection** (`hostCursorState`) so the viewer suppresses its duplicate local cursor automatically when Windows/DWM bakes the cursor into captured frames, alongside improved DISPLAY renumbering split-restore, initial split settle, and `SetQuality` handling while the desktop is held.

### Offline 2FA (TOTP), one-time access codes & host controls

- Added **Offline 2FA (TOTP)** (`authTotpOtc` extension) for unattended access with **PIN only**, **PIN + OTP**, or **OTP only** modes and zero-plaintext secret hygiene.
- Added **One-Time Access Codes** with configurable expiry and optional view-only enforcement; one-time sessions never allow device remembering or control upgrades.
- Added **Auto-Lock Windows on disconnect**, **Scheduled Host Disarm** (blocks new connections and reconnections after the deadline and disables hosting once active sessions end), and **Per-PC View-Only Cap** in **Settings → Devices**.

### Security log, diagnostics, GPU auto-heal & launcher filters

- Added a two-bucket **Security Log** (Access / Alert) and **Diagnostic Summary** viewer with sanitized `.txt` export under **Settings → System**.
- Added **GPU Crash Circuit Breaker Auto-Heal** (automatically resets after driver/app environment updates) and **Tailscale Key Expiry** warnings with per-peer dismissal.
- Added persistent, composable **Launcher Filters** (trust tier, online-only, exclude locked, view-only cap) that stay active across restarts.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.2.0] - 2026-12-20

### GPU Zero-Copy HEVC & low-latency pipeline

- Added a D3D11 GPU Zero-Copy NV12 capture and hardware Media Foundation HEVC (H.265) / H.264 encoder with `PeakConstrainedVBR` bitrate control, GPU cursor composition and a crash circuit breaker, while maintaining full wire compatibility with v1.1.0 peers.
- Prioritized mouse input delivery and bounded the viewer frame queue to 3 frames for lower end-to-end latency, with automatic WebCodecs HEVC fallback.
- Added a runtime HEVC switch (`allow_hevc`) under **Settings → Host security** that defaults to **OFF** so hardware HEVC is strictly opt-in.
- The host clears GPU startup markers on clean shutdown and retries after a five-minute cooldown, an app upgrade, or explicit HEVC re-enablement. The viewer requests up to two fresh keyframes after decode errors. After fallback, select **HEVC** or **Auto** to retry.

### Reconnection and host privacy

- Viewer windows now wait up to two minutes through network interruptions, PC reboots and service upgrades. A valid remembered device can sign in again when the host allows it. Otherwise, **Reconnect** opens the required sign-in dialog. Deliberate disconnects and access revocations still end the session immediately.
- The active Windows console user can change **Allow host privacy curtain** even with administrator-managed pre-login access. Turning permission off lifts any active curtain and preserves the other security settings.

### Per-PC access control & pre-login remote access

- Added per-PC access rules in the launcher right-click menu and the new **Settings → Devices** tab: **Connection lock**, **Trusted**, **Always require approval** and **Block incoming**. Incoming rules immediately revoke remembered grants and terminate disallowed sessions.
- Added a default policy for incoming connections from PCs without a rule: **Allow all** (default), **Always ask** or **Trusted only**. A stricter default immediately ends sessions, resume tickets, pending approvals and 24-hour grants that it no longer allows. Trusted PCs are exempt. Refused PCs only see that the connection was declined.
- Connecting with a PIN to a PC that requires approval now sends an approval request instead of failing with a misleading app version error. The PIN is discarded without being sent.
- **Settings → Devices** shows one row per PC, with a filter, and the devices remembered for 24 hours in both directions. Host security no longer contains device lists.
- Added 1-click **Pre-login remote access** setup in **Settings → Host security** to configure the Windows service, unattended PIN and Tailscale Unattended mode together, along with hardened boot-time Winlogon stability and origin provenance checks.

### Manual update check

- Added a manual-only update check button under **Settings → About**. TailnetDesk performs zero automatic background update checks and connects to `shrimpdev.win` over HTTPS only when you click **Check for updates**.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

## [1.1.0] - 2026-12-19

### Remote displays and privacy

- The resolution switcher lists each width × height once and chooses a refresh rate automatically, preferring 60 Hz. **Match Viewer** fits the remote desktop to the viewer. Unconfirmed changes roll back after 15 seconds, and disconnecting restores the original mode.
- **Host Privacy Curtain** covers the host's physical monitors while the viewer continues working. It requires opt-in under Host security and fails closed if Windows cannot exclude the curtain from capture with `WDA_EXCLUDEFROMCAPTURE`. Press **Ctrl+Alt+Shift+Esc** locally to lift it.
- **Host-Initiated Viewer Privacy Pause** blocks video, remote input, clipboard sharing and file transfers at the host. Use the global **Ctrl+Alt+Shift+P** shortcut or the one-click tray toggle. Reconnecting preserves the pause until the host explicitly resumes sharing, which takes effect immediately.

### Launcher and reliability

- The live incoming sessions bar (내 PC에 연결 중) and status badges (상태) show who is connected. Right-click to hide a PC or hide offline PCs in bulk via **Ctrl+K**. A compact footer lets you restore hidden PCs.
- Tightened transport bounds, coalesced capture notifications and limited repeated keyframe requests. Hardened service input startup and desktop detection during display changes. Viewer frame polling now recovers after interruptions and pauses in hidden windows.

[Windows download](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어 다운로드](https://shrimpdev.win/ko/programs/tailnet-desk/)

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
