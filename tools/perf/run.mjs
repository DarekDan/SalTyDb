// Performance baseline: runs the measurement tests (suites.json) and the
// queries on a local model (local.json, optional), reads the figures they
// print, and compares them with the baseline accepted on this machine, so a
// change that speeds one thing up and slows another down shows.
//
//   node tools/perf/run.mjs [--suite TEST] [--only REGEX] [--repeat N] [--accept] [--gate-time]
//                           [--timeout SECS] [--quiet] [--label TEXT]
//   node tools/perf/run.mjs --compare OLD.json NEW.json [--gate-time]
//
// Figures are taken from what the tests print: durations (`12.3ms`), rates
// (`cells/s`, `commits/s`), sizes (`MB`, `bytes/cell`) and the rule engine's
// work counters (`Stats { reads: ... }`). Each is named by its test and the
// printed line with the numbers taken out, so tests need no changes to be
// measured; a line whose wording changes is a new figure (reported as such).
//
// Work counters do not depend on the machine's load: they are always
// compared, and more than 10% more work fails the run. Times and rates are
// compared at 15% and fail it only with --gate-time (on a quiet machine;
// --repeat N keeps each figure's best of N runs).
//
// Results go to tools/perf/results/<host>/ (not committed): one file per
// run, `latest.json`, `report.md`, and `baseline.json` once accepted.
import { execFileSync, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, '..', '..');
const args = process.argv.slice(2);
const flag = name => { const i = args.indexOf(name); if (i < 0) return false; args.splice(i, 1); return true; };
const option = (name, fallback) => { const i = args.indexOf(name); if (i < 0) return fallback; const v = args[i + 1]; args.splice(i, 2); return v; };

const REUSE = /(_hits|slices_reused|slices_contained|slices_updated|values_updated|closed_forms|nonzero_updates)$/;
const TOLERANCE = { counter: 0.10, time: 0.15, rate: 0.15, size: 0.15 };
// Differences below these are noise whatever the ratio (ms, counts, bytes).
// Per unit; times per operation ('ms each') average many and have none.
const FLOOR = { ms: 0.5, 'ms each': 0, '': 100, bytes: 1 << 20, 'bytes/cell': 0.5 };

const host = os.hostname().replace(/[^A-Za-z0-9_.-]/g, '_');
const resultsDir = path.join(here, 'results', host);

if (flag('--compare')) {
  const gateTime = flag('--gate-time');
  const [a, b] = args;
  const report = compare(JSON.parse(fs.readFileSync(a, 'utf8')), JSON.parse(fs.readFileSync(b, 'utf8')), gateTime);
  console.log(report.text);
  process.exit(report.failed ? 1 : 0);
}

// --parse FILE: the figures a saved test output holds (to check what a new
// test's prints give).
if (flag('--parse')) {
  console.log(JSON.stringify(figures('file', fs.readFileSync(args[0], 'utf8')), null, 1));
  process.exit(0);
}

const onlyText = option('--only');
const only = onlyText && new RegExp(onlyText);
const suiteName = option('--suite');
const repeat = Number(option('--repeat', '1'));
const timeout = Number(option('--timeout', '1200')) * 1000;
const label = option('--label', '');
const accept = flag('--accept');
const gateTime = flag('--gate-time');
const quiet = flag('--quiet');
if (args.length) {
  console.error(`unknown arguments: ${args.join(' ')}`);
  process.exit(2);
}

/**
 * Code alignment for measurement builds only: with one code generation unit
 * a crate, a change anywhere moves the functions and loops after it, and
 * the same code ran a few ms faster or slower from build to build (the
 * million-cell cellsets: +4.5 ms with no change to them). Aligning every
 * function to 64 bytes and every loop to 64 takes that out of the
 * comparison. Released programs are built without it. Joined with the
 * target's own flags (.cargo/config.toml), which a RUSTFLAGS would replace.
 * (Set before the suites are built below: declared after them, it was not
 * yet set when the first was.)
 */
const ALIGNED = 'target.\'cfg(all())\'.rustflags=["-C","llvm-args=-align-all-functions=6","-C","llvm-args=-align-loops=64"]';

const cargo = findCargo();
const targetDir = process.env.CARGO_TARGET_DIR || path.join(root, 'target', 'perf');
const suites = JSON.parse(fs.readFileSync(path.join(here, 'suites.json'), 'utf8')).suites;
const localFile = path.join(here, 'local.json');
const local = fs.existsSync(localFile) ? JSON.parse(fs.readFileSync(localFile, 'utf8')) : { queries: [] };
if (local.queries?.length) suites.push({ package: 'saltydb-core', test: 'profile_query', queries: local.queries });

