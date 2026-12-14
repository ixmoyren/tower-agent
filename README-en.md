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
- **MCP client**: the built-in static `tower-agent-plugin-mcp` plugin uses `tower-mcp` to
  connect to stdio or Streamable HTTP MCP servers and adapts remote tools as `AgentTool`s.
- **Frontend separation**: `tower-agent-plugin-ui` owns rendering-independent state reduction,
  commands, and host interfaces; `tower-agent-tui` handles only ratatui and terminal
  integration. GUIs and axum services can consume the UI backend directly.
- **Optional observability**: the `observability` feature adds structured logs plus
  OpenTelemetry traces/metrics; default builds pull no OTel dependencies.
- **Embeddable graceful shutdown**: `ShutdownCoordinator` rejects new work, drains active
  requests, forces cancellation after a deadline, and closes plugins and storage through a
  common hook interface. It integrates directly with Axum's graceful shutdown.
- **Two response shapes**: non-streaming `AgentResponse` (a fold of the stream) and the
  streaming `AgentEventStream` (`BoxStream<AgentEvent>`) — ready for TUI, SSE, and other
  event consumers.
- **Stable protocol**: framing, a strict CBOR subset, and RPC envelopes (`tower-agent-protocol`).

## Architecture

`tower-agent` is a facade that re-exports the other crates layer by layer; all internal
dependencies are declared once through workspace dependencies.

| Crate                          | Responsibility                                                                                                                                    |
|--------------------------------|---------------------------------------------------------------------------------------------------------------------------------------------------|
| `tower-agent`                  | **Facade and assembly layer**: re-exports core / runtime / provider / tools / plugin and assembles host plugins (optional ui/protocol) |
| `tower-agent-core`             | **Contracts**: `AgentRequest`/`AgentResponse`/`AgentEventStream`, messages & events, tool boundary, layer extension points, errors                |
| `tower-agent-runtime`          | **Runtime**: the `Agent` loop, queues, event bus; stateless / pooled `Service` adapters                                                           |
| `tower-agent-provider`         | **Provider protocol**: messages/models/request schemas, stream services, `Models`, HTTP/SSE, plugin contracts                                     |
| `tower-agent-plugin-providers` | **Concrete provider implementations**: Anthropic/OpenAI/Google, compatible configs, and sidecars, registered through the SDK                      |
| `tower-agent-command`          | **Sandbox command surface**: 58 coreutils-style commands over the VFS (cat/grep/sed/ls/cp/base64/sha256sum/…), argv → bytes + exit code; depends on `tower-agent-vfs` only |
| `tower-agent-plugin-tools`     | **Agent tool surface**: the six `AgentTool`s (read/edit/write/grep/find/ls) plus plugin declarations; JSON → `ToolResultStream` |
| `tower-agent-plugin-shell`     | **Dynamic shell plugin**: a persistent bashkit session over the workspace VFS, exposed as `tool.shell` through the stabby `cdylib` ABI                                      |
| `tower-agent-plugin-mcp`       | **MCP client static plugin**: manages multiple MCP servers and exposes their tools                                                                 |
| `tower-agent-plugin`           | **General plugin host**: registry, resolution, lifecycle, HostApi, permissions, and extension slots; directly used by the SDK                     |
| `tower-agent-host`             | **Host capability hub**: registry + tool catalog + UI + exec + permissions + hooks + dynamic-plugin bridge; shared by CLI, axum, and other hosts |
| `tower-agent-plugin-sdk`       | **Plugin capability SDK**: depends on the plugin host and re-exports its APIs; every `plugin-*` implementation depends only on the SDK            |
| `tower-agent-plugin-turso`     | **Default storage plugin**: embedded Turso backend implementing the SDK namespaced storage capability                                            |
| `tower-agent-plugin-ui`        | **Frontend-neutral UI backend**: event reduction, session view, slash commands, static UI plugins                                                 |
| `tower-agent-plugin-rquickjs`  | **rquickjs interpreter plugin**: JavaScript implementations of codemode and JIT                                                                   |
| `tower-agent-plugin-monty`     | **monty interpreter plugin**: Python-subset implementations of codemode and JIT                                                                   |
| `tower-agent-protocol`         | **Protocol**: framing, strict CBOR subset, RPC envelopes                                                                                          |
| `tower-agent-tui`              | **Terminal frontend**: consumes the frontend-neutral UI backend and owns ratatui rendering and input                                              |
| `tower-agent-cli`              | **CLI host**: binary named `tower-agent`, assembling the session via `Service` / `Layer`                                                          |

**Layering rule**: `tower-agent-core` holds only contracts and types and does **not**
depend on runtime / plugin / frontends; the loop, queues, and event bus live in `runtime`;
tools provide implementations and plugin declarations, while `plugin` owns registry,
resolution, lifecycle, and extension mechanisms. `tower-agent-plugin-ui` is rendering-independent,
and `tower-agent-tui` handles only ratatui and terminal integration.

## The three plugin forms

| Aspect      | Static                                   | Dynamic                                | Hot-reload                         |
|-------------|------------------------------------------|----------------------------------------|------------------------------------|
| Carrier     | Rust crate (compiled in)                 | `cdylib` (`.so` / `.dll`)              | monty script (Python subset)       |
| Composition | `tower::Layer` stacked                   | stabby ABI export entry                | embedded wasm component (wasmtime) |
| Loading     | compile time                             | `libloading` at runtime                | runtime compile + atomic rebind    |
| Unloading   | none (lives with the process)            | supported                              | hot replacement                    |
| Call cost   | zero (direct call)                       | one indirect call + ABI codec          | near-native after JIT              |
| Typical use | built-in tools, providers, observability | sandbox, memory, persistence, codemode | JIT plugins, light extensions      |

