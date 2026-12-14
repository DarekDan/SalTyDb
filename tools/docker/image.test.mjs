// What the Dockerfile says of the server's image, read without a Docker
// engine (node --test tools/docker/image.test.mjs): the image `docker
// build .` gives is an unprivileged user's, the tools of the cluster tests
// are in their stage alone, and no program of the image runs as its owner
// (security L12). The image job of the pipeline checks the same on the
// image it has built.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

// The stages of the Dockerfile, in order: what each is from, its name (if
// it has one) and its instructions, continuation lines joined.
const stages = () => {
  const text = readFileSync(new URL('../../Dockerfile', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
  const instructions = text.replace(/\\\n/g, ' ').split('\n').map(l => l.trim()).filter(l => l && !l.startsWith('#'));
  const found = [];
  for (const line of instructions) {
    const from = /^FROM\s+(\S+)(?:\s+AS\s+(\S+))?$/i.exec(line);
    if (from) found.push({ from: from[1], name: from[2] ?? null, lines: [] });
    else found.at(-1)?.lines.push(line);
  }
  return found;
};
// The user a stage ends as: its own last USER, or that of the stage it is from.
const userOf = (all, stage) => {
  const own = stage.lines.filter(l => /^USER\s/i.test(l)).at(-1);
  if (own) return own.split(/\s+/)[1];
  const parent = all.find(s => s.name === stage.from);
  return parent ? userOf(all, parent) : 'root';
};

test('the image a plain build gives runs the server as an unprivileged user', () => {
  const all = stages();
  const last = all.at(-1);
  assert.equal(last.from, 'runtime');
  assert.equal(userOf(all, last), 'saltydb');
  const runtime = all.find(s => s.name === 'runtime');
  assert.match(runtime.lines.join('\n'), /useradd --system --uid 10001 .* saltydb/);
});

test('the tools of the cluster tests are in the stage of those tests alone', () => {
  const all = stages();
  const holding = all.filter(s => s.lines.some(l => /iproute2/.test(l))).map(s => s.name);
  assert.deepEqual(holding, ['nettest']);
  // (Nor is the server's image built from that stage.)
  assert.ok(all.every(s => s.from !== 'nettest'));
  assert.notEqual(all.at(-1).name, 'nettest');
});

test('no program of the image runs as its owner', () => {
  const runtime = stages().find(s => s.name === 'runtime');
  assert.match(runtime.lines.join('\n'), /find \/ -xdev -perm \/6000 -type f -exec chmod a-s \{\} \+/);
});
