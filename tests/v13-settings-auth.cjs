// Run with: node tests/v13-settings-auth.cjs (zero external npm packages)
'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

// These cases have no function names: node --test --test-name-pattern=<title> runs a single one.
if (process.env.TND_CASE) throw new Error('Unknown test case: ' + process.env.TND_CASE);

const ROOT = path.resolve(__dirname, '..');
const FILES = {
  srJs: path.join(ROOT, 'ui', 'scripts', 'security-records.js'),
  srCss: path.join(ROOT, 'ui', 'styles', 'security-records.css'),
  authJs: path.join(ROOT, 'ui', 'scripts', 'auth-modals.js'),
  authCss: path.join(ROOT, 'ui', 'styles', 'auth-modals.css'),
};

/* ---------- 최소 무의존 Mock DOM (렌더링·상호작용 단위 검증용) ---------- */
class MockClassList {
  constructor(el) { this.el = el; }
  _set() { return new Set(String(this.el.className || '').split(/\s+/).filter(Boolean)); }
  add(...names) { const s = this._set(); names.forEach(n => s.add(n)); this.el.className = [...s].join(' '); }
  remove(...names) { const s = this._set(); names.forEach(n => s.delete(n)); this.el.className = [...s].join(' '); }
  contains(name) { return this._set().has(name); }
  toggle(name, force) {
    const has = this.contains(name);
    const next = force === undefined ? !has : Boolean(force);
    if (next) this.add(name); else this.remove(name);
    return next;
  }
}

class MockNode {
  constructor(tagName) {
    this.tagName = String(tagName || '').toUpperCase();
    this.children = [];
    this.parentNode = null;
    this.attrs = Object.create(null);
    this.dataset = Object.create(null);
    this.listeners = Object.create(null);
    this.className = '';
    this.id = '';
    this.type = '';
    this.value = '';
    this.checked = false;
    this.disabled = false;
    this.hidden = false;
    this._text = '';
    this.classList = new MockClassList(this);
  }
  get isConnected() {
    let cur = this;
    while (cur) {
      if (cur === global.document.body || cur === global.document.documentElement) return true;
      cur = cur.parentNode;
    }
    return false;
  }
  get firstElementChild() { return this.children.find(c => c instanceof MockNode && c.tagName !== '#TEXT') || null; }
  get textContent() {
    if (this.tagName === '#TEXT') return this._text;
    if (!this.children.length) return this._text;
    return this.children.map(c => c.textContent).join('');
  }
  set textContent(v) {
    this.children = [];
    this._text = String(v == null ? '' : v);
  }
  setAttribute(k, v) {
    const s = String(v);
    this.attrs[k] = s;
    if (k === 'class') this.className = s;
    if (k === 'id') this.id = s;
    if (k.startsWith('data-')) {
      const camel = k.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
      this.dataset[camel] = s;
    }
  }
  getAttribute(k) {
    if (k === 'class') return this.className || null;
    if (k === 'id') return this.id || null;
    if (k === 'type') return this.type || null;
    return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null;
  }
  removeAttribute(k) { delete this.attrs[k]; }
  append(...nodes) {
    for (const n of nodes) {
      if (n == null) continue;
      const child = n instanceof MockNode ? n : createTextNode(String(n));
      child.parentNode = this;
      this.children.push(child);
    }
  }
  appendChild(n) { this.append(n); return n; }
  replaceChildren(...nodes) {
    for (const c of this.children) c.parentNode = null;
    this.children = [];
    this._text = '';
    this.append(...nodes);
  }
  remove() {
    if (!this.parentNode) return;
    const i = this.parentNode.children.indexOf(this);
    if (i >= 0) this.parentNode.children.splice(i, 1);
    this.parentNode = null;
  }
  addEventListener(type, fn) { (this.listeners[type] ||= []).push(fn); }
  removeEventListener(type, fn) {
    const list = this.listeners[type];
    if (!list) return;
    const i = list.indexOf(fn);
    if (i >= 0) list.splice(i, 1);
  }
  dispatchEvent(ev) {
    const list = (this.listeners[ev.type] || []).slice();
    for (const fn of list) fn(ev);
  }
  click() {
    if (this.disabled) return;
    this.dispatchEvent({ type: 'click', target: this, currentTarget: this, preventDefault() {} });
  }
  focus() { global.document.activeElement = this; }
  querySelectorAll(sel) {
    const out = [];
    const match = (node) => {
      if (node.tagName === '#TEXT') return false;
      const parts = sel.trim().split(/\s+/);
      const last = parts[parts.length - 1];
      return matchesSimple(node, last);
    };
    const walk = (node) => {
      for (const c of node.children) {
        if (match(c)) out.push(c);
        walk(c);
      }
    };
    walk(this);
    return out;
  }
  querySelector(sel) { return this.querySelectorAll(sel)[0] || null; }
}

function matchesSimple(node, sel) {
  let rest = sel;
  const tagMatch = /^[a-zA-Z0-9-]+/.exec(rest);
  if (tagMatch) {
    if (node.tagName !== tagMatch[0].toUpperCase()) return false;
    rest = rest.slice(tagMatch[0].length);
  }
  const attrRe = /\[([a-zA-Z0-9_-]+)(?:="([^"]*)")?\]/g;
  let m;
  while ((m = attrRe.exec(rest))) {
    const attrName = m[1];
    const expected = m[2];
    const val = attrName.startsWith('data-')
      ? node.dataset[attrName.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase())] ?? node.getAttribute(attrName)
      : node.getAttribute(attrName);
    if (expected === undefined) {
      if (val == null) return false;
    } else if (val !== expected) {
      return false;
    }
  }
  rest = rest.replace(attrRe, '');
  const clsRe = /\.([a-zA-Z0-9_-]+)/g;
  while ((m = clsRe.exec(rest))) {
    if (!node.classList.contains(m[1])) return false;
  }
  return true;
}

function createTextNode(s) {
  const n = new MockNode('#TEXT');
  n._text = s;
  return n;
}

function setupMockDom() {
  const docEl = new MockNode('html');
  const body = new MockNode('body');
  docEl.append(body);
  const docListeners = Object.create(null);
  global.Node = MockNode;
  global.document = {
    documentElement: docEl,
    body,
    activeElement: body,
    createElement: (tag) => new MockNode(tag),
    createElementNS: (_ns, tag) => new MockNode(tag),
    createTextNode,
    addEventListener: (t, fn) => { (docListeners[t] ||= []).push(fn); },
    removeEventListener: (t, fn) => {
      const l = docListeners[t];
      if (!l) return;
      const i = l.indexOf(fn);
      if (i >= 0) l.splice(i, 1);
    },
    querySelector: (s) => body.querySelector(s),
    querySelectorAll: (s) => body.querySelectorAll(s),
  };
  global.window = { TD: {} };
}

setupMockDom();
require(FILES.srJs);
require(FILES.authJs);

const SR = global.window.TD.securityRecords;
const AUTH = global.window.TD.authModals;

/* ---------- 1. JS 구문 유효성 및 정적 규칙 검사 ---------- */
test('both scripts parse cleanly with zero syntax errors and attach TD namespaces', () => {
  for (const key of ['srJs', 'authJs']) {
    const src = fs.readFileSync(FILES[key], 'utf8');
    assert.doesNotThrow(() => new vm.Script(src, { filename: FILES[key] }), `${key} must be valid JS`);
  }
  assert.equal(typeof SR.maskIp, 'function');
  assert.equal(typeof SR.formatDiagExport, 'function');
  assert.equal(typeof SR.renderPanel, 'function');
  assert.ok(Array.isArray(AUTH.UNATTENDED_MODES));
  assert.ok(Array.isArray(AUTH.OTC_TTLS));
  assert.equal(typeof AUTH.validateBase32Secret, 'function');
  assert.equal(typeof AUTH.formatOtcMeta, 'function');
  assert.equal(typeof AUTH.renderHostAuthSection, 'function');
  assert.equal(typeof AUTH.openTotpSetupDialog, 'function');
  assert.equal(typeof AUTH.openOtcIssueDialog, 'function');
  assert.equal(typeof AUTH.openClientAuthDialog, 'function');
});

