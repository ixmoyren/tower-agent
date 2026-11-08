# Third-party notice

`src/wasi/` 中的 `wasi:filesystem` host 实现（bindings、descriptor、streams、
preopen 权限、错误码映射）移植自 [eryx-vfs](https://github.com/eryx-org/eryx)，
版权归 Eryx 贡献者所有，按 MIT OR Apache-2.0 双许可使用；本项目仅保留纯 VFS
路径并适配到 `Workspace`，未包含其 hybrid real-dir / scrubbing / InMemoryStorage
部分。
