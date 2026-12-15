# Rust workspace boundaries

## Verify the boundary

Run `./build.py init` once to install the build and analysis tools.
`./build.py build` runs the architecture checks and server build in parallel.
Both must pass. A failed check cancels any server compilation still in progress
and prints its diagnostics after the compiler stops.
From the repository root you can run the same checks separately.

```sh
./build.py check-arch
```

Use `./build.py check-arch --offline` with a populated Cargo cache.

Register each workspace crate once in [`CRATES`](../tools/arch/check_arch.rs)
using its Rust name with underscores, numeric layer, domain and role.
Domains group related crates without adding directory levels.

RefPact checks direct production and build dependencies. They may point
to the same layer or a lower one. The target's role further limits access.

| Target role | Allowed callers |
| --- | --- |
| `Entry` | Other service entry points |
| `Internal` | Crates in the same domain |
| `Library` | Any crate subject to the dependency rules |
| `Contract` | Same as Library. Callers may also expose its types |

For example, `sql` can open an `engine` and call `optimizer`. The optimizer
can use `sql-types`, but cannot open an engine. The server uses `sql::Session`
and cannot depend directly on the executor. Only `sql` can call `ddl`.
Catalog crates use the engine for storage and return domain errors.
They cannot depend on the SQL or Local domains, including the `sql_error`
and `kv_api` contracts.

In Entry, Library and Contract crates, RefPact requires every `pub` struct, enum,
union, trait and type alias to have a public path from the crate root.
Use `pub(crate)` or narrower visibility for internal types. For a public
type in a private module, add a `pub use` so callers can name the type and
the API checker can inspect its fields and methods. These libraries use
ordinary imports and re-exports. RefPact rejects `extern crate` declarations
in production code, including private and renamed imports.

After the RefPact rules pass, `check-arch` runs `cargo-check-external-types`
on every non-Internal library with all features enabled on the host.
This covers libraries that can expose an Internal type through another
crate's re-export. Up to eight checks run in parallel, each with its own
Cargo output directory under `target/arch/api/`. Set `CARGO_BUILD_JOBS=1`
to run them serially.

A public API may use its own types and workspace types defined in a Contract.
Permission to depend on a crate does not grant permission to expose its types.
For example, SQL can call DDL but cannot return `ddl::Ddl`. Catalog can expose
`engine::TabletId` because its definition belongs to the `storage_row` contract.
This applies to arguments, return values, public fields, re-exports and trait
implementations. Keep implementations private and share only the data and
operations that consumers need.

When adding a dependency, start with a private field or operation. If a caller
needs a value or a capability across a boundary, use a contract describing that
value or operation. Review new Contract registrations carefully. Every public
type in a Contract becomes eligible for use in downstream signatures.

For example, Server builds a `kv_api::Store` over its chosen KV backend and
hands it to SQL. Both depend on `kv-api`. Engine keeps its own KV import private.
Catalog reads through `catalog_storage::View` and edits through
`catalog_storage::Edit`. SQL binds these operations to its snapshot and
transaction. Catalog cannot commit or abort that transaction.

Run `check-arch` separately to collect diagnostics for all libraries. During
a build the checker stops scheduling more work after a failure.

For third-party dependencies the checker follows normal dependencies to
resolve re-exports such as `serde::Serialize` from `serde_core`. The resulting
temporary list excludes workspace names except contracts.

Engine may keep a private field of type `transaction::Transaction`.
A public getter returning that type or `pub use transaction::*` fails the check.
Export Engine's own handle or a shared contract instead. Review hidden exports
and the operations exposed by wrappers separately. A hidden re-export can
escape rustdoc-based checks. Review macro-generated types as well because
RefPact checks source without expanding macros.

Development dependencies are exempt. Direct `cargo build`, `cargo check` and
`cargo test` skip the architecture tool. It has its own workspace and lockfile
so its dependencies stay out of the product graph.
