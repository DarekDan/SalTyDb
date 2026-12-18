// Random faults against the three-node cluster in containers
// (compose.yaml), with clients writing and reading throughout, and a check
// of what must hold whatever happens:
//
//   * a write that was acknowledged is never lost;
//   * an increment that was acknowledged is counted, and none is counted
//     twice (the counter ends between the acknowledged increments and
//     those plus the ones whose outcome the client never learned);
//   * a read never returns a value older than what was acknowledged two
//     seconds before the read began (replicas may lag a heartbeat, a node
//     out of touch must not answer from the past);
//   * a read returns only values that were written;
//   * no request hangs;
//   * when the faults are over, every node agrees on every cell.
//
//   node tools/docker/cluster-chaos.mjs [--build] [--down] [--logs folder] [--require-docker] [seconds=180] [seed=1] [fault]
//
// The script runs when a Docker engine answers, and starts the cluster
// when it is not running (daemon.mjs); when no engine answers it says so
// in one line and exits with status 77, skipped (`--require-docker`: with
// status 1, failed). `--build` rebuilds the image first; `--down`
// removes the cluster and its data at the end; `--logs folder` writes the
// nodes' logs there when the run ended with a violation.
// (`fault`: the beginning of one fault's name, to apply that one only.)
//
// Faults: the leading node cut off from its peers while its clients still
// reach it (the case in which a node could answer from the past), a node killed, a node frozen (its connections stay open and
// nothing answers), a node dropping every packet, a node taken off the
// network, two nodes killed at once (no majority), delay with jitter, and
// every node restarted one after another. The seed makes a run repeatable
// in its choice of faults.
import { execFileSync } from 'node:child_process';
import { ensureCluster, options, removeCluster, saveLogs } from './daemon.mjs';
import { Phases } from './phases.mjs';

const { build, down, plain, required, logs } = options();
ensureCluster({ build, plain, required });

const seconds = Number(process.argv[2] ?? 180);
let seed = Number(process.argv[3] ?? 1) >>> 0 || 1;
const random = n => {
  seed ^= seed << 13; seed >>>= 0;
  seed ^= seed >>> 17;
  seed ^= seed << 5; seed >>>= 0;
  return seed % n;
};

const nodes = { a: 18081, b: 18082, c: 18083 };
const ids = Object.keys(nodes);
const container = n => `saltydb-cluster-node-${n}-1`;
const network = 'saltydb-cluster_cluster';
// (No call to Docker waits without end: one that gives no answer fails its step.)
const docker = (...args) => execFileSync('docker', args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], timeout: 120000 }).trim();
const quiet = (...args) => { try { return docker(...args); } catch (e) { return String(e.stderr ?? e); } };
const sleep = ms => new Promise(r => setTimeout(r, ms));
const now = () => performance.now();
const CLIENT_TIMEOUT = 20000;
const HANG = 15000;
const STALE_MS = 2000;

