# Solo and Herdr

[← Comparison](index.md)

[Herdr](https://github.com/herdrdev/herdr) is a terminal multiplexer made for agents: one program written in Rust that splits a terminal between several agents. There is also the Herdr app, for the desktop (macOS, Windows, Linux) and the phone (iPhone, iPad, Android), which connects straight to your machines over SSH.

> Checked on 2026-11-29 against Herdr's [README](https://github.com/herdrdev/herdr), [site](https://herdr.dev/), [install docs](https://herdr.dev/tui/docs/install/) and [releases](https://github.com/herdrdev/herdr/releases); Herdr's own site is the reference.

**Solo builds on Herdr's work:** the screen rules Solo uses to tell what twenty-odd agents are doing come from Herdr (Apache-2.0), with its copyright and license notice kept. Thanks to Herdr's maintainers.

## Where Herdr is ahead

- **Light and fast.** One program that works in any terminal; local and saved SSH machines show together in one window.
- **Sessions survive even the background service restarting:** it restores the layout and continues them. Solo keeps agents running through quitting and updates too, but if a terminal's background process itself fails, its session ends (Solo then offers to continue it).
- **Interfaces:** a CLI and a socket API, local executable plugins, plus a protocol for agents to report their own status.
- **Several platforms and a phone.** The terminal program runs on Windows (generally available, per its install docs) as well as macOS and Linux; the Herdr app adds a desktop app for macOS, Windows and Linux and a phone app for iPhone, iPad and Android that talks to your machines over SSH (Tailscale works too). Solo is Windows only and its phone app is still in development.

## Where Solo differs

- **An editor.** Herdr has none; Solo includes the full Zed, so reading code, navigating and debugging happen in the same window.
- **Pending changes.** Herdr relies on third-party plugins; Solo has it built in: keep or reject hunks, roll back, diagnostics per turn, document comments.
- **A graphical terminal:** command blocks, the input editor at the bottom, completions, paths that open with a click.
- **A built-in browser:** local pages open inside Solo, and you can pick elements and send comments to the agent.

## Which to pick

If you live in the terminal, want something light, or work on remote machines: Herdr. If you want an editor to understand what agents changed: try Solo.
