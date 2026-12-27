# Native Rust row storage roadmap

`seekrust` is the intended product mainline. P0 records the production paths at
`7a7d281dc675d5a707b42f160cb9c02027119d97`. The delivery reports record subsequent changes.
The scope covers the row store, its indexes, and the independent metadata KV
instance. Both instances use the same engine code and own separate state.

The [instance memory budget proposal](rust-storage-memory.md) covers shared
admission for optional storage data and the measurements needed before rollout.

Use the former product at `6e03f16f759b2f7e3c1f695b56c1cd7d46bc214f` as a
reference for behavior. All changes, tests and release decisions belong to
`seekrust`. Fresh deployments allow new formats. There is no branch
synchronization, binary compatibility or dual-backend requirement.

## M10 through M16 delivery report

[Atomic space publication](rust-space-publication.md) records the shipped
protocol, module responsibilities, tests and measurements through
`8f048672d`. Both engines use it for new deployments. The reports below
describe older revisions, including their earlier formats and startup scans.

## Macroblock metadata and paged SSTable indexes

This work follows M9. It applies to both storage instances. Production code
through `404ce19ae` targets fresh files. A reader checks `STLEAF02` for
inline data, `STROOT06` for one resident index page or `STTREE01` for the
two-level index. There is no upgrade reader for `STROOT05`.

### Implementation log

1. **Ownership, 0f5d8baa9.** [storage-io](../../../rust/storage/storage-io/src/block_object.rs)
   retains one ordered fragment chain per object. A single fragment reuses
   its allocation hold. Multi-fragment streams preserve logical order even
   when physical offsets decrease. Inline bounds moved to the SSTable.
2. **Packing, 5ae795274.** Each index page packs fence keys into one buffer
   with checked 32-bit offsets. The allocation table uses hashed identity
   lookups and shrinks after large reductions. Free runs still need address
   order for coalescing. Neither step changed the disk encoding.
3. **Paging, c0def9ba7 and 404ce19ae.** The [index writer](../../../rust/storage/sstable/src/index.rs)
   seals a leaf before exceeding 128 entries or 16 KiB of fence keys.
   An exceptionally wide key can occupy its own leaf. A single page stays
   in the root. Larger tables write checked leaf objects before publishing
   the root with upper fence keys and leaf references. Each leaf owns a
   batch of fragments. Opening one selected object gives it an independent
   hold, so reusing it in a merge does not retain unrelated siblings.
   Relocation reconstructs the index under the usual manifest protocol.

Recovery walks the leaves and validates data before enabling allocation.
It discards each decoded leaf after registering its fragments. The upper
index, physical membership, allocator slots, overflow references and
transaction metadata remain resident. Startup still reads all data
macroblocks and temporarily checks for duplicate identities. This reduces
steady-state metadata without guaranteeing constant memory or startup time.

Point lookups and forward and reverse scans propagate leaf I/O errors.
A cursor pins its current leaf even when the cache is full. The per-table
LRU competes for the existing per-file 4 MiB budget with microblock
directories. Eviction is local to a table. Another table can exhaust the
budget and force uncached reads. Active pins, temporary decoding and
allocator overhead fall outside this cache accounting. Fixed page counts
of 8 and 64 caused churn on larger random workloads and were removed.

### Measurements

Linux x86-64 release probes used 64 KiB blocks, 4 KiB microblocks, buffered
I/O, one committed version and 512-byte pseudorandom values. A counting
allocator summed live Rust heap requests against an opened-file baseline.
The table reports bytes per macroblock after recovery before lookups.
The single-row case measures per SSTable including its Arc, excluding the
preallocated vector of handles. These figures exclude SQL, tablet maps,
allocator rounding and temporary allocations. They are not process RSS.

| Rows | Key bytes | Macros | b0d9c1b20 | Ownership | Packing | Paging |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 131,072 | 8 | 1,102 | 423 | 231 | 213 | 102 |
| 524,288 | 8 | 4,406 | 436 | 244 | 212 | 102 |
| 131,072 | 128 | 1,192 | 543 | 351 | 327 | 98 |
| 8,192 single-row tables | 8 | 8,192 | 575 | 415 | 411 | 411 |

At 4,406 macros, root payload fell from 296,251 to 2,670 bytes.
Total encoded bytes including the new leaves rose from 287,847,467
to 287,852,416 before allocation rounding. Touching every macro with
a point read added 4,094,805 live bytes in the final build. Hash table
capacity, key distribution, fragmentation and the number of independent
tables affect these numbers.

