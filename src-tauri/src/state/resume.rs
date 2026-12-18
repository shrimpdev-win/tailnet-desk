//! One live ticket per host session. Handshakes and timers hold an identity
//! marker, never a copy of the digest or the token.
use super::*;
use sha2::{Digest, Sha256};
use tailnet_desk_protocol::{Capability, EXT_SESSION_RESUME};

const GRACE: Duration = Duration::from_secs(30);

pub(crate) struct ResumeTicket {
    digest: Zeroizing<[u8; 32]>,
    marker: Arc<()>,
    peer_id: String,
    tailnet_name: String,
    peer_ip: Ipv4Addr,
    host_generation: u64,
    pin_generation: u64,
    session_id: String,
    view_only: bool,
    extensions: (Vec<String>, Vec<String>),
    capabilities: Vec<Capability>,
    expires_at: Option<Instant>,
}

pub(crate) struct ResumeSlot {
    marker: Arc<()>,
    pub id: String,
    pub deadline: Instant,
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
    fn peer_matches(&self, peer: &VerifiedPeer) -> bool {
        self.peer_id == peer.peer_id
            && self.tailnet_name == peer.tailnet_name
            && self.peer_ip == peer.tailscale_ip
    }

    fn valid_host(&self, state: &Inner, generation: u64) -> bool {
        !state.shutting_down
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
            deadline: self.expires_at?,
        })
    }
}

impl Inner {
    pub(crate) fn issue_ticket(
        &mut self,
        id: &str,
        host_generation: u64,
        pin_generation: u64,
        hello: &[Capability],
    ) -> R<Zeroizing<String>> {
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
            host_generation,
            pin_generation,
            session_id: id.to_owned(),
            view_only: session.info.view_only,
            extensions: crate::transport::split_extensions(&session.info.capabilities),
            capabilities: features(hello),
            expires_at: None,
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

    pub(crate) fn wait_for_resume(
        &mut self,
        id: &str,
        generation: u64,
    ) -> Option<(ResumeSlot, SessionInfoDto)> {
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
        Some((ticket.slot()?, s.info.clone()))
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
        self.invalidate_resume();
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
    pub(crate) fn retire_waiting(
        &mut self,
        slot: &ResumeSlot,
        peer: &VerifiedPeer,
        generation: u64,
    ) -> R<SessionInfoDto> {
        let current = self
            .offer_resume(peer, generation, true)?
            .ok_or("Session ended")?;
        if !Arc::ptr_eq(&slot.marker, &current.marker) {
            return Err("Resume attempt superseded".into());
        }
        let mut info = self.host_session().ok_or("Session ended")?.clone();
        self.invalidate_resume();
        info.state = "disconnected".into();
        Ok(info)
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
            .take_if(|t| Arc::ptr_eq(&slot.marker, &t.marker))
            .ok_or("Resume attempt superseded")?;
        let supplied = Zeroizing::new(<[u8; 32]>::from(Sha256::digest(
            token.unwrap_or_default().as_bytes(),
        )));
        Ok(
            crate::files::token_matches(&ticket.digest[..], &supplied[..])
                && ticket.expires_at.is_some_and(|t| Instant::now() < t)
                && ticket.valid_host(self, generation)
                && ticket.peer_matches(peer)
                && ticket.session_id == info.session_id
                && ticket.view_only == info.view_only
                && self.incoming.as_ref().is_some_and(|old| {
                    (!old.devices.view_only() || info.view_only)
                        && now_unix().is_ok_and(|now| old.devices.permits_resume(now))
                })
                && ticket.extensions == crate::transport::split_extensions(&info.capabilities)
                && ticket.capabilities == features(hello)
                && info.active_desktop == DesktopKind::Default
                && self.host_session().is_some_and(|old| {
                    old.state == "reconnecting"
                        && old.session_id == info.session_id
                        && old.view_only == info.view_only
                        && old.capabilities == info.capabilities
                }),
        )
    }

    pub(crate) fn replace_waiting(
        &mut self,
        mut session: Session,
        generation: u64,
        pin: u64,
    ) -> R<()> {
        if self.shutting_down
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
        if let Some(old) = self.incoming.as_mut() {
            // Move the guard with the waiting slot. Only its final owner restores originals.
            session.host_display = std::mem::take(&mut old.host_display);
            session.info.is_host = true;
            session.info.privacy_paused = old.info.privacy_paused;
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
                    _stop: oneshot::channel().0,
                },
            )
            .unwrap();
        let reservation = state.reserve().unwrap();
        let s = session(&peer, reservation.id.clone());
        let info = s.info.clone();
        reservation.activate_host(s, g, None).unwrap();
        let mut inner = state.lock().unwrap();
        let token = inner.issue_ticket(&info.session_id, g, 0, CAPS).unwrap();
        assert!(inner.offer_resume(&peer, g, true).is_err());
        let (slot, waiting) = inner.wait_for_resume(&info.session_id, g).unwrap();
        assert_eq!(waiting.state, "reconnecting");
        let waiting = inner.incoming.as_ref().unwrap();
        assert!(waiting.sender.is_none() && waiting.clipboard.is_none() && waiting.stop.is_none());
        drop(inner);
        (state, peer, info, token, slot)
    }

    #[test]
    fn reconnect_moves_the_mode_guard_and_keeps_the_original_privacy_gate() {
        let (state, peer, info, token, slot) = fixture();
        let mut inner = state.lock().unwrap();
        let s = inner.incoming.as_mut().unwrap();
        s.change_privacy(true);
        let old = s.host_display.test_modes();
        assert!(inner
            .consume_ticket(&slot, &peer, 1, &info, CAPS, Some(&token))
            .unwrap());
        inner
            .replace_waiting(session(&peer, slot.id.clone()), 1, 0)
            .unwrap();
        let s = inner.incoming.as_ref().unwrap();
        assert!(s.info.privacy_paused && s.info.is_host && !s.info.host_curtain_active);
        assert!(Arc::ptr_eq(&old, &s.host_display.test_modes()));
        assert!(!s.allows_input());
        let next = inner.issue_ticket(&slot.id, 1, 0, CAPS).unwrap();
        let (grace, waiting) = inner.wait_for_resume(&slot.id, 1).unwrap();
        assert!(waiting.privacy_paused && !waiting.host_curtain_active);
        assert!(inner
            .consume_ticket(&grace, &peer, 1, &info, CAPS, Some(&next))
            .unwrap());
        inner
            .replace_waiting(session(&peer, slot.id.clone()), 1, 0)
            .unwrap();
        let live = inner.incoming.as_ref().unwrap();
        assert!(live.info.privacy_paused && !live.host_display.permits(1));
        assert!(Arc::ptr_eq(&old, &live.host_display.test_modes()));
        drop(inner);
        state.disconnect_host().unwrap();
        assert!(old.lock().unwrap().is_none());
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
            let next = s.issue_ticket(&old.id, 1, 0, CAPS).unwrap();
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

    #[test]
    fn only_matching_peer_can_replace_a_waiting_ticket() {
        let (state, peer, _, _, slot) = fixture();
        let mut other = peer.clone();
        other.peer_id.push('2');
        let mut s = state.lock().unwrap();
        assert!(s.retire_waiting(&slot, &other, 1).is_err());
        assert!(s.retire_waiting(&slot, &peer, 2).is_err());
        assert_eq!(
            s.retire_waiting(&slot, &peer, 1).unwrap().state,
            "disconnected"
        );
        assert!(s.resume.is_none() && s.host_session().is_none());
        assert!(s.retire_waiting(&slot, &peer, 1).is_err());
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
                1 => info.view_only = true,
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
}
