# Rust SQL execution boundaries

The following inventory and replay record describe the historical baseline at `4a34a55a5`. See [the current workspace and production SELECT path](rust-sql-pipeline.md) for the migrated crate and module locations.

The native text query enters through sql-binding's native connection. Binding resolves authorized catalog identities, chooses an access path and lowers scalar expressions. The executor evaluates a physical projection against the statement's borrowed storage row. Engine transactions and statement savepoints live below this adapter in table-access. The SQL adapter owns session-specific validation and result encoding.

```
rust/                                    directory
  seekdb-rust/                           crate, server composition
  sql-parser/                            crate, syntax
  sql-types/, sql-decimal/               crates, shared type descriptors and decimals
  sql-scalar/                            crate, values and scalar programs
    src/row.rs                           mod, borrowed and owned rows
  sql-binding/                           crate, SQL orchestration
    src/catalog.rs, native_catalog.rs    mods, lookup contracts and authorized snapshots
    src/native_connection.rs             mod, session and command dispatch
    src/predicate.rs                     mod, bound predicates
    src/native_query.rs                  mod, access selection and physical lowering
    src/native_join.rs                   mod, bind indexed joins and adapt storage rows
    src/native_transaction.rs            mod, SQL statement adapter
  physical-plan/                         crate, physical selection and projection
  sql-executor/                          crate, batch operators and expression execution
    src/nested_loop.rs, gather.rs        mods, live probes and partition scheduling
  table-access/                          crate, transactions and table access
    src/physical.rs                      mod, row images, key ranges and scan requests
  storage-io/, file-io/, wal/            crates, physical storage services
```

Bound query and predicate types are the logical representation. Access selection currently runs in native_query. Future logical rewrites belong upstream of physical lowering. The executor imports physical-plan and sql-scalar. Table-access uses shared SQL type descriptors without bringing in parsing, binding or execution. This is a Rust library dependency boundary. Linking a complete engine still requires native C++ services.

## Workspace inventory

The columns list direct in-tree Cargo paths and Bazel Rust library dependencies. Third-party versions are resolved in Cargo.lock and imported by Bazel through rust_crates. Platform selections and proc macros remain in the package BUILD files. The separate workspace member bazel/prost-codegen is a build tool. CXX bridge generation and platform configuration are composed separately in rust/modules.bzl.

| Crate | Local Cargo paths | Bazel rust package references |
|---|---|---|
| compression | — | — |
| config | kv, local | kv, local |
| crypto | — | — |
| file-io | — | — |
| http-client | — | — |
| in-process | file-io | file-io |
| json | — | — |
| kv | file-io | file-io |
| local | file-io, kv | file-io, kv |
| logger | file-io | file-io |
| math | — | — |
| mvt | — | — |
| number-parser | — | — |
| path-utils | — | — |
| physical-plan | sql-scalar | sql-scalar |
| pl-runtime | sql-decimal, sql-parser, sql-scalar | sql-decimal, sql-parser, sql-scalar |
| regex-engine | — | — |
| rpc | — | — |
| seekdb-rust | compression, config, crypto, file-io, http-client, in-process, json, local, logger, math, mvt, number-parser, path-utils, pl-runtime, regex-engine, spatial-covering, sql-binding, sql-command, sql-nio, sql-parser, sql-scalar, standby-rpc, storage-io, table-access, tmp-file, uuid-generator, vector-kernels, wal, xml-parser | compression, config, crypto, file-io, http-client, in-process, json, local, logger, math, mvt, number-parser, path-utils, pl-runtime, regex-engine, spatial-covering, sql-binding, sql-command, sql-nio, sql-parser, sql-scalar, standby-rpc, storage-io, table-access, tmp-file, uuid-generator, vector-kernels, wal, xml-parser |
| spatial-covering | — | — |
| sql-binding | json, logger, physical-plan, sql-decimal, sql-executor, sql-parser, sql-scalar, sql-types, table-access | json, logger, physical-plan, sql-decimal, sql-executor, sql-parser, sql-scalar, sql-types, table-access |
| sql-command | config, sql-decimal, sql-parser, sql-types | config, sql-decimal, sql-parser, sql-types |
| sql-decimal | — | — |
| sql-executor | physical-plan, sql-scalar | physical-plan, sql-scalar |
| sql-nio | compression, config, sql-binding | compression, config, sql-binding |
| sql-parser | sql-types | sql-types |
| sql-scalar | sql-decimal, sql-types | sql-decimal, sql-types |
| sql-types | sql-decimal | sql-decimal |
| standby-rpc | rpc | rpc |
| storage-io | file-io, local | file-io, local |
| table-access | json, sql-decimal, sql-types | json, sql-decimal, sql-types |
| tmp-file | file-io | file-io |
| uuid-generator | — | — |
| vector-kernels | — | — |
| wal | file-io | file-io |
| xml-parser | — | — |

## Native text SELECT

Binding constructs a physical limit over a projection and its input. A serial scan evaluates the filter and projection while the storage row is borrowed. An equality lookup on a secondary index keeps its index cursor open and reads the corresponding base row under the same statement snapshot. For a two-table inner equijoin, the outer row owns its values while the inner probe retains its index cursor between pulls. The subset requires an ordinary local secondary index on the right-hand join key. Prepared primary-key reads retain their existing direct protocol adapter.

