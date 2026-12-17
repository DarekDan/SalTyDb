# Sharding architecture (design)

Status: S1 (single machine), S2 (multiple machines) and S3 (openraft consensus for the catalog
and every shard, leader routing, failover, snapshots and log compaction) are implemented.
Rule edges are weighed by the reads observed across nodes, and replicas are spread over failure
domains. User-facing docs:
[storage-and-recovery.md](../storage-and-recovery.md), [configuration.md](../configuration.md).

## Goals (from the spec)

* Horizontal scaling and load balancing across machines.
* Implicit NUMA allocation within a machine.
* Cubes are not split across shards; groups of cubes that depend on each other through rules
  stay together where possible. Shards have memory limits, and real models usually have a
  central reporting cube that makes everything one dependency component, so placement is
  best-effort: cut the dependency graph where the fewest cell reads/writes cross the cut.
* Fast failover with a consensus mechanism.
* CBOR for inter-shard traffic (e.g. leaf cell updates).

## Core idea: one abstraction at two scales

A **shard** is the unit of data ownership: a set of whole cubes of one database, with

* its own **log** (the replication and recovery log for those cubes' cells),
* its own **executor**: a worker pool that applies the shard's cell writes and materializes
  cellsets (`ExecuteMDX`) of its cubes, when executors are pinned (REST cell reads and views read
  on the request thread),
* a **replica set** (leader + followers) and a **home**: a NUMA node on some server node.

The same abstraction serves both scales:

| Deployment | Shards map to | Replication |
| --- | --- | --- |
| One machine, one NUMA node | 1 shard (today's behavior) | none (group of 1) |
| One machine, N NUMA nodes | shards spread over NUMA nodes | none, or replicas on other NUMA nodes |
| Cluster of machines | shards spread over machines, then NUMA nodes within them | replicas on other machines |

### Implicit NUMA allocation

Each shard's executor threads are pinned to the CPUs of the shard's NUMA node. Writes are
applied on those threads, so the operating system's first-touch policy (Windows and Linux both
allocate pages on the node of the touching thread) places the write buffer on that node. Runs are
built by threads that are not pinned (merge workers, filter rebuilds, relayout, widening), scans
run on scoped threads, and run files are paged in by whoever reads them first: after the first
merge most of a cube's memory is placed by unpinned threads. No custom allocator is needed. Topology comes from the OS
(`GetNumaHighestNodeNumber` / `GetNumaNodeProcessorMaskEx` on Windows, `/sys/devices/system/node`
on Linux). Unknown topology falls back to one node.

## Data model split: catalog vs. shards

| Part | Contents | Replicated to | Log |
| --- | --- | --- | --- |
| **Catalog** (per database) | dimensions, hierarchies, attributes, cube definitions, shard map, cluster membership | every node | catalog log (consensus group spanning the voter nodes) |
| **Shard** | cell data of its cubes | its replica set | shard log (one consensus group per shard) |

Dimensions are needed everywhere (every node must parse MDX, resolve elements and
consolidate), and they are small compared with cell data, so they are fully replicated.
Cell writes record the catalog version they were validated against; a shard applies a catalog
change (for example an element deletion that purges cells) at a well-defined point in its own
log, so replay is deterministic.

Today's single database log becomes: catalog log + one log per shard. Checkpoints are taken
per shard (and for the catalog), which also makes shard snapshots the unit of transfer when a
shard moves or a new replica catches up.

## Placement

Inputs per database:
* each cube's **weight**: estimated memory (stored cells × bytes per cell + index overhead),
  updated from live statistics;
* a **dependency graph** between cubes: an edge per rule `DB()`/cross-cube reference (from the
  rules engine), weighted by how many cell reads cross it (static estimate first, then
  observed counts); later also process (TI) data flows;
* **capacities**: memory limit per shard and per NUMA node / machine.

Algorithm (best effort, deterministic; `POST /saltydb.Rebalance {"Apply": bool}`, admin,
returns the moves and carries them out as cube moves when applied):
1. Split the graph into connected components. Weights are stored cells, counted at each
   cube's shard leader; edges are the literal `DB()` references of compiling rules.
2. Components that fit in one shard (1.25x the average load) stay whole; heaviest first, each
   goes to the shard that already holds most of it among those it fits on, else the least
   loaded one.
3. Components too big for a shard are placed cube by cube, heaviest first, each where load
   plus cut edges cost least (its current shard preferred); then single-cube moves that lower
   imbalance plus cut are applied until none is left (a few passes).
4. Edges are weighed by traffic: every cell the rules of one cube read from a cube led by
   another node is counted for the pair (on the node that evaluated the rule; the node that
   plans uses what it saw). An edge weighs 1 per rule reference plus the order of magnitude of
   those reads, and observed reads make an edge where rules name the cube only at run time.
5. Replicas are spread over failure domains (`FailureDomain` per node): a shard's replicas are
   its owner and the next nodes, those of a domain the shard is not in yet first.

Rebalancing moves whole cubes between shards (`POST Cubes('c')/saltydb.MoveToShard
{"Shard": n}`, admin). The cube stays readable throughout; writers wait (the mover owns the
cube at the leader of its shard, as a read-modify-write does) and then write to the new shard:

1. A staging cube `Moving_~<cube>` is created on the target shard, and the cube's cells are
   copied into it in pages of 100K through the target shard's own log, so every replica of
   that shard gets them in order.
2. `MoveCube` goes through the catalog, and is the move: on every node the cube takes the
   staging cube's shard and cells (one store from here on; no cells on a node that does not
   hold the shard, where the cube is an empty shell, as a remote cube is). The record names
   the position of the target shard's log the copy ends at, and a node that holds that shard
   applies the record once it has applied the shard's log that far: the catalog and a shard's
   log reach a node apart, and the cube is never there with a part of its cells. No entry of
   the shard's log up to the copy's end waits for the record in turn (each was taken before
   the record was asked for).
