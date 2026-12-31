//! One live ticket per host session. Handshakes and timers hold an identity
//! marker, never a copy of the digest or the token.
use super::*;
use sha2::{Digest, Sha256};
use tailnet_desk_protocol::recovery::PEER_UNAVAILABLE;
use tailnet_desk_protocol::{Capability, EXT_SESSION_RESUME};

const GRACE: Duration = Duration::from_secs(30);
/// The device list could not be read just now. The ticket is still valid then.
const DEVICES_BUSY: &str = "Device access temporarily unavailable";

/// Runs `redeem` again while something else uses the device list. The viewer sends its
/// ticket only once. Each time everything else is checked again too.
pub(crate) async fn retry_busy_devices(mut redeem: impl FnMut() -> R<bool>) -> R<bool> {
    const TRIES: u32 = 10;
    for _ in 1..TRIES {
        match redeem() {
            Err(error) if error == DEVICES_BUSY => {}
            result => return result,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    redeem()
}

pub(crate) struct ResumeTicket {
    digest: Zeroizing<[u8; 32]>,
    marker: Arc<()>,
    peer_id: String,
    tailnet_name: String,
    dns_suffix: String,
    peer_ip: Ipv4Addr,
    host_generation: u64,
    pin_generation: u64,
    session_id: String,
    pub(crate) auth_mode: AuthMode,
    pub(crate) otp_verified: bool,
    /// What the viewer currently sees. It can change while connected.
    view_only: bool,
    /// What the credential permitted at the start. It never changes afterwards.
    view_only_cap: bool,
    extensions: (Vec<String>, Vec<String>),
    capabilities: Vec<Capability>,
    expires_at: Option<Instant>,
    /// Tells the waiting timer that the session ended before its deadline.
    ended: Option<oneshot::Sender<EndedWait>>,
}

/// A session that ended while it was waiting for its viewer to come back.
pub(crate) struct EndedWait {
    pub info: SessionInfoDto,
    pub ending: Ending,
}

impl EndedWait {
    pub(super) fn report(ended: oneshot::Sender<Self>, mut info: SessionInfoDto, ending: Ending) {
        info.state = "disconnected".into();
        let _ = ended.send(Self { info, ending });
    }
}

pub(crate) struct ResumeSlot {
    marker: Arc<()>,
    pub id: String,
    pub auth_mode: AuthMode,
    pub otp_verified: bool,
    /// Fixed while the session waits: only a connected session can change its view.
    pub view_only: bool,
    pub view_only_cap: bool,
    pub deadline: Instant,
    ended: Option<oneshot::Receiver<EndedWait>>,
}

impl ResumeSlot {
    /// The view that the session had, and whether that view is permanent. A viewer
    /// that chose viewing itself can still leave it; only the limit that the
    /// credential set at the start is permanent.
    pub(crate) fn restored_view(&self) -> (bool, bool) {
        (self.view_only || self.view_only_cap, self.view_only_cap)
    }
}

// Fixed-size RFC 4648 base64url without padding. Write directly into the
// zeroizing string so an intermediate copy of the ticket never accumulates.
fn encode_ticket(random: &[u8; 32]) -> Zeroizing<String> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = Zeroizing::new(String::with_capacity(43));
    for chunk in random.chunks(3) {
        let word = u32::from_be_bytes([0, chunk[0], chunk[1], chunk.get(2).copied().unwrap_or(0)]);
        for shift in [18, 12, 6, 0].into_iter().take(chunk.len() + 1) {
            out.push(ALPHABET[((word >> shift) & 63) as usize] as char);
        }
    }
    out
}

fn features(caps: &[Capability]) -> Vec<Capability> {
    caps.iter()
        .copied()
        .filter(|c| *c != Capability::ViewOnly)
        .collect()
}

impl ResumeTicket {
    /// The tailnet and peer this ticket belongs to.
    pub(crate) fn target(&self) -> (&str, &str) {
        (&self.tailnet_name, &self.peer_id)
    }

    fn peer_matches(&self, peer: &VerifiedPeer) -> bool {
        self.peer_id == peer.peer_id
            && self.tailnet_name == peer.tailnet_name
            && self.dns_suffix.eq_ignore_ascii_case(peer.tag_dns_suffix())
            && self.peer_ip == peer.tailscale_ip
    }

    fn valid_host(&self, state: &Inner, generation: u64) -> bool {
        !state.shutting_down
            && !state.disarming()
            && self.host_generation == generation
            && self.pin_generation == state.pin_generation
            && state.host.as_ref().is_some_and(|host| {
                host.generation == generation && host.scope.network == self.tailnet_name
            })
    }

    fn slot(&self) -> Option<ResumeSlot> {
        Some(ResumeSlot {
            marker: self.marker.clone(),
            id: self.session_id.clone(),
            auth_mode: self.auth_mode,
            otp_verified: self.otp_verified,
            view_only: self.view_only,
            view_only_cap: self.view_only_cap,
            deadline: self.expires_at?,
            ended: None,
        })
    }

    pub(crate) fn view_only(&self) -> bool {
        self.view_only
    }

    pub(super) fn into_ended(self) -> Option<oneshot::Sender<EndedWait>> {
        self.ended
    }
}

/// Waits for the end of a session that `wait_for_resume` put on hold. `None` if
/// its viewer came back, a new sign-in replaced it, or it was closed on purpose.
/// Each of those reports the session itself.
pub(crate) async fn wait_ended(state: &AppState, mut slot: ResumeSlot) -> Option<EndedWait> {
    let mut ended = slot.ended.take()?;
    tokio::select! {
        biased;
        ended = &mut ended => return ended.ok(),
        () = tokio::time::sleep_until(slot.deadline) => {}
    }
    let expired = state.lock().ok()?.expire_slot(&slot);
    match expired {
        Some(info) => Some(EndedWait {
            info,
            ending: Ending::Unattended,
        }),
        // Its viewer is signing in again right now. That can still be cut short.
        None => ended.await.ok(),
    }
}

impl AppState {
    /// Retires the waiting session and reserves the slot for the sign-in that
    /// replaces it, so no other handshake can get in between. `permitted` is asked
    /// when that session is gone already: someone here may have disconnected it, and
    /// then its viewer must not come back on its own.
    pub(crate) fn take_over_waiting(
        &self,
        slot: &ResumeSlot,
        peer: &VerifiedPeer,
        generation: u64,
        permitted: impl FnOnce() -> bool,
    ) -> R<(Option<SessionInfoDto>, Reservation)> {
        let mut inner = self.lock()?;
        if inner.attempt.is_some() {
            return Err("Session busy".into());
        }
        let retired = inner.retire_waiting(slot, peer, generation)?;
        // A disconnect is recorded under this same lock.
        if retired.is_none() && !permitted() {
            return Err("Connection declined".into());
        }
        let reservation = self.reserve_in(&mut inner)?;
        Ok((retired, reservation))
    }
}

/// The sign-in policy that has to be unchanged until the session is open. Someone
/// at this PC allowed an approved session, so the PIN and OTP settings do not matter
/// for it. Every other sign-in rests on what they permitted at the start (`seen`).
pub(crate) fn policy_generation(mode: AuthMode, seen: u64) -> Option<u64> {
    (mode != AuthMode::HostApprovalPopup).then_some(seen)
}

impl Inner {
    /// `policy` comes from [`policy_generation`]. `None` binds the ticket to the
    /// current settings: a later change still revokes it.
    pub(crate) fn issue_ticket(
        &mut self,
        id: &str,
        host_generation: u64,
        policy: Option<u64>,
        hello: &[Capability],
    ) -> R<Zeroizing<String>> {
        let pin_generation = policy.unwrap_or(self.pin_generation);
        let session = self
            .incoming
            .as_ref()
            .filter(|s| {
                s.info.session_id == id
                    && s.info.state == "connected"
                    && s.info.active_desktop == DesktopKind::Default
                    && s.info.capabilities.iter().any(|e| e == EXT_SESSION_RESUME)
            })
            .ok_or("Session unavailable")?;
        let peer = session.peer.as_ref().ok_or("Missing verified peer")?;
        let mut random = Zeroizing::new([0; 32]);
        OsRng
            .try_fill_bytes(random.as_mut())
            .map_err(|_| "Random source unavailable")?;
        let token = encode_ticket(&random);
        let ticket = ResumeTicket {
            digest: Zeroizing::new(Sha256::digest(token.as_bytes()).into()),
            marker: Arc::new(()),
            peer_id: peer.peer_id.clone(),
            peer_ip: peer.tailscale_ip,
            tailnet_name: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            host_generation,
            pin_generation,
            session_id: id.to_owned(),
            auth_mode: session
                .host_auth_mode
                .unwrap_or(AuthMode::HostApprovalPopup),
            otp_verified: session.host_otp_verified,
            view_only: session.info.view_only,
            view_only_cap: session.host_view_only_cap,
            extensions: crate::transport::split_extensions(&session.info.capabilities),
            capabilities: features(hello),
            expires_at: None,
            ended: None,
        };
        if !ticket.valid_host(self, host_generation) {
            return Err("Session cancelled".into());
        }
        self.resume = Some(ticket);
        Ok(token)
    }

    pub(crate) fn ticket_view(&mut self, id: &str, view: bool) {
        if let Some(t) = self
            .resume
            .as_mut()
            .filter(|t| t.session_id == id && t.expires_at.is_none())
        {
            t.view_only = view;
        }
    }

    #[cfg(test)]
    pub(crate) fn wait_for_resume(
        &mut self,
        id: &str,
        generation: u64,
    ) -> Option<(ResumeSlot, SessionInfoDto)> {
        self.wait_for_resume_checked(id, generation, &Default::default(), "Connection closed")
    }

    pub(crate) fn wait_for_resume_checked(
        &mut self,
        id: &str,
        generation: u64,
        policy: &tailnet_desk_protocol::PeerTagPolicy,
        reason: &str,
    ) -> Option<(ResumeSlot, SessionInfoDto)> {
        if self.disarming() {
            return None;
        }
        let ticket = self.resume.as_ref()?;
        if !ticket.valid_host(self, generation)
            || ticket.session_id != id
            || ticket.expires_at.is_some()
        {
            return None;
        }
        let s = self.incoming.as_mut()?;
        if s.info.session_id != id
            || s.info.state != "connected"
            || s.info.active_desktop != DesktopKind::Default
            || s.info.view_only != ticket.view_only
            || crate::transport::split_extensions(&s.info.capabilities) != ticket.extensions
            || !ticket.peer_matches(s.peer.as_ref()?)
        {
            return None;
        }
        let peer = s.peer.as_mut()?;
        if reason == PEER_UNAVAILABLE {
            // A network outage may keep an unrestricted session's ticket alive,
            // but old tags must not survive a failed lookup or a later gate edit.
            peer.invalidate_tags();
        }
        if policy.is_restricted() {
            crate::device_access::check_peer_tags(policy, peer, now_unix().ok()?).ok()?;
        }
        s.host_display.detach();
        s.info.host_curtain_active = false;
        s.revoke_clipboard();
        s.host_input.take();
        s.sender.take();
        s.clipboard.take();
        s.stop.take();
        s.info.state = "reconnecting".into();
        let ticket = self.resume.as_mut()?;
        ticket.expires_at = Some(Instant::now() + GRACE);
        let (ended, waiting) = oneshot::channel();
        ticket.ended = Some(ended);
        let mut slot = ticket.slot()?;
        slot.ended = Some(waiting);
        Some((slot, s.info.clone()))
    }

    pub(crate) fn expire_slot(&mut self, slot: &ResumeSlot) -> Option<SessionInfoDto> {
        let ticket = self.resume.as_ref()?;
        if !Arc::ptr_eq(&ticket.marker, &slot.marker) || Instant::now() < ticket.expires_at? {
            return None;
        }
        let mut info = self.host_session()?.clone();
        if info.state != "reconnecting" || info.session_id != slot.id {
            return None;
        }
        self.invalidate_resume(Ending::Unattended);
        info.state = "disconnected".into();
        Some(info)
    }

    // An active socket is never displaced by a second handshake. A different
    // node cannot learn that a ticket exists or consume another node's ticket.
    pub(crate) fn offer_resume(
        &self,
        peer: &VerifiedPeer,
        g: u64,
        negotiated: bool,
    ) -> R<Option<ResumeSlot>> {
        if self.disarming() {
            return Err("Connection declined".into());
        }
        let Some(info) = self.host_session() else {
            return Ok(None);
        };
        let slot = self
            .resume
            .as_ref()
            .filter(|t| {
                negotiated
                    && t.valid_host(self, g)
                    && t.peer_matches(peer)
                    && info.state == "reconnecting"
                    && info.session_id == t.session_id
            })
            .and_then(ResumeTicket::slot)
            .filter(|slot| Instant::now() < slot.deadline)
            .ok_or("Host already connected")?;
        Ok(Some(slot))
    }

    // A fresh approval/PIN from the same peer can supersede a waiting ticket.
    // Refuse a stale handshake if a resume or a new connection won the race.
    // `None`: the waiting session has ended by itself, so its end is reported
    // and nothing is in the way of a new one.
    pub(crate) fn retire_waiting(
        &mut self,
        slot: &ResumeSlot,
        peer: &VerifiedPeer,
        generation: u64,
    ) -> R<Option<SessionInfoDto>> {
        if self.disarming() {
            return Err("Connection declined".into());
        }
        let Some(mut info) = self.host_session().cloned() else {
            return Ok(None);
        };
        // The deadline ends only the chance to resume. This sign-in stands alone.
        if !self.resume.as_ref().is_some_and(|t| {
            Arc::ptr_eq(&slot.marker, &t.marker)
                && t.valid_host(self, generation)
                && t.peer_matches(peer)
                && info.state == "reconnecting"
                && info.session_id == t.session_id
        }) {
            return Err("Host already connected".into());
        }
        // The caller reports the old session. Its PC stays in use.
        if let Some(ticket) = self.resume.as_mut() {
            ticket.ended = None;
        }
        self.invalidate_resume(Ending::Operator);
        info.state = "disconnected".into();
        Ok(Some(info))
    }

    // Only the handshake that actually claimed this slot can finish or replace
    // the waiting session. A stale handshake must not tear down its successor.
    pub(crate) fn consume_ticket(
        &mut self,
        slot: &ResumeSlot,
        peer: &VerifiedPeer,
        generation: u64,
        info: &SessionInfoDto,
        hello: &[Capability],
        token: Option<&str>,
    ) -> R<bool> {
        let ticket = self
            .resume
            .as_ref()
            .filter(|t| Arc::ptr_eq(&slot.marker, &t.marker))
            .ok_or("Resume attempt superseded")?;
        let supplied = Zeroizing::new(<[u8; 32]>::from(Sha256::digest(
            token.unwrap_or_default().as_bytes(),
        )));
        let accepted = !self.disarming()
            && crate::files::token_matches(&ticket.digest[..], &supplied[..])
            && ticket.expires_at.is_some_and(|t| Instant::now() < t)
            && ticket.valid_host(self, generation)
            && ticket.peer_matches(peer)
            && ticket.session_id == info.session_id
            // The caller settles on the stricter view. Control is never handed out here.
            && (!ticket.view_only || info.view_only)
            && self
                .incoming
                .as_ref()
                .is_some_and(|old| !old.devices.view_only() || info.view_only)
            && ticket.extensions == crate::transport::split_extensions(&info.capabilities)
            && ticket.capabilities == features(hello)
            && info.active_desktop == DesktopKind::Default
            && self.host_session().is_some_and(|old| {
                old.state == "reconnecting"
                    && old.session_id == info.session_id
                    && (!old.view_only || info.view_only)
                    && old.capabilities == info.capabilities
            })
            // Last: without an answer nobody is let in, but the ticket is not used up.
            && match self.incoming.as_ref() {
                Some(old) => {
                    crate::device_access::device_permission(&old.devices, peer).ok_or(DEVICES_BUSY)?
                }
                None => false,
            };
        // The ticket is spent, but the session still waits until it is replaced.
        let ended = self
            .resume
            .take()
            .and_then(|mut ticket| ticket.ended.take());
        if let Some(session) = self.incoming.as_mut() {
            session.resume_ended = ended;
        }
        Ok(accepted)
    }

    #[cfg(test)]
    pub(crate) fn replace_waiting(&mut self, session: Session, generation: u64, pin: u64) -> R<()> {
        self.replace_waiting_checked(session, generation, pin, || true)
    }

    pub(crate) fn replace_waiting_checked(
        &mut self,
        mut session: Session,
        generation: u64,
        pin: u64,
        check_policy: impl FnOnce() -> bool,
    ) -> R<()> {
        if self.shutting_down
            || self.disarming()
            || self.resume.is_some()
            || self.pin_generation != pin
            || self
                .host
                .as_ref()
                .is_none_or(|h| h.generation != generation)
            || self.host_session().is_none_or(|old| {
                old.state != "reconnecting" || old.session_id != session.info.session_id
            })
        {
            return Err("Session cancelled".into());
        }
        if !check_policy() {
            return Err("Connection declined".into());
        }
        if let Some(old) = self.incoming.as_mut() {
            // Move the guard with the waiting slot. Only its final owner restores originals.
            session.host_display = std::mem::take(&mut old.host_display);
            session.info.is_host = true;
            session.info.privacy_paused = old.info.privacy_paused;
            session.info.pause = old.info.pause;
            session.set_curtain_permission(self.prefs.allow_host_curtain);
            session.temporary = old.temporary.clone();
            session.devices = old.devices.clone();
        }
        self.incoming = Some(session);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailnet_desk_capture::{FrameSource, MockFrameSource};
    use tailnet_desk_service::{DeviceAttempt, DeviceSession};

    const CAPS: &[Capability] = &[Capability::ClipboardText, Capability::DirtyRectBgra];

    fn session(peer: &VerifiedPeer, id: String) -> Session {
        let monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();
        let mut info = crate::transport::info(
            id,
            peer,
            monitors,
            DesktopKind::Default,
            false,
            QualityProfile::Auto,
        )
        .unwrap();
        info.capabilities = vec![EXT_SESSION_RESUME.into()];
        let mut s = Session::new(info, Some(mpsc::channel(1).0), oneshot::channel().0);
        s.peer = Some(peer.clone());
        s.clipboard = Some(crate::clipboard::channel().0);
        s
    }

    fn fixture() -> (
        AppState,
        VerifiedPeer,
        SessionInfoDto,
        Zeroizing<String>,
        ResumeSlot,
    ) {
        let peer = VerifiedPeer {
            peer_id: "node".into(),
            host_name: "pc".into(),
            dns_name: "pc.office".into(),
            tailnet_name: "office".into(),
            tags: Vec::new(),
            tags_verified: true,
            tailscale_ip: Ipv4Addr::new(100, 65, 2, 3),
            verified_at_unix: now_unix().unwrap(),
            ttl_secs: 180,
        };
        let state = AppState::default();
        let g = state.begin_host(true).unwrap();
        assert_eq!(g, 1);
        state
            .lock()
            .unwrap()
            .commit_host(
                g,
                Host {
                    scope: Scope {
                        ip: Ipv4Addr::new(100, 65, 2, 2),
                        network: "office".into(),
                        self_peer_id: Some("local".into()),
                        name: "host".into(),
                    },
                    generation: g,
                    fingerprint: "f".repeat(64),
                    not_receiving: None,
                    _stop: oneshot::channel().0,
                },
            )
            .unwrap();
        let reservation = state.reserve().unwrap();
        let s = session(&peer, reservation.id.clone());
        let info = s.info.clone();
        reservation.activate_host(s, g, None).unwrap();
        let mut inner = state.lock().unwrap();
        let token = inner
            .issue_ticket(&info.session_id, g, Some(0), CAPS)
            .unwrap();
        assert!(inner.offer_resume(&peer, g, true).is_err());
        let (slot, waiting) = inner.wait_for_resume(&info.session_id, g).unwrap();
        assert_eq!(waiting.state, "reconnecting");
        let waiting = inner.incoming.as_ref().unwrap();
        assert!(waiting.sender.is_none() && waiting.clipboard.is_none() && waiting.stop.is_none());
        drop(inner);
        (state, peer, info, token, slot)
    }

    #[tokio::test(start_paused = true)]
    async fn peer_tag_policy_retires_waiting_and_spent_tickets_exactly_once() {
        let policy = tailnet_desk_protocol::PeerTagPolicy {
            network: "office".into(),
            dns_suffix: "office".into(),
            tags: vec!["tag:team".into()],
            ..Default::default()
        };
        for spent in [false, true] {
            let (state, peer, info, token, slot) = fixture();
            if spent {
                assert!(state
                    .lock()
                    .unwrap()
                    .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
                    .unwrap());
            }
            let ended = state.enforce_peer_tag_policy(&policy).unwrap().unwrap();
            assert_eq!(ended.session_id, slot.id);
            assert_eq!(ended.state, "disconnected");
            {
                let mut inner = state.lock().unwrap();
                assert!(inner.host_session().is_none() && inner.resume.is_none());
                assert!(inner
                    .replace_waiting(session(&peer, slot.id.clone()), 1, 0)
                    .is_err());
            }
            // The setting change already reports the end. Neither timer may repeat it.
            assert!(wait_ended(&state, slot).await.is_none());
        }
    }

    #[test]
    fn peer_tag_policy_reserves_grace_only_for_a_still_verified_peer() {
        let policy = tailnet_desk_protocol::PeerTagPolicy {
            network: "office".into(),
            dns_suffix: "office".into(),
            tags: vec!["tag:team".into()],
            ..Default::default()
        };
        let block_only = tailnet_desk_protocol::PeerTagPolicy {
            blocked_tags: vec!["tag:guest".into()],
            inactive_tags: policy.tags.clone(),
            ..policy.clone()
        };
        let unavailable = "Peer verification unavailable";
        for (reason, restricted, ttl, waits) in [
            ("Connection closed", true, 180, true),
            ("Connection closed", true, 0, false),
            (unavailable, true, 180, false),
            (unavailable, false, 180, true),
        ] {
            let (state, mut peer, info, token, slot) = fixture();
            let mut inner = state.lock().unwrap();
            assert!(inner
                .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
                .unwrap());
            peer.tags.clone_from(&policy.tags);
            peer.ttl_secs = ttl;
            inner
                .replace_waiting(session(&peer, slot.id.clone()), 1, 0)
                .unwrap();
            let _ticket = inner.issue_ticket(&slot.id, 1, None, CAPS).unwrap();
            let off = Default::default();
            let gate = if restricted { &policy } else { &off };
            let waiting = inner.wait_for_resume_checked(&slot.id, 1, gate, reason);
            assert_eq!(
                waiting.is_some(),
                waits,
                "{reason}, restricted={restricted}"
            );
            assert_eq!(inner.host_session().unwrap().state == "reconnecting", waits);
            if !restricted {
                drop(inner);
                // Block-only filtering must not mistake lookup failure for
                // a verified untagged socket during unrestricted grace.
                assert!(state
                    .enforce_peer_tag_policy(&block_only)
                    .unwrap()
                    .is_some());
            }
        }
    }

    #[test]
    fn peer_tag_policy_resume_does_not_cross_same_named_tailnets() {
        let (state, mut peer, _, _, _) = fixture();
        let inner = state.lock().unwrap();
        peer.dns_name = "renamed.OFFICE".into();
        assert!(inner.offer_resume(&peer, 1, true).unwrap().is_some());
        peer.dns_name = "renamed.foreign".into();
        assert!(inner.offer_resume(&peer, 1, true).is_err());
    }

    #[test]
    fn reconnect_moves_the_mode_guard_and_keeps_the_original_privacy_gate() {
        let (state, peer, info, token, slot) = fixture();
        let mut inner = state.lock().unwrap();
        let s = inner.incoming.as_mut().unwrap();
        s.change_privacy(true);
        let first = s.info.pause;
        assert!(first.is_some());
        let old = s.host_display.test_modes();
        assert!(inner
            .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
            .unwrap());
        inner
            .replace_waiting(session(&peer, slot.id.clone()), 1, 0)
            .unwrap();
        let s = inner.incoming.as_ref().unwrap();
        assert!(s.info.privacy_paused && s.info.is_host && !s.info.host_curtain_active);
        assert_eq!(s.info.pause, first);
        assert!(Arc::ptr_eq(&old, &s.host_display.test_modes()));
        assert!(!s.allows_input());
        let next = inner.issue_ticket(&slot.id, 1, Some(0), CAPS).unwrap();
        let (grace, waiting) = inner.wait_for_resume(&slot.id, 1).unwrap();
        assert!(waiting.privacy_paused && !waiting.host_curtain_active);
        assert!(inner
            .consume_ticket(&grace, &peer, 1, &info, CAPS, Some(&next))
            .unwrap());
        inner
            .replace_waiting(session(&peer, slot.id.clone()), 1, 0)
            .unwrap();
        let live = inner.incoming.as_mut().unwrap();
        assert!(live.info.privacy_paused && !live.host_display.permits(1));
        assert!(Arc::ptr_eq(&old, &live.host_display.test_modes()));
        // The number of the pause only goes up, also in the next session.
        live.change_privacy(false);
        live.change_privacy(true);
        let second = live.info.pause;
        assert!(second > first);
        drop(inner);
        state.disconnect_host().unwrap();
        assert!(old.ended());
        let mut inner = state.lock().unwrap();
        let mut next = session(&peer, "next".into());
        next.info.is_host = true;
        next.change_privacy(true);
        assert!(next.info.pause > second);
        inner.incoming = Some(next);
        drop(inner);
        // So what was asked for in a pause of the first session is void in the next one.
        for old in [first, second] {
            assert!(!crate::host::privacy::shows(&state, old).unwrap());
        }
    }

    // Drops the connection and recovers it the way `host::serve` does.
    fn reconnect(
        inner: &mut Inner,
        peer: &VerifiedPeer,
        id: &str,
        token: &str,
    ) -> Zeroizing<String> {
        let (slot, waiting) = inner.wait_for_resume(id, 1).unwrap();
        let (view_only, cap) = slot.restored_view();
        assert_eq!(view_only, waiting.view_only);
        let mut next = session(peer, slot.id.clone());
        next.info.view_only = view_only;
        next.host_auth_mode = Some(slot.auth_mode);
        next.host_view_only_cap = cap;
        assert!(inner
            .consume_ticket(&slot, peer, 1, &next.info, CAPS, Some(token))
            .unwrap());
        inner.replace_waiting(next, 1, 0).unwrap();
        inner.issue_ticket(id, 1, Some(0), CAPS).unwrap()
    }

    fn one_time_code(view_only: bool) -> (AppState, VerifiedPeer, String, Zeroizing<String>) {
        let (state, peer, info, token, slot) = fixture();
        let mut inner = state.lock().unwrap();
        assert!(inner
            .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
            .unwrap());
        let mut first = session(&peer, slot.id.clone());
        first.host_auth_mode = Some(AuthMode::OneTimeCode);
        first.info.view_only = view_only;
        first.host_view_only_cap = view_only;
        inner.replace_waiting(first, 1, 0).unwrap();
        let token = inner.issue_ticket(&slot.id, 1, Some(0), CAPS).unwrap();
        drop(inner);
        (state, peer, slot.id, token)
    }

    #[test]
    fn a_view_change_that_was_lost_with_the_connection_does_not_end_the_session() {
        // What the viewer asks for, and what this host last knew.
        for (asked, known) in [(false, false), (true, false), (true, true), (false, true)] {
            // Every way to sign in, not only a one-time code.
            for mode in [AuthMode::UnattendedPin, AuthMode::OneTimeCode] {
                let (state, peer, id, _) = one_time_code(false);
                let mut inner = state.lock().unwrap();
                inner.incoming.as_mut().unwrap().host_auth_mode = Some(mode);
                let token = inner.issue_ticket(&id, 1, Some(0), CAPS).unwrap();
                let change = inner.update_host_view_only(&id, known, || false);
                assert!(change.unwrap().is_some());
                let (slot, mut info) = inner.wait_for_resume(&id, 1).unwrap();
                info.view_only = asked || slot.restored_view().0;
                assert_eq!(info.view_only, asked || known);
                assert!(!slot.restored_view().1);
                assert!(inner
                    .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
                    .unwrap());
            }
        }
        // Control is not handed out, even if a caller forgets the stricter view.
        let (state, peer, id, token) = one_time_code(false);
        let mut inner = state.lock().unwrap();
        let change = inner.update_host_view_only(&id, true, || false);
        assert!(change.unwrap().is_some());
        let (slot, mut info) = inner.wait_for_resume(&id, 1).unwrap();
        info.view_only = false;
        assert!(!inner
            .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
            .unwrap());
    }

    #[test]
    fn self_chosen_view_only_can_be_lifted_after_a_one_time_code_reconnect() {
        let (state, peer, id, mut token) = one_time_code(false);
        let mut inner = state.lock().unwrap();
        for _ in 0..3 {
            inner
                .update_host_view_only(&id, true, || false)
                .unwrap()
                .unwrap();
            // The chosen view survives repeated reconnects without becoming a limit.
            for _ in 0..3 {
                token = reconnect(&mut inner, &peer, &id, &token);
                let live = inner.incoming.as_ref().unwrap();
                assert!(live.info.view_only && !live.host_view_only_cap);
            }
            // The owner's live rule still wins.
            assert!(inner
                .update_host_view_only(&id, false, || true)
                .unwrap()
                .is_none());
            let info = inner
                .update_host_view_only(&id, false, || false)
                .unwrap()
                .expect("control was granted by the code");
            assert!(!info.view_only);
            token = reconnect(&mut inner, &peer, &id, &token);
            assert!(!inner.incoming.as_ref().unwrap().info.view_only);
        }
    }

    #[test]
    fn view_only_one_time_code_never_gains_control_by_reconnecting() {
        let (state, peer, id, mut token) = one_time_code(true);
        let mut inner = state.lock().unwrap();
        for _ in 0..4 {
            assert!(inner
                .update_host_view_only(&id, false, || false)
                .unwrap()
                .is_none());
            // Asking for the view it already has must not turn the limit into a choice.
            inner
                .update_host_view_only(&id, true, || false)
                .unwrap()
                .unwrap();
            token = reconnect(&mut inner, &peer, &id, &token);
            let live = inner.incoming.as_ref().unwrap();
            assert!(live.info.view_only && live.host_view_only_cap);
        }
    }

    #[test]
    fn fixed_base64url_has_no_padding() {
        let raw = std::array::from_fn(|i| i as u8);
        assert_eq!(
            encode_ticket(&raw).as_str(),
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
        );
        assert_eq!(
            encode_ticket(&[255; 32]).as_str(),
            format!("{}8", "_".repeat(42))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ticket_rotates_and_old_timer_cannot_retire_new_transport() {
        let (state, peer, info, token, old) = fixture();
        tokio::time::advance(Duration::from_secs(2)).await;
        let (current, next) = {
            let mut s = state.lock().unwrap();
            let attempt = s.offer_resume(&peer, 1, true).unwrap().unwrap();
            assert!(s
                .consume_ticket(&attempt, &peer, 1, &info, CAPS, Some(&token))
                .unwrap());
            assert!(s
                .consume_ticket(&old, &peer, 1, &info, CAPS, Some(&token))
                .is_err());
            s.replace_waiting(session(&peer, old.id.clone()), 1, 0)
                .unwrap();
            let next = s.issue_ticket(&old.id, 1, Some(0), CAPS).unwrap();
            assert!(token.as_str() != next.as_str());
            let (current, _) = s.wait_for_resume(&old.id, 1).unwrap();
            (current, next)
        };
        tokio::time::advance(Duration::from_secs(29)).await;
        let mut s = state.lock().unwrap();
        assert!(s.expire_slot(&old).is_none());
        assert!(s
            .consume_ticket(&old, &peer, 1, &info, CAPS, Some(&token))
            .is_err());
        assert!(s
            .consume_ticket(&current, &peer, 1, &info, CAPS, Some(&next))
            .unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_session_that_ends_early_is_still_reported() {
        type Stop = fn(&AppState);
        let ends: [(Stop, Ending); 5] = [
            (|s| assert!(s.begin_stop().unwrap().1), Ending::Operator),
            (
                |s| assert!(s.begin_pin(false).unwrap() > 0),
                Ending::Operator,
            ),
            (
                |s| s.lock().unwrap().unattended_policy_changed(),
                Ending::Operator,
            ),
            (|s| s.lock().unwrap().reconcile(None), Ending::Unattended),
            (|_| {}, Ending::Unattended),
        ];
        for (stop, ending) in ends {
            let (state, _, info, _, slot) = fixture();
            stop(&state);
            let ended = wait_ended(&state, slot).await.expect("reported");
            assert_eq!(ended.info.session_id, info.session_id);
            assert_eq!(ended.info.state, "disconnected");
            assert!(ended.ending == ending);
            assert!(state.lock().unwrap().host_session().is_none());
        }
        // The same while its viewer is signing in again, even past the deadline.
        for late in [false, true] {
            let (state, peer, info, token, slot) = fixture();
            assert!(state
                .lock()
                .unwrap()
                .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
                .unwrap());
            let waiting = tokio::spawn({
                let state = state.clone();
                async move { wait_ended(&state, slot).await }
            });
            if late {
                tokio::time::sleep(GRACE * 2).await;
            }
            state.lock().unwrap().reconcile(None);
            let ended = waiting.await.unwrap().expect("reported");
            assert_eq!(ended.info.session_id, info.session_id);
            assert!(ended.ending == Ending::Unattended);
        }
        // Whoever takes the session over reports it instead.
        let (state, peer, info, token, slot) = fixture();
        {
            let mut inner = state.lock().unwrap();
            assert!(inner
                .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
                .unwrap());
            inner
                .replace_waiting(session(&peer, slot.id.clone()), 1, 0)
                .unwrap();
        }
        assert!(wait_ended(&state, slot).await.is_none());
        let (state, peer, _, _, slot) = fixture();
        state
            .lock()
            .unwrap()
            .retire_waiting(&slot, &peer, 1)
            .unwrap();
        assert!(wait_ended(&state, slot).await.is_none());
    }

    #[test]
    fn renaming_the_pc_keeps_hosting_and_the_pin() {
        let (state, ..) = fixture();
        let mut inner = state.lock().unwrap();
        let mut scope = inner.host.as_ref().unwrap().scope.clone();
        let pin = tailnet_desk_tailnet::PinCredential::from_pin("806413").unwrap();
        inner.credential = Some((scope.clone(), Arc::new(pin)));
        scope.name = "renamed".into();
        inner.reconcile(Some(&scope));
        assert!(inner.host.is_some() && inner.credential.is_some());
        scope.self_peer_id = Some("another node".into());
        inner.reconcile(Some(&scope));
        assert!(inner.host.is_none() && inner.credential.is_none());
    }

    #[test]
    fn only_matching_peer_can_replace_a_waiting_ticket() {
        let (state, peer, _, _, slot) = fixture();
        let mut other = peer.clone();
        other.peer_id.push('2');
        let mut s = state.lock().unwrap();
        assert!(s.retire_waiting(&slot, &other, 1).is_err());
        assert!(s.retire_waiting(&slot, &peer, 2).is_err());
        let retired = s.retire_waiting(&slot, &peer, 1).unwrap().unwrap();
        assert_eq!(retired.state, "disconnected");
        assert!(s.resume.is_none() && s.host_session().is_none());
        assert!(s.retire_waiting(&slot, &peer, 1).unwrap().is_none());
    }

    #[test]
    fn another_pc_cannot_slip_in_while_a_waiting_session_is_replaced() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for _ in 0..200 {
            let (state, peer, _, _, slot) = fixture();
            let stop = AtomicBool::new(false);
            std::thread::scope(|threads| {
                let rival = threads.spawn(|| {
                    while !stop.load(Ordering::Acquire) {
                        if let Ok(won) = state.reserve() {
                            return Some(won);
                        }
                    }
                    None
                });
                let taken = state.take_over_waiting(&slot, &peer, 1, || true);
                stop.store(true, Ordering::Release);
                let (retired, reservation) = taken.expect("the approved sign-in gets the slot");
                assert!(retired.is_some());
                assert!(rival.join().unwrap().is_none());
                drop(reservation);
            });
            assert!(state.reserve().is_ok());
        }
        // Without a free slot the waiting session stays as it was.
        let (state, peer, _, _, slot) = fixture();
        state.lock().unwrap().attempt = Some("rival".into());
        let refused = state.take_over_waiting(&slot, &peer, 1, || true).err();
        assert_eq!(refused.as_deref(), Some("Session busy"));
        assert!(state.lock().unwrap().host_session().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_sign_in_approved_after_the_grace_time_still_gets_a_session() {
        // The waiting session may be gone already, or only be about to go.
        for reported in [true, false] {
            let (state, peer, _, _, slot) = fixture();
            let (other, ..) = fixture();
            tokio::time::advance(GRACE + Duration::from_secs(1)).await;
            if reported {
                assert!(state.lock().unwrap().expire_slot(&slot).is_some());
            }
            let retired = state.lock().unwrap().retire_waiting(&slot, &peer, 1);
            assert_eq!(retired.unwrap().is_some(), !reported);
            assert!(state.reserve().is_ok());
            // Another session is never displaced, not even one that waits itself.
            let foreign = other.lock().unwrap().retire_waiting(&slot, &peer, 1);
            assert_eq!(foreign.err().as_deref(), Some("Host already connected"));
            assert!(other.lock().unwrap().host_session().is_some());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_disconnected_waiting_session_does_not_come_back_on_its_own() {
        let dir = std::env::temp_dir().join(format!("td-take-over-{}", random_id()));
        let store = tailnet_desk_service::HostStore::for_dir(dir.clone(), false);
        for (disconnected, automatic) in [(true, true), (true, false), (false, true)] {
            let (state, peer, info, _, slot) = fixture();
            let name = if automatic {
                tailnet_desk_service::reconnect_client_name(&info.session_id)
            } else {
                "TailnetDesk".into()
            };
            let permitted = || store.permits_reconnect(&name, now_unix().unwrap());
            // The handshake passed its first check, and is now verifying a credential.
            assert!(permitted());
            if disconnected {
                state.disconnect_host_recorded(Some(&store)).unwrap();
            } else {
                tokio::time::advance(GRACE + Duration::from_secs(1)).await;
                assert!(state.lock().unwrap().expire_slot(&slot).is_some());
            }
            let taken = state.take_over_waiting(&slot, &peer, 1, permitted);
            if disconnected && automatic {
                assert_eq!(taken.err().as_deref(), Some("Connection declined"));
                assert!(state.reserve().is_ok());
            } else {
                assert!(taken.unwrap().0.is_none());
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn remember(store: &tailnet_desk_service::HostStore, viewer: &str) -> DeviceSession {
        remember_at(store, viewer, now_unix().unwrap())
    }

    fn remember_at(
        store: &tailnet_desk_service::HostStore,
        viewer: &str,
        now: u64,
    ) -> DeviceSession {
        // The same names as in `fixture`.
        let peer = VerifiedPeer {
            peer_id: viewer.into(),
            tailnet_name: "office".into(),
            verified_at_unix: now,
            ..crate::transport::test_peer()
        };
        let devices = DeviceSession::default();
        let print = "f".repeat(64);
        DeviceAttempt::prepare(store.clone(), &peer, Some("local"), &print, false, now)
            .unwrap()
            .offer(now)
            .unwrap()
            .accept(&devices, [1; 32], now)
            .unwrap();
        devices
    }

    #[test]
    fn revoking_a_device_ends_only_the_session_that_rests_on_it() {
        use crate::device_access::end_revoked_session;
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Change {
            Off,
            ThisDevice,
            OtherDevice,
        }
        let cases = [Change::Off, Change::ThisDevice, Change::OtherDevice]
            .into_iter()
            .flat_map(|c| [(c, true, true), (c, true, false), (c, false, true)]);
        for (change, remembered, waiting) in cases {
            let dir = std::env::temp_dir().join(format!("td-revoke-{}", random_id()));
            let store = tailnet_desk_service::HostStore::for_dir(dir.clone(), false);
            store.set_remember_policy(true).unwrap();
            let devices = remember(&store, "node");
            let id = |store: &tailnet_desk_service::HostStore| {
                let listed = store.device_access(now_unix().unwrap()).unwrap().devices;
                listed.last().unwrap().id.clone()
            };
            let this = id(&store);
            remember(&store, "another");
            let other = id(&store);

            let (state, peer, info, token, slot) = fixture();
            {
                let mut inner = state.lock().unwrap();
                if !waiting {
                    assert!(inner
                        .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
                        .unwrap());
                    inner
                        .replace_waiting(session(&peer, slot.id.clone()), 1, 0)
                        .unwrap();
                    inner.issue_ticket(&slot.id, 1, Some(0), CAPS).unwrap();
                }
                if remembered {
                    inner.incoming.as_mut().unwrap().devices = devices;
                }
            }
            match change {
                Change::Off => store.set_remember_policy(false).unwrap(),
                Change::ThisDevice => store.revoke_remembered_device(&this).unwrap(),
                Change::OtherDevice => store.revoke_remembered_device(&other).unwrap(),
            }
            let ended = end_revoked_session(&state, &store).unwrap();
            let ends = remembered && change != Change::OtherDevice;
            let case = (change, remembered, waiting);
            assert_eq!(ended.is_some(), ends, "{case:?}");
            let inner = state.lock().unwrap();
            assert_eq!(inner.incoming.is_none(), ends, "{case:?}");
            assert_eq!(inner.resume.is_none(), ends, "{case:?}");
            // The viewer must not come back on its own either.
            let retry = tailnet_desk_service::reconnect_client_name(&info.session_id);
            let now = now_unix().unwrap();
            assert_eq!(store.permits_reconnect(&retry, now), !ends, "{case:?}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn peer_tag_policy_rechecks_the_new_socket_not_the_enrollment_tags_on_resume() {
        let dir = std::env::temp_dir().join(format!("td-resume-tags-{}", random_id()));
        let store = tailnet_desk_service::HostStore::for_dir(dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        let devices = remember(&store, "node");
        let mut policy = tailnet_desk_protocol::PeerTagPolicy {
            network: "office".into(),
            dns_suffix: "office".into(),
            tags: vec!["tag:team".into()],
            blocked_tags: vec!["tag:guest".into()],
            ..Default::default()
        };
        let resume = |tags: &[&str], verified| {
            let (state, mut peer, info, token, slot) = fixture();
            peer.tags = tags.iter().map(|tag| (*tag).to_owned()).collect();
            peer.tags_verified = verified;
            let mut inner = state.lock().unwrap();
            inner.incoming.as_mut().unwrap().devices = devices.clone();
            inner
                .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
                .unwrap()
        };
        store.change_peer_tag_policy(&policy).unwrap();
        assert!(!resume(&[], true));
        assert!(resume(&["tag:team"], true));
        assert!(!resume(&["tag:guest", "tag:team"], true));
        policy.inactive_tags.clone_from(&policy.tags);
        store.change_peer_tag_policy(&policy).unwrap();
        assert!(resume(&[], true));
        assert!(!resume(&[], false));
        assert!(!resume(&["tag:guest"], true));
        policy.inactive_tags.push("tag:guest".into());
        store.change_peer_tag_policy(&policy).unwrap();
        assert!(resume(&["tag:guest"], true));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_busy_device_list_does_not_end_a_session_whose_device_may_stay() {
        use crate::device_access::end_revoked_session;
        let dir = std::env::temp_dir().join(format!("td-busy-{}", random_id()));
        let store = tailnet_desk_service::HostStore::for_dir(dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        let devices = remember(&store, "node");
        remember(&store, "another");
        let (state, ..) = fixture();
        state.lock().unwrap().incoming.as_mut().unwrap().devices = devices;
        let busy = || {
            let lock = std::fs::File::open(dir.join("remembered-host.lock")).unwrap();
            lock.try_lock().unwrap();
            lock
        };
        let lock = busy();
        assert!(end_revoked_session(&state, &store).is_err());
        assert!(state.lock().unwrap().incoming.is_some());
        drop(lock);
        assert!(end_revoked_session(&state, &store).unwrap().is_none());

        // This device is really gone, which shows as soon as the list is free.
        let now = now_unix().unwrap();
        let revoked = store.revoke_remembered_for_peer_with_retry("office", "node");
        assert_eq!(revoked.unwrap(), 1);
        assert_eq!(store.device_access(now).unwrap().devices.len(), 1);
        let lock = busy();
        assert!(end_revoked_session(&state, &store).is_err());
        drop(lock);
        assert!(end_revoked_session(&state, &store).unwrap().is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_grant_that_ran_out_during_the_session_is_not_taken_for_a_revoked_one() {
        use crate::device_access::end_revoked_session;
        let dir = std::env::temp_dir().join(format!("td-lapsed-{}", random_id()));
        let store = tailnet_desk_service::HostStore::for_dir(dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        let now = now_unix().unwrap();
        let day = tailnet_desk_protocol::DEVICE_GRANT_TTL_SECS;
        let devices = remember_at(&store, "node", now - day - 60);
        let peer = VerifiedPeer {
            verified_at_unix: now,
            ..crate::transport::test_peer()
        };
        assert!(!devices.permits_resume_for(&peer, now));
        let (state, ..) = fixture();
        state.lock().unwrap().incoming.as_mut().unwrap().devices = devices;
        assert!(end_revoked_session(&state, &store).unwrap().is_none());
        store.set_remember_policy(false).unwrap();
        assert!(end_revoked_session(&state, &store).unwrap().is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_device_revoked_after_it_signed_in_opens_no_session() {
        use crate::device_access::device_permitted;
        let dir = std::env::temp_dir().join(format!("td-revoked-{}", random_id()));
        let store = tailnet_desk_service::HostStore::for_dir(dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        let devices = remember(&store, "node");
        let peer = crate::transport::test_peer();
        // A list that is busy for a moment does not refuse a valid device.
        let busy = || {
            let lock = std::fs::File::open(dir.join("remembered-host.lock")).unwrap();
            lock.try_lock().unwrap();
            assert!(!devices.permits_resume_for(&peer, now_unix().unwrap()));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                drop(lock);
                Instant::now()
            })
        };
        // On a busy PC the list can stay taken for longer than anybody waits for it.
        loop {
            let (release, asked) = (busy(), Instant::now());
            let permitted = device_permitted(&devices, &peer);
            let released = release.join().unwrap();
            if permitted {
                break;
            }
            assert!(released - asked > Duration::from_millis(45), "refused");
        }

        store.set_remember_policy(false).unwrap();
        for (devices, opens) in [(devices, false), (DeviceSession::default(), true)] {
            let (state, peer, _, _, slot) = fixture();
            let (_, reservation) = state.take_over_waiting(&slot, &peer, 1, || true).unwrap();
            let mut next = session(&peer, reservation.id.clone());
            next.devices = devices.clone();
            let opened = reservation
                .activate_host_checked(next, 1, None, || device_permitted(&devices, &peer));
            assert_eq!(opened.is_ok(), opens);
            assert_eq!(state.lock().unwrap().incoming.is_some(), opens);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_busy_device_list_does_not_use_up_the_ticket() {
        let dir = std::env::temp_dir().join(format!("td-resume-busy-{}", random_id()));
        let store = tailnet_desk_service::HostStore::for_dir(dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        let devices = remember(&store, "node");
        let busy = || {
            let lock = std::fs::File::open(dir.join("remembered-host.lock")).unwrap();
            lock.try_lock().unwrap();
            lock
        };
        let waiting = || {
            let (state, peer, info, token, slot) = fixture();
            state.lock().unwrap().incoming.as_mut().unwrap().devices = devices.clone();
            (state, peer, info, token, slot)
        };
        let resume = async |(state, peer, info, _, slot): &(_, _, _, _, _), token: &str| {
            let state: &AppState = state;
            retry_busy_devices(|| {
                let mut inner = state.lock()?;
                inner.consume_ticket(slot, peer, 1, info, CAPS, Some(token))
            })
            .await
        };

        let host = waiting();
        let lock = busy();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(lock);
        });
        assert_eq!(resume(&host, &host.3).await, Ok(true));
        release.join().unwrap();

        // A list that stays busy lets nobody in, and the next attempt can still succeed.
        let host = waiting();
        let lock = busy();
        assert_eq!(resume(&host, &host.3).await, Err(DEVICES_BUSY.into()));
        drop(lock);
        assert_eq!(resume(&host, &host.3).await, Ok(true));

        // A wrong ticket has only one try, whatever the list does.
        let host = waiting();
        let lock = busy();
        assert_eq!(resume(&host, "wrong").await, Ok(false));
        drop(lock);
        assert!(resume(&host, &host.3).await.is_err());

        // A list that can be read and does not name the device is an answer.
        let host = waiting();
        store.set_remember_policy(false).unwrap();
        assert_eq!(resume(&host, &host.3).await, Ok(false));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_policy_change_spares_an_approved_sign_in_and_stops_every_other_one() {
        use AuthMode::{HostApprovalPopup, OneTimeCode, RememberedDevice, TotpOnly, UnattendedPin};
        for mode in [
            HostApprovalPopup,
            UnattendedPin,
            TotpOnly,
            OneTimeCode,
            RememberedDevice,
        ] {
            let (state, peer, _, _, slot) = fixture();
            let seen = state.lock().unwrap().pin_generation;
            // This is what the sign-in rests on, before and after its secret is verified.
            let original = crate::host::sign_in_settings(&state, 1, seen).unwrap();
            let holds = |generation| {
                let original = original.as_ref();
                crate::host::sign_in_settings_hold(&state, generation, seen, original).unwrap()
            };
            assert_eq!(holds(1), (true, true));
            assert_eq!(holds(2), (false, true));
            let (_, reservation) = state.take_over_waiting(&slot, &peer, 1, || true).unwrap();
            // The owner changes the PIN or OTP settings while this sign-in is under way.
            state.begin_pin(true).unwrap();
            assert_eq!(holds(1), (true, false));
            // One that comes only now stops before a one-time code is used up.
            assert!(crate::host::sign_in_settings(&state, 1, seen).is_err());
            let mut next = session(&peer, reservation.id.clone());
            next.host_auth_mode = Some(mode);
            let id = reservation.id.clone();
            let opened =
                crate::host::open_session(&state, Some(reservation), next, 1, seen, || true);
            assert_eq!(opened.is_ok(), mode == HostApprovalPopup, "{mode:?}");
            assert_eq!(state.info(&id).unwrap().is_some(), opened.is_ok());
            let policy = opened.unwrap_or(Some(seen));
            let mut inner = state.lock().unwrap();
            let ticket = inner.issue_ticket(&id, 1, policy, CAPS);
            assert_eq!(ticket.is_ok(), mode == HostApprovalPopup, "{mode:?}");
            if ticket.is_ok() {
                assert!(inner.wait_for_resume(&id, 1).is_some());
                // The next change ends the chance to resume, as for any session.
                inner.unattended_policy_changed();
                assert!(inner.resume.is_none() && inner.host_session().is_none());
            }
        }
    }

    #[test]
    fn peer_binding_and_failed_attempt_burn() {
        let (state, peer, info, token, slot) = fixture();
        let mut s = state.lock().unwrap();
        let mut other = peer.clone();
        other.peer_id.push('2');
        assert!(s.offer_resume(&other, 1, true).is_err());
        other = peer.clone();
        other.tailscale_ip = Ipv4Addr::new(100, 65, 2, 4);
        assert!(s.offer_resume(&other, 1, true).is_err());
        other = peer.clone();
        other.tailnet_name.push('2');
        assert!(s.offer_resume(&other, 1, true).is_err());
        assert!(s.offer_resume(&peer, 1, false).is_err());
        assert!(s.offer_resume(&peer, 2, true).is_err());
        assert!(!s
            .consume_ticket(&slot, &peer, 1, &info, CAPS, Some("wrong"))
            .unwrap());
        assert!(s
            .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
            .is_err());
    }

    #[test]
    fn changed_binding_or_pin_rejects_a_valid_token() {
        for change in 0..7 {
            let (state, mut peer, mut info, token, slot) = fixture();
            let mut caps = CAPS;
            match change {
                0 => peer.peer_id.push('x'),
                // The viewer asks for control of a session that was only viewing.
                1 => state.lock().unwrap().resume.as_mut().unwrap().view_only = true,
                2 => info.capabilities.clear(),
                3 => caps = &[],
                4 => info.session_id.push('x'),
                5 => info.capabilities.push("unknown".into()),
                _ => {
                    state.begin_pin(false).unwrap();
                }
            }
            let mut s = state.lock().unwrap();
            assert!(!s
                .consume_ticket(&slot, &peer, 1, &info, caps, Some(&token))
                .unwrap_or(false));
            assert!(s.resume.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn expired_and_explicitly_ended_slots_cannot_be_reused() {
        let (state, peer, info, token, slot) = fixture();
        let (timer_state, _, _, _, timer) = fixture();
        let (cancelled, _, _, _, closed) = fixture();
        cancelled.disconnect(Some(&closed.id)).unwrap();
        assert!(cancelled.lock().unwrap().resume.is_none());
        tokio::time::advance(Duration::from_secs(31)).await;
        assert_eq!(
            timer_state
                .lock()
                .unwrap()
                .expire_slot(&timer)
                .unwrap()
                .state,
            "disconnected"
        );
        assert!(timer_state.reserve().is_ok());
        let mut s = state.lock().unwrap();
        assert!(s.offer_resume(&peer, 1, true).is_err());
        assert!(!s
            .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
            .unwrap());
    }

    #[test]
    fn disarm_deadline_blocks_wait_offer_consume_and_replace_waiting() {
        // 1) Past disarm deadline refuses entering resume grace on disconnect.
        let peer = VerifiedPeer {
            peer_id: "node".into(),
            host_name: "pc".into(),
            dns_name: "pc.office".into(),
            tailnet_name: "office".into(),
            tags: Vec::new(),
            tags_verified: true,
            tailscale_ip: Ipv4Addr::new(100, 65, 2, 3),
            verified_at_unix: now_unix().unwrap(),
            ttl_secs: 180,
        };
        let state = AppState::default();
        let g = state.begin_host(true).unwrap();
        state
            .lock()
            .unwrap()
            .commit_host(
                g,
                Host {
                    scope: Scope {
                        ip: Ipv4Addr::new(100, 65, 2, 2),
                        network: "office".into(),
                        self_peer_id: Some("local".into()),
                        name: "host".into(),
                    },
                    generation: g,
                    fingerprint: "f".repeat(64),
                    not_receiving: None,
                    _stop: oneshot::channel().0,
                },
            )
            .unwrap();
        // Idle offer_resume declines immediately once disarm deadline has elapsed.
        {
            let mut inner = state.lock().unwrap();
            inner.local_security.host_disarm_at_unix = Some(1);
            assert_eq!(
                inner.offer_resume(&peer, g, true).err().as_deref(),
                Some("Connection declined")
            );
            inner.local_security.host_disarm_at_unix = Some(u64::MAX);
            assert!(inner.offer_resume(&peer, g, true).unwrap().is_none());
        }
        let reservation = state.reserve().unwrap();
        let s = session(&peer, reservation.id.clone());
        let info = s.info.clone();
        reservation.activate_host(s, g, None).unwrap();
        {
            let mut inner = state.lock().unwrap();
            let _token = inner
                .issue_ticket(&info.session_id, g, Some(0), CAPS)
                .unwrap();
            inner.local_security.host_disarm_at_unix = Some(1);
            assert!(inner.wait_for_resume(&info.session_id, g).is_none());
        }

        // 2) Already reconnecting before deadline: once deadline arrives,
        // offer_resume and consume_ticket reject immediately and burn the ticket.
        let (state, peer, info, token, slot) = fixture();
        {
            let mut inner = state.lock().unwrap();
            inner.local_security.host_disarm_at_unix = Some(1);
            assert_eq!(
                inner.offer_resume(&peer, 1, true).err().as_deref(),
                Some("Connection declined")
            );
            assert!(!inner
                .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
                .unwrap());
            assert!(inner.resume.is_none());
        }

        // 3) Deadline arrives after consume_ticket but before replace_waiting_checked.
        let (state, peer, info, token, slot) = fixture();
        {
            let mut inner = state.lock().unwrap();
            assert!(inner
                .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
                .unwrap());
            inner.local_security.host_disarm_at_unix = Some(1);
            assert_eq!(
                inner
                    .replace_waiting_checked(session(&peer, slot.id.clone()), 1, 0, || true)
                    .unwrap_err(),
                "Session cancelled"
            );
        }
    }
}
