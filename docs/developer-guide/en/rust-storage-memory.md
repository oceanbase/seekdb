# Instance memory budget for Rust row storage

**Proposal based on `63336de50e`.** Give the row store and metadata KV one
byte budget for optional retained data. Keep replacement and fallback decisions
with the owners of the data. Start with observation only. An isolated prototype
showed that allowing reads to consume every byte can disrupt subsequent writes.
The experiment leaves both the size and the write allowance open.

## Ownership and scope

[Instance::open](../../../rust/server/src/instance.rs) starts two engines.
[Metadata KV](../../../rust/kv/src/lib.rs) opens before the
[row store](../../../rust/sql/src/instance.rs) starts. Both have a WAL,
transactions, files and maintenance. Setting the same limit independently in
each engine would let one instance spend it twice.

Create one handle at instance open. Pass clones through both the create and
open-existing paths, including the row directory's start operation and
[storage options](../../../rust/engine/src/startup.rs). Install the handle before
recovery can populate caches or allocate buffers. Each independent instance
gets its own counters. The last outstanding allocation keeps the counters alive
even if the owner has closed.

Keep the handle and its non-cloneable byte charge in a small leaf crate with no
engine dependencies. Follow the [workspace boundaries](../../../rust/README.md)
and register the dependency in the [architecture check](../../../tools/arch/check_arch.rs).
Server can construct the handle. KV, SQL, engine, transaction and storage can
pass it through their APIs without exposing private engine types. There is no
process registry, background worker or interface for one owner to evict
another owner's data.

## What spends the budget

Keep the existing local bounds. The shared check can only narrow admission.
Count each retained allocation once, including when several snapshots share it.

| Owner | Charge and lifetime | On denial |
| --- | --- | --- |
| [Buffered redo](../../../rust/transaction/src/log.rs) | Hold the buffer capacity and charge only its growth. Retain the charge while the capacity is reusable. | Submit the buffered tail first. Only discard accepted bytes. Use the existing unbuffered path for the next record and preserve WAL errors and ordering. |
| [MVCC point index](../../../rust/transaction/src/mvcc/point_index.rs) | Use the existing page and partition estimates. Drop partial construction with its charges. | Serve uncovered ranges through ordinary MVCC lookup. |
| [SSTable index](../../../rust/storage/src/io/index_budget.rs) | Retain the file's byte estimates for pages and directories. Keep the weak victim queue and its bookkeeping local. | Read and verify the page for this operation without retaining it. |
| [Span cache](../../../rust/storage/src/io/span_cache.rs) | Attach the payload charge to the bytes shared by the entry and its pins. Eviction alone cannot return pinned bytes. | Serve the current read without inserting the span. |

A denied reservation counts an attempt. The same transaction can make many
attempts. Zero budget should still allow reads, writes, flush and recovery.
Calling the existing transaction memory setter with zero would also change
redo submission mode. Leave that setting independent.

### What this limit can guarantee

Let `B` be the total optional bytes and `R` the bytes protected from cache
admission. Validate `0 <= R <= B` at startup. The two constraints are

    point index + SSTable index + spans <= B - R
    point index + SSTable index + spans + buffered redo <= B

Redo can use any remaining space. No bytes are preallocated. Both engines
compete for the same allowance. This protects writes as a group without
guaranteeing either engine a share. A fixed allowance also reduces cache space
in read-only periods.

Process RSS can exceed `B`. Live versions, pending commits, serializable
history, WAL queues, temporary reads, allocator overhead and file metadata
have other lifetimes. The [maintenance](../../../rust/engine/src/maintenance.rs)
16 MiB watermark paces work. The [view cache](../../../rust/engine/src/tablet/sstable_manifest.rs)
has a separate estimate and pinned views can survive trimming. Track these
separately. MVCC retained bytes already include the point index. Adding the
whole shared counter to that number would count it twice.

A process limit would also require bounding work in flight and controlling
live row growth while preserving progress for commit, recovery and flush.
Measure those costs before promising a process limit.

## Reservation protocol

1. Check local eligibility. For a cache allocation, reserve against `B - R`
   first. All allocations then reserve against `B`. Reject overflow. Roll back
   every provisional charge if the next step fails.
2. Use checked compare-and-exchange on each counter. Relaxed atomics suffice
   for byte accounting alone. The owning component still synchronizes data
   publication. Independent counter samples need not form a consistent snapshot.
3. Transfer the charge to the retained allocation. Return total bytes and then
   cache bytes on final drop. A temporary reservation may cause a conservative
   rejection. Hits and pin clones do no shared accounting.
4. Never wait for budget while holding a cache or WAL lock. Use the ordinary
   fallback on denial. Keep retry work bounded.

A shared limit can bind before any local eviction threshold. Without a way to
replace cold entries a full cache can stop adapting to new keys. Before enabling
enforcement, exercise a working-set change under this condition. Allow bounded
local victim selection on pressure using existing replacement policies, outside
incompatible locks. Fall back if victims are pinned. Verify that admissions
resume after pins drop. The prototype used only existing local replacement.

## Isolated experiment

A release engine driver opened both stores directly, bypassing SQL. It loaded
16,384 rows into one tablet, scanned, flushed and warmed point reads, then
inserted into a second tablet. Each worker wrote 1,024 distinct 8-byte keys
with 128-byte values in one transaction. Both tablets were checked after each
run. The following are medians of six fresh processes per configuration,
alternating forward and reverse order on a 192-core AMD EPYC 9T95.

| Total / protected | 32 writers, M rows/s | 160 writers, M rows/s | 160 writers, command ms | Insert p99.9 ms | Process peak MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| Existing local limits | 3.37 | 2.69 | 76.86 | 1.87 | 147.45 |
| 16 MiB / 4 MiB | 3.38 | 2.72 | 75.64 | 1.82 | 146.31 |
| 1 MiB / 0 | 0.22 | 0.22 | 766.59 | 3.82 | 116.22 |
| 1 MiB / 256 KiB | 2.48 | 0.56 | 309.06 | 4.64 | 129.73 |

The last three columns use 160 writers. Insert rates and latencies exclude
commit. Command time includes tablet creation, worker startup, commit and
measurement output. Peak RSS covers the process through the write command,
including warmup. The two roomy cases have overlapping throughput ranges.

At 1 MiB, protecting 256 KiB reduced median redo reservation denials from
about 141,000 to 43,000 at 160 writers. Throughput improved while tail latency
and peak RSS increased. A separate sweep added a point-read phase before the
writes. Increasing protection from zero to 768 KiB raised throughput from
0.25 to 0.96 M rows/s and peak RSS from 117 to 137 MiB. These sequential
phases cannot establish a split for simultaneous read and write workloads.

## Gates for production

1. Wire both production startup paths in observation mode. Check architecture
   with `./build.py check-arch --offline`. Record usage, peak and denials by
   owner and engine. Verify isolation of two instances and release on failed
   startup, close and final pin drop.
2. Exercise enforced limits behind an opt-in startup setting. Test concurrent
   growth, failure rollback, WAL submission errors, transactions spanning
   pressure, pinned reads, cache turnover and metadata progress. Verify crash
   replay and durable data. The prototype covered ordinary reopen, replay and
   flush down to zero bytes, with no crash or WAL fault injection.
3. Compare mixed reads and writes, read-only phases, long snapshots and sustained
   flush on the same host. Include commit latency, CPU, RSS, cache turnover and
   metadata progress. Choose defaults only after the throughput and tail costs
   are understood. Keep a way to disable enforcement without changing durability.
