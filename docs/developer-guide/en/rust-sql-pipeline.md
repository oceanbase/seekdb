# Rust workspace and the native SELECT pipeline

This page records an earlier layout and replay of the native SELECT pipeline. In the table, the first column gives the crate location at `4a34a55a5` and the second gives its location at the time of that replay. See [the Rust SQL module layout](rust-sql-module-layout.md) for the current directory convention and Cargo dependency paths.

| Previous crate directory | Crate directory at replay | Cargo package | Direct production workspace dependencies |
|---|---|---|---|
| bazel/prost-codegen | `bazel/prost-codegen` | `prost-codegen` | — |
| extracted | `rust/catalog/metadata` | `catalog-metadata` | sql-types |
| rust/table-access | `rust/catalog/table-access` | `table-access` | catalog-metadata, json, sql-decimal, sql-types, table-scan, transactions |
| rust/compression | `rust/libraries/compression` | `compression` | — |
| rust/crypto | `rust/libraries/crypto` | `crypto` | — |
| rust/json | `rust/libraries/json` | `json` | — |
| rust/math | `rust/libraries/math` | `math` | — |
| rust/mvt | `rust/libraries/mvt` | `mvt` | — |
| rust/number-parser | `rust/libraries/number-parser` | `number-parser` | — |
| rust/regex-engine | `rust/libraries/regex-engine` | `regex-engine` | — |
| rust/spatial-covering | `rust/libraries/spatial-covering` | `spatial-covering` | — |
| rust/uuid-generator | `rust/libraries/uuid-generator` | `uuid-generator` | — |
| rust/vector-kernels | `rust/libraries/vector-kernels` | `vector-kernels` | — |
| rust/xml-parser | `rust/libraries/xml-parser` | `xml-parser` | — |
| rust/fulltext | `rust/retrieval/fulltext` | `fulltext` | fulltext-query |
| rust/fulltext-analysis | `rust/retrieval/fulltext-analysis` | `fulltext-analysis` | — |
| extracted from rust/sql-parser | `rust/retrieval/fulltext-query` | `fulltext-query` | — |
| rust/vector-engine | `rust/retrieval/vector-engine` | `vector-engine` | vector-kernels |
| rust/standby-rpc | `rust/replication/standby-rpc` | `standby-rpc` | rpc |
| rust/wal | `rust/replication/wal` | `wal` | file-io |
| rust/config | `rust/runtime/config` | `config` | kv, local |
| rust/http-client | `rust/runtime/http-client` | `http-client` | — |
| rust/local | `rust/runtime/local` | `local` | file-io, kv |
| rust/logger | `rust/runtime/logger` | `logger` | file-io |
| rust/path-utils | `rust/runtime/path-utils` | `path-utils` | — |
| rust/rpc | `rust/runtime/rpc` | `rpc` | — |
| rust/in-process | `rust/service/in-process` | `in-process` | file-io |
| rust/seekdb-rust | `rust/service/seekdb-rust` | `seekdb-rust` | compression, config, crypto, file-io, fulltext, fulltext-analysis, fulltext-query, http-client, in-process, json, local, logger, math, mvt, number-parser, path-utils, pl-runtime, regex-engine, spatial-covering, binding, sql-command, sql-nio, parser, scalar, sql-session, standby-rpc, storage-io, table-access, tmp-file, uuid-generator, vector-engine, vector-kernels, wal, xml-parser |
| extracted | `rust/sql` | `sql` | binding, catalog-metadata, codegen, executor, logical-plan, optimizer, parser, physical-plan, row-data, scalar, sql-types |
| extracted | `rust/service/session` | `sql-session` | catalog-metadata, logger, physical-plan, row-data, binding, codegen, executor, logical-plan, optimizer, parser, scalar, sql, sql-types, table-access, table-scan, transactions |
| rust/sql-command | `rust/service/sql-command` | `sql-command` | config, sql-decimal, parser, sql-types |
| rust/sql-nio | `rust/service/sql-nio` | `sql-nio` | compression, config, sql-session |
| extracted | `rust/shared/row-data` | `row-data` | sql-decimal, sql-types |
| rust/sql-decimal | `rust/shared/sql-decimal` | `sql-decimal` | — |
| rust/sql-types | `rust/shared/sql-types` | `sql-types` | sql-decimal |
| rust/sql-binding | `rust/sql/binding` | `binding` | catalog-metadata, json, logger, sql-decimal, logical-plan, parser, scalar, sql-types |
| rust/sql-executor | `rust/sql/executor` | `executor` | physical-plan, row-data, scalar |
| rust/sql-scalar | `rust/sql/expr` | `scalar` | row-data, sql-decimal, sql-types |
| extracted | `rust/sql/logical-plan` | `logical-plan` | parser, sql-types |
| extracted | `rust/sql/optimizer` | `optimizer` | row-data, logical-plan, sql-types |
| extracted from optimizer and binder | `rust/sql/codegen` | `codegen` | physical-plan, row-data, logical-plan, optimizer, scalar, sql-types |
| rust/sql-parser | `rust/sql/parser` | `parser` | sql-types |
| rust/physical-plan | `rust/sql/physical-plan` | `physical-plan` | scalar |
| rust/pl-runtime | `rust/sql/pl-runtime` | `pl-runtime` | row-data, sql-decimal, parser, scalar |
| rust/file-io | `rust/storage/file-io` | `file-io` | — |
| rust/kv | `rust/storage/kv` | `kv` | file-io |
| rust/storage-io | `rust/storage/storage-io` | `storage-io` | file-io, local |
| extracted | `rust/storage/table-scan` | `table-scan` | row-data, sql-types |
| rust/tmp-file | `rust/storage/tmp-file` | `tmp-file` | file-io |
| extracted | `rust/transaction/transactions` | `transactions` | — |

