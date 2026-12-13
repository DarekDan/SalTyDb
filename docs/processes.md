# Processes

A process loads and maintains data with a small scripting language. It has four procedures:

| Procedure | Runs |
| --- | --- |
| Prolog | Once, first |
| Metadata | Once per data source record (a first pass over the source) |
| Data | Once per data source record (a second pass) |
| Epilog | Once, last |

Processes are stored with the database (logged, checkpointed, replicated) and managed through
the REST API. SalTyDB runs process definitions written for TM1; behavior was captured from the
reference server (`tests/blackbox/15_processes.json`).

```http
POST /api/v1/Processes
{ "Name": "Load.Sales",
  "Parameters": [{ "Name": "pYear", "Prompt": "Year", "Value": "2026", "Type": "String" }],
  "DataSource": { "Type": "ASCII", "asciiDelimiterType": "Character", "dataSourceNameForServer": "sales.csv",
                  "asciiDelimiterChar": ",", "asciiHeaderRecords": 1 },
  "Variables": [{ "Name": "vRegion", "Type": "String", "Position": 1, "StartByte": 0, "EndByte": 0 },
                { "Name": "vAmount", "Type": "Numeric", "Position": 2, "StartByte": 0, "EndByte": 0 }],
  "DataProcedure": "CellIncrementN(vAmount, 'Sales', vRegion, pYear);" }

POST /api/v1/Processes('Load.Sales')/tm1.ExecuteWithReturn?$expand=ErrorLogFile
{ "Parameters": [{ "Name": "pYear", "Value": "2027" }] }
```

