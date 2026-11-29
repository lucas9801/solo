# Solo 和其他 agent 工具比较

[← 首页](../index.md)

做"同时管好几个 AI agent"这件事的工具不少。这里把 Solo 和五个开源的同类工具放在一起：[Orca](orca.md)、[T3 Code](t3code.md)、[Paseo](paseo.md)、[Lody](lody.md)、[Herdr](herdr.md)。它们都很活跃，很多方面比 Solo 成熟，下面会如实写出来。另有两个不属于 agent 管理器、但和 Solo 有重叠的工具，单独成页：Solo 的底子 [Zed](zed.md)，和终端 [Warp](warp.md)。

> 核对于 2026-11-23，来自它们的 README、官方文档和发布说明，以后可能会变，以各自的官网为准。发现写错了，欢迎[提 issue](https://github.com/lucas9801/solo/issues)。

## 一句话区别

- **Orca**：功能最全的桌面 ADE，有手机端、SSH 远程、bot 和内嵌浏览器，代码编辑器较轻。
- **T3 Code**：管 agent 的控制台，桌面、网页、手机都有，每个线程一个 worktree，能审 diff；README 没提代码编辑器。
- **Paseo**：后台守护进程加多端（桌面、手机、网页、命令行），一个人维护，很开放（CLI、SDK、MCP、插件）。
- **Lody**：面向团队，几个人共享工作区，需要登录。
- **Herdr**：终端复用器，一个 Rust 程序，轻、快，没有编辑器；另有桌面和手机 App。
- **Solo**：一个完整的代码编辑器（Zed）加以终端为中心的布局和内置浏览器，重点放在**读懂和审阅** agent 的改动。

## 对照表

| | Solo | Orca | T3 Code | Paseo | Lody | Herdr |
| --- | --- | --- | --- | --- | --- | --- |
| 形态 | 编辑器 + 终端 | 桌面 ADE | agent 控制台：桌面、网页、手机、命令行 | 守护进程 + 桌面、手机、网页、CLI | 团队共享工作区 | 终端复用器，另有桌面和手机 App |
| 技术 | Rust（Zed） | Electron | Electron + Expo | Electron + Expo | Electron | Rust |
| 许可 | GPL-3.0 | MIT | MIT | Apache-2.0 | Apache-2.0 | Apache-2.0 |
| 代码编辑器 | 完整的 Zed：语言服务器、跳转、引用、调试器、多窗口 | Monaco，语言服务器支持不全 | README 没提 | 有 | 浏览文件，编辑用外部编辑器 | 无 |
| agent 在哪跑 | 你自己的终端和命令行工具 | 终端，或聊天界面 | 你自己的 agent 订阅；任何 ACP agent | 守护进程；Claude 走 Agent SDK | ACP | 终端 |
| 审阅改动 | 待审改动：逐块保留或拒绝、回滚、诊断增量、文档批注；agent 看板跟进任务的 PR（检查失败、新评论），能把反馈发给 agent | 行批注、PR | 审 diff，一键提交、推送、开 PR | 改动视图 | diff 评论 | 第三方插件 |
| 远程机器 | 开发中（暂时关闭） | SSH、远程 Orca Server | 局域网、Tailscale、T3 Connect | 直连 TCP、Tailscale、其他 VPN | 命令行可跑在远程服务器上 | 保存的 SSH 机器放进同一个窗口 |
| 手机 | 开发中 | 有 | 有 | 完整 App | 有 | 有，经 SSH 直连你的机器 |
| 内嵌浏览器 | 有：点选页面元素写批注发给 agent；可让 Claude Code 和 Codex 操作（默认关） | 有，可以点选页面元素 | 没提 | 有 | 可以标注元素 | 无 |
| 平台 | **只有 Windows**：GitHub 安装程序（未签名）或 Microsoft Store（商店签名） | macOS、Windows、Linux，Windows 版经 SignPath 签名 | macOS、Windows、Linux；winget、scoop | 多平台 | macOS、Windows、Linux | macOS、Windows、Linux（终端程序和桌面 App） |
| 账号 | 不需要 | 不需要 | 不需要 | 不需要 | 需要登录 | 不需要 |

## 什么时候选 Solo

- 你还要自己读代码：大仓库、C++、游戏引擎这类离不开语言服务器和调试器的项目。
- 你主要的时间花在**看 agent 改了什么、决定留不留**，而不是写提示词。
- agent 常常写计划和设计文档，你要读、批注、让它改。
- 你在 Windows 上工作。

## 什么时候选别的

- 要在手机上随时盯着、回复 agent：Orca、T3 Code、Paseo、Lody、Herdr 都有手机端。
- 要连远程机器：Orca、Paseo、Herdr、T3 Code 都可以；Solo 的远程开发暂时关闭。
- 几个人一起用同一个工作区：Lody。
- 只要一个轻快的终端复用器，不需要编辑器：Herdr。
- 用 macOS 或 Linux：Solo 暂时只有 Windows 版。

## 另外两个

- **[Zed](zed.md)** 是 Solo 的底子。只要一个普通的编辑器、要协作，或者用 macOS、Linux，直接用 Zed。
- **[Warp](warp.md)** 是带命令块和自家 agent 的终端，不是编辑器优先的工具，和 Solo 的终端部分重叠最多。
