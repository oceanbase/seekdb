# Physical recovery on the Rust server

This guide targets fresh Linux x86-64 instances. The server includes
Wasmtime and the native RPC transport. Backup and replication are separate
Wasm components. SQL functions and system workflows share the runtime and
have separate permissions. See the [architecture](rust-extension-design.md).

## Build and activate

Run from the workspace root with the pinned Rust toolchain and Python 3.
Use administrator-owned directories. Restrict SQL access and set
`SEEKDB_ROOT_PASSWORD` before the first start. Keep keys, grant files and
components outside the data directory.

```sh
./build.py init
rustup target add wasm32-wasip2
cargo build --release --locked -p server --bin seekdb
cargo build --manifest-path extensions/Cargo.toml --release --locked --target wasm32-wasip2
BIN="$PWD/target/release/seekdb"
GUESTS="$PWD/extensions/target/wasm32-wasip2/release"
mkdir -p /srv/packages /srv/objects
python3 tools/package_extensions.py "$GUESTS" /srv/packages/local1 backup > /srv/local.json
python3 tools/package_extensions.py "$GUESTS" /srv/packages/network1 replication > /srv/network.json
python3 tools/package_extensions.py "$GUESTS" /srv/packages/full1 backup replication > /srv/full.json
"$BIN" --base-dir /srv/primary --port 5432
```

These paths assume default Cargo target directories. The installer creates
a new directory, copies each component and prints an explicit map of file
digests. Review it before activation. Use a new directory and restart for
updates. Without `SEEKDB_PACKAGES` there is no recovery component discovery.
An empty `enabled` map also disables all system workflows. A configured
digest mismatch, incompatible world or missing required grant fails closed.

The SQL extension directory is configured separately with
`SEEKDB_PLUGIN_DIR`. A SQL function can run without a system grant. Its
registered digest is checked before binding. Wasmtime initializes only
when a component is loaded. No native shared library installation is needed.

## Local recovery

Each command uses a JSON job passed with `--recovery /absolute/path/to/job.json`.
The paths inside the file resolve from the instance base directory. An
offline command needs the same base and data directory as normal startup.
Stop the server first. It holds both locks until shutdown. The operation
prints a single JSON result on standard output. Copy a complete `cut` object
unchanged when a subsequent command requires it. Position fields in order are
the exclusive end LSN, predecessor LSN, predecessor SCN, predecessor log ID
and accumulated checksum. The SCN is an integer version, independent of time.

```sh
export SEEKDB_PACKAGES=/srv/local.json
printf '%s\n' '{"action":"backup","destination":"/srv/objects/b1"}' > /srv/backup.json
"$BIN" --base-dir /srv/primary --recovery /srv/backup.json > /srv/b1.json
```

| Job | Inputs and result |
| --- | --- |
| `status` | Open with local append closed and report role, instance ID, parent, cut, applied LSN and readable SCN. |
| `backup` | Write to a new absolute `destination`. Preserve its `manifest` and `data` together. |
| `archive` | Pass `from` as the prior cut and a new `destination`. Reject missing or divergent history. |
| `restore` | Supply `base` and optionally an ordered array of `archives`. Set `following` to true for a standby. A standalone restore creates a fresh dataset. |
| `apply` | On a stopped follower, supply one `archive` starting exactly at its current cut. |
| `continuous_archive` | Run SQL and publish an online base, subsequent ranges and `catalog.json` under a new `directory` at `interval_ms` in 100–60000. |

For example, run the following after more commits on the primary. The Python
step constructs an archive request from the previous result.

```sh
python3 - <<'PY' > /srv/archive.json
import json
with open("/srv/b1.json") as f:
    prior = json.load(f)["cut"]
print(json.dumps({"action": "archive", "from": prior, "destination": "/srv/objects/a1"}))
PY
"$BIN" --base-dir /srv/primary --recovery /srv/archive.json > /srv/a1.json
printf '%s\n' '{"action":"restore","base":"/srv/objects/b1","archives":["/srv/objects/a1"]}' > /srv/restore.json
"$BIN" --base-dir /srv/clone --recovery /srv/restore.json
"$BIN" --base-dir /srv/clone --port 5433
```

