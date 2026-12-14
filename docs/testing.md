# Testing

```bash
cargo test --workspace
```

## Profiles for the builds

Releases and images are built profile-guided (docs/installation.md). No profile is kept in
the repository: every such build records its own, from the sources it is building, by running
the training program `crates/saltydb-train` just before. So a profile cannot be out of date;
what could go stale is the program. The workspace's tests therefore run its workloads at a
small size (`cargo test -p saltydb-train`, a few seconds): a change to the engine that breaks
one is found by the tests, and by the release pipeline at its test step, not at its training
run.

| Pipeline | Profile |
| --- | --- |
| `cargo test --workspace` | runs the training workloads small (no profile is used: test builds are not guided) |
| `tools\release.ps1` | records one per target and builds with it (`-NoPgo`: plain) |
| `docker build` of the `Dockerfile`, `tools/docker/compose.yaml` | records one and builds with it (`--build-arg PGO=0`, `SALTYDB_PGO=0`: plain) |
| `tools/docker/cluster-test.mjs --build`, `cluster-chaos.mjs --build` | the same image, so the cluster tests run what ships (`--plain`: without, a third of the build) |

To see what a profile is worth on a machine, build `saltydb-train` plainly and guided and
run both: it prints what each workload took.

## Unit and engine tests

`crates/saltydb-core` has unit tests next to the code and integration tests in
`crates/saltydb-core/tests/` covering consolidation (both evaluation strategies), log replay,
checkpoint plus log tail recovery, torn log tails, transaction atomicity, element purges,
multi-database isolation and concurrent writers.

## Linux

The workspace builds and passes its tests on Linux (Ubuntu 24.04 under WSL 2). The script
`tools/linux/test.sh` clones the checkout into the Linux filesystem and runs the build and the
tests there:

```bash
wsl.exe -d Ubuntu-24.04 -- bash tools/linux/test.sh
```

Linux builds need `build-essential` and a Rust toolchain (TLS is rustls: no OpenSSL).

Releases are cut on Windows. The CI's Linux job checks the release pipeline's Linux paths on
every push: `pwsh tools/release.ps1 -DryRun -BinDir target/debug` packages the server its
tests built, verifies the archive, starts the packaged server and checksums it; nothing is
built in release mode, tagged, pushed or published.

## Work counters

`crates/saltydb-core/tests/work_counters.rs` runs a few small rule models (below every size
at which work is shared out to other threads) and checks the rule engine's work counters
(cells read, consolidations, sets listed, stored cells scanned) against
`crates/saltydb-core/tests/data/work_counters.json`: a figure that moves by more than a tenth,
either way, fails the test in every run, CI included. After a change that moves one on purpose,
look at what moved and write the new figures with
`SALTYDB_ACCEPT_COUNTERS=1 cargo test -p saltydb-core --test work_counters`. The baseline
of `tools/perf` covers the large measurements and the timings on one machine.

## REST blackbox suite

The scenarios whose expectations come from the reference server (marked `"oracle"`, or
described as captured from it) are generated, recorded and checked against it by tooling kept
outside this repository: the generators named below (`tools/...`) and the reference probe
(`oracle_probe`). Here they run as they are recorded, against SalTyDB alone.

`crates/saltydb-server/tests/blackbox/*.json` holds TM1 REST scenarios. Each is a list of HTTP
requests run in order against a fresh server, each with an exact expected status and body.
These expectations are a contract: if one changes, client compatibility has changed.

```json
{ "description": "...",
  "databases": ["Plan", "Actuals"],
  "steps": [
    { "name": "create dimension", "method": "POST", "path": "/api/v1/Dimensions",
      "body": { "Name": "Region" },
      "expect": { "status": 201, "body": { "...": "..." } } },
    { "restart": true } ] }
```

* `databases` is optional (default: one database, `SalTyDB`).
* `headers` adds request headers (`Content-Type: application/json` is added for JSON bodies).
* `expect.headers` checks response headers by name; values may use placeholders.
* `capture` stores a response header in a variable (`{"job": "header:Location"}`); later
  `path`s and bodies can use `{{job}}`.
