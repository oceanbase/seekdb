# Migrating tablet storage to Rust

Rust is the target storage owner for new deployments. The migration starts with ordinary row-store tablets and extends to auxiliary tablets, compaction, backup and restore, and standby replay.

## Cutover criteria

Migrate each supported storage capability together with its state owner, production entry points, and recovery path. Verify SQL results, transaction visibility, uniqueness, crash recovery, standby replay, and resource lifetimes. Compare throughput, latency, and memory on equivalent workloads. Fresh deployments can use a new disk format, cache layout, and compaction strategy.

SQL supplies typed keys, range bounds, row batches, and statement snapshots. Rust owns physical reads, writes, version merging, root publication, and reclamation. Keep C++ changes at that boundary and in the callers moving to it. When the last caller moves, delete the old implementation and its callbacks in the same delivery. Fix the SSTable backend when a remaining supported workload needs a correctness fix.

The Rust row store uses its own KV layout. The existing SSTable codecs, row planner, and index-tree adapters serve the old backend. Their byte layout and cache policies do not define migration requirements. For each remaining dependency, identify the supported SQL or operational workload that reaches it, including restore, diagnostics, and background jobs. Move the workload to the Rust tablet API, or remove the mode and its configuration if the caller audit establishes that it has no supported consumers. Once fresh deployments have full coverage, remove the SSTable backend, the Rust adapters that only serve it, and the storage-owner selection flag together.

For the ordinary row store, switch point and range reads, physical uniqueness checks, flush, root installation, and restart together for the same tablet. For full-text, spatial, and vector indexes, verify build, update, query, restart, and standby as one capability. `SAMPLE BASE` and `SAMPLE INCR` have SQL regression coverage on the native path. Keep the SSTable sampling path until its remaining tablet callers move. An optional optimizer path can use a SQL fallback when it preserves results and workload performance.

`MICRO_INDEX_CLUSTERED` controls microblock index placement for SSTables. When a table uses Rust storage, its data and indexes use the Rust layout regardless of this option.

SQL `SAMPLE BLOCK` over all data uses the Rust tablet read handle. It samples disjoint primary-key intervals from the leaf pages of its pinned B+ tree, combines adjacent selections, and reads the intervals through the regular MVCC scan. All versions of a key stay in one interval. The same seed repeats the selection for the same physical layout. A range without published leaf data reads all visible rows. Block sampling also supports the base and incremental row scopes.

The SQL DDL block-sample operator disables sampling when it opens with a local transaction snapshot. Storage requires that snapshot and rejects DDL block-sample requests. The old storage iterator and its exact block-count helpers have been removed. DDL execution still uses the SQL operator's existing scan flow.

`SAMPLE BASE` reads the installed major baseline. `SAMPLE INCR` reads the changes since that baseline, including visible transaction changes, and excludes untouched baseline rows. An updated row includes its unchanged columns, and a deleted row is absent from the incremental results. A minor freeze preserves these results. Rust uses the installed major baseline and the statement snapshot to select the row scope. Incremental reads merge the selected physical keys with visible resident changes. Ordinary flush advances physical coverage independently of the baseline.

The major scheduler installs a Rust tablet baseline after physical publication and any required major statistic are complete. The Rust history floor is capped by the oldest unfinished major freeze while tablet baselines are being installed. History compaction retains the newest version at or below the installed baseline in addition to the usual snapshot-floor version. Tablet images carry the baseline when the receiver's replay cutoff includes it.

When Rust tablet storage is enabled, a newly created table can use Rust for its local full-text indexes and document ID mappings. Adding a local full-text index to a Rust-owned table also uses Rust for the new auxiliary tablets. The full-text DDL keeps its existing build order and SQL row projection. Each auxiliary tablet uses the generic Rust backfill to install snapshot rows and replay concurrent changes before the index becomes available. Rust counts visible documents at the statement snapshot. Major compaction passes the token-frequency column ID to Rust and waits for the sum at the major cutoff. Rust builds the sum in bounded steps from a pinned physical view and selects the latest applicable sum by SCN on read. BM25 retains its existing scoring rules and uses the Rust statistic for a Rust posting tablet. A standby image carries sums through its replay cutoff and installs them with the tablet root.

