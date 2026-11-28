# RockCode

**Rust-first autonomous coding and engineering platform.**

RockCode is being designed as one reusable agent engine powering Windows Desktop, Web, CLI, and local/remote execution. It combines multi-agent orchestration, extensible tools and plugins, coding workflows, workspace isolation, and remote workers behind shared contracts.

> **Project status:** M1.1–M1.6 backend foundations are merged to main. M1.7 adds the transactional SQLite storage adapter for sessions, events and approvals; Ubuntu CI is green and the Windows gate is in its final checks. M1.8 adds durable session APIs, checkpointed approval resume and restart reconciliation, currently under CI review on a stacked branch. Workspace mutation, terminal execution, OS sandbox enforcement and Desktop/Web applications remain unimplemented.

## Product surfaces

- **Desktop:** Windows-first Tauri 2 application with a React interface.
- **Web:** React + Vite control center for local and remote RockCode servers.
- **CLI/TUI:** Rust client using the same session and protocol contracts.
- **Agent Server / Workers:** Headless Rust runtime with local, container, and remote execution backends.

## Architecture principles

1. **One engine, multiple clients.** Agent loop, session lifecycle, tool dispatch, policy, context management, and persistence semantics live outside the UI.
2. **Rust-first runtime.** The kernel, orchestration, server, execution control, and security-sensitive boundaries are implemented in Rust.
3. **Local-first, remote-ready.** Single-user desktop mode works locally; remote mode adds identity, multi-user isolation, durable jobs, and worker orchestration.
4. **Policy is not a sandbox.** Permission decisions and OS/container isolation are independent enforcement layers.
5. **Explicit contracts.** Versioned HTTP APIs, event schemas, SDKs, plugin ABI, and persistence migrations are treated as product interfaces.
6. **Composable extensions.** Capability-scoped WASM/WIT plugins, MCP integrations, skills, and provider adapters extend the platform without coupling the kernel to implementations.

## Visual concept — Desktop application

The poster below is an **early visual direction**, not a screenshot of an implemented application. It communicates the intended RockCode identity: Industrial Grunge × Manga Linework × Funky Gen-Z, using the Moonframe Moonpunk visual foundation.

![RockCode desktop visual concept](assets/concept/rockcode-desktop-poster.jpg)

[Open the poster asset](assets/concept/rockcode-desktop-poster.jpg)

## Specification pack

The current architecture baseline is maintained in [`docs/specs/`](docs/specs/):

| Document | Purpose |
|---|---|
| [01 — Feature Parity Matrix](docs/specs/01-feature-parity-matrix.md) | Evidence-oriented comparison of upstream coding-agent projects and target capability tiers. |
| [02 — Gap Analysis](docs/specs/02-gap-analysis.md) | Missing capabilities, risks, priorities, acceptance criteria, and implementation gates. |
| [03 — Final Architecture Specification](docs/specs/03-final-architecture-specification.md) | Proposed system architecture, Rust crate boundaries, domain model, protocol, storage, execution, plugins, security, clients, and roadmap. |
| [04 — UI Design System](docs/specs/04-ui-design-system.md) | Industrial grunge × manga linework × funky Gen-Z direction, Moonframe integration, skins, layout, interaction, accessibility, motion, and visual QA. |
| [05 — UI Package Architecture](docs/specs/05-ui-package-architecture.md) | Moonframe dependency, RockCode UI packages, component inventory, workbench, editor/terminal adapters, and UI implementation gates. |
| [M1.1 — Contract Validation Tooling](docs/specs/m0/M1.1-contract-validation.md) | Local and CI contract validation runner, pinned validators, positive/negative JSON fixtures, and GitHub Actions. |
| [M0 Architecture & Contracts](docs/specs/m0/README.md) | System context, crate boundaries, REST/WS protocol, domain invariants, threat model, platform matrix, Moonframe consumption, machine schemas, and POC gates. |
| [M1.5 — Safe Workspace Read Tools](docs/specs/m0/M1.5-safe-workspace-read-tools.md) | Read-only file/list tools, canonical path containment, symlink escape checks, sensitive-path filtering, and bounded output. |
| [M1.6 — Authenticated Read-Only Agent Execution](docs/specs/m0/M1.6-agentd-readonly-execution.md) | Local provider/runtime/workspace/policy integration through agentd and the experimental execute endpoint. |
| [M1.7 — SQLite Session, Event and Approval Storage](docs/specs/m0/M1.7-sqlite-session-event-storage.md) | Transactional local session/run/event/approval persistence and current resume limitations. |
| [Specification Pack README](docs/specs/README.md) | Scope, governing decisions, status, and limitations of the documents. |

## Local agent execution (experimental)

Configure the provider and workspace, then start the local daemon:

~~~powershell
$env:ROCKCODE_API_TOKEN = '<at least 32 characters>'
$env:ROCKCODE_PROVIDER_BASE_URL = 'https://api.openai.com/v1'
$env:ROCKCODE_PROVIDER_API_KEY = '<provider key>'
$env:ROCKCODE_MODEL_ID = '<model id>'
$env:ROCKCODE_WORKSPACE_ROOT = 'C:\\path\\to\\repository'
cargo run -p agentd
~~~

In another terminal, submit a request:

