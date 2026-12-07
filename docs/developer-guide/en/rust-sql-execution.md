# Rust SQL execution boundaries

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
    src/native_transaction.rs            mod, SQL statement adapter
  physical-plan/                         crate, physical selection and projection
  sql-executor/                          crate, physical expression execution
  table-access/                          crate, transactions and table access
    src/physical.rs                      mod, row images, key ranges and scan requests
  storage-io/, file-io/, wal/            crates, physical storage services
```

Bound query and predicate types are the logical representation. Access selection currently runs in native_query. Future logical rewrites belong upstream of physical lowering. The executor imports physical-plan and sql-scalar. Table-access uses shared SQL type descriptors without bringing in parsing, binding or execution. This is a Rust library dependency boundary. Linking a complete engine still requires native C++ services.

## Workspace inventory

Direct in-tree runtime edges below are taken from Cargo path declarations and explicit Rust labels in each package BUILD file. The Bazel column includes labels appearing in conditional rules or supporting targets. CXX bridge generation and platform configuration are composed separately in rust/modules.bzl.

| Crate | Local Cargo paths | Bazel rust package references |
|---|---|---|
| compression | — | — |
| config | kv, local | kv, local |
| crypto | — | — |
| file-io | — | storage-io |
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
| storage-io | file-io, local | file-io, local, storage-io |
| table-access | json, sql-decimal, sql-types | json, sql-decimal, sql-types |
| tmp-file | file-io | file-io |
| uuid-generator | — | — |
| vector-kernels | — | — |
| wal | file-io | file-io |
| xml-parser | — | — |
