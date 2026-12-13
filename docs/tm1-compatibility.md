# TM1 compatibility

SalTyDB's REST behavior is checked against a reference server through the fixed REST API: the
same requests, with the responses expected of them ([testing.md](testing.md); 196 of 196
runnable blackbox steps match). Every blackbox step the reference server can run produces the
same status, the same body (apart from entity-tag and timestamp values) and, for errors, the
same error code.

## Verified behaviors

**Payloads**
* Dimensions: `Name`, `UniqueName`, `AllLeavesHierarchyName`, `Attributes`.
* Hierarchies: `Name`, `UniqueName`, `Cardinality`, `Structure` (0 balanced / 2 unbalanced), `Visible`, `Attributes`.
* Elements: `Name`, `UniqueName`, `Type`, `Level`, `Index`, `Attributes`. Edges: `ParentName`, `ComponentName`, `Weight`.
* Cubes: `Name`, `Rules`, `DrillthroughRules`, `LastSchemaUpdate`, `LastDataUpdate`, `Attributes`.
* `Attributes` always starts with `Caption` (defaulting to the name). Element attributes then follow in definition
  order: numeric values only when non-zero, string values only when set, aliases always (defaulting to the name).
* `@odata.etag` on dimensions, hierarchies, elements and cubes (SalTyDB computes its own tag values).
* Relative `@odata.context` URLs (`../../$metadata#Dimensions('P')/Hierarchies('P')/Elements(Name)`), including the
  `$select` list, `$expand` notation (`Hierarchies(Name,Elements+(Name))`) and percent-encoded keys (`%7D` for `}`).

**Model behavior**
* Names are case- and space-insensitive. Cube, dimension and hierarchy names may not contain `\ / : * ? " < > | '`.
  Element names may.
* Element functions (rules and processes) take `Dim:Hierarchy` for an alternate hierarchy and `Hierarchy:Element`
  for its elements. `Dim:` (an empty hierarchy name, as an empty attribute makes it) names no dimension: the
  functions read `''` or 0. `:Element` is the default hierarchy's element (`DB`, `CellGetN`). What an element function is asked about a
  `Hierarchy:Element` (`ELCOMPN`, `ELCOMP`, `ELPAR`, `ELPARN`, `ELLEV`) is answered in that hierarchy.
* `TM1-Impersonate: <user>` with an administrator's or data administrator's credentials makes the request, and
  the session it opens, the user's; an unknown user is `400`, a caller who is neither, or a user who is an
  administrator (or a security administrator, for a data administrator) `403` (plain-text answers). The header is not read on requests that send only the session cookie.
* `CubeClearData` empties the cube: values stored beneath cells a rule calculates go too (a cell write to such a
  cell is refused, from a process and over REST alike).
* In a process, `ATTRS`/`ATTRN` of a dimension that does not exist abort the process (`ATTRS` reads `''` first); a
  missing attribute (`Attribute "x" not found`) or element is a minor error. The error log's last line at the
  `MinorErrorLogMax` limit carries no record and names line 1.
* Rules of an `}ElementAttributes_<dimension>` cube give attributes as in TM1 (`S:` statements, of numeric
  attributes too). An alias a rule gave is no name of its element once it gives another one or is taken out (TM1 kept
  such a name after its rule was gone), and `RuleDerived` is not set where `STET` gives the stored value or a
  statement for numbers names the attribute. In a cluster, an alias that a rule takes from cells kept on other nodes
  resolves only in requests that calculate rules (a query, a cell read), not where a path names an element.
* Attribute values are written as cells of the `}ElementAttributes_<dimension>` control cube. Element `PATCH` and
  inline attribute definitions are rejected.
* An alternate hierarchy creates the automatic `Leaves` hierarchy, which stays even after the alternates are deleted.
  A leaf stays in it with its cells when the last other hierarchy drops it; deleting it from `Leaves` deletes it
  everywhere. In a process, a change whose name is a leaf and something else here (`DimensionElementInsert` of another
  type) aborts the run at the end of the procedure, and a consolidation in `Leaves` at its statement.
* Adding a child under a numeric element converts it to a consolidation. An empty consolidation has level 1.
* String cells can be stored at consolidated coordinates. Numeric consolidated cells cannot be written (`148`).
* A string cell holds at most 65,535 bytes (UTF-8); a write with a longer string is refused as a whole.
* `tm1.Update` resolves every tuple in `Cells` but writes the value to the **first** cell only.
* Empty numeric cells read as `null`.
* `$filter` string comparison is case-sensitive. Enum properties compare by number (`Type eq 3`), and `in` is a syntax error.
* Negative `$top`/`$skip` values are ignored. `PATCH` on an edge returns the updated entity (200).

**Headers, batch and async**
* A dimension posted without its same-named hierarchy has no hierarchy (`"Hierarchies": []`,
  `"DefaultHierarchy": null`); posting that hierarchy later makes it the default.
