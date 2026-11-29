# Solo 和 T3 Code

[← 比较总览](index.md)

[T3 Code](https://github.com/pingdotgg/t3code) 是开源的 coding agent 控制台：在桌面应用、网页、手机或命令行里运行 Claude Code、Codex 等 agent。

> 核对于 2026-11-23，来自 T3 Code 的 [README](https://github.com/pingdotgg/t3code) 和[发布说明](https://github.com/pingdotgg/t3code/releases)，以它的官方为准。

## T3 Code 做得更好的

- **哪个屏幕都有。** macOS、Windows、Linux 桌面版，iOS 和 Android 应用，网页版，还有 `t3` 命令。可以经局域网、Tailscale 或 T3 Connect 远程访问。Solo 只有 Windows 版，手机端还在开发中。
- **接的 agent 更多。** Claude Code、Codex、Cursor、OpenCode 等，以及任何 ACP agent；可以在同一线程里换模型，让一个 agent 把任务交给另一个。
- **离 PR 更近。** 每个线程一个 git worktree，能审 diff，一键提交、推送、开 PR。近期的版本还接了 Linear 账号，agent 可以在里面建 issue。Solo 也有 worktree 任务，agent 看板会跟进每个任务的 PR（检查失败、新评论、可以合并），能把反馈发给 agent，但开 PR 是单独的一步。
- **装起来方便。** `winget install T3Tools.T3Code` 或 `scoop install extras/t3code`；MIT 许可。还能用 MCP 接外部 agent。

## Solo 不一样的地方

- **代码编辑器。** T3 Code 的 README 没提。Solo 是完整的编辑器（Zed）：语言服务器、跳转、引用、调试器、多窗口。
- **待审改动。** Solo 记录 agent 的每一轮：改动在你认可之前一直是待审的，可以逐块保留或拒绝、回滚到某一轮之前，看这一轮新增了几个错误。
- **agent 跑在你自己的终端里**，用你自己的命令行工具；每个 agent 的状态显示在标签上。
- **内置浏览器**，可以点选页面元素写批注发给 agent。
- **不需要账号。**

## 怎么选

要手机或网页端、多平台，或围绕 worktree 的 PR 流程：T3 Code。要在 Windows 上用编辑器读透代码、按轮审阅：可以试试 Solo。
