# Rust workspace boundaries

## Release server size and diagnostics

Build the release server with the pinned toolchain on x86_64 GNU/Linux.
Measure a copy so the original keeps its debug symbols.

```sh
./build.py build --release
strip --strip-all -o target/release/seekdb.stripped target/release/seekdb
stat -c %s target/release/seekdb.stripped
```

With the default linker, the aborting release server omits native unwind
tables at link time. This limits native stack traces even before stripping.
Use `./build.py build --release --features native-backtrace` for profiling,
crash analysis or a release build that overrides the panic strategy to unwind.
The debug profile retains these tables.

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

## Who may use a crate and expose its types?

Register each workspace crate once in [check_arch.rs](../tools/arch/check_arch.rs)
using its Rust name with underscores. Declare permissions on the provider.
A top-level `member("B")` grants no other crate access to B.

| Declaration on B | Permission |
| --- | --- |
| `.used_by(&["A"])` | A may use B as a dependency. |
| `.used_and_exposed_by(&["A"])` | A may depend on B and use B's types in its public API, subject to the caller check below. |
| `.private(&[member("C")])` | B owns C and may depend on it. B cannot expose C's types. |

For example, Engine owns three implementation crates. Transaction can return
`wal::BaseInfo` to Engine because WAL explicitly grants Transaction both permissions.

```rust
member("engine").used_by(&["sql", "kv"])
    .private(&[
        member("storage"),
        member("transaction"),
        member("wal").used_and_exposed_by(&["transaction"]),
    ]),
member("kv_api")
    .used_by(&["server"])
    .used_and_exposed_by(&["sql", "kv", "local", "engine"]),
```

Each private crate belongs to one top-level owner. Only the owner gets
implicit access. A private provider can grant permissions only to siblings.
Declaration order has no effect. SQL can open an engine but cannot depend
on Transaction. Transaction needs its own grants for external dependencies,
so Engine's permission to use `kv_api` gives Transaction no access to it.

**Check the callers of the public API.** For A to expose a type defined by B,
B must authorize A to use and expose it. Every authorized caller of A,
including its owner if A is private, must be allowed to use B. The checker
validates this when it reads the grants, even before a caller adds a Cargo
dependency. Each further re-export requires its own grant.

For example, adding Storage as a caller of Transaction also requires giving
Storage permission to use WAL. A `used_by` grant on WAL is enough for Storage
to receive `wal::BaseInfo`. Storage would need `used_and_exposed_by` on WAL
to expose that type in its own interface.

Catalog uses `catalog_storage::View` and `catalog_storage::Edit` to read and
write system tables in a transaction supplied by SQL. Engine implements
these interfaces. RowStore works through the interfaces in `storage_row`.
Neither needs Engine or KV as a production dependency.

Engine can accept a `kv_api::Store` because both of its callers, SQL and KV,
can use that type. Granting Catalog access to Engine alone would fail the
caller check. Server supplies a shared KVStore for row storage. KVStore
itself uses FileKV for its own tablet metadata. Engine restricts each
handle to its metadata key families before opening the tablet store.

## How to change a boundary

Start with `used_by` for implementation dependencies. To let a caller
expose the provider's types, move its name from `used_by` to
`used_and_exposed_by`. Move it back to revoke only the public permission.
Removing the name entirely revokes both permissions.
Declare each list at most once and omit empty lists. Duplicate declarations,
unknown names and overlapping lists fail the check. Review the whole provider,
since permissions cover every public type defined there.

## What the checks cover

RefPact checks production and build dependencies. In every workspace library,
including private crates, it requires every `pub` struct, enum, union, trait
and type alias to have a public path from the crate root.
Use `pub(crate)` or narrower visibility for internal types. For a public
type in a private module, add a `pub use` so callers can name the type and
the API checker can inspect its fields and methods. These libraries use
ordinary imports and re-exports. RefPact rejects `extern crate` declarations
in production code, including private and renamed imports.

After the RefPact rules pass, `check-arch` runs `cargo-check-external-types`
on every workspace library with all features enabled on the host.
This covers private implementation types exposed through another crate's
re-export. Up to eight checks run in parallel, each with its own
Cargo output directory under `target/arch/api/`. Set `CARGO_BUILD_JOBS=1`
to run them serially.

Permission to depend on a crate does not grant permission to expose its types.
For example, SQL can call DDL but cannot return `ddl::Ddl`. Catalog can expose
`storage_row::TabletId` because `storage_row` defines it and grants that permission.
This applies to arguments, return values, public fields, re-exports and trait
implementations. Keep implementations private and share only the data and
operations that consumers need.

Run `check-arch` separately to collect diagnostics for all libraries. During
a build the checker stops scheduling more work after a failure.

For third-party dependencies the checker follows normal dependencies to
resolve re-exports such as `serde::Serialize` from `serde_core`. The checker
generates a temporary list for each library. It includes workspace providers only when
their permissions and the caller check allow exposure.

Engine may keep a private field of type `transaction::Transaction`.
A public getter returning that type or `pub use transaction::*` fails the check.
Export Engine's own handle or a type from an allowed library. Review hidden exports
and the operations exposed by wrappers separately. A hidden re-export can
escape rustdoc-based checks. Review macro-generated types as well because
RefPact checks source without expanding macros.

Development dependencies are exempt. Direct `cargo build`, `cargo check` and
`cargo test` skip the architecture tool. It has its own workspace and lockfile
so its dependencies stay out of the product graph.
