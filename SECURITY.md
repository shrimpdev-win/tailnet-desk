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
- **Host approval.** Hosting is off by default. A host user approves incoming connections unless they have configured an unattended PIN and the viewer provides it. The host can disconnect a session and disable remote access. Limit access to trusted devices using tailnet policies.
- **Service and desktop isolation.** A LocalSystem worker serves the active console. Control of Winlogon and UAC screens requires local consent. The optional Windows policy for Ctrl+Alt+Del permits all services on that PC to request the sequence. Clipboard sync and file reception are restricted to the normal user desktop.
- **File reception.** A viewer with control can send files without a prompt for each one. The service requires a verified, non-elevated console user for file operations. If it cannot establish that context, it refuses the operation. It checks paths for reparse points and verifies SHA-256 before finalizing a file. Received files never launch automatically.
- **Local data.** Windows DPAPI protects host identity material. Settings and trusted fingerprints are stored locally. When Windows advertises a file drop, TailnetDesk blocks accompanying text and image formats from clipboard sync.

## Prevent misuse

Use remote control only with authorization. Do not install it secretly, monitor people without consent or pressure anyone into sharing access. If you notice an unexpected connection, disconnect it, turn off remote access and review unattended access and tailnet device permissions before re-enabling hosting.
