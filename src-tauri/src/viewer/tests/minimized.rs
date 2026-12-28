use super::*;
use std::time::{Duration, Instant};
use tailnet_desk_protocol::QualityProfile::{self, Auto, Balanced, LowBandwidth, SharpText};
use tokio::sync::mpsc::{channel, Receiver};

const A: &str = "viewer-s-w0";
const B: &str = "viewer-s-w1";

fn viewer(capacity: usize) -> (Session, Receiver<WireMessage>) {
    let mut s = session();
    let (tx, rx) = channel(capacity);
    s.sender = Some(tx);
    s.install_windows([(A.into(), vec![0])].into(), vec![0]);
    (s, rx)
}

fn quality(rx: &mut Receiver<WireMessage>, expected: QualityProfile, fps: u8) {
    let WireMessage::SessionControl(ControlCommand::SetQuality {
        profile,
        target_fps,
    }) = rx.try_recv().unwrap()
    else {
        panic!("expected quality");
    };
    assert_eq!((profile, target_fps), (expected, fps));
}

fn refresh(rx: &mut Receiver<WireMessage>) {
    assert!(matches!(
        rx.try_recv(),
        Ok(WireMessage::SessionControl(ControlCommand::RequestKeyframe))
    ));
}

fn sleep_window(s: &mut Session, label: &str) {
    let now = Instant::now();
    s.window_minimized_at(label, true, now - Duration::from_secs(3));
    s.retry_keyframe_at(now);
}

#[test]
fn requested_quality_survives_minimize_and_late_changes() {
    let (mut s, mut rx) = viewer(8);
    sleep_window(&mut s, A);
    quality(&mut rx, Auto, 1);
    assert_eq!(s.info.target_fps, 60);
    let state = AppState::default();
    state.lock().unwrap().viewers.insert("s".into(), s);
    for fps in [2, 47] {
        let info = state
            .control(
                "s",
                ControlCommand::SetQuality {
                    profile: SharpText,
                    target_fps: fps,
                },
            )
            .unwrap();
        assert_eq!((info.quality, info.target_fps), (SharpText, fps));
        quality(&mut rx, SharpText, 1);
    }
    let mut inner = state.lock().unwrap();
    let s = inner.session("s").unwrap();
    s.window_minimized(A, true);
    s.retry_keyframe();
    s.window_minimized(A, false);
    quality(&mut rx, SharpText, 47);
    refresh(&mut rx);
    s.window_minimized(A, false);
    assert!(rx.is_empty());
}

#[test]
fn split_and_pending_sibling_require_every_native_window() {
    let (mut s, mut rx) = viewer(8);
    s.install_windows([(A.into(), vec![0, 1])].into(), vec![0, 1]);
    s.window_minimized("viewer-other-w0", true);
    s.window_minimized(A, false);
    assert!(rx.is_empty());
    sleep_window(&mut s, A);
    quality(&mut rx, Auto, 1);
    s.install_windows(
        [(A.into(), vec![0, 1]), (B.into(), vec![2])].into(),
        vec![0, 1, 2],
    );
    quality(&mut rx, Auto, 60);
    refresh(&mut rx);
    s.window_minimized(B, false);
    s.window_minimized(A, true);
    assert!(rx.is_empty());
    sleep_window(&mut s, B);
    quality(&mut rx, Auto, 1);
    s.window_minimized(A, false);
    quality(&mut rx, Auto, 60);
    refresh(&mut rx);
    assert!(rx.is_empty());
}

