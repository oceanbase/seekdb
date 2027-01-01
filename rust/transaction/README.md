# Transaction engine

Rust callers use `Engine` and `wal::Stream` directly. The `transaction` crate owns transaction lifetimes, snapshots, savepoints, row versions, visibility, outcomes, and recovery. It writes decisions and redo through the Rust WAL.

A fresh primary persists the LS metadata before creating the SQL catalog. Restart and standby restore validate the LS metadata version before opening the transaction runtime. The current LS metadata layout uses version 5. Each Rust instance uses Rust for commit, rollback, read visibility, transaction outcomes, object locks, and transaction replay. The C++ SQL, DDL, and standby code uses the CXX adapter. The C++ Tablet and SSTable code stores committed physical rows.

If the primary has no transaction checkpoint during standby restore, the LS publishes a Rust recovery image through the checkpoint store. The restore retains the source WAL and can start before the first Tablet freeze.

Open the local WAL and optional checkpoint with `Recovery::open`. The LS verifies the installed tablet coverage, applies transaction records and seals the drained replay frontier before promotion. On a standby, call `Recovery::admit_read` with the completed shared replay SCN. The snapshot carries its reader, which can read immutable views of the authoritative replay state. Use `ReadTransaction` to retain a repeatable-read snapshot or refresh a read-committed transaction from the same reader. It owns named savepoints and does not allocate a WAL transaction ID. Promotion transfers that state and its snapshot reservations to `Engine`. A checkpoint includes the WAL position it covers. Persist the image before recycling its WAL prefix.

Checkpoint and WAL replay restore transaction outcomes, row versions, durable locks and the reserved transaction ID limit. Lock waiters, open statements, snapshot pins and the current ID allocator belong to the running instance. When a recovered reader becomes writable, it starts allocating beyond the entire recovered reservation, including IDs that were issued without logging a write. Publication and waiter notification use the same transaction state lock.

Each transaction entry and all of its row versions share one process-local `Arc<TxVisibility>`. The last operation handle clears its live flag in that visibility object. The handle allocation can be freed at that point even while the directory retains the decision for resident row versions. A row version retains its stable `TxId` and write sequence for WAL, checkpoints, conflict detection and savepoint undo; readers resolve its outcome and commit SCN through the shared visibility instead of looking up the transaction table. The `State` write lock serializes terminal-state publication and savepoint undo updates. A writer holding a version-chain latch resolves outcomes through the shared visibility object. Atomics publish the terminal result without backfilling row versions. On row-version reads, only transactions with savepoint undo access the undo-range lock. Dropping a transaction entry or reclaiming a version releases its reference, so retained versions and live handles keep the outcome alive without a historical slot array. Checkpoint and WAL formats remain keyed by `TxId`; recovery creates the shared visibility before attaching its row versions.

On a writable primary, a commit with no row redo and no staged storage effect
returns the latest published transaction version and releases its locks and
snapshot in memory. Repeating the commit on its live handle returns the same
version. Recovery has no decision to replay for that transaction. The durable
ID reservation still prevents ID reuse. Explicit aborts retain their WAL decision.

Small serial writes share one bounded transaction buffer across Tablets. The
transaction tracks its buffered row count separately from the durable sequence used by checkpoints. The
buffer preserves write order and combines adjacent compatible rows for the
same Tablet. When it fills, or a savepoint rollback needs to log undo, the
engine submits the buffered records in order. A row-only commit admits the
remaining redo and its decision to the WAL together, then publishes the
decision after durability. Recovery and Change Stream consume the same
individual redo records and transaction parts.

A single logical redo row can span multiple WAL records. Each fragment carries
the transaction part and its position in the row. The applied frontier stays
before the first fragment until the engine can include the whole row in a
checkpoint. Recovery discards an undecided prefix. Change Stream assembles the
fragments into one row at delivery.

`Engine::begin_for_client` admits a transaction with an optional monotonic deadline. Repeatable read selects its snapshot on the first read or write and holds it until the transaction ends. SQL uses first-access timing for both `REPEATABLE READ` and `SERIALIZABLE`.
`ReadTransaction::begin_until` selects its snapshot when the caller supplies the first published view and bounds the retained view by a monotonic deadline. Expiry releases the transaction's snapshot reservation. An admitted statement owns a separate reservation until its readers finish. C++ SQL uses `begin_read_transaction` for transactions admitted while the instance is write-fenced. Those transactions stay read-only through promotion. A read-only transaction started on a writable primary retains its native transaction ID. That adapter supplies the session lifetime and converts replay views and errors. Remove it when the SQL session calls the native read-only transaction and replay APIs.

Call `Engine::begin_for_client` on a shared engine to set a monotonic deadline with first-access snapshot selection. The engine aborts active transactions when their deadlines expire, including idle transactions. The C++ SQL session passes the configured lifetime through `EngineHandle::begin`, and the C++ lock-wait manager uses the bridge's parked-statement readiness. The native equivalents are `Engine::begin_for_client` and `LockRelease`. The SQL session and lock-wait adapters can be removed when their callers use those APIs directly.

`ObSqlTransControl` records statement ownership in the DAS context when it admits a statement.
Closing the statement consumes that record. For writes, execution receives a snapshot and a statement writer. Each write operator validates its own targets, and DAS sends the
actual Tablet and row batches to the statement writer. The PX coordinator
checks worker write requirements while splitting the execution fragments and
opens a parallel scope before dispatch. A failed write rolls back the statement
through its Rust savepoint.

The C++ SQL coordinator passes the Rust snapshot to each local PX worker. The snapshot pins the committed version and captures the owning transaction's visible writes. For parallel DML, the coordinator obtains write handles from `ParallelStatement`. The SQL executor routes rows to workers. Each worker reads the same input view and submits batches through `WriteBranch`. The coordinator waits for the workers before publishing or rolling back the statement. Key-sensitive operations that need a worker-local savepoint use `PartitionWriteBranch`. When the Rust SQL executor uses the native handles, remove the CXX launch and writer wrappers in `src/storage/ls/transaction_api.cpp`.

Use `Engine::stage_storage_effect` to attach operations to the same transaction as the catalog writes. Statement and named savepoint rollbacks remove effects staged after the boundary. The live list must fit in one WAL record. Staging is volatile. Restart aborts active transactions whose commit record was not durable. `Engine::commit_with_storage` returns a published version for row-only commits or an installation receipt for transactions with effects. Install the receipt’s effects durably at its version, then call `EffectCommit::publish` to advance row visibility, the change stream, and the applied WAL frontier. A dropped receipt fences the engine. During shared replay, `Recovery::pending_effect_commit` exposes the same version and effects. The instance coordinator must install them idempotently before calling `Recovery::acknowledge_effect_commit` with that record’s LSN. Readers can still use earlier snapshots. Promotion and replay past the record wait for acknowledgment.

The tablet module in `storage-engine` owns the WAL operation identifiers and payload layouts for backfill and sequence reservations. The transaction engine persists these opaque operations with the transaction decision and exposes them in order to the installer. Foreground commit and restart dispatch them to the same tablet installer. A failed installation leaves the durable decision available for retry before publication. Schema write admission and MVCC decisions remain in the transaction engine.

Use `Engine::stage_tablet_creation` to publish new tablet roots with their catalog rows. Rust recovery starts at the transaction checkpoint and installs committed effects from the WAL tail. `Engine::stage_tablet_removal` reserves tablets against writers and marks them retired at the commit version. Older snapshots still have access to their rows. Retirement survives WAL replay and checkpoints.

`Engine::reserve_tablet_writes` takes an exclusive write reservation for a batch of Tablets in the current transaction. It checks for active writers and row locks across the entire batch before taking any reservation. Readers keep using their snapshots. Commit and rollback release the reservation. Serial and parallel recycle-bin table DROP and database DROP use this operation while changing the catalog and keeping the existing Tablets. PURGE stages retirement with the catalog changes. The reservation itself is transient.

Use `Engine::stage_hold_tablet_writes` when an exclusive write reservation must survive the admitting transaction. Staging takes the usual atomic Tablet reservation. Commit keeps the reservation under a stable `WriteReservationId`, including through replay and checkpoints. Use `Engine::stage_release_tablet_writes` in the owner’s completion transaction. The current offline DDL caller passes its durable task ID and source Tablet IDs through `stage_write_reservation`. It continues to own task scheduling, schema changes, and retries. Remove the bridge method and C++ connection adapter when the DDL caller stages these operations directly.