const run = {
  host,
  cpu: os.cpus()[0]?.model ?? '',
  cores: os.cpus().length,
  memory_gb: Math.round(os.totalmem() / 2 ** 30),
  commit: git(['rev-parse', '--short', 'HEAD']),
  dirty: git(['status', '--porcelain']).length > 0,
  label,
  started: new Date().toISOString(),
  repeat,
  tests: {},
  metrics: {},
};

for (const suite of suites) {
  if (suiteName && suite.test !== suiteName) continue;
  const exe = binary(suite);
  const jobs = suite.queries
    ? suite.queries.map(q => ({ name: q.name, filter: 'profile_query', env: queryEnv(q) }))
    : listIgnored(exe).filter(t => !suite.tests || suite.tests.includes(t)).map(t => ({ name: t, filter: t, env: suite.env ?? {} }));
  for (const job of jobs) {
    const id = `${suite.test}/${job.name}`;
    if (only && !only.test(id)) continue;
    for (let round = 1; round <= repeat; round++) {
      process.stdout.write(`${id}${repeat > 1 ? ` (${round}/${repeat})` : ''} ... `);
      const t = Date.now();
      const r = spawnSync(exe, [job.filter, '--exact', '--ignored', '--nocapture', '--test-threads=1'], {
        cwd: path.join(root, 'crates', suite.package),
        env: { ...process.env, ...job.env },
        encoding: 'utf8',
        timeout,
        maxBuffer: 256 << 20,
      });
      const seconds = (Date.now() - t) / 1000;
      const out = `${r.stdout ?? ''}\n${r.stderr ?? ''}`;
      const ok = r.status === 0 && /test result: ok\. 1 passed/.test(out);
      const status = r.error?.code === 'ETIMEDOUT' ? 'timeout' : ok ? 'ok' : 'failed';
      console.log(`${status} (${seconds.toFixed(1)} s)`);
      if (status !== 'ok') {
        console.log(out.split('\n').filter(l => /panicked|error|FAILED/.test(l)).slice(0, 5).map(l => `    ${l}`).join('\n'));
      }
      const prev = run.tests[id];
      run.tests[id] = { status: prev && prev.status !== 'ok' ? prev.status : status, seconds: Math.min(seconds, prev?.seconds ?? Infinity) };
      if (status === 'ok') keepBest(run.metrics, figures(id, out));
    }
  }
}
run.finished = new Date().toISOString();

fs.mkdirSync(resultsDir, { recursive: true });
const stamp = run.started.replace(/[:.]/g, '-');
fs.writeFileSync(path.join(resultsDir, `${stamp}.json`), JSON.stringify(run, null, 2));
fs.writeFileSync(path.join(resultsDir, 'latest.json'), JSON.stringify(run, null, 2));
const baselineFile = path.join(resultsDir, 'baseline.json');
let failed = Object.values(run.tests).some(t => t.status !== 'ok');
let text = `# Performance run ${run.started}\n\n${run.commit}${run.dirty ? ' (uncommitted changes)' : ''} on ${host}: ${run.cpu}, ${run.cores} threads, ${run.memory_gb} GB\n\n`;
text += `${Object.keys(run.tests).length} tests (${Object.values(run.tests).filter(t => t.status !== 'ok').length} not ok), ${Object.keys(run.metrics).length} figures\n\n`;
if (fs.existsSync(baselineFile)) {
  const report = compare(JSON.parse(fs.readFileSync(baselineFile, 'utf8')), run, gateTime);
  text += report.text;
  failed ||= report.failed;
} else {
  text += 'No baseline on this machine yet: run again with --accept to keep this run as the baseline.\n';
}
if (accept) {
  if (Object.values(run.tests).some(t => t.status !== 'ok')) {
    text += '\nNot accepted as the baseline: some tests did not pass.\n';
  } else {
    fs.writeFileSync(baselineFile, JSON.stringify(run, null, 2));
    text += '\nAccepted as the baseline.\n';
    failed = false;
  }
}
fs.writeFileSync(path.join(resultsDir, 'report.md'), text);
console.log(`\n${text}`);
console.log(`(report: ${path.join(resultsDir, 'report.md')})`);
process.exit(failed ? 1 : 0);

// --- figures -----------------------------------------------------------