## Native statement flow

| Owner | Input and output |
|---|---|
| `mysql-service` | Decode COM_QUERY, COM_STMT_PREPARE, and COM_STMT_EXECUTE. Cache wire parameter types by statement ID, convert SQL metadata and values, and frame MySQL responses. |
| `sql-session` | Parse and classify the request through `sql-engine`. Compile ordinary and prepared reads and writes through the same dispatch. Register prepared plans by statement ID and supply an authorized catalog and a live statement snapshot. |
| `binding` and `bound-statement` | Resolve syntax and produce `BoundExpr`, `BoundPredicate`, and statement descriptions. Supply result names and source columns. Distinguish catalog IDs from output ordinals. |
| `rewrite` | Normalize bound predicates in each query block before logical planning. |
| `optimizer` and `logical-plan` | Construct a relational tree with logical column identities. |
| `codegen` | Choose access paths and physical join implementations, assign input slots, and emit a `PhysicalPlan` with its output layout. |
| `sql-engine` | Own the plan, parameter types, and result schema in `CompiledQuery`. Own the write operation, target, and parameter types in `CompiledWrite`. Run each statement under a savepoint. |
| `executor` | Instantiate physical operators on the live snapshot. Pull typed result batches or apply typed writes through the snapshot and write adapters. |
| `mysql-service` | Pull each batch on demand, encode it, then flush before requesting more rows. |

During SELECT binding, the binder requests table metadata from the catalog as it resolves names. The statement checks SELECT privilege for each resolved relation against that catalog and supplies authorized handles to codegen. Prepared and ordinary queries use the same entry.

A query plan owns one root. Filters, projections, sort, distinct, aggregation, and limits each own their input. An index nested loop join owns an outer plan and a correlated index probe. Plain `EXPLAIN` reports `access`, `table`, and `key` for a scan. `EXPLAIN EXTENDED` walks the operator tree and describes filters, projections, and access paths.

The executor owns cursors, sort and aggregate buffers, and parallel workers for one execution. It can evaluate adjacent filters and projections directly against a borrowed row. A second projection reads the first projection's output, as when the executor discards hidden ORDER BY columns after sorting. Within one projection, repeated eligible expressions share a row-local result. The evaluator populates that result when the first consumer reaches the expression. CASE, AND, and OR still decide which branches run. Clock calls keep their own evaluation. Repeated identical UTF-8 conversions share the result and emit at most one warning per row.

`CompiledQuery::execute` gives the caller `QueryBatches`. The caller reads the layout and pulls batches with `next_batch` while the statement is live. Returning from the callback closes the stream, releases cursors, and joins partition workers. The execution receives its deadline, cancellation signals, and resource budgets through `executor::ExecContext`. MySQL pulls the same typed rows as internal callers and owns the wire fields and encoders.

## Storage and predicate evaluation

The statement adapter supplies separate read capabilities for base scans, secondary index lookup, partitioned scans, ANN, and fulltext. A serial table scan resolves its primary key selection against the execution's parameters. Parallel scans use the disjoint primary key ranges in the plan. Storage opens the cursors on the statement snapshot.

Primary bounds and secondary index keys restrict candidate rows. SQL rechecks their predicates and index join conditions after fetching base rows. The fulltext operator evaluates the supported natural-language MATCH predicate from snapshot posting streams and fetches the matching documents. Codegen consumes that MATCH predicate when it chooses the fulltext path. ANN uses the selected index for approximate ordering and fetches candidate rows on the same snapshot.

## Statement and transaction lifetime

