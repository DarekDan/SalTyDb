# Performance baseline

`run.mjs` runs SalTyDB's measurement tests and compares what they print with
the last run accepted on the same machine. A change that speeds up one
workload and slows down another shows up as a regression.

```
node tools/perf/run.mjs                    # run everything, compare with the baseline
node tools/perf/run.mjs --repeat 3 --accept  # keep the best of 3 runs as the baseline
node tools/perf/run.mjs --suite query_perf --only rule  # a part of it
node tools/perf/run.mjs --compare OLD.json NEW.json
```

What runs:

- The ignored measurement tests of the suites in `suites.json`, one test per
  process, built in release mode into `target/perf`. Large sizes are trimmed
  through environment variables, so a full run takes minutes. These builds
  align every function and loop to 64 bytes (`ALIGNED` in `run.mjs`), so a
  change elsewhere that moves code doesn't move the timings; released
  programs are built without it. A baseline taken before this was added
  needs `--accept` again.
- Queries on a model of your own, listed in `local.json` (copy
  `local.example.json`; it is not committed). Each query runs cold, then
  warm, in a fresh process (`profile_query`). Point it at a copy of a data
  directory: it is opened in place, so no running server may hold it.

What is compared: the figures each test prints. These are durations
(`12.3ms`), rates (`cells/s`), sizes (`MB`, `bytes/cell`) and the rule
engine's work counters (`Stats { reads: ..., consolidated_cells: ... }`).
A figure is named by its test and its printed line with the numbers taken
out, so a new measurement only has to print its results. Changing a line's
wording makes it a new figure. `--parse FILE` shows what a saved test output
yields.

When a run fails:

- **Work counters** (cells evaluated, sets listed, scans) don't depend on how
  busy the machine is. More than 10% more work always fails the run (counters of work saved,
  such as cache hits, are reported the other way round and never fail it).
- **Times, rates and sizes** are reported when they move by more than 15%.
  They fail the run only with `--gate-time`, which needs a quiet machine.
  `--repeat N` keeps the best of N runs of each figure.
- **Any test that fails or times out** (`--timeout`, 1,200 s by default)
  fails the run.

Results stay on the machine, in `results/<host>/` (not committed): one JSON
per run, `latest.json`, `report.md` and `baseline.json`. Accept a new
baseline after a change whose trade-offs you have looked at. Before every
performance change, run against the baseline and look at what got worse as
well as what got better.

## Figures that have two values

Some times come out at one of two values from the same binary, and a
comparison of single runs then reports a change of 40 to 60% where the code
did nothing new. Looked into on 2026-11-22:

- **A query's first run after large queries** (`nonempty_functions`,
  "NonEmpty with a second set": 72 or 112 ms). The allocator gives freed
  memory back to the system about a second after it was freed; a query that
  starts after that takes its 110 MB as fresh pages, which the system zeroes
  on first touch (about 40 ms here). With `MIMALLOC_PURGE_DELAY=-1` in the
  environment it is always the lower value. Which value a full run records
  depends on how long the queries before it took, so it moves when they do.
  The higher value is what a query after a quiet moment costs in service.
- **The first operations after a load** (`element_deletes_on_a_large_cube`
  until 2026-11-24: 1.0 or 1.6 ms, and 1.7, 2.0 or 2.6 ms). The load's runs
  are still being merged by a background thread, or not, when the operation
  starts; the log takes 6 µs of it. Merge first (`Cube::compact_now`), wait
  half a second (a merge under way goes on) and take the median of several.
- **The first operation after a pause** (up to 12 ms for a millisecond of
  work). The allocator gives back what a load freed on whichever thread
  asks it for memory next (about 10 ms after two million cells; not with
  `MIMALLOC_PURGE_DELAY=-1`), and the processor has clocked down (five
  times slower for the first milliseconds).
- **Anything that opens files** (`large_cube` "reopened in", 21 to 49 ms):
  the file system's timing.
- **The slowest commit of a run** (`durable_writes`, "slowest"): one disk
  sync of 100 ms or more lands in a different row each run.
- **Latencies under a writer** (`cold_consolidating_query`, p50 between 0.1
  and 2.5 ms over 17 writes): too few samples for a percentile.

Before reading such a figure as a regression, run its test alone five times
(`<test binary> <name> --exact --ignored --nocapture`) and see whether both
values turn up.

- **Readers beside a writer that does not pause** (`cold_consolidating_query`,
  "8 readers, writer true pause 0": p90 3 or 30 ms). Looked into on
  2026-12-03: how many writes land while the readers read varies from 200 to
  3,600 from run to run of one binary, and the readers' times go with it. A
  comparison of this line says nothing about a change.
