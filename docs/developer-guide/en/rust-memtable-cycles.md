# Memory reuse across MemTable flushes

Keep the current allocation policy. Repeated writes reused memory, and
every flush released the full row charge. Clearing writer caches before a
known idle period saved about 16 MiB with 128 writers. Most of that saving
disappeared on the next write. A server would need to recognize a genuine
idle period cheaply to benefit from this trade.

## Fixed working set

These measurements used the [row engine](../../../rust/engine/src/lib.rs)
at `f5af98a098` on Linux x86-64 with 192 cores, CPUs 0–159 available to
the process, Rust 1.100.0 release and jemalloc. Background purging was on
with the repository's one-second dirty decay and no muzzy delay. The
experiment bypassed SQL. No snapshot spanned a flush.

Each fresh process created a tablet, checkpointed setup and kept the same
writer threads alive across eight rounds. The first round inserted 131,072
shuffled eight-byte keys. Subsequent rounds overwrote them in the same
order. Each worker committed one transaction per round, with one statement
and an equal share of the keys. The 128-byte values encoded both key and
round. A single coordinator forced a flush and eviction after each round
using the [engine test fixture](../../../rust/engine/src/test_support.rs).
Every round added 35 MiB of row charges, evicted 131,072 versions and left
zero row and buffered redo charges. A final ordered scan verified all keys,
values and committed versions.

Process RSS comes from `/proc/self/smaps_rollup`. The table shows median
MiB and the range of five fresh processes per configuration. The writer
counts and diagnostic builds ran in rotating order. These samples use
the normal allocator build. The final two rows are diagnostic interventions
after the idle measurements.

| Stage | One writer | 128 writers |
| --- | ---: | ---: |
| Workers ready | 8.22 (8.07–8.29) | 11.92 (11.86–11.96) |
| First commit round | 53.09 (52.96–53.19) | 107.05 (106.57–107.61) |
| Eighth commit round | 56.29 (54.23–61.27) | 127.51 (122.59–129.15) |
| Eighth flush | 55.69 (53.90–61.27) | 114.61 (105.31–122.60) |
| One second idle | 12.93 (11.25–14.02) | 83.14 (76.01–84.69) |
| Three seconds idle | 11.12 (10.92–11.25) | 63.70 (62.85–64.20) |
| Clear coordinator and writer thread caches | 11.12 (10.92–11.25) | 63.70 (62.85–64.20) |
| Force a purge across arenas | 10.20 (10.10–10.25) | 48.74 (48.47–49.04) |

At 128 writers, process minor faults during writes fell from 25,117 in the
first round to 4,610 in rounds five through eight, taking the median within
each process first. The ranges were 25,001–25,274 and 3,948–5,460.
This suggests reuse at a fixed workload. Faults include other process
activity and cannot measure a precise fraction of reused allocations.

A separate 32-round run with 128 writers processed 4,194,304 puts.
Median post-commit RSS in consecutive eight-round windows was 128.06,
128.92, 127.88 and 128.73 MiB. Post-flush medians were 113.34, 118.22,
121.47 and 118.63 MiB. This is one longer trace with repeated keys.
It cannot establish a bound for a growing key set or a service running
for days.

## What keeps pages resident

Five separate runs per writer count enabled jemalloc statistics. Enabling
the counters changed the footprint. At 128 writers, median idle RSS rose
to 71.31 MiB. The following comparisons stay within the diagnostic build.

* Dirty pages available for reuse fell from 50.46 MiB after the last flush
  to zero after three seconds. Active pages still occupied 50.90 MiB.
* Clearing the coordinator and writer caches reduced reported thread cache
  contents from 12.78 to 3.47 MiB and active pages to 35.03 MiB. Some
  previously active pages became dirty. RSS only fell after purging them.
* A separate five-run probe counted unused regions in jemalloc slabs
  immediately after clearing those caches and purging. It summed
  `curslabs × slab_size − curregs × size` across small allocation classes.
  The median was 25.49 MiB (23.70–25.93). The 80-byte class accounted for
  11.99 MiB. A size class can serve many types, so these counters alone
  cannot attribute that space to version chains.