The session owns the active transaction and the registry of prepared plans. Text and prepared commands run through the same compiled query, write, or transaction dispatch. A prepared plan compiles again when the database, catalog publication, compile settings, or active role set changes. The MySQL statement ID and cached parameter types remain valid across compilation. SET ROLE NONE, DEFAULT, and ALL can change the effective privileges on a prepared handle. Strictness, zero-date policy, and fractional rounding apply at execution without invalidating the compiled plan. Before binding, reads and writes resolve the current grants and role edges for the session.

The MySQL worker records the request receipt time. A positive `QUERY_TIMEOUT` hint on a supported SELECT, INSERT, UPDATE, or DELETE supplies the query timeout in place of `ob_query_timeout`. The transport cap and transaction expiration also constrain execution. BEGIN, COMMIT, and ROLLBACK follow the transaction lifetime. A short query timeout still allows the client to complete or discard its transaction. DDL uses its separate RPC budget from request receipt and can commit an open transaction before publishing catalog changes. DDL checks for interruption before that implicit commit, while waiting to publish, and during index backfill. A committed catalog update still attempts physical cache refresh. A write retry carries the original compiled write, parameters, clock, and deadline. The first lock conflict sets the lock-wait deadline, bounded by the statement deadline. Statement rollback finishes before the retry. The session closes implicit autocommit transactions after statement completion. Explicit transactions retain their earlier successful statements.

A literal `KILL QUERY` from the same authenticated account can reach an active statement even when its SQL worker is occupied. The per-statement cancellation signal reaches operators, write retries, DDL publication, and the response writer. The current statement can return 1317 after sending some rows. The connection stays open and earlier statements in an explicit transaction retain their effects. Cross-account administrative cancellation and interruption inside an already-blocked engine call remain open.

## Compilation and evaluation settings

Parsing reads the client character set and lexical `sql_mode` flags. The compiler supplies the current database, connection collation, and type resolution modes to `binding::BindingContext`. During execution, `executor::ExecContext` passes its `scalar::ExecControl` to the expression evaluator so both layers check the same deadline and stop signals. `SET NAMES` assigns the client, connection, and result settings together. Native SQL accepts `utf8mb4` and `binary`, including the C++ aliases `utf8` and `utf8mb3`. Each execution decodes binary-protocol text parameters with the active client setting. The result writer uses the current result character set for metadata and row encoding. Binding resolves comparison collations and sets the result collation for CONCAT and searched CASE. Physical evaluation consumes the resolved rules. Sort, grouping, and distinct compare output text using its stored collation.

At execution, `EvalContext` supplies the statement clock and the session time zone to SQL and PL. `NOW` reads the session offset and `UTC_TIMESTAMP` reads UTC. Repeated calls within one statement use the same clock. Fixed offsets and names from the published time zone catalog take effect on the next execution, including for an existing prepared statement. A named zone contributes a snapshot of the transition rules. A write retry retains the original snapshot.

Numeric `FROM_UNIXTIME` converts each UTC instant independently. Typed `UNIX_TIMESTAMP` converts a local DATETIME or reads an already stored TIMESTAMP instant. Nullable DATETIME and explicitly nullable TIMESTAMP columns use the packed calendar and UTC storage representations respectively. Assignment supports canonical text and typed binary prepared values. The result writer converts stored TIMESTAMP values using the current execution's zone and retains DATETIME values in local calendar time. A strict TIMESTAMP write rejects a nonexistent local time in a daylight saving gap. A strict malformed DATETIME or TIMESTAMP assignment reports the target column and input row. The tested permissive mode stores malformed values as zero, and strict NO_ZERO_DATE rejects zero during assignment.

The native warning collector retains diagnostics for `SHOW WARNINGS` and exposes the warning count on text and binary protocol completions. `CONVERT(... USING utf8mb4)` reports invalid UTF-8. Strict DML records division by zero, overlong values, integer range failures, and invalid temporal assignments in the same diagnostic state. Permissive writes clamp supported integer targets and truncate supported text and binary targets with warnings. The diagnostic identifies the assignment and input row. Earlier rows from a failed multi-row write roll back with its savepoint. PL uses the shared evaluator and receives arithmetic overflow diagnostics through its runtime handler stack. Delivery of evaluator warnings into the host PL diagnostics area remains open.

The design follows DataFusion's child operators and schema-bearing pull streams, DuckDB's batch boundary, and PostgreSQL's separation of plans from execution state and cached plans. [DataFusion ExecutionPlan](https://docs.rs/datafusion/latest/datafusion/physical_plan/trait.ExecutionPlan.html) · [DuckDB execution format](https://duckdb.org/docs/current/internals/vector) · [PostgreSQL PlanState](https://github.com/postgres/postgres/blob/master/src/include/nodes/execnodes.h) · [PostgreSQL plan cache](https://github.com/postgres/postgres/blob/master/src/backend/utils/cache/plancache.c)

