# Engineering guide

**The directory structure is the architecture.** Start with the smallest end-to-end behavior. Keep ownership in its layer; remove obsolete paths instead of adding compatibility shims or speculative abstractions. Check existing dependencies before adding a library or reimplementing it.

## Repository map

```text
.
├── apps/                    Applications and workspace tools
│   ├── browser-extension/   Chrome DevTools bridge
│   ├── desktop/             React console and Tauri desktop shell
│   ├── mobile/              Tauri mobile companion
│   ├── remote-proxy/        Remote workspace HTTP proxy
│   ├── semantic-mcp/        Workspace search CLI and MCP server
│   └── workspace-symbols/   Cursor extension for local and SSH workspace search
├── crates/                  Shared Rust libraries
│   ├── remote-link/         Encrypted desktop/mobile messaging
│   └── semble-core/         Workspace indexing and hybrid retrieval
├── server/                  Cursor backend, providers, management API and SQLite store
├── protocols/cursor/        Source protobuf definitions
├── support/                 Protocol tooling and benchmarks
├── docs/                    Operator guides and release notes
├── images/                  Project documentation images
├── .agents/skills/          Area-specific contributor instructions
├── .pi/plans/               Project planning notes
└── .github/                 CI, release workflows and repository gates
```

## Development and verification

- See [local development](README-CN.md#本地开发) and the [Makefile](Makefile). Run `make check` before declaring a change complete; do not duplicate its command list here.
- [Repository gates](.github/scripts/) check module headers, SQL projections, migrations, dependencies, tool assets, versions and documentation. [CI](.github/workflows/ci.yml) also checks platform builds/lints, generated locales and dependency advisories.
- Start each behavior change with a failing test named after the user-visible rule. Ship it with the fix. Test missing dependencies, partial failures, concurrency and restart recovery where applicable.
- For plugin changes, run the plugin's own Deno tests. For storage changes, measure row counts and file size on a real database copy before and after. Report unrelated failures separately; do not fix them incidentally.

## Code and communication

- Open Rust modules with a one-line `//!` responsibility. Comments explain why; use English in the server. Errors name the failing thing and constraint. Extract common logic after the second copy.
- For a stored shape change, migrate once and read only the new shape. Keep components modular; do not move behavior across layers without explaining the new boundary.
- Frontend copy uses `t()` with a Chinese source literal. Generate the source locale and update English and Portuguese in the same change.
- Lead with the outcome, in the user's vocabulary. Explain architecture with annotated directory trees and data-flow diagrams: distinguish current from proposed, list moved/merged/split/deleted modules, and show input, ownership, loops, persistence, output and extension points.
- Explain state and concurrency before/during/after, including resume versus a new lifecycle. When discussing size, measure current code, mark estimates, and specify whether counts include tests, generated code and blank lines.

## Area skills

Read the matching [skill](.agents/skills/) before editing; its area rules take precedence.

| Area | Skill |
|---|---|
| Provider history, prompts, checkpoints, compaction | `cursor-prefix-stability` |
| Schema, migrations and store queries | `database-schema` |
| React/Tauri desktop frontend | `frontend` |
| Localization | `i18n` |
| Floating overlays | `floating-ui` |
| Model dropdowns | `model-selection` |
| Releases | `release` |
