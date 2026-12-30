# Math extension

Build with the repository's Rust toolchain and the `wasm32-unknown-unknown`
target. Give the package builder the same absolute directory that the server
uses for `SEEKDB_PLUGIN_DIR`.

```sh
bash extensions/math/build.sh /path/to/plugins
```

Then run `CREATE EXTENSION math` on a server using that package directory.
The SQL extension still exposes `wasm_add`, `wasm_sub` and
`wasm_in_range`.

The Core module imports one `env.memory`. The host passes a compact row
count and the byte offset of the shared call frame. The custom section
`sql-column-abi` declares the signatures and the layout version. The
build sets a 16 KiB stack so that module data and the stack fit inside the
declared 64 KiB prefix. The host reserves the pages at instantiation and
uses the remaining memory for the current call.
