//! SOLO: keeps each terminal in the workspace tab of the project it's in.
//!
//! A terminal belongs in the tab with a folder its directory is in, or with a
//! folder in the same git repository; a linked worktree, like an agent task's,
//! counts as its main repository. The tab with the most specific match wins.
//!
//! - Terminals restored from before there were workspace tabs, when one
//!   workspace held all of a window's terminals, move once to their
//!   repository's tab, which opens in the background if it isn't open.
//! - A terminal whose directory (its agent's, when it said) is in a project
//!   another tab has, or in no tab's folder at all, gets a bar on top saying
//!   so, with a button to move it there (opening a tab when there's none);
//!   one in no folder of its tab also gets a mark on its tab. Nothing moves
//!   without a click. A folder in several tabs belongs to the one it's the
//!   first folder of. Choosing to keep the terminal where it is is saved with
//!   the terminal, as its title is, so it holds when its host is another one
//!   after a restart, or it has none.
//! - A workspace holding unrelated projects (several repositories, say from
//!   when following the terminal added folders) is offered to be split into
//!   a tab each, once; its terminals go with their folders, and those in none
//!   of them where the user picks.
//!
//! Neither happens while `terminal.follow_working_directory` is on: then one
//! workspace follows its terminals instead.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use collections::{HashMap, HashSet};
use db::kvp::KeyValueStore;
use futures::{FutureExt as _, future::Shared};
use gpui::{
    Action, AnyElement, App, AppContext as _, Context, Entity, EntityId, Global, PathPromptOptions,
    Task, Window, actions,
};
use project::Fs;
use schemars::JsonSchema;
use serde::Deserialize;
use settings::{Settings as _, SettingsStore};
use terminal::{Event as TerminalEvent, terminal_settings::TerminalSettings};
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use util::i18n::tr;
use workspace::{
    ItemId, MultiWorkspace, OpenMode, ProjectGroupKey, Workspace, WorkspaceId,
    item::{ItemEvent, TabContextEntry},
};

use crate::{
    TerminalView,
    command_blocks::activate_terminal_view,
    follow_working_directory,
    persistence::TerminalDb,
    split_workspace_modal::{Choice, LooseTerminal, SplitWorkspaceModal},
    terminal_panel::TerminalPanel,
};

actions!(
    terminal,
    [
        /// Moves the terminal to the workspace tab of the project it's in,
        /// opening one if there's none.
        MoveToOwnTab,
        /// Moves the terminal to a new workspace tab of a folder to choose.
        MoveToNewTab,
    ]
);

/// Moves the terminal to the workspace tab whose first folder is `path`.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
#[serde(deny_unknown_fields)]
pub struct MoveToTab {
    pub path: PathBuf,
}

/// Set once restored terminals were grouped, the first time Solo ran with
/// workspace tabs.
const GROUPED_KEY: &str = "solo_terminals_grouped";

/// How long to wait for a workspace that just opened to have its terminal
/// panel.
const PANEL_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a terminal looks whether it's in the right tab: its directory,
/// its tab's folders or the other tabs may have changed.
const CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// Prefix of the keys Solo up to 2.5.11 remembered by, with a terminal's
/// host, where the user chose to keep it out of. Only read since.
const KEPT_OUT_OF_KEY: &str = "solo_terminal_kept_out_of:";

/// What a terminal's grouping remembers.
#[derive(Default)]
pub(crate) struct GroupingState {
    /// Where the user chose not to move it to: the first folder of the tab
    /// (comparable), or of the tab it would get. `None` until what was saved
    /// is read: nothing is offered before.
    pub(crate) kept_out_of: Option<HashSet<PathBuf>>,
    /// What it was last checked against.
    checked: Option<CheckKey>,
    /// Where it is when that isn't its tab.
    pub(crate) misplaced: Option<Misplaced>,
    /// The bar about it was closed, for the destination (comparable) it
    /// offered; it shows again next time Solo starts.
    bar_closed_for: Option<PathBuf>,
    /// Keeps checking, while the terminal is open.
    watch: Option<Task<()>>,
}

/// What a terminal's place was checked against.
#[derive(Clone, PartialEq)]
struct CheckKey {
    directory: PathBuf,
    workspace: EntityId,
    folders: Vec<PathBuf>,
    tabs: Vec<Vec<PathBuf>>,
    kept: usize,
}

/// A terminal whose directory belongs in another tab, or in none.
#[derive(Clone, PartialEq)]
pub(crate) struct Misplaced {
    /// Where it is: its agent's directory, else its shell's.
    pub(crate) directory: PathBuf,
    /// The folder it's in, for the user: its repository's, else its own.
    pub(crate) name: String,
    /// Its tab's name.
    pub(crate) tab_name: String,
    destination: Destination,
    /// Whether its directory is in its tab's folders (or the tab has none),
    /// another tab just fits it better.
    in_tab: bool,
    /// The user chose to keep it here.
    pub(crate) kept: bool,
}

impl Misplaced {
    /// The destination, by its first folder, comparable.
    fn destination_path(&self) -> Option<PathBuf> {
        self.destination.paths.first().map(|path| comparable(path))
    }

    /// Whether its tab gets the mark: its directory is in no folder of the
    /// tab, and the user didn't choose to keep it.
    pub(crate) fn marks_tab(&self) -> bool {
        !self.in_tab && !self.kept
    }

    /// The note under its directory, in its tab's card.
    pub(crate) fn card_note(&self) -> Option<String> {
        (!self.in_tab).then(|| not_in_tab_note(&self.tab_name))
    }

    /// The bar's move button.
    pub(crate) fn move_label(&self) -> String {
        if self.destination.key.is_some() {
            if util::i18n::is_chinese() {
                format!("移到 {}", self.destination.name())
            } else {
                format!("Move to {}", self.destination.name())
            }
        } else if util::i18n::is_chinese() {
            format!("在新标签中打开 {} 并移过去", self.name)
        } else {
            format!("Open {} in a New Tab and Move There", self.name)
        }
    }

    /// The first of its terminal tab's menu entries for it.
    pub(crate) fn menu_label(&self) -> String {
        if self.destination.key.is_some() {
            if util::i18n::is_chinese() {
                format!("移到 {} 的标签", self.destination.name())
            } else {
                format!("Move to the {} Tab", self.destination.name())
            }
        } else if util::i18n::is_chinese() {
            format!("移到 {} 的新标签", self.name)
        } else {
            format!("Move to a New {} Tab", self.name)
        }
    }

    /// What the bar says.
    pub(crate) fn message(&self) -> String {
        let directory = self.directory.display();
        if self.in_tab {
            if util::i18n::is_chinese() {
                format!(
                    "这个终端在 {directory}，它有自己的标签 {}。",
                    self.destination.name()
                )
            } else {
                format!(
                    "This terminal is in {directory}, which has a tab of its own: {}.",
                    self.destination.name()
                )
            }
        } else if util::i18n::is_chinese() {
            format!(
                "这个终端在 {directory}，不在 {} 标签的文件夹里。",
                self.tab_name
            )
        } else {
            format!(
                "This terminal is in {directory}, not in a folder of the {} tab.",
                self.tab_name
            )
        }
    }
}

fn not_in_tab_note(tab_name: &str) -> String {
    if util::i18n::is_chinese() {
        format!("不在 {tab_name} 标签的文件夹里")
    } else {
        format!("Not in a folder of the {tab_name} tab")
    }
}

/// The bar's line on what runs in it.
fn carries_on_note(agent: &str) -> String {
    if util::i18n::is_chinese() {
        format!("{agent} 会继续运行。")
    } else {
        format!("{agent} keeps running.")
    }
}

/// Whether terminals restored in this run still get grouped: `None` until
/// that's known.
#[derive(Default)]
struct GroupRestoredTerminals(Option<bool>);

impl Global for GroupRestoredTerminals {}

/// Workspaces being opened for terminals to move to, by their folder, so
/// terminals of the same project share one.
#[derive(Default)]
struct OpeningWorkspaces(HashMap<PathBuf, Shared<Task<Option<Entity<Workspace>>>>>);

impl Global for OpeningWorkspaces {}

/// Prefix of the keys remembering the workspaces kept together.
const KEPT_TOGETHER_KEY: &str = "solo_workspace_kept_together:";
/// How long after a workspace opens its folders are looked at, so its
/// worktrees are there.
const SPLIT_CHECK_DELAY: Duration = Duration::from_secs(5);