#[test]
fn detach_recomputes_only_its_session_and_last_close_cancels_retry() {
    let (mut s, mut rx) = viewer(1);
    s.install_windows(
        [(A.into(), vec![0]), (B.into(), vec![1])].into(),
        vec![0, 1],
    );
    s.window_minimized(A, true);
    assert!(rx.is_empty());
    let mut other = session();
    let (tx, other_rx) = channel(1);
    other.sender = Some(tx);
    other.info.session_id = "other".into();
    other.install_windows([("viewer-other-w0".into(), vec![0])].into(), vec![0]);
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    inner.viewers.insert("s".into(), s);
    inner.viewers.insert("other".into(), other);
    inner.detach("s", B).unwrap();
    let s = inner.session("s").unwrap();
    s.window_minimized(B, true);
    s.retry_keyframe_at(Instant::now() + Duration::from_secs(3));
    s.window_minimized(A, false);
    inner.detach("s", A).unwrap();
    quality(&mut rx, Auto, 1);
    inner.session("s").unwrap().retry_keyframe();
    inner.session("other").unwrap().retry_keyframe();
    assert!(rx.is_empty() && other_rx.is_empty());
}

#[test]
fn full_queue_retries_current_visibility_then_refresh_only() {
    let (mut s, mut rx) = viewer(1);
    s.window_minimized(A, true);
    s.window_minimized(A, false);
    sleep_window(&mut s, A);
    quality(&mut rx, Auto, 1);
    s.retry_keyframe();
    assert!(rx.is_empty());
    s.info.privacy_paused = true;
    s.window_minimized(A, false);
    s.retry_keyframe();
    assert!(rx.is_empty());
    s.info.privacy_paused = false;
    s.resume_quality(false);
    quality(&mut rx, Auto, 60);
    s.retry_keyframe();
    refresh(&mut rx);
    s.retry_keyframe();
    assert!(rx.is_empty());
}

#[test]
fn late_selection_supersedes_a_restore_waiting_for_capacity() {
    let (mut s, mut rx) = viewer(1);
    sleep_window(&mut s, A);
    s.window_minimized(A, false);
    quality(&mut rx, Auto, 1);
    let state = AppState::default();
    state.lock().unwrap().viewers.insert("s".into(), s);
    state
        .control(
            "s",
            ControlCommand::SetQuality {
                profile: SharpText,
                target_fps: 24,
            },
        )
        .unwrap();
    quality(&mut rx, SharpText, 24);
    let mut inner = state.lock().unwrap();
    let s = inner.session("s").unwrap();
    s.retry_keyframe();
    refresh(&mut rx);
    s.retry_keyframe();
    assert!(rx.is_empty());
}

#[test]
fn desktop_ack_without_replay_and_reconnect_use_current_windows_only() {
    let (mut s, mut rx) = viewer(1);
    sleep_window(&mut s, A);
    quality(&mut rx, Auto, 1);
    s.display_epoch = 1;
    s.desktop_held.set(true);
    s.resume_quality(false);
    s.desktop_held.set(false);
    s.retry_keyframe();
    assert!(rx.is_empty());
    s.display_acked_epoch = 1;
    s.resume_quality(false);
    assert!(rx.is_empty());
    assert!(s.viewer_metrics(None, Instant::now()).power_saving);
    s.restore_subscription = true;
    s.window_minimized(A, false);
    s.retry_keyframe();
    assert!(s.restore_subscription && rx.is_empty());
    s.restore_subscription = false;
    s.resume_quality(true);
    quality(&mut rx, Auto, 60);
    s.suspend_viewer(1);
    let (tx, mut resumed) = channel(2);
    s.sender = Some(tx);
    s.info.state = "connected".into();
    s.display_acked_epoch = 1;
    s.retry_keyframe();
    assert!(resumed.is_empty());
    sleep_window(&mut s, A);
    quality(&mut resumed, Auto, 1);
    s.suspend_viewer(1);
    let (tx, mut again) = channel(2);
    s.sender = Some(tx);
    s.info.state = "connected".into();
    s.display_acked_epoch = 1;
    s.retry_keyframe();
    quality(&mut again, Auto, 1);
    assert!(again.is_empty());
}

