# Per-turn review: what each turn of an agent changed

[← Home](../index.md)

Agents often change a dozen files in one go. Looking at `git diff` once they're done, you can't tell which change served which step, and undoing just part of it is hard. Solo records an agent's work by turn: you send a prompt, it works until it stops, and that's one turn.

## How it works

1. Run an agent in a Solo terminal as usual, `claude` for example.
2. What it changes is pending until you accept it: the terminal's tab shows **"N files to review"**.
3. Open it to review the **pending changes**: each file against what you last accepted of it, so a file two turns changed shows both turns' hunks, each marked with its turn (with more than one turn, you can show one turn's at a time):
   - **keep** or **reject** each hunk, or all of them; rejecting works after a later turn changed the same file too;
   - comment on lines, then **send the comments and what you rejected to the agent at once** (pasted into its prompt, not sent);
   - files the agent is changing in the turn under way are locked until it ends;
   - **Turns** lists the turns: **View** shows what one turn changed, read only, and you can **roll back to before it**; a rollback can be undone.

Changes you don't review stay pending until the next turn ends, then they're accepted (not while the review is open). What you change yourself that doesn't touch the agent's hunks, and what you commit, isn't pending. The pending changes stay after Solo restarts; what the agent changed while Solo was closed (its terminal kept running) is pending too, marked "While Solo was closed".

## Diagnostics: did this turn break anything?

After a turn, Solo opens the changed files, waits for the language servers (rust-analyzer, clangd, TypeScript, ...) to check them, and compares the result with the start of the turn. The top of the review says:

> This turn added 2 errors and 1 warning, and fixed 3 errors

with each new problem's location and message below; click one to go there. Only the files the turn changed count, and problems that were there before don't.

Without a language server for the files, or when the check takes longer than a minute, it says "not checked" rather than pretending all is well.

## The review is an editor

Read code in the review as you would anywhere: go to definition, find references, search, and come back. A line above each hunk names the function or type it's in, so you don't scroll up for context.

## Your repository stays as it was

- Snapshots are stored in Solo's data folder. They don't change your branch, HEAD, index or stash, and don't write to the git object database.
- Rejecting a hunk restores only that hunk; other changes in the same file stay.
- Files ignored by `.gitignore` aren't snapshotted.
- A folder that isn't a git repository and has more than 20000 files (an engine's source tree, say) isn't snapshotted at all. For Claude Code, Solo keeps each file as it was just before the agent first edits it, so pending changes, keep, reject, comments and roll back work for the files it edits. Files a command or a build changed are listed by name only, with "No earlier version" and no keep or reject, and a roll back leaves them alone. Other agents get that list for every file they change. A folder that isn't a git repository and whose snapshot failed for another reason (it can't be read, say) is recorded file by file in the same way for that turn; a git repository whose snapshot failed, a drive or home folder (too broad) and a folder on a network share only list the files that changed, by name. Rolling back across turns that were recorded in different ways (some file by file, some snapshotted as a whole) is refused, with the reason on the page: roll those turns back one at a time.

## Which agents

| Agent | How Solo knows when a turn starts and ends |
| --- | --- |
| Claude Code, Codex, Copilot CLI | the agent reports it through hooks Solo adds for that session; most precise. Your configuration isn't changed |
| Gemini CLI, Cursor CLI, OpenCode, Qwen Code, Amp and twenty-odd others | per-agent rules read from its screen (the rules come from the open-source Herdr); may lag a moment |
| Any other program | can report its own status with [the status protocol](../../../agent-status-protocol.md) |

Claude Code also gets a **session timeline**: each turn's prompt, the files read and changed, the commands run and the final answer.