Each point-read round repeated 4,096 deterministic random keys and checked
the values. The median of three warm round means at 4,406 macros was
16.96 µs on the baseline and 13.29 µs with paging. At 8,812 macros, two
paired trials in alternating build order produced baseline medians of
16.99 and 16.20 µs and paged medians of 16.28 and 22.80 µs. A separate
unpaired paged trial reached 28.04 µs. These short runs on a shared host
show a possible latency regression. They do not establish a throughput
gain. Keep cache miss costs and allocator state in future scale tests.

### Verification

Local Cargo runs covered 13 packages with 632 active tests passing and
16 ignored. Eight release layout tests and the native PostgreSQL recovery
suite passed, including startup, interrupted transactions, DDL, savepoints,
concurrent writes, WAL recycling and shutdown. Tests cover shared merges, cross-page range scans in both
directions, damaged evicted pages, recovery failure, object reuse and
relocation with a pinned reader. A focused mutation changed the leaf
partition predicate from `through <= i` to `through < i`. The cross-page test caught the
first incorrect lookup. The downstream seekdb_test pipeline is pending.
The expected SQL results for recovery, DDL, transaction visibility and
index reads are unchanged.

## M4 through M9 delivery report

The main database and metadata KV use the same implementation with separate
files and workers. These changes target fresh deployments. The old allocation
[experiment](rust-sstable-layout-experiment.md) and M1 through M3 measurements
below describe earlier revisions.

### Implementation log

1. **M4, a413be8d7.** [storage-io](../../../rust/storage/storage-io/src/extents.rs)
   allocates variable extents in 4 KiB units within one file. The normal
   macroblock target stays at 64 KiB. Single-fragment objects round up to a
   page. Streaming multi-fragment objects still allocate full blocks. First
   fit favors low addresses and coalesces adjacent holes. Memory scales with
   live allocations, outstanding holds and free runs. Finding a fit can scan
   many runs in a fragmented file. Recovery marks reachable extents before
   enabling reuse, avoiding a separate allocator log.
2. **M5, e627c54c3.** A single encoded leaf, its index, layout and transaction
   metadata can share the root page when they fit. Larger tables keep
   separate objects. This removes the two-block minimum for tiny tablets.
3. **M6, 3c8b6a91a.** A full verified macroblock read can register checksums
   and ranges for subsequent narrow lookups. A hit reads the aligned pages
   containing the selected child and verifies it. Scans, misses and ranges
   spanning children retain the full read path. Each file budgets 4 MiB for
   derived indexes excluding allocator overhead. Entries live with their
   owners. Exhausting the budget preserves correctness through full reads.
4. **M7, c42b597f5.** [SSTable merge](../../../rust/storage/sstable/src/rows/reuse.rs)
   can share unchanged macroblocks of an eligible single-version base and
   copy unaffected encoded children inside a changed macroblock. Overlaps
   go through the existing MVCC row merge. Pending transactions, overflow
   data or a missing eligible base can require a full rewrite. A 1,024-row
   test changes one key, checks sharing outside one macroblock, sends fewer
   than 16 rows through row processing and reopens both generations.
5. **M8, c7808a45f and fd5057c43.** Publication and recovery maintain history
   candidates. [Maintenance](../../../rust/storage/storage-engine/src/maintenance.rs)
   attempts checkpoint work first, then visits up to 64 candidates with
   soft limits of 100 ms and 16 MiB. It admits one oversized tablet for
   progress. Busy publishers can be skipped. Existing timed workers accept
   coalesced WAL and memory pressure notifications. Only the applied WAL
   position can advance a checkpoint.
6. **M9, c94025264.** [Space maintenance](../../../rust/storage/tablet-storage/src/space.rs)
   trims free suffixes with 4 MiB headroom. When holes occupy at least a
   third of the used span and reach 4 MiB, a pass considers up to 1,024
   tablets and relocates at most one SSTable into existing holes. The copy
   budget is at most 4 MiB before allowing for indivisible objects and the
   new root. Normal durable manifest replacement selects the new view.
   Readers holding the old view delay release. Shrinking can take multiple
   passes and can stall under sustained merge load or without suitable holes.
   File truncation works independently of hole punching.

### Validation and limits

* After scoped formatting in `b14a41998`, `6308bae6c` added process exits
  after copying, publishing and trimming. Recovery validated the selected
  data, subsequent allocation and another reopen. A held reader delayed
  shrink until release. The allocator test in `88031da82` compared 5,000
  operations against a page oracle and caught both deliberately broken
  exact-fit and neighbor-coalescing variants. Commit `4e77d801b` corrected
  benchmark accounting for page allocations and inline roots. Six release
  layout tests passed, including the tiny-table and range-read comparisons.