Local multi-valued indexes use the same tablet and backfill APIs. SQL expands JSON arrays and evaluates membership predicates. Rust stores the resulting scalar keys and document ID mappings. Rust enforces element uniqueness during DML and online backfill.

Eligible spatial indexes also use the Rust tablet and backfill APIs. SQL computes the index keys and applies bounding-rectangle and precise geometry predicates. This covers local indexes on partitioned and unpartitioned tables and the colocated storage of a global index on an unpartitioned table.

Eligible IVF_FLAT, IVF_SQ8 and IVF_PQ indexes use Rust tablet storage for centroid rows, quantization metadata, vectors or codes by cluster, and primary-key mappings. Online DDL still runs the existing vector training tasks. It stages their output rows with the generic Rust backfill and publishes them after the training workers succeed. The native scan applies the existing hybrid sampling filter to visible rows during training. Rust publishes the new roots through WAL without an SSTable write or merge for those tablets.

Eligible HNSW indexes use Rust tablet storage for both ID mappings, the delta buffer, index IDs and graph snapshots. Online DDL reserves vector IDs through the existing tablet sequence service. The graph builder streams serialized parts to the same Rust backfill as IVF. Background refresh writes through the tablet transaction API, and reads reopen the snapshot through the ordinary tablet scan.

Eligible hybrid vector indexes also place the embedding log and embedding data in Rust tablet storage. Online DDL sends completed embeddings to the same Rust backfill used by other vector indexes. The Rust writer batches the rows and publishes the root after the last worker succeeds. A local embedding fixture verified the stored vector distances before and after restart on both storage backends.

For row estimates, the storage estimator asks Rust for the visible row count of a whole tablet or of encoded key ranges. Rust uses the same pinned physical data and resident changes as execution. It checks the first byte of each selected physical record for its value or deletion tag. For an overflow value it reads the first overflow page only. Counting does not assemble sparse rows. When the row budget is exceeded, the optimizer can use a partial range count as a lower bound or fall back to its regular estimate. SQL backfill passes along the expression metadata describing whether a value already carries a LOB header. The row encoder uses it to store one locator header for vector payloads.

## Where the boundary is today

| Operation | Rust-owned tablets | Tablets on the SSTable path |
| --- | --- | --- |
| SQL read | C++ translates ranges and datums. Rust pins the installed root and transaction view and combines their rows. [SQL read entry](../../../src/storage/access/ob_multiple_merge.cpp) | C++ selects the physical SSTables and opens their iterators. [LS tablet service](../../../src/storage/ls/ob_ls_tablet_service.cpp) |
| SQL write | C++ supplies the tablet batch. Rust probes the pinned root for duplicates and applies mutations through the transaction engine. [Write entry](../../../src/storage/ls/transaction_api.cpp) | C++ checks SSTable keys when required and submits mutations to the same Rust transaction engine. [Write entry](../../../src/storage/ls/transaction_api.cpp) |
| Freeze and reclamation | C++ schedules work. Rust writes committed rows, publishes their coverage, and reclaims eligible versions. [Freeze entry](../../../src/storage/ls/ob_ls.cpp) | C++ drives SSTable construction and installs the new table set. Rust supplies the frozen rows and their coverage. [SSTable writer](../../../src/storage/ls/transaction_sstable_writer.cpp) |
| Recovery and physical ownership | C++ publishes the tablet in the catalog. Rust owns the physical root, its recovery coverage, and the lifetime of its snapshots. [Tablet store](../../../rust/storage/tablet-storage/src/lib.rs) | C++ discovers and deserializes table sets and enumerates their physical roots. Rust owns local record persistence and block reference accounting. [Block manager](../../../src/storage/blocksstable/ob_block_manager.cpp) |
| Online ordinary index | C++ runs the SQL plan and reports worker completion. Rust stages rows, checks uniqueness, and publishes each root through WAL. [Direct insert entry](../../../src/storage/ddl/ob_direct_insert.cpp) | The direct insert DAG builds and installs SSTables for index modes without a native production path. [Direct insert entry](../../../src/storage/ddl/ob_direct_insert.cpp) |