For an exact point in time, add `target` as an inclusive SCN at a complete
group boundary inside the last object. Omit later archives. A non-exact target
fails before activation. Later groups stay outside the destination WAL.
For a continuous archive, read the ordered pairs of relative object name and
cut from the catalog. The first entry is the base. Restore verifies the chunks
and continuation tokens again. Keep the base and its complete chain.

The host hashes 256 KiB chunks. It publishes the manifest only after the
component returns successfully and the data is synced. Keep backups on
trusted storage. The digest detects damage.
It cannot authenticate replacement of both data and manifest. Temporary
sessions, package binaries, host credentials, KV files and KV WAL stay local.
The installer reconstructs the checkpoint directory, pages, decisions and
SSTables in a fresh generation. It verifies the local WAL, tablet coverage
and SQL catalog before publishing the selected generation. An interrupted
installation stays closed. Repeat the restore or seed with a fresh generation.
Incomplete generations are retained for diagnosis. Never remove
`instance.control` to change roles.

A fresh store records initialization before creating the first local WAL.
After an interrupted first start, repeat the ordinary start. A missing role
on a published store, a corrupt role or an incomplete restore blocks normal
startup. Replacing a data directory with a previous copy can undo a fence.
Protect the directory and its control record together.

On first writable startup of a standalone restore, the server resets
unlogged relations. A follower currently rejects a seed, restart or promotion
with unlogged relations in the catalog. If one is created during live replay,
SQL blocks direct reads of it. Use logged tables on replicated deployments.
Local KV pages, its WAL and local credentials never enter a physical image.
Replicated SQL catalogs can still contain authentication verifiers. Encrypt
and access-control backup storage accordingly.

## Network following

Activate replication on both servers. Grant backup as well for local
archive jobs. Provision a dedicated CA,
a server certificate with the intended DNS name, a client certificate and
their private keys as PEM files. The server checks the exact client leaf
digest in addition to CA validation. Obtain the hex digest with
`openssl x509 -in client.pem -outform DER | sha256sum`. Protect key files
and configure a private listener. Use a distinct client identity per source
and trust domain. Each source configuration currently admits one pinned peer.

Example source transport file at `/srv/source-tls.json`

```json
{
  "address": "127.0.0.1:7551",
  "ca": "/srv/tls/ca.pem",
  "cert": "/srv/tls/server.pem",
  "key": "/srv/tls/server.key",
  "peer_sha256": "replace-with-64-lowercase-hex-digits"
}
```

Example client transport file at `/srv/client-tls.json`

```json
{
  "address": "127.0.0.1:7551",
  "ca": "/srv/tls/ca.pem",
  "cert": "/srv/tls/client.pem",
  "key": "/srv/tls/client.key",
  "server_name": "primary.example.org"
}
```

Use a different base directory for the follower. The source serves ordinary
SQL and an authenticated Tonic server stream. The client opens no RPC listener.

```sh
export SEEKDB_PACKAGES=/srv/network.json
printf '%s\n' '{"action":"source","rpc":"/srv/source-tls.json"}' > /srv/source.json
printf '%s\n' '{"action":"seed","rpc":"/srv/client-tls.json"}' > /srv/seed.json
printf '%s\n' '{"action":"follow","rpc":"/srv/client-tls.json","interval_ms":250}' > /srv/follow.json
"$BIN" --base-dir /srv/primary --port 5432 --recovery /srv/source.json
# In another shell with the same BIN and policy variables
"$BIN" --base-dir /srv/standby --port 5434 --recovery /srv/seed.json
"$BIN" --base-dir /srv/standby --port 5434 --recovery /srv/follow.json
```

A follower may start without packages to serve its last verified prefix.
The role record prevents write admission. An explicitly configured missing
component fails startup. Inspect `follow.json` under the selected storage
generation for durable and applied LSN, readable SCN and connection errors.
Reconnect uses the durable group predecessor. If the source has recycled the
requested range, stop following and apply the exact missing archive or reseed
a fresh directory. A network outage never grants write authority.