* Local Cargo tests across 13 packages passed 629 tests with 16 ignored.
  Bazel passed the SSTable, tablet-storage and KV suites and built the Rust
  dependency check. The release native PostgreSQL recovery suite exercised
  startup, interrupted transactions, LOBs, DDL, savepoints, concurrent
  writes, WAL recycling and shutdown. External seekdb_test regression
  remains pending. Physical changes preserve the expected SQL results for
  these scenarios. Local process exits do not simulate device power loss.
* A release probe created one million tablet IDs on Linux, wrote a
  one-byte key and eight-byte value per populated tablet, checkpointed,
  then reopened in a new process and verified IDs and values. These single
  observations used `c94025264` before pressure wakeups. Open time excludes
  subsequent verification. Peak verification RSS includes the harness and
  expected IDs. Disk figures use allocated file blocks for the main SSTable
  file only, excluding KV, WAL and metadata.

| Populated tablets | Checkpoint s | Open s | Verification peak MiB | Main SSTable MiB |
| ---: | ---: | ---: | ---: | ---: |
| 0 | 3.27 | 5.78 | 911.4 | 0.125 |
| 10,000 | 5.30 | 5.59 | 936.0 | 64.13 |
| 1,000,000 | 346.19 | 40.27 | 2,275.8 | 3,936.13 |

A second verification built with pressure wakeups at `6308bae6c` opened
the populated million-tablet directory in 48.56 s and checked all values
again. Peak RSS was 2,027.2 MiB. This run reused the existing files.

With 100,000 populated tablets, the earlier 12,500.07 MiB control fell to
416.13 MiB at M5. Checkpoint and open took 43.36 s and 10.34 s respectively.
The million-row checkpoint and process memory remain significant costs.
The file-size reduction alone does not establish a throughput improvement.

## M1 delivery report

The implementation through `a924fd087` covers P1 through P3. The P0 matrix
below remains a historical baseline. The M2 and M3 report covers P4 through P7.

### Contracts and changes

* **P1, 3e7a39c42.** [storage-row](../../../rust/storage/storage-row/src/lib.rs)
  owns ordered physical fields, validation, overlay, selection and encoding.
  Borrowed field visits use slices into the image or the layout. Transaction
  retains ownership of MVCC versions, shared bases and changed fields.
  Physical IDs are strictly increasing nonzero u32 values. Conversion rejects
  IDs outside the domain and reserves u32::MAX for the generation trailer.
* **P2, dc3c6491a.** [Layout records](../../../rust/storage/storage-engine/src/layout.rs)
  use prefix 3 followed by the big-endian tablet ID in the engine metadata
  tablet. SQL catalog keys use prefixes 0 through 2. The DDL transaction stages
  the table layout with its catalog edit and stages a tombstone on retirement.
  A replacement tablet gets its own key. Write revision fencing remains
  separate from row generation. A snapshot resolves a layout via ordinary MVCC
  and the returned layout owns its bytes. Restart uses the same checkpoint
  and WAL path as other rows. There is no second schema log or in-memory
  registry of all layouts.
* **P3, a924fd087.** [SQL writes](../../../rust/sql/row-store/src/mutations.rs)
  and [KV writes](../../../rust/storage/kv/src/write.rs) carry their ordered
  key separately. A complete value contains an eight-byte header, eight bytes
  per field plus payloads, and a twelve-byte generation field. KV uses a
  fixed binary key and non-null binary value. Its encoder allocates one
  output buffer and adds 28 bytes, including for an empty value. The stored
  value limit includes this framing so the public 16 MiB KV limit still works.
  Catalog records and secondary index primary-key references keep their own
  representations. Their callers explicitly select the corresponding decoder.
* The SQL writer re-encodes the complete before image under the current
  layout and sends assigned fields in ID order through `update_columns`.
  This supplies newly added fields on the first update of an old row and
  preserves the before image for replay and change streams. WAL still carries
  that before image. Large unchanged values can still contribute to redo.
  Key changes follow the executor's delete and insert path.
* [Layout::visit](../../../rust/storage/storage-row/src/layout.rs) checks
  writer generation and column lifetimes. Explicit NULL and empty bytes
  survive independently. Missing historical fields use the original default.
  The SQL binding path derives the same layout from the catalog definition.
  A storage job can load it directly with `physical_layout(tablet, snapshot)`.
  Jobs that must resume at an old snapshot still need a durable snapshot hold.
  The M1 byte-preserving flush and compaction paths required no layout lookup.