pub(crate) fn init(cx: &mut App) {
    if cx.has_global::<db::AppDatabase>() {
        let kvp = KeyValueStore::global(cx);
        cx.spawn(async move |cx| {
            let grouped = cx
                .background_spawn({
                    let kvp = kvp.clone();
                    async move { kvp.read_kvp(GROUPED_KEY) }
                })
                .await
                .log_err()
                .flatten()
                .is_some();
            if !grouped {
                cx.background_spawn(async move {
                    kvp.write_kvp(GROUPED_KEY.to_string(), "1".to_string())
                        .await
                })
                .await
                .log_err();
            }
            cx.update(|cx| cx.set_global(GroupRestoredTerminals(Some(!grouped))));
        })
        .detach();
    }

    cx.observe_new(|_: &mut Workspace, window, cx| {
        if let Some(window) = window {
            check_unrelated_folders(window, cx);
        }
    })
    .detach();

    cx.observe_new(|view: &mut TerminalView, window, cx| {
        let Some(window) = window else {
            return;
        };
        let terminal = view.terminal.clone();
        cx.subscribe_in(&terminal, window, |view, _, event, window, cx| {
            if *event == TerminalEvent::PromptStarted {
                prompt_started(view, window, cx);
            }
        })
        .detach();
        view.grouping.watch = Some(cx.spawn_in(window, async move |view, cx| {
            load_kept_out_of(&view, cx).await;
            loop {
                cx.background_executor().timer(CHECK_INTERVAL).await;
                if view
                    .update_in(cx, |view, window, cx| check(view, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
    })
    .detach();
}

/// Reads where the user chose to keep the terminal of `view` out of, unless
/// it was restored with that: a terminal opened for a host an earlier Solo
/// left running has it from the saved terminal that ran there.
async fn load_kept_out_of(
    view: &gpui::WeakEntity<TerminalView>,
    cx: &mut gpui::AsyncWindowContext,
) {
    let host = view
        .update(cx, |view, cx| {
            if view.grouping.kept_out_of.is_some() {
                return None;
            }
            let host = view
                .host_pipe(cx)
                .filter(|_| cx.has_global::<db::AppDatabase>())
                .map(str::to_string);
            if host.is_none() {
                view.grouping.kept_out_of = Some(HashSet::default());
            }
            Some((host?, TerminalDb::global(cx), KeyValueStore::global(cx)))
        })
        .ok()
        .flatten();
    let Some((host, db, kvp)) = host else {
        return;
    };
    let kept_out_of = cx
        .background_spawn(async move { kept_out_of_for_host(&host, &db, &kvp) })
        .await;
    view.update(cx, |view, cx| {
        let found = !kept_out_of.is_empty();
        view.grouping.kept_out_of = Some(kept_out_of);
        if found {
            // With this terminal from now on.
            view.mark_needs_serialize(cx);
        }
    })
    .ok();
}

/// Where the user chose to keep the saved terminals of the open workspaces
/// out of.
#[derive(Default)]
struct SavedKeptOutOf(HashMap<EntityId, HashMap<ItemId, HashSet<PathBuf>>>);

impl Global for SavedKeptOutOf {}

/// Where the user chose to keep the saved terminal `item_id` of `workspace`
/// out of. Those of all its terminals are read when the first is restored:
/// item ids are used again after a restart, so that one may be saved over
/// another that isn't restored yet.
pub(crate) fn saved_kept_out_of(
    item_id: ItemId,
    workspace_id: WorkspaceId,
    workspace: &gpui::WeakEntity<Workspace>,
    cx: &mut App,
) -> HashSet<PathBuf> {
    let restored = workspace.entity_id();
    if !cx
        .default_global::<SavedKeptOutOf>()
        .0
        .contains_key(&restored)
    {
        let saved = all_saved_kept_out_of(workspace_id, cx);
        cx.default_global::<SavedKeptOutOf>()
            .0
            .insert(restored, saved);
        if let Some(workspace) = workspace.upgrade() {
            cx.observe_release(&workspace, move |_, cx| {
                cx.default_global::<SavedKeptOutOf>().0.remove(&restored);
            })
            .detach();
        }
    }
    cx.default_global::<SavedKeptOutOf>()
        .0
        .get(&restored)
        .and_then(|saved| saved.get(&item_id))
        .cloned()
        .unwrap_or_default()
}

fn all_saved_kept_out_of(
    workspace_id: WorkspaceId,
    cx: &App,
) -> HashMap<ItemId, HashSet<PathBuf>> {
    let db = TerminalDb::global(cx);
    let kvp = KeyValueStore::global(cx);
    db.all_kept_out_of(workspace_id)
        .log_err()
        .unwrap_or_default()
        .into_iter()
        .map(|(item_id, host, saved)| {
            let mut kept_out_of = host
                .filter(|host| !host.is_empty())
                .map(|host| kept_out_of_for_host(&host, &db, &kvp))
                .unwrap_or_default();
            kept_out_of.extend(kept_out_of_from_text(&saved.unwrap_or_default()));
            (item_id, kept_out_of)
        })
        .collect()
}

/// Where the user chose to keep the terminal that ran in `host` out of: saved
/// with it, or for its host by Solo up to 2.5.11.
fn kept_out_of_for_host(host: &str, db: &TerminalDb, kvp: &KeyValueStore) -> HashSet<PathBuf> {
    let with_terminals = db.kept_out_of_for_host(host).log_err().unwrap_or_default();
    let before = kvp
        .read_kvp(&format!("{KEPT_OUT_OF_KEY}{host}"))
        .log_err()
        .flatten();
    with_terminals
        .iter()
        .chain(&before)
        .flat_map(|saved| kept_out_of_from_text(saved))
        .collect()
}

fn kept_out_of_from_text(text: &str) -> impl Iterator<Item = PathBuf> + '_ {
    text.lines()
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
}

/// `kept_out_of` as saved, a folder a line; `None` when there are none.
pub(crate) fn kept_out_of_to_text(kept_out_of: &HashSet<PathBuf>) -> Option<String> {
    let folders: Vec<_> = kept_out_of
        .iter()
        .map(|path| path.to_string_lossy())
        .collect();
    (!folders.is_empty()).then(|| folders.join("\n"))
}

/// Deletes what Solo up to 2.5.11 saved for terminal hosts nothing needs any
/// more: they're not among the `running` ones, and no saved terminal ran in
/// them. One in a tab not opened yet did, and takes it over when it's
/// restored.
#[cfg(any(windows, test))]
pub(crate) async fn forget_gone_hosts(
    running: Vec<String>,
    db: &TerminalDb,
    kvp: &KeyValueStore,
) -> anyhow::Result<()> {
    let keys = kvp.select_bound::<&str, String>(
        "SELECT key FROM kv_store WHERE instr(key, ?) = 1",
    )?(KEPT_OUT_OF_KEY)?;
    if keys.is_empty() {
        return Ok(());
    }
    let mut needed: HashSet<String> = db.terminal_hosts()?.into_iter().collect();
    needed.extend(running);
    for key in keys {
        if key
            .strip_prefix(KEPT_OUT_OF_KEY)
            .is_some_and(|host| !needed.contains(host))
        {
            kvp.delete_kvp(key).await?;
        }
    }
    Ok(())
}

/// A folder of a workspace, and the repository it's in.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Root {
    pub(crate) path: PathBuf,
    pub(crate) repository: Option<PathBuf>,
}

/// How well `roots` fit `directory` in `repository`: the more path
/// components the matching folder or repository has, the better; between
/// equals, the workspace whose first folder it is. `None` when none fit.
fn fit(roots: &[Root], directory: &Path, repository: Option<&Path>) -> Option<usize> {
    let directory = comparable(directory);
    let repository = repository.map(comparable);
    roots
        .iter()
        .enumerate()
        .filter_map(|(ix, root)| {
            let first = usize::from(ix == 0);
            let path = comparable(&root.path);
            if directory.starts_with(&path) {
                Some(path.components().count() * 2 + first)
            } else {
                let root_repository = root.repository.as_deref().map(comparable);
                (repository.is_some() && root_repository == repository).then(|| {
                    repository
                        .as_ref()
                        .map_or(0, |path| path.components().count())
                        * 2
                        + first
                })
            }
        })
        .max()
}

/// SOLO: of the `tabs`' roots, the index of the one that fits `directory`
/// best; the first of those that fit as well. `None` when none fits.
fn best_fit(tabs: &[Vec<Root>], directory: &Path, repository: Option<&Path>) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for (ix, roots) in tabs.iter().enumerate() {
        if let Some(fit) = fit(roots, directory, repository)
            && best.is_none_or(|(_, best)| fit > best)
        {
            best = Some((ix, fit));
        }
    }
    best.map(|(ix, _)| ix)
}

/// SOLO: of the `tabs`, each by its folders, the index of the one a terminal
/// in `directory` belongs in, as for a terminal in a tab; `None` when none
/// fits.
pub(crate) async fn tab_for_directory(
    fs: &dyn Fs,
    directory: &Path,
    tabs: &[Vec<PathBuf>],
) -> Option<usize> {
    let home = paths::home_dir().clone();
    let repository = repository_root(fs, directory, &home).await;
    let mut roots = Vec::with_capacity(tabs.len());
    for tab in tabs {
        roots.push(roots_of(fs, tab.clone(), &home).await);
    }
    best_fit(&roots, directory, repository.as_deref())
}

/// Of the `others`' roots, the index of the one that fits `directory` better
/// than `current` does.
fn better_fit(
    current: &[Root],
    others: &[Vec<Root>],
    directory: &Path,
    repository: Option<&Path>,
) -> Option<usize> {
    let current = fit(current, directory, repository);
    others
        .iter()
        .enumerate()
        .filter_map(|(ix, roots)| Some((ix, fit(roots, directory, repository)?)))
        .filter(|(_, fit)| current.is_none_or(|current| *fit > current))
        .max_by_key(|(_, fit)| *fit)
        .map(|(ix, _)| ix)
}

/// How a terminal in `directory` doesn't fit the tab of `current`.
#[derive(Debug, PartialEq)]
struct Misfit {
    /// Of the `others`, the one it fits better; `None` if none does.
    other: Option<usize>,
    /// Whether it's in a folder of `current` (or in its repository), or
    /// `current` has none.
    in_tab: bool,
}

/// How a terminal in `directory` in `repository` doesn't fit the tab of
/// `current`, with the `others` there are; `None` if it does. A directory
/// as broad as `home` and those above it fit anywhere no other tab fits
/// better.
fn misfit(
    current: &[Root],
    others: &[Vec<Root>],
    directory: &Path,
    repository: Option<&Path>,
    home: &Path,
) -> Option<Misfit> {
    let other = better_fit(current, others, directory, repository);
    let in_tab = current.is_empty() || fit(current, directory, repository).is_some();
    let broad = directory.parent().is_none() || comparable(home).starts_with(comparable(directory));
    (other.is_some() || !(in_tab || broad)).then_some(Misfit { other, in_tab })
}

/// Paths compared as Windows does, ignoring case.
fn comparable(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

/// `path` with `.` and `..` resolved, without touching the file system.
fn normalized(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            component => result.push(component),
        }
    }
    result
}

/// The git repository `directory` is in; a linked worktree's is its main
/// repository. `None` outside one, and for the home directory (some keep their
/// dotfiles in a repository there).
async fn repository_root(fs: &dyn Fs, directory: &Path, home: &Path) -> Option<PathBuf> {
    for ancestor in directory.ancestors() {
        if ancestor == home || ancestor.parent().is_none() {
            return None;
        }
        let dot_git = ancestor.join(".git");
        let Some(metadata) = fs.metadata(&dot_git).await.ok().flatten() else {
            continue;
        };
        if metadata.is_dir {
            return Some(ancestor.to_path_buf());
        }
        return Some(
            main_repository(fs, ancestor, &dot_git)
                .await
                .unwrap_or_else(|| ancestor.to_path_buf()),
        );
    }
    None
}

/// The main repository of the linked worktree at `worktree`, whose `.git` file
/// names its git directory there.
async fn main_repository(fs: &dyn Fs, worktree: &Path, dot_git: &Path) -> Option<PathBuf> {
    let contents = fs.load(dot_git).await.ok()?;
    let git_dir = normalized(&worktree.join(contents.trim().strip_prefix("gitdir:")?.trim()));
    let common_dir = fs.load(&git_dir.join("commondir")).await.ok()?;
    let common_dir = normalized(&git_dir.join(common_dir.trim()));
    if common_dir.file_name()? != ".git" {
        return None;
    }
    common_dir.parent().map(Path::to_path_buf)
}

async fn roots_of(fs: &dyn Fs, paths: Vec<PathBuf>, home: &Path) -> Vec<Root> {
    let mut roots = Vec::with_capacity(paths.len());
    for path in paths {
        let repository = repository_root(fs, &path, home).await;
        roots.push(Root { path, repository });
    }
    roots
}

/// Another workspace tab a terminal can move to.
#[derive(Clone, PartialEq)]
pub(crate) struct Destination {
    /// `None` for a tab to open, of a repository no tab has.
    pub(crate) key: Option<ProjectGroupKey>,
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) workspace: Option<Entity<Workspace>>,
}

impl Destination {
    pub(crate) fn name(&self) -> String {
        self.paths
            .first()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// A terminal's tab and the others it could move to.
struct TabContext {
    workspace: Entity<Workspace>,
    multi_workspace: Entity<MultiWorkspace>,
    fs: Arc<dyn Fs>,
    current_paths: Vec<PathBuf>,
    destinations: Vec<Destination>,
}

/// The tab of `view` and the other tabs of its window; `None` for a terminal
/// not in a workspace's own panes, or of a remote project.
fn tab_context(view: &TerminalView, cx: &App) -> Option<TabContext> {
    let workspace = view.workspace.upgrade()?;
    // Only the workspace's own terminals, not one shown elsewhere.
    let view_handle = view.self_handle.upgrade()?;
    if !crate::command_blocks::terminal_views(&workspace, cx).contains(&view_handle) {
        return None;
    }
    let multi_workspace = workspace.read(cx).multi_workspace()?.upgrade()?;
    let project = workspace.read(cx).project().read(cx);
    if !project.is_local() {
        return None;
    }
    let fs = project.fs().clone();
    let current_key = workspace.read(cx).project_group_key(cx);
    let current_paths: Vec<PathBuf> = current_key.path_list().ordered_paths().cloned().collect();
    let destinations = other_tabs(&multi_workspace, &workspace, cx);
    Some(TabContext {
        workspace,
        multi_workspace,
        fs,
        current_paths,
        destinations,
    })
}

/// The tabs of `multi_workspace` other than that of `workspace`, that have
/// a folder.
fn other_tabs(
    multi_workspace: &Entity<MultiWorkspace>,
    workspace: &Entity<Workspace>,
    cx: &App,
) -> Vec<Destination> {
    let current_key = workspace.read(cx).project_group_key(cx);
    let multi_workspace = multi_workspace.read(cx);
    multi_workspace
        .project_groups(cx)
        .into_iter()
        .filter(|group| group.key != current_key && !group.workspaces.contains(workspace))
        .filter(|group| !group.key.path_list().paths().is_empty())
        .map(|group| Destination {
            workspace: multi_workspace
                .last_active_workspace_for_group(&group.key, cx)
                .or_else(|| group.workspaces.first().cloned()),
            paths: group.key.path_list().ordered_paths().cloned().collect(),
            key: Some(group.key),
        })
        .collect()
}

/// Where the terminal of `view` is: where its agent said it works, else
/// where its shell is.
fn placement_directory(view: &TerminalView, cx: &App) -> Option<PathBuf> {
    view.agent_reported_directory()
        .cloned()
        .or_else(|| follow_working_directory::terminal_directory(view.terminal.read(cx)))
}

fn prompt_started(view: &mut TerminalView, window: &mut Window, cx: &mut Context<TerminalView>) {
    if !cx.has_global::<SettingsStore>()
        || TerminalSettings::get_global(cx).follow_working_directory
    {
        return;
    }
    let restored = std::mem::take(&mut view.restored_at_startup);
    let group_restored = restored
        && cx
            .try_global::<GroupRestoredTerminals>()
            .is_some_and(|group| group.0 == Some(true));
    if group_restored {
        group_restored_terminal(view, window, cx);
    } else {
        check(view, window, cx);
    }
}

/// Moves a terminal restored from before there were workspace tabs to the
/// tab of its project, opening one for its repository if there's none.
fn group_restored_terminal(
    view: &mut TerminalView,
    window: &mut Window,
    cx: &mut Context<TerminalView>,
) {
    let Some(directory) = follow_working_directory::terminal_directory(view.terminal.read(cx))
    else {
        return;
    };
    let Some(TabContext {
        multi_workspace,
        fs,
        current_paths,
        destinations,
        ..
    }) = tab_context(view, cx)
    else {
        return;
    };
    cx.spawn_in(window, async move |view, cx| {
        let home = paths::home_dir().clone();
        let repository = repository_root(fs.as_ref(), &directory, &home).await;
        let current = roots_of(fs.as_ref(), current_paths, &home).await;
        let mut others = Vec::with_capacity(destinations.len());
        for destination in &destinations {
            others.push(roots_of(fs.as_ref(), destination.paths.clone(), &home).await);
        }
        let destination = match better_fit(&current, &others, &directory, repository.as_deref()) {
            Some(ix) => destinations[ix].clone(),
            None if fit(&current, &directory, repository.as_deref()).is_none() => {
                let Some(repository) = repository else {
                    return;
                };
                Destination {
                    key: None,
                    paths: vec![repository],
                    workspace: None,
                }
            }
            None => return,
        };
        let Some(view) = view.upgrade() else {
            return;
        };
        cx.update(|window, cx| {
            move_terminal(view, multi_workspace, destination, false, window, cx)
        })
        .ok();
    })
    .detach();
}

/// Looks again whether the terminal of `view` is in the right tab, if its
/// directory or the tabs changed since it last did.
pub(crate) fn check(view: &mut TerminalView, window: &mut Window, cx: &mut Context<TerminalView>) {
    if !cx.has_global::<SettingsStore>() {
        return;
    }
    let Some(kept_out_of) = view.grouping.kept_out_of.clone() else {
        return;
    };
    let context = (!TerminalSettings::get_global(cx).follow_working_directory
        && view.terminal.read(cx).task().is_none())
    .then(|| Some((placement_directory(view, cx)?, tab_context(view, cx)?)))
    .flatten();
    let Some((directory, context)) = context else {
        view.grouping.checked = None;
        set_misplaced(view, None, cx);
        return;
    };
    let key = CheckKey {
        directory: directory.clone(),
        workspace: context.workspace.entity_id(),
        folders: context.current_paths.clone(),
        tabs: context
            .destinations
            .iter()
            .map(|destination| destination.paths.clone())
            .collect(),
        kept: kept_out_of.len(),
    };
    if view.grouping.checked.as_ref() == Some(&key) {
        return;
    }
    view.grouping.checked = Some(key.clone());
    cx.spawn_in(window, async move |view, cx| {
        let home = paths::home_dir().clone();
        let misplaced = misplaced(
            context.fs.as_ref(),
            &home,
            &directory,
            context.current_paths,
            &context.destinations,
            &kept_out_of,
        )
        .await;
        view.update(cx, |view, cx| {
            // Unless it changed meanwhile.
            if view.grouping.checked.as_ref() == Some(&key) {
                set_misplaced(view, misplaced, cx);
            }
        })
        .ok();
    })
    .detach();
}

fn set_misplaced(
    view: &mut TerminalView,
    misplaced: Option<Misplaced>,
    cx: &mut Context<TerminalView>,
) {
    if view.grouping.misplaced != misplaced {
        view.grouping.misplaced = misplaced;
        cx.emit(ItemEvent::UpdateTab);
        cx.notify();
    }
}

/// Where a terminal in `directory` is, when that isn't the tab of
/// `current_paths`: in another of the `destinations`, or in none. Kept
/// there when its destination is in `kept_out_of`.
async fn misplaced(
    fs: &dyn Fs,
    home: &Path,
    directory: &Path,
    current_paths: Vec<PathBuf>,
    destinations: &[Destination],
    kept_out_of: &HashSet<PathBuf>,
) -> Option<Misplaced> {
    let repository = repository_root(fs, directory, home).await;
    let tab_name = current_paths
        .first()
        .map(|path| folder_name(path))
        .unwrap_or_else(|| tr("Empty", "空").to_string());
    let current = roots_of(fs, current_paths, home).await;
    let mut others = Vec::with_capacity(destinations.len());
    for destination in destinations {
        others.push(roots_of(fs, destination.paths.clone(), home).await);
    }
    let misfit = misfit(&current, &others, directory, repository.as_deref(), home)?;
    let project = repository.unwrap_or_else(|| directory.to_path_buf());
    let destination = match misfit.other {
        Some(ix) => destinations[ix].clone(),
        None => Destination {
            key: None,
            paths: vec![project.clone()],
            workspace: None,
        },
    };
    let kept = destination
        .paths
        .first()
        .is_some_and(|path| kept_out_of.contains(&comparable(path)));
    Some(Misplaced {
        directory: directory.to_path_buf(),
        name: folder_name(&project),
        tab_name,
        destination,
        in_tab: misfit.in_tab,
        kept,
    })
}

impl TerminalView {
    /// Moves the terminal where it belongs and shows it there; if `all`,
    /// with the others of its tab that belong there too.
    fn move_where_it_belongs(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(misplaced) = self.grouping.misplaced.clone() else {
            return;
        };
        let Some(context) = tab_context(self, cx) else {
            return;
        };
        let Some(this) = self.self_handle.upgrade() else {
            return;
        };
        let target = misplaced.destination_path();
        let others: Vec<Entity<TerminalView>> = if all {
            crate::command_blocks::terminal_views(&context.workspace, cx)
                .into_iter()
                .filter(|other| *other != this)
                .filter(|other| {
                    other
                        .read(cx)
                        .grouping
                        .misplaced
                        .as_ref()
                        .is_some_and(|other| !other.kept && other.destination_path() == target)
                })
                .collect()
        } else {
            Vec::new()
        };
        move_terminal(
            this,
            context.multi_workspace.clone(),
            misplaced.destination.clone(),
            true,
            window,
            cx,
        );
        for other in others {
            move_terminal(
                other,
                context.multi_workspace.clone(),
                misplaced.destination.clone(),
                false,
                window,
                cx,
            );
        }
    }

    /// Keeps the terminal in its tab: it isn't offered to move there again.
    fn keep_here(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self
            .grouping
            .misplaced
            .as_ref()
            .and_then(Misplaced::destination_path)
        else {
            return;
        };
        self.grouping
            .kept_out_of
            .get_or_insert_default()
            .insert(path);
        if let Some(misplaced) = self.grouping.misplaced.as_mut() {
            misplaced.kept = true;
        }
        self.mark_needs_serialize(cx);
        cx.notify();
    }

    fn close_misplaced_bar(&mut self, cx: &mut Context<Self>) {
        self.grouping.bar_closed_for = self
            .grouping
            .misplaced
            .as_ref()
            .and_then(Misplaced::destination_path);
        cx.notify();
    }

    pub(crate) fn move_to_own_tab(
        &mut self,
        _: &MoveToOwnTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_where_it_belongs(false, window, cx);
    }

    pub(crate) fn move_to_tab(
        &mut self,
        action: &MoveToTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(context) = tab_context(self, cx) else {
            return;
        };
        let Some(this) = self.self_handle.upgrade() else {
            return;
        };
        let path = comparable(&action.path);
        let destination = context
            .destinations
            .into_iter()
            .find(|destination| {
                destination
                    .paths
                    .first()
                    .is_some_and(|first| comparable(first) == path)
            })
            .unwrap_or_else(|| Destination {
                key: None,
                paths: vec![action.path.clone()],
                workspace: None,
            });
        move_terminal(this, context.multi_workspace, destination, true, window, cx);
    }

    pub(crate) fn move_to_new_tab(
        &mut self,
        _: &MoveToNewTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr("Move Here", "移到这里").into()),
        });
        cx.spawn_in(window, async move |view, cx| {
            let Some(path) = chosen
                .await
                .ok()
                .and_then(|chosen| chosen.log_err().flatten())
                .and_then(|paths| paths.into_iter().next())
            else {
                return;
            };
            view.update_in(cx, |view, window, cx| {
                view.move_to_tab(&MoveToTab { path }, window, cx)
            })
            .ok();
        })
        .detach();
    }

    /// The tab menu's entries to move the terminal: where it belongs, if
    /// that isn't its tab, and to any other tab of its window or a new one.
    pub(crate) fn move_menu_entries(&self, cx: &App) -> Vec<TabContextEntry> {
        let Some(context) = tab_context(self, cx) else {
            return Vec::new();
        };
        let mut entries = Vec::new();
        if let Some(misplaced) = &self.grouping.misplaced {
            entries.push(TabContextEntry::Action(
                misplaced.menu_label().into(),
                Box::new(MoveToOwnTab),
            ));
        }
        let mut tabs: Vec<(SharedString, Box<dyn Action>)> = context
            .destinations
            .iter()
            .filter_map(|destination| {
                let path = destination.paths.first()?.clone();
                Some((
                    SharedString::from(destination.name()),
                    Box::new(MoveToTab { path }) as Box<dyn Action>,
                ))
            })
            .collect();
        tabs.push((
            tr("New Workspace…", "新工作区…").into(),
            Box::new(MoveToNewTab),
        ));
        entries.push(TabContextEntry::Submenu(
            tr("Move to Workspace", "移到工作区").into(),
            tabs,
        ));
        entries
    }

    /// The mark on the tab of a terminal in no folder of its tab: the folder
    /// it's in, its full path on hover.
    pub(crate) fn render_misplaced_mark(&self, cx: &App) -> Option<AnyElement> {
        let misplaced = self
            .grouping
            .misplaced
            .as_ref()
            .filter(|misplaced| misplaced.marks_tab())?;
        let path = misplaced.directory.display().to_string();
        Some(
            h_flex()
                .id("misplaced-terminal-mark")
                .debug_selector(|| "misplaced-terminal-mark".into())
                // A narrow tab cuts its title first, then this, to its icon.
                .flex_shrink(1.)
                .min_w(rems_from_px(18_f32))
                .overflow_hidden()
                .gap_0p5()
                .px_1()
                .rounded_sm()
                .border_1()
                .border_dashed()
                .border_color(cx.theme().colors().border)
                .child(
                    Icon::new(IconName::Folder)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .child(
                    div().min_w_0().child(
                        Label::new(misplaced.name.clone())
                            .untranslated()
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .single_line()
                            .truncate(),
                    ),
                )
                .tooltip(Tooltip::text(path))
                .into_any_element(),
        )
    }

    /// The bar on top of a terminal not in its tab, unless the user chose
    /// to keep it there or closed the bar.
    pub(crate) fn render_misplaced_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let misplaced = self
            .grouping
            .misplaced
            .as_ref()
            .filter(|misplaced| !misplaced.kept)?;
        if self.grouping.bar_closed_for.is_some()
            && self.grouping.bar_closed_for == misplaced.destination_path()
        {
            return None;
        }
        let agent = self
            .agent_status()
            .filter(|(_, status)| status.is_running())
            .map(|(name, _)| name.to_string());
        Some(
            h_flex()
                .id("misplaced-terminal-bar")
                .debug_selector(|| "misplaced-terminal-bar".into())
                .w_full()
                .flex_none()
                .gap_2()
                .px_2()
                .py_1()
                .bg(cx.theme().colors().editor_subheader_background)
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Icon::new(IconName::Folder)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    v_flex()
                        .min_w_0()
                        .flex_1()
                        .child(
                            Label::new(misplaced.message())
                                .untranslated()
                                .size(LabelSize::Small)
                                .truncate(),
                        )
                        .when_some(agent, |this, agent| {
                            this.child(
                                Label::new(carries_on_note(&agent))
                                    .untranslated()
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                        }),
                )
                .child(
                    Button::new("move-misplaced-terminal", misplaced.move_label())
                        .style(ButtonStyle::Filled)
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.move_where_it_belongs(true, window, cx)
                        })),
                )
                .child(
                    Button::new("keep-misplaced-terminal", tr("Keep It Here", "留在这里"))
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|view, _, _, cx| view.keep_here(cx))),
                )
                .child(
                    IconButton::new("close-misplaced-terminal-bar", IconName::Close)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text(tr("Close", "关闭")))
                        .on_click(cx.listener(|view, _, _, cx| view.close_misplaced_bar(cx))),
                )
                .into_any_element(),
        )
    }
}