* `poll: true` repeats the request while it answers `202` (for `_async` results).
* `capture` can also read a body property (`{"cs": "body:ID"}`), e.g. a cellset id. When
  blessing, captured values in responses are written back as `{{cs}}`, and expectations are
  compared with the captured values substituted, so random ids never end up in expectations.
* `application/http` responses (`_async` results) are compared as `{"status", "headers", "body"}`,
  keeping only the `content-type`, `etag` and `location` headers.
* `{ "restart": true }` restarts the server to check durability.
* A step without `expect.body` checks only the status.
* Expected bodies may use placeholders: `"$etag"` (any entity tag), `"$timestamp"` (any
  ISO-8601 UTC timestamp) and `"$any"`. Object key order is ignored.
* `"saltydbOnly": true` marks a step the reference probe skips (documented deviations).
* `SALTYDB_BLESS=1` fills in missing bodies from actual responses (existing ones are kept);
  `SALTYDB_REBLESS=1` regenerates all of them. Volatile values become placeholders
  automatically. Validate regenerated expectations with the reference probe before committing.
* Every scenario file is a test of its own, on one node (`one_node::s15_processes`) and on a
  cluster (`on_a_cluster::s15_processes`): `cargo test -p saltydb-server --test blackbox s15_`
  runs both of one scenario, and a failure names its scenario. They run one at a time (each
  starts servers of several shards and times its steps). `SALTYDB_BLACKBOX=15_` still limits a
  run to the scenarios whose file names start with the prefix. A scenario that needs something
  the machine lacks (an ODBC data source) says `NOT RUN`.

## Clusters

`tests/cluster.rs` runs clusters in one process (real peer connections, consensus groups and
HTTP servers): routed writes, MDX pushdown, remote cell reads, transaction limits, catch-up
of a restarted node, and leader failover (the leader of the catalog and a shard is stopped;
writes and reads continue on the other nodes and the old leader rejoins).
The `on_a_cluster` tests replay the whole blackbox suite through the non-bootstrap node
of a two-node cluster; expected outputs are the same as on a single node.

### A cluster in containers

What one process cannot show (a real network between the nodes, processes that die, a node
that goes silent) runs against three nodes in Docker containers, built from the repository's
`Dockerfile` (Linux):

```bash
node tools/docker/cluster-test.mjs --build --down
```

The script runs when a Docker engine answers (`docker info`), and starts the three containers
when they are not there (`tools/docker/daemon.mjs`). It starts no engine. When none answers it
prints one line and ends with exit status 77, skipped (neither 0, passed, nor 1, a step
failed), so whatever runs it unattended can go on; `--require-docker` makes that a failure
(status 1), for where the tests must not be passed over. Nothing in a run asks for input and
every wait has an end: a call to Docker that gives no answer in two minutes fails its step.
`--logs folder` writes each node's log and the state of the containers into the folder when
a step failed. `--build` rebuilds the image first, which a change to the sources
needs, and starts the cluster from empty data (the data another build left may be something
the new one cannot go on from: a build that stalled its groups left every later run failing,
whatever its own build, until the data was removed); `--down` removes the containers and
their data at the end. Without the flags the cluster is left running for the next run. The
nodes speak plain TCP to each other on a network of their own (`Cluster.AllowUnencrypted` in
`tools/docker/node-*.json`, which a cluster between machines needs to start without
`Cluster.Tls`).

The nodes answer on `localhost:18081` to `18083` and run with the default sync mode. The
script builds a small model, then, writing and reading through the nodes that are left and
checking afterwards that all three agree on every cell:

