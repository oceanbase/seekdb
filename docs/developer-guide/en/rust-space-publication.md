# Atomic space publication for the Rust storage engines

These formats target fresh deployments. Main and KV each
own one block file, a publication mutex and a separate allocation map.
They use 4 KiB allocation units and a normal macroblock size of 64 KiB.
The file header occupies page zero permanently. The allocator reserves it
outside the bitmap. The SSTable formats are STLEAF02 for inline data,
STROOT07 for small indexes and STTREE02 for paged indexes.

## One durable decision per replacement

A bit set in the durable allocation map means the page cannot be reused.
The page belongs to a current object or a retired extent awaiting collection. A reader can still use retired pages.
The single source of truth is the metadata transaction selecting the
SSTable manifest and its matching allocation changes.

Use [publish_group](../../../rust/storage/tablet-storage/src/sstable_manifest.rs)
as the commit boundary for flush, merge, backfill, installation, relocation
and removal. Keep the expected-manifest comparison, associated coverage
changes, transaction outcome handling and all-or-none group visibility.
Metadata-only updates must not change physical reachability.

| Owner | Responsibility |
| --- | --- |
| storage-io | File capacity, aligned extents, bounded bitmap cache, temporary reservations, generation checks and physical I/O lifetime |
| sstable | Produce new extents, transferred extents and retired extents for data, root, index leaves and overflow chains |
| tablet-storage | Select manifests, serialize space changes, pin views, execute retirement batches and coordinate startup |
| storage-metadata | Atomic read and write contract, including definite failure and uncertain commit |
| storage-engine | Invoke bounded work from the existing maintenance cycle and enforce startup ordering |

[Allocation records](../../../rust/storage/tablet-storage/src/sstable_manifest/allocation.rs)
use reserved key prefixes 12 for the header, 13 for summaries, 14 for
bitmaps and 15 for retirement batches. The main database
uses [KVStore](../../../rust/storage/kv/src/metadata.rs). KV opens its own
[file-backed metadata store](../../../rust/storage/storage-metadata/src/file.rs)
whose manifest selects a durable records prefix. Neither backend needs an
additional allocator WAL or recursively opens the same storage instance.
A cache miss drops the allocator lock before opening a metadata snapshot. The dependency order
is main publication, KV, then file metadata. A callback from a lower layer
must never acquire the main publication lock.

## Three operations

1. **Reserve and write.** Under the allocator lock, choose pages absent
   from both the committed bitmap and active reservations. A cache miss
   loads the bitmap outside the lock, then rechecks its revision and
   reservations. A reservation owns the ranges until publication or
   cancellation and physical I/O completion. Write immutable data, index
   leaves and root, then finish their durability barriers. Do not expose
   the new root yet.
2. **Publish.** Serialize against other publications and reclamation for
   this file. Validate expected manifests and reservation ownership.
   Read the latest committed bitmap pages in the transaction. Apply only
   this operation's new bits. Update free counts, generation high-water
   mark, physical publication sequence, manifests, coverage and retirement
   records together. Leave retired bits set. After durable success, replace
   cached pages and release reservations under the allocator lock. Then
   install the new views as a group under the state write lock.
   No other writer's provisional bits can enter this transaction.
3. **Reclaim.** A maintenance pass selects a bounded retirement batch
   whose old views are no longer readable. Recheck the retirement record
   under publication serialization. In one transaction clear only its
   bits, adjust free counts and remove the record or advance its progress.
   Only after success may the allocator offer those pages again. A retry
   must observe current progress before clearing any bits. Never punch a
   hole after making a page available to another writer.

A known abort leaves the old view intact. Release temporary ranges only
after unfinished writes retire. For an uncertain commit, fence allocation,
publication, reclamation and trimming, retain both possible views and
reopen from durable metadata. Never infer failure from a lost acknowledgment.

### Bounded checkpoint publication

[Checkpoint maintenance](../../../rust/storage/storage-engine/src/maintenance.rs)
walks the transaction engine's candidate tablets in ID order.
[Tablet storage](../../../rust/storage/tablet-storage/src/flush.rs) freezes
each tablet at its own applied WAL position and writes its immutable
blocks under its own publisher lock. The worker releases that lock before
preparing the next tablet. Each group covers up to 64 prepared tablets
and 4 MiB of newly encoded SSTables. The size is known after the write,
so one more prepared tablet can be live while the previous group commits.
An oversized tablet is published alone. The final group never waits for
more work.

