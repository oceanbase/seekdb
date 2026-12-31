# Project Agent Guidance

## License Headers

- Add the repository's standard OceanBase copyright and Apache 2.0 license header to every new database source file, including C/C++ headers and Rust sources.
- Scripts and build files, including Bazel files, do not require license headers.

## Naming

- Do not add project-name prefixes (`Seekdb`, `SeekDB`, or `seekdb_`) to new type or function names. Use namespaces or modules to distinguish names.
- New C++ classes, including interface classes, do not need the legacy `Ob` prefix.
- Keep the `I` prefix for interface classes. For example, use `ICacheMemoryGetter` instead of `ObICacheMemoryGetter`.
- Do not rename existing types only to remove the `Ob` prefix unless the task explicitly requires it.

## Module and Class Design

- New modules and classes must follow the Single Responsibility Principle (SRP), separation of concerns, and high cohesion with low coupling. Give each component a coherent responsibility and reason to change; separate responsibilities that evolve independently.
- Keep tightly coupled state transitions and their invariants together. Do not split a state machine merely to reduce class size, or judge a design by line count or method count alone.
- Apply SOLID where relevant: preserve substitution contracts, keep interfaces focused on their consumers, and separate high-level policy from concrete mechanisms. Prefer composition over inheritance used only for code reuse.
- Introduce abstractions for concrete responsibility boundaries, not speculative future requirements. Do not turn these rules into unrelated refactoring of existing code.

## C++ Headers

- Use `#pragma once` in new C++ header files instead of macro-based `#ifndef`/`#define` include guards.

## C++ Struct Initialization

- Initialize members of newly added C++ structs at their declarations, using brace-or-equal initializers. Do not use a constructor initializer list only to establish member defaults.

## Rust Module Layout

- Throughout the repository, put each Rust module's entry file alongside its child directory. For example, use `foo.rs` and `foo/bar.rs`. Do not add `mod.rs` files.

## Rust Toolchain

- Write Rust code for the version pinned in `rust-toolchain.toml`. Prefer language features and standard library APIs stabilized in that version or earlier when they simplify the implementation. Compatibility with older compilers is not required. Do not rewrite existing code solely to adopt newer features.

## Rust–C++ Interoperability