* `ETag` header on single-entity responses and on element collections (the hierarchy's tag);
  `ETag` and a relative `Location` on `201 Created`.
* `$orderby` sorts strings ordinally (case-sensitive). On contained collections (elements, edges,
  hierarchies, also inside `$expand`) it adds `@odata.count` even without `$count=true`;
  top-level `Dimensions`/`Cubes` do not.
* JSON `$batch`: `{"responses":[{"id","status","headers"?,"body"?}]}`, in order, continuing after
  errors; `id`/`method`/`url` required; full `http://` URLs are not resolved; multipart is
  rejected with `400`. Response `headers` carry `etag`/`location` where applicable and a
  `content-type` for errors and non-JSON results (`text/plain` for `204`).
* `Prefer: respond-async`: `202` with a `Location` relative to the request URL
  (`../../_async('id')`) and `Preference-Applied: respond-async`. Results come back as
  `application/http` and can be read repeatedly; `DELETE` gives `204`, then `410`; unknown ids
  give `404`. Works for `$batch` too.

**MDX and cellsets**
* `ExecuteMDX` returns `201` with the cellset; the last axis is the slicer, holding every cube
  dimension not on an axis (from `WHERE`, else the dimension's first element).
* Cell defaults: `FormatString` `0.00`, `Updateable` 258 (calculated: 268435460), `Language`
  1033; empty numeric cells are `Status: "Null"`, `Value: null`, `FormattedValue: "0.00"`;
  string cells are always `Data`.
* Member `Ordinal` is the element index; calculated members are numbered from
  2 × cardinality + 1. `Weight` is the weight to the member's parent on its path.
* `.Members` walks the hierarchy depth-first, listing multi-parent elements under each parent;
  `TM1SubsetAll` lists each element once in index order.
* `DisplayInfo`/`DisplayInfoAbove` flags (indent, drilled-down, same parent, following
  sibling), computed per tuple position within runs of identical outer members.
* Element security hides an element in every navigation, as on the reference server: a hierarchy's
  `Elements`, `Edges`, `Members` and levels' `Members`, an element's `Components` and `Parents`, a member's
  `Children` and `Parent`, a subset's `Elements` (static or dynamic).
* A cellset is its user's: another user does not find it (`404`, to read or delete it); its user does, from any
  session.
* Cellsets are snapshots; `tm1.UpdateCells` writes the cube but does not refresh values the
  cellset holds. Cube-level `tm1.UpdateCells` takes `{"Updates":[{"Tuple@odata.bind",
  "Value"}]}`.
* `@odata.id` replaces the key when `Ordinal` (cells) or `Name` (members) is not selected;
  `odata.metadata=none` drops entity tags only.
* MDX errors: `400` with code `501`; `ExecuteMDXSetExpression` skips unknown members.
* Expressions nest at most 64 levels in MDX, rules and processes, 64 in `$filter` and 16 in `$expand` (a request
  must not be able to exhaust the stack, which ends the server); past that the request is a `400` ("nested too
  deeply"). Real models nest a dozen levels at most.
* Operators one after another (`a + b + c + ...`, `x | y | z | ...`, `[m].Parent.Parent...`) are read into a
  tree as deep as the row is long: at most 2,000 in a row in a rule, a process or a `$filter`, 500 in MDX; past
  that the text is refused ("too many operators in a row"). Up to there the server grows its stack as it works
  the row out. The longest rows in real models are a few hundred long.
* A count given to a text function makes at most what a server can hold: `FILL` writes at most 1,048,576
  characters, `STR` pads to at most 65,535 and writes at most 1,100 decimals, and a number format gives at most
  1,100 decimals. (A count of 1e15 was memory the server did not have, and ended it.)
* A query whose sets or cellset would exceed 20 million tuples fails with `500`, code `88`
  instead of exhausting memory.
* Native views: an axis without dimensions holds one empty tuple; the dimensions of an axis
  emptied by suppression stay off the slicer; views list native views by name, then MDX views.
* Native views: deleted elements are left out, a title without its selected element stands at the
  first of its subset. Differences: an element put back is in the static subset of a view that
  named it (TM1 has forgotten it); a title may be saved without `Selected`; two hierarchies of one
  dimension may be placed (TM1: MDX views only).

**Error codes**

| Situation | Status | Code |
| --- | --- | --- |
| Object not found | 404 | 278 |
| Unknown resource / navigation property | 404 | 278 |
| Duplicate dimension | 400 | 52 |
| Duplicate element | 400 | 278 |
| Duplicate edge | 400 | 24 |
| Circular reference | 400 | 29 |
| Invalid object name | 400 | 54 |
| Dimension used by a cube | 400 | 31 |
| Leaf type conflict | 400 | 271 |
| Value not valid for the cell type / dimension repeated in a tuple | 400 | 143 |
| Write to a consolidated numeric cell | 400 | 148 |
| Wrong number of dimensions in a tuple | 400 | 500 |
| Invalid JSON | 400 | 248 |
| Model or security change without admin rights | 400 | 63 |
| MDX on a cube without READ | 400 | 65 |
| Write to a cube without WRITE | 400 | 144 |
| Write to an element with READ only | 400 | 149 |
| Spreading command refused (cube) | 400 | 188 |
| Malformed spreading command (cube) | 400 | 143 |
| Write to a held consolidation (cube) | 400 | 184 |
| Relative spread reference consolidated where the target is a leaf | 400 | 185 |
| Any spreading failure on a cellset | 400 | 278 |
| Missing or wrong credentials | 401 | |

**Processes** (`15_processes.json`; full semantics in [processes.md](processes.md))
* Compile: static types, string comparisons only with `@` operators, logical expressions only in
  conditions, `Syntax error on or before: "<up to 20 characters, ending with ;>\n <reason> "`.
* Statuses and `ExecuteProcess` exit codes: 0, 5, 7, 8 (break), 9, 11, 20 (rollback).
* Error log lines as TM1 writes them, with record fields and `Data Source line (n)` in the data
  passes, and procedure names `Prolog`, `MetaData`, `Data`, `Epilog`.

Commit and rollback permutations, each verified against TM1:

| Situation | Outcome |
| --- | --- |
| Top-level run ends normally, with `ItemReject` messages or minor errors | Committed |
| Top-level `ProcessQuit` | Committed; Epilog not run; status `QuitCalled` |
| Top-level `ProcessBreak` (Prolog or data pass) | Committed after the Epilog; status `CompletedSuccessfully` |
| Top-level `ProcessError` in the Prolog | Rolled back; status `Aborted` |
| Top-level `ProcessError` in the Epilog | Rolled back, the Prolog's writes included |
| Top-level `ProcessRollback` | Rolled back; status `RollbackCalled` |
| Serious error (cube not found, wrong element count, missing process, unknown parameter or one of the wrong type, an object created twice, a subset, view or hierarchy not found) | Rolled back; status `Aborted` |
| Called process: `ProcessError` | Called process's writes **stay**; caller gets 11, logs one line, continues |
| Called process: `ProcessRollback` | Called process's writes **stay**; caller gets 20, logs one line, continues |
| Called process: `ItemReject` | Caller gets 5 and logs one line |
| Called process: minor errors / `ProcessQuit` | Caller gets 7 / 9 and logs one line |
| Called process: `ProcessBreak` | Caller gets 8, nothing logged |
| Several failing calls in one statement | Only the last is logged |
| Caller aborts after successful calls | Everything rolled back, the called processes' writes included |
| `DimensionElementInsert` in the Prolog, then a cell write to the new element | Write fails (minor error); `DIMIX` already sees the element |
| The same in the Epilog (after the Prolog committed the element) | Write succeeds |
| `DimensionElementInsert` / `ComponentAdd` in the Data procedure | **Minor error** (the reference server silently ignores it; deviation) |
| `DimensionElementInsert` / `ComponentAdd` in the Epilog | Silently ignored |
| `DimensionElementDelete` in the Data or Epilog procedure | Minor error |
| Cell writes (`CellPutN`, `CellPutS`, `CellIncrementN`, `CubeClearData`, `ViewZeroOut`) in the Metadata procedure | **Minor error** (the reference server silently ignores them; deviation) |
| `...Direct` variants | Applied at once, visible to cell functions |
| `AddClient` then `AssignClientToGroup` in the same procedure | Assignment ignored (the client exists only after the procedure) |
| Output files (`ASCIIOutput`) | Never rolled back; each procedure's first write starts the file afresh |

Chores (`16_chores.json`): every task runs even after a failing one; a task's `ProcessError`
keeps its changes and `ProcessRollback` undoes them; `tm1.Execute` answers `500` when any task
ended with minor errors, messages, an abort or a rollback (not for `ProcessQuit`); steps are
renumbered in the order given and PATCHed tasks are appended; a process used by a chore cannot be
deleted (code 70).

On a cluster (TM1 has no cluster mode), a run commits atomically across the consensus groups
it touches, with two-phase commit.

**Threads and cancellation**: `Threads` lists running requests; `tm1.CancelOperation` makes the
cancelled request fail with `500` code 174 and rolls a process run back, as in TM1.

**A dashboard client's requests** (`34_client_rest.json`, 172 steps captured from the reference server): the
compact format (`tm1.compact=v0`) for cellsets, member sets and partitions;
`odata.metadata=none` without `@odata.id`; `$select` paths (`Attributes/Region`); axes
filtered by ordinal, members with `Children($count=true;$top=0)` and `Parent`, cells with
their `Members`, cells filtered and paged; `Elements/tm1.subList()`,
`Cellsets('id')/tm1.GetPartition`, `PATCH Cellsets('id')/Cells`, `PATCH` of a subset (bound
elements are added); view subsets by `$ref`; process runs with `ErrorLogs`;
`tm1.SetComponent`, `tm1.SetElement`, `tm1.SaveAs`; `tm1.TraceCellCalculation`; sandboxes
(`!sandbox` and the sandbox header, `tm1.Publish`, `tm1.DiscardChanges`, `tm1.Merge`); JSON
batches; asynchronous results as JSON (a success is `200`); a hierarchy's `Cardinality`
counting an element once per parent; `Descendants(m, n, LEAVES)` giving only leaves.

## Zero suppression

SalTyDB has no feeders, so every mechanism that leaves out empty cells decides by the cell's
value: a cell is empty when it is an empty or zero number or an empty string, whether it is
stored, given by a rule, consolidated or calculated in the query, and a row is empty when every
cell of it is. TM1 decides for rule cells by its feeders. The mechanisms were compared with the
reference server tuple by tuple on one small model in three cubes (no rules; rules with `SKIPCHECK` and
feeders for some cells only; the same rules without `SKIPCHECK`), every difference checked by hand
against the cells and the rules: 120 MDX queries, 68 native view, cell filter and set probes, 36
view extracts, 24 process probes, 14 with cell security and a sandbox, 4 of spreading. The same cells are a test
of the engine (`zero_suppression`).

**The same on both servers**

* Stored cells: a zero written explicitly and a string emptied are empty. Amounts that cancel
  leave their total empty but keep their own row. A string stored at a consolidated coordinate
  keeps its row. The slicer takes part; each `NON EMPTY` axis keeps what has a value against all
  of the other axes, two axes or three; a crossjoin is suppressed tuple by tuple.
* `NonEmpty(set)` reads at the query's context, `NonEmpty(set, set2)` at each tuple of `set2`;
  `Filter` on a value or on `IsEmpty`, `Except` and `Generate` over them.
  `Count(set, EXCLUDEEMPTY)` leaves out empty strings.
* A native view's `SuppressEmptyRows` and `SuppressEmptyColumns` are `NON EMPTY` on the view's
  axes (rows and columns of several dimensions, titles, a view without columns).
* An axis left without tuples (by `NON EMPTY`, by `Filter` or `NonEmpty`) keeps its dimensions
  off the slicer; only `{}` puts them there.
* In a sandbox, a value written there keeps its row and a cell emptied there empties it; the base
  data answers as before.
* Spreading through a zero-suppressed cellset (`P`, `S`, `R`, `C` at a total) reaches the same
  cells as through the whole grid: the rows suppression left out take part.
* Cell security: `NON EMPTY` and `NonEmpty` keep the row of a cell the user may not read (it
  counts by the value it holds; its cells are shown empty). Every expression of a query reads
  such a cell as empty: a `Filter` on its value, a `TopCount` by it, a calculated member over it.
* A view as a process's data source: empty and consolidated cells are skipped and rule values
  given unless the `ViewExtractSkip...Set` functions say otherwise, and what they say is kept
  with the view (a view made by another process, or over REST, is read with its own settings).
  With rule values skipped and consolidations kept, a consolidation is the sum of the stored
  cells beneath it. `ViewExtractSkipConsolidatedStringsSet` leaves out the strings stored at
  consolidated coordinates.
* `ViewZeroOut` empties the stored leaf cells of the view, strings too (one stored at a
  consolidated coordinate included), not what a rule gives; a consolidated element in the view
  empties nothing beneath it. An MDX view is emptied of the leaves it shows.
* The records of a view come in the order of the cube's elements, each element once, whatever the
  order of the view's subsets; `SValue` holds a number as text too, and a record whose text does
  not fit a numeric variable is logged and passed over.
* In rules and processes `SUBST`, `DELET` and `INSRT` give `*ERR*` for a place outside their text (`SUBST`
  past its end gives none), `CHAR(0)` is no text, `DAYNO` of a day before 1960 is undefined, `DTYPE` of an
  attribute's element is `AA`, `AN` or `AS`, and `ATTRS` in a rule gives no text for a number.
* 670 calls of process functions that fail, or stand at the edge of what they take, end as they do
  in TM1 (aborted, with a minor error or well; with the same value): `process_calls.json` in the
  engine's tests. Left different: destroying a dimension's own hierarchy (TM1 empties it; refused
  here), formats `NumberToStringEx` cannot read (TM1 aborts; written as they are here), a `WHILE`
  whose condition fails (TM1 loops for ever; ends here), large numbers as text (`1.e+020` in TM1).

**Where TM1 answers by its feeders** (SalTyDB holds the value; TM1 itself answers as SalTyDB does
in the cube without `SKIPCHECK`, where everything counts as fed)

| Case | TM1 with `SKIPCHECK` | SalTyDB |
| --- | --- | --- |
| A number a rule gives where nothing feeds it (`['r6','c1'] = N: 7;`) | Shown without suppression; its row is dropped by `NON EMPTY`, `NonEmpty`, a suppressed native view and a view extract | Kept: the cell holds 7 |
| A string a rule gives | Kept only where it is fed (`FEEDSTRINGS` and a feeder) | Kept wherever it is not empty |
| A total a rule sets (`['RA','c3'] = C: 9;`) | Dropped by `NON EMPTY` | Kept |
| A row whose cells are fed and come to nothing (a rule that gives 0 where its inputs are 0) | Kept by `NON EMPTY`, with empty cells | Left out: nothing in the row holds a value |
| A total over rule cells | The fed cells only (18 where the leaves hold 25) | Every leaf |
| A rule that gives zero where it is fed | Dropped | Dropped (both by the value here) |

**A matter of definition**

| Case | TM1 | SalTyDB |
| --- | --- | --- |
| A calculated member under `NON EMPTY` | Kept where the stored cells of its tuple hold data, whatever the member evaluates to: a constant (`AS 1`) keeps no row on its own and next to a stored column only the rows with data there; `c1 - c1` and `IIF(c1 = 0, 1, 0)` keep the rows where `c1` has a value and show them empty, dropping the rows where the formula gives 1 | Kept where the member's value is not empty: a constant keeps every row, a difference that is zero none |
| `NonEmptyCrossJoin` | Not supported (`501`) | The tuples of the crossjoin whose cell is not empty |
| A string stored at a consolidated coordinate, in a view extract that skips consolidations | Given when TM1 walks the stored cells (zeros skipped, and no rules or `SKIPCHECK`), not when it walks every cell (zeros kept, or rules without `SKIPCHECK`) | Given in every case, unless `ViewExtractSkipConsolidatedStringsSet` is 1 |
| A view extract that keeps empty cells and skips consolidations | The leaf cells | The leaf cells, and the strings stored at consolidated coordinates (not the empty ones) |
| A view extract of a rule that gives a value whatever the data (`N: 1`) over a large area | The fed cells | Every cell of the area, up to 20 million; past that the process fails (the area is dense by its values) |

## Deliberate deviations

| Behavior | TM1 | SalTyDB | Why |
| --- | --- | --- | --- |
| `a - b` of sets in MDX | Not an operator: a set expression ends at the minus sign (`a + b - c` is `a + b`), and text after the end of a query is passed over | `Except` of the sets, as in Microsoft MDX; text after the end of a query is a syntax error | A query that names what it leaves out should leave it out |
| `Rank` of the current member inside `Filter` | 0 (it is the member's rank elsewhere, in `Order` and in a calculated member) | The member's rank | |
| `MID` in MDX | `400` (not implemented) | Supported | Microsoft MDX; harmless superset |
| Session subsets | Not in TM1 11 (`tm1.CreateSessionSubset` is `404`) | `tm1.CreateSessionSubset`, `SessionSubsets` | Spec; newer clients use them |
| Numeric attributes written as 0 | Kept: an element shows 0 where an attribute never written is left out | Cleared, as any cell written with 0; kept and shown as on the reference server with `Engine.KeepNumericAttributeZeros` | An artefact of the reference server's storage |
| `Configuration`, `Server` | TM1's version, ports, CAM and many other properties | Name, version, HTTP port, TLS, security mode, whether clustered; TM1's other properties are not there | It is another product |
| `ActiveConfiguration`, `StaticConfiguration` | `tm1s.cfg`'s parameters in TM1's sections (`Administration`, `Modelling`, ...) | SalTyDB's configuration in its file's sections (`Server`, `Logging`, `Reporting`, `Cluster`, `Database`), secrets hidden; `PATCH` changes `Server.BatchParallelReads` | Configured through one JSON file, of another shape |
| `$batch` execution | One request after another | Consecutive reads in parallel, same results and order; serial with `Prefer: saltydb.batch=serial` or `Server.BatchParallelReads` 1 | Spec: parallel batches |
| Feeder traces (`tm1.TraceFeeders`, `tm1.CheckFeeders`) | The cells a cell feeds; the unfed cells | Always empty | The engine needs no feeders: nothing is ever unfed |
| Totals over rule cells | The sum of the fed cells only | The sum of every leaf | A model can lean on this: a ratio that reads a total (the total of the currencies) gives the same value at every leaf of that dimension, and only the leaf with data is fed, so the total there is the ratio once; here it is the ratio once per leaf (3 currencies: 3 times). Elsewhere the reference server is the one that is wrong (a movement summed over months leaves out every month that went to zero). The statement is taken as written, as the programmed truth; the port lists such statements as rule warnings (`saltydb.RuleWarnings`) to be rewritten as `C:` rules on the total |
| Rules reading a total in a cube without `SKIPCHECK` | Dense mode: the total a rule reads is built one dimension at a time (the first consolidated dimension in cube order, then the next), so a `C:` rule on a part-way total replaces that part (`['a1'] = C: 100` changes what `['w'] = C: ['v']` reads at the top). A view of the same cell sums the leaves where anything is stored beneath it; with nothing stored beneath it the view goes dimension by dimension too, so a total shows what `C:` statements give its children (`['F'] = C: IF(['Base'] > 100, 1, CONTINUE);`: -1 for a total of two children one of which the statement gives 1, weighted -1, and -10 for the same total once one leaf holds 10). With `SKIPCHECK` it sums the leaves in every case | The sum of the leaves, with or without `SKIPCHECK` | The engine has one mode; the dense-mode result differs from the view of the same cell even there |
| Feeders naming elements that do not exist | The whole rule file is rejected | Accepted (feeders are ignored) | |
| Processes and sandboxes | Cell functions work in the sandbox `ServerActiveSandboxSet` names only while `SetUseActiveSandboxProperty(1)` is in force (off at the start) | The same, and a process executed with `!sandbox=<name>` starts in that sandbox with the property on | Convenience; the functions are TM1's |
| `ServerSandboxesDelete` conditions | Not confirmed: no condition form deleted anything on the reference server | `property:operator:value` (`client`, `sandbox`; `=`, `<>`; wildcards) | Unverified |
| `NewDateFormatter` | Every ICU locale and time zone | `en_US`, `en_GB`, `de_DE`, `fr_FR` (others as `en_US`); UTC and fixed offsets (a named zone is read as UTC) | No time zone database is bundled |
| `ExecuteCommand` | Starts the program named on the command line | Runs the command line through `cmd /C` (Windows) or `sh -c`; `Processes.AllowExecuteCommand` can switch it off | Shell built-ins (`copy`, `del`) work as well |
| `GetProcessErrorFileDirectory` | The log directory | The process file folder (error logs are kept in memory) | |
| `FormattedValue` with an element `Format` | Not always the format (`1234.5678` with `#,##0.000` gave `1,234.57`) | The value in the format (`1,234.568`) | `FormatString` is the same on both |
| `AllowSeparateNandCRules` | A setting, off by default: the first rule statement whose area holds a cell decides, whatever its qualifier (`['x'] = N: 1; ['x'] = C: 5;` leaves the totals to their consolidation) | Always as with the setting on: a statement whose qualifier does not fit the cell is passed over and the next tried (the totals are 5). No setting | One way to select a statement instead of two; the way models with separate `N:` and `C:` statements expect |
| Localized attributes (`}LocalizedElementAttributes_<dim>`, `}Cultures`, `Accept-Language`, `AttrSL`/`AttrNL`) | An attribute holds a value per culture; REST and the `...L` functions give the value of the language asked for | Not offered: an attribute has one value. `Accept-Language` is passed over, `LocalizedAttributes` gives the attributes' own values, the `...L` functions give the attribute's own value, and `AttrPutS`/`AttrPutN` with a language is a minor error that writes nothing. A cube named `}LocalizedElementAttributes_<dim>` is a cube like any other | Kept out to keep the database simple: a caption per language can be an attribute per language (`Caption_fr`) |
| Sandbox dimension (`EnableSandboxDimension`) | Every cube gets a first dimension `Sandboxes` (`Base` and the sandboxes marked `IncludeInSandboxDimension`) in MDX and REST, not in processes; its members read and write per sandbox | Not offered: `IncludeInSandboxDimension` always reads `false` and cannot be set | Feature gap; compare sandboxes by querying each (`!sandbox=`) |
| Transaction log (`TransactionLogEntries`) | Every cell change kept: `ID`, `User`, `OldValue`, `NewValue` and more | The changes still in the write-ahead logs, since the last checkpoint: `LSN`, `TimeStamp`, `Cube`, `Tuple`, `NewValue` (or `Increment`), `User`, and `OldValue` with `Engine.LogOldValues`; no `ID` | No separate log is kept (it grows huge in production). `CubeSetLogChanges` and `CubeGetLogChanges` keep the `LOGGING` property only |
| `0 / 0` and `UNDEF` in rules | Error cells (`#N/A`), and so is every total over them, where feeders reach them | 0 | Without feeders every leaf of an area counts: the empty cells would make every total over a ratio an error. A number over zero is an error cell here too |
| An error cell times 0 in rules | An error cell, where feeders reach it | 0, in either order; the factor after a 0 is not worked out | A product is non-zero only where both factors are, which is also the cells listed for it; a factor of 0 (no quantity to price) is where feeders do not reach |
| Letters in number formats (`0.00 USD`) | The text `error` | Shown as they are | Quoted text (`0.00 "USD"`) is shown by both |
| Named formats (`Currency`, `Short Date`, `Yes/No`), `[h]` | The text `error` | The number as it is | A number is of more use than the word |
| `AM/PM` in a format | `6:00 PM/PM` | `6:00 PM` | A slip there |
| White space around text | Taken off what is written to cells and attributes, and off new elements' names | Kept; taken off with `Engine.TrimText` | What was written is what is read |
| `TIMST`, `TIMVL` past some 40,000 days (40,000 is right there, 45,000 is not), or before -32,768 | The day's number overflows 16 bits: another date | Dates go on within the 36,525-day window | An artefact |
| A `$filter` that divides by zero | Ended the reference server | Refused (400) | |
| `$count=false` | Counted: `@odata.count` is in the answer | Not counted | OData: `false` asks for no count |
| `$select=*` of elements | Of the attributes, the caption alone | Every attribute | `*` selects every property |
| Members filtered through their element (`Members?$filter=Element/Type eq 'Consolidated'`) | None found, whatever the filter | Refused (400) | An empty answer would read as a true one |
| `WHILE` whose condition fails | Goes round for ever | Ends, with a minor error | |
| A name that the default hierarchy and another both have, unqualified in an area or a reference | The rules do not compile | The default hierarchy's | |
| `ConsolidatedCountUnique` over an alternate hierarchy | Leaves the default hierarchy does not have are not counted | Counted | An artefact |
| `ConsolidatedAvg`, `Min`, `Max` with weights (flag 1) where two dimensions are at a total | The weights of the last of those dimensions alone are applied: the highest of four values weighted 1, 1.25, 1.5 and 2 is weighted at a month and unweighted at a quarter | The weights of every dimension, multiplied, as in the sum of the same cells | TM1 fault, not copied |
| `ConsolidatedAvg`, `Min`, `Count` at a total that reaches a leaf by two paths | The leaf counts as two cells, the second empty: an average divides by the paths, and a minimum is 0 | The leaf is one cell, at its weights added | TM1 fault, not copied |
| `PATCH Hierarchies('Leaves')` with `Elements` | Ended the reference server | Replaces the leaves: the ones not named are deleted everywhere | |
| A leaf deleted from `Leaves` and put back in one procedure | Where it comes in `Leaves` varies | Last | |
| `HierarchyHasOrphanedLeaves` | 3 on the reference server, whatever the hierarchy | 1 or 0 | Unverified |
| Rounding and number functions in queries (`Round`, `Abs`, `Format`, ...), comparisons as values | Syntax errors | Supported | Harmless superset |
| A member named by its name alone in a formula (`Sales + 1`) | Found | Only without `Engine.MdxStrictNames` | Strict names |
| A member function on an item of a set (`{...}.Item(0).Children`) | Syntax error: a set's item is a tuple (`.Item(0).Item(0).Children` is accepted) | Answered: a tuple of one member is read as the member | Harmless superset |
| Texts compared in MDX (`[Region].CurrentMember.Name = "north"`, a string cell `< "M"`, `CASE x WHEN "a"`) | Without regard to case | By case: `"north" = "North"` is false. Without regard to case with `Engine.MdxCaseSensitive: false` | A deliberate difference from TM1's default: a filter matches the text that was written. Rules and processes compare texts as TM1 does (`@=` without regard to case or spaces) |
| A comparison as a value in a rule (`['x'] > 1`, `(['x'] > 1) * 5`) | Syntax error: the rules do not compile | 1 or 0 | Harmless superset |
| `UNDEFVALS` | Rule zeros come back as `0` (not `null`); an empty leaf's `FormattedValue` is empty; `ISUND` of an empty cell is still 0 | Rule zeros as `0`; `FormattedValue` of an empty leaf stays `0.00` | |
| Drill names joined by `&` | A cell whose drill text names two processes reported no drill on the reference server | Each name with a process is a drill | Unverified |
| Sandbox sharing and copying | Not offered over REST | `saltydb.Share`, `saltydb.CopyTo` | Spec: several users on one sandbox; copying a sandbox to a user |
| Sandbox storage | A copy of changed data per sandbox, loaded and unloaded | A layer of changed cells over the live base data; always loaded (`IsLoaded` true, `IsQueued` false) | Cubes are too large to copy; base changes show through |
| Deleting a dimension's default hierarchy | Allowed; leaves only `Leaves` | Rejected (400) | Protects the model from an unusable dimension |
| Service document and `$metadata` | All TM1 entity sets | Only implemented features | Unported features are not advertised |
| Error messages | TM1 wording | SalTyDB's own wording; the same status and error code | Clients act on the status and the code |
| `$batch` `dependsOn`, `atomicityGroup`, `$<id>` references | Rejected (`400`) | Supported (OData 4.01) | Atomic multi-request transactions |
| `NON EMPTY` over tuples with calculated members | Decided by the tuple's stored members alone: kept where those hold data, whatever the calculated member gives. A member that is `null` (a spacer) stays beside a stored member with data, and beside another such member; a member that is a constant is dropped beside a stored member without data. On an axis put together from many crossjoins of layered calculated members the columns come and go from run to run: seven different lists of columns in forty runs of one query, three columns that hold values kept in 27 to 33 of them, none of the lists the columns with a value | By the cells' values, the same every time: the columns that hold a value in some row. Spacer members are dropped with the rest of the empty ones, deliberately: reports that put `null` members under `NON EMPTY` as separators lean on the reference server ignoring calculated members there | The reference server's answer is not one answer; the query and its answer without `NON EMPTY` (the same on both servers, cell for cell) are the test `ledger_shape` |
| `Aggregate(<set>)` over a cube with rules | The cell at an unnamed total of the set's members, with the rules applied as at a consolidated cell (`!Dimension` is empty there; `ELLEV`, `DIMIX`, `ELCOMPN` give 0) | The same, cell for cell (14 queries of `aggregate_totals.rs` compared: months, quarters, versions, the measures themselves, two dimensions at once, two aggregates crossing, lookups in another cube) | See [Aggregate](mdx.md#aggregate) |
| `Aggregate` crossing a total whose rule passes the cell on (`CONTINUE`, `STET`) | By the setup: the sum of the leaf cells with `SKIPCHECK` and feeders; without them, the rule's figure at the aggregate for each leaf of the other dimension, summed | The sum of the leaf cells, always | The reference server's two answers differ on the same data |
| `Aggregate` of tuples that are not every combination of their members | An empty cell | The sum of the tuples' cells | |
| `Aggregate` of a set with a calculated member | The calculated member's value alone; the other members are left out | The sum of the members' cells | |
| `NON EMPTY` and aggregates | An aggregate of no members (`Aggregate({})`) stays, every cell empty; a total with weights that cancel over a constant rule (`1 - 1`) is dropped though its cell shows the constant | By the cells' values: the first goes, the second stays | |
| Arithmetic in the formula of a member that leads back to itself | The cell of such a member shows `#error (recursion)` (the same here), and what other members compute from it is empty (the same here). Arithmetic inside the looping formula itself is not one thing: `[cube].([x]) + 1` for `[x]` gives 1, `[x] + 1` for `[x]` gives nothing | Empty in both | The error is no number to add to |
| `NON EMPTY` next to an empty axis | Calculated members are suppressed even with a value | Kept when they have a value | TM1 fault, not copied |
| Unique names as text in expressions (`.Properties("MEMBER_UNIQUE_NAME")`, `.UniqueName`, `MemberToStr`) | `[Dim].[Member]`; ancestors in front (`[Dim].[Parent^Member]`) for a member that occurs more than once | The same; with strict names the hierarchy is written too | Queries generated for TM1 compare against this text |
| A dimension on two axes when one of them is an empty set (`{Leaf.Children}` and another set of the same dimension) | Error (rte 389, dimension inconsistency) | Answered: the empty axis holds no member of it | Not yet checked: the empty set's dimension is not kept |
| MDX member references | `[Dim].[Member]` accepted | `[Dim].[Hier].[Member]` required (configurable) | Spec: stricter syntax |
| Cellset values after `UpdateCells` before the first read | Computed lazily, so they show the update | Computed at query time (snapshot) | Simpler, predictable snapshots |
| `FROM [database].[cube]`, `[database].[cube].(tuple)`, `ESCAPEMDX...` functions | Not available | Supported | SalTyDB extensions |
| Calculated member reached through `StrToMember` inside another cube's tuple (`[Cube].(StrToMember(...CurrentMember...))`) | Cell value `#error (recursion)` | Empty cell | Calculated members exist only in the query's cube |
| Process error log files | `TM1ProcessError_...log` in the logging directory | `ProcessError_...log`, kept in memory (`Processes.MaxErrorLogs`) | Clients read the name from the execution result |
| Processes that call themselves | Allowed (until a stack limit) | Stopped at `Processes.MaxNesting` | Predictable failure |
| Chore `StartTime` | Server local time with its offset | UTC (`Z`) | Same instant; independent of the host's time zone |
| `SingleCommit` chores | One commit at the end | Each task commits when it ends | Same final state; other users see tasks' changes earlier |
| Session cookie | `TM1SessionId`, an opaque id | `SalTyDBSessionToken`, a signed JWT (user, session number, issue time) | Naming convention; self-describing, tamper-evident tokens. Clients return whatever cookie they receive. |
| Locks | Readers and writers block on locks held by processes | Readers never wait and writers never wait for readers (queries read consistent snapshots); a process locks only the cubes it writes; model changes run alongside it; a writer waiting longer than `LockWaitSeconds` fails with `409` | Spec: maximum parallelism |
| Cancellation message | `TM1UserException: Cancel` | "The work was cancelled." (same code 174) | SalTyDB's own wording |
| `Threads` locks and system threads | Lock counts, system threads | Lock counts 0; requests and chore runs only | Not tracked |
| Element security set by processes | `ElementSecurityPut` takes effect after `SecurityRefresh` | Takes effect when the run commits (`SecurityRefresh` has no effect) | Rights are never out of date |
| Batched changes in the wrong procedure | Dimension changes (`DimensionElementInsert`, ...) in Data and cell writes in Metadata are silently ignored | Minor errors naming the procedure to use | Spec: silent data loss hides bugs |
| Process debugging | Enabled by `EnableTIDebugging`; first `StepOver` stays on line 1; transient empty call stacks | Always enabled for administrators; every step moves; idle sessions time out | Predictable stepping |
