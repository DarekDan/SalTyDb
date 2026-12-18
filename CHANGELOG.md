# Changelog

What changed in each release, newest first. A release's section here is the text of its
release notes on GitHub (`tools/release.ps1` publishes it). What each milestone brought before
the releases were numbered is in [docs/changelog.md](docs/changelog.md).

## Unreleased

### Fixed

- Tests: the chaos run in containers (`tools/docker/cluster-chaos.mjs`) judges a request by every fault in force while it ran, not by the one in force when its answer came: a write sent to a node as that node began to drop every packet, answered 15 s later just after the fault and the six seconds after it were over, was reported as a hang through a healthy node in a calm cluster and failed the run. `--logs` keeps the nodes' logs whole: they were cut off at a megabyte, before the chaos run began. Tests in `phases.test.mjs` and `daemon.test.mjs`, run in CI.

## 0.9.0-beta.25

### Changed

- Sandboxes (memory audit 15): a sandbox keeps each changed cell once, packed as an overlay's cells are, and the reads through it share them; it kept the writes as they were made and, once read, an overlay built from them beside them (a million changed cells of a cube of three dimensions: 62 bytes a cell written and 97 once read through, now 36 and 36). **Behaviour change:** a changed cell that no longer fits its cube when a model change is made (its element is deleted or becomes a consolidation, a rule now calculates it whatever the data) is dropped from the sandbox for good, on every node and after a restart alike: it no longer comes back when the rule or the consolidation is taken away again. A cell that a rule calculates only while a condition holds (a statement that may leave it to what is stored, `STET`, or pass it on with `CONTINUE` to none that calculates it whatever the data) stays, as does a locked cell; the rule's value, or the base's, is shown while the condition or the lock lasts. Such a model change checks the cells of the cubes whose rules or dimensions it changed while it commits, the sandboxes side by side (a million cells: 18 ms for an element added, 219 ms for a rule set; ten sandboxes of a million cells each: 48 ms and 510 ms, one after another 870 ms for five at a rule set). A copy of a sandbox shares its cells with the original until either is written; a process that writes into a sandbox inside its transaction copies the cells of that cube once.
- Sandboxes (security M7): the changed cells one user's sandboxes in a database with security hold together are limited by the new `Server.MaxSandboxCellsPerUser` (20,000,000 by default, about 0.7 GB; `0`: no limit). A write into a sandbox, a merge into one or a copy made for the user that would pass it is refused (`500`, code 88) and changes nothing; on a cluster before it is proposed, so that every node applies what was accepted whatever its own setting. A sandbox's cells count for its owner, whoever writes them, and once however often they are written; publishing, discarding or deleting a sandbox, and a model change that drops cells, give them back at once, and after a restart what the sandboxes hold is counted again. Databases without security (`Mode` `None`) have no such limit, as for the bodies of requests (every request there is the administrator's).
- Sandboxes on a cluster: nodes whose `Server.MaxSandboxCellsPerUser` differ no longer go apart. Each node checked the limit as it applied a write, so a write proposed through a node without a limit was applied there and refused on the others; the limit is now checked before a write is proposed and every node applies what was accepted. A transaction's write into a sandbox, and one checked by the catalog's leader, that names a cell twice counts it once against the limit, as other writes do (it was counted twice, and such a write refused near the limit).
- Sandboxes: a changed cell that a rule calculates only while a condition holds (a statement with `STET` or `CONTINUE`) is no longer dropped when a model change is made while the condition holds: whether it was dropped depended on the data at that moment, which a node replaying the change, or another replica, can see otherwise. It stays; a read shows the rule's value while the condition holds. A cell whose statement passes it on with `CONTINUE` (no `STET`) to one that calculates it whatever the data is calculated whatever the data, and is dropped.
- Sandboxes: writes into a sandbox staged one by one in a transaction (a process writing cell by cell), and writes into a sandbox on a cluster, are written into the sandbox's cells in place: each copied every cell the sandbox held of the cube (a sandbox of a million cells: 12 ms a write of one cell, on a cluster on every node with the database's other writers held off; now 44 µs and 8 µs). On a cluster as on one node, a reader sees such a write into several sandboxes whole or not at all.
- Rules: the rule cells a consolidation works out are kept for the consolidations after it, of any shape, within `Server.RuleLeafCacheMb` (not set: 32 bytes for each stored cell of the databases, at least 64 MB and at most a quarter of `Server.CacheMemoryMb`; `0` keeps none). The totals of one shape were kept (the months' totals of six measures), and those of another shape over the same cells (the regions' totals) worked every cell out again. A kept cell is given only while nothing it was worked out from has changed: it is kept by what the rules' totals are kept by (a write to the cube or to a cube its rules read, a rule change, a change of a dimension or attribute they read lets it go), and nothing of a sandbox's or a transaction's own cells is kept. Not kept: cells whose statement reads stored cells and numbers alone, and those of a block that took less than 250 ns a cell to work out (looked up again about as fast). A kept cell takes 24 bytes (its address packed, sorted in the store's order, beside its value), and two to four more for a filter of which cells are kept. Past the budget the cells worked out together that took least to work out for each byte, over how long ago they were read, go first, and cells worth less than all those kept are not put in; they count in `Server.CacheMemoryMb` too. A toll cube of 20,000 sites by 12 months by six measures (each duty reading a total of 32 lanes of another cube), four shapes read one after another (`first_reads_of_totals_of_other_shapes`, medians of three alternated rounds): the regions' totals after the months' 2.33 s to 1.28 s, the regions by quarter 1.32 s to 1.04 s, the months' totals themselves 3.16 s to 3.17 s, all four 7.75 s to 6.39 s; 720,000 cells kept in 16 MB, the most held 11 MB higher. With 8 MB, 330,000 cells kept within it and all four 7.33 s. In the engine's other measurements of first reads over rules nothing moved past their swings but a balance carried forward over 88,000 cells kept, 75 ms to 87 ms (10 ms of it keeping them). Work counters `rule_leaves_computed` and `rule_leaves_reused`.
- Rules: a rule cell a consolidation keeps for later ones (`RuleLeafCacheMb`) is held once. The rule kernels of a query read at a snapshot left every rule cell that read another one with the cube for the next query, the consolidation's own cells too, so a cell was held in both places (480 of 480 in `a_rule_leaf_kept_is_held_once`, 17 bytes a cell there beside the 24 here). The cells a consolidation keeps are now left only there, and the kernels of later queries (and of the cubes whose rules read them) look them up there, behind a filter of which cells are kept (looked up under the lock, a balance carried forward over two months took 26 ms where it took 20). What the kernels still leave with the cube: the cells they read below the ones asked for, the totals they summed, the cells of chains, and the cells of reads that keep none. Measured against the same build without this, alternated: a balance carried forward over two months 18.3 ms to 19.8 ms (medians of ten), over one month 71 ms to 72 ms; a roll forward over 1,000 periods 404 ms to 390 ms; stock carried forward, the opening of every month, 1.14 s to 1.20 s (within its swings); the regions' totals after the months' 1.22 to 1.50 s to 1.22 to 1.27 s, all four shapes 6.23 to 6.43 s to 5.91 to 6.22 s.
- Sandboxes: publishing a sandbox (REST `Publish`) that holds a cell a rule calculates at that moment (a rule that leaves the cell alone with `STET` or `CONTINUE` until its condition holds, and whose condition has come to hold since the cell was written) writes the other cells and leaves that one out, emptying the sandbox of it with the rest; the base then shows the rule's value, as the sandbox did. The publish failed whole, and the cell could not be cleared inside the sandbox either (a write of it is refused while the rule calculates it), so the only ways out were to discard every change or to change the data. Text cells of a text rule are left out the same way; a lock, a cell that has become a total or a value the cell cannot take still refuse the publish whole. Which cells a rule calculates is decided as the publish commits, with other writers held off, on the base data before the publish's own cells go in (`Op::PublishSandbox`, worked out under the commit into the cell writes and the discard it comes to, which are what is logged: a replay and every node of a cluster write the same cells); on a cluster, by the node that takes the publish, on its copy of the data as it sends the publish on, and checked again by the leader of each shard as it prepares the writes: a cell a rule has come to calculate by then refuses them, nothing is written, and the publish is worked out again (up to 16 times). The reply stays `204`; how many cells were left out goes to the server's log. A merge (`Merge`) leaves the same cells out of the sandbox it writes into. See the sandbox section of [docs/rest-api.md](docs/rest-api.md).
- Sandboxes: a publish on one node holds other writers of the database off only for its log record and the swap of the model, not while it works out which cells a rule calculates. It is worked out before the commit takes the database's gate, with what that depends on taken first (the model's generation, the sandbox's revision, and for each cube it changes the stamp of the data of the cube and of the cubes its rules read, of the rules and of the dimensions they read, by which kept rule cells are known); under the gate, where none of these has changed, what was worked out is what is committed, and otherwise (a write to a cube a rule's condition reads landed in between, a model change, rules that read the clock, compute a cube's name or read another node, a model change in the same transaction) it is worked out again there, as before. A publish of 200,000 cells beside a writer of another cube (`a_publish_beside_a_writer_of_another_cube`, medians of five rounds, release): the other writer's longest wait for a write of one cell 143 ms to 7.4 ms (in an earlier run of five, 7.0 to 52 ms); the publish itself 310 ms to 318 ms alone, 333 ms to 349 ms beside the writer, which now writes meanwhile.
- Container image (security L12): no program of the image runs as its owner or group (the set-user-id and set-group-id bits of the system's `su`, `mount`, `passwd` and eight more are taken off), so the server's unprivileged user and what its processes start have no way to other rights inside the container. That the image runs as that user and holds no `iproute2` is now checked on every build (`tools/docker/image.test.mjs` and the pipeline's `image` job).
- Cells: a write of 65,536 cells or more that is not a transaction's (`Database::execute`, REST `UpdateCells` and `LoadCells`) gives its cells up to the write as it is applied once its record is encoded (they were held twice, as the cells asked for and as the cells applied: two million cells held 380 MB at most with their list, now 274 MB, in no more time); not with `Engine.LogOldValues`. A record of more than 262,144 cells of one write is replayed a part at a time, each part let go of once applied, and a reader of the log does not keep the bytes of a record of over 1 MiB (two million cells in one record replayed holding 274 MB at most, now 153 MB).
- Processes: a data source over the members of a dimension, or over a subset that lists its elements, makes each record's name when it is the record's turn, from the dimension as it was when the source was opened (every name was copied into a list before the first record: 200,000 members held 8.8 MB, now 0.02 MB, in the same time). A subset that is worked out from an expression gives its names as a list still.
- REST: `GetPartition` with `$expand` renders each cell of its box as the answer is sent (every cell was rendered into one tree before the first byte: 10,000 cells with their members held 23.7 MB at most, now 0.26 MB, in less time); what cannot be expanded is refused before anything is sent, as before.
- Requests: a body that comes in several pieces is put together in a block of the length the request states (`Content-Length`, no more than `MaxRequestBytes`), made once: grown as the pieces came, the block was up to twice the body and was held so until the request was answered (a body of 9 MB: 16.5 MB held at most, now 9.9 MB). In a database with security the block counts against `Server.UserRequestBodiesMemoryMb` before it is made, so a request that states a long body and sends little holds its user's share as if it had sent it all; past the share, the block is only as long as what has come.
- MDX: a grid holds the tuples of its axes once while it is read. What the tuples set in the cube was a second vector a tuple beside them (now two arrays an axis, 8 bytes a member and 4 a tuple), an axis of one set was a copy of that set, and what NON EMPTY kept of an axis was copied beside the whole axis. A million pairs on the rows: 136 MB held at most where 172 MB, one block of memory asked for a tuple where two; 700,000 triples NON EMPTY on one axis: 113 MB where 183 MB (three copies of the axis were held, now one).
- MDX: `Order`, `TopCount` and `BottomCount` of a set of the query's (or one kept) order it where it is held and copy the tuples they give, not the set first (two blocks a tuple of the set fewer a call), and what a query keeps of them and of `Filter` for each context is the places of the result's tuples in the set, 4 bytes a tuple, not a copy of the tuples. `TopCount` that is not kept finds its first n without sorting the rest, and `TopCount` without a value asks its set for no more than its first n tuples (the first five of a crossjoin of 100,000: 4,300 blocks where 104,000).
- Storage: checkpoint format 13 (an image says how many numeric cells of a cube follow outside its sorted runs, before the first of them): a data folder of 0.9.0-beta.24 or earlier does not open; make it again with this version. A store read from an image makes room for those cells once: the cells of a cube whose keys do not pack into 128 bits (all of them are read this way) were held with the room their ids and values grew to by doubling and then copied whole in key order, and are now put in order where they lie (600,000 cells of six dimensions: 24.0 MB held at most while they load, 1.25 times the cells, where 58.4 MB, 3.04 times; the store they make takes 16.5 MB), and the run built of a narrow store's cells grows to what its first blocks project for all of them.
- Storage: log format 5 and consensus folder format 3: a data folder of 0.9.0-beta.24 or earlier does not open; make it again with this version. What images, logs and consensus entries hold says every field that may be none also when it is none, as null, and a field left out is refused where it was read as none (`saltydb_core::stored::required`): a user's password hash and the time it was set, a token's expiry, an annotation's last change, an element's owning hierarchy, a subset's expression, a hierarchy's default member, a cube's rules and last move, a title's element, the image header's cluster members, and the like fields of the operations in the log. Of these, the ones left out when none are written now, so the two formats changed: a log record's user and the catalog record it depends on (15 bytes more a record that has neither, 6 and 9: the record of one cell written by no user is 102 bytes where it was 87, of a hundred cells 693 where it was 678), the parts a change of a view, a process or a chore leaves as they are, a replaced hierarchy's elements and edges, the place of subset elements added or taken out, a sandbox discard's revision, and a consensus command's piece and user. No byte of an image changes by this: its fields of this kind were written already.
- Engine: how a database's requests are authenticated is the server's to know, not the engine's: the settings of a database's `Security` section that only the server reads (`Mode`, the first administrator, sessions, `OAuth`, sign-in limits, `ReauthMinutes`, `HideUnknownMembers`, `TrustUsersOf`) are the server crate's (`saltydb_server::config::SecurityConfig`, with `SecurityMode` and `OAuthConfig`), and the engine crate keeps the three a process applies too when it sets a password (`PasswordMinimumLength`, `PasswordDenyCommon`, `PasswordHistory`: `saltydb_core::config::PasswordRules`). The engine carries the server's settings with a database without reading them (`DatabaseConfig::host`); a database opened without them, not by the server, is taken to ask for Basic sign-in with no first password (shut to every request), never to be open to all. The configuration file is read as before: the same keys, defaults and errors, word for word.
- Sandboxes: a publish on its own on one node (REST `Publish`, `Database::execute`) is worked out once before the commit holds other writers off, and again under the hold only where something it depends on changed in between; it was also worked out as it was taken, and what that came to was never used (it is worked out again as it commits). What that refused is refused as before, with the same errors and before other writers are held off: a sandbox that is gone or has changed since the revision asked for, a lock, a total, a value a cell cannot take. A publish in a transaction with other operations is staged as it is taken, as before (what comes after it reads what it wrote). A publish of 200,000 cells beside a writer of another cube (`a_publish_beside_a_writer_of_another_cube`, release, alternated, medians of five runs of five rounds): 307 ms to 168 ms alone, 337 ms to 188 ms beside the writer; the other writer's longest wait 8.0 ms to 7.8 ms.

### Fixed

- Rules: totals over rules that read a cube not there, or whose rules call a consolidated function with no cube name (the rules' own cube, `ConsolidatedAvg(0, '', ...)`), or read a cube whose rules do, are brought up to date after a write again, not worked out from every leaf: the missing cube's version (0.9.0-beta.24 counts such names among the cubes the rules read) was taken for a transaction's or a sandbox's, so no total was kept to be brought up to date. On a planning model whose price and rate rules average with `ConsolidatedAvg(0, '', ...)`, the sales total read after one cell written took 0.19 to 0.32 s, now 8 to 12 ms, the KPI total 0.31 to 0.46 s, now 29 to 49 ms, and the median read of eight sessions reading totals beside one writing 0.32 to 0.42 s, now 10 ms.

- Rules: values of rules that read the clock (`NOW`, `TODAY`, `TIME`) are worked out at every read and never kept. A total over such a rule was kept by the cache of rule totals and given unchanged until the next write (read again 50 ms later, it gave the time of the first read), and so were the slices of a grid of such totals and the rule kernels' cells. The stamp everything rules work out is kept by now cannot be kept by for such rules, so every cache stops keeping them at once (totals, slices, kernel cells, rule leaves, candidate sets, totals brought up to date, figures), and so for a cube whose rules read such a cube through `DB`, directly or through other cubes' rules, or read an attribute such rules give; rules that compute the name of a cube they read are treated so when any rules of the model call a function of the clock. A stamp of that kind no longer takes a place in the cache of rule totals or of candidate sets either (each was new and found by nothing, and pushed out what was kept; this also holds for rules that read other nodes' cubes). Each cell still reads the clock as it is worked out. Rules that do not read the clock are kept as before: the 561 work counters of the rule measurements (cache hits among them) are the same before and after, and their times within their swings (alternated, medians of three: a balance carried forward over a month 79.9 ms to 84.3 ms, over two months 17.7 ms to 17.2 ms; a rule consolidation over a million cells 117.9 ms to 113.2 ms, a 20 by 20 grid of them 132.2 ms to 130.0 ms cold and 91 µs to 90 µs warm).
- Performance baseline: `tools/perf/run.mjs` no longer fails at its first build (the alignment flags were declared after the suites that use them were built).
- Rules: two ways the rule cells kept for consolidations of other shapes (`Server.RuleLeafCacheMb`) could be given when they no longer held. Cells of rules that read the clock (`NOW`, `TODAY`, `TIME`), in their own statements or in those of a cube they read, were kept like any others and given a while later as they were (a total read after another shape gave the time of the first read); rules that read the clock, or that compute the name of a cube they read, keep none. And a consolidation took the stamp the cells it kept were known by after it had taken the cells it worked them out from: a write that landed between the two had its cells kept as the cells after it, and they were given until the next write. The stamp is now taken first (a write after it changes it, and nothing is kept). The tests also check every other kind of input a kept cell reads: element functions, order and weights of dimensions, attributes of other dimensions and those rules give, attribute and group membership cubes, cubes read through other cubes' rules and their C: rules, computed names, STET and CONTINUE, an element and a cube deleted and made again.
- Clusters: a write of a cell that a rule calculates is now refused in a transaction that commits in two phases (cells of several shards, or a model change beside cells, as `Database::execute` and a sandbox's publish send them), as on one node and as a write of one shard is; its cells are checked as such a write's are, on the model of the node that sends it and again by the leader of each shard as it takes the prepare, on its model and data then (a cell a rule, a lock or a total has come to hold since the sending node's check refuses the prepare, and the transaction is aborted on every shard); the replicas and the commit apply what the leader took without asking again. The shards' prepares asked nothing of the cells: the value was stored under the rule, and showed once the rule let go of the cell. Rules that read cubes of other nodes are read there for these checks.
- Clusters: a transaction that commits in two phases (it writes the cells of several shards, or changes the model and writes cells) is now held to the cubes' owners as a write of one shard is. The leader of each shard took its writes for nobody: they waited for no other transaction that owned a cube they wrote (an increment went into the cube while its owner still read and wrote it), and a transaction that had lost a cube it owned (its lease run out, or a new leader not told of it) had its writes taken on top of what another writer had written since. Each shard now waits for another owner as long as `Engine.LockWaitSeconds` and refuses a write to a cube the transaction no longer owns there; nothing of the transaction is committed then, and no shard keeps it prepared.
- Clusters: a transaction that comes to own a cube (it writes it, or locks it with `Synchronized`) now waits for the writes to it of a transaction that commits in two phases and has prepared them and not yet committed them on the cube's shard. They counted as on their way only until the prepare was applied: an owner read the cube without them, their commit put them in, and the owner's write on what it had read took them out again (an increment was lost). The owner waits for them within `Engine.LockWaitSeconds`, and is refused with a lock timeout once that runs out. Writes the catalog has decided on and that stay prepared a quarter of a second on (their coordinator lost the shard's answer as its leader stopped) are committed or aborted as decided by the owner's node, which then goes on: they were waited for until the shard's leader finished them five seconds later, and every transaction that came to own the cube meanwhile took that long.
- Clusters: a transaction that commits in two phases and fails because a shard's answer to its prepare was lost (the shard's leader stopped) is now aborted at that shard too: the abort recorded names every shard a prepare was sent to, and each is sent it (an abort where nothing was prepared does nothing). It named only the shards that had answered, so a prepare taken without an answer was held at its shard until the shard's leader finished it five seconds later; with every answer lost no abort was recorded at all, and the writes stayed prepared until the abort that comes after half a minute. Meanwhile every transaction that came to own one of their cubes waited, or gave up with a lock timeout.
- Clusters: a transaction that commits in two phases whose prepare fails, and whose abort then gets no answer (the leaders of the catalog and of a shard stopped together), fails at once: no commit was proposed, so the catalog is no longer searched for one (it waited ten seconds for a commit decision nobody had asked for; its shards are finished by their leaders as before).
- Clusters: a transaction that owns a cube (it wrote it, or locked it with `Synchronized`) no longer has a write taken once it has lost the cube, and keeps its cubes in two cases where it lost them. The leader of a shard took the write of a transaction it knew no owner for, so a transaction whose lease had run out (its node cut off for longer than `Engine.LockLeaseSeconds`), or that a new leader was not told of, wrote on top of what it had read before another writer changed the cube, and that writer's value was lost; a renewal of the lease that reached the leader after that took the cube again, hiding the loss. A transaction now sends the cubes it owns with its write, and the leader refuses a write to one of them that it no longer holds for the transaction (nothing of the transaction is written: run it again); a renewal keeps a cube only for the transaction that still owns it. A cube taken while the transaction's node led the shard is now renewed at the shard's leader once another node leads it (the new leader held it for one lease, and then let another writer take it while the transaction still ran). A transaction that commits and goes on (`ProcessCommit` in a process that holds a cube with `Synchronized`) now passes the cubes it locked by name at another node's leader to the transaction that goes on, there and without a gap (they were given up, and another writer could take them between the two). A cube passed on is passed again when the request is made again (its answer lost), not refused: refused, the transaction that went on did not know it owned the cube, and every writer of the cube waited out the lease.
- Clusters: a cube owned by a transaction that has ended is no longer held by the leader of its shard for the rest of the lease (`Engine.LockLeaseSeconds`, 15 seconds by default) after the shard changed its leader, with every writer of the cube waiting that long (process runs and batches that write the cube took about fifteen seconds; a run through another node kept the cubes it had taken meanwhile, so runs of other cubes waited behind it). A cube is given up at the leader of its shard only, and five ways led to a leader holding it afterwards: a cube given up at a node that had just come to lead, before it took up what the leaders before it had granted, was taken up afterwards from the node that had granted it (it is now given up once that is done); a node that had led the shard before told its copy of the ownership to the leader after next (a node now tells with its ownerships which of its transactions have ended, for two leases, and a new leader takes none of those up and lets go of the ones its own copy has); a node that came to lead took up again what its own copy had owned when it began to ask the other nodes, also where the owner had let go meanwhile; the renewal of a lease that reached the leader after its transaction had ended took the cube again (it now gives it up again); and a transaction that took a cube on the node that led the shard and ended after another node came to lead it told that node nothing (it now gives the cube up there). The ended transactions are told in a list of their own: an ownership told with less than a millisecond of its lease left is not taken for an ended transaction, whose cubes a new leader would have let go while the transaction still wrote them.
- Clusters: a large command's pieces are marked as done before the command is applied, not after. A node that stopped between the two came back with the command in its database and its pieces still counted as a command coming: its group built no consensus snapshot (and purged no log) until an entry an hour later dropped them, an idle group never. A node that stops after the mark is given the last piece again and applies the command from the pieces marked, which are kept until its database is past the command however long the node was down (by age alone, they could be cleaned away by a snapshot built before the last piece came again, and the command refused on that node only). A command whose pieces do not make it up no longer holds snapshots back for an hour either.
- Clusters: the count of pieces a large command's last piece gives no longer sizes a list before the pieces are looked for (a count of four billion asked for 32 GB at once, and the node stopped where that is not to be had): a last piece whose count is not its command's finds a piece missing.
- Event log (robustness X15): its files are deleted after `Logging.KeepDays` by the date in their names, at start and as each day's file is begun, never while `saltydb.ForgetUser` rewrites them. They were counted by the times they were made, and a file ForgetUser had rewritten (put in place of its own, made anew) outlived the days kept by up to as long again while files that had not been rewritten went first. Files in the folder whose names are not the log's are left. The audit log's files put aside are likewise deleted after `Engine.AuditLogKeepDays` by the time in their names, not the time they were last written, which a rewrite (ForgetUser) made new.
- `saltydb.ForgetUser`: an event log file the log's writer removed (`Logging.KeepDays`, as a day begins) while the files were rewritten no longer fails the request with its audit log and annotations already rewritten and a `.rewritten` copy left in the folder, and a file removed while it was read is not put back by its rewritten copy: both are passed over.
- Clusters: `--issue-node-certificate` syncs the folder after each file it puts in place, and writes the node's copy of the authority's certificate whole and synced as the others (it was copied, not synced): a machine that lost power after the run could come back without a file the run had written.
- Clusters: a node that asked another for the leaves beneath a cell refuses leaves that are not as wide as the cube (they were taken as they came), and a snapshot stream whose listed parts add up past any stream's length is refused when its list arrives (the positions wrapped round).
- Security (M7): the bodies of one user's requests are held to `Server.UserRequestBodiesMemoryMb` together (4096) in a database with security. A body was taken in whole, up to `MaxRequestBytes` (64 MiB), before its request waited for its user's turn (`MaxRequestsPerUser`), so one user's waiting requests held as many bodies as there were connections (10,000) or requests answered later (`Prefer: respond-async`: 10,000 a database, over a single connection) and the server ended when memory ran out. A body that would pass the limit now gets `503` (code 278) as it arrives; bodies of 64 KiB or less are not counted.
- Clusters: a plain write of one shard (`Database::execute`, REST `UpdateCells` and the like) whose cube's rules read a cube another node leads (through `DB`, directly or through other cubes' rules) is now checked by the shard's leader on that cube as the other node has it. The leader read its own copy of the cube, empty or behind, so a condition set there and not here let a write of the cell the rule calculates through (stored under the rule, to show once the rule let go of it), and one cleared there refused a write of a free cell. Rules that read only cubes the node serves, and cubes without rules, are checked on the node alone as before; plain writes of a cube without rules on a cluster are as fast as before (release, alternated, medians of five: a write of one cube 1.524 ms before, 1.533 ms after; 32 writers of one cube, each under a name of their own, 9,572 and 9,506 commits a second).

## 0.9.0-beta.24

### Changed

- Storage: log format 4 and checkpoint format 12 (two-phase decisions name the shards that await them, new operations, each element order written once an image, what the account rules keep of each user): a data folder of 0.9.0-beta.23 or earlier does not open; make it again with this version. A log or checkpoint of another version is refused with an error that says so (a checkpoint's said the file could not be read and to restore a backup).
- Clusters: openraft 0.10.2 (from 0.9.26), with 39 crates fewer in the build (240 against 279 in the lock file; its command-line, date and decimal dependencies are gone). A consensus group's folder (`raft/<group>/`) is of format 2, named in its new file `format`: a folder of an earlier version (consensus state and no such file) or of another format stops the node's start with an error that names the folder and both formats; make the cluster's data directories again with this version. The nodes' messages changed too (votes and pre-votes, leadership handed over, a snapshot sent in pieces of 4 MB at most, each acknowledged): the nodes of a cluster are upgraded together.
- Dependencies: brought up to the newest versions within their semver ranges (19 in the lock file: tokio 1.54.2, hyper 1.13.1, hyper-util 0.1.22, indexmap 2.15.0, rcgen 0.14.12, socket2 0.6.7, mio 1.2.6 and build and platform crates); `cargo deny check` passes (advisories, bans, licenses, sources) and `deny.toml` no longer allows CC0-1.0, which no dependency carries. No dependency has a newer stable major: smallvec 2 and rustls 0.24 are pre-releases.
- Clusters: a leader that a change of members leaves out hands its group to the member with the most of its log before it steps down, so the group is not without a leader for an election timeout.
- Views: `Op::CreateView` and `Op::CreatePrivateView` create only: a name the views have is refused when the change lands (`ViewCreate`, `ViewCreateByMDX` and `POST .../Views` refused it only on the copy where they were asked, and the change replaced a view of the name made meanwhile, through another node or by another run). A temporary `ViewCreate` and `PublishView` with overwrite delete the view they take the place of first.
- Libraries: rustls 0.23.49 (still with the ring provider), ureq 3.6.0, openraft 0.10.2.
- Authentication: jsonwebtoken 12, which leaves its cryptography to a provider of the program's choosing: the server's own (`jwt::PROVIDER`), over ring as for TLS, signs the session tokens and checks an identity provider's bearer tokens (every algorithm as before). The crate's own providers (aws-lc-rs, or the RustCrypto crates) are not built, and its PEM reading is left out.
- Security: a clear `AdminPassword` in the configuration file is hashed when the server starts, and the file is written again with `AdminPasswordHash` and the hash where the password stood, every other byte of the file kept (written beside the file with its permissions, then put in its place in one step); the server logs that it did, not the password. The password keeps `PasswordMinimumLength` and `PasswordDenyCommon`, and a file the server cannot write again (read-only, a read-only mount) stops the start with the other ways named: `AdminPasswordHash` (made with `saltydb --hash-password`), a sealed password (`saltydb --seal`), or `SALTYDB_ADMIN_PASSWORD` in the environment, none of which is rewritten. (It was taken as it was, kept in the file, and warned about once the administrator existed.)
- Clusters: a cluster with an address other machines reach (a node's `Address` or `Listen` that is not loopback) does not start without `Cluster.Tls`, and `saltydb.AddNode` adds no node at such an address, unless the new `Cluster.AllowUnencrypted` is set on every node, which logs a warning at every start. A cluster of one machine starts as before. (Without `Tls` the nodes spoke plain TCP wherever they were.) A cluster that ran without TLS between machines gets certificates (`saltydb --issue-node-certificate`) or the flag.
- Security: `OAuth.UsernameClaim` is `sub` by default (it was `preferred_username`): the subject is the one claim a provider never lets change, where a readable name some providers let their users change would sign one user in as another. Name `preferred_username` or `email` only where the provider does not let it change.
- Clusters: the messages between nodes changed (a query's result goes as its columns, the places of cells read and of leaves as one block of ids, fields kept for nodes of earlier versions are gone): nodes of this version do not talk to nodes of earlier ones, so a cluster's nodes are upgraded together.
- Server: past `Server.CacheMemoryMb`, the cubes whose caches cost least to work out again for each byte they hold, over how long ago they were read, give them up first (the cubes read longest ago did, whatever their caches took: a large cache of slices that took milliseconds, read a moment later, pushed out totals that took a minute to work out). What a cube's caches cost is the time its reads took since they were last let go, less reads of other cubes inside them.
- Security: `PasswordMinimumLength` is 12 by default (it was 0, any length): passwords set over REST and by processes shorter than that are refused.
- Errors: every error text is a sentence, a capital first and a full stop last, as the texts beside them were: the engine's own kinds (`Invalid operation: ...`, `Type mismatch: ...`, `Timed out waiting for the lock on cube ...`, `Deadlock: ...`, `Configuration error: ...`, `Stored data: ...`, `Cluster: ...`, `Another node: ...`, `I/O error: ...`) and the details the REST layer sends alone (a request refused as malformed, an invalid operation, a type mismatch, a cluster that cannot serve the request now). The write-ahead log's failures read `Write-ahead log: ...` (they read `transaction log error: ...`, the name of another feature: this server keeps no transaction log of its own).
- Tests: the cluster tests in containers (`tools/docker/cluster-test.mjs`, `cluster-chaos.mjs`) run with no one at the keyboard. They run when a Docker engine answers and start none (they started Docker Desktop or the system's service when it was not running): without an engine they print one line and exit with status 77, skipped, or with status 1 under `--require-docker`. `--logs folder` writes the nodes' logs there when a run failed, a call to Docker that gives no answer in two minutes fails its step, and a chaos run that breaks off ends with its report. CI runs both on every push and pull request, in the job that builds the image (its layers now kept between runs), and uploads the output and the nodes' logs when they fail.
- Storage: what images, logs and consensus entries hold is read whole: a field left out of a cube's image (its times, shard, views), a sandbox's revision, a view's extract settings, a log record's catalog position or the cells of a transaction over shards (whether they add, what their names meant, their places) is refused where it was taken as its default, a way kept for files written before the fields. The cells of a transaction over shards are no longer looked up by name alone when they do not say what their names meant: such writes are left out on commit, the same on every replica.

### Fixed

- Backups: a backup folder inside the data folder under folders not made yet (`<backups>/<database>/<time>` with the backups' folder in the data folder), or one that comes back into it by `..` through folders not made yet, is refused on Windows as elsewhere: the real path of the data folder, written `\\?\` first, was compared with one not made real, and the backup was written into the data folder.
- Security: a server that stopped among the renames of ForgetUser's audit-log rewrite left the files renamed on the new chain and the rest on the old, the chain broken between them for good (a broken log is not rewritten) and the name in the files not yet replaced; the copies, all on the disk before the first rename, are now marked so, and the rewrite is finished when the log is next opened (copies not marked are removed and the log left as it was).
- Clusters: `saltydb --issue-node-certificate` writes each key and certificate whole or not at all (beside it first, then renamed), and an authority's key found without its certificate has the certificate made again of it: a run stopped between the two left a key that stopped every later run ("is there without") until it was deleted, and one stopped in a write left half a key no run could read.
- Logs: the copy ForgetUser writes beside an event log file (while it writes it, or left by a server that stopped in it) is no file of the event log: MessageLogEntries listed its lines twice and moved the IDs after them, and a report's recent events were read from the file changed last rather than the newest day's.
- Windows: a user forgotten no longer fails, half done, on a file of the audit log or the event log that another program (a virus scanner, a backup agent) holds for a moment, and a document upload no longer fails on a document a reader holds so: each file takes the place of the old one once it is let go (tried again for up to a second, as the log, checkpoint and consensus files are). The audit log's rewrite had replaced the files before the held one and stopped, its chain broken between them.
- Write-ahead log: a log continued past a consensus snapshot wakes the writer about to sync that waits for records the snapshot moved the log past (it slept out its whole wait, up to a millisecond, as nothing it waited for would be written).
- Clusters: a node without `Cluster.Tls` or `Cluster.AllowUnencrypted` speaks to no member at an address of another machine, whatever the catalog saved: a member added by `saltydb.AddNode` while it was allowed (on another node, or before this node's configuration took `AllowUnencrypted` away) was spoken to in clear after a restart, since the start checked only the configuration's `Nodes`. Each connection is checked now.
- Security: a clear `AdminPassword` is hashed into a configuration file the server may write only: one whose own permissions keep the server out (another owner's, or the owner's write taken away), in a folder the server writes, was replaced by a rename and the server owned the file from then on. The start is refused instead (Unix; Windows refused the replacement already).
- Security: `Security.ReauthMinutes` guards deleting a control cube (`DELETE Cubes('}ClientGroups')`, a `}CellSecurity_` cube), which takes its rights and memberships away as a clear of its cells does (a clear was guarded, a delete was not), and changing the elements of `}Clients` or `}Groups` (`DELETE Dimensions('}Groups')/Hierarchies('}Groups')/Elements('DataAdmin')` took the group and its memberships away as `DELETE Groups('DataAdmin')` does, answered `204` from a session whose credentials were older).
- Security: `Security.ReauthMinutes` guards the processes and chores a session runs as it guards its requests: a run for a session whose user gave their credentials longer ago that changes users, groups, memberships, control cubes or tokens fails with `401` and is rolled back (a process with `HasSecurityAccess`, or any process an administrator ran, made those changes without the credentials).
- Clusters: a shard snapshot's head that gives a list of parts longer than 64 MiB (about four million parts) is refused as the stream arrives from another node and as a received manifest is read: room was made for the length it gave, up to 4 GiB.
- Clusters: a leader's read lease is counted from when the request was sent that a majority last acknowledged, its age worked out as each read is served: a leader whose consensus task was held up for longer than the lease (a machine starved of CPU) kept the last, fresh-looking age and could answer reads from before writes the others had committed under a new leader. A leader a majority has not acknowledged for the longest election timeout takes no new writes either.
- Clusters: a snapshot being received is written into files of its own for each transfer: a transfer begun again (a piece lost, the leader changed) gives up the one before it and removes its files (also when a piece of the earlier one was still being written as it began), and transfers a stop cut short are removed when the group opens.
- Clusters: a read sent on to the leader of a shard (an MDX query, cells, the leaves under a consolidation) that finds the node it came to elected the leader meanwhile (a node started again that won its group back) is answered there: it went from member to member, each naming that node, and failed after ten seconds with `503` "no leader".
- MDX: `Lag`, `Lead`, `LastPeriods` and `ParallelPeriod` given a count past what an integer holds (`Lag(-9223372036854775808)`, `Lead(1e300)`), and `Descendants` a distance of 2^32 or more, answer as with the largest count (the level's first or last member, every period, none): the arithmetic overflowed, a panic that ended the server or a wrong member.
- Processes: `FormatDate` of a date past every year a date holds (`1e300`, `-1e300`) writes the date at the bound, as `TIMST` and `DATE` do: the weekday and the year's start overflowed, a panic that ended the server.
- REST: the context of a tuple of a cellset's axis names the cellset and the axis (`$metadata#Cellsets('id')/Axes(1)/Tuples(...)/$entity`), and a `$select=*` puts `*` in the context (`Elements(*)`), as on the reference server.
- REST: a hierarchy created (`POST` to a dimension's `Hierarchies`, or within a new dimension) with a property a hierarchy does not have (`{"Name": "h", "Bogus": 1}`) is refused (`400`), as on the reference server and as a `PATCH` already was; it was taken and the property passed over.
- Rules: an operator given text where it takes a number (`'a' + 1`, `!Month = 'Jan'`, where text is compared with `@=`) or a number where it takes text (`'a' | 1`, `1 @= 'x'`) does not compile, as on the reference server. (It compiled, and was worked out with the text as 0, or the number as its text.)
- Picklists: a list given as `dimension:Dim` or `subset:Dim:Subset` offers the elements the asking user may read, a dynamic subset's query worked out with the user's element security too, and a value written to such a cell that the user may not read is refused as one not in the list. (Every element of the dimension or subset was offered to every user, the hidden ones among them.)
- Server: a stopping server starts no chore once its connections are closed, and waits for the work still running (chores, processes `RunProcess` started, requests answered later) before it shuts the databases down, cancelling it after `Server.ShutdownSeconds`. (The databases were shut down while that work went on: what it committed after the final sync of the log was lost unless the sync mode was `Always`, and a chore could start against a database being closed.)
- Processes: the view axis functions (`ViewSubsetAssign`, `View...DimensionSet`, `ViewTitleElementSet`) name only the dimension they move (`ViewPatch::axis_move`): it is taken off its axis and put at its place on the other as the view is when the run commits. (The axis it went to was given whole from the run's copy: a dimension another run or node put on that axis meanwhile was taken off the view.)
- Processes: `SubsetIsAllSet(.., 1)` lists every element the hierarchy has when the run commits (`Op::SetSubsetAll`). (It listed the run's copy of the hierarchy: an element added meanwhile by another writer was left out.)
- Cluster: a `PATCH` of a hierarchy with `Elements` or `Edges` is sent as the replacement it asks for (`Op::ReplaceHierarchy`), worked out on the hierarchy as the catalog holds it when the change lands. (The elements and edges to add and take out were worked out from the node asked, whose copy can lag: two replacements through two nodes at once ended with the edges of both, and one made after another node added an edge kept it.)
- Clusters: a follower voted out of a shard's group that never heard the change committed (cut off while it was made, or its leader went on to the members without it before telling it) is shut down: while the catalog places the shard elsewhere its node asks the members the catalog names for the group's members as they applied them (`GroupVoters`), and shuts its member down once one has members that leave it out. A node removed from the cluster (`RemoveNode`) shuts its member of the catalog's group down once the catalog's members leave it out. (Both were left running, calling elections with their terms rising, until the process stopped.)
- Clusters: the catalog keeps a two-phase decision until every shard that held the transaction prepared has acknowledged it (`Op::DecideTx` names those shards; the leaders of the shards record `Op::AckTx` once theirs no longer hold it prepared), and lets go only the oldest of the 100,000 acknowledged ones past that. Before, the oldest decision went after 100,000 others whatever a shard still held: a shard without a quorum for that long found none and left the transaction prepared. Whether a transaction's decision may have been let go is now told by the newest decision let go, not the oldest kept (kept in checkpoints and snapshots with the decisions awaited).
- Clusters: a two-phase transaction whose commit on a shard got no answer has the commit sent to the shard's leader again by the next read of the shard through the node that ran it, and that read is answered once the commit is made (none is answered while it cannot be); the node's resolver sends it again each second as well (reads that come while it is being sent take that try's answer, rather than each waiting out a try of its own on a leader that does not answer), and the node's note of the transaction goes once a commit sent again is made or the node's copy of the shard applies the commit (or a snapshot past it). Before, a read that went to the leader, or was served by the leader's own copy, could answer as before the transaction until the leader's resolver finished it, seconds later; and the notes went only when a read was served by the node's copy, so a node that holds no copy of the shard, runs with `FollowerReads` off or is never read kept every one for good.
- Clusters: a process run without model changes of its own, on a node that had not yet applied another node's model change of an element it wrote (a leaf made a consolidation, an element deleted), catches the node's catalog up when the shard refuses a cell and resolves its cells again, once: that cell is left out and the rest commits, as on one node. (The run failed whole, nothing of it committed.)
- Clusters: after a transaction that wrote cubes of several shards (a process, an atomic batch), the reads through the node that ran it wait for the commit on each shard: by the commit's log position, or, when a shard's commit got no answer (its leader finishes it), until the node's copy no longer holds the transaction prepared. (The node's reads of those shards went to their leaders for two seconds and then to its own copies: a decision or commit that took longer, as under heavy load, let a copy that had not applied the commit, and had not yet heard of it from its leader, answer as before the transaction.)
- Rules: a total kept over a numeric rule that reads a text rule's cell (a points rule over a band of text worked out from a score) follows writes to what the text rule reads, read alone, in a slice or through `DB` from another cube (it kept the value from before the write: the cells the text rule reads were not followed).
- Rules: a total kept over a rule that reads a cell of its own cube only inside a `DB` argument (a flag choosing which element to look up, a `STET` there) follows writes to that cell (it stayed as it was: cells read inside `DB` arguments were not among the cells the statement reads).
- Rules: rules compiled while a cube they read with `DB` or a `Consolidated...` function was not there (deleted, not yet made, or with more dimensions than the reference names) read it once it is made (they read 0 from it, or an error cell, until the rules were set again; in a cluster a node that compiled them while the cube was deleted and made again through another kept them so).
- Cluster: elements added to a static subset (public or private) by a `PATCH` are appended to the subset as the catalog holds it when the change lands, by a change of its own (`Op::AddSubsetElements`, `Op::AddPrivateSubsetElements`); a `PATCH` of a static subset that adds nothing changes nothing. (The subset was deleted and made again from the list on the node asked, whose copy can lag the catalog by a heartbeat: elements added at once through other nodes were dropped, though each addition was answered 200.)
- Cluster: an element taken out of a static subset (public or private) by `DELETE .../Subsets('s')/Elements('e')` (or `/$ref`), or all of them by `DELETE .../Elements/$ref`, is taken out of the subset as the catalog holds it when the change lands, by a change of its own (`Op::RemoveSubsetElements`, `Op::RemovePrivateSubsetElements`); the replies are as before. (The subset was deleted and made again from the list on the node asked, whose copy can lag the catalog by a heartbeat: elements added at once through other nodes were dropped, and elements taken out at once came back.)
- Cluster: a `PATCH` of a view, public or private, carries only the parts it gives (`Op::PatchView`, `Op::PatchPrivateView`: an MDX view's query; a native view's axes, suppression and format), put into the view as the catalog holds it when the change lands. (The whole view as the node asked had it was sent: a part changed at once through another node was put back.)
- Cluster: a `PATCH` of a process carries only the properties it gives (`Op::PatchProcess`), and a `PATCH` of a chore, its activation, deactivation and start time only the settings they give and the tasks they append (`Op::PatchChore`), each put into the object as the catalog holds it when the change lands. (The whole process or chore as the node asked had it was sent: a part changed at once through another node was put back.)
- Processes: the subset functions (`SubsetElementInsert`, `SubsetElementDelete`, `SubsetDeleteAllElements`, `SubsetIsAllSet`, `SubsetMDXSet` and the `Hierarchy...` ones) change a static subset by a change of its own, made to the list as it is when the run commits (`Op::AddSubsetElements` and `Op::RemoveSubsetElements` take a place, `at`), and the view functions (`View...SuppressZeroesSet`, `ViewExtractSkip...Set`, `ViewSubsetAssign`, `View...DimensionSet`, `ViewTitleElementSet`, `ViewMDXSet`) send only the parts they set (`Op::PatchView`; `ViewPatch` takes the data source settings, and `drop_missing` leaves out elements that are no more). (The subset or view was made again whole from the run's copy: elements put in or taken out, and parts of the view set, by other runs or through other nodes of a cluster while the run went on were undone when it committed.)
- Clusters: a request through a node whose catalog is a moment behind the leader's is answered again once it has caught up when it named an element, member, subset or sandbox the node did not know yet (answered `400`), or named as new a view, process, chore, dimension or other object deleted through another node a moment before (answered `400` or `409`); the status is unchanged where the answer stands (before, only a `404` or a failed query was answered again: an edge to an element made through another node a moment before was refused "Could not find element", and a view made again right after its deletion through another node "already exists"); a process or chore run that failed is not answered again, since it may have committed or written files first (before, one whose failure was a `404` was run a second time where the catalog had moved).
- Clusters: a node that led a shard and gave its replica up to a node added (`AddNode`) reads and writes the shard through the group's new leader, and its member of the group is shut down once the change has committed (started again from its log if the shard is placed back on it). Before, the member left behind still named its own node the leader: every read and write of the shard through that node was sent to it again and again until it answered 503 "no leader", and nothing stopped it. A follower voted out of a shard's group is shut down too, a few election timeouts after the group commits its joint members (it heard nothing more from the group, still took itself for a voter, and called elections without end), as is a member taken up again and then given up a second time (the second change left it running). A node also no longer takes a member the group's committed membership leaves out for the leader, and a request answered "not the leader, none known" tries the group's next member rather than the same hint again.
- Clusters: a node newly elected leader of a shard takes up the cube ownerships its predecessor granted before it grants one or takes a write: it asks the other nodes which cubes of the shard they know to be owned (the old leader what it granted, every node what its transactions own there) and holds each for what is left of its lease. (Ownership lived in the old leader's memory only: until the owner's next renewal, up to a fifth of `LockLeaseSeconds` later, a plain writer or another transaction got the cube through the new leader in the middle of a read-modify-write.) It does so as soon as it leads (a grant or write that comes first waits). Ownerships of a node that does not answer within 2 s, or that it could not reach a moment before, lapse, as when that node is cut off from the leader.
- Logs: the `@odata.count` of `AuditLogEntries` and `MessageLogEntries` counts the entries `$filter` lets through (it counted every entry read).
- Logs: an entry of `MessageLogEntries` is numbered (`ID`) by its line in the whole event log, from 0 (a line that is not an entry no longer shifts the numbers of those after it); a line that is not text is passed over (the rest of its file was left out).
- JSON: a number is read as the number its text spells (`float_roundtrip`): one of 17 digits was read one step off for some (`1.6600000000000001`, what `1.6 + 0.06` is written as, was read as 1.66), in a cell written over REST, a streamed reply read back to be made compact, and a result answered later fetched without metadata.

### Less memory

- Rules: the feeders section of a rules text is read (one that does not read still fails the rules) but no longer kept as tokens while the rules are compiled or compared.
- Server: a reply held in memory and sent uncompressed (or too small to compress) is moved into the response, not copied: a large text or document body and its copy were held together until it was sent.
- REST: a `$batch` answer is streamed, a response at a time, each response's body moved out of its reply: the bodies were copied out of their replies while those were held (a stretch of reads run side by side all at once), then put into one tree written out as text beside it. A batch of twenty lists of 1,500 elements held 130 MB at most, now 66 MB.
- REST: collections without expansions are written as they are sent whatever their length (not views, nor the compact format): one under 50,000 entities was made into a tree of values first, then written out as text beside it. A list of 1,500 elements (0.24 MB sent) held 2.4 MB at most, now 0.36 MB.
- REST: `GetPartition` works out each cell of its box as it is written: a list of the ordinals of every cell of the box (eight bytes a cell) was made and held while they were sent. A box of a million cells held 8.3 MB at most, now 0.3 MB.
- REST: a cellset's long axes (2,000 tuples or more) are written as the response is sent, the first 64 KiB of them written first to nowhere to know they can be: they were written before the response started and held until its last cell was sent. A cellset of 10,000 rows with its tuples' members held 12.2 MB at most, now 1.0 MB.
- Logs: `AuditLogEntries` and `MessageLogEntries` apply `$filter`, `$skip` and `$top` as the logs are read, as `TransactionLogEntries` does (with `$orderby` and `$top`, only what can be on the page is kept): every audit entry, and the latest 100,000 lines of the event log, were made into maps and held before any was filtered. A page of an audit log of 30,000 entries holds 0.02 MB at most.
- Clusters: a query's result sent from one node to another is written onto the connection from its columns and read back into columns: each end held a copy of about 120 bytes a cell (a structure per cell with its own coordinates and format) and the whole message as bytes beside it. Every message is decoded from the connection as it arrives (it was read whole into a buffer first), and one larger than 1 MiB is written out as it is sent. A result of a million cells (20 MB of columns) is sent holding 25 MB over its columns at most, both ends together.
- Clusters: cells read from another node and leaves under a total are sent as one block of ids with a width (a list of ids per cell, a heap block each on both ends).
- Clusters: a command too large for one consensus entry is written out into its pieces as they are proposed, at most two ahead (all of its pieces were held while the first was proposed). A model change of 300,000 elements (24.8 MB written out) held 114.8 MB at most while proposed, now 90.8 MB. (A large write of cells gains little: its cells are written out as one block, built each time the command is.)
- Checkpoints: a sandbox cube's cells are written from the batches they were written in where no cell is in two of them (written once, or opened from an image): a list of every cell's latest value was made for each cube first. A sandbox of 300,000 cells took 54 MB at most to write, now 2.6 MB.
- Server: a request answered later (`Prefer: respond-async`) keeps its result as the bytes it sends, and each fetch sends them from where they are: a JSON result was kept as its tree of values (several times its text, though counted against `AsyncResultMemoryMb` by its text), written out again at each fetch and then copied into the message around it. A result of 0.34 MB held 3.3 MB while kept, now 0.34 MB; a fetch held 0.84 MB more, now 0.01 MB.
- REST: a long collection in the compact format is written entity by entity as it is sent, each made compact alone, and a shorter one's tree is made compact where it is: a long one was written whole into memory, read back as a tree and that made compact, and a short one's tree was copied first. A list of 5,000 elements (0.46 MB sent) held 8.7 MB at most, now 0.9 MB.
- REST: a page of a filtered or ordered collection keeps only the page as it goes (ordered, at most twice the page and 1,024 more candidates, ties in the collection's order), a hierarchy's elements are made one at a time as they are filtered and counted, and a cell `$filter` keeps only the numbers of the cells on the page: every entity of the collection was listed first (a node of every cell), and with `$orderby` every match was held with its keys however few were asked for. A page of ten of 5,000 elements by name held 1.8 MB at most, now 0.4 MB; a filtered page 0.7 MB, now 0.13 MB.
- Logs: `TransactionLogEntries`, `AuditLogEntries` and `MessageLogEntries` in log order (no `$orderby`) write the entries on the page out as text as they are read: they were held as maps, then made into a tree written out as text beside it. 20,000 transaction log entries (2.4 MB sent) held 26.5 MB at most, now 3.8 MB.
- Processes: a view read as a data source by walking its cells (zeros kept, or consolidated cells given) keeps them by their places as they are read, 16 bytes a number, as the views read from their stored cells do: each was listed with its coordinates until the data procedure started. A view of a million cells with zeros kept held 80 MB at most, now 31 MB.
- MDX: a grid with NON EMPTY axes read cell by cell (where the stored cells do not narrow it) and larger than a block keeps only its values that are not empty, by their places, as its blocks are read, and makes the kept cells' coordinates again from their tuples (a grid of one block keeps the cells read); a grid with a calculated member works out its cells where they are wanted instead of holding each before NON EMPTY; both read in blocks of a million cells. Every cell's coordinates and value were held until NON EMPTY had seen them all: a grid of 3 million cells that keeps 10,000 held 172 MB at most, now 71 MB (240 MB, now 151 MB, with a calculated member beside each row).
- Storage: a run built from a known number of cells (a freeze, a prepared large write, a relayout or a widening) grows its packed words to the size the blocks so far project for the whole run, not by doubling: it held up to twice its words while built, and the old and the new words at once at each doubling. A run of 300,000 keys of 49 bits grew twice and held at most 6% more room than its words (by doubling: 16 times, to 14% more here, up to twice in general). A run loaded from an image's frames (a shard snapshot, an image without run files) gives back the room its arrays grew to as frame after frame was added (up to twice its cells, kept for the life of the run).
- Dimensions: an element names the hierarchy owning it (a consolidation) in four bytes, a place in a table of the names kept once for the process, where it held the name itself: 24 bytes an element, it took 40 (32 MB less for a dimension of two million elements). Images write the name as before.
- Cubes: the recent changes kept to bring kept totals and slices up to date list each cell by its packed key (a key too wide for the packing stays boxed), with no allocation of its own: a shared boxed key was held in the index and in the cell. About 32 bytes less a changed cell of six dimensions, 16 of four (by the sizes of the structures: 56 bytes a cell's key and index entry, where 88 and 72).
- Checkpoints: a sandbox cube whose batches write a cell more than once is written from its batches too, each cell once with its latest value: only the cells of the batches written after the first (or after the pieces it was opened from) are looked up by their coordinates, and a cell of the first is passed over where a later batch writes it again. A list of every cell's latest value was made first. A sandbox of 300,000 cells with one written again took 54.0 MB at most to write, now 3.1 MB.
- Checkpoints and shard snapshots write each element order the stores are keyed under once an image, the stores of cubes sharing a dimension referring to it: each cube's tables were written whole into every image (4 bytes an element: a dimension of 2 million elements in 40 cubes wrote 320 MB into every checkpoint, now 8 MB, by the format).
- Rules: a kept set of the cells a rule can make non-zero, brought up to date after a write, has the new cells added in place where no query holds it, the cache letting go of it for the version before: the cache kept it for that version, so it was copied whole at every update and both copies kept (in the random rules test, all 76 updates that added cells copied the set, now none; a set of 4.25 million addresses is 68 MB, held twice and copied at each write). A query of the version before that asks for the set after works it out again.
- Storage: a cube whose keys do not pack into 128 bits is loaded from an image holding its cells' ids one after another (and their values beside), where each cell had a boxed key: 28 bytes a cell of five dimensions while loading, where about 50 (by the sizes of the structures), and no allocation a cell.
- Clusters: the cells a node reads from another (the cells rules read ahead for a block, MDX reads ahead of a grid, a spreading's cells, single cells) are put in one block of ids where they are listed, and that block is what goes to the wire (`saltydb_core::places::Places`; the leaves under a total come back as `LeafCells`): each cell's ids were first copied into a list of their own, the rules' read-ahead copied every list once more, and the block was made from the copies.
- Transactions: a view or a subset made in a transaction that writes cells (as a process makes the view it then zeroes out) leaves the cells held once, as the cells written, and is published with them when the transaction commits: from such a change on, every cell written was kept as an operation and as what it does to the cube both, and the commit staged them all again. A million cells written to zero after a view was made held 124 MB once staged and 214 MB at most at the commit, now 25 MB and 41 MB, as without the view.
- Transactions: with `Engine.LogOldValues`, what the cells held before is read into the log record as it is encoded: a list of every cell written, with its old value and a coordinate list of its own each, was made beside the cells first.
- Logs and clusters: the cells of a write are encoded into one block of the size they take (worked out first), where their coordinates and values were written into blocks of their own and then copied into a third: twice the block at once, for a large write.
- REST: `UpdateCells` and `Update` of a cube, a cellset's `UpdateCells` and a `PATCH` of its cells read their body update by update as it comes: the whole body was a tree of values first (15 to 20 times its text), held until every cell was resolved. A body that is not JSON is still refused as such wherever it goes wrong, and otherwise the first update refused is the answer. 10,000 updates (0.49 MB) held 9.3 MB at most, now 2.2 MB.
- Transactions: the cells a transaction holds as the cells written go to a file of their own from a million on (1,048,576; it was 8 million), in frames of 262,144 cells, where their log record was encoded whole, copied among the records to write and read back whole on replay. Two million cells written in a transaction replayed holding 381 MB at most, now 62 MB, and the log keeps about 12 MB less after the commit (its buffer for the records it writes to the file keeps the room a large record took); the commit itself 75 MB at most, now 70 MB, in about the same time (the runs on a loaded machine did not tell them apart).

### Faster

- Single cells read through the database one at a time (an MDX query's cell it did not read ahead, a spreading's value, a rule's read routed through the database) are read without a block of places and a list borrowing them made for each (two of the three allocations a cell; the list of one value read is still made): a million reads 920 to 820 ms.
- `Engine.LogOldValues`: what the cells a transaction holds in its overlays held is read once a cell as the record is encoded, under one hold of the cube's lock for 4,096 cells, where it was read at each pass the encoding makes (twice to four times, a lock each): a commit of 400,000 cells 528 to 325 ms.
- Large transactions: the file a transaction of a million cells or more spills its cells to is written and synced before the commit takes the database's gate and the cubes' commit locks (unless `Engine.LogOldValues` puts old values beside them): with a view made beside 1.2 million cells, a writer of another cube waited at most 150 ms for the commit, now 6 ms.
- Commits on disk before they return (`Storage.SyncMode` `Always`, the default): the writer about to sync the log sleeps while it waits for the others whose records the sync is worth waiting for, and the write that brings the last of them wakes it; it kept a processor busy for the whole wait (up to a millisecond a sync). Writers at once, 1 to 12 threads on one database, a cube each and a database each, in four alternated runs each: commits a second the same within the disk's own swings (a median of 1,400 against 1,310 over the 30 measurements), processor time a thousand commits about a tenth less (a median of 296 ms against 337); `writers_at_once` with `SALTYDB_CONC_SYNC=always`.
- Totals of stored cells summed by looking their leaf combinations up (4,096 or fewer, or fewer than an eighth of the cells a scan would visit) ask for the block of the store's key filter sixteen combinations ahead, as writes do: 4,000 totals of 400 combinations each over a cube of 10 million cells, whose filter is larger than the processor's cache, 255 ms to 191 ms (the median of nine rounds each, in alternated runs; `totals_looked_up_over_a_large_key_filter`).
- Rules: of the parts of a product, a part made of stored cells (`DB('Demand', !Product, !Plant, !Month)`) narrows the many keys another part listed (more than 16,384) by looking each key's cell up, where listing it would make more keys than there are, or a sample says it leaves out an eighth or more: what parts take of every material in every plant and month is no longer worked out where nothing is demanded (the supply-chain reproducer, 100 materials: 2.6 times fewer cells consolidated, 567,000 to 215,000 for what was used every month; the same totals).

### Added

- Docs: how to send the audit log to a log collector with an agent that follows its files (the line format, the files it is put aside into, what to keep), in the security document.
- Security: `POST saltydb.ForgetUser` replaces a deleted user's name by a stand-in made for the occasion in the audit log (its chain made again, so it still checks whole; a broken one is not rewritten, and one whose files cannot all be written again is left as it was; the name in an object name only in the entries of users and refused requests, so a cube, dimension or process of the same name keeps its own), in the event log's files the server is no longer writing and as the author of annotations, and writes what it did to the audit log without the name; `saltydb.PurgeDeleted` then drops the log segments that still hold it.
- Security: `Security.PasswordHistory` refuses a user's last passwords (REST and `AssignClientPassword`), `Security.PasswordMaxAgeDays` refuses a Basic sign-in with an older password, and `Security.MaxInactiveDays` disables an account unused for longer at its next sign-in; all off by default, the only administrator never refused or disabled by them. Each user keeps when the password was set, when the account was last used (a sign-in noted at most once a day) and, as many as asked for, the hashes of earlier passwords; `saltydb.AccessReview` shows `LastActive` and `PasswordSet`.
- Security: `Security.ReauthMinutes` (off by default) asks for the credentials again before a sensitive change: a session whose user gave them longer ago than that may not change users, groups, memberships, security cells or the rules of control cubes, or application tokens, take a backup or a purge, change cluster nodes, or change the configuration while the server runs (`401` with a challenge); sent again with the request, they let it through.
- Security: `Server.TrustedProxies` names the reverse proxies in front of the server (addresses or `address/bits` networks); a request from one of them is taken as from the client its `X-Forwarded-For` names. Wrong passwords then hold off that client, not every user behind the proxy, and the audit log and the access line name the client's address. The header is never read from anyone else.
- Security: requests refused for their user's rights (a change of the model by a user who may not make it, answered `400` as the reference server answers, or a `403`, an administrator acting as a user it may not act as among them) are written to the audit log with the method and the path (`Refused: POST Groups`), ten a minute for one user and the rest counted. The access line of each request in the event log names its user and the client's address.

## 0.9.0-beta.23

### Added

- REST: `POST Cubes('c')/saltydb.StorageAdvice` gives the bytes a cell's key and value would take with the cube's dimensions in other orders, fewest first (every order for up to five dimensions, else each dimension moved to either end), worked out on a copy of at most 65,536 cells while writes go on. Advice only: nothing changes.
- Processes: `Processes.ExecuteCommandInheritsEnvironment` (on by default, as on the reference server): off, a program `ExecuteCommand` starts has only what a shell needs to find programs, not the server's environment and the credentials it may hold.

### Less memory

- Storage: a block of 128 values that are whole multiples of a power of ten up to 10^-10 is packed as scaled integers, where it was up to 10^-4: rates, exchange rates and shares to five places and more took eight bytes a value as plain doubles (a block of exchange rates to five places now takes under four).
- Dimensions: a hierarchy names its consolidations alone; its leaves are the dimension's, named there once and found in the hierarchy by membership, where each hierarchy (the `Leaves` hierarchy among them) held every leaf it has again: a dimension of 200,000 leaves in two hierarchies holds 207.5 bytes an element, not 305. (`Hierarchy::find` gives way to `Dimension::find_in`.)
- Dimensions: the leaves of a consolidation whose leaves all count once, as nearly every one's do, are held as their ids alone, four bytes a leaf where a weight beside each took sixteen, and consolidations over the same leaves (a total of one child, the same rollup in another hierarchy) share one list: the leaf lists of every consolidation of a dimension of 200,000 leaves in two hierarchies take 2.2 MB, not 12.8. (`LeafWeights` is read with `iter`, `ids`, `get`, `weight_of` and `position`.)
- Logs: the numbers of a cell write that are all whole multiples of a power of ten up to 10^-10 (amounts, prices, rates) are logged and sent between nodes as those multiples, a variable number of bytes each, read back bit for bit: an amount from 1 to 63 takes one byte where it took four, 1234.56 three where it took eight. Older frames read as before.
- Storage: a cube laid out anew in hierarchy order packs its keys with fields sized for the elements of each order with a third more room (where widening ahead of need starts), not the room for twice as many they were first given: one bit less a position where a dimension holds between half and three quarters of a power of two elements. A key written meanwhile for an element beyond the tighter fields drops the work, as other changes do.
- Storage: the oldest sorted run of a cube, which holds most of its cells, keeps no Bloom filter of its own: the cube's key filter answers for it, and copies of the cells a reader holds share that filter where each took nothing (a copy written to takes one of its own). 1.25 bytes a cell less, 6.7 bytes a cell in all where it was 7.8 on the 10M-cell measure, with point reads unchanged; run files on disk lose the same. Keys packed with wider fields build the new key filter as they go, and a checkpoint writes a key filter a piece at a time, not from a copy of it.
- Server: the memory the rule engine keeps its sets of non-zero cells and of single statements in follows what the databases hold (16 and 8 bytes for each stored cell, at least 64 MB and 32 MB, worked out again every 10 seconds) where it was a fixed 256 MB and 128 MB: a small model with large rule cubes was held to twice the reference server's memory. `Server.RuleSetCacheMb` and `Server.StatementSetCacheMb` still fix them when set.

### Faster

- Rules: a rule that reads another cube at an element named by text cells (a tariff taken
  from a key with `SUBST` and `SCAN`, or a code cell) is read by the kernels. The name is worked
  out once per cell and shared by references written the same, where the whole reference went
  to the general evaluation: 12,000 meter-months' bills and fixed charges in 0.08-0.14 s, not
  1.65 s, on one thread.
- Rules: a grid of rule cells that reads small totals of a cube without rules of its own
  (stored cells, or feeders alone) sums those totals once per version of that cube, not on
  every read: a grid of 2,400 cells over 31-day windows, read again, 5.4 ms where it was 19 ms
  (debug build). A write to the cube gives it a new version, whose totals are summed again.
- Rules: rules saved again with only comments, spacing within a line or the feeders changed
  keep the totals worked out from them (the same text keeps the compiled rules too), where
  every save let them go and the next totals took 0.65-0.85 s cold.
- Rules: which statement covers a total is answered to many readers of one cube at once: 14 to
  20 million answers a second from 8 or 12 threads, where one lock held them to 2 to 3 million
  however many there were.

### Fixed

- Transactions: a run (or any transaction) that added an element and wrote its cells, committed after another writer added an element to the same dimension, put those cells at the other writer's element, live and in the log (both elements had the same id in their own models). Its cells, increments, texts, sandbox writes, annotations and spreading holds now follow the elements they named, by name, when its commit is staged again on the changed model, and the log holds them as committed (a hold held the other writer's element too). On a cluster, its writes of attribute and control cubes, sandbox writes, annotations and holds landed there as well (an attribute value of a run's new element went to the element another node added), and one naming an element another writer deleted failed the commit whole: they now go to the catalog with the names of the elements they named, in the run's order among its model changes, and the catalog follows them by name where each stands, so the run ends as on one node. Its cell writes of data cubes leave out the cells of elements and cubes the run itself deleted later (a cell of an element it deleted and added again landed on the element added again), and go to their shards with the type and hierarchy of each element named, so a cell of a leaf another writer made a consolidation, or deleted and added again as a string, is left out and the rest commits, as on one node (by name alone, the run's shard write was refused whole, or its value written into the string element). Each cell goes by the ids it was written with, so text cells of two consolidations of one name in two hierarchies stay two (by name, both went to one of them). A transaction whose operations could not be staged again on the model it began on was sent with the ids of its own model, for whatever elements have them now; it commits nothing now and says its cell addresses could not be followed.
- Clusters: a transaction's writes into sandboxes, its holds and a shard's prepared writes weighed one operation each, whatever their cells, and went as one consensus entry however large (see [docs/storage-and-recovery.md](docs/storage-and-recovery.md) on why an entry's size is bounded); they weigh their cells now, and are cut into pieces as cell writes are.
- Transactions: a transaction that set an annotation and deleted it failed its commit when another writer had changed the model meanwhile, saying its cell addresses could not be followed; it commits now.
- Transactions: a run that wrote cells of an element another writer deleted meanwhile failed whole at its commit, with an error naming the element by an internal id. Those cells go to the element of that name in the model at the commit if there is one (deleted and added again meanwhile), else they are left out (the delete would have purged them); the rest commits, and a write naming a deleted element says which (`'Depot:East'`). The same holds for a transaction that only wrote into sandboxes (it was checked against the model as it is and failed whole) and for spreading holds (a hold of a deleted element failed the commit whole). See [docs/processes.md](docs/processes.md#commit-and-rollback).
- Rules: a row of operators at the limit (about 2,000), read for a total through the kernels, ran a thread of 1 MB of stack off it, which ends the server (the kernels' index of the expression, among other walks of it a level at a time, asks for no room as it goes). An evaluation now keeps room for the rules' longest row before it starts, as their compilation does.
- Asynchronous requests: a result is kept for `AsyncResultRetentionSeconds` from when its request ended, where it was from when it was sent: a request that ran longer lost its result to the next `respond-async` request, before anyone read it. A result past its retention is no longer served (it was until another job was started), and results past `AsyncResultMemoryMb` are let go oldest finished first.
- Asynchronous requests: a result is its sender's and no other user's of the same name: a user deleted and made again under the name read the first one's results. A deleted user's results are never served.
- Asynchronous requests: the message of a result for a request with `odata.metadata=none` names its content type once, the type the answer given at once has (it gave the default type, then that one).
- Asynchronous requests: the `Location` of a `202` counts the slashes of the address as sent, so a key with a `/` in it (quoted, or as `%2F`) no longer leads one level too high, to a `404`.
- Asynchronous requests: results of 1 KB or more go compressed to clients that take it (`CompressResponses`), in either form, as the answer given at once does.
- Asynchronous requests: a job deleted while it runs holds its place until its work ends: deleting running jobs let any number run at once past `MaxAsyncJobs`.
- Cluster: a heartbeat of an old term, which the consensus refuses, counted as word from the shard's leader, so a copy out of touch with it served reads again for a second; only an append the consensus takes counts now, and a late one no longer lowers the position recorded as committed.
- Cluster: a peer asking for the leaves under element ids a dimension does not have (out of range or removed) panicked the thread serving it, which closed the connection unanswered; it is answered not found, as cells read by such ids are.
- Cluster: the refusal to start on a vote or purged-position file that cannot be read gave a bare decoding error; it names the file and what to do, as that of a damaged consensus log does.
- Cluster: a frame of zeros in a consensus log passed its length and checksum and refused the start with a bare decoding error; zeros at the end are cut away as a write cut short is, zeros before whole entries refuse the log naming the file and the offset, as does an entry that cannot be decoded.
- Cluster: a shard's snapshot installed on a node whose catalog did not have its cubes yet (made, made again or moved while the node was behind, and the catalog's snapshot still to come) dropped their cells on that node for good, its shard log going on after the snapshot; the node answered null for acknowledged cells. A shard snapshot now carries the catalog position it was taken at, and its install waits for the node's catalog to reach it (a cube move waiting for that shard's copy is let through).
- Cluster: a node stopped while it installed a snapshot started with its consensus log purged past what its database held (the purge was recorded as the install began), and its group stopped at every start. The purge is recorded once the install is done; a log left with a gap by such a stop is closed at the start. Entries appended after the snapshot while it is installed (a leader elected meanwhile sends them) are acknowledged only once the install is done: a stop before that cut them at the start though they could have made up a commit's quorum. Until then the group on that node refuses consensus messages at once (each would wait there with a thread, as many as its leader tried again; told by a flag kept beside the group and read without a lock, so no heartbeat or replicated write waits on a lock more for it), a shard group with no other member for a quorum takes no writes, and a node stopped meanwhile refuses the entries held, starts no group more, and does not report the group as stopped by an error.
- Storage: run files written while a data folder had no checkpoint (taken from a snapshot being installed, or written by a snapshot built or the first checkpoint) were refused at the next open when the node stopped before a checkpoint named them ("holds run files but no checkpoint"). They are listed first (`runs.unnamed`) and removed at the next open, which starts from the logs.

### Changed

- Storage: the bytes a cube's cells take, as `Cube::storage` gives them, count the store's key filter (1.4 bytes a cell on the 10M-cell measure, which said 6.4 bytes a cell and takes 7.8); `Cube::footprint` gives them part by part (keys, values packed and plain, block headers, Bloom filters, zone maps, key filter) with the value and key blocks counted by bit width.
- TLS: rustls 0.23.48, still with the ring provider, which that release deprecated for its want of post-quantum key exchange: it stays, as the provider of fewest dependencies, until a pure-Rust one with ML-KEM is ready. Every TLS connection of the server takes its cryptography from one place (`tls::crypto_provider`).
- Libraries: serde 1.0.230 (1.0.229 was withdrawn from the registry). argon2 0.6 (password hashes: random bytes for keys, secrets and ids now come from ring's system generator), rcgen 0.14 (node certificates of a cluster), windows-sys 0.101.

## 0.9.0-beta.22

### Faster
- Rules: an `IF` whose test waits for totals still to be fetched has the totals of both ways
  on asked for in the same round, and the statements on the way round a chain (a closing balance
  that adds a month's movements to its opening, which reads the closing before it by name) are
  kept apart with it. A month's payment took the closing balance before it when the month
  billed nothing: while the bill waited for its energy the months before were not gone into, so
  each month back took a round of its own, 38 of them, each working the bills out again; and the
  closing balances were given up with the other rule cells, to be worked out again by the next
  total. Year-to-date totals of balances and bills over 40,000 meters, 65 s to 43 s, each bill
  worked out once where it was three and a half times on average.

- Rules: a product with a factor of 0 is 0 without the other factor worked out when it comes
  second, and a factor still being fetched no longer has a second factor that the general
  evaluation answers worked out beside it. A bill's rate, looked up through a key put together
  from text cells, was looked up for every meter with no energy to price: year-to-date totals of
  balances and bills over 40,000 meters, 149 s to 73 s; the closing balances of the first 2,000
  meters, 7.5 s to 4.0 s. An error cell times 0 is now 0 in either order (it was an error cell
  when it came first), a deliberate deviation listed in the compatibility notes.

- Rules: a statement for leaves that names one element and hands no cell on (`['Budget'] = N:
  STET;`) leaves the statements after it none of that element's cells, so they no longer list
  them as cells that can hold something. A report's top cell over two versions of every meter
  for 60 months listed 1.9 million cells of a version no statement after it is asked for: 52 s
  to 37 s.

- Rules: a rule that reads small totals of another cube whose leaves are themselves worked out
  from totals of a third has those totals read together, from the cells that can hold
  something, once the leaves are seen to wait for them or to be mostly empty and costly. Each
  leaf under each total was worked out, the empty ones too: a report reading the bills of the
  27 meters under each of 1,365 substations for 12 months worked out 436,000 bills for the
  60,728 there are, 31.6 s where it now takes 3.8 s. Where the leaves hold something or cost
  little they are walked as before.
- Rules: `ConsolidatedMax` and its kin asked for one total after another (the highest bill of
  the meters under each substation, month by month) list and read the cells of a month once
  for all of them. Each listed its own and read them one by one: 1,537 such figures over a
  year took 116 s and take 9.7 s.
- Rules: the cells of a balance carried forward (a statement that reads its own cube by name,
  at the month before) are kept apart from the others a read works out, and stay when those
  are more than a cube keeps. A read that worked out more left nothing, and the next total
  walked every chain back to its first month: closing balances of 40,000 meters at twelve
  months, each four years of months back, did not finish in fifteen minutes and take 136 s.

### Less memory

- Rules: year-to-date totals of balances and bills over 40,000 meters raised the server's
  peak from 2.6 GB to 5.6 GB; they now raise it from 2.3 GB to 2.5 GB (the reference server
  peaks at 2.3 GB), in 65 s where they took 73 s:
  - The threads of a scan add to one table of the cells' sums, in parts behind locks of
    their own, instead of a table of every cell each: 8.2 million band totals were 131 MB a
    thread, 1.6 GB on twelve.
  - The totals the kernels of a rule fetch together are read at most 262,144 at a time:
    a read holds a few tables of its cells while it lasts, and 8.3 million in one read held
    2.3 GB of them at once (in parts of a million the peak was 90 MB higher).
  - The slices that work out more than 65,536 of those totals at once are not kept besides
    (the kernels keep the values): each group held its cells, tables and sums, 0.7 GB, while
    the next was worked out, and the last one after the query. Those of fewer are kept, to
    be brought up to date after a write.
  - The totals the kernels fetched are kept by their address packed into 64 bits where the
    cube's ids fit (285 MB for 13 million, about 700 MB boxed).
  - The rule cells and totals a kernel remembers are capped at what fills a table, not at a
    power of two: one entry more doubled it, 86 MB a thread where it is 43 MB now.
  - The rule cells and totals a kernel remembers, and those a cube keeps for the next, are
    kept by their address packed into 64 bits where the cube's ids fit: 17 bytes a slot
    where an address of six elements took 41 (the kernels held 527 MB of rule cells and
    369 MB of totals between them).
  - A total the kernels fetched is read where the fetch keeps it, not copied into each
    kernel's own totals besides.

## 0.9.0-beta.21

### Fixed

- Rules: a statement that is zero where the cells of its cube it reads are zero, as long as a
  value of another cube keeps its sign, is known to be:
  `MAX(0, ['Hours'] - DB('Rates', !Shift, !Period, 'Threshold'))` is worked out once for each
  shift and month with no hours, and its cells are those with hours unless a threshold is
  below zero. Such a statement counted as non-zero anywhere: a total over it worked out every
  leaf beneath, and one over 646,704,000,000 leaves was refused after ten seconds.
- Rules: `ROUND` takes a number for its decimal value, as `ROUNDP` does and as TM1 does: a
  half that multiplying left a hair under (0.282 * 1.0125 * 100000 is 28552.499999999996)
  rounds up. It rounded down, and a rate rolled forward from it was a hundred-thousandth off
  in every month after.
- Rules: `[area] = STET;` written without `N:`, `C:` or `S:` keeps the text cells of its area
  too, as in TM1. They went on to the next statement for text.
- Rules: `ConsolidatedCountUnique`, asked without leaving the empty cells out, counts every
  leaf under the element, the ones the total takes at weight 0 as well, and none where the
  element is itself a leaf, as TM1 does.

### Changed

- MDX: a query's tokens are made as the parser asks for them, from the bytes of the text,
  instead of all at once from a copy of it. Parsing a query that names 400,000 members
  (13 MB) takes 98 MB beside the text, down from 313 MB, and 260 ms, down from 368 ms; a
  small query parses in the time it did. What is refused, and the words it is refused with,
  are unchanged.

### Less memory

- MDX: the names of a query are kept as places in its text, not each as a string of its own,
  and what a query keeps of a member it names is smaller: a query naming 400,000 members
  keeps 48 MB beside its text, down from 98 MB, in a quarter of the allocations, and parses
  in 151 ms, down from 263 ms; a small query in 3.1 µs, down from 4.2 µs. The text of an
  `ExecuteMDX` request is shared with the query read from it instead of held a second time.
- Processes: an MDX view used as a data source gives its records as they are read instead of
  all made before the first: a view of 2.25 million cells takes 135 MB to read where it took
  390 MB.
- MDX: `NonEmpty` and `NonEmptyCrossJoin`, where the cells do not narrow the product, test it a
  block at a time (it was made whole first, up to twenty million tuples), and with a limit the
  walk ends at the limit: the first 10 of a product of 2.25 million take 6 MB and 9 ms where
  they took 126 MB and 200 ms; all of it, 7,500 holding a value, 204 MB where it took 295 MB.
  `NON EMPTY` walks the combinations of the other axes without listing or copying them (235 ms
  where 3,000 combinations against 1,500 tuples took 343 ms), and `Generate` keeps what it has
  seen without a copy of every tuple (2.25 million tuples in 1.6 s, was 2.3 s).
- A write into a sandbox by a user who is no administrator is checked in place, not copied
  whole to be checked.
- `$batch`: each request of a batch reads its body from the bytes received. The payload was
  read into a tree held until the batch ended (fifteen to twenty times the bytes of a batch of
  cell updates) and each body written out of it again: reading in a batch of 2,000 requests,
  108 MB, takes 1.4 MB where it took 821 MB. What a batch is refused for, and when, is
  unchanged.
- A cube's key filter is read from its file a piece at a time when the server starts or a
  snapshot is installed, not the file whole and then copied.

### Faster

- Rules: the cells of text of a block read the numbers their statements use together, as a
  block of numbers is read, before each is worked out: a text over four figures that are
  totals of two other rule cubes, for 1,501 elements, takes 2.9 s where it took 31 s.
- MDX: `NON EMPTY` over a cube whose rules calculate finds its tuples from the cells that can
  be non-zero from 16,384 tuples on (it was a million, as for a cube without rules, and under
  it every tuple's formula was worked out): a bill for each of 40,000 meters over 12 months,
  61,210 of them non-empty, takes 1.9 s and then 45 ms where it took 15.7 s every time.
- Rules: `ConsolidatedCountUnique` without the empty cells left out reads no cell (the
  dimension gives its answer): the meters under each of 1,507 totals took 2 s to count.
- MDX: a member a query names is found again by where its name stands in the text, its
  letters not compared: 20,000 cells of a member counting 300 members written out take
  124 ms where they took 160 ms.

## 0.9.0-beta.20

2026-12-05

### Fixed

- Clusters: a node that applied a rule change (or a lock) before a cell write the leader had
  taken earlier refused the write, and its copy of the cube lacked those cells from then on
  while the leader held them; reads answered by that node were wrong. What a node applies
  from a shard's log is no longer asked again about rules or locks.
- Clusters: the same for the cells of a transaction over several shards, which a node that had
  rules or a lock set since dropped when it applied the commit.
- Clusters: a node that had applied a change making an element a total (or changing it between
  number and text) before a write to a cell at that element refused the whole write and lacked
  its other cells. That cell alone is now left out.

## 0.9.0-beta.19

2026-12-05

### Faster

- A cube whose rules calculate nothing (feeders alone, as the cubes other cubes read have
  them) is read as a cube without rules, its totals in one pass over its cells: 1,500 totals
  over 130,000 stored cells take 31 ms where they took 444 ms.

### Fixed

- Clusters: a replica that had fallen behind could make a snapshot it was building current
  over a later one it had just installed from the leader, after its log was purged up to that
  one; consensus then stopped the node. A snapshot built behind the current one is not kept.

## 0.9.0-beta.18

2026-12-05

### Added

- The audit log records the programs processes start with `ExecuteCommand`, and the attempts
  refused where it is switched off: the user, the process, the program and the length of the
  command line (not the line, which may hold a password).

### Faster

- Rules that read another cube at a place a cell holds (`DB('Curves', .., DIMNM('Age', ['Months
  on Book']), ..)`: a curve read at a loan's age) are worked out by the block evaluator: the
  first read of three million such cells takes 1.7 s where it took 4.2 s.

### Fixed

- Clusters: cells of a query worked out on the pool's threads read cubes that other nodes hold
  through the router, as the rest of the query does. They read this node's copy of them.
- `TransactionLogEntries` read while changes are written and checkpoints taken: a log segment
  that a checkpoint takes meanwhile, one that is being made and a record on its way into the
  file are no error. (The latest entries answered 500 with a gap in the log.)
- Cluster: a vote or purged-index file that is there and cannot be read stops the node from
  starting. It was read as nothing kept, and a node could then vote twice in one term.
- Sign-ins: requests with credentials wait for their check without holding a thread of the
  pool queries run on (`503` past 4,096 waiting); refused sign-ins of one address are written
  to the audit log up to ten a minute, the rest counted; a full table of slowed-down names
  keeps the holds in force (it was emptied whole).
- Audit log: a line that was not written whole (a failed write, a stop in the middle of one) is
  taken off before the next entry; the chain check reported a break there with nothing changed.
- Processes kept to their file directory: a file is checked by where it is once it is open,
  not by its name alone, and a file opened to write is emptied only after that.
- Processes: `ProcessReturnCode`, declared with `NumericGlobalVariable`, holds what the last
  process called with `ExecuteProcess` ended with, as in TM1. It was declared and stayed 0.

### Changed

- Texts compared in MDX (`=`, `<>`, `<`, `<=`, `>`, `>=`, `CASE ... WHEN`) are told apart by
  case: `"north" = "North"` is false. A deliberate difference from TM1. The new setting
  `Engine.MdxCaseSensitive` (on by default) set to `false` compares without regard to case, as
  before and as TM1 does. `Order` and the finding of names are as they were.
- The example configuration switches `Processes.AllowExecuteCommand` and
  `AllowFilesOutsideDirectory` off for its databases. The server's own defaults are unchanged.

## 0.9.0-beta.17

2026-12-04

### Faster

- Readers beside writers: a cube keeps as many slices as its readers read (it kept eight, and
  the others were summed again after every write), a slice is brought up to date from the
  cells written since, and a reader of an earlier version works back from what is kept. Eight
  readers beside writers resting 5 ms between writes read 6 times as much a second (16,670
  against 2,742), the slowest hundredth in 3 ms, was 15 ms.
- A cube's recent changes are kept by cell: finding what was written since a version no longer
  goes through every write, and a cell written over and over stays covered.
- Twelve writers of single cells in one cube commit 1.9 times what one does (was 0.8): a
  writer tries the cube's lock again for a moment before it sleeps.
- Balances carried from period to period through totals of another cube (stock that opens with
  what the month before closed with, less what was used): the first read of 36 months of them
  takes 1 s where it took 8 s, and of the last month alone 0.5 s where it took 5.5 s.
- `TransactionLogEntries` asked for its latest entries (`$orderby=TimeStamp desc` or `LSN desc`
  with `$top`) reads the end of the logs alone: 0.1 s where it took 7.6 s over 21 MB of log.
- Dimensions over REST: elements listed with their parents or components are written 3 times
  as fast (20,000 with their parents in 45 ms, was 143), and a hierarchy or dimension read whole
  with its elements 2 to 3 times as fast from 2,000 elements on.

### Fixed

- A debugged process given a command could be read as running with the frames of its pause
  still shown.
- An MDX text holding an `@` that no name follows was read without end, taking memory until the
  server stopped. It is refused as a syntax error.
- A hierarchy or a list of 50,000 entities or more, asked for with an expansion that cannot be
  made (a name its entities do not have, a filter that fails), was answered 200 and broken
  off. It is refused before anything is sent.
- A list of 2,000 elements or more asked for with `odata.metadata=none` showed entity tags.

### Changed

- Dependencies brought up to date (37 within their versions; parking_lot 0.13, base64 0.23,
  brotli 9, windows-service 0.8).

## 0.9.0-beta.16

2026-12-03

### Added

- Who changed a cell, and from what: old values in the change log with `Engine.LogOldValues`.
- Secrets in the configuration are sealed with a server key kept apart from the data; on Linux
  the key can be kept in the kernel keyrings.
- Diagnostic switches can be switched while the server runs, and write to the event log.
- A debugged process run is listed among the running work and can be cancelled there; error
  logs of a debugged run are stored when it ends by its timeout or a cancel too.

### Faster

- Many readers of one cube no longer queue for its caches on machines of many cores (caches
  and kept totals are striped by cell).
- A query takes the snapshot of its cubes without their commit locks when no write lands
  meanwhile.
- A total brought up to date after a write takes the large totals of other cubes from what
  those keep, not leaf by leaf.
- Twelve writers, each in a database of its own, commit 2.8 times what one does (was 1.3): the
  writer of the log's pending records writes those that arrive meanwhile too.
- Filtered, ordered and counted cells are streamed; a stored query result is found without
  looking through every cellset kept.

### Less memory

- Caches keep cell keys packed and slices flat; a slice too large for the budget is not kept.
- One user's queries are held to their share of memory.

### Fixed

- A total brought up to date after a price was written could read a cube between as it is now,
  not as it was: wrong values.
- A request refused before its body was read left the client a connection the server had
  dropped: its next request was aborted.
- A native view's subset expression ending in an MDX line comment commented out the brace
  after it.
- A subset made or deleted changed its dimension's version; set operators compare elements.
- Two starts of one shard's consensus group at once wrote the same files and stopped the shard
  on that node.

### Changed

- Calls out use the system's certificates alone, with no bundled root list (36 crates fewer in
  the Linux build).
