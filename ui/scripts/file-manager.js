/* Group current-session transfers from the local user perspective. IPC uses client directions ('send': local->remote, 'receive': remote->local). */
(() => {
  'use strict';
  const { $, h, t, ipc } = window.TD;
  const stages = ['queued', 'selecting', 'hashing', 'offered', 'transferring'];
  const activeState = state => stages.includes(state);

  function create({ sessionId, peerName, canRequest, canFile, sendBlock, acceptsDrops, fmtSize, focusCanvas, open, close,
    canRemoteReveal = () => false, revealBlock = () => '' }) {
    const fcard = $('#fcard'), drop = $('#drop'), badge = $('#flist-n'), manager = $('#b-file');
    const send = $('#file-send'), input = $('#file-pick'), request = $('#file-request');
    const sendTab = $('#file-received'), receiveTab = $('#file-sent');
    const records = new Map(), dismissed = new Set(), revealing = new Set();
    let snapshot = 0, picking = false, requesting = false, manual = false, reading = false, readError = false, dragError = false;
    const receiving = () => !$('#sent-panel').hidden;
    const direction = () => receiving() ? 'receive' : 'send';
    const items = () => Array.from(records.values()).reverse();
    const activeCount = () => items().filter(r => activeState(r.state)).length;

    function refresh() {
      const count = activeCount();
      badge.hidden = !count;
      badge.textContent = count > 99 ? '99+' : String(count);
      const suffix = count ? ' · ' + t('진행 중 {n}건', { n: count }) : '';
      manager.setAttribute('aria-label', t('파일 관리') + suffix);
      manager.dataset.tip = t(fcard.hidden ? '파일 관리' : '파일 관리 닫기') + suffix;
      if (fcard.hidden) return;
      const route = $('#file-direction');
      route.textContent = TD.safeDisplay(t(receiving() ? '{peer} → 내 PC' : '내 PC → {peer}', { peer: peerName() }));
      route.dataset.tip = route.textContent;
      const allowed = canFile();
      send.disabled = !allowed || picking;
      send.setAttribute('aria-busy', String(picking));
      // The footer note stays empty unless a state needs words the buttons cannot show.
      $('#file-send-hint').textContent = !allowed ? sendBlock()
        : picking ? t('처리 중…')
        : dragError ? t('드래그 앤 드롭을 사용할 수 없습니다') : '';
      const inbound = items().find(r => r.direction === 'receive' && activeState(r.state));
      const selecting = requesting || inbound?.state === 'selecting';
      request.disabled = !allowed || !canRequest() || selecting || !!inbound;
      request.setAttribute('aria-busy', String(selecting));
      $('#file-receive-hint').textContent = !allowed ? sendBlock() : !canRequest() ? t('상대 PC의 앱을 업데이트하세요')
        : selecting ? t('원격 PC에서 선택 중…') : '';
      $('#file-refresh').disabled = reading;
      for (const pane of [$('#sent-panel'), $('#received-panel')]) pane.setAttribute('aria-busy', String(reading));
      for (const button of fcard.querySelectorAll('.file-retry')) button.disabled = receiving() ? request.disabled : send.disabled;
      const tip = revealLabel();
      for (const button of fcard.querySelectorAll('.file-remote-reveal')) {
        syncReveal(button);
        button.setAttribute('aria-label', tip);
        button.dataset.tip = tip;
      }
    }

    const revealLabel = () => (!canRemoteReveal() && revealBlock()) || t('원격 PC에서 파일 위치 열기');
    function syncReveal(button) {
      const busy = revealing.has(button.dataset.tid);
      button.disabled = !canRemoteReveal() || busy;
      button.setAttribute('aria-busy', String(busy));
    }
    async function revealRemote(id) {
      if (!canRemoteReveal() || revealing.has(id)) return;
      revealing.add(id);
      refresh();
      try {
        await ipc.revealRemoteTransfer(sessionId, id);
        focusCanvas();
        TD.toast(t('원격 PC에서 폴더를 열었습니다'), 'ok', { key: 'remote-reveal' });
      } catch (e) { TD.toast(t('폴더를 열 수 없습니다') + ' · ' + ipc.errText(e), 'err'); }
      finally { revealing.delete(id); refresh(); }
    }

    // A picker result or a second event channel may trail a more recent progress notification.
    function update(x, quiet = false) {
      if (!x || x.isHost || x.sessionId !== sessionId || !x.transferId || dismissed.has(x.transferId)) return;
      const old = records.get(x.transferId);
      const r = { id: x.transferId, direction: x.direction || 'send', name: x.savedName || x.fileName || t('파일 선택'), total: x.totalBytes || 0,
        sent: x.bytesSent || 0, bps: x.bytesPerSec || 0, state: x.state, error: x.error || null };
      if (old) {
        const oldStage = stages.indexOf(old.state), nextStage = stages.indexOf(r.state);
        if (!activeState(old.state) || (activeState(r.state) &&
            (oldStage > nextStage || (old.state === r.state && old.sent > r.sent)))) return;
        if (old.state === r.state && old.sent === r.sent && old.bps === r.bps && old.total === r.total && old.name === r.name) return;
      }
      records.set(r.id, r);
      const completed = items().filter(item => !activeState(item.state));
      if (completed.length > 20) records.delete(completed.at(-1).id);
      if (quiet) return;
      if (r.direction === direction()) {
        if (old && old.state === r.state && activeState(r.state)) tickRow(r);
        else renderList();
      }
      refresh();
    }

    async function sync() {
      const revision = ++snapshot, previous = new Map(records);
      reading = true; readError = false; refresh();
      try {
        const list = await ipc.listSessionTransfers(sessionId);
        if (revision !== snapshot || !Array.isArray(list)) return;
        for (const x of list.slice().reverse()) {
          if (records.get(x.transferId) === previous.get(x.transferId)) update(x, true);
        }
        // Keep live events newer than the request ahead of restored history.
        const newer = items().reverse().filter(r => !previous.has(r.id) && !list.some(x => x.transferId === r.id));
        for (const r of newer) { records.delete(r.id); records.set(r.id, r); }
      } catch {
        if (revision === snapshot) readError = true;
      } finally {
        if (revision === snapshot) { reading = false; renderList(); refresh(); }
      }
    }

    const pctOf = (r) => (r.total ? Math.min(100, Math.floor((r.sent / r.total) * 100)) : r.state === 'done' ? 100 : 0);
    function metaOf(r) {
      if (r.state === 'selecting') return t('원격 PC에서 선택 중…');
      if (activeState(r.state)) return `${pctOf(r)}% · ${r.bps ? fmtSize(r.bps) + '/s' : r.state === 'hashing' ? t('확인 중') : r.state === 'queued' ? t('대기') : '…'}`;
      if (r.state === 'done') return fmtSize(r.total) + ' · ' + t(r.direction === 'send' ? '보냄' : '받음');
      if (r.state === 'failed') return t('실패') + (r.error ? ' · ' + ipc.errText(r.error) : '');
      return t('취소됨');
    }
    function tickRow(r) {
      const row = fcard.querySelector(`[data-tid="${CSS.escape(r.id)}"]`); if (!row) return;
      row.querySelector('.fr-meta').textContent = TD.safeDisplay(metaOf(r));
      const pb = row.querySelector('.fbar'); if (pb) { pb.value = pctOf(r); pb.setAttribute('aria-label', `${TD.safeDisplay(r.name)} ${pctOf(r)}%`); }
    }
    function rowEl(r) {
      const btns = [];
      if (activeState(r.state)) btns.push(TD.ib('close', t(r.direction === 'receive' ? '{file} 받기 취소' : '{file} 전송 취소', { file: r.name }), () => ipc.cancelFileTransfer(r.id).catch((e) => TD.toast(ipc.errText(e), 'err')), { sm: true, tip: t('취소') }));
      else if (r.state === 'done' && r.direction === 'send') {
        const btn = TD.ib('folder', revealLabel(), () => revealRemote(r.id), { sm: true, cls: 'file-remote-reveal', data: { tid: r.id } });
        syncReveal(btn);
        btns.push(btn);
      } else if (r.state === 'done') {
        btns.push(TD.ib('folder', t('내 PC에서 파일 위치 열기'), () => ipc.openTransferFolder(r.id).catch((e) => TD.toast(t('폴더를 열 수 없습니다') + ' · ' + ipc.errText(e), 'err')), { sm: true }));
        btns.push(TD.ib('copy', t('내 PC 경로 복사'), () => ipc.copyTransferPath(r.id).then(() => TD.toast(t('경로를 복사했습니다'), 'ok', { key: 'copy-path' })).catch((e) => TD.toast(ipc.errText(e), 'err')), { sm: true }));
      } else if (r.state === 'failed') {
        // Drop authorization is single-use. A retry starts a new selection and keeps the failed row.
        const isReceive = r.direction === 'receive';
        btns.push(TD.ib('retry', t(isReceive ? '{file} 다시 가져오기' : '{file} 다시 보내기', { file: r.name }), isReceive ? requestFiles : pickFiles, { sm: true, cls: 'file-retry', tip: t(isReceive ? '다시 가져오기' : '다시 보내기') }));
      }
      if (!activeState(r.state)) btns.push(TD.ib('close', t('목록에서 지우기'), () => forget(r.id), { sm: true }));
      return h('li', { class: 'frow ' + r.state, data: { tid: r.id } }, [
        TD.icon(r.direction === 'send' ? 'upload' : 'download', true),
        h('span', { class: 'fr-tx' }, [
          h('span', { class: 'fr-name ell', text: r.name, attrs: { 'data-tip': r.name + ' · ' + fmtSize(r.total), 'data-tip-one': '' } }),
          h('span', { class: 'fr-meta ell', text: metaOf(r), attrs: r.error ? { 'data-tip': metaOf(r) } : {} })]),
        h('span', { class: 'fr-acts' }, btns),
        activeState(r.state) ? h('progress', { class: 'fbar', attrs: { max: '100', value: String(pctOf(r)), 'aria-label': `${r.name} ${pctOf(r)}%` } }) : null,
      ]);
    }

    function renderList() {
      if (fcard.hidden) return;
      const list = $(receiving() ? '#sent-list' : '#received-list');
      const empty = $(receiving() ? '#sent-empty' : '#received-empty');
      const rows = items().filter(r => r.direction === direction());
      const focused = list.contains(document.activeElement) ? document.activeElement : null;
      const id = focused?.closest('[data-tid]')?.dataset.tid;
      const index = focused ? Array.from(focused.parentElement.children).indexOf(focused) : -1;
      const offset = list.scrollTop;
      list.hidden = !rows.length;
      empty.hidden = !!rows.length;
      empty.textContent = t(readError ? '전송 기록을 불러오지 못했습니다' : reading ? '확인 중'
        : receiving() ? '아직 받은 파일이 없습니다' : '아직 보낸 파일이 없습니다');
      list.replaceChildren(...rows.map(rowEl));
      list.scrollTop = offset;
      if (id) {
        const next = list.querySelector('[data-tid="' + CSS.escape(id) + '"] .fr-acts')?.children[index];
        (next && !next.disabled ? next : receiving() ? receiveTab : sendTab).focus({ preventScroll: true });
      }
    }
    function forget(id) {
      records.delete(id);
      dismissed.add(id);
      if (dismissed.size > 64) dismissed.delete(dismissed.values().next().value);
      renderList();
      refresh();
    }

    function switchTab(receive, focus = true) {
      const active = receive ? receiveTab : sendTab;
      for (const tab of [sendTab, receiveTab]) {
        const on = tab === active;
        tab.setAttribute('aria-selected', String(on));
        tab.tabIndex = on ? 0 : -1;
        document.getElementById(tab.getAttribute('aria-controls')).hidden = !on;
      }
      if (focus) active.focus({ preventScroll: true });
      $(receive ? '#received-list' : '#sent-list').replaceChildren();
      renderList();
      sync();
    }
    function opened(byUser) {
      manual = byUser;
      switchTab(false, false);
    }
    function closed() {
      showDrop(false);
      $('#received-list').replaceChildren();
      $('#sent-list').replaceChildren();
      manual = false;
      refresh();
    }
    function relabel() { renderList(); refresh(); }
    sendTab.addEventListener('click', () => switchTab(false));
    receiveTab.addEventListener('click', () => switchTab(true));
    $('.fc-tabs').addEventListener('keydown', e => {
      if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(e.key)) return;
      e.preventDefault(); e.stopPropagation();
      switchTab(e.key === 'End' || (e.key !== 'Home' && !receiving()));
    });
    fcard.addEventListener('pointerdown', () => { manual = true; });
    fcard.addEventListener('focusin', () => { manual = true; });
    $('#bd-hide').addEventListener('click', () => close(true));
    $('#file-refresh').addEventListener('click', sync);
    $('#file-inbox').addEventListener('click', async () => {
      try { await ipc.openViewerInbox(sessionId); }
      catch { TD.toast(t('폴더를 열 수 없습니다'), 'err', { key: 'inbox' }); }
    });

    async function requestFiles() {
      if (request.disabled || requesting || denied() || !canRequest()) return;
      requesting = true;
      refresh();
      focusCanvas();
      try { update(await ipc.requestHostFile(sessionId)); }
      catch (e) { TD.toast(ipc.errText(e), 'err', { key: 'file-fail' }); }
      finally { requesting = false; refresh(); }
    }
    request.addEventListener('click', requestFiles);

    function denied() {
      if (canFile()) return false;
      TD.toast(sendBlock(), 'warn', { key: 'file-deny' });
      return true;
    }
    async function sendFiles(paths) {
      if (!paths.length || denied()) return;
      if (paths.length > 8) { TD.toast(t('한 번에 최대 8개 파일까지 보낼 수 있습니다 · 다시 고르세요'), 'warn'); return; }
      if (fcard.hidden) open();
      else if (receiving()) switchTab(false, fcard.contains(document.activeElement));
      // Claim all paths promptly. The host limits concurrent file jobs.
      await Promise.all(paths.map(async file => {
        if (!canFile()) return;
        try { update(await ipc.sendFileToPeer(sessionId, file)); }
        catch (e) { fail(e); }
      }));
    }
    function fail(e) {
      TD.toast(t('파일 보내기 실패') + ' · ' + ipc.errText(e), 'err', { key: 'file-fail' });
    }
    async function pickFiles() {
      if (picking || denied()) return;
      if (!ipc.isTauri) { input.click(); return; }
      picking = true;
      refresh();
      try {
        const list = await ipc.pickAndSendFiles(sessionId);
        if (Array.isArray(list)) list.forEach(x => update(x));
      } catch (e) { fail(e); }
      finally { picking = false; refresh(); }
    }
    send.addEventListener('click', pickFiles);
    input.addEventListener('change', () => {
      sendFiles(Array.from(input.files || [], f => f.name));
      input.value = '';
    });

    let highlighting = false;
    function showDrop(on) {
      const active = on && acceptsDrops();
      highlighting = active;
      const blocked = active && !canFile();
      drop.hidden = !active || !fcard.hidden;
      drop.classList.toggle('deny', blocked && fcard.hidden);
      fcard.classList.toggle('drop-ready', active && !fcard.hidden);
      fcard.classList.toggle('deny', blocked && !fcard.hidden);
    }
    // Native file drops require a one-time path grant from Tauri.
    const hasFiles = (e) => !!(e.dataTransfer && Array.from(e.dataTransfer.types || []).includes('Files'));
    window.addEventListener('dragenter', (e) => { if (!hasFiles(e)) return; e.preventDefault(); showDrop(true); });
    window.addEventListener('dragover', (e) => { if (!hasFiles(e)) return; e.preventDefault(); showDrop(true); e.dataTransfer.dropEffect = acceptsDrops() && canFile() ? 'copy' : 'none'; });
    // A cancelled external drag may arrive without a Files data type.
    window.addEventListener('dragleave', (e) => { if (!e.relatedTarget) showDrop(false); });
    window.addEventListener('dragend', () => showDrop(false));
    // External cancellation does not always send dragleave. A normal pointer has returned.
    window.addEventListener('pointermove', e => { if (highlighting && !e.buttons) showDrop(false); }, { passive: true });
    window.addEventListener('drop', (e) => {
      if (!hasFiles(e)) return;
      e.preventDefault(); showDrop(false);
      if (ipc.isTauri || !acceptsDrops()) return;
      sendFiles(Array.from(e.dataTransfer.files || []).map((f) => f.path || f.name));
    });
    ipc.onDragDrop((ev) => {
      if (!acceptsDrops()) { showDrop(false); return; }
      if (ev.type === 'enter' || ev.type === 'over') showDrop(true);
      else if (ev.type === 'leave') showDrop(false);
      else if (ev.type === 'drop') { showDrop(false); sendFiles(Array.isArray(ev.paths) ? ev.paths : []); }
    }).catch((e) => {
      dragError = true;
      console.warn('file-manager: native drag-drop listener failed', e);
      refresh();
    });

    return { opened, closed, refresh, relabel, sync, progress: x => update(x),
      size: () => records.size, manual: () => manual };
  }
  window.TD.fileManager = { create };
})();