* **Checkpoint correction, 7a56741e2.** The first million-layout run published
  the metadata tablet but exhausted the one-second maintenance budget before
  eviction completed. Explicit checkpoint now permits eviction to finish.
  Background maintenance keeps its per-tablet budget. Both still check
  publication coverage before advancing recovery.

Fresh databases are required for the changed catalog, SQL row and KV formats.
M1 supports current native SQL types and ADD/DROP operations. It adds no
ALTER DEFAULT or type-conversion syntax. Physical history retains closed
column descriptions for the life of a layout so old images stay readable.
M1 SSTables held one framed value cell. M2 and M3 replaced that format for
SQL and KV tables with a registered physical layout.

### M1 measurements and verification

A release probe created one million empty tablets, up to 128 per transaction.
The second variant also staged a two-column signed layout per tablet. Each
variant used a fresh directory, explicit checkpoint and a separate process
for reopen. The probe verified all tablet IDs and sampled 20 layout records
at intervals of 50,000. These were direct storage operations on a shared
Linux host, one run per variant, with the OS cache retained.

| Variant | Create s | RSS after create MiB | Checkpoint s | Reopen s | RSS after reopen MiB | Directory MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Empty tablets | 9.70 | 526.3 | 4.36 | 6.88 | 813.8 | 289 |
| Empty tablets with layouts | 15.65 | 798.3 | 4.59 | 6.52 | 860.2 | 364 |

Registration added about 272 MiB of resident memory before checkpoint and
75 MiB of directory allocation. Reopen RSS includes expected IDs. The
individual timings do not establish a speed advantage. This test excludes
SQL catalog creation and populated user tablets.

The native PostgreSQL recovery suite covered concurrent writes, savepoints,
old readers across DDL, index lifecycle, LOBs, WAL recycling, process crashes
and restart. The mixed-layout server test decoded values 7, 9 and 13 directly
from a recovered layout after flush and history compaction. A separate test
checks original default 3 with current default 7 and explicit NULL. A temporary
mutation replacing a missing value with NULL failed the replacement-column test.
Bazel built the native row, row-store and KV libraries and checked crate dependencies.

The final Cargo run passed 265 tests. Reproduce it from the workspace root.

```sh
cargo test --locked --offline -p server -p storage-engine -p tablet-storage -p sstable \
  -p row-store -p storage-row -p transaction -p kv -p storage-metadata \
  -p catalog-metadata -p native-catalog
```

## M2 and M3 delivery report

The [follow-up layout experiment](rust-sstable-layout-experiment.md) measures
point reads, small-table allocation, memory use and reclamation costs.

These measurements and checks cover the Rust storage changes through
`5ec2a47c3`. The older P0 and M1 sections describe their respective revisions.
Use fresh databases with the new SSTable layout and block geometry.

### Implementation log

* **P4, 292c9f210.** A single framed cell forced readers to open unrelated
  overflow objects. The [row writer](../../../rust/storage/sstable/src/rows.rs)
  now stores the key with its version, a row tag with the generation, and a
  cell per non-key physical column. NOP, NULL and delete have separate meanings.
  Oversized values have separate references. The root owns the physical layout
  and overflow references. SQL flush reads the durable physical layout after
  freeze. KV supplies its fixed layout. Compaction uses the newest input layout.
  Opaque records and restored single-cell images remain readable. Ordinary
  blocks use 64 KiB and oversized objects can span blocks.
* **P5, 3f4420c1a and 5ec2a47c3.** A cursor used to switch between keys and
  values mid-scan. KV now offers separate key, value and pair iterators on
  one pinned view. The SQL executor collects input slots from filters and
  projections for serial primary scans and secondary lookups. Each SSTable
  resolves the IDs to ordinals once. Reads that need every live value can
  skip projection when the layout has no dropped columns. A partitioned
  executor scan still requests a full row. Index records retain their own
  key representation.
* **P6, 772375d66.** [BlockPolicy](../../../rust/storage/sstable/src/codec.rs)
  applies at flush and merge. It allows Flat, Encoding or Selective with
  compression off, Zstd or zlib. The default tries Encoding and Zstd.
  Encoded data must beat Flat including the envelope. Compression must
  further reduce size. A child records its actual format. Children outside
  256 B to 64 KiB stay Flat. Tombstones and out-of-row references skip
  column encoding. Encoded children have at most 128 columns and 4,096
  cells. Decompression uses one reusable buffer of at most 64 KiB per
  macroblock scan. String reconstruction is capped at 128 KiB per projection.
  Projected PAX reads still decompress a whole selected child.
