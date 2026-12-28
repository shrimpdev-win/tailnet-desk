use super::*;
use std::cell::Cell;

thread_local! {
    static EFFECTS: Cell<(usize,usize)> = const { Cell::new((0,0)) };
    static FOREGROUND: Cell<u32> = const { Cell::new(0) };
}

struct Mock;
impl Target for Mock {
    fn capture(monitors: &[MonitorInfo]) -> Result<(Self, u32), Code> {
        let source = FOREGROUND.get();
        if !monitors.iter().any(|m| m.id == source) {
            return Err(Code::WrongMonitor);
        }
        Ok((Self, source))
    }
    fn title(&self) -> &str {
        "Visible\n\u{202e} title"
    }
    fn move_to(
        &mut self,
        dest: &MonitorInfo,
        allowed: impl Fn() -> bool + Send + 'static,
    ) -> Result<(), Code> {
        assert_ne!(dest.id, FOREGROUND.get());
        if !allowed() {
            return Err(Code::Forbidden);
        }
        EFFECTS.set((EFFECTS.get().0 + 1, EFFECTS.get().1));
        Ok(())
    }
    fn undo(&mut self, allowed: impl Fn() -> bool + Send + 'static) -> Result<(), Code> {
        if !allowed() {
            return Err(Code::Forbidden);
        }
        EFFECTS.set((EFFECTS.get().0, EFFECTS.get().1 + 1));
        Ok(())
    }
}

fn scope() -> MoveScope {
    EFFECTS.set((0, 0));
    FOREGROUND.set(0);
    MoveScope {
        epoch: 1,
        foreground: false,
        allowed: true,
        active_ids: vec![0],
        monitors: [0, 7]
            .into_iter()
            .map(|id| MonitorInfo {
                id,
                name: format!("screen-{id}"),
                width: 1920,
                height: 1080,
                origin_x: -(id as i32) * 1920,
                origin_y: 0,
                dpi_scale_percent: 100,
                is_primary: id == 0,
                is_virtual: id != 0,
            })
            .collect(),
    }
}
fn req(request_id: u64, operation: Op) -> Request {
    Request {
        request_id,
        epoch: 1,
        operation,
    }
}
fn inspect() -> Op {
    Op::Inspect { source_id: 0 }
}
fn send(token: &str) -> Op {
    Op::Move {
        source_id: 0,
        destination_id: 7,
        token: token.into(),
    }
}
fn undo(token: &str) -> Op {
    Op::Undo {
        source_id: 0,
        token: token.into(),
    }
}
fn status() -> Op {
    Op::Status { source_id: 0 }
}
fn start(host: &mut Ledger<Mock>, s: &MoveScope, now: Instant) -> String {
    let reply = host.handle(req(1, inspect()), s, now, || true);
    assert!(reply.valid());
    assert_eq!(reply.source_id, s.foreground.then_some(FOREGROUND.get()));
    assert_eq!(reply.title.as_deref(), Some("Visible title"));
    reply.token.unwrap()
}

#[test]
fn foreground_on_an_unsubscribed_monitor_can_be_brought_here_and_undone() {
    let mut s = scope();
    let now = Instant::now();
    FOREGROUND.set(7);
    let mut legacy = Ledger::<Mock>::default();
    assert_eq!(
        legacy.handle(req(1, inspect()), &s, now, || true).code,
        Code::WrongMonitor
    );
    s.foreground = true;
    let mut host = Ledger::default();
    let token = start(&mut host, &s, now);
    let ready = host.handle(req(1, status()), &s, now, || true);
    assert_eq!(ready.source_id, Some(7));
    assert_eq!(ready.token.as_ref(), Some(&token));
    // The anchor stream is not the source. A forged source cannot redeem the selection.
    assert_eq!(
        host.handle(req(2, send(&token)), &s, now, || true).code,
        Code::Changed
    );
    let operation = Op::Move {
        source_id: 7,
        destination_id: 0,
        token,
    };
    let moved = host.handle(req(3, operation), &s, now, || true);
    assert!(moved.valid());
    assert_eq!(moved.code, Code::Moved);
    assert_eq!(moved.source_id, None);
    let operation = Op::Undo {
        source_id: 7,
        token: moved.token.unwrap(),
    };
    assert_eq!(
        host.handle(req(4, operation), &s, now, || true).code,
        Code::Undone
    );
    assert_eq!(s.active_ids, [0]);
    assert_eq!(EFFECTS.get(), (1, 1));
}