3. The mover keeps the cube until the leader of its old shard has the record too (until then
   that leader would take writes for the cube), then deletes the staging cube.

Until the record of step 2 the cube is on its old shard, whole; from it, on its new shard,
whole. A move that stops anywhere (its node stopped, its hold on the cube lost) has moved the
cube or has not; what it leaves is a staging cube, hidden by its name, which the next move of
the cube clears. An answer to the record that does not come (a timeout) is not a refusal: the
record is asked for again, which changes nothing where it is made already, for up to five
minutes; a mover that has to give up without knowing leaves the staging cube (the record needs
it if it is made yet) and its hold on the cube.

The mover's hold is a lease (`LockLeaseSeconds`) kept by a thread of its own every third of
its length, by a call that fails once the cube is not the mover's (the lease lapsed, or the
shard has another leader, which knows no owner); a move whose cube is not kept stops before
its switch. A leader that takes ownership of a cube waits for the writes it has already taken
for the cube and not applied yet.

A cube's definition records the move that last brought it to its shard: the staging cube (name
and creation time), the shard, and the position of the shard's log the copy ends at. A node
that follows the catalog record by record does not need it. A node that is behind and takes an
image of the catalog in place of the records it missed does: for a cube moved in what it
missed, the cells it holds are those of the shard the cube left. Such a cube starts from what
the node has applied of the copy (in the staging cube, if the node has it), and as the node
applies the shard's log from where it was, the copy's records are written to the cube, and
what the log holds for the cube itself up to the copy's end (an earlier stay of the cube on
that shard) is left out.