[Publication](../../../rust/storage/tablet-storage/src/publication.rs)
acquires each affected lock shard once in shard order. It compares the
pinned input view with the current generation because a coverage-only
update can leave all SSTable addresses unchanged. A stale tablet is
retried separately after releasing the locks. One metadata transaction
selects the remaining manifests, individual coverage records and combined
allocation changes. Each touched bitmap shard is written once per group.
Cached root installation precedes resident eviction, which has its own
per-tablet maintenance budget. The engine publishes the transaction
checkpoint after this pass. An earlier group remains durable if a later
group fails.

### Example with two generations of old readers

| File sequence | Selected data blocks | Allocation bits set | Retirement queue |
| --- | --- | --- | --- |
| 10 | M1 M2 M3 | M1 M2 M3 | Empty |
| 11 | M1 M4 M3 | M1 M2 M3 M4 | M2 at 11 |
| 12 | M5 M4 M3 | M1 M2 M3 M4 M5 | M2 at 11, M1 at 12 |

The example omits index and root pages for clarity. A reader pinned at
10 blocks both retirements, even if the last reader at 11 has finished.
Once 10 exits, a remaining reader at 11 permits M2 to be freed and still
protects M1. Readers entering at 12 require neither retired block.

### Read lifetime and ownership rules

A view read clones the selected Arc under the state read lock. Scans
that outlive that view hold their own Arc to the SSTable. Deferred values
are decoded before the cursor gives up its table. The publication mutex
serializes writers, paired metadata snapshots and bitmap cache fills.
Plain view pins do not take that mutex. A writer swaps the whole group
under the state write lock after durable commit. It drops displaced views
outside that lock.

The implementation registers guards at removal. An SSTable about to be
removed gets one lifetime token. The publisher queues a weak reference
with the removal sequence, including for inputs that transfer data to
their successors. Until the last strong reference goes away the reader
can still use the table. The oldest live removal at E prevents reclaiming
batches at E or later. Unchanged tables require no registration. I/O
regions hold independent leases until their final completion. Reclamation
checks those leases before clearing any page. Managed files require an
object owner for I/O. A bare address cannot open an independent region.

This rule can delay unrelated later retirements within the file.
Transaction SCNs continue to govern logical version retention. Tablet
deletion retains the checkpoint and snapshot gates in
[history](../../../rust/storage/tablet-storage/src/history.rs). Adding
durable backups selecting old physical roots would require a durable pin.

A live extent must have one owner in the selected manifests. A transfer
moves it from a removed input to exactly one replacement. Enforce this
by construction with ownership records from the expected inputs. Reject
overlap, duplicate transfers, stale generations and reuse from an older
view. The [fork path](../../../rust/storage/tablet-storage/src/fork.rs)
continues to copy rows. Arbitrary sharing among multiple current owners
would require a different accounting scheme.

### Point reads before the directory is cached

The fresh `BLKOBJ03` fragment has a 48-byte header and a 12-byte trailer.
The trailer stores three little-endian 32-bit fields for the whole-fragment
CRC32C, the suffix length and the suffix CRC32C. The suffix checksum covers
the expected block ID (including generation), logical fragment length and
suffix bytes. Relocation verifies the source and recalculates this checksum
for the destination. Reusing a block in place preserves its identity.

For a single-fragment macroblock, the suffix is the `STMACRO2` child index
and footer. Each index entry gives the end key, byte offset, length and
CRC32C of the stored child, before decompression. On a directory miss,
[storage-io](../../../rust/storage/storage-io/src/block_object.rs) reads
the final page, bounds the length and fetches any missing prefix. Only a
verified suffix enters the [directory](../../../rust/storage/sstable/src/directory.rs).
The shared parser checks key order, contiguous child ranges and the exact
end of the data area. A lookup confined to one child verifies its stored
bytes before decoding. An exhausted cache still allows a one-off lookup.

The reader keeps the same object hold throughout. A checksum error aborts
the read. A successful narrow read says nothing about unvisited children.
Scrub, full scans, inline tables, chained macroblocks, single-page objects
and ranges spanning children retain whole reads. A directory miss can
increase the number of sequential read requests even as it reduces bytes.

### Large operations and capacity

