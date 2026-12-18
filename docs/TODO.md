# Performance Optimization TODO

Actionable performance optimization backlog identified during the codebase performance review (excluding items already tested and rejected in [performance-audit.md](design/performance-audit.md)).

Each resolved item records its **before** and **after** benchmark metrics (`--release` profile) and commit reference.

---

## Tier 1: High-Impact Algorithmic & Quadratic Hotspots

- [x] **1. Eliminate quadratic `O(updates * page_size)` grid reconstruction in multi-cell `Cellsets` updates**
  - **Files:** `crates/saltydb-server/src/mdx.rs`, `crates/saltydb-core/src/spread.rs`
  - **Problem:** `update_cellset_as` calls `grid_page(cs, &cells, ordinal)` per updated cell inside the batch loop, materializing `cells.get(i)` across the entire 2D page (`cols * rows`) for every cell in `PATCH Cellsets('id')/Cells` or `Update`, even for plain numeric/string writes that do not perform directional spreading.
  - **Fix:** Fast-path non-directional writes directly via `cells.view(ordinal)` + `cells.coords(ordinal)` without constructing a `Grid`, hoist `SpreadSource` and `ElementFilter` construction outside the batch loop, and lazily build/cache `build_grid_page` per 2D page index using deduplicated `Tuples::members()` when a directional spread command is actually encountered.
  - **Metrics:**
    - `PATCH Cellsets('id')/Cells` (1,000 numeric updates on 50,000-cell grid): **1,957.18 ms → 1.10 ms** (**1,779× faster**)
    - `PATCH Cellsets('id')/Cells` (20 directional spreads `R>10` on 50,000-cell grid): **40.26 ms → 2.05 ms** (**19.6× faster**)

- [x] **2. Fast-path OData `$filter` and `$orderby` on `Node::Cell` without 14-property `serde_json::Map` materialization**
  - **Files:** `crates/saltydb-server/src/filter.rs`, `crates/saltydb-server/src/rest/graph.rs`, `crates/saltydb-server/src/rest/render.rs`
  - **Problem:** `FilterNode::property` lacks a `Node::Cell` fast path and falls back to `Node::props()` on every cell, locking `cs.cells.read()`, allocating a 14-entry `serde_json::Map<String, Value>`, and formatting `FormattedValue` strings just to evaluate `$filter` / `$orderby` on `Value`, `Ordinal`, `Status`, `RuleDerived`, etc.
  - **Fix:** Added `Target::property_val` returning `filter::Val` directly without intermediate `serde_json::Value`, implemented direct columnar `Node::Cell` property lookup (`cell_filter_val`), and hoisted `cs.cells.read()` outside the per-cell loop in `pick_items`.
  - **Metrics:**
    - `GET Cellsets('id')/Cells?$filter=Value gt 500&$top=100` (50,000 cells): **43.84 ms → 3.41 ms** (**12.9× faster**)
    - `GET Cellsets('id')/Cells?$filter=Value ne null&$orderby=Value desc&$top=50` (50,000 cells): **80.99 ms → 4.48 ms** (**18.1× faster**)

