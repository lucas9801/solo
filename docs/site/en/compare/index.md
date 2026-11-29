# Solo compared with other agent tools

[← Home](../index.md)

Plenty of tools help you run several AI agents at once. Here Solo is set beside five open-source ones: [Orca](orca.md), [T3 Code](t3code.md), [Paseo](paseo.md), [Lody](lody.md) and [Herdr](herdr.md). They're all active, and in many ways more mature than Solo; this page says where. Two tools that aren't agent managers but overlap with Solo have their own pages: [Zed](zed.md), which Solo is built on, and [Warp](warp.md), a terminal.

> Checked on 2026-11-23 against their READMEs, documentation and release notes. It may have changed since; their own sites are the reference. If something here is wrong, please [open an issue](https://github.com/lucas9801/solo/issues).

## In one line each

- **Orca**: the most complete desktop ADE, with phone apps, remote servers over SSH, bots and a built-in browser; its code editor is lighter.
- **T3 Code**: a control plane for coding agents on desktop, web and phone, with a worktree per thread and diff review; its README doesn't mention a code editor.
- **Paseo**: a background daemon with many clients (desktop, phone, web, CLI), kept by one developer, very open (CLI, SDK, MCP, plugins).
- **Lody**: for teams sharing one workspace; needs an account.
- **Herdr**: a terminal multiplexer, one Rust program, light and fast, no editor; also desktop and phone apps.
- **Solo**: a full code editor (Zed) around a terminal-first layout, with a built-in browser, focused on **reading and reviewing** what agents change.

## Side by side

| | Solo | Orca | T3 Code | Paseo | Lody | Herdr |
| --- | --- | --- | --- | --- | --- | --- |
| What it is | editor + terminal | desktop ADE | agent control plane: desktop, web, phone, CLI | daemon + desktop, phone, web, CLI | shared team workspace | terminal multiplexer, plus desktop and phone apps |
| Built with | Rust (Zed) | Electron | Electron + Expo | Electron + Expo | Electron | Rust |
| License | GPL-3.0 | MIT | MIT | Apache-2.0 | Apache-2.0 | Apache-2.0 |
| Code editor | full Zed: language servers, go to definition, references, debugger, multiple windows | Monaco, partial language server support | not mentioned in its README | yes | file browsing, external editor for editing | none |
| Where agents run | your own terminal and CLIs | terminal, or a chat view | your own agent subscriptions; any ACP agent | daemon; Claude through the Agent SDK | ACP | terminal |
| Reviewing changes | pending changes: keep or reject hunks, roll back, diagnostics per turn, document comments; the agent board follows each task's PR (failed checks, new comments) and sends the feedback to the agent | line comments, PRs | diff review, commit, push and PR in one step | changes view | diff comments | third-party plugins |
| Remote machines | in development (off for now) | SSH, remote Orca Server | local network, Tailscale, T3 Connect | direct TCP, Tailscale, other VPN | CLI on a remote server | saved SSH machines in one window |
| Phone | in development | yes | yes | full app | yes | yes, connects to your machines over SSH |
| Built-in browser | yes: pick page elements and send comments to the agent; Claude Code and Codex can drive it (off by default) | yes, pick page elements | not mentioned | yes | annotate elements | no |
| Platforms | **Windows only**: installer on GitHub (unsigned) or the Microsoft Store (Store-signed) | macOS, Windows, Linux; signed on Windows (SignPath) | macOS, Windows, Linux; winget and scoop | several | macOS, Windows, Linux | macOS, Windows, Linux (terminal program and desktop app) |
| Account | none | none | none | none | required | none |

## When Solo fits

- You still read the code yourself: big repositories, C++, game engines, projects that need language servers and a debugger.
- Most of your time goes into **seeing what an agent changed and deciding whether to keep it**, more than writing prompts.
- Agents often write plans and designs you need to read, comment on and have revised.
- You work on Windows.

## When something else fits better

- Following and answering agents from your phone: Orca, T3 Code, Paseo, Lody and Herdr have phone apps.
- Working on remote machines: Orca, Paseo, Herdr and T3 Code reach them; Solo's remote development is off for now.
- A team sharing one workspace: Lody.
- Just a light terminal multiplexer, no editor: Herdr.
- macOS or Linux: Solo is Windows only for now.

## Two more to know

- **[Zed](zed.md)** is the editor Solo is built on. For a plain editor, collaboration or macOS and Linux, Zed itself is the place.
- **[Warp](warp.md)** is a terminal with blocks and agents of its own, not an editor-first tool. It overlaps most with what Solo's terminal does.