The offline redefinition task places a durable Rust snapshot under the task ID, then records the exact version in its task row. Backfill workers reopen that same view. Cleanup deletes the task and releases the snapshot in one transaction. When redefinition publishes the new table, the DDL catalog transaction stages the binding updates and the old Tablet’s write schema floor. It releases the write reservation in that commit. The transitional C++ MDS caller submits the prepared binding payload and installs the committed value at the Rust WAL SCN. Per-Tablet MDS checkpoints govern binding replay, including effects before the transaction checkpoint boundary. Remove this CXX adapter when the physical Tablet caller implements the same installation and replay contract in Rust.

SQL `DROP INDEX` and `ALTER TABLE ... DROP INDEX` use one catalog transaction to remove a ready ordinary index and retire its Tablets. Active index writers conflict with retirement. Existing readers keep their native snapshots across the drop, and physical collection honors the snapshot floor.

A DDL caller uses `Engine::stage_write_schema` to advance the minimum write schema version on a batch of Tablets at commit. The stage reserves the Tablets against active or arriving writers. A caller supplies its table schema version in `WriteTarget` for writes and row locks. Older plans receive `Error::Outcome(TxFailure::StaleSchema)`. The bound is per Tablet, survives WAL replay and checkpoints, and leaves snapshot reads available. Empty-table index creation uses it to prevent an older plan from omitting the new index. Its new index Tablet starts at the same WAL commit version.

Use `Engine::stage_hold_snapshot` with a stable `SnapshotId` to retain the committed view selected by that transaction. Stage the hold with the owner’s durable state. A retry preserves the first held version. Reopen it with `Engine::open_held_snapshot` after WAL replay or checkpoint recovery. Stage `Engine::stage_release_snapshot` in the owner’s terminal transaction. Handles that are already open keep their local reservation until dropped. Physical compaction and Tablet collection use the same retention floor, which includes durable holds. The ordinary index scheduler stages the hold with the write schema and stores the selected SCN in its task row. All batches of a partitioned LOCAL build reopen that same hold by task ID. It deletes that row in the same transaction as release. PX backfill workers reopen that Rust view by task ID and verify the SCN before scanning. When an index requires checksum validation, the scheduler commits a second hold after physical backfill completes. For a unique index, the same transaction first reserves the target Tablets for writes and retries while an index writer is active. Both checksum workers reopen this validation hold and merge Rust-visible versions with physical rows. For a unique index, each validation report persists its exact visible row count with its column checksums. Publication requires both counts and rejects a mismatch, including when the column sums agree. The validation hold survives restart, so retried workers use the same SCN. Before enabling the index, the catalog transaction locks the build task and verifies its recorded SCN against the hold. Failed builds lock their own task before retiring the target Tablets. Rust checks for active writers when staging retirement and rejects later writes to the retired Tablets. A restart after retirement finishes by deleting the task and releasing both snapshot IDs in the same transaction. Table and database DROP, table TRUNCATE, and ALTER operations that change columns or partitions or rebuild the table check for a build task while holding their existing DDL locks. A separate index addition can use another task and snapshot. The task row remains the authority until cleanup. For ordinary non-unique indexes, the physical INSERT probe can use the available tables before the initial major SSTable is readable. The index key includes the primary-row key. The base-row check and the related index mutations share the same Rust transaction, including MVCC conflict checks. For an ordinary unique index without a readable first major, the SQL insert path locks its projected keys in the Rust statement and probes a fresh Tablet root. If the major is still unavailable, the writer checks the available physical tables and Rust versions. A conflict with a row still being backfilled is detected by the index validation. Its snapshot waits for the writer's key locks and mutations to finish. Rust-format instances admit populated ordinary and unique indexes with local storage, including partitioned LOCAL indexes, and ordinary GLOBAL indexes with independent Tablets. These builds require ascending keys supported by the SQL row codec. GLOBAL index creation uses the serial catalog transaction while the backfill retains the requested parallelism. The catalog transaction checks for active table rewrite tasks before submitting a build. Prefix, expression, and generated index keys and index rebuilds still require their own integration.

A local single-table INSERT, UPDATE, or DELETE uses one Rust statement for the base table and the ready ordinary global indexes that have their own Tablets. Index key changes can move between index partitions. A statement failure rolls back the batches together. An index built on an empty table gets its empty major at the Rust catalog commit version. Minor freeze publishes committed rows for the index Tablets through the existing Rust checkpoint and SSTable installation path. Reads through an older snapshot still use the retained versions.

Use `Engine::checkpoint` to capture the transaction recovery image at an applied WAL cutoff. The engine copies the state under its read lock and encodes the image after releasing the lock. Use `Engine::freeze_tablet` for a physical row export.

Native incremental checkpoint records use the WAL position immediately before the first outstanding application. The transaction engine tracks the highest SCN reflected in memory under the same lock that protects the change. This includes ID reservations, history retention, redo, undo and decisions. When that SCN exceeds the applied prefix, capture returns `ApplyPending` before selecting any dirty records. Receipt acknowledgement may lag a visible decision, and an abort or rollback can complete ahead of an earlier record. New WAL-backed state changes must update this bound under the state lock. Restart rebuilds state from the checkpoint and replay, so the bound needs no separate durable record. Standalone checkpoint images still require all tracked applications to finish.

A native physical storage owner may pin a Tablet view using `Snapshot::pin_physical` and use its lease for point reads and scan pages. A scan page owns one contiguous key/value allocation and per-row ranges, visibility and deletion metadata. The CXX adapter transfers that ownership to the C++ merge, which validates the ranges once and borrows row slices while decoding. The merge owns any continuation key independently before replacing a page; borrowed datums follow the iterator row lifetime and cannot escape into a later page. An existing lease with insufficient coverage holds back eviction for that Tablet. After durably installing an export, the owner can call `Engine::evict_published_tablet_rows` to remove covered row versions through the oldest live snapshot, including the last version of a key. Physical compaction must still preserve the historical retention floor returned by `Reader::oldest_readable_version`. Overlay absence delegates to the pinned physical tables. The resulting checkpoint records the Tablet coverage used for eviction. Reopen it with `Recovery::open`, look up the roots for `Recovery::required_physical_tablets`, and pass their installed coverage to `Recovery::validate_physical_coverage`. Reads and promotion wait for valid coverage. An import opened with `Recovery::open_for_import` can replay while physical tables arrive. It blocks reads and sealing until `Recovery::validate_physical_coverage` succeeds. The C++ runtime validates checkpoint coverage against installed Tablet roots before replay registration. Standby does this after copying the Tablets and before persisting the completed restore state. After durable checkpoint selection, the storage owner calls `Engine::acknowledge_checkpoint`. Serialize selection and acknowledgment with Tablet root removal. A selected checkpoint keeps its required Tablet roots alive until a durably selected replacement releases them. Tablet retirement also remains subject to the read retention floor. The instance freeze path installs the SSTable and its Tablet metadata, evicts covered rows in bounded batches, then writes the transaction checkpoint. A live reader or writer can keep a version resident until a later pass. For committed-only writeback, the engine captures the cutoff under the state lock and assembles ordered rows outside it while pinning the tablet index. The memstore freezer retries eviction when the snapshot floor advances, an older physical lease ends, or a scan releases the tablet images. For soft writeback it samples tablet activity and unpublished bytes. Each pass nominates idle tablets until their estimated bytes reach one quarter of the remaining LS freeze budget, with a minimum target of 16 MiB. When resident row bytes reach three quarters of the remaining LS freeze budget, it nominates eligible active tablets in the same pass. At the LS threshold it checks unpublished bytes against the hard freeze limit. It verifies coverage from the installed root before reclaiming rows. After publishing the eviction boundary under the engine lock, it removes empty keys under the tablet lock. A writer waiting for that tablet releases the engine lock and rechecks admission after waking. Periodic checkpoint advancement also reads coverage from persisted Tablet roots and calls `Engine::evict_installed_tablet_rows` to retry eviction. The retry works after restart and does not create a new SSTable.

During a long insert, a durable pending SSTable can take over row images
before the transaction commits. Physical leases on an older root and active
exports still prevent reclamation. A published singleton retains its shared
transaction visibility, sequence and row presence in the index. A later
version of the same key expands that history again, so a savepoint can
restore the earlier version. A freeze walks the unpublished keys and looks
up their published prefixes when it needs the older versions. Published
keys use a separate ordered map. They no longer need the stable slots used
by active reservations. Once a partition freezes its maximum key can only
decrease, so later point probes can skip it above the original maximum.

