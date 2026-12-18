<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark@2x.png">
  <img alt="SalTyDB: TM1-compatible in-memory OLAP, written in Rust" src="docs/assets/banner-light@2x.png" width="100%">
</picture>

# SalTyDB

[![Latest version](https://img.shields.io/github/v/tag/SalmTy/SalTyDb?sort=semver&include_prereleases&label=version)](https://github.com/SalmTy/SalTyDb/tags)
[![License: AGPL-3.0 or commercial](https://img.shields.io/badge/license-AGPL--3.0%20%7C%20commercial-blue)](LICENSE.txt)
[![CI](https://github.com/SalmTy/SalTyDb/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/SalmTy/SalTyDb/actions/workflows/ci.yml)

**A TM1-compatible, in-memory OLAP database, written in Rust: no feeders, consistent snapshots,
clustering, and 36× faster over a warm query workload than a leading commercial in-memory OLAP
server ([measured below](#performance)).**

Clients written for the TM1 OData v4 REST API talk to SalTyDB as they are. TM1 rules, MDX, processes
(TurboIntegrator), chores, sandboxes and security run on it unchanged, so a planning model keeps its
logic, its reports and its integrations. Underneath is a new engine: rules are evaluated without
feeders, readers never wait for writers, every change is durable before it is acknowledged, and a
database can span a cluster.

## Download

Prebuilt servers for Windows and Linux (x64) are on the
[Releases page](https://github.com/SalmTy/SalTyDb/releases/latest): no Rust toolchain and no
Docker needed. Each archive holds the server, an example configuration and the documentation,
with its SHA-256 in a `.sha256` file beside it.

```powershell
# Windows
Get-FileHash saltydb-<version>-windows-x64.zip -Algorithm SHA256   # compare with the .sha256 file
Expand-Archive saltydb-<version>-windows-x64.zip -DestinationPath .
cd saltydb-<version>-windows-x64
.\bin\saltydb.exe --config config\saltydb.example.json
```

```bash
# Linux
sha256sum -c saltydb-<version>-linux-x64.tar.gz.sha256
tar -xzf saltydb-<version>-linux-x64.tar.gz
cd saltydb-<version>-linux-x64
bin/saltydb --config config/saltydb.example.json
```

The example configuration serves on `http://127.0.0.1:8080`.

The Windows server is not yet code-signed, so SmartScreen may name an unknown publisher the first
time it runs; unblock the archive (its Properties, or `Unblock-File`) before unpacking. Setting up
a server for use, as a service, with TLS and backups, is in
[installation](docs/installation.md). `tools/release.ps1` builds releases; it is not needed to
install one.

### Building from source

```bash
cargo build --release
target/release/saltydb --config config/saltydb.example.json
cargo test --workspace
```

## Performance

Measured against a leading commercial in-memory OLAP server (the reference server), whose rules
work out which cells can be non-zero through a fed sparsity engine (feeders written beside the
rules), on the same machine and the same synthetic planning model: 15 cubes, about 5 million stored cells, a general
ledger fed by sales, payroll and depreciation rules, and KPIs computed over the ledger. Every
query shape was generated from each cube's dimensions and run three times on each server,
alternating.

| 171 requests (147 MDX queries, 14 long axes, 10 metadata reads) | Reference server | SalTyDB | |
| --- | --- | --- | --- |
| First run, every request | 46.7 s | 11.3 s | **4.1× faster** |
| Warm (best of two more runs) | 33.1 s | 0.9 s | **36× faster**; faster on 170 of 171 requests |
| Writing an input cell | 14–24 ms | 3–4 ms | **5× faster** |
| Sales total read right after that write (through rules) | 2.1–2.2 s | 10–29 ms | **75–210× faster** |
| KPI total read right after that write (rules over the ledger) | 1.4 s | 29–37 ms | **38–49× faster** |
| Memory after the run (private bytes) | 2,913 MB | 980 MB | **66% less** |
| Peak working set | 2,614 MB | 1,077 MB | **59% less** |

Measured 2026-12-04 on an Intel Core i7-10750H (6 cores, 32 GB), Windows 11. Where the answers
differ, the reference server is the one that is off: totals over rule cells that its feeders do
not reach (1,791 cells of one payroll query), and sums taken in another order (the 16th
significant digit). SalTyDB is still behind on the first read of five of the 171 shapes, long
grids of rule-calculated measures (the slowest: 2.0 s there against 2.8 s here), and ahead on
every one of them warm.

Other server activities on the same two servers and the same model (both warm; everything
written was put back):

| Activity | Reference server | SalTyDB | |
| --- | --- | --- | --- |
| Start to the first answer | 20 s | 2.8 s | **7× faster** |
| Writing 1,000 cells in one request | 0.36–0.39 s | 25–29 ms | **13–16× faster** |
| Writing 10,000 cells in one request | 3.7–3.9 s | 93–97 ms | **40× faster** |
| Sales, ledger and KPI totals read after those 10,000 cells changed | 4.4–4.6 s | 0.60–0.93 s | **5–7× faster** |
| A process looping a million times | 0.41–0.43 s | 0.11 s | **4× faster** |
| A process doing 200,000 string operations | 0.20 s | 0.09 s | **2.1–2.3× faster** |
| A process reading cells one at a time | 0.90–0.93 s | 0.67–0.68 s | **1.3–1.4× faster** |
| A process reading and writing cells one at a time | 0.57–0.62 s | 0.27–0.29 s | **2.1× faster** |
| The same totals read in a sandbox after a write in it | 4.8 s | 1.2 s | **4× faster** |
| Creating a dimension of 20,000 elements | 1.6–1.7 s | 87–95 ms | **17–19× faster** |
| The totals read after an element was added to a dimension in use | 4.5–4.6 s | 0.71–0.87 s | **5–6× faster** |
| The totals read after a cube's rules were saved again unchanged (SalTyDB sees the same rules and keeps its totals) | 4.3 s | 3.6–4.3 ms | **1,000–1,200× faster** |
| Eight sessions reading those totals, nobody writing | 9–11 reads/s | 1,940–1,980 reads/s | **180–220× more** |
| The same eight beside a session writing a cell 50 times: median read | 1.2–1.6 s | 10–11 ms | **130–150× faster** |

Measured 2026-12-17, each figure twice (the readers three times). The reference server's start
time is the one its own log gives for its last start.

On a second, generated stress model (measured 2026-11; ragged hierarchies 7 levels deep, elements under 12 parents,
weights from 1e-12 to 1e9, billions of rule-derived cells, a cube where every cell is calculated):

| 148 requests | Reference server | SalTyDB | |
| --- | --- | --- | --- |
| First run | 245.8 s | 29.9 s | **8.2× faster** |
| Best of two more runs | 21.1 s | 1.1 s | **19× faster** |

At scale, on one laptop (4 dimensions, random cells; memory counts everything the cells take,
filters included):

| | 10M cells | 100M cells | 1B cells |
| --- | --- | --- | --- |
| Memory | 6.7 bytes/cell | 5.8 bytes/cell | 6.1 bytes/cell |
| Load | 3.1M cells/s | 2.7M cells/s | 2.0M cells/s |
| Slice over the whole cube, warm | 0.08 ms | 0.11 ms | 0.09 ms |
| Checkpoint | 0.2 s | 0.9 s | 7.3 s |
| Reopen | 0.02 s | 0.1 s (mapped) | 0.7 s |

Why it is faster:

* **No feeders.** The rule engine works out which cells can be non-zero from the rules
  themselves (sparsity algebra over sorted candidate sets), evaluates whole grids in parallel
  kernels, finds closed forms for consolidations and keeps computed totals up to date as cells
  change, instead of recomputing them on each request.
* **Columnar, sorted storage.** A cube's cells live in sorted runs with zone maps, skip-scans and a
  store-wide key filter, merged in tiers in the background; checkpoints write each run once and
  reopen by mapping the files.
* **Reads first.** Queries read consistent snapshots without locks; under saturation, query work
  is scheduled ahead of writes.
* **Profile-guided builds.** Releases are built from a profile recorded on the engine's own
  workloads (16% faster than a plain build).

Every figure above comes from tests in this repository or from the measurement tools beside it;
timings are wall-clock on a 6-core laptop and vary by 25–30% from run to run. The performance
baseline (`tools/perf`) re-runs 74 measurement tests, tracks 1,837 figures and fails a change
that does more than 10% more work on any of its 561 work counters.

## TM1 and SalTyDB

### No bundles to sign in

On TM1 Server 11, federated sign-in through a corporate identity provider goes through Cognos
Analytics security (CAM). On TM1 Server 12 (Planning Analytics Engine) it goes through Planning
Analytics Workspace, which needs a license of its own. Either way, further products have to be
licensed, installed and run beside the database before it fits the way your organization
already authenticates people.

SalTyDB authenticates on its own, with nothing in between:

| | |
| --- | --- |
| **Application to application** | Application tokens (`Authorization: Bearer sdb_...`), each signing in as the user it was made for, created and revoked in the audit log |
| **Basic** | TM1-style users and groups, Argon2-hashed passwords, lockout after failed logins |
| **Federated** | OAuth 2.0 / OpenID Connect bearer tokens from Okta, Microsoft Entra ID, Keycloak, Auth0 or any standards-compliant provider, groups mapped from the token's claims |
| **Mixed** | Any of the above at once |

Any client that speaks the REST API (Excel add-ins, reporting tools, your own scripts) connects
directly.

### Scales out, not only up

A TM1 Server 11 model runs in one server process on one machine. It scales up, not out: a
model cannot be spread across machines, and the server does not place its data or its threads
by NUMA node, so a single socket is where it runs best and a second socket adds little.

SalTyDB is built to spread out:

| | |
| --- | --- |
| **Shards per socket** | On a multi-socket server, each shard lives on one NUMA node: its threads pinned to that node's cores, its memory local to them |
| **Shards across machines** | A database's cubes are spread over a cluster, each shard replicated by Raft consensus over failure domains (racks, zones) |
| **Mixed hardware** | Commodity machines and large multi-socket servers in one cluster; `saltydb.Rebalance` evens shards out by cells, `saltydb.MoveToShard` moves a cube while it stays readable |
| **Read scaling** | Followers serve reads once they have applied what their node saw committed (read-your-writes) |
| **Grow and shrink online** | Nodes join and leave a running cluster (`saltydb.AddNode`, `saltydb.RemoveNode`) |

(NUMA placement and clusters are tested on one machine and in containers; throughput on separate
multi-socket machines is still to be measured.)

## Beyond TM1

Extensions available to every client, on top of the compatible API:

| | |
| --- | --- |
| **Feederless rules** | No `FEEDERS`, no unfed cells, no over-feeding: every total is the sum of its leaves, always. Models that leaned on feeders are listed by `saltydb.RuleWarnings`. |
| **Consistent snapshots** | Readers never wait and never block writers; a query sees one point in time. A process locks only the cubes it writes; model changes run beside it. |
| **Clustering and sharding** | Raft-replicated shards with replicas across failure domains, reads from followers (read-your-writes), nodes joining and leaving a running cluster, online cube moves (`saltydb.MoveToShard`) and rebalancing (`saltydb.Rebalance`). |
| **Many databases, one server** | Isolated databases behind one port, and cross-database MDX: `FROM [Plan].[Sales]`, `[Actuals].[GL].(...)` in a formula. |
| **OData 4.01 batches** | `$batch` with atomicity groups, `dependsOn` and `$` references (multi-request transactions); consecutive reads run in parallel. |
| **Sandboxes as layers** | A sandbox is a layer of changed cells over live data, never a copy of the cube; sandboxes can be shared and copied between users (`saltydb.Share`, `saltydb.CopyTo`). |
| **Online backups** | `saltydb.Backup` or a schedule: taken while the server runs, every file checksummed and verified before it is kept; `saltydb --verify-backup` checks one again. |
| **Modern security** | OAuth 2.0 / OpenID Connect, Argon2 password hashes, signed session tokens, absolute session lifetimes, current-password checks, TLS 1.3-only mode, mutual TLS between cluster nodes. |
| **Sealed secrets** | Data-source passwords, configuration secrets and TLS private keys sealed with a server key kept apart from the data (on Windows, protected by the operating system for the machine): the data folder, its log, checkpoints and backups hold no password. |
| **Process extensions** | `CubeSliceCopy` rolls a slice of a cube forward (one year or version into another, with clearing, adding and a factor) in the engine, committing as it goes, where the usual way is an export file read back by a second process; `ProcessCommit` commits part of a run and goes on; `AsyncExecuteProcess` starts processes side by side, each on its own thread and transaction, `JoinAsyncExecuteProcess` waits for them and `AsyncExecuteProcessResult` reads how each ended; arrays of numbers and texts (`ArrayCreateN`, `ArrayPushS`, ...). See [docs/processes.md](docs/processes.md#extensions). |
| **MDX additions** | Set subtraction (`a - b`), `LinkMember`, `Format`, `MID`, rounding and number functions, comparisons as values, `ESCAPEMDX...`, strict member names. |
| **Operations** | One JSON configuration file, Linux and Windows builds, a container image, Windows service and systemd support, fault reports kept on disk and sent by email or webhook, a process debugger for administrators. |

The full list, with every deliberate difference, is in
[docs/tm1-compatibility.md](docs/tm1-compatibility.md).

## Built for data integrity

A planning database holds the numbers a business closes its books on. SalTyDB is tested like it:

| | |
| --- | --- |
| **2597 tests** | across the storage engine, the calculation engine, MDX, processes and the server, about 90,000 lines of integration tests beside the unit tests in the code |
| **4,880 REST contract steps** | 49 blackbox scenarios replayed request by request against a fresh server, each with an exact expected status and body; 41 of them (4,604 steps) have expectations recorded from the reference server, not from SalTyDB |
| **16 comparison models** | whole synthetic models built the same on the reference server and here, their answers compared one by one: a planning model, a generated stress model, a supply chain, a loan book of cohorts, a hotel's nights and bookings, a subscription business, an electricity network settled meter by meter, an insurer's claims reserved by development triangles, three built around the rules of a ledger and its cash-flow metrics, and five around asset, lease, reconciliation and tax rules. Each audit pass adds a new one |
| **Crash and recovery** | torn log tails, failed writes after the cells went in, checkpoints interrupted half way, damaged files, recovery from the log and from checkpoints, verified backups taken under concurrent writes |
| **Adversarial suites** | malformed and hostile inputs, corrupted storage, isolation between databases and users, concurrency races, pathological MDX, rules and processes, on a single server and on clusters |
| **Cluster chaos** | a three-node cluster in containers under random faults (a leader cut off from its peers, nodes killed, frozen, dropping packets, taken off the network, two at once, rolling restarts) while clients write and read; it checks that no acknowledged write is lost, no increment is counted twice, no read comes from the past and every node agrees at the end |
| **Exact arithmetic** | totals summed with compensated summation (equal and opposite amounts cancel exactly); kept totals checked against totals summed afresh over random runs from 0.001 to 1e15 |
| **Accuracy before speed** | where the two servers disagree, the answer is worked out by hand from the cells, the rules and the hierarchy, and taken from neither server |

Every change is written to a CRC-framed write-ahead log before it is acknowledged, and
checkpoints are written beside the data they replace, never over it.

## Migrating from TM1

**SalTyDB Migrate**, available under a commercial license, takes an existing TM1 model across and
proves it arrived intact:

* **The migration tool** copies a running TM1 server's model over its REST API: users and
  groups, dimensions and hierarchies, cubes and their data (or the data straight from the
  server's cube files, far faster), rules, subsets, views, processes, chores and security.
* **A cell-by-cell comparison** runs the same queries against both servers afterwards and tells
  differences TM1 owes to missing feeders apart from real ones; rules that leaned on feeders are
  listed to be rewritten.
* **A migration assessment**: one page on what a model will need, made from a scratch copy,
  without writing anything to the source.
* **The setup wizard** installs and secures the server, migrates one or many databases, plans
  sharding from the machines it will run on (sockets, cores, memory, failure domains), writes a
  cluster's configurations and certificates, and registers the service.
* **The reference test infrastructure**: the probe that replays the blackbox scenarios against a
  TM1 server, the generators of the 41 scenarios recorded from it, and the tools that sample both
  servers side by side, to validate SalTyDB against your own models and your own TM1 version.

To ask about it, or for help migrating a model, contact Tyler Salminen through
https://github.com/tylersalminen.

## Repository

| Path | Contents |
| --- | --- |
| `crates/saltydb-store` | Cell storage: a cube's cells in sorted runs, their merges and run files, cell values |
| `crates/saltydb-core` | Engine: dimensions, cubes, consolidation, rules, MDX, stored processes and chores, transactions, write-ahead log, checkpoints |
| `crates/saltydb-ti` | Processes: the process language's interpreter, data sources (text, views, subsets, ODBC), chores' runs, the debugger |
| `crates/saltydb-server` | HTTP server, OData/TM1 REST API, multi-database routing, clustering, blackbox tests |
| `crates/saltydb-train` | The workloads a profile-guided build is trained with (`saltydb-train`) |
| `config/` | Example configuration |
| `docs/` | User documentation ([start here](docs/README.md)) |
| `docs/assets/` | Logo, icons, README banners and social preview images ([about them](docs/assets/README.md)) |
| `tools/release.ps1` | The release: checks, tests, profile-guided builds, and a package per target (packed by `tools/package.ps1`) |
| `tools/perf/` | The performance baseline: runs the measurement tests and compares them with the last accepted run |
| `tools/docker/` | Container configurations and the cluster-in-containers and chaos test harnesses |

All third-party dependencies carry permissive licenses (MIT, Apache-2.0, BSD, ISC, Zlib and Unicode-3.0: the list in `deny.toml`), checked with `cargo deny check` where cargo-deny is installed. A package carries their license texts and copyright notices in `THIRD-PARTY-NOTICES.txt` (written by `tools/notices.mjs`).

## License

SalTyDB is free software: you can redistribute it and modify it under the terms of the GNU
Affero General Public License, version 3, as published by the Free Software Foundation
([LICENSE.txt](LICENSE.txt)). It is distributed in the hope that it will be useful, but
without any warranty; without even the implied warranty of merchantability or fitness for a
particular purpose. See the license for details.

The same code is offered under a commercial license, for uses the GNU Affero General Public
License does not suit: see [COMMERCIAL-LICENSE.md](COMMERCIAL-LICENSE.md). Contributions are
taken on the terms in [CONTRIBUTING.md](CONTRIBUTING.md), which keep both licenses possible.

## Notices

Copyright (c) 2026 Tyler Salminen.

IBM, TM1, Planning Analytics, Planning Analytics Workspace, Cognos and Cognos Analytics are
trademarks or registered trademarks of International Business Machines Corporation, registered
in many jurisdictions. SalTyDB is an independent product: it is not affiliated with, endorsed by
or sponsored by IBM, and the names are used only to say what SalTyDB is compatible with and how
it differs. Statements about TM1 describe TM1 Server 11 (Planning Analytics Local) and, where named,
TM1 Server 12 (Planning Analytics Engine), as documented and as observed by the author; check
them against your own version and license. Performance comparisons name no product: they were measured by the
author on one machine and one synthetic model, and other models and machines will differ.

Additional term under section 7(e) of the GNU Affero General Public License: the license does
not grant rights to use the name SalTyDB, or the names of its authors, as trademarks or to
endorse or promote other products, beyond saying truthfully where a work comes from.