#[test]
fn selecting_a_remote_foreground_window_never_removes_the_control_stream_check() {
    let mut s = scope();
    s.foreground = true;
    FOREGROUND.set(7);
    let now = Instant::now();
    let mut host = Ledger::default();
    let token = start(&mut host, &s, now);
    assert_eq!(
        host.handle(req(2, Op::Inspect { source_id: 7 }), &s, now, || true)
            .code,
        Code::WrongMonitor
    );
    s.active_ids = vec![7];
    let operation = Op::Move {
        source_id: 7,
        destination_id: 0,
        token,
    };
    assert_eq!(
        host.handle(req(3, operation), &s, now, || true).code,
        Code::WrongMonitor
    );
    assert_eq!(EFFECTS.get(), (0, 0));
}

#[test]
fn hidden_target_preserves_subscription_and_each_operation_is_one_shot() {
    let mut s = scope();
    let now = Instant::now();
    let mut host = Ledger::default();
    let key = start(&mut host, &s, now);
    let moved = host.handle(req(2, send(&key)), &s, now, || true);
    assert_eq!(moved.code, Code::Moved);
    assert_eq!(s.active_ids, [0]);
    assert!(moved.valid());
    assert_ne!(moved.token.as_deref(), Some(key.as_str()));
    assert_eq!(host.handle(req(2, send(&key)), &s, now, || true), moved);
    assert_eq!(host.handle(req(2, status()), &s, now, || true), moved);
    assert_eq!(
        host.handle(req(2, inspect()), &s, now, || true).code,
        Code::Changed
    );
    assert_eq!(
        host.handle(req(3, send(&key)), &s, now, || true).code,
        Code::Expired
    );
    let key = moved.token.unwrap();
    s.active_ids = vec![7];
    let result = host.handle(req(4, undo(&key)), &s, now, || true);
    assert_eq!(result.code, Code::Undone);
    assert_eq!(host.handle(req(4, status()), &s, now, || true), result);
    assert_eq!(
        host.handle(req(5, undo(&key)), &s, now, || true).code,
        Code::Expired
    );
    assert_eq!(EFFECTS.get(), (1, 1));
}

#[test]
fn status_never_executes_and_a_different_connection_cannot_use_the_token() {
    let s = scope();
    let now = Instant::now();
    let mut host = Ledger::default();
    let key = start(&mut host, &s, now);
    let mut other = Ledger::<Mock>::default();
    assert_eq!(
        other.handle(req(1, send(&key)), &s, now, || true).code,
        Code::Expired
    );
    assert_eq!(
        host.handle(req(4, status()), &s, now, || true).code,
        Code::Unknown
    );
    assert_eq!(
        host.handle(req(2, Op::Inspect { source_id: 7 }), &s, now, || true)
            .code,
        Code::WrongMonitor
    );
    assert_eq!(
        host.handle(req(3, send(&key)), &s, now + TTL, || true).code,
        Code::Expired
    );
    assert_eq!(
        host.handle(req(1, inspect()), &s, now + TTL, || true).code,
        Code::Unknown
    );
    assert_eq!(EFFECTS.get(), (0, 0));
}

#[test]
fn permission_is_checked_at_dispatch_and_again_at_commit() {
    let mut s = scope();
    let now = Instant::now();
    let mut host = Ledger::<Mock>::default();
    s.allowed = false;
    assert_eq!(
        host.handle(req(1, inspect()), &s, now, || true).code,
        Code::Forbidden
    );
    s.allowed = true;
    let reply = host.handle(req(2, inspect()), &s, now, || true);
    let key = reply.token.unwrap();
    let calls = Cell::new(false);
    let denied = host.handle(req(3, send(&key)), &s, now, move || !calls.replace(true));
    assert_eq!(denied.code, Code::Forbidden);
    assert_eq!(
        host.handle(req(4, send(&key)), &s, now, || true).code,
        Code::Expired
    );
    assert_eq!(EFFECTS.get(), (0, 0));
}

#[test]
fn revocation_during_native_checks_blocks_move_and_undo() {
    for restoring in [false, true] {
        let s = scope();
        let now = Instant::now();
        let mut host = Ledger::default();
        let token = start(&mut host, &s, now);
        let op = if restoring {
            let moved = host.handle(req(2, send(&token)), &s, now, || true);
            undo(&moved.token.unwrap())
        } else {
            send(&token)
        };
        let count = Cell::new(0);
        let denied = host.handle(req(3, op), &s, now, move || {
            count.set(count.get() + 1);
            count.get() < 3
        });
        assert_eq!(denied.code, Code::Forbidden);
        assert_eq!(EFFECTS.get(), (usize::from(restoring), 0));
    }
}

