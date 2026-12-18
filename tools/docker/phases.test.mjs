// How the chaos run judges a request against the faults
// (node --test tools/docker/phases.test.mjs): no engine is needed.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { Phases } from './phases.mjs';

// A fault that drops every packet of node a from 54.1 s to 62.3 s, and the
// six seconds after it that still count as it, to 68.3 s.
const dropped = () => {
  const phases = new Phases();
  phases.begin('node killed', 10).nodes = new Set(['c']);
  phases.end(phases.spans[0], 21.5);
  const span = phases.begin('node drops every packet', 54.1);
  span.nodes = new Set(['a']);
  phases.end(span, 68.3);
  return phases;
};

test('a request sent to a node as it was cut off and answered after the fault is over was kept waiting by the fault', () => {
  // (The write of a run that failed: through a, 15.3 s, answered 1.1 s
  // after the fault and the time after it were over.)
  const judged = dropped().judge('a', 54.1, 69.4);
  assert.equal(judged.atFault, true);
  assert.equal(judged.label, 'node drops every packet, through the node at fault');
  assert.equal(judged.phase, 'node drops every packet');
});

test('a request that ran into a fault through a node not at fault is counted under the fault', () => {
  const judged = dropped().judge('b', 50, 69.4);
  assert.equal(judged.atFault, false);
  assert.equal(judged.label, 'node drops every packet, through another node');
});

test('a request sent to a node in calm that the fault then reached was kept waiting by the fault', () => {
  assert.equal(dropped().judge('a', 40, 56).atFault, true);
});

test('a request in calm is counted as calm, and one over two faults names both', () => {
  const phases = dropped();
  assert.deepEqual(phases.judge('a', 30, 45), { label: 'none', atFault: false, phase: 'none' });
  assert.deepEqual(phases.judge('c', 69, 75), { label: 'none', atFault: false, phase: 'none' });
  const both = phases.judge('c', 20, 60);
  assert.equal(both.atFault, true);
  assert.equal(both.label, 'node killed, through the node at fault');
  assert.equal(both.phase, "node killed' and 'node drops every packet");
});

test('a fault still running counts until it ends', () => {
  const phases = new Phases();
  phases.begin('node frozen', 5).nodes = new Set(['b']);
  assert.equal(phases.judge('b', 100, 120).atFault, true);
});
