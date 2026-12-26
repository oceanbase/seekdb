# Optional native and Wasm extensions

See the [deployment guide](rust-recovery-operations.md) for the supported
Linux package ABI, activation policy, SQL and workflow examples and limits.
This document also describes goals beyond the initial implementation.

**Target architecture for new Rust deployments.** A user starts with a
standalone server, installs a physical backup package, and later adds live
replication without replacing the executable. The same installation can
run without Wasmtime. Administrators may enable Wasm for SQL functions or
custom workflows independently of the built-in workflows in native packages.

[Physical backup and continuous recovery](rust-recovery-design.md) specifies
the engine contract. This document defines how extensions consume it, what
ships by default and how to verify both size and runtime cost. Names below
illustrate proposed interfaces. They are not available commands.

## Deployment choices

| Installed and enabled | Additional work allowed | Still absent |
| --- | --- | --- |
| Core only | Existing SQL, local WAL and recovery, physical storage, a small extension loader | Extension workers, RPC listener, replication retention, Wasmtime, cloud SDKs |
| Local backup | A native backup package streams a pinned image to local files and restores from a manifest | RPC, cloud SDKs, Wasmtime |
| Archive | Backup plus a selected storage provider, archive scheduling and bounded WAL retention | Peer RPC and Wasmtime unless requested |
| Physical replication | Native backup, replication and RPC packages, one shared RPC runtime per instance | Wasmtime and cloud SDKs unless requested |
| SQL Wasm | Native Wasm provider, statement execution with the existing SQL restrictions | Replication, system workflow privileges |
| Custom workflow | Wasm provider and explicit grants to installed operations | Unrequested transports and authority to bypass engine checks |

Installation places files in an administrator-owned package directory.
Activation is explicit per instance and takes effect at restart in version
one. Installing a package alone must neither execute it nor reserve resources.
Updates use a new immutable package generation and a restart. Live unloading,
a public native SDK and binary compatibility with arbitrary Rust builds are
outside the initial scope.

A build feature can help test configuration variants. The release test must
use the **same server executable digest** before and after installing a
package. Building a separate server for each combination fails this test.

## Module ownership

```text
server
  ├── sql ── engine ── private transaction, wal, storage
  ├── kv  ── engine
  └── extension-host ── extension-api
           │  negotiated native interfaces
           ├── backup ─────────────── local files or object storage
           ├── replication ────────── backup + RPC
           ├── RPC ────────────────── Tokio + Tonic
           └── Wasm ───────────────── Wasmtime + guest components
```

The top half shows Rust build dependencies. The lower lines show runtime
bindings. Each package builds independently against a narrow contract.
The loader links no provider implementation. Keep the current PostgreSQL
listener and SQL protocol in the server. Its existing Tokio dependency does
not require starting an RPC executor.

| Module | Responsibility and proposed change |
| --- | --- |
| `engine` | Own data, replay, admission, leases, checkpoints and role transitions. Implement native Rust operations first. Keep private crates and types internal. |
| `sql` | Keep SQL syntax, catalog definitions, digest checks, authorization and statement lifetimes. Replace the concrete Wasmtime-backed execution and cache types with an optional provider handle. |
| `server` | Own startup order, directory lock, trusted package selection and shutdown. Bind instance capabilities to engine handles through the existing row-store owner. |
| `extension-api` | Define small typed contracts for consumers, status codes, borrowed buffers, version and handle rules. No executor, transport, SQL planner or engine dependency. |
| `extension-host` | Validate package descriptors, resolve grants, load trusted libraries, dispatch authorized calls and drain tasks. Own the per-instance handle registry. |
| Native packages | Supply file formats and destinations, RPC transport, replication protocol and Wasm execution. Own their own clients, queues and caches. |
| Wasm guests | Choose backup schedules, sources, retry policies, lag targets and reporting. Submit bounded work and wait for results. |

### Rust dependency changes