/** The figures a test printed, by name. */
function figures(id, out) {
  const found = {};
  const seen = {};
  const add = (template, i, kind, value, unit) => {
    const key = `${id} | ${template}${i > 0 ? ` [${i + 1}]` : ''}`;
    found[key] = { kind, value, unit };
  };
  for (const raw of out.split(/\r?\n/)) {
    // (libtest prints the test's name, then its output on the same line.)
    const line = raw.trim().replace(/^test \S+ \.\.\. /, '');
    if (!line || line === 'ok' || /^(running \d+ tests?|test result:|successes:|failures:)/.test(line)) continue;
    // The rule engine's counters (a Debug print of rules::stats::Stats).
    const stats = line.match(/Stats \{(.*)\}/);
    // (Durations print in whichever unit fits: one figure whatever the unit.)
    let template = line
      .replace(/Stats \{.*\}/, 'Stats {}')
      .replace(/\d+(?:\.\d+)?(?:ns|µs|us|ms|s)(?![A-Za-z/])/g, '#t').replace(/\d+(?:\.\d+)?(?:e[+-]?\d+)?/g, '#');
    seen[template] = (seen[template] ?? 0) + 1;
    if (seen[template] > 1) template += ` #${seen[template]}`;
    if (stats) {
      const body = stats[1].replace(/dense_by_rule: \{[^}]*\}/, '');
      for (const [, name, n] of body.matchAll(/(\w+): (\d+)/g)) {
        if (name.startsWith('ns_')) add(`${template} ${name}`, 0, 'time', Number(n) / 1e6, 'ms');
        else add(`${template} ${name}`, 0, 'counter', Number(n), '');
      }
      continue;
    }
    let i = 0;
    const rest = line.replace(/Stats \{.*\}/, '');
    for (const m of rest.matchAll(/(\d+(?:\.\d+)?)\s?(cells|commits|rows|requests|writes|reads)\/s\b/g)) add(template, i++, 'rate', Number(m[1]), `${m[2]}/s`);
    for (const m of rest.matchAll(/(\d+(?:\.\d+)?)\s?(bytes|KB|MB|GB|KiB|MiB|GiB)(\/cell)?\b/g)) {
      const scale = { bytes: 1, KB: 1e3, MB: 1e6, GB: 1e9, KiB: 1024, MiB: 2 ** 20, GiB: 2 ** 30 }[m[2]];
      if (m[3]) add(template, i++, 'size', Number(m[1]) * scale, 'bytes/cell');
      else add(template, i++, 'size', Number(m[1]) * scale, 'bytes');
    }
    for (const m of rest.matchAll(/(\d+(?:\.\d+)?) (ns|µs|us|ms) (?:each|per)\b/g)) {
      add(template, i++, 'time', Number(m[1]) * { ns: 1e-6, µs: 1e-3, us: 1e-3, ms: 1 }[m[2]], 'ms each');
    }
    for (const m of rest.matchAll(/(\d+(?:\.\d+)?)(ns|µs|us|ms|s)(?![A-Za-z/])/g)) {
      const scale = { ns: 1e-6, µs: 1e-3, us: 1e-3, ms: 1, s: 1000 }[m[2]];
      add(template, i++, 'time', Number(m[1]) * scale, 'ms');
    }
  }
  return found;
}

/** Keeps each figure's best value over repeated runs. */
function keepBest(into, found) {
  for (const [k, f] of Object.entries(found)) {
    const was = into[k];
    if (!was) into[k] = f;
    else if (f.kind === 'rate' ? f.value > was.value : f.value < was.value) into[k] = f;
  }
}

