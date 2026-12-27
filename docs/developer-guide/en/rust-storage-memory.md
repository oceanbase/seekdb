# Memory accounting for Rust row storage

**Decision.** Measure retained memory by owner. Keep the existing local limits
and replacement policies. In particular, the transaction layer retains control
of redo buffering and the WAL retains control of its queues and durability.
Experiments with a shared allowance exposed a tradeoff between preserving
write capacity and serving hot reads. We have no evidence for a universal
split.

## Sampling one engine

[StorageEngine::memory_usage](../../../rust/engine/src/lib.rs) reports five
disjoint estimates in bytes. The same API applies to the row engine and the
metadata KV engine. A sample belongs to the engine behind the handle. Cloning
a handle or opening another database on that engine does not create another
account.

| Field | What the engine counts |
| --- | --- |
| `row_bytes` | [Resident MVCC data](../../../rust/transaction/src/mvcc.rs) such as keys, version chains and row payloads, excluding the point index |
| `point_index_bytes` | [MVCC point index](../../../rust/transaction/src/mvcc/point_index.rs) pages and partitions, counted once across snapshots |
| `buffered_redo_bytes` | [Transaction redo buffer](../../../rust/transaction/src/log.rs) capacity held before submission to the WAL |
| `sstable_index_bytes` | Charges for [index pages and directories](../../../rust/storage/src/io/index_budget.rs) in the data file, excluding the victim queue |
| `span_cache_bytes` | [Cached span](../../../rust/storage/src/io/span_cache.rs) payloads, excluding the shard directory and entry metadata |

The existing `Reader::retained_row_bytes` includes the point index. Use either
that value or the sum of the first two fields above when reporting resident
MVCC data. Adding the point index twice inflates the total while readers hold
a shared index.

Sampling loads existing counters and tries a read lock on one span shard at a
time. An unused cache reports `Some(0)` without allocating its shards. If any
shard is unavailable, only `span_cache_bytes` returns `None`. Keep that value
missing. Treating it as zero would underreport usage during contention.
Counters can change between reads. Use samples for diagnostics and trends,
never to authorize an allocation or enforce a limit.

[Instance::open](../../../rust/server/src/instance.rs) starts
[metadata KV](../../../rust/kv/src/lib.rs) and the
[row store](../../../rust/sql/src/instance.rs) separately. The sampling API is
currently internal to the engine boundary. Instance reporting would need to
collect one sample from each engine through their owners, preserving missing
values and respecting the [workspace boundaries](../../../rust/README.md).
There is no periodic sampler or new server setting.

## What the numbers leave out

The [MemTable memory measurements](rust-memtable-memory.md) break down the
row estimate, live allocation sizes and RSS before and after flush.

The estimates exclude WAL queues, pending commit state, serializable history,
view metadata, temporary reads, allocator overhead and other process memory.
The [maintenance](../../../rust/engine/src/maintenance.rs) watermark paces
work. The [view cache](../../../rust/engine/src/tablet/sstable_manifest.rs)
has a separate estimate and pinned views can survive trimming. Neither the sum
of these five fields nor a limit on optional caches bounds process RSS.

In a separate diagnostic run with 128 writers and 32 readers, the row engine
reported 35.0 MiB of resident rows, 3.88 MiB of transaction redo buffers,
about 85 KiB of SSTable indexes and 2.27 MiB of cached spans during the
commit phase. After all commits the redo count reached zero while row bytes
were unchanged. A prior flush of the first tablet had reduced resident row
bytes from 4,587,677 to 157. These observations illustrate why buffer lifetime
and row lifetime need separate accounting.

## What the isolated experiments showed

A release driver opened both stores directly, bypassing SQL. It loaded 16,384
rows into one tablet, scanned, flushed and warmed point reads, then inserted
into another tablet. Each writer inserted 1,024 distinct 8-byte keys with
128-byte values in one transaction. In mixed runs each reader also made 4,096
point lookups on the first tablet after warmup. All workers started together
and could finish at different times. The driver verified returned values and
scanned both tablets after each run.

The prototype limited three caches and transaction redo. The WAL implementation
was unchanged. A shared pool allowed redo to use any remaining space. Protecting
a write allowance limited the three caches to the remainder. A fixed split also
prevented redo from borrowing unused cache space. Local limits still applied.

The first sweep used sequential reads and writes. At 1 MiB, protecting 256 KiB
raised median write throughput from 0.22 to 0.56 million rows/s at 160 writers.
At the same time insert p99.9 increased from 3.82 to 4.64 ms and process peak
RSS rose from 116 to 130 MiB. This motivated a second sweep with simultaneous
reads and writes and matched total allowances.

### Equal totals and concurrent reads

The second sweep ran 84 fresh processes on a 192-core AMD EPYC 9T95, six per
configuration and workload, alternating forward and reverse order. Rates are
medians in millions of rows/s, measured over the read and write loops separately.
The last column includes setup of the second tablet, worker startup, both loops,
commit and measurement output for the mixed workload.

| Policy | Writes, 160 writers | Writes, 128 writers + 32 readers | Reads, 128 writers + 32 readers | Mixed command ms |
| --- | ---: | ---: | ---: | ---: |
| Existing local limits | 2.66 | 2.76 | 16.02 | 64.49 |
| 1 MiB shared | 0.24 | 0.19 | 2.39 | 701.78 |
| 1 MiB with 256 KiB protected | 0.54 | 0.68 | 1.34 | 210.90 |
| 1 MiB with 256 KiB fixed for redo | 0.60 | 0.62 | 1.45 | 226.83 |
| 4.75 MiB shared | 2.63 | 2.66 | 13.17 | 66.28 |
| 4.75 MiB with 4 MiB protected | 2.75 | 2.86 | 5.96 | 64.44 |
| 4.75 MiB with 4 MiB fixed for redo | 2.70 | 2.81 | 5.84 | 65.48 |

At 1 MiB the fixed and protected policies had overlapping write throughput
ranges. Both still rejected many redo buffer growth attempts. Failed buffer
reservations fell back to the existing write path. All row operations succeeded.
At 4.75 MiB the fixed split left 768 KiB for caches. Median process read
syscalls during the mixed command increased from one with full sharing to over
118,000. The filesystem cache served those reads. Similar command times can
hide substantially slower point lookups when writes finish last.

### Cost of the sampling API

A separate 24-process comparison used the existing local limits with and without
the new API, with sampling disabled during timing. At 160 writers the observed
ranges were 2.61–2.75 and 2.68–2.76 million rows/s respectively. Mixed read
rates were 14.62–16.88 and 15.46–16.29 million rows/s. These ranges overlap.
The runs do not establish a speedup or measure continuous polling.

## Before enforcing a budget

1. Track row growth and reclamation under sustained writes, long snapshots and
   concurrent flush. Compare the per-engine estimates with process RSS and
   account for transient work separately.
2. Verify that metadata operations, commit and recovery can make progress under
   pressure. Test WAL submission failures, rollback and crash replay. Ordinary
   close and reopen alone cannot establish crash safety.
3. Test a working-set change when a shared limit binds before local eviction
   thresholds. Confirm that cold entries can be replaced and that pinned data
   stays charged until its last reader releases it. Keep reclamation bounded
   and local to its owner.
4. Require evidence from read-only, write-only and sustained mixed workloads
   before changing defaults. Include commit latency, read tails, CPU and RSS.
