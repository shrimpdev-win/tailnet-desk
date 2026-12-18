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
const viewport = { width: 480, height: 336 };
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
  if (root.style.zoom !== (scale === 1 ? '' : String(scale))) issues.push('unexpected zoom ' + root.style.zoom);
  if (root.scrollWidth > innerWidth || root.scrollHeight > innerHeight) issues.push('viewport overflow');
  for (const [selector,top,height] of [['body',0,336],['header',0,76],['main',76,176],['footer',252,84]]) {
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
  const browser = await chromium.launch({
    ...(process.env.CHROME_PATH ? { executablePath: process.env.CHROME_PATH } : { channel: 'chrome' }),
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
    const physical = { width: 720, height: 504 };
    for (const scale of [1,1.5]) for (const colorScheme of ['light','dark']) {
      await page.setViewportSize(scale === 1 ? viewport : physical);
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
          assert.equal(await page.isVisible('#primary'), !percent && !['license','reboot','launchError'].includes(stage));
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
        await audit('choices','ready');
        if (output && scale === 1 && lang === 'ko')
          await page.screenshot({ path: output + '/wizard-480-' + colorScheme + '.png' });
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
        for (const stage of ['done','reboot','launchError','failed','integrity','extract','missing','startError']) {
          const success = ['done','reboot'].includes(stage);
          const installed = success || stage === 'launchError';
          await update(stage, installed ? 0 : 1603);
          await audit(stage, success ? 'done' : 'error');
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
    for (const [size,scale] of [[viewport,1],[physical,1.5],[viewport,1]]) {
      await page.setViewportSize(size);
      await page.waitForFunction(s => (Number(document.documentElement.style.zoom) || 1) === s, scale);
      assert.deepEqual(await page.evaluate(geometry,scale), []);
      assert.ok(await page.isChecked('#shortcut'));
    }
    assert.equal(count, 224);
    assert.deepEqual(issues, []);
    console.log(count + ' states (2 sizes x 2 themes x 4 languages x 14 stages), 0 issues');
  } finally {
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });
