'use strict';

const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { test } = require('node:test');
const { changed, snapshot, save, readJson, fileHash } = require('../scripts/verify/source.cjs');
const { candidateFrom, targetVersion } = require('../scripts/verify/release.cjs');

function scratch(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'verify-source-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true, maxRetries: 3 }));
  return dir;
}

function repository(t) {
  const cwd = scratch(t);
  // Git hooks can export the caller's index and object store even across cwd changes.
  const original = process.env;
  const env = Object.fromEntries(Object.entries(original).filter(([key]) => !/^(GIT_|XDG_CONFIG_HOME$)/i.test(key)));
  process.env = {
    ...env, XDG_CONFIG_HOME: path.join(cwd, '.git', 'xdg'),
    GIT_CONFIG_NOSYSTEM: '1', GIT_CONFIG_GLOBAL: path.join(cwd, '.git', 'empty-config'),
    GIT_AUTHOR_NAME: 'Fixture', GIT_COMMITTER_NAME: 'Fixture',
    GIT_AUTHOR_EMAIL: 'fixture@example.invalid', GIT_COMMITTER_EMAIL: 'fixture@example.invalid',
  };
  t.after(() => { process.env = original; });

  function git(args, input = '') {
    return execFileSync('git', args, {
      cwd, input, encoding: 'utf8', windowsHide: true, stdio: 'pipe',
    }).trim();
  }
  git(['init', '--quiet', '--template=']);
  const blob = data => git(['hash-object', '-w', '--stdin'], data);
  const ignore = blob('ignored/\n');
  const content = blob('alpha\n');
  function tree(name) {
    return git(['mktree'], `100644 blob ${ignore}\t.gitignore\n100644 blob ${content}\t${name}\n`);
  }
  const initial = tree('old name.txt');
  const revision = git(['commit-tree', initial, '-m', 'Fixture']);
  git(['update-ref', 'HEAD', revision]);
  git(['read-tree', '-u', '-m', initial]);
  return { cwd, git, tree, initial, revision };
}

