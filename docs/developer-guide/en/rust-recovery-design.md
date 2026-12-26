# Physical backup and continuous recovery

For implemented commands, failure handling and deployment limits, see
[Physical recovery on the Rust server](rust-recovery-operations.md).
This document records the design and the original starting point.

**Target architecture.** The first deliverable is a backup
that restores into an empty directory on another machine with the source
offline. A standby uses the same installer and keeps feeding WAL to the
same recovery session. The engine decides what is safe to read, checkpoint,
recycle and promote. Optional modules choose the source, schedule and target.

The first replication mode is asynchronous, with one upstream and explicit
promotion. A successful commit on the primary only guarantees local durability.
Synchronous commit, automatic election, multi-primary writes, cascading
replication and compatibility with legacy LS backups are outside this design.

## Starting point

The observations below describe the baseline at `c7a1171596`, before the
addition of native standby support. Interface names illustrate the design.

| Existing path | What the implementation must change |
| --- | --- |
| [Storage startup](https://github.com/oceanbase/seekdb/blob/c7a117159618f16abec2776ae5d70be5be19f173/rust/engine/src/startup.rs#L132-L190) | Startup opens the paged checkpoint, verifies physical coverage, applies effects, seals replay and promotes. Separate opening and replay from the decision to become writable. |
| [Engine ownership](https://github.com/oceanbase/seekdb/blob/c7a117159618f16abec2776ae5d70be5be19f173/rust/engine/src/lib.rs#L177-L225) | Storage owns a writable transaction engine. Checkpoint publication and maintenance assume it exists. Share physical resources and checkpoint publication with recovery. |
| [Imported groups](https://github.com/oceanbase/seekdb/blob/c7a117159618f16abec2776ae5d70be5be19f173/rust/wal/src/stream.rs#L1131-L1159) | Import persists groups. Local append tracking does not prove that imported groups reached the transaction reader. |
| [Passive reads and sealing](https://github.com/oceanbase/seekdb/blob/c7a117159618f16abec2776ae5d70be5be19f173/rust/transaction/src/recovery.rs#L536-L645) | The caller supplies the completed SCN and drained LSN. A caller that skips replay can supply the durable end. Keep that authority inside the engine. |
| [Tablet images](https://github.com/oceanbase/seekdb/blob/c7a117159618f16abec2776ae5d70be5be19f173/rust/engine/src/tablet/image.rs#L135-L215) | The test-only reader takes a source tablet and can resolve pending transaction decisions from its in-memory tables. A portable backup must carry these dependencies. |
| [Server startup](https://github.com/oceanbase/seekdb/blob/c7a117159618f16abec2776ae5d70be5be19f173/rust/server/src/main.rs#L96-L136) | Catalog initialization, orphan cleanup, unlogged reset and maintenance run before or around SQL admission. Split validation from operations that write replicated state. |

## Instance ownership and lifecycle

Keep `wal`, `transaction` and `storage` private to `engine`. Factor the directory
lease, WAL environment and stream, tablet store, checkpoint selection and
maintenance coordination into one physical store owned for the instance
lifetime. The server retains its data directory lock through final shutdown.
The engine owns exactly one driver for the row store at a time.

- The writable driver owns the existing transaction engine and grants write
  handles. Keep the direct local commit path free of extension dispatch.
- The recovery driver owns `transaction::Recovery`, a validated WAL cursor and
  the completed replay position. It grants passive snapshots and controls
  imports. Only this driver can seal the replay it performed.
- Both use the same tablet effect installer, transaction visibility rules,
  checkpoint record encoder and publication protocol. Preserve the reader and
  its pins when transferring ownership. Avoid a second transaction directory.

Select the driver when opening the instance and when admitting a transaction.
Use separate handles for writes and passive reads. A boolean read-only SQL
setting cannot enforce this contract. No plugin may obtain a writable engine,
a raw stream, a KV handle or a filesystem path into the live store.

Persist a small, checksummed control record outside the replicated row stream
under the directory lock. It contains the instance identity, dataset identity,
lineage and parent cut, generation, durable intent, selected store generation
and any incomplete transition. Publish by syncing the new record, atomically
replacing the selector and syncing its directory. Reuse the repository's
directory durability rules. Only a pristine directory may create a fresh
writer identity. A missing or corrupt record on an initialized store blocks
write admission. A restart reads this record before opening the row WAL for
local append, even when every extension is missing.

| Durable intent | Allowed activity after validation | Next transition |
| --- | --- | --- |
| Installing | Resume or discard a staging generation. No SQL. | Select a complete generation and enter recovery. |
| Following | Import and replay. Offer passive reads after the consistent cut. | Pause, resume or request promotion. |
| Restoring | Replay a bounded backup or archive. No user writes. | Finish at a verified target or remain stopped. |
| Fenced | Reject local writes across restarts. Report the final durable boundary when drained. | Explicit operator-directed rejoin or reseed. |
| Promoting | No client writes or imports. Revalidate authority, lineage and sealed cut. | Resume the same transition or stay fenced. |
| Writable | Complete local crash recovery before admitting transactions. | Fence for a planned handoff or shut down. |

Readiness and pauses are transient. On every restart reconstruct them from
the selected checkpoint and verified local WAL. A writable restart needs no
remote connection. A follower with a missing transport can recover its local
prefix and report stale status. It must never fall back to writable startup.

## One authority for replay progress

Positions refer to one dataset and lineage. An LSN is a byte offset, and each
end LSN is exclusive. An SCN orders versions. Compare like units only. Bind
each published cut to the corresponding WAL boundary and preceding SCN.

| Position | Owner and meaning |
| --- | --- |
| Received | Transport telemetry for the contiguous input buffered this session. It has no recovery authority. |
| Durable end | WAL has validated and persisted all groups through this end. Resume import here after reopening the WAL. |
| Applied end | The recovery driver has consumed the contiguous prefix and installed all corresponding effects. |
| Readable SCN | The reader may expose this consistent snapshot. It excludes incomplete effects, missing checkpoint rows and uncommitted changes. |
| Checkpoint end | The transaction state and physical coverage selected by the last durable publication. |
| Required WAL start | Earliest redo needed to reconstruct that publication, including earlier row records still referenced by the checkpoint. |

For a fully admitted generation, required start ≤ checkpoint end ≤ applied end
≤ durable end. During bootstrap the selected checkpoint may be ahead of the
replay cursor. Keep admission closed until the required prefix and physical
dependencies are verified. Never infer an applied position from an empty
local append queue. The WAL's local `applied_boundary()` has that specific
limitation for imported groups.

For example, a checkpoint at byte 900 may still need redo starting at 640.
If a receiver has persisted through 1200 and installed through 1050, it can
resume receiving at 1200. After a crash with the same checkpoint it must
replay from 640. Recycling through 900 would lose required rows. Reading
through 1200 would expose an unverified state.

### Recovery interface

These operations describe the native Rust contract. External callers get
only authorized operations through opaque handles.

| Operation | Guarantee |
| --- | --- |
| `open_recovery(store, intent)` | Verify the selected generation, WAL base and physical coverage. Return a session with local append fenced. |
| `import(session, batch)` | Accept complete consecutive WAL groups for the selected history. Return the durable resume token only after persistence. |
| `advance(session, limit, budget)` | Read validated entries from local WAL in order. Return progress, need-input, paused-at-target or a failure. The limit is an upper bound. |
| `begin_read(session, isolation)` | Pin a snapshot chosen by the driver or report that recovery is incomplete. |
| `checkpoint(session)` | Capture and publish a recoverable prefix. Return the earliest WAL still required. |
| `finish(session, authorization)` | Stop import, drain replay, verify the terminal boundary and consume the session once. Require authority appropriate to restore or promotion. |

Start with sequential replay using the native transaction format. The
existing `wal::replay` dispatcher parses a legacy `ObLogBaseHeader`, whereas
the native transaction log carries `TXN1`. Reuse the startup record path and
its validated end-of-range check. Do not assume the legacy dispatcher can
consume native entries.

Capture a durable upper bound per batch. Consume every entry including any
validated padding. Apply transaction fragments in order. Stop publication
before an incomplete row. For a DDL or storage decision, install the physical
effects idempotently and acknowledge the exact decision before advancing the
completed prefix. On a retryable installation failure, retry that decision.
On corrupt input, stop and report the last verified position. Never skip a
failed entry. Seal only with a completion proof produced by the cursor.
A negative test must import a committed row, skip replay and observe both
read advancement and promotion rejected.

## Portable backup and installation

### Capture one cut

1. Open a bounded export lease. Protect the retained WAL base before choosing
   a checkpoint so concurrent recycling cannot remove an earlier redo range.
2. Under checkpoint selection and tablet publication coordination, select a
   complete checkpoint and pin its page view, required transaction decisions,
   tablet topology and immutable roots. Include catalog and auxiliary tablets.
   Validate coverage and history floors at the same cut. If any root cannot
   represent the cut, retry selection or produce a fresh checkpoint.
3. Compute the required WAL start across the **whole** checkpoint, including
   unchanged pages. Acquire the precise WAL pin before releasing the broad
   one. Pin a valid group boundary at or before the required start. Record
   the exact replay offset separately. Release selection locks before
   streaming. No disk export, network wait or plugin call holds these locks.
4. Stream bounded chunks from pinned resources. End at a complete WAL group
   covering the consistent cut. If a group crosses the cut, select a later
   consistent group boundary or fail selection. Publish the manifest last.
   On cancellation, timeout or quota exhaustion, release all pins and leave
   the incomplete generation invisible. A retry obtains a new cut unless the
   same lease is still valid.

| Backup content | Required information |
| --- | --- |
| Manifest | Format and feature versions, dataset and lineage, backup ID, segment geometry, WAL base including predecessor checksum, required start, checkpoint and consistent end, chunk lengths and digests. |
| Transaction image | Full materialized checkpoint directory and pages, outstanding transaction state, undo and allocator reservations. A delta alone is insufficient. |
| Tablet images | Identity, coverage, history floor, layout dependencies, backfill state, sequence bounds, versioned rows and auxiliary metadata needed to reopen each tablet. |
| Decision dependencies | For each pending physical version, include the active transaction dependency or a sealed decision with its sequence and undo information. Resolve against the exported cut. |
| WAL | Every group needed from the retained base through the advertised consistent end, including padding. Also pin the suffix if a live follower will take over. |

The instance KV store and its private WAL stay local. Reconstruct physical
addresses, allocation maps, manifests and transaction dependency edges on
the destination. Read source recovery facts through engine handles. Never
send a raw KV key range. SQL catalog data travels with the row store.
Extension binaries, credentials, host paths and instance identity remain local.
Treat unlogged relations as empty after restore and deny their reads while
following until that semantic is implemented. Exclude temporary sessions.

### Install without the source

The installer owns an empty target under an exclusive directory lock. Refuse
to overwrite a live instance. Validate versions, lineage, size limits and
chunk integrity before publishing anything. Write into a staging generation.
Rebuild local SSTables and KV metadata, restore checkpoint pages and pending
dependencies, then import the required WAL. Bind pending versions using the
destination reader or sealed decisions in the backup. No import method may
take a source tablet reference.

Use the normal paged recovery path to validate all publications and replay
to the consistent end. Validate live tablets, catalog and allocation bounds.
Sync data and metadata before switching the durable selector. A crash must
select either the previous valid generation or an incomplete installation
that cannot serve traffic. Resume only verified chunks of the same manifest.
Reject a missing page, mismatched history, unsupported layout or truncated WAL
before readiness. Keep the source offline throughout the restore test.

### Continue from archive or live WAL

Hand off the backup pin to a bounded follow lease before releasing it. The
source issues a resume token containing history, next group LSN and predecessor
identity. Reconnect with the receiver's durable token. On a lost acknowledgment,
compare the overlapping history before resuming. Never pass duplicate data to
`append_imported` as new data. A gap requires an exact archive range or a new
base. A fork requires an explicit history change. Bound pin age and retained
bytes per consumer. Expiry invalidates the lease and reports the missing
range. Restarting the source invalidates in-memory leases, so revalidate the
actual retained range on reconnect.

Archive complete groups under immutable history and range identifiers. Publish
a contiguous archive watermark only after durable object publication and
verification. A follower may fill gaps from that archive. A backup catalog
must report broken coverage and expire dependent recovery claims if a range
is lost. A slow consumer must never pin the primary disk without a limit.

For bounded restore, first support an inclusive SCN at a safe group boundary.
Resolve the greatest consistent cut at or below the requested target and
report the actual cut before accepting it. Reject targets before the backup's
consistent end or beyond proven coverage. Never silently round an exact
request. Keep later input outside the selected WAL so ordinary restart cannot
replay past the target. A restored writable copy starts a new history with
its parent cut recorded. A standalone clone receives a fresh dataset ID.
Wall-clock PITR requires a durable commit-time mapping and a defined ordering
for equal or regressing timestamps. Do not interpret SCNs as wall time.

## Continuous operation and promotion

Drive checkpoint capture from the verified applied prefix. Serialize capture
with replay publication until the checkpoint state is frozen. Reuse the same
physical coverage check, KV transaction for checkpoint pages and decision
dependencies, and durable acknowledgment as the writable driver. Advance
recycling only after publication, bounded by required redo and every active
WAL lease. A failed checkpoint leaves its predecessor recoverable. Bound
queues and pending redo. Under pressure pause ingestion, report lag and
reseed if retention expires. Local maintenance may write KV and SSTables.
It must never append primary row transactions.

Admit SQL against the recovered reader. Use `ReadTransaction` for passive
transactions so reads allocate no writer IDs. Refresh read-committed views
only at statement boundaries. Pin repeatable-read snapshots through transaction
end. Enforce read-only access at the storage interface as well as SQL, including
DDL, sequence allocation, locks that require writes, temporary cleanup,
unlogged reset and catalog bootstrap. Validate authentication and catalog
without mutation. Keep caches aligned with replayed catalog versions. Compaction
must honor live snapshots. Expose durable, applied and readable progress,
checkpoint age, retained bytes and any stop reason separately.

For a planned handoff, execute these steps in order.

1. The old writer closes transaction admission, drains transactions, ID
   reservations and pending effects, fences local append and waits for its
   accepted tail. Persist the fenced intent and exact final history boundary
   before acknowledging the handoff. A crash before acknowledgment grants
   no authority to the follower.
2. The follower closes admission and drains existing sessions for the first
   implementation. Verify the old writer's durable fence and match its final
   boundary. Stop imports, finish all records and effects, and seal against
   the verified local durable end. Reject a stale generation or missing group.
3. Persist promotion intent, allocate a new history with the old cut as
   parent and restore ID reservations. Persist the writable decision before
   enabling local append. Transfer the reader through `Recovery::promote`,
   complete writer-only startup work and open admission last.
4. On interruption, reopen with admission closed. Revalidate the same durable
   decision and generation. If ownership is uncertain, stay fenced. Never
   allow an old source to reconnect and append to the new history.

Loss of a connection cannot establish exclusive ownership. Unplanned failover
requires verified external isolation of the old primary and explicit acceptance
of possible loss beyond the surviving durable prefix. Without that evidence
the instance remains read-only. Automatic failover needs a separate authority
design. The first release can require reseeding a former primary.

## First implementation checks

Start by preserving the production startup path and recording its behavior
in `rust/engine/tests/lifecycle.rs` and the PostgreSQL server harness in
`tests/recovery/native_server.py`. Exercise cross-tablet commits, DDL publication,
checkpoint-before-create, retired roots, ID leases and repeated recovery.
Then factor startup into open, replay and finish with the normal writable
caller still in place. Run the same checks and the skipped-replay negative case
before introducing a second caller. The first independent restore must cover
a pending physical transaction that later commits, a rollback to a savepoint,
a concurrent DDL and a new write after two restarts.
