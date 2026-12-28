/* Group current-session transfers from the local user perspective. IPC uses client directions ('send': local->remote, 'receive': remote->local). */
(() => {
  'use strict';
  const { $, h, t, ipc, transferProgress } = window.TD;
  const stages = ['queued', 'selecting', 'hashing', 'offered', 'transferring'];
  const activeState = state => stages.includes(state);

  function create({ sessionId, peerName, canRequest, canFile, sendBlock, acceptsDrops, fmtSize, focusCanvas, open, close,
    onTransfer, showTransfer = () => true,
    canRemoteReveal = () => false, revealBlock = () => '', canHandOff = () => false, handOffBlock = () => '',
    dropTarget = () => null, releaseInput = () => {} }) {
    const fcard = $('#fcard'), drop = $('#drop'), badge = $('#flist-n'), manager = $('#b-file');
    const send = $('#file-send'), input = $('#file-pick'), request = $('#file-request');
    const sendTab = $('#file-received'), receiveTab = $('#file-sent');
    const records = new Map(), dismissed = new Set(), revealing = new Set(), copying = new Set();
    // A reconnect can remove an active row before its old completion arrives.
    // A transfer ID never regains remote actions during this viewer session.
    const expiredUploads = new Set();
    const expired = r => r.direction === 'send' && expiredUploads.has(r.id);
    let snapshot = 0, picking = false, requesting = false, manual = false, reading = false, readError = false, dragError = false;
    const receiving = () => !$('#sent-panel').hidden;
    const direction = () => receiving() ? 'receive' : 'send';
    const items = () => Array.from(records.values()).reverse();
    let browserPick = null, nativePause = '';

    function blockPicker(reason) {
      if (browserPick) browserPick.block ||= reason;
      if (picking) nativePause ||= reason;
    }

    function refresh() {
      // A browser chooser can outlive a pause, even with the file panel closed.
      if (browserPick && !canFile()) browserPick.block ||= sendBlock();
      let count = 0, bytes = 0, total = 0, known = true, inbound;
      for (const r of records.values()) {
        if (!activeState(r.state)) continue;
        if (r.direction === 'receive') inbound = r;
        count++;
        if (known && !transferProgress.measurable(r.state, r.sent, r.total)) known = false;
        if (known) {
          // Both directions use bytesSent. Do not average percentages across unequal files.
          bytes += Math.min(r.sent, r.total);
          total += r.total;
        }
      }
      if (onTransfer && !destroyed) {
        const percent = known && total ? transferProgress.percent(bytes, total) : null;
        if (showTransfer()) onTransfer(count, percent);
        else onTransfer(0, null);
      }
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
      const selecting = requesting || inbound?.state === 'selecting';
      request.disabled = !allowed || !canRequest() || selecting || !!inbound;
      request.setAttribute('aria-busy', String(selecting));
      $('#file-receive-hint').textContent = !allowed ? sendBlock() : !canRequest() ? t('상대 PC의 앱을 업데이트하세요')
        : selecting ? t('원격 PC에서 선택 중…') : '';
      $('#file-refresh').disabled = reading;
      for (const pane of [$('#sent-panel'), $('#received-panel')]) pane.setAttribute('aria-busy', String(reading));
      for (const button of fcard.querySelectorAll('.file-retry')) button.disabled = receiving() ? request.disabled : send.disabled;
      for (const button of fcard.querySelectorAll('.file-remote-reveal, .file-remote-copy')) syncRemote(button);
    }

    const expiredHint = () => ipc.errText('Remote transfer expired');
    const current = r => !destroyed && !expired(r) && records.get(r.id) === r;
    const revealLabel = () => (!canRemoteReveal() && revealBlock()) || t('원격 PC에서 파일 위치 열기');
    const copyLabel = () => (!canHandOff() && handOffBlock()) || t('원격 PC 경로 복사');
    function syncRemote(button) {
      const r = records.get(button.dataset.tid);
      const copy = button.classList.contains('file-remote-copy');
      const revoked = expired(r);
      const busy = !revoked && (copy ? copying : revealing).has(r);
      const label = revoked ? expiredHint() : copy ? copyLabel() : revealLabel();
      button.disabled = revoked || !(copy ? canHandOff() : canRemoteReveal()) || busy;
      button.setAttribute('aria-busy', String(busy));
      button.setAttribute('aria-label', label);
      button.dataset.tip = label;
    }
    // A resume retains the session ID, not the host's grants for earlier uploads.
    function remoteDisconnected() {
      ++snapshot;
      reading = false;
      for (const r of records.values()) if (r.direction === 'send') expiredUploads.add(r.id);
      if (rowDrag?.record.direction === 'send') endRowDrag();
      dropping = null;
      revealing.clear();
      copying.clear();
      renderList();
      refresh();
    }
    function remoteError(r, e, key) {
      if (destroyed || expired(r)) return;
      if (ipc.rawErr(e) === 'Remote transfer expired') {
        expiredUploads.add(r.id);
        renderList();
        if (records.get(r.id) === r) TD.toast(expiredHint(), 'warn', { key });
      } else if (!current(r)) return;
      else if (key === 'remote-reveal') TD.toast(t('폴더를 열 수 없습니다') + ' · ' + ipc.errText(e), 'err');
      else TD.toast(ipc.errText(e), 'err', { key });
    }
    async function copyRemote(r) {
      if (!current(r) || !canHandOff() || copying.has(r)) return;
      copying.add(r);
      refresh();
      try {
        await ipc.copyRemoteTransferPath(sessionId, r.id);
        if (current(r)) TD.toast(t('원격 PC에 경로를 복사했습니다'), 'ok', { key: 'remote-copy' });
      } catch (e) { remoteError(r, e, 'remote-copy'); }
      finally { if (copying.delete(r)) refresh(); }
    }
    async function revealRemote(r) {
      if (!current(r) || !canRemoteReveal() || revealing.has(r)) return;
      revealing.add(r);
      refresh();
      try {
        await ipc.revealRemoteTransfer(sessionId, r.id);
        if (!current(r)) return;
        focusCanvas();
        TD.toast(t('원격 PC에서 폴더를 열었습니다'), 'ok', { key: 'remote-reveal' });
      } catch (e) { remoteError(r, e, 'remote-reveal'); }
      finally { if (revealing.delete(r)) refresh(); }
    }

    // A picker result or a second event channel may trail a more recent progress notification.
    function update(x, quiet = false, stale = false) {
      if (destroyed || !x || x.isHost || x.sessionId !== sessionId || !x.transferId || dismissed.has(x.transferId)) return;
      const old = records.get(x.transferId);
      // A duplicate, older progress event or superseded snapshot can still withdraw a grant.
      if (x.remoteExpired && !expiredUploads.has(x.transferId)) {
        expiredUploads.add(x.transferId);
        if (!quiet && old?.state === 'done') renderList();
      }
      if (stale || (old && !activeState(old.state))) return;
      const r = { id: x.transferId, direction: x.direction || 'send', name: x.savedName || x.fileName || t('파일 선택'), total: x.totalBytes,
        sent: x.bytesSent, bps: x.bytesPerSec || 0, state: x.state, error: x.error || null, pathCopied: !!x.pathCopied };
      if (old) {
        const oldStage = stages.indexOf(old.state), nextStage = stages.indexOf(r.state);
        if (activeState(r.state) && (oldStage > nextStage || (old.state === r.state && old.sent > r.sent))) return;
        if (old.state === r.state && old.sent === r.sent && old.bps === r.bps && old.total === r.total && old.name === r.name && old.pathCopied === r.pathCopied) return;
      }
      records.set(r.id, r);
      let removed;
      if (!activeState(r.state) && records.size > 20) {
        let first, completed = 0;
        for (const item of records.values()) {
          if (activeState(item.state)) continue;
          first ??= item;
          if (++completed > 20) { removed = first; records.delete(first.id); break; }
        }
      }
      if (quiet) return;
      if (r.direction === 'send' && r.state === 'done' && r.pathCopied && !expired(r)) {
        TD.toast(t('보낸 파일 경로를 원격 클립보드에 복사했습니다'), 'ok', { key: 'sent-file-path-copied' });
      }
      // A completion on the other tab can evict a visible row, including its actions.
      if (r.direction === direction() || removed?.direction === direction()) {
        if (old && old.state === r.state && old.name === r.name && old.total === r.total && activeState(r.state)) tickRow(r);
        else renderList();
      }
      refresh();
    }

    async function sync() {
      const revision = ++snapshot, previous = new Map(records);
      reading = true; readError = false; refresh();
      try {
        const list = await ipc.listSessionTransfers(sessionId);
        if (!Array.isArray(list)) return;
        if (revision !== snapshot) {
          for (const x of list) if (x.remoteExpired) update(x, false, true);
          return;
        }
        const listed = new Set();
        for (let i = list.length - 1; i >= 0; i--) {
          const x = list[i];
          if (x.isHost || x.sessionId !== sessionId) continue;
          listed.add(x.transferId);
          // A terminal snapshot can repair a lost completion even when a
          // progress event arrived during the read. Never undo newer progress.
          const stale = activeState(x.state) && records.get(x.transferId) !== previous.get(x.transferId);
          update(x, true, stale);
        }
        // The native list includes every live job but only recent history.
        for (const [id, old] of previous) {
          if (activeState(old.state) && !listed.has(id) && records.get(id) === old) records.delete(id);
        }
        // Keep live events newer than the request ahead of restored history.
        const newer = [];
        for (const [id, r] of records) if (!previous.has(id) && !listed.has(id)) newer.push(r);
        for (const r of newer) { records.delete(r.id); records.set(r.id, r); }
      } catch {
        if (revision === snapshot) readError = true;
      } finally {
        if (revision === snapshot) { reading = false; renderList(); refresh(); }
      }
    }

    function resultOf(r) {
      if (r.state === 'done') return fmtSize(r.total) + ' · ' + t(r.direction === 'send' ? (r.pathCopied ? '보냄 · 경로 복사됨' : '보냄') : '받음')
        + (expired(r) ? ' · ' + t('이전 연결') : '') + (r.error ? ' · ' + ipc.errText(r.error) : '');
      if (r.state === 'failed' && /^Completion unconfirmed/.test(r.error)) return ipc.errText(r.error); // 상대가 저장했을 수도 있어 실패라고 하지 않음
      if (r.state === 'failed') return t('실패') + (r.error ? ' · ' + ipc.errText(r.error) : '');
      return t('취소됨');
    }
    function tickRow(r) {
      const row = fcard.querySelector(`[data-tid="${CSS.escape(r.id)}"]`); if (!row) return;
      transferProgress.paint(row.querySelector('.fr-meta'), row.querySelector('.fbar'), r.name, r.state, r.sent, r.total, r.bps);
    }
    function rowEl(r) {
      const btns = [], active = activeState(r.state);
      if (active) btns.push(TD.ib('close', t(r.direction === 'receive' ? '{file} 받기 취소' : '{file} 전송 취소', { file: r.name }), () => ipc.cancelFileTransfer(r.id).catch((e) => TD.toast(ipc.errText(e), 'err')), { sm: true, tip: t('취소') }));
      else if (r.state === 'done' && r.direction === 'send') {
        const own = [TD.ib('copy', copyLabel(), () => copyRemote(r), { sm: true, cls: 'file-remote-copy', data: { tid: r.id } }),
          TD.ib('folder', revealLabel(), () => revealRemote(r), { sm: true, cls: 'file-remote-reveal', data: { tid: r.id } })];
        own.forEach(syncRemote);
        btns.push(...own);
      } else if (r.state === 'done') {
        btns.push(TD.ib('copy', t('내 PC 경로 복사'), () => ipc.copyTransferPath(r.id).then(() => TD.toast(t('경로를 복사했습니다'), 'ok', { key: 'copy-path' })).catch((e) => TD.toast(ipc.errText(e), 'err')), { sm: true }));
        btns.push(TD.ib('folder', t('내 PC에서 파일 위치 열기'), () => ipc.openTransferFolder(r.id).catch((e) => TD.toast(t('폴더를 열 수 없습니다') + ' · ' + ipc.errText(e), 'err')), { sm: true }));
      } else if (r.state === 'failed') {
        // Drop authorization is single-use. A retry starts a new selection and keeps the failed row.
        const isReceive = r.direction === 'receive';
        btns.push(TD.ib('retry', t(isReceive ? '{file} 다시 가져오기' : '{file} 다시 보내기', { file: r.name }), isReceive ? requestFiles : pickFiles, { sm: true, cls: 'file-retry', tip: t(isReceive ? '다시 가져오기' : '다시 보내기') }));
      }
      if (!active) btns.push(TD.ib('close', t('목록에서 지우기'), () => forget(r.id), { sm: true }));
      const result = active ? null : resultOf(r);
      const meta = h('span', { class: 'fr-meta ell', text: result, attrs: { 'data-tip': expired(r) && r.state === 'done' ? expiredHint() : r.error ? result : null } });
      const bar = active ? h('progress', { class: 'fbar', attrs: { max: '100' } }) : null;
      if (bar) transferProgress.paint(meta, bar, r.name, r.state, r.sent, r.total, r.bps);
      const showSize = r.state !== 'done' && Number.isFinite(r.total) && r.total >= 0;
      return h('li', { class: 'frow ' + r.state, data: { tid: r.id } }, [
        TD.icon(r.direction === 'send' ? 'upload' : 'download', true),
        h('span', { class: 'fr-tx' }, [
          h('span', { class: 'fr-name ell', text: r.name, attrs: { 'data-tip': showSize ? r.name + ' · ' + fmtSize(r.total) : r.name, 'data-tip-one': '' } }),
          meta]),
        h('span', { class: 'fr-acts' }, btns),
        bar,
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
      empty.hidden = !!rows.length && !readError; // Old rows stay, with a note that they may be out of date.
      const retryFocused = empty.contains(document.activeElement);
      empty.classList.toggle('is-error', readError);
      if (readError) {
        const retry = h('button', { class: 'btn sm', type: 'button', text: t('다시 시도'), on: { click: sync } });
        empty.replaceChildren(h('span', { text: t('전송 기록을 불러오지 못했습니다') }), retry);
        if (retryFocused && !empty.hidden) retry.focus({ preventScroll: true });
      } else {
        empty.textContent = t(reading ? '확인 중' : receiving() ? '아직 받은 파일이 없습니다' : '아직 보낸 파일이 없습니다');
      }
      if (retryFocused && (!readError || empty.hidden)) (receiving() ? receiveTab : sendTab).focus({ preventScroll: true });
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
      endRowDrag();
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
    function fail(e, fallback) {
      TD.toast(t('파일 보내기 실패') + ' · ' + ipc.errText(e, fallback), 'err', { key: 'file-fail' });
    }
    async function pickFiles() {
      if (picking || denied()) return;
      if (!ipc.isTauri) { browserPick = { block: '' }; input.click(); return; }
      picking = true;
      refresh();
      try {
        const list = await ipc.pickAndSendFiles(sessionId);
        if (Array.isArray(list)) list.forEach(x => update(x));
      } catch (e) {
        // Only permit failures can be explained by a pause during this pick.
        // A changed connection alone can also mean a desktop or socket change.
        const raw = ipc.rawErr(e);
        const changed = raw === 'Connection changed during file selection';
        if (nativePause && (changed || raw === 'File transfer is unavailable')) {
          TD.toast(canFile() ? nativePause : sendBlock(), 'warn', { key: 'file-deny' });
        } else fail(e, changed ? '파일 전송을 사용할 수 없습니다' : undefined);
      } finally { picking = false; nativePause = ''; refresh(); }
    }
    send.addEventListener('click', pickFiles);
    input.addEventListener('cancel', () => { browserPick = null; });
    input.addEventListener('change', () => {
      const block = browserPick?.block;
      browserPick = null;
      if (block) TD.toast(canFile() ? block : sendBlock(), 'warn', { key: 'file-deny' });
      else sendFiles(Array.from(input.files || [], f => f.name));
      input.value = '';
    });

    /* Drag a finished row. A received file joins a real Windows drag, so any local app can take it.
     * A sent file lives on the remote PC, so the drop point goes there and the host drops it. */
    const ghost = $('#pane-drag-ghost');
    let rowDrag = null, outbound = false, dropping = null;
    function markTarget(next) {
      if (rowDrag.target?.pane !== next?.pane) {
        rowDrag.target?.pane.classList.remove('file-target');
        next?.pane.classList.add('file-target');
      }
      rowDrag.target = next;
    }
    function endRowDrag() {
      const d = rowDrag;
      if (!d) return false;
      markTarget(null);
      rowDrag = null;
      if (!d.moving) return false;
      fcard.classList.remove('row-dragging');
      ghost.hidden = true;
      ghost.replaceChildren();
      if (fcard.hasPointerCapture(d.pointer)) fcard.releasePointerCapture(d.pointer);
      return true;
    }
    async function dragOut(id) {
      if (outbound) return;
      outbound = true;
      try { await ipc.dragTransferOut(id); }
      catch (e) { TD.toast(ipc.errText(e), 'err', { key: 'row-drag' }); }
      // The drop event for our own window can trail the answer.
      finally { setTimeout(() => { outbound = false; }, 300); }
    }
    async function dropRemote(r, target) {
      if (dropping || !current(r) || !canHandOff()) return;
      // Our own pointer must not pull the remote one away during the drop.
      dropping = r;
      try {
        await releaseInput();
        if (!current(r) || !canHandOff()) return;
        await ipc.dropRemoteTransfer(sessionId, r.id, target.mid, target.x, target.y);
        if (!current(r)) return;
        focusCanvas();
        TD.toast(t('원격 PC에 파일을 놓았습니다'), 'ok', { key: 'row-drag' });
      } catch (e) { remoteError(r, e, 'row-drag'); }
      finally { if (dropping === r) dropping = null; }
    }
    function moveRowDrag(e) {
      const d = rowDrag;
      if (!d || e.pointerId !== d.pointer) return;
      if (!(e.buttons & 1)) { endRowDrag(); return; }
      if (!d.moving) {
        if (Math.hypot(e.clientX - d.x, e.clientY - d.y) < 6) return;
        TD.tooltip.hide();
        if (d.record.direction === 'receive') { rowDrag = null; dragOut(d.record.id); return; }
        if (expired(d.record) || !canHandOff()) {
          rowDrag = null;
          TD.toast(expired(d.record) ? expiredHint() : handOffBlock(), 'warn', { key: 'row-drag' });
          return;
        }
        d.moving = true;
        fcard.setPointerCapture(d.pointer);
        fcard.classList.add('row-dragging');
        d.hint = h('span');
        ghost.replaceChildren(TD.icon('upload', true), h('span', { class: 'drag-caption' }, [h('strong', { class: 'ell', text: d.record.name }), d.hint]));
        ghost.hidden = false;
      }
      markTarget(dropTarget(e.clientX, e.clientY));
      d.hint.textContent = t(d.target ? '여기에 놓기' : '원격 화면에 놓으세요');
      ghost.style.setProperty('--drag-x', e.clientX + 'px');
      ghost.style.setProperty('--drag-y', e.clientY + 'px');
      ghost.classList.toggle('flip-x', e.clientX > innerWidth - 238);
      ghost.classList.toggle('flip-y', e.clientY > innerHeight - 98);
    }
    fcard.addEventListener('pointerdown', e => {
      const row = e.target.closest('.frow.done');
      if (!row || !e.isPrimary || e.button !== 0 || e.target.closest('button') || dropping || outbound) return;
      const record = records.get(row.dataset.tid);
      if (record) rowDrag = { record, pointer: e.pointerId, x: e.clientX, y: e.clientY, moving: false, target: null };
    });
    // Text selected elsewhere must not start a browser drag, which would cancel this one.
    fcard.addEventListener('dragstart', e => e.preventDefault());
    window.addEventListener('pointermove', moveRowDrag);
    window.addEventListener('pointerup', e => {
      if (rowDrag?.pointer !== e.pointerId) return;
      const { record, target } = rowDrag;
      if (endRowDrag() && target) dropRemote(record, target);
    });
    window.addEventListener('pointercancel', endRowDrag);
    window.addEventListener('blur', endRowDrag);

    let highlighting = false;
    function showDrop(on) {
      const active = on && !outbound && acceptsDrops();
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
      if (ipc.isTauri || outbound || !acceptsDrops()) return;
      sendFiles(Array.from(e.dataTransfer.files || []).map((f) => f.path || f.name));
    });
    let dragDropOff = null, destroyed = false;
    function destroy() {
      if (destroyed) return;
      destroyed = true;
      onTransfer?.(0, null);
      if (typeof dragDropOff === 'function') {
        const off = dragDropOff;
        dragDropOff = null;
        try { off(); } catch { /* ignore */ }
      }
    }
    ipc.onDragDrop((ev) => {
      if (destroyed) return;
      // A row dragged out of this window must not be sent straight back.
      if (outbound || !acceptsDrops()) { showDrop(false); return; }
      if (ev.type === 'enter' || ev.type === 'over') showDrop(true);
      else if (ev.type === 'leave') showDrop(false);
      else if (ev.type === 'drop') { showDrop(false); sendFiles(Array.isArray(ev.paths) ? ev.paths : []); }
    }).then((off) => {
      if (typeof off !== 'function') return;
      if (destroyed) { try { off(); } catch { /* ignore */ } }
      else dragDropOff = off;
    }).catch((e) => {
      if (destroyed) return;
      dragError = true;
      console.warn('file-manager: native drag-drop listener failed', e);
      refresh();
    });
    window.addEventListener('pagehide', destroy);

    return { cancelDrag: endRowDrag, dropping: () => !!dropping, opened, closed, refresh, relabel, sync, destroy, remoteDisconnected, progress: x => update(x),
      showSent() { if (receiving()) switchTab(false); },
      blockPicker, size: () => records.size, manual: () => manual };
  }
  window.TD.fileManager = { create };
})();