- [x] **3. Hoist Data Reservation resolution & precompute covered `ElementId` sets per bulk cell write**
  - **Files:** `crates/saltydb-server/src/rest/mod.rs`, `crates/saltydb-core/src/reservation.rs`
  - **Problem:** `check_ops` calls `model.reservation_conflict` per cell in `Op::WriteCells` / `Op::SandboxWrite`, repeating `}CubeProperties` lookups (`reservation_mode`), `cube_dimensions` `Vec<Arc<Dimension>>` allocations, `ElementId -> &str` slice allocations, and `&str -> ElementId` hash lookups + ancestor walks per cell.
  - **Fix:** Added `Model::reservation_checker` returning `Option<ReservationChecker>` once per write batch (returning `None` in `O(1)` when reservations are off or empty in `Allowed` mode) with pre-resolved `ElementId` exact/subtree matchers per dimension so per-cell validation is zero-allocation `ElementId` membership checking.
  - **Metrics:**
    - Bulk HTTP `PATCH` of 4,800 cells as non-admin user on cube with 25 active Data Reservations (including consolidated subtrees): **39.76 ms → 4.54 ms** (**8.8× faster**; and **917.95 ms → 4.54 ms**, **202× faster** combined with Finding #1)

- [x] **4. Eliminate per-cell `Model` cloning & cube-cache bypass in TI Process `CellGet*` / `CellPut*`**
  - **Files:** `crates/saltydb-ti/src/run/effects.rs`, `crates/saltydb-ti/src/run/mod.rs`, `crates/saltydb-ti/src/run/builtins.rs`, `crates/saltydb-core/src/sandbox.rs`, `crates/saltydb-core/src/database/transaction.rs`, `crates/saltydb-core/src/database/stage.rs`
  - **Problem:** In sandboxes (`self.working().is_some()`), `Run::cell` disables the `cell_cube` cache and `Run::read_value` calls `s.view(&model)` (cloning `Model` and applying overlays) on every cell read, while `CellPut*` holds an `Arc<Model>` across `Op::SandboxWrite` staging—forcing a full `Model` catalog clone, `Sandbox` clone, and 64-stripe overlay `Cube` rebuild per cell write. Even outside sandboxes, `CellPut*` re-allocates `model.cube_dims(&cube)` instead of reusing cached `dims`.
  - **Fix:** Enabled `cell_cube` caching (`cell_with_dims` returning cached `Rc<[Arc<Dimension>]>` and borrowing `Val::Str` arguments without cloning) for both normal and sandbox runs, added direct `Sandbox::read_cell` overlay reads without `Model` cloning for rule-free cubes, staged `Op::SandboxWrite` in place on `Transaction` with coalesced ops and `Arc::strong_count == 1` in-place overlay updates (`write_staged`), and dropped `model` before `write_cells`.
  - **Metrics:**
    - TI Process executing 20,000 `CellGetN` + 5,000 `CellPutN` in a sandbox: **3,670.20 ms → 107.31 ms** (**34.2× faster**)

---

## Tier 2: Hot-Loop Allocations & Redundant Work

- [x] **5. Avoid double evaluation under `NON EMPTY` and parallelize / columnar-build `calc_grid` in MDX**
  - **Files:** `crates/saltydb-core/src/mdx/eval/grid.rs`, `crates/saltydb-core/src/mdx/cells.rs`
  - **Problem:** Queries with calculated members use `calc_grid`, which duplicates underlying leaf reads shared across element/calculated tuples on the calculated axis, evaluates `make(&idx, &read)` twice for every kept calculated cell under `NON EMPTY`, and builds `Cells` single-threaded via `CellResult` pushes (`Coords` `Arc` clones + per-cell format interning).
  - **Fix:** Deduplicated underlying leaf rows across the calculated axis (`RowKey`), cached calculated cell results evaluated during the `NON EMPTY` sweep, replaced per-cell program/format `HashMap` lookups with dense array indexing, and parallelized output assembly into pre-allocated columnar `Cells::from_indexed` chunks across worker threads.
  - **Metrics:**
    - MDX `calc_grid` query (`NON EMPTY CROSSJOIN` with 2 calculated members, ~266k output cells): **60.21 ms → 38.71 ms** (**1.56× faster** sparse `NON EMPTY`; **34.17 ms**, **1.76× faster** dense `NON EMPTY`)

- [x] **6. Precompute format decimals, eliminate `Updateable` heap allocation, and walk columns directly in REST `Cells` streaming**
  - **Files:** `crates/saltydb-server/src/rest/cells.rs`, `crates/saltydb-core/src/mdx/cells.rs`
  - **Problem:** `write_cells_picked` re-parses `plain_decimals(c.format_string)` on every numeric cell, allocates `u.to_string()` on every `Pick::Updateable` cell, and constructs a 10-field `CellView` even when only `Ordinal, Value, FormattedValue` are selected.
  - **Fix:** Precomputed `plain_decimals` once per interned format entry in `Cells`, replaced `u.to_string()` on `Updateable` with zero-allocation static byte slices, precomputed property key prefixes, and added a direct columnar fast path for the default `Ordinal, Value, FormattedValue` selection.
  - **Metrics:**
    - `GET Cellsets('id')/Cells?$select=Ordinal,Value,FormattedValue,Updateable` over loopback HTTP (200,000 cells, ~12 MB streamed JSON): **26.33 ms → 22.65 ms** (**14.0% faster** end-to-end HTTP stream; default 3-property projection **21.15 ms**, 0 heap allocations per cell)

- [x] **7. Reduce per-row/per-column heap allocations in TI ASCII/CSV reader, `AsciiOutput`, and global variables**
  - **Files:** `crates/saltydb-ti/src/source.rs`, `crates/saltydb-ti/src/run/mod.rs`, `crates/saltydb-ti/src/run/effects.rs`, `crates/saltydb-ti/src/run/builtins.rs`, `crates/saltydb-ti/src/parse.rs`
  - **Problem:** `AsciiRecords` allocates a `String` for every column (even `Ignore` columns) and clones `decimal`/`thousand` `String`s on every row; `AsciiOutput` resolves and `canonicalize`s the output file path via `Env::resolve` on every row while allocating `Vec<String>` + `format!` + `join`; global variable reads/writes allocate `sym.name.to_lowercase()` on every access.
  - **Fix:** Stored unquoted delimited and fixed-width ASCII records as single-buffer `RecordData::Sliced` spans (reusing bound `Val::Str` buffers in place and skipping allocations for ignored columns) and borrowed separators across rows; cached resolved `PathBuf` writers per procedure (`file_paths` with 64 KB `BufWriter`) and streamed `AsciiOutput` fields directly into the writer buffer; pre-folded lowercase `Symbol::lower` keys at compile time.
  - **Metrics:**
    - TI Process reading 50,000-row × 16-column CSV (4 bound, 12 ignored), updating a global variable, and writing 10,000 `AsciiOutput` rows: **1,964.53 ms → 57.70 ms** (**34.0× faster**)

- [x] **8. Cache rendered member `Attributes` per unique `AxisMember` and avoid full-attribute map allocation under `DIMENSION PROPERTIES`**
  - **Files:** `crates/saltydb-server/src/rest/render.rs`, `crates/saltydb-server/src/rest/graph.rs`, `crates/saltydb-core/src/mdx/eval/result.rs`
  - **Problem:** `member_attributes` with `attributes_only: Some(only)` builds a `serde_json::Map` of *all* element attributes before copying `only` into a second map, and `write_tuple_members` re-builds and re-serializes `Attributes` for every tuple occurrence in a crossjoin rather than once per unique `AxisMember` (`t.members`).
  - **Fix:** Added `element_attribute_value` so `DIMENSION PROPERTIES` queries resolve only the requested attributes without building a full-attribute map, cached pre-rendered JSON member prefixes per unique `AxisMember` index across tuples on an axis (`write_tuple_members_cached`), and buffered streamed tuple writes into 16 KB chunks.
  - **Metrics:**
    - `GET Cellsets('id')/Axes(0)/Tuples?$expand=Members($select=Name,Attributes)` (50,000 crossjoined tuples with `DIMENSION PROPERTIES`): **81.32 ms → 8.07 ms** (**10.1× faster**)

- [x] **9. Eliminate double JWT HMAC-SHA256 verification and linear credential scan per HTTP request**
  - **Files:** `crates/saltydb-server/src/auth.rs`
  - **Problem:** `Sessions::current` decodes and verifies the JWT twice per cookie-authenticated request (`self.get(token)` + `self.decode(token)`), locks `self.open` up to three times, and linearly scans `open.by_credential.values()` to check if a session ID belongs to a credential login.
  - **Fix:** Decoded and HMAC-SHA256 verified the JWT once per request, combined lookup + idle touch + password fingerprint + membership stamp check into a single `self.open.lock()` critical section, and tracked `credential_sids: HashSet<u64>` on `Open` for `O(1)` credential-session lookup.
  - **Metrics:**
    - `Sessions::current` per-request cookie validation (500 active sessions): **5.028 µs → 2.312 µs** (**2.17× faster**, mutex acquisitions per request reduced **3 → 1**)

- [x] **10. Wrap remaining inline `Model` catalog collections in `Arc` CoW for `O(1)` untouched clones**
  - **Files:** `crates/saltydb-core/src/model.rs`, `crates/saltydb-core/src/database/stage.rs`, `crates/saltydb-core/src/database/recover.rs`, `crates/saltydb-core/src/database/transaction.rs`, `crates/saltydb-core/src/database/mod.rs`, `crates/saltydb-core/src/database/snapshots.rs`
  - **Problem:** `Model` holds `views`, `processes`, `chores`, `users`, `private_views`, `private_subsets`, `sandboxes`, `holds`, `locks`, and `reservations` inline rather than behind `Arc`, causing every dimension/subset/cube/model staging clone to deep-clone all untouched catalog maps.
  - **Fix:** Wrapped those 10 catalog collections in `Arc<...>` and guarded staging mutations with `Arc::make_mut` (plus non-empty/presence checks before retaining) so `Model::clone()` performs `O(1)` atomic reference-count increments for untouched catalog collections.
  - **Metrics:**
    - 200 catalog transactions (`CreateSubset` / `DeleteSubset`) on a database with 500 users, 500 sandboxes, 500 views, 500 processes, 500 private subsets, and 200 reservations: **76.21 ms → 3.18 ms** (**24.0× faster**)

---

## Tier 3: Architectural Engine Opportunities (Tracked from `performance-audit.md`)

- [x] **11. Region-level clear / streaming overlay batching for TI `ViewZeroOut`**
  - **Files:** `crates/saltydb-ti/src/run/effects.rs`, `crates/saltydb-ti/src/source.rs`, `crates/saltydb-core/src/database/transaction.rs`
  - **Problem:** `ViewZeroOut` collects and sorts all matching cells into `Found` and then materializes an individual `CellWrite` (~136–222 bytes/cell peak memory) for every non-zero cell in a single huge `Vec<CellWrite>`—even when clearing an unfiltered view over an entire rule-free cube, and even after `ViewCreate` in the same TI transaction blocked `plain_clears`.
  - **Fix:** Added an `Op::ClearCube` fast path when a native view covers the entire default hierarchy of a rule-free data cube (extending `Transaction::execute`'s `plain_clears` fast path to apply even after `Op::leaves_cells()` view/subset creation in the same transaction), and streamed partial/ruled native `ViewZeroOut` region scans in bounded 64K blocks directly into the transaction's compact packed overlay via `Transaction::write_one` without sorting or bulk `Vec<CellWrite>` materialization.
  - **Metrics:**
    - `ViewZeroOut` of 1,000,000 stored cells (`process_memory::memory_of_zero_out_and_rule_extract`): **1,102.29 ms → 1.96 ms** (**562× faster**), peak memory **130 MB (136 B/cell) → 0 MB (0 B/cell)** (partial 250k-cell subset `ViewZeroOut`: **208.10 ms** streaming in 64K blocks without bulk `Vec<CellWrite>`)

- [x] **12. Linear topological pass for period roll-forward rules**
  - **Files:** `crates/saltydb-core/src/rules/compile.rs`, `crates/saltydb-core/src/rules/consolidate.rs`, `crates/saltydb-core/src/rules/kernel.rs`, `crates/saltydb-core/src/rules/keyset.rs`, `crates/saltydb-core/src/rules/sparsity/mod.rs`, `crates/saltydb-core/src/rules/sparsity/kept.rs`, `crates/saltydb-core/src/rules/sparsity/support.rs`, `crates/saltydb-core/src/rules/sparsity/expand.rs`, `crates/saltydb-core/src/rules/sparsity/preds.rs`
  - **Problem:** Period roll-forward rules (`['Closing'] = ['Opening'] + ['Change']`, `['Opening'] = DB(..., prev(Period), 'Closing')`) unroll self-cube `DB` maps `MAP_DEPTH` times across distinct single-measure regions before recognizing the cycle, re-sort pre-ordered expanded/predicate key sets, skip base-period memoization in `Kernel::chain`, and split period series across threads and `KERNEL_BLOCK` boundaries when `Period` is not dimension 0 (forcing redundant `O(periods)` backward chain walks per thread/block).
  - **Fix:** Identified single-dimension stepped chains (`CStmt::chain_pos` / `Compiled::chain_pos`), recognized self-cube chained measure cycles in `IN_PROGRESS` on step 1 without redundant `MAP_DEPTH` unrolling, emitted pre-sorted flat `KeySet`s directly in `expand_inner` and `pred_keys_inner` without `O(N log N)` re-sorting, memoized base-period `chained` leaves reached via `depth > 0`, aligned `chain_pos == 0` blocks/chunks to series boundaries, and hash-partitioned `chain_pos > 0` series across threads in topological period order while sharing `run_chain` across blocks.
  - **Metrics:**
    - `roll_forward_consolidation` (`[Period, Acc, Bm]`, 1,000 periods × 2,000 accounts = 2M rule leaves): **400.67 ms → 97.41 ms** (**4.11× faster**; `nonzero_keys` **6.39M → 2.20M**, `ns_expand` **87.0 ms → 4.0 ms**, `ns_pred` **49.5 ms → 7.0 ms**; incremental after 1 write: **5.80 ms → 4.83 ms**)
    - Account-leading sparse roll-forward (`[Acc, Period, Bm]`, 2,000 accounts × 1,000 periods, 20% active): **7,422.16 ms → 183.84 ms** (**40.4× faster**)
    - `stock_carried_forward_through_a_total_of_another_cube` (`[Material, Plant, Month, StockM]`, opening of all 36 months cold): **2,112.96 ms → 354.25 ms** (**5.96× faster**)

- [x] **13. Value-carrying columnar scans in rule kernels**
  - **Files:** `crates/saltydb-core/src/rules/keyset.rs`, `crates/saltydb-core/src/rules/sparsity/stored.rs`, `crates/saltydb-core/src/rules/sparsity/expand.rs`, `crates/saltydb-core/src/rules/sparsity/support.rs`, `crates/saltydb-core/src/rules/compile.rs`, `crates/saltydb-core/src/rules/kernel.rs`, `crates/saltydb-core/src/rules/consolidate.rs`
  - **Problem:** Rule kernels collect non-zero candidate keys from `Support` scans (discarding the `f64` values already decoded by `scan_task` / `for_each_number_in`), re-sort 1-to-1 measure-substituted key sets, and then re-probe `StoreView::get_number_near` (~52 ns/lookup) via a pointer-keyed `FxHashMap<usize, ReadCursor>` per cell to read stored leaf values that the scan already visited.
  - **Fix:** Retained columnar `(keys, values)` arrays in `stored_keys_scan` and `open_keys`, carried aligned `Arc<[f64]>` payloads (`CarriedValues`) across 1-to-1 `Gen::Same` expansions (fast-pathing constant-position replacement for both flat and packed `KeySet`s without unpacking or re-sorting, and deduplicating repeated `Gen::Same` branches in `Support::Gen`), passed carried values directly into `Kernel::leaf_with_carried` at `depth == 0`, and replaced `RefCell<FxHashMap<usize, ReadCursor>>` with pre-indexed flat `Vec<ReadCursor>` slots (`CellRef::cursor` / `Compiled::cursor_slots`).
  - **Metrics:**
    - `planning_workloads` (960,922 stored `Units` cells across 2,000 products × 24 periods × 50 entities):
      - `W5b` attribute-scaled units (`['Units'] * ATTRN(...)`): **97.47 ms → 67.60 ms** (**1.44× faster**, 0 store re-probes/cell)
      - `W7a` data condition (`IF(['Units'] > 50, ['Units'], 0)`): **88.83 ms → 60.59 ms** (**1.47× faster**, 2 store re-probes/cell → 0)
      - `W2` FX through attribute rate lookup (`['Amount'] * DB('Rates', ...)`): **80.56 ms → 65.08 ms** (**1.24× faster**)
      - `W7b` attribute condition (`IF(ATTRS(...) @= 'A', ['Units'] * 2, ['Units'])`): **117.15 ms → 106.36 ms** (**1.10× faster**)
    - `large_rule_consolidation` / `rule_consolidation_by_arity` (`['Revenue'] = ['Units'] * ['Price']`, 1M cells):
      - 3D cold first read: **72.11 ms → 58.13 ms** (**1.24× faster**; `ns_expand` **25.91 ms → 4.18 ms**, **6.2× faster**)
      - Single-thread (`SALTYDB_ONE_THREAD=1`) 6D kernel + scan (998,047 leaves): **321.35 ms → 233.21 ms** (**1.38× faster**, kernel eval **292 ns/leaf → 198 ns/leaf**)
