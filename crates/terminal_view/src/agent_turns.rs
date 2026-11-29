//! SOLO: what an AI agent in a terminal changed, turn by turn.
//!
//! When an agent starts a turn (its hooks report a prompt, or else its screen
//! shows it at work), its working directory is snapshotted (see
//! [`snapshot`]); when the turn ends, it's snapshotted again and the files
//! that changed are recorded. What the agent changed is pending until the
//! user accepts it: each file is compared with what the user last accepted
//! of it (see [`pending`]). The terminal's tab offers to review the pending
//! changes (see [`review`]), where hunks can be kept or rejected, commented
//! on for the agent, or the work tree rolled back to before any recorded
//! turn. Agents whose status is only guessed from their output have no
//! turns.
//!
//! A directory that can't be snapshotted (not a repository and too big, say)
//! still gets a list of the files that changed during the turn, from the
//! project's file events, without diffs or roll back.

mod diagnostics;
mod originals;
mod pending;
mod review;
mod snapshot;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use collections::{HashMap, HashSet};
use anyhow::Context as _;
use futures::FutureExt as _;
use futures::channel::oneshot;
use futures::future::{BoxFuture, Shared};
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EntityId, Global, Subscription, Task,
    WeakEntity, Window, actions,
};
use project::{PathChange, UpdatedEntriesSet, Worktree};
use ui::{ContextMenu, PopoverMenu, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{Workspace, item::ItemEvent};

use crate::{
    AgentTurnEvent, TerminalView, agent_status::AgentEditedFile, terminal_panel::TerminalPanel,
};
use diagnostics::{DiagnosticsBefore, TurnDiagnostics};
use pending::{PendingFile, RecordedTurn, Rejection, ReviewComment, UnrecordedFile, Unsent};
pub(crate) use review::AgentTurnReview;
use snapshot::{
    ChangedFile, FileChange, LargeFile, RollbackTurns, SnapshotStore, SnapshotUnavailable, TreeId,
    changed_large_files,
};

actions!(
    terminal,
    [
        /// Shows what the AI agent in the terminal changed in its last turn,
        /// to keep or reject each change, comment on it, or roll back turns.
        ReviewAgentTurn,
    ]
);

/// Turns remembered per terminal.
const MAX_TURNS: usize = 20;

/// SOLO: Files listed by name (nothing was kept of them from before they
/// changed) at most, per folder.
const MAX_UNRECORDED: usize = 500;
/// SOLO: And in the history that rollbacks go by.
const MAX_UNRECORDED_HISTORY: usize = 5_000;
/// Files noted per turn that can't be snapshotted; more are only counted as
/// "more".
const MAX_WATCHED_FILES: usize = 10_000;
/// How long changes are still noted after a turn without a snapshot ends:
/// the project hears of a file's change a moment after it's written.
const WATCH_AFTER_TURN: Duration = Duration::from_secs(1);
/// Files listed in the menu of a turn without a snapshot.
const MAX_LISTED_FILES: usize = 50;
/// SOLO: How long a Codex turn's end waits for the log events Codex sent
/// last: it sends them every 200 ms in Solo's terminals
/// (`OTEL_BLRP_SCHEDULE_DELAY`), every second by default.
const CODEX_EDITS_WAIT: Duration = Duration::from_millis(1200);
/// SOLO: How long after that a Codex turn's patches that come late still
/// count, and how often they're looked for.
const CODEX_LATE_EDITS: Duration = Duration::from_secs(30);
const CODEX_LATE_EDITS_INTERVAL: Duration = Duration::from_secs(1);
/// SOLO: Slack around a turn's start and end for Codex's patches, whose
/// times are Codex's and the turn's Solo's (on the same clock, but the hooks
/// that start and end the turn take a moment).
const CODEX_EDITS_SLACK_MS: i64 = 2_000;
/// SOLO: How long after a pending file changes on disk its changes are
/// checked again (G59).
const PENDING_REFRESH_DELAY: Duration = Duration::from_millis(500);
/// SOLO: How long pending changes wait to be recorded, for more to come.
const SAVE_DELAY: Duration = Duration::from_millis(200);
/// SOLO: How long a failed record of pending changes waits to be tried
/// again.
const SAVE_RETRY_DELAY: Duration = Duration::from_secs(30);
/// SOLO: How long after its view goes a terminal's pending changes are
/// forgotten, unless a view of it comes back (it moved) (G59).
const FORGET_CLOSED_TERMINAL_DELAY: Duration = Duration::from_secs(3);

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|view: &mut TerminalView, _, cx: &mut Context<TerminalView>| {
        // SOLO: its pending changes, kept across restarts and moves; gone
        // with it when it's closed (G59).
        let key = terminal_key(view, cx);
        let project = view.project.clone();
        let terminal_view = cx.entity();
        AgentTurns::global(cx).update(cx, |turns, cx| {
            turns.register_terminal(terminal_view, key, project, cx)
        });
        let terminal_id = cx.entity_id();
        cx.on_release(move |_, cx| {
            if let Some(turns) = AgentTurns::try_global(cx).cloned() {
                // Not as it's being released: from the next effect.
                cx.defer(move |cx| {
                    turns.update(cx, |turns, cx| turns.terminal_released(terminal_id, cx))
                });
            }
        })
        .detach();
        cx.subscribe_self(|view: &mut TerminalView, event: &AgentTurnEvent, cx| {
            let terminal_view = cx.entity();
            match event {
                AgentTurnEvent::Started => {
                    let directory = view.agent_working_directory(cx);
                    let prompt_source = view
                        .agent_status()
                        .is_some_and(|(name, _)| name == "claude")
                        .then(|| directory.clone())
                        .flatten();
                    // What the language servers said before the turn.
                    let project = view.project.clone();
                    let diagnostics_before = project
                        .upgrade()
                        .map(|project| diagnostics::capture_before(&project, cx))
                        .unwrap_or_default();
                    AgentTurns::global(cx).update(cx, |turns, cx| {
                        turns.start_turn(
                            terminal_view,
                            directory,
                            prompt_source,
                            project,
                            diagnostics_before,
                            cx,
                        )
                    });
                    // Here, as the view is being updated already.
                    cx.emit(ItemEvent::UpdateTab);
                }
                AgentTurnEvent::Ended => {
                    // SOLO: whose telemetry says which files its patches edited.
                    let codex_session = view.reported_codex_session();
                    AgentTurns::global(cx).update(cx, |turns, cx| {
                        turns.end_turn(terminal_view, codex_session, cx)
                    });
                }
            }
        })
        .detach();
        // SOLO: the files the agent says it edited (R3 M5).
        cx.subscribe_self(|_: &mut TerminalView, event: &AgentEditedFile, cx| {
            let terminal_id = cx.entity_id();
            let path = event.0.clone();
            AgentTurns::global(cx)
                .update(cx, |turns, cx| turns.file_edited(terminal_id, path, cx));
        })
        .detach();
    })
    .detach();

    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(review_agent_turn);
    })
    .detach();
}

/// A turn of an agent and what it changed.
#[derive(Clone)]
pub(crate) struct AgentTurn {
    /// Counts the terminal's turns from 1.
    pub number: usize,
    pub started_at: time::OffsetDateTime,
    /// Where the agent worked.
    pub directory: PathBuf,
    /// What the user asked for, when the agent's transcript says.
    pub prompt: Option<String>,
    pub store: Arc<SnapshotStore>,
    pub before: TreeId,
    /// SOLO: The large untracked files the first snapshot left out (G51).
    pub before_large: Arc<Vec<LargeFile>>,
    /// The work tree when the turn ended, to tell the agent's changes from
    /// ones made since.
    pub after: TreeId,
    pub changed: Vec<ChangedFile>,
    /// SOLO: Whether `changed` are the files the agent's hooks said it
    /// edited. If not (it doesn't report them), they're everything that
    /// changed in the work tree during the turn, some maybe by the user or
    /// another agent (R3 M5).
    pub attributed: bool,
    /// SOLO: When `attributed`, the other files that changed in the work
    /// tree during the turn: by the agent's commands, the user or another
    /// agent. Rejecting the turn leaves them alone.
    pub others: Vec<ChangedFile>,
    /// SOLO: Files the agent edited before the turn's first snapshot was
    /// taken: what it changed in them may show only in part.
    pub edited_before_snapshot: Vec<PathBuf>,
    /// What the turn did to the language servers' diagnostics.
    pub diagnostics: TurnDiagnostics,
    /// SOLO: Large untracked files that changed during the turn, which no
    /// snapshot has: the review can't show them, nor a rollback restore
    /// them (G51).
    pub large_files: Vec<String>,
    /// SOLO: In a folder too big to snapshot: the files the agent created in
    /// the turn (nothing was there before). Rolling back deletes these, and
    /// only these, of the files it didn't record.
    pub created: Vec<String>,
    /// SOLO: Whether the turn was recorded file by file (its snapshots hold
    /// only the files the agent edited) or snapshotted as a whole. A folder
    /// can be either from one turn to the next.
    pub recorded: bool,
}

/// A finished turn whose directory couldn't be snapshotted: only which files
/// the project saw change during it.
pub(crate) struct UnsnapshottedTurn {
    pub number: usize,
    pub directory: PathBuf,
    /// Why there's no snapshot, so no diff or roll back.
    pub reason: SharedString,
    /// Absolute paths, sorted.
    pub changed: Vec<(PathBuf, FileChange)>,
    /// Whether more files changed than were noted.
    pub more: bool,
}

struct StartedTurn {
    store: Arc<SnapshotStore>,
    before: TreeId,
    before_large: Arc<Vec<LargeFile>>,
    /// SOLO: The files the agent created in the turn (see
    /// [`AgentTurn::created`]).
    created: Vec<String>,
    /// SOLO: Whether the turn is recorded file by file, whatever the store is
    /// set to by the time it ends.
    recorded: bool,
    /// The files its end snapshots, when it's recorded file by file: what
    /// recording the turn's edits registered, not what the terminal has
    /// registered by the time the snapshot is taken (the next turn may have
    /// started).
    paths: Vec<String>,
    /// The hook's notes this turn's recording read: marked read once the
    /// turn's pending changes are recorded, not before (the snapshot after
    /// them can still fail).
    taken: Vec<originals::Original>,
}

/// A turn's snapshot, or why there's none.
type TurnSnapshot = Result<Arc<StartedTurn>, SharedString>;

struct PendingTurn {
    number: usize,
    started_at: time::OffsetDateTime,
    directory: PathBuf,
    prompt_source: Option<PathBuf>,
    project: WeakEntity<project::Project>,
    diagnostics_before: DiagnosticsBefore,
    snapshot: Shared<BoxFuture<'static, TurnSnapshot>>,
    /// SOLO: The files the agent's hooks said it edited during the turn.
    edited: Vec<PathBuf>,
    /// SOLO: Those it said it edited before the first snapshot was taken.
    edited_before_snapshot: Vec<PathBuf>,
}

/// The files in a turn's directory the project saw change since the turn
/// started, kept for when there's no snapshot.
struct TurnWatch {
    number: usize,
    directory: PathBuf,
    changes: WatchedChanges,
    _subscription: Subscription,
}

#[derive(Default)]
struct WatchedChanges {
    /// By absolute path. Removed directories are here too until the turn's
    /// end, as their entries are gone and they can't be told from files.
    files: BTreeMap<PathBuf, FileChange>,
    more: bool,
}

#[derive(Default)]
struct TerminalTurns {
    turns_started: usize,
    /// Finished turns that changed files, oldest first.
    turns: VecDeque<AgentTurn>,
    /// The last finished turn that couldn't be snapshotted.
    unsnapshotted: Option<Arc<UnsnapshottedTurn>>,
    pending: Option<PendingTurn>,
    /// Turns whose changes are being noted.
    watches: Vec<TurnWatch>,
    /// Whether the last finished turn changed files, so its tab offers them.
    offer_last_turn: bool,
    /// Stores by directory, which keep their index between snapshots.
    stores: HashMap<PathBuf, Arc<SnapshotStore>>,
    /// SOLO: Whether the agent reports the files it edits, so its turns
    /// are only those (R3 M5).
    reports_edits: bool,
    _end_task: Option<Task<()>>,
    /// SOLO: What the agent changed that the user hasn't accepted, in each
    /// folder it worked in (G59).
    changes: Vec<PendingChanges>,
    /// SOLO: The turns whose ends are being recorded, one after another:
    /// the files they changed stay locked until their changes are pending.
    ending: Vec<ActiveTurn>,
    /// SOLO: The terminal's id (`SOLO_TERMINAL_ID`), which its pending
    /// changes are recorded by.
    key: Option<String>,
    project: Option<WeakEntity<project::Project>>,
    /// SOLO: How many of the terminal's review pages are open: earlier
    /// turns' changes aren't accepted then.
    reviews_open: usize,
    /// SOLO: When the last turn whose pending changes landed ended (or the
    /// first turn started, before one has): the hook's notes before it are
    /// taken, and the notes of a turn that didn't land stay for the next.
    /// Kept per folder, for this run only: a turn that failed leaves its
    /// notes for the next turn of the same run, not after a restart.
    landed_ms: HashMap<PathBuf, u64>,
    /// SOLO: Resolves when the end of the last turn ended is done, one way or
    /// the other: in a folder recorded file by file the next turn's start
    /// waits for it, so it starts from what that turn left.
    end_signal: Option<Shared<oneshot::Receiver<()>>>,
    /// SOLO: Whether earlier turns' changes are to be accepted once the
    /// review closes.
    auto_keep_due: bool,
    save_task: Option<Task<()>>,
    refresh_task: Option<Task<()>>,
    _watch_files: Option<Subscription>,
    view: Option<WeakEntity<TerminalView>>,
    /// SOLO: The files the review changed while a turn was under way, by
    /// store: the turn's end mustn't take that for the agent undoing it.
    reviewed_during_turn: Vec<(PathBuf, String, PendingFile)>,
    /// SOLO: Whether its pending changes came from the view it moved from,
    /// newer than its record.
    handed_over: bool,
    /// SOLO: Whether the originals the agent hook kept before this run of
    /// Solo were removed: they're from turns that never ended.
    originals_swept: bool,
}

/// SOLO: A terminal's pending changes: for each file its agent changed,
/// what the user last accepted of it (G59).
#[derive(Clone)]
pub(crate) struct PendingChanges {
    pub store: Arc<SnapshotStore>,
    /// Where the agent works.
    pub directory: PathBuf,
    pub files: BTreeMap<String, PendingFile>,
    /// The files that differ from what's accepted, as last checked.
    pub pending: BTreeSet<String>,
    /// The trees the record keeps.
    trees: Vec<TreeId>,
    /// Counts the changes, for views to reload.
    pub revision: usize,
    /// When the agent last worked in its folder, by the terminal's count:
    /// the latest is the one the review shows.
    used: usize,
    /// Why the last record of them failed, to show on the review page.
    pub save_error: Option<SharedString>,
    /// SOLO: What the review has for the agent that isn't sent yet.
    pub unsent: Unsent,
    /// SOLO: In a folder too big to snapshot: the files the agent changed
    /// that nothing was kept of from before the change (by a command or a
    /// build, say). Listed on the review page by name, with no diff.
    pub unrecorded: Vec<UnrecordedFile>,
    /// SOLO: Every file listed by name that way since, by its latest turn: a
    /// rollback to before a turn leaves alone those of the turns it covers,
    /// whatever has cleared the list above.
    pub unrecorded_history: Vec<UnrecordedFile>,
}

/// SOLO: A turn under way or ending, whose files are locked (G59).
#[derive(Clone)]
pub(crate) struct ActiveTurn {
    pub number: usize,
    /// The turn's first snapshot, once it's taken.
    pub before: Option<(Arc<SnapshotStore>, TreeId)>,
    /// The files the agent reported editing, if it does.
    pub edited: Option<Vec<PathBuf>>,
}

impl TerminalTurns {
    fn finished_turns(&self) -> usize {
        self.turns_started
            .saturating_sub(usize::from(self.pending.is_some()))
    }

    /// While the last finished turn's changes are offered on the tab.
    fn offering(&self) -> bool {
        self.offer_last_turn && self.pending.is_none()
    }

    /// SOLO: The pending changes in the folder the agent worked in last.
    fn current_changes(&self) -> Option<&PendingChanges> {
        self.changes.iter().max_by_key(|changes| changes.used)
    }

    fn changes_in(&self, store_dir: &Path) -> Option<&PendingChanges> {
        self.changes
            .iter()
            .find(|changes| changes.store.store_dir() == store_dir)
    }

    fn changes_in_mut(&mut self, store_dir: &Path) -> Option<&mut PendingChanges> {
        self.changes
            .iter_mut()
            .find(|changes| changes.store.store_dir() == store_dir)
    }

    fn next_use(&self) -> usize {
        self.changes.iter().map(|changes| changes.used).max().unwrap_or(0) + 1
    }
}

#[derive(Default)]
pub(crate) struct AgentTurns {
    terminals: HashMap<EntityId, TerminalTurns>,
    /// Where snapshots are stored, if not in Solo's data directory.
    storage_root: Option<PathBuf>,
    /// How many files a directory outside a repository may have to be
    /// snapshotted, if not the usual.
    #[cfg(test)]
    max_files_outside_repository: Option<usize>,
    /// How big an untracked file may be to be snapshotted, if not the usual.
    #[cfg(test)]
    max_untracked_file_bytes: Option<u64>,
    /// SOLO: Whether Solo is quitting: its terminals' views go, but not the
    /// terminals (G59).
    quitting: bool,
    /// SOLO: The ids of the terminals with views, to tell one that was
    /// closed from one that moved.
    keys: HashMap<EntityId, String>,
}

struct GlobalAgentTurns(Entity<AgentTurns>);

impl Global for GlobalAgentTurns {}