test('a build ticket cannot cross a missing commit, changed checkout or second seal', t => {
  const { cwd, git, initial, revision } = repository(t);
  const branch = git(['commit-tree', initial, '-p', revision, '-m', 'Required change']);
  const merge = git(['commit-tree', initial, '-p', revision, '-p', branch, '-m', 'Required merge']);
  git(['update-ref', 'HEAD', merge]);
  const dir = path.join(cwd, 'ignored');
  fs.mkdirSync(dir);
  // Keep the control plane and simulated package outputs outside the fixture's source scope.
  fs.mkdirSync(path.join(cwd, '.git/info'), { recursive: true });
  fs.writeFileSync(path.join(cwd, '.git/info/exclude'), '/scripts/\n/package.json\n/output/\n');
  const tools = path.join(cwd, 'scripts/verify');
  fs.cpSync(path.resolve(__dirname, '../scripts/verify'), tools, { recursive: true });
  fs.writeFileSync(path.join(cwd, 'package.json'), JSON.stringify({ version: '1.5.0' }));
  const scope = path.join(dir, 'scope.json');
  const artifacts = ['setup', 'app', 'service'].map(name => {
    const file = path.join(dir, name);
    fs.writeFileSync(file, 'fixture: ' + name);
    return file;
  });
  const action = (...args) => execFileSync(process.execPath, [path.join(tools, 'release.cjs'), ...args],
    { cwd, encoding: 'utf8', stdio: 'pipe', windowsHide: true }).trim();
  const criteria = { version: '1.5.0', required: [revision] };
  const writeScope = value => fs.writeFileSync(scope, JSON.stringify(value));
  for (const invalid of [{ required: [revision] }, { ...criteria, version: '1.4.3' },
    { ...criteria, required: ['f'.repeat(40)] }, { ...criteria, required: ['A'.repeat(40)] },
    { ...criteria, required: [revision.slice(0, 8)] }, { ...criteria, required: [] }]) {
    writeScope(invalid);
    assert.throws(() => action('begin', scope));
  }
  writeScope(criteria);
  const id = action('begin', scope);
  const [setup, app, service] = artifacts;
  const payload = artifacts.map(fileHash);
  const raw = path.join(dir, 'raw setup.exe');
  fs.writeFileSync(raw, 'compiled NSIS');
  const rawHash = fileHash(raw);
  const reserve = build => path.join(dir, `tailnet-desk.exe.${build}.sha256`);
  const stamp = build => action('stamp', build, reserve(build), raw, payload[1].toUpperCase(), payload[2].toUpperCase());
  const seal = (build, receipt = reserve(build), svc = service) =>
    action('seal', setup, payload[0], build, receipt, svc, fileHash(raw));
  assert.throws(() => stamp(id));
  fs.writeFileSync(reserve(id), '');
  assert.throws(() => seal(id));
  stamp(id);
  assert.throws(() => stamp(id));
  const unrelated = path.join(cwd, 'late change');
  fs.writeFileSync(unrelated, 'no');
  assert.throws(() => seal(id));
  fs.unlinkSync(unrelated);
  const second = action('begin', scope);
  // A stale receipt or a replacement at either packaging step invalidates the ticket.
  assert.throws(() => seal(second, reserve(id)));
  fs.writeFileSync(reserve(second), '');
  stamp(second);
  const duplicate = path.join(dir, 'duplicate.sha256');
  fs.writeFileSync(duplicate, fs.readFileSync(reserve(second), 'utf8').repeat(2));
  assert.throws(() => seal(second, duplicate));
  assert.throws(() => seal(second, reserve(second), app));
  assert.throws(() => action('seal', service, fileHash(service), second, reserve(second), service, rawHash));
  fs.writeFileSync(raw, 'different NSIS, same service');
  assert.throws(() => seal(second));
  fs.writeFileSync(raw, 'compiled NSIS');
  fs.writeFileSync(setup, 'swapped after verification');
  assert.throws(() => seal(second));
  fs.writeFileSync(setup, 'fixture: setup');
  fs.writeFileSync(app, 'restored after NSIS packaging');
  const manifest = seal(second);
  const result = candidateFrom(manifest);
  assert.equal(result.revision, merge);
  assert.equal(result.tree, snapshot(cwd).tree);
  assert.deepEqual([result.setupSha256, result.appSha256, result.serviceSha256], payload);
  assert.notEqual(result.appSha256, fileHash(app));
  assert.throws(() => seal(second));

  const { gate } = require(path.join(tools, 'release.cjs'));
  const check = file => gate(result, artifacts[0], null, file);
  assert.throws(() => check());
  assert.throws(() => check(manifest), /Invalid release scope/);
  const changedSource = () => check(scope).issues.includes('Candidate source changed');
  assert.equal(changedSource(), false);
  writeScope({ ...criteria, required: [merge, revision] });
  assert.equal(changedSource(), true, 'candidate omitted a required merge already present in HEAD');
  const nextBuild = action('begin', scope);
  fs.writeFileSync(reserve(nextBuild), '');
  stamp(nextBuild);
  const full = candidateFrom(seal(nextBuild));
  writeScope({ ...criteria, required: [revision, merge, revision] });
  assert.equal(gate(full, artifacts[0], null, scope).issues.includes('Candidate source changed'), false);
  writeScope(criteria);
  assert.ok(gate(full, artifacts[0], null, scope).issues.includes('Candidate source changed'));
  fs.writeFileSync(path.join(cwd, 'package.json'), JSON.stringify({ version: '1.4.3' }));
  assert.throws(() => check(scope), /Unexpected release version/);
});

test('release scope dynamically follows package.json including 1.4.4 candidates', t => {
  assert.equal(targetVersion(), readJson(path.resolve(__dirname, '../package.json')).version);
  const { cwd, revision } = repository(t);
  const dir = path.join(cwd, 'ignored');
  fs.mkdirSync(dir);
  fs.mkdirSync(path.join(cwd, '.git/info'), { recursive: true });
  fs.writeFileSync(path.join(cwd, '.git/info/exclude'), '/scripts/\n/package.json\n/output/\n');
  const tools = path.join(cwd, 'scripts/verify');
  fs.cpSync(path.resolve(__dirname, '../scripts/verify'), tools, { recursive: true });
  fs.writeFileSync(path.join(cwd, 'package.json'), JSON.stringify({ version: '1.4.4' }));
  const scope = path.join(dir, 'scope.json');
  const artifacts = ['setup', 'app', 'service'].map(name => {
    const file = path.join(dir, name);
    fs.writeFileSync(file, 'fixture-144: ' + name);
    return file;
  });
  const action = (...args) => execFileSync(process.execPath, [path.join(tools, 'release.cjs'), ...args],
    { cwd, encoding: 'utf8', stdio: 'pipe', windowsHide: true }).trim();
  const writeScope = value => fs.writeFileSync(scope, JSON.stringify(value));
  for (const mismatch of [{ version: '1.5.0', required: [revision] }, { version: '1.4.3', required: [revision] }]) {
    writeScope(mismatch);
    assert.throws(() => action('begin', scope));
  }
  const criteria = { version: '1.4.4', required: [revision] };
  writeScope(criteria);
  const id = action('begin', scope);
  const [setup, , service] = artifacts;
  const payload = artifacts.map(fileHash);
  const raw = path.join(dir, 'raw-144.exe');
  fs.writeFileSync(raw, 'compiled NSIS 1.4.4');
  const receipt = path.join(dir, `tailnet-desk.exe.${id}.sha256`);
  fs.writeFileSync(receipt, '');
  action('stamp', id, receipt, raw, payload[1].toUpperCase(), payload[2].toUpperCase());
  const manifest = action('seal', setup, payload[0], id, receipt, service, fileHash(raw));
  const candidate = candidateFrom(manifest);
  assert.equal(candidate.version, '1.4.4');
  assert.equal(candidate.revision, revision);

  const { gate, targetVersion: fixtureTargetVersion } = require(path.join(tools, 'release.cjs'));
  assert.equal(fixtureTargetVersion(), '1.4.4');
  assert.equal(gate(candidate, setup, null, scope).issues.includes('Candidate source changed'), false);
  writeScope({ version: '1.5.0', required: [revision] });
  assert.throws(() => gate(candidate, setup, null, scope), /Unexpected release version/);
  writeScope(criteria);
  fs.writeFileSync(path.join(cwd, 'package.json'), JSON.stringify({ version: '1.5.0' }));
  assert.throws(() => gate(candidate, setup, null, scope), /Unexpected release version/);
});

