# Todo

Single work queue for this repository. Roadmap sections in docs/specs/ and GitHub
issues are reference mirrors, not the queue. Keep main releasable: every completed
item must have code evidence and a passing required CI run.

| # | Milestone | Item | Status | Notes |
|---|---|---|---|---|
| 1 | M1.1 | Contract-validation tooling | complete | Strict contract validator merged to main. |
| 2 | M1.2 | Authenticated loopback server bootstrap and typed health/capabilities | complete | PR #1 merged; versioned v1 routes, exact bearer check, loopback-only bind and typed SDK. |
| 3 | M1.2 | Deterministic runtime lifecycle tests | complete | Success and pre-cancelled run tests pass on Ubuntu and Windows. |
| 4 | M1.3 | Provider-neutral completion contracts | complete | PR #2 merged; canonical message roles, completion request and response types. |
| 5 | M1.3 | OpenAI-compatible gateway adapter | complete | PR #2 merged; HTTPS via native roots, loopback-only plaintext, env configuration, 90s timeout and response parsing. |
| 6 | M1.4 | Structured tool-call types and OpenAI-compatible wire mapping | complete | PR #4 merged; provider-neutral tool definitions/calls/results and duplicate/JSON validation. |
| 7 | M1.4 | Bounded runtime orchestration and policy decisions | complete | PR #4 merged; max 16 turns, cancellation, JSON Schema validation, batch approval boundary and default deny/approval behavior. |
| 8 | M1.5 | Read-only workspace file/list tools | complete | PR #5 merged; canonical path containment, symlink escape rejection, credential-path filtering, 512 KiB read and 200-entry listing limits. |
| 9 | M1.6 | Read-only policy and authenticated agentd endpoint | in-review | Provider → runtime → workspace tools; 20k prompt, 64 KiB body, eight turns, five-minute timeout and loopback-only HTTP. |
| 10 | M1.7 | Durable sessions, event persistence and approval resumption | queued | SQLite migrations, event sequence/replay, resumable pending approvals. |
| 11 | M1.8 | Workspace write/patch tools and terminal execution | queued | Explicit approval, path containment, diff preview, audit events and OS sandbox enforcement. |
| 12 | M1.9 | Windows sandbox and isolated workers | queued | No arbitrary shell before enforced OS isolation and adversarial tests. |
| 13 | M1.10 | Tauri Desktop + React workbench | queued | Windows-first UI, project picker, transcript, task activity, diff, terminal and settings. |
| 14 | M1.11 | Packaging, updates and release gates | queued | Installer, signed binaries, upgrade/rollback, SBOM, provenance and release smoke tests. |

## Acceptance rules

- Each task is small, testable, and committed with its implementation and tests.
- A task is not complete because a specification or placeholder crate exists.
- Rust CI must pass on Ubuntu and Windows; contract validation must pass when contracts/docs change.
- cargo deny is a strict pinned required gate; do not suppress advisories, source checks or license findings.
- Never merge a red or unverified change into main.