## Parser and binding ownership

Parser projection accessors expose the expression, explicit alias and source span. Binding computes result column names and alias visibility. SQL command digest asks the parser for one AST context per scanned literal. It uses those contexts and the SQL mode to rewrite the text and fold parameter lists. Binding reads placeholders directly from parsed syntax.

| Surface | Production consumers | Ownership and migration |
| --- | --- | --- |
| Parsing, scanning, statement splitting and AST access | Session dispatch, binding, SQL commands, PL compiler | Parser owns syntax and source positions. |
| SELECT output names and alias resolution | Binding and result metadata consumers | Binding owns the naming rules. Explicit alias and source text come from parser. |
| Cast targets and type declaration constraints | Query binding, SQL commands and PL compiler | Parser exposes declaration syntax. Shared `type-rules` resolves scalar casts and integer, bit, floating and string declarations for query binding, DDL and PL. Temporal syntax also feeds embedded SQL inspection. The parser and type rules share the same precision validation in `sql-types`. |
| Literal contexts and digest formatting | SQL command digest | Parser aligns scanned literals with the AST and identifies exclusions and signs. SQL command digest applies the subtraction mode, rewrites the text and folds `IN` lists. |
| DDL, accounts, session commands, routines and embedded SQL | SQL command, session, PL compiler | Parser describes the written command. The owning consumer applies catalog and session policy. |
| Fulltext, vector, JSON, hints and index shapes | Binding and native planning | Parser exposes written options and arguments. Binding resolves them. Optimizer owns execution eligibility and access selection. |

## Schema validation TODO

Restore table schema validation in Rust before publishing a DDL change and when accepting schema during startup or recovery. The removed `check_schema_row_width` covered row and row-key width for column additions, replacements and complete definitions. The removed `validate_schema_columns` checked column IDs and lengths, key and partition column counts, and total row and row-key widths. During this transition, the C++ table-schema entry point checks the base table metadata. Column validity, column count, and the separate ALTER key-width checks still apply.

## Event-driven row lock waits TODO

Add event-driven row lock waits after the transaction subsystem moves to Rust.
The lock manager should wake the waiting SQL statement when the lock is
released and report timeouts, deadlocks, and cancellation. Verify that an
unlock during waiter registration cannot lose the wakeup.

Before waiting, roll back the failed statement attempt to its savepoint.
After wakeup, retry the full statement using its compiled plan and parameters.
Use a fresh statement snapshot under READ COMMITTED. Keep the original
deadline and match C++ behavior for affected rows and transaction state.

The current bridge returns storage error `6005` when a write hits a row lock.
After the failed attempt rolls back successfully, the MySQL service puts the
same request at the tail of its existing worker queue with no backoff.
The SQL session reuses the compiled plan, parameters, and original deadline.
An explicit transaction keeps its earlier statements. An implicit transaction
rolls back before the next attempt. After a lock conflict, `ob_trx_lock_timeout`
and the remaining statement time bound the wait. The client gets `1205` when
the lock wait expires. Storage can report transaction timeout `4012` when the
transaction expires first. A lock cycle can persist until one request expires.
Replace queue-based retries after the Rust transaction subsystem can wake lock
waiters and detect deadlocks.

## Expression representation

The parser exposes `AstExpr` views for query projections and filters. Binding
produces `BoundExpr` and `BoundPredicate`. The optimizer uses these same bound
types. Codegen compiles them into `scalar::PhysicalExpr` roots that own
references to their children. Physical plans and PL instructions hold the
roots directly. The PL CXX bridge resolves input indices during preparation.

## Batch expression evaluation

Comparisons, membership predicates, lengths, and branch conditions can borrow
input values. A projected value owns its output bytes after the input cursor
advances. Prefix projections shrink the input row buffer. Filters compact
owned batches in place. Codegen identifies reusable physical expressions
within a projection. The evaluator stores each reached reusable value in a
slot scoped to one input row, including when a consumer appears in a branch
of `CASE`, `AND`, or `OR`.

Grouped aggregates sort the bound grouping keys and keep the current group
across input batches. They use the same key comparison as sort and distinct.
The values operator supplies literal rows for `UNION` and `UNION ALL`. A
sorted input can supply one `ROW_NUMBER` window with partition and ordering
keys. Equal sort keys retain input order, which keeps the original value picked by DISTINCT and GROUP BY stable for the same input stream. A tableless derived relation or single nonrecursive CTE binds output
ordinals to the child's physical plan. An uncorrelated scalar subquery with a
tableless child returns NULL for zero rows and raises a cardinality error on
the second row.