* **P7, 567a948e7 and 5ec2a47c3.** Installing a major cutoff now rewrites
  the tablet and publishes its roots, history floor and cutoff together.
  The same rewrite retains the visible anchor per key at both the floor and
  the major cutoff, along with pending writers that still require resolution.
  This is an explicit operation. Regular history maintenance can consolidate
  four or more tables independently of a floor change. The rewrite still
  covers the entire tablet. Recovery opens the selected physical roots before
  the server validates live SQL catalog references.

### Matched release measurements

The same shared Linux host ran M1 at `882f5abc6` and the candidate, each with
a fresh directory, default durability, eight libpq clients and 1,024 keys
holding 512-byte values. Every lookup checked the payload. Each of three
resident rounds issued 65,536 reads. Each of three rounds after verified
flush and process restart issued 1,024 reads. Medians below use process
CPU and RSS. The range is the minimum and maximum throughput. Device
read bytes remained zero in these runs. An earlier restart without a
confirmed flush was excluded because WAL replay populated memory.

| Build and phase | Reads/s (range) | p50 / p99 µs | CPU µs/read | RSS MiB | Threads | Process bytes/read |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| M1 resident | 121,486 (116,191–122,051) | 54.74 / 222.97 | 33.9 | 8.9 | 10 | 0 |
| M2/M3 resident | 125,661 (118,202–128,751) | 52.95 / 221.82 | 31.9 | 9.3 | 10 | 0 |
| M1 reopened | 456 (371–539) | 16,295 / 33,502 | 10,361 | 14.1 | 7 | 8,404,992 |
| M2/M3 reopened | 38,006 (35,935–42,768) | 165 / 430 | 146 | 10.0 | 7 | 131,072 |

The resident ranges overlap. The reopened difference includes the smaller
allocation unit and the changed row format. A separate serial test advised
the OS to evict only the test database's main SSTable file before each read.
All 40 reads per build registered device reads. Median latency fell from
15.93 ms to 0.55 ms and median device bytes from 8.5 MiB to 128 KiB.
The next 40 reads without eviction incurred zero device reads. Device
firmware caches and host contention were uncontrolled.

A direct probe populated 1,000 tablets with one byte of key and eight bytes
of value each. M1 allocated 8038.7 MiB and the candidate allocated 142.2 MiB,
including 125.1 MiB for the main SSTable file, 16 MiB of main WAL and
1 MiB of KV WAL.
A separate million-tablet run populated the first 1,000, checkpointed in
4.14 s and reopened in 7.73 s with 924.4 MiB RSS including expected IDs.
The probe compared all IDs and all 1,000 values. A second database was
killed 0.8 s into checkpoint after those commits. Recovery checkpointed
without rewriting the user rows through the client, then two separate
processes verified every ID and value. The candidate direct probes used the P6
build and no per-tablet SQL schema registration. Only allocation is compared
for the tiny-table probes because their release optimization profiles differed.

### Codec costs

The [36 policy and data combinations](rust-row-storage-codecs.csv) use 64
rows per child and 200 iterations per operation. Seal starts with an existing
Flat child. Open requests the key and signed value and checks a negative
integer. Wall time is in ns per block. Combined throughput divides 64 by
the sum of seal and open times in seconds. A temporary counting allocator
measured peak additional live Rust heap and allocation calls for one seal
and one cold open. The CPU column uses Linux thread scheduling time.
The allocator adds overhead and excludes native codec allocations. The
decompression column reports reusable capacity. Separate correctness tests
compare every cell, including NULL, then reopen all nine policies and compare
100 rows in reverse order.

For repeated payloads, Encoding with Zstd stored 280 B from 7,300 B.
Flat with Zstd stored 526 B and used much less CPU. The encoding candidate
made 1,373 Rust allocations while sealing this sample. Reducing that cost
is a follow-up for write-heavy workloads. The policy is a size heuristic,
with no claim to select the cheapest codec for every workload.

### Verification log

* The projected history test split a base image and city and age patches
  across memory and disk. It checked an older snapshot, a delete and an
  insert with NULL while maintenance ran, then exercised concurrent SQL and
  KV writes. A damaged second overflow value failed a full read while the
  first column remained readable. An isolated mutation selecting every
  column failed the projection test. Instrumentation on the mixed KV scan
  observed zero extra point lookups across the three fixed iterators.
* A separate instrumented storage-engine build terminated a subprocess on
  either side of WAL persistence, block sync, root commit, checkpoint
  selection and physical retirement. All ten cases reopened twice with a
  checkpoint between opens and verified 100 keys and retirement where
  applicable. These simulate process loss. Power loss and torn sectors
  require separate testing. The in-tree cross-tablet test also reopens
  twice. The server startup suite separately rejects missing live table and
  index roots.
