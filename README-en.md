# tower-agent

> A general-purpose agent framework rooted in the **tower** ecosystem: inspired by
> pi-agent at the agent-capability level, with composable plugins, Wasmtime sandboxes,
> and codemode for agents that an LLM can dynamically reshape.

[中文](README.md)

---

## Overview

`tower-agent` is **not a Rust rewrite or line-by-line port of pi-agent**. It draws on
pi-agent's capability model and practical lessons around agent loops, tool calling,
sessions, compaction, and extensions, while designing its architecture and implementation
around Rust and [tower](https://github.com/tower-rs/tower) as first-class constraints.
pi-agent is a capability reference, not a compatibility target: `tower-agent` makes no
commitment to matching its APIs, module structure, or behavior item by item.

Provider calls, tool execution, RPC, and other request/response boundaries use the
`Service` / `Layer` model, so they can reuse timeout, retry, rate limiting, concurrency,
backpressure, and telemetry facilities from the tower ecosystem. Streaming events,
subscriptions, and session state stay in `Stream`s and the orchestration layer.

The agent is not a closed, fixed workflow. Static plugins, dynamic plugins, hot-reload
scripts, codemode, and Wasmtime sandboxes form an extensible runtime in which both the host
and the LLM can add tools, adjust behavior, contribute UI, or change how the agent works
inside explicit safety boundaries.

Its positioning is similar to [`tower-mcp`](https://crates.io/crates/tower-mcp) /
`tower-llm`: it can be embedded by hosts such as **axum / tonic / CLI / TUI / web**, or
used directly as a library.

## Highlights

- **tower-native**: `Agent` implements `Service<AgentRequest>` and composes with
  `ServiceBuilder` + any `Layer`. Three shapes are provided — **stateful sessions**,
  a **stateless `Service`**, and a **pooled `Service`**.
- **Rich plugin development**: static plugins, dynamic `cdylib` plugins, and hot-reload
  plugins share one registry, resolution, override, and lifecycle model. They can extend
  tools, providers, middleware, event hooks, UI, storage, and sandbox capabilities.
- **Wasmtime sandbox foundation**: component model, WASI, resource limits, JIT cache, and
  instance pooling form a reusable isolation layer for codemode and other untrusted code.
- **codemode makes the agent mutable**: the LLM can write JavaScript or monty/Python
  scripts, execute them in a sandbox, register or replace tools, attach hooks, contribute
  UI, and dynamically reshape agent behavior through hot reload.
- **Multiple providers**: Anthropic Messages, OpenAI Chat Completions (incl. compatible
  endpoints), OpenAI Responses, Google Generative AI, and DeepSeek, behind a unified
  `Models` router with catalog refresh.
- **Seven static built-in tools plus a dynamic shell**: `read` / `edit` / `write` / `grep` /
  `find` / `ls` / `command` are composable tower `Layer` plugins. The separate
  `tower-agent-plugin-shell` dynamic plugin embeds
  [bashkit](https://github.com/everruns/bashkit) over the workspace VFS and exposes `tool.shell`.
- **Skills and AGENT.md**: the built-in `tower-agent-plugin-skill` plugin manages global/workspace skills across local workspace files or storage, supports CRUD plus runtime load/unload, and injects AGENT.md instructions into agent context.
- **MCP client**: the built-in static `tower-agent-plugin-mcp` plugin enables the latest
  2026-07-28 MCP features, supports `server/discover` discovery over stdio or Streamable HTTP,
  lazy connections (connect only on first use), active heartbeat, and automatic idle release;
  remote tools are discovered and invoked on demand via `mcp_discover` / `mcp_call`.
- **Frontend separation**: `tower-agent-plugin-ui` owns rendering-independent state reduction,
  commands, and host interfaces; `tower-agent-tui` handles only ratatui and terminal
  integration. GUIs and axum services can consume the UI backend directly.
- **Optional observability**: the `observability` feature adds structured logs, OpenTelemetry
trace/metrics, and W3C trace-context propagation across provider HTTP, MCP, and WASM guests;
`observability-logs` / `observability-grpc` add OTLP logs and the gRPC transport. Default builds
pull no OTel dependencies.
- **Embeddable graceful shutdown**: `ShutdownCoordinator` rejects new work, drains active
  requests, forces cancellation after a deadline, and closes plugins and storage through a
  common hook interface. It integrates directly with Axum's graceful shutdown.
- **Two response shapes**: non-streaming `AgentResponse` (a fold of the stream) and the
  streaming `AgentEventStream` (`BoxStream<AgentEvent>`) — ready for TUI, SSE, and other
  event consumers.

## Architecture

`tower-agent` is a facade that re-exports the other crates layer by layer; all internal
dependencies are declared once through workspace dependencies.

| Crate                          | Responsibility                                                                                                                                    |
|--------------------------------|---------------------------------------------------------------------------------------------------------------------------------------------------|
| `tower-agent`                  | **Facade and assembly layer**: re-exports core / runtime / provider / command / vfs / sandbox / storage / tools / plugin, and assembles host plugins (optional ui/mcp/observability) |
| `tower-agent-core`             | **Contracts**: `AgentRequest`/`AgentResponse`/`AgentEventStream`, messages & events, tool boundary, layer extension points, errors                |
| `tower-agent-runtime`          | **Runtime**: the `Agent` loop, queues, event bus; stateless / pooled `Service` adapters                                                           |
| `tower-agent-provider`         | **Provider protocol**: messages/models/request schemas, stream services, `Models`, HTTP/SSE, plugin contracts                                     |
| `tower-agent-plugin-providers` | **Concrete provider implementations**: Anthropic/OpenAI/Google, compatible configs, and sidecars, registered through the SDK                      |
| `tower-agent-command`          | **Sandbox command surface**: 58 coreutils-style commands over the VFS (cat/grep/sed/ls/cp/base64/sha256sum/…), argv → bytes + exit code; depends on `tower-agent-vfs` only |
| `tower-agent-plugin-tools`     | **Agent tool surface**: seven `AgentTool`s (read/edit/write/grep/find/ls/command) plus plugin declarations; JSON → `ToolResultStream` |
| `tower-agent-vfs`              | **Workspace VFS**: paths, mounts, `std::fs`/OpenDAL backends, quota, audit, locks, execution root, materializer |
| `tower-agent-sandbox`          | **Wasm execution sandbox**: WASI filesystem (`wasi`), wasmtime engine/pool (`wasmtime`), and `tools::ToolHost` that registers commands as host capabilities; depends on `tower-agent-vfs` / `tower-agent-command` |
| `tower-agent-storage`          | **Storage core**: namespaced KV, config/history/memory/provider/session adapters, `StorageManager`; no plugin dependency |
| `tower-agent-plugin-shell`     | **Dynamic shell plugin**: persistent bashkit session over `WorkspaceFs` and the workspace VFS, exposing `tool.shell` through the stabby `cdylib` ABI |
| `tower-agent-plugin-mcp`       | **MCP client static plugin**: service discovery, lazy connections, heartbeat, and idle release for remote MCP tools |
| `tower-agent-plugin-skill`     | **Skill / AGENT.md plugin**: global/workspace skill CRUD over local files or storage, with dynamic load/unload |
| `tower-agent-plugin`           | **General plugin host**: registry, resolution, lifecycle, HostApi, permissions, and extension slots; directly used by the SDK |
| `tower-agent-plugin-host`      | **Host capability hub**: registry + tool catalog + UI + exec + permissions + hooks + dynamic-plugin bridge + VFS capability routing; shared by CLI, axum, and other hosts |
| `tower-agent-plugin-sdk`       | **Plugin capability SDK**: depends on `plugin` and re-exports host APIs; optional `provider`/`storage`/`codemode`/`jit`/`wasmtime`/`vfs`/`command`/`dynamic` capabilities |
| `tower-agent-plugin-turso`     | **Default storage plugin**: embedded Turso backend implementing the SDK namespaced storage capability |
| `tower-agent-plugin-ui`        | **Frontend-neutral UI backend**: event reduction, session view, slash commands, static UI plugins |
| `tower-agent-plugin-rquickjs`  | **rquickjs interpreter plugin**: JavaScript implementations of codemode and JIT |
| `tower-agent-plugin-monty`     | **monty interpreter plugin**: Python-subset implementations of codemode and JIT |
| `tower-agent-observability`    | **Optional observability**: structured logs, OTLP trace/metrics/logs, W3C propagation, `TraceTransport`, and `McpTraceTransport` (not compiled by default) |
| `tower-agent-tui`              | **Terminal frontend**: consumes `tower-agent-plugin-ui` and owns ratatui rendering, editor, and terminal input |
| `tower-agent-cli`              | **CLI host**: binary named `tower-agent`, assembling the session via `Service` / `Layer` |

**Layering rule**: `tower-agent-core` holds only contracts and types and does **not**
depend on runtime / plugin / frontends; the loop, queues, and event bus live in `runtime`;
tools provide implementations and plugin declarations, while `plugin` owns registry,
resolution, lifecycle, and extension mechanisms. `tower-agent-plugin-ui` is rendering-independent,
and `tower-agent-tui` handles only ratatui and terminal integration. `tower-agent-vfs` is a leaf crate,
`tower-agent-command` depends only on VFS, `tower-agent-storage` does not depend on the plugin
system, and observability is isolated in the optional `tower-agent-observability` crate.

## The three plugin forms

| Aspect      | Static                                   | Dynamic                                | Hot-reload                         |
|-------------|------------------------------------------|----------------------------------------|------------------------------------|
| Carrier     | Rust crate (compiled in)                 | `cdylib` (`.so` / `.dll`)              | monty / rquickjs script            |
| Composition | `tower::Layer` stacked                   | stabby ABI export entry                | embedded wasm component (wasmtime) |
| Loading     | compile time                             | `libloading` at runtime                | runtime compile + atomic rebind    |
| Unloading   | none (lives with the process)            | supported                              | hot replacement                    |
| Call cost   | zero (direct call)                       | one indirect call + ABI codec          | near-native after JIT              |
| Typical use | built-in tools, providers, observability | sandbox, memory, persistence, codemode | JIT plugins, light extensions      |

A static plugin implements `StaticPlugin` and can contribute **capabilities**, **tools**,
and three middleware layers (`agent_layers()` / `tool_layers()` / `event_handlers()`).
Dynamic plugins are written with `tower-agent-plugin-sdk`, loaded by the host through
`libloading`, and validated against both the SDK ABI and plugin versions. Hot-reload plugins are written in monty (Python subset) or rquickjs (JavaScript); the host embeds the
interpreter as a wasm component (`wasm/monty-sandbox` / `wasm/rquickjs-sandbox`) and executes it in a
sandbox, where crashes / out-of-bounds / oversized allocations become traps that never take down the
host process.

## Quick start

**Prerequisites**: Rust **nightly** (see `rust-toolchain.toml`), edition 2024.

**Library embedding**: the facade enables `dynamic` / `codemode` / `jit` / `mcp` / `monty` /
`rquickjs` / `storage-turso` / `skill` by default; `ui` / `observability` are opt-in. Disable
defaults for a smaller graph:

```toml
tower-agent = { version = "0.1", default-features = false, features = ["codemode"] }
```

Pick `codemode` / `jit` / `mcp` / `monty` / `rquickjs` / `storage-turso` / `dynamic` / `ui` / `skill`
as needed. For observability use `observability`, plus `observability-logs` / `observability-grpc`
for OTLP logs or gRPC.

```sh
# Build (binary name: tower-agent)
cargo build --release

# Interactive TUI
cargo run -p tower-agent-cli

# One-shot prompt
cargo run -p tower-agent-cli -- "summarize this repository"

# Non-interactive mode, prompt read from stdin
echo "explain the orchestration loop in crates/tower-agent-runtime" \
  | cargo run -p tower-agent-cli -- -p
```

**Providers and credentials**: pick one with `--provider`; when omitted, the first
provider with credentials in the environment is used.

| Provider           | `--provider` value  | API key environment variable |
|--------------------|---------------------|------------------------------|
| Anthropic Messages | `anthropic`         | `ANTHROPIC_API_KEY`          |
| OpenAI compatible  | `openai`            | `OPENAI_API_KEY`             |
| OpenAI Responses   | `openai-responses`  | `OPENAI_API_KEY`             |
| Google Generative  | `google` / `gemini` | `GEMINI_API_KEY`             |
| DeepSeek           | `deepseek`          | `DEEPSEEK_API_KEY`           |

**Common CLI options**

| Option                              | Description                                                             |
|-------------------------------------|-------------------------------------------------------------------------|
| `<prompt>...`                       | Positional args joined into a one-shot prompt; reads stdin when omitted |
| `-C`, `--cwd <dir>`                 | Working directory for the tools                                         |
| `-p`, `--print`                     | Non-interactive: process the prompt, then exit                          |
| `--list-tools`                      | List the built-in tools, then exit                                      |
| `--provider <name>`                 | Select the provider                                                     |
| `--api-key <key>`                   | One-off API key (overrides the environment variable)                    |
| `--model <id>`                      | Model id (defaults to the provider's default model)                     |
| `--thinking <level>`                | Thinking level: off / minimal / low / medium / high / xhigh / max       |
| `-t`, `--tools <list>`              | Only enable the listed built-in tools (comma-separated)                 |
| `--exclude-tools <list>`            | Exclude the listed built-in tools (comma-separated)                     |
| `--no-tools` / `--no-builtin-tools` | Disable all built-in tools                                              |
| `--codemode` / `--no-codemode`      | Explicitly enable the JavaScript codemode sandbox / disable all codemode |
| `--codemode-engine <monty\|js>`     | Set the default codemode engine (script language can override it)       |
| `--codemode-session <name>`         | Use a persistent codemode session                                       |
| `--codemode-sessions`               | List persistent codemode sessions, then exit                            |
| `--codemode-session-clear <name>`   | Remove a persistent codemode session, then exit                         |
| `--codemode-export [dir]` / `--codemode-import [dir]` | Export / import scripts (default `<cwd>/.tower-agent/codemode/`) |
| `--codemode-script-scope <scope>`   | Export scope or override import target scope (user / project)           |
| `--codemode-mount <spec>`           | Add a codemode mount (repeatable, `<dir>[:<guest>][:ro\|rw]`)           |
| `--mount <spec>`                    | Mount an extra host directory into the workspace (repeatable)           |
| `--no-mcp`                          | Disable the MCP client for this run                                     |
| `--config-get <key>` / `--config-list` / `--config-set <key=value>` / `--config-unset <key>` | Read or modify config, then exit |
| `--config-scope <user\|project>`    | Scope for config reads/writes (writes default to user)                  |
| `--continue` / `--session <id>` / `--no-session` | Continue latest session / continue a specific session / do not persist |
| `--storage <name>`                  | Select the default storage backend on first use                         |
| `--observability`                   | Enable observability (requires a build with `observability`)            |
| `--otel-endpoint <url>` / `--otel-protocol <http\|grpc>` / `--otel-sampling <ratio>` / `--otel-content` | OTLP export and content capture |
| `--log-filter <filter>` / `--log-format <text\|json>` / `--log-file <path>` / `--log-otlp` | Local logging and OTLP logs |
| `-h`, `--help` · `-v`, `--version`  | Help / version                                                          |

Multiple storage backends can be inspected, switched, and disabled:

```sh
tower-agent storage list
tower-agent storage status
tower-agent storage switch <name>
tower-agent storage disable <name>
tower-agent storage enable <name>
```

Runtime traffic uses exactly one active backend. A switch copies and verifies a complete
snapshot; a failure leaves the original backend active. The selection lives outside every
backend at `~/.config/tower-agent/storage.toml`. See
[`docs/storage.md`](docs/storage.md).

**Environment variables**

| Variable                      | Purpose                                                         |
|-------------------------------|-----------------------------------------------------------------|
| `TPA_WORKERS`                 | Number of runtime workers (defaults to `available_parallelism`) |
| `TOWER_AGENT_PROVIDERS`       | Override the CLI provider configuration file path               |
| `TOWER_AGENT_STORAGE`         | Override the default Turso database path                        |
| `TOWER_AGENT_STORAGE_CONTROL` | Override the storage selection control file path                |
| `TOWER_AGENT_OBSERVABILITY`   | Presence auto-enables CLI observability                         |
| `OTEL_SERVICE_NAME` / `OTEL_RESOURCE_ATTRIBUTES` / `TOWER_AGENT_ENV` | Trace resource attributes |
| `OTEL_EXPORTER_OTLP_ENDPOINT` / `OTEL_EXPORTER_OTLP_PROTOCOL` | OTLP endpoint and protocol (endpoint auto-enables) |
| `OTEL_TRACES_SAMPLER` / `OTEL_TRACES_SAMPLER_ARG` | Sampling strategy and ratio                  |
| `TOWER_AGENT_OTEL_CONTENT` / `RUST_LOG` | Content-capture flag / local log filter            |

## Repository layout

```text
tower-agent/
├── crates/                  # workspace crates (see the architecture table above)
├── docs/                    # design docs (design / architecture / plugins / codemode / VFS / observability)
├── examples/                # dynamic plugin, dynamic provider (cdylib), and observability examples
├── xtask/                   # repository tasks (`cargo xtask build / build-wasm / check-deps`)
└── wasm/                    # independent wasm component workspaces
    ├── monty-sandbox/       #   compiles the monty interpreter into a wasm component
    ├── coreutils-wasm/      #   uutils multicall fixture for WASI VFS end-to-end tests
    └── rquickjs-sandbox/    #   codemode's JS sandbox (rquickjs -> wasip2)
```

## Documentation

See [`docs/overview.md`](docs/overview.md) for the complete index. Frequently used guides:

- [`docs/design.md`](docs/design.md): overall design, tower mapping, and runtime contracts.
- [`docs/tower-agent-architecture.md`](docs/tower-agent-architecture.md): current crate layout, features, and dependency rules.
- [`docs/architecture-division.md`](docs/architecture-division.md): library / local / server boundary and future work.
- [`docs/plugins.md`](docs/plugins.md): static, dynamic, and JIT plugins.
- [`docs/extension-limits.md`](docs/extension-limits.md): what dynamic / JIT plugins can and cannot change today.
- [`docs/providers.md`](docs/providers.md): provider plugins, configuration, sidecars, and native libraries.
- [`docs/mcp.md`](docs/mcp.md): MCP client static plugin, storage configuration, tool mapping, and shutdown.
- [`docs/skill.md`](docs/skill.md): skill and AGENT.md storage scopes and dynamic load/unload.
- [`docs/sdk.md`](docs/sdk.md): plugin SDK features, extension points, and script capabilities.
- [`docs/storage.md`](docs/storage.md): storage plugins, the single active backend, and migration.
- [`docs/graceful-shutdown.md`](docs/graceful-shutdown.md): draining, forced cancellation, resource hooks, and Axum integration.
- [`docs/codemode.md`](docs/codemode.md): codemode/JIT positioning, interpreter routing, capability surface, and script storage.
- [`docs/observability.md`](docs/observability.md): structured logs, OpenTelemetry trace/metrics, propagation, and configuration.
- [`docs/vfs.md`](docs/vfs.md) / [`docs/vfs-namespaces.md`](docs/vfs-namespaces.md) / [`docs/vfs-concurrency.md`](docs/vfs-concurrency.md): workspace VFS, namespaces, and concurrency.
- [`docs/sandbox-design.md`](docs/sandbox-design.md): WASI VFS and wasmtime sandbox design.
- [`docs/roadmap.md`](docs/roadmap.md): outstanding work and suggested order.

## Development and testing

```sh
cargo check --offline --workspace --all-targets   # type-check everything
cargo fmt --all -- --check                        # format check
cargo test --offline --workspace --all-targets    # run the full test suite
cargo clippy --offline --workspace --all-targets -- -D warnings
# Repository tasks all go through xtask (workspace build, wasm components, dependency check)
cargo xtask --help
cargo xtask build                      # = cargo build
cargo xtask build-wasm                 # build all three wasm components
cargo xtask build-wasm monty           # build one (monty / rquickjs / coreutils)
cargo xtask check-deps                 # internal crate dependency-direction check (CI)
```

## wasm components (committed; rebuild after changing wasm sources)

The three wasm artifacts are committed to the repository (`crates/*/assets/*.wasm` and the test
fixture `crates/tower-agent-sandbox/tests/assets/coreutils.wasm`), so a fresh clone can run
`cargo build` / `cargo test` directly. After changing the standalone workspaces under `wasm/` or
their WIT interfaces, rebuild and commit the matching artifacts:

| Artifact                                                    | Embedded by                   | How to build                                     |
|-------------------------------------------------------------|-------------------------------|--------------------------------------------------|
| `crates/tower-agent-plugin-monty/assets/monty-sandbox.wasm` | `tower-agent-plugin-monty`    | `cargo xtask build-wasm monty`                   |
| `crates/tower-agent-sandbox/tests/assets/coreutils.wasm` | `tower-agent-sandbox` (WASI VFS e2e fixture only) | `cargo xtask build-wasm coreutils` |
| `crates/tower-agent-plugin-rquickjs/assets/rquickjs.wasm`   | `tower-agent-plugin-rquickjs` | `WASI_SDK=<sdk> cargo xtask build-wasm rquickjs` |

`cargo xtask build-wasm` without a target builds monty → rquickjs → coreutils in order. The
commands live in `xtask/`; anything after `--` is forwarded to cargo (e.g.
`cargo xtask build-wasm coreutils -- --offline`).

Toolchain (needed only when rebuilding wasm, not for everyday `cargo build`):

```sh
rustup target add wasm32-wasip2          # all three artifacts
cargo install wit-bindgen-cli            # WIT bindings for monty-sandbox + rquickjs-sandbox
# WASI_SDK (wasi-sdk 24+)               # rquickjs-sandbox: rquickjs compiles quickjs's C sources
```

- **monty-sandbox** and **coreutils-wasm** both target `wasm32-wasip2`; rustc emits the
  component directly. monty uses `wit-bindgen-cli` for WIT bindings (`src/bindings.rs`) and
  relies on release profile settings to reduce size; `cargo-component` is not needed.
- **rquickjs-sandbox** needs `WASI_SDK`; the crates.io `rquickjs-sys` ships quickjs's C sources, so **no submodule or vendoring is required**.
- The first build of a lane pulls dependencies from crates.io; afterwards each workspace's
  `Cargo.lock` pins them, so `--offline` works.
- Per-workspace details: `wasm/*/README.md`.

## License

Licensed under **MIT OR Apache-2.0**. See [`LICENSE-MIT`](LICENSE-MIT) and
[`LICENSE-APACHE`](LICENSE-APACHE).