Today [the architecture rules](https://github.com/oceanbase/seekdb/blob/c7a117159618f16abec2776ae5d70be5be19f173/tools/arch/check_arch.rs#L36-L68)
give SQL and KV access to the engine. Keep these rules for the private
providers. Introduce the contract crate only when the first external caller
needs it. Grant its types to the host, server, SQL and engine as required
by actual signatures. The server assembles a row-store handle and a provider
registry. SQL passes through a restricted storage handle using contract types
that its callers may name. No plugin depends on the private crates. Never
return an engine-internal type across this interface.

Keep loader code and package entry points separate from the Rust contracts.
Restrict the host to the server. Register new workspace members and exposure
grants in `tools/arch/check_arch.rs`. Build optional artifacts separately from
the default server and test both graphs. Remove the direct
[SQL dependency on wasm-runtime](https://github.com/oceanbase/seekdb/blob/c7a117159618f16abec2776ae5d70be5be19f173/rust/sql/Cargo.toml#L11)
once the packaged provider passes the existing SQL behavior checks.
Recheck the build script and distribution contents as well as Cargo edges.

### Startup and shutdown

1. Acquire the instance lock, read durable intent and validate explicit
   package configuration. With no enabled packages skip discovery, directory
   scans, runtime creation and worker allocation.
2. Resolve names, versions, dependencies, grants and quotas before starting
   any provider. Reject cycles, duplicate providers, unknown required features
   and missing dependencies. Resolve once per instance generation.
3. Open the local store with admission closed. For a new restore target,
   create only a staging generation. Supply handles constrained by the current
   intent. Bind providers before SQL validation that requires their presence.
4. Start providers before their consumers. Publish readiness after recovery
   has validated the selected cut and all required capabilities are available.
   A missing explicitly required provider blocks that mode and emits a
   diagnostic. A follower without transport stays fenced. A broken optional
   SQL function must not prevent unrelated local recovery.
5. On failure unwind started packages in reverse order. On shutdown reject
   new calls, cancel jobs, wake blocked producers and consumers, drain calls,
   release leases, stop provider workers and then close storage. No retained
   buffer or callback can outlive its owner. If native code fails to drain,
   leave the library mapped and fail shutdown under process supervision.
   Never unload code while an outstanding call could return into it.

## Native contract

Use the first-party backup module to validate the interface before generalizing
it. An ordinary Rust trait is useful inside one build. Separately loaded Rust
libraries need an explicit binary contract. For the first version use a
versioned, generated function table with fixed-layout records for Rust host
and Rust libraries. This path needs no C++ changes. Any future C++ consumer
must use the repository's CXX adapters to call the native Rust implementation.

The loader reads a manifest with package ID, artifact digest, OS and
architecture, ABI major and minimum minor, interface versions provided and
required, entry point and requested grants. Verify against a trusted local
allowlist before loading. Never take a native library path from SQL, a
restored catalog or a remote peer. Resolve dependencies by ID. A package
cannot grant itself privileges. Native code runs with process privileges.
Use a separate process for untrusted native integrations.

| Contract element | Rule |
| --- | --- |
| Entry | Negotiate ABI major, minimum minor, table length and feature bits before calling any operation. Reject missing mandatory slots. Append optional slots only. |
| Data | Fixed-width integers, tagged status, length-delimited bytes and opaque IDs. Keep Rust trait objects, layouts, futures, unwinding and allocator ownership inside their defining module. |
| Lifetime | A borrowed slice lasts one call. A retained native buffer has one owner and a release operation on that owner. Check lengths, alignment, instance, generation, capability and resource kind. |
| Work | Short calls complete inline. Long operations return a job ID with poll, wake, cancel and release. Cancel requests termination. A terminal completion proves resources can be released. |
| Errors | Map errors to stable categories with an owned diagnostic, retry guidance and last verified position where relevant. Contain unwinding at entry points. A native crash can still terminate the process. |
| Concurrency | Serialize operations on a mutable session. Reject double finish and use after close. Dispatch callbacks outside storage locks. Apply per-instance limits to jobs, handles, bytes, CPU and retention. |

A capability is an instance-scoped grant to a specific operation on specific
resources. Resolve it at activation or session open. Keep registration,
lookup and callbacks off the foreground commit path. Each handle must expire
on session close or generation change. Deny reuse by another guest.

| Capability | Caller can request | Host retains |
| --- | --- | --- |
| Image export | Open, read bounded chunks, close | Selection, pinning, physical version and decision consistency |
| Image install | Stage a manifest and chunks, verify, select | Target lock, validation, local KV reconstruction and atomic publication |
| WAL source | Open at a continuation token, read complete groups, release | History checks, retention limit and expiry |
| Recovery | Import a batch, advance to a limit, query progress | Durable resume token, contiguous replay, snapshot admission and recycling |
| Role administration | Submit a separately authorized handoff request | Exclusive writer evidence, durable generation, sealing and promotion |
| RPC | Register an approved method, open a peer stream, exchange bounded frames | Endpoint policy, authentication, connection budget, cancellation and flow control |

A passive query only needs a snapshot. A backup reader cannot install an
image or request promotion. A replication receiver has no authority to
publish arbitrary progress. The RPC package has no implicit storage grants.
Keep the control record and storage handles out of guest memory.

## RPC as an optional provider

Start with a separately packaged Tokio and Tonic implementation. Compare
throughput, CPU per byte and peak memory with local streaming before deciding
whether a second transport is justified. The legacy
[RPC crate](https://github.com/oceanbase/seekdb/blob/c7a117159618f16abec2776ae5d70be5be19f173/rust/legacy/rpc/src/lib.rs)
provides examples of streaming, TLS and channel caching. Replace its
process-global runtime, fixed wallet locations and legacy LS messages with
instance-owned resources and the new protocol. Leave the old workspace
excluded.

The RPC provider owns a single runtime, bounded connection pool and explicit
listener configuration per instance. A client-only installation opens no
listener. Require authenticated peers and authorize methods per dataset.
Bind peer identity to the configured trust policy. Apply deadlines,
per-stream credits, frame size limits, cancellation, fair scheduling and
separate capacity for control traffic. Keep generated Tonic services and
Protobuf objects inside the transport adapter. Expose versioned method IDs
and bounded frames to packages. The feature package owns each message schema.

| Replication operation | Protocol obligation |
| --- | --- |
| Open export | Negotiate protocol and storage format, dataset, history and segment size. Return a manifest ID, consistent cut, continuation token and lease expiry. |
| Fetch chunks | Stream chunks identified by manifest and ordinal. Resume only after checking the manifest and chunk digest. |
| Follow WAL | Start from a verified group boundary. Stream complete groups with source position, SCN, padding and bytes. Reassemble bounded fragments before import. |
| Report progress | Acknowledge the receiver's durable resume token. Report applied and readable positions separately for diagnostics. |
| End export | Release resources explicitly on success, cancellation or lease expiry. Lost replies are safe to retry by generation and operation ID. |

A transport timeout does not prove that a remote mutation failed. Retry only
idempotent operations or query their recorded completion. Reject unknown
history and mismatched predecessor data. A new source must prove the same
prefix. Restrict acknowledgments to the current authenticated session.
Throttle or disconnect slow consumers before exceeding retention budgets.

```text
Control    replication workflow -> open stream -> status and progress
Payload    source WAL -> native buffers -> RPC -> native buffers -> local WAL
Replay     local WAL -> recovery driver -> installed effects -> passive snapshot
```

When the receiver runs out of credits it stops polling the transport.
End-to-end cancellation must also release any outstanding source export pin.
Use bounded copies where required for framing or persistence. No zero-copy
guarantee is assumed.

## Wasm as an optional provider

Preserve the current component model. Distinguish two profiles.

- **SQL execution.** Keep `CREATE EXTENSION`, language binding, privilege
  checks, digest validation, NULL semantics and scalar signatures in SQL.
  The optional provider owns compiled components and per-statement executions.
  Preserve the existing fuel and memory limits and denial of ambient WASI,
  filesystem and network imports. Stored function definitions remain readable
  without the provider. Binding or invoking one then reports the unavailable
  capability. Restoring a catalog never installs executable code.
- **System workflows.** Use a separate instance-scoped store, versioned WIT
  imports and explicit administrator grants. Provide typed operations such
  as scheduling a backup, choosing an allowed upstream, advancing to a
  requested limit or reading status. A guest can pass a stream handle to a
  native operation. WAL and tablet bytes stay on the native path. Limit fuel,
  memory, elapsed time, outstanding calls and retries. A trap cancels the
  workflow and releases its leases after native work stops.

In both profiles cache compiled code by verified digest and runtime
configuration. Keep mutable execution state private. A user-defined SQL
function cannot call the system workflow imports. Keep the official backup
and replication workflows usable with the Wasm package absent.

## Delivery and acceptance

Each step must leave a working native server. Keep changes to behavior and
structural refactoring in separate commits. Advance only after the stated
observable result. Start with the engine work and use the first real local
backup to determine the loader's minimum interface.

| Step | Work and proof |
| --- | --- |
| 0. Record the baseline | Record revision, toolchain, target, profile and allocator. Capture startup, clean shutdown, crash restart, DDL and transaction behavior and the size and performance measurements below. |
| 1. Separate recovery ownership | Keep the writable caller. Verify the same SQL results and crash recovery, and reject a forged completed prefix even when every WAL byte is durable. |
| 2. Export and install | Restore into an empty directory with the source gone. Test pending transactions, savepoints, index backfill, compaction during export, aborted DDL, missing chunks and restart during selection. |
| 3. Package local backup | Load the first native package. Reject incompatible versions and unauthorized installs. Cancel a blocked export and verify WAL recycling resumes. Restore without RPC or Wasm. |
| 4. Split providers | Move SQL Wasm behind its provider and independently add RPC. Test the same executable with each absent, installed but disabled, enabled and misconfigured. Test traps, expired handles and partial startup rollback. |
| 5. Archive and bounded restore | Recover before and after a transaction boundary. Prove no replay beyond the target after restart. Reject gaps, expired leases and divergent histories. |
| 6. Follow and promote | Run two PostgreSQL-wire servers. Check lagged reads, write rejection, checkpoints under load, reconnect, duplicate batches, disk exhaustion and crashes around every durable handoff step. Verify only one writer. |
| 7. Qualify releases | Repeat the baseline and downstream regression scenarios for each affected platform. Publish tested SHA, build inputs, measurements, failures and unverified cases. |

Use `./build.py check-arch` for workspace changes. Run native Rust behavior
tests and server integration through `tests/recovery/native_server.py`.
Port relevant cases from `tests/recovery/standby_transaction_checkpoint.py`
to that harness. Its old MySQL client and LS startup flags cannot validate
the Rust server. Check downstream startup, session read-only behavior, DDL,
commit, rollback, compaction, replay and restart when those paths change.
Keep fault tests under the existing test directories.

### Release measurements

Compare the baseline, new core, installed-but-disabled packages and enabled
packages on the same host, data, workload, concurrency, cache state,
durability and build settings. Keep raw results for repeated runs and report
variation. Account for separately shipped libraries as well as the executable.

| Check | Acceptance |
| --- | --- |
| Build graph and distribution | Inspect `cargo tree --locked -p server -e normal`, release artifacts and dynamic dependencies. The default server and default package exclude Wasmtime, Cranelift, Tonic, Prost and provider-only SDKs. Track stripped bytes and installation size. |
| Idle resources | Compare startup time, RSS, threads, sockets, background wakeups and retained WAL. Disabled packages add zero dedicated workers, listeners, periodic jobs, provider buffers or retention leases. |
| Foreground | Compare point reads, writes and mixed SQL throughput and p50/p99 latency. Verify no extension lookup or callback on commit. Establish numerical budgets from repeated baseline runs before changing the path. |
| Enabled behavior | Record backup throughput, export pin lifetime, replay lag, recovery time, memory, disk pressure and latency during capture and catch-up. Verify bounded usage and recovery after cancellation. |

Before implementation, agree on supported dynamic-loading platforms, package
trust provisioning, numeric performance budgets and the external fencing
authority for unplanned failover. Local recovery, offline restore and planned
handoff can be developed and verified independently of automatic failover.