Sort, distinct, grouping, windows, and index probes charge retained state to
a statement memory budget. Internal execution can override the default
64 MiB budget. After reaching the memory limit, native sorting can store
non-key text and binary payloads in a temporary file. Sorting still keeps its
comparison keys and row locations in memory. A statement can spill up to
512 MiB by default. The executor closes the file and releases its memory and
disk charges on completion, failure, or cancellation. External merge runs
and spill for the other operators remain open.

The native planner rejects general correlated subqueries, recursive or
multiply referenced CTEs, general table-derived relations, additional window
functions, `INTERSECT`, and `EXCEPT`. Column-oriented kernels and reuse across
operator boundaries remain open.

## Character sets and collations

Binding resolves the collation for supported comparisons, concatenation,
explicit `COLLATE`, and `CASE`. Scalar evaluation consumes the bound
conversion and comparison rules. An explicit collation can survive concatenation
and CASE. For supported UTF-8 collations, a column's implicit collation takes
precedence over a text literal. Conflicting explicit collations produce error
1267 and a corresponding `SHOW WARNINGS` row. Sorting, grouping, and duplicate
elimination use the same key comparison. Index joins use the storage key types
supported by their access path. The shared UTF-8 text key uses that same
equality for hashing with binary, general, and Unicode collations. The
native relational operators currently use sorting and index probes. General
hash operators and diagnostic parity for implicit collation conflicts and
conversions remain open.

## Build and replay record

* `eb770c5a9` moved the original crate sources and build inputs together. `1bcff7728` separated the shared row representation from scalar evaluation. `574491e9b` connected the bound read graph to the shared physical executor and moved catalog and transaction ownership.
* The default `./build.py build seekdb` produced a Linux RelWithDebInfo executable stamped `574491e9b0a455f252a1ce0dcc8eaf5c1c57cd2c`, SHA-256 `45432adb4b9d9b442e0143d90d217426370f71e71e003149466b1f8f1f362bd5`. The immutable copy under `/data/1/nijia.nj/sql2-batch-acceptance/domain-layout-574491e9b.oYE81D` passed 16 protocol queries and 12 M11 controls byte-for-byte against the retained baseline. The point lookup advanced once, LIMIT 0 never advanced the cursor, indexed LIMIT 1 advanced twice, and join LIMIT 1 advanced three times. Two parallel workers advanced 141 and 142 times including EOF; cancellation stopped both. The harness checked the binary digest after replay.
* After the four SQL crate directories were renamed, `cargo build --offline -p transactions -p table-scan -p storage-io -p table-access -p sql-executor` passed. The Bazel query `kind("rust_library", deps(//rust/sql/executor:sql_executor)) intersect //rust/...` returned executor, physical-plan, expr, row-data, sql-types and sql-decimal. These checks cover library compilation and the dependency graph.
* On the renamed layout at `a1f49cdb094291aea9427975348f85ecb07b686b`, the default build and the same 16 formal SQL queries and 12 controls passed. Executable SHA-256 was `1193b7b4789b4359f225a25f5fa01a8649c9c8a48deb731fe15f0c2d9a0e3bff`. The harness verified cursor counts and partition thread IDs and rechecked the executable digest. The build, dependency queries, JSONL outputs, cursor probe and hash are under `/data/1/nijia.nj/sql2-batch-acceptance/domain-layout-a1f49cdb0.ZNbvzr`. This executable still links the C++ parser interface.
* The component tests exercise short pulls, cursor state, cancellation and teardown. The same-artifact SQL replay checks visible rows, early stopping, parallel execution and cancellation through the wire. Supplemental symbol probes under `/data/1/nijia.nj/sql2-domain-trace/574491e9b-more` hit parser, binder and projection for all three queries. JOIN hit 4 index lookups and 1,124 joined-row accesses before returning its 281 rows. The optimized ELF inlined the join pull entry.
* Downstream suite review used `seekdb_test` revision `f3d7e8d2c0`. `vectorize/t/table_scan_das_limit_bug.test` uses indexed LIMIT/OFFSET, while `das/t/das_multi_batch_nlj_1.test` configures the C++ DAS plan and checks plans. Requested skip for these jobs on the restricted native SQL protocol path. Existing assertions remain applicable to their original execution modes. The native replay above covers the supported read cases. Downstream CI result and maintainer confirmation are pending.

## Native parser cutover

The parser crate owns its syntax nodes, operators, diagnostics and parse result in `rust/sql/parser/src/ast.rs` and `ast/`. The session calls its Rust entry point and the binder consumes its syntax tree directly. The full-text grammar and relevance scorer have a separate crate. Its CXX interface carries full-text terms and scores.