A static plugin implements `StaticPlugin` and can contribute **capabilities**, **tools**,
and three middleware layers (`agent_layers()` / `tool_layers()` / `event_handlers()`).
Dynamic plugins are written with `tower-agent-plugin-sdk`, loaded by the host through
`libloading`, and validated against both the SDK ABI and plugin versions. Hot-reload
plugins are written in monty; the host embeds the interpreter as a wasm component (`wasm/monty-sandbox`) and executes it in a sandbox, where crashes / out-of-bounds /
oversized allocations become traps that never take down the host process.

## Quick start

**Prerequisites**: Rust **nightly** (see `rust-toolchain.toml`), edition 2024.

**Library embedding**: the facade enables all plugins by default (codemode/jit/mcp/monty/rquickjs/turso). Disable defaults for a smaller graph:

```toml
tower-agent = { version = "0.1", default-features = false, features = ["codemode"] }
```

Pick `codemode` / `jit` / `mcp` / `monty` / `rquickjs` / `storage-turso` / `ui` / `protocol` as needed.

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
| `--codemode`                        | Explicitly enable the JavaScript codemode sandbox                       |
| `--no-codemode`                     | Disable all codemode hosts, tools, and sandboxes                        |
| `--codemode-engine <monty\|js>`     | Set the default codemode engine (script metadata can override it)       |
| `--codemode-session <name>`         | Use a persistent codemode session                                       |
| `--codemode-mount <spec>`           | Add a codemode mount (repeatable)                                       |
| `--no-mcp`                           | Disable the MCP client for this run                                     |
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

## Repository layout

```text
tower-agent/
├── crates/                  # workspace crates (see the architecture table above)
├── docs/                    # design docs (design / architecture / plugins / codemode)
├── examples/                # dynamic plugin and dynamic provider (cdylib) examples
└── wasm/                    # independent wasm component workspaces
    ├── monty-sandbox/       #   compiles the monty interpreter into a wasm component
    ├── coreutils-wasm/      #   uutils multicall fixture for WASI VFS end-to-end tests
    └── rquickjs-sandbox/    #   codemode's JS sandbox (rquickjs -> wasip2)
```

## Documentation

See [`docs/overview.md`](docs/overview.md) for the complete index. Frequently used guides:

- [`docs/design.md`](docs/design.md): overall design, tower mapping, and runtime contracts.
- [`docs/tower-agent-architecture.md`](docs/tower-agent-architecture.md): current crate layout and evolution.
- [`docs/plugins.md`](docs/plugins.md): static, dynamic, and JIT plugins.
- [`docs/providers.md`](docs/providers.md): provider plugins, configuration, sidecars, and native libraries.
- [`docs/mcp.md`](docs/mcp.md): MCP client static plugin, storage configuration, tool mapping, and shutdown.
- [`docs/sdk.md`](docs/sdk.md): plugin SDK features, extension points, and script capabilities.
- [`docs/storage.md`](docs/storage.md): storage plugins, the single active backend, and migration.
- [`docs/observability.md`](docs/observability.md): OpenTelemetry instrumentation, sampling, performance budget, and rollout.
- [`docs/graceful-shutdown.md`](docs/graceful-shutdown.md): draining, forced cancellation, and resource shutdown.
- [`docs/codemode.md`](docs/codemode.md): codemode/JIT positioning, interpreter routing, and Wasm implementation notes.
- [`docs/roadmap.md`](docs/roadmap.md): outstanding work and suggested order.
- [`docs/architecture-review.md`](docs/architecture-review.md): historical pre-refactor review.

## Development and testing

```sh
cargo check --offline --workspace --all-targets   # type-check everything
cargo test --offline --workspace --all-targets    # run the full test suite
cargo clippy --offline --workspace --all-targets -- -D warnings

# Repository tasks all go through xtask (workspace build, wasm components)
cargo xtask --help
cargo xtask build                      # = cargo build
cargo xtask build-wasm                 # build all three wasm components
cargo xtask build-wasm monty           # build one (monty / rquickjs / coreutils)
```

## wasm artifacts (not committed — build them locally)

The wasm components embedded into the binaries are **not tracked by git** (see the `# wasm` block in
`.gitignore`), so **before the first `cargo build` / `cargo test` in a fresh clone you must generate
them** — otherwise `include_bytes!` fails with `couldn't read …/assets/*.wasm`.

| Artifact                                                    | Embedded by                   | How to build                                     |
|-------------------------------------------------------------|-------------------------------|--------------------------------------------------|
| `crates/tower-agent-plugin-monty/assets/monty-sandbox.wasm` | `tower-agent-plugin-monty`    | `cargo xtask build-wasm monty`                   |
| `crates/tower-agent-sandbox/tests/assets/coreutils.wasm` | `tower-agent-sandbox` (WASI VFS e2e fixture only) | `cargo xtask build-wasm coreutils` |
| `crates/tower-agent-plugin-rquickjs/assets/rquickjs.wasm`   | `tower-agent-plugin-rquickjs` | `WASI_SDK=<sdk> cargo xtask build-wasm rquickjs` |

`cargo xtask build-wasm` without a target builds monty → rquickjs → coreutils in order. The
commands live in `xtask/`; anything after `--` is forwarded to cargo (e.g.
`cargo xtask build-wasm coreutils -- --offline`).

Toolchain (needed only when building wasm, not for everyday `cargo build`):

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
