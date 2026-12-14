// Tests of a three-node cluster running in containers (compose.yaml):
// what needs a real network between the nodes and real process failures.
//
//   node tools/docker/cluster-test.mjs [--build [--plain]] [--down] [--logs folder] [--require-docker]
//
// The script runs when a Docker engine answers, and starts the cluster
// when it is not running (daemon.mjs); when no engine answers it says so
// in one line and exits with status 77, skipped (`--require-docker`: with
// status 1, failed). `--build` rebuilds the image first (after a change
// to the sources), profile-guided as a release is (`--plain`: without the
// profile, a third of the build); `--down` removes the cluster and its data at the end;
// `--logs folder` writes the nodes' logs there when a step failed.
// Each step prints what it measured; the script exits with status 1 when a
// step fails. No one is asked anything, and every wait has an end.
import { execFileSync } from 'node:child_process';
import { ensureCluster, options, removeCluster, saveLogs } from './daemon.mjs';

const { build, down, plain, required, logs } = options();
ensureCluster({ build, plain, required });

const nodes = { a: 18081, b: 18082, c: 18083 };
const container = n => `saltydb-cluster-node-${n}-1`;
const network = 'saltydb-cluster_cluster';
const url = (n, path) => `http://127.0.0.1:${nodes[n]}/api/v1/${path}`;
// (No call to Docker waits without end: one that gives no answer fails its step.)
const docker = (...args) => execFileSync('docker', args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], timeout: 120000 }).trim();
const sleep = ms => new Promise(r => setTimeout(r, ms));
const now = () => performance.now();

