use super::*;

fn issue(probes: &mut ViewerProbes, now: Instant) -> u64 {
    let WireMessage::Ping { timestamp_ms } = probes.ping(now) else {
        panic!("expected Ping");
    };
    assert_ne!(timestamp_ms % 1000, 0);
    timestamp_ms
}

#[test]
fn only_pending_echoes_advance_rtt_once_in_order() {
    let mut probes = ViewerProbes::default();
    let start = Instant::now();
    let first = issue(&mut probes, start);
    let second = issue(&mut probes, start + Duration::from_millis(1500));
    let third = issue(&mut probes, start + Duration::from_millis(3000));
    assert!(first < second && second < third);
    let now = start + Duration::from_millis(3017);
    for unrelated in [0, 1_700_000_000_000, third + 1] {
        assert_eq!(probes.pong(unrelated, now), None);
    }
    assert_eq!(probes.pong(second, now), Some(1517));
    assert_eq!(probes.pong(second, now), None);
    assert_eq!(probes.pong(first, now), None);
    assert_eq!(probes.pong(third, now), Some(17));
}

#[test]
fn replacement_rejects_old_echoes_and_expires_at_six_seconds() {
    let start = Instant::now();
    let old = issue(&mut ViewerProbes::default(), start);
    let mut probes = ViewerProbes::default();
    let fresh = issue(&mut probes, start);
    assert!(old < fresh);
    assert_eq!(probes.pong(old, start), None);
    assert_eq!(probes.pong(fresh, start), Some(1));
    let evicted = issue(&mut probes, start);
    let oldest = issue(&mut probes, start);
    let stale = issue(&mut probes, start);
    issue(&mut probes, start);
    issue(&mut probes, start);
    assert_eq!(probes.pong(evicted, start), None);
    let boundary = start + Duration::from_secs(6);
    assert_eq!(
        probes.pong(oldest, boundary - Duration::from_micros(1)),
        Some(5999)
    );
    assert_eq!(probes.pong(stale, boundary), None);
}

#[tokio::test(start_paused = true)]
async fn wire_heartbeat_matches_echo_without_catch_up_bursts() {
    let probes = Mutex::default();
    let (mut tx, mut rx) = tokio::io::duplex(1024);
    let (_keep, outgoing) = mpsc::channel(1);
    let (_keep_clip, frames) = clipboard::channel();
    let writer = viewer_write_tracked(
        outgoing,
        Arc::default(),
        frames,
        &mut tx,
        |_| std::future::ready(Ok(None)),
        clipboard::QueuedFrame::into_outgoing,
        &probes,
    );
    let start = tokio::time::Instant::now();
    let check = async {
        for elapsed in [0, 10_000, 11_500] {
            let frame = packet(&mut rx, 1024).await.unwrap();
            let WireMessage::Ping { timestamp_ms } = decode_wire_message(&frame).unwrap().0 else {
                panic!("expected Ping");
            };
            assert_eq!(start.elapsed(), Duration::from_millis(elapsed));
            assert_ne!(timestamp_ms % 1000, 0);
            let sent = probes.lock().unwrap().pending.back().unwrap().1;
            let mut reply = Vec::new();
            write(&mut reply, WireMessage::Pong { timestamp_ms })
                .await
                .unwrap();
            let frame = packet(&mut reply.as_slice(), 1024).await.unwrap();
            let WireMessage::Pong { timestamp_ms } = decode_wire_message(&frame).unwrap().0 else {
                panic!("expected Pong");
            };
            let now = sent + Duration::from_millis(23);
            assert_eq!(probes.lock().unwrap().pong(timestamp_ms, now), Some(23));
            if elapsed == 0 {
                tokio::time::advance(Duration::from_secs(10)).await;
            }
        }
    };
    tokio::select! {
        result = writer => panic!("writer stopped early: {result:?}"),
        () = check => {}
    }
}