/// The folders of `roots` unrelated to the first one: neither in it nor in
/// its repository, nor in a repository another of them is in.
fn unrelated_roots(roots: &[Root]) -> Vec<Root> {
    let Some((first, rest)) = roots.split_first() else {
        return Vec::new();
    };
    let first_path = comparable(&first.path);
    let first_repository = first.repository.as_deref().map(comparable);
    rest.iter()
        .filter(|root| {
            let path = comparable(&root.path);
            let repository = root.repository.as_deref().map(comparable);
            !path.starts_with(&first_path)
                && !first_path.starts_with(&path)
                && (repository.is_none() || repository != first_repository)
        })
        .cloned()
        .collect()
}

/// Offers, once, to split a workspace whose folders are unrelated projects
/// into a tab each.
fn check_unrelated_folders(window: &mut Window, cx: &mut Context<Workspace>) {
    if !cx.has_global::<db::AppDatabase>() || !cx.has_global::<SettingsStore>() {
        return;
    }
    let kvp = KeyValueStore::global(cx);
    cx.spawn_in(window, async move |workspace, cx| {
        cx.background_executor().timer(SPLIT_CHECK_DELAY).await;
        let Some((fs, paths)) = workspace
            .update(cx, |workspace, cx| {
                if TerminalSettings::get_global(cx).follow_working_directory {
                    return None;
                }
                let project = workspace.project().read(cx);
                if !project.is_local() {
                    return None;
                }
                let paths: Vec<PathBuf> = project
                    .visible_worktrees(cx)
                    .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                    .collect();
                (paths.len() > 1).then(|| (project.fs().clone(), paths))
            })
            .ok()
            .flatten()
        else {
            return;
        };
        let home = paths::home_dir().clone();
        let roots = roots_of(fs.as_ref(), paths.clone(), &home).await;
        let unrelated = unrelated_roots(&roots);
        if unrelated.is_empty() {
            return;
        }
        let key = format!(
            "{KEPT_TOGETHER_KEY}{}",
            paths
                .iter()
                .map(|path| comparable(path).to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("|")
        );
        let kept = cx
            .background_spawn({
                let kvp = kvp.clone();
                let key = key.clone();
                async move { kvp.read_kvp(&key) }
            })
            .await
            .log_err()
            .flatten()
            .is_some();
        if kept {
            return;
        }
        let Some(workspace_entity) = workspace.upgrade() else {
            return;
        };
        let loose = loose_terminals(&workspace_entity, fs.as_ref(), &home, &roots, cx).await;
        workspace
            .update_in(cx, |workspace, window, cx| {
                // Not over a dialog the user has open; it's offered again
                // next time.
                if workspace.has_active_modal(window, cx) {
                    return;
                }
                let weak = cx.entity().downgrade();
                workspace.toggle_modal(window, cx, |_, cx| {
                    SplitWorkspaceModal::new(weak, roots, unrelated, loose, key, cx)
                });
            })
            .ok();
    })
    .detach();
}

/// The terminals of `workspace` whose directory is in none of its folders,
/// `roots`, nor so broad as the home directory.
async fn loose_terminals(
    workspace: &Entity<Workspace>,
    fs: &dyn Fs,
    home: &Path,
    roots: &[Root],
    cx: &mut gpui::AsyncWindowContext,
) -> Vec<LooseTerminal> {
    let Some((terminals, destinations)) = cx
        .update(|_, cx| {
            let terminals: Vec<_> = crate::command_blocks::terminal_views(workspace, cx)
                .into_iter()
                .filter(|view| view.read(cx).terminal.read(cx).task().is_none())
                .filter_map(|view| {
                    let directory = placement_directory(view.read(cx), cx)?;
                    let view_ref = view.read(cx);
                    let card = view_ref.tab_card(cx);
                    let title = card
                        .as_ref()
                        .and_then(|card| card.agent.as_ref()?.session_title.clone())
                        .or_else(|| card.map(|card| card.title))
                        .unwrap_or_default();
                    let agent = view_ref
                        .agent_status()
                        .map(|(name, status)| (name.to_string(), status.is_running()));
                    Some((view.downgrade(), title, agent, directory))
                })
                .collect();
            let destinations = workspace
                .read(cx)
                .multi_workspace()
                .and_then(|multi_workspace| multi_workspace.upgrade())
                .map(|multi_workspace| other_tabs(&multi_workspace, workspace, cx))
                .unwrap_or_default();
            (terminals, destinations)
        })
        .ok()
    else {
        return Vec::new();
    };
    let mut others = Vec::with_capacity(destinations.len());
    for destination in &destinations {
        others.push(roots_of(fs, destination.paths.clone(), home).await);
    }
    let mut loose = Vec::new();
    for (view, title, agent, directory) in terminals {
        let repository = repository_root(fs, &directory, home).await;
        let Some(misfit) = misfit(roots, &others, &directory, repository.as_deref(), home)
            .filter(|misfit| !misfit.in_tab)
        else {
            continue;
        };
        let project = repository.unwrap_or_else(|| directory.clone());
        let own = match misfit.other {
            Some(ix) => destinations[ix].clone(),
            None => Destination {
                key: None,
                paths: vec![project.clone()],
                workspace: None,
            },
        };
        loose.push(LooseTerminal {
            view,
            title,
            agent,
            directory,
            own,
            name: folder_name(&project),
        });
    }
    loose
}

pub(crate) fn folder_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Remembers, by `key`, the user chose to keep a workspace's folders
/// together.
pub(crate) fn keep_together(key: String, cx: &App) {
    if !cx.has_global::<db::AppDatabase>() {
        return;
    }
    let kvp = KeyValueStore::global(cx);
    cx.background_spawn(async move {
        kvp.write_kvp(key, "1".to_string()).await.log_err();
    })
    .detach();
}

/// Splits `unrelated` off `workspace`: each becomes a tab of its own (or
/// joins the tab it's the first folder of), with the terminals in it. The
/// `loose` terminals, in none of its folders, go as chosen.
pub(crate) fn split_workspace_now(
    workspace: &Entity<Workspace>,
    unrelated: &[Root],
    loose: Vec<(Entity<TerminalView>, Destination, Choice)>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(multi_workspace) = workspace
        .read(cx)
        .multi_workspace()
        .and_then(|multi_workspace| multi_workspace.upgrade())
    else {
        return;
    };
    let views = crate::command_blocks::terminal_views(workspace, cx);
    let groups = multi_workspace.read(cx).project_groups(cx);
    let mut split_destinations = Vec::with_capacity(unrelated.len());
    for root in unrelated {
        let path = comparable(&root.path);
        // The tab it's the first folder of, if there is one.
        let existing = groups.iter().find(|group| {
            !group.workspaces.contains(workspace)
                && group
                    .key
                    .path_list()
                    .ordered_paths()
                    .next()
                    .is_some_and(|first| comparable(first) == path)
        });
        let destination = match existing {
            Some(group) => Destination {
                workspace: multi_workspace
                    .read(cx)
                    .last_active_workspace_for_group(&group.key, cx)
                    .or_else(|| group.workspaces.first().cloned()),
                paths: group.key.path_list().ordered_paths().cloned().collect(),
                key: Some(group.key.clone()),
            },
            None => Destination {
                key: None,
                paths: vec![root.path.clone()],
                workspace: None,
            },
        };
        split_destinations.push(destination.clone());
        // Its terminals: those whose directory is in it.
        let moving: Vec<Entity<TerminalView>> = views
            .iter()
            .filter(|view| {
                follow_working_directory::terminal_directory(view.read(cx).terminal.read(cx))
                    .is_some_and(|directory| comparable(&directory).starts_with(&path))
            })
            .cloned()
            .collect();
        let goes_to_it = loose
            .iter()
            .any(|(_, _, choice)| *choice == Choice::SplitOff(split_destinations.len() - 1));
        if moving.is_empty() && !goes_to_it {
            let opening = destination_workspace(&multi_workspace, &destination, false, window, cx);
            cx.background_spawn(opening).detach();
        }
        for view in moving {
            move_terminal(
                view,
                multi_workspace.clone(),
                destination.clone(),
                false,
                window,
                cx,
            );
        }
        // The folder leaves this workspace.
        workspace.update(cx, |workspace, cx| {
            workspace.project().update(cx, |project, cx| {
                let worktree = project
                    .visible_worktrees(cx)
                    .find(|worktree| comparable(&worktree.read(cx).abs_path()) == path)
                    .map(|worktree| worktree.read(cx).id());
                if let Some(worktree) = worktree {
                    project.remove_worktree(worktree, cx);
                }
            })
        });
    }
    for (view, own, choice) in loose {
        let destination = match choice {
            Choice::Own => own,
            Choice::Stay => continue,
            Choice::SplitOff(ix) => match split_destinations.get(ix) {
                Some(destination) => destination.clone(),
                None => continue,
            },
        };
        move_terminal(
            view,
            multi_workspace.clone(),
            destination,
            false,
            window,
            cx,
        );
    }
}

/// The workspace of `destination`, opened if it isn't yet: in the background
/// unless `activate`.
pub(crate) fn destination_workspace(
    multi_workspace: &Entity<MultiWorkspace>,
    destination: &Destination,
    activate: bool,
    window: &mut Window,
    cx: &mut App,
) -> Shared<Task<Option<Entity<Workspace>>>> {
    if let Some(workspace) = destination.workspace.clone() {
        return Task::ready(Some(workspace)).shared();
    }
    let Some(path) = destination.paths.first().cloned() else {
        return Task::ready(None).shared();
    };
    if let Some(task) = cx.default_global::<OpeningWorkspaces>().0.get(&path) {
        return task.clone();
    }
    let path_list = destination.key.as_ref().map_or_else(
        || util::path_list::PathList::new(&destination.paths),
        |key| key.path_list().clone(),
    );
    let open = multi_workspace.update(cx, |multi_workspace, cx| {
        multi_workspace.find_or_create_local_workspace(
            path_list,
            destination.key.clone(),
            None,
            if activate {
                OpenMode::Activate
            } else {
                OpenMode::Add
            },
            None,
            window,
            cx,
        )
    });
    let task = cx
        .spawn({
            let path = path.clone();
            async move |cx| {
                let workspace = open.await.log_err();
                cx.update(|cx| cx.default_global::<OpeningWorkspaces>().0.remove(&path));
                workspace
            }
        })
        .shared();
    cx.default_global::<OpeningWorkspaces>()
        .0
        .insert(path, task.clone());
    task
}

/// SOLO: the terminal panel of `workspace` (one that just opened adds its
/// panels a moment later), once it has restored its terminals: a terminal
/// added meanwhile lands in the panel's placeholder pane, which the
/// restoration then splits off to the right of the restored terminals.
/// Counted as a terminal on its way, so the panel doesn't start a shell of
/// its own meanwhile, until [`done_adding_terminal`].
pub(crate) async fn panel_ready_for_terminal(
    workspace: &Entity<Workspace>,
    cx: &mut gpui::AsyncApp,
) -> Option<Entity<TerminalPanel>> {
    let started = std::time::Instant::now();
    let panel = loop {
        if let Some(panel) =
            workspace.read_with(cx, |workspace, cx| workspace.panel::<TerminalPanel>(cx))
        {
            break panel;
        }
        if started.elapsed() > PANEL_TIMEOUT {
            log::warn!("no terminal panel to add the terminal to");
            return None;
        }
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
    };
    panel.update(cx, |panel, _| panel.pending_terminals_to_add += 1);
    while panel.read_with(cx, |panel, _| panel.restoring) {
        if started.elapsed() > PANEL_TIMEOUT {
            log::warn!("terminal panel still restoring; adding the terminal anyway");
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
    }
    Some(panel)
}

/// SOLO: the terminal [`panel_ready_for_terminal`] waited for was added (or
/// not).
pub(crate) fn done_adding_terminal(panel: &Entity<TerminalPanel>, cx: &mut gpui::AsyncApp) {
    panel.update(cx, |panel, cx| {
        panel.pending_terminals_to_add = panel.pending_terminals_to_add.saturating_sub(1);
        cx.notify();
    });
}

/// Moves the terminal of `view` to the terminal panel of `destination`, and
/// shows it there if `activate`.
fn move_terminal(
    view: Entity<TerminalView>,
    multi_workspace: Entity<MultiWorkspace>,
    destination: Destination,
    activate: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let workspace = destination_workspace(&multi_workspace, &destination, activate, window, cx);
    window
        .spawn(cx, async move |cx| {
            let Some(workspace) = workspace.await else {
                return;
            };
            let Some(panel) = panel_ready_for_terminal(&workspace, cx).await else {
                return;
            };
            done_adding_terminal(&panel, cx);
            cx.update(|window, cx| {
                move_to_panel(&view, &workspace, &multi_workspace, activate, window, cx)
            })
            .ok();
        })
        .detach();
}

fn move_to_panel(
    view: &Entity<TerminalView>,
    destination: &Entity<Workspace>,
    multi_workspace: &Entity<MultiWorkspace>,
    activate: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(source_workspace) = view.read(cx).workspace.upgrade() else {
        return;
    };
    if &source_workspace == destination {
        return;
    }
    let Some(panel) = destination.read(cx).panel::<TerminalPanel>(cx) else {
        return;
    };
    // SOLO: next to its terminals, not into an empty pane of its own.
    let destination_pane = panel.read(cx).pane_for_moved_terminal(cx);
    // Closed meanwhile.
    if !take_from_its_pane(view, &source_workspace, destination, window, cx) {
        return;
    }
    destination_pane.update(cx, |pane, cx| {
        pane.add_item(Box::new(view.clone()), activate, activate, None, window, cx)
    });
    if activate {
        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(destination.clone(), None, window, cx)
        });
        activate_terminal_view(destination, view, window, cx);
        let focus_handle = view.read(cx).focus_handle.clone();
        window.focus(&focus_handle, cx);
    }
    workspace::agent_activity::notify(cx);
}