~~~powershell
$headers = @{ Authorization = "Bearer $env:ROCKCODE_API_TOKEN" }
$body = @{ prompt = 'Summarize the architecture and identify the main entry points.' } | ConvertTo-Json
Invoke-RestMethod -Method Post -Uri 'http://127.0.0.1:43170/v1/agent/execute' -Headers $headers -ContentType 'application/json' -Body $body
~~~

This experimental vertical slice exposes only `workspace.read_file` and `workspace.list_files`. It is synchronous and bounded to eight model turns and five minutes. It is not yet a durable session API or streaming UI; writes, shell, Git mutations and remote bind remain disabled.

## Durable local sessions (experimental)

The local daemon now stores sessions and event history in SQLite. By default, it uses the user's application-data directory on Windows or ~/.rockcode/rockcode.sqlite3 on Unix-like systems. Set ROCKCODE_DATABASE_PATH to select another database file.

Example requests after starting agentd:

~~~powershell
$headers = @{ Authorization = "Bearer $env:ROCKCODE_API_TOKEN" }
$session = Invoke-RestMethod -Method Post -Uri 'http://127.0.0.1:43170/v1/sessions' -Headers $headers -ContentType 'application/json' -Body (@{ title = 'Inspect repository' } | ConvertTo-Json)
$sessionId = $session.session_id
$body = @{ prompt = 'Summarize the architecture and identify the main entry points.' } | ConvertTo-Json
Invoke-RestMethod -Method Post -Uri "http://127.0.0.1:43170/v1/sessions/$sessionId/turns" -Headers $headers -ContentType 'application/json' -Body $body
Invoke-RestMethod -Method Get -Uri "http://127.0.0.1:43170/v1/sessions/$sessionId/snapshot?after_seq=0" -Headers $headers
~~~

Pending approvals are exposed by the session approvals endpoint. Submit a decision to POST /v1/approvals/{approval_id}/decision; the daemon persists the decision and resumes a checkpointed run when the whole approval batch is resolved. POST /v1/sessions/{session_id}/resume resumes a recoverable checkpoint explicitly.

This milestone still exposes only read-only workspace tools. Database files are local plaintext protected by filesystem permissions, not encrypted at rest. REST event replay is implemented; WebSocket streaming, remote PostgreSQL, workspace writes, shell execution, and OS sandboxing are not included.

## Initial technology direction

| Area | Proposed baseline |
|---|---|
| Core/runtime | Rust stable + Tokio |
| HTTP/WebSocket | Axum + Tower |
| Desktop | Tauri 2 + React + TypeScript |
| Web | React + TypeScript + Vite |
| CLI/TUI | Rust + Clap + Ratatui/Crossterm |
| Local persistence | SQLite |
| Remote persistence | PostgreSQL + S3-compatible object storage |
| Plugin runtime | Wasmtime + WebAssembly Component Model (WIT) |
| Observability | tracing + OpenTelemetry |

These are architecture proposals and are subject to proof-of-concept validation before production adoption. The shared UI foundation is the existing [Moonframe UI](https://github.com/bjo163/moonframe), with RockCode-specific composition packages documented in [04](docs/specs/04-ui-design-system.md) and [05](docs/specs/05-ui-package-architecture.md).

## Upstream research references

RockCode's research baseline studies these projects as references, not as codebases to merge wholesale:

- [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness)
- [OpenCode](https://github.com/anomalyco/opencode)
- [Goose](https://github.com/aaif-goose/goose)
- [Codex](https://github.com/openai/codex)
- [Drift](https://github.com/kylepelham/Drift)
- [Agent Code](https://github.com/avala-ai/agent-code)
- [OpenHands Agent Canvas](https://github.com/OpenHands/OpenHands)
- [OpenHands Software Agent SDK](https://github.com/OpenHands/software-agent-sdk)
- [OpenHands Automation](https://github.com/OpenHands/automation)

Upstream features, release status, licensing, and security posture must be revalidated against exact commits before code is adopted. The parity matrix records the audit snapshot and evidence limits.

## Development status

- [x] Initial upstream architecture research
- [x] Feature parity matrix
- [x] Gap analysis
- [x] Proposed final architecture specification
- [x] M0 system, domain, protocol, security, platform and UI dependency contracts authored
- [x] Contract validation tooling committed; main workflow green
- [x] Rust workspace, server bootstrap and typed health/capabilities protocol scaffolded
- [x] Authenticated loopback bootstrap and deterministic runtime lifecycle tests merged to main
- [x] Provider-neutral completion request/response contracts merged to main
- [x] OpenAI-compatible HTTP gateway adapter merged to main with env-based secrets, loopback-only HTTP and HTTPS for remote providers
- [x] Structured tool-call contracts and OpenAI-compatible request/response mapping merged to main
- [x] Bounded runtime orchestration with JSON Schema validation and approval-safe tool batches merged to main
- [x] Safe read-only workspace file/list tools merged to main (PR #5)
- [x] Authenticated `agentd` endpoint wired to provider, runtime, read-only tools and explicit policy merged to main
- [x] Transactional SQLite session/run/event/approval persistence adapter implemented (PR #7 CI review)
- [x] Durable transcript/checkpoint persistence, approval resolution and restart recovery wired into local agentd (M1.8 CI review)
- [ ] Workspace write/patch tools and terminal execution behind approval and OS sandbox
- [ ] SQLite sessions, event replay and storage
- [ ] Windows sandbox and isolated execution workers
- [ ] Desktop Tauri + React workbench and Web client

No third-party source code has been copied into this repository as part of the initial specification upload.