A write that was waiting on the old shard's leader when the cube moved, or that is applied
after the cube left, is refused as moved and sent again where the cube is (for up to five
seconds, while this node's catalog catches up). A cube of tens of GB copies at the shard log's
load rate (minutes); its writers wait that long (`LockWaitSeconds` bounds them).

Splitting a single cube is deliberately **not** supported at first (the spec prefers whole
cubes). The shard-id abstraction leaves room to add "cube partitions by dimension" later for
cubes that exceed one machine.

## Request flow

* **Writes** (`tm1.Update`, `UpdateCells`, ...) are routed to the leader of the shard owning the
  cube and committed through the shard log. A transaction touching cubes in several shards
  (rare: batch atomicity groups) uses two-phase commit coordinated through the catalog leader.
* **Model changes** go through the catalog log; every node applies them. A node learns of one made
  through another at the next entry or heartbeat (100 ms): a request that names what it does not
  know, or names as new what it still holds, is answered again once its catalog has come as far
  as the leader's, where that has brought a change. The answers retried so are a `404`, a query
  that fails, a `400` naming an element, member, subset or sandbox it could not find (an edge to
  an element made a moment before through another node, a subset or view naming one), and a `400`
  or `409` saying a name already exists (a view, process, chore, dimension, subset or other object
  made again right after it was deleted through another node). The status sent is the one the
  final answer carries; nothing on the wire tells a retried answer apart. A process or
  chore run that failed is never answered again, whatever it said: it may have committed or
  written files before it failed.
* **MDX** runs where the data is: `ExecuteMDX` is pushed down to the node owning the queried
  cube (its shard executor materializes the cellset next to the cells); the cellset id encodes
  its owner so `Cellsets('id')` routes there. Cross-shard cell reads (rules `DB()`,
  cross-database queries) use a batched CBOR cell-fetch call with a per-query cache, so a query
  fetches each remote region once rather than cell by cell.
* **Reads** are served by a node's own replica of the shard once it has applied every write that
  node has seen committed (the writes it forwarded, and what leaders answered it: an answer of
  another node carries the log positions of the shards it was read of; a two-phase commit it ran
  gives the position of its commit on each shard, or, when a commit got no answer, the node keeps a
  note of the transaction (on every node, a replica of the shard there or not): its next read of the
  shard sends the commit to the shard's leader again and is answered once it is made, from the
  replica or the leader, and none is answered while it cannot be made (the leader's own copy had the
  transaction only once its resolver finished it, seconds later); the node's resolver sends it again
  each second too, and the note goes once a commit sent again is made or the node's replica applies
  the transaction's end, so notes are kept no longer than the shard takes to make the commit); for 2 s
  after such a commit its reads of those shards go to the leaders all the same, which spares the
  replica the wait and is not what keeps them current) and everything its leader had committed as of the leader's
  last message to it (a replica out of touch for over a second, such as one just restarted,
  serves none). So a client that keeps talking to one node reads its own writes and never goes
  back in time, and a replica is at most one heartbeat (100 ms) behind the leader; a read
  arriving before the replica caught up waits up to 500 ms, then goes to the leader (which alone
  answers it: another replica may be behind what the asking node saw). `FollowerReads: false` sends
  every read to the leader.
  Where a query's reads are served is decided once per shard for the whole query, so a cellset
  never mixes the replica's state with the leader's.
  A leader serves reads under a **lease**: only while a majority of its group acknowledged it
  within the last 300 ms. The others may elect another leader no sooner than 500 ms after they
  last heard from this one (twice `Cluster.ElectionTimeoutMs`; the lease is three fifths of it),
  so no other node can have been elected in that time. A leader cut off from the others still takes
  itself for the leader; without the lease it would answer from the past while they go on.
  The lease is counted from when the request was sent that a majority last acknowledged, and its
  age is worked out as each read is served: a leader whose consensus task is held up for longer
  than the lease (a machine starved of CPU) finds the acknowledgement old and serves no read until
  a majority has acknowledged it again. (The age was worked out when the consensus task published
  its state: held up, the task left the last, fresh-looking age standing, and the leader could
  answer reads from before writes the others had committed under a new leader.)
  Known limit: the lease rests on clocks. A process or VM paused between the moment a read finds
  the lease good and the moment it is answered, for longer than what was left of the lease,
  answers from before what a new leader committed meanwhile. Confirming leadership with a majority
  before each read would close this at up to a heartbeat (about 100 ms) a read; it is not done, so
  that leader reads stay fast. A leader that a majority has not acknowledged for the longest
  election timeout (twice `Cluster.ElectionTimeoutMs`) takes no new writes either until one has
  (the writes it has in its log may still commit).
  A leader just elected serves reads once it has applied the first entry of its term, and with it
  everything committed before. Both are waited for up to 600 ms; then the read fails (`503`).
* **Increments** (`CellIncrementN`) are their own operation: the value is added where the write
  lands, so concurrent increments from any node are never lost, and a process takes no cube lock
  for one. Other read-modify-write patterns in processes (read a cell, write it back) take the
  cube's ownership at the leader of its shard (`Synchronized('cube')`, or the first write of
  the cube): the leader holds every other writer of the cube off until the owner commits, the
  owner's writes carry its id so they pass, and a node that locked a cube first waits for its
  replica to apply what the leader had applied at the grant, so its reads are current. An
  ownership held by another node lapses after `LockLeaseSeconds`. It is not replicated: a node
  newly elected leader of a shard, before it grants an ownership or takes a write in its term,
  asks every other node which cubes of the shard it knows to be owned (the old leader, if it is
  up, what it granted; every node, what its own transactions own there) and takes them up for
  what is left of their leases, so the next writer waits for the owner as it did at the old
  leader. This is done as soon as the node leads; a grant, a write or a cube given up
  that comes first waits for it.
  An owner gives its cube up at the shard's leader only, so a node that led the shard before
  may still have the ownership in its copy: with what it knows owned, each node tells which of
  its transactions have ended (for two leases), and the new leader takes none of those up and
  lets go of the ones its own copy has. Only a transaction's own node tells that it has ended,
  in a list of its own: an ownership told with no time left may be of a transaction that lives
  on. A transaction that took a cube on the node that led
  the shard, and ends when another node leads it, gives the cube up at that node. (A leader
  that held the cube of an ended transaction kept every writer of the cube waiting for the
  rest of the lease.)
  A node that does not answer within 2 s, or that the new leader could not reach a moment
  before, is not waited for: what its transactions own lapses then, as it does when such a node
  is cut off from the leader for longer than a lease.