Each 4 KiB bitmap covers 128 MiB. A 1 MiB cache holds 256 such
values. Summaries guide placement. The bitmap and transient reservations
authorize allocation. Never allocate beyond the actual file length.
One metadata transaction handles the entire publication including
large replacements. Bitmap pages and bounded retirement records are
separate values within that transaction. The backend owns redo batching
and recovery. Measure peak memory and publication latency for fragmented
replacements and FileStore compaction.

[Allocation](../../../rust/storage/storage-io/src/bitmap.rs) intersects
durable free runs with temporary reservations. Each extent fits in one
shard. A chain or SSTable can span arbitrarily many shards within file and
format limits. Searching resumes at the cache miss and rechecks the map
version after loading. File growth is synchronized before use. The highest
occupied page across checked summaries defines the minimum physical length.
A shorter file fails to open. A longer file supplies unused capacity.
Truncation under the allocator lock excludes reservations and keeps at
least the committed high point, rounded up to a block boundary.

Space maintenance checks up to 1,024 tablets and relocates at most one
SSTable per pass. The per-table end includes root, data, index and
overflow objects. Only a selected candidate needs a lower index walk.
The regular maintenance cycle also processes a retirement batch before
history work to keep a large merge from repeatedly consuming its budget.
The queue uses monotonically increasing record IDs and at most 240
ranges per record. One transaction can drain multiple complete records
until it has collected at least 240 ranges or reaches a blocker.

## Crash and recovery checks

| Interruption | Durable result |
| --- | --- |
| While writing ordinary unselected objects | Old manifest, new bytes may be overwritten |
| After selection before swapping RAM views | New manifest, new blocks occupied and retired blocks still protected |
| Before releasing a retirement batch | Bits set, batch still pending |
| After releasing a batch before updating RAM | Bits clear, batch consumed, later reuse protected from duplicate cleanup |
| While acknowledging a commit | Fence and reopen, accept only the complete state selected by the backend |

Open file metadata, KV and then the main metadata snapshot. Check the
header, summary digest, bitmap keys and retirement sequence. Validate
bitmap contents against the summary on a cache miss or an edit. Missing
keys fail startup. Damaged payloads fail on use. Read the selected roots,
including inline rows, and defer leaf, overflow and data verification.
An explicit `TabletStore::scrub()` walks every selected object and compares
live and retired coverage to the bitmap and summaries. Run it offline.
It serializes publications and builds temporary verification bitmaps.

## Delivery and verification log

| Stage | Action and reason | Verification |
| --- | --- | --- |
| M10, 6322a1834 | Separate the publication mutex and view lock to keep metadata sync off the plain read path. | Pin a view while a metadata writer is stopped. |
| M11, b0c996ca1 | Bound the committed bitmap cache and keep only reservations in the slot map. | Compare placement and summaries with a page oracle. |
| M12, 30d3d4830 and e3d72d808 | Account for roots, leaves, overflow, new extents and exact transfers in the manifest commit. | Concurrent reservations in one shard, two-shard abort and commit, stale group rejection. |
| M13, e3d72d808 | Queue durable retirement records and guard old SSTables and I/O. | A detached cursor reads 9,000 rows after a merge transfers its macros and the successor is removed. |
| M14, 30d3d4830 and e3d72d808 | Persist upper bounds and defer lower reads to reduce startup work. | Read a damaged data block after a successful open, detect damage by scrub, reject a missing bitmap key. |
| M15, e4e160822 | Cache the full physical end and batch cleanup to limit maintenance work. | Relocate inline and overflow rows while a pinned reader delays truncation. |
| M16, 8f048672d | Pair cache fills with publication, fence borrowed files after an unknown result and avoid reading a single-fragment root twice. | Exercise five process exits and a lost commit acknowledgement, stale cache fill and delayed region release. |

The five exit points cover copy, durable selection before RAM installation,
installed publication, committed cleanup before RAM installation and
truncation. Each case reopens twice, checks the selected value and root
placement, allocates space and scrubs. The unknown-result test drops a
successful transaction acknowledgement and checks fencing and recovery.
An isolated mutation reversing reader eligibility failed the detached
cursor test at its first premature release.

### Measurements

A Linux release probe with 64 KiB blocks and 512-byte pseudorandom
values counted live heap requests above an opened-file baseline before
point lookups. It supplied verified shard summaries directly from
the writer's physical IDs. These figures cover the new summaries and
recovered SSTable, excluding the harness, persistent metadata backend,
allocator rounding and warmed caches. The earlier paged numbers are from
the [metadata report](rust-row-storage-roadmap.md).

