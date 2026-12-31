// Run at the workspace root. IPC is recorded locally and never invokes the installer.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
function playwright() {
  if (process.env.PLAYWRIGHT_CORE) return require(process.env.PLAYWRIGHT_CORE);
  for (const pkg of ['playwright-core', 'playwright']) {
    try { return require(pkg); } catch (e) { if (e.code !== 'MODULE_NOT_FOUND') throw e; }
  }
  const cache = path.join(process.env.LOCALAPPDATA || '', 'npm-cache', '_npx');
  if (fs.existsSync(cache)) for (const dir of fs.readdirSync(cache)) {
    const pkg = path.join(cache, dir, 'node_modules', 'playwright-core');
    if (fs.existsSync(pkg)) return require(path.resolve(pkg));
  }
  throw Error('Set PLAYWRIGHT_CORE to the installed playwright-core directory');
}

const { chromium } = playwright();
const viewport = { width: 480, height: 424 };
const version = require('../../../package.json').version;
const directory = 'C:\\Program Files\\TailnetDesk';
const asset = ext => fs.readFileSync('crates/installer/src/wizard.' + ext, 'utf8');
const html = asset('html')
  .replace('__CSS__', () => asset('css'))
  .replace('__JS__', () => asset('js'))
  .replace('__LANG__', '"ko"')
  .replace('__VERSION__', JSON.stringify(version))
  .replace('__PATH__', JSON.stringify(directory));
const output = process.env.TND_SKIP_SHOTS ? null : 'output/v063';
if (output) fs.mkdirSync(output, { recursive: true });

function geometry(scale) {
  const issues = [];
  const rect = selector => document.querySelector(selector).getBoundingClientRect();
  const root = document.documentElement;
  const near = (a,b) => Math.abs(a-b) <= 1;
  if (scale === 1 ? root.style.zoom : Math.abs(root.style.zoom - scale) > .003) issues.push('unexpected zoom ' + root.style.zoom);
  if (root.scrollWidth > innerWidth || root.scrollHeight > innerHeight) issues.push('viewport overflow');
  for (const [selector,top,height] of [['body',0,424],['header',0,76],['main',76,264],['footer',340,84]]) {
    const r = rect(selector);
    if (!near(r.x,0) || !near(r.width,innerWidth) || !near(r.top,top*scale) || !near(r.height,height*scale))
      issues.push([selector,'incorrect DPI layout',r.toJSON()]);
  }
  if (!near(rect('footer').bottom,innerHeight)) issues.push('blank area below footer');
  if (!near(rect('#logo').width,42*scale) || !near(rect('#logo').height,42*scale)) issues.push('logo scale');
  for (const el of document.querySelectorAll('body *:not(svg,svg *,script)')) {
    if (el.closest('[hidden]')) continue;
    const r = el.getBoundingClientRect();
    if (!r.width || !r.height || r.left < 0 || r.top < 0 || r.right > innerWidth || r.bottom > innerHeight)
      issues.push([el.id || el.tagName,'out of bounds',r.toJSON()]);
    if (el.clientWidth && (el.scrollWidth > el.clientWidth + 1 || el.scrollHeight > el.clientHeight + 1))
      issues.push([el.id || el.tagName,'clipped',el.scrollWidth,el.scrollHeight,el.clientWidth,el.clientHeight]);
    if (el.matches('.caption,#subtitle,code') && r.height > parseFloat(getComputedStyle(el).lineHeight)*scale + 1)
      issues.push([el.id || el.tagName,'wrapped']);
  }
  const controls = [...document.querySelectorAll('button,label,.brand,.path')].filter(el => !el.closest('[hidden]'));
  controls.forEach((el,i) => {
    const a = el.getBoundingClientRect();
    for (const other of controls.slice(i+1)) {
      const b = other.getBoundingClientRect();
      if (a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom)
        issues.push(['overlap',el.id || el.className,other.id || other.className]);
    }
  });
  return issues;
}

