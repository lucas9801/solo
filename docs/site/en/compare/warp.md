# Solo and Warp

[← Comparison](index.md)

[Warp](https://github.com/warpdotdev/warp) is a terminal built around **blocks**: each command and its output form one unit you can copy, search, filter, bookmark and share. It has a coding agent of its own and also runs other command-line agents.

> Checked on 2026-11-23 against Warp's [repository](https://github.com/warpdotdev/warp) and [documentation](https://docs.warp.dev/); Warp's own site is the reference.

## Where Warp is ahead

- **A terminal made as a product.** Blocks, and a built-in agent as well as support for bringing your own CLI agent (Claude Code, Codex, Gemini CLI and others).
- **SSH.** Blocks over SSH work through an SSH wrapper (it enhances bash and zsh sessions).

## Where Solo differs

- **A full code editor.** According to Warp's docs its editor has language server support for Rust, Go, Python, TypeScript/JavaScript and C/C++. Solo's is Zed's: language servers for most languages, with more added through extensions, go to definition, references, a debugger.
- **Pending changes.** Solo records each turn of an agent: keep or reject hunks, roll back, diagnostics per turn.
- **A Chinese interface.** Warp's interface is English only, per its troubleshooting page.
- **License:** both are open source: Solo is GPL-3.0, Warp's client AGPL v3 (its UI framework MIT).

## Which to pick

For a polished terminal, or Warp's own agents and features: Warp. For reading code and reviewing what agents changed in the same window, on Windows: try Solo.
