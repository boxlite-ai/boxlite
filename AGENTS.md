# BoxLite agent instructions

## Project Overview

- [README.md](./README.md) — features, quick start, supported platforms
- [docs/concepts/README.md](./docs/concepts/README.md) — how BoxLite works: boxes, images, storage, networking, security
- [sdks/python/README.md](./sdks/python/README.md) — Python SDK (3.10+, PyO3 bindings, async API)
- [sdks/node/README.md](./sdks/node/README.md) — Node.js/TypeScript SDK (18+, napi-rs bindings)
- [sdks/go/README.md](./sdks/go/README.md) — Go SDK (1.24+, CGO + prebuilt native library)
- [sdks/c/README.md](./sdks/c/README.md) — C SDK (C11, cbindgen FFI, Simple + Native API)
- [src/cli/README.md](./src/cli/README.md) — `boxlite` CLI quick start and commands reference
- [docs/reference/README.md](./docs/reference/README.md) — SDK API references (Python, Node, Rust, C) and CLI reference

## Tech Stack

- [docs/contributing/architecture/README.md](./docs/contributing/architecture/README.md) — runtime components, SDK bindings, and the source map

## Project Structure

- [CONTRIBUTING.md](./CONTRIBUTING.md#project-structure) — directory layout
- [docs/contributing/architecture/README.md](./docs/contributing/architecture/README.md) — component architecture

## Documentation

- [CONTRIBUTING.md](./CONTRIBUTING.md#documentation) — where each doc goes; place every new or moved doc by its rules.

## Common Commands

- `make help` — list all targets ([Makefile](./Makefile))
- Always use `make` targets for build, test, lint, format, setup, and distribution. Do not run `cargo`, `npm`, `python`, `go`, or `cbindgen` directly when a make target exists — the Makefile encapsulates correct flags, cross-compilation, environment setup, and ordering.

## Code Style

- [docs/contributing/development/rust-style.md](./docs/contributing/development/rust-style.md)

## Commit & PR Messages

- [CONTRIBUTING.md](./CONTRIBUTING.md#commit--pr-messages) — the local commit rules and concise PR-description guidance.

## Local Exemplars

- High-cohesion facade (the shared Design rule's exemplar here): [`ImageManager`](src/boxlite/src/images/manager.rs) exposes `new`/`pull`/`list`/`load_from_local` and hides `Arc<ImageStore>`, blob sources, and manifest handling.
- Facade exception — stateless utilities: [`jailer/common/`](src/boxlite/src/jailer/common/) async-signal-safe helpers.

<!-- agent-tooling:guidance:begin rev=759f2639c0ed sha256=8c36ece65108 -->

> Managed by **boxlite-ai/agent-tooling** — do not edit between the markers. Change `plugins/boxlite-agent-tooling/guidance/workflow.md` there, then rerun `./.agent-tooling/install.sh` here.

## Workflow

Every change goes: understand → research → design → implement → test → verify.

Apply the `boxlite-clean-code` skill for design, implementation, refactoring, and maintainability review.
Apply the `boxlite-frontend-engineering` skill to web UI design or code.

MANDATORY: File all agent-tooling issues from any consumer in [upstream GitHub Issues](https://github.com/boxlite-ai/agent-tooling/issues).

### Progression

A passed stage starts the next one; never ask whether to continue.

| When | Next, without asking |
| --- | --- |
| The edit gate requires a design | Research, write, register and audit it |
| The design audit records PASS and advice is recorded | Start implementing |
| Implementation is finished and its checks pass | Commit and push |
| The commit and push audits record PASS and the push succeeds | Open a draft PR |

Pause only when:

- A gate asks for a human choice: a stopped audit loop, an API compatibility decision, or a disclosure approval.
- A recorded advice item would change the design's approach or scope.
- The next action is destructive or cannot be undone.
- The request cannot answer a requirement that changes the result.

Report design advisories and advice in the final reply and the PR; adopt an item only after the human accepts it.

### Understand

- Read this file, the nearest README/CONTRIBUTING, relevant docs, and the actual source before editing.
- Reproduce-before-fix: when fixing a bug, write the failing test first, observe it fail, then fix.
- If docs and code disagree, record the conflict and ask before assuming the architecture.

### Research and design

Apply the `boxlite-design-doc` skill before implementation.

### Documentation (every PR)

- Every PR, including drafts, must add or update meaningful project docs; prefer existing docs.
- Explain changed behavior, usage, contracts, or maintenance, including refactor rationale.
- Link the changed section and check it against the final diff.
- Investigation notes and review evidence never count as project docs. Design links, PR summaries, file lists, formatting, and token edits alone do not count.

### Implement

- Calculate paths from known roots; never assume them.
- Complete setup before irreversible operations.
- Never commit secrets; validate before SQL/shell/URL/path/HTML/prompt construction; avoid shell execution with untrusted input.
- Don't paste long excerpts from books, tickets, or logs into source comments.
- Add dependencies only when they materially reduce risk or complexity.

#### PR size and decomposition

| Case | Rule |
| --- | --- |
| Target | Prefer 100–200 added code lines; 400 is a guideline, including drafts |
| Measure | Estimate before coding; measure against the intended base before every PR creation/update |
| Count | Source, scripts, configuration, generated code, and unfamiliar files |
| Exclude | `*.spec.ts`, `*_test.go`, `tests` directories, recognized documentation, data/assets, and lockfiles |
| Above 400 | Decide yourself by the size gate's rules: keep the PR whole or split it; an explicit user instruction wins |
| Keep whole | Retry the same command; for a new PR, first state the reason in its description |
| Split | Tested PRs under one tracking issue, native GitHub stacks for dependencies; follow the installed plugin's `.agents/prompts/pr/split-pr-tracking-issue.md` |
| Cannot decide | Ask once only when instructions conflict or a missing requirement decides it; keep the PR whole as a draft without waiting |

### Test

Classify each behavioral claim against its base contract:

| Claim | Proof |
| --- | --- |
| Fixes to existing behavior, including through new APIs/wrappers | Keep defect proof, below |
| New entry points over unchanged, correct dependencies | New-contract proof; dependency reuse alone is not a fix |
| Wholly new contracts | Verify base/source evidence of no equivalent prior contract; run positive, negative, and boundary tests against the implementation; mark full-revert defect proof not applicable with a reason; new security APIs also need allowed/denied checks at real security boundaries |
| Mixed changes | Apply both standards, defect proof and new-contract proof, per claim |

#### Defect proof

For each test added with a fix, run these steps manually, in order:

1. Revert **every** production change: restore every non-test file to its pre-fix state; only the test remains.
2. If API, signature, or schema changes prevent compilation or reaching the defect check, keep production reverted.
3. In that case only, add the smallest temporary test-only compatibility adapter for the old contract.
4. The test-only compatibility adapter may adjust setup or invocation only; it must not implement the fix, alter the defect check, or become the failure signal.
5. Run the test: it must reach the defect check and fail for the original bug; log the failure signal (assertion, hang, panic).
6. If no adapter preserves the signal, stop and report the blocker.
7. Remove the adapter, restore all production changes, and rerun: the test must pass.

- **Partial reverts, mental simulation, and assumed failure are cheating.**
- Without the failing run, a pass cannot prove the test catches the bug or the fix is necessary.

#### API contracts

- OpenAPI files matching `*openapi*.yaml` require the installed plugin's `guidance/api-compatibility.md`; new optional SDK parameters need local before/after request tests.
- For those files, explain breaking/default changes, recommend GitHub issue discussion, and require explicit user confirmation to skip the gate.

#### Test rules

- Missing APIs, compilation errors, and setup errors never reproduce a defect.
- Test data must come from production code under test, across a boundary where behavior can fail.
- Asserting on a value built entirely by the test proves nothing, for example a substring the test itself inserted.
- Add or update tests when behavior changes around branching, parsing, retries, security checks, or boundaries.
- Focus tests on the reason for the change, and test project code, not just stdlib or frameworks.
- Fix the code; never weaken a test to force a pass.

### Cross-cutting (apply at every phase)

- Never create temporary files in the repository, even in ignored directories. Use a private temporary directory outside the repository for one-off scripts, tests, logs, and drafts.
- Never create, stage, or commit investigation Markdown, before/after screenshots, recordings, or other review evidence in the repository, even under `docs/`. Summarize findings in the PR body within disclosure limits.
- Verify external findings against the working tree with `git grep` and `git diff` before acting; reviews, lint, and PR comments may reference stale code.
- Fix every evidenced site of the same defect in one pass; do not speculate.
- Different nearby defects are adjacent work; one site does not resolve a systemic bug.
- When behavior changes, remove superseded code, comments, prose, old-contract tests, and broken references in the same change. Comments describe the current contract for a reader at HEAD: no legacy comments or removal narration ("no longer", "was removed", "now requires"). "Deprecated", "legacy" or a compatibility reason may explain a current API, state or behavior.
- Search all replaced terms, not just edited files; contradictory prose misleads readers.

Scope:

- Stay inside the ask: do and discuss only what the request needs; "drop X" means drop X.
- File adjacent bugs, cleanup, or topics in a GitHub/Linear issue or docs note; mention them in one closing line, never a change or section.
- If SessionStart supplies a follow-up queue, record verified unresolved findings there. Acknowledge the exact pending revisions before Stop, including an empty list.

### Disclosure

- Run required design, commit and push reviews without a disclosure prompt. Configured auditors, advisors and referees may receive their assigned inputs, including retries.
- Public artifacts and other delegates need public evidence or disclosure approval for the exact content and destination.
- This covers private messages, memory citations, local paths, internal context, and paraphrases.
- Omit uncertain material.
- Edits invalidate approval, except revisions a typed gate choice covers as its message states; task authorization and hook passes grant none.
- Exception: ledger issues the post-push hook files in the audited repository need no per-post approval; the hook posts only privacy-scanned text linking pushed code.

### Communication

- Apply the `boxlite-research` skill before asking decision questions.
- Apply the `boxlite-writing` skill.
- Apply `boxlite-pr-preparation` for every PR, including drafts and description edits.

<!-- agent-tooling:guidance:end -->