## Ownership and API

Introduce a Rust tablet-storage module above transaction, WAL and storage I/O. Keep transaction visibility, own-write sequence and undo in the existing transaction engine. The tablet module owns the installed physical table set, its coverage and its lifetime. A SQL statement supplies its existing read view. A point read, range scan or duplicate-key probe uses the physical root pinned for that operation and the transaction view it was given. Projected sparse rows inherit missing columns from the visible predecessor. The storage write entry accepts a batch of typed row mutations and delegates conflict resolution and redo to the transaction engine.

Root pinning and overlay acquisition must be coordinated. Pin the physical root, acquire the native read lease against that exact coverage, and validate it while synchronized with eviction. If publication advanced the physical dependency before lease acquisition, release the stale root and retry with the same statement snapshot. If acquisition succeeds first, eviction must respect that lease until the reader releases it. Exercise both interleavings with a sparse update whose missing column exists only in the predecessor.

Start with one public tablet boundary for reads and writes. Keep the immutable table codec, root publication and compaction as internal responsibilities. Proposed operations are a point read, an ordered range cursor, a batch write, and an internal conditional install against an expected root. Use native Rust handles between Rust modules. At the SQL boundary use the existing CXX integration and batch projections, mutations and scan results. SQL retains expression evaluation and plan semantics.

A possible native interface is `TabletStore::pin_read(tablet, snapshot)`, returning a handle for `get_many(keys, projection)` and `scan(bounds, direction, projection)`. DML enters through `TabletStore::write_batch(statement, tablet, mutations)`. Internally, flush and compaction each prepare an immutable candidate against a pinned root and use the same conditional publication operation. The returned installed root provides the coverage supplied to MVCC reclamation. These signatures illustrate the intended ownership and are open for review.

Porting the C++ SSTable codec in isolation would make it easier to compare encoded blocks, but would leave table selection, installation, recovery and read merging in C++. Prefer one end-to-end tablet slice. Decide the block encoding after measuring read amplification and checking every reader of the proposed format. New deployments allow a new layout. All consumers of a given tablet must agree on its root, key ordering and encoding.

## Current implementation

The native [tablet store](../../../rust/storage/tablet-storage/src/lib.rs) writes immutable SSTables and publishes their block references and coverage in the local metadata KV. The [SSTable crate](../../../rust/storage/sstable/src/lib.rs) provides the shared row, block and root formats. A physical reader pins the published table set together with a transaction read lease.

Rust point reads now choose the visible resident or physical row and materialize sparse changes against the physical predecessor. Committed-only flush uses the same column merge when the predecessor is already on disk. Insert admission probes the pinned root for committed key presence and passes its coverage to the existing transaction conflict checks. The native range cursor merges ordered disk keys and bounded pages of MVCC changes in either direction, resolves tombstones and sparse patches using the same rules as point reads, and applies the limit to visible rows. Key traversal skips overflow value reads until a visible row needs its payload.

The Rust integration test exercises repeated publications, a tombstone, a reader holding the old root, a failed export, inclusive and exclusive range bounds, reverse scans across physical and MVCC pages, a disk-only duplicate, and sparse updates read before commit, after commit and after transfer to disk. It restarts from a transaction checkpoint and replays WAL for another tablet. It also rejects recovery when the registered tablet has an empty root but the checkpoint requires physical coverage. A separate scenario in that test publishes a large set of rows, reopens after a partial stage, and verifies one winning publisher and complete reads after installation.

