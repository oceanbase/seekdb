# SSTable allocation and range read experiment

The Linux probes through `dd5779621` live in the [sstable test module](../../../rust/storage/sstable/src/layout_probe/mod.rs).
The measurements below predate the [M4 through M9 production changes](rust-row-storage-roadmap.md).
Use the original revision to reproduce the two-block baseline. The current
native probe counts allocated extents including inline roots.

## A. Independently verified reads

The [read probe](../../../rust/storage/sstable/src/layout_probe/reads.rs) writes 32,768
ordered keys with deterministic 512-byte pseudorandom values through the native
row writer and default codecs. It closes the file, recovers the real SSTable,
then builds an extra in-memory directory from verified macroblocks. Each entry
stores the end key, block identity, byte range and CRC32C of one stored child.
It validates the assumed physical header offset against the full object.
The experiment charges the child lookup and CRC to each range read. It excludes
directory construction from point latency. Corrupting a byte makes both the
selected child and full-object check fail. A neighboring child still reads.

The sides alternated for five rounds on the same local Linux ext4 volume with
buffered IO. Each round used identical random keys for 512 warm requests and
32 cold requests per side. Every returned value was checked. The cold loop
used POSIX_FADV_DONTNEED on the test file before each timer, and all 960 cold
reads increased process read_bytes. Device caches remained uncontrolled.
Latencies are medians of round p50 values with the range across rounds. Each
request reads one candidate macroblock or its selected child. This excludes
SQL, MVCC, network, WAL and the cost of seeking other SSTables.

| Block | Read | Warm µs | Cold µs | Cold requested KiB/point | Cold device KiB/point |
| --- | --- | ---: | ---: | ---: | ---: |
| 64 KiB | Whole | 35.46 (31.19–36.43) | 236 (204–265) | 64 | 64 |
| 64 KiB | Child | 7.45 (6.40–8.27) | 119 (96–156) | 7.50 | 7.50 |
| 256 KiB | Whole | 111.48 (103.93–135.59) | 743 (701–900) | 256 | 384 |
| 256 KiB | Child | 6.61 (5.93–7.61) | 132 (100–157) | 7.62 | 7.75 |
| 2 MiB | Whole | 1,258 (1,185–1,288) | 4,496 (4,204–4,599) | 2,048 | 2,176 |
| 2 MiB | Child | 6.46 (5.82–6.90) | 122 (120–159) | 7.62 | 7.62 |

The directory required 454,208 bytes for 4,682 children including vector
capacity and keys, excluding allocator overhead. Construction took 22–55 ms
including an extra verification read. The point advantage combines fewer bytes,
a cached child index and less macroblock parsing. A production design must
budget this memory and authenticate offsets and checksums on recovery.

Full scans returned and checked all rows. At 64 KiB the whole-block path
requested 17.25 MiB in 25.92 ms (24.86–50.62). Individual aligned child
reads requested 34.42 MiB in 29.33 ms (26.17–35.60). Adjacent reads overlap.
The timing ranges overlap at all three block sizes. Keep contiguous reads
for scans and restrict independent range reads to sparse access.

## B and C. One-row tables

The native engine control used a new instance, 100,000 tablets, one byte
of key and eight bytes of value each. An explicit checkpoint took 87.25 s.
A new process reopened in 41.32 s and checked every ID and value. The main
SSTable file alone allocated 12,500.07 MiB. The whole directory allocated
12,533.11 MiB. These are single-run control observations.

The [small-table prototype](../../../rust/storage/sstable/src/layout_probe/small.rs)
uses the actual BlockFile allocator, indexed macroblock and Flat cell codecs.
For B and C the entire one-row object fits one 4 KiB checksummed page.
B gives each page its own allocation. C appends from different tablets to
disjoint page offsets in the same allocation. Each live slice holds a clone
of the allocation guard. The experiment closes and reopens the file, rebuilds
guards by physical identity, and checks every key, version and value.
It uses a dedicated test manifest and excludes the real KV, WAL, pending
transactions, layouts, LOBs and larger objects. Consequently only space is
compared with the native engine control.

| 100,000 tablets | Backing blocks | Live block capacity MiB | Allocated data file MiB |
| --- | ---: | ---: | ---: |
| Native, 64 KiB data and root | 200,000 | 12,500 | 12,500.07 |
| B, 64 KiB | 100,000 | 6,250 | 6,274.65 |
| C, 64 KiB | 6,250 | 390.625 | 416.13 |
| C, 256 KiB | 1,563 | 390.75 | 416.50 |
| C, 2 MiB | 196 | 392 | 420.00 |
| B, dedicated 4 KiB file | 100,000 | 390.625 | 416.01 |

