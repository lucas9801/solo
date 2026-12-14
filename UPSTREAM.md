# Upstream: Zed

Solo is based on [Zed](https://github.com/zed-industries/zed). The first
commit of this repository is Zed's source, unchanged except that Zed's own
agent rules (`.rules`, `CLAUDE.md`, `AGENTS.md`) are left out; every later
commit is Solo's.

| | |
|---|---|
| Zed commit | [`4d847859f5506471bd80ca78ee6ced161b19a4e8`](https://github.com/zed-industries/zed/commit/4d847859f5506471bd80ca78ee6ced161b19a4e8) |
| Date | 2026-10-28 (Zed's `main`) |
| Zed version | 1.28.0 (Zed's `crates/zed/Cargo.toml`) |
| Imported in | the first commit |

When Zed is updated, change the table to the new commit.

## Merging a Zed update

Zed's changes since the base commit are applied as a patch, with a
three-way merge where they meet Solo's changes. In PowerShell, in the Solo
checkout, with a clone of Zed next to it (a blobless clone is enough:
`git clone --filter=blob:none --bare https://github.com/zed-industries/zed.git ..\solo-zed-upstream`):

```powershell
$zed  = "..\solo-zed-upstream"
$base = "4d847859f5506471bd80ca78ee6ced161b19a4e8"   # the table above
git -C $zed fetch origin --tags
$new  = git -C $zed rev-parse origin/main              # or a release tag, e.g. v1.29.0

# Zed's changes, without the files Solo removed from Zed, the files Zed
# added under directories Solo removed entirely (such as crates/collab), and
# Zed's own agent rules (.rules, CLAUDE.md, AGENTS.md). It lists what it
# left out. Paths Solo renamed (crates/zed -> crates/solo, zed_actions ->
# solo_actions, and the others in the script's RENAMED list) are written
# under Solo's names.
python script/zed-update-patch.py --zed $zed --base $base --new $new -o ..\zed.patch

# The three-way merge needs Zed's version of each file at the base: the
# first commit has it for the first update; after that, fetch it.
git fetch --no-tags --depth 1 https://github.com/zed-industries/zed.git $base

git switch -c upstream-update
git apply -3 --index ..\zed.patch
```

Then:

1. `git status` shows conflicts as `UU`. Resolve them keeping both Zed's
   change and Solo's (Solo's changes to Zed's code are marked `// SOLO:`).
   For `Cargo.lock`, take Zed's version and let cargo bring it up to date:
   `git checkout --theirs Cargo.lock`, then `cargo check -p solo --bin solo`.
2. New files (`A`) Zed added for things Solo removed but whose directory
   Solo still has (its own workflows in `.github/workflows`, bundling
   scripts in `script/`) can be removed with `git rm`.
3. Build and test as for any change, and fix Solo's code where Zed's APIs
   changed.
4. Change the table above to `$new`, its date and the version in Zed's
   `crates/zed/Cargo.toml`, and commit it all as one commit,
   "Update the editor base to <version>". The upstream commit is recorded
   only in the table above; commit messages, merge messages, tag messages
   and branch names never name the upstream editor (CI checks this with
   script/check-commit-messages.ps1).

The patch and the shallow fetch are only needed while merging; nothing from
them is pushed except the commit.

## Upstream changes picked one by one

Single upstream pull requests merged into Solo without updating the base
above. When the base is next updated past them, these are already in: take
upstream's side where they conflict. Each one is a single Solo commit.

| PR | Upstream commit | Solo commit | Upstream merge date | Picked |
|---|---|---|---|---|
| [#67607](https://github.com/zed-industries/zed/pull/67607) | [`88e9dce0e4`](https://github.com/zed-industries/zed/commit/88e9dce0e4901a96f46b889925437b98f5acd11a) | `0785e6cd` | 2026-11-30 | 2026-12-14 |
| [#67471](https://github.com/zed-industries/zed/pull/67471) | [`89722948b8`](https://github.com/zed-industries/zed/commit/89722948b89b5c35bbf963721d5148384b75c712) | `691aa84b` | 2026-11-25 | 2026-12-14 |
| [#66423](https://github.com/zed-industries/zed/pull/66423) | [`f4d40a2ccb`](https://github.com/zed-industries/zed/commit/f4d40a2ccb88dd660abd81b85256c0ffe7e25efb) | `a851083d` | 2026-11-02 | 2026-12-14 |
| [#66296](https://github.com/zed-industries/zed/pull/66296) | [`504a7f2cf2`](https://github.com/zed-industries/zed/commit/504a7f2cf25b817cda3998cab93473adef15f93c) | `ce3dabb1` | 2026-11-02 | 2026-12-14 |
| [#55739](https://github.com/zed-industries/zed/pull/55739) | [`9cb5f90e3c`](https://github.com/zed-industries/zed/commit/9cb5f90e3c493fb273230b14b95047fb41c5eab6) | `3f2b2890` | 2026-10-29 | 2026-12-14 |
| [#66387](https://github.com/zed-industries/zed/pull/66387) | [`b41a8b60a4`](https://github.com/zed-industries/zed/commit/b41a8b60a470e05b3bbb65512d47e7538dbb00e0) | `e4012939` | 2026-11-02 | 2026-12-14 |
| [#66855](https://github.com/zed-industries/zed/pull/66855) | [`78f5d7446c`](https://github.com/zed-industries/zed/commit/78f5d7446c55f6c1aa9b66e8111f6b3f4625ebb0) | `f8d577de` | 2026-11-12 | 2026-12-14 |
| [#66806](https://github.com/zed-industries/zed/pull/66806) | [`ba490197cf`](https://github.com/zed-industries/zed/commit/ba490197cfb8aed3514544e129ed83d9437ed56d) | `e5acdd8c` | 2026-11-12 | 2026-12-14 |
| [#66835](https://github.com/zed-industries/zed/pull/66835) | [`498af674ab`](https://github.com/zed-industries/zed/commit/498af674abe1f054869a4d77b5a96ed8a3f12008) | `f0c87a7c` | 2026-11-12 | 2026-12-14 |
| [#67023](https://github.com/zed-industries/zed/pull/67023) | [`96362135eb`](https://github.com/zed-industries/zed/commit/96362135eb98a011ac17b56a5c90cf77f9f597f1) | `7ed31b57` | 2026-11-18 | 2026-12-14 |
| [#67332](https://github.com/zed-industries/zed/pull/67332) | [`c671f77ffd`](https://github.com/zed-industries/zed/commit/c671f77ffdb5c2ad20246c72c4251ac65342827e) | `1d92a955` | 2026-11-23 | 2026-12-14 |
| [#66242](https://github.com/zed-industries/zed/pull/66242) | [`a1f2e21c2c`](https://github.com/zed-industries/zed/commit/a1f2e21c2c95c6679945d88996e8324a6cc97e47) | `644225c8` | 2026-11-09 | 2026-12-14 |
| [#67612](https://github.com/zed-industries/zed/pull/67612) | [`fff0e178b4`](https://github.com/zed-industries/zed/commit/fff0e178b4936f6753de84bff4213ad768ba6f22) | `b6e687eb` | 2026-11-29 | 2026-12-14 |
| [#67572](https://github.com/zed-industries/zed/pull/67572) | [`82f4d197c8`](https://github.com/zed-industries/zed/commit/82f4d197c848804207c2850f6771f2cbe22aa888) | `99d02025` | 2026-11-28 | 2026-12-14 |
| [#67160](https://github.com/zed-industries/zed/pull/67160) | [`264f0b67be`](https://github.com/zed-industries/zed/commit/264f0b67bea11b407dc22596fb0e2126f86ada0d) | `c3936e57` | 2026-11-18 | 2026-12-14 |
| [#67581](https://github.com/zed-industries/zed/pull/67581) (`trim_suffix` replaced by `strip_suffix`, which builds on Solo's Rust 1.98) | [`1ee5d079e0`](https://github.com/zed-industries/zed/commit/1ee5d079e0c70319134f3579db345be210b808bb) | `ca7aec92` | 2026-11-28 | 2026-12-14 |
| [#67265](https://github.com/zed-industries/zed/pull/67265) | [`1b88c16c8d`](https://github.com/zed-industries/zed/commit/1b88c16c8d6f57fb086ea5a19e833fea31e3df63) | `ac6c342f` | 2026-12-01 | 2026-12-14 |
| [#67513](https://github.com/zed-industries/zed/pull/67513) | [`383727c80a`](https://github.com/zed-industries/zed/commit/383727c80abb64256aa8f933446b1f1c2018b75d) | `a85ed535` | 2026-12-02 | 2026-12-14 |
| [#67024](https://github.com/zed-industries/zed/pull/67024) | [`e5be9608dd`](https://github.com/zed-industries/zed/commit/e5be9608ddd4cb0f2f179e1c0014f0a3a0337260) | `ae3a876c` | 2026-11-17 | 2026-12-14 |
| [#66264](https://github.com/zed-industries/zed/pull/66264) | [`1663af412c`](https://github.com/zed-industries/zed/commit/1663af412c625417759561c0d15ab5a1668aafa1) | `ec019254` | 2026-10-29 | 2026-12-14 |

Skipped: none so far.

Tests that failed on Solo's `main` (9f05e51c) before these picks, not
caused by them: `project`'s `context_server_store::test_http_server_authenticates_on_initialize_401`
exits with 0xc0000409, and `git_ui`'s `text_diff_view::tests::test_diffing_clipboard_with_leading_whitespace_against_line`,
`multi_diff_view::tests::test_unified_diff_view` and
`project_diff::tests::test_excerpts_are_ordered_by_path` do not finish on Windows.
