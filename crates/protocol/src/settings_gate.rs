//! Pure settings-access protection types and deterministic gate evaluation.
//!
//! Shared between the Windows service (`tailnet-desk-service`), the in-app host
//! (`src-tauri`), and the UI DTO boundary so every layer enforces one contract.
use crate::{AuthMode, PeerInboundPolicy, UnattendedAuthMode};
use serde::{Deserialize, Serialize};

pub const SETTINGS_PROTECTION_SCHEMA_VERSION: u16 = 1;

fn default_schema_version() -> u16 {
    SETTINGS_PROTECTION_SCHEMA_VERSION
}

/// Controls whether a connected remote session can enter or modify settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteSettingsAccess {
    /// Default: remote sessions can open and edit settings as before.
    #[default]
    AllowAll,
    /// Only an explicitly `Trusted` peer on a non-OTC, non-view-only session.
    TrustedOnly,
    /// Explicitly `Trusted` peer plus one OTP verification in this session.
    TrustedWithOtp,
    /// Blocked during any active remote session (must pause or disconnect first).
    PausedOrLocalOnly,
}

impl RemoteSettingsAccess {
    /// Total strictness order from loosest to strictest.
    pub const fn strictness(self) -> u8 {
        match self {
            Self::AllowAll => 0,
            Self::TrustedOnly => 1,
            Self::TrustedWithOtp => 2,
            Self::PausedOrLocalOnly => 3,
        }
    }

    pub const fn is_weakening(self, next: Self) -> bool {
        next.strictness() < self.strictness()
    }

    pub const fn requires_totp(self) -> bool {
        matches!(self, Self::TrustedWithOtp)
    }

    /// Fail-closed downgrade when TOTP is disabled so remote access never loosens.
    pub const fn downgrade_without_totp(self) -> Self {
        match self {
            Self::TrustedWithOtp => Self::PausedOrLocalOnly,
            other => other,
        }
    }
}

/// Optional local (and monotonically inherited remote) authentication required
/// before entering or editing host settings. Service-mode only; defaults to `Off`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LocalSettingsAuth {
    #[default]
    Off,
    PinOnly,
    TotpOnly,
    PinAndTotp,
}

impl LocalSettingsAuth {
    pub const fn from_unattended(mode: UnattendedAuthMode) -> Self {
        match mode {
            UnattendedAuthMode::PinOnly => Self::PinOnly,
            UnattendedAuthMode::TotpOnly => Self::TotpOnly,
            UnattendedAuthMode::PinAndTotp => Self::PinAndTotp,
        }
    }

    pub const fn to_unattended(self) -> Option<UnattendedAuthMode> {
        match self {
            Self::Off => None,
            Self::PinOnly => Some(UnattendedAuthMode::PinOnly),
            Self::TotpOnly => Some(UnattendedAuthMode::TotpOnly),
            Self::PinAndTotp => Some(UnattendedAuthMode::PinAndTotp),
        }
    }

    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub const fn required_factors(self) -> RequiredFactors {
        match self {
            Self::Off => RequiredFactors::NONE,
            Self::PinOnly => RequiredFactors {
                pin: true,
                totp: false,
            },
            Self::TotpOnly => RequiredFactors {
                pin: false,
                totp: true,
            },
            Self::PinAndTotp => RequiredFactors {
                pin: true,
                totp: true,
            },
        }
    }

    /// True if `next` removes any authentication factor required by `self`.
    pub const fn is_weakening(self, next: Self) -> bool {
        let cur = self.required_factors();
        let nxt = next.required_factors();
        (cur.pin && !nxt.pin) || (cur.totp && !nxt.totp)
    }

    /// True if `next` adds any new authentication factor over `self`.
    pub const fn is_strengthening(self, next: Self) -> bool {
        let cur = self.required_factors();
        let nxt = next.required_factors();
        (!cur.pin && nxt.pin) || (!cur.totp && nxt.totp)
    }

    /// Automatic anti-lockout downgrade when the unattended PIN is cleared.
    pub const fn downgrade_without_pin(self) -> Self {
        match self {
            Self::PinAndTotp => Self::TotpOnly,
            Self::PinOnly => Self::Off,
            other => other,
        }
    }

    /// Automatic anti-lockout downgrade when TOTP is disabled.
    pub const fn downgrade_without_totp(self) -> Self {
        match self {
            Self::PinAndTotp => Self::PinOnly,
            Self::TotpOnly => Self::Off,
            other => other,
        }
    }
}

/// Authoritative settings-protection policy persisted outside `ServiceHostOptions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsProtectionPolicy {
    #[serde(default = "default_schema_version")]
    pub schema_version: u16,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub remote: RemoteSettingsAccess,
    #[serde(default)]
    pub local: LocalSettingsAuth,
}

