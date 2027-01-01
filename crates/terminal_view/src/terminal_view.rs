pub mod agent_board;
pub mod agent_cli;
mod agent_context;
mod agent_detection;
mod agent_install;
mod agent_resume;
mod agent_session;
mod agent_status;
mod agent_tab;
pub mod agent_tasks;
mod agent_timeline;
mod agent_turns;
pub mod command_blocks;
mod command_notifications;
mod failures;
mod follow_working_directory;
pub mod input;
#[cfg(test)]
mod link_corpus_tests;
mod dev_server_preview;
mod link_menu;
#[cfg(windows)]
mod lone_hosts;
mod mermaid_preview;
mod mermaid_viewer;
#[cfg(test)]
mod output_perf_tests;
mod persistence;
mod run_workflow;
mod running_program;
mod session_contents;
mod session_files;
#[cfg(test)]
mod smoke_tests;
mod split_workspace_modal;
mod tab_title;
pub mod terminal_element;
pub mod terminal_panel;
mod terminal_path_like_target;
pub mod terminal_scrollbar;
mod voice_row;
mod workspace_grouping;
mod workspace_terminals;

pub use agent_status::AgentTurnEvent;
#[cfg(windows)]
pub use lone_hosts::look_for_lone_terminal_hosts;

/// SOLO: terminal hosts only run on Windows.
#[cfg(not(windows))]
pub fn look_for_lone_terminal_hosts(_: &mut App) {}
use command_blocks::{
    CopyCommandBlock, CopyCommandBlockCommand, CopyCommandBlockOutput, SaveCommandBlockAsWorkflow,
    SendCommandBlockToAgent, SendFailuresToAgent,
};
use editor::{
    Editor, EditorSettings, actions::SelectAll, blink_manager::BlinkManager,
    ui_scrollbar_settings_from_raw,
};
use gpui::{
    Action, AnyElement, App, ClipboardEntry, Corners, DismissEvent, Entity, EventEmitter,
    ExternalPaths, FocusHandle, Focusable, Font, KeyContext, KeyDownEvent, Keystroke, MouseButton,
    MouseDownEvent, Pixels, Point as GpuiPoint, Rems, Render, ScrollEvent, Styled, Subscription,
    Task, TaskExt, WeakEntity, actions, anchored, deferred, div,
};
use input::TerminalInput;
use menu;
use persistence::TerminalDb;
use project::{Project, ProjectEntryId, search::SearchQuery};
use schemars::JsonSchema;
use serde::Deserialize;
use settings::{
    SeedQuerySetting, Settings, SettingsStore, TerminalBell, TerminalBlink, WorkingDirectory,
};
use solo_actions::{agent::AddSelectionToThread, assistant::InlineAssist};
use std::{
    any::Any,
    cmp, mem,
    ops::Range as StdRange,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use task::TaskId;
use terminal::{
    Clear, Copy, Event, HoveredWord, MaybeNavigationTarget, Modes, MouseInputMode, Paste,
    PasteText, Point, Range, ScrollLineDown, ScrollLineUp, ScrollPageDown, ScrollPageUp,
    ScrollToBottom, ScrollToTop, Search, ShowCharacterPalette, TaskState, TaskStatus, Terminal,
    TerminalBounds, ToggleViMode,
    terminal_settings::{CursorShape, TerminalSettings},
};
use terminal_element::TerminalElement;
use terminal_panel::TerminalPanel;
use terminal_path_like_target::hover_path_like_target;
use terminal_scrollbar::TerminalScrollHandle;
use ui::{
    ContextMenu, ScrollAxes, Scrollbars, Tooltip, WithScrollbar,
    prelude::*,
    scrollbars::{self, ScrollbarVisibility},
};
use util::ResultExt;
use workspace::{
    CloseActiveItem, DraggedSelection, DraggedTab, NewCenterTerminal, NewTerminal, OpenOptions,
    Pane, ToolbarItemLocation, Workspace, WorkspaceId, delete_unloaded_items,
    item::{
        HighlightedText, Item, ItemEvent, SerializableItem, TabContentParams, TabTooltipContent,
    },
    register_serializable_item,
    searchable::{
        Direction, SearchEvent, SearchOptions, SearchToken, SearchableItem, SearchableItemHandle,
    },
};

struct ImeState {
    marked_text: String,
}

fn viewport_line_for_point(point: Point, display_offset: usize) -> Option<usize> {
    let display_offset = i32::try_from(display_offset).unwrap_or(i32::MAX);
    let line = point.line.saturating_add(display_offset);
    if line < 0 {
        None
    } else {
        usize::try_from(line).ok()
    }
}

const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(500);

/// Event to transmit the scroll from the element to the view
#[derive(Clone, Debug, PartialEq)]
pub struct ScrollTerminal(pub i32);

/// Sends the specified text directly to the terminal.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct SendText(String);

/// Sends a keystroke sequence to the terminal.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct SendKeystroke(String);

actions!(
    terminal,
    [
        /// SOLO: Explains why the agent in the terminal shows its status:
        /// a hook report, a screen rule, or its output.
        ExplainAgentStatus,
        /// Reruns the last executed task in the terminal.
        RerunTask,
    ]
);

/// Renames the terminal tab.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct RenameTerminal;

pub fn init(cx: &mut App) {
    // SOLO: terminal hosts outlive Solo going, see `terminal::init`.
    terminal::init(cx);
    terminal_panel::init(cx);
    command_notifications::init(cx);
    follow_working_directory::init(cx);
    agent_tasks::init(cx);
    agent_install::init(cx);
    run_workflow::init(cx);
    agent_turns::init(cx);
    agent_context::init(cx);
    agent_board::init(cx);
    workspace_terminals::init(cx);
    workspace_grouping::init(cx);
    // SOLO: quitting asks about, and ends, terminals left running whose tab
    // isn't open yet.
    #[cfg(windows)]
    lone_hosts::init(cx);
    // SOLO: Solo's IDE tools for agents in its terminals.
    solo_ide_tools::init(cx);
    sync_global_agent_hooks(cx);

    register_serializable_item::<TerminalView>(cx);

    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(TerminalView::deploy);
        workspace.register_action(open_workflows_file);
    })
    .detach();
}

/// SOLO: Keeps the status hooks in the config of the agents listed in the
/// `global_agent_hooks` setting (Kimi Code CLI, MastraCode), and takes them
/// out of the others', whenever the list changes.
fn sync_global_agent_hooks(cx: &mut App) {
    let mut applied: Option<Vec<String>> = None;
    let mut sync = move |cx: &mut App| {
        let enabled = TerminalSettings::get_global(cx).global_agent_hooks.clone();
        if applied.as_ref() == Some(&enabled) {
            return;
        }
        applied = Some(enabled.clone());
        cx.background_spawn(async move { terminal::global_agent_hooks::apply(&enabled) })
            .detach();
    };
    sync(cx);
    cx.observe_global::<settings::SettingsStore>(sync).detach();
}

fn open_workflows_file(
    workspace: &mut Workspace,
    _: &input::OpenWorkflowsFile,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    match input::workflows::ensure_file() {
        Ok(path) => workspace
            .open_abs_path(path, OpenOptions::default(), window, cx)
            .detach_and_log_err(cx),
        Err(error) => log::error!("failed to create the workflows file: {error:#}"),
    }
}

/// SOLO: the pipes of the terminal hosts new terminals run in, for tests: they
/// don't start one. Each has its own, as in Solo: `pipe`, `pipe-2`, ...
#[cfg(test)]
pub(crate) struct HostForTest {
    pipe: Option<String>,
    terminals: std::cell::Cell<usize>,
}

#[cfg(test)]
impl HostForTest {
    pub(crate) fn new(pipe: Option<String>) -> Self {
        Self {
            pipe,
            terminals: Default::default(),
        }
    }

    fn next(&self) -> Option<String> {
        let pipe = self.pipe.as_deref()?;
        let terminal = self.terminals.get() + 1;
        self.terminals.set(terminal);
        Some(if terminal == 1 {
            pipe.to_string()
        } else {
            format!("{pipe}-{terminal}")
        })
    }
}

#[cfg(test)]
impl gpui::Global for HostForTest {}

/// SOLO: saved terminals that are restored only once told to, for tests of
/// what is restored first.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct HeldForTest(
    pub(crate) collections::HashMap<workspace::ItemId, futures::channel::oneshot::Receiver<()>>,
);

#[cfg(test)]
impl gpui::Global for HeldForTest {}

pub struct BlockProperties {
    pub height: u8,
    pub render: Box<dyn Send + Fn(&mut BlockContext) -> AnyElement>,
}

pub struct BlockContext<'a, 'b> {
    pub window: &'a mut Window,
    pub context: &'b mut App,
    pub dimensions: TerminalBounds,
}

///A terminal view, maintains the PTY's file handles and communicates with the terminal
pub struct TerminalView {
    terminal: Entity<Terminal>,
    workspace: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    focus_handle: FocusHandle,
    //Currently using iTerm bell, show bell emoji in tab until input is received
    has_bell: bool,
    context_menu: Option<(Entity<ContextMenu>, GpuiPoint<Pixels>, Subscription)>,
    cursor_shape: CursorShape,
    blink_manager: Entity<BlinkManager>,
    mode: TerminalMode,
    /// Corner radii for the terminal's background, for when it's embedded in a
    /// container with rounded corners.
    ///
    /// GPUI can't clip children to rounded corners, so without this the square
    /// background paints over the container's corners. Only the background is
    /// rounded, terminal content isn't clipped.
    background_corner_radii: Option<Corners<Rems>>,
    content_top_padding: Rems,
    read_only: bool,
    // Explicit override for whether workspace-specific context menu actions are shown.
    // When `None`, visibility is derived from `mode` (hidden for embedded terminals).
    show_workspace_actions: Option<bool>,
    blinking_terminal_enabled: bool,
    needs_serialize: bool,
    custom_title: Option<String>,
    hover: Option<HoverTarget>,
    hover_tooltip_update: Task<()>,
    /// SOLO: resolving a clicked path link, for its menu.
    link_menu_task: Task<()>,
    /// SOLO: closes the link menu when the user types.
    link_menu_keystrokes: Option<Subscription>,
    #[cfg(test)]
    shown_link_menu: Option<Vec<link_menu::LinkMenuItem>>,
    #[cfg(test)]
    performed_link_items: Vec<link_menu::LinkMenuItem>,
    workspace_id: Option<WorkspaceId>,
    show_breadcrumbs: bool,
    block_below_cursor: Option<Rc<BlockProperties>>,
    /// SOLO: index of the selected shell integration command block.
    selected_command_block: Option<usize>,
    /// SOLO: repaints every second while a command runs, for its timer.
    running_command_ticker: Option<Task<()>>,
    /// SOLO: the Warp-style input editor, once the shell supports it.
    input: Option<Entity<TerminalInput>>,
    /// SOLO: how wide it was last drawn.
    width: Option<Pixels>,
    /// SOLO: and how wide its rows were, which end at the scrollbar.
    row_width: Option<Pixels>,
    /// SOLO: what it last showed of voice input.
    shown_voice: Option<voice_input::Shown>,
    /// SOLO: a workflow's command to put in the input once it shows.
    pending_workflow: Option<String>,
    /// SOLO: a line below the input, "Press Enter to run", while an install
    /// command waits in it, until a command starts.
    install_hint: Option<SharedString>,
    /// SOLO: the hint to show once `pending_workflow`, an install command,
    /// is in the input.
    pending_install_hint: Option<SharedString>,
    /// SOLO: saves the contents to show them again after a restart.
    save_contents: Task<()>,
    save_contents_scheduled: bool,
    /// SOLO: whether the view rendered since output last redrew it. A
    /// terminal in a background tab doesn't render, so its output redraws
    /// the window once, not on every batch (up to 250 a second).
    rendered_since_output: bool,
    /// SOLO: the item this terminal was restored from, whose saved contents
    /// are deleted once this one's are saved.
    restored_from: Option<workspace::ItemId>,
    /// SOLO: the terminal host the saved terminal it was restored from ran
    /// in (or the host it was opened for), which it holds even when that one
    /// was gone and another started: see `uses_host`.
    saved_host: Option<String>,
    /// SOLO: the agent command saved for the terminal it was restored from,
    /// when it connected again to the host still running it: to tell the
    /// agent among what runs under its shell (see `reconnected_agent`).
    reconnected_agent_hint: Option<String>,
    /// SOLO: as if a terminal host with this pipe held the console.
    #[cfg(test)]
    pub(crate) host_for_test: Option<String>,
    agent_activity: agent_status::AgentActivity,
    /// SOLO: which workspace tab the terminal belongs in.
    grouping: workspace_grouping::GroupingState,
    /// SOLO: restored when Solo started, until its shell shows a prompt.
    restored_at_startup: bool,
    /// SOLO: the agent session saved to offer continuing after a restart.
    agent_resume: agent_resume::AgentResumeState,
    /// SOLO: the session of the agent the terminal runs, from the agent's records.
    agent_session: agent_session::AgentSessionBinding,
    /// SOLO: what the tab showed when output last updated it.
    shown_tab: Option<ShownTab>,
    /// SOLO: what the tab title caches.
    tab_title: tab_title::TitleState,
    scroll_top: Pixels,
    scroll_handle: TerminalScrollHandle,
    ime_state: Option<ImeState>,
    self_handle: WeakEntity<Self>,
    rename_editor: Option<Entity<Editor>>,
    rename_editor_subscription: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
    _terminal_subscriptions: Vec<Subscription>,
}

/// SOLO: what a terminal's tab shows, see `update_tab_after_output`.
#[derive(PartialEq)]
struct ShownTab {
    title: String,
    task_status: Option<TaskStatus>,
    agent_status: Option<agent_status::AgentStatus>,
    has_bell: bool,
}

#[derive(Default, Clone)]
pub enum TerminalMode {
    #[default]
    Standalone,
    Embedded {
        max_lines_when_unfocused: Option<usize>,
    },
}

#[derive(Clone)]
pub enum ContentMode {
    Scrollable,
    Inline {
        displayed_lines: usize,
        total_lines: usize,
    },
}

impl ContentMode {
    pub fn is_limited(&self) -> bool {
        match self {
            ContentMode::Scrollable => false,
            ContentMode::Inline {
                displayed_lines,
                total_lines,
            } => displayed_lines < total_lines,
        }
    }

    pub fn is_scrollable(&self) -> bool {
        matches!(self, ContentMode::Scrollable)
    }
}

#[derive(Debug)]
#[cfg_attr(test, derive(Clone, Eq, PartialEq))]
struct HoverTarget {
    tooltip: String,
    hovered_word: HoveredWord,
}

impl EventEmitter<Event> for TerminalView {}
impl EventEmitter<ItemEvent> for TerminalView {}
impl EventEmitter<SearchEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TerminalView {
    ///Create a new Terminal in the current working directory or the user's home directory
    pub fn deploy(
        workspace: &mut Workspace,
        action: &NewCenterTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let local = action.local;
        let working_directory = default_working_directory(workspace, cx);
        TerminalPanel::add_center_terminal(workspace, window, cx, move |project, cx| {
            if local {
                project.create_local_terminal(cx)
            } else {
                project.create_terminal_shell(working_directory, cx)
            }
        })
        .detach_and_log_err(cx);
    }

    pub fn new(
        terminal: Entity<Terminal>,
        workspace: WeakEntity<Workspace>,
        workspace_id: Option<WorkspaceId>,
        project: WeakEntity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let workspace_handle = workspace.clone();
        let terminal_subscriptions =
            subscribe_for_terminal_events(&terminal, workspace, window, cx);
        // SOLO: a closed terminal's agent leaves its workspace's tab.
        cx.on_release(|_, cx| workspace::agent_activity::notify(cx))
            .detach();

        let focus_handle = cx.focus_handle();
        let focus_in = cx.on_focus_in(&focus_handle, window, |terminal_view, window, cx| {
            terminal_view.focus_in(window, cx);
        });
        let focus_out = cx.on_focus_out(
            &focus_handle,
            window,
            |terminal_view, _event, window, cx| {
                terminal_view.focus_out(window, cx);
            },
        );
        let cursor_shape = TerminalSettings::get_global(cx).cursor_shape;

        let scroll_handle = TerminalScrollHandle::new(terminal.read(cx));

        let blink_manager = cx.new(|cx| {
            BlinkManager::new(
                CURSOR_BLINK_INTERVAL,
                |cx| {
                    !matches!(
                        TerminalSettings::get_global(cx).blinking,
                        TerminalBlink::Off
                    )
                },
                cx,
            )
        });

        let mut subscriptions = vec![
            focus_in,
            focus_out,
            cx.observe(&blink_manager, |_, _, cx| cx.notify()),
            // SOLO: coming back to the window sees the terminal you were in,
            // even if the window wasn't redrawn while away.
            cx.observe_window_activation(window, |terminal_view, window, cx| {
                if terminal_view.is_watched(window, cx) {
                    terminal_view.agent_seen(window, cx);
                }
            }),
            cx.observe_global::<SettingsStore>(Self::settings_changed),
            // SOLO: the user quit: what runs ends with Solo.
            workspace::solo_quit::observe_quitting(cx, |terminal_view, cx| {
                terminal_view.update_keep_running(cx);
            }),
            cx.on_app_quit(|terminal_view, cx| {
                let keep = terminal_view.update_keep_running(cx);
                if let Some(pipe) = terminal_view.host_pipe(cx) {
                    log::debug!("quitting: terminal host {pipe} keeps running: {keep}");
                }
                let contents = terminal_view.contents_to_save(cx);
                cx.background_spawn(async move {
                    if let Some(contents) = contents {
                        contents.write().log_err();
                    }
                })
            }),
        ];
        subscriptions.extend(Self::follow_voice_input(window, cx));

        Self {
            terminal,
            workspace: workspace_handle,
            project,
            has_bell: false,
            focus_handle,
            context_menu: None,
            cursor_shape,
            blink_manager,
            blinking_terminal_enabled: false,
            hover: None,
            hover_tooltip_update: Task::ready(()),
            link_menu_task: Task::ready(()),
            link_menu_keystrokes: None,
            #[cfg(test)]
            shown_link_menu: None,
            #[cfg(test)]
            performed_link_items: Vec::new(),
            mode: TerminalMode::Standalone,
            background_corner_radii: None,
            content_top_padding: Rems::ZERO,
            read_only: false,
            show_workspace_actions: None,
            workspace_id,
            show_breadcrumbs: TerminalSettings::get_global(cx).toolbar.breadcrumbs,
            block_below_cursor: None,
            selected_command_block: None,
            running_command_ticker: None,
            input: None,
            width: None,
            row_width: None,
            shown_voice: None,
            pending_workflow: None,
            install_hint: None,
            pending_install_hint: None,
            save_contents: Task::ready(()),
            save_contents_scheduled: false,
            rendered_since_output: true,
            restored_from: None,
            saved_host: None,
            reconnected_agent_hint: None,
            #[cfg(test)]
            host_for_test: cx.try_global::<HostForTest>().and_then(HostForTest::next),
            agent_activity: Default::default(),
            grouping: Default::default(),
            restored_at_startup: false,
            agent_resume: Default::default(),
            agent_session: Default::default(),
            shown_tab: None,
            tab_title: Default::default(),
            scroll_top: Pixels::ZERO,
            scroll_handle,
            needs_serialize: false,
            custom_title: None,
            ime_state: None,
            self_handle: cx.entity().downgrade(),
            rename_editor: None,
            rename_editor_subscription: None,
            _subscriptions: subscriptions,
            _terminal_subscriptions: terminal_subscriptions,
        }
    }

