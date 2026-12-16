/* 동기 실행: 첫 페인트 전에 data-theme 확정(깜빡임 방지). 실제 설정은 get_ui_preferences 로 덮어씁니다. */
(function () {
  'use strict';
  var pref = 'system';
  try { pref = localStorage.getItem('td.theme') || 'system'; } catch (e) { /* storage 차단 시 system */ }
  var m = /[#&?]theme=(light|dark|system)/.exec(location.search + location.hash);
  if (m) pref = m[1];
  var dark = pref === 'dark' || (pref === 'system' && window.matchMedia && window.matchMedia('(prefers-color-scheme: dark)').matches);
  document.documentElement.setAttribute('data-theme', dark ? 'dark' : 'light');
  document.documentElement.setAttribute('data-theme-pref', pref);
  // 프레임리스 창 버튼은 Tauri 창에서만(첫 페인트 전에 확정 → 레이아웃 이동 0)
  if (window.__TAURI_INTERNALS__) document.documentElement.setAttribute('data-shell', 'tauri');
})();