async function call(n, method, path, body, timeout = CLIENT_TIMEOUT) {
  const t = now();
  try {
    const r = await fetch(`http://127.0.0.1:${nodes[n]}/api/v1/${path}`, {
      method,
      headers: { 'Content-Type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(timeout),
    });
    const text = await r.text();
    let json = null;
    try { json = text ? JSON.parse(text) : null; } catch { /* not JSON */ }
    return { status: r.status, json, text, ms: now() - t, started: t };
  } catch (e) {
    return { status: 0, json: null, text: String(e.cause?.code ?? e.name ?? e), ms: now() - t, started: t };
  }
}

const workers = 6;
const cubes = ['K0', 'K1', 'K2'];
const tuple = (region, measure) => ({ 'Tuple@odata.bind': [
  `Dimensions('Slot')/Hierarchies('Slot')/Elements('${region}')`,
  `Dimensions('Kind')/Hierarchies('Kind')/Elements('${measure}')` ] });
// Cells of (slot, kind) pairs, as an MDX query reads them.
const readMdx = (cube, pairs) => ({ MDX: `SELECT {${pairs.map(([r, m]) => `([Slot].[Slot].[${r}], [Kind].[Kind].[${m}])`).join(', ')}} ON 0 FROM [${cube}]` });
const cellsPath = 'ExecuteMDX?$expand=Cells($select=Value)';

const violations = [];
const violation = text => {
  if (violations.length < 40) violations.push(text);
  console.log(`VIOLATION  ${text}`);
};

// ----- the model -----
async function setup() {
  for (let i = 0; i < 300; i++) {
    let up = 0;
    for (const n of ids) if ((await call(n, 'GET', 'Cubes?$select=Name', undefined, 2000)).status === 200) up++;
    if (up === ids.length) break;
    if (i === 299) throw new Error('the nodes do not answer');
    await sleep(200);
  }
  if ((await call('a', 'GET', "Cubes('K0')")).status === 200) return;
  const slots = [...Array(workers).keys()].map(w => `s${w}`).concat(['shared']);
  const dims = [
    { Name: 'Slot', Hierarchies: [{ Name: 'Slot', Elements: slots.map(Name => ({ Name })) }] },
    { Name: 'Kind', Hierarchies: [{ Name: 'Kind', Elements: [{ Name: 'Value' }, { Name: 'Count' }] }] },
  ];
  for (const d of dims) {
    const r = await call('a', 'POST', 'Dimensions', d);
    if (r.status !== 201) throw new Error(`dimension: ${r.status} ${r.text}`);
  }
  for (const c of cubes) {
    const r = await call('a', 'POST', 'Cubes', { Name: c, 'Dimensions@odata.bind': ["Dimensions('Slot')", "Dimensions('Kind')"] });
    if (r.status !== 201) throw new Error(`cube: ${r.status} ${r.text}`);
  }
  const p = await call('a', 'POST', 'Processes', {
    Name: 'Bump',
    Parameters: [{ Name: 'pCube', Prompt: '', Value: 'K0', Type: 'String' }],
    PrologProcedure: "CellIncrementN(1, pCube, 'shared', 'Count');",
  });
  if (p.status !== 201) throw new Error(`process: ${p.status} ${p.text}`);
  for (let i = 0; i < 100; i++) {
    let ok = 0;
    for (const n of ids) if ((await call(n, 'GET', "Processes('Bump')?$select=Name", undefined, 2000)).status === 200) ok++;
    if (ok === ids.length) return;
    await sleep(100);
  }
  throw new Error('the model did not reach every node');
}

// ----- clients -----
// Per worker: its own cell, written with rising numbers.
const registers = [...Array(workers).keys()].map(w => ({ cube: cubes[w % 3], slot: `s${w}`, attempted: 0, acked: [] /* [value, time] */ }));
// Per cube: increments of one shared cell.
const counters = Object.fromEntries(cubes.map(c => [c, { base: 0, acked: 0, unknown: 0 }]));
const stats = { ok: 0, failed: 0, slowest: 0, hangs: 0, errors: new Map(), byFault: new Map() };
let fault = 'none';
// The faults as spans of time, each with the nodes it is applied to: a
// request sent to one of them while it was at fault is counted apart (a
// frozen node cannot answer its own clients).
const phases = new Phases();
let span = null;
const atFault = nodes => { span.nodes = new Set(nodes); };
let stop = false;

// The node leading the most groups, as the nodes report it.
async function busiest() {
  let best = [ids[random(3)], -1];
  for (const n of ids) {
    const r = await call(n, 'POST', 'saltydb.ClusterStatus', {}, 3000);
    const led = r.status === 200 ? r.json.Groups.filter(g => g.LedHere).length : -1;
    if (led > best[1]) best = [n, led];
  }
  return best[0];
}

function account(r, what, node) {
  stats.slowest = Math.max(stats.slowest, r.ms);
  const { label, atFault: excused, phase } = phases.judge(node, r.started, r.started + r.ms);
  const f = stats.byFault.get(label) ?? { ok: 0, failed: 0, slowest: 0 };
  f.slowest = Math.max(f.slowest, Math.round(r.ms));
  if (r.status >= 200 && r.status < 300) { stats.ok++; f.ok++; } else {
    stats.failed++; f.failed++;
    const key = `${what}: ${r.status} ${r.text.slice(0, 90)}`;
    stats.errors.set(key, (stats.errors.get(key) ?? 0) + 1);
  }
  stats.byFault.set(label, f);
  // (A node at fault may keep its own clients waiting: it cannot know.)
  if (r.ms > HANG && !excused) {
    stats.hangs++;
    violation(`a ${what} through ${node} took ${Math.round(r.ms)} ms during '${phase}' (${r.status} ${r.text.slice(0, 60)})`);
  }
}

// The value acknowledged at `time` (0: none yet).
const ackedAt = (reg, time) => {
  let v = 0;
  for (const [value, t] of reg.acked) { if (t <= time) v = value; else break; }
  return v;
};

async function worker(w) {
  const reg = registers[w];
  let node = ids[w % ids.length];
  let turn = 0;
  while (!stop) {
    const kind = turn++ % 3;
    let r;
    if (kind === 0) {
      const value = ++reg.attempted;
      r = await call(node, 'POST', `Cubes('${reg.cube}')/tm1.Update`, { Cells: [tuple(reg.slot, 'Value')], Value: value });
      account(r, 'write', node);
      if (r.status === 204) reg.acked.push([value, now()]);
    } else if (kind === 1) {
      // Read through every node in turn, whichever node the writes go
      // through: a node cut off from the others must not answer from the past.
      const reader = ids[(w + turn) % ids.length];
      const floor = ackedAt(reg, now() - STALE_MS);
      r = await call(reader, 'POST', cellsPath, readMdx(reg.cube, [[reg.slot, 'Value']]));
      account(r, 'read', reader);
      if (r.status === 201) {
        const got = r.json.Cells[0].Value ?? 0;
        const { atFault: excused, phase } = phases.judge(reader, r.started, r.started + r.ms);
        if (got < floor) violation(`stale read on ${reader} during '${phase}'${excused ? ' (the node at fault)' : ''}: ${reg.cube}/${reg.slot} read ${got}, but ${floor} was acknowledged over ${STALE_MS} ms before the read began (answered in ${Math.round(r.ms)} ms)`);
        if (got > reg.attempted || !Number.isInteger(got)) violation(`read on ${reader} of a value never written: ${reg.cube}/${reg.slot} = ${got} (highest attempted ${reg.attempted})`);
      }
      // (Only the node the writes go through is changed when it fails.)
      if (reader !== node) { await sleep(5 + random(20)); continue; }
    } else {
      const cube = cubes[(w + turn) % 3];
      r = await call(node, 'POST', "Processes('Bump')/tm1.ExecuteWithReturn", { Parameters: [{ Name: 'pCube', Value: cube }] });
      account(r, 'increment', node);
      const done = r.status === 201 && r.json?.ProcessExecuteStatusCode === 'CompletedSuccessfully';
      if (done) counters[cube].acked++;
      // No answer, or an error that leaves open whether it was applied.
      else if (r.status === 0 || r.status >= 500 || r.status === 201) counters[cube].unknown++;
    }
    // A node that does not answer: try the next.
    if (r.status === 0 || r.status >= 500) node = ids[(ids.indexOf(node) + 1) % ids.length];
    await sleep(5 + random(20));
  }
}

// ----- faults -----
const faults = {
  async 'node killed'() {
    const n = ids[random(3)];
    atFault([n]);
    docker('kill', container(n));
    await sleep(4000 + random(4000));
    docker('start', container(n));
    return n;
  },
  async 'node frozen'() {
    const n = ids[random(3)];
    atFault([n]);
    docker('pause', container(n));
    await sleep(5000 + random(4000));
    docker('unpause', container(n));
    return n;
  },
  async 'node drops every packet'() {
    const n = ids[random(3)];
    atFault([n]);
    docker('exec', container(n), 'tc', 'qdisc', 'add', 'dev', 'eth0', 'root', 'netem', 'loss', '100%');
    await sleep(5000 + random(4000));
    quiet('exec', container(n), 'tc', 'qdisc', 'del', 'dev', 'eth0', 'root');
    return n;
  },
  async 'node off the network'() {
    const n = ids[random(3)];
    atFault([n]);
    docker('network', 'disconnect', network, container(n));
    await sleep(5000 + random(4000));
    docker('network', 'connect', '--alias', `node-${n}`, network, container(n));
    docker('restart', '-t', '20', container(n));
    return n;
  },
  async 'two nodes killed'() {
    const keep = ids[random(3)];
    const down = ids.filter(n => n !== keep);
    atFault(down);
    for (const n of down) docker('kill', container(n));
    await sleep(4000 + random(3000));
    for (const n of down) docker('start', container(n));
    return down.join('+');
  },
  async 'delay with jitter'() {
    const n = ids[random(3)];
    atFault([n]);
    docker('exec', container(n), 'tc', 'qdisc', 'add', 'dev', 'eth0', 'root', 'netem', 'delay', '120ms', '80ms');
    await sleep(6000);
    quiet('exec', container(n), 'tc', 'qdisc', 'del', 'dev', 'eth0', 'root');
    return n;
  },
  async 'leader cut off from its peers, its clients still reach it'() {
    const n = await busiest();
    atFault([n]);
    // Everything to and from the peer port is dropped on its way out.
    docker('exec', container(n), 'sh', '-c',
      'tc qdisc add dev eth0 root handle 1: prio && tc qdisc add dev eth0 parent 1:3 handle 30: netem loss 100% && ' +
      'tc filter add dev eth0 protocol ip parent 1:0 prio 3 u32 match ip dport 7101 0xffff flowid 1:3 && ' +
      'tc filter add dev eth0 protocol ip parent 1:0 prio 3 u32 match ip sport 7101 0xffff flowid 1:3');
    await sleep(8000 + random(4000));
    quiet('exec', container(n), 'tc', 'qdisc', 'del', 'dev', 'eth0', 'root');
    return n;
  },
  async 'every node restarted in turn'() {
    atFault(ids);
    for (const n of ids) {
      docker('restart', '-t', '20', container(n));
      await sleep(1500);
    }
    return 'a, b, c';
  },
};

function heal() {
  for (const n of ids) {
    quiet('unpause', container(n));
    quiet('exec', container(n), 'tc', 'qdisc', 'del', 'dev', 'eth0', 'root');
    quiet('network', 'connect', '--alias', `node-${n}`, network, container(n));
    quiet('start', container(n));
  }
}

async function nemesis(until) {
  const names = Object.keys(faults);
  let round = 0;
  while (now() < until) {
    await sleep(4000 + random(3000));
    // Every fault once before any repeats.
    const only = process.argv[4];
    const name = only ? names.find(n => n.startsWith(only)) ?? only : names[round < names.length ? round : random(names.length)];
    round++;
    fault = name;
    const t = now();
    span = phases.begin(name, t);
    let who = '?';
    try {
      who = await faults[name]();
    } catch (e) {
      console.log(`  (fault '${name}' could not be applied: ${String(e.stderr ?? e.message).trim().slice(0, 120)})`);
      heal();
    }
    console.log(`fault  ${name} (${who}) for ${((now() - t) / 1000).toFixed(1)}s`);
    // What follows a fault (elections, catching up) still counts as it.
    await sleep(6000);
    fault = 'none';
    phases.end(span, now());
  }
}

// ----- what long requests wait for -----
// The nodes list their running requests with what each waits for
// (`Threads`): requests running three seconds or more are noted, so a
// stall says where it was.
const waits = new Map();
async function watch() {
  while (!stop) {
    for (const n of ids) {
      const r = await call(n, 'GET', 'Threads?$select=Function,State,Info,ElapsedTime', undefined, 1500);
      for (const th of r.status === 200 ? r.json.value : []) {
        const m = /T(\d+)H(\d+)M(\d+)S/.exec(th.ElapsedTime ?? '');
        const secs = m ? +m[1] * 3600 + +m[2] * 60 + +m[3] : 0;
        if (secs < 3 || /Threads/.test(th.Function)) continue;
        const what = (th.Info || '(not waiting: running)').replace(/waiting [\d.]+s for /, '');
        const key = `on ${n} during '${fault}': ${th.Function.replace(/\('[^']*'\)/g, "('…')").slice(0, 60)} waited for ${what}`;
        const seen = waits.get(key) ?? { times: 0, longest: 0 };
        seen.times++;
        seen.longest = Math.max(seen.longest, secs);
        waits.set(key, seen);
      }
    }
    await sleep(400);
  }
}

// ----- the end state -----
async function readAll(n) {
  const out = {};
  for (const c of cubes) {
    const cells = [...registers.filter(r => r.cube === c).map(r => [r.slot, 'Value']), ['shared', 'Count']];
    const r = await call(n, 'POST', cellsPath, readMdx(c, cells), 5000);
    if (r.status !== 201) return null;
    out[c] = r.json.Cells.map(v => v.Value ?? 0);
  }
  return out;
}

async function verify() {
  heal();
  let views;
  const t = now();
  for (;;) {
    views = [];
    for (const n of ids) views.push(await readAll(n));
    if (views.every(v => v) && views.every(v => JSON.stringify(v) === JSON.stringify(views[0]))) break;
    if (now() - t > 120000) {
      violation(`the nodes do not agree two minutes after the last fault: ${JSON.stringify(Object.fromEntries(ids.map((n, i) => [n, views[i]])))}`);
      break;
    }
    await sleep(500);
  }
  console.log(`all nodes agree ${((now() - t) / 1000).toFixed(1)}s after the faults ended`);
  const final = views.find(v => v);
  if (!final) return;
  for (const c of cubes) {
    const regs = registers.filter(r => r.cube === c);
    regs.forEach((reg, i) => {
      const got = final[c][i];
      const acked = reg.acked.length ? reg.acked[reg.acked.length - 1][0] : 0;
      if (got < acked) violation(`acknowledged write lost: ${c}/${reg.slot} is ${got}, ${acked} was acknowledged`);
      if (got > reg.attempted) violation(`${c}/${reg.slot} is ${got}, more than was ever written (${reg.attempted})`);
    });
    const count = final[c][regs.length] - counters[c].base;
    const { acked, unknown } = counters[c];
    if (count < acked) violation(`acknowledged increments lost: ${c} counts ${count}, ${acked} were acknowledged`);
    if (count > acked + unknown) violation(`increments counted twice: ${c} counts ${count}, at most ${acked + unknown} were sent (${acked} acknowledged, ${unknown} without an answer)`);
    console.log(`  ${c}: counter ${count} (acknowledged ${acked}, outcome unknown ${unknown}); registers ${regs.map((r, i) => `${final[c][i]}/${r.acked.length ? r.acked[r.acked.length - 1][0] : 0}`).join(' ')} (final/acknowledged)`);
  }
}

// ----- run -----
// (A run that cannot begin or breaks off ends as one with a violation: with
// its report, the nodes' logs and the cluster removed when asked.)
try {
  await setup();
  // What an earlier run left: the registers go on from it, the counters count from it.
  const start = await readAll('a');
  if (!start) throw new Error('the cells cannot be read before the run');
  for (const c of cubes) {
    const regs = registers.filter(r => r.cube === c);
    regs.forEach((reg, i) => { reg.attempted = start[c][i]; reg.acked.push([start[c][i], 0]); });
    counters[c].base = start[c][regs.length];
  }
  console.log(`chaos for ${seconds}s, seed ${process.argv[3] ?? 1}`);
  const end = now() + seconds * 1000;
  const clients = [...Array(workers).keys()].map(worker);
  const watching = watch();
  await nemesis(end);
  heal();
  await sleep(5000);
  stop = true;
  await Promise.all(clients);
  await watching;
  await verify();
} catch (e) {
  stop = true;
  violation(`the run broke off: ${e.message}`);
}

console.log(`\nrequests: ${stats.ok} ok, ${stats.failed} failed, slowest ${Math.round(stats.slowest)} ms`);
for (const [name, f] of stats.byFault) console.log(`  during '${name}': ${f.ok} ok, ${f.failed} failed, slowest ${f.slowest} ms`);
const errors = [...stats.errors].sort((x, y) => y[1] - x[1]).slice(0, 12);
if (errors.length) console.log('errors seen:\n' + errors.map(([k, n]) => `  ${n} x ${k}`).join('\n'));
if (waits.size) console.log('requests seen running 3s or more, and what they waited for:\n' + [...waits].map(([k, v]) => `  ${k} (seen ${v.times}x, up to ${v.longest}s)`).join('\n'));
console.log(violations.length ? `\n${violations.length} violation(s)` : '\nno violations');
if (violations.length && logs) saveLogs(logs);
if (down) removeCluster();
process.exit(violations.length ? 1 : 0);
