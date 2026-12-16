# Contributing to TailnetDesk

## Report a bug or request a feature

Use the [issue templates](https://github.com/shrimpdev-win/tailnet-desk/issues/new/choose) for ordinary bugs and suggestions. For suspected vulnerabilities, follow [SECURITY.md](SECURITY.md) privately.

Include the app and Windows versions on each PC, which PC hosted the session, whether the service was active and the smallest steps that reproduce the problem. Describe the expected and observed results. For display issues, include the monitor layout and scaling. Use sample data and redact all private details.

## Set up a Windows development environment

Follow the [build prerequisites](README.md#build-from-source). Use Rust 1.92.0 or newer with the MSVC target, Node.js 22+, Python 3.11+ and Windows PowerShell. Install the Rust formatting and lint components, then restore the locked npm dependencies.

```powershell
rustup component add rustfmt clippy
npm ci --ignore-scripts
```

Run `npm run dev` for the desktop app. Use only machines you own or have explicit permission to test.

## Verify changes locally

Run the same checks as [Checks](.github/workflows/check.yml) from the repository root. Both installer tests use mocks. Run hardware tests that change the active display configuration only on a dedicated test PC.

```powershell
python -B src-tauri/ci/check-policy.py
powershell.exe -NoProfile -ExecutionPolicy Bypass -File src-tauri/nsis/test-service.ps1
powershell.exe -NoProfile -ExecutionPolicy Bypass -File src-tauri/nsis/test-rollback.ps1
cargo fmt --all -- --check
cargo check --workspace --locked
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo +stable install cargo-deny --version 0.22.3 --locked
cargo deny --locked check licenses
```

The license checker builds with stable even when the project uses Rust 1.92.0. Install a current stable toolchain with `rustup toolchain install stable --profile minimal` if needed.

## Open a pull request

1. Keep the change focused. Explain how to reproduce the issue and add a regression test when practical.
2. For user-facing text, update Korean, English, Simplified Chinese and Japanese together. For visual changes, use screenshots with fictional data.
3. Describe changes to host consent, desktop access, network messages or stored data. Preserve compatibility with peers that lack optional capabilities.
4. List checks you ran and any gaps. Leave out generated packages, local configuration and private logs.

Contributions are distributed under [GNU GPL-3.0-only](LICENSE). Include applicable third-party notices for new dependencies.