#[test]
fn minimized_delay_restarts_on_visibility_and_survives_hand_over() {
    let (mut s, mut rx) = viewer(4);
    let start = Instant::now() - Duration::from_secs(6);
    s.window_minimized_at(A, true, start);
    s.retry_keyframe_at(start + Duration::from_millis(2999));
    s.window_minimized_at(A, false, start + Duration::from_millis(2999));
    let next = start + Duration::from_secs(3);
    s.window_minimized_at(A, true, next);
    s.retry_keyframe_at(next + Duration::from_millis(2999));
    assert!(rx.is_empty());
    assert!(crate::viewer::hand_over(&mut s, A, B));
    quality(&mut rx, Auto, 1);
    s.window_minimized(A, false);
    s.retry_keyframe();
    assert!(rx.is_empty());
    s.window_minimized(B, false);
    quality(&mut rx, Auto, 60);
    refresh(&mut rx);
}

#[test]
fn minimized_preference_defaults_on_and_propagates_without_disabling_auto() {
    let (mut s, mut rx) = viewer(8);
    sleep_window(&mut s, A);
    quality(&mut rx, Auto, 1);
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    inner.viewers.insert("s".into(), s);
    let mut json = serde_json::to_value(&inner.prefs).unwrap();
    assert_eq!(json["minimizePowerSave"], true);
    json.as_object_mut().unwrap().remove("minimizePowerSave");
    let mut prefs: crate::state::UiPreferencesDto = serde_json::from_value(json).unwrap();
    assert!(prefs.minimize_power_save);
    prefs.minimize_power_save = false;
    inner.commit_preferences(&prefs);
    quality(&mut rx, Auto, 60);
    refresh(&mut rx);
    let s = inner.session("s").unwrap();
    for _ in 0..3 {
        s.observe_viewer_rtt(Instant::now(), 100);
    }
    quality(&mut rx, Balanced, 45);
    prefs.minimize_power_save = true;
    inner.commit_preferences(&prefs);
    quality(&mut rx, Balanced, 1);
    inner.session("s").unwrap().window_minimized(A, false);
    quality(&mut rx, Balanced, 45);
    refresh(&mut rx);
    assert!(rx.is_empty());
}

#[test]
fn minimized_privacy_restore_without_barrier_only_resumes_media() {
    let (mut s, mut rx) = viewer(4);
    s.display_epoch = 4;
    s.restore_subscription = true;
    s.info.privacy_paused = true;
    sleep_window(&mut s, A);
    s.info.privacy_paused = false;
    s.retry_keyframe();
    assert!(rx.is_empty());
    s.apply_subscription(vec![0]).unwrap();
    s.restore_subscription = false;
    s.resume_quality(true);
    quality(&mut rx, Auto, 1);
    s.retry_keyframe();
    assert!(rx.is_empty());
    assert_eq!(s.display_acked_epoch, 0);
    s.window_minimized(A, false);
    quality(&mut rx, Auto, 60);
    refresh(&mut rx);
    s.display_epoch += 1;
    sleep_window(&mut s, A);
    assert!(rx.is_empty());
}

#[test]
fn adaptive_ladder_requires_sustained_samples_in_both_directions() {
    let (mut s, mut rx) = viewer(8);
    let mut now = Instant::now();
    let mut sample = |ms| {
        now += Duration::from_millis(100);
        s.observe_viewer_rtt(now, ms);
    };
    for ms in [300, 99, 100, 100, 99] {
        sample(ms);
    }
    for (ms, profile, fps) in [
        (100, Balanced, 45),
        (170, LowBandwidth, 30),
        (260, LowBandwidth, 20),
    ] {
        sample(ms);
        sample(ms);
        assert!(rx.is_empty());
        sample(ms);
        quality(&mut rx, profile, fps);
    }
    for (ms, profile, fps) in [(190, LowBandwidth, 30), (120, Balanced, 45), (65, Auto, 60)] {
        for x in [ms, ms + 1, ms, ms, ms] {
            sample(x);
        }
        assert!(rx.is_empty());
        sample(ms);
        quality(&mut rx, profile, fps);
    }
    assert_eq!((s.info.quality, s.info.target_fps), (Auto, 60));
    let metrics = s.viewer_metrics(None, Instant::now());
    assert_eq!(
        (metrics.effective_quality, metrics.effective_fps),
        (Auto, 60)
    );
}

