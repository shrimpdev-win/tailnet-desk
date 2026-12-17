//! Correlate replies inside one authenticated viewer connection. Other windows
//! on the same PC cannot redeem a selection by guessing a window or monitor ID.
use crate::state::{AppState, Session, R};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    DesktopKind, WindowMoveCode as Code, WindowMoveOperation as Op, WindowMoveRequest as Request,
    WindowMoveResult as Reply, WireMessage, EXT_MOVE_FOREGROUND_WINDOW, EXT_MOVE_WINDOW,
};
use tauri::{State, WebviewWindow};
use tokio::sync::oneshot;

const RESPONSE_WAIT: Duration = Duration::from_millis(2200);

#[derive(Default)]
pub(crate) struct Requests {
    seq: u64,
    pending: HashMap<u64, Pending>,
    grants: HashMap<String, Grant>,
}

struct Pending {
    request: Request,
    owner: String,
    anchor_id: u32,
    tx: oneshot::Sender<Reply>,
    queued: Instant,
    dispatched: bool,
}

struct Grant {
    owner: String,
    anchor_id: u32,
    source: u32,
    epoch: u64,
    undo: bool,
    at: Instant,
}

impl Requests {
    pub fn revoke(&mut self) {
        self.pending.clear();
        self.grants.clear();
    }

    fn start(
        &mut self,
        owner: &str,
        epoch: u64,
        operation: Op,
    ) -> Result<(Request, oneshot::Receiver<Reply>), Code> {
        self.pending.retain(|_, p| !p.tx.is_closed());
        self.grants
            .retain(|_, g| g.epoch == epoch && g.at.elapsed() < Duration::from_secs(30));
        if self.pending.values().any(|p| p.owner == owner) || self.pending.len() >= 4 {
            return Err(Code::Busy);
        }
        let anchor_id = match &operation {
            Op::Inspect { source_id } => {
                self.grants.retain(|_, g| g.owner != owner || g.undo);
                *source_id
            }
            Op::Move { token, .. } | Op::Undo { token, .. } => {
                let g = self.grants.get(token).ok_or(Code::Expired)?;
                if g.owner != owner
                    || g.source != operation.source()
                    || g.undo != matches!(operation, Op::Undo { .. })
                {
                    return Err(Code::Changed);
                }
                let anchor = g.anchor_id;
                self.grants.remove(token);
                anchor
            }
            Op::Status { .. } => return Err(Code::Forbidden),
        };
        self.seq = self.seq.checked_add(1).ok_or(Code::Failed)?;
        let request = Request {
            request_id: self.seq,
            epoch,
            operation,
        };
        if !request.valid() {
            return Err(Code::Changed);
        }
        let (tx, rx) = oneshot::channel();
        self.pending.insert(
            self.seq,
            Pending {
                request: request.clone(),
                owner: owner.to_owned(),
                anchor_id,
                tx,
                queued: Instant::now(),
                dispatched: false,
            },
        );
        Ok((request, rx))
    }

    // The sender shares a channel with potentially slow clipboard traffic.
    // Never start a stale operation once the viewer is only querying a receipt.
    fn dispatch(&mut self, request: &Request, epoch: u64, allowed: bool) -> bool {
        let id = request.request_id;
        let Some(p) = self.pending.get_mut(&id) else {
            return false;
        };
        let status = matches!(request.operation, Op::Status { .. });
        let age = p.queued.elapsed();
        if !allowed
            || request.epoch != epoch
            || p.request.epoch != epoch
            || p.tx.is_closed()
            || age
                >= if status {
                    RESPONSE_WAIT * 2
                } else {
                    RESPONSE_WAIT
                }
        {
            if let Some(stale) = self.pending.remove(&id) {
                let code = if stale.dispatched {
                    Code::Unknown
                } else {
                    Code::Changed
                };
                let _ = stale.tx.send(Reply::new(id, code));
            }
            return false;
        }
        if status {
            return p.dispatched && request.operation.source() == p.request.operation.source();
        }
        if p.dispatched || request != &p.request {
            return false;
        }
        p.dispatched = true;
        true
    }

    fn status(&self, id: u64, epoch: u64) -> Option<Request> {
        let pending = self.pending.get(&id)?;
        if !pending.dispatched || pending.request.epoch != epoch || pending.tx.is_closed() {
            return None;
        }
        Some(Request {
            request_id: id,
            epoch,
            operation: Op::Status {
                source_id: pending.request.operation.source(),
            },
        })
    }