test('UI assets obey non-negotiable hygiene: zero emojis, zero innerHTML/inline styles, zero jargon, 6px scrollbars', () => {
  const emojiRe = /\p{Extended_Pictographic}/u;
  const forbiddenHtmlRe = /\b(?:innerHTML|outerHTML|insertAdjacentHTML)\b/;
  const forbiddenInlineStyleRe = /setAttribute\s*\(\s*['"]style['"]|\.style\./;
  const forbiddenJargonRe = /\b(?:DPAPI|SY\/BA|gpu_breaker)\b|비-PII/;
  const forbiddenActionRe = /줄 복사|폴더 열기/;

  for (const [key, filePath] of Object.entries(FILES)) {
    const content = fs.readFileSync(filePath, 'utf8');
    assert.equal(emojiRe.test(content), false, `${key} must not contain emojis`);
    assert.equal(forbiddenHtmlRe.test(content), false, `${key} must not use innerHTML/outerHTML`);
    assert.equal(forbiddenInlineStyleRe.test(content), false, `${key} must not mutate inline styles`);
    assert.equal(forbiddenJargonRe.test(content), false, `${key} must not expose developer jargon`);
    assert.equal(forbiddenActionRe.test(content), false, `${key} must not expose copy-row or open-folder buttons`);
  }

  for (const cssKey of ['srCss', 'authCss']) {
    const css = fs.readFileSync(FILES[cssKey], 'utf8');
    assert.match(css, /::-webkit-scrollbar\s*\{\s*width:\s*6px;/, `${cssKey} must use exact 6px custom scrollbar`);
    assert.match(css, /var\(--scroll-thumb\)/, `${cssKey} must reference --scroll-thumb`);
    assert.match(css, /var\(--scroll-hover\)/, `${cssKey} must reference --scroll-hover`);
    assert.match(css, /var\(--scroll-active\)/, `${cssKey} must reference --scroll-active`);
    assert.match(css, /white-space:\s*nowrap/, `${cssKey} must enforce nowrap on dynamic labels/buttons`);
    assert.match(css, /font-variant-numeric:\s*tabular-nums/, `${cssKey} must enforce tabular-nums`);
  }
});

/* ---------- 2. maskIp 단위 테스트 ---------- */
test('maskIp masks IPv4 middle octets unless revealed === true and handles edge inputs', () => {
  assert.equal(SR.maskIp('100.72.14.8', false), '100.***.***.8');
  assert.equal(SR.maskIp('100.72.14.8'), '100.***.***.8');
  assert.equal(SR.maskIp('100.72.14.8', true), '100.72.14.8');
  assert.equal(SR.maskIp('100.72.14.8:44321', false), '100.***.***.8:44321');
  assert.equal(SR.maskIp('100.72.14.8:44321', true), '100.72.14.8:44321');
  assert.equal(SR.maskIp('127.0.0.1', false), '127.***.***.1');
  assert.equal(SR.maskIp('fd7a:115c:a1e0::1a2b:3c4d', false), 'fd7a:****:3c4d');
  assert.equal(SR.maskIp('fd7a:115c:a1e0::1a2b:3c4d', true), 'fd7a:115c:a1e0::1a2b:3c4d');
  assert.equal(SR.maskIp('', false), '');
  assert.equal(SR.maskIp(null, false), '');
  assert.equal(SR.maskIp(undefined, true), '');
  assert.equal(SR.maskIp('999.1.2.3', false), '999.1.2.3');
});

/* ---------- 3. formatDiagExport 단위 테스트 ---------- */
test('formatDiagExport produces PII-free header and redacts accidental IP/path leaks', () => {
  const txt = SR.formatDiagExport([
    { time: '어제 22:18', code: 'role=service_worker stage=mf_hevc_init failures=1/2' },
    { time: '어제 21:05', code: 'peer=100.72.14.8 path=C:\\Users\\alice\\secret.txt env=%ProgramData%\\log' },
  ], { version: '1.3.0' });

  const lines = txt.split('\n');
  assert.equal(lines[0], '# TailnetDesk 진단 요약 (v1.3.0)');
  assert.equal(lines[1], '# 제외됨: 개인정보, 경로, IP, PIN, 클립보드');
  assert.equal(lines[2], '');
  assert.match(txt, /stage=mf_hevc_init failures=1\/2/);
  assert.doesNotMatch(txt, /100\.72\.14\.8/);
  assert.doesNotMatch(txt, /C:\\Users\\alice/);
  assert.doesNotMatch(txt, /%ProgramData%/i);
  assert.doesNotMatch(txt, /비-PII|DPAPI|SY\/BA/);

  const emptyTxt = SR.formatDiagExport([]);
  assert.match(emptyTxt, /# TailnetDesk 진단 요약/);
  assert.match(emptyTxt, /기록된 진단 항목이 없습니다/);
});

/* ---------- 4. validateBase32Secret 단위 테스트 ---------- */
test('validateBase32Secret validates RFC 4648 A-Z2-7, strips spaces/hyphens, and requires >= 16 bytes', () => {
  // 20바이트(32자) 소문자 + 공백/하이픈 혼합
  const v20 = AUTH.validateBase32Secret('jbsw-y3dp ehpk-3pxp jbsw y3dp ehpk 3pxp');
  assert.equal(v20.valid, true);
  assert.equal(v20.normalized, 'JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP');
  assert.equal(v20.byteLength, 20);
  assert.equal(v20.error, null);

  // 최소 길이 경계: 16바이트(26자) 허용 + 패딩 허용
  const v16 = AUTH.validateBase32Secret('JBSWY3DPEHPK3PXPJBSWY3DPEH');
  assert.equal(v16.valid, true);
  assert.equal(v16.byteLength, 16);

  const v16Pad = AUTH.validateBase32Secret('JBSW Y3DP EHPK 3PXP JBSW Y3DP EH======');
  assert.equal(v16Pad.valid, true);
  assert.equal(v16Pad.normalized, 'JBSWY3DPEHPK3PXPJBSWY3DPEH');
  assert.equal(v16Pad.byteLength, 16);

  // 짧은 키 (< 16바이트) 거부
  const short10 = AUTH.validateBase32Secret('JBSWY3DPEHPK3PXP'); // 16 chars = 10 bytes
  assert.equal(short10.valid, false);
  assert.equal(short10.byteLength, 10);

  const short15 = AUTH.validateBase32Secret('A'.repeat(24)); // 24 chars = 15 bytes
  assert.equal(short15.valid, false);
  assert.equal(short15.byteLength, 15);

  // 금지 문자(0, 1, 8, 9, 특수문자) 거부
  assert.equal(AUTH.validateBase32Secret('0189Y3DPEHPK3PXPJBSWY3DPEHPK3PXP').valid, false);
  assert.equal(AUTH.validateBase32Secret('JBSWY3DPEHPK3PXP!@#$%^&*JBSWY3DP').valid, false);

  // RFC 4648 유효하지 않은 나머지 길이(mod 8 in {1,3,6}) 및 잘못된 패딩 거부
  assert.equal(AUTH.validateBase32Secret('A'.repeat(27)).valid, false);
  assert.equal(AUTH.validateBase32Secret('JBSW=3DPEHPK3PXPJBSWY3DPEHPK3PXP').valid, false);
  assert.equal(AUTH.validateBase32Secret('JBSWY3DPEHPK3PXPJBSWY3DPEH=').valid, false);

  // 빈 문자열 / 공백 / 비문자열 거부
  assert.equal(AUTH.validateBase32Secret('').valid, false);
  assert.equal(AUTH.validateBase32Secret('   ---  ').valid, false);
  assert.equal(AUTH.validateBase32Secret(null).valid, false);
});

/* ---------- 5. formatOtcMeta 모든 TTL × 권한 조합 단일 줄·길이 검증 ---------- */
test('formatOtcMeta stays concise with zero newlines across all TTL x permission pairs', () => {
  const perms = ['원격 제어', '보기 전용'];
  assert.deepEqual(AUTH.OTC_TTLS.map(x => x.label), ['30분', '2시간', '24시간']);
  assert.equal(AUTH.OTC_TTLS.find(x => x.default).label, '2시간');

  for (const ttl of AUTH.OTC_TTLS) {
    for (const perm of perms) {
      const meta = AUTH.formatOtcMeta(ttl.label, perm);
      assert.equal(/[\r\n]/.test(meta), false, `meta must have zero newlines: ${meta}`);
      assert.ok(meta.length <= 42, `meta must stay concise (<= 42 chars), got ${meta.length}: ${meta}`);
      assert.ok(meta.includes(ttl.label), 'meta must include TTL label');
      assert.ok(meta.includes(perm), 'meta must include permission label');
    }
  }

  assert.equal(
    AUTH.formatOtcMeta('24시간', '보기 전용'),
    '24시간 · 보기 전용 · 1회 사용 즉시 폐기 (재조회 불가)'
  );
  // 개행 주입 방어 확인
  assert.equal(/[\r\n]/.test(AUTH.formatOtcMeta('24시간\n', '열람\r\n전용')), false);
});

/* ---------- 6. renderPanel (보안 기록 1안) DOM 동작 검증 ---------- */
test('securityRecords.renderPanel renders 1안 layout, IP mask toggle, clear tooltip, diag expand, and contextual actions', async () => {
  const host = global.document.createElement('div');
  global.document.body.replaceChildren(host);

  const ctrl = SR.renderPanel({
    container: host,
    state: {
      tab: 'access',
      showIp: false,
      access: [{ tone: 'ok', peer: 'work-thinkpad', ip: '100.72.14.8', sub: '연결 체결 · 무인 PIN', time: '19:42' }],
      alerts: [{ tone: 'err', peer: 'guest-laptop', ip: '100.91.4.22', sub: 'PIN 5회 실패 · 15분 잠금', dup: '×5', time: '18:15' }],
      diags: [{ id: 'd1', tone: 'warn', title: 'GPU 인코더 일시 중단 후 복구됨', sub: '자동 복구', time: '어제 22:18', code: 'stage=mf_hevc_init failures=1/2' }],
    },
  });

  // 1줄 헤더: [기록 비우기] 버튼 본문에는 '(관리자)' 없음, 툴팁에만 존재
  const clearBtn = host.querySelector('.sr-btn-clear');
  assert.equal(clearBtn.textContent, '기록 비우기');
  assert.equal(clearBtn.getAttribute('data-tip'), '기록 비우기 (관리자 확인 필요)');
  assert.equal(clearBtn.getAttribute('title'), '기록 비우기 (관리자 확인 필요)');

  // v1.3.1 3-벤더 합의안: 기본은 PC별 보기이며 접힌 행의 IP 는 [IP 표시] 전까지 아예 숨김
  assert.equal(ctrl.getState().viewMode, 'grouped');
  assert.equal(host.querySelector('.sr-view-seg').hidden, false);
  assert.equal(host.querySelector('button[data-view="grouped"]').getAttribute('aria-pressed'), 'true');
  assert.equal(host.querySelector('button[data-view="timeline"]').getAttribute('aria-pressed'), 'false');
  assert.equal(host.querySelector('.sr-ip'), null, 'collapsed grouped rows hide IP until [IP 표시]');
  assert.equal(host.querySelector('.sr-btn-ip').textContent, 'IP 표시');
  host.querySelector('.sr-btn-ip').click();
  assert.equal(host.querySelector('.sr-ip').textContent, '100.72.14.8');
  assert.equal(host.querySelector('.sr-btn-ip').textContent, 'IP 숨김');
  host.querySelector('.sr-btn-ip').click();
  assert.equal(host.querySelector('.sr-ip'), null);

  // 시간순 보기: IP 는 항상 보이되 [IP 표시] 전에는 마스킹
  host.querySelector('button[data-view="timeline"]').click();
  assert.equal(ctrl.getState().viewMode, 'timeline');
  assert.equal(host.querySelector('button[data-view="timeline"]').getAttribute('aria-pressed'), 'true');
  assert.equal(host.querySelector('.sr-ip').textContent, '100.***.***.8');
  host.querySelector('.sr-btn-ip').click();
  assert.equal(host.querySelector('.sr-ip').textContent, '100.72.14.8');
  assert.equal(host.querySelector('.sr-btn-ip').textContent, 'IP 숨김');
  host.querySelector('button[data-view="grouped"]').click();
  assert.equal(ctrl.getState().viewMode, 'grouped');

  // v1.3.1b: 헤더는 다른 설정 탭과 같은 12px .set-ghrow, [기억 전체 철회] 는 기기 관리 탭에만 있음
  const top = host.querySelector('.sr-top');
  assert.equal(top.classList.contains('set-ghrow'), true);
  assert.equal(host.querySelector('h3'), null, 'no 17px <h3> title');
  const title = top.querySelector('h4.set-gh.sr-title');
  assert.equal(title.textContent, '보안 기록');
  assert.equal(host.querySelector('.sr-btn-revoke'), null, 'revoke-all lives only in 기기 관리');
  assert.deepEqual(
    [...top.querySelector('.sr-acts').children].map(n => n.className.split(' ').find(c => c.startsWith('sr-'))),
    ['sr-view-seg', 'sr-btn-ip', 'sr-btn-clear']
  );
  // access 탭 꼬리말: 접속 / 정책 분리 보관 상한을 따로 표시 (policyCap 기본 20)
  assert.match(host.querySelector('.sr-foot-l').textContent, /^보관 1건 · 접속 \d+ \/ 정책 20 분리 보관 · \d+일 후 자동 만료$/);
  // access 탭에서는 요약 저장 숨김
  assert.equal(host.querySelector('.sr-btn-export').hidden, true);
  assert.match(host.querySelector('.sr-foot-r').textContent, /외부 전송 없음/);

  // 진단 탭 전환: 우측 액션이 요약 저장으로 바뀌고, 행 클릭 시 1줄 코드가 펼쳐짐
  host.querySelector('button[data-tab="diag"]').click();
  assert.equal(host.querySelector('.sr-btn-export').hidden, false);
  assert.equal(host.querySelector('.sr-btn-export').parentNode.classList.contains('sr-tab-row'), true);
  assert.equal(host.querySelector('.sr-btn-revoke'), null);
  assert.equal(host.querySelector('.sr-btn-ip').hidden, true);
  assert.equal(host.querySelector('.sr-view-seg').hidden, true, 'view toggle is hidden on the diag tab');
  assert.equal(host.querySelector('.sr-foot-r').textContent, '읽기 전용');
  assert.equal(host.querySelector('.sr-diag-code'), null);

  host.querySelector('.sr-diag-row').click();
  assert.equal(host.querySelector('.sr-diag-code').textContent, 'stage=mf_hevc_init failures=1/2');
  host.querySelector('.sr-diag-row').click();
  assert.equal(host.querySelector('.sr-diag-code'), null);

  // 진단 요약 저장 모달 열기 & onExportSave 콜백 검증
  let savedExport = null;
  const exportHost = global.document.createElement('div');
  global.document.body.replaceChildren(exportHost);
  const expCtrl = SR.renderPanel({
    container: exportHost,
    state: {
      tab: 'diag',
      diags: [{ id: 'd1', tone: 'ok', title: '정상', sub: '정상', time: '현재', code: 'service=running' }],
    },
    actions: {
      onExportSave: (text, filename) => { savedExport = { text, filename }; },
    },
  });
  exportHost.querySelector('.sr-btn-export').click();
  const exportModal = global.document.body.querySelector('.sr-export-modal');
  assert.ok(exportModal, 'export preview modal opens');
  assert.match(exportModal.querySelector('.sr-export-pre').textContent, /service=running/);
  exportModal.querySelector('.btn.primary').click();
  await Promise.resolve();
  assert.equal(savedExport.filename, 'tailnetdesk-diag-summary.txt');
  assert.match(savedExport.text, /# 제외됨: 개인정보, 경로, IP, PIN, 클립보드/);
  expCtrl.destroy();
  ctrl.destroy();
});

test('clearing the records asks first and is not offered on the diagnostics tab', () => {
  const host = global.document.createElement('div');
  global.document.body.replaceChildren(host);
  let cleared = 0;
  const ctrl = SR.renderPanel({
    container: host,
    state: { tab: 'access', access: [], alerts: [], diags: [] },
    actions: { onClear: () => { cleared += 1; } },
  });
  const dialog = () => global.document.body.querySelector('.sr-clear-confirm');

  host.querySelector('.sr-btn-clear').click();
  assert.equal(cleared, 0, 'one click must not erase anything');
  assert.match(dialog().textContent, /접속 기록/);
  assert.match(dialog().textContent, /보안 알림/);
  assert.match(dialog().textContent, /되돌릴 수 없습니다/);

  // 취소하면 지우지 않음
  dialog().querySelector('.btn.ghost').click();
  assert.equal(dialog(), null);
  assert.equal(cleared, 0);

  // 확인해야만 한 번 지움
  host.querySelector('.sr-btn-clear').click();
  dialog().querySelector('.sr-confirm-ok').click();
  assert.equal(dialog(), null);
  assert.equal(cleared, 1);

  // 진단 탭에는 다른 탭의 기록을 지우는 버튼이 없음
  host.querySelector('button[data-tab="diag"]').click();
  assert.equal(host.querySelector('.sr-btn-clear').hidden, true);
  host.querySelector('button[data-tab="alerts"]').click();
  assert.equal(host.querySelector('.sr-btn-clear').hidden, false);
  ctrl.destroy();
});

test('the diagnostics export previews the saved text and shows why a save failed', async () => {
  const host = global.document.createElement('div');
  global.document.body.replaceChildren(host);
  const tick = () => new Promise((r) => setTimeout(r, 0));
  let load = async () => 'saved-line-from-service';
  let attempts = 0;
  const ctrl = SR.renderPanel({
    container: host,
    state: { tab: 'diag', diags: [{ id: 'd1', tone: 'ok', title: '정상', sub: '', time: '현재', code: 'only-in-the-list' }] },
    actions: {
      onLoadExport: () => load(),
      onExportSave: async () => {
        attempts += 1;
        if (attempts === 1) throw new Error('disk full');
      },
    },
  });
  host.querySelector('.sr-btn-export').click();
  await tick();
  const modal = () => global.document.body.querySelector('.sr-export-modal');
  assert.equal(modal().querySelector('.sr-export-pre').textContent, 'saved-line-from-service');

  // 저장 실패: 창이 남고 이유가 보이며 다시 시도할 수 있음
  modal().querySelector('.btn.primary').click();
  await tick();
  assert.match(modal().querySelector('[role="alert"]').textContent, /disk full/);
  assert.equal(modal().querySelector('.btn.primary').disabled, false);
  modal().querySelector('.btn.primary').click();
  await tick();
  assert.equal(modal(), null);

  // 미리보기를 읽지 못하면 다른 내용을 보여 주지 않고 오류를 표시
  load = async () => { throw new Error('service stopped'); };
  host.querySelector('.sr-btn-export').click();
  await tick();
  assert.equal(modal(), null);
  assert.match(host.querySelector('.sr-err-txt').textContent, /service stopped/);
  ctrl.destroy();
});

/* ---------- 6b. v1.3.1 보안 기록 3-벤더 합의안: PC별 그룹화 · PC 타임라인 모달 · 차단 확인 ---------- */
const PEER_WORK = 'wK5d3FCNTRL';
const PEER_HOME = 'nB7home';
const PEER_GUEST = 'gX9guest';

function srFixture() {
  return {
    access: [
      { id: 2, peerId: PEER_HOME, peer: 'home-desktop', ip: '100.88.3.21', event: 'sessionAccepted', detail: 'viewOnly', tsUnix: 900, lastSeenUnix: 900, time: '어제 21:05', detailTime: '어제 21:05:12', tone: 'ok', count: 1, blockable: true },
      { id: 6, peerId: '', peer: '이 PC', ip: '127.0.0.1', event: 'totpDisabled', detail: '', tsUnix: 1250, lastSeenUnix: 1250, time: '18:30', detailTime: '18:30:00', tone: 'vio', count: 1, blockable: false },
      { id: 11, peerId: PEER_WORK, peer: 'work-thinkpad', ip: '100.72.14.8', event: 'sessionAccepted', detail: 'pin', tsUnix: 1100, lastSeenUnix: 1100, time: '17:58', detailTime: '17:58:31', tone: 'ok', count: 1, blockable: true },
      { id: 12, peerId: PEER_WORK, peer: 'work-thinkpad', ip: '100.72.14.8', event: 'sessionEnded', detail: '', tsUnix: 1200, lastSeenUnix: 1200, time: '18:10', detailTime: '18:10:55', tone: 'ok', count: 1, blockable: true },
      { id: 13, peerId: PEER_WORK, peer: 'work-thinkpad', ip: '100.115.92.40', event: 'sessionAccepted', detail: 'approval', tsUnix: 1300, lastSeenUnix: 1300, time: '19:42', detailTime: '19:42:07', tone: 'ok', count: 1, blockable: true },
    ],
    alerts: [
      { id: 3, peerId: PEER_GUEST, peer: 'guest-laptop', ip: '100.91.4.22', event: 'authFailed', detail: 'pin', tsUnix: 800, lastSeenUnix: 830, time: '어제 18:15', detailTime: '어제 18:15:40', tone: 'err', count: 5, dup: '×5', blockable: true },
      { id: 14, peerId: PEER_WORK, peer: 'work-thinkpad', ip: '100.72.14.8', event: 'authFailed', detail: 'pin', tsUnix: 1000, lastSeenUnix: 1040, time: '17:40', detailTime: '17:40:19', tone: 'err', count: 2, dup: '×2', blockable: true },
      { id: 15, peerId: PEER_WORK, peer: 'work-thinkpad', ip: '100.115.92.40', event: 'rateLimited', detail: '', tsUnix: 1400, lastSeenUnix: 1400, time: '19:50', detailTime: '19:50:02', tone: 'warn', count: 1, blockable: true },
    ],
    diags: [{ id: 'd1', tone: 'ok', title: '정상', sub: '정상', time: '현재', code: 'service=running' }],
  };
}

function mountSr(state, actions) {
  const host = global.document.createElement('div');
  global.document.body.replaceChildren(host);
  const ctrl = SR.renderPanel({ container: host, state: Object.assign({ tab: 'access' }, srFixture(), state || {}), actions: actions || {} });
  return { host, ctrl };
}

const srRows = (host) => host.querySelectorAll('.sr-row');
const srTexts = (root, sel) => root.querySelectorAll(sel).map(n => n.textContent);
const bodyOne = (sel) => global.document.body.querySelector(sel);

test('securityRecords.groupEntriesByPeer groups strictly by non-empty peerId and keeps local policy rows flat', () => {
  assert.equal(typeof SR.groupEntriesByPeer, 'function');
  assert.equal(global.window.TD.securityRecords.groupEntriesByPeer, SR.groupEntriesByPeer);
  assert.deepEqual(SR.groupEntriesByPeer(null), []);
  assert.deepEqual(SR.groupEntriesByPeer([]), []);

  const list = [
    { id: 1, peerId: 'peerA', peer: 'alpha', ip: '100.64.0.1', event: 'sessionAccepted', tsUnix: 100 },
    { id: 2, peerId: '', peer: '이 PC', ip: '127.0.0.1', event: 'pinChanged', tsUnix: 150 },
    // 이름·IP 가 peerA 와 완전히 같아도 peerId 가 다르면 절대 묶이지 않음
    { id: 3, peerId: 'peerB', peer: 'alpha', ip: '100.64.0.1', event: 'sessionAccepted', tsUnix: 120 },
    { id: 4, peerId: 'peerA', peer: 'alpha-renamed', ip: '100.64.0.9', event: 'sessionEnded', tsUnix: 200 },
    // 병합된 경고: lastSeenUnix 가 최신 시각, IP 없음, count 4
    { id: 5, peerId: 'peerA', peer: 'alpha-renamed', ip: '', event: 'authFailed', tsUnix: 90, lastSeenUnix: 300, count: 4 },
    { id: 6, peerId: '', peer: '이 PC', ip: '127.0.0.1', event: 'totpDisabled', tsUnix: 250 },
  ];
  const snapshot = JSON.stringify(list);
  const groups = SR.groupEntriesByPeer(list);
  assert.equal(JSON.stringify(list), snapshot, 'input list must not be mutated');

  // 전체는 최신 시각 내림차순, 로컬 정책 행은 묶이지 않고 사이에 끼어 듦
  assert.deepEqual(groups.map(g => [g.peerId, g.grouped, g.latest.id]), [
    ['peerA', true, 5],
    ['', false, 6],
    ['', false, 2],
    ['peerB', true, 3],
  ]);

  const a = groups[0];
  assert.deepEqual(a.entries.map(e => e.id), [5, 4, 1], 'entries are newest-first by lastSeenUnix ?? tsUnix');
  assert.equal(a.entryCount, 3);
  assert.equal(a.totalCount, 6, 'total attempts = sum of counts (4 + 1 + 1)');
  assert.deepEqual(a.distinctIps, ['100.64.0.9', '100.64.0.1']);
  assert.equal(a.ipChanged, true);
  assert.equal(a.primaryIp, '100.64.0.9', 'primary IP is the newest non-empty IP');

  const b = groups[3];
  assert.equal(b.entryCount, 1);
  assert.equal(b.totalCount, 1);
  assert.deepEqual(b.distinctIps, ['100.64.0.1']);
  assert.equal(b.ipChanged, false);

  for (const flat of [groups[1], groups[2]]) {
    assert.equal(flat.entryCount, 1);
    assert.equal(flat.ipChanged, false);
  }

  // 같은 시각이면 tsUnix, 그다음 id 내림차순으로 안정 정렬. 레거시 dup 문자열도 시도 횟수로 집계
  const tie = SR.groupEntriesByPeer([
    { id: 7, peerId: 'p', tsUnix: 10 },
    { id: 9, peerId: 'p', tsUnix: 10, dup: '×3' },
    { id: 8, peerId: 'p', tsUnix: 5, lastSeenUnix: 10 },
    { id: 10, peerId: 'p', tsUnix: 10 },
  ]);
  assert.equal(tie.length, 1);
  assert.deepEqual(tie[0].entries.map(e => e.id), [10, 9, 7, 8]);
  assert.equal(tie[0].totalCount, 6);
  assert.equal(tie[0].primaryIp, '');
});

test('securityRecords grouped view (default): collapsed PC rows, flat 이 PC rows, IP 변경 badge, and no inline block on Access', () => {
  const { host, ctrl } = mountSr();
  assert.equal(ctrl.getState().viewMode, 'grouped');

  const rows = srRows(host);
  assert.deepEqual(rows.map(r => r.querySelector('.sr-peer').textContent), ['work-thinkpad', '이 PC', 'home-desktop']);

  // 원격 PC 묶음: 키보드로 열 수 있는 버튼 역할 행 + 시도 횟수 + 최근 이벤트 + 셰브런
  const workHit = rows[0].querySelector('.sr-row-hit');
  assert.ok(workHit, 'peer rows expose a clickable hit area');
  assert.equal(rows[0].classList.contains('is-link'), true);
  assert.equal(workHit.getAttribute('role'), 'button');
  assert.equal(workHit.getAttribute('tabindex'), '0');
  assert.equal(workHit.getAttribute('aria-haspopup'), 'dialog');
  assert.equal(workHit.dataset.peer, PEER_WORK);
  assert.equal(rows[0].querySelector('.sr-dup').textContent, '×3');
  assert.equal(rows[0].querySelector('.sr-dup').classList.contains('is-quiet'), true);
  assert.equal(rows[0].querySelector('.sr-row-sub').textContent, '최근: ' + SR.formatEvent('sessionAccepted', 'approval'));
  assert.equal(rows[0].querySelector('.sr-time').textContent, '19:42');
  assert.equal(rows[0].querySelector('.sr-chev').textContent, '›');

  // 기록이 1건뿐인 PC: 횟수 배지·'최근:' 접두어 없음
  assert.ok(rows[2].querySelector('.sr-row-hit'));
  assert.equal(rows[2].querySelector('.sr-dup'), null);
  assert.equal(rows[2].querySelector('.sr-row-sub').textContent, SR.formatEvent('sessionAccepted', 'viewOnly'));
  assert.equal(rows[2].querySelector('.sr-ip-changed'), null);

  // 이 PC 로컬 정책 기록: 모달 없는 평면 행
  assert.equal(rows[1].querySelector('.sr-row-hit'), null);
  assert.equal(rows[1].querySelector('.sr-chev'), null);
  assert.equal(rows[1].classList.contains('is-link'), false);
  assert.equal(rows[1].getAttribute('role'), 'listitem');
  assert.equal(rows[1].querySelector('.sr-row-sub').textContent, SR.formatEvent('totpDisabled', ''));

  // 접속·정책 탭에는 인라인 [차단] 이 없음
  assert.equal(host.querySelector('.sr-blk-btn'), null, 'Access tab must not render an inline block button');
  assert.equal(host.querySelector('.sr-row-acts'), null);
  assert.equal(host.querySelector('.sr-blocked-badge'), null);

  // IP 는 기본 숨김, IP 변경 배지는 IP 토글과 무관하게 항상 표시
  assert.equal(host.querySelector('.sr-ip'), null);
  assert.equal(rows[0].querySelector('.sr-ip-changed').textContent, 'IP 변경');
  host.querySelector('.sr-btn-ip').click();
  const shown = srRows(host);
  assert.equal(shown[0].querySelector('.sr-ip').textContent, '100.115.92.40', 'collapsed row shows the newest IP unmasked');
  assert.equal(shown[2].querySelector('.sr-ip').textContent, '100.88.3.21');
  assert.equal(shown[0].querySelector('.sr-ip-changed').textContent, 'IP 변경');
  host.querySelector('.sr-btn-ip').click();
  assert.equal(host.querySelector('.sr-ip'), null);
  assert.equal(srRows(host)[0].querySelector('.sr-ip-changed').textContent, 'IP 변경');

  ctrl.destroy();
});

test('securityRecords peer timeline modal: masked IP by default, raw newest-first rows, block confirm with active-session warning', () => {
  const toggles = [];
  let unchecked = false;
  const { host, ctrl } = mountSr({}, { onToggleBlock: (entry, next) => toggles.push([entry.id, next]), isConnectionUnchecked: () => unchecked });

  // 클릭으로 열기
  srRows(host)[0].querySelector('.sr-row-hit').click();
  const modal = bodyOne('.sr-peer-modal');
  assert.ok(modal, 'peer timeline modal opens on row click');
  assert.equal(modal.getAttribute('role'), 'dialog');
  assert.equal(modal.getAttribute('aria-modal'), 'true');
  assert.equal(modal.querySelector('h2').textContent, 'work-thinkpad');
  assert.equal(modal.parentNode.classList.contains('dlg-back'), true, 'standalone fallback builds .dlg-back > .dlg');

  // 메타: 접힌 행과 달리 IP 는 항상 보이되 기본은 마스킹
  assert.equal(modal.querySelector('.sr-modal-ip').textContent, '100.***.***.40');
  assert.equal(modal.querySelector('.sr-peer-id').textContent, 'wK5d3FCN…');
  assert.equal(modal.querySelector('.sr-ip-changed').textContent, 'IP 변경');
  assert.equal(modal.querySelector('.sr-modal-cap').textContent, '보관된 기록 3건 · 최근 14일');
  assert.equal(modal.querySelector('.sr-blocked-badge'), null);

  // 내부 단일 스크롤 목록: 원본 기록 최신순, 초 단위 시각, 기록별 IP
  const list = modal.querySelector('.sr-modal-list');
  assert.ok(list);
  const mrows = modal.querySelectorAll('.sr-modal-row');
  assert.equal(mrows.length, 3);
  assert.equal(mrows.every(r => r.parentNode === list), true);
  assert.deepEqual(srTexts(modal, '.sr-modal-time'), ['19:42:07', '18:10:55', '17:58:31']);
  assert.deepEqual(mrows.map(r => r.querySelector('.ell').textContent), [
    SR.formatEvent('sessionAccepted', 'approval'),
    SR.formatEvent('sessionEnded', ''),
    SR.formatEvent('sessionAccepted', 'pin'),
  ]);
  assert.deepEqual(srTexts(list, '.sr-ip'), ['100.***.***.40', '100.***.***.8', '100.***.***.8']);

  // 푸터: [이 PC 차단] 왼쪽, [닫기] 오른쪽
  const blockBtn = modal.querySelector('.sr-modal-block');
  const closeBtn = modal.querySelector('.sr-modal-close');
  assert.equal(blockBtn.textContent, '이 PC 차단');
  assert.equal(blockBtn.hidden, false);
  assert.equal(blockBtn.dataset.state, 'open');
  assert.equal(blockBtn.classList.contains('lead'), true);
  assert.equal(closeBtn.textContent, '닫기');
  const foot = blockBtn.parentNode;
  assert.equal(foot.children.indexOf(blockBtn) < foot.children.indexOf(closeBtn), true);

  // [IP 표시] 는 열려 있는 모달에도 제자리에서 반영되고, update() 로 모달이 닫히지 않음
  ctrl.update({ showIp: true });
  assert.equal(bodyOne('.sr-peer-modal'), modal, 'update() must not close or replace the peer modal');
  assert.equal(modal.querySelector('.sr-modal-ip').textContent, '100.115.92.40');
  assert.deepEqual(srTexts(list, '.sr-ip'), ['100.115.92.40', '100.72.14.8', '100.72.14.8']);
  ctrl.update({ showIp: false });
  assert.equal(modal.querySelector('.sr-modal-ip').textContent, '100.***.***.40');

  // 차단은 항상 확인: 취소하면 아무 일도 일어나지 않음. 연결 중이 아니면 경고 없음
  blockBtn.click();
  let confirm = bodyOne('.sr-confirm');
  assert.ok(confirm, 'block opens a confirm dialog first');
  assert.equal(toggles.length, 0);
  assert.equal(confirm.querySelector('h2').textContent, '이 PC를 차단할까요?');
  assert.equal(confirm.querySelector('.lede').textContent, 'work-thinkpad의 원격 접속 요청을 더 이상 받지 않습니다.');
  assert.equal(confirm.querySelector('.sr-confirm-warn'), null);
  confirm.querySelector('.btn.ghost').click();
  assert.equal(bodyOne('.sr-confirm'), null);
  assert.equal(toggles.length, 0);
  assert.ok(bodyOne('.sr-peer-modal'), 'cancelling the confirm keeps the peer modal open');

  // 현재 연결 중인 PC 는 세션 종료 경고를 함께 보여 줌
  ctrl.update({ activePeers: [PEER_WORK] });
  blockBtn.click();
  confirm = bodyOne('.sr-confirm');
  assert.equal(confirm.querySelector('.sr-confirm-warn').textContent, '현재 연결 중인 원격 세션이 즉시 종료됩니다.');
  assert.equal(confirm.querySelector('.sr-confirm-warn').getAttribute('role'), 'alert');
  blockBtn.click();
  assert.equal(global.document.body.querySelectorAll('.sr-confirm').length, 1, 'confirm dialog never stacks');
  // 연결 상태를 모르는 동안에는 연결 중이라고 단정하지 않음 (창이 열려 있어도 바뀜)
  unchecked = true;
  ctrl.update({ activePeers: [PEER_WORK] });
  assert.equal(confirm.querySelector('.sr-confirm-warn').textContent, '이 PC가 아직 연결되어 있다면 그 원격 세션이 즉시 종료됩니다.');
  confirm.querySelector('.btn.ghost').click();
  blockBtn.click();
  confirm = bodyOne('.sr-confirm');
  assert.equal(confirm.querySelector('.sr-confirm-warn').textContent, '이 PC가 아직 연결되어 있다면 그 원격 세션이 즉시 종료됩니다.');
  unchecked = false;
  confirm.querySelector('.sr-confirm-ok').click();
  assert.deepEqual(toggles, [[13, true]]);
  assert.equal(bodyOne('.sr-confirm'), null);

  // 호스트가 차단을 반영하면 모달이 제자리에서 [차단 해제] 로 바뀌고, 해제는 확인 없이 바로 실행
  ctrl.update({ blockedPeers: [PEER_WORK], activePeers: [] });
  assert.equal(blockBtn.textContent, '차단 해제');
  assert.equal(blockBtn.dataset.state, 'blocked');
  assert.equal(blockBtn.classList.contains('danger'), false);
  assert.equal(modal.querySelector('.sr-blocked-badge').textContent, '차단됨');
  blockBtn.click();
  assert.equal(bodyOne('.sr-confirm'), null);
  assert.deepEqual(toggles, [[13, true], [13, false]]);

  closeBtn.click();
  assert.equal(bodyOne('.sr-peer-modal'), null);

  // 키보드: Enter / Space 로 열림, 그 밖의 키는 무시
  let prevented = 0;
  const key = (k) => ({ type: 'keydown', key: k, preventDefault() { prevented += 1; } });
  const homeHit = () => srRows(host)[2].querySelector('.sr-row-hit');
  homeHit().dispatchEvent(key('a'));
  assert.equal(bodyOne('.sr-peer-modal'), null);
  assert.equal(prevented, 0);
  homeHit().dispatchEvent(key('Enter'));
  let homeModal = bodyOne('.sr-peer-modal');
  assert.equal(homeModal.querySelector('h2').textContent, 'home-desktop');
  assert.equal(homeModal.querySelector('.sr-modal-cap').textContent, '보관된 기록 1건 · 최근 14일');
  assert.equal(homeModal.querySelector('.sr-modal-ip').textContent, '100.***.***.21');
  assert.equal(homeModal.querySelector('.sr-peer-id').textContent, PEER_HOME);
  assert.equal(homeModal.querySelector('.sr-ip-changed'), null);
  assert.equal(prevented, 1);
  homeModal.querySelector('.sr-modal-close').click();
  homeHit().dispatchEvent(key(' '));
  homeModal = bodyOne('.sr-peer-modal');
  assert.equal(homeModal.querySelector('h2').textContent, 'home-desktop');
  assert.equal(prevented, 2);

  // 기록이 비워지면 모달은 열린 채 빈 안내로 바뀌고, destroy() 에서만 닫힘
  ctrl.update({ access: [] });
  assert.equal(bodyOne('.sr-peer-modal'), homeModal);
  assert.equal(homeModal.querySelector('.sr-modal-empty').textContent, '보관된 기록이 없습니다.');
  assert.equal(homeModal.querySelector('.sr-modal-cap').textContent, '보관된 기록 0건 · 최근 14일');
  ctrl.destroy();
  assert.equal(bodyOne('.sr-peer-modal'), null);
});

test('securityRecords Alerts tab: sibling block button (never nested), confirm flow, 차단됨 badge, and entry.activeSession warning', () => {
  const toggles = [];
  const base = srFixture();
  base.alerts[0].activeSession = true; // guest-laptop: 백엔드가 직접 표시한 연결 중 세션
  const { host, ctrl } = mountSr({ tab: 'alerts', alerts: base.alerts }, { onToggleBlock: (entry, next) => toggles.push([entry.id, next]) });

  let rows = srRows(host);
  assert.deepEqual(rows.map(r => r.querySelector('.sr-peer').textContent), ['work-thinkpad', 'guest-laptop']);
  assert.equal(rows[0].querySelector('.sr-dup').textContent, '×3', 'total attempts = 1 + 2 merged');
  assert.equal(rows[0].querySelector('.sr-dup').classList.contains('is-quiet'), false);
  assert.equal(rows[0].querySelector('.sr-row-sub').textContent, '최근: ' + SR.formatEvent('rateLimited', ''));
  assert.equal(rows[0].querySelector('.sr-ip-changed').textContent, 'IP 변경');
  assert.equal(rows[1].querySelector('.sr-dup').textContent, '×5');
  assert.equal(rows[1].querySelector('.sr-row-sub').textContent, SR.formatEvent('authFailed', 'pin'));
  assert.equal(host.querySelector('.sr-ip'), null);

  // [차단] 은 행 본문(role=button)의 형제 요소이며 그 안에 중첩되지 않음
  const hit = rows[0].querySelector('.sr-row-hit');
  const acts = rows[0].querySelector('.sr-row-acts');
  const blk = rows[0].querySelector('.sr-blk-btn');
  assert.equal(hit.getAttribute('role'), 'button');
  assert.equal(acts.parentNode, rows[0]);
  assert.equal(hit.parentNode, rows[0]);
  assert.equal(blk.parentNode, acts);
  assert.equal(hit.querySelector('.sr-blk-btn'), null);
  assert.equal(hit.querySelector('button'), null, 'no button may be nested inside the role=button row');
  assert.equal(blk.tagName, 'BUTTON');
  assert.equal(blk.textContent, '차단');
  assert.equal(blk.dataset.blk, PEER_WORK);

  // 클릭은 전파를 막고(모달이 열리지 않음) 확인 대화상자를 먼저 띄움
  let stopped = 0;
  blk.dispatchEvent({ type: 'click', target: blk, currentTarget: blk, preventDefault() {}, stopPropagation() { stopped += 1; } });
  assert.equal(stopped, 1);
  assert.equal(bodyOne('.sr-peer-modal'), null);
  let confirm = bodyOne('.sr-confirm');
  assert.ok(confirm);
  assert.equal(toggles.length, 0);
  assert.equal(confirm.querySelector('.sr-confirm-warn'), null);
  assert.match(confirm.querySelector('.lede').textContent, /^work-thinkpad/);
  confirm.querySelector('.sr-confirm-ok').click();
  assert.deepEqual(toggles, [[15, true]]);
  assert.equal(bodyOne('.sr-confirm'), null);

  // entry.activeSession === true 인 PC 는 activePeers 없이도 경고 표시
  rows[1].querySelector('.sr-blk-btn').click();
  confirm = bodyOne('.sr-confirm');
  assert.equal(confirm.querySelector('.sr-confirm-warn').textContent, '현재 연결 중인 원격 세션이 즉시 종료됩니다.');
  confirm.querySelector('.btn.ghost').click();
  assert.deepEqual(toggles, [[15, true]]);

  // 차단된 PC 는 버튼 대신 '차단됨' 배지, 나머지 PC 는 버튼 유지
  ctrl.update({ blockedPeers: [PEER_GUEST] });
  rows = srRows(host);
  assert.equal(rows[1].querySelector('.sr-blocked-badge').textContent, '차단됨');
  assert.equal(rows[1].querySelector('.sr-blk-btn'), null);
  assert.equal(rows[1].querySelector('.sr-blocked-badge').parentNode, rows[1].querySelector('.sr-row-acts'));
  assert.equal(rows[0].querySelector('.sr-blk-btn').textContent, '차단');
  assert.equal(rows[0].querySelector('.sr-blocked-badge'), null);

  // 차단된 PC 행을 열면 모달에서 [차단 해제] 가능
  rows[1].querySelector('.sr-row-hit').click();
  const modal = bodyOne('.sr-peer-modal');
  assert.equal(modal.querySelector('h2').textContent, 'guest-laptop');
  assert.equal(modal.querySelector('.sr-modal-block').textContent, '차단 해제');
  assert.deepEqual(srTexts(modal, '.sr-dup'), ['×5']);
  modal.querySelector('.sr-modal-block').click();
  assert.deepEqual(toggles, [[15, true], [3, false]]);

  ctrl.destroy();
  assert.equal(bodyOne('.sr-peer-modal'), null);
});

test('securityRecords PC별 ↔ 시간순 toggle: flat chronological rows with masked IP, and the same peer modal from a timeline row', () => {
  const modes = [];
  const { host, ctrl } = mountSr({}, { onViewModeChange: (mode) => modes.push(mode) });

  const seg = host.querySelector('.sr-view-seg');
  assert.equal(seg.getAttribute('role'), 'group');
  assert.equal(seg.classList.contains('seg'), true);
  assert.deepEqual(srTexts(seg, 'button'), ['PC별', '시간순']);

  host.querySelector('button[data-view="grouped"]').click();
  assert.deepEqual(modes, [], 'clicking the active view is a no-op');

  host.querySelector('button[data-view="timeline"]').click();
  assert.deepEqual(modes, ['timeline']);
  assert.equal(ctrl.getState().viewMode, 'timeline');

  const rows = srRows(host);
  assert.deepEqual(rows.map(r => r.querySelector('.sr-peer').textContent), ['work-thinkpad', '이 PC', 'work-thinkpad', 'work-thinkpad', 'home-desktop']);
  assert.deepEqual(srTexts(host, '.sr-time'), ['19:42', '18:30', '18:10', '17:58', '어제 21:05']);
  assert.deepEqual(srTexts(host, '.sr-row-sub'), [
    SR.formatEvent('sessionAccepted', 'approval'),
    SR.formatEvent('totpDisabled', ''),
    SR.formatEvent('sessionEnded', ''),
    SR.formatEvent('sessionAccepted', 'pin'),
    SR.formatEvent('sessionAccepted', 'viewOnly'),
  ]);
  assert.deepEqual(srTexts(host, '.sr-ip'), ['100.***.***.40', SR.maskIp('127.0.0.1', false), '100.***.***.8', '100.***.***.8', '100.***.***.21']);
  assert.equal(host.querySelector('.sr-ip-changed'), null);
  assert.equal(host.querySelector('.sr-dup'), null);
  assert.equal(host.querySelector('.sr-blk-btn'), null);
  assert.equal(rows[1].querySelector('.sr-row-hit'), null, '이 PC rows stay flat in timeline view too');

  // 시간순 행을 눌러도 같은 PC 타임라인 모달
  rows[3].querySelector('.sr-row-hit').click();
  const modal = bodyOne('.sr-peer-modal');
  assert.equal(modal.querySelector('h2').textContent, 'work-thinkpad');
  assert.equal(modal.querySelectorAll('.sr-modal-row').length, 3);
  modal.querySelector('.sr-modal-close').click();

  // 실패·차단 탭의 시간순 보기: 기록별 병합 횟수와 형제 [차단] 버튼
  host.querySelector('button[data-tab="alerts"]').click();
  assert.equal(ctrl.getState().viewMode, 'timeline', 'view mode survives tab switches');
  const arows = srRows(host);
  assert.deepEqual(arows.map(r => r.dataset.peer), [PEER_WORK, PEER_WORK, PEER_GUEST]);
  assert.deepEqual(srTexts(host, '.sr-dup'), ['×2', '×5']);
  assert.equal(host.querySelectorAll('.sr-blk-btn').length, 3);
  assert.equal(arows.every(r => r.querySelector('.sr-row-hit').querySelector('button') === null), true);

  host.querySelector('button[data-view="grouped"]').click();
  assert.deepEqual(modes, ['timeline', 'grouped']);
  assert.equal(srRows(host).length, 2);

  // 호스트가 준 viewMode 는 update() 로도 반영되고 잘못된 값은 PC별로 정규화
  ctrl.update({ viewMode: 'timeline' });
  assert.equal(host.querySelector('button[data-view="timeline"]').getAttribute('aria-pressed'), 'true');
  ctrl.update({ viewMode: 'bogus' });
  assert.equal(ctrl.getState().viewMode, 'grouped');
  ctrl.destroy();
});

test('securityRecords update() preserves scroll position, keyboard focus, and open modals; only a tab switch resets scroll', () => {
  const { host, ctrl } = mountSr();

  const before = host.querySelector('.sr-scroll');
  before.scrollTop = 120;
  ctrl.update({ access: srFixture().access });
  const after = host.querySelector('.sr-scroll');
  assert.notEqual(after, before, 'the list is redrawn');
  assert.equal(after.scrollTop, 120, 'scrollTop survives update()');

  host.querySelector('.sr-btn-ip').click();
  assert.equal(host.querySelector('.sr-scroll').scrollTop, 120, 'scrollTop survives the IP toggle');
  ctrl.update({ busy: { clear: true } });
  assert.equal(host.querySelector('.sr-scroll').scrollTop, 120);

  // 포커스가 있던 행은 다시 그린 뒤에도 같은 PC 행으로 복원
  const hit = srRows(host)[0].querySelector('.sr-row-hit');
  hit.focus();
  ctrl.update({ busy: {} });
  const focused = global.document.activeElement;
  assert.notEqual(focused, hit);
  assert.equal(focused.isConnected, true);
  assert.equal(focused.dataset.peer, PEER_WORK);
  assert.equal(focused.classList.contains('sr-row-hit'), true);

  // 탭 전환 때만 맨 위로
  host.querySelector('button[data-tab="alerts"]').click();
  assert.equal(host.querySelector('.sr-scroll').scrollTop, 0, 'tab switch resets scroll');
  host.querySelector('.sr-scroll').scrollTop = 48;
  ctrl.update({ alerts: srFixture().alerts });
  assert.equal(host.querySelector('.sr-scroll').scrollTop, 48);

  // PC 타임라인 모달 · 진단 요약 모달은 update() 로 닫히지 않고 destroy() 에서만 닫힘
  srRows(host)[0].querySelector('.sr-row-hit').click();
  const peerModal = bodyOne('.sr-peer-modal');
  assert.ok(peerModal);
  const modalList = peerModal.querySelector('.sr-modal-list');
  modalList.scrollTop = 30;
  ctrl.update({ tab: 'diag' });
  host.querySelector('.sr-btn-export').click();
  const exportModal = bodyOne('.sr-export-modal');
  assert.ok(exportModal);
  for (let i = 0; i < 3; i += 1) {
    ctrl.update({ diags: srFixture().diags, alerts: srFixture().alerts });
  }
  assert.equal(bodyOne('.sr-peer-modal'), peerModal, 'peer modal stays open across update()');
  assert.equal(bodyOne('.sr-export-modal'), exportModal, 'export modal stays open across update()');
  assert.equal(peerModal.querySelector('.sr-modal-list'), modalList);
  assert.equal(modalList.scrollTop, 30, 'modal list keeps its own scroll position');
  assert.equal(peerModal.querySelectorAll('.sr-modal-row').length, 2, 'modal keeps the tab it was opened from');

  ctrl.destroy();
  assert.equal(bodyOne('.sr-peer-modal'), null);
  assert.equal(bodyOne('.sr-export-modal'), null);
  assert.equal(host.querySelector('.sr-panel'), null);
});

test('v1.3.1 security log strings are complete in ko/en/zh/ja and the whole grouped UI renders with zero missing keys', () => {
  const ctx = {
    TD: {},
    addEventListener: () => {},
    location: { search: '' },
    navigator: { language: 'ko' },
    document: { documentElement: { setAttribute: () => {} }, querySelectorAll: () => [], addEventListener: () => {} },
    localStorage: { getItem: () => null, setItem: () => {} },
    console,
  };
  ctx.window = ctx;
  ctx.globalThis = ctx;
  vm.runInNewContext(fs.readFileSync(path.join(ROOT, 'ui', 'scripts', 'i18n.js'), 'utf8'), ctx);
  for (const f of fs.readdirSync(path.join(ROOT, 'ui', 'scripts', 'i18n')).filter(x => x.endsWith('.js'))) {
    vm.runInNewContext(fs.readFileSync(path.join(ROOT, 'ui', 'scripts', 'i18n', f), 'utf8'), ctx);
  }
  const { i18n, t } = ctx.TD;

  const vars = { event: 'EVT', n: 3, days: 14, peer: 'PEER-X' };
  const strings = [
    '보기 방식', 'PC별', '시간순', 'IP 변경', '차단됨', '최근: {event}',
    '보관된 기록 {n}건 · 최근 {days}일', '보관된 기록이 없습니다.',
    '이 PC 차단', '차단 해제', '이 PC를 차단할까요?',
    '{peer}의 원격 접속 요청을 더 이상 받지 않습니다.',
    '현재 연결 중인 원격 세션이 즉시 종료됩니다.',
    '이 PC가 아직 연결되어 있다면 그 원격 세션이 즉시 종료됩니다.',
    '차단', '닫기', '취소', '이 PC', 'IP 표시', 'IP 숨김',
    '{peer} 수신 차단', '{peer} 수신 차단 해제',
  ];
  const HANGUL = /[\u3131-\u318e\uac00-\ud7a3]/;
  const seen = {};
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    i18n.setPref(lang);
    seen[lang] = strings.map((src) => {
      const out = String(t(src, vars));
      assert.ok(out.trim().length > 0, `${src} must not be empty in ${lang}`);
      assert.equal(/[{}]/.test(out), false, `${src} must substitute every placeholder in ${lang}, got: ${out}`);
      assert.equal(/[\r\n]/.test(out), false);
      if (lang !== 'ko') {
        assert.equal(HANGUL.test(out), false, `${src} must be translated in ${lang}, got: ${out}`);
      }
      for (const key of Object.keys(vars)) {
        if (src.includes('{' + key + '}')) assert.ok(out.includes(String(vars[key])), `${src} keeps {${key}} in ${lang}`);
      }
      return out;
    });
    assert.deepEqual(Array.from(i18n.missing), [], `Zero missing i18n keys allowed in ${lang}`);
  }
  assert.deepEqual(seen.ko, strings.map((src) => src.replace(/\{(\w+)\}/g, (_, k) => String(vars[k]))));
  // 세 언어의 번역이 서로 다른 문자열이어야 열 순서(ko, en, zh, ja) 가 뒤섞이지 않았음을 보장
  assert.equal(/^[\x20-\x7e·]+$/.test(seen.en.join('')), true, 'English strings are plain ASCII (plus the · separator)');
  assert.equal(/[\u3040-\u30ff]/.test(seen.ja.join('')), true, 'Japanese column contains kana');
  assert.equal(/[\u3040-\u30ff]/.test(seen.zh.join('')), false, 'Chinese column contains no kana');

  // 실제 렌더 경로(행 · 모달 · 확인 대화상자 · 배지)가 모두 번역을 거치는지 4개 언어로 확인
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    i18n.setPref(lang);
    const host = global.document.createElement('div');
    global.document.body.replaceChildren(host);
    const ctrl = SR.renderPanel({
      container: host,
      t,
      state: Object.assign({ tab: 'access', activePeers: [PEER_WORK] }, srFixture()),
      actions: { onToggleBlock: () => {} },
    });
    assert.equal(host.querySelector('button[data-view="grouped"]').textContent, t('PC별'));
    assert.equal(host.querySelector('button[data-view="timeline"]').textContent, t('시간순'));
    assert.equal(host.querySelector('.sr-ip-changed').textContent, t('IP 변경'));
    assert.equal(
      srRows(host)[0].querySelector('.sr-row-sub').textContent,
      t('최근: {event}', { event: SR.formatEvent('sessionAccepted', 'approval', t) })
    );
    srRows(host)[0].querySelector('.sr-row-hit').click();
    const modal = bodyOne('.sr-peer-modal');
    assert.equal(modal.querySelector('.sr-modal-cap').textContent, t('보관된 기록 {n}건 · 최근 {days}일', { n: 3, days: 14 }));
    assert.equal(modal.querySelector('.sr-modal-block').textContent, t('이 PC 차단'));
    assert.equal(modal.querySelector('.sr-modal-close').textContent, t('닫기'));
    modal.querySelector('.sr-modal-block').click();
    const confirm = bodyOne('.sr-confirm');
    assert.equal(confirm.querySelector('h2').textContent, t('이 PC를 차단할까요?'));
    assert.equal(confirm.querySelector('.sr-confirm-warn').textContent, t('현재 연결 중인 원격 세션이 즉시 종료됩니다.'));
    assert.equal(confirm.querySelector('.sr-confirm-ok').textContent, t('차단'));
    assert.equal(confirm.querySelector('.btn.ghost').textContent, t('취소'));
    confirm.querySelector('.sr-confirm-ok').click();
    ctrl.update({ blockedPeers: [PEER_WORK, PEER_GUEST], access: [] });
    assert.equal(modal.querySelector('.sr-modal-empty').textContent, t('보관된 기록이 없습니다.'));
    host.querySelector('button[data-tab="alerts"]').click();
    assert.equal(host.querySelector('.sr-blocked-badge').textContent, t('차단됨'));
    host.querySelector('button[data-view="timeline"]').click();
    host.querySelector('.sr-btn-ip').click();
    if (lang !== 'ko') {
      const chrome = [
        ...srTexts(host, '.sr-view-seg button'),
        ...srTexts(host, '.sr-blocked-badge'),
        ...srTexts(host, '.sr-row-sub'),
        host.querySelector('.sr-btn-ip').textContent,
        host.querySelector('.sr-foot-l').textContent,
        modal.querySelector('.sr-modal-block').textContent,
        modal.querySelector('.sr-modal-empty').textContent,
      ].join('|');
      assert.equal(HANGUL.test(chrome), false, `security log UI must be fully translated in ${lang}, got: ${chrome}`);
    }
    ctrl.destroy();
    assert.deepEqual(Array.from(i18n.missing), [], `Rendering the security log must not miss i18n keys in ${lang}`);
  }
});

const OTP_SECRET = 'JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP';

/* The key comes from the backend. The app makes none of its own, so a window without a valid one must not open. */
test('the OTP setup window needs the key of the backend and never makes one', () => {
  global.document.body.replaceChildren();
  for (const secret of [undefined, null, '', 'JBSWY3DPEHPK3PXP', 'not-a-key-1890', 'JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PX!']) {
    assert.throws(() => AUTH.openTotpSetupDialog({ secret, otpauthUri: 'otpauth://totp/a?secret=b' }), (e) => {
      assert.equal(e.message, 'OTP 키를 받지 못했습니다 · 다시 시도하세요');
      return true;
    }, String(secret));
    assert.equal(bodyOne('.auth-totp-modal'), null, String(secret));
  }
  const dialog = AUTH.openTotpSetupDialog({ secret: 'jbsw y3dp ehpk 3pxp jbsw y3dp ehpk 3pxp', otpauthUri: 'otpauth://totp/a?secret=b' });
  assert.equal(dialog.el.querySelector('.auth-secret-pill').textContent.replace(/ /g, ''), OTP_SECRET);
  dialog.close('test');
  for (const file of ['auth-modals.js', 'settings.js', 'settings-access.js']) {
    assert.doesNotMatch(fs.readFileSync(path.join(ROOT, 'ui', 'scripts', file), 'utf8'), /Math\.random/, file);
  }
});

/* A window that has nobody to do its work used to close as if it had been done, or changed only the screen. */
test('a missing handler never looks like a finished change', async () => {
  const container = global.document.createElement('div');
  global.document.body.replaceChildren(container);
  const section = AUTH.renderHostAuthSection({
    container,
    state: { unattendedMode: 'PinOnly', pinConfigured: true, totpConfigured: true, codes: [{ id: 1, hint: 'K7M9-••••', viewOnly: true, rem: '1시간' }], codesError: '오류' },
  });
  for (const selector of ['button[data-revoke-otc="1"]', 'button[data-mode="TotpOnly"]', 'button[data-action="totp-setup"]', 'button[data-action="totp-disable"]', 'button[data-action="otc-issue"]', 'button[data-action="otc-retry"]']) {
    assert.throws(() => container.querySelector(selector).click(), TypeError, selector);
  }
  assert.equal(section.getState().codesCount, 1, 'the code is still valid and still shown');
  assert.equal(section.getState().unattendedMode, 'PinOnly');
  assert.equal(container.querySelector('button[data-mode="PinOnly"]').getAttribute('aria-pressed'), 'true');
  section.destroy();

  const stays = async (dialog, name, fill, reason = /\S/) => {
    fill(dialog.el);
    dialog.el.querySelector('.btn.primary').click();
    await new Promise(resolve => setTimeout(resolve, 0));
    assert.equal(dialog.el.isConnected, true, name + ' stays open');
    const line = dialog.el.querySelector('.auth-err-line') || dialog.el.querySelector('.err-msg');
    assert.match(line.textContent, reason, name + ' says that it failed');
    dialog.close('test');
  };
  await stays(AUTH.openTotpSetupDialog({ secret: OTP_SECRET }), 'OTP setup', el => { el.querySelector('.auth-otp-inp').value = '123456'; });
  await stays(AUTH.openOtcIssueDialog({}), 'one-time code', () => {}, /onIssue handler missing/); // not the error of a call that went wrong
  const client = { peerName: 'HOME-PC', peerIp: '100.72.14.11', policy: 'PinOnly' };
  await stays(AUTH.openClientAuthDialog(client), 'sign-in', el => { el.querySelector('input[type="password"]').value = '739154'; });
  const approval = AUTH.openClientAuthDialog(client);
  assert.throws(() => approval.el.querySelector('.btn.ghost.sm').click(), TypeError);
  assert.equal(approval.el.isConnected, true);
  approval.close('test');

  const { host, ctrl } = mountSr({ tab: 'alerts', error: '오류' });
  srRows(host)[0].querySelector('.sr-blk-btn').dispatchEvent({ type: 'click', preventDefault() {}, stopPropagation() {} });
  const confirm = bodyOne('.sr-confirm');
  assert.throws(() => confirm.querySelector('.sr-confirm-ok').click(), TypeError);
  assert.equal(bodyOne('.sr-confirm'), confirm, 'the question stays open');
  confirm.querySelector('.btn.ghost').click();
  assert.equal(host.querySelector('.sr-blocked-badge'), null, 'nothing is shown as blocked');
  host.querySelector('.sr-btn-clear').click();
  assert.throws(() => bodyOne('.sr-clear-confirm').querySelector('.sr-confirm-ok').click(), TypeError);
  bodyOne('.sr-clear-confirm').querySelector('.btn.ghost').click();
  assert.throws(() => host.querySelector('.sr-err-line').querySelector('button').click(), TypeError);
  assert.ok(host.querySelector('.sr-err-line'), 'the error stays');
  ctrl.destroy();
});

/* ---------- 7. authModals (호스트 설정 + OTP 모달 + 클라이언트 인증창) DOM 동작 검증 ---------- */
test('authModals supports PIN-free TotpOnly mode, 2-tab TOTP modal, and hides/disables 24h remember on OTC tab', () => {
  // UNATTENDED_MODES 검증: OTP 단독은 PIN 비필수
  assert.deepEqual(AUTH.UNATTENDED_MODES.map(m => [m.value, m.label, m.requiresPin, m.requiresTotp]), [
    ['PinOnly', 'PIN만', true, false],
    ['TotpOnly', 'OTP 단독', false, true],
    ['PinAndTotp', 'PIN + OTP', true, true],
  ]);

  // 호스트 설정 섹션
  const container = global.document.createElement('div');
  global.document.body.replaceChildren(container);
  let lastMode = null;
  const sec = AUTH.renderHostAuthSection({
    container,
    state: {
      unattendedMode: 'PinOnly',
      pinConfigured: false,
      totpConfigured: true,
      codes: [{ id: 1, hint: 'K7M9-••••', viewOnly: true, rem: '1시간 58분 남음' }],
    },
    actions: { onModeChange: (m) => { lastMode = m; } },
  });
  container.querySelector('button[data-mode="TotpOnly"]').click();
  assert.equal(lastMode, 'TotpOnly');
  assert.equal(sec.getState().unattendedMode, 'TotpOnly');
  assert.match(container.querySelector('.auth-pill').textContent, /보기 전용/);
  sec.destroy();

  // OTP 등록 모달: [새 키 생성] QR SVG <-> [기존 OTP 키 가져오기] 2-탭 스위처
  const svg = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"><path d="M0 0h1v1h-1z"/></svg>';
  const totpDlg = AUTH.openTotpSetupDialog({ secret: OTP_SECRET, qrSvg: svg });
  assert.equal(totpDlg.el.querySelector('.auth-qr-frame > img').getAttribute('src'), 'data:image/svg+xml;base64,' + Buffer.from(svg).toString('base64'));
  assert.equal(totpDlg.el.querySelector('.auth-qr-frame svg'), null, 'the picture is never markup of the page');
  assert.equal(totpDlg.el.querySelector('[data-panel="generate"]').hidden, false);
  assert.equal(totpDlg.el.querySelector('[data-panel="import"]').hidden, true);
  totpDlg.el.querySelector('button[data-totp-tab="import"]').click();
  assert.equal(totpDlg.el.querySelector('[data-panel="generate"]').hidden, true);
  assert.equal(totpDlg.el.querySelector('[data-panel="import"]').hidden, false);
  totpDlg.close('test');

  // 클라이언트 인증창: TotpOnly(PIN 없음) + EXT_AUTH_TOTP_OTC -> OTC 탭에서 24h 기억 숨김 & 비활성화
  const clientDlg = AUTH.openClientAuthDialog({
    peerName: 'OFFICE-PC',
    peerIp: '100.72.14.8',
    policy: 'TotpOnly',
    supportsTotpOtc: true,
    defaultRemember: true,
  });
  assert.equal(clientDlg.el.querySelector('input[type="password"]'), null, 'TotpOnly must not require PIN input');
  assert.ok(clientDlg.el.querySelector('.auth-otp-inp'), 'TotpOnly must show OTP input');
  const remWrap = clientDlg.el.querySelector('.auth-chk');
  const remInput = remWrap.querySelector('input');
  assert.equal(remWrap.hidden, false);
  assert.equal(remInput.disabled, false);
  assert.equal(remInput.checked, true);

  clientDlg.el.querySelector('button[data-cmode="otc"]').click();
  assert.equal(remWrap.hidden, true, '24h remember must be hidden on OTC tab');
  assert.equal(remInput.disabled, true, '24h remember must be disabled on OTC tab');
  assert.equal(remInput.checked, false, '24h remember must be unchecked on OTC tab');
  clientDlg.close('test');

  // 1회용 접속 코드 발급 모달: 발급 전 마스킹 자리표시자 · 기본 2시간 · 원격 제어 -> 24시간 · 보기 전용 전환 검증
  const otcDlg = AUTH.openOtcIssueDialog();
  assert.equal(otcDlg.el.querySelector('.auth-big-val').textContent, '••••-••••');
  assert.equal(otcDlg.el.querySelector('.auth-big-val').dataset.state, 'pending');
  assert.equal(
    otcDlg.el.querySelector('.auth-big-meta').textContent,
    '2시간 · 원격 제어 · 1회 사용 즉시 폐기 (재조회 불가)'
  );
  otcDlg.el.querySelector('button[data-ttl="24h"]').click();
  otcDlg.el.querySelector('button[data-perm="viewOnly"]').click();
  assert.equal(
    otcDlg.el.querySelector('.auth-big-meta').textContent,
    '24시간 · 보기 전용 · 1회 사용 즉시 폐기 (재조회 불가)'
  );
  assert.equal(otcDlg.el.querySelector('.auth-big-val').textContent, '••••-••••');
  otcDlg.close('test');

  // 클라이언트 인증창: PinAndTotp -> PIN + OTP 둘 다 표시
  const bothDlg = AUTH.openClientAuthDialog({
    peerName: 'WORK-PC',
    peerIp: '100.72.14.10',
    policy: 'PinAndTotp',
    supportsTotpOtc: true,
  });
  assert.ok(bothDlg.el.querySelector('input[type="password"]'), 'PinAndTotp shows PIN input');
  assert.ok(bothDlg.el.querySelector('.auth-otp-inp'), 'PinAndTotp shows OTP input');
  bothDlg.close('test');

  // 레거시 호스트(EXT_AUTH_TOTP_OTC 미지원): 1회용 코드 탭 숨김
  const legacyDlg = AUTH.openClientAuthDialog({
    peerName: 'OLD-PC',
    peerIp: '100.72.14.9',
    policy: 'PinOnly',
    supportsTotpOtc: false,
  });
  assert.equal(legacyDlg.el.querySelector('.auth-client-tabs'), null, 'legacy host without EXT_AUTH_TOTP_OTC hides OTC switcher');
  assert.ok(legacyDlg.el.querySelector('input[type="password"]'), 'PinOnly shows PIN input');
  legacyDlg.close('test');
});

test('authModals submission payloads enforce Base32 import validation, PIN-free TotpOnly, and OTC remember=false', async () => {
  // 1) 기존 OTP 키 가져오기 검증 및 정규화 전달
  let confirmed = null;
  const impDlg = AUTH.openTotpSetupDialog({
    secret: OTP_SECRET,
    initialTab: 'import',
    onConfirm: async (payload) => { confirmed = payload; },
  });
  const secretInp = impDlg.el.querySelector('.auth-secret-inp');
  const otpInp = impDlg.el.querySelector('.auth-otp-inp');
  secretInp.value = 'JBSWY3DPEHPK3PXP'; // 10 bytes (too short)
  otpInp.value = '123 456';
  impDlg.el.querySelector('.btn.primary').click();
  await Promise.resolve();
  assert.equal(confirmed, null, 'short Base32 key must be rejected');
  assert.match(impDlg.el.querySelector('.err-msg').textContent, /26자 이상의 비밀 키/);

  // A wrong code is explained in words, never with the raw backend text.
  const wrong = AUTH.openTotpSetupDialog({
    secret: OTP_SECRET,
    initialTab: 'import',
    onConfirm: async () => { throw '[td:totp.invalidCode] Invalid authenticator code'; },
  });
  const TD = global.window.TD;
  const ipcBefore = TD.ipc;
  TD.ipc = { ...ipcBefore, errText: e => (String(e).startsWith('[td:totp.invalidCode]') ? '코드가 맞지 않습니다' : String(e)) };
  wrong.el.querySelector('.auth-secret-inp').value = 'JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP';
  wrong.el.querySelector('.auth-otp-inp').value = '123456';
  wrong.el.querySelector('.btn.primary').click();
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(wrong.el.querySelector('.err-msg').textContent, '코드가 맞지 않습니다');
  TD.ipc = ipcBefore;
  wrong.close('test');

  secretInp.value = 'jbsw-y3dp ehpk-3pxp jbsw-y3dp ehpk-3pxp'; // 20 bytes
  impDlg.el.querySelector('.btn.primary').click();
  await Promise.resolve();
  assert.deepEqual(confirmed, {
    mode: 'import',
    secret: 'JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP',
    code: '123456',
  });
  assert.equal(secretInp.value, '', 'secret input wiped on close');
  assert.equal(otpInp.value, '', 'OTP input wiped on close');

  // 2) TotpOnly 제출: PIN 없이 6자리 OTP + remember=true 전달
  let totpPayload = null;
  const tDlg = AUTH.openClientAuthDialog({
    peerName: 'HOME-PC',
    peerIp: '100.72.14.11',
    policy: 'TotpOnly',
    supportsTotpOtc: true,
    defaultRemember: true,
    onSubmit: async (p) => { totpPayload = p; },
  });
  tDlg.el.querySelector('.auth-otp-inp').value = '482 910';
  tDlg.el.querySelector('.btn.primary').click();
  await Promise.resolve();
  assert.deepEqual(totpPayload, {
    authKind: 'totp',
    policy: 'TotpOnly',
    pin: null,
    otp: '482910',
    otc: null,
    remember: true,
  });

  // 3) OTC 탭 제출: defaultRemember=true 여도 반드시 remember=false 전달
  let otcPayload = null;
  const oDlg = AUTH.openClientAuthDialog({
    peerName: 'HOME-PC',
    peerIp: '100.72.14.11',
    policy: 'PinAndTotp',
    supportsTotpOtc: true,
    defaultRemember: true,
    initialTab: 'otc',
    onSubmit: async (p) => { otcPayload = p; },
  });
  oDlg.el.querySelector('.auth-code-inp').value = 'k7m9 4x2p';
  oDlg.el.querySelector('.btn.primary').click();
  await Promise.resolve();
  assert.deepEqual(otcPayload, {
    authKind: 'otc',
    policy: 'PinAndTotp',
    pin: null,
    otp: null,
    otc: 'K7M9-4X2P',
    remember: false,
  });
});

function loadI18n() {
  const ctx = {
    TD: {},
    addEventListener: () => {},
    location: { search: '' },
    navigator: { language: 'ko' },
    document: { documentElement: { setAttribute: () => {} }, querySelectorAll: () => [], addEventListener: () => {} },
    localStorage: { getItem: () => null, setItem: () => {} },
    console,
  };
  ctx.window = ctx;
  ctx.globalThis = ctx;
  vm.runInNewContext(fs.readFileSync(path.join(ROOT, 'ui', 'scripts', 'i18n.js'), 'utf8'), ctx);
  for (const f of fs.readdirSync(path.join(ROOT, 'ui', 'scripts', 'i18n')).filter(x => x.endsWith('.js'))) {
    vm.runInNewContext(fs.readFileSync(path.join(ROOT, 'ui', 'scripts', 'i18n', f), 'utf8'), ctx);
  }
  return ctx.TD;
}

/* ---------- 8. 백엔드 보안 로그 camelCase 이벤트명 & 신규 [td:...] 오류 코드 4개 언어 현지화 ---------- */
test('securityRecords formats backend camelCase events/details across 4 locales and preserves unknown custom text safely', () => {
  assert.equal(typeof SR.formatEvent, 'function');
  const { i18n, t } = loadI18n();

  const backendEvents = [
    'sessionAccepted', 'sessionEnded', 'authFailed', 'rateLimited', 'blockedPeer', 'approvalCancelled',
    'hostEnabled', 'hostDisabled', 'hostDisarmed', 'pinChanged', 'totpConfigured',
    'unattendedAuthChanged', 'totpDisabled', 'oneTimeCodeIssued', 'oneTimeCodeRevoked',
    'rememberPolicyChanged', 'deviceRevoked', 'peerPolicyChanged', 'defaultPolicyChanged', 'peerTagPolicyChanged',
    'peerViewOnlyChanged', 'hostOptionsChanged', 'hevcChanged', 'curtainChanged',
    'autoLockChanged', 'disarmTimerChanged', 'ghostPointerChanged', 'preLoginChanged', 'cleared',
  ];
  const backendDetails = [
    'viewOnly', 'control', 'enabled', 'disabled', 'approval', 'pin', 'resume',
    'rememberedDevice', 'totp', 'oneTimeCode', 'pinOnly', 'totpOnly', 'pinAndTotp',
    'normal', 'alwaysApprove', 'blocked', 'allowAll', 'restricted', 'allowlistOnly',
    'autoLockEnabled', 'autoLockDisabled', 'ghostPointerEnabled', 'ghostPointerDisabled',
    'disarmScheduled', 'disarmCleared',
  ];
  const newErrorCodes = [
    'totp.invalidCode', 'totp.notConfigured', 'otc.limit', 'otc.invalidTtl', 'otc.unknown',
    'host.invalidDisarmTime', 'host.securityUnavailable', 'service.rejected',
    'diag.exportUnavailable', 'diag.exportBusy', 'diag.exportType', 'diag.exportFailed',
    'pointer.unsupported', 'otp_required', 'totp_only_required', 'totp_unsupported', 'otc_unavailable',
  ];

  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    i18n.setPref(lang);
    assert.equal(SR.formatEvent('approvalCancelled', '', t), { ko: '승인 전에 상대가 취소함', en: 'Canceled by the other PC before approval', zh: '对方在批准前已取消', ja: '承認前に相手がキャンセル' }[lang]);
    for (const ev of backendEvents) {
      const rendered = SR.formatEvent(ev, '', t);
      assert.ok(rendered.length > 0 && rendered !== ev, `${ev} must translate in ${lang}, got: ${rendered}`);
      assert.equal(/[\r\n]/.test(rendered), false, `${ev} must stay single-line`);
    }
    for (const det of backendDetails) {
      assert.ok(SR.DETAIL_LABELS[det], `DETAIL_LABELS missing ${det}`);
      const rendered = SR.formatEvent('sessionAccepted', det, t);
      const detPart = rendered.split(' · ')[1];
      assert.equal(detPart, t(SR.DETAIL_LABELS[det]), `detail ${det} must translate in ${lang}, got: ${rendered}`);
      assert.notEqual(detPart, det, `detail ${det} must not stay raw keyword in ${lang}`);
      assert.equal(/[\r\n]/.test(rendered), false);
    }
    for (const code of newErrorCodes) {
      assert.ok(i18n.CODES[code], `i18n.CODES missing ${code}`);
      const msg = i18n.err(`[td:${code}] raw english detail`);
      assert.equal(msg.includes('raw english detail'), false, `[td:${code}] must map cleanly in ${lang}`);
      assert.ok(msg.length > 0);
    }
    // One name for this sign-in, here and in the settings.
    const name = { ko: '24시간 인증 유지', en: '24-hour sign-in', zh: '24 小时', ja: '24時間維持' }[lang];
    assert.equal(SR.formatEvent('sessionAccepted', 'rememberedDevice', t).split(' · ')[1], t('24시간 인증 유지'));
    for (const text of [SR.formatEvent('deviceRevoked', '', t), SR.formatEvent('rememberPolicyChanged', '', t)]) assert.ok(text.includes(name), text);
    assert.deepEqual(Array.from(i18n.missing), [], `Zero missing i18n keys allowed in ${lang}`);
  }

  // 알 수 없는 커스텀 이벤트 및 커스텀 텍스트는 제어문자/개행만 정제하여 안전하게 그대로 표시
  assert.equal(SR.formatEvent('customVendorAudit', 'custom note\nline2', t), 'customVendorAudit · custom note line2');
  assert.equal(SR.formatEvent('sessionAccepted', 'custom-tag', t), `${SR.formatEvent('sessionAccepted', '', t)} · custom-tag`);

  // renderPanel이 event/detail 필드와 레거시 sub 문자열 둘 다 정확히 렌더링
  i18n.setPref('en');
  const host = global.document.createElement('div');
  global.document.body.replaceChildren(host);
  const ctrl = SR.renderPanel({
    container: host,
    t,
    state: {
      tab: 'access',
      access: [
        { tone: 'ok', peer: 'work-pc', ip: '100.72.14.8', event: 'sessionAccepted', detail: 'viewOnly', time: '10:00' },
        { tone: 'vio', peer: 'this-pc', ip: '', event: 'cleared', detail: '', time: '09:50' },
        { tone: 'ok', peer: 'custom-pc', ip: '', sub: 'Custom human text', time: '09:40' },
      ],
    },
  });
  const subs = host.querySelectorAll('.sr-row-sub').map(n => n.textContent);
  assert.deepEqual(subs, [
    'Remote session accepted · View only',
    'Security log cleared',
    'Custom human text',
  ]);
  ctrl.destroy();
});

/* The host gives this answer also while another PC only signs in or waits for approval. */
test('a busy PC is not said to be in use', () => {
  const { i18n } = loadI18n();
  const texts = [
    '상대 PC에 다른 연결이 있거나 확인 중입니다 · 잠시 후 다시 시도하세요',
    'Another connection to the other PC is active or being checked · Try again in a moment',
    '对方电脑已有其他连接，或正在验证其他连接 · 请稍后重试',
    '相手の PC に別の接続があるか、確認中です · しばらくしてからもう一度お試しください',
  ];
  for (const [i, lang] of ['ko', 'en', 'zh', 'ja'].entries()) {
    i18n.setPref(lang);
    assert.equal(i18n.err('Host already connected'), texts[i]);
    // It ends a reconnect with this text, which is true for each reason to refuse.
    assert.equal(i18n.err('[td:reconnect.declined] x'), i18n.t('상대 PC에서 연결을 거부했습니다'));
  }
  assert.deepEqual(Array.from(i18n.missing), []);
});

/* Without its own text a code falls back to a general one, which can say the opposite of what happened. */
test('every error code of the backend has a text in all four languages', () => {
  const rust = [];
  const collect = (dir) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const file = path.join(dir, entry.name);
      if (entry.isDirectory()) { if (entry.name !== 'target') collect(file); }
      else if (entry.name.endsWith('.rs')) rust.push(fs.readFileSync(file, 'utf8'));
    }
  };
  collect(path.join(ROOT, 'src-tauri', 'src'));
  collect(path.join(ROOT, 'crates'));
  const source = rust.join('\n');
  const found = (pattern, text = source) => new Set(Array.from(text.matchAll(pattern), (m) => m[1]));
  const codes = found(/\[td:([\w.-]+)\]/g);
  // Codes that are put together: what can be inserted stands in the function that does it.
  assert.deepEqual([...found(/\[td:([^\]\s"]*\{[^\]\s"]*)\]/g)].sort(), ['vdd.{code}', '{code}', '{family}.secureDesktop', '{family}.viewOnly'], 'a new code that is put together: add what it can be');
  const vdd = found(/^ +"(\w+)" => "/gm, /fn vdd_error\([\s\S]*?\n\}/.exec(source)[0]);
  assert.ok(codes.size > 80 && vdd.size > 5, codes.size + ' ' + vdd.size);
  for (const code of vdd) codes.add('vdd.' + code);
  // The viewer has its own texts for these (shieldErr), because they depend on what was asked for.
  const own = /^(?:display|curtain)\.(?:secureDesktop|viewOnly)$|^privacy\.paused$/;
  const { i18n } = loadI18n();
  assert.deepEqual([...codes].filter((code) => !own.test(code) && !i18n.CODES[code]).sort(), []);
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    i18n.setPref(lang);
    for (const code of codes) if (i18n.CODES[code]) i18n.err('[td:' + code + '] x');
  }
  assert.deepEqual(Array.from(i18n.missing), []);
});

