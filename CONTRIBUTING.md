# Contributing to TailnetDesk

## Report a bug or request a feature

Use the [issue templates](https://github.com/shrimpdev-win/tailnet-desk/issues/new/choose) for ordinary bugs and suggestions. For suspected vulnerabilities, follow [SECURITY.md](SECURITY.md) privately.

Include the app and Windows versions on each PC, which PC hosted the session, whether the service was active and the smallest steps that reproduce the problem. Describe the expected and observed results. For display issues, include the monitor layout and scaling. Use sample data and redact all private details.

## Set up a Windows development environment

Follow the [build prerequisites](README.md#build-from-source). Install rustup with the MSVC host, Node.js 22+, Python 3.11+ and Windows PowerShell. In this repository, rustup selects the compiler, rustfmt and Clippy from [rust-toolchain.toml](rust-toolchain.toml) without changing your global default. The minimum supported compiler is still Rust 1.92.0.

```powershell
rustup show active-toolchain
npm ci --ignore-scripts
```

Run `npm run dev` for the desktop app. Use only machines you own or have explicit permission to test.

## Verify changes locally

Run the same checks as [Checks](.github/workflows/check.yml) from the repository root, along with the local installer hook verification. Run hardware tests that change the active display configuration only on a dedicated test PC.

```powershell
python -B src-tauri/ci/check-policy.py
cargo test -p tailnet-desk-service --locked --lib manage::
powershell -ExecutionPolicy Bypass -File src-tauri/nsis/check-hooks.ps1
cargo fmt --all -- --check
cargo check --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo deny --locked check advisories bans licenses
```

Install [cargo-deny 0.22.3](https://github.com/EmbarkStudios/cargo-deny/releases/tag/0.22.3) once before the first dependency check. CI verifies the prebuilt binary and checks the Windows target specified in `deny.toml`. Windows builds, Clippy and Rust tests run on both 1.92.0 and stable.

### Where to make a change

- The two entry points are `ui/index.html` and `ui/viewer.html`. Load UI modules locally, use the builders in `ui/scripts/dom.js` and add translations under `ui/scripts/i18n/`. Use the existing style tokens and icons. Include a keyboard path, a cancel path and disabled states for controls.
- The viewer owns input routing and per-window presentation. `workspace-layout.js` matches display identities and orders tiles. `src-tauri/src/viewer.rs` checks which window owns a stream. An active monitor number is meaningful only in the current host configuration.
- Define new IPC operations in `ui/scripts/ipc.js`, register their handlers in `src-tauri/src/lib.rs` and add a local fixture in `ui/scripts/mock.js`. Keep host permission checks in Rust. For example, the window picker calls `src-tauri/src/window_move.rs`. Both host paths then use `crates/service/src/window_move.rs` and the Win32 checks in `crates/input/src/window_move/`.
- The viewer's saved access lives in `src-tauri/src/device_access.rs`. Hosts verify remembered grants in `crates/service/src/store/remember.rs`, offline TOTP/one-time access codes in `crates/service/src/store/totp_otc.rs`, and DPAPI-encrypted security logs in `crates/service/src/store/security_log.rs`. Test rejection, revocation and older peers whenever changing the optional capabilities in `crates/protocol`.

### Viewer and launcher regression tests

After `npm ci --ignore-scripts`, run `npm run test:workspace`. The tests use Playwright's headless shell. Install it once with `npx playwright-core install chromium-headless-shell`; without it the tests stop with an error. They do not switch to the installed Chrome, because each start with a new profile counts as a failed Windows sign-in, so a full run can lock your account for several minutes. Only CI falls back to the installed Chrome or Microsoft Edge. Set `CHROME_PATH` to use another Chromium executable; full Chrome, Chromium and Edge can add failed sign-ins in the same way.

CI distributes the same files across five Windows runners. To reproduce one group locally, run `node tests/run-all.cjs 2 --shard=1/5` with the shard number from the failed job. Append `--list` to see the selected files without launching a browser.

The tests use a temporary browser profile, the local UI and mock peers. They exercise keyboard and pointer isolation, monitor identity, splitting and rejoining, toolbar geometry, hidden command execution, dock recovery, file tabs, live theme changes, action editing, consent, expiry and revocation. Use `node tests/workspace-layout.cjs` for just the layout logic, and run targeted Node regression suites (`tests/v13-settings-auth.cjs`, `tests/v13-loupe-filters.cjs`, `tests/v13-integration-wiring.cjs`, `tests/uac-settings.cjs`, `tests/prelogin-settings.cjs`, `tests/update-check.cjs`, `tests/paste-sync-order.cjs`, `crates/installer/tests/wizard.cjs`) when modifying those areas.

For an isolated Windows check on an interactive desktop with two or more displays, run the following command. It moves a hidden test window between real displays, checks normal and maximized restoration and tests protection flags.

```powershell
cargo test --workspace --locked isolated_hidden_frame_placement_and_protection -- --ignored --nocapture
```

To exercise the shipped viewer in a hidden WebView2 window, run the test below on an interactive Windows desktop. It uses a temporary profile, real Tauri IPC and a synthetic session. It checks monitor ownership, denied moves and a desktop state transition. It does not start a host, access saved credentials or send remote input.

```powershell
cargo test -p tailnet-desk --lib --locked -j 2 isolated_viewer_webview_uses_native_snapshots -- --ignored --nocapture --test-threads=1
```

To check recovery from a WebView2 crash, run the test below on an interactive Windows desktop. It kills only the WebView2 process of its own hidden windows and checks that they return with the same session.

```powershell
cargo test --workspace --locked windows_and_session_survive_a_dead_webview -- --ignored --nocapture --test-threads=1
```

### Check on two authorized Windows PCs

1. Exercise both the ordinary host and the Windows service. With a test document active on monitor 1, use **F8** to move it to a hidden monitor. Confirm that the viewer stays on monitor 1 and the video subscription set is unchanged. Test **View**, **Undo**, a detached viewer and mixed scaling.
2. Cancel with **Esc**, change focus, close the target and change the display configuration while the picker is open. Confirm that ordinary dragging, text selection and file drops work and that no remote keys or buttons stay pressed.
3. Verify one-time and view-only approvals, a denied remember request, relaunch, fixed expiry, revocation and a PIN change. Test brief session recovery separately. Check Windows account switching, lock and UAC boundaries on a dedicated host.
4. Connect to an older peer and verify ordinary viewing and control without the optional commands. Record native and browser results separately. Never include credentials, real application titles or private screen content in reports.

## Open a pull request

1. Keep the change focused. Explain how to reproduce the issue and add a regression test when practical.
2. For user-facing text, update Korean, English, Simplified Chinese and Japanese together (and keep `README.md`, `README.ko.md`, `README.ja.md` and `README.zh.md` in sync for user-visible features). For visual changes, use screenshots with fictional data.
3. Describe changes to host consent, desktop access, network messages or stored data. Preserve compatibility with peers that lack optional capabilities.
4. List checks you ran and any gaps. Leave out generated packages, local configuration and private logs.

Contributions are distributed under [GNU GPL-3.0-only](LICENSE). Include applicable third-party notices for new dependencies.