(async () => {
  // The headless shell, not the installed Chrome: see tests/browser-support.cjs.
  const browser = await chromium.launch({
    executablePath: process.env.CHROME_PATH || undefined,
    headless: true, ignoreDefaultArgs: ['--hide-scrollbars']
  });
  const issues = [];
  let count = 0;
  try {
    const page = await browser.newPage({ viewport, reducedMotion: 'reduce' });
    page.setDefaultTimeout(5000);
    page.on('pageerror', e => issues.push(String(e)));
    page.on('console', e => { if (e.type() === 'error') issues.push(e.text()); });
    await page.route('**/*', route => {
      issues.push('unexpected request: ' + route.request().url());
      return route.abort();
    });
    const calls = () => page.evaluate(() => window.calls);
    const update = (stage, code = 0) => page.evaluate(([s,c]) => window.setupUpdate(s,c), [stage,code]);
    const at = scale => ({ width: Math.round(viewport.width * scale), height: Math.round(viewport.height * scale) });
    // A screen 768 px high at 200 % leaves 336 px above the taskbar: everything stays visible and can be clicked, only smaller.
    const low = 336 / 424;
    const physical = at(1.5);
    for (const scale of [1,1.5,2,low]) for (const colorScheme of ['light','dark']) {
      await page.setViewportSize(at(scale));
      await page.emulateMedia({ colorScheme, reducedMotion: 'reduce' });
      for (const lang of ['ko','en','ja','zh']) {
        await page.goto('about:blank');
        await page.evaluate(() => {
          window.calls = [];
          window.ipc = { postMessage: v => window.calls.push(JSON.parse(v)) };
        });
        await page.setContent(html);
        const checkLayout = async name => {
          const problems = await page.evaluate(geometry, scale);
          if (problems.length) issues.push([scale, colorScheme, lang, name, problems]);
        };
        const audit = async (stage, mood, percent = 0) => {
          await checkLayout(stage);
          count++;
          const choosing = ['choices','cancelled'].includes(stage);
          assert.equal(await page.getAttribute('body','data-mood'), mood);
          assert.equal(await page.isVisible('#choices'), choosing);
          assert.equal(await page.isVisible('#license'), stage === 'license');
          assert.equal(await page.isVisible('#status'), !choosing && stage !== 'license');
          assert.equal(await page.isVisible('#primary'), !percent && !['license','launchError','newerInstalled'].includes(stage));
          assert.equal(await page.isVisible('#done-badge'), stage === 'done');
          assert.equal(await page.isDisabled('#dismiss'), !!percent);
          assert.equal(await page.isVisible('#track'), !!percent);
          if (percent) {
            assert.equal(await page.getAttribute('#track','aria-valuenow'), String(percent));
            assert.equal(await page.locator('#fill').evaluate(el => el.style.width), percent + '%');
          }
          if (!choosing && stage !== 'license') assert.ok(await page.textContent('#headline'));
        };

        assert.equal(await page.textContent('#primary'), '설치');
        assert.equal(await page.textContent('#ver-chip'), 'v' + version);
        assert.equal(await page.textContent('#directory'), directory);
        assert.equal(await page.evaluate(() => getComputedStyle(document.documentElement).backgroundColor),
          colorScheme === 'light' ? 'rgb(247, 248, 250)' : 'rgb(20, 22, 26)');
        // Same monochrome ink as the app's .btn.primary, so setup and app read as one product.
        assert.equal(await page.evaluate(() => getComputedStyle(document.querySelector('#primary')).backgroundColor),
          colorScheme === 'light' ? 'rgb(17, 24, 39)' : 'rgb(245, 245, 247)');
        await page.click('#languages [lang="' + lang + '"]');
        assert.equal(await page.getAttribute('html','lang'), lang === 'zh' ? 'zh-CN' : lang);
        assert.equal(await page.getAttribute('#languages [aria-pressed=true]', 'lang'), lang);
        assert.equal(await page.isChecked('#consent'), false);
        assert.equal(await page.isChecked('#shortcut'), false);
        assert.equal(await page.isChecked('#autoLaunch'), true);
        // The same consent as on the page of the plain installer: it is for the whole PC.
        const [file, everyService] = {
          ko: ['Korean', '이 PC의 모든 Windows 서비스'], en: ['English', 'all services on this PC'],
          zh: ['SimpChinese', '此电脑上的所有服务'], ja: ['Japanese', 'この PC のすべてのサービス'] }[lang];
        const nsis = fs.readFileSync(`src-tauri/nsis/${file}.nsh`, 'utf8');
        const text = key => new RegExp(`^LangString ${key} \\S+ "(.*)"`, 'm').exec(nsis)[1];
        assert.equal(await page.textContent('[data-t=consent]'), text('tndConsentCheck'));
        assert.ok(text('tndConsentInfo').toLowerCase().includes(everyService.toLowerCase()));
        assert.ok(await page.isVisible('#permission'));
        assert.ok((await page.textContent('#permission')).includes(everyService));
        // It holds whatever is chosen, so it stands on the page itself and not at one of the switches. It names what it does
        // not depend on: the switch above it is another one. A screen reader reads it with the switch that it names.
        const uac = { ko: 'Ctrl+Alt+Delete 허용 여부와 관계없이 기본으로 꺼져', en: 'off by default, whether or not you allow Ctrl+Alt+Delete', zh: '无论是否允许 Ctrl+Alt+Delete，对 UAC 提示的远程控制都默认关闭', ja: 'Ctrl+Alt+Delete の許可に関係なく既定でオフ' }[lang];
        assert.ok(await page.isVisible('#uac'));
        assert.ok((await page.innerText('#uac')).includes(uac), lang);
        assert.equal(await page.locator('label #uac').count(), 0);
        assert.deepEqual(await page.locator('[aria-describedby~=uac]').evaluateAll(list => list.map(el => [el.id, el.getAttribute('aria-describedby')])), [['consent', 'permission uac']]);
        await audit('choices','ready');
        if (output) await page.screenshot({ path: output + '/wizard-' + [lang, colorScheme, Math.round(scale * 100)].join('-') + '.png' });
        await page.hover('#req-chip');
        assert.ok(await page.isVisible('#guide'));
        await page.mouse.move(0,0);
        assert.ok(await page.isHidden('#guide'));
        await page.click('#req-chip');
        assert.ok(await page.isVisible('#guide'));
        await checkLayout('guide');
        await page.keyboard.press('Escape');
        assert.ok(await page.isHidden('#guide'));
        await page.hover('#fixed');
        assert.ok(await page.getAttribute('#fixed','title'));
        assert.equal(await page.locator('#explanation,.hero-stage').count(), 0);
        assert.deepEqual(await calls(), []);

        // Exercise all four combinations, including keyboard and full-card clicks.
        if (lang === 'en' || lang === 'ja') {
          await page.focus('#consent');
          await page.keyboard.press('Space');
        }
        if (lang === 'en' || lang === 'zh') await page.click('label:has(#shortcut) .caption');
        const install = {action: 'install', optIn: ['en','ja'].includes(lang), desktopShortcut: ['en','zh'].includes(lang)};
        await page.click('#licenseLink');
        await audit('license','ready');
        await page.click('#back');
        await page.click('#primary');
        await audit('verify','busy',20);
        await page.keyboard.press('Escape');
        assert.deepEqual(await calls(), [install]);
        await update('cancelled',1223);
        await audit('cancelled','ready');
        assert.equal(await page.isChecked('#consent'), install.optIn);
        assert.equal(await page.isChecked('#shortcut'), install.desktopShortcut);
        await page.click('#primary');
        assert.deepEqual(await calls(), [install,install]);
        await update('installing');
        await audit('installing','busy',58);
        await update('service');
        await audit('service','busy',88);
        await update('msiInstalled',1638);
        await audit('msiInstalled','error');
        assert.equal(await page.textContent('#detail'), text('tndMsiManual') + ' (1638)');
        assert.deepEqual(await calls(), [install,install]);
        for (const stage of ['done','reboot','launchError','newerInstalled','failed','integrity','extract','missing','startError']) {
          const mood = { done: 'done', reboot: 'warn' }[stage] || 'error';
          const installed = mood !== 'error' || stage === 'launchError';
          await update(stage, installed ? 0 : 1603);
          await audit(stage, mood);
          if (!installed) assert.match(await page.textContent('#detail'), /1603/);
        }
        await page.click('#primary');
        assert.deepEqual(await calls(), [install,install,install]);
        await update('done');
        await page.click('#primary');
        await page.click('#close');
        await page.click('header', { position: { x: 290, y: 16 } });
        await page.click('#logo');
        await page.click('#dismiss');
        assert.deepEqual(await calls(), [install,install,install,{action:'launch'},{action:'close'},
          {action:'drag'},{action:'drag'},{action:'close'}]);
      }
    }
    // Change monitors without reloading or losing selections.
    await update('cancelled');
    for (const [size,scale] of [[viewport,1],[physical,1.5],[at(low),low],[viewport,1]]) {
      await page.setViewportSize(size);
      await page.waitForFunction(s => Math.abs((Number(document.documentElement.style.zoom) || 1) - s) < .003, scale);
      assert.deepEqual(await page.evaluate(geometry,scale), []);
      assert.ok(await page.isChecked('#shortcut'));
    }
    // Auto-launch behavior: default ON triggers launch on done, never on reboot, and stays manual when OFF.
    await page.setViewportSize(viewport);
    await page.goto('about:blank');
    await page.evaluate(() => {
      window.calls = [];
      window.ipc = { postMessage: v => window.calls.push(JSON.parse(v)) };
    });
    await page.setContent(html);
    assert.equal(await page.isChecked('#autoLaunch'), true);
    await update('done');
    assert.equal(await page.isVisible('#done-badge'), true);
    await page.waitForFunction(() => window.calls.some(c => c.action === 'launch'), null, { timeout: 2000 });
    assert.deepEqual(await calls(), [{ action: 'launch' }]);
    assert.equal(await page.isDisabled('#primary'), true);
    await page.evaluate(() => document.getElementById('primary').click());
    assert.deepEqual(await calls(), [{ action: 'launch' }]);
    await update('launchError');
    assert.equal(await page.getAttribute('body', 'data-mood'), 'error');
    assert.equal(await page.isVisible('#done-badge'), false);
    assert.equal(await page.isVisible('#primary'), false);
    assert.equal(await page.isVisible('#close'), true);

    // Reboot must NOT auto-launch even when autoLaunch is ON, and must hide done-badge.
    await page.evaluate(() => { window.calls = []; });
    await update('reboot');
    assert.equal(await page.isVisible('#done-badge'), false);
    await page.waitForTimeout(650);
    assert.deepEqual(await calls(), []);

    // Auto-launch OFF must NOT auto-launch on done and keeps Launch/Close buttons visible.
    await update('cancelled');
    assert.equal(await page.isDisabled('#primary'), false);
    assert.equal(await page.isVisible('#done-badge'), false);
    await page.click('label:has(#autoLaunch) .caption');
    assert.equal(await page.isChecked('#autoLaunch'), false);
    await page.evaluate(() => { window.calls = []; });
    await update('done');
    assert.equal(await page.isVisible('#done-badge'), true);
    await page.waitForTimeout(650);
    assert.deepEqual(await calls(), []);
    assert.equal(await page.isVisible('#primary'), true);
    assert.equal(await page.isDisabled('#primary'), false);
    assert.equal(await page.isVisible('#close'), true);
    await page.click('#primary');
    assert.equal(await page.isDisabled('#primary'), true);
    assert.deepEqual(await calls(), [{ action: 'launch' }]);

    assert.deepEqual(issues, []);
    console.log(count + ' layout checks across sizes, themes and languages + autoLaunch checks, 0 issues');
  } finally {
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });
