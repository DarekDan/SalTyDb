# Rules

Cube rules use the TM1 rule language and are **feeder-less**: consolidations always include
rule-calculated leaves, without feeder statements. Feeder sections in existing rule files are
accepted and ignored, so TM1 rules port unchanged.

```text
SKIPCHECK;                                     # accepted, not needed
UNDEFVALS;                                     # a zero a rule gives is a value (REST: 0, not null)
['Revenue'] = N: ['Units'] * ['Price'];
['Cost'] = N: IF(['Units'] > 20, STET, ['Units'] * 2);
['MarginPct'] = ['Margin'] \ ['Revenue'] * 100;  # every numeric level
['Americas', 'Units'] = C: 999;
['Bonus'] = N: ['Revenue'] * DB('Rates', !Region, 'Rate');
['Note'] = S: 'R=' | !Region | ' ' | ATTRS('Region', !Region, 'Currency');
FEEDERS;                                       # everything after this is ignored
['Units'] => ['Revenue'];
```

## Managing rules

| Request | Description |
| --- | --- |
| `GET Cubes('c')?$select=Rules` | Rule text (`null` without rules) |
| `PATCH Cubes('c')` `{"Rules": "..."}` | Sets the rules; `{"Rules": null}` removes them |
| `POST Cubes('c')/tm1.CheckRules` | Compile errors: `[{"LineNumber", "Message"}]`, empty when valid |

As in TM1, rules that do not compile are stored but inactive (cells read as if there were no
rules); `tm1.CheckRules` reports why. Rules are part of the catalog: they are logged,
checkpointed and replicated like other model changes.

## Semantics