* `7689f2da8`, `6d55cf00b`, `69ae10c5c` and `9739053cf` removed the parser CXX definitions, syntax accessors, catalog callback bridge and generated parser target. `e354a61e3` deleted the host syntax facade.
* `917159145` integrated those changes into the canonical directory layout. `cargo metadata --offline --no-deps --format-version 1` resolves 45 workspace packages with unique names. `./build.py build //rust/sql/parser:sql_parser //rust/sql/binding:sql_binding` passed on that layout.
* `1e7296483` removed the host DML text resolver. `df3471fe9` removed old command adapters from the product inventory while retaining schema partition binding, transaction control and PL value services. The C++ DBMS_STATS method-option parser now reports unsupported. Rust restoration remains open for the stored-procedure SQL compiler and generated-expression rebinding during ALTER. Table rename still uses the Rust trigger-source rewrite.
* The previous whole-product reference is `77894150c`. Its default build and same-ELF wire replay passed 16 SQL cases and 12 controls. That ELF still exports the old parser. Its build, cursor trace, two result sets, ELF hash and symbol inventory are under `/data/1/nijia.nj/sql2-batch-acceptance/domain-layout-77894150c.HxNe89`.

### Release acceptance at cd2c4aa2c

The default `./build.py build seekdb` on Linux produced revision `cd2c4aa2c995d40b83127ba1a944b49227676eeb`, SHA-256 `80179b4a63982acbfa9d8a2d9adfecda61f084b13796f7c40fd80b866f4fce40`. The retained artifact and all logs are in `/data/1/nijia.nj/sql2-batch-acceptance/domain-layout-cd2c4aa2c.1tYXJo`.

| Acceptance | Command or observation | Result |
|---|---|---|
| Link boundary | `llvm-nm -C --defined-only seekdb` | 205,905 symbols inspected. The Rust parser entry is present. Zero matches for the old C++ parser namespace, its CXX symbols, ObParser methods or ObRawExprResolverImpl methods. |
| SQL over the wire | Replay against the retained ELF, restart after inserting the fixtures, compare JSONL with the previous reference | All 16 batch cases and 12 row-input controls matched byte for byte. SHA-256 matched again after replay. |
| Physical cursor work | GDB counters on the storage scan entry and advance | Primary-key lookup advanced once. LIMIT 0 advanced zero times, indexed LIMIT 1 twice, join LIMIT 1 three times. The full index join returned all 281 expected pairs. |
| Parallel scan and transaction | Two workers, checked against exact result identities | 281 rows, with 141 and 142 advances including EOF. Both workers stopped after one advance on disconnect. A transaction read both inserted rows and rollback removed both. |
| Production path | GDB while point, LIMIT and join queries ran over the wire | All three hit native parser, binder, physical projection, scalar lowering, storage cursor and wire writer. The join hit the shared joined-row accessor. The trace records unavailable standalone symbols separately because optimized functions can be inlined. |
| Components | `cargo test --offline -p sql-parser -p sql-binding -p sql-executor -p sql-optimizer -p physical-plan -p row-data -p transactions -p table-scan` | 141 tests passed. Independent Cargo builds of storage-io, table-access, transactions and sql-executor passed. Bazel dependency queries confirmed the executor’s six-crate closure and the independent transaction/storage closure. |

During integration the final link exposed schema skip-index validation, column-name hashing and comparison, and PL cursor cleanup. The release links these services directly. The obsolete C++ text dispatchers for diagnostics, index, kill and related commands left the host build. DBMS_SPACE creation-cost SQL and complex stored-procedure parameter compilation return unsupported on their old host paths. Transaction and storage behavior is covered above. The external regression job and maintainer skip confirmation remain pending.

### Explicit code generation on the release path

Implementation revision `fcff7c671a178fc75c3a6e44c9594b7526ff4362` passed the default `./build.py build seekdb`. The retained Linux ELF and logs are in `/data/1/nijia.nj/sql2-batch-acceptance/domain-layout-fcff7c671.3tx92S`. Its SHA-256 is `2836014698fd0df6022354334471c1d50dd793d3af724f194c26bf8fea4427d6`. The Bazel build regenerated the module lock checked in with this record.

