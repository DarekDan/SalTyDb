// What the cluster scripts do without a Docker engine, and how they read
// their options (node --test tools/docker/daemon.test.mjs): no engine is
// needed, the scripts are run with a PATH that has no `docker` on it.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { SKIPPED, capture, options } from './daemon.mjs';

const script = name => fileURLToPath(new URL(`./${name}`, import.meta.url));
// (Windows names the variable `Path`: every spelling goes, one is set.)
const withoutDocker = () => {
  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => k.toLowerCase() !== 'path'));
  env.PATH = mkdtempSync(join(tmpdir(), 'no-docker-'));
  return env;
};
const runScript = (name, ...args) => spawnSync(process.execPath, [script(name), ...args], { encoding: 'utf8', env: withoutDocker(), timeout: 60000 });

for (const name of ['cluster-test.mjs', 'cluster-chaos.mjs']) {
  test(`${name} without a Docker engine: one line, skipped`, () => {
    const r = runScript(name, '--build', '--down');
    assert.equal(r.status, SKIPPED);
    assert.equal(SKIPPED, 77);
    const lines = r.stdout.split('\n').filter(Boolean);
    assert.equal(lines.length, 1, r.stdout);
    assert.match(lines[0], /^SKIPPED: no Docker engine answers \(docker is not installed, or not on the PATH\); the cluster tests did not run \(exit status 77\)/);
    assert.equal(r.stderr, '');
  });

  test(`${name} without a Docker engine where one is required: failed`, () => {
    const r = runScript(name, '--require-docker');
    assert.equal(r.status, 1);
    const lines = r.stdout.split('\n').filter(Boolean);
    assert.equal(lines.length, 1, r.stdout);
    assert.match(lines[0], /^FAILED: no Docker engine answers .* the cluster tests cannot run$/);
  });
}

test('the options are taken out of the arguments, what is left keeps its order', () => {
  const argv = ['node', 'script', '--logs', 'out', '120', '--require-docker', '7', '--down', 'node killed'];
  assert.deepEqual(options(argv), { build: false, down: true, plain: false, required: true, logs: 'out' });
  assert.deepEqual(argv, ['node', 'script', '120', '7', 'node killed']);
  assert.deepEqual(options(['node', 'script', '--build', '--plain']), { build: true, down: false, plain: true, required: false, logs: null });
  assert.throws(() => options(['node', 'script', '--logs']), /--logs needs a value/);
});

test('a log is kept whole, however long, both streams in it', () => {
  // (A node's log of a chaos run runs past a megabyte: the end, where the
  // failure was, was cut off.)
  const file = join(mkdtempSync(join(tmpdir(), 'logs-')), 'node.log');
  const status = capture(process.execPath, ['-e', "process.stdout.write('x'.repeat(3 << 20)); process.stderr.write('the end')"], file);
  assert.equal(status, 0);
  assert.equal(statSync(file).size, (3 << 20) + 7);
  assert.ok(readFileSync(file, 'utf8').endsWith('the end'));
});
