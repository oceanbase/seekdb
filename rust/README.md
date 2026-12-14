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
| [SQL](../docs/developer-guide/en/rust-sql-module-layout.md) | `parser`, `binding`, `sql`, `executor` and `scalar`. `sql::Session` owns statement execution, DDL and transaction state. `sql::compiler` exposes planning over caller-provided catalogs. Rewrite, optimizer and code generation stay private. |
| Shared physical data | `physical-types` defines payload layouts shared by execution and storage, independent of SQL metadata and persistent format tags. |
| Shared SQL data | `sql-types` defines logical types, [`row-data`](row-data/README.md) owns typed values, rows and columnar batches, and `sql-decimal` provides decimal arithmetic, including for the settings generator. |
| Catalog | `catalog-metadata` defines descriptions used by binding without opening storage. `native-catalog` owns the encoded definitions, returns typed columns on demand and stages catalog records through `engine`. |
| [Transactions and storage](../docs/developer-guide/en/rust-storage-module-layout.md) | `engine` coordinates `transaction`, `storage` and `wal`. `kv` provides ordered byte keys and the file backend. The KV contract lives in `engine::kv`. `storage-row` defines physical rows and version identifiers. `checksum` provides CRC32C and CRC64. |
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

Set `[package.metadata.architecture]` with a numeric `layer` in each member's
`Cargo.toml`. The [root manifest](../Cargo.toml) defines the choices.
Production and build dependencies stay on the same layer or go down.
Within that constraint, RefPact checks specific forbidden paths, direct
dependencies and source references. Test-only dependencies may cross these
boundaries. The build accepts other dependencies.

Add a rule when a boundary is settled. Use Rust crate names with underscores
in RefPact rules. For example, the SQL optimizer must produce logical plans
without referencing code generation. RefPact follows module declarations
and can report unreachable Rust files under `src/` when loading the workspace.
The module check does not expand macros or resolve methods through types.

Checking a single library such as `cargo check -p transaction` skips the
server build script.