async function call(n, method, path, body, timeout = 30000) {
  const t = now();
  try {
    const r = await fetch(url(n, path), {
      method,
      headers: { 'Content-Type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(timeout),
    });
    const text = await r.text();
    let json = null;
    try { json = text ? JSON.parse(text) : null; } catch { /* not JSON */ }
    return { status: r.status, json, text, ms: now() - t };
  } catch (e) {
    return { status: 0, json: null, text: String(e.cause?.code ?? e.name ?? e), ms: now() - t };
  }
}

async function until(what, f, seconds = 60) {
  const t = now();
  let last;
  while (now() - t < seconds * 1000) {
    last = await f();
    if (last === true) return (now() - t) / 1000;
    await sleep(100);
  }
  throw new Error(`timed out after ${seconds}s waiting for ${what} (last: ${JSON.stringify(last)})`);
}

const tuple = region => ({ 'Tuple@odata.bind': [
  `Dimensions('Region')/Hierarchies('Region')/Elements('${region}')`,
  "Dimensions('Measure')/Hierarchies('Measure')/Elements('Sales')" ] });
const write = (n, cube, region, value, timeout) => call(n, 'POST', `Cubes('${cube}')/tm1.Update`, { Cells: [tuple(region)], Value: value }, timeout);
// Cells of regions' Sales, as an MDX query reads them.
const readMdx = (cube, regions) => ({ MDX: `SELECT {${regions.map(r => `[Region].[Region].[${r}]`).join(', ')}} ON 0 FROM [${cube}] WHERE ([Measure].[Measure].[Sales])` });
const cellsPath = 'ExecuteMDX?$expand=Cells($select=Value)';
async function read(n, cube, timeout) {
  const r = await call(n, 'POST', cellsPath, readMdx(cube, ['North', 'South', 'Total']), timeout);
  return r.status === 201 ? r.json.Cells.map(c => c.Value) : `status ${r.status} ${r.text.slice(0, 120)}`;
}
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const cubes = ['C0', 'C1', 'C2'];

const results = [];
async function step(name, f) {
  const t = now();
  try {
    const note = await f();
    results.push([true, name]);
    console.log(`PASS  ${name} (${((now() - t) / 1000).toFixed(1)}s)${note ? ': ' + note : ''}`);
  } catch (e) {
    results.push([false, name]);
    console.log(`FAIL  ${name} (${((now() - t) / 1000).toFixed(1)}s): ${e.message}`);
  }
}

// Every node answers every cube with the expected values.
// Values written without an answer (the node failed, or said the change was
// sent and not confirmed): the cell may hold one of them.
const unconfirmed = Object.fromEntries(['C0', 'C1', 'C2'].map(c => [c, new Set()]));

async function agree(expected, on = Object.keys(nodes), seconds = 60) {
  return until(`every node of ${on} to read ${JSON.stringify(expected)}`, async () => {
    for (const n of on) {
      for (const c of cubes) {
        const got = await read(n, c, 5000);
        if (same(got, expected[c])) continue;
        // An unconfirmed write that was applied after all: from here on
        // every node must show it.
        if (Array.isArray(got) && unconfirmed[c].has(got[0]) && got[1] === expected[c][1] && got[2] === got[0] + got[1]) {
          expected[c] = got;
          unconfirmed[c].clear();
          return { node: n, cube: c, adopted: got };
        }
        return { node: n, cube: c, got };
      }
    }
    return true;
  }, seconds);
}

// Writes and reads through `through` while something is wrong elsewhere:
// how many succeeded, and the slowest request.
async function workload(through, seconds, expected) {
  const end = now() + seconds * 1000;
  let [ok, failed, slowest, i] = [0, 0, 0, 0];
  const errors = new Set();
  while (now() < end) {
    const n = through[i % through.length];
    const c = cubes[i % cubes.length];
    const v = 100 + i;
    const w = await write(n, c, 'North', v, 60000);
    slowest = Math.max(slowest, w.ms);
    if (w.status === 204) {
      ok++;
      expected[c] = [v, expected[c][1], v + expected[c][1]];
      unconfirmed[c].clear();
    } else {
      failed++;
      unconfirmed[c].add(v);
      errors.add(`${w.status} ${w.text.slice(0, 80)}`);
    }
    const r = await call(n, 'POST', cellsPath, readMdx(c, ['Total']), 60000);
    slowest = Math.max(slowest, r.ms);
    i++;
    await sleep(20);
  }
  return { ok, failed, slowest: Math.round(slowest), errors: [...errors] };
}

const expected = {};

// The node leading the most groups (the catalog and the shards), with what
// it leads, as the nodes themselves report it.
async function busiest() {
  const led = {};
  for (const n of Object.keys(nodes)) {
    const r = await call(n, 'POST', 'saltydb.ClusterStatus', {}, 5000);
    if (r.status !== 200) throw new Error(`cluster status of ${n}: ${r.status} ${r.text}`);
    led[n] = r.json.Groups.filter(g => g.LedHere).map(g => g.Group);
  }
  const node = Object.keys(led).sort((x, y) => led[y].length - led[x].length)[0];
  return { node, leads: led[node], others: Object.keys(nodes).filter(n => n !== node) };
}

await step('three nodes answer', async () => {
  const s = await until('all nodes', async () => {
    for (const n of Object.keys(nodes)) if ((await call(n, 'GET', 'Cubes?$select=Name', undefined, 3000)).status !== 200) return n;
    return true;
  }, 90);
  const v = await call('a', 'GET', 'Configuration/ProductVersion');
  return `ready after ${s.toFixed(1)}s, version ${v.json?.value}`;
});

await step('a model made through one node is on all', async () => {
  const dim = (name, leaves) => ({ Name: name, Hierarchies: [{ Name: name,
    Elements: [...leaves.map(l => ({ Name: l })), { Name: 'Total', Type: 'Consolidated' }],
    Edges: leaves.map(l => ({ ParentName: 'Total', ComponentName: l })) }] });
  const existing = await call('b', 'GET', "Cubes('C0')");
  if (existing.status !== 200) {
    for (const d of [dim('Region', ['North', 'South']), dim('Measure', ['Sales'])]) {
      const r = await call('b', 'POST', 'Dimensions', d);
      if (r.status !== 201) throw new Error(`dimension: ${r.status} ${r.text}`);
    }
    for (const c of cubes) {
      const r = await call('b', 'POST', 'Cubes', { Name: c, 'Dimensions@odata.bind': ["Dimensions('Region')", "Dimensions('Measure')"] });
      if (r.status !== 201) throw new Error(`cube ${c}: ${r.status} ${r.text}`);
    }
  }
  await until('the cubes on every node', async () => {
    for (const n of Object.keys(nodes)) if ((await call(n, 'GET', "Cubes('C2')", undefined, 3000)).status !== 200) return n;
    return true;
  });
});

await step('writes through every node are read from every node', async () => {
  let i = 0;
  for (const c of cubes) {
    for (const [region, at] of [['North', 0], ['South', 1]]) {
      const n = Object.keys(nodes)[i++ % 3];
      const v = i * 10;
      const r = await write(n, c, region, v);
      if (r.status !== 204) throw new Error(`write through ${n}: ${r.status} ${r.text}`);
      expected[c] = expected[c] ?? [null, null, null];
      expected[c][at] = v;
    }
    expected[c][2] = expected[c][0] + expected[c][1];
  }
  const s = await agree(expected);
  const mdx = await call('c', 'POST', 'ExecuteMDX?$expand=Cells($select=Value)', { MDX: 'SELECT {[Region].[Region].Members} ON 0 FROM [C1] WHERE ([Measure].[Measure].[Sales])' });
  if (mdx.status !== 201) throw new Error(`MDX: ${mdx.status} ${mdx.text}`);
  return `all nodes agree after ${s.toFixed(2)}s; MDX on c: ${JSON.stringify(mdx.json.Cells.map(c => c.Value))}`;
});

await step('write latency with the default sync mode', async () => {
  const times = [];
  for (let i = 0; i < 60; i++) {
    const r = await write(Object.keys(nodes)[i % 3], cubes[i % 3], 'South', 7);
    if (r.status !== 204) throw new Error(`${r.status} ${r.text}`);
    times.push(r.ms);
  }
  for (const c of cubes) expected[c] = [expected[c][0], 7, expected[c][0] + 7];
  times.sort((x, y) => x - y);
  await agree(expected);
  return `single-cell writes: median ${times[30].toFixed(1)} ms, slowest ${times[59].toFixed(1)} ms`;
});

await step('a node killed outright: the others go on, and it catches up', async () => {
  docker('kill', container('c'));
  const w = await workload(['a', 'b'], 8, expected);
  if (w.ok === 0) throw new Error(`no write succeeded: ${JSON.stringify(w)}`);
  docker('start', container('c'));
  const s = await agree(expected, ['a', 'b', 'c'], 90);
  return `${w.ok} writes ok, ${w.failed} failed, slowest request ${w.slowest} ms${w.errors.length ? ' ' + JSON.stringify(w.errors) : ''}; c caught up ${s.toFixed(1)}s after its start`;
});

await step('the node that started the catalog killed: the others go on', async () => {
  docker('kill', container('a'));
  const w = await workload(['b', 'c'], 10, expected);
  if (w.ok === 0) throw new Error(`no write succeeded: ${JSON.stringify(w)}`);
  // A model change needs a catalog leader among the remaining two.
  const d = await call('b', 'POST', 'Dimensions', { Name: `Made${Date.now()}`, Hierarchies: [{ Name: 'x', Elements: [{ Name: 'e' }] }] }, 60000);
  docker('start', container('a'));
  const s = await agree(expected, ['a', 'b', 'c'], 90);
  if (d.status !== 201) throw new Error(`model change without a: ${d.status} ${d.text}`);
  return `${w.ok} writes ok, ${w.failed} failed, slowest request ${w.slowest} ms${w.errors.length ? ' ' + JSON.stringify(w.errors) : ''}; model change ${Math.round(d.ms)} ms; a caught up ${s.toFixed(1)}s after its start`;
});

let cut;
await step('a leading node killed outright', async () => {
  const { node, leads, others } = await busiest();
  if (!leads.length) throw new Error('no node reports leading a group');
  docker('kill', container(node));
  let w;
  try {
    w = await workload(others, 10, expected);
  } finally {
    docker('start', container(node));
  }
  if (w.ok === 0) throw new Error(`no write succeeded: ${JSON.stringify(w)}`);
  const s = await agree(expected, ['a', 'b', 'c'], 90);
  const note = `${node} led ${leads.join(', ')}: ${w.ok} writes ok, ${w.failed} failed, slowest request ${w.slowest} ms${w.errors.length ? ' ' + JSON.stringify(w.errors) : ''}; all agree ${s.toFixed(1)}s after its start`;
  if (w.slowest > 12000) throw new Error(`a request waited ${w.slowest} ms for the dead leader (${note})`);
  return note;
});

await step('a leading node cut off from the network without a word (no connection is closed)', async () => {
  const { node, leads, others } = await busiest();
  if (!leads.length) throw new Error('no node reports leading a group');
  cut = node;
  docker('network', 'disconnect', network, container(node));
  let w;
  try {
    w = await workload(others, 20, expected);
  } finally {
    docker('network', 'connect', '--alias', `node-${node}`, network, container(node));
  }
  if (w.ok === 0) throw new Error(`no write succeeded: ${JSON.stringify(w)}`);
  const s = await agree(expected, others, 60);
  const note = `${node} led ${leads.join(', ')}: ${w.ok} writes ok, ${w.failed} failed, slowest request ${w.slowest} ms${w.errors.length ? ' ' + JSON.stringify(w.errors) : ''}; the others agree ${s.toFixed(1)}s after it is back on the network`;
  if (w.slowest > 12000) throw new Error(`a request waited ${w.slowest} ms on the silent leader (${note})`);
  return note;
});

await step('the cut-off node is back and catches up', async () => {
  // Its published port comes back with the network.
  docker('restart', container(cut ?? 'c'));
  const s = await agree(expected, ['a', 'b', 'c'], 120);
  return `all nodes agree ${s.toFixed(1)}s after its restart`;
});

await step('a leading node goes silent: every packet dropped, every connection left open', async () => {
  const { node, leads, others } = await busiest();
  if (!leads.length) throw new Error('no node reports leading a group');
  docker('exec', container(node), 'tc', 'qdisc', 'add', 'dev', 'eth0', 'root', 'netem', 'loss', '100%');
  let w;
  try {
    w = await workload(others, 25, expected);
  } finally {
    docker('exec', container(node), 'tc', 'qdisc', 'del', 'dev', 'eth0', 'root');
  }
  if (w.ok === 0) throw new Error(`no write succeeded: ${JSON.stringify(w)}`);
  const s = await agree(expected, ['a', 'b', 'c'], 120);
  const note = `${node} led ${leads.join(', ')}: ${w.ok} writes ok, ${w.failed} failed, slowest request ${w.slowest} ms${w.errors.length ? ' ' + JSON.stringify(w.errors) : ''}; all agree ${s.toFixed(1)}s after it hears again`;
  if (w.slowest > 12000) throw new Error(`a request waited ${w.slowest} ms on the silent leader (${note})`);
  return note;
});

await step('50 ms of delay on one node', async () => {
  docker('exec', container('b'), 'tc', 'qdisc', 'add', 'dev', 'eth0', 'root', 'netem', 'delay', '50ms');
  let w;
  try {
    w = await workload(['a', 'b', 'c'], 8, expected);
  } finally {
    docker('exec', container('b'), 'tc', 'qdisc', 'del', 'dev', 'eth0', 'root');
  }
  if (w.failed > 0 || w.ok === 0) throw new Error(JSON.stringify(w));
  await agree(expected);
  return `${w.ok} writes ok, slowest request ${w.slowest} ms`;
});

await step('20% packet loss on one node', async () => {
  docker('exec', container('c'), 'tc', 'qdisc', 'add', 'dev', 'eth0', 'root', 'netem', 'loss', '20%');
  let w;
  try {
    w = await workload(['a', 'b'], 8, expected);
  } finally {
    docker('exec', container('c'), 'tc', 'qdisc', 'del', 'dev', 'eth0', 'root');
  }
  if (w.ok === 0) throw new Error(JSON.stringify(w));
  await agree(expected, ['a', 'b', 'c'], 90);
  return `${w.ok} writes ok, ${w.failed} failed, slowest request ${w.slowest} ms`;
});

// A process that writes every cube and then keeps running, on a node that
// leads nothing (its ownership of the cubes is held at other nodes).
async function holder(iterations) {
  await call('a', 'DELETE', "Processes('Hold')");
  const body = cubes.map(c => `CellPutN(1, '${c}', 'South', 'Sales');`).join(' ') + ` i = 0; WHILE(i < ${iterations}); i = i + 1; END;`;
  const p = await call('a', 'POST', 'Processes', { Name: 'Hold', PrologProcedure: body });
  if (p.status !== 201) throw new Error(`process: ${p.status} ${p.text}`);
  const st = await call('a', 'POST', 'saltydb.ClusterStatus', {});
  const leaders = new Set(st.json.Groups.map(g => g.Leader));
  const runner = Object.keys(nodes).find(n => !leaders.has(n)) ?? 'c';
  const through = Object.keys(nodes).find(n => n !== runner && leaders.has(n)) ?? Object.keys(nodes).find(n => n !== runner);
  await until('the process on every node', async () => (await call(runner, 'GET', "Processes('Hold')?$select=Name", undefined, 3000)).status === 200);
  return { runner, through };
}
// (A write the client gives up on stays queued at the server and is applied
// once the owner is gone: the probes write the value that is there already.)
const held = async through => (await Promise.all(cubes.map(c => write(through, c, 'North', expected[c][0], 2000)))).map(r => r.status);

await step('a process running longer than the ownership lease keeps its cubes', async () => {
  const { runner, through } = await holder(1000000000);
  let done = false;
  const t = now();
  const run = call(runner, 'POST', "Processes('Hold')/tm1.ExecuteWithReturn", {}, 180000).then(r => { done = true; return r; });
  const seen = [];
  for (const at of [5, 20, 28]) {
    await sleep(Math.max(0, at * 1000 - (now() - t)));
    if (done) break;
    const statuses = await held(through);
    seen.push(`${at}s: ${statuses.join('/')}`);
    if (!done && statuses.some(s => s === 204)) throw new Error(`a write went through ${at}s into the run, while the process on ${runner} owned the cubes (${statuses})`);
  }
  const r = await run;
  if (r.status !== 201) throw new Error(`the process: ${r.status} ${r.text.slice(0, 200)}`);
  if (seen.length < 2) throw new Error(`the process ended after ${((now() - t) / 1000).toFixed(1)}s, before the lease could run out`);
  const after = await Promise.all(cubes.map(c => write(through, c, 'North', expected[c][0], 10000)));
  if (after.some(w => w.status !== 204)) throw new Error(`writes after the run: ${after.map(w => w.status)}`);
  for (const c of cubes) expected[c] = [expected[c][0], 1, expected[c][0] + 1];
  await agree(expected);
  return `ran ${((now() - t) / 1000).toFixed(1)}s on ${runner}; writers through ${through} held throughout (${seen.join(', ')}) and let in afterwards`;
});

await step('a node dies while its process owns cubes: they are free again within the lease', async () => {
  const { runner, through } = await holder(1000000000);
  const run = call(runner, 'POST', "Processes('Hold')/tm1.ExecuteWithReturn", {}, 180000);
  await sleep(2000);
  const before = await held(through);
  if (before.some(s => s === 204)) throw new Error(`the cubes were not owned before the kill (${before})`);
  docker('kill', container(runner));
  const t = now();
  let after;
  try {
    after = await Promise.all(cubes.map(c => write(through, c, 'North', expected[c][0], 60000)));
  } finally {
    docker('start', container(runner));
  }
  await run;
  const waited = (now() - t) / 1000;
  if (after.some(w => w.status !== 204)) throw new Error(`writers were refused ${waited.toFixed(1)}s after the owner died: ${after.map(w => `${w.status} ${w.text.slice(0, 80)}`)}`);
  if (waited > 25) throw new Error(`writers waited ${waited.toFixed(1)}s for a dead owner`);
  // The dead run's own writes were never committed.
  await agree(expected, ['a', 'b', 'c'], 90);
  return `the process on ${runner} died owning ${cubes.length} cubes; writers through ${through} got in after ${waited.toFixed(1)}s (the lease is 15s)`;
});

await step('a node stopped in order (the termination signal)', async () => {
  const t = now();
  docker('stop', '-t', '30', container('b'));
  const took = (now() - t) / 1000;
  const code = docker('inspect', '-f', '{{.State.ExitCode}}', container('b'));
  const log = docker('logs', '--tail', '20', container('b'));
  docker('start', container('b'));
  if (code !== '0') throw new Error(`exit code ${code}`);
  if (!log.includes('SalTyDB stopped')) throw new Error('the server did not report an orderly stop');
  await agree(expected, ['a', 'b', 'c'], 90);
  return `stopped in ${took.toFixed(1)}s with exit code 0`;
});

await step('everything stopped and started again: the data is there', async () => {
  for (const n of Object.keys(nodes)) docker('stop', '-t', '30', container(n));
  for (const n of Object.keys(nodes)) docker('start', container(n));
  const s = await agree(expected, ['a', 'b', 'c'], 120);
  return `all nodes agree ${s.toFixed(1)}s after the start`;
});

const failed = results.filter(([ok]) => !ok);
console.log(`\n${results.length - failed.length} of ${results.length} steps passed`);
if (failed.length && logs) saveLogs(logs);
if (down) removeCluster();
process.exit(failed.length ? 1 : 0);
