# Solo 和 Zed

[← 比较总览](index.md)

[Zed](https://github.com/zed-industries/zed) 是 Rust 写的、快速的、支持协作的代码编辑器。**Solo 就是在它的基础上做的**：Solo 的编辑器是 Zed 2026-10-28 的 `main`（1.28.0 版，见 [UPSTREAM.md](https://github.com/lucas9801/solo/blob/main/UPSTREAM.md)）。

> 核对于 2026-11-23，来自 Zed 的[发布页](https://github.com/zed-industries/zed/releases)（稳定版 1.29.3，11-20）和 Solo 自己的代码与[用户指南](../../../guide/zh-CN.md)，以 Zed 官方为准。

## Zed 做得更好的

- **更新。** Solo 的编辑器停在 Zed 2026-10-28 的 `main`，之后的改动还没带进来。
- **多平台。** Zed 有 macOS、Linux、Windows 版。
- **协作，以及要 Zed 账号的功能**：频道、共享项目、Zed 托管的模型、它的编辑预测和网页搜索。Solo 都删了。
- **自带的 agent 面板。** Zed 有自己的 agent 界面；Solo 没有 agent 面板，agent 在终端里跑。
- **远程开发。** Zed 的发布说明里有 SSH 和 WSL 连接。Solo 里代码在，但暂时关闭：设环境变量 `SOLO_REMOTE_DEVELOPMENT=1` 可以试用（见[用户指南](../../../guide/zh-CN.md)）。
- **启动。** 热启动到画面不再变化，Zed 0.7 秒，Solo 2.1 秒，来自同一台机器（[性能](../../../performance.md)）。

## Solo 不一样的地方

- **终端为主。** 终端占满窗口，要看代码时编辑器从右边打开。
- **agent 状态**显示在每个终端标签上，每次会话单独加 hooks，agent 需要你时发通知。
- **待审改动**：逐块保留或拒绝、按轮回滚、诊断增量。
- agent 的 **worktree 任务**、**内置浏览器**和**中文界面**。
- **不需要账号**，没有遥测。
- **内存**接近：空窗口或打开项目时，Solo 主进程 113–122 MB，Zed 124–133 MB；Solo 每个窗口的终端另加约 78 MB（[性能](../../../performance.md)）。

## 怎么选

主要自己写代码、要和别人协作，或者用 macOS、Linux：Zed。主要在终端里跑 agent、审它们的改动，又在 Windows 上：可以试试 Solo。
