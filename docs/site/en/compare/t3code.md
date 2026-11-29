# Solo and T3 Code

[← Comparison](index.md)

[T3 Code](https://github.com/pingdotgg/t3code) is an open-source control plane for coding agents: you run Claude Code, Codex and others from a desktop app, the web, a phone or a command line.

> Checked on 2026-11-23 against T3 Code's [README](https://github.com/pingdotgg/t3code) and [release notes](https://github.com/pingdotgg/t3code/releases); its own site is the reference.

## Where T3 Code is ahead

- **Every screen.** Desktop apps for macOS, Windows and Linux, iOS and Android apps, a web app and a `t3` command. Remote access works over a local network, Tailscale or T3 Connect. Solo is Windows only, and its phone app is still in development.
- **More agents.** Claude Code, Codex, Cursor, OpenCode and others, plus any ACP agent; you can switch models mid-thread and have one agent hand tasks to another.
- **Closer to the pull request.** Each thread gets its own git worktree, with diff review and a one-button commit, push and pull request. Recent releases also connect Linear accounts and let agents file issues there. Solo has worktree tasks too, and its agent board follows each task's pull request (failed checks, new comments, ready to merge) and sends the feedback to the agent, but opening the pull request is a separate step.
- **Easy to install.** `winget install T3Tools.T3Code` or `scoop install extras/t3code`; MIT license. Outside agents can be connected over MCP.

## Where Solo differs

- **A code editor.** T3 Code's README doesn't mention one. Solo is a full editor (Zed): language servers, go to definition, references, a debugger, multiple windows.
- **Pending changes.** Solo records each turn of an agent: what it changed stays pending until you accept it, you keep or reject hunks, roll back to before a turn, and see how many errors a turn added.
- **Agents run in your own terminal**, as your own CLIs; Solo shows each one's status in its tab.
- **A built-in browser**, where you can pick page elements and send comments to the agent.
- **No account.**

## Which to pick

For a phone or web client, several platforms, or a pull-request flow around worktrees: T3 Code. For reading code closely, with an editor and per-turn review, on Windows: try Solo.