/** A comparison of two runs as markdown, and whether it fails. */
function compare(base, now, gateTime) {
  const rows = [];
  const missing = [];
  const added = [];
  for (const [k, b] of Object.entries(base.metrics)) {
    const n = now.metrics[k];
    const test = k.split(' | ')[0];
    if (!n) {
      if (now.tests[test]) missing.push(k);
      continue;
    }
    if (b.kind !== n.kind) continue;
    // Counters of work saved (answers found kept, sets brought up to date):
    // more of them is better, and fewer is not by itself more work.
    const reuse = b.kind === 'counter' && REUSE.test(k);
    const worse = b.kind === 'rate' || reuse ? b.value - n.value : n.value - b.value;
    const ratio = b.value === 0 ? (worse === 0 ? 0 : Math.sign(worse) * Infinity) : worse / Math.abs(b.value);
    if (Math.abs(worse) <= (FLOOR[b.unit] ?? 0)) continue;
    if (Math.abs(ratio) <= TOLERANCE[b.kind]) continue;
    const gated = (b.kind === 'counter' && !reuse) || gateTime;
    rows.push({ k, b, n, ratio, regression: ratio > 0, gated });
  }
  for (const k of Object.keys(now.metrics)) if (!base.metrics[k]) added.push(k);
  const fmt = f => (f.kind === 'time' ? `${f.value.toFixed(f.value < 10 ? 4 : 1)} ${f.unit}` : f.kind === 'size' ? `${(f.value / 2 ** 20).toFixed(1)} MiB${f.unit === 'bytes/cell' ? '/cell' : ''}` : `${Math.round(f.value * 100) / 100} ${f.unit}`);
  const pct = r => (r === Infinity ? 'new' : `${r > 0 ? '+' : ''}${(r * 100).toFixed(0)}%`);
  const table = list => list.map(r => `| ${r.gated ? '**' : ''}${pct(r.ratio)}${r.gated ? '**' : ''} | ${r.k.replace(/\|/g, '\\|')} | ${fmt(r.b)} | ${fmt(r.n)} |`).join('\n');
  const regressions = rows.filter(r => r.regression).sort((x, y) => y.ratio - x.ratio);
  const improvements = rows.filter(r => !r.regression).sort((x, y) => x.ratio - y.ratio);
  const failedRows = regressions.filter(r => r.gated);
  let text = `Against the baseline of ${base.started} (${base.commit}${base.dirty ? ', uncommitted changes' : ''}${base.label ? `, ${base.label}` : ''}):\n\n`;
  text += `${regressions.length} worse (${failedRows.length} failing: work counters${gateTime ? ', times and rates' : ''}), ${improvements.length} better, ${missing.length} gone, ${added.length} new.\n\n`;
  const head = '| change | figure | baseline | now |\n| --- | --- | --- | --- |\n';
  if (regressions.length) text += `## Worse\n\n${head}${table(regressions)}\n\n`;
  if (improvements.length) text += `## Better\n\n${head}${table(improvements)}\n\n`;
  if (missing.length) text += `## No longer printed\n\n${missing.map(k => `- ${k}`).join('\n')}\n\n`;
  if (added.length) text += `## New figures\n\n${added.slice(0, 50).map(k => `- ${k}`).join('\n')}${added.length > 50 ? `\n- ... ${added.length - 50} more` : ''}\n\n`;
  const notOk = Object.entries(now.tests).filter(([, t]) => t.status !== 'ok');
  if (notOk.length) text += `## Tests not ok\n\n${notOk.map(([k, t]) => `- ${k}: ${t.status}`).join('\n')}\n\n`;
  return { text, failed: failedRows.length > 0 || notOk.length > 0 };
}

// --- building and running ------------------------------------------------

function findCargo() {
  if (process.env.CARGO) return process.env.CARGO;
  const home = path.join(os.homedir(), '.cargo', 'bin', process.platform === 'win32' ? 'cargo.exe' : 'cargo');
  return fs.existsSync(home) ? home : 'cargo';
}

/** Builds a suite's test binary (release, aligned) and gives its path. */
function binary(suite) {
  const out = execFileSync(
    cargo,
    ['test', '--offline', '--release', '--config', ALIGNED, '-p', suite.package, '--test', suite.test, '--no-run', '--message-format=json'],
    { cwd: root, env: { ...process.env, CARGO_TARGET_DIR: targetDir }, encoding: 'utf8', maxBuffer: 256 << 20, stdio: ['ignore', 'pipe', quiet ? 'ignore' : 'inherit'] },
  );
  for (const line of out.split('\n')) {
    if (!line.startsWith('{')) continue;
    const m = JSON.parse(line);
    if (m.reason === 'compiler-artifact' && m.executable && m.target?.name === suite.test) return m.executable;
  }
  throw new Error(`no test binary for ${suite.package}/${suite.test}`);
}

function listIgnored(exe) {
  const out = execFileSync(exe, ['--list', '--ignored'], { encoding: 'utf8' });
  return out.split('\n').filter(l => l.endsWith(': test')).map(l => l.slice(0, -': test'.length).trim());
}

/** profile_query's environment for a query of local.json. */
function queryEnv(q) {
  let file = q.mdx_file;
  if (!file) {
    file = path.join(os.tmpdir(), `saltydb-perf-${q.name.replace(/[^A-Za-z0-9]/g, '_')}.mdx`);
    fs.writeFileSync(file, q.mdx);
  }
  return {
    SALTYDB_PROFILE_DIR: q.dir,
    SALTYDB_PROFILE_MDX: file,
  };
}

function git(a) {
  try {
    return execFileSync('git', a, { cwd: root, encoding: 'utf8' }).trim();
  } catch {
    return '';
  }
}
