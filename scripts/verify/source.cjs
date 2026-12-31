'use strict';

const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const crypto = require('node:crypto');
const { execFileSync } = require('node:child_process');

const root = path.resolve(__dirname, '../..');
const state = path.join(root, 'output', 'verify');
const digest = value => crypto.hash('sha256', JSON.stringify(value));

function output(command, args, cwd = root) {
  return execFileSync(command, args, { cwd, encoding: 'utf8', windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] }).trimEnd();
}

function names(args, cwd) {
  return output('git', args, cwd).split('\0').filter(Boolean);
}

function changed(base = 'HEAD', cwd = root) {
  // --no-renames deliberately keeps both sides. Resolve once so options supplied
  // as a base cannot turn this into a different git operation.
  const commit = output('git', ['rev-parse', '--verify', '--end-of-options', `${base}^{commit}`], cwd);
  return [...new Set([...names(['diff', '--no-renames', '--name-only', '-z', commit, '--'], cwd),
    ...names(['ls-files', '-o', '--exclude-standard', '-z'], cwd)])];
}

function fileHash(file) {
  const info = fs.lstatSync(file);
  if (!info.isFile()) throw new Error('Expected an ordinary file');
  if (info.size <= 1024 * 1024) return crypto.hash('sha256', fs.readFileSync(file));
  const fd = fs.openSync(file, 'r');
  try {
    const hash = crypto.createHash('sha256');
    const buffer = Buffer.allocUnsafe(1024 * 1024);
    for (let size; (size = fs.readSync(fd, buffer)) > 0;) hash.update(buffer.subarray(0, size));
    return hash.digest('hex');
  } finally {
    fs.closeSync(fd);
  }
}

function snapshot(cwd = root) {
  const files = names(['ls-files', '-z', '--cached', '--others', '--exclude-standard'], cwd);
  const tree = crypto.createHash('sha256');
  const input = crypto.createHash('sha256');
  for (const file of files.sort()) {
    const absolute = path.join(cwd, file);
    let hash;
    try { hash = fileHash(absolute); } catch (e) {
      if (e.code === 'ENOENT') continue; // tracked but deleted locally
      throw e;
    }
    const entry = `${file}\0${hash}\0`;
    tree.update(entry);
    // The standalone Win32 input crate does not embed frontend assets. The
    // Tauri application does, so only the input library gets this exception.
    if (!file.startsWith('ui/')) input.update(entry);
  }
  return { revision: output('git', ['rev-parse', '--verify', 'HEAD'], cwd),
    tree: tree.digest('hex'), input: input.digest('hex') };
}

function platform(kind) {
  const build = [process.platform, process.arch, os.release(), os.version(), process.version];
  if (kind === 'rust') build.push(output('rustc', ['-vV']), output('cargo', ['-V']));
  if (kind === 'node') {
    // launch({headless:true}) uses the shell, not chromium.executablePath().
    const browser = process.env.CHROME_PATH ||
      require('playwright-core/lib/coreBundle').registry.registry.findExecutable('chromium-headless-shell').executablePath();
    build.push(require('playwright-core/package.json').version, fs.existsSync(browser) ? fileHash(browser) : null);
  }
  if (kind === 'hooks') build.push(output('powershell.exe', ['-NoProfile', '-Command', '$PSVersionTable.PSVersion.ToString()']));
  // Fingerprint only build inputs, never log the environment or tool paths.
  const env = Object.keys(process.env).sort().filter(k => /^(CARGO_(?:BUILD|PROFILE|TARGET)|RUST(?:FLAGS|C|UP_TOOLCHAIN)|NODE_OPTIONS|CHROME_PATH|PLAYWRIGHT_BROWSERS_PATH|CI$|LANG$|TZ$)/i.test(k));
  return digest([build, env.map(k => [k, process.env[k]])]);
}

function save(dir, id, value) {
  if (!/^[a-f0-9-]{32,64}$/.test(id)) throw new Error('Invalid receipt ID');
  fs.mkdirSync(dir, { recursive: true });
  const file = path.join(dir, id + '.json');
  const temp = file + '.' + crypto.randomUUID() + '.tmp';
  try {
    fs.writeFileSync(temp, JSON.stringify(value) + '\n', { flag: 'wx', mode: 0o600 });
    fs.linkSync(temp, file); // publish once: readers never see partial JSON
  } finally {
    fs.rmSync(temp, { force: true });
  }
}

function readJson(file) {
  return JSON.parse(fs.readFileSync(file, 'utf8').replace(/^\uFEFF/, ''));
}

module.exports = { root, state, digest, output, changed, snapshot, fileHash, platform, save, readJson };