* The retained ELF passed the existing 16 batch cases and 12 row-input controls byte for byte. Cursor counts and cancellation matched the previous release. Additional wire queries matched the previous ELF for singleton `IN` primary-key lookup, `IN` combined with `BETWEEN`, and nullable projected `BETWEEN`. SHA-256 matched after replay. The symbol audit found the native parser and zero legacy parser symbols among 205,937 defined symbols.
* GDB captured the point and index LIMIT queries passing through `optimize_table` and the join through `optimize_join`. Both session adapters called `sql_codegen::generate`, which reached projection and expression lowering. The release compiler inlined the optimize and generate functions. The corresponding frames are visible in `verified-stacks/stacks.json`. Wire hits cover the Rust parser and binder, shared execution, storage cursor and response writer.
* `cargo test --offline -p sql-binding -p sql-session -p sql-codegen -p sql-logical-plan -p sql-optimizer -p sql-executor -p transactions -p table-scan` passed 147 tests. Removing the table rewrite call in a temporary copy made the new singleton membership test fail. Independent locked Cargo builds of transactions, table-access, table-scan, storage-io and sql-executor passed. Bazel dependency queries confirmed optimizer consumes logical-plan without a physical-plan edge. Executor retains its six-crate closure.
* The downstream indexed LIMIT and C++ DAS case review above still applies. The external job and maintainer skip confirmation remain pending.

## Native command coverage from the 9b5c63aa4 baseline

The baseline branch head records the unchanged executable inputs from `fcff7c671` and its generated Bazel lock. The retained baseline ELF ran the protocol probes below. The results and replay driver are in `/data/1/nijia.nj/sql2-endpoints-baseline.8UePNF`. The earlier batch corpus supplies the additional SELECT shapes for this inventory.

| Baseline wire command or SQL | Observed Rust behavior | Current production entry and owner |
|---|---|---|
| Connect, COM_PING, COM_INIT_DB, COM_QUIT | Root connection, ping, database selection, connection close | `service/sql-nio/src/native_dispatch.rs` calls the authenticated connection. Database selection resolves through `native_catalog/mod.rs`. Connection cleanup ends the transaction and drops prepared statements. |
| SELECT with FROM | Primary and secondary key lookup, table scan, existing scalar filters and projections, LIMIT, indexed inner join and parallel scan | `statement/select.rs` → `sql-binding` → `sql-optimizer` → `sql-codegen` → `sql-executor`. |
| EXPLAIN SELECT | Single-table access description, including point, index and parallel scan from the batch corpus | The SELECT planning path supplies `PhysicalQuery` to `statement/explain.rs`. The session formats access metadata without opening a storage statement. |
| PREPARE, EXECUTE and CLOSE of the existing one-key point shape | One VARBINARY result column over an INT or BIGINT primary key in the supported two-column layout. The replay covers signed, NULL, out-of-range unsigned, cached parameter metadata, NULL result, empty payload, missing row and binary payload. | `statement/prepared.rs` calls `sql/binding/src/prepared.rs`, authorizes catalog columns and caches `physical_plan::PreparedPoint`. EXECUTE passes the key to `sql_executor::execute_point`, then `execute_table`. The session owns the statement ID, parameter metadata and binary output adapter. |
| INSERT VALUES, UPDATE, DELETE | Multi-row insert, matched and changed counts, ordered assignments, primary-key changes, rollback and secondary-index maintenance | `statement/write.rs` → `sql/binding/src/native_write.rs` → shared `LogicalWrite` → `sql/codegen/src/write.rs` → `PhysicalWrite` → `sql/executor/src/write.rs`. Session obtains an authorized storage handle and delegates writes through `native_transaction/writer.rs`. |
| CREATE TABLE and CREATE INDEX | Restricted ordinary table definitions, table IF NOT EXISTS, and existing single-column index creation and backfill | `statement/ddl.rs` → `sql/binding/src/ddl.rs` for SQL syntax and column declarations, then `catalog/table-access/src/table_create.rs::publish_relation` for publication. Engine serialization, tablet creation, cancellation and refresh use the existing host boundary. |
| BEGIN, COMMIT and ROLLBACK | Explicit transactions and visibility of uncommitted writes to the owning connection | `native_connection/transactions.rs` owns transaction entry and calls the Rust transaction and savepoint APIs. |
| SET NAMES, SET SESSION autocommit and ob_query_timeout, SELECT of those session variables | UTF-8 profile declaration, session state change, implicit transaction behavior and standalone variable projection | `native_connection/session_commands.rs` delegates value and projection semantics to `native_session_variables.rs`. |
| PREPARE of `SELECT ?,?` | Prepared parameter and result metadata. EXECUTE returned 1235. | Metadata-only branch in `native_connection.rs`, rendered by `sql-nio/src/native_dispatch.rs`. |
| Text `SELECT 1+1` and SQL `USE test` | Returned 1235 | Baseline boundaries. COM_INIT_DB and standalone system-variable projection are the successful related protocol paths. |

The file mapping below uses paths relative to `rust/`. The first column identifies the files at the baseline.

