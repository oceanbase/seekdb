# Native Rust row storage roadmap

`seekrust` is the intended product mainline. P0 records the production paths at
`7a7d281dc675d5a707b42f160cb9c02027119d97`. The M1 report records subsequent changes.
The scope covers the row store, its indexes, and the independent metadata KV
instance. Both instances use the same engine code and own separate state.

Use the former product at `6e03f16f759b2f7e3c1f695b56c1cd7d46bc214f` as a
reference for behavior. All changes, tests and release decisions belong to
`seekrust`. Fresh deployments allow new formats. There is no branch
synchronization, binary compatibility or dual-backend requirement.

## M1 delivery report

The implementation through `a924fd087` covers P1 through P3. The P0 matrix
below remains a historical baseline. P4 through P7 are pending.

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
  The current byte-preserving flush and compaction paths need no layout lookup.
* **Checkpoint correction, 7a56741e2.** The first million-layout run published
  the metadata tablet but exhausted the one-second maintenance budget before
  eviction completed. Explicit checkpoint now permits eviction to finish.
  Background maintenance keeps its per-tablet budget. Both still check
  publication coverage before advancing recovery.

Fresh databases are required for the changed catalog, SQL row and KV formats.
M1 supports current native SQL types and ADD/DROP operations. It adds no
ALTER DEFAULT or type-conversion syntax. Physical history retains closed
column descriptions for the life of a layout so old images stay readable.
SSTables still hold one framed value cell. Independent column IO, cursor
projection pushdown, block encoding and compression belong to later milestones.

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

## P0 findings

The first integration gap occurs before the codecs. SQL writes a positional
row. The transaction engine also understands a different, sparse column format.
The native SSTable writer packs the entire value into one Flat cell. A codec
can only choose a dictionary for a SQL column once it sees that column.

The following table tracks reachable behavior. **Active** means the native
path uses the capability today. **Partial** identifies a specific limitation.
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
Cold-cache results, steady-state compaction, per-codec costs and an all-populated
million-tablet run remain unmeasured.

P0 verification at the native revision above used the following command.

```sh
cargo test --offline --locked -p micro-block -p compression -p sstable -p tablet-storage -p row-store -p kv
```

135 tests passed, including the SSTable integration case. Nine microblock
fixture tests were ignored by default. RowStore registered zero tests in this
command. SQL protocol, DDL races and fault injection require separate runs
when the corresponding paths change.