test('backend error codes added after v1.3 show their own text in all four languages', () => {
  const { i18n } = loadI18n();
  const texts = {
    'preferences.outOfStep': [
      '설정을 저장하지 못했습니다 · Windows 서비스에는 새 값이 남아 있을 수 있으니 표시된 값을 확인하고 원하는 값으로 다시 바꾸세요',
      'Settings were not saved · The Windows service may use the new value, so check the value shown and set the one you want again',
      '设置未保存 · Windows 服务可能正在使用新值，请查看显示的值，并重新设为所需的值',
      '設定を保存できませんでした · Windows サービスに新しい値が残っている可能性があるため、表示された値を確認し、希望の値に設定し直してください',
    ],
    'host.disabled': [
      '상대 PC에서 원격 허용이 꺼져 있습니다 · 상대 PC에서 켠 뒤 다시 연결하세요',
      'Remote access is off on the other PC · Turn it on there, then connect again',
      '对方电脑已关闭远程允许 · 请在对方电脑上开启后重新连接',
      '相手の PC でリモート許可がオフになっています · 相手の PC でオンにしてから接続し直してください',
    ],
    'desktop.captureUnavailable': [
      '상대 PC의 화면을 가져올 수 없습니다 · 상대 PC의 모니터와 그래픽 드라이버를 확인한 뒤 다시 연결하세요',
      'The screen of the other PC can’t be captured · Check its monitor and graphics driver, then connect again',
      '无法获取对方电脑的屏幕 · 请检查其显示器和显卡驱动程序后重新连接',
      '相手の PC の画面を取得できません · モニターとグラフィックドライバーを確認してから接続し直してください',
    ],
    'auth.noModes': [
      '상대 PC에 사용할 수 있는 인증 방식이 없습니다 · 상대 PC의 설정 › 원격 수신 보안을 확인하세요',
      'The other PC has no sign-in method available · Check Settings › Host security on that PC',
      '对方电脑没有可用的验证方式 · 请检查对方电脑的设置 › 远程接收安全',
      '相手の PC に使用できる認証方式がありません · 相手の PC の設定 › 受信セキュリティを確認してください',
    ],
    'auth.dataUnavailable': [
      '상대 PC가 저장된 인증 정보를 읽지 못했습니다 · 잠시 후 다시 시도하고, 계속되면 상대 PC에서 PIN이나 OTP를 다시 설정하세요',
      'The other PC couldn’t read its saved sign-in data · Try again in a moment. If it keeps happening, set the PIN or OTP again on that PC',
      '对方电脑无法读取已保存的验证信息 · 请稍后重试，如仍出现请在对方电脑上重新设置 PIN 或 OTP',
      '相手の PC が保存された認証情報を読み取れませんでした · しばらくしてからもう一度お試しください。続く場合は相手の PC で PIN または OTP を設定し直してください',
    ],
    'actions.fileFailed': [
      '설정 파일을 읽거나 쓸 수 없습니다 · 다른 프로그램이 사용 중이거나 권한이 없을 수 있습니다. 잠시 후 다시 시도하세요',
      'The settings file can’t be read or written · Another program may be using it, or you may not have permission. Try again in a moment',
      '无法读取或写入设置文件 · 可能有其他程序正在使用，或者您没有权限。请稍后重试',
      '設定ファイルを読み書きできません · 別のプログラムが使用しているか、権限がない可能性があります。しばらくしてからもう一度お試しください',
    ],
    'actions.reservedKey': [
      '뷰어의 모니터 확대에서 사용하는 단축키입니다 · 다른 키를 고르세요',
      'The viewer uses this shortcut for monitor zoom · Choose another one',
      '此快捷键已用于查看器的显示器放大 · 请选择其他按键',
      'ビューアーのモニター拡大で使用するショートカットです · 別のキーを選んでください',
    ],
    'file.hostTooLarge': [
      '상대 PC의 파일이 너무 커서 받을 수 없습니다',
      'The file on the other PC is too large to transfer',
      '对方电脑上的文件过大，无法接收',
      '相手の PC のファイルが大きすぎるため受信できません',
    ],
    'file.hostInUse': [
      '상대 PC에서 다른 프로그램이 파일을 사용하고 있습니다 · 그 프로그램을 닫고 다시 시도하세요',
      'Another program on the other PC is using this file · Close it and try again',
      '对方电脑上的其他程序正在使用此文件 · 请关闭该程序后重试',
      '相手の PC で別のプログラムがファイルを使用しています · そのプログラムを閉じてからもう一度お試しください',
    ],
    'service.fileInUse': [
      '설정을 읽거나 저장하지 못했습니다 · TailnetDesk 파일이 사용 중입니다. 잠시 후 다시 시도하세요',
      'Couldn’t read or save settings · A TailnetDesk file is in use. Try again in a moment',
      '无法读取或保存设置 · TailnetDesk 文件正在使用中。请稍后重试',
      '設定を読み込みまたは保存できませんでした · TailnetDesk のファイルが使用中です。しばらくしてからもう一度お試しください',
    ],
    'file.hostNotLocal': [
      '상대 PC의 네트워크 폴더에 있는 파일은 받을 수 없습니다 · 그 PC의 드라이브로 복사한 뒤 다시 시도하세요',
      'Files in a network folder of the other PC can’t be transferred · Copy the file to a drive of that PC and try again',
      '无法接收对方电脑网络文件夹中的文件 · 请先复制到该电脑的本地驱动器后重试',
      '相手の PC のネットワークフォルダーにあるファイルは受信できません · その PC のドライブにコピーしてからもう一度お試しください',
    ],
    'file.hostOnlineOnly': [
      '클라우드에만 있는 파일입니다 · 상대 PC에서 파일을 내려받은 뒤 다시 시도하세요',
      'This file is only in the cloud · Download it on the other PC first, then try again',
      '此文件仅存于云端 · 请先在对方电脑上下载后重试',
      'クラウドにのみあるファイルです · 相手の PC でダウンロードしてからもう一度お試しください',
    ],
    'firewall.ownRuleChanged': [
      'TailnetDesk 방화벽 규칙이 바뀌었거나 꺼져 있습니다 · Windows 방화벽에서 이 규칙을 지운 뒤 다시 시도하세요',
      'The TailnetDesk firewall rule was changed or is off · Delete this rule in Windows Firewall, then try again',
      'TailnetDesk 防火墙规则已被更改或已关闭 · 请在 Windows 防火墙中删除此规则后重试',
      'TailnetDesk のファイアウォール規則が変更されているか、オフになっています · Windows ファイアウォールでこの規則を削除してからもう一度お試しください',
    ],
    'otc.limitOthers': [
      '다른 계정이 만든 1회용 접속 코드가 너무 많아 새로 만들 수 없습니다 · 그 코드가 만료되거나 취소된 뒤 다시 시도하세요',
      'Other accounts have too many active one-time codes · try again after they expire or are revoked',
      '其他账户的有效一次性代码过多 · 请在其过期或撤销后重试',
      'ほかのアカウントの有効なワンタイムコードが多すぎます · 期限切れまたは取り消し後に再試行してください',
    ],
    'settings.appliedUnread': [
      '설정 보호를 바꿨지만 바뀐 상태를 다시 읽지 못했습니다 · 잠시 후 새로고침하세요',
      'Settings protection was changed, but its status could not be read again · Refresh in a moment',
      '设置保护已更改，但无法重新读取状态 · 请稍后刷新',
      '設定保護は変更されましたが、状態を再取得できませんでした · しばらくしてから更新してください',
    ],
    'settings.failed': [
      '설정 보호를 바꾸지 못했습니다 · 잠시 후 다시 시도하세요',
      'Couldn’t change settings protection · Try again in a moment',
      '无法更改设置保护 · 请稍后重试',
      '設定保護を変更できませんでした · しばらくしてからもう一度お試しください',
    ],
    'settings.timeout': [
      '설정 보호 변경이 제시간에 끝나지 않았습니다 · 현재 상태를 확인하세요',
      'Changing settings protection took too long · Check the current status',
      '更改设置保护超时 · 请检查当前状态',
      '設定保護の変更が時間内に終わりませんでした · 現在の状態を確認してください',
    ],
    'vdd.paused': [
      '상대가 화면 공유를 일시 중지해 결과를 확인하지 못했습니다 · 공유가 다시 시작되면 모니터 목록을 확인하세요',
      'Sharing was paused, so the result could not be confirmed · Check the monitor list when sharing resumes',
      '对方暂停了屏幕共享，无法确认结果 · 共享恢复后请检查显示器列表',
      '相手が画面共有を一時停止したため、結果を確認できませんでした · 共有が再開されたらモニター一覧を確認してください',
    ],
    'autostart.failed': [
      'Windows 자동 실행 설정을 바꾸지 못했습니다',
      'Couldn’t change the Windows startup setting',
      '无法更改 Windows 开机启动设置',
      'Windows の自動起動設定を変更できませんでした',
    ],
    'diag.exportStale': [
      '미리보기가 오래되어 저장하지 못했습니다 · 진단 요약을 다시 연 뒤 저장하세요',
      'This preview is out of date, so it was not saved · Open the diagnostics summary again, then save it',
      '预览已过期，未能保存 · 请重新打开诊断摘要后再保存',
      'プレビューが古いため保存できませんでした · 診断の概要を開き直してから保存してください',
    ],
    'firewall.unknown': [
      '방화벽 규칙이 바뀌었는지 확인하지 못했습니다 · 잠시 후 상태를 다시 확인하세요',
      'Couldn’t check whether the firewall rule changed · Check its status again in a moment',
      '无法确认防火墙规则是否已更改 · 请稍后再次检查状态',
      'ファイアウォール規則が変更されたか確認できませんでした · しばらくしてから状態をもう一度確認してください',
    ],
    'peer.viewOnlyKept': [
      '다른 Tailscale 네트워크에서 만든 제한이라 해제하지 못했습니다 · 그 네트워크에 연결한 뒤 다시 해제하세요',
      'This limit was set in another Tailscale network, so it was not lifted · Connect to that network and try again',
      '此限制是在另一个 Tailscale 网络中设置的，未能解除 · 请连接到该网络后重试',
      'この制限は別の Tailscale ネットワークで設定されたため、解除できませんでした · そのネットワークに接続してからもう一度お試しください',
    ],
    'vdd.installUnverified': [
      '설치 프로그램은 끝났지만 가상 모니터 드라이버를 확인하지 못했습니다 · 잠시 후 상태를 새로고침하고, 계속 보이지 않으면 다시 설치하세요',
      'The installer finished, but the virtual display driver could not be confirmed · Refresh the status in a moment, and install it again if it is still missing',
      '安装程序已完成，但无法确认虚拟显示器驱动程序 · 请稍后刷新状态，如仍未显示请重新安装',
      'インストーラーは完了しましたが、仮想モニタードライバーを確認できませんでした · しばらくしてから状態を更新し、表示されない場合は再インストールしてください',
    ],
  };
  for (const [code, expected] of Object.entries(texts)) {
    ['ko', 'en', 'zh', 'ja'].forEach((lang, i) => {
      i18n.setPref(lang);
      assert.equal(i18n.err(`[td:${code}] raw english detail`), expected[i], `${code} in ${lang}`);
    });
  }
  assert.deepEqual(Array.from(i18n.missing), []);
});

