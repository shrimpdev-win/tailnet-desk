use super::*;
use tailnet_desk_capture::{FrameSource, MockFrameSource};
use tokio::{io::AsyncWriteExt, time::timeout};

fn some_picture() -> SentPicture {
    SentPicture {
        size: (32, 32),
        source: PictureSource::default(),
        codec: "tiles",
        why: Why::default(),
    }
}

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
    let (output, mut input) = channel();
    input.privacy = Arc::new(PrivacyGate::authenticated());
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
            Ok(true)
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
                    coalesced_span: 0,
                    idle_at: None,
                    source: PictureSource::default(),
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
        failing: HashMap::new(),
        retry_failures: HashMap::new(),
        changes: VecDeque::new(),
        epoch: 0,
        media_epoch: 0,
        ready: true,
        layout: monitors.clone(),
        tagged: true,
        cursor_state_negotiated: false,
        published_cursor: HashMap::new(),
    };
    let delivery = capture.queues[&0].delivery.clone();
    let mut old = PacketBatch {
        monitor_id: 0,
        generation: 0,
        sample: FrameSample::default(),
        picture: some_picture(),
        epoch: 0,
        delivery: delivery.clone(),
        sent_any: false,
        packets: vec![vec![1], vec![2]].into_iter(),
    };
    assert_eq!(old.next(true, 0, &[0]), Some(vec![1]));
    let mut resized = monitors.clone();
    resized[0].width = 16;
    assert!(retained_ids(&[0], &monitors, &resized).is_empty());
    capture.transition(&state(1, DesktopKind::Default, resized), 0);
    assert!(delivery.retired.load(Ordering::Acquire));
    assert_eq!(old.next(false, 1, &[0]), None);
    assert!(!capture.ready);
    assert!(capture.retry.is_empty());
    assert_eq!(capture.keys, HashSet::from([0]));
    capture.transition(&state(2, DesktopKind::Default, vec![]), 0);
    assert!(capture.active.is_empty());
    assert!(capture.keys.is_empty());
    capture.change(vec![0], true).unwrap();
    capture.transition(&state(3, DesktopKind::Default, monitors), 0);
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
    let force_keys = Arc::new(Mutex::new(HashSet::new()));
    let wake = WakeCapture {
        thread: Arc::new(OnceLock::new()),
        waker: Arc::new(OnceLock::new()),
    };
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
                delivery: Arc::default(),
            })
            .is_ok());
        let mut queue = FrameQueue {
            generation: 0,
            epoch,
            pending: None,
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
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
                    coalesced_span: 0,
                    idle_at: None,
                    source: PictureSource::default(),
                },
            )
            .unwrap();
        let mut batch = encoders
            .next(
                &mut rx,
                true,
                state_tx.subscribe(),
                &Arc::new(PrivacyGate::authenticated()),
                &force_keys,
                &wake,
            )
            .await
            .unwrap();
        let mut assembler = MultiMonitorChunkAssembler::default();
        let mut complete = None;
        while let Some(chunk) = batch.next(true, epoch, &[0]) {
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
    let gate = PrivacyGate::authenticated();
    let (mut writer, mut reader) = tokio::io::duplex(1);
    writer.write_all(b"a").await.unwrap();
    let (sent, ()) = tokio::join!(biased;
        write_private_frame(&mut writer,b"b",&gate,0,|| true,false),
        async{gate.set(true);}
    );
    assert_eq!(sent, Ok(false));
    gate.set(false);
    assert!(
        !write_private_frame(&mut writer, b"x", &gate, 0, || true, false)
            .await
            .unwrap()
    );
    drop(writer);
    let mut received = vec![];
    reader.read_to_end(&mut received).await.unwrap();
    assert_eq!(received, b"a");
    let (mut writer, _reader) = tokio::io::duplex(1);
    let (partial, ()) = tokio::join!(biased;
        write_private_frame(&mut writer,b"ab",&gate,gate.generation(),|| true,false),
        async{gate.set(true);}
    );
    assert!(crate::transport::transient(&partial.unwrap_err()));
}

/// Socket stand-in that is not writable on its first poll and records every
/// byte it accepts afterwards.
struct ParkedSocket {
    written: Vec<u8>,
    polls: usize,
    parked: Arc<Mutex<Option<std::task::Waker>>>,
}