* Bazel built row-store, executor, KV and storage-row and validated crate
  dependencies. Native PostgreSQL recovery passed with the release server,
  including DDL, LOBs, savepoints, concurrent writes and WAL recycling.
  Cargo passed 624 tests. Nine external block fixture tests lacked captures.
  The ignored codec measurement ran separately in release mode. An earlier
  parallel run observed zero requests awaiting retirement in
  `publish_submits_without_a_progress_thread` where the test expected one.
  It passed 20 isolated runs and the complete four-thread rerun. The
  intermittent failure remains unexplained.
* Downstream regression coverage remains pending. The native cases exercise
  projection, DDL, restart, pending transactions and reclamation. Their SQL
  result and visibility expectations remain unchanged. No external
  `seekdb_test` pipeline was submitted from this local-only branch.

```sh
cargo test --locked --offline -p server -p storage-engine -p tablet-storage -p sstable \
  -p row-store -p storage-row -p transaction -p kv -p storage-metadata \
  -p catalog-metadata -p native-catalog -p executor -p scalar -p micro-block \
  -p compression -p wal -p storage-io -- --test-threads=4
cargo test --locked --offline --release -p sstable measure_child_formats -- --ignored --nocapture
```

## P0 findings

The first integration gap occurs before the codecs. SQL writes a positional
row. The transaction engine also understands a different, sparse column format.
The native SSTable writer packs the entire value into one Flat cell. A codec
can only choose a dictionary for a SQL column once it sees that column.

The following table tracks reachable behavior. **Active** means the native
path used the capability at P0. **Partial** identifies a specific limitation.
**Library** means the primitive exists outside the native SSTable path.
**Missing** identifies work required for the target behavior. A status covers
only the behavior named in its row.

| Capability | Native evidence and gap | Acceptance on seekrust |
| --- | --- | --- |
| Keys and hidden version data | **Active**. [SSTable keys](../../../rust/storage/sstable/src/key.rs) escape binary keys and identify pending versions. [SQL keys](../../../rust/sql/row-store/src/table.rs) normalize signed integers. | P1/P4 preserve total order, prefix bounds, embedded zeroes, signed extremes, compound index suffixes and statement order across restart. |
| Column identity and historical rows | **Partial**. [RowStore](../../../rust/sql/row-store/src/table.rs) decodes generations and column lifetimes. Its index API takes u64 IDs. [Fields](../../../rust/storage/storage-row/src/lib.rs) consumes ordered u32 IDs. | P1 demonstrate lossless identity or checked rejection at every boundary. A reused name cannot inherit a dropped column's data. |
| Durable physical schema | **Missing** for independent multi-column decoding. [Transaction](../../../rust/transaction/transaction/src/txn.rs) checks a minimum write version. That check cannot describe the columns of an old row. | P2 replay DDL and reopen, flush and compact without SQL catalog lookups. Check old and new readers across concurrent DDL. |
| Per-column changes | **Partial**. [SQL mutations](../../../rust/sql/row-store/src/mutations.rs) send full before and after images. [ResidentImage](../../../rust/transaction/transaction/src/mvcc/image.rs) shares bases and patches. A delta currently requires each changed ID in the base. | P3 update a newly added column on an old row. Compare full writes, patches, index entries, rollback, [change events](../../../rust/transaction/transaction/src/change_stream.rs) and replay. |
| Pending rows and flush | **Active**. [Publication](../../../rust/storage/tablet-storage/src/publication.rs) resolves pending and committed deltas against different bases before writing. Pending tables bind transaction outcomes. | P3/P4 flush before transaction end. Commit, abort or crash without a decision. Verify visibility before and after recovery and eventual outcome reclamation. |
| Multi-column blocks and overflow | **Partial**. [Row writer](../../../rust/storage/sstable/src/rows.rs) emits key, tag and one inline or overflow value. | P4 inspect real data blocks for separate columns. Read a small field beside two large fields without opening either overflow object. Verify replacement, deletion and reclamation. |
| Point, batch and range reads | **Partial**. [TabletScan](../../../rust/storage/tablet-storage/src/lib.rs) keeps stream positions. Switching from keys to values can issue get_many. [KV](../../../rust/storage/kv/src/cursor.rs) and [metadata](../../../rust/storage/storage-metadata/src/lib.rs) expose mixed cursors. | P5 migrate both callers. Check forward and reverse bounds, limits, own writes, concurrent flush and stable snapshots. Count extra point lookups and repeated page scans. |
| Projection and version fusion | **Partial**. Empty transaction projection means all fields. [Block projection](../../../rust/storage/micro-block/src/read.rs) returns borrowed or decoded cells by ordinal. [Row merge](../../../rust/storage/tablet-storage/src/row_merge.rs) selects visible sources. | P5 compare every projected result with a full read at the same snapshot. Test zero value columns, explicit NULL, repeated requests, reordered columns and delete barriers. |
| Encoding | **Library**. [BlockWriter](../../../rust/storage/micro-block/src/write.rs) supports Encoding and Selective. Native data blocks use FlatWriter. | P6 exercise raw, constant, dictionary, RLE, integer base differences, string differences, hex packing, prefixes, equal columns and substrings. Inspect chosen codecs and compare projections after reopen with Flat. |
| Compression and integrity | **Library** for [Zstd and zlib](../../../rust/libraries/compression/src/lib.rs). [Block objects](../../../rust/storage/storage-io/src/block_object.rs) already validate fragments. | P6 test off, Zstd, zlib, incompressible input, corrupt lengths, checksum failures and bounded decompression. Verify actual bytes read separately from decoded cells. |
| Flush, consolidation and retention | **Partial**. [Flush](../../../rust/storage/tablet-storage/src/flush.rs), [history compaction](../../../rust/storage/tablet-storage/src/history.rs) and major baseline publication exist. A baseline marker alone proves no physical rewrite. | P4/P7 demonstrate memory flush, incremental consolidation, baseline construction and history reclamation separately. Check visible versions, pending outcomes and space reclaimed after old views close. |
| Checkpoint and restart | **Active** for current formats. [Checkpoint](../../../rust/storage/storage-engine/src/checkpoint.rs), [startup](../../../rust/storage/storage-engine/src/startup.rs) and [manifest](../../../rust/storage/tablet-storage/src/sstable_manifest.rs) govern durable selection and replay. | Every persistent change ships with recovery. P7 interrupt each publication boundary and verify both instances, including metadata needed to bootstrap the main engine. |

