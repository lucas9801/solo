use super::{HoverTarget, HoveredWord, TerminalView};
use crate::session_files::MAX_EXISTING_FILES;
use anyhow::Result;
use editor::items::open_resolved_target;
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Task, TaskExt, WeakEntity, Window};
use project::Project;
use std::{io::BufRead as _, path::PathBuf, time::Duration};
use terminal::PathLikeTarget;
#[cfg(not(test))]
use workspace::path_link::resolve_link_near;
#[cfg(test)]
use workspace::path_link::{
    BackgroundPathChecks, OpenTargetFoundBy, resolve_link_with_fs_checks,
};
use workspace::path_link::{OtherTabTarget, PathMatching, ResolvedLink, find_in_other_tabs};
use workspace::{Workspace, path_link::OpenTarget};

pub(super) fn hover_path_like_target(
    workspace: &WeakEntity<Workspace>,
    hovered_word: HoveredWord,
    path_like_target: &PathLikeTarget,
    session_files: Vec<PathBuf>,
    cx: &mut Context<TerminalView>,
) -> Task<()> {
    #[cfg(not(test))]
    {
        possible_hover_target(workspace, hovered_word, path_like_target, session_files, cx)
    }
    #[cfg(test)]
    {
        possible_hover_target(
            workspace,
            hovered_word,
            path_like_target,
            session_files,
            cx,
            BackgroundPathChecks::LocalFileSystem,
        )
    }
}

fn possible_hover_target(
    workspace: &WeakEntity<Workspace>,
    hovered_word: HoveredWord,
    path_like_target: &PathLikeTarget,
    session_files: Vec<PathBuf>,
    cx: &mut Context<TerminalView>,
    #[cfg(test)] background_path_checks: BackgroundPathChecks,
) -> Task<()> {
    // SOLO: files only other tabs have are links only for the link menu to
    // offer: with the menu off, they aren't searched for on every hover.
    let link_menu =
        <terminal::terminal_settings::TerminalSettings as settings::Settings>::get_global(cx)
            .link_menu;
    let purpose = if link_menu == settings::TerminalLinkMenu::Never {
        LinkPurpose::HoverHereOnly
    } else {
        LinkPurpose::Hover
    };
    let resolution_task = resolve_path_like_target(
        workspace,
        path_like_target,
        session_files,
        purpose,
        cx,
        #[cfg(test)]
        background_path_checks,
    );
    cx.spawn(async move |terminal_view, cx| {
        let resolution = resolution_task.await;
        terminal_view
            .update(cx, |terminal_view, cx| {
                let link_menu =
                    <terminal::terminal_settings::TerminalSettings as settings::Settings>::get_global(cx)
                        .link_menu;
                terminal_view.hover = match &resolution {
                    Some(PathLinkResolution::Here(link)) => Some(HoverTarget {
                        tooltip: link_tooltip(link),
                        hovered_word,
                    }),
                    // A link to the other tabs' files, for the link menu to
                    // offer; with the menu off, no link, as before.
                    Some(PathLinkResolution::InOtherTabs(found))
                        if link_menu != settings::TerminalLinkMenu::Never =>
                    {
                        found.first().map(|first| HoverTarget {
                            tooltip: other_tab_tooltip(first, found.len()),
                            hovered_word,
                        })
                    }
                    Some(PathLinkResolution::InOtherTabs(_)) | None => None,
                };
                cx.notify();
            })
            .ok();
    })
}

/// SOLO: the tooltip of a link to a file only other project tabs have.
fn other_tab_tooltip(first: &OtherTabTarget, count: usize) -> String {
    let path = first
        .target
        .path()
        .to_string(&|path: &PathBuf| path.to_string_lossy().into_owned());
    match (util::i18n::is_chinese(), count) {
        (true, 1) => format!("{}标签：{path}", first.tab_name),
        (true, _) => format!("{}标签：{path} 等 {count} 个", first.tab_name),
        (false, 1) => format!("In {}: {path}", first.tab_name),
        (false, _) => format!("In {}: {path} (1 of {count})", first.tab_name),
    }
}

/// SOLO: the tooltip of a path link: the full path of the file it opens,
/// and how many files of its name there are when which one is a guess.
fn link_tooltip(link: &ResolvedLink) -> String {
    let path = link
        .target
        .path()
        .to_string(&|path: &PathBuf| path.to_string_lossy().into_owned());
    if !link.ambiguous {
        return path;
    }
    let count = link.total;
    if util::i18n::is_chinese() {
        format!("{path} 等 {count} 个同名文件")
    } else {
        format!("{path} (1 of {count} files with this name)")
    }
}

pub(super) fn open_path_like_target(
    workspace: &WeakEntity<Workspace>,
    terminal_view: &mut TerminalView,
    path_like_target: &PathLikeTarget,
    window: &mut Window,
    cx: &mut Context<TerminalView>,
) {
    #[cfg(not(test))]
    {
        possibly_open_target(workspace, terminal_view, path_like_target, window, cx)
            .detach_and_log_err(cx)
    }
    #[cfg(test)]
    {
        possibly_open_target(
            workspace,
            terminal_view,
            path_like_target,
            window,
            cx,
            BackgroundPathChecks::LocalFileSystem,
        )
        .detach_and_log_err(cx)
    }
}

/// SOLO: a click resolves the link itself, the same way hovering does
/// ([`resolve_path_like_target`]), instead of relying on the hover having
/// found it: a click right after the mouse arrived, or on a link whose
/// hover gave up, still opens it.
fn possibly_open_target(
    workspace: &WeakEntity<Workspace>,
    _terminal_view: &mut TerminalView,
    path_like_target: &PathLikeTarget,
    window: &mut Window,
    cx: &mut Context<TerminalView>,
    #[cfg(test)] background_path_checks: BackgroundPathChecks,
) -> Task<Result<Option<OpenTarget>>> {
    let workspace = workspace.clone();
    let path_like_target = path_like_target.clone();
    cx.spawn_in(window, async move |terminal_view, cx| {
        let resolution = terminal_view
            .update(cx, |terminal_view, cx| {
                resolve_path_like_target(
                    &workspace,
                    &path_like_target,
                    terminal_view.session_files(path_like_target.working_directory.as_deref(), cx),
                    LinkPurpose::Click,
                    cx,
                    #[cfg(test)]
                    background_path_checks,
                )
            })?
            .await;
        // SOLO: a guess (`ambiguous`) still opens the first file, and a file
        // only other tabs have opens nothing, until the link menu can ask.
        let Some(PathLinkResolution::Here(link)) = resolution else {
            return Ok(None);
        };
        let open_target = link.target;
        let opened = open_resolved_target(&workspace, &open_target, cx).await?;
        Ok(opened.then_some(open_target))
    })
}

/// SOLO: what a path link is resolved for: hovering gives up on the other
/// project tabs after a moment; a click waits for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkPurpose {
    Hover,
    /// Hovering when files only other tabs have aren't offered: they
    /// aren't searched for.
    HoverHereOnly,
    Click,
}

/// SOLO: how long hovering a path link searches the other project tabs.
const HOVER_OTHER_TABS_BUDGET: Duration = Duration::from_millis(50);
/// SOLO: how many of the files of a link's name are checked for the line it
/// names, to rank them.
const MAX_ROW_CHECKS: usize = 8;

/// SOLO: what a path link means.
#[derive(Clone, Debug)]
pub(crate) enum PathLinkResolution {
    /// Files in this tab's folders, the terminal's folder or elsewhere on
    /// disk, best first; [`ResolvedLink::ambiguous`] when which one is a
    /// guess.
    Here(ResolvedLink),
    /// Files only other (loaded) project tabs have.
    InOtherTabs(Vec<OtherTabTarget>),
}

/// SOLO: what a path link means, for its tooltip and its click alike. A bare
/// position (`:3788`) put in the file named nearest before it is tried in
/// the other files named before it too, nearest first, and goes to the first
/// that exists and has that line; when none does, to the nearest that exists.
/// When a name stands before the position (`destroy_child (:207)`), a file
/// also has to have the name within a few lines of that one; the files the
/// agent in the terminal touched (`session_files`, latest first) are tried
/// after those named before it. Several files of the link's name are ranked,
/// the line it names counting too, and the one the agent touched first; when
/// none is found here, the other project tabs are searched.
pub(crate) fn resolve_path_like_target(
    workspace: &WeakEntity<Workspace>,
    path_like_target: &PathLikeTarget,
    session_files: Vec<PathBuf>,
    purpose: LinkPurpose,
    cx: &mut App,
    #[cfg(test)] background_path_checks: BackgroundPathChecks,
) -> Task<Option<PathLinkResolution>> {
    let resolve = {
        let workspace = workspace.clone();
        let working_directory = path_like_target.working_directory.clone();
        let context_paths = path_like_target.context_paths.clone();
        let session_files = session_files.clone();
        move |maybe_path: &str, cx: &App| {
            #[cfg(not(test))]
            {
                resolve_link_near(
                    &workspace,
                    PathMatching::Heuristic,
                    maybe_path,
                    working_directory.as_deref(),
                    &context_paths,
                    &session_files,
                    cx,
                )
            }
            #[cfg(test)]
            {
                resolve_link_with_fs_checks(
                    &workspace,
                    PathMatching::Heuristic,
                    maybe_path,
                    working_directory.as_deref(),
                    &context_paths,
                    &session_files,
                    cx,
                    background_path_checks,
                )
            }
        }
    };
    let Some(project) = workspace
        .upgrade()
        .map(|workspace| workspace.read(cx).project().clone())
    else {
        return Task::ready(None);
    };
    // All are resolved at once, so hovering waits for the slowest one, not
    // for all of them in turn.
    let candidates = std::iter::once(resolve(&path_like_target.maybe_path, cx))
        .chain(
            path_like_target
                .position_files
                .iter()
                .map(|maybe_path| resolve(maybe_path, cx)),
        )
        .collect::<Vec<_>>();
    let has_position_files = !path_like_target.position_files.is_empty();
    let symbol = path_like_target.position_symbol.clone();
    let position = position_of(path_like_target);
    let workspace = workspace.clone();
    let maybe_path = path_like_target.maybe_path.clone();
    cx.spawn(async move |cx| {
        let candidates = futures::future::join_all(candidates).await;
        // What reading the candidates for the name found of the lines, so
        // the fallback doesn't read them again.
        let mut known_rows = Vec::new();
        let with_symbol = match symbol {
            Some(symbol) => {
                link_with_symbol(
                    &candidates,
                    &symbol,
                    position,
                    &session_files,
                    &resolve,
                    &project,
                    &mut known_rows,
                    cx,
                )
                .await
            }
            None => None,
        };
        let link = match with_symbol {
            Some(link) => Some(link),
            None => {
                nearest_with_row(candidates, has_position_files, &known_rows, &project, cx).await
            }
        };
        match link {
            Some(link) if link.candidates.len() > 1 => Some(PathLinkResolution::Here(
                rank_by_rows(link, &project, cx).await,
            )),
            Some(link) => Some(PathLinkResolution::Here(link)),
            None if purpose == LinkPurpose::HoverHereOnly => None,
            None => {
                let budget = (purpose == LinkPurpose::Hover).then_some(HOVER_OTHER_TABS_BUDGET);
                let in_other_tabs = cx
                    .update(|cx| find_in_other_tabs(&workspace, &maybe_path, budget, cx))
                    .await;
                (!in_other_tabs.is_empty())
                    .then_some(PathLinkResolution::InOtherTabs(in_other_tabs))
            }
        }
    })
}