    fn complete(&mut self, reply: Reply, epoch: u64, allowed: bool) {
        let Some(p) = self.pending.remove(&reply.request_id) else {
            return;
        };
        let valid = reply.valid()
            && match reply.code {
                Code::Ready => matches!(p.request.operation, Op::Inspect { .. }),
                Code::Moved => matches!(p.request.operation, Op::Move { .. }),
                Code::Undone => matches!(p.request.operation, Op::Undo { .. }),
                _ => true,
            };
        if !allowed || !p.dispatched || !valid || p.request.epoch != epoch || p.tx.is_closed() {
            let _ = p.tx.send(Reply::new(reply.request_id, Code::Changed));
            return;
        }
        if p.tx.is_closed() {
            return;
        }
        if let Some(token) = &reply.token {
            let undo = reply.code == Code::Moved;
            self.grants
                .retain(|_, g| g.owner != p.owner || g.undo != undo);
            self.grants.insert(
                token.clone(),
                Grant {
                    owner: p.owner,
                    anchor_id: p.anchor_id,
                    source: reply
                        .source_id
                        .unwrap_or_else(|| p.request.operation.source()),
                    epoch,
                    undo,
                    at: Instant::now(),
                },
            );
        }
        let _ = p.tx.send(reply);
    }
}

fn allowed(s: &Session) -> bool {
    s.info.state == "connected"
        && s.allows_input()
        && s.info.active_desktop == DesktopKind::Default
        && s.info.capabilities.iter().any(|c| c == EXT_MOVE_WINDOW)
}

pub(crate) fn dispatch(s: &mut Session, request: &Request) -> bool {
    let Some(pending) = s.window_moves.pending.get(&request.request_id) else {
        return false;
    };
    // Only the stream that issued Inspect must belong to this viewer. A valid
    // one-shot grant binds the app to its real, possibly unsubscribed, source.
    let anchor = pending.anchor_id;
    let permitted = allowed(s)
        && s.change.is_none()
        && s.window_monitors.contains_key(&pending.owner)
        && (matches!(pending.request.operation, Op::Undo { .. })
            || (s.owner(anchor) == Some(pending.owner.as_str()) && s.subscribed.contains(&anchor)));
    s.window_moves.dispatch(request, s.display_epoch, permitted)
}

pub(crate) fn complete(s: &mut Session, reply: Reply) {
    let foreground = s
        .info
        .capabilities
        .iter()
        .any(|e| e == EXT_MOVE_FOREGROUND_WINDOW);
    let permitted = allowed(s)
        && match reply.code {
            Code::Ready if foreground => reply
                .source_id
                .is_some_and(|source| s.info.monitors.iter().any(|m| m.id == source)),
            _ => reply.source_id.is_none(),
        };
    s.window_moves.complete(reply, s.display_epoch, permitted);
}