/// Takes the terminal of `view` out of its pane in `source_workspace`, for
/// `destination` to add it; `false` if it's in none (closed meanwhile).
fn take_from_its_pane(
    view: &Entity<TerminalView>,
    source_workspace: &Entity<Workspace>,
    destination: &Entity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    // The pane it's in.
    let source = {
        let source_workspace = source_workspace.read(cx);
        let panel_panes = source_workspace
            .panel::<TerminalPanel>(cx)
            .map(|panel| panel.read(cx).center.panes().into_iter().cloned().collect())
            .unwrap_or_else(Vec::new);
        let center_panes = source_workspace.panes().to_vec();
        panel_panes
            .into_iter()
            .chain(center_panes)
            .find(|pane| pane.read(cx).index_for_item(view).is_some())
    };
    let Some(source) = source else {
        return false;
    };
    view.update(cx, |view, cx| view.set_workspace(destination, window, cx));
    let (terminal, focus_handle) = {
        let view = view.read(cx);
        (view.terminal.clone(), view.focus_handle.clone())
    };
    follow_working_directory::watch(view, terminal, focus_handle, destination, window, cx);
    // Its pane goes when it leaves it empty, as when it's closed.
    source.update(cx, |pane, cx| {
        pane.remove_item(view.entity_id(), false, true, window, cx)
    });
    true
}

