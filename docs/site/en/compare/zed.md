# Solo and Zed

[← Comparison](index.md)

[Zed](https://github.com/zed-industries/zed) is a fast, collaborative code editor written in Rust. **Solo is built on it**: Solo's editor is Zed's, as of Zed's `main` of 2026-10-28 (version 1.28.0; see [UPSTREAM.md](https://github.com/lucas9801/solo/blob/main/UPSTREAM.md)).

> Checked on 2026-11-23 against Zed's [releases](https://github.com/zed-industries/zed/releases) (stable 1.29.3, 2026-11-20) and Solo's own code and [guide](../../../guide/en.md). Zed's own site is the reference.

## Where Zed is ahead

- **Newer.** Solo's editor stopped at Zed's `main` of 2026-10-28; later changes aren't in Solo yet.
- **Several platforms.** Zed has builds for macOS, Linux and Windows.
- **Collaboration and the features that need a Zed account**: channels, shared projects, Zed's hosted models, its edit predictions and web search. Solo removed them.
- **Its own agent panel.** Zed has an agent UI of its own; Solo has no agent panel and runs agents in the terminal.
- **Remote development.** Zed's release notes cover SSH and WSL connections. In Solo the code is there but off for now: set `SOLO_REMOTE_DEVELOPMENT=1` to try it (see the [guide](../../../guide/en.md)).
- **Startup.** A warm start takes Zed 0.7 s and Solo 2.1 s to a settled window, on one machine ([performance](../../../performance.md)).

## Where Solo differs

- **The terminal first.** The terminal fills the window and the editor opens on the right when needed.
- **Agent status** in each terminal tab, per-session hooks, and notifications when an agent needs you.
- **Pending changes:** keep or reject hunks, roll back by turn, diagnostics per turn.
- **Worktree tasks** for agents, a **built-in browser**, and a **Chinese interface**.
- **No account** and no telemetry.
- **Memory** is close: Solo's main process takes 113-122 MB and Zed's 124-133 MB with an empty window or a project open, and Solo adds about 78 MB per window for its terminal ([performance](../../../performance.md)).

## Which to pick

If you mostly write code yourself, work with others, or need macOS or Linux: Zed. If you mostly run agents in a terminal and review what they changed, on Windows: try Solo.
