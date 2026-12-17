# rquickjs-sandbox (wasm component)

codemode 的 **JS 沙箱**：宿主调 `run(code, opts)`，脚本在 rquickjs 里跑；脚本要用命令时，组件把
请求 `exec` 回宿主，宿主经 `tower-agent-sandbox::tools::ToolHost` 分发到
`tower-agent-command`（命令经 `Workspace` 执行，不再内嵌 `coreutils-wasm`）。设计与决策见
[`docs/codemode.md`](../../docs/codemode.md)。

这个确实是沙箱（跑不受信脚本、有内存/时间/能力边界）；命令由宿主侧的 `tower-agent-command` 提供。

## 接口

`wit/rquickjs.wit`（`tower-agent:rquickjs@0.1.0`）：

完整 WIT 见 `wit/rquickjs.wit`，world `rquickjs` 导入 `host` 并导出 `sandbox`：

- `host.exec(name, args, opts)`：裸命令名分发；stdin/stdout/stderr 都是字节列；
- `host.tool-call` / `tool-list` / `tool-register` / `tool-unregister` / `register-hook`：
  宿主工具、脚本工具注册与 `tool_call`/`tool_result` hook；
- `state-get` / `state-set` / `log` 与 `ui-status` / `ui-panel` / `ui-clear` / `ui-tool-render`；
- `sandbox.run(code, opts)`：`opts` 携带 `timeout-ms`、`fs`、可用命令名 `utils`、
  `trace-context`（JSON，暴露为 `globalThis.otel`）。
- `run-result` 带回：脚本 `return` 值的 JSON、`console.log` 收集到的 stdout、命令流水（审计）、
  是否截断。

## 脚本可见的 API

```js
// 命令函数与 thenable 链式管道（命令名由宿主 run-opts.utils 注入）
const text = await sort("/data/f.txt").uniq();
const r = await exec("sort", ["-n", "/data/f.txt"], { stdin: "4\n2\n" }); // { code, stdout, stderr }

// 会话文件系统（走 Workspace；越界路径抛错）
const txt = fs.readFile("/data/f.txt");
fs.writeFile("/out.txt", txt.split("\n").reverse().join("\n"));
console.log("done", fs.readdir("/data"));

// 宿主工具 / 注册工具 / hook / 状态 / UI
await tool_call("read", { path: "src/main.rs" });
tool_register("echo", "echo", "", { type: "object" });
on("tool_call", (event) => true);

return { lines: txt.split("\n").length }; // 返回值以 JSON 带回宿主
```

`exec` 是 async 形状、同步实现（host import 是同步的），错误/超时按引擎错误返回。
脚本被包成 async 函数（`new AsyncFunction(src)()`），因此可以用顶层 `await` 与 `return`。

## 资源上限（`src/lib.rs` 顶部常量，见 docs §7.1）

| 项            | 值         | 备注                                                                                                                                                  |
|---------------|------------|-------------------------------------------------------------------------------------------------------------------------------------------------------|
| JS 栈         | **64 KiB** | **不要**改成上游 README 建议的 256 KiB；组件内深递归仍是硬 trap，宿主降级成脚本失败 |
| JS 堆         | 64 MiB     | `Runtime::set_memory_limit` |
| 脚本总超时    | 30 s       | `set_interrupt_handler`，`opts.timeout-ms` 可覆盖；纯计算死循环也管 |
| 命令流水      | 100 条     | 审计用，超出不再记录 |
| `console.log` | 1 MiB      | 超出截断并置 `truncated` |

## 重新生成

在仓库根目录执行（xtask 统一入口，见 `xtask/task.rs`）：

```sh
WASI_SDK=~/.cache/wasi-sdk-34.0-x86_64-linux cargo xtask build-wasm rquickjs
```

依赖：`wit-bindgen-cli`（生成 WIT 绑定）、`wasm32-wasip2` target、`WASI_SDK`（rquickjs 要编 quickjs 的 C 源码）；
缺哪个 xtask 会直接报错并给出安装提示。

**不需要 quickjs-ng 子模块，也不需要 vendor**：crates.io 上的 `rquickjs-sys`（当前 `rquickjs` 0.15）自带
quickjs 的 C 文件，直接用 `WASI_SDK` 即可编译。

产物：`crates/tower-agent-plugin-rquickjs/assets/rquickjs.wasm`（约 860 KB）；
`src/bindings.rs` 与 `target/` 不入库。

## 宿主实现

宿主侧实现位于 `crates/tower-agent-plugin-rquickjs`：使用 `bindgen!` 绑定组件，把命令 `exec`
落到 `ExecService` → `tower-agent-sandbox::tools::ToolHost` → `tower-agent-command`，并把会话根 /
挂载映射成 `Workspace` 与 WASI preopen；脚本工具、Hook、状态与 UI 经 `Host` 能力面派发。
Wasm trap 统一作为脚本失败处理；`CodemodeTool` 在专用大栈 worker 线程上运行沙箱，并用硬超时
取消执行。`src/bindings.rs` 与 `target/` 不入库。