    /// Enable 'embedded' mode where the terminal displays the full content with an optional limit of lines.
    pub fn set_embedded_mode(
        &mut self,
        max_lines_when_unfocused: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        self.mode = TerminalMode::Embedded {
            max_lines_when_unfocused,
        };
        cx.notify();
    }

    /// Rounds the background without clipping terminal content to the corners.
    pub fn set_background_corner_radii(
        &mut self,
        corner_radii: Option<Corners<Rems>>,
        cx: &mut Context<Self>,
    ) {
        self.background_corner_radii = corner_radii;
        cx.notify();
    }

    pub fn set_content_top_padding(&mut self, padding: Rems, cx: &mut Context<Self>) {
        self.content_top_padding = padding;
        cx.notify();
    }

    fn content_background_corner_radii(
        &self,
        content_mode: &ContentMode,
        cx: &App,
    ) -> Corners<Rems> {
        let mut radii = self.background_corner_radii.unwrap_or_default();
        if content_mode.is_scrollable()
            && TerminalScrollbarSettingsWrapper.visibility(cx) != scrollbars::ShowScrollbar::Never
        {
            radii.top_right = Rems::ZERO;
            radii.bottom_right = Rems::ZERO;
        }
        radii
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Fixes the view's input policy at construction, without restricting producer output
    /// or local navigation.
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    fn mouse_input_mode(&self) -> MouseInputMode {
        if self.read_only {
            MouseInputMode::LocalSelection
        } else {
            MouseInputMode::ReportToTerminal
        }
    }

    /// Explicitly override whether workspace-specific context menu actions (e.g. creating or
    /// closing terminal tabs, inline assist) are shown.
    ///
    /// This lets hosts that aren't workspace panes (such as the agent panel) hide these
    /// actions without `terminal_view` needing to know about those hosts. When never called,
    /// visibility is derived from the terminal's `mode`.
    pub fn set_show_workspace_actions(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_workspace_actions = Some(show);
        cx.notify();
    }

    fn shows_workspace_actions(&self) -> bool {
        self.show_workspace_actions
            .unwrap_or_else(|| !matches!(self.mode, TerminalMode::Embedded { .. }))
    }

    const MAX_EMBEDDED_LINES: usize = 1_000;

    /// Returns the current `ContentMode` depending on the set `TerminalMode` and the current number of lines
    ///
    /// Note: Even in embedded mode, the terminal will fallback to scrollable when its content exceeds `MAX_EMBEDDED_LINES`
    pub fn content_mode(&self, window: &Window, cx: &App) -> ContentMode {
        match &self.mode {
            TerminalMode::Standalone => ContentMode::Scrollable,
            TerminalMode::Embedded {
                max_lines_when_unfocused,
            } => {
                let terminal = self.terminal.read(cx);
                let total_lines = terminal.total_lines();

                if total_lines > Self::MAX_EMBEDDED_LINES {
                    ContentMode::Scrollable
                } else {
                    let mut displayed_lines = terminal.used_lines().min(total_lines);

                    if !self.focus_handle.is_focused(window)
                        && let Some(max_lines) = max_lines_when_unfocused
                    {
                        displayed_lines = displayed_lines.min(*max_lines)
                    }

                    ContentMode::Inline {
                        displayed_lines,
                        total_lines,
                    }
                }
            }
        }
    }

    /// Sets the marked (pre-edit) text from the IME.
    pub(crate) fn set_marked_text(&mut self, text: String, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if text.is_empty() {
            return self.clear_marked_text(cx);
        }
        self.ime_state = Some(ImeState { marked_text: text });
        cx.notify();
    }

    /// Gets the current marked range (UTF-16).
    pub(crate) fn marked_text_range(&self) -> Option<StdRange<usize>> {
        self.ime_state
            .as_ref()
            .map(|state| 0..state.marked_text.encode_utf16().count())
    }

    /// Clears the marked (pre-edit) text state.
    pub(crate) fn clear_marked_text(&mut self, cx: &mut Context<Self>) {
        if self.ime_state.is_some() {
            self.ime_state = None;
            cx.notify();
        }
    }

    /// Commits (sends) the given text to the PTY. Called by InputHandler::replace_text_in_range.
    pub(crate) fn commit_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if !self.read_only && !text.is_empty() {
            self.clear_command_block_selection_on_input(cx);
            self.terminal.update(cx, |term, _| {
                term.input(text.to_string().into_bytes());
            });
        }
    }

    pub(crate) fn terminal_bounds(&self, cx: &App) -> TerminalBounds {
        self.terminal.read(cx).last_content().terminal_bounds
    }

    pub fn entity(&self) -> &Entity<Terminal> {
        &self.terminal
    }

    pub fn has_bell(&self) -> bool {
        self.has_bell
    }

    pub fn custom_title(&self) -> Option<&str> {
        self.custom_title.as_deref()
    }

    pub fn set_custom_title(&mut self, label: Option<String>, cx: &mut Context<Self>) {
        let label = label.filter(|l| !l.trim().is_empty());
        if self.custom_title != label {
            self.custom_title = label;
            self.needs_serialize = true;
            cx.emit(ItemEvent::UpdateTab);
            cx.notify();
        }
    }

    /// SOLO: the contents to save so the terminal shows them again after a
    /// restart. Without a snapshot (the terminal was cleared, or restoring is
    /// turned off) the saved contents are deleted.
    fn contents_to_save(&mut self, cx: &App) -> Option<session_contents::SaveContents> {
        if !matches!(self.mode, TerminalMode::Standalone) {
            return None;
        }
        let terminal = self.terminal.read(cx);
        // A full-screen program's screen isn't the scrollback; keep what
        // was saved before it started.
        if terminal.task().is_some() || terminal.last_content.mode.contains(Modes::ALT_SCREEN) {
            return None;
        }
        let snapshot = if TerminalSettings::get_global(cx).restore_contents {
            terminal.session_snapshot()
        } else {
            None
        };
        Some(session_contents::SaveContents {
            workspace_id: self.workspace_id?,
            item_id: self.self_handle.entity_id().as_u64(),
            snapshot,
            replaces: self.restored_from.take(),
        })
    }