### Reference evidence

Use `git show <reference-sha>:<path>` with the pinned revision above. These
paths explain which behaviors to test even after the branch name disappears.

* Under `src/storage`, `access/ob_table_read_info.cpp` maps requested columns
  and extra version keys. `ob_storage_schema.cpp` preserves original defaults.
  `compaction/ob_partition_merge_fuser.cpp` uses the original default row to
  complete missing values during major fusion.
* `compaction/ob_partition_merger.cpp`, `tx_table/ob_tx_ctx_table.cpp`,
  `tx_table/ob_tx_data_table.cpp` and `checkpoint/ob_checkpoint_executor.cpp`
  identify separate concerns for pending writes, durable outcomes and replay.
  Verify those outcomes with the native checkpoint design.
* Under `src/storage/blocksstable`, `ob_macro_block_writer.cpp` selects the
  microblock writer and seals compressed blocks. `ob_macro_block.cpp` keeps
  the original bytes when compression fails to shrink the payload.
  `encoding/ob_micro_block_encoder.cpp` already calls Rust. Comparing
  `rust/micro-block/src/{read,write}.rs` there with the native codec sources
  shows only CRC32C import changes. This establishes codec availability.
  End-to-end encoding still requires the P4 and P6 tests.

## Architecture decisions and delivery order

### M1. Physical rows and transactions

**P1. Specify column access before moving code.** Start with a single SQL row
and a two-column KV row. Trace insert, patch, null, projection and delete
through both. Preserve borrowed slices, shared bases and batch-owned decoded
buffers. Keep the key ordering representation independent of value encoding.
Define all fields, no value fields and selected IDs explicitly. Translate IDs
to ordinals once per layout. Keep output order separate from sorted lookup IDs.
Extract a small shared crate only for definitions used across real boundaries.
Measure allocations per row. Keep WAL and disk bytes unchanged in P1.

**P2. Publish physical layouts with DDL.** SQL owns names, expressions and
constraints. Storage needs stable IDs, physical representations, ordering,
lifetime and the original missing-value rule. Bind layout identity to the
tablet incarnation. Commit catalog changes and the durable layout decision
atomically. Reuse the transaction durability path. A frozen job must capture
its target layout while protected. Persist the identity and a recoverable
description before dropping its last live reference. Account for mixed
generations within a single freeze. Check readers, jobs, roots, checkpoints
and replay before reclaiming descriptions. Measure sharing across a million
empty tablets before choosing inline or shared metadata.

Test an old row, ADD with default 3, a later default of 7, an explicit NULL
and a first update to 9. Expect 3 for the untouched old row, 7 for a new
omitted value, NULL for the explicit write and 9 after the update. Repeat
after freeze, consolidation and restart. Also drop and recreate the same
column name and race an old writer against DDL. Pin the permitted type
conversions and reject unsupported conversions before publication.