The published index stores keys up to 14 bytes inline. A pending export
only covers frozen generations, so releasing its images skips new active
slots. For up to four tracked writers per Tablet, committed-version sweeps
skip the index while all writers remain active. Once the installed root
and snapshot floor cover every decision, the index can be detached as a
whole and released outside the state lock. Partial coverage or additional
writers fall back to per-version checks. Rollback and obsolete-version
cleanup still inspect the published chains.

Fresh immutable runs keep up to eight logical key ranges in memory.
An insert can skip the physical probe only when every run excludes its
key. Reused blocks, long keys and reopened runs fall back to the physical
upper fence. Admission still checks the root and live chains. Private
blocks without a column layout use direct flat compression.

Near the resident write limit, insert probes periodically help reclaim
installed rows before acquiring a new physical lease. At the limit they
check on every probe. With multiple undecided transactions, inserts
start helping after one frozen generation instead of two. A concurrent writer can reach the stop between a
probe and admission. Before reserving any key, an existing insert writer
can hand its buffered redo to the WAL and signal the caller to release the
probe. The caller can then publish a frozen cut and retry with fresh
coverage. The admission loop checks the transaction and statement deadlines
and an eight-second budget between attempts. A single publication can run
past that budget. A reader
holding an older root or a large set of live keys can still exhaust the
budget. This path changes neither the write limit nor the commit boundary.

Background maintenance checks up to 4,096 decided transactions per turn. The transaction directory remembers the next ID and the highest ID present when the pass began. This in-memory cursor advances even if WAL application delays checkpoint publication. The next pass revisits earlier IDs, including transactions whose handles were released during the previous pass. Explicit checkpoints still complete a full pass in batches.

Live handles, resident row versions and physical row references protect their outcomes. The engine releases removed entries outside the state lock. A removal that changes durable state stays pending until the corresponding checkpoint is acknowledged. The recovery image includes transactions with durable records or buffered row writes. A transaction with only a read snapshot or transient locks leaves no entry in that image. Change readers consume the WAL independently.

The storage freeze calls `Engine::freeze_tablet_with_pending` to write one mini SSTable containing committed versions and live mutations whose redo is durable at the freeze cutoff. A pending row carries the transaction ID and write sequence. `PhysicalReadLease::resolve_pending_row` applies the same snapshot and undo rules as the resident MVCC path. After the Tablet root is durably installed, Rust releases covered images once older physical read leases let go. The remaining version carries the key and row presence for conflicts, uniqueness, and savepoint rollback. A checkpoint records the required physical coverage before recycling WAL and retains decision SCNs for both commit and abort. If recovery starts before the image was released, it can replay a resident copy. The merge uses the resident successor when the persisted pending version resolves to the same commit SCN.

The LS serializes mixed SSTable installation with transaction checkpoint capture. `Engine::checkpoint_with_pending_rows` uses the oldest start SCN of any installed SSTable with pending rows, including previous Tablet versions still held by readers. This is a conservative bound on the outcomes storage can still need. Minor compaction carries active rows forward and replaces terminal rows using the transaction outcome and savepoint undo. A lone mixed minor is eligible for a scoped rewrite once the applied WAL advances. Its replacement keeps the source interval even if rollback left no live rows, so physical coverage still proves the range is complete.

`Engine::freeze_tablet` exports committed versions. Both freeze methods return an owned cursor that binds the Tablet and lower version to the exported rows and releases their references as it advances. For a Rust-format user table or a supported secondary or heap primary index, the C++ storage caller consumes the cursor in bounded pages and builds a mini SSTable. A Tablet freeze supplies one ID. A log-stream freeze uses `Engine::tablets_for_freeze` to find the Tablets with Rust row history. Before publishing a major freeze, `Engine::seal_freeze_boundary` closes the requested SCN in WAL. It submits a stream record only when the durable tail is behind that SCN. The record changes no transaction or row state and produces no change event. Storage enumerates the Tablets only after the WAL is applied through the cutoff, then publishes the eligible rows before broadcasting the major freeze. The writer uses the logical table schema matching the pinned storage schema version to map row column IDs to physical ordinals. It preserves NULL index key datums and tombstones. The Rust freeze export also provides the net change in live keys from the first surviving mutation to the last for each key in the interval. This estimate input survives checkpoint and WAL recovery. Untyped writes may leave it unknown. It persists the replacement Tablet root with the new table and its Rust coverage interval. The storage adapter records the delta for committed-only mini SSTables. A mixed mini SSTable leaves the delta unknown because its pending writes can still commit or roll back. An estimate uses the delta for a whole-Tablet scan only when its pinned view covers every selected interval. The committed scan and INSERT probe use the coverage of their pinned Tablet to identify physical copies of versions retained in Rust. After a major advances its logical snapshot, a subsequent freeze can export intervening commits if the major's physical write bound remains within the published coverage. Scans, later compactions, and SSTable retirement use that physical bound for incremental rows. The full Rust checkpoint still controls recovery and WAL recycling.

After publishing the replacement Tablet, call `Engine::evict_published_tablet_rows` with the export boundary and the durably installed coverage. The engine verifies the exporting instance, Tablet ID, coverage range and applied WAL position. Eviction removes covered versions no newer than the oldest live snapshot and preserves write-conflict checks. Older snapshots and physical table leases can postpone eviction. Subsequent reads supply the installed physical coverage. The checkpoint persists each Tablet's coverage and discarded version bound. Existing freeze cursors keep their exported rows.

Use `PhysicalReadLease::scan_changes` when merging with separately stored committed rows. It returns visible versions in key order, including deletions, and distinguishes own writes from versions with a commit timestamp. Each returned key, including a deleted key, counts toward the page limit. Resume on the same snapshot with an exclusive lower bound in a forward scan or an exclusive upper bound in a reverse scan.

Use `ChangeStream` to consume committed Rust row mutations from the shared WAL. Poll at the completed replay SCN. Rust-format SQL stages a `DdlSignal` with the exact schema version from its catalog transaction. Replica consumers use `ChangeStream::open_catalog` to read schema boundaries without the old row redo. On the primary, `ChangeStream::catalog_version` reports the version at the scan position. The initial position captures that version at its applied WAL cutoff.

Use `ChangeStream::dispatch_commit` to lease the current commit for a worker. Call `checkpoint_after_batch` to prepare its restart position. Persist the proposal with the destination effects before calling `acknowledge_batch` to advance the source. The cursor keeps delivering the same commit until it is skipped or acknowledged. A worker retries by reading `CommittedChanges::net_changes` again. It yields rows ordered by Tablet and canonical key. Typed DML keeps the first before-image and the final value or delete key. A row inserted and then deleted disappears. Untyped writes preserve the final data with an unknown before-image.

The cursor returns the row payload, optional lossless delete key, and DML metadata from the committed redo. Native writers can supply it with `Mutation::insert`, `Mutation::update`, and `Mutation::delete_row`. UPDATE and DELETE before-images use the caller's row encoding. SQL supplies the projected old columns representable by its transitional row codec, with absent columns omitted and SQL NULL preserved. The codec preserves self-contained in-row LOB values in both row payloads and before-images. It strips the session-local wrapper from persistent inline locators. For an external LOB produced by a table rewrite, the C++ row codec reopens the committed read version encoded in the locator, reads the physical payload, and appends the bytes to the projected row image before submitting it to Rust. The WAL row image keeps those bytes independently of the physical LOB fragments. The consumer must establish that this projection covers its required columns. The product fetcher consumes native schema boundaries. The C++ asynchronous index worker can project SQL row images by column ID with the batch schema. This temporary projection is removed when the consumer accepts native typed rows. The transitional dispatcher can materialize a leased commit and shard it by tablet and canonical row key. On a Rust-format primary with an asynchronous index, the Fetcher opens the retained row source and selects commits that touch an indexed base Tablet. The worker updates `change_stream_applied_scn` in the same SQL transaction as its target rows. The Fetcher skips commits at or below that watermark after restarting. It periodically persists the cursor’s conservative replay LSN as `change_stream_min_dep_lsn` together with the processed WAL prefix and `change_stream_resume_schema_version` before releasing the earlier WAL. The processed prefix allows recovery to scan past suffixes of completed transactions whose first redo predates the replay LSN. The exact catalog version allows the first unapplied commit to be decoded even if the retained WAL starts after the DDL that published that version. A refresh can finish when the completed WAL prefix reaches its captured end LSN in the same source generation, or when its index schema has drained. The prefix ends before the first delivery still awaiting acknowledgement. WAL reclamation uses the persisted replay LSN. Local heap-table INSERT, UPDATE, and DELETE wait until the Fetcher has a durable source cursor for the base Tablet under the ready schema. Native write admission can take over this wait once it enforces the same cursor requirement.

