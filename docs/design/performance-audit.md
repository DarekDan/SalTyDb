# Performance audit

A review of five sections of the architecture for performance gaps, each read against public
sources (papers and the documentation of other engines). This page records what was found, what
was fixed and measured, and what is still open. Every finding has been taken up since: measured,
then fixed, or left open with the measurement and the reason. Two of them did not hold when
measured, and are listed as such.

Measurements are from the development machine, release builds.

## Fixed

| Finding | Before | After | Measured by |
| --- | --- | --- | --- |
| `$batch` parsed every large (streamed) sub-response into a value tree and wrote it out again, on one thread | four 1M-cell responses in one batch: 2.4 s (one by one: 0.47 s) | 0.23 s | `rest_cellset_times` (`--test streaming`) |
| `Order` keeping the hierarchy (`ASC`, `DESC`, no flag) searched the whole set for every ancestor of every member | 30,000 leaves: 4.2 s | 0.12 s | `large_set_functions` (`--test query_perf`) |
| `Except` and `Intersect` compared every tuple with every tuple | 30,000 by 15,000: 412 ms, 485 ms | 26 ms, 27 ms | `large_set_functions` |
| A process's dimension changes were applied one at a time, each copying the dimension, and each queued change copied the model (two references were held across the call) | 40,000 elements and edges: 14.2 s, growing with the square | 0.15 s, linear (3.8 µs per element) | `process_builds_a_dimension` (`--test query_perf`) |
| A transaction walked all its staged operations on every cell read (`CellGetN` after many `CellPutN`: quadratic) | not measured | 4.7 µs per put-and-get at 500,000 iterations, flat | `process_loops` |
| Finding a consolidation's closed form walked every rule statement and counted the cell's leaves in each | first read of a consolidation under 2,000 statements: 86 µs (stored), 136 µs (rule cells) | 6.4 µs, 17 µs | `many_statements_read_times` (`--test rule_shapes`) |
| A cached slice containing the requested cells was found by searching it for every cell, under the cube's slice-cache lock | quadratic in the cells | one lookup per cell | not measured |
| An idle store merged all its runs into one, so a few cells written to a large cube rewrote the cube (made worse by sorting idle buffers into runs) | every idle period after a write | the oldest run is left alone while everything newer is under an eighth of it | `idle_stores_merge_to_one_run` |
| No group commit: with the default sync mode every commit synced the log by itself, under the log's lock, the cube's commit lock and (model changes) the gate all writers pass | 16 writers on one cube: 1,210 durable commits/s, the same as one writer | 11,157/s (see [storage-and-recovery.md](../storage-and-recovery.md)) | `durable_writes` (`--test query_perf`) |
| One calculated member sent the whole grid down the cell-by-cell path and switched off the sparse zero suppression of crossjoins | 2,000 rows x (20 consolidated columns + 3 calculated): 3.9 s first read, 71 ms after (28 ms and 7 ms without the calculated columns); `NON EMPTY` over 4M row tuples with one calculated column: 46 s | 32 ms and 9 ms; 0.15 s (see [mdx.md](../mdx.md#calculated-members-and-named-sets)) | `calculated_members_grid` (`--test query_perf`) |
| Element names were folded into two allocations per lookup; the write path built the cube's dimension list per cell; messages to other nodes were cloned by encoding and decoding them; the response stream's buffer regrew for every chunk | | | `process_loops` (`CellGetN` 1.93 to 1.74 µs) |
| `ExecuteProcess` compiled the called process, and copied its definition, on every call | a process of 20 lines called per record: 26.4 µs per call | 6.5 µs (compiled once per run) | `process_loops` |
| A process kept one operation and one effect, each with its own allocations, per cell written | 1M cells written one by one: 587 bytes held per cell, 7.4 s | 202 bytes, 5.3 s: consecutive writes to a cube join one operation (311 bytes), and a transaction of cell writes keeps its operations only, working out what they do again, 65,536 cells at a time, when it commits | `memory_per_cell_written` (`--test process_memory`) |
| Every MDX query walked each hierarchy it touched to number its levels | two cells of a cube over a dimension of 1M elements: 42 ms per query | 0.06 ms (the table is kept with the hierarchy until it changes; the first query pays 48 ms) | `small_query_over_a_large_dimension` (`--test query_perf`) |
| A snapshot of a cube of 1M cells or more copied its string cells and its write buffer, per query | two cells beside 1.1M numbers and 550K strings: 24 ms per query | 0.016 ms (both are shared with the snapshot and copied by the first write after one was taken) | `small_query_over_many_string_cells` |
| A scan read a packed key of every newer run for every cell it visited, several per run when the runs interleave | all cells of 14M in runs of equal size: 10 ns per cell with one run, 49 ns with three, 144 ns with seven | 9, 18 and 35 ns: a cursor per newer run keeps one block unpacked (10, 27, 57 ns) and takes its first steps without a branch | `scan_over_runs` (`--lib`) |
| Stored cellsets were bounded by count and age only (10,000 for 1,200 s) | a client that never deletes its cellsets could hold them all | `Server.CellsetMemoryMb` (1,024 by default): the oldest make room | `oldest_cellsets_make_room` |
| A consensus snapshot, an image of the whole shard, was built every 10,000 log entries however small | a shard of tens of GB written out after every 10,000 cell writes | once the group's log has grown by `Cluster.SnapshotAfterLogMb` (64) and by the size of the last snapshot, the rule checkpoints follow | `snapshots_follow_the_size_of_the_log` (`--test cluster`) |
| A command went to a consensus group as one log entry whatever its size, and the consensus library gives a follower one heartbeat (100 ms) to take an entry: one that takes longer to send, decode and log is sent again from the start, for ever, and a node logging it neither sends nor hears heartbeats | a transaction of 900,000 cells on three nodes: no quorum within 15 s, every time (90,000 cells in a debug build) | committed, and a replica that was down caught up from a snapshot, in 7.6 s all told: a command of more than 512 KB goes as several entries, a piece in each, kept by every node as they are applied and applied as one transaction with the last | `large_commands_commit_as_several_entries`, `lagging_replica_receives_the_runs_of_a_shard` (`--test cluster`), `pieces_are_applied_as_one_command` (`--lib`, server) |
| A shard's consensus snapshot was the whole shard written out as one image, kept beside the data until the next | 4.5M cells in five runs: 25.9 MB written per snapshot (5.7 bytes a cell: a shard of 30 GB, 30 GB), and as much disk held twice | 3.6 KB in 4 ms (15 ms when the key filter has new keys): a manifest that refers to the run files, and other names (hard links) of them; the runs it does write are the files the next checkpoint refers to. Sent to a replica it is one stream (25.9 MB written in 31 ms), installed there in 0.10 s with the files mapped as the stores' runs | `shard_snapshots_are_made_of_run_files` (`--test database`), `parts_read_as_one_file` (`--lib`, server), `shard_snapshot_of_a_large_cube` (`--test query_perf`) |
| A dimension that outgrew the bits its ids have in a cube's keys had every run of the cube written again where the write that overflowed stood, under the cube's write lock | 5.1M cells: 0.39 to 0.49 s with nothing reading the cube (77 ns a cell: minutes for a cube of tens of GB) | 1.9 ms under the lock: a cube of 262,144 cells or more whose dimension has used three quarters of its field is given a wider one (room for twice the ids) by a job of the maintenance thread, 0.31 s beside its reads and writes; the cells written and the runs made meanwhile are packed anew as the job is installed. A write that overflows a field all the same widens it in place, as before | `widening_ahead_of_need_keeps_cells` (`--lib`), `a_growing_dimension_gets_wider_keys_ahead_of_need` (`--test database`), `widening_cost` (`--lib`) |
| A grid of rule totals read again after a write asked of every cell what covers it and whether it has a closed form before it found the slice kept for the grid, and made the slice's tables anew | 2,000 by 20 totals of 100 leaves each (the rule reads another cube): 25 to 27 ms after one cell was written in either cube, 8.7 of them asking and 6.7 the tables; 20 by 20 totals of 10,000 leaves 0.9 to 2.4 ms | 9 to 10 ms (7.5 when nothing changed), and 0.45 to 1.4 ms: a grid of 256 cells or more is looked for among the slices first, and a slice keeps its tables | `totals_after_a_write_to_a_cube_the_rules_read` (`--test query_perf`) |
| A dimension predicate of a rule (`IF(DIMIX('Period', !Period) = 1, ...)`) was evaluated at every cell of a set it filters, the cells where one holds were listed with a vector apiece and sorted, and a set was mapped through a `DB` reference key by key the slow way as soon as one source element was read from two places | a balance rolled forward over 1,000 periods and 2,000 accounts, first read: 0.78 s, 0.55 of it finding the 2M cells that can be non-zero (170 ms per set for the predicate, 141 to list its cells, 115 per set mapped) | 0.46 s, 0.21 finding the cells: a predicate is worked out once per element (or combination of elements) it reads, its cells are listed in key order, and the mapping keeps its tables for all but the elements several lead to | `roll_forward_consolidation` (`--test query_perf`); the rules' randomized soundness tests |
| A grid of totals none of whose leaves a rule gives was asked, cell by cell, what covers it, in a cube with rules | 40,000 totals after one write: 13 ms (in a cube without rules 6.4 then, 8.7 as measured now) | 10.3 ms: such a grid is remembered and read from the cube's own sums at once; read again with nothing written, its cells are remembered one by one as before | `rule_leaf_grid` (`--test query_perf`) |
| A replica received a snapshot into one file and then wrote its parts out as run files: the shard written twice by the node that needed it | twice the shard's bytes | once: the stream is written into the manifest's file and a file per part as it arrives, and the parts become the node's run files under other names | `a_stream_is_received_into_its_files` (`--lib`, server), `lagging_replica_receives_the_runs_of_a_shard` (`--test cluster`) |
| A command in pieces was written out whole before it was cut, and put together whole before it was read | the command held three times over where it is proposed, twice where it is applied | twice and once: it is written out straight into its pieces and read from their files in turn | `commands_are_cut_into_pieces_and_put_together`, `pieces_are_applied_as_one_command` (`--lib`, server) |
| A cell of a query's result was 104 bytes: its coordinates a place and a length of the machine's size in a shared buffer, its picklist a vector's three words though few cells have one | a grid of a million leaf cells: 61.1 ms in the engine, 104 MB of cells | 54.9 ms and 80 MB (80 bytes a cell: two 32-bit numbers for the place, a pointer for the picklist) | `a_result_cell_stays_small` (`--test picklist`), `grid_values_as_numbers` (`--test query_perf`) |
| A set of the query (`WITH SET`) was worked out once but copied, a vector per tuple, by every reference to it, and a calculated member refers to it at every cell | 1,000 cells each counting a set of 20,000 tuples: 358 ms; each taking an item of it: 270 ms; a set of 70,000 referred to six times on an axis: 41.9 ms against 35.6 once | 7.1 ms, 7.3 ms and 34.1 ms: the set is held once and shared; counts, items, sums and the other aggregates, tails and subsets read it where it is, and a head copies its head. Functions that make a new set of it (`FILTER`, `ORDER`, `CROSSJOIN`) still take a copy | `query_sets_are_worked_out_once` (`--test mdx`), `query_sets_referred_to_many_times` (`--test query_perf`) |
| A set written out inside a condition or a calculated member was made anew at every tuple or cell it was evaluated for | a filter over 1,000 members whose condition takes an item of a set of 20,000 written out in it: 7.9 s; 1,000 cells each summing over 50 members picked by pattern from 200,000: 35.6 s | 14.6 ms and 97 ms: a set that is the same wherever it is evaluated (members named outright, the query's sets, structural functions of those) is kept from its second evaluation on, by how it is written; one that reads the current member or a cell is evaluated every time | `inline_sets_that_cannot_change_are_kept` (`--test mdx`), `query_sets_referred_to_many_times` (`--test query_perf`) |
| Releases were built without a profile of what runs | the workloads of `saltydb-train` (grids of leaf cells and totals with rules, process loops, MDX over sets of 200,000 members, a million cells and single writes through REST): best of three runs each on a plain build | 15.9% less time in the geometric mean over 26 measurements (3% to 24% each; process loops 13 to 24%, REST cellsets 8 to 13%), and a program of 11.0 MB where it was 13.2: the release pipeline builds the training program instrumented, runs it (16 s), and builds the programs with the profile. The profile has to come from a program built as a release is: one recorded by the test binaries (which unwind where a release aborts) gave nothing (+1.5%). Measured on the workloads the profile was recorded from; with the test binaries on both sides, benchmarks outside the training set gained 7 to 13%. Fat LTO against thin: within the noise, 2.3 times the build time, so thin stays | `crates/saltydb-train` (run a plain and a guided build of it), `tools/release.ps1` |
| `Generate` without `ALL` gathered the tuples seen so far anew for every tuple of its first set | 3,000 outer tuples: 482 ms; 30,000: 50.6 s | 5.7 ms and 31 ms: one set of the tuples seen, kept through the loop | `mdx_request_shapes` (`--test query_perf`), `sets_by_lookup_keep_their_order_and_their_members` (`--test mdx`) |
| The previous and next member, a lag or lead, a range, the last periods and a parallel period each listed the whole level by walking the hierarchy and then searched the list | 5,000 cells each less its previous member's, in a level of 200,000: 2.9 s | 22 ms: a level's members and each element's place among them are worked out once per query | the same two tests |
| The `-` of two sets searched the second for every tuple of the first; `DistinctCount`, `Extract` and `DrillupMember` searched what they had gathered | a set of 30,000 less one of 15,000: 450 ms; `DistinctCount` of 20,000 tuples: 306 ms | 9.6 ms and 4.8 ms: looked up in a hash set (by element where the function matches by element) | the same two tests |
| A calculated member's expression was copied whole for every cell it was evaluated at, a string per name written in it | 20,000 cells of a member counting 300 members written out: 510 ms | 180 ms: the expression is shared (what is left is hashing and comparing the kept set's expression at every cell, below) | `mdx_request_shapes` |
| The cubes a query reads were found by printing the parsed query whole and searching the text once per cube of the model | 20,000 members written out on an axis, in a model of 300 cubes: 75 ms; two cells: 38 µs | 33 ms and 13 µs: the query's names and strings are walked once and looked up among the cubes | `mdx_request_shapes` |
| `Rank` copied a set of the query for every cell before it looked the tuple up in it | 1,000 cells each ranked in a set of 20,000: 280 ms | 8.3 ms: `Rank`, the median and deviation family and `Filter` read a set of the query or a kept one where it is held (for the median and for a filter the copy was a small part: 442 and 1,026 ms for 100 cells before, 479 and 1,001 after, within the noise) | `mdx_request_shapes` |
| A process turned every number into text through an exponent form and three temporary strings (element names built from counters, every cell function) | per loop: `CellPutN` 3.5 µs, `CellGetN` 2.6 µs, string building 1.4 µs | 1.6 µs, 0.95 µs, 0.64 µs (whole numbers are written as they are; concatenation, comparisons and pure functions no longer copy their operands) | `process_loops` |
| A text source was read whole and held three times over, and every record was put into words for the error log | a file of 28 MB, 1M records: 118 MB held, 2.2 s | nothing held beyond a record, 0.83 s | `memory_of_data_sources` (`--test process_memory`) |
| A view source built every record as strings before the first was processed | 1M cells: 307 MB held, 3.2 s | 142 MB (the cells), 1.4 s | `memory_of_data_sources` |
| `Order`, `Filter` and `TopCount` looked a member named in their expression up by its names for every tuple, twice | 30,000 tuples: 109, 79 and 58 ms | 66, 41 and 22 ms | `large_set_functions` |
| The members of an axis were rendered through a node, a full property map and an id per member, attributes included, whatever was selected | 200,000 rows of two members, names selected: 1.78 s to the first byte | 0.73 s | `rest_cellset_times` |
| A grid with a calculated member the block path does not take (the current member, an aggregate over a set, calculated members on two axes) was worked out cell by cell | 42,000 cells: 57 ms and 47 ms | 24 ms and 15 ms (the tuples of elements are read as a block) | `calculated_members_grid` |
| Hierarchies were looked up by name for every member handled; unique names were put together from temporary strings | a set of 200,000 members: 428 ms | 336 ms | `rest_bulk_times` (`--test streaming`) |
| A `$filter` or `$orderby` built an entity's properties once per property it read | 200,000 elements filtered on two properties: 0.60 s | 0.44 s | `rest_bulk_times` |
| No response compression | a cellset of 1M cells: 35 MB | 6 MB in 0.15 s on one core with `Server.CompressResponses` (off by default: a loss above about 1.5 Gbit/s) | `compression_speed` (`--lib`, server) |
| The parallel scan for a cube's non-zero cells packed keys in 32 bits per position, so cubes of more than four dimensions were scanned on one thread | six dimensions, 1M cells: first read 250 ms (the scan 160 ms) | 124 ms (39 ms) | `rule_consolidation_by_arity` |
| A non-zero set was cached per data version until the cache was cleared at 4,096 entries | a cube read after every write to a cube its rules read: 744 MB held after 300 rounds | 5 MB (the two newest versions of a set are kept) | `memory_of_rule_caches_under_writes` (`--test process_memory`) |
| A consolidation kept up to date was not moved forward when only the cubes its rules read were written, so every read redid every write since its first version | the same: 20 ms per read after 300 writes, growing | 0.4 ms, flat | `memory_of_rule_caches_under_writes` |
| Requests for the same consolidations at once each computed them | eight readers of a total nothing was cached for: 0.85 s each | 0.15 s, what one takes | `concurrent_first_reads` |
| Whether a rule calculates a cell was found out by evaluating the rule again, for every cell of a grid | 100,000 rule leaf cells: 97 ms (stored cells: 46 ms) | 56 ms (evaluated only where the expression holds `STET` or `CONTINUE`) | `rule_leaf_grid` |
| Deleting an element passed three times over every cube of its dimension and rewrote it, per element | 1.9M cells: an unused element 283 ms, one of 1,000 cells 243 ms, twenty at once 4.4 s | 1.3 ms, 2.5 ms, 39 ms (the cells are found by a scan of their part of the store and cleared) | `element_deletes_on_a_large_cube` |
| Cell writes were logged and sent between nodes as maps with their field names | 34 bytes for a cell of four coordinates | 13 bytes (a pair of coordinates and a bare value; both forms are read) | `cell_writes_round_trip_in_both_forms` |
| The consensus log kept its newest 4,096 entries in memory whatever their size | pages of 100,000 cells: gigabytes per group | at most 32 MB of entries as written | `tail_is_bounded_by_bytes` |
| Keys that fit in 128 bits only without room to grow were left unpacked (no zone maps, key filter or parallel scan) | twelve dimensions of 1,000 elements | packed, and repacked when a dimension grows past a power of two | `keys_are_packed_without_room_to_grow_when_they_only_fit_so` |
| A cluster committed one write per sync of a group's log (the consensus library takes one entry at a time), and a write held one of its node's places for running writes, one per core, while it waited | in containers: 130 commits/s with one writer, 290 with sixteen, 309 with sixty-four | 124, 1,134 and 2,830: the cell writes waiting for a shard group share one entry of its log, and a waiting write gives its place up | `tools/docker` (three nodes), `concurrent_writes_with_every_write_synced` |
| The same places capped a single node's writers waiting for the disk | not measured before | through REST with every commit synced: 1,090, 10,000 and 19,700 commits/s with 1, 16 and 64 clients (22,700 without the reads-first rule) | `rest_concurrent_durable_writes` (`--test streaming`) |
| Bloom filters and the key filter were rounded up to a power of two | 10 to 20 bits per key per run, 12 to 24 for the key filter: 4.1 bytes per cell on average | 10 and 12: 2.75 bytes per cell | `filters_are_sized_to_their_keys` |
| A view source read every stored cell a second time, one by one, to put them in order | 1M cells: 1.4 s, 142 MB held | 0.79 s, 117 MB | `memory_of_data_sources` |
| A transaction kept an operation per cell write beside the cell in its private overlay of the cube, and the overlay took 48 bytes of its map per cell | a process writing 1M cells: 202 bytes held per cell (587 at the start of the audit) | 86 bytes: plain writes are held only as the cells written, the log record and the cells applied are taken from them at commit, and numbers take 24 bytes of the map; with increments 143 | `memory_per_cell_written`, `plain_writes_commit_from_the_cells_written` |
| A transaction's cell writes had to fit one log record (1 GB: about 80M cells of four coordinates), or its commit failed | a load beyond that could not commit | from 8M cells on, the cells go to a file of their own beside the log, written and synced before the record that names it; recovery applies it, a checkpoint removes it | `large_transactions_log_their_cells_in_a_file` (`--test spill`) |
| A stored cellset held its cells as the engine gave them | 112 bytes per cell and its coordinates | 21 bytes for a numeric cell of three dimensions (a number, a byte of flags, its coordinates): the engine makes a result's cells as columns and the cellset keeps them as they are, so nothing is converted later | `cells_come_back_as_they_went_in`, `a_grid_is_held_by_column` |
| Every occurrence of a member on an axis carried its own copies of its name, its unique name and its hierarchy's name | 200,000 rows of two members: 118 ms in the engine, 0.73 s through REST | 75 ms and 0.63 s (the names are shared by the occurrences); a stored cellset's axes shrink with them | `long_axis`, `rest_cellset_times` |
| A dimension that outgrew its bits had the whole store read out into a boxed key per cell, sorted and built as one run, under the write lock | 5.1M cells in three runs: 1.02 s and about 100 bytes per cell in passing | 0.39 s and the memory of the run being written: a wider field leaves the order of the keys as it is, so each run is written again as it stands | `widening_cost`, `widening_a_field_keeps_runs_and_cells` |
| A cube move read the cube in pages of 100,000 cells, and every page scanned the store from its beginning | scans in the square of the cube's size: 1,000 scans of 100M cells for a cube of 100M (not measured) | one scan of the cells as they were at the first page, handed out page by page (a page asked for out of turn starts a scan and reads up to it) | `pages_of_a_cube_are_its_cells_once`, `cubes_move_between_shards` |
| Every element of a listing was built as a node's full property map, with the path of its collection, an entity tag hashed a byte at a time three times over, and a second map of what was selected | 200,000 element names: 0.66 s; with all properties 0.74 s; 200,000 edges 0.18 s | 0.085 s, 0.11 s and 0.032 s: lists of 2,000 elements or edges or more are written straight to the response, the properties once as the JSON the tag is taken over (eight bytes at a time) | `rest_bulk_times`, `elements_listed_match_the_general_rendering` |
| A hierarchy's cardinality was counted for every request that showed the hierarchy's tag (a pass over its members) | the first 100 of 200,000 elements: 6 ms | 0.8 ms (kept with the hierarchy until it changes) | `rest_bulk_times` |
| A filter or an order over elements built every element's properties to read one | 200,000 elements filtered by name and level 0.34 s, ordered by name 0.34 s | 0.08 s and 0.09 s (name, level and index are read where they are kept) | `rest_bulk_times` |
| A set expression's response was built whole as JSON values, a property map behind every tuple; a cellset's axes likewise before the first byte of the response, a node and all its properties behind every member | 200,000 members of a set: 0.60 s; 200,000 rows of two members with a cellset's cells: 0.65 s with names, 1.89 s with all properties, 0.31 s for the tuples alone | 0.20 s; 0.24 s, 0.52 s and 0.20 s: sets and axes of 2,000 tuples or more are written tuple by tuple, tuples and members straight from the axis (also where nothing is selected) | `rest_bulk_times`, `rest_cellset_times`, `members_selected_match_the_general_rendering` |
| The members of an axis each had their name and unique name built as strings and copied again, their parent and place looked up in maps as large as the hierarchy, and every member was asked whether it is an ancestor of its neighbour by a walk up the hierarchy | a set of 200,000 members: 295 ms in the engine; 200,000 rows of two members 75 ms | 168 ms and 57 ms (names copied once; a leaf is nothing's ancestor; a hierarchy's first parents and places are tables by element, kept until it changes) | `rest_bulk_times`, `long_axis` |
| A transaction held each cell it wrote as a boxed key in a hash map (an allocation, 16 bytes to point at it, 24 of the map and the map's empty places) | a process writing 1M cells: 86 bytes held per cell at its peak, 143 when incrementing; 3.58 s | 51 and 110 bytes, 3.19 s: the keys side by side in blocks, the values likewise, and a table of four bytes a key for where each is; the blocks are let go as the commit takes them into the store (the peak now includes the cells arriving there) | `memory_per_cell_written`, `an_overlay_holds_the_cells_written` |
| A transaction kept an operation for every increment (a load that accumulates rows into cells held one per row, all of them in one log record), and its own view took two increments of a cell in one operation as one | 1M increments of 1M cells: 110 bytes per cell at the peak, and as much again for every further increment of the same cells | 78 bytes, whatever the number of increments: a cube the transaction only increments holds a sum per cell, logged and applied as one increment each (from 8M cells in the file beside the log); 6% more time per increment. A plain write to the cube among them keeps its place | `memory_per_cell_written`, `increments_are_summed_and_keep_their_place_among_writes` |
| Writes were admitted in one line, in arrival order, onto the cores reads leave (one at least): with reads on every core a running load held every cell write behind it for as long as it ran. Running a process through `tm1.Execute` counted as a read and was never held | a planner's cell write behind a load: the length of the load | admitted at once: long writes (process and chore runs, bodies of 256 KB or more) and short ones wait in lines of their own, and a short write does not count the long ones running; a process run is a long write whichever action starts it | `short_writes_pass_long_ones`, `classifies_requests` |
| A model change copied, for every hierarchy of a dimension it touched, the list of members with its hash table and every parent's list of children | one element added to a dimension of 200,000: 2.4 ms in the engine, 3.35 ms through REST; one edge 4.1 ms through REST | 0.36 ms, 1.43 ms and 2.2 ms: the copies share the order of the members, the set of them and each parent's children until one is changed (the order, four bytes a member, is then copied; a member's place is read from a table made when first asked for) | `rest_bulk_times` |
| A view source held every cell it would give with its coordinates and a value that could be a string, for as long as its process ran | 1M cells: 117 MB, 0.92 s to count them | 31 MB and 0.72 s: stored cells are held by their place in the view (which names their coordinates) and their value, 16 bytes a numeric cell | `memory_of_data_sources`, `placed_cells_come_out_in_the_views_order`, `view_sources_follow_the_extract_settings` |
| Every cell a process wrote was staged as an operation of one cell: its lists, the cube and its dimensions looked up by name again, three keys made of the cube's name (688 ns of staging a cell). A cell read made lists of one for a read that could go to another node; the cube and its dimensions were looked up by name for every cell addressed | in a loop building two element names: `CellPutN` 1,563 ns, `CellIncrementN` 1,625, `CellGetN` 977, of a total 789, a write then a read 2,380 | 710, 780, 790, 640 and 1,440 ns: once a cube's writes are held as the cells written (or its increments as sums) the next number for a numeric cell goes straight there; a cell that is here is read where it is; a run remembers the cube it last addressed with its dimensions. What is left is mostly the two names built and looked up | `process_loops`, `write_path_parts` |
| A block of cells of a cube with rules was read cell by cell through the machinery of a single read, stored leaves included | a grid of 100,000 leaves: 43 ms for stored cells and 55 ms for cells a rule gives, against 22 ms for the same grid before the cube had rules | 14 ms and 19 ms: the numeric leaves of a block of 4,096 cells or more go to the kernels (on several threads from 32,768), and only what a kernel cannot give is read singly; the grid looks the compiled rules up once, not for every cell it asks about (18 ms of a grid) | `rule_leaf_grid`, `blocks_of_cells_read_as_single_cells_do` |
| A large block of leaves that is no dense grid (a scan of its region would read four times its cells or more) was read on one thread, a search from the start for each cell | a sparse grid of 100,000 leaves: 22 ms, 18 of it the reads | 12 ms: on the cores other scans leave, each thread looking for a cell near the one before | `rule_leaf_grid` |
| A cell's formatted value went through the standard formatting of a float and a string of its own, for every cell of a response (it is among the properties a cell shows by default) | 1M cells with ordinal, value and formatted value: 280 ms, 160 ns of each cell the formatting | 143 ms: a number in a plain format (`0.00`) is written as the digits of the value times a power of ten, rounded, where that cannot differ from the exact formatting (which still decides near a half) | `rest_cellset_times`, `fixed_decimals_match_the_exact_formatting` |
| The cells of a grid were made on one thread, as long as reading their values took on several | 1M dense cells: 91 ms to the first byte of the response, 37 of it making the cells | 57 ms (98 ms for the whole response, 132 before): grids of 65,536 cells or more make them on the cores other work leaves, each thread counting references to its own copy of the coordinates and the format (one count for all was fought over); the values a scan read are taken as they are (a list of a million empty cells was made first and thrown away, and the values copied twice) | `rest_cellset_times` |
| A total none of whose leaves a rule gives still went through the cache of rule totals and a plan of one stored term, each by itself | 40,000 such totals in a grid: 45 ms the first time, 22 ms after one write | 33 ms and 13 ms: read together from the sums the cube keeps up to date as it is written | `rule_leaf_grid` |
| Cell security after a query was asked per cell for an ordinary user: the security cube's name put together and looked up, its dimensions matched by name and the groups looked up, also with no such cube | 1M cells: 90 ms with no cell security cube, 506 ms with one | nothing to do without one, 19 ms with one (each combination of the security cube's elements worked out once) | `secured_queries` (`--test query_perf`) |
| `NonEmpty` and `NonEmptyCrossJoin` multiplied their sets out and read one cell per tuple | 2,000 x 2,000 customers by products: 3.9 s, 4.0 s (`NON EMPTY` on an axis 0.41 s); with a second set over 40,000 tuples 298 ms | 1.2 s each (candidates from the cells as for the axis, the exact cells read in blocks); 74 ms | `nonempty_functions` (`--test query_perf`) |
| Calculated cells the block path does not take read the cells of their formulas one at a time | a share of the sum over 20 customer groups, 40,000 cells: 21.8 s the first time (400 totals each computed with a scan of its own), 0.28 s after | 0.10 s, 0.08 s (noted in one pass, read in blocks; the sum kept, next row) | `calculated_members_grid` (`--test query_perf`) |
| An aggregate over a set that is the same everywhere was worked out at every cell, and `Rank` by a value evaluated the whole set's values at every cell | rank among 2,000 by value, 2,000 rows: 0.95 s | 17 ms (a rank table, or the aggregate, kept per set, expression and context outside the set's hierarchies) | `calculated_members_grid` |
| `Order` and `TopCount` of such a set were worked out at every cell; `Except` and `Intersect` copied their first set and hashed every tuple of it against a second set of one | ordering a set of 20,000 at each of 1,000 cells: 30 s; `Except` of it and the current member: 1.9 s | 0.31 s (kept as the aggregates are); 0.87 s | `query_sets_referred_to_many_times` |
| A condition or key reading no cell was evaluated a second time to note cells, and one on a single hierarchy's member at every tuple of a crossjoin | a filter of 100 sides by 3,000 items on the side's region: 406 ms; a filter and an order of 30,000 by an attribute: 44 and 55 ms | 45 ms (once per side); 30 and 35 ms | `large_set_functions` |
| Grids of 16 cells or more made a table of the type of every element of the cube's dimensions | 20 cells over a dimension of a million: 2.26 ms | 28 µs | `small_query_over_a_large_dimension` |
| Cells read ahead and the cell cache were keyed by a vector per cell with the standard hasher | `NonEmpty` over 4M tuples: 1.2 s | 0.97 s | `nonempty_functions` |

Sources these were checked against: Mondrian's native evaluation of set functions
(<https://pentaho-public.atlassian.net/wiki/spaces/analysis/pages/1793666690/Native+Evaluation>),
serde-rs/json-benchmark (<https://github.com/serde-rs/json-benchmark>), RocksDB universal
compaction (<https://github.com/facebook/rocksdb/wiki/Universal-Compaction>: everything is merged
only when the newer runs pass a share of the oldest), "Efficient and Compact Spreadsheet Formula
Graphs" (<https://arxiv.org/abs/2302.05482>), and PostgreSQL's "Populating a Database"
(<https://www.postgresql.org/docs/current/populate.html>).

## Open, by section

What is left after three passes, each with what was measured and why it stays.

### Storage engine (`store.rs`, `cube.rs`)

1. **A field can still be widened under the write lock**: when a dimension more than doubles
   between two passes of the maintenance thread (a load that creates elements and writes
   their cells in one go), the write that overflows the field packs every run again where
   it stands (77 ns a cell). Widening ahead of need also leaves the key filter to be built
   again by the next write, and the widened runs are written to new run files by the next
   checkpoint (the whole cube, once per doubling of a dimension).
2. **A scan follows every newer run for every cell it visits**: 35 ns per cell over seven runs
   of equal size against 9 ns over one, about 9 ns per newer run followed. Comparing 64-bit
   halves of the keys where they fit was tried and gained nothing. A merge over all runs would
   make no fewer comparisons at seven runs and would give up scanning the runs in parallel.
   Idle stores merge down, so this is the cost of reading while a load runs.
3. **A store that is mostly one run keeps two filters answering the same question** (the run's
   and the key filter: 22 bits per key together, now that neither is rounded up). A read the
   store's filter let through no longer asks the oldest run's (a cache miss less, and its pages
   stay out of memory where the run is mapped from its file); the bits are still built and
   kept, because a copy of the store (a snapshot's, a kernel's) has only the runs' filters.
4. **Searches decode a key per probe**; point reads are 0.95 µs through a process, most of
   it outside the store, so this was left.
5. Smaller, not measured: enumerating leaf combinations visits keys in the worst order for the
   store; merges insert into the Bloom filter one cache miss at a time.

### Rule engine and consolidation (`rules/`)

1. **Kernels evaluate one key at a time** (a statement lookup, a cursor in a hash map and a
   function dispatch by name per leaf). The first read of a rule consolidation over 1M cells is
   91 ms, 0.1 µs per leaf visited. Of it 29 ms are the two scans that find the cells that can
   be non-zero and 6 ms putting them in order; the kernels take about 60 ns a leaf (the
   statement found, two cells looked up near the last ones, the arithmetic). The scans throw
   the values they pass away and the kernels look them up again: carrying them along with the
   keys is what a column-at-a-time evaluation (MonetDB/X100 is the reference) would add. A
   rewrite of the kernels and of the sets of keys they are given, not started.
   On one thread a leaf of `['Margin'] = N: ['Revenue'] - ['Units'] / 2` over
   `['Revenue'] = N: ['Units'] * ['Price']` costs 184 ns (163 ms for 884,000; twelve cores
   bring the pass to 55 ms, a speed-up of three). Finding its statement is 8 ns of that.
   The rest is the three cells it reads, about 52 ns each, every one found beside the cursor
   of its reference: 9 ns to pack and hash the key, 6 to unpack the value, the keys read
   around the cursor, and what calling through the view and the store adds. Tried on the
   lookups alone (a loop of the same three reads): keys of 64 bits or fewer read in one or
   two words (kept: 49 to 42 ms for 786,000 lookups, nothing to see in the whole read);
   the keys beside the cursor read before the filters are asked, a block of keys and values
   held unpacked per cursor (slower, and sparse grids went from 12 to 17 ms), and remembering
   only cells reached through a reference (the roll-forward 6% slower): all taken out. The
   reads are the cost a column-at-a-time pass would not have: it would take the values with
   the keys from the scan that found them.
2. **Rules that read each other in turn compute nearly the same set at every step**: a balance
   rolled forward over 1,000 periods and 2,000 accounts takes 0.46 s the first time (5 ms
   after a write). `Opening` asks for `Closing` of the period before, which asks for
   `Opening` of its own: the set of 2M cells is made five times over regions one period
   apart (15 ms where the predicate lists it, then about 37 ms for each `Closing` of an
   `Opening` and 60 for each `Opening` of the `Closing` before: 0.21 s), and the kernels
   then take 0.25 s for the 2M cells. Answering a region that is part of one being computed
   from that one's cells so far was tried: the first read took as long (the set then grows
   a round at a time) and the update after a write 405 ms instead of 5, so it was taken
   out. What would help is a roll-forward recognised as one scan over its periods, which
   the kernels do for the values and the sets do not. Since an empty source leads to no cells where the region leaves a
   position open (finding 7), the first round of this fixpoint is one round longer: 11 sets
   instead of 9 and 600,000 stored cells scanned instead of 400,000, in the same time.
3. **Bringing a non-zero set up to date copies it twice**, and regions are hashed at every
   level (11 µs per read here: not worth changing).
4. **A total is answered from its children only where they are few.** A total over a
   consolidation of at most 16 leaves in one dimension (a variance of two scenarios, a blend, a
   currency group), consolidated in another dimension too, is the weighted sum of the totals at
   those leaves, worked out together and kept, unless a statement gives one of them (its value
   is then not a sum of leaves), and only where those totals are wanted anyway: cells of the same
   request, totals already kept, or parts other totals share (split alone, a sales cube's top
   cell at a version variance was 5% slower: two parts cost what one total does). Eleven scenarios of a sales cube, six of them rollups of the
   other five, visited 3.6 million leaf cells for a measure where the five hold 1 million: the
   margin over all of them took 5.0 s first and now 2.1 s, the grid of every measure 5.7 s and
   now 3.0 s, its peak 1.35 GB and now 0.97 GB (the reference server 0.96). Larger children
   lists are left to the leaves: the parts would outnumber the cells asked for. (A write to a cube a
   rule reads through `DB` does not recompute a grid, as this list once said: the grid's
   slice is brought up to date through the cells that changed, in 1.4 ms for 20 by 20
   totals where computing them takes 157.)
5. **A grid of many small totals costs a little more in a cube with rules** after a write:
   10.3 ms for 40,000 totals none of whose leaves a rule gives against 8.7 in a cube
   without rules, and 9 to 10 where a rule gives the leaves (above).
6. **Kernels read each cell a leaf refers to by a search of its own.** A key holds the first
   dimension in its lowest bits, so the cells one leaf reads (other measures of the same
   row) lie in different stretches of a run, each followed by its own cursor: reading a
   stretch block by block instead would only pay where nearly every key of it is wanted
   (a scan costs 9 ns a key, a search beside the cursor about 50).
7. **Depreciation schedules: no longer behind the source; what is left is warm reuse.**
   First recorded as 0.2 to 0.4 s a query on the ported test model against a millisecond on
   the source. Two things were behind it, both fixed:
   * *The source had nothing to compute.* The version compared holds no capex amounts: the
     source returns empty cells (the comparison counts empty and zero as equal) after feeding
     nothing, and this engine evaluated 407,640 cells that all came to zero. The roll-forward
     leaves the period open in the candidate list, and an empty source expanded over an open
     position counted as unbounded, so every line's every month was evaluated. An empty
     source now leads to nothing whatever the region leaves open: the six queries take 1 to
     4 ms (300 to 400).
   * *What kernels worked out was kept from one thread only.* The kernels of a large block
     run on threads of their own, which have no snapshot, so they kept nothing; the next
     query rolled every balance forward again. What they keep is now worked out on the
     calling thread and goes into one map per cube shared by all its kernels. On the
     version that has capex: totals 0.45 to 0.50 s on the first query (the source 2.2 s),
     then by year 0.46 s to 27 ms and by half year 0.47 s to 50 ms (the source 50 and 67 ms).
     The 72 queries of the comparison went from 12.3 to 4.6 s in process (sales queries
     from 1.1 s to 0.2 to 0.4 s, which share kept cells the same way).
   * Tried and taken out: remembering every rule cell that reads another cube (the
     depreciation queries did not move, the sales queries were 20% slower); splitting blocks
     from 4,096 leaves across threads before the cells were shared (the by-year query went
     from 0.39 to 0.94 s).
   Still open: a balance rolled forward recognised as one running sum over its periods
   (finding 2) would make the first query cheaper.
   *Measure:* `profile_query` with the depreciation queries of the comparison, and the same
   queries on a version that has inputs; `kernel_kept_hits` counts what kernels took from
   the kept cells.
8. **Payroll: the first totals query is what is left, and part of the gap is not one.**
   Same model and conditions: six payroll queries took 0.86 s here and 0.29 s on the source.
   * *Not a gap:* the source's feeders feed `Active` from `FTE Input` only, so it visits
     14,375 employee months and returns 14,375 as their total where the leaves sum to
     126,758 (the comparison lists it as a source feeder gap, one of 34). The engine here
     has no feeders and evaluates the 126,758: more work for the right answer.
   * *Fixed since:* a statement's candidates are kept by statement and the part of its area
     they were listed in, so a query reading the measure beside others takes them from the
     query that read it alone (by year 116 to 67 ms, by half year 170 to 47 ms, in process);
     a condition over elements is asked for its combinations in one buffer instead of a
     vector per combination (`Active`, 151,200 employee months, 76 to 32 ms); what kernels
     work out is shared by their threads (finding 7).
   * *Left:* the totals query, first of its cube, takes 0.32 s in process (0.18 s over HTTP
     after the KPI queries, against 0.06 s on the source). Of it, `YTD Taxable` lists
     152,712 candidates in 72 ms, a month per fixpoint round (finding 2: a running sum is a
     candidate in every later month of each employee with a salary, as it must be), and
     evaluating them is 105 ms; `Payroll Tax` evaluates 102,456 in 58 ms, two reads of
     `Payroll Assumptions` by grade and one of `FX Rates` per leaf.
   * Tried and taken out: the parts of a condition that read one dimension looked up in an
     array by element instead of a map (76 to 70 ms, within the noise).
   What would help: a running sum recognised as one scan over its periods (finding 2); the
   assumption and rate reads, which depend on the grade and the year and not on the month
   and the employee, worked out once per grade and year.
   *Measure:* `profile_query` with the payroll queries of the comparison; `statement_hits`
   counts candidates taken from an earlier listing.

### Query path (`mdx/`, `rest/`)

0. **A cell value is 24 bytes, a number or a string** (a string's three words; the store
   holds neither: numbers are packed in runs, strings in a map of their own). Measured, not
   changed: a million values made and read once as cell values take 4.6 ms, as bare numbers
   1.9, so reading grids as numbers with the strings beside them would save at most 2.7 ms
   of the 55 a million-cell query takes (and 16 MB while it runs), for a change to every
   interface cells are read through, the one between nodes included. String cells are held
   to 65,535 bytes where they are written, so a string could become one pointer to its
   length and bytes (a value of 16 bytes, or of 8 inside a float's unused patterns): the
   type is matched on everywhere, and the values are short-lived.

1. **Writing a response from columns is about a tenth slower than from whole cells**
   (measured on one thread before the engine's result became columns: a million values written
   in 65 to 70 ms against 59). A cell is put together from four columns at each read; a
   writer that walks the columns itself (values and flags in step, the format and the
   strings looked at only where a cell has them) would not pay that. Not done yet.
2. **An axis costs 0.7 µs per distinct member in the engine** (about 145 ms for a set of 200,000):
   two strings and a row of the axis per member, a map of the names seen, and the display
   information, worked out forwards and backwards over the axis (a third of it).
3. **Lists shorter than 2,000 entities, and other entities than elements, edges, tuples and
   members, are still rendered through a property map each** (3 µs an entity): subsets,
   cubes, attributes. Members asked for with expansions of their own go the general way.
4. HTTP/1.1 only, by decision: within a data centre HTTP/2 is little used and HTTP/1.1 over
   kept connections can be the more efficient. (It would be `axum`'s `http2` feature and
   `h2` among the protocols the TLS acceptor offers, with one new dependency.) Not to be
   taken up without a new reason.

### Transactions, durability, cluster (`database.rs`, `wal.rs`, `cluster.rs`, `raft.rs`)

1. **A cluster's single writer still pays three syncs in a row** (the leader's log, a follower's,
   the database's own log on apply): 7.6 ms a write, 124 a second, where concurrent writers now
   share them (above). Under openraft 0.9 the consensus library waited for each append to be on
   disk before it took the next entry; completing appends from a flusher thread was tried and
   taken out (nothing to batch under that library, and the build stalled writes after a
   leader went silent). Model changes and transactions over several shards do not share
   entries. The cluster is on openraft 0.10 now; this has not been measured again under it.
2. **A command in pieces is still held whole in memory** where it is proposed (the
   transaction and its pieces) and where it is applied (a transaction of 100M cells: several
   GB on every replica), and a write sent on to a shard's leader is one message of at most
   1 GB. The catalog's snapshot is still one image; string cells and stores of wide keys go
   into every manifest whole, as into every checkpoint.
3. **A model change still copies the maps of users, private subsets and views**, and the
   order of the members of a hierarchy it changes (0.8 MB for 200,000); an edge under a parent
   of 200,000 children copies that parent's list (3.2 MB). Through REST a change answers in
   1.4 ms, a millisecond of it outside the engine (the response shows the element's place,
   which is worked out again over the hierarchy after every change).

Did not hold when measured:

* *A read on a replica after this node's own write waits for the next heartbeat.* Through a
  follower the read takes 1.5 ms at the median (2.6 ms at the 95th percentile) against 1.3 ms
  on the leader, and always returned the value just written (900 pairs).
* *Finding a consolidation's region is dominated by hashing it at every level*: 11 µs of a
  91 ms read.
* *Concurrent first reads of a total in a cube without rules each compute it*: such totals
  are kept up to date by the writes; eight readers after a write take 0.1 ms between them.
* *One request per connection between nodes limits forwarded writes*: a connection is opened
  per request in flight, and forwarded writers scale as local ones do (above).

### Process engine (`ti/`)

1. **A process holds 51 bytes per cell it writes at its peak** (587 at the start): a load of
   100M cells holds 5 GB (its cells are logged in a file of their own, above). About 26 of
   them are the transaction's own (coordinates, value, four to eight bytes of a table); the
   rest is the record's bytes while it is written and the cells arriving in the store's
   buffer at commit. Increments hold a sum per cell beside it (78 bytes); a transaction that
   both writes and increments one cube keeps those as operations in the record itself, and
   is still bound by its size.
2. **The interpreter walks a tree with a 32-byte value per node**: 123 ns for a loop of three
   statements of arithmetic, about 40 ns a node; a key of four pieces is built in 590 ns
   (a string per function result). Against the cell functions (700 to 800 ns each, half of
   it the names they are given) this was left: a compiler to a flat form would be the next
   step, and gains nothing a load would notice.
3. **A view source still holds its cells while it runs** (16 bytes each where zeroes and
   consolidations are skipped, 117 otherwise), and an MDX view source every record.

## Sampled against the reference server

The same requests run against the reference server and against SalTyDB holding the port of
the same model (the ported test model: 17 cubes, a ledger fed by sales, payroll and
depreciation rules, KPIs over the ledger), both on the development machine, both started
fresh before the run. A sampling tool (kept outside this repository) makes 11 query shapes per cube from its
dimensions, slicing every other dimension at its top element (so most queries read
consolidations over all years and over `Actual vs Budget`, a version consolidating two
others), adds member and metadata reads, and runs each request three times on each server,
alternating. A second one writes one sales input cell and reads the totals it
reaches through rules. Measured on 2026-11-15, at commit 3c03eed.

### Sampled again, 2026-12-01

The same tools against a fresh port of the model (171 requests: the model has one cube fewer).
First run 65.3 s on the reference server against 14.7 s; warm 43.8 s against 1.2 s, SalTyDB
faster on 170 of 171. Still slower the first time: six long grids of rule-calculated measures
(sales by customer 2.4 s against 3.2 s, the ledger crossjoin 0.9 s against 1.9 s). A sales cell
written: 13 ms against 3 ms; the sales total read after it 2.7 to 3.1 s against 12 to 50 ms, the
KPI total 1.6 to 1.9 s against 0.11 to 0.53 s. Private bytes at the end 3,082 MB against 941 MB
(the reference server had been running since the port). Answers differ only where described
below (payroll `Active` over unfed cells, the last of 16 digits).

### Sampled again, 2026-12-03

After the work on readers beside writers (`48b9e80`), a fresh port, SalTyDB started fresh (a
plain release build), the reference server as it had been running. First run 46.0 s on the
reference server against 11.9 s; warm 32.8 s against 1.1 s, SalTyDB faster on 170 of 171 (the
one: a zero-suppressed crossjoin of 70,821 tuples, 9 ms against 14 ms). Slower the first time
on the same six shapes (sales by customer 2.0 s against 2.8 s, the ledger crossjoin 0.6 s
against 1.5 s). A sales cell written: 7 to 9 ms against 2 to 3 ms (the first write 50 ms
against 7 ms); the sales total read after it 1.8 to 1.9 s against 8 to 25 ms; the KPI total
1.4 s against 28 to 42 ms (0.11 to 0.53 s before: the totals its leaves read are no longer
walked as they were). Private bytes at the end 3,104 MB against 943 MB, peak working set
2,847 MB against 1,051 MB. The answers differ where they did. The reference server's own
sales total, the cell written back to what it was, comes back different in the 15th digit
(…8138.2068, then …8138.20706); SalTyDB's is the same every time (…8138.20694).

### Other activities, 2026-12-03

The same two servers, both warm, one session unless said, each step once or twice
(reference server against SalTyDB). Everything written was put back, and the totals at the
end were what they were at the start on both.

- Start to the first answer: 25 s (the reference server's log, its last start) against 2.9 s.
- 1,000 sales cells written in one request: 351 to 431 ms against 12 to 20 ms; 10,000 cells:
  3.6 to 4.5 s against 97 to 135 ms. The sales, ledger and KPI totals read after the 10,000:
  3.8 to 4.2 s against 0.46 to 0.73 s (after the 1,000: 3.8 to 4.1 s against 0.06 to 0.39 s);
  read again: 0.27 to 0.29 s against 2 to 3 ms.
- Processes, not stored: a million loop iterations 398 to 426 ms against 102 to 105 ms;
  200,000 string operations 196 to 199 ms against 90 to 93 ms; cells read one at a time over
  400 by 400 element names 843 to 865 ms against 532 to 535 ms; cells read and written back
  over 200 by 200 names 528 to 532 ms against 245 to 308 ms.
- A sandbox: a cell written in it 7 to 52 ms against 2 to 3 ms; the totals in it 4.3 to 4.5 s
  against 1.0 s, again 0.32 to 0.33 s against 2 to 3 ms.
- A dimension of 20,000 elements under 200 parents created in one request: 1.45 to 1.5 s
  against 85 to 98 ms; read with its parents 0.31 to 0.33 s against 0.16 s. An element added
  to the product dimension (2,400 leaves, in use): 42 to 77 ms against 4 to 8 ms, and the
  totals after it 3.9 to 4.1 s against 0.70 to 0.85 s.
- The sales cube's rules saved as they are: 12 to 24 ms against 3 to 7 ms; the totals after
  4.0 to 4.1 s against 0.65 to 0.69 s.
- Eight sessions reading the three totals for 10 s: 10 reads a second (median 234 to 256 ms,
  a twentieth over 2.3 s) against 2,150 (median 1.7 ms, a twentieth over 3.9 ms). Beside a
  ninth session writing one cell 50 times, 10 ms apart: median read 1.1 to 1.2 s against 9 ms,
  a twentieth over 16 s against 0.43 to 0.44 s.

Where SalTyDB is slowest here: the totals after a dimension or a rule changed (0.65 to
0.85 s: everything kept for the cubes is let go), the totals in a new sandbox (1.0 s), and
the slowest reads beside a writer (0.43 s, eight readers working out the same totals at once).

### Sampled again, 2026-12-04

After the audit loop's first pass (`43033f7`), both servers started fresh, a fresh port.
First run 46.7 s on the reference server against 11.3 s; warm 33.1 s against 0.9 s, SalTyDB
faster on 170 of 171. Slower the first time on five shapes (sales by customer 2.0 s against
2.8 s, the ledger crossjoin 0.7 s against 1.4 s). A sales cell written: 14 to 24 ms against
3 to 4 ms; the sales total read after it 2.1 to 2.2 s against 10 to 29 ms; the KPI total 1.4 s
against 29 to 37 ms. Private bytes at the end 2,913 MB against 980 MB, peak working set
2,614 MB against 1,077 MB. The answers differ where they did.

### A fifth model: subscriptions, 2026-12-05

A model made for the comparison (`tools/models/subscriptions`, kept outside this repository):
seats of 1,200 accounts over 36 months, priced by the account's plan and converted by its
currency (two text attributes that name elements of a price cube and a rate cube), the recurring
revenue's waterfall from conditions on a month and the one before, retention ratios at every
level, year-to-date totals as consolidations, each account's share of the month's total. 4
cubes, 30,600 input cells, about 650,000 rule cells. 67 requests on both servers.

66 answers agree; the other is a `NON EMPTY` list in which the reference server keeps 32 rows of
cells that are fed and hold nothing. First reads 0.52 s against 2.7 s on the reference server,
warm 0.23 s against 2.2 s; nothing was slower here, the first time or warm. Memory right after
the run 212 MB against 111 MB.

### A fourth model: a hotel, 2026-12-05

A model made for the comparison (`tools/models/hotel`, kept outside this repository): rooms
sold by night over two years from bookings by lead time; a day dimension of 730 dates under
months and years, under every Monday to every Sunday, and under the week ending at each day (730
consolidations of seven days: most days have ten parents); revenue through a price factor found
by the night's season and weekday; ratios at every level; the same weekday a year before; the
trailing week read as a consolidated cell of the same cube; what was on the books at each lead
time as a chain along 31 lead times. 5 cubes, 130,000 input cells, about 2 million rule cells.
82 requests on both servers.

Every answer agrees (one request is a syntax error on the reference server and answered here).
First reads 1.8 s against 5.9 s on the reference server, warm 0.29 s against 4.8 s. What was
slower here the first time was the bookings cube: its rules are feeders alone, and it was read
through the rule engine, each total on its own. Rules without a statement now leave a cube a
plain one: all 1,522 day members 444 ms to 31 ms. Memory after the run 261 MB against 183 MB.

### A third model: a loan book, 2026-12-05

A model made for the comparison (`tools/models/loan-book`, kept outside this repository): loans
originated in 48 monthly cohorts, 12 products and 40 branches; their balances by months on book
over 60 months, run off along prepayment and default curves read at the age a cell holds
(`DB('Curves', ATTRS('Product', !Product, 'CurveSet'), DIMNM('Age', ['MoB']), 'Survival')`), the
survival itself a chain of sixty products in the lookup cube; a quarter's or a year's balance its
last month's; rates averaged by amount at totals; a portfolio cube of ratios over the book's
totals. 4 cubes, 19,700 input cells, about 3 million rule cells. 71 requests on both servers.

Every answer agrees. First reads took 22.5 s against 5.3 s on the reference server, warm reads
0.10 s against 2.0 s. The reference server works the leaf cells out once and keeps them; here
each new shape of totals worked them out again, and slowly: a `DB` argument that is `DIMNM` of a
place a cell holds had no plan in the kernels, and every cell whose statement had one went
through the general evaluation (1.3 µs a cell). With a plan for it (the element at the place,
no name made and looked up) the first reads take 6.6 s; the three slowest 1.7, 0.65 and 2.6 s
where they took 4.2, 2.6 and 5.7. Open: the leaves are still worked out again for each new shape
(0.5 µs a leaf), and the memory after the run is 527 MB against 256 MB, most of it the sets of
keys kept for reuse (their budget is a fixed 256 MB, whatever the model's size).

### A second model: a supply chain, 2026-12-04

A bill of materials exploded into material requirements (demand times parts, a rule cube),
stock carried through 36 months (a month opens with what the month before closed with; it
closes with that plus receipts less what was used, a total of the requirements), orders
received a lead time later, spend by supplier picked by a text cell. 9 cubes, 59,000 input
cells, 113 generated requests on both servers.

The answers agree but for one measure whose feeders, as the model has them, do not reach 96
materials on the reference server (its own leaf cells sum to what SalTyDB gives). Warm,
SalTyDB is faster on 112 of 113 requests (0.35 s against 2.85 s in all). The first read of
the stock totals took 9 to 11 s against 2.2 s:

- of two parts multiplied that open a region equally, the one written first was listed: what
  is demanded of every product (60 a total) where 3 products take the material;
- a month's use was asked for only once its opening was known, so the totals of 36 months
  were read in 35 rounds, and past the eighth one by one (27 µs each);
- in every round each month's cell followed its chain down again to the first month still
  waiting: 37 million links for 172,800 cells;
- the totals asked for in a round were read as one box: a month's 4,800 and a handful of
  later months' made a box of all those months.

Since: the part with less to list is listed; what the other leaves of a small total wait for
is asked for in the same round; a cell found waiting is remembered for the round; totals are
read in boxes they fill, for as many rounds as each reads many. The first read of every
measure of the stock totals: 1.9 s (10.7 s); of the last month's opening: 0.86 s (11.4 s).
The 113 requests the first time: 3.3 s against 3.5 s on the reference server. Memory once
the allocator has given back what the run freed: 582 MB against 556 MB.

### What it shows

192 requests:

| | Reference server | SalTyDB |
| --- | --- | --- |
| first time, all requests | 50.3 s | 55.6 s (65.6 s before the fixes below; 15.9 s since rule totals are batched, see finding 1) |
| best of two more runs, all requests | 32.0 s | 1.5 s (1.4 s since) |
| a sales input cell written | 11 to 34 ms | 1 to 2 ms |
| the sales total read after the write | 1.8 s | 10 to 41 ms |
| the KPI total read after the write | 1.4 s | 108 to 527 ms |

Warm, SalTyDB answered every shape at least as fast as the reference server, and the whole
run eleven times faster: the reference server computes most rule totals again on each
request after the first (the ledger's 7.9 s warm against 0.2 s, sales 17.7 s against
1.7 s). Member and metadata reads are three to ten times faster (all elements of a
dimension of 3,527 with every property: 100 ms against 14 ms). The first time is where
SalTyDB is behind, in six queries; per cube, first time, reference against SalTyDB: the
ledger 11.9 s against 27.1 s, sales 20.3 s against 23.6 s, depreciation 2.5 s against
2.8 s, payroll 0.9 s against 1.4 s; KPI, price list, allocation drivers and the small cubes
are faster.

| Query (first time) | Reference | SalTyDB | SalTyDB, rule totals batched | Warm, reference / SalTyDB |
| --- | --- | --- | --- | --- |
| Ledger: `NON EMPTY` cost centers x entities (70,821 tuples) at the top of every other dimension | 0.70 s | 27.0 s | 1.75 s | 0.64 s / 0.03 s |
| KPI: entities x 6 measures | 0.45 s | 8.3 s | 0.25 s | 39 ms / 4 ms |
| Sales: customers x 6 measures | 2.0 s | 9.3 s | 4.5 s | 1.9 s / 30 ms |
| Sales: `NON EMPTY` customers x products (8.4M tuples) | 2.7 s | 10.0 s | 0.55 s | 2.6 s / 1.6 s |
| Depreciation: entities x 4 measures | 43 ms | 1.95 s | 0.82 s | 42 ms / 2 ms |
| Payroll: employees x 6 measures | 0.14 s | 1.2 s | 0.42 s | 0.11 s / 7 ms |

Profiled in process (`profile_query` with the same queries, each after its cube's top cell):

1. **Fixed: totals a rule computes were evaluated one cell at a time, and the totals their
   formulas read consolidated one at a time.** Every slow query but one is this. A consolidated
   cell no rule gives is summed with the grid's other such cells as one slice. A
   consolidated cell a rule gives (a `C:` statement, or one without a qualifier) goes
   through a single read: its formula is evaluated by itself, and each total it refers to
   is a consolidation of its own, listing its own candidates and scanning the store.
   Sales by customer (21,000 cells, a third of them `C:` prices, discount rates and costs):
   14,000 single consolidations, 21,000 store scans asking for 53.6 million region
   elements, 10.6 s. KPI by entity (774 cells, every measure a rule over a ledger total):
   516 ledger totals one at a time, 9.4 s. Depreciation by entity: 387 one at a time,
   1.9 s. Payroll by employee: 9,000 consolidations and 827,000 rule cells, 1.7 s. The
   ledger's `NON EMPTY` crossjoin: 141,642 single consolidations of the ledger's own
   totals made from inside its rules (the equity roll-forward reads Net Income at Total
   Cost Centers for every period), 358,708 store scans, 77,124 candidate sets, 34.6 s; the
   second time 94 ms. The kernels batch the totals the leaves of one consolidation read
   (see the rule engine), but nothing batches the cells of a grid that rules give at the
   consolidated level, nor what the general evaluation reads for them. What would help:
   evaluate the rule cells of a grid that are consolidated together, the way leaves are
   (note the totals their statements refer to, consolidate them as one slice, then
   evaluate), and take the totals rules read from inside a consolidation through the
   kernels' batched reads. Now the totals of a grid that a statement gives go to the leaf
   kernels with its leaves: the kernel evaluates the statement, the totals it reads are summed
   once for the grid, and those too large to walk are read together between rounds; a total
   whose statements fall through (`CONTINUE`, `STET`) is summed with the grid's other sums
   from the cells that can be non-zero. The table above has the times (the first try, which
   walked such totals leaf by leaf in the kernel, took the ledger crossjoin to 118 s). All 192
   requests answer as before, the differences being the reference server's (below).
2. **Fixed: `NON EMPTY` on a cube with any string rule checked every tuple.** Finding the
   candidates from the cells (`sparse_non_empty`) refuses a cube whose rules give strings,
   because a string a rule gives must count as non-empty. Sales has one (`Promo Flag`), on
   a measure the query does not ask for, so 8.4 million customer-product tuples were each
   consolidated (in three slices, 17 s in process). Now only statements whose area meets the
   members asked for (or the leaves under them; an area naming a consolidation counts as
   meeting) can refuse: the query takes 0.55 s against 10.3 s (the reference server 2.7 s),
   and its peak memory is 0.95 GB against 4.4 GB.
3. Smaller: the first read of a long axis with every member property (sales customers,
   1.3 s on the reference server) is 0.37 s; of the KPI entities 0.19 s against 0.09 s.

### Answers that differ

Every difference was checked against the value worked out by hand from the cells, the rules
and the hierarchy, not taken from either server.

Fixed (SalTyDB was wrong):

- **`PrevMember`, `Lag` and `Lead` on uneven hierarchies.** A level's members were taken in
  the order the elements were made: an elimination entity under North America, made after
  every country, came after Colombia instead of after Mexico (the hierarchy's order, which the
  reference server follows). Now the depth-first order. Wrong before in 544 of 1,098 cells of
  allocation drivers by cost center and 3,274 of 7,000 sales by customer; none now.
- **An element under two parents.** As a member on its own it stood for the occurrence under
  the first parent listed (a product listed under a later "new launches" root first); the
  reference server takes the occurrence met first walking the hierarchy depth first (its
  family). That decides its depth, its level and its neighbours: 582 of 4,800 prices by
  product differed; none now.
- **A tuple holding a missing member, read for its value.** `(Amount, E1000.PrevMember)` for
  the first member of a level is read as if the missing member were left out (E1000's own
  cell), as on the reference server; it was an empty cell. In sets a missing member still
  drops out.
- **`Lag` and `Lead` past the ends of a level** stop at its first or last member
  (`M03.Lag(5)` is M01, `M12.Lead(1)` M12), as on the reference server; they gave no member.
  `PrevMember` and `NextMember` there still give none. (Standard MDX gives none for all four;
  ported models expect the reference server's.)
- **Totals of amounts that cancel.** Totals were summed with plain addition, which drops low
  digits: the four elimination entities' net income, zero to the cent, came out at 1e-10 and
  counted as values (4 rows the reference server suppresses). Totals are now summed with
  compensated summation (Neumaier): equal and opposite amounts cancel exactly.
- **Element paths written percent-encoded in `Tuple@odata.bind`**
  (`Dimensions('Sales%20Measure')`) are decoded, as by the reference server (they answered 404).

The reference server is wrong (its feeders), SalTyDB holds the values of the leaves:

- Its `NON EMPTY` keeps a tuple when its cells are fed, not when they hold a value: rows of
  empty cells under a `C:` rule that sets a total to 0 (ledger cost centers at
  `Actual vs Budget`: 549, depreciation entities: 125, both all empty on both servers).
- It drops rows whose values no feeder reaches, while showing those values without
  `NON EMPTY`: the US dollar's rate (a constant rule, `N: 1`), payroll assumption grades
  (`ConsolidatedAvg` rules), 12 rows.
- Its totals add only fed cells: payroll's `Active` (1 for every month an employee is
  employed, read from hire and leaving dates) at `Actual vs Budget` is 12 against 0 for an
  employee hired in 2012: it counts 36 actual and 24 budget months where both versions have
  84 (1,791 of 10,800 cells).

Also fixed, where the shape of the answer differed:

- **An empty axis.** A set that comes out empty because it met a member that is not there (the
  children of a leaf, the parent of a root, an item past the end) is one tuple of no members,
  its cells read at the context, as on the reference server (no cells before); one empty
  otherwise (`{}`, a filter nothing passes) is no tuples, as before. 14 shapes checked against
  the reference server. Its own
  `NON EMPTY` never removes it; `NON EMPTY` on the other axis drops empty cells, and when that
  empties the other axis the empty axis goes too. Unlike the reference server, calculated
  members holding a value are kept there (it suppresses them: its fault).
- **Unique names** are the reference server's: the element alone when it occurs once in its
  hierarchy, otherwise its path up to the first ancestor that tells the occurrence apart
  (`[Product].[Product].[Pumps - Centrifugal A^P-10009]`); whole paths were written before.
  Whole paths are still accepted as input.
- **A grid emptied by `NON EMPTY`.** The axis dimensions stay off the slicer, as on the
  reference server (the block path put them there).

Open:

- Sums in another order: the last one or two of 16 significant digits (largest seen
  2.4e-15 relative).

### Memory

Both servers fresh, the same model, Windows process counters (`sample.mjs` reads them at the
start and the end of the run):

| | Reference server | SalTyDB |
| --- | --- | --- |
| private bytes after start | 1,923 MB | 345 MB |
| private bytes after the 192 requests and the writes | 2,441 MB | 1,737 MB |
| peak working set | 2,196 MB | 1,860 MB |

Cube by cube SalTyDB stays under the reference server throughout. Before the `NON EMPTY` fix
above, the sales crossjoin alone raised its peak to 4.4 GB (5.0 GB over the whole run, more
than twice the reference server's), and the run ended at 2.95 GB private. Rule totals kept
for later queries are what most of the 1.4 GB the run adds is: the first sales query alone
adds 0.8 GB.


## Sampled against a stress model

A second model, generated to push rules and hierarchies further than the ported test model:
8 cubes and 18 dimensions with ragged hierarchies 2 to 7 levels deep, elements under up to 12
parents, weights from 1e-12 to 1e9 (1/3, -1, 0, 0.5, chains of -1 and 1.1 twenty deep), a
36-level cumulative chain of months, rolling 12-month windows, a leaf without data,
alternate hierarchies; 645,000 power-law sparse cells; rules with month-by-month roll-forwards
through attributes, `DB` with attribute-chosen elements, prices copied onto every cell of a
6-dimensional sales cube (billions of non-zero rule cells), `C:` rules blocking a total,
last-child balances by `ELCOMP(ELCOMPN)`, every `Consolidated...` function, string rules,
`ELISANC`, `ELPAR`, `DAYNO`, `STR`, and a cube with no `SKIPCHECK` where every cell is
calculated. `AllowSeparateNandCRules` is off. The model is generated from a seed (no real names
or figures) and lives outside the repository with the reference servers; `sample.mjs` ran its 11
shapes per cube plus 43 targeted queries (`COMPARE_EXTRA`), 148 requests.

| | Reference server | SalTyDB |
| --- | --- | --- |
| first time, all requests | 245.8 s | 29.9 s |
| best of two more runs | 21.1 s | 1.1 s |
| private bytes at the end | 1,073 MB | 817 MB |
| peak working set | 965 MB | 1,397 MB |

The peak is one query (every scenario by every sales measure at the top of everything: 1.4 GB
while it runs); at the end SalTyDB holds less than the reference server. Since totals are
summed from few children (rule engine, finding 4) that query peaks at 0.97 GB against the
reference server's 0.96 GB, in 3.0 s instead of 5.7 (8.4 s there).

What the model found, all fixed and covered by tests (the first run: 116 s against 252 s,
four errors and a crash):

- **A crash.** A listing of the cells a rule can give, narrowed by a predicate, widened each
  key over every unit, item and partner and asked for 116 GB; the listing now counts what a key
  widens into before writing it, and stops at its cap (1.6 GB transient on other queries, gone).
- **Refused totals.** A price copied from another cube onto every cell
  (`DB('Price Book', !Scenario, !Tick, !Item, 'Price')`), a discount taken from an override or a
  partner attribute, and a product of factors over two dimensions of 6,000 and 5,000 elements
  had no sparsity to follow and too many cells to walk: three new closed forms (rules guide,
  "Consolidations that need no leaves") answer them in milliseconds, checked by hand against
  the leaves (7.2e12 = 194 unit weights x 6,000 partners x the price list's total).
- **Wrong answers.** String rules after an `N:` or `C:` statement for the same area were never
  reached (the note on every unit was empty); `STR` rounded 25.15 to 25.2 (the reference server
  rounds the exact binary value: 25.1); `ELISANC` of an element and itself was 1 (0 there);
  `DAYNO` of a string that is not a date was 0 (an error cell there) and rolled a day past the
  month over (it is the month's last there); `Consolidated...` functions counted leaves of
  weight 0.
- **Slow first reads.** A peak price beside every unit (61 s, now 0.1 s: the figure is the same
  for every row, read in blocks and kept per data version); a zero-suppressed grid next to a
  text rule (13 s, now 1.0 s: the text rule's cells are listed with the others); 31 million
  item-partner tuples next to a margin rule (refused by the memory guard, now 0.5 s against
  0.6 s: candidates of a statement for totals come from the cells it reads), whose margins
  walked every leaf of the totals they read (39 s before that).
- **Memory.** Sets of candidate cells kept for later queries had no limit but their number: one
  query left 1.05 GB of them. They are now kept within 256 MB (sets) and 128 MB (per statement);
  the same query leaves 1.2 GB in all instead of 2.0, as fast. (One measurement of the perf suite,
  a zero-suppressed crossjoin of 40,000 rows, swung between 29 and 70 ms. Not the budget: the
  cube has no rules. The allocator hands the memory of the query before, a million rows, back to
  the system a few milliseconds after it is freed, and the next query faults it in again. Where
  that lands moves with any purge delay, and only never purging, which holds the memory, takes
  it away; the test now also waits for the load to be merged before it times anything.)
- **A regression caught on the way.** The override form at first took any `IF` whose else-branch
  is linear: a condition on units over a million cells read each one by one (4.3 s against
  0.17 s for eight concurrent readers). It is now taken only when the else-branch is not bounded
  by cells of the same cube.

Differences left, each worked out by hand from the leaves, are the reference server's feeders:
US dollar rates where no euro rate feeds them, parent headcounts only where a unit has its
own, sums of prices and discount rates only where units are. The leaf without data was first
taken for a total without children: its US dollar rate (1, by rule) is unfed there, so the
reference server leaves it out of the totals and averages above it (an average over 96 cells
there against 97 here, solved from the two answers). A total without children, added to both
servers, is the same on both: no leaf rules at its cell, nothing in the totals above it,
no leaves for `Consolidated...` functions.

## Sampled against cash-flow metric rules

The day metrics of a ledger's cash-flow dashboard (days of sales outstanding, days of inventory,
payables days, the cash cycle that adds and subtracts them, inventory turns and month-on-month
movements), taken statement for statement from a private rule example and run on synthetic data
(637,000 cells, 8 dimensions, two lookup cubes) on both servers: `C:` statements that pick the
quarter-end month by the period's level (`ELLEV`, `ELCOMP`), versions chosen through a lookup cube
(`IF(DB('Version Lookup', !Version, !Period, 'Start') @= '1', 'Prior Plan', !Version)`), prior periods two
deep through an attribute (`ATTRS('Period', ATTRS('Period', !Period, 'Last'), 'Last')`), `RoundP`,
`\`, `CONTINUE` and `STET`. `AllowSeparateNandCRules` off.

Every metric at its reporting measure agrees with the reference server, across periods, versions
(the virtual-version path included), profit and cost centers. At the rate measure, the totals the
`N:` statements give differ: the reference server adds only fed cells. Worked out by hand, a
movement summed over all months is the last month's balance (1,358,462.31 here; the reference
server's 6,155,434.76 leaves out every month that went to zero), and a days ratio read at
the total of the currencies and placed on all three currencies sums to three times the ratio here, once
there (only the currency with data is fed): see the compatibility notes.

First reads were slower (warm ones faster everywhere):

| Query (first time) | Reference | SalTyDB before | SalTyDB now |
| --- | --- | --- | --- |
| cash cycle by profit center by period (2,345 cells) | 0.19 s | 0.98 s | 0.16 s |
| 12 metrics by version (96 cells) | 26 ms | 194 ms | 77 ms |
| 12 metrics by period at the rate measure | 0.17 s | 0.53 s | 0.31 s |
| all 9 queries | 0.66 s | 2.5 s | 0.88 s |

- **A chain of totals ran out of rounds.** A cell stops at the first total it has to ask for, and
  the totals asked for are read together between rounds. The cash cycle reads day metrics, which
  read quarter-end months, which read ledger totals: a round per link, and with three rounds 6,900
  totals were left to the last one and read one by one (1.17 s of 1.26). Up to eight rounds now; a
  round that asks for nothing ends the loop.
- **Small blocks of totals a statement gives skipped the kernels.** Below 256 cells a block was
  read cell by cell, each total its formula reads summed alone. Sixteen or more such totals now go
  to the kernels whatever the block's size.
- Conditions that read a lookup cube at elements the cell's own elements choose are worked out
  once per combination of those elements in an evaluation, as conditions over elements were.

## Sampled against a full ledger rule file

Every statement of a private general-ledger rule example (1,313 statements; `SKIPCHECK`, feeders,
`ConsolidateChildren`, `Consolidated...` functions, currency conversion through a rate cube and
attributes, virtual versions, attributes of attributes), run on a synthetic model on both servers:
8 dimensions in the ledger cube, 45 cubes and 140 dimensions around it, 1.4 million cells
generated from each statement's area and the cells it reads. Each statement's area was queried
at leaves (all 1,313 agree; 1,191 give values) and at totals (a quarter, all profit centers:
1,310 agree).

The three left at totals are the reference server's feeders: a leaf statement `1 - (a + b)` is 1
at every leaf whose inputs are empty, and the totals here add it for each of the 70 profit
centers where the reference server adds only the fed ones; two return-on-assets ratios are 1
where the assets are negative but nothing feeds the ratio. The port now reports the first kind
(`saltydb.RuleWarnings`: "gives 1 where every cell it reads is empty"). Run without `SKIPCHECK`
the reference server answered 32 more totals differently: there it builds a total a rule reads
one dimension at a time through the `C:` statements of part-way totals, which a view of the same
cell does not (see the compatibility notes); with `SKIPCHECK`, as the file has it, all 32 agree.

Fixed along the way: `@` comparisons ignore case and spaces; an area naming two elements of one
dimension is rejected; `ConsolidateChildren` where the named dimension is at a leaf is the plain
consolidation; element functions on a dimension that does not exist give `''` or 0;
`Consolidated...` functions on a missing element or cube give an error cell; `CellPutN` into an
attribute cube at a consolidated element is allowed. All as the reference server answers.

| Query (first time, reference server freshly loaded) | Reference | SalTyDB before | SalTyDB now |
| --- | --- | --- | --- |
| consolidated accounts by FY months, totals (2,208 cells) | 228 ms | 210 ms | 207 ms |
| all accounts by quarters, `NON EMPTY` | 152 ms | 235 ms | 95 ms |
| 60 consolidated accounts by 34 versions (2,040 cells) | 453 ms | 1,845 ms | 203 ms |
| profit centers by consolidated accounts | 31 ms | 101 ms | 32 ms |
| leaf accounts by months, one profit and cost center | 21 ms | 30 ms | 16 ms |
| measures by consolidated accounts | 177 ms | 168 ms | 136 ms |

Warm reads are 3 to 40 ms here against 19 to 41 ms there. Memory with the model loaded and all
queries run: 172 MB here, 440 MB for the reference server with its feeders.

- **`ConsolidateChildren` was not for the kernels.** A headcount at the year is the average of its
  quarters, each the average of its months: every version's cell went to the general evaluation
  and summed its twelve month totals one by one (720 ms for 34 versions). The kernels now sum the
  children themselves, their totals asked for with the grid's other totals.
- **A cell asked for one total per round.** The kernels stopped at the first total a cell had to
  ask for, so a cell reading twelve totals needed twelve rounds (there are eight) and the rest were
  read one by one. Both sides of an operator, and every child of `ConsolidateChildren`, now ask
  for theirs in the same round: one round instead of eight.
- **A number read through attributes sent cells to the general evaluation.** A lookup the kernels
  hand back to the general evaluation (`NUMBR(DB('}ElementAttributes_Period', DB(..), 'Number'))`)
  was only accepted when it read text; numbers are accepted too, and one that reads none of the
  cell's elements is worked out once per evaluation.

## Sampled against a reporting rule file with alternate hierarchies

Every statement of a second private rule example (46 statements over 1,080 lines; `SKIPCHECK`,
feeders, statements chosen by `IF(...)` conditions ending in `CONTINUE`, hierarchy names built
from attributes: `ATTRS(...) | ':' | !dim`, `'Dim:' | ATTRS(...)`), run on a synthetic model on
both servers: a 10-dimension cube with alternate hierarchies on four dimensions, seven cubes
around it, 437,000 cells. Each statement's area was queried at leaves and at totals, with the
source's `AllowSeparateNandCRules` both off (the reference server's default) and on.

- **Leaves:** all 46 agree, either way.
- **Totals:** 43 agree; the other 3 differ in 117 cells, each one the reference server's feeders
  (its total equals the sum of its fed leaves to the last digit, ours the sum of all of them).
- **Statements that decide no cell:** commenting each out found four that never decide a cell on
  either server. Two repeat the statement before them word for word; one has the area of an
  earlier statement whose condition is weaker and whose formula is the same; one, a `C:` statement
  over cells an earlier `N:` statement's area holds, runs only with `AllowSeparateNandCRules` on.

Fixed along the way, each as the reference server answers:

- `'Dim:'` with an empty hierarchy name (an attribute that is empty for a total) names no
  dimension: the element functions read `''`/0. It was read as the default hierarchy, so a total
  of versions took a statement meant for one version, and 25 statements' totals differed.
  `':Element'` is the default hierarchy's element.
- Processes: element functions take `Dim:Hierarchy` names and `Hierarchy:Element` /
  `:Element` elements; `ATTRS`/`ATTRN` of a dimension that does not exist abort the process; the
  missing-attribute message and the error log's last line at the error limit read as there.
- `CubeClearData` was refused as a whole (and cleared nothing) when rules calculate cells holding
  stored values. It is an operation of its own now (`Op::ClearCube`): every stored cell goes, those
  beneath rule cells too, and the log holds one small record instead of a zero per cell (437,000
  cells: 1 ms, 6 ms on the reference server). A process that clears a cube and loads it keeps the
  load's compact path (each cell held once until it commits): 1.7 s, as a plain load.

Performance:

- **A write asked whether a rule holds the cell by working out the rule's value.** Rules here
  divide by a total of the whole cube, and each write makes that total stale, so every refused
  `CellPutN` of a load computed it again: 76 s for a load of 437,000 rows into the cube, 38 s on
  the reference server. Only the `IF` conditions on the way to the branch a statement takes are
  evaluated now (a branch that cannot pass the cell on holds it whatever its value): 3.6 s. Reads
  ask the same question of cells, so the first reads after a load were slow until the totals were
  worked out again (5.4 s for one statement's grid, 0.2 s now).

- **A load left its last cells unsorted.** Large writes are sorted into runs as they land, but the
  remainder under a buffer's size stayed in the unsorted buffer until the store had been idle for
  half a minute, and every scan of a part of the cube walks all of it: small grids read three to
  five times slower right after a load than half a minute later (103 and 174 ms against 34 and
  31). A transaction of 16,000 cells or more now sorts what it left in the buffer when it commits
  (33 and 37 ms right after the load).

| Every statement's grid, first time, after a fresh load | Reference | SalTyDB |
| --- | --- | --- |
| at leaves, `AllowSeparateNandCRules` on (46 queries) | 18.2 s | 10.5 s |
| at totals, on | 10.7 s | 2.1 s |
| at leaves, off | 16.1 s | 6.6 s |
| at totals, off | 8.6 s | 1.2 s |

One small grid is still slower the first time (37 ms against 12 ms): it reads totals of rule cells
across the cube for a handful of cells, worked out over every leaf here and taken from the fed
cells there. Warm it is 6 ms here against 12 ms there.
Memory with the model loaded and every query run: 130 MB here (178 MB private), 348 MB for the
reference server with its feeders.

## Sampled against five more rule files

Five private rule files (an asset forecast of 9 statements, an asset register of 14, a
reconciliation of 34, a lease roll-forward of 33 and a tax detail cube of 50: 140 statements,
173 feeders) were each given a generated model on which every statement compiles, built the
same on the reference server and here, and compared statement by statement: the statement's
area with leaves elsewhere, with the top of every other dimension, and with months, quarters,
years and tops mixed. The reference server was compared twice: with the file as written
(`SKIPCHECK` and its feeders) and with every leaf summed (neither).

**Accuracy.** Against the every-leaf sums all 140 statements agree at all three shapes, after
one fix: `ELCOMPN('Dim', 'Hierarchy:Element')` found the element in its hierarchy and then
counted its children in the default one (0 where it is a consolidation only in the alternate
hierarchy), so a statement conditioned on it never applied. Every statement's sample was
checked to hold cells a rule changes (their values with the rules against without). With the
feeders as written the reference server's own answers differ from the every-leaf sums wherever
a statement reads a total of rule cells its feeders do not reach (6 statements of the
reconciliation at leaves, 4 of the roll-forward, 1 of the tax cube; most totals): the
difference recorded under "Totals over rule cells" in [tm1-compatibility](../tm1-compatibility.md).

**At scale** (the same models with 300 to 3,000 leaves in their large dimensions and 470,000
to 620,000 stored cells; the reference server with its feeders):

| Model | Load, here / reference | Memory after load, here | Slowest first query, here / reference |
| --- | --- | --- | --- |
| Asset forecast | 6.4 s / 22.0 s | 121 MB | 2.5 s / 2.8 s (a running balance by cost center, `NON EMPTY`; 9.4 s when first measured) |
| Asset register | 5.3 s / 17.4 s | 95 MB | 15 ms / 101 ms |
| Reconciliation | 3.4 s / 10.8 s | 83 MB | 0.17 s / 43 ms (a variance by plant, `NON EMPTY`; 6.4 s when first measured) |
| Lease roll-forward | 4.0 s / 11.1 s | 97 MB | 101 ms / 1,302 ms |
| Tax detail | 5.4 s / 21.9 s | 107 MB | 49 ms / 2 ms (one grand total) |

Every query's second run is faster here (1 to 31 ms against 2 to 298 ms). The reference
server's process was 400 MB before the first model and 826 MB after it (it does not give
memory back, so later models show no difference); its own first-model growth was 427 MB for
what took 107 MB here. (Its load of the tax model reported minor errors: its process read
the load file in another encoding and rejected the rows of two accounts whose names hold a
dash outside ASCII, more than a thousand of them. The file is the comparison's own; nothing
of the engine's.)

What the scale runs found, and what was done:

1. **A running balance over sparse items was not bounded** (this period's value = movements +
   the previous period's own, the previous period an attribute). Followed period by period
   for a few levels and then as a fixpoint with the period left open, the source cells could
   not be widened over the open position: "open" was taken for "unbounded", every cell of the
   area was evaluated (480,000 for 40 items of 20,000), and at 300 cost centers the total
   failed outright ("its sparsity is unknown") where the reference server answers in 20 ms.
   An open position is now listed as its dimension's leaves, counted after the source cells
   are reduced to the positions kept (2M keys of 75,000 items are 1.9M cells, not 52M).
2. **An attribute read through its cube was not a per-element value.**
   `DB('}ElementAttributes_Period', !Period, 'Last')` is `ATTRS('Period', !Period, 'Last')`
   written as a cell; unrecognised, it kept its statements out of the kernels and every cell
   went through the general evaluator. The running balance by cost center and month (2.8M
   rule cells) took 164 s; it takes 9.4 s (6.3 s of it finding the non-zero cells).
3. What rule cells work out on the way is kept for the other cells of the same query.
4. **A total in closed form read the leaves its statements do not give in closed form one at
   a time.** The reconciliation's variance by plant is a closed form over six parts a total,
   and the leaf parts (32,000 cells whose statements continue or leave the cell as stored)
   each went through the general evaluation, where every total of the same cube a statement
   reads is a consolidation of its own: 74,843 of them, 2.6 s in the engine (6.4 s over
   REST). Read as one block they go to the kernels, which sum such totals together: 0.43 s
   in the engine alone, 0.27 s over REST after the two queries before it
   (`leaves_a_closed_form_reads_are_read_together`).
5. **A balance leading back to itself was not recognised.** A set that leads back to one
   being listed, with only the computed position moved, is listed with that position open at
   once; the test compared the address of the cube's handle with the cube's and never held,
   so the previous period was followed exactly for four levels, each listing the area again,
   before the fixpoint. The running balance listed 25.3M keys and now 9.7M; the roll-forward
   benchmark lists 40% fewer (10.6M to 6.4M) and its first read takes 368 ms where it took
   465.
6. **Large sets were held several times over and sorted through an index.** Sets of more than
   four dimensions are sorted as packed 128-bit keys where their ids fit; a set joining a
   much larger one goes into the larger one's own vector; seed keys are reduced to one of each
   as they are made; a statement's set is not kept as a copy when it alone takes a quarter of
   what is kept; the kernels remember cells by their packed address. Listing the running
   balance's cells went from 4.5 s to 3.1 s, evaluating them from 3.6 s to 2.0 s.

7. **A fixpoint's later rounds listed again what the earlier ones had.** Each source of a
   statement now notes, for the fixpoint, the seeds it has listed with a position open, and
   lists only new ones (the last round of the running balance made its 6.2M cells again to
   find nothing new). Seeds widened over a position are made as runs already in key order and
   merged packed, not sorted whole; the keys a source maps are de-duplicated packed across up
   to 128 bits of tied positions, not only four. A round that finds most of the set shares it
   with re-entry instead of copying what is new apart.
8. **Which statement covers a total's leaves is remembered** by the cell with the leaves no
   statement names put together: the reconciliation's closed forms asked 231,000 times (113 ms)
   for a few hundred cells so masked.

9. **The kernels of a large slice added every cell they had worked out to the cells kept with
   the cube**, which serve later kernels of the same snapshot; a slice of many leaves is kept as
   the slice, and its 121 kernels only poured their cells into the shared maps: 0.43 s of the
   2.0 s the running balance's leaves took. Consolidations of 2^18 leaves or more read those
   cells and add none. (What looked like threads waiting on each other was mostly
   hyperthreading: 11 threads on 6 cores are 5.4 times as fast as one, each counting a whole
   core's time.)
10. **Large sets are kept as packed keys.** A set of 2^15 addresses or more, of five to
   sixteen positions whose ids fit 128 bits, is one sorted packed key per address: 16 bytes
   where twelve positions took 48. Sets read as before; unions, differences and intersections
   compare packed keys. Mapping a packed source to the cube reading it passes over a key that
   is, at the positions tied, one seen already, without unpacking it (the balance's 6.2M cells
   of 26 periods are 237,000 items: 0.5 s a pass to map them all, now 0.17 s).

With 4 to 10 the running balance takes 2.5 s over REST where it took 9.4 s (in the engine:
listing its cells 0.85 s, evaluating them 1.6 s), under the reference server's 2.8 s, and the
server's peak working set for it is 575 MB where it was 1.85 GB (286 MB after a restart, before
any query; 323 MB once the model's six queries are done and the allocator has given back what
it holds, half a minute later). Every cell of the model's six queries and of the
reconciliation's six was compared before and after each change: none moved.

The comparison with the reference server was run again on the build released as 0.9.0-beta.7,
the five models built afresh on both servers: against every leaf summed, all 140 statements
agree at leaves, at totals and at mixed levels, as before the sets were packed. With the
feeders as written the reference server differs at leaves in 5 statements of the
reconciliation and 1 of the tax cube, the under-fed totals recorded above.

Open, with their measurements:

1. **Evaluating the running balance's 2.85M leaves is 1.6 s on 11 threads** (about 0.7 µs a
   rule cell on one, counting the periods of the year before that each balance is followed
   back through). The reference server evaluates what its feeders reach, less than what holds
   a value: its `NON EMPTY` keeps 19 of the 300 cost centers, where all 300 hold a balance.
2. **That query's peak is twice the database** (575 MB for 286 MB): the set of 6.2M cells is
   99 MB packed, and the 2.85M cells evaluated are held with their values while they are
   summed.
3. **The reconciliation's variance by plant is 0.17 s against 43 ms** over REST: in the engine
   54 ms for the closed forms of its 6,072 totals, 35 ms finding the way to sum the 36,000
   totals those forms read and the time summing them, and about 100 ms reading the 32,000 leaf
   cells they read as one block. The reference server's answer with its feeders as written is
   0 at every cell (its feeders do not reach them); every leaf summed, 2,249 of the 5,592 cells
   hold a value. Its second run is 7 ms against 42.

## Server request path: audited

A code audit of the server crate (duplication, debt, missing tests), with what it changed on
the request path:

1. **Credentials are checked on the blocking pool, before the body is read.** A Basic login
   verifies an Argon2 hash (tens of milliseconds), and a bearer token may fetch the provider's
   keys over HTTPS (up to 10 s) or create a user: all of it ran on a reactor thread, where
   every other connection of that thread waited. A request with the session cookie alone (the
   usual case) is still looked up in place, with no hop. An unauthenticated caller no longer
   has a body of up to the request limit read and held first.
2. **Idle sessions are swept at most once a second**, not on every request (a pass over every
   session under the sessions lock per request). A session past its time is refused at its own
   lookup, swept or not.
3. **A token sent with every request has one session.** Each request with an application or
   OAuth token and no cookie opened a session kept until the idle timeout: a client at 1,000
   requests a second left 3.6 million sessions an hour, each swept over by every request.
4. **The provider's keys are refetched at most every 30 seconds** for tokens naming an unknown
   key (each was an outbound request anyone could cause).
5. The resource modules' private copies of the same helpers (body parsing, `$select`,
   `@odata.context`, key text, the clock) are one copy each in `rest/mod.rs` and `odata.rs`;
   three public functions nothing called are gone.
6. The member filter's `unsafe impl Sync` (the principal's per-request caches are not
   synchronized; only the request's thread resolves members while workers compute cells) is
   checked in debug builds on every call; release builds carry nothing for it.

7. `rest.rs` (5,300 lines) is a module of six files by its own sections: `rest/mod.rs`
   (replies, security wrappers, dispatch), `graph.rs` (the entity graph), `render.rs`,
   `cells.rs` (streamed cellsets), `writes.rs` and `actions.rs`. Only what another file
   uses is visible to it. Nothing moved between crates, so inlining is as it was.
8. Clippy is clean. What the code base answers no to is stated once, in the workspace's
   `[workspace.lints.clippy]`: index loops over parallel arrays, nested generic types
   written where used, kernels with many arguments. Two allowances are local and say why:
   a command given back whole where it is not split into pieces (moved on at once) and the stored cellset's enum
   (one per cellset; a box would be a pointer to follow per cell read).
9. The workspace is formatted by `rustfmt` (`cargo fmt --check` passes), with the
   repository's `rustfmt.toml`.

## Consolidation engine: audited

An audit of everything that turns leaf cells into totals (`cube.rs`, `slice.rs`, `dimension.rs`,
the consolidation paths of `rules/consolidate.rs`), for accuracy first, then speed and memory. Each
finding was shown by a failing test before it was changed (`--test consolidation`); where TM1
defines the answer, a small model was built on the reference server and compared cell by cell
(read one by one, as one grid, and again), and every TM1 answer worked out by hand as well.

### Wrong totals, fixed

| Finding | Before | After | Test |
| --- | --- | --- | --- |
| A total kept between reads was moved forward by weight times difference per changed cell, and a result tiny next to what moved was set to zero | after 1e12 came and went beside 0.5: 0; in a random run -1214.3749 where the cells sum to -1214.4909 (rule totals: 1800000000376.3125 against ...376.3887) | the kept total is its compensated sum (a value and what the value leaves out); a changed cell's term as it is now is added and its term as it was taken away, as wholes; a total left tiny and not zero is summed again from its leaves. Over 400 random steps with amounts from 0.001 to 1e15, kept totals equal totals summed afresh: zero where those are, else within 4 units in the last place | `a_total_kept_up_to_date_keeps_its_digits` and the three beside it, `kept_totals_are_the_totals_summed_afresh_*` |
| The parts of a scan summed on several threads were added as rounded values | 160,000 tenths that cancel but for 1e-7: 1.0000007932831068e-7 | 9.999999994736442e-8, what one thread gives | `amounts_that_cancel_across_scan_threads_leave_no_residue` |
| What a rule cube keeps is kept by the versions of the cubes its rules read, and a private copy of a cube (a sandbox's, a transaction's) counted its versions on from the base cube's | a rate changed in a sandbox: the total of the cube reading the rates was the sandbox's 28 for everyone after the next write to the rates (22); a transaction's half-way total, 28, was read after it committed (34); two sandboxes showed each other's totals | private copies take versions from a range of their own, each given once; totals and slices worked out through them are not kept to be brought up to date | `totals_seen_through_a_sandbox_stay_in_the_sandbox`, `totals_read_inside_a_transaction_stay_in_the_transaction` |
| The closed form of a linear statement took a cell of another cube named at a consolidated element as that cube's sum of leaves | `DB('Shades', !Kiln, 'AllTints')` with `['AllTints'] = C: 7;` there: 12 for four kilns (TM1 and the leaves: 28) | not taken where a statement of the other cube can give the totals read | `a_total_of_a_rule_reading_another_cubes_rule_total` |
| Finding the statement that covers a total's leaves stopped at a string statement whose area held some of them | `['k1'] = S: 'checked'; ['Glazed'] = N: ['Baked'] * 2;`: 16 (TM1 and the leaves: 20) | statements numeric leaves pass over are passed over there too | `a_string_statement_does_not_hold_the_leaves_of_a_total` |
| A string written to a cell a rule tests changed no listed cell, so the kept total of the rule's cells was taken as up to date | 51 where the leaves summed to 69, until a number was written | a cube notes its last string write; what rules keep is not brought up to date across one | `kept_totals_follow_what_they_depend_on` |
| Leaves reached only through a child of weight 0 were leaves of the total, with weight 0 | an error cell beneath such a child made the total an error cell (TM1: a number); `P300` on an empty total wrote into them and `C` cleared them (TM1: neither); a total split over a dimension's leaves left out a leaf whose weights cancel, so it was a number in a grid and an error cell alone | a child of weight 0 is no part of its parent; a leaf whose weights cancel stays and is summed over the leaves (an error cell there makes the total one, as on TM1) | `a_child_of_weight_zero_is_no_part_of_a_total`, `spreading_leaves_what_is_beneath_a_child_of_weight_zero` |
| `[area] = N: a; C: b;` was a syntax error, and a rule text with an error is inactive as a whole | every rule cell of the cube read as stored | two parts of one statement; a cell passes over the part for the other kind, also after `CONTINUE`. `C:` before `N:` stays an error, as on TM1 | `a_statement_with_a_formula_for_leaves_and_one_for_totals` |
| Choosing between a scan and lookups multiplied a grid's leaf combinations by eight without a bound | 26 dimensions of 32 leaves: an overflow in a debug build; in a release build each total summed with a scan of its own | the product stops at the largest count | `totals_over_more_leaf_combinations_than_can_be_counted` |

### Slower than it should be, fixed

The stamp of the data a cube's rules read was the cube's version times 1,000,003 per cube read,
plus that cube's version. With three cubes read it passes 2^62 from the fifth write on, and
stamps from 2^62 up mean "changes unseen" (cubes on other nodes): nothing was kept by three
states in four. A grid of two totals over a rule reading three lookup cubes was summed again
after 31 of 40 writes and brought up to date after 9; now 0 and 40
(`grids_of_rules_reading_several_cubes_are_brought_up_to_date`). The versions are mixed through
every bit and the stamp kept below 2^62.

### Compared with TM1

Five models on the probe (prefix `ZzCons`, removed afterwards), 2,245 cells in all, each read
three ways here: elements under several parents, weights -1, 0.5, 0, -0.25, -2 and 1.5, totals of
totals with shared leaves, an alternate hierarchy, totals in three dimensions at once, `N:`
statements beneath totals, `C:` statements (one blocking a total, `ConsolidateChildren` over a
child with a `C:` value of its own, `STET` at a total, a ratio of two totals), a statement
without a qualifier switching on `ELLEV`, a share of a total read at every leaf, string cells and
`S:` statements at totals, error cells (7 over 0) beneath totals, and the two-formula
statement with `CONTINUE` in either part. After the fixes above every cell agrees; before them
the differences were the zero-weight and two-formula rows of the table. `AllowSeparateNandCRules`
was off there (the probe's setting). The on side was compared afterwards on a second server
with the setting on: one cube of 400 cells (statements for leaves and for totals over the same
areas in either order, `CONTINUE` and `STET` between them, a statement with both formulas,
`ConsolidateChildren`, a statement without a qualifier, a string statement, weights 1, -1 and
0.5 under nested totals), every cell read one by one and as a grid, in both settings: all agree
but two cells with the setting off, where the reference server rolls up what `C:` statements
give the children of a total that has nothing stored beneath it (see "Rules reading a total in
a cube without `SKIPCHECK`" in [tm1-compatibility](../tm1-compatibility.md)). The tables are
the test `totals_with_separate_statements_for_leaves_and_totals`. Totals over a cube led by
another node of a cluster are `totals_over_cubes_led_by_other_nodes` (`--test cluster`), which
found what a query keeps of its rule cells kept from the pass that only notes the cells of
other nodes: a ratio of two such totals read empty.

### Examined and left as it is

* **A sum that held 1e15 keeps the digits of what stays down to about 1e-17, not further.** A kept
  total is two doubles; a third would be needed for more. Against a fresh sum that is at most a
  few units in the last place, the same as the open item on sums in another order.
* **A total kept by weight times value is exact only as far as the products are.** With weights
  that are not powers of two, a fresh sum and a kept one round the same products the same way
  (the term taken away is computed as the term added was), so they agree; nothing more to gain.
* **A string write makes what rule cubes keep be worked out again at the next read**, whether or
  not a rule reads strings: telling the two apart needs what each statement can read through
  `DB`, which is not kept. Cubes written with remarks between reads of rule totals pay a full
  consolidation per remark, as they did before totals were kept at all.
* **A sandbox's or a transaction's reads keep no slice and no single total to bring up to
  date.** They never could be brought up to date (a private copy's writes are not listed);
  repeated reads of the same state are still answered from the cache of rule totals.
* **A query through a sandbox does not read the base cube at one version**: the overlay reads
  the base cube as it is at each read, so a grid read while the base is written can hold cells
  from before and after the write. Each cell is right for some moment; the next read starts
  from a fresh overlay. Not changed: it needs a snapshot of the base cube under the overlay.
* **`leaf_weights` walks every path** from a total to its leaves (no sharing between a total
  and the totals beneath it): a lattice of totals with two parents each, twenty levels deep,
  would take a million steps once per total and dimension version. Not seen in the models
  sampled (the stress model's deepest chains are single paths); left.
* **Memory:** a kept single total is 16 bytes of sum where it was 8 (up to 65,536 per cube), a
  kept slice 16 per cell where it was 8 (eight slices per cube). Nothing else grew.

### Found sound

Weighted leaf expansion over several parents and nested totals; consolidation in several
dimensions at once by enumeration, by scan and as a slice, and the choice between them; the
overlay and older-values views a scan corrects itself by; closed forms for stored, constant,
dimension-only and same-cube linear statements, and partly covered totals; `ConsolidateChildren`
in the general evaluation and in the kernels; totals a `C:` statement gives against totals
summed from leaves (each kept apart); what totals follow when cells, hierarchies, weights,
elements, attributes and rules (here or in a cube read) change; concurrent first reads.

### Measured

`node tools/perf/run.mjs --suite query_perf --repeat 3` before and after, 554 figures: no work
counter moved by more than its tolerance. Times: 133 figures better and 4 worse, but the
baseline was taken while other builds ran on the machine, so the times say only that nothing
got slower by more than the noise; the four worse ones are tail latencies of reads beside a
writer (0.2 to 0.9 ms and the like), which swing from run to run.

## Zero suppression: audited

Every place that decides "this cell, row or record is empty" was read, compared with the
reference server on one model (three cubes: no rules; rules with `SKIPCHECK` and feeders for some
cells; the same rules without `SKIPCHECK`) and measured. What counts as empty, and where the
reference server differs, is in [tm1-compatibility.md](../tm1-compatibility.md#zero-suppression);
the model and its answers are the test `zero_suppression` (`saltydb-core`).

### The mechanisms

| Mechanism | Decides by | Driven by | Agrees with the others | Agrees with the reference server | Cost measured |
| --- | --- | --- | --- | --- | --- |
| `NON EMPTY` on an axis (grid of elements, calculated members, cell by cell) | The value read, stored or calculated | Under 2^20 cells: the grid, read in blocks. Above: the cells that can be non-zero (`sparse_non_empty`), then the exact test on what is left | Yes, in all four ways of working it out, after the two fixes below | Yes for stored cells; by value where it answers by feeders | 15,740 rows of 40,000 tuples at a total: 40 ms (reference 52 ms); 20,000 of 8M leaf tuples: 31 ms (80 ms) |
| `NonEmpty`, `NonEmptyCrossJoin` | The value read | As the axis | Yes | Yes (`NonEmptyCrossJoin` is not in the reference server) | 15,740 of 40,000: 40 ms (73 ms) |
| `Filter` on a value, `Count(..., EXCLUDEEMPTY)`, `IsEmpty` | The value read | The set, cells read ahead in blocks | Yes, after the `Count` fix | Yes | not a suppression path of its own |
| Native view `SuppressEmptyRows`/`Columns` | `NON EMPTY` of the MDX the view compiles to | As the axis | The same code | Yes | as the axis |
| View as a process's data source (`ViewExtractSkip...Set`) | The value read; consolidated cells by their element types | Zeros and consolidations skipped: the stored cells, and with rules the cells the rules for leaves can give. Otherwise the view's combinations, leaves only when consolidations are skipped | Yes, after the rework below | Yes, but for feeders and for strings at totals (documented) | below |
| `ViewZeroOut` | Stored cells no rule gives | The stored cells | n/a | Yes | below |
| Cell `$filter` (`Value ne null`, `ne 0`, `gt 0`, `ne ''`) | The value of the cellset's cell | The cellset | Yes | Yes | not measured: a pass over cells already made |
| Sandbox | The sandbox's value over the base | The overlay's cells are in every scan above | Yes | Yes | not measured separately |
| Cell security | Rows: the value held. Expressions: empty | n/a | Yes, after the fix below | Yes | a lookup per cell read, only for users with a `}CellSecurity_` cube |
| Spreading through a suppressed cellset | The cube's cells, not the cellset's rows | n/a | n/a | Yes | not measured |

### Found and fixed

Each was shown by a failing test first.

1. **A string stored at a consolidated coordinate lost its row on a large grid.** Above 2^20
   cells the candidates come from the cells; a stored string was taken through the leaves like a
   number, and one stored at a total matched no member. The same query under 2^20 cells kept the
   row. Strings do not roll up: a stored string now keeps the tuples of its own members.
2. **A string a rule gives did not count under `NON EMPTY`**, while `NonEmpty`, `Filter` and a
   view extract counted it. The exception copied the reference server's unfed strings; in its
   cube without `SKIPCHECK` it keeps such rows, and with `FEEDSTRINGS` the fed ones. Now by the
   value, like a number a rule gives. This also takes a `rule_applies` lookup per string cell out
   of the suppression pass.
3. **`Count(set, EXCLUDEEMPTY)` counted empty strings** (16 of 16 where 2 hold text).
4. **Cell security: expressions read hidden cells.** `Filter`, `TopCount` and calculated members
   read a cell the user may not read as it is, which told its value. They read it as empty now
   (the reference server's answer); grids with calculated members take the cell-by-cell path for
   such users, so every read is checked. Users without cell security on the cube pay nothing.
5. **An axis emptied by `Filter` or `NonEmpty` put its dimension on the slicer.**
6. **View extracts** (one change to `ti/source.rs`):
   * With rules in the cube and the settings a view starts with, every combination of the view's
     members was read one cell at a time, consolidated cells computed and then left out, and a
     view of more than 20 million combinations was refused. The cells are now listed from the
     stored cells and from what the rules for leaves can give (`rules::nonempty_leaves`, the
     consolidation engine's own lists) and read in blocks.
   * The `ViewExtractSkip...Set` settings were the run's, not the view's.
   * `ViewExtractSkipConsolidatedStringsSet` had no effect; with zeros kept and consolidations
     skipped every empty string at a consolidated coordinate was given.
   * With rule values skipped and consolidations kept, a total still held the rule values beneath
     it.
   * Where the combinations are walked they are the leaves' alone when consolidations are
     skipped, and are read in blocks.
   * `ViewDestroy` of a view that is not there was a minor error.

### Measured

Over REST, the build before against the build after and the reference server (same machine,
sessions reused, second run of each; a cube of three dimensions of `n` leaves under one total by
three measures, one a rule `['twice'] = N: ['base'] * 2;`, fed on the reference server). The
first two rows were taken on a quiet machine; the others with both builds run in turn while the
machine was compiling, which about doubles every time (the reference server's are from the quiet
machine):

| Request | Before | After | Reference server |
| --- | --- | --- | --- |
| View extract, defaults, 100^3 x 3 (3.1M combinations), 5,000 stored: 10,000 records | 2.9 s | 27 ms | 54 ms |
| The same, 200^3 x 3 (24M combinations), 20,000 stored: 40,000 records | refused | 83 to 100 ms | 116 ms |
| View extract, rule values skipped, 200^3: 20,000 records | 52, 58 ms | 67, 56 ms | 79 ms |
| `NON EMPTY` a x b leaves at the total of c, 200^3: 15,740 rows | 62, 82 ms | 64, 58 ms | 52 ms |
| `NonEmpty(a x b, {twice})`, 200^3 | 110, 110 ms | 99, 101 ms | 73 ms |
| `NON EMPTY` a x b x c leaves (8M tuples), 200^3: 20,000 rows | 84, 86 ms | 92, 87 ms | 80 ms |
| `ViewZeroOut` of the cube, 200^3 | 70, 76 ms | 71, 77 ms | 140 ms |

On the quiet machine the build before took 40, 40 and 31 ms for the three queries (the reference
server 52, 73 and 80 ms). The server's peak working set over the whole run of probes was 150 MB
before and 90 MB after (the walk of 3 million combinations against the list of 10,000 cells).

In process (`memory_of_zero_out_and_rule_extract`, `--test process_memory`; allocations counted):

| Work | Before | After |
| --- | --- | --- |
| View of a cube with rules read as a data source, 1M records (half of them rule values) | not possible at this size (3M combinations took 2.9 s for 10,000 records) | 0.94 s, 57 bytes held per record |
| `ViewZeroOut` of 1M stored cells | 0.73 s, 222 bytes held per cell | unchanged (see below) |

The 57 bytes per record of the extract are the list of candidate cells (12 bytes of coordinates
each in this cube, kept by the engine for the next consolidation of the same region) and the
cells by their places (16 bytes each).

### Left alone, and why

* **`ViewZeroOut` holds 222 bytes per cell it empties** (a million cells: 211 MB at its peak). The
  guess that the cost was the list of writes made before the first is written did not hold:
  written in blocks of 65,536 the peak was 224 bytes per cell, so the change was not kept. The
  cells are held by the transaction that empties them and by its commit (a `CellPutN` of as many
  cells holds 51). Open: empty a region as one operation, as `CubeClearData` does a cube.
* **Calculated members under `NON EMPTY` count by their value.** The reference server keeps a
  tuple by the stored cells beneath it whatever the member evaluates to (a constant column keeps
  no row; a difference that is zero keeps rows of empty cells). A matter of definition, decided
  before this audit and tested (`non_empty_axes_suppress_empty_tuples`); documented.
* **`NON EMPTY` and `NonEmpty` keep the row of a cell the user may not read.** As on the
  reference server. That a row exists is told; what it holds is not (finding 4).
* **A grid just under 2^20 cells is read in full to suppress it.** One block read (a region scan
  for leaves), bounded at a million cells; the candidates path has a fixed cost that loses below
  that. Not changed.
* **A view extract that keeps zeros, or keeps consolidations, walks the view's combinations**, up
  to 20 million. With zeros kept the answer is that large; with zeros skipped and consolidations
  kept the totals that can be non-zero could be listed as `sparse_non_empty` lists them for an
  axis. Not done: no measurement or model asks for it, and the walk now reads in blocks.
* **A view of more combinations than a 64-bit number holds** (every element of a dozen large
  dimensions) keeps its cells with their coordinates to order them (about 120 bytes a cell where
  the usual path holds 16). Correct; the smaller form needs a wider place.
* **The candidate list of a view extract is held whole** (4 bytes per dimension per cell) before
  it is read. It is the list the consolidation engine makes and keeps for totals of the same
  region; streaming it would need that engine to yield as it scans.
* **`Cells($filter=Status eq 'Null')`** answers no cell on the reference server (it compares the
  enumeration by number) and the null cells here. Seen in passing; not a suppression path.
* **A view over an attribute cube as a data source** was not examined.

Not verified: the reference server's behaviour with `UNDEFVALS` under `NON EMPTY`; multi-node
(clustered) queries, where the cells of a cube are read on another node; hold-outs of the private
models' real views (only shapes were read). The full work-counter baseline (`tools/perf/run.mjs`)
is recorded below.

The work-counter baseline (`tools/perf/run.mjs`, suites `query_perf` and `process_memory`, one run,
compared with the baseline accepted on this machine): no work counter moved past its 10%. The
timings of that run say nothing: the machine was compiling for another task and every figure,
the process loops and write paths this audit did not touch included, came out about 2.5 times
slower (median +158% over 307 figures). A run on a quiet machine with `--repeat 3` is still to do.

## Checked and sound

Not to be audited again without a new reason: the blocked Bloom filters and their bits per key;
frame-of-reference key blocks and decimal-scaled value blocks; zone maps; the AVX2 kernels
(no further SIMD is justified until the per-cell costs above are gone); tiered merges under
load; the zero-propagation algebra of the feederless engine and its randomized soundness test;
closed forms for constant, dimension-only and linear statements; linear maintenance of
consolidations; slices fed in one pass; cell writing straight into a reused buffer; sparse
`NON EMPTY` crossjoins; limit pushdown into `Filter` and `Generate`; streaming with
backpressure; reads never delayed by admission; readers never blocked by writers; log framing
and recovery; checkpoints that write each run once; consensus timings; number parsing (the
standard library's is already the fast algorithm); variables resolved to slots at compile time.

## MDX request shapes: candidates

Taken up so far (measured, in the table of what is fixed above): 1 (`Generate`), 2 (neighbours
within a level), 10 (the `-` of sets, `DistinctCount`, `Extract`, `DrillupMember`), 9 (the
cubes a query reads), the first half of 7 (a calculated member's expression is shared) and of
6 (`Rank`, the median family and `Filter` read shared sets in place); then 3 (cell security
per cellset; the member part did not hold, see there), 4, 5, 8 and 12; then the rest of 6
(`Order`, `TopCount`, `Except`, `Intersect`), 13, 14, 16 and 17. Measured and left: 7 (300
members written out: 20 ms for 1,000 cells), 15 (did not hold), 19 (`TM1Sort` and
`TM1FilterByPattern` of 30,000: 20 and 9 ms). Not taken up: 11 (an attribute filter of 30,000
members takes 30 ms in all, which bounds what name lookups cost there), 18 (needs a measurement
on an axis with attributes), 20 (not proposed). Of 7, what is left is 9 µs a cell for a set of
300 members written out (its expression hashed and compared at every evaluation); of 6, the
copies `Generate` and the drill functions still make of their second sets.

These are findings from reading the code of the MDX engine (`mdx/eval/`, `mdx/mod.rs`) and of
the server's side of a query (`saltydb-server/src/mdx.rs`, `rest/`, and `security.rs` where a
query calls it), looking for work that follows from the shape of a request and is repeated per
tuple, per cell or per query although it depends on less. As written, none of them had been
measured: the figures below are estimates from the code and the measurements in this document at
the time; what each came to is in the table of what is fixed and in the paragraph above. Line numbers are those of the files
as they were when this was written. The findings are in order of expected gain against risk, the
surest first; where a finding is uncertain it says so. The example names are made up.

1. **`Generate` builds its set of tuples seen anew for every tuple of its first set.**
   *Where:* `eval.rs`, `call`, `"generate"` (2652 to 2666), and `union` (5028 to 5041).
   *Today:* for every tuple of the outer set the inner set is evaluated and `union(out, s, all)`
   is called. Without `ALL`, `union` makes a new hash set, copies every tuple gathered so far
   into it (a vector each), and makes a new output vector. The work is the square of the result.
   The `Union` function does the same once per argument (2574 to 2585), which only matters with
   many arguments.
   *Shape:* `Generate` over a long set without `ALL`, the usual way to write "the parent of
   each", "the top three under each":
   `Generate({[Shop].[Shop].[All].Children}, TopCount([Shop].[Shop].CurrentMember.Children, 3, [Figure].[Figure].[Amount]))`.
   *Change:* keep one set of the tuples seen for the whole loop and push only new tuples.
   *Not valid when:* nothing changes in the result (first occurrence kept, in order); the limit
   test after each outer tuple stays as it is. With `ALL` nothing is to be gained.
   *Estimate:* 30,000 outer tuples giving one tuple each copy and hash about 450 million tuples;
   at 50 to 100 ns each that is tens of seconds, against a few milliseconds. Sure of the square,
   less sure of the constant.
   *Measure:* a `Generate` case in `large_set_functions` (`--test query_perf`), at 3,000 and
   30,000 outer tuples, to show the growth.

2. **`PrevMember`, `NextMember`, `Lag`, `Lead`, a range and `LastPeriods` walk the whole
   hierarchy every time.**
   *Where:* `eval.rs`, `level_members` (1440 to 1446), called from `method` (1700 to 1702),
   `Expr::Range` in `eval` (1241 to 1243), `"lastperiods"` (2849 to 2850) and `parallel_period`
   (1539 to 1540).
   *Today:* each call filters every member of the hierarchy by depth into a new vector and then
   searches that vector for the member. A calculated member on the previous member does this at
   every cell, a `Filter` at every tuple.
   *Shape:* `WITH MEMBER [Figure].[Figure].[Change] AS [Figure].[Figure].[Amount] - ([Figure].[Figure].[Amount], [Week].[Week].CurrentMember.PrevMember)`
   with weeks, or any long level, on an axis; `Filter(s, ([Week].[Week].CurrentMember.Lag(4), ...) > 0)`.
   *Change:* per hierarchy and depth, the level's members in order and each element's place in
   it, made the first time a query asks (or kept with the hierarchy, as its depth table is).
   The neighbour is then one lookup.
   *Not valid when:* never within a query (the hierarchy cannot change under it). The table
   must be by element, since members are matched with `same_element` (the parent a member was
   reached through does not count), and must keep the order `members()` gives.
   *Estimate:* the 2,000 rows of `calculated_members_grid` over a level of 2,000 take 4 million
   steps, part of the 16 to 24 ms that column costs. The cost is rows times the level: 200,000
   rows over their own level would be 4 x 10^10 steps, minutes. With the table it is a lookup
   per cell. Sure of the shape; the share of the 16 to 24 ms is a guess.
   *Measure:* the "previous member" case of `calculated_members_grid` with 20,000 and 200,000
   rows, and a `Filter` with `Lag` in `large_set_functions`.

3. **For a user who is no administrator, visibility is asked by name per member and cell
   security by name per cell.**
   *Where:* `eval.rs`, `visible` and `secure` (586 to 603); `security.rs`, `element_level`
   (350 to 378) and `cell_level` (255 to 285); `saltydb-server/src/mdx.rs`,
   `apply_cell_security` (339 to 372); `database.rs`, `cell_locked` (4155).
   *Today:* every set function passes its result through `secure`, which asks the filter for
   every member of every tuple. `element_level` remembers the last dimension asked about only:
   a tuple of two dimensions alternates, so every member formats the security cube's name,
   looks the cube up and copies the dimension's name. Where the dimension has element security,
   every member also lower-cases the dimension's name into a new string for the key of the
   cache. After the query, `apply_cell_security` calls `cell_level` for every cell: the name of
   the cell security cube is formatted and looked up per cell, also when there is none; when
   there is one, its dimensions are matched to the cube's by name, the groups' elements are
   looked up by name, and one cell is read per group, all per cell. With any lock in the model
   `cell_locked` copies the coordinates and checks a list of one write per cell.
   The perf tests run with `AllowAll` or as an administrator, so none of this shows in them.
   *Shape:* every query of an ordinary user; worst for crossjoins and large grids.
   *Change:* per query and hierarchy, decide once whether the dimension has element security
   (if not, `secure` has nothing to do for it; if the filter restricts nothing at all, `secure`
   only truncates), and keep levels by element id. Per cellset, resolve the cell security cube,
   the positions of its dimensions and the user's group elements once; when there is no such
   cube, skip the pass; when there is, read the security cells in blocks (`read_many`). Resolve
   what is locked once per cellset.
   *Not valid when:* the answers must stay those of the executing user and of the model the
   query runs on (both are fixed for a query; a query in another database uses that database's
   identity, `ForeignFilter` and the `readable` closure included). The limit must still count
   members after filtering. A private subset is the user's own and is not part of this.
   *Estimate:* without any security cube, about 0.1 to 0.2 µs per member per set function for
   tuples of two dimensions, and about 0.1 µs per cell: a grid of a million cells, some 0.1 s
   on top of the 55 ms the engine takes, and a crossjoin of a million tuples 0.2 to 0.4 s per
   function it passes through. With cell security more, a cell read per group and cell.
   Fairly sure of the mechanism; the figures are guesses.
   *Measure:* `rest_cellset_times` (`--test streaming`) and `mdx_engine` run again as a user
   in one group, with no security cubes, with element security on one dimension, and with a
   cell security cube.
   *Measured* (`secured_queries`): the member part did not hold. A 1,000 x 1,000 grid and a
   crossjoin of a million tuples take the same time for a user as for an administrator
   (48 against 50 ms, 263 against 261 ms), with element security on one dimension too. The
   cell part did: 90 ms per million cells with no cell security cube, 506 ms with one. Cell
   security is now resolved once per cellset (`Principal::cell_security`), and each
   combination of the security cube's elements is asked once: nothing without a cube, 19 ms
   with one. Writes check cells the same way. What is locked is still asked per cell.

4. **Calculated cells the block path does not take read the cells of their formulas one at a
   time.**
   *Where:* `eval.rs`, `execute` (3336 to 3342 and 3396 to 3400), `element_part` (3904 to
   3933), `prefetch` (3937 to 3987), `cell` (1021 to 1041).
   *Today:* the general path reads ahead only the grid's own tuples of elements. What a formula
   reads outside the grid (a measure that is not on the axis, the previous member's cell, the
   members an aggregate runs over) is read by `cell` one cell at a time. When the axis has
   calculated members only, `element_part` gives nothing and nothing is read ahead. `Filter`,
   `Order` and `TopCount` already have the remedy (`prefetch_for`: one pass that notes the
   cells wanted, a block read, then the real pass).
   *Shape:* `WITH MEMBER [Figure].[Figure].[Share] AS IIF(IsLeaf([Shop].[Shop].CurrentMember), [Figure].[Figure].[Amount], Sum([Shop].[Shop].CurrentMember.Children, [Figure].[Figure].[Amount])) SELECT {[Figure].[Figure].[Share]} ON 0, {[Shop].[Shop].Members} ON 1 FROM [Orders]`:
   any formula with a function in it, over consolidated cells that are not on the grid.
   *Change:* before the cells of the general path are made, run the noting pass over the
   calculated cells of the grid and read what they want in blocks, as `prefetch_for` does.
   *Not valid when:* the noting pass reads every cell as empty, so a formula that chooses what
   to read by a value (`IIF`, `CASE`, a `Filter` inside) notes the cells of one branch only; the
   rest is read singly as now, which is slower but right. Errors in the noting pass must be
   ignored, as they are there. Nothing may be cached during it (`collecting` already sees to
   that). A grid above `PREFETCH_MAX` cells needs the pass in parts.
   *Estimate:* where the cells read are leaves or totals already kept, a single read is about
   a microsecond and little is gained. Where they are consolidations not yet computed, each
   single read computes its own: the entry above on one calculated member (3.9 s cell by cell
   against 32 ms in blocks, 6,000 cells) is the size of gain to expect. Unsure how often the
   cold case arises in a cube without rules, where totals are kept up to date.
   *Measure:* the cases of `calculated_members_grid` with only the calculated column on the
   axis, first read and second.
   *Done:* the noting pass runs over the grid's calculated cells (also when the calculated
   member is in the slicer) and reads what they want in blocks. A share of the sum over 20
   customer groups: 21.8 s to 0.47 s the first time; with 12, 0.10 s. The pass costs a second
   evaluation of each formula, which 8 and 12 bring down for their shapes. Formulas that
   compute over leaf cells only pay for it without gaining (a median over a set at 100 cells
   went from 0.32 to 0.57 s, a rank by place from 7 to 56 ms with a check made per cell):
   eight of the calculated cells are noted first, and the whole grid only when what they
   read includes totals or other cubes' cells. The rank's check is made once per set.

5. **`NonEmpty` and `NonEmptyCrossJoin` read every tuple's cell one at a time.**
   *Where:* `eval.rs`, `"nonempty"` (2619 to 2651) and `"crossjoin" | "nonemptycrossjoin"`
   (2600 to 2618).
   *Today:* `NonEmptyCrossJoin` multiplies its sets out in full (a vector per tuple) and reads
   one cell per tuple. `NonEmpty` reads one cell per tuple, or one per tuple and tuple of its
   second set. Neither reads ahead, and neither uses what `NON EMPTY` on an axis uses for a
   crossjoin (`sparse_non_empty`: the candidates from the cells that can be non-zero).
   *Shape:* `NonEmptyCrossJoin({[Shop].[Shop].Members}, {[Article].[Article].Members})`, or
   `NonEmpty(CrossJoin(a, b), {[Figure].[Figure].[Amount]})`, on an axis or in a query's set.
   *Change:* in two steps. First, read the cells ahead with `prefetch_for`. Second, when the
   argument is a crossjoin far larger than the cube's cells, take its factors as `eval_axes`
   does and find the candidates as `sparse_non_empty` does, then test only those.
   *Not valid when:* the same conditions `sparse_non_empty` has (elements only, each position
   set once, candidates listable under the cube's rules). The candidates are a superset, so
   the exact test must follow, and it is not the axis's test: `NonEmpty` counts a string a
   rule calculates, `NON EMPTY` does not, so strings a rule gives cannot come from the
   candidates and such a cube must fall back. The limit of an outer `Head` stops `NonEmpty`
   early today; reading ahead must respect it (see 13).
   *Estimate:* the measured pair for the axis is 46 s against 0.15 s for 4 million tuples; the
   set functions today are on the slow side of it. The first step alone should be several
   times faster on consolidated cells. Fairly sure; depends on how often these functions are
   used instead of `NON EMPTY`.
   *Measure:* `mdx_engine`'s "NON EMPTY customers x products" cases written with
   `NonEmptyCrossJoin` and with `NonEmpty(CrossJoin(...))`.
   *Done* (`nonempty_functions`): both steps, with the second set of `NonEmpty` as one more
   factor that narrows and is not kept. 3.9 to 4.0 s became 1.2 s; the axis takes 0.41 s.
   What is left is the exact test over the 884,000 candidates (a context and a lookup in the
   map of cells read ahead per tuple: finding 14). With a limit nothing is read ahead.

6. **Functions that only read a shared set still copy it.**
   *Where:* `eval.rs`: `"rank"` (3097), the median and deviation family (3040), covariance and
   correlation (2301), `"distinctcount"` (2290), `"settostr"` (3127), `"topsum"` (2087), the
   second sets of `"except"`, `"intersect"`, `"exists"`, `"drilldownmember"`,
   `"toggledrillstate"`, `"drillupmember"` and `"nonempty"`; and `"filter"`, `"order"`,
   `"topcount"`, `"generate"` (2368, 2459, 2496, 2654), which take the set by value.
   *Today:* all of these call `eval_set`, which for a set of the query or a kept inline set
   returns `set.to_vec()`: a vector per tuple. The aggregates, `Count`, `Item`, `Tail` and
   `Subset` already read the set where it is (`shared_set`).
   *Shape:* a calculated member that ranks in, takes the median of, or filters a set of the
   query: `WITH SET [Open] AS {...20,000 tuples...} MEMBER [Figure].[Figure].[Place] AS Rank([Shop].[Shop].CurrentMember, [Open])`.
   *Change:* the read-only ones take `shared_set` first, as the aggregates do. `Filter`,
   `Order` and `TopCount` walk the shared set by reference and copy only the tuples they keep
   (`Filter`) or copy once into the keyed vector (`Order`).
   *Not valid when:* the two traps of the first change apply again: only what is written as a
   set may be taken as one (a tuple is not a set of one), and a name that is read as an
   attribute or a member first is not the query's set. A limit must still stop where it does.
   *Estimate:* the comment on `shared_set` gives 0.3 ms per evaluation for a set of 20,000
   tuples; that is what each of these pays per cell or per tuple today. For `Rank` it is the
   smaller part (see 8). Sure.
   *Measure:* `query_sets_referred_to_many_times` with `Rank`, `Median` and
   `Count(Filter([Some], ...))` in the calculated member.
   *Done* for `Order` and `TopCount`: their results over such a set are kept as the aggregates
   are (finding 12; 30 s to 0.31 s for 1,000 cells ordering 20,000). `Except` and `Intersect`
   read their first set in place and compare a second set of up to eight tuples directly
   (1.9 s to 0.87 s; the copy of the result is what is left). `Generate` and the drill
   functions still copy.

7. **A kept set is found by hashing and comparing its whole expression at every evaluation,
   and a calculated member's expression is copied for every cell.**
   *Where:* `eval.rs`, `inline_set` (1075 to 1112) and `hash_expr` (235 to 276); `cell` (1012:
   `self.calcs[c].expr.clone()`); also the copies in `"filter"`, `"order"`, `"topcount"`
   (2369, 2471, 2498), once per call.
   *Today:* `inline_set` walks the expression to hash it (every name of every member written
   in it) and then compares it part by part with the one kept. `cell` copies the calculated
   member's whole expression tree, a string per name, before evaluating it. Both are in
   proportion to the text of the expression, per cell.
   *Shape:* a formula with a set written out member by member, as client tools generate them:
   `WITH MEMBER [Figure].[Figure].[Mine] AS Sum({[Article].[Article].[a1], ... 300 members ...}, [Figure].[Figure].[Amount])`
   over a large grid.
   *Change:* hold a calculated member's expression behind a shared pointer (no copy). Give
   the sets written in the query an identity once (a number per node from the parser, or the
   hash worked out once per node in a pass before evaluation) and keep sets by it.
   *Not valid when:* an identity by address is only safe for the query's own tree, which lives
   as long as the query. Expressions parsed while it runs (`StrToSet`, a dynamic subset,
   `LookupCube`) and the copies `"filter"` makes are freed, and their addresses used again:
   those must keep the present way or be left out. The same set written twice is kept once
   today; by node it would be kept twice, which costs memory, not correctness.
   *Estimate:* for 300 members written out, some 900 strings hashed and compared (tens of
   microseconds) and as many allocated and freed by the copy (tens more) per cell: seconds
   per 100,000 cells. The shared pointer alone is the surer half and has no trap.
   *Measure:* the "Fifty" case of `query_sets_referred_to_many_times` with the 50 members
   written out by name instead of picked by pattern, and with 500.
   *Measured:* 300 members written out, 1,000 cells: 20 ms. Not worth the change.

8. **`Rank` with a value evaluates the value for every tuple of the set, at every cell.**
   *Where:* `eval.rs`, `"rank"` (3093 to 3117).
   *Today:* each evaluation copies the set (see 6), searches it for the tuple (`contains`,
   `position`: every tuple compared), and with a third argument evaluates it for every tuple
   and counts those above. On an axis of the same set that is the square of the set.
   *Shape:* `WITH MEMBER [Figure].[Figure].[Place] AS Rank([Shop].[Shop].CurrentMember, [Shop].[Shop].[All].Children, [Figure].[Figure].[Amount])`
   with the shops on rows.
   *Change:* per set, value expression and context outside the set's hierarchies: the values
   sorted once, and a map from tuple to place. A cell then looks its tuple up and searches the
   sorted values.
   *Not valid when:* the set must be the same at every cell (a query's set or a kept inline
   set; not `CurrentMember.Siblings`), and the key must hold every member of the context that
   the set's tuples do not replace, the calculated member being evaluated included. Ties share
   a rank, and a tuple not in the set ranks 0: both must stay. The values read must be those
   of the query's snapshot (they are). With the set's hierarchy on no axis every cell has its
   own context and nothing is saved.
   *Estimate:* 5,000 rows: 25 million evaluations of the value today (seconds), 5,000 after.
   Sure of the count; unsure how common the shape is.
   *Measure:* a `Rank` column in `calculated_members_grid` at 2,000 rows, and at 20,000.
   *Done:* 2,000 rows, 0.95 s to 17 ms; ranks by place are kept the same way. Keys hold the
   set (so that its address is not used again) and the expression's address (calculated
   members' expressions are shared for the query).

9. **Finding the cubes a query reads prints the whole query and searches the text once per
   cube of the model.**
   *Where:* `mdx/mod.rs`, `read_set` (79 to 105), called by `execute_in` for every query.
   *Today:* the parsed query is formatted with `{:?}` and lower-cased, and for every cube of
   the model its name is formatted and searched for in that text.
   *Shape:* a query with a long list of members written out, in a model with many cubes.
   *Change:* walk the tree once: the cubes named in `[cube].(...)`, and the text of string
   literals (a `LookupCube` names its cube in one) searched as now. Names inside identifiers
   need no search.
   *Not valid when:* the present search also finds a cube named anywhere in a string, which a
   `LookupCube` or `StrToMember` built at run time relies on; the strings must still be
   searched. (Neither way sees a cube named only inside a dynamic subset's expression. Not
   looked into further.)
   *Estimate:* a set of 20,000 members written out prints to several MB; formatting and
   lower-casing it, tens of milliseconds per query; each cube then searches it, perhaps a
   millisecond per cube. Unsure of both figures. Nothing for short queries.
   *Measure:* a new ignored test in `query_perf.rs`: one small grid, the row set written out
   as 20,000 names, in a model of 10 and of 1,000 cubes.

10. **Some set functions still compare every tuple with every tuple.**
    *Where:* `eval.rs`: the `-` operator on sets in `binary` (1311, `b.contains` per tuple of
    `a`; the `Except` function was fixed, the operator was not); `"distinctcount"` (2286 to
    2298); `"extract"` (2197 to 2216); `"drillupmember"` (2821 to 2829); `"rank"` without a
    value (3099).
    *Shape:* `{[Article].[Article].Members} - {[Article].[Article].[Old].Children}`;
    `DistinctCount` of a long set.
    *Change:* a hash set of the second operand, or of what was seen, as `Except` has.
    *Not valid when:* `DistinctCount` and `Extract` match by element (`same_element`), not by
    the whole member: the key must leave out the parent a member was reached through.
    *Estimate:* as `Except` was: 30,000 by 15,000 took 412 ms and takes 26. Sure.
    *Measure:* cases beside `EXCEPT` in `large_set_functions`.

11. **Hierarchies and levels are resolved by name at every evaluation, and functions are found
    by lower-casing their names.**
    *Where:* `eval.rs`, `eval` for `Expr::Id` (1187 to 1208), `attribute_shorthand` (1910 to
    1943), `resolve_hierarchy` (733 to 758), `hier_index` (533 to 552); `method` (1616),
    `call_more` (2072) and `call` (2356); `property` (1817).
    *Today:* only members are remembered (`members_by_id`). `[Week].[Week]` in
    `[Week].[Week].CurrentMember` goes, per tuple, through the attribute check, the dimension
    and hierarchy lookups and `hier_index`, which folds two names per hierarchy of the query
    into new strings to compare them. Every method and function call lower-cases its name into
    a new string, a function not in `call_more` twice, and is then found by comparing strings.
    `Properties('Region')` upper-cases the name and finds the attribute by name per tuple.
    *Shape:* any condition or key on the current member:
    `Filter({[Shop].[Shop].Members}, [Shop].[Shop].CurrentMember.Properties('Region') = 'North')`.
    *Change:* remember what an identifier stood for when it was a hierarchy or a level, as for
    members. Further: one pass over the query before evaluation that replaces function names
    by an enumeration and constant property names by the attribute.
    *Not valid when:* the attribute shorthand is the trap again. `[Dim].[Name]` is the
    attribute's value at the current member in a value context even where a hierarchy has that
    name, so the lookup must stay behind `attribute_shorthand` in `eval_scalar`, and only
    results of `resolve_id` may be remembered. A subset by name is not a hierarchy and
    is not covered (see 15).
    *Estimate:* by the entry above for members (30,000 tuples: 109 to 66 ms for `Order`), some
    tenths of a microsecond per reference and tuple. Small per query, wide in reach. Unsure of
    the size.
    *Measure:* an `Order` and a `Filter` by `CurrentMember.Properties(...)` in
    `large_set_functions`.

12. **The same aggregate over the same set is worked out at every cell, also where it depends
    on one axis only.**
    *Where:* `eval.rs`, `"sum" | "aggregate" | "avg" | "min" | "max" | "count"` (2998 to
    3037), reached from `cell` for a calculated member.
    *Today:* the cell cache is by the cell's full coordinates. A share of a total written with
    an aggregate, `[Amount] / Sum({[Shop].[Shop].[All].Children}, [Amount])`, runs the sum
    over all shops at every row, although the sum does not depend on the row's shop: the
    set's tuples replace it. Each step of the loop copies the context, evaluates the value and
    looks a cell up in the cache.
    *Shape:* `WITH MEMBER [Figure].[Figure].[Share] AS [Figure].[Figure].[Amount] / Sum({[Shop].[Shop].[All].Children}, [Figure].[Figure].[Amount]) SELECT {[Week].[Week].Members} ON 0, {[Shop].[Shop].[All].Children} ON 1`.
    *Change:* for an aggregate over a set that is the same everywhere, remember the result by
    the expression and the context with the positions the set's tuples replace left out. Only
    where those positions are on an axis: otherwise every cell has its own key and the map is
    pure cost.
    *Not valid when:* the set varies (`CurrentMember.Children`); the set's tuples are not all
    of the same hierarchies; the value expression reaches the replaced hierarchy some other way
    than through the context (it cannot: the context is all it has, but hierarchies outside
    the cube have slots of their own, which the key must hold). The calculated member being
    evaluated is part of the key. `Count` without `EXCLUDEEMPTY` needs none of it.
    *Estimate:* rows times columns times the set today, columns times the set after: 1,000
    shops by 50 weeks, 50 million steps of perhaps 0.3 µs against 50,000. Large for the shape;
    the dependence analysis is new and is where the risk lies.
    *Measure:* a share-of-total column in `calculated_members_grid`.
   *Done* for sets that are the same everywhere (a query's set or a kept one): 40,000 cells,
   0.28 s to 0.08 s. A set written per cell (`CurrentMember.Children`) is not kept.

13. **`Head` of a `Filter` evaluates the condition for the whole set once before it stops, and
    a condition that reads no cells is evaluated twice.**
    *Where:* `eval.rs`, `"filter"` (2366 to 2382), `prefetch_for` (3839 to 3897).
    *Today:* the read-ahead pass runs the condition over every tuple of the set before the
    loop that honours the limit. The limit therefore saves at most the second pass. For a
    condition on names or attributes the first pass notes nothing and is thrown away.
    The same holds for `Order` and `TopCount` keys that read no cells.
    *Shape:* `Head(Filter({[Article].[Article].Members}, [Figure].[Figure].[Amount] > 0), 10)`;
    `Filter({[Article].[Article].Members}, [Article].[Article].CurrentMember.Properties('Colour') = 'Red')`.
    *Change:* with a limit, read ahead in stretches (a multiple of the limit, growing) and
    stop when the limit is met. Skip the pass when the expression cannot read a cell.
    *Not valid when:* whether an expression can read a cell must be decided on the safe side:
    a member or tuple in a value context, `.Value`, an aggregate, a cube reference, a
    calculated member, text parsed at run time all can. Deciding wrongly costs speed only
    (cells are then read singly), not results.
    *Estimate:* up to half of an attribute filter (200,000 members: perhaps 50 to 100 ms);
    for `Head(Filter(...), n)` with early matches, nearly all of it.
    *Measure:* both shapes in `large_set_functions`.
    *Done* for the second half: a condition or key that reads no cell (decided on the safe
    side, by shape: see `member_condition`) is not run to note cells (an attribute filter of
    30,000: 44 to 30 ms; an order: 55 to 35 ms). `Head(Filter(...), 10)` takes 10 ms against
    33 for the whole filter: reading ahead in stretches is not taken up.

14. **Cells read ahead are kept in hash maps keyed by a vector per cell.**
    *Where:* `eval.rs`, `element_part` (3927 to 3931), `prefetch` (3942 to 3984), the
    `prefetched` and `cache` maps (453, 464) and `cell` (995, 1044).
    *Today:* a grid with one calculated member the block path does not take reads its element
    cells as a block and then copies every one of them into `prefetched`: a vector of
    coordinates and a value per cell, hashed with the standard hasher, though the formulas
    read few of them. `prefetch` makes two more vectors per cell for the set that removes
    duplicates. `cell` hashes the full coordinates (a dozen bytes per dimension) per lookup
    and copies them per insert.
    *Shape:* a large grid of elements with one column such as the previous member's value.
    *Change:* answer reads that fall inside the block from the block (each axis's place by
    element, then the index), and use the faster hasher already used elsewhere in this file.
    *Not valid when:* a cell is in the block only if every position off the axes equals the
    context's; a cell hidden by security must stay out, as now.
    *Estimate:* 0.15 to 0.3 µs and about 100 bytes per element cell of such a grid: a million
    cells, 0.2 s and 100 MB while the query runs. Part of the 16 to 24 ms a previous-member
    column costs on 40,000 cells. Fairly sure of the mechanism.
    *Measure:* the "previous member" and "sum of three" cases of `calculated_members_grid` at
    a million cells, with the memory held.
    *Done* in part: both maps use the faster hasher (`NonEmpty` over 4M tuples 1.2 to 0.97 s).
    Answering from the block, and a vector per cell, are not taken up.

15. **A subset named in an expression is fetched, and a dynamic one parsed and evaluated, at
    every evaluation; text parsed at run time is parsed every time.**
    *Where:* `eval.rs`, `resolve_id` (829 to 833), `find_subset` (667 to 670, a copy of the
    subset with its list of elements), `subset_set` (673 to 692, `parse_expression` at 681),
    `"strtoset" | "strtomember" | "strtotuple"` (2965 to 2973), `"lookupcube"` (2955 to
    2964), `"nametoset"` (2269 to 2278).
    *Today:* `[Shop].[Shop].[Flagship]` naming a subset is not a member, so it is never
    remembered and `same_everywhere` does not take it for the same everywhere; inside a
    condition it is looked up, copied and (dynamic) parsed and evaluated per tuple.
    `TM1SubsetToSet` is kept from its second evaluation, the name alone is not. The string
    functions parse their text on every call, also when it is the same text.
    *Shape:* `Filter(s, Count(Intersect({[Shop].[Shop].CurrentMember}, [Shop].[Shop].[Flagship])) > 0)`;
    `StrToMember('[Week].[Week].[' + [Shop].[Shop].CurrentMember.Properties('Opened') + ']')`.
    *Change:* keep a subset's members per query by hierarchy and name; keep parsed text by
    its string.
    *Not valid when:* a subset is evaluated at the default members, not in the caller's
    context, so it is the same everywhere within a query; it is the user's (a private subset
    wins) and filtered for the user, which a map per query respects. A limit must cut the
    kept set, not the evaluation. Parsed text may be kept, its value not: it is evaluated in
    the caller's context.
    *Estimate:* for a dynamic subset, the whole subset's evaluation per tuple: large for
    that shape. For parsed text perhaps a microsecond per call. Unsure how common either is.
    *Measure:* a case in `query_sets_referred_to_many_times` with a static and a dynamic
    subset in the model.
    *Did not hold:* a filter of 1,000 tuples by membership in a dynamic subset of 50 takes
    83 ms, nearly all of it the subset's one evaluation (a pattern over 200,000 members);
    keeping it per query by name made it 79 ms, and was taken out.

16. **A condition on one hierarchy is evaluated for every tuple of a crossjoin.**
    *Where:* `eval.rs`, `"filter"` (2366 to 2382).
    *Shape:* `Filter(CrossJoin({[Shop].[Shop].Members}, {[Article].[Article].Members}), [Shop].[Shop].CurrentMember.Properties('Region') = 'North')`.
    *Change:* when the condition reads no cell and the current member of one hierarchy only,
    evaluate it once per member of that hierarchy (or filter that factor before multiplying).
    *Not valid when:* the condition reads a cell (every position counts then), reads another
    hierarchy's current member, or the crossjoin's order would change (filtering a factor
    first keeps it). A limit must still count whole tuples.
    *Estimate:* a factor of the other set's size, for this shape only. Unsure it is common.
    *Measure:* the shape in `large_set_functions`.
    *Done:* a condition that reads no cell and one hierarchy's current member is asked once
    per member of it (100 sides by 3,000 items: 406 to 45 ms).

17. **Tables the size of a dimension are made per query or per call.**
    *Where:* `eval.rs`, `kinds` in `element_grid` (4033) and `calc_grid` (4585): the type of
    every element of every dimension of the cube, per query of 16 cells or more;
    `hier_order` (1464 to 1479) for every `Hierarchize` (2532): a hash map of the whole
    hierarchy; `dfs_members` and `level_members` likewise (see 2).
    *Shape:* a small grid in a cube with a dimension of a million elements; `Hierarchize`
    inside `Generate`.
    *Change:* read the type per axis member, not per element of the dimension; keep the
    depth-first order with the hierarchy, as the depth table is.
    *Not valid when:* never within a query.
    *Estimate:* a millisecond or two per query per million elements, where
    `small_query_over_a_large_dimension` shows 0.06 ms for a query below the 16 cells.
    *Measure:* that test with a grid of 20 cells.
    *Done* for the grids: an element's type is a lookup in the dimension already, so no table
    is made (20 cells over a million elements: 2.26 ms to 28 µs). `hier_order` per
    `Hierarchize` is left.

18. **`DIMENSION PROPERTIES` and attributes are worked out per occurrence of a member.**
    *Where:* `eval.rs`, `restrict_attributes` (3459 to 3472); `rest/render.rs`, `member_attributes`
    (1842 to 1857), called from `tuple_members` and `write_tuple_members`.
    *Today:* `restrict_attributes` folds names and makes a list and a shared pointer for
    every member of every tuple, though the list depends on the tuple's column alone. The
    response builds all of an element's attributes as JSON for every occurrence, and with a
    list builds all and then picks.
    *Shape:* a long axis of a crossjoin with `DIMENSION PROPERTIES`, or with nothing selected.
    *Change:* one list per column of the axis; an element's attributes rendered once per
    axis and reused for its repeats; with a list, only the listed ones read.
    *Not valid when:* nothing changes in the result.
    *Estimate:* tenths of a microsecond per member in the engine; in the response part of
    the difference already measured between names only and all properties (0.24 s against
    0.52 s for 200,000 rows of two members).
    *Measure:* `rest_cellset_times` with `DIMENSION PROPERTIES` and with `Attributes`
    selected, on rows that repeat their outer member.

19. **Smaller work per tuple or per cell that depends on the call or the query only.**
    *Where and what:* `eval.rs`: `"tm1sort"` (2943) sorts with `sort_by_key`, which makes the
    lower-cased name anew for every comparison (a cached key makes it once per tuple);
    `"tm1filterbypattern"` (2929) lower-cases the pattern per tuple and `wildcard` (5082)
    copies pattern and text into vectors of characters per call; `"hierarchize"` with `POST`
    copies both keys per comparison (2544 to 2548); `"topcount"` sorts all tuples where the
    first `n` are wanted (2512 to 2517; ties must keep the set's order); `cell_result` (4664
    to 4727) makes the format string, and asks for the cube's rules and picklist sources, per
    cell of the general path; `NON EMPTY` on the general path (3345 to 3371) multiplies the
    other axes out as vectors of tuples and copies the context twice per cell; `apply_tuple`
    (877) allocates a context per tuple everywhere. `rest/cells.rs`, `write_cells_picked` (3394 to
    3522): the format is parsed per cell (`plain_decimals`), `Updateable` goes through a
    string per cell, the cell's id is formatted per cell when `Ordinal` is not selected.
    *Measured:* `TM1Sort` of 30,000 members 20 ms, `TM1FilterByPattern` 9 ms: left.
    *Estimate:* each tens of nanoseconds to a microsecond per tuple or cell; `TM1Sort` of
    200,000 members perhaps some tenths of a second. Not worth a change each by itself
    without a measurement that shows it.
    *Measure:* `large_set_functions` for the set functions, `rest_cellset_times` for the cells.

20. **A tuple is a vector of its own.**
    *Where:* `eval.rs`, `type Tuple = Vec<Mem>` (180), and every set function.
    *Today:* every tuple of every intermediate set is a heap allocation: a crossjoin of 4
    million tuples allocates 4 million vectors, and every function that passes them on moves
    or copies them. Several findings above (6, 14, 19) are this cost in one place.
    *Change:* a set as one buffer of members with a width. A change to every set function.
    *Not valid when:* sets whose tuples differ in width exist today in passing (`Generate`,
    braces around mixed items) and would have to be refused or handled.
    *Estimate:* unknown; allocation is a visible part of the 0.7 µs per member of a long axis
    recorded above, but how much of a query's time it is has not been measured. The largest
    change here and the least certain: listed so that it is not found again, not proposed.
    *Measure:* `long_axis` and the crossjoin cases of `mdx_engine`, with an allocation count.

Not determined by reading: how much a single cell read costs against a block read for totals
not yet computed (it decides 4 and 5); what the name lookups of 3 and 11 cost in nanoseconds;
whether the text search of 9 is noticeable at real model sizes; and how often the shapes of
8, 12, 15 and 16 occur in real queries.
