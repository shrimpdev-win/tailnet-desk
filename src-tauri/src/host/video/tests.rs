use super::*;
use tailnet_desk_capture::{FrameSource, MockFrameSource};

fn state(epoch: u64, desktop: DesktopKind, monitors: Vec<MonitorInfo>) -> SessionSnapshot {
    SessionSnapshot {
        epoch,
        desktop,
        active_ids: monitors.iter().map(|m| m.id).collect(),
        monitors,
    }
}

#[tokio::test]
async fn blocked_write_encodes_exactly_one_frame_ahead_in_order() {
    let (mut writer, mut reader) = tokio::io::duplex(64);
    let (output, input) = channel();
    let (_responses, rx) = mpsc::channel(1);
    let (_clipboard, frames) = crate::clipboard::channel();
    let mut source = MockFrameSource::new(32, 32);
    source.select_monitor(0).unwrap();
    let (snapshot, _) = watch::channel(Arc::new(state(
        0,
        DesktopKind::Default,
        source.list_monitors().unwrap(),
    )));
    let task = tokio::spawn(async move {
        write_packets(&mut writer, input, rx, &snapshot, true, frames, |_, _| {
            Ok(())
        })
        .await
    });
    let pong = crate::transport::packet(&mut reader, 1024).await.unwrap();
    assert!(matches!(
        decode_wire_message(&pong).unwrap().0,
        WireMessage::Pong { .. }
    ));

    let mut queue = FrameQueue::default();
    let mut slots = Vec::new();
    for _ in 0..3 {
        assert!(queue
            .push(
                &output.frames,
                PendingFrame {
                    image: source.capture_frame(0).unwrap().unwrap(),
                    key: true,
                    profile: QualityProfile::SharpText,
                    fps: 30,
                    capture_us: 12,
                }
            )
            .unwrap());
        slots.push(queue.pending.clone().unwrap());
    }
    // The first packet cannot fit in the duplex pipe. The second frame
    // should leave its slot even before the first read frees any space.
    timeout(Duration::from_secs(3), async {
        while slots[1].lock().unwrap().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(slots[0].lock().unwrap().is_none());
    assert!(slots[2].lock().unwrap().is_some());
    let mut assembler = MultiMonitorChunkAssembler::default();
    for seq in 1..=3 {
        let packet = crate::transport::packet(&mut reader, 16384).await.unwrap();
        assert!(packet.len() > 64);
        let frame = assembler.push_wire_frame(&packet).unwrap().unwrap();
        assert_eq!(frame.sequence, seq);
    }
    task.abort();
}

#[test]
fn writer_drop_closes_channel_before_waking_capture() {
    let (output, input) = channel();
    let (ready, registered) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        output.thread.set(thread::current()).unwrap();
        ready.send(()).unwrap();
        let start = Instant::now();
        thread::park_timeout(Duration::from_secs(5));
        assert!(output.frames.is_closed());
        assert!(start.elapsed() < Duration::from_secs(3));
    });
    registered.recv().unwrap();
    drop(input);
    worker.join().unwrap();
}

#[test]
fn changed_mode_retires_snapshot_and_requires_new_key_even_with_the_same_id() {
    let monitors = MockFrameSource::new(8, 8).list_monitors().unwrap();
    let (output, _input) = channel();
    let mut capture = Capture {
        source: MultiMonitorCaptureManager::new().unwrap(),
        output,
        active: vec![0],
        queues: HashMap::from([(0, FrameQueue::default())]),
        keys: HashSet::new(),
        retry: HashMap::from([(0, Instant::now())]),
        changes: VecDeque::new(),
        epoch: 0,
        ready: true,
        layout: monitors.clone(),
        tagged: true,
    };
    let retired = capture.queues[&0].retired.clone();
    let mut old = PacketBatch {
        generation: 0,
        sample: FrameSample::default(),
        epoch: 0,
        retired: retired.clone(),
        packets: vec![vec![1], vec![2]].into_iter(),
    };
    assert_eq!(old.next(true, 0), Some(vec![1]));
    let mut resized = monitors.clone();
    resized[0].width = 16;
    assert!(retained_ids(&[0], &monitors, &resized).is_empty());
    capture.transition(&state(1, DesktopKind::Default, resized));
    assert!(retired.load(Ordering::Acquire));
    assert_eq!(old.next(false, 1), None);
    assert!(!capture.ready);
    assert!(capture.retry.is_empty());
    assert_eq!(capture.keys, HashSet::from([0]));
    capture.transition(&state(2, DesktopKind::Default, vec![]));
    assert!(capture.active.is_empty());
    assert!(capture.keys.is_empty());
    capture.change(vec![0]).unwrap();
    capture.transition(&state(3, DesktopKind::Default, monitors));
    assert_eq!(capture.active, [0]);
    assert_eq!(capture.keys, HashSet::from([0]));
}