Heap-table async HNSW queries can use candidate IDs published after the SQL snapshot when the source rows were already committed at that snapshot. The worker commits index batches in source order. Readers seed from a shared bitmap whose source watermark is no newer than the query, then read published index-ID rows up to the SQL source version. When the shared watermark is newer than the snapshot, the reader rebuilds its candidate bitmap from the published history through that snapshot. The cost grows with the number of index events in that range. Vector materialization and base-row lookups use the SQL snapshot. The optimizer can choose adaptive pre-filter or post-filter plans.

For a vector update that uses the hidden heap key as the vector ID, SQL replaces the row with a fresh heap key through the same Rust statement. Both projected writes and the related local index mutations share the rollback and commit decision. The worker retires the old vector ID and adds the new one after the source commit. When an UPDATE keeps the heap key and its vector is unchanged, the worker advances the cursor without writing an index event.

Use `Engine::insert_statement_batch` after probing key presence and version bounds in the pinned physical view. Provide the lookup result as `InsertBase`. The Tablet index maps each key to one latched version chain. With a shared engine state guard, a writer checks Tablet admission and explicit locks, acquires the target chains, and registers the Tablet with its transaction. If a chain is busy, it releases the state guard before waiting and retries admission. Under the chain latches it checks conflicts and uniqueness for the complete batch, applies visible Rust deletions, and installs the versions. Transactions writing disjoint keys on the same Tablet can stage versions concurrently. It rejects ambiguous version overlaps and a physical base newer than a repeatable-read transaction.

The public-API integration test writes and commits rows, holds an old snapshot while a second transaction updates and deletes rows, rolls back a savepoint, and reopens the WAL to verify the committed value, outcome, and delivered DML before-images. The internal process crash test kills the writer in two windows. With only durable redo, recovery aborts the transaction. With a durable COMMIT, recovery preserves its changes even if the writer died before replying.

```sh
cargo test --locked -p transaction -p wal --no-default-features
```

On a Rust-format instance, the SQL adapter supports local `INSERT VALUES`, non-key `UPDATE`, `DELETE`, and simple `SELECT FOR UPDATE` for a single table. Local heap-table INSERT, non-key UPDATE, and DELETE share the same statement path. The SQL adapter obtains the hidden key through the existing durable Tablet sequence service. A heap table with a logical primary key writes that index Tablet and the data Tablet in the same statement. The adapter accepts autocommit, explicit transactions, and implicit transactions when autocommit is disabled. In the last case the first transactional read, write, or SAVEPOINT obtains the Rust handle. Re-enabling autocommit commits that transaction before changing the session setting. UPDATE and DELETE read through the same Rust statement snapshot they use for writes. Use `Engine::write_statement_batch` to replace or delete selected rows. It rejects conflicting writers and versions committed after the statement snapshot, including under read committed isolation. INSERT batches probe the committed SSTable base for key presence. Ordinary local unique and nonunique indexes use their SQL projections and write to their own Tablets. SQL passes INSERT, same-key UPDATE and DELETE batches to the corresponding Rust statement methods. For an index key change, it deletes the old batch and inserts the replacement batch through the Rust uniqueness check. The main row and all index rows share a Rust transaction, statement rollback boundary, and commit. The SQL caller rolls back the statement before retrying an unsuccessful multi-Tablet write. Rust splits large batches at the WAL record size limit.

Use `Engine::lock_statement_batch` to reserve selected keys without creating a row version or redo. Ordinary snapshot reads ignore the reservations. Every write checks for another transaction's reservation. Statement success keeps its reservations until transaction end or rollback to an earlier boundary. Restart resolves unfinished transactions before new work is admitted.

After a rejected write, native callers can use `Engine::watch_statement_write_blocker` to find a live blocker. The engine checks for the blocker and registers the watch under the same state lock. If the blocker has already released, the call returns no watch. Retain the `LockRelease` while waiting. Drop it before trying another batch. A watch becomes ready when the holder releases locks, the waiter cancels, or the engine closes. Transaction expiry rolls back the waiter while its parked SQL request keeps its own wait deadline. A single-statement transaction can undo its failed attempt and call `Engine::refresh_retry_snapshot` before retrying. The refresh releases the old repeatable-read cutoff and preserves the transaction ID and wait edge. The next statement takes a fresh snapshot. Rust detects cycles between live watches and aborts the transaction that closes the cycle through WAL before returning `Error::Outcome(TxFailure::Deadlock)`.

A caller can take an anonymous `Savepoint` inside a write statement before attempting writes it may undo. Use `Engine::statement_current_snapshot` to include the transaction’s own latest writes while retaining the statement’s committed version. Rolling back the savepoint invalidates views acquired after it. Release the savepoint with `Engine::release_savepoint` after the attempt to retain the remaining writes and discard the boundary.

On a Rust-format instance, local `INSERT IGNORE VALUES` uses one anonymous Rust savepoint per input row. The SQL adapter tries the table and its local indexes under that savepoint. A duplicate rolls back those writes and continues with the next row. Other errors follow the statement rollback path. Plain INSERT still uses the batched interface.

On a Rust-format instance, local `REPLACE VALUES` and `INSERT VALUES ON DUPLICATE KEY UPDATE` use the existing SQL conflict executor. The executor takes an anonymous Rust savepoint for each trial batch. For a REPLACE plan with stored functions or triggers, it evaluates one input at a time before starting its trial. Writes from input expressions belong to the outer statement. Trigger writes performed by the trial belong to its savepoint. On conflict, it rolls back the trial and evaluates the replacement against the same statement snapshot. Rust checks primary and unique key locks and applies the final writes in the original transaction. The temporary C++ storage adapter reads the primary key of a conflicting unique-index row through the same physical and Rust point merge as SQL. Ordinary local and independent global indexes take part in the same statement. When an independent unique index reports a duplicate, the adapter reads the owning primary key from the existing index row and routes the conflict to the correct base Tablet. For `INSERT IGNORE ... ON DUPLICATE KEY UPDATE` on a table with local indexes, the SQL executor trials one input row at a time. If the replacement itself duplicates a key, a second Rust savepoint undoes both the base and index writes for that replacement. The SQL layer keeps existing affected-row and warning behavior.

The SQL adapter implements lock-only UPDATE and SELECT FOR UPDATE, including NOWAIT, WAIT, and SKIP LOCKED. Joined locking reads use a Rust statement savepoint to release any locks acquired before a conflict on another target in the same result row. SQL queues waits against the live holder reported by Rust and reposts queued requests when the holder commits or rolls back. A wait uses the earliest of the query deadline, the explicit WAIT deadline, and the session lock timeout measured from the first conflict. Rust detects wait cycles and SQL reports MySQL error 1213 to the victim.

SQL produces complete primary-table UPDATE projections, including when the binlog image mode is MINIMAL. Native callers provide complete row replacements through `Engine::write_statement_batch`. INSERT from a query reads from the statement snapshot, which local PX workers can inherit. Local parallel DML workers use Rust write branches, and the coordinator joins those branches before finishing the statement. REPLACE and ON DUPLICATE KEY UPDATE keep their SQL conflict handling and stage changes using the same Rust write handle. The SQL resolver still rejects INSERT IGNORE on tables with global indexes.

A local UPDATE can move a primary key within one Tablet and update its ordinary local indexes in the same Rust statement. Under deferred checking the existing SQL plan deletes old keys before inserting the replacement batches. Under immediate checking it submits a delete and insert for each row in input order on the primary and affected unique indexes. Both paths share the native rollback boundary and use the existing write and uniqueness APIs.

For supported INSERT and REPLACE plans on tables created with `AUTO_INCREMENT`, the existing SQL sequence service reserves keys in its own internal SQL transaction. On a Rust-format instance those catalog operations also use Rust. The user statement supplies the generated keys through the existing batch interface. Rolling back the user statement or a savepoint can leave a gap in the sequence. Serial ALTER supports sequence cache settings under the exclusive catalog reservation. The ALTER checks for a pending table rewrite in the catalog transaction. ALTER operations that change the definition through a table rewrite still use the offline DDL path.