* The **first** statement whose area holds the cell **and whose qualifier admits the cell's kind**
  decides. A statement for another kind of cell (an `N:` statement for a consolidated cell, a `C:`
  one for a leaf) is passed over and the next is tried: `['A'] = N: 1; ['A'] = C: 5;` gives 5 at
  every consolidation and `['C'] = C: 9; ['C'] = N: 4;` gives 4 at the leaves. This is the
  reference server with its `AllowSeparateNandCRules` setting on, and the only way here (a
  [deliberate deviation](tm1-compatibility.md#deliberate-deviations) from its default, where the
  first statement whose area holds the cell decides whatever its qualifier).
  Numbers and text are kept apart likewise: an `N:` or `C:` statement does not hold a string cell
  (the `S:` statement after it gives the text) and an `S:` statement does not hold a number, as
  in the reference server.
  Level-dependent rules are written as one unqualified statement with `ELLEV`.
  Areas list element names (`'e'` or `'Dim':'e'`, sets `{'a','b'}`); unlisted dimensions match
  any element. Area elements match exactly (an `N:` rule naming a consolidated element does not
  apply to its leaves).
* Qualifiers: `N:` leaf numeric cells, `C:` consolidated numeric cells, `S:` string cells (at
  every level), none: numeric cells at every level.
  One statement may give both a formula for leaves and one for consolidated cells, in that order:
  `['Ratio'] = N: ['Units'] \ 4; C: ['Revenue'] \ ['Units'];`. Each kind of cell takes its own
  formula; after `CONTINUE` in it, the statements that follow are tried (the other formula is
  passed over). `C:` before `N:` is a syntax error, as in TM1.
* **Error cells.** Arithmetic is plain IEEE double arithmetic, as on the reference server: a
  non-zero value over zero (`/`), `SQRT` of a negative, `LN`/`LOG` of zero or a negative, an
  overflowing power, `MOD(a, 0)` with a non-zero `a`, and a `NUMBR` of text that is not one number
  (`'3 -8'`, `'1.2.3'`) give an infinite or NaN value: an **error cell**, shown empty, that poisons
  every consolidation holding it (the total shows empty too) and every rule reading it;
  comparisons see it as the infinity it is and `ISUND` is 1 for it. `\` gives 0 over zero, an
  unknown element, cube or attribute reads as 0, and `NUMBR` of text without a number is 0. A
  product with a factor of 0 is 0, an error cell for the other factor included, and the factor
  after a 0 is not worked out (`['Energy'] * DB('Rates', ...)` looks up no rate where there is no
  energy). Zero over zero is 0 here (the reference gives an error cell, but only where its feeders reach, which
  a zero numerator does not), so sparsity stays exact.
* **Circular references** (a cell whose rule leads back to the cell itself) are error cells as
  well, as on the reference server: the read succeeds and the cells of the cycle, and every total
  holding them, show empty. Leaf cycles are found on the evaluation stack; cycles through
  consolidations run out of depth (5,000 nested evaluations) and give the same.
* `STET` falls back to the stored (or consolidated) value; the cell is then not rule-derived.
  `CONTINUE` tries the next statement whose area holds the cell (under the same qualifier test);
  past the last one a leaf is its stored value and a consolidated cell the sum of its leaves,
  with whatever rules give them. Both are control flow, as in TM1: reached
  anywhere in an expression (inside a `DB()` argument, an operand, a function argument), they
  end the whole statement.
* Consolidated cells sum their leaves, rule-calculated leaves included (`C:` rules on
  intermediate consolidations do not change higher consolidations, as in TM1).
* `\` yields 0 over zero; `/` gives an error cell for a non-zero value over zero and 0 for zero
  over zero (see above). Numbers never compare equal to strings.
* Place 0 names nothing: `DIMNM(d, 0)`, `ELPAR(d, e, 0)`, `ELCOMP(d, e, 0)` and `TABDIM(c, 0)` are
  the empty text, as a place past the end is, so "the period before" written
  `DIMNM(d, DIMIX(d, !d) - 1)` reads nothing at the first period.
* `DB` at an element that does not exist reads as empty: 0 for a numeric cell, the empty text
  for a text cell (the last argument names a text element).
* A cell reference that names two elements of one dimension (`['Units', 'UK', 'France']`) reads
  the last of them, as in TM1; an area that does is refused.
* Cells calculated by a rule cannot be written (code `147`; string rule cells code `285`).
  Cells where the rule yields `STET` can.
* Cellsets report `RuleDerived: true` and `Updateable: 268435716` for rule cells.

Operators: `+ - * / \ ^` (in a row to the left: `2 ^ 3 ^ 2` is 64), `|` (concatenation), comparisons `= <> < > <= >=` and string forms
`@= @<> @< @> @<= @>=`, logic `&` (and), `%` (or), `~` (not). Functions: `IF`, `DB`, `ATTRS`,
`ATTRN`, `ELLEV`, `ELPAR`, `ELPARN`, `ELCOMP`, `ELCOMPN`, `ELISANC`, `ELISPAR`, `ELISCOMP`,
`ELWEIGHT`, `DIMIX`, `DIMNM`, `DIMSIZ`, `DTYPE`, `ISLEAF`, `ABS`, `ROUND`, `ROUNDP`, `INT`,
`MOD`, `SQRT`, `LN`, `EXP`, `LOG`, `MIN`, `MAX`, `SIGN`, `STR`, `NUMBR`, `SUBST`, `SCAN`,
`LONG`, `TRIM`, `UPPER`, `LOWER`, `CAPIT`, `CHAR`, `CODE`, `FILL`, `DELET`, `INSRT`,
`CONSOLIDATECHILDREN`, `CONSOLIDATEDAVG`, `CONSOLIDATEDCOUNT`, `CONSOLIDATEDMIN`,
`CONSOLIDATEDMAX`, `CONSOLIDATEDCOUNTUNIQUE`, `TABDIM`, `DNEXT`, `DNLEV`, `SIN`, `COS`, `TAN`,
`ASIN`, `ACOS`, `ATAN` (radians), `FV`, `PV`, `PAYMT` (a rate of 0 is an error cell, as on the
reference server), `CODEW`, `CHARW`, and the date functions `DAYNO`, `DATE`, `DATES`, `DAY`,
`MONTH`, `YEAR`, `TIMST`, `TIMVL`, `NOW`, `TODAY`, `TIME` (serial dates count days from
1960-01-01; the clock is UTC). `SUBSIZ`, `SUBNM`, `ATTRSL` and `ATTRNL` are not rule functions on
the reference server either (it rejects them in rules). `!Dim` is the current element's name (dimension
names may contain spaces: `!Company Code`; in a statement wrapped across lines the name may
follow the `!` on the next line). A function with too few or too many arguments, or with text for
a number (or a number for text) as one, does not compile; nor does an operator given text where
it takes a number (`'a' + 1`, `!Month = 'Jan'`: text is compared with `@=`) or a number where it
takes text (`'a' | 1`, `1 @= 'x'`).

TM1 compatibility details (checked against the reference server):

* **`NUMBR`** ignores characters that cannot be part of a number: `'Q4'` → 4, `'$5'` → 5,
  `'3 4'` → 34, `'1e3'` → 1000, `'abc'` → 0.
* **Hierarchies:** `'Hierarchy:Element'` names an element of an alternate hierarchy, and in an
  area or a reference so does `'Dimension':'Hierarchy':'Element'`. A name alone is the default
  hierarchy's, else a leaf of another, else the one consolidation of the others with that name.
  * At a total, a reference to an element of another hierarchy (`['All']` at a total of an
    alternate hierarchy) is the cell of the leaves under both. `DB` puts its elements in the
    place of the cell's. A leaf cell's reference always does.
  * Element functions accept `'Dimension:Hierarchy'` as their dimension argument (`'Dimension:'`
    names none). `ElementLevel`, `ElementComponent`, `ElementComponentCount`, `ElementParent`,
    `ElementParentCount`, `ElementIndex`, `ElementName`, `ElementNext`, `ElementFirst`,
    `ElementType`, `ElementCount`, `ElementIsAncestor`, `ElementIsParent`, `ElementIsComponent`,
    `ElementWeight`, `ElementAttrN`, `ElementAttrS` and `LevelCount` take the hierarchy as their
    second argument.
  * In a `Consolidated...` function `!Dim` is the cell's own element, of whichever hierarchy.
* **`DB()` of a cube that does not exist** compiles and reads as empty until the cube is made
  (the rules are compiled again then, and read it). A number read by one where
  a text is asked for (joined to a text, or all an `S:` statement says) is an empty text, as on the reference server: `STR(DB(...), 10, 2)` gives its digits.
* **`ISUND(UNDEF)`** is 1; `UNDEF` itself is 0 (see [error cells](tm1-compatibility.md#deliberate-deviations)).
* **`ConsolidateChildren('dim', ...)`** sums the immediate children along the first listed
  dimension whose current element is consolidated. The children are read with rules, so
  further dimensions consolidate the same way.
* **`ConsolidatedAvg(flag, 'cube', e1, e2, ...)`** (an empty cube name: the rules' own cube), **`ConsolidatedCount`**, **`ConsolidatedMin`**
  and **`ConsolidatedMax`** work over the leaf cells under the cell the elements name: its
  stored and rule-calculated leaves. The flag adds up: `1` weights each value as the
  consolidation would (a child with weight -1 counts negative), `2` leaves the empty cells out
  (otherwise they count as zeros: an average divides by all leaf cells, a count is their
  number, a minimum or maximum includes 0 when a cell is empty). A leaf under the cell with weight
  0 is not counted, as in the reference server. A figure is kept until the cells it reads, what
  their rules read or the dimensions change, so a figure repeated on every row of a grid is
  worked out once. **`ConsolidatedCountUnique(flag,
  'dim', 'cube', e1, ...)`** counts the elements of one of the cube's dimensions that have a
  non-empty leaf cell there (without `2` in the flag: all its leaves under the cell, those of
  weight 0 too, and none where the element is itself a leaf). They are meant for
  `C:` statements, as in `['Average score'] = C: ConsolidatedAvg(2, 'Survey', !Shop, 'Score');`.
  Only the cells that can be non-zero are visited, so the cost follows the data, not the size
  of the consolidation.
* **Areas:** dimension qualifiers may be unquoted (`Dim:'e'`).
* **Rule files:** `.RUX` files may start with their `FORMAT==100` header line.

## How consolidation works without feeders

Each leaf statement is analysed for where it can be non-zero:

| Expression | Non-zero where |
| --- | --- |
| `['a'] * ['b']` | both factors are non-zero (the most selective one is used) |
| `['a'] + ['b']` | either side is non-zero |
| `IF(c, x, y)` | `c` can be true and `x` is non-zero, or `c` can be false and `y` is non-zero (`IF(['Units'] = 0, 0, y)`: where `Units` and `y` are) |
| a comparison or logic used as a value (`['x'] > 1`, `~(c)`) | where the condition can hold |
| an expression that reads dimension elements only (`ATTRN(...)`, `DIMIX(...) * 2`) | where it evaluates to non-zero, checked over the combinations of the dimensions it reads |
| `['a'] / ['b']`, `MOD(['a'], ['b'])` | `a` is non-zero (a non-zero `a` over 0 is an error cell; 0 over 0 is 0 here) |
| `['a'] \ ['b']` | both are non-zero (`\` gives 0 over zero) |
| `ABS(['a'])`, `ROUND(['a'])`, `SQRT(['a'])`, `['a'] ^ k` (k > 0) | `a` is non-zero |
| `MIN(['a'], ['b'])`, `MAX(['a'], ['b'])` | either is non-zero |
| `DB('C', !Dim, 'e', <expression>)` | the referenced cells of `C` are non-zero (a consolidated element stands for its leaves). An argument computed from one dimension, such as `DIMNM('Period', DIMIX('Period', !Period) - 1)` or `ATTRS('Product', !Product, 'Group')`, is evaluated per element of that dimension and followed exactly; other computed arguments leave their position open |
| `STET` | the cell is stored |
| `CONTINUE` | nowhere: later statements and stored values are accounted for separately |
| constants, other functions | anywhere in the area |

Conditions narrow statements:

* A comparison of `x` with a constant that fails at `x = 0` (`x = k` with k ≠ 0, `x <> 0`, `x > k`
  with k ≥ 0, `x >= k` with k > 0, `x < k` with k ≤ 0, ...) restricts a statement to where `x` is
  non-zero. `a & b` restricts to both parts, `a % b` to either, `~c` to where `c` can be false; a
  plain value used as a condition is true where it is non-zero.
* A condition that depends on dimension elements only (attributes, structure, literals), such as
  `ELISANC('Version', 'Live', !Version) = 1` or `ELPAR('Period', !Period, 1) @= ATTRS(...)`, is
  evaluated over the combinations of the dimensions it reads. It then filters, or generates, the
  candidate cells. When the cells a source leads to leave one of the condition's dimensions open
  (`IF(ATTRS('Cost Center', !Cost Center, 'Entity') @= !Entity, DB('Payroll', ..., !Cost Center,
  ...), 0)` names no entity), the condition picks that dimension's elements per source cell as
  the candidates are listed, so they are not listed for every entity first; an `@=` against
  `!Dim` looks its element up by name.
* Of the factors of a product (or the parts of `a & b`), the one estimated to give the fewest
  cells is listed first. Each part is first listed only up to 65,536 cells, so a part that would
  give millions is passed over while another gives a few (the parts after the first, when they
  read stored cells no rule adds to, are counted up to that limit instead of listed); when the
  first part listed gives more than 16,384 cells, the next is listed too and the two
  intersected. Not when 64 of the cells listed, looked up in the next part, are mostly there
  (`['Units'] * ['Price']`, or a rate every product has: the intersection would remove little
  and list as much again); a part read from the same cube at a total
  (`DB('Sales', 'All Entities', !Product, !Period, 'Cost')`) is applied to the cells listed by
  the positions it keeps, without spreading its totals over every entity first.

Sources are followed recursively through other rules (same cube and `DB` cubes):
* A rule that reads its own cube can lead back to a set already being computed. That set is then
  a fixpoint, computed repeatedly from an empty start until it stops growing (a balance rolled
  forward adds a period per round); one that has not converged after 5 seconds is treated as
  unbounded. A computed `DB` argument that leads back to the set being computed with only its
  own position shifted (last period's closing balance) is left open, so the fixpoint is over all
  periods at once.
* Stored cells are found by scanning the store over the region asked for.

Consolidations that need no leaves are answered in closed form:

* Cells no leaf statement applies to are sums of stored cells.
* A statement that is a sum of terms, each a constant times at most one `[...]` reference
  (`['Rev'] - ['Cost'] / 2 + 1`, or a `DB` on the same cube with `!dim` in every other position), is
  the same combination of the consolidations of the cells it reads. A constant counts once per
  leaf, so `['Flat'] = N: 3;` consolidates to 3 times the number of leaves, however many.
* Terms may carry a factor that reads dimension elements only (`['Units'] * ATTRN('Product',
  !Product, 'Weight')`, `IF(ELLEV('Period', !Period) = 0, ['Units'], 0)`): the factor is evaluated
  per element of the dimensions it reads (up to 256 combinations with a reference, 65,536
  without), and each reads one consolidation.
* A product of such factors over separate dimensions (`ATTRN('Partner', !Partner, 'Disc') *
  IF(ELISANC('Item', 'Family 3', !Item) = 1, 0.5, 1)`) is summed factor by factor, so the
  limit is per factor, not per combination of their dimensions.
* A `DB` reference to another cube whose arguments are this cube's own dimensions (`!dim`, the
  same dimension there) or fixed elements (`DB('Price Book', !Scenario, !Tick, !Item, 'Price')` in a
  sales cube) is the other cube's consolidation at the same totals, times the weights of the
  dimensions it does not pass: a price copied onto every unit and partner sums without visiting
  its billions of leaves.
* `IF(c, a, b)` with `b` of one of these forms and `c` able to hold only on cells that can be
  listed (an override where one is entered, else a rate): the closed form of `b` over every leaf,
  plus, at each listed cell, the statement's value less `b` there. Used only where the
  statement's own non-zero cells cannot be listed.
* A consolidation whose leaves fall under different statements is split along the dimension
  that separates them (into at most 64 cells), and each part is answered on its own.
* A consolidation that is also consolidated in another dimension, where one of its elements has
  at most 16 leaves (a variance of two scenarios, a blend, a currency group), is the weighted
  sum of the consolidations at those leaves, worked out together and kept for later reads,
  unless a statement gives one of those cells (a `C:` price at a scenario: its value is not a
  sum of leaves), and only where those cells are wanted anyway: asked for in the same request,
  already kept, or shared with another such consolidation. Rollups of the same few scenarios
  then share their leaves instead of each visiting them; a variance read alone is summed from
  its leaves.

Any other consolidation evaluates only the leaves that can be non-zero: stored cells plus the
candidates of each leaf statement. Statements of unknown sparsity are evaluated over every leaf
of their area within the consolidation: areas up to 262,144 cells are listed with the other
candidates, larger ones are walked block by block without being listed, for as long as a time
budget of 10 seconds per consolidation lasts; past it the read fails with an error naming the
statement and its area (never a wrong total). Stored cells are found by a scan of the region;
when scans of one shape keep coming with only some positions pinned to one element, positions
the cube's keys sort by last (one per period and entity of a cube whose keys lead with its
measure), the shape is scanned once with those positions open and the rest are lookups until
the cube is written. Leaves are visited in the store's order;
arithmetic, conditions and numeric functions over `[...]` references are evaluated against one
view of the cells, on up to 4 threads for large sets.

Two shortcuts keep the candidates from being listed more than needed:

* A condition over dimension elements (`IF(NUMBR(!Year) = ATTRN('Version', !Version, 'Forecast
  Year') & ..., DB(...), STET)`) is asked first for the elements of the region, when its
  dimensions hold at most 256 combinations there. Where it holds for none, nothing the `DB`
  reads is listed; where it holds for some, only the cells under those.
* The candidates of a region inside one whose candidates are kept (a year of a total over the
  years, a product group of all products) are taken from the kept set instead of being listed
  from the sources again. The 64 most recent sets that took 2 ms or more to list are kept for
  this, for as long as the cache holds them. A region smaller than a 64th of the kept one only
  takes a set small enough to go through in a fraction of a millisecond; it is listed directly
  otherwise.
* The cells a statement can give in a part of its area are kept by statement and part, so
  a query reading its measure beside others (a different region) takes them from one that
  read it alone (1,024 such sets are kept).
* A source with no cells leads to no cells, also where the region leaves a position open (a
  balance rolled forward leaves its period open; a depreciation reading an approved amount a
  version does not have lists nothing).

A condition over the elements of several dimensions is taken apart where it is evaluated for
every combination of them (to list the cells it holds for, to filter cells as they are listed,
and as a factor of a closed form): `IF`, `&`, `%`, `~` and comparisons of numbers are worked
out directly, and each part that reads fewer dimensions than the whole (a hire date read from
an attribute; the last day of a month put together from the year and the period) once per
combination of the elements it reads.

`SALTYDB_RULE_TRACE=1` also logs, when rules are compiled, how each leaf statement is treated:
`ClosedForm`, `Empty`, `Stored`, `Sources` (bounded by the cells it reads), `Elements` (a
condition over dimension elements) or `Dense`; whether kernels evaluate its leaves; and whether
it reads its own cube through `DB`. `saltydb_core::rules::describe` returns the same.

Within one evaluation (a cell read, or a batch of cells such as a view), values are worked out
once:

* A rule cell that read other rule cells is remembered, so a balance rolled forward costs one
  evaluation per period, not one per later period (the 4 million most recent cells are kept).
* An expression that calls functions and reads the elements of one dimension only (`DIMIX`,
  `DIMNM`, `ATTRS`, `ELPAR`, comparisons of them) is evaluated once per element, and the element
  it names as a `DB` argument is looked up once per element.
* Consolidations over 256 leaves or more evaluate them with kernels, on up to 4 threads against one view of the cells:
  arithmetic, conditions, numeric functions, per-element expressions (a text comparison of one
  dimension's elements or a name put together from them, `!Version @= 'Actual'` or
  `'Staff ' | !Cost Center`, among them), `STET` and `CONTINUE` as a statement's result or an
  `IF` branch (the stored value; the next statement of the cell), and `DB` references to the
  same cube or to up to 16 others whose arguments are `!dim`, element names, per-element
  expressions or an `IF` choosing between those per cell
  (`DB('Price List', !Year, IF(closed, 'Actual', !Version), ...)`). A total a rule reads is
  summed from its leaves, after the statements for the total itself (`C:` statements, in turn)
  have had their say; one over more than 65,536 leaf combinations is consolidated as a read of
  it is. When the leaves of a consolidation read many such totals (a ledger taking each
  month's sales of each company from the sales cube), a kernel reads the first four itself and
  asks for the rest: they are read together, in one pass over the leaves under all of them,
  and the leaves that waited are evaluated afterwards (up to two such rounds). Text and functions over the elements of several dimensions (a hire date compared with
  the year and period put together), text cells compared or looked up (`DB('Capex', ...,
  'Status') @= 'Approved'`) are left to the general evaluation one sub-expression at a time, the
  rest of the statement staying with the kernel; a sub-expression that reads dimension elements
  only is worked out once per combination of the elements it reads (up to four dimensions). What a kernel has worked out (rule cells that
  read others, totals) is kept with the cube for its later kernels over the same snapshot, in
  one map all the threads of a consolidation add to and read (up to 2 million cells), so a
  balance asked for year by year after its total is rolled forward once. `SALTYDB_RULE_TRACE=1` names the
  first statements whose leaves a kernel could not evaluate. A database in a cluster reads other
  nodes' cubes through its router and evaluates rules over them one leaf at a time; one on its
  own installs no router.

Rule evaluation grows its stack as needed and allows 5,000 nested cell evaluations
before reporting recursion (balances rolled forward over thousands of periods). `SALTYDB_RULE_TRACE=1` logs slow sparsity sets and statements, and
`SALTYDB_RULE_CHAIN=1` prints the chain of cells when the recursion limit is hit. `SALTYDB_CACHE_REPORT=1` logs, after each MDX query, roughly
what the rule engine keeps for later ones (candidate sets in MB, kept kernel cells, slice leaves
and rule totals by cube). The three switches are read from the environment when first asked,
and are switched while the server runs as the loggers `SalTyDB.RuleTrace`, `SalTyDB.RuleChain`
and `SalTyDB.CacheReport` (`PATCH Loggers('SalTyDB.RuleTrace') {"Level": "Debug"}` turns one on,
any other level off). Their lines go to the event log (target `saltydb_core::diagnostics`), or to
standard error in a program that keeps no log (a test, a measurement).
`crates/saltydb-core/tests/profile_query.rs` profiles one query, or several in turn, against a
database directory; with the trace on, each consolidation that takes 20 ms or more is logged
with the time spent listing its candidates and evaluating them (`[cons]` for one total,
`[slice]` for totals summed together).

Results are cached per cube for one state of the data: of the cube and of every cube its rules
lead to through `DB`, directly or through those cubes' rules. After a write, what was computed
before is brought up to date where possible instead of being computed again:

* **Candidate cells.** The set of cells that can be non-zero in a region is kept with the data
  versions it was computed from. When it is asked for again after writes, the cells that became
  non-zero since (from each cube's log of recent changes) are followed through the rules, and
  what they lead to is added. Cells that went to zero stay in the set (they evaluate to zero)
  until 4,096 of them, or a quarter of the set, have accumulated; the set is then computed in
  full again. So are sets when more than 65,536 cells of a cube changed.
* **A consolidation read on its own.** Its last value is kept. For a cube without rules, and for
  cells no rule applies to, the differences of the changed cells are added. For rules, the
  leaves the changed cells can feed are followed through every cell the statements read (`[...]`
  references, cells of other cubes read through `DB`, cells read inside a `DB` argument, and
  the cells the `S:` statements of text cells a number reads read in turn), evaluated as they
  are and as they were, and the differences added. This needs leaves a kernel can evaluate (see
  above) and changes that can be followed (a statement whose reads cannot be told, such as a
  computed cube name, computes the consolidation again). After 1,024 updates a value is computed
  from its leaves again (differences add rounding errors).
* **Consolidations read together** (a view) are kept as a slice and brought up to date the same
  way.

In a cluster, `DB` reads cubes led by other nodes remotely (and such consolidations are not
cached). Placing rule-dependent cubes in the same shard is part of the sharding roadmap.

Values of rules that read the clock (`NOW`, `TODAY`, `TIME`) are worked out at every read and
never kept: not the cells, not the totals, slices or candidate sets over them, and not those of
a cube whose rules read such a cube through `DB` (directly or through other cubes' rules) or read
an attribute such rules give. Rules that compute the name of a cube they read are treated so
when any rules of the model call a function of the clock. Each cell reads the clock as it is
worked out (a query's cells may differ by the milliseconds between them). Such rules cost a full
evaluation on every read: keep the clock in a small cube read by few rules, or write the date
into a cell with a process, where reads should be cached.

Performance (release build): a consolidation over 25,000 sparse rule leaves
(`Units * Price`) takes about 25 ms uncached and a few microseconds cached.

## Rules with many statements

The statement that calculates a cell is the first whose area holds it. Rules with 16 or more
statements are indexed by element at the position most statements name, so a cell is tested
against the few statements naming its element (and those that leave the position open), not
against all of them: a cell read through 2,000 single-element statements takes 0.46 µs
instead of 4.3 µs. The order of the statements still decides.

A consolidation needs the cells its leaves can be non-zero at, which is what each statement
over its region can make non-zero. With the index, only the statements that can overlap the
region are asked: those naming one of the region's elements at the indexed position, and those
leaving it open. A statement outside the region is passed over before anything is built for
it. On a cube with 1,100 statements, 2,000 uncached reads of consolidated cells took 344 ms
before and 100 ms after.

The same index finds the statement that covers a consolidation's leaves (which decides whether
its value has a closed form): the first read of a consolidation of 20 lines under 2,000
statements takes 6 µs where no statement covers it and 17 µs where one does, against 86 µs and
136 µs when every statement was walked.