impl Default for SettingsProtectionPolicy {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_PROTECTION_SCHEMA_VERSION,
            revision: 0,
            remote: RemoteSettingsAccess::AllowAll,
            local: LocalSettingsAuth::Off,
        }
    }
}

impl SettingsProtectionPolicy {
    pub const fn is_unrestricted(&self) -> bool {
        matches!(self.remote, RemoteSettingsAccess::AllowAll)
            && matches!(self.local, LocalSettingsAuth::Off)
    }
}

/// Pair of authentication factors required or satisfied for settings access.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequiredFactors {
    pub pin: bool,
    pub totp: bool,
}

impl RequiredFactors {
    pub const NONE: Self = Self {
        pin: false,
        totp: false,
    };

    pub const fn is_empty(self) -> bool {
        !self.pin && !self.totp
    }

    pub const fn union(self, other: Self) -> Self {
        Self {
            pin: self.pin || other.pin,
            totp: self.totp || other.totp,
        }
    }

    pub const fn contains(self, required: Self) -> bool {
        (!required.pin || self.pin) && (!required.totp || self.totp)
    }

    pub const fn missing(self, satisfied: Self) -> Self {
        Self {
            pin: self.pin && !satisfied.pin,
            totp: self.totp && !satisfied.totp,
        }
    }
}

/// Distinguishes supported service protection, old-service skew, and outage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SettingsProtectionSupport {
    #[default]
    Supported,
    Unsupported,
    Unavailable,
}

/// Gate verdict returned by the host backend and mirrored to the UI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SettingsGateState {
    #[default]
    Allowed,
    AuthenticationRequired {
        pin: bool,
        totp: bool,
        #[serde(
            default,
            alias = "remote_session",
            skip_serializing_if = "std::ops::Not::not"
        )]
        remote_session: bool,
    },
    BlockedByRemote {
        #[serde(alias = "can_pause")]
        can_pause: bool,
    },
    RecoveryRequired,
    Unsupported,
    Unavailable,
}

impl SettingsGateState {
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }
}

/// Authoritative snapshot pushed in `HostSnapshot` and `GetSettingsAccess`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsAccessSnapshot {
    pub support: SettingsProtectionSupport,
    /// Gate for `SettingsOperation::SensitiveRead`.
    pub gate: SettingsGateState,
    /// Gate for `Mutate`; absent when the sender did not evaluate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutate_gate: Option<SettingsGateState>,
    /// Gate for `Weaken`; absent when the sender did not evaluate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weaken_gate: Option<SettingsGateState>,
    pub policy: SettingsProtectionPolicy,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_auth_supported: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lease_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_unix: Option<u64>,
}

/// Request classification enforced exhaustively at the central gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsOperation {
    /// Minimal status observation needed by launcher chrome.
    Public,
    /// Emergency stop / privacy pause / disable hosting: never gated.
    Safety,
    /// Going on with a session that was paused at this PC. Never gated either. But it gives
    /// access, so it is void once its caller gives up, and it ends the local unlock.
    Resume,
    /// One-shot interactive incoming approval/rejection.
    Approval,
    /// Sensitive audit/diagnostics/protection reads.
    SensitiveRead,
    /// Ordinary settings mutations.
    Mutate,
    /// Security-weakening or privilege-bearing mutations.
    Weaken,
    /// Submitting PIN/OTP to obtain a settings lease.
    Unlock,
    /// Explicit local administrator offline recovery.
    Recovery,
}

/// Current host session mode observed authoritatively by the backend.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SettingsSessionMode {
    #[default]
    Local,
    Paused {
        trusted_eligible: bool,
    },
    Remote {
        trusted_eligible: bool,
        /// True only when this remote session actually proved TOTP at login
        /// (`TotpOnly` or `PinAndTotp`). Never true for `RememberedDevice` or `PinOnly`.
        session_otp_verified: bool,
    },
}

/// Pure input context for [`evaluate_settings_gate`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SettingsGateContext {
    pub support: SettingsProtectionSupport,
    pub store_corrupted: bool,
    pub session: SettingsSessionMode,
    pub configured_factors: RequiredFactors,
    pub lease_factors: RequiredFactors,
}

/// Strict trust qualification for remote settings access (Invariant I3).
///
/// Only an explicitly `Trusted` peer on a non-`OneTimeCode`, non-`view_only`
/// control session qualifies. Unknown/legacy `origin_auth_mode` fails closed.
pub const fn is_trusted_for_settings(
    peer_policy: PeerInboundPolicy,
    origin_auth_mode: Option<AuthMode>,
    view_only: bool,
) -> bool {
    if view_only || !matches!(peer_policy, PeerInboundPolicy::Trusted) {
        return false;
    }
    match origin_auth_mode {
        Some(AuthMode::OneTimeCode) | None => false,
        Some(
            AuthMode::HostApprovalPopup
            | AuthMode::UnattendedPin
            | AuthMode::RememberedDevice
            | AuthMode::TotpOnly
            | AuthMode::SessionResume,
        ) => true,
    }
}

