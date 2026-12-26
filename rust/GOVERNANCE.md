# Rust architecture decisions and work queue

This record covers the changes since `6e02ba2709`. The following areas have
migrated to their listed owners. Use the [workspace checks](README.md)
to validate boundaries. Keep the product lockfile independent of the
architecture checker and the example extension workspace.

## Progress and validation

| Area | Change | Evidence required before closing |
| --- | --- | --- |
| Workspace | Unify repeated dependency declarations and local paths | Locked graph, per-target features, rejection of a divergent manifest |
| Configuration | Derive setting metadata, parsing and display from one declaration | Setting boundary and round-trip tests, server settings queries |
| SQL binding | Resolve declarations and validate input consistently | Type modifiers, arrays, typed records, diagnostic positions |
| Persistence | Share checkpoint and column layout rules, retire unused write paths | Existing bytes, corruption handling, recovery tests |
| SQL transaction | Replace per-resource name stacks with a session frame | Shadowing, nested procedures, failed writes, repeated rollback and plan invalidation |
| Optimization | Share scan and projection eligibility and slot interpretation | Partition membership, lateral joins, NULL handling, execution plans |
| Integration tests | Move literal and configuration checks to real clients, drive frozen reads through transactions and reopen engine history from disk | Protocol diagnostics, settings rejection, snapshot visibility and WAL replay |

## Where changes belong

The service has no UI layer. Its entry points are process arguments, the
PostgreSQL protocol, SQL and procedure calls. The package names below use
Cargo spelling. For the actual dependency graph use the command in
[README.md](README.md). A package may consume several of these contracts.

| Change | Owner and lifetime | Related packages |
| --- | --- | --- |
| Server and identity | `server` owns startup, listeners and backend registrations. A connection owns its login exchange, cancellation handle and wire state. `sql` enforces permissions for the active identity against the catalog. | `logger` handles process logging. `sql-error` defines SQL diagnostics. `error` carries lower-level failures. |
| Settings | `variable-types` defines keys, ranges, units, defaults, parsing and per-session overlays. `variables` manages instance configuration and persistence. | The server owns which startup flags are allowed. SQL owns SET, SHOW, role changes and transaction boundaries. |
| Parsing and binding | `parser` owns syntax, source spans and parser budgets. `binding` resolves names and types into `query`. `rewrite` transforms resolved queries. | `ddl` owns schema operations. `sql-function` owns built-in input conversion and evaluation. `sql-session` carries expression runtime context. |
| Plans and reads | `plan-builder` lowers queries with `optimizer`. `physical-plan` and `physical-expr` define the executable plan and expressions. `executor` owns running operators, worker streams and batch lifetimes. | Prepared statements, portals and routine layout caches belong to the SQL session. Plan transformations cannot mutate the running session. |
| Language calls | `sql-spi` is the host contract. `plpgsql` interprets procedure bodies. `wasm-runtime` handles Wasm execution. | SQL supplies access to the active transaction. Invocation-local settings and marks cannot release enclosing session resources. |
| Catalog and rows | `catalog` owns metadata and resolutions scoped to the visible snapshot. `catalog-types` defines shared descriptors. `catalog-storage` supplies the read and edit interfaces. | `row-store` addresses rows through `storage-row`. `row-format` encodes catalog and table values. |
| Engine | `engine` owns the transaction handle, tablet lifecycle, snapshots and recovery coordination. `transaction` manages visibility, savepoints and checkpoint state. | `memtable` holds mutable data. `wal` owns log records. `storage` owns SSTable formats and block I/O. |
| Metadata and files | `kv-api` is the store contract. `kv` supplies the store used by the server. `local` is separately consumable. | `file-io`, `io-types`, `checksum`, `compression` support files and blocks. |
| Values | `sql-types` defines type identities and layouts. `values` represents runtime scalars and SQL comparisons. `charset` owns decoding and collation. | `json`, `xml-parser`, `math`, `uuid-generator` and `fulltext` implement specialized operations. |
| Other libraries | `fulltext-analysis`, `number-parser`, `path-utils`, `spatial-covering`, `vector-kernels` have independent consumers or build targets. | Their absence from the server graph is insufficient evidence for removing them. |

### State transitions across owners

- The protocol manages failed-block visibility. SQL manages statement attempts,
  retries and timeouts. Engine decides transaction outcomes. Retry only at a
  boundary that can restore the whole attempt, including session effects.
- For named savepoints, the engine validates the operation. Session settings
  resolve shadowed names. A frame at that depth holds cursor and portal marks,
  rename guards, record cache snapshots and deferred work. Rollback retains
  the target. Release removes the target and younger frames. A failed write
  that aborts the transaction ends all its frames.
- A nested procedure owns only its rollback marks. Completed constraint
  events remain addressable until the outermost named scope is gone and a
  top-level command can compact the queue. Discarding plans invalidates
  snapshots in all live frames.
- Keep configuration, authentication and file-access lifetimes distinct.
  Reading environment values once at startup, at login or at file open
  changes which updates a session can observe. Preserve the timing of each
  existing reader.

### Boundaries outside the product workspace

- `tools/arch` has its own lockfile. It checks declaration ownership, access
  grants, exported types and third-party public paths. The Rust checks workflow
  invokes the build that runs these gates.
- `extensions/math` builds as a Wasm component. Its ABI and target are
  independent of the native package graph. `deps/external` and the schema
  declarations in `src/share/schema` belong to separate build inputs.
- `rust/legacy` contains separate manifests and Bazel targets. Trace each
  CXX caller and its build constraints before retiring an adapter. Removing
  an uncalled private Rust builder does not authorize a wire format change.