    /// SOLO: saves the contents after `delay`, replacing a save scheduled
    /// before.
    fn schedule_save_contents(&mut self, delay: Duration, cx: &mut Context<Self>) {
        self.save_contents_scheduled = true;
        self.save_contents = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let Ok(Some(contents)) = this.update(cx, |this, cx| {
                this.save_contents_scheduled = false;
                this.contents_to_save(cx)
            }) else {
                return;
            };
            cx.background_spawn(async move { contents.write().log_err() })
                .await;
        });
    }

    /// SOLO: deletes the saved terminals of the workspace but those `open`.
    pub(crate) fn delete_all_but(
        open: Vec<workspace::ItemId>,
        workspace_id: WorkspaceId,
        cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        let db = TerminalDb::global(cx);
        let restore_contents = TerminalSettings::get_global(cx).restore_contents;
        cx.background_spawn(async move { session_contents::delete_stale(restore_contents) })
            .detach();
        delete_unloaded_items(open, workspace_id, "terminals", &db, cx)
    }

    pub(crate) fn mark_needs_serialize(&mut self, cx: &mut Context<Self>) {
        self.needs_serialize = true;
        cx.emit(ItemEvent::UpdateTab);
    }

    pub fn is_renaming(&self) -> bool {
        self.rename_editor.is_some()
    }

    pub fn rename_editor_is_focused(&self, window: &Window, cx: &App) -> bool {
        self.rename_editor
            .as_ref()
            .is_some_and(|editor| editor.focus_handle(cx).is_focused(window))
    }

    fn finish_renaming(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.rename_editor.take() else {
            return;
        };
        self.rename_editor_subscription = None;
        if save {
            let new_label = editor.read(cx).text(cx).trim().to_string();
            let label = if new_label.is_empty() {
                None
            } else {
                // Only set custom_title if the text differs from the terminal's dynamic title.
                // This prevents subtle layout changes when clicking away without making changes.
                let terminal_title = self.smart_title(0, true, cx);
                if new_label == terminal_title {
                    None
                } else {
                    Some(new_label)
                }
            };
            self.set_custom_title(label, cx);
        }
        cx.notify();
        self.focus_handle.focus(window, cx);
    }

    pub fn rename_terminal(
        &mut self,
        _: &RenameTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.terminal.read(cx).task().is_some() {
            return;
        }

        let current_label = self.smart_title(0, true, cx);

        let rename_editor = cx.new(|cx| Editor::single_line(window, cx));
        let rename_editor_subscription = cx.subscribe_in(&rename_editor, window, {
            let rename_editor = rename_editor.clone();
            move |_this, _, event, window, cx| {
                if let editor::EditorEvent::Blurred = event {
                    // Defer to let focus settle (avoids canceling during double-click).
                    let rename_editor = rename_editor.clone();
                    cx.defer_in(window, move |this, window, cx| {
                        let still_current = this
                            .rename_editor
                            .as_ref()
                            .is_some_and(|current| current == &rename_editor);
                        if still_current && !rename_editor.focus_handle(cx).is_focused(window) {
                            this.finish_renaming(false, window, cx);
                        }
                    });
                }
            }
        });

        self.rename_editor = Some(rename_editor.clone());
        self.rename_editor_subscription = Some(rename_editor_subscription);

        rename_editor.update(cx, |editor, cx| {
            editor.set_text(current_label, window, cx);
            editor.select_all(&SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    pub fn clear_bell(&mut self, cx: &mut Context<TerminalView>) {
        self.has_bell = false;
        cx.emit(Event::Wakeup);
        cx.emit(ItemEvent::UpdateTab);
    }

    /// SOLO: you switched to the terminal or focused it: its bell is seen.
    fn bell_seen(&mut self, cx: &mut Context<TerminalView>) {
        if self.has_bell {
            self.clear_bell(cx);
        }
    }

    /// SOLO: updates the tab after output only if what it shows changed.
    /// Every update redraws the pane, and with it the terminal shown there,
    /// even when the output went to a terminal in a background tab.
    fn update_tab_after_output(&mut self, cx: &mut Context<Self>) {
        let shown = ShownTab {
            title: self.smart_title(0, true, cx),
            task_status: self.terminal.read(cx).task().map(|task| task.status),
            agent_status: self.agent_status().map(|(_, status)| status),
            has_bell: self.has_bell,
        };
        if self.shown_tab.as_ref() != Some(&shown) {
            self.shown_tab = Some(shown);
            cx.emit(ItemEvent::UpdateTab);
        }
    }

    pub fn deploy_context_menu(
        &mut self,
        position: GpuiPoint<Pixels>,
        has_selection: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let assistant_enabled = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).panel::<TerminalPanel>(cx))
            .is_some_and(|terminal_panel| terminal_panel.read(cx).assistant_enabled());
        let shell_integration_active = self.terminal.read(cx).shell_integration().is_active();
        let has_mermaid_diagram = self.terminal.read(cx).mermaid_diagram(None).is_some();
        let has_agent_turns = agent_turns::has_turns(self, cx);
        let has_agent_status = self.agent_status().is_some();
        let has_failed_command = self.failed_command_block(cx).is_some();
        let offers_remote_control = self.offers_remote_control();
        // SOLO: no agent panel to add selections to.
        let agent_panel_removed = project::AgentPanelRemoved::is_set(cx);
        let context_menu = ContextMenu::build(window, cx, |menu, _, _| {
            menu.context(self.focus_handle.clone())
                .when(self.shows_workspace_actions(), |menu| {
                    menu.action("New Terminal", Box::new(NewTerminal::default()))
                        .action(
                            "New Center Terminal",
                            Box::new(NewCenterTerminal::default()),
                        )
                        .separator()
                })
                .action("Copy", Box::new(Copy))
                .when(
                    !self.read_only && !matches!(self.mode, TerminalMode::Embedded { .. }),
                    |menu| {
                        menu.action("Paste", Box::new(Paste))
                            .action("Paste Text", Box::new(PasteText))
                    },
                )
                .action("Select All", Box::new(SelectAll))
                .when(shell_integration_active, |menu| {
                    menu.separator()
                        .action(
                            util::i18n::tr("Copy Command", "复制命令"),
                            Box::new(CopyCommandBlockCommand),
                        )
                        .action(
                            util::i18n::tr("Copy Output", "复制输出"),
                            Box::new(CopyCommandBlockOutput),
                        )
                        .action(
                            util::i18n::tr("Copy Command and Output", "复制命令和输出"),
                            Box::new(CopyCommandBlock),
                        )
                        .action(
                            util::i18n::tr("Send to AI Agent", "发送给 AI agent"),
                            Box::new(SendCommandBlockToAgent),
                        )
                        .when(has_failed_command, |menu| {
                            menu.action(
                                util::i18n::tr(
                                    "Send What Failed to AI Agent",
                                    "把失败内容发给 AI agent",
                                ),
                                Box::new(SendFailuresToAgent),
                            )
                        })
                        .action(
                            util::i18n::tr("Save Command as Workflow", "把命令存为工作流"),
                            Box::new(SaveCommandBlockAsWorkflow),
                        )
                        .action(
                            util::i18n::tr(
                                "Ask AI for a Command About This",
                                "带上这个命令块让 AI 生成命令",
                            ),
                            Box::new(command_blocks::AskAiAboutCommandBlock),
                        )
                })
                .when(has_mermaid_diagram, |menu| {
                    menu.action(
                        util::i18n::tr("Preview Mermaid Diagram", "预览 Mermaid 图"),
                        Box::new(mermaid_preview::PreviewMermaidDiagram),
                    )
                })
                .when(offers_remote_control, |menu| {
                    menu.action(
                        agent_context::remote_control_label(),
                        Box::new(agent_context::EnableRemoteControl),
                    )
                })
                .when(has_agent_turns, |menu| {
                    menu.action(
                        util::i18n::tr("Review Agent Changes", "查看 agent 改动"),
                        Box::new(agent_turns::ReviewAgentTurn),
                    )
                })
                .when(has_agent_status, |menu| {
                    menu.action(
                        util::i18n::tr("Why This Agent Status?", "为什么是这个 agent 状态？"),
                        Box::new(ExplainAgentStatus),
                    )
                })
                .when(
                    !self.read_only && !matches!(self.mode, TerminalMode::Embedded { .. }),
                    |menu| menu.action("Clear", Box::new(Clear)),
                )
                .when(
                    assistant_enabled && !matches!(self.mode, TerminalMode::Embedded { .. }),
                    |menu| {
                        menu.separator()
                            .when(!self.read_only, |menu| {
                                menu.action("Inline Assist", Box::new(InlineAssist::default()))
                            })
                            .when(
                                has_selection
                                    && self.shows_workspace_actions()
                                    && !agent_panel_removed,
                                |menu| {
                                    menu.action(
                                        "Add to Agent Thread",
                                        Box::new(AddSelectionToThread),
                                    )
                                },
                            )
                    },
                )
                .when(self.shows_workspace_actions(), |menu| {
                    menu.separator().action(
                        "Close Terminal Tab",
                        Box::new(CloseActiveItem {
                            save_intent: None,
                            close_pinned: true,
                        }),
                    )
                })
        });

        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription = cx.subscribe_in(
            &context_menu,
            window,
            |this, _, _: &DismissEvent, window, cx| {
                if this.context_menu.as_ref().is_some_and(|context_menu| {
                    context_menu.0.focus_handle(cx).contains_focused(window, cx)
                }) {
                    cx.focus_self(window);
                }
                this.context_menu.take();
                cx.notify();
            },
        );

        self.context_menu = Some((context_menu, position, subscription));
    }

    fn settings_changed(&mut self, cx: &mut Context<Self>) {
        let settings = TerminalSettings::get_global(cx);
        let breadcrumb_visibility_changed = self.show_breadcrumbs != settings.toolbar.breadcrumbs;
        self.show_breadcrumbs = settings.toolbar.breadcrumbs;

        let should_blink = match settings.blinking {
            TerminalBlink::Off => false,
            TerminalBlink::On => true,
            TerminalBlink::TerminalControlled => self.blinking_terminal_enabled,
        };
        let new_cursor_shape = settings.cursor_shape;
        let old_cursor_shape = self.cursor_shape;
        if old_cursor_shape != new_cursor_shape {
            self.cursor_shape = new_cursor_shape;
            self.terminal.update(cx, |term, _| {
                term.set_cursor_shape(self.cursor_shape);
            });
        }

        self.blink_manager.update(
            cx,
            if should_blink {
                BlinkManager::enable
            } else {
                BlinkManager::disable
            },
        );

        if breadcrumb_visibility_changed {
            cx.emit(ItemEvent::UpdateBreadcrumbs);
        }
        cx.notify();
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        if self
            .terminal
            .read(cx)
            .last_content
            .mode
            .contains(Modes::ALT_SCREEN)
        {
            self.terminal.update(cx, |term, cx| {
                term.try_keystroke(
                    &Keystroke::parse("ctrl-cmd-space").unwrap(),
                    TerminalSettings::get_global(cx).option_as_meta,
                )
            });
        } else {
            window.show_character_palette();
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.terminal.update(cx, |term, _| term.select_all());
        cx.notify();
    }

    fn rerun_task(&mut self, _: &RerunTask, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let task = self
            .terminal
            .read(cx)
            .task()
            .map(|task| terminal_rerun_override(&task.spawned_task.id))
            .unwrap_or_default();
        window.dispatch_action(Box::new(task), cx);
    }

    /// SOLO: Shows why the agent shows the status it does.
    fn explain_agent_status(
        &mut self,
        _: &ExplainAgentStatus,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_agent_status_explanation(cx);
    }

    /// SOLO: Shows why the agent shows the status it does (also from the
    /// note on its tab's card when it runs without Solo's hooks).
    pub(crate) fn show_agent_status_explanation(&self, cx: &mut App) {
        let Some(explanation) = self.agent_status_explanation() else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        struct AgentStatusExplanation;
        let text = explanation.text(util::i18n::is_chinese());
        workspace.update(cx, |workspace, cx| {
            workspace.show_toast(
                workspace::Toast::new(
                    workspace::notifications::NotificationId::unique::<AgentStatusExplanation>(),
                    text,
                ),
                cx,
            );
        });
    }

    fn clear(&mut self, _: &Clear, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        self.scroll_top = px(0.);
        self.terminal.update(cx, |term, _| term.clear());
        cx.notify();
    }

    fn max_scroll_top(&self, cx: &App) -> Pixels {
        let terminal = self.terminal.read(cx);

        let Some(block) = self.block_below_cursor.as_ref() else {
            return Pixels::ZERO;
        };

        let line_height = terminal.last_content().terminal_bounds.line_height;
        let viewport_lines = terminal.viewport_lines();
        let cursor_line = viewport_line_for_point(
            terminal.last_content.cursor.point,
            terminal.last_content.display_offset,
        )
        .unwrap_or_default();
        let max_scroll_top_in_lines =
            (block.height as usize).saturating_sub(viewport_lines.saturating_sub(cursor_line + 1));

        max_scroll_top_in_lines as f32 * line_height
    }

    fn scroll_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        if event.modifiers.secondary(cx)
            && matches!(self.mode, TerminalMode::Standalone)
            && EditorSettings::get_global(cx).mouse_wheel_zoom
        {
            theme_settings::adjust_buffer_font_size_for_scroll(event.delta, cx);
            return cx.stop_propagation();
        }

        let terminal_content = self.terminal.read(cx).last_content();

        if self.block_below_cursor.is_some() && terminal_content.display_offset == 0 {
            let line_height = terminal_content.terminal_bounds.line_height;
            let y_delta = event.delta.pixel_delta(line_height).y;
            if y_delta < Pixels::ZERO || self.scroll_top > Pixels::ZERO {
                self.scroll_top = cmp::max(
                    Pixels::ZERO,
                    cmp::min(self.scroll_top - y_delta, self.max_scroll_top(cx)),
                );
                cx.notify();
                return;
            }
        }
        self.terminal.update(cx, |term, cx| {
            term.scroll_wheel(
                event,
                TerminalSettings::get_global(cx).scroll_multiplier.max(0.01),
                self.mouse_input_mode(),
            )
        });
    }

    fn is_alt_screen(&self, cx: &App) -> bool {
        self.terminal
            .read(cx)
            .last_content
            .mode
            .contains(Modes::ALT_SCREEN)
    }

    fn scroll_line_up(&mut self, _: &ScrollLineUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        let terminal_content = self.terminal.read(cx).last_content();
        if self.block_below_cursor.is_some()
            && terminal_content.display_offset == 0
            && self.scroll_top > Pixels::ZERO
        {
            let line_height = terminal_content.terminal_bounds.line_height;
            self.scroll_top = cmp::max(self.scroll_top - line_height, Pixels::ZERO);
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_line_up());
        cx.notify();
    }

    fn scroll_line_down(&mut self, _: &ScrollLineDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        let terminal_content = self.terminal.read(cx).last_content();
        if self.block_below_cursor.is_some() && terminal_content.display_offset == 0 {
            let max_scroll_top = self.max_scroll_top(cx);
            if self.scroll_top < max_scroll_top {
                let line_height = terminal_content.terminal_bounds.line_height;
                self.scroll_top = cmp::min(self.scroll_top + line_height, max_scroll_top);
            }
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_line_down());
        cx.notify();
    }

    fn scroll_page_up(&mut self, _: &ScrollPageUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        if self.scroll_top == Pixels::ZERO {
            self.terminal.update(cx, |term, _| term.scroll_page_up());
        } else {
            let line_height = self
                .terminal
                .read(cx)
                .last_content
                .terminal_bounds
                .line_height();
            let visible_block_lines = (self.scroll_top / line_height) as usize;
            let viewport_lines = self.terminal.read(cx).viewport_lines();
            let visible_content_lines = viewport_lines - visible_block_lines;

            if visible_block_lines >= viewport_lines {
                self.scroll_top = ((visible_block_lines - viewport_lines) as f32) * line_height;
            } else {
                self.scroll_top = px(0.);
                self.terminal
                    .update(cx, |term, _| term.scroll_up_by(visible_content_lines));
            }
        }
        cx.notify();
    }

    fn scroll_page_down(&mut self, _: &ScrollPageDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_page_down());
        let terminal = self.terminal.read(cx);
        if terminal.last_content().display_offset < terminal.viewport_lines() {
            self.scroll_top = self.max_scroll_top(cx);
        }
        cx.notify();
    }

    fn scroll_to_top(&mut self, _: &ScrollToTop, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_to_top());
        cx.notify();
    }

    fn scroll_to_bottom(&mut self, _: &ScrollToBottom, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_to_bottom());
        if self.block_below_cursor.is_some() {
            self.scroll_top = self.max_scroll_top(cx);
        }
        cx.notify();
    }

    fn toggle_vi_mode(&mut self, _: &ToggleViMode, _: &mut Window, cx: &mut Context<Self>) {
        self.terminal.update(cx, |term, _| term.toggle_vi_mode());
        cx.notify();
    }

    pub fn should_show_cursor(&self, focused: bool, cx: &mut Context<Self>) -> bool {
        // Hide cursor when in embedded mode and not focused (read-only output like Agent panel)
        if let TerminalMode::Embedded { .. } = &self.mode {
            if !focused {
                return false;
            }
        }

        // For Standalone mode: always show cursor when not focused or in special modes
        if !focused
            || self
                .terminal
                .read(cx)
                .last_content
                .mode
                .contains(Modes::ALT_SCREEN)
        {
            return true;
        }

        // When focused, check blinking settings and blink manager state
        match TerminalSettings::get_global(cx).blinking {
            TerminalBlink::Off => true,
            TerminalBlink::TerminalControlled => {
                !self.blinking_terminal_enabled || self.blink_manager.read(cx).visible()
            }
            TerminalBlink::On => self.blink_manager.read(cx).visible(),
        }
    }

    pub fn pause_cursor_blinking(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.blink_manager.update(cx, BlinkManager::pause_blinking);
    }

    pub fn terminal(&self) -> &Entity<Terminal> {
        &self.terminal
    }

    pub fn set_block_below_cursor(
        &mut self,
        block: BlockProperties,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.block_below_cursor = Some(Rc::new(block));
        self.scroll_to_bottom(&ScrollToBottom, window, cx);
        cx.notify();
    }

    pub fn clear_block_below_cursor(&mut self, cx: &mut Context<Self>) {
        self.block_below_cursor = None;
        self.scroll_top = Pixels::ZERO;
        cx.notify();
    }

    ///Attempt to paste the clipboard into the terminal
    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        self.terminal.update(cx, |term, _| term.copy(None));
        cx.notify();
    }

    /// Specific handler for the [`editor::actions::Copy`] action in order for
    /// the `Edit > Copy` menu item to not be disabled, as the app expects a
    /// handler for this action in order to enable/disable the menu item.
    fn editor_copy(
        &mut self,
        _: &editor::actions::Copy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.copy(&Copy, window, cx);
    }

    ///Attempt to paste the clipboard into the terminal
    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };

        match clipboard.entries().first() {
            Some(ClipboardEntry::Image(image)) if !image.bytes.is_empty() => {
                self.forward_ctrl_v(cx);
            }
            Some(ClipboardEntry::ExternalPaths(paths)) => {
                self.add_paths_to_terminal(paths.paths(), window, cx);
            }
            _ => {
                if let Some(text) = clipboard.text() {
                    self.terminal
                        .update(cx, |terminal, _cx| terminal.paste(&text));
                }
            }
        }
    }

    /// Specific handler for the [`editor::actions::Paste`] action in order for
    /// the `Edit > Paste` menu item to not be disabled, as the app expects a
    /// handler for this action in order to enable/disable the menu item.
    fn editor_paste(
        &mut self,
        _: &editor::actions::Paste,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.paste(&Paste, window, cx);
    }

    /// SOLO: voice input with the terminal focused (a program is running):
    /// the text is pasted into the program, as if it were pasted, and never
    /// followed by Enter.
    fn toggle_voice_input(
        &mut self,
        _: &voice_input::ToggleVoiceInput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only || !voice_input::is_enabled(cx) {
            return;
        }
        let destination = self.voice_destination(window);
        voice_input::toggle(Some(window), || Some(destination), cx);
    }

    /// Where voice input goes while a program runs in this terminal.
    pub(crate) fn voice_destination(&self, window: &Window) -> voice_input::Destination {
        terminal_voice_destination(self.terminal.clone(), Some(self.voice_origin_view(window)))
    }

    ///Attempt to paste the clipboard text into the terminal
    fn paste_text(&mut self, _: &PasteText, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };

        if let Some(text) = clipboard.text() {
            self.terminal
                .update(cx, |terminal, _cx| terminal.paste(&text));
        }
    }

    /// Emits a raw Ctrl+V so TUI agents can read the OS clipboard directly
    /// and attach images using their native workflows.
    fn forward_ctrl_v(&self, cx: &mut Context<Self>) {
        self.terminal.update(cx, |term, _| {
            term.input(vec![0x16]);
        });
    }

    pub fn add_paths_to_terminal(&self, paths: &[PathBuf], window: &mut Window, cx: &mut App) {
        if self.read_only {
            return;
        }
        let mut text = paths
            .iter()
            .filter_map(|path| Some(format!(" {}", shlex::try_quote(path.to_str()?).ok()?)))
            .collect::<String>();
        text.push(' ');
        window.focus(&self.focus_handle(cx), cx);
        self.terminal.update(cx, |terminal, _| {
            terminal.paste(&text);
        });
    }

    fn send_text(&mut self, text: &SendText, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        self.clear_bell(cx);
        self.blink_manager.update(cx, BlinkManager::pause_blinking);
        self.terminal.update(cx, |term, _| {
            term.input(text.0.to_string().into_bytes());
        });
    }

    fn send_keystroke(&mut self, text: &SendKeystroke, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(keystroke) = Keystroke::parse_with_os(&text.0, cx.platform_info().os).log_err()
        {
            self.clear_bell(cx);
            self.blink_manager.update(cx, BlinkManager::pause_blinking);
            self.process_keystroke(&keystroke, window, cx);
        }
    }

    fn dispatch_context(&self, cx: &App) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults(cx.platform_info().os);
        dispatch_context.add("Terminal");

        if self.terminal.read(cx).vi_mode_enabled() {
            dispatch_context.add("vi_mode");
        }
        if self.selected_command_block.is_some() {
            dispatch_context.add("command_block_selected");
        }

        let mode = self.terminal.read(cx).last_content.mode;
        dispatch_context.set(
            "screen",
            if mode.contains(Modes::ALT_SCREEN) {
                "alt"
            } else {
                "normal"
            },
        );

        if mode.contains(Modes::APP_CURSOR) {
            dispatch_context.add("DECCKM");
        }
        if mode.contains(Modes::APP_KEYPAD) {
            dispatch_context.add("DECPAM");
        } else {
            dispatch_context.add("DECPNM");
        }
        if mode.contains(Modes::SHOW_CURSOR) {
            dispatch_context.add("DECTCEM");
        }
        if mode.contains(Modes::LINE_WRAP) {
            dispatch_context.add("DECAWM");
        }
        if mode.contains(Modes::ORIGIN) {
            dispatch_context.add("DECOM");
        }
        if mode.contains(Modes::INSERT) {
            dispatch_context.add("IRM");
        }
        //LNM is apparently the name for this. https://vt100.net/docs/vt510-rm/LNM.html
        if mode.contains(Modes::LINE_FEED_NEW_LINE) {
            dispatch_context.add("LNM");
        }
        if mode.contains(Modes::FOCUS_IN_OUT) {
            dispatch_context.add("report_focus");
        }
        if mode.contains(Modes::ALTERNATE_SCROLL) {
            dispatch_context.add("alternate_scroll");
        }
        if mode.contains(Modes::BRACKETED_PASTE) {
            dispatch_context.add("bracketed_paste");
        }
        if mode.intersects(Modes::MOUSE_MODE) {
            dispatch_context.add("any_mouse_reporting");
        }
        {
            let mouse_reporting = if mode.contains(Modes::MOUSE_REPORT_CLICK) {
                "click"
            } else if mode.contains(Modes::MOUSE_DRAG) {
                "drag"
            } else if mode.contains(Modes::MOUSE_MOTION) {
                "motion"
            } else {
                "off"
            };
            dispatch_context.set("mouse_reporting", mouse_reporting);
        }
        {
            let format = if mode.contains(Modes::SGR_MOUSE) {
                "sgr"
            } else if mode.contains(Modes::UTF8_MOUSE) {
                "utf8"
            } else {
                "normal"
            };
            dispatch_context.set("mouse_format", format);
        };

        if self.terminal.read(cx).last_content.selection.is_some() {
            dispatch_context.add("selection");
        }

        dispatch_context
    }

    /// SOLO: tells the terminal's host whether to outlive Solo (restarting
    /// for an update, crashing, or quitting with `keep_running_on_quit`):
    /// while the terminal runs an agent or a command, so the next Solo finds
    /// it still running; not once the user quit Solo otherwise.
    fn update_keep_running(&self, cx: &App) -> bool {
        let terminal = self.terminal.read(cx);
        // A terminal an earlier Solo left running was busy then; its host
        // sends the screen, not the shell's marks (nor did older hosts once
        // their kept output was long), so what runs is unknown until the
        // shell's next prompt: kept meanwhile.
        let unknown =
            terminal.reconnected_to_host() && terminal.shell_integration().blocks().is_empty();
        let keep = self.agent_status().is_some()
            || unknown
            || matches!(running_program::running_command(terminal), Some((_, true)));
        // SOLO: the user quit Solo (and confirmed ending what runs): only
        // restarting for an update, or a crash, leaves it running.
        let keep = keep
            && !(workspace::solo_quit::is_user_quitting(cx)
                && !TerminalSettings::get_global(cx).keep_running_on_quit);
        terminal.keep_running_after_quit(keep);
        keep
    }

    /// SOLO: whether a terminal host holds the terminal's console, so what
    /// runs in it can outlive Solo.
    pub(crate) fn has_host(&self, cx: &App) -> bool {
        self.host_pipe(cx).is_some()
    }

    /// SOLO: the pipe of the terminal host holding the terminal's console.
    pub(crate) fn host_pipe<'a>(&'a self, cx: &'a App) -> Option<&'a str> {
        #[cfg(test)]
        if self.host_for_test.is_some() {
            return self.host_for_test.as_deref();
        }
        self.terminal.read(cx).host_pipe()
    }

    /// SOLO: whether the terminal uses the terminal host `pipe`: its own, or
    /// the one of the saved terminal it was restored from.
    pub(crate) fn uses_host(&self, pipe: &str, cx: &App) -> bool {
        self.saved_host.as_deref() == Some(pipe) || self.host_pipe(cx) == Some(pipe)
    }

    /// SOLO: the terminal moves to `workspace`, another tab of the window.
    pub(crate) fn set_workspace(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<TerminalView>,
    ) {
        self.workspace = workspace.downgrade();
        self.project = workspace.read(cx).project().downgrade();
        self._terminal_subscriptions =
            subscribe_for_terminal_events(&self.terminal, self.workspace.clone(), window, cx);
        // Saved again under the workspace it's in now.
        self.schedule_save_contents(Duration::from_secs(1), cx);
    }

    fn set_terminal(
        &mut self,
        terminal: Entity<Terminal>,
        window: &mut Window,
        cx: &mut Context<TerminalView>,
    ) {
        self._terminal_subscriptions =
            subscribe_for_terminal_events(&terminal, self.workspace.clone(), window, cx);
        self.terminal = terminal;
    }

    fn rerun_button(&self, task: &TaskState) -> Option<IconButton> {
        if self.read_only || !task.spawned_task.show_rerun {
            return None;
        }

        let task_id = task.spawned_task.id.clone();
        Some(
            IconButton::new("rerun-icon", IconName::Rerun)
                .icon_size(IconSize::Small)
                .size(ButtonSize::Compact)
                .icon_color(Color::Default)
                .shape(ui::IconButtonShape::Square)
                .tooltip(move |_window, cx| Tooltip::for_action("Rerun task", &RerunTask, cx))
                .on_click(move |_, window, cx| {
                    window.dispatch_action(Box::new(terminal_rerun_override(&task_id)), cx);
                }),
        )
    }
}

fn terminal_rerun_override(task: &TaskId) -> solo_actions::Rerun {
    solo_actions::Rerun {
        task_id: Some(task.0.clone()),
        allow_concurrent_runs: Some(true),
        use_new_terminal: Some(false),
        reevaluate_context: false,
    }
}

