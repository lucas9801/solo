# Solo and Orca

[← Comparison](index.md)

[Orca](https://github.com/stablyai/orca) is the most widely used open-source ADE (agent development environment), built by a YC company and updated quickly.

> Checked on 2026-11-23 (Orca v1.4.271, 2026-11-22); Orca's own site is the reference. Sources: its [README](https://github.com/stablyai/orca) and [release notes](https://github.com/stablyai/orca/releases).

## Where Orca is ahead

- **More ground covered.** Phone apps for iOS and Android, a chat view next to the raw CLI, remote work over SSH or a remote Orca Server, bots that Slack, Linear or GitHub can trigger (running on your own Claude Code or Codex subscription), and voice dictation into the prompt. Solo's phone app is still in development, and Solo has no chat view or bots. For status, 9 agents report to Solo through hooks or plugins, 2 more can be turned on in settings, and the rest are read from the screen.
- **Several platforms.** Orca runs on macOS, Windows and Linux, and its Windows build is signed through SignPath. Solo is Windows only: the installer on GitHub is unsigned, and the Microsoft Store version is signed by Microsoft.
- **More mature.** More users, so problems are found and fixed sooner.

## Where Solo differs

- **The editor.** Orca uses Monaco, and much of its most-upvoted wishlist is about editing: diffs across several repositories at once (#1099), "find references" returning nothing (#961), embedding VS Code (#7754). Solo is Zed: language servers, go to definition, references, the debugger and multiple windows are there, and agent tasks can span repositories.
- **Pending changes.** Both follow a task's pull request: Orca drafts commits and pull requests from a diff and sends failing checks or review comments back to an agent; Solo's agent board shows failed checks and new comments and sends them to the task's agent. Solo also records each turn of an agent: what it changed stays pending until you accept it, you keep or reject hunks, roll back to before a turn, and see how many errors the turn added.
- **Agents run in your own terminal**, with the Claude Code, Codex or other CLIs and subscriptions you already have; by default Solo adds hooks for each session only and doesn't change your configuration.
- **Both have a built-in browser.** In Solo's you can also pick page elements and send comments to the agent; with a setting turned on, Claude Code and Codex can open pages, click, fill forms and take screenshots in it.

## Which to pick

For a phone app, remote machines, bots, or macOS or Linux: Orca. If most of your time is reading code and reviewing what agents changed, in projects that need full language servers: try Solo. They can be used side by side too; the agents aren't tied to either.
