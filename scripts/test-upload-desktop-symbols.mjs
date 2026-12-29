import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import test from 'node:test';

const arm = { arch: 'arm64', debug_id: 'eb0bb19e-0fc4-32a0-bcb5-c202e7d7f46c' };
const intel = { arch: 'x86_64', debug_id: '30154573-98bf-38a3-a9af-37ab0880bf8e' };
const win = { arch: 'x86_64', debug_id: '6305b87d-bae2-a659-4c4c-44205044422e-1' };
const mac = { type: 'dsym', variants: [intel, arm], features: 'symtab, unwind', is_usable: true };
const pe = { type: 'pe', variants: [win], features: 'unwind', is_usable: true };
const pdb = { type: 'pdb', variants: [win], features: 'symtab, debug', is_usable: true };

function fixture(t) {
  const dir = mkdtempSync(join(tmpdir(), 'desktop symbols '));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const target = join(dir, 'apps/desktop/src-tauri/target');
  const binary = join(target, 'universal-apple-darwin/release/bundle/macos/Petal.app/Contents/MacOS/desktop');
  const exe = join(target, 'x86_64-pc-windows-msvc/release/desktop.exe');
  const symbols = join(dirname(exe), 'desktop.pdb');
  const log = join(dir, 'calls');
  for (const [file, info] of [[binary, mac], [exe, pe], [symbols, pdb]]) {
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, JSON.stringify(info));
  }
  writeFileSync(join(dir, 'sentry-cli'), `#!/usr/bin/env node
    const fs = require('node:fs');
    const args = process.argv.slice(2);
    const { LOG, FAILURES, SENTRY_AUTH_TOKEN } = process.env;
    fs.appendFileSync(LOG, JSON.stringify([SENTRY_AUTH_TOKEN, ...args]) + '\\n');
    if (args[1] === 'check') {
      process.stdout.write(fs.readFileSync(args.at(-1)));
    } else if (fs.readFileSync(LOG, 'utf8').split('"upload"').length - 1 <= Number(FAILURES)) {
      process.exit(1);
    }
  `, { mode: 0o755 });

  function run(platform, { publish = false, failures = 0, token = 'test-token' } = {}) {
    writeFileSync(log, '');
    const args = [join(import.meta.dirname, 'upload-desktop-symbols.mjs'), platform,
      platform === 'macos' ? binary : exe];
    if (publish) args.push('--upload');
    const result = spawnSync(process.execPath, args, {
      encoding: 'utf8',
      env: { PATH: `${dir}:${process.env.PATH}`, LOG: log, FAILURES: failures, SENTRY_AUTH_TOKEN: token },
    });
    assert.ifError(result.error);
    const calls = readFileSync(log, 'utf8').split('\n').filter(Boolean).map(line => JSON.parse(line));
    return { ...result, calls };
  }
  return { binary, exe, symbols, run };
}

const check = path => [null, 'debug-files', 'check', '--json', path];
const upload = path => ['test-token', 'debug-files', 'upload', '--include-sources',
  '--org', 'kiruna-labs', '--project', 'petal-desktop', path];

for (const platform of ['macos', 'windows']) {
  test(`${platform} dry run validates without uploading even with a token`, t => {
    const { binary, exe, symbols, run } = fixture(t);
    const result = run(platform);
    assert.equal(result.status, 0, result.stderr);
    assert.deepEqual(result.calls, platform === 'macos' ? [check(binary)] : [check(exe), check(symbols)]);
  });

  test(`${platform} publishes only the validated symbol file once`, t => {
    const { binary, exe, symbols, run } = fixture(t);
    const result = run(platform, { publish: true });
    assert.equal(result.status, 0, result.stderr);
    assert.deepEqual(result.calls, platform === 'macos'
      ? [check(binary), upload(binary)]
      : [check(exe), check(symbols), upload(symbols)]);
  });
}

test('invalid symbols stop publication before upload', t => {
  const { binary, symbols, run } = fixture(t);
  for (const [path, info] of [
    [binary, { ...mac, variants: [arm] }],
    [binary, { ...mac, variants: [intel, { ...arm, debug_id: intel.debug_id }] }],
    [binary, { ...mac, features: 'unwind' }],
    [symbols, { ...pdb, variants: [{ ...win, debug_id: win.debug_id.replace(/-1$/, '-2') }] }],
    [symbols, { ...pdb, is_usable: false }],
    [symbols, { ...pdb, features: 'symtab' }],
    [symbols, null],
  ]) {
    if (info) writeFileSync(path, JSON.stringify(info));
    else rmSync(path);
    const result = run(path === binary ? 'macos' : 'windows', { publish: true });
    assert.equal(result.status, 1, JSON.stringify(info));
    assert.ok(result.calls.every(call => call[2] === 'check'));
  }
});

test('a failed upload gets exactly one retry and warns only on persistent failure', t => {
  const { binary, run } = fixture(t);
  for (const failures of [2, 1]) {
    const result = run('macos', { publish: true, failures });
    assert.deepEqual(result.calls, [check(binary), upload(binary), upload(binary)]);
    assert.equal(result.status, failures === 2 ? 1 : 0);
    assert.equal(result.stderr.includes('::warning::'), failures === 2);
  }
});

test('a missing upload token fails the upload step with a warning', t => {
  const { binary, run } = fixture(t);
  const result = run('macos', { publish: true, token: '' });
  assert.deepEqual(result.calls, [check(binary)]);
  assert.equal(result.status, 1);
  assert.match(result.stderr, /::warning::.*SENTRY_AUTH_TOKEN/);
});
