# Rust architecture decisions and work queue

Scope starts at `6e02ba2709`. Preserve client-visible behavior, on-disk formats and
the independent builds outside the product workspace. See [workspace boundaries](README.md)
for the ownership map and executable checks.

## Progress

| Area | Change | Evidence required before closing |
| --- | --- | --- |
| Workspace | Unify repeated dependency declarations and local paths | Locked graph, per-target features, rejection of a divergent manifest |
| Configuration | Derive setting metadata, parsing and display from one declaration | Setting boundary and round-trip tests, server settings queries |
| SQL binding | Resolve declarations and validate input consistently | Type modifiers, arrays, typed records, diagnostic positions |
| Persistence | Identify shared rules across read and write paths | Existing bytes, corruption handling, recovery tests |

## Decision record

### 1. Keep policy separate from actual dependencies

Cargo owns resolved package identities, targets, features and edges. The
architecture checker owns grants to use and expose types. An unused grant can
be necessary for types received via an intermediate crate. Inferring grants
from today's imports would silently approve new dependencies. Maintaining a
second list of actual edges in documentation would require unrelated edits
every time an agent changes a manifest. Derive the graph directly from Cargo.

### 2. Inherit shared versions, keep features with their consumers

A dependency used by multiple packages has one version requirement at the
workspace root. Keep single-consumer external dependencies at their point of
use. Declare internal paths once at the root. Keep platform conditions, optional
flags and consumer-specific features in each package. This avoids enabling the
PostgreSQL driver in clients that only need interval arithmetic.

## Work queue and decision boundaries

- Validate ownership changes against the real server and against the smallest
  affected package. Workspace feature unification can hide missing features.
- Preserve distinct SQL semantics for conversions that depend on the session
  time zone and for sort orders that use different operator families.
- Confirm product expectations before changing the difference between the
  startup option whitelist and the set of settings printed by help.
- Require a consumer and build inventory for the archived CXX targets before
  considering their retirement. Exclusion from Cargo alone does not retire a caller.