## Consensus and failover

* Catalog: one Raft group per cluster (3 or 5 voters; other nodes are learners).
* Shards: one Raft group per shard (replication factor configurable, default 3 in a cluster,
  1 on a single machine). The shard log *is* the Raft log.
* Leader failure: a follower that has not heard from its leader for 0.75 to 1 s stands for
  election (twice `Cluster.ElectionTimeoutMs`, during which it would refuse another candidate
  too, plus a wait of its own drawn between one and two times that value), and a majority
  elects it in one round trip. A round that fails (two candidates at once, or a candidate whose
  log is an entry behind) is followed by the next after the same wait. Measured in
  containers: a new leader 0.9 to 2.3 s after a leader is killed, 1.6 s at the median, the
  kill itself included; it was 1.4 to 4.2 s (median 3.5 s) with timeouts of 400 to 800 ms.
  Routing follows the catalog's leader hints, clients retry transparently on the server side.
* A node that comes back must hear from its leaders at once: a node left without word for
  an election timeout stands for election itself, with a higher term, and unseats every
  healthy leader. Other nodes therefore never skip a node they failed to reach: they try it
  with a short timeout (100 ms instead of a second), and replication to it is tried again
  every 150 ms. A restarted node is caught up 0.4 s after it starts and no leader changes.
  (Before, a node that had failed was left alone for a second, renewed by every failed
  attempt: a node that came back heard nothing for 1.3 to 2.7 s, called elections in every
  group, and the cluster was without leaders for a second or more, three seconds after the
  node had started.)
  A request forwarded to a leader is given up when this node's own member of the group learns
  of another leader, or the connection notices a silent peer (three seconds). A read is then
  sent to the new leader. A change is not: the old leader may have applied it, so the client
  is told (`503`: sent and not confirmed) and decides. This stays so by design. Sending the
  change again safely needs a new leader to recognize a change already applied: every change
  would carry an id of its request, and every replica would keep the ids of the changes it
  applied as part of its replicated state (in the shard's log records, checkpoints, snapshots
  and catalog images, and dropped by the entries' times, as pieces of large commands are), so
  that every leader to come answers a change sent again from that table. That is a stored
  format of its own on every node and a lookup on every write, for a case the client is told
  about and can settle: most changes set cells to values, and sending one of those again is
  safe; an increment or a process that is not is for the client to look at first.
* Cube ownership (a process's cubes, `Synchronized`) held for a transaction on another node
  is a lease of `Engine.LockLeaseSeconds` (15) that the owning node renews several times per
  lease while the transaction lives: a node that dies frees its cubes within the lease.
  Ownership lives in the leader's memory; a new leader takes it up from the other nodes
  before it grants one or takes a write (see above).
* Recommended implementation: the `openraft` crate (MIT/Apache-2.0), with our own log storage
  (the existing CRC-framed CBOR segments) and network layer.

## Inter-node protocol

A dedicated peer port speaking length-prefixed CBOR frames over TLS (`Cluster.Tls`, both sides
showing a certificate; required when a node is on another machine, unless
`Cluster.AllowUnencrypted` lets the nodes speak plain TCP) or, on one machine, plain TCP: Raft
messages, cell fetch / cell update batches, snapshot streaming, forwarded REST requests and
cellset routing. JSON REST stays the client-facing API. A frame is decoded from the connection
as it arrives (never read into a buffer first), and a message larger than 1 MiB is written onto
the connection as it is encoded, its length counted by encoding it once before. A query's
result goes as its columns (`mdx::Cells`), and cells' places as one block of ids with a width.
Nodes of different versions do not talk to each other: a cluster is upgraded all at once.

## S2 implementation notes

* Peer protocol: length-prefixed CBOR frames over TCP, shared-secret handshake, pooled
  connections. Messages: `Execute` (transaction on the catalog or a shard owner), `ReadCells`,
  `ExecuteMdx` (pushdown), lock and two-phase-commit messages, and the Raft messages of each
  consensus group (the catalog is a Raft group of its own; transactions over several shards
  commit by two-phase commit). See the `Msg` enum in `server/src/cluster/mod.rs`.
* The engine routes in `Database::execute` through the `Remote` trait; MDX reads foreign cubes
  through `CellSource`. A grid's cells are read from another node in batches; a rule batch that
  reads cubes led elsewhere (`DB()`) is evaluated once with those cells reading as empty while
  their addresses are collected, fetched in one round trip per cube, then evaluated for real
  (a grid of 200 rule cells over a remote cube: 200 round trips to at most 4). Which cells of a
  cube led elsewhere are non-zero is not known here, so a rule reading such a cube enumerates
  the area it reads within the query's region, and the slice cache is not used for it (its
  changes do not show in the versions).
* Placement of new cubes counts cubes per shard on the catalog node (cell statistics of
  remote shards come with S4 rebalancing).

## S3 implementation notes

* One openraft group per database for the catalog (all nodes vote) and one per shard
  (`Cluster.Replicas` copies). Raft messages travel over the peer protocol (`Append`, `Vote`,
  `PreVote`, `TransferLeader`, and `Snapshot` for the pieces of a snapshot). A leader that a
  change of members leaves out hands the group to the member with the most of its log
  (`TransferLeader`) before it steps down, so the group is not without a leader for an election
  timeout.
* The database is the state machine: group entry `i` becomes record `i` of the catalog or
  shard log, so applied state, checkpoints and recovery are unchanged. A rejected transaction
  is recorded as an empty record on every replica (deterministic outcome).
* Shard entries carry the catalog position they were validated against and the creation time
  of every cube they write. A replica waits for its catalog to reach that position and drops
  writes to cubes that were deleted or re-created since (they would have been purged), so all
  replicas converge; the shard record is tagged with the catalog position at apply time,
  which is where recovery replays it.
* Leaders prepare transactions (placement of new cubes, validation) before proposing them.
  A shard's leader checks a write of its cubes against their rules on the data the rules
  read: where those rules read a cube that another node leads (through `DB`, directly or
  through other cubes' rules, or attributes rules give), those reads are sent to that node, as
  a query's are; this node's copy of such a cube may be empty or behind. Rules that read only
  cubes this node serves, and cubes without rules, are checked here alone.
  Callers follow `NotLeader` hints and wait out elections; writes without a quorum fail after
  15 seconds.
* Snapshots: catalog image (dimensions and cube definitions) or a shard's cells, built once the group's
  log has grown by `SnapshotAfterLogMb` and by the size of the last snapshot (or every
  `SnapshotEveryEntries`, if set); installing one replaces that state, restarts the database log after
  the snapshot index and writes a checkpoint. Cubes that survive a catalog snapshot keep their
  cells (cells of deleted elements are purged). A shard snapshot carries the catalog position it
  was taken at and is installed once the replica's catalog has reached it (a cube move waiting
  for that shard's copy is let through: the snapshot holds the copy). The consensus log is
  purged up to an installed snapshot only once the install is durable, so a node stopped during
  one starts where its database is and is sent the snapshot again.
* Membership changes. The nodes and the shard placement are catalog state
  (`SetClusterMembership`, seeded from the configuration at first start), so every node, a
  joining one included, learns every address and where each shard lives. `POST
  /saltydb.AddNode {"Id","Address"}` (admin, any node): the new node, started with a
  configuration naming the existing nodes and itself last, joins the catalog group, fills
  shards below the replica count and takes replicas over from the fullest nodes until it
  holds about as many as the others; each group change adds it as a learner first and makes
  it a voter once it has caught up, so quorums hold throughout. `POST /saltydb.RemoveNode
  {"Id"}`: the shards the node held get another replica first, then it leaves every group
  (a leaving leader is still addressed until the change commits) and its process can stop.
  A node that gave a shard up keeps a stale copy that no read is served from; its member of
  the shard's group is shut down once the group has committed the change and the catalog
  places the shard elsewhere (a follower voted out, which hears nothing from the group once
  its leader has the new members, a few election timeouts after the joint members commit;
  left running, it kept calling elections). It takes no consensus message for the group after
  that, calls no elections, and is no leader hint (requests for the shard through that node go
  to the group's new leader), and starts again from its log if the shard is placed back on it.
  A follower voted out that never learns the change committed (cut off while it was made, or
  its leader moved on to the final members without telling it) learns it from the catalog,
  which every node follows: while the catalog places the shard elsewhere, the node asks the
  members the catalog names for the group's members as they applied them (`GroupVoters`, once
  every few election timeouts), and shuts its member down once one of them has members that
  leave it out (members that still count it, the joint ones on the way, keep it running: its
  vote may be needed). A removed node's member of the catalog's group is shut down the same
  way once the catalog's members leave the node out (its process is meant to stop; left
  running, it called elections and its own term rose). A removed node still answering requests
  serves its catalog as it was when it left. Known limit: a node that missed a change adding a
  node takes no connection from the node added until its catalog has the change, so it catches
  up only while another node leads the catalog. A
  node that does not lead a group never takes itself for the leader from an old vote, nor a
  node the group's committed members leave out. Consensus groups a node is newly placed in
  start when their leader first writes to them. Followers may
  lose unsynced log entries on a crash (`SyncMode: Never`): the leader sends them again (openraft's
  `allow_log_reversion`; without it a leader stops on finding a follower behind what it
  acknowledged).

## Staging

| Stage | Contents | Result |
| --- | --- | --- |
| S1 | catalog/shard split, per-shard logs and checkpoints, placement planner, shard executors with NUMA pinning, single process | multi-shard single machine, NUMA-local data |
| S2 | peer protocol, multi-node configuration, routing, MDX pushdown, remote cell fetch | data spread across machines |
| S3 | Raft for catalog and shards, replication, failover, membership changes | survives node loss, grows and shrinks |
| S4 | online cube moves / rebalancing, cross-shard 2PC (done, see storage-and-recovery.md) | elastic cluster |

Each stage keeps the REST blackbox suite and the reference probe green.

## Sandboxes

A sandbox is catalog state: its changed cells are written through the catalog's consensus
group and every node holds them. A read through a sandbox lays those cells over the cube's
own cells, so it runs where the cube's cells are: a query sent to another node is pushed to
the leader of the cube's shard together with the sandbox's name and the revision the asking
node saw, and the leader waits until it has applied that revision. A single cell read through
a sandbox on a node without the cube's cells is sent to the leader the same way. Publishing writes the
changed cells and empties the sandbox in one transaction across the catalog and the shards. The
node that takes the publish works it out first, on its model, into the cell writes and the
discard it comes to (the cells a rule calculates left out: `Op::PublishSandbox`); those are
what the groups take and every node applies, so no node decides the rules' cells again. The
decision is exact at the prepare: the leader of each shard checks the writes as it takes the
prepare, as it checks a write of the shard (a cell a rule has come to calculate since the
publish was worked out refuses them, the transaction is aborted everywhere, and the publish is
worked out again, up to 16 times), and the replicas and the commit apply what the leader took
without asking again.

On a single node a write into a sandbox does not change the model: it holds the database's gate
shared and the sandbox's own lock, is logged to the catalog log and goes into the sandbox in
place, so cell writers and the writers of other sandboxes go on meanwhile. On a cluster the
catalog group applies its entries one after another as before.