A partially occupied slab can serve new allocations of that size, but
purging cannot reclaim it as a free page. Thread caches, occupied slabs
and process RSS overlap. Adding their sizes would double count memory.

## Which operation releases the slabs?

A flush in the fixture leaves transaction outcome collection for a later
maintenance pass. In five more runs we added a checkpoint after the purge.
Median unfilled space in small slabs fell from 25.76 to 14.94 MiB. To
separate the work, another five processes ran the existing
[outcome sweep](../../../rust/transaction/src/txn.rs) followed by checkpoint
publication. Each stage cleared the coordinator cache and forced a purge to
expose which pages had become free. No writers or readers were active.

| Median MiB | Before sweep | After sweep | After publication |
| --- | ---: | ---: | ---: |
| RSS | 56.54 | 46.35 | 46.36 |
| Allocator active pages | 34.83 | 23.53 | 23.54 |
| Unfilled small slab space | 25.11 | 13.97 | 14.01 |
| Unfilled space in the 80-byte class | 11.95 | 2.48 | 2.48 |

All five sweeps freed exactly 1,024 occupied regions in the 80-byte class,
matching the number of write transactions. The 80 KiB of freed regions
allowed much larger slabs to be reclaimed. The remaining unused capacity
cannot all be assigned to transaction metadata.

[Normal maintenance](../../../rust/engine/src/maintenance.rs) already checks
outcomes in [bounded batches](../../../rust/transaction/src/txn/directory.rs),
including on idle turns. It respects live transaction handles, resident
rows and physical references. Do not infer that normal maintenance retains
the full backlog measured with forced flushes.

In five additional runs with the normal allocator, one public
`maintain(0)` call after the eighth forced flush left 56.32 MiB RSS
(55.74–56.68) after three idle seconds, before manual cache clearance.
That synchronous call took 1.20 seconds (1.19–1.21) and included other
maintenance work. This check exercises the public entry point without
isolating individual costs or reproducing the server's scheduling.

## Pausing and resuming writers

A separate test used [checkpoint](../../../rust/engine/src/checkpoint.rs)
after every round with 128 persistent writers. Each checkpoint advanced
tablet coverage and released the row charge. After round four the workers
either cleared their own jemalloc caches once or passed through the same
barriers without clearing. They waited three seconds and then wrote round
five. No forced purge took place. Six fresh process pairs alternated order.

| Measurement | Keep caches | Clear once |
| --- | ---: | ---: |
| Idle RSS, MiB | 58.52 (57.45–59.59) | 42.99 (41.40–44.04) |
| RSS after resumed writes, MiB | 111.35 (110.18–111.87) | 110.35 (109.72–110.83) |
| Minor faults on resume | 13,637 (13,437–14,131) | 17,328 (16,972–17,543) |
| Resumed write and commit, ms | 48.04 (46.43–48.99) | 48.88 (47.10–50.81) |

Idle RSS dropped in all six pairs, by a median 15.70 MiB. Resuming
incurred 3,595 additional minor faults per pair at the median. The median
RSS saving after those writes was only 0.73 MiB. Paired wall time changes
ranged from −1.18 to +4.38 ms, so the latency effect remains inconclusive.
The idle interval was known in advance. This test does not measure idle
detection, connection scheduling or tail latency under mixed traffic.

## Which transaction object keeps a slab occupied?

The [transaction directory](../../../rust/transaction/src/txn/directory.rs)
and resident rows share a [visibility record](../../../rust/transaction/src/txn.rs)
for each transaction. A follow-up at `1b6885affc` held one extra strong
reference to each decided writer's `TxVisibility` across the outcome sweep.
After the sweep, the probe verified that it was the sole owner of every
record. It then released those references. Both samples followed a
coordinator cache flush and a forced purge. Writers were parked with their
caches cleared. These steps isolate the lifetime effect.