impl AsyncWrite for ParkedSocket {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.polls += 1;
        if self.polls == 1 {
            *self.parked.lock().unwrap() = Some(cx.waker().clone());
            return std::task::Poll::Pending;
        }
        self.written.extend_from_slice(buf);
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

async fn write_while_pausing(
    gate: &PrivacyGate,
    generation: u64,
    pause: bool,
) -> (R<bool>, ParkedSocket) {
    let parked = Arc::new(Mutex::new(None));
    let mut socket = ParkedSocket {
        written: vec![],
        polls: 0,
        parked: parked.clone(),
    };
    let (sent, ()) = tokio::join!(biased;
        write_private_frame(&mut socket, b"frame", gate, generation, || true, true),
        async {
            // Wait until the frame is parked on a not-yet-writable socket.
            while parked.lock().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
            if pause {
                // Pause through the shared MediaGate only (no watch
                // notification): only the re-check immediately before the
                // socket write can stop this frame.
                gate.media().set_privacy_paused(true);
            }
            parked.lock().unwrap().take().unwrap().wake();
        }
    );
    (sent, socket)
}

#[tokio::test]
async fn privacy_pause_right_before_the_socket_write_drops_the_frame() {
    let gate = PrivacyGate::authenticated();

    // Positive control: an open gate writes the whole frame once writable.
    let (sent, socket) = write_while_pausing(&gate, gate.generation(), false).await;
    assert_eq!(sent, Ok(true));
    assert_eq!(socket.written, b"frame");

    // Paused between the first (pending) poll and the socket becoming writable.
    let generation = gate.generation();
    let (sent, socket) = write_while_pausing(&gate, generation, true).await;
    assert_eq!(sent, Ok(false), "frame must be discarded, not failed");
    assert!(
        socket.written.is_empty(),
        "no frame bytes may reach the socket"
    );
    assert_eq!(
        socket.polls, 1,
        "the socket must not be polled after the gate closed"
    );
    assert!(!gate.media().allow_video_for_epoch(gate.media().epoch()));

    // Resuming opens a new epoch; the frame captured before the pause stays retired.
    gate.set(false);
    assert!(!gate.permits(generation));
    let mut stale = ParkedSocket {
        written: vec![],
        polls: 0,
        parked: Arc::default(),
    };
    assert_eq!(
        write_private_frame(&mut stale, b"frame", &gate, generation, || true, true).await,
        Ok(false)
    );
    assert!(stale.written.is_empty() && stale.polls == 0);
    let (sent, socket) = write_while_pausing(&gate, gate.generation(), false).await;
    assert_eq!(sent, Ok(true));
    assert_eq!(socket.written, b"frame");
}

/// The socket takes nothing while the desktop or the screens change.
#[tokio::test]
async fn a_picture_that_waits_for_the_socket_ends_with_its_desktop_and_its_screens() {
    let mut pong = Vec::new();
    let beat = WireMessage::Pong {
        timestamp_ms: crate::state::now_unix().unwrap() * 1000,
    };
    write(&mut pong, beat).await.unwrap();
    let monitors = MockFrameSource::new(32, 32).list_monitors().unwrap();
    for (desktop, epoch, sent) in [
        (DesktopKind::Default, 0, true),
        (DesktopKind::Winlogon, 0, false),
        (DesktopKind::Winlogon, 1, false),
        (DesktopKind::Default, 1, false),
    ] {
        // The heartbeat fills the pipe, so the picture waits with its first byte.
        let (mut writer, mut reader) = tokio::io::duplex(pong.len());
        let (output, mut input) = channel();
        input.privacy = Arc::new(PrivacyGate::authenticated());
        let (_responses, rx) = mpsc::channel(1);
        let (_clipboard, frames) = crate::clipboard::channel();
        let first = state(0, DesktopKind::Default, monitors.clone());
        let (snapshot, _) = watch::channel(Arc::new(first));
        let writing = snapshot.clone();
        let task = tokio::spawn(async move {
            write_packets(&mut writer, input, rx, &writing, true, frames, |_, _| {
                Ok(true)
            })
            .await
        });
        let mut queue = FrameQueue::default();
        let mut slots = Vec::new();
        for seed in 1..=2 {
            assert!(queue
                .push(&output.frames, noisy_inapp_pending(seed, 505))
                .unwrap());
            slots.push(queue.pending.clone().unwrap());
        }
        // The second one is encoded only when the first one is being written.
        timeout(Duration::from_secs(3), async {
            while slots[1].lock().unwrap().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        snapshot.send_replace(Arc::new(state(epoch, desktop, monitors.clone())));

        let beat = crate::transport::packet(&mut reader, 1024).await.unwrap();
        assert_eq!(beat.len(), pong.len());
        let next = timeout(
            Duration::from_millis(500),
            crate::transport::packet(&mut reader, 1 << 20),
        )
        .await;
        match next {
            Ok(packet) => assert!(
                sent && packet.unwrap()[6] == FrameKind::Video as u8,
                "{desktop:?} {epoch}"
            ),
            Err(_) => assert!(!sent, "{desktop:?} {epoch}"),
        }
        task.abort();
    }
}

#[tokio::test]
async fn a_clipboard_item_that_waits_for_the_socket_ends_with_the_desktop() {
    for (first_chunk, desktop, epoch, sent) in [
        // Other screens do not matter to the clipboard.
        (0, DesktopKind::Default, 1, true),
        (0, DesktopKind::Winlogon, 1, false),
        // What has begun is finished: half an item would end the connection.
        (2, DesktopKind::Winlogon, 1, true),
    ] {
        let gate = PrivacyGate::authenticated();
        let (snapshot, _) = watch::channel(Arc::new(state(0, DesktopKind::Default, vec![])));
        let parked = Arc::new(Mutex::new(None));
        let mut socket = PartialThenParkSocket {
            first_chunk,
            written: vec![],
            // Without a first part the socket parks at once.
            polls: usize::from(first_chunk == 0),
            parked: parked.clone(),
        };
        let (done, ()) = tokio::join!(biased;
            write_clipboard(&mut socket, b"clipboard", &gate, 0, &snapshot),
            async {
                snapshot.send_replace(Arc::new(state(epoch, desktop, vec![])));
                parked.lock().unwrap().take().unwrap().wake();
            }
        );
        assert_eq!(done, Ok(sent), "{first_chunk} {desktop:?}");
        let expected: &[u8] = if sent { b"clipboard" } else { b"" };
        assert_eq!(socket.written, expected);
    }
}

struct PartialThenParkSocket {
    first_chunk: usize,
    written: Vec<u8>,
    polls: usize,
    parked: Arc<Mutex<Option<std::task::Waker>>>,
}

impl AsyncWrite for PartialThenParkSocket {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.polls += 1;
        if self.polls == 1 && self.first_chunk > 0 {
            let n = self.first_chunk.min(buf.len());
            self.written.extend_from_slice(&buf[..n]);
            return std::task::Poll::Ready(Ok(n));
        }
        if self.polls == 2 {
            *self.parked.lock().unwrap() = Some(cx.waker().clone());
            return std::task::Poll::Pending;
        }
        self.written.extend_from_slice(buf);
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn inapp_write_private_frame_aborts_transport_on_partial_write_during_epoch_or_privacy_switch(
) {
    let frame = EncodedFrame {
        sequence: 1,
        monitor_id: 0,
        width: 16,
        height: 16,
        timestamp_ms: 100,
        codec: VideoCodec::H264AnnexB,
        is_keyframe: true,
        rects: vec![],
        payload: vec![0, 0, 0, 1, 0x65, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70],
    };
    let wire = encode_video_frame(&frame, false).unwrap();
    let partial_len = 20usize;
    assert!(wire.len() > partial_len);

    // Test watch-notified pause, permanent gate close, and silent MediaGate epoch advance
    // racing poll_write: in every case offset > 0 must abort transport cleanly with zero
    // post-transition bytes emitted.
    for mode in ["privacy_pause", "gate_close", "silent_epoch_race"] {
        let gate = PrivacyGate::authenticated();
        let gen_cur = gate.generation();
        let parked = Arc::new(Mutex::new(None));
        let mut socket = PartialThenParkSocket {
            first_chunk: partial_len,
            written: Vec::new(),
            polls: 0,
            parked: parked.clone(),
        };
        let (res, ()) = tokio::join!(biased;
            write_private_frame(&mut socket, &wire, &gate, gen_cur, || true, true),
            async {
                while parked.lock().unwrap().is_none() {
                    tokio::task::yield_now().await;
                }
                match mode {
                    "privacy_pause" => gate.set(true),
                    "gate_close" => gate.close(),
                    "silent_epoch_race" => {
                        gate.media().bump_epoch_and_close();
                    }
                    _ => unreachable!(),
                }
                parked.lock().unwrap().take().unwrap().wake();
            }
        );
        let err = res.expect_err("partial frame write must abort transport on gate switch");
        assert_eq!(err, "Frame send failed", "mode={mode}");
        assert!(crate::transport::transient(&err), "mode={mode}");
        assert_eq!(
            socket.written,
            &wire[..partial_len],
            "mode={mode}: zero post-transition bytes may reach the socket"
        );
    }
}

#[test]
fn packet_batch_completes_started_multichunk_frame_across_retired_without_epoch_reset() {
    let frame = EncodedFrame {
        sequence: 7,
        monitor_id: 0,
        width: 16,
        height: 16,
        timestamp_ms: 42,
        codec: VideoCodec::DirtyRectBgraRaw,
        is_keyframe: true,
        rects: vec![DirtyRect {
            x: 0,
            y: 0,
            width: 16,
            height: 16,
            data_offset: 0,
            data_len: 1024,
        }],
        payload: vec![0x5a; 1024],
    };
    let parts = split_encoded_frame_chunks_tagged(&frame, 256).unwrap();
    assert!(parts.len() >= 4, "expected multi-chunk frame");

    // 1. Already-started batch (`sent_any == true`) finishes all remaining chunks
    //    even after DXGI invalidation flips `retired = true` at the same wire epoch.
    let delivery = Arc::new(pipeline::FrameDelivery::default());
    let mut started = PacketBatch {
        monitor_id: 0,
        generation: 0,
        sample: FrameSample::default(),
        picture: some_picture(),
        epoch: 3,
        delivery: delivery.clone(),
        sent_any: false,
        packets: parts.clone().into_iter(),
    };
    let mut assembler = MultiMonitorChunkAssembler::default();
    let chunk0 = started.next(true, 3, &[0, 1]).unwrap();
    assert!(assembler.push_wire_frame(&chunk0).unwrap().is_none());

    // Simulate Capture::invalidate() dropping FrameQueue (retired=true, same epoch & active_ids).
    delivery.retired.store(true, Ordering::Release);
    let mut decoded = None;
    let mut remaining = 0usize;
    while let Some(chunk) = started.next(true, 3, &[0, 1]) {
        remaining += 1;
        decoded = assembler.push_wire_frame(&chunk).unwrap();
    }
    assert_eq!(remaining, parts.len() - 1);
    let decoded = decoded.expect("viewer must assemble complete multi-chunk frame");
    assert_eq!(decoded.sequence, 7);
    assert_eq!(decoded.payload, frame.payload);

    // 2. An unstarted batch (`sent_any == false`) is still discarded once retired.
    let mut unstarted = PacketBatch {
        monitor_id: 0,
        generation: 0,
        sample: FrameSample::default(),
        picture: some_picture(),
        epoch: 3,
        delivery: delivery.clone(),
        sent_any: false,
        packets: parts.clone().into_iter(),
    };
    assert!(unstarted.next(true, 3, &[0, 1]).is_none());
    // The same without tags, after a change to another monitor.
    assert!(unstarted.next(false, 3, &[1]).is_none());

    // 3. A real wire epoch reset still drops remaining chunks even after chunk 0.
    let mut reset_batch = PacketBatch {
        monitor_id: 0,
        generation: 0,
        sample: FrameSample::default(),
        picture: some_picture(),
        epoch: 3,
        delivery: Arc::default(),
        sent_any: false,
        packets: parts.into_iter(),
    };
    assert!(reset_batch.next(true, 3, &[0, 1]).is_some());
    assert!(reset_batch.next(true, 4, &[0, 1]).is_none());
}

#[test]
fn memory_pressure_legacy_selection_drains_controls_and_retries_only_the_latest() {
    let (output, mut input) = channel();
    let mut capture = ready_capture(output);
    capture.tagged = false;
    capture.layout.push(MonitorInfo {
        id: 1,
        is_primary: false,
        ..capture.layout[0].clone()
    });
    let snapshot = SessionSnapshot {
        epoch: capture.epoch,
        desktop: DesktopKind::Default,
        active_ids: capture.active.clone(),
        monitors: capture.layout.clone(),
    };
    let bridge = Bridge {
        privacy: Arc::new(PrivacyGate::authenticated()),
        snapshot: watch::channel(Arc::new(snapshot)).0,
        layouts: watch::channel(capture.layout.clone()).0,
        refresh: Arc::default(),
    };
    capture.update_pressure(Pressure::Critical);
    let (tx, mut rx) = mpsc::channel(3);
    let start = Instant::now();
    let mut next_check = start;
    let mut quality = StreamQuality::new(QualityProfile::Auto, 60, capture.tagged, start);
    let mut deferred = None;
    let mut deferred_since = None;
    for (monitor_id, target_fps) in [(1, 24), (0, 12)] {
        tx.try_send(ControlCommand::SelectMonitor { monitor_id })
            .unwrap();
        tx.try_send(ControlCommand::SetViewOnly { view_only: true })
            .unwrap();
        tx.try_send(ControlCommand::SetQuality {
            profile: QualityProfile::Balanced,
            target_fps,
        })
        .unwrap();
        capture
            .drain_commands(
                &bridge,
                &mut rx,
                &mut deferred,
                &mut deferred_since,
                false,
                &mut next_check,
                &mut quality,
            )
            .unwrap();
        assert_eq!(
            quality.frame_settings(start),
            Ok((QualityProfile::Balanced, target_fps))
        );
        assert!(rx.is_empty() && input.boundaries.is_empty());
        assert_eq!(capture.active, [0]);
        // Recovery is still pending when the viewer changes its mind.
        capture.ready = false;
    }
    assert!(matches!(
        &deferred,
        Some(ControlCommand::SetActiveMonitors { monitor_ids }) if monitor_ids == &[0]
    ));
    capture.update_pressure(Pressure::Low);
    capture.ready = true;
    capture
        .drain_commands(
            &bridge,
            &mut rx,
            &mut deferred,
            &mut deferred_since,
            false,
            &mut next_check,
            &mut quality,
        )
        .unwrap();
    assert!(deferred.is_none() && deferred_since.is_none());
    let applied = input.boundaries.try_recv().unwrap();
    assert_eq!(applied.cause, MonitorChangeCause::Applied);
    assert_eq!(applied.ids, [0]);
    assert!(input.boundaries.is_empty());
}

#[test]
fn tagged_capture_defers_unready_valid_selection_and_preserves_ready_on_same_layout_transition() {
    let mut monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();
    monitors.push(MonitorInfo {
        id: 1,
        is_primary: false,
        ..monitors[0].clone()
    });
    let (output, mut input) = channel();
    let mut capture = Capture {
        source: MultiMonitorCaptureManager::new().unwrap(),
        output,
        active: vec![0],
        queues: HashMap::from([(0, FrameQueue::default())]),
        keys: HashSet::new(),
        retry: HashMap::new(),
        failing: HashMap::new(),
        retry_failures: HashMap::new(),
        changes: VecDeque::new(),
        epoch: 1,
        media_epoch: 1,
        ready: false,
        layout: monitors.clone(),
        tagged: true,
        cursor_state_negotiated: false,
        published_cursor: HashMap::new(),
    };

    // Valid split selection during startup/recovery (`!ready`) is deferred, not rejected.
    assert_eq!(capture.change(vec![0, 1], true).unwrap(), Some(vec![0, 1]));
    assert!(input.boundaries.try_recv().is_err());

    // Invalid monitor selection is rejected immediately even when `!ready`.
    assert_eq!(capture.change(vec![99], true).unwrap(), None);
    let rej = input.boundaries.try_recv().unwrap();
    assert_eq!(rej.cause, MonitorChangeCause::Rejected);
    assert_eq!(rej.code, Some(ErrorCode::ProtocolMismatch));

    // When defer budget expires (`defer_until_ready == false`), `!ready` rejects with CaptureUnavailable.
    assert_eq!(capture.change(vec![0, 1], false).unwrap(), None);
    let rej = input.boundaries.try_recv().unwrap();
    assert_eq!(rej.cause, MonitorChangeCause::Rejected);
    assert_eq!(rej.code, Some(ErrorCode::CaptureUnavailable));

    // Healthy capture session keeps `ready = true` across same-layout epoch transition / media refresh.
    capture.ready = true;
    capture.active = vec![0, 1];
    capture.transition(&state(2, DesktopKind::Default, monitors), 1);
    assert!(capture.ready);
    assert_eq!(capture.epoch, 2);
    assert_eq!(capture.source.epoch(), combined_video_epoch(2, 1));
    assert_eq!(capture.keys, HashSet::from([0, 1]));
    assert!(capture.queues.is_empty());
}

#[test]
fn recoverable_encode_errors_drop_frame_and_request_keyframe_without_killing_session() {
    for err in [
        CaptureError::AccessLost,
        CaptureError::DesktopSwitchAccessLost,
        CaptureError::DisplayModeChanged,
        CaptureError::Backend("dxgi".into()),
        CaptureError::EncodeFailed("payload limit".into()),
    ] {
        assert!(
            is_recoverable_encode_error(&err),
            "expected recoverable: {err}"
        );
    }
    assert!(!is_recoverable_encode_error(
        &CaptureError::UnsupportedFormat("bad".into())
    ));

    // Trigger an actual EncodeFailed (truncated BGRA buffer) through Encoders::encode.
    let mut encoders = Encoders::default();
    let bad_slot = Arc::new(Mutex::new(Some(PendingFrame {
        capture_us: 0,
        image: RawFrame {
            sequence: 0,
            monitor_id: 0,
            width: 32,
            height: 32,
            stride: 128,
            timestamp_ms: 1,
            bgra: vec![0; 16], // intentionally too short -> EncodeFailed
            dirty_rects: vec![],
            cursor: None,
            cursor_rect: None,
        },
        key: false,
        profile: QualityProfile::SharpText,
        fps: 30,
        coalesced_span: 0,
        idle_at: None,
        source: PictureSource::default(),
    })));
    let outcome = encoders.encode(bad_slot, true, 0).unwrap();
    assert!(matches!(outcome, EncodeOutcome::Dropped(0)));
    assert!(encoders.force_key.contains(&0));
    assert_eq!(encoders.sequences.get(&0).copied().unwrap_or(0), 0);

    // Subsequent valid frame is automatically promoted to a keyframe at sequence 1.
    let mut source = MockFrameSource::new(32, 32);
    source.select_monitor(0).unwrap();
    let good_slot = Arc::new(Mutex::new(Some(PendingFrame {
        capture_us: 0,
        image: source.capture_frame(0).unwrap().unwrap(),
        key: false,
        profile: QualityProfile::SharpText,
        fps: 30,
        coalesced_span: 0,
        idle_at: None,
        source: PictureSource::default(),
    })));
    let EncodeOutcome::Packets { packets, .. } = encoders.encode(good_slot, true, 0).unwrap()
    else {
        panic!("expected recovery keyframe packets");
    };
    let mut assembler = MultiMonitorChunkAssembler::default();
    let mut frame = None;
    for packet in packets {
        frame = assembler.push_wire_frame(&packet).unwrap();
    }
    let frame = frame.unwrap();
    assert_eq!(frame.sequence, 1);
    assert!(frame.is_keyframe);
    assert!(!encoders.force_key.contains(&0));
}

#[test]
fn refresh_media_epoch_and_transitions_invalidate_capture_source_epoch() {
    let mut monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();
    monitors.push(MonitorInfo {
        id: 1,
        is_primary: false,
        ..monitors[0].clone()
    });
    let (output, _input) = channel();
    let mut capture = Capture {
        source: MultiMonitorCaptureManager::new().unwrap(),
        output,
        active: vec![0, 1],
        queues: HashMap::from([(0, FrameQueue::default())]),
        keys: HashSet::new(),
        retry: HashMap::from([(1, Instant::now() + Duration::from_millis(50))]),
        failing: HashMap::new(),
        retry_failures: HashMap::new(),
        changes: VecDeque::new(),
        epoch: 1,
        media_epoch: 2,
        ready: true,
        layout: monitors.clone(),
        tagged: true,
        cursor_state_negotiated: false,
        published_cursor: HashMap::new(),
    };

    // Rapid pause/resume within a single capture tick invokes refresh_media_epoch(4):
    // must advance `source.epoch()` via `invalidate_epoch(...)` so `force_snapshot` cannot
    // return a cached pre-pause `last_frame`, while keeping healthy `ready = true` and `retry`.
    let delivery = capture.queues[&0].delivery.clone();
    capture.refresh_media_epoch(4);
    assert!(capture.ready, "refresh_media_epoch must preserve ready");
    assert_eq!(capture.media_epoch, 4);
    assert_eq!(
        capture.source.epoch(),
        combined_video_epoch(1, 4),
        "refresh_media_epoch must call source.invalidate_epoch"
    );
    assert!(delivery.retired.load(Ordering::Acquire));
    assert!(capture.queues.is_empty());
    assert_eq!(capture.keys, HashSet::from([0, 1]));
    assert!(capture.retry.contains_key(&1));

    // Same-layout transition updates both wire epoch and capture source epoch.
    capture.transition(&state(2, DesktopKind::Default, monitors), 4);
    assert!(capture.ready);
    assert_eq!(capture.source.epoch(), combined_video_epoch(2, 4));

    // Full invalidation drops `ready` and updates capture source epoch.
    capture.invalidate(5);
    assert!(!capture.ready);
    assert_eq!(capture.media_epoch, 5);
    assert_eq!(capture.source.epoch(), combined_video_epoch(2, 5));
    assert!(capture.retry.is_empty());
}

struct InAppPacketRecorderWriter<F> {
    raw: Vec<u8>,
    packets: Arc<Mutex<Vec<Vec<u8>>>>,
    video_chunks: usize,
    on_first_video_chunk: Option<F>,
    notify: Arc<tokio::sync::Notify>,
}

impl<F: FnOnce() + Unpin> AsyncWrite for InAppPacketRecorderWriter<F> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.raw.extend_from_slice(buf);
        let mut extracted = false;
        while self.raw.len() >= FRAME_HEADER_LEN {
            let len =
                u32::from_be_bytes([self.raw[8], self.raw[9], self.raw[10], self.raw[11]]) as usize;
            let total = FRAME_HEADER_LEN + len;
            if self.raw.len() < total {
                break;
            }
            let packet: Vec<u8> = self.raw.drain(..total).collect();
            let is_video = packet[6] == FrameKind::Video as u8;
            self.packets.lock().unwrap().push(packet);
            extracted = true;
            if is_video {
                self.video_chunks += 1;
                if self.video_chunks == 1 {
                    if let Some(cb) = self.on_first_video_chunk.take() {
                        cb();
                    }
                }
            }
        }
        if extracted {
            self.notify.notify_waiters();
        }
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

fn noisy_inapp_pending(seq: u64, seed: u64) -> PendingFrame {
    let (w, h) = (160u32, 160u32);
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    let mut x = seed ^ 0x9e37_79b9_7f4a_7c15;
    for chunk in bgra.as_chunks_mut::<8>().0 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        chunk.copy_from_slice(&x.to_le_bytes());
    }
    PendingFrame {
        capture_us: 10,
        image: RawFrame {
            sequence: seq,
            monitor_id: 0,
            width: w,
            height: h,
            stride: w * 4,
            timestamp_ms: seq,
            bgra,
            dirty_rects: vec![],
            cursor: None,
            cursor_rect: None,
        },
        key: true,
        profile: QualityProfile::SharpText,
        fps: 30,
        coalesced_span: 0,
        idle_at: None,
        source: PictureSource::default(),
    }
}

fn inapp_policy_layout_msg(
    epoch: u64,
    monitors: &[MonitorInfo],
    availability: DisplayAvailability,
    can_add_virtual: bool,
    reason: Option<&str>,
) -> WireMessage {
    WireMessage::MonitorLayoutChanged {
        epoch,
        monitors: monitors.to_vec(),
        active_ids: if availability == DisplayAvailability::Ready {
            monitors.iter().map(|m| m.id).collect()
        } else {
            vec![]
        },
        availability,
        managed_ids: vec![],
        can_add_virtual,
        vdd_unavailable_reason: reason.map(str::to_owned),
        can_remove_virtual: false,
    }
}

#[tokio::test]
async fn same_epoch_policy_layout_defers_until_multichunk_frame_finishes_for_new_and_legacy_viewers(
) {
    let (output, mut input) = channel();
    input.privacy = Arc::new(PrivacyGate::authenticated());
    let (resp_tx, resp_rx) = mpsc::channel(8);
    let (_clipboard, frames) = crate::clipboard::channel();
    let monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
    let (snapshot, _) = watch::channel(Arc::new(state(0, DesktopKind::Default, monitors.clone())));

    let mut q = FrameQueue::default();
    assert!(q.push(&output.frames, noisy_inapp_pending(1, 505)).unwrap());
    assert!(q.push(&output.frames, noisy_inapp_pending(2, 606)).unwrap());

    let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let inject_tx = resp_tx.clone();
    let inject_monitors = monitors.clone();
    let mut writer = InAppPacketRecorderWriter {
        raw: Vec::new(),
        packets: packets.clone(),
        video_chunks: 0,
        on_first_video_chunk: Some(move || {
            // Two same-epoch policy-only updates arrive mid-frame right after chunk 0.
            inject_tx
                .try_send(inapp_policy_layout_msg(
                    0,
                    &inject_monitors,
                    DisplayAvailability::Ready,
                    false,
                    Some("policyDisabled"),
                ))
                .unwrap();
            inject_tx
                .try_send(inapp_policy_layout_msg(
                    0,
                    &inject_monitors,
                    DisplayAvailability::Ready,
                    true,
                    None,
                ))
                .unwrap();
        }),
        notify: notify.clone(),
    };

    let wait_two_frames = async {
        loop {
            {
                let captured = packets.lock().unwrap();
                let mut asm = MultiMonitorChunkAssembler::default();
                let mut done = 0usize;
                for pkt in captured.iter() {
                    if pkt[6] == FrameKind::Video as u8
                        && asm.push_wire_frame(pkt).unwrap().is_some()
                    {
                        done += 1;
                    }
                }
                if done >= 2 {
                    return;
                }
            }
            notify.notified().await;
        }
    };

    tokio::select! {
        res = write_packets(&mut writer, input, resp_rx, &snapshot, true, frames, |_, _| Ok(true)) => {
            panic!("in-app writer unexpectedly stopped: {res:?}");
        }
        res = timeout(Duration::from_secs(3), wait_two_frames) => res.unwrap(),
    }

    let captured = packets.lock().unwrap().clone();
    // Both new viewers (no reset on policy_only) AND legacy v1.1/v1.2.0 viewers (reset on
    // every MonitorLayoutChanged) must assemble both frames with zero chunk sequence errors.
    for legacy_reset_on_every_layout in [false, true] {
        let mut asm = MultiMonitorChunkAssembler::default();
        let mut completed_seqs = Vec::new();
        let mut layouts = Vec::new();
        let mut video_chunk_count = 0usize;
        for pkt in &captured {
            match pkt[6] {
                k if k == FrameKind::Video as u8 => {
                    video_chunk_count += 1;
                    if let Some(frame) = asm.push_wire_frame(pkt).unwrap_or_else(|e| {
                        panic!("legacy={legacy_reset_on_every_layout}: viewer chunk error: {e}")
                    }) {
                        completed_seqs.push(frame.sequence);
                    }
                }
                k if k == FrameKind::Control as u8 => {
                    if let WireMessage::MonitorLayoutChanged {
                        epoch,
                        availability,
                        can_add_virtual,
                        ..
                    } = decode_wire_message(pkt).unwrap().0
                    {
                        if legacy_reset_on_every_layout
                            || epoch > 0
                            || availability != DisplayAvailability::Ready
                        {
                            asm = MultiMonitorChunkAssembler::default();
                        }
                        layouts.push((completed_seqs.len(), can_add_virtual));
                    }
                }
                _ => {}
            }
        }
        assert!(video_chunk_count >= 6);
        assert_eq!(completed_seqs, vec![1, 2]);
        assert_eq!(layouts, vec![(1, true)]);
    }
}

#[tokio::test]
async fn an_elevated_window_never_cuts_the_frame_on_its_way() {
    let (output, mut input) = channel();
    input.privacy = Arc::new(PrivacyGate::authenticated());
    let (resp_tx, resp_rx) = mpsc::channel(8);
    let (_clipboard, frames) = crate::clipboard::channel();
    let monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
    let (snapshot, _) = watch::channel(Arc::new(state(0, DesktopKind::Default, monitors.clone())));

    let mut q = FrameQueue::default();
    assert!(q.push(&output.frames, noisy_inapp_pending(1, 505)).unwrap());
    assert!(q.push(&output.frames, noisy_inapp_pending(2, 606)).unwrap());

    let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let inject_tx = resp_tx.clone();
    let mut writer = InAppPacketRecorderWriter {
        raw: Vec::new(),
        packets: packets.clone(),
        video_chunks: 0,
        on_first_video_chunk: Some(move || {
            // The elevated window loses the front again within one frame.
            for blocked in [true, false] {
                inject_tx
                    .try_send(WireMessage::DesktopStateChanged {
                        epoch: 0,
                        desktop: DesktopKind::Default,
                        controllable: !blocked,
                        uipi_blocked: blocked,
                    })
                    .unwrap();
            }
        }),
        notify: notify.clone(),
    };

    let wait_two_frames = async {
        loop {
            {
                let captured = packets.lock().unwrap();
                let mut asm = MultiMonitorChunkAssembler::default();
                let mut done = 0usize;
                for pkt in captured.iter() {
                    if pkt[6] == FrameKind::Video as u8
                        && asm.push_wire_frame(pkt).unwrap().is_some()
                    {
                        done += 1;
                    }
                }
                if done >= 2 {
                    return;
                }
            }
            notify.notified().await;
        }
    };

    tokio::select! {
        res = write_packets(&mut writer, input, resp_rx, &snapshot, true, frames, |_, _| Ok(true)) => {
            panic!("in-app writer unexpectedly stopped: {res:?}");
        }
        res = timeout(Duration::from_secs(3), wait_two_frames) => res.unwrap(),
    }

    let captured = packets.lock().unwrap().clone();
    let mut asm = MultiMonitorChunkAssembler::default();
    let mut frames = Vec::new();
    let mut notices = Vec::new();
    for pkt in &captured {
        if pkt[6] == FrameKind::Video as u8 {
            frames.extend(asm.push_wire_frame(pkt).unwrap().map(|f| f.sequence));
        } else if let WireMessage::DesktopStateChanged { uipi_blocked, .. } =
            decode_wire_message(pkt).unwrap().0
        {
            // A released viewer starts clean here, so no frame may be under way.
            asm = MultiMonitorChunkAssembler::default();
            notices.push((frames.len(), uipi_blocked));
        }
    }
    assert_eq!(frames, vec![1, 2]);
    assert_eq!(notices, vec![(1, false)]);
}

#[tokio::test]
async fn urgent_control_preempts_in_flight_multichunk_frame_and_preserves_transition_order() {
    let (output, mut input) = channel();
    input.privacy = Arc::new(PrivacyGate::authenticated());
    let (resp_tx, resp_rx) = mpsc::channel(8);
    let (_clipboard, frames) = crate::clipboard::channel();
    let monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
    let (snapshot, _) = watch::channel(Arc::new(state(0, DesktopKind::Default, monitors.clone())));

    let mut q0 = FrameQueue::default();
    assert!(q0
        .push(&output.frames, noisy_inapp_pending(1, 707))
        .unwrap());

    let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let inject_tx = resp_tx.clone();
    let inject_monitors = monitors.clone();
    let snapshot_for_cb = snapshot.clone();
    let frames_tx = output.frames.clone();
    let q1_holder: Arc<Mutex<Option<FrameQueue>>> = Arc::new(Mutex::new(None));
    let q1_for_cb = q1_holder.clone();

    let mut writer = InAppPacketRecorderWriter {
        raw: Vec::new(),
        packets: packets.clone(),
        video_chunks: 0,
        on_first_video_chunk: Some(move || {
            // Queue a same-epoch policy-only layout (deferred), immediately followed by a full
            // epoch-1 transition: DesktopStateChanged(1) -> MonitorLayoutChanged(1) -> StateBarrier(1).
            inject_tx
                .try_send(inapp_policy_layout_msg(
                    0,
                    &inject_monitors,
                    DisplayAvailability::Ready,
                    true,
                    None,
                ))
                .unwrap();
            inject_tx
                .try_send(WireMessage::DesktopStateChanged {
                    desktop: DesktopKind::Default,
                    controllable: true,
                    epoch: 1,
                    uipi_blocked: false,
                })
                .unwrap();
            inject_tx
                .try_send(inapp_policy_layout_msg(
                    1,
                    &inject_monitors,
                    DisplayAvailability::Ready,
                    false,
                    Some("policyDisabled"),
                ))
                .unwrap();
            inject_tx
                .try_send(WireMessage::StateBarrier { epoch: 1 })
                .unwrap();
            snapshot_for_cb.send_replace(Arc::new(state(1, DesktopKind::Default, inject_monitors)));
            let mut q1 = FrameQueue {
                generation: 0,
                epoch: 1,
                pending: None,
                unchanged: false,
                idle_at: None,
                delivery: Arc::default(),
            };
            assert!(q1.push(&frames_tx, noisy_inapp_pending(2, 808)).unwrap());
            *q1_for_cb.lock().unwrap() = Some(q1);
        }),
        notify: notify.clone(),
    };

    let wait_epoch1_frame = async {
        loop {
            {
                let captured = packets.lock().unwrap();
                let mut asm = MultiMonitorChunkAssembler::default();
                let mut saw_barrier = false;
                for pkt in captured.iter() {
                    match pkt[6] {
                        k if k == FrameKind::Control as u8 => {
                            match decode_wire_message(pkt).unwrap().0 {
                                WireMessage::DesktopStateChanged { epoch: 1, .. } => {
                                    asm = MultiMonitorChunkAssembler::default();
                                }
                                WireMessage::StateBarrier { epoch: 1 } => {
                                    saw_barrier = true;
                                }
                                _ => {}
                            }
                        }
                        k if k == FrameKind::Video as u8
                            && saw_barrier
                            && asm.push_wire_frame(pkt).unwrap().is_some() =>
                        {
                            return;
                        }
                        _ => {}
                    }
                }
            }
            notify.notified().await;
        }
    };

    tokio::select! {
        res = write_packets(&mut writer, input, resp_rx, &snapshot, true, frames, |_, _| Ok(true)) => {
            panic!("in-app writer unexpectedly stopped: {res:?}");
        }
        res = timeout(Duration::from_secs(3), wait_epoch1_frame) => res.unwrap(),
    }
    drop(q1_holder);

    let captured = packets.lock().unwrap().clone();
    let mut events = Vec::new();
    let mut asm = MultiMonitorChunkAssembler::default();
    let mut pre_transition_chunks = 0usize;
    let mut post_transition_frames = 0usize;
    let mut transitioned = false;
    for pkt in &captured {
        match pkt[6] {
            k if k == FrameKind::Video as u8 => {
                if !transitioned {
                    pre_transition_chunks += 1;
                }
                if asm.push_wire_frame(pkt).unwrap().is_some() && transitioned {
                    post_transition_frames += 1;
                }
            }
            k if k == FrameKind::Control as u8 => match decode_wire_message(pkt).unwrap().0 {
                WireMessage::DesktopStateChanged { epoch, .. } => {
                    transitioned = true;
                    asm = MultiMonitorChunkAssembler::default();
                    events.push(format!("desktop:{epoch}"));
                }
                WireMessage::MonitorLayoutChanged {
                    epoch,
                    can_add_virtual,
                    ..
                } => {
                    events.push(format!("layout:{epoch}:{can_add_virtual}"));
                }
                WireMessage::StateBarrier { epoch } => {
                    events.push(format!("barrier:{epoch}"));
                }
                _ => {}
            },
            _ => {}
        }
    }
    // Urgent DesktopStateChanged(1) preempted after chunk 0, cleared pending and the stale
    // epoch-0 deferred policy layout, and preserved exact transition order before epoch-1 video.
    assert_eq!(pre_transition_chunks, 1);
    assert_eq!(events, vec!["desktop:1", "layout:1:false", "barrier:1"]);
    assert_eq!(post_transition_frames, 1);
}

#[tokio::test]
async fn a_picture_that_was_cut_off_is_never_continued_with_the_next_one() {
    // A pause ends the first picture after one chunk. `told`: the viewer hears of it.
    for told in [true, false] {
        let (output, mut input) = channel();
        let gate = Arc::new(PrivacyGate::authenticated());
        input.privacy = gate.clone();
        let (responses, rx) = mpsc::channel(8);
        let (_clipboard, frames) = crate::clipboard::channel();
        let monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
        let (snapshot, _) = watch::channel(Arc::new(state(0, DesktopKind::Default, monitors)));
        let mut first = FrameQueue::default();
        assert!(first
            .push(&output.frames, noisy_inapp_pending(1, 505))
            .unwrap());

        let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let next: Arc<Mutex<Option<FrameQueue>>> = Arc::default();
        let (keep, queue, replies) = (next.clone(), output.frames.clone(), responses.clone());
        let mut writer = InAppPacketRecorderWriter {
            raw: Vec::new(),
            packets: packets.clone(),
            video_chunks: 0,
            on_first_video_chunk: Some(move || {
                gate.set(true);
                gate.set(false);
                if told {
                    let resumed = WireMessage::HostPrivacyState {
                        paused: false,
                        epoch: 0,
                    };
                    replies.try_send(resumed).unwrap();
                }
                let mut second = FrameQueue::default();
                second.generation = gate.generation();
                assert!(second.push(&queue, noisy_inapp_pending(2, 606)).unwrap());
                *keep.lock().unwrap() = Some(second);
            }),
            notify: notify.clone(),
        };
        let second_shown = async {
            loop {
                {
                    let mut viewer = MultiMonitorChunkAssembler::default();
                    for packet in packets.lock().unwrap().iter() {
                        if packet[6] != FrameKind::Video as u8 {
                            if matches!(
                                decode_wire_message(packet).unwrap().0,
                                WireMessage::HostPrivacyState { .. }
                            ) {
                                viewer = MultiMonitorChunkAssembler::default();
                            }
                        } else if viewer.push_wire_frame(packet).unwrap().is_some() {
                            return;
                        }
                    }
                }
                notify.notified().await;
            }
        };
        tokio::select! {
            result = write_packets(&mut writer, input, rx, &snapshot, true, frames, |_, _| Ok(true)) => {
                assert!(!told, "{result:?}");
                assert_eq!(result.unwrap_err(), PICTURE_STALLED);
            }
            shown = timeout(Duration::from_secs(3), second_shown) => {
                shown.unwrap();
                assert!(told, "the viewer cannot tell where the new picture begins");
            }
        }
        drop(responses);
    }
}

/// Another message is on its way while a pause begins and ends, so the writer sees only
/// that the pause is over.
#[test]
fn a_viewer_hears_of_a_pause_that_ended_while_the_socket_was_busy() {
    let gate = PrivacyGate::authenticated();
    let mut changes = gate.subscribe();
    gate.set(true);
    gate.set(false);
    assert!(changes.has_changed().unwrap());
    changes.mark_unchanged();
    assert!(!changes.has_changed().unwrap() && !gate.paused());

    let kinds = |messages: Vec<WireMessage>| -> Vec<&str> {
        messages
            .iter()
            .map(|message| match message {
                WireMessage::HostPrivacyState { paused: true, .. } => "pause",
                WireMessage::HostPrivacyState { paused: false, .. } => "resume",
                WireMessage::DesktopStateChanged {
                    desktop: DesktopKind::ScreenSaver,
                    controllable: false,
                    uipi_blocked: false,
                    ..
                } => "covered",
                WireMessage::DesktopStateChanged {
                    desktop: DesktopKind::Default,
                    ..
                } => "back",
                WireMessage::StateBarrier { .. } => "barrier",
                other => panic!("{other:?}"),
            })
            .collect()
    };
    let mut info = crate::transport::test_session().info;
    let mut current = SessionSnapshot::initial(&info);
    current.active_ids = vec![0];
    let told = |info: &SessionInfoDto, paused, cut: &[u32]| {
        let mut cut_off = HashSet::from_iter(cut.iter().copied());
        let messages = pause_messages(info, &current, paused, &mut cut_off);
        (kinds(messages), cut_off.len())
    };

    info.capabilities.retain(|c| c != EXT_HOST_PRIVACY_PAUSE);
    assert!(negotiated(&info, EXT_DESKTOP_STATE));
    for blocked in [false, true] {
        info.uipi_blocked = blocked;
        // The first part of a picture is out: it has to start over before the next one.
        assert_eq!(
            told(&info, gate.paused(), &[0]),
            (vec!["covered", "back", "barrier"], 0)
        );
        // Nothing to start over with.
        assert_eq!(told(&info, false, &[]), (vec!["back", "barrier"], 0));
    }
    assert_eq!(told(&info, true, &[0]), (vec!["covered"], 0));

    // A viewer with the pause message starts over with its end too.
    info.capabilities.push(EXT_HOST_PRIVACY_PAUSE.into());
    assert_eq!(told(&info, false, &[0]), (vec!["resume"], 0));

    // Without either of them nothing can tell the viewer.
    info.capabilities.clear();
    assert_eq!(told(&info, false, &[0]), (vec![], 1));
}

#[test]
fn only_a_begun_picture_is_cut_off_and_untagged_ones_share_a_stream() {
    let batch = |monitor_id, sent_any| {
        Some(PacketBatch {
            monitor_id,
            generation: 0,
            sample: FrameSample::default(),
            picture: some_picture(),
            epoch: 0,
            delivery: Arc::default(),
            sent_any,
            packets: vec![vec![1]].into_iter(),
        })
    };
    let mut cut_off = HashSet::new();
    abandon(&mut batch(3, false), true, &mut cut_off);
    abandon(&mut None, true, &mut cut_off);
    assert!(cut_off.is_empty());
    abandon(&mut batch(3, true), true, &mut cut_off);
    assert!(cut_off.contains(&batch(3, false).unwrap().stream(true)));
    assert!(!cut_off.contains(&batch(4, false).unwrap().stream(true)));
    cut_off.clear();
    abandon(&mut batch(3, true), false, &mut cut_off);
    assert!(cut_off.contains(&batch(4, false).unwrap().stream(false)));
}

#[tokio::test]
async fn a_monitor_change_is_answered_while_a_policy_notice_waits_for_a_large_picture() {
    let (output, mut input) = channel();
    input.privacy = Arc::new(PrivacyGate::authenticated());
    let (resp_tx, resp_rx) = mpsc::channel(8);
    let (_clipboard, frames) = crate::clipboard::channel();
    let mut monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
    monitors.push(MonitorInfo {
        id: 1,
        is_primary: false,
        origin_x: 160,
        ..monitors[0].clone()
    });
    let (snapshot, _) = watch::channel(Arc::new(state(0, DesktopKind::Default, monitors.clone())));
    let mut q = FrameQueue::default();
    assert!(q.push(&output.frames, noisy_inapp_pending(1, 505)).unwrap());

    let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let (policy_tx, boundary_tx) = (resp_tx.clone(), output.boundaries.clone());
    let mut writer = InAppPacketRecorderWriter {
        raw: Vec::new(),
        packets: packets.clone(),
        video_chunks: 0,
        on_first_video_chunk: Some(move || {
            let ready = DisplayAvailability::Ready;
            let notice = inapp_policy_layout_msg(0, &monitors, ready, true, None);
            policy_tx.try_send(notice).unwrap();
            let boundary = Boundary {
                epoch: 0,
                ids: vec![0, 1],
                cause: MonitorChangeCause::Applied,
                code: None,
            };
            assert!(boundary_tx.try_send(boundary).is_ok());
        }),
        notify: notify.clone(),
    };
    // What the viewer gets, with the number of pictures that were complete before it.
    let seen = || {
        let mut asm = MultiMonitorChunkAssembler::default();
        let (mut pictures, mut seen) = (0, vec![]);
        for packet in packets.lock().unwrap().iter() {
            if packet[6] == FrameKind::Video as u8 {
                pictures += usize::from(asm.push_wire_frame(packet).unwrap().is_some());
                continue;
            }
            match decode_wire_message(packet).map(|(message, _)| message) {
                Ok(WireMessage::ActiveMonitors { monitor_ids, .. }) => {
                    seen.push(("answer", pictures, monitor_ids));
                }
                Ok(WireMessage::MonitorLayoutChanged { active_ids, .. }) => {
                    seen.push(("notice", pictures, active_ids));
                }
                _ => {}
            }
        }
        seen
    };
    let both = async {
        while seen().len() < 2 {
            notify.notified().await;
        }
    };
    let apply = |_, ids: Vec<u32>| {
        snapshot.send_modify(|s| {
            let mut next = SessionSnapshot::clone(s);
            next.active_ids = ids;
            *s = Arc::new(next);
        });
        Ok(true)
    };
    tokio::select! {
        res = write_packets(&mut writer, input, resp_rx, &snapshot, true, frames, apply) => {
            panic!("in-app writer unexpectedly stopped: {res:?}");
        }
        res = timeout(Duration::from_secs(3), both) => res.unwrap(),
    }
    let expected = [("answer", 0, vec![0, 1]), ("notice", 1, vec![0, 1])];
    assert_eq!(seen(), expected);
}

#[tokio::test]
async fn inapp_same_epoch_policy_layout_refreshes_stale_active_ids_from_live_snapshot() {
    let (output, mut input) = channel();
    input.privacy = Arc::new(PrivacyGate::authenticated());
    let (resp_tx, resp_rx) = mpsc::channel(8);
    let (_clipboard, frames) = crate::clipboard::channel();
    let mut monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
    monitors.push(MonitorInfo {
        id: 1,
        name: "VDD-2".into(),
        is_primary: false,
        origin_x: 160,
        ..monitors[0].clone()
    });
    let mut live = state(1, DesktopKind::Default, monitors.clone());
    live.active_ids = vec![0, 1];
    let (snapshot, _) = watch::channel(Arc::new(live));

    resp_tx
        .send(WireMessage::DesktopStateChanged {
            epoch: 1,
            desktop: DesktopKind::Default,
            controllable: true,
            uipi_blocked: false,
        })
        .await
        .unwrap();
    resp_tx
        .send(WireMessage::MonitorLayoutChanged {
            epoch: 1,
            monitors: monitors.clone(),
            active_ids: vec![0],
            availability: DisplayAvailability::Ready,
            managed_ids: vec![],
            can_add_virtual: true,
            vdd_unavailable_reason: None,
            can_remove_virtual: false,
        })
        .await
        .unwrap();

    let mut q = FrameQueue::default();
    q.epoch = 1;
    assert!(q.push(&output.frames, noisy_inapp_pending(1, 808)).unwrap());

    let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let inject_tx = resp_tx.clone();
    let inject_monitors = monitors.clone();
    let mut writer = InAppPacketRecorderWriter {
        raw: Vec::new(),
        packets: packets.clone(),
        video_chunks: 0,
        on_first_video_chunk: Some(move || {
            inject_tx
                .try_send(WireMessage::MonitorLayoutChanged {
                    epoch: 1,
                    monitors: inject_monitors,
                    active_ids: vec![0],
                    availability: DisplayAvailability::Ready,
                    managed_ids: vec![1],
                    can_add_virtual: true,
                    vdd_unavailable_reason: None,
                    can_remove_virtual: true,
                })
                .unwrap();
        }),
        notify: notify.clone(),
    };

    let wait_two_layouts = async {
        loop {
            {
                let captured = packets.lock().unwrap();
                let count = captured
                    .iter()
                    .filter(|p| {
                        p[6] == FrameKind::Control as u8
                            && matches!(
                                decode_wire_message(p).ok().map(|(m, _)| m),
                                Some(WireMessage::MonitorLayoutChanged { .. })
                            )
                    })
                    .count();
                if count >= 2 {
                    return;
                }
            }
            notify.notified().await;
        }
    };

    tokio::select! {
        res = write_packets(&mut writer, input, resp_rx, &snapshot, true, frames, |_, _| Ok(true)) => {
            panic!("in-app writer unexpectedly stopped: {res:?}");
        }
        res = tokio::time::timeout(Duration::from_secs(3), wait_two_layouts) => res.unwrap(),
    }

    let layouts: Vec<Vec<u32>> = packets
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p[6] == FrameKind::Control as u8)
        .filter_map(|p| match decode_wire_message(p).ok()?.0 {
            WireMessage::MonitorLayoutChanged { active_ids, .. } => Some(active_ids),
            _ => None,
        })
        .collect();
    assert_eq!(
        layouts,
        vec![vec![0, 1], vec![0, 1]],
        "in-app host must refresh stale active_ids on same-epoch policy layouts"
    );
}

#[test]
fn inapp_capture_sequence_gap_triggers_full_tile_diff_without_leaving_ghost_pixels() {
    use tailnet_desk_capture::{decode_dirty_rect_frame, RectHint};

    let (w, h) = (128u32, 128u32);
    let bg = [10u8, 20, 30, 255].repeat((w * h) as usize);
    let mut bg_with_cursor = bg.clone();
    bg_with_cursor[(4 * w as usize + 4) * 4..(4 * w as usize + 4) * 4 + 4]
        .copy_from_slice(&[255, 255, 255, 255]);

    let mut encoders = Encoders::default();
    let slot1 = Arc::new(Mutex::new(Some(PendingFrame {
        capture_us: 1,
        image: RawFrame {
            sequence: 10,
            monitor_id: 0,
            width: w,
            height: h,
            stride: w * 4,
            timestamp_ms: 1,
            bgra: bg_with_cursor,
            dirty_rects: vec![],
            cursor: None,
            cursor_rect: None,
        },
        key: true,
        profile: QualityProfile::SharpText,
        fps: 60,
        coalesced_span: 0,
        idle_at: None,
        source: PictureSource::default(),
    })));
    let EncodeOutcome::Packets { packets: pkts1, .. } = encoders.encode(slot1, true, 0).unwrap()
    else {
        panic!("expected keyframe packets");
    };
    let mut asm = MultiMonitorChunkAssembler::default();
    let mut frame1 = None;
    for p in pkts1 {
        frame1 = asm.push_wire_frame(&p).unwrap();
    }
    let mut canvas = vec![0u8; (w * h * 4) as usize];
    decode_dirty_rect_frame(&frame1.unwrap(), &mut canvas, w, h).unwrap();

    let mut bg_next = bg.clone();
    bg_next[(100 * w as usize + 100) * 4..(100 * w as usize + 100) * 4 + 4]
        .copy_from_slice(&[99, 88, 77, 255]);
    let slot3 = Arc::new(Mutex::new(Some(PendingFrame {
        capture_us: 1,
        image: RawFrame {
            sequence: 12,
            monitor_id: 0,
            width: w,
            height: h,
            stride: w * 4,
            timestamp_ms: 3,
            bgra: bg_next,
            dirty_rects: vec![RectHint {
                x: 100,
                y: 100,
                width: 4,
                height: 4,
            }],
            cursor: None,
            cursor_rect: None,
        },
        key: false,
        profile: QualityProfile::SharpText,
        fps: 60,
        coalesced_span: 0,
        idle_at: None,
        source: PictureSource::default(),
    })));
    let EncodeOutcome::Packets { packets: pkts3, .. } = encoders.encode(slot3, true, 0).unwrap()
    else {
        panic!("expected delta packets");
    };
    let mut frame3 = None;
    for p in pkts3 {
        frame3 = asm.push_wire_frame(&p).unwrap();
    }
    decode_dirty_rect_frame(&frame3.unwrap(), &mut canvas, w, h).unwrap();
    assert_eq!(
        &canvas[(4 * w as usize + 4) * 4..(4 * w as usize + 4) * 4 + 3],
        &[10, 20, 30],
        "in-app capture sequence gap (10 -> 12) must clear stale dirty hints and erase old pixel at (4,4)"
    );
}

#[test]
fn a_screen_that_cannot_be_captured_again_takes_no_input() {
    let monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();
    let initial = state(0, DesktopKind::Default, monitors.clone());
    let privacy = Arc::new(PrivacyGate::authenticated());
    let bridge = Bridge {
        privacy: privacy.clone(),
        snapshot: watch::channel(Arc::new(initial)).0,
        layouts: watch::channel(monitors.clone()).0,
        refresh: Arc::default(),
    };
    let (output, _input) = channel();
    let unseen = output.unseen.clone();
    // No screen is open in this source, so opening one again fails.
    let mut capture = Capture {
        source: MultiMonitorCaptureManager::new().unwrap(),
        output,
        active: vec![0, 1],
        queues: HashMap::new(),
        keys: HashSet::new(),
        retry: HashMap::from([(1, Instant::now())]),
        failing: HashMap::new(),
        retry_failures: HashMap::new(),
        changes: VecDeque::new(),
        epoch: 0,
        media_epoch: privacy.media_epoch(),
        ready: true,
        layout: monitors,
        tagged: true,
        cursor_state_negotiated: false,
        published_cursor: HashMap::new(),
    };
    let generation = privacy.generation();
    let produced = capture.poll(1, QualityProfile::Balanced, 30, &privacy, generation);
    assert_eq!(produced, Ok(false));
    assert!(unseen.hides(Some(1), &[0, 1]) && !unseen.hides(Some(0), &[0, 1]));

    // The whole selection is waiting to be opened again, and that did not work either.
    capture.ready = false;
    capture.refresh(&bridge, true, &mut false).unwrap();
    assert!(!capture.ready);
    assert!(unseen.hides(Some(0), &[0, 1]));
}

/// The device opens again every time, but no picture ever comes. The viewer sees an old one.
#[tokio::test]
async fn a_capture_that_keeps_failing_blocks_input_until_there_is_a_picture() {
    use tailnet_desk_input::{InputError, InputInjector, VirtualDesktopBounds};
    struct Count(Arc<Mutex<u32>>);
    impl InputInjector for Count {
        fn inject(
            &mut self,
            _: &InputEvent,
            _: &[MonitorInfo],
            _: &VirtualDesktopBounds,
        ) -> Result<(), InputError> {
            *self.0.lock().unwrap() += 1;
            Ok(())
        }
        fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
            Ok(0)
        }
    }
    let mut frames = MockFrameSource::new(16, 16);
    frames.select_monitor(0).unwrap();
    let monitors = frames.list_monitors().unwrap();
    let mut info = super::super::tests::sample_info();
    info.monitors.clone_from(&monitors);
    info.open_monitor_ids = vec![0];
    let injected = Arc::new(Mutex::new(0));
    let guard = super::super::HostSessionGuard::new(Count(injected.clone()));
    // As a session connects them.
    let (output, mut input) = channel_for(&guard);
    let privacy = Arc::new(PrivacyGate::authenticated());
    input.privacy = privacy.clone();
    let (snapshot, _) = watch::channel(Arc::new(state(0, DesktopKind::Default, monitors.clone())));
    let (_responses, replies) = mpsc::channel(1);
    let (_clipboard, clips) = crate::clipboard::channel();
    let (mut writer, mut video) = tokio::io::duplex(64);
    let sending = write_packets(
        &mut writer,
        input,
        replies,
        &snapshot,
        true,
        clips,
        |_, _| Ok(true),
    );
    tokio::pin!(sending);
    let mut capture = Capture {
        source: MultiMonitorCaptureManager::new().unwrap(),
        output,
        active: vec![0],
        queues: HashMap::new(),
        keys: HashSet::from([0]),
        retry: HashMap::new(),
        failing: HashMap::new(),
        retry_failures: HashMap::new(),
        changes: VecDeque::new(),
        epoch: 0,
        media_epoch: privacy.media_epoch(),
        ready: true,
        layout: monitors,
        tagged: true,
        cursor_state_negotiated: false,
        published_cursor: HashMap::new(),
    };
    let generation = privacy.generation();
    let (mut tx, mut rx) = tokio::io::duplex(64 * 1024);
    let (ctl, mut commands) = mpsc::channel(1);
    let viewer = async {
        // Moves the pointer. Returns whether that got through.
        let mut moves = async || {
            let event = InputEvent::MouseMove {
                monitor_id: 0,
                norm_x: 0.5,
                norm_y: 0.5,
            };
            for message in [
                WireMessage::Input(event),
                WireMessage::SessionControl(ControlCommand::RequestKeyframe),
            ] {
                let bytes = tailnet_desk_protocol::encode_wire_message(&message).unwrap();
                tx.write_all(&bytes).await.unwrap();
            }
            commands.recv().await.unwrap();
            std::mem::take(&mut *injected.lock().unwrap()) == 1
        };
        let fail = |capture: &mut Capture| {
            // Opening the screen again has worked.
            capture.ready = true;
            capture.retry.clear();
            let done = capture.poll(0, QualityProfile::Balanced, 30, &privacy, generation);
            assert_eq!(done, Ok(false));
        };
        for _ in 0..2 {
            fail(&mut capture);
            assert!(moves().await, "most errors are over at once");
            tokio::time::sleep(RETRY_DELAY).await;
            fail(&mut capture);
            assert!(!moves().await);
            fail(&mut capture);
            assert!(!moves().await);

            let picture = PendingFrame {
                capture_us: 0,
                image: frames.capture_frame(0).unwrap().unwrap(),
                key: true,
                profile: QualityProfile::SharpText,
                fps: 30,
                coalesced_span: 0,
                idle_at: None,
                source: PictureSource::default(),
            };
            assert_eq!(capture.queue(0, generation, picture), Ok(true));
            assert!(!moves().await, "queued is not shown");
            let receive = async {
                let mut assembler = MultiMonitorChunkAssembler::default();
                loop {
                    let bytes = crate::transport::packet(&mut video, 16384).await.unwrap();
                    if bytes[6] == FrameKind::Video as u8
                        && assembler.push_wire_frame(&bytes).unwrap().is_some()
                    {
                        break;
                    }
                }
            };
            tokio::select! {
                result = &mut sending => panic!("writer ended early: {result:?}"),
                result = timeout(Duration::from_secs(3), receive) => result.unwrap(),
            }
            assert!(moves().await, "the new picture has been sent");
        }
        drop(tx);
    };
    let ((), read) = tokio::join!(
        viewer,
        super::super::read_controls(&mut rx, &info, ctl, guard, || true)
    );
    assert!(read.is_err(), "the connection ended");
}

#[tokio::test]
async fn memory_pressure_keeps_input_blocked_after_a_retired_or_failed_transfer() {
    for retire in [false, true] {
        let (output, mut input) = channel();
        input.privacy = Arc::new(PrivacyGate::authenticated());
        let unseen = output.unseen.clone();
        unseen.add(&[0]);
        let mut queue = FrameQueue::default();
        let monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
        let (snapshot, _) = watch::channel(Arc::new(state(0, DesktopKind::Default, monitors)));
        let (_responses, replies) = mpsc::channel(1);
        let (_clipboard, clips) = crate::clipboard::channel();
        // A single chunk cannot fit. Each read gives the sender a little more room.
        let (mut writer, mut reader) = tokio::io::duplex(64);
        let task = tokio::spawn(async move {
            write_packets(
                &mut writer,
                input,
                replies,
                &snapshot,
                true,
                clips,
                |_, _| Ok(true),
            )
            .await
        });
        let receive = async {
            let mut assembler = MultiMonitorChunkAssembler::default();
            let pong = crate::transport::packet(&mut reader, 1024).await.unwrap();
            assert!(matches!(
                decode_wire_message(&pong).unwrap().0,
                WireMessage::Pong { .. }
            ));
            assert!(queue
                .push(&output.frames, noisy_inapp_pending(1, 42))
                .unwrap());
            let first = crate::transport::packet(&mut reader, 16384).await.unwrap();
            assert!(assembler.push_wire_frame(&first).unwrap().is_none());
            assert!(unseen.hides(Some(0), &[0]));
            if retire {
                drop(queue);
                loop {
                    let bytes = crate::transport::packet(&mut reader, 16384).await.unwrap();
                    if assembler.push_wire_frame(&bytes).unwrap().is_some() {
                        break;
                    }
                }
                assert!(unseen.hides(Some(0), &[0]), "stale completion");
                task.abort();
            } else {
                drop(reader);
                assert!(task.await.unwrap().is_err());
                assert!(unseen.hides(Some(0), &[0]), "failed write");
            }
        };
        timeout(Duration::from_secs(3), receive).await.unwrap();
    }
}

#[tokio::test]
async fn a_completed_picture_cannot_reopen_input_after_a_generation_change() {
    let (output, mut input) = channel();
    let gate = Arc::new(PrivacyGate::authenticated());
    input.privacy = gate.clone();
    output.unseen.add(&[0]);
    let mut source = MockFrameSource::new(8, 8);
    source.select_monitor(0).unwrap();
    let monitors = source.list_monitors().unwrap();
    let (snapshot, _) = watch::channel(Arc::new(state(0, DesktopKind::Default, monitors)));
    let (_responses, replies) = mpsc::channel(1);
    let (_clipboard, clips) = crate::clipboard::channel();
    let mut queue = FrameQueue::default();
    let frame = PendingFrame {
        image: source.capture_frame(0).unwrap().unwrap(),
        capture_us: 0,
        key: true,
        profile: QualityProfile::SharpText,
        fps: 30,
        coalesced_span: 0,
        idle_at: None,
        source: PictureSource::default(),
    };
    assert!(queue.push(&output.frames, frame).unwrap());
    let (sent, done) = tokio::sync::oneshot::channel();
    let mut writer = InAppPacketRecorderWriter {
        raw: Vec::new(),
        packets: Arc::default(),
        video_chunks: 0,
        on_first_video_chunk: Some(move || {
            // TLS accepted the last bytes just as the privacy generation advanced.
            gate.set(true);
            gate.set(false);
            sent.send(()).unwrap();
        }),
        notify: Arc::default(),
    };
    tokio::select! {
        result = write_packets(&mut writer, input, replies, &snapshot, true, clips, |_, _| Ok(true)) => {
            panic!("writer ended early: {result:?}");
        }
        result = timeout(Duration::from_secs(3), done) => result.unwrap().unwrap(),
    }
    assert_eq!(writer.video_chunks, 1);
    assert!(output.unseen.hides(Some(0), &[0]));
}

#[test]
fn post_refresh_epoch_advance_emits_current_epoch_boundary_and_clears_stale_deferred() {
    let monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();
    let initial = state(0, DesktopKind::Default, monitors.clone());
    let (snapshot_tx, _) = watch::channel(Arc::new(initial.clone()));
    let (layouts_tx, _) = watch::channel(monitors.clone());
    let privacy = Arc::new(PrivacyGate::authenticated());
    let bridge = Bridge {
        privacy: privacy.clone(),
        snapshot: snapshot_tx.clone(),
        layouts: layouts_tx,
        refresh: Arc::new(AtomicBool::new(false)),
    };
    let (output, mut input) = channel();
    let mut capture = Capture {
        source: MultiMonitorCaptureManager::new().unwrap(),
        output,
        active: vec![0],
        queues: HashMap::new(),
        keys: HashSet::new(),
        retry: HashMap::new(),
        failing: HashMap::new(),
        retry_failures: HashMap::new(),
        changes: VecDeque::new(),
        epoch: 0,
        media_epoch: privacy.media_epoch(),
        ready: false,
        layout: monitors.clone(),
        tagged: true,
        cursor_state_negotiated: false,
        published_cursor: HashMap::new(),
    };

    let start = Instant::now();
    let mut next_check = start;
    let mut deferred = None;
    let mut deferred_since = None;
    let mut held = false;
    let mut quality = StreamQuality::new(QualityProfile::Auto, 60, capture.tagged, start);
    assert!(quality.frame_settings(start).is_err());

    let _ = capture.sync_snapshot_before_refresh(
        &bridge,
        &mut deferred,
        &mut deferred_since,
        &mut next_check,
        start,
    );
    assert_eq!(capture.epoch, 0);

    // Simulate slow refresh finishing while snapshot epoch advances 0 -> 1 with same layout.
    capture.ready = true;
    snapshot_tx.send_replace(Arc::new(state(1, DesktopKind::Default, monitors.clone())));

    let (cmd_tx, mut cmd_rx) = mpsc::channel(4);
    cmd_tx
        .try_send(ControlCommand::SetQuality {
            profile: QualityProfile::Balanced,
            target_fps: 30,
        })
        .unwrap();
    cmd_tx
        .try_send(ControlCommand::SetActiveMonitors {
            monitor_ids: vec![0],
        })
        .unwrap();

    capture.sync_snapshot_after_refresh(
        &bridge,
        &mut deferred,
        &mut deferred_since,
        &mut next_check,
        &mut held,
    );
    capture
        .drain_commands(
            &bridge,
            &mut cmd_rx,
            &mut deferred,
            &mut deferred_since,
            held,
            &mut next_check,
            &mut quality,
        )
        .unwrap();
    assert_eq!(
        quality.frame_settings(start),
        Ok((QualityProfile::Balanced, 30))
    );

    let boundary = input
        .boundaries
        .try_recv()
        .expect("SetActiveMonitors must emit a Boundary");
    assert_eq!(
        boundary.epoch, 1,
        "in-app Boundary after post-refresh epoch 0->1 advance must carry epoch=1, not stale epoch=0"
    );
    assert_eq!(boundary.cause, MonitorChangeCause::Applied);
    assert!(capture.ready);

    // Stale deferred SetActiveMonitors from epoch=1 must be cleared on epoch 1->2 advance.
    capture.ready = false;
    deferred = Some(ControlCommand::SetActiveMonitors {
        monitor_ids: vec![0],
    });
    deferred_since = Some(Instant::now() - Duration::from_secs(5));
    snapshot_tx.send_replace(Arc::new(state(2, DesktopKind::Default, monitors)));
    let _ = capture.sync_snapshot_before_refresh(
        &bridge,
        &mut deferred,
        &mut deferred_since,
        &mut next_check,
        start,
    );
    assert!(deferred.is_none());
    assert!(deferred_since.is_none());
}

#[tokio::test]
async fn host_cursor_state_emits_only_when_negotiated_and_filters_stale_epochs() {
    let monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();

    // 1. Unnegotiated (`cursor_state_negotiated = false`) must NEVER emit HostCursorState.
    //    Uses a lower-priority trailing video frame sentinel (`encoded_next` is strictly lower
    //    priority than `cursor_states` in `biased; select!`) AND drains after closing `resp_tx`
    //    so removing `input.cursor_state_negotiated` deterministically FAILS this test!
    {
        let (mut writer, mut reader) = tokio::io::duplex(16384);
        let (output, mut input) = channel();
        input.privacy = Arc::new(PrivacyGate::authenticated());
        input.cursor_state_negotiated = false;
        let (resp_tx, resp_rx) = mpsc::channel(4);
        let (_clip, frames) = crate::clipboard::channel();
        let mut source = MockFrameSource::new(16, 16);
        source.select_monitor(0).unwrap();
        let (snapshot, _) =
            watch::channel(Arc::new(state(1, DesktopKind::Default, monitors.clone())));

        resp_tx
            .try_send(WireMessage::StateBarrier { epoch: 1 })
            .unwrap();
        output
            .cursor_states
            .try_send(CursorStateNotice {
                epoch: 1,
                monitor_id: 0,
                baked_in_video: true,
                shape: RemoteCursorShape::EwResize,
            })
            .unwrap();
        let mut queue = FrameQueue {
            generation: 0,
            epoch: 1,
            pending: None,
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        assert!(queue
            .push(
                &output.frames,
                PendingFrame {
                    image: source.capture_frame(0).unwrap().unwrap(),
                    key: true,
                    profile: QualityProfile::SharpText,
                    fps: 30,
                    capture_us: 8,
                    coalesced_span: 0,
                    idle_at: None,
                    source: PictureSource::default(),
                }
            )
            .unwrap());

        let task = tokio::spawn(async move {
            write_packets(
                &mut writer,
                input,
                resp_rx,
                &snapshot,
                true,
                frames,
                |_, _| Ok(true),
            )
            .await
        });

        let mut saw_trailing_video = false;
        for _ in 0..16 {
            let packet = timeout(
                Duration::from_secs(2),
                crate::transport::packet(&mut reader, 16384),
            )
            .await
            .unwrap()
            .unwrap();
            if packet[6] == FrameKind::Video as u8 {
                saw_trailing_video = true;
                break;
            }
            if packet[6] == FrameKind::Control as u8 {
                let msg = decode_wire_message(&packet).unwrap().0;
                assert!(
                    !matches!(msg, WireMessage::HostCursorState { .. }),
                    "unnegotiated in-app writer must NEVER emit HostCursorState"
                );
            }
        }
        assert!(
            saw_trailing_video,
            "trailing lower-priority video sentinel must be transmitted"
        );
        // Close responses so writer exits cleanly and verify no HostCursorState follows before EOF.
        drop(resp_tx);
        while let Ok(packet) = timeout(
            Duration::from_millis(500),
            crate::transport::packet(&mut reader, 16384),
        )
        .await
        .unwrap()
        {
            if packet[6] == FrameKind::Control as u8 {
                let msg = decode_wire_message(&packet).unwrap().0;
                assert!(
                    !matches!(msg, WireMessage::HostCursorState { .. }),
                    "unnegotiated in-app writer must NEVER emit HostCursorState before shutdown"
                );
            }
        }
        let _ = task.await;
    }

    // 2. Negotiated (`cursor_state_negotiated = true`) drops stale epoch=0 and unsubscribed
    //    monitors, and emits valid epoch=1 true -> false transitions in order.
    {
        let (mut writer, mut reader) = tokio::io::duplex(4096);
        let (output, mut input) = channel();
        input.privacy = Arc::new(PrivacyGate::authenticated());
        input.cursor_state_negotiated = true;
        let (resp_tx, resp_rx) = mpsc::channel(4);
        let (_clip, frames) = crate::clipboard::channel();
        let (snapshot, _) = watch::channel(Arc::new(state(1, DesktopKind::Default, monitors)));

        resp_tx
            .try_send(WireMessage::StateBarrier { epoch: 1 })
            .unwrap();
        for notice in [
            CursorStateNotice {
                epoch: 0,
                monitor_id: 0,
                baked_in_video: true,
                shape: RemoteCursorShape::EwResize,
            },
            CursorStateNotice {
                epoch: 1,
                monitor_id: 99,
                baked_in_video: false,
                shape: RemoteCursorShape::EwResize,
            },
            CursorStateNotice {
                epoch: 1,
                monitor_id: 0,
                baked_in_video: true,
                shape: RemoteCursorShape::EwResize,
            },
            CursorStateNotice {
                epoch: 1,
                monitor_id: 0,
                baked_in_video: false,
                shape: RemoteCursorShape::Default,
            },
        ] {
            output.cursor_states.try_send(notice).unwrap();
        }

        let task = tokio::spawn(async move {
            write_packets(
                &mut writer,
                input,
                resp_rx,
                &snapshot,
                true,
                frames,
                |_, _| Ok(true),
            )
            .await
        });

        let mut received = Vec::new();
        for _ in 0..8 {
            let packet = timeout(
                Duration::from_secs(2),
                crate::transport::packet(&mut reader, 4096),
            )
            .await
            .unwrap()
            .unwrap();
            if let WireMessage::HostCursorState {
                monitor_id,
                baked_in_video,
                shape,
            } = decode_wire_message(&packet).unwrap().0
            {
                received.push((monitor_id, baked_in_video, shape));
                if received.len() == 2 {
                    break;
                }
            }
        }
        assert_eq!(
            received,
            vec![
                (0, true, Some(RemoteCursorShape::EwResize)),
                (0, false, Some(RemoteCursorShape::Default))
            ]
        );
        task.abort();
    }
}

#[test]
fn idle_cursor_polls_emit_resize_and_reset_once_without_video() {
    struct Idle(RemoteCursorShape);
    impl CaptureSource for Idle {
        fn cursor_baked(&self, _: u32) -> bool {
            false
        }
        fn cursor_shape(&self, _: u32) -> RemoteCursorShape {
            self.0
        }
    }

    let (output, mut input) = channel();
    let mut published = HashMap::new();
    for shape in [RemoteCursorShape::EwResize, RemoteCursorShape::Default] {
        for _ in 0..2 {
            output.publish_cursor_states(&Idle(shape), 3, &[0], &mut published);
        }
        assert_eq!(
            input.cursor_states.try_recv().unwrap(),
            CursorStateNotice {
                epoch: 3,
                monitor_id: 0,
                baked_in_video: false,
                shape,
            }
        );
        assert!(input.cursor_states.try_recv().is_err());
    }
    assert!(published.is_empty());
}

#[test]
fn inapp_paused_command_drain_preserves_set_quality_and_clears_baked_on_view_only() {
    let monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();
    let (output, mut input) = channel();
    let mut capture = Capture {
        source: MultiMonitorCaptureManager::new().unwrap(),
        output,
        active: vec![0],
        queues: HashMap::new(),
        keys: HashSet::new(),
        retry: HashMap::new(),
        failing: HashMap::new(),
        retry_failures: HashMap::new(),
        changes: VecDeque::new(),
        epoch: 2,
        media_epoch: 1,
        ready: false,
        layout: monitors,
        tagged: true,
        cursor_state_negotiated: true,
        published_cursor: HashMap::from([(0, (true, RemoteCursorShape::EwResize))]),
    };
    let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
    // A request already queued before the pause must not arm a keyframe.
    cmd_tx.try_send(ControlCommand::RequestKeyframe).unwrap();
    cmd_tx
        .try_send(ControlCommand::SetQuality {
            profile: QualityProfile::SharpText,
            target_fps: 24,
        })
        .unwrap();
    cmd_tx
        .try_send(ControlCommand::SetActiveMonitors {
            monitor_ids: vec![0],
        })
        .unwrap();
    cmd_tx
        .try_send(ControlCommand::SetViewOnly { view_only: true })
        .unwrap();

    let start = Instant::now();
    let mut quality = StreamQuality::new(QualityProfile::Auto, 60, capture.tagged, start);
    assert!(quality.frame_settings(start).is_err());
    // One request waited from before the pause, one arrives during it, and there is
    // room for a single answer.
    let mut deferred = Some(ControlCommand::SetActiveMonitors {
        monitor_ids: vec![0],
    });
    let mut room = Vec::new();
    while let Some(slot) = capture.reserve_boundary().unwrap() {
        room.push(slot);
    }
    room.pop();
    capture.drain_paused_commands(&mut cmd_rx, &mut deferred, &mut quality);
    assert!(deferred.is_some(), "an answer without room must wait");
    room.clear();
    capture.drain_paused_commands(&mut cmd_rx, &mut deferred, &mut quality);
    assert!(deferred.is_none());
    assert!(capture.keys.is_empty());
    assert_eq!(
        quality.frame_settings(start),
        Ok((QualityProfile::SharpText, 24))
    );
    assert!(capture.published_cursor.is_empty());
    assert_eq!(
        input.cursor_states.try_recv().ok(),
        Some(CursorStateNotice {
            epoch: 2,
            monitor_id: 0,
            baked_in_video: false,
            shape: RemoteCursorShape::Default,
        })
    );
    for _ in 0..2 {
        let answer = input
            .boundaries
            .try_recv()
            .expect("each request is answered");
        assert_eq!((answer.epoch, answer.ids), (2, vec![0]));
        assert_eq!(answer.cause, MonitorChangeCause::Rejected);
        assert_eq!(answer.code, Some(ErrorCode::Unauthorized));
    }
    assert!(input.boundaries.try_recv().is_err());
    assert_eq!(capture.active, [0], "nothing may be switched while paused");
}

#[test]
fn an_8k_monitor_is_accepted_in_every_position() {
    let screen = MockFrameSource::new(1920, 1080).list_monitors().unwrap()[0].clone();
    let layout = vec![
        MonitorInfo {
            id: 0,
            ..screen.clone()
        },
        MonitorInfo {
            id: 1,
            width: 7680,
            height: 4320,
            ..screen
        },
    ];
    for ids in [vec![0, 1], vec![1, 0]] {
        let (output, mut input) = channel();
        let mut capture = Capture {
            source: MultiMonitorCaptureManager::new().unwrap(),
            output,
            // Already open, so the test needs no real monitor.
            active: ids.clone(),
            queues: HashMap::new(),
            keys: HashSet::new(),
            retry: HashMap::new(),
            failing: HashMap::new(),
            retry_failures: HashMap::new(),
            changes: VecDeque::new(),
            epoch: 1,
            media_epoch: 1,
            ready: false,
            layout: layout.clone(),
            tagged: true,
            cursor_state_negotiated: false,
            published_cursor: HashMap::new(),
        };
        let waits = capture.change(ids.clone(), true).unwrap();
        assert_eq!(waits, Some(ids.clone()), "it waits for the capture");
        capture.ready = true;
        assert_eq!(capture.change(ids.clone(), true).unwrap(), None);
        let answer = input.boundaries.try_recv().unwrap();
        assert_eq!(answer.cause, MonitorChangeCause::Applied);
        assert_eq!(answer.ids, ids);
    }
}

#[test]
fn a_keyframe_request_sends_the_cursor_shape_again() {
    let monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();
    let initial = state(3, DesktopKind::Default, monitors.clone());
    let bridge = Bridge {
        privacy: Arc::new(PrivacyGate::authenticated()),
        snapshot: watch::channel(Arc::new(initial)).0,
        layouts: watch::channel(monitors.clone()).0,
        refresh: Arc::default(),
    };
    let (output, mut input) = channel();
    let shown = (false, RemoteCursorShape::EwResize);
    let mut capture = Capture {
        source: MultiMonitorCaptureManager::new().unwrap(),
        output,
        active: vec![0],
        queues: HashMap::new(),
        keys: HashSet::new(),
        retry: HashMap::new(),
        failing: HashMap::new(),
        retry_failures: HashMap::new(),
        changes: VecDeque::new(),
        epoch: 3,
        media_epoch: 1,
        ready: true,
        layout: monitors,
        tagged: true,
        cursor_state_negotiated: true,
        published_cursor: HashMap::from([(0, shown)]),
    };
    let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
    cmd_tx.try_send(ControlCommand::RequestKeyframe).unwrap();
    let mut next_check = Instant::now();
    let mut quality = StreamQuality::new(QualityProfile::Auto, 60, capture.tagged, next_check);
    capture
        .drain_commands(
            &bridge,
            &mut cmd_rx,
            &mut None,
            &mut None,
            false,
            &mut next_check,
            &mut quality,
        )
        .unwrap();
    assert_eq!(
        input.cursor_states.try_recv().ok(),
        Some(CursorStateNotice {
            epoch: 3,
            monitor_id: 0,
            baked_in_video: shown.0,
            shape: shown.1,
        })
    );
    // It still counts as shown, so its end is reported as well.
    assert_eq!(capture.published_cursor, HashMap::from([(0, shown)]));
}

#[tokio::test(start_paused = true)]
async fn a_new_selection_is_announced_only_once_it_is_in_effect() {
    let (mut writer, mut reader) = tokio::io::duplex(4096);
    let (output, input) = channel();
    let (_responses, rx) = mpsc::channel(1);
    let (_clipboard, frames) = crate::clipboard::channel();
    let monitors = MockFrameSource::new(8, 8).list_monitors().unwrap();
    let (snapshot, _) = watch::channel(Arc::new(state(2, DesktopKind::Default, monitors)));
    let confirmed = Arc::new(AtomicBool::new(false));
    let tried = Arc::new(Mutex::new(0));
    let (confirm, attempts) = (confirmed.clone(), tried.clone());
    let force_keys = output.force_keys.clone();
    for (ids, cause) in [
        (vec![7], MonitorChangeCause::Applied),
        (vec![0], MonitorChangeCause::Rejected),
    ] {
        let sent = output.boundaries.try_send(Boundary {
            epoch: 2,
            ids,
            cause,
            code: (cause == MonitorChangeCause::Rejected).then_some(ErrorCode::RateLimited),
        });
        assert!(sent.is_ok());
    }
    let task = tokio::spawn(async move {
        write_packets(
            &mut writer,
            input,
            rx,
            &snapshot,
            true,
            frames,
            move |epoch, ids| {
                assert_eq!((epoch, ids), (2, vec![7]));
                *attempts.lock().unwrap() += 1;
                Ok(confirm.load(Ordering::Acquire))
            },
        )
        .await
    });
    // The heartbeat goes on, and nobody is told about a screen that does not come yet.
    for _ in 0..3 {
        let bytes = crate::transport::packet(&mut reader, 1024).await.unwrap();
        assert!(matches!(
            decode_wire_message(&bytes).unwrap().0,
            WireMessage::Pong { .. }
        ));
    }
    assert!(*tried.lock().unwrap() > 1);
    assert!(force_keys.lock().unwrap().is_empty());
    confirmed.store(true, Ordering::Release);
    for expected in [MonitorChangeCause::Applied, MonitorChangeCause::Rejected] {
        let bytes = crate::transport::packet(&mut reader, 1024).await.unwrap();
        assert!(matches!(
            decode_wire_message(&bytes).unwrap().0,
            WireMessage::ActiveMonitors { cause, .. } if cause == expected
        ));
    }
    assert_eq!(*force_keys.lock().unwrap(), HashSet::from([7]));
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn an_encoder_that_keeps_failing_is_retried_slowly_and_reported_once() {
    let (mut writer, mut reader) = tokio::io::duplex(1 << 20);
    let (output, mut input) = channel();
    input.privacy = Arc::new(PrivacyGate::authenticated());
    let (_responses, rx) = mpsc::channel(1);
    let (_clipboard, frames) = crate::clipboard::channel();
    let mut source = MockFrameSource::new(32, 32);
    source.select_monitor(0).unwrap();
    let monitors = source.list_monitors().unwrap();
    let (snapshot, _) = watch::channel(Arc::new(state(0, DesktopKind::Default, monitors)));
    let writing = tokio::spawn(async move {
        write_packets(&mut writer, input, rx, &snapshot, true, frames, |_, _| {
            Ok(true)
        })
        .await
    });
    // Capture answers every request for a key frame. The picture cannot be encoded at first.
    let broken = Arc::new(AtomicBool::new(true));
    let requests = Arc::new(Mutex::new(0));
    let (is_broken, counted) = (broken.clone(), requests.clone());
    let capture = tokio::spawn(async move {
        output.force_keys.lock().unwrap().insert(0);
        loop {
            if output.force_keys.lock().unwrap().remove(&0) {
                *counted.lock().unwrap() += 1;
                let mut image = source.capture_frame(0).unwrap().unwrap();
                if is_broken.load(Ordering::Acquire) {
                    image.bgra.truncate(16);
                }
                let frame = PendingFrame {
                    image,
                    key: true,
                    profile: QualityProfile::SharpText,
                    fps: 30,
                    capture_us: 0,
                    coalesced_span: 0,
                    idle_at: None,
                    source: PictureSource::default(),
                };
                let mut queue = FrameQueue::default();
                assert!(queue.push(&output.frames, frame).unwrap());
                // The queue must outlive its frame, which would be retired otherwise.
                std::mem::forget(queue);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let mut reports = 0;
    let began = tokio::time::Instant::now();
    while began.elapsed() < Duration::from_secs(20) {
        let bytes = crate::transport::packet(&mut reader, 16384).await.unwrap();
        match decode_wire_message(&bytes).unwrap().0 {
            WireMessage::Error {
                code: ErrorCode::Internal,
                ..
            } => reports += 1,
            WireMessage::Pong { .. } => {}
            _ => panic!("unexpected message"),
        }
    }
    let tried = *requests.lock().unwrap();
    assert!((5..=15).contains(&tried), "{tried} attempts in 20 seconds");
    assert_eq!(reports, 1);
    broken.store(false, Ordering::Release);
    let mut assembler = MultiMonitorChunkAssembler::default();
    let frame = loop {
        let bytes = crate::transport::packet(&mut reader, 16384).await.unwrap();
        if !matches!(
            decode_wire_message(&bytes),
            Ok((WireMessage::Pong { .. }, _))
        ) {
            break assembler.push_wire_frame(&bytes).unwrap().unwrap();
        }
    };
    assert!(frame.is_keyframe);
    capture.abort();
    writing.abort();
}

/// One of two monitors cannot be opened again after a lock screen.
#[test]
fn a_monitor_that_cannot_be_reopened_leaves_the_others_streaming() {
    let (output, _input) = channel();
    let unseen = output.unseen.clone();
    let mut capture = Capture {
        source: MultiMonitorCaptureManager::new().unwrap(),
        output,
        active: vec![0, 1],
        queues: HashMap::new(),
        keys: HashSet::new(),
        retry: HashMap::new(),
        failing: HashMap::new(),
        retry_failures: HashMap::new(),
        changes: VecDeque::new(),
        epoch: 1,
        media_epoch: 0,
        ready: false,
        layout: Vec::new(),
        tagged: true,
        cursor_state_negotiated: false,
        published_cursor: HashMap::new(),
    };
    capture.resume(&[0, 1], &[1]);
    assert!(capture.ready);
    assert_eq!(capture.keys, HashSet::from([0, 1]));
    assert!(capture.retry[&0] <= Instant::now());
    assert!(capture.retry[&1] > Instant::now());
    assert!(unseen.hides(Some(1), &[0, 1]), "it takes no input");
    assert!(!unseen.hides(Some(0), &[0, 1]));

    let mut wait = |ids: &[u32]| {
        capture.active = ids.to_vec();
        capture.retry_later(1);
        capture.retry[&1].saturating_duration_since(Instant::now())
    };
    // Opening it holds up the others, so it is tried less often, up to a limit.
    assert!(wait(&[0, 1]) > REOPEN_DELAY);
    for _ in 0..40 {
        assert!(wait(&[0, 1]) <= REOPEN_DELAY * 8);
    }
    assert!(wait(&[0, 1]) > REOPEN_DELAY * 4);
    // Alone it holds up nobody.
    assert!(wait(&[1]) <= REOPEN_DELAY);
}