/// SOLO: the first of the candidates that has the line, else the nearest that
/// exists, rather than no link when the nearest isn't a file at all
/// (`classes.getptr`). Without files named before the position, the line isn't
/// looked for.
async fn nearest_with_row(
    candidates: Vec<Option<ResolvedLink>>,
    has_position_files: bool,
    known_rows: &[Option<bool>],
    project: &Entity<Project>,
    cx: &mut AsyncApp,
) -> Option<ResolvedLink> {
    if has_position_files {
        for (index, candidate) in candidates.iter().flatten().enumerate() {
            let has = match known_rows.get(index).copied().flatten() {
                Some(has) => has,
                None => has_row(&candidate.target, project, cx).await,
            };
            if has {
                return Some(candidate.clone());
            }
        }
    }
    candidates.into_iter().flatten().next()
}

/// SOLO: the line and column a link names.
fn position_of(path_like_target: &PathLikeTarget) -> (Option<u32>, Option<u32>) {
    let text = &path_like_target.maybe_path;
    let position = if text.starts_with(':') {
        util::paths::PathWithPosition::parse_str(&format!("_{text}"))
    } else {
        util::paths::PathWithPosition::parse_str(text)
    };
    (position.row, position.column)
}

/// SOLO: the first file, among the candidates and then the files the agent
/// touched, that exists, has the line and has `symbol` within a few lines of
/// it.
async fn link_with_symbol(
    candidates: &[Option<ResolvedLink>],
    symbol: &str,
    (row, column): (Option<u32>, Option<u32>),
    session_files: &[PathBuf],
    resolve: &impl Fn(&str, &App) -> Task<Option<ResolvedLink>>,
    project: &Entity<Project>,
    known_rows: &mut Vec<Option<bool>>,
    cx: &mut AsyncApp,
) -> Option<ResolvedLink> {
    let row = row?;
    let mut tried: Vec<PathBuf> = Vec::new();
    for candidate in candidates.iter().flatten() {
        tried.push(candidate.target.path().path.clone());
        let check = check_lines(&candidate.target, project, Some(symbol), cx).await;
        known_rows.push(Some(check.has_row));
        if check.has_row && check.near_symbol {
            return Some(candidate.clone());
        }
    }
    if session_files.is_empty() {
        return None;
    }
    for file in existing_files(session_files, project, cx).await {
        if tried
            .iter()
            .any(|tried| workspace::path_link::same_file_path(tried, &file))
        {
            continue;
        }
        let mut text = format!("{}:{row}", file.display());
        if let Some(column) = column {
            text.push_str(&format!(":{column}"));
        }
        let Some(link) = cx.update(|cx| resolve(&text, cx)).await else {
            continue;
        };
        let check = check_lines(&link.target, project, Some(symbol), cx).await;
        if check.has_row && check.near_symbol {
            return Some(link);
        }
    }
    None
}

/// SOLO: the first [`MAX_EXISTING_FILES`] of `files` that are files, found
/// in the background.
async fn existing_files(
    files: &[PathBuf],
    project: &Entity<Project>,
    cx: &mut AsyncApp,
) -> Vec<PathBuf> {
    let Some(fs) = project.read_with(cx, |project, _| {
        project.is_local().then(|| project.fs().clone())
    }) else {
        return Vec::new();
    };
    let files = files.to_vec();
    cx.background_spawn(async move {
        let mut existing = Vec::new();
        for file in files {
            if existing.len() == MAX_EXISTING_FILES {
                break;
            }
            if terminal::path_is_on_network(&file.to_string_lossy()) {
                continue;
            }
            // Only regular files: a pipe or a device (`/dev/zero`, which has
            // no length) would block reading it, and an empty file has no
            // name in it.
            if fs
                .metadata(&file)
                .await
                .ok()
                .flatten()
                .is_some_and(|metadata| !metadata.is_dir && !metadata.is_fifo && metadata.len > 0)
            {
                existing.push(file);
            }
        }
        existing
    })
    .await
}

/// SOLO: ranks several files of a link's name again, now knowing whether
/// the first few have the line it names.
async fn rank_by_rows(
    link: ResolvedLink,
    project: &Entity<Project>,
    cx: &mut AsyncApp,
) -> ResolvedLink {
    let total = link.total;
    let mut candidates = link.candidates;
    if candidates
        .first()
        .is_some_and(|candidate| candidate.target.path().row.is_some())
    {
        for candidate in candidates.iter_mut().take(MAX_ROW_CHECKS) {
            candidate.rank.has_row = Some(has_row(&candidate.target, project, cx).await);
        }
    }
    ResolvedLink::from_candidates(candidates)
        .map(|ranked| ranked.with_total(total))
        .unwrap_or(ResolvedLink {
            target: link.target,
            candidates: Vec::new(),
            ambiguous: link.ambiguous,
            total,
        })
}

/// SOLO: whether the file `target` is has the line it names: counted in its
/// buffer when it's open, else read from disk up to that line, in the
/// background. A remote file, or one that can't be read, is taken to have it.
async fn has_row(target: &OpenTarget, project: &Entity<Project>, cx: &mut AsyncApp) -> bool {
    check_lines(target, project, None, cx).await.has_row
}

/// SOLO: what is known of the line a link names in the file it opens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LineCheck {
    /// The file has the line.
    has_row: bool,
    /// The name asked for is within [`SYMBOL_LINES`] lines of it. Not known
    /// (`false`) for a file that can't be read.
    near_symbol: bool,
}

/// SOLO: how many lines above and below the line a link names the name
/// before it is looked for in.
const SYMBOL_LINES: u32 = 3;
/// SOLO: a file with a longer line, or more bytes before the lines looked
/// at, isn't read (minified code, a binary file, a device).
const MAX_LINE_BYTES: u64 = 64 * 1024;
const MAX_SCAN_BYTES: usize = 8 * 1024 * 1024;

/// SOLO: the [`LineCheck`] of the file `target` is, from its buffer when
/// it's open, else read from disk in the background. With a name, the file is
/// read only up to [`SYMBOL_LINES`] lines past the line the link names, once
/// for both the line and the name.
async fn check_lines(
    target: &OpenTarget,
    project: &Entity<Project>,
    symbol: Option<&str>,
    cx: &mut AsyncApp,
) -> LineCheck {
    if !target.is_file() {
        return LineCheck::default();
    }
    let unknown = LineCheck {
        has_row: true,
        near_symbol: false,
    };
    let Some(row) = target.path().row else {
        return unknown;
    };
    if symbol.is_none() && row <= 1 {
        return unknown;
    }
    let row = row.max(1);
    let path = target.path().path.clone();
    let word = symbol.map(symbol_word).map(str::to_string);
    let window_word = word.clone();
    let (open_buffer, fs) = project.read_with(cx, |project, cx| {
        let open_buffer = project
            .find_project_path(&path, cx)
            .and_then(|project_path| project.get_open_buffer(&project_path, cx))
            .map(|buffer| {
                let snapshot = buffer.read(cx).snapshot();
                let max_point = snapshot.max_point();
                // A trailing newline doesn't start another line.
                let lines = if max_point.column == 0 && max_point.row > 0 {
                    max_point.row
                } else {
                    max_point.row + 1
                };
                let near_symbol = window_word.is_some_and(|word| {
                    let first = row.saturating_sub(SYMBOL_LINES + 1);
                    let last = (row + SYMBOL_LINES - 1).min(max_point.row);
                    first <= last
                        && contains_word(
                            &snapshot
                                .text_for_range(
                                    language::Point::new(first, 0)
                                        ..language::Point::new(last, snapshot.line_len(last)),
                                )
                                .collect::<String>(),
                            &word,
                        )
                });
                LineCheck {
                    has_row: lines >= row,
                    near_symbol,
                }
            });
        (
            open_buffer,
            project.is_local().then(|| project.fs().clone()),
        )
    });
    if let Some(check) = open_buffer {
        return check;
    }
    let Some(fs) = fs else {
        return unknown;
    };
    cx.background_spawn(async move {
        let Ok(file) = fs.open_sync(&path).await else {
            return unknown;
        };
        match word {
            Some(word) => {
                scan_lines(std::io::BufReader::new(file), row, &word).unwrap_or(unknown)
            }
            None => LineCheck {
                has_row: has_line(file, row).unwrap_or(true),
                near_symbol: false,
            },
        }
    })
    .await
}

/// SOLO: the last part of a name (`bar` of `Foo::bar`), which is what a
/// line shows of a method defined outside its class.
fn symbol_word(symbol: &str) -> &str {
    symbol.rsplit("::").next().unwrap_or(symbol)
}

/// SOLO: whether `text` has `word` as a whole word (not as part of a longer
/// name).
fn contains_word(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let is_name_char = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + word.len()..].chars().next();
        !before.is_some_and(is_name_char) && !after.is_some_and(is_name_char)
    })
}

/// SOLO: reads lines of `file` up to [`SYMBOL_LINES`] past `row` (1-based),
/// and tells whether it has line `row` and `word` within [`SYMBOL_LINES`] of
/// it.
fn scan_lines(
    mut file: impl std::io::BufRead,
    row: u32,
    word: &str,
) -> std::io::Result<LineCheck> {
    let first = row.saturating_sub(SYMBOL_LINES).max(1);
    let last = row + SYMBOL_LINES;
    let mut line = Vec::new();
    let mut lines = 0;
    let mut total = 0;
    let mut near_symbol = false;
    while lines < last {
        line.clear();
        let read = std::io::Read::take(&mut file, MAX_LINE_BYTES + 1).read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        total += read;
        if (!line.ends_with(b"\n") && read as u64 > MAX_LINE_BYTES) || total > MAX_SCAN_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "not text to look through",
            ));
        }
        lines += 1;
        if !near_symbol && lines >= first {
            near_symbol = contains_word(&String::from_utf8_lossy(&line), word);
        }
    }
    Ok(LineCheck {
        has_row: lines >= row,
        near_symbol,
    })
}

