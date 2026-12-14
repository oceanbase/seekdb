# Rust server release size

Use [`release-small`](build-and-run.md#build-a-smaller-executable) when executable
size matters enough to trade some query speed for it. The profile combines
`opt-level = "z"` with fat LTO and retains the debug information needed by
`package/package.py binary`. The default release profile still targets speed.

## Stripped file size

These measurements used server sources at `67294c835`, the locked dependencies,
Rust 1.100.0, LLVM 23.1.5, GCC 10.2.1 and GNU strip 2.35 on Linux x86-64.
The baseline uses optimization level 3, ThinLTO, one codegen unit, debug
information and abort on panic. Every row starts from that baseline. Savings
are relative to the same 8,155,920 bytes and overlap across rows.

| Change | Bytes after strip | Saved | Trade-off |
| --- | ---: | ---: | --- |
| Default release | 8,155,920 | — | Reference build |
| Disable debug information | 8,134,032 | 0.27% | Loses source-level diagnostics in the symbol archive |
| LLD `--icf=all` | 7,960,144 | 2.40% | Different functions may share an address |
| Optimize only `zstd-sys` for size with `s` | 7,846,688 | 3.79% | May slow compression and decompression |
| Optimization level 2 | 7,828,960 | 4.01% | Less aggressive speed optimization |
| Optimize non-workspace dependencies with `s` | 7,651,344 | 6.19% | May affect compression, protocol and other dependency code |
| Fat LTO | 7,501,624 | 8.02% | More work and memory in the final optimization step |
| Fat LTO with LLD `--icf=all` | 7,353,976 | 9.83% | Saves another 147,648 bytes but can merge function addresses |
| Optimization level `s` | 6,376,368 | 21.82% | Favors smaller code over inlining for speed |
| Optimization level `z` | 6,351,632 | 22.12% | Also disables loop vectorization |
| `s` with fat LTO | 5,672,216 | 30.45% | 28.5% higher scan latency in the local workload |
| `z` with fat LTO (`release-small`) | 5,391,464 | 33.90% | 37.5% higher scan latency in the local workload |
| `release-small` with LLD `--icf=all` | 5,271,592 | 35.36% | Function addresses can coincide |
| `release-small` with LLD `--icf=all -O2` | 5,271,528 | 35.37% | Requires a compatible linker for a further 64 bytes |

Turning off debug information reduced the original file from 120,356,104
to 9,202,096 bytes. Only 21,888 bytes of that difference survived stripping.
Most of the savings in `release-small` came from the machine code itself.
The `.text` section fell from 6,538,905 to 3,883,113 bytes.

With the same two section removals, GNU `strip --strip-all` gave exactly the
same bytes as `--strip-unneeded`. Removing `.comment` and `.gnu.build.attributes`
as well saved just 424 bytes and discarded build metadata.

The linker already discarded unused sections. Replaying the same link inputs
reproduced the stripped files byte for byte. LLD's `--icf=safe` saved nothing.
Its `-O2` saved 72 bytes on the baseline and 64 bytes on top of the smallest
ICF build. Aggressive folding can also make profiling and symbolication
ambiguous, so the profile leaves both linker options out.

Fat LTO also raised the maximum resident set size reported by GNU time for
the `z` build from 1.41 to 2.44 GiB. This measures the largest individual
process. Parallel builds and cache reuse preclude a direct build-time comparison.

Two other experiments had limitations.

- Adding `-Cforce-unwind-tables=no` to the `z` build saved 4,352 bytes.
  Most unwind information remained. Removing more of it can hinder stack traces.
- Packing relative relocations with `-Wl,-z,pack-relative-relocs` saved 221,008
  bytes in a separate comparison using LLVM strip 18.1.8 on both files.
  GNU strip 2.35 rejected `.relr.dyn` and glibc 2.32 could not start the
  executable because it lacked `GLIBC_ABI_DT_RELR`.

## Query latency and validation

One psycopg 3.2.10 connection used loopback, autocommit and no automatic
preparation. Each run started a fresh server on an Intel Xeon Platinum 8369B
host with the client and server pinned to separate logical CPUs. The table
held 1,024 rows with `id BIGINT PRIMARY KEY` and unindexed `amount BIGINT`
equal to twice the ID. Queries selected `amount` by equality on one of those
columns. Each query returned one verified row.

Each run warmed up with 200 point lookups before timing 1,000 lookups,
then warmed up with 20 scans before timing 100 scans. The table shows the median of 22 per-run means
in microseconds per query, including the client round trip. Eleven builds
rotated through all positions twice, reversing the order for the second pass.

| Build | Primary key | Unindexed column |
| --- | ---: | ---: |
| Default release | 45.7 | 566.0 |
| Only `zstd-sys` at `s` | 44.2 | 576.9 |
| Non-workspace dependencies at `s` | 45.8 | 556.8 |
| Optimization level 2 | 44.6 | 550.5 |
| Fat LTO | 45.1 | 545.5 |
| `s` | 50.1 | 825.3 |
| `z` | 56.6 | 947.7 |
| `s` with fat LTO | 45.1 | 727.2 |
| `release-small` | 51.8 | 778.5 |
| Default release with LLD `--icf=all` | 45.5 | 552.1 |
| `release-small` with LLD `--icf=all -O2` | 50.3 | 778.7 |

The shared host was noisy. Baseline scan means ranged from 501 to 1,342 µs
and `release-small` from 729 to 948 µs. Treat small differences as inconclusive.
This workload does not measure compression speed or concurrent throughput.

All builds in the size table passed [the native server integration test](../../../tests/recovery/native_server.py),
including concurrent transactions, WAL recycling, forced termination and
recovery. The two packaged executables passed it too. After packaging added
`.gnu_debuglink`, the default and small executables measured 8,156,016 and
5,391,568 bytes respectively. Packaging produced a separate debug archive
for each build.

## Keeping optimization level 3

The follow-up compared ThinLTO, fat LTO and fat LTO with LLD identical
code folding (ICF) at the default optimization level. The extra savings from
ICF included 127,744 bytes of machine code and 19,912 bytes of unwind tables.
The server used four logical CPUs and the clients used a separate set of four.
These runs used a different CPU allocation and sample size from the table above.

Each run used a new instance with the same 1,024 rows. After warm-up, a
single connection performed 4,000 primary-key reads, 400 unindexed reads and
624 single-row updates in autocommit mode. Four client processes then each
committed 136 transactions of eight updates on disjoint keys. The client
checked every read and update count and verified all rows after restarting
the server. The concurrent result counts committed transactions per second.

All three builds passed the recovery suite. The benchmark ran 36 rounds,
using each of the six build orders six times. The table shows the median
and range of the per-run averages. The last column compares fat LTO with
ICF to ThinLTO, with a 95% percentile interval from 10,000 bootstrap
resamples of whole rounds.

| Metric | ThinLTO | Fat LTO | Fat LTO with ICF | Change vs. ThinLTO |
| --- | ---: | ---: | ---: | ---: |
| Point read, µs | 62.9 (53.6–136.4) | 60.0 (52.7–98.4) | 59.4 (52.6–111.7) | −5.5% (−10.5% to +2.6%) |
| Scan, µs | 595.3 (512.2–1193.2) | 600.5 (503.1–1039.7) | 576.7 (507.3–922.4) | −3.1% (−11.4% to +3.3%) |
| Autocommit update, µs | 149.6 (119.4–314.4) | 143.7 (115.7–995.6) | 139.3 (113.0–408.2) | −6.8% (−16.5% to +7.3%) |
| Four writers, transactions/s | 3134 (545–3907) | 3209 (1113–4067) | 3413 (635–4011) | +8.9% (−3.2% to +14.3%) |

All four intervals include zero. The 9.83% reduction in file size was
reproducible, but the shared host left enough variation to mask small
regressions. Separate CPU and I/O probes showed that the client used
more CPU than the server during point reads, while scans used mostly
server CPU. The results cover warm local reads and updates on disjoint
keys. They do not establish equivalent performance on other workloads.

## Reproduce the measurements

Run `./build.py init` first. This example keeps the original files intact and
measures each executable before the packager adds its debug link.

```bash
for profile in release release-small; do
  cargo build --locked --profile "$profile" -p server --bin seekdb
  binary="target/$profile/seekdb"
  strip --strip-unneeded --remove-section=.gnu_debugdata --remove-section=.debug_gdb_scripts \
    -o "$binary.stripped" "$binary"
  wc -c "$binary.stripped"
done
```

To change just one setting, use `CARGO_PROFILE_RELEASE_OPT_LEVEL`,
`CARGO_PROFILE_RELEASE_LTO` or `CARGO_PROFILE_RELEASE_DEBUG` on a regular
`cargo build --locked --release -p server`. For a single dependency, append
`--config 'profile.release.package.zstd-sys.opt-level="s"'`. For all
non-workspace dependencies, use `--config 'profile.release.package."*".opt-level="s"'`.
The following Linux experiment passes flags only to the final link.
Use a separate target directory to keep the original binaries.

```bash
CARGO_PROFILE_RELEASE_LTO=fat \
  cargo rustc --locked --release -p server --bin seekdb --target-dir target/o3-icf \
  -- -C link-arg=-Wl,--icf=all
strip --strip-unneeded --remove-section=.gnu_debugdata --remove-section=.debug_gdb_scripts \
  -o target/o3-icf/release/seekdb.stripped target/o3-icf/release/seekdb
```

For the smallest measured variant, change the compiler optimization level
to `z` and also pass `-O2` to LLD.

```bash
CARGO_PROFILE_RELEASE_OPT_LEVEL=z CARGO_PROFILE_RELEASE_LTO=fat \
  cargo rustc --locked --release -p server --bin seekdb --target-dir target/icf \
  -- -C link-arg=-Wl,-O2,--icf=all
strip --strip-unneeded --remove-section=.gnu_debugdata --remove-section=.debug_gdb_scripts \
  -o target/icf/release/seekdb.stripped target/icf/release/seekdb
```