The source protects its WAL during each export. The transfer checks a
ten-minute deadline and 256 GiB limit when writing chunks. No long-lived
replication slot holds WAL between requests. Keep an independent archive
chain if recovery must tolerate a prolonged outage. The transport queues
up to four frames per response and limits a blocked frame operation to
ten seconds. The follower attempts a checkpoint at 16 MiB of changes or
after 30 seconds with pending changes. At 128 MiB pending, the next pull
waits for checkpoint success. `follow.json` is diagnostic and may lag SQL
visibility. Use `status` on a stopped instance to obtain a handoff cut.

To stop a live job, stop its server. Start a new continuous archive in a
fresh directory. Preserve published generations until their consumers
are finished. An interrupted transfer may leave an unlisted object.
Use only published manifests and catalog entries. There is no automatic
cleanup of failed generations or resumption within a partial object.

An optional Wasm workflow controls the delay between successful requests.
Build the sample component independently of the server.

```sh
rustup target add wasm32-wasip2
cargo build --manifest-path extensions/Cargo.toml --release --locked --target wasm32-wasip2 -p follow-delay
```

Add a `workflow` object to the follow job with
`module` (absolute filename), `sha256`, `export` set to `delay`, and `grant`
set to `follow_delay`. Its single float64 input is the previous batch size
in bytes. Its float64 output must be in 100–60000 milliseconds. It has no
filesystem, network, storage or promotion capability. The replication
component schedules bounded reconnect delays. The native transport enforces
mTLS, frame limits and timeouts.

## Planned switchover

1. Stop both servers, draining client work first. Obtain `status` from the
   follower and record its `instance` and `cut`.
2. On the old writer run `fence` with `successor` set to that instance array,
   `proof` set to a new file path, and optionally `final_archive` set to
   `[destination, follower_cut]`. Grant the backup component on both
   nodes for final archive creation and replay.
   The old writer persists its fence before signing. It stays fenced after
   restart. A failed proof write can be retried for the same successor and cut
   with a fresh file path.
3. Transfer the proof and any final archive through an administrator-controlled
   channel. Run `apply` on the follower for the missing suffix, if any.
4. Run `promote` with the proof path as `proof`. The follower checks its own
   identity, the signature, history and exact durable boundary. It records
   promotion intent and a new history before enabling normal startup. Retry
   the same proof after interruption in the promoting state.
5. Start the new primary normally. Rebuild the old node into a fresh directory
   to rejoin. Do not copy instance identity or signing keys between nodes.

This is asynchronous replication with a planned, offline handoff. No automated
election or unsafe override is provided. If the writer is lost before
issuing a valid proof the follower remains read-only. There is no unplanned
promotion command. A disaster recovery runbook must independently isolate
the lost writer before routing clients to a restored standalone clone. Keep control
records and backups protected from rollback by administrators.

## Verify the deployment

Use disposable storage and loopback endpoints. Install Psycopg 3 and
OpenSSL for the test scripts. The fault tests also need Linux strace with
syscall injection. The scripts start their own child processes with the
policies generated above. Use an isolated test network because the SQL test
servers start without a password. Prepare the sample scalar component.

```sh
mkdir -p /srv/guests/math
cp extensions/math/math.control extensions/math/math--1.0.sql /srv/guests/math/
cp "$GUESTS/math_component.wasm" /srv/guests/math/math.wasm
python3 tests/recovery/physical_packages.py "$BIN" /srv/local.json
python3 tests/recovery/physical_faults.py "$BIN" /srv/local.json
python3 tests/recovery/physical_streaming.py "$BIN" /srv/network.json --only streaming
python3 tests/recovery/physical_streaming.py "$BIN" /srv/local.json --only archive
python3 tests/recovery/physical_streaming.py "$BIN" /srv/full.json --only streaming --workflow "$GUESTS/follow_delay.wasm"
python3 tests/recovery/package_lifecycle.py "$BIN" /srv/full.json /srv/guests
```

For the failure cases below, build the deliberately faulty test component
separately. Keep it out of deployed component directories. The test grants
it only on disposable instances and verifies trap, fuel exhaustion, premature
return during restore and a denied output request during replay.

```sh
cargo build --manifest-path extensions/Cargo.toml --release --locked --target wasm32-wasip2 -p backup --example backup_faults
python3 tests/recovery/component_faults.py "$BIN" /srv/local.json "$GUESTS/examples/backup_faults.wasm"
```
