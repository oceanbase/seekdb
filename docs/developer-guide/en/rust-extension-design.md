# One Wasm runtime for Rust extensions

The Rust server links Wasmtime. It creates the engine on first use and
shares compiled components inside one server instance. Each SQL execution
or recovery invocation owns its own store. The administrator can add or
remove a recovery workflow by changing the grant file and restarting the
same server. SQL-only startup requires no recovery configuration.

See [physical recovery operations](rust-recovery-operations.md) for build,
activation, backup, following and handoff. The [physical recovery
design](rust-recovery-design.md) describes the storage invariants.

## Responsibilities

```text
SQL functions       backup.wasm           replication.wasm     follow_delay.wasm
     |                   |                       |                    |
     +-------------------+--- Wasmtime ----------+--------------------+
     |                   |                       |                    |
scalar values      storage world           network world         scalar delay
                         |                       |
                   native files             pinned mTLS RPC
                         |                       |
                         +--- recovery engine ---+
```

The [runtime](../../../rust/wasm-runtime/src/lib.rs) owns the lazy engine
and a bounded compilation cache keyed by component digest. Rust links the
RPC transport as a normal library. Only source and client jobs allocate
transport workers. A standalone process opens no replication listener
and acquires no export lease. The executable includes the compiler and
transport code even when idle. This choice removes the native package
loader, its ABI and its platform-specific library search path.

| Capability | Component decides | Host enforces |
| --- | --- | --- |
| SQL functions | Scalar function behavior | SQL permission checks, signature, null handling, module digest, per-statement store |
| Backup | Snapshot or suffix, ordered restore loop, final target, publish request | Configured files, complete chain, exact cut, checksum validation, durable publication |
| Replication | Versioned request, base or suffix routing, retry timing, checkpoint requests | Authenticated endpoint, streaming bounds, installed prefix, checkpoint safety, shutdown |
| Follow interval | Delay after a successful pull | Digest, explicit grant, finite range of 100 through 60000 ms |
| Role change | No guest entry point | Exclusive directory lock, durable role, verified handoff, publication before writer admission |

## Component contract

The [versioned WIT](../../../extensions/wit/recovery.wit) defines two
system worlds. Both host and guest bindings are generated from this file.
The [backup](../../../extensions/backup/src/lib.rs) and
[replication](../../../extensions/replication/src/lib.rs) guests build
independently of the server. Native storage types remain private.

* The storage interface issues a channel for a configured destination or
  the next verified input slot. Export borrows the channel. Publication
  consumes it. The host commits the manifest only after the guest returns
  and the operation completes. Restore consumes each handle once and must
  exhaust the authorized list. The host checks the target independently.
* The network interface issues a channel for a bounded request to the
  configured peer. A seed can only install an image. A follower can only
  apply the expected successor range. The source handles a single reply.
  The scheduling invocation can request a checkpoint and wait once.
  Credentials and file names stay with the host.
* A channel belongs to the resource table of one invocation. Returning,
  trapping or cancelling releases unconsumed resources. Native Rust readers
  and writers move tablet and WAL bytes. Only control arguments and opaque
  predecessor tokens cross Wasm memory.
* A connection failure can leave a durable prefix. The next request starts
  from storage's verified predecessor. A guest can request a checkpoint,
  but storage defers it when fragments or outstanding decisions make it
  unsafe. An outstanding backlog of 128 MiB blocks further pulls. A stop
  request cancels waits and the worker joins before storage shuts down.

The [grant loader](../../../rust/server/src/recovery/plugins.rs) accepts
only the two named system components. It reads at most 8 MiB per module,
checks the digest of the bytes it compiles, verifies the imported interface
and links the matching world. WASI imports left by the Rust toolchain trap
if called. Only the current job receives capabilities, after instantiation.
Neither SQL nor the optional scalar delay function receives system imports.
Stores have a 16 MiB linear memory limit, one memory, four tables, 16384
table entries and at most 16 instances. System invocations receive two
million fuel units. Scalar calls receive one million. Native operations have
separate size limits, timeouts and cancellation checks.

## Trust and failure handling

Use administrator-controlled directories, a reviewed grant file and
independent SQL extension installation. SHA-256 pins exact components.
Protect both grants and binaries from unauthorized replacement. A trusted
workflow can choose to stop or delay work. It cannot authorize promotion
or select a different local role. An interrupted restore remains closed.
A stopped or disconnected standby can serve its last readable prefix.

The storage and transport implementations run with server privileges.
Treat their parsers, authentication, retention limits and write fences
as part of the trusted host. Changing a system interface requires updating
both sides of the WIT contract and repeating the cross-world rejection,
fault, restart and performance checks in the operating guide.
