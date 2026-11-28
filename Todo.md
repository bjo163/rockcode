# Todo

Single work queue for this repository. Roadmap sections in docs/specs/ and GitHub
issues are reference mirrors, not the queue. Keep main releasable: every completed
item must have code evidence and a passing required CI run.

| # | Milestone | Item | Status | Notes |
|---|---|---|---|---|
| 1 | M1.1 | Contract-validation tooling | complete | Strict contract validator merged to main. |
| 2 | M1.2 | Authenticated loopback server bootstrap and typed health/capabilities | complete | PR #1 merged; versioned v1 routes, bearer auth, loopback bind and typed SDK. |
| 3 | M1.2 | Deterministic runtime lifecycle tests | complete | Success/cancellation tests pass on Ubuntu and Windows. |
| 4 | M1.3 | Provider-neutral completion contracts and OpenAI-compatible gateway | complete | PR #2 merged; env-configured secrets, HTTPS for remote provider URLs and 90s timeout. |
| 5 | M1.4 | Structured tool-call contracts and bounded orchestration | complete | PR #4 merged; JSON Schema validation, max 16 turns, cancellation and all-or-none approval boundary. |
| 6 | M1.5 | Read-only workspace file/list tools | complete | PR #5 merged; canonical containment, symlink escape rejection, sensitive-path filters and bounded output. |
| 7 | M1.6 | Authenticated local agentd execution endpoint | complete | PR #6 merged; provider → runtime → read-only tools, max 8 turns, five-minute timeout, loopback only. |
| 8 | M1.7 | SQLite session/run/event and approval persistence adapter | in-review | Transactional SQLite migrations, durable event sequence/replay, approval state machine, UTC expiry, restart reconciliation, session context. |
| 9 | M1.8 | Local session APIs and persisted approval resumption | in-review | Session CRUD/list, turn execution, snapshot/events REST replay, approval list/decision, JSON continuation checkpoint, policy revalidation and restart resume. |
| 10 | M1.9 | Workspace write/patch tools | queued | Diff preview, path/symlink safety, approval gate, audit trail; no arbitrary writes before verified boundary. |
| 11 | M1.10 | Terminal execution and OS sandbox | queued | Separate approval, process lifecycle, environment filtering, enforceable Linux/Windows sandbox; fail closed if unavailable. |
| 12 | M1.11 | Tauri Desktop + React workbench | queued | Windows-first project picker, transcript, task activity, diff, settings and runtime connection. |
| 13 | M1.12 | Packaging, updates and release gates | queued | Installer, signatures, update/rollback, SBOM, provenance and cross-platform smoke tests. |

## Acceptance rules

- Each task is small, testable, committed with implementation and tests.
- A specification or placeholder crate is not implementation evidence.
- Rust CI must pass on Ubuntu and Windows; contract validation must pass when contracts/docs change.
- cargo deny is a strict required gate; do not suppress advisories, source checks or license findings.
- SQLite is isolated to rockcode-storage; the kernel/runtime must not import database drivers.
- Policy decisions and OS/container sandbox enforcement remain separate.
- Database content is local plaintext in this initial mode; never claim encryption-at-rest.
- Never merge a red or unverified change into main.