### Checks to run when editing in parallel

Use the graph to identify downstream consumers. For shared interfaces, agree
on the signature and land the provider before callers. Keep feature flags
with their consumers. Select the [integration suite](README.md#testing) that
observes the changed behavior, including callers across package boundaries.

| Contract | Regression entry points |
| --- | --- |
| Named scopes, shadowing and deferred constraints | `transaction.savepoint_scopes`, `transaction.deferred_subtransaction`, `concurrency.write_abort_scope`, `ddl.versioned_record_layouts` |
| Setting units and input diagnostics | `settings.work_mem`, `catalog.input_validation`, `dml.array_literal_input`, `dml.date_input` |
| Join eligibility and slot coordinates | `dml.partition_lateral_probe`, `dml.lateral_cached_filter`, `dml.lateral_driver_key`, `dml.unique_pairs` |
| String literals, parameter binding and error positions | `ddl.plpgsql_literals`, `dml.escape_unicode`, `transaction.simple_batch` and `tests/recovery/native_server.py` |
| Checkpoints, tablet effects and column widths | Cargo targets `checkpoint_recovery`, `transactions`, `lifecycle` and `durability`, plus `recovery.column_compression` and `tests/recovery/allocation_crash.py` |

## Decision record

### 1. Keep policy separate from actual dependencies

Cargo owns resolved package identities, targets, features and edges. The
architecture checker owns grants to use and expose types. An unused grant can
be necessary for types received via an intermediate crate. Inferring grants
from today's imports would silently approve new dependencies. Maintaining a
second list of actual edges in documentation would require unrelated edits
every time an agent changes a manifest. Derive the graph directly from Cargo.

### 2. Inherit shared versions, keep features with their consumers

A dependency used by multiple packages has one version requirement at the
workspace root. Keep single-consumer external dependencies at their point of
use. Declare internal paths once at the root. Keep platform conditions, optional
flags and consumer-specific features in each package. This avoids enabling the
PostgreSQL driver in clients that only need interval arithmetic.

### 3. Share representations only where the rules agree

One integer setting declaration selects input units, assignment limits and
display scaling. The flag allowlist is still a server decision. A declaration
in SQL binding resolves modifiers. Literal validation belongs to built-in
conversion and receives temporal context only when needed. Validation of
array syntax cannot replace the element checks that require a live session.

### 4. Keep eligibility in each physical rewrite

A bare serial scan and a projection without memo slots have a shared shape.
Reuse the checks by borrowing the plan. Keep sampling, predicate placement,
nullable reductions and projection layout requirements in their consumers.
An ON condition may refer to an outer column that a post-join WHERE condition
cannot see. The slot mapper must preserve that distinction.

### 5. Give one owner the decision to release rollback state

Per-resource stacks used to copy and search the same name. A shared mutable
stack passed through every subsystem would also require coordination across
recursive invocations. A session frame composed of resource marks keeps the
rollback decisions together and lets each resource implement its own undo.
The engine retains its own named API because it also serves non-SQL callers.

### 6. Separate producers from durable readers

Checkpoint tags form an explicit set. Slots 15 and 16 are invalid. Share the
wire tags and section framing across readers and writers, and the column
width and extended cell rules across microblock codecs. Keep independent
test vectors. Removing an uncalled builder does not retire the data written
by previous producers. Preserve image encoding, recovery effects, key
cleanup and the public index column contract.

### 7. Exercise behavior through production entry points

Exercise service behavior through the protocol, including restart and failure
paths. For example, column privileges must survive reopening an indexed
table and a failed materialized view refresh must preserve its previous rows.
Both scenarios cross boundaries that an in-process catalog fixture can skip.

Use component integration when SQL cannot express the input. Checkpoint
recovery imports independent historical bytes with an actual WAL, promotes
the recovered engine and checks the next exported image. Local records use
the KV backend to check rollback and ordering after reopening the store.
Keep each assertion with the entry point that can observe its failure.

The engine lifecycle suite uses the same row-store startup and statement
interfaces as the service. Its historical views survive merges by retaining
snapshots in the WAL and reopening the store. This replaces a private image
round trip with no production reader. Independent checkpoint byte fixtures
remain necessary because a real reader must accept them.

Share a repeated execution sequence when the controls and visible probes
agree. For physical writes the caller supplies the mutation and visibility
probe. One include owns the plan modes, transaction boundaries and rollback.
The independent expected results stay with their cases.

## Work queue and decision boundaries

- Keep deterministic scheduling controls for races such as retirement
  between pinning a root and registering its reader. Retire a control when
  a production caller can reproduce the same failure and observe the result.
- Review broad `XX000` expectations against the public error contract before
  narrowing them. Check that concurrent ownership and privilege changes
  verify the resulting access, including the behavior after a failed change.
- Keep the session scope cases in the integration run when adding a new
  resource. A new resource must define rollback, release and abort behavior.
- Treat the PostgreSQL JSON and JSONB field and array entries as distinct
  catalog signatures. They already share evaluation in `json_field`.
- Keep physical stack probing in the SQL and PL hosts. The parser accepts
  explicit bounds and need not depend on a host stack library.
- Preserve distinct SQL semantics for conversions that depend on the session
  time zone and for sort orders that use different operator families.
- Confirm product expectations before changing the difference between the
  startup option allowlist and the set of settings printed by help.
- Require a consumer and build inventory for the archived CXX targets before
  considering their retirement. Exclusion from Cargo alone does not retire a caller.