**P3. Connect writes and replay.** Reuse the transaction image machinery.
Distinguish a missing patch field from an absent historical column. Stop
inheritance at delete or a new insert. Make row layout explicit for catalog
bytes, secondary index entries and KV values. Arbitrary bytes can resemble a
row header. Preserve full-image and patch semantics for WAL and change streams.
Keep SQL index mutations atomic with the row. KV uses a fixed layout through
the same interfaces. Test an unchanged indexed column and a changed one.

### M2. Physical storage and reads

**P4. Write independent Flat cells first.** Keep version ordering and pending
transaction identity. Map each stored layout to the reader's requested IDs.
Implement column-level overflow ownership and crash-safe root installation.
Track two independent IO problems here. Measure allocated bytes for tiny
tables and bytes fetched per point read. Compare smaller allocation units
and independently verifiable read ranges before changing block geometry.
Preserve maximum key and value sizes and corruption detection.

**P5. Fix selection at cursor creation.** Migrate mixed cursor users and their
tests in the same change. Preserve one pinned view and both stream positions.
A values-only output still needs keys for merging. A count still needs
visibility and any filter columns. Exercise a base at 100, a city change at
110 and an age change at 120 split across memory and disk. A snapshot at
115 sees the new city and old age. A delete at 130 and insert at 140 must
never inherit values from 120. Verify actual field visits, overflow opens,
point probes and allocations. Include any dependencies of cross-column codecs.

### M3. Encoding and operational acceptance

**P6. Enable encoding and compression independently.** Compare Flat and encoded
blocks with each compression setting. Record CPU, peak scratch bytes, size
and throughput for sorted, repeated, random and wide values. Bound decode
allocation before trusting stored lengths. Keep borrowed results valid through
buffer reuse. Whole-block decompression can still read every compressed byte
for a single requested column.

**P7. Validate the combined lifecycle.** P2 and P3 can proceed after P1 once
they agree on layout identity. P4 needs both. P5 and P6 can proceed independently
after P4. Run their combined matrix before removing temporary paths. Inject
crashes before and after WAL durability, block sync, root publication,
checkpoint selection and retirement. Reopen twice, compare against committed
history and check that no selected root references reclaimed data. Test a
pinned old reader during maintenance. Exercise SQL and KV concurrently with
independent budgets. Verify storage can recover without consulting SQL and
test the instance's catalog consistency checks separately.

## Performance and verification record

These historical release measurements provide starting points. Use fresh
databases for format changes. Run matched control and candidate builds on
the same host with identical durability settings. Report repetitions,
dispersion, latency percentiles, CPU, RSS, threads, allocated space and IO.
Check returned values after reopening. Set regression budgets from matched
runs before accepting each performance change.

| Revision and workload | Recorded result | Follow-up |
| --- | --- | --- |
| a345ec178, Linux NVMe, 8 libpq clients, 1,024 keys, 512 B each, three runs | Median 100,002 point reads/s in memory and 548/s after flush and process restart. 8.016 MiB of process rchar per query with zero device read_bytes in the latter run. | P4 measure warm and cold reads independently. P5 measure decoding work. |
| a345ec178, direct engine, one-byte key and eight-byte value per nonempty tablet | 1,000 nonempty tablets allocated 8,840.3 MiB across the directory. One million empty tablets opened in 6.610 s at 851.3 MiB probe RSS including expected IDs. | P2 measure layout overhead. P4 separate SSTable allocation from WAL and metadata. |
| 327894624 and 7a7d281dc, one million empty tablets then one write each to the first 1,000 | Explicit checkpoint fell from 437.884 s to 13.218 s. The latter included 11.472 s of flush. Reopen took 10.872 s. | P5 retain one large traversal of covered keys. P7 verify every tablet ID and all 1,000 values after interrupted checkpoint. |

The historical probes used shared hosts and retained OS page cache. These
figures establish neither current throughput nor a device bandwidth limit.
The M2 and M3 report adds cold-read results and per-codec costs. Sustained
compaction under load and a fully populated million-tablet run remain unmeasured.

P0 verification at the native revision above used the following command.

```sh
cargo test --offline --locked -p micro-block -p compression -p sstable -p tablet-storage -p row-store -p kv
```

135 tests passed, including the SSTable integration case. Nine microblock
fixture tests were ignored by default. RowStore registered zero tests in this
command. SQL protocol, DDL races and fault injection require separate runs
when the corresponding paths change.