/// SOLO: whether `file` has a line `row` (1-based), reading only as far as it.
fn has_line(mut file: impl std::io::Read, row: u32) -> std::io::Result<bool> {
    let mut buffer = [0; 64 * 1024];
    let mut newlines = 0;
    let mut ends_in_newline = true;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        for byte in &buffer[..read] {
            if *byte == b'\n' {
                newlines += 1;
                if newlines >= row {
                    return Ok(true);
                }
            }
        }
        ends_in_newline = buffer[read - 1] == b'\n';
    }
    Ok(newlines + u32::from(!ends_in_newline) >= row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use project::Project;
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use terminal::{
        HoveredWord, Point, Range, TerminalBuilder,
        terminal_settings::{AlternateScroll, CursorShape},
    };
    use util::path;
    use util::paths::PathStyle;
    use workspace::{AppState, MultiWorkspace};

    async fn init_test(
        app_cx: &mut TestAppContext,
        trees: impl IntoIterator<Item = (&str, serde_json::Value)>,
        worktree_roots: impl IntoIterator<Item = &str>,
    ) -> impl AsyncFnMut(
        HoveredWord,
        PathLikeTarget,
        BackgroundPathChecks,
    ) -> (Option<HoverTarget>, Option<OpenTarget>) {
        init_test_with_session(app_cx, trees, worktree_roots, None).await
    }

    /// `init_test` with an agent in the terminal: its session is the
    /// transcript `session` lists (one JSON value a line, as Claude Code
    /// writes them), bound the way a hook's report binds it, and it works in
    /// `working_directory`.
    async fn init_test_with_session(
        app_cx: &mut TestAppContext,
        trees: impl IntoIterator<Item = (&str, serde_json::Value)>,
        worktree_roots: impl IntoIterator<Item = &str>,
        session: Option<(&str, Vec<serde_json::Value>)>,
    ) -> impl AsyncFnMut(
        HoveredWord,
        PathLikeTarget,
        BackgroundPathChecks,
    ) -> (Option<HoverTarget>, Option<OpenTarget>) {
        let fs = app_cx.update(AppState::test).fs.as_fake().clone();

        app_cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        for (path, tree) in trees {
            fs.insert_tree(path, tree).await;
        }

        let project: gpui::Entity<Project> = Project::test(
            fs.clone(),
            worktree_roots.into_iter().map(Path::new),
            app_cx,
        )
        .await;

        app_cx.run_until_parked();
        let (multi_workspace, cx) = app_cx
            .add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let terminal = app_cx.new(|cx| {
            TerminalBuilder::new_display_only(
                CursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        let workspace_a = workspace.clone();
        let (terminal_view, cx) = app_cx.add_window_view(|window, cx| {
            TerminalView::new(
                terminal,
                workspace_a.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            )
        });

        let session_directory = session.map(|(working_directory, transcript)| {
            let directory = tempfile::tempdir().expect("a temporary folder");
            let path = directory.path().join("session.jsonl");
            let text = transcript
                .iter()
                .map(|line| format!("{line}
"))
                .collect::<String>();
            std::fs::write(&path, text).expect("a transcript");
            terminal_view.update_in(cx, |view, window, cx| {
                view.set_agent_session(
                    agent_sessions::SessionLocation {
                        agent: agent_sessions::AgentKind::ClaudeCode,
                        session_id: "session".to_string(),
                        path,
                        modified: None,
                        matched_by: agent_sessions::MatchedBy::Reported,
                    },
                    cx,
                );
                view.agent_hook(
                    terminal::shell_integration::AgentHook {
                        kind: terminal::shell_integration::AgentHookKind::PromptSubmitted,
                        sent_at_ms: Some(1),
                        session_id: None,
                        raw_session_id: None,
                        agent: Some("claude".to_string()),
                        working_directory: Some(PathBuf::from(working_directory)),
                        background_tasks: None,
                    },
                    window,
                    cx,
                );
            });
            directory
        });
        cx.run_until_parked();

        async move |hovered_word: HoveredWord,
                    path_like_target: PathLikeTarget,
                    background_path_checks: BackgroundPathChecks|
                    -> (Option<HoverTarget>, Option<OpenTarget>) {
            let _keep_the_transcript = &session_directory;
            let workspace_a = workspace.clone();
            terminal_view
                .update(cx, |terminal_view, cx| {
                    possible_hover_target(
                        &workspace_a.downgrade(),
                        hovered_word,
                        &path_like_target,
                        terminal_view.session_files(path_like_target.working_directory.as_deref(), cx),
                        cx,
                        background_path_checks,
                    )
                })
                .await;

            let hover_target =
                terminal_view.read_with(cx, |terminal_view, _| terminal_view.hover.clone());

            let open_target = terminal_view
                .update_in(cx, |terminal_view, window, cx| {
                    possibly_open_target(
                        &workspace.downgrade(),
                        terminal_view,
                        &path_like_target,
                        window,
                        cx,
                        background_path_checks,
                    )
                })
                .await
                .expect("Failed to possibly open target");

            (hover_target, open_target)
        }
    }

    async fn test_path_like_simple(
        test_path_like: &mut impl AsyncFnMut(
            HoveredWord,
            PathLikeTarget,
            BackgroundPathChecks,
        ) -> (Option<HoverTarget>, Option<OpenTarget>),
        maybe_path: &str,
        tooltip: &str,
        working_directory: Option<PathBuf>,
        background_path_checks: BackgroundPathChecks,
        open_target_found_by: OpenTargetFoundBy,
        file: &str,
        line: u32,
    ) {
        let (hover_target, open_target) = test_path_like(
            HoveredWord {
                word: maybe_path.to_string(),
                word_match: Range::new(Point::new(0, 0), Point::new(0, 0)),
                id: 0,
            },
            PathLikeTarget {
                maybe_path: maybe_path.to_string(),
                working_directory,
                context_paths: Vec::new(),
                position_files: Vec::new(),
                position_symbol: None,
            },
            background_path_checks,
        )
        .await;

        let Some(hover_target) = hover_target else {
            assert!(
                hover_target.is_some(),
                "Hover target should not be `None` at {file}:{line}:"
            );
            return;
        };

        // SOLO: when files of the name rank the same, the tooltip says how
        // many there are ("(1 of 2 files with this name)").
        assert_eq!(
            hover_target.tooltip.split(" (1 of ").next().unwrap_or_default(),
            tooltip,
            "Tooltip mismatch at {file}:{line}:"
        );
        assert_eq!(
            hover_target.hovered_word.word, maybe_path,
            "Hovered word mismatch at {file}:{line}:"
        );

        let Some(open_target) = open_target else {
            assert!(
                open_target.is_some(),
                "Open target should not be `None` at {file}:{line}:"
            );
            return;
        };

        assert_eq!(
            open_target.path().path,
            Path::new(tooltip),
            "Open target path mismatch at {file}:{line}:"
        );

        assert_eq!(
            open_target.found_by(),
            open_target_found_by,
            "Open target found by mismatch at {file}:{line}:"
        );
    }

    macro_rules! none_or_some_pathbuf {
        (None) => {
            None
        };
        ($cwd:literal) => {
            Some($crate::PathBuf::from(path!($cwd)))
        };
    }

    macro_rules! test_path_like {
        (
            $test_path_like:expr,
            $maybe_path:literal,
            $tooltip:literal,
            $cwd:tt,
            $found_by:expr
        ) => {{
            test_path_like!(
                $test_path_like,
                $maybe_path,
                $tooltip,
                $cwd,
                BackgroundPathChecks::LocalFileSystem,
                $found_by
            );
            test_path_like!(
                $test_path_like,
                $maybe_path,
                $tooltip,
                $cwd,
                BackgroundPathChecks::ProjectPathResolution,
                $found_by
            );
        }};

        (
            $test_path_like:expr,
            $maybe_path:literal,
            $tooltip:literal,
            $cwd:tt,
            $background_fs_checks:path,
            $found_by:expr
        ) => {
            test_path_like_simple(
                &mut $test_path_like,
                path!($maybe_path),
                path!($tooltip),
                none_or_some_pathbuf!($cwd),
                $background_fs_checks,
                $found_by,
                std::file!(),
                std::line!(),
            )
            .await
        };
    }

    // Note the arms of `test`, `test_local`, and `test_remote` should be collapsed once macro
    // metavariable expressions (#![feature(macro_metavar_expr)]) are stabilized.
    // See https://github.com/rust-lang/rust/issues/83527
    #[doc = "test_path_likes!(<cx>, <trees>, <worktrees>, { $(<tests>;)+ })"]
    macro_rules! test_path_likes {
        ($cx:expr, $trees:expr, $worktrees:expr, { $($tests:expr;)+ }) => { {
            let mut test_path_like = init_test($cx, $trees, $worktrees).await;
            #[doc ="test!(<hovered maybe_path>, <expected tooltip>, <terminal cwd> "]
            #[doc ="\\[, found by \\])"]
            #[allow(unused_macros)]
            macro_rules! test {
                ($maybe_path:literal, $tooltip:literal, $cwd:tt) => {
                    test_path_like!(
                        test_path_like,
                        $maybe_path,
                        $tooltip,
                        $cwd,
                        OpenTargetFoundBy::WorktreeExact
                    )
                };
                ($maybe_path:literal, $tooltip:literal, $cwd:tt, $found_by:ident) => {
                    test_path_like!(
                        test_path_like,
                        $maybe_path,
                        $tooltip,
                        $cwd,
                        OpenTargetFoundBy::$found_by
                    )
                }
            }
            #[doc ="test_local!(<hovered maybe_path>, <expected tooltip>, <terminal cwd> "]
            #[doc ="\\[, found by \\])"]
            #[allow(unused_macros)]
            macro_rules! test_local {
                ($maybe_path:literal, $tooltip:literal, $cwd:tt) => {
                    test_path_like!(
                        test_path_like,
                        $maybe_path,
                        $tooltip,
                        $cwd,
                        BackgroundPathChecks::LocalFileSystem,
                        OpenTargetFoundBy::WorktreeExact
                    )
                };
                ($maybe_path:literal, $tooltip:literal, $cwd:tt, $found_by:ident) => {
                    test_path_like!(
                        test_path_like,
                        $maybe_path,
                        $tooltip,
                        $cwd,
                        BackgroundPathChecks::LocalFileSystem,
                        OpenTargetFoundBy::$found_by
                    )
                }
            }
            #[doc ="test_remote!(<hovered maybe_path>, <expected tooltip>, <terminal cwd> "]
            #[doc ="\\[, found by \\])"]
            #[allow(unused_macros)]
            macro_rules! test_remote {
                ($maybe_path:literal, $tooltip:literal, $cwd:tt) => {
                    test_path_like!(
                        test_path_like,
                        $maybe_path,
                        $tooltip,
                        $cwd,
                        BackgroundPathChecks::ProjectPathResolution,
                        OpenTargetFoundBy::WorktreeExact
                    )
                };
                ($maybe_path:literal, $tooltip:literal, $cwd:tt, $found_by:ident) => {
                    test_path_like!(
                        test_path_like,
                        $maybe_path,
                        $tooltip,
                        $cwd,
                        BackgroundPathChecks::ProjectPathResolution,
                        OpenTargetFoundBy::$found_by
                    )
                }
            }
            $($tests);+
        } }
    }

    #[gpui::test]
    async fn one_folder_worktree(cx: &mut TestAppContext) {
        test_path_likes!(
            cx,
            vec![(
                path!("/test"),
                json!({
                    "lib.rs": "",
                    "test.rs": "",
                }),
            )],
            vec![path!("/test")],
            {
                test!("lib.rs", "/test/lib.rs", None);
                test!("/test/lib.rs", "/test/lib.rs", None);
                test!("test.rs", "/test/test.rs", None);
                test!("/test/test.rs", "/test/test.rs", None);
            }
        )
    }

    #[gpui::test]
    async fn mixed_worktrees(cx: &mut TestAppContext) {
        test_path_likes!(
            cx,
            vec![
                (
                    path!("/"),
                    json!({
                        "file.txt": "",
                    }),
                ),
                (
                    path!("/test"),
                    json!({
                        "lib.rs": "",
                        "test.rs": "",
                        "file.txt": "",
                    }),
                ),
            ],
            vec![path!("/file.txt"), path!("/test")],
            {
                test!("file.txt", "/file.txt", "/");
                test!("/file.txt", "/file.txt", "/");

                test!("lib.rs", "/test/lib.rs", "/test");
                test!("test.rs", "/test/test.rs", "/test");
                test!("file.txt", "/test/file.txt", "/test");

                test!("/test/lib.rs", "/test/lib.rs", "/test");
                test!("/test/test.rs", "/test/test.rs", "/test");
                test!("/test/file.txt", "/test/file.txt", "/test");
            }
        )
    }

    #[gpui::test]
    async fn worktree_file_preferred(cx: &mut TestAppContext) {
        test_path_likes!(
            cx,
            vec![
                (
                    path!("/"),
                    json!({
                        "file.txt": "",
                    }),
                ),
                (
                    path!("/test"),
                    json!({
                        "file.txt": "",
                    }),
                ),
            ],
            vec![path!("/test")],
            {
                test!("file.txt", "/test/file.txt", "/test");
            }
        )
    }

    mod issues {
        use super::*;

        // https://github.com/zed-industries/zed/issues/28407
        #[gpui::test]
        async fn issue_28407_siblings(cx: &mut TestAppContext) {
            test_path_likes!(
                cx,
                vec![(
                    path!("/dir1"),
                    json!({
                        "dir 2": {
                            "C.py": ""
                        },
                        "dir 3": {
                            "C.py": ""
                        },
                    }),
                )],
                vec![path!("/dir1")],
                {
                    test!("C.py", "/dir1/dir 2/C.py", "/dir1", WorktreeScan);
                    test!("C.py", "/dir1/dir 2/C.py", "/dir1/dir 2");
                    test!("C.py", "/dir1/dir 3/C.py", "/dir1/dir 3");
                }
            )
        }

        // https://github.com/zed-industries/zed/issues/28407
        // See https://github.com/zed-industries/zed/issues/34027
        // See https://github.com/zed-industries/zed/issues/33498
        #[gpui::test]
        async fn issue_28407_nesting(cx: &mut TestAppContext) {
            test_path_likes!(
                cx,
                vec![(
                    path!("/project"),
                    json!({
                        "lib": {
                            "src": {
                                "main.rs": "",
                                "only_in_lib.rs": ""
                            },
                        },
                        "src": {
                            "main.rs": ""
                        },
                    }),
                )],
                vec![path!("/project")],
                {
                    test!("main.rs", "/project/src/main.rs", "/project/src");
                    test!("main.rs", "/project/lib/src/main.rs", "/project/lib/src");

                    test!("src/main.rs", "/project/src/main.rs", "/project");
                    test!("src/main.rs", "/project/src/main.rs", "/project/src");
                    test!("src/main.rs", "/project/lib/src/main.rs", "/project/lib");

                    test!("lib/src/main.rs", "/project/lib/src/main.rs", "/project");
                    test!(
                        "lib/src/main.rs",
                        "/project/lib/src/main.rs",
                        "/project/src"
                    );
                    test!(
                        "lib/src/main.rs",
                        "/project/lib/src/main.rs",
                        "/project/lib"
                    );
                    test!(
                        "lib/src/main.rs",
                        "/project/lib/src/main.rs",
                        "/project/lib/src"
                    );
                    test!(
                        "src/only_in_lib.rs",
                        "/project/lib/src/only_in_lib.rs",
                        "/project/lib/src",
                        WorktreeScan
                    );
                }
            )
        }

        // https://github.com/zed-industries/zed/issues/28339
        #[gpui::test]
        async fn issue_28339(cx: &mut TestAppContext) {
            test_path_likes!(
                cx,
                vec![(
                    path!("/tmp"),
                    json!({
                        "issue28339": {
                            "foo": {
                                "bar.txt": ""
                            },
                        },
                    }),
                )],
                vec![path!("/tmp")],
                {
                    test_local!(
                        "foo/./bar.txt",
                        "/tmp/issue28339/foo/bar.txt",
                        "/tmp/issue28339",
                        WorktreeExact
                    );
                    test_local!(
                        "foo/../foo/bar.txt",
                        "/tmp/issue28339/foo/bar.txt",
                        "/tmp/issue28339",
                        WorktreeExact
                    );
                    test_local!(
                        "foo/..///foo/bar.txt",
                        "/tmp/issue28339/foo/bar.txt",
                        "/tmp/issue28339",
                        WorktreeExact
                    );
                    test_local!(
                        "issue28339/../issue28339/foo/../foo/bar.txt",
                        "/tmp/issue28339/foo/bar.txt",
                        "/tmp/issue28339",
                        WorktreeExact
                    );
                    test_local!(
                        "./bar.txt",
                        "/tmp/issue28339/foo/bar.txt",
                        "/tmp/issue28339/foo",
                        WorktreeExact
                    );
                    test_local!(
                        "../foo/bar.txt",
                        "/tmp/issue28339/foo/bar.txt",
                        "/tmp/issue28339/foo",
                        WorktreeExact
                    );
                }
            )
        }

        // https://github.com/zed-industries/zed/issues/28339
        #[gpui::test]
        async fn issue_28339_remote(cx: &mut TestAppContext) {
            test_path_likes!(
                cx,
                vec![(
                    path!("/tmp"),
                    json!({
                        "issue28339": {
                            "foo": {
                                "bar.txt": ""
                            },
                        },
                    }),
                )],
                vec![path!("/tmp")],
                {
                    test_remote!(
                        "foo/./bar.txt",
                        "/tmp/issue28339/foo/bar.txt",
                        "/tmp/issue28339"
                    );
                    test_remote!(
                        "foo/../foo/bar.txt",
                        "/tmp/issue28339/foo/bar.txt",
                        "/tmp/issue28339"
                    );
                    test_remote!(
                        "foo/..///foo/bar.txt",
                        "/tmp/issue28339/foo/bar.txt",
                        "/tmp/issue28339"
                    );
                    test_remote!(
                        "issue28339/../issue28339/foo/../foo/bar.txt",
                        "/tmp/issue28339/foo/bar.txt",
                        "/tmp/issue28339"
                    );
                    test_remote!(
                        "./bar.txt",
                        "/tmp/issue28339/foo/bar.txt",
                        "/tmp/issue28339/foo"
                    );
                    test_remote!(
                        "../foo/bar.txt",
                        "/tmp/issue28339/foo/bar.txt",
                        "/tmp/issue28339/foo"
                    );
                }
            )
        }

        // https://github.com/zed-industries/zed/issues/34027
        #[gpui::test]
        async fn issue_34027(cx: &mut TestAppContext) {
            test_path_likes!(
                cx,
                vec![(
                    path!("/tmp/issue34027"),
                    json!({
                        "test.txt": "",
                        "foo": {
                            "test.txt": "",
                        }
                    }),
                ),],
                vec![path!("/tmp/issue34027")],
                {
                    test!("test.txt", "/tmp/issue34027/test.txt", "/tmp/issue34027");
                    test!(
                        "test.txt",
                        "/tmp/issue34027/foo/test.txt",
                        "/tmp/issue34027/foo"
                    );
                }
            )
        }

        // https://github.com/zed-industries/zed/issues/34027
        #[gpui::test]
        async fn issue_34027_siblings(cx: &mut TestAppContext) {
            test_path_likes!(
                cx,
                vec![(
                    path!("/test"),
                    json!({
                        "sub1": {
                            "file.txt": "",
                        },
                        "sub2": {
                            "file.txt": "",
                        }
                    }),
                ),],
                vec![path!("/test")],
                {
                    test!("file.txt", "/test/sub1/file.txt", "/test/sub1");
                    test!("file.txt", "/test/sub2/file.txt", "/test/sub2");
                    test!("sub1/file.txt", "/test/sub1/file.txt", "/test/sub1");
                    test!("sub2/file.txt", "/test/sub2/file.txt", "/test/sub2");
                    test!("sub1/file.txt", "/test/sub1/file.txt", "/test/sub2");
                    test!("sub2/file.txt", "/test/sub2/file.txt", "/test/sub1");
                }
            )
        }

        // https://github.com/zed-industries/zed/issues/34027
        #[gpui::test]
        async fn issue_34027_nesting(cx: &mut TestAppContext) {
            test_path_likes!(
                cx,
                vec![(
                    path!("/test"),
                    json!({
                        "sub1": {
                            "file.txt": "",
                            "subsub1": {
                                "file.txt": "",
                            }
                        },
                        "sub2": {
                            "file.txt": "",
                            "subsub1": {
                                "file.txt": "",
                            }
                        }
                    }),
                ),],
                vec![path!("/test")],
                {
                    test!(
                        "file.txt",
                        "/test/sub1/subsub1/file.txt",
                        "/test/sub1/subsub1"
                    );
                    test!(
                        "file.txt",
                        "/test/sub2/subsub1/file.txt",
                        "/test/sub2/subsub1"
                    );
                    test!(
                        "subsub1/file.txt",
                        "/test/sub1/subsub1/file.txt",
                        "/test",
                        WorktreeScan
                    );
                    test!(
                        "subsub1/file.txt",
                        "/test/sub1/subsub1/file.txt",
                        "/test",
                        WorktreeScan
                    );
                    test!(
                        "subsub1/file.txt",
                        "/test/sub1/subsub1/file.txt",
                        "/test/sub1"
                    );
                    test!(
                        "subsub1/file.txt",
                        "/test/sub2/subsub1/file.txt",
                        "/test/sub2"
                    );
                    test!(
                        "subsub1/file.txt",
                        "/test/sub1/subsub1/file.txt",
                        "/test/sub1/subsub1",
                        WorktreeScan
                    );
                }
            )
        }

        // https://github.com/zed-industries/zed/issues/34027
        #[gpui::test]
        async fn issue_34027_non_worktree_local_file(cx: &mut TestAppContext) {
            test_path_likes!(
                cx,
                vec![
                    (
                        path!("/"),
                        json!({
                            "file.txt": "",
                        }),
                    ),
                    (
                        path!("/test"),
                        json!({
                            "file.txt": "",
                        }),
                    ),
                ],
                vec![path!("/test")],
                {
                    // Note: Opening a non-worktree file adds that file as a single file worktree.
                    test_local!("file.txt", "/file.txt", "/", BackgroundPathResolution);
                }
            )
        }

        // https://github.com/zed-industries/zed/issues/34027
        #[gpui::test]
        async fn issue_34027_non_worktree_remote_file(cx: &mut TestAppContext) {
            test_path_likes!(
                cx,
                vec![
                    (
                        path!("/"),
                        json!({
                            "file.txt": "",
                        }),
                    ),
                    (
                        path!("/test"),
                        json!({
                            "file.txt": "",
                        }),
                    ),
                ],
                vec![path!("/test")],
                {
                    // Note: Opening a non-worktree file adds that file as a single file worktree.
                    test_remote!("file.txt", "/file.txt", "/", BackgroundPathResolution);
                    test_remote!("/test/file.txt", "/test/file.txt", "/");
                }
            )
        }

        // https://github.com/zed-industries/zed/issues/39159
        #[gpui::test]
        async fn issue_39159_remote_absolute_path_outside_worktree(cx: &mut TestAppContext) {
            test_path_likes!(
                cx,
                vec![
                    (
                        path!("/tmp"),
                        json!({
                            "a.txt": "",
                        }),
                    ),
                    (
                        path!("/code/project"),
                        json!({
                            "src": {
                                "lib.rs": "",
                            },
                        }),
                    ),
                ],
                vec![path!("/code/project")],
                {
                    test_remote!(
                        "/tmp/a.txt",
                        "/tmp/a.txt",
                        "/code/project",
                        BackgroundPathResolution
                    );
                }
            )
        }

        // See https://github.com/zed-industries/zed/issues/34027
        #[gpui::test]
        // SOLO: fixed by ranking files of a name (the shorter path and the
        // one in the terminal's folder win), so no longer expected to fail.
        async fn issue_34027_gaps(cx: &mut TestAppContext) {
            test_path_likes!(
                cx,
                vec![(
                    path!("/project"),
                    json!({
                        "lib": {
                            "src": {
                                "main.rs": ""
                            },
                        },
                        "src": {
                            "main.rs": ""
                        },
                    }),
                )],
                vec![path!("/project")],
                {
                    test!("main.rs", "/project/src/main.rs", "/project", WorktreeScan);
                    test!(
                        "main.rs",
                        "/project/lib/src/main.rs",
                        "/project/lib",
                        WorktreeScan
                    );
                }
            )
        }

        // See https://github.com/zed-industries/zed/issues/34027
        #[gpui::test]
        #[should_panic(expected = "Tooltip mismatch")]
        async fn issue_34027_overlap(cx: &mut TestAppContext) {
            test_path_likes!(
                cx,
                vec![(
                    path!("/project"),
                    json!({
                        "lib": {
                            "src": {
                                "main.rs": ""
                            },
                        },
                        "src": {
                            "main.rs": ""
                        },
                    }),
                )],
                vec![path!("/project")],
                {
                    // Finds "/project/src/main.rs"
                    test!(
                        "src/main.rs",
                        "/project/lib/src/main.rs",
                        "/project/lib/src"
                    );
                }
            )
        }
    }

    // SOLO: of several files of a name, the one near the paths written around it.
    #[gpui::test]
    async fn test_scan_prefers_file_near_context_paths(cx: &mut TestAppContext) {
        let mut test_path_like = init_test(
            cx,
            vec![(
                path!("/godot"),
                json!({
                    "modules": {
                        "ai_generator": { "register_types.cpp": "" },
                        "dynamicbone": {
                            "register_types.cpp": "",
                            "runtime": { "dynamic_bone_collider_3d.h": "" },
                        },
                    },
                }),
            )],
            vec![path!("/godot")],
        )
        .await;
        let mut opened = Vec::new();
        for context_paths in [Vec::new(), vec!["dynamic_bone_collider_3d.h".to_string()]] {
            let (_, open_target) = test_path_like(
                HoveredWord {
                    word: "register_types.cpp:19".to_string(),
                    word_match: Range::new(Point::new(0, 0), Point::new(0, 0)),
                    id: 0,
                },
                PathLikeTarget {
                    maybe_path: "register_types.cpp:19".to_string(),
                    working_directory: Some(PathBuf::from(path!("/godot"))),
                    context_paths,
                    position_files: Vec::new(),
                    position_symbol: None,
                },
                BackgroundPathChecks::LocalFileSystem,
            )
            .await;
            let open_target = open_target.expect("register_types.cpp should open");
            assert_eq!(open_target.found_by(), OpenTargetFoundBy::WorktreeScan);
            assert_eq!(open_target.path().row, Some(19));
            opened.push(open_target.path().path.clone());
        }
        assert_eq!(
            opened,
            [
                PathBuf::from(path!("/godot/modules/ai_generator/register_types.cpp")),
                PathBuf::from(path!("/godot/modules/dynamicbone/register_types.cpp")),
            ]
        );
    }

    /// SOLO: a file of `lines` lines.
    fn lines(lines: usize) -> String {
        "x\n".repeat(lines)
    }

    #[test]
    fn test_has_line() {
        let has = |text: &str, row| has_line(text.as_bytes(), row).unwrap();
        assert!(has("a\nb\nc\n", 3));
        assert!(!has("a\nb\nc\n", 4));
        assert!(has("a\nb\nc", 3));
        assert!(!has("a\nb\nc", 4));
        assert!(!has("", 2));
        assert!(has(&lines(5399), 3788));
        assert!(!has(&lines(2945), 3788));
    }

    // SOLO: a bare position goes to the first file named before it that
    // exists and has the line, and the tooltip names the file a click opens.
    #[gpui::test]
    async fn test_bare_position_in_file_with_line(cx: &mut TestAppContext) {
        let mut test_path_like = init_test(
            cx,
            vec![(
                path!("/godot"),
                json!({
                    "core": { "object": { "class_db.cpp": lines(700) } },
                    "main": { "main.cpp": lines(5399) },
                    "modules": { "gdscript": { "gdscript.cpp": lines(2945) } },
                }),
            )],
            vec![path!("/godot")],
        )
        .await;
        let cases = [
            // Case one: gdscript.cpp has no line 3788.
            (
                "gdscript.cpp:3788",
                vec!["main.cpp:3788"],
                path!("/godot/main/main.cpp"),
                3788,
            ),
            // Case two: there's no file `classes.getptr`.
            (
                "classes.getptr:588",
                vec!["class_db.cpp:588"],
                path!("/godot/core/object/class_db.cpp"),
                588,
            ),
            (
                "classes.getptr:634",
                vec!["class_db.cpp:634"],
                path!("/godot/core/object/class_db.cpp"),
                634,
            ),
            // The nearest wins when it has the line, though others do too.
            (
                "class_db.cpp:600",
                vec!["main.cpp:600", "gdscript.cpp:600"],
                path!("/godot/core/object/class_db.cpp"),
                600,
            ),
            // None has the line: the nearest.
            (
                "class_db.cpp:6000",
                vec!["gdscript.cpp:6000", "main.cpp:6000"],
                path!("/godot/core/object/class_db.cpp"),
                6000,
            ),
        ];
        for (maybe_path, position_files, expected_path, expected_row) in cases {
            for background_path_checks in [
                BackgroundPathChecks::LocalFileSystem,
                BackgroundPathChecks::ProjectPathResolution,
            ] {
                let (hover_target, open_target) = test_path_like(
                    HoveredWord {
                        word: maybe_path.to_string(),
                        word_match: Range::new(Point::new(0, 0), Point::new(0, 0)),
                        id: 0,
                    },
                    PathLikeTarget {
                        maybe_path: maybe_path.to_string(),
                        working_directory: Some(PathBuf::from(path!("/godot"))),
                        context_paths: Vec::new(),
                        position_files: position_files.iter().map(|s| s.to_string()).collect(),
                        position_symbol: None,
                    },
                    background_path_checks,
                )
                .await;
                let open_target = open_target.expect("a target should open");
                assert_eq!(
                    open_target.path().path,
                    Path::new(expected_path),
                    "{maybe_path}"
                );
                assert_eq!(open_target.path().row, Some(expected_row), "{maybe_path}");
                assert_eq!(
                    hover_target.expect("a tooltip should show").tooltip,
                    format!("{expected_path}:{expected_row}"),
                    "{maybe_path}"
                );
            }
        }
    }

    // SOLO: a terminal in the solo tab whose claude works in
    // godot_engine, a folder no worktree holds, prints `object.h:163-164`.
    #[gpui::test]
    async fn test_bare_file_name_outside_the_worktrees(cx: &mut TestAppContext) {
        let mut test_path_like = init_test(
            cx,
            vec![
                (path!("/solo"), json!({ "README.md": "" })),
                (
                    path!("/godot"),
                    json!({
                        ".git": { "object.h": "" },
                        "core": { "object": { "object.h": lines(200) } },
                    }),
                ),
            ],
            vec![path!("/solo")],
        )
        .await;
        // Inside a worktree, only the worktrees are searched, as before. (First:
        // opening the file below adds it to the workspace.)
        for (working_directory, expected) in [
            (path!("/solo"), None),
            (path!("/godot"), Some(path!("/godot/core/object/object.h"))),
        ] {
            let (_, open_target) = test_path_like(
                HoveredWord {
                    word: "object.h:163".to_string(),
                    word_match: Range::new(Point::new(0, 0), Point::new(0, 0)),
                    id: 0,
                },
                PathLikeTarget {
                    maybe_path: "object.h:163".to_string(),
                    working_directory: Some(PathBuf::from(working_directory)),
                    context_paths: Vec::new(),
                    position_files: Vec::new(),
                    position_symbol: None,
                },
                BackgroundPathChecks::LocalFileSystem,
            )
            .await;
            assert_eq!(
                open_target
                    .as_ref()
                    .map(|target| target.path().path.as_path()),
                expected.map(Path::new),
                "{working_directory}"
            );
            if expected.is_some() {
                assert_eq!(open_target.unwrap().path().row, Some(163));
            }
        }
    }

    // SOLO: an open buffer's lines count, not the file's on disk.
    #[gpui::test]
    async fn test_has_row_counts_open_buffer(cx: &mut TestAppContext) {
        let fs = cx.update(AppState::test).fs.as_fake().clone();
        fs.insert_tree(path!("/godot"), json!({ "a.cpp": lines(10) }))
            .await;
        let project = Project::test(fs, [Path::new(path!("/godot"))], cx).await;
        let target = OpenTarget::Path(
            util::paths::PathWithPosition {
                path: PathBuf::from(path!("/godot/a.cpp")),
                row: Some(15),
                column: None,
            },
            false,
            OpenTargetFoundBy::BackgroundPathResolution,
        );
        let mut async_cx = cx.to_async();
        assert!(!has_row(&target, &project, &mut async_cx).await);

        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/godot/a.cpp"), cx)
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            let end = buffer.len();
            buffer.edit([(end..end, lines(10))], None, cx);
        });
        assert!(has_row(&target, &project, &mut async_cx).await);
    }

    /// SOLO: the five `Array.h` of Unreal Engine (case as on disk), in the
    /// order a traversal meets them, with as many lines as each roughly has.
    /// (A git repository: outside one, folders deeper than
    /// `file_scan_depth` aren't indexed.)
    fn unreal_array_headers() -> serde_json::Value {
        json!({
            ".git": {},
            "Extras": { "ThirdPartyNotUE": { "libimobiledevice": { "src": {
                "libimobiledevice-vs": { "libplist": { "include": { "plist": {
                    "Array.h": lines(100),
                } } } }
            } } } },
            "Source": {
                "Runtime": {
                    "Core": { "Public": { "Containers": { "Array.h": lines(3500) } } },
                    "Experimental": { "ChaosCore": { "Public": { "Chaos": {
                        "Array.h": lines(300),
                        "Vector.h": "",
                    } } } },
                    "Solaris": { "uLangCore": { "Public": { "uLang": { "Common": {
                        "Containers": { "Array.h": lines(1500) },
                    } } } } },
                },
                "ThirdParty": { "Eigen": { "Eigen": { "src": { "Core": {
                    "Array.h": lines(400),
                } } } } },
            },
        })
    }

    async fn resolve_in(
        cx: &mut gpui::VisualTestContext,
        workspace: &gpui::WeakEntity<Workspace>,
        target: &PathLikeTarget,
        purpose: LinkPurpose,
    ) -> Option<PathLinkResolution> {
        cx.update(|_, cx| {
            resolve_path_like_target(
                workspace,
                target,
                Vec::new(),
                purpose,
                cx,
                BackgroundPathChecks::LocalFileSystem,
            )
        })
        .await
    }

    fn target_at(maybe_path: &str, working_directory: &str) -> PathLikeTarget {
        PathLikeTarget {
            maybe_path: maybe_path.to_string(),
            working_directory: Some(PathBuf::from(working_directory)),
            context_paths: Vec::new(),
            position_files: Vec::new(),
            position_symbol: None,
        }
    }

    // SOLO: "UE 的 TArray 明确会变成空数组（Array.h:883）" in the Engine tab,
    // with no other path written nearby, opened libplist's Array.h (the first
    // one a traversal meets). The engine's own Containers/Array.h comes first
    // now, and since only tie-breakers put it there, it's marked as a guess.
    #[gpui::test]
    async fn test_same_name_files_are_ranked(cx: &mut TestAppContext) {
        let mut test_path_like = init_test(
            cx,
            vec![(path!("/Engine"), unreal_array_headers())],
            vec![path!("/Engine")],
        )
        .await;
        let core = path!("/Engine/Source/Runtime/Core/Public/Containers/Array.h");
        let (hover_target, open_target) = test_path_like(
            HoveredWord {
                word: "Array.h:883".to_string(),
                word_match: Range::new(Point::new(0, 0), Point::new(0, 0)),
                id: 0,
            },
            target_at("Array.h:883", path!("/Engine")),
            BackgroundPathChecks::LocalFileSystem,
        )
        .await;
        let open_target = open_target.expect("a target should open");
        assert_eq!(open_target.path().path, Path::new(core));
        assert_eq!(open_target.path().row, Some(883));
        assert_eq!(
            hover_target.expect("a tooltip should show").tooltip,
            format!("{core}:883 (1 of 5 files with this name)")
        );

        // In the terminal's own folder: the one there, no guess.
        let (hover_target, open_target) = test_path_like(
            HoveredWord {
                word: "Array.h:883".to_string(),
                word_match: Range::new(Point::new(0, 0), Point::new(0, 0)),
                id: 0,
            },
            target_at("Array.h:883", path!("/Engine/Source/Runtime/Experimental")),
            BackgroundPathChecks::LocalFileSystem,
        )
        .await;
        let chaos = path!("/Engine/Source/Runtime/Experimental/ChaosCore/Public/Chaos/Array.h");
        assert_eq!(open_target.unwrap().path().path, Path::new(chaos));
        assert_eq!(hover_target.unwrap().tooltip, format!("{chaos}:883"));
    }

    // SOLO: outside a git repository, folders `file_scan_depth` (5) deep or
    // deeper aren't indexed. A link with folders in it is still found, on
    // disk; one naming only a file deeper down isn't.
    #[gpui::test]
    async fn test_deep_folders_outside_git(cx: &mut TestAppContext) {
        let mut test_path_like = init_test(
            cx,
            vec![(
                path!("/Engine"),
                json!({ "Source": { "Runtime": { "Core": { "Public": { "Containers": {
                    "Array.h": lines(900),
                } } } } } }),
            )],
            vec![path!("/Engine")],
        )
        .await;
        let mut resolve = async |maybe_path: &str, working_directory: &str| {
            test_path_like(
                HoveredWord {
                    word: maybe_path.to_string(),
                    word_match: Range::new(Point::new(0, 0), Point::new(0, 0)),
                    id: 0,
                },
                target_at(maybe_path, working_directory),
                BackgroundPathChecks::LocalFileSystem,
            )
            .await
            .1
            .map(|target| target.path().clone())
        };
        // Only a file name, from the root: not indexed, not found. (First:
        // opening the file below loads its folder.)
        assert_eq!(resolve("Array.h:883", path!("/Engine")).await, None);
        let core = PathBuf::from(path!("/Engine/Source/Runtime/Core/Public/Containers/Array.h"));
        let found = resolve("Source/Runtime/Core/Public/Containers/Array.h:883", path!("/Engine"))
            .await
            .expect("a path with folders is checked on disk");
        assert_eq!((found.path, found.row), (core.clone(), Some(883)));
        let found = resolve("Containers/Array.h:12", path!("/Engine/Source/Runtime/Core/Public"))
            .await
            .expect("relative to the terminal's folder");
        assert_eq!(found.path, core);
    }

    // SOLO: a name many files have (`mod.rs`): the count is all of them,
    // and the one in the terminal's folder is found though many come first.
    #[gpui::test]
    async fn test_names_many_files_have(cx: &mut TestAppContext) {
        let fs = cx.update(AppState::test).fs.as_fake().clone();
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        let mut tree = serde_json::Map::new();
        tree.insert(".git".to_string(), json!({}));
        for ix in 0..80 {
            tree.insert(format!("a_{ix:02}"), json!({ "mod.rs": "" }));
        }
        tree.insert("z_mine".to_string(), json!({ "deep": { "mod.rs": "" } }));
        fs.insert_tree(path!("/project"), serde_json::Value::Object(tree))
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().downgrade());
        cx.run_until_parked();

        let Some(PathLinkResolution::Here(link)) = resolve_in(
            cx,
            &workspace,
            &target_at("mod.rs", path!("/project/z_mine")),
            LinkPurpose::Click,
        )
        .await
        else {
            panic!("mod.rs should resolve");
        };
        assert_eq!(link.total, 81);
        assert!(link.target.path().path.ends_with("z_mine/deep/mod.rs"));
        assert!(!link.ambiguous);
    }

    // SOLO: the ranking and the guess flag the link menu shows.
    #[gpui::test]
    async fn test_same_name_candidates_and_their_order(cx: &mut TestAppContext) {
        let fs = cx.update(AppState::test).fs.as_fake().clone();
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        fs.insert_tree(path!("/Engine"), unreal_array_headers()).await;
        let project = Project::test(fs, [Path::new(path!("/Engine"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().downgrade());
        cx.run_until_parked();

        let Some(PathLinkResolution::Here(link)) = resolve_in(
            cx,
            &workspace,
            &target_at("Array.h:883", path!("/Engine")),
            LinkPurpose::Hover,
        )
        .await
        else {
            panic!("Array.h should resolve here");
        };
        let order = link
            .candidates
            .iter()
            .map(|candidate| {
                candidate
                    .target
                    .path()
                    .path
                    .strip_prefix(path!("/Engine"))
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            [
                // Its own code, long enough, shortest path.
                "Source/Runtime/Core/Public/Containers/Array.h",
                "Source/Runtime/Solaris/uLangCore/Public/uLang/Common/Containers/Array.h",
                // Too short for line 883.
                "Source/Runtime/Experimental/ChaosCore/Public/Chaos/Array.h",
                // Someone else's code.
                "Source/ThirdParty/Eigen/Eigen/src/Core/Array.h",
                "Extras/ThirdPartyNotUE/libimobiledevice/src/libimobiledevice-vs/libplist/include/plist/Array.h",
            ]
        );
        assert!(link.ambiguous);
        assert_eq!(link.candidates[1].rank.has_row, Some(true));
        assert_eq!(link.candidates[2].rank.has_row, Some(false));
        assert!(link.candidates[3].rank.third_party);

        // A path written nearby decides it: no guess.
        let mut near_chaos = target_at("Array.h:12", path!("/Engine"));
        near_chaos.context_paths =
            vec!["Source/Runtime/Experimental/ChaosCore/Public/Chaos/Vector.h".to_string()];
        let Some(PathLinkResolution::Here(link)) =
            resolve_in(cx, &workspace, &near_chaos, LinkPurpose::Click).await
        else {
            panic!("Array.h should resolve here");
        };
        assert!(!link.ambiguous);
        assert!(
            link.target
                .path()
                .path
                .ends_with("ChaosCore/Public/Chaos/Array.h")
        );
    }

    // SOLO: hovering and clicking resolve a link the same way, and a click
    // opens it even when the hover hasn't found it (yet).
    #[gpui::test]
    async fn test_click_resolves_without_a_hover(cx: &mut TestAppContext) {
        let fs = cx.update(AppState::test).fs.as_fake().clone();
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        fs.insert_tree(path!("/Engine"), unreal_array_headers()).await;
        let project = Project::test(fs, [Path::new(path!("/Engine"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                CursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        let terminal_view = cx.update(|window, cx| {
            cx.new(|cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();
        let target = target_at("Array.h:883", path!("/Engine"));
        let hovered = resolve_in(cx, &workspace.downgrade(), &target, LinkPurpose::Hover).await;
        let clicked = resolve_in(cx, &workspace.downgrade(), &target, LinkPurpose::Click).await;
        let path_of = |resolution: Option<PathLinkResolution>| match resolution {
            Some(PathLinkResolution::Here(link)) => Some(link.target.path().clone()),
            _ => None,
        };
        assert_eq!(path_of(hovered), path_of(clicked));

        assert!(terminal_view.read_with(cx, |view, _| view.hover.is_none()));
        let opened = terminal_view
            .update_in(cx, |terminal_view, window, cx| {
                possibly_open_target(
                    &workspace.downgrade(),
                    terminal_view,
                    &target,
                    window,
                    cx,
                    BackgroundPathChecks::LocalFileSystem,
                )
            })
            .await
            .unwrap();
        assert_eq!(
            opened.map(|target| target.path().path.clone()),
            Some(PathBuf::from(path!(
                "/Engine/Source/Runtime/Core/Public/Containers/Array.h"
            )))
        );
    }

    // SOLO: paths written relative to a folder next to the terminal's, in a
    // Godot project as `res://`, and under `%APPDATA%`.
    #[gpui::test]
    async fn test_paths_outside_the_terminal_folder(cx: &mut TestAppContext) {
        let app_data = std::env::var("APPDATA").ok();
        let mut trees = vec![
            (path!("/work/godot_engine"), json!({ "core": { "a.cpp": "" } })),
            (
                path!("/work/DBBench_GodotTestbed"),
                json!({
                    "project.godot": "",
                    "scripts": { "bench.gd": lines(50) },
                    "scenes": { "main.tscn": "" },
                }),
            ),
        ];
        if let Some(app_data) = &app_data {
            trees.push((app_data.as_str(), json!({ "Solo": { "settings.json": "" } })));
        }
        let mut test_path_like = init_test(cx, trees, vec![path!("/work/godot_engine")]).await;
        let mut cases = vec![
            (
                "DBBench_GodotTestbed/scripts/bench.gd:12",
                path!("/work/godot_engine"),
                PathBuf::from(path!("/work/DBBench_GodotTestbed/scripts/bench.gd")),
            ),
            (
                "DBBench_GodotTestbed/scripts/bench.gd",
                path!("/work/godot_engine/core"),
                PathBuf::from(path!("/work/DBBench_GodotTestbed/scripts/bench.gd")),
            ),
            (
                "res://scenes/main.tscn",
                path!("/work/DBBench_GodotTestbed/scripts"),
                PathBuf::from(path!("/work/DBBench_GodotTestbed/scenes/main.tscn")),
            ),
        ];
        if let Some(app_data) = &app_data {
            cases.push((
                "%APPDATA%\\Solo\\settings.json",
                path!("/work/godot_engine"),
                PathBuf::from(app_data).join("Solo").join("settings.json"),
            ));
        }
        for (maybe_path, working_directory, expected) in cases {
            let (hover_target, open_target) = test_path_like(
                HoveredWord {
                    word: maybe_path.to_string(),
                    word_match: Range::new(Point::new(0, 0), Point::new(0, 0)),
                    id: 0,
                },
                target_at(maybe_path, working_directory),
                BackgroundPathChecks::LocalFileSystem,
            )
            .await;
            assert!(hover_target.is_some(), "{maybe_path}: no tooltip");
            assert_eq!(
                open_target.map(|target| target.path().path.clone()),
                Some(expected),
                "{maybe_path}"
            );
        }

        // A bare file name isn't looked for next to the terminal's folder.
        let (hover_target, _) = test_path_like(
            HoveredWord {
                word: "project.godot".to_string(),
                word_match: Range::new(Point::new(0, 0), Point::new(0, 0)),
                id: 0,
            },
            target_at("project.godot", path!("/work/godot_engine")),
            BackgroundPathChecks::LocalFileSystem,
        )
        .await;
        assert!(hover_target.is_none());
    }

    // SOLO: a file only another (loaded) project tab has: found there, from
    // its file list, but not shown as a link until the link menu can offer it.
    #[gpui::test]
    async fn test_files_in_other_tabs(cx: &mut TestAppContext) {
        let fs = cx.update(AppState::test).fs.as_fake().clone();
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        fs.insert_tree(path!("/godot"), json!({ "core": { "a.cpp": "" } }))
            .await;
        fs.insert_tree(
            path!("/unity"),
            json!({ "Assets": { "UI": { "CSSpriteDamageLabel.cs": lines(300) } } }),
        )
        .await;
        let godot = Project::test(fs.clone(), [Path::new(path!("/godot"))], cx).await;
        let unity = Project::test(fs, [Path::new(path!("/unity"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(godot.clone(), window, cx));
        let godot_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().downgrade());
        multi_workspace.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(unity, window, cx);
        });
        cx.run_until_parked();

        let target = target_at("CSSpriteDamageLabel.cs:225", path!("/godot"));
        for purpose in [LinkPurpose::Hover, LinkPurpose::Click] {
            let Some(PathLinkResolution::InOtherTabs(found)) =
                resolve_in(cx, &godot_workspace, &target, purpose).await
            else {
                panic!("the file should be found in the unity tab ({purpose:?})");
            };
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].tab_name, "unity");
            assert_eq!(found[0].relative_folder, "Assets/UI");
            assert_eq!(found[0].target.path().row, Some(225));
        }
        // A hover over its budget finds nothing and doesn't search again
        // for a while; a click does.
        let over_budget = cx
            .update(|_, cx| {
                workspace::path_link::find_in_other_tabs(
                    &godot_workspace,
                    "UI/CSSpriteDamageLabel.cs:1",
                    Some(std::time::Duration::ZERO),
                    cx,
                )
            })
            .await;
        assert!(over_budget.is_empty());
        let hovered_again = cx
            .update(|_, cx| {
                workspace::path_link::find_in_other_tabs(
                    &godot_workspace,
                    "UI/CSSpriteDamageLabel.cs:1",
                    Some(std::time::Duration::from_secs(60)),
                    cx,
                )
            })
            .await;
        assert!(hovered_again.is_empty(), "remembered as unknown");
        let clicked = cx
            .update(|_, cx| {
                workspace::path_link::find_in_other_tabs(
                    &godot_workspace,
                    "UI/CSSpriteDamageLabel.cs:1",
                    None,
                    cx,
                )
            })
            .await;
        assert_eq!(clicked.len(), 1);

        // Nothing anywhere: nothing.
        let missing = target_at("Missing.cs:1", path!("/godot"));
        assert!(
            resolve_in(cx, &godot_workspace, &missing, LinkPurpose::Click)
                .await
                .is_none()
        );
    }

    // SOLO: how long resolving a bare position for its tooltip takes
    // (a click resolves it the same way, then opens the file) in a project
    // of Godot's size, with and without the files named further up. Run
    // with `--ignored --nocapture`.
    #[gpui::test]
    #[ignore]
    async fn bench_bare_position_resolution(cx: &mut TestAppContext) {
        let fs = cx.update(AppState::test).fs.as_fake().clone();
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        let mut tree = serde_json::Map::new();
        for dir in 0..200 {
            let files = (0..100)
                .map(|file| (format!("file_{file}.cpp"), json!("")))
                .collect::<serde_json::Map<_, _>>();
            tree.insert(format!("dir_{dir}"), serde_json::Value::Object(files));
        }
        tree.insert(
            "core".to_string(),
            json!({ "object": { "class_db.cpp": lines(700) } }),
        );
        fs.insert_tree(path!("/godot"), serde_json::Value::Object(tree))
            .await;
        let project = Project::test(fs, [Path::new(path!("/godot"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().downgrade());
        cx.run_until_parked();

        let cases = [
            (
                "before the fix: classes.getptr only",
                "classes.getptr:588",
                vec![],
            ),
            (
                "after the fix: classes.getptr, then class_db.cpp",
                "classes.getptr:588",
                vec!["class_db.cpp:588"],
            ),
            ("class_db.cpp only", "class_db.cpp:588", vec![]),
        ];
        for (label, maybe_path, position_files) in cases {
            let target = PathLikeTarget {
                maybe_path: maybe_path.to_string(),
                working_directory: Some(PathBuf::from(path!("/godot"))),
                context_paths: Vec::new(),
                position_files: position_files.iter().map(|s| s.to_string()).collect(),
                position_symbol: None,
            };
            let runs = 20;
            let start = std::time::Instant::now();
            for _ in 0..runs {
                cx.update(|_, cx| {
                    resolve_path_like_target(
                        &workspace,
                        &target,
                        Vec::new(),
                        LinkPurpose::Click,
                        cx,
                        BackgroundPathChecks::LocalFileSystem,
                    )
                })
                .await;
            }
            eprintln!("{label}: {:?} per resolution", start.elapsed() / runs);
        }
    }

    // SOLO: the same with a name before the position and the 20 files the
    // agent touched, each of 5000 lines, none of them with the name: every
    // one is read up to the line. Run with `--ignored --nocapture`.
    #[gpui::test]
    #[ignore]
    async fn bench_named_position_resolution(cx: &mut TestAppContext) {
        let fs = cx.update(AppState::test).fs.as_fake().clone();
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        let mut tree = serde_json::Map::new();
        for dir in 0..200 {
            let files = (0..100)
                .map(|file| (format!("file_{file}.cpp"), json!("")))
                .collect::<serde_json::Map<_, _>>();
            tree.insert(format!("dir_{dir}"), serde_json::Value::Object(files));
        }
        let touched = (0..20)
            .map(|file| (format!("touched_{file}.cpp"), json!(lines(5000))))
            .collect::<serde_json::Map<_, _>>();
        tree.insert("touched".to_string(), serde_json::Value::Object(touched));
        tree.insert(
            "core".to_string(),
            json!({ "object": { "class_db.cpp": lines(5000) } }),
        );
        fs.insert_tree(path!("/godot"), serde_json::Value::Object(tree))
            .await;
        let project = Project::test(fs, [Path::new(path!("/godot"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().downgrade());
        cx.run_until_parked();

        let session_files = (0..20)
            .map(|file| PathBuf::from(format!("{}/touched/touched_{file}.cpp", path!("/godot"))))
            .collect::<Vec<_>>();
        let cases = [
            ("a name, no session files", Some("destroy_child"), Vec::new()),
            (
                "a name, 20 session files",
                Some("destroy_child"),
                session_files.clone(),
            ),
            ("no name, 20 session files", None, session_files),
        ];
        for (label, symbol, session_files) in cases {
            let target = PathLikeTarget {
                maybe_path: "class_db.cpp:2500".to_string(),
                working_directory: Some(PathBuf::from(path!("/godot"))),
                context_paths: Vec::new(),
                position_files: Vec::new(),
                position_symbol: symbol.map(str::to_string),
            };
            let runs = 20;
            let start = std::time::Instant::now();
            for _ in 0..runs {
                cx.update(|_, cx| {
                    resolve_path_like_target(
                        &workspace,
                        &target,
                        session_files.clone(),
                        LinkPurpose::Click,
                        cx,
                        BackgroundPathChecks::LocalFileSystem,
                    )
                })
                .await;
            }
            eprintln!("{label}: {:?} per resolution", start.elapsed() / runs);
        }
    }

    /// `total` lines of filler with the lines `at` (1-based) replaced.
    fn file_with(total: usize, at: &[(usize, &str)]) -> String {
        let mut text = (1..=total)
            .map(|row| {
                at.iter()
                    .find(|(at_row, _)| *at_row == row)
                    .map_or("x", |(_, text)| *text)
            })
            .collect::<Vec<_>>()
            .join("\n");
        text.push('\n');
        text
    }

    /// A line of a Claude Code transcript: the agent called a tool.
    fn tool_use(id: &str, name: &str, input: serde_json::Value) -> serde_json::Value {
        json!({
            "parentUuid": null,
            "isSidechain": false,
            "type": "assistant",
            "message": {
                "model": "claude-sonnet-5-5",
                "id": format!("message_{id}"),
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "tool_use", "id": id, "name": name, "input": input }],
                "stop_reason": "tool_use",
                "usage": { "input_tokens": 1, "output_tokens": 1 },
            },
            "uuid": format!("uuid_{id}"),
            "timestamp": "2026-11-01T13:44:37.472Z",
        })
    }

    fn named_position(maybe_path: &str, symbol: Option<&str>) -> PathLikeTarget {
        PathLikeTarget {
            maybe_path: maybe_path.to_string(),
            working_directory: Some(PathBuf::from(path!("/work"))),
            context_paths: Vec::new(),
            position_files: Vec::new(),
            position_symbol: symbol.map(str::to_string),
        }
    }

    /// What hovering and clicking `target` give: the tooltip, and the file
    /// and line opened.
    async fn link_of(
        cx: &mut TestAppContext,
        trees: Vec<(&str, serde_json::Value)>,
        session: Option<Vec<serde_json::Value>>,
        target: PathLikeTarget,
    ) -> (Option<String>, Option<(PathBuf, Option<u32>)>) {
        let mut test_path_like = init_test_with_session(
            cx,
            trees,
            vec![path!("/work")],
            session.map(|session| (path!("/work"), session)),
        )
        .await;
        let (hover_target, open_target) = test_path_like(
            HoveredWord {
                word: target.maybe_path.clone(),
                word_match: Range::new(Point::new(0, 0), Point::new(0, 0)),
                id: 0,
            },
            target,
            BackgroundPathChecks::LocalFileSystem,
        )
        .await;
        (
            hover_target.map(|hover| hover.tooltip),
            open_target.map(|target| (target.path().path.clone(), target.path().row)),
        )
    }

    fn two_files(name_at: &[(usize, &str)]) -> Vec<(&'static str, serde_json::Value)> {
        vec![(
            path!("/work"),
            json!({
                "a.cpp": file_with(300, &[]),
                "b.cpp": file_with(300, name_at),
            }),
        )]
    }

    const DESTROY: &str = "void destroy_child() {";

    // SOLO: "destroy_child (:207)" after a.cpp, which has no such function at
    // line 207: the b.cpp the agent edited has it there.
    #[gpui::test]
    async fn test_named_position_goes_to_the_file_the_agent_edited(cx: &mut TestAppContext) {
        let session = vec![tool_use(
            "t1",
            "Edit",
            json!({ "file_path": path!("/work/b.cpp"), "old_string": "x", "new_string": "y" }),
        )];
        let (tooltip, opened) = link_of(
            cx,
            two_files(&[(207, DESTROY)]),
            Some(session),
            named_position("a.cpp:207", Some("destroy_child")),
        )
        .await;
        assert_eq!(
            opened,
            Some((PathBuf::from(path!("/work/b.cpp")), Some(207)))
        );
        assert_eq!(tooltip, Some(format!("{}:207", path!("/work/b.cpp"))));
    }

    // SOLO: a file only a command read counts too, one given relative to
    // the folder the agent works in.
    #[gpui::test]
    async fn test_named_position_goes_to_the_file_a_command_read(cx: &mut TestAppContext) {
        let session = vec![tool_use(
            "t1",
            "Bash",
            json!({ "command": "cat -n b.cpp", "description": "Look at it" }),
        )];
        let (_, opened) = link_of(
            cx,
            two_files(&[(207, DESTROY)]),
            Some(session),
            named_position("a.cpp:207", Some("destroy_child")),
        )
        .await;
        assert_eq!(
            opened,
            Some((PathBuf::from(path!("/work/b.cpp")), Some(207)))
        );
    }

    // SOLO: without a session, or with a position that has no name, the
    // file named before it, as always; a file of the session that's gone
    // is skipped.
    #[gpui::test]
    async fn test_position_without_a_session_or_a_name(cx: &mut TestAppContext) {
        let a = Some((PathBuf::from(path!("/work/a.cpp")), Some(207)));
        let edit_b = || {
            vec![tool_use(
                "t1",
                "Edit",
                json!({ "file_path": path!("/work/b.cpp"), "old_string": "x", "new_string": "y" }),
            )]
        };
        let (_, opened) = link_of(
            cx,
            two_files(&[(207, DESTROY)]),
            None,
            named_position("a.cpp:207", Some("destroy_child")),
        )
        .await;
        assert_eq!(opened, a, "no session");
        let (_, opened) = link_of(
            cx,
            two_files(&[(207, DESTROY)]),
            Some(edit_b()),
            named_position("a.cpp:207", None),
        )
        .await;
        assert_eq!(opened, a, "no name: the session's files don't take part");
        let (_, opened) = link_of(
            cx,
            vec![(path!("/work"), json!({ "a.cpp": file_with(300, &[]) }))],
            Some(edit_b()),
            named_position("a.cpp:207", Some("destroy_child")),
        )
        .await;
        assert_eq!(opened, a, "the session's file is gone");
        let (_, opened) = link_of(
            cx,
            two_files(&[(100, DESTROY)]),
            Some(edit_b()),
            named_position("a.cpp:207", Some("destroy_child")),
        )
        .await;
        assert_eq!(opened, a, "the name is far from the line");
    }

    // SOLO: the name has to be within three lines of the one named.
    #[gpui::test]
    async fn test_name_within_three_lines(cx: &mut TestAppContext) {
        let edit_b = || {
            vec![tool_use(
                "t1",
                "Write",
                json!({ "file_path": path!("/work/b.cpp"), "content": "x" }),
            )]
        };
        for (name_row, symbol, in_b) in [
            (204, "destroy_child", true),
            (205, "destroy_child", true),
            (207, "Child::destroy_child", true),
            (210, "destroy_child", true),
            (203, "destroy_child", false),
            (211, "destroy_child", false),
            (190, "destroy_child", false),
            // Not as a part of a longer name.
            (207, "destroy", false),
        ] {
            let (_, opened) = link_of(
                cx,
                two_files(&[(name_row, DESTROY)]),
                Some(edit_b()),
                named_position("a.cpp:207", Some(symbol)),
            )
            .await;
            let expected = if in_b { "b.cpp" } else { "a.cpp" };
            assert_eq!(
                opened,
                Some((
                    PathBuf::from(format!("{}/{expected}", path!("/work"))),
                    Some(207)
                )),
                "{symbol} at line {name_row}"
            );
        }
    }

    // SOLO: of two `mod.rs`, the one the agent changed.
    #[gpui::test]
    async fn test_same_name_files_the_agent_touched_come_first(cx: &mut TestAppContext) {
        let trees = || {
            vec![(
                path!("/work"),
                json!({
                    "first": { "mod.rs": file_with(100, &[]) },
                    "second": { "mod.rs": file_with(100, &[]) },
                }),
            )]
        };
        let edit = |file: &str| {
            tool_use(
                "t1",
                "Edit",
                json!({ "file_path": file, "old_string": "x", "new_string": "y" }),
            )
        };
        let first = path!("/work/first/mod.rs");
        let second = path!("/work/second/mod.rs");
        let (tooltip, opened) = link_of(
            cx,
            trees(),
            Some(vec![edit(second)]),
            named_position("mod.rs:30", None),
        )
        .await;
        assert_eq!(opened, Some((PathBuf::from(second), Some(30))));
        assert_eq!(tooltip, Some(format!("{second}:30")), "not a guess");
        // None touched: as before, a guess.
        let (tooltip, opened) = link_of(cx, trees(), None, named_position("mod.rs:30", None)).await;
        assert_eq!(opened, Some((PathBuf::from(first), Some(30))));
        assert_eq!(
            tooltip,
            Some(format!("{first}:30 (1 of 2 files with this name)"))
        );
        // Both touched: nothing to go by.
        let (_, opened) = link_of(
            cx,
            trees(),
            Some(vec![edit(second), edit(first)]),
            named_position("mod.rs:30", None),
        )
        .await;
        assert_eq!(opened, Some((PathBuf::from(first), Some(30))));
    }

    #[test]
    fn test_contains_word() {
        assert!(contains_word("void destroy_child() {", "destroy_child"));
        assert!(contains_word("destroy_child", "destroy_child"));
        assert!(contains_word("a.destroy_child(b)", "destroy_child"));
        assert!(!contains_word("destroy_children()", "destroy_child"));
        assert!(!contains_word("do_destroy_child()", "destroy_child"));
        assert!(!contains_word("", "destroy_child"));
        assert_eq!(symbol_word("Foo::Bar::baz"), "baz");
        assert_eq!(symbol_word("baz"), "baz");
    }

    #[test]
    fn test_scan_lines() {
        let scan = |text: &str, row| scan_lines(text.as_bytes(), row, "target").unwrap();
        let text = "a\nb\nc\nd\ntarget\nf\ng\nh\ni\n";
        // Line 5 is three lines from 2 and 8, not from 1 or 9.
        assert!(scan(text, 2).near_symbol);
        assert!(scan(text, 8).near_symbol);
        assert!(!scan(text, 1).near_symbol);
        assert!(!scan(text, 9).near_symbol);
        assert_eq!(
            scan("a\nb\ntarget", 3),
            LineCheck {
                has_row: true,
                near_symbol: true
            }
        );
        assert!(!scan("a\nb\n", 3).has_row);
        assert!(scan(text, 9).has_row);
        assert!(!scan(text, 10).has_row);
    }

    // SOLO: a file the agent touched that doesn't have the line isn't the
    // one meant: the other `mod.rs` that has it is.
    #[gpui::test]
    async fn test_touched_file_too_short_is_not_preferred(cx: &mut TestAppContext) {
        let trees = vec![(
            path!("/work"),
            json!({
                "first": { "mod.rs": file_with(100, &[]) },
                "second": { "mod.rs": file_with(20, &[]) },
            }),
        )];
        let second = path!("/work/second/mod.rs");
        let session = vec![tool_use(
            "t1",
            "Edit",
            json!({ "file_path": second, "old_string": "x", "new_string": "y" }),
        )];
        let (_, opened) = link_of(
            cx,
            trees,
            Some(session),
            named_position("mod.rs:30", None),
        )
        .await;
        assert_eq!(
            opened,
            Some((PathBuf::from(path!("/work/first/mod.rs")), Some(30)))
        );
    }

    // SOLO: "destroy_child (:207)" with no file named before it goes to
    // the file of the session that has the name there.
    #[gpui::test]
    async fn test_named_position_without_any_file_before_it(cx: &mut TestAppContext) {
        let session = vec![tool_use(
            "t1",
            "Read",
            json!({ "file_path": path!("/work/b.cpp") }),
        )];
        let (tooltip, opened) = link_of(
            cx,
            two_files(&[(207, DESTROY)]),
            Some(session),
            named_position(":207", Some("destroy_child")),
        )
        .await;
        assert_eq!(
            opened,
            Some((PathBuf::from(path!("/work/b.cpp")), Some(207)))
        );
        assert_eq!(tooltip, Some(format!("{}:207", path!("/work/b.cpp"))));
    }

    // SOLO: what isn't text to look through (a file of one endless line, a
    // device) is given up on, not read to its end.
    #[test]
    fn test_scan_lines_gives_up_on_endless_lines() {
        use std::io::Read as _;
        let endless = std::io::repeat(b'x').take(100 * 1024 * 1024);
        assert!(scan_lines(std::io::BufReader::new(endless), 207, "name").is_err());
        let many_short_lines = std::io::repeat(b'\n').take(100 * 1024 * 1024);
        assert!(
            scan_lines(std::io::BufReader::new(many_short_lines), 100_000_000, "name").is_err()
        );
        let fine = "x\n".repeat(300);
        assert!(scan_lines(fine.as_bytes(), 207, "name").is_ok());
    }
}