| Step | What it shows | Measured |
| --- | --- | --- |
| Writes through every node, read from every node; MDX | routing and replication over the network | single-cell writes: median 8 to 9 ms |
| A node killed (`docker kill`), then the node that started the catalog, then the node leading the most groups | the others go on without a failed write; the node catches up when started | slowest request 0.04 to 5 s |
| The leading node taken off the network (nothing closes its connections) | no request waits on it for long | slowest request 3.6 to 3.7 s |
| The leading node drops every packet, connections left open (`tc netem loss 100%`) | the same, with a true black hole | slowest request 3.6 to 4.6 s |
| 50 ms of delay on one node; 20% packet loss on one node | no failed write | slowest request 0.2 to 0.4 s; 0.04 to 2 s |
| `docker stop` (the termination signal) | the server stops in order, exit code 0 | 0.5 s |
| All three stopped and started | the data is there | agree 0.1 to 0.2 s after the start |

Which node leads what comes from `POST saltydb.ClusterStatus`. The containers share this
machine's processors and disk: the script measures behaviour under failure, not throughput on
separate machines.

The script also runs a process that owns cubes for longer than the ownership lease (other
nodes' writers are held throughout), and kills a node while its process owns cubes (the
cubes are free again within the lease).

Every push and pull request runs both scripts on the CI runner's Docker engine (the job
`image` of `.github/workflows/ci.yml`): the image is built once, plain, with its layers kept
between runs, then `cluster-test.mjs` and two minutes of `cluster-chaos.mjs` on seed 1 (every
fault once) run against three containers of it, with `--require-docker`. A failed run uploads
the scripts' output and the nodes' logs as the artifact `cluster-logs`.
`node --test tools/docker/daemon.test.mjs` checks what the scripts do without an engine; it
needs none. `node --test tools/docker/image.test.mjs` reads the `Dockerfile`, without an engine
too: the image a plain build gives runs the server as the user `saltydb`, the network tools of
these tests are in their stage (`nettest`) alone, and no program of the image runs as its owner.
The job `image` checks the same on the image it has built.

### Random faults with invariants

`tools/docker/cluster-chaos.mjs [--build] [--down] [--logs folder] [--require-docker] [seconds] [seed] [fault]` keeps six clients writing,
incrementing and reading through all three nodes while faults are applied at random: a node
killed, a node frozen (`docker pause`: its connections stay open and nothing answers), a node
dropping every packet, a node taken off the network, two nodes killed at once (no majority),
delay with jitter, every node restarted in turn, and the leading node cut off from its peers
while its clients still reach it. It checks what must hold whatever happens:

* a write that was acknowledged is never lost, and an acknowledged increment is counted;
* no increment is counted twice (the counter ends between the acknowledged increments and
  those plus the ones whose outcome the client never learned);
* a read through any node never returns a value older than what was acknowledged two seconds
  before the read began, and never a value that was not written;
* no request through a healthy node hangs;
* when the faults are over, all nodes agree on every cell.

Three-minute runs make about 30,000 requests; five runs on different seeds (about 160,000
requests) ended without a violation. Requests through healthy nodes during a fault are mostly
answered within 1 to 3 s, with single requests of up to 7 s. While two of three nodes are down, writes wait for the majority to
return (up to the 10 s a request looks for a leader).