/* ---------- 9. [P1 CWE-200/CWE-532] 1회용 접속 코드 토스트 평문 유출 차단 · 모달 1회 표시 · 닫기 시 소거 ---------- */
test('OTC issue modal displays real backend code once in modal, wipes on close, and never leaks plaintext code to toasts', async () => {
  const OTC_PATTERN = /\b[23456789A-HJ-NP-Z]{4}-[23456789A-HJ-NP-Z]{4}\b/;

  // 1) 정적 가드: settings.js의 어떤 TD.toast 호출도 issued.code를 포함하지 않음
  const settingsSrc = fs.readFileSync(path.join(ROOT, 'ui', 'scripts', 'settings.js'), 'utf8');
  for (const m of settingsSrc.matchAll(/TD\.toast\s*\(([^;\n]+)\)/g)) {
    assert.equal(/\bissued\b\s*\??\.\s*code\b/.test(m[1]), false, 'TD.toast must never include issued.code: ' + m[0]);
  }

  // 2) 모달 라이프사이클: 마스킹 -> 백엔드 발급 코드 모달 내부 1회 표시 + 클립보드 복사 -> 재복사 토스트 무유출 -> 닫기 즉시 소거
  const copied = [];
  const toasts = [];
  const prevToast = global.window.TD.toast;
  global.window.TD.toast = (msg, tone) => { toasts.push({ msg: String(msg), tone }); };

  const prevIpc = global.window.TD.ipc;
  global.window.TD.ipc = { ...prevIpc, async copyText(str) { copied.push(String(str)); } };

  try {
    let receivedPayload = null;
    const backendCode = 'Q4W8-7Z2N';
    const dlg = AUTH.openOtcIssueDialog({
      onIssue: async (payload) => {
        receivedPayload = payload;
        global.window.TD.toast('1회용 접속 코드를 복사하고 발급했습니다', 'ok');
        return { code: backendCode, summary: { id: 'otc-99', prefix: 'Q4W8', viewOnly: payload.viewOnly } };
      },
    });

    const valEl = dlg.el.querySelector('.auth-big-val');
    const primaryBtn = dlg.el.querySelector('.btn.primary');
    const secondaryBtn = dlg.el.querySelector('.btn.ghost');

    // 발급 전: 임의 프리뷰 코드 없음
    assert.equal(valEl.textContent, '••••-••••');
    assert.equal(OTC_PATTERN.test(dlg.el.textContent), false, 'modal must not show random client code before backend issue');

    // 6개 조합 전환 시 메타 단일 줄 유지
    for (const ttl of ['30m', '2h', '24h']) {
      for (const perm of ['control', 'viewOnly']) {
        dlg.el.querySelector(`button[data-ttl="${ttl}"]`).click();
        dlg.el.querySelector(`button[data-perm="${perm}"]`).click();
        assert.equal(/[\r\n]/.test(dlg.el.querySelector('.auth-big-meta').textContent), false);
      }
    }

    // 발급 클릭 -> 모달 유지 + 백엔드 실제 코드 1회 표시 + 클립보드 복사 + 옵션 잠금
    primaryBtn.click();
    await new Promise((r) => setImmediate(r));
    assert.equal('code' in receivedPayload, false, 'client must not fabricate OTC code in onIssue payload');
    assert.equal(receivedPayload.ttlSeconds, 86400);
    assert.equal(receivedPayload.viewOnly, true);
    assert.equal(dlg.back.isConnected, true, 'modal must stay open after backend issue so user can inspect code once');
    assert.equal(valEl.textContent, backendCode);
    assert.equal(valEl.dataset.state, 'issued');
    assert.deepEqual(copied, [backendCode]);
    assert.equal(dlg.el.querySelector('button[data-ttl="30m"]').disabled, true);
    assert.equal(dlg.el.querySelector('button[data-perm="control"]').disabled, true);
    assert.equal(secondaryBtn.dataset.action, 'otc-copy');
    assert.equal(primaryBtn.dataset.action, 'otc-done');

    // 모달 내부 코드 복사 버튼 클릭 -> 클립보드 재복사, 토스트에는 평문 코드 절대 미노출
    secondaryBtn.click();
    await new Promise((r) => setImmediate(r));
    assert.deepEqual(copied, [backendCode, backendCode]);
    assert.ok(toasts.length >= 2);
    for (const entry of toasts) {
      assert.equal(entry.msg.includes(backendCode), false, 'toast must never contain issued OTC code: ' + entry.msg);
      assert.equal(OTC_PATTERN.test(entry.msg), false, 'toast must never match XXXX-XXXX OTC format: ' + entry.msg);
    }

    // 닫기 클릭 -> 모달 제거 및 DOM 텍스트 즉시 소거
    primaryBtn.click();
    assert.equal(dlg.back.isConnected, false, 'modal must close when clicking done');
    assert.equal(valEl.textContent, '', 'code DOM text must be wiped immediately on close');

    // 3) 발급 요청 중 모달을 먼저 닫으면 응답이 돌아와도 DOM에 코드를 기록하지 않음
    let resolveInFlight;
    const raceDlg = AUTH.openOtcIssueDialog({
      onIssue: () => new Promise((resolve) => { resolveInFlight = resolve; }),
    });
    const raceValEl = raceDlg.el.querySelector('.auth-big-val');
    raceDlg.el.querySelector('.btn.primary').click();
    raceDlg.close('cancel');
    resolveInFlight({ code: 'R9P3-6K2V' });
    await new Promise((r) => setImmediate(r));
    assert.equal(raceValEl.textContent, '', 'closed modal must never populate code after late resolve');
  } finally {
    global.window.TD.toast = prevToast;
    global.window.TD.ipc = prevIpc;
  }
});