test('a tracked rename reports both paths and changes the fingerprint even with identical bytes', t => {
  const { cwd, git, tree, initial, revision } = repository(t);
  const before = snapshot(cwd);
  assert.equal(before.revision, revision);
  const renamed = tree('new name.txt');
  git(['read-tree', '-u', '-m', initial, renamed]);
  const paths = ['new name.txt', 'old name.txt'];
  assert.deepEqual(changed('HEAD', cwd).sort(), paths);
  const next = git(['commit-tree', renamed, '-p', revision, '-m', 'Rename']);
  git(['update-ref', 'HEAD', next]);
  assert.deepEqual(changed('HEAD', cwd), []);
  assert.deepEqual(changed(revision, cwd).sort(), paths);
  const after = snapshot(cwd);
  assert.equal(after.revision, next);
  assert.notEqual(after.tree, before.tree);
  assert.notEqual(after.input, before.input);
  git(['read-tree', '-u', '-m', renamed, initial]);
  git(['update-ref', 'HEAD', revision]);
  assert.deepEqual(snapshot(cwd), before);
  assert.deepEqual(changed('HEAD', cwd), []);
});

test('tracked edits and deletions invalidate both hashes until the original bytes return', t => {
  const { cwd } = repository(t);
  const file = path.join(cwd, 'old name.txt');
  const before = snapshot(cwd);
  fs.writeFileSync(file, 'bravo\n');
  const edited = snapshot(cwd);
  assert.notEqual(edited.tree, before.tree);
  assert.notEqual(edited.input, before.input);
  assert.deepEqual(changed('HEAD', cwd), ['old name.txt']);
  fs.unlinkSync(file);
  const deleted = snapshot(cwd);
  assert.notEqual(deleted.tree, before.tree);
  assert.notEqual(deleted.input, before.input);
  fs.writeFileSync(file, 'alpha\n');
  assert.deepEqual(snapshot(cwd), before);
  assert.deepEqual(changed('HEAD', cwd), []);
});

test('ignored files are invisible and only ui/ is excluded from the input hash', t => {
  const { cwd } = repository(t);
  const before = snapshot(cwd);
  fs.mkdirSync(path.join(cwd, 'ignored'));
  fs.writeFileSync(path.join(cwd, 'ignored', 'result'), 'ignored');
  assert.deepEqual(changed('HEAD', cwd), []);
  assert.deepEqual(snapshot(cwd), before);

  fs.mkdirSync(path.join(cwd, 'ui'));
  fs.writeFileSync(path.join(cwd, 'ui', 'viewer.js'), 'one');
  const viewer = snapshot(cwd);
  assert.notEqual(viewer.tree, before.tree);
  assert.equal(viewer.input, before.input);
  const shared = path.join(cwd, 'ui-shared.js');
  fs.writeFileSync(shared, 'one');
  assert.deepEqual(changed('HEAD', cwd).sort(), ['ui-shared.js', 'ui/viewer.js']);
  const added = snapshot(cwd);
  assert.notEqual(added.tree, viewer.tree);
  assert.notEqual(added.input, viewer.input);
  fs.writeFileSync(shared, 'two');
  const edited = snapshot(cwd);
  assert.notEqual(edited.tree, added.tree);
  assert.notEqual(edited.input, added.input);
});

test('a retry cannot overwrite the first receipt or leave temporary files', t => {
  const dir = scratch(t);
  const id = 'a'.repeat(32);
  save(dir, id, { status: 'fail' });
  assert.throws(() => save(dir, id, { status: 'pass' }), { code: 'EEXIST' });
  assert.deepEqual(readJson(path.join(dir, id + '.json')), { status: 'fail' });
  assert.deepEqual(fs.readdirSync(dir), [id + '.json']);
});