fn subscribe_for_terminal_events(
    terminal: &Entity<Terminal>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<TerminalView>,
) -> Vec<Subscription> {
    let terminal_subscription = cx.observe(terminal, |_, _, cx| cx.notify());
    let mut previous_cwd = None;
    let terminal_events_subscription = cx.subscribe_in(
        terminal,
        window,
        move |terminal_view, terminal, event, window, cx| {
            let current_cwd = terminal.read(cx).working_directory();
            if current_cwd != previous_cwd {
                previous_cwd = current_cwd;
                terminal_view.needs_serialize = true;
            }

            match event {
                Event::Wakeup => {
                    // SOLO: output since the last save isn't lost if Solo
                    // doesn't quit cleanly.
                    if !terminal_view.save_contents_scheduled {
                        terminal_view.schedule_save_contents(Duration::from_secs(5), cx);
                    }
                    terminal_view.agent_output(window, cx);
                    terminal_view.update_keep_running(cx);
                    terminal_view.update_title_git_branch(cx);
                    // SOLO: after the first, a background tab's output doesn't
                    // redraw the window; the tab shows changes through
                    // `update_tab_after_output`.
                    if mem::take(&mut terminal_view.rendered_since_output) {
                        cx.notify();
                    }
                    window.invalidate_character_coordinates();
                    cx.emit(Event::Wakeup);
                    terminal_view.update_tab_after_output(cx);
                    cx.emit(SearchEvent::MatchesInvalidated);
                }

                Event::OutputReplaced => {
                    terminal_view.hover = None;
                    terminal_view.hover_tooltip_update = Task::ready(());
                    terminal_view.scroll_top = Pixels::ZERO;
                    terminal_view.scroll_handle.future_display_offset.set(None);
                    terminal_view.scroll_handle.update(terminal.read(cx));
                    terminal_view.block_below_cursor = None;
                    window.invalidate_character_coordinates();
                    cx.emit(SearchEvent::MatchesInvalidated);
                    cx.emit(SearchEvent::ActiveMatchChanged);
                    cx.emit(ItemEvent::UpdateTab);
                    cx.notify();
                }

                Event::Bell => {
                    terminal_view.agent_wants_attention(window, cx);
                    terminal_view.notify_agent_bell(window, cx);
                    // SOLO: an agent's tab shows its status light instead of
                    // the bell's dot, and a terminal you're looking at needs no dot.
                    if terminal_view.agent_status().is_none()
                        && !terminal_view.is_watched(window, cx)
                    {
                        terminal_view.has_bell = true;
                    }
                    cx.emit(ItemEvent::UpdateTab);
                    if let TerminalBell::System = TerminalSettings::get_global(cx).bell {
                        window.play_system_bell();
                    }
                    cx.emit(Event::Wakeup);
                }

                Event::BlinkChanged(blinking) => {
                    terminal_view.blinking_terminal_enabled = *blinking;

                    // If in terminal-controlled mode and focused, update blink manager
                    if matches!(
                        TerminalSettings::get_global(cx).blinking,
                        TerminalBlink::TerminalControlled
                    ) && terminal_view.focus_handle.is_focused(window)
                    {
                        terminal_view.blink_manager.update(cx, |manager, cx| {
                            if *blinking {
                                manager.enable(cx);
                            } else {
                                manager.disable(cx);
                            }
                        });
                    }
                }

                Event::TitleChanged => {
                    cx.emit(ItemEvent::UpdateTab);
                }

                Event::NewNavigationTarget(maybe_navigation_target) => {
                    match maybe_navigation_target
                        .as_ref()
                        .zip(terminal.read(cx).last_content.last_hovered_word.as_ref())
                    {
                        Some((MaybeNavigationTarget::Url(url), hovered_word)) => {
                            if Some(hovered_word)
                                != terminal_view
                                    .hover
                                    .as_ref()
                                    .map(|hover| &hover.hovered_word)
                            {
                                terminal_view.hover = Some(HoverTarget {
                                    tooltip: url.clone(),
                                    hovered_word: hovered_word.clone(),
                                });
                                terminal_view.hover_tooltip_update = Task::ready(());
                                cx.notify();
                            }
                        }
                        Some((MaybeNavigationTarget::PathLike(path_like_target), hovered_word)) => {
                            if Some(hovered_word)
                                != terminal_view
                                    .hover
                                    .as_ref()
                                    .map(|hover| &hover.hovered_word)
                            {
                                // SOLO: a Mermaid diagram's `mermaid` line opens the diagram.
                                if mermaid_preview::diagram_at_word(terminal, hovered_word, cx)
                                    .is_some()
                                {
                                    terminal_view.hover = Some(HoverTarget {
                                        tooltip: mermaid_preview::mermaid_tooltip().to_string(),
                                        hovered_word: hovered_word.clone(),
                                    });
                                    terminal_view.hover_tooltip_update = Task::ready(());
                                    cx.notify();
                                    return;
                                }
                                terminal_view.hover = None;
                                let session_files = terminal_view.session_files(path_like_target.working_directory.as_deref(), cx);
                                terminal_view.hover_tooltip_update = hover_path_like_target(
                                    &workspace,
                                    hovered_word.clone(),
                                    path_like_target,
                                    session_files,
                                    cx,
                                );
                                cx.notify();
                            }
                        }
                        None => {
                            terminal_view.hover = None;
                            terminal_view.hover_tooltip_update = Task::ready(());
                            cx.notify();
                        }
                    }
                }

                Event::CommandStarted => {
                    terminal_view.update_agent_status(window, cx);
                    terminal_view.record_agent_session(cx);
                }
                // SOLO: handled by `follow_working_directory`.
                Event::PromptStarted => {}
                Event::CommandFinished => {
                    terminal_view.update_agent_status(window, cx);
                    terminal_view.clear_finished_agent_session(cx);
                    terminal_view.notify_command_finished(window, cx);
                    terminal_view.schedule_save_contents(Duration::from_secs(1), cx);
                }
                Event::Notification { title, body } => {
                    terminal_view.agent_wants_attention(window, cx);
                    terminal_view.notify_from_program(title.clone(), body.clone(), window, cx)
                }
                Event::AgentHook(hook) => terminal_view.agent_hook(hook.clone(), window, cx),
                Event::AgentEditedFile(path) => {
                    cx.emit(agent_status::AgentEditedFile(path.clone()))
                }
                Event::AgentResponse(response) => {
                    terminal_view.agent_response_reported(response, cx)
                }
                Event::AgentContextReported(report) => {
                    terminal_view.agent_context_reported(report, cx)
                }
                Event::AgentModelSwitched(switch) => {
                    terminal_view.agent_model_switched(switch.clone(), cx)
                }
                Event::AgentSessionResumed(session_id) => {
                    terminal_view.agent_resume_session_resumed(session_id, cx)
                }
                Event::AgentHooks { agent, hooked } => {
                    terminal_view.agent_session_hooks_known(*hooked, cx);
                    terminal_view.agent_resume_hooks_known(agent, *hooked, cx)
                }
                Event::DevServerStarted(server) => {
                    terminal_view.dev_server_started(server.clone(), window, cx)
                }
                Event::Open(maybe_navigation_target) => match maybe_navigation_target {
                    MaybeNavigationTarget::Url(url) => {
                        terminal_view.open_url_link(url.clone(), window, cx)
                    }
                    MaybeNavigationTarget::PathLike(_)
                        if let Some(diagram) =
                            terminal.read(cx).opened_word().cloned().and_then(|word| {
                                mermaid_preview::diagram_at_word(terminal, &word, cx)
                            }) =>
                    {
                        terminal_view.open_mermaid_diagram(diagram, window, cx)
                    }
                    MaybeNavigationTarget::PathLike(path_like_target) => {
                        terminal_view.open_path_link(path_like_target.clone(), window, cx)
                    }
                },
                Event::BreadcrumbsChanged => {
                    // SOLO: an agent's session title shows on its tab, and
                    // may say what it's doing.
                    terminal_view.program_title_changed();
                    terminal_view.agent_title_changed(window, cx);
                    cx.emit(ItemEvent::UpdateBreadcrumbs);
                    cx.emit(ItemEvent::UpdateTab);
                }
                Event::CloseTerminal => cx.emit(ItemEvent::CloseItem),
                Event::SelectionsChanged => {
                    window.invalidate_character_coordinates();
                    cx.emit(SearchEvent::ActiveMatchChanged)
                }
            }
        },
    );
    vec![terminal_subscription, terminal_events_subscription]
}

fn regex_search_for_query(query: &SearchQuery) -> Option<Search> {
    let str = query.as_str();
    if query.is_regex() {
        if str == "." {
            return None;
        }
        Search::new(str)
    } else {
        Search::new(&regex::escape(str))
    }
}

#[derive(Default)]
struct TerminalScrollbarSettingsWrapper;

impl ScrollbarVisibility for TerminalScrollbarSettingsWrapper {
    fn visibility(&self, cx: &App) -> scrollbars::ShowScrollbar {
        TerminalSettings::get_global(cx)
            .scrollbar
            .show
            .map(ui_scrollbar_settings_from_raw)
            .unwrap_or_else(|| EditorSettings::get_global(cx).scrollbar.show)
    }
}

impl TerminalView {
    /// Attempts to process a keystroke in the terminal. Returns true if handled.
    ///
    /// In vi mode, explicitly triggers a re-render because vi navigation (like j/k)
    /// updates the cursor locally without sending data to the shell, so there's no
    /// shell output to automatically trigger a re-render.
    pub(crate) fn process_keystroke(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.read_only && !self.terminal.read(cx).vi_mode_enabled() {
            return false;
        }
        self.clear_command_block_selection_on_input(cx);
        let interrupted_before = self.terminal.read(cx).user_input().interrupted_at;
        let (handled, vi_mode_enabled) = self.terminal.update(cx, |term, cx| {
            (
                term.try_keystroke(keystroke, TerminalSettings::get_global(cx).option_as_meta),
                term.vi_mode_enabled(),
            )
        });

        if handled && vi_mode_enabled {
            cx.notify();
        }
        // SOLO: Esc or Ctrl+C may stop an agent that prints nothing after it
        // (Claude Code waiting at its prompt for its work in the background):
        // look again, which sets the recheck for once it's been quiet.
        if self.terminal.read(cx).user_input().interrupted_at != interrupted_before {
            self.update_agent_status(window, cx);
        }

        handled
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Keys typed in the input editor are for it, not the shell.
        if self
            .input
            .as_ref()
            .is_some_and(|input| input.read(cx).is_focused(window, cx))
        {
            // SOLO: typing there still answers the bell.
            self.bell_seen(cx);
            return;
        }
        self.clear_bell(cx);
        self.pause_cursor_blinking(window, cx);

        if event.prefer_character_input
            && event.keystroke.key_char.is_some()
            && !self.terminal.read(cx).vi_mode_enabled()
        {
            return;
        }

        if self.process_keystroke(&event.keystroke, window, cx) {
            cx.stop_propagation();
        }
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        agent_context::record_terminal_focus(cx.entity_id(), cx);
        self.agent_seen(window, cx);
        // SOLO: focusing the terminal or its input editor sees its bell.
        self.bell_seen(cx);
        self.terminal.update(cx, |terminal, _| {
            terminal.set_cursor_shape(self.cursor_shape);
            if !self.read_only {
                terminal.focus_in();
            }
        });

        let should_blink = match TerminalSettings::get_global(cx).blinking {
            TerminalBlink::Off => false,
            TerminalBlink::On => true,
            TerminalBlink::TerminalControlled => self.blinking_terminal_enabled,
        };

        if should_blink {
            self.blink_manager.update(cx, BlinkManager::enable);
        }

        window.invalidate_character_coordinates();
        cx.notify();
    }

    fn focus_out(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.blink_manager.update(cx, BlinkManager::disable);
        self.terminal.update(cx, |terminal, _| {
            if !self.read_only {
                terminal.focus_out();
            }
            terminal.set_cursor_shape(CursorShape::Hollow);
        });
        cx.notify();
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.rendered_since_output = true;
        // TODO: this should be moved out of render
        self.scroll_handle.update(self.terminal.read(cx));
        self.tick_while_command_runs(cx);

        if let Some(new_display_offset) = self.scroll_handle.future_display_offset.take() {
            self.terminal.update(cx, |term, _| {
                let delta = new_display_offset as i32 - term.last_content.display_offset as i32;
                match delta.cmp(&0) {
                    cmp::Ordering::Greater => term.scroll_up_by(delta as usize),
                    cmp::Ordering::Less => term.scroll_down_by(-delta as usize),
                    cmp::Ordering::Equal => {}
                }
            });
        }

        let input = self.update_input(window, cx);
        // The shell's own cursor idles at its prompt while typing goes to the input.
        let input_at_prompt = input.is_some()
            && !self
                .terminal
                .read(cx)
                .shell_integration()
                .blocks()
                .last()
                .is_some_and(|block| block.is_running());
        // SOLO: voice input shows in the lowest row there is, or floats.
        let voice = self.voice_row(window, cx);
        self.shown_voice = voice.shown;
        let usage_bar = self.render_agent_usage_bar(input.is_none().then_some(&voice), window, cx);
        let voice_bar = (input.is_none() && usage_bar.is_none() && voice.is_recording())
            .then(|| voice_input::floating_bar(self.width, window, cx))
            .flatten();
        if let Some(input) = &input {
            input.update(cx, |input, cx| input.set_voice(voice, cx));
        }
        let terminal_handle = self.terminal.clone();
        let terminal_view_handle = cx.entity();

        let focused = self.focus_handle.is_focused(window);
        let content_mode = self.content_mode(window, cx);
        let content_corner_radii = self.content_background_corner_radii(&content_mode, cx);

        div()
            .id("terminal-view")
            .size_full()
            .relative()
            .track_focus(&self.focus_handle(cx))
            .key_context(self.dispatch_context(cx))
            .on_action(cx.listener(TerminalView::send_text))
            .on_action(cx.listener(TerminalView::send_keystroke))
            .on_action(cx.listener(TerminalView::copy))
            .on_action(cx.listener(TerminalView::editor_copy))
            .on_action(cx.listener(TerminalView::paste))
            .on_action(cx.listener(TerminalView::editor_paste))
            .on_action(cx.listener(TerminalView::paste_text))
            .on_action(cx.listener(TerminalView::toggle_voice_input))
            .on_action(cx.listener(TerminalView::clear))
            .on_action(cx.listener(TerminalView::explain_agent_status))
            .on_action(cx.listener(TerminalView::scroll_line_up))
            .on_action(cx.listener(TerminalView::scroll_line_down))
            .on_action(cx.listener(TerminalView::scroll_page_up))
            .on_action(cx.listener(TerminalView::scroll_page_down))
            .on_action(cx.listener(TerminalView::scroll_to_top))
            .on_action(cx.listener(TerminalView::scroll_to_bottom))
            .on_action(cx.listener(TerminalView::toggle_vi_mode))
            .on_action(cx.listener(TerminalView::show_character_palette))
            .on_action(cx.listener(TerminalView::select_all))
            .on_action(cx.listener(TerminalView::rerun_task))
            .on_action(cx.listener(TerminalView::rename_terminal))
            .on_action(cx.listener(TerminalView::select_previous_command_block))
            .on_action(cx.listener(TerminalView::select_next_command_block))
            .on_action(cx.listener(TerminalView::clear_command_block_selection))
            .on_action(cx.listener(TerminalView::copy_command_block_command))
            .on_action(cx.listener(TerminalView::copy_command_block_output))
            .on_action(cx.listener(TerminalView::copy_command_block))
            .on_action(cx.listener(TerminalView::rerun_command_block))
            .on_action(cx.listener(TerminalView::send_command_block_to_agent))
            .on_action(cx.listener(TerminalView::ask_ai_about_command_block))
            .on_action(cx.listener(TerminalView::send_failures_to_agent))
            .on_action(cx.listener(TerminalView::preview_mermaid_diagram))
            .on_action(cx.listener(TerminalView::choose_agent_session))
            .on_action(cx.listener(TerminalView::show_agent_timeline))
            .on_action(cx.listener(TerminalView::save_command_block_as_workflow))
            .on_action(cx.listener(TerminalView::enable_remote_control))
            // SOLO: moving the terminal to another workspace tab.
            .on_action(cx.listener(TerminalView::move_to_own_tab))
            .on_action(cx.listener(TerminalView::move_to_tab))
            .on_action(cx.listener(TerminalView::move_to_new_tab))
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    if !this
                        .terminal
                        .read(cx)
                        .mouse_mode(event.modifiers.shift, this.mouse_input_mode())
                    {
                        let had_selection = this.terminal.read(cx).last_content.selection.is_some();
                        if !had_selection {
                            this.terminal.update(cx, |terminal, _| {
                                terminal.select_word_at_event_position(event);
                            });
                        }
                        let has_selection = !had_selection
                            || this
                                .terminal
                                .read(cx)
                                .last_content
                                .selection_text
                                .as_ref()
                                .is_some_and(|text| !text.is_empty());
                        this.deploy_context_menu(event.position, has_selection, window, cx);
                        cx.notify();
                    }
                }),
            )
            .child(self.measure_width(cx))
            .child(
                // TODO: Oddly this wrapper div is needed for TerminalElement to not steal events from the context menu
                div()
                    .id("terminal-view-container")
                    .size_full()
                    .bg(cx.theme().colors().editor_background)
                    .when_some(self.background_corner_radii, |this, radii| {
                        this.rounded_tl(radii.top_left)
                            .rounded_tr(radii.top_right)
                            .rounded_bl(radii.bottom_left)
                            .rounded_br(radii.bottom_right)
                    })
                    .child(
                        v_flex()
                            .size_full()
                            .child(self.measure_rows(cx))
                            // SOLO: when the terminal isn't in its tab's folders.
                            .children(self.render_misplaced_bar(cx))
                            .children(self.render_agent_resume_bar(cx))
                            .child(
                                div()
                                    .w_full()
                                    .flex_1()
                                    .min_h_0()
                                    .pt(self.content_top_padding)
                                    .bg(cx.theme().colors().terminal_background)
                                    .rounded_tl(content_corner_radii.top_left)
                                    .rounded_tr(content_corner_radii.top_right)
                                    .rounded_bl(content_corner_radii.bottom_left)
                                    .rounded_br(content_corner_radii.bottom_right)
                                    .child(TerminalElement::new(
                                        terminal_handle,
                                        terminal_view_handle,
                                        self.focus_handle.clone(),
                                        focused,
                                        self.should_show_cursor(focused, cx) && !input_at_prompt,
                                        self.block_below_cursor.clone(),
                                        self.mode.clone(),
                                    )),
                            )
                            // SOLO: the agent's usage, when it's running.
                            .children(usage_bar)
                            .children(input)
                            .children(self.render_install_hint(cx)),
                    )
                    .when(content_mode.is_scrollable(), |div| {
                        let colors = cx.theme().colors();
                        div.custom_scrollbars(
                            Scrollbars::for_settings::<TerminalScrollbarSettingsWrapper>()
                                .show_along(ScrollAxes::Vertical)
                                .with_stable_track_along(
                                    ScrollAxes::Vertical,
                                    colors.editor_background,
                                )
                                .tracked_scroll_handle(&self.scroll_handle),
                            window,
                            cx,
                        )
                    }),
            )
            .children(voice_bar)
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(gpui::Anchor::TopLeft)
                        // SOLO: a menu that doesn't fit moves left (or up).
                        .snap_to_window_with_margin(px(8.))
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

