# Atomic space publication for the Rust storage engines

Design proposal against `506fd79a9`. This document changes no on-disk
format or runtime behavior. The target is fresh deployments of the main
and metadata KV engines. Both retain 4 KiB allocation units and the
64 KiB normal macroblock size.

## One durable decision per replacement

A bit set in the durable allocation map means the page cannot be reused.
The page belongs to a current object, a retired extent awaiting collection,
or the file header. A reader can still use retired pages.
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

Keep allocation records in a reserved metadata key family. The main database
uses [KVStore](../../../rust/storage/kv/src/metadata.rs). KV opens its own
[file-backed metadata store](../../../rust/storage/storage-metadata/src/file.rs)
whose manifest selects a durable records prefix. Neither backend needs an
additional allocator WAL or recursively opens the same storage instance.
Keep metadata I/O out of allocator critical sections. The dependency order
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
   records together. Leave retired bits set. After durable success, install
   the new views and invalidate or replace affected cached pages before
   releasing reservations and admitting readers of the new sequence.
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

Pin the current file sequence while holding the same state read lock
used to select the view. Register only active readers. A newly opened
reader of an unchanged tablet takes the current file sequence. Use one
shared guard per pinned operation across cursors, merge inputs, delayed
values and outstanding physical I/O. A canceled request releases its
guard only after the device operation has retired. The existing
[scan streams](../../../rust/storage/tablet-storage/src/disk_rows.rs)
can outlive a tablet view through an independent SSTable Arc. Remove
unguarded escape paths before removing physical block holds.

A retirement at sequence E is eligible when every active guard has
sequence at least E and no recoverable durable root can reach the extent.
The file-wide minimum conservatively delays unrelated tablets during
long reads. A persisted backup or restore point selecting old physical
roots would need a durable pin. Current logical snapshots still use the
MVCC history floor. Tablet deletion retains its existing checkpoint and
snapshot gates in [history](../../../rust/storage/tablet-storage/src/history.rs).
Do not use transaction SCNs to order file publications.

A live extent must have one owner in the selected manifests. A transfer
moves it from a removed input to exactly one replacement. Enforce this
by construction with ownership records from the expected inputs. Reject
overlap, duplicate transfers, stale generations and reuse from an older
view. The [fork path](../../../rust/storage/tablet-storage/src/fork.rs)
continues to copy rows. Arbitrary sharing among multiple current owners
would require a different accounting scheme.

### Large operations and capacity

Each 4 KiB bitmap covers 128 MiB. A 1 MiB cache holds 256 such
values. Summaries guide placement. The bitmap and transient reservations
authorize allocation. Never allocate beyond the actual file length.
One metadata transaction handles the entire publication including
large replacements. Bitmap pages and bounded retirement records are
separate values within that transaction. The backend owns redo batching
and recovery. Measure peak memory and publication latency for fragmented
replacements and FileStore compaction.

Grow and sync the physical file before exposing capacity in metadata.
To shrink, exclude new reservations from the suffix, verify that it has
no occupied pages or outstanding I/O, durably lower the usable limit,
then truncate. An extra physical suffix is unavailable until readmitted.
A physical file shorter than the committed limit is an error.

## Crash and recovery checks

| Interruption | Durable result |
| --- | --- |
| While writing ordinary unselected objects | Old manifest, new bytes may be overwritten |
| After selection before swapping RAM views | New manifest, new blocks occupied and retired blocks still protected |
| Before releasing a retirement batch | Bits set, batch still pending |
| After releasing a batch before updating RAM | Bits clear, batch consumed, later reuse protected from duplicate cleanup |
| While acknowledging a commit | Fence and reopen, accept only the complete state selected by the backend |

Open KV's metadata first, then KV, then the main metadata snapshot.
Read each file's capacity, sequence, generation and summaries from its
selected state. Stream outstanding work in bounded batches. Recover
upper indexes and defer data and leaf verification to reads, with a
separate full scrub for latent corruption. Invalid allocation metadata
must fail closed. Never rebuild an empty map on a missing or corrupt
record. This changes when latent data corruption is detected and requires
explicit validation before switching startup.

## Implementation and verification order

1. Generate ownership changes while retaining existing block holds.
   Check transfers and retirements against full reachability after every
   publication in tests, including mixed old and new physical generations.
2. Persist shadow allocation metadata through both backends. Exercise
   shared bitmap pages, group publication, unknown
   commits, cleanup retries, file capacity changes and out-of-space errors.
   Compare each recovered bitmap with a full offline reachability walk.
3. Propagate guards through every reader and I/O lifetime. Test stalled
   readers spanning multiple replacements, concurrent compaction, old
   transaction snapshots and delayed completions after cancellation.
4. Switch allocation and recovery together, remove the resident per-block
   owner map and fragment lists, and validate no eager data reads at open.
   Measure peak RSS, metadata write amplification, KV compaction, long
   reader backlog and restart time for both engines.

### Design review log

Inspected manifest selection, failure fencing, independent cursor ownership,
fork, tablet removal and both metadata backends at `506fd79a9`. A temporary
state explorer checked 11,183 states and 43,440 transitions with four data
blocks, up to four replacements and two reader pins. It detected split
publication, protecting only the immediately previous view, and freeing
without consuming the retirement record. The model covers ordinary
publication, crash and retry. It excludes file growth, actual
I/O, multiple concurrent publishers and backend failures inside a commit.
This is design evidence only. Production implementation and crash tests
remain outstanding.