Use `Engine::try_lock_schema` for transaction-scoped schema coordination. The catalog resource coordinates DDL and major freeze. Parallel DDL also reserves database names, object names, and object IDs in separate namespaces. Multiple shared holders may proceed together on a resource. An exclusive holder blocks competing requests for that resource until commit or abort. The caller handles contention and its request deadline. Schema reservations are transient.

For SQL FROZEN reads, the LS maintenance worker periodically holds a committed Rust snapshot. The reader clones that view, so it observes committed rows at the sampled version even during its own write transaction. Physical freeze and compaction honor the same Rust retention reservation. A session with a tighter staleness limit obtains the currently admitted view when the sample is too old. Restart and standby admit views only from the running engine or the completed replay frontier.

Use `engine.reader().oldest_readable_version()` when choosing a physical compaction retention boundary. Issued snapshots, including clones, and active repeatable-read transactions reserve their versions. If no reservation exists, the latest published transaction version bounds compaction so a newly admitted snapshot can read it. The reservations are in memory and live as long as the native transaction or snapshot requires them.

The statistics monitor drains committed DML counts from the transaction engine.
When `ASYNC_GATHER_FULL_TABLE_SIZE` is zero, the monitor skips placeholder
statistics for tables with no collected statistics. It retains the DML counts
so a later collection can use them after the preference changes.

## Tablet root crash recovery test

Run `python3 tests/recovery/pending_tablet_root.py /path/to/seekdb` on Linux with
PyMySQL installed. The test starts private server instances and sends SIGKILL
when a debug-sync point is waiting inside the real pending-row SSTable install.
It exercises the first install on both sides of root publication, then a
replacement root after a global freeze has published the LS checkpoint. Those
restarts check committed rows, rollback of the interrupted transaction, a
historical snapshot and a new write. A fourth case crashes after a scoped minor
freeze returns with a new tablet root and the previous LS checkpoint. It checks
the installed tablet, a historical snapshot and WAL replay on a second tablet.
Use `--run-dir DIR` to choose the parent of the temporary instances. Failed
instances retain their logs and data there.

## Standby transaction checkpoint test

Run `python3 tests/recovery/standby_transaction_checkpoint.py /path/to/seekdb`
on Linux with PyMySQL installed. The test starts a primary and a standby in
private directories. It bootstraps the standby from a multi-frame transaction
checkpoint before the first freeze. It checks that the standby sees the committed
rows, then observes an in-flight update after the primary commits it.

## UPDATE projection and wide rows

Under `binlog_row_image=MINIMAL`, a same-key base-table UPDATE can encode the old
and assigned values of its changed columns and the typed rowkey. WAL replay and
transaction checkpoints preserve the delta. The typed key allows a freeze to
address the row in the pinned SSTables, even for keys whose canonical encoding
cannot recover SQL datums.

Point reads and borrowed scans follow visible Rust versions until they have the
requested columns or reach the pinned physical boundary. Assigned SQL NULLs
stop the search for their columns. If the projection still needs a physical
predecessor, the storage reader checks its version and applies the assigned
columns to the physical row.

A Tablet freeze keeps the committed changes within each version together.
The oldest version and the newest shadow can fill missing columns from
their exact predecessors. Sparse versions between these boundary images
store only their assigned columns, and SSTable readers inherit their
remaining columns from older visible versions in the same SSTable.
The freeze keeps the unpublished writes of an active
transaction together on that Tablet when a pending delta still needs a
physical predecessor. The change stream keeps the first old value and last
assigned value per changed column of a net sparse UPDATE.

## Open follow-ups

### Batch standalone MemTable flushes

The standalone Rust server checks the applied WAL position every second by
default. When the position advances, maintenance tries to flush eligible
tablets. Under sparse writes this can produce a small SSTable on each pass.

TODO: Keep the periodic check and batch flushes using pending MemTable bytes,
memory or WAL pressure, and an age limit for the oldest unflushed data. Check
that sparse writes still make checkpoint and WAL-recycling progress.

For short resident-data benchmarks, set `SET GLOBAL maintenance_interval_ms = 600000`
on the disposable standalone instance before loading data. Allow the worker's
previous wait interval to elapse so it picks up the new setting. Measure
SSTable reads separately after confirming the data has been flushed.

### Independent major compaction on primary and standby

Give the primary and standby separate major compaction targets and progress.
Validate that both return the same data at a common readable SCN even when
their major compaction targets differ. During standby restore, require the
installed Tablet roots to cover the version intervals in the imported
transaction checkpoint before admitting reads or promotion.

### TRIM on out-of-row LOBs

Two rounds of five paired runs measured `SELECT LENGTH(TRIM(b))` on a
600,000-byte out-of-row value after updating it in the same transaction.
The medians in the two rounds were 398 and 401 µs in Rust, and 372 and 383 µs
in C++. Each run measured 80 reads and checked the result.
Tracing showed two LOB scan entries at `837e2de6d` and one at `233d65c1f`.
The cause of the latency difference is still open.

### Resident memory after sustained writes and minor freeze

On Linux at `2f8281123`, two runs per engine on the same 22-vCPU host used
550 sysbench clients, identical transaction counts and 30 tables. Each run
loaded 3 million rows, froze them, ran read and update workloads, then inserted
another 3 million rows. Mean server RSS after the read-only workload was
4.48 GiB for Rust and 4.47 GiB for the C++ baseline (`48cfcf587`). Peak RSS
over the full run was 8.51 versus 7.61 GiB. Sixty seconds after the final
minor freeze, RSS was 3.40 versus 1.11 GiB.

The same workload at `837e2de6d` ran five times per engine in alternating
order. Every run completed 7,560,000 timed transactions with zero ignored
errors or reconnects and ended with six million rows. Values are per-process
RSS in GiB, reported as median [minimum, maximum].

| Stage | C++ (`48cfcf587`) | Rust |
| --- | ---: | ---: |
| After read-only workload | 4.47 [4.46, 4.48] | 4.46 [4.45, 4.46] |
| Peak over the full run | 7.59 [7.59, 7.64] | 8.79 [8.77, 8.79] |
| 60 seconds after final minor freeze | 1.11 [1.06, 1.11] | 3.46 [3.45, 3.47] |

Two post-freeze checkpoint images at `837e2de6d` contained 4,156,309 and
4,156,674 transaction entries. The timed workload issued 4,160,000 write
transactions. A separate allocation-sampling run found 2.47 GiB
allocated in Rust versus 0.98 GiB in C++ after the final freeze. At checkpoint
publication around that freeze, Rust reported 0 and then 437 bytes of resident
MVCC row data. The checkpoint images were about 170 MB each.

Of the sampled live allocations in the 48-byte jemalloc class, all 4,057
originated in transaction admission. Their call sites created the shared
transaction read state and the transaction operation's reference-counted
allocation. All 43 samples in the 320-byte class came from internal B-tree
nodes of the decided transaction directory. The allocator reported 673 MiB
and 129 MiB of unused slab slots in those classes, respectively. Other
substantial classes held `TxVisibility`, boxed `TxEntry` values and directory
leaf nodes.

In that diagnostic run, each engine then performed two more cycles of 850,000
update statements followed by a minor freeze. Each cycle ended with six million
rows. Replaying the seed produced some no-op updates. Sysbench counted 326,826
and 231,456 writes for Rust and 333,768 and 229,089 for C++. The table shows
GiB at 60 seconds after each freeze.

| Measurement | After original workload | After update cycle 1 | After update cycle 2 |
| --- | ---: | ---: | ---: |
| Rust RSS | 3.49 | 3.60 | 3.87 |
| C++ RSS | 1.11 | 1.64 | 0.92 |
| Rust allocated | 2.47 | 2.66 | 3.01 |
| C++ allocated | 0.98 | 1.50 | 0.78 |

A diagnostic run of the same workload counted every decided entry against
the production eligibility checks. At the final freeze, 4,160,452 of
4,160,453 entries were reclaimable. One still had a resident row. No entry
needed a live handle or an installed pending-row boundary. The default
sweep examined 4,096 candidates and reclaimed all 4,096.