impl TerminalView {
    /// Puts an install `command` in the input once it shows, with `hint`
    /// below it.
    pub(crate) fn queue_install_command(
        &mut self,
        command: String,
        hint: SharedString,
        cx: &mut Context<Self>,
    ) {
        self.pending_install_hint = Some(hint);
        self.fill_input_when_ready(command, cx);
    }

    /// The install command still waiting for the input, taken (with its
    /// hint) to be typed into the shell instead.
    pub(crate) fn take_pending_install(&mut self) -> Option<String> {
        self.pending_install_hint.take()?;
        self.pending_workflow.take()
    }

    pub(crate) fn clear_install_hint(&mut self, cx: &mut Context<Self>) {
        if self.install_hint.take().is_some() {
            cx.notify();
        }
    }

    fn render_install_hint(&self, cx: &App) -> Option<AnyElement> {
        let hint = self.install_hint.clone()?;
        Some(
            h_flex()
                .id("install-hint")
                .w_full()
                .flex_none()
                .px_2()
                .py_1()
                .bg(cx.theme().colors().terminal_background)
                .child(Label::new(hint).size(LabelSize::Small).color(Color::Muted))
                .into_any_element(),
        )
    }
}

impl Item for TerminalView {
    type Event = ItemEvent;

    /// SOLO: a closed terminal's saved contents go too. A terminal moved to
    /// another pane saves them again.
    fn on_removed(&self, cx: &mut Context<Self>) {
        let Some(workspace_id) = self.workspace_id else {
            return;
        };
        let contents = session_contents::SaveContents {
            workspace_id,
            item_id: cx.entity_id().as_u64(),
            snapshot: None,
            replaces: self.restored_from,
        };
        cx.background_spawn(async move { contents.write().log_err() })
            .detach();
    }