#[test]
fn stale_screens_epoch_revocation_and_absent_monitor_cannot_move_another_window() {
    for variant in 0..4 {
        let mut s = scope();
        let now = Instant::now();
        let mut host = Ledger::default();
        let key = start(&mut host, &s, now);
        match variant {
            0 => s.epoch += 1,
            1 => s.monitors[0].origin_x += 1,
            2 => {
                s.monitors.pop();
            }
            _ => host.revoke(),
        }
        let reply = host.handle(req(2, send(&key)), &s, now, || true);
        assert!(matches!(
            reply.code,
            Code::Changed | Code::Unavailable | Code::Expired
        ));
        assert_eq!(EFFECTS.get(), (0, 0));
    }
}

#[test]
fn evicted_ids_are_not_replayed_and_new_requests_are_rate_limited() {
    let s = scope();
    let now = Instant::now();
    let mut host = Ledger::default();
    let key = start(&mut host, &s, now);
    let moved = host.handle(req(2, send(&key)), &s, now, || true);
    assert_eq!(moved.code, Code::Moved);
    let mut last = None;
    for n in 3..=50 {
        last = Some(host.handle(req(n, inspect()), &s, now, || true).code);
    }
    assert_eq!(last, Some(Code::Busy));
    assert_eq!(host.history.len(), HISTORY);
    assert_eq!(
        host.handle(req(2, send(&key)), &s, now, || true).code,
        Code::Unknown
    );
    assert_eq!(EFFECTS.get(), (1, 0));
}

// A one-monitor scope fails Inspect before touching any real Windows HWND.
fn single() -> MoveScope {
    let mut scope = scope();
    scope.monitors.truncate(1);
    scope
}

async fn next(rx: &mut mpsc::Receiver<WireMessage>, id: u64, code: Code) {
    let reply = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap();
    assert_eq!(
        reply,
        Some(WireMessage::WindowMoveResult {
            result: Reply::new(id, code)
        })
    );
}

async fn stalled(
    queue: &mut MoveQueue,
    tx: &mpsc::Sender<WireMessage>,
) -> std::sync::mpsc::Sender<()> {
    let (entered, entered_rx) = tokio::sync::oneshot::channel();
    let entered = Cell::new(Some(entered));
    let (release, release_rx) = std::sync::mpsc::channel();
    let refusal = queue
        .submit(req(1, inspect()), single(), tx, move || {
            if let Some(entered) = entered.take() {
                entered.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).is_ok()
            } else {
                true
            }
        })
        .unwrap();
    assert!(refusal.is_none());
    tokio::time::timeout(Duration::from_secs(3), entered_rx)
        .await
        .unwrap()
        .unwrap();
    release
}

#[tokio::test]
async fn blocked_control_handler_allows_move_receipts_but_session_exit_stops_the_worker() {
    let (tx, mut rx) = mpsc::channel(1);
    let (finish, blocked) = tokio::sync::oneshot::channel();
    let session = WindowMoves::with_reader(move |mut queue| async move {
        // A valid but unissued token exercises the real move path without a native window.
        let movement = req(1, send(&"a".repeat(32)));
        assert!(queue.submit(movement, scope(), &tx, || true)?.is_none());
        blocked.await.unwrap();
        // The next packet is followed immediately by a disconnect.
        assert_eq!(
            queue.submit(req(1, status()), scope(), &tx, || true),
            Ok(None)
        );
        Ok(())
    });
    tokio::pin!(session);
    tokio::select! {
        result = &mut session => panic!("reader ended while blocked: {result:?}"),
        () = next(&mut rx, 1, Code::Expired) => {}
    }
    finish.send(()).unwrap();
    session.await.unwrap();
    assert_eq!(rx.try_recv(), Err(mpsc::error::TryRecvError::Disconnected));
}

