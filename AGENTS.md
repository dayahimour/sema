# AGENTS.md — Working on Sema

Welcome. This repository holds the specification and implementation of **Sema**, a Pure Rust local multi-agent coordinator, resource guard, and handoff engine.

## Mandatory Reading Before Implementation

Before writing code or making architectural changes, read:
1. `docs/VISION.md` — Understand the exact problem and design philosophy.
2. `docs/ARCHITECTURE.md` — Understand the crate layout, IPC model, SQLite schema, lease semantics, and resource guard.
3. `docs/MCP_SPEC.md` — Follow the exact MCP tool names, payloads, and conflict contracts.
4. `docs/INTEGRATIONS.md` — Understand how `sema init` integrates with Antigravity, Claude Code, Cursor, Codex, OpenCode, and hooks.
5. `docs/ROADMAP.md` — Check which milestone is currently active and follow the phased plan.

## Core Technical Constraints

- **Pure Rust Only:** No Node.js, Python, Electron, or heavy runtime dependencies. Ship as a single statically-linked (or minimal-dependency) Rust binary named `sema`.
- **Toolchain:** Rust stable (installed locally at `~/.cargo/bin/rustc`, edition `2024` or `2021` — confirm `cargo --version` before scaffolding).
- **Low Footprint:** The background daemon must stay lightweight (target < 15 MB RAM idle, near-zero idle CPU).
- **No Unbounded Locks:** Every file lease and heavy-job slot MUST have a TTL, heartbeat renewal, and automatic expiration/reaping on process death.
- **Local-Only Security:** IPC uses Unix Domain Sockets (Linux/macOS, permissions `0600`) or Named Pipes (Windows). Any local HTTP dashboard binds strictly to `127.0.0.1`.
- **Atomic & Concurrent Storage:** Use SQLite in `WAL` mode with explicit transactions and `busy_timeout` so concurrent operations never corrupt state.
- **Zero-Panic Library Code:** Use `thiserror` in library crates (`sema-core`) and `anyhow` in binary entry points (`sema-cli` / `sema-daemon`). No `.unwrap()` in production paths.

## Quality & Verification Standards

Every PR / phase must pass:
- `cargo fmt --check`
- `cargo clippy --all-targets --all-features -- -D warnings`
- `cargo test --workspace`

Include deterministic unit tests for:
- Overlapping file/directory/glob lease conflict detection
- Lease TTL expiration and automatic reaping
- Heavy-job semaphore queueing, priority/FIFO ordering, and CPU/RAM backpressure
- Handoff creation and pickup round-trips
- MCP JSON-RPC protocol compliance over stdio

## Dogfooding Rule

Once Phase 1 of `sema` is functional, `sema` itself should be used to coordinate multiple agents working on the `sema` repository.