#[tauri::command]
pub async fn window_move(
    state: State<'_, AppState>,
    window: WebviewWindow,
    session_id: String,
    operation: Op,
) -> R<Reply> {
    if !window.is_focused().map_err(|e| e.to_string())? {
        return Ok(Reply::new(0, Code::Forbidden));
    }
    let owner = window.label();
    let (id, mut rx) = {
        let mut inner = state.lock()?;
        let mine = inner.check_viewer(owner, &session_id)?;
        let s = inner.session(&session_id)?;
        if !allowed(s) || s.change.is_some() {
            return Ok(Reply::new(0, Code::Forbidden));
        }
        if matches!(operation, Op::Inspect { .. }) && !mine.contains(&operation.source()) {
            return Ok(Reply::new(0, Code::WrongMonitor));
        }
        if let Op::Move { destination_id, .. } = &operation {
            if !s.info.monitors.iter().any(|m| m.id == *destination_id) {
                return Ok(Reply::new(0, Code::Unavailable));
            }
        }
        let (request, rx) = match s.window_moves.start(owner, s.display_epoch, operation) {
            Ok(started) => started,
            Err(code) => return Ok(Reply::new(0, code)),
        };
        let id = request.request_id;
        if let Err(e) = s.send(WireMessage::WindowMove { request }) {
            s.window_moves.pending.remove(&id);
            return Err(e);
        }
        (id, rx)
    };
    if let Ok(reply) = tokio::time::timeout(RESPONSE_WAIT, &mut rx).await {
        return Ok(reply.unwrap_or_else(|_| Reply::new(id, Code::Changed)));
    }
    {
        let mut inner = state.lock()?;
        inner.check_viewer(owner, &session_id)?;
        let s = inner.session(&session_id)?;
        if allowed(s) {
            if let Some(request) = s.window_moves.status(id, s.display_epoch) {
                // Ask only for the receipt. Never retransmit a move or an undo.
                let _ = s.send(WireMessage::WindowMove { request });
            }
        }
    }
    match tokio::time::timeout(RESPONSE_WAIT, rx).await {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(_)) => Ok(Reply::new(id, Code::Changed)),
        Err(_) => {
            if let Ok(mut inner) = state.lock() {
                if let Ok(s) = inner.session(&session_id) {
                    s.window_moves.pending.remove(&id);
                }
            }
            Ok(Reply::new(id, Code::Unknown))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn inspect() -> Op {
        Op::Inspect { source_id: 0 }
    }
    fn send() -> Op {
        Op::Move {
            source_id: 0,
            destination_id: 3,
            token: "a".repeat(32),
        }
    }

    fn session() -> Session {
        let mut s = crate::transport::test_session();
        s.info.monitors[0].id = 0;
        let mut extra = s.info.monitors[0].clone();
        extra.id = 9;
        extra.origin_x = -1920;
        extra.is_primary = false;
        s.info.monitors.push(extra);
        s.info.capabilities.extend([
            EXT_MOVE_WINDOW.to_owned(),
            EXT_MOVE_FOREGROUND_WINDOW.to_owned(),
        ]);
        s.subscribed = vec![0];
        s.window_monitors.insert("a".to_owned(), vec![0]);
        s
    }

    fn select(s: &mut Session, source: Option<u32>) -> Reply {
        let (request, mut rx) = s
            .window_moves
            .start("a", s.display_epoch, inspect())
            .unwrap();
        assert!(dispatch(s, &request));
        let mut ready = Reply::new(request.request_id, Code::Ready);
        ready.token = Some("a".repeat(32));
        ready.title = Some("App".into());
        ready.source_id = source;
        complete(s, ready);
        rx.try_recv().unwrap()
    }

    #[test]
    fn foreground_grant_binds_viewer_stream_and_actual_source_through_undo() {
        let mut s = session();
        assert_eq!(select(&mut s, Some(9)).code, Code::Ready);
        let back = Op::Move {
            source_id: 9,
            destination_id: 0,
            token: "a".repeat(32),
        };
        assert!(s.window_moves.start("b", 0, back.clone()).is_err());
        assert!(s.window_moves.start("a", 0, send()).is_err());
        let (request, mut rx) = s.window_moves.start("a", 0, back).unwrap();
        assert!(dispatch(&mut s, &request));
        let mut moved = Reply::new(request.request_id, Code::Moved);
        moved.token = Some("b".repeat(32));
        complete(&mut s, moved);
        assert_eq!(rx.try_recv().unwrap().code, Code::Moved);
        let undo = Op::Undo {
            source_id: 9,
            token: "b".repeat(32),
        };
        let (request, mut rx) = s.window_moves.start("a", 0, undo).unwrap();
        assert!(dispatch(&mut s, &request));
        complete(&mut s, Reply::new(request.request_id, Code::Undone));
        assert_eq!(rx.try_recv().unwrap().code, Code::Undone);
        assert_eq!(s.subscribed, [0]);
        assert!(s.window_moves.grants.is_empty());
    }

    #[test]
    fn foreground_rejects_unnegotiated_missing_or_unknown_source_and_lost_anchor() {
        let mut s = session();
        assert_eq!(select(&mut s, None).code, Code::Changed);
        assert_eq!(select(&mut s, Some(8)).code, Code::Changed);
        assert!(s.window_moves.grants.is_empty());
        assert_eq!(select(&mut s, Some(9)).code, Code::Ready);
        let back = Op::Move {
            source_id: 9,
            destination_id: 0,
            token: "a".repeat(32),
        };
        let (request, mut rx) = s.window_moves.start("a", 0, back).unwrap();
        s.window_monitors.insert("a".into(), vec![9]);
        assert!(!dispatch(&mut s, &request));
        assert_eq!(rx.try_recv().unwrap().code, Code::Changed);
        let mut legacy = session();
        legacy
            .info
            .capabilities
            .retain(|e| e != EXT_MOVE_FOREGROUND_WINDOW);
        assert_eq!(select(&mut legacy, Some(9)).code, Code::Changed);
        assert_eq!(select(&mut legacy, None).code, Code::Ready);
    }

    #[test]
    fn selection_is_bound_to_viewer_epoch_and_operation() {
        let mut q = Requests::default();
        let (a, mut rx) = q.start("a", 3, inspect()).unwrap();
        assert!(q.start("a", 3, inspect()).is_err());
        assert!(q.dispatch(&a, 3, true));
        let mut reply = Reply::new(a.request_id, Code::Ready);
        reply.title = Some(String::new());
        reply.token = Some("a".repeat(32));
        q.complete(reply, 3, true);
        assert_eq!(rx.try_recv().unwrap().code, Code::Ready);
        assert!(q.start("b", 3, send()).is_err());
        assert!(q
            .start(
                "a",
                3,
                Op::Undo {
                    source_id: 0,
                    token: "a".repeat(32)
                }
            )
            .is_err());
        let (b, mut result) = q.start("a", 3, send()).unwrap();
        assert_eq!(b.request_id, 2);
        assert!(q.dispatch(&b, 3, true));
        assert!(q.status(b.request_id, 4).is_none());
        let status = q.status(b.request_id, 3).unwrap();
        assert_eq!(status.request_id, b.request_id);
        assert!(matches!(status.operation, Op::Status { source_id: 0 }));
        q.complete(Reply::new(b.request_id, Code::Failed), 4, true);
        assert_eq!(result.try_recv().unwrap().code, Code::Changed);
        assert!(q.start("a", 3, send()).is_err());
        assert!(q.start("a", 3, status.operation).is_err());
    }

    #[test]
    fn stale_or_revoked_operations_never_leave_the_outbound_queue() {
        let mut q = Requests::default();
        for case in 0..4 {
            let (request, mut rx) = q.start("a", 5, inspect()).unwrap();
            let id = request.request_id;
            match case {
                0 => q.pending.get_mut(&id).unwrap().queued -= RESPONSE_WAIT,
                1 => q.revoke(),
                _ => {}
            }
            assert!(q.status(id, 5).is_none());
            assert!(!q.dispatch(&request, if case == 2 { 6 } else { 5 }, case != 3));
            assert!(!q.dispatch(&request, 5, true));
            assert!(rx
                .try_recv()
                .map_or(case == 1, |reply| reply.code == Code::Changed));
        }
        let (request, rx) = q.start("a", 5, inspect()).unwrap();
        drop(rx);
        assert!(!q.dispatch(&request, 5, true));
    }

    #[test]
    fn only_receipt_queries_can_follow_a_dispatched_request() {
        let mut q = Requests::default();
        let (request, mut rx) = q.start("a", 5, inspect()).unwrap();
        let id = request.request_id;
        assert!(q.dispatch(&request, 5, true));
        assert!(!q.dispatch(&request, 5, true));
        let status = q.status(id, 5).unwrap();
        assert!(q.dispatch(&status, 5, true));
        q.pending.get_mut(&id).unwrap().queued -= RESPONSE_WAIT * 2;
        assert!(!q.dispatch(&status, 5, true));
        assert_eq!(rx.try_recv().unwrap().code, Code::Unknown);
    }

    #[test]
    fn untrusted_late_or_wrong_phase_replies_cannot_grant_access() {
        let mut q = Requests::default();
        let (a, mut rx) = q.start("a", 1, inspect()).unwrap();
        assert!(q.dispatch(&a, 1, true));
        let mut reply = Reply::new(a.request_id, Code::Moved);
        reply.token = Some("b".repeat(32));
        q.complete(reply.clone(), 1, true);
        assert_eq!(rx.try_recv().unwrap().code, Code::Changed);
        q.complete(reply.clone(), 1, true);
        assert!(q.grants.is_empty());
        let (next, _rx) = q.start("b", 1, inspect()).unwrap();
        q.revoke();
        reply.request_id = next.request_id;
        reply.code = Code::Ready;
        reply.title = Some("title".into());
        q.complete(reply, 1, true);
        assert!(q.grants.is_empty());
        assert_eq!(q.start("a", 1, inspect()).unwrap().0.request_id, 3);
    }
}