Two more minor freezes ran in the same process, each after incrementing the
same row once. The control kept the default budget. The intervention started
at the beginning of the directory and examined all entries with the same
eligibility checks. Both stages retained six million SQL rows. Memory was
sampled 60 seconds after each freeze.

| Sweep | Entries reclaimed | Decided entries left | RSS (GiB) | jemalloc allocated (GiB) | Checkpoint bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| Default control | 4,096 | 4,152,280 | 3.47 | 2.47 | 170,246,343 |
| All candidates | 4,152,305 | 1 | 1.03 | 0.80 | 6,895 |

The checkpoint scan budget left a backlog of eligible transaction outcomes
that accounted for 2.44 GiB of RSS in this experiment. The batched sweep retains the resident-row, handle and pending-row protections.

The production fix at `a8ac69d90` was tested on the same 22-vCPU Linux
host with the original workload and settings. All six baseline runs and five
fixed runs completed 7,560,000 timed transactions with zero ignored errors or
reconnects and ended with six million rows. Medians [minimum, maximum] include
every completed main workload, including runs whose subsequent probe timed out.

| Measurement | Rust baseline | Rust with batched sweep |
| --- | ---: | ---: |
| RSS 60 seconds after final minor freeze (GiB) | 3.48 [3.45, 3.49] | 1.08 [1.07, 1.09] |
| Peak RSS through final freeze (GiB) | 8.79 [8.78, 8.79] | 8.79 [8.78, 8.79] |
| Final minor freeze (s) | 57.18 [56.83, 57.45] | 56.71 [56.39, 58.38] |
| Transaction checkpoint publication during that freeze (s) | 3.86 [3.83, 3.86] | 3.48 [3.46, 3.52] |

An additional probe ran 850,000 update statements, then froze one tablet
while eight clients updated independent rows in another table. One of five
tablet freezes timed out on each build. An earlier exploratory global freeze
with concurrent writers also timed out on the baseline. Among successful
tablet freezes, per-run client COMMIT P99 medians were 4.04 ms on baseline and
3.76 ms with the fix. Restricting the window to traced transaction checkpoint
calls gave 3.28 ms [3.02, 3.78] across four baseline runs and 3.45 ms
[3.44, 3.67] across three fixed runs with synchronized clocks. The observed
ranges overlap. These measurements establish the post-freeze memory reduction.
Peak RSS remains above the native C++ baseline.

### Optimizer cardinality estimates

Whole-table estimates for resident rows count small tables exactly. For larger
tables, the estimator samples distinct row slots across the Tablet under a
budget of 1,024 row versions. Compare resulting plans and query times when a
change in estimates affects the chosen plan.

The full mysqltest comparison found 18 estimate-related differences. Recheck their plans and estimates separately when the estimator changes. They cover `constraint.base`, `das.das_parallel_basic`, `das.index_merge`, `delete.delete_minmal_basic`, `expr.func_in_none`, `join.hash_join_empty_left_table`, `optimizer.optimizer_bug18058771_mysql`, `optimizer.optimizer_bug2024121200106448730_mysql`, `optimizer.optimizer_bug45981652_mysql`, `optimizer.optimizer_bug54161273_mysql`, `optimizer.query_range_always_false`, `partition.ob_partition_dml`, `plan_cache.single_dist_plan`, `px.partition_granule_in_task_order_plan`, `px.px_sql_mem`, `subquery.subquery_sj`, `subquery.subquery_sj2`, and `update.update_minimal_basic`. This grouping tracks observed differences. Each plan needs its own diagnosis.

### Resident range-scan comparison

At `837e2de6d`, eight sysbench clients read random 100-key primary-key ranges
on four tables of 10,000 rows. Each engine ran five trials per case on the same
22-vCPU Linux host, with six logical CPUs for the server and two for the client.
Both engines used a table range scan. All four data tablets acquired a nonempty
SSTable at minor freeze. The table shows median completed queries per second.

| Read view | C++ resident | Rust resident | C++ frozen | Rust frozen |
| --- | ---: | ---: | ---: | ---: |
| Fresh per statement | 21,946 | 23,297 | 24,611 | 24,895 |
| Fixed repeatable read | 22,092 | 23,352 | 24,879 | 24,786 |
| Fixed before another connection committed | 22,175 | 23,122 | 24,768 | 24,324 |

The historical readers verified that they still saw the original marker after
the writer committed. The earlier 17.4% resident throughput deficit did not
reproduce on this host. Frozen throughput ranges overlapped in all three cases.
A separate eight-client workload issued 20,000 non-indexed updates per trial
on freshly prepared and frozen data. Median throughput was 12,863 updates/s
for C++ (`48cfcf587`) and 13,319 for Rust, with overlapping trial ranges.

Scan packing clones the selected immutable row references while holding the State read lock, then releases the lock before building the contiguous byte buffer. The C++ merge retains replaced pages until the cursor resets; this keeps borrowed datums valid across page and query-range transitions. Continuation keys have independent ownership.

### Snapshot-visible BM25 document counts

BM25 scoring can count visible document IDs even when only one document matches. In a warm, single-partition test with 65,536 recently inserted documents, one match, and no explicit freeze, the median search took 14.55 ms. The C++ baseline took 0.094 ms using the estimate from a fresh `ANALYZE TABLE`. These timings cover the whole query.

BM25 counts documents at the statement snapshot. A fully resident tablet
counts visible Rust row versions without decoding the rows. A fully covered
physical tablet counts its major rows and the net changes in complete minor
SSTables. For a mixed tablet, typed Rust mutations provide the remaining net
change, including the transaction's own visible writes. The count falls back
to the aggregation scan if the physical count or the overlay cannot be
established exactly, or if the overlay exceeds the version budget.

On the same 22-vCPU Linux host, the 65,536-document, one-match query
took 36.39 ms before the change and 2.46 ms with the resident count.
After minor freeze it took 23.29 ms and 0.38 ms. After one additional
nonmatching insert it took 24.34 ms and 0.36 ms. Each pair is the median
of five alternating trials. Matching IDs and scores agreed in every
trial.

### HNSW index-merge plan expectations

The downstream cases `vector_index.index_merge_with_hnsw` and `vector_index.index_merge_with_hnsw_without_pk` expect a `VECTOR INDEX ADAPTIVE INDEX MERGE SCAN`. Both the C++ baseline and Rust execute a `DISTRIBUTED INDEX MERGE SCAN` followed by a `TOP-N SORT`. The full outputs matched across C++, Rust before the async HNSW change, and Rust after it. Keep the original assertions open until the optimizer's expected plan for these predicates and the force-index-merge test setting has been established.

## Temporary CXX interfaces

The Rust libraries build without CXX by default in Cargo. The C++ product enables `cxx-bridge` in the product Cargo manifest and the Bazel targets. The transaction bridge borrows the opaque `wal::Stream` type from the WAL bridge. C++ log callbacks are registered by `src/logservice/wal_adapter/handle_impl.cpp` for the C++ log service. The transaction crate waits for durable appends through the Rust WAL API.

