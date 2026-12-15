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
| `Shared` | Any crate, subject to the layer rule |

For example, `sql` can open an `engine` and call `optimizer`. The optimizer
can use `sql-types`, but cannot open an engine. The server uses `sql::Session`
and cannot depend directly on the executor. Only `sql` can call `ddl`.
Catalog crates use the engine for storage and return domain errors.
They cannot depend on SQL crates (including `sql_error`), `kv` or `local`.

In Entry and Shared libraries, RefPact requires every `pub` struct, enum,
union, trait and type alias to have a public path from the crate root.
Use `pub(crate)` or narrower visibility for internal types. For a public
type in a private module, add a `pub use` so callers can name the type and
the API checker can inspect its fields and methods. These libraries use
ordinary imports and re-exports. RefPact rejects `extern crate` declarations
in production code, including private and renamed imports.

After the RefPact rules pass, `check-arch` runs `cargo-check-external-types`
on every Entry and Shared library with all features enabled on the host.
This covers libraries that can expose an Internal type through another
crate's re-export. Up to eight checks run in parallel, each with its own
Cargo output directory under `target/arch/api/`. Set `CARGO_BUILD_JOBS=1`
to run them serially.

For each library, the checker allows types from all Shared crates and
direct Entry dependencies. It uses Cargo's resolved library names, so an
alias preserves the original crate's role. For example, `catalog` can expose
`engine::TabletId` because `storage_row`, the crate that defines it, is Shared.

For third-party dependencies the checker follows normal dependencies to
resolve re-exports such as `serde::Serialize` from `serde_core`. The resulting
temporary list excludes Internal crates.

Engine may keep a private field of type `transaction::Transaction`.
A public getter returning that type or `pub use transaction::*` fails the check.
Export Engine's own handle or a shared contract instead. Review hidden exports
and the operations exposed by wrappers separately. A hidden re-export can
escape rustdoc-based checks. Review macro-generated types as well because
RefPact checks source without expanding macros.

Development dependencies are exempt. Direct `cargo build`, `cargo check` and
`cargo test` skip the architecture tool. It has its own workspace and lockfile
so its dependencies stay out of the product graph.
