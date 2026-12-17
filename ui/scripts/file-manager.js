/* Only the local user can request the inbox or invoke the native picker. */
(() => {
  'use strict';
  const { $, h, t, ipc } = window.TD;
  const activeState = state => ['queued', 'offered', 'hashing', 'transferring'].includes(state);

  function create({ sessionId, canFile, sendBlock, acceptsDrops, fmtSize, open, close }) {
    const fcard = $('#fcard'), drop = $('#drop'), badge = $('#flist-n'), manager = $('#b-file');
    const sent = $('#sent-list'), received = $('#received-list'), send = $('#file-send'), input = $('#file-pick');
    const sentTab = $('#file-sent'), receivedTab = $('#file-received');
    const records = new Map(), dismissed = new Set();
    let inbox = null, reading = false, readError = false, request = 0, snapshot = 0;
    let picking = false, manual = false;
    const isInbox = () => !$('#received-panel').hidden;
    const sentItems = () => Array.from(records.values()).reverse();
    const activeCount = () => sentItems().filter(r => activeState(r.state)).length;

    function refresh() {
      const count = activeCount();
      badge.hidden = !count;
      badge.textContent = count > 99 ? '99+' : String(count);
      const suffix = count ? ' · ' + t('진행 중 {n}건', { n: count }) : '';
      manager.setAttribute('aria-label', t('파일 관리') + suffix);
      manager.dataset.tip = t(fcard.hidden ? '파일 관리' : '파일 관리 닫기') + suffix;
      if (fcard.hidden) return;
      const allowed = canFile();
      send.disabled = !allowed || picking;
      send.setAttribute('aria-busy', String(picking));
      $('#file-send-hint').textContent = !allowed ? sendBlock()
        : picking ? t('처리 중…') : t('이 창에 파일을 끌어 놓아도 됩니다');
      for (const button of sent.querySelectorAll('.file-retry')) button.disabled = send.disabled;
    }

    // A picker result or a second event channel may trail a more recent progress notification.
    function update(x, quiet = false) {
      if (!x || x.sessionId !== sessionId || x.direction === 'receive' || !x.transferId || dismissed.has(x.transferId)) return;
      const old = records.get(x.transferId);
      const r = { id: x.transferId, name: x.savedName || x.fileName, total: x.totalBytes || 0,
        sent: x.bytesSent || 0, bps: x.bytesPerSec || 0, state: x.state, error: x.error || null };
      if (old) {
        if (!activeState(old.state) || (activeState(r.state) && (old.sent > r.sent ||
            (old.state !== 'queued' && r.state === 'queued')))) return;
        if (old.state === r.state && old.sent === r.sent && old.bps === r.bps && old.total === r.total && old.name === r.name) return;
      }
      records.set(r.id, r);
      const completed = sentItems().filter(item => !activeState(item.state));
      if (completed.length > 20) records.delete(completed.at(-1).id);
      if (quiet) return;
      if (old && old.state === r.state && activeState(r.state)) tickRow(r);
      else renderSent();
      refresh();
    }

    async function sync() {
      const revision = ++snapshot, previous = new Map(records);
      try {
        const list = await ipc.listSessionTransfers(sessionId);
        if (revision !== snapshot || !Array.isArray(list)) return;
        for (const x of list.slice().reverse()) {
          if (records.get(x.transferId) === previous.get(x.transferId)) update(x, true);
        }
        // Keep live events newer than the request ahead of restored history.
        const newer = sentItems().reverse().filter(r => !previous.has(r.id) && !list.some(x => x.transferId === r.id));
        for (const r of newer) { records.delete(r.id); records.set(r.id, r); }
        renderSent();
        refresh();
      } catch { /* Older hosts can still report live progress. */ }
    }

    const pctOf = (r) => (r.total ? Math.min(100, Math.floor((r.sent / r.total) * 100)) : r.state === 'done' ? 100 : 0);
    function metaOf(r) {
      if (activeState(r.state)) return `${pctOf(r)}% · ${r.bps ? fmtSize(r.bps) + '/s' : r.state === 'hashing' ? t('확인 중') : r.state === 'queued' ? t('대기') : '…'}`;
      if (r.state === 'done') return fmtSize(r.total) + ' · ' + t('보냄');
      if (r.state === 'failed') return t('실패') + (r.error ? ' · ' + ipc.errText(r.error) : '');
      return t('취소됨');
    }
    function tickRow(r) {
      const row = fcard.querySelector(`[data-tid="${CSS.escape(r.id)}"]`); if (!row) return;
      row.querySelector('.fr-meta').textContent = metaOf(r);
      const pb = row.querySelector('.fbar'); if (pb) { pb.value = pctOf(r); pb.setAttribute('aria-label', `${TD.safeDisplay(r.name)} ${pctOf(r)}%`); }
    }
    function rowEl(r) {
      const btns = [];
      if (activeState(r.state)) btns.push(TD.ib('close', t('{file} 전송 취소', { file: r.name }), () => ipc.cancelFileTransfer(r.id).catch((e) => TD.toast(ipc.errText(e), 'err')), { sm: true, tip: t('취소') }));
      else if (r.state === 'done') {
        btns.push(TD.ib('folder', t('파일 위치 열기'), () => ipc.openTransferFolder(r.id).catch((e) => TD.toast(t('폴더를 열 수 없습니다') + ' · ' + ipc.errText(e), 'err')), { sm: true }));
        btns.push(TD.ib('copy', t('경로 복사'), () => ipc.copyTransferPath(r.id).then(() => TD.toast(t('경로를 복사했습니다'), 'ok', { key: 'copy-path' })).catch((e) => TD.toast(ipc.errText(e), 'err')), { sm: true }));
      } else if (r.state === 'failed') {
        // Drop authorization is single-use. A retry starts a new selection and keeps the failed row.
        btns.push(TD.ib('retry', t('{file} 다시 보내기', { file: r.name }), pickFiles, { sm: true, cls: 'file-retry', tip: t('다시 보내기') }));
      }
      if (!activeState(r.state)) btns.push(TD.ib('close', t('목록에서 지우기'), () => forget(r.id), { sm: true }));
      return h('li', { class: 'frow ' + r.state, data: { tid: r.id } }, [
        TD.icon('upload', true),
        h('span', { class: 'fr-tx' }, [
          h('span', { class: 'fr-name ell', text: r.name, attrs: { 'data-tip': r.name + ' · ' + fmtSize(r.total), 'data-tip-one': '' } }),
          h('span', { class: 'fr-meta ell', text: metaOf(r) })]),
        h('span', { class: 'fr-acts' }, btns),
        activeState(r.state) ? h('progress', { class: 'fbar', attrs: { max: '100', value: String(pctOf(r)), 'aria-label': `${r.name} ${pctOf(r)}%` } }) : null,
      ]);
    }

    function renderSent() {
      if (fcard.hidden || isInbox()) return;
      const focused = sent.contains(document.activeElement) ? document.activeElement : null;
      const id = focused?.closest('[data-tid]')?.dataset.tid;
      const index = focused ? Array.from(focused.parentElement.children).indexOf(focused) : -1;
      const offset = sent.scrollTop;
      sent.hidden = !records.size;
      $('#sent-empty').hidden = !!records.size;
      sent.replaceChildren(...sentItems().map(rowEl));
      sent.scrollTop = offset;
      if (id) {
        const next = sent.querySelector('[data-tid="' + CSS.escape(id) + '"] .fr-acts')?.children[index];
        (next && !next.disabled ? next : sentTab).focus({ preventScroll: true });
      }
    }
    function forget(id) {
      records.delete(id);
      dismissed.add(id);
      if (dismissed.size > 64) dismissed.delete(dismissed.values().next().value);
      renderSent();
      refresh();
    }

    function renderInbox() {
      if (fcard.hidden || !isInbox()) return;
      const entries = inbox?.files || [], empty = $('#received-empty');
      received.hidden = !entries.length;
      received.replaceChildren(...entries.map(file => h('li', { class: 'frow done' }, [
        TD.icon('download', true),
        h('span', { class: 'fr-name ell', text: file.name, attrs: { 'data-tip': file.name } }),
        h('span', { class: 'fr-meta', text: fmtSize(file.sizeBytes) }),
      ])));
      empty.hidden = !!entries.length;
      empty.textContent = t(reading ? '확인 중' : readError ? '받은 파일을 확인할 수 없습니다' : '아직 받은 파일이 없습니다');
      $('#file-receive-hint').textContent = t(inbox?.custom
        ? '이 PC에서 앱을 실행한 뒤 받은 파일입니다' : entries.length ? '이 PC의 수신 폴더 · 최대 20개' : '이 PC의 수신 폴더');
      $('#file-refresh').disabled = reading;
      $('#received-panel').setAttribute('aria-busy', String(reading));
    }
    async function readInbox() {
      if (fcard.hidden || !isInbox()) return;
      const revision = ++request;
      reading = true;
      readError = false;
      renderInbox();
      try {
        const result = await ipc.viewerInbox(sessionId);
        if (revision === request) inbox = result;
      } catch {
        if (revision === request) { inbox = null; readError = true; }
      } finally {
        if (revision === request) { reading = false; renderInbox(); }
      }
    }

    function switchTab(incoming, focus = true) {
      const active = incoming ? receivedTab : sentTab;
      for (const tab of [sentTab, receivedTab]) {
        const on = tab === active;
        tab.setAttribute('aria-selected', String(on));
        tab.tabIndex = on ? 0 : -1;
        document.getElementById(tab.getAttribute('aria-controls')).hidden = !on;
      }
      if (focus) active.focus({ preventScroll: true });
      if (incoming) readInbox();
      else { clearInbox(); renderSent(); refresh(); }
    }
    function clearInbox() {
      ++request;
      inbox = null;
      received.replaceChildren();
      reading = readError = false;
    }
    // A drop is an explicit send. Keep its result available until the user dismisses it.
    function opened(byUser) {
      manual = byUser;
      switchTab(false, false);
      sync();
    }
    function closed() {
      showDrop(false);
      clearInbox();
      manual = false;
      refresh();
    }
    function relabel() {
      refresh();
      renderSent();
      renderInbox();
    }
    sentTab.addEventListener('click', () => switchTab(false));
    receivedTab.addEventListener('click', () => switchTab(true));
    $('.fc-tabs').addEventListener('keydown', e => {
      if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(e.key)) return;
      e.preventDefault(); e.stopPropagation();
      switchTab(e.key === 'End' || (e.key !== 'Home' && !isInbox()));
    });
    fcard.addEventListener('pointerdown', () => { manual = true; });
    fcard.addEventListener('focusin', () => { manual = true; });
    $('#bd-hide').addEventListener('click', () => close(true));
    $('#file-refresh').addEventListener('click', readInbox);
    $('#file-inbox').addEventListener('click', async () => {
      try { await ipc.openViewerInbox(sessionId); }
      catch { TD.toast(t('폴더를 열 수 없습니다'), 'err', { key: 'inbox' }); }
    });

    function denied() {
      if (canFile()) return false;
      TD.toast(sendBlock(), 'warn', { key: 'file-deny' });
      return true;
    }
    async function sendFiles(paths) {
      if (!paths.length || denied()) return;
      if (paths.length > 8) { TD.toast(t('한 번에 최대 8개 파일까지 보낼 수 있습니다 · 다시 고르세요'), 'warn'); return; }
      if (fcard.hidden) open();
      else if (isInbox()) switchTab(false, fcard.contains(document.activeElement));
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
    }).catch(() => {});

    return { opened, closed, refresh, relabel, sync, progress: x => update(x),
      size: () => records.size, manual: () => manual };
  }
  window.TD.fileManager = { create };
})();
