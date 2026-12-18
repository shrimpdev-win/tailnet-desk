# Security policy

## Supported versions

| Version | Security updates |
| --- | --- |
| 1.0.x | Supported |
| Earlier versions | Unsupported |

Use the latest supported build on both PCs. Get the [Windows installer from the official site](https://shrimpdev.win/en/programs/tailnet-desk/).

## Report a vulnerability privately

Email **[shrimpdev001@gmail.com](mailto:shrimpdev001@gmail.com)** with the subject **TailnetDesk security report**. Keep sensitive reports out of public issues and pull requests.

Include the affected versions, host and viewer roles, Windows versions, relevant settings, expected behavior and impact. Describe what you observed on systems you control. Remove personal data, credentials, device identifiers and session contents. If sensitive evidence is necessary, arrange a private handoff before sending it.

## How access is limited

- **Peer identity.** TailnetDesk uses TLS 1.3 between peers on Tailscale. On first use, compare the SHA-256 host fingerprint over a trusted channel. The viewer pins it locally (TOFU). If it changes, stop and verify the new fingerprint directly with the host owner before trusting it.
- **Host approval.** Hosting is off by default. A new connection normally requires interactive approval or a configured unattended PIN. A view-only approval cannot be upgraded to control. The host can disconnect a session and disable remote access. Limit access to trusted devices using tailnet policies.
- **Remembered devices.** The host must opt in. Interactive approvals also require the host to allow future connections. The viewer opts in at connection time. Access is saved only after approval or successful unattended PIN authentication. A grant lasts up to 24 hours from the original authentication, with no sliding renewal. It is bound to the tailnet, both peer identities, the host fingerprint and the granted access level. The service checks the active Windows user when issuing and reusing grants. Sign-in and secure desktop restrictions still apply.
- **Revocation and recovery.** The host can revoke an individual device. Disabling the feature or remote access, or changing or removing the PIN, invalidates existing grants. Forgetting a host on the viewer removes the local credential. End an active connection separately. Brief recovery of the same interrupted session uses its own single-use ticket for up to 30 seconds and rechecks any linked grant. Expired or revoked grants cannot authorize a new connection.
- **Window placement.** Only a controller on the ordinary interactive desktop can select an eligible foreground window. Both peers must advertise window placement support. Finding the foreground window on a different monitor also requires both to advertise `moveForegroundWindow`. The viewer checks ownership of the initiating pane. The host identifies the actual source display and revalidates the session, window and display configuration before moving or restoring the window. The viewer receives a temporary reference, a bounded title and the source display ID on supported hosts. Treat screenshots of the picker as private. Raw window handles stay on the host.
- **Service and desktop isolation.** A LocalSystem worker serves the active console. When the Windows service is installed, UAC secure desktop control for authorized non-view-only console control sessions defaults to enabled and can be toggled ON or OFF persistently in **Settings → Host security** (`AllowUacControl`); disabling it pauses screen capture and input on Winlogon immediately. Logged-out Winlogon access remains restricted to administrator-configured unattended access, view-only sessions are never allowed on Winlogon, and clipboard sync and file transfers remain paused/cancelled on secure desktops. The optional Windows policy for Ctrl+Alt+Del (`SoftwareSASGeneration`) requires explicit opt-in during installation and permits all services on that PC to request the sequence.
- **File reception.** A viewer with control can send files without a prompt for each one. The service requires a verified, non-elevated console user for file operations. If it cannot establish that context, it refuses the operation. It checks paths for reparse points and verifies SHA-256 before finalizing a file. Received files never launch automatically. The viewer can list up to 20 recent names and sizes in its local TailnetDesk inbox. For a custom folder it checks only this app’s recorded receipts. This list stays on the viewing PC.
- **Local data.** Windows DPAPI protects host identity material and the viewer's random credential. The host checks a digest. Remembering a connection does not save the PIN. Settings, trusted fingerprints and quick-action thumbnails stay on the local PC. A custom icon is a PNG copy made through the file picker. The source path is discarded. When Windows advertises a file drop, TailnetDesk blocks accompanying text and image formats from clipboard sync.

## Prevent misuse

Use remote control only with authorization. Do not install it secretly, monitor people without consent or pressure anyone into sharing access. If you notice an unexpected connection, disconnect it, turn off remote access and review unattended access and tailnet device permissions before re-enabling hosting.
