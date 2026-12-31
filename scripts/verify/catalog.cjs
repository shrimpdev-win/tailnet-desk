'use strict';

const app = 'tailnet-desk';
const service = 'tailnet-desk-service';
const input = 'tailnet-desk-input';
const capture = 'tailnet-desk-capture';

function rust(id, host, pkg, ...filters) {
  return { id, host, kind: 'rust', pkg, filters };
}

function suite(name) {
  return { id: 'node-' + name, host: 'viewer', kind: 'node', file: 'tests/' + name + '.cjs' };
}

const scenarios = {
  S1: {
    title: 'Approval deadlines during recovery',
    windows: 'Check prompts on both PCs, cancellation, clock changes, refusal and expiry notices, and whether a connection opens.',
    checks: [
      rust('approval-app', 'app', app,
        'fresh_approval_during_recovery_uses_its_own_deadline',
        'approval_is_revoked_on_client_eof_before_reply',
        'approval_time_handles_uptime_wrap_and_expired_requests',
        'approval_expires_at_earlier_of_thirty_seconds_and_ttl',
        'approval_uses_remaining_peer_ttl_and_rejects_late_replies_after_retry',
        'local_recovery_keeps_viewer_failures_separate_from_host_denials',
      ),
      rust('approval-service', 'service', service,
        'fresh_approval_during_recovery_uses_its_own_deadline',
        'approval_reply_cancels_on_client_eof_and_enforces_timeout',
        'approval_clock_changes_cannot_revive_an_expired_peer_or_extend_a_prompt',
        'service_recovery_rejects_viewer_only_failures_and_host_denials',
      ),
      rust('approval-viewer', 'viewer', app,
        'an_unanswered_approval_is_not_shown_as_a_refusal',
        'host_rejections_are_terminal_even_if_the_message_looks_transient',
      ),
      rust('approval-lifetime', 'shared', 'tailnet-desk-tailnet', 'status_and_ttl'),
      rust('recovery-app', 'app', app,
        'hard_idle_is_transient_after_one_soft_release',
        'a_fixed_layout_does_not_open_before_the_displays_are_restored',
        'one_failed_input_is_dropped_and_only_lasting_failure_reconnects',
        'a_stalled_clipboard_rejection_releases_input_and_expires_at_hard_idle',
        'peer_tag_policy_reserves_grace_only_for_a_still_verified_peer',
        'a_picture_that_was_cut_off_is_never_continued_with_the_next_one',
        'peer_tag_policy_never_reuses_pre_consent_tags_for_a_session_or_grant',
        'peer_tag_policy_refuses_a_view_only_peer_without_probing_for_control',
        'a_sign_in_approved_after_the_grace_time_still_gets_a_session',
      ),
      rust('recovery-viewer', 'viewer', app,
        'only_transport_losses_are_retryable_and_credentials_require_negotiation',
        'other_peer_rejections_remain_terminal_even_with_ticket_or_remembered_device',
        'only_the_exact_restart_disconnect_can_retry_even_during_monitor_restore',
        'initial_and_resumed_auth_preserve_desktop_denial_without_peer_text',
        'a_stalled_picture_does_not_end_a_monitor_restore',
        'subscription_timeout_keeps_rotated_ticket_and_sends_no_disconnect',
        'busy_host_retries_before_auth_for_ticket_and_remembered_device_only',
        'a_timeout_before_the_request_is_sent_keeps_the_resume_ticket',
        'resume_asks_again_after_a_refusal_with_a_total_limit',
        'offline_peer_is_retryable_only_for_the_original_binding',
        'transient_peer_checks_retry_but_identity_mismatch_is_immediate',
        'peer_tag_lookup_failure_invalidates_evidence_before_any_retry_or_resume',
        'exhausted_cli_checks_allow_resume_but_expired_keys_do_not',
        'expired_verification_still_gets_one_lookup_but_no_unavailable_or_parse_retry',
        'slow_cli_keeps_a_session_only_within_its_last_verification',
        'verification_grace_bounds_backoff_and_in_flight_retries_by_original_expiry',
        'peer_tag_optional_probe_never_extends_identity_or_masks_a_different_peer',
        'invalid_headers_and_truncated_drains_are_fatal',
        'truncated_video_and_impossible_reservations_are_errors',
        'rejected_resume_does_not_try_device_proof_and_rejected_proof_never_retries',
      ),
      rust('recovery-service', 'service', service,
        'only_cli_lookup_failures_allow_peer_reverification_grace',
        'peer_tag_policy_reverification_does_not_retry_or_resume_on_loss_of_proof',
        'input_start_failure_ends_session_without_resume_grace',
        'peer_tag_policy_expired_lookup_still_checks_once_without_retrying',
        'saturated_replies_keep_order_and_the_original_heartbeat_deadline',
        'slow_cli_keeps_a_session_only_within_its_last_verification',
        'frame_reservation_failure_leaves_the_body_unread_and_ends_the_connection',
        'write_gated_frame_exits_immediately_when_watch_sender_drops',
        'service_write_private_frame_aborts_transport_on_partial_write_during_epoch_or_privacy_switch',
      ),
      suite('device-access'),
    ],
  },
  S2: {
    title: 'Reconnect and display identity',
    windows: 'Remove and renumber physical and virtual displays at mixed DPI. Verify click targets in split and detached windows after reconnect.',
    checks: [
      rust('display-viewer', 'viewer', app,
        'renumbered_displays_with_new_dpi_keep_their_slots',
        'recovery_remaps_host_ids_per_screen_and_discards_ambiguous_outputs',
        'late_applied_before_remap_does_not_reject_current_request',
        'reconnect_detached_windows_follow_survivors_not_reused_capture_ids',
      ),
      rust('display-app', 'app', app,
        'no_input_reaches_a_screen_that_is_not_captured',
      ),
      rust('display-service', 'service', service,
        'no_input_reaches_a_monitor_that_is_not_captured',
        'a_request_read_before_a_new_layout_is_acknowledged_belongs_to_the_old_one',
      ),
      suite('workspace-layout'),
      suite('workspace-browser'),
    ],
  },
  S3: {
    title: 'First image paste',
    windows: 'Start with no text history. Paste PNGs and large images both ways, refuse and retry once, and distinguish Explorer files.',
    checks: [
      rust('paste-viewer', 'viewer', app,
        'a_first_image_paste_cannot_pass_a_discarded_or_refused_upload',
        'viewer_write_first_image_waits_for_layout_ack_but_not_later_controls',
        'a_discarded_upload_fails_the_paste_wait_and_can_be_sent_again',
        'late_image_cancellation_only_retires_its_own_paste',
      ),
      rust('paste-app', 'app', app,
        'content_that_arrives_during_a_layout_change_is_refused_and_not_pasted_over',
        'a_paste_is_dropped_until_the_content_of_the_viewer_is_there',
      ),
      rust('paste-service', 'service', service,
        'split_image_restarts_after_layout_ack_but_never_after_authority_change',
        'clipboard_content_that_is_dropped_is_refused_and_not_pasted_over',
        'an_item_that_was_dropped_before_it_was_written_can_be_sent_again',
      ),
      suite('paste-sync-order'),
    ],
  },
  S4: {
    title: 'Concurrent settings saves',
    windows: 'Save from two windows under file contention, close one before reply and verify ownership and unrelated changes after restart.',
    checks: [
      rust('settings-app', 'app', app,
        'settings_windows_distinguish_conflict_from_file_in_use_and_retry',
        'an_unlock_counts_only_for_the_pause_that_the_page_showed',
      ),
      rust('settings-service', 'service', service,
        'revision_conflict_and_offline_recovery_reset_cleanly',
        'settings_windows_retry_local_change_without_losing_remote_change',
        'peer_tag_policy_a_concurrent_toggle_cannot_be_undone_by_a_slow_probe',
      ),
      suite('settings-protection'),
    ],
  },
  S5: {
    title: 'Revocation with queued work',
    windows: 'Revoke control during transfers, lock, switch accounts and trigger UAC. Check reconnect, screen delivery and stuck keys or buttons.',
    checks: [
      rust('revocation-app', 'app', app,
        'pending_paste_cannot_cross_a_pause_and_view_only_downgrade',
        'pre_downgrade_ticket_can_resume_only_as_viewer',
        'view_only_during_a_desktop_switch_releases_keys_before_capture_unblocks',
        'host_reader_releases_held_input_on_eof_timeout_and_disconnect',
        'native_commit_rechecks_desktop_view_only_generation_and_liveness_after_open',
        'pause_stops_a_blocked_frame_and_discards_previous_generation',
        'privacy_pause_right_before_the_socket_write_drops_the_frame',
      ),
      rust('revocation-service', 'service', service,
        'pending_paste_cannot_cross_a_pause_and_view_only_downgrade',
        'pre_downgrade_ticket_can_resume_only_as_viewer',
        'scope_hold_stops_queued_input_and_stale_ack_cannot_resume_io',
        'held_transition_rejects_input_from_the_previous_epoch',
        'session_uac_control_honors_live_option_toggle_and_blocks_view_only',
        'privacy_discards_stale_capture_and_stops_blocked_writes',
        'winlogon_transition_blocks_pre_write_and_flushes_gpu_ladder_epoch',
        'revocation_during_native_checks_blocks_move_and_undo',
      ),
      suite('uac-settings'),
      suite('viewer-controls'),
    ],
  },
  S6: {
    title: 'Move and undo with F8',
    windows: 'Move parent and secondary KakaoTalk windows independently across mixed DPI. Check maximized and minimum sizes, late replies, undo, elevated and protected apps. Substitutes cannot confirm KakaoTalk.',
    checks: [
      rust('move-input', 'shared', input,
        'plain_application_frames_only',
        'maximized_move_restores_then_maximizes_without_calling_scale_correction',
        'removed_replaced_resized_or_rescaled_screen_never_falls_back',
        'mixed_dpi_undo_tolerance_accepts_small_rounding_and_rejects_manual_move',
      ),
      rust('move-app', 'app', app,
        'stale_and_busy_window_moves_wait_for_room_without_losing_their_reply',
        'window_move_preserves_legacy_handshakes_and_requires_an_epoch',
      ),
      rust('move-viewer', 'viewer', app,
        'foreground_grant_binds_viewer_stream_and_actual_source_through_undo',
        'stale_or_revoked_operations_never_leave_the_outbound_queue',
        'a_move_receipt_racing_the_deadline_retains_undo_but_a_missing_receipt_does_not',
      ),
      rust('move-service', 'service', service,
        'foreground_on_an_unsubscribed_monitor_can_be_brought_here_and_undone',
        'permission_is_checked_at_dispatch_and_again_at_commit',
        'stale_screens_epoch_revocation_and_absent_monitor_cannot_move_another_window',
      ),
      suite('workspace-browser'),
      suite('quick-actions'),
      suite('shortcuts'),
    ],
  },
  S7: {
    title: 'First drag and Windows Snap',
    windows: 'Change OS docking before the first move. Cross an actual edge and verify original behavior after release, cancel and disconnect.',
    checks: [
      rust('snap-input', 'shared', input,
        'edge_snap_recovers_before_the_first_move_and_keeps_the_original_setting',
        'edge_snap_rechecks_disabled_docking_at_first_motion_and_on_exit',
        'edge_snap_is_off_at_press_and_rolls_back_rejected_presses_and_clicks',
        'edge_snap_is_suspended_only_for_a_requested_drag_and_restored_on_every_exit',
        'edge_snap_preserves_disabled_docking_and_skips_secure_desktops',
      ),
      rust('snap-viewer', 'viewer', app,
        'viewer_restricts_edge_snap_for_positioned_and_standalone_clicks',
      ),
      rust('snap-app', 'app', app,
        'host_restricts_edge_snap_before_injection_without_dropping_clicks',
        'edge_snap_requires_both_viewer_and_inapp_host_offers',
      ),
      rust('snap-service', 'service', service,
        'service_negotiates_edge_snap_only_when_offered_as_an_extra',
      ),
      suite('viewer-controls'),
    ],
  },
  S8: {
    title: 'Memory pressure and recovery',
    windows: 'On an isolated PC sustain load, observe throttling and pause, then release pressure and verify current frames and responsive input.',
    checks: [
      rust('pressure-capture', 'shared', capture,
        'transient_and_sustained_pressure_recover_in_stages_without_oscillating',
      ),
      rust('pressure-app', 'app', app,
        'memory_pressure_discards_queued_pixels_once_and_resumes_with_a_keyframe',
        'memory_pressure_releases_input_during_a_partial_read_and_requires_a_new_move',
      ),
      rust('pressure-service', 'service', service,
        'memory_pressure_caps_key_requests_and_retires_only_unstarted_pictures',
        'memory_pressure_skips_a_frame_without_poisoning_the_ladder_or_wire_sequence',
      ),
      rust('pressure-viewer', 'viewer', app,
        'viewer_backlog_pressure_keeps_a_decodable_prefix_and_recovers_in_order',
      ),
      suite('frame-decoder'),
    ],
  },
  S9: {
    title: 'Tag policy and device trust',
    windows: 'Check both peer lists, inbound and outbound rules, overlapping tags, remembered grants, view-only limits and revocation after restart and reconnect.',
    checks: [
      rust('trust-app', 'app', app,
        'peer_tag_policy_device_consent_requires_the_grants_own_membership',
        'peer_tag_policy_checks_a_remembered_device_against_the_current_connection',
        'peer_tag_policy_rechecks_live_approvals_and_tickets_without_granting_access',
      ),
      rust('trust-service', 'service', service,
        'peer_tag_policy_toggles_survive_restart_and_still_gate_trusted_peers',
        'peer_tag_policy_cross_checks_trust_grants_blocks_approval_defaults_and_view_only',
        'peer_tag_policy_never_overrides_approval_blocklist_or_control_limits',
        'peer_tag_policy_resume_uses_current_membership_but_never_another_identity',
      ),
      rust('trust-viewer', 'viewer', app,
        'revoked_tags_after_hello_stop_both_credential_paths_without_spending_a_ticket',
      ),
      suite('peer-access-policy'),
      suite('device-access'),
    ],
  },
  S10: {
    title: 'Installation and rollback',
    windows: 'On an isolated PC test fresh installation and upgrade from the public release. Interrupt service replacement, then verify matching app and service versions, restart and preserved settings.',
    checks: [
      rust('install-service', 'service', service,
        'fresh_install_success_and_failure_rollback_and_prechecks',
        'upgrade_rollback_covers_all_twelve_scenarios_from_legacy_suite',
        'prepare_to_install_rollback_and_resume_service_never_leave_running_service_stopped',
        'repair_commit_failure_keeps_undo_and_restores_the_exact_policy_baseline',
      ),
      { id: 'nsis-hooks', host: 'shared', kind: 'hooks' },
    ],
  },
};