impl AgentTurns {
    pub(crate) fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<GlobalAgentTurns>() {
            return global.0.clone();
        }
        let turns = cx.new(|cx| {
            cx.on_app_quit(|this: &mut AgentTurns, cx| {
                this.quitting = true;
                // SOLO: the saves still waiting, before Solo goes (G59).
                this.save_all_now(cx)
            })
            .detach();
            AgentTurns::default()
        });
        cx.set_global(GlobalAgentTurns(turns.clone()));
        turns
    }

    pub(crate) fn try_global(cx: &App) -> Option<&Entity<Self>> {
        cx.try_global::<GlobalAgentTurns>().map(|global| &global.0)
    }

    /// The recorded turns of a terminal, oldest first.
    pub(crate) fn turns(&self, terminal: EntityId) -> impl DoubleEndedIterator<Item = &AgentTurn> {
        self.terminals
            .get(&terminal)
            .into_iter()
            .flat_map(|turns| turns.turns.iter())
    }

    /// Whether the snapshot starting the terminal's current turn is taken
    /// (it's taken by git on a background thread).
    #[cfg(test)]
    pub(crate) fn start_snapshot_taken(&self, terminal: EntityId) -> bool {
        self.terminals
            .get(&terminal)
            .and_then(|turns| turns.pending.as_ref())
            .is_some_and(|pending| pending.snapshot.peek().is_some())
    }

    pub(crate) fn turn(&self, terminal: EntityId, number: usize) -> Option<&AgentTurn> {
        self.turns(terminal).find(|turn| turn.number == number)
    }

    /// The terminal whose agent last changed the file at `abs_path`.
    pub(crate) fn last_to_change(&self, abs_path: &std::path::Path) -> Option<EntityId> {
        self.terminals
            .iter()
            .flat_map(|(terminal, turns)| turns.turns.iter().map(move |turn| (*terminal, turn)))
            .filter(|(_, turn)| {
                turn.changed
                    .iter()
                    .any(|file| turn.store.abs_path(&file.path) == abs_path)
            })
            .max_by_key(|(_, turn)| turn.started_at)
            .map(|(terminal, _)| terminal)
    }

    /// How many files the terminal's last finished turn changed; `None`
    /// before a turn has finished.
    pub(crate) fn last_turn_changed_files(&self, terminal: EntityId) -> Option<usize> {
        let turns = self.terminals.get(&terminal)?;
        let finished = turns.finished_turns();
        if finished == 0 {
            return None;
        }
        let snapshotted = turns
            .turns
            .back()
            .filter(|turn| turn.number == finished)
            .map(|turn| turn.changed.len());
        let unsnapshotted = turns
            .unsnapshotted
            .as_ref()
            .filter(|turn| turn.number == finished)
            .map(|turn| turn.changed.len());
        Some(snapshotted.or(unsnapshotted).unwrap_or(0))
    }

    /// The files the last turn changed, while its tab offers them.
    #[cfg(test)]
    fn offered_turn(&self, terminal: EntityId) -> Option<&AgentTurn> {
        let turns = self.terminals.get(&terminal)?;
        if !turns.offering() {
            return None;
        }
        let finished = turns.finished_turns();
        turns.turns.back().filter(|turn| turn.number == finished)
    }

    /// The files the last turn changed when it couldn't be snapshotted,
    /// while its tab offers them.
    fn offered_unsnapshotted_turn(&self, terminal: EntityId) -> Option<&Arc<UnsnapshottedTurn>> {
        let turns = self.terminals.get(&terminal)?;
        if !turns.offering() {
            return None;
        }
        let finished = turns.finished_turns();
        turns
            .unsnapshotted
            .as_ref()
            .filter(|turn| turn.number == finished)
    }

    fn start_turn(
        &mut self,
        terminal_view: Entity<TerminalView>,
        directory: Option<PathBuf>,
        prompt_source: Option<PathBuf>,
        project: WeakEntity<project::Project>,
        diagnostics_before: DiagnosticsBefore,
        cx: &mut Context<Self>,
    ) {
        let Some(directory) = directory else {
            log::debug!("no working directory to snapshot for an agent turn");
            return;
        };
        let terminal_id = terminal_view.entity_id();
        #[cfg(test)]
        let max_files_outside_repository = self.max_files_outside_repository;
        #[cfg(test)]
        let max_untracked_file_bytes = self.max_untracked_file_bytes;
        let storage_root = self
            .storage_root
            .clone()
            .unwrap_or_else(|| paths::data_dir().join("agent_turns"));
        let terminal = self.terminals.entry(terminal_id).or_default();
        if terminal.view.is_none() {
            terminal.view = Some(terminal_view.downgrade());
        }
        if terminal.project.is_none() {
            terminal.project = Some(project.clone());
        }
        if let Some(previous) = terminal.pending.take() {
            terminal
                .watches
                .retain(|watch| watch.number != previous.number);
        }
        terminal.turns_started += 1;
        terminal.offer_last_turn = false;
        let number = terminal.turns_started;
        let known_store = terminal.stores.get(&directory).cloned();
        let first_in_folder = known_store.is_none();
        let sweep_originals = !std::mem::replace(&mut terminal.originals_swept, true);
        let turn_started_ms = unix_ms(now()).max(0) as u64;
        terminal
            .landed_ms
            .entry(directory.clone())
            .or_insert(turn_started_ms);
        let previous_end = terminal.end_signal.clone();
        // SOLO: in a folder too big to snapshot, the files with changes the
        // user hasn't accepted are the ones that are snapshotted.
        let owner = terminal_id.as_u64();
        let pending_paths: Vec<String> = terminal
            .changes
            .iter()
            .filter(|changes| changes.directory == directory)
            .flat_map(|changes| changes.files.keys().cloned())
            .collect();
        // SOLO: the agent hook keeps files only in a folder that's recorded
        // file by file, and only while some folder of the terminal is.
        let originals_directory = terminal
            .key
            .as_ref()
            .map(|key| originals::directory(&storage_root, key));
        // Wherever files are recorded one by one, this turn's start waits for
        // the last turn's end to be done, and takes the pending files from
        // then: the ones above can be stale. (Always built: whether the folder
        // is recorded isn't known until the store is open.)
        let fresh_paths = previous_end.map(|previous_end| {
            let (sender, receiver) = oneshot::channel::<Vec<String>>();
            let directory = directory.clone();
            cx.spawn(async move |this, cx| {
                previous_end.await.ok();
                if let Ok(paths) =
                    this.read_with(cx, |this, _| this.pending_paths(terminal_id, &directory))
                {
                    sender.send(paths).ok();
                }
            })
            .detach();
            receiver
        });
        let snapshot = cx
            .background_spawn({
                let directory = directory.clone();
                async move {
                    let store = match known_store {
                        Some(store) => store,
                        None => {
                            #[allow(unused_mut)]
                            let mut store = SnapshotStore::open(&directory, &storage_root)?;
                            #[cfg(test)]
                            if let Some(max) = max_files_outside_repository {
                                store.set_max_files_outside_repository(max);
                            }
                            #[cfg(test)]
                            if let Some(max) = max_untracked_file_bytes {
                                store.set_max_untracked_file_bytes(max);
                            }
                            Arc::new(store)
                        }
                    };
                    let started = std::time::Instant::now();
                    // SOLO: a folder recorded for a turn that couldn't
                    // snapshot it is tried again.
                    // SOLO: not what the hook keeps in this turn: the agent can
                    // edit while the folder is being opened.
                    if sweep_originals && let Some(directory) = &originals_directory {
                        originals::forget_unread_before(directory, turn_started_ms);
                    }
                    let was_recorded = store.is_recorded();
                    store.forget_recording_for_turn();
                    // SOLO: counting the files of a big folder takes a while,
                    // and the agent may edit meanwhile: in the first turn in
                    // a folder that isn't a repository, the hook keeps files
                    // from the start. It's turned off (with what it kept)
                    // if the snapshot works.
                    if let Some(directory) = &originals_directory
                        && (was_recorded
                            || store.is_recorded()
                            || (first_in_folder && !store.is_repository()))
                    {
                        originals::enable(directory, store.work_tree());
                    }
                    // From what the last turn's end left: it's done (and its
                    // pending changes are in) before this one's start looks
                    // at the files. What the agent edits meanwhile is kept by
                    // the hook.
                    let already_recorded = store.is_recorded();
                    let mut pending_paths = pending_paths;
                    let mut fresh_paths = fresh_paths;
                    if already_recorded {
                        if let Some(fresh) = fresh_paths.take()
                            && let Ok(paths) = fresh.await
                        {
                            pending_paths = paths;
                        }
                        store.set_tracked(owner, pending_paths.clone());
                    }
                    let (before, before_large) = match store.snapshot_owned(owner, already_recorded) {
                        Ok(snapshot) => snapshot,
                        // SOLO: a folder too big to snapshot (or one that
                        // can't be): the files the agent edits are recorded
                        // one by one. Too many files is remembered until
                        // Solo quits, so they aren't counted again; another
                        // failure only counts for this turn.
                        // A repository keeps what it did: another failure there
                        // is a turn without a snapshot.
                        // A folder already recorded file by file that can't be
                        // read this time (a locked file) doesn't try that
                        // again: it fails the turn's snapshot.
                        Err(error)
                            if !already_recorded
                                && records_by_file(&error)
                                && !store.is_repository() =>
                        {
                            log::info!(
                                "{:?} can't be snapshotted ({error:#}): recording the files its agent edits instead",
                                store.work_tree()
                            );
                            if matches!(
                                error.downcast_ref::<SnapshotUnavailable>(),
                                Some(SnapshotUnavailable::TooManyFiles { .. })
                            ) {
                                store.record_by_file();
                            } else {
                                store.record_for_turn();
                            }
                            // (Not awaited above: the folder wasn't recorded.)
                            if let Some(fresh) = fresh_paths.take()
                                && let Ok(paths) = fresh.await
                            {
                                pending_paths = paths;
                            }
                            store.set_tracked(owner, pending_paths);
                            store.snapshot_owned(owner, true)?
                        }
                        Err(error) => return Err(error),
                    };
                    // How this turn is recorded, for as long as it lasts.
                    let recorded = store.is_recorded();
                    if let Some(directory) = &originals_directory {
                        if recorded {
                            originals::enable(directory, store.work_tree());
                        } else {
                            originals::disable(directory, store.work_tree());
                            originals::exclude(directory, store.work_tree());
                        }
                    }
                    log::debug!(
                        "snapshotted {:?} for an agent turn in {:?}",
                        store.work_tree(),
                        started.elapsed()
                    );
                    anyhow::Ok(Arc::new(StartedTurn {
                        store,
                        before,
                        before_large: Arc::new(before_large),
                        created: Vec::new(),
                        recorded,
                        paths: Vec::new(),
                        taken: Vec::new(),
                    }))
                }
            })
            .map(|result| result.map_err(|error| snapshot_unavailable_reason(&error)))
            .boxed()
            .shared();
        // What changed, in case there's no snapshot.
        let subscription = project.upgrade().map(|project| {
            cx.subscribe(&project, move |this, project, event, cx| {
                let project::Event::WorktreeUpdatedEntries(worktree_id, changes) = event else {
                    return;
                };
                let Some(watch) = this.terminals.get_mut(&terminal_id).and_then(|terminal| {
                    terminal
                        .watches
                        .iter_mut()
                        .find(|watch| watch.number == number)
                }) else {
                    return;
                };
                if let Some(worktree) = project.read(cx).worktree_for_id(*worktree_id, cx) {
                    watch_changes(
                        &mut watch.changes,
                        &watch.directory,
                        worktree.read(cx),
                        changes,
                    );
                }
            })
        });
        if let Some(subscription) = subscription {
            terminal.watches.push(TurnWatch {
                number,
                directory: directory.clone(),
                changes: WatchedChanges::default(),
                _subscription: subscription,
            });
        }
        terminal.pending = Some(PendingTurn {
            number,
            started_at: now(),
            directory: directory.clone(),
            prompt_source,
            project,
            diagnostics_before,
            snapshot: snapshot.clone(),
            edited: Vec::new(),
            edited_before_snapshot: Vec::new(),
        });
        // SOLO: reviews lock the files it changes (G59).
        cx.notify();
        // Keep the store for the next turn once it's open.
        cx.spawn(async move |this, cx| {
            if let Ok(started) = snapshot.await {
                this.update(cx, |this, cx| {
                    if let Some(terminal) = this.terminals.get_mut(&terminal_id) {
                        terminal.stores.insert(directory, started.store.clone());
                    }
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    /// SOLO: The terminal's agent says it edited `path` (R3 M5).
    fn file_edited(&mut self, terminal: EntityId, path: PathBuf, cx: &mut Context<Self>) {
        // SOLO: reviews lock the file (G59).
        cx.notify();
        let terminal = self.terminals.entry(terminal).or_default();
        terminal.reports_edits = true;
        let Some(pending) = terminal.pending.as_mut() else {
            log::debug!("the agent reported editing {path:?} outside a turn");
            return;
        };
        log::debug!("the agent reported editing {path:?}");
        if pending.snapshot.peek().is_none() && !pending.edited_before_snapshot.contains(&path) {
            pending.edited_before_snapshot.push(path.clone());
        }
        if !pending.edited.contains(&path) {
            pending.edited.push(path);
        }
    }

    /// Ends the terminal's turn. `codex_session` is the Codex session the
    /// turn was, whose log events say which files its patches edited.
    fn end_turn(
        &mut self,
        terminal_view: Entity<TerminalView>,
        codex_session: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let terminal_id = terminal_view.entity_id();
        // SOLO: what the agent hook kept until now is this turn's; recording
        // its end may wait for earlier turns, while the next one's agent
        // already edits.
        let ended_ms = unix_ms(now()).max(0) as u64;
        let storage_root = self.storage_root();
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        let Some(mut pending) = terminal.pending.take() else {
            return;
        };
        let reports_edits = terminal.reports_edits;
        let originals_directory = terminal
            .key
            .as_ref()
            .map(|key| originals::directory(&storage_root, key));
        // SOLO: its files stay locked until its changes are pending (G59).
        terminal.ending.push(ActiveTurn {
            number: pending.number,
            before: match pending.snapshot.peek() {
                Some(Ok(started)) => Some((started.store.clone(), started.before.clone())),
                _ => None,
            },
            edited: reports_edits.then(|| pending.edited.clone()),
        });
        let number = pending.number;
        // SOLO: the turn's time, for Codex's patches (R3 M5).
        let window = CodexWindow {
            from_ms: unix_ms(pending.started_at) - CODEX_EDITS_SLACK_MS,
            to_ms: unix_ms(now()) + CODEX_EDITS_SLACK_MS,
        };
        let codex_session =
            codex_session.filter(|_| agent_sessions::codex_otel::running_receiver().is_some());
        let terminal_view = terminal_view.downgrade();
        // SOLO: after the earlier turn's end is recorded, not in place of
        // it: its changes would skip the review (G59).
        let earlier = terminal._end_task.take();
        let (done_sender, done_receiver) = oneshot::channel::<()>();
        terminal.end_signal = Some(done_receiver.shared());
        terminal._end_task = Some(cx.spawn(async move |this, cx| {
            // Dropped when the end is done, however it ends.
            let _done = done_sender;
            if let Some(earlier) = earlier {
                earlier.await;
            }
            let started = match pending.snapshot.await {
                Ok(started) => started,
                Err(reason) => {
                    // The last changes still on their way.
                    cx.background_executor().timer(WATCH_AFTER_TURN).await;
                    this.update(cx, |this, cx| {
                        this.end_unsnapshotted_turn(
                            terminal_id,
                            pending.number,
                            pending.directory,
                            reason,
                            cx,
                        );
                        this.turn_ended(terminal_id, number, cx);
                        update_tab(&terminal_view, cx);
                    })
                    .ok();
                    return;
                }
            };
            let watched = this
                .update(cx, |this, _| {
                    this.stop_watching(terminal_id, pending.number)
                })
                .ok()
                .flatten()
                .map(|watch| watch.changes);
            let prompt_source = pending.prompt_source;
            let started_at = pending.started_at;
            let project = pending.project;
            let diagnostics_before = pending.diagnostics_before;
            let mut edited = std::mem::take(&mut pending.edited);
            let directory = pending.directory.clone();
            // SOLO: in a folder too big to snapshot, the turn started with
            // the pending files; the files the agent edited are added as
            // the hook kept them before it did.
            let mut unrecorded_edits = Vec::new();
            let started_ms = (unix_ms(started_at) - CODEX_EDITS_SLACK_MS).max(0) as u64;
            // The hook's notes of this turn: from when the last turn that
            // landed ended. Not from this turn's start: the one before may
            // have made notes in its last seconds, and one that didn't land
            // keeps its notes for this to take.
            let window_start = this
                .read_with(cx, |this, _| {
                    this.terminals
                        .get(&terminal_id)
                        .and_then(|terminal| terminal.landed_ms.get(&directory).copied())
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            let window_start = if window_start > 0 {
                window_start
            } else {
                started_ms
            };
            let started = if started.recorded {
                let prepared = cx
                    .background_spawn({
                        let started = started.clone();
                        let edited = edited.clone();
                        let originals_directory = originals_directory.clone();
                        async move {
                            prepare_recorded_turn(
                                &started,
                                &edited,
                                originals_directory.as_deref(),
                                (window_start, ended_ms),
                                terminal_id.as_u64(),
                            )
                        }
                    })
                    .await;
                match prepared {
                    Ok((before, unrecorded, created, paths, taken)) => {
                        // The files the hook kept notes of are the agent's,
                        // whichever turn made the change (the last turn may have
                        // failed).
                        for original in &taken {
                            if !edited.contains(&original.path) {
                                edited.push(original.path.clone());
                            }
                        }
                        unrecorded_edits = unrecorded;
                        Arc::new(StartedTurn {
                            store: started.store.clone(),
                            before,
                            before_large: Arc::new(Vec::new()),
                            created,
                            recorded: true,
                            paths,
                            taken,
                        })
                    }
                    Err(error) => {
                        log::error!("failed to read what the agent's edits were: {error:#}");
                        this.update(cx, |this, cx| this.turn_ended(terminal_id, number, cx))
                            .ok();
                        return;
                    }
                }
            } else {
                // SOLO: the hook keeps files inside a folder recorded file by
                // file, also in one below it that's snapshotted as a whole,
                // and in the first turn in a folder before it's known to be
                // snapshotted. A later read would take what it kept for the
                // accepted versions, so they're removed. The snapshot of the
                // turn's start can have been taken while the agent already
                // edited (a big folder takes a while): the files it kept are
                // what they were before the agent's first edit, which the
                // snapshot may have missed (a file being written is left out
                // of a first snapshot, and rolling back would delete it).
                match originals_directory.clone() {
                    Some(directory) => {
                        let store = started.store.clone();
                        let before = started.before.clone();
                        let fixed = cx
                            .background_spawn(async move {
                                let copies: Vec<(String, PathBuf)> = originals::read_between(
                                    &directory,
                                    window_start,
                                    ended_ms,
                                    |path| store.relative_path(path).is_some(),
                                )
                                .into_iter()
                                .filter(|original| !original.ingested)
                                .filter_map(|original| match original.kept {
                                    originals::Kept::File(copy) => store
                                        .relative_path(&original.path)
                                        .map(|relative| (relative, copy)),
                                    _ => None,
                                })
                                .collect();
                                let fixed = if copies.is_empty() {
                                    None
                                } else {
                                    store.tree_with_originals(&before, &copies).log_err()
                                };
                                originals::forget_unread_in(&directory, window_start, ended_ms, |path| {
                                    store.relative_path(path).is_some()
                                });
                                fixed
                            })
                            .await;
                        match fixed {
                            Some(before) => Arc::new(StartedTurn {
                                store: started.store.clone(),
                                before,
                                before_large: started.before_large.clone(),
                                created: Vec::new(),
                                recorded: false,
                                paths: Vec::new(),
                                taken: Vec::new(),
                            }),
                            None => started,
                        }
                    }
                    None => started,
                }
            };
            let owner = terminal_id.as_u64();
            let after = cx
                .background_spawn({
                    let started = started.clone();
                    async move {
                        let (after, after_large) = snapshot_at_end(&started, owner)?;
                        let changed = started.store.changed_files(&started.before, &after)?;
                        let large_files = changed_large_files(&started.before_large, &after_large);
                        // A file the hook saw absent before an edit that
                        // didn't happen (the user said no, or it failed) isn't
                        // one the agent created.
                        let created = if started.created.is_empty() {
                            Vec::new()
                        } else {
                            let present: HashSet<String> = started
                                .store
                                .tree_entries(&after)?
                                .into_iter()
                                .map(|(path, _)| path)
                                .collect();
                            started
                                .created
                                .iter()
                                .filter(|path| present.contains(*path))
                                .cloned()
                                .collect()
                        };
                        anyhow::Ok((after, changed, large_files, created))
                    }
                })
                .await
                .log_err();
            let Some((after, changed, large_files, created)) = after else {
                this.update(cx, |this, cx| this.turn_ended(terminal_id, number, cx))
                    .ok();
                return;
            };
            // SOLO: the files Codex's patches edited, from its log events,
            // which come in batches: the last ones a moment after the turn.
            let mut codex_attributed = false;
            if let Some(session) = &codex_session {
                cx.background_executor().timer(CODEX_EDITS_WAIT).await;
                if let Some(codex_edited) = codex_edits(session, window, &directory) {
                    codex_attributed = true;
                    for path in codex_edited {
                        if !edited.contains(&path) {
                            edited.push(path);
                        }
                    }
                }
            }
            let attributed = reports_edits || codex_attributed;
            let changes = cx
                .background_spawn({
                    let started = started.clone();
                    async move {
                        // SOLO: an agent that reports its edits changed only
                        // those files; the rest are someone else's, or its
                        // commands' (R3 M5).
                        let (changed, others) = if attributed {
                            let edited: Vec<PathBuf> =
                                edited.iter().map(|path| comparable_path(path)).collect();
                            let (changed, others): (Vec<_>, Vec<_>) =
                                changed.into_iter().partition(|file| {
                                    let abs_path =
                                        comparable_path(&started.store.abs_path(&file.path));
                                    edited.iter().any(|edited| is_same_path(edited, &abs_path))
                                });
                            log::debug!(
                                "the turn's reported edits {edited:?}: {} of its changed files are the agent's, {} others",
                                changed.len(),
                                others.len()
                            );
                            (changed, others)
                        } else {
                            (changed, Vec::new())
                        };
                        let prompt = prompt_source
                            .and_then(|directory| last_claude_prompt(&directory, started_at));
                        anyhow::Ok((changed, others, prompt))
                    }
                })
                .await
                .log_err();
            let Some((changed, others, prompt)) = changes else {
                this.update(cx, |this, cx| this.turn_ended(terminal_id, number, cx))
                    .ok();
                return;
            };
            // SOLO: what the turn changed is pending now, and what earlier
            // turns did is accepted (G59).
            let turn_end = this
                .update(cx, |this, _| {
                    this.turn_end_input(terminal_id, &started, &after, number, started_at, &changed)
                })
                .ok()
                .flatten();
            let changed_relative: HashSet<String> =
                changed.iter().map(|file| file.path.clone()).collect();
            // The files to have the language servers check: those still there.
            let changed_paths: Vec<PathBuf> = changed
                .iter()
                .filter(|file| file.change != FileChange::Deleted)
                .map(|file| started.store.abs_path(&file.path))
                .collect();
            let recorded = this.update(cx, |this, cx| {
                let Some(terminal) = this.terminals.get_mut(&terminal_id) else {
                    return false;
                };
                terminal.offer_last_turn = !changed.is_empty();
                let recorded =
                    !changed.is_empty() || !others.is_empty() || !large_files.is_empty();
                let mut evicted = false;
                if recorded {
                    terminal.turns.push_back(AgentTurn {
                        number: pending.number,
                        started_at,
                        directory: pending.directory,
                        prompt,
                        store: started.store.clone(),
                        before: started.before.clone(),
                        before_large: started.before_large.clone(),
                        after,
                        changed,
                        attributed,
                        others,
                        edited_before_snapshot: pending.edited_before_snapshot,
                        diagnostics: TurnDiagnostics::Checking,
                        large_files,
                        created,
                        recorded: started.recorded,
                    });
                    if terminal.turns.len() > MAX_TURNS {
                        terminal.turns.pop_front();
                        evicted = true;
                    }
                }
                // SOLO: the objects only the forgotten turn needed go (G51).
                if evicted {
                    this.collect_garbage(&started.store, cx);
                }
                cx.notify();
                update_tab(&terminal_view, cx);
                recorded
            });
            // The hook's notes are marked read once the pending changes are
            // recorded: until then they stay for the turn after this one.
            let mut landed = turn_end.is_none();
            // SOLO: what the turn changed is pending now, and what only
            // earlier turns did is accepted (G59).
            if let Some((key, files, turn_end)) = turn_end {
                let input = files.clone();
                let result = cx
                    .background_spawn(async move {
                        let files = pending::end_turn(&files, &turn_end)?;
                        let changed: Vec<String> =
                            turn_end.changed.iter().map(|file| file.path.clone()).collect();
                        anyhow::Ok((files, turn_end.store, changed))
                    })
                    .await;
                landed = this
                    .update(cx, |this, cx| {
                        let landed = match result {
                            Ok((files, store, changed)) => {
                                let files = this.with_review_meanwhile(
                                    terminal_id,
                                    &store,
                                    &input,
                                    &changed,
                                    files,
                                );
                                this.set_pending_files(terminal_id, key, store, &directory, files, cx);
                                true
                            }
                            Err(error) => {
                                log::error!("failed to record pending changes: {error:#}");
                                false
                            }
                        };
                        update_tab(&terminal_view, cx);
                        landed
                    })
                    .unwrap_or(false);
            }
            if landed {
                let key = directory.clone();
                this.update(cx, |this, _| {
                    if let Some(terminal) = this.terminals.get_mut(&terminal_id) {
                        let landed = terminal.landed_ms.entry(key).or_insert(0);
                        *landed = (*landed).max(ended_ms);
                    }
                })
                .ok();
            }
            if landed
                && !started.taken.is_empty()
                && let Some(directory) = originals_directory.clone()
            {
                let started = started.clone();
                cx.background_spawn(async move {
                    let taken: Vec<&originals::Original> = started.taken.iter().collect();
                    originals::mark_ingested(&directory, &taken);
                })
                .await;
            }
            // SOLO: the files changed that nothing was kept of from before
            // are listed by name.
            if started.recorded {
                let store = started.store.clone();
                let unrecorded = cx
                    .background_spawn(async move {
                        unrecorded_files(
                            &store,
                            terminal_id.as_u64(),
                            &unrecorded_edits,
                            watched,
                            &changed_relative,
                        )
                    })
                    .await;
                this.update(cx, |this, cx| {
                    this.add_unrecorded(
                        terminal_id,
                        &started.store,
                        &directory,
                        number,
                        unrecorded,
                        cx,
                    );
                    update_tab(&terminal_view, cx);
                })
                .ok();
            }
            this.update(cx, |this, cx| this.turn_ended(terminal_id, number, cx))
                .ok();
            if !matches!(recorded, Ok(true)) {
                return;
            }
            // SOLO: Codex's patches whose events come later still count.
            if codex_attributed && let Some(session) = codex_session {
                let terminal_view = terminal_view.clone();
                let directory = directory.clone();
                let this = this.clone();
                cx.spawn(async move |cx| {
                    let started = std::time::Instant::now();
                    while started.elapsed() < CODEX_LATE_EDITS {
                        cx.background_executor()
                            .timer(CODEX_LATE_EDITS_INTERVAL)
                            .await;
                        let Some(edited) = codex_edits(&session, window, &directory) else {
                            continue;
                        };
                        let moved = this.update(cx, |this, cx| {
                            let moved = this.late_edits(terminal_id, number, &edited, cx);
                            if moved {
                                cx.notify();
                                update_tab(&terminal_view, cx);
                            }
                        });
                        if moved.is_err() {
                            return;
                        }
                    }
                })
                .detach();
            }
            // Checked apart: the next turn's end mustn't cancel it.
            cx.spawn(async move |cx| {
                let result =
                    diagnostics::check_turn(project, diagnostics_before, changed_paths, cx).await;
                this.update(cx, |this, cx| {
                    let turn = this.terminals.get_mut(&terminal_id).and_then(|terminal| {
                        terminal.turns.iter_mut().find(|turn| turn.number == number)
                    });
                    if let Some(turn) = turn {
                        turn.diagnostics = result;
                        // SOLO: recorded with the turn (G59).
                        this.save_pending(terminal_id, cx);
                        cx.notify();
                        update_tab(&terminal_view, cx);
                    }
                })
                .ok();
            })
            .detach();
        }));
    }

    /// SOLO: Codex's patches of turn `number` that came after it ended:
    /// the files they edited are the turn's rather than someone else's.
    /// Whether any moved.
    fn late_edits(
        &mut self,
        terminal_id: EntityId,
        number: usize,
        edited: &[PathBuf],
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return false;
        };
        let is_last = terminal
            .turns
            .back()
            .is_some_and(|turn| turn.number == number);
        let Some(turn) = terminal.turns.iter_mut().find(|turn| turn.number == number) else {
            return false;
        };
        if turn.others.is_empty() || edited.is_empty() {
            return false;
        }
        let edited: Vec<PathBuf> = edited.iter().map(|path| comparable_path(path)).collect();
        let store = turn.store.clone();
        let (late, others): (Vec<_>, Vec<_>) = std::mem::take(&mut turn.others)
            .into_iter()
            .partition(|file| {
                let abs_path = comparable_path(&store.abs_path(&file.path));
                edited.iter().any(|edited| is_same_path(edited, &abs_path))
            });
        turn.others = others;
        if late.is_empty() {
            return false;
        }
        log::debug!(
            "{} of a Codex turn's files turned out to be its own",
            late.len()
        );
        // SOLO: and they're pending, as the turn's other files (G59).
        let late_turn = (
            turn.store.clone(),
            turn.before.clone(),
            turn.after.clone(),
            SystemTime::from(turn.started_at),
            late.iter().map(|file| file.path.clone()).collect::<Vec<_>>(),
        );
        turn.changed.extend(late);
        turn.changed.sort_by(|a, b| a.path.cmp(&b.path));
        if is_last && terminal.pending.is_none() {
            terminal.offer_last_turn = true;
        }
        self.add_late_pending(terminal_id, number, late_turn, cx);
        true
    }

    /// SOLO: Files a turn turned out to have changed after it ended (Codex's
    /// late patches): pending from before the turn, unless they already
    /// are (G59).
    fn add_late_pending(
        &mut self,
        terminal_id: EntityId,
        number: usize,
        (store, before, after, started_at, paths): (
            Arc<SnapshotStore>,
            TreeId,
            TreeId,
            SystemTime,
            Vec<String>,
        ),
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get(&terminal_id) else {
            return;
        };
        let paths: Vec<String> = paths
            .into_iter()
            .filter(|path| {
                terminal
                    .changes_in(store.store_dir())
                    .is_none_or(|changes| !changes.files.contains_key(path))
            })
            .collect();
        if paths.is_empty() {
            return;
        }
        let directory = store.work_tree().to_path_buf();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn({
                    let store = store.clone();
                    async move {
                        let objects: Vec<String> = paths
                            .iter()
                            .flat_map(|path| [format!("{before}:{path}"), format!("{after}:{path}")])
                            .collect();
                        let mut versions = pending::load_versions(&store, &objects)?.into_iter();
                        let mut files = BTreeMap::new();
                        for path in paths {
                            let (Some(accepted), Some(left)) = (versions.next(), versions.next())
                            else {
                                break;
                            };
                            let file = PendingFile {
                                accepted,
                                left,
                                first_turn: number,
                                since: Some(started_at),
                                while_closed: None,
                            };
                            if !file.is_accepted() {
                                files.insert(path, file);
                            }
                        }
                        anyhow::Ok(files)
                    }
                })
                .await;
            let files = match loaded {
                Ok(files) if !files.is_empty() => files,
                Ok(_) => return,
                Err(error) => {
                    log::warn!("failed to add a Codex turn's late files: {error:#}");
                    return;
                }
            };
            this.update(cx, |this, cx| {
                let Some(terminal) = this.terminals.get_mut(&terminal_id) else {
                    return;
                };
                match terminal.changes_in_mut(store.store_dir()) {
                    Some(changes) => {
                        for (path, file) in files {
                            changes.pending.insert(path.clone());
                            changes.files.entry(path).or_insert(file);
                        }
                        changes.revision += 1;
                    }
                    None => {
                        let used = terminal.next_use();
                        terminal.changes.push(PendingChanges {
                            store,
                            directory,
                            pending: files.keys().cloned().collect(),
                            files,
                            trees: Vec::new(),
                            revision: 1,
                            used,
                            save_error: None,
                            unsent: Unsent::default(),
                            unrecorded: Vec::new(),
                            unrecorded_history: Vec::new(),
                        });
                    }
                }
                this.save_pending(terminal_id, cx);
                this.refresh_pending(terminal_id, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// SOLO: The files a turn changed in a folder too big to snapshot that
    /// nothing was kept of from before: listed by name. What an earlier turn
    /// left there goes, unless a review is open.
    fn add_unrecorded(
        &mut self,
        terminal_id: EntityId,
        store: &Arc<SnapshotStore>,
        directory: &Path,
        number: usize,
        files: Vec<ChangedFile>,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        let files: Vec<UnrecordedFile> = files
            .into_iter()
            .map(|file| UnrecordedFile {
                path: file.path,
                change: file.change,
                turn: number,
            })
            .collect();
        let replace = terminal.reviews_open == 0;
        let used = terminal.next_use();
        let ix = match terminal
            .changes
            .iter()
            .position(|changes| changes.store.store_dir() == store.store_dir())
        {
            Some(ix) => ix,
            None if files.is_empty() => return,
            None => {
                terminal.changes.push(PendingChanges {
                    store: store.clone(),
                    directory: directory.to_path_buf(),
                    files: BTreeMap::new(),
                    pending: BTreeSet::new(),
                    trees: Vec::new(),
                    revision: 0,
                    used,
                    save_error: None,
                    unsent: Unsent::default(),
                    unrecorded: Vec::new(),
                    unrecorded_history: Vec::new(),
                });
                terminal.changes.len() - 1
            }
        };
        let Some(changes) = terminal.changes.get_mut(ix) else {
            return;
        };
        let before = changes.unrecorded.clone();
        if replace {
            changes.unrecorded.clear();
        }
        merge_unrecorded(changes, files);
        if changes.unrecorded == before {
            return;
        }
        changes.revision += 1;
        self.save_pending(terminal_id, cx);
        cx.notify();
    }

    /// SOLO: The files listed by name in the terminal's folder are dealt
    /// with: the review kept everything.
    pub(crate) fn clear_unrecorded(
        &mut self,
        terminal_id: EntityId,
        store_dir: &Path,
        cx: &mut Context<Self>,
    ) {
        let Some(changes) = self
            .terminals
            .get_mut(&terminal_id)
            .and_then(|terminal| terminal.changes_in_mut(store_dir))
        else {
            return;
        };
        if changes.unrecorded.is_empty() {
            return;
        }
        changes.unrecorded.clear();
        changes.revision += 1;
        self.save_pending(terminal_id, cx);
        if let Some(view) = self
            .terminals
            .get(&terminal_id)
            .and_then(|t| t.view.clone())
        {
            update_tab(&view, cx);
        }
        cx.notify();
    }

    /// SOLO: The first snapshots of the turns from `number` on, oldest
    /// first: what rolling back to before turn `number` puts back (see
    /// `SnapshotStore::rollback_tree`).
    pub(crate) fn rollback_befores(
        &self,
        terminal: EntityId,
        number: usize,
        store_dir: &Path,
    ) -> RollbackTurns {
        let in_store = |turn: &&AgentTurn| turn.store.store_dir() == store_dir;
        let later: Vec<&AgentTurn> = self
            .turns(terminal)
            .filter(|turn| turn.number >= number)
            .filter(in_store)
            .collect();
        RollbackTurns {
            created: later
                .iter()
                .flat_map(|turn| turn.created.iter().cloned())
                .collect(),
            recorded: later.iter().map(|turn| turn.recorded).collect(),
            owner: terminal.as_u64(),
            turns: later
                .iter()
                .map(|turn| (turn.before.clone(), turn.after.clone()))
                .collect(),
            // What the turn before left, if it was recorded file by file too.
            previous_after: self
                .turns(terminal)
                .rfind(|turn| turn.number < number && in_store(&turn))
                .filter(|turn| turn.recorded)
                .map(|turn| turn.after.clone()),
        }
    }

    /// SOLO: The trees of `store_dir`'s store that turns of any terminal
    /// still need (G51).
    fn live_trees(&self, store_dir: &Path) -> Vec<TreeId> {
        let mut trees = Vec::new();
        for terminal in self.terminals.values() {
            for turn in &terminal.turns {
                if turn.store.store_dir() == store_dir {
                    trees.push(turn.before.clone());
                    trees.push(turn.after.clone());
                }
            }
            if let Some(Ok(started)) = terminal
                .pending
                .as_ref()
                .and_then(|pending| pending.snapshot.peek())
                && started.store.store_dir() == store_dir
            {
                trees.push(started.before.clone());
            }
            // SOLO: and what the user accepted of files with pending
            // changes (G59).
            for changes in &terminal.changes {
                if changes.store.store_dir() == store_dir {
                    trees.extend(changes.trees.iter().cloned());
                }
            }
        }
        trees
    }

    /// SOLO: Removes the objects of `store` that no turn needs, in the
    /// background (G51).
    fn collect_garbage(&self, store: &Arc<SnapshotStore>, cx: &mut Context<Self>) {
        let live = self.live_trees(store.store_dir());
        let store = store.clone();
        cx.background_spawn(async move {
            if let Err(error) = store.collect_garbage(live) {
                log::warn!(
                    "failed to collect the snapshots of {:?}: {error:#}",
                    store.work_tree()
                );
            }
        })
        .detach();
    }

    fn stop_watching(&mut self, terminal: EntityId, number: usize) -> Option<TurnWatch> {
        let watches = &mut self.terminals.get_mut(&terminal)?.watches;
        let ix = watches.iter().position(|watch| watch.number == number)?;
        Some(watches.remove(ix))
    }

    /// Records a turn that couldn't be snapshotted with the files the project
    /// saw change.
    fn end_unsnapshotted_turn(
        &mut self,
        terminal_id: EntityId,
        number: usize,
        directory: PathBuf,
        reason: SharedString,
        cx: &mut Context<Self>,
    ) {
        let changes = self
            .stop_watching(terminal_id, number)
            .map(|watch| watch.changes)
            .unwrap_or_default();
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        let changed = changed_files(changes.files);
        terminal.offer_last_turn = !changed.is_empty();
        terminal.unsnapshotted = Some(Arc::new(UnsnapshottedTurn {
            number,
            directory,
            reason,
            changed,
            more: changes.more,
        }));
        cx.notify();
    }

    /// Stops offering the last turn's changes on the terminal's tab.
    pub(crate) fn dismiss_offer(&mut self, terminal: EntityId, cx: &mut Context<Self>) {
        if let Some(turns) = self.terminals.get_mut(&terminal) {
            turns.offer_last_turn = false;
            cx.notify();
        }
    }

    /// SOLO: The files with pending changes in `directory`'s folder.
    fn pending_paths(&self, terminal_id: EntityId, directory: &Path) -> Vec<String> {
        self.terminals
            .get(&terminal_id)
            .map(|terminal| {
                terminal
                    .changes
                    .iter()
                    .filter(|changes| changes.directory == directory)
                    .flat_map(|changes| changes.files.keys().cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn storage_root(&self) -> PathBuf {
        self.storage_root
            .clone()
            .unwrap_or_else(|| paths::data_dir().join("agent_turns"))
    }

    /// SOLO: Notes a terminal's view: the terminal's id, which its pending
    /// changes are recorded by, and those changes if they were recorded
    /// before (Solo restarted, or the terminal moved) (G59).
    fn register_terminal(
        &mut self,
        view: Entity<TerminalView>,
        key: Option<String>,
        project: WeakEntity<project::Project>,
        cx: &mut Context<Self>,
    ) {
        let terminal_id = view.entity_id();
        let terminal = self.terminals.entry(terminal_id).or_default();
        terminal.project = Some(project);
        terminal.view = Some(view.downgrade());
        let Some(key) = key else {
            return;
        };
        terminal.key = Some(key.clone());
        self.keys.insert(terminal_id, key.clone());
        let storage_root = self.storage_root();
        let view = view.downgrade();
        cx.spawn(async move |this, cx| {
            let restored = cx
                .background_spawn(async move { restore_pending(&storage_root, &key) })
                .await;
            if restored.is_empty() {
                return;
            }
            this.update(cx, |this, cx| {
                let Some(terminal) = this.terminals.get_mut(&terminal_id) else {
                    return;
                };
                if terminal.handed_over {
                    return;
                }
                // SOLO: the turns too, unless it has had turns since: they'd
                // have the same numbers.
                let restore_turns = terminal.turns_started == 0 && terminal.turns.is_empty();
                let mut turns: Vec<AgentTurn> = Vec::new();
                for record in restored {
                    let RestoredRecord {
                        store,
                        directory,
                        mut files,
                        used: modified,
                        turns: recorded_turns,
                        unsent,
                        unrecorded,
                        unrecorded_history,
                    } = record;
                    if restore_turns {
                        turns.extend(
                            recorded_turns
                                .into_iter()
                                .filter_map(|turn| AgentTurn::from_record(turn, store.clone())),
                        );
                    } else {
                        for file in files.values_mut() {
                            file.first_turn = 0;
                        }
                    }
                    // A turn there ended meanwhile: what the user accepted is
                    // the record's; what the agent left, the turn's.
                    if let Some(changes) = terminal.changes_in_mut(store.store_dir()) {
                        merge_restored(changes, files, unsent);
                        merge_unrecorded(changes, unrecorded);
                        merge_history(changes, unrecorded_history);
                        continue;
                    }
                    log::info!(
                        "restored the pending changes of {} files in {directory:?}",
                        files.len()
                    );
                    store.set_tracked(terminal_id.as_u64(), files.keys().cloned());
                    terminal.stores.insert(directory.clone(), store.clone());
                    terminal.changes.push(PendingChanges {
                        store,
                        directory,
                        pending: files.keys().cloned().collect(),
                        files,
                        trees: Vec::new(),
                        revision: 1,
                        used: modified,
                        save_error: None,
                        unsent,
                        unrecorded,
                        unrecorded_history,
                    });
                }
                if !turns.is_empty() {
                    turns.sort_by_key(|turn| turn.number);
                    turns.dedup_by_key(|turn| turn.number);
                    let excess = turns.len().saturating_sub(MAX_TURNS);
                    turns.drain(..excess);
                    log::info!("restored {} turns", turns.len());
                    terminal.turns_started = turns.last().map_or(0, |turn| turn.number);
                    terminal.turns = turns.into();
                }
                this.save_pending(terminal_id, cx);
                this.watch_pending_files(terminal_id, cx);
                this.refresh_pending(terminal_id, cx);
                update_tab(&view, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// SOLO: A terminal's view went. Unless Solo is quitting (the terminal
    /// outlives it) or a view of the terminal comes back soon (it moved),
    /// its pending changes go with its turns (G59).
    fn terminal_released(&mut self, terminal_id: EntityId, cx: &mut Context<Self>) {
        let key = self.keys.remove(&terminal_id);
        if self.quitting {
            return;
        }
        let terminal = self.terminals.remove(&terminal_id);
        cx.notify();
        let (Some(key), Some(mut terminal)) = (key, terminal) else {
            return;
        };
        // SOLO: moved, and its new view is there already: the changes go
        // to it, as they are now.
        if let Some(other) = self
            .keys
            .iter()
            .find(|(_, other)| **other == key)
            .map(|(id, _)| *id)
        {
            let changes = std::mem::take(&mut terminal.changes);
            if let Some(other_terminal) = self.terminals.get_mut(&other) {
                // Newer than its record, which its restoring would read.
                other_terminal.handed_over = true;
                for changes in changes {
                    // The files it snapshots are the new view's now.
                    changes.store.forget_tracked(terminal_id.as_u64());
                    changes
                        .store
                        .track(other.as_u64(), changes.files.keys().cloned());
                    match other_terminal.changes_in_mut(changes.store.store_dir()) {
                        Some(existing) => {
                            merge_unrecorded(existing, changes.unrecorded);
                            merge_history(existing, changes.unrecorded_history);
                            merge_restored(existing, changes.files, changes.unsent)
                        }
                        None => other_terminal.changes.push(changes),
                    }
                }
                // The old id's files, in every store it had (not only those with
                // pending changes).
                for store in terminal.stores.values() {
                    store.forget_tracked(terminal_id.as_u64());
                }
                // SOLO: and its turns, as the review shows them.
                if other_terminal.turns_started == 0 && other_terminal.turns.is_empty() {
                    other_terminal.turns = std::mem::take(&mut terminal.turns);
                    other_terminal.turns_started = terminal.turns_started;
                }
            }
            self.save_pending(other, cx);
            return;
        }
        // Recorded as they are now, in case a view of it comes back.
        if terminal.save_task.is_some()
            && let Some(key) = terminal.key.clone()
        {
            let changes = terminal.changes.clone();
            let turns = recorded_turns(&terminal.turns);
            cx.background_spawn(async move {
                save_all(&key, changes, turns);
            })
            .detach();
        }
        for store in terminal.stores.values() {
            store.forget_tracked(terminal_id.as_u64());
        }
        let stores: Vec<Arc<SnapshotStore>> = terminal
            .changes
            .into_iter()
            .map(|changes| changes.store)
            .collect();
        let originals_directory = originals::directory(&self.storage_root(), &key);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(FORGET_CLOSED_TERMINAL_DELAY)
                .await;
            let moved = this
                .read_with(cx, |this, _| this.keys.values().any(|other| *other == key))
                .unwrap_or(true);
            if moved {
                return;
            }
            cx.background_spawn(async move {
                for store in stores {
                    match store.lock() {
                        Ok(lock) => lock.remove_record(&key),
                        Err(error) => log::warn!("failed to forget pending changes: {error:#}"),
                    }
                }
                // SOLO: and what the agent hook kept for the terminal.
                originals::remove_all(&originals_directory);
            })
            .await;
        })
        .detach();
    }

    /// SOLO: What the terminal's agent changed that the user hasn't
    /// accepted, in the folder it worked in last (G59).
    pub(crate) fn pending_changes(&self, terminal: EntityId) -> Option<&PendingChanges> {
        self.terminals.get(&terminal)?.current_changes()
    }

    /// SOLO: The terminal's pending changes in the store at `store_dir`.
    pub(crate) fn pending_changes_in(
        &self,
        terminal: EntityId,
        store_dir: &Path,
    ) -> Option<&PendingChanges> {
        self.terminals.get(&terminal)?.changes_in(store_dir)
    }

    /// SOLO: How many files have changes to review, in all the folders the
    /// terminal's agent worked in.
    pub(crate) fn pending_file_count(&self, terminal: EntityId) -> usize {
        self.terminals.get(&terminal).map_or(0, |terminal| {
            terminal
                .changes
                .iter()
                .map(|changes| changes.pending.len() + changes.unrecorded.len())
                .sum()
        })
    }

    /// SOLO: The terminal's turns under way or ending, whose files are
    /// locked.
    pub(crate) fn active_turns(&self, terminal: EntityId) -> Vec<ActiveTurn> {
        let Some(turns) = self.terminals.get(&terminal) else {
            return Vec::new();
        };
        let running = turns.pending.as_ref().map(|pending| ActiveTurn {
            number: pending.number,
            before: match pending.snapshot.peek() {
                Some(Ok(started)) => Some((started.store.clone(), started.before.clone())),
                _ => None,
            },
            edited: turns.reports_edits.then(|| pending.edited.clone()),
        });
        running
            .into_iter()
            .chain(turns.ending.iter().cloned())
            .collect()
    }

    /// SOLO: The input to update the pending changes at the end of turn
    /// `number`: those in the turn's folder. Other folders' are left as
    /// they are.
    fn turn_end_input(
        &mut self,
        terminal_id: EntityId,
        started: &StartedTurn,
        after: &TreeId,
        number: usize,
        started_at: time::OffsetDateTime,
        changed: &[ChangedFile],
    ) -> Option<(
        Option<String>,
        BTreeMap<String, PendingFile>,
        pending::TurnEnd,
    )> {
        let terminal = self.terminals.get_mut(&terminal_id)?;
        let auto_keep = terminal.reviews_open == 0;
        let existing = terminal.changes_in(started.store.store_dir());
        let files = existing
            .map(|changes| changes.files.clone())
            .unwrap_or_default();
        if files.is_empty() && changed.is_empty() && existing.is_none() {
            return None;
        }
        if !auto_keep && !files.is_empty() {
            terminal.auto_keep_due = true;
        }
        let store_dir = started.store.store_dir().to_path_buf();
        let mut reviewed = BTreeMap::new();
        terminal.reviewed_during_turn.retain(|(dir, path, file)| {
            if *dir == store_dir {
                // The last the review left it.
                reviewed.insert(path.clone(), file.clone());
                false
            } else {
                true
            }
        });
        Some((
            terminal.key.clone(),
            files,
            pending::TurnEnd {
                store: started.store.clone(),
                before: started.before.clone(),
                after: after.clone(),
                number,
                started_at: SystemTime::from(started_at),
                changed: changed.to_vec(),
                auto_keep,
                reviewed,
            },
        ))
    }

    /// SOLO: Turn `number`'s end is recorded: its files aren't locked
    /// anymore.
    fn turn_ended(&mut self, terminal_id: EntityId, number: usize, cx: &mut Context<Self>) {
        if let Some(terminal) = self.terminals.get_mut(&terminal_id) {
            let before = terminal.ending.len();
            terminal.ending.retain(|ending| ending.number != number);
            if terminal.ending.len() != before {
                cx.notify();
            }
        }
    }

    /// SOLO: A turn's end made `files` of the pending changes it was given
    /// (`input`): the files the review changed meanwhile, which the turn
    /// didn't, stay as the review left them (G59).
    fn with_review_meanwhile(
        &self,
        terminal_id: EntityId,
        store: &SnapshotStore,
        input: &BTreeMap<String, PendingFile>,
        changed: &[String],
        files: BTreeMap<String, PendingFile>,
    ) -> BTreeMap<String, PendingFile> {
        match self
            .terminals
            .get(&terminal_id)
            .and_then(|terminal| terminal.changes_in(store.store_dir()))
        {
            Some(current) => pending::keep_review_changes(input, &current.files, changed, files),
            None => files,
        }
    }

    /// SOLO: The terminal's pending changes in `store` are now `files`:
    /// recorded, and views reload them. It's the folder its agent worked in
    /// last.
    fn set_pending_files(
        &mut self,
        terminal_id: EntityId,
        key: Option<String>,
        store: Arc<SnapshotStore>,
        directory: &Path,
        files: BTreeMap<String, PendingFile>,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        if terminal.key.is_none() {
            terminal.key = key;
        }
        let used = terminal.next_use();
        let pending = files.keys().cloned().collect();
        match terminal.changes_in_mut(store.store_dir()) {
            Some(changes) => {
                changes.directory = directory.to_path_buf();
                changes.files = files;
                changes.pending = pending;
                changes.revision += 1;
                changes.used = used;
            }
            None => terminal.changes.push(PendingChanges {
                store,
                directory: directory.to_path_buf(),
                files,
                pending,
                trees: Vec::new(),
                revision: 1,
                used,
                save_error: None,
                unsent: Unsent::default(),
                unrecorded: Vec::new(),
                unrecorded_history: Vec::new(),
            }),
        }
        self.save_pending(terminal_id, cx);
        self.watch_pending_files(terminal_id, cx);
        cx.notify();
    }

    /// SOLO: The review changed some of the terminal's pending files in the
    /// store at `store_dir`: each `(path, file, whether it still has
    /// changes to review)`; `None` forgets one (G59). Views don't reload
    /// for it.
    pub(crate) fn update_pending_files(
        &mut self,
        terminal_id: EntityId,
        store_dir: &Path,
        updates: Vec<(String, Option<PendingFile>, bool)>,
        cx: &mut Context<Self>,
    ) {
        let turn_under_way = !self.active_turns(terminal_id).is_empty();
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        if turn_under_way {
            for (path, file, _) in &updates {
                // Gone from the pending changes: accepted, or a created file
                // rejected (gone, as accepted).
                let file = file.clone().unwrap_or(PendingFile {
                    accepted: pending::Version::Absent,
                    left: pending::Version::Absent,
                    first_turn: 0,
                    since: None,
                    while_closed: None,
                });
                terminal
                    .reviewed_during_turn
                    .push((store_dir.to_path_buf(), path.clone(), file));
            }
        }
        let Some(changes) = terminal.changes_in_mut(store_dir) else {
            return;
        };
        for (path, file, pending) in updates {
            match file {
                Some(file) if !file.is_accepted() || pending => {
                    changes.files.insert(path.clone(), file);
                }
                _ => {
                    changes.files.remove(&path);
                }
            }
            if pending {
                changes.pending.insert(path);
            } else {
                changes.pending.remove(&path);
            }
        }
        self.save_pending(terminal_id, cx);
        if let Some(view) = self.terminals.get(&terminal_id).and_then(|t| t.view.clone()) {
            update_tab(&view, cx);
        }
        cx.notify();
    }

    /// SOLO: Puts the terminal's pending files in the store at `store_dir`
    /// back as they were (undoing a rollback, say); views reload them.
    pub(crate) fn replace_pending_files(
        &mut self,
        terminal_id: EntityId,
        store_dir: &Path,
        files: BTreeMap<String, PendingFile>,
        cx: &mut Context<Self>,
    ) {
        let Some(changes) = self
            .terminals
            .get_mut(&terminal_id)
            .and_then(|terminal| terminal.changes_in_mut(store_dir))
        else {
            return;
        };
        changes.pending = files.keys().cloned().collect();
        changes.files = files;
        changes.revision += 1;
        self.save_pending(terminal_id, cx);
        self.refresh_pending(terminal_id, cx);
        cx.notify();
    }

    /// SOLO: Records the terminal's pending changes, a moment from now: the
    /// latest of them, if more come meanwhile. A failed save is shown on
    /// the review page and tried again.
    fn save_pending(&mut self, terminal_id: EntityId, cx: &mut Context<Self>) {
        self.save_pending_after(terminal_id, SAVE_DELAY, cx);
    }

    fn save_pending_after(&mut self, terminal_id: EntityId, delay: Duration, cx: &mut Context<Self>) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        if terminal.key.is_none() {
            return;
        }
        terminal.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let input = this
                .read_with(cx, |this, _| this.save_input(terminal_id))
                .ok()
                .flatten();
            let Some((key, all_changes, turns)) = input else {
                return;
            };
            let results = cx
                .background_spawn(async move { save_all(&key, all_changes, turns) })
                .await;
            this.update(cx, |this, cx| {
                if this.saved(terminal_id, results, cx) {
                    this.save_pending_after(terminal_id, SAVE_RETRY_DELAY, cx);
                }
            })
            .ok();
        }));
    }

    /// SOLO: What to record of the terminal's pending changes: its id, the
    /// changes in each folder, and its turns.
    fn save_input(
        &self,
        terminal_id: EntityId,
    ) -> Option<(String, Vec<PendingChanges>, Vec<(PathBuf, RecordedTurn)>)> {
        let terminal = self.terminals.get(&terminal_id)?;
        Some((
            terminal.key.clone()?,
            terminal.changes.clone(),
            recorded_turns(&terminal.turns),
        ))
    }

    /// SOLO: The terminal's pending changes were recorded: each folder's
    /// trees, or why it failed. Whether any failed.
    fn saved(
        &mut self,
        terminal_id: EntityId,
        results: Vec<(PathBuf, Result<Vec<TreeId>, SharedString>)>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return false;
        };
        let mut failed = false;
        for (store_dir, result) in results {
            let Some(changes) = terminal.changes_in_mut(&store_dir) else {
                continue;
            };
            match result {
                Ok(trees) => {
                    changes.trees = trees;
                    changes.save_error = None;
                }
                Err(error) => {
                    failed = true;
                    changes.save_error = Some(error);
                }
            }
        }
        cx.notify();
        failed
    }

    /// SOLO: Records every terminal's pending changes now, not a moment
    /// from now: Solo is quitting.
    fn save_all_now(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let inputs: Vec<(String, Vec<PendingChanges>, Vec<(PathBuf, RecordedTurn)>)> = self
            .terminals
            .keys()
            .copied()
            .collect::<Vec<_>>()
            .into_iter()
            .filter(|terminal_id| {
                self.terminals
                    .get(terminal_id)
                    .is_some_and(|terminal| terminal.save_task.is_some())
            })
            .filter_map(|terminal_id| self.save_input(terminal_id))
            .collect();
        cx.background_spawn(async move {
            for (key, changes, turns) in inputs {
                save_all(&key, changes, turns);
            }
        })
    }
    /// SOLO: Checks the terminal's pending files again, a moment from now:
    /// which still differ from what's accepted. While no review is open and
    /// no turn is under way, what the user did since is taken in too (see
    /// [`pending::reconcile`]).
    pub(crate) fn refresh_pending(&mut self, terminal_id: EntityId, cx: &mut Context<Self>) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        terminal.refresh_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PENDING_REFRESH_DELAY).await;
            let input = this
                .read_with(cx, |this, _| {
                    let terminal = this.terminals.get(&terminal_id)?;
                    let active = this.active_turns(terminal_id);
                    let take_in = terminal.reviews_open == 0 && active.is_empty();
                    Some((terminal.changes.clone(), active, take_in))
                })
                .ok()
                .flatten();
            let Some((all_changes, active, take_in)) = input else {
                return;
            };
            for changes in all_changes {
                let store = changes.store.clone();
                let files = changes.files.clone();
                let active = active.clone();
                let (files, pending) = cx
                    .background_spawn(async move {
                        let locked = locked_files(&store, files.keys(), &active);
                        pending::reconcile(&store, &files, &locked, take_in)
                    })
                    .await;
                this.update(cx, |this, cx| {
                    let Some(terminal) = this.terminals.get_mut(&terminal_id) else {
                        return;
                    };
                    let Some(current) = terminal.changes_in_mut(changes.store.store_dir()) else {
                        return;
                    };
                    // Changed meanwhile: checked again then.
                    if current.files != changes.files || current.revision != changes.revision {
                        return;
                    }
                    let changed = current.files != files;
                    current.pending = pending;
                    if changed {
                        current.files = files;
                        current.revision += 1;
                        this.save_pending(terminal_id, cx);
                    }
                    if let Some(view) =
                        this.terminals.get(&terminal_id).and_then(|t| t.view.clone())
                    {
                        update_tab(&view, cx);
                    }
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    /// SOLO: Checks the pending files again when they change on disk.
    fn watch_pending_files(&mut self, terminal_id: EntityId, cx: &mut Context<Self>) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        if terminal._watch_files.is_some() {
            return;
        }
        let Some(project) = terminal
            .project
            .as_ref()
            .and_then(|project| project.upgrade())
        else {
            return;
        };
        terminal._watch_files = Some(cx.subscribe(&project, move |this, project, event, cx| {
            let project::Event::WorktreeUpdatedEntries(worktree_id, updates) = event else {
                return;
            };
            let Some(terminal) = this.terminals.get(&terminal_id) else {
                return;
            };
            if terminal.changes.iter().all(|changes| changes.files.is_empty()) {
                return;
            }
            let Some(worktree) = project.read(cx).worktree_for_id(*worktree_id, cx) else {
                return;
            };
            let worktree = worktree.read(cx);
            // By path, not each update against each file.
            let pending: HashSet<String> = terminal
                .changes
                .iter()
                .flat_map(|changes| {
                    changes
                        .files
                        .keys()
                        .map(|path| path_key(&changes.store.abs_path(path)))
                })
                .collect();
            let touched = updates
                .iter()
                .any(|(path, _, _)| pending.contains(&path_key(&worktree.absolutize(path))));
            if touched {
                this.refresh_pending(terminal_id, cx);
            }
        }));
    }

    /// SOLO: A review page of the terminal opened: what earlier turns
    /// changed isn't accepted while it's open.
    pub(crate) fn review_opened(&mut self, terminal_id: EntityId) {
        self.terminals.entry(terminal_id).or_default().reviews_open += 1;
    }

    /// SOLO: A review page of the terminal closed: what was to be accepted
    /// meanwhile is now.
    pub(crate) fn review_closed(&mut self, terminal_id: EntityId, cx: &mut Context<Self>) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        terminal.reviews_open = terminal.reviews_open.saturating_sub(1);
        if terminal.reviews_open > 0 {
            return;
        }
        if std::mem::take(&mut terminal.auto_keep_due) {
            self.auto_keep(terminal_id, cx);
        } else {
            self.refresh_pending(terminal_id, cx);
        }
    }

    /// SOLO: Accepts what only turns before the last finished one changed
    /// (see [`pending::auto_keep`]), as that turn's end would have, in the
    /// folder that turn was in.
    fn auto_keep(&mut self, terminal_id: EntityId, cx: &mut Context<Self>) {
        let Some(terminal) = self.terminals.get(&terminal_id) else {
            return;
        };
        let finished = terminal.finished_turns();
        let Some(last) = terminal
            .turns
            .back()
            .filter(|turn| turn.number == finished)
            .cloned()
        else {
            self.refresh_pending(terminal_id, cx);
            return;
        };
        let Some(changes) = terminal.changes_in(last.store.store_dir()).cloned() else {
            self.refresh_pending(terminal_id, cx);
            return;
        };
        let last = (last.before.clone(), last.after.clone(), last.changed);
        let active = self.active_turns(terminal_id);
        let view = terminal.view.clone();
        cx.spawn(async move |this, cx| {
            let store = changes.store.clone();
            let files = changes.files.clone();
            let kept = cx
                .background_spawn(async move {
                    let locked = locked_files(&store, files.keys(), &active);
                    pending::auto_keep_now(&store, &files, &locked, Some(&last))
                })
                .await;
            this.update(cx, |this, cx| {
                match kept {
                    Ok(files) => {
                        let Some(current) = this
                            .terminals
                            .get_mut(&terminal_id)
                            .and_then(|terminal| terminal.changes_in_mut(changes.store.store_dir()))
                        else {
                            return;
                        };
                        if current.files != changes.files {
                            return;
                        }
                        current.pending = files.keys().cloned().collect();
                        current.files = files;
                        current.revision += 1;
                        this.save_pending(terminal_id, cx);
                        this.refresh_pending(terminal_id, cx);
                    }
                    Err(error) => log::warn!("failed to accept earlier turns' changes: {error:#}"),
                }
                if let Some(view) = &view {
                    update_tab(view, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// SOLO: The files at `paths` (relative to the work tree of the store
    /// at `store_dir`) are accepted as they are now: rolled back, say.
    pub(crate) fn accept_as_they_are(
        &mut self,
        terminal_id: EntityId,
        store_dir: &Path,
        paths: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(changes) = self
            .terminals
            .get(&terminal_id)
            .and_then(|terminal| terminal.changes_in(store_dir))
            .cloned()
        else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let store = changes.store.clone();
            let files = changes.files.clone();
            let updates = cx
                .background_spawn(async move {
                    paths
                        .into_iter()
                        .filter(|path| files.contains_key(path))
                        .map(|path| {
                            let current = pending::current_version(&store, &store.abs_path(&path));
                            let file = files.get(&path).map(|file| PendingFile {
                                accepted: current.clone(),
                                left: current,
                                ..file.clone()
                            });
                            (path, file, false)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |this, cx| {
                let store_dir = changes.store.store_dir();
                this.update_pending_files(terminal_id, store_dir, updates, cx);
                if let Some(changes) = this
                    .terminals
                    .get_mut(&terminal_id)
                    .and_then(|terminal| terminal.changes_in_mut(store_dir))
                {
                    changes.revision += 1;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

/// SOLO: Takes in restored pending files where a turn's end already made
/// some: what the user accepted is the restored files', what the agent left
/// the turn's.
fn merge_restored(
    changes: &mut PendingChanges,
    restored: BTreeMap<String, PendingFile>,
    unsent: Unsent,
) {
    // SOLO: and what wasn't sent to the agent, once.
    for rejection in unsent.rejected {
        if !changes.unsent.rejected.contains(&rejection) {
            changes.unsent.rejected.push(rejection);
        }
    }
    for comment in unsent.comments {
        if !changes.unsent.comments.contains(&comment) {
            changes.unsent.comments.push(comment);
        }
    }
    for (path, restored) in restored {
        match changes.files.get_mut(&path) {
            Some(file) => {
                file.accepted = restored.accepted;
                file.since = restored.since.or(file.since);
                file.while_closed = file.while_closed.take().or(restored.while_closed);
            }
            None => {
                changes.files.insert(path, restored);
            }
        }
    }
    changes.files.retain(|_, file| !file.is_accepted());
    changes.pending = changes.files.keys().cloned().collect();
    changes.revision += 1;
}

/// SOLO: The originals the agent hook kept of files that aren't pending
/// anymore go: a later edit keeps them again.
fn forget_resolved_originals(key: &str, changes: &PendingChanges) {
    if !changes.store.is_recorded() {
        return;
    }
    let Some(storage_root) = changes.store.store_dir().parent() else {
        return;
    };
    originals::forget_resolved(
        &originals::directory(storage_root, key),
        |path| changes.store.relative_path(path),
        |relative| changes.files.contains_key(relative),
        |relative| changes.unrecorded.iter().any(|file| file.path == relative),
    );
}

/// SOLO: `unrecorded` files of a restored record, next to those of the
/// changes in the same folder.
fn merge_unrecorded(changes: &mut PendingChanges, unrecorded: Vec<UnrecordedFile>) {
    merge_history(changes, unrecorded.clone());
    for file in unrecorded {
        if !changes.files.contains_key(&file.path) {
            merge_file(&mut changes.unrecorded, file);
        }
    }
    keep_newest(&mut changes.unrecorded, MAX_UNRECORDED);
}

/// SOLO: Notes `files` in the history of the files listed by name.
fn merge_history(changes: &mut PendingChanges, files: Vec<UnrecordedFile>) {
    for file in files {
        merge_file(&mut changes.unrecorded_history, file);
    }
    keep_newest(&mut changes.unrecorded_history, MAX_UNRECORDED_HISTORY);
}

/// The latest turn that changed a file is the one it's listed by.
fn merge_file(list: &mut Vec<UnrecordedFile>, file: UnrecordedFile) {
    match list.iter_mut().find(|known| known.path == file.path) {
        Some(known) if file.turn >= known.turn => *known = file,
        Some(_) => {}
        None => list.push(file),
    }
}

/// At most `max` files, the latest ones: the oldest go.
fn keep_newest(list: &mut Vec<UnrecordedFile>, max: usize) {
    if list.len() > max {
        list.sort_by_key(|file| file.turn);
        list.drain(..list.len() - max);
    }
}

/// SOLO: Records each folder's pending changes for the terminal `key`:
/// by store, the trees kept, or why it failed.
fn save_all(
    key: &str,
    all_changes: Vec<PendingChanges>,
    turns: Vec<(PathBuf, RecordedTurn)>,
) -> Vec<(PathBuf, Result<Vec<TreeId>, SharedString>)> {
    all_changes
        .into_iter()
        .map(|changes| {
            // SOLO: the turns in its folder.
            let turns: Vec<RecordedTurn> = turns
                .iter()
                .filter(|(store_dir, _)| store_dir == changes.store.store_dir())
                .map(|(_, turn)| turn.clone())
                .collect();
            let result = pending::save(
                &changes.store,
                key,
                &changes.directory,
                &changes.files,
                &turns,
                &changes.unsent,
                &changes.unrecorded,
                &changes.unrecorded_history,
            )
            .inspect(|_| forget_resolved_originals(key, &changes))
            .map_err(|error| {
                log::warn!("failed to record pending changes: {error:#}");
                SharedString::from(format!("{error:#}"))
            });
            (changes.store.store_dir().to_path_buf(), result)
        })
        .collect()
}

/// SOLO: The id of a terminal's view's terminal (`SOLO_TERMINAL_ID`),
/// which outlives Solo with the terminal (G59).
fn terminal_key(view: &TerminalView, cx: &App) -> Option<String> {
    view.terminal
        .read(cx)
        .shell_integration()
        .terminal_id()
        .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()))
        .map(str::to_string)
}

/// SOLO: What a record of pending changes had (see [`restore_pending`]).
struct RestoredRecord {
    store: Arc<SnapshotStore>,
    directory: PathBuf,
    files: BTreeMap<String, PendingFile>,
    /// When the record was written, by order.
    used: usize,
    /// The turns whose snapshots are still there.
    turns: Vec<RecordedTurn>,
    unsent: Unsent,
    unrecorded: Vec<UnrecordedFile>,
    unrecorded_history: Vec<UnrecordedFile>,
}

/// SOLO: The pending changes recorded for the terminal `key`, in each
/// folder its agent worked in: the store, the folder, the files (with what
/// changed while Solo was closed marked as such), when the record was
/// written, newest first, the turns and what wasn't sent to the agent
/// (G59).
fn restore_pending(storage_root: &Path, key: &str) -> Vec<RestoredRecord> {
    let records = SnapshotStore::find_pending_records(storage_root, key);
    let count = records.len();
    let mut restored = Vec::new();
    for (ix, (path, contents)) in records.into_iter().enumerate() {
        let record: pending::Record = match serde_json::from_slice(&contents) {
            Ok(record) => record,
            Err(error) => {
                log::warn!("ignoring the unreadable record {path:?}: {error}");
                continue;
            }
        };
        let Some(store) = SnapshotStore::open(&record.directory, storage_root)
            .context("opening the snapshots")
            .log_err()
        else {
            continue;
        };
        // SOLO: the pending changes of a folder that was recorded file by
        // file are read as such; the next turn judges the folder again.
        if record.recorded_by_file {
            store.record_for_turn();
        }
        if !path.starts_with(store.store_dir()) {
            log::warn!("the record {path:?} isn't in its folder's store");
            continue;
        }
        match pending::load(&store, &record) {
            Ok(files) => {
                let files = pending::changed_while_closed(&store, files);
                let trees: Vec<String> = record
                    .turns
                    .iter()
                    .flat_map(|turn| [turn.before.clone(), turn.after.clone()])
                    .collect();
                let present = store.has_trees(&trees).log_err().unwrap_or_default();
                let turns = record
                    .turns
                    .into_iter()
                    .enumerate()
                    .filter(|(ix, _)| {
                        present.get(2 * ix).copied().unwrap_or(false)
                            && present.get(2 * ix + 1).copied().unwrap_or(false)
                    })
                    .map(|(_, turn)| turn)
                    .collect();
                restored.push(RestoredRecord {
                    store: Arc::new(store),
                    directory: record.directory,
                    files,
                    // Newest first: the folder worked in last counts as used
                    // last.
                    used: count - ix,
                    turns,
                    unsent: record.unsent,
                    unrecorded: record.unrecorded,
                    unrecorded_history: record.unrecorded_history,
                });
            }
            Err(error) => {
                log::warn!("failed to read the pending changes in {path:?}: {error:#}");
                std::fs::remove_file(&path).ok();
            }
        }
    }
    restored
}

/// SOLO: Which of `paths` (relative to `store`'s work tree) a turn under
/// way or ending is changing: those its agent reported editing; for an
/// agent that doesn't report them, those that changed since the turn
/// started; all of them before that's known (G59).
pub(crate) fn locked_files<'a>(
    store: &SnapshotStore,
    paths: impl IntoIterator<Item = &'a String>,
    active: &[ActiveTurn],
) -> BTreeSet<String> {
    let paths: Vec<&String> = paths.into_iter().collect();
    let mut locked = BTreeSet::new();
    for turn in active {
        match (&turn.edited, &turn.before) {
            (Some(edited), _) => {
                let edited: Vec<PathBuf> = edited.iter().map(|path| comparable_path(path)).collect();
                for path in &paths {
                    let abs_path = comparable_path(&store.abs_path(path));
                    if edited.iter().any(|edited| is_same_path(edited, &abs_path)) {
                        locked.insert((*path).clone());
                    }
                }
            }
            (None, None) => locked.extend(paths.iter().map(|path| (*path).clone())),
            (None, Some((turn_store, before))) => {
                if turn_store.store_dir() != store.store_dir() {
                    continue;
                }
                let objects: Vec<String> = paths
                    .iter()
                    .map(|path| format!("{before}:{path}"))
                    .collect();
                let Ok(versions) = pending::load_versions(store, &objects) else {
                    locked.extend(paths.iter().map(|path| (*path).clone()));
                    continue;
                };
                for (path, before) in paths.iter().zip(versions) {
                    if pending::current_version(store, &store.abs_path(path)) != before {
                        locked.insert((*path).clone());
                    }
                }
            }
        }
    }
    locked
}

/// SOLO: `path` as the file system spells it (whatever the case, or 8.3
/// names, it was given in), to compare; a file that's gone by its directory.
fn comparable_path(path: &Path) -> PathBuf {
    if let Ok(path) = std::fs::canonicalize(path) {
        return path;
    }
    match (path.parent().map(std::fs::canonicalize), path.file_name()) {
        (Some(Ok(parent)), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    }
}

/// SOLO: A path to compare by, as [`is_same_path`] does.
fn path_key(path: &Path) -> String {
    if cfg!(windows) {
        let text = path.to_string_lossy().replace('/', "\\").to_lowercase();
        text.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(text)
    } else {
        path.to_string_lossy().into_owned()
    }
}

/// SOLO: Whether two absolute paths name the same file, as reported (by an
/// agent) and as built from a snapshot: on Windows, whatever the case and
/// separators.
fn is_same_path(left: &Path, right: &Path) -> bool {
    if cfg!(windows) {
        let key = |path: &Path| {
            let text = path.to_string_lossy().replace('/', "\\").to_lowercase();
            text.strip_prefix(r"\\?\")
                .map(str::to_string)
                .unwrap_or(text)
        };
        key(left) == key(right)
    } else {
        left == right
    }
}

/// SOLO: The time a Codex turn's patches count in, in ms since the epoch.
#[derive(Clone, Copy, Debug)]
struct CodexWindow {
    from_ms: i64,
    to_ms: i64,
}

fn unix_ms(time: time::OffsetDateTime) -> i64 {
    (time.unix_timestamp_nanos() / 1_000_000) as i64
}

/// SOLO: Turns as they're recorded, with their stores (G59).
fn recorded_turns(turns: &VecDeque<AgentTurn>) -> Vec<(PathBuf, RecordedTurn)> {
    turns
        .iter()
        .map(|turn| (turn.store.store_dir().to_path_buf(), turn.recorded()))
        .collect()
}

impl AgentTurn {
    /// SOLO: As it's recorded with the pending changes (G59).
    fn recorded(&self) -> RecordedTurn {
        RecordedTurn {
            number: self.number,
            started_at: unix_ms(self.started_at),
            directory: self.directory.clone(),
            prompt: self.prompt.clone(),
            before: self.before.clone(),
            after: self.after.clone(),
            before_large: self.before_large.to_vec(),
            changed: self.changed.clone(),
            attributed: self.attributed,
            others: self.others.clone(),
            edited_before_snapshot: self.edited_before_snapshot.clone(),
            diagnostics: Some(self.diagnostics.clone()),
            large_files: self.large_files.clone(),
            created: self.created.clone(),
            recorded: self.recorded,
        }
    }

    /// SOLO: A turn recorded in `store`'s record of pending changes.
    fn from_record(turn: RecordedTurn, store: Arc<SnapshotStore>) -> Option<Self> {
        let started_at = time::OffsetDateTime::from_unix_timestamp_nanos(
            i128::from(turn.started_at) * 1_000_000,
        )
        .ok()?
        .to_offset(now().offset());
        Some(AgentTurn {
            number: turn.number,
            started_at,
            directory: turn.directory,
            prompt: turn.prompt,
            store,
            before: turn.before,
            before_large: Arc::new(turn.before_large),
            after: turn.after,
            changed: turn.changed,
            attributed: turn.attributed,
            others: turn.others,
            edited_before_snapshot: turn.edited_before_snapshot,
            // Not checked when Solo closed: not anymore.
            diagnostics: match turn.diagnostics {
                Some(TurnDiagnostics::Checking) | None => TurnDiagnostics::Unchecked,
                Some(diagnostics) => diagnostics,
            },
            large_files: turn.large_files,
            created: turn.created,
            recorded: turn.recorded,
        })
    }
}

/// SOLO: The files Codex session `session`'s patches edited in `window`, as
/// its log events said, absolute (against `directory`, where it works);
/// `None` if its events don't come to Solo (say, the user's own telemetry
/// replaced Solo's), so they can't tell.
fn codex_edits(session: &str, window: CodexWindow, directory: &Path) -> Option<Vec<PathBuf>> {
    let receiver = agent_sessions::codex_otel::running_receiver()?;
    if !receiver.knows(session) {
        return None;
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for edit in receiver.edits(session, window.from_ms, window.to_ms) {
        let path = Path::new(&edit.path);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            directory.join(path)
        };
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Some(paths)
}

fn update_tab(terminal_view: &WeakEntity<TerminalView>, cx: &mut App) {
    terminal_view
        .update(cx, |_, cx| cx.emit(ItemEvent::UpdateTab))
        .ok();
}

fn now() -> time::OffsetDateTime {
    let offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    time::OffsetDateTime::now_utc().to_offset(offset)
}

/// Why a turn has no snapshot, to tell the user; logs the error.
fn snapshot_unavailable_reason(error: &anyhow::Error) -> SharedString {
    let chinese = util::i18n::is_chinese();
    match error.downcast_ref::<SnapshotUnavailable>() {
        Some(SnapshotUnavailable::TooManyFiles { limit, .. }) => {
            log::info!("no snapshot for an agent turn: {error:#}");
            if chinese {
                format!("不是 git 仓库，且超过 {limit} 个文件").into()
            } else {
                format!("Not a git repository, and more than {limit} files").into()
            }
        }
        Some(SnapshotUnavailable::TooBroad(_)) => {
            log::info!("no snapshot for an agent turn: {error:#}");
            util::i18n::tr(
                "The folder is a whole drive or your home folder",
                "这个文件夹是整个磁盘或你的用户主目录",
            )
            .into()
        }
        Some(SnapshotUnavailable::NotLocal(_)) => {
            log::info!("no snapshot for an agent turn: {error:#}");
            util::i18n::tr(
                "The folder isn't on a local drive",
                "这个文件夹不在本地磁盘上",
            )
            .into()
        }
        None => {
            log::error!("failed to snapshot for an agent turn: {error:#}");
            util::i18n::tr("The snapshot failed (see the log)", "快照失败（详见日志）").into()
        }
    }
}

/// Notes the files in `directory` that `updates` changed, leaving out ignored
/// ones.
fn watch_changes(
    changes: &mut WatchedChanges,
    directory: &Path,
    worktree: &Worktree,
    updates: &UpdatedEntriesSet,
) {
    for (path, entry_id, change) in updates.iter() {
        let change = match change {
            PathChange::Added => FileChange::Added,
            PathChange::Updated | PathChange::AddedOrUpdated => FileChange::Modified,
            PathChange::Removed => FileChange::Deleted,
            PathChange::Loaded => continue,
        };
        if change == FileChange::Deleted {
            if worktree.is_path_ignored(path) {
                continue;
            }
        } else if !worktree
            .entry_for_id(*entry_id)
            .is_some_and(|entry| entry.is_file() && !entry.is_ignored)
        {
            continue;
        }
        let abs_path = worktree.absolutize(path);
        if !is_within(&abs_path, directory) {
            continue;
        }
        let previous = changes.files.get(&abs_path).copied();
        let change = match (previous, change) {
            // Created and deleted within the turn.
            (Some(FileChange::Added), FileChange::Deleted) => {
                changes.files.remove(&abs_path);
                continue;
            }
            (Some(FileChange::Added), _) => FileChange::Added,
            (Some(FileChange::Deleted), FileChange::Added) => FileChange::Modified,
            (_, change) => change,
        };
        if previous.is_none() && changes.files.len() >= MAX_WATCHED_FILES {
            changes.more = true;
            continue;
        }
        changes.files.insert(abs_path, change);
    }
}

/// SOLO: Whether a folder that couldn't be snapshotted is to have the files
/// its agent edits recorded one by one instead: any folder that can be
/// snapshotted in principle (not a drive, a home folder or a network share).
fn records_by_file(error: &anyhow::Error) -> bool {
    !matches!(
        error.downcast_ref::<SnapshotUnavailable>(),
        Some(SnapshotUnavailable::TooBroad(_) | SnapshotUnavailable::NotLocal(_))
    )
}

/// SOLO: What a turn that started with `started`'s snapshot (of the files
/// with pending changes) begins with in a folder too big to snapshot: that,
/// and the files the agent hook kept before the agent first edited them
/// (read into the store, and tracked from now on). With them, the files the
/// agent edited that nothing was kept of.
fn prepare_recorded_turn(
    started: &StartedTurn,
    edited: &[PathBuf],
    originals_directory: Option<&Path>,
    (started_ms, ended_ms): (u64, u64),
    owner: u64,
) -> anyhow::Result<(
    TreeId,
    Vec<PathBuf>,
    Vec<String>,
    Vec<String>,
    Vec<originals::Original>,
)> {
    let store = &started.store;
    let originals = originals_directory
        .map(|directory| {
            originals::read_between(directory, started_ms, ended_ms, |path| {
                store.relative_path(path).is_some()
            })
        })
        .unwrap_or_default();
    let mut copies = Vec::new();
    let mut recorded = Vec::new();
    let mut created = Vec::new();
    let mut taken = Vec::new();
    let mut skipped: Vec<PathBuf> = Vec::new();
    for original in originals.iter().filter(|original| !original.ingested) {
        let Some(relative) = store.relative_path(&original.path) else {
            continue;
        };
        match &original.kept {
            originals::Kept::File(copy) => {
                copies.push((relative.clone(), copy.clone()));
                recorded.push(relative);
            }
            originals::Kept::Absent => {
                created.push(relative.clone());
                recorded.push(relative);
            }
            // Nothing was kept, but the note stays (read) until the file's
            // entry in the list by name is dealt with.
            originals::Kept::Skipped => skipped.push(original.path.clone()),
        }
        taken.push(original);
    }
    // What the hook kept is the file before that edit: more exact than the
    // snapshot at the start, which may have been taken after it, or after a
    // turn that failed.
    let before = store.tree_with_originals(&started.before, &copies)?;
    let at_start: Vec<String> = store
        .tree_entries(&started.before)?
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    // Not marked read here: the turn's end marks them once its pending
    // changes are recorded (the snapshot after this can still fail).
    let taken: Vec<originals::Original> = taken.into_iter().cloned().collect();
    store.track(owner, recorded.into_iter().chain(at_start));
    let tracked_paths = store.tracked_of(owner);
    let tracked: HashSet<String> = tracked_paths.iter().cloned().collect();
    // The files nothing was kept of, also when a turn that failed left the note.
    let unrecorded = edited
        .iter()
        .chain(&skipped)
        .filter(|path| {
            store
                .relative_path(path)
                .is_some_and(|relative| !tracked.contains(&relative))
        })
        .cloned()
        .collect();
    Ok((before, unrecorded, created, tracked_paths, taken))
}

/// SOLO: The snapshot a turn's end takes: of the files its recording
/// registered, when it's recorded file by file.
fn snapshot_at_end(
    started: &StartedTurn,
    owner: u64,
) -> anyhow::Result<(TreeId, Vec<snapshot::LargeFile>)> {
    if started.recorded {
        started.store.snapshot_files(started.paths.clone())
    } else {
        started.store.snapshot_owned(owner, false)
    }
}

/// SOLO: The files a turn changed in a folder too big to snapshot that
/// nothing was kept of from before: those the agent edited
/// (`unrecorded_edits`) and those the project saw change (`watched`: by
/// commands, builds or the user), except the ones with a diff.
fn unrecorded_files(
    store: &SnapshotStore,
    owner: u64,
    unrecorded_edits: &[PathBuf],
    watched: Option<WatchedChanges>,
    recorded: &HashSet<String>,
) -> Vec<ChangedFile> {
    let tracked: HashSet<String> = store.tracked_of(owner).into_iter().collect();
    let skip = |relative: &String| tracked.contains(relative) || recorded.contains(relative);
    let mut files: BTreeMap<String, FileChange> = BTreeMap::new();
    if let Some(watched) = watched {
        for (path, change) in changed_files(watched.files) {
            if let Some(relative) = store.relative_path(&path)
                && !skip(&relative)
            {
                files.insert(relative, change);
            }
        }
    }
    for path in unrecorded_edits {
        if let Some(relative) = store.relative_path(path)
            && !skip(&relative)
        {
            let change = if path.exists() {
                FileChange::Modified
            } else {
                FileChange::Deleted
            };
            files.entry(relative).or_insert(change);
        }
    }
    files
        .into_iter()
        .take(MAX_UNRECORDED)
        .map(|(path, change)| ChangedFile { path, change })
        .collect()
}

/// The files of a turn's noted changes: removed directories, which removed
/// files inside them, left out.
fn changed_files(files: BTreeMap<PathBuf, FileChange>) -> Vec<(PathBuf, FileChange)> {
    let mut changed: Vec<(PathBuf, FileChange)> = files.into_iter().collect();
    // Sorted by path, so a directory comes right before what was in it.
    let removed_directories: Vec<usize> = changed
        .windows(2)
        .enumerate()
        .filter(|(_, pair)| {
            pair[0].1 == FileChange::Deleted
                && pair[1].1 == FileChange::Deleted
                && pair[1].0.starts_with(&pair[0].0)
        })
        .map(|(ix, _)| ix)
        .collect();
    for ix in removed_directories.into_iter().rev() {
        changed.remove(ix);
    }
    changed
}

/// Whether `path` is in `directory`; on Windows, whatever their case.
fn is_within(path: &Path, directory: &Path) -> bool {
    if path.starts_with(directory) {
        return true;
    }
    if cfg!(windows) {
        let lowercase = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
        lowercase(path).starts_with(lowercase(directory))
    } else {
        false
    }
}

impl TerminalView {
    /// Where the agent running in this terminal works: where it said in its
    /// reports, else where the shell was when it started it. A turn keeps the
    /// directory it started in.
    pub(crate) fn agent_working_directory(&self, cx: &App) -> Option<PathBuf> {
        if let Some(directory) = self.agent_reported_directory() {
            return Some(directory.clone());
        }
        let terminal = self.terminal.read(cx);
        terminal
            .shell_integration()
            .blocks()
            .iter()
            .rev()
            .find(|block| block.is_running())
            .and_then(|block| block.working_directory.clone())
            .or_else(|| terminal.shell_integration().working_directory().cloned())
            .or_else(|| terminal.working_directory())
    }
}

/// The entry on an agent terminal's tab to review what it changed: how many
/// files have changes the user hasn't accepted (SOLO, G59).
pub(crate) fn render_tab_entry(view: &TerminalView, cx: &App) -> Option<AnyElement> {
    let terminal_view = view.self_handle.upgrade()?;
    let terminal_id = terminal_view.entity_id();
    let turns = AgentTurns::try_global(cx)?.read(cx);
    let count = turns.pending_file_count(terminal_id);
    if count == 0 {
        let turn = turns.offered_unsnapshotted_turn(terminal_id)?;
        return Some(render_unsnapshotted_tab_entry(terminal_view, turn.clone()));
    }
    // Only the count, as designed: what the last turn did to the errors is
    // on the review page.
    let label = pending_files_label(count);
    // As the title bar's update button: a pill of the accent color.
    let tint = cx.theme().colors().text_accent;
    Some(
        h_flex()
            .id(("agent-pending-changes", terminal_id.as_u64() as usize))
            .flex_none()
            .h(rems_from_px(20_f32))
            .pl(rems_from_px(6_f32))
            .pr(rems_from_px(8_f32))
            .gap(rems_from_px(4_f32))
            .rounded_full()
            .border_1()
            .bg(tint.opacity(0.14))
            .border_color(tint.opacity(0.28))
            .hover(move |style| style.bg(tint.opacity(0.18)).border_color(tint.opacity(0.40)))
            .cursor_pointer()
            .child(
                Icon::new(IconName::Diff)
                    .size(IconSize::XSmall)
                    .color(Color::Accent),
            )
            .child(Label::new(label).size(LabelSize::XSmall))
            .tooltip(Tooltip::text(util::i18n::tr(
                "Review the agent's changes you haven't accepted",
                "审阅 agent 还没被认可的改动",
            )))
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                let Some(workspace) = terminal_view.read(cx).workspace.upgrade() else {
                    return;
                };
                AgentTurnReview::open(terminal_view.clone(), workspace, window, cx);
            })
            .into_any_element(),
    )
}

/// SOLO: "N files to review" (G59).
fn pending_files_label(count: usize) -> String {
    if util::i18n::is_chinese() {
        format!("{count} 个文件待审")
    } else if count == 1 {
        "1 file to review".to_string()
    } else {
        format!("{count} files to review")
    }
}

fn changed_files_label(count: usize, more: bool) -> String {
    let more = if more { "+" } else { "" };
    if util::i18n::is_chinese() {
        format!("{count}{more} 个文件已修改")
    } else if count == 1 && more.is_empty() {
        "1 file changed".to_string()
    } else {
        format!("{count}{more} files changed")
    }
}

/// The entry on the tab of a terminal whose last turn couldn't be
/// snapshotted: a menu of the files it changed, which opens them.
fn render_unsnapshotted_tab_entry(
    terminal_view: Entity<TerminalView>,
    turn: Arc<UnsnapshottedTurn>,
) -> AnyElement {
    let terminal_id = terminal_view.entity_id();
    let label = changed_files_label(turn.changed.len(), turn.more);
    PopoverMenu::new(("agent-turn-files", terminal_id.as_u64() as usize))
        .trigger_with_tooltip(
            Button::new(
                ("agent-turn-file-list", terminal_id.as_u64() as usize),
                label,
            )
            .style(ButtonStyle::Tinted(ui::TintColor::Accent))
            .label_size(LabelSize::XSmall),
            Tooltip::text(util::i18n::tr(
                "The files the agent changed in its last turn",
                "agent 本轮改动的文件",
            )),
        )
        .menu(move |window, cx| {
            let workspace = terminal_view.read(cx).workspace.clone();
            Some(unsnapshotted_turn_menu(
                &turn,
                terminal_view.downgrade(),
                workspace,
                window,
                cx,
            ))
        })
        .into_any_element()
}

fn unsnapshotted_turn_menu(
    turn: &UnsnapshottedTurn,
    terminal_view: WeakEntity<TerminalView>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    let chinese = util::i18n::is_chinese();
    ContextMenu::build(window, cx, |mut menu, _, _| {
        menu = menu
            .header(util::i18n::tr(
                "No diff or roll back for this turn",
                "这一轮没有差异和回滚",
            ))
            .label(turn.reason.clone())
            .separator();
        for (abs_path, change) in turn.changed.iter().take(MAX_LISTED_FILES) {
            let relative = abs_path
                .strip_prefix(&turn.directory)
                .unwrap_or(abs_path)
                .to_string_lossy()
                .into_owned();
            let marker = match change {
                FileChange::Added => "A",
                FileChange::Modified => "M",
                FileChange::Deleted => "D",
            };
            let label = format!("{marker}  {relative}");
            if *change == FileChange::Deleted {
                menu = menu.label(label);
                continue;
            }
            let abs_path = abs_path.clone();
            let workspace = workspace.clone();
            menu = menu.entry(label, None, move |window, cx| {
                workspace
                    .update(cx, |workspace, cx| {
                        workspace
                            .open_abs_path(
                                abs_path.clone(),
                                workspace::OpenOptions::default(),
                                window,
                                cx,
                            )
                            .detach_and_log_err(cx);
                    })
                    .ok();
            });
        }
        let unlisted = turn.changed.len().saturating_sub(MAX_LISTED_FILES);
        if unlisted > 0 || turn.more {
            let more = if turn.more { "+" } else { "" };
            menu = menu.label(if chinese {
                format!("还有 {unlisted}{more} 个文件")
            } else {
                format!("and {unlisted}{more} more files")
            });
        }
        menu.separator()
            .entry(util::i18n::tr("Dismiss", "忽略"), None, move |_, cx| {
                AgentTurns::global(cx).update(cx, |turns, cx| {
                    turns.dismiss_offer(terminal_view.entity_id(), cx)
                });
                update_tab(&terminal_view, cx);
            })
    })
}

impl AgentTurns {
    /// SOLO: Whether the terminal has turns or pending changes to review,
    /// or something for its agent the review hasn't sent.
    pub(crate) fn has_something_to_review(&self, terminal: EntityId) -> bool {
        self.turns(terminal).next().is_some()
            || self.pending_file_count(terminal) > 0
            || !self.unsent(terminal).is_empty()
    }

    /// SOLO: What the review hasn't sent the terminal's agent yet, in all
    /// the folders it worked in (G59).
    pub(crate) fn unsent(&self, terminal: EntityId) -> Unsent {
        let mut unsent = Unsent::default();
        if let Some(terminal) = self.terminals.get(&terminal) {
            for changes in &terminal.changes {
                unsent
                    .rejected
                    .extend(changes.unsent.rejected.iter().cloned());
                unsent
                    .comments
                    .extend(changes.unsent.comments.iter().cloned());
            }
        }
        unsent
    }

    /// SOLO: Hunks of the pending changes in the store at `store_dir` were
    /// rejected, to tell the agent. Whether there are such pending changes
    /// to keep them with.
    pub(crate) fn add_rejections(
        &mut self,
        terminal_id: EntityId,
        store_dir: &Path,
        rejected: Vec<Rejection>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(changes) = self
            .terminals
            .get_mut(&terminal_id)
            .and_then(|terminal| terminal.changes_in_mut(store_dir))
        else {
            return false;
        };
        // SOLO: each once.
        for rejection in rejected {
            if !changes.unsent.rejected.contains(&rejection) {
                changes.unsent.rejected.push(rejection);
            }
        }
        self.save_pending(terminal_id, cx);
        cx.notify();
        true
    }

    /// SOLO: The review comments not sent to the agent are now `comments`,
    /// kept with the pending changes in the store at `store_dir`.
    pub(crate) fn set_unsent_comments(
        &mut self,
        terminal_id: EntityId,
        store_dir: &Path,
        comments: Vec<ReviewComment>,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        if terminal.changes_in(store_dir).is_none() {
            return;
        }
        let mut changed = false;
        for changes in &mut terminal.changes {
            let wanted = if changes.store.store_dir() == store_dir {
                comments.clone()
            } else {
                Vec::new()
            };
            if changes.unsent.comments != wanted {
                changes.unsent.comments = wanted;
                changed = true;
            }
        }
        if changed {
            self.save_pending(terminal_id, cx);
            cx.notify();
        }
    }

    /// SOLO: Takes what wasn't sent to the terminal's agent: it's being sent.
    pub(crate) fn take_unsent(&mut self, terminal_id: EntityId, cx: &mut Context<Self>) -> Unsent {
        let unsent = self.unsent(terminal_id);
        if unsent.is_empty() {
            return unsent;
        }
        if let Some(terminal) = self.terminals.get_mut(&terminal_id) {
            for changes in &mut terminal.changes {
                changes.unsent = Unsent::default();
            }
        }
        self.save_pending(terminal_id, cx);
        cx.notify();
        unsent
    }

    /// SOLO: When the terminal's agent last changed something to review.
    fn last_change(&self, terminal: EntityId) -> Option<time::OffsetDateTime> {
        self.turns(terminal)
            .last()
            .map(|turn| turn.started_at)
            .or_else(|| {
                (self.pending_file_count(terminal) > 0)
                    .then_some(time::OffsetDateTime::UNIX_EPOCH)
            })
    }
}

/// Whether a terminal has recorded turns or pending changes to review.
pub(crate) fn has_turns(view: &TerminalView, cx: &App) -> bool {
    let Some(turns) = AgentTurns::try_global(cx) else {
        return false;
    };
    view.self_handle
        .upgrade()
        .is_some_and(|view| turns.read(cx).has_something_to_review(view.entity_id()))
}

fn review_agent_turn(
    workspace: &mut Workspace,
    _: &ReviewAgentTurn,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(turns) = AgentTurns::try_global(cx).cloned() else {
        return;
    };
    let has_turns = |view: &Entity<TerminalView>, cx: &App| {
        turns.read(cx).has_something_to_review(view.entity_id())
    };
    let active = workspace
        .active_item_as::<TerminalView>(cx)
        .or_else(|| {
            let panel = workspace.panel::<TerminalPanel>(cx)?;
            panel
                .read(cx)
                .active_pane
                .read(cx)
                .active_item()?
                .downcast::<TerminalView>()
        })
        .filter(|view| has_turns(view, cx));
    // Otherwise the terminal whose last turn was the latest.
    let terminal_view = active.or_else(|| {
        let mut views = workspace
            .items_of_type::<TerminalView>(cx)
            .collect::<Vec<_>>();
        if let Some(panel) = workspace.panel::<TerminalPanel>(cx) {
            for pane in panel.read(cx).center.panes() {
                views.extend(pane.read(cx).items_of_type::<TerminalView>());
            }
        }
        views
            .into_iter()
            .filter_map(|view| {
                let changed_at = turns.read(cx).last_change(view.entity_id())?;
                Some((changed_at, view))
            })
            .max_by_key(|(changed_at, _)| *changed_at)
            .map(|(_, view)| view)
    });
    let Some(terminal_view) = terminal_view else {
        return;
    };
    let workspace_entity = cx.entity();
    window.defer(cx, move |window, cx| {
        AgentTurnReview::open(terminal_view, workspace_entity, window, cx);
    });
}

/// The prompt of the latest Claude Code session in `directory`, from its
/// transcript, if it was written since `since`.
fn last_claude_prompt(directory: &Path, since: time::OffsetDateTime) -> Option<String> {
    let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".claude")))?;
    let project_dir = config_dir
        .join("projects")
        .join(claude_project_name(directory));
    let since = std::time::SystemTime::from(since);
    let transcript = std::fs::read_dir(project_dir)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if path
                .extension()
                .is_none_or(|extension| extension != "jsonl")
            {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            (modified >= since).then_some((modified, path))
        })
        .max_by_key(|(modified, _)| *modified)?
        .1;
    let tail = read_tail(&transcript, 256 * 1024).ok()?;
    last_prompt_in_transcript(&tail)
}

/// How Claude Code names the directory of a project's transcripts.
fn claude_project_name(directory: &Path) -> String {
    directory
        .to_string_lossy()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect()
}

fn read_tail(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(max_bytes)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The last `last-prompt` record of a Claude Code transcript.
fn last_prompt_in_transcript(transcript: &str) -> Option<String> {
    transcript.lines().rev().find_map(|line| {
        if !line.contains("\"last-prompt\"") {
            return None;
        }
        let record: serde_json::Value = serde_json::from_str(line).ok()?;
        if record.get("type")?.as_str()? != "last-prompt" {
            return None;
        }
        let prompt = record.get("lastPrompt")?.as_str()?.trim();
        (!prompt.is_empty()).then(|| prompt.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[allow(clippy::disallowed_methods, reason = "test setup")]
    fn git(directory: &Path, args: &[&str]) {
        let output = util::command::new_std_command("git")
            .current_dir(directory)
            .args(["-c", "user.name=Solo", "-c", "user.email=solo@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}");
    }

    #[gpui::test]
    async fn test_turns_record_what_changed(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let repository = temp.path().join("repo");
        std::fs::create_dir_all(&repository).unwrap();
        git(&repository, &["init", "--quiet"]);
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(repository.join(name), "before\n").unwrap();
        }
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "--quiet", "-m", "initial"]);

        let terminal_view = cx.add_window(|window, cx| {
            let terminal = cx.new(|cx| {
                terminal::TerminalBuilder::new_display_only(
                    Default::default(),
                    terminal::terminal_settings::AlternateScroll::On,
                    None,
                    0,
                    cx.background_executor(),
                    util::paths::PathStyle::local(),
                )
                .subscribe(cx)
            });
            TerminalView::new(
                terminal,
                WeakEntity::new_invalid(),
                None,
                WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        let terminal_view = terminal_view.root(cx).unwrap();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(temp.path().join("storage"))
        });
        let terminal_id = terminal_view.entity_id();
        let run_turn = |edit: &dyn Fn(), cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(repository.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
            edit();
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        };

        // A turn that changes three files, one that changes none, and one more.
        run_turn(
            &|| {
                std::fs::write(repository.join("a.txt"), "first\n").unwrap();
                std::fs::remove_file(repository.join("b.txt")).unwrap();
                std::fs::write(repository.join("new.txt"), "new\n").unwrap();
            },
            cx,
        );
        run_turn(&|| {}, cx);
        run_turn(
            &|| std::fs::write(repository.join("c.txt"), "second\n").unwrap(),
            cx,
        );

        turns.read_with(cx, |turns, _| {
            let recorded: Vec<(usize, Vec<String>)> = turns
                .turns(terminal_id)
                .map(|turn| {
                    let mut paths: Vec<String> =
                        turn.changed.iter().map(|file| file.path.clone()).collect();
                    paths.sort();
                    (turn.number, paths)
                })
                .collect();
            assert_eq!(
                recorded,
                vec![
                    (
                        1,
                        vec![
                            "a.txt".to_string(),
                            "b.txt".to_string(),
                            "new.txt".to_string()
                        ]
                    ),
                    (3, vec!["c.txt".to_string()]),
                ]
            );
            assert_eq!(
                turns.offered_turn(terminal_id).map(|turn| turn.number),
                Some(3)
            );
        });

        // Rolling back to before the first turn, and undoing it.
        let first = turns.read_with(cx, |turns, _| turns.turn(terminal_id, 1).cloned().unwrap());
        let restored = first.store.restore(&first.before).unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            assert_eq!(
                std::fs::read_to_string(repository.join(name)).unwrap(),
                "before\n"
            );
        }
        assert!(!repository.join("new.txt").exists());
        first.store.restore(&restored.undo).unwrap();
        assert_eq!(
            std::fs::read_to_string(repository.join("c.txt")).unwrap(),
            "second\n"
        );
        assert!(!repository.join("b.txt").exists());
        assert!(repository.join("new.txt").exists());
    }

    /// A large untracked archive isn't snapshotted, and the turn says so;
    /// past the turns kept, the store stops growing (G51).
    #[gpui::test]
    async fn test_large_files_and_old_turns_dont_grow_the_store(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let repository = temp.path().join("repo");
        std::fs::create_dir_all(&repository).unwrap();
        git(&repository, &["init", "--quiet"]);
        std::fs::write(repository.join("a.txt"), "before\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "--quiet", "-m", "initial"]);

        let terminal_view = cx.add_window(|window, cx| {
            let terminal = cx.new(|cx| {
                terminal::TerminalBuilder::new_display_only(
                    Default::default(),
                    terminal::terminal_settings::AlternateScroll::On,
                    None,
                    0,
                    cx.background_executor(),
                    util::paths::PathStyle::local(),
                )
                .subscribe(cx)
            });
            TerminalView::new(
                terminal,
                WeakEntity::new_invalid(),
                None,
                WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        let terminal_view = terminal_view.root(cx).unwrap();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        let storage = temp.path().join("storage");
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_untracked_file_bytes = Some(100 * 1024);
        });
        let terminal_id = terminal_view.entity_id();
        let run_turn = |edit: &dyn Fn(), cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(repository.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
            edit();
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        };
        // Bytes that don't compress.
        let noise = |length: usize, seed: u64| -> Vec<u8> {
            let mut state = seed;
            (0..length)
                .map(|_| {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    (state >> 33) as u8
                })
                .collect()
        };
        let store_size = || {
            let mut total = 0;
            let mut directories = vec![storage.clone()];
            while let Some(directory) = directories.pop() {
                for entry in std::fs::read_dir(&directory).unwrap().flatten() {
                    if entry.file_type().unwrap().is_dir() {
                        directories.push(entry.path());
                    } else {
                        total += entry.metadata().unwrap().len();
                    }
                }
            }
            total
        };

        // The agent only unpacks an archive: the turn is recorded all the
        // same, with the archive named and not stored.
        run_turn(
            &|| std::fs::write(repository.join("build (1).zip"), noise(600 * 1024, 1)).unwrap(),
            cx,
        );
        turns.read_with(cx, |turns, _| {
            let turn = turns.turn(terminal_id, 1).expect("the turn is recorded");
            assert!(turn.changed.is_empty());
            assert_eq!(turn.large_files, vec!["build (1).zip".to_string()]);
        });
        assert!(store_size() < 100 * 1024, "{}", store_size());

        // 25 turns that each write 32 KB that doesn't compress.
        const SIZE: usize = 32 * 1024;
        let mut sizes = Vec::new();
        for turn in 0..25u64 {
            run_turn(
                &|| std::fs::write(repository.join("data.bin"), noise(SIZE, 100 + turn)).unwrap(),
                cx,
            );
            sizes.push(store_size());
        }
        turns.read_with(cx, |turns, _| {
            assert_eq!(turns.turns(terminal_id).count(), MAX_TURNS);
            assert!(turns.turn(terminal_id, 1).is_none());
        });
        // What the 20 turns kept need: 21 versions of the file, and slack.
        let last = *sizes.last().unwrap();
        assert!(
            last < 21 * SIZE as u64 + 200 * 1024,
            "the store keeps growing: {sizes:?}"
        );
        assert!(
            last <= sizes[20] + 64 * 1024,
            "the store keeps growing: {sizes:?}"
        );
        // The oldest turn kept can still be shown and rolled back.
        let oldest = turns.read_with(cx, |turns, _| {
            turns.turns(terminal_id).next().cloned().unwrap()
        });
        assert_eq!(
            oldest
                .store
                .file_contents(&oldest.after, "data.bin")
                .unwrap(),
            noise(SIZE, 100 + oldest.number as u64 - 2)
        );
    }

    /// SOLO: What the user changes that doesn't touch the agent's changes,
    /// and what they commit, isn't pending; the pending changes are there
    /// after a restart (G59).
    #[gpui::test]
    async fn test_pending_changes_leave_out_the_users_and_outlive_solo(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let repository = temp.path().join("repo");
        std::fs::create_dir_all(&repository).unwrap();
        git(&repository, &["init", "--quiet"]);
        git(&repository, &["config", "core.autocrlf", "false"]);
        let lines = |changed: &[(usize, &str)]| -> String {
            (1..=10)
                .map(|row| {
                    let line = changed
                        .iter()
                        .find(|(changed_row, _)| *changed_row == row)
                        .map(|(_, text)| text.to_string())
                        .unwrap_or_else(|| format!("line {row}"));
                    line + "\n"
                })
                .collect()
        };
        std::fs::write(repository.join("a.txt"), lines(&[])).unwrap();
        std::fs::write(repository.join("b.txt"), "b\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "--quiet", "-m", "initial"]);

        let terminal_view = cx.add_window(|window, cx| {
            let terminal = cx.new(|cx| {
                terminal::TerminalBuilder::new_display_only(
                    Default::default(),
                    terminal::terminal_settings::AlternateScroll::On,
                    None,
                    0,
                    cx.background_executor(),
                    util::paths::PathStyle::local(),
                )
                .subscribe(cx)
            });
            TerminalView::new(
                terminal,
                WeakEntity::new_invalid(),
                None,
                WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        let terminal_view = terminal_view.root(cx).unwrap();
        let terminal_id = terminal_view.entity_id();
        let storage = temp.path().join("storage");
        let turns = cx.update(|cx| AgentTurns::global(cx));
        const KEY: &str = "t1234567";
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            // As its shell's SOLO_TERMINAL_ID would.
            turns.terminals.entry(terminal_id).or_default().key = Some(KEY.to_string());
        });
        let pending = |cx: &mut TestAppContext| {
            turns.read_with(cx, |turns, _| {
                turns
                    .pending_changes(terminal_id)
                    .map(|changes| changes.pending.iter().cloned().collect::<Vec<_>>())
                    .unwrap_or_default()
            })
        };
        let refresh = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| turns.refresh_pending(terminal_id, cx));
            cx.executor().advance_clock(PENDING_REFRESH_DELAY);
            cx.run_until_parked();
        };

        // The agent changes a.txt's second line and b.txt.
        turns.update(cx, |turns, cx| {
            turns.start_turn(
                terminal_view.clone(),
                Some(repository.clone()),
                None,
                WeakEntity::new_invalid(),
                DiagnosticsBefore::default(),
                cx,
            )
        });
        cx.run_until_parked();
        std::fs::write(repository.join("a.txt"), lines(&[(2, "TWO")])).unwrap();
        std::fs::write(repository.join("b.txt"), "B\n").unwrap();
        turns.update(cx, |turns, cx| {
            turns.end_turn(terminal_view.clone(), None, cx)
        });
        cx.run_until_parked();
        assert_eq!(pending(cx), vec!["a.txt".to_string(), "b.txt".to_string()]);

        // The user changes another line of a.txt: that's accepted, the
        // agent's line isn't.
        std::fs::write(
            repository.join("a.txt"),
            lines(&[(2, "TWO"), (9, "mine")]),
        )
        .unwrap();
        refresh(cx);
        turns.read_with(cx, |turns, _| {
            let changes = turns.pending_changes(terminal_id).unwrap();
            assert_eq!(
                changes.files["a.txt"].accepted,
                pending::Version::Text(lines(&[(9, "mine")]).into())
            );
        });
        assert_eq!(pending(cx), vec!["a.txt".to_string(), "b.txt".to_string()]);

        // The user commits b.txt as the agent left it: it's accepted.
        git(&repository, &["add", "b.txt"]);
        git(&repository, &["commit", "--quiet", "-m", "b"]);
        refresh(cx);
        assert_eq!(pending(cx), vec!["a.txt".to_string()]);

        // Recorded, for after a restart.
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        let mut restored = restore_pending(&storage, KEY);
        assert_eq!(restored.len(), 1, "recorded");
        let restored = restored.remove(0).files;
        let versions = |files: BTreeMap<String, PendingFile>| {
            files
                .into_iter()
                .map(|(path, file)| (path, (file.accepted, file.left)))
                .collect::<BTreeMap<_, _>>()
        };
        let files = turns.read_with(cx, |turns, _| {
            turns.pending_changes(terminal_id).unwrap().files.clone()
        });
        assert_eq!(versions(restored), versions(files));

        // While Solo is closed, the agent in the terminal (which kept
        // running) changes another line.
        let closed_left = lines(&[(2, "TWO"), (5, "FIVE"), (9, "mine")]);
        std::fs::write(repository.join("a.txt"), &closed_left).unwrap();

        // A new Solo: the terminal's view comes back with its id.
        let restarted = cx.new(|_| AgentTurns {
            storage_root: Some(storage.clone()),
            ..AgentTurns::default()
        });
        restarted.update(cx, |turns, cx| {
            turns.register_terminal(
                terminal_view.clone(),
                Some(KEY.to_string()),
                WeakEntity::new_invalid(),
                cx,
            )
        });
        let started = std::time::Instant::now();
        while restarted.read_with(cx, |turns, _| turns.pending_file_count(terminal_id)) == 0 {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "the pending changes weren't restored"
            );
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
        cx.executor().advance_clock(PENDING_REFRESH_DELAY);
        cx.run_until_parked();
        // That's pending, as the agent's, not taken in as the user's.
        restarted.read_with(cx, |turns, _| {
            assert_eq!(turns.pending_file_count(terminal_id), 1);
            let file = &turns.pending_changes(terminal_id).unwrap().files["a.txt"];
            assert_eq!(
                file.accepted,
                pending::Version::Text(lines(&[(9, "mine")]).into())
            );
            assert_eq!(file.left, pending::Version::Text(closed_left.as_str().into()));
            assert_eq!(
                file.while_closed,
                Some((
                    pending::Version::Text(lines(&[(2, "TWO"), (9, "mine")]).into()),
                    pending::Version::Text(closed_left.as_str().into()),
                ))
            );
        });
    }

    fn display_terminal(cx: &mut TestAppContext) -> Entity<TerminalView> {
        let window = cx.add_window(|window, cx| {
            let terminal = cx.new(|cx| {
                terminal::TerminalBuilder::new_display_only(
                    Default::default(),
                    terminal::terminal_settings::AlternateScroll::On,
                    None,
                    0,
                    cx.background_executor(),
                    util::paths::PathStyle::local(),
                )
                .subscribe(cx)
            });
            TerminalView::new(
                terminal,
                WeakEntity::new_invalid(),
                None,
                WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        window.root(cx).unwrap()
    }

    fn committed_repository(directory: &Path, files: &[(&str, &str)]) {
        std::fs::create_dir_all(directory).unwrap();
        git(directory, &["init", "--quiet"]);
        git(directory, &["config", "core.autocrlf", "false"]);
        for (name, text) in files {
            std::fs::write(directory.join(name), text).unwrap();
        }
        git(directory, &["add", "."]);
        git(directory, &["commit", "--quiet", "-m", "initial"]);
    }

    /// SOLO: Two turns that end close together: the second's end waits for
    /// the first's, and both turns' changes are pending (G59).
    #[gpui::test]
    async fn test_turn_ends_close_together_both_count(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let repository = temp.path().join("repo");
        committed_repository(&repository, &[("a.txt", "a\n"), ("b.txt", "b\n")]);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(temp.path().join("storage"))
        });
        let start = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(repository.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            let started = std::time::Instant::now();
            while !turns.read_with(cx, |turns, _| turns.start_snapshot_taken(terminal_id)) {
                assert!(started.elapsed() < Duration::from_secs(30));
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        // A review is open, so turn 1's changes aren't accepted at turn 2's
        // end.
        turns.update(cx, |turns, _| turns.review_opened(terminal_id));
        start(cx);
        std::fs::write(repository.join("a.txt"), "A\n").unwrap();
        std::fs::write(repository.join("b.txt"), "B\n").unwrap();
        // Turn 1 ends, and turn 2 starts and ends, before anything of turn
        // 1's end is recorded: turn 2's end must not cancel it.
        turns.update(cx, |turns, cx| {
            turns.end_turn(terminal_view.clone(), None, cx);
            turns.start_turn(
                terminal_view.clone(),
                Some(repository.clone()),
                None,
                WeakEntity::new_invalid(),
                DiagnosticsBefore::default(),
                cx,
            );
            turns.end_turn(terminal_view.clone(), None, cx);
        });
        let started = std::time::Instant::now();
        while !turns.read_with(cx, |turns, _| turns.active_turns(terminal_id).is_empty()) {
            assert!(started.elapsed() < Duration::from_secs(30));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
        turns.read_with(cx, |turns, _| {
            let numbers: Vec<usize> = turns.turns(terminal_id).map(|turn| turn.number).collect();
            assert_eq!(numbers, vec![1]);
            let changes = turns.pending_changes(terminal_id).unwrap();
            let paths: Vec<&String> = changes.files.keys().collect();
            assert_eq!(paths, vec!["a.txt", "b.txt"]);
        });
    }

    /// SOLO: The review rejects a hunk while a turn of an agent that doesn't
    /// report its edits is under way: the turn's end mustn't take the
    /// rejection for the agent's change and leave its reverse pending (G59).
    #[gpui::test]
    async fn test_review_during_a_turn_isnt_undone_at_its_end(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let repository = temp.path().join("repo");
        let lines = |changed: &[(usize, &str)]| -> String {
            (1..=10)
                .map(|row| {
                    let line = changed
                        .iter()
                        .find(|(changed_row, _)| *changed_row == row)
                        .map(|(_, text)| text.to_string())
                        .unwrap_or_else(|| format!("line {row}"));
                    line + "\n"
                })
                .collect()
        };
        // Committed with another second line than the one the agent starts
        // from, so what's committed doesn't hide what's pending.
        committed_repository(
            &repository,
            &[("a.txt", &lines(&[(2, "old 2")])), ("b.txt", "b0\n")],
        );
        std::fs::write(repository.join("a.txt"), lines(&[])).unwrap();
        std::fs::write(repository.join("b.txt"), "b\n").unwrap();
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(temp.path().join("storage"));
            // Turn 1's changes stay pending at turn 2's end.
            turns.review_opened(terminal_id);
        });
        let start = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(repository.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            let started = std::time::Instant::now();
            while !turns.read_with(cx, |turns, _| turns.start_snapshot_taken(terminal_id)) {
                assert!(started.elapsed() < Duration::from_secs(30));
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let end = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            let started = std::time::Instant::now();
            while !turns.read_with(cx, |turns, _| turns.active_turns(terminal_id).is_empty()) {
                assert!(started.elapsed() < Duration::from_secs(30));
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        start(cx);
        std::fs::write(repository.join("a.txt"), lines(&[(2, "TWO"), (9, "NINE")])).unwrap();
        std::fs::write(repository.join("b.txt"), "B\n").unwrap();
        end(cx);

        // Turn 2 runs; the review rejects the change to line 2 meanwhile.
        start(cx);
        let rejected = lines(&[(9, "NINE")]);
        std::fs::write(repository.join("a.txt"), &rejected).unwrap();
        std::fs::write(repository.join("b.txt"), "b\n").unwrap();
        turns.update(cx, |turns, cx| {
            let changes = turns.pending_changes(terminal_id).unwrap();
            let store_dir = changes.store.store_dir().to_path_buf();
            let file = PendingFile {
                left: pending::Version::Text(rejected.as_str().into()),
                ..changes.files["a.txt"].clone()
            };
            // And all of b.txt: nothing's pending in it then.
            let b = PendingFile {
                left: pending::Version::Text("b\n".into()),
                ..changes.files["b.txt"].clone()
            };
            turns.update_pending_files(
                terminal_id,
                &store_dir,
                vec![("a.txt".into(), Some(file), true), ("b.txt".into(), Some(b), false)],
                cx,
            );
        });
        end(cx);

        turns.read_with(cx, |turns, _| {
            let file = &turns.pending_changes(terminal_id).unwrap().files["a.txt"];
            assert_eq!(file.accepted, pending::Version::Text(lines(&[]).into()));
            assert_eq!(file.left, pending::Version::Text(rejected.as_str().into()));
            // Not the agent's change back as the reverse of the rejection.
            let files = &turns.pending_changes(terminal_id).unwrap().files;
            assert!(!files.contains_key("b.txt"), "{:?}", files.get("b.txt"));
        });
    }

    /// SOLO: A record restored after a turn's end made pending changes:
    /// what the user accepted comes from the record (G59).
    #[test]
    fn test_merge_restored() {
        let temp = tempfile::tempdir().unwrap();
        let repository = temp.path().join("repo");
        committed_repository(&repository, &[("a.txt", "a\n")]);
        let store = Arc::new(SnapshotStore::open(&repository, &temp.path().join("storage")).unwrap());
        let text = |text: &str| pending::Version::Text(text.into());
        let file = |accepted: &str, left: &str| PendingFile {
            accepted: text(accepted),
            left: text(left),
            first_turn: 1,
            since: None,
            while_closed: None,
        };
        // The turn took the record's pending change for accepted.
        let mut changes = PendingChanges {
            store,
            directory: repository,
            files: BTreeMap::from_iter([("a.txt".to_string(), file("a1\n", "a2\n"))]),
            pending: BTreeSet::new(),
            trees: Vec::new(),
            revision: 1,
            used: 1,
            save_error: None,
            unsent: Unsent::default(),
            unrecorded: Vec::new(),
            unrecorded_history: Vec::new(),
        };
        let restored = BTreeMap::from_iter([
            ("a.txt".to_string(), file("a0\n", "a1\n")),
            ("b.txt".to_string(), file("b0\n", "b1\n")),
        ]);
        merge_restored(&mut changes, restored, Unsent::default());
        assert_eq!(changes.files["a.txt"], file("a0\n", "a2\n"));
        assert_eq!(changes.files["b.txt"], file("b0\n", "b1\n"));
        assert_eq!(changes.pending.len(), 2);
    }

    /// SOLO: The agent works in another folder: what's pending in the first
    /// stays, the tab counts both, and the review shows the latest (G59).
    #[gpui::test]
    async fn test_pending_changes_in_two_folders(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        committed_repository(&first, &[("a.txt", "a\n")]);
        committed_repository(&second, &[("x.txt", "x\n")]);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(temp.path().join("storage"))
        });
        for (directory, name) in [(&first, "a.txt"), (&second, "x.txt")] {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(directory.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
            std::fs::write(directory.join(name), "changed\n").unwrap();
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        }
        turns.read_with(cx, |turns, _| {
            assert_eq!(turns.pending_file_count(terminal_id), 2);
            let current = turns.pending_changes(terminal_id).unwrap();
            assert_eq!(current.directory, second);
            assert_eq!(current.files.keys().collect::<Vec<_>>(), vec!["x.txt"]);
            let terminal = &turns.terminals[&terminal_id];
            let first_changes = terminal
                .changes
                .iter()
                .find(|changes| changes.directory == first)
                .expect("the first folder's changes stay");
            assert_eq!(first_changes.files.keys().collect::<Vec<_>>(), vec!["a.txt"]);
        });
    }

    /// A turn reported by an agent's hooks in a directory that can't be
    /// snapshotted: the tab lists the files the project saw change.
    #[gpui::test]
    async fn test_turn_without_a_snapshot_lists_changed_files(cx: &mut TestAppContext) {
        use project::Fs as _;

        crate::tests::init_test(cx).await;
        cx.update(init);
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let agent_directory = root.join("agent");
        // On disk too, as the snapshot runs git there: a plain directory.
        std::fs::create_dir_all(&agent_directory).unwrap();
        for name in ["a.txt", "c.txt", "e.txt"] {
            std::fs::write(agent_directory.join(name), "before\n").unwrap();
        }
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            &root,
            serde_json::json!({
                ".git": {},
                ".gitignore": "ignored/\n",
                "outside.txt": "before\n",
                "agent": {
                    "a.txt": "before\n",
                    "c.txt": "before\n",
                    "e.txt": "before\n",
                    "sub": { "d.txt": "before\n" },
                    "ignored": { "x.txt": "before\n" },
                },
            }),
        )
        .await;
        let project = project::Project::test(fs.clone(), [root.as_path()], cx).await;
        cx.run_until_parked();

        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(temp.path().join("storage"));
            // Fewer files than there are, so the snapshot fails.
            turns.max_files_outside_repository = Some(1);
        });
        let terminal = cx.new(|cx| {
            let mut terminal = terminal::TerminalBuilder::new_display_only(
                Default::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                util::paths::PathStyle::local(),
            )
            .subscribe(cx);
            terminal.set_shell_nonce("n");
            terminal
        });
        let window = cx.add_window(|window, cx| {
            TerminalView::new(
                terminal.clone(),
                WeakEntity::new_invalid(),
                None,
                project.downgrade(),
                window,
                cx,
            )
        });
        let terminal_view = window.root(cx).unwrap();
        let terminal_id = terminal_view.entity_id();
        let write = |bytes: &[u8], cx: &mut TestAppContext| {
            terminal.update(cx, |terminal, cx| terminal.write_raw_output(bytes, cx));
            cx.run_until_parked();
        };
        let tab_entry = |cx: &mut TestAppContext| {
            terminal_view.read_with(cx, |view, cx| render_tab_entry(view, cx).is_some())
        };

        // Claude Code runs in the terminal, and its hooks report a prompt.
        write(b"\x1b]133;A\x07$ \x1b]133;B\x07", cx);
        write(b"claude\r\n\x1b]633;E;claude;n\x07\x1b]133;C\x07", cx);
        let directory = agent_directory.to_string_lossy().replace('%', "%25");
        write(
            format!("\x1b]6973;agent;nonce=n;prompt;1;;claude;{directory}\x07").as_bytes(),
            cx,
        );
        turns.read_with(cx, |turns, _| {
            let terminal = turns.terminals.get(&terminal_id).expect("a turn started");
            assert!(terminal.pending.is_some());
            assert_eq!(terminal.watches.len(), 1);
        });

        // What the agent does; and a file outside its directory, and an
        // ignored one, that change meanwhile.
        fs.save(
            &agent_directory.join("a.txt"),
            &"after\n".into(),
            Default::default(),
        )
        .await
        .unwrap();
        fs.insert_file(agent_directory.join("b.txt"), b"new\n".to_vec())
            .await;
        fs.remove_file(&agent_directory.join("c.txt"), Default::default())
            .await
            .unwrap();
        fs.remove_dir(
            &agent_directory.join("sub"),
            project::RemoveOptions {
                recursive: true,
                ignore_if_not_exists: false,
            },
        )
        .await
        .unwrap();
        // Created and deleted within the turn.
        fs.insert_file(agent_directory.join("temp.txt"), b"temp\n".to_vec())
            .await;
        cx.run_until_parked();
        fs.remove_file(&agent_directory.join("temp.txt"), Default::default())
            .await
            .unwrap();
        fs.insert_file(agent_directory.join("ignored/y.txt"), b"y\n".to_vec())
            .await;
        fs.save(
            &root.join("outside.txt"),
            &"after\n".into(),
            Default::default(),
        )
        .await
        .unwrap();
        cx.run_until_parked();
        // Nothing is offered while the turn is under way.
        assert!(!tab_entry(cx));

        write(b"\x1b]6973;agent;nonce=n;stop;2\x07", cx);
        cx.executor().advance_clock(WATCH_AFTER_TURN);
        cx.run_until_parked();

        // SOLO: too many files to snapshot: the agent's edits are recorded
        // file by file, and these were changed with nothing kept from
        // before: listed by name.
        turns.read_with(cx, |turns, _| {
            assert!(turns.offered_turn(terminal_id).is_none());
            assert!(turns.offered_unsnapshotted_turn(terminal_id).is_none());
            let changes = turns
                .pending_changes(terminal_id)
                .expect("the turn's files are listed");
            assert!(changes.files.is_empty());
            assert_eq!(
                changes.unrecorded,
                vec![
                    UnrecordedFile {
                        path: "a.txt".into(),
                        change: FileChange::Modified,
                        turn: 1,
                    },
                    UnrecordedFile {
                        path: "b.txt".into(),
                        change: FileChange::Added,
                        turn: 1,
                    },
                    UnrecordedFile {
                        path: "c.txt".into(),
                        change: FileChange::Deleted,
                        turn: 1,
                    },
                    UnrecordedFile {
                        path: "sub/d.txt".into(),
                        change: FileChange::Deleted,
                        turn: 1,
                    },
                ]
            );
            assert_eq!(turns.pending_file_count(terminal_id), 4);
            assert!(turns.terminals[&terminal_id].watches.is_empty());
        });
        assert!(tab_entry(cx));
    }

    /// What `solo-agent-hook record` does before an edit tool runs: keeps the
    /// file as it is in the terminal's originals folder.
    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    fn keep_original(directory: &Path, path: &Path, state: &str) {
        keep_original_at(directory, path, state, now_ms());
    }

    /// [`keep_original`] as the hook did it at `at_ms`; the note's path.
    fn keep_original_at(directory: &Path, path: &Path, state: &str, at_ms: u64) -> PathBuf {
        let name = format!(
            "{:x}",
            path.to_string_lossy().bytes().fold(0u64, |hash, byte| hash
                .wrapping_mul(31)
                .wrapping_add(byte as u64))
        );
        std::fs::create_dir_all(directory).unwrap();
        let note = directory.join(format!("{name}.json"));
        if note.exists() {
            return note;
        }
        if state == "file" {
            std::fs::copy(path, directory.join(format!("{name}.orig"))).unwrap();
        }
        std::fs::write(
            &note,
            serde_json::json!({
                "path": path,
                "state": state,
                "ingested": false,
                "at_ms": at_ms,
            })
            .to_string(),
        )
        .unwrap();
        note
    }

    /// SOLO: A folder too big to snapshot: the agent's edits are recorded
    /// file by file, from what the hook kept before each, with the same
    /// pending changes, rollback and restart as a snapshot's.
    #[gpui::test]
    async fn test_big_folder_records_files_one_by_one(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), format!("{name} before\n")).unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "t7654321";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            // More files than that can't be snapshotted.
            turns.max_files_outside_repository = Some(2);
            turns.terminals.entry(terminal_id).or_default().key = Some(KEY.to_string());
        });
        let run_turn = |edit: &dyn Fn(), edited: &[&str], cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
            edit();
            for name in edited {
                turns.update(cx, |turns, cx| {
                    turns.file_edited(terminal_id, folder.join(name), cx)
                });
            }
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        };
        let pending = |cx: &mut TestAppContext| {
            turns.read_with(cx, |turns, _| {
                turns
                    .pending_changes(terminal_id)
                    .map(|changes| {
                        changes
                            .files
                            .iter()
                            .map(|(path, file)| {
                                (
                                    path.clone(),
                                    file.accepted.text().map(str::to_string),
                                    file.left.text().map(str::to_string),
                                )
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
        };

        // Turn 1: edits a.txt and creates new.txt (the hook kept a.txt as it
        // was, and noted that new.txt wasn't there), changes b.txt without
        // the hook (a command did), and edits c.txt where the hook failed.
        run_turn(
            &|| {
                keep_original(&originals_directory, &folder.join("a.txt"), "file");
                std::fs::write(folder.join("a.txt"), "a.txt one\n").unwrap();
                keep_original(&originals_directory, &folder.join("new.txt"), "absent");
                std::fs::write(folder.join("new.txt"), "new\n").unwrap();
                // The hook runs before the user says yes: this write never
                // happens.
                keep_original(&originals_directory, &folder.join("ghost.txt"), "absent");
                std::fs::write(folder.join("b.txt"), "b.txt by a command\n").unwrap();
                keep_original(&originals_directory, &folder.join("c.txt"), "skipped");
                std::fs::write(folder.join("c.txt"), "c.txt two\n").unwrap();
            },
            &["a.txt", "new.txt", "c.txt"],
            cx,
        );
        // Not a snapshot of the folder: the turn's trees hold the recorded files.
        turns.read_with(cx, |turns, _| {
            assert!(turns.turn(terminal_id, 1).unwrap().store.is_recorded());
            let changes = turns.pending_changes(terminal_id).unwrap();
            // c.txt: the hook failed; b.txt wasn't reported.
            assert_eq!(
                changes.unrecorded,
                vec![UnrecordedFile {
                    path: "c.txt".into(),
                    change: FileChange::Modified,
                    turn: 1,
                }]
            );
        });
        assert_eq!(
            pending(cx),
            vec![
                (
                    "a.txt".to_string(),
                    Some("a.txt before\n".to_string()),
                    Some("a.txt one\n".to_string())
                ),
                (
                    "new.txt".to_string(),
                    Some(String::new()),
                    Some("new\n".to_string())
                ),
            ]
        );
        // Only what's there at the end is created, not the ghost.
        let created = turns.read_with(cx, |turns, _| {
            turns.turn(terminal_id, 1).unwrap().created.clone()
        });
        assert_eq!(created, vec!["new.txt".to_string()]);
        // The copy is in the store now, and the note says so.
        let notes = originals::read(&originals_directory);
        assert_eq!(notes.len(), 4, "with the ghost's");
        assert!(notes.iter().all(|note| note.ingested));

        // Turn 2, with the review open (so turn 1's changes stay pending):
        // edits a.txt again. The hook doesn't keep it again.
        turns.update(cx, |turns, _| {
            turns.terminals.get_mut(&terminal_id).unwrap().reviews_open = 1;
        });
        run_turn(
            &|| {
                keep_original(&originals_directory, &folder.join("a.txt"), "file");
                std::fs::write(folder.join("a.txt"), "a.txt one\na.txt two\n").unwrap();
            },
            &["a.txt"],
            cx,
        );
        let files = pending(cx);
        assert_eq!(
            files[0],
            (
                "a.txt".to_string(),
                Some("a.txt before\n".to_string()),
                Some("a.txt one\na.txt two\n".to_string())
            )
        );
        // Each turn has its own before and after, so a block of turn 1 can
        // be told from one of turn 2.
        let (first, second) = turns.read_with(cx, |turns, _| {
            (
                turns.turn(terminal_id, 1).cloned().unwrap(),
                turns.turn(terminal_id, 2).cloned().unwrap(),
            )
        });
        let text = |turn: &AgentTurn, tree: &TreeId| {
            String::from_utf8(turn.store.file_contents(tree, "a.txt").unwrap()).unwrap()
        };
        assert_eq!(text(&first, &first.before), "a.txt before\n");
        assert_eq!(text(&first, &first.after), "a.txt one\n");
        assert_eq!(text(&second, &second.before), "a.txt one\n");
        assert_eq!(text(&second, &second.after), "a.txt one\na.txt two\n");
        assert_eq!(
            second
                .changed
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            vec!["a.txt"]
        );

        // Rolling back to before turn 1 puts back what the hook kept, removes
        // the file the agent created, and leaves the files nothing was kept
        // of.
        let befores = turns.read_with(cx, |turns, _| {
            turns.rollback_befores(terminal_id, 1, first.store.store_dir())
        });
        assert_eq!(befores.turns.len(), 2);
        let store = first.store;
        let target = store.rollback_tree(&befores).unwrap();
        store.restore(&target).unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.join("a.txt")).unwrap(),
            "a.txt before\n"
        );
        assert!(!folder.join("new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(folder.join("b.txt")).unwrap(),
            "b.txt by a command\n"
        );
        assert_eq!(
            std::fs::read_to_string(folder.join("c.txt")).unwrap(),
            "c.txt two\n"
        );

        // The folder is known to be too big for this run: a store opened for
        // it again records files, and doesn't count them.
        assert!(store.is_recorded());
        assert!(
            SnapshotStore::open(&folder, &storage)
                .unwrap()
                .is_recorded()
        );

        // Recorded for after a restart, which brings back the pending
        // files, the files listed by name and the mode.
        std::fs::write(folder.join("a.txt"), "a.txt one\na.txt two\n").unwrap();
        std::fs::write(folder.join("new.txt"), "new\n").unwrap();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let restored = restore_pending(&storage, KEY);
        assert_eq!(restored.len(), 1);
        assert!(restored[0].store.is_recorded());
        assert_eq!(
            restored[0].unrecorded,
            vec![UnrecordedFile {
                path: "c.txt".into(),
                change: FileChange::Modified,
                turn: 1,
            }]
        );
        assert_eq!(
            restored[0].files["a.txt"].accepted,
            pending::Version::Text("a.txt before\n".into())
        );

        // The originals of files no longer pending go: a later edit keeps
        // them again. Those that couldn't be kept stay.
        turns.update(cx, |turns, cx| {
            let store_dir = turns
                .pending_changes(terminal_id)
                .unwrap()
                .store
                .store_dir()
                .to_path_buf();
            turns.update_pending_files(
                terminal_id,
                &store_dir,
                vec![
                    ("a.txt".to_string(), None, false),
                    ("new.txt".to_string(), None, false),
                ],
                cx,
            )
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let left: Vec<String> = originals::read(&originals_directory)
            .into_iter()
            .map(|note| {
                note.path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(left, vec!["c.txt".to_string()]);

        // The note of a file that couldn't be kept goes with its entry in the
        // list of files without an earlier version: the next edit keeps it.
        turns.update(cx, |turns, cx| {
            let store_dir = turns
                .pending_changes(terminal_id)
                .unwrap()
                .store
                .store_dir()
                .to_path_buf();
            turns.clear_unrecorded(terminal_id, &store_dir, cx)
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(originals::read(&originals_directory).is_empty());
    }

    /// SOLO: A folder with few files is snapshotted as a whole, as before.
    #[gpui::test]
    async fn test_small_folder_is_still_snapshotted_whole(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("small");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), "before\n").unwrap();
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(temp.path().join("storage"));
        });
        turns.update(cx, |turns, cx| {
            turns.start_turn(
                terminal_view.clone(),
                Some(folder.clone()),
                None,
                WeakEntity::new_invalid(),
                DiagnosticsBefore::default(),
                cx,
            )
        });
        cx.run_until_parked();
        std::fs::write(folder.join("a.txt"), "after\n").unwrap();
        turns.update(cx, |turns, cx| {
            turns.end_turn(terminal_view.clone(), None, cx)
        });
        cx.run_until_parked();
        turns.read_with(cx, |turns, _| {
            let turn = turns.turn(terminal_id, 1).unwrap();
            assert!(!turn.store.is_recorded());
            assert_eq!(turn.changed.len(), 1);
        });
    }

    /// SOLO: A folder snapshotted as a whole keeps nothing from the agent hook;
    /// when it turns too big, what an old hook kept of files edited before
    /// isn't taken for the accepted versions: rejecting doesn't bring back
    /// the earliest version of a file whose later versions were accepted.
    #[gpui::test]
    async fn test_folder_that_turns_too_big_ignores_old_originals(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("grows");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "t1111111";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.terminals.entry(terminal_id).or_default().key = Some(KEY.to_string());
        });
        let run_turn = |edit: &dyn Fn(), edited: &[&str], cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
            edit();
            for name in edited {
                turns.update(cx, |turns, cx| {
                    turns.file_edited(terminal_id, folder.join(name), cx)
                });
            }
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        };

        // Snapshotted as a whole: a.txt goes v0 to v1 to v2 and is accepted
        // (the next turn's end accepts what an earlier one did). An old hook
        // would have kept v0 and v1.
        run_turn(
            &|| std::fs::write(folder.join("a.txt"), "v1\n").unwrap(),
            &["a.txt"],
            cx,
        );
        assert!(!originals_directory.join("enabled").exists());
        let long_ago = now_ms() - 3_600_000;
        keep_original_at(
            &originals_directory,
            &folder.join("a.txt"),
            "file",
            long_ago,
        );
        keep_original_at(
            &originals_directory,
            &folder.join("b.txt"),
            "file",
            long_ago,
        );
        run_turn(
            &|| std::fs::write(folder.join("a.txt"), "v2\n").unwrap(),
            &["a.txt"],
            cx,
        );
        run_turn(&|| {}, &[], cx);
        turns.read_with(cx, |turns, _| {
            assert!(
                turns
                    .pending_changes(terminal_id)
                    .is_none_or(|changes| changes.files.is_empty())
            );
            assert!(!turns.turn(terminal_id, 1).unwrap().store.is_recorded());
        });

        // The folder grows past the limit. From now on files are recorded one
        // by one, and the old notes are gone.
        turns.update(cx, |turns, _| {
            let terminal = turns.terminals.get_mut(&terminal_id).unwrap();
            // The files are counted when the private index is made.
            for store in terminal.stores.values() {
                std::fs::remove_file(store.store_dir().join("index")).unwrap();
            }
            terminal.stores.clear();
            turns.max_files_outside_repository = Some(2);
        });
        run_turn(
            &|| {
                // What the hook keeps now: the file as it is.
                keep_original(&originals_directory, &folder.join("a.txt"), "file");
                std::fs::write(folder.join("a.txt"), "v3\n").unwrap();
                std::fs::write(folder.join("b.txt"), "b changed\n").unwrap();
            },
            &["a.txt", "b.txt"],
            cx,
        );
        assert!(originals_directory.join("enabled").exists());
        turns.read_with(cx, |turns, _| {
            let changes = turns.pending_changes(terminal_id).unwrap();
            // The old hook's notes went when the turn that snapshotted the
            // folder as a whole ended, so the hook kept a.txt as it was just
            // now (v2), not as v0 from the old hook; b.txt: nothing kept
            // before the edit, so it's only listed.
            assert_eq!(
                changes.files["a.txt"].accepted,
                pending::Version::Text("v2\n".into())
            );
            assert!(!changes.files.contains_key("b.txt"));
            assert_eq!(changes.unrecorded.len(), 1);
            assert_eq!(changes.unrecorded[0].path, "b.txt");
        });
    }

    /// SOLO: The switch lists folders, tells the hook which are left out, and
    /// is written in one piece; a turn takes the notes the hook made during
    /// it, and removes older unread ones of its folder, but never what the
    /// turn before may not have read yet.
    #[test]
    fn test_old_notes_are_not_originals() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("originals");
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("a.txt");
        std::fs::write(&file, "v0").unwrap();
        let inside = |path: &Path| path.starts_with(&root);
        // The switch being off doesn't matter: a later turn's folder being
        // snapshotted as a whole turns it off, and this turn's notes are still
        // there to read.
        keep_original(&directory, &file, "file");
        assert_eq!(
            originals::read_between(&directory, 0, u64::MAX, inside).len(),
            1
        );
        // Turning it on touches nothing that was kept: the turn before may
        // not have read it. And leaves no half-written switch behind.
        originals::enable(&directory, &root);
        assert_eq!(originals::read(&directory).len(), 1);
        assert_eq!(originals::enabled_roots(&directory), vec![root.clone()]);
        assert!(!directory.join("enabled.tmp").exists());
        let made = originals::read(&directory)[0].at_ms;
        // A turn that ended before the note was made: it's the next turn's.
        assert!(originals::read_between(&directory, 0, made - 1, inside).is_empty());
        assert_eq!(originals::read(&directory).len(), 1, "it stays");
        // A turn that started after it: the note is old, and removed (for a
        // file of the turn's folder only).
        assert!(originals::read_between(&directory, made + 1, u64::MAX, |_| false).is_empty());
        assert_eq!(
            originals::read(&directory).len(),
            1,
            "another folder's stays"
        );
        assert!(originals::read_between(&directory, made + 1, u64::MAX, inside).is_empty());
        assert!(originals::read(&directory).is_empty());
        // One made during the turn counts.
        keep_original(&directory, &file, "file");
        let made = originals::read(&directory)[0].at_ms;
        assert_eq!(
            originals::read_between(&directory, made - 1, made + 1, inside).len(),
            1
        );
        // What was made during a whole snapshot's turn is removed, nothing
        // else: not what came before it, nor after.
        let before = now_ms();
        std::thread::sleep(Duration::from_millis(20));
        let other = root.join("b.txt");
        std::fs::write(&other, "o").unwrap();
        keep_original(&directory, &other, "file");
        std::thread::sleep(Duration::from_millis(20));
        let after = now_ms();
        originals::forget_unread_in(&directory, before, after, |path| path == other);
        let left: Vec<PathBuf> = originals::read(&directory)
            .into_iter()
            .map(|note| note.path)
            .collect();
        assert_eq!(left, vec![file.clone()]);
        // The unread notes from before a turn start go with a restart; one
        // the turn's own agent made after it started stays.
        originals::forget_unread_before(&directory, now_ms() + 60_000);
        assert!(originals::read(&directory).is_empty());
        keep_original(&directory, &file, "file");
        originals::forget_unread_before(&directory, 1);
        assert_eq!(originals::read(&directory).len(), 1);
        originals::forget_unread_before(&directory, u64::MAX);
        assert!(originals::read(&directory).is_empty());
        // A folder below a root that's snapshotted as a whole is left out;
        // being recorded again takes it back.
        let nested = root.join("nested");
        originals::exclude(&directory, &nested);
        assert_eq!(
            originals::excluded_folders(&directory),
            vec![nested.clone()]
        );
        originals::enable(&directory, &root);
        assert_eq!(
            originals::excluded_folders(&directory),
            Vec::<PathBuf>::new()
        );
        originals::exclude(&directory, &nested);
        originals::enable(&directory, &nested);
        assert_eq!(
            originals::excluded_folders(&directory),
            Vec::<PathBuf>::new()
        );
        // Roots are told apart by whole parts, not letter case on Windows.
        if cfg!(windows) {
            let upper = PathBuf::from(root.to_string_lossy().to_uppercase());
            originals::enable(&directory, &upper);
            assert_eq!(
                originals::enabled_roots(&directory).len(),
                2,
                "root and nested"
            );
        }
        // Another folder, then one less: the hook stays on for the others.
        let second = temp.path().join("second");
        originals::enable(&directory, &second);
        originals::disable(&directory, &root);
        assert!(!originals::enabled_roots(&directory).contains(&root));
        assert!(originals::enabled_roots(&directory).contains(&second));
        // With no folder left the switch goes, and an unread note stays: the
        // turn before may not have read it.
        keep_original(&directory, &file, "file");
        originals::disable(&directory, &second);
        originals::disable(&directory, &nested);
        assert!(!directory.join("enabled").exists());
        assert_eq!(originals::read(&directory).len(), 1);
        originals::remove_all(&directory);
        assert!(!directory.exists());
    }

    /// SOLO: A turn's end can be recorded after the next turn started: what
    /// the next turn's agent edited in the meantime is kept for it. If the
    /// earlier turn took it, the file would look new to the later one, and
    /// rolling it back would delete the file.
    #[gpui::test]
    async fn test_a_late_turn_end_leaves_the_next_turns_originals(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "t4444444";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            turns.terminals.entry(terminal_id).or_default().key = Some(KEY.to_string());
        });
        let start = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
        };
        let edit = |name: &str, text: &str, cx: &mut TestAppContext| {
            keep_original(&originals_directory, &folder.join(name), "file");
            std::fs::write(folder.join(name), text).unwrap();
            turns.update(cx, |turns, cx| {
                turns.file_edited(terminal_id, folder.join(name), cx)
            });
        };

        start(cx);
        cx.run_until_parked();
        edit("a.txt", "a1\n", cx);
        // Turn 1 ends, but recording its end takes a while.
        turns.update(cx, |turns, cx| {
            turns.end_turn(terminal_view.clone(), None, cx)
        });
        std::thread::sleep(Duration::from_millis(20));
        // Turn 2 starts, and its agent edits b.txt before that's done.
        start(cx);
        edit("b.txt", "b1\n", cx);
        cx.run_until_parked();
        turns.update(cx, |turns, cx| {
            turns.end_turn(terminal_view.clone(), None, cx)
        });
        cx.run_until_parked();

        let (first, second) = turns.read_with(cx, |turns, _| {
            (
                turns.turn(terminal_id, 1).cloned().unwrap(),
                turns.turn(terminal_id, 2).cloned().unwrap(),
            )
        });
        let paths = |turn: &AgentTurn| -> Vec<String> {
            turn.changed.iter().map(|file| file.path.clone()).collect()
        };
        assert_eq!(paths(&first), vec!["a.txt".to_string()]);
        assert_eq!(paths(&second), vec!["b.txt".to_string()]);
        turns.read_with(cx, |turns, _| {
            let changes = turns.pending_changes(terminal_id).unwrap();
            assert_eq!(
                changes.files["b.txt"].accepted,
                pending::Version::Text("v0\n".into())
            );
            assert!(changes.unrecorded.is_empty());
        });

        // Rolling back to before turn 2 puts b.txt back as it was, and leaves
        // a.txt, which turn 1 changed.
        let befores = turns.read_with(cx, |turns, _| {
            turns.rollback_befores(terminal_id, 2, second.store.store_dir())
        });
        let target = second.store.rollback_tree(&befores).unwrap();
        second.store.restore(&target).unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.join("b.txt")).unwrap(),
            "v0\n"
        );
        assert_eq!(
            std::fs::read_to_string(folder.join("a.txt")).unwrap(),
            "a1\n"
        );
    }

    /// SOLO: The hook keeps files in all of a recorded folder, also in a
    /// folder below it that's snapshotted as a whole. Nothing reads those,
    /// and they must not be taken for what the user accepted when the folder
    /// above is looked at again.
    #[gpui::test]
    async fn test_whole_snapshot_folder_below_a_recorded_one(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).unwrap();
        for name in ["p1.txt", "p2.txt", "p3.txt", "p4.txt"] {
            std::fs::write(parent.join(name), "p\n").unwrap();
        }
        std::fs::write(child.join("x.txt"), "v0\n").unwrap();
        let storage = temp.path().join("storage");
        const KEY: &str = "t2222222";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            // The parent has more files than that, the child fewer.
            turns.max_files_outside_repository = Some(3);
            turns.terminals.entry(terminal_id).or_default().key = Some(KEY.to_string());
        });
        let run_turn =
            |folder: &Path, edit: &dyn Fn(), edited: &[PathBuf], cx: &mut TestAppContext| {
                turns.update(cx, |turns, cx| {
                    turns.start_turn(
                        terminal_view.clone(),
                        Some(folder.to_path_buf()),
                        None,
                        WeakEntity::new_invalid(),
                        DiagnosticsBefore::default(),
                        cx,
                    )
                });
                cx.run_until_parked();
                edit();
                for path in edited {
                    turns.update(cx, |turns, cx| {
                        turns.file_edited(terminal_id, path.clone(), cx)
                    });
                }
                turns.update(cx, |turns, cx| {
                    turns.end_turn(terminal_view.clone(), None, cx)
                });
                cx.run_until_parked();
            };
        let x = child.join("x.txt");

        // A turn in the parent: recorded file by file, the hook is on for it.
        run_turn(
            &parent,
            &|| {
                keep_original(&originals_directory, &parent.join("p1.txt"), "file");
                std::fs::write(parent.join("p1.txt"), "p changed\n").unwrap();
            },
            &[parent.join("p1.txt")],
            cx,
        );
        assert_eq!(
            originals::enabled_roots(&originals_directory).len(),
            1,
            "the parent is recorded"
        );

        // Turns in the child, snapshotted as a whole. The hook, on for all
        // below the parent, keeps x as v0, then (after the first note is
        // gone) as v1. Nothing reads them.
        run_turn(
            &child,
            &|| {
                keep_original(&originals_directory, &x, "file");
                std::fs::write(&x, "v1\n").unwrap();
            },
            std::slice::from_ref(&x),
            cx,
        );
        run_turn(
            &child,
            &|| {
                keep_original(&originals_directory, &x, "file");
                std::fs::write(&x, "v2\n").unwrap();
            },
            std::slice::from_ref(&x),
            cx,
        );
        turns.read_with(cx, |turns, _| {
            assert!(!turns.turn(terminal_id, 2).unwrap().store.is_recorded());
        });
        let unread: Vec<_> = originals::read(&originals_directory)
            .into_iter()
            .filter(|note| !note.ingested)
            .collect();
        assert!(unread.is_empty(), "left in the child: {unread:?}");
        assert_eq!(
            originals::enabled_roots(&originals_directory).len(),
            1,
            "the child doesn't turn it off for the parent"
        );
        // The hook leaves the child out while it's snapshotted as a whole.
        assert_eq!(originals::excluded_folders(&originals_directory).len(), 1);

        // Back in the parent: the user accepted v1 and v2 meanwhile. The
        // hook keeps x as it is now (v2), not as the child's earlier turn
        // saw it.
        run_turn(
            &parent,
            &|| {
                keep_original(&originals_directory, &x, "file");
                std::fs::write(&x, "v3\n").unwrap();
            },
            std::slice::from_ref(&x),
            cx,
        );
        turns.read_with(cx, |turns, _| {
            let changes = turns.pending_changes(terminal_id).unwrap();
            assert_eq!(
                changes.files["child/x.txt"].accepted,
                pending::Version::Text("v2\n".into())
            );
        });
        // And keeps files in it again, as part of the parent.
        assert!(originals::excluded_folders(&originals_directory).is_empty());
    }

    /// SOLO: A turn only takes the notes the hook made since it started: ones
    /// from a turn that never ended (Solo crashed, say) stay out of it, and
    /// the file is kept again by the next edit.
    #[gpui::test]
    async fn test_notes_from_before_the_turn_are_not_originals(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "t3333333";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            turns.terminals.entry(terminal_id).or_default().key = Some(KEY.to_string());
        });
        // The hook is on, and kept a.txt in an earlier life of the terminal.
        originals::enable(&originals_directory, &folder);
        std::fs::write(folder.join("a.txt"), "v1\n").unwrap();
        let name = std::fs::read_dir(&originals_directory).unwrap().count();
        assert_eq!(name, 1, "just the switch");
        std::fs::write(
            originals_directory.join("0000000000000002.json"),
            serde_json::json!({
                "path": folder.join("a.txt"), "state": "absent", "ingested": false, "at_ms": 5
            })
            .to_string(),
        )
        .unwrap();
        turns.update(cx, |turns, cx| {
            turns.start_turn(
                terminal_view.clone(),
                Some(folder.clone()),
                None,
                WeakEntity::new_invalid(),
                DiagnosticsBefore::default(),
                cx,
            )
        });
        cx.run_until_parked();
        std::fs::write(folder.join("a.txt"), "v2\n").unwrap();
        turns.update(cx, |turns, cx| {
            turns.file_edited(terminal_id, folder.join("a.txt"), cx)
        });
        turns.update(cx, |turns, cx| {
            turns.end_turn(terminal_view.clone(), None, cx)
        });
        cx.run_until_parked();
        turns.read_with(cx, |turns, _| {
            let changes = turns.pending_changes(terminal_id).unwrap();
            // The old note said a.txt wasn't there: not taken. Nothing was
            // kept before this edit, so it's only listed.
            assert!(changes.files.is_empty());
            assert_eq!(changes.unrecorded.len(), 1);
            assert_eq!(changes.unrecorded[0].path, "a.txt");
        });
        assert!(originals::read(&originals_directory).is_empty());
    }

    /// SOLO: Turns of another folder aren't part of a rollback.
    #[gpui::test]
    async fn test_rollback_uses_turns_of_the_same_store(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        for folder in [&first, &second] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join("a.txt"), "before\n").unwrap();
        }
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(temp.path().join("storage"));
        });
        for folder in [&first, &second] {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
            std::fs::write(folder.join("a.txt"), "after\n").unwrap();
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        }
        turns.read_with(cx, |turns, _| {
            let in_first = turns
                .turn(terminal_id, 1)
                .unwrap()
                .store
                .store_dir()
                .to_path_buf();
            let in_second = turns
                .turn(terminal_id, 2)
                .unwrap()
                .store
                .store_dir()
                .to_path_buf();
            assert_ne!(in_first, in_second);
            assert_eq!(
                turns
                    .rollback_befores(terminal_id, 1, &in_first)
                    .turns
                    .len(),
                1
            );
            assert_eq!(
                turns
                    .rollback_befores(terminal_id, 1, &in_second)
                    .turns
                    .len(),
                1
            );
        });
    }

    /// SOLO: A file listed by name is listed by the latest turn that
    /// changed it, so a rollback to before a turn in between lists it.
    #[test]
    fn test_unrecorded_files_keep_their_latest_turn() {
        let temp = tempfile::tempdir().unwrap();
        let store =
            Arc::new(SnapshotStore::open(temp.path(), &temp.path().join("storage")).unwrap());
        let file = |turn| UnrecordedFile {
            path: "a.txt".into(),
            change: FileChange::Modified,
            turn,
        };
        let mut changes = PendingChanges {
            store,
            directory: temp.path().to_path_buf(),
            files: BTreeMap::new(),
            pending: BTreeSet::new(),
            trees: Vec::new(),
            revision: 0,
            used: 0,
            save_error: None,
            unsent: Unsent::default(),
            unrecorded: vec![file(1)],
            unrecorded_history: Vec::new(),
        };
        merge_unrecorded(&mut changes, vec![file(5)]);
        assert_eq!(changes.unrecorded, vec![file(5)]);
        // A restored record is older.
        merge_unrecorded(&mut changes, vec![file(0), file(2)]);
        assert_eq!(changes.unrecorded, vec![file(5)]);
    }

    /// SOLO: Rolling back deletes a file the agent created only as the page
    /// that asked to confirm showed it: if the user changed it since, nothing
    /// is deleted; and what's deleted can be got back with the rollback's undo.
    #[gpui::test]
    async fn test_rolling_back_a_new_file_is_checked_and_undoable(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "t5555555";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            turns.terminals.entry(terminal_id).or_default().key = Some(KEY.to_string());
        });
        turns.update(cx, |turns, cx| {
            turns.start_turn(
                terminal_view.clone(),
                Some(folder.clone()),
                None,
                WeakEntity::new_invalid(),
                DiagnosticsBefore::default(),
                cx,
            )
        });
        cx.run_until_parked();
        keep_original(&originals_directory, &folder.join("new.txt"), "absent");
        std::fs::write(folder.join("new.txt"), "agent wrote this\n").unwrap();
        turns.update(cx, |turns, cx| {
            turns.file_edited(terminal_id, folder.join("new.txt"), cx)
        });
        turns.update(cx, |turns, cx| {
            turns.end_turn(terminal_view.clone(), None, cx)
        });
        cx.run_until_parked();

        let turn = turns.read_with(cx, |turns, _| turns.turn(terminal_id, 1).cloned().unwrap());
        let store = turn.store;
        let befores = turns.read_with(cx, |turns, _| {
            turns.rollback_befores(terminal_id, 1, store.store_dir())
        });
        let target = store.rollback_tree(&befores).unwrap();
        // What the confirmation page shows.
        let (shown, _) = store.snapshot_for_rollback(&target).unwrap();
        // The user edits the file before confirming: nothing is deleted.
        std::fs::write(folder.join("new.txt"), "the user's words\n").unwrap();
        let error = store.restore_if_unchanged(&target, &shown).unwrap_err();
        assert!(error.downcast_ref::<snapshot::WorkTreeChanged>().is_some());
        assert_eq!(
            std::fs::read_to_string(folder.join("new.txt")).unwrap(),
            "the user's words\n"
        );
        // Confirmed again with what's there: it's deleted, and undoing the
        // rollback brings it back with the user's words.
        let (shown, _) = store.snapshot_for_rollback(&target).unwrap();
        let restored = store.restore_if_unchanged(&target, &shown).unwrap();
        assert!(!folder.join("new.txt").exists());
        store.restore(&restored.undo).unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.join("new.txt")).unwrap(),
            "the user's words\n"
        );
    }

    /// SOLO: Two terminals' agents work in the same folder that's too big to
    /// snapshot. Rolling one back must leave alone the existing files the
    /// other changed: they aren't new to the rollback, and aren't its own.
    #[gpui::test]
    async fn test_rolling_back_leaves_the_other_terminals_files(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY_A: &str = "tAAAAAAA";
        const KEY_B: &str = "tBBBBBBB";
        let directory_a = originals::directory(&storage, KEY_A);
        let directory_b = originals::directory(&storage, KEY_B);
        let view_a = display_terminal(cx);
        let view_b = display_terminal(cx);
        let (id_a, id_b) = (view_a.entity_id(), view_b.entity_id());
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            turns.terminals.entry(id_a).or_default().key = Some(KEY_A.to_string());
            turns.terminals.entry(id_b).or_default().key = Some(KEY_B.to_string());
        });
        let start = |view: &Entity<TerminalView>, cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
        };
        let end = |view: &Entity<TerminalView>, cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| turns.end_turn(view.clone(), None, cx));
            cx.run_until_parked();
        };
        let edit = |id: EntityId,
                    directory: &Path,
                    name: &str,
                    text: &str,
                    state: &str,
                    cx: &mut TestAppContext| {
            keep_original(directory, &folder.join(name), state);
            std::fs::write(folder.join(name), text).unwrap();
            turns.update(cx, |turns, cx| turns.file_edited(id, folder.join(name), cx));
        };

        // A edits a.txt and creates new_a.txt; B edits b.txt and creates
        // new_b.txt, in a turn of its own.
        start(&view_a, cx);
        edit(id_a, &directory_a, "a.txt", "a by A\n", "file", cx);
        edit(id_a, &directory_a, "new_a.txt", "new by A\n", "absent", cx);
        end(&view_a, cx);
        start(&view_b, cx);
        edit(id_b, &directory_b, "b.txt", "b by B\n", "file", cx);
        edit(id_b, &directory_b, "new_b.txt", "new by B\n", "absent", cx);
        end(&view_b, cx);

        let turn = turns.read_with(cx, |turns, _| turns.turn(id_a, 1).cloned().unwrap());
        assert_eq!(turn.created, vec!["new_a.txt".to_string()]);
        let store = turn.store;
        let rollback = turns.read_with(cx, |turns, _| {
            turns.rollback_befores(id_a, 1, store.store_dir())
        });
        let target = store.rollback_tree(&rollback).unwrap();
        let (shown, _) = store.snapshot_for_rollback(&target).unwrap();
        let restored = store.restore_if_unchanged(&target, &shown).unwrap();
        let read = |name: &str| std::fs::read_to_string(folder.join(name)).ok();
        // A's own files go back; the other terminal's stay as they are.
        assert_eq!(read("a.txt").as_deref(), Some("v0\n"));
        assert_eq!(read("new_a.txt"), None);
        assert_eq!(read("b.txt").as_deref(), Some("b by B\n"));
        assert_eq!(read("new_b.txt").as_deref(), Some("new by B\n"));
        // And so does undoing it.
        store.restore(&restored.undo).unwrap();
        assert_eq!(read("a.txt").as_deref(), Some("a by A\n"));
        assert_eq!(read("new_a.txt").as_deref(), Some("new by A\n"));
        assert_eq!(read("b.txt").as_deref(), Some("b by B\n"));
        assert_eq!(read("new_b.txt").as_deref(), Some("new by B\n"));
    }

    /// SOLO: A rolls back a file A created that B's agent changed afterwards:
    /// B's change isn't deleted with it. The file is left alone and listed.
    #[gpui::test]
    async fn test_rolling_back_leaves_a_file_the_other_terminal_changed(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY_A: &str = "tAAAAAA2";
        const KEY_B: &str = "tBBBBBB2";
        let directory_a = originals::directory(&storage, KEY_A);
        let directory_b = originals::directory(&storage, KEY_B);
        let view_a = display_terminal(cx);
        let view_b = display_terminal(cx);
        let (id_a, id_b) = (view_a.entity_id(), view_b.entity_id());
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            turns.terminals.entry(id_a).or_default().key = Some(KEY_A.to_string());
            turns.terminals.entry(id_b).or_default().key = Some(KEY_B.to_string());
        });
        let start = |view: &Entity<TerminalView>, cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
        };
        let end = |view: &Entity<TerminalView>, cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| turns.end_turn(view.clone(), None, cx));
            cx.run_until_parked();
        };
        let edit = |id: EntityId,
                    directory: &Path,
                    name: &str,
                    text: &str,
                    state: &str,
                    cx: &mut TestAppContext| {
            keep_original(directory, &folder.join(name), state);
            std::fs::write(folder.join(name), text).unwrap();
            turns.update(cx, |turns, cx| turns.file_edited(id, folder.join(name), cx));
        };
        start(&view_a, cx);
        edit(id_a, &directory_a, "a.txt", "a by A\n", "file", cx);
        edit(id_a, &directory_a, "new_a.txt", "new by A\n", "absent", cx);
        end(&view_a, cx);
        // B's agent changes the file A created.
        start(&view_b, cx);
        edit(
            id_b,
            &directory_b,
            "new_a.txt",
            "new by A, then B\n",
            "file",
            cx,
        );
        end(&view_b, cx);

        let turn = turns.read_with(cx, |turns, _| turns.turn(id_a, 1).cloned().unwrap());
        let store = turn.store;
        let rollback = turns.read_with(cx, |turns, _| {
            turns.rollback_befores(id_a, 1, store.store_dir())
        });
        let target = store.rollback_tree(&rollback).unwrap();
        assert_eq!(
            store.rollback_left_alone(&target),
            vec!["new_a.txt".to_string()]
        );
        let (shown, _) = store.snapshot_for_rollback(&target).unwrap();
        store.restore_if_unchanged(&target, &shown).unwrap();
        let read = |name: &str| std::fs::read_to_string(folder.join(name)).ok();
        assert_eq!(read("a.txt").as_deref(), Some("v0\n"));
        assert_eq!(read("new_a.txt").as_deref(), Some("new by A, then B\n"));
    }

    /// SOLO: A turn's end snapshots the files its recording registered, not
    /// whatever the terminal has registered by the time: the next turn can
    /// start between the two and replace the set, which would leave the file
    /// out and make it look deleted.
    #[gpui::test]
    async fn test_a_turns_end_snapshots_the_files_it_registered(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), "v0\n").unwrap();
        let storage = temp.path().join("storage");
        let store = Arc::new(SnapshotStore::open(&folder, &storage).unwrap());
        store.record_by_file();
        let owner = 7;
        store.set_tracked(owner, ["a.txt".to_string()]);
        let (before, _) = store.snapshot_owned(owner, true).unwrap();
        let started = StartedTurn {
            store: store.clone(),
            before,
            before_large: Arc::new(Vec::new()),
            created: Vec::new(),
            recorded: true,
            paths: vec!["a.txt".to_string()],
            taken: Vec::new(),
        };
        // The next turn starts and replaces what the terminal has.
        store.set_tracked(owner, Vec::<String>::new());
        let (after, _) = snapshot_at_end(&started, owner).unwrap();
        let entries: Vec<String> = store
            .tree_entries(&after)
            .unwrap()
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(entries, vec!["a.txt".to_string()]);
    }

    /// SOLO: The next turn starts the moment the last one's end is called:
    /// the file the last turn edited stays pending with its content, and the
    /// next turn's edit of another file is its own.
    #[gpui::test]
    async fn test_a_turn_starting_right_after_the_last_ends_keeps_its_files(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "tRIGHTAFT";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            let terminal = turns.terminals.entry(terminal_id).or_default();
            terminal.key = Some(KEY.to_string());
            terminal.reviews_open = 1;
        });
        let start = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
        };
        let end = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
        };
        let edit = |name: &str, text: &str, cx: &mut TestAppContext| {
            keep_original(&originals_directory, &folder.join(name), "file");
            std::fs::write(folder.join(name), text).unwrap();
            turns.update(cx, |turns, cx| {
                turns.file_edited(terminal_id, folder.join(name), cx)
            });
        };
        start(cx);
        cx.run_until_parked();
        edit("a.txt", "a1\n", cx);
        // Its end, and the next turn right after, which edits b.txt.
        end(cx);
        start(cx);
        // (The clock has milliseconds: the edit is after the end's time.)
        std::thread::sleep(std::time::Duration::from_millis(20));
        edit("b.txt", "b1\n", cx);
        cx.run_until_parked();
        end(cx);
        cx.run_until_parked();
        let pending = turns.read_with(cx, |turns, _| {
            turns
                .pending_changes(terminal_id)
                .map(|changes| {
                    changes
                        .files
                        .iter()
                        .map(|(path, file)| {
                            (
                                path.clone(),
                                file.accepted.text().map(str::to_string),
                                file.left.text().map(str::to_string),
                            )
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        });
        assert_eq!(
            pending,
            vec![
                (
                    "a.txt".to_string(),
                    Some("v0\n".to_string()),
                    Some("a1\n".to_string())
                ),
                (
                    "b.txt".to_string(),
                    Some("v0\n".to_string()),
                    Some("b1\n".to_string())
                ),
            ]
        );
    }

    /// SOLO: A turn's recording doesn't mark the hook's notes read: its end
    /// does, once the pending changes are recorded, so a failure of the
    /// snapshot after it leaves them.
    #[gpui::test]
    async fn test_recording_a_turn_leaves_the_notes_unread(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), "v0\n").unwrap();
        let storage = temp.path().join("storage");
        let directory = originals::directory(&storage, "tNOTES001");
        let store = Arc::new(SnapshotStore::open(&folder, &storage).unwrap());
        store.record_by_file();
        let (before, _) = store.snapshot_owned(7, true).unwrap();
        let started = StartedTurn {
            store,
            before,
            before_large: Arc::new(Vec::new()),
            created: Vec::new(),
            recorded: true,
            paths: Vec::new(),
            taken: Vec::new(),
        };
        keep_original(&directory, &folder.join("a.txt"), "file");
        let (_, _, _, _, taken) = prepare_recorded_turn(
            &started,
            &[folder.join("a.txt")],
            Some(&directory),
            (0, u64::MAX),
            7,
        )
        .unwrap();
        assert_eq!(taken.len(), 1);
        assert!(
            originals::read(&directory)
                .iter()
                .all(|note| !note.ingested)
        );
    }

    /// SOLO: A turn whose end failed keeps the hook's notes: the next turn
    /// takes them (they're not removed for being from before it started),
    /// and its change is recorded there.
    #[cfg(windows)]
    #[gpui::test]
    async fn test_a_failed_turns_notes_are_kept_for_the_next(cx: &mut TestAppContext) {
        use std::os::windows::fs::OpenOptionsExt;
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "tFAILED01";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            let terminal = turns.terminals.entry(terminal_id).or_default();
            terminal.key = Some(KEY.to_string());
            terminal.reviews_open = 1;
        });
        let start = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
        };
        let end = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        };
        // Turn 1 edits a.txt, which is locked when its end snapshots: it fails.
        start(cx);
        keep_original(&originals_directory, &folder.join("a.txt"), "file");
        std::fs::write(folder.join("a.txt"), "v1\n").unwrap();
        turns.update(cx, |turns, cx| {
            turns.file_edited(terminal_id, folder.join("a.txt"), cx)
        });
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(folder.join("a.txt"))
            .unwrap();
        end(cx);
        drop(lock);
        assert!(turns.read_with(cx, |turns, _| turns.turn(terminal_id, 1).is_none()));
        assert_eq!(
            originals::read(&originals_directory).len(),
            1,
            "the note is there"
        );
        // Turn 2, started more than the slack after the note was made.
        std::thread::sleep(std::time::Duration::from_millis(2_500));
        start(cx);
        end(cx);
        // It took the note: the file as it was before turn 1's edit
        // overrides the start's snapshot, so turn 1's change is counted in
        // turn 2, where it can be rejected or rolled back.
        let notes = originals::read(&originals_directory);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].ingested);
        let pending = turns.read_with(cx, |turns, _| {
            turns.pending_changes(terminal_id).map(|changes| {
                changes
                    .files
                    .iter()
                    .map(|(path, file)| {
                        (
                            path.clone(),
                            file.accepted.text().map(str::to_string),
                            file.left.text().map(str::to_string),
                        )
                    })
                    .collect::<Vec<_>>()
            })
        });
        assert_eq!(
            pending,
            Some(vec![(
                "a.txt".to_string(),
                Some("v0\n".to_string()),
                Some("v1\n".to_string())
            )])
        );
    }

    /// SOLO: The next turn starts before the last one's end landed, in a
    /// folder whose store the terminal doesn't have (so the start can't tell
    /// it's recorded): its start takes the pending files once the end is done,
    /// not the stale ones from when it was called.
    #[gpui::test]
    async fn test_a_start_without_a_known_store_takes_the_pending_files_after_the_end(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "tNOSTORE1";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            let terminal = turns.terminals.entry(terminal_id).or_default();
            terminal.key = Some(KEY.to_string());
            terminal.reviews_open = 1;
        });
        let start = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
        };
        let end = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        };
        start(cx);
        cx.run_until_parked();
        keep_original(&originals_directory, &folder.join("a.txt"), "file");
        std::fs::write(folder.join("a.txt"), "v1\n").unwrap();
        turns.update(cx, |turns, cx| {
            turns.file_edited(terminal_id, folder.join("a.txt"), cx)
        });
        end(cx);
        // The next turn starts as if the end hadn't landed (the pending
        // changes don't have a.txt) in a folder the terminal has no store of.
        let landed = turns.update(cx, |turns, _| {
            let terminal = turns.terminals.get_mut(&terminal_id).unwrap();
            terminal.stores.clear();
            terminal.changes[0].files.remove("a.txt").unwrap()
        });
        start(cx);
        turns.update(cx, |turns, _| {
            let terminal = turns.terminals.get_mut(&terminal_id).unwrap();
            terminal.changes[0]
                .files
                .insert("a.txt".to_string(), landed);
        });
        cx.run_until_parked();
        end(cx);
        let pending = turns.read_with(cx, |turns, _| {
            turns
                .pending_changes(terminal_id)
                .map(|changes| {
                    changes
                        .files
                        .iter()
                        .map(|(path, file)| {
                            (
                                path.clone(),
                                file.accepted.text().map(str::to_string),
                                file.left.text().map(str::to_string),
                            )
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        });
        assert_eq!(
            pending,
            vec![(
                "a.txt".to_string(),
                Some("v0\n".to_string()),
                Some("v1\n".to_string())
            )]
        );
    }

    /// SOLO: A folder already recorded file by file whose pending file can't
    /// be read when a turn starts doesn't fall back to recording for that
    /// turn: the turn's snapshot fails, and that's all.
    #[cfg(windows)]
    #[gpui::test]
    async fn test_an_unreadable_file_at_the_start_does_not_change_how_a_folder_is_recorded(
        cx: &mut TestAppContext,
    ) {
        use std::os::windows::fs::OpenOptionsExt;
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "tLOCKSTAR";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            let terminal = turns.terminals.entry(terminal_id).or_default();
            terminal.key = Some(KEY.to_string());
            terminal.reviews_open = 1;
        });
        let start = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
        };
        let end = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        };
        // Turn 1 edits a.txt, which is pending after it.
        start(cx);
        keep_original(&originals_directory, &folder.join("a.txt"), "file");
        std::fs::write(folder.join("a.txt"), "v1\n").unwrap();
        turns.update(cx, |turns, cx| {
            turns.file_edited(terminal_id, folder.join("a.txt"), cx)
        });
        end(cx);
        let store = turns.read_with(cx, |turns, _| {
            turns.terminals[&terminal_id]
                .stores
                .values()
                .next()
                .unwrap()
                .clone()
        });
        assert!(store.is_recorded());
        // Turn 2 starts while a.txt is locked.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(folder.join("a.txt"))
            .unwrap();
        start(cx);
        assert!(store.is_recorded());
        assert!(!store.is_recorded_for_turn());
        drop(lock);
        end(cx);
    }

    /// SOLO: A turn doesn't take the notes from before the last turn that
    /// landed ended: they're that turn's, or older, even if they're from the
    /// seconds before this one started.
    #[gpui::test]
    async fn test_a_turn_takes_no_notes_from_before_the_last_one_ended(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "tWINDOW01";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            let terminal = turns.terminals.entry(terminal_id).or_default();
            terminal.key = Some(KEY.to_string());
            terminal.reviews_open = 1;
        });
        let start = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
        };
        let end = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        };
        // Turn 1 edits a.txt and lands.
        start(cx);
        keep_original(&originals_directory, &folder.join("a.txt"), "file");
        std::fs::write(folder.join("a.txt"), "v1\n").unwrap();
        turns.update(cx, |turns, cx| {
            turns.file_edited(terminal_id, folder.join("a.txt"), cx)
        });
        end(cx);
        let landed = turns.read_with(cx, |turns, _| {
            turns.terminals[&terminal_id].landed_ms[&folder]
        });
        // A note of b.txt from just before that turn ended, unread (of an
        // agent that was still running): turn 2 starts right after, within
        // the slack of it.
        keep_original_at(
            &originals_directory,
            &folder.join("b.txt"),
            "file",
            landed - 500,
        );
        std::fs::write(folder.join("b.txt"), "b changed meanwhile\n").unwrap();
        start(cx);
        end(cx);
        // It was removed as an old one, not taken by turn 2: only turn 1's
        // (read) note is left.
        let notes = originals::read(&originals_directory);
        assert_eq!(
            notes
                .iter()
                .map(|note| note.path.clone())
                .collect::<Vec<_>>(),
            vec![folder.join("a.txt")]
        );
    }

    /// SOLO: A note the hook left with nothing kept (a turn that failed left
    /// it) puts its file in the list by name, though the turn didn't report
    /// the file.
    #[gpui::test]
    async fn test_a_skipped_note_lists_its_file_by_name(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), "v0\n").unwrap();
        let storage = temp.path().join("storage");
        let directory = originals::directory(&storage, "tSKIPPED1");
        let store = Arc::new(SnapshotStore::open(&folder, &storage).unwrap());
        store.record_by_file();
        let (before, _) = store.snapshot_owned(7, true).unwrap();
        let started = StartedTurn {
            store,
            before,
            before_large: Arc::new(Vec::new()),
            created: Vec::new(),
            recorded: true,
            paths: Vec::new(),
            taken: Vec::new(),
        };
        keep_original(&directory, &folder.join("a.txt"), "skipped");
        let (_, unrecorded, _, _, taken) =
            prepare_recorded_turn(&started, &[], Some(&directory), (0, u64::MAX), 7).unwrap();
        assert_eq!(unrecorded, vec![folder.join("a.txt")]);
        assert_eq!(taken.len(), 1);
    }

    /// SOLO: A note whose copy never came (the hook was killed) is removed
    /// once it's been a while.
    #[test]
    fn test_a_stuck_note_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("originals");
        std::fs::create_dir_all(&directory).unwrap();
        let note = |name: &str, at_ms: u64| {
            std::fs::write(
                directory.join(format!("{name}.json")),
                serde_json::json!({
                    "path": temp.path().join("a.txt"),
                    "state": "file",
                    "ingested": false,
                    "at_ms": at_ms,
                })
                .to_string(),
            )
            .unwrap();
        };
        note("recent", now_ms());
        note("stuck", now_ms() - 11 * 60 * 1000);
        assert!(originals::read(&directory).is_empty());
        assert!(
            directory.join("recent.json").exists(),
            "it may still be coming"
        );
        assert!(!directory.join("stuck.json").exists());
    }

    /// SOLO: The files listed by name are those the terminal's own agent
    /// changed: a file another terminal records isn't skipped for it.
    #[gpui::test]
    async fn test_unrecorded_files_skip_only_the_terminals_own(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), "v0\n").unwrap();
        let storage = temp.path().join("storage");
        let store = SnapshotStore::open(&folder, &storage).unwrap();
        store.track(2, ["a.txt".to_string()]);
        let listed = unrecorded_files(
            &store,
            1,
            &[folder.join("a.txt")],
            None,
            &HashSet::default(),
        );
        assert_eq!(
            listed.into_iter().map(|file| file.path).collect::<Vec<_>>(),
            vec!["a.txt".to_string()]
        );
        let listed = unrecorded_files(
            &store,
            2,
            &[folder.join("a.txt")],
            None,
            &HashSet::default(),
        );
        assert!(listed.is_empty());
    }

    /// SOLO: A file the agent made too big to snapshot is left alone by a
    /// rollback, which says so, as in a snapshotted folder.
    #[gpui::test]
    async fn test_rolling_back_leaves_files_too_big_to_snapshot(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "t6666666";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            turns.max_untracked_file_bytes = Some(20);
            turns.terminals.entry(terminal_id).or_default().key = Some(KEY.to_string());
        });
        turns.update(cx, |turns, cx| {
            turns.start_turn(
                terminal_view.clone(),
                Some(folder.clone()),
                None,
                WeakEntity::new_invalid(),
                DiagnosticsBefore::default(),
                cx,
            )
        });
        cx.run_until_parked();
        // a.txt is edited, and then grows past the limit.
        keep_original(&originals_directory, &folder.join("a.txt"), "file");
        std::fs::write(folder.join("a.txt"), "a small change\n").unwrap();
        turns.update(cx, |turns, cx| {
            turns.file_edited(terminal_id, folder.join("a.txt"), cx)
        });
        turns.update(cx, |turns, cx| {
            turns.end_turn(terminal_view.clone(), None, cx)
        });
        cx.run_until_parked();
        std::fs::write(folder.join("a.txt"), "a file that is far too big\n").unwrap();

        let turn = turns.read_with(cx, |turns, _| turns.turn(terminal_id, 1).cloned().unwrap());
        let store = turn.store;
        let rollback = turns.read_with(cx, |turns, _| {
            turns.rollback_befores(terminal_id, 1, store.store_dir())
        });
        let target = store.rollback_tree(&rollback).unwrap();
        let (shown, large) = store.snapshot_for_rollback(&target).unwrap();
        assert_eq!(
            large
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            vec!["a.txt"]
        );
        let restored = store.restore_if_unchanged(&target, &shown).unwrap();
        assert_eq!(restored.large_files, vec!["a.txt".to_string()]);
        assert_eq!(
            std::fs::read_to_string(folder.join("a.txt")).unwrap(),
            "a file that is far too big\n"
        );
    }

    /// SOLO: How a folder is recorded can change between turns, and each turn
    /// keeps the way it was: a turn that started recorded file by file ends
    /// that way even if the store is set to snapshot whole by then, and a
    /// rollback over turns of both ways is refused instead of comparing a
    /// partial snapshot with a whole one (which would delete the folder).
    #[gpui::test]
    async fn test_a_turn_keeps_how_it_was_recorded(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "t7777777";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            turns.terminals.entry(terminal_id).or_default().key = Some(KEY.to_string());
        });
        let start = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
        };
        let edit = |name: &str, text: &str, cx: &mut TestAppContext| {
            keep_original(&originals_directory, &folder.join(name), "file");
            std::fs::write(folder.join(name), text).unwrap();
            turns.update(cx, |turns, cx| {
                turns.file_edited(terminal_id, folder.join(name), cx)
            });
        };
        let end = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        };

        // Turn 1 is recorded file by file. The store is set to snapshot
        // whole while it's under way, as if the next turn had started.
        start(cx);
        let store = turns.read_with(cx, |turns, _| {
            turns.terminals[&terminal_id]
                .stores
                .values()
                .next()
                .unwrap()
                .clone()
        });
        edit("a.txt", "a1\n", cx);
        store.set_recorded_for_test(false);
        end(cx);
        let first = turns.read_with(cx, |turns, _| turns.turn(terminal_id, 1).cloned().unwrap());
        assert!(first.recorded);
        assert_eq!(
            first
                .changed
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            vec!["a.txt"],
            "its end is still recorded file by file"
        );

        // The folder shrinks: turn 2 is snapshotted whole.
        turns.update(cx, |turns, _| {
            turns.max_files_outside_repository = Some(20_000)
        });
        store.set_recorded_for_test(false);
        turns.update(cx, |turns, _| {
            turns
                .terminals
                .get_mut(&terminal_id)
                .unwrap()
                .stores
                .clear();
        });
        std::fs::remove_file(store.store_dir().join("index")).ok();
        start(cx);
        std::fs::write(folder.join("b.txt"), "b1\n").unwrap();
        end(cx);
        let second = turns.read_with(cx, |turns, _| turns.turn(terminal_id, 2).cloned().unwrap());
        assert!(!second.recorded);

        // Rolling back over both is refused; nothing is deleted. Rolling back
        // the whole-snapshot turn alone works.
        let both = turns.read_with(cx, |turns, _| {
            turns.rollback_befores(terminal_id, 1, store.store_dir())
        });
        let error = store.rollback_tree(&both).unwrap_err();
        assert!(
            error.downcast_ref::<snapshot::MixedRollback>().is_some(),
            "{error:#}"
        );
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            assert!(folder.join(name).exists());
        }
        let last = turns.read_with(cx, |turns, _| {
            turns.rollback_befores(terminal_id, 2, store.store_dir())
        });
        let target = second.store.rollback_tree(&last).unwrap();
        let (shown, _) = second.store.snapshot_for_rollback(&target).unwrap();
        second.store.restore_if_unchanged(&target, &shown).unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.join("b.txt")).unwrap(),
            "v0\n"
        );
        assert_eq!(
            std::fs::read_to_string(folder.join("a.txt")).unwrap(),
            "a1\n"
        );
        assert!(folder.join("c.txt").exists() && folder.join("d.txt").exists());
    }

    /// SOLO: What the hook kept in a folder before a turn started isn't an
    /// original for it, whichever turn is the terminal's first: a note of a
    /// file edited by an earlier turn (in another folder, say) must not
    /// become what the user accepted of the file after they've changed it.
    #[gpui::test]
    async fn test_a_turn_only_takes_notes_from_after_it_started(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "t8888888";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.max_files_outside_repository = Some(2);
            turns.terminals.entry(terminal_id).or_default().key = Some(KEY.to_string());
        });
        let run_turn = |edit: &dyn Fn(), name: &str, cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
            edit();
            turns.update(cx, |turns, cx| {
                turns.file_edited(terminal_id, folder.join(name), cx)
            });
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        };
        // The terminal's first turn is over: this isn't about the sweep a
        // restart does.
        run_turn(
            &|| {
                keep_original(&originals_directory, &folder.join("c.txt"), "file");
                std::fs::write(folder.join("c.txt"), "c1\n").unwrap();
            },
            "c.txt",
            cx,
        );
        // An old note of a.txt, from the hook in an earlier turn of an agent
        // elsewhere (v0), and the user has changed the file since.
        let a_note = keep_original_at(
            &originals_directory,
            &folder.join("a.txt"),
            "file",
            now_ms() - 3_600_000,
        );
        std::fs::write(folder.join("a.txt"), "v2 by the user\n").unwrap();
        run_turn(
            &|| {
                // The hook sees a note already (the old one) and keeps nothing.
                keep_original(&originals_directory, &folder.join("a.txt"), "file");
                std::fs::write(folder.join("a.txt"), "v3 by the agent\n").unwrap();
            },
            "a.txt",
            cx,
        );
        turns.read_with(cx, |turns, _| {
            let changes = turns.pending_changes(terminal_id).unwrap();
            // Not v0: nothing was kept of a.txt in this turn, so it's listed.
            assert!(
                !changes.files.contains_key("a.txt"),
                "{:?}",
                changes.files.get("a.txt")
            );
            assert!(changes.unrecorded.iter().any(|file| file.path == "a.txt"));
        });
        assert!(!a_note.exists(), "the old note is removed");
    }

    /// SOLO: A file listed by name stays in the history a rollback goes by
    /// after the list of the next turn replaces it.
    #[gpui::test]
    async fn test_files_listed_by_name_are_kept_for_rollbacks(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("big");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(folder.join(name), "v0\n").unwrap();
        }
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(temp.path().join("storage"));
            turns.max_files_outside_repository = Some(2);
        });
        let run_turn = |name: &str, cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
            cx.run_until_parked();
            std::fs::write(folder.join(name), "changed by a command\n").unwrap();
            // Reported, with nothing kept: listed by name.
            turns.update(cx, |turns, cx| {
                turns.file_edited(terminal_id, folder.join(name), cx)
            });
            turns.update(cx, |turns, cx| {
                turns.end_turn(terminal_view.clone(), None, cx)
            });
            cx.run_until_parked();
        };
        run_turn("a.txt", cx);
        run_turn("b.txt", cx);
        turns.read_with(cx, |turns, _| {
            let changes = turns.pending_changes(terminal_id).unwrap();
            // Without a review open, the second turn's list replaced the first.
            assert_eq!(
                changes
                    .unrecorded
                    .iter()
                    .map(|file| file.path.as_str())
                    .collect::<Vec<_>>(),
                vec!["b.txt"]
            );
            let mut history: Vec<(&str, usize)> = changes
                .unrecorded_history
                .iter()
                .map(|file| (file.path.as_str(), file.turn))
                .collect();
            history.sort();
            assert_eq!(history, vec![("a.txt", 1), ("b.txt", 2)]);
        });
    }

    /// SOLO: In the first turn in a folder that turns out to be snapshotted
    /// as a whole, the agent can edit while the snapshot is being taken (a
    /// big folder takes a while), and a file being written is left out of a
    /// first snapshot: the turn would see it as created, and rolling back
    /// would delete the user's file. What the hook kept before the edit is
    /// the file as it was.
    #[gpui::test]
    async fn test_edit_during_the_first_snapshot_keeps_the_original(cx: &mut TestAppContext) {
        crate::tests::init_test(cx).await;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("small");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt"] {
            std::fs::write(
                folder.join(name),
                "v0
",
            )
            .unwrap();
        }
        let storage = temp.path().join("storage");
        const KEY: &str = "t9999999";
        let originals_directory = originals::directory(&storage, KEY);
        let terminal_view = display_terminal(cx);
        let terminal_id = terminal_view.entity_id();
        let turns = cx.update(|cx| AgentTurns::global(cx));
        turns.update(cx, |turns, _| {
            turns.storage_root = Some(storage.clone());
            turns.terminals.entry(terminal_id).or_default().key = Some(KEY.to_string());
        });
        let start = |cx: &mut TestAppContext| {
            turns.update(cx, |turns, cx| {
                turns.start_turn(
                    terminal_view.clone(),
                    Some(folder.clone()),
                    None,
                    WeakEntity::new_invalid(),
                    DiagnosticsBefore::default(),
                    cx,
                )
            });
        };
        // A turn without changes first: what a restart sweeps is swept.
        start(cx);
        cx.run_until_parked();
        turns.update(cx, |turns, cx| {
            turns.end_turn(terminal_view.clone(), None, cx)
        });
        cx.run_until_parked();
        start(cx);
        // The hook keeps a.txt, and the agent writes it: before the snapshot
        // of the turn's start is taken. (Windows leaves a file out that's
        // being written; here the snapshot sees the new text.)
        originals::enable(&originals_directory, &folder);
        keep_original(&originals_directory, &folder.join("a.txt"), "file");
        std::fs::write(
            folder.join("a.txt"),
            "v1 by the agent
",
        )
        .unwrap();
        turns.update(cx, |turns, cx| {
            turns.file_edited(terminal_id, folder.join("a.txt"), cx)
        });
        cx.run_until_parked();
        turns.update(cx, |turns, cx| {
            turns.end_turn(terminal_view.clone(), None, cx)
        });
        cx.run_until_parked();
        turns.read_with(cx, |turns, _| {
            let turn = turns.turn(terminal_id, 2).expect("the turn is recorded");
            assert!(!turn.recorded);
            assert_eq!(
                turn.changed
                    .iter()
                    .map(|file| file.path.as_str())
                    .collect::<Vec<_>>(),
                vec!["a.txt"]
            );
            let changes = turns.pending_changes(terminal_id).unwrap();
            assert_eq!(
                changes.files["a.txt"].accepted,
                pending::Version::Text("v0\n".into())
            );
        });
        assert!(originals::read(&originals_directory).is_empty());
    }

    #[test]
    fn test_changed_files_leave_out_removed_directories() {
        let files = BTreeMap::from_iter([
            (PathBuf::from("dir"), FileChange::Deleted),
            (PathBuf::from("dir").join("a"), FileChange::Deleted),
            (PathBuf::from("dir").join("b"), FileChange::Deleted),
            (PathBuf::from("dir-2"), FileChange::Deleted),
            (PathBuf::from("file"), FileChange::Modified),
        ]);
        assert_eq!(
            changed_files(files),
            vec![
                (PathBuf::from("dir").join("a"), FileChange::Deleted),
                (PathBuf::from("dir").join("b"), FileChange::Deleted),
                (PathBuf::from("dir-2"), FileChange::Deleted),
                (PathBuf::from("file"), FileChange::Modified),
            ]
        );
    }

    #[test]
    fn test_is_within() {
        let directory = Path::new(if cfg!(windows) {
            r"C:\Work\Project"
        } else {
            "/work/project"
        });
        assert!(is_within(&directory.join("a.txt"), directory));
        assert!(!is_within(
            &directory.with_file_name("Project2").join("a"),
            directory
        ));
        if cfg!(windows) {
            assert!(is_within(Path::new(r"c:\work\project\a.txt"), directory));
        }
    }

    #[test]
    fn test_claude_project_name() {
        assert_eq!(
            claude_project_name(Path::new(r"D:\ZHarness")),
            "D--ZHarness"
        );
        assert_eq!(
            claude_project_name(Path::new("/home/me/my_project.v2")),
            "-home-me-my-project-v2"
        );
    }

    #[test]
    fn test_last_prompt_in_transcript() {
        let transcript = [
            r#"{"type":"last-prompt","lastPrompt":"first","sessionId":"s"}"#,
            r#"{"type":"user","message":{"content":"mentions \"last-prompt\""}}"#,
            r#"{"type":"last-prompt","lastPrompt":"  fix the bug\nin main  ","sessionId":"s"}"#,
            r#"{"type":"assistant","message":{}}"#,
            r#"{"type":"last-prom"#,
        ]
        .join("\n");
        assert_eq!(
            last_prompt_in_transcript(&transcript).as_deref(),
            Some("fix the bug\nin main")
        );
        assert_eq!(last_prompt_in_transcript("{}"), None);
    }
}
