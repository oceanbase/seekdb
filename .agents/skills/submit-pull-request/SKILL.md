---
name: submit-pull-request
description: Prepare, submit, or update seekdb pull requests. Match the title, description and verification evidence to the main change, including features, fixes and refactors. Use for PR submissions and summaries. Use the code-review skill for reviews.
---

# SeekDB Pull Request Submission

## Choose the primary change first

Follow [the PR template](../../../.github/pull_request_template.md). Write
the body in Simplified Chinese unless the user requests another language.
Apply this decision to both new PRs and edits. Respect the user's stated
intent and check it against the diff and acceptance criteria. A branch
name, an old title or the most convenient failing example can mislead.

Choose one primary outcome. Use its prefix in the title and its headings
in place of `主要改动`. Keep `任务描述`, `验证` and `影响范围` focused on that
same outcome. Explain the value in the opening paragraph. Omit unused
sections and template comments.

- **Feature (`feat`)** — `新增能力` and `使用方式`. Lead with what a user,
  operator or caller can now do. Explain the key design choice and limits.
  Show one representative entry point and its observable result. Verify
  the intended use and an important boundary such as scope or restart.
- **Bug fix (`fix`)** — `根因` and `修复方案`. Identify the broken contract,
  trace one failing input and compare the same input before and after.
  Apply the bug-fix section below.
- **Refactor (`refactor`)** — `结构调整` and `行为边界`. Describe ownership,
  interfaces and dependency direction before and after. Name the behavior
  that must remain stable and the checks that establish it. Disclose any
  intentional behavior changes separately.
- **Other changes** — use a fitting prefix such as `docs`, `test` or `ci`
  and describe the deliverable under `主要改动`. Verify it directly.

For a mixed PR, summarize secondary changes briefly. Put regression
evidence for incidental fixes in `验证`. Only a fix needs a root-cause
section or a failing baseline. Keep the body short and move lengthy
evidence into a collapsible section when useful.

## Establish the Facts Before Writing

1. Read the linked issue, the full diff, the head SHA, and the changed
   implementation. Follow callers, callees, and serializers far enough to
   explain the mechanism; do not explain implementation from the title.
2. If the change has an associated Multica issue, include its link or
   identifier (for example, `SEEK-xxx`) in the Task Description section.
3. Use the work log to explain decisions and link evidence reviewers can
   access in `验证`. See [Keep a Log](../../../AGENTS.md#keep-a-log).
4. Distinguish previous measurements, current results, source-level
   inferences and unverified claims where applicable.
5. Keep the change focused. Do not expand a description task into code
   changes, full test runs, or unrelated fixes, and do not silently rewrite
   tests to make them pass.
6. If the user asks for a draft only, return the draft. If the user asked
   to replace or update the description, do it without asking again.

## Bug fixes only

Trace one minimal failing input through the relevant call chain.

1. **Trigger conditions:** platform and build, client version and mode, key
   configuration, data types, input, and execution stage. State whether the
   failure occurs at connect, execute, result return, or decode.
2. **Concrete entry:** file, class/method, and branch, with the necessary
   original code snippet.
3. **Parameters and actions:** the concrete parameters the method received,
   how it processed them, and the value, type metadata, length, or bytes it
   produced. Use a call/parameter/result table when it clarifies the trace.
4. **Error propagation:** the downstream consumer, its contract or check,
   how the actual input violates it, and the original error code or
   exception. Never present a client-side failure location as the
   server-side root cause.
5. **Fix correspondence:** the replaced calls and parameters, the new
   intermediate and final results, and why one edit is insufficient when
   coupled stages must change together.

Protocol, binary, JSON, and charset defects warrant byte-level before/after
comparisons; other defects show values, indices, branches, or state
transitions instead. Do not force byte examples where they do not exist.
Distinguish content length from packet length and character values from
numeric values. State unknowns explicitly; never invent parameters, calls,
or results.

Describe the reproduction in execution order. Run the same input on the
baseline and the fix with equivalent settings and compare the results.
When attributing a regression, distinguish the earliest observed failure
from the introducing commit. Verify the history before naming a PR.

## Verification for all types

- Record case names, versions, platforms, modes, and pass/fail/skip/block
  counts with key semantic assertions such as returned rows, order,
  warnings, byte round-trips, type tags, and session liveness. Selected
  cases passing are not a whole-suite pass, and "no error" is not full
  semantic verification.
- State whether upstream assertions were modified. DDL adaptations,
  dependency pins, and temporary workarounds must be disclosed, including
  whether they were removed.
- Explain any difference between verification build SHAs and the PR head:
  same tree, same patch-id, or the same patch applied. Never call them
  identical source without proof, and disclose cross-baseline comparisons.
- Keep builds, static checks, local runs, and CI separate. Do not claim CI
  is green without checking it live.
- Fill the template's visible `seekdb_test` field when the
  [downstream integration test policy](../../../AGENTS.md#downstream-integration-tests)
  applies. Record the case-update decision separately. Add the pipeline
  result or a specific skip justification, and mark unfinished validation
  as pending.
- In `影响范围`, identify the affected platforms and versions. Distinguish
  tested configurations from shared-code inferences. For migrations,
  record source and target versions and platforms separately.
- Commands must use explicit placeholders or safe inputs. Never include
  passwords, private keys, or internal machine addresses, and distinguish
  SSH ports from SQL ports.

## Prepare the Branch

1. Rebase onto the latest intended base branch. Use the user's target
   when specified, otherwise default to `upstream/master` or `origin/master`.
   Choose a focused branch name.
2. Use the established suites appropriate to the change and follow the
   repository testing rules in [AGENTS.md](../../../AGENTS.md).
3. Stage only intended files. Verify with `git diff --cached --check` and
   review the staged diff.
4. Follow the repository's [commit and push rules](../../../AGENTS.md#commit-and-push).
5. Run validation proportionate to the change before opening the pull
   request, and record exactly what ran.

## Create the Pull Request

1. Push the branch to the contributor fork or another authorized remote.
2. Use `type(scope): summary` and name the primary outcome. Check that
   the opening paragraph describes the same outcome as the title.
3. Write the body as UTF-8 Markdown in a temporary file based on the
   current template, then run `gh pr create --title ... --body-file ...`
   or the platform equivalent. Never pass a complex body through inline
   shell strings that can mangle backticks, newlines, or byte notation.
4. Re-read the rendered body. Verify the chosen sections, examples,
   links, linked issue, head SHA and intended base branch.
5. Report the pull request link, what was submitted, and what remains
   unverified.

## Update an Existing Description

1. Fetch and save the current title, body and head SHA for recovery.
   Reassess the primary change when rewriting. Preserve the scope of a
   body-only request and flag a conflicting title to the user.
2. Follow the user's instruction to append or replace the summary. When
   replacing, remove superseded summary sections so two conflicting
   descriptions cannot coexist.
3. Keep requested historical verification records, preferably in the
   collapsible details section, annotated with the baseline they belong to.
   Never present old runs as current results.
4. Write the updated body to a UTF-8 file and apply it with
   `gh pr edit --body-file` or the structured API equivalent.
5. Re-read after writing and verify the full text, code blocks, tables, and
   links. If someone edited concurrently, merge again instead of
   overwriting.
6. Report the pull request link and the completed change. Never describe a
   description update as rerunning tests.
