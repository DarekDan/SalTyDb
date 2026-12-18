// Docker for the cluster tests. The scripts run when a Docker engine
// answers and say so and leave when none does: nothing here starts an
// engine (starting Docker Desktop from a script has left it unable to start
// the next time), so a run needs no one at the keyboard either way. The
// three-node cluster is brought up when it is not there.
import { execFileSync, spawnSync } from 'node:child_process';
import { closeSync, mkdirSync, openSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

/// The exit status of a script that did not run because no Docker engine
/// answers: neither passed (0) nor failed (1), so what runs the scripts
/// unattended can tell the three apart and go on.
export const SKIPPED = 77;

const compose = fileURLToPath(new URL('./compose.yaml', import.meta.url));
const run = (program, args, timeout = 60000) => spawnSync(program, args, { encoding: 'utf8', timeout, stdio: ['ignore', 'pipe', 'pipe'] });

/// Whether a Docker engine answers, and what was said when it does not.
export function engine() {
  const info = run('docker', ['info', '--format', '{{.ServerVersion}}'], 30000);
  if (info.status === 0) return { answers: true };
  const said = info.error?.code === 'ENOENT' ? 'docker is not installed, or not on the PATH'
    : info.error?.code === 'ETIMEDOUT' ? 'docker info gave no answer in 30s'
    : (info.stderr || info.stdout || String(info.error ?? '')).trim().split('\n').pop().slice(0, 160);
  return { answers: false, said };
}

/// Returns when a Docker engine answers. When none does the script ends
/// here with one line: skipped (status 77), or, where the run must not be
/// passed over (`required`: the CI job), failed (status 1).
export function ensureDocker({ required = false } = {}) {
  const { answers, said } = engine();
  if (answers) return;
  console.log(`${required ? 'FAILED' : 'SKIPPED'}: no Docker engine answers (${said}); the cluster tests ${required ? 'cannot run' : `did not run (exit status ${SKIPPED}): start Docker and run again`}`);
  process.exit(required ? 1 : SKIPPED);
}

/// Makes sure the three nodes of compose.yaml are running, building the
/// image when it is missing (`build`: always, to pick up source changes).
/// The image is built profile-guided, as a release is, so the tests run
/// what ships; `plain`: without the profile (a third of the build).
export function ensureCluster({ build = false, plain = false, required = false } = {}) {
  ensureDocker({ required });
  const running = run('docker', ['ps', '--filter', 'name=saltydb-cluster-node', '--format', '{{.Names}}']).stdout.split('\n').filter(Boolean).length;
  if (running === 3 && !build) return;
  console.log(build ? 'building the image and starting the cluster' : 'starting the cluster');
  // A new build starts from empty data: what another build wrote may be
  // something this one cannot go on from (a build that broke the cluster
  // left it broken for every run after, however sound their own build).
  if (build) removeCluster();
  const args = ['compose', '-f', compose, 'up', '-d'];
  if (build) args.push('--build');
  execFileSync('docker', args, { stdio: ['ignore', 'ignore', 'inherit'], timeout: 60 * 60000, env: { ...process.env, SALTYDB_PGO: plain ? '0' : (process.env.SALTYDB_PGO ?? '1') } });
}

/// Removes the cluster and its data.
export function removeCluster() {
  run('docker', ['compose', '-f', compose, 'down', '-v'], 120000);
}

/// Writes what the nodes logged, and the state of their containers, into
/// `folder` (one file a node): what a failed run leaves to be read, which
/// an unattended run cannot ask anyone to fetch.
export function saveLogs(folder) {
  mkdirSync(folder, { recursive: true });
  for (const n of ['a', 'b', 'c']) capture('docker', ['logs', '--timestamps', `saltydb-cluster-node-${n}-1`], join(folder, `node-${n}.log`), 120000);
  const ps = run('docker', ['compose', '-f', compose, 'ps', '--all'], 60000);
  writeFileSync(join(folder, 'containers.txt'), `${ps.stdout ?? ''}${ps.stderr ?? ''}`);
  console.log(`the nodes' logs are in ${folder}`);
}

/// Writes what a program prints, both streams as they come, into `file`,
/// however much it is: a node's log runs to many megabytes, and what is
/// read into memory is cut off at one (the end of a run, where a failure
/// is, went missing).
export function capture(program, args, file, timeout = 60000) {
  const fd = openSync(file, 'w');
  try {
    return spawnSync(program, args, { timeout, stdio: ['ignore', fd, fd] }).status;
  } finally {
    closeSync(fd);
  }
}

/// The scripts' own options, taken out of the arguments: `--name` (there
/// or not) and `--name value`.
export function options(argv = process.argv) {
  const flag = name => { const i = argv.indexOf(name); if (i < 0) return false; argv.splice(i, 1); return true; };
  const value = name => { const i = argv.indexOf(name); if (i < 0) return null; const [, v] = argv.splice(i, 2); if (v === undefined) throw new Error(`${name} needs a value`); return v; };
  return { build: flag('--build'), down: flag('--down'), plain: flag('--plain'), required: flag('--require-docker'), logs: value('--logs') };
}