/// SOLO: the terminal open in another tab of the window of `workspace` that
/// uses the terminal host `pipe`, taken out of its pane for `workspace` to
/// add: a saved terminal of `workspace` ran in that host, so it belongs
/// there (it was opened elsewhere before its tab was, say by an older Solo
/// that opened hosts no terminal used in the current tab). `None` when no
/// other tab of the window has it.
pub(crate) fn take_open_terminal(
    pipe: &str,
    workspace: &Entity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<TerminalView>> {
    let multi_workspace = workspace.read(cx).multi_workspace()?.upgrade()?;
    let (source_workspace, view) = multi_workspace
        .read(cx)
        .workspaces()
        .filter(|candidate| *candidate != workspace)
        .find_map(|candidate| {
            crate::command_blocks::terminal_views(candidate, cx)
                .into_iter()
                .find(|view| view.read(cx).uses_host(pipe, cx))
                .map(|view| (candidate.clone(), view))
        })?;
    take_from_its_pane(&view, &source_workspace, workspace, window, cx).then_some(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use project::FakeFs;
    use serde_json::json;
    use util::path;

    fn root(path: &str, repository: Option<&str>) -> Root {
        Root {
            path: PathBuf::from(path),
            repository: repository.map(PathBuf::from),
        }
    }

    #[test]
    fn test_a_folder_belongs_to_the_tab_it_comes_first_in() {
        // Dragon_Art's workspace also holds godot_engine; godot_engine has a
        // tab of its own.
        let mixed = vec![
            root("/repos/dragon_art", Some("/repos/dragon_art")),
            root("/repos/godot", Some("/repos/godot")),
        ];
        let godot = vec![root("/repos/godot", Some("/repos/godot"))];
        let repository = Some(Path::new("/repos/godot"));
        assert_eq!(
            better_fit(
                &mixed,
                std::slice::from_ref(&godot),
                Path::new("/repos/godot/src"),
                repository
            ),
            Some(0)
        );
        // And stays there.
        assert_eq!(
            better_fit(
                &godot,
                std::slice::from_ref(&mixed),
                Path::new("/repos/godot/src"),
                repository
            ),
            None
        );
    }

    #[test]
    fn test_unrelated_roots() {
        let paths = |roots: Vec<Root>| -> Vec<PathBuf> {
            unrelated_roots(&roots)
                .into_iter()
                .map(|root| root.path)
                .collect()
        };
        // Three repositories: the last two are unrelated to the first.
        assert_eq!(
            paths(vec![
                root("/work/player", Some("/work/dnvfx")),
                root("/work/dragon_art", Some("/work/dragon_art")),
                root("/work/godot", Some("/work/godot")),
            ]),
            [
                PathBuf::from("/work/dragon_art"),
                PathBuf::from("/work/godot")
            ]
        );
        // A folder of the same repository, or inside the first: related.
        assert!(
            paths(vec![
                root("/work/solo", Some("/work/solo")),
                root("/work/solo-task", Some("/work/solo")),
                root("/work/solo/docs", Some("/work/solo")),
            ])
            .is_empty()
        );
        assert!(paths(vec![root("/work/solo", None)]).is_empty());
    }

    #[test]
    fn test_better_fit() {
        let solo = vec![root("/repos/solo", Some("/repos/solo"))];
        let godot = vec![root("/repos/godot", Some("/repos/godot"))];
        let solo_crates = vec![root("/repos/solo/crates", Some("/repos/solo"))];
        let repos = vec![root("/repos", None)];
        let empty: Vec<Root> = Vec::new();
        let fits = |current: &[Root], others: &[Vec<Root>], directory: &str, repository| {
            better_fit(current, others, Path::new(directory), repository)
        };
        let solo_repository = Some(Path::new("/repos/solo"));

        // In the current tab's folder.
        assert_eq!(
            fits(
                &solo,
                std::slice::from_ref(&godot),
                "/repos/solo/src",
                solo_repository
            ),
            None
        );
        // In another tab's folder.
        assert_eq!(
            fits(
                &godot,
                std::slice::from_ref(&solo),
                "/repos/solo/src",
                solo_repository
            ),
            Some(0)
        );
        // In another tab's repository, outside its folder.
        assert_eq!(
            fits(
                &godot,
                std::slice::from_ref(&solo_crates),
                "/repos/solo/docs",
                solo_repository
            ),
            Some(0)
        );
        // The current tab has a folder around it, another the repository
        // itself.
        assert_eq!(
            fits(
                &repos,
                std::slice::from_ref(&solo),
                "/repos/solo/src",
                solo_repository
            ),
            Some(0)
        );
        // The current tab is the repository; another has a folder inside it.
        assert_eq!(
            fits(
                &solo,
                std::slice::from_ref(&solo_crates),
                "/repos/solo/docs",
                solo_repository
            ),
            None
        );
        // No tab has it.
        assert_eq!(
            fits(
                &godot,
                std::slice::from_ref(&repos),
                "/elsewhere/x",
                Some(Path::new("/elsewhere/x"))
            ),
            None
        );
        // An empty workspace fits nothing.
        assert_eq!(
            fits(
                &empty,
                &[godot.clone(), solo],
                "/repos/solo",
                solo_repository
            ),
            Some(1)
        );
        // Outside a repository.
        assert_eq!(
            fits(&godot, std::slice::from_ref(&repos), "/repos/notes", None),
            Some(0)
        );
    }

    /// Workspace 2 on 2026-11-10: only godot_engine, with terminals in
    /// DragonNest, which no tab has.
    #[test]
    fn test_misfit() {
        let home = Path::new("/users/admin");
        let godot = vec![root(
            "/work/Godot/godot_engine",
            Some("/work/Godot/godot_engine"),
        )];
        let others = vec![
            vec![root("/work/TCFrameWork", Some("/work/TCFrameWork"))],
            vec![root("/work/solo", Some("/work/solo"))],
        ];
        let dragon_nest = Some(Path::new("/work/DragonNest"));
        let misfit = |current: &[Root], others: &[Vec<Root>], directory: &str, repository| {
            super::misfit(current, others, Path::new(directory), repository, home)
        };

        // In no tab: marked, a tab of its own offered.
        assert_eq!(
            misfit(&godot, &others, "/work/DragonNest", dragon_nest),
            Some(Misfit {
                other: None,
                in_tab: false
            })
        );
        assert_eq!(
            misfit(&godot, &others, "/work/DragonNest/Client", dragon_nest),
            Some(Misfit {
                other: None,
                in_tab: false
            })
        );
        // In the tab: fine.
        assert_eq!(
            misfit(
                &godot,
                &others,
                "/work/Godot/godot_engine/scene",
                Some(Path::new("/work/Godot/godot_engine"))
            ),
            None
        );
        // Once DragonNest has a tab: that one.
        let mut with_dragon_nest = others.clone();
        with_dragon_nest.push(vec![root("/work/DragonNest", Some("/work/DragonNest"))]);
        assert_eq!(
            misfit(&godot, &with_dragon_nest, "/work/DragonNest", dragon_nest),
            Some(Misfit {
                other: Some(2),
                in_tab: false
            })
        );
        // In the tab, but another fits it better: no mark, but offered.
        let solo_crates = vec![root("/work/solo/crates", Some("/work/solo"))];
        assert_eq!(
            misfit(
                &[root("/work", None)],
                std::slice::from_ref(&solo_crates),
                "/work/solo/crates/terminal",
                Some(Path::new("/work/solo"))
            ),
            Some(Misfit {
                other: Some(0),
                in_tab: true
            })
        );
        // The home directory and above fit anywhere.
        assert_eq!(misfit(&godot, &others, "/users/admin", None), None);
        assert_eq!(misfit(&godot, &others, "/users", None), None);
        assert_eq!(misfit(&godot, &others, "/", None), None);
        // A tab without folders: nothing to mark.
        assert_eq!(misfit(&[], &others, "/work/DragonNest", dragon_nest), None);
        // The folders being split, for the split dialog: DragonNest is in
        // none of them.
        let mixed = vec![
            root("/work/player", Some("/work/dnvfx")),
            root("/work/Dragon_Art", Some("/work/Dragon_Art")),
            root("/work/Godot/godot_engine", Some("/work/Godot/godot_engine")),
        ];
        assert_eq!(
            misfit(&mixed, &[], "/work/DragonNest", dragon_nest),
            Some(Misfit {
                other: None,
                in_tab: false
            })
        );
        assert_eq!(
            misfit(
                &mixed,
                &[],
                "/work/Dragon_Art/Textures",
                Some(Path::new("/work/Dragon_Art"))
            ),
            None
        );
    }

    /// The paths as they were on the user's machine.
    #[cfg(windows)]
    #[test]
    fn test_misfit_windows_paths() {
        let home = Path::new(r"C:\Users\Admin");
        let godot = vec![root(
            r"G:\GitWorkProject\Godot\godot_engine",
            Some(r"G:\GitWorkProject\Godot\godot_engine"),
        )];
        let others = vec![vec![root(r"G:\GitWorkProject\DragonNest", None)]];
        // Case doesn't matter.
        assert_eq!(
            misfit(
                &godot,
                &others,
                Path::new(r"g:\gitworkproject\dragonnest\Client"),
                None,
                home
            ),
            Some(Misfit {
                other: Some(0),
                in_tab: false
            })
        );
        // The other DragonNest, under 龙之谷, is another directory: no tab
        // has it.
        assert_eq!(
            misfit(
                &godot,
                &others,
                Path::new(r"G:\GitWorkProject\龙之谷\DragonNest"),
                None,
                home
            ),
            Some(Misfit {
                other: None,
                in_tab: false
            })
        );
        assert_eq!(
            misfit(&godot, &others, Path::new(r"C:\Users\Admin"), None, home),
            None
        );
        assert_eq!(misfit(&godot, &others, Path::new(r"G:\"), None, home), None);
    }

    #[gpui::test]
    async fn test_misplaced(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/work"),
            json!({
                "Godot": { "godot_engine": { ".git": {}, "scene": {} } },
                "DragonNest": { ".git": {}, "Client": {} },
                "龙之谷": { "DragonNest": { ".git": {} } },
                "TCFrameWork": { ".git": {} },
                "solo": { ".git": {} },
            }),
        )
        .await;
        let home = Path::new(path!("/users/admin"));
        let godot_engine = PathBuf::from(path!("/work/Godot/godot_engine"));
        let dragon_nest = PathBuf::from(path!("/work/DragonNest"));
        let tab = |path: &str| Destination {
            key: None,
            paths: vec![PathBuf::from(path)],
            workspace: None,
        };
        let others = vec![tab(path!("/work/TCFrameWork")), tab(path!("/work/solo"))];
        let mut kept = HashSet::default();
        let misplaced = async |directory: &str, kept: &HashSet<PathBuf>| {
            super::misplaced(
                fs.as_ref(),
                home,
                Path::new(directory),
                vec![godot_engine.clone()],
                &others,
                kept,
            )
            .await
        };

        // The claude terminal in DragonNest, below its repository.
        let claude = misplaced(path!("/work/DragonNest/Client"), &kept)
            .await
            .expect("not in the godot_engine tab");
        assert_eq!(claude.name, "DragonNest");
        assert_eq!(claude.tab_name, "godot_engine");
        assert_eq!(claude.destination.paths, std::slice::from_ref(&dragon_nest));
        assert!(claude.destination.key.is_none());
        assert!(claude.marks_tab());
        assert_eq!(
            claude.card_note().as_deref(),
            Some(tr(
                "Not in a folder of the godot_engine tab",
                "不在 godot_engine 标签的文件夹里"
            ))
        );
        assert_eq!(
            claude.move_label(),
            tr(
                "Open DragonNest in a New Tab and Move There",
                "在新标签中打开 DragonNest 并移过去"
            )
        );
        assert_eq!(
            claude.menu_label(),
            tr("Move to a New DragonNest Tab", "移到 DragonNest 的新标签")
        );
        let directory = Path::new(path!("/work/DragonNest/Client")).display();
        assert_eq!(
            claude.message(),
            if util::i18n::is_chinese() {
                format!("这个终端在 {directory}，不在 godot_engine 标签的文件夹里。")
            } else {
                format!("This terminal is in {directory}, not in a folder of the godot_engine tab.")
            }
        );
        // The shell next to it goes to the same tab.
        let shell = misplaced(path!("/work/DragonNest"), &kept).await.unwrap();
        assert_eq!(shell.destination_path(), claude.destination_path());

        // The godot_engine terminals stay.
        assert!(
            misplaced(path!("/work/Godot/godot_engine/scene"), &kept)
                .await
                .is_none()
        );
        assert!(
            misplaced(path!("/work/Godot/godot_engine"), &kept)
                .await
                .is_none()
        );

        // The DragonNest under 龙之谷 is another project.
        let other_dragon_nest = misplaced(path!("/work/龙之谷/DragonNest"), &kept)
            .await
            .unwrap();
        assert_eq!(other_dragon_nest.name, "DragonNest");
        assert_ne!(
            other_dragon_nest.destination_path(),
            claude.destination_path()
        );

        // Kept here: no mark, but the card still says where it is.
        kept.insert(comparable(&dragon_nest));
        let kept_claude = misplaced(path!("/work/DragonNest/Client"), &kept)
            .await
            .unwrap();
        assert!(kept_claude.kept && !kept_claude.marks_tab());
        assert!(kept_claude.card_note().is_some());
        assert!(
            !misplaced(path!("/work/龙之谷/DragonNest"), &kept)
                .await
                .unwrap()
                .kept
        );
    }

    #[test]
    fn test_carries_on_note() {
        assert_eq!(
            carries_on_note("claude"),
            tr("claude keeps running.", "claude 会继续运行。")
        );
    }

    #[test]
    fn test_normalized() {
        assert_eq!(
            normalized(Path::new("/repos/solo/.git/worktrees/fix/../..")),
            PathBuf::from("/repos/solo/.git")
        );
    }

    #[gpui::test]
    async fn test_repository_root(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/home/user"),
            json!({
                ".git": {},
                "notes": { "today": {} },
                "repos": {
                    "solo": {
                        ".git": { "worktrees": { "fix": { "commondir": "../..\n" } } },
                        "crates": { "terminal": {} },
                    },
                    "tasks": {
                        "fix": {
                            ".git": format!("gitdir: {}\n", path!("/home/user/repos/solo/.git/worktrees/fix")),
                            "src": {},
                        },
                        "broken": { ".git": "gitdir: elsewhere" },
                    },
                },
            }),
        )
        .await;
        let home = Path::new(path!("/home/user"));
        let repository =
            async |directory: &str| repository_root(fs.as_ref(), Path::new(directory), home).await;

        assert_eq!(
            repository(path!("/home/user/repos/solo/crates/terminal")).await,
            Some(PathBuf::from(path!("/home/user/repos/solo")))
        );
        // A linked worktree counts as its main repository.
        assert_eq!(
            repository(path!("/home/user/repos/tasks/fix/src")).await,
            Some(PathBuf::from(path!("/home/user/repos/solo")))
        );
        // Or as itself, when its main repository can't be found.
        assert_eq!(
            repository(path!("/home/user/repos/tasks/broken")).await,
            Some(PathBuf::from(path!("/home/user/repos/tasks/broken")))
        );
        // The dotfiles repository at home doesn't count.
        assert_eq!(repository(path!("/home/user/notes/today")).await, None);
        assert_eq!(repository(path!("/home/user")).await, None);
    }

    /// A host no terminal uses opens in the tab of the project it runs in.
    #[gpui::test]
    async fn test_tab_for_directory(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/work"),
            json!({
                "TCFrameWork": { ".git": {} },
                "solo": { ".git": {}, "crates": {} },
                "Engine": { ".git": {}, "Source": { "Runtime": {} } },
                "loose": {},
            }),
        )
        .await;
        let tabs = vec![
            vec![PathBuf::from(path!("/work/TCFrameWork"))],
            vec![PathBuf::from(path!("/work/solo"))],
            vec![PathBuf::from(path!("/work/Engine/Source"))],
        ];
        let tab = async |directory: &str| {
            tab_for_directory(fs.as_ref(), Path::new(directory), &tabs).await
        };
        assert_eq!(tab(path!("/work/solo/crates")).await, Some(1));
        assert_eq!(tab(path!("/work/Engine/Source/Runtime")).await, Some(2));
        // In the repository of a tab's folder, outside it.
        assert_eq!(tab(path!("/work/Engine")).await, Some(2));
        // In no tab's project: the first window's current tab, as before.
        assert_eq!(tab(path!("/work/loose")).await, None);
    }

    // SOLO: a terminal moved to another tab joins the terminals there.
    mod move_to_tab {
        use super::*;
        use crate::persistence::{
            SerializedItems, SerializedPane, SerializedPaneGroup, SerializedTerminalPanel,
            deserialize_terminal_panel,
        };
        use gpui::WindowHandle;
        use pretty_assertions::assert_eq;
        use project::Project;
        use task::RevealStrategy;
        use workspace::{WorkspaceId, pane::Pane};

        fn init(cx: &mut TestAppContext) {
            cx.executor().allow_parking();
            cx.update(|cx| {
                let mut store = SettingsStore::test(cx);
                store.update_user_settings(cx, |settings| {
                    settings.terminal.get_or_insert_default().starts_open = Some(false);
                });
                cx.set_global(store);
                theme_settings::init(theme::LoadThemes::JustBase, cx);
                editor::init(cx);
                crate::init(cx);
            });
        }

        struct Tabs {
            window: WindowHandle<MultiWorkspace>,
            destination: Entity<Workspace>,
            source_panel: Entity<TerminalPanel>,
        }

        async fn tabs(cx: &mut TestAppContext) -> Tabs {
            // No folders: the terminals are real shells, which can't start in
            // a fake folder.
            let fs = FakeFs::new(cx.executor());
            let source_project = Project::test(fs.clone(), [], cx).await;
            let destination_project = Project::test(fs, [], cx).await;
            let window =
                cx.add_window(|window, cx| MultiWorkspace::test_new(source_project, window, cx));
            let source = window
                .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
                .unwrap();
            let destination = window
                .update(cx, |multi_workspace, window, cx| {
                    let destination =
                        multi_workspace.test_add_workspace(destination_project, window, cx);
                    multi_workspace.activate(source.clone(), None, window, cx);
                    destination
                })
                .unwrap();
            let source_panel = add_panel(&window, &source, false, cx);
            Tabs {
                window,
                destination,
                source_panel,
            }
        }

        fn add_panel(
            window: &WindowHandle<MultiWorkspace>,
            workspace: &Entity<Workspace>,
            restoring: bool,
            cx: &mut TestAppContext,
        ) -> Entity<TerminalPanel> {
            window
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        let panel = cx.new(|cx| {
                            let mut panel = TerminalPanel::new(workspace, window, cx);
                            panel.restoring = restoring;
                            panel
                        });
                        workspace.add_panel(panel.clone(), window, cx);
                        panel
                    })
                })
                .unwrap()
        }

        async fn add_terminal(
            window: &WindowHandle<MultiWorkspace>,
            panel: &Entity<TerminalPanel>,
            cx: &mut TestAppContext,
        ) -> Entity<TerminalView> {
            window
                .update(cx, |_, window, cx| {
                    panel.update(cx, |panel, cx| {
                        panel.add_terminal_shell(false, None, RevealStrategy::Never, window, cx)
                    })
                })
                .unwrap()
                .await
                .unwrap();
            panel.read_with(cx, |panel, cx| {
                panel
                    .active_pane
                    .read(cx)
                    .active_item()
                    .and_then(|item| item.downcast::<TerminalView>())
                    .unwrap()
            })
        }

        /// Restores a terminal into `panel`, as when its tab opens.
        async fn restore(
            window: &WindowHandle<MultiWorkspace>,
            workspace: &Entity<Workspace>,
            panel: &Entity<TerminalPanel>,
            cx: &mut TestAppContext,
        ) {
            restore_saved(window, workspace, panel, WorkspaceId::default(), cx).await
        }

        /// Restores the saved terminal 12345 of `workspace_id` into `panel`.
        async fn restore_saved(
            window: &WindowHandle<MultiWorkspace>,
            workspace: &Entity<Workspace>,
            panel: &Entity<TerminalPanel>,
            workspace_id: WorkspaceId,
            cx: &mut TestAppContext,
        ) {
            let restored = window
                .update(cx, |_, window, cx| {
                    deserialize_terminal_panel(
                        workspace.downgrade(),
                        workspace.read(cx).project().clone(),
                        workspace_id,
                        SerializedTerminalPanel {
                            items: SerializedItems::WithSplits(SerializedPaneGroup::Pane(
                                SerializedPane {
                                    active: true,
                                    children: vec![12345],
                                    active_item: Some(12345),
                                    pinned_count: 0,
                                },
                            )),
                            active_item_id: None,
                        },
                        panel.downgrade(),
                        window,
                        cx,
                    )
                })
                .unwrap()
                .await
                .unwrap();
            assert_eq!(restored, 1);
            window
                .update(cx, |_, window, cx| {
                    panel.update(cx, |panel, cx| {
                        panel.finish_restoration(true, window, cx);
                    })
                })
                .unwrap();
        }

        fn move_it(
            tabs: &Tabs,
            view: &Entity<TerminalView>,
            activate: bool,
            cx: &mut TestAppContext,
        ) {
            let multi_workspace = tabs.window.root(cx).unwrap();
            let destination = Destination {
                key: None,
                paths: Vec::new(),
                workspace: Some(tabs.destination.clone()),
            };
            tabs.window
                .update(cx, |_, window, cx| {
                    move_terminal(
                        view.clone(),
                        multi_workspace,
                        destination,
                        activate,
                        window,
                        cx,
                    )
                })
                .unwrap();
        }

        fn settle(cx: &mut TestAppContext) {
            for _ in 0..5 {
                cx.executor().advance_clock(Duration::from_millis(200));
                cx.run_until_parked();
            }
        }

        fn panes(panel: &Entity<TerminalPanel>, cx: &TestAppContext) -> Vec<Entity<Pane>> {
            panel.read_with(cx, |panel, _| {
                panel.center.panes().into_iter().cloned().collect()
            })
        }

        fn holds(pane: &Entity<Pane>, view: &Entity<TerminalView>, cx: &TestAppContext) -> bool {
            pane.read_with(cx, |pane, _| pane.index_for_item(view).is_some())
        }

        /// One pane holding the restored terminal and `moved`, with no
        /// empty pane left over.
        fn assert_joined(
            panel: &Entity<TerminalPanel>,
            moved: &Entity<TerminalView>,
            cx: &TestAppContext,
        ) {
            let panes = panes(panel, cx);
            assert_eq!(
                panes.len(),
                1,
                "the moved terminal must not get a pane of its own"
            );
            assert_eq!(panes[0].read_with(cx, |pane, _| pane.items_len()), 2);
            assert!(holds(&panes[0], moved, cx));
            let active_pane = panel.read_with(cx, |panel, _| panel.active_pane.clone());
            assert_eq!(active_pane, panes[0]);
        }

        #[gpui::test]
        async fn test_moved_terminal_joins_restored_terminals(cx: &mut TestAppContext) {
            init(cx);
            let tabs = tabs(cx).await;
            let codex = add_terminal(&tabs.window, &tabs.source_panel, cx).await;
            let shell = add_terminal(&tabs.window, &tabs.source_panel, cx).await;
            let destination_panel = add_panel(&tabs.window, &tabs.destination, true, cx);
            restore(&tabs.window, &tabs.destination, &destination_panel, cx).await;
            cx.run_until_parked();

            move_it(&tabs, &codex, false, cx);
            settle(cx);

            assert_joined(&destination_panel, &codex, cx);
            let source_panes = panes(&tabs.source_panel, cx);
            assert_eq!(source_panes.len(), 1);
            assert!(!holds(&source_panes[0], &codex, cx));
            assert!(holds(&source_panes[0], &shell, cx));
            assert_eq!(
                codex.read_with(cx, |view, _| view.workspace.upgrade()),
                Some(tabs.destination.clone())
            );
        }

        #[gpui::test]
        async fn test_moved_terminal_waits_for_a_restoring_tab(cx: &mut TestAppContext) {
            init(cx);
            let tabs = tabs(cx).await;
            let codex = add_terminal(&tabs.window, &tabs.source_panel, cx).await;
            add_terminal(&tabs.window, &tabs.source_panel, cx).await;
            // Its panel is up but still restoring its terminals.
            let destination_panel = add_panel(&tabs.window, &tabs.destination, true, cx);

            move_it(&tabs, &codex, true, cx);
            settle(cx);
            assert!(
                panes(&destination_panel, cx)
                    .iter()
                    .all(|pane| !holds(pane, &codex, cx)),
                "the terminal waits for the restoration"
            );

            restore(&tabs.window, &tabs.destination, &destination_panel, cx).await;
            settle(cx);

            assert_joined(&destination_panel, &codex, cx);
            let active = tabs
                .window
                .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
                .unwrap();
            assert_eq!(active, tabs.destination);
        }

        #[gpui::test]
        async fn test_moved_terminal_waits_for_an_unloaded_tab(cx: &mut TestAppContext) {
            init(cx);
            let tabs = tabs(cx).await;
            let codex = add_terminal(&tabs.window, &tabs.source_panel, cx).await;
            add_terminal(&tabs.window, &tabs.source_panel, cx).await;

            // No terminal panel yet: the tab is still loading.
            move_it(&tabs, &codex, false, cx);
            settle(cx);
            let destination_panel = add_panel(&tabs.window, &tabs.destination, true, cx);
            settle(cx);
            assert!(
                panes(&destination_panel, cx)
                    .iter()
                    .all(|pane| !holds(pane, &codex, cx))
            );
            // Counted as on its way, so the panel starts no shell of its own.
            assert_eq!(
                destination_panel.read_with(cx, |panel, _| panel.pending_terminals_to_add),
                1
            );

            restore(&tabs.window, &tabs.destination, &destination_panel, cx).await;
            settle(cx);

            assert_joined(&destination_panel, &codex, cx);
            assert_eq!(
                destination_panel.read_with(cx, |panel, _| panel.pending_terminals_to_add),
                0
            );
        }

        /// A saved terminal already open in another tab of the window (put
        /// there before its own tab opened) moves to its tab when that
        /// restores it, rather than be dropped for a new shell.
        #[gpui::test]
        async fn test_restoring_a_terminal_open_in_another_tab_moves_it(
            cx: &mut TestAppContext,
        ) {
            init(cx);
            let tabs = tabs(cx).await;
            let agent = add_terminal(&tabs.window, &tabs.source_panel, cx).await;
            let shell = add_terminal(&tabs.window, &tabs.source_panel, cx).await;
            let pipe = format!(
                r"\\.\pipe\solo-terminal-test-moved-{}",
                std::process::id()
            );
            agent.update(cx, |view, _| view.saved_host = Some(pipe.clone()));
            let db = cx.update(|cx| crate::persistence::TerminalDb::global(cx));
            let workspace_id = db.test_workspace().await.unwrap();
            db.save_terminal_host(12345, workspace_id, Some(pipe.clone()))
                .await
                .unwrap();

            let destination_panel = add_panel(&tabs.window, &tabs.destination, true, cx);
            restore_saved(
                &tabs.window,
                &tabs.destination,
                &destination_panel,
                workspace_id,
                cx,
            )
            .await;
            settle(cx);

            let destination_panes = panes(&destination_panel, cx);
            assert_eq!(destination_panes.len(), 1);
            assert_eq!(
                destination_panes[0].read_with(cx, |pane, _| pane.items_len()),
                1,
                "no new shell next to it"
            );
            assert!(holds(&destination_panes[0], &agent, cx));
            assert_eq!(
                agent.read_with(cx, |view, _| view.workspace.upgrade()),
                Some(tabs.destination.clone())
            );
            let source_panes = panes(&tabs.source_panel, cx);
            assert!(source_panes.iter().all(|pane| !holds(pane, &agent, cx)));
            assert!(source_panes.iter().any(|pane| holds(pane, &shell, cx)));
            db.save_terminal_host(12345, workspace_id, None)
                .await
                .unwrap();
        }

        #[gpui::test]
        async fn test_moved_terminal_skips_an_empty_active_pane(cx: &mut TestAppContext) {
            init(cx);
            let tabs = tabs(cx).await;
            let codex = add_terminal(&tabs.window, &tabs.source_panel, cx).await;
            add_terminal(&tabs.window, &tabs.source_panel, cx).await;
            let destination_panel = add_panel(&tabs.window, &tabs.destination, false, cx);
            let shell = add_terminal(&tabs.window, &destination_panel, cx).await;
            // Its active pane is an empty one next to the one with its terminal.
            let filled = destination_panel.read_with(cx, |panel, _| panel.active_pane.clone());
            tabs.window
                .update(cx, |_, window, cx| {
                    let project = tabs.destination.read(cx).project().clone();
                    destination_panel.update(cx, |panel, cx| {
                        let empty = crate::terminal_panel::new_terminal_pane(
                            tabs.destination.downgrade(),
                            project,
                            false,
                            window,
                            cx,
                        );
                        panel
                            .center
                            .split(&filled, &empty, workspace::SplitDirection::Right, cx);
                        panel.active_pane = empty;
                    })
                })
                .unwrap();

            move_it(&tabs, &codex, false, cx);
            settle(cx);

            assert!(holds(&filled, &codex, cx));
            assert!(holds(&filled, &shell, cx));
        }
    }

    // SOLO: a terminal the user chose to keep in its tab, after Solo
    // restarts.
    mod keep_here {
        use super::*;
        use crate::{HeldForTest, HostForTest, persistence::TerminalDb};
        use db::sqlez::domain::Domain;
        use futures::channel::oneshot;
        use gpui::WindowHandle;
        use pretty_assertions::assert_eq;
        use task::RevealStrategy;
        use terminal::Terminal;
        use workspace::{AppState, OpenResult, WorkspaceDb};

        /// A computer with three projects and Solo's data.
        struct Computer {
            app_state: Arc<AppState>,
            /// The projects, on disk too: real shells start in them.
            root: tempfile::TempDir,
        }

        /// Solo running, with a tab of godot_engine and one of leanclr-godot.
        struct Solo {
            window: WindowHandle<MultiWorkspace>,
            /// The tab of godot_engine, and its terminal panel.
            workspace: Entity<Workspace>,
            panel: Entity<TerminalPanel>,
            /// The tab of leanclr-godot, and its terminal panel.
            other_workspace: Entity<Workspace>,
            other_panel: Entity<TerminalPanel>,
        }

        /// Solo starting, with a saved terminal of godot_engine's tab yet to
        /// be restored.
        struct Starting {
            tab: gpui::Task<anyhow::Result<OpenResult>>,
            panel: Entity<TerminalPanel>,
            restore: oneshot::Sender<()>,
        }

        /// The table of saved terminals up to Solo 2.5.11.
        struct OlderTerminalDb;

        impl Domain for OlderTerminalDb {
            const NAME: &str = TerminalDb::NAME;
            const MIGRATIONS: &[&str] = TerminalDb::MIGRATIONS.split_at(6).0;
        }

        fn pipe(name: &str) -> String {
            format!(
                r"\\.\pipe\solo-terminal-test-keep-{name}-{}",
                std::process::id()
            )
        }

        /// The shell of `terminal` shows its prompt in `directory`.
        fn prompt(terminal: &Entity<Terminal>, directory: &Path, cx: &mut TestAppContext) {
            let directory = directory.to_string_lossy().replace('\\', "/");
            let output = format!(
                "\x1b]7;file:///{}\x07\x1b]133;A\x07",
                directory.trim_start_matches('/')
            );
            terminal.update(cx, |terminal, cx| {
                terminal.write_raw_output(output.as_bytes(), cx)
            });
        }

        impl Computer {
            async fn new(cx: &mut TestAppContext) -> Self {
                cx.executor().allow_parking();
                let root = tempfile::tempdir().unwrap();
                for project in ["godot_engine", "leanclr-godot", "solo"] {
                    std::fs::create_dir(root.path().join(project)).unwrap();
                }
                let app_state = cx.update(|cx| {
                    cx.set_global(db::AppDatabase::test_new());
                    let mut store = SettingsStore::test(cx);
                    store.update_user_settings(cx, |settings| {
                        let terminal = settings.terminal.get_or_insert_default();
                        terminal.starts_open = Some(false);
                        // One that doesn't report its directory itself.
                        terminal.project.shell = Some(settings::Shell::Program(
                            if cfg!(windows) { "cmd.exe" } else { "/bin/sh" }.to_string(),
                        ));
                    });
                    cx.set_global(store);
                    let app_state = AppState::test(cx);
                    editor::init(cx);
                    app_state
                });
                // Not the first time Solo runs with workspace tabs.
                cx.update(|cx| KeyValueStore::global(cx))
                    .write_kvp(GROUPED_KEY.to_string(), "1".to_string())
                    .await
                    .unwrap();
                cx.update(crate::init);
                app_state
                    .fs
                    .as_fake()
                    .insert_tree(
                        root.path(),
                        json!({
                            "godot_engine": { ".git": {} },
                            "leanclr-godot": { ".git": {} },
                            "solo": { ".git": {} },
                        }),
                    )
                    .await;
                Self { app_state, root }
            }

            fn project(&self, name: &str) -> PathBuf {
                self.root.path().join(name)
            }

            /// What Solo up to 2.5.11 saved for the terminal host `pipe` when
            /// the user chose to keep its terminal out of `project`.
            async fn save_as_before(&self, pipe: &str, project: &str, cx: &mut TestAppContext) {
                let folder = comparable(&self.project(project));
                cx.update(|cx| KeyValueStore::global(cx))
                    .write_kvp(
                        format!("solo_terminal_kept_out_of:{pipe}"),
                        folder.to_string_lossy().into_owned(),
                    )
                    .await
                    .unwrap();
            }

            fn open_tab(
                &self,
                project: &str,
                window: Option<WindowHandle<MultiWorkspace>>,
                cx: &mut TestAppContext,
            ) -> gpui::Task<anyhow::Result<OpenResult>> {
                let mode = if window.is_some() {
                    OpenMode::Add
                } else {
                    OpenMode::Activate
                };
                cx.update(|cx| {
                    Workspace::new_local(
                        vec![self.project(project)],
                        self.app_state.clone(),
                        window,
                        None,
                        None,
                        mode,
                        cx,
                    )
                })
            }

            /// The hosts Solo up to 2.5.11 saved a choice for.
            fn hosts_saved_before(&self, cx: &mut TestAppContext) -> Vec<String> {
                cx.update(|cx| KeyValueStore::global(cx))
                    .select::<String>("SELECT key FROM kv_store ORDER BY key")
                    .unwrap()()
                .unwrap()
                .into_iter()
                .filter_map(|key| {
                    key.strip_prefix("solo_terminal_kept_out_of:")
                        .map(str::to_string)
                })
                .collect()
            }

            /// As Solo does a moment after it started, while the hosts
            /// `running` run.
            async fn forget_gone_hosts(&self, running: &[String], cx: &mut TestAppContext) {
                let (db, kvp) =
                    cx.update(|cx| (TerminalDb::global(cx), KeyValueStore::global(cx)));
                forget_gone_hosts(running.to_vec(), &db, &kvp)
                    .await
                    .unwrap();
            }

            /// Starts Solo, as [`Self::start_watching`] does.
            async fn start(&self, host: Option<&str>, cx: &mut TestAppContext) -> Solo {
                self.start_watching(host, &mut |_| {}, cx).await
            }

            /// Starts Solo, whose terminals run in terminal hosts named after
            /// `host` (or hold their consoles themselves), calling `watch` all the
            /// while it restores them.
            async fn start_watching(
                &self,
                host: Option<&str>,
                watch: &mut dyn FnMut(&mut TestAppContext),
                cx: &mut TestAppContext,
            ) -> Solo {
                cx.update(|cx| cx.set_global(HostForTest::new(host.map(str::to_string))));
                let tab = self.open_tab("godot_engine", None, cx).await.unwrap();
                let other = self
                    .open_tab("leanclr-godot", Some(tab.window), cx)
                    .await
                    .unwrap();
                let other_panel = load_panel(other.window, &other.workspace, cx).await;
                // Last, so that `watch` sees it restore its terminals.
                let panel = load_panel(tab.window, &tab.workspace, cx).await;
                let solo = Solo {
                    window: tab.window,
                    workspace: tab.workspace,
                    panel,
                    other_workspace: other.workspace,
                    other_panel,
                };
                solo.wait_until_restored(watch, cx);
                solo
            }

            /// Starts Solo up to where it has restored the terminals of
            /// godot_engine's tab except the saved one `held`.
            async fn start_all_but(
                &self,
                host: &str,
                held: ItemId,
                cx: &mut TestAppContext,
            ) -> Starting {
                let saved_before = self.saved_terminals(cx);
                assert!(saved_before.contains(&held));
                let (restore, restored) = oneshot::channel();
                cx.update(|cx| {
                    cx.set_global(HostForTest::new(Some(host.to_string())));
                    cx.default_global::<HeldForTest>().0.insert(held, restored);
                });
                let tab = self.open_tab("godot_engine", None, cx);
                let (window, workspace) = wait_for("no window opened", cx, |cx| {
                    let window = cx
                        .windows()
                        .into_iter()
                        .find_map(|window| window.downcast::<MultiWorkspace>())?;
                    let workspace = window
                        .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
                        .ok()?;
                    Some((window, workspace))
                });
                let panel = load_panel(window, &workspace, cx).await;
                wait_for("the other terminals weren't restored", cx, |cx| {
                    self.saved_terminals(cx)
                        .iter()
                        .any(|item_id| !saved_before.contains(item_id))
                        .then_some(())
                });
                // What Solo does after restoring them.
                for _ in 0..5 {
                    cx.executor().advance_clock(Duration::from_millis(200));
                    cx.run_until_parked();
                }
                Starting {
                    tab,
                    panel,
                    restore,
                }
            }

            /// The item ids of the saved terminals.
            fn saved_terminals(&self, cx: &mut TestAppContext) -> Vec<ItemId> {
                cx.update(|cx| TerminalDb::global(cx))
                    .select::<ItemId>("SELECT item_id FROM terminals ORDER BY item_id")
                    .unwrap()()
                .unwrap()
            }
        }

        impl Starting {
            /// Restores the terminal left, and the other tab.
            async fn finish(self, computer: &Computer, cx: &mut TestAppContext) -> Solo {
                self.restore.send(()).unwrap();
                let tab = self.tab.await.unwrap();
                let other = computer
                    .open_tab("leanclr-godot", Some(tab.window), cx)
                    .await
                    .unwrap();
                let other_panel = load_panel(other.window, &other.workspace, cx).await;
                let solo = Solo {
                    window: tab.window,
                    workspace: tab.workspace,
                    panel: self.panel,
                    other_workspace: other.workspace,
                    other_panel,
                };
                solo.wait_until_restored(&mut |_| {}, cx);
                solo
            }
        }

        /// Loads the terminal panel of a tab, as Solo does for a new one.
        async fn load_panel(
            window: WindowHandle<MultiWorkspace>,
            workspace: &Entity<Workspace>,
            cx: &mut TestAppContext,
        ) -> Entity<TerminalPanel> {
            window
                .update(cx, |_, window, cx| {
                    let workspace = workspace.downgrade();
                    window.spawn(cx, async move |cx| {
                        let panel = TerminalPanel::load(workspace.clone(), cx.clone()).await?;
                        workspace.update_in(cx, |workspace, window, cx| {
                            workspace.add_panel(panel.clone(), window, cx)
                        })?;
                        anyhow::Ok(panel)
                    })
                })
                .unwrap()
                .await
                .unwrap()
        }

        /// In real time: the shells start on their own.
        fn wait_for<T>(
            failure: &str,
            cx: &mut TestAppContext,
            mut get: impl FnMut(&mut TestAppContext) -> Option<T>,
        ) -> T {
            for _ in 0..200 {
                cx.run_until_parked();
                if let Some(result) = get(cx) {
                    return result;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!("{failure}");
        }

        impl Solo {
            /// Waits for the saved terminals, calling `watch` all the while.
            fn wait_until_restored(
                &self,
                watch: &mut dyn FnMut(&mut TestAppContext),
                cx: &mut TestAppContext,
            ) {
                for _ in 0..200 {
                    while cx.executor().tick() {
                        assert!(!self.shows_bar(cx), "offered while restoring");
                        watch(cx);
                    }
                    let restored = [&self.panel, &self.other_panel]
                        .into_iter()
                        .all(|panel| panel.read_with(cx, |panel, _| !panel.restoring));
                    if restored {
                        return;
                    }
                    // Real time: the shells start on their own.
                    std::thread::sleep(Duration::from_millis(50));
                }
                panic!("the terminals weren't restored");
            }

            async fn open_terminal(&self, directory: PathBuf, cx: &mut TestAppContext) {
                self.window
                    .update(cx, |_, window, cx| {
                        self.panel.update(cx, |panel, cx| {
                            panel.add_terminal_shell(
                                false,
                                Some(directory),
                                RevealStrategy::Never,
                                window,
                                cx,
                            )
                        })
                    })
                    .unwrap()
                    .await
                    .unwrap();
            }

            /// Opens a terminal among the editors of godot_engine's tab.
            async fn open_center_terminal(&self, directory: PathBuf, cx: &mut TestAppContext) {
                self.window
                    .update(cx, |_, window, cx| {
                        self.workspace.update(cx, |workspace, cx| {
                            TerminalPanel::add_center_terminal(
                                workspace,
                                window,
                                cx,
                                move |project, cx| {
                                    project.create_terminal_shell(Some(directory), cx)
                                },
                            )
                        })
                    })
                    .unwrap()
                    .await
                    .unwrap();
            }

            /// Opens a terminal named `title`, in the center or the terminal
            /// panel, which the user keeps there once it's in `directory`.
            async fn open_kept(
                &self,
                title: &str,
                in_center: bool,
                directory: &Path,
                cx: &mut TestAppContext,
            ) {
                let before = self.terminals(cx);
                if in_center {
                    self.open_center_terminal(directory.to_path_buf(), cx).await;
                } else {
                    self.open_terminal(directory.to_path_buf(), cx).await;
                }
                let view = self
                    .terminals(cx)
                    .into_iter()
                    .find(|view| !before.contains(view))
                    .expect("a new terminal");
                view.update(cx, |view, cx| {
                    view.set_custom_title(Some(title.to_string()), cx)
                });
                assert!(self.is_offered(title, directory, cx));
                view.update(cx, |view, cx| view.keep_here(cx));
                assert!(!self.is_offered(title, directory, cx));
            }

            /// The terminals of both tabs.
            fn terminals(&self, cx: &mut TestAppContext) -> Vec<Entity<TerminalView>> {
                cx.update(|cx| {
                    [&self.workspace, &self.other_workspace]
                        .into_iter()
                        .flat_map(|workspace| {
                            crate::command_blocks::terminal_views(workspace, cx)
                        })
                        .collect()
                })
            }

            /// Their names, which the user gave them.
            fn titles(&self, cx: &mut TestAppContext) -> Vec<Option<String>> {
                let mut titles: Vec<_> = self
                    .terminals(cx)
                    .iter()
                    .map(|view| view.read_with(cx, |view, _| view.custom_title.clone()))
                    .collect();
                titles.sort();
                titles
            }

            fn titled(&self, title: &str, cx: &mut TestAppContext) -> Entity<TerminalView> {
                self.terminals(cx)
                    .into_iter()
                    .find(|view| {
                        view.read_with(cx, |view, _| view.custom_title.as_deref() == Some(title))
                    })
                    .unwrap_or_else(|| panic!("no terminal named {title}"))
            }

            /// Whether Solo offers to move the terminal named `title` once
            /// its shell is in `directory`.
            fn is_offered(&self, title: &str, directory: &Path, cx: &mut TestAppContext) -> bool {
                let view = self.titled(title, cx);
                let terminal = view.read_with(cx, |view, _| view.terminal.clone());
                prompt(&terminal, directory, cx);
                self.bar_showed_within(Duration::from_secs(5), cx);
                view.update(cx, |view, cx| view.render_misplaced_bar(cx).is_some())
            }

            /// Moves the terminal named `title` to leanclr-godot's tab.
            fn move_to_the_other_tab(&self, title: &str, cx: &mut TestAppContext) {
                let view = self.titled(title, cx);
                let multi_workspace = self.window.root(cx).unwrap();
                let destination = Destination {
                    key: None,
                    paths: Vec::new(),
                    workspace: Some(self.other_workspace.clone()),
                };
                self.window
                    .update(cx, |_, window, cx| {
                        move_terminal(view, multi_workspace, destination, false, window, cx)
                    })
                    .unwrap();
                self.bar_showed_within(Duration::from_secs(1), cx);
            }

            fn is_in_the_other_tab(&self, title: &str, cx: &mut TestAppContext) -> bool {
                self.titled(title, cx)
                    .read_with(cx, |view, _| view.workspace.upgrade())
                    .is_some_and(|workspace| workspace == self.other_workspace)
            }

            fn terminal(&self, cx: &mut TestAppContext) -> Entity<TerminalView> {
                let [terminal] = self.terminals(cx).try_into().expect("one terminal");
                terminal
            }

            /// The terminals' shells show their prompt in `directory`.
            fn prompt(&self, directory: &Path, cx: &mut TestAppContext) {
                for view in self.terminals(cx) {
                    let terminal = view.read_with(cx, |view, _| view.terminal.clone());
                    prompt(&terminal, directory, cx);
                }
            }

            fn shows_bar(&self, cx: &mut TestAppContext) -> bool {
                self.terminals(cx).iter().any(|view| {
                    view.update(cx, |view, cx| view.render_misplaced_bar(cx).is_some())
                })
            }

            fn shows_mark(&self, cx: &mut TestAppContext) -> bool {
                self.terminals(cx).iter().any(|view| {
                    view.read_with(cx, |view, cx| view.render_misplaced_mark(cx).is_some())
                })
            }

            /// Lets `duration` pass; whether a terminal had the bar at any
            /// moment, even one too short to be drawn.
            fn bar_showed_within(&self, duration: Duration, cx: &mut TestAppContext) -> bool {
                let mut showed = false;
                let mut left = duration;
                loop {
                    while cx.executor().tick() {
                        showed |= self.shows_bar(cx);
                    }
                    if left.is_zero() {
                        return showed;
                    }
                    let step = left.min(Duration::from_millis(500));
                    cx.executor().advance_clock(step);
                    left -= step;
                }
            }

            /// The terminal's shell shows its prompt in `directory`, where
            /// Solo offers to move the terminal.
            fn assert_offered_in(&self, directory: &Path, cx: &mut TestAppContext) {
                self.prompt(directory, cx);
                self.bar_showed_within(Duration::from_secs(5), cx);
                assert!(self.shows_bar(cx), "it offers to move the terminal");
                assert!(self.shows_mark(cx), "its tab is marked");
            }

            /// The terminal's shell shows its prompt in `directory`, where
            /// the user chose to keep the terminal.
            fn assert_kept_in(&self, directory: &Path, cx: &mut TestAppContext) {
                self.prompt(directory, cx);
                let showed = self.bar_showed_within(Duration::from_secs(5), cx);
                assert!(!showed, "it offered to move a terminal kept here");
                assert!(!self.shows_mark(cx), "its tab is marked");
                let terminals = self.terminals(cx);
                assert!(!terminals.is_empty());
                for view in terminals {
                    // It was looked at, and is still known to be elsewhere.
                    let kept = view.read_with(cx, |view, _| {
                        view.grouping
                            .misplaced
                            .as_ref()
                            .map(|misplaced| misplaced.kept)
                    });
                    assert_eq!(kept, Some(true));
                }
            }

            /// The terminal's shell goes from where Solo offers to move the
            /// terminal back to `directory`, where the user chose to keep it.
            /// The bar goes once it's looked at there, and stays away.
            fn assert_kept_again_in(&self, directory: &Path, cx: &mut TestAppContext) {
                self.prompt(directory, cx);
                self.bar_showed_within(Duration::from_secs(5), cx);
                self.assert_kept_in(directory, cx);
            }

            fn keep_here(&self, cx: &mut TestAppContext) {
                assert!(self.shows_bar(cx));
                self.terminal(cx).update(cx, |view, cx| view.keep_here(cx));
                assert!(!self.shows_bar(cx));
            }

            /// Opens a terminal for the running host the terminals of this
            /// Solo run in, as `lone_hosts` does. Its shell is at its prompt
            /// in `directory` at once, while what was saved is being read.
            async fn open_for_host(&self, directory: &Path, cx: &mut TestAppContext) {
                let project = self
                    .workspace
                    .read_with(cx, |workspace, _| workspace.project().clone());
                let terminal = project
                    .update(cx, |project, cx| {
                        project.create_terminal_shell(Some(directory.to_path_buf()), cx)
                    })
                    .await
                    .unwrap();
                prompt(&terminal, directory, cx);
                cx.run_until_parked();
                self.window
                    .update(cx, |_, window, cx| {
                        let view = cx.new(|cx| {
                            TerminalView::new(
                                terminal.clone(),
                                self.workspace.downgrade(),
                                self.workspace.read(cx).database_id(),
                                project.downgrade(),
                                window,
                                cx,
                            )
                        });
                        let pane = self.panel.read(cx).active_pane.clone();
                        pane.update(cx, |pane, cx| {
                            pane.add_item(Box::new(view), false, false, None, window, cx)
                        });
                    })
                    .unwrap();
                terminal.update(cx, |_, cx| cx.emit(TerminalEvent::PromptStarted));
            }

            async fn quit(self, cx: &mut TestAppContext) {
                self.bar_showed_within(Duration::from_secs(2), cx);
                let saves = self
                    .window
                    .update(cx, |multi_workspace, window, cx| {
                        let workspaces: Vec<_> = multi_workspace.workspaces().cloned().collect();
                        workspaces
                            .into_iter()
                            .map(|workspace| {
                                workspace.update(cx, |workspace, cx| {
                                    workspace.flush_serialization(window, cx)
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap();
                futures::future::join_all(saves).await;
                self.window
                    .update(cx, |_, window, _| window.remove_window())
                    .unwrap();
                drop(self);
                cx.run_until_parked();
            }
        }

        /// Shut down, restarted or ended when Solo quit, a terminal's host is
        /// another one each time.
        #[gpui::test]
        async fn test_kept_here_when_the_host_changes(cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let leanclr = computer.project("leanclr-godot");
            let solo = computer.start(Some(&pipe("changes-1")), cx).await;
            solo.open_terminal(leanclr.clone(), cx).await;
            solo.assert_offered_in(&leanclr, cx);
            solo.keep_here(cx);
            solo.assert_kept_in(&leanclr, cx);
            solo.quit(cx).await;

            for host in ["changes-2", "changes-3", "changes-4"] {
                let solo = computer.start(Some(&pipe(host)), cx).await;
                solo.assert_kept_in(&leanclr, cx);
                solo.quit(cx).await;
            }
            assert!(computer.hosts_saved_before(cx).is_empty());
        }

        /// A terminal whose host couldn't start holds its console itself.
        #[gpui::test]
        async fn test_kept_here_without_a_host(cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let leanclr = computer.project("leanclr-godot");
            let solo = computer.start(None, cx).await;
            solo.open_terminal(leanclr.clone(), cx).await;
            solo.assert_offered_in(&leanclr, cx);
            solo.keep_here(cx);
            solo.quit(cx).await;

            for host in [None, Some(pipe("without-1")), None] {
                let solo = computer.start(host.as_deref(), cx).await;
                solo.assert_kept_in(&leanclr, cx);
                solo.quit(cx).await;
            }
        }

        #[gpui::test]
        async fn test_kept_here_when_only_solo_restarts(cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let leanclr = computer.project("leanclr-godot");
            let host = pipe("same");
            let solo = computer.start(Some(&host), cx).await;
            solo.open_terminal(leanclr.clone(), cx).await;
            solo.assert_offered_in(&leanclr, cx);
            solo.keep_here(cx);
            solo.quit(cx).await;

            for _ in 0..2 {
                let solo = computer.start(Some(&host), cx).await;
                solo.assert_kept_in(&leanclr, cx);
                solo.quit(cx).await;
            }
        }

        /// The user chose in Solo 2.5.11 or earlier, and the host ended
        /// before the first start after the update.
        #[gpui::test]
        async fn test_kept_here_by_an_older_solo(cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let leanclr = computer.project("leanclr-godot");
            let solo = computer.start(Some(&pipe("older-1")), cx).await;
            solo.open_terminal(leanclr.clone(), cx).await;
            solo.assert_offered_in(&leanclr, cx);
            computer
                .save_as_before(&pipe("older-1"), "leanclr-godot", cx)
                .await;
            solo.quit(cx).await;
            // Not in a tab opened yet: what was saved waits for it.
            computer.forget_gone_hosts(&[], cx).await;
            assert_eq!(computer.hosts_saved_before(cx), [pipe("older-1")]);

            for host in ["older-2", "older-3", "older-4"] {
                let solo = computer.start(Some(&pipe(host)), cx).await;
                solo.assert_kept_in(&leanclr, cx);
                computer.forget_gone_hosts(&[pipe(host)], cx).await;
                assert!(computer.hosts_saved_before(cx).is_empty());
                solo.quit(cx).await;
            }
        }

        #[gpui::test]
        async fn test_kept_here_is_offered_another_project(cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let leanclr = computer.project("leanclr-godot");
            let other = computer.project("solo");
            let host = pipe("another");
            let solo = computer.start(Some(&host), cx).await;
            solo.open_terminal(leanclr.clone(), cx).await;
            solo.assert_offered_in(&leanclr, cx);
            solo.keep_here(cx);
            solo.assert_offered_in(&other, cx);
            solo.assert_kept_again_in(&leanclr, cx);
            solo.quit(cx).await;

            let solo = computer.start(Some(&host), cx).await;
            solo.assert_kept_in(&leanclr, cx);
            solo.assert_offered_in(&other, cx);
            solo.quit(cx).await;
        }

        #[gpui::test]
        async fn test_a_closed_bar_shows_again_after_a_restart(cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let leanclr = computer.project("leanclr-godot");
            let solo = computer.start(Some(&pipe("closed-1")), cx).await;
            solo.open_terminal(leanclr.clone(), cx).await;
            solo.assert_offered_in(&leanclr, cx);
            solo.terminal(cx)
                .update(cx, |view, cx| view.close_misplaced_bar(cx));
            assert!(!solo.bar_showed_within(Duration::from_secs(5), cx));
            solo.quit(cx).await;

            let solo = computer.start(Some(&pipe("closed-2")), cx).await;
            solo.assert_offered_in(&leanclr, cx);
            solo.quit(cx).await;
        }

        /// A terminal opened for a host an earlier Solo left running shows
        /// its prompt before what was saved for it is read.
        #[gpui::test]
        async fn test_nothing_is_offered_before_the_choice_is_read(cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let leanclr = computer.project("leanclr-godot");
            let host = pipe("read");
            computer.save_as_before(&host, "leanclr-godot", cx).await;
            let solo = computer.start(Some(&host), cx).await;
            solo.open_for_host(&leanclr, cx).await;
            solo.assert_kept_in(&leanclr, cx);
            solo.quit(cx).await;
        }

        /// A host left running whose saved terminal is in a workspace that
        /// isn't a tab opens in another tab, and stays kept.
        #[gpui::test]
        async fn test_kept_here_when_opened_for_its_host(cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let leanclr = computer.project("leanclr-godot");
            let host = pipe("lone-1");
            let db = cx.update(|cx| TerminalDb::global(cx));
            let not_a_tab = db.test_workspace().await.unwrap();
            db.save_terminal_host(12345, not_a_tab, Some(host.clone()))
                .await
                .unwrap();
            let folder = comparable(&leanclr).to_string_lossy().into_owned();
            db.save_kept_out_of(12345, not_a_tab, Some(folder))
                .await
                .unwrap();
            let solo = computer.start(Some(&host), cx).await;
            solo.open_for_host(&leanclr, cx).await;
            solo.assert_kept_in(&leanclr, cx);
            solo.quit(cx).await;

            let solo = computer.start(Some(&pipe("lone-2")), cx).await;
            solo.assert_kept_in(&leanclr, cx);
            solo.quit(cx).await;
        }

        /// Terminals both in the center of a tab and in its terminal panel:
        /// they're saved in one table, and each side is restored on its own.
        async fn keep_on_both_sides(panel_first: bool, cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let leanclr = computer.project("leanclr-godot");
            // Not those of the other test: a host is restored once per process.
            let host = |ix: usize| {
                let first = if panel_first { "panel" } else { "center" };
                pipe(&format!("{first}-first-{ix}"))
            };
            let mut solo = computer.start(Some(&host(1)), cx).await;
            solo.open_kept("panel", false, &leanclr, cx).await;
            solo.open_kept("center", true, &leanclr, cx).await;
            for ix in 2..=4 {
                let center = solo.titled("center", cx).entity_id().as_u64();
                solo.quit(cx).await;
                solo = if panel_first {
                    computer
                        .start_all_but(&host(ix), center, cx)
                        .await
                        .finish(&computer, cx)
                        .await
                } else {
                    computer.start(Some(&host(ix)), cx).await
                };
                assert_eq!(solo.terminals(cx).len(), 2);
                solo.assert_kept_in(&leanclr, cx);
                assert_eq!(
                    solo.titles(cx),
                    [Some("center".to_string()), Some("panel".to_string())]
                );
                // Only they are saved now, not what they were restored from.
                let mut open: Vec<_> = solo
                    .terminals(cx)
                    .iter()
                    .map(|view| view.entity_id().as_u64())
                    .collect();
                open.sort();
                assert_eq!(computer.saved_terminals(cx), open);
            }
            solo.quit(cx).await;
        }

        #[gpui::test]
        async fn test_kept_here_on_both_sides_center_first(cx: &mut TestAppContext) {
            keep_on_both_sides(false, cx).await;
        }

        #[gpui::test]
        async fn test_kept_here_on_both_sides_panel_first(cx: &mut TestAppContext) {
            keep_on_both_sides(true, cx).await;
        }

        /// Item ids are used again after a restart: a restored terminal may
        /// be saved over one that isn't restored yet.
        #[gpui::test]
        async fn test_kept_here_with_the_item_id_of_another_terminal(cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let leanclr = computer.project("leanclr-godot");
            let other = computer.project("solo");
            let solo = computer.start(Some(&pipe("ids-1")), cx).await;
            solo.open_kept("first", false, &leanclr, cx).await;
            solo.open_kept("second", false, &other, cx).await;
            let second = solo.titled("second", cx).entity_id().as_u64();
            let workspace_id = solo
                .workspace
                .read_with(cx, |workspace, _| workspace.database_id())
                .unwrap();
            solo.quit(cx).await;

            let starting = computer.start_all_but(&pipe("ids-2"), second, cx).await;
            // As if the first had got the item id of the second.
            let folder = comparable(&leanclr).to_string_lossy().into_owned();
            cx.update(|cx| TerminalDb::global(cx))
                .add_kept_out_of(second, workspace_id, folder)
                .await
                .unwrap();
            let solo = starting.finish(&computer, cx).await;
            assert!(!solo.is_offered("first", &leanclr, cx));
            assert!(!solo.is_offered("second", &other, cx));
            assert!(solo.is_offered("first", &other, cx));
            assert!(
                solo.is_offered("second", &leanclr, cx),
                "it was kept out of another terminal's folder"
            );
            solo.quit(cx).await;
        }

        #[gpui::test]
        async fn test_kept_here_after_it_moved_to_another_tab(cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let other = computer.project("solo");
            let solo = computer.start(Some(&pipe("moved-1")), cx).await;
            // A tab left without any gets a new terminal at the next start.
            solo.open_kept("stays", false, &other, cx).await;
            solo.open_kept("moved", false, &other, cx).await;
            solo.move_to_the_other_tab("moved", cx);
            assert!(solo.is_in_the_other_tab("moved", cx));
            solo.assert_kept_in(&other, cx);
            solo.quit(cx).await;

            for host in ["moved-2", "moved-3"] {
                let solo = computer.start(Some(&pipe(host)), cx).await;
                assert_eq!(
                    solo.titles(cx),
                    [Some("moved".to_string()), Some("stays".to_string())]
                );
                assert!(solo.is_in_the_other_tab("moved", cx));
                assert!(!solo.is_in_the_other_tab("stays", cx));
                solo.assert_kept_in(&other, cx);
                solo.quit(cx).await;
            }
        }

        /// Solo may crash at any moment while it restores its terminals.
        #[gpui::test]
        async fn test_the_choice_is_saved_all_the_while(cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let leanclr = computer.project("leanclr-godot");
            let solo = computer.start(Some(&pipe("crash-1")), cx).await;
            solo.open_terminal(leanclr.clone(), cx).await;
            solo.assert_offered_in(&leanclr, cx);
            solo.keep_here(cx);
            solo.quit(cx).await;

            let db = cx.update(|cx| TerminalDb::global(cx));
            let saved_with = |db: &TerminalDb| {
                db.select::<u64>("SELECT item_id FROM terminals WHERE kept_out_of IS NOT NULL")
                    .unwrap()()
                .unwrap()
            };
            let before = saved_with(&db);
            assert_eq!(before.len(), 1);
            let solo = computer
                .start_watching(
                    Some(&pipe("crash-2")),
                    &mut |_| assert!(!saved_with(&db).is_empty(), "saved nowhere"),
                    cx,
                )
                .await;
            // With the restored terminal alone now.
            let restored = solo.terminal(cx).entity_id().as_u64();
            assert_eq!(saved_with(&db), [restored]);
            solo.quit(cx).await;
        }

        #[gpui::test]
        async fn test_forgetting_gone_hosts(cx: &mut TestAppContext) {
            let computer = Computer::new(cx).await;
            let hosts = ["gone", "not-open", "running"].map(pipe);
            let [gone, not_open, running] = hosts.clone();
            for host in &hosts {
                computer.save_as_before(host, "leanclr-godot", cx).await;
            }
            // The terminal of a tab not opened for long.
            let db = cx.update(|cx| TerminalDb::global(cx));
            let workspace_id = db.test_workspace().await.unwrap();
            db.save_terminal_host(12345, workspace_id, Some(not_open.clone()))
                .await
                .unwrap();
            computer
                .forget_gone_hosts(std::slice::from_ref(&running), cx)
                .await;
            assert_eq!(
                computer.hosts_saved_before(cx),
                [not_open.clone(), running.clone()]
            );
            assert!(!computer.hosts_saved_before(cx).contains(&gone));

            // Nothing is deleted when the saved terminals can't be read.
            db.write(|connection| connection.exec("DROP TABLE terminals").unwrap()())
                .await
                .unwrap();
            let kvp = cx.update(|cx| KeyValueStore::global(cx));
            assert!(forget_gone_hosts(Vec::new(), &db, &kvp).await.is_err());
            assert_eq!(computer.hosts_saved_before(cx), [not_open, running]);
        }

        /// The first start of this Solo after 2.5.11.
        #[gpui::test]
        async fn test_upgrading_the_saved_terminals_of_an_older_solo() {
            let name = "test_upgrading_the_saved_terminals_of_an_older_solo";
            let older = db::open_test_db::<(WorkspaceDb, OlderTerminalDb)>(name).await;
            let workspace_id = older
                .write(|connection| {
                    connection.select_row::<WorkspaceId>(
                        "INSERT INTO workspaces DEFAULT VALUES RETURNING workspace_id",
                    )?()
                })
                .await
                .unwrap()
                .unwrap();
            older
                .write(move |connection| {
                    connection.exec_bound::<(ItemId, WorkspaceId, &str, &str)>(
                        "INSERT INTO terminals (item_id, workspace_id, custom_title, terminal_host)
                        VALUES (?, ?, ?, ?)",
                    )?((7, workspace_id, "build", "host"))
                })
                .await
                .unwrap();
            assert!(older.exec("SELECT kept_out_of FROM terminals").is_err());

            let db = TerminalDb::open_test_db_with_workspaces(name).await;
            let title = db.get_custom_title(7, workspace_id).unwrap();
            assert_eq!(title.as_deref(), Some("build"));
            let host = db.get_terminal_host(7, workspace_id).unwrap();
            assert_eq!(host.as_deref(), Some("host"));
            assert_eq!(db.get_kept_out_of(7, workspace_id).unwrap(), None);
            db.save_kept_out_of(7, workspace_id, Some("/work/solo".to_string()))
                .await
                .unwrap();
            let kept_out_of = db.get_kept_out_of(7, workspace_id).unwrap();
            assert_eq!(kept_out_of.as_deref(), Some("/work/solo"));

            // Going back to it: it opens the table too.
            let older = db::open_test_db::<(WorkspaceDb, OlderTerminalDb)>(name).await;
            let titles = older
                .select::<String>("SELECT custom_title FROM terminals")
                .unwrap()()
            .unwrap();
            assert_eq!(titles, ["build"]);
        }

        /// A restored terminal may get the item id of one not restored yet.
        #[gpui::test]
        async fn test_adding_to_the_folders_of_another_terminal() {
            let db = TerminalDb::open_test_db_with_workspaces(
                "test_adding_to_the_folders_of_another_terminal",
            )
            .await;
            let workspace_id = db.test_workspace().await.unwrap();
            db.save_kept_out_of(7, workspace_id, Some("/work/solo".to_string()))
                .await
                .unwrap();
            db.add_kept_out_of(7, workspace_id, "/work/godot".to_string())
                .await
                .unwrap();
            db.add_kept_out_of(8, workspace_id, "/work/godot".to_string())
                .await
                .unwrap();
            let saved = |item_id| db.get_kept_out_of(item_id, workspace_id).unwrap();
            assert_eq!(saved(7).as_deref(), Some("/work/solo\n/work/godot"));
            assert_eq!(saved(8).as_deref(), Some("/work/godot"));
            db.save_kept_out_of(7, workspace_id, None).await.unwrap();
            assert_eq!(saved(7), None);
        }
    }
}
