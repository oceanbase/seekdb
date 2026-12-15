# Rust workspace

The [workspace manifest](../Cargo.toml) lists the active packages. Each lives
in `rust/<package>/` and owns its public API through `src/lib.rs` or the
server entry in `src/main.rs`. Start an implementation detail as a private
module. Export the types and operations callers need at the crate root.
Use a separate crate when consumers need an independent dependency boundary.

## Where to make a change

| Area | Packages and boundaries |
| --- | --- |
| Service | `server` owns process lifetime, PostgreSQL connections, authentication and wire encoding. `variables` owns settings and their generated registry. |
| [SQL](sql/src/lib.rs) | `sql::Session` owns statement execution, DDL and transaction state. Queries pass through `parser`, `binding`, `rewrite`, `optimizer`, `codegen` and `executor`. Writes go from binding to code generation. `scalar` evaluates expressions and `pl-runtime` runs stored programs. |
| Shared SQL data | `sql-types` defines logical types, `row-data` owns runtime values and rows, and `sql-decimal` provides decimal arithmetic, including for the settings generator. |
| Catalog | `catalog-metadata` defines descriptions used by binding without opening storage. `native-catalog` owns the encoded definitions, returns typed columns on demand and stages catalog records through `engine`. |
| [Transactions and storage](engine/src/lib.rs) | `engine` coordinates `transaction`, `storage` and `wal`. `kv` provides ordered byte keys and the file backend. The KV contract lives in `engine::kv`. `storage-row` defines physical rows and version identifiers. `checksum` provides CRC32C and CRC64. |
| Local services | `file-io` supplies filesystem operations. `local` uses KV for persistent local records. `path-utils` handles path matching and traversal. |
| Retrieval | `fulltext` owns query syntax, scoring and ranking. `fulltext-analysis` owns tokenization and dictionaries. `vector-kernels` and `spatial-covering` provide specialized operations. |
| Libraries | `compression`, `json`, `math`, `number-parser`, `uuid-generator` and `xml-parser` retain independent dependencies. |

The session and system views share private planning functions in `sql`.
The optimizer defines the logical plan. Code generation chooses access paths
and builds the physical plan defined by the executor. The session supplies
authorized table handles and drives execution.

Workspace membership includes libraries outside the server build. Inspect
the runtime dependencies with `cargo tree --locked -p server -e normal`.
The `legacy/` directory holds inactive packages and C++ adapters for
reference. Cargo excludes it from the workspace.

## Verify the boundary

Run `./build.py init` once to install the build and analysis tools.
`./build.py build` runs the architecture checks and server build in parallel.
Both must pass. A failed check cancels any server compilation still in progress
and prints its diagnostics after the compiler stops.
From the repository root you can run the same checks separately.

```sh
./build.py check-arch
```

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
and cannot depend directly on the executor.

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

For each library, the checker builds a temporary list of allowed types from
all Shared crates and direct normal dependencies other than Internal crates.
It uses Cargo's resolved library names, so an alias preserves the original
crate's role. For example, `native_catalog` can expose `engine::TabletId`
because `storage_row`, the crate that defines it, is Shared.

Engine may keep a private field of type `transaction::Transaction`.
A public getter returning that type or `pub use transaction::*` fails the check.
Export Engine's own handle or a shared contract instead. Review hidden exports
and the operations exposed by wrappers separately. A hidden re-export can
escape rustdoc-based checks. Review macro-generated types as well because
RefPact checks source without expanding macros.

Development dependencies are exempt. Direct `cargo build`, `cargo check` and
`cargo test` skip the architecture tool. It has its own workspace and lockfile
so its dependencies stay out of the product graph.
