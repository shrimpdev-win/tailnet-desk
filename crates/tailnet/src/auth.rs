use super::{validate_ip, TailnetError};
use hmac::{Hmac, Mac};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fmt,
    net::Ipv4Addr,
};
use zeroize::{Zeroize, Zeroizing};

const HOURLY_WINDOW_SECS: u64 = 3600;
const MAX_RATE_LIMIT_ENTRIES: usize = 1024;

#[derive(Default)]
struct Failures {
    times: VecDeque<u64>,
    hourly_times: VecDeque<u64>,
    locked_until: u64,
    locks: u32,
    last_failure_at: u64,
}

pub struct AuthRateLimiter {
    max_failures: u32,
    max_hourly_failures: u32,
    window_secs: u64,
    lockout_secs: u64,
    entries: HashMap<String, Failures>,
}

impl AuthRateLimiter {
    pub fn new(max_failures: u32, window_secs: u64, lockout_secs: u64) -> Self {
        let max_failures = max_failures.max(1);
        let max_hourly_failures = max_failures.saturating_mul(3).min(20).max(max_failures);
        Self {
            max_failures,
            max_hourly_failures,
            window_secs: window_secs.max(1),
            lockout_secs: lockout_secs.max(1),
            entries: HashMap::new(),
        }
    }

    fn hourly_window_secs(&self) -> u64 {
        HOURLY_WINDOW_SECS.max(self.window_secs)
    }

    fn evict_one(&mut self, now: u64) {
        if let Some(victim) = self
            .entries
            .iter()
            .min_by_key(|(_, s)| {
                let locked = s.locked_until > now;
                (
                    locked,
                    s.locked_until,
                    s.last_failure_at,
                    s.hourly_times.len(),
                )
            })
            .map(|(k, _)| k.clone())
        {
            self.entries.remove(&victim);
        }
    }

    pub fn prune(&mut self, now: u64) {
        let hourly_window = self.hourly_window_secs();
        self.entries.retain(|_, s| {
            s.times
                .retain(|t| now.saturating_sub(*t) < self.window_secs);
            s.hourly_times
                .retain(|t| now.saturating_sub(*t) < hourly_window);
            !s.times.is_empty()
                || !s.hourly_times.is_empty()
                || (s.locks > 0 && now < s.locked_until.saturating_add(86400))
        });
    }

    pub fn check_allowed(&mut self, peer_id: &str, now: u64) -> Result<(), u64> {
        self.prune(now);
        let until = self.entries.get(peer_id).map_or(0, |s| s.locked_until);
        if until > now {
            Err(until - now)
        } else {
            Ok(())
        }
    }

    pub fn record_failure(&mut self, peer_id: &str, now: u64) -> Option<u64> {
        if let Err(t) = self.check_allowed(peer_id, now) {
            return Some(t);
        }
        if !self.entries.contains_key(peer_id) && self.entries.len() >= MAX_RATE_LIMIT_ENTRIES {
            self.evict_one(now);
        }
        let state = self.entries.entry(peer_id.to_owned()).or_default();
        state.times.push_back(now);
        state.hourly_times.push_back(now);
        state.last_failure_at = now;
        let burst_exceeded = state.times.len() >= self.max_failures as usize;
        let hourly_exceeded = state.hourly_times.len() >= self.max_hourly_failures as usize;
        if burst_exceeded || hourly_exceeded {
            state.times.clear();
            let duration = self
                .lockout_secs
                .saturating_mul(1u64 << state.locks.min(17))
                .min(86400);
            state.locks = state.locks.saturating_add(1);
            state.locked_until = now.saturating_add(duration);
        }
        self.check_allowed(peer_id, now).err()
    }

    // The caller holds exclusive access from admission to completion. No
    // expensive KDF starts while blocked, and client-supplied IDs are ignored.
    pub fn verify_peer_pin(
        &mut self,
        peer: &super::VerifiedPeer,
        credential: &PinCredential,
        candidate: &str,
        now: u64,
    ) -> Result<bool, u64> {
        if peer.is_expired(now) || peer.peer_id.is_empty() {
            return Ok(false);
        }
        self.check_allowed(&peer.peer_id, now)?;
        if credential.verify(candidate) {
            self.record_success(&peer.peer_id);
            Ok(true)
        } else if let Some(delay) = self.record_failure(&peer.peer_id, now) {
            Err(delay)
        } else {
            Ok(false)
        }
    }

    pub fn record_success(&mut self, peer_id: &str) {
        self.entries.remove(peer_id);
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinCredential {
    salt: [u8; 16],
    salted_hash: [u8; 32],
}

impl fmt::Debug for PinCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinCredential").finish_non_exhaustive()
    }
}

type HmacSha256 = Hmac<Sha256>;

impl PinCredential {
    fn valid(pin: &str) -> bool {
        (6..=64).contains(&pin.len()) && pin.bytes().all(|b| b.is_ascii_digit())
    }

