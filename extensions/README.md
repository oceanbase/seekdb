# Wasm scalar extensions

The math example declares its exports in [functions.rs](math/src/functions.rs).
The build script reads each top-level `#[sql_function]` declaration and generates
the installation SQL, WIT world and typed Rust guest methods from the same signature.
The database resolves overloads through ordinary SQL function lookup.

```rust
#[sql_function(name = "wasm_in_range", types(i32, i64, f32, f64 = "in-range"))]
fn in_range<T: PartialOrd>(x: T, min: T, max: T) -> bool {
    min <= x && x <= max
}
```

Each entry in `types` replaces every occurrence of `T` with one concrete type.
This example produces four signatures. The default export name converts underscores
to hyphens and appends the type, e.g. `in-range-i32`. The explicit name for
`f64` keeps the existing `in-range` export. Omit `types` for a concrete function.
Use distinct Rust names and the same SQL name to overload by argument count.

The SDK supports immutable, strict scalar functions with named inputs and a
single output. Use `i32`, `i64`, `f32`, `f64`, `bool`, `String` or `Vec<u8>` for
concrete types. Generic functions have one type parameter named `T`.
Integer arithmetic in math uses checked operations and traps on overflow.

## Build and test math

Run these commands at the repository root. Refresh the checked-in installation
script when a signature changes, then review the SQL diff. Omit
`WASM_UPDATE_SQL=1` for normal builds, which fail if the SQL is missing or stale.

```sh
rustup target add wasm32-wasip2
WASM_UPDATE_SQL=1 cargo build --locked --release --manifest-path extensions/Cargo.toml \
  --target wasm32-wasip2 --target-dir extensions/target
git diff -- extensions/math/math--1.0.sql
```

Cargo writes `component.rs` and `component.wit` to the math build script's
`OUT_DIR`. Only the control file, SQL and compiled component go into the package.
Use a fresh test database when deploying a rebuilt component because registration
pins its digest.

```sh
export SEEKDB_PLUGIN_DIR="$PWD/extensions/target/package"
mkdir -p "$SEEKDB_PLUGIN_DIR/math"
cp extensions/math/math.control extensions/math/math--1.0.sql "$SEEKDB_PLUGIN_DIR/math/"
cp extensions/target/wasm32-wasip2/release/math_component.wasm "$SEEKDB_PLUGIN_DIR/math/math.wasm"
cargo build --locked -p server --bin seekdb --target-dir target
go -C tools/sqltest run . --test-root ../../tests/pgtest/wasm \
  --seekdb "$PWD/target/debug/seekdb" math/
```