/// Effective UAC secure-desktop permission for an active remote session (Invariant I11).
///
/// Under default `AllowAll`, existing behavior is preserved bit-for-bit.
/// Once remote settings protection is enabled, sessions that do not satisfy
/// the remote trust tier cannot control UAC secure desktops.
pub const fn effective_uac_for_session(
    allow_uac_control: bool,
    remote: RemoteSettingsAccess,
    trusted_eligible: bool,
) -> bool {
    if !allow_uac_control {
        return false;
    }
    match remote {
        RemoteSettingsAccess::AllowAll => true,
        RemoteSettingsAccess::TrustedOnly | RemoteSettingsAccess::TrustedWithOtp => {
            trusted_eligible
        }
        RemoteSettingsAccess::PausedOrLocalOnly => false,
    }
}

/// Single deterministic policy evaluator shared by service, in-app host, and tests.
pub const fn evaluate_settings_gate(
    policy: &SettingsProtectionPolicy,
    ctx: &SettingsGateContext,
    operation: SettingsOperation,
) -> SettingsGateState {
    match operation {
        SettingsOperation::Public
        | SettingsOperation::Safety
        | SettingsOperation::Resume
        | SettingsOperation::Approval
        | SettingsOperation::Recovery => return SettingsGateState::Allowed,
        SettingsOperation::SensitiveRead
        | SettingsOperation::Mutate
        | SettingsOperation::Weaken
        | SettingsOperation::Unlock => {}
    }

    match ctx.support {
        SettingsProtectionSupport::Unsupported => return SettingsGateState::Unsupported,
        SettingsProtectionSupport::Unavailable => return SettingsGateState::Unavailable,
        SettingsProtectionSupport::Supported => {}
    }

    if ctx.store_corrupted {
        return SettingsGateState::RecoveryRequired;
    }

    if matches!(operation, SettingsOperation::Unlock) {
        return match ctx.session {
            SettingsSessionMode::Remote {
                trusted_eligible, ..
            } => match policy.remote {
                RemoteSettingsAccess::PausedOrLocalOnly => {
                    SettingsGateState::BlockedByRemote { can_pause: true }
                }
                RemoteSettingsAccess::TrustedOnly | RemoteSettingsAccess::TrustedWithOtp
                    if !trusted_eligible =>
                {
                    SettingsGateState::BlockedByRemote { can_pause: true }
                }
                RemoteSettingsAccess::TrustedWithOtp if !ctx.configured_factors.totp => {
                    SettingsGateState::BlockedByRemote { can_pause: true }
                }
                RemoteSettingsAccess::AllowAll
                | RemoteSettingsAccess::TrustedOnly
                | RemoteSettingsAccess::TrustedWithOtp => SettingsGateState::Allowed,
            },
            SettingsSessionMode::Local | SettingsSessionMode::Paused { .. } => {
                SettingsGateState::Allowed
            }
        };
    }

    match ctx.session {
        SettingsSessionMode::Remote {
            trusted_eligible,
            session_otp_verified,
        } => {
            match policy.remote {
                RemoteSettingsAccess::AllowAll => {}
                RemoteSettingsAccess::PausedOrLocalOnly => {
                    return SettingsGateState::BlockedByRemote { can_pause: true };
                }
                RemoteSettingsAccess::TrustedOnly => {
                    if !trusted_eligible {
                        return SettingsGateState::BlockedByRemote { can_pause: true };
                    }
                }
                RemoteSettingsAccess::TrustedWithOtp => {
                    if !trusted_eligible || !ctx.configured_factors.totp {
                        return SettingsGateState::BlockedByRemote { can_pause: true };
                    }
                }
            }

            let remote_req = RequiredFactors {
                pin: false,
                totp: matches!(policy.remote, RemoteSettingsAccess::TrustedWithOtp),
            };
            let total_req = remote_req.union(policy.local.required_factors());
            if !ctx.configured_factors.contains(total_req) {
                return SettingsGateState::RecoveryRequired;
            }
            let satisfied = ctx.lease_factors.union(RequiredFactors {
                pin: false,
                totp: session_otp_verified,
            });
            let missing = total_req.missing(satisfied);
            if missing.is_empty() {
                SettingsGateState::Allowed
            } else {
                SettingsGateState::AuthenticationRequired {
                    pin: missing.pin,
                    totp: missing.totp,
                    remote_session: true,
                }
            }
        }
        SettingsSessionMode::Paused { trusted_eligible } => {
            let local_req = policy.local.required_factors();
            if !ctx.configured_factors.contains(local_req) {
                return SettingsGateState::RecoveryRequired;
            }
            let pause_weaken_req = if matches!(operation, SettingsOperation::Weaken)
                && !trusted_eligible
                && !matches!(policy.remote, RemoteSettingsAccess::AllowAll)
                && !ctx.configured_factors.is_empty()
            {
                ctx.configured_factors
            } else {
                RequiredFactors::NONE
            };
            let total_req = local_req.union(pause_weaken_req);
            let missing = total_req.missing(ctx.lease_factors);
            if missing.is_empty() {
                SettingsGateState::Allowed
            } else {
                SettingsGateState::AuthenticationRequired {
                    pin: missing.pin,
                    totp: missing.totp,
                    remote_session: false,
                }
            }
        }
        SettingsSessionMode::Local => {
            let local_req = policy.local.required_factors();
            if !ctx.configured_factors.contains(local_req) {
                return SettingsGateState::RecoveryRequired;
            }
            let missing = local_req.missing(ctx.lease_factors);
            if missing.is_empty() {
                SettingsGateState::Allowed
            } else {
                SettingsGateState::AuthenticationRequired {
                    pin: missing.pin,
                    totp: missing.totp,
                    remote_session: false,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOTH: RequiredFactors = RequiredFactors {
        pin: true,
        totp: true,
    };

    fn ctx(
        session: SettingsSessionMode,
        configured: RequiredFactors,
        lease: RequiredFactors,
    ) -> SettingsGateContext {
        SettingsGateContext {
            support: SettingsProtectionSupport::Supported,
            store_corrupted: false,
            session,
            configured_factors: configured,
            lease_factors: lease,
        }
    }

    #[test]
    fn default_policy_matches_unrestricted_behavior() {
        let policy = SettingsProtectionPolicy::default();
        for session in [
            SettingsSessionMode::Local,
            SettingsSessionMode::Paused {
                trusted_eligible: false,
            },
            SettingsSessionMode::Remote {
                trusted_eligible: false,
                session_otp_verified: false,
            },
        ] {
            for op in [
                SettingsOperation::Public,
                SettingsOperation::Safety,
                SettingsOperation::Resume,
                SettingsOperation::Approval,
                SettingsOperation::SensitiveRead,
                SettingsOperation::Mutate,
                SettingsOperation::Weaken,
                SettingsOperation::Unlock,
                SettingsOperation::Recovery,
            ] {
                assert_eq!(
                    evaluate_settings_gate(
                        &policy,
                        &ctx(session, RequiredFactors::NONE, RequiredFactors::NONE),
                        op
                    ),
                    SettingsGateState::Allowed
                );
            }
        }
    }

    #[test]
    fn trust_qualification_rejects_otc_view_only_and_non_trusted() {
        assert!(is_trusted_for_settings(
            PeerInboundPolicy::Trusted,
            Some(AuthMode::UnattendedPin),
            false
        ));
        assert!(is_trusted_for_settings(
            PeerInboundPolicy::Trusted,
            Some(AuthMode::TotpOnly),
            false
        ));
        assert!(is_trusted_for_settings(
            PeerInboundPolicy::Trusted,
            Some(AuthMode::RememberedDevice),
            false
        ));
        assert!(is_trusted_for_settings(
            PeerInboundPolicy::Trusted,
            Some(AuthMode::HostApprovalPopup),
            false
        ));
        assert!(!is_trusted_for_settings(
            PeerInboundPolicy::Trusted,
            Some(AuthMode::OneTimeCode),
            false
        ));
        assert!(!is_trusted_for_settings(
            PeerInboundPolicy::Trusted,
            Some(AuthMode::UnattendedPin),
            true
        ));
        assert!(!is_trusted_for_settings(
            PeerInboundPolicy::Trusted,
            None,
            false
        ));
        for policy in [
            PeerInboundPolicy::Default,
            PeerInboundPolicy::AlwaysApprove,
            PeerInboundPolicy::Blocked,
        ] {
            assert!(!is_trusted_for_settings(
                policy,
                Some(AuthMode::UnattendedPin),
                false
            ));
        }
    }

    #[test]
    fn monotonic_dominance_union_matrix() {
        let trusted_no_otp = SettingsSessionMode::Remote {
            trusted_eligible: true,
            session_otp_verified: false,
        };
        let trusted_with_otp = SettingsSessionMode::Remote {
            trusted_eligible: true,
            session_otp_verified: true,
        };
        let untrusted = SettingsSessionMode::Remote {
            trusted_eligible: false,
            session_otp_verified: false,
        };

        // AllowAll + Local PinAndTotp must STILL demand PinAndTotp remotely.
        let p = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::AllowAll,
            local: LocalSettingsAuth::PinAndTotp,
            ..Default::default()
        };
        assert_eq!(
            evaluate_settings_gate(
                &p,
                &ctx(untrusted, BOTH, RequiredFactors::NONE),
                SettingsOperation::Mutate
            ),
            SettingsGateState::AuthenticationRequired {
                pin: true,
                totp: true,
                remote_session: true,
            }
        );

        // TrustedWithOtp + Off: OTP login satisfies OTP immediately; PIN-only login demands OTP once.
        let p = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::TrustedWithOtp,
            local: LocalSettingsAuth::Off,
            ..Default::default()
        };
        assert_eq!(
            evaluate_settings_gate(
                &p,
                &ctx(trusted_with_otp, BOTH, RequiredFactors::NONE),
                SettingsOperation::Mutate
            ),
            SettingsGateState::Allowed
        );
        assert_eq!(
            evaluate_settings_gate(
                &p,
                &ctx(trusted_no_otp, BOTH, RequiredFactors::NONE),
                SettingsOperation::Mutate
            ),
            SettingsGateState::AuthenticationRequired {
                pin: false,
                totp: true,
                remote_session: true,
            }
        );
        assert_eq!(
            evaluate_settings_gate(
                &p,
                &ctx(
                    trusted_no_otp,
                    BOTH,
                    RequiredFactors {
                        pin: false,
                        totp: true
                    }
                ),
                SettingsOperation::Mutate
            ),
            SettingsGateState::Allowed
        );
        assert_eq!(
            evaluate_settings_gate(&p, &ctx(untrusted, BOTH, BOTH), SettingsOperation::Mutate),
            SettingsGateState::BlockedByRemote { can_pause: true }
        );

        // TrustedWithOtp + Local PinOnly: union requires both PIN and OTP.
        let p = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::TrustedWithOtp,
            local: LocalSettingsAuth::PinOnly,
            ..Default::default()
        };
        assert_eq!(
            evaluate_settings_gate(
                &p,
                &ctx(trusted_no_otp, BOTH, RequiredFactors::NONE),
                SettingsOperation::Mutate
            ),
            SettingsGateState::AuthenticationRequired {
                pin: true,
                totp: true,
                remote_session: true,
            }
        );
        // Session already verified OTP at login -> only PIN remains.
        assert_eq!(
            evaluate_settings_gate(
                &p,
                &ctx(trusted_with_otp, BOTH, RequiredFactors::NONE),
                SettingsOperation::Mutate
            ),
            SettingsGateState::AuthenticationRequired {
                pin: true,
                totp: false,
                remote_session: true,
            }
        );
    }

    #[test]
    fn paused_untrusted_blocks_weaken_when_credentials_exist_but_allows_read_mutate() {
        let p = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::TrustedOnly,
            local: LocalSettingsAuth::Off,
            ..Default::default()
        };
        let paused = SettingsSessionMode::Paused {
            trusted_eligible: false,
        };
        assert_eq!(
            evaluate_settings_gate(
                &p,
                &ctx(paused, BOTH, RequiredFactors::NONE),
                SettingsOperation::Mutate
            ),
            SettingsGateState::Allowed
        );
        assert_eq!(
            evaluate_settings_gate(
                &p,
                &ctx(paused, BOTH, RequiredFactors::NONE),
                SettingsOperation::Weaken
            ),
            SettingsGateState::AuthenticationRequired {
                pin: true,
                totp: true,
                remote_session: false,
            }
        );
        assert_eq!(
            evaluate_settings_gate(&p, &ctx(paused, BOTH, BOTH), SettingsOperation::Weaken),
            SettingsGateState::Allowed
        );
    }

    #[test]
    fn safety_approval_and_recovery_are_never_blocked_even_when_corrupted() {
        let p = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::PausedOrLocalOnly,
            local: LocalSettingsAuth::PinAndTotp,
            ..Default::default()
        };
        let corrupted = SettingsGateContext {
            support: SettingsProtectionSupport::Supported,
            store_corrupted: true,
            session: SettingsSessionMode::Remote {
                trusted_eligible: false,
                session_otp_verified: false,
            },
            configured_factors: RequiredFactors::NONE,
            lease_factors: RequiredFactors::NONE,
        };
        for op in [
            SettingsOperation::Public,
            SettingsOperation::Safety,
            SettingsOperation::Resume,
            SettingsOperation::Approval,
            SettingsOperation::Recovery,
        ] {
            assert_eq!(
                evaluate_settings_gate(&p, &corrupted, op),
                SettingsGateState::Allowed
            );
        }
        assert_eq!(
            evaluate_settings_gate(&p, &corrupted, SettingsOperation::Mutate),
            SettingsGateState::RecoveryRequired
        );
    }

    #[test]
    fn untrusted_remote_cannot_attempt_unlock() {
        let p = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::TrustedOnly,
            local: LocalSettingsAuth::PinOnly,
            ..Default::default()
        };
        let untrusted = SettingsSessionMode::Remote {
            trusted_eligible: false,
            session_otp_verified: false,
        };
        assert_eq!(
            evaluate_settings_gate(
                &p,
                &ctx(untrusted, BOTH, RequiredFactors::NONE),
                SettingsOperation::Unlock
            ),
            SettingsGateState::BlockedByRemote { can_pause: true }
        );
    }

    #[test]
    fn credential_downgrade_invariants() {
        assert_eq!(
            LocalSettingsAuth::PinAndTotp.downgrade_without_pin(),
            LocalSettingsAuth::TotpOnly
        );
        assert_eq!(
            LocalSettingsAuth::PinOnly.downgrade_without_pin(),
            LocalSettingsAuth::Off
        );
        assert_eq!(
            LocalSettingsAuth::PinAndTotp.downgrade_without_totp(),
            LocalSettingsAuth::PinOnly
        );
        assert_eq!(
            LocalSettingsAuth::TotpOnly.downgrade_without_totp(),
            LocalSettingsAuth::Off
        );
        assert_eq!(
            RemoteSettingsAccess::TrustedWithOtp.downgrade_without_totp(),
            RemoteSettingsAccess::PausedOrLocalOnly
        );
    }

    #[test]
    fn effective_uac_respects_remote_protection() {
        assert!(effective_uac_for_session(
            true,
            RemoteSettingsAccess::AllowAll,
            false
        ));
        assert!(!effective_uac_for_session(
            false,
            RemoteSettingsAccess::AllowAll,
            true
        ));
        assert!(effective_uac_for_session(
            true,
            RemoteSettingsAccess::TrustedOnly,
            true
        ));
        assert!(!effective_uac_for_session(
            true,
            RemoteSettingsAccess::TrustedOnly,
            false
        ));
        assert!(effective_uac_for_session(
            true,
            RemoteSettingsAccess::TrustedWithOtp,
            true
        ));
        assert!(!effective_uac_for_session(
            true,
            RemoteSettingsAccess::TrustedWithOtp,
            false
        ));
        assert!(!effective_uac_for_session(
            true,
            RemoteSettingsAccess::PausedOrLocalOnly,
            true
        ));
    }

    #[test]
    fn strictness_monotonicity_across_full_grid() {
        let remotes = [
            RemoteSettingsAccess::AllowAll,
            RemoteSettingsAccess::TrustedOnly,
            RemoteSettingsAccess::TrustedWithOtp,
            RemoteSettingsAccess::PausedOrLocalOnly,
        ];
        let locals = [
            LocalSettingsAuth::Off,
            LocalSettingsAuth::PinOnly,
            LocalSettingsAuth::TotpOnly,
            LocalSettingsAuth::PinAndTotp,
        ];
        let sessions = [
            SettingsSessionMode::Local,
            SettingsSessionMode::Paused {
                trusted_eligible: true,
            },
            SettingsSessionMode::Paused {
                trusted_eligible: false,
            },
            SettingsSessionMode::Remote {
                trusted_eligible: true,
                session_otp_verified: true,
            },
            SettingsSessionMode::Remote {
                trusted_eligible: true,
                session_otp_verified: false,
            },
            SettingsSessionMode::Remote {
                trusted_eligible: false,
                session_otp_verified: false,
            },
        ];
        let ops = [
            SettingsOperation::SensitiveRead,
            SettingsOperation::Mutate,
            SettingsOperation::Weaken,
        ];
        for session in sessions {
            for op in ops {
                for local in locals {
                    // Stricter remote policy must never allow when a looser remote policy did not.
                    for pair in remotes.windows(2) {
                        let looser = SettingsProtectionPolicy {
                            remote: pair[0],
                            local,
                            ..Default::default()
                        };
                        let stricter = SettingsProtectionPolicy {
                            remote: pair[1],
                            local,
                            ..Default::default()
                        };
                        let g_loose = evaluate_settings_gate(
                            &looser,
                            &ctx(session, BOTH, RequiredFactors::NONE),
                            op,
                        );
                        let g_strict = evaluate_settings_gate(
                            &stricter,
                            &ctx(session, BOTH, RequiredFactors::NONE),
                            op,
                        );
                        if !g_loose.is_allowed() {
                            assert!(
                                !g_strict.is_allowed(),
                                "monotonicity broken: {looser:?} -> {g_loose:?}, {stricter:?} -> {g_strict:?} ({session:?}, {op:?})"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn support_states_and_unlock_gate_enforce_all_boundaries() {
        let pin_only = RequiredFactors {
            pin: true,
            totp: false,
        };
        let policy = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::TrustedWithOtp,
            local: LocalSettingsAuth::PinOnly,
            ..Default::default()
        };

        // Unsupported and Unavailable still allow Safety/Approval/Recovery,
        // and take precedence over store_corrupted on gated operations.
        for (support, expected) in [
            (
                SettingsProtectionSupport::Unsupported,
                SettingsGateState::Unsupported,
            ),
            (
                SettingsProtectionSupport::Unavailable,
                SettingsGateState::Unavailable,
            ),
        ] {
            let state = SettingsGateContext {
                support,
                store_corrupted: true,
                session: SettingsSessionMode::Local,
                configured_factors: RequiredFactors::NONE,
                lease_factors: RequiredFactors::NONE,
            };
            for op in [
                SettingsOperation::Public,
                SettingsOperation::Safety,
                SettingsOperation::Resume,
                SettingsOperation::Approval,
                SettingsOperation::Recovery,
            ] {
                assert_eq!(
                    evaluate_settings_gate(&policy, &state, op),
                    SettingsGateState::Allowed
                );
            }
            for op in [
                SettingsOperation::SensitiveRead,
                SettingsOperation::Mutate,
                SettingsOperation::Weaken,
                SettingsOperation::Unlock,
            ] {
                assert_eq!(evaluate_settings_gate(&policy, &state, op), expected);
            }
        }

        // Corrupted store blocks Unlock as RecoveryRequired.
        let corrupted = SettingsGateContext {
            store_corrupted: true,
            ..ctx(SettingsSessionMode::Local, BOTH, RequiredFactors::NONE)
        };
        assert_eq!(
            evaluate_settings_gate(&policy, &corrupted, SettingsOperation::Unlock),
            SettingsGateState::RecoveryRequired
        );

        let trusted = SettingsSessionMode::Remote {
            trusted_eligible: true,
            session_otp_verified: false,
        };
        let untrusted = SettingsSessionMode::Remote {
            trusted_eligible: false,
            session_otp_verified: false,
        };
        let paused = SettingsSessionMode::Paused {
            trusted_eligible: false,
        };
        let blocked = SettingsGateState::BlockedByRemote { can_pause: true };

        // TrustedWithOtp without configured TOTP blocks both Unlock and Mutate remotely.
        assert_eq!(
            evaluate_settings_gate(
                &policy,
                &ctx(trusted, pin_only, RequiredFactors::NONE),
                SettingsOperation::Unlock
            ),
            blocked
        );
        assert_eq!(
            evaluate_settings_gate(
                &policy,
                &ctx(trusted, pin_only, RequiredFactors::NONE),
                SettingsOperation::Mutate
            ),
            blocked
        );
        assert_eq!(
            evaluate_settings_gate(
                &policy,
                &ctx(trusted, BOTH, RequiredFactors::NONE),
                SettingsOperation::Unlock
            ),
            SettingsGateState::Allowed
        );

        // PausedOrLocalOnly blocks even trusted remote Unlock, while Local/Paused allow it.
        let local_only = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::PausedOrLocalOnly,
            local: LocalSettingsAuth::PinOnly,
            ..Default::default()
        };
        assert_eq!(
            evaluate_settings_gate(
                &local_only,
                &ctx(trusted, BOTH, RequiredFactors::NONE),
                SettingsOperation::Unlock
            ),
            blocked
        );
        for session in [SettingsSessionMode::Local, paused] {
            assert_eq!(
                evaluate_settings_gate(
                    &local_only,
                    &ctx(session, BOTH, RequiredFactors::NONE),
                    SettingsOperation::Unlock
                ),
                SettingsGateState::Allowed
            );
        }

        // AllowAll permits Unlock even from an untrusted remote session.
        let allow_all = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::AllowAll,
            local: LocalSettingsAuth::PinOnly,
            ..Default::default()
        };
        assert_eq!(
            evaluate_settings_gate(
                &allow_all,
                &ctx(untrusted, pin_only, RequiredFactors::NONE),
                SettingsOperation::Unlock
            ),
            SettingsGateState::Allowed
        );
    }

    #[test]
    fn paused_local_and_partial_factor_branches_match_policy() {
        let pin_only = RequiredFactors {
            pin: true,
            totp: false,
        };
        let totp_only = RequiredFactors {
            pin: false,
            totp: true,
        };
        let trusted_no_otp = SettingsSessionMode::Remote {
            trusted_eligible: true,
            session_otp_verified: false,
        };
        let trusted_with_otp = SettingsSessionMode::Remote {
            trusted_eligible: true,
            session_otp_verified: true,
        };

        // Remote missing configured factor triggers RecoveryRequired.
        let dual_local = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::AllowAll,
            local: LocalSettingsAuth::PinAndTotp,
            ..Default::default()
        };
        assert_eq!(
            evaluate_settings_gate(
                &dual_local,
                &ctx(trusted_no_otp, pin_only, RequiredFactors::NONE),
                SettingsOperation::SensitiveRead
            ),
            SettingsGateState::RecoveryRequired
        );

        // Remote partial lease (PIN leased) + session OTP satisfies PinAndTotp;
        // without session OTP only TOTP remains missing.
        let strict = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::TrustedWithOtp,
            local: LocalSettingsAuth::PinAndTotp,
            ..Default::default()
        };
        assert_eq!(
            evaluate_settings_gate(
                &strict,
                &ctx(trusted_with_otp, BOTH, pin_only),
                SettingsOperation::Mutate
            ),
            SettingsGateState::Allowed
        );
        assert_eq!(
            evaluate_settings_gate(
                &strict,
                &ctx(trusted_no_otp, BOTH, pin_only),
                SettingsOperation::Mutate
            ),
            SettingsGateState::AuthenticationRequired {
                pin: false,
                totp: true,
                remote_session: true,
            }
        );

        // Paused session: trusted peer, AllowAll, or empty credentials bypass pause-weaken gate;
        // untrusted partial lease demands only the remaining configured factor.
        let trusted_only = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::TrustedOnly,
            local: LocalSettingsAuth::Off,
            ..Default::default()
        };
        let paused_trusted = SettingsSessionMode::Paused {
            trusted_eligible: true,
        };
        let paused_untrusted = SettingsSessionMode::Paused {
            trusted_eligible: false,
        };
        assert_eq!(
            evaluate_settings_gate(
                &trusted_only,
                &ctx(paused_trusted, BOTH, RequiredFactors::NONE),
                SettingsOperation::Weaken
            ),
            SettingsGateState::Allowed
        );
        assert_eq!(
            evaluate_settings_gate(
                &SettingsProtectionPolicy::default(),
                &ctx(paused_untrusted, BOTH, RequiredFactors::NONE),
                SettingsOperation::Weaken
            ),
            SettingsGateState::Allowed
        );
        let none = RequiredFactors::NONE;
        assert_eq!(
            evaluate_settings_gate(
                &trusted_only,
                &ctx(paused_untrusted, none, none),
                SettingsOperation::Weaken
            ),
            SettingsGateState::Allowed
        );
        assert_eq!(
            evaluate_settings_gate(
                &trusted_only,
                &ctx(paused_untrusted, BOTH, pin_only),
                SettingsOperation::Weaken
            ),
            SettingsGateState::AuthenticationRequired {
                pin: false,
                totp: true,
                remote_session: false,
            }
        );

        // Paused and Local both return RecoveryRequired when local policy lacks configured factors.
        let local_pin = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::TrustedOnly,
            local: LocalSettingsAuth::PinOnly,
            ..Default::default()
        };
        for session in [paused_untrusted, SettingsSessionMode::Local] {
            assert_eq!(
                evaluate_settings_gate(
                    &local_pin,
                    &ctx(session, totp_only, RequiredFactors::NONE),
                    SettingsOperation::Mutate
                ),
                SettingsGateState::RecoveryRequired
            );
        }

        // Local partial lease demands only missing factor; full lease allows.
        assert_eq!(
            evaluate_settings_gate(
                &dual_local,
                &ctx(SettingsSessionMode::Local, BOTH, pin_only),
                SettingsOperation::Mutate
            ),
            SettingsGateState::AuthenticationRequired {
                pin: false,
                totp: true,
                remote_session: false,
            }
        );
        assert_eq!(
            evaluate_settings_gate(
                &dual_local,
                &ctx(SettingsSessionMode::Local, BOTH, BOTH),
                SettingsOperation::Weaken
            ),
            SettingsGateState::Allowed
        );
    }

    #[test]
    fn session_resume_trust_and_local_auth_transitions() {
        assert!(is_trusted_for_settings(
            PeerInboundPolicy::Trusted,
            Some(AuthMode::SessionResume),
            false
        ));
        assert!(!is_trusted_for_settings(
            PeerInboundPolicy::Trusted,
            Some(AuthMode::SessionResume),
            true
        ));

        // Cross-factor swap (PinOnly <-> TotpOnly) both weakens and strengthens.
        assert!(LocalSettingsAuth::PinOnly.is_weakening(LocalSettingsAuth::TotpOnly));
        assert!(LocalSettingsAuth::PinOnly.is_strengthening(LocalSettingsAuth::TotpOnly));
        assert!(!LocalSettingsAuth::PinOnly.is_weakening(LocalSettingsAuth::PinAndTotp));
        assert!(LocalSettingsAuth::PinOnly.is_strengthening(LocalSettingsAuth::PinAndTotp));
        assert!(LocalSettingsAuth::PinAndTotp.is_weakening(LocalSettingsAuth::PinOnly));
        assert!(!LocalSettingsAuth::PinAndTotp.is_strengthening(LocalSettingsAuth::PinOnly));

        assert_eq!(LocalSettingsAuth::Off.to_unattended(), None);
        for mode in [
            UnattendedAuthMode::PinOnly,
            UnattendedAuthMode::TotpOnly,
            UnattendedAuthMode::PinAndTotp,
        ] {
            let local = LocalSettingsAuth::from_unattended(mode);
            assert!(local.is_enabled());
            assert_eq!(local.to_unattended(), Some(mode));
        }

        assert!(SettingsProtectionPolicy::default().is_unrestricted());
        assert!(!SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::TrustedOnly,
            ..Default::default()
        }
        .is_unrestricted());
        assert!(!SettingsProtectionPolicy {
            local: LocalSettingsAuth::PinOnly,
            ..Default::default()
        }
        .is_unrestricted());
    }
}
