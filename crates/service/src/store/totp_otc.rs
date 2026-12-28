//! Offline unattended credentials. All changes to the replay counter and the
//! one-time code list are committed under the same cross-process file lock.
use super::{HostStore, RecordLock, ServiceError, SettingsScope};
use crate::host_worker::constant_time_eq;
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fmt::Write,
    time::{SystemTime, UNIX_EPOCH},
};
use tailnet_desk_protocol::{
    AuthMode, LocalSettingsAuth, OneTimeCodeIssued, OneTimeCodeSummary, RemoteSettingsAccess,
    SettingsProtectionPolicy, TotpStatus, UnattendedAuthMode, SETTINGS_PROTECTION_SCHEMA_VERSION,
};
use zeroize::{Zeroize, Zeroizing};

pub(super) const FILE: &str = "totp-otc.bin";
const LOCK: &str = "totp-otc.lock";
const MAX_CIPHER_BYTES: usize = 16 * 1024;
const STEP_SECS: u64 = 30;
/// Active codes one account may hold.
const MAX_CODES: usize = 5;
/// Across all accounts. A code of another account is not listed, so it must not
/// use up the limit of the current one.
const MAX_STORED_CODES: usize = 15;
const CODE_TTLS: [u64; 3] = [30 * 60, 2 * 3600, 24 * 3600];
const CODE_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const MAX_SECRET_BYTES: usize = 1024;

fn invalid() -> ServiceError {
    ServiceError::AccessDenied("Invalid unattended credential".into())
}

fn random_bytes<const N: usize>() -> Result<Zeroizing<[u8; N]>, ServiceError> {
    let mut bytes = Zeroizing::new([0; N]);
    OsRng.try_fill_bytes(&mut *bytes).map_err(|_| invalid())?;
    Ok(bytes)
}

fn now_unix() -> Result<u64, ServiceError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| invalid())
}

// RFC 3174, confined to the HMAC used by interoperable authenticator apps.
fn sha1(input: &[u8]) -> Zeroizing<[u8; 20]> {
    let len = (input.len() + 9).next_multiple_of(64);
    let mut padded = Zeroizing::new(vec![0u8; len]);
    padded[..input.len()].copy_from_slice(input);
    padded[input.len()] = 0x80;
    padded[len - 8..].copy_from_slice(&((input.len() as u64) * 8).to_be_bytes());
    let mut state = Zeroizing::new([
        0x6745_2301u32,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ]);
    for block in padded.as_chunks::<64>().0 {
        let mut words = Zeroizing::new([0u32; 80]);
        for (word, chunk) in words.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            words[i] = (words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = *state;
        for (i, word) in words.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a82_7999),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            (a, b, c, d, e) = (next, a, b.rotate_left(30), c, d);
        }
        for (h, add) in state.iter_mut().zip([a, b, c, d, e]) {
            *h = h.wrapping_add(add);
        }
    }
    let mut out = Zeroizing::new([0u8; 20]);
    for (chunk, h) in out.as_chunks_mut::<4>().0.iter_mut().zip(state.iter()) {
        *chunk = h.to_be_bytes();
    }
    out
}

