# Solo 和 Warp

[← 比较总览](index.md)

[Warp](https://github.com/warpdotdev/warp) 是围绕**命令块**做的终端：每条命令和它的输出是一个单元，可以复制、搜索、过滤、加书签、分享。它有自己的编程 agent，也能运行其他命令行 agent。

> 核对于 2026-11-23，来自 Warp 的[仓库](https://github.com/warpdotdev/warp)和[文档](https://docs.warp.dev/)，以 Warp 官方为准。

## Warp 做得更好的

- **作为产品打磨过的终端。** 命令块；有内置 agent，也能带上你自己的命令行 agent（Claude Code、Codex、Gemini CLI 等）。
- **SSH。** SSH 里的命令块通过一个 SSH 包装器工作（它增强 bash 和 zsh 会话）。

## Solo 不一样的地方

- **完整的代码编辑器。** 按 Warp 的文档，它的编辑器有语言服务的语言是 Rust、Go、Python、TypeScript/JavaScript 和 C/C++。Solo 的是 Zed 的：多数语言都有语言服务器，其余可通过扩展添加，还有跳转、引用、调试器。
- **待审改动。** Solo 记录 agent 的每一轮：逐块保留或拒绝、回滚、诊断增量。
- **中文界面。** 按 Warp 排错页的说法，它的界面只有英文。
- **许可：** 两边都开源：Solo 是 GPL-3.0，Warp 客户端是 AGPL v3（UI 框架是 MIT）。

## 怎么选

要一个打磨好的终端，或者 Warp 自己的 agent 和功能：Warp。要在同一个窗口里读代码、审 agent 的改动，又在 Windows 上：可以试试 Solo。
