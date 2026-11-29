# Solo 和 Orca

[← 比较总览](index.md)

[Orca](https://github.com/stablyai/orca) 是目前用户最多的开源 ADE（agent 开发环境），由一家 YC 公司开发，更新很快。

> 核对于 2026-11-23（Orca v1.4.271，11-22 发布），以 Orca 官方为准。来源：它的 [README](https://github.com/stablyai/orca) 和[发布说明](https://github.com/stablyai/orca/releases)。

## Orca 做得更好的

- **功能面更广。** iOS 和 Android 手机端、聊天界面（和原始命令行可以切换）、通过 SSH 或远程 Orca Server 工作、能从 Slack、Linear、GitHub 触发的 bot（跑在你自己的 Claude Code 或 Codex 订阅上），还有语音听写到输入框。Solo 的手机端还在开发中，没有聊天界面和 bot。状态方面，用 hooks 或插件向 Solo 准确上报的 agent 有 9 个，另有 2 个可在设置里开启，其余靠读屏幕。
- **多平台。** Orca 有 macOS、Windows、Linux 版，Windows 版通过 SignPath 签名。Solo 只有 Windows 版：GitHub 上的安装程序没有签名，Microsoft Store 版由微软签名。
- **更成熟。** 用户多，问题被发现和修复得也快。

## Solo 不一样的地方

- **编辑器。** Orca 用 Monaco，它的 issue 区里点赞最多的需求有一大半是编辑器能力：多仓库同时看 diff（#1099）、"查找引用"返回空（#961）、希望内嵌 VS Code（#7754）。Solo 本身就是 Zed：语言服务器、跳转、引用、调试器、多窗口都是现成的，跨仓库的 agent 任务也支持。
- **待审改动。** 两边都能跟进任务的 PR：Orca 能根据 diff 起草提交和 PR，把失败的检查或评审意见发回给 agent；Solo 的 agent 看板显示失败的检查和新评论，能把它们发给任务的 agent。Solo 额外记录 agent 的每一轮：改动在你认可之前一直是待审的，可以逐块保留或拒绝、回滚到某一轮之前，并告诉你这一轮新增了几个错误。
- **agent 跑在你自己的终端里。** 用你自己装的 Claude Code、Codex 等命令行工具和订阅，Solo 默认只为单次会话加 hooks，不改你的配置。
- **两边都有内嵌浏览器。** Solo 的浏览器也能点选页面元素写批注发给 agent；打开设置后，Claude Code 和 Codex 能在里面打开网页、点击、填表、截图。

## 怎么选

需要手机端、远程机器、bot，或者 macOS、Linux：Orca。主要时间花在读代码、审 agent 的改动，项目离不开完整的语言服务器：可以试试 Solo。两者也可以一起用，agent 本身不绑定任何一边。