The server opens an independent [local KV](../../../rust/storage/kv/src/lib.rs) instance for storage metadata. Tablet storage reserves keys whose first byte is 0 through 11. Both instances use the same storage engine for transaction recovery, tablet reads, pending-row flush, compaction, and checkpoint. The metadata instance uses 1 MiB WAL segments and 64 KiB data blocks. A KV transaction may remain active across a flush. Conflicting writes or stale reads in a read-dependent transaction return `Conflict`, and the caller retries the entire transaction.

Each instance publishes changed checkpoint records and the recovery header in one metadata transaction. The database uses the instance-local KV for this publication. The KV instance ends the dependency chain in the [file metadata backend](../../../rust/storage/storage-metadata/src/file.rs), which appends records and atomically replaces a manifest selecting the durable prefix. Recovery loads the selected state and replays the instance's own WAL. Checkpoint publication precedes WAL recycling.

Each KV record has two logical fields, an opaque byte key and an opaque byte value. Both can be empty. Keys sort lexicographically by byte. All records in a store share one internal tablet ID. The KV adds a common byte prefix to the transaction row key so the empty key has a valid physical representation. A put passes the value bytes unchanged to the transaction engine. A delete records a tombstone, so an empty value remains distinguishable from an absent key. The same key and value are sufficient for point reads, ordered scans and recovery. None of these operations needs a SQL table definition.

The [index range policy](../../../rust/storage/tablet-storage/src/index_read.rs) selects the interval in cached SSTable index vectors. The reader supplies the key comparisons, including collation and prefix comparison.

## Required row-store behavior

1. Route a newly created tablet through one storage owner for its lifetime. Point reads, ordered scans and writes must use the same key ordering. A statement must see its own writes, honor rollback and keep its chosen schema and snapshot valid through a root replacement.
2. Durably transfer committed versions and deletes at an applied WAL boundary. Bound writer buffering. Publish data and coverage atomically against the expected root. If a sync result is uncertain, check the authoritative root before retrying or reclaiming data.
3. Reopen the root and recover WAL beyond the installed coverage. Keep a tablet freeze independent of LS checkpoint and WAL retention. Preserve the blocks needed by active readers and recovery until their roots can be released. Cover the pending transaction cases before switching workloads that depend on them.
4. Verify the behavior through real SQL and restart. Include a disk-only duplicate, sparse updates, an old snapshot across publication, interruption both before and after root installation, and a second tablet with WAL beyond the LS checkpoint.

Cut over only when readers, writer and restart all agree on the installed root. A format or tablet-owner marker used during migration must survive restart. One tablet has one authoritative root publisher at any point. Keep experimental routing confined to the supported slice.

## Extending coverage

| Delivery | Exit condition |
| --- | --- |
| Complete row-store access | Composite keys, collations, NULL ordering, defaults/schema changes, range bounds, predicates, batch access and uniqueness match SQL behavior. One physical probe serves both DML and reads. |
| Flush, merge and reclamation | Minor and major compactions can replace a table set under concurrent reads. Pending decisions, undo, tombstones and historical snapshots survive. Space is reclaimed only after readers and recovery cease to reference it. Carry forward tablet batching and separate LS checkpoint scheduling. |
| Lifecycle and recovery | CREATE/DROP, truncate and DDL effects install idempotently. Restart, backup/restore, standby replay and promotion verify coverage before serving reads. Keep current primary/standby major-version coordination until independent progress is separately validated. |
| Auxiliary storage | Move local and unique indexes, LOB metadata and pieces, FTS and vector auxiliary stores along with their physical readers and builders. Inventory direct block users, diagnostics, caches and background jobs before retiring each C++ owner. |
| Removal | Delete a CXX bridge or C++ implementation when its last production caller has switched. Reuse Rust I/O, local metadata and WAL throughout. |

Use the existing [tablet-root crash](../../../tests/recovery/pending_tablet_root.py), [wide-row update](../../../tests/recovery/wide_row_update.py) and [standby checkpoint](../../../tests/recovery/standby_transaction_checkpoint.py) scenarios as integration anchors. Compare both throughput and P99 against the validated transaction build and C++ on the same machine. Retain the wide-update end-RSS target of 1 GiB.