#[tokio::test]
async fn a_stalled_move_leaves_pong_unblocked_and_rejects_overflow_without_replay() {
    let (mut queue, worker) = WindowMoves::queue();
    let worker = tokio::spawn(worker);
    let (tx, mut rx) = mpsc::channel(16);
    let release = stalled(&mut queue, &tx).await;
    for id in 2..=5 {
        let refusal = queue
            .submit(req(id, inspect()), single(), &tx, || true)
            .unwrap();
        assert!(refusal.is_none());
    }
    // Neither a status probe nor an identical retry may mask the actual receipt.
    for request in [req(1, status()), req(3, inspect()), req(5, status())] {
        assert!(queue
            .submit(request, single(), &tx, || true)
            .unwrap()
            .is_none());
    }
    tx.try_send(WireMessage::Pong { timestamp_ms: 9 }).unwrap();
    assert_eq!(rx.try_recv(), Ok(WireMessage::Pong { timestamp_ms: 9 }));
    let busy = queue
        .submit(req(6, inspect()), single(), &tx, || true)
        .unwrap();
    assert_eq!(busy, Some(Reply::new(6, Code::Busy)));
    let status_reply = queue
        .submit(req(6, status()), single(), &tx, || true)
        .unwrap();
    assert_eq!(status_reply, Some(Reply::new(6, Code::Unknown)));
    release.send(()).unwrap();
    for id in 1..=5 {
        next(&mut rx, id, Code::Unavailable).await;
    }
    assert!(queue
        .submit(req(6, inspect()), single(), &tx, || true)
        .unwrap()
        .is_none());
    next(&mut rx, 6, Code::Unknown).await;
    assert!(queue
        .submit(req(5, status()), single(), &tx, || true)
        .unwrap()
        .is_none());
    next(&mut rx, 5, Code::Unavailable).await;
    drop(queue);
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn revocation_cancels_pending_work_even_when_control_is_immediately_restored() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (mut queue, worker) = WindowMoves::queue();
    let worker = tokio::spawn(worker);
    let (tx, mut rx) = mpsc::channel(8);
    let release = stalled(&mut queue, &tx).await;
    let attempted = Arc::new(AtomicBool::new(false));
    let call = attempted.clone();
    let refusal = queue
        .submit(req(2, inspect()), single(), &tx, move || {
            call.store(true, Ordering::SeqCst);
            true
        })
        .unwrap();
    assert!(refusal.is_none());
    queue.revoke();
    assert!(queue
        .submit(req(3, inspect()), single(), &tx, || true)
        .unwrap()
        .is_none());
    release.send(()).unwrap();
    next(&mut rx, 1, Code::Forbidden).await;
    next(&mut rx, 2, Code::Forbidden).await;
    next(&mut rx, 3, Code::Unavailable).await;
    assert!(!attempted.load(Ordering::SeqCst));
    assert!(queue
        .submit(req(2, inspect()), single(), &tx, || true)
        .unwrap()
        .is_none());
    next(&mut rx, 2, Code::Unknown).await;
    drop(queue);
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn session_drop_must_not_drain_jobs_or_deliver_late_results() {
    let (mut queue, worker) = WindowMoves::queue();
    let worker = tokio::spawn(worker);
    let (tx, mut rx) = mpsc::channel(8);
    let release = stalled(&mut queue, &tx).await;
    assert!(queue
        .submit(req(2, inspect()), single(), &tx, || true)
        .unwrap()
        .is_none());
    drop(queue);
    drop(tx);
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    assert_eq!(rx.recv().await, None);
}

#[test]
fn revoked_placements_keep_their_receipt_ahead_of_probes_and_retries() {
    let token = "a".repeat(32);
    for op in [send(&token), undo(&token)] {
        let (mut queue, _worker) = WindowMoves::queue();
        let (tx, _rx) = mpsc::channel(1);
        let request = req(7, op);
        assert_eq!(
            queue.submit(request.clone(), scope(), &tx, || true),
            Ok(None)
        );
        queue.revoke();
        for probe in [req(7, status()), request] {
            let mut denied = scope();
            denied.allowed = false;
            assert_eq!(queue.submit(probe.clone(), denied, &tx, || false), Ok(None));
            let mut changed = scope();
            changed.epoch += 1;
            assert_eq!(queue.submit(probe, changed, &tx, || true), Ok(None));
        }
        // A different ID still needs a real refusal.
        let mut denied = scope();
        denied.allowed = false;
        assert_eq!(
            queue.submit(req(8, status()), denied, &tx, || false),
            Ok(Some(Reply::new(8, Code::Forbidden)))
        );
    }
}

#[tokio::test]
async fn losing_access_while_a_reply_is_blocked_revokes_the_receipt_and_strips_secrets() {
    for op in [inspect(), send(&"a".repeat(32)), undo(&"b".repeat(32))] {
        let request = req(7, op);
        let result = match request.operation {
            Op::Inspect { .. } => {
                let mut ready = Reply::new(7, Code::Ready);
                ready.title = Some("Private title".into());
                ready.token = Some("a".repeat(32));
                ready
            }
            Op::Move { .. } => {
                let mut moved = Reply::new(7, Code::Moved);
                moved.token = Some("b".repeat(32));
                moved
            }
            Op::Undo { .. } => Reply::new(7, Code::Undone),
            Op::Status { .. } => unreachable!(),
        };
        let expected = if result.code == Code::Ready {
            Code::Forbidden
        } else {
            Code::Unknown
        };
        let mut moves = WindowMoves::default();
        moves.0.epoch = Some(request.epoch);
        moves.0.high_water = request.request_id;
        moves.0.history.push_back(Receipt {
            request: request.clone(),
            reply: result.clone(),
            at: Instant::now(),
        });
        let (tx, mut rx) = mpsc::channel(1);
        let held = tx.try_reserve().unwrap();
        let live = Cell::new(true);
        {
            let deliver = moves.deliver(&request, result, &tx, || live.get());
            tokio::pin!(deliver);
            tokio::select! {
                biased;
                _ = &mut deliver => panic!("reply bypassed the full queue"),
                _ = std::future::ready(()) => {}
            }
            live.set(false);
            drop(held);
            tokio::time::timeout(Duration::from_secs(3), deliver)
                .await
                .unwrap()
                .unwrap();
        }
        next(&mut rx, 7, expected).await;
        let receipt = moves
            .0
            .handle(req(7, status()), &scope(), Instant::now(), || true);
        assert_eq!(receipt, Reply::new(7, Code::Unknown));
    }
}

#[test]
fn revocation_after_completed_mutation_returns_unknown_without_leaking_token() {
    let move_op = send(&"a".repeat(32));
    let undo_op = Op::Undo {
        source_id: 0,
        token: "a".repeat(32),
    };
    let mut moved = Reply::new(7, Code::Moved);
    moved.token = Some("a".repeat(32));
    let after_move = revoked_reply(7, &move_op, &moved);
    assert_eq!(after_move.code, Code::Unknown);
    assert!(after_move.token.is_none());
    assert!(after_move.title.is_none());

    let undone = Reply::new(8, Code::Undone);
    let after_undo = revoked_reply(8, &undo_op, &undone);
    assert_eq!(after_undo.code, Code::Unknown);
    assert!(after_undo.token.is_none());

    // Post-SetWindowPos revocation returns Unknown from the placement worker; preserve it.
    assert_eq!(
        revoked_reply(10, &move_op, &Reply::new(10, Code::Unknown)).code,
        Code::Unknown
    );
    assert_eq!(
        revoked_reply(11, &undo_op, &Reply::new(11, Code::Unknown)).code,
        Code::Unknown
    );
    // Non-mutating operations (Inspect/Status) remain Forbidden on revocation.
    assert_eq!(
        revoked_reply(12, &status(), &Reply::new(12, Code::Unknown)).code,
        Code::Forbidden
    );

    let mut ready = Reply::new(9, Code::Ready);
    ready.token = Some("b".repeat(32));
    ready.title = Some("Sensitive title".into());
    let after_inspect = revoked_reply(9, &inspect(), &ready);
    assert_eq!(after_inspect.code, Code::Forbidden);
    assert!(after_inspect.token.is_none());
    assert!(after_inspect.title.is_none());
}

#[tokio::test]
async fn a_full_reply_queue_cannot_hide_a_refusal_or_make_its_id_replayable() {
    for blocked in [false, true] {
        let (mut queue, worker) = WindowMoves::queue();
        let worker = tokio::spawn(worker);
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(WireMessage::Pong { timestamp_ms: 1 }).unwrap();
        for _ in 0..2 {
            let mut request = req(7, inspect());
            let mut scope = single();
            let expected = if blocked {
                scope.allowed = false;
                Code::Forbidden
            } else {
                request.epoch += 1;
                Code::Changed
            };
            let refusal = queue.submit(request, scope, &tx, || true).unwrap();
            assert_eq!(refusal, Some(Reply::new(7, expected)));
        }
        assert_eq!(rx.try_recv(), Ok(WireMessage::Pong { timestamp_ms: 1 }));
        // Even after control or the right epoch is restored, this ID must not inspect.
        assert!(queue
            .submit(req(7, inspect()), single(), &tx, || true)
            .unwrap()
            .is_none());
        next(&mut rx, 7, Code::Unknown).await;
        drop(queue);
        worker.await.unwrap().unwrap();
    }
}