#[tokio::test(start_paused = true)]
async fn held_and_empty_sessions_keep_heartbeat_and_drop_stale_subscription() {
    let (mut writer, mut reader) = tokio::io::duplex(2048);
    let (output, input) = channel();
    let (_responses, rx) = mpsc::channel(1);
    let (_clipboard, frames) = crate::clipboard::channel();
    let (snapshot, _) = watch::channel(Arc::new(state(4, DesktopKind::Winlogon, vec![])));
    let current = snapshot.clone();
    assert!(output
        .boundaries
        .try_send(Boundary {
            epoch: 3,
            ids: vec![0],
            cause: MonitorChangeCause::Applied,
            code: None,
        })
        .is_ok());
    let task = tokio::spawn(async move {
        write_packets(&mut writer, input, rx, &current, true, frames, |_, _| {
            panic!("stale subscription")
        })
        .await
    });
    let start = tokio::time::Instant::now();
    for n in 0..=24 {
        let frame = crate::transport::packet(&mut reader, 1024).await.unwrap();
        assert!(matches!(
            decode_wire_message(&frame).unwrap().0,
            WireMessage::Pong { .. }
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(n * 3));
        if n == 21 {
            snapshot.send_replace(Arc::new(state(5, DesktopKind::Default, vec![])));
        }
    }
    task.abort();
}

#[tokio::test]
async fn encoder_discards_old_queue_and_starts_each_epoch_with_a_fresh_key() {
    let mut source = MockFrameSource::new(8, 8);
    source.select_monitor(0).unwrap();
    let monitors = source.list_monitors().unwrap();
    let (state_tx, _) = watch::channel(Arc::new(state(0, DesktopKind::Default, monitors.clone())));
    let (tx, mut rx) = mpsc::channel(2);
    let mut encoders = Encoders::default();
    for epoch in 1..=2 {
        state_tx.send_replace(Arc::new(state(
            epoch,
            DesktopKind::Default,
            monitors.clone(),
        )));
        // The obsolete work item has no pixels. Trying to encode it would fail.
        assert!(tx
            .try_send(Snapshot {
                generation: 0,
                epoch: epoch - 1,
                slot: Arc::default(),
                retired: Arc::default(),
            })
            .is_ok());
        let mut queue = FrameQueue {
            generation: 0,
            epoch,
            pending: None,
            retired: Arc::default(),
        };
        queue
            .push(
                &tx,
                PendingFrame {
                    capture_us: 0,
                    image: source.capture_frame(0).unwrap().unwrap(),
                    key: true,
                    profile: QualityProfile::SharpText,
                    fps: 30,
                },
            )
            .unwrap();
        let mut batch = encoders
            .next(&mut rx, true, state_tx.subscribe(), &Arc::default())
            .await
            .unwrap();
        let mut assembler = MultiMonitorChunkAssembler::default();
        let mut complete = None;
        while let Some(chunk) = batch.next(true, epoch) {
            complete = assembler.push_wire_frame(&chunk).unwrap();
        }
        let frame = complete.unwrap();
        assert_eq!(frame.sequence, 1);
        assert!(frame.is_keyframe);
    }
}

#[tokio::test]
async fn pause_stops_a_blocked_frame_and_discards_previous_generation() {
    use tokio::io::AsyncReadExt;
    let gate = PrivacyGate::default();
    let (mut writer, mut reader) = tokio::io::duplex(1);
    writer.write_all(b"a").await.unwrap();
    let (sent, ()) = tokio::join!(biased;
        write_private_frame(&mut writer,b"b",&gate,0,false),
        async{gate.set(true);}
    );
    assert_eq!(sent, Ok(false));
    gate.set(false);
    assert!(!write_private_frame(&mut writer, b"x", &gate, 0, false)
        .await
        .unwrap());
    drop(writer);
    let mut received = vec![];
    reader.read_to_end(&mut received).await.unwrap();
    assert_eq!(received, b"a");
    let (mut writer, _reader) = tokio::io::duplex(1);
    let (partial, ()) = tokio::join!(biased;
        write_private_frame(&mut writer,b"ab",&gate,gate.generation(),false),
        async{gate.set(true);}
    );
    assert!(crate::transport::transient(&partial.unwrap_err()));
}