// RFC 2104. Normalize long imported keys before applying the two pads.
fn hmac_sha1(key: &[u8], message: &[u8]) -> Zeroizing<[u8; 20]> {
    let mut block = Zeroizing::new([0u8; 64]);
    if key.len() > 64 {
        block[..20].copy_from_slice(&*sha1(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Zeroizing::new(Vec::with_capacity(64 + message.len()));
    inner.extend(block.iter().map(|b| b ^ 0x36));
    inner.extend_from_slice(message);
    let mut outer = Zeroizing::new([0x5cu8; 84]);
    for (byte, k) in outer.iter_mut().zip(block.iter()) {
        *byte ^= k;
    }
    outer[64..].copy_from_slice(&*sha1(&inner));
    sha1(&*outer)
}

fn truncated_hotp(key: &[u8], step: u64) -> u32 {
    let mac = hmac_sha1(key, &step.to_be_bytes());
    let offset = (mac[19] & 0xf) as usize;
    u32::from_be_bytes(mac[offset..offset + 4].try_into().unwrap()) & 0x7fff_ffff
}

fn totp_digits(key: &[u8], step: u64) -> Zeroizing<[u8; 6]> {
    let mut value = truncated_hotp(key, step);
    let mut digits = Zeroizing::new([0; 6]);
    for d in digits.iter_mut().rev() {
        *d = b'0' + (value % 10) as u8;
        value /= 10;
    }
    digits
}

// RFC 4648 Base32, unpadded on output. Accept standard padding on import.
fn encode_base32(bytes: &[u8]) -> Zeroizing<String> {
    let mut text = Zeroizing::new(String::with_capacity((bytes.len() * 8).div_ceil(5)));
    let (mut buffer, mut bits) = (0u16, 0);
    for &b in bytes {
        buffer = (buffer << 8) | u16::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            text.push(BASE32[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        text.push(BASE32[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    text
}

#[derive(Serialize, Deserialize)]
struct Secret(Vec<u8>);

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

fn decode_base32(input: &str) -> Result<Secret, ServiceError> {
    if input.len() > MAX_SECRET_BYTES * 4 {
        return Err(invalid());
    }
    let mut secret = Secret(Vec::with_capacity(input.len() * 5 / 8));
    let (mut buffer, mut bits) = (0u16, 0);
    let (mut symbols, mut padding) = (0usize, 0);
    for b in input.bytes().map(|c| c.to_ascii_uppercase()) {
        let digit = match b {
            b' ' | b'-' => continue,
            b'=' => {
                padding += 1;
                continue;
            }
            b'A'..=b'Z' if padding == 0 => b - b'A',
            b'2'..=b'7' if padding == 0 => b - b'2' + 26,
            _ => return Err(invalid()),
        };
        buffer = (buffer << 5) | u16::from(digit);
        symbols += 1;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            secret.0.push((buffer >> bits) as u8);
        }
    }
    if !(16..=MAX_SECRET_BYTES).contains(&secret.0.len())
        || !matches!(symbols % 8, 0 | 2 | 4 | 5 | 7)
        || (padding != 0 && padding != symbols.next_multiple_of(8) - symbols)
        || (buffer & ((1 << bits) - 1)) != 0
    {
        return Err(invalid());
    }
    Ok(secret)
}

#[derive(Serialize, Deserialize)]
struct ConsumedStep {
    secret_gen: u64,
    step: u64,
}

#[derive(Serialize, Deserialize)]
struct ScopedSecret {
    scope: SettingsScope,
    key: Secret,
    /// The account that gets the key back when pre-login access is turned off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    promoted_from: Option<SettingsScope>,
}

// SYSTEM's DPAPI principal spans console logins. Preserve the account
// restriction used by the existing PIN store, including on unauthenticated reads.
fn valid_scope(scope: SettingsScope, system: bool) -> bool {
    match scope {
        SettingsScope::Admin | SettingsScope::Console(_) => system,
        SettingsScope::LocalUser => !system,
        SettingsScope::Unbound => false,
    }
}

pub(crate) fn active_scope(scope: SettingsScope) -> bool {
    !matches!(scope, SettingsScope::Console(_)) || SettingsScope::active_console() == Some(scope)
}

/// Only the owner or an administrator may change a record. The refusal tells the
/// caller whether elevation would help.
fn require_settings_owner(actor: SettingsScope, owner: SettingsScope) -> Result<(), ServiceError> {
    if actor == owner || actor == SettingsScope::Admin {
        return Ok(());
    }
    Err(ServiceError::AccessDenied(
        if owner == SettingsScope::Admin {
            "administrator required for host configuration"
        } else {
            "host configuration belongs to another account"
        }
        .into(),
    ))
}

/// The key belongs to its owner. While the settings protection asks for an OTP, it belongs
/// to the owner of that policy as well: whoever replaces the key can open the settings.
fn require_key_owner(actor: SettingsScope, book: &Credentials) -> Result<(), ServiceError> {
    if let Some(secret) = &book.secret {
        require_settings_owner(actor, secret.scope)?;
    }
    let StoredSettingsProtection { scope, policy } = &book.settings_protection;
    let needs_otp = policy.local.required_factors().totp || policy.remote.requires_totp();
    match scope.filter(|_| needs_otp) {
        Some(owner) => require_settings_owner(actor, owner),
        None => Ok(()),
    }
}

/// The record was read but cannot be used; retrying would not help.
pub(crate) fn is_corrupt_record(err: &ServiceError) -> bool {
    matches!(err, ServiceError::AccessDenied(m)
        if m == "invalid protected record" || m == "oversized storage record")
}

fn enforcement_of(book: &Credentials) -> SettingsEnforcement {
    let usable = book.secret.as_ref().map(|s| active_scope(s.scope));
    SettingsEnforcement {
        policy: book.settings_protection.policy,
        secret_gen: book.secret_gen,
        has_totp: usable == Some(true),
        foreign_totp: usable == Some(false),
    }
}

/// Policy and OTP state to enforce on whichever account is at the console.
#[derive(Debug, Clone, Copy)]
pub struct SettingsEnforcement {
    pub policy: SettingsProtectionPolicy,
    pub secret_gen: u64,
    /// An OTP usable by the current console account is registered.
    pub has_totp: bool,
    /// An OTP is registered, but by another Windows account.
    pub foreign_totp: bool,
}

/// Atomic single-read view of `totp-otc.bin` for host status snapshots,
/// avoiding repeated file locking / DPAPI decryption and torn state.
#[derive(Debug, Clone)]
pub struct SnapshotCredentials {
    pub totp_status: TotpStatus,
    pub active_one_time_code_count: u32,
    pub enforcement: SettingsEnforcement,
}

#[derive(Default, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSettingsProtection {
    #[serde(default)]
    scope: Option<SettingsScope>,
    #[serde(default)]
    policy: SettingsProtectionPolicy,
}

impl StoredSettingsProtection {
    /// Nobody owns a policy that restricts nothing any more.
    fn lower(&mut self, remote: RemoteSettingsAccess, local: LocalSettingsAuth) {
        self.policy.remote = remote;
        self.policy.local = local;
        self.policy.revision = self.policy.revision.saturating_add(1);
        if self.policy.is_unrestricted() {
            self.scope = None;
        }
    }
}

/// A policy as it was before its PIN requirement was dropped.
pub struct LoweredProtection {
    previous: StoredSettingsProtection,
    revision: u64,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    secret: Option<ScopedSecret>,
    secret_gen: u64,
    last_consumed: Option<ConsumedStep>,
    mode: UnattendedAuthMode,
    updated_at_unix: Option<u64>,
    codes: Vec<StoredCode>,
    #[serde(default)]
    settings_protection: StoredSettingsProtection,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCode {
    id: String,
    scope: SettingsScope,
    view_only: bool,
    created_at_unix: u64,
    expires_at_unix: u64,
    salt: [u8; 16],
    hash: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsumedOneTimeCode {
    pub view_only: bool,
}

pub struct UnattendedAccess {
    pub view_only: bool,
    pub otp_verified: bool,
    /// Whose OTP or one-time code it was. `None` for a sign-in with a PIN.
    pub(crate) owner: Option<SettingsScope>,
}

impl StoredCode {
    fn summary(&self) -> OneTimeCodeSummary {
        OneTimeCodeSummary {
            id: self.id.clone(),
            // Identify the code without revealing any of its eight characters.
            hint: format!("ID-{}", self.id[..4].to_ascii_uppercase()),
            view_only: self.view_only,
            created_at_unix: self.created_at_unix,
            expires_at_unix: self.expires_at_unix,
        }
    }
}

impl Credentials {
    fn valid(&self, system: bool) -> bool {
        let valid_secret = match &self.secret {
            Some(secret) => {
                valid_scope(secret.scope, system)
                    && (16..=MAX_SECRET_BYTES).contains(&secret.key.0.len())
                    && self.secret_gen != 0
                    && self
                        .last_consumed
                        .as_ref()
                        .is_none_or(|s| s.secret_gen == self.secret_gen)
            }
            None => self.mode == UnattendedAuthMode::PinOnly && self.last_consumed.is_none(),
        };
        let sp = self.settings_protection;
        let valid_protection = sp.scope.is_none_or(|s| valid_scope(s, system))
            && sp.policy.schema_version == SETTINGS_PROTECTION_SCHEMA_VERSION
            && (self.secret.is_some()
                || (!sp.policy.local.required_factors().totp && !sp.policy.remote.requires_totp()));
        valid_secret
            && valid_protection
            && self.codes.len() <= MAX_STORED_CODES
            && self.codes.iter().enumerate().all(|(i, c)| {
                valid_scope(c.scope, system)
                    && c.id.len() == 32
                    && c.id.bytes().all(|b| b.is_ascii_hexdigit())
                    && !self.codes[..i].iter().any(|prev| prev.id == c.id)
                    && c.expires_at_unix
                        .checked_sub(c.created_at_unix)
                        .is_some_and(|ttl| CODE_TTLS.contains(&ttl))
            })
    }

    fn prune_codes(&mut self, now: u64) -> bool {
        let before = self.codes.len();
        self.codes.retain(|c| now < c.expires_at_unix);
        before != self.codes.len()
    }
}

fn code_hash(salt: &[u8; 16], normalized: &[u8; 8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"TailnetDesk one-time access v1\0")
        .chain_update(salt)
        .chain_update(normalized)
        .finalize()
        .into()
}

fn normalize_code(input: &str) -> Option<Zeroizing<[u8; 8]>> {
    let mut out = Zeroizing::new([0; 8]);
    let mut i = 0;
    for b in input.bytes().filter(|&b| b != b' ' && b != b'-') {
        let upper = b.to_ascii_uppercase();
        if !CODE_ALPHABET.contains(&upper) {
            return None;
        }
        *out.get_mut(i)? = upper;
        i += 1;
    }
    (i == 8).then_some(out)
}

// Compare every step, then enforce the replay high-water mark for this key.
fn matching_step(key: &[u8], code: &str, now: u64, last: Option<&ConsumedStep>) -> Option<u64> {
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let current = now / STEP_SECS;
    let mut matched = None;
    for step in current.saturating_sub(1)..=current + 1 {
        if constant_time_eq(&*totp_digits(key, step), code.as_bytes()) {
            matched = Some(step);
        }
    }
    let step = matched?;
    if let Some(last) = last {
        if step <= last.step
            || (step - last.step <= 2
                && constant_time_eq(&*totp_digits(key, last.step), code.as_bytes()))
        {
            return None;
        }
    }
    Some(step)
}

#[cfg(test)]
pub(crate) fn test_totp_code(secret: &str, now: u64) -> Zeroizing<[u8; 6]> {
    totp_digits(&decode_base32(secret).unwrap().0, now / STEP_SECS)
}

impl HostStore {
    fn locked_credentials(&self) -> Result<(RecordLock, Credentials), ServiceError> {
        let lock = self.lock_record(LOCK)?;
        let book: Credentials = self.load_protected(FILE, MAX_CIPHER_BYTES)?;
        if !book.valid(self.is_system_store()) {
            return Err(invalid());
        }
        Ok((lock, book))
    }

    fn save_credentials(&self, book: &Credentials) -> Result<(), ServiceError> {
        self.save_protected(FILE, book, MAX_CIPHER_BYTES)
    }

    fn replace_secret(&self, secret: Option<Secret>) -> Result<(), ServiceError> {
        let scope = self.write_scope()?;
        let (_lock, mut book) = self.locked_credentials()?;
        require_key_owner(scope, &book)?;
        // Re-importing the same key must not re-enable an already consumed step.
        if let (Some(old), Some(new)) = (&book.secret, &secret) {
            if constant_time_eq(&old.key.0, &new.0) {
                return Ok(());
            }
        }
        book.secret_gen = book.secret_gen.checked_add(1).ok_or_else(invalid)?;
        book.secret = secret.map(|key| ScopedSecret {
            scope,
            key,
            promoted_from: None,
        });
        book.last_consumed = None;
        book.updated_at_unix = Some(now_unix()?);
        if book.secret.is_none() {
            book.mode = UnattendedAuthMode::PinOnly;
            let cur = book.settings_protection.policy;
            let next_local = cur.local.downgrade_without_totp();
            let next_remote = cur.remote.downgrade_without_totp();
            // `require_key_owner` checked that the caller may change this policy.
            if next_local != cur.local || next_remote != cur.remote {
                book.settings_protection.lower(next_remote, next_local);
            }
        }
        self.save_credentials(&book)
    }

    /// What the settings gate and the worker enforce. The policy protects the PC, so it applies
    /// to every account; another account's OTP is reported, not treated as damage.
    pub fn settings_enforcement(&self) -> Result<SettingsEnforcement, ServiceError> {
        let (_lock, book) = self.locked_credentials()?;
        Ok(enforcement_of(&book))
    }

    /// Reads TOTP status, active one-time code count, and settings-protection
    /// enforcement under one lock and one DPAPI decryption.
    pub fn read_snapshot_credentials(
        &self,
        now_unix: u64,
    ) -> Result<SnapshotCredentials, ServiceError> {
        let (_lock, mut book) = self.locked_credentials()?;
        if book.prune_codes(now_unix) {
            match self.save_credentials(&book) {
                Err(err) if err.is_not_now() => return Err(err),
                Ok(()) | Err(_) => {}
            }
        }
        let totp_status = TotpStatus {
            configured: book.secret.is_some(),
            mode: book.mode,
            updated_at_unix: book.updated_at_unix,
        };
        let active_one_time_code_count = book
            .codes
            .iter()
            .filter(|c| c.created_at_unix <= now_unix && active_scope(c.scope))
            .count() as u32;
        Ok(SnapshotCredentials {
            totp_status,
            active_one_time_code_count,
            enforcement: enforcement_of(&book),
        })
    }

    /// Returns `(secret_gen, totp_configured, policy_revision)` under one file lock.
    pub fn credentials_generation(&self) -> Result<(u64, bool, u64), ServiceError> {
        let (_lock, book) = self.locked_credentials()?;
        if book.secret.as_ref().is_some_and(|s| !active_scope(s.scope))
            || book
                .settings_protection
                .scope
                .is_some_and(|s| !active_scope(s))
        {
            return Err(ServiceError::AccessDenied(
                "host configuration belongs to another account".into(),
            ));
        }
        Ok((
            book.secret_gen,
            book.secret.is_some(),
            book.settings_protection.policy.revision,
        ))
    }

    pub fn save_settings_protection(
        &self,
        expected_revision: u64,
        remote: RemoteSettingsAccess,
        local: LocalSettingsAuth,
        has_pin: bool,
    ) -> Result<(SettingsProtectionPolicy, bool), ServiceError> {
        let scope = self.write_scope()?;
        let (_lock, mut book) = self.locked_credentials()?;
        if let Some(existing) = book.settings_protection.scope {
            require_settings_owner(scope, existing)?;
        }
        let cur = book.settings_protection.policy;
        if cur.revision != expected_revision {
            return Err(ServiceError::AccessDenied(
                "settings protection revision conflict".into(),
            ));
        }
        if !self.is_system_store() && local.is_enabled() {
            return Err(ServiceError::AccessDenied(
                "local settings auth requires Windows service".into(),
            ));
        }
        if cur.local.is_strengthening(local) && scope != SettingsScope::Admin {
            return Err(ServiceError::AccessDenied(
                "administrator required for host configuration".into(),
            ));
        }
        if local.required_factors().pin && !has_pin {
            return Err(ServiceError::AccessDenied(
                "unattended PIN required for settings auth".into(),
            ));
        }
        // A newly required OTP must be one that this account can enter. A key that is only
        // lent to the PC for pre-login access goes back to its account later.
        let usable = book
            .secret
            .as_ref()
            .map(|s| active_scope(s.promoted_from.unwrap_or(s.scope)));
        let newly_required = (local.required_factors().totp && !cur.local.required_factors().totp)
            || (remote.requires_totp() && !cur.remote.requires_totp());
        if (local.required_factors().totp || remote.requires_totp())
            && (usable.is_none() || (newly_required && usable == Some(false)))
        {
            return Err(ServiceError::AccessDenied(
                "OTP required before enabling OTP settings protection".into(),
            ));
        }
        if cur.remote == remote && cur.local == local {
            return Ok((cur, false));
        }
        let next = SettingsProtectionPolicy {
            schema_version: SETTINGS_PROTECTION_SCHEMA_VERSION,
            revision: cur.revision.checked_add(1).ok_or_else(invalid)?,
            remote,
            local,
        };
        let next_scope = match (book.settings_protection.scope, scope) {
            _ if next.is_unrestricted() => None,
            (Some(SettingsScope::Admin), _) | (_, SettingsScope::Admin) => {
                Some(SettingsScope::Admin)
            }
            _ => Some(scope),
        };
        book.settings_protection = StoredSettingsProtection {
            scope: next_scope,
            policy: next,
        };
        self.save_credentials(&book)?;
        Ok((next, true))
    }

    /// Whether the settings lose protection together with the PIN.
    pub(crate) fn settings_need_pin(&self) -> Result<bool, ServiceError> {
        let local = self.settings_enforcement()?.policy.local;
        Ok(local.downgrade_without_pin() != local)
    }

    /// Crash-safe policy downgrade called BEFORE deleting `pin.bin` (Invariant I6).
    pub fn downgrade_settings_protection_without_pin(
        &self,
    ) -> Result<Option<LoweredProtection>, ServiceError> {
        let scope = self.write_scope()?;
        let (_lock, mut book) = self.locked_credentials()?;
        let cur = book.settings_protection.policy;
        let next_local = cur.local.downgrade_without_pin();
        if next_local == cur.local {
            return Ok(None);
        }
        if let Some(existing) = book.settings_protection.scope {
            require_settings_owner(scope, existing)?;
        }
        let previous = book.settings_protection;
        book.settings_protection.lower(cur.remote, next_local);
        self.save_credentials(&book)?;
        Ok(Some(LoweredProtection {
            previous,
            revision: book.settings_protection.policy.revision,
        }))
    }

    /// Undo `downgrade_settings_protection_without_pin` when the PIN stays after
    /// all. A policy that was changed in the meantime is left alone.
    pub(crate) fn restore_settings_protection(
        &self,
        lowered: LoweredProtection,
    ) -> Result<(), ServiceError> {
        let (_lock, mut book) = self.locked_credentials()?;
        if book.settings_protection.policy.revision != lowered.revision {
            return Ok(());
        }
        book.settings_protection = lowered.previous;
        // Never reuse a revision: a lease could match it again.
        book.settings_protection.policy.revision = lowered.revision.saturating_add(1);
        self.save_credentials(&book)
    }

    /// Pre-login access opens the sign-in screen, where no account is active. The
    /// key of the account that turns it on becomes machine-wide with the PIN.
    /// Returns whether anything changed.
    pub(crate) fn promote_totp_owner(
        &self,
        active: Option<SettingsScope>,
    ) -> Result<bool, ServiceError> {
        let (_lock, mut book) = self.locked_credentials()?;
        let mode = book.mode;
        match &mut book.secret {
            Some(secret) if matches!(secret.scope, SettingsScope::Console(_)) => {
                if active != Some(secret.scope) {
                    // With a PIN the key is only a second factor and works as it
                    // is. Alone it would open the PC for an account that did not
                    // ask for it.
                    return if mode == UnattendedAuthMode::TotpOnly {
                        Err(ServiceError::AccessDenied(
                            "host configuration belongs to another account".into(),
                        ))
                    } else {
                        Ok(false)
                    };
                }
                secret.promoted_from = Some(secret.scope);
                secret.scope = SettingsScope::Admin;
            }
            _ => return Ok(false),
        }
        self.save_credentials(&book)?;
        Ok(true)
    }

    /// Give a promoted key back to its account. Returns that account.
    pub(crate) fn demote_totp_owner(&self) -> Result<Option<SettingsScope>, ServiceError> {
        let (_lock, mut book) = self.locked_credentials()?;
        let Some(owner) = book.secret.as_mut().and_then(|secret| {
            let owner = secret.promoted_from.take()?;
            secret.scope = owner;
            Some(owner)
        }) else {
            return Ok(None);
        };
        self.save_credentials(&book)?;
        Ok(Some(owner))
    }

    /// Independent administrator recovery (Invariant I8). Works even when the
    /// encrypted credentials file is corrupted or unreadable by DPAPI.
    pub fn recover_settings_protection(
        &self,
        clear_credentials: bool,
    ) -> Result<SettingsProtectionPolicy, ServiceError> {
        let scope = self.write_scope()?;
        if self.is_system_store() && scope != SettingsScope::Admin {
            return Err(ServiceError::AccessDenied(
                "administrator required for host configuration".into(),
            ));
        }
        let _lock = self.lock_record(LOCK)?;
        // A readable book keeps its revision and `secret_gen` counting up, so
        // leases issued before the recovery can never match again. A transient
        // read failure must not replace credentials the caller asked to keep.
        let mut book = match self.load_protected::<Credentials>(FILE, MAX_CIPHER_BYTES) {
            Ok(b) if b.valid(self.is_system_store()) => b,
            Ok(_) => Credentials::default(),
            Err(e) if clear_credentials || is_corrupt_record(&e) => Credentials::default(),
            Err(e) => return Err(e),
        };
        let next_rev = book.settings_protection.policy.revision.saturating_add(1);
        let reset = SettingsProtectionPolicy {
            schema_version: SETTINGS_PROTECTION_SCHEMA_VERSION,
            revision: next_rev,
            remote: RemoteSettingsAccess::AllowAll,
            local: LocalSettingsAuth::Off,
        };
        // Nothing is restricted any more, so nobody owns the policy.
        book.settings_protection = StoredSettingsProtection {
            scope: None,
            policy: reset,
        };
        if clear_credentials {
            book.secret = None;
            book.last_consumed = None;
            book.mode = UnattendedAuthMode::PinOnly;
            book.codes.clear();
            book.updated_at_unix = None;
            book.secret_gen = book.secret_gen.saturating_add(1);
        }
        self.save_credentials(&book)?;
        Ok(reset)
    }

    /// Generate a candidate without modifying the active credential.
    pub fn generate_setup_secret() -> Result<Zeroizing<String>, ServiceError> {
        Ok(encode_base32(&*random_bytes::<20>()?))
    }

    pub fn verify_totp_candidate(base32_secret: &str, code: &str, now_unix: u64) -> bool {
        decode_base32(base32_secret)
            .is_ok_and(|key| matching_step(&key.0, code, now_unix, None).is_some())
    }

    /// Commit the key, policy and spent enrollment step in one protected replacement.
    pub fn confirm_totp_enrollment(
        &self,
        base32_secret: &str,
        code: &str,
        mode: UnattendedAuthMode,
        now_unix: u64,
    ) -> Result<(), ServiceError> {
        let (_lock, mut book) = self.locked_credentials()?;
        let scope = self.write_scope()?;
        require_key_owner(scope, &book)?;
        let bad_code = || ServiceError::AccessDenied("Invalid authenticator code".into());
        let key = decode_base32(base32_secret).map_err(|_| bad_code())?;
        // Re-enrolling the same key must not reset the replay counter.
        let last = book.last_consumed.as_ref().filter(|_| {
            book.secret
                .as_ref()
                .is_some_and(|old| constant_time_eq(&old.key.0, &key.0))
        });
        let step = matching_step(&key.0, code, now_unix, last).ok_or_else(bad_code)?;
        book.secret_gen = book.secret_gen.checked_add(1).ok_or_else(invalid)?;
        book.secret = Some(ScopedSecret {
            scope,
            key,
            promoted_from: None,
        });
        book.last_consumed = Some(ConsumedStep {
            secret_gen: book.secret_gen,
            step,
        });
        book.mode = mode;
        book.updated_at_unix = Some(now_unix);
        self.save_credentials(&book)
    }

    /// Install a fresh 160-bit secret and return its Base32 form for enrollment.
    pub fn generate_secret(&self) -> Result<Zeroizing<String>, ServiceError> {
        let bytes = random_bytes::<20>()?;
        self.replace_secret(Some(Secret(bytes.to_vec())))?;
        Ok(encode_base32(&*bytes))
    }

    pub fn import_secret(&self, base32_str: &str) -> Result<(), ServiceError> {
        self.replace_secret(Some(decode_base32(base32_str)?))
    }

    pub fn clear_secret(&self) -> Result<(), ServiceError> {
        self.replace_secret(None)
    }

    /// Build a registration URI from the setup secret, never from a stored
    /// credential. A host label cannot inject parameters or an issuer.
    pub fn otpauth_uri(host: &str, base32_str: &str) -> Result<Zeroizing<String>, ServiceError> {
        if host.trim().is_empty() || host.chars().any(char::is_control) {
            return Err(invalid());
        }
        let secret = encode_base32(&decode_base32(base32_str)?.0);
        let mut uri = Zeroizing::new(String::from("otpauth://totp/TailnetDesk:"));
        for b in host.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                uri.push(b as char);
            } else {
                write!(*uri, "%{b:02X}").unwrap();
            }
        }
        uri.reserve(8 + secret.len() + 19);
        uri.push_str("?secret=");
        uri.push_str(&secret);
        uri.push_str("&issuer=TailnetDesk");
        Ok(uri)
    }

    /// Render only the exact supplied bytes. Over-capacity labels must be
    /// shortened by the caller; never truncate a provisioning secret.
    pub fn qr_svg(uri: &str) -> Result<Zeroizing<String>, ServiceError> {
        qr::render(uri.as_bytes())
    }

    /// The sign-in policy of this PC, whichever account registered the key.
    pub fn totp_status(&self) -> Result<TotpStatus, ServiceError> {
        self.unattended_policy().map(|(status, _)| status)
    }

    /// The policy, and whether the key belongs to the account at the console (or
    /// to the machine), so that it may open the desktop without a PIN.
    pub(crate) fn unattended_policy(&self) -> Result<(TotpStatus, bool), ServiceError> {
        let (_lock, book) = self.locked_credentials()?;
        Ok((
            TotpStatus {
                configured: book.secret.is_some(),
                mode: book.mode,
                updated_at_unix: book.updated_at_unix,
            },
            book.secret.as_ref().is_some_and(|s| active_scope(s.scope)),
        ))
    }

    /// Whether `mode` is the one in force and saving it would change nothing. Never true for
    /// somebody who may not save it, nor when anything about it is damaged or a reset of the
    /// remembered devices still has to be finished. `NotNow` if that cannot be told now: then
    /// nothing may be saved either.
    pub fn keeps_unattended_auth_mode(
        &self,
        mode: UnattendedAuthMode,
    ) -> Result<bool, ServiceError> {
        let Ok(scope) = self.write_scope() else {
            return Ok(false);
        };
        let book = match self.locked_credentials() {
            Ok((_lock, book)) => book,
            Err(err) if err.is_not_now() => return Err(err),
            Err(_) => return Ok(false),
        };
        let secret = book.secret.as_ref();
        Ok(book.mode == mode
            && secret.is_none_or(|s| require_settings_owner(scope, s.scope).is_ok())
            && self.devices_are_settled()?)
    }

    pub fn set_unattended_auth_mode(&self, mode: UnattendedAuthMode) -> Result<(), ServiceError> {
        let scope = self.write_scope()?;
        let (_lock, mut book) = self.locked_credentials()?;
        if let Some(secret) = &book.secret {
            require_settings_owner(scope, secret.scope)?;
        } else if mode != UnattendedAuthMode::PinOnly {
            return Err(invalid());
        }
        book.mode = mode;
        book.updated_at_unix = Some(now_unix()?);
        self.save_credentials(&book)
    }

    /// Check all valid time steps and persist a per-secret high-water mark.
    /// The caller must check the PIN first when both factors are required.
    pub fn verify_totp(&self, code: &str, now_unix: u64) -> bool {
        self.try_verify_totp(code, now_unix).unwrap_or(false)
    }

    pub fn try_verify_totp(&self, code: &str, now_unix: u64) -> Result<bool, ServiceError> {
        let (_lock, mut book) = self.locked_credentials()?;
        if book.secret.as_ref().is_some_and(|s| !active_scope(s.scope)) {
            return Ok(false);
        }
        self.consume_totp(&mut book, code, now_unix)
    }

    fn consume_totp(
        &self,
        book: &mut Credentials,
        code: &str,
        now_unix: u64,
    ) -> Result<bool, ServiceError> {
        let Some(secret) = &book.secret else {
            return Ok(false);
        };
        let Some(step) = matching_step(&secret.key.0, code, now_unix, book.last_consumed.as_ref())
        else {
            return Ok(false);
        };
        book.last_consumed = Some(ConsumedStep {
            secret_gen: book.secret_gen,
            step,
        });
        self.save_credentials(book)?;
        Ok(true)
    }

    /// Both hosts use the same negotiation and policy checks. A storage failure
    /// is distinct from a bad proof and must not change the peer's failure count.
    #[allow(clippy::too_many_arguments)]
    pub fn verify_unattended_credentials(
        &self,
        mode: AuthMode,
        otp_negotiated: bool,
        token: Option<&str>,
        otp: Option<&str>,
        now: u64,
        // Set at a screen where viewing alone is refused. A view-only code is then
        // recognized but not used up.
        needs_control: bool,
        verify_pin: impl FnOnce(&str) -> bool,
    ) -> Result<Option<UnattendedAccess>, ServiceError> {
        if !otp_negotiated && (otp.is_some() || mode != AuthMode::UnattendedPin) {
            return Ok(None);
        }
        let token = token.filter(|s| s.len() <= 64);
        // Never hold the file lock across a slow PIN check or spend a step on a bad PIN.
        if mode == AuthMode::UnattendedPin && !token.is_some_and(verify_pin) {
            return Ok(None);
        }
        let (_lock, mut book) = self.locked_credentials()?;
        // Another account's key is still a second factor next to the PIN. It does
        // not prove who is at the console, so it opens and unlocks nothing alone.
        let owner_active = book.secret.as_ref().is_some_and(|s| active_scope(s.scope));
        let raw = match (mode, book.mode) {
            (AuthMode::UnattendedPin, UnattendedAuthMode::PinOnly) => {
                return Ok(Some(UnattendedAccess {
                    view_only: false,
                    otp_verified: false,
                    owner: None,
                }));
            }
            (AuthMode::UnattendedPin, UnattendedAuthMode::PinAndTotp) => otp,
            (AuthMode::TotpOnly, UnattendedAuthMode::TotpOnly) if owner_active => otp.or(token),
            (AuthMode::OneTimeCode, _) => {
                let Some(code) = token else { return Ok(None) };
                return Ok(self.consume_code(&mut book, code, now, needs_control)?.map(
                    |(consumed, owner)| UnattendedAccess {
                        view_only: consumed.view_only,
                        otp_verified: false,
                        owner: Some(owner),
                    },
                ));
            }
            _ => return Ok(None),
        };
        let Some(raw) = raw else { return Ok(None) };
        let mut digits = Zeroizing::new(String::with_capacity(6));
        for b in raw.bytes().filter(|b| !matches!(b, b' ' | b'-')) {
            if !b.is_ascii_digit() || digits.len() == 6 {
                return Ok(None);
            }
            digits.push(char::from(b));
        }
        let owner = book
            .secret
            .as_ref()
            .filter(|_| mode == AuthMode::TotpOnly)
            .map(|s| s.scope);
        Ok(self
            .consume_totp(&mut book, &digits, now)?
            .then_some(UnattendedAccess {
                view_only: false,
                otp_verified: owner_active,
                owner,
            }))
    }

    pub fn issue_one_time_code(
        &self,
        ttl_secs: u64,
        view_only: bool,
        now_unix: u64,
    ) -> Result<OneTimeCodeIssued, ServiceError> {
        if !CODE_TTLS.contains(&ttl_secs) {
            return Err(invalid());
        }
        let expires_at_unix = now_unix.checked_add(ttl_secs).ok_or_else(invalid)?;
        let scope = self.write_scope()?;
        let (_lock, mut book) = self.locked_credentials()?;
        book.prune_codes(now_unix);
        let own = |book: &Credentials| book.codes.iter().filter(|c| c.scope == scope).count();
        if own(&book) >= MAX_CODES || book.codes.len() >= MAX_STORED_CODES {
            // The clock was set back: these codes are not listed and do not work.
            book.codes.retain(|c| c.created_at_unix <= now_unix);
        }
        if own(&book) >= MAX_CODES {
            return Err(ServiceError::AccessDenied(
                "Too many active one-time codes".into(),
            ));
        }
        if book.codes.len() >= MAX_STORED_CODES {
            return Err(ServiceError::AccessDenied(
                "Too many active one-time codes from other accounts".into(),
            ));
        }
        let mut chars = random_bytes::<8>()?;
        for c in chars.iter_mut() {
            *c = CODE_ALPHABET[usize::from(*c & 31)];
        }
        let id = format!("{:032x}", u128::from_be_bytes(*random_bytes()?));
        if book
            .codes
            .iter()
            .any(|c| c.id == id || constant_time_eq(&c.hash, &code_hash(&c.salt, &chars)))
        {
            return Err(invalid());
        }
        let salt = *random_bytes()?;
        let stored = StoredCode {
            id,
            scope,
            view_only,
            created_at_unix: now_unix,
            expires_at_unix,
            salt,
            hash: code_hash(&salt, &chars),
        };
        let summary = stored.summary();
        book.codes.push(stored);
        self.save_credentials(&book)?;

        let mut code = Zeroizing::new(String::with_capacity(9));
        for (i, &c) in chars.iter().enumerate() {
            if i == 4 {
                code.push('-');
            }
            code.push(c as char);
        }
        Ok(OneTimeCodeIssued {
            summary,
            code: std::mem::take(&mut *code),
        })
    }

    pub fn list_active_codes(
        &self,
        now_unix: u64,
    ) -> Result<Vec<OneTimeCodeSummary>, ServiceError> {
        let (_lock, mut book) = self.locked_credentials()?;
        if book.prune_codes(now_unix) {
            self.save_credentials(&book)?;
        }
        Ok(book
            .codes
            .iter()
            .rev()
            .filter(|c| c.created_at_unix <= now_unix && active_scope(c.scope))
            .map(StoredCode::summary)
            .collect())
    }

    pub fn revoke_one_time_code(&self, id: &str) -> Result<bool, ServiceError> {
        let scope = self.write_scope()?;
        let (_lock, mut book) = self.locked_credentials()?;
        let Some(index) = book.codes.iter().position(|c| c.id == id) else {
            return Ok(false);
        };
        let owner = book.codes[index].scope;
        // Admin-issued codes are shared. Recheck the console after acquiring the lock.
        if owner == SettingsScope::Admin && matches!(scope, SettingsScope::Console(_)) {
            if !active_scope(scope) {
                return Err(ServiceError::AccessDenied("Console account changed".into()));
            }
        } else {
            require_settings_owner(scope, owner)?;
        }
        book.codes.remove(index);
        self.save_credentials(&book)?;
        Ok(true)
    }

    /// Authentication fails closed on an unavailable, corrupt or unwritable store.
    pub fn consume_one_time_code(&self, input: &str, now_unix: u64) -> Option<ConsumedOneTimeCode> {
        let (_lock, mut book) = self.locked_credentials().ok()?;
        self.consume_code(&mut book, input, now_unix, false)
            .ok()
            .flatten()
            .map(|(consumed, _)| consumed)
    }

    fn consume_code(
        &self,
        book: &mut Credentials,
        input: &str,
        now_unix: u64,
        needs_control: bool,
    ) -> Result<Option<(ConsumedOneTimeCode, SettingsScope)>, ServiceError> {
        let Some(normalized) = normalize_code(input) else {
            return Ok(None);
        };
        let pruned = book.prune_codes(now_unix);
        let mut matched = None;
        for (i, c) in book.codes.iter().enumerate() {
            if constant_time_eq(&c.hash, &code_hash(&c.salt, &normalized))
                && now_unix >= c.created_at_unix
                && active_scope(c.scope)
            {
                matched = Some(i);
            }
        }
        let kept = needs_control && matched.is_some_and(|i| book.codes[i].view_only);
        let consumed = matched.map(|i| {
            let code = &book.codes[i];
            let view_only = code.view_only;
            (ConsumedOneTimeCode { view_only }, code.scope)
        });
        if let Some(i) = matched.filter(|_| !kept) {
            book.codes.remove(i);
        }
        if pruned || (consumed.is_some() && !kept) {
            self.save_credentials(book)?;
        }
        Ok(consumed)
    }
}

// QR Model 2, versions 4-L and 5-L. Both use a single Reed-Solomon block,
// one alignment pattern and a byte-mode segment with an 8-bit length.
mod qr {
    use super::{ServiceError, Write, Zeroizing};

    const EMPTY: u8 = 2;

    fn multiply(mut a: u8, mut b: u8) -> u8 {
        let mut result = 0;
        for _ in 0..8 {
            if b & 1 != 0 {
                result ^= a;
            }
            b >>= 1;
            a = (a << 1) ^ if a & 0x80 != 0 { 0x1d } else { 0 };
        }
        result
    }

    fn codewords(data: &[u8], capacity: usize, ecc: usize) -> Zeroizing<Vec<u8>> {
        let mut words = Zeroizing::new(Vec::with_capacity(capacity + ecc));
        words.push(0x40 | (data.len() as u8 >> 4));
        let mut carry = (data.len() as u8) << 4;
        for &b in data {
            words.push(carry | (b >> 4));
            carry = b << 4;
        }
        words.push(carry); // Four zero terminator bits.
        words.extend(
            [0xec, 0x11]
                .into_iter()
                .cycle()
                .take(capacity - data.len() - 2),
        );

        // G(x) = product of (x + alpha^i) over GF(256), primitive polynomial 0x11d.
        let mut generator = vec![0; ecc + 1];
        generator[0] = 1;
        let mut root = 1;
        for i in 1..=ecc {
            for j in (1..=i).rev() {
                generator[j] ^= multiply(generator[j - 1], root);
            }
            root = multiply(root, 2);
        }
        let mut remainder = Zeroizing::new(vec![0u8; ecc]);
        for &word in words.iter() {
            let factor = word ^ remainder[0];
            remainder.rotate_left(1);
            remainder[ecc - 1] = 0;
            for (r, &g) in remainder.iter_mut().zip(&generator[1..]) {
                *r ^= multiply(factor, g);
            }
        }
        words.extend_from_slice(&remainder);
        words
    }

    fn frame(side: usize, mask: u8) -> Zeroizing<Vec<u8>> {
        let mut cells = Zeroizing::new(vec![EMPTY; side * side]);
        let mut put = |x: usize, y: usize, dark: bool| cells[y * side + x] = u8::from(dark);
        for (cx, cy) in [(3, 3), (side - 4, 3), (3, side - 4)] {
            for y in cy.saturating_sub(4)..=(cy + 4).min(side - 1) {
                for x in cx.saturating_sub(4)..=(cx + 4).min(side - 1) {
                    let radius = x.abs_diff(cx).max(y.abs_diff(cy));
                    put(x, y, radius <= 1 || radius == 3);
                }
            }
        }
        for i in 8..side - 8 {
            put(6, i, i % 2 == 0);
            put(i, 6, i % 2 == 0);
        }
        let center = side - 7;
        for y in center - 2..=center + 2 {
            for x in center - 2..=center + 2 {
                put(x, y, x.abs_diff(center).max(y.abs_diff(center)) != 1);
            }
        }
        // Format bits for level L (01), BCH(15,5), duplicated near the finders.
        let data = 0b01000 | u16::from(mask);
        let mut rem = data << 10;
        for bit in (10..15).rev() {
            if rem & (1 << bit) != 0 {
                rem ^= 0x537 << (bit - 10);
            }
        }
        let format = ((data << 10) | rem) ^ 0x5412;
        for i in 0..15 {
            let dark = format & (1 << i) != 0;
            match i {
                0..=5 => put(8, i, dark),
                6..=7 => put(8, i + 1, dark),
                8 => put(7, 8, dark),
                _ => put(14 - i, 8, dark),
            }
            if i < 8 {
                put(side - 1 - i, 8, dark);
            } else {
                put(8, side - 15 + i, dark);
            }
        }
        put(8, side - 8, true);
        cells
    }

    fn invert(mask: u8, x: usize, y: usize) -> bool {
        let product = x * y;
        match mask {
            0 => (x + y).is_multiple_of(2),
            1 => y.is_multiple_of(2),
            2 => x.is_multiple_of(3),
            3 => (x + y).is_multiple_of(3),
            4 => (x / 3 + y / 2).is_multiple_of(2),
            5 => product % 2 + product % 3 == 0,
            6 => (product % 2 + product % 3).is_multiple_of(2),
            _ => ((x + y) % 2 + product % 3).is_multiple_of(2),
        }
    }

    fn matrix(side: usize, mask: u8, words: &[u8]) -> Zeroizing<Vec<u8>> {
        let mut cells = frame(side, mask);
        let (mut bit, mut right, mut up) = (0, side - 1, true);
        while right > 0 {
            if right == 6 {
                right -= 1;
            }
            for i in 0..side {
                let y = if up { side - 1 - i } else { i };
                for x in [right, right - 1] {
                    let cell = &mut cells[y * side + x];
                    if *cell != EMPTY {
                        continue;
                    }
                    let byte = words.get(bit / 8).copied().unwrap_or(0);
                    *cell = ((byte >> (7 - bit % 8)) & 1) ^ u8::from(invert(mask, x, y));
                    bit += 1;
                }
            }
            up = !up;
            right = right.saturating_sub(2);
        }
        debug_assert_eq!(bit, words.len() * 8 + 7);
        cells
    }

    // Penalize long runs, 2x2 blocks, finder-like runs and dark/light imbalance.
    fn penalty(cells: &[u8], side: usize) -> usize {
        let mut score = 0;
        for i in 0..side {
            for (offset, stride) in [(i * side, 1), (i, side)] {
                let (mut last, mut run, mut pattern) = (EMPTY, 0, 0u16);
                for j in 0..side {
                    let value = cells[offset + stride * j];
                    run = if value == last { run + 1 } else { 1 };
                    last = value;
                    if run == 5 {
                        score += 3;
                    }
                    if run > 5 {
                        score += 1;
                    }
                    pattern = ((pattern << 1) | u16::from(value)) & 0x7ff;
                    if j >= 10 && matches!(pattern, 0b10111010000 | 0b00001011101) {
                        score += 40;
                    }
                }
            }
        }
        for y in 1..side {
            for x in 1..side {
                let i = y * side + x;
                if [i - 1, i - side, i - side - 1]
                    .iter()
                    .all(|&p| cells[p] == cells[i])
                {
                    score += 3;
                }
            }
        }
        let dark = cells.iter().filter(|&&b| b == 1).count();
        score + (dark * 20).abs_diff(cells.len() * 10) / cells.len() * 10
    }

    pub(super) fn render(data: &[u8]) -> Result<Zeroizing<String>, ServiceError> {
        let (side, capacity, ecc) = match data.len() {
            1..=78 => (33, 80, 20),
            79..=106 => (37, 108, 26),
            _ => return Err(ServiceError::Win32("Unsupported QR payload length".into())),
        };
        let words = codewords(data, capacity, ecc);
        let cells = (0..8)
            .map(|mask| matrix(side, mask, &words))
            .min_by_key(|m| penalty(m, side))
            .unwrap();
        let size = side + 8; // Four white modules on every edge.
        let pixels = size * 8;
        let mut svg = Zeroizing::new(String::with_capacity(16 * side * side));
        write!(*svg, r#"<svg xmlns="http://www.w3.org/2000/svg" width="{pixels}" height="{pixels}" viewBox="0 0 {size} {size}" shape-rendering="crispEdges"><rect width="100%" height="100%" fill="white"/><path fill="black" d=""#).unwrap();
        for (y, row) in cells.chunks_exact(side).enumerate() {
            let mut x = 0;
            while x < side {
                if row[x] == 0 {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < side && row[x] == 1 {
                    x += 1;
                }
                let width = x - start;
                write!(*svg, "M{} {}h{width}v1h-{width}z", start + 4, y + 4).unwrap();
            }
        }
        svg.push_str("\"/></svg>");
        Ok(svg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::windows::fs::OpenOptionsExt, sync::Barrier, thread};

    const KEY: &[u8] = b"12345678901234567890";
    const BASE32_KEY: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    fn store() -> HostStore {
        let dir = std::env::temp_dir().join(format!("tnd-otp-{:032x}", rand::random::<u128>()));
        HostStore::for_dir(dir, false)
    }

    fn reopen(store: &HostStore) -> HostStore {
        HostStore::for_dir(store.dir().to_owned(), false)
    }

    #[test]
    fn sha1_hmac_and_all_rfc6238_appendix_b_sha1_vectors() {
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(
            hex(&*sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(&*sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        // RFC 2202, case 6, exercises normalization of an imported key over 64 bytes.
        assert_eq!(
            hex(&*hmac_sha1(
                &[0xaa; 80],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "aa4ae5e15272d00e95705637ce8a3b55ed402112"
        );
        for (now, expected) in [
            (59, 94_287_082),
            (1_111_111_109, 7_081_804),
            (1_111_111_111, 14_050_471),
            (1_234_567_890, 89_005_924),
            (2_000_000_000, 69_279_037),
            (20_000_000_000, 65_353_130),
        ] {
            assert_eq!(truncated_hotp(KEY, now / STEP_SECS) % 100_000_000, expected);
            assert_eq!(
                &*totp_digits(KEY, now / STEP_SECS),
                format!("{:06}", expected % 1_000_000).as_bytes()
            );
        }
    }

    #[test]
    fn base32_accepts_grouped_lowercase_and_rejects_noncanonical_secrets() {
        assert_eq!(*encode_base32(KEY), BASE32_KEY);
        assert_eq!(
            decode_base32(" gezd-gnbv gy3t-qojq gezd gnbv gy3t qojq ")
                .unwrap()
                .0,
            KEY
        );
        for n in [16, 17, 18, 19, 20, 65, 80, MAX_SECRET_BYTES] {
            let data: Vec<_> = (0..n).map(|i| i as u8).collect();
            let mut encoded = encode_base32(&data);
            assert_eq!(decode_base32(&encoded).unwrap().0, data);
            while !encoded.len().is_multiple_of(8) {
                encoded.push('=');
            }
            assert_eq!(decode_base32(&encoded).unwrap().0, data);
        }
        for bad in [
            "",
            "MZXW6YTBOI======",
            "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJ0",
            "GEZDGNBVGY3TQOJQGEZDGN=VGY3TQOJQ",
            "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ=",
            "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ\n",
            "AAAAAAAAAAAAAAAAAAAAAAAAAB",
        ] {
            assert!(decode_base32(bad).is_err());
        }
        assert!(decode_base32(&encode_base32(&[1; 15])).is_err());
        assert!(decode_base32(&encode_base32(&[1; MAX_SECRET_BYTES + 1])).is_err());
    }

    #[test]
    fn verify_skew_replay_restart_reimport_rotation_and_clear() {
        let host = store();
        assert_eq!(host.totp_status().unwrap(), TotpStatus::default());
        assert!(host
            .set_unattended_auth_mode(UnattendedAuthMode::TotpOnly)
            .is_err());
        host.import_secret(BASE32_KEY).unwrap();
        host.set_unattended_auth_mode(UnattendedAuthMode::PinAndTotp)
            .unwrap();
        let status = reopen(&host).totp_status().unwrap();
        assert!(status.configured && status.updated_at_unix.is_some());
        assert_eq!(status.mode, UnattendedAuthMode::PinAndTotp);
        for bad in ["", "28708", "2870821", "28708a", "１２３４５６", "000000"] {
            assert!(!host.verify_totp(bad, 59));
        }
        assert!(!host.verify_totp("287082", 119));
        assert!(host.verify_totp("287082", 29)); // authenticator one step ahead
        assert!(!reopen(&host).verify_totp("287082", 59));
        host.import_secret(&BASE32_KEY.to_lowercase()).unwrap();
        assert!(!host.verify_totp("287082", 89));
        assert!(!host.verify_totp("755224", 29)); // never rewind the counter
        assert!(host.verify_totp("081804", 1_111_111_139)); // one step behind
        assert!(!host.verify_totp("081804", 1_111_111_109));
        let new_key = host.generate_secret().unwrap();
        assert_eq!(new_key.len(), 32);
        let key = decode_base32(&new_key).unwrap();
        assert_eq!(key.0.len(), 20);
        let digits = totp_digits(&key.0, 0);
        assert!(host.verify_totp(std::str::from_utf8(&*digits).unwrap(), 0));
        host.set_unattended_auth_mode(UnattendedAuthMode::TotpOnly)
            .unwrap();
        assert_eq!(
            host.totp_status().unwrap().mode,
            UnattendedAuthMode::TotpOnly
        );
        let otc = host.issue_one_time_code(1800, true, 0).unwrap();
        host.clear_secret().unwrap();
        let status = reopen(&host).totp_status().unwrap();
        assert!(!status.configured);
        assert_eq!(status.mode, UnattendedAuthMode::PinOnly);
        assert!(!host.verify_totp(std::str::from_utf8(&*digits).unwrap(), 0));
        assert!(host.consume_one_time_code(&otc.code, 0).is_some());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn one_time_codes_are_salted_single_use_and_never_listed_as_plaintext() {
        let host = store();
        let issued = host.issue_one_time_code(1800, true, 100).unwrap();
        assert_eq!(issued.code.len(), 9);
        assert_eq!(issued.code.as_bytes()[4], b'-');
        let raw = normalize_code(&issued.code).unwrap();
        assert!(raw.iter().all(|b| CODE_ALPHABET.contains(b)));
        assert!(!format!("{issued:?}").contains(&issued.code));
        let list = host.list_active_codes(100).unwrap();
        assert_eq!(list, std::slice::from_ref(&issued.summary));
        assert!(!serde_json::to_string(&list).unwrap().contains(&issued.code));
        let mut encrypted = fs::read(host.dir().join(FILE)).unwrap();
        assert!(serde_json::from_slice::<serde_json::Value>(&encrypted).is_err());
        let plain = super::super::dpapi_unprotect(&mut encrypted).unwrap();
        assert!(!plain.windows(8).any(|w| w == *raw));
        assert!(!plain.windows(9).any(|w| w == issued.code.as_bytes()));
        let saved: Credentials = host.load_protected(FILE, MAX_CIPHER_BYTES).unwrap();
        let stored = &saved.codes[0];
        assert_eq!(stored.hash, code_hash(&stored.salt, &raw));
        for bad in [
            "12345678",
            "ABCD-0000",
            "OOOI-1111",
            "ABCD-EFG",
            "ABCD*EFGH",
            "abcdefghx",
        ] {
            assert!(host.consume_one_time_code(bad, 100).is_none());
        }
        assert!(host.consume_one_time_code(&issued.code, 99).is_none());
        let input = issued.code.to_ascii_lowercase().replace('-', " - ");
        assert_eq!(
            reopen(&host).consume_one_time_code(&input, 1899),
            Some(ConsumedOneTimeCode { view_only: true })
        );
        assert!(reopen(&host)
            .consume_one_time_code(&issued.code, 1899)
            .is_none());
        assert!(host.list_active_codes(1899).unwrap().is_empty());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn code_capacity_exact_expiry_and_revocation_survive_restart() {
        let host = store();
        for ttl in [0, 60, 1799, 1801, 3600, 86_401, u64::MAX] {
            assert!(host.issue_one_time_code(ttl, false, 0).is_err());
        }
        assert!(host.issue_one_time_code(1800, false, u64::MAX).is_err());
        let issued: Vec<_> = [1800, 7200, 86400, 86400, 86400]
            .into_iter()
            .map(|ttl| host.issue_one_time_code(ttl, false, 100).unwrap())
            .collect();
        assert_eq!(host.list_active_codes(1899).unwrap().len(), 5);
        assert!(host.issue_one_time_code(1800, true, 1899).is_err());
        let extra = host.issue_one_time_code(1800, false, 1900).unwrap();
        assert!(host.consume_one_time_code(&issued[0].code, 1900).is_none());
        assert_eq!(host.list_active_codes(1900).unwrap().len(), 5);
        assert!(host.revoke_one_time_code(&extra.summary.id).unwrap());
        assert!(!host.revoke_one_time_code(&extra.summary.id).unwrap());
        assert!(reopen(&host)
            .consume_one_time_code(&extra.code, 1900)
            .is_none());
        assert!(host.consume_one_time_code(&issued[1].code, 7300).is_none());
        assert_eq!(host.list_active_codes(7300).unwrap().len(), 3);
        assert!(host.list_active_codes(86500).unwrap().is_empty());
        assert!(reopen(&host).list_active_codes(100).unwrap().is_empty());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn concurrent_stores_burn_each_kind_of_proof_exactly_once() {
        let host = store();
        host.import_secret(BASE32_KEY).unwrap();
        let issued = host.issue_one_time_code(1800, false, 10).unwrap();
        let start = Barrier::new(8);
        let results = thread::scope(|s| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        let client = reopen(&host);
                        start.wait();
                        (
                            client.verify_totp("287082", 59),
                            client.consume_one_time_code(&issued.code, 59),
                        )
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|r| r.0).count(), 1);
        let consumed: Vec<_> = results.iter().filter_map(|r| r.1).collect();
        assert_eq!(consumed, [ConsumedOneTimeCode { view_only: false }]);
        assert!(host.list_active_codes(59).unwrap().is_empty());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn failed_persistence_never_returns_authentication_success() {
        let host = store();
        host.import_secret(BASE32_KEY).unwrap();
        let issued = host.issue_one_time_code(1800, false, 10).unwrap();
        let path = host.dir().join(FILE);
        let original = fs::read(&path).unwrap();
        // Allow reading but deliberately deny the rename required for replacement.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&path)
            .unwrap();
        assert!(host.try_verify_totp("287082", 59).is_err());
        let candidate = HostStore::generate_setup_secret().unwrap();
        let digits = test_totp_code(&candidate, 59);
        assert!(host
            .confirm_totp_enrollment(
                &candidate,
                std::str::from_utf8(&*digits).unwrap(),
                UnattendedAuthMode::TotpOnly,
                59
            )
            .is_err());
        assert!(host.consume_one_time_code(&issued.code, 59).is_none());
        drop(held);
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(host.verify_totp("287082", 59));
        assert!(host.consume_one_time_code(&issued.code, 59).is_some());
        assert!(!fs::read_dir(host.dir()).unwrap().any(|f| f
            .unwrap()
            .path()
            .extension()
            .is_some_and(|e| e == "tmp")));
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn bad_scope_links_tampering_and_wrong_dpapi_purpose_fail_closed() {
        let a = SettingsScope::Console([1; 32]);
        assert!(!valid_scope(SettingsScope::LocalUser, true));
        assert!(!valid_scope(SettingsScope::Unbound, false));
        assert!(!valid_scope(a, false));
        let host = store();
        host.import_secret(BASE32_KEY).unwrap();
        let path = host.dir().join(FILE);
        let original = fs::read(&path).unwrap();
        let mut wrong: Credentials = host.load_protected(FILE, MAX_CIPHER_BYTES).unwrap();
        wrong.secret.as_mut().unwrap().scope = a;
        host.save_credentials(&wrong).unwrap();
        assert!(!host.verify_totp("287082", 59));
        assert!(host.totp_status().is_err());
        host.save_protected("another.bin", &Credentials::default(), MAX_CIPHER_BYTES)
            .unwrap();
        fs::copy(host.dir().join("another.bin"), &path).unwrap();
        assert!(host.totp_status().is_err());
        for bad in [b"{}".to_vec(), vec![0; MAX_CIPHER_BYTES + 1]] {
            fs::write(&path, &bad).unwrap();
            assert!(host.clear_secret().is_err());
            assert!(host.issue_one_time_code(1800, false, 10).is_err());
            assert_eq!(fs::read(&path).unwrap(), bad);
        }
        fs::write(&path, &original).unwrap();
        fs::hard_link(&path, host.dir().join("linked")).unwrap();
        assert!(host.import_secret(BASE32_KEY).is_err());
        assert!(!host.verify_totp("287082", 59));
        fs::remove_file(host.dir().join("linked")).unwrap();
        fs::hard_link(host.dir().join(LOCK), host.dir().join("link-lock")).unwrap();
        assert!(host.totp_status().is_err());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn provisioning_uri_and_qr_svg_match_independent_v4_and_v5_matrices() {
        let uri = HostStore::otpauth_uri("OFFICE", BASE32_KEY).unwrap();
        assert_eq!(
            *uri,
            format!("otpauth://totp/TailnetDesk:OFFICE?secret={BASE32_KEY}&issuer=TailnetDesk")
        );
        let escaped = HostStore::otpauth_uri("PC #1/?&", &BASE32_KEY.to_lowercase()).unwrap();
        assert!(escaped.contains("PC%20%231%2F%3F%26?secret="));
        assert!(HostStore::otpauth_uri("", BASE32_KEY).is_err());
        assert!(HostStore::otpauth_uri("PC", "bad").is_err());
        // Hash every rendered module in row-major order, excluding the quiet
        // zone. Reference values from an independent QR encoder in byte mode,
        // level L, masks 1 and 6 respectively. No decoder dependency at runtime.
        for (text, side, expected) in [
            (
                "TailnetDesk",
                33,
                "a40a639a3ad4e9d87555e1671c61f1afc9bdc13f73ffb00494dbd8052908f967",
            ),
            (
                uri.as_str(),
                37,
                "ec80531d27642a021e1a2b4d2421ebe0953bd6b97dac8cf92f906eb47f90b018",
            ),
        ] {
            let svg = HostStore::qr_svg(text).unwrap();
            assert!(svg.starts_with("<svg ") && svg.contains("shape-rendering=\"crispEdges\""));
            assert!(svg.contains(&format!("viewBox=\"0 0 {0} {0}\"", side + 8)));
            assert!(!svg.contains(BASE32_KEY));
            let path = svg
                .split_once(" d=\"")
                .unwrap()
                .1
                .strip_suffix("\"/></svg>")
                .unwrap();
            let mut modules = vec![0u8; side * side];
            for run in path.split('M').skip(1) {
                let (x, rest) = run.split_once(' ').unwrap();
                let (y, rest) = rest.split_once('h').unwrap();
                let (width, end) = rest.split_once("v1h-").unwrap();
                assert_eq!(end, format!("{width}z"));
                let x = x.parse::<usize>().unwrap() - 4;
                let y = y.parse::<usize>().unwrap() - 4;
                let w = width.parse::<usize>().unwrap();
                assert!(w > 0 && x + w <= side && y < side);
                modules[y * side + x..y * side + x + w].fill(1);
            }
            assert_eq!(format!("{:x}", Sha256::digest(&modules)), expected);
        }
        for (len, size) in [(78, 41), (79, 45), (106, 45)] {
            assert!(HostStore::qr_svg(&"x".repeat(len))
                .unwrap()
                .contains(&format!("viewBox=\"0 0 {size} {size}\"")));
        }
        assert!(HostStore::qr_svg(&"x".repeat(107)).is_err());
    }

    #[test]
    fn keep_credentials_recovery_never_overwrites_a_file_it_could_not_read() {
        let host = store();
        host.import_secret(BASE32_KEY).unwrap();
        host.issue_one_time_code(1800, false, 10).unwrap();
        host.save_settings_protection(
            0,
            RemoteSettingsAccess::TrustedOnly,
            LocalSettingsAuth::Off,
            false,
        )
        .unwrap();
        let before = host.settings_enforcement().unwrap();
        let path = host.dir().join(FILE);
        let bytes = fs::read(&path).unwrap();

        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(host.recover_settings_protection(false).is_err());
        drop(held);
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        super::super::refused::decrypting(1, RPC_S_SERVER_UNAVAILABLE);
        assert!(host.recover_settings_protection(false).is_err());
        assert!(fs::read(&path).unwrap() == bytes);

        // Readable again: the policy is reset, the OTP and the code survive.
        let reset = host.recover_settings_protection(false).unwrap();
        assert_eq!(reset.revision, before.policy.revision + 1);
        assert!(reset.remote == RemoteSettingsAccess::AllowAll);
        let after = host.settings_enforcement().unwrap();
        assert!(after.has_totp && after.secret_gen == before.secret_gen);
        assert_eq!(host.list_active_codes(59).unwrap().len(), 1);
        let (_lock, book) = host.locked_credentials().unwrap();
        assert!(book.settings_protection.scope.is_none());
        drop((_lock, book));
        let _ = fs::remove_dir_all(host.dir());
    }

    use crate::store::simulated::Service;
    const ALICE: SettingsScope = SettingsScope::Console([1; 32]);
    const BOB: SettingsScope = SettingsScope::Console([2; 32]);
    const ADMIN: SettingsScope = SettingsScope::Admin;

    #[test]
    fn another_accounts_key_stays_a_second_factor_and_never_opens_alone() {
        use UnattendedAuthMode::{PinAndTotp, PinOnly, TotpOnly};
        let host = store();
        let console = Service::start(Some(ALICE));
        ALICE.with_request(|| host.import_secret(BASE32_KEY).unwrap());
        let mode = |mode| ALICE.with_request(|| host.set_unattended_auth_mode(mode).unwrap());
        let verify = |mode, token, otp, now| {
            host.verify_unattended_credentials(mode, true, token, otp, now, false, |pin| {
                pin == "849271"
            })
            .unwrap()
        };
        let pin = Some("849271");

        for active in [Some(BOB), None] {
            console.switch(active);
            mode(PinOnly);
            assert!(verify(AuthMode::UnattendedPin, pin, None, 59).is_some());
            // The second factor is still asked for, and still works.
            mode(PinAndTotp);
            let status = host.totp_status().unwrap();
            assert!(status.configured && status.mode == PinAndTotp);
            assert!(verify(AuthMode::UnattendedPin, pin, None, 59).is_none());
            assert!(verify(AuthMode::UnattendedPin, pin, Some("000000"), 59).is_none());
        }
        let access = verify(AuthMode::UnattendedPin, pin, Some("287082"), 59).unwrap();
        assert!(
            !access.otp_verified,
            "the key does not vouch for this account"
        );

        mode(TotpOnly);
        assert!(!host.unattended_policy().unwrap().1);
        assert!(verify(AuthMode::TotpOnly, None, Some("359152"), 60).is_none());
        // Codes of the account at the console do not depend on that key.
        console.switch(Some(BOB));
        let code = BOB.with_request(|| host.issue_one_time_code(1800, false, 60).unwrap());
        assert!(verify(AuthMode::OneTimeCode, Some(&code.code), None, 60).is_some());
        console.switch(Some(ALICE));
        let access = verify(AuthMode::TotpOnly, None, Some("359152"), 60).unwrap();
        assert!(access.otp_verified);
        let _ = fs::remove_dir_all(host.dir());
    }

    #[test]
    fn pre_login_access_moves_only_the_active_accounts_key_and_gives_it_back() {
        let host = store();
        let console = Service::start(Some(ALICE));
        ALICE.with_request(|| {
            host.import_secret(BASE32_KEY).unwrap();
            host.set_unattended_auth_mode(UnattendedAuthMode::TotpOnly)
                .unwrap();
        });
        for other in [None, Some(BOB)] {
            let refused = host.promote_totp_owner(other).unwrap_err().to_string();
            assert!(refused.contains("belongs to another account"));
        }
        assert!(host.promote_totp_owner(Some(ALICE)).unwrap());
        console.switch(None);
        assert!(host.unattended_policy().unwrap().1);
        let refused = ALICE.with_request(|| host.clear_secret().unwrap_err().to_string());
        assert!(refused.contains("administrator required"));
        assert!(host.demote_totp_owner().unwrap() == Some(ALICE));
        assert!(host.demote_totp_owner().unwrap().is_none());
        assert!(!host.unattended_policy().unwrap().1);

        // Next to a PIN another account's key works where it is.
        ALICE.with_request(|| {
            host.set_unattended_auth_mode(UnattendedAuthMode::PinAndTotp)
                .unwrap()
        });
        assert!(!host.promote_totp_owner(Some(BOB)).unwrap());
        // A key the administrator registered never moves.
        ADMIN.with_request(|| host.clear_secret().unwrap());
        ADMIN.with_request(|| host.import_secret(BASE32_KEY).unwrap());
        assert!(!host.promote_totp_owner(Some(ALICE)).unwrap());
        assert!(host.demote_totp_owner().unwrap().is_none());
        let _ = fs::remove_dir_all(host.dir());
    }

    #[test]
    fn removing_a_key_cannot_lower_an_administrators_policy() {
        let host = store();
        let _console = Service::start(Some(ALICE));
        ALICE.with_request(|| host.import_secret(BASE32_KEY).unwrap());
        let save = |scope: SettingsScope, revision, remote, local| {
            scope.with_request(|| host.save_settings_protection(revision, remote, local, true))
        };
        save(
            ADMIN,
            0,
            RemoteSettingsAccess::AllowAll,
            LocalSettingsAuth::TotpOnly,
        )
        .unwrap();
        let refused = ALICE.with_request(|| host.clear_secret().unwrap_err().to_string());
        assert!(refused.contains("administrator required"));
        let kept = host.settings_enforcement().unwrap();
        assert!(kept.has_totp && kept.policy.local == LocalSettingsAuth::TotpOnly);

        ADMIN.with_request(|| host.clear_secret().unwrap());
        let policy = host.settings_enforcement().unwrap().policy;
        assert!(policy.is_unrestricted());
        // Nobody owns a policy that restricts nothing.
        let restricted = RemoteSettingsAccess::TrustedOnly;
        save(ALICE, policy.revision, restricted, LocalSettingsAuth::Off).unwrap();
        let _ = fs::remove_dir_all(host.dir());
    }

    #[test]
    fn a_dropped_pin_requirement_can_be_put_back_unless_the_policy_moved_on() {
        let host = store();
        let _console = Service::start(Some(ALICE));
        ADMIN.with_request(|| {
            let allow = RemoteSettingsAccess::AllowAll;
            host.save_settings_protection(0, allow, LocalSettingsAuth::PinOnly, true)
                .unwrap();
            let lowered = host
                .downgrade_settings_protection_without_pin()
                .unwrap()
                .unwrap();
            assert!(host
                .settings_enforcement()
                .unwrap()
                .policy
                .is_unrestricted());
            host.restore_settings_protection(lowered).unwrap();
            let policy = host.settings_enforcement().unwrap().policy;
            assert_eq!(policy.local, LocalSettingsAuth::PinOnly);
            assert_eq!(policy.revision, 3);

            let lowered = host
                .downgrade_settings_protection_without_pin()
                .unwrap()
                .unwrap();
            host.save_settings_protection(
                4,
                RemoteSettingsAccess::TrustedOnly,
                LocalSettingsAuth::Off,
                false,
            )
            .unwrap();
            host.restore_settings_protection(lowered).unwrap();
            let policy = host.settings_enforcement().unwrap().policy;
            assert_eq!(policy.remote, RemoteSettingsAccess::TrustedOnly);
            assert_eq!(policy.local, LocalSettingsAuth::Off);
        });
        let _ = fs::remove_dir_all(host.dir());
    }

    #[test]
    fn an_otp_policy_needs_a_key_this_account_can_use() {
        let host = store();
        let console = Service::start(Some(ALICE));
        ALICE.with_request(|| host.import_secret(BASE32_KEY).unwrap());
        console.switch(Some(BOB));
        let require_otp = |revision| {
            ADMIN.with_request(|| {
                let remote = RemoteSettingsAccess::TrustedWithOtp;
                host.save_settings_protection(revision, remote, LocalSettingsAuth::Off, false)
            })
        };
        assert!(require_otp(0).is_err());
        console.switch(Some(ALICE));
        require_otp(0).unwrap();
        // Keeping the requirement while changing nothing else is not a new one.
        console.switch(Some(BOB));
        require_otp(1).unwrap();
        let _ = fs::remove_dir_all(host.dir());
    }

    #[test]
    fn the_key_of_an_administrators_otp_policy_cannot_be_replaced_or_borrowed() {
        const OTHER_KEY: &str = "MFRGGZDFMZTWQ2LKMFRGGZDFMZTWQ2LK";
        let host = store();
        let console = Service::start(Some(ALICE));
        ALICE.with_request(|| host.import_secret(BASE32_KEY).unwrap());
        assert!(host.promote_totp_owner(Some(ALICE)).unwrap());
        let require_otp = |revision| {
            ADMIN.with_request(|| {
                let local = LocalSettingsAuth::TotpOnly;
                host.save_settings_protection(revision, RemoteSettingsAccess::AllowAll, local, true)
            })
        };
        console.switch(Some(BOB));
        assert!(require_otp(0).is_err(), "it goes back to the other account");
        console.switch(Some(ALICE));
        require_otp(0).unwrap();

        assert!(host.demote_totp_owner().unwrap() == Some(ALICE));
        let now = now_unix().unwrap();
        let enroll = |scope: SettingsScope| {
            let code = test_totp_code(OTHER_KEY, now);
            let code = std::str::from_utf8(&*code).unwrap();
            let mode = UnattendedAuthMode::PinAndTotp;
            scope.with_request(|| host.confirm_totp_enrollment(OTHER_KEY, code, mode, now))
        };
        for refused in [
            enroll(ALICE),
            ALICE.with_request(|| host.import_secret(OTHER_KEY)),
            ALICE.with_request(|| host.clear_secret()),
        ] {
            let refused = refused.unwrap_err().to_string();
            assert!(refused.contains("administrator required"), "{refused}");
        }
        enroll(ADMIN).unwrap();
        let _ = fs::remove_dir_all(host.dir());
    }

    #[test]
    fn a_view_only_code_is_not_used_up_where_viewing_is_refused() {
        let host = store();
        for view_only in [true, false] {
            let code = host.issue_one_time_code(1800, view_only, 10).unwrap().code;
            let attempt = |needs_control| {
                host.verify_unattended_credentials(
                    AuthMode::OneTimeCode,
                    true,
                    Some(&code),
                    None,
                    10,
                    needs_control,
                    |_| panic!("no PIN"),
                )
                .unwrap()
            };
            assert_eq!(attempt(true).unwrap().view_only, view_only);
            assert_eq!(attempt(false).is_some(), view_only, "a used code is gone");
            assert!(attempt(false).is_none());
        }
        let _ = fs::remove_dir_all(host.dir());
    }

    #[test]
    fn active_console_can_revoke_admin_codes_but_not_another_accounts_codes() {
        let host = store();
        let console = Service::start(Some(BOB));
        let personal = BOB.with_request(|| host.issue_one_time_code(1800, false, 10).unwrap());
        let shared = ADMIN.with_request(|| host.issue_one_time_code(1800, false, 10).unwrap());
        let revoke = |id: &str| ALICE.with_request(|| host.revoke_one_time_code(id));

        for active in [Some(BOB), None] {
            console.switch(active);
            assert!(matches!(
                revoke(&shared.summary.id),
                Err(ServiceError::AccessDenied(_))
            ));
        }

        console.switch(Some(ALICE));
        assert!(matches!(
            revoke(&personal.summary.id),
            Err(ServiceError::AccessDenied(_))
        ));
        assert!(revoke(&shared.summary.id).unwrap());
        assert!(!revoke(&shared.summary.id).unwrap());
        let reopened = reopen(&host);
        assert!(reopened.consume_one_time_code(&shared.code, 10).is_none());

        console.switch(Some(BOB));
        assert!(reopened.consume_one_time_code(&personal.code, 10).is_some());
        let _ = fs::remove_dir_all(host.dir());
    }

    #[test]
    fn codes_of_another_account_do_not_use_up_the_limit() {
        let host = store();
        let console = Service::start(Some(ALICE));
        let issue = |scope: SettingsScope| {
            scope.with_request(|| host.issue_one_time_code(1800, false, 10).map(drop))
        };
        for scope in [ALICE, BOB] {
            console.switch(Some(scope));
            assert!(host.list_active_codes(10).unwrap().is_empty());
            for _ in 0..MAX_CODES {
                issue(scope).unwrap();
            }
            assert!(issue(scope).is_err());
            assert_eq!(host.list_active_codes(10).unwrap().len(), MAX_CODES);
        }
        let _ = fs::remove_dir_all(host.dir());
    }

    #[test]
    fn hidden_codes_do_not_use_up_the_limit_and_the_shared_limit_has_its_own_text() {
        let host = store();
        let console = Service::start(Some(ALICE));
        let issue = |scope: SettingsScope, now| {
            scope.with_request(|| host.issue_one_time_code(1800, false, now).map(drop))
        };
        for _ in 0..MAX_CODES {
            issue(ALICE, 1000).unwrap();
        }
        // The clock goes back: nothing is listed, so nothing may be in the way.
        assert!(host.list_active_codes(900).unwrap().is_empty());
        issue(ALICE, 900).unwrap();
        assert_eq!(host.list_active_codes(900).unwrap().len(), 1);
        // A code that is only a moment ahead stays while there is room for another one.
        issue(ALICE, 899).unwrap();
        assert_eq!(host.list_active_codes(900).unwrap().len(), 2);

        let full = |scope, now| issue(scope, now).unwrap_err().to_string();
        let others = [2, 3, 4].map(|n| SettingsScope::Console([n; 32]));
        let mut left = MAX_STORED_CODES - 2;
        for scope in others {
            console.switch(Some(scope));
            for _ in 0..left.min(MAX_CODES) {
                issue(scope, 900).unwrap();
                left -= 1;
            }
        }
        assert!(full(others[0], 900).ends_with("one-time codes"));
        console.switch(Some(ALICE));
        assert!(full(ALICE, 900).ends_with("from other accounts"));
        let _ = fs::remove_dir_all(host.dir());
    }

    #[test]
    fn removing_a_pin_needs_no_policy_owner_when_nothing_is_lowered() {
        let host = store();
        host.save_settings_protection(
            0,
            RemoteSettingsAccess::TrustedOnly,
            LocalSettingsAuth::Off,
            false,
        )
        .unwrap();
        assert!(host
            .downgrade_settings_protection_without_pin()
            .unwrap()
            .is_none());
        assert_eq!(host.settings_enforcement().unwrap().policy.revision, 1);
        let _ = fs::remove_dir_all(host.dir());

        let (alice, bob) = (
            SettingsScope::Console([1; 32]),
            SettingsScope::Console([2; 32]),
        );
        let refusal = |actor, owner| {
            require_settings_owner(actor, owner)
                .unwrap_err()
                .to_string()
        };
        assert!(require_settings_owner(alice, alice).is_ok());
        assert!(require_settings_owner(SettingsScope::Admin, alice).is_ok());
        assert!(refusal(alice, SettingsScope::Admin).contains("administrator required"));
        assert!(refusal(alice, bob).contains("belongs to another account"));
    }

    #[test]
    fn read_snapshot_credentials_matches_individual_reads_and_prunes_expired() {
        let host = store();
        let secret = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";
        host.import_secret(secret).unwrap();
        host.set_unattended_auth_mode(UnattendedAuthMode::PinAndTotp)
            .unwrap();
        host.save_settings_protection(
            0,
            RemoteSettingsAccess::TrustedOnly,
            LocalSettingsAuth::Off,
            false,
        )
        .unwrap();
        host.issue_one_time_code(30 * 60, false, 1_000).unwrap();
        host.issue_one_time_code(2 * 3600, true, 2_000).unwrap();

        let now = 1_000 + 30 * 60 + 1;
        let snap = host.read_snapshot_credentials(now).unwrap();
        let status = host.totp_status().unwrap();
        let codes = host.list_active_codes(now).unwrap();
        let enforcement = host.settings_enforcement().unwrap();

        assert_eq!(snap.totp_status, status);
        assert_eq!(snap.active_one_time_code_count, 1);
        assert_eq!(codes.len(), 1);
        assert_eq!(snap.enforcement.policy, enforcement.policy);
        assert_eq!(snap.enforcement.secret_gen, enforcement.secret_gen);
        assert_eq!(snap.enforcement.has_totp, enforcement.has_totp);
        assert_eq!(snap.enforcement.foreign_totp, enforcement.foreign_totp);
        let _ = fs::remove_dir_all(host.dir());
    }
}