// Only narrow known files. Shared entry points, wire formats, locks and new paths
// deliberately fall through to the full recommendation. Rules include callers.
const rules = [
  {
    reason: 'Window selection, permissions, viewer undo and first drag',
    ids: ['S2', 'S5', 'S6', 'S7'],
    compatibility: true,
    files: [
      'crates/input/src/window_move.rs',
      'crates/input/src/window_move/authority.rs',
      'crates/input/src/window_move/candidate.rs',
      'crates/input/src/window_move/candidate/desktop.rs',
      'crates/input/src/window_move/geometry.rs',
      'crates/input/src/window_move/watch.rs',
      'crates/service/src/window_move.rs',
      'crates/service/src/window_move/tests.rs',
      'src-tauri/src/window_move.rs',
      'ui/scripts/window-move.js',
      'ui/scripts/quick-actions.js',
      'ui/scripts/shortcuts.js',
      'crates/input/src/edge_snap.rs',
      'crates/input/src/tests/desktop.rs',
    ],
  },
  {
    reason: 'Layout acknowledgements gate paste, input and window placement',
    ids: ['S2', 'S3', 'S5', 'S6', 'S7', 'S8'],
    compatibility: true,
    files: [
      'src-tauri/src/display.rs',
      'src-tauri/src/transport/display.rs',
      'crates/service/src/host_worker/display.rs',
      'ui/scripts/workspace-layout.js',
      'ui/scripts/monitor-menu.js',
    ],
  },
  {
    reason: 'Settings ownership, approval and peer access',
    ids: ['S1', 'S4', 'S5', 'S9'],
    compatibility: true,
    files: [
      'src-tauri/src/settings_access.rs',
      'src-tauri/src/device_access.rs',
      'crates/service/src/settings_access.rs',
      'crates/service/src/store/peer_policy.rs',
      'crates/service/src/store/remember.rs',
      'ui/scripts/settings-access.js',
      'ui/scripts/settings.js',
    ],
  },
  {
    reason: 'Clipboard delivery, layout barriers and permission loss',
    ids: ['S2', 'S3', 'S5', 'S8'],
    compatibility: true,
    files: [
      'src-tauri/src/clipboard.rs',
      'src-tauri/src/clipboard/tests.rs',
      'crates/service/src/clipboard_commit.rs',
      'crates/service/src/host_worker/clipboard.rs',
      'crates/input/src/clipboard.rs',
      'crates/input/src/clipboard/image.rs',
      'crates/input/src/clipboard/image/tests.rs',
      'crates/input/src/clipboard/delayed_tests.rs',
    ],
  },
  {
    reason: 'Memory pressure affects capture, clipboard and input',
    ids: ['S2', 'S3', 'S5', 'S8'],
    files: ['crates/capture/src/memory.rs', 'crates/capture/src/memory/desktop.rs'],
  },
  {
    reason: 'Installer and service rollback',
    ids: ['S10'],
    compatibility: true,
    files: [
      'src-tauri/nsis/hooks.nsh',
      'src-tauri/nsis/reinstall.nsh',
      'src-tauri/nsis/template.nsi',
      'src-tauri/nsis/check-hooks.ps1',
      'crates/installer/src/main.rs',
      'crates/installer/src/payload.rs',
      'crates/service/src/manage/stage.rs',
      'crates/service/src/manage/prepare.rs',
      'crates/service/src/manage/tests.rs',
      'crates/service/src/manage/tests/bundled_install.rs',
    ],
  },
];

const all = Object.keys(scenarios);

function recommend(paths) {
  const selected = new Set();
  const reasons = new Set();
  let compatibility = false;

  // Accept repository-relative names only. Pass both sides of a rename.
  // Never echo raw paths, which can contain private data.
  if (!Array.isArray(paths) || !paths.length) {
    return { ids: [...all], reasons: ['No change scope supplied'], full: true, compatibility: true };
  }
  for (const path of paths) {
    const file = typeof path === 'string' ? path.replaceAll('\\', '/').replace(/^\.\//, '').toLowerCase() : '';
    const rule = rules.find(rule => rule.files.includes(file));
    if (!rule) {
      reasons.add('Shared or unrecognized scope requires all scenarios and compatibility checks');
      return { ids: [...all], reasons: [...reasons], full: true, compatibility: true };
    }
    for (const id of rule.ids) selected.add(id);
    reasons.add(rule.reason);
    compatibility ||= rule.compatibility === true;
  }

  const ids = all.filter(id => selected.has(id));
  const full = ids.length === all.length;
  return { ids, reasons: [...reasons], full, compatibility: full || compatibility };
}

module.exports = { scenarios, recommend };