    // SOLO: a card on who runs in the terminal and what it's doing, how full
    // its context is, where it runs and its tokens (see `agent_tab`).
    fn tab_tooltip_content(&self, cx: &App) -> Option<TabTooltipContent> {
        let card = self.tab_card(cx)?;
        // SOLO: a card with a note you can click stays while you move onto it.
        let clickable = card.explain.is_some();
        let tooltip = Box::new(Tooltip::element(move |_, cx| card.render(cx)));
        Some(if clickable {
            TabTooltipContent::Hoverable(tooltip)
        } else {
            TabTooltipContent::Custom(tooltip)
        })
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        let terminal = self.terminal().read(cx);
        // SOLO: an agent shows as its mark with its status on it, beside its
        // session's title.
        let agent = terminal
            .task()
            .is_none()
            .then(|| self.agent_status())
            .flatten();
        let title = match agent {
            Some(_) => self.tab_label_title(params.detail.unwrap_or(0), cx),
            None => self.smart_title(params.detail.unwrap_or(0), true, cx),
        };

        let (icon, icon_color, rerun_button) = match terminal.task() {
            Some(terminal_task) => match &terminal_task.status {
                TaskStatus::Running => (
                    IconName::PlayFilled,
                    Color::Disabled,
                    self.rerun_button(terminal_task),
                ),
                TaskStatus::Unknown => (
                    IconName::Warning,
                    Color::Warning,
                    self.rerun_button(terminal_task),
                ),
                TaskStatus::Completed { success } => {
                    let rerun_button = self.rerun_button(terminal_task);

                    if *success {
                        (IconName::Check, Color::Success, rerun_button)
                    } else {
                        (IconName::XCircle, Color::Error, rerun_button)
                    }
                }
            },
            None => (IconName::Terminal, Color::Muted, None),
        };

        let self_handle = self.self_handle.clone();
        h_flex()
            .gap_1()
            .group("term-tab-icon")
            .when(!params.selected, |this| {
                this.track_focus(&self.focus_handle)
            })
            .on_action({
                let self_handle = self_handle.clone();
                move |action: &RenameTerminal, window, cx| {
                    self_handle
                        .update(cx, |this, cx| this.rename_terminal(action, window, cx))
                        .ok();
                }
            })
            // SOLO: from the tab's menu, while the terminal isn't shown.
            .on_action({
                let self_handle = self_handle.clone();
                move |action: &workspace_grouping::MoveToOwnTab, window, cx| {
                    self_handle
                        .update(cx, |this, cx| this.move_to_own_tab(action, window, cx))
                        .ok();
                }
            })
            .on_action({
                let self_handle = self_handle.clone();
                move |action: &workspace_grouping::MoveToTab, window, cx| {
                    self_handle
                        .update(cx, |this, cx| this.move_to_tab(action, window, cx))
                        .ok();
                }
            })
            .on_action(
                move |action: &workspace_grouping::MoveToNewTab, window, cx| {
                    self_handle
                        .update(cx, |this, cx| this.move_to_new_tab(action, window, cx))
                        .ok();
                },
            )
            .child(
                h_flex()
                    .group("term-tab-icon")
                    .child(
                        div()
                            .when(rerun_button.is_some(), |this| {
                                this.hover(|style| style.invisible().w_0())
                            })
                            .map(|this| match agent {
                                Some((name, status)) => {
                                    let colors = cx.theme().colors();
                                    this.child(agent_tab::render_agent_badge(
                                        name,
                                        status,
                                        self.agent_status_phase(),
                                        if params.selected {
                                            colors.tab_active_background
                                        } else {
                                            colors.tab_inactive_background
                                        },
                                        cx,
                                    ))
                                }
                                None => this.child(Icon::new(icon).color(icon_color)),
                            }),
                    )
                    .when_some(rerun_button, |this, rerun_button| {
                        this.child(
                            div()
                                .absolute()
                                .visible_on_hover("term-tab-icon")
                                .child(rerun_button),
                        )
                    }),
            )
            .child(
                div()
                    .relative()
                    // SOLO: a narrow tab cuts only the title, then the mark of
                    // a terminal not in its tab's folders.
                    .min_w_0()
                    .flex_shrink(1000.)
                    .child(
                        Label::new(title)
                            .single_line()
                            .truncate()
                            // SOLO: a folder or program name, like "Admin".
                            .untranslated()
                            .color(params.text_color())
                            .when(self.is_renaming(), |this| this.alpha(0.)),
                    )
                    .when_some(self.rename_editor.clone(), |this, editor| {
                        let self_handle = self.self_handle.clone();
                        let self_handle_cancel = self.self_handle.clone();
                        this.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full()
                                .child(editor)
                                .on_action(move |_: &menu::Confirm, window, cx| {
                                    self_handle
                                        .update(cx, |this, cx| {
                                            this.finish_renaming(true, window, cx)
                                        })
                                        .ok();
                                })
                                .on_action(move |_: &menu::Cancel, window, cx| {
                                    self_handle_cancel
                                        .update(cx, |this, cx| {
                                            this.finish_renaming(false, window, cx)
                                        })
                                        .ok();
                                }),
                        )
                    }),
            )
            // SOLO: where a terminal not in its tab's folders is.
            .children(self.render_misplaced_mark(cx))
            // SOLO: how full the running agent's context is.
            .when_some(self.agent_context_fraction(cx), |this, fraction| {
                let colors = cx.theme().colors();
                let background = if params.selected {
                    colors.tab_active_background
                } else {
                    colors.tab_inactive_background
                };
                this.child(agent_tab::render_context_meter(fraction, background, cx))
            })
            // SOLO: a terminal that won't outlive Solo though it should.
            .when(terminal.host_failed(), |this| {
                this.child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::XSmall)
                        .color(Color::Warning),
                )
            })
            .children(agent_turns::render_tab_entry(self, cx))
            .into_any()
    }

    fn tab_content_text(&self, detail: usize, cx: &App) -> SharedString {
        self.smart_title(detail, true, cx).into()
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }

    fn handle_drop(
        &self,
        active_pane: &Pane,
        dropped: &dyn Any,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if self.read_only {
            return false;
        }
        let Some(project) = self.project.upgrade() else {
            return false;
        };

        if let Some(paths) = dropped.downcast_ref::<ExternalPaths>() {
            let is_local = project.read(cx).is_local();
            if is_local {
                self.add_paths_to_terminal(paths.paths(), window, cx);
                return true;
            }

            return false;
        } else if let Some(tab) = dropped.downcast_ref::<DraggedTab>() {
            let Some(self_handle) = self.self_handle.upgrade() else {
                return false;
            };

            let Some(workspace) = self.workspace.upgrade() else {
                return false;
            };

            let Some(this_pane) = workspace.read(cx).pane_for(&self_handle) else {
                return false;
            };

            let item = if tab.pane == this_pane {
                active_pane.item_for_index(tab.ix)
            } else {
                tab.pane.read(cx).item_for_index(tab.ix)
            };

            let Some(item) = item else {
                return false;
            };

            if item.downcast::<TerminalView>().is_some() {
                let Some(split_direction) = active_pane.drag_split_direction() else {
                    return false;
                };

                let Some(terminal_panel) = workspace.read(cx).panel::<TerminalPanel>(cx) else {
                    return false;
                };

                if !terminal_panel.read(cx).center.panes().contains(&&this_pane) {
                    return false;
                }

                let source = tab.pane.clone();
                let item_id_to_move = item.item_id();
                let is_zoomed = {
                    let terminal_panel = terminal_panel.read(cx);
                    if terminal_panel.active_pane == this_pane {
                        active_pane.is_zoomed()
                    } else {
                        terminal_panel.active_pane.read(cx).is_zoomed()
                    }
                };

                let workspace = workspace.downgrade();
                let terminal_panel = terminal_panel.downgrade();
                // Defer the split operation to avoid re-entrancy panic.
                // The pane may be the one currently being updated, so we cannot
                // call mark_positions (via split) synchronously.
                window
                    .spawn(cx, async move |cx| {
                        cx.update(|window, cx| {
                            let Ok(new_pane) = terminal_panel.update(cx, |terminal_panel, cx| {
                                let new_pane = terminal_panel::new_terminal_pane(
                                    workspace, project, is_zoomed, window, cx,
                                );
                                terminal_panel.center.split(
                                    &this_pane,
                                    &new_pane,
                                    split_direction,
                                    cx,
                                );
                                anyhow::Ok(new_pane)
                            }) else {
                                return;
                            };

                            let Some(new_pane) = new_pane.log_err() else {
                                return;
                            };

                            workspace::move_item(
                                &source,
                                &new_pane,
                                item_id_to_move,
                                new_pane.read(cx).active_item_index(),
                                true,
                                window,
                                cx,
                            );
                        })
                        .ok();
                    })
                    .detach();

                return true;
            } else {
                if let Some(project_path) = item.project_path(cx)
                    && let Some(path) = project.read(cx).absolute_path(&project_path, cx)
                {
                    self.add_paths_to_terminal(&[path], window, cx);
                    return true;
                }
            }

            return false;
        } else if let Some(selection) = dropped.downcast_ref::<DraggedSelection>() {
            let project = project.read(cx);
            let paths = selection
                .items()
                .map(|selected_entry| selected_entry.entry_id)
                .filter_map(|entry_id| project.path_for_entry(entry_id, cx))
                .filter_map(|project_path| project.absolute_path(&project_path, cx))
                .collect::<Vec<_>>();

            if !paths.is_empty() {
                self.add_paths_to_terminal(&paths, window, cx);
            }

            return true;
        } else if let Some(&entry_id) = dropped.downcast_ref::<ProjectEntryId>() {
            let project = project.read(cx);
            if let Some(path) = project
                .path_for_entry(entry_id, cx)
                .and_then(|project_path| project.absolute_path(&project_path, cx))
            {
                self.add_paths_to_terminal(&[path], window, cx);
            }

            return true;
        }

        false
    }

    fn tab_extra_context_menu_actions(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<(SharedString, Box<dyn gpui::Action>)> {
        let terminal = self.terminal.read(cx);
        let mut actions: Vec<(SharedString, Box<dyn gpui::Action>)> = Vec::new();
        if terminal.task().is_none() {
            actions.push(("Rename".into(), Box::new(RenameTerminal)));
        }
        if self.offers_remote_control() {
            actions.push((
                agent_context::remote_control_label().into(),
                Box::new(agent_context::EnableRemoteControl),
            ));
        }
        // SOLO: the timeline of the agent session the terminal runs.
        if self.has_run_agent(cx) {
            actions.push((
                util::i18n::tr("Agent Timeline", "Agent 时间线").into(),
                Box::new(agent_timeline::ShowAgentTimeline),
            ));
        }
        actions
    }

    // SOLO: moving the terminal to the tab of the folder it's in, when that
    // isn't this one, or to any other workspace tab.
    fn tab_extra_context_menu_group(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<workspace::item::TabContextEntry> {
        self.move_menu_entries(cx)
    }

    // SOLO: no "Close Clean" or "Make Tab Read-Only" for a terminal.
    fn tab_menu_has_document_entries(&self, _cx: &App) -> bool {
        false
    }

    fn buffer_kind(&self, _: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        workspace_id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let Ok(terminal) = self.project.update(cx, |project, cx| {
            let cwd = project
                .active_project_directory(cx)
                .map(|it| it.to_path_buf());
            project.clone_terminal(self.terminal(), cx, cwd)
        }) else {
            return Task::ready(None);
        };
        cx.spawn_in(window, async move |this, cx| {
            let terminal = terminal.await.log_err()?;
            this.update_in(cx, |this, window, cx| {
                cx.new(|cx| {
                    TerminalView::new(
                        terminal,
                        this.workspace.clone(),
                        workspace_id,
                        this.project.clone(),
                        window,
                        cx,
                    )
                })
            })
            .ok()
        })
    }

    fn is_dirty(&self, cx: &App) -> bool {
        match self.terminal.read(cx).task() {
            Some(task) => task.status == TaskStatus::Running,
            // SOLO: an agent's tab shows its status light, not the bell's dot.
            None => self.has_bell() && self.agent_status().is_none(),
        }
    }

    fn activated(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        // SOLO: switching to the terminal sees its bell.
        self.bell_seen(cx);
    }

    fn keeps_running_after_quit(&self, cx: &App) -> bool {
        self.has_host(cx)
            && (workspace::solo_quit::is_restarting(cx)
                || TerminalSettings::get_global(cx).keep_running_on_quit)
    }

    fn keeps_running_after_restart(&self, cx: &App) -> bool {
        self.has_host(cx)
    }

    fn running_program(&self, cx: &App) -> Option<workspace::item::RunningProgram> {
        self.program_ending_on_close(cx)
    }

    fn has_conflict(&self, _cx: &App) -> bool {
        false
    }

    fn can_save_as(&self, _cx: &App) -> bool {
        false
    }

    fn as_searchable(
        &self,
        handle: &Entity<Self>,
        _: &App,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(handle.clone()))
    }

    fn breadcrumb_location(&self, cx: &App) -> ToolbarItemLocation {
        if self.show_breadcrumbs && !self.terminal().read(cx).breadcrumb_text.trim().is_empty() {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        Some((
            vec![HighlightedText {
                text: self.terminal().read(cx).breadcrumb_text.clone().into(),
                highlights: vec![],
            }],
            None,
        ))
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.terminal().read(cx).task().is_none() {
            if let Some((new_id, old_id)) = workspace.database_id().zip(self.workspace_id) {
                log::debug!(
                    "Updating workspace id for the terminal, old: {old_id:?}, new: {new_id:?}",
                );
                let db = TerminalDb::global(cx);
                let entity_id = cx.entity_id().as_u64();
                cx.background_spawn(async move {
                    db.update_workspace_id(new_id, old_id, entity_id).await
                })
                .detach();
            }
            self.workspace_id = workspace.database_id();
        }
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

impl SerializableItem for TerminalView {
    fn serialized_item_kind() -> &'static str {
        "Terminal"
    }

    // SOLO: not here: the workspace knows only of the terminals in its center,
    // and the terminal panel may not have read those it has to restore yet. It
    // deletes the closed ones of both, see `TerminalPanel`.
    fn cleanup(
        _workspace_id: WorkspaceId,
        _alive_items: Vec<workspace::ItemId>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        Task::ready(Ok(()))
    }

    fn serialize(
        &mut self,
        _workspace: &mut Workspace,
        item_id: workspace::ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<anyhow::Result<()>>> {
        let terminal = self.terminal().read(cx);
        if terminal.task().is_some() {
            return None;
        }

        if !self.needs_serialize {
            return None;
        }

        let workspace_id = self.workspace_id?;
        let cwd = terminal.working_directory();
        let custom_title = self.custom_title.clone();
        let host = self.host_pipe(cx).map(str::to_string);
        // SOLO: once it's known, so that what's saved isn't cleared before.
        let kept_out_of = self
            .grouping
            .kept_out_of
            .as_ref()
            .map(workspace_grouping::kept_out_of_to_text);
        self.needs_serialize = false;

        let db = TerminalDb::global(cx);
        Some(cx.background_spawn(async move {
            if let Some(cwd) = cwd {
                db.save_working_directory(item_id, workspace_id, cwd)
                    .await?;
            }
            db.save_custom_title(item_id, workspace_id, custom_title)
                .await?;
            db.save_terminal_host(item_id, workspace_id, host).await?;
            if let Some(kept_out_of) = kept_out_of {
                db.save_kept_out_of(item_id, workspace_id, kept_out_of)
                    .await?;
            }
            Ok(())
        }))
    }

    fn should_serialize(&self, _: &Self::Event) -> bool {
        self.needs_serialize
    }

    fn deserialize(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: workspace::ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<Self>>> {
        window.spawn(cx, async move |cx| {
            #[cfg(test)]
            if let Some(held) =
                cx.update(|_, cx| cx.default_global::<HeldForTest>().0.remove(&item_id))?
            {
                held.await.ok();
            }
            let (cwd, custom_title, mut agent_session, host, kept_out_of) = cx
                .update(|_window, cx| {
                    let db = TerminalDb::global(cx);
                    let from_db = db
                        .get_working_directory(item_id, workspace_id)
                        .log_err()
                        .flatten();
                    let cwd = if from_db
                        .as_ref()
                        .is_some_and(|from_db| !from_db.as_os_str().is_empty())
                    {
                        from_db
                    } else {
                        workspace
                            .upgrade()
                            .and_then(|workspace| default_working_directory(workspace.read(cx), cx))
                    };
                    let custom_title = db
                        .get_custom_title(item_id, workspace_id)
                        .log_err()
                        .flatten()
                        .filter(|title| !title.trim().is_empty());
                    let agent_session =
                        agent_resume::saved_agent_session(&db, item_id, workspace_id);
                    let host = db
                        .get_terminal_host(item_id, workspace_id)
                        .log_err()
                        .flatten()
                        .filter(|host| !host.is_empty());
                    let kept_out_of = workspace_grouping::saved_kept_out_of(
                        item_id,
                        workspace_id,
                        &workspace,
                        cx,
                    );
                    (cwd, custom_title, agent_session, host, kept_out_of)
                })
                .ok()
                .unwrap_or_default();

            // SOLO: open already in another tab of the window, where it went
            // before its own tab was opened: it moves here rather than be
            // dropped for a new shell (its host can't take two terminals).
            if let Some(pipe) = host.as_deref()
                && let Some(open) = cx.update(|window, cx| {
                    let workspace = workspace.upgrade()?;
                    workspace_grouping::take_open_terminal(pipe, &workspace, window, cx)
                })?
            {
                log::info!("the saved terminal {pipe} is open in another tab, moving it to its own");
                return Ok(open);
            }

            let contents = if cx
                .update(|_, cx| TerminalSettings::get_global(cx).restore_contents)?
            {
                cx.background_spawn(async move { session_contents::load(workspace_id, item_id) })
                    .await
            } else {
                None
            };
            // SOLO: the host it ran in, if that's still running.
            let saved_host = host.clone();
            let env = host
                .map(|host| (terminal::HOST_RECONNECT_ENV.to_string(), host))
                .into_iter()
                .collect();
            let terminal = project
                .update(cx, |project, cx| {
                    project.create_terminal_shell_with_env(cwd, env, cx)
                })
                .await?;
            // SOLO: reconnected, the shell and what ran in it are still there,
            // with their output: nothing to restore or resume.
            let mut contents = contents;
            let mut reconnected_session = None;
            if terminal.read_with(cx, |terminal, _| terminal.reconnected_to_host()) {
                contents = None;
                // SOLO: not offered to resume, but it tells what runs.
                reconnected_session = agent_session.take();
            }
            // SOLO: written before the shell prints, which it does below them.
            let had_contents = contents.is_some();
            if let Some(contents) = contents {
                terminal.update(cx, |terminal, cx| terminal.restore_session(&contents, cx));
            }
            let kept_out_of_text = workspace_grouping::kept_out_of_to_text(&kept_out_of);
            let view = cx.update(|window, cx| {
                cx.new(|cx| {
                    let mut view = TerminalView::new(
                        terminal,
                        workspace,
                        Some(workspace_id),
                        project.downgrade(),
                        window,
                        cx,
                    );
                    if custom_title.is_some() {
                        view.custom_title = custom_title;
                    }
                    view.saved_host = saved_host;
                    view.grouping.kept_out_of = Some(kept_out_of);
                    // SOLO: kept for the next restart too, under this
                    // terminal, until what runs ends.
                    if let Some(session) = reconnected_session {
                        view.keep_reconnected_agent_session(session, cx);
                    }
                    view.restored_at_startup = true;
                    // SOLO: a terminal an earlier Solo left running stays kept
                    // from now on, also if Solo crashes before its tab shows
                    // (output is processed, and keeping updated, as it does).
                    view.update_keep_running(cx);
                    // The workspace saves restored terminals under a new id.
                    if had_contents {
                        view.restored_from = Some(item_id);
                        view.schedule_save_contents(Duration::from_secs(5), cx);
                    }
                    // SOLO: its agent was running when Solo quit.
                    if let Some(agent_session) = agent_session {
                        view.offer_agent_session(agent_session, cx);
                    }
                    view
                })
            })?;
            // SOLO: saved with this terminal before the saved one is deleted,
            // once its workspace's are restored.
            if let Some(kept_out_of) = kept_out_of_text {
                let db = cx.update(|_, cx| TerminalDb::global(cx))?;
                db.add_kept_out_of(view.entity_id().as_u64(), workspace_id, kept_out_of)
                    .await
                    .log_err();
            }
            Ok(view)
        })
    }
}

impl SearchableItem for TerminalView {
    type Match = Range;

    fn supported_options(&self) -> SearchOptions {
        SearchOptions {
            case: false,
            word: false,
            regex: true,
            replacement: false,
            selection: false,
            select_all: false,
            find_in_results: false,
        }
    }

    /// Clear stored matches
    fn clear_matches(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.terminal().update(cx, |term, _| term.matches.clear())
    }

    /// Store matches returned from find_matches somewhere for rendering
    fn update_matches(
        &mut self,
        matches: &[Self::Match],
        _active_match_index: Option<usize>,
        _token: SearchToken,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal()
            .update(cx, |term, _| term.matches = matches.to_vec())
    }

    /// Returns the selection content to pre-load into this search
    fn query_suggestion(
        &mut self,
        _seed_query_override: Option<SeedQuerySetting>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        self.terminal()
            .read(cx)
            .last_content
            .selection_text
            .clone()
            .unwrap_or_default()
    }

    /// Focus match at given index into the Vec of matches
    fn activate_match(
        &mut self,
        index: usize,
        _: &[Self::Match],
        _token: SearchToken,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal()
            .update(cx, |term, _| term.activate_match(index));
        cx.notify();
    }

    /// Add selections for all matches given.
    fn select_matches(
        &mut self,
        matches: &[Self::Match],
        _token: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal()
            .update(cx, |term, _| term.select_matches(matches));
        cx.notify();
    }

    /// Get all of the matches for this query, should be done on the background
    fn find_matches(
        &mut self,
        query: Arc<SearchQuery>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Vec<Self::Match>> {
        if let Some(s) = regex_search_for_query(&query) {
            self.terminal()
                .update(cx, |term, cx| term.find_matches(s, cx))
        } else {
            Task::ready(vec![])
        }
    }

    /// Reports back to the search toolbar what the active match should be (the selection)
    fn active_match_index(
        &mut self,
        direction: Direction,
        matches: &[Self::Match],
        _token: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        // Selection head might have a value if there's a selection that isn't
        // associated with a match. Therefore, if there are no matches, we should
        // report None, no matter the state of the terminal

        if !matches.is_empty() {
            if let Some(selection_head) = self.terminal().read(cx).selection_head {
                // If selection head is contained in a match. Return that match
                match direction {
                    Direction::Prev => {
                        // If no selection before selection head, return the first match
                        Some(
                            matches
                                .iter()
                                .enumerate()
                                .rev()
                                .find(|(_, search_match)| {
                                    search_match.contains(selection_head)
                                        || search_match.start() < selection_head
                                })
                                .map(|(ix, _)| ix)
                                .unwrap_or(0),
                        )
                    }
                    Direction::Next => {
                        // If no selection after selection head, return the last match
                        Some(
                            matches
                                .iter()
                                .enumerate()
                                .find(|(_, search_match)| {
                                    search_match.contains(selection_head)
                                        || search_match.start() > selection_head
                                })
                                .map(|(ix, _)| ix)
                                .unwrap_or(matches.len().saturating_sub(1)),
                        )
                    }
                }
            } else {
                // Matches found but no active selection, return the first last one (closest to cursor)
                Some(matches.len().saturating_sub(1))
            }
        } else {
            None
        }
    }
    fn replace(
        &mut self,
        _: &Self::Match,
        _: &SearchQuery,
        _token: SearchToken,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) {
        // Replacement is not supported in terminal view, so this is a no-op.
    }
}

/// Gets the working directory for the given workspace, respecting the user's settings.
/// Falls back to home directory when no project directory is available.
///
/// For remote projects, local-only resolution (home dir fallback, shell expansion,
/// local `is_dir` checks) is skipped -- returning `None` lets the remote shell
/// open in the remote user's home directory by default.
pub fn default_working_directory(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    let is_remote = workspace.project().read(cx).is_remote();
    let directory = match &TerminalSettings::get_global(cx).working_directory {
        WorkingDirectory::CurrentFileDirectory => workspace
            .project()
            .read(cx)
            .active_entry_directory(cx)
            .or_else(|| current_project_directory(workspace, cx)),
        WorkingDirectory::CurrentProjectDirectory => current_project_directory(workspace, cx),
        WorkingDirectory::FirstProjectDirectory => first_project_directory(workspace, cx),
        WorkingDirectory::AlwaysHome => None,
        WorkingDirectory::Always { directory } if !is_remote => shellexpand::full(directory)
            .ok()
            .map(|dir| Path::new(&dir.to_string()).to_path_buf())
            .filter(|dir| dir.is_dir()),
        WorkingDirectory::Always { .. } => None,
    };

    if is_remote {
        directory
    } else {
        directory.or_else(dirs::home_dir)
    }
}

fn current_project_directory(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    workspace
        .project()
        .read(cx)
        .active_project_directory(cx)
        .as_deref()
        .map(Path::to_path_buf)
        .or_else(|| first_project_directory(workspace, cx))
}

///Gets the first project's home directory, or the home directory
fn first_project_directory(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    let worktree = workspace.worktrees(cx).next()?.read(cx);
    let worktree_path = worktree.abs_path();
    if worktree.root_entry()?.is_dir() {
        Some(worktree_path.to_path_buf())
    } else {
        // If worktree is a file, return its parent directory
        worktree_path.parent().map(|p| p.to_path_buf())
    }
}

/// SOLO: voice input into the program running in `terminal`: pasted, as one
/// line, so that what was said is never run.
pub(crate) fn terminal_voice_destination(
    terminal: Entity<Terminal>,
    view: Option<voice_input::OriginView>,
) -> voice_input::Destination {
    let origin = terminal.entity_id();
    let terminal = terminal.downgrade();
    voice_input::Destination {
        origin,
        view,
        deliver: Box::new(move |text, cx| {
            // Line breaks become spaces and no control character gets
            // through, whatever the engine returned: they would run it.
            let text = text
                .chars()
                .map(|character| {
                    if character == '\r' || character == '\n' {
                        ' '
                    } else {
                        character
                    }
                })
                .filter(|character| !character.is_control())
                .collect::<String>();
            terminal
                .update(cx, |terminal, _| terminal.paste(&text))
                .log_err();
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{ScrollDelta, TestAppContext, UpdateGlobal, VisualTestContext};
    use project::{Entry, Project, ProjectPath, Worktree};
    use remote::RemoteClient;
    use std::path::{Path, PathBuf};
    use util::paths::PathStyle;
    use util::rel_path::RelPath;
    use workspace::item::test::{TestItem, TestProjectItem};
    use workspace::{AppState, MultiWorkspace, SelectedEntry};

    fn expected_drop_text(paths: &[PathBuf]) -> String {
        let mut text = String::new();
        for path in paths {
            text.push(' ');
            text.push_str(&shlex::try_quote(path.to_str().unwrap()).unwrap());
        }
        text.push(' ');
        text
    }

    fn assert_drop_writes_to_terminal(
        pane: &Entity<Pane>,
        terminal_view_index: usize,
        terminal: &Entity<Terminal>,
        dropped: &dyn Any,
        expected_text: &str,
        window: &mut Window,
        cx: &mut Context<MultiWorkspace>,
    ) {
        let _ = terminal.update(cx, |terminal, _| terminal.take_input_log());

        let handled = pane.update(cx, |pane, cx| {
            pane.item_for_index(terminal_view_index)
                .unwrap()
                .handle_drop(pane, dropped, window, cx)
        });
        assert!(handled, "handle_drop should return true for {:?}", dropped);

        let mut input_log = terminal.update(cx, |terminal, _| terminal.take_input_log());
        assert_eq!(input_log.len(), 1, "expected exactly one write to terminal");
        let written =
            String::from_utf8(input_log.remove(0)).expect("terminal write should be valid UTF-8");
        assert_eq!(written, expected_text);
    }

    // DEC private mode 1049: a program writes this to enter the alternate screen buffer.
    const ENTER_ALT_SCREEN: &[u8] = b"\x1b[?1049h";

    // CSI `1;2A` = cursor-up with the xterm Shift modifier (`1 + 1` for Shift).
    const SHIFT_UP_ESCAPE: &[u8] = b"\x1b[1;2A";

    #[gpui::test]
    async fn replacing_output_resets_view_scrolling_hover_and_search(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, false, true, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_raw_output(b"\x1b[1 q", cx);
        });
        cx.run_until_parked();
        assert!(terminal_view.read_with(&cx, |view, _| view.blinking_terminal_enabled));
        cx.update(|_, cx| {
            terminal_view.update(cx, |view, _| {
                view.scroll_top = px(25.);
                view.scroll_handle.future_display_offset.set(Some(3));
                view.hover = Some(HoverTarget {
                    tooltip: "stale".into(),
                    hovered_word: HoveredWord {
                        word: "stale".into(),
                        word_match: Range::new(
                            terminal::Point::new(0, 0),
                            terminal::Point::new(0, 5),
                        ),
                        id: 0,
                    },
                });
            });
            terminal.update(cx, |terminal, cx| {
                terminal.write_raw_output(b"old", cx);
                terminal.matches.push(Range::new(
                    terminal::Point::new(0, 0),
                    terminal::Point::new(0, 3),
                ));
                terminal
                    .replace_display_output(b"new", cx)
                    .expect("replace");
            });
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let view = terminal_view.read(cx);
            assert_eq!(view.scroll_top, Pixels::ZERO);
            assert!(view.scroll_handle.future_display_offset.get().is_none());
            assert!(view.hover.is_none());
            assert!(view.is_read_only());
            assert!(!view.blinking_terminal_enabled);
            assert!(terminal.read(cx).matches.is_empty());
        });
    }

    #[gpui::test]
    async fn test_mouse_wheel_zoom(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, _terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        let set_mouse_wheel_zoom = |enabled: bool, cx: &mut VisualTestContext| {
            cx.update(|_window, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.editor.mouse_wheel_zoom = Some(enabled);
                    });
                });
            });
        };

        let buffer_font_size = |cx: &VisualTestContext| {
            cx.read(|cx| theme_settings::ThemeSettings::get_global(cx).buffer_font_size(cx))
        };

        let zoom_scroll =
            |position: gpui::Point<Pixels>, lines: f32, cx: &mut VisualTestContext| {
                let modifiers = cx.read(|cx| gpui::Modifiers::secondary_key(cx));

                cx.simulate_event(ScrollEvent {
                    position,
                    delta: ScrollDelta::Lines(gpui::point(0., lines)),
                    modifiers,
                    ..Default::default()
                });
            };

        cx.simulate_resize(gpui::size(px(400.), px(200.)));
        cx.draw(
            gpui::Point::default(),
            gpui::size(px(400.), px(200.)),
            |_, _| terminal_view.clone().into_any_element(),
        );
        cx.run_until_parked();

        let position =
            terminal_view.read_with(&cx, |view, cx| view.terminal_bounds(cx).bounds.center());

        set_mouse_wheel_zoom(true, &mut cx);
        let initial_font_size = buffer_font_size(&cx);
        zoom_scroll(position, 1., &mut cx);
        assert!(buffer_font_size(&cx) > initial_font_size);
        zoom_scroll(position, -1., &mut cx);
        assert_eq!(buffer_font_size(&cx), initial_font_size);
        zoom_scroll(position, -1., &mut cx);
        assert!(buffer_font_size(&cx) < initial_font_size);

        set_mouse_wheel_zoom(false, &mut cx);
        let initial_font_size = buffer_font_size(&cx);
        zoom_scroll(position, 1., &mut cx);
        assert_eq!(buffer_font_size(&cx), initial_font_size);

        set_mouse_wheel_zoom(true, &mut cx);
        cx.update(|window, cx| {
            terminal_view.update(cx, |terminal_view, cx| {
                terminal_view.set_embedded_mode(None, cx);

                // Embedded terminals ignore scroll events unless focused.
                window.focus(&terminal_view.focus_handle, cx)
            });
        });

        cx.draw(
            gpui::Point::default(),
            gpui::size(px(400.), px(200.)),
            |_, _| terminal_view.clone().into_any_element(),
        );
        cx.run_until_parked();

        let position =
            terminal_view.read_with(&cx, |view, cx| view.terminal_bounds(cx).bounds.center());

        let initial_font_size = buffer_font_size(&cx);
        zoom_scroll(position, 1., &mut cx);
        assert_eq!(buffer_font_size(&cx), initial_font_size);
    }

    #[gpui::test]
    async fn edit_menu_copy_and_paste_are_available_when_terminal_is_focused(
        cx: &mut TestAppContext,
    ) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(window.is_action_available(&editor::actions::Copy, cx));
            assert!(window.is_action_available(&editor::actions::Paste, cx));

            cx.write_to_clipboard(gpui::ClipboardItem::new_string("foo".to_string()));
            terminal.update(cx, |terminal, _| terminal.take_input_log());
            window.dispatch_action(Box::new(editor::actions::Paste), cx);
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            let input_log = terminal.update(cx, |terminal, _| terminal.take_input_log());
            assert_eq!(input_log, vec![b"foo".to_vec()]);
        });
    }

    #[gpui::test]
    async fn read_only_blocks_input_actions_and_preserves_output(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let rerun_count = Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            cx.on_action({
                let rerun_count = rerun_count.clone();
                move |_: &solo_actions::Rerun, _| rerun_count.set(rerun_count.get() + 1)
            });
        });
        let (pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, true, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        for output in [
            b"provider output".as_slice(),
            b"\x1b[?1049hprovider alternate-screen output".as_slice(),
        ] {
            let content = cx.update(|window, cx| {
                terminal.update(cx, |terminal, cx| {
                    terminal.write_output(output, cx);
                    terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
                    terminal.get_content()
                })
            });
            cx.simulate_keystrokes("a enter ctrl-v shift-up");
            cx.update(|_, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string("clipboard input".into()));
            });

            let actions: Vec<Box<dyn Action>> = vec![
                Box::new(SendText("direct input".into())),
                Box::new(SendKeystroke("enter".into())),
                Box::new(Paste),
                Box::new(editor::actions::Paste),
                Box::new(PasteText),
                Box::new(Clear),
                Box::new(ShowCharacterPalette),
                Box::new(RerunTask),
            ];
            for action in actions {
                cx.update(|window, cx| window.dispatch_action(action, cx));
                cx.run_until_parked();
            }
            cx.update(|window, cx| {
                let paths = ExternalPaths(vec![PathBuf::from(util::path!("/root.txt"))].into());
                assert!(!pane.update(cx, |pane, cx| {
                    terminal_view.update(cx, |view, cx| view.handle_drop(pane, &paths, window, cx))
                }));
                terminal_view.update(cx, |view, cx| {
                    view.add_paths_to_terminal(paths.paths(), window, cx);
                });
                terminal.update(cx, |terminal, cx| {
                    terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
                    assert!(terminal.take_input_log().is_empty());
                    assert!(terminal.take_pty_write_log().is_empty());
                    assert_eq!(terminal.get_content(), content);
                });
            });
        }
        assert_eq!(rerun_count.get(), 0);
    }

    #[gpui::test]
    async fn read_only_preserves_vi_navigation_without_enabling_input(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, true, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"first line\nsecond line\n", cx);
                terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
            });
            window.dispatch_action(Box::new(ToggleViMode), cx);
        });
        cx.run_until_parked();
        let cursor = terminal.read_with(&cx, |terminal, _| {
            assert!(terminal.vi_mode_enabled());
            terminal.last_content.cursor.point
        });
        cx.update(|window, cx| {
            window.dispatch_action(Box::new(SendKeystroke("k".into())), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            terminal.read_with(&cx, |terminal, _| terminal.last_content.cursor.point.line),
            cursor.line - 1,
        );
        cx.simulate_keystrokes("v l");
        assert!(
            terminal
                .read_with(&cx, |terminal, _| terminal
                    .last_content
                    .selection_text
                    .clone())
                .is_some_and(|text| !text.is_empty()),
        );
        cx.simulate_keystrokes("y");
        assert!(
            cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
                .is_some_and(|text| !text.is_empty()),
        );
        cx.simulate_keystrokes("i");
        assert!(!terminal.read_with(&cx, |terminal, _| terminal.vi_mode_enabled()));
        cx.simulate_keystrokes("a enter");
        cx.update(|window, cx| {
            window.dispatch_action(Box::new(SendKeystroke("enter".into())), cx);
        });
        cx.run_until_parked();
        assert!(
            terminal
                .update(&mut cx, |terminal, _| terminal.take_input_log())
                .is_empty()
        );
    }

    #[gpui::test]
    async fn read_only_mouse_selection_and_focus_do_not_report_input(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, true, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"\x1b[?1003h\x1b[?1006h\x1b[?1004hhello world\n", cx);
                terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
                terminal.take_pty_write_log();
            });
            window.blur(cx);
        });
        cx.run_until_parked();
        let bounds = terminal.read_with(&cx, |terminal, _| terminal.last_content.terminal_bounds);
        let start =
            bounds.bounds.origin + gpui::point(bounds.cell_width * 0.1, bounds.line_height * 0.5);
        let end =
            bounds.bounds.origin + gpui::point(bounds.cell_width * 5.1, bounds.line_height * 0.5);
        cx.simulate_mouse_move(start, None, gpui::Modifiers::default());
        cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_move(end, Some(MouseButton::Left), gpui::Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, gpui::Modifiers::default());
        cx.update(|window, cx| window.dispatch_action(Box::new(Copy), cx));
        cx.run_until_parked();
        assert_eq!(
            cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text())),
            Some("hello".into()),
        );
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        assert!(
            terminal
                .update(&mut cx, |terminal, _| terminal.take_pty_write_log())
                .is_empty()
        );
    }

    #[gpui::test]
    async fn shift_up_scrolls_history_in_normal_screen(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let output = (0..200)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(output.as_bytes(), cx);
                terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
            });
        });
        terminal.read_with(&cx, |terminal, _| {
            assert!(!terminal.last_content.mode.contains(Modes::ALT_SCREEN));
            assert_eq!(terminal.last_content.display_offset, 0);
        });

        cx.simulate_keystrokes("shift-up");
        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.sync(MouseInputMode::ReportToTerminal, window, cx)
            });
        });

        assert_eq!(
            terminal.read_with(&cx, |terminal, _| terminal.last_content.display_offset),
            1,
            "shift-up should scroll terminal history in the normal screen",
        );
        assert!(
            terminal
                .update(&mut cx, |terminal, _| terminal.take_input_log())
                .is_empty(),
            "shift-up in the normal screen should not be forwarded to the shell",
        );
    }

    #[gpui::test]
    async fn shift_up_is_forwarded_to_program_in_alt_screen(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(ENTER_ALT_SCREEN, cx);
                terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
            });
        });
        terminal.read_with(&cx, |terminal, _| {
            assert!(terminal.last_content.mode.contains(Modes::ALT_SCREEN));
        });

        cx.simulate_keystrokes("shift-up");
        assert_eq!(
            terminal.update(&mut cx, |terminal, _| terminal.take_input_log()),
            vec![SHIFT_UP_ESCAPE.to_vec()],
            "shift-up should be forwarded to the program in the alternate screen",
        );
    }

    #[cfg(target_os = "linux")]
    #[gpui::test]
    async fn ctrl_q_is_forwarded_to_terminal_not_quit(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("ctrl-q");
        assert_eq!(
            terminal.update(&mut cx, |terminal, _| terminal.take_input_log()),
            vec![vec![0x11]],
            "ctrl-q in a focused terminal should send 0x11 to the PTY, not trigger solo::Quit",
        );
    }

    #[gpui::test]
    async fn altgr_character_input_is_not_swallowed_as_meta_sequence(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.terminal.get_or_insert_default().option_as_meta = Some(true);
                });
            });
        });
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let mut altgr_a = Keystroke::parse("ctrl-alt-a").unwrap();
        altgr_a.key_char = Some("ą".to_string());

        let propagate = cx.update(|window, cx| {
            window
                .dispatch_event(
                    gpui::PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: altgr_a.clone(),
                        is_held: false,
                        prefer_character_input: true,
                    }),
                    cx,
                )
                .propagate
        });
        assert!(
            propagate,
            "a keystroke that produced a character must propagate so the platform can commit the text",
        );
        assert_eq!(
            terminal.update(&mut cx, |terminal, _| terminal.take_input_log()),
            Vec::<Vec<u8>>::new(),
            "AltGr-produced characters must not be sent as meta escape sequences",
        );

        let propagate = cx.update(|window, cx| {
            window
                .dispatch_event(
                    gpui::PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: altgr_a,
                        is_held: false,
                        prefer_character_input: false,
                    }),
                    cx,
                )
                .propagate
        });
        assert!(!propagate);
        assert_eq!(
            terminal.update(&mut cx, |terminal, _| terminal.take_input_log()),
            vec![b"\x1b\x01".to_vec()],
            "ctrl-alt-a without character input preference is still sent as meta ctrl-a",
        );
    }

    // Working directory calculation tests

    // No Worktrees in project -> home_dir()
    #[gpui::test]
    async fn no_worktree(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        cx.read(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            //Make sure environment is as expected
            assert!(active_entry.is_none());
            assert!(workspace.worktrees(cx).next().is_none());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, dirs::home_dir());
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, None);
        });
    }

    #[gpui::test]
    async fn remote_no_worktree_uses_remote_shell_default_cwd(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (_project, workspace) = init_remote_test(cx, server_cx).await;

        cx.read(|cx| {
            let workspace = workspace.read(cx);

            assert!(workspace.project().read(cx).is_remote());
            assert!(workspace.worktrees(cx).next().is_none());
            assert_eq!(default_working_directory(workspace, cx), None);
        });
    }

    // No active entry, but a worktree, worktree is a file -> parent directory
    #[gpui::test]
    async fn no_active_entry_worktree_is_file(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        create_file_wt(project.clone(), "/root.txt", cx).await;
        cx.read(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            //Make sure environment is as expected
            assert!(active_entry.is_none());
            assert!(workspace.worktrees(cx).next().is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/").to_path_buf()));
        });
    }

    // No active entry, but a worktree, worktree is a folder -> worktree_folder
    #[gpui::test]
    async fn no_active_entry_worktree_is_dir(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root/", cx).await;
        cx.update(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            assert!(active_entry.is_none());
            assert!(workspace.worktrees(cx).next().is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root/").to_path_buf()));
        });
    }

    // Active entry with a work tree, worktree is a file -> worktree_folder()
    #[gpui::test]
    async fn active_entry_worktree_is_file(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root1/", cx).await;
        let (wt2, entry2) = create_file_wt(project.clone(), "/root2.txt", cx).await;
        insert_active_entry_for(wt2, entry2, project.clone(), cx);

        cx.update(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            assert!(active_entry.is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root1/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root1/").to_path_buf()));
        });
    }

    // Active entry, with a worktree, worktree is a folder -> worktree_folder
    #[gpui::test]
    async fn active_entry_worktree_is_dir(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root1/", cx).await;
        let (wt2, entry2) = create_folder_wt(project.clone(), "/root2/", cx).await;
        insert_active_entry_for(wt2, entry2, project.clone(), cx);

        cx.update(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            assert!(active_entry.is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root2/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root1/").to_path_buf()));
        });
    }

    // active_entry_directory: No active entry -> returns None (used by CurrentFileDirectory)
    #[gpui::test]
    async fn active_entry_directory_no_active_entry(cx: &mut TestAppContext) {
        let (project, _workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root/", cx).await;

        cx.update(|cx| {
            assert!(project.read(cx).active_entry().is_none());

            let res = project.read(cx).active_entry_directory(cx);
            assert_eq!(res, None);
        });
    }

    // active_entry_directory: Active entry is file -> returns parent directory (used by CurrentFileDirectory)
    #[gpui::test]
    async fn active_entry_directory_active_file(cx: &mut TestAppContext) {
        let (project, _workspace) = init_test(cx).await;

        let (wt, _entry) = create_folder_wt(project.clone(), "/root/", cx).await;
        let entry = create_file_in_worktree(wt.clone(), "src/main.rs", cx).await;
        insert_active_entry_for(wt, entry, project.clone(), cx);

        cx.update(|cx| {
            let res = project.read(cx).active_entry_directory(cx);
            assert_eq!(res, Some(Path::new("/root/src").to_path_buf()));
        });
    }

    // active_entry_directory: Active entry is directory -> returns that directory (used by CurrentFileDirectory)
    #[gpui::test]
    async fn active_entry_directory_active_dir(cx: &mut TestAppContext) {
        let (project, _workspace) = init_test(cx).await;

        let (wt, entry) = create_folder_wt(project.clone(), "/root/", cx).await;
        insert_active_entry_for(wt, entry, project.clone(), cx);

        cx.update(|cx| {
            let res = project.read(cx).active_entry_directory(cx);
            assert_eq!(res, Some(Path::new("/root/").to_path_buf()));
        });
    }

    /// Creates a worktree with 1 file: /root.txt
    pub async fn init_test(cx: &mut TestAppContext) -> (Entity<Project>, Entity<Workspace>) {
        let (project, workspace, _) = init_test_with_window(cx).await;
        (project, workspace)
    }

    fn load_default_keymap(cx: &mut App) {
        cx.bind_keys(
            settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .unwrap(),
        );
    }

    pub(super) fn add_display_only_terminal(
        project: &Entity<Project>,
        window_handle: gpui::WindowHandle<MultiWorkspace>,
        focus: bool,
        read_only: bool,
        cx: &mut TestAppContext,
    ) -> (Entity<Pane>, Entity<Terminal>, Entity<TerminalView>) {
        let project = project.clone();
        window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let active_pane = workspace.read(cx).active_pane().clone();

                let terminal = cx.new(|cx| {
                    terminal::TerminalBuilder::new_display_only(
                        CursorShape::default(),
                        terminal::terminal_settings::AlternateScroll::On,
                        None,
                        0,
                        cx.background_executor(),
                        PathStyle::local(),
                    )
                    .subscribe(cx)
                });
                let terminal_view = cx.new(|cx| {
                    TerminalView::new(
                        terminal.clone(),
                        workspace.downgrade(),
                        None,
                        project.downgrade(),
                        window,
                        cx,
                    )
                    .with_read_only(read_only)
                });

                active_pane.update(cx, |pane, cx| {
                    pane.add_item(
                        Box::new(terminal_view.clone()),
                        true,
                        false,
                        None,
                        window,
                        cx,
                    );
                });

                if focus {
                    let focus_handle = terminal_view.read(cx).focus_handle.clone();
                    focus_handle.focus(window, cx);
                }

                (active_pane, terminal, terminal_view)
            })
            .unwrap()
    }

    /// Creates a worktree with 1 file /root.txt and returns the project, workspace, and window handle.
    pub(super) async fn init_test_with_window(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Project>,
        Entity<Workspace>,
        gpui::WindowHandle<MultiWorkspace>,
    ) {
        let params = cx.update(AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });

        let project = Project::test(params.fs.clone(), [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        (project, workspace, window_handle)
    }

    async fn init_remote_test(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> (Entity<Project>, Entity<Workspace>) {
        let (project, workspace, _) = init_remote_test_with_window(cx, server_cx).await;
        (project, workspace)
    }

    /// SOLO: a remote project (on a fake server) in a window.
    pub(super) async fn init_remote_test_with_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> (
        Entity<Project>,
        Entity<Workspace>,
        gpui::WindowHandle<MultiWorkspace>,
    ) {
        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let params = cx.update(AppState::test);
        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let ping_handler = server_cx.new(|_| ());
        server_session.add_request_handler::<rpc::proto::Ping, _, _, _>(
            ping_handler.downgrade(),
            |_entity, _envelope, _cx| async { Ok(rpc::proto::Ack {}) },
        );
        drop(connect_guard);

        let remote_client = RemoteClient::connect_mock(opts, cx).await;
        let project = cx.update(|cx| {
            Project::remote(
                remote_client,
                params.client.clone(),
                params.node_runtime.clone(),
                params.user_store.clone(),
                params.languages.clone(),
                params.fs.clone(),
                false,
                cx,
            )
        });

        let window_handle = cx.add_window({
            let params = params.clone();
            let project_for_workspace = project.clone();
            move |window, cx| {
                window.activate_window();
                let workspace = cx.new(|cx| {
                    Workspace::new(
                        None,
                        project_for_workspace.clone(),
                        params.clone(),
                        window,
                        cx,
                    )
                });
                MultiWorkspace::new(workspace, window, cx)
            }
        });
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        (project, workspace, window_handle)
    }

    /// Creates a file in the given worktree and returns its entry.
    async fn create_file_in_worktree(
        worktree: Entity<Worktree>,
        relative_path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> Entry {
        cx.update(|cx| {
            worktree.update(cx, |worktree, cx| {
                worktree.create_entry(
                    RelPath::new(relative_path.as_ref(), PathStyle::local())
                        .unwrap()
                        .as_ref()
                        .into(),
                    false,
                    None,
                    cx,
                )
            })
        })
        .await
        .unwrap()
        .into_included()
        .unwrap()
    }

    /// Creates a worktree with 1 folder: /root{suffix}/
    async fn create_folder_wt(
        project: Entity<Project>,
        path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> (Entity<Worktree>, Entry) {
        create_wt(project, true, path, cx).await
    }

    /// Creates a worktree with 1 file: /root{suffix}.txt
    async fn create_file_wt(
        project: Entity<Project>,
        path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> (Entity<Worktree>, Entry) {
        create_wt(project, false, path, cx).await
    }

    async fn create_wt(
        project: Entity<Project>,
        is_dir: bool,
        path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> (Entity<Worktree>, Entry) {
        let (wt, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path, true, cx)
            })
            .await
            .unwrap();

        let entry = cx
            .update(|cx| {
                wt.update(cx, |wt, cx| {
                    wt.create_entry(RelPath::empty_arc(), is_dir, None, cx)
                })
            })
            .await
            .unwrap()
            .into_included()
            .unwrap();

        (wt, entry)
    }

    pub fn insert_active_entry_for(
        wt: Entity<Worktree>,
        entry: Entry,
        project: Entity<Project>,
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let p = ProjectPath {
                worktree_id: wt.read(cx).id(),
                path: entry.path,
            };
            project.update(cx, |project, cx| project.set_active_path(Some(p), cx));
        });
    }

    // Terminal drag/drop test

    #[gpui::test]
    async fn test_handle_drop_writes_paths_for_all_drop_types(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;

        let (worktree, _) = create_folder_wt(project.clone(), "/root/", cx).await;
        let first_entry = create_file_in_worktree(worktree.clone(), "first.txt", cx).await;
        let second_entry = create_file_in_worktree(worktree.clone(), "second.txt", cx).await;

        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        let first_path = project
            .read_with(cx, |project, cx| {
                project.absolute_path(
                    &ProjectPath {
                        worktree_id,
                        path: first_entry.path.clone(),
                    },
                    cx,
                )
            })
            .unwrap();
        let second_path = project
            .read_with(cx, |project, cx| {
                project.absolute_path(
                    &ProjectPath {
                        worktree_id,
                        path: second_entry.path.clone(),
                    },
                    cx,
                )
            })
            .unwrap();

        let (active_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, false, false, cx);

        let tab_item = window_handle
            .update(cx, |_, window, cx| {
                let tab_project_item = cx.new(|_| TestProjectItem {
                    entry_id: Some(second_entry.id),
                    project_path: Some(ProjectPath {
                        worktree_id,
                        path: second_entry.path.clone(),
                    }),
                    is_dirty: false,
                });
                let tab_item =
                    cx.new(|cx| TestItem::new(cx).with_project_items(&[tab_project_item]));
                active_pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(tab_item.clone()), true, false, None, window, cx);
                });
                tab_item
            })
            .unwrap();

        cx.run_until_parked();

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let terminal_view_index =
                    active_pane.read(cx).index_for_item(&terminal_view).unwrap();
                let dragged_tab_index = active_pane.read(cx).index_for_item(&tab_item).unwrap();

                assert!(
                    workspace.read(cx).pane_for(&terminal_view).is_some(),
                    "terminal view not registered with workspace after run_until_parked"
                );

                // Dragging an external file should write its path to the terminal
                let external_paths = ExternalPaths(vec![first_path.clone()].into());
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &external_paths,
                    &expected_drop_text(std::slice::from_ref(&first_path)),
                    window,
                    cx,
                );

                // Dragging a tab should write the path of the tab's item to the terminal
                let dragged_tab = DraggedTab {
                    pane: active_pane.clone(),
                    item: Box::new(tab_item.clone()),
                    ix: dragged_tab_index,
                    detail: 0,
                    is_active: false,
                };
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &dragged_tab,
                    &expected_drop_text(std::slice::from_ref(&second_path)),
                    window,
                    cx,
                );

                // Dragging multiple selections should write both paths to the terminal
                let dragged_selection = DraggedSelection {
                    active_selection: SelectedEntry {
                        worktree_id,
                        entry_id: first_entry.id,
                    },
                    marked_selections: Arc::from([
                        SelectedEntry {
                            worktree_id,
                            entry_id: first_entry.id,
                        },
                        SelectedEntry {
                            worktree_id,
                            entry_id: second_entry.id,
                        },
                    ]),
                };
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &dragged_selection,
                    &expected_drop_text(&[first_path.clone(), second_path.clone()]),
                    window,
                    cx,
                );

                // Dropping a project entry should write the entry's path to the terminal
                let dropped_entry_id = first_entry.id;
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &dropped_entry_id,
                    &expected_drop_text(&[first_path]),
                    window,
                    cx,
                );
            })
            .unwrap();
    }

    // Terminal rename tests

    #[gpui::test]
    async fn test_custom_title_initially_none(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, _cx| {
            assert!(view.custom_title().is_none());
        });
    }

    #[gpui::test]
    async fn test_set_custom_title(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(Some("frontend".to_string()), cx);
            assert_eq!(view.custom_title(), Some("frontend"));
        });
    }

    #[gpui::test]
    async fn test_set_custom_title_empty_becomes_none(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(Some("test".to_string()), cx);
            assert_eq!(view.custom_title(), Some("test"));

            view.set_custom_title(Some("".to_string()), cx);
            assert!(view.custom_title().is_none());

            view.set_custom_title(Some("  ".to_string()), cx);
            assert!(view.custom_title().is_none());
        });
    }

    #[gpui::test]
    async fn test_custom_title_marks_needs_serialize(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.needs_serialize = false;
            view.set_custom_title(Some("new_label".to_string()), cx);
            assert!(view.needs_serialize);
        });
    }

    #[gpui::test]
    async fn test_tab_content_uses_custom_title(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(Some("my-server".to_string()), cx);
            let text = view.tab_content_text(0, cx);
            assert_eq!(text.as_ref(), "my-server");
        });

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(None, cx);
            let text = view.tab_content_text(0, cx);
            assert_ne!(text.as_ref(), "my-server");
        });
    }

    /// SOLO: output to a terminal that isn't drawn (a background tab)
    /// redraws the window once, not on every batch of output.
    #[gpui::test]
    async fn test_output_redraws_an_undrawn_terminal_once(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        // Not the window's root view: drawn only by `draw` below.
        let cx = cx.add_empty_window();
        let terminal_view = cx.update(|window, cx| {
            cx.new(|cx| {
                TerminalView::new(
                    terminal.clone(),
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
        });
        let notifications = Rc::new(std::cell::Cell::new(0));
        let _subscription = cx.update(|_, cx| {
            let notifications = notifications.clone();
            cx.observe(&terminal_view, move |_, _| {
                notifications.set(notifications.get() + 1)
            })
        });
        let draw = |cx: &mut VisualTestContext| {
            cx.draw(
                gpui::Point::default(),
                gpui::size(px(400.), px(200.)),
                |_, _| terminal_view.clone().into_any_element(),
            );
            cx.run_until_parked();
        };
        draw(cx);
        notifications.set(0);

        for _ in 0..3 {
            terminal.update(cx, |terminal, cx| terminal.write_output(b"line\n", cx));
            cx.run_until_parked();
        }
        assert_eq!(
            notifications.get(),
            1,
            "output redraws an undrawn view once"
        );

        draw(cx);
        terminal.update(cx, |terminal, cx| terminal.write_output(b"more\n", cx));
        cx.run_until_parked();
        assert_eq!(notifications.get(), 2, "output redraws a drawn view again");
    }

    async fn draw_standalone_terminal(
        output: &[u8],
        cx: &mut TestAppContext,
    ) -> (gpui::Bounds<Pixels>, gpui::Size<Pixels>) {
        let (project, workspace) = init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(output, cx);
        });

        let (terminal_view, cx) = cx.add_window_view(|window, cx| {
            TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            )
        });

        let draw_size = gpui::size(px(400.), px(201.));
        cx.simulate_resize(draw_size);
        cx.draw(gpui::Point::default(), draw_size, |_, _| {
            terminal_view.clone().into_any_element()
        });
        cx.run_until_parked();
        cx.draw(gpui::Point::default(), draw_size, |_, _| {
            terminal_view.clone().into_any_element()
        });

        let bounds = terminal.read_with(cx, |terminal, _| {
            terminal.last_content().terminal_bounds.bounds
        });
        (bounds, draw_size)
    }

    #[gpui::test]
    async fn test_agent_status(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        let (terminal_view, cx) = cx.add_window_view(|window, cx| {
            TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            )
        });
        let write = |bytes: &[u8], cx: &mut gpui::VisualTestContext| {
            terminal.update(cx, |terminal, cx| terminal.write_raw_output(bytes, cx));
            cx.run_until_parked();
        };
        let status = |cx: &mut gpui::VisualTestContext| {
            terminal_view.read_with(cx, |view, _| {
                view.agent_status()
                    .map(|(name, status)| (name.to_string(), status))
            })
        };
        // SOLO: an agent whose status is only guessed from its output has no turns.
        let turn_events = Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            let turn_events = turn_events.clone();
            cx.subscribe(&terminal_view, move |_, event: &AgentTurnEvent, _| {
                turn_events.borrow_mut().push(*event)
            })
            .detach();
        });

        write(b"\x1b]133;A\x07$ \x1b]133;B\x07", cx);
        assert_eq!(status(cx), None);
        // Output right after input or a resize is the program answering it.
        std::thread::sleep(std::time::Duration::from_millis(500));
        write(b"aider\r\n\x1b]633;E;aider\x07\x1b]133;C\x07spinner", cx);
        assert_eq!(
            status(cx),
            Some(("aider".to_string(), agent_status::AgentStatus::Working))
        );
        write(b"\x07", cx);
        assert_eq!(
            status(cx),
            Some(("aider".to_string(), agent_status::AgentStatus::NeedsInput))
        );
        write(b"\r\n\x1b]133;D;1\x07\x1b]133;A\x07$ \x1b]133;B\x07", cx);
        assert_eq!(
            status(cx),
            Some(("aider".to_string(), agent_status::AgentStatus::Failed))
        );
        write(b"ls\r\n\x1b]633;E;ls\x07\x1b]133;C\x07", cx);
        assert_eq!(status(cx), None);
        assert!(turn_events.borrow().is_empty());
    }

    /// SOLO: the dot a bell puts on a terminal's tab.
    #[gpui::test]
    async fn test_bell_dot(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (pane, plain_terminal, plain) =
            add_display_only_terminal(&project, window_handle, false, false, cx);
        let (_, agent_terminal, agent) =
            add_display_only_terminal(&project, window_handle, false, false, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        let cx = &mut cx;
        let write = |terminal: &Entity<Terminal>, bytes: &[u8], cx: &mut VisualTestContext| {
            terminal.update(cx, |terminal, cx| terminal.write_raw_output(bytes, cx));
            cx.run_until_parked();
        };
        let has_dot = |view: &Entity<TerminalView>, cx: &mut VisualTestContext| {
            pane.read_with(cx, |pane, cx| {
                let item = pane
                    .items()
                    .find(|item| item.item_id() == view.entity_id())
                    .unwrap();
                item.is_dirty(cx)
            })
        };
        let index_of = |view: &Entity<TerminalView>, cx: &mut VisualTestContext| {
            pane.read_with(cx, |pane, _| pane.index_for_item(view).unwrap())
        };

        // An agent's tab shows its status light, not the bell's dot.
        write(&agent_terminal, b"\x1b]133;A\x07$ \x1b]133;B\x07", cx);
        std::thread::sleep(std::time::Duration::from_millis(500));
        write(
            &agent_terminal,
            b"aider\r\n\x1b]633;E;aider\x07\x1b]133;C\x07spinner",
            cx,
        );
        write(&agent_terminal, b"\x07", cx);
        assert_eq!(
            agent.read_with(cx, |view, _| view.agent_status().map(|(_, status)| status)),
            Some(agent_status::AgentStatus::NeedsInput)
        );
        assert!(!has_dot(&agent, cx));

        // A plain terminal in a background tab gets the dot, until you switch to it.
        write(&plain_terminal, b"\x07", cx);
        assert!(plain.read_with(cx, |view, _| view.has_bell()));
        assert!(has_dot(&plain, cx));
        let plain_index = index_of(&plain, cx);
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(plain_index, false, false, window, cx)
        });
        cx.run_until_parked();
        assert!(!has_dot(&plain, cx));

        // Active but not focused: the bell still shows, until it's focused.
        write(&plain_terminal, b"\x07", cx);
        assert!(has_dot(&plain, cx));
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            plain.read(cx).focus_handle.clone().focus(window, cx);
        });
        cx.run_until_parked();
        assert!(!has_dot(&plain, cx));

        // A terminal you're looking at gets no dot.
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        write(&plain_terminal, b"\x07", cx);
        assert!(!has_dot(&plain, cx));

        // Back in a background tab, the bell shows again.
        let agent_index = index_of(&agent, cx);
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(agent_index, false, true, window, cx)
        });
        cx.run_until_parked();
        write(&plain_terminal, b"\x07", cx);
        assert!(has_dot(&plain, cx));
    }

    #[gpui::test]
    async fn test_agent_status_from_screen(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        let (terminal_view, cx) = cx.add_window_view(|window, cx| {
            TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            )
        });
        let write = |bytes: &[u8], cx: &mut gpui::VisualTestContext| {
            terminal.update(cx, |terminal, cx| terminal.write_raw_output(bytes, cx));
            cx.run_until_parked();
        };
        let status = |cx: &mut gpui::VisualTestContext| {
            terminal_view.read_with(cx, |view, _| view.agent_status().map(|(_, status)| status))
        };
        // SOLO: an agent read from its screen has turns, too.
        let turn_events = Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            let turn_events = turn_events.clone();
            cx.subscribe(&terminal_view, move |_, event: &AgentTurnEvent, _| {
                turn_events.borrow_mut().push(*event)
            })
            .detach();
        });

        write(b"\x1b]133;A\x07$ \x1b]133;B\x07", cx);
        write(b"codex\r\n\x1b]633;E;codex\x07\x1b]133;C\x07", cx);
        // Codex says what it's doing in the terminal's title; the screen is
        // read at most every 150 ms.
        std::thread::sleep(std::time::Duration::from_millis(200));
        write("\x1b]0;\u{280b} my-repo\x07thinking".as_bytes(), cx);
        assert_eq!(status(cx), Some(agent_status::AgentStatus::Working));
        std::thread::sleep(std::time::Duration::from_millis(200));
        write(b"\x1b]0;Action Required\x07", cx);
        assert_eq!(status(cx), Some(agent_status::AgentStatus::NeedsInput));
        assert_eq!(*turn_events.borrow(), vec![AgentTurnEvent::Started]);
        write(b"\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07", cx);
        assert_eq!(status(cx), Some(agent_status::AgentStatus::Done));
        assert_eq!(
            *turn_events.borrow(),
            vec![AgentTurnEvent::Started, AgentTurnEvent::Ended]
        );
    }

    #[gpui::test]
    async fn test_short_standalone_terminal_stays_top_anchored_on_resize(cx: &mut TestAppContext) {
        let (bounds, _) = draw_standalone_terminal(b"$ ", cx).await;
        assert_eq!(bounds.origin.y, px(0.));
    }

    #[gpui::test]
    async fn test_full_standalone_terminal_stays_bottom_anchored_on_resize(
        cx: &mut TestAppContext,
    ) {
        let (bounds, draw_size) = draw_standalone_terminal(
            b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n",
            cx,
        )
        .await;
        assert!(bounds.origin.y > px(0.));
        assert_eq!(bounds.bottom(), draw_size.height);
    }

    #[gpui::test]
    async fn test_short_alt_screen_stays_bottom_anchored_on_resize(cx: &mut TestAppContext) {
        let (bounds, draw_size) = draw_standalone_terminal(b"\x1b[?1049h$ ", cx).await;
        assert!(bounds.origin.y > px(0.));
        assert_eq!(bounds.bottom(), draw_size.height);
    }

    #[gpui::test]
    async fn test_inline_terminal_displays_all_of_its_lines(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        let (terminal_view, cx) = cx.add_window_view(|window, cx| {
            let mut terminal_view = TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            );
            terminal_view.set_embedded_mode(None, cx);
            terminal_view
        });

        for _ in 1..=20 {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"line\n", cx);
            });
            cx.draw(
                gpui::Point::default(),
                gpui::size(px(400.), px(100.)),
                |_, _| terminal_view.clone().into_any_element(),
            );
            terminal.read_with(cx, |terminal, _| {
                assert_eq!(terminal.viewport_lines(), terminal.total_lines());
            })
        }
    }

    #[gpui::test]
    async fn test_inline_terminal_shrinks_after_clear(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        let (terminal_view, cx) = cx.add_window_view(|window, cx| {
            let mut terminal_view = TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            );
            terminal_view.set_embedded_mode(None, cx);
            terminal_view
        });

        for _ in 1..=20 {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"line\n", cx);
            });
            cx.draw(
                gpui::Point::default(),
                gpui::size(px(400.), px(100.)),
                |_, _| terminal_view.clone().into_any_element(),
            );
        }
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(terminal.total_lines(), 21);
        });

        terminal.update(cx, |terminal, _| terminal.clear());
        for _ in 1..=2 {
            cx.draw(
                gpui::Point::default(),
                gpui::size(px(400.), px(100.)),
                |_, _| terminal_view.clone().into_any_element(),
            );
        }
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(terminal.total_lines(), 1);
            assert_eq!(terminal.viewport_lines(), 1);
        });
    }

    #[gpui::test]
    async fn test_tab_content_shows_terminal_title_when_custom_title_directly_set_empty(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.custom_title = Some("".to_string());
            let text = view.tab_content_text(0, cx);
            assert!(
                !text.is_empty(),
                "Tab should show terminal title, not empty string; got: '{}'",
                text
            );
        });

        terminal_view.update(cx, |view, cx| {
            view.custom_title = Some("   ".to_string());
            let text = view.tab_content_text(0, cx);
            assert!(
                !text.is_empty() && text.as_ref() != "   ",
                "Tab should show terminal title, not whitespace; got: '{}'",
                text
            );
        });
    }

    #[gpui::test]
    async fn test_program_notification_while_in_background(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                Default::default(),
                settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                util::paths::PathStyle::local(),
            )
            .subscribe(cx)
        });
        let (_view, cx) = cx.add_window_view(|window, cx| {
            TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            )
        });

        // Solo sets this at startup; without it no notification is shown.
        cx.update(|_, cx| cx.set_app_identity("Solo-Terminal-Test", "Solo"));

        // In the foreground, programs' notifications aren't shown.
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(cx.update(|window, _| window.is_window_active()));
        terminal.update(cx, |terminal, cx| {
            terminal.write_raw_output(b"\x1b]9;first\x07", cx)
        });
        cx.run_until_parked();
        assert!(cx.shown_system_notifications().is_empty());

        cx.deactivate_window();
        terminal.update(cx, |terminal, cx| {
            terminal.write_raw_output(b"\x1b]777;notify;Claude Code;Done\x07", cx)
        });
        cx.run_until_parked();
        let shown = cx.shown_system_notifications();
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].title.as_ref(), "Claude Code");
        assert_eq!(shown[0].body.as_ref(), "Done");
    }
}