    fn weak(pin: &str) -> bool {
        let digits = pin.as_bytes();
        [1, 9].iter().any(|step| {
            digits
                .windows(2)
                .all(|p| (p[0] - b'0' + step) % 10 == p[1] - b'0')
        }) || (1..=digits.len() / 2).any(|n| digits[n..] == digits[..digits.len() - n])
    }
    fn derive(pin: &str, salt: &[u8; 16]) -> HmacSha256 {
        // Retain the v1 KDF and domain separation, zeroizing the derived key on all exits.
        let mut key = Zeroizing::new([0u8; 32]);
        ring::pbkdf2::derive(
            ring::pbkdf2::PBKDF2_HMAC_SHA256,
            std::num::NonZeroU32::new(600_000).unwrap(),
            salt,
            pin.as_bytes(),
            &mut key[..],
        );
        let mut tag = HmacSha256::new_from_slice(&key[..]).expect("fixed key size");
        tag.update(b"TailnetDesk/v1/PIN");
        tag
    }

    pub fn from_pin(pin: &str) -> Result<Self, TailnetError> {
        if !Self::valid(pin) || Self::weak(pin) {
            return Err(TailnetError::InvalidPin(
                "use 6-64 non-sequential, non-repeating ASCII digits".into(),
            ));
        }
        let mut salt = [0; 16];
        OsRng
            .try_fill_bytes(&mut salt)
            .map_err(|e| TailnetError::InvalidPin(e.to_string()))?;
        let salted_hash = Self::derive(pin, &salt).finalize().into_bytes().into();
        Ok(Self { salt, salted_hash })
    }

    pub fn verify(&self, candidate: &str) -> bool {
        if candidate.len() > 64 {
            return false;
        }
        let matches = Self::derive(candidate, &self.salt)
            .verify_slice(&self.salted_hash)
            .is_ok();
        Self::valid(candidate) & matches
    }
}

#[derive(Clone)]
pub struct TlsIdentity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub fingerprint_sha256: String,
}

impl fmt::Debug for TlsIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsIdentity")
            .field("fingerprint_sha256", &self.fingerprint_sha256)
            .finish_non_exhaustive()
    }
}

impl TlsIdentity {
    pub fn generate_self_signed(
        host_name: &str,
        tailscale_ip: Ipv4Addr,
    ) -> Result<Self, TailnetError> {
        validate_ip(tailscale_ip)?;
        rustls::pki_types::DnsName::try_from(host_name)
            .map_err(|e| TailnetError::Tls(e.to_string()))?;
        let signed = rcgen::generate_simple_self_signed(vec![
            host_name.to_owned(),
            tailscale_ip.to_string(),
        ])
        .map_err(|e| TailnetError::Tls(e.to_string()))?;
        let cert_der = signed.cert.der().to_vec();
        let key_der = signed.key_pair.serialize_der();
        let fingerprint_sha256 = format!("{:x}", Sha256::digest(&cert_der));
        Ok(Self {
            cert_der,
            key_der,
            fingerprint_sha256,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TofuDecision {
    TrustedNew,
    VerifiedMatch,
    FingerprintMismatch,
}

impl Drop for PinCredential {
    fn drop(&mut self) {
        self.salt.zeroize();
        self.salted_hash.zeroize();
    }
}
impl Drop for TlsIdentity {
    fn drop(&mut self) {
        self.key_der.zeroize();
    }
}

pub fn fingerprint_from_der(der: &[u8]) -> String {
    format!("{:x}", Sha256::digest(der))
}

pub(crate) fn parse_fingerprint(value: &str) -> Option<[u8; 32]> {
    if !value.is_ascii() || value.len() > 95 {
        return None;
    }
    let hex = match value.len() {
        64 => value.to_owned(),
        95 if value
            .as_bytes()
            .chunks(3)
            .all(|v| v.len() == 2 || v[2] == b':') =>
        {
            value.replace(':', "")
        }
        _ => return None,
    };
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut result = [0; 32];
    for (i, b) in result.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(result)
}

#[derive(Default, Serialize, Deserialize)]
pub struct TofuFingerprintStore {
    trusted: HashMap<String, [u8; 32]>,
}

impl TofuFingerprintStore {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn inspect_fingerprint(&self, peer_id: &str, fingerprint_sha256: &str) -> TofuDecision {
        let Some(fp) = parse_fingerprint(fingerprint_sha256) else {
            return TofuDecision::FingerprintMismatch;
        };
        if peer_id.trim().is_empty() {
            return TofuDecision::FingerprintMismatch;
        }
        match self.trusted.get(peer_id) {
            None => TofuDecision::TrustedNew,
            Some(v) if v == &fp => TofuDecision::VerifiedMatch,
            _ => TofuDecision::FingerprintMismatch,
        }
    }

    pub fn trust_fingerprint(&mut self, peer_id: &str, fingerprint_sha256: &str) -> TofuDecision {
        let decision = self.inspect_fingerprint(peer_id, fingerprint_sha256);
        if decision == TofuDecision::TrustedNew {
            if let Some(fp) = parse_fingerprint(fingerprint_sha256) {
                self.trusted.insert(peer_id.to_owned(), fp);
            }
        }
        decision
    }
    pub fn check_or_trust(&mut self, peer_id: &str, fingerprint_sha256: &str) -> TofuDecision {
        self.trust_fingerprint(peer_id, fingerprint_sha256)
    }
    pub fn revoke(&mut self, peer_id: &str) -> bool {
        self.trusted.remove(peer_id).is_some()
    }
}
