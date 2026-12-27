# MemTable memory costs and reclamation

Measurements at `d73ea7ca45` explain the [engine memory sample](rust-storage-memory.md).
The workload used a native row engine and metadata KV on Linux x86-64, Rust
1.100.0 release, jemalloc, 192 cores and two NUMA nodes. It bypassed SQL.
The sizes below depend on the target, allocator and data distribution.

## Where the bytes go

For a single flat insert with an 8-byte key and a 128-byte value,
[MVCC](../../../rust/transaction/src/mvcc.rs) charges 280 bytes. The following
breakdown uses 131,072 distinct keys inserted in shuffled order into one
empty active generation. The interval excludes the input buffers, tablet
setup and a shared transaction visibility object.

| Per key | Engine estimate | Live allocation requests | jemalloc usable bytes |
| --- | ---: | ---: | ---: |
| Shared key | 24 | 24.00 | 32.00 |
| Version chain including first version | 72 | 72.00 | 80.00 |
| Value | 128 | 144.00 | 160.00 |
| Ordered index | 32 | 50.60 | 53.24 |
| Dense slots | 24 | 24.00 | 24.00 |
| **Total** | **280** | **314.60** | **349.24** |

The engine charges the key and chain reference counts. The flat value
charge covers the payload. Its allocation also needs a 16-byte reference
count header. The ordered index estimate covers occupied entries. B-tree
nodes also have headers, edges and vacant entries. Together these explain
the 34.60 bytes between the estimate and the request sizes. Rounding live
requests to allocator size classes adds another 34.64 bytes. The usable sizes
exclude allocator metadata, idle pages and other process memory.

The [ordered index and slots](../../../rust/memtable/src/lib.rs) share one key
allocation. The index holds an eight-byte comparison prefix, a key handle and
a slot number. The slot holds handles to the key and its version chain.
[Bounded reclamation](../../../rust/transaction/src/mvcc.rs) walks slots
backwards and detaches entries by number. Eliminating either key handle
requires preserving ordered reads, split and removal costs, and the ability
to resume reclamation without rescanning an entire generation.

A chain contains a mutex and an inline first version. Its 48-byte version
already includes the shared transaction visibility handle and the row image
descriptor. Counting another allocation for that version would overstate
memory. The [row image](../../../rust/transaction/src/mvcc/image.rs) can also
share a base across column updates. The measurements here cover flat values.

## Why a single correction factor fails

- At the same key count, ascending inserts took 363.04 usable bytes per key.
  Five shuffles took 349.22–349.49. B-tree occupancy varies with insertion order.
- Going from 65,536 to 65,537 shuffled keys raised usable bytes per key from
  349.13 to 373.39. The dense slot vector had just doubled its capacity.
- For 8-byte keys, changing a 112-byte value to 120 bytes raised usable bytes
  per key from 317.24 to 349.24. A 128-byte value occupied the same size class.
- With 32,768 keys, retaining one, two, three and four full versions used
  349, 605, 861 and 1,021 bytes per key. The second version moves both versions
  to a vector. Its spare capacity then depends on growth history. These are
  repeated full puts without reclamation, outside SQL update processing.

## Cross-check with ordinary transactions

A separate driver inserted and committed the same 131,072 rows in one
transaction per writer. Each configuration used five fresh processes.
The engine charge increased by 35 MiB for 17 MiB of keys and values.
Net live Rust allocations, measured by wrapping the existing allocator,
occupied a median of 349.29 usable bytes per row with one writer and
360.24 with 128. This includes other live process allocations since setup.
Even after a full flush reduced the incremental row charge to zero, the
process could retain pages.

A second build used the normal allocator without tracking, checkpointed
before loading, and read RSS from Linux smaps_rollup. The table gives medians
in MiB across five runs. Writers exited before the post-commit sample. No
read handle pinned rows during the flush. Full row verification followed the
idle samples.

| Writers | Before | After commit | After flush | Idle 1 s | Idle 5 s |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 8.05 | 58.06 | 56.38 | 12.90 | 10.44 |
| 128 | 8.05 | 114.78 | 110.73 | 46.12 | 34.90 |

In separate checks a logical snapshot alone allowed the full row charge to
be released. Holding a physical reader across flush kept all 35 MiB charged.
Dropping it and running maintenance returned the charge to zero. The logical
snapshot could still read the expected rows. This tests a single published
generation with no concurrent updates.

## Isolating allocator effects

The 128-writer live allocation delta was only about 1.4 MiB larger than the
single-writer delta, while process RSS at commit differed by about 57 MiB
in the uninstrumented runs. To test sensitivity to allocator policy, a
separate experiment changed only jemalloc's arena count in each child
process. Background threads and the repository's dirty and muzzy decay
settings stayed enabled as configured. Five fresh runs per setting gave
these medians for the same 128-writer load.

| Arena setting | RSS after commit, MiB | RSS after flush and 5 s idle, MiB |
| --- | ---: | ---: |
| Default | 115.80 | 35.10 |
| 8 | 84.31 | 19.64 |
| 32 | 88.95 | 20.71 |

There was a performance cost in a separate mixed workload. It used 128 writers
inserting 1,024 rows each and 32 readers each looking up 4,096 values on a
second warmed tablet after 1,024 warmup reads. All workers started their timed
loops together. Each configuration ran in 12 fresh processes in rotating order.
At eight arenas, median peak RSS through the mixed command fell from 127.85
to 104.91 MiB. Read throughput fell from 16.04 to 14.59 million rows/s, with
11 of 12 pairs lower. Median process CPU time rose from 2.16 to 2.28 seconds.
The read and write loops were timed separately and writers committed after
both loops finished. These short runs do not establish a production setting.

## Implications for the next change

Keep local allocation policies and the row pressure estimate independent.
A constant multiplier on the row estimate cannot predict allocator retention,
index capacity or reader lifetimes. A fixed arena count risks penalizing
concurrent lookups across the entire process.

For a general improvement, first measure sustained insert, overwrite and
flush cycles with persistent workers. Distinguish outstanding row allocations
from pages held after release and from readers delaying release. Compare
allocation counts, peak and idle RSS, CPU, read latency and commit latency.
Any change to row layout must preserve the shared lifetime of exported values
and the ability to reclaim bounded batches while scans are active.
