# Rust workspace boundaries

## Testing

Choose the narrowest integration scenario that observes the user's contract.
Extend an existing scenario when its setup already reaches the affected path.

| Behavior | Entry point | Example |
| --- | --- | --- |
| SQL, diagnostics, settings and permissions | PostgreSQL client against the running server | `settings.postgres`, `recovery.column_grants` |
| Recovery across process termination | Existing restart sequences in pgtest or the recovery drivers | `recovery.open_transaction`, `tests/recovery/allocation_crash.py` |
| Connections and wire protocol | Native server drivers under `tests/recovery/` | `native_server.py`, `postgres_copy.py` |
| Embedded storage, WAL and transaction APIs | A crate's `tests/` target using real collaborating components | `local/tests/persistence.rs`, `transaction/tests/checkpoint_recovery.rs` |

For a Cargo scenario, identify the production caller, the real component it
depends on and the result a consumer can observe. Check rejected writes by
reading the affected rows after retry or recovery. Use existing fault controls
only to arrange timing or failure. A successful helper call, an internal counter
or the shape of a syntax tree alone cannot establish the outcome. Keep timing
loops in Cargo benchmarks.

Run from the repository root with a populated Cargo cache.

```sh
cargo test --locked --offline -p transaction --test checkpoint_recovery
cargo test --locked --offline --workspace --test '*'
cargo test --locked --offline --workspace --doc
```

The quoted wildcard lets Cargo select external test targets across packages.
The last command checks public examples and compile-time API restrictions.
For a service change, also run the relevant [pgtest cases](../tools/sqltest/README.md)
against the rebuilt server. A crate with no integration target can pass
`cargo test -p <package>` without exercising its behavior.

The Rust pull request workflow also runs the PostgreSQL client against the
built server. With the packages in `tests/recovery/requirements.txt` installed,
run `python tests/recovery/native_server.py target/release/seekdb` locally.
Pass the debug binary or a custom target path when appropriate.

Keep unit tests out of product source. The architecture check rejects
test-only declarations recognized by RefPact in workspace libraries and
binaries. It does not expand arbitrary macros or infer whether an external
test exercises a real integration. Review those boundaries when adding a
scenario. Do not expose private functions just to drive a test.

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

See [ownership and decisions](GOVERNANCE.md) for state lifetimes and how to
choose the module to change. To trace direct dependencies, run the following
from the repository root with a populated Cargo cache.

```sh
CARGO_NET_OFFLINE=true cargo run --offline --locked --manifest-path tools/arch/Cargo.toml -- --graph > workspace.dot
```

Each Graphviz arrow points from a consumer to a provider. The clusters show
which implementation crates belong to SQL and Engine. The graph uses the
all-features Cargo resolution across targets, excluding development edges.
This command validates declarations and dependency permissions. Run the full
architecture check above to validate exports and public APIs as well.

## Who may use a crate and expose its types?

Register each workspace crate once in [check_arch.rs](../tools/arch/check_arch.rs)
using its Rust name with underscores. Declare permissions on the provider.
A top-level `member("B")` grants no other crate access to B.

| Declaration on B | Permission |
| --- | --- |
| `.used_by(&["A"])` | A may use B as a dependency. |
| `.used_and_exposed_by(&["A"])` | A may depend on B and use B's types in its public API, subject to the caller check below. |
| `.private(&[member("C")])` | B owns C and may depend on it. B cannot expose C's types. |

For example, Engine owns four implementation crates. Transaction can return
`wal::BaseInfo` to Engine because WAL explicitly grants Transaction both permissions.

```rust
member("engine").used_by(&["sql", "kv"])
    .private(&[
        member("storage"),
        member("transaction"),
        member("memtable").used_by(&["transaction"]),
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

Development dependencies are exempt from the caller checks. Direct `cargo build`, `cargo check` and
`cargo test` skip the architecture tool. It has its own workspace and lockfile
so its dependencies stay out of the product graph.

## Where to declare dependencies

List a new package explicitly in the root workspace. Register its Rust name
and callers in the architecture checker. A package directory can coexist with
ignored build directories such as `rust/target`.

Use `[workspace.dependencies]` in the root manifest for paths to workspace
packages and for dependencies shared by two or more workspace packages.
Inherit the declaration with `workspace = true` in every consumer. Keep
target conditions and additional features in the consumer. For example,
`pg_interval` is used for arithmetic without driver support in SQL, while
the server also enables its default features. A library used by only one
package can keep its version there.

The architecture check reads Cargo's resolved dependency names and the
original declarations, including target, build and development tables.
The latter are checked even when their code is absent on the current host.