File allocation includes capacity reserved by the allocator in 32 MiB growth
steps. The separate prototype manifest adds 24 bytes per entry and one 8-byte
checksum. For 256 tablets the three sizes were also exercised with the native
two-object writer, B and C in five rotated rounds. Each native sample occupied
512 live blocks, each B sample 256, and C used 16, 4 and 1 respectively.
The 2 MiB native control for 100,000 tablets would need 390.625 GiB.
The host had 200 GiB free, so that population was only run with C at 2 MiB.

Five additional paired runs alternated execution order, with a fresh process
per layout and round. All ten runs verified 100,000 rows after reopening.

| Layout | Peak RSS MiB, median (range) | Fill and publish s | Reopen and verify ms |
| --- | ---: | ---: | ---: |
| B, 4 KiB | 27.10 (27.09–27.15) | 6.60 | 404 |
| C, 64 KiB | 11.75 (11.72–11.77) | 6.94 | 325 |

Times are medians and the ranges overlap between layouts for both phases.
Peak RSS covers the entire probe including transient collections and recovery
guards. B manages sixteen times as many physical blocks as C. The RSS gap
cannot be assigned solely to block metadata or extrapolated to server RSS.

## Retirement and recovery

Five rounds per configuration flushed four runs of 2,048 tablets, publishing
one directory per run. A simple merge read all four versions and rewrote
the newest for each key. The old reader could still read version 1 after
publication. Its old block became inaccessible when the reader dropped.
This tests direct ownership and copying. It does not model a long-running
MVCC compaction scheduler.

| Layout | Four flushes ms, median (range) | Merge ms | Live blocks after 75% deletion | Blocks after repack | Repack and publish ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| B, 4 KiB | 69.69 (63.60–70.38) | 48.59 | 512 | 512 | 0.26 |
| B, 64 KiB | 95.19 (88.53–137.10) | 63.53 | 512 | 512 | 0.25 |
| C, 64 KiB | 63.91 (61.19–74.07) | 41.56 | 128 | 32 | 5.62 |
| C, 256 KiB | 80.95 (61.35–117.71) | 47.97 | 32 | 8 | 7.23 |
| C, 2 MiB | 74.55 (69.86–86.53) | 42.92 | 4 | 1 | 5.66 |

Each layout issued 32.47 MiB of process writes for four flushes including
manifests, then 8.05 MiB for merge. That is 1.25 times the 32 MiB of input
pages before manifest traffic. Keeping one tablet in four strands 75% of
every shared block. Repacking writes another 2 MiB plus directory metadata
to make 6 MiB reusable. This does not shrink the file. B needs no survivor
copies. Recreated tablets received new identities and all values were checked
after reopen. A separate subprocess exited just before and just after replacing
the directory. Both outcomes survived two reopens with further allocations
before verification. This checks process interruption, not device power loss.

## Engineering decision and validation log

1. Compared the existing writer and allocator to establish the two-block
   minimum. Kept the experiment inside Linux test builds. No production
   format, scheduling, durability or defaults changed.
2. Ran the verified point and scan comparison and damaged one child to check
   the error boundary. Cached child metadata is a real resource cost.
3. Ran the tiny-table layouts and the native engine control. Compared two
   allocation granularities independently of packing. Followed with churn
   and crash checks to expose the cost of retaining and moving survivors.
4. Keep 64 KiB as the default while evaluating a bounded child index for
   point reads. A dedicated small-page allocation class is the simpler
   initial candidate if the measured allocator memory cost is acceptable.
   Shared blocks need a reclamation policy, concurrent slot reservation,
   durable references and a fragmentation budget before a production trial.
   Recheck both candidates with the main KV manifest and actual SQL workloads.
5. Cargo passed 231 tests across storage-io, sstable, tablet-storage,
   storage-engine and kv. Bazel's sstable_test and rust_dependency_check passed
   using the test profile. A build-only attempt used panic abort and could
   not link Rust tests. The Linux benchmarks were run explicitly in release.
   Downstream SQL and startup assertions remain unchanged because all probes
   compile only in tests. No external regression pipeline ran.

Run on a local Linux filesystem with at least 30 GiB free. The large-scale
native engine control used a separate load driver. The commands below cover
the checked-in probes. Run the two page filters in separate processes to
compare peak RSS. The `point` records report nanoseconds, byte counts and
the number of observed device reads. The remaining timed records use µs.

```sh
cargo test --offline --locked --release -p sstable --lib layout_probe \
  -- --include-ignored --nocapture --test-threads=1
cargo test --offline --locked -p storage-io -p sstable -p tablet-storage \
  -p storage-engine -p kv -- --test-threads=4
```
