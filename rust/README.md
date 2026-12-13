# Rust workspace

The [workspace manifest](../Cargo.toml) lists the active packages. Each lives
in `rust/<package>/` and owns its public API through `src/lib.rs` or the
server entry in `src/main.rs`. Start an implementation detail as a private
module. Export the types and operations callers need at the crate root.
Use a separate crate when consumers need an independent dependency boundary.

## Where to make a change

| Area | Packages and boundaries |
| --- | --- |
| Service | `server` owns process lifetime, PostgreSQL connections and sessions. `variables` owns settings and their generated registry. |
| [SQL](../docs/developer-guide/en/rust-sql-module-layout.md) | `parser`, `binding`, `sql`, `executor`, `scalar` and `pl-runtime`. Rewriting, optimization and code generation are internal to `sql`. |
| Shared SQL data | `sql-types` defines logical types, `row-data` owns runtime values and rows, and `sql-decimal` provides decimal arithmetic, including for the settings generator. |
| Catalog | `catalog-metadata` defines descriptions used by binding without opening storage. `native-catalog` reads and stages catalog records through `engine`. |
| [Transactions and storage](../docs/developer-guide/en/rust-storage-module-layout.md) | `engine` coordinates `transaction`, `storage` and `wal`. `kv` provides ordered byte keys and the file backend. `common` holds dependency-free contracts and primitives. |
| Local services | `file-io` supplies filesystem operations. `local` uses KV for persistent local records. `path-utils` handles path matching and traversal. |
| Retrieval | `fulltext` owns query syntax, scoring and ranking. `fulltext-analysis` owns tokenization and dictionaries. `vector-kernels` and `spatial-covering` provide specialized operations. |
| Libraries | `compression`, `json`, `math`, `number-parser`, `uuid-generator` and `xml-parser` retain independent dependencies. |

Workspace membership includes libraries outside the server build. Inspect
the runtime dependencies with `cargo tree --locked -p server -e normal`.
The `legacy/` directory holds inactive packages and C++ adapters for
reference. Cargo excludes it from the workspace.

## Verify the boundary

Building or checking `server` runs the [architecture rules](server/architecture.rs)
for the active workspace. To run them from the repository root, use

```sh
cargo check --locked --bin seekdb
```

Declare dependencies in each package's `Cargo.toml`. The rules forbid specific
direct and transitive dependencies, including build dependencies. Test-only
dependencies may cross these boundaries. Other dependencies are allowed.
The layer numbers in the root manifest are reserved for future use.

Add a rule when a boundary is settled. Use Rust crate names with underscores
in RefPact rules. For example, the SQL optimizer must produce logical plans
without referencing code generation. RefPact follows module declarations
and can report unreachable Rust files under `src/` when loading the workspace.
The module check does not expand macros or resolve methods through types.

Checking a single library such as `cargo check -p transaction` skips the
server build script.