| Bridge interface | Current caller and Rust path awaiting migration | Removal condition |
| --- | --- | --- |
| `EngineHandle`, `TransactionHandle`, `SnapshotHandle`, `begin`, `txn_snapshot`, `read_current`, transaction identity, named savepoints, `commit`, `abort`, `outcome` | SQL uses `LocalTransaction` and `LocalReadView` in `src/storage/ls/transaction_api.cpp`. It passes the snapshot through `ObTxReadSnapshot`. The C++ HNSW adaptor borrows the same view for its auxiliary vector-ID scan. Core calls already work in native Rust. The C++ session still owns the production invocation and handle cleanup. | Switch the SQL session and transaction control to native handles and call the same Rust methods. Pass the native snapshot directly to the vector search when its callers move to Rust. Delete the CXX forwarding methods and C++ transaction session shims once their final storage callers are gone. |
| `ReadTransactionHandle`, begin, refresh, snapshot, named savepoints | `LocalReadTransaction` in `src/storage/ls/transaction_api.cpp` adapts explicit and implicit read-only SQL transactions while the instance write gate is closed. It obtains the first view on demand and read-committed refreshes from `ObLSService::admit_transaction_read`. | Move SQL session lifetime and replay-frontier selection to native callers. Use `ReadTransaction` and `Recovery::admit_read` directly and remove the CXX read-only transaction adapter. |
| `StatementHandle`, `begin_statement`, `statement_snapshot`, `end_statement`, `refresh_retry_snapshot`, `insert_statement_batches`, `write_statement_batches`, `lock_statement_batch` | `ObSqlTransControl` starts Rust statements on Rust-format instances. `ObDASInsertOp`, `ObDASUpdateOp`, and `ObDASDeleteOp` pass supported mutations to their Rust statement. For ordinary local indexes and the index for a heap table’s logical primary key, the DAS DML operations project index rows and route each batch to its Tablet. UPDATE uses the old and new projections for keys that change. `ObDASLockOp` supplies keys for no-op updates and locking reads. `src/storage/ls/transaction_row_batch.cpp` encodes the C++ row, preserves the original primary-key datums in the delete batch, and passes the projected before-image for UPDATE and DELETE. `ObAccessService::probe_insert_base` holds committed SSTable handles while it obtains key presence and a version bound. For an incomplete unique index, `LocalTransaction::write_rows` uses `lock_statement_batch` before repeating the physical probe. Rust decides write conflicts and checks uniqueness against the supplied physical presence and its own versions. A duplicate error identifies the input row. The bridge translates the position across WAL-sized batches for SQL diagnostics and reports the prefix already applied. The trial insert retries only the unapplied suffix to collect conflicts. On retryable row conflicts, `ObResultSet` keeps the native autocommit transaction and asks it to release the old snapshot after statement rollback. The native route awaits the SQL statement driver and physical probe. | Move statement orchestration, row conversion, and the physical probe to the native SQL and storage callers. Call `Engine::begin_statement`, `Engine::insert_statement_batch`, `Engine::write_statement_batch`, `Engine::lock_statement_batch`, `Engine::end_statement`, and `Engine::refresh_retry_snapshot` directly, then delete the forwarding handles, buffers and DAS adapter. |
| `SavepointHandle`, `savepoint`, `rollback_to`, `release_savepoint`, `statement_current_snapshot` | The C++ `LocalTransaction` forwards the trial savepoint and refreshed read view for `ObTableReplaceOp` and `ObTableInsertUpOp`. Their DAS conflict checks consume the same view. The native methods already work directly. Production native callers await migration of SQL expression evaluation and physical point lookups. | Have the native SQL operators call `Engine` directly with their statement and savepoint. Remove the CXX forwarding methods and the C++ trial handle when the existing conflict operators are retired. |
| `oldest_readable_version` | `ObFreezeInfoMgr::get_min_reserved_snapshot` asks `ObLSService` for the Rust retention boundary before choosing which Tablet versions to keep. The call serves C++ compaction and Tablet store retirement. | Move the compaction and retirement callers to native storage and call `engine.reader().oldest_readable_version()` directly. Remove the CXX forwarding method and the C++ LS lookup. |
| `LockReleaseHandle`, `watch_write_blocker`, and readiness accessors | `LocalTransaction::write_rows` uses the encoded C++ SQL batch to ask Rust who blocks a rejected write. `ObLockWaitMgr` retains the Rust ticket while the transport request is queued and drops it on dequeue. The C++ SQL transaction adapter forwards commit, rollback, and victim resolution wakeups to that scheduler. | Once the SQL caller and scheduler move to Rust, use `Engine::watch_statement_write_blocker` directly and remove the CXX handle, C++ wakeup forwarding, and native holder hash in the old request queue. |
| `reserve_tablet_writes` | `ObDropTableHelper`, `ObDDLOperator`, and `ObDDLService` request the reservation through `ObInnerConnectionLockRuntime::lock_tablet` and `LocalTransaction` before changing the recycle-bin catalog. `ObIndexBuildTask` reserves unique index Tablets through the same path before taking the validation snapshot. The same forwarding applies to other in-transaction exclusive Tablet lock requests with a zero wait timeout. The native transaction operation is available directly. The production caller still resolves the table and its indexes and LOB roots through C++ DDL. | Call `Engine::reserve_tablet_writes` with native Tablet IDs when the DDL caller moves to Rust. Remove the CXX method and the C++ connection forwarding. |
| `stage_snapshot_hold` and `open_held_snapshot` | `ObIndexBuildTask` stages the hold alongside the write schema through its inner SQL transaction. It opens the Rust snapshot by task ID through the LS lease and records the SCN for its worker. The task stages release when it deletes its record. The SQL coordinator opens the build hold to send the SCN through PX. The scheduler and the checksum workers use a separate validation hold so the checksum covers committed writes after backfill. The C++ worker reopens the hold and reads through it after verifying the SCN. `ObDDLTaskRecordOperator::lock_index_build_task` checks the same SCN before changing the index status. | When the scheduler, index catalog publisher, backfill executor and checksum workers move to Rust, use `Engine::stage_hold_snapshot`, `Engine::open_held_snapshot`, and `Engine::stage_release_snapshot` directly. Remove the CXX stage and open calls and the C++ forwarding methods. |
| `stage_write_schema`, `WriteTarget`, and `StaleSchema` | The DDL write-version update runs through `ObTabletBindingMdsHelper::modify_tablet_binding_for_write_defensive`. The C++ inner SQL adapter forwards the Tablet IDs and version to Rust. DAS writes, row locks, and the Change Stream index worker supply their schema version through `LocalTransaction`. Native callers use `Engine::stage_write_schema` and the Rust `WriteTarget` directly. | Pass native Tablet IDs and the planned schema through the Rust DDL and SQL callers. Remove the forwarding methods and the CXX target and error mappings when those callers migrate. |
| `try_lock_schema` | `ObInnerConnectionLockRuntime::lock_obj` routes catalog coordination for DDL, major freeze and fork cleanup, and name and ID locks for parallel DDL. C++ callers supply the resource identity and wait deadline through the transitional SQL connection. Standalone Rust callers use `Engine::try_lock_schema`. | Move those callers to native transaction handles, call `Engine::try_lock_schema` directly, and delete the bridge resource kinds, CXX entry point and SQL connection dispatch. |
| `read_point_changes`, `select_row_source` | `ObTableScanIterator` issues one batch against the Rust snapshot. `ObSingleMerge` and `ObMultipleGetMerge` apply the chosen changes before SQL projection. The shared C++ merge adapter probes exact committed minor SSTable versions when a table-wide bound leaves the choice open. It uses the physical write bound carried by a major SSTable, including deletes absorbed into compaction, and falls back to the snapshot bound for older SSTables. It supports a newer Rust value or deletion and a newer physical tombstone. A newer sparse physical update still requires column fusion across the sources. | Move the physical version probe and row merge to Rust storage. Call `VisibleVersion::select_row_source` directly and remove the CXX source selection, payload copy, and C++ probe. |
| `scan_changes` | `ObMultipleScanMerge` reads Rust pages against the SQL snapshot and merges them with SSTable rows before SQL filtering and projection. The adapter supports multiple query ranges with ascending key columns, in either scan direction. All ranges share the Rust snapshot and pinned physical tables. The merge consumes one range at a time and feeds the corresponding physical version evidence to the Rust row-source selector. Scalar aggregation consumes the merged rows. Grouped pushdown, scan advancement and some overlapping versions still need support. | Move the physical cursor and ordered merge to Rust and call `PhysicalReadLease::scan_changes` directly. Remove the page response, C++ cursor and its key comparison once SQL uses the native iterator. |
| `SnapshotHandle::pin_physical`, `PhysicalReadHandle` | `TabletPhysicalRead` binds the Rust lease to the physical tables selected by the C++ caller. Point and range merges, sampling, uniqueness probes, estimates, and block statistics use this entry point. For ordinary reads, it verifies the selected major and minor SSTables against the installed Tablet interval before supplying coverage. A lease with coverage omits the covered committed row from the overlay. Read paths with insufficient proof keep their Rust overlay pinned. Row batches and status codes cross through `LocalPhysicalRead`. | Native SQL and Tablet readers can hold `PhysicalReadLease` with their pinned table lists and call its point and scan APIs directly. Remove the forwarding handle after those C++ merge callers migrate. |
| `PhysicalReadHandle::check_physical_scan`, `PhysicalReadHandle::check_no_resident_rows` | `ObTableScanIterator` checks normalized ranges and points on the pinned lease. Block sampling uses the row merge that applies truncate filtering. C++ block statistics retain the whole-table check. The range guard allows committed physical scans where the Rust snapshot has no visible changes in the requested range. The guard also selects the temporary mixed range iterator when its scan shape is supported. | Route mixed reads through the version-aware iterator. Delete the temporary checks and `PhysicalMergeRequired` after the final physical-only consumer migrates. |
| `count_uncovered_rows`, `estimate_resident_rows` | `ObLSTabletService::estimate_row_count` supplies key ranges and a work budget through the pinned physical read handle. The adapter counts small resident ranges and samples distinct resident keys directly by slot across the tablet for whole-range estimates. With SSTables, it uses the same pinned merge as SQL for a bounded exact count. | Call `PhysicalReadLease` directly from the native optimizer and storage scan. Remove the bridge once that caller owns Tablet coverage selection and the physical merge. |
| `take_dml_stats`, `restore_dml_stats` | `ObOptStatMonitorManager` drains committed Tablet totals from Rust, maps Tablet identifiers through the C++ catalog, and returns unconsumed totals if collection fails. The counter is advisory and process-local. | Move catalog mapping and statistics collection to a native caller, then drain `Engine` directly and remove the CXX methods. |
| `RecoveryHandle`, open and import, replay, sealing and promotion, engine leases, drain and retirement | `src/storage/ls/rust_transaction_runtime.cpp` owns C++ LS replay registration, dispatch, promotion and handle leases. `src/storage/tx_storage/ob_ls_service.cpp` drives the WAL and transaction drain for role changes. The native `Recovery` lifecycle is available. For passive reads, `ObLSService::admit_transaction_read` passes the C++ log replay frontier to `RecoveryHandle::admit_replayed_read`. `SnapshotHandle` serves both standby and primary point and range reads. | Move the shared replay cursor, dispatch and role sequencing to the native instance runtime. Call `Recovery` and `Engine` directly and delete the C++ runtime, lease wrappers and corresponding CXX entry points. |
| `stage_storage_effect`, `stage_tablet_removal`, `commit_with_storage`, `StorageCommitHandle`, `publish_storage_commit`, and pending replay effect accessors and acknowledgment | `ObInnerSQLConnection::register_multi_data_source` stages effects and `TransactionEngineLease::commit` installs and publishes them for independent Tablet creates, attached ordinary local indexes, initial LOB auxiliaries, heap primary-key roots, local HNSW auxiliary roots, and permanent removal. `RustTransactionRuntime::replay` installs the same batches before advancing the shared replay dispatcher. The C++ storage helper decodes a serialized Tablet create batch and publishes the initial committed Tablet roots with their owning data Tablet IDs. For a new LOB data Tablet, its root also stores the two auxiliary Tablet IDs, which the existing physical reader can recover. Rust publishes the catalog changes after all roots are installed. The DDL merge caller uses the same bridge to register a completion payload. The Tablet installer creates a committed MDS value at the Rust SCN. DROP converts a C++ ID batch to native Tablet IDs and replaces the root with durable deletion status. The native transaction calls already exist. The product still needs a native DDL caller, replay coordinator and Tablet installer. | Once those callers move to Rust, use `Engine::stage_storage_effect`, `Engine::commit_with_storage`, and `Recovery::pending_effect_commit` directly with the native Tablet effects codec. Remove the receipt wrapper, accessors, and C++ routing after the last serialized C++ batch consumer moves. |
| `lookup_outcome` on the engine and recovery handles | The SQL diagnostic point lookup in `ObAllVirtualTxData` queries the LS by transaction ID. The result includes the Rust state and the version of a committed transaction. Columns for the former C++ operation list and its log positions return NULL. | Move the observer diagnostic and the LS lifecycle to Rust, call `Engine::outcome` or `Recovery::outcome` directly, and delete the forwarding methods. |
| `CatalogCursorHandle` | On a passive Rust-format replica the Change Stream fetcher polls native `ChangeStream::open_catalog` at the completed shared SCN. It consumes exact native DDL versions. The catalog projection can reopen at a retained entry boundary with an installed schema seed. The promoted primary switches to the durable row source. | Delete the CXX cursor when the native consumer owns fetching and its downstream tasks. |
| `RowChangeCursorHandle` and `ChangeRowReaderHandle` | The C++ Fetcher opens the raw WAL row stream from the saved system-table LSN. The Dispatcher reads commit metadata and the leased net changes. The worker commits its applied SCN with the target writes. | Move the Fetcher and Dispatcher to `ChangeStream` and `CommittedChanges` once their callers are native. |
| `scan_replay_floor` and `confirm_scan_floor` | The Fetcher persists an eligible proposal in `change_stream_min_dep_lsn` before confirming it. An earlier unfinished transaction holds the replay floor back. The WAL recycler uses the confirmed floor for an active primary with a ready schema. | Call the native cursor when its owner moves to Rust. |
| Checkpoint image creation and inspection | `src/storage/ls/ob_ls.cpp` publishes the Rust image through `StorageMetaService` in LocalStore. An explicit tablet minor freeze publishes SSTable roots for the requested tablets. The LS checkpoint advances through LS checkpoint tasks. The physical publisher writes an inactive checkpoint slot in bounded LocalStore transactions. One durable head row selects the complete image. Recovery and standby read the head and all selected chunks from one Store snapshot. `src/storage/tx_storage/ob_ls_service.cpp` validates imported images. C++ standby transport copies the image. Native recovery already reads the image and verifies its exact position against the WAL. The C++ recycler bounds deletion by the persisted mixed LS checkpoint and the Change Stream dependency. On Rust volumes with asynchronous indexes, recycling uses the durable replay floor published by the live row source for a ready schema. | Move checkpoint publication and standby installation to the native instance and storage owners. Pass `Checkpoint` and image bytes directly. Delete the CXX image types, inspection entry point and C++ publication adapter. |
| `seal_freeze_boundary` and `tablets_for_freeze` | `ObMajorMergeInfoManager` seals the proposed SCN through the transaction API before its freeze-info commit. `ObLS` enumerates the applied Tablets for log-stream freeze and before major broadcast. Native callers can seal a cutoff and enumerate Tablets directly. | Call `Engine::seal_freeze_boundary` and `Engine::tablets_for_freeze` from the native compaction coordinator and remove the CXX methods and C++ transaction forwarding. |
| `FrozenTabletHandle`, `freeze_tablet`, `next_rows` and cutoff accessors | `ObLS::materialize_rust_tablet_` in `src/storage/ls/ob_ls.cpp` requests a bounded cursor. `src/storage/ls/transaction_sstable_writer.cpp` builds a mini SSTable with the current Tablet schema and writer. C++ publishes its root and coverage together through `ObLSTabletService`. For an instant column addition, the writer verifies that the catalog preserves all existing physical ordinals, materializes missing fields with their original defaults, and publishes the compatible storage schema with the root. Native freeze already works. Native publication awaits the Rust Tablet writer and root publisher. | Have the Rust storage caller consume `Engine::freeze_tablet` directly and publish the replacement Tablet. Remove the CXX cursor and paging calls, the C++ writer and the freeze publication adapter. |
| `evict_published_tablet_rows` | `ObLS::materialize_rust_tablet_` passes its export handle and coverage read from the installed Tablet root. Rust checks both before evicting covered versions. The native production caller awaits ownership of Tablet root publication. | Have the native storage caller pass the export’s `FrozenTablet::boundary` to `Engine::evict_published_tablet_rows` after durable installation. Remove the CXX forwarding method. |

Remove `src/bridge.rs`, the `transaction` entry in `rust/modules.bzl`, and the product's transaction bridge feature after the last C++ caller has migrated and the production build no longer generates or links the bridge. The C++ WAL bridge has its own log-service callers and follows their migration. `StandbyRpcService::fetch_log` holds a WAL read-retention handle until the response stream closes. The native WAL supplies `Stream::retain_for_read`. The Rust standby transport can use it directly when it owns the fetch stream, at which point the CXX retention constructor and status adapter can be removed. This handle covers one fetch request. `StandbyRpcService::fetch_ls_view` and `ObStandbyWalBaseInfoBuilder::build` use `ObLogHandler::retain_wal_base` to pin the current base while producing their responses. The native standby transport can replace that CXX forwarding method with `Stream::retain_from_base` when it owns these operations. Standby bootstrap opens a dedicated retention stream before reading the source view and holds it through initial replay. `StandbyRpcService::fetch_log` acquires the Rust WAL lease on the source. The C++ bootstrap holds the transport reader until replay is ready. Once the standby driver uses the native Rust transport, move this lifecycle to the native source and destination drivers and remove the CXX wait and stream status methods used by bootstrap.