| Source | Destination and production caller |
|---|---|
| `service/session/src/native_query.rs`, `native_join.rs`, `select.rs` | `service/session/src/statement/{single_table,join,select,output,binding}.rs`. The connection calls SELECT preparation, the read adapters supply authorized table and index facts, and output handles wire types and decoding. The binder snapshot adapter supplies only catalog facts. |
| `service/session/src/native_query.rs` EXPLAIN and scalar execution error conversion | `statement/explain.rs` for the physical access description and `native_transaction/mod.rs` for existing execution error mapping. |
| `service/session/src/native_select.rs` and the connection's direct point read | SQL shape extraction in `sql/binding/src/prepared.rs`, projection generation in `sql/codegen`, reusable physical point in `sql/physical-plan`, and common pull execution in `sql/executor/src/execute.rs`. The authorized layout and binary result adapter live in `statement/prepared.rs`. |
| `service/session/src/native_mutation.rs` | SQL target and assignment binding in `sql/binding/src/native_write.rs`, logical and physical write types in their respective plan crates, assignment lowering in `sql/codegen/src/write.rs`, and the write loop in `sql/executor/src/write.rs`. `statement/write.rs` owns authorized catalog orchestration and statement finalization. |
| `service/session/src/native_ddl.rs` | SQL declaration rules in `sql/binding/src/ddl.rs`, transactional catalog publication in `catalog/table-access/src/table_create.rs`, and native engine request translation in `statement/ddl.rs`. |
| `service/session/src/native_columns.rs`, catalog history and identifier comparison in `native_catalog.rs` | Physical history reads in `catalog/table-access/src/columns.rs`, catalog type and revision rules in `catalog/metadata/src/{column_history,revision}.rs`, and conversion to CXX storage fields in `service/session/src/native_catalog/columns.rs`. Catalog metadata has no SQL crate dependency. |
| `service/session/src/native_transaction.rs` | `native_transaction/mod.rs` retains the transaction owner and legacy in-process point API. `reader.rs` contains the live cursor adapter, `writer.rs` implements the write storage interface, and `storage.rs` translates scan bounds and row values. The write adapter uses the existing base-row and secondary-index mutations in the same savepoint. |
| Command cases in `service/session/src/native_connection.rs` | `native_connection/{transactions,session_commands}.rs` own transaction control and session commands. The connection keeps authentication context, prepared IDs, transaction handles and dispatch. |

The table-access crate owns versioned catalog reads and relation publication through Rust transactions. Its low-level tuple and tablet operations remain behind the existing storage APIs. Statement adapters retain CXX handles that carry the engine snapshot and layout. Stored procedures and older C++ SQL paths are outside this native endpoint baseline.

### Native endpoint release acceptance

`./build.py build seekdb` passed with default concurrency on Linux for implementation revision `64421969d4af920de5d6fc195580851757e09c68`. Its retained ELF, build log, dependency queries and replays are under `/data/1/nijia.nj/sql2-batch-acceptance/domain-layout-64421969d.yBdxXC`. SHA-256 is `c39a239ac1d206174c8125da5f2c69100633a4cdd174a2fb1db401375caf7ba8`. The build generated the Bazel lock recorded with this acceptance.

* 60 endpoint checks matched the baseline bytes in both ordinary execution and the traced run. These include prepared INT and BIGINT keys, binary field metadata, cached parameters, NULL and empty bytes, all three writes, duplicate-insert statement rollback, explicit and disconnect rollback, affected and matched counts, index backfill and maintenance, EXPLAIN, and session commands.
* The original 16 formal SELECT batch cases and 12 row-input controls matched byte for byte, with the prior cursor and cancellation assertions. ELF SHA-256 matched after replay. Among 205,932 defined symbols, the audit found the native Rust parser entry and zero legacy parser symbols.
* `final-stacks/stacks.json` records the shared physical table read and batch pulls for text and prepared execution, `execute_write` for all three write statements, and `publish_relation` for both CREATE commands. Source breakpoints cover EXPLAIN, BEGIN, SET and variable projection. The engine transaction entry received commit flag 1 for COMMIT and 0 for ROLLBACK.
* 174 tests passed with `cargo test --offline -p sql-session -p sql-binding -p sql-codegen -p sql-executor -p table-access -p catalog-metadata -p transactions -p table-scan`. Locked independent Cargo builds of transactions, table-access, table-scan, storage-io and sql-executor passed. Bazel queries show that executor keeps its physical-plan, scalar and row-data closure and that storage and transaction packages have zero SQL crate dependencies.
* Downstream review at `seekdb_test` revision `f3d7e8d2c0` checked `prepare/t/prepare_lob_sql.test`, `system_variable/t/autocommit.test` and `mysql8_t_1/t/commit.test` plus the earlier read cases. Existing assertions remain applicable in their original modes. The native replay verifies the restricted binary read, autocommit and plain commit and rollback subset. The external job and maintainer confirmation of the requested skip remain pending.