| Rows | Key bytes | Macros | Prior bytes per macro | Reopened heap bytes | New bytes per macro |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 131,072 | 8 | 1,102 | 102 | 2,096 | 1.90 |
| 524,288 | 8 | 4,406 | 102 | 6,672 | 1.51 |
| 131,072 | 128 | 1,192 | 98 | 4,065 | 3.41 |

Each case ran four rounds of 4,096 checked point reads followed by scrub.
Writing the 4,406-macro table still took 450,164 live heap bytes before
publication. Writers, large transaction deltas, newly written spanning
objects, active readers and a full scrub all have additional costs.
A file-wide bitmap cache of 1 MiB does not cap total process memory.

A second probe created one million tablet IDs, wrote one eight-byte
value at a one-byte key per populated tablet, checkpointed, reopened
in another process and verified every ID and value. A subsequent open
with the final code repeated those checks and scrubbed the main store.

| Populated | Checkpoint s | First open s | First verification peak MiB | Repeat open s | Repeat peak MiB | Scrub s | Main SSTable file MiB |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 10,000 | 11.24 | 36.55 | 993.0 | 8.83 | 1,005.3 | 0.13 | 64.13 |
| 1,000,000 | 677.39 | 46.81 | 1,948.2 | 43.02 | 1,273.5 | 6.39 | 3,936.13 |

These are individual shared-host measurements. The fully populated
writer used the first integrated implementation before the search and
maintenance refinements. The first verifiers included the single-root
read optimization. The repeat verifier used the implementation through
`8f048672d`, including the cache-fill ordering and fencing changes.
Peak RSS includes the verification program and expected IDs. File size
excludes KV and WAL. Background work, OS cache state and simultaneous
builds varied. A separate 10,000-value run checkpointed in 7.89 seconds
and opened in 7.71 seconds. The earlier M9 million-value checkpoint
took 346.19 seconds.

A follow-up release probe compared the per-tablet publisher at
`7a73e440d` with bounded publication. It populated 12,000 tablets
with the same one-key workload, timed the explicit checkpoint and
verified every value in a new process. The table gives medians of
three rounds in rotated order. WAL bytes count aligned segment writes
during the checkpoint, including KV maintenance. Peak RSS covers the
writer process from startup through checkpoint.

| Tablets per group | Checkpoint s | Bitmap writes | Aligned WAL MiB | Peak RSS MiB |
| ---: | ---: | ---: | ---: | ---: |
| 1 (original) | 4.690 | 12,000 | 104.45 | 39.16 |
| 16 | 1.776 | 750 | 11.16 | 40.10 |
| 32 | 1.308 | 375 | 8.03 | 37.19 |
| 64 | 1.181 | 188 | 6.50 | 44.35 |
| 128 | 1.208 | 94 | 6.10 | 44.41 |
| 256 | 1.198 | 47 | 5.71 | 44.56 |

The selected limit of 64 was the smallest group on the observed timing
plateau. The 4 MiB limit bounds large groups independently. These figures
measure metadata batching with individual SSTable durability barriers
still in place. Different workload sizes can trigger different KV
maintenance schedules.

With a limit of 64, a separate instrumented run checkpointed 1,000,000
nonempty tablets in 280.09 seconds. The 15,625 groups updated 15,655
bitmap shards in total, counting repeated updates across groups. The
writer peaked at 2.35 GiB RSS. A new process opened the database in
47.35 seconds, then verified all 1,000,000 values. This run had no
matched million-tablet baseline. The final uninstrumented build repeated
the 12,000-tablet test three times with a median of 1.212 seconds and
passed all three reopen checks.

A separate KV run committed 32,768 distinct keys with 512-byte values
using 32 writers in 0.698 seconds. Median and p99 commit-loop times were
575 and 2,456 microseconds. Reopening and scanning checked every pair.
This short run cannot establish sustained compaction throughput.

### Regression status

The local 13-package Cargo suite passed 641 tests with 16 ignored,
excluding a repeated child-process invocation. The release server passed
`tests/recovery/native_server.py` over the PostgreSQL protocol. That
covered SIGKILL during a transaction, streamed values, DDL, index
lifecycle, concurrent writes, savepoints, WAL recycling and shutdown.
The same SQL results and visibility rules apply. Downstream
`seekdb_test` is pending. Local process exits do not simulate power loss,
and no full-device or terabyte-scale fragmented publication was measured.
