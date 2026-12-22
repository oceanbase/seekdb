# Bundled GIS component

## Quick demo

Run `./plugins/wasm/gis/demo.sh` from the repository root with rustup, Cargo,
Python 3 and psql installed. It adds the WASIp2 target if missing, builds
the server, starts a fresh temporary instance and verifies the query below.
Add `--interactive` to keep the sample table open in psql until you type
`\q`. A successful run removes its temporary data. Failures retain the logs.

## Manual setup

This feature builds the local Rust guest for WASIp2 and embeds it in the server.
From the repository root, use the pinned toolchain and a fresh data directory.

```sh
rustup target add wasm32-wasip2
cargo build --locked -p server --features wasm-gis
target/debug/seekdb --base-dir "$(mktemp -d)" --port 2881
```

In a second terminal, install the SQL objects once per database.

```sh
psql -X -h 127.0.0.1 -p 2881 -U root -d test -v ON_ERROR_STOP=1 -f plugins/wasm/gis/install.sql
```

The script transaction creates the geo schema, a composite geometry type and
strict functions. Use schema-qualified names or add geo to the search path.
The component is fixed at build time. There is no dynamic CREATE EXTENSION or
hot replacement in this version. Reopen this data directory with the feature
enabled so its catalog bindings remain executable.

```sql
CREATE TABLE buildings (id int PRIMARY KEY, geom geo.geometry);
INSERT INTO buildings VALUES
    (1, geo.st_point(3, 4)),
    (2, geo.st_makepoint(10, 20)),
    (3, geo.st_makepoint(12, 13, 5)),
    (4, NULL);

PREPARE in_region (geo.geometry) AS
    SELECT id FROM buildings
    WHERE geo.st_intersects(geom, $1) ORDER BY id;

EXECUTE in_region(geo.st_makeenvelope(10, 10, 20, 20));
-- Returns 2 and 3. Boundary contact counts and Z is ignored.
```

## Execution contract

- Constructors produce SRID 0 and little-endian ISO WKB. The composite
  exposes the fields srid and wkb. The SQL type allows manually constructed
  records. Validate input at the predicate boundary before trusting the shape.
- ST_Intersects supports points and axis-aligned envelopes with matching
  SRIDs in planar XY coordinates. Other shapes and non-finite constructor
  inputs raise errors. There is no coordinate transformation.
- Catalog bootstrap provides fixed, strict, volatile pg_catalog.pg_gis_*
  adapters. The server prepares the embedded component at startup. Each
  statement attempt instantiates on demand, with 16 MiB linear memory,
  a cumulative fuel limit and no usable WASI services.
- The guest accepts up to 4,096 rows per constructor call. The SQL row
  evaluator currently supplies one row at a time. Spatial covering is
  available to the host runtime. SQL filters perform exact evaluation
  without a geometry GiST access path.

## Verification

```sh
cargo test --locked --manifest-path plugins/wasm/Cargo.toml
cargo test --locked -p gis-runtime --features bundled
cargo test --locked -p sql --features wasm-gis --lib gis_sql_roundtrip
```