#[test]
fn adaptive_expiry_reconnect_and_full_queue_keep_last_sent_metrics() {
    let (mut s, mut rx) = viewer(1);
    let start = Instant::now();
    s.observe_viewer_rtt(start, 180);
    s.observe_viewer_rtt(start, 180);
    let now = start + Duration::from_secs(6);
    assert_eq!(s.viewer_metrics(None, now).rtt_ms, None);
    s.observe_viewer_rtt(now, 0);
    assert_eq!(s.viewer_metrics(None, now).rtt_ms, None);
    s.observe_viewer_rtt(now, 100);
    s.observe_viewer_rtt(now, 100);
    assert!(rx.is_empty());
    s.send(WireMessage::Ping { timestamp_ms: 1 }).unwrap();
    s.observe_viewer_rtt(now, 100);
    let metrics = s.viewer_metrics(None, now);
    assert_eq!(metrics.rtt_ms, Some(100));
    assert_eq!(metrics.effective_fps, 60);
    rx.try_recv().unwrap();
    s.retry_keyframe_at(now);
    quality(&mut rx, Balanced, 45);
    assert_eq!(s.viewer_metrics(None, now).effective_fps, 45);
    s.reset_viewer_link();
    let metrics = s.viewer_metrics(None, now);
    assert_eq!(metrics.rtt_ms, None);
    assert_eq!(metrics.effective_fps, 60);
    s.retry_keyframe_at(now);
    assert!(rx.is_empty());
}

#[test]
fn adaptive_manual_selection_cancels_pending_auto_and_resets_streaks() {
    let (mut s, mut rx) = viewer(1);
    let now = Instant::now();
    for _ in 0..6 {
        s.observe_viewer_rtt(now, 300);
    }
    quality(&mut rx, Balanced, 45);
    let state = AppState::default();
    state.lock().unwrap().viewers.insert("s".into(), s);
    for (profile, target_fps) in [(SharpText, 24), (Auto, 60)] {
        state
            .control(
                "s",
                ControlCommand::SetQuality {
                    profile,
                    target_fps,
                },
            )
            .unwrap();
        quality(&mut rx, profile, target_fps);
        let mut inner = state.lock().unwrap();
        let s = inner.session("s").unwrap();
        for _ in 0..2 {
            s.observe_viewer_rtt(now, 300);
        }
        s.retry_keyframe_at(now);
        assert!(rx.is_empty());
    }
    state
        .lock()
        .unwrap()
        .session("s")
        .unwrap()
        .observe_viewer_rtt(now, 300);
    quality(&mut rx, Balanced, 45);
}

#[test]
fn minimized_full_queue_reports_only_success_and_wakes_at_latest_auto_rate() {
    let (mut s, mut rx) = viewer(1);
    s.apply_subscription(vec![0]).unwrap();
    s.send(WireMessage::Ping { timestamp_ms: 1 }).unwrap();
    sleep_window(&mut s, A);
    let metrics = s.viewer_metrics(None, Instant::now());
    assert!(!metrics.power_saving);
    assert_eq!(metrics.effective_fps, 60);
    rx.try_recv().unwrap();
    s.retry_keyframe();
    quality(&mut rx, Auto, 1);
    assert!(!s.queue_frame(0, 3, false, vec![0]).unwrap());
    for _ in 0..3 {
        s.observe_viewer_rtt(Instant::now(), 170);
    }
    s.retry_keyframe();
    s.configure_viewer_savings(false);
    let metrics = s.viewer_metrics(None, Instant::now());
    assert!(metrics.power_saving);
    assert_eq!(metrics.effective_fps, 1);
    quality(&mut rx, Balanced, 1);
    s.retry_keyframe();
    quality(&mut rx, Balanced, 45);
    s.retry_keyframe();
    refresh(&mut rx);
    let metrics = s.viewer_metrics(None, Instant::now());
    assert!(!metrics.power_saving);
    assert_eq!(metrics.effective_fps, 45);
    assert_eq!(metrics.effective_quality, Balanced);
    assert!(rx.is_empty());
}
