# Solo and Lody

[← Comparison](index.md)

[Lody](https://lody.ai/docs/quickstart/) is an agent workspace for teams: several people share one workspace and follow the agents together.

> Checked on 2026-11-23 against Lody's [quickstart](https://lody.ai/docs/quickstart/); Lody's own site is the reference.

## Where Lody is ahead

- **Teamwork.** Workspaces are shared, so several people watch and review together. Solo is a single-user tool and doesn't do teams.
- **A phone app** for iOS and Android: add projects, and review and approve changes from the phone. Its CLI also runs on a remote server.
- **Review** of a session's diff, with diff comments.
- Native apps for macOS, Windows and Linux, plus the browser.

## Where Solo differs

- **No account.** Lody has you sign in or sign up when you first start it; Solo has no sign-up, no sign-in and no telemetry.
- **The editor.** Lody mostly browses files and leaves editing to an external editor; Solo includes the full Zed editor, with language servers, navigation and a debugger.
- **Diagnostics per turn:** after a turn, how many errors and warnings it added.
- **Agents run in your own terminal**, with your own CLIs and subscriptions.
- **A built-in browser.** Both let you annotate page elements and send them to the agent; Solo can also let Claude Code and Codex drive the browser (off by default).

## Which to pick

For a team: Lody. On your own, without an account, in projects you need a full editor to read: try Solo.
