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

## Experiment with shared version chain storage

At `52c37ef241`, an isolated prototype reused the MemTable index, dense
slots, version representation and descending unlink operation. It changed
how the chains were allocated within one generation. Each slot held either
the existing `Arc<Mutex<Versions>>` or an index into a shared array of those
mutexes, owned via `Arc<Box<[Mutex<Versions>]>>`. Keys and values kept their
own reference counts. No array cells were reused.

The input matched the 131,072-key example above. To reproduce the order,
start with ascending big-endian keys from zero. Shuffle backwards with
Fisher–Yates using a 64-bit xorshift state seeded with 137. For each index
`i` from the last down to one, XOR the state successively with itself
shifted left 13, right 7 and left 17 bits. Swap with `state % (i + 1)`.

The table reports live jemalloc usable sizes in MiB relative to an empty
active table. After freezing and dropping the cursor, the probe simulated
eligibility by insertion position.
It kept every second chain, then every hundredth chain, then the first.
Each pass detached at most 256 versions per batch. The prototype emptied
each detached cell after releasing the index latch. One exported key and
value survived all passes. The measurements after freeze include small
fixed generation and index costs.

| Chains per allocation group | Full | 50% left | 1,311 left | One left |
| --- | ---: | ---: | ---: | ---: |
| Individual | 43.655 | 23.636 | 0.459 | 0.002 |
| 8 | 42.155 | 27.136 | 0.975 | 0.003 |
| 64 | 41.717 | 26.698 | 4.896 | 0.006 |
| Entire generation | 41.655 | 26.636 | 7.375 | 7.002 |

With 64 chains per group, live allocations fell from 410,704 to 283,728.
Each mutex and its inline version occupied 56 bytes, down from 80 bytes
including the individual allocation and its rounding. The slot grew from
24 to 32 bytes. Including shared ownership overhead, the saving was 15.5
bytes per key at full slot capacity. With 65,537 keys and nearly half the
slots vacant, the saving fell from 4.44% to 1.99%.

Placement determined when that saving disappeared. Keeping the first
1,311 positions together left 0.452 MiB in the 64-chain design. Spacing
them out left 4.896 MiB. Deferring value destruction until the group died
raised the latter to 17.498 MiB. With one group for the generation and
deferred destruction, the last chain kept 27 MiB live.

The version budget bounds logical work. Dropping the last handle still
visits every cell in its array, even after all values were cleared. In
12 fresh processes per layout, the median time to unlink and destroy the
last entry was 0.25 µs individually, 0.59 µs with 64 cells and 139 µs with
one array for the generation. These timings cover one specific batch,
including the final destructor outside the latch.

Separate release builds without allocation tracking measured the same
shuffled inserts and random successful lookups. Each layout ran once per
round for 12 rounds in rotating order. Each reader held an index read guard,
warmed up with 4,096 lookups and then locked a chain and checked a value
byte per lookup. The timed loops did 524,288 lookups with one worker and
4,194,304 total with 128 workers. Rates are medians in millions of keys/s.

| Chains per group | Single writer build | One reader | 128 readers |
| --- | ---: | ---: | ---: |
| Individual | 3.89 | 2.39 | 146.15 |
| 8 | 3.95 | 2.38 | 140.82 |
| 64 | 4.00 | 2.34 | 139.98 |
| Entire generation | 4.04 | 2.42 | 143.08 |

The largest group built faster in all 12 pairs but won only five pairs
with 128 readers. These are index microbenchmarks. They bypass transaction
visibility checks, writer admission, WAL, SQL and concurrent reclamation.
They cannot establish end-to-end throughput or RSS changes.

Keep independent chain ownership. It lets the reclaimer use
`Arc::get_mut` to prove that no writer holds another handle to a given
chain. A shared reference count describes an entire group and loses that
proof. The modest gain on a full table does not justify a new ownership
protocol or the cost of sparsely occupied groups.

A physical reader is a separate lifetime constraint. On the unmodified
engine with one or 128 writers, holding a physical reader across flush
kept all 35 MiB of row charges until reader release and maintenance.
A logical snapshot alone allowed the full charge to be removed at flush.
All six checks, including controls with neither pin, read back all rows.
The synthetic sparse survivors above model partial eligibility after the
cursor is gone. They do not describe a reader pinning part of a generation.
