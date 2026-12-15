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

## Who may depend on a crate?

Register each crate once in [check_arch.rs](../tools/arch/check_arch.rs)
using its Rust name with underscores. RefPact checks direct production and
build dependencies. Choose the declaration according to who may call the crate.

| Declaration | Allowed callers |
| --- | --- |
| Entry | Only entries named in its `used_by` list. The default list is empty. |
| Internal | Its owning entry and that entry's internal crates in the same or an earlier layer. |
| Library | Callers allowed by the workspace layers and library restrictions below. |

For example, Engine declares its callers and owns two private layers.

```rust
entry("engine")
    .used_by(&["sql", "catalog", "row_store", "kv"])
    .layers(&[&["storage", "transaction"], &["wal"]])
```

SQL may open an engine. Its optimizer cannot. SQL cannot depend directly on
`transaction`. Transaction can use WAL, and WAL cannot call back into Transaction.
Review changes to `used_by` at the entry that grants access. Adding a Cargo
dependency alone never grants access.

Workspace dependencies stay in the same layer or go down from application
to storage to foundation. An entry's private layers inherit its workspace
layer. Catalog operations use storage interfaces and return domain errors.
The crates listed in `CATALOG` cannot depend on `sql_error` or `kv_api`.

## Which types may appear in a public API?

By default, a crate may expose only its own workspace types. Only a `Library`
can grant other crates permission to expose its public types.

```rust
library("sql_types").allow_in_public_apis()
```

This lets SQL return a type defined in `sql_types`. The permission covers every
public type defined in that library. Neither an entry nor an internal crate
can grant it. Libraries with this permission may depend only on each other
and foundation libraries within the workspace, subject to the layer rules.
Keep database instance management and workflow orchestration in their owning
entries.

In entry and library crates, RefPact requires every `pub` struct, enum,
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

Permission to depend on a crate does not grant permission to expose its types.
For example, SQL can call DDL but cannot return `ddl::Ddl`. Catalog can expose
`engine::TabletId` because `storage_row` defines it and grants that permission.
This applies to arguments, return values, public fields, re-exports and trait
implementations. Keep implementations private and share only the data and
operations that consumers need.

When adding a dependency, start with a private field or operation. If callers
need to share a type across public APIs, define it in a small library and
review all its public types before adding `.allow_in_public_apis()`.

For example, Server builds a `kv_api::Store` over its chosen KV backend and
hands it to SQL. Both depend on `kv-api`. Engine keeps its own KV import private.
Catalog reads through `catalog_storage::View` and edits through
`catalog_storage::Edit`. SQL binds these operations to its snapshot and
transaction. Catalog cannot commit or abort that transaction.

Run `check-arch` separately to collect diagnostics for all libraries. During
a build the checker stops scheduling more work after a failure.

For third-party dependencies the checker follows normal dependencies to
resolve re-exports such as `serde::Serialize` from `serde_core`. The resulting
temporary list includes workspace names only for libraries marked with
`.allow_in_public_apis()`.

Engine may keep a private field of type `transaction::Transaction`.
A public getter returning that type or `pub use transaction::*` fails the check.
Export Engine's own handle or a type from an allowed library. Review hidden exports
and the operations exposed by wrappers separately. A hidden re-export can
escape rustdoc-based checks. Review macro-generated types as well because
RefPact checks source without expanding macros.

Development dependencies are exempt. Direct `cargo build`, `cargo check` and
`cargo test` skip the architecture tool. It has its own workspace and lockfile
so its dependencies stay out of the product graph.