Every executing operator implements `BatchSource::next_batch(NonZeroUsize)`. A successful pull yields a nonempty vector bounded by the caller's request, or `None` at end of input. A filter can read several batches to find its first qualifying row. LIMIT caps demand at the remaining count and drops the input when the last row is delivered. The native text response accumulates encoded output under the existing byte budget before the protocol sends it.

For a full scan with `/*+ PARALLEL(2) */`, gather divides demand among two disjoint ranges of the signed primary key. The ranges meet between −1 and 0. Each worker opens its cursor on first demand, using the same copied statement snapshot, transaction ID, sequence and deadline. A worker produces owned rows for the receiving thread. Closing the gather signals cancellation and releases the request channels. The scope joins the workers before releasing the snapshot or finishing the statement. These are execution partitions within one tablet. This path supports ordinary tables with a single signed integer primary key.

## Verification log

| Action and purpose | Result |
|---|---|
| Read the foundation draft and trace `native_connection`, `native_query`, `native_transaction` and the CXX cursor before moving code. | The text query path used a visitor and collected all secondary index keys before reading the base rows. |
| Inspect Cargo path dependencies and Bazel package definitions, then run `cargo tree --offline -e normal -p table-access -p storage-io -p sql-executor`. | Storage and table transactions reach the shared decimal and type libraries. The executor's only direct dependencies are physical-plan and sql-scalar. |
| Build the lower layers with `cargo build --offline -p table-access -p storage-io`, then independently run `cargo build --offline -p sql-executor` and `cargo check --offline -p sql-binding`. | All succeeded. |
| Run the pre-change server at `205bad108` to establish supported SQL and cursor counts. | Point lookup returned one row. Index and base-table reads each returned the same 94 qualifying keys. Literal LIMIT, the explicit join and the parallel hint returned 1235. |
| Run `cargo test --offline -p sql-executor -p sql-binding --lib` on the new implementation. | 141 binding and 4 executor tests passed. The executor tests cover filtered demand, two cursor positions across batches, bounded parallel demand with resource release, and peer cancellation on error. |
| In isolated source copies, discard the live join probe after each batch and suppress the peer cancellation signal on error. | The join test detected premature EOF. The worker cancellation test detected a peer that failed to stop. |
| Build with `./build.py build seekdb` using default concurrency. Reuse the local matching LLVM prebuilt when the fresh worktree lacks LLVM. | An intermediate build overlapped source edits and picked up different executor interfaces. Rebuilt from the settled sources. |
| Replay mutable and persisted rows with the same client workload. | The intermediate parallel implementation returned engine error 4016. Replaced its datum-only bounds with owned storage rowkey ranges so the memtable and SSTable readers receive the required bounds. |

### Downstream regression decision

Request a `seekdb_test` pipeline skip for the Rust-native SQL path. At downstream revision `f3d7e8d2c0`, the scenarios in `singlejob/mysqltest/cases/vectorize/t/limit_vec.test`, `table_scan_das_limit_bug.test` and `index_merge_sql_qa/t/index_merge_join.test` exercise C++ vectorized execution, DAS limit pushdown and index-merge planning. Their expected SQL results still apply on those routes. The native replay checks the new execution entry point, which those jobs do not select. Downstream pipeline coverage and maintainer confirmation of this skip are pending.

### Final binary replay

Linux x86-64, RelWithDebInfo, default build concurrency. The immutable seekdb executable reported revision `20bf76f1c9314d06a7de2b2a035e4a854a5f8e96`. Its SHA-256 was `f6fb125133e250f4b7108158371639df4d3e5807eb5902d414ea1d89b346f9f5` before and after replay. Seed and probe used separate server starts. The replay uses the existing M11 server harness, signed primary keys −140 through 140 and an ordinary secondary index. GDB breakpoints counted actual engine cursor opens and advances.

| Formal SQL observation | Result |
|---|---|
| Primary-key hit | One row, one engine scan and one advance. The baseline needed two advances. |
| Literal LIMIT | LIMIT 0 opened no cursor. An indexed LIMIT 1 opened and advanced one index and one base cursor. An unrestricted lookup of the same key returned 94 rows. JOIN LIMIT 1 used three cursor advances. |
| Index nested-loop join | The exact multiset of 281 outer/inner key pairs matched the reference, including repeated probe keys, absent keys and NULL probes. Individual probes returned more than the 64-row pull size. |
| Two-range gather | All 281 keys matched exactly. The two worker threads made 141 and 142 advances including EOF. The equality predicate returned 94 keys and the late predicate returned the two highest keys. |
| Statement snapshot and cancellation | Both workers saw the transaction's inserts at −141 and 141. Neither insert remained after rollback. Disconnecting a client during a parallel scan stopped after one advance per worker. A subsequent point read succeeded. |
| Same-artifact control | All 16 native SQL checks passed. Existing M11 row-slots replay produced 12 byte-identical JSON lines against baseline and candidate. |

The execution evidence directory is `sql2-batch-acceptance` on the shared host. It contains the executable, `candidate.sh`, `replay.py`, the GDB breakpoint script, `final1/results.jsonl`, `final1/probe.log`, `final1/elf.sha256` and the M11 control outputs. Run `candidate.sh <new-output-directory-name>` there to repeat the checks on the current sql2 binary.

Bazel dependency queries confirmed the in-tree Rust library closure of sql-executor contains only physical-plan, sql-scalar, sql-types and sql-decimal besides the executor. The combined storage-io and table-access closure contains file-io, json, kv, local, sql-types and sql-decimal besides the two selected libraries.
