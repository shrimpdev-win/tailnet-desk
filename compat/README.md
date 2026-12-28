# `compat/` — Wire-Compatibility Test Crates (Test-Only)

This directory contains internal, non-published (`publish = false`) crates used
exclusively by the G2 protocol wire-compatibility gate:

- `compat/v110-protocol` (`tailnet-desk-protocol-v110`):
  **Frozen, byte-identical snapshot** of `crates/protocol` at v1.1.0
  (`d38a60135b9971d2d8de2bdbe3c987705ed9f211`).
  - **Do not edit** source files under `compat/v110-protocol/src/`.
  - `.gitattributes` pins `compat/v110-protocol/** -text` so Windows `autocrlf`
    cannot introduce CRLF drift against the v1.1.0 baseline.
- `compat/g2-e2e` (`tailnet-desk-g2-e2e`):
  Bidirectional TCP loopback E2E tests verifying that the production v1.2+/v1.3
  protocol & service host negotiation remain wire-compatible with frozen v1.1.0
  viewers and hosts, and that the runtime `allow_hevc` kill switch enforces
  default-OFF / opt-in-ON / `SessionResume` shrink semantics.

Run with:

```powershell
cargo test -p tailnet-desk-g2-e2e --locked
```
