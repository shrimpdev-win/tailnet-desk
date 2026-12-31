'use strict';

const { probeDesktop, desktopProfile } = require('./windows.cjs');

// Keep both Tauri event loops in separate processes. Never broaden --ignored
// to a substring: other ignored tests may require a disposable lab PC.
const checks = {
  S2: [{
    id: 'isolated-viewer', host: 'viewer', pkg: 'tailnet-desk', minScreens: 1,
    names: ['viewer::tests::webview::isolated_viewer_webview_uses_native_snapshots'],
  }],
  S6: [{
    id: 'isolated-win32', host: 'shared', pkg: 'tailnet-desk-input', minScreens: 2,
    names: [
      'window_move::candidate::tests::isolated_hidden_frame_placement_and_protection',
      'window_move::candidate::desktop::real_owned_popup_moves_without_its_owner',
      'window_move::candidate::desktop::real_window_survives_minimize_restore_and_remaximize',
      'window_move::candidate::desktop::real_window_confirms_delayed_normal_move_before_undo',
      'window_move::candidate::desktop::real_window_waits_for_owner_after_frame_arrives',
      'window_move::candidate::desktop::real_maximized_undo_with_foreign_restore_and_min_track_size',
      'window_move::candidate::desktop::real_maximized_electron_reentrant_minmax_move_and_undo',
    ],
  }],
  S8: [{
    id: 'isolated-capture-pressure', host: 'shared', pkg: 'tailnet-desk-capture', minScreens: 1,
    names: ['memory::desktop::constrained_capture_survives_windows_job_limit'],
  }, {
    id: 'isolated-webview-recovery', host: 'viewer', pkg: 'tailnet-desk', minScreens: 1,
    names: ['viewer::tests::webview_loss::windows_and_session_survive_a_dead_webview'],
  }],
};

function nativeJobs(ids) {
  if (!ids.length || ids.some(id => !Object.hasOwn(checks, id))) throw new Error('Select S2, S6 or S8');
  return [...new Set(ids)].flatMap(id => checks[id]).map(({ pkg, minScreens, names, ...check }) => {
    return { kind: 'rust', pkg, checks: [check], minScreens, filters: names.map(name => name.split('::').pop()),
      command: ['cargo', 'test', '--locked', '-p', pkg, '--lib', '-j', '2', '--', '--ignored', '--exact',
        '--test-threads=1', '--format', 'pretty', ...names] };
  });
}

function desktopFor(job) {
  return desktopProfile(probeDesktop(), job.minScreens);
}

module.exports = { nativeJobs, desktopFor };