The script also asks every node for its running requests (`Threads`) twice a second and
reports, at the end, which requests ran for three seconds or more and what each was waiting
for. What it shows for the stalls of a few seconds: the request waits for a new leader of its
shard. That led to the two causes of slow failover, both fixed (see
[sharding](design/sharding.md#consensus-and-failover)): election timeouts that put the
earliest election 1.2 to 1.6 s after a leader's loss, and nodes that, once they had failed to
reach a node, did not try it again for seconds, so that a node coming back called elections
of its own and unseated the healthy leaders. Over 24 leader kills the time to a new leader
went from 3.5 s at the median (1.4 to 4.2 s) to 1.6 s (0.9 to 2.3 s), the kill included.

### What these tests found

| Found | Before | Now |
| --- | --- | --- |
| A request forwarded to a leader that went silent waited for the peer read timeout | over 60 s observed (600 s by the code) | connections between nodes notice a silent peer in three seconds (`watch_peer`); a connection attempt gives up after one; a node that failed is left alone for a second |
| A request forwarded to a leader that is frozen (it still acknowledges packets) waited until it thawed | 8.9 s in the test, the length of the freeze | a forwarded request is given up as soon as this node's own member of the group knows another leader: 1 s |
| **A leader cut off from its peers answered reads from the past** for as long as it was cut off, while the others elected a new leader and went on | stale reads, answered in 2 ms | a leader serves reads only while a majority acknowledged it within the last 300 ms (less than the election timeout); the cut-off node answers `503` |
| **A cube owned by a process on a node that died stayed owned for 300 s**: every writer of it waited 60 s and was refused | 300 s | the lease is 15 s and renewed by the owner while its transaction lives (`Engine.LockLeaseSeconds`): 12 to 14 s in the test |
| A write sent to a leader that failed before answering was sent again to the next leader: an increment could be applied twice, and a value written again could replace one written and acknowledged since (by the code; not observed) | resent | not resent: the client gets `503` saying the change was sent and not confirmed. A request that never reached the node is still sent on |
| Consensus messages to a node that stopped answering parked a thread each for the read timeout | 86 threads parked for the length of a freeze | a consensus message waits as long as its sender does |
| Errors of the cluster (no leader, no majority) were `500` with a doubled prefix | `500` | `503` with the reason |
| A reply to a consensus message that came later than its deadline marked the node as unreachable for a second (introduced with the fix for silent nodes, found the same day): heartbeats to a healthy node were then dropped | a 10 s stall in three runs of three | only a broken connection marks a node unreachable |
| Nothing said what a slow request was waiting for | | `Threads` shows it: `State` `Wait`, `WaitTime`, and `Info` such as "waiting 2.1s for the leader of SalTyDB/shard 2 (Execute)" |

## Timing

Every blackbox run times each step (including polling) and writes
`target/blackbox-timings.json`: per-step durations, the ten slowest steps, and totals for MDX
steps (`ExecuteMDX`, `Cellsets`, `MemberSets`) separately, because MDX exercises most of the
engine. A one-line summary is printed (`cargo test -p saltydb-server --test blackbox --
--nocapture`). Timings from debug builds are only meaningful relative to each other; run
`cargo test --release` for representative numbers. The reference probe records TM1's time per step
(`tm1_micros`) in its report for comparison.

## Client MDX corpus

`tests/blackbox/08_mdx_client.json` covers the MDX a reporting client generates: view grids (axes, crossjoin groups, `NON EMPTY`/`NonEmpty`, drills, sorts, query-scoped sets,
`DIMENSION PROPERTIES`, paging), calculated-member operations (aggregation, statistics, ranks,
differences, percentages, cube joins), subset editor and input select expressions, excel
export and hand-written page MDX. `tools/mdx-client/generate.mjs` builds the scenario (a
planning-style model plus about 170 queries) and keeps existing expectations by step name.

The scenario is marked `"oracle": "reference"`: its expectations are captured from the reference server, never from
SalTyDB. To (re)capture them, run:

In oracle scenarios errors compare by code, member unique names without caret paths, and a
step may carry `"knownGap": "<reason>"` for a documented difference (reported, and failing once
it passes).

## Client REST scenario

`tests/blackbox/34_client_rest.json` covers what a reporting client sends besides MDX text: the OData options they shape responses with, the compact
format, cellset pages and partitions, element sub-lists and parents, subsets and views as the
client saves them, process runs with their error logs, cell traces, hierarchy editing actions,
sandboxes, JSON batches and asynchronous requests, plus MDX shapes the MDX scenario leaves out
(string functions on names, the `Descendants` flags). `tools/mdx-client/rest.mjs` builds it
(a small invented planning model and 172 steps); like the MDX scenario it is an oracle
scenario, captured with `ORACLE_BLESS=34_client_rest.json`.

`tests/blackbox/35_sandbox_sharing.json` (`tools/security/sandboxes.mjs`) covers sandboxes
between users: private to their owner, shared, copied, published and merged. TM1 has no
sharing or copying over REST, so its expectations are SalTyDB's own. The core test
`sandboxes_layer_cells_over_the_base` covers the layer itself: rules and consolidations over
it, base changes showing through, recovery from the log and from a checkpoint.

`rest_cellset_times` (`--test streaming`, ignored) measures the client's response forms on a
1M-cell grid: named, without metadata, compact, partitions, and through a sandbox.

## Rules scenario

`tests/blackbox/09_rules.json` (generated by `tools/rules/generate.mjs`, expectations captured
from TM1) covers rule qualifiers, `STET`/`CONTINUE`, `DB`, string rules, consolidations over
rule leaves, cache invalidation and write protection. The rules carry complete `FEEDERS` so TM1
computes full consolidations; SalTyDB ignores them. `tests/rules.rs` checks feeder-less
consolidations against brute-force leaf sums and measures sparse consolidation time.

## Spreading grid scenario

`tests/blackbox/13_spreading_grid.json` (generated by `tools/spreading/grid.mjs`, expectations
captured from the reference server) writes directional spreading commands and holds into a 4 x 5 cellset grid
with consolidated rows and columns, reading the whole grid after every command. It also covers
`LS` and `RP` with reference cells, including a reference in a second cube.

## Security scenario

`tests/blackbox/12_security.json` (generated by `tools/security/generate.mjs`, expectations
captured from the reference server) creates users and groups, logs in as them with Basic authentication and
checks cube and element security. A scenario with a `security` object runs its databases
with that configuration; steps without their own `Authorization` header are sent as the
administrator (`admin`, empty password). TM1 keeps users, groups and control cubes, so the
scenario deletes them at the start and the end.

## Private objects scenario

`tests/blackbox/14_private.json` (generated by `tools/security/private.mjs`, expectations captured
from TM1) creates private views and subsets as two users and checks visibility, name clashes with
public objects and MDX resolution.

## Processes scenario

`tests/blackbox/15_processes.json` (generated by `tools/processes/generate.mjs`, expectations
captured from the reference server) covers the process REST API and the language:
* compile errors and their messages;
* statuses, error logs, and every commit/rollback permutation of top-level and called processes;
* deferred dimension changes;
* file, view and subset data sources;
* the function groups.

Processes report their results by writing strings into a results cube that later steps read,
because files they write stay on each server's own disk. File data sources are written by an
earlier process with `ASCIIOutput`. `crates/saltydb-core/tests/processes.rs` tests the same
semantics against the engine directly.

## Chores scenario

`tests/blackbox/16_chores.json` (generated by `tools/processes/chores.mjs`, expectations captured
from TM1) covers chore definitions, tasks and parameters, and what happens to later tasks and
written data when a task errors, quits, rejects or rolls back. The scheduler and the debugging API
are tested in `crates/saltydb-server/tests/chores.rs` (wall-clock schedules and TM1's stepping
quirks do not fit a captured scenario).

## Process security scenario

`tests/blackbox/17_process_security.json` (generated by `tools/processes/security.mjs`,
expectations captured from the reference server) covers which processes users outside `ADMIN` see and run with
and without `}ProcessSecurity`, what their runs may change (`HasSecurityAccess`), and changes they
may not make; chore security and element security set by processes.

`tests/blackbox/18_cell_security.json` (generated by `tools/security/cellsecurity.mjs`, expectations
captured from the reference server) covers reads, writes and cell properties under `}CellSecurity_<cube>`, and
`tests/blackbox/19_security_overlay.json` (`tools/security/overlay.mjs`) security overlays.
`tests/blackbox/20_locks.json` (`tools/security/locks.mjs`) covers object locks (`tm1.Lock` /
`tm1.Unlock`) and the `RESERVE` / `LOCK` levels.
`tests/blackbox/22_odbc.json` (`tools/processes/odbc.mjs`) covers ODBC data sources and the ODBC
process functions on the `dBASE Files` DSN that the Microsoft Access Database Engine installs on
Windows; it is skipped where that DSN does not exist. The core test `odbc_sources` also writes
and reads a table when `SALTYDB_ODBC_CONN` holds a connection string, e.g.
`Driver=SQLite3;Database={dir}/t.db` on Linux (packages `unixodbc`, `libsqliteodbc`).
`tests/blackbox/26_client_properties.json` (`tools/security/clientprops.mjs`) covers `}ClientProperties`.
`tests/blackbox/25_hierarchy_properties.json` (`tools/dimensions/hierarchy_properties.mjs`) covers `}HierarchyProperties`, `Levels` and `DefaultMember`.
`tests/blackbox/24_dimension_sort.json` (`tools/dimensions/sort.mjs`) covers dimension sorting from `}DimensionProperties`.
`tests/blackbox/23_hierarchy_patch.json` (`tools/dimensions/hierarchy_patch.mjs`) covers `PATCH` on hierarchies.
`tests/blackbox/21_reservations.json` (`tools/security/reservations.mjs`) covers data
reservations: the `CubeDataReservation*` process functions and `DATARESERVATIONMODE`.

## Shapes from production models

`crates/saltydb-core/tests/shapes.rs` (queries) and `tests/rule_shapes.rs` (rules) hold shapes
that reporting clients and large planning models produce, rebuilt on made-up models: sets named
in `WITH` and slicers picked out of them, calculated members layered by solve order, spacer
members, subsets, alternate hierarchies, long explicit member lists under `NON EMPTY`; rule
areas with unquoted qualifiers and element sets, wrapped statements, cells read at computed
coordinates and through attribute cubes, text rules, figures over the leaves of a
consolidation. Each test works out what must come back from single cell reads or from the
stored inputs.

`tests/local_cases.rs` runs query (`.mdx`) and rule (`.rux`) files kept outside the repository.
It keeps nothing from them: it makes up the model each file needs from what the file itself
mentions (cubes, dimensions, hierarchies, elements, subsets, attributes), fills it with random
numbers, and reports what does not parse, compile or evaluate, and how long reads take.

```bash
SALTYDB_LOCAL_MDX=/path/to/queries SALTYDB_LOCAL_RULES=/path/to/rules \
  cargo test --release -p saltydb-core --test local_cases -- --ignored --nocapture
```

`SALTYDB_LOCAL_CELLS` sets the cells written per cube and `SALTYDB_LOCAL_LEAVES` the made-up
leaves added to every dimension. Elements the files do not qualify are placed by guesswork, so
some rule statements fail to compile there for reasons the real model does not have (an element
found in two dimensions, for one); the summary groups the messages.

## Load test

`crates/saltydb-server/tests/load.rs` runs these against one server or a two-node cluster:
* writers updating cells;
* readers running consolidating MDX over a rule (Sales = Units × Price, read through `DB`);
* concurrent process runs incrementing one counter;
* model changes alongside.

When it ends:
* totals must equal what the writers wrote;
* the counter must equal the successful runs (no lost increments);
* every reader cellset must be consistent (Sales = Units × Price per product).

`load_smoke` (2 seconds) runs with the test suite. The full run is ignored and configured by
environment variables:

```bash
SALTYDB_LOAD_SECONDS=30 SALTYDB_LOAD_WRITERS=8 SALTYDB_LOAD_READERS=8 SALTYDB_LOAD_PROCESSES=4 \
  SALTYDB_LOAD_PRELOAD=20000 SALTYDB_LOAD_CHURN=1 SALTYDB_LOAD_CLUSTER=0 \
  cargo test --release -p saltydb-server --test load -- --ignored --nocapture
```

It prints operations per second and p50/p99/max latency per kind of operation, and writes
`target/load/report.json`.

Measured on the development machine (10 seconds, defaults):

| | Single node | Two-node cluster |
| --- | --- | --- |
| Cell writes (20 cells each) | ~5,700/s, p50 1.3 ms | ~3,400/s, p50 2.2 ms |
| Process runs | ~4,200/s, p50 0.9 ms | ~2,000/s, p50 1.9 ms |
| Consolidating queries | ~130/s, p50 60 ms | ~72/s, p50 115 ms |

With only writers (4 writers), the cluster sustains about 6,500 consensus writes per second
(p50 1.1 ms, p99 1.6 ms).

Queries read snapshots, so writers never wait for them. A query's grid is computed as one slice,
and cached slices are brought up to date from the cells changed since (0.45 ms for this query
after a write, against 17 ms from scratch). With `Server.ReadPriority` (the default), writes run
only on the cores reads leave free (21 client threads share 6 cores here). `crates/saltydb-core/tests/slices.rs` checks
incremental slices against brute-force sums.

`crates/saltydb-core/tests/query_perf.rs` (ignored) measures that cold query alone, through a
snapshot with writes piling up, and with concurrent readers and a writer.

### Benchmarks against the reference server

The same workload runs against another server with `SALTYDB_LOAD_URL` (its REST root),
`SALTYDB_LOAD_AUTH` (an `Authorization` header; each client thread keeps one session) and
`SALTYDB_LOAD_RESET=1` (delete the test's objects there first). Checks are reported but only
enforced for SalTyDB.

```bash
SALTYDB_LOAD_URL=http://localhost:12398/api/v1 SALTYDB_LOAD_AUTH="Basic YWRtaW46" SALTYDB_LOAD_RESET=1 \
  cargo test --release -p saltydb-server --test load load -- --ignored --exact --nocapture
```

## Reference probe

The reference probe replays the blackbox scenarios against a reference server (any server that
answers the same REST API) and compares statuses, bodies and error codes; it records the
expectations of the oracle scenarios. It is kept outside this repository with the rest of the
reference-server tooling. Current status: every runnable step matches (see
[tm1-compatibility.md](tm1-compatibility.md)).

## Block paths against the interpreter

The MDX engine reads grids in blocks where it can and finds the non-empty tuples of large
grids from the stored cells. Two query options switch these off, for tests that compare the
results: `MdxOptions::cell_by_cell` (every cell through the interpreter) and
`MdxOptions::dense_non_empty` (`NON EMPTY` by reading the whole grid).
`calculated_members_in_blocks_equal_the_interpreter` and
`sparse_non_empty_equals_the_full_grid` (`tests/mdx.rs`) run each query both ways and compare
axes and every property of every cell.

## Random inputs

`crates/saltydb-core/tests/random_inputs.rs` gives the parsers and the readers of files what
nobody would write: queries, rule texts and process code changed at random, word by word and
sign by sign (taken out, doubled, exchanged, replaced, written some thousand times over), and
databases with a log, a checkpoint or the catalog changed at random, byte by byte. Each must be
answered with a result or an error (one that is not within two minutes fails the test, which
names it; the test also says which input took longest); a query or a rule text
that still parses is run against a small model. The same is done to `$filter` expressions and
to a consensus log's folder in the server crate (`filters_changed_at_random_are_parsed_or_refused`,
`a_log_of_damaged_files_opens_or_is_refused`). The changes come from fixed seeds
(`saltydb_core::garbled`, `garbled_text`): every run tries the same inputs, and a failure names
the one it failed on. `SALTYDB_RANDOM_INPUTS=20` tries twenty times as many, for a long run
after a change to a parser or a file format.

## Miri

The code that is `unsafe` without calling the system (the pool's scoped tasks in `par.rs`, the
striped lock in `striped.rs`, the buffers of `mapped.rs`, the router's pointer in
`rules/remote.rs`) is run under Miri, which checks every access it makes for undefined
behaviour: `tools/miri.ps1` (it needs the nightly toolchain with the `miri` component:
`rustup toolchain install nightly --component miri,rust-src`; on Windows it runs them in a
Linux container, since Miri does not run the system calls of the locks of Windows). It runs the unit tests of
those modules alone; Miri runs no system calls of files mapped, and is some hundred times
slower than a build, so the rest of the suite is not for it. Run it after a change to one of
those modules.

## Measurements in CI

`.github/workflows/measurements.yml` runs every ignored test once a week (and on demand) in a
release build: the measurements, the store's kernel measurements and the compression speed,
which nothing else runs on a schedule. Their timings on a shared runner mean nothing; that they
run to the end does. Tests that need private inputs return at once without them; `probe_oracle`
(a reference server) and `load` (a long load test) are left out.

## Environment variables

Read by the programs themselves (every other setting is in the configuration file):

| Variable | Read by | Effect |
| --- | --- | --- |
| `SALTYDB_CONFIG` | the server | The configuration file's path ([configuration](configuration.md)) |
| `SALTYDB_NO_SIMD` | the engine | Turns the AVX2 unpacking of stored runs off |
| `SALTYDB_RULE_TRACE`, `SALTYDB_RULE_CHAIN`, `SALTYDB_CACHE_REPORT` | the engine | Diagnostic output, to the event log or standard error; also switched as loggers ([rules](rules.md)) |

Read by tests and measurements only (none changes what a server does):

| Variables | Test | Meaning |
| --- | --- | --- |
| `SALTYDB_BLACKBOX`, `SALTYDB_BLESS`, `SALTYDB_REBLESS` | `blackbox` | A scenario prefix to run; record or re-record expectations |
| `SALTYDB_ACCEPT_COUNTERS` | `work_counters` | `1`: write the work counters measured as the figures kept |
| `SALTYDB_RANDOM_INPUTS` | `random_inputs` | How many times the usual number of inputs to try (1) |
| `SALTYDB_LOAD_SECONDS`, `_WRITERS`, `_READERS`, `_PROCESSES`, `_CLUSTER`, `_NODES`, `_SPREAD`, `_PRELOAD`, `_CHURN`, `_URL`, `_AUTH`, `_RESET` | `load` | The load test's shape and target (see Load test above) |
| `SALTYDB_LOAD_REPLICAS`, `SALTYDB_LOAD_FOLLOWER_READS` | `load` | Replicas per shard of the load test's cluster; `0` turns reads from followers off |
| `SALTYDB_LOCAL_MDX`, `_RULES`, `_LEAVES`, `_CELLS`, `_STATS`, `_UNSETTLED` | `local_cases` | Private model files to check, and what to print about them |
| `SALTYDB_NO_RULE_INDEX` | `rule_shapes` | Measures rules of many statements without their index |
| `SALTYDB_LARGE_CELLS`, `_MIX_CELLS`, `_ORDER_CELLS`, `_MDX_CELLS`, `_RULE_CELLS`, `_WRITE_CELLS`, `_ZONE_CELLS`, `_WRITE_SECONDS`, `_ROLL_ACCOUNTS`, `_ROLL_PERIODS`, `_PLAN_PRODUCTS`, `_MERGED`, `_NO_RULES`, `_ONE_THREAD` | `query_perf` | Sizes and variants of the engine measurements (`tools/perf/suites.json` sets them) |
| `SALTYDB_BULK_THREADS`, `_BULK_BATCHES`, `_DIM_ELEMENTS` | `bulk_write` | Sizes of the bulk-write measurements |
| `SALTYDB_SECURED_ELEMENTS` | `security_scale` | Elements of the secured dimension |
| `SALTYDB_PROFILE_DIR`, `_MDX`, `_SEPARATE`, `_KERNEL_MIN`, `_KERNEL_PARALLEL` | `profile_query` | A data directory and a query to profile, and the kernels' thresholds |
| `SALTYDB_LOG_DIR` | `log_stats` | A log directory to summarize |
| `SALTYDB_ODBC_CONN` | `processes` | An ODBC connection string for the round trip (skipped without) |
| `SALTYDB_PGO` | `tools/docker` | `0`: the cluster image without the profile-guided build |
| `SALTYDB_LINUX_DIR` | `tools/linux/test.sh` | Where the Linux run keeps its clone |