See [rest-api.md](rest-api.md#processes) for every endpoint.

## Language

```text
# A comment starts a line with #.
total = 0;
label = 'Region ' | vRegion;           # | concatenates strings
IF(vAmount > 0 & vRegion @<> 'Other');  # @-operators compare strings, case-insensitively
  total = total + vAmount;
ELSEIF(vAmount < 0);
  ItemReject('negative amount');
ELSE;
  ItemSkip;
ENDIF;
i = 1;
WHILE(i <= DIMSIZ('Region'));
  name = DIMNM('Region', i);
  i = i + 1;
END;
kind = IF(ELLEV('Region', name) = 0, 'leaf', 'consolidation');
```

* Statements end with `;`. Keywords, functions and variable names are case-insensitive.
* **Static types.** A variable takes the type of its first assignment, in Prolog, Metadata,
  Data, Epilog order. A process does not compile when it:
  * reads a variable before any assignment;
  * assigns the other type to a variable;
  * mixes numbers and strings in an expression;
  * compares strings with `=`.
* **Conditions.** Logical expressions only appear in `IF`, `ELSEIF`, `WHILE` and the
  `IF(condition, then, else)` function:
  * numeric comparisons `= <> < > <= >=`;
  * string comparisons `@= @<> @< @> @<= @>=`;
  * `&` (and), `%` (or), `~` (not). Both sides of `&` and `%` are worked out, whatever the
    first one is: a process called on the right is called.
  * **A condition that fails** (a minor error in it: `IF(CellGetN('Sales', 'nope', 'Units') = 1)`)
    is logged and **the branch is taken**, as on the reference server. A `WHILE` ends instead (the
    reference server goes round for ever). Ask with `DIMIX` first.
* **`BREAK;`** leaves the `WHILE` it stands in; outside one the process does not compile.
* **Arithmetic.** `+ - * / ^` and `\` (division that yields 0 when dividing by zero).
  * Unary minus binds tighter than `^`, so `-2^2` is 4. Powers group to the left: `2^3^2` is 64.
  * Division by zero and `UNDEF` give an undefined number: equal to no number (two undefined numbers
    are equal), undefined whatever is worked out from it, and a minor error to write or to turn into text (`ISUND` tells it).
* **Numbers and times as text.** `NumberToString` writes at most nine decimals;
  `NumberToStringEx` takes the formats of queries ([mdx.md](mdx.md)), where `#` is a digit only if
  there is one; `TIMST` gives the seconds gone by and the month (`M`) in capitals.
* **Places.** `DimensionElementInsert` puts an element before the one named (last, if none is
  there), `AttrInsert` an attribute after the one named (first, if none is named; one that is not
  there stops the process), `SubsetElementInsert` at the place given (0: the end; a place that
  is not there stops the process). `DimensionElementComponentAdd` makes a child that is not there.
  `SubsetCreateByMDX` of a set that cannot be worked out stops the process.
* **Predefined variables:**
  * the parameters and the data source variables;
  * `DatasourceASCIIDelimiter`, `DatasourceASCIIHeaderRecords`, `DatasourceNameForServer` and
    the other data source settings, which the Prolog may change before the source is read;
  * the exit codes `ProcessExitNormal` (0), `ProcessExitWithMessage` (5),
    `ProcessExitMinorError` (7), `ProcessExitByBreak` (8), `ProcessExitByQuit` (9),
    `ProcessExitSeriousError` (11), `ProcessExitOnInit` (12) and `ProcessExitByChoreQuit` (17).
* **Global variables.** `NumericGlobalVariable('name')` and `StringGlobalVariable('name')` share
  a variable with the calling process and the processes it calls.
  `NumericGlobalVariable('ProcessReturnCode')` declares the one the server sets itself: what the
  last process called with `ExecuteProcess` ended with (the value the call returned), as in TM1.
  Without the declaration the name is no variable.

`tm1.Compile` and `CompileProcess` report the first compile error with its procedure, line and
the reference server's message (`Syntax error on or before: ...`, `Variable "x" is undefined.`).

## Functions

| Group | Functions |
| --- | --- |
| Flow | `ProcessQuit`, `ProcessBreak`, `ProcessError`, `ProcessRollback`, `ItemReject`, `ItemSkip`, `ExecuteProcess`, `RunProcess` (the process runs by itself, on its own thread and transaction; 0 when started), `ChoreQuit` (ends the run as `ProcessQuit` does), `ProcessExists`, `ExecuteCommand(command, wait)` (runs the command line through the system shell, `cmd /C` on Windows and `sh -c` elsewhere, in the process file folder; waits for it when `wait` is not 0; its exit code is not checked, as on the reference server; `Processes.AllowExecuteCommand` switches it off; the program has the server's environment unless `Processes.ExecuteCommandInheritsEnvironment` is off), `ServerShutDown(n)` (the server stops once the run has ended), `GetProcessErrorFilename` (the name the run's error log is stored under; empty while the run has logged nothing), `GetProcessErrorFileDirectory` (the process file folder: error logs are kept in memory), and the codes it returns as variables or calls (`ProcessExitNormal`, `ProcessExitNormal()`, ...) |
| Text and numbers | `NumberToString`, `NumberToStringEx`, `StringToNumber` (commas are passed over, `0x` begins a hexadecimal number; a text that is none is a minor error, as of `NUMBR`), `StringToNumberEx`, `Expand`, `SUBST`, `SCAN`, `LONG`, `TRIM`, `UPPER`, `LOWER`, `CAPIT`, `CHAR`, `CODE`, `FILL`, `DELET`, `INSRT`, `STR`, `NUMBR`, `ABS`, `ROUND`, `ROUNDP`, `INT`, `MOD`, `SQRT`, `LN`, `EXP`, `LOG`, `MIN`, `MAX`, `SIGN`, `ISUND`, `RAND`, `SIN`, `COS`, `TAN`, `ASIN`, `ACOS`, `ATAN`, `FV`, `PV`, `PAYMT`, `CODEW`, `CHARW`. A string a process builds (`|`, `INSRT`, ...) holds at most 64 MiB: a longer one aborts the run |
| Dates | `NOW`, `TODAY`, `TIME`, `DATE`, `DATES`, `DAYNO`, `TIMST`, `TIMVL(serial, part, extended)` (as `TIMST`: years within 1960 to 2059 unless the third argument is 1), `DAY`, `MONTH`, `YEAR`, `ParseDate`, `FormatDate`, `NewDateFormatter(locale, zone, unit, style, type)` (returns the formatter's index, from 0, for the third argument of `FormatDate` and `ParseDate`; an empty pattern then uses the formatter's style. Locales `en_US` (default), `en_GB`, `de_DE`, `fr_FR`, others as `en_US`; zones `UTC` and fixed offsets such as `Etc/GMT+5` or `UTC+05:30`, a named zone such as `Europe/Berlin` is read as UTC; unit `serial` (days since 1960) or `unix` (milliseconds since 1970); style `short`, `medium` (default), `long`, `full`; type `date` (default), `time`, `datetime`) |
| Files | `ASCIIOutput`, `TextOutput`, `ASCIIDelete`, `FileExists`, `WildcardFileSearch`, `LogOutput` |
| Cells | `CellGetN`, `CellGetS`, `CellPutN`, `CellPutS`, `CellIncrementN`, `CellPutProportionalSpread` (over the cell's non-empty leaves; an empty consolidation is a minor error), `CellIsUpdateable`, `UndefinedCellValue` (0), `IsUndefinedCellValue`, `CubeClearData` |
| Cubes | `CubeCreate`, `CubeDestroy`, `CubeExists`, `CubeDimensionCountGet`, `TABDIM`, `CubeSetIsVirtual` (no effect), `CubeRuleDestroy`, `RuleLoadFromFile`, `CubeRuleAppend` (adds a line to the rules), `CubeTimeLastUpdated` (the last data change as days since 30 Dec 1899, UTC; 0 for no such cube) |
| Dimensions | `DimensionCreate`, `DimensionDestroy`, `DimensionExists`, `DimensionElementInsert`, `DimensionElementDelete`, `DimensionElementComponentAdd`, `DimensionElementComponentDelete` (each also as `...Direct`), `DimensionDeleteAllElements`, `DimensionElementPrincipalName`, `DimensionTopElementInsert(dim, insertion point, name)` and `HierarchyTopElementInsert(dim, hier, insertion point, name)` (a consolidation without children, added at once; also as `...Direct`), `DimensionUpdateDirect` (no effect: direct changes apply at once) |
| Hierarchies | `HierarchyCreate`, `HierarchyDestroy`, `HierarchyExists`, `HierarchyElementInsert`, `HierarchyElementDelete`, `HierarchyElementComponentAdd`, `HierarchyElementComponentDelete` (each also as `...Direct`; of `Leaves`: a leaf of the whole dimension), `HierarchyDeleteAllElements`, `HierarchyElementExists`, `HierarchyContainsAllLeaves`, `HierarchyHasOrphanedLeaves` (1 when a leaf of the hierarchy has no parent in it), `HierarchySubset...` |
| Elements | `DIMIX`, `DIMNM`, `DIMSIZ`, `DTYPE`, `ELLEV`, `ELPAR`, `ELPARN`, `ELCOMP`, `ELCOMPN`, `ELISANC`, `ELISPAR`, `ELISCOMP`, `ELWEIGHT`, and per hierarchy `ElementIndex`, `ElementName`, `ElementCount`, `ElementType`, `ElementLevel`, `ElementParent`, `ElementParentCount`, `ElementComponent`, `ElementComponentCount`, `ElementIsAncestor`, `ElementIsParent`, `ElementIsComponent`, `ElementWeight` |
| Attributes | `ATTRS`, `ATTRN`, `AttrPutS`, `AttrPutN`, `AttrInsert`, `AttrDelete`, `ElementAttrS`, `ElementAttrN`, `ElementAttrPutS`, `ElementAttrPutN`, `ElementAttrInsert`, `ElementAttrDelete`, `HierarchyElementPrincipalName`; no values per language (a [deliberate deviation](tm1-compatibility.md#deliberate-deviations)): `AttrSL`, `AttrNL`, `ElementAttrSL`, `ElementAttrNL` give the attribute's own value, and `AttrPutS`/`AttrPutN` with a language (`ElementAttrPutS`/`N` likewise) is a minor error that writes nothing; cube and dimension attributes `CubeAttrInsert(previous, name, type)`, `CubeAttrDelete`, `CubeAttrPutS`, `CubeAttrPutN`, `CubeAttrS`, `CubeAttrN` and the same `DimensionAttr...` functions: cells of `}CubeAttributes` (`}Cubes` x `}CubeAttributes`) and `}DimensionAttributes`, created with the first attribute and removed with the last, as on the reference server; REST shows them in the object's `Attributes` |
| Subsets | `SubsetCreate`, `SubsetCreateByMDX`, `SubsetDestroy`, `SubsetExists`, `SubsetElementInsert`, `SubsetElementDelete`, `SubsetDeleteAllElements`, `SubsetMDXSet`, `SubsetMDXGet`, `SubsetGetSize`, `SubsetGetElementName`, `SubsetElementExists`, `SubsetElementGetIndex`, `SubsetIsAllSet` (every element, as a list: `SubsetMDXGet` then reads empty, as there), and per hierarchy `HierarchySubsetElementDelete`, `HierarchySubsetDeleteAllElements`, `HierarchySubsetElementExists`, `HierarchySubsetElementGetIndex`, `HierarchySubsetIsAllSet`, `HierarchySubsetMDXGet`; `PublishSubset(dim, subset, overwrite)` (a private subset becomes public); `SubsetAliasSet`, `SubsetExpandAboveSet`, `SubsetFormatStyleSet`, `HierarchySubsetAliasSet` change nothing (a subset holds no display settings) |
| Views | `ViewCreate`, `ViewDestroy`, `ViewExists`, `ViewSubsetAssign`, `ViewColumnDimensionSet`, `ViewRowDimensionSet`, `ViewTitleDimensionSet`, `ViewTitleElementSet`, `ViewSuppressZeroesSet`, `ViewRowSuppressZeroesSet`, `ViewColumnSuppressZeroesSet`, `ViewCreateByMDX`, `ViewMDXSet`, `ViewExtractSkipConsolidatedStringsSet`, `ViewExtractSkipZeroesSet`, `ViewExtractSkipCalcsSet`, `ViewExtractSkipRuleValuesSet`, `PublishView(cube, view, with its private subsets, overwrite)` (a private view becomes public), `ViewZeroOut` |
| Security | `AddClient`, `DeleteClient`, `AddGroup`, `DeleteGroup`, `AssignClientToGroup`, `RemoveClientFromGroup`, `ElementSecurityPut` (creates `}ElementSecurity_<dim>` when needed), `ElementSecurityGet` (unassigned: `WRITE`, or `ADMIN` for the ADMIN group), `SecurityRefresh` (no effect: changes apply when the run commits), `CellSecurityCubeCreate`, `CellSecurityCubeDestroy`, `CellSecurityPut`, `CellSecurityGet`, `SecurityOverlayCreateGlobalDefault`, `SecurityOverlayDestroyGlobalDefault`, `SecurityOverlayGlobalLockCell`, `SecurityOverlayGlobalLockNode`, `CubeDataReservationAcquire`, `CubeDataReservationRelease`, `CubeDataReservationReleaseAll`, `CubeDataReservationGet`, `CubeDataReservationGetConflicts` (see [security](security.md#data-reservations)) |
| Hierarchies | `RefreshMdxHierarchy(['dim'])` takes the `}HierarchyProperties` level names and default member (see [mdx](mdx.md#level-names-and-default-members)) |
| Session | `GetProcessName`, `TM1User`, `NumericSessionVariable` and `StringSessionVariable` (declared as global variables: they live as long as the run) |
| No effect | `EnableBulkLoadMode`, `DisableBulkLoadMode` (outside the Epilog it aborts the process, as on the reference server), `BatchUpdateStart`, `BatchUpdateFinish`, `LockOn`, `LockOff`, `AllowExternalRequests`: every write is committed with its transaction |
| Sandboxes | `ServerActiveSandboxSet('name')` sets the run's active sandbox (the user's own or one shared with them; `''` is the base data), `ServerActiveSandboxGet()` names it. Cell functions work in the active sandbox only while `SetUseActiveSandboxProperty(1)` is in force (`GetUseActiveSandboxProperty` reads it); it starts off, as on the reference server, except in a process executed with `!sandbox=<name>`, which starts in that sandbox with the property on (see [rest-api.md](rest-api.md#sandboxes)). `ServerSandboxListCountGet`, `ServerSandboxGet(i)` (from 1) and `ServerSandboxExists` list the user's own sandboxes. `ServerSandboxesDelete` deletes the sandboxes, of every user, that match all its conditions: `property:operator:value` with `client` or `sandbox`, `=` or `<>`, and `*`/`?` in the value, several per argument separated by commas (`'client:=:Ann, sandbox:=:Q*'`); no condition aborts the process |
| Drill-through | `ReturnViewHandle('cube', 'view')`, `ReturnSQLTableHandle`: what a drill process returns (see [rest-api.md](rest-api.md#drill-through)) |
| Locking | `Synchronized('name')`: processes naming the same lock run one at a time until they commit. A cube's name owns the cube for the rest of the run (cluster-wide: at the leader of the cube's shard, so a read-modify-write such as `v = CellGetN(...); CellPutN(v + 1, ...)` loses no update whichever nodes the processes run on, and plain writers of the cube wait meanwhile); any other name is a lock of the node the process runs on. A process that writes a cube owns it from its first write anyway; `Synchronized` before the first read is what makes the read part of the critical section. The ownership of a node that dies lapses after `Engine.LockLeaseSeconds` (300). |
| Direct edits | `DimensionElementInsertDirect`, `DimensionElementDeleteDirect`, `DimensionElementComponentAddDirect`, `DimensionElementComponentDeleteDirect` and their `HierarchyElement...Direct` forms change the dimension as the forms without `Direct` do (every change of a run is made in its transaction either way); `DimensionUpdateDirect` has no effect |
| Subsets of a hierarchy | `HierarchySubsetCreate`, `HierarchySubsetDestroy`, `HierarchySubsetExists`, `HierarchySubsetElementInsert`, `HierarchySubsetMDXSet`, `HierarchySubsetGetSize`, `HierarchySubsetGetElementName`: the subset functions with the hierarchy named after the dimension |
| Dimension attributes | `DimensionAttrInsert(previous, name, type)`, `DimensionAttrDelete`, `DimensionAttrPutS`, `DimensionAttrPutN`, `DimensionAttrS`, `DimensionAttrN`: attributes of dimensions themselves, kept in `}DimensionAttributes` (as the `CubeAttr...` functions for cubes) |
| SalTyDB extensions | Arrays (`ArrayCreateN`, `ArrayPushS`, `ArrayGetN`, ...), `AsyncExecuteProcess`, `JoinAsyncExecuteProcess`, `AsyncExecuteProcessResult`, `ProcessCommit`, `CubeSliceCopy`: see [Extensions](#extensions) |
| Other | `Sleep(milliseconds)` waits (a minute at most per call); `CubeSetLogChanges('cube', 0 or 1)` and `CubeGetLogChanges('cube')` write and read the cube's `LOGGING` property in `}CubeProperties` (no separate log is kept: see [storage-and-recovery](storage-and-recovery.md)); `SetOutputEscapeDoubleQuote` and `SetOutputCharacterSet` are accepted and change nothing |

Some functions do nothing, because the reasons for them don't exist in SalTyDB:
* `SaveDataAll`, `CubeSaveData`, `CubeUnload`: data is always persistent.
* `CubeProcessFeeders`: rules need no feeders.
* `DimensionSortOrder`, `HierarchySortOrder`: the sort is set with the `}DimensionProperties`
  sort properties (the arguments are checked).
* `SecurityRefresh`: security applies at once.
* `SetInputCharacterSet`, `SetOutputCharacterSet`: files are UTF-8.

These compile but report a minor error when they run: `SwapAliasWithPrincipalName`.
`AssignClientPassword` changes a user's password when the procedure ends (it
needs security access, like the other client functions).

Behaviors worth knowing:
* **Minor errors.** `MinorErrorLogMax` (1000) caps the minor errors logged; past it a Metadata or
  Data procedure logs once that the limit is reached, and the run goes on. With
  `OnMinorErrorDoItemSkip = 1` a minor error in Metadata or Data skips the rest of the record.
  `PrologMinorErrorCount`, `MetadataMinorErrorCount`, `DataMinorErrorCount` and
  `EpilogMinorErrorCount` count them as they happen (an extension: the reference server does
  not know these variables).
* **`DatasourceType`** set in the Prolog decides the data source (`'NULL'` for none,
  `'CHARACTERDELIMITED'`, `'VIEW'`, `'SUBSET'`, `'ODBC'`), with the other `Datasource...`
  variables.
* **`IF(condition, then, else)`** works as a value in any expression.
* **`ViewCreate`, `SubsetCreate`, `SubsetCreateByMDX` and `HierarchySubsetCreate`** take an
  optional temporary flag. Temporary objects are removed when the run ends. One of a name that is
  taken hides what has it, which is there as it was when the run is over.
* **`SubsetCreateByMDX`** takes either a dimension name or the temporary flag as its third
  argument. Without a dimension, it uses that of the set's first member (a set without members
  then aborts the run); with one, the expression is kept as it is.
* **`Expand('%name%')`** substitutes variables, numbers formatted as `%10.3f`. An unknown
  variable aborts the run, and a lone `%` is dropped.
* **`ASCIIOutput` / `TextOutput`** write quoted fields:
  * the delimiter and quote character are `DatasourceASCIIDelimiter` and
    `DatasourceASCIIQuoteCharacter`;
  * lines end with CRLF;
  * the first write to a file in a procedure starts it afresh.
* **`CellGetN`, `CellGetS` and `ATTRS` with a bad address** log the error, return 0 or an empty
  string, and the statement goes on. Most other failing functions skip the statement.

## Data sources

| `DataSource.Type` | Records |
| --- | --- |
| `None` | No Metadata or Data pass |
| `ASCII` | Lines of a text file. Delimited (`asciiDelimiterType: Character`), or `FixedWidth` using each variable's `StartByte`/`EndByte`: bytes counted from 1, the end included, spaces kept. As in TM1, the bytes between two fields that no variable has are a column of their own, which a variable's `Position` counts. Empty lines are passed over. Quoted fields may contain the delimiter. Header lines are skipped. |
| `TM1CubeView` | The cells of a native view (`dataSourceNameForServer`: cube, `view`): every combination of the view's subsets, in cube dimension order. The variables hold the element names, then the value. Whatever the value variable's type, `NValue` holds a numeric cell's value, `SValue` a string cell's and `Value_Is_String` says which (a numeric value variable reads 0 at a string cell). |
| `TM1CubeView` (an MDX view) | The cells of the view's cellset, in cellset order (the first axis varying fastest). The variables hold the members of each cell's tuple axis by axis (columns, then rows, then the slicer), then the value. Zero and consolidated cells are included (`NON EMPTY` in the query removes empty cells); the `ViewExtract...` settings do not apply. |
| `TM1DimensionSubset` | The elements of a subset (`subset`, or all elements) |

* **File paths.** Relative file names resolve against `Processes.FileDirectory` (default: the
  data directory).
* **Numeric fields.** Numeric variables convert with `asciiDecimalSeparator` and
  `asciiThousandSeparator`. A field that does not convert is logged
  (`Cannot convert field number 2, value x to a real number.`), and the record is skipped.
* **View extraction** skips zeros and consolidations by default. Rule-derived values are
  included unless `ViewExtractSkipRuleValuesSet` says otherwise. The settings are the view's
  (a view one process prepares is read with them by another; a view made over REST has the
  defaults). A cell counts by its value: an empty or zero cell is skipped whether stored or
  calculated, and a value a rule gives is extracted whether or not TM1 would have it fed.
  With zeros and consolidations skipped the cells are found from the stored cells and from
  what the rules for leaves can give out of them, so a view of every element of a sparse
  cube is read in the time its cells take, not its combinations (a rule that gives a value
  whatever the data, `['Rate'] = N: 1;`, has its area listed, up to 20 million cells; past
  that, and with zeros or consolidations kept, the combinations are walked, up to 20
  million). With consolidations skipped, a string stored at a consolidated coordinate is
  still extracted unless `ViewExtractSkipConsolidatedStringsSet` is 1. With rule values
  skipped and consolidations kept, a consolidation is the sum of the stored cells beneath it.
* **`ViewZeroOut`** empties the stored leaf cells of the view, numbers and strings (a string
  stored at a consolidated coordinate too); cells a rule gives stay, and a consolidated
  element in the view empties nothing beneath it. `ViewDestroy` of a view that does not
  exist is not an error.
* **ODBC** (see below).

## ODBC

Processes read ODBC data sources and write through ODBC, as on the reference server:
* **Data source** `Type: "ODBC"` with `dataSourceNameForServer` (the data source name),
  `userName`, `password` and `query`; the Prolog may change them through
  `DatasourceNameForServer`, `DatasourceUsername`, `DatasourcePassword` and `DatasourceQuery`.
  Columns bind to the variables by position. Numeric columns read into string variables as
  plain numbers (`10`, `-3.25`); NULL reads as an empty string or 0; variables beyond the
  query's columns stay empty. A data source that cannot be opened, or a query that fails,
  aborts the run.
* **`ODBCOpen(source, user, password)`** and **`ODBCOpenEx(source, user, password, unicode)`**
  open a connection (an unknown source aborts the run), **`ODBCOutput(source, sql, ...)`**
  runs a statement (its arguments are joined; a failing statement aborts the run) and
  **`ODBCClose(source)`** closes it. Connections belong to the run: processes it calls with
  `ExecuteProcess` use them too, and they close when the run ends.
* SalTyDB extension: a source containing `=` is a full ODBC connection string
  (`Driver={...};...`) instead of a data source name, so no DSN needs to be defined.
* The data source password never shows in REST responses: it reads as `********` (or `""`
  when empty), and writing `********` back keeps the stored password. The reference server
  shows an encrypted form instead.

The ODBC driver manager (`odbc32.dll` on Windows, unixODBC's `libodbc.so.2` on Linux) is loaded
when a process first uses ODBC; without one, ODBC calls fail and SalTyDB otherwise works as
usual. On Linux, install `unixodbc` and the drivers you need.

> The reference server runs ODBC through a proxy process that hangs when a connection is
> opened again after `ODBCClose` (or by a later request); SalTyDB has no such limit.

## Execution, statuses and error logs

| Status (`ProcessExecuteStatusCode`) | When | `ExecuteProcess` returns |
| --- | --- | --- |
| `CompletedSuccessfully` | No errors (`ProcessBreak` included) | 0 (8 after `ProcessBreak`) |
| `CompletedWithMessages` | `ItemReject` was called | 5 |
| `HasMinorErrors` | A statement failed (and was skipped) | 7 |
| `QuitCalled` | `ProcessQuit` | 9 |
| `Aborted` | `ProcessError`, a compile error, a serious error | 11 |
| `RollbackCalled` | `ProcessRollback` | 20 |

* **Minor errors** (an element that does not exist, a write to a consolidation, an undefined
  number, text read with `CellGetN` or a number with `CellGetS`, an attribute read as the other
  type): the failing statement is skipped whole (an assignment leaves its variable as it was), the
  error is logged, and the procedure continues. `ATTRS` alone reads as an empty text there, and
  the statement goes on.
* **Serious errors** abort the run:
  * a cube that does not exist in a cell function;
  * a wrong number of elements;
  * creating what is there (a cube, dimension, hierarchy, subset or view; not an attribute, which
    stays as it is), or what cannot be (a cube of one dimension, an unknown element or attribute
    type, a view's query that does not parse);
  * changing or reading a subset or view that is not there, or an element or place of a subset
    that is not there; a dimension or hierarchy that is not there in a function that changes it;
  * destroying a dimension that is used (what is not there is destroyed without an error);
  * a value of the wrong type for a called process's parameter;
  * calling a process that does not exist;
  * passing a parameter the called process does not have;
  * an unknown variable in `Expand`.
* **Flow control:**
  * `ItemReject` logs its message and moves to the next record (in the Prolog and Epilog, it
    ends the procedure).
  * `ItemSkip` moves on silently.
  * `ProcessBreak` stops the data passes and runs the Epilog.
  * `ProcessQuit` stops at once, without the Epilog.
* **The error log** of a run (`ErrorLogFiles('ProcessError_<time>_<n>_<process>.log')/Content`)
  lists one line per error, as the reference server writes them:
  * `Error: Prolog procedure line (3): <message>`;
  * in the data passes, prefixed with the record's fields and `Data Source line (n)`.
* **Log retention.** The database keeps the last `Processes.MaxErrorLogs` logs in memory.

## Commit and rollback

A run is one transaction. It locks only the cubes it writes (from its first write to each until
it ends): other writers of those cubes wait, while readers, writers of other cubes and model
changes go on. `CellIncrementN` takes no lock: the increment is added to the cell as it is when
the run commits, so concurrent increments (from any node of a cluster) are never lost. It sees its own
changes (cell writes, consolidations and rules over them included), and commits them as one log
record. Readers see nothing of it before it commits.

When other model changes were committed while the run went on, its changes are staged again on
the model as it is at its commit, and each cell it wrote (and each write into a sandbox, annotation
and spreading hold) goes to the element it named, by name: an element the run added stays the run's
even where another writer added one to the same dimension meanwhile. Cells of an element another
writer deleted meanwhile go to the element of that name and type the model has at the commit, if
it has one (the element was deleted and added again meanwhile); where it has none they are left
out, as the delete would have purged them had the run committed first, and the run's other changes
commit (an element of that name added after the commit starts empty). A run that only wrote into
sandboxes commits the same way. A model change of the run that conflicts with one committed
meanwhile (the same element added by both, say) fails the commit by name, and nothing of the run is
committed.

The subset and view functions change only what they set, as the object is at the commit, so what
other writers changed meanwhile stays: `SubsetElementInsert` puts its element in at its place in
the list as it is then (a place past the end: the end), `SubsetElementDelete` takes out the
listing at its place (where the list has changed, the listing of that element nearest it; none
left: nothing), `SubsetDeleteAllElements` empties the list, `SubsetIsAllSet` set lists every
element the hierarchy has then, `SubsetIsAllSet` cleared and an empty `SubsetMDXSet` leave a list
as it is, and the view functions set only the part they name (an axis function names only the
dimension it moves: it is taken off its axis and put at its place on the other, whose other
entries stay as they are then). A subset made dynamic, or a dynamic one made a list, is made again
whole. `ViewCreate` and `ViewCreateByMDX` create: a view of the name made meanwhile by another
writer fails the commit, as one there when the function runs is refused (a temporary view takes
the place of the one it hides).

On a cluster the run ends as on one node. Its model changes, writes of attribute and control
cubes, writes into sandboxes, annotations and holds go to the catalog as one entry, in the order
the run made them, each write with the names of the elements it named; the catalog stages them on
its model as it is and follows each write to its elements by name where it stands among the rest,
as one node does (the catalog gives an element the run added its id as it commits). Its cell writes
of data cubes go to their shards by element names, each with the type and hierarchy it had where
the run wrote it, resolved where the catalog's entry leaves the model: cells of an element that no
longer stands so (another writer made the leaf a consolidation, or deleted it and added it again
as a string), of an element the run itself deleted later (added again or not), or of a cube it
deleted later, are left out and the rest commits, as on one node (each cell by the ids it was
written with, so two consolidations of one name in two hierarchies stay two cells). A run with no
model changes of its own resolves its cells on the model of the node it ran on: if that node has
not yet applied another node's model change and the shard refuses a cell that no longer takes the
value, the node catches its catalog up and resolves the run's cells again on it, once, so that
cell is left out and the rest commits, as on one node (refused again, the run fails whole,
nothing of it committed). A run whose operations cannot be
staged again on the model it began on commits nothing and says its cell addresses could not be
followed, as one node does when the model changed meanwhile.

| How the run ends | Its changes |
| --- | --- |
| Normally, with messages or minor errors | Committed |
| `ProcessQuit` | Committed |
| `ProcessBreak` | Committed (after the Epilog) |
| `ProcessError` (in any procedure, the Epilog included) | Rolled back |
| A serious error | Rolled back |
| `ProcessRollback` | Rolled back |

Processes called with `ExecuteProcess` run inside the caller's transaction. A called process
is compiled the first time a run calls it, so calling one per record costs its statements
only (6.5 µs for a process of 20 lines).

| A called process ends with | Effect |
| --- | --- |
| Success, messages, minor errors, `ProcessQuit`, `ProcessBreak` | Its changes stay; the caller continues with its exit code (and logs one line for 5, 7 and 9) |
| `ProcessError`, a serious error or `ProcessRollback` | **Its changes stay too** (a called process cannot roll back the shared transaction). The caller gets 11 or 20, logs `Errors occurred during execution of process "..."` and continues. |
| (the caller then aborts or rolls back) | Everything, the called processes' changes included, is rolled back |

Dimension changes made with the non-direct functions (`DimensionElementInsert`, ...) only work in
the Prolog and Metadata procedures:
* **Timing.** They apply when the procedure ends. Until then element functions (`DIMIX`, ...)
  see them, but cell functions do not.
* **Data.** They are errors (minor): use the `...Direct` variants to change dimensions while
  loading data. The reference server ignores additions here silently.
* **Epilog.** Additions are ignored and removals are errors, as on the reference server.
* **`...Direct` variants** apply at once, anywhere.

`AddClient`, `AddGroup`, `DeleteClient` and `DeleteGroup` also apply when the procedure ends.

The Metadata procedure is for dimension changes only: cell writes there (`CellPutN`, `CellPutS`,
`CellIncrementN`, `CubeClearData`, `ViewZeroOut`) are errors (minor). The reference server ignores
them silently.

On a cluster, a run that changes the model and writes cells, or writes cubes of several shards,
commits atomically with two-phase commit
([storage-and-recovery.md](storage-and-recovery.md#two-phase-commit-clusters)), including cells
written to cubes the run creates.

## Extensions

Functions TM1 does not have. A process using them does not run on TM1.

### Moving a slice of a cube: `CubeSliceCopy`

Rolling data forward (last year's actuals into this year's budget, one version into another)
is commonly done on TM1 with two processes: one exports the slice to a file, the other reads the
file back and writes each record to the other elements. That avoids one long transaction that
locks the cube, at the price of a file and of a cell written at a time. `CubeSliceCopy` does the
whole movement in the engine:

```text
n = CubeSliceCopy('Plan', 'Plan', 'Clear, Factor=1.03',
                  'Year', '2026', '2027',
                  'Version', 'Actual', 'Budget');
```

`CubeSliceCopy(source, target, options, dimension, from, to [, dimension, from, to ...])` returns
the number of cells written.

* **The slice** is every stored cell (numbers and text) of the source cube whose element in each
  dimension named is one of its `from` elements; the other dimensions are taken whole. Each cell
  goes to the same cell of the target cube with `from` replaced by `to`. A dimension may be named
  several times, to move several elements at once (`'Year', '2025', '2026', 'Year', '2026', '2027'`):
  the source is read as it stood when the copy started, so 2027 takes what 2026 held before.
* **The cubes** have the same dimensions in the same order (the same cube, usually). `from` and
  `to` are leaves of one type.
* **Options**, in one text, separated by commas or spaces: `Clear` empties the cells copied to
  first (every stored cell at the `to` elements), so the target holds the slice and nothing else;
  `Add` adds numbers to what the target holds (several elements may then go to one);
  `Factor=n` multiplies the numbers.
* **Commits.** The function first commits what the run has written so far (as `ProcessCommit`
  does), then writes 100,000 cells at a time and commits each lot. No cube is locked for longer
  than a lot takes, readers and other writers go on between lots, and memory holds one lot, not
  the slice. What was copied stays if the copy fails later or the run rolls back: a failed copy
  is a minor error that says how many cells were written.
* **Not copied:** values a rule gives in the source (only what is stored), and cells of the
  target that a rule gives. Consolidations follow from the leaves.
* It works on the base data (not while the run works in a sandbox) and not in the Metadata
  procedure. On a cluster it runs on the node that leads the cubes' shards.

### Committing during a run: `ProcessCommit`

`ProcessCommit;` commits everything the run has changed so far and the run goes on in a new
transaction: the cubes it had written are free for other writers and readers see the changes.
What was committed stays whatever happens after (`ProcessError`, `ProcessRollback` and a serious
error undo only what came after the last commit). A long load can call it every so many records
to keep its transaction, and the time other writers of its cubes wait, small.

* **`Synchronized` locks are kept.** A name, or a cube locked by its name, stays the run's until
  the run ends, through every commit and without a gap: processes that take turns under such a
  lock still do when one of them commits in its middle.
* **Temporary views and subsets** live to the end of the run as always. Once a run has committed
  they are in the database until then (other users can see them), and they are removed when it
  ends, also when it ends by rolling back.
* A process called with `ExecuteProcess` shares its caller's transaction: a commit there commits
  what the caller wrote too.

### Processes side by side: `AsyncExecuteProcess` and `JoinAsyncExecuteProcess`

```text
tokens = ArrayCreateN();
ArrayPushN(tokens, AsyncExecuteProcess('Load.Region', 'pRegion', 'North'));
ArrayPushN(tokens, AsyncExecuteProcess('Load.Region', 'pRegion', 'South'));
IF(JoinAsyncExecuteProcess(tokens, 600) = 0);
  ItemReject('the loads did not end within ten minutes');
ENDIF;
IF(AsyncExecuteProcessResult(ArrayGetN(tokens, 1)) <> 0);
  ...
```

* `AsyncExecuteProcess(name, parameter, value, ...)` starts the process on a thread and in a
  transaction of its own, as `RunProcess` does, and returns a token (a number) at once. A process
  or parameter that is not there, or a value of the wrong type, aborts the caller as with
  `ExecuteProcess`. At most four processes per core (16 at least) run this way at once; one more
  is a minor error.
* `JoinAsyncExecuteProcess(tokens [, seconds])` waits until every process whose token is in the
  array `tokens` has ended: 1. With `seconds`, it waits that long at most and returns 0 when some
  are still running (they go on running, and can be waited for again); without, it waits for as
  long as it takes. Cancelling the run ends the wait.
* `AsyncExecuteProcessResult(token)` is what the process ended with, as `ExecuteProcess` returns
  it (0, 5, 7, 8, 9, 11 or 20), or -1 while it runs.
* **Locks.** Each process commits by itself and locks the cubes it writes; the caller's own
  uncommitted writes lock theirs, and its `Synchronized` locks are its own.
  * **A caller cannot wait for a process that waits for the caller.** When a process started
    this way wants a cube the caller has written, or a name or cube the caller holds with
    `Synchronized`, and the caller waits for it with `JoinAsyncExecuteProcess`, neither could
    ever go on. This is found at once, not after `LockWaitSeconds`: usually the caller aborts
    (a serious error naming the process; its changes since its last commit are rolled back and
    the process then goes on), otherwise the process gets the error of a deadlock on the lock it
    asked for. Call `ProcessCommit` before waiting for processes that write the cubes the caller
    wrote, and do not take in the caller a `Synchronized` lock the processes take.
  * Processes started side by side that take the same `Synchronized` lock take turns. Two that
    take two locks in opposite order deadlock each other: one of them gets a minor error at
    once and goes on, as any two transactions would.
  * Without `JoinAsyncExecuteProcess`, a process that wants what the caller holds simply waits
    until the caller ends (`LockWaitSeconds` at most).
* **Tokens and arrays are the run's own.** A process started this way is another run: a token or
  an array handle passed to it as a parameter names nothing there (a minor error).
* Processes still running when the caller ends go on by themselves. What they changed is not
  undone when the caller rolls back.

### Arrays

An array is a list of numbers or of texts, made by a function that returns its handle (a
number). Places count from 1. An array lives until the run ends and belongs to the run: a
process called with `ExecuteProcess` works on the same array when it is given the handle as a
numeric parameter (a process started with `AsyncExecuteProcess` or `RunProcess` is another run).
Numbers are the language's numbers (64-bit floating point, exact for integers up to 2^53): there
is no separate integer array.

| Function | Does |
| --- | --- |
| `ArrayCreateN([size])`, `ArrayCreateS([size])` | A new array of numbers (zeros) or texts (empty), of `size` values (none without) |
| `ArrayPushN(array, number)`, `ArrayPushS(array, text)` | Adds a value at the end |
| `ArrayGetN(array, place)`, `ArrayGetS(array, place)` | The value at a place |
| `ArraySetN(array, place, number)`, `ArraySetS(array, place, text)` | Replaces the value at a place |
| `ArraySize(array)` | The number of values |
| `ArraySort(array [, descending])` | Sorts it: numbers by value, texts whatever their case |
| `ArrayFindN(array, number)`, `ArrayFindS(array, text)` | The first place holding the value (texts whatever their case), 0 if none |
| `ArraySum(array)` | The sum of an array of numbers |
| `ArraySplit(text, delimiter)` | A new array of the texts between the delimiters |
| `ArrayJoin(array, delimiter)` | The values as one text |
| `ArrayClear(array)`, `ArrayDestroy(array)` | Empties it; lets it go |

A place that is not there, an array that is not there and a value of the other kind (a text
pushed to an array of numbers) are minor errors. An array holds 50 million values at most.

## Chores

A chore runs a list of processes (each with parameter values) in order, on demand
(`Chores('c')/tm1.Execute`) or on a schedule.

```http
POST /api/v1/Chores
{ "Name": "Nightly", "StartTime": "2026-01-01T02:00:00Z", "Frequency": "P1DT00H00M00S", "Active": true,
  "ExecutionMode": "SingleCommit",
  "Tasks": [{ "Step": 0, "Process@odata.bind": "Processes('Load.Sales')", "Parameters": [{ "Name": "pYear", "Value": "2026" }] },
            { "Step": 1, "Process@odata.bind": "Processes('Rebuild.Totals')", "Parameters": [] }] }
```

* **Scheduling.** An active chore runs at `StartTime`, then every `Frequency` (an ISO 8601
  duration).
  * A start time in the past means the next multiple of the frequency.
  * Missed runs are skipped.
  * `Frequency` zero means a single run.
  * On a cluster, only the catalog node schedules.
* **Tasks run in order, every one of them, whatever the earlier ones did:**
  * each task commits when it ends;
  * a task's `ProcessError` (or other abort) keeps its changes;
  * only `ProcessRollback` undoes the task's changes.
* **Commit mode.** `SingleCommit` and `MultipleCommit` behave alike here (they differ in TM1 only
  in when other users see the changes).
* **Result.** `tm1.Execute` returns `204`, or `500` ("Chore execution finished with errors.")
  when a task ended with minor errors, messages, an abort or a rollback.
* **Tasks:**
  * steps are numbered 0, 1, ... in the order given;
  * a task parameter must be a parameter of its process;
  * PATCHing `Tasks` appends tasks, to the tasks the chore has when the change lands (on a
    cluster, tasks and settings changed at once through other nodes stay; a PATCH changes only
    the settings it gives).
* **Process deletion.** A process that a chore uses cannot be deleted (`400`, code 70).

## Debugging

`Processes('p')/tm1.Debug` starts a run that pauses before its first statement and returns a
debugging context (`ProcessDebugContexts('id')`):

| Action on the context | Effect |
| --- | --- |
| `tm1.StepOver` | Runs the current statement (called processes included) and pauses before the next one |
| `tm1.StepIn` | Like `StepOver`, but pauses inside a process the statement calls |
| `tm1.StepOut` | Runs until the current process returns to its caller (or ends) |
| `tm1.Continue` | Runs until a breakpoint or the end |

* **Breakpoints.** `POST .../Breakpoints` adds a line breakpoint
  (`ProcessDebugContextLineBreakpoint`: `ProcessName`, `Procedure`, `LineNumber`, paused before
  the statement on that line) or a data breakpoint (`ProcessDebugContextDataBreakpoint`:
  `VariableName`, paused after it is assigned).
  * `HitMode` `BreakEqual` / `BreakGreaterOrEqual` with `HitCount` pause on the nth hit.
  * `Expression` conditions are not evaluated yet.
* **Inspecting a pause.** `$expand=CallStack($expand=Variables,Process)` shows the frames,
  innermost first, with their procedure, line, record number and variables; `CurrentBreakpoint`
  is the breakpoint that paused the run.
* **The end.** When the run completes, `Status` is `Complete` and `Result` holds its status. The
  run commits or rolls back as usual.
* **Idle sessions.** A paused run keeps the cubes it wrote locked. A session left paused longer
  than `Processes.DebugTimeoutSeconds` (default 600) is aborted and rolled back.
* **Retention.** Contexts cannot be deleted; the database keeps the last 100.

## Cancelling

Every running request and scheduled chore run is listed in `GET Threads`.
`Threads('id')/tm1.CancelOperation` stops it:
* A cancelled process run rolls back, and its request fails with `500`, code 174.
* A cancelled chore stops before its next task.
* Long MDX queries and consolidations stop too.

Processes, chores and debugging require administrator rights. Inside a run,
cell and element security is not checked.