With 128 writers committing 1,024 rows each over eight rounds, releasing
the references freed exactly 1,024 regions of 80 bytes each in all six
processes. That size class released a median 9.00 MiB of slab capacity
(8.71–9.45). Process RSS fell by 8.98 MiB (8.70–9.45), including the
probe's small reference vector. With 32 rows per transaction over 16
rounds, releasing 2,048 records freed no slabs in that class at the
median. The amount of surrounding allocation activity matters.

Two isolated layouts preserved independent reference counts and the same
reclamation rules.

* Inline undo kept the lazy undo lock and map header inside the visibility
  record. This removed one allocation on first rollback but grew the
  record from 64 to 96 bytes and its allocation from 80 to 112 bytes.
* Page allocation created individual visibility records when reserving
  a page of 1,024 IDs. Each transaction took ownership of one record from
  its slot. This moved allocations away from individual row writes but
  required synchronized handoff and allocated records for unused IDs and
  IDs consumed by catalog objects.

Median active jemalloc pages in MiB across six fresh processes per cell
show how long the difference lasted. The sweep had finished in both cases.

| Rows per transaction | Layout | References held | References released |
| ---: | --- | ---: | ---: |
| 1,024 | Current | 33.55 | 24.44 |
| 1,024 | Inline undo | 24.31 | 23.94 |
| 1,024 | Page allocation | 23.70 | 23.63 |
| 32 | Current | 20.81 | 20.79 |
| 32 | Inline undo | 20.74 | 20.72 |
| 32 | Page allocation | 21.13 | 20.98 |

## Does a different layout help with regular checkpoints?

The next tests used the normal allocator build without diagnostic
references or forced purges. The 128 writers completed four rounds of
1,024 rows per transaction or 15 rounds of 32 rows per transaction,
checkpointing after each round. They paused for three seconds or one
second respectively, then resumed for one final round. The table reports
median process RSS in MiB across six runs per case in rotating order.
Commit measurements take the median of the pre-pause rounds in each run.

| Layout | 1,024 rows, committed | 1,024 rows, idle | 32 rows, committed | 32 rows, idle |
| --- | ---: | ---: | ---: | ---: |
| Current | 125.60 | 58.96 | 53.01 | 50.67 |
| Inline undo | 124.88 | 56.59 | 53.30 | 51.52 |
| Page allocation | 124.67 | 57.32 | 53.49 | 51.71 |

For large transactions, page allocation reduced median write and commit
time from 48.56 to 45.94 ms. The following checkpoint took 382.88 and
384.83 ms respectively. With 32 rows the median write times were 6.38 and
6.40 ms. The large-transaction result does not generalize across batch sizes.

A separate run of 65,536 single-row transactions per process kept the
same 128 writers, with one checkpoint after the timed commits. Both
alternatives increased committed RSS in all six pairs. Throughput ranges
overlapped. Each figure is the median and range of six processes.

| Layout | Committed RSS, MiB | Transactions/s |
| --- | ---: | ---: |
| Current | 76.74 (76.55–77.13) | 107,248 (105,288–107,880) |
| Inline undo | 78.35 (78.21–78.54) | 107,628 (106,405–108,810) |
| Page allocation | 77.62 (77.55–78.09) | 106,994 (104,903–107,481) |

With 16,384 transactions that each wrote a row, overwrote it after a
savepoint and rolled back to that savepoint, inline undo reduced median
committed RSS from 57.53 to 56.84 MiB. Page allocation raised it to
60.26 MiB. The final scan verified the value from before the overwrite
for every key. A control that omitted rollback failed this check.

Keep the existing visibility layout. Moving the record to another size
class or allocating it earlier reduced fragmentation under a deliberately
retained backlog. Neither change consistently lowered memory across the
tested workloads. The engine already reclaims eligible outcomes in
bounded batches. These results do not justify extra synchronization,
a larger record for every transaction or more frequent checkpoints.