- Before designing, implementing, or reviewing a Rust migration or refactor, read and follow [Rust refactoring guidelines](https://github.com/oceanbase/seekdb/blob/c26bc2ba79beddf1f49f3b2be168f085d42f60e0/docs/developer-guide/en/rust-refactoring.md). This includes changes to C++ callers, CXX bridges, and build integration within that task.
- Use CXX (`#[cxx::bridge]`) for Rust–C++ interoperability in both directions.
- Extend the repository's existing CXX bridges and build integration; do not add handwritten C ABI bridges or another FFI framework for Rust–C++ calls.

## Product Compatibility and Design

- Unless a task explicitly states otherwise, all features target newly deployed clusters and do not require backward compatibility with previous product versions. This applies to persisted data and indexes, storage formats, interfaces, protocols, configuration, and observable behavior. Do not preserve legacy designs solely for compatibility or treat the absence of backward compatibility alone as a defect or migration blocker; evaluate new designs on their own correctness, simplicity, and maintainability.

### Weigh the cost of dialect compatibility

- Start with the user-visible contract. Protect query results and types, NULL and short-circuit semantics, data integrity, transaction effects, and errors or protocol details that clients rely on. Identify the affected workload before adding compatibility code.
- Prefer existing parser, binder, optimizer and executor mechanisms. Do not introduce a separate planning pass, duplicated evaluator, private cache or dependency solely to reproduce incidental behavior such as error timing in an unused expression, diagnostic wording, unordered row order or exact EXPLAIN rendering.
- Treat a difference between success and failure as observable. Check writes, side effects, transaction state and client retry behavior before accepting it. Document the tradeoff and a reproducer when exact compatibility is outside the agreed scope.
- Use upstream regressions as evidence. Keep their original expectations intact and report known differences separately. Never special-case a test or change unrelated behavior to obtain a passing result.

## Refactoring

- Pin what the code does.
- Change the structure.
- Prove the behavior did not change.

## Development Practices

### Keep a Log

- Keep a log of every action you take and the reason you took it.
- Report that log upon completion.

### Guard the Context Window

- Keep the main thread small.
- Send the bulk elsewhere, and keep the summary.

### Worktree Cleanup

- Confirm a worktree is unused before removal. Preserve evidence and
  update its links if it moves.
- Keep worktrees with uncommitted changes pending a decision.

### Commit and Push

- Commit often in small steps. Put prerequisites first.
- In every commit message, say why, what changed, and how you verified it.
- Push at the end.

## Code Review

- For pull request or diff review tasks, read and follow `.agents/skills/code-review/SKILL.md`.

## Pull Request Submission

- For pull request preparation, description, submission, and description-update tasks, read and follow `.agents/skills/submit-pull-request/SKILL.md`.

## Testing

- Do not add unit tests, including in Rust production crates, C++ code or CXX bridges.
- Extend an existing integration scenario through a production entry point. Use SQL, protocol and recovery suites for observable server behavior. Exercise independently consumed components together through their public APIs in Cargo integration targets.
- Keep private modules private. Do not add test-only production interfaces, mocks, or single-function tests under an integration path. Retain real server, storage and recovery checks when changing test structure.
- Use the established integration suites, mysqltest cases or actual execution for other components.
- Keep test-only and benchmark-only files out of `tools/`.
- Validate tool and script changes by running the relevant commands and inspecting their outputs or generated artifacts.

### Test Behavior, Not Implementation

- The test calls the code the way its user does and checks the result that user would see.
- If the test would still pass when every function returned nothing, throw it out.

### Mutation Testing

- Try focused mutation testing on supported code. Fill coverage gaps,
  catch surviving changes that affect behavior, and remove confirmed dead
  code.

### Downstream integration tests

Check the relevant `seekdb_test` cases when a PR can affect any behavior
below. The listed paths are examples.

- Variable definitions in `rust/runtime/variables/variables.yaml`, or code
  that changes a parameter's default, accepted values, or when it takes
  effect.
- Global or session variable definitions in
  `src/share/system_variable/ob_system_variable_init.json`, or variable
  initialization, assignment, inheritance, or reset in `src/sql/session/`.
- Changes related to internal tables, for example in `src/share/inner_table/`.
- SQL and client behavior such as syntax, results, warnings, error codes,
  execution plans, metadata, or protocol responses. Examples include
  `src/sql/parser/`, `src/sql/optimizer/`, `src/sql/engine/`, and
  `src/observer/mysql/`.
- Shared runtime behavior such as thread or coroutine startup and teardown,
  stack management, scheduling, synchronization, memory allocation, and
  resource limits. For example, trace changes in `src/oblib/lib/thread/` to
  their effects on instance startup, concurrent workloads, and shutdown.
- Critical runtime paths such as transaction commit and rollback in
  `src/storage/tx/`, MVCC in `src/storage/memtable/mvcc/`, compaction in
  `src/storage/compaction/`, and log replay in `src/logservice/replayservice/`.
  Check changes to ordering, concurrency, retries, timeouts, and recovery.
- Server startup, shutdown, or readiness, for example in
  `src/observer/ob_server.cpp`. Check changes to binaries, startup options,
  or deployment that affect how `seekdb_test` starts or connects to seekdb.

Decide whether existing `seekdb_test` cases need updates. If they do, preserve
assertions that still apply and link the test MR or commit in the PR's `验证`
section. If the cases need no update, name the cases or scenarios you checked
and explain why their assertions still apply.

Record the regression decision in `验证` even when the cases need no update.

- **Run the relevant regression jobs.** Link the `seekdb_test` pipeline and
  record the tested seekdb SHA, the jobs or cases that ran, and their results.
  Choose jobs that exercise the affected behavior. Record relevant platforms
  and runtime conditions. If the tested SHA differs from the PR head, show
  that the tested source and relevant build inputs match the current head.
- **Request a skip.** Name the affected behavior and the cases you checked.
  Explain why the available jobs are unnecessary or cannot exercise that
  behavior. If you rely on an equivalent test, link its result for the same
  behavior, revision, and runtime conditions. State any remaining coverage gaps.

Mark missing access, a queued run, or an infrastructure failure as pending.
Ask a maintainer with access to help when needed. Reviewers must verify the
test result or confirm the skip justification before approval.