test('securityRecords block confirm re-checks live session state before blocking a late-connected peer', () => {
  const host = global.document.createElement('div');
  global.document.body.replaceChildren(host);
  let liveNow = false;
  const blockedCalls = [];
  const ctrl = SR.renderPanel({
    container: host,
    state: {
      tab: 'alerts',
      alerts: [{ id: 1, tsUnix: 1700000100, peerId: 'peer-live', peer: 'LATE-PC', ip: '100.72.14.9', event: 'authFailed', count: 2 }],
    },
    actions: {
      isPeerActive: (pid) => liveNow && pid === 'peer-live',
      onToggleBlock: (entry, next) => { blockedCalls.push([entry.peerId, next]); },
    },
  });

  // 1) 확인창을 열었을 때는 비활성 -> 경고 없음
  host.querySelector('.sr-blk-btn').click();
  const confirmDlg = global.document.body.querySelector('.sr-confirm');
  assert.ok(confirmDlg, 'block confirmation dialog opens');
  assert.equal(confirmDlg.querySelector('.sr-confirm-warn'), null);

  // 2) 확인창이 열린 사이 해당 PC가 연결됨 -> 첫 [차단] 클릭은 즉시 실행하지 않고 경고를 먼저 노출
  liveNow = true;
  confirmDlg.querySelector('.sr-confirm-ok').click();
  assert.equal(blockedCalls.length, 0, 'must not silently disconnect without showing active-session warning');
  assert.ok(confirmDlg.querySelector('.sr-confirm-warn'), 'active-session disconnect warning must appear');

  // 3) 경고를 확인한 뒤 두 번째 클릭에서 차단 실행
  confirmDlg.querySelector('.sr-confirm-ok').click();
  assert.deepEqual(blockedCalls, [['peer-live', true]]);
  ctrl.destroy();
});
